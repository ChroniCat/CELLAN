//! 分页列式存储：把单元格按「页」切开，页内按列连续存放。
//!
//! 设计要点：
//! - 页高 `PAGE_ROWS = 256` 行；页目录对常规坐标（`< 8192` 页 = 209 万行）采用定长索引直达 `O(1)`，
//!   辅以 `page_bits: Vec<u64>` 页非空位图，使 `iter` / `iter_rect` 无需拷贝页号做全键排序。
//! - 页内列目录采用紧凑 `PageCols<T>`：常规列宽（`< 256` 列）走定长直达数组 + 内联 `[u64; 4]` 位图，
//!   一旦出现远端列（如 `XFD` 第 16,383 列）自动切到 64 列块位图 + `POPCNT` rank 紧凑索引，单页目录开销 `< 128 B`。
//! - 页内列块采用类型化 `ColSlab`：纯数值页列走 `Numbers(NumberSlab)`（`8 B/格` + 256 位存在位图），
//!   无公式值列走 `Values(Vec<Value>)`（`24 B/格`），含公式页列走 `Mixed(Vec<Cell>)`（`40 B/格`），支持原地自动升级。
//! - `CellStyles` 支持整页同样式 `StyleColumn::Uniform(u16)` 压缩，整列/大区域刷格式共享单个 `Arc`。

use crate::model::{Cell, CellJournal, CellRef, Value};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

pub const PAGE_ROWS: u32 = 256;
const DIRECT_PAGE_LIMIT: u32 = 8192;
const DENSE_COL_LIMIT: u32 = 256;

#[inline]
pub(crate) fn row_range_mask(lo: u32, hi: u32) -> [u64; 4] {
    let mut m = [0u64; 4];
    if lo > hi || hi >= PAGE_ROWS {
        return m;
    }
    let sw = (lo / 64) as usize;
    let ew = (hi / 64) as usize;
    for w in sw..=ew {
        let mut bits = u64::MAX;
        if w == sw {
            bits &= !0u64 << (lo % 64);
        }
        if w == ew {
            let h = hi % 64;
            if h < 63 {
                bits &= (1u64 << (h + 1)) - 1;
            }
        }
        m[w] = bits;
    }
    m
}

#[inline]
fn highest_bit_plus_one(mask: &[u64; 4]) -> usize {
    for w in (0..4).rev() {
        if mask[w] != 0 {
            return w * 64 + (64 - mask[w].leading_zeros() as usize);
        }
    }
    0
}

#[inline]
pub(crate) fn or_shifted_bits(
    dst: &mut [u64; 4],
    src: &[u64; 4],
    src_start: usize,
    len: usize,
    dst_off: usize,
) {
    if len == 0 {
        return;
    }
    debug_assert!(src_start + len <= PAGE_ROWS as usize);
    debug_assert!(dst_off + len <= PAGE_ROWS as usize);
    let m = row_range_mask(src_start as u32, (src_start + len - 1) as u32);
    let masked = [
        src[0] & m[0],
        src[1] & m[1],
        src[2] & m[2],
        src[3] & m[3],
    ];
    if dst_off == src_start {
        for w in 0..4 {
            dst[w] |= masked[w];
        }
    } else if dst_off > src_start {
        let shift = dst_off - src_start;
        let ws = shift / 64;
        let bs = shift % 64;
        if bs == 0 {
            for w in ws..4 {
                dst[w] |= masked[w - ws];
            }
        } else {
            let inv = 64 - bs;
            for w in ws..4 {
                let sw = w - ws;
                let lo = masked[sw] << bs;
                let hi = if sw > 0 { masked[sw - 1] >> inv } else { 0 };
                dst[w] |= lo | hi;
            }
        }
    } else {
        let shift = src_start - dst_off;
        let ws = shift / 64;
        let bs = shift % 64;
        if bs == 0 {
            for w in 0..(4 - ws) {
                dst[w] |= masked[w + ws];
            }
        } else {
            let inv = 64 - bs;
            for w in 0..(4 - ws) {
                let sw = w + ws;
                let lo = masked[sw] >> bs;
                let hi = if sw + 1 < 4 { masked[sw + 1] << inv } else { 0 };
                dst[w] |= lo | hi;
            }
        }
    }
}

pub(crate) const LARGE_STORE_DISPOSAL_CELLS: usize = 16_384;
const LARGE_REMAP_SOURCE_PAGES_DISPOSAL: usize = 64;

#[cfg(test)]
pub(crate) static CORE_DISPOSAL_ENQUEUED: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
#[cfg(test)]
pub(crate) static CORE_DISPOSAL_COMPLETED: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

fn core_disposal_worker() -> &'static std::sync::mpsc::SyncSender<Box<dyn Send + 'static>> {
    static WORKER: OnceLock<std::sync::mpsc::SyncSender<Box<dyn Send + 'static>>> = OnceLock::new();
    WORKER.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel::<Box<dyn Send + 'static>>(32);
        let _ = std::thread::Builder::new()
            .name("cellan-core-disposal".into())
            .spawn(move || {
                #[cfg(windows)]
                unsafe {
                    use windows_sys::Win32::System::Threading::{
                        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
                    };
                    let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
                }
                while let Ok(item) = rx.recv() {
                    drop(item);
                    #[cfg(test)]
                    CORE_DISPOSAL_COMPLETED.fetch_add(1, std::sync::atomic::Ordering::Release);
                    while let Ok(more) = rx.try_recv() {
                        drop(more);
                        #[cfg(test)]
                        CORE_DISPOSAL_COMPLETED.fetch_add(1, std::sync::atomic::Ordering::Release);
                    }
                    crate::formula::pool::invoke_worker_idle_hook();
                    crate::formula::pool::request_worker_heap_collect();
                }
            });
        tx
    })
}

/// Offload dropping large displaced `Store` / `CellStyles` / remapped page tables onto
/// a single bounded background disposal thread so the UI thread avoids multi-millisecond
/// synchronous deallocation stalls. Falls back to synchronous drop if the bounded queue
/// is full (never spawns unbounded threads or blocks callers).
pub(crate) fn offload_large_drop<T: Send + 'static>(value: T) {
    use std::sync::mpsc::TrySendError;
    match core_disposal_worker().try_send(Box::new(value)) {
        Ok(()) => {
            #[cfg(test)]
            CORE_DISPOSAL_ENQUEUED.fetch_add(1, std::sync::atomic::Ordering::Release);
        }
        Err(TrySendError::Full(v) | TrySendError::Disconnected(v)) => {
            drop(v);
        }
    }
}

/// Build every destination before returning any pages to the row edit.
fn build_remapped_pages<P: Sync, T: Send>(
    plan: &[P],
    build: impl Fn(&P) -> Option<T> + Sync,
) -> Vec<T> {
    if plan.len() < 16 {
        return plan.iter().filter_map(build).collect();
    }
    let max_w = crate::formula::pool::max_workers().min(16);
    let workers = max_w.min(plan.len().div_ceil(8)).max(1);
    let chunk_len = (plan.len() / (workers * 4)).clamp(1, 32);
    let chunks: Vec<&[P]> = plan.chunks(chunk_len).collect();
    let next_chunk = std::sync::atomic::AtomicUsize::new(0);
    let slots: Vec<std::sync::Mutex<Option<Vec<T>>>> =
        (0..chunks.len()).map(|_| std::sync::Mutex::new(None)).collect();
    crate::formula::pool::run_parallel(workers.min(chunks.len()), |_| loop {
        let ci = next_chunk.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let Some(&chunk) = chunks.get(ci) else {
            break;
        };
        let built: Vec<T> = chunk.iter().filter_map(&build).collect();
        *slots[ci].lock().unwrap() = Some(built);
    });
    let mut pages = Vec::with_capacity(plan.len());
    for slot in slots {
        if let Some(chunk) = slot.into_inner().unwrap() {
            pages.extend(chunk);
        }
    }
    pages
}

#[inline]
fn grow_slab_vec<T: Clone>(v: &mut Vec<T>, needed: usize, fill: T) {
    debug_assert!(needed <= PAGE_ROWS as usize);
    if v.len() < needed {
        let cap = v.capacity();
        if cap < needed {
            let target = if cap == 0 {
                needed.max(4).min(PAGE_ROWS as usize)
            } else {
                cap.saturating_mul(2).max(needed).min(PAGE_ROWS as usize)
            };
            v.reserve_exact(target - v.len());
        }
        v.resize(needed, fill);
    }
}

#[inline]
fn count_bits_below(rows: &[u64; 4], offset: u32) -> usize {
    if offset >= PAGE_ROWS {
        return rows.iter().map(|w| w.count_ones() as usize).sum();
    }
    let word = (offset / 64) as usize;
    let bit = 1u64 << (offset % 64);
    let mut sum = 0u32;
    for w in &rows[..word] {
        sum += w.count_ones();
    }
    sum += (rows[word] & (bit - 1)).count_ones();
    sum as usize
}

/// 64-column bitmap-ranked chunk used by `PageCols::Sparse`.
#[derive(Clone, Debug)]
pub(crate) struct ColChunk<T> {
    /// Column word index (`word = col / 64`, covering `[word * 64 .. word * 64 + 64)`).
    pub(crate) word: u16,
    /// Non-zero 64-bit occupancy bitmap within this 64-column chunk.
    pub(crate) mask: u64,
    /// Packed `Arc<T>` slabs in ascending column order (`slabs.len() == mask.count_ones()`).
    pub(crate) slabs: Vec<Arc<T>>,
}

/// Compact per-page column directory shared by `Page` and `StylePage`.
///
/// Canonical invariant:
/// - `Dense` whenever all occupied columns are `< DENSE_COL_LIMIT` (256), including empty.
/// - `Sparse` whenever at least one occupied column is `>= DENSE_COL_LIMIT` (e.g. `XFD` = 16,383).
#[derive(Clone, Debug)]
pub(crate) enum PageCols<T> {
    Dense {
        nonempty: [u64; 4],
        slots: Vec<Option<Arc<T>>>,
    },
    Sparse {
        chunks: Vec<ColChunk<T>>,
    },
}

impl<T> Default for PageCols<T> {
    #[inline]
    fn default() -> Self {
        Self::Dense {
            nonempty: [0; 4],
            slots: Vec::new(),
        }
    }
}

impl<T> PageCols<T> {
    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        match self {
            Self::Dense { nonempty, .. } => *nonempty == [0; 4],
            Self::Sparse { chunks } => chunks.is_empty(),
        }
    }

    #[inline]
    pub(crate) fn col_count(&self) -> usize {
        match self {
            Self::Dense { nonempty, .. } => {
                nonempty.iter().map(|w| w.count_ones() as usize).sum()
            }
            Self::Sparse { chunks } => chunks.iter().map(|ch| ch.slabs.len()).sum(),
        }
    }

    #[inline]
    pub(crate) fn has_col(&self, col: u32) -> bool {
        match self {
            Self::Dense { nonempty, .. } => {
                col < DENSE_COL_LIMIT
                    && (nonempty[(col / 64) as usize] & (1u64 << (col % 64))) != 0
            }
            Self::Sparse { chunks } => {
                let word = (col / 64) as u16;
                chunks
                    .binary_search_by_key(&word, |ch| ch.word)
                    .ok()
                    .is_some_and(|i| (chunks[i].mask & (1u64 << (col % 64))) != 0)
            }
        }
    }

    #[inline]
    pub(crate) fn max_col(&self) -> Option<u32> {
        match self {
            Self::Dense { nonempty, .. } => {
                for w in (0..4).rev() {
                    if nonempty[w] != 0 {
                        let bit = 63 - nonempty[w].leading_zeros();
                        return Some(w as u32 * 64 + bit);
                    }
                }
                None
            }
            Self::Sparse { chunks } => chunks
                .last()
                .map(|ch| ch.word as u32 * 64 + (63 - ch.mask.leading_zeros())),
        }
    }

    #[cold]
    #[inline(never)]
    fn get_sparse(chunks: &[ColChunk<T>], col: u32) -> Option<&Arc<T>> {
        let word = (col / 64) as u16;
        let idx = chunks.binary_search_by_key(&word, |ch| ch.word).ok()?;
        let ch = &chunks[idx];
        let bit = 1u64 << (col % 64);
        if ch.mask & bit == 0 {
            return None;
        }
        let rank = (ch.mask & (bit - 1)).count_ones() as usize;
        Some(&ch.slabs[rank])
    }

    #[cold]
    #[inline(never)]
    fn get_mut_sparse(chunks: &mut [ColChunk<T>], col: u32) -> Option<&mut Arc<T>> {
        let word = (col / 64) as u16;
        let idx = chunks.binary_search_by_key(&word, |ch| ch.word).ok()?;
        let ch = &mut chunks[idx];
        let bit = 1u64 << (col % 64);
        if ch.mask & bit == 0 {
            return None;
        }
        let rank = (ch.mask & (bit - 1)).count_ones() as usize;
        Some(&mut ch.slabs[rank])
    }

    #[inline]
    pub(crate) fn get(&self, col: u32) -> Option<&Arc<T>> {
        match self {
            Self::Dense { slots, .. } => slots.get(col as usize)?.as_ref(),
            Self::Sparse { chunks } => Self::get_sparse(chunks, col),
        }
    }

    #[inline]
    pub(crate) fn get_mut(&mut self, col: u32) -> Option<&mut Arc<T>> {
        match self {
            Self::Dense { slots, .. } => slots.get_mut(col as usize)?.as_mut(),
            Self::Sparse { chunks } => Self::get_mut_sparse(chunks, col),
        }
    }

    #[cold]
    fn upgrade_dense_to_sparse(&mut self) {
        let Self::Dense { nonempty, slots } = self else {
            return;
        };
        let mut chunks = Vec::new();
        let mut owned_slots = std::mem::take(slots);
        for (w, &bits_orig) in nonempty.iter().enumerate() {
            if bits_orig == 0 {
                continue;
            }
            let mut slabs = Vec::with_capacity(bits_orig.count_ones() as usize);
            let mut bits = bits_orig;
            while bits != 0 {
                let tz = bits.trailing_zeros();
                bits &= bits - 1;
                let c = w * 64 + tz as usize;
                if let Some(arc) = owned_slots.get_mut(c).and_then(Option::take) {
                    slabs.push(arc);
                }
            }
            if !slabs.is_empty() {
                chunks.push(ColChunk {
                    word: w as u16,
                    mask: bits_orig,
                    slabs,
                });
            }
        }
        *self = Self::Sparse { chunks };
    }

    fn maybe_downgrade_sparse_to_dense(&mut self) {
        let should_downgrade = match self {
            Self::Sparse { chunks } => chunks.last().is_none_or(|ch| ch.word < 4),
            Self::Dense { .. } => false,
        };
        if !should_downgrade {
            return;
        }
        let Self::Sparse { chunks } = std::mem::take(self) else {
            return;
        };
        if chunks.is_empty() {
            *self = Self::default();
            return;
        }
        let max_c = chunks
            .last()
            .map_or(0, |ch| ch.word as usize * 64 + (63 - ch.mask.leading_zeros()) as usize);
        let mut nonempty = [0u64; 4];
        let mut slots = vec![None; max_c + 1];
        for ch in chunks {
            let w = ch.word as usize;
            nonempty[w] = ch.mask;
            let mut bits = ch.mask;
            for arc in ch.slabs {
                let tz = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                slots[w * 64 + tz] = Some(arc);
            }
        }
        *self = Self::Dense { nonempty, slots };
    }

    #[inline]
    pub(crate) fn set(&mut self, col: u32, val: Arc<T>) -> Option<Arc<T>> {
        if col >= DENSE_COL_LIMIT && matches!(self, Self::Dense { .. }) {
            self.upgrade_dense_to_sparse();
        }
        match self {
            Self::Dense { nonempty, slots } => {
                let idx = col as usize;
                if slots.len() <= idx {
                    slots.resize(idx + 1, None);
                }
                nonempty[(col / 64) as usize] |= 1u64 << (col % 64);
                slots[idx].replace(val)
            }
            Self::Sparse { chunks } => {
                let word = (col / 64) as u16;
                let bit = 1u64 << (col % 64);
                match chunks.binary_search_by_key(&word, |ch| ch.word) {
                    Ok(i) => {
                        let ch = &mut chunks[i];
                        let rank = (ch.mask & (bit - 1)).count_ones() as usize;
                        if ch.mask & bit != 0 {
                            Some(std::mem::replace(&mut ch.slabs[rank], val))
                        } else {
                            ch.mask |= bit;
                            ch.slabs.insert(rank, val);
                            None
                        }
                    }
                    Err(i) => {
                        chunks.insert(
                            i,
                            ColChunk {
                                word,
                                mask: bit,
                                slabs: vec![val],
                            },
                        );
                        None
                    }
                }
            }
        }
    }

    #[inline]
    pub(crate) fn get_or_insert_with(
        &mut self,
        col: u32,
        f: impl FnOnce() -> Arc<T>,
    ) -> &mut Arc<T> {
        if col >= DENSE_COL_LIMIT && matches!(self, Self::Dense { .. }) {
            self.upgrade_dense_to_sparse();
        }
        match self {
            Self::Dense { nonempty, slots } => {
                let idx = col as usize;
                if slots.len() <= idx {
                    slots.resize(idx + 1, None);
                }
                nonempty[(col / 64) as usize] |= 1u64 << (col % 64);
                slots[idx].get_or_insert_with(f)
            }
            Self::Sparse { chunks } => {
                let word = (col / 64) as u16;
                let bit = 1u64 << (col % 64);
                match chunks.binary_search_by_key(&word, |ch| ch.word) {
                    Ok(i) => {
                        let ch = &mut chunks[i];
                        let rank = (ch.mask & (bit - 1)).count_ones() as usize;
                        if ch.mask & bit == 0 {
                            ch.mask |= bit;
                            ch.slabs.insert(rank, f());
                        }
                        &mut ch.slabs[rank]
                    }
                    Err(i) => {
                        chunks.insert(
                            i,
                            ColChunk {
                                word,
                                mask: bit,
                                slabs: vec![f()],
                            },
                        );
                        &mut chunks[i].slabs[0]
                    }
                }
            }
        }
    }

    #[inline]
    pub(crate) fn remove(&mut self, col: u32) -> Option<Arc<T>> {
        match self {
            Self::Dense { nonempty, slots } => {
                let old = slots.get_mut(col as usize)?.take()?;
                nonempty[(col / 64) as usize] &= !(1u64 << (col % 64));
                while slots.last().is_some_and(Option::is_none) {
                    slots.pop();
                }
                Some(old)
            }
            Self::Sparse { chunks } => {
                let word = (col / 64) as u16;
                let idx = chunks.binary_search_by_key(&word, |ch| ch.word).ok()?;
                let bit = 1u64 << (col % 64);
                let ch = &mut chunks[idx];
                if ch.mask & bit == 0 {
                    return None;
                }
                let rank = (ch.mask & (bit - 1)).count_ones() as usize;
                ch.mask &= !bit;
                let old = ch.slabs.remove(rank);
                if ch.mask == 0 {
                    chunks.remove(idx);
                    self.maybe_downgrade_sparse_to_dense();
                }
                Some(old)
            }
        }
    }

    pub(crate) fn retain_mut(&mut self, mut f: impl FnMut(u32, &mut Arc<T>) -> bool) {
        match self {
            Self::Dense { nonempty, slots } => {
                *nonempty = [0; 4];
                let mut last_some = 0usize;
                for (c, slot) in slots.iter_mut().enumerate() {
                    if let Some(arc) = slot {
                        if f(c as u32, arc) {
                            nonempty[c / 64] |= 1u64 << (c % 64);
                            last_some = c + 1;
                        } else {
                            *slot = None;
                        }
                    }
                }
                slots.truncate(last_some);
            }
            Self::Sparse { chunks } => {
                chunks.retain_mut(|ch| {
                    let base = ch.word as u32 * 64;
                    let mut bits = ch.mask;
                    let mut new_mask = 0u64;
                    let mut write = 0usize;
                    let mut read = 0usize;
                    while bits != 0 {
                        let tz = bits.trailing_zeros();
                        bits &= bits - 1;
                        let col = base + tz;
                        let keep = f(col, &mut ch.slabs[read]);
                        if keep {
                            new_mask |= 1u64 << tz;
                            if write != read {
                                ch.slabs.swap(write, read);
                            }
                            write += 1;
                        }
                        read += 1;
                    }
                    ch.slabs.truncate(write);
                    ch.mask = new_mask;
                    new_mask != 0
                });
                self.maybe_downgrade_sparse_to_dense();
            }
        }
    }

    #[inline]
    pub(crate) fn for_each_entry_mut(&mut self, mut f: impl FnMut(u32, &mut Arc<T>)) {
        match self {
            Self::Dense { slots, .. } => {
                for (c, slot) in slots.iter_mut().enumerate() {
                    if let Some(arc) = slot {
                        f(c as u32, arc);
                    }
                }
            }
            Self::Sparse { chunks } => {
                for ch in chunks.iter_mut() {
                    let base = ch.word as u32 * 64;
                    let mut bits = ch.mask;
                    let mut rank = 0usize;
                    while bits != 0 {
                        let tz = bits.trailing_zeros();
                        bits &= bits - 1;
                        f(base + tz, &mut ch.slabs[rank]);
                        rank += 1;
                    }
                }
            }
        }
    }

    pub(crate) fn iter_nonempty_cols(&self, c1: u32, c2: u32) -> PageColIdxIter<'_, T> {
        if c1 > c2 || self.is_empty() {
            return PageColIdxIter::Empty;
        }
        match self {
            Self::Dense { nonempty, .. } => {
                if c1 >= DENSE_COL_LIMIT {
                    return PageColIdxIter::Empty;
                }
                let hi = c2.min(DENSE_COL_LIMIT - 1);
                let start_w = (c1 / 64) as usize;
                let end_w = (hi / 64) as usize;
                let mut words = *nonempty;
                for w in 0..start_w {
                    words[w] = 0;
                }
                words[start_w] &= !0u64 << (c1 % 64);
                let hb = hi % 64;
                if hb < 63 {
                    words[end_w] &= (1u64 << (hb + 1)) - 1;
                }
                for w in (end_w + 1)..4 {
                    words[w] = 0;
                }
                PageColIdxIter::Dense {
                    words,
                    word: start_w,
                    end_w,
                }
            }
            Self::Sparse { chunks } => {
                let start_w = (c1 / 64).min(u16::MAX as u32) as u16;
                let end_w = (c2 / 64).min(u16::MAX as u32) as u16;
                let pos = chunks.partition_point(|ch| ch.word < start_w);
                PageColIdxIter::Sparse {
                    chunks,
                    idx: pos,
                    start_w,
                    end_w,
                    c1,
                    c2,
                    cur_word: 0,
                    cur_bits: 0,
                }
            }
        }
    }

    pub(crate) fn iter_nonempty_cols_rev(&self, max_c: u32) -> PageColIdxRevIter<'_, T> {
        if self.is_empty() {
            return PageColIdxRevIter::Empty;
        }
        match self {
            Self::Dense { nonempty, .. } => {
                let hi = max_c.min(DENSE_COL_LIMIT - 1);
                let end_w = (hi / 64) as usize;
                let mut words = *nonempty;
                let hb = hi % 64;
                if hb < 63 {
                    words[end_w] &= (1u64 << (hb + 1)) - 1;
                }
                PageColIdxRevIter::Dense {
                    words,
                    word: end_w as isize,
                }
            }
            Self::Sparse { chunks } => {
                let end_w = (max_c / 64).min(u16::MAX as u32) as u16;
                let end_idx = chunks.partition_point(|ch| ch.word <= end_w);
                if end_idx == 0 {
                    return PageColIdxRevIter::Empty;
                }
                PageColIdxRevIter::Sparse {
                    chunks,
                    idx: end_idx as isize - 1,
                    end_w,
                    max_c,
                    cur_word: 0,
                    cur_bits: 0,
                }
            }
        }
    }

    pub(crate) fn iter_entries_in(&self, c1: u32, c2: u32) -> PageColEntriesIter<'_, T> {
        if c1 > c2 || self.is_empty() {
            return PageColEntriesIter::Empty;
        }
        match self {
            Self::Dense { nonempty, slots } => {
                if c1 >= DENSE_COL_LIMIT {
                    return PageColEntriesIter::Empty;
                }
                let hi = c2.min(DENSE_COL_LIMIT - 1);
                let start_w = (c1 / 64) as usize;
                let end_w = (hi / 64) as usize;
                let mut words = *nonempty;
                for w in 0..start_w {
                    words[w] = 0;
                }
                words[start_w] &= !0u64 << (c1 % 64);
                let hb = hi % 64;
                if hb < 63 {
                    words[end_w] &= (1u64 << (hb + 1)) - 1;
                }
                for w in (end_w + 1)..4 {
                    words[w] = 0;
                }
                PageColEntriesIter::Dense {
                    slots,
                    words,
                    word: start_w,
                    end_w,
                }
            }
            Self::Sparse { chunks } => {
                let start_w = (c1 / 64).min(u16::MAX as u32) as u16;
                let end_w = (c2 / 64).min(u16::MAX as u32) as u16;
                let pos = chunks.partition_point(|ch| ch.word < start_w);
                PageColEntriesIter::Sparse {
                    chunks,
                    idx: pos,
                    start_w,
                    end_w,
                    c1,
                    c2,
                    cur_chunk: 0,
                    cur_bits: 0,
                    cur_rank: 0,
                }
            }
        }
    }

    #[inline]
    pub(crate) fn iter_entries(&self) -> PageColEntriesIter<'_, T> {
        self.iter_entries_in(0, u32::MAX)
    }

    pub(crate) fn into_entries(self) -> Vec<(u32, Arc<T>)> {
        match self {
            Self::Dense { nonempty, mut slots } => {
                let mut out = Vec::with_capacity(
                    nonempty.iter().map(|w| w.count_ones() as usize).sum(),
                );
                for (w, mut bits) in nonempty.into_iter().enumerate() {
                    while bits != 0 {
                        let tz = bits.trailing_zeros();
                        bits &= bits - 1;
                        let c = w * 64 + tz as usize;
                        if let Some(arc) = slots.get_mut(c).and_then(Option::take) {
                            out.push((c as u32, arc));
                        }
                    }
                }
                out
            }
            Self::Sparse { chunks } => {
                let total: usize = chunks.iter().map(|c| c.slabs.len()).sum();
                let mut out = Vec::with_capacity(total);
                for ch in chunks {
                    let base = ch.word as u32 * 64;
                    let mut bits = ch.mask;
                    for arc in ch.slabs {
                        let tz = bits.trailing_zeros();
                        bits &= bits - 1;
                        out.push((base + tz, arc));
                    }
                }
                out
            }
        }
    }

    #[inline]
    pub(crate) fn payload_bytes(&self) -> usize {
        match self {
            Self::Dense { slots, .. } => {
                slots.capacity() * std::mem::size_of::<Option<Arc<T>>>()
            }
            Self::Sparse { chunks } => {
                chunks.capacity() * std::mem::size_of::<ColChunk<T>>()
                    + chunks
                        .iter()
                        .map(|ch| ch.slabs.capacity() * std::mem::size_of::<Arc<T>>())
                        .sum::<usize>()
            }
        }
    }

    pub(crate) fn has_any_outside_sorted(&self, sorted_covered: &[u32]) -> bool {
        self.iter_nonempty_cols(0, u32::MAX)
            .any(|c| sorted_covered.binary_search(&c).is_err())
    }

    /// Visit the union of occupied columns in `(a, b)` within `[c1..=c2]` in ascending order,
    /// with zero heap allocation and O(occupied_cols) time even for `XFD` sparse pages.
    pub(crate) fn for_each_union_col_in(
        a: Option<&Self>,
        b: Option<&Self>,
        c1: u32,
        c2: u32,
        mut f: impl FnMut(u32, Option<&Arc<T>>, Option<&Arc<T>>),
    ) {
        if c1 > c2 {
            return;
        }
        let mut ia = a.map(|x| x.iter_entries_in(c1, c2)).into_iter().flatten().peekable();
        let mut ib = b.map(|x| x.iter_entries_in(c1, c2)).into_iter().flatten().peekable();
        loop {
            match (ia.peek().copied(), ib.peek().copied()) {
                (Some((ca, sa)), Some((cb, sb))) => match ca.cmp(&cb) {
                    std::cmp::Ordering::Less => {
                        ia.next();
                        f(ca, Some(sa), None);
                    }
                    std::cmp::Ordering::Greater => {
                        ib.next();
                        f(cb, None, Some(sb));
                    }
                    std::cmp::Ordering::Equal => {
                        ia.next();
                        ib.next();
                        f(ca, Some(sa), Some(sb));
                    }
                },
                (Some((ca, sa)), None) => {
                    ia.next();
                    f(ca, Some(sa), None);
                }
                (None, Some((cb, sb))) => {
                    ib.next();
                    f(cb, None, Some(sb));
                }
                (None, None) => break,
            }
        }
    }

    pub(crate) fn all_union_cols_in(
        a: Option<&Self>,
        b: Option<&Self>,
        c1: u32,
        c2: u32,
        mut f: impl FnMut(u32, Option<&Arc<T>>, Option<&Arc<T>>) -> bool,
    ) -> bool {
        if c1 > c2 {
            return true;
        }
        let mut ia = a.map(|x| x.iter_entries_in(c1, c2)).into_iter().flatten().peekable();
        let mut ib = b.map(|x| x.iter_entries_in(c1, c2)).into_iter().flatten().peekable();
        loop {
            let ok = match (ia.peek().copied(), ib.peek().copied()) {
                (Some((ca, sa)), Some((cb, sb))) => match ca.cmp(&cb) {
                    std::cmp::Ordering::Less => {
                        ia.next();
                        f(ca, Some(sa), None)
                    }
                    std::cmp::Ordering::Greater => {
                        ib.next();
                        f(cb, None, Some(sb))
                    }
                    std::cmp::Ordering::Equal => {
                        ia.next();
                        ib.next();
                        f(ca, Some(sa), Some(sb))
                    }
                },
                (Some((ca, sa)), None) => {
                    ia.next();
                    f(ca, Some(sa), None)
                }
                (None, Some((cb, sb))) => {
                    ib.next();
                    f(cb, None, Some(sb))
                }
                (None, None) => return true,
            };
            if !ok {
                return false;
            }
        }
    }
}

pub(crate) enum PageColIdxIter<'a, T> {
    Empty,
    Dense {
        words: [u64; 4],
        word: usize,
        end_w: usize,
    },
    Sparse {
        chunks: &'a [ColChunk<T>],
        idx: usize,
        start_w: u16,
        end_w: u16,
        c1: u32,
        c2: u32,
        cur_word: u32,
        cur_bits: u64,
    },
}

impl<'a, T> Iterator for PageColIdxIter<'a, T> {
    type Item = u32;

    #[inline]
    fn next(&mut self) -> Option<u32> {
        match self {
            Self::Empty => None,
            Self::Dense { words, word, end_w } => {
                while *word <= *end_w {
                    let bits = &mut words[*word];
                    if *bits != 0 {
                        let tz = bits.trailing_zeros();
                        *bits &= *bits - 1;
                        return Some(*word as u32 * 64 + tz);
                    }
                    *word += 1;
                }
                None
            }
            Self::Sparse {
                chunks,
                idx,
                start_w,
                end_w,
                c1,
                c2,
                cur_word,
                cur_bits,
            } => loop {
                if *cur_bits != 0 {
                    let tz = cur_bits.trailing_zeros();
                    *cur_bits &= *cur_bits - 1;
                    return Some(*cur_word * 64 + tz);
                }
                let ch = chunks.get(*idx)?;
                if ch.word > *end_w {
                    return None;
                }
                *idx += 1;
                let mut bits = ch.mask;
                if ch.word == *start_w {
                    bits &= !0u64 << (*c1 % 64);
                }
                if ch.word == *end_w {
                    let hb = *c2 % 64;
                    if hb < 63 {
                        bits &= (1u64 << (hb + 1)) - 1;
                    }
                }
                *cur_word = ch.word as u32;
                *cur_bits = bits;
            },
        }
    }
}

pub(crate) enum PageColIdxRevIter<'a, T> {
    Empty,
    Dense {
        words: [u64; 4],
        word: isize,
    },
    Sparse {
        chunks: &'a [ColChunk<T>],
        idx: isize,
        end_w: u16,
        max_c: u32,
        cur_word: u32,
        cur_bits: u64,
    },
}

impl<'a, T> Iterator for PageColIdxRevIter<'a, T> {
    type Item = u32;

    #[inline]
    fn next(&mut self) -> Option<u32> {
        match self {
            Self::Empty => None,
            Self::Dense { words, word } => {
                while *word >= 0 {
                    let bits = &mut words[*word as usize];
                    if *bits != 0 {
                        let bit_idx = 63 - bits.leading_zeros();
                        *bits &= !(1u64 << bit_idx);
                        return Some(*word as u32 * 64 + bit_idx);
                    }
                    *word -= 1;
                }
                None
            }
            Self::Sparse {
                chunks,
                idx,
                end_w,
                max_c,
                cur_word,
                cur_bits,
            } => loop {
                if *cur_bits != 0 {
                    let bit_idx = 63 - cur_bits.leading_zeros();
                    *cur_bits &= !(1u64 << bit_idx);
                    return Some(*cur_word * 64 + bit_idx);
                }
                if *idx < 0 {
                    return None;
                }
                let ch = &chunks[*idx as usize];
                *idx -= 1;
                let mut bits = ch.mask;
                if ch.word == *end_w {
                    let hb = *max_c % 64;
                    if hb < 63 {
                        bits &= (1u64 << (hb + 1)) - 1;
                    }
                }
                *cur_word = ch.word as u32;
                *cur_bits = bits;
            },
        }
    }
}

pub(crate) enum PageColEntriesIter<'a, T> {
    Empty,
    Dense {
        slots: &'a [Option<Arc<T>>],
        words: [u64; 4],
        word: usize,
        end_w: usize,
    },
    Sparse {
        chunks: &'a [ColChunk<T>],
        idx: usize,
        start_w: u16,
        end_w: u16,
        c1: u32,
        c2: u32,
        cur_chunk: usize,
        cur_bits: u64,
        cur_rank: usize,
    },
}

impl<'a, T> Iterator for PageColEntriesIter<'a, T> {
    type Item = (u32, &'a Arc<T>);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Empty => None,
            Self::Dense {
                slots,
                words,
                word,
                end_w,
            } => {
                while *word <= *end_w {
                    let bits = &mut words[*word];
                    if *bits != 0 {
                        let tz = bits.trailing_zeros();
                        *bits &= *bits - 1;
                        let col = *word as u32 * 64 + tz;
                        if let Some(Some(arc)) = slots.get(col as usize) {
                            return Some((col, arc));
                        }
                    } else {
                        *word += 1;
                    }
                }
                None
            }
            Self::Sparse {
                chunks,
                idx,
                start_w,
                end_w,
                c1,
                c2,
                cur_chunk,
                cur_bits,
                cur_rank,
            } => loop {
                if *cur_bits != 0 {
                    let tz = cur_bits.trailing_zeros();
                    *cur_bits &= *cur_bits - 1;
                    let ch = &chunks[*cur_chunk];
                    let r = *cur_rank;
                    *cur_rank = r + 1;
                    return Some((ch.word as u32 * 64 + tz, &ch.slabs[r]));
                }
                let ch_i = *idx;
                let ch = chunks.get(ch_i)?;
                if ch.word > *end_w {
                    return None;
                }
                *idx = ch_i + 1;
                let mut bits = ch.mask;
                let rank0 = if ch.word == *start_w {
                    let lo_bit = *c1 % 64;
                    let below_mask = (1u64 << lo_bit) - 1;
                    bits &= !below_mask;
                    (ch.mask & below_mask).count_ones() as usize
                } else {
                    0
                };
                if ch.word == *end_w {
                    let hb = *c2 % 64;
                    if hb < 63 {
                        bits &= (1u64 << (hb + 1)) - 1;
                    }
                }
                *cur_chunk = ch_i;
                *cur_bits = bits;
                *cur_rank = rank0;
            },
        }
    }
}

/// Page-level style container mirroring `Page`: compact `PageCols<StyleColumn>`.
#[derive(Clone, Debug, Default)]
pub(crate) struct StylePage {
    pub(crate) cols: PageCols<StyleColumn>,
}

impl PartialEq for StylePage {
    fn eq(&self, other: &Self) -> bool {
        match (&self.cols, &other.cols) {
            (
                PageCols::Dense { nonempty: na, .. },
                PageCols::Dense { nonempty: nb, .. },
            ) => {
                if na != nb {
                    return false;
                }
            }
            (PageCols::Sparse { chunks: ca }, PageCols::Sparse { chunks: cb }) => {
                if ca.len() != cb.len()
                    || ca
                        .iter()
                        .zip(cb.iter())
                        .any(|(x, y)| x.word != y.word || x.mask != y.mask)
                {
                    return false;
                }
            }
            _ => return false, // Canonical invariant: Dense (<256) vs Sparse (>=256) never equal.
        }
        let mut ia = self.cols.iter_entries();
        let mut ib = other.cols.iter_entries();
        loop {
            match (ia.next(), ib.next()) {
                (Some((ca, x)), Some((cb, y))) => {
                    if ca != cb || (!Arc::ptr_eq(x, y) && x != y) {
                        return false;
                    }
                }
                (None, None) => return true,
                _ => return false,
            }
        }
    }
}

impl Eq for StylePage {}

impl StylePage {
    #[inline]
    pub(crate) fn get_col(&self, c: u32) -> Option<&Arc<StyleColumn>> {
        self.cols.get(c)
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.cols.is_empty()
    }

    #[inline]
    fn col_count(&self) -> usize {
        self.cols.col_count()
    }

    #[inline]
    fn max_col(&self) -> Option<u32> {
        self.cols.max_col()
    }

    #[inline]
    fn set_col(&mut self, c: u32, col: Arc<StyleColumn>) -> usize {
        let prev = self.cols.set(c, col);
        prev.as_ref().map_or(0, |s| s.len())
    }

    #[inline]
    fn remove_col(&mut self, c: u32) -> Option<Arc<StyleColumn>> {
        self.cols.remove(c)
    }

    #[inline]
    pub(crate) fn iter_nonempty_cols(&self, c1: u32, c2: u32) -> PageColIdxIter<'_, StyleColumn> {
        self.cols.iter_nonempty_cols(c1, c2)
    }
}

/// Explicit styles, including style zero overriding a row or column default.
/// Mirrors `Store`'s direct-indexed page directory (`< 8192` pages = 2.09M rows) +
/// `page_bits` bitmap for zero-hash O(1) lookups and page-bounded range queries.
/// Each column page either stores a single uniform style ID for all 256 rows
/// or packs its sparse `u16` IDs in row order using a 256-bit occupancy bitmap.
#[derive(Clone, Debug, Default)]
pub struct CellStyles {
    pages: Vec<Option<Arc<StylePage>>>,
    page_bits: Vec<u64>,
    far_pages: Option<Box<BTreeMap<u32, Arc<StylePage>>>>,
    pub(crate) version: CellVersion,
    len: usize,
}

impl PartialEq for CellStyles {
    fn eq(&self, other: &Self) -> bool {
        if self.version == other.version {
            return true;
        }
        if self.len != other.len || self.page_bits != other.page_bits {
            return false;
        }
        for (pi, a) in self.iter_direct_pages_in(0, DIRECT_PAGE_LIMIT - 1) {
            let Some(b) = other.page(pi) else {
                return false;
            };
            if !Arc::ptr_eq(a, b) && a != b {
                return false;
            }
        }
        match (&self.far_pages, &other.far_pages) {
            (None, None) => true,
            (Some(a), None) => a.is_empty(),
            (None, Some(b)) => b.is_empty(),
            (Some(a), Some(b)) => {
                a.len() == b.len()
                    && a.iter().all(|(k, va)| {
                        b.get(k)
                            .is_some_and(|vb| Arc::ptr_eq(va, vb) || va == vb)
                    })
            }
        }
    }
}

impl Eq for CellStyles {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum StyleColumn {
    /// All 256 rows in this `(page, col)` share the exact same explicit style ID.
    Uniform(u16),
    Sparse {
        rows: [u64; 4],
        ids: Vec<u16>,
    },
}

impl Default for StyleColumn {
    fn default() -> Self {
        Self::Sparse {
            rows: [0; 4],
            ids: Vec::new(),
        }
    }
}

impl StyleColumn {
    #[inline]
    fn sparse_position(rows: &[u64; 4], offset: u32) -> (usize, u64, usize) {
        let word = (offset / 64) as usize;
        let bit = 1u64 << (offset % 64);
        let rank = rows[..word].iter().map(|w| w.count_ones()).sum::<u32>()
            + (rows[word] & (bit - 1)).count_ones();
        (word, bit, rank as usize)
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Uniform(_) => PAGE_ROWS as usize,
            Self::Sparse { ids, .. } => ids.len(),
        }
    }

    #[inline]
    pub(crate) fn is_uniform(&self) -> bool {
        matches!(self, Self::Uniform(_))
    }

    #[inline]
    pub(crate) fn row_mask(&self) -> [u64; 4] {
        match self {
            Self::Uniform(_) => [u64::MAX; 4],
            Self::Sparse { rows, .. } => *rows,
        }
    }

    #[inline]
    pub(crate) fn get(&self, offset: u32) -> Option<&u16> {
        match self {
            Self::Uniform(id) => Some(id),
            Self::Sparse { rows, ids } => {
                let (word, bit, rank) = Self::sparse_position(rows, offset);
                (rows[word] & bit != 0).then(|| &ids[rank])
            }
        }
    }

    pub(crate) fn from_dense(slice: &[Option<u16>]) -> Option<Arc<Self>> {
        debug_assert!(slice.len() <= PAGE_ROWS as usize);
        if slice.len() == PAGE_ROWS as usize
            && let Some(first) = slice[0]
            && slice.iter().all(|&x| x == Some(first))
        {
            return Some(Arc::new(Self::Uniform(first)));
        }
        let mut rows = [0u64; 4];
        let mut ids = Vec::new();
        for (i, &opt) in slice.iter().enumerate() {
            if let Some(id) = opt {
                rows[i / 64] |= 1u64 << (i % 64);
                ids.push(id);
            }
        }
        if ids.is_empty() {
            None
        } else {
            Some(Arc::new(Self::Sparse { rows, ids }))
        }
    }

    fn insert(&mut self, offset: u32, id: u16) -> Option<u16> {
        match self {
            Self::Uniform(cur) => {
                let old = *cur;
                if old == id {
                    return Some(old);
                }
                let mut ids = vec![old; PAGE_ROWS as usize];
                ids[offset as usize] = id;
                *self = Self::Sparse {
                    rows: [u64::MAX; 4],
                    ids,
                };
                Some(old)
            }
            Self::Sparse { rows, ids } => {
                let (word, bit, rank) = Self::sparse_position(rows, offset);
                if rows[word] & bit != 0 {
                    let old = std::mem::replace(&mut ids[rank], id);
                    if *rows == [u64::MAX; 4] && ids.iter().all(|&x| x == id) {
                        *self = Self::Uniform(id);
                    }
                    return Some(old);
                }
                rows[word] |= bit;
                ids.insert(rank, id);
                if *rows == [u64::MAX; 4] && ids.iter().all(|&x| x == id) {
                    *self = Self::Uniform(id);
                }
                None
            }
        }
    }

    /// Insert `id` for all offsets in `lo..=hi` in a single pass. Returns newly added cell count.
    fn insert_range(&mut self, lo: u32, hi: u32, id: u16) -> usize {
        debug_assert!(lo <= hi && hi < PAGE_ROWS);
        if lo == 0 && hi == PAGE_ROWS - 1 {
            let prev = self.len();
            *self = Self::Uniform(id);
            return PAGE_ROWS as usize - prev;
        }
        match self {
            Self::Uniform(cur) => {
                let old = *cur;
                if old == id {
                    return 0;
                }
                let mut ids = vec![old; PAGE_ROWS as usize];
                ids[lo as usize..=hi as usize].fill(id);
                *self = Self::Sparse {
                    rows: [u64::MAX; 4],
                    ids,
                };
                0
            }
            Self::Sparse { rows, ids } => {
                let m = row_range_mask(lo, hi);
                let added: usize = (0..4)
                    .map(|w| (m[w] & !rows[w]).count_ones() as usize)
                    .sum();
                let lo_rank = count_bits_below(rows, lo);
                let after_hi_rank = count_bits_below(rows, hi + 1);
                let span = (hi - lo + 1) as usize;
                if added == 0 {
                    ids[lo_rank..lo_rank + span].fill(id);
                    if *rows == [u64::MAX; 4] && ids.iter().all(|&x| x == id) {
                        *self = Self::Uniform(id);
                    }
                    return 0;
                }
                let new_rows = [
                    rows[0] | m[0],
                    rows[1] | m[1],
                    rows[2] | m[2],
                    rows[3] | m[3],
                ];
                let mut new_ids = Vec::with_capacity(ids.len() + added);
                new_ids.extend_from_slice(&ids[..lo_rank]);
                new_ids.resize(lo_rank + span, id);
                new_ids.extend_from_slice(&ids[after_hi_rank..]);
                if new_rows == [u64::MAX; 4] && new_ids.iter().all(|&x| x == id) {
                    *self = Self::Uniform(id);
                } else {
                    *rows = new_rows;
                    *ids = new_ids;
                }
                added
            }
        }
    }

    fn remove(&mut self, offset: u32) -> (Option<u16>, bool) {
        match self {
            Self::Uniform(cur) => {
                let old = *cur;
                let mut rows = [u64::MAX; 4];
                rows[(offset / 64) as usize] &= !(1u64 << (offset % 64));
                let ids = vec![old; (PAGE_ROWS - 1) as usize];
                *self = Self::Sparse { rows, ids };
                (Some(old), false)
            }
            Self::Sparse { rows, ids } => {
                let (word, bit, rank) = Self::sparse_position(rows, offset);
                if rows[word] & bit == 0 {
                    return (None, ids.is_empty());
                }
                rows[word] &= !bit;
                let old = ids.remove(rank);
                (Some(old), ids.is_empty())
            }
        }
    }

    /// Remove all explicit entries in `lo..=hi`. Returns `(removed_count, is_now_empty, removed_mask)`.
    fn remove_range(&mut self, lo: u32, hi: u32) -> (usize, bool, [u64; 4]) {
        debug_assert!(lo <= hi && hi < PAGE_ROWS);
        let m = row_range_mask(lo, hi);
        if lo == 0 && hi == PAGE_ROWS - 1 {
            let mask = self.row_mask();
            let removed = self.len();
            *self = Self::default();
            return (removed, true, mask);
        }
        match self {
            Self::Uniform(cur) => {
                let old = *cur;
                let kept_rows = [!m[0], !m[1], !m[2], !m[3]];
                let removed = (hi - lo + 1) as usize;
                let kept = PAGE_ROWS as usize - removed;
                *self = Self::Sparse {
                    rows: kept_rows,
                    ids: vec![old; kept],
                };
                (removed, kept == 0, m)
            }
            Self::Sparse { rows, ids } => {
                let removed_mask = [
                    rows[0] & m[0],
                    rows[1] & m[1],
                    rows[2] & m[2],
                    rows[3] & m[3],
                ];
                let removed: usize = removed_mask
                    .iter()
                    .map(|w| w.count_ones() as usize)
                    .sum();
                if removed == 0 {
                    return (0, ids.is_empty(), [0; 4]);
                }
                let lo_rank = count_bits_below(rows, lo);
                let after_hi_rank = count_bits_below(rows, hi + 1);
                ids.drain(lo_rank..after_hi_rank);
                for w in 0..4 {
                    rows[w] &= !m[w];
                }
                (removed, ids.is_empty(), removed_mask)
            }
        }
    }

    /// Bitmask of row offsets within this 256-row slab where `self.get(r) != other.get(r)`.
    fn diff_mask(&self, other: &Self) -> [u64; 4] {
        match (self, other) {
            (Self::Uniform(a), Self::Uniform(b)) => {
                if a == b {
                    [0; 4]
                } else {
                    [u64::MAX; 4]
                }
            }
            (Self::Uniform(u), Self::Sparse { rows, ids })
            | (Self::Sparse { rows, ids }, Self::Uniform(u)) => {
                let mut mask = [!rows[0], !rows[1], !rows[2], !rows[3]];
                let mut idx = 0usize;
                for (w, &bits_orig) in rows.iter().enumerate() {
                    let mut bits = bits_orig;
                    while bits != 0 {
                        let tz = bits.trailing_zeros();
                        bits &= bits - 1;
                        if ids[idx] != *u {
                            mask[w] |= 1u64 << tz;
                        }
                        idx += 1;
                    }
                }
                mask
            }
            (
                Self::Sparse {
                    rows: ra,
                    ids: ia,
                },
                Self::Sparse {
                    rows: rb,
                    ids: ib,
                },
            ) => {
                let mut mask = [
                    ra[0] ^ rb[0],
                    ra[1] ^ rb[1],
                    ra[2] ^ rb[2],
                    ra[3] ^ rb[3],
                ];
                let mut pa = 0usize;
                let mut pb = 0usize;
                for w in 0..4 {
                    let mut union = ra[w] | rb[w];
                    while union != 0 {
                        let tz = union.trailing_zeros();
                        let bit = 1u64 << tz;
                        union &= union - 1;
                        let ha = (ra[w] & bit) != 0;
                        let hb = (rb[w] & bit) != 0;
                        match (ha, hb) {
                            (true, true) => {
                                if ia[pa] != ib[pb] {
                                    mask[w] |= bit;
                                }
                                pa += 1;
                                pb += 1;
                            }
                            (true, false) => pa += 1,
                            (false, true) => pb += 1,
                            (false, false) => {}
                        }
                    }
                }
                mask
            }
        }
    }

    #[inline]
    fn max_offset(&self) -> Option<u32> {
        match self {
            Self::Uniform(_) => Some(PAGE_ROWS - 1),
            Self::Sparse { rows, .. } => {
                for w in (0..4).rev() {
                    if rows[w] != 0 {
                        let bit = 63 - rows[w].leading_zeros();
                        return Some(w as u32 * 64 + bit);
                    }
                }
                None
            }
        }
    }

    fn iter_entries<'a>(&'a self, p: u32, col: u32) -> StyleColumnIter<'a> {
        self.iter_entries_in(p, col, 0, PAGE_ROWS - 1)
    }

    fn iter_entries_in<'a>(&'a self, p: u32, col: u32, lo: u32, hi: u32) -> StyleColumnIter<'a> {
        let base = p * PAGE_ROWS;
        let hi = hi.min(PAGE_ROWS - 1);
        if lo > hi {
            return StyleColumnIter::Sparse {
                base,
                col,
                rows: [0; 4],
                word: 4,
                ids: [].iter(),
            };
        }
        match self {
            Self::Uniform(id) => StyleColumnIter::Uniform {
                base,
                col,
                off: lo,
                end: hi + 1,
                id,
            },
            Self::Sparse { rows, ids } => {
                let m = row_range_mask(lo, hi);
                let masked = [
                    rows[0] & m[0],
                    rows[1] & m[1],
                    rows[2] & m[2],
                    rows[3] & m[3],
                ];
                let lo_rank = count_bits_below(rows, lo);
                StyleColumnIter::Sparse {
                    base,
                    col,
                    rows: masked,
                    word: (lo / 64) as usize,
                    ids: ids[lo_rank..].iter(),
                }
            }
        }
    }
}

enum StyleColumnIter<'a> {
    Uniform {
        base: u32,
        col: u32,
        off: u32,
        end: u32,
        id: &'a u16,
    },
    Sparse {
        base: u32,
        col: u32,
        rows: [u64; 4],
        word: usize,
        ids: std::slice::Iter<'a, u16>,
    },
}

impl<'a> Iterator for StyleColumnIter<'a> {
    type Item = (CellRef, &'a u16);

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Uniform {
                base,
                col,
                off,
                end,
                id,
            } => {
                if *off >= *end {
                    return None;
                }
                let r = *base + *off;
                *off += 1;
                Some((CellRef::new(r, *col), *id))
            }
            Self::Sparse {
                base,
                col,
                rows,
                word,
                ids,
            } => {
                while *word < 4 {
                    let bits = &mut rows[*word];
                    if *bits != 0 {
                        let tz = bits.trailing_zeros();
                        *bits &= *bits - 1;
                        let id = ids.next()?;
                        return Some((CellRef::new(*base + *word as u32 * 64 + tz, *col), id));
                    }
                    *word += 1;
                }
                None
            }
        }
    }
}

impl CellStyles {
    #[inline]
    pub fn version(&self) -> &CellVersion {
        &self.version
    }

    #[inline]
    pub(crate) fn page(&self, pi: u32) -> Option<&Arc<StylePage>> {
        if pi < DIRECT_PAGE_LIMIT {
            self.pages.get(pi as usize)?.as_ref()
        } else {
            self.far_pages.as_ref()?.get(&pi)
        }
    }

    #[inline]
    pub(crate) fn page_col(&self, pi: u32, col: u32) -> Option<&Arc<StyleColumn>> {
        self.page(pi)?.get_col(col)
    }

    /// Returns `true` if any explicit cell style exists in column `col` within `[r1, r2]`.
    pub fn has_any_in_col_range(&self, r1: u32, r2: u32, col: u32) -> bool {
        if r1 > r2 || self.is_empty() {
            return false;
        }
        let p1 = r1 / PAGE_ROWS;
        let p2 = r2 / PAGE_ROWS;
        for pi in p1..=p2 {
            if let Some(page) = self.page(pi)
                && page.cols.has_col(col)
            {
                return true;
            }
        }
        false
    }

    #[inline]
    fn set_page_bit(&mut self, pi: u32) {
        if pi < DIRECT_PAGE_LIMIT {
            let w = (pi / 64) as usize;
            if self.page_bits.len() <= w {
                self.page_bits.resize(w + 1, 0);
            }
            self.page_bits[w] |= 1u64 << (pi % 64);
        }
    }

    #[inline]
    fn clear_page_bit(&mut self, pi: u32) {
        if pi < DIRECT_PAGE_LIMIT {
            let w = (pi / 64) as usize;
            if let Some(word) = self.page_bits.get_mut(w) {
                *word &= !(1u64 << (pi % 64));
                while self.page_bits.last() == Some(&0) {
                    self.page_bits.pop();
                }
            }
        }
    }

    #[inline]
    fn page_mut_or_insert(&mut self, pi: u32) -> &mut StylePage {
        if pi < DIRECT_PAGE_LIMIT {
            let idx = pi as usize;
            if self.pages.len() <= idx {
                self.pages.resize(idx + 1, None);
            }
            self.set_page_bit(pi);
            let arc = self.pages[idx].get_or_insert_with(|| Arc::new(StylePage::default()));
            Arc::make_mut(arc)
        } else {
            let map = self.far_pages.get_or_insert_with(|| Box::new(BTreeMap::new()));
            let arc = map
                .entry(pi)
                .or_insert_with(|| Arc::new(StylePage::default()));
            Arc::make_mut(arc)
        }
    }

    #[inline]
    fn page_mut_existing(&mut self, pi: u32) -> Option<&mut StylePage> {
        if pi < DIRECT_PAGE_LIMIT {
            let arc = self.pages.get_mut(pi as usize)?.as_mut()?;
            Some(Arc::make_mut(arc))
        } else {
            let arc = self.far_pages.as_mut()?.get_mut(&pi)?;
            Some(Arc::make_mut(arc))
        }
    }

    #[inline]
    fn insert_page_arc(&mut self, pi: u32, page: Arc<StylePage>) {
        if page.is_empty() {
            self.remove_page(pi);
            return;
        }
        if pi < DIRECT_PAGE_LIMIT {
            let idx = pi as usize;
            if self.pages.len() <= idx {
                self.pages.resize(idx + 1, None);
            }
            self.pages[idx] = Some(page);
            self.set_page_bit(pi);
        } else {
            self.far_pages
                .get_or_insert_with(|| Box::new(BTreeMap::new()))
                .insert(pi, page);
        }
    }

    #[inline]
    fn remove_page(&mut self, pi: u32) {
        if pi < DIRECT_PAGE_LIMIT {
            if let Some(slot) = self.pages.get_mut(pi as usize) {
                *slot = None;
            }
            self.clear_page_bit(pi);
        } else if let Some(map) = self.far_pages.as_mut() {
            map.remove(&pi);
            if map.is_empty() {
                self.far_pages = None;
            }
        }
    }

    fn iter_direct_pages_in(
        &self,
        p1: u32,
        p2: u32,
    ) -> impl Iterator<Item = (u32, &Arc<StylePage>)> + '_ {
        let direct_hi = p2.min(DIRECT_PAGE_LIMIT - 1);
        let total_words = self.page_bits.len();
        let start_w = (p1 / 64) as usize;
        let end_w = (direct_hi / 64) as usize;
        let direct_range = if p1 <= direct_hi && start_w < total_words {
            start_w..=end_w.min(total_words - 1)
        } else {
            1..=0
        };
        direct_range.flat_map(move |w| {
            let mut bits = self.page_bits[w];
            if w == start_w {
                bits &= !0u64 << (p1 % 64);
            }
            if w == end_w {
                let hi = direct_hi % 64;
                if hi < 63 {
                    bits &= (1u64 << (hi + 1)) - 1;
                }
            }
            std::iter::from_fn(move || {
                while bits != 0 {
                    let tz = bits.trailing_zeros();
                    bits &= bits - 1;
                    let pi = w as u32 * 64 + tz;
                    if let Some(Some(page)) = self.pages.get(pi as usize) {
                        return Some((pi, page));
                    }
                }
                None
            })
        })
    }

    pub(crate) fn iter_pages_in(
        &self,
        p1: u32,
        p2: u32,
    ) -> impl Iterator<Item = (u32, &Arc<StylePage>)> + '_ {
        let direct = self.iter_direct_pages_in(p1, p2);
        let far = self
            .far_pages
            .as_deref()
            .filter(move |_| p1 <= p2 && p2 >= DIRECT_PAGE_LIMIT)
            .into_iter()
            .flat_map(move |map| {
                map.range(p1.max(DIRECT_PAGE_LIMIT)..=p2)
                    .map(|(&pi, page)| (pi, page))
            });
        direct.chain(far)
    }

    pub(crate) fn iter_pages(&self) -> impl Iterator<Item = (u32, &Arc<StylePage>)> + '_ {
        self.iter_pages_in(0, u32::MAX)
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn page_count(&self) -> usize {
        self.iter_pages().map(|(_, p)| p.col_count()).sum()
    }

    pub fn uniform_page_count(&self) -> usize {
        self.iter_pages()
            .map(|(_, p)| {
                p.iter_nonempty_cols(0, u32::MAX)
                    .filter(|&c| p.get_col(c).is_some_and(|sc| sc.is_uniform()))
                    .count()
            })
            .sum()
    }

    #[inline]
    pub fn get(&self, key: &CellRef) -> Option<&u16> {
        if self.len == 0 {
            return None;
        }
        let col = self.page_col(key.row / PAGE_ROWS, key.col)?;
        col.get(key.row % PAGE_ROWS)
    }

    pub fn insert(&mut self, key: CellRef, id: u16) -> Option<u16> {
        let pi = key.row / PAGE_ROWS;
        let offset = key.row % PAGE_ROWS;
        if let Some(existing) = self.page_col(pi, key.col) {
            if existing.get(offset) == Some(&id) {
                return Some(id);
            }
        }
        self.version.advance();
        let page = self.page_mut_or_insert(pi);
        let slot = page
            .cols
            .get_or_insert_with(key.col, || Arc::new(StyleColumn::default()));
        let old = Arc::make_mut(slot).insert(offset, id);
        if old.is_none() {
            self.len += 1;
        }
        old
    }

    /// Batch-insert style `id` across `[r1..=r2, c1..=c2]`.
    /// Complete 256-row column pages share a single `Arc<StyleColumn::Uniform(id)>`!
    pub fn insert_rect(&mut self, r1: u32, c1: u32, r2: u32, c2: u32, id: u16) {
        if r1 > r2 || c1 > c2 {
            return;
        }
        self.version.advance();
        let first_p = r1 / PAGE_ROWS;
        let last_p = r2 / PAGE_ROWS;
        let uniform = Arc::new(StyleColumn::Uniform(id));
        for p in first_p..=last_p {
            let base = p * PAGE_ROWS;
            let lo = r1.saturating_sub(base);
            let hi = (r2 - base).min(PAGE_ROWS - 1);
            let page = self.page_mut_or_insert(p);
            let mut delta: isize = 0;
            if lo == 0 && hi == PAGE_ROWS - 1 {
                for col in c1..=c2 {
                    let prev_len = page.set_col(col, uniform.clone());
                    delta += PAGE_ROWS as isize - prev_len as isize;
                }
            } else {
                for col in c1..=c2 {
                    let slot = page
                        .cols
                        .get_or_insert_with(col, || Arc::new(StyleColumn::default()));
                    if let StyleColumn::Uniform(cur) = slot.as_ref()
                        && *cur == id
                    {
                        continue;
                    }
                    let col_mut = Arc::make_mut(slot);
                    let added = col_mut.insert_range(lo, hi, id);
                    delta += added as isize;
                    if let StyleColumn::Uniform(cur) = col_mut
                        && *cur == id
                    {
                        *slot = uniform.clone();
                    }
                }
            }
            self.len = (self.len as isize + delta) as usize;
        }
    }

    pub fn remove(&mut self, key: &CellRef) -> Option<u16> {
        self.get(key)?;
        let pi = key.row / PAGE_ROWS;
        let page = self.page_mut_existing(pi)?;
        let slot = page.cols.get_mut(key.col)?;
        let (old, empty) = Arc::make_mut(slot).remove(key.row % PAGE_ROWS);
        if old.is_some() {
            if empty {
                page.remove_col(key.col);
                if page.is_empty() {
                    self.remove_page(pi);
                }
            }
            self.len -= 1;
            self.version.advance();
        }
        old
    }

    /// Page-level removal of all explicit styles inside `[r1..=r2, c1..=c2]` in
    /// `O(occupied style pages & cols in rect)` time. Returns number of removed cells.
    pub fn remove_rect(&mut self, r1: u32, c1: u32, r2: u32, c2: u32) -> usize {
        self.remove_rect_inner(r1, c1, r2, c2, None)
    }

    /// Same as `remove_rect`, recording every actually removed cell into `journal`
    /// using 256-bit word masks without per-cell decoding.
    pub(crate) fn remove_rect_recording(
        &mut self,
        r1: u32,
        c1: u32,
        r2: u32,
        c2: u32,
        journal: &mut CellJournal,
    ) -> usize {
        self.remove_rect_inner(r1, c1, r2, c2, Some(journal))
    }

    fn remove_rect_inner(
        &mut self,
        r1: u32,
        c1: u32,
        r2: u32,
        c2: u32,
        mut journal: Option<&mut CellJournal>,
    ) -> usize {
        if r1 > r2 || c1 > c2 || self.len == 0 {
            return 0;
        }
        let first_p = r1 / PAGE_ROWS;
        let last_p = r2 / PAGE_ROWS;
        let hit_pages: Vec<u32> = self
            .iter_pages_in(first_p, last_p)
            .filter(|(_, page)| page.iter_nonempty_cols(c1, c2).next().is_some())
            .map(|(pi, _)| pi)
            .collect();
        if hit_pages.is_empty() {
            return 0;
        }
        let mut total_removed = 0usize;
        for pi in hit_pages {
            let base = pi * PAGE_ROWS;
            let lo = r1.saturating_sub(base);
            let hi = (r2 - base).min(PAGE_ROWS - 1);
            let full_page = lo == 0 && hi == PAGE_ROWS - 1;
            let Some(page) = self.page_mut_existing(pi) else {
                continue;
            };
            let cols: Vec<u32> = page.iter_nonempty_cols(c1, c2).collect();
            for col in cols {
                if full_page {
                    if let Some(old) = page.remove_col(col) {
                        if let Some(j) = journal.as_deref_mut() {
                            j.or_page_mask(pi, col, old.row_mask());
                        }
                        total_removed += old.len();
                    }
                } else if let Some(slot) = page.cols.get_mut(col) {
                    let (removed, empty, mask) = Arc::make_mut(slot).remove_range(lo, hi);
                    if removed > 0 {
                        if let Some(j) = journal.as_deref_mut() {
                            j.or_page_mask(pi, col, mask);
                        }
                        total_removed += removed;
                    }
                    if empty {
                        page.remove_col(col);
                    }
                }
            }
            if page.is_empty() {
                self.remove_page(pi);
            }
        }
        if total_removed > 0 {
            self.len -= total_removed;
            self.version.advance();
        }
        total_removed
    }

    /// Maximum `(row, col)` among all explicit cell styles in `O(style_pages)` time.
    pub fn max_coords(&self) -> Option<(u32, u32)> {
        if self.len == 0 {
            return None;
        }
        let mut max_r = 0u32;
        let mut max_c = 0u32;
        let mut any = false;
        let highest_page = self
            .far_pages
            .as_deref()
            .and_then(|m| m.iter().next_back().map(|(&pi, p)| (pi, p)))
            .or_else(|| {
                for w in (0..self.page_bits.len()).rev() {
                    if self.page_bits[w] != 0 {
                        let bit = 63 - self.page_bits[w].leading_zeros();
                        let pi = w as u32 * 64 + bit;
                        if let Some(Some(p)) = self.pages.get(pi as usize) {
                            return Some((pi, p));
                        }
                    }
                }
                None
            });
        if let Some((pi, page)) = highest_page {
            let base = pi * PAGE_ROWS;
            for c in page.iter_nonempty_cols(0, u32::MAX) {
                if let Some(off) = page.get_col(c).and_then(|sc| sc.max_offset()) {
                    let r = base + off;
                    if !any || r > max_r {
                        max_r = r;
                    }
                    any = true;
                }
            }
        }
        for (_, page) in self.iter_pages() {
            if let Some(c) = page.max_col() {
                if !any || c > max_c {
                    max_c = c;
                }
                any = true;
            }
        }
        any.then_some((max_r, max_c))
    }

    /// Iterate `(CellRef, style_id)` inside `rect = (r1, c1, r2, c2)` scanning ONLY intersecting pages and columns.
    pub fn iter_rect(
        &self,
        (r1, c1, r2, c2): (u32, u32, u32, u32),
    ) -> impl Iterator<Item = (CellRef, u16)> + '_ {
        let valid = r1 <= r2 && c1 <= c2 && self.len > 0;
        let p1 = if valid { r1 / PAGE_ROWS } else { 1 };
        let p2 = if valid { r2 / PAGE_ROWS } else { 0 };
        self.iter_pages_in(p1, p2).flat_map(move |(pi, page)| {
            let base = pi * PAGE_ROWS;
            let lo = r1.saturating_sub(base);
            let hi = (r2 - base).min(PAGE_ROWS - 1);
            page.iter_nonempty_cols(c1, c2).flat_map(move |col| {
                page.get_col(col)
                    .into_iter()
                    .flat_map(move |sc| sc.iter_entries_in(pi, col, lo, hi).map(|(k, &id)| (k, id)))
            })
        })
    }

    /// Visit sparse entries individually and uniform column pages in one run.
    pub(crate) fn visit_column_style_runs(&self, mut visit: impl FnMut(u32, u32, u32, u16)) {
        for (pi, page) in self.iter_pages() {
            for (col, slab) in page.cols.iter_entries() {
                match slab.as_ref() {
                    StyleColumn::Uniform(id) => visit(col, pi * PAGE_ROWS, (pi + 1) * PAGE_ROWS - 1, *id),
                    sparse => {
                        for (key, &id) in sparse.iter_entries_in(pi, col, 0, PAGE_ROWS - 1) {
                            visit(col, key.row, key.row, id);
                        }
                    }
                }
            }
        }
    }

    /// Visit style runs intersecting `rect = (r1, c1, r2, c2)`.
    /// Uniform pages emit one `(col, r_lo, r_hi, style_id)` run in O(1);
    /// sparse pages emit each present `(col, row, row, style_id)` in `r_lo..=r_hi`.
    pub fn visit_rect_style_runs(
        &self,
        (r1, c1, r2, c2): (u32, u32, u32, u32),
        mut visit: impl FnMut(u32, u32, u32, u16) -> std::ops::ControlFlow<()>,
    ) {
        if r1 > r2 || c1 > c2 || self.len == 0 {
            return;
        }
        let p1 = r1 / PAGE_ROWS;
        let p2 = r2 / PAGE_ROWS;
        for (pi, page) in self.iter_pages_in(p1, p2) {
            let base = pi * PAGE_ROWS;
            let lo = r1.saturating_sub(base);
            let hi = (r2 - base).min(PAGE_ROWS - 1);
            for col in page.iter_nonempty_cols(c1, c2) {
                let Some(slab) = page.get_col(col) else {
                    continue;
                };
                match slab.as_ref() {
                    StyleColumn::Uniform(id) => {
                        if visit(col, base + lo, base + hi, *id).is_break() {
                            return;
                        }
                    }
                    sparse => {
                        for (key, &id) in sparse.iter_entries_in(pi, col, lo, hi) {
                            if visit(col, key.row, key.row, id).is_break() {
                                return;
                            }
                        }
                    }
                }
            }
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = (CellRef, &u16)> {
        self.iter_from(true, 0)
    }

    pub(crate) fn iter_from(&self, rows: bool, at: u32) -> impl Iterator<Item = (CellRef, &u16)> {
        let p1 = if rows { at / PAGE_ROWS } else { 0 };
        let c1 = if rows { 0 } else { at };
        self.iter_pages_in(p1, u32::MAX).flat_map(move |(pi, page)| {
            let base = pi * PAGE_ROWS;
            let lo = if rows { at.saturating_sub(base) } else { 0 };
            page.iter_nonempty_cols(c1, u32::MAX).flat_map(move |col| {
                page.get_col(col)
                    .into_iter()
                    .flat_map(move |sc| sc.iter_entries_in(pi, col, lo, PAGE_ROWS - 1))
            })
        })
    }

    /// Re-key complete style pages when possible, leaving untouched prefix pages (`< at / PAGE_ROWS`)
    /// in place in `O(1)` and repacking non-aligned pages in parallel without per-cell hash/page lookups.
    pub(crate) fn remap_axis(&mut self, rows: bool, at: u32, map: impl Fn(u32) -> Option<u32>) {
        if self.len == 0 {
            return;
        }
        let first_pi = if rows { at / PAGE_ROWS } else { 0 };
        if rows && self.iter_pages_in(first_pi, u32::MAX).next().is_none() {
            return;
        }
        if !rows
            && self
                .iter_pages()
                .all(|(_, p)| p.iter_nonempty_cols(at, u32::MAX).next().is_none())
        {
            return;
        }
        self.version.advance();

        if !rows {
            let page_ids: Vec<u32> = self
                .iter_pages()
                .filter(|(_, p)| p.iter_nonempty_cols(at, u32::MAX).next().is_some())
                .map(|(pi, _)| pi)
                .collect();
            for pi in page_ids {
                let Some(page) = self.page_mut_existing(pi) else {
                    continue;
                };
                let old_entries = std::mem::take(&mut page.cols).into_entries();
                let mut new_cols = PageCols::default();
                let mut old_cnt = 0usize;
                let mut new_cnt = 0usize;
                for (c, sc) in old_entries {
                    old_cnt += sc.len();
                    if c < at {
                        new_cnt += sc.len();
                        new_cols.set(c, sc);
                    } else if let Some(nc) = map(c) {
                        new_cnt += sc.len();
                        new_cols.set(nc, sc);
                    }
                }
                page.cols = new_cols;
                let empty = page.is_empty();
                self.len = self.len - old_cnt + new_cnt;
                if empty {
                    self.remove_page(pi);
                }
            }
            return;
        }

        // Extract only pages `>= first_pi`, leaving all prefix pages untouched in O(1)!
        let mut source_pages: Vec<(u32, Arc<StylePage>)> = Vec::new();
        if first_pi < DIRECT_PAGE_LIMIT && !self.page_bits.is_empty() {
            let start_w = (first_pi / 64) as usize;
            for w in start_w..self.page_bits.len() {
                let mut bits = self.page_bits[w];
                if w == start_w {
                    let keep_mask = (1u64 << (first_pi % 64)) - 1;
                    let take_bits = bits & !keep_mask;
                    self.page_bits[w] = bits & keep_mask;
                    bits = take_bits;
                } else {
                    self.page_bits[w] = 0;
                }
                while bits != 0 {
                    let tz = bits.trailing_zeros();
                    bits &= bits - 1;
                    let pi = w as u32 * 64 + tz;
                    if let Some(slot) = self.pages.get_mut(pi as usize)
                        && let Some(page) = slot.take()
                    {
                        source_pages.push((pi, page));
                    }
                }
            }
            while self.page_bits.last() == Some(&0) {
                self.page_bits.pop();
            }
        }
        if let Some(mut far) = self.far_pages.take() {
            if first_pi <= DIRECT_PAGE_LIMIT {
                source_pages.extend(*far);
            } else {
                let tail = far.split_off(&first_pi);
                if !far.is_empty() {
                    self.far_pages = Some(far);
                }
                source_pages.extend(tail);
            }
        }
        if source_pages.is_empty() {
            return;
        }

        let mut split_sources: Vec<(u32, Arc<StylePage>, Vec<(std::ops::Range<u32>, u32, u32)>)> =
            Vec::new();
        for (pi, page_arc) in source_pages {
            let base = pi * PAGE_ROWS;
            let page_len: usize = page_arc
                .iter_nonempty_cols(0, u32::MAX)
                .filter_map(|c| page_arc.get_col(c))
                .map(|sc| sc.len())
                .sum();
            if base + PAGE_ROWS <= at {
                self.insert_page_arc(pi, page_arc);
                continue;
            }
            self.len -= page_len;
            if base >= at
                && let Some(target0) = map(base)
                && target0 % PAGE_ROWS == 0
                && map(base + PAGE_ROWS - 1) == Some(target0 + PAGE_ROWS - 1)
            {
                let dest = target0 / PAGE_ROWS;
                if self.page(dest).is_none() {
                    self.insert_page_arc(dest, page_arc);
                    self.len += page_len;
                    continue;
                }
            }
            let mut spans: Vec<(std::ops::Range<u32>, u32, u32)> = Vec::new();
            for r in 0..PAGE_ROWS {
                let Some(target) = map(base + r) else { continue };
                let (dest, offset) = (target / PAGE_ROWS, target % PAGE_ROWS);
                if let Some((source, pid, start)) = spans.last_mut()
                    && *pid == dest
                    && source.end == r
                    && *start + (source.end - source.start) == offset
                {
                    source.end += 1;
                } else {
                    spans.push((r..r + 1, dest, offset));
                }
            }
            if !spans.is_empty() {
                split_sources.push((pi, page_arc, spans));
            }
        }
        if split_sources.is_empty() {
            return;
        }

        // Group `(src_idx, src_range, dst_offset)` by `dest_pi` so every destination page is built independently.
        let mut dest_map: BTreeMap<u32, Vec<(usize, std::ops::Range<u32>, u32)>> = BTreeMap::new();
        for (src_idx, (_, _, spans)) in split_sources.iter().enumerate() {
            for (src_r, dest_pi, dst_off) in spans {
                dest_map
                    .entry(*dest_pi)
                    .or_default()
                    .push((src_idx, src_r.clone(), *dst_off));
            }
        }
        // Pull any pre-existing page at a destination index into `split_sources` as an identity source
        // so parallel workers build complete pages without merging afterwards.
        let dest_keys: Vec<u32> = dest_map.keys().copied().collect();
        for dpi in dest_keys {
            if let Some(existing) = self.page(dpi).cloned() {
                let existing_len: usize = existing
                    .iter_nonempty_cols(0, u32::MAX)
                    .filter_map(|c| existing.get_col(c))
                    .map(|sc| sc.len())
                    .sum();
                self.remove_page(dpi);
                self.len -= existing_len;
                let src_idx = split_sources.len();
                split_sources.push((dpi, existing, Vec::new()));
                dest_map
                    .get_mut(&dpi)
                    .unwrap()
                    .insert(0, (src_idx, 0..PAGE_ROWS, 0));
            }
        }
        let dest_plan: Vec<(u32, Vec<(usize, std::ops::Range<u32>, u32)>)> =
            dest_map.into_iter().collect();

        let build_dest = |dpi: u32, parts: &[(usize, std::ops::Range<u32>, u32)]| -> Option<(u32, Arc<StylePage>, usize)> {
            let mut cols_set: Vec<u32> = Vec::new();
            for &(src_idx, _, _) in parts {
                for c in split_sources[src_idx].1.iter_nonempty_cols(0, u32::MAX) {
                    cols_set.push(c);
                }
            }
            cols_set.sort_unstable();
            cols_set.dedup();
            if cols_set.is_empty() {
                return None;
            }
            let mut page_cols = PageCols::default();
            let mut page_total = 0usize;
            let disjoint_sorted = parts
                .windows(2)
                .all(|w| w[0].2 + (w[0].1.end - w[0].1.start) <= w[1].2);
            for col in cols_set {
                // Fast Uniform/identity preservation if a single full-page source covers all 256 rows
                if parts.len() == 1
                    && parts[0].1 == (0..PAGE_ROWS)
                    && parts[0].2 == 0
                    && let Some(sc) = split_sources[parts[0].0].1.get_col(col)
                {
                    page_total += sc.len();
                    page_cols.set(col, sc.clone());
                    continue;
                }
                if disjoint_sorted {
                    let mut uniform_arc: Option<(u16, &Arc<StyleColumn>)> = None;
                    let mut all_uniform_same = true;
                    let mut covered_rows = 0u32;
                    let mut dst_rows = [0u64; 4];
                    for &(src_idx, ref src_range, dst_off) in parts {
                        let Some(sc) = split_sources[src_idx].1.get_col(col) else {
                            all_uniform_same = false;
                            continue;
                        };
                        let len = src_range.end - src_range.start;
                        match sc.as_ref() {
                            StyleColumn::Uniform(sid) => {
                                let m = row_range_mask(dst_off, dst_off + len - 1);
                                for w in 0..4 {
                                    dst_rows[w] |= m[w];
                                }
                                covered_rows += len;
                                match uniform_arc {
                                    None => uniform_arc = Some((*sid, sc)),
                                    Some((prev_sid, _)) if prev_sid == *sid => {}
                                    _ => all_uniform_same = false,
                                }
                            }
                            StyleColumn::Sparse { rows, .. } => {
                                all_uniform_same = false;
                                or_shifted_bits(
                                    &mut dst_rows,
                                    rows,
                                    src_range.start as usize,
                                    len as usize,
                                    dst_off as usize,
                                );
                            }
                        }
                    }
                    if all_uniform_same
                        && covered_rows == PAGE_ROWS
                        && let Some((_, sc_arc)) = uniform_arc
                    {
                        page_total += PAGE_ROWS as usize;
                        page_cols.set(col, Arc::clone(sc_arc));
                        continue;
                    }
                    let total_ids = (dst_rows[0].count_ones()
                        + dst_rows[1].count_ones()
                        + dst_rows[2].count_ones()
                        + dst_rows[3].count_ones()) as usize;
                    if total_ids == 0 {
                        continue;
                    }
                    let mut dst_ids = Vec::<u16>::with_capacity(total_ids);
                    for &(src_idx, ref src_range, _) in parts {
                        let Some(sc) = split_sources[src_idx].1.get_col(col) else {
                            continue;
                        };
                        let len = (src_range.end - src_range.start) as usize;
                        match sc.as_ref() {
                            StyleColumn::Uniform(sid) => {
                                dst_ids.resize(dst_ids.len() + len, *sid);
                            }
                            StyleColumn::Sparse { rows, ids } => {
                                let lo_rank = count_bits_below(rows, src_range.start);
                                let hi_rank = count_bits_below(rows, src_range.end);
                                dst_ids.extend_from_slice(&ids[lo_rank..hi_rank]);
                            }
                        }
                    }
                    debug_assert_eq!(dst_ids.len(), total_ids);
                    let built = if dst_rows == [u64::MAX; 4]
                        && let Some(&first) = dst_ids.first()
                        && dst_ids.iter().all(|&x| x == first)
                    {
                        StyleColumn::Uniform(first)
                    } else {
                        StyleColumn::Sparse {
                            rows: dst_rows,
                            ids: dst_ids,
                        }
                    };
                    page_total += total_ids;
                    page_cols.set(col, Arc::new(built));
                    continue;
                }
                let mut col_sc = StyleColumn::default();
                for &(src_idx, ref src_range, dst_off) in parts {
                    let Some(sc) = split_sources[src_idx].1.get_col(col) else {
                        continue;
                    };
                    let len = src_range.end - src_range.start;
                    match sc.as_ref() {
                        StyleColumn::Uniform(sid) => {
                            col_sc.insert_range(dst_off, dst_off + len - 1, *sid);
                        }
                        StyleColumn::Sparse { rows, ids } => {
                            let m = row_range_mask(src_range.start, src_range.end - 1);
                            if (rows[0] & m[0]) == 0
                                && (rows[1] & m[1]) == 0
                                && (rows[2] & m[2]) == 0
                                && (rows[3] & m[3]) == 0
                            {
                                continue;
                            }
                            let mut rank = count_bits_below(rows, src_range.start);
                            for w in (src_range.start as usize / 64)..=((src_range.end - 1) as usize / 64) {
                                let mut bits = rows[w] & m[w];
                                while bits != 0 {
                                    let tz = bits.trailing_zeros();
                                    bits &= bits - 1;
                                    let src_ro = w as u32 * 64 + tz;
                                    let target_ro = dst_off + (src_ro - src_range.start);
                                    col_sc.insert(target_ro, ids[rank]);
                                    rank += 1;
                                }
                            }
                        }
                    }
                }
                let clen = col_sc.len();
                if clen > 0 {
                    page_total += clen;
                    page_cols.set(col, Arc::new(col_sc));
                }
            }
            (page_total > 0).then(|| (dpi, Arc::new(StylePage { cols: page_cols }), page_total))
        };

        let built = build_remapped_pages(&dest_plan, |(dpi, parts)| build_dest(*dpi, parts));

        for (dpi, page_arc, cnt) in built {
            self.insert_page_arc(dpi, page_arc);
            self.len += cnt;
        }
        if split_sources.len() >= LARGE_REMAP_SOURCE_PAGES_DISPOSAL
            && split_sources
                .iter()
                .take(4)
                .any(|(_, p, _)| Arc::strong_count(p) == 1)
        {
            offload_large_drop(split_sources);
        }
    }

    /// Shift rows `>= at` ONLY for columns `[c1..=c2]` (insert down by `n` or delete `[at..at+n)`),
    /// recording vacated and written style coordinates into `style_edits` via page masks.
    pub(crate) fn shift_col_band_rows(
        &mut self,
        c1: u32,
        c2: u32,
        at: u32,
        n: u32,
        delete: bool,
        style_edits: &mut CellJournal,
    ) {
        if n == 0 || c1 > c2 || self.len == 0 {
            return;
        }
        let first_p = at / PAGE_ROWS;
        let hit_pages: Vec<u32> = self
            .iter_pages_in(first_p, u32::MAX)
            .filter(|(_, p)| p.iter_nonempty_cols(c1, c2).next().is_some())
            .map(|(pi, _)| pi)
            .collect();
        if hit_pages.is_empty() {
            return;
        }
        self.version.advance();
        let mut extracted: Vec<(u32, u32, Arc<StyleColumn>)> = Vec::new();
        for pi in hit_pages {
            let base = pi * PAGE_ROWS;
            let lo = at.saturating_sub(base);
            let Some(page) = self.page_mut_existing(pi) else {
                continue;
            };
            let cols: Vec<u32> = page.iter_nonempty_cols(c1, c2).collect();
            let mut removed_page = 0usize;
            for col in cols {
                if lo == 0 {
                    if let Some(sc) = page.remove_col(col) {
                        removed_page += sc.len();
                        style_edits.or_page_mask(pi, col, sc.row_mask());
                        extracted.push((pi, col, sc));
                    }
                } else if let Some(slot) = page.cols.get_mut(col) {
                    let snapshot = slot.clone();
                    let (removed, empty, removed_mask) =
                        Arc::make_mut(slot).remove_range(lo, PAGE_ROWS - 1);
                    removed_page += removed;
                    if removed_mask != [0; 4] {
                        style_edits.or_page_mask(pi, col, removed_mask);
                    }
                    if empty {
                        page.remove_col(col);
                    }
                    extracted.push((pi, col, snapshot));
                }
            }
            let page_empty = page.is_empty();
            self.len -= removed_page;
            if page_empty {
                self.remove_page(pi);
            }
        }
        let map_row = |r: u32| -> Option<u32> {
            if delete {
                if r < at {
                    Some(r)
                } else if r < at.saturating_add(n) {
                    None
                } else {
                    Some(r - n)
                }
            } else if r >= at {
                r.checked_add(n)
            } else {
                Some(r)
            }
        };
        for (pi, col, sc) in extracted {
            let base = pi * PAGE_ROWS;
            if base >= at
                && let Some(target0) = map_row(base)
                && target0 % PAGE_ROWS == 0
                && map_row(base + PAGE_ROWS - 1) == Some(target0 + PAGE_ROWS - 1)
            {
                let dp = target0 / PAGE_ROWS;
                style_edits.or_page_mask(dp, col, sc.row_mask());
                let prev = self.page_mut_or_insert(dp).set_col(col, sc.clone());
                self.len = self.len - prev + sc.len();
                continue;
            }
            let lo = at.saturating_sub(base);
            if let StyleColumn::Uniform(sid) = sc.as_ref() {
                let mut run: Option<(u32, u32)> = None;
                for off in lo..PAGE_ROWS {
                    if let Some(target) = map_row(base + off) {
                        match &mut run {
                            Some((_, end)) if target == *end + 1 => *end = target,
                            Some((start, end)) => {
                                self.insert_rect(*start, col, *end, col, *sid);
                                style_edits.insert_rect(*start, col, *end, col);
                                run = Some((target, target));
                            }
                            None => run = Some((target, target)),
                        }
                    }
                }
                if let Some((start, end)) = run {
                    self.insert_rect(start, col, end, col, *sid);
                    style_edits.insert_rect(start, col, end, col);
                }
            } else {
                for (cref, &id) in sc.iter_entries_in(pi, col, lo, PAGE_ROWS - 1) {
                    if let Some(target) = map_row(cref.row) {
                        let dst = CellRef::new(target, col);
                        self.insert(dst, id);
                        style_edits.insert(dst);
                    }
                }
            }
        }
    }

    /// Install pre-built column style slabs for `(col, p_lo..=p_hi)` (used by parallel gather sort).
    pub(crate) fn install_col_pages(
        &mut self,
        col: u32,
        p_lo: u32,
        new_slabs: Vec<Option<Arc<StyleColumn>>>,
    ) {
        if !new_slabs.is_empty() {
            self.version.advance();
        }
        for (i, slab_opt) in new_slabs.into_iter().enumerate() {
            let pi = p_lo + i as u32;
            match slab_opt {
                Some(slab) => {
                    let new_len = slab.len();
                    let page = self.page_mut_or_insert(pi);
                    let prev_len = page.set_col(col, slab);
                    self.len = self.len - prev_len + new_len;
                }
                None => {
                    let mut removed = 0usize;
                    let mut remove_pg = false;
                    if let Some(page) = self.page_mut_existing(pi) {
                        if let Some(old) = page.remove_col(col) {
                            removed = old.len();
                        }
                        remove_pg = page.is_empty();
                    }
                    self.len -= removed;
                    if remove_pg {
                        self.remove_page(pi);
                    }
                }
            }
        }
    }

    /// Permute coordinates strictly within `[lo..hi)` while leaving all pages outside `[lo..hi)` untouched.
    pub(crate) fn permute_band(&mut self, rows: bool, lo: u32, hi: u32, map: impl Fn(u32) -> u32) {
        if lo >= hi || self.is_empty() {
            return;
        }
        self.version.advance();
        let p_lo = lo / PAGE_ROWS;
        let p_hi = (hi - 1) / PAGE_ROWS;
        if !rows {
            let page_ids: Vec<u32> = self
                .iter_pages()
                .filter(|(_, p)| p.iter_nonempty_cols(lo, hi - 1).next().is_some())
                .map(|(pi, _)| pi)
                .collect();
            for pi in page_ids {
                let Some(page) = self.page_mut_existing(pi) else {
                    continue;
                };
                let cols: Vec<u32> = page.iter_nonempty_cols(lo, hi - 1).collect();
                let mut moved: Vec<(u32, Arc<StyleColumn>)> = Vec::with_capacity(cols.len());
                for c in cols {
                    if let Some(sc) = page.remove_col(c) {
                        moved.push((map(c), sc));
                    }
                }
                for (nc, sc) in moved {
                    page.set_col(nc, sc);
                }
            }
            return;
        }
        let mut staged: Vec<(CellRef, u16)> = Vec::new();
        let hit_pages: Vec<u32> = self.iter_pages_in(p_lo, p_hi).map(|(pi, _)| pi).collect();
        if hit_pages.is_empty() {
            return;
        }
        for pi in hit_pages {
            let base = pi * PAGE_ROWS;
            let r1 = lo.max(base);
            let r2 = (hi - 1).min(base + PAGE_ROWS - 1);
            let r_lo = r1 - base;
            let r_hi = r2 - base;
            let Some(page) = self.page_mut_existing(pi) else {
                continue;
            };
            let cols: Vec<u32> = page.iter_nonempty_cols(0, u32::MAX).collect();
            let mut removed_page = 0usize;
            for c in cols {
                if let Some(sc) = page.get_col(c) {
                    for (cref, &id) in sc.iter_entries_in(pi, c, r_lo, r_hi) {
                        staged.push((CellRef::new(map(cref.row), c), id));
                    }
                }
                if r_lo == 0 && r_hi == PAGE_ROWS - 1 {
                    if let Some(removed) = page.remove_col(c) {
                        removed_page += removed.len();
                    }
                } else if let Some(slot) = page.cols.get_mut(c) {
                    let (removed, empty, _) = Arc::make_mut(slot).remove_range(r_lo, r_hi);
                    removed_page += removed;
                    if empty {
                        page.remove_col(c);
                    }
                }
            }
            let page_empty = page.is_empty();
            self.len -= removed_page;
            if page_empty {
                self.remove_page(pi);
            }
        }
        for (cref, id) in staged {
            self.insert(cref, id);
        }
    }

    #[inline]
    fn shared_uniform(
        cache: &mut std::collections::HashMap<u16, Arc<StyleColumn>>,
        id: u16,
    ) -> Arc<StyleColumn> {
        cache
            .entry(id)
            .or_insert_with(|| Arc::new(StyleColumn::Uniform(id)))
            .clone()
    }

    #[inline]
    fn finish_slab_from_buf(
        rows: [u64; 4],
        buf: &[u16],
        uniform_cache: &mut std::collections::HashMap<u16, Arc<StyleColumn>>,
    ) -> Option<Arc<StyleColumn>> {
        if buf.is_empty() {
            return None;
        }
        if rows == [u64::MAX; 4] && buf.iter().all(|&x| x == buf[0]) {
            Some(Self::shared_uniform(uniform_cache, buf[0]))
        } else {
            Some(Arc::new(StyleColumn::Sparse {
                rows,
                ids: buf.to_vec(),
            }))
        }
    }

    /// Remap every existing explicit style entry inside `rect = (r1, c1, r2, c2)` directly at
    /// page/slab level without allocating or sorting coordinate tuples.
    ///
    /// For each existing explicit style `old_id` at `(row, col)`:
    /// - Computes `new_id = map_id(old_id)`.
    /// - Keeps `Some(new_id)` if `new_id != 0 || col_keeps_zero(col) || (has_any_row_keeps_zero && row_keeps_zero(row))`,
    ///   otherwise removes the explicit entry.
    /// - Records every actually modified coordinate into `style_edits` via page bitmasks.
    pub fn remap_existing_in_rect(
        &mut self,
        rect: (u32, u32, u32, u32),
        mut map_id: impl FnMut(u16) -> u16,
        col_keeps_zero: impl Fn(u32) -> bool,
        row_keeps_zero: impl Fn(u32) -> bool,
        has_any_row_keeps_zero: bool,
        style_edits: &mut CellJournal,
    ) -> bool {
        let (r1, c1, r2, c2) = rect;
        if r1 > r2 || c1 > c2 || self.len == 0 {
            return false;
        }
        let p1 = r1 / PAGE_ROWS;
        let p2 = r2 / PAGE_ROWS;
        let hit_pages: Vec<u32> = self
            .iter_pages_in(p1, p2)
            .filter(|(_, page)| page.iter_nonempty_cols(c1, c2).next().is_some())
            .map(|(pi, _)| pi)
            .collect();
        if hit_pages.is_empty() {
            return false;
        }
        let mut uniform_cache: std::collections::HashMap<u16, Arc<StyleColumn>> =
            std::collections::HashMap::new();
        let mut updates: Vec<(u32, Option<Arc<StyleColumn>>, usize, [u64; 4])> = Vec::new();
        let mut any_changed = false;

        for pi in hit_pages {
            let base = pi * PAGE_ROWS;
            let lo = r1.saturating_sub(base);
            let hi = (r2 - base).min(PAGE_ROWS - 1);
            let full_page = lo == 0 && hi == PAGE_ROWS - 1;
            let range_mask = if full_page {
                [u64::MAX; 4]
            } else {
                row_range_mask(lo, hi)
            };
            updates.clear();
            {
                let Some(page) = self.page(pi) else {
                    continue;
                };
                for (col, slab) in page.cols.iter_entries_in(c1, c2) {
                    let col_zero = col_keeps_zero(col);
                    match slab.as_ref() {
                        StyleColumn::Uniform(old_id_ref) => {
                            let old_id = *old_id_ref;
                            let new_id = map_id(old_id);
                            if new_id != 0 || col_zero {
                                if new_id == old_id {
                                    continue;
                                }
                                let next = if full_page {
                                    Some(Self::shared_uniform(&mut uniform_cache, new_id))
                                } else {
                                    let mut ids = vec![old_id; PAGE_ROWS as usize];
                                    ids[lo as usize..=hi as usize].fill(new_id);
                                    Some(Arc::new(StyleColumn::Sparse {
                                        rows: [u64::MAX; 4],
                                        ids,
                                    }))
                                };
                                updates.push((col, next, PAGE_ROWS as usize, range_mask));
                            } else if !has_any_row_keeps_zero {
                                let next = if full_page {
                                    None
                                } else {
                                    let kept_rows = [
                                        !range_mask[0],
                                        !range_mask[1],
                                        !range_mask[2],
                                        !range_mask[3],
                                    ];
                                    let kept = PAGE_ROWS as usize - (hi - lo + 1) as usize;
                                    Some(Arc::new(StyleColumn::Sparse {
                                        rows: kept_rows,
                                        ids: vec![old_id; kept],
                                    }))
                                };
                                updates.push((col, next, PAGE_ROWS as usize, range_mask));
                            } else {
                                let mut new_rows = [u64::MAX; 4];
                                let mut buf = [0u16; PAGE_ROWS as usize];
                                let mut n = 0usize;
                                let mut changed = [0u64; 4];
                                for ro in 0..PAGE_ROWS {
                                    if ro < lo || ro > hi {
                                        buf[n] = old_id;
                                        n += 1;
                                    } else if row_keeps_zero(base + ro) {
                                        buf[n] = 0;
                                        n += 1;
                                        if old_id != 0 {
                                            changed[(ro / 64) as usize] |= 1u64 << (ro % 64);
                                        }
                                    } else {
                                        let w = (ro / 64) as usize;
                                        let bit = 1u64 << (ro % 64);
                                        new_rows[w] &= !bit;
                                        changed[w] |= bit;
                                    }
                                }
                                if changed != [0; 4] {
                                    let next = Self::finish_slab_from_buf(
                                        new_rows,
                                        &buf[..n],
                                        &mut uniform_cache,
                                    );
                                    updates.push((col, next, PAGE_ROWS as usize, changed));
                                }
                            }
                        }
                        StyleColumn::Sparse { rows, ids } => {
                            if (rows[0] & range_mask[0]) == 0
                                && (rows[1] & range_mask[1]) == 0
                                && (rows[2] & range_mask[2]) == 0
                                && (rows[3] & range_mask[3]) == 0
                            {
                                continue;
                            }
                            let mut new_rows = *rows;
                            let mut buf = [0u16; PAGE_ROWS as usize];
                            let mut n = 0usize;
                            let mut changed = [0u64; 4];
                            let mut idx = 0usize;
                            for w in 0..4usize {
                                let mut bits = rows[w];
                                let rmask = range_mask[w];
                                while bits != 0 {
                                    let tz = bits.trailing_zeros();
                                    let bit = 1u64 << tz;
                                    bits &= bits - 1;
                                    let old_id = ids[idx];
                                    idx += 1;
                                    if (rmask & bit) == 0 {
                                        buf[n] = old_id;
                                        n += 1;
                                    } else {
                                        let new_id = map_id(old_id);
                                        let keep = new_id != 0
                                            || col_zero
                                            || (has_any_row_keeps_zero
                                                && row_keeps_zero(base + w as u32 * 64 + tz));
                                        if keep {
                                            buf[n] = new_id;
                                            n += 1;
                                            if new_id != old_id {
                                                changed[w] |= bit;
                                            }
                                        } else {
                                            new_rows[w] &= !bit;
                                            changed[w] |= bit;
                                        }
                                    }
                                }
                            }
                            if changed != [0; 4] {
                                let next = Self::finish_slab_from_buf(
                                    new_rows,
                                    &buf[..n],
                                    &mut uniform_cache,
                                );
                                updates.push((col, next, ids.len(), changed));
                            }
                        }
                    }
                }
            }
            if updates.is_empty() {
                continue;
            }
            any_changed = true;
            let mut delta = 0isize;
            let page_empty = if let Some(page) = self.page_mut_existing(pi) {
                for (col, next_opt, old_len, changed) in updates.drain(..) {
                    style_edits.or_page_mask(pi, col, changed);
                    match next_opt {
                        Some(next) => {
                            let new_len = next.len();
                            page.set_col(col, next);
                            delta += new_len as isize - old_len as isize;
                        }
                        None => {
                            page.remove_col(col);
                            delta -= old_len as isize;
                        }
                    }
                }
                page.is_empty()
            } else {
                false
            };
            self.len = (self.len as isize + delta) as usize;
            if page_empty {
                self.remove_page(pi);
            }
        }
        if any_changed {
            self.version.advance();
        }
        any_changed
    }

    /// Remap EVERY cell in `rect = (r1, c1, r2, c2)` directly at page/slab level, combining
    /// explicit styles in `self`, inherited `row_styles`, inherited `col_styles`, and default `0`.
    ///
    /// Semantically equivalent to running, for every `(r, c)` in `rect`:
    ///   `let old = style_of(r, c); let new = map_id(old); if new != old { set_style(r, c, new); }`
    /// while avoiding 1M+ tuple allocations, sorting, and redundant overwrites.
    pub fn remap_rect_with_defaults(
        &mut self,
        rect: (u32, u32, u32, u32),
        row_styles: &crate::model::CellMetadata<u32, u16>,
        col_styles: &crate::model::CellMetadata<u32, u16>,
        mut map_id: impl FnMut(u16) -> u16,
        style_edits: &mut CellJournal,
    ) -> bool {
        let (r1, c1, r2, c2) = rect;
        if r1 > r2 || c1 > c2 {
            return false;
        }
        let default_new = map_id(0);
        let mut page_row_styles: BTreeMap<u32, Vec<(u32, u16, u16)>> = BTreeMap::new();
        if !row_styles.is_empty() {
            for (&r, &rid) in row_styles.iter() {
                if r >= r1 && r <= r2 {
                    let new_rid = map_id(rid);
                    page_row_styles
                        .entry(r / PAGE_ROWS)
                        .or_default()
                        .push((r % PAGE_ROWS, rid, new_rid));
                }
            }
        }
        let mut changed_col_styles: Vec<u32> = Vec::new();
        let mut col_style_mapped: std::collections::HashMap<u32, (u16, u16)> =
            std::collections::HashMap::new();
        if !col_styles.is_empty() {
            for (&c, &cid) in col_styles.iter() {
                if c >= c1 && c <= c2 {
                    let new_cid = map_id(cid);
                    col_style_mapped.insert(c, (cid, new_cid));
                    if new_cid != cid {
                        changed_col_styles.push(c);
                    }
                }
            }
            changed_col_styles.sort_unstable();
        }
        let any_col_missing_changes = default_new != 0 || !changed_col_styles.is_empty();
        if !any_col_missing_changes && page_row_styles.is_empty() {
            let has_rows = !row_styles.is_empty();
            return self.remap_existing_in_rect(
                rect,
                map_id,
                |c| col_styles.contains_key(&c),
                |r| row_styles.contains_key(&r),
                has_rows,
                style_edits,
            );
        }

        let first_p = r1 / PAGE_ROWS;
        let last_p = r2 / PAGE_ROWS;
        let pages_to_visit: Vec<u32> = if any_col_missing_changes {
            (first_p..=last_p).collect()
        } else {
            let mut ps: Vec<u32> = self
                .iter_pages_in(first_p, last_p)
                .filter(|(_, p)| p.iter_nonempty_cols(c1, c2).next().is_some())
                .map(|(pi, _)| pi)
                .chain(page_row_styles.keys().copied())
                .collect();
            ps.sort_unstable();
            ps.dedup();
            ps
        };

        let mut uniform_cache: std::collections::HashMap<u16, Arc<StyleColumn>> =
            std::collections::HashMap::new();
        let mut updates: Vec<(u32, Option<Arc<StyleColumn>>, usize, [u64; 4])> = Vec::new();
        let mut page_cols_buf: Vec<u32> = Vec::new();
        let mut any_changed = false;

        for pi in pages_to_visit {
            let base = pi * PAGE_ROWS;
            let lo = r1.saturating_sub(base);
            let hi = (r2 - base).min(PAGE_ROWS - 1);
            let full_page = lo == 0 && hi == PAGE_ROWS - 1;
            let range_mask = if full_page {
                [u64::MAX; 4]
            } else {
                row_range_mask(lo, hi)
            };
            let page_rows_opt = page_row_styles.get(&pi);
            let visit_all_cols = default_new != 0
                || page_rows_opt.is_some_and(|rs| rs.iter().any(|&(_, old_r, new_r)| old_r != new_r));

            updates.clear();
            {
                let page_opt = self.page(pi);
                if !visit_all_cols {
                    page_cols_buf.clear();
                    if let Some(page) = page_opt {
                        page_cols_buf.extend(page.iter_nonempty_cols(c1, c2));
                    }
                    page_cols_buf.extend_from_slice(&changed_col_styles);
                    page_cols_buf.sort_unstable();
                    page_cols_buf.dedup();
                }

                let mut process_col = |col: u32| {
                    let existing = page_opt.and_then(|p| p.get_col(col));
                    let (old_col_id, new_col_id, has_col) = match col_style_mapped.get(&col) {
                        Some(&(old_c, new_c)) => (old_c, new_c, true),
                        None => (0, default_new, false),
                    };

                    if let Some(row_entries) = page_rows_opt {
                        let mut row_inh = [(old_col_id, new_col_id, has_col); PAGE_ROWS as usize];
                        for &(ro, old_r, new_r) in row_entries {
                            row_inh[ro as usize] = (old_r, new_r, true);
                        }
                        let old_len = existing.map_or(0, |s| s.len());
                        let mut new_rows = [0u64; 4];
                        let mut buf = [0u16; PAGE_ROWS as usize];
                        let mut n = 0usize;
                        let mut changed = [0u64; 4];
                        let mut sparse_idx = 0usize;
                        for ro in 0..PAGE_ROWS {
                            let w = (ro / 64) as usize;
                            let bit = 1u64 << (ro % 64);
                            let old_opt = match existing.map(Arc::as_ref) {
                                None => None,
                                Some(StyleColumn::Uniform(id)) => Some(*id),
                                Some(StyleColumn::Sparse { rows, ids }) => {
                                    if (rows[w] & bit) != 0 {
                                        let v = ids[sparse_idx];
                                        sparse_idx += 1;
                                        Some(v)
                                    } else {
                                        None
                                    }
                                }
                            };
                            let target_opt = if ro < lo || ro > hi {
                                old_opt
                            } else if let Some(old_id) = old_opt {
                                let new_id = map_id(old_id);
                                let has_axis = row_inh[ro as usize].2;
                                (new_id != 0 || has_axis).then_some(new_id)
                            } else {
                                let (old_inh, new_inh, _) = row_inh[ro as usize];
                                (new_inh != old_inh).then_some(new_inh)
                            };
                            if target_opt != old_opt {
                                changed[w] |= bit;
                            }
                            if let Some(id) = target_opt {
                                new_rows[w] |= bit;
                                buf[n] = id;
                                n += 1;
                            }
                        }
                        if changed != [0; 4] {
                            let next = Self::finish_slab_from_buf(
                                new_rows,
                                &buf[..n],
                                &mut uniform_cache,
                            );
                            updates.push((col, next, old_len, changed));
                        }
                        return;
                    }

                    // Fast path: no row_styles intersect this page.
                    match existing.map(Arc::as_ref) {
                        None => {
                            if new_col_id == old_col_id {
                                return;
                            }
                            let next = if full_page {
                                Some(Self::shared_uniform(&mut uniform_cache, new_col_id))
                            } else {
                                Some(Arc::new(StyleColumn::Sparse {
                                    rows: range_mask,
                                    ids: vec![new_col_id; (hi - lo + 1) as usize],
                                }))
                            };
                            updates.push((col, next, 0, range_mask));
                        }
                        Some(StyleColumn::Uniform(old_id_ref)) => {
                            let old_id = *old_id_ref;
                            let new_id = map_id(old_id);
                            if new_id == old_id && (old_id != 0 || has_col) {
                                return;
                            }
                            let next = if new_id == 0 && !has_col {
                                if full_page {
                                    None
                                } else {
                                    let kept_rows = [
                                        !range_mask[0],
                                        !range_mask[1],
                                        !range_mask[2],
                                        !range_mask[3],
                                    ];
                                    let kept = PAGE_ROWS as usize - (hi - lo + 1) as usize;
                                    Some(Arc::new(StyleColumn::Sparse {
                                        rows: kept_rows,
                                        ids: vec![old_id; kept],
                                    }))
                                }
                            } else if full_page {
                                Some(Self::shared_uniform(&mut uniform_cache, new_id))
                            } else {
                                let mut ids = vec![old_id; PAGE_ROWS as usize];
                                ids[lo as usize..=hi as usize].fill(new_id);
                                Some(Arc::new(StyleColumn::Sparse {
                                    rows: [u64::MAX; 4],
                                    ids,
                                }))
                            };
                            updates.push((col, next, PAGE_ROWS as usize, range_mask));
                        }
                        Some(StyleColumn::Sparse { rows, ids }) => {
                            if new_col_id == old_col_id {
                                if (rows[0] & range_mask[0]) == 0
                                    && (rows[1] & range_mask[1]) == 0
                                    && (rows[2] & range_mask[2]) == 0
                                    && (rows[3] & range_mask[3]) == 0
                                {
                                    return;
                                }
                                let mut new_rows = *rows;
                                let mut buf = [0u16; PAGE_ROWS as usize];
                                let mut n = 0usize;
                                let mut changed = [0u64; 4];
                                let mut idx = 0usize;
                                for w in 0..4usize {
                                    let mut bits = rows[w];
                                    let rmask = range_mask[w];
                                    while bits != 0 {
                                        let tz = bits.trailing_zeros();
                                        let bit = 1u64 << tz;
                                        bits &= bits - 1;
                                        let old_id = ids[idx];
                                        idx += 1;
                                        if (rmask & bit) == 0 {
                                            buf[n] = old_id;
                                            n += 1;
                                        } else {
                                            let new_id = map_id(old_id);
                                            if new_id != 0 || has_col {
                                                buf[n] = new_id;
                                                n += 1;
                                                if new_id != old_id {
                                                    changed[w] |= bit;
                                                }
                                            } else {
                                                new_rows[w] &= !bit;
                                                changed[w] |= bit;
                                            }
                                        }
                                    }
                                }
                                if changed != [0; 4] {
                                    let next = Self::finish_slab_from_buf(
                                        new_rows,
                                        &buf[..n],
                                        &mut uniform_cache,
                                    );
                                    updates.push((col, next, ids.len(), changed));
                                }
                            } else {
                                let mut new_rows = [0u64; 4];
                                let mut buf = [0u16; PAGE_ROWS as usize];
                                let mut n = 0usize;
                                let mut changed = [0u64; 4];
                                let mut idx = 0usize;
                                for w in 0..4usize {
                                    let rbits = rows[w];
                                    let rmask = range_mask[w];
                                    let mut union = rbits | rmask;
                                    while union != 0 {
                                        let tz = union.trailing_zeros();
                                        let bit = 1u64 << tz;
                                        union &= union - 1;
                                        let has_old = (rbits & bit) != 0;
                                        let in_rect = (rmask & bit) != 0;
                                        if has_old && !in_rect {
                                            buf[n] = ids[idx];
                                            n += 1;
                                            idx += 1;
                                            new_rows[w] |= bit;
                                        } else if has_old {
                                            let old_id = ids[idx];
                                            idx += 1;
                                            let new_id = map_id(old_id);
                                            if new_id != 0 || has_col {
                                                buf[n] = new_id;
                                                n += 1;
                                                new_rows[w] |= bit;
                                                if new_id != old_id {
                                                    changed[w] |= bit;
                                                }
                                            } else {
                                                changed[w] |= bit;
                                            }
                                        } else {
                                            buf[n] = new_col_id;
                                            n += 1;
                                            new_rows[w] |= bit;
                                            changed[w] |= bit;
                                        }
                                    }
                                }
                                if changed != [0; 4] {
                                    let next = Self::finish_slab_from_buf(
                                        new_rows,
                                        &buf[..n],
                                        &mut uniform_cache,
                                    );
                                    updates.push((col, next, ids.len(), changed));
                                }
                            }
                        }
                    }
                };

                if visit_all_cols {
                    for col in c1..=c2 {
                        process_col(col);
                    }
                } else {
                    for &col in &page_cols_buf {
                        process_col(col);
                    }
                }
            }

            if updates.is_empty() {
                continue;
            }
            any_changed = true;
            let has_insert = updates.iter().any(|(_, next, _, _)| next.is_some());
            let mut delta = 0isize;
            let page_empty = if has_insert {
                let page = self.page_mut_or_insert(pi);
                for (col, next_opt, old_len, changed) in updates.drain(..) {
                    style_edits.or_page_mask(pi, col, changed);
                    match next_opt {
                        Some(next) => {
                            let new_len = next.len();
                            page.set_col(col, next);
                            delta += new_len as isize - old_len as isize;
                        }
                        None => {
                            page.remove_col(col);
                            delta -= old_len as isize;
                        }
                    }
                }
                page.is_empty()
            } else if let Some(page) = self.page_mut_existing(pi) {
                for (col, _, old_len, changed) in updates.drain(..) {
                    style_edits.or_page_mask(pi, col, changed);
                    page.remove_col(col);
                    delta -= old_len as isize;
                }
                page.is_empty()
            } else {
                false
            };
            self.len = (self.len as isize + delta) as usize;
            if page_empty {
                self.remove_page(pi);
            }
        }
        if any_changed {
            self.version.advance();
        }
        any_changed
    }

    pub fn payload_bytes(&self) -> usize {
        let mut seen_pages = std::collections::HashSet::new();
        let mut seen_cols = std::collections::HashSet::new();
        let mut bytes = self.pages.capacity() * std::mem::size_of::<Option<Arc<StylePage>>>()
            + self.page_bits.capacity() * std::mem::size_of::<u64>();
        for (_, page) in self.iter_pages() {
            if seen_pages.insert(Arc::as_ptr(page) as usize) {
                bytes += std::mem::size_of::<StylePage>() + page.cols.payload_bytes();
                for (_, sc) in page.cols.iter_entries() {
                    if seen_cols.insert(Arc::as_ptr(sc) as usize) {
                        bytes += std::mem::size_of::<StyleColumn>();
                        if let StyleColumn::Sparse { ids, .. } = sc.as_ref() {
                            bytes += ids.capacity() * std::mem::size_of::<u16>();
                        }
                    }
                }
            }
        }
        bytes
    }

    /// Retained heap bytes of style pages/columns forked between `self` and `other`
    /// (for accurate CoW undo memory accounting).
    pub(crate) fn forked_payload_bytes(&self, other: &Self) -> usize {
        let mut seen_cols = std::collections::HashSet::new();
        let mut bytes = 0usize;
        let mut account_col = |sc: &Arc<StyleColumn>| {
            if seen_cols.insert(Arc::as_ptr(sc) as usize) {
                bytes += std::mem::size_of::<StyleColumn>();
                if let StyleColumn::Sparse { ids, .. } = sc.as_ref() {
                    bytes += ids.capacity() * std::mem::size_of::<u16>();
                }
            }
        };
        let mut check_pair = |pa: Option<&Arc<StylePage>>, pb: Option<&Arc<StylePage>>| {
            match (pa, pb) {
                (None, None) => return,
                (Some(a), Some(b)) if Arc::ptr_eq(a, b) => return,
                _ => {}
            }
            PageCols::for_each_union_col_in(
                pa.map(|p| &p.cols),
                pb.map(|p| &p.cols),
                0,
                u32::MAX,
                |_col, ca, cb| match (ca, cb) {
                    (Some(a), Some(b)) if Arc::ptr_eq(a, b) => {}
                    (Some(a), Some(b)) => {
                        account_col(a);
                        account_col(b);
                    }
                    (Some(a), None) => account_col(a),
                    (None, Some(b)) => account_col(b),
                    (None, None) => {}
                },
            );
        };
        let max_direct = self.page_bits.len().max(other.page_bits.len());
        for w in 0..max_direct {
            let mut bits = self.page_bits.get(w).copied().unwrap_or(0)
                | other.page_bits.get(w).copied().unwrap_or(0);
            while bits != 0 {
                let tz = bits.trailing_zeros();
                bits &= bits - 1;
                let pi = w as u32 * 64 + tz;
                check_pair(self.page(pi), other.page(pi));
            }
        }
        if self.far_pages.is_some() || other.far_pages.is_some() {
            let mut keys: Vec<u32> = self
                .far_pages
                .iter()
                .flat_map(|m| m.keys().copied())
                .chain(other.far_pages.iter().flat_map(|m| m.keys().copied()))
                .collect();
            keys.sort_unstable();
            keys.dedup();
            for pi in keys {
                check_pair(self.page(pi), other.page(pi));
            }
        }
        bytes
    }

    /// Word-level symmetric diff of explicit styles between `self` and `other`,
    /// writing `[u64; 4]` page masks directly into `out`.
    pub(crate) fn diff_into_journal(&self, other: &Self, out: &mut CellJournal) {
        let mut check_pair = |pi: u32, pa: Option<&Arc<StylePage>>, pb: Option<&Arc<StylePage>>| {
            match (pa, pb) {
                (None, None) => return,
                (Some(a), Some(b)) if Arc::ptr_eq(a, b) => return,
                _ => {}
            }
            PageCols::for_each_union_col_in(
                pa.map(|p| &p.cols),
                pb.map(|p| &p.cols),
                0,
                u32::MAX,
                |col, ca, cb| {
                    let mask = match (ca, cb) {
                        (None, None) => return,
                        (Some(a), Some(b)) if Arc::ptr_eq(a, b) => return,
                        (Some(a), Some(b)) => a.diff_mask(b),
                        (Some(a), None) => a.row_mask(),
                        (None, Some(b)) => b.row_mask(),
                    };
                    if mask != [0; 4] {
                        out.or_page_mask(pi, col, mask);
                    }
                },
            );
        };
        let max_direct = self.page_bits.len().max(other.page_bits.len());
        for w in 0..max_direct {
            let mut bits = self.page_bits.get(w).copied().unwrap_or(0)
                | other.page_bits.get(w).copied().unwrap_or(0);
            while bits != 0 {
                let tz = bits.trailing_zeros();
                bits &= bits - 1;
                let pi = w as u32 * 64 + tz;
                check_pair(pi, self.page(pi), other.page(pi));
            }
        }
        if self.far_pages.is_some() || other.far_pages.is_some() {
            let mut keys: Vec<u32> = self
                .far_pages
                .iter()
                .flat_map(|m| m.keys().copied())
                .chain(other.far_pages.iter().flat_map(|m| m.keys().copied()))
                .collect();
            keys.sort_unstable();
            keys.dedup();
            for pi in keys {
                check_pair(pi, self.page(pi), other.page(pi));
            }
        }
    }

    /// Word-level intersection of `journal` (`CellJournal`) with non-empty cells in `self` (`CellStyles`),
    /// writing matching `[u64; 4]` page masks directly into `out`.
    pub(crate) fn intersect_journal_into(&self, journal: &CellJournal, out: &mut CellJournal) {
        if self.len == 0 || journal.is_empty() {
            return;
        }
        for (&(pi, col), &j_mask) in journal.page_masks() {
            if let Some(sc) = self.page_col(pi, col) {
                let s_mask = sc.row_mask();
                let both = [
                    j_mask[0] & s_mask[0],
                    j_mask[1] & s_mask[1],
                    j_mask[2] & s_mask[2],
                    j_mask[3] & s_mask[3],
                ];
                if both != [0; 4] {
                    out.or_page_mask(pi, col, both);
                }
            }
        }
    }

    pub fn keys(&self) -> impl Iterator<Item = CellRef> {
        self.iter().map(|(key, _)| key)
    }

    pub(crate) fn changed_keys<'a>(&'a self, other: &'a Self) -> impl Iterator<Item = CellRef> + 'a {
        self.iter_pages()
            .filter(move |&(pi, page)| other.page(pi).is_none_or(|old| !Arc::ptr_eq(old, page)))
            .flat_map(move |(pi, page)| {
                let old_page = other.page(pi);
                page.iter_nonempty_cols(0, u32::MAX)
                    .filter_map(move |col| {
                        let sc = page.get_col(col)?;
                        let old_sc = old_page.and_then(|op| op.get_col(col));
                        if old_sc.is_some_and(|old| Arc::ptr_eq(old, sc) || old == sc) {
                            return None;
                        }
                        Some((pi, col, sc, old_sc))
                    })
                    .flat_map(move |(pi, col, sc, old_sc)| {
                        sc.iter_entries(pi, col).filter_map(move |(key, &id)| {
                            let old_id = old_sc.and_then(|o| o.get(key.row % PAGE_ROWS).copied());
                            (old_id != Some(id)).then_some(key)
                        })
                    })
            })
    }

    /// Install pre-built 256-row `StylePage`s produced by parallel loader workers in O(pages).
    /// Pages absent from `self` are moved in as `Arc<StylePage>` in O(1); overlapping pages
    /// (from mid-page chunk splits or out-of-order rows) are merged with incoming-wins semantics.
    pub(crate) fn install_loaded_pages(&mut self, pages: Vec<LoadedStylePage>) {
        if pages.is_empty() {
            return;
        }
        if let Some(max_direct) = pages
            .iter()
            .map(|lp| lp.page_idx)
            .filter(|&pi| pi < DIRECT_PAGE_LIMIT)
            .max()
        {
            let needed = max_direct as usize + 1;
            if self.pages.len() < needed {
                self.pages.resize(needed, None);
            }
            let needed_w = (max_direct / 64) as usize + 1;
            if self.page_bits.len() < needed_w {
                self.page_bits.resize(needed_w, 0);
            }
        }
        let mut changed = false;
        for LoadedStylePage {
            page_idx: pi,
            page,
            len,
        } in pages
        {
            if len == 0 || page.is_empty() {
                continue;
            }
            changed = true;
            if self.page(pi).is_none() {
                self.insert_page_arc(pi, page);
                self.len += len;
            } else {
                let existing = self.page_mut_existing(pi).unwrap();
                let mut added: isize = 0;
                for (col, incoming_sc) in page.cols.iter_entries() {
                    if !existing.cols.has_col(col) {
                        added += incoming_sc.len() as isize;
                        existing.cols.set(col, Arc::clone(incoming_sc));
                    } else {
                        match incoming_sc.as_ref() {
                            StyleColumn::Uniform(_) => {
                                let prev = existing.set_col(col, Arc::clone(incoming_sc));
                                added += PAGE_ROWS as isize - prev as isize;
                            }
                            StyleColumn::Sparse { rows, ids } => {
                                let slot = existing.cols.get_mut(col).unwrap();
                                let sc_mut = Arc::make_mut(slot);
                                let mut rank = 0usize;
                                for w in 0..4 {
                                    let mut bits = rows[w];
                                    while bits != 0 {
                                        let tz = bits.trailing_zeros();
                                        bits &= bits - 1;
                                        let ro = w as u32 * 64 + tz;
                                        if sc_mut.insert(ro, ids[rank]).is_none() {
                                            added += 1;
                                        }
                                        rank += 1;
                                    }
                                }
                            }
                        }
                    }
                }
                self.len = (self.len as isize + added) as usize;
            }
        }
        if changed {
            self.version.advance();
        }
    }
}

/// A pre-built 256-row style page ready for O(1) installation into `CellStyles`.
pub(crate) struct LoadedStylePage {
    pub(crate) page_idx: u32,
    pub(crate) page: Arc<StylePage>,
    pub(crate) len: usize,
}

struct ActiveStyleCol {
    rows: [u64; 4],
    ids: Vec<u16>,
    last_ro: i16,
    first_id: u16,
    all_same: bool,
}

impl ActiveStyleCol {
    #[inline]
    fn new(hint_rows: usize) -> Self {
        Self {
            rows: [0; 4],
            ids: Vec::with_capacity(hint_rows),
            last_ro: -1,
            first_id: 0,
            all_same: true,
        }
    }

    #[inline]
    fn set(&mut self, ro: u32, id: u16) {
        debug_assert!(ro < PAGE_ROWS);
        let ro_i = ro as i16;
        if ro_i > self.last_ro {
            if self.last_ro < 0 {
                self.first_id = id;
                self.all_same = true;
            } else if id != self.first_id {
                self.all_same = false;
            }
            self.rows[(ro / 64) as usize] |= 1u64 << (ro % 64);
            self.ids.push(id);
            self.last_ro = ro_i;
            return;
        }
        let (word, bit, rank) = StyleColumn::sparse_position(&self.rows, ro);
        if (self.rows[word] & bit) != 0 {
            self.ids[rank] = id;
            self.all_same = false;
        } else {
            self.rows[word] |= bit;
            self.ids.insert(rank, id);
            if id != self.first_id {
                self.all_same = false;
            }
        }
    }

    fn finish(
        mut self,
        uniform_cache: &mut std::collections::HashMap<u16, Arc<StyleColumn>>,
    ) -> (Arc<StyleColumn>, usize) {
        let len = self.ids.len();
        if self.rows == [u64::MAX; 4]
            && (self.all_same || self.ids.iter().all(|&x| x == self.ids[0]))
        {
            return (
                CellStyles::shared_uniform(uniform_cache, self.ids[0]),
                PAGE_ROWS as usize,
            );
        }
        if self.ids.len() * 2 < self.ids.capacity() && self.ids.capacity() > 64 {
            self.ids.shrink_to_fit();
        }
        (
            Arc::new(StyleColumn::Sparse {
                rows: self.rows,
                ids: self.ids,
            }),
            len,
        )
    }
}

struct ActiveStylePage {
    pi: u32,
    dense_nonempty: [u64; 4],
    dense_cols: Vec<Option<ActiveStyleCol>>,
    far_cols: Option<BTreeMap<u32, ActiveStyleCol>>,
    hint_rows: usize,
}

impl ActiveStylePage {
    #[inline]
    fn new(pi: u32, hint_rows: usize) -> Self {
        Self {
            pi,
            dense_nonempty: [0; 4],
            dense_cols: Vec::new(),
            far_cols: None,
            hint_rows,
        }
    }

    #[inline]
    fn set(&mut self, ro: u32, col: u32, id: u16) {
        if col < DENSE_COL_LIMIT {
            let idx = col as usize;
            if self.dense_cols.len() <= idx {
                self.dense_cols.resize_with(idx + 1, || None);
            }
            self.dense_nonempty[idx / 64] |= 1u64 << (idx % 64);
            let hint = self.hint_rows;
            self.dense_cols[idx]
                .get_or_insert_with(|| ActiveStyleCol::new(hint))
                .set(ro, id);
        } else {
            let hint = self.hint_rows;
            self.far_cols
                .get_or_insert_with(BTreeMap::new)
                .entry(col)
                .or_insert_with(|| ActiveStyleCol::new(hint))
                .set(ro, id);
        }
    }

    fn finish(
        self,
        uniform_cache: &mut std::collections::HashMap<u16, Arc<StyleColumn>>,
    ) -> Option<LoadedStylePage> {
        let mut total_len = 0usize;
        let cols = if let Some(far) = self.far_cols {
            let mut pc = PageCols::default();
            for (c, col_opt) in self.dense_cols.into_iter().enumerate() {
                if let Some(col_b) = col_opt {
                    let (arc, clen) = col_b.finish(uniform_cache);
                    total_len += clen;
                    pc.set(c as u32, arc);
                }
            }
            for (c, col_b) in far {
                let (arc, clen) = col_b.finish(uniform_cache);
                total_len += clen;
                pc.set(c, arc);
            }
            pc
        } else {
            let mut slots = Vec::with_capacity(self.dense_cols.len());
            for col_opt in self.dense_cols {
                if let Some(col_b) = col_opt {
                    let (arc, clen) = col_b.finish(uniform_cache);
                    total_len += clen;
                    slots.push(Some(arc));
                } else {
                    slots.push(None);
                }
            }
            PageCols::Dense {
                nonempty: self.dense_nonempty,
                slots,
            }
        };
        (total_len > 0).then(|| LoadedStylePage {
            page_idx: self.pi,
            page: Arc::new(StylePage { cols }),
            len: total_len,
        })
    }
}

/// Worker-local builder that constructs finished 256-row `LoadedStylePage`s directly
/// in document order without intermediate sorting or `Arc::make_mut` churn.
pub(crate) struct LoadedStylesBuilder {
    hint_rows: usize,
    current: Option<ActiveStylePage>,
    others: BTreeMap<u32, ActiveStylePage>,
}

impl LoadedStylesBuilder {
    #[inline]
    pub(crate) fn new(hint_rows: usize) -> Self {
        Self {
            hint_rows: hint_rows.min(PAGE_ROWS as usize),
            current: None,
            others: BTreeMap::new(),
        }
    }

    #[inline]
    pub(crate) fn set(&mut self, key: CellRef, id: u16) {
        let pi = key.row / PAGE_ROWS;
        let ro = key.row % PAGE_ROWS;
        let active = match &mut self.current {
            Some(cur) if cur.pi == pi => cur,
            slot => {
                if let Some(prev) = slot.take() {
                    self.others.insert(prev.pi, prev);
                }
                let hint = self.hint_rows;
                let next = self
                    .others
                    .remove(&pi)
                    .unwrap_or_else(|| ActiveStylePage::new(pi, hint));
                slot.insert(next)
            }
        };
        active.set(ro, key.col, id);
    }

    pub(crate) fn finish(mut self) -> Vec<LoadedStylePage> {
        if let Some(cur) = self.current.take() {
            self.others.insert(cur.pi, cur);
        }
        if self.others.is_empty() {
            return Vec::new();
        }
        let mut uniform_cache: std::collections::HashMap<u16, Arc<StyleColumn>> =
            std::collections::HashMap::new();
        let mut out = Vec::with_capacity(self.others.len());
        for (_, page) in self.others {
            if let Some(lp) = page.finish(&mut uniform_cache) {
                out.push(lp);
            }
        }
        out
    }
}

/// Pure numeric 256-row column slab: 256-bit occupancy mask (32 B) + dense `Vec<f64>` (8 B/row).
///
/// Invariants:
pub(crate) const EXACT_INT_MAX_F64: f64 = 9_007_199_254_740_992.0; // 2^53
pub(crate) const EXACT_INT_LIMIT_U128: u128 = 1u128 << 53;

#[inline]
pub(crate) fn is_exact_int_f64(n: f64) -> bool {
    n.is_finite()
        && n.fract() == 0.0
        && n.abs() <= EXACT_INT_MAX_F64
        && !(n == 0.0 && n.is_sign_negative())
}

/// Fast ASCII case-insensitive substring prefilter for `SUBTOTAL` / `AGGREGATE`
/// used by both `SlabAgg` and formula-engine `contains_summary`.
#[inline]
pub(crate) fn formula_has_summary_hint(src: &str) -> bool {
    let bytes = src.as_bytes();
    if bytes.len() < 8 {
        return false;
    }
    let mut i = 0usize;
    let end8 = bytes.len() - 7;
    while i < end8 {
        let b = bytes[i];
        if (b == b'S' || b == b's') && bytes[i..i + 8].eq_ignore_ascii_case(b"SUBTOTAL") {
            return true;
        }
        if (b == b'A' || b == b'a')
            && i + 9 <= bytes.len()
            && bytes[i..i + 9].eq_ignore_ascii_case(b"AGGREGATE")
        {
            return true;
        }
        i += 1;
    }
    false
}

/// Cached per-256-row slab aggregate summary used by streaming range aggregates
/// (`SUM`, `AVERAGE`, `COUNT`, `COUNTA`, `MIN`, `MAX`) to skip clean pages in O(1).
/// Lazily populated via `OnceLock<Box<SlabAgg>>` and cleared on any slab mutation or clone.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SlabAgg {
    pub num_count: u16,
    pub non_empty: u16,
    pub all_exact_int: bool,
    pub has_callable_cache: bool,
    /// True iff any formula cell in this slab contains ASCII case-insensitive `"SUBTOTAL"`
    /// or `"AGGREGATE"`. Allows `SUBTOTAL`/`AGGREGATE` to skip ordinary formula slabs
    /// (e.g. `=A2*B2`, `=VLOOKUP(...)`) in O(1) without scanning formula strings.
    pub has_summary_formula_hint: bool,
    pub first_err: Option<(u16, crate::formula::ErrKind)>,
    pub min_v: f64,
    pub max_v: f64,
    pub int_sum: i128,
    pub int_abs_sum: u128,
    pub last_num: f64,
}

impl Default for SlabAgg {
    fn default() -> Self {
        Self {
            num_count: 0,
            non_empty: 0,
            all_exact_int: true,
            has_callable_cache: false,
            has_summary_formula_hint: false,
            first_err: None,
            min_v: f64::INFINITY,
            max_v: f64::NEG_INFINITY,
            int_sum: 0,
            int_abs_sum: 0,
            last_num: 0.0,
        }
    }
}

impl SlabAgg {
    #[inline]
    fn push_number(&mut self, n: f64) {
        self.non_empty += 1;
        self.num_count += 1;
        if n < self.min_v {
            self.min_v = n;
        }
        if n > self.max_v {
            self.max_v = n;
        }
        self.last_num = n;
        if self.all_exact_int {
            if is_exact_int_f64(n) {
                let iv = n as i128;
                let av = iv.unsigned_abs();
                if let Some(new_abs) = self.int_abs_sum.checked_add(av)
                    && new_abs <= EXACT_INT_LIMIT_U128
                {
                    self.int_sum += iv;
                    self.int_abs_sum = new_abs;
                } else {
                    self.all_exact_int = false;
                }
            } else {
                self.all_exact_int = false;
            }
        }
    }

    #[inline]
    fn push_value(&mut self, ro: usize, val: &Value) {
        match val {
            Value::Empty => {}
            Value::Number(n) => self.push_number(*n),
            Value::Error(e) => {
                self.non_empty += 1;
                if self.first_err.is_none() {
                    self.first_err = Some((ro as u16, *e));
                }
            }
            _ => {
                self.non_empty += 1;
            }
        }
    }
}

/// - `values.len() <= PAGE_ROWS as usize`
/// - `values.len() == highest_bit_plus_one(&present)`
/// - Any unoccupied slot inside `0..values.len()` holds `0.0`.
#[derive(Debug, Default)]
pub struct NumberSlab {
    pub present: [u64; 4],
    pub values: Vec<f64>,
    agg_cache: OnceLock<Box<SlabAgg>>,
}

impl Clone for NumberSlab {
    fn clone(&self) -> Self {
        Self {
            present: self.present,
            values: self.values.clone(),
            agg_cache: OnceLock::new(),
        }
    }
}

impl PartialEq for NumberSlab {
    fn eq(&self, other: &Self) -> bool {
        self.present == other.present && self.values == other.values
    }
}

impl NumberSlab {
    #[inline]
    pub fn from_parts(present: [u64; 4], values: Vec<f64>) -> Self {
        Self {
            present,
            values,
            agg_cache: OnceLock::new(),
        }
    }

    #[inline]
    pub(crate) fn agg_summary(&self) -> &SlabAgg {
        self.agg_cache.get_or_init(|| {
            let mut agg = SlabAgg::default();
            for w in 0..4 {
                let mut bits = self.present[w];
                while bits != 0 {
                    let tz = bits.trailing_zeros() as usize;
                    bits &= bits - 1;
                    agg.push_number(self.values[w * 64 + tz]);
                }
            }
            Box::new(agg)
        })
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.present == [0; 4]
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.values.len()
    }

    #[inline]
    pub fn occupied_count(&self) -> usize {
        self.present.iter().map(|w| w.count_ones() as usize).sum()
    }

    #[inline]
    pub fn contains(&self, ro: u32) -> bool {
        ro < PAGE_ROWS && (self.present[(ro / 64) as usize] & (1u64 << (ro % 64))) != 0
    }

    #[inline]
    pub fn get(&self, ro: u32) -> Option<f64> {
        if self.contains(ro) {
            Some(self.values[ro as usize])
        } else {
            None
        }
    }

    #[inline]
    pub fn set(&mut self, ro: u32, val: f64) -> bool {
        debug_assert!(ro < PAGE_ROWS);
        self.agg_cache.take();
        let idx = ro as usize;
        let word = idx / 64;
        let bit = 1u64 << (idx % 64);
        let existed = (self.present[word] & bit) != 0;
        if idx == self.values.len() && self.values.capacity() > idx {
            self.values.push(val);
        } else {
            if self.values.len() <= idx {
                grow_slab_vec(&mut self.values, idx + 1, 0.0);
            }
            self.values[idx] = val;
        }
        self.present[word] |= bit;
        existed
    }

    #[inline]
    pub fn remove(&mut self, ro: u32) -> Option<f64> {
        if ro >= PAGE_ROWS {
            return None;
        }
        let idx = ro as usize;
        let word = idx / 64;
        let bit = 1u64 << (idx % 64);
        if self.present[word] & bit == 0 {
            return None;
        }
        self.agg_cache.take();
        let old = self.values[idx];
        self.present[word] &= !bit;
        self.values[idx] = 0.0;
        let new_len = highest_bit_plus_one(&self.present);
        self.values.truncate(new_len);
        Some(old)
    }

    #[inline]
    pub fn first_last_occupied(&self) -> Option<(u32, u32)> {
        let mut first = None;
        for w in 0..4 {
            if self.present[w] != 0 {
                first = Some(w as u32 * 64 + self.present[w].trailing_zeros());
                break;
            }
        }
        let first = first?;
        for w in (0..4).rev() {
            if self.present[w] != 0 {
                return Some((first, w as u32 * 64 + (63 - self.present[w].leading_zeros())));
            }
        }
        Some((first, first))
    }

    #[inline]
    pub fn has_any_in(&self, lo: usize, hi_excl: usize) -> bool {
        let end = hi_excl.min(self.values.len());
        if lo >= end {
            return false;
        }
        let m = row_range_mask(lo as u32, (end - 1) as u32);
        ((self.present[0] & m[0])
            | (self.present[1] & m[1])
            | (self.present[2] & m[2])
            | (self.present[3] & m[3]))
            != 0
    }

    #[inline]
    pub fn next_occupied_from(&self, lo: usize) -> Option<u32> {
        if lo >= self.values.len() {
            return None;
        }
        let start_w = lo / 64;
        for w in start_w..4 {
            let mut bits = self.present[w];
            if w == start_w {
                bits &= !0u64 << (lo % 64);
            }
            if bits != 0 {
                return Some(w as u32 * 64 + bits.trailing_zeros());
            }
        }
        None
    }

    #[inline]
    pub fn prev_occupied_before(&self, hi_excl: usize) -> Option<u32> {
        let end = hi_excl.min(self.values.len());
        if end == 0 {
            return None;
        }
        let hi = end - 1;
        let end_w = hi / 64;
        for w in (0..=end_w).rev() {
            let mut bits = self.present[w];
            if w == end_w {
                let hb = hi % 64;
                if hb < 63 {
                    bits &= (1u64 << (hb + 1)) - 1;
                }
            }
            if bits != 0 {
                return Some(w as u32 * 64 + (63 - bits.leading_zeros()));
            }
        }
        None
    }

    pub fn clear_range(&mut self, lo: usize, hi_incl: usize) -> (usize, [u64; 4]) {
        let end = (hi_incl + 1).min(self.values.len());
        if lo >= end {
            return (0, [0; 4]);
        }
        let m = row_range_mask(lo as u32, (end - 1) as u32);
        let removed_mask = [
            self.present[0] & m[0],
            self.present[1] & m[1],
            self.present[2] & m[2],
            self.present[3] & m[3],
        ];
        let removed = removed_mask
            .iter()
            .map(|w| w.count_ones() as usize)
            .sum::<usize>();
        if removed == 0 {
            return (0, [0; 4]);
        }
        self.agg_cache.take();
        for w in 0..4 {
            self.present[w] &= !m[w];
        }
        self.values[lo..end].fill(0.0);
        let new_len = highest_bit_plus_one(&self.present);
        self.values.truncate(new_len);
        (removed, removed_mask)
    }

    /// True if every slot in `start..start+len` has its presence bit set.
    #[inline]
    pub fn all_present_in(present: &[u64; 4], start: usize, len: usize) -> bool {
        if len == 0 {
            return true;
        }
        let m = row_range_mask(start as u32, (start + len - 1) as u32);
        (present[0] & m[0]) == m[0]
            && (present[1] & m[1]) == m[1]
            && (present[2] & m[2]) == m[2]
            && (present[3] & m[3]) == m[3]
    }

    /// Count of occupied slots in `start..start+len` via 4 hardware `POPCNT` ops.
    #[inline]
    pub fn present_count_in(present: &[u64; 4], start: usize, len: usize) -> usize {
        if len == 0 {
            return 0;
        }
        let m = row_range_mask(start as u32, (start + len - 1) as u32);
        ((present[0] & m[0]).count_ones()
            + (present[1] & m[1]).count_ones()
            + (present[2] & m[2]).count_ones()
            + (present[3] & m[3]).count_ones()) as usize
    }
}

const SPARSE_SLAB_CAP: usize = 32;
const DICT_TEXT_MAX_UNIQUE: usize = 128;

#[inline]
fn rank_in_rows(present: &[u64; 4], w: usize, bit: u64) -> usize {
    let prefix: u32 = present[..w].iter().map(|&word| word.count_ones()).sum();
    (prefix + (present[w] & (bit - 1)).count_ones()) as usize
}

#[inline]
fn next_bit_from(present: &[u64; 4], lo: usize) -> Option<u32> {
    if lo >= PAGE_ROWS as usize {
        return None;
    }
    let start_w = lo / 64;
    let first_bits = present[start_w] & (!0u64 << (lo % 64));
    if first_bits != 0 {
        return Some((start_w * 64 + first_bits.trailing_zeros() as usize) as u32);
    }
    for w in (start_w + 1)..4 {
        if present[w] != 0 {
            return Some((w * 64 + present[w].trailing_zeros() as usize) as u32);
        }
    }
    None
}

#[inline]
fn prev_bit_before(present: &[u64; 4], hi_excl: usize) -> Option<u32> {
    let hi = hi_excl.min(PAGE_ROWS as usize);
    if hi == 0 {
        return None;
    }
    let last_idx = hi - 1;
    let end_w = last_idx / 64;
    let rem = last_idx % 64;
    let top_mask = if rem == 63 { !0u64 } else { (1u64 << (rem + 1)) - 1 };
    let end_bits = present[end_w] & top_mask;
    if end_bits != 0 {
        return Some((end_w * 64 + (63 - end_bits.leading_zeros() as usize)) as u32);
    }
    for w in (0..end_w).rev() {
        if present[w] != 0 {
            return Some((w * 64 + (63 - present[w].leading_zeros() as usize)) as u32);
        }
    }
    None
}

#[inline]
fn first_last_bits(present: &[u64; 4]) -> Option<(u32, u32)> {
    let first = next_bit_from(present, 0)?;
    let last = prev_bit_before(present, PAGE_ROWS as usize).unwrap();
    Some((first, last))
}

#[inline]
fn has_bits_in(present: &[u64; 4], lo: usize, hi_excl: usize) -> bool {
    let hi = hi_excl.min(PAGE_ROWS as usize);
    if lo >= hi {
        return false;
    }
    let m = row_range_mask(lo as u32, (hi - 1) as u32);
    (present[0] & m[0]) != 0
        || (present[1] & m[1]) != 0
        || (present[2] & m[2]) != 0
        || (present[3] & m[3]) != 0
}

#[inline]
fn mask_from_offset(present: &[u64; 4], begin: usize) -> [u64; 4] {
    if begin >= PAGE_ROWS as usize {
        return [0; 4];
    }
    let m = row_range_mask(begin as u32, PAGE_ROWS - 1);
    [
        present[0] & m[0],
        present[1] & m[1],
        present[2] & m[2],
        present[3] & m[3],
    ]
}

#[inline]
fn dict_lookup_or_insert(dict: &mut Vec<Value>, text: &crate::model::CellText) -> Option<u8> {
    // Fast 1-slot MRU check on the most recently inserted dictionary entry.
    if dict.len() > 1
        && let Value::Text(last) = &dict[dict.len() - 1]
        && last.shares_storage(text)
    {
        return Some((dict.len() - 1) as u8);
    }
    // Pointer equality pass first (nanoseconds for interned/SST strings).
    for (idx, item) in dict.iter().enumerate().skip(1) {
        if let Value::Text(existing) = item
            && existing.shares_storage(text)
        {
            return Some(idx as u8);
        }
    }
    // Content equality fallback.
    for (idx, item) in dict.iter().enumerate().skip(1) {
        if let Value::Text(existing) = item
            && existing.same_stored_value(text)
        {
            return Some(idx as u8);
        }
    }
    if dict.len() > DICT_TEXT_MAX_UNIQUE {
        return None;
    }
    let code = dict.len() as u8;
    dict.push(Value::Text(text.clone()));
    Some(code)
}

#[derive(Clone, Debug)]
pub(crate) enum ValueSlabRepr {
    /// Packed non-empty `Value`s (`<= 32` items), indexed in `O(1)` via `count_bits_below(&present, ro)`.
    Sparse(Vec<Value>),
    /// Page-level 1-byte dictionary text slab (`dict[0] = Value::Empty`, `dict[1..=K]` = distinct `Value::Text`).
    Dict {
        codes: Vec<u8>,
        dict: Vec<Value>,
    },
    /// General dense `Vec<Value>` (`len == highest_bit_plus_one(&present)`).
    Dense(Vec<Value>),
}

/// Non-formula column page slab with `[u64; 4]` occupancy bitmap, sparse packing for low-density
/// pages (`<= 32` cells), and 1-byte dictionary compression (`DictText`) for categorical text columns.
/// Implements `Deref<Target = [Value]>` so external slice consumers (`formula`, `xlsx`) work transparently.
#[derive(Debug)]
pub struct ValueSlab {
    pub(crate) present: [u64; 4],
    len: u16,
    pub(crate) repr: ValueSlabRepr,
    dense_cache: OnceLock<Box<[Value]>>,
    agg_cache: OnceLock<Box<SlabAgg>>,
}

impl Default for ValueSlab {
    #[inline]
    fn default() -> Self {
        Self {
            present: [0; 4],
            len: 0,
            repr: ValueSlabRepr::Sparse(Vec::new()),
            dense_cache: OnceLock::new(),
            agg_cache: OnceLock::new(),
        }
    }
}

impl Clone for ValueSlab {
    fn clone(&self) -> Self {
        Self {
            present: self.present,
            len: self.len,
            repr: self.repr.clone(),
            dense_cache: OnceLock::new(),
            agg_cache: OnceLock::new(),
        }
    }
}

impl PartialEq for ValueSlab {
    fn eq(&self, other: &Self) -> bool {
        if self.len != other.len || self.present != other.present {
            return false;
        }
        for w in 0..4 {
            let mut bits = self.present[w];
            while bits != 0 {
                let tz = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                let ro = w * 64 + tz;
                if self.get_val(ro) != other.get_val(ro) {
                    return false;
                }
            }
        }
        true
    }
}

impl From<Vec<Value>> for ValueSlab {
    #[inline]
    fn from(vals: Vec<Value>) -> Self {
        Self::from_vec(vals)
    }
}

impl FromIterator<Value> for ValueSlab {
    #[inline]
    fn from_iter<T: IntoIterator<Item = Value>>(iter: T) -> Self {
        Self::from_vec(iter.into_iter().collect())
    }
}

impl std::ops::Deref for ValueSlab {
    type Target = [Value];

    #[inline]
    fn deref(&self) -> &[Value] {
        match &self.repr {
            ValueSlabRepr::Dense(v) => v.as_slice(),
            _ => self.dense_cache.get_or_init(|| self.materialize_boxed()),
        }
    }
}

impl<'a> IntoIterator for &'a ValueSlab {
    type Item = &'a Value;
    type IntoIter = std::slice::Iter<'a, Value>;

    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        let slice: &'a [Value] = self;
        slice.iter()
    }
}

impl ValueSlab {
    #[inline]
    pub(crate) fn from_sparse_parts(present: [u64; 4], len: usize, items: Vec<Value>) -> Self {
        debug_assert_eq!(len, highest_bit_plus_one(&present));
        Self {
            present,
            len: len as u16,
            repr: ValueSlabRepr::Sparse(items),
            dense_cache: OnceLock::new(),
            agg_cache: OnceLock::new(),
        }
    }

    #[inline]
    pub(crate) fn from_dict_parts(
        present: [u64; 4],
        len: usize,
        codes: Vec<u8>,
        dict: Vec<Value>,
    ) -> Self {
        debug_assert_eq!(len, highest_bit_plus_one(&present));
        debug_assert_eq!(codes.len(), len);
        Self {
            present,
            len: len as u16,
            repr: ValueSlabRepr::Dict { codes, dict },
            dense_cache: OnceLock::new(),
            agg_cache: OnceLock::new(),
        }
    }

    #[inline]
    pub(crate) fn from_dense_parts(present: [u64; 4], len: usize, vals: Vec<Value>) -> Self {
        debug_assert_eq!(len, highest_bit_plus_one(&present));
        debug_assert_eq!(vals.len(), len);
        Self {
            present,
            len: len as u16,
            repr: ValueSlabRepr::Dense(vals),
            dense_cache: OnceLock::new(),
            agg_cache: OnceLock::new(),
        }
    }

    pub fn from_vec(mut vals: Vec<Value>) -> Self {
        while vals.last().is_some_and(Value::is_empty) {
            vals.pop();
        }
        if vals.is_empty() {
            return Self::default();
        }
        let len = vals.len();
        let mut present = [0u64; 4];
        let mut occupied = 0usize;
        let mut all_text = true;
        for (r, v) in vals.iter().enumerate() {
            if !v.is_empty() {
                present[r / 64] |= 1u64 << (r % 64);
                occupied += 1;
                if !matches!(v, Value::Text(_)) {
                    all_text = false;
                }
            }
        }
        if occupied == 0 {
            return Self::default();
        }
        if occupied <= SPARSE_SLAB_CAP {
            let mut items = Vec::with_capacity(occupied);
            for v in vals {
                if !v.is_empty() {
                    items.push(v);
                }
            }
            return Self {
                present,
                len: len as u16,
                repr: ValueSlabRepr::Sparse(items),
                dense_cache: OnceLock::new(),
                agg_cache: OnceLock::new(),
            };
        }
        if all_text {
            let mut dict = Vec::with_capacity(16);
            dict.push(Value::Empty);
            let mut codes = Vec::with_capacity(len);
            let mut ok = true;
            for v in &vals {
                match v {
                    Value::Empty => codes.push(0),
                    Value::Text(s) => {
                        if let Some(code) = dict_lookup_or_insert(&mut dict, s) {
                            codes.push(code);
                        } else {
                            ok = false;
                            break;
                        }
                    }
                    _ => unreachable!(),
                }
            }
            if ok {
                dict.shrink_to_fit();
                return Self {
                    present,
                    len: len as u16,
                    repr: ValueSlabRepr::Dict { codes, dict },
                    dense_cache: OnceLock::new(),
                    agg_cache: OnceLock::new(),
                };
            }
        }
        Self {
            present,
            len: len as u16,
            repr: ValueSlabRepr::Dense(vals),
            dense_cache: OnceLock::new(),
            agg_cache: OnceLock::new(),
        }
    }

    fn materialize_boxed(&self) -> Box<[Value]> {
        let len = self.len as usize;
        if len == 0 {
            return Box::new([]);
        }
        match &self.repr {
            ValueSlabRepr::Dense(v) => v.clone().into_boxed_slice(),
            ValueSlabRepr::Dict { codes, dict } => codes[..len]
                .iter()
                .map(|&c| dict[c as usize].clone())
                .collect::<Vec<_>>()
                .into_boxed_slice(),
            ValueSlabRepr::Sparse(items) => {
                let mut out = vec![Value::Empty; len];
                let mut rank = 0usize;
                for w in 0..4 {
                    let mut bits = self.present[w];
                    while bits != 0 {
                        let tz = bits.trailing_zeros() as usize;
                        bits &= bits - 1;
                        out[w * 64 + tz] = items[rank].clone();
                        rank += 1;
                    }
                }
                out.into_boxed_slice()
            }
        }
    }

    pub fn into_vec(self) -> Vec<Value> {
        let len = self.len as usize;
        if len == 0 {
            return Vec::new();
        }
        match self.repr {
            ValueSlabRepr::Dense(mut v) => {
                v.truncate(len);
                v
            }
            ValueSlabRepr::Dict { codes, dict } => codes[..len]
                .iter()
                .map(|&c| dict[c as usize].clone())
                .collect(),
            ValueSlabRepr::Sparse(items) => {
                let mut out = vec![Value::Empty; len];
                let mut iter = items.into_iter();
                for w in 0..4 {
                    let mut bits = self.present[w];
                    while bits != 0 {
                        let tz = bits.trailing_zeros() as usize;
                        bits &= bits - 1;
                        if let Some(v) = iter.next() {
                            out[w * 64 + tz] = v;
                        }
                    }
                }
                out
            }
        }
    }

    #[inline]
    pub fn as_slice(&self) -> &[Value] {
        self
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len as usize
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.present == [0; 4]
    }

    #[inline]
    pub fn first_last_occupied(&self) -> Option<(u32, u32)> {
        first_last_bits(&self.present)
    }

    #[inline]
    pub fn has_any_in(&self, lo: usize, hi_excl: usize) -> bool {
        has_bits_in(&self.present, lo, hi_excl)
    }

    #[inline]
    pub fn next_occupied_from(&self, lo: usize) -> Option<u32> {
        next_bit_from(&self.present, lo)
    }

    #[inline]
    pub fn prev_occupied_before(&self, hi_excl: usize) -> Option<u32> {
        prev_bit_before(&self.present, hi_excl)
    }

    #[inline]
    pub fn row_mask_from(&self, begin: usize) -> [u64; 4] {
        mask_from_offset(&self.present, begin)
    }

    #[inline]
    pub fn is_dict_text(&self) -> bool {
        matches!(self.repr, ValueSlabRepr::Dict { .. })
    }

    #[inline]
    pub fn is_sparse(&self) -> bool {
        matches!(self.repr, ValueSlabRepr::Sparse(_))
    }

    #[inline]
    pub fn is_materialized(&self) -> bool {
        self.dense_cache.get().is_some()
    }

    /// Borrow `(codes, dict)` when this slab is stored in 1-byte `DictText` form.
    /// `dict[0]` is `Value::Empty`, and `dict[1..]` are distinct `Value::Text` values.
    #[inline]
    pub fn dict_text(&self) -> Option<(&[u8], &[Value])> {
        match &self.repr {
            ValueSlabRepr::Dict { codes, dict } => Some((&codes[..self.len as usize], dict.as_slice())),
            _ => None,
        }
    }

    #[inline]
    pub fn capacity(&self) -> usize {
        match &self.repr {
            ValueSlabRepr::Sparse(v) => v.capacity(),
            ValueSlabRepr::Dict { codes, .. } => codes.capacity(),
            ValueSlabRepr::Dense(v) => v.capacity(),
        }
    }

    #[inline]
    pub fn heap_payload_bytes(&self) -> usize {
        let base = match &self.repr {
            ValueSlabRepr::Sparse(v) => v.capacity() * std::mem::size_of::<Value>(),
            ValueSlabRepr::Dict { codes, dict } => {
                codes.capacity() * std::mem::size_of::<u8>()
                    + dict.capacity() * std::mem::size_of::<Value>()
            }
            ValueSlabRepr::Dense(v) => v.capacity() * std::mem::size_of::<Value>(),
        };
        let cache = self
            .dense_cache
            .get()
            .map_or(0, |b| b.len() * std::mem::size_of::<Value>());
        base + cache
    }

    #[inline]
    pub fn occupied_count(&self) -> usize {
        (self.present[0].count_ones()
            + self.present[1].count_ones()
            + self.present[2].count_ones()
            + self.present[3].count_ones()) as usize
    }

    #[inline]
    pub fn contains(&self, ro: u32) -> bool {
        ro < PAGE_ROWS && (self.present[(ro / 64) as usize] & (1u64 << (ro % 64))) != 0
    }

    /// Fast non-materializing lookup of an occupied cell at row offset `ro`.
    #[inline]
    pub fn get_val(&self, ro: usize) -> Option<&Value> {
        if ro >= self.len as usize {
            return None;
        }
        let w = ro / 64;
        let bit = 1u64 << (ro % 64);
        if (self.present[w] & bit) == 0 {
            return None;
        }
        match &self.repr {
            ValueSlabRepr::Sparse(items) => {
                let rank = rank_in_rows(&self.present, w, bit);
                items.get(rank)
            }
            ValueSlabRepr::Dict { codes, dict } => {
                let code = *codes.get(ro)?;
                dict.get(code as usize)
            }
            ValueSlabRepr::Dense(vals) => vals.get(ro),
        }
    }

    /// Visit every occupied `(ro, &'a Value)` in ascending row order within `[start, end)`
    /// without materializing `dense_cache`.
    #[inline]
    pub fn for_each_occupied_in<'a>(&'a self, start: usize, end: usize, mut f: impl FnMut(usize, &'a Value)) {
        let _ = self.try_for_each_occupied_in(start, end, |ro, v| {
            f(ro, v);
            Ok::<(), ()>(())
        });
    }

    /// Fallible zero-materialization iteration over occupied `(ro, &'a Value)` in `[start, end)`.
    #[inline]
    pub fn try_for_each_occupied_in<'a, E>(
        &'a self,
        start: usize,
        end: usize,
        mut f: impl FnMut(usize, &'a Value) -> Result<(), E>,
    ) -> Result<(), E> {
        let hi = end.min(self.len as usize);
        if start >= hi {
            return Ok(());
        }
        let mask = row_range_mask(start as u32, (hi - 1) as u32);
        let sw = start / 64;
        let ew = (hi - 1) / 64;
        match &self.repr {
            ValueSlabRepr::Sparse(items) => {
                let mut rank = count_bits_below(&self.present, start as u32);
                for w in sw..=ew {
                    let mut bits = self.present[w] & mask[w];
                    while bits != 0 {
                        let tz = bits.trailing_zeros() as usize;
                        bits &= bits - 1;
                        f(w * 64 + tz, &items[rank])?;
                        rank += 1;
                    }
                }
            }
            ValueSlabRepr::Dict { codes, dict } => {
                for w in sw..=ew {
                    let mut bits = self.present[w] & mask[w];
                    while bits != 0 {
                        let tz = bits.trailing_zeros() as usize;
                        bits &= bits - 1;
                        let ro = w * 64 + tz;
                        f(ro, &dict[codes[ro] as usize])?;
                    }
                }
            }
            ValueSlabRepr::Dense(vals) => {
                for w in sw..=ew {
                    let mut bits = self.present[w] & mask[w];
                    while bits != 0 {
                        let tz = bits.trailing_zeros() as usize;
                        bits &= bits - 1;
                        let ro = w * 64 + tz;
                        f(ro, &vals[ro])?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Visit every occupied `(ro, &'a Value)` in ascending row order without materializing `dense_cache`.
    #[inline]
    pub fn for_each_occupied<'a>(&'a self, mut f: impl FnMut(usize, &'a Value)) {
        match &self.repr {
            ValueSlabRepr::Sparse(items) => {
                let mut rank = 0usize;
                for w in 0..4 {
                    let mut bits = self.present[w];
                    while bits != 0 {
                        let tz = bits.trailing_zeros() as usize;
                        bits &= bits - 1;
                        f(w * 64 + tz, &items[rank]);
                        rank += 1;
                    }
                }
            }
            ValueSlabRepr::Dict { codes, dict } => {
                for w in 0..4 {
                    let mut bits = self.present[w];
                    while bits != 0 {
                        let tz = bits.trailing_zeros() as usize;
                        bits &= bits - 1;
                        let ro = w * 64 + tz;
                        f(ro, &dict[codes[ro] as usize]);
                    }
                }
            }
            ValueSlabRepr::Dense(vals) => {
                for w in 0..4 {
                    let mut bits = self.present[w];
                    while bits != 0 {
                        let tz = bits.trailing_zeros() as usize;
                        bits &= bits - 1;
                        let ro = w * 64 + tz;
                        f(ro, &vals[ro]);
                    }
                }
            }
        }
    }

    pub fn all_numbers(&self) -> bool {
        if self.is_empty() {
            return false;
        }
        match &self.repr {
            ValueSlabRepr::Dict { .. } => false,
            ValueSlabRepr::Sparse(items) => items.iter().all(|v| matches!(v, Value::Number(_))),
            ValueSlabRepr::Dense(vals) => {
                for w in 0..4 {
                    let mut bits = self.present[w];
                    while bits != 0 {
                        let tz = bits.trailing_zeros() as usize;
                        bits &= bits - 1;
                        if !matches!(vals[w * 64 + tz], Value::Number(_)) {
                            return false;
                        }
                    }
                }
                true
            }
        }
    }

    #[inline]
    pub(crate) fn agg_summary(&self) -> &SlabAgg {
        self.agg_cache.get_or_init(|| {
            let mut agg = SlabAgg::default();
            self.for_each_occupied(|ro, v| agg.push_value(ro, v));
            Box::new(agg)
        })
    }

    fn to_number_slab(&self) -> NumberSlab {
        let len = self.len as usize;
        let mut values = vec![0.0; len];
        self.for_each_occupied(|ro, v| {
            if let Value::Number(n) = *v {
                values[ro] = n;
            }
        });
        NumberSlab::from_parts(self.present, values)
    }

    fn expand_to_dense(&mut self) -> &mut Vec<Value> {
        if !matches!(self.repr, ValueSlabRepr::Dense(_)) {
            let len = self.len as usize;
            let mut out = Vec::with_capacity(len.max(64).min(PAGE_ROWS as usize));
            out.resize(len, Value::Empty);
            match &mut self.repr {
                ValueSlabRepr::Sparse(items) => {
                    let mut iter = std::mem::take(items).into_iter();
                    for w in 0..4 {
                        let mut bits = self.present[w];
                        while bits != 0 {
                            let tz = bits.trailing_zeros() as usize;
                            bits &= bits - 1;
                            if let Some(v) = iter.next() {
                                out[w * 64 + tz] = v;
                            }
                        }
                    }
                }
                ValueSlabRepr::Dict { codes, dict } => {
                    for (ro, &c) in codes[..len.min(codes.len())].iter().enumerate() {
                        if c != 0 {
                            out[ro] = dict[c as usize].clone();
                        }
                    }
                }
                ValueSlabRepr::Dense(_) => unreachable!(),
            }
            self.repr = ValueSlabRepr::Dense(out);
        }
        match &mut self.repr {
            ValueSlabRepr::Dense(v) => v,
            _ => unreachable!(),
        }
    }

    fn upgrade_sparse_after_insert(&mut self) {
        let ValueSlabRepr::Sparse(items) = &mut self.repr else {
            return;
        };
        if items.len() <= SPARSE_SLAB_CAP {
            return;
        }
        let len = self.len as usize;
        let all_text = items.iter().all(|v| matches!(v, Value::Text(_)));
        if all_text {
            let mut dict = Vec::with_capacity(16);
            dict.push(Value::Empty);
            let mut codes = vec![0u8; len];
            let mut ok = true;
            let mut rank = 0usize;
            'outer: for w in 0..4 {
                let mut bits = self.present[w];
                while bits != 0 {
                    let tz = bits.trailing_zeros() as usize;
                    bits &= bits - 1;
                    let ro = w * 64 + tz;
                    if let Value::Text(s) = &items[rank] {
                        if let Some(code) = dict_lookup_or_insert(&mut dict, s) {
                            codes[ro] = code;
                        } else {
                            ok = false;
                            break 'outer;
                        }
                    }
                    rank += 1;
                }
            }
            if ok {
                codes.reserve((PAGE_ROWS as usize).saturating_sub(codes.len()));
                self.repr = ValueSlabRepr::Dict { codes, dict };
                return;
            }
        }
        self.expand_to_dense();
    }

    pub fn set(&mut self, ro: u32, value: Value) -> bool {
        debug_assert!(!value.is_empty() && ro < PAGE_ROWS);
        self.dense_cache.take();
        self.agg_cache.take();
        let idx = ro as usize;
        let w = idx / 64;
        let bit = 1u64 << (idx % 64);
        let existed = (self.present[w] & bit) != 0;
        let rank_before = rank_in_rows(&self.present, w, bit);
        self.present[w] |= bit;
        if (idx + 1) as u16 > self.len {
            self.len = (idx + 1) as u16;
        }
        match &mut self.repr {
            ValueSlabRepr::Sparse(items) => {
                if existed {
                    items[rank_before] = value;
                } else {
                    items.insert(rank_before, value);
                    if items.len() > SPARSE_SLAB_CAP {
                        self.upgrade_sparse_after_insert();
                    }
                }
            }
            ValueSlabRepr::Dict { codes, dict } => {
                if let Value::Text(ref s) = value
                    && let Some(code) = dict_lookup_or_insert(dict, s)
                {
                    if codes.len() < self.len as usize {
                        codes.resize(self.len as usize, 0);
                    }
                    codes[idx] = code;
                } else {
                    let target_len = self.len as usize;
                    let dense = self.expand_to_dense();
                    grow_slab_vec(dense, target_len, Value::Empty);
                    dense[idx] = value;
                }
            }
            ValueSlabRepr::Dense(vals) => {
                grow_slab_vec(vals, self.len as usize, Value::Empty);
                vals[idx] = value;
            }
        }
        existed
    }

    pub fn remove(&mut self, ro: u32) -> Option<Value> {
        let idx = ro as usize;
        if idx >= self.len as usize {
            return None;
        }
        let w = idx / 64;
        let bit = 1u64 << (idx % 64);
        if (self.present[w] & bit) == 0 {
            return None;
        }
        self.dense_cache.take();
        self.agg_cache.take();
        let rank = rank_in_rows(&self.present, w, bit);
        self.present[w] &= !bit;
        self.len = highest_bit_plus_one(&self.present) as u16;
        let old = match &mut self.repr {
            ValueSlabRepr::Sparse(items) => items.remove(rank),
            ValueSlabRepr::Dict { codes, dict } => {
                let code = codes[idx] as usize;
                codes[idx] = 0;
                codes.truncate(self.len as usize);
                dict[code].clone()
            }
            ValueSlabRepr::Dense(vals) => {
                let old = std::mem::take(&mut vals[idx]);
                vals.truncate(self.len as usize);
                old
            }
        };
        if self.present == [0; 4] {
            self.repr = ValueSlabRepr::Sparse(Vec::new());
        } else {
            self.maybe_compact_sparse();
        }
        Some(old)
    }

    fn maybe_compact_sparse(&mut self) {
        if matches!(self.repr, ValueSlabRepr::Sparse(_)) {
            return;
        }
        let occ = self.occupied_count();
        if occ <= SPARSE_SLAB_CAP / 2 {
            let mut items = Vec::with_capacity(occ);
            self.for_each_occupied(|_, v| items.push(v.clone()));
            self.repr = ValueSlabRepr::Sparse(items);
        }
    }

    pub fn clear_range(&mut self, lo: usize, hi_incl: usize) -> (usize, [u64; 4]) {
        let end = (hi_incl + 1).min(self.len as usize);
        if lo >= end {
            return (0, [0; 4]);
        }
        let m = row_range_mask(lo as u32, (end - 1) as u32);
        let removed_mask = [
            self.present[0] & m[0],
            self.present[1] & m[1],
            self.present[2] & m[2],
            self.present[3] & m[3],
        ];
        let removed = (removed_mask[0].count_ones()
            + removed_mask[1].count_ones()
            + removed_mask[2].count_ones()
            + removed_mask[3].count_ones()) as usize;
        if removed == 0 {
            return (0, [0; 4]);
        }
        self.dense_cache.take();
        self.agg_cache.take();
        match &mut self.repr {
            ValueSlabRepr::Sparse(items) => {
                let lo_rank = count_bits_below(&self.present, lo as u32);
                items.drain(lo_rank..lo_rank + removed);
            }
            ValueSlabRepr::Dict { codes, .. } => {
                codes[lo..end].fill(0);
            }
            ValueSlabRepr::Dense(vals) => {
                for v in &mut vals[lo..end] {
                    *v = Value::Empty;
                }
            }
        }
        for w in 0..4 {
            self.present[w] &= !m[w];
        }
        self.len = highest_bit_plus_one(&self.present) as u16;
        match &mut self.repr {
            ValueSlabRepr::Sparse(_) => {}
            ValueSlabRepr::Dict { codes, .. } => codes.truncate(self.len as usize),
            ValueSlabRepr::Dense(vals) => vals.truncate(self.len as usize),
        }
        if self.present == [0; 4] {
            self.repr = ValueSlabRepr::Sparse(Vec::new());
        } else {
            self.maybe_compact_sparse();
        }
        (removed, removed_mask)
    }
}

#[derive(Clone, Debug)]
pub(crate) enum MixedSlabRepr {
    Sparse(Vec<Cell>),
    Dense(Vec<Cell>),
}

/// Formula-capable 256-row column slab with `[u64; 4]` occupancy + formula bitmaps,
/// sparse packing (`<= 32` cells), and `Deref<Target = [Cell]>` compatibility.
#[derive(Debug)]
pub struct MixedSlab {
    pub(crate) present: [u64; 4],
    pub(crate) formula_mask: [u64; 4],
    len: u16,
    dirty_mut: bool,
    pub(crate) repr: MixedSlabRepr,
    dense_cache: OnceLock<Box<[Cell]>>,
    agg_cache: OnceLock<Box<SlabAgg>>,
}

impl Default for MixedSlab {
    #[inline]
    fn default() -> Self {
        Self {
            present: [0; 4],
            formula_mask: [0; 4],
            len: 0,
            dirty_mut: false,
            repr: MixedSlabRepr::Sparse(Vec::new()),
            dense_cache: OnceLock::new(),
            agg_cache: OnceLock::new(),
        }
    }
}

impl Clone for MixedSlab {
    fn clone(&self) -> Self {
        Self {
            present: self.present,
            formula_mask: self.formula_mask,
            len: self.len,
            dirty_mut: self.dirty_mut,
            repr: self.repr.clone(),
            dense_cache: OnceLock::new(),
            agg_cache: OnceLock::new(),
        }
    }
}

impl PartialEq for MixedSlab {
    fn eq(&self, other: &Self) -> bool {
        let pm_a = self.row_mask();
        let pm_b = other.row_mask();
        if pm_a != pm_b {
            return false;
        }
        if !self.dirty_mut && !other.dirty_mut && self.formula_mask != other.formula_mask {
            return false;
        }
        for w in 0..4 {
            let mut bits = pm_a[w];
            while bits != 0 {
                let tz = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                let ro = w * 64 + tz;
                if self.get_cell(ro) != other.get_cell(ro) {
                    return false;
                }
            }
        }
        true
    }
}

impl From<Vec<Cell>> for MixedSlab {
    #[inline]
    fn from(cells: Vec<Cell>) -> Self {
        Self::from_vec(cells)
    }
}

impl FromIterator<Cell> for MixedSlab {
    #[inline]
    fn from_iter<T: IntoIterator<Item = Cell>>(iter: T) -> Self {
        Self::from_vec(iter.into_iter().collect())
    }
}

impl std::ops::Deref for MixedSlab {
    type Target = [Cell];

    #[inline]
    fn deref(&self) -> &[Cell] {
        match &self.repr {
            MixedSlabRepr::Dense(v) => v.as_slice(),
            MixedSlabRepr::Sparse(_) => self.dense_cache.get_or_init(|| self.materialize_boxed()),
        }
    }
}

impl<'a> IntoIterator for &'a MixedSlab {
    type Item = &'a Cell;
    type IntoIter = std::slice::Iter<'a, Cell>;

    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        let slice: &'a [Cell] = self;
        slice.iter()
    }
}

impl MixedSlab {
    #[inline]
    pub fn as_slice(&self) -> &[Cell] {
        self
    }

    #[inline]
    pub(crate) fn from_dense_parts(
        present: [u64; 4],
        formula_mask: [u64; 4],
        len: usize,
        cells: Vec<Cell>,
    ) -> Self {
        debug_assert_eq!(len, highest_bit_plus_one(&present));
        debug_assert_eq!(cells.len(), len);
        Self {
            present,
            formula_mask,
            len: len as u16,
            dirty_mut: false,
            repr: MixedSlabRepr::Dense(cells),
            dense_cache: OnceLock::new(),
            agg_cache: OnceLock::new(),
        }
    }

    pub fn from_vec(mut cells: Vec<Cell>) -> Self {
        while cells.last().is_some_and(Cell::is_blank) {
            cells.pop();
        }
        if cells.is_empty() {
            return Self::default();
        }
        let len = cells.len();
        let mut present = [0u64; 4];
        let mut formula_mask = [0u64; 4];
        let mut occupied = 0usize;
        for (r, c) in cells.iter().enumerate() {
            if !c.is_blank() {
                present[r / 64] |= 1u64 << (r % 64);
                occupied += 1;
                if c.formula.is_some() {
                    formula_mask[r / 64] |= 1u64 << (r % 64);
                }
            }
        }
        if occupied == 0 {
            return Self::default();
        }
        if occupied <= SPARSE_SLAB_CAP {
            let mut items = Vec::with_capacity(occupied);
            for c in cells {
                if !c.is_blank() {
                    items.push(c);
                }
            }
            return Self {
                present,
                formula_mask,
                len: len as u16,
                dirty_mut: false,
                repr: MixedSlabRepr::Sparse(items),
                dense_cache: OnceLock::new(),
                agg_cache: OnceLock::new(),
            };
        }
        Self {
            present,
            formula_mask,
            len: len as u16,
            dirty_mut: false,
            repr: MixedSlabRepr::Dense(cells),
            dense_cache: OnceLock::new(),
            agg_cache: OnceLock::new(),
        }
    }

    fn materialize_boxed(&self) -> Box<[Cell]> {
        let len = self.len();
        if len == 0 {
            return Box::new([]);
        }
        match &self.repr {
            MixedSlabRepr::Dense(v) => v.clone().into_boxed_slice(),
            MixedSlabRepr::Sparse(items) => {
                let mut out = vec![Cell::default(); len];
                let mut rank = 0usize;
                for w in 0..4 {
                    let mut bits = self.present[w];
                    while bits != 0 {
                        let tz = bits.trailing_zeros() as usize;
                        bits &= bits - 1;
                        out[w * 64 + tz] = items[rank].clone();
                        rank += 1;
                    }
                }
                out.into_boxed_slice()
            }
        }
    }

    pub fn into_vec(self) -> Vec<Cell> {
        match self.repr {
            MixedSlabRepr::Dense(mut v) => {
                while v.last().is_some_and(Cell::is_blank) {
                    v.pop();
                }
                v
            }
            MixedSlabRepr::Sparse(items) => {
                let len = self.len as usize;
                if len == 0 {
                    return Vec::new();
                }
                let mut out = vec![Cell::default(); len];
                let mut iter = items.into_iter();
                for w in 0..4 {
                    let mut bits = self.present[w];
                    while bits != 0 {
                        let tz = bits.trailing_zeros() as usize;
                        bits &= bits - 1;
                        if let Some(c) = iter.next() {
                            out[w * 64 + tz] = c;
                        }
                    }
                }
                out
            }
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        if self.dirty_mut
            && let MixedSlabRepr::Dense(cells) = &self.repr
        {
            return cells
                .iter()
                .rposition(|c| !c.is_blank())
                .map_or(0, |idx| idx + 1);
        }
        self.len as usize
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        if self.dirty_mut
            && let MixedSlabRepr::Dense(cells) = &self.repr
        {
            return cells.iter().all(Cell::is_blank);
        }
        self.present == [0; 4]
    }

    #[inline]
    pub fn has_formulas(&self) -> bool {
        if self.dirty_mut
            && let MixedSlabRepr::Dense(cells) = &self.repr
        {
            return cells.iter().any(|c| c.formula.is_some());
        }
        self.formula_mask != [0; 4]
    }

    #[inline]
    pub(crate) fn formula_count(&self) -> usize {
        if self.dirty_mut
            && let MixedSlabRepr::Dense(cells) = &self.repr
        {
            return cells.iter().filter(|c| c.formula.is_some()).count();
        }
        (self.formula_mask[0].count_ones()
            + self.formula_mask[1].count_ones()
            + self.formula_mask[2].count_ones()
            + self.formula_mask[3].count_ones()) as usize
    }

    #[inline]
    pub fn row_mask(&self) -> [u64; 4] {
        if self.dirty_mut
            && let MixedSlabRepr::Dense(cells) = &self.repr
        {
            let mut m = [0u64; 4];
            for (r, c) in cells.iter().enumerate() {
                if !c.is_blank() {
                    m[r / 64] |= 1u64 << (r % 64);
                }
            }
            return m;
        }
        self.present
    }

    #[inline]
    pub fn row_mask_from(&self, begin: usize) -> [u64; 4] {
        let pm = self.row_mask();
        mask_from_offset(&pm, begin)
    }

    #[inline]
    pub fn capacity(&self) -> usize {
        match &self.repr {
            MixedSlabRepr::Sparse(v) => v.capacity(),
            MixedSlabRepr::Dense(v) => v.capacity(),
        }
    }

    #[inline]
    pub fn heap_payload_bytes(&self) -> usize {
        let base = match &self.repr {
            MixedSlabRepr::Sparse(v) => v.capacity() * std::mem::size_of::<Cell>(),
            MixedSlabRepr::Dense(v) => v.capacity() * std::mem::size_of::<Cell>(),
        };
        let cache = self
            .dense_cache
            .get()
            .map_or(0, |b| b.len() * std::mem::size_of::<Cell>());
        base + cache
    }

    #[inline]
    pub fn occupied_count(&self) -> usize {
        let pm = self.row_mask();
        (pm[0].count_ones() + pm[1].count_ones() + pm[2].count_ones() + pm[3].count_ones()) as usize
    }

    #[inline]
    pub fn contains(&self, ro: u32) -> bool {
        if self.dirty_mut
            && let MixedSlabRepr::Dense(cells) = &self.repr
        {
            return cells.get(ro as usize).is_some_and(|c| !c.is_blank());
        }
        ro < PAGE_ROWS && (self.present[(ro / 64) as usize] & (1u64 << (ro % 64))) != 0
    }

    #[inline]
    pub fn first_last_occupied(&self) -> Option<(u32, u32)> {
        let pm = self.row_mask();
        first_last_bits(&pm)
    }

    #[inline]
    pub fn has_any_in(&self, lo: usize, hi_excl: usize) -> bool {
        let pm = self.row_mask();
        has_bits_in(&pm, lo, hi_excl)
    }

    #[inline]
    pub fn next_occupied_from(&self, lo: usize) -> Option<u32> {
        let pm = self.row_mask();
        next_bit_from(&pm, lo)
    }

    #[inline]
    pub fn prev_occupied_before(&self, hi_excl: usize) -> Option<u32> {
        let pm = self.row_mask();
        prev_bit_before(&pm, hi_excl)
    }

    #[inline]
    pub fn get_cell(&self, ro: usize) -> Option<&Cell> {
        if self.dirty_mut
            && let MixedSlabRepr::Dense(cells) = &self.repr
        {
            return cells.get(ro).filter(|c| !c.is_blank());
        }
        if ro >= self.len as usize {
            return None;
        }
        let w = ro / 64;
        let bit = 1u64 << (ro % 64);
        if (self.present[w] & bit) == 0 {
            return None;
        }
        match &self.repr {
            MixedSlabRepr::Sparse(items) => {
                let rank = rank_in_rows(&self.present, w, bit);
                items.get(rank)
            }
            MixedSlabRepr::Dense(cells) => cells.get(ro),
        }
    }

    #[inline]
    pub fn is_materialized(&self) -> bool {
        self.dense_cache.get().is_some()
    }

    #[inline]
    pub fn has_formula_in(&self, start: usize, end: usize) -> bool {
        let hi = end.min(self.len());
        if start >= hi {
            return false;
        }
        if self.dirty_mut
            && let MixedSlabRepr::Dense(cells) = &self.repr
        {
            return cells[start..hi.min(cells.len())]
                .iter()
                .any(|c| c.formula.is_some());
        }
        has_bits_in(&self.formula_mask, start, hi)
    }

    #[inline]
    pub fn for_each_occupied_in<'a>(&'a self, start: usize, end: usize, mut f: impl FnMut(usize, &'a Cell)) {
        let _ = self.try_for_each_occupied_in(start, end, |ro, c| {
            f(ro, c);
            Ok::<(), ()>(())
        });
    }

    #[inline]
    pub fn try_for_each_occupied_in<'a, E>(
        &'a self,
        start: usize,
        end: usize,
        mut f: impl FnMut(usize, &'a Cell) -> Result<(), E>,
    ) -> Result<(), E> {
        let hi = end.min(self.len());
        if start >= hi {
            return Ok(());
        }
        if self.dirty_mut
            && let MixedSlabRepr::Dense(cells) = &self.repr
        {
            let lim = hi.min(cells.len());
            for (ro, c) in cells[start..lim].iter().enumerate() {
                if !c.is_blank() {
                    f(start + ro, c)?;
                }
            }
            return Ok(());
        }
        let mask = row_range_mask(start as u32, (hi - 1) as u32);
        let sw = start / 64;
        let ew = (hi - 1) / 64;
        match &self.repr {
            MixedSlabRepr::Sparse(items) => {
                let mut rank = count_bits_below(&self.present, start as u32);
                for w in sw..=ew {
                    let mut bits = self.present[w] & mask[w];
                    while bits != 0 {
                        let tz = bits.trailing_zeros() as usize;
                        bits &= bits - 1;
                        f(w * 64 + tz, &items[rank])?;
                        rank += 1;
                    }
                }
            }
            MixedSlabRepr::Dense(cells) => {
                for w in sw..=ew {
                    let mut bits = self.present[w] & mask[w];
                    while bits != 0 {
                        let tz = bits.trailing_zeros() as usize;
                        bits &= bits - 1;
                        let ro = w * 64 + tz;
                        f(ro, &cells[ro])?;
                    }
                }
            }
        }
        Ok(())
    }

    #[inline]
    pub fn for_each_occupied<'a>(&'a self, mut f: impl FnMut(usize, &'a Cell)) {
        if self.dirty_mut
            && let MixedSlabRepr::Dense(cells) = &self.repr
        {
            for (ro, c) in cells.iter().enumerate() {
                if !c.is_blank() {
                    f(ro, c);
                }
            }
            return;
        }
        match &self.repr {
            MixedSlabRepr::Sparse(items) => {
                let mut rank = 0usize;
                for w in 0..4 {
                    let mut bits = self.present[w];
                    while bits != 0 {
                        let tz = bits.trailing_zeros() as usize;
                        bits &= bits - 1;
                        f(w * 64 + tz, &items[rank]);
                        rank += 1;
                    }
                }
            }
            MixedSlabRepr::Dense(cells) => {
                for w in 0..4 {
                    let mut bits = self.present[w];
                    while bits != 0 {
                        let tz = bits.trailing_zeros() as usize;
                        bits &= bits - 1;
                        let ro = w * 64 + tz;
                        f(ro, &cells[ro]);
                    }
                }
            }
        }
    }

    fn expand_to_dense(&mut self) -> &mut Vec<Cell> {
        if !matches!(self.repr, MixedSlabRepr::Dense(_)) {
            let len = self.len as usize;
            let mut out = Vec::with_capacity(len.max(64).min(PAGE_ROWS as usize));
            out.resize(len, Cell::default());
            if let MixedSlabRepr::Sparse(items) = &mut self.repr {
                let mut iter = std::mem::take(items).into_iter();
                for w in 0..4 {
                    let mut bits = self.present[w];
                    while bits != 0 {
                        let tz = bits.trailing_zeros() as usize;
                        bits &= bits - 1;
                        if let Some(c) = iter.next() {
                            out[w * 64 + tz] = c;
                        }
                    }
                }
            }
            self.repr = MixedSlabRepr::Dense(out);
        }
        match &mut self.repr {
            MixedSlabRepr::Dense(v) => v,
            _ => unreachable!(),
        }
    }

    fn maybe_compact_sparse(&mut self) {
        if self.dirty_mut || matches!(self.repr, MixedSlabRepr::Sparse(_)) {
            return;
        }
        let occ = self.occupied_count();
        if occ <= SPARSE_SLAB_CAP / 2 {
            let mut items = Vec::with_capacity(occ);
            self.for_each_occupied(|_, c| items.push(c.clone()));
            self.repr = MixedSlabRepr::Sparse(items);
        }
    }

    #[inline]
    pub(crate) fn agg_summary(&self) -> Option<&SlabAgg> {
        if self.dirty_mut {
            return None;
        }
        Some(self.agg_cache.get_or_init(|| {
            let mut agg = SlabAgg::default();
            self.for_each_occupied(|ro, cell| {
                if let Some(src) = cell.formula.as_deref() {
                    if matches!(cell.value, Value::Error(crate::formula::ErrKind::Calc))
                        || matches!(&cell.value, Value::Text(t) if t.as_ref() == "#CALC!")
                    {
                        agg.has_callable_cache = true;
                    }
                    if !agg.has_summary_formula_hint && formula_has_summary_hint(src) {
                        agg.has_summary_formula_hint = true;
                    }
                }
                agg.push_value(ro, &cell.value);
            });
            Box::new(agg)
        }))
    }

    /// Recompute bitmaps after external `&mut Cell` mutation via legacy `get_mut`.
    pub(crate) fn refresh_masks_from_dense(&mut self) {
        self.dense_cache.take();
        self.agg_cache.take();
        self.dirty_mut = false;
        let MixedSlabRepr::Dense(cells) = &mut self.repr else {
            return;
        };
        while cells.last().is_some_and(Cell::is_blank) {
            cells.pop();
        }
        self.len = cells.len() as u16;
        self.present = [0; 4];
        self.formula_mask = [0; 4];
        for (r, c) in cells.iter().enumerate() {
            if !c.is_blank() {
                self.present[r / 64] |= 1u64 << (r % 64);
                if c.formula.is_some() {
                    self.formula_mask[r / 64] |= 1u64 << (r % 64);
                }
            }
        }
    }

    pub(crate) fn get_mut_cell_legacy(&mut self, ro: u32) -> Option<&mut Cell> {
        if self.dirty_mut {
            self.refresh_masks_from_dense();
        }
        self.dense_cache.take();
        self.agg_cache.take();
        self.dirty_mut = true;
        let idx = ro as usize;
        let vec = self.expand_to_dense();
        vec.get_mut(idx)
    }

    pub fn set(&mut self, ro: u32, cell: Cell) -> (bool, bool) {
        debug_assert!(!cell.is_blank() && ro < PAGE_ROWS);
        if self.dirty_mut {
            self.refresh_masks_from_dense();
        }
        self.dense_cache.take();
        self.agg_cache.take();
        let idx = ro as usize;
        let w = idx / 64;
        let bit = 1u64 << (idx % 64);
        let existed = (self.present[w] & bit) != 0;
        let old_f = (self.formula_mask[w] & bit) != 0;
        let rank_before = rank_in_rows(&self.present, w, bit);
        self.present[w] |= bit;
        if cell.formula.is_some() {
            self.formula_mask[w] |= bit;
        } else {
            self.formula_mask[w] &= !bit;
        }
        if (idx + 1) as u16 > self.len {
            self.len = (idx + 1) as u16;
        }
        match &mut self.repr {
            MixedSlabRepr::Sparse(items) => {
                if existed {
                    items[rank_before] = cell;
                } else {
                    items.insert(rank_before, cell);
                    if items.len() > SPARSE_SLAB_CAP {
                        self.expand_to_dense();
                    }
                }
            }
            MixedSlabRepr::Dense(cells) => {
                grow_slab_vec(cells, self.len as usize, Cell::default());
                cells[idx] = cell;
            }
        }
        (existed, old_f)
    }

    /// Rewrite formulas in place on a uniquely owned `MixedSlab`, avoiding per-cell
    /// `dirty_mut`/`present`/rank overhead and invalidating caches at most once.
    pub(crate) fn rewrite_formulas_in_place<S, F>(
        &mut self,
        base: u32,
        col: u32,
        scratch: &mut S,
        matches_foreign: &(impl Fn(&str) -> bool + Sync),
        rewrite_one: &F,
        any_qual: &mut bool,
        mut on_change: Option<&mut Vec<(CellRef, Arc<str>, Arc<str>)>>,
    ) -> bool
    where
        F: Fn(&mut S, &str) -> Option<Arc<str>> + Sync,
    {
        if !self.dirty_mut && self.formula_mask == [0; 4] {
            return false;
        }
        if self.dirty_mut {
            self.refresh_masks_from_dense();
            if self.formula_mask == [0; 4] {
                return false;
            }
        }
        let mut changed = false;
        match &mut self.repr {
            MixedSlabRepr::Dense(cells) => {
                for w in 0..4 {
                    let mut bits = self.formula_mask[w];
                    while bits != 0 {
                        let tz = bits.trailing_zeros() as usize;
                        bits &= bits - 1;
                        let ro = w * 64 + tz;
                        let Some(cell) = cells.get_mut(ro) else {
                            continue;
                        };
                        let Some(old) = cell.formula.as_deref() else {
                            continue;
                        };
                        if !matches_foreign(old) {
                            continue;
                        }
                        if let Some(new_f) = rewrite_one(scratch, old) {
                            *any_qual |= new_f.contains('!');
                            if let Some(log) = on_change.as_deref_mut() {
                                let prev = cell.formula.replace(Arc::clone(&new_f)).unwrap();
                                log.push((CellRef::new(base + ro as u32, col), prev, new_f));
                            } else {
                                cell.formula = Some(new_f);
                            }
                            changed = true;
                        }
                    }
                }
            }
            MixedSlabRepr::Sparse(items) => {
                let mut rank = 0usize;
                for w in 0..4 {
                    let mut p_bits = self.present[w];
                    let f_word = self.formula_mask[w];
                    while p_bits != 0 {
                        let tz = p_bits.trailing_zeros();
                        let bit = 1u64 << tz;
                        p_bits &= p_bits - 1;
                        if (f_word & bit) != 0 {
                            let cell = &mut items[rank];
                            if let Some(old) = cell.formula.as_deref()
                                && matches_foreign(old)
                                && let Some(new_f) = rewrite_one(scratch, old)
                            {
                                *any_qual |= new_f.contains('!');
                                if let Some(log) = on_change.as_deref_mut() {
                                    let prev = cell.formula.replace(Arc::clone(&new_f)).unwrap();
                                    let ro = w as u32 * 64 + tz;
                                    log.push((CellRef::new(base + ro, col), prev, new_f));
                                } else {
                                    cell.formula = Some(new_f);
                                }
                                changed = true;
                            }
                        }
                        rank += 1;
                    }
                }
            }
        }
        if changed {
            self.dense_cache.take();
            self.agg_cache.take();
        }
        changed
    }

    pub fn set_formula_in_place(&mut self, ro: u32, formula: Arc<str>) -> bool {
        if self.dirty_mut {
            self.refresh_masks_from_dense();
        }
        let idx = ro as usize;
        if idx >= self.len as usize {
            return false;
        }
        let w = idx / 64;
        let bit = 1u64 << (idx % 64);
        if (self.present[w] & bit) == 0 {
            return false;
        }
        self.dense_cache.take();
        self.agg_cache.take();
        let had_formula = (self.formula_mask[w] & bit) != 0;
        self.formula_mask[w] |= bit;
        match &mut self.repr {
            MixedSlabRepr::Sparse(items) => {
                let rank = rank_in_rows(&self.present, w, bit);
                items[rank].formula = Some(formula);
            }
            MixedSlabRepr::Dense(cells) => {
                cells[idx].formula = Some(formula);
            }
        }
        !had_formula
    }

    pub fn set_cached_value(&mut self, ro: u32, value: Value) -> bool {
        if self.dirty_mut {
            self.refresh_masks_from_dense();
        }
        let idx = ro as usize;
        if idx >= self.len as usize {
            return false;
        }
        let w = idx / 64;
        let bit = 1u64 << (idx % 64);
        if (self.present[w] & bit) == 0 {
            return false;
        }
        self.dense_cache.take();
        self.agg_cache.take();
        match &mut self.repr {
            MixedSlabRepr::Sparse(items) => {
                let rank = rank_in_rows(&self.present, w, bit);
                items[rank].value = value;
                if items[rank].is_blank() {
                    items.remove(rank);
                    self.present[w] &= !bit;
                    self.formula_mask[w] &= !bit;
                    self.len = highest_bit_plus_one(&self.present) as u16;
                    return true;
                }
                false
            }
            MixedSlabRepr::Dense(cells) => {
                cells[idx].value = value;
                if cells[idx].is_blank() {
                    self.present[w] &= !bit;
                    self.formula_mask[w] &= !bit;
                    self.len = highest_bit_plus_one(&self.present) as u16;
                    cells.truncate(self.len as usize);
                    self.maybe_compact_sparse();
                    return true;
                }
                false
            }
        }
    }

    pub fn remove(&mut self, ro: u32) -> Option<Cell> {
        if self.dirty_mut {
            self.refresh_masks_from_dense();
        }
        let idx = ro as usize;
        if idx >= self.len as usize {
            return None;
        }
        let w = idx / 64;
        let bit = 1u64 << (idx % 64);
        if (self.present[w] & bit) == 0 {
            return None;
        }
        self.dense_cache.take();
        self.agg_cache.take();
        let rank = rank_in_rows(&self.present, w, bit);
        self.present[w] &= !bit;
        self.formula_mask[w] &= !bit;
        self.len = highest_bit_plus_one(&self.present) as u16;
        let old = match &mut self.repr {
            MixedSlabRepr::Sparse(items) => items.remove(rank),
            MixedSlabRepr::Dense(cells) => {
                let old = std::mem::take(&mut cells[idx]);
                cells.truncate(self.len as usize);
                old
            }
        };
        if self.present == [0; 4] {
            self.repr = MixedSlabRepr::Sparse(Vec::new());
        } else {
            self.maybe_compact_sparse();
        }
        Some(old)
    }

    pub fn clear_range(&mut self, lo: usize, hi_incl: usize) -> (usize, [u64; 4]) {
        if self.dirty_mut {
            self.refresh_masks_from_dense();
        }
        let end = (hi_incl + 1).min(self.len as usize);
        if lo >= end {
            return (0, [0; 4]);
        }
        let m = row_range_mask(lo as u32, (end - 1) as u32);
        let removed_mask = [
            self.present[0] & m[0],
            self.present[1] & m[1],
            self.present[2] & m[2],
            self.present[3] & m[3],
        ];
        let removed = (removed_mask[0].count_ones()
            + removed_mask[1].count_ones()
            + removed_mask[2].count_ones()
            + removed_mask[3].count_ones()) as usize;
        if removed == 0 {
            return (0, [0; 4]);
        }
        self.dense_cache.take();
        self.agg_cache.take();
        match &mut self.repr {
            MixedSlabRepr::Sparse(items) => {
                let lo_rank = count_bits_below(&self.present, lo as u32);
                items.drain(lo_rank..lo_rank + removed);
            }
            MixedSlabRepr::Dense(cells) => {
                for c in &mut cells[lo..end] {
                    *c = Cell::default();
                }
            }
        }
        for w in 0..4 {
            self.present[w] &= !m[w];
            self.formula_mask[w] &= !m[w];
        }
        self.len = highest_bit_plus_one(&self.present) as u16;
        if let MixedSlabRepr::Dense(cells) = &mut self.repr {
            cells.truncate(self.len as usize);
        }
        if self.present == [0; 4] {
            self.repr = MixedSlabRepr::Sparse(Vec::new());
        } else {
            self.maybe_compact_sparse();
        }
        (removed, removed_mask)
    }
}

/// Typed 256-row column slab:
/// - `Numbers`: pure `f64` column page (8 B/row + 32 B presence bitmap, zero formula overhead).
/// - `Values`: non-formula value column page (`Sparse` / 1-byte `DictText` / `Dense`, `[u64; 4]` bitmap).
/// - `Mixed`: formula-bearing column page (`Sparse` / `Dense`, `[u64; 4]` occupancy + formula bitmaps).
#[derive(Clone, Debug, PartialEq)]
pub enum ColSlab {
    Numbers(NumberSlab),
    Values(ValueSlab),
    Mixed(MixedSlab),
}

/// Zero-copy borrowed slice of a column slab across `[start..end)` of a single 256-row page.
#[derive(Clone, Copy, Debug)]
pub enum ColSlice<'a> {
    Numbers {
        present: [u64; 4],
        start: usize,
        values: &'a [f64],
    },
    Values(&'a [Value]),
    Mixed(&'a [Cell]),
}

impl<'a> ColSlice<'a> {
    #[inline]
    pub fn len(&self) -> usize {
        match self {
            Self::Numbers { values, .. } => values.len(),
            Self::Values(vs) => vs.len(),
            Self::Mixed(cs) => cs.len(),
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub fn numbers_all_present(present: &[u64; 4], start: usize, len: usize) -> bool {
        NumberSlab::all_present_in(present, start, len)
    }

    #[inline]
    pub fn numbers_present_count(present: &[u64; 4], start: usize, len: usize) -> usize {
        NumberSlab::present_count_in(present, start, len)
    }
}

/// Lightweight zero-allocation borrowed view of a single occupied cell in any `ColSlab`.
#[derive(Clone, Copy, Debug)]
pub enum CellView<'a> {
    Number(f64),
    Value(&'a Value),
    Cell(&'a Cell),
}

impl<'a> CellView<'a> {
    #[inline]
    pub(crate) fn literal_text(&self) -> Option<&'a crate::model::CellText> {
        match *self {
            Self::Value(Value::Text(t)) => Some(t),
            Self::Cell(Cell { value: Value::Text(t), formula: None }) => Some(t),
            _ => None,
        }
    }

    #[inline]
    pub fn value(&self) -> Cow<'a, Value> {
        match *self {
            Self::Number(n) => Cow::Owned(Value::Number(n)),
            Self::Value(v) => Cow::Borrowed(v),
            Self::Cell(c) => Cow::Borrowed(&c.value),
        }
    }

    #[inline]
    pub fn as_f64(&self) -> Option<f64> {
        match *self {
            Self::Number(n) => Some(n),
            Self::Value(Value::Number(n)) => Some(*n),
            Self::Cell(c) => match c.value {
                Value::Number(n) => Some(n),
                _ => None,
            },
            _ => None,
        }
    }

    #[inline]
    pub fn as_str(&self) -> Option<&'a str> {
        match *self {
            Self::Number(_) => None,
            Self::Value(Value::Text(s)) => Some(s.as_ref()),
            Self::Cell(c) => match &c.value {
                Value::Text(s) => Some(s.as_ref()),
                _ => None,
            },
            _ => None,
        }
    }

    #[inline]
    pub fn formula(&self) -> Option<&'a str> {
        match *self {
            Self::Cell(c) => c.formula.as_deref(),
            _ => None,
        }
    }

    #[inline]
    pub fn formula_arc(&self) -> Option<&'a Arc<str>> {
        match *self {
            Self::Cell(c) => c.formula.as_ref(),
            _ => None,
        }
    }

    #[inline]
    pub fn has_formula(&self) -> bool {
        matches!(self, Self::Cell(c) if c.formula.is_some())
    }

    #[inline]
    pub fn is_blank(&self) -> bool {
        match *self {
            Self::Number(_) => false,
            Self::Value(v) => matches!(v, Value::Empty),
            Self::Cell(c) => c.is_blank(),
        }
    }

    #[inline]
    pub fn to_cell(&self) -> Cell {
        match *self {
            Self::Number(n) => Cell {
                value: Value::Number(n),
                formula: None,
            },
            Self::Value(v) => Cell {
                value: v.clone(),
                formula: None,
            },
            Self::Cell(c) => c.clone(),
        }
    }

    #[inline]
    pub fn to_cow(&self) -> Cow<'a, Cell> {
        match *self {
            Self::Number(n) => Cow::Owned(Cell {
                value: Value::Number(n),
                formula: None,
            }),
            Self::Value(v) => Cow::Owned(Cell {
                value: v.clone(),
                formula: None,
            }),
            Self::Cell(c) => Cow::Borrowed(c),
        }
    }

    #[inline]
    pub fn same_stored_value(&self, other: &CellView<'_>) -> bool {
        match (*self, *other) {
            (CellView::Number(a), CellView::Number(b)) => a.to_bits() == b.to_bits(),
            (CellView::Number(a), CellView::Value(Value::Number(b))) => a.to_bits() == b.to_bits(),
            (CellView::Value(Value::Number(a)), CellView::Number(b)) => a.to_bits() == b.to_bits(),
            (CellView::Number(a), CellView::Cell(c)) => {
                matches!(c.value, Value::Number(b) if a.to_bits() == b.to_bits())
            }
            (CellView::Cell(c), CellView::Number(b)) => {
                matches!(c.value, Value::Number(a) if a.to_bits() == b.to_bits())
            }
            (CellView::Value(a), CellView::Value(b)) => a.same_stored_value(b),
            (CellView::Value(a), CellView::Cell(b)) => a.same_stored_value(&b.value),
            (CellView::Cell(a), CellView::Value(b)) => a.value.same_stored_value(b),
            (CellView::Cell(a), CellView::Cell(b)) => a.value.same_stored_value(&b.value),
            _ => false,
        }
    }

    #[inline]
    pub fn same_cell(&self, other: &CellView<'_>) -> bool {
        self.formula() == other.formula() && self.same_stored_value(other)
    }

    #[inline]
    pub fn same_input(&self, other: &CellView<'_>) -> bool {
        if self.has_formula() || other.has_formula() {
            return self.formula() == other.formula();
        }
        self.same_stored_value(other)
    }

    #[inline]
    pub fn eq_cell(&self, other: &Cell) -> bool {
        if other.formula.is_none() && let Value::Text(b) = &other.value && let Some(a) = self.literal_text() {
            return a.same_stored_value(b);
        }
        match *self {
            Self::Number(n) => other.formula.is_none() && other.value == Value::Number(n),
            Self::Value(v) => other.formula.is_none() && other.value == *v,
            Self::Cell(c) => c == other,
        }
    }

    #[inline]
    pub fn heap_bytes(&self) -> usize {
        match *self {
            Self::Number(_) => 0,
            Self::Value(v) => match v {
                Value::Text(s) => s.len(),
                _ => 0,
            },
            Self::Cell(c) => crate::undo::cell_heap_bytes(c),
        }
    }
}

impl ColSlab {
    #[inline]
    pub fn new_numbers() -> Self {
        Self::Numbers(NumberSlab::default())
    }

    #[inline]
    pub fn new_values() -> Self {
        Self::Values(ValueSlab::default())
    }

    #[inline]
    pub fn new_mixed() -> Self {
        Self::Mixed(MixedSlab::default())
    }

    #[inline]
    pub fn is_numbers(&self) -> bool {
        matches!(self, Self::Numbers(_))
    }

    #[inline]
    pub fn is_values(&self) -> bool {
        matches!(self, Self::Values(_))
    }

    #[inline]
    pub fn is_mixed(&self) -> bool {
        matches!(self, Self::Mixed(_))
    }

    #[inline]
    pub fn len(&self) -> usize {
        match self {
            Self::Numbers(ns) => ns.values.len(),
            Self::Values(vs) => vs.len(),
            Self::Mixed(cs) => cs.len(),
        }
    }

    #[inline]
    pub fn capacity(&self) -> usize {
        match self {
            Self::Numbers(ns) => ns.values.capacity(),
            Self::Values(vs) => vs.capacity(),
            Self::Mixed(cs) => cs.capacity(),
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        match self {
            Self::Numbers(ns) => ns.is_empty(),
            Self::Values(vs) => vs.is_empty(),
            Self::Mixed(cs) => cs.is_empty(),
        }
    }

    #[inline]
    pub fn payload_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + match self {
                Self::Numbers(ns) => ns.values.capacity() * std::mem::size_of::<f64>(),
                Self::Values(vs) => vs.heap_payload_bytes(),
                Self::Mixed(cs) => cs.heap_payload_bytes(),
            }
    }

    #[inline]
    pub fn contains(&self, ro: u32) -> bool {
        match self {
            Self::Numbers(ns) => ns.contains(ro),
            Self::Values(vs) => vs.contains(ro),
            Self::Mixed(cs) => cs.contains(ro),
        }
    }

    #[inline]
    pub fn get_view(&self, ro: u32) -> Option<CellView<'_>> {
        match self {
            Self::Numbers(ns) => ns.get(ro).map(CellView::Number),
            Self::Values(vs) => vs.get_val(ro as usize).map(CellView::Value),
            Self::Mixed(cs) => cs.get_cell(ro as usize).map(CellView::Cell),
        }
    }

    #[inline]
    pub fn get_cow(&self, ro: u32) -> Option<Cow<'_, Cell>> {
        self.get_view(ro).map(|v| v.to_cow())
    }

    #[inline]
    pub fn get_f64(&self, ro: u32) -> Option<f64> {
        match self {
            Self::Numbers(ns) => ns.get(ro),
            Self::Values(vs) => match vs.get_val(ro as usize)? {
                Value::Number(n) => Some(*n),
                _ => None,
            },
            Self::Mixed(cs) => match &cs.get_cell(ro as usize)?.value {
                Value::Number(n) => Some(*n),
                _ => None,
            },
        }
    }

    #[inline]
    pub fn get_f64_plain(&self, ro: u32) -> Option<f64> {
        match self {
            Self::Numbers(ns) => ns.get(ro),
            Self::Values(vs) => match vs.get_val(ro as usize)? {
                Value::Number(n) => Some(*n),
                _ => None,
            },
            Self::Mixed(cs) => {
                let c = cs.get_cell(ro as usize)?;
                if c.formula.is_some() {
                    return None;
                }
                match c.value {
                    Value::Number(n) => Some(n),
                    _ => None,
                }
            }
        }
    }

    #[inline]
    pub fn value_ref(&self, ro: u32) -> Option<Cow<'_, Value>> {
        match self {
            Self::Numbers(ns) => ns.get(ro).map(|n| Cow::Owned(Value::Number(n))),
            Self::Values(vs) => vs.get_val(ro as usize).map(Cow::Borrowed),
            Self::Mixed(cs) => cs.get_cell(ro as usize).map(|c| Cow::Borrowed(&c.value)),
        }
    }

    #[inline]
    pub fn value(&self, ro: u32) -> Value {
        match self {
            Self::Numbers(ns) => ns.get(ro).map_or(Value::Empty, Value::Number),
            Self::Values(vs) => vs.get_val(ro as usize).cloned().unwrap_or_default(),
            Self::Mixed(cs) => cs
                .get_cell(ro as usize)
                .map(|c| c.value.clone())
                .unwrap_or_default(),
        }
    }

    #[inline]
    pub fn formula_of(&self, ro: u32) -> Option<&str> {
        match self {
            Self::Numbers(_) | Self::Values(_) => None,
            Self::Mixed(cs) => cs.get_cell(ro as usize)?.formula.as_deref(),
        }
    }

    #[inline]
    pub fn formula_arc_of(&self, ro: u32) -> Option<&Arc<str>> {
        match self {
            Self::Numbers(_) | Self::Values(_) => None,
            Self::Mixed(cs) => cs.get_cell(ro as usize)?.formula.as_ref(),
        }
    }

    #[inline]
    pub fn row_mask(&self) -> [u64; 4] {
        match self {
            Self::Numbers(ns) => ns.present,
            Self::Values(vs) => vs.present,
            Self::Mixed(cs) => cs.row_mask(),
        }
    }

    #[inline]
    pub fn row_mask_from(&self, begin: usize) -> [u64; 4] {
        match self {
            Self::Numbers(ns) => mask_from_offset(&ns.present, begin),
            Self::Values(vs) => vs.row_mask_from(begin),
            Self::Mixed(cs) => cs.row_mask_from(begin),
        }
    }

    #[inline]
    pub(crate) fn agg_summary(&self) -> Option<&SlabAgg> {
        match self {
            Self::Numbers(ns) => Some(ns.agg_summary()),
            Self::Values(vs) => Some(vs.agg_summary()),
            Self::Mixed(cs) => cs.agg_summary(),
        }
    }

    #[inline]
    pub fn occupied_count(&self) -> usize {
        match self {
            Self::Numbers(ns) => ns.occupied_count(),
            Self::Values(vs) => vs.occupied_count(),
            Self::Mixed(cs) => cs.occupied_count(),
        }
    }

    #[inline]
    pub fn first_last_occupied(&self) -> Option<(u32, u32)> {
        match self {
            Self::Numbers(ns) => ns.first_last_occupied(),
            Self::Values(vs) => vs.first_last_occupied(),
            Self::Mixed(cs) => cs.first_last_occupied(),
        }
    }

    #[inline]
    pub fn has_any_in(&self, lo: usize, hi_excl: usize) -> bool {
        match self {
            Self::Numbers(ns) => ns.has_any_in(lo, hi_excl),
            Self::Values(vs) => vs.has_any_in(lo, hi_excl),
            Self::Mixed(cs) => cs.has_any_in(lo, hi_excl),
        }
    }

    #[inline]
    pub fn next_occupied_from(&self, lo: usize) -> Option<u32> {
        match self {
            Self::Numbers(ns) => ns.next_occupied_from(lo),
            Self::Values(vs) => vs.next_occupied_from(lo),
            Self::Mixed(cs) => cs.next_occupied_from(lo),
        }
    }

    #[inline]
    pub fn prev_occupied_before(&self, hi_excl: usize) -> Option<u32> {
        match self {
            Self::Numbers(ns) => ns.prev_occupied_before(hi_excl),
            Self::Values(vs) => vs.prev_occupied_before(hi_excl),
            Self::Mixed(cs) => cs.prev_occupied_before(hi_excl),
        }
    }

    #[inline]
    pub fn as_slice(&self, start: usize, end: usize) -> ColSlice<'_> {
        let clamped_end = end.min(self.len());
        let clamped_start = start.min(clamped_end);
        match self {
            Self::Numbers(ns) => ColSlice::Numbers {
                present: ns.present,
                start: clamped_start,
                values: &ns.values[clamped_start..clamped_end],
            },
            Self::Values(vs) => ColSlice::Values(&vs[clamped_start..clamped_end]),
            Self::Mixed(cs) => ColSlice::Mixed(&cs[clamped_start..clamped_end]),
        }
    }

    pub fn slice_eq(
        &self,
        a_start: usize,
        a_end: usize,
        other: &ColSlab,
        b_start: usize,
        b_end: usize,
    ) -> bool {
        let len_a = a_end.saturating_sub(a_start);
        let len_b = b_end.saturating_sub(b_start);
        if len_a != len_b {
            return false;
        }
        if len_a == 0 {
            return true;
        }
        if a_start == b_start {
            let m = row_range_mask(a_start as u32, (a_end - 1) as u32);
            let ma = self.row_mask();
            let mb = other.row_mask();
            if (ma[0] & m[0]) != (mb[0] & m[0])
                || (ma[1] & m[1]) != (mb[1] & m[1])
                || (ma[2] & m[2]) != (mb[2] & m[2])
                || (ma[3] & m[3]) != (mb[3] & m[3])
            {
                return false;
            }
            if let (Self::Numbers(na), Self::Numbers(nb)) = (self, other) {
                let sa = &na.values[a_start..a_end.min(na.values.len())];
                let sb = &nb.values[b_start..b_end.min(nb.values.len())];
                return sa == sb;
            }
        }
        for i in 0..len_a {
            let va = self.get_view((a_start + i) as u32);
            let vb = other.get_view((b_start + i) as u32);
            let same = match (va, vb) {
                (None, None) => true,
                (Some(x), Some(y)) => x.formula() == y.formula() && x.value() == y.value(),
                _ => false,
            };
            if !same {
                return false;
            }
        }
        true
    }

    pub fn promote_to_values(&mut self) -> &mut ValueSlab {
        match self {
            Self::Numbers(ns) => {
                let len = ns.values.len();
                let occ = ns.occupied_count();
                let vs = if occ <= SPARSE_SLAB_CAP {
                    let mut items = Vec::with_capacity(occ);
                    for w in 0..4 {
                        let mut bits = ns.present[w];
                        while bits != 0 {
                            let tz = bits.trailing_zeros() as usize;
                            bits &= bits - 1;
                            items.push(Value::Number(ns.values[w * 64 + tz]));
                        }
                    }
                    ValueSlab {
                        present: ns.present,
                        len: len as u16,
                        repr: ValueSlabRepr::Sparse(items),
                        dense_cache: OnceLock::new(),
                        agg_cache: OnceLock::new(),
                    }
                } else {
                    let mut vals = Vec::with_capacity(len);
                    for r in 0..len {
                        if (ns.present[r / 64] & (1u64 << (r % 64))) != 0 {
                            vals.push(Value::Number(ns.values[r]));
                        } else {
                            vals.push(Value::Empty);
                        }
                    }
                    ValueSlab {
                        present: ns.present,
                        len: len as u16,
                        repr: ValueSlabRepr::Dense(vals),
                        dense_cache: OnceLock::new(),
                        agg_cache: OnceLock::new(),
                    }
                };
                *self = Self::Values(vs);
                match self {
                    Self::Values(v) => v,
                    _ => unreachable!(),
                }
            }
            Self::Values(v) => v,
            Self::Mixed(_) => unreachable!("cannot demote Mixed via promote_to_values"),
        }
    }

    pub fn promote_to_mixed(&mut self) -> &mut MixedSlab {
        match self {
            Self::Numbers(ns) => {
                let len = ns.values.len();
                let occ = ns.occupied_count();
                let ms = if occ <= SPARSE_SLAB_CAP {
                    let mut items = Vec::with_capacity(occ);
                    for w in 0..4 {
                        let mut bits = ns.present[w];
                        while bits != 0 {
                            let tz = bits.trailing_zeros() as usize;
                            bits &= bits - 1;
                            items.push(Cell {
                                value: Value::Number(ns.values[w * 64 + tz]),
                                formula: None,
                            });
                        }
                    }
                    MixedSlab {
                        present: ns.present,
                        formula_mask: [0; 4],
                        len: len as u16,
                        dirty_mut: false,
                        repr: MixedSlabRepr::Sparse(items),
                        dense_cache: OnceLock::new(),
                        agg_cache: OnceLock::new(),
                    }
                } else {
                    let mut cells = Vec::with_capacity(len);
                    for r in 0..len {
                        if (ns.present[r / 64] & (1u64 << (r % 64))) != 0 {
                            cells.push(Cell {
                                value: Value::Number(ns.values[r]),
                                formula: None,
                            });
                        } else {
                            cells.push(Cell::default());
                        }
                    }
                    MixedSlab {
                        present: ns.present,
                        formula_mask: [0; 4],
                        len: len as u16,
                        dirty_mut: false,
                        repr: MixedSlabRepr::Dense(cells),
                        dense_cache: OnceLock::new(),
                        agg_cache: OnceLock::new(),
                    }
                };
                *self = Self::Mixed(ms);
            }
            Self::Values(vs) => {
                let owned = std::mem::take(vs);
                let present = owned.present;
                let len = owned.len;
                let occ = owned.occupied_count();
                let ms = if occ <= SPARSE_SLAB_CAP {
                    let mut items = Vec::with_capacity(occ);
                    owned.for_each_occupied(|_, v| {
                        items.push(Cell {
                            value: v.clone(),
                            formula: None,
                        });
                    });
                    MixedSlab {
                        present,
                        formula_mask: [0; 4],
                        len,
                        dirty_mut: false,
                        repr: MixedSlabRepr::Sparse(items),
                        dense_cache: OnceLock::new(),
                        agg_cache: OnceLock::new(),
                    }
                } else {
                    let cells: Vec<Cell> = owned
                        .into_vec()
                        .into_iter()
                        .map(|value| Cell {
                            value,
                            formula: None,
                        })
                        .collect();
                    MixedSlab {
                        present,
                        formula_mask: [0; 4],
                        len,
                        dirty_mut: false,
                        repr: MixedSlabRepr::Dense(cells),
                        dense_cache: OnceLock::new(),
                        agg_cache: OnceLock::new(),
                    }
                };
                *self = Self::Mixed(ms);
            }
            Self::Mixed(_) => {}
        }
        match self {
            Self::Mixed(c) => c,
            _ => unreachable!(),
        }
    }

    /// Automatically demote `Mixed -> Numbers / Values` when all formulas are cleared,
    /// and `Values -> Numbers` when all remaining occupied cells are plain numbers.
    pub fn try_demote(&mut self) {
        match self {
            Self::Numbers(_) => {}
            Self::Values(vs) => {
                if vs.all_numbers() {
                    *self = Self::Numbers(vs.to_number_slab());
                }
            }
            Self::Mixed(cs) => {
                if cs.is_empty() || cs.has_formulas() {
                    return;
                }
                if cs.dirty_mut {
                    cs.refresh_masks_from_dense();
                }
                let present = cs.present;
                let len = cs.len as usize;
                let mut all_num = true;
                cs.for_each_occupied(|_, c| {
                    if !matches!(c.value, Value::Number(_)) {
                        all_num = false;
                    }
                });
                if all_num {
                    let mut values = vec![0.0; len];
                    cs.for_each_occupied(|ro, c| {
                        if let Value::Number(n) = c.value {
                            values[ro] = n;
                        }
                    });
                    *self = Self::Numbers(NumberSlab::from_parts(present, values));
                } else {
                    let owned = std::mem::take(cs);
                    let vals: Vec<Value> = owned.into_vec().into_iter().map(|c| c.value).collect();
                    *self = Self::Values(ValueSlab::from_vec(vals));
                }
            }
        }
    }

    /// Write a non-blank `cell` at row offset `ro`, upgrading/demoting the slab in place if necessary.
    /// Returns `(existed, old_has_formula)`.
    #[inline]
    pub fn set(&mut self, ro: u32, cell: Cell) -> (bool, bool) {
        debug_assert!(!cell.is_blank() && ro < PAGE_ROWS);
        if cell.formula.is_none() {
            if let Value::Number(n) = cell.value {
                return match self {
                    Self::Numbers(ns) => (ns.set(ro, n), false),
                    Self::Values(vs) => {
                        let existed = vs.set(ro, Value::Number(n));
                        if existed && vs.all_numbers() {
                            *self = Self::Numbers(vs.to_number_slab());
                        }
                        (existed, false)
                    }
                    Self::Mixed(cs) => {
                        let (existed, old_f) = cs.set(ro, cell);
                        if old_f && !cs.has_formulas() {
                            self.try_demote();
                        }
                        (existed, old_f)
                    }
                };
            }
            match self {
                Self::Numbers(_) => {
                    let vs = self.promote_to_values();
                    (vs.set(ro, cell.value), false)
                }
                Self::Values(vs) => (vs.set(ro, cell.value), false),
                Self::Mixed(cs) => {
                    let (existed, old_f) = cs.set(ro, cell);
                    if old_f && !cs.has_formulas() {
                        self.try_demote();
                    }
                    (existed, old_f)
                }
            }
        } else {
            let cs = self.promote_to_mixed();
            cs.set(ro, cell)
        }
    }

    #[inline]
    pub fn set_formula_cache(&mut self, ro: u32, value: Value) -> bool {
        match self {
            Self::Numbers(ns) => match value {
                Value::Empty => {
                    ns.remove(ro);
                    true
                }
                Value::Number(n) => {
                    ns.set(ro, n);
                    false
                }
                other => {
                    let vs = self.promote_to_values();
                    vs.set(ro, other);
                    false
                }
            },
            Self::Values(vs) => {
                if !vs.contains(ro) {
                    return false;
                }
                if value.is_empty() {
                    vs.remove(ro);
                    if vs.all_numbers() {
                        *self = Self::Numbers(vs.to_number_slab());
                    }
                    true
                } else {
                    vs.set(ro, value);
                    false
                }
            }
            Self::Mixed(cs) => cs.set_cached_value(ro, value),
        }
    }

    pub fn remove(&mut self, ro: u32) -> Option<Cell> {
        match self {
            Self::Numbers(ns) => ns.remove(ro).map(|n| Cell {
                value: Value::Number(n),
                formula: None,
            }),
            Self::Values(vs) => {
                let old = vs.remove(ro)?;
                if !matches!(old, Value::Number(_)) && vs.all_numbers() {
                    *self = Self::Numbers(vs.to_number_slab());
                }
                Some(Cell {
                    value: old,
                    formula: None,
                })
            }
            Self::Mixed(cs) => {
                let old = cs.remove(ro)?;
                if old.formula.is_some() && !cs.has_formulas() {
                    self.try_demote();
                }
                Some(old)
            }
        }
    }

    pub fn clear_range(&mut self, lo: usize, hi_incl: usize) -> (usize, [u64; 4]) {
        match self {
            Self::Numbers(ns) => ns.clear_range(lo, hi_incl),
            Self::Values(vs) => {
                let res = vs.clear_range(lo, hi_incl);
                if res.0 > 0 && vs.all_numbers() {
                    *self = Self::Numbers(vs.to_number_slab());
                }
                res
            }
            Self::Mixed(cs) => {
                let res = cs.clear_range(lo, hi_incl);
                if res.0 > 0 && !cs.has_formulas() {
                    self.try_demote();
                }
                res
            }
        }
    }

    /// Extract rows `lo..len` into a compact tail slab, clearing them from `self`.
    pub fn take_tail(&mut self, lo: usize) -> Option<(ColSlab, [u64; 4])> {
        if self.len() <= lo {
            return None;
        }
        match self {
            Self::Numbers(ns) => {
                let m = row_range_mask(lo as u32, (ns.values.len() - 1) as u32);
                let tail_present = [
                    ns.present[0] & m[0],
                    ns.present[1] & m[1],
                    ns.present[2] & m[2],
                    ns.present[3] & m[3],
                ];
                if tail_present == [0; 4] {
                    return None;
                }
                let tail_len = highest_bit_plus_one(&tail_present);
                let mut tail_vals = vec![0.0; tail_len];
                tail_vals[lo..tail_len].copy_from_slice(&ns.values[lo..tail_len]);
                ns.agg_cache.take();
                for w in 0..4 {
                    ns.present[w] &= !m[w];
                }
                ns.values[lo..].fill(0.0);
                ns.values.truncate(highest_bit_plus_one(&ns.present));
                Some((
                    Self::Numbers(NumberSlab::from_parts(tail_present, tail_vals)),
                    tail_present,
                ))
            }
            Self::Values(vs) => {
                let bits = vs.row_mask_from(lo);
                if bits == [0; 4] {
                    return None;
                }
                let mut tail = vec![Value::Empty; vs.len()];
                for w in (lo / 64)..4 {
                    let mut b = bits[w];
                    while b != 0 {
                        let tz = b.trailing_zeros() as usize;
                        b &= b - 1;
                        let r = w * 64 + tz;
                        if let Some(v) = vs.get_val(r) {
                            tail[r] = v.clone();
                        }
                    }
                }
                vs.clear_range(lo, PAGE_ROWS as usize - 1);
                if vs.all_numbers() {
                    *self = Self::Numbers(vs.to_number_slab());
                }
                let mut tail_slab = Self::Values(ValueSlab::from_vec(tail));
                tail_slab.try_demote();
                Some((tail_slab, bits))
            }
            Self::Mixed(cs) => {
                let bits = cs.row_mask_from(lo);
                if bits == [0; 4] {
                    return None;
                }
                let mut tail = vec![Cell::default(); cs.len()];
                for w in (lo / 64)..4 {
                    let mut b = bits[w];
                    while b != 0 {
                        let tz = b.trailing_zeros() as usize;
                        b &= b - 1;
                        let r = w * 64 + tz;
                        if let Some(c) = cs.get_cell(r) {
                            tail[r] = c.clone();
                        }
                    }
                }
                cs.clear_range(lo, PAGE_ROWS as usize - 1);
                if !cs.has_formulas() {
                    self.try_demote();
                }
                let mut tail_slab = Self::Mixed(MixedSlab::from_vec(tail));
                tail_slab.try_demote();
                Some((tail_slab, bits))
            }
        }
    }

    pub fn new_empty_like(&self) -> Self {
        match self {
            Self::Numbers(_) => Self::new_numbers(),
            Self::Values(_) => Self::new_values(),
            Self::Mixed(_) => Self::new_mixed(),
        }
    }

    /// Move entries in `src_start..src_end` out of `self` (leaving them blank in `self`)
    /// into `dst` starting at `dst_off`, preserving compact types whenever possible.
    pub fn move_range_into(
        &mut self,
        src_start: usize,
        src_end: usize,
        dst: &mut ColSlab,
        dst_off: usize,
    ) {
        let end = src_end.min(self.len());
        if src_start >= end {
            return;
        }
        let m = row_range_mask(src_start as u32, (end - 1) as u32);
        let sm = self.row_mask();
        let active = [
            sm[0] & m[0],
            sm[1] & m[1],
            sm[2] & m[2],
            sm[3] & m[3],
        ];
        if active == [0; 4] {
            return;
        }
        if let (Self::Numbers(sa), Self::Numbers(db)) = (&mut *self, &mut *dst) {
            sa.agg_cache.take();
            db.agg_cache.take();
            let last_src = prev_bit_before(&active, end).unwrap() as usize;
            let max_dst = dst_off + (last_src - src_start);
            if db.values.len() <= max_dst {
                grow_slab_vec(&mut db.values, max_dst + 1, 0.0);
            }
            for w in (src_start / 64)..=((end - 1) / 64) {
                let mut bits = active[w];
                while bits != 0 {
                    let tz = bits.trailing_zeros() as usize;
                    bits &= bits - 1;
                    let sr = w * 64 + tz;
                    let dr = dst_off + (sr - src_start);
                    db.values[dr] = sa.values[sr];
                    db.present[dr / 64] |= 1u64 << (dr % 64);
                    sa.values[sr] = 0.0;
                }
            }
            for w in 0..4 {
                sa.present[w] &= !m[w];
            }
            sa.values.truncate(highest_bit_plus_one(&sa.present));
            return;
        }
        for w in (src_start / 64)..=((end - 1) / 64) {
            let mut bits = active[w];
            while bits != 0 {
                let tz = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                let sr = w * 64 + tz;
                let dr = (dst_off + (sr - src_start)) as u32;
                if let Some(view) = self.get_view(sr as u32) {
                    dst.set(dr, view.to_cell());
                }
            }
        }
        self.clear_range(src_start, end - 1);
    }

    /// Recompute row mask and max row (+1) for this slab; returns `None` if completely empty.
    pub fn scan_mask(&self) -> Option<([u64; 4], u32)> {
        let pm = self.row_mask();
        if pm == [0; 4] {
            None
        } else {
            Some((pm, highest_bit_plus_one(&pm) as u32))
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Page {
    /// Unrestricted cell mutation may introduce a qualified reference. Merely
    /// writing a formula's cached result does not invalidate this fast path.
    pub(crate) may_have_qualified_formula: bool,
    pub(crate) may_have_formula: bool,
    /// 本页已触及的最大行数（≤ PAGE_ROWS）
    pub(crate) n_rows: u32,
    /// 本页非空行的超集位图（256 行 = 4 × u64），供 `iter_rect` 一步跳过空行。
    pub(crate) row_mask: [u64; 4],
    /// 紧凑页列目录（低列宽 `<256` 定长直达，远端列自动切换 64 列块位图 + `POPCNT` rank）。
    pub(crate) cols: PageCols<ColSlab>,
}

impl Page {
    /// Formula masks are exact on tracked slabs. The iterator scans actual
    /// cells for slabs exposed through a mutable cell reference.
    pub(crate) fn formula_cells(&self, page_index: u32) -> impl Iterator<Item = (CellRef, &Cell)> {
        let base = page_index * PAGE_ROWS;
        self.cols.iter_entries().flat_map(move |(col, slab)| {
            MixedFormulaIter::new(base, col, slab.as_ref())
        })
    }

    #[inline]
    pub(crate) fn has_col(&self, c: u32) -> bool {
        self.cols.has_col(c)
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.cols.is_empty()
    }

    #[allow(dead_code)]
    #[inline]
    pub(crate) fn get_col(&self, c: u32) -> Option<&Arc<ColSlab>> {
        self.cols.get(c)
    }

    pub(crate) fn rebuild_masks(&mut self) {
        self.row_mask = [0; 4];
        self.n_rows = 0;
        let mut any_mixed = false;
        let row_mask = &mut self.row_mask;
        let n_rows = &mut self.n_rows;
        self.cols.retain_mut(|_c, arc| {
            if let Some(slab) = Arc::get_mut(arc) {
                if let ColSlab::Mixed(cs) = slab
                    && cs.dirty_mut
                {
                    cs.refresh_masks_from_dense();
                }
                slab.try_demote();
            }
            if let Some((m, max_r)) = arc.scan_mask() {
                for w in 0..4 {
                    row_mask[w] |= m[w];
                }
                *n_rows = (*n_rows).max(max_r);
                if arc.is_mixed() {
                    any_mixed = true;
                }
                true
            } else {
                false
            }
        });
        if !any_mixed {
            self.may_have_formula = false;
            self.may_have_qualified_formula = false;
        }
    }

    #[inline]
    fn set(&mut self, r_off: u32, c: u32, cell: Cell) -> (bool, bool) {
        self.row_mask[(r_off / 64) as usize] |= 1u64 << (r_off % 64);
        if r_off >= self.n_rows {
            self.n_rows = r_off + 1;
        }
        let slot = if cell.formula.is_some() {
            self.cols
                .get_or_insert_with(c, || Arc::new(ColSlab::new_mixed()))
        } else if matches!(cell.value, Value::Number(_)) {
            self.cols
                .get_or_insert_with(c, || Arc::new(ColSlab::new_numbers()))
        } else {
            self.cols
                .get_or_insert_with(c, || Arc::new(ColSlab::new_values()))
        };
        Arc::make_mut(slot).set(r_off, cell)
    }

    #[inline]
    pub(crate) fn get_view(&self, r_off: u32, c: u32) -> Option<CellView<'_>> {
        self.cols.get(c)?.get_view(r_off)
    }

    #[inline]
    pub(crate) fn contains(&self, r_off: u32, c: u32) -> bool {
        self.cols.get(c).is_some_and(|s| s.contains(r_off))
    }

    #[inline]
    fn get_mut_mixed(&mut self, r_off: u32, c: u32) -> Option<&mut Cell> {
        let slot = self.cols.get_mut(c)?;
        if !slot.contains(r_off) {
            return None;
        }
        Arc::make_mut(slot)
            .promote_to_mixed()
            .get_mut_cell_legacy(r_off)
    }

    /// Iterate non-empty column indices in `[c1..=c2]` in ascending order via bit-scan.
    #[inline]
    pub(crate) fn iter_nonempty_cols(&self, c1: u32, c2: u32) -> PageColIdxIter<'_, ColSlab> {
        self.cols.iter_nonempty_cols(c1, c2)
    }
}

/// Snapshots share an identity until a writer forks. The counter alone can
/// coincide on independently edited copies (for example after undo).
#[derive(Clone, Debug, Default)]
pub struct CellVersion {
    lineage: Arc<()>,
    revision: u64,
}

impl PartialEq for CellVersion {
    fn eq(&self, other: &Self) -> bool {
        self.revision == other.revision && Arc::ptr_eq(&self.lineage, &other.lineage)
    }
}

impl CellVersion {
    fn advance(&mut self) {
        if Arc::strong_count(&self.lineage) > 1 {
            self.lineage = Arc::new(());
        }
        self.revision = self.revision.wrapping_add(1);
    }
}

pub(crate) struct GatheredSlab {
    pub(crate) cells: Arc<ColSlab>,
    pub(crate) row_mask: [u64; 4],
}

pub(crate) struct GatheredColumn {
    pub(crate) col: u32,
    pub(crate) slabs: Vec<Option<GatheredSlab>>,
    pub(crate) len_delta: isize,
    pub(crate) has_formula: bool,
    pub(crate) has_qual_formula: bool,
    pub(crate) vacated_masks: Vec<(u32, [u64; 4])>,
    pub(crate) occupied_masks: Vec<(u32, [u64; 4])>,
}

#[derive(Clone, Debug)]
pub struct Store {
    pages: Vec<Option<Arc<Page>>>,
    page_bits: Vec<u64>,
    far_pages: Option<Box<BTreeMap<u32, Arc<Page>>>>,
    pub(crate) version: CellVersion,
    /// Advances on every user/structural mutation (cell value, formula text, insertion/deletion),
    /// but NOT when `set_formula_cache` updates a formula cell's cached result.
    pub(crate) input_version: CellVersion,
    len: usize,
    // get_mut lends an ordinary &mut Cell. Until the next occupancy-changing
    // operation, this coordinate may have become blank behind the stored count.
    borrowed_cell: Option<CellRef>,
    formula_count: OnceLock<usize>,
    // Valid for this snapshot. Removing a boundary cell invalidates it until the next read.
    bounds: OnceLock<Option<(u32, u32, u32, u32)>>,
}

impl Default for Store {
    fn default() -> Self {
        Self {
            pages: Vec::new(),
            page_bits: Vec::new(),
            far_pages: None,
            version: CellVersion::default(),
            input_version: CellVersion::default(),
            len: 0,
            borrowed_cell: None,
            formula_count: OnceLock::from(0usize),
            bounds: OnceLock::new(),
        }
    }
}

impl Store {
    #[inline]
    pub(crate) fn page(&self, pi: u32) -> Option<&Arc<Page>> {
        if pi < DIRECT_PAGE_LIMIT {
            self.pages.get(pi as usize)?.as_ref()
        } else {
            self.far_pages.as_ref()?.get(&pi)
        }
    }

    #[inline]
    fn set_page_bit(&mut self, pi: u32) {
        if pi < DIRECT_PAGE_LIMIT {
            let w = (pi / 64) as usize;
            if self.page_bits.len() <= w {
                self.page_bits.resize(w + 1, 0);
            }
            self.page_bits[w] |= 1u64 << (pi % 64);
        }
    }

    #[inline]
    fn clear_page_bit(&mut self, pi: u32) {
        if pi < DIRECT_PAGE_LIMIT {
            let w = (pi / 64) as usize;
            if let Some(word) = self.page_bits.get_mut(w) {
                *word &= !(1u64 << (pi % 64));
                while self.page_bits.last() == Some(&0) {
                    self.page_bits.pop();
                }
            }
        }
    }

    #[inline]
    fn page_mut_or_insert(&mut self, pi: u32) -> &mut Page {
        if pi < DIRECT_PAGE_LIMIT {
            let idx = pi as usize;
            if self.pages.len() <= idx {
                self.pages.resize(idx + 1, None);
            }
            self.set_page_bit(pi);
            let arc = self.pages[idx].get_or_insert_with(|| Arc::new(Page::default()));
            Arc::make_mut(arc)
        } else {
            let map = self.far_pages.get_or_insert_with(|| Box::new(BTreeMap::new()));
            let arc = map.entry(pi).or_insert_with(|| Arc::new(Page::default()));
            Arc::make_mut(arc)
        }
    }

    #[inline]
    fn page_mut_existing(&mut self, pi: u32) -> Option<&mut Page> {
        if pi < DIRECT_PAGE_LIMIT {
            let arc = self.pages.get_mut(pi as usize)?.as_mut()?;
            Some(Arc::make_mut(arc))
        } else {
            let arc = self.far_pages.as_mut()?.get_mut(&pi)?;
            Some(Arc::make_mut(arc))
        }
    }

    #[inline]
    fn insert_page_arc(&mut self, pi: u32, page: Arc<Page>) {
        if page.is_empty() {
            self.remove_page(pi);
            return;
        }
        if pi < DIRECT_PAGE_LIMIT {
            let idx = pi as usize;
            if self.pages.len() <= idx {
                self.pages.resize(idx + 1, None);
            }
            self.pages[idx] = Some(page);
            self.set_page_bit(pi);
        } else {
            self.far_pages
                .get_or_insert_with(|| Box::new(BTreeMap::new()))
                .insert(pi, page);
        }
    }

    #[inline]
    fn remove_page(&mut self, pi: u32) {
        if pi < DIRECT_PAGE_LIMIT {
            if let Some(slot) = self.pages.get_mut(pi as usize) {
                *slot = None;
            }
            self.clear_page_bit(pi);
        } else if let Some(map) = self.far_pages.as_mut() {
            map.remove(&pi);
            if map.is_empty() {
                self.far_pages = None;
            }
        }
    }

    /// Iterate `(pi, &Arc<Page>)` in strictly ascending page order within `[p1..=p2]`
    /// with ZERO heap allocation and ZERO `sort_unstable()`.
    pub(crate) fn iter_pages_in(
        &self,
        p1: u32,
        p2: u32,
    ) -> impl Iterator<Item = (u32, &Arc<Page>)> + '_ {
        let direct_hi = p2.min(DIRECT_PAGE_LIMIT - 1);
        let total_words = self.page_bits.len();
        let start_w = (p1 / 64) as usize;
        let end_w = (direct_hi / 64) as usize;
        let direct_range = if p1 <= direct_hi && start_w < total_words {
            start_w..=end_w.min(total_words - 1)
        } else {
            1..=0
        };
        let direct = direct_range.flat_map(move |w| {
            let mut bits = self.page_bits[w];
            if w == start_w {
                bits &= !0u64 << (p1 % 64);
            }
            if w == end_w {
                let hi = direct_hi % 64;
                if hi < 63 {
                    bits &= (1u64 << (hi + 1)) - 1;
                }
            }
            std::iter::from_fn(move || {
                while bits != 0 {
                    let tz = bits.trailing_zeros();
                    bits &= bits - 1;
                    let pi = w as u32 * 64 + tz;
                    if let Some(Some(page)) = self.pages.get(pi as usize) {
                        return Some((pi, page));
                    }
                }
                None
            })
        });
        let far = self
            .far_pages
            .as_deref()
            .filter(move |_| p1 <= p2 && p2 >= DIRECT_PAGE_LIMIT)
            .into_iter()
            .flat_map(move |map| {
                map.range(p1.max(DIRECT_PAGE_LIMIT)..=p2)
                    .map(|(&pi, page)| (pi, page))
            });
        direct.chain(far)
    }

    pub(crate) fn iter_pages(&self) -> impl Iterator<Item = (u32, &Arc<Page>)> + '_ {
        self.iter_pages_in(0, u32::MAX)
    }

    pub fn page_count(&self) -> usize {
        let direct: usize = self.page_bits.iter().map(|w| w.count_ones() as usize).sum();
        direct + self.far_pages.as_ref().map_or(0, |m| m.len())
    }

    pub(crate) fn same_page(&self, other: &Self, pi: u32) -> bool {
        match (self.page(pi), other.page(pi)) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        }
    }

    /// Compare only changed column slabs inside a query's rectangles. A COW
    /// fork in a different row of the same slab still leaves this range valid.
    pub(crate) fn same_cells_in(&self, other: &Self, rects: &[(u32, u32, u32, u32)], formulas: bool) -> bool {
        if self.version == other.version {
            return true;
        }
        let same_rect = |&(r1, c1, r2, c2): &(u32, u32, u32, u32)| {
            if r1 > r2 || c1 > c2 {
                return true;
            }
            let same_page = |p: u32| {
                if p < r1 / PAGE_ROWS || p > r2 / PAGE_ROWS {
                    return true;
                }
                let pa = self.page(p);
                let pb = other.page(p);
                if let (Some(xa), Some(xb)) = (pa, pb)
                    && Arc::ptr_eq(xa, xb)
                {
                    return true;
                }
                if pa.is_none() && pb.is_none() {
                    return true;
                }
                let base = p * PAGE_ROWS;
                let row_start = r1.saturating_sub(base) as usize;
                let row_end = (r2 - base).saturating_add(1).min(PAGE_ROWS) as usize;
                PageCols::all_union_cols_in(
                    pa.map(|p| &p.cols),
                    pb.map(|p| &p.cols),
                    c1,
                    c2,
                    |_col, ca, cb| {
                        match (ca, cb) {
                            (None, None) => return true,
                            (Some(x), Some(y)) if Arc::ptr_eq(x, y) => return true,
                            _ => {}
                        }
                        if formulas
                            && ca.is_none_or(|s| !s.is_mixed())
                            && cb.is_none_or(|s| !s.is_mixed())
                        {
                            return true;
                        }
                        let max_len = ca.map_or(0, |s| s.len()).max(cb.map_or(0, |s| s.len()));
                        let end = row_end.min(max_len);
                        if row_start >= end {
                            return true;
                        }
                        if !formulas
                            && let (Some(sa), Some(sb)) = (ca, cb)
                            && let (ColSlab::Numbers(na), ColSlab::Numbers(nb)) =
                                (sa.as_ref(), sb.as_ref())
                        {
                            let m = row_range_mask(row_start as u32, (end - 1) as u32);
                            if (na.present[0] & m[0]) != (nb.present[0] & m[0])
                                || (na.present[1] & m[1]) != (nb.present[1] & m[1])
                                || (na.present[2] & m[2]) != (nb.present[2] & m[2])
                                || (na.present[3] & m[3]) != (nb.present[3] & m[3])
                            {
                                return false;
                            }
                            let end_v = end.min(na.values.len()).min(nb.values.len());
                            for i in row_start..end_v {
                                if (na.present[i / 64] & (1u64 << (i % 64))) != 0
                                    && na.values[i].to_bits() != nb.values[i].to_bits()
                                {
                                    return false;
                                }
                            }
                            return true;
                        }
                        for i in row_start..end {
                            let xa = ca.and_then(|s| s.get_view(i as u32));
                            let xb = cb.and_then(|s| s.get_view(i as u32));
                            if formulas {
                                if xa.and_then(|v| v.formula()) != xb.and_then(|v| v.formula()) {
                                    return false;
                                }
                            } else {
                                match (xa, xb) {
                                    (Some(va), Some(vb)) => {
                                        if !va.same_stored_value(&vb) {
                                            return false;
                                        }
                                    }
                                    (None, None) => {}
                                    _ => return false,
                                }
                            }
                        }
                        true
                    },
                )
            };
            let first = r1 / PAGE_ROWS;
            let last = r2 / PAGE_ROWS;
            let total_pages = self.page_count() + other.page_count();
            if (last - first) as usize <= total_pages {
                return (first..=last).all(same_page);
            }
            self.iter_pages_in(first, last).all(|(p, _)| same_page(p))
                && other
                    .iter_pages_in(first, last)
                    .filter(|&(p, _)| self.page(p).is_none())
                    .all(|(p, _)| same_page(p))
        };
        if rects.is_empty() {
            same_rect(&(0, 0, u32::MAX, u32::MAX))
        } else {
            rects.iter().all(same_rect)
        }
    }

    pub(crate) fn revision(&self) -> u64 {
        self.version.revision
    }

    pub fn len(&self) -> usize {
        self.len - usize::from(self.borrowed_cell.is_some_and(|k| !self.contains(k.row, k.col)))
    }

    fn finish_cell_edit(&mut self) {
        let Some(k) = self.borrowed_cell.take() else { return };
        if self.contains(k.row, k.col) {
            return;
        }
        self.len -= 1;
        let pi = k.row / PAGE_ROWS;
        if self.page(pi).and_then(|page| page.cols.get(k.col)).is_some_and(|s| s.is_empty()) {
            let page = self.page_mut_existing(pi).unwrap();
            page.cols.remove(k.col);
            if page.is_empty() {
                self.remove_page(pi);
            }
        }
    }

    /// 诊断用：返回 (页数, 实际已分配列块数, 这些槽位里的容量总数)。
    pub fn stats(&self) -> (usize, usize, usize) {
        let mut pages = 0usize;
        let mut slabs = 0usize;
        let mut slots = 0usize;
        for (_, p) in self.iter_pages() {
            pages += 1;
            for (_, col) in p.cols.iter_entries() {
                slabs += 1;
                slots += col.capacity();
            }
        }
        (pages, slabs, slots)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    fn bump_input_and_version(&mut self) {
        self.version.advance();
        self.input_version.advance();
    }

    pub fn clear(&mut self) {
        self.bump_input_and_version();
        self.pages.clear();
        self.page_bits.clear();
        self.far_pages = None;
        self.len = 0;
        self.borrowed_cell = None;
        self.formula_count = OnceLock::from(0usize);
        self.bounds.take();
    }

    #[inline]
    fn split(r: u32) -> (u32, u32) {
        (r / PAGE_ROWS, r % PAGE_ROWS)
    }

    #[inline]
    pub fn get(&self, r: u32, c: u32) -> Option<Cow<'_, Cell>> {
        let (pi, ro) = Self::split(r);
        self.page(pi)?.get_view(ro, c).map(|v| v.to_cow())
    }

    #[inline]
    pub fn get_view(&self, r: u32, c: u32) -> Option<CellView<'_>> {
        let (pi, ro) = Self::split(r);
        self.page(pi)?.get_view(ro, c)
    }

    #[inline]
    pub fn get_f64(&self, r: u32, c: u32) -> Option<f64> {
        let (pi, ro) = Self::split(r);
        self.page(pi)?.cols.get(c)?.get_f64(ro)
    }

    #[inline]
    #[allow(dead_code)]
    pub(crate) fn get_f64_plain(&self, r: u32, c: u32) -> Option<f64> {
        let (pi, ro) = Self::split(r);
        self.page(pi)?.cols.get(c)?.get_f64_plain(ro)
    }

    #[inline]
    pub fn value_ref(&self, r: u32, c: u32) -> Cow<'_, Value> {
        static EMPTY: Value = Value::Empty;
        let (pi, ro) = Self::split(r);
        self.page(pi)
            .and_then(|p| p.cols.get(c))
            .and_then(|s| s.value_ref(ro))
            .unwrap_or(Cow::Borrowed(&EMPTY))
    }

    #[inline]
    pub fn value(&self, r: u32, c: u32) -> Value {
        let (pi, ro) = Self::split(r);
        self.page(pi)
            .and_then(|p| p.cols.get(c))
            .map_or(Value::Empty, |s| s.value(ro))
    }

    #[inline]
    pub fn formula_of(&self, r: u32, c: u32) -> Option<&str> {
        let (pi, ro) = Self::split(r);
        self.page(pi)?.cols.get(c)?.formula_of(ro)
    }

    #[inline]
    pub(crate) fn formula_arc_of(&self, r: u32, c: u32) -> Option<&Arc<str>> {
        let (pi, ro) = Self::split(r);
        self.page(pi)?.cols.get(c)?.formula_arc_of(ro)
    }

    pub fn get_mut(&mut self, r: u32, c: u32) -> Option<&mut Cell> {
        self.finish_cell_edit();
        let (pi, ro) = Self::split(r);
        if !self.page(pi).is_some_and(|p| p.contains(ro, c)) {
            return None;
        }
        // A caller holding &mut Cell may mutate formula or turn a boundary cell into blank.
        self.formula_count.take();
        Self::invalidate_boundary(&mut self.bounds, r, c);
        self.bump_input_and_version();
        self.borrowed_cell = Some(CellRef::new(r, c));
        let page = self.page_mut_existing(pi)?;
        page.may_have_qualified_formula = true;
        page.may_have_formula = true;
        page.get_mut_mixed(ro, c)
    }

    #[inline]
    pub fn contains(&self, r: u32, c: u32) -> bool {
        let (pi, ro) = Self::split(r);
        self.page(pi).is_some_and(|p| p.contains(ro, c))
    }

    pub(crate) fn set_formula_cache(&mut self, r: u32, c: u32, value: Value) {
        self.finish_cell_edit();
        let (pi, ro) = Self::split(r);
        let page = if (pi as usize) < self.pages.len() {
            let Some(arc) = self.pages[pi as usize].as_mut() else {
                return;
            };
            if Arc::strong_count(arc) > 1 && !arc.contains(ro, c) {
                return;
            }
            Arc::make_mut(arc)
        } else {
            let Some(arc) = self.far_pages.as_mut().and_then(|m| m.get_mut(&pi)) else {
                return;
            };
            if Arc::strong_count(arc) > 1 && !arc.contains(ro, c) {
                return;
            }
            Arc::make_mut(arc)
        };
        let Some(slot) = page.cols.get_mut(c) else {
            return;
        };
        if !slot.contains(ro) {
            return;
        }
        let is_formula = slot.formula_of(ro).is_some();
        let became_blank = Arc::make_mut(slot).set_formula_cache(ro, value);
        if became_blank {
            if slot.is_empty() {
                page.cols.remove(c);
                if page.is_empty() {
                    self.remove_page(pi);
                }
            }
            self.len = self.len.saturating_sub(1);
            if self.len == 0 {
                self.clear();
                return;
            }
            Self::invalidate_boundary(&mut self.bounds, r, c);
        }
        if became_blank || !is_formula {
            self.input_version.advance();
        }
        self.version.advance();
    }

    pub(crate) fn set_formula_in_place(&mut self, r: u32, c: u32, formula: Arc<str>) -> bool {
        let (pi, ro) = Self::split(r);
        if !self.page(pi).is_some_and(|p| p.contains(ro, c)) {
            return false;
        }
        let has_qual = formula.contains('!');
        let page = self.page_mut_existing(pi).unwrap();
        page.may_have_formula = true;
        page.may_have_qualified_formula |= has_qual;
        let slot = page.cols.get_mut(c).unwrap();
        let added = Arc::make_mut(slot)
            .promote_to_mixed()
            .set_formula_in_place(ro, formula);
        if added && let Some(fc) = self.formula_count.get_mut() {
            *fc += 1;
        }
        self.bump_input_and_version();
        true
    }

    pub(crate) fn strip_formulas_in_rect(
        &mut self,
        r1: u32,
        c1: u32,
        r2: u32,
        c2: u32,
        cleared: &mut CellJournal,
    ) -> usize {
        self.finish_cell_edit();
        if r1 > r2 || c1 > c2 || self.len == 0 {
            return 0;
        }
        let p1 = r1 / PAGE_ROWS;
        let p2 = r2 / PAGE_ROWS;
        let hit_pages: Vec<u32> = self
            .iter_pages_in(p1, p2)
            .filter(|(_, p)| p.may_have_formula && p.iter_nonempty_cols(c1, c2).next().is_some())
            .map(|(pi, _)| pi)
            .collect();
        if hit_pages.is_empty() {
            return 0;
        }
        let mut stripped = 0usize;
        let mut removed_cells = 0usize;
        for pi in hit_pages {
            let base = pi * PAGE_ROWS;
            let lo = r1.saturating_sub(base);
            let hi = (r2 - base).min(PAGE_ROWS - 1);
            let rm = row_range_mask(lo, hi);
            let Some(page) = self.page_mut_existing(pi) else {
                continue;
            };
            let cols: Vec<u32> = page.iter_nonempty_cols(c1, c2).collect();
            let mut page_changed = false;
            for col in cols {
                let Some(slot) = page.cols.get_mut(col) else {
                    continue;
                };
                if !slot.is_mixed() {
                    continue;
                }
                let ColSlab::Mixed(cs_ro) = slot.as_ref() else {
                    continue;
                };
                if !cs_ro.dirty_mut
                    && (cs_ro.formula_mask[0] & rm[0]) == 0
                    && (cs_ro.formula_mask[1] & rm[1]) == 0
                    && (cs_ro.formula_mask[2] & rm[2]) == 0
                    && (cs_ro.formula_mask[3] & rm[3]) == 0
                {
                    continue;
                }
                let slab = Arc::make_mut(slot);
                let ColSlab::Mixed(cs) = slab else {
                    unreachable!()
                };
                if cs.dirty_mut {
                    cs.refresh_masks_from_dense();
                }
                let target_f = [
                    cs.formula_mask[0] & rm[0],
                    cs.formula_mask[1] & rm[1],
                    cs.formula_mask[2] & rm[2],
                    cs.formula_mask[3] & rm[3],
                ];
                let cnt = (target_f[0].count_ones()
                    + target_f[1].count_ones()
                    + target_f[2].count_ones()
                    + target_f[3].count_ones()) as usize;
                if cnt == 0 {
                    continue;
                }
                stripped += cnt;
                let mut blank_mask = [0u64; 4];
                match &mut cs.repr {
                    MixedSlabRepr::Sparse(items) => {
                        let mut new_items = Vec::with_capacity(items.len());
                        let mut rank = 0usize;
                        for w in 0..4 {
                            let mut bits = cs.present[w];
                            while bits != 0 {
                                let tz = bits.trailing_zeros();
                                let bit = 1u64 << tz;
                                bits &= bits - 1;
                                let mut c = items[rank].clone();
                                rank += 1;
                                if (target_f[w] & bit) != 0 {
                                    c.formula = None;
                                }
                                if c.is_blank() {
                                    cs.present[w] &= !bit;
                                    blank_mask[w] |= bit;
                                    removed_cells += 1;
                                } else {
                                    new_items.push(c);
                                }
                            }
                            cs.formula_mask[w] &= !target_f[w];
                        }
                        cs.len = highest_bit_plus_one(&cs.present) as u16;
                        *items = new_items;
                    }
                    MixedSlabRepr::Dense(cells) => {
                        for w in 0..4 {
                            let mut bits = target_f[w];
                            while bits != 0 {
                                let tz = bits.trailing_zeros() as usize;
                                let bit = 1u64 << tz;
                                bits &= bits - 1;
                                let ro = w * 64 + tz;
                                cells[ro].formula = None;
                                if cells[ro].is_blank() {
                                    cs.present[w] &= !bit;
                                    blank_mask[w] |= bit;
                                    removed_cells += 1;
                                }
                            }
                            cs.formula_mask[w] &= !target_f[w];
                        }
                        cs.len = highest_bit_plus_one(&cs.present) as u16;
                        cells.truncate(cs.len as usize);
                        cs.maybe_compact_sparse();
                    }
                }
                cs.dense_cache.take();
                if blank_mask != [0; 4] {
                    cleared.or_page_mask(pi, col, blank_mask);
                }
                if !cs.has_formulas() {
                    slab.try_demote();
                }
                if slab.is_empty() {
                    page.cols.remove(col);
                }
                page_changed = true;
            }
            if page_changed {
                page.rebuild_masks();
                if page.is_empty() {
                    self.remove_page(pi);
                }
            }
        }
        if stripped > 0 {
            if let Some(fc) = self.formula_count.get_mut() {
                *fc = fc.saturating_sub(stripped);
            }
            if removed_cells > 0 {
                self.len = self.len.saturating_sub(removed_cells);
                if self.len == 0 {
                    self.clear();
                    return stripped;
                }
                self.bounds.take();
            }
            self.bump_input_and_version();
        }
        stripped
    }

    pub(crate) fn foreign_formula_cells(&self) -> impl Iterator<Item = (CellRef, &Cell)> {
        self.iter_pages()
            .filter(|(_, page)| page.may_have_qualified_formula)
            .flat_map(|(pi, page)| page.formula_cells(pi))
            .filter(|(_, cell)| cell.formula.as_deref().is_some_and(|f| f.contains('!')))
    }

    pub(crate) fn formula_cells(&self) -> impl Iterator<Item = (CellRef, &Cell)> {
        self.iter_pages()
            .filter(|(_, page)| page.may_have_formula)
            .flat_map(|(pi, page)| page.formula_cells(pi))
    }

    /// A shared page or column slab has identical formula text *and* cached values.
    /// Visit only formula-bearing slabs that forked on either side of a calculation.
    pub(crate) fn formula_cache_candidates<'a>(
        &'a self,
        live: &'a Self,
    ) -> impl Iterator<Item = (CellRef, &'a Cell)> + 'a {
        self.iter_pages()
            .filter(move |&(pi, page)| page.may_have_formula && !self.same_page(live, pi))
            .flat_map(move |(pi, page)| {
                let prior = live.page(pi);
                page.cols.iter_entries()
                    .filter(move |&(col, slab)| {
                        prior.and_then(|p| p.get_col(col))
                            .is_none_or(|old| !Arc::ptr_eq(old, slab))
                    })
                    .flat_map(move |(col, slab)| MixedFormulaIter::new(pi * PAGE_ROWS, col, slab))
            })
    }

    #[inline]
    fn invalidate_nonzero_formula_count(&mut self) {
        if self.formula_count.get() != Some(&0) {
            self.formula_count.take();
        }
    }

    pub fn formula_count(&self) -> usize {
        if self.len == 0 {
            return 0;
        }
        *self.formula_count.get_or_init(|| self.formula_cells().count())
    }

    pub(crate) fn has_formulas(&self) -> bool {
        if let Some(&n) = self.formula_count.get() {
            return n > 0;
        }
        if self.len == 0 {
            let _ = self.formula_count.set(0);
            return false;
        }
        if self.formula_cells().next().is_some() {
            true
        } else {
            let _ = self.formula_count.set(0);
            false
        }
    }

    /// 写入单元格；cell 为空白时等价于删除
    #[inline]
    pub fn set(&mut self, r: u32, c: u32, cell: Cell) {
        self.finish_cell_edit();
        if cell.is_blank() {
            if self.remove(r, c).is_none() {
                self.bump_input_and_version();
            }
            return;
        }
        self.bump_input_and_version();
        let (pi, ro) = Self::split(r);
        let new_has_formula = cell.formula.is_some();
        let new_has_qual = new_has_formula
            && cell.formula.as_deref().is_some_and(|f| f.contains('!'));
        let page = self.page_mut_or_insert(pi);
        if new_has_formula {
            page.may_have_formula = true;
            page.may_have_qualified_formula |= new_has_qual;
        }
        let (existed, old_has_formula) = page.set(ro, c, cell);
        if old_has_formula != new_has_formula
            && let Some(fc) = self.formula_count.get_mut()
        {
            if new_has_formula {
                *fc += 1;
            } else {
                *fc = fc.saturating_sub(1);
            }
        }
        if !existed {
            self.len += 1;
            if self.len == 1 {
                self.bounds = Some((r, c, r, c)).into();
            } else if let Some(bounds) = self.bounds.get_mut() {
                *bounds = Some(match *bounds {
                    Some((r1, c1, r2, c2)) => (r1.min(r), c1.min(c), r2.max(r), c2.max(c)),
                    None => (r, c, r, c),
                });
            }
        }
    }

    pub fn remove(&mut self, r: u32, c: u32) -> Option<Cell> {
        self.finish_cell_edit();
        let (pi, ro) = Self::split(r);
        if !self.page(pi).is_some_and(|p| p.contains(ro, c)) {
            return None;
        }
        let page = self.page_mut_existing(pi)?;
        let slot_arc = page.cols.get_mut(c)?;
        let slab = Arc::make_mut(slot_arc);
        let old = slab.remove(ro)?;
        if slab.is_empty() {
            page.cols.remove(c);
        }
        if page.is_empty() {
            self.remove_page(pi);
        }
        self.bump_input_and_version();
        if old.formula.is_some()
            && let Some(fc) = self.formula_count.get_mut()
        {
            *fc = fc.saturating_sub(1);
        }
        self.len -= 1;
        if self.len == 0 {
            self.clear();
        } else {
            Self::invalidate_boundary(&mut self.bounds, r, c);
        }
        Some(old)
    }

    /// 单列按页零分配类型化切片迭代：按升序页号返回 `(本段起始行号, ColSlice<'_>)`
    pub fn column_typed_slices(
        &self,
        r1: u32,
        r2: u32,
        c: u32,
    ) -> impl Iterator<Item = (u32, ColSlice<'_>)> + '_ {
        let p1 = r1 / PAGE_ROWS;
        let p2 = r2 / PAGE_ROWS;
        self.iter_pages_in(p1, p2).filter_map(move |(pi, page)| {
            if r1 > r2 || !page.has_col(c) {
                return None;
            }
            let slab = page.cols.get(c)?;
            let base = pi * PAGE_ROWS;
            let start = r1.saturating_sub(base) as usize;
            let end = ((r2 - base) as usize + 1).min(slab.len());
            (start < end).then(|| (base + start as u32, slab.as_slice(start, end)))
        })
    }

    /// Zero-materialization iteration over occupied rows in column `c` within `[r1, r2]`.
    /// Stops early if `f` returns `false`.
    pub fn for_each_col_occupied_row(
        &self,
        r1: u32,
        r2: u32,
        c: u32,
        mut f: impl FnMut(u32) -> bool,
    ) {
        if r1 > r2 {
            return;
        }
        let p1 = r1 / PAGE_ROWS;
        let p2 = r2 / PAGE_ROWS;
        for (pi, page) in self.iter_pages_in(p1, p2) {
            if !page.has_col(c) {
                continue;
            }
            let Some(slab) = page.cols.get(c) else { continue };
            let base = pi * PAGE_ROWS;
            let start = r1.saturating_sub(base) as usize;
            let end = ((r2 - base) as usize + 1).min(slab.len());
            if start >= end {
                continue;
            }
            let rmask = row_range_mask(start as u32, (end - 1) as u32);
            let pm = slab.row_mask();
            let sw = start / 64;
            let ew = (end - 1) / 64;
            for w in sw..=ew {
                let mut bits = pm[w] & rmask[w];
                while bits != 0 {
                    let tz = bits.trailing_zeros();
                    bits &= bits - 1;
                    let row = base + w as u32 * 64 + tz;
                    if !f(row) {
                        return;
                    }
                }
            }
        }
    }

    /// 单列范围内的连续访问：跨页拼接（零 dense_cache 物化）
    pub fn column_span(&self, r1: u32, r2: u32, c: u32) -> Vec<Cow<'_, Cell>> {
        let mut out = Vec::new();
        if r1 > r2 {
            return out;
        }
        let p1 = r1 / PAGE_ROWS;
        let p2 = r2 / PAGE_ROWS;
        for (pi, page) in self.iter_pages_in(p1, p2) {
            if !page.has_col(c) {
                continue;
            }
            let Some(slab) = page.cols.get(c) else { continue };
            let base = pi * PAGE_ROWS;
            let start = r1.saturating_sub(base) as usize;
            let end = ((r2 - base) as usize + 1).min(slab.len());
            if start >= end {
                continue;
            }
            match slab.as_ref() {
                ColSlab::Numbers(ns) => {
                    for ro in start..end {
                        if let Some(n) = ns.get(ro as u32) {
                            out.push(Cow::Owned(Cell {
                                value: Value::Number(n),
                                formula: None,
                            }));
                        } else {
                            out.push(Cow::Owned(Cell::default()));
                        }
                    }
                }
                ColSlab::Values(vs) => {
                    for ro in start..end {
                        let val = vs.get_val(ro).cloned().unwrap_or(Value::Empty);
                        out.push(Cow::Owned(Cell {
                            value: val,
                            formula: None,
                        }));
                    }
                }
                ColSlab::Mixed(cs) => {
                    for ro in start..end {
                        match cs.get_cell(ro) {
                            Some(cell) => out.push(Cow::Borrowed(cell)),
                            None => out.push(Cow::Owned(Cell::default())),
                        }
                    }
                }
            }
        }
        out
    }

    pub(crate) fn cf_pages(&self, (r1, c1, r2, c2): (u32, u32, u32, u32)) -> Vec<crate::cf::PageSlice> {
        if r1 > r2 || c1 > c2 || self.len == 0 {
            return Vec::new();
        }
        let mut result = Vec::new();
        for (page, data) in self.iter_pages_in(r1 / PAGE_ROWS, r2 / PAGE_ROWS) {
            let base = page * PAGE_ROWS;
            let start = r1.saturating_sub(base) as usize;
            let max_end = (r2 - base) as usize + 1;
            for (col, cells) in data.cols.iter_entries_in(c1, c2) {
                let end = cells.len().min(max_end);
                if start < end {
                    result.push(crate::cf::PageSlice {
                        page,
                        col,
                        start,
                        end,
                        cells: cells.clone(),
                    });
                }
            }
        }
        result
    }

    /// A read-only view of one column's allocated pages, ordered by base row.
    pub(crate) fn column_pages(&self, col: u32) -> Vec<(u32, Arc<ColSlab>)> {
        self.iter_pages()
            .filter_map(|(page, data)| {
                if !data.has_col(col) {
                    return None;
                }
                let cells = data.cols.get(col)?;
                (!cells.is_empty()).then(|| (page * PAGE_ROWS, cells.clone()))
            })
            .collect()
    }

    /// 按行列升序零拷贝遍历（页 → 行 → 列）
    pub fn iter_views(&self) -> impl Iterator<Item = (CellRef, CellView<'_>)> {
        self.iter_rect_views((0, 0, u32::MAX, u32::MAX))
    }

    /// 按行列升序零拷贝遍历矩形区域，零每行 Vec 克隆。
    pub fn iter_rect_views(
        &self,
        (r1, c1, r2, c2): (u32, u32, u32, u32),
    ) -> impl Iterator<Item = (CellRef, CellView<'_>)> {
        let valid = r1 <= r2 && c1 <= c2 && self.len > 0;
        let p1 = if valid { r1 / PAGE_ROWS } else { 1 };
        let p2 = if valid { r2 / PAGE_ROWS } else { 0 };
        self.iter_pages_in(p1, p2).flat_map(move |(pi, page)| {
            let base = pi * PAGE_ROWS;
            let start_ro = r1.saturating_sub(base);
            let end_ro = page.n_rows.min((r2 - base).saturating_add(1));
            let cols: Vec<(u32, &ColSlab)> = if start_ro < end_ro {
                page.cols
                    .iter_entries_in(c1, c2)
                    .map(|(col, arc)| (col, arc.as_ref()))
                    .collect()
            } else {
                Vec::new()
            };
            let mut row_words = if start_ro < end_ro && !cols.is_empty() {
                page.row_mask
            } else {
                [0; 4]
            };
            if start_ro < end_ro && !cols.is_empty() {
                let sw = (start_ro / 64) as usize;
                let ew = ((end_ro - 1) / 64) as usize;
                for w in 0..sw {
                    row_words[w] = 0;
                }
                row_words[sw] &= !0u64 << (start_ro % 64);
                let hi = (end_ro - 1) % 64;
                if hi < 63 {
                    row_words[ew] &= (1u64 << (hi + 1)) - 1;
                }
                for w in (ew + 1)..4 {
                    row_words[w] = 0;
                }
            }
            PageRectViewsIter {
                base,
                cols,
                row_words,
                word: 0,
                cur_ro: 0,
                col_idx: usize::MAX,
            }
        })
    }

    /// 按行列升序遍历（页 → 行 → 列）
    pub fn iter(&self) -> impl Iterator<Item = (CellRef, Cow<'_, Cell>)> {
        self.iter_rect((0, 0, u32::MAX, u32::MAX))
    }

    pub(crate) fn iter_rect(
        &self,
        rect: (u32, u32, u32, u32),
    ) -> impl Iterator<Item = (CellRef, Cow<'_, Cell>)> {
        self.iter_rect_views(rect).map(|(k, v)| (k, v.to_cow()))
    }

    /// Sparse blank-rectangle finder for `(r1, c1, r2, c2)`:
    /// uses `ColSlab::row_mask()` + `Merges` spatial overlap without cloning `Cell`s or touching
    /// empty 256-row pages. Returns `(coalesced_blank_rects, blank_cell_count)` where rects are
    /// pairwise disjoint, sorted in reading order `(r1, c1, r2, c2)`, and coalesced identically
    /// to horizontal run packing + vertical same-column-span merging.
    pub(crate) fn blank_rects_in_rect(
        &self,
        r1: u32,
        c1: u32,
        r2: u32,
        c2: u32,
        merges: &crate::merges::Merges,
    ) -> (Vec<(u32, u32, u32, u32)>, usize) {
        if r1 > r2 || c1 > c2 {
            return (Vec::new(), 0);
        }
        if c1 == c2 {
            return self.blank_rects_in_col(r1, r2, c1, merges);
        }
        self.blank_rects_in_rect_multi(r1, c1, r2, c2, merges)
    }

    fn blank_rects_in_col(
        &self,
        r1: u32,
        r2: u32,
        col: u32,
        merges: &crate::merges::Merges,
    ) -> (Vec<(u32, u32, u32, u32)>, usize) {
        let blocked_merges = collect_col_merge_blocked_rows(r1, r2, col, merges);
        let mut out: Vec<(u32, u32, u32, u32)> = Vec::new();
        let mut count = 0usize;
        let mut m_idx = 0usize;
        if self.len == 0 {
            emit_col_gap(r1, r2, col, &blocked_merges, &mut m_idx, &mut out, &mut count);
            return (out, count);
        }

        let p1 = r1 / PAGE_ROWS;
        let p2 = r2 / PAGE_ROWS;
        let mut next_r: Option<u32> = Some(r1);

        for (pi, page) in self.iter_pages_in(p1, p2) {
            let Some(slab) = page.cols.get(col) else {
                continue;
            };
            let base = pi * PAGE_ROWS;
            let lo = r1.saturating_sub(base);
            let hi = (r2 - base).min(PAGE_ROWS - 1);
            let range_mask = row_range_mask(lo, hi);
            let occ = slab.row_mask();
            if (occ[0] & range_mask[0]) == 0
                && (occ[1] & range_mask[1]) == 0
                && (occ[2] & range_mask[2]) == 0
                && (occ[3] & range_mask[3]) == 0
            {
                continue;
            }
            let page_lo = base + lo;
            let page_hi = base + hi;
            if let Some(cur) = next_r
                && cur < page_lo
            {
                emit_col_gap(
                    cur,
                    page_lo - 1,
                    col,
                    &blocked_merges,
                    &mut m_idx,
                    &mut out,
                    &mut count,
                );
            }
            let mut blank_mask = [
                range_mask[0] & !occ[0],
                range_mask[1] & !occ[1],
                range_mask[2] & !occ[2],
                range_mask[3] & !occ[3],
            ];
            while m_idx < blocked_merges.len() && blocked_merges[m_idx].1 < page_lo {
                m_idx += 1;
            }
            let mut idx = m_idx;
            while idx < blocked_merges.len() {
                let (mlo, mhi) = blocked_merges[idx];
                if mlo > page_hi {
                    break;
                }
                let clr_lo = mlo.max(page_lo) - base;
                let clr_hi = mhi.min(page_hi) - base;
                let cm = row_range_mask(clr_lo, clr_hi);
                for w in 0..4 {
                    blank_mask[w] &= !cm[w];
                }
                if mhi <= page_hi {
                    idx += 1;
                    m_idx = idx;
                } else {
                    break;
                }
            }
            emit_col_mask_runs(base, blank_mask, col, &mut out, &mut count);
            next_r = page_hi.checked_add(1).filter(|&n| n <= r2);
        }

        if let Some(cur) = next_r {
            emit_col_gap(cur, r2, col, &blocked_merges, &mut m_idx, &mut out, &mut count);
        }
        (out, count)
    }

    fn blank_rects_in_rect_multi(
        &self,
        r1: u32,
        c1: u32,
        r2: u32,
        c2: u32,
        merges: &crate::merges::Merges,
    ) -> (Vec<(u32, u32, u32, u32)>, usize) {
        let blocked_merge_rects = collect_rect_merge_blocked(r1, c1, r2, c2, merges);
        if self.len == 0 && blocked_merge_rects.is_empty() {
            return (vec![(r1, c1, r2, c2)], rect_cell_count(r1, c1, r2, c2));
        }

        let mut sweep = MergeColSweep::new(c1, c2, r2, blocked_merge_rects);
        let mut coalescer = RectCoalescer::default();
        let mut next_r: Option<u32> = Some(r1);

        if self.len > 0 {
            let p1 = r1 / PAGE_ROWS;
            let p2 = r2 / PAGE_ROWS;
            let mut page_cols: Vec<(u32, [u64; 4])> = Vec::new();
            let mut occ_row_scratch: Vec<u32> = Vec::new();
            let mut csr_flat: Vec<u32> = Vec::new();
            let mut row_blanks: Vec<(u32, u32)> = Vec::new();

            for (pi, page) in self.iter_pages_in(p1, p2) {
                let base = pi * PAGE_ROWS;
                let lo = r1.saturating_sub(base);
                let hi = (r2 - base).min(PAGE_ROWS - 1);
                let range_mask = row_range_mask(lo, hi);

                page_cols.clear();
                let mut page_occ_rows = [0u64; 4];
                for (col, slab) in page.cols.iter_entries_in(c1, c2) {
                    let raw = slab.row_mask();
                    let m = [
                        raw[0] & range_mask[0],
                        raw[1] & range_mask[1],
                        raw[2] & range_mask[2],
                        raw[3] & range_mask[3],
                    ];
                    if m != [0; 4] {
                        for w in 0..4 {
                            page_occ_rows[w] |= m[w];
                        }
                        page_cols.push((col, m));
                    }
                }
                if page_occ_rows == [0; 4] {
                    continue;
                }

                if page_cols.len() <= 32 {
                    for (w, mut bits) in page_occ_rows.into_iter().enumerate() {
                        while bits != 0 {
                            let tz = bits.trailing_zeros();
                            let bit = 1u64 << tz;
                            bits &= bits - 1;
                            let ro = (w as u32) * 64 + tz;
                            let r = base + ro;
                            if let Some(cur) = next_r
                                && cur < r
                            {
                                sweep.flush_uniform_band(cur, r - 1, &mut coalescer);
                            }
                            sweep.advance_to(r);
                            occ_row_scratch.clear();
                            for &(col, m) in &page_cols {
                                if (m[w] & bit) != 0 {
                                    occ_row_scratch.push(col);
                                }
                            }
                            complement_cols(
                                c1,
                                c2,
                                &occ_row_scratch,
                                &sweep.merge_blocked,
                                &mut row_blanks,
                            );
                            coalescer.push_band(r, &row_blanks);
                            next_r = r.checked_add(1).filter(|&n| n <= r2);
                        }
                    }
                } else {
                    let mut counts = [0u32; PAGE_ROWS as usize];
                    for &(_, m) in &page_cols {
                        for (w, mut bits) in m.into_iter().enumerate() {
                            while bits != 0 {
                                let tz = bits.trailing_zeros();
                                bits &= bits - 1;
                                counts[w * 64 + tz as usize] += 1;
                            }
                        }
                    }
                    let mut offsets = [0usize; PAGE_ROWS as usize + 1];
                    for i in 0..PAGE_ROWS as usize {
                        offsets[i + 1] = offsets[i] + counts[i] as usize;
                    }
                    let total = offsets[PAGE_ROWS as usize];
                    csr_flat.resize(total, 0);
                    let mut write_pos = [0usize; PAGE_ROWS as usize];
                    write_pos.copy_from_slice(&offsets[..PAGE_ROWS as usize]);
                    for &(col, m) in &page_cols {
                        for (w, mut bits) in m.into_iter().enumerate() {
                            while bits != 0 {
                                let tz = bits.trailing_zeros();
                                bits &= bits - 1;
                                let ro = w * 64 + tz as usize;
                                csr_flat[write_pos[ro]] = col;
                                write_pos[ro] += 1;
                            }
                        }
                    }
                    for (w, mut bits) in page_occ_rows.into_iter().enumerate() {
                        while bits != 0 {
                            let tz = bits.trailing_zeros();
                            bits &= bits - 1;
                            let ro = w * 64 + tz as usize;
                            let r = base + ro as u32;
                            if let Some(cur) = next_r
                                && cur < r
                            {
                                sweep.flush_uniform_band(cur, r - 1, &mut coalescer);
                            }
                            sweep.advance_to(r);
                            let occ_slice = &csr_flat[offsets[ro]..offsets[ro + 1]];
                            complement_cols(
                                c1,
                                c2,
                                occ_slice,
                                &sweep.merge_blocked,
                                &mut row_blanks,
                            );
                            coalescer.push_band(r, &row_blanks);
                            next_r = r.checked_add(1).filter(|&n| n <= r2);
                        }
                    }
                }
            }
        }

        if let Some(cur) = next_r {
            sweep.flush_uniform_band(cur, r2, &mut coalescer);
        }
        coalescer.finish(r2)
    }

    /// Stream occupied cells in `(row, col)` order paired with their explicit style ID,
    /// fetching each `(page, col)` style slab once per page directly from `CellStyles` page directory
    /// with ZERO per-row Vec cloning and ZERO `Arc<str>` cloning.
    pub(crate) fn iter_with_explicit_style<'a>(
        &'a self,
        styles: &'a CellStyles,
    ) -> impl Iterator<Item = (CellRef, CellView<'a>, Option<u16>)> + 'a {
        self.iter_pages().flat_map(move |(pi, page)| {
            let base = pi * PAGE_ROWS;
            let style_page = styles.page(pi);
            let cols: Vec<(u32, &'a ColSlab, Option<&'a StyleColumn>)> = page
                .cols
                .iter_entries()
                .map(|(col, slab)| {
                    let st = style_page.and_then(|sp| sp.get_col(col)).map(Arc::as_ref);
                    (col, slab.as_ref(), st)
                })
                .collect();
            PageWithExplicitStyleIter {
                base,
                cols,
                row_words: page.row_mask,
                word: 0,
                cur_ro: 0,
                col_idx: usize::MAX,
            }
        })
    }

    /// Merge-iterate all coordinates that have EITHER a non-blank cell OR an explicit style,
    /// in strict `(row, col)` ascending order with ZERO per-row Vec cloning.
    pub(crate) fn iter_merged_with_styles<'a>(
        &'a self,
        styles: &'a CellStyles,
    ) -> impl Iterator<Item = (CellRef, Option<CellView<'a>>, Option<u16>)> + 'a {
        let mut all_pages: Vec<u32> = self
            .iter_pages()
            .map(|(p, _)| p)
            .chain(styles.iter_pages().map(|(p, _)| p))
            .collect();
        all_pages.sort_unstable();
        all_pages.dedup();
        all_pages.into_iter().flat_map(move |pi| {
            let base = pi * PAGE_ROWS;
            let page = self.page(pi);
            let style_page = styles.page(pi);
            let mut merged_cols: Vec<u32> = page
                .into_iter()
                .flat_map(|p| p.iter_nonempty_cols(0, u32::MAX))
                .chain(
                    style_page
                        .into_iter()
                        .flat_map(|sp| sp.iter_nonempty_cols(0, u32::MAX)),
                )
                .collect();
            merged_cols.sort_unstable();
            merged_cols.dedup();
            let mut row_words = page.map_or([0; 4], |p| p.row_mask);
            let col_views: Vec<(u32, Option<&'a ColSlab>, Option<&'a StyleColumn>)> = merged_cols
                .into_iter()
                .map(|c| {
                    let cells = page.and_then(|p| p.cols.get(c)).map(Arc::as_ref);
                    let sc = style_page.and_then(|sp| sp.get_col(c)).map(Arc::as_ref);
                    if let Some(sc) = sc {
                        match sc {
                            StyleColumn::Uniform(_) => row_words = [u64::MAX; 4],
                            StyleColumn::Sparse { rows, .. } => {
                                for w in 0..4 {
                                    row_words[w] |= rows[w];
                                }
                            }
                        }
                    }
                    (c, cells, sc)
                })
                .collect();
            PageMergedStylesIter {
                base,
                col_views,
                row_words,
                word: 0,
                cur_ro: 0,
                col_idx: usize::MAX,
            }
        })
    }

    /// Find the next (or previous) occupied column in `row` strictly after/before `from_col`.
    pub fn next_occupied_in_row(&self, row: u32, from_col: u32, forward: bool) -> Option<u32> {
        let (pi, ro) = Self::split(row);
        let page = self.page(pi)?;
        if (page.row_mask[(ro / 64) as usize] & (1u64 << (ro % 64))) == 0 {
            return None;
        }
        if forward {
            let start = from_col.checked_add(1)?;
            for (c, slab) in page.cols.iter_entries_in(start, u32::MAX) {
                if slab.contains(ro) {
                    return Some(c);
                }
            }
            None
        } else {
            let end = from_col.checked_sub(1)?;
            for c in page.cols.iter_nonempty_cols_rev(end) {
                if page.contains(ro, c) {
                    return Some(c);
                }
            }
            None
        }
    }

    /// Find the next (or previous) occupied row in `col` strictly after/before `from_row`.
    pub fn next_occupied_in_col(&self, col: u32, from_row: u32, forward: bool) -> Option<u32> {
        if forward {
            let start = from_row.checked_add(1)?;
            for (pi, page) in self.iter_pages_in(start / PAGE_ROWS, u32::MAX) {
                if !page.has_col(col) {
                    continue;
                }
                let Some(slab) = page.cols.get(col) else {
                    continue;
                };
                let base = pi * PAGE_ROWS;
                let lo = start.saturating_sub(base) as usize;
                if let Some(off) = slab.next_occupied_from(lo) {
                    return Some(base + off);
                }
            }
            None
        } else {
            let end = from_row.checked_sub(1)?;
            let end_p = end / PAGE_ROWS;
            if let Some(far) = self.far_pages.as_deref()
                && end_p >= DIRECT_PAGE_LIMIT
            {
                for (&pi, page) in far.range(DIRECT_PAGE_LIMIT..=end_p).rev() {
                    if !page.has_col(col) {
                        continue;
                    }
                    if let Some(slab) = page.cols.get(col) {
                        let base = pi * PAGE_ROWS;
                        let hi = ((end - base) as usize + 1).min(slab.len());
                        if let Some(off) = slab.prev_occupied_before(hi) {
                            return Some(base + off);
                        }
                    }
                }
            }
            if !self.page_bits.is_empty() {
                let direct_end = end_p.min(DIRECT_PAGE_LIMIT - 1);
                let max_w = (direct_end / 64) as usize;
                for w in (0..=max_w.min(self.page_bits.len() - 1)).rev() {
                    let mut bits = self.page_bits[w];
                    if w == max_w {
                        let hi = direct_end % 64;
                        if hi < 63 {
                            bits &= (1u64 << (hi + 1)) - 1;
                        }
                    }
                    while bits != 0 {
                        let bit_idx = 63 - bits.leading_zeros();
                        bits &= !(1u64 << bit_idx);
                        let pi = w as u32 * 64 + bit_idx;
                        let Some(Some(page)) = self.pages.get(pi as usize) else {
                            continue;
                        };
                        if !page.has_col(col) {
                            continue;
                        }
                        if let Some(slab) = page.cols.get(col) {
                            let base = pi * PAGE_ROWS;
                            let hi = ((end - base) as usize + 1).min(slab.len());
                            if let Some(off) = slab.prev_occupied_before(hi) {
                                return Some(base + off);
                            }
                        }
                    }
                }
            }
            None
        }
    }

    pub fn iter_values(&self) -> impl Iterator<Item = Cow<'_, Cell>> {
        self.iter().map(|(_, c)| c)
    }

    pub(crate) fn stored_cells(&self) -> impl Iterator<Item = (CellRef, CellView<'_>)> {
        self.stored_cells_in((0, 0, u32::MAX, u32::MAX))
    }

    /// Search sorts its hits afterwards. Visit only allocated non-empty column slabs,
    /// so a distant column does not turn sparse pages into dense grids.
    pub(crate) fn stored_cells_in(
        &self,
        (r1, c1, r2, c2): (u32, u32, u32, u32),
    ) -> impl Iterator<Item = (CellRef, CellView<'_>)> {
        let valid = r1 <= r2 && c1 <= c2 && self.len > 0;
        let p1 = if valid { r1 / PAGE_ROWS } else { 1 };
        let p2 = if valid { r2 / PAGE_ROWS } else { 0 };
        self.iter_pages_in(p1, p2).flat_map(move |(p, page)| {
            let base = p * PAGE_ROWS;
            let first = r1.saturating_sub(base) as usize;
            let last = (r2 - base).saturating_add(1) as usize;
            page.cols.iter_entries_in(c1, c2).flat_map(move |(c, slab)| {
                let end = last.min(slab.len());
                let lo = first.min(end);
                (lo..end).filter_map(move |r| {
                    slab.get_view(r as u32)
                        .map(|v| (CellRef::new(base + r as u32, c), v))
                })
            })
        })
    }

    /// Visit the union once, including removed cells. Comparing the slabs
    /// directly avoids two sparse lookups per cell after a full snapshot
    /// has replaced the shared pages. Formula results are not authored input.
    pub(crate) fn all_input_changes(&self, other: &Self, mut accept: impl FnMut(CellRef) -> bool) -> bool {
        self.iter_pages().map(|(p, _)| p)
            .chain(other.iter_pages().filter_map(|(p, _)| self.page(p).is_none().then_some(p)))
            .all(|p| {
                if self.same_page(other, p) { return true; }
                PageCols::all_union_cols_in(
                    self.page(p).map(|page| &page.cols),
                    other.page(p).map(|page| &page.cols),
                    0, u32::MAX,
                    |col, a, b| {
                        if let (Some(x), Some(y)) = (a, b) {
                            if Arc::ptr_eq(x, y) { return true; }
                            if let (ColSlab::Numbers(x), ColSlab::Numbers(y)) = (&**x, &**y)
                                && x.present == y.present && x.values.len() == y.values.len()
                                && x.values.iter().zip(&y.values).all(|(l, r)| l.to_bits() == r.to_bits())
                            {
                                return true;
                            }
                        }
                        let left = a.map_or([0; 4], |s| s.row_mask());
                        let right = b.map_or([0; 4], |s| s.row_mask());
                        for word in 0..4 {
                            let mut occupied = left[word] | right[word];
                            while occupied != 0 {
                                let row = word as u32 * 64 + occupied.trailing_zeros();
                                occupied &= occupied - 1;
                                if let (Some(x), Some(y)) = (a.and_then(|s| s.get_view(row)), b.and_then(|s| s.get_view(row)))
                                    && x.same_input(&y)
                                {
                                    continue;
                                }
                                if !accept(CellRef::new(p * PAGE_ROWS + row, col)) { return false; }
                            }
                        }
                        true
                    },
                )
            })
    }

    /// Occupied cells in this snapshot that differ from the other snapshot.
    pub(crate) fn changed_keys(&self, other: &Self) -> impl Iterator<Item = CellRef> {
        self.iter_pages()
            .filter(move |&(p, page)| other.page(p).is_none_or(|old| !Arc::ptr_eq(old, page)))
            .flat_map(move |(p, page)| {
                let old_page = other.page(p);
                page.cols.iter_entries().flat_map(move |(col, cells)| {
                    let old = old_page.and_then(|op| op.cols.get(col));
                    let shared = old.is_some_and(|old| Arc::ptr_eq(old, cells));
                    let len = if shared { 0 } else { cells.len() };
                    (0..len).filter_map(move |row| {
                        let cur = cells.get_view(row as u32)?;
                        let differs = old
                            .and_then(|o| o.get_view(row as u32))
                            .is_none_or(|prior| !prior.same_cell(&cur));
                        differs.then_some(CellRef::new(p * PAGE_ROWS + row as u32, col))
                    })
                })
            })
    }

    /// Rebuild only the affected page band once. Pages strictly before `at / PAGE_ROWS`
    /// (for row edits) stay untouched in `O(1)`. Whole-page multiples move `Arc<Page>` directly;
    /// non-256-aligned page splits build destination pages in parallel across threads.
    pub(crate) fn remap_axis(
        &mut self,
        rows: bool,
        at: u32,
        map: impl Fn(u32) -> Option<u32>,
        cleared: &mut CellJournal,
    ) {
        self.remap_axis_inner(rows, at, map, Some(cleared));
    }

    /// Fast axis remap without tracking vacated coordinates in a `CellJournal`
    /// (used by baseline materialization and internal projections that never save deltas).
    pub(crate) fn remap_axis_no_journal(
        &mut self,
        rows: bool,
        at: u32,
        map: impl Fn(u32) -> Option<u32>,
    ) {
        self.remap_axis_inner(rows, at, map, None);
    }

    fn remap_axis_inner(
        &mut self,
        rows: bool,
        at: u32,
        map: impl Fn(u32) -> Option<u32>,
        mut cleared: Option<&mut CellJournal>,
    ) {
        self.finish_cell_edit();
        if self.len == 0 {
            return;
        }
        let track_cleared = cleared.is_some();
        let mut occupied = Vec::<(u32, u32, [u64; 4])>::new();
        self.bounds.take();
        self.invalidate_nonzero_formula_count();
        self.bump_input_and_version();

        let first_pi = if rows { at / PAGE_ROWS } else { 0 };
        let mut source_pages: Vec<(u32, Arc<Page>)> = Vec::new();
        if first_pi < DIRECT_PAGE_LIMIT && !self.page_bits.is_empty() {
            let start_w = (first_pi / 64) as usize;
            for w in start_w..self.page_bits.len() {
                let mut bits = self.page_bits[w];
                if w == start_w {
                    let keep_mask = (1u64 << (first_pi % 64)) - 1;
                    let take_bits = bits & !keep_mask;
                    self.page_bits[w] = bits & keep_mask;
                    bits = take_bits;
                } else {
                    self.page_bits[w] = 0;
                }
                while bits != 0 {
                    let tz = bits.trailing_zeros();
                    bits &= bits - 1;
                    let pi = w as u32 * 64 + tz;
                    if let Some(slot) = self.pages.get_mut(pi as usize)
                        && let Some(page) = slot.take()
                    {
                        source_pages.push((pi, page));
                    }
                }
            }
            while self.page_bits.last() == Some(&0) {
                self.page_bits.pop();
            }
        }
        if let Some(mut far) = self.far_pages.take() {
            if first_pi <= DIRECT_PAGE_LIMIT {
                source_pages.extend(*far);
            } else {
                let tail = far.split_off(&first_pi);
                if !far.is_empty() {
                    self.far_pages = Some(far);
                }
                source_pages.extend(tail);
            }
        }
        if source_pages.is_empty() {
            return;
        }

        if !rows {
            for (pi, page_arc) in source_pages {
                if page_arc.cols.max_col().is_none_or(|m| m < at) {
                    self.insert_page_arc(pi, page_arc);
                    continue;
                }
                let mut page = Arc::unwrap_or_clone(page_arc);
                let old_entries = std::mem::take(&mut page.cols).into_entries();
                let mut new_cols = PageCols::default();
                for (c, slab) in old_entries {
                    if track_cleared && c >= at {
                        occupied.push((pi, c, slab.row_mask()));
                    }
                    if let Some(nc) = map(c) {
                        new_cols.set(nc, slab);
                    } else {
                        self.len -= slab.occupied_count();
                    }
                }
                page.cols = new_cols;
                if !page.is_empty() {
                    page.rebuild_masks();
                    self.insert_page_arc(pi, Arc::new(page));
                }
            }
            if let Some(cleared) = cleared.as_deref_mut() {
                cleared.retain_page_masks(|pi, col, bits| {
                    if col >= at
                        && let Some(dest) = self.page(pi).and_then(|p| p.cols.get(col))
                    {
                        let dm = dest.row_mask();
                        for w in 0..4 {
                            bits[w] &= !dm[w];
                        }
                    }
                });
                for (pi, col, words) in occupied {
                    let dm = self
                        .page(pi)
                        .and_then(|p| p.cols.get(col))
                        .map_or([0; 4], |s| s.row_mask());
                    let vac = [
                        words[0] & !dm[0],
                        words[1] & !dm[1],
                        words[2] & !dm[2],
                        words[3] & !dm[3],
                    ];
                    if vac != [0; 4] {
                        cleared.or_page_mask(pi, col, vac);
                    }
                }
            }
            return;
        }

        let mut split_sources: Vec<(u32, Arc<Page>, Vec<(std::ops::Range<usize>, u32, usize)>)> =
            Vec::new();
        for (pi, page_arc) in source_pages {
            let base = pi * PAGE_ROWS;
            if base + PAGE_ROWS <= at {
                self.insert_page_arc(pi, page_arc);
                continue;
            }
            // Whole-page fast path when shifting by an exact multiple of PAGE_ROWS:
            // reuse `Arc<Page>` directly without cloning `Page` or touching `Arc<ColSlab>`.
            if base >= at
                && let Some(target0) = map(base)
                && target0 % PAGE_ROWS == 0
                && map(base + PAGE_ROWS - 1) == Some(target0 + PAGE_ROWS - 1)
            {
                let dest = target0 / PAGE_ROWS;
                if self.page(dest).is_none() {
                    if track_cleared {
                        for (c, slab) in page_arc.cols.iter_entries() {
                            occupied.push((pi, c, slab.row_mask()));
                        }
                    }
                    self.insert_page_arc(dest, page_arc);
                    continue;
                }
            }

            let begin = at.saturating_sub(base) as usize;
            let mut page_cells = 0usize;
            for (col, slab) in page_arc.cols.iter_entries() {
                if !slab.is_empty() {
                    if track_cleared {
                        occupied.push((pi, col, slab.row_mask_from(begin)));
                    }
                    page_cells += slab.occupied_count();
                }
            }
            self.len -= page_cells;

            let mut spans: Vec<(std::ops::Range<usize>, u32, usize)> = Vec::new();
            for r in 0..page_arc.n_rows {
                let Some(target) = map(base + r) else { continue };
                let (dest, offset) = Self::split(target);
                let offset = offset as usize;
                if let Some((source, pid, start)) = spans.last_mut()
                    && *pid == dest
                    && source.end == r as usize
                    && *start + source.len() == offset
                {
                    source.end += 1;
                } else {
                    spans.push((r as usize..r as usize + 1, dest, offset));
                }
            }
            if !spans.is_empty() {
                split_sources.push((pi, page_arc, spans));
            }
        }

        if !split_sources.is_empty() {
            let mut dest_map: BTreeMap<u32, Vec<(usize, std::ops::Range<usize>, usize)>> =
                BTreeMap::new();
            for (src_idx, (_, _, spans)) in split_sources.iter().enumerate() {
                for (src_r, dest_pi, dst_off) in spans {
                    dest_map
                        .entry(*dest_pi)
                        .or_default()
                        .push((src_idx, src_r.clone(), *dst_off));
                }
            }
            let dest_keys: Vec<u32> = dest_map.keys().copied().collect();
            for dpi in dest_keys {
                if let Some(existing) = self.page(dpi).cloned() {
                    let existing_cells: usize = existing
                        .cols
                        .iter_entries()
                        .map(|(_, s)| s.occupied_count())
                        .sum();
                    self.remove_page(dpi);
                    self.len -= existing_cells;
                    let src_idx = split_sources.len();
                    let n_r = existing.n_rows as usize;
                    split_sources.push((dpi, existing, Vec::new()));
                    if n_r > 0 {
                        dest_map
                            .get_mut(&dpi)
                            .unwrap()
                            .insert(0, (src_idx, 0..n_r, 0));
                    }
                }
            }
            let dest_plan: Vec<(u32, Vec<(usize, std::ops::Range<usize>, usize)>)> =
                dest_map.into_iter().collect();

            let build_dest = |dpi: u32,
                              parts: &[(usize, std::ops::Range<usize>, usize)]|
             -> Option<(u32, Arc<Page>, usize)> {
                let mut cols_set: Vec<u32> = Vec::new();
                let mut may_have_formula = false;
                let mut may_have_qualified_formula = false;
                for &(src_idx, _, _) in parts {
                    let sp = &split_sources[src_idx].1;
                    may_have_formula |= sp.may_have_formula;
                    may_have_qualified_formula |= sp.may_have_qualified_formula;
                    for c in sp.iter_nonempty_cols(0, u32::MAX) {
                        cols_set.push(c);
                    }
                }
                cols_set.sort_unstable();
                cols_set.dedup();
                if cols_set.is_empty() {
                    return None;
                }
                let mut page_cols = PageCols::default();
                let mut page_row_mask = [0u64; 4];
                let mut page_n_rows = 0u32;
                let mut page_cells = 0usize;
                let mut actual_mixed = false;
                let mut contributions = Vec::new();

                for col in cols_set {
                    // Single full-slab identity copy fast path
                    if parts.len() == 1
                        && parts[0].1.start == 0
                        && parts[0].2 == 0
                        && let Some(slab) = split_sources[parts[0].0].1.cols.get(col)
                        && parts[0].1.end >= slab.len()
                    {
                        let rm = slab.row_mask();
                        let occ = slab.occupied_count();
                        if occ > 0 {
                            for w in 0..4 {
                                page_row_mask[w] |= rm[w];
                            }
                            page_n_rows = page_n_rows.max(highest_bit_plus_one(&rm) as u32);
                            page_cells += occ;
                            actual_mixed |= slab.is_mixed();
                            page_cols.set(col, slab.clone());
                        }
                        continue;
                    }

                    let mut all_numbers = true;
                    let mut any_mixed_src = false;
                    let mut all_dict = true;
                    let mut any_dense_val = false;
                    let mut max_dst_end = 0usize;
                    // The target type, its length and the copy must use the same occupied spans.
                    contributions.clear();
                    for &(src_idx, ref sr, dst_off) in parts {
                        if let Some(slab) = split_sources[src_idx].1.cols.get(col) {
                            let end = sr.end.min(slab.len());
                            if sr.start < end && slab.has_any_in(sr.start, end) {
                                contributions.push((slab.as_ref(), sr.start, end, dst_off));
                                max_dst_end = max_dst_end.max(dst_off + (end - sr.start));
                                match slab.as_ref() {
                                    ColSlab::Numbers(_) => {
                                        all_dict = false;
                                    }
                                    ColSlab::Values(vs) => {
                                        all_numbers = false;
                                        match &vs.repr {
                                            ValueSlabRepr::Dict { .. } => {}
                                            ValueSlabRepr::Dense(_) => {
                                                all_dict = false;
                                                any_dense_val = true;
                                            }
                                            ValueSlabRepr::Sparse(_) => {
                                                all_dict = false;
                                            }
                                        }
                                    }
                                    ColSlab::Mixed(_) => {
                                        all_numbers = false;
                                        all_dict = false;
                                        any_mixed_src = true;
                                    }
                                }
                            }
                        }
                    }
                    if contributions.is_empty() {
                        continue;
                    }
                    let disjoint_sorted = contributions
                        .windows(2)
                        .all(|w| w[0].3 + (w[0].2 - w[0].1) <= w[1].3);

                    let built_slab = if all_numbers {
                        let mut values = vec![0.0; max_dst_end];
                        let mut present = [0u64; 4];
                        for &(slab, start, end, dst_off) in &contributions {
                            let ColSlab::Numbers(ns) = slab else {
                                unreachable!("all contributing spans were classified as numeric")
                            };
                            let span = end - start;
                            values[dst_off..dst_off + span]
                                .copy_from_slice(&ns.values[start..end]);
                            or_shifted_bits(&mut present, &ns.present, start, span, dst_off);
                        }
                        values.truncate(highest_bit_plus_one(&present));
                        ColSlab::Numbers(NumberSlab::from_parts(present, values))
                    } else if !any_mixed_src && disjoint_sorted {
                        let mut present = [0u64; 4];
                        for &(slab, start, end, dst_off) in &contributions {
                            let sm = slab.row_mask();
                            or_shifted_bits(&mut present, &sm, start, end - start, dst_off);
                        }
                        let actual_len = highest_bit_plus_one(&present);
                        let total_occ = (present[0].count_ones()
                            + present[1].count_ones()
                            + present[2].count_ones()
                            + present[3].count_ones()) as usize;

                        if total_occ <= SPARSE_SLAB_CAP {
                            let mut items = Vec::with_capacity(total_occ);
                            let mut all_num = !all_dict;
                            for &(slab, start, end, _) in &contributions {
                                match slab {
                                    ColSlab::Numbers(ns) => {
                                        let m = row_range_mask(start as u32, (end - 1) as u32);
                                        for w in (start / 64)..=((end - 1) / 64) {
                                            let mut bits = ns.present[w] & m[w];
                                            while bits != 0 {
                                                let tz = bits.trailing_zeros() as usize;
                                                bits &= bits - 1;
                                                items.push(Value::Number(ns.values[w * 64 + tz]));
                                            }
                                        }
                                    }
                                    ColSlab::Values(vs) => {
                                        vs.for_each_occupied_in(start, end, |_, v| {
                                            if all_num && !matches!(v, Value::Number(_)) {
                                                all_num = false;
                                            }
                                            items.push(v.clone());
                                        });
                                    }
                                    ColSlab::Mixed(_) => unreachable!(),
                                }
                            }
                            if all_num {
                                let mut values = vec![0.0; actual_len];
                                let mut it = items.into_iter();
                                for w in 0..4 {
                                    let mut bits = present[w];
                                    while bits != 0 {
                                        let tz = bits.trailing_zeros() as usize;
                                        bits &= bits - 1;
                                        if let Some(Value::Number(n)) = it.next() {
                                            values[w * 64 + tz] = n;
                                        }
                                    }
                                }
                                ColSlab::Numbers(NumberSlab::from_parts(present, values))
                            } else {
                                ColSlab::Values(ValueSlab::from_sparse_parts(
                                    present, actual_len, items,
                                ))
                            }
                        } else if all_dict {
                            // Fast Dict text-slab code-LUT merge: zero Arc<CellText> clone per cell,
                            // zero dict linear scan for contribution 0, O(1) LUT for repeated codes.
                            let mut out_dict: Vec<Value> = Vec::with_capacity(16);
                            out_dict.push(Value::Empty);
                            let mut codes = vec![0u8; actual_len];
                            let mut dict_ok = true;
                            for (ci, &(slab, start, end, dst_off)) in
                                contributions.iter().enumerate()
                            {
                                let ColSlab::Values(vs) = slab else { unreachable!() };
                                let ValueSlabRepr::Dict {
                                    codes: src_codes,
                                    dict: src_dict,
                                } = &vs.repr
                                else {
                                    unreachable!()
                                };
                                let src_slice = &src_codes[start..end.min(src_codes.len())];
                                let mut lut = [0u8; 256];
                                if ci == 0 {
                                    for (off, &sc) in src_slice.iter().enumerate() {
                                        if sc == 0 {
                                            continue;
                                        }
                                        let mut mapped = lut[sc as usize];
                                        if mapped == 0 {
                                            mapped = out_dict.len() as u8;
                                            out_dict.push(src_dict[sc as usize].clone());
                                            lut[sc as usize] = mapped;
                                        }
                                        let dr = dst_off + off;
                                        if dr < actual_len {
                                            codes[dr] = mapped;
                                        }
                                    }
                                } else {
                                    for (off, &sc) in src_slice.iter().enumerate() {
                                        if sc == 0 {
                                            continue;
                                        }
                                        let mut mapped = lut[sc as usize];
                                        if mapped == 0 {
                                            if let Value::Text(text) = &src_dict[sc as usize]
                                                && let Some(nc) =
                                                    dict_lookup_or_insert(&mut out_dict, text)
                                            {
                                                mapped = nc;
                                                lut[sc as usize] = mapped;
                                            } else {
                                                dict_ok = false;
                                                break;
                                            }
                                        }
                                        let dr = dst_off + off;
                                        if dr < actual_len {
                                            codes[dr] = mapped;
                                        }
                                    }
                                    if !dict_ok {
                                        break;
                                    }
                                }
                            }
                            if dict_ok {
                                out_dict.shrink_to_fit();
                                ColSlab::Values(ValueSlab::from_dict_parts(
                                    present, actual_len, codes, out_dict,
                                ))
                            } else {
                                // Combined unique strings exceeded DICT_TEXT_MAX_UNIQUE: build Dense directly.
                                let mut out_vals = vec![Value::Empty; actual_len];
                                for &(slab, start, end, dst_off) in &contributions {
                                    let ColSlab::Values(vs) = slab else { unreachable!() };
                                    let ValueSlabRepr::Dict {
                                        codes: src_codes,
                                        dict: src_dict,
                                    } = &vs.repr
                                    else {
                                        unreachable!()
                                    };
                                    for (off, &sc) in
                                        src_codes[start..end.min(src_codes.len())].iter().enumerate()
                                    {
                                        if sc != 0 {
                                            let dr = dst_off + off;
                                            if dr < actual_len {
                                                out_vals[dr] = src_dict[sc as usize].clone();
                                            }
                                        }
                                    }
                                }
                                ColSlab::Values(ValueSlab::from_dense_parts(
                                    present, actual_len, out_vals,
                                ))
                            }
                        } else if any_dense_val {
                            // Dense skip-dict fast path: avoids wasted O(K^2) dict_lookup_or_insert scans
                            // on high-cardinality text and mixed-type value columns.
                            let mut out_vals = vec![Value::Empty; actual_len];
                            let mut all_num = true;
                            for &(slab, start, end, dst_off) in &contributions {
                                match slab {
                                    ColSlab::Numbers(ns) => {
                                        let m = row_range_mask(start as u32, (end - 1) as u32);
                                        for w in (start / 64)..=((end - 1) / 64) {
                                            let mut bits = ns.present[w] & m[w];
                                            while bits != 0 {
                                                let tz = bits.trailing_zeros() as usize;
                                                bits &= bits - 1;
                                                let r = w * 64 + tz;
                                                out_vals[dst_off + (r - start)] =
                                                    Value::Number(ns.values[r]);
                                            }
                                        }
                                    }
                                    ColSlab::Values(vs) => match &vs.repr {
                                        ValueSlabRepr::Dense(src_vals) => {
                                            let copy_len = (end - start)
                                                .min(actual_len.saturating_sub(dst_off))
                                                .min(src_vals.len().saturating_sub(start));
                                            if copy_len > 0 {
                                                let dst_slice =
                                                    &mut out_vals[dst_off..dst_off + copy_len];
                                                dst_slice.clone_from_slice(
                                                    &src_vals[start..start + copy_len],
                                                );
                                                if all_num {
                                                    for v in dst_slice.iter() {
                                                        if !v.is_empty()
                                                            && !matches!(v, Value::Number(_))
                                                        {
                                                            all_num = false;
                                                            break;
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                        ValueSlabRepr::Dict {
                                            codes: src_codes,
                                            dict: src_dict,
                                        } => {
                                            all_num = false;
                                            for (off, &sc) in src_codes
                                                [start..end.min(src_codes.len())]
                                                .iter()
                                                .enumerate()
                                            {
                                                if sc != 0 {
                                                    let dr = dst_off + off;
                                                    if dr < actual_len {
                                                        out_vals[dr] = src_dict[sc as usize].clone();
                                                    }
                                                }
                                            }
                                        }
                                        ValueSlabRepr::Sparse(_) => {
                                            vs.for_each_occupied_in(start, end, |r, v| {
                                                if all_num && !matches!(v, Value::Number(_)) {
                                                    all_num = false;
                                                }
                                                out_vals[dst_off + (r - start)] = v.clone();
                                            });
                                        }
                                    },
                                    ColSlab::Mixed(_) => unreachable!(),
                                }
                            }
                            if all_num {
                                let mut values = vec![0.0; actual_len];
                                for w in 0..4 {
                                    let mut bits = present[w];
                                    while bits != 0 {
                                        let tz = bits.trailing_zeros() as usize;
                                        bits &= bits - 1;
                                        let r = w * 64 + tz;
                                        if let Value::Number(n) = out_vals[r] {
                                            values[r] = n;
                                        }
                                    }
                                }
                                ColSlab::Numbers(NumberSlab::from_parts(present, values))
                            } else {
                                ColSlab::Values(ValueSlab::from_dense_parts(
                                    present, actual_len, out_vals,
                                ))
                            }
                        } else {
                            let mut out_vals = vec![Value::Empty; actual_len];
                            for &(slab, start, end, dst_off) in &contributions {
                                match slab {
                                    ColSlab::Numbers(ns) => {
                                        let m = row_range_mask(start as u32, (end - 1) as u32);
                                        for w in (start / 64)..=((end - 1) / 64) {
                                            let mut bits = ns.present[w] & m[w];
                                            while bits != 0 {
                                                let tz = bits.trailing_zeros() as usize;
                                                bits &= bits - 1;
                                                let r = w * 64 + tz;
                                                out_vals[dst_off + (r - start)] =
                                                    Value::Number(ns.values[r]);
                                            }
                                        }
                                    }
                                    ColSlab::Values(vs) => {
                                        vs.for_each_occupied_in(start, end, |r, v| {
                                            out_vals[dst_off + (r - start)] = v.clone();
                                        });
                                    }
                                    ColSlab::Mixed(_) => unreachable!(),
                                }
                            }
                            let mut s = ColSlab::Values(ValueSlab::from_vec(out_vals));
                            s.try_demote();
                            s
                        }
                    } else if !any_mixed_src {
                        let mut out_vals = vec![Value::Empty; max_dst_end];
                        for &(slab, start, end, dst_off) in &contributions {
                            let sm = slab.row_mask();
                            let m = row_range_mask(start as u32, (end - 1) as u32);
                            for w in (start / 64)..=((end - 1) / 64) {
                                let mut bits = sm[w] & m[w];
                                while bits != 0 {
                                    let tz = bits.trailing_zeros() as usize;
                                    bits &= bits - 1;
                                    let r = w * 64 + tz;
                                    let dr = dst_off + (r - start);
                                    out_vals[dr] = slab.value(r as u32);
                                }
                            }
                        }
                        let mut s = ColSlab::Values(ValueSlab::from_vec(out_vals));
                        s.try_demote();
                        s
                    } else if disjoint_sorted {
                        let mut present = [0u64; 4];
                        let mut formula_mask = [0u64; 4];
                        let mut any_dirty = false;
                        for &(slab, start, end, dst_off) in &contributions {
                            let sm = slab.row_mask();
                            or_shifted_bits(&mut present, &sm, start, end - start, dst_off);
                            if let ColSlab::Mixed(ms) = slab {
                                if ms.dirty_mut {
                                    any_dirty = true;
                                } else {
                                    or_shifted_bits(
                                        &mut formula_mask,
                                        &ms.formula_mask,
                                        start,
                                        end - start,
                                        dst_off,
                                    );
                                }
                            }
                        }
                        let actual_len = highest_bit_plus_one(&present);
                        let total_occ = (present[0].count_ones()
                            + present[1].count_ones()
                            + present[2].count_ones()
                            + present[3].count_ones()) as usize;
                        let mut out_cells = vec![Cell::default(); actual_len];
                        for &(slab, start, end, dst_off) in &contributions {
                            match slab {
                                ColSlab::Mixed(ms)
                                    if !ms.dirty_mut
                                        && matches!(ms.repr, MixedSlabRepr::Dense(_)) =>
                                {
                                    let MixedSlabRepr::Dense(src_cells) = &ms.repr else {
                                        unreachable!()
                                    };
                                    let copy_len = (end - start)
                                        .min(actual_len.saturating_sub(dst_off))
                                        .min(src_cells.len().saturating_sub(start));
                                    if copy_len > 0 {
                                        out_cells[dst_off..dst_off + copy_len].clone_from_slice(
                                            &src_cells[start..start + copy_len],
                                        );
                                    }
                                }
                                _ => {
                                    let sm = slab.row_mask();
                                    let m = row_range_mask(start as u32, (end - 1) as u32);
                                    for w in (start / 64)..=((end - 1) / 64) {
                                        let mut bits = sm[w] & m[w];
                                        while bits != 0 {
                                            let tz = bits.trailing_zeros() as usize;
                                            bits &= bits - 1;
                                            let r = w * 64 + tz;
                                            let dr = dst_off + (r - start);
                                            if let Some(view) = slab.get_view(r as u32) {
                                                out_cells[dr] = view.to_cell();
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        if !any_dirty && total_occ > SPARSE_SLAB_CAP && formula_mask != [0; 4] {
                            ColSlab::Mixed(MixedSlab::from_dense_parts(
                                present,
                                formula_mask,
                                actual_len,
                                out_cells,
                            ))
                        } else {
                            let mut s = ColSlab::Mixed(MixedSlab::from_vec(out_cells));
                            s.try_demote();
                            s
                        }
                    } else {
                        let mut out_cells = vec![Cell::default(); max_dst_end];
                        for &(slab, start, end, dst_off) in &contributions {
                            let sm = slab.row_mask();
                            let m = row_range_mask(start as u32, (end - 1) as u32);
                            for w in (start / 64)..=((end - 1) / 64) {
                                let mut bits = sm[w] & m[w];
                                while bits != 0 {
                                    let tz = bits.trailing_zeros() as usize;
                                    bits &= bits - 1;
                                    let r = w * 64 + tz;
                                    let dr = dst_off + (r - start);
                                    if let Some(view) = slab.get_view(r as u32) {
                                        out_cells[dr] = view.to_cell();
                                    }
                                }
                            }
                        }
                        let mut s = ColSlab::Mixed(MixedSlab::from_vec(out_cells));
                        s.try_demote();
                        s
                    };

                    let rm = built_slab.row_mask();
                    let occ = built_slab.occupied_count();
                    if occ > 0 {
                        for w in 0..4 {
                            page_row_mask[w] |= rm[w];
                        }
                        page_n_rows = page_n_rows.max(highest_bit_plus_one(&rm) as u32);
                        page_cells += occ;
                        actual_mixed |= built_slab.is_mixed();
                        page_cols.set(col, Arc::new(built_slab));
                    }
                }

                (page_cells > 0).then(|| {
                    (
                        dpi,
                        Arc::new(Page {
                            may_have_qualified_formula: actual_mixed && may_have_qualified_formula,
                            may_have_formula: actual_mixed && may_have_formula,
                            n_rows: page_n_rows,
                            row_mask: page_row_mask,
                            cols: page_cols,
                        }),
                        page_cells,
                    )
                })
            };

            let built = build_remapped_pages(&dest_plan, |(dpi, parts)| build_dest(*dpi, parts));

            for (dpi, page_arc, cnt) in built {
                self.insert_page_arc(dpi, page_arc);
                self.len += cnt;
            }
            if split_sources.len() >= LARGE_REMAP_SOURCE_PAGES_DISPOSAL
                && split_sources
                    .iter()
                    .take(4)
                    .any(|(_, p, _)| Arc::strong_count(p) == 1)
            {
                offload_large_drop(split_sources);
            }
        }

        if let Some(cleared) = cleared {
            cleared.retain_page_masks(|pi, col, bits| {
                let base = pi * PAGE_ROWS;
                if base + PAGE_ROWS <= at {
                    return;
                }
                if let Some(dest) = self.page(pi).and_then(|p| p.cols.get(col)) {
                    let begin = at.saturating_sub(base) as usize;
                    let dm = dest.row_mask_from(begin);
                    for w in 0..4 {
                        bits[w] &= !dm[w];
                    }
                }
            });
            for (pi, col, words) in occupied {
                let dm = self
                    .page(pi)
                    .and_then(|p| p.cols.get(col))
                    .map_or([0; 4], |s| s.row_mask());
                let vac = [
                    words[0] & !dm[0],
                    words[1] & !dm[1],
                    words[2] & !dm[2],
                    words[3] & !dm[3],
                ];
                if vac != [0; 4] {
                    cleared.or_page_mask(pi, col, vac);
                }
            }
        }
    }

    /// Permute coordinates strictly within `[lo..hi)` (`map` is a bijection on `[lo..hi)`),
    /// leaving all pages outside `[lo..hi)` completely untouched (`O(band_pages)`).
    pub(crate) fn permute_band(
        &mut self,
        rows: bool,
        lo: u32,
        hi: u32,
        map: impl Fn(u32) -> u32,
        cleared: &mut CellJournal,
    ) {
        self.finish_cell_edit();
        if lo >= hi || self.len == 0 {
            return;
        }
        self.bounds.take();
        self.invalidate_nonzero_formula_count();
        self.bump_input_and_version();

        if !rows {
            let page_ids: Vec<u32> = self
                .iter_pages()
                .filter(|(_, p)| p.iter_nonempty_cols(lo, hi - 1).next().is_some())
                .map(|(pi, _)| pi)
                .collect();
            let mut old_occupied: Vec<(u32, u32, [u64; 4])> = Vec::new();
            for pi in page_ids {
                let Some(page) = self.page_mut_existing(pi) else { continue };
                let cols_in_band: Vec<u32> = page.iter_nonempty_cols(lo, hi - 1).collect();
                let mut moved: Vec<(u32, Arc<ColSlab>)> = Vec::with_capacity(cols_in_band.len());
                for c in cols_in_band {
                    if let Some(slab) = page.cols.remove(c) {
                        old_occupied.push((pi, c, slab.row_mask()));
                        moved.push((map(c), slab));
                    }
                }
                for (nc, slab) in moved {
                    page.cols.set(nc, slab);
                }
                page.rebuild_masks();
            }
            cleared.retain_page_masks(|pi, col, bits| {
                if col >= lo
                    && col < hi
                    && let Some(dest) = self.page(pi).and_then(|p| p.cols.get(col))
                {
                    let dm = dest.row_mask();
                    for w in 0..4 {
                        bits[w] &= !dm[w];
                    }
                }
            });
            for (pi, col, words) in old_occupied {
                let dm = self
                    .page(pi)
                    .and_then(|p| p.cols.get(col))
                    .map_or([0; 4], |s| s.row_mask());
                let vac = [
                    words[0] & !dm[0],
                    words[1] & !dm[1],
                    words[2] & !dm[2],
                    words[3] & !dm[3],
                ];
                if vac != [0; 4] {
                    cleared.or_page_mask(pi, col, vac);
                }
            }
            return;
        }

        let p_lo = lo / PAGE_ROWS;
        let p_hi = (hi - 1) / PAGE_ROWS;
        let active_pages: Vec<u32> = self.iter_pages_in(p_lo, p_hi).map(|(pi, _)| pi).collect();
        if active_pages.is_empty() {
            return;
        }
        let mut extracted: Vec<(u32, u32, Cell)> = Vec::new();
        let mut old_coords: Vec<CellRef> = Vec::new();
        let mut dirty_pages: Vec<u32> = Vec::new();
        let mut any_formula = false;
        let mut any_qual = false;
        for pi in active_pages {
            let base = pi * PAGE_ROWS;
            let r_start = lo.saturating_sub(base) as usize;
            let r_end = ((hi - 1 - base) as usize + 1).min(PAGE_ROWS as usize);
            let Some(page) = self.page_mut_existing(pi) else { continue };
            any_formula |= page.may_have_formula;
            any_qual |= page.may_have_qualified_formula;
            let cols: Vec<u32> = page.iter_nonempty_cols(0, u32::MAX).collect();
            let mut touched_page = false;
            for c in cols {
                let Some(slot) = page.cols.get_mut(c) else {
                    continue;
                };
                let end = r_end.min(slot.len());
                if r_start >= end || !slot.has_any_in(r_start, end) {
                    continue;
                }
                let slab = Arc::make_mut(slot);
                for r_off in r_start..end {
                    if let Some(cell) = slab.remove(r_off as u32) {
                        let orig_r = base + r_off as u32;
                        old_coords.push(CellRef::new(orig_r, c));
                        extracted.push((map(orig_r), c, cell));
                        touched_page = true;
                    }
                }
            }
            if touched_page {
                dirty_pages.push(pi);
            }
        }
        for (nr, c, cell) in extracted {
            let (dpi, dro) = Self::split(nr);
            let p = self.page_mut_or_insert(dpi);
            p.may_have_formula |= any_formula || cell.formula.is_some();
            p.may_have_qualified_formula |=
                any_qual || cell.formula.as_deref().is_some_and(|f| f.contains('!'));
            p.set(dro, c, cell);
            dirty_pages.push(dpi);
        }
        dirty_pages.sort_unstable();
        dirty_pages.dedup();
        for pi in dirty_pages {
            if let Some(p) = self.page_mut_existing(pi) {
                p.rebuild_masks();
                if p.is_empty() {
                    self.remove_page(pi);
                }
            }
        }
        cleared.retain_page_masks(|pi, col, bits| {
            let base = pi * PAGE_ROWS;
            if base + PAGE_ROWS <= lo || base >= hi {
                return;
            }
            if let Some(dest) = self.page(pi).and_then(|p| p.cols.get(col)) {
                let r_lo = lo.saturating_sub(base);
                let r_hi = (hi - 1 - base).min(PAGE_ROWS - 1);
                let bm = row_range_mask(r_lo, r_hi);
                let dm = dest.row_mask();
                for w in 0..4 {
                    bits[w] &= !(dm[w] & bm[w]);
                }
            }
        });
        for k in old_coords {
            if !self.contains(k.row, k.col) {
                cleared.insert(k);
            }
        }
    }

    /// Check if `row` has any occupied cell in `[c1..=c2]` using page `row_mask` + `PageCols`.
    #[inline]
    pub(crate) fn row_has_any_in(&self, row: u32, c1: u32, c2: u32) -> bool {
        if c1 > c2 || self.len == 0 {
            return false;
        }
        let (pi, ro) = Self::split(row);
        let Some(page) = self.page(pi) else {
            return false;
        };
        if (page.row_mask[(ro / 64) as usize] & (1u64 << (ro % 64))) == 0 {
            return false;
        }
        page.cols
            .iter_entries_in(c1, c2)
            .any(|(_, slab)| slab.contains(ro))
    }

    /// Check if `col` has any occupied cell in `[r1..=r2]` using `page_bits` + `has_col` bitmaps.
    #[inline]
    pub(crate) fn col_has_any_in(&self, col: u32, r1: u32, r2: u32) -> bool {
        if r1 > r2 || self.len == 0 {
            return false;
        }
        let p1 = r1 / PAGE_ROWS;
        let p2 = r2 / PAGE_ROWS;
        for (pi, page) in self.iter_pages_in(p1, p2) {
            if !page.has_col(col) {
                continue;
            }
            let Some(slab) = page.cols.get(col) else {
                continue;
            };
            let base = pi * PAGE_ROWS;
            let lo = r1.saturating_sub(base) as usize;
            let hi = ((r2 - base) as usize + 1).min(slab.len());
            if slab.has_any_in(lo, hi) {
                return true;
            }
        }
        false
    }

    /// Single-pass symmetric diff between `self` (`current`) and `other` (`target`):
    /// skips identical `Arc<Page>` and `Arc<ColSlab>` slabs in `O(1)`, marks cells vacated
    /// in `other` into `cleared_in_other`, and appends all changed `(sheet_idx, r, c)` in page order.
    pub(crate) fn diff_both_sides(
        &self,
        other: &Self,
        sheet_idx: usize,
        cleared_in_other: &mut CellJournal,
        out: &mut Vec<(usize, u32, u32)>,
    ) {
        let mut check_pair = |pi: u32, pa: Option<&Arc<Page>>, pb: Option<&Arc<Page>>| {
            match (pa, pb) {
                (None, None) => return,
                (Some(a), Some(b)) if Arc::ptr_eq(a, b) => return,
                _ => {}
            }
            let base = pi * PAGE_ROWS;
            PageCols::for_each_union_col_in(
                pa.map(|p| &p.cols),
                pb.map(|p| &p.cols),
                0,
                u32::MAX,
                |col, ca, cb| {
                    if let (Some(xa), Some(xb)) = (ca, cb)
                        && Arc::ptr_eq(xa, xb)
                    {
                        return;
                    }
                    let rows = ca.map_or(0, |s| s.len()).max(cb.map_or(0, |s| s.len()));
                    for r in 0..rows {
                        let a_cell = ca.and_then(|s| s.get_view(r as u32));
                        let b_cell = cb.and_then(|s| s.get_view(r as u32));
                        let differs = match (a_cell, b_cell) {
                            (None, None) => false,
                            (Some(_), None) => {
                                cleared_in_other.insert(CellRef::new(base + r as u32, col));
                                true
                            }
                            (None, Some(_)) => true,
                            (Some(ac), Some(bc)) => !ac.same_cell(&bc),
                        };
                        if differs {
                            out.push((sheet_idx, base + r as u32, col));
                        }
                    }
                },
            );
        };

        let max_direct_words = self.page_bits.len().max(other.page_bits.len());
        for w in 0..max_direct_words {
            let mut bits = self.page_bits.get(w).copied().unwrap_or(0)
                | other.page_bits.get(w).copied().unwrap_or(0);
            while bits != 0 {
                let tz = bits.trailing_zeros();
                bits &= bits - 1;
                let pi = w as u32 * 64 + tz;
                check_pair(pi, self.page(pi), other.page(pi));
            }
        }
        if self.far_pages.is_some() || other.far_pages.is_some() {
            let mut far_keys: Vec<u32> = self
                .far_pages
                .iter()
                .flat_map(|m| m.keys().copied())
                .chain(other.far_pages.iter().flat_map(|m| m.keys().copied()))
                .collect();
            far_keys.sort_unstable();
            far_keys.dedup();
            for pi in far_keys {
                check_pair(pi, self.page(pi), other.page(pi));
            }
        }
    }

    /// Single-pass symmetric input diff between `self` (`before`) and `other` (`after`):
    /// skips identical `Arc<Page>` and `Arc<ColSlab>` slabs in `O(1)`, marks differing
    /// input coordinates into `cell_mask` using 256-bit word masks, and returns
    /// `(forked_slab_bytes, diff_heap_bytes)` for accurate CoW undo memory accounting.
    pub(crate) fn diff_into_journal(
        &self,
        other: &Self,
        cell_mask: &mut CellJournal,
    ) -> (usize, usize) {
        let mut seen_slabs = std::collections::HashSet::new();
        let mut forked_bytes = 0usize;
        let mut diff_heap = 0usize;
        let mut account_slab = |slab: &Arc<ColSlab>| {
            if seen_slabs.insert(Arc::as_ptr(slab) as usize) {
                forked_bytes += slab.payload_bytes();
            }
        };
        let mut check_pair = |pi: u32, pa: Option<&Arc<Page>>, pb: Option<&Arc<Page>>| {
            match (pa, pb) {
                (None, None) => return,
                (Some(a), Some(b)) if Arc::ptr_eq(a, b) => return,
                _ => {}
            }
            PageCols::for_each_union_col_in(
                pa.map(|p| &p.cols),
                pb.map(|p| &p.cols),
                0,
                u32::MAX,
                |col, ca, cb| {
                    if let (Some(xa), Some(xb)) = (ca, cb)
                        && Arc::ptr_eq(xa, xb)
                    {
                        return;
                    }
                    if let Some(xa) = ca {
                        account_slab(xa);
                    }
                    if let Some(xb) = cb {
                        account_slab(xb);
                    }
                    let mut mask = [0u64; 4];
                    match (ca.map(Arc::as_ref), cb.map(Arc::as_ref)) {
                        (None, Some(ColSlab::Numbers(nb))) => {
                            mask = nb.present;
                        }
                        (Some(ColSlab::Numbers(na)), None) => {
                            mask = na.present;
                        }
                        (Some(ColSlab::Numbers(na)), Some(ColSlab::Numbers(nb))) => {
                            let rows = na.values.len().max(nb.values.len());
                            for w in 0..4 {
                                mask[w] = na.present[w] ^ nb.present[w];
                            }
                            for r in 0..rows {
                                let w = r / 64;
                                let bit = 1u64 << (r % 64);
                                if (na.present[w] & nb.present[w] & bit) != 0
                                    && na.values[r].to_bits() != nb.values[r].to_bits()
                                {
                                    mask[w] |= bit;
                                }
                            }
                        }
                        _ => {
                            let rows = ca.map_or(0, |s| s.len()).max(cb.map_or(0, |s| s.len()));
                            for r in 0..rows {
                                let ac = ca.and_then(|s| s.get_view(r as u32));
                                let bc = cb.and_then(|s| s.get_view(r as u32));
                                let differs = match (ac, bc) {
                                    (None, None) => false,
                                    (Some(a), None) => {
                                        diff_heap += a.heap_bytes();
                                        true
                                    }
                                    (None, Some(b)) => {
                                        diff_heap += b.heap_bytes();
                                        true
                                    }
                                    (Some(a), Some(b)) => {
                                        if !a.same_input(&b) {
                                            diff_heap += a.heap_bytes() + b.heap_bytes();
                                            true
                                        } else {
                                            false
                                        }
                                    }
                                };
                                if differs {
                                    mask[r / 64] |= 1u64 << (r % 64);
                                }
                            }
                        }
                    }
                    if mask != [0; 4] {
                        cell_mask.or_page_mask(pi, col, mask);
                    }
                },
            );
        };

        let max_direct_words = self.page_bits.len().max(other.page_bits.len());
        for w in 0..max_direct_words {
            let mut bits = self.page_bits.get(w).copied().unwrap_or(0)
                | other.page_bits.get(w).copied().unwrap_or(0);
            while bits != 0 {
                let tz = bits.trailing_zeros();
                bits &= bits - 1;
                let pi = w as u32 * 64 + tz;
                check_pair(pi, self.page(pi), other.page(pi));
            }
        }
        if self.far_pages.is_some() || other.far_pages.is_some() {
            let mut far_keys: Vec<u32> = self
                .far_pages
                .iter()
                .flat_map(|m| m.keys().copied())
                .chain(other.far_pages.iter().flat_map(|m| m.keys().copied()))
                .collect();
            far_keys.sort_unstable();
            far_keys.dedup();
            for pi in far_keys {
                check_pair(pi, self.page(pi), other.page(pi));
            }
        }
        (forked_bytes, diff_heap)
    }

    /// Cache-friendly column-slab scan of total retained heap bytes across all cell strings/formulas.
    pub(crate) fn total_cell_heap_bytes(&self) -> usize {
        let mut total = 0usize;
        for (_, page) in self.iter_pages() {
            for (_, slab) in page.cols.iter_entries() {
                match slab.as_ref() {
                    ColSlab::Numbers(_) => {} // O(1) skip: pure f64 slabs have 0 string/formula bytes!
                    ColSlab::Values(vs) => {
                        if let Some((_, dict)) = vs.dict_text() {
                            for v in &dict[1..] {
                                if let Value::Text(t) = v {
                                    total += t.len();
                                }
                            }
                        } else {
                            vs.for_each_occupied(|_, v| {
                                if let Value::Text(t) = v {
                                    total += t.len();
                                }
                            });
                        }
                    }
                    ColSlab::Mixed(cs) => {
                        cs.for_each_occupied(|_, cell| {
                            if let Some(f) = cell.formula.as_deref() {
                                total += f.len();
                            }
                            if let Value::Text(t) = &cell.value {
                                total += t.len();
                            }
                        });
                    }
                }
            }
        }
        total
    }

    /// Page-level rectangle clear for `[r1..=r2, c1..=c2]`: drops full column slabs in `O(1)`
    /// and updates `cleared` using 256-bit word masks. Returns count of cleared cells.
    pub(crate) fn clear_rect(
        &mut self,
        r1: u32,
        c1: u32,
        r2: u32,
        c2: u32,
        cleared: &mut CellJournal,
    ) -> usize {
        self.finish_cell_edit();
        if r1 > r2 || c1 > c2 || self.len == 0 {
            return 0;
        }
        let p1 = r1 / PAGE_ROWS;
        let p2 = r2 / PAGE_ROWS;
        let hit_pages: Vec<u32> = self
            .iter_pages_in(p1, p2)
            .filter(|(_, page)| page.iter_nonempty_cols(c1, c2).next().is_some())
            .map(|(pi, _)| pi)
            .collect();
        if hit_pages.is_empty() {
            return 0;
        }
        let mut removed = 0usize;
        let mut cleared_mixed = false;
        for pi in hit_pages {
            let base = pi * PAGE_ROWS;
            let lo = r1.saturating_sub(base) as usize;
            let hi = (r2 - base).min(PAGE_ROWS - 1) as usize;
            let full_page = lo == 0 && hi == (PAGE_ROWS - 1) as usize;
            let Some(page) = self.page_mut_existing(pi) else {
                continue;
            };
            let cols: Vec<u32> = page.iter_nonempty_cols(c1, c2).collect();
            let mut page_changed = false;
            for col in cols {
                if full_page {
                    if let Some(slab) = page.cols.remove(col) {
                        if matches!(slab.as_ref(), ColSlab::Mixed(m) if m.has_formulas()) {
                            cleared_mixed = true;
                        }
                        let mask = slab.row_mask();
                        let count = mask.iter().map(|w| w.count_ones() as usize).sum::<usize>();
                        if count > 0 {
                            removed += count;
                            cleared.or_page_mask(pi, col, mask);
                        }
                        page_changed = true;
                    }
                } else if let Some(slot) = page.cols.get_mut(col) {
                    let end = (hi + 1).min(slot.len());
                    if lo >= end || !slot.has_any_in(lo, end) {
                        continue;
                    }
                    let had_formulas =
                        matches!(slot.as_ref(), ColSlab::Mixed(m) if m.has_formulas());
                    let slab = Arc::make_mut(slot);
                    let (rem, mask) = slab.clear_range(lo, hi);
                    if rem > 0 {
                        removed += rem;
                        cleared_mixed |= had_formulas;
                        cleared.or_page_mask(pi, col, mask);
                    }
                    if slab.is_empty() {
                        page.cols.remove(col);
                    }
                    page_changed = true;
                }
            }
            if page_changed {
                page.rebuild_masks();
                if page.is_empty() {
                    self.remove_page(pi);
                }
            }
        }
        if removed > 0 {
            self.len -= removed;
            self.bump_input_and_version();
            if self.len == 0 {
                self.clear();
            } else {
                if cleared_mixed {
                    self.invalidate_nonzero_formula_count();
                }
                self.bounds.take();
            }
        }
        removed
    }

    /// Shift rows `>= at` ONLY within columns `[c1..=c2]` (insert down by `n` or delete `[at..at+n)`),
    /// reusing whole-slab moves and typed slab range moves without touching other columns.
    pub(crate) fn shift_col_band_rows(
        &mut self,
        c1: u32,
        c2: u32,
        at: u32,
        n: u32,
        delete: bool,
        cleared: &mut CellJournal,
    ) {
        self.finish_cell_edit();
        if n == 0 || c1 > c2 || self.len == 0 {
            return;
        }
        let first_pi = at / PAGE_ROWS;
        let hit_pages: Vec<u32> = self
            .iter_pages_in(first_pi, u32::MAX)
            .filter(|(_, p)| p.iter_nonempty_cols(c1, c2).next().is_some())
            .map(|(pi, _)| pi)
            .collect();
        if hit_pages.is_empty() {
            return;
        }

        self.bounds.take();
        self.invalidate_nonzero_formula_count();
        self.bump_input_and_version();

        let map_row = |r: u32| -> Option<u32> {
            if delete {
                if r < at {
                    Some(r)
                } else if r < at.saturating_add(n) {
                    None
                } else {
                    Some(r - n)
                }
            } else if r >= at {
                r.checked_add(n)
            } else {
                Some(r)
            }
        };

        let mut extracted: Vec<(u32, u32, Arc<ColSlab>, bool, bool)> = Vec::new();
        let mut occupied: Vec<(u32, u32, [u64; 4])> = Vec::new();
        let mut dirty_pages: Vec<u32> = Vec::new();

        for pi in hit_pages {
            let base = pi * PAGE_ROWS;
            let lo = at.saturating_sub(base) as usize;
            let Some(page) = self.page_mut_existing(pi) else {
                continue;
            };
            let page_formula = page.may_have_formula;
            let page_qual = page.may_have_qualified_formula;
            let cols: Vec<u32> = page.iter_nonempty_cols(c1, c2).collect();
            let mut touched_page = false;
            for col in cols {
                if lo == 0 {
                    if let Some(slab) = page.cols.remove(col) {
                        occupied.push((pi, col, slab.row_mask()));
                        extracted.push((pi, col, slab, page_formula, page_qual));
                        touched_page = true;
                    }
                } else if let Some(slot) = page.cols.get_mut(col) {
                    if slot.len() <= lo {
                        continue;
                    }
                    let slab = Arc::make_mut(slot);
                    if let Some((tail, bits)) = slab.take_tail(lo) {
                        if slab.is_empty() {
                            page.cols.remove(col);
                        }
                        occupied.push((pi, col, bits));
                        extracted.push((pi, col, Arc::new(tail), page_formula, page_qual));
                        touched_page = true;
                    }
                }
            }
            if touched_page {
                dirty_pages.push(pi);
            }
        }

        for (pi, col, slab, page_formula, page_qual) in extracted {
            let base = pi * PAGE_ROWS;
            // Whole-slab fast path when shifting by exact multiple of PAGE_ROWS:
            if base >= at
                && let Some(target0) = map_row(base)
                && target0 % PAGE_ROWS == 0
                && map_row(base + PAGE_ROWS - 1) == Some(target0 + PAGE_ROWS - 1)
            {
                let dest = target0 / PAGE_ROWS;
                let dest_p = self.page_mut_or_insert(dest);
                dest_p.cols.set(col, slab);
                dest_p.may_have_formula |= page_formula;
                dest_p.may_have_qualified_formula |= page_qual;
                dirty_pages.push(dest);
                continue;
            }
            let lo = at.saturating_sub(base);
            let mut spans: Vec<(std::ops::Range<usize>, u32, u32)> = Vec::new();
            let slab_len = slab.len() as u32;
            for r in lo..slab_len {
                let Some(target) = map_row(base + r) else {
                    continue;
                };
                let (dest, offset) = Self::split(target);
                if let Some((source, pid, start)) = spans.last_mut()
                    && *pid == dest
                    && source.end == r as usize
                    && *start + source.len() as u32 == offset
                {
                    source.end += 1;
                } else {
                    spans.push((r as usize..r as usize + 1, dest, offset));
                }
            }
            let mut src_slab = Arc::unwrap_or_clone(slab);
            for (source, dest, offset) in &spans {
                let end = source.end.min(src_slab.len());
                if source.start >= end {
                    break;
                }
                let dest_p = self.page_mut_or_insert(*dest);
                dest_p.may_have_formula |= page_formula;
                dest_p.may_have_qualified_formula |= page_qual;
                let slot = dest_p
                    .cols
                    .get_or_insert_with(col, || Arc::new(src_slab.new_empty_like()));
                src_slab.move_range_into(
                    source.start,
                    end,
                    Arc::make_mut(slot),
                    *offset as usize,
                );
                dirty_pages.push(*dest);
            }
            self.len -= src_slab.occupied_count();
        }

        dirty_pages.sort_unstable();
        dirty_pages.dedup();
        for pi in dirty_pages {
            if let Some(p) = self.page_mut_existing(pi) {
                p.rebuild_masks();
                if p.is_empty() {
                    self.remove_page(pi);
                }
            }
        }

        cleared.retain_page_masks(|pi, col, bits| {
            if col < c1 || col > c2 {
                return;
            }
            let base = pi * PAGE_ROWS;
            if base + PAGE_ROWS <= at {
                return;
            }
            if let Some(dest) = self.page(pi).and_then(|p| p.cols.get(col)) {
                let begin = at.saturating_sub(base) as usize;
                let dm = dest.row_mask_from(begin);
                for w in 0..4 {
                    bits[w] &= !dm[w];
                }
            }
        });
        for (pi, col, words) in occupied {
            let dm = self
                .page(pi)
                .and_then(|p| p.cols.get(col))
                .map_or([0; 4], |s| s.row_mask());
            let cleared_mask = [
                words[0] & !dm[0],
                words[1] & !dm[1],
                words[2] & !dm[2],
                words[3] & !dm[3],
            ];
            if cleared_mask != [0; 4] {
                cleared.or_page_mask(pi, col, cleared_mask);
            }
        }
    }

    /// Parallel page-level formula rewrite: visits only `may_have_formula` pages
    /// (and `may_have_qualified_formula` when `foreign_sheet` is `Some`), skips
    /// `ColSlab::Numbers` and `ColSlab::Values` in `O(1)`, clones each modified
    /// `Mixed` column slab at most once (preserving `Sparse` packing), and commits
    /// all updated pages atomically after all workers succeed (panic-safe).
    pub(crate) fn rewrite_formulas_parallel<F>(
        &mut self,
        foreign_sheet: Option<&str>,
        rewrite_one: F,
    ) -> bool
    where
        F: Fn(&str) -> Option<Arc<str>> + Sync,
    {
        let (changed, _) = self.rewrite_formulas_parallel_core(
            foreign_sheet,
            false,
            false,
            || (),
            |_, old| rewrite_one(old),
        );
        changed
    }

    /// Parallel page-level formula rewrite with per-worker reusable scratch state `S`.
    /// Intended for infallible internal rewriters (`transform.rs`): mutates uniquely owned
    /// `Page`/`MixedSlab`s directly in place (zero clones & parallel old-formula drops),
    /// while deferring shared CoW page commits until all workers succeed.
    pub(crate) fn rewrite_formulas_parallel_with<S, Init, F>(
        &mut self,
        foreign_sheet: Option<&str>,
        init_worker: Init,
        rewrite_one: F,
    ) -> bool
    where
        Init: Fn() -> S + Sync,
        F: Fn(&mut S, &str) -> Option<Arc<str>> + Sync,
    {
        let (changed, _) = self.rewrite_formulas_parallel_core(
            foreign_sheet,
            false,
            true,
            init_worker,
            rewrite_one,
        );
        changed
    }

    /// Parallel page-level formula rewrite that also returns `(CellRef, old_formula, new_formula)`
    /// for every rewritten cell (used by `SheetRename` / `SheetDelete` undo journals).
    pub(crate) fn rewrite_formulas_parallel_collect<F>(
        &mut self,
        foreign_sheet: Option<&str>,
        rewrite_one: F,
    ) -> Vec<(CellRef, Arc<str>, Arc<str>)>
    where
        F: Fn(&str) -> Option<Arc<str>> + Sync,
    {
        let (_, changes) = self.rewrite_formulas_parallel_core(
            foreign_sheet,
            true,
            true,
            || (),
            |_, old| rewrite_one(old),
        );
        changes
    }

    fn rewrite_formulas_parallel_core<S, Init, F>(
        &mut self,
        foreign_sheet: Option<&str>,
        collect: bool,
        allow_in_place: bool,
        init_worker: Init,
        rewrite_one: F,
    ) -> (bool, Vec<(CellRef, Arc<str>, Arc<str>)>)
    where
        Init: Fn() -> S + Sync,
        F: Fn(&mut S, &str) -> Option<Arc<str>> + Sync,
    {
        #[inline]
        fn contains_ascii_ci(haystack: &[u8], needle: &[u8]) -> bool {
            if needle.is_empty() {
                return true;
            }
            if haystack.len() < needle.len() {
                return false;
            }
            let first_lo = needle[0].to_ascii_lowercase();
            let first_hi = needle[0].to_ascii_uppercase();
            let limit = haystack.len() - needle.len();
            let mut i = 0usize;
            while i <= limit {
                let b = haystack[i];
                if (b == first_lo || b == first_hi)
                    && haystack[i..i + needle.len()].eq_ignore_ascii_case(needle)
                {
                    return true;
                }
                i += 1;
            }
            false
        }

        self.finish_cell_edit();
        let escaped_foreign = foreign_sheet
            .filter(|name| name.contains('\''))
            .map(|name| name.replace('\'', "''"));
        // 3D-safe prefilter: matches `Sheet1!`, `'Sheet 1'!`, `'O''Brien'!`, `Sheet1:Sheet3!`,
        // and `'Sheet 1:Sheet 3'!` by checking for `sheet_name` (or escaped `''` form) before `!`.
        let matches_foreign = |formula: &str| -> bool {
            let Some(sheet_name) = foreign_sheet else {
                return true;
            };
            let Some(last_bang) = formula.rfind('!') else {
                return false;
            };
            let prefix = &formula.as_bytes()[..last_bang];
            contains_ascii_ci(prefix, sheet_name.as_bytes())
                || escaped_foreign
                    .as_deref()
                    .is_some_and(|esc| contains_ascii_ci(prefix, esc.as_bytes()))
        };

        let mut candidates: Vec<(u32, &mut Arc<Page>)> = Vec::new();
        for (pi, slot) in self.pages.iter_mut().enumerate() {
            if let Some(page) = slot.as_mut()
                && page.may_have_formula
                && (foreign_sheet.is_none() || page.may_have_qualified_formula)
            {
                candidates.push((pi as u32, page));
            }
        }
        if let Some(far) = self.far_pages.as_deref_mut() {
            for (&pi, page) in far.iter_mut() {
                if page.may_have_formula
                    && (foreign_sheet.is_none() || page.may_have_qualified_formula)
                {
                    candidates.push((pi, page));
                }
            }
        }
        if candidates.is_empty() {
            return (false, Vec::new());
        }

        // Returns `(mutated_in_place, deferred_replacement_page)`.
        // Shared pages (`Arc::strong_count > 1`) and calls with `allow_in_place == false`
        // NEVER overwrite `*page_arc` during worker execution so a worker panic leaves
        // `self` completely untouched.
        let process_page = |pi: u32,
                            page_arc: &mut Arc<Page>,
                            scratch: &mut S,
                            local_log: &mut Vec<(CellRef, Arc<str>, Arc<str>)>|
         -> (bool, Option<(u32, Arc<Page>)>) {
            let base = pi * PAGE_ROWS;
            if allow_in_place && let Some(page) = Arc::get_mut(page_arc) {
                let mut page_changed = false;
                let mut any_qual = page.may_have_qualified_formula;
                page.cols.for_each_entry_mut(|col, slab_arc| {
                    if !matches!(slab_arc.as_ref(), ColSlab::Mixed(_)) {
                        return;
                    }
                    if let Some(ColSlab::Mixed(ms)) = Arc::get_mut(slab_arc) {
                        if ms.rewrite_formulas_in_place(
                            base,
                            col,
                            scratch,
                            &matches_foreign,
                            &rewrite_one,
                            &mut any_qual,
                            if collect { Some(local_log) } else { None },
                        ) {
                            page_changed = true;
                        }
                    } else if let ColSlab::Mixed(cs) = slab_arc.as_ref() {
                        if !cs.dirty_mut && cs.formula_mask == [0; 4] {
                            return;
                        }
                        let mut cloned: Option<MixedSlab> = None;
                        for (cell_ref, cell) in
                            MixedFormulaIter::new(base, col, slab_arc.as_ref())
                        {
                            let Some(old) = cell.formula.as_deref() else {
                                continue;
                            };
                            if !matches_foreign(old) {
                                continue;
                            }
                            if let Some(new_f) = rewrite_one(scratch, old) {
                                any_qual |= new_f.contains('!');
                                if collect {
                                    let prev = cell.formula.as_ref().unwrap().clone();
                                    local_log.push((cell_ref, prev, Arc::clone(&new_f)));
                                }
                                let ms = cloned.get_or_insert_with(|| cs.clone());
                                ms.set_formula_in_place(cell_ref.row - base, new_f);
                            }
                        }
                        if let Some(ms) = cloned {
                            *slab_arc = Arc::new(ColSlab::Mixed(ms));
                            page_changed = true;
                        }
                    }
                });
                if page_changed {
                    page.may_have_qualified_formula = any_qual;
                }
                (page_changed, None)
            } else {
                let mut updated_cols: Vec<(u32, Arc<ColSlab>)> = Vec::new();
                let mut any_qual = page_arc.may_have_qualified_formula;
                for (col, slab) in page_arc.cols.iter_entries() {
                    let ColSlab::Mixed(cs) = slab.as_ref() else {
                        continue;
                    };
                    if !cs.dirty_mut && cs.formula_mask == [0; 4] {
                        continue;
                    }
                    let mut cloned: Option<MixedSlab> = None;
                    for (cell_ref, cell) in MixedFormulaIter::new(base, col, slab.as_ref()) {
                        let Some(old) = cell.formula.as_deref() else {
                            continue;
                        };
                        if !matches_foreign(old) {
                            continue;
                        }
                        if let Some(new_f) = rewrite_one(scratch, old) {
                            any_qual |= new_f.contains('!');
                            if collect {
                                let prev = cell.formula.as_ref().unwrap().clone();
                                local_log.push((cell_ref, prev, Arc::clone(&new_f)));
                            }
                            let ms = cloned.get_or_insert_with(|| cs.clone());
                            ms.set_formula_in_place(cell_ref.row - base, new_f);
                        }
                    }
                    if let Some(ms) = cloned {
                        updated_cols.push((col, Arc::new(ColSlab::Mixed(ms))));
                    }
                }
                if updated_cols.is_empty() {
                    return (false, None);
                }
                let mut new_page = page_arc.as_ref().clone();
                new_page.may_have_qualified_formula = any_qual;
                for (col, slab) in updated_cols {
                    new_page.cols.set(col, slab);
                }
                (false, Some((pi, Arc::new(new_page))))
            }
        };

        let mut all_changes: Vec<(CellRef, Arc<str>, Arc<str>)> = Vec::new();
        let mut deferred_updates: Vec<(u32, Arc<Page>)> = Vec::new();
        let mut in_place_changed = false;
        if candidates.len() < 8 {
            let mut scratch = init_worker();
            for (pi, page_arc) in &mut candidates {
                let (mutated, deferred) =
                    process_page(*pi, page_arc, &mut scratch, &mut all_changes);
                in_place_changed |= mutated;
                if let Some(upd) = deferred {
                    deferred_updates.push(upd);
                }
            }
        } else {
            let max_w = crate::formula::pool::max_workers().min(16);
            let workers = max_w.min(candidates.len().div_ceil(4)).max(1);
            let chunk_size = (candidates.len() / (workers * 4)).clamp(1, 16);
            let any_in_place = std::sync::atomic::AtomicBool::new(false);
            let work = std::sync::Mutex::new(candidates.chunks_mut(chunk_size));
            let shared_updates = std::sync::Mutex::new(Vec::<(u32, Arc<Page>)>::new());
            let shared_changes = std::sync::Mutex::new(Vec::<(CellRef, Arc<str>, Arc<str>)>::new());
            crate::formula::pool::run_parallel(workers, |_| {
                let mut scratch = init_worker();
                let mut local_in_place = false;
                let mut local_updates = Vec::new();
                let mut local_log = Vec::new();
                loop {
                    let chunk = {
                        let mut guard = work.lock().unwrap();
                        guard.next()
                    };
                    let Some(chunk) = chunk else {
                        break;
                    };
                    for (pi, page_arc) in chunk.iter_mut() {
                        let (mutated, deferred) =
                            process_page(*pi, page_arc, &mut scratch, &mut local_log);
                        local_in_place |= mutated;
                        if let Some(upd) = deferred {
                            local_updates.push(upd);
                        }
                    }
                }
                if local_in_place {
                    any_in_place.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                if !local_updates.is_empty() {
                    shared_updates.lock().unwrap().extend(local_updates);
                }
                if collect && !local_log.is_empty() {
                    shared_changes.lock().unwrap().extend(local_log);
                }
            });
            in_place_changed = any_in_place.load(std::sync::atomic::Ordering::Relaxed);
            deferred_updates = shared_updates.into_inner().unwrap();
            all_changes = shared_changes.into_inner().unwrap();
        }
        drop(candidates);

        let changed = in_place_changed || !deferred_updates.is_empty();
        if !deferred_updates.is_empty() {
            let mut replaced: Vec<Arc<Page>> =
                if deferred_updates.len() >= LARGE_REMAP_SOURCE_PAGES_DISPOSAL {
                    Vec::with_capacity(deferred_updates.len())
                } else {
                    Vec::new()
                };
            for (pi, page) in deferred_updates {
                if replaced.capacity() > 0
                    && let Some(prev) = self.page(pi).cloned()
                {
                    replaced.push(prev);
                }
                self.insert_page_arc(pi, page);
            }
            if replaced.len() >= LARGE_REMAP_SOURCE_PAGES_DISPOSAL
                && replaced.iter().take(4).any(|p| Arc::strong_count(p) == 1)
            {
                offload_large_drop(replaced);
            }
        }
        if changed {
            self.bump_input_and_version();
        }
        (changed, all_changes)
    }

    /// Extract flat slab pointers for `col` across pages `p_lo..=p_hi` for O(1) parallel gather.
    pub(crate) fn col_page_slices(&self, col: u32, p_lo: u32, p_hi: u32) -> Vec<Option<&ColSlab>> {
        let count = (p_hi - p_lo + 1) as usize;
        let mut out = Vec::with_capacity(count);
        for pi in p_lo..=p_hi {
            let slab = self.page(pi).and_then(|p| p.cols.get(col)).map(Arc::as_ref);
            out.push(slab);
        }
        out
    }

    /// Install pre-built column slabs across pages `p_lo..=p_hi` produced by parallel gather sort.
    pub(crate) fn install_gathered_columns(
        &mut self,
        p_lo: u32,
        p_hi: u32,
        mut columns: Vec<GatheredColumn>,
        cleared: &mut CellJournal,
    ) {
        self.finish_cell_edit();
        if columns.is_empty() || p_lo > p_hi {
            return;
        }
        let n_pages = (p_hi - p_lo + 1) as usize;
        let had_cleared = !cleared.is_empty();
        let mut net_delta: isize = 0;
        let mut covered_cols: Vec<u32> = Vec::with_capacity(columns.len());
        for col_res in &columns {
            net_delta += col_res.len_delta;
            covered_cols.push(col_res.col);
        }
        covered_cols.sort_unstable();
        for col_res in &columns {
            let col = col_res.col;
            for &(pi, mask) in &col_res.vacated_masks {
                cleared.or_page_mask(pi, col, mask);
            }
        }
        if had_cleared {
            for col_res in &columns {
                let col = col_res.col;
                for &(pi, mask) in &col_res.occupied_masks {
                    cleared.clear_page_mask(pi, col, mask);
                }
            }
        }

        if p_hi < DIRECT_PAGE_LIMIT {
            let needed = p_hi as usize + 1;
            if self.pages.len() < needed {
                self.pages.resize(needed, None);
            }
            let needed_w = (p_hi / 64) as usize + 1;
            if self.page_bits.len() < needed_w {
                self.page_bits.resize(needed_w, 0);
            }
        }

        let mut any_incoming_formula = false;
        for idx in 0..n_pages {
            let pi = p_lo + idx as u32;
            let mut max_active_col: Option<u32> = None;
            for col_res in &columns {
                if col_res.slabs[idx].is_some() {
                    let c = col_res.col;
                    max_active_col = Some(max_active_col.map_or(c, |m| m.max(c)));
                }
            }

            let has_untouched = self
                .page(pi)
                .is_some_and(|p| p.cols.has_any_outside_sorted(&covered_cols));

            if !has_untouched {
                let Some(last_col) = max_active_col else {
                    if self.page(pi).is_some() {
                        self.remove_page(pi);
                    }
                    continue;
                };
                let mut row_mask = [0u64; 4];
                let mut n_rows = 0u32;
                let mut may_have_formula = false;
                let mut may_have_qualified_formula = false;
                let cols = if last_col < DENSE_COL_LIMIT {
                    let mut slots = vec![None; last_col as usize + 1];
                    let mut nonempty = [0u64; 4];
                    for col_res in &mut columns {
                        if let Some(slab) = col_res.slabs[idx].take() {
                            let c = col_res.col as usize;
                            n_rows = n_rows.max(slab.cells.len() as u32);
                            row_mask[0] |= slab.row_mask[0];
                            row_mask[1] |= slab.row_mask[1];
                            row_mask[2] |= slab.row_mask[2];
                            row_mask[3] |= slab.row_mask[3];
                            nonempty[c / 64] |= 1u64 << (c % 64);
                            let slab_has_formula = col_res.has_formula
                                || matches!(slab.cells.as_ref(), ColSlab::Mixed(m) if m.has_formulas());
                            may_have_formula |= slab_has_formula;
                            any_incoming_formula |= slab_has_formula;
                            may_have_qualified_formula |= col_res.has_qual_formula;
                            slots[c] = Some(slab.cells);
                        }
                    }
                    PageCols::Dense { nonempty, slots }
                } else {
                    let mut pc = PageCols::default();
                    for col_res in &mut columns {
                        if let Some(slab) = col_res.slabs[idx].take() {
                            n_rows = n_rows.max(slab.cells.len() as u32);
                            row_mask[0] |= slab.row_mask[0];
                            row_mask[1] |= slab.row_mask[1];
                            row_mask[2] |= slab.row_mask[2];
                            row_mask[3] |= slab.row_mask[3];
                            let slab_has_formula = col_res.has_formula
                                || matches!(slab.cells.as_ref(), ColSlab::Mixed(m) if m.has_formulas());
                            may_have_formula |= slab_has_formula;
                            any_incoming_formula |= slab_has_formula;
                            may_have_qualified_formula |= col_res.has_qual_formula;
                            pc.set(col_res.col, slab.cells);
                        }
                    }
                    pc
                };
                self.insert_page_arc(
                    pi,
                    Arc::new(Page {
                        may_have_qualified_formula,
                        may_have_formula,
                        n_rows,
                        row_mask,
                        cols,
                    }),
                );
            } else {
                let page = self.page_mut_or_insert(pi);
                for col_res in &mut columns {
                    let col = col_res.col;
                    match col_res.slabs[idx].take() {
                        Some(slab) => {
                            let slab_has_formula = col_res.has_formula
                                || matches!(slab.cells.as_ref(), ColSlab::Mixed(m) if m.has_formulas());
                            page.cols.set(col, slab.cells);
                            page.may_have_formula |= slab_has_formula;
                            any_incoming_formula |= slab_has_formula;
                            page.may_have_qualified_formula |= col_res.has_qual_formula;
                        }
                        None => {
                            page.cols.remove(col);
                        }
                    }
                }
                page.rebuild_masks();
                if page.is_empty() {
                    self.remove_page(pi);
                }
            }
        }

        self.len = (self.len as isize + net_delta).max(0) as usize;
        self.bounds.take();
        if self.len == 0 {
            self.formula_count = OnceLock::from(0usize);
        } else if any_incoming_formula {
            self.formula_count.take();
        } else {
            self.invalidate_nonzero_formula_count();
        }
        self.bump_input_and_version();
    }

    /// Parallel columnar gather of rows `r1..=r2` across columns `c1..=c2` using `order`
    /// (`dst = r1 + i` receives source row `order[i]`), producing typed `ColSlab::Numbers` /
    /// `ColSlab::Values` / `ColSlab::Mixed` directly and translating formulas in parallel.
    pub(crate) fn gather_rows(
        &mut self,
        source: &Store,
        region: (u32, u32, u32, u32),
        order: &[u32],
        sheet_name: &str,
        cleared: &mut CellJournal,
    ) -> usize {
        let (r1, c1, r2, c2) = region;
        if r1 > r2 || c1 > c2 || order.is_empty() {
            return 0;
        }
        let p_lo = r1 / PAGE_ROWS;
        let p_hi = r2 / PAGE_ROWS;
        let n_pages = (p_hi - p_lo + 1) as usize;
        let cols: Vec<u32> = (c1..=c2)
            .filter(|&col| source.col_has_any_in(col, r1, r2) || self.col_has_any_in(col, r1, r2))
            .collect();
        if cols.is_empty() {
            return 0;
        }

        let track_cleared = !cleared.is_empty();
        let all_src_slabs: Vec<Vec<Option<&ColSlab>>> = cols
            .iter()
            .map(|&col| source.col_page_slices(col, p_lo, p_hi))
            .collect();
        let all_dst_slabs: Vec<Vec<Option<&ColSlab>>> = cols
            .iter()
            .map(|&col| self.col_page_slices(col, p_lo, p_hi))
            .collect();
        let col_has_formula_flags: Vec<bool> = (0..cols.len())
            .map(|ci| {
                all_src_slabs[ci]
                    .iter()
                    .any(|s| s.is_some_and(ColSlab::is_mixed))
                    || all_dst_slabs[ci]
                        .iter()
                        .any(|s| s.is_some_and(ColSlab::is_mixed))
            })
            .collect();
        let col_src_numbers_flags: Vec<bool> = (0..cols.len())
            .map(|ci| {
                !col_has_formula_flags[ci]
                    && all_src_slabs[ci]
                        .iter()
                        .all(|s| s.is_none_or(ColSlab::is_numbers))
            })
            .collect();

        struct BandResult {
            col_idx: usize,
            page_start: usize,
            slabs: Vec<Option<GatheredSlab>>,
            len_delta: isize,
            has_formula: bool,
            has_qual_formula: bool,
            vacated_masks: Vec<(u32, [u64; 4])>,
            occupied_masks: Vec<(u32, [u64; 4])>,
            changed_cells: usize,
        }

        let build_band = |col_idx: usize, page_start: usize, page_end: usize| -> BandResult {
            let src_slabs = &all_src_slabs[col_idx];
            let dst_old_slabs = &all_dst_slabs[col_idx];
            let col_has_formula = col_has_formula_flags[col_idx];
            let src_all_numbers = col_src_numbers_flags[col_idx];
            let mut fill_cache = col_has_formula.then(crate::refs::FillFormulas::default);
            let mut slabs: Vec<Option<GatheredSlab>> = Vec::with_capacity(page_end - page_start);
            let mut vacated_masks = Vec::new();
            let mut occupied_masks = Vec::new();
            let mut len_delta: isize = 0;
            let mut has_formula = false;
            let mut has_qual_formula = false;
            let mut changed_cells = 0usize;

            for page_idx in page_start..page_end {
                let pi = p_lo + page_idx as u32;
                let base = pi * PAGE_ROWS;
                let lo = r1.saturating_sub(base) as usize;
                let hi = (r2 - base).min(PAGE_ROWS - 1) as usize;
                let old_slab = dst_old_slabs[page_idx];
                let old_len = old_slab.map_or(0, ColSlab::len);
                let push_mode = lo == 0 && hi + 1 >= old_len;

                // Fast path 1: pure numeric column -> direct `ColSlab::Numbers` (8 B/cell, zero Cell/Value)
                if src_all_numbers && push_mode {
                    let mut vals = Vec::with_capacity(hi + 1);
                    let mut present = [0u64; 4];
                    let mut vac_mask = [0u64; 4];
                    let old_count = old_slab.map_or(0, ColSlab::occupied_count) as isize;
                    let mut new_count: isize = 0;
                    let old_ns = match old_slab {
                        Some(ColSlab::Numbers(ns)) => Some(ns),
                        _ => None,
                    };
                    let ord_base = (base - r1) as usize;
                    for r_off in 0..=hi {
                        let src_num = order
                            .get(ord_base + r_off)
                            .copied()
                            .filter(|&sr| sr != u32::MAX)
                            .and_then(|src_r| {
                                let sp = ((src_r / PAGE_ROWS) - p_lo) as usize;
                                let so = src_r % PAGE_ROWS;
                                match src_slabs[sp] {
                                    Some(ColSlab::Numbers(ns)) => ns.get(so),
                                    _ => None,
                                }
                            });
                        if let Some(n) = src_num {
                            let same = if let Some(ons) = old_ns {
                                ons.get(r_off as u32) == Some(n)
                            } else {
                                old_slab
                                    .and_then(|s| s.get_view(r_off as u32))
                                    .is_some_and(|v| v.as_f64() == Some(n) && !v.has_formula())
                            };
                            if !same {
                                changed_cells += 1;
                            }
                            new_count += 1;
                            present[r_off / 64] |= 1u64 << (r_off % 64);
                            vals.push(n);
                        } else {
                            let had_old = if let Some(ons) = old_ns {
                                ons.contains(r_off as u32)
                            } else {
                                old_slab.is_some_and(|s| s.contains(r_off as u32))
                            };
                            if had_old {
                                changed_cells += 1;
                                vac_mask[r_off / 64] |= 1u64 << (r_off % 64);
                            }
                            vals.push(0.0);
                        }
                    }
                    vals.truncate(highest_bit_plus_one(&present));
                    len_delta += new_count - old_count;
                    if vac_mask != [0; 4] {
                        vacated_masks.push((pi, vac_mask));
                    }
                    if track_cleared && present != [0; 4] {
                        occupied_masks.push((pi, present));
                    }
                    slabs.push((present != [0; 4]).then(|| GatheredSlab {
                        cells: Arc::new(ColSlab::Numbers(NumberSlab::from_parts(present, vals))),
                        row_mask: present,
                    }));
                    continue;
                }

                // Fast path 2: non-formula value column -> direct `ColSlab::Values` (Sparse / 1B DictText / Dense)
                if !col_has_formula && push_mode {
                    let mut out_vals = Vec::with_capacity(hi + 1);
                    let old_count = old_slab.map_or(0, ColSlab::occupied_count) as isize;
                    let mut new_count: isize = 0;
                    let mut row_mask = [0u64; 4];
                    let mut vac_mask = [0u64; 4];
                    let ord_base = (base - r1) as usize;
                    for r_off in 0..=hi {
                        let src_view = order
                            .get(ord_base + r_off)
                            .copied()
                            .filter(|&sr| sr != u32::MAX)
                            .and_then(|src_r| {
                                let sp = ((src_r / PAGE_ROWS) - p_lo) as usize;
                                let so = src_r % PAGE_ROWS;
                                src_slabs[sp].and_then(|s| s.get_view(so))
                            });
                        let old_view = old_slab.and_then(|s| s.get_view(r_off as u32));
                        if let Some(sv) = src_view {
                            let val = sv.value().into_owned();
                            let differs = match old_view {
                                Some(ov) => ov.value().as_ref() != &val,
                                None => true,
                            };
                            if differs {
                                changed_cells += 1;
                            }
                            new_count += 1;
                            row_mask[r_off / 64] |= 1u64 << (r_off % 64);
                            out_vals.push(val);
                        } else {
                            if old_view.is_some() {
                                changed_cells += 1;
                                vac_mask[r_off / 64] |= 1u64 << (r_off % 64);
                            }
                            out_vals.push(Value::Empty);
                        }
                    }
                    while out_vals.last().is_some_and(Value::is_empty) {
                        out_vals.pop();
                    }
                    len_delta += new_count - old_count;
                    if vac_mask != [0; 4] {
                        vacated_masks.push((pi, vac_mask));
                    }
                    if track_cleared && row_mask != [0; 4] {
                        occupied_masks.push((pi, row_mask));
                    }
                    slabs.push((!out_vals.is_empty()).then(|| {
                        let mut s = ColSlab::Values(ValueSlab::from_vec(out_vals));
                        s.try_demote();
                        GatheredSlab {
                            cells: Arc::new(s),
                            row_mask,
                        }
                    }));
                    continue;
                }

                // Fast path 3: partial page on non-formula column -> preserve Numbers or Values!
                if !col_has_formula {
                    let old_count = old_slab.map_or(0, ColSlab::occupied_count) as isize;
                    let target_len = old_len.max(hi + 1);
                    let keep_numbers = src_all_numbers
                        && old_slab.is_none_or(ColSlab::is_numbers);
                    if keep_numbers {
                        let mut vals = vec![0.0; target_len];
                        let mut present = [0u64; 4];
                        let mut new_count: isize = 0;
                        if let Some(ColSlab::Numbers(ons)) = old_slab {
                            for r in 0..lo.min(ons.values.len()) {
                                if ons.contains(r as u32) {
                                    vals[r] = ons.values[r];
                                    present[r / 64] |= 1u64 << (r % 64);
                                    new_count += 1;
                                }
                            }
                            for r in (hi + 1)..ons.values.len() {
                                if ons.contains(r as u32) {
                                    vals[r] = ons.values[r];
                                    present[r / 64] |= 1u64 << (r % 64);
                                    new_count += 1;
                                }
                            }
                        }
                        let mut vac_mask = [0u64; 4];
                        let mut occ_mask = [0u64; 4];
                        let ord_base = (base + lo as u32 - r1) as usize;
                        for i in 0..=(hi - lo) {
                            let r_off = lo + i;
                            let src_num = order
                                .get(ord_base + i)
                                .copied()
                                .filter(|&sr| sr != u32::MAX)
                                .and_then(|src_r| {
                                    let sp = ((src_r / PAGE_ROWS) - p_lo) as usize;
                                    let so = src_r % PAGE_ROWS;
                                    match src_slabs[sp] {
                                        Some(ColSlab::Numbers(ns)) => ns.get(so),
                                        _ => None,
                                    }
                                });
                            let old_num = match old_slab {
                                Some(ColSlab::Numbers(ons)) => ons.get(r_off as u32),
                                _ => None,
                            };
                            if let Some(n) = src_num {
                                if old_num != Some(n) {
                                    changed_cells += 1;
                                }
                                new_count += 1;
                                present[r_off / 64] |= 1u64 << (r_off % 64);
                                if track_cleared {
                                    occ_mask[r_off / 64] |= 1u64 << (r_off % 64);
                                }
                                vals[r_off] = n;
                            } else if old_num.is_some() {
                                changed_cells += 1;
                                vac_mask[r_off / 64] |= 1u64 << (r_off % 64);
                            }
                        }
                        vals.truncate(highest_bit_plus_one(&present));
                        len_delta += new_count - old_count;
                        if vac_mask != [0; 4] {
                            vacated_masks.push((pi, vac_mask));
                        }
                        if track_cleared && occ_mask != [0; 4] {
                            occupied_masks.push((pi, occ_mask));
                        }
                        slabs.push((present != [0; 4]).then(|| GatheredSlab {
                            cells: Arc::new(ColSlab::Numbers(NumberSlab::from_parts(present, vals))),
                            row_mask: present,
                        }));
                    } else {
                        let mut out_vals = vec![Value::Empty; target_len];
                        let mut new_count: isize = 0;
                        let mut row_mask = [0u64; 4];
                        if let Some(os) = old_slab {
                            for r in 0..lo.min(old_len) {
                                if let Some(v) = os.get_view(r as u32) {
                                    out_vals[r] = v.value().into_owned();
                                    row_mask[r / 64] |= 1u64 << (r % 64);
                                    new_count += 1;
                                }
                            }
                            for r in (hi + 1)..old_len {
                                if let Some(v) = os.get_view(r as u32) {
                                    out_vals[r] = v.value().into_owned();
                                    row_mask[r / 64] |= 1u64 << (r % 64);
                                    new_count += 1;
                                }
                            }
                        }
                        let mut vac_mask = [0u64; 4];
                        let mut occ_mask = [0u64; 4];
                        let ord_base = (base + lo as u32 - r1) as usize;
                        for i in 0..=(hi - lo) {
                            let r_off = lo + i;
                            let src_view = order
                                .get(ord_base + i)
                                .copied()
                                .filter(|&sr| sr != u32::MAX)
                                .and_then(|src_r| {
                                    let sp = ((src_r / PAGE_ROWS) - p_lo) as usize;
                                    let so = src_r % PAGE_ROWS;
                                    src_slabs[sp].and_then(|s| s.get_view(so))
                                });
                            let old_view = old_slab.and_then(|s| s.get_view(r_off as u32));
                            if let Some(sv) = src_view {
                                let val = sv.value().into_owned();
                                if old_view.is_none_or(|ov| ov.value().as_ref() != &val) {
                                    changed_cells += 1;
                                }
                                new_count += 1;
                                row_mask[r_off / 64] |= 1u64 << (r_off % 64);
                                if track_cleared {
                                    occ_mask[r_off / 64] |= 1u64 << (r_off % 64);
                                }
                                out_vals[r_off] = val;
                            } else if old_view.is_some() {
                                changed_cells += 1;
                                vac_mask[r_off / 64] |= 1u64 << (r_off % 64);
                            }
                        }
                        while out_vals.last().is_some_and(Value::is_empty) {
                            out_vals.pop();
                        }
                        len_delta += new_count - old_count;
                        if vac_mask != [0; 4] {
                            vacated_masks.push((pi, vac_mask));
                        }
                        if track_cleared && occ_mask != [0; 4] {
                            occupied_masks.push((pi, occ_mask));
                        }
                        slabs.push((!out_vals.is_empty()).then(|| {
                            let mut s = ColSlab::Values(ValueSlab::from_vec(out_vals));
                            s.try_demote();
                            GatheredSlab {
                                cells: Arc::new(s),
                                row_mask,
                            }
                        }));
                    }
                    continue;
                }

                // General formula-bearing column path -> `ColSlab::Mixed` (auto-demoting if formula-free)
                let old_count = old_slab.map_or(0, ColSlab::occupied_count) as isize;
                let target_len = old_len.max(hi + 1);
                let mut out_vec: Vec<Cell>;
                let mut new_count: isize = 0;
                let mut row_mask = [0u64; 4];
                if push_mode {
                    out_vec = Vec::with_capacity(target_len);
                } else {
                    out_vec = vec![Cell::default(); target_len];
                    if let Some(os) = old_slab {
                        for r in 0..lo.min(old_len) {
                            if let Some(v) = os.get_view(r as u32) {
                                if let Some(f) = v.formula() {
                                    has_formula = true;
                                    if f.contains('!') {
                                        has_qual_formula = true;
                                    }
                                }
                                new_count += 1;
                                row_mask[r / 64] |= 1u64 << (r % 64);
                                out_vec[r] = v.to_cell();
                            }
                        }
                        for r in (hi + 1)..old_len {
                            if let Some(v) = os.get_view(r as u32) {
                                if let Some(f) = v.formula() {
                                    has_formula = true;
                                    if f.contains('!') {
                                        has_qual_formula = true;
                                    }
                                }
                                new_count += 1;
                                row_mask[r / 64] |= 1u64 << (r % 64);
                                out_vec[r] = v.to_cell();
                            }
                        }
                    }
                }

                let mut vac_mask = [0u64; 4];
                let mut occ_mask = [0u64; 4];
                let ord_base = (base + lo as u32 - r1) as usize;
                for i in 0..=(hi - lo) {
                    let r_off = lo + i;
                    let dst_r = base + r_off as u32;
                    let src_pair = order
                        .get(ord_base + i)
                        .copied()
                        .filter(|&sr| sr != u32::MAX)
                        .and_then(|src_r| {
                            let sp = ((src_r / PAGE_ROWS) - p_lo) as usize;
                            let so = src_r % PAGE_ROWS;
                            src_slabs[sp].and_then(|s| s.get_view(so)).map(|v| (src_r, v))
                        });
                    let old_view = old_slab.and_then(|s| s.get_view(r_off as u32));
                    if let Some((src_r, sv)) = src_pair {
                        let mut cell = sv.to_cell();
                        if dst_r != src_r
                            && let Some(f) = cell.formula.as_deref()
                        {
                            let dr = i64::from(dst_r) - i64::from(src_r);
                            let nf: Arc<str> = if !f.contains('!') {
                                fill_cache
                                    .as_mut()
                                    .expect("fill_cache initialized when col_has_formula")
                                    .translate(f, dr, 0)
                                    .into()
                            } else {
                                crate::refs::translate(f, dr, 0, sheet_name).into()
                            };
                            cell.formula = Some(nf);
                        }
                        if old_view.is_none_or(|ov| !ov.eq_cell(&cell)) {
                            changed_cells += 1;
                        }
                        if let Some(f) = cell.formula.as_deref() {
                            has_formula = true;
                            if f.contains('!') {
                                has_qual_formula = true;
                            }
                        }
                        new_count += 1;
                        row_mask[r_off / 64] |= 1u64 << (r_off % 64);
                        if track_cleared {
                            occ_mask[r_off / 64] |= 1u64 << (r_off % 64);
                        }
                        if push_mode {
                            out_vec.push(cell);
                        } else {
                            out_vec[r_off] = cell;
                        }
                    } else {
                        if old_view.is_some() {
                            changed_cells += 1;
                            vac_mask[r_off / 64] |= 1u64 << (r_off % 64);
                        }
                        if push_mode {
                            out_vec.push(Cell::default());
                        }
                    }
                }

                while out_vec.last().is_some_and(Cell::is_blank) {
                    out_vec.pop();
                }
                len_delta += new_count - old_count;
                if vac_mask != [0; 4] {
                    vacated_masks.push((pi, vac_mask));
                }
                if track_cleared && occ_mask != [0; 4] {
                    occupied_masks.push((pi, occ_mask));
                }
                slabs.push((!out_vec.is_empty()).then(|| {
                    let mut s = ColSlab::Mixed(MixedSlab::from_vec(out_vec));
                    s.try_demote();
                    GatheredSlab {
                        cells: Arc::new(s),
                        row_mask,
                    }
                }));
            }

            BandResult {
                col_idx,
                page_start,
                slabs,
                len_delta,
                has_formula,
                has_qual_formula,
                vacated_masks,
                occupied_masks,
                changed_cells,
            }
        };

        let area = u64::from(r2 - r1 + 1) * cols.len() as u64;
        let (gathered, total_changed): (Vec<GatheredColumn>, usize) = if area >= 16_384 {
            let avail = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
                .min(16);
            let bands = if n_pages >= 64 {
                (n_pages / 64).clamp(1, 8)
            } else {
                1
            };
            let band_pages = n_pages.div_ceil(bands);
            let mut tasks: Vec<(usize, usize, usize)> = Vec::with_capacity(cols.len() * bands);
            for col_idx in 0..cols.len() {
                let mut ps = 0;
                while ps < n_pages {
                    let pe = (ps + band_pages).min(n_pages);
                    tasks.push((col_idx, ps, pe));
                    ps = pe;
                }
            }
            let n_threads = avail.min(tasks.len());
            let next_task = std::sync::atomic::AtomicUsize::new(0);
            let mut per_col: Vec<Vec<BandResult>> = (0..cols.len()).map(|_| Vec::new()).collect();
            let mut sum_changed = 0usize;
            let collected: std::sync::Mutex<Vec<Vec<BandResult>>> =
                std::sync::Mutex::new(Vec::with_capacity(n_threads));
            crate::formula::pool::run_parallel(n_threads, |_| {
                let mut local = Vec::new();
                loop {
                    let t = next_task.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if t >= tasks.len() {
                        break;
                    }
                    let (ci, ps, pe) = tasks[t];
                    local.push(build_band(ci, ps, pe));
                }
                if !local.is_empty() {
                    collected.lock().unwrap().push(local);
                }
            });
            for local in collected.into_inner().unwrap() {
                for br in local {
                    sum_changed += br.changed_cells;
                    per_col[br.col_idx].push(br);
                }
            }
            let mut all_cols = Vec::with_capacity(cols.len());
            for (col_idx, mut bands_res) in per_col.into_iter().enumerate() {
                bands_res.sort_unstable_by_key(|b| b.page_start);
                let mut slabs = Vec::with_capacity(n_pages);
                let mut len_delta = 0isize;
                let mut has_formula = false;
                let mut has_qual_formula = false;
                let mut vacated_masks = Vec::new();
                let mut occupied_masks = Vec::new();
                for br in bands_res {
                    slabs.extend(br.slabs);
                    len_delta += br.len_delta;
                    has_formula |= br.has_formula;
                    has_qual_formula |= br.has_qual_formula;
                    vacated_masks.extend(br.vacated_masks);
                    occupied_masks.extend(br.occupied_masks);
                }
                all_cols.push(GatheredColumn {
                    col: cols[col_idx],
                    slabs,
                    len_delta,
                    has_formula,
                    has_qual_formula,
                    vacated_masks,
                    occupied_masks,
                });
            }
            (all_cols, sum_changed)
        } else {
            let mut all_cols = Vec::with_capacity(cols.len());
            let mut sum_changed = 0usize;
            for col_idx in 0..cols.len() {
                let br = build_band(col_idx, 0, n_pages);
                sum_changed += br.changed_cells;
                all_cols.push(GatheredColumn {
                    col: cols[col_idx],
                    slabs: br.slabs,
                    len_delta: br.len_delta,
                    has_formula: br.has_formula,
                    has_qual_formula: br.has_qual_formula,
                    vacated_masks: br.vacated_masks,
                    occupied_masks: br.occupied_masks,
                });
            }
            (all_cols, sum_changed)
        };

        self.install_gathered_columns(p_lo, p_hi, gathered, cleared);
        total_changed
    }

    pub fn unique_payload_bytes(&self) -> usize {
        let mut seen_pages = std::collections::HashSet::new();
        let mut seen_slabs = std::collections::HashSet::new();
        let mut bytes = self.pages.capacity() * std::mem::size_of::<Option<Arc<Page>>>()
            + self.page_bits.capacity() * std::mem::size_of::<u64>();
        for (_, page) in self.iter_pages() {
            if seen_pages.insert(Arc::as_ptr(page) as usize) {
                bytes += std::mem::size_of::<Page>() + page.cols.payload_bytes();
                for (_, slab) in page.cols.iter_entries() {
                    if seen_slabs.insert(Arc::as_ptr(slab) as usize) {
                        bytes += slab.payload_bytes();
                    }
                }
            }
        }
        bytes
    }

    fn invalidate_boundary(cache: &mut OnceLock<Option<(u32, u32, u32, u32)>>, r: u32, c: u32) {
        if cache
            .get()
            .copied()
            .flatten()
            .is_some_and(|(r1, c1, r2, c2)| r == r1 || r == r2 || c == c1 || c == c2)
        {
            cache.take();
        }
    }

    pub fn used_bounds(&self) -> Option<(u32, u32, u32, u32)> {
        if self.len == 0 {
            return None;
        }
        *self.bounds.get_or_init(|| {
            let mut min_r = u32::MAX;
            let mut min_c = u32::MAX;
            let mut max_r = 0u32;
            let mut max_c = 0u32;
            let mut found = false;
            for (pi, page) in self.iter_pages() {
                let base = pi * PAGE_ROWS;
                for (c, slab) in page.cols.iter_entries() {
                    if let Some((first_i, last_i)) = slab.first_last_occupied() {
                        min_r = min_r.min(base + first_i);
                        max_r = max_r.max(base + last_i);
                        min_c = min_c.min(c);
                        max_c = max_c.max(c);
                        found = true;
                    }
                }
            }
            found.then_some((min_r, min_c, max_r, max_c))
        })
    }

    /// 实际占用的字节数（调试用）
    pub fn allocated_bytes(&self) -> usize {
        let mut n = self.pages.capacity() * std::mem::size_of::<Option<Arc<Page>>>()
            + self.page_bits.capacity() * std::mem::size_of::<u64>();
        for (_, page) in self.iter_pages() {
            n += std::mem::size_of::<Page>() + page.cols.payload_bytes();
            for (_, col) in page.cols.iter_entries() {
                n += col.payload_bytes();
            }
        }
        n
    }

    /// 稀疏保护：某页实际使用的格子占比过低时报告出来（调参用）
    pub fn dense_stats(&self) -> (usize, usize) {
        let used = self.len();
        let alloc: usize = self
            .iter_pages()
            .map(|(_, p)| p.cols.iter_entries().map(|(_, c)| c.len()).sum::<usize>())
            .sum();
        (used, alloc)
    }

    /// Install pre-built 256-row `Page`s produced by parallel loader workers in O(pages).
    /// Pages absent from `self` are moved in as `Arc<Page>` in O(1); overlapping pages
    /// (from mid-page chunk splits or out-of-order rows) are merged with incoming-wins semantics.
    /// Maintains exact `len`, `formula_count` (preserving `Some(0)` on formula-free sheets and
    /// caching exact counts on formula sheets), and `bounds`. Returns `true` if any formula
    /// cell was installed or replaced.
    pub(crate) fn install_loaded_pages(&mut self, pages: Vec<LoadedPage>) -> bool {
        if pages.is_empty() {
            return false;
        }
        self.finish_cell_edit();
        if let Some(max_direct) = pages
            .iter()
            .map(|lp| lp.page_idx)
            .filter(|&pi| pi < DIRECT_PAGE_LIMIT)
            .max()
        {
            let needed = max_direct as usize + 1;
            if self.pages.len() < needed {
                self.pages.resize(needed, None);
            }
            let needed_w = (max_direct / 64) as usize + 1;
            if self.page_bits.len() < needed_w {
                self.page_bits.resize(needed_w, 0);
            }
        }

        let was_empty = self.len == 0;
        let mut any_formula = false;
        let mut any_written = false;
        let mut batch_bounds: Option<(u32, u32, u32, u32)> = None;

        for LoadedPage {
            page_idx: pi,
            page,
            cell_count,
            formula_count,
            bounds,
        } in pages
        {
            if cell_count == 0 || page.is_empty() {
                continue;
            }
            any_written = true;
            batch_bounds = Some(match batch_bounds {
                Some((r1, c1, r2, c2)) => (
                    r1.min(bounds.0),
                    c1.min(bounds.1),
                    r2.max(bounds.2),
                    c2.max(bounds.3),
                ),
                None => bounds,
            });
            if self.page(pi).is_none() {
                self.insert_page_arc(pi, page);
                self.len += cell_count;
                if formula_count > 0 {
                    any_formula = true;
                    if let Some(fc) = self.formula_count.get_mut() {
                        *fc += formula_count;
                    }
                }
            } else {
                let existing = self.page_mut_existing(pi).unwrap();
                let mut added_cells = 0usize;
                let mut formula_delta: isize = 0;
                for (col, incoming_slab) in page.cols.iter_entries() {
                    if !existing.cols.has_col(col) {
                        let rm = incoming_slab.row_mask();
                        for w in 0..4 {
                            existing.row_mask[w] |= rm[w];
                        }
                        existing.n_rows = existing.n_rows.max(highest_bit_plus_one(&rm) as u32);
                        added_cells += incoming_slab.occupied_count();
                        if let ColSlab::Mixed(m) = incoming_slab.as_ref() {
                            let fcnt = m.formula_count();
                            if fcnt > 0 {
                                formula_delta += fcnt as isize;
                                any_formula = true;
                                existing.may_have_formula = true;
                                existing.may_have_qualified_formula |=
                                    page.may_have_qualified_formula;
                            }
                        }
                        existing.cols.set(col, Arc::clone(incoming_slab));
                    } else if let ColSlab::Numbers(src_ns) = incoming_slab.as_ref()
                        && existing
                            .cols
                            .get(col)
                            .is_some_and(|s| matches!(s.as_ref(), ColSlab::Numbers(_)))
                    {
                        let dst_slot = existing.cols.get_mut(col).unwrap();
                        let ColSlab::Numbers(dst_ns) = Arc::make_mut(dst_slot) else {
                            unreachable!()
                        };
                        let max_src_len = src_ns.values.len();
                        if dst_ns.values.len() < max_src_len {
                            dst_ns.values.resize(max_src_len, 0.0);
                        }
                        dst_ns.agg_cache.take();
                        for w in 0..4 {
                            let mut bits = src_ns.present[w];
                            if bits == 0 {
                                continue;
                            }
                            let new_bits = bits & !dst_ns.present[w];
                            added_cells += new_bits.count_ones() as usize;
                            dst_ns.present[w] |= bits;
                            existing.row_mask[w] |= bits;
                            while bits != 0 {
                                let tz = bits.trailing_zeros() as usize;
                                bits &= bits - 1;
                                let ro = w * 64 + tz;
                                dst_ns.values[ro] = src_ns.values[ro];
                            }
                        }
                        existing.n_rows = existing.n_rows.max(max_src_len as u32);
                    } else {
                        let rm = incoming_slab.row_mask();
                        for w in 0..4 {
                            let mut bits = rm[w];
                            while bits != 0 {
                                let tz = bits.trailing_zeros();
                                bits &= bits - 1;
                                let ro = w as u32 * 64 + tz;
                                if let Some(view) = incoming_slab.get_view(ro) {
                                    let cell = view.to_cell();
                                    let new_f = cell.formula.is_some();
                                    let new_q = new_f
                                        && cell.formula.as_deref().is_some_and(|f| f.contains('!'));
                                    if new_f {
                                        existing.may_have_formula = true;
                                        existing.may_have_qualified_formula |= new_q;
                                        any_formula = true;
                                    }
                                    let (existed, old_f) = existing.set(ro, col, cell);
                                    if !existed {
                                        added_cells += 1;
                                    }
                                    if new_f != old_f {
                                        any_formula = true;
                                        if new_f {
                                            formula_delta += 1;
                                        } else {
                                            formula_delta -= 1;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                self.len += added_cells;
                if formula_delta != 0
                    && let Some(fc) = self.formula_count.get_mut()
                {
                    *fc = (*fc as isize + formula_delta).max(0) as usize;
                }
            }
        }

        if any_written {
            if let Some(bb) = batch_bounds {
                if was_empty {
                    self.bounds = OnceLock::from(Some(bb));
                } else if let Some(cur) = self.bounds.get_mut() {
                    *cur = Some(match *cur {
                        Some((r1, c1, r2, c2)) => (
                            r1.min(bb.0),
                            c1.min(bb.1),
                            r2.max(bb.2),
                            c2.max(bb.3),
                        ),
                        None => bb,
                    });
                }
            }
            self.bump_input_and_version();
        }
        any_formula
    }
}

/// A pre-built, self-contained 256-row data page produced by a parallel loader worker
/// (e.g., `xlsx_read_stream`), ready for O(1) installation into `Store`.
pub(crate) struct LoadedPage {
    pub(crate) page_idx: u32,
    pub(crate) page: Arc<Page>,
    pub(crate) cell_count: usize,
    pub(crate) formula_count: usize,
    /// Exact `(min_r, min_c, max_r, max_c)` in sheet coordinates.
    pub(crate) bounds: (u32, u32, u32, u32),
}

struct ActivePage {
    pi: u32,
    may_have_formula: bool,
    may_have_qualified_formula: bool,
    n_rows: u32,
    row_mask: [u64; 4],
    dense_nonempty: [u64; 4],
    dense_cols: Vec<Option<ColSlab>>,
    far_cols: Option<BTreeMap<u32, ColSlab>>,
    cell_count: usize,
    formula_count: usize,
    min_r_off: u32,
    max_r_off: u32,
    min_col: u32,
    max_col: u32,
    hint_rows: usize,
}

impl ActivePage {
    #[inline]
    fn new(pi: u32, hint_rows: usize) -> Self {
        Self {
            pi,
            may_have_formula: false,
            may_have_qualified_formula: false,
            n_rows: 0,
            row_mask: [0; 4],
            dense_nonempty: [0; 4],
            dense_cols: Vec::new(),
            far_cols: None,
            cell_count: 0,
            formula_count: 0,
            min_r_off: PAGE_ROWS,
            max_r_off: 0,
            min_col: u32::MAX,
            max_col: 0,
            hint_rows,
        }
    }

    #[inline]
    fn new_slab_with_cell(ro: u32, cell: Cell, hint_rows: usize) -> ColSlab {
        if cell.formula.is_none() {
            if let Value::Number(n) = cell.value {
                let mut ns = NumberSlab::from_parts([0; 4], Vec::with_capacity(hint_rows));
                ns.set(ro, n);
                ColSlab::Numbers(ns)
            } else {
                let mut vs = ValueSlab::default();
                vs.set(ro, cell.value);
                ColSlab::Values(vs)
            }
        } else {
            let mut ms = MixedSlab::default();
            ms.set(ro, cell);
            ColSlab::Mixed(ms)
        }
    }

    #[inline]
    fn set(&mut self, ro: u32, col: u32, cell: Cell) {
        debug_assert!(!cell.is_blank() && ro < PAGE_ROWS);
        let new_has_formula = cell.formula.is_some();
        let new_has_qual =
            new_has_formula && cell.formula.as_deref().is_some_and(|f| f.contains('!'));
        self.row_mask[(ro / 64) as usize] |= 1u64 << (ro % 64);
        if ro >= self.n_rows {
            self.n_rows = ro + 1;
        }
        if ro < self.min_r_off {
            self.min_r_off = ro;
        }
        if ro > self.max_r_off {
            self.max_r_off = ro;
        }
        if col < self.min_col {
            self.min_col = col;
        }
        if col > self.max_col {
            self.max_col = col;
        }
        let hint = self.hint_rows;
        let (existed, old_has_formula) = if col < DENSE_COL_LIMIT {
            let idx = col as usize;
            if self.dense_cols.len() <= idx {
                self.dense_cols.resize_with(idx + 1, || None);
            }
            self.dense_nonempty[idx / 64] |= 1u64 << (idx % 64);
            match &mut self.dense_cols[idx] {
                Some(slab) => slab.set(ro, cell),
                slot => {
                    *slot = Some(Self::new_slab_with_cell(ro, cell, hint));
                    (false, false)
                }
            }
        } else {
            let map = self.far_cols.get_or_insert_with(BTreeMap::new);
            match map.get_mut(&col) {
                Some(slab) => slab.set(ro, cell),
                None => {
                    map.insert(col, Self::new_slab_with_cell(ro, cell, hint));
                    (false, false)
                }
            }
        };
        if !existed {
            self.cell_count += 1;
        }
        if new_has_formula {
            self.may_have_formula = true;
            self.may_have_qualified_formula |= new_has_qual;
            if !old_has_formula {
                self.formula_count += 1;
            }
        } else if old_has_formula {
            self.formula_count = self.formula_count.saturating_sub(1);
        }
    }

    #[inline]
    fn shrink_slab(slab: &mut ColSlab) {
        match slab {
            ColSlab::Numbers(ns) => {
                if ns.values.len() * 2 < ns.values.capacity() && ns.values.capacity() > 64 {
                    ns.values.shrink_to_fit();
                }
            }
            ColSlab::Values(vs) => {
                if let ValueSlabRepr::Dict { codes, dict } = &mut vs.repr {
                    if codes.len() * 2 < codes.capacity() && codes.capacity() > 64 {
                        codes.shrink_to_fit();
                    }
                    if dict.len() < dict.capacity() {
                        dict.shrink_to_fit();
                    }
                }
            }
            ColSlab::Mixed(_) => {}
        }
    }

    fn finish(mut self) -> Option<LoadedPage> {
        if self.cell_count == 0 {
            return None;
        }
        if self.formula_count == 0 {
            self.may_have_formula = false;
            self.may_have_qualified_formula = false;
        }
        let cols = if let Some(far) = self.far_cols {
            let mut pc = PageCols::default();
            for (c, slab_opt) in self.dense_cols.into_iter().enumerate() {
                if let Some(mut slab) = slab_opt {
                    Self::shrink_slab(&mut slab);
                    pc.set(c as u32, Arc::new(slab));
                }
            }
            for (c, mut slab) in far {
                Self::shrink_slab(&mut slab);
                pc.set(c, Arc::new(slab));
            }
            pc
        } else {
            let mut slots = Vec::with_capacity(self.dense_cols.len());
            for slab_opt in self.dense_cols {
                if let Some(mut slab) = slab_opt {
                    Self::shrink_slab(&mut slab);
                    slots.push(Some(Arc::new(slab)));
                } else {
                    slots.push(None);
                }
            }
            PageCols::Dense {
                nonempty: self.dense_nonempty,
                slots,
            }
        };
        let base = self.pi * PAGE_ROWS;
        Some(LoadedPage {
            page_idx: self.pi,
            page: Arc::new(Page {
                may_have_qualified_formula: self.may_have_qualified_formula,
                may_have_formula: self.may_have_formula,
                n_rows: self.n_rows,
                row_mask: self.row_mask,
                cols,
            }),
            cell_count: self.cell_count,
            formula_count: self.formula_count,
            bounds: (
                base + self.min_r_off,
                self.min_col,
                base + self.max_r_off,
                self.max_col,
            ),
        })
    }
}

/// Worker-local builder that constructs finished 256-row columnar `LoadedPage`s directly
/// in document order without intermediate sorting or `Arc::make_mut` churn.
pub(crate) struct LoadedPagesBuilder {
    hint_rows: usize,
    current: Option<ActivePage>,
    others: BTreeMap<u32, ActivePage>,
}

impl LoadedPagesBuilder {
    #[inline]
    pub(crate) fn new(hint_rows: usize) -> Self {
        Self {
            hint_rows: hint_rows.min(PAGE_ROWS as usize),
            current: None,
            others: BTreeMap::new(),
        }
    }

    #[inline]
    pub(crate) fn set(&mut self, r: u32, c: u32, cell: Cell) {
        if cell.is_blank() || r >= crate::sync::MAX_ROWS || c >= crate::sync::MAX_COLS {
            return;
        }
        let pi = r / PAGE_ROWS;
        let ro = r % PAGE_ROWS;
        let active = match &mut self.current {
            Some(cur) if cur.pi == pi => cur,
            slot => {
                if let Some(prev) = slot.take() {
                    self.others.insert(prev.pi, prev);
                }
                let hint = self.hint_rows;
                let next = self
                    .others
                    .remove(&pi)
                    .unwrap_or_else(|| ActivePage::new(pi, hint));
                slot.insert(next)
            }
        };
        active.set(ro, c, cell);
    }

    pub(crate) fn finish(mut self) -> Vec<LoadedPage> {
        if let Some(cur) = self.current.take() {
            self.others.insert(cur.pi, cur);
        }
        let mut out = Vec::with_capacity(self.others.len());
        for (_, page) in self.others {
            if let Some(lp) = page.finish() {
                out.push(lp);
            }
        }
        out
    }
}

#[inline]
fn rect_cell_count(r1: u32, c1: u32, r2: u32, c2: u32) -> usize {
    let rows = u64::from(r2 - r1) + 1;
    let cols = u64::from(c2 - c1) + 1;
    usize::try_from(rows.saturating_mul(cols)).unwrap_or(usize::MAX)
}

#[inline]
fn push_col_run(
    out: &mut Vec<(u32, u32, u32, u32)>,
    count: &mut usize,
    col: u32,
    r1: u32,
    r2: u32,
) {
    if r1 > r2 {
        return;
    }
    *count = count.saturating_add(rect_cell_count(r1, col, r2, col));
    if let Some(last) = out.last_mut()
        && last.1 == col
        && last.3 == col
        && last.2.checked_add(1) == Some(r1)
    {
        last.2 = r2;
    } else {
        out.push((r1, col, r2, col));
    }
}

fn emit_col_mask_runs(
    base: u32,
    mask: [u64; 4],
    col: u32,
    out: &mut Vec<(u32, u32, u32, u32)>,
    count: &mut usize,
) {
    for (w, mut word) in mask.into_iter().enumerate() {
        if word == 0 {
            continue;
        }
        let w_base = base + (w as u32) * 64;
        if word == u64::MAX {
            push_col_run(out, count, col, w_base, w_base + 63);
            continue;
        }
        let mut bit = 0u32;
        while word != 0 {
            let skip = word.trailing_zeros();
            bit += skip;
            word >>= skip;
            let run = word.trailing_ones();
            push_col_run(out, count, col, w_base + bit, w_base + bit + run - 1);
            if run == 64 {
                break;
            }
            bit += run;
            word >>= run;
        }
    }
}

fn emit_col_gap(
    gap_lo: u32,
    gap_hi: u32,
    col: u32,
    blocked_merges: &[(u32, u32)],
    m_idx: &mut usize,
    out: &mut Vec<(u32, u32, u32, u32)>,
    count: &mut usize,
) {
    if gap_lo > gap_hi {
        return;
    }
    while *m_idx < blocked_merges.len() && blocked_merges[*m_idx].1 < gap_lo {
        *m_idx += 1;
    }
    let mut cur = gap_lo;
    let mut idx = *m_idx;
    while idx < blocked_merges.len() {
        let (mlo, mhi) = blocked_merges[idx];
        if mlo > gap_hi {
            break;
        }
        if cur < mlo {
            push_col_run(out, count, col, cur, mlo - 1);
        }
        let Some(next) = mhi.checked_add(1) else {
            *m_idx = idx;
            return;
        };
        cur = cur.max(next);
        if mhi <= gap_hi {
            idx += 1;
            *m_idx = idx;
        } else {
            break;
        }
        if cur > gap_hi {
            return;
        }
    }
    if cur <= gap_hi {
        push_col_run(out, count, col, cur, gap_hi);
    }
}

fn collect_col_merge_blocked_rows(
    r1: u32,
    r2: u32,
    col: u32,
    merges: &crate::merges::Merges,
) -> Vec<(u32, u32)> {
    if !merges.any_overlapping_rect(r1, col, r2, col) {
        return Vec::new();
    }
    let overlaps = merges.overlapping_rect(r1, col, r2, col);
    let mut raw: Vec<(u32, u32)> = Vec::with_capacity(overlaps.len());
    for &(mr1, mc1, mr2, _) in &overlaps {
        if col != mc1 {
            raw.push((mr1.max(r1), mr2.min(r2)));
        } else if mr1 < mr2 {
            let lo = (mr1 + 1).max(r1);
            let hi = mr2.min(r2);
            if lo <= hi {
                raw.push((lo, hi));
            }
        }
    }
    // Malformed overlapping imported merges: preserve winning-anchor precedence of `merges.at`.
    if overlaps.len() > 1 && !crate::merges::are_disjoint(&overlaps) {
        for &m in &overlaps {
            let (mr1, mc1, _, _) = m;
            if mc1 == col && mr1 >= r1 && mr1 <= r2 && merges.at(mr1, col) == Some(m) {
                let mut punched = Vec::with_capacity(raw.len() + 1);
                for (blo, bhi) in raw {
                    if blo <= mr1 && mr1 <= bhi {
                        if blo < mr1 {
                            punched.push((blo, mr1 - 1));
                        }
                        if mr1 < bhi {
                            punched.push((mr1 + 1, bhi));
                        }
                    } else {
                        punched.push((blo, bhi));
                    }
                }
                raw = punched;
            }
        }
    }
    if raw.is_empty() {
        return raw;
    }
    raw.sort_unstable();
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
    merged
}

fn collect_rect_merge_blocked(
    r1: u32,
    c1: u32,
    r2: u32,
    c2: u32,
    merges: &crate::merges::Merges,
) -> Vec<(u32, u32, u32, u32)> {
    if !merges.any_overlapping_rect(r1, c1, r2, c2) {
        return Vec::new();
    }
    let overlaps = merges.overlapping_rect(r1, c1, r2, c2);
    let mut blocked: Vec<(u32, u32, u32, u32)> = Vec::with_capacity(overlaps.len().saturating_mul(2));
    for &(mr1, mc1, mr2, mc2) in &overlaps {
        let ir1 = mr1.max(r1);
        let ic1 = mc1.max(c1);
        let ir2 = mr2.min(r2);
        let ic2 = mc2.min(c2);
        if ir1 == mr1 && ic1 == mc1 {
            if mc1 < ic2 {
                blocked.push((mr1, mc1 + 1, mr1, ic2));
            }
            if mr1 < ir2 {
                blocked.push((mr1 + 1, ic1, ir2, ic2));
            }
        } else {
            blocked.push((ir1, ic1, ir2, ic2));
        }
    }
    // Malformed overlapping imported merges: punch out any anchor that wins `merges.at`.
    if overlaps.len() > 1 && !crate::merges::are_disjoint(&overlaps) {
        for &m in &overlaps {
            let (mr1, mc1, _, _) = m;
            if mr1 >= r1 && mr1 <= r2 && mc1 >= c1 && mc1 <= c2 && merges.at(mr1, mc1) == Some(m) {
                let mut punched = Vec::with_capacity(blocked.len() + 3);
                for (br1, bc1, br2, bc2) in blocked {
                    if br1 <= mr1 && mr1 <= br2 && bc1 <= mc1 && mc1 <= bc2 {
                        if br1 < mr1 {
                            punched.push((br1, bc1, mr1 - 1, bc2));
                        }
                        if mr1 < br2 {
                            punched.push((mr1 + 1, bc1, br2, bc2));
                        }
                        if bc1 < mc1 {
                            punched.push((mr1, bc1, mr1, mc1 - 1));
                        }
                        if mc1 < bc2 {
                            punched.push((mr1, mc1 + 1, mr1, bc2));
                        }
                    } else {
                        punched.push((br1, bc1, br2, bc2));
                    }
                }
                blocked = punched;
            }
        }
    }
    blocked
}

fn complement_cols(
    c1: u32,
    c2: u32,
    occ_cols: &[u32],
    merge_blocked: &[(u32, u32)],
    out: &mut Vec<(u32, u32)>,
) {
    out.clear();
    let mut cur: Option<u32> = Some(c1);
    let mut oi = 0usize;
    let mut mi = 0usize;
    while let Some(c) = cur {
        let next_block = match (occ_cols.get(oi).copied(), merge_blocked.get(mi).copied()) {
            (Some(oc), Some((mlo, mhi))) => {
                if oc <= mlo {
                    oi += 1;
                    (oc, oc)
                } else {
                    mi += 1;
                    (mlo, mhi)
                }
            }
            (Some(oc), None) => {
                oi += 1;
                (oc, oc)
            }
            (None, Some((mlo, mhi))) => {
                mi += 1;
                (mlo, mhi)
            }
            (None, None) => break,
        };
        let (blo, bhi) = next_block;
        if blo > c {
            out.push((c, blo - 1));
        }
        if bhi >= c {
            cur = bhi.checked_add(1).filter(|&n| n <= c2);
        }
    }
    if let Some(c) = cur {
        out.push((c, c2));
    }
}

struct MergeEvent {
    row: u32,
    add: bool,
    c1: u32,
    c2: u32,
}

struct MergeColSweep {
    c1: u32,
    c2: u32,
    events: Vec<MergeEvent>,
    ev_idx: usize,
    active_counts: BTreeMap<(u32, u32), u32>,
    merge_blocked: Vec<(u32, u32)>,
    uniform_blanks: Vec<(u32, u32)>,
}

impl MergeColSweep {
    fn new(c1: u32, c2: u32, r2: u32, blocked_rects: Vec<(u32, u32, u32, u32)>) -> Self {
        let mut events = Vec::with_capacity(blocked_rects.len().saturating_mul(2));
        for (br1, bc1, br2, bc2) in blocked_rects {
            events.push(MergeEvent { row: br1, add: true, c1: bc1, c2: bc2 });
            if br2 < r2 {
                events.push(MergeEvent { row: br2 + 1, add: false, c1: bc1, c2: bc2 });
            }
        }
        events.sort_unstable_by_key(|e| (e.row, !e.add));
        Self {
            c1,
            c2,
            events,
            ev_idx: 0,
            active_counts: BTreeMap::new(),
            merge_blocked: Vec::new(),
            uniform_blanks: vec![(c1, c2)],
        }
    }

    fn advance_to(&mut self, row: u32) {
        let mut changed = false;
        while self.ev_idx < self.events.len() && self.events[self.ev_idx].row <= row {
            let ev = &self.events[self.ev_idx];
            let key = (ev.c1, ev.c2);
            if ev.add {
                *self.active_counts.entry(key).or_insert(0) += 1;
            } else if let Some(cnt) = self.active_counts.get_mut(&key) {
                if *cnt <= 1 {
                    self.active_counts.remove(&key);
                } else {
                    *cnt -= 1;
                }
            }
            self.ev_idx += 1;
            changed = true;
        }
        if changed {
            self.merge_blocked.clear();
            for &(lo, hi) in self.active_counts.keys() {
                if let Some(last) = self.merge_blocked.last_mut()
                    && lo <= last.1.saturating_add(1)
                {
                    last.1 = last.1.max(hi);
                } else {
                    self.merge_blocked.push((lo, hi));
                }
            }
            complement_cols(self.c1, self.c2, &[], &self.merge_blocked, &mut self.uniform_blanks);
        }
    }

    fn flush_uniform_band(&mut self, from_r: u32, to_r: u32, coalescer: &mut RectCoalescer) {
        let mut cur_r = from_r;
        while cur_r <= to_r {
            self.advance_to(cur_r);
            let band_end = match self.events.get(self.ev_idx) {
                Some(ev) if ev.row <= to_r => ev.row - 1,
                _ => to_r,
            };
            coalescer.push_band(cur_r, &self.uniform_blanks);
            if band_end == to_r {
                break;
            }
            cur_r = band_end + 1;
        }
    }
}

#[derive(Default)]
struct RectCoalescer {
    active: Vec<(u32, u32, u32)>,
    next_active: Vec<(u32, u32, u32)>,
    out: Vec<(u32, u32, u32, u32)>,
    count: usize,
}

impl RectCoalescer {
    fn push_band(&mut self, band_r1: u32, blank_cols: &[(u32, u32)]) {
        if self.active.len() == blank_cols.len()
            && self
                .active
                .iter()
                .zip(blank_cols)
                .all(|(&(_, ac1, ac2), &(bc1, bc2))| ac1 == bc1 && ac2 == bc2)
        {
            return;
        }
        self.next_active.clear();
        let mut ai = 0usize;
        let mut bi = 0usize;
        while ai < self.active.len() && bi < blank_cols.len() {
            let (sr, ac1, ac2) = self.active[ai];
            let (bc1, bc2) = blank_cols[bi];
            if ac1 == bc1 && ac2 == bc2 {
                self.next_active.push((sr, ac1, ac2));
                ai += 1;
                bi += 1;
            } else if (ac1, ac2) < (bc1, bc2) {
                let end_r = band_r1 - 1;
                self.count = self.count.saturating_add(rect_cell_count(sr, ac1, end_r, ac2));
                self.out.push((sr, ac1, end_r, ac2));
                ai += 1;
            } else {
                self.next_active.push((band_r1, bc1, bc2));
                bi += 1;
            }
        }
        while ai < self.active.len() {
            let (sr, ac1, ac2) = self.active[ai];
            let end_r = band_r1 - 1;
            self.count = self.count.saturating_add(rect_cell_count(sr, ac1, end_r, ac2));
            self.out.push((sr, ac1, end_r, ac2));
            ai += 1;
        }
        while bi < blank_cols.len() {
            let (bc1, bc2) = blank_cols[bi];
            self.next_active.push((band_r1, bc1, bc2));
            bi += 1;
        }
        std::mem::swap(&mut self.active, &mut self.next_active);
    }

    fn finish(mut self, last_r: u32) -> (Vec<(u32, u32, u32, u32)>, usize) {
        for (sr, ac1, ac2) in self.active {
            self.count = self.count.saturating_add(rect_cell_count(sr, ac1, last_r, ac2));
            self.out.push((sr, ac1, last_r, ac2));
        }
        self.out.sort_unstable_by_key(|&(a, b, c, d)| (a, b, c, d));
        (self.out, self.count)
    }
}

struct PageRectViewsIter<'a> {
    base: u32,
    cols: Vec<(u32, &'a ColSlab)>,
    row_words: [u64; 4],
    word: usize,
    cur_ro: u32,
    col_idx: usize,
}

impl<'a> Iterator for PageRectViewsIter<'a> {
    type Item = (CellRef, CellView<'a>);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        loop {
            while self.col_idx < self.cols.len() {
                let (col, slab) = self.cols[self.col_idx];
                self.col_idx += 1;
                if let Some(view) = slab.get_view(self.cur_ro) {
                    return Some((CellRef::new(self.base + self.cur_ro, col), view));
                }
            }
            while self.word < 4 && self.row_words[self.word] == 0 {
                self.word += 1;
            }
            if self.word >= 4 {
                return None;
            }
            let bits = &mut self.row_words[self.word];
            let tz = bits.trailing_zeros();
            *bits &= *bits - 1;
            self.cur_ro = self.word as u32 * 64 + tz;
            self.col_idx = 0;
        }
    }
}

struct PageWithExplicitStyleIter<'a> {
    base: u32,
    cols: Vec<(u32, &'a ColSlab, Option<&'a StyleColumn>)>,
    row_words: [u64; 4],
    word: usize,
    cur_ro: u32,
    col_idx: usize,
}

impl<'a> Iterator for PageWithExplicitStyleIter<'a> {
    type Item = (CellRef, CellView<'a>, Option<u16>);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        loop {
            while self.col_idx < self.cols.len() {
                let (col, slab, st) = self.cols[self.col_idx];
                self.col_idx += 1;
                if let Some(view) = slab.get_view(self.cur_ro) {
                    let sid = st.and_then(|s| s.get(self.cur_ro).copied());
                    return Some((CellRef::new(self.base + self.cur_ro, col), view, sid));
                }
            }
            while self.word < 4 && self.row_words[self.word] == 0 {
                self.word += 1;
            }
            if self.word >= 4 {
                return None;
            }
            let bits = &mut self.row_words[self.word];
            let tz = bits.trailing_zeros();
            *bits &= *bits - 1;
            self.cur_ro = self.word as u32 * 64 + tz;
            self.col_idx = 0;
        }
    }
}

struct PageMergedStylesIter<'a> {
    base: u32,
    col_views: Vec<(u32, Option<&'a ColSlab>, Option<&'a StyleColumn>)>,
    row_words: [u64; 4],
    word: usize,
    cur_ro: u32,
    col_idx: usize,
}

impl<'a> Iterator for PageMergedStylesIter<'a> {
    type Item = (CellRef, Option<CellView<'a>>, Option<u16>);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        loop {
            while self.col_idx < self.col_views.len() {
                let (col, slab, sc) = self.col_views[self.col_idx];
                self.col_idx += 1;
                let cell = slab.and_then(|s| s.get_view(self.cur_ro));
                let sid = sc.and_then(|s| s.get(self.cur_ro).copied());
                if cell.is_some() || sid.is_some() {
                    return Some((CellRef::new(self.base + self.cur_ro, col), cell, sid));
                }
            }
            while self.word < 4 && self.row_words[self.word] == 0 {
                self.word += 1;
            }
            if self.word >= 4 {
                return None;
            }
            let bits = &mut self.row_words[self.word];
            let tz = bits.trailing_zeros();
            *bits &= *bits - 1;
            self.cur_ro = self.word as u32 * 64 + tz;
            self.col_idx = 0;
        }
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        let _ = Value::Empty;
    }
}

enum MixedFormulaMode<'a> {
    Empty,
    Sparse {
        items: &'a [Cell],
        present: [u64; 4],
        formula_mask: [u64; 4],
        word: usize,
        rank: usize,
    },
    Dense {
        cells: &'a [Cell],
        formula_mask: [u64; 4],
        word: usize,
    },
    DirtyDense {
        cells: &'a [Cell],
        idx: usize,
    },
}

struct MixedFormulaIter<'a> {
    base: u32,
    col: u32,
    mode: MixedFormulaMode<'a>,
}

impl<'a> MixedFormulaIter<'a> {
    #[inline]
    fn new(base: u32, col: u32, slab: &'a ColSlab) -> Self {
        let mode = match slab {
            ColSlab::Numbers(_) | ColSlab::Values(_) => MixedFormulaMode::Empty,
            ColSlab::Mixed(cs) => {
                if cs.dirty_mut {
                    match &cs.repr {
                        MixedSlabRepr::Dense(cells) => MixedFormulaMode::DirtyDense {
                            cells: cells.as_slice(),
                            idx: 0,
                        },
                        MixedSlabRepr::Sparse(_) => MixedFormulaMode::Empty,
                    }
                } else if cs.formula_mask == [0; 4] {
                    MixedFormulaMode::Empty
                } else {
                    match &cs.repr {
                        MixedSlabRepr::Sparse(items) => MixedFormulaMode::Sparse {
                            items: items.as_slice(),
                            present: cs.present,
                            formula_mask: cs.formula_mask,
                            word: 0,
                            rank: 0,
                        },
                        MixedSlabRepr::Dense(cells) => MixedFormulaMode::Dense {
                            cells: cells.as_slice(),
                            formula_mask: cs.formula_mask,
                            word: 0,
                        },
                    }
                }
            }
        };
        Self { base, col, mode }
    }
}

impl<'a> Iterator for MixedFormulaIter<'a> {
    type Item = (CellRef, &'a Cell);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match &mut self.mode {
            MixedFormulaMode::Empty => None,
            MixedFormulaMode::Dense {
                cells,
                formula_mask,
                word,
            } => {
                while *word < 4 && formula_mask[*word] == 0 {
                    *word += 1;
                }
                if *word >= 4 {
                    return None;
                }
                let tz = formula_mask[*word].trailing_zeros() as usize;
                formula_mask[*word] &= formula_mask[*word] - 1;
                let ro = *word * 64 + tz;
                let cell = cells.get(ro)?;
                Some((CellRef::new(self.base + ro as u32, self.col), cell))
            }
            MixedFormulaMode::Sparse {
                items,
                present,
                formula_mask,
                word,
                rank,
            } => loop {
                while *word < 4 && present[*word] == 0 {
                    *word += 1;
                }
                if *word >= 4 {
                    return None;
                }
                let tz = present[*word].trailing_zeros();
                let bit = 1u64 << tz;
                present[*word] &= present[*word] - 1;
                let idx = *rank;
                *rank += 1;
                if (formula_mask[*word] & bit) != 0 {
                    let ro = *word as u32 * 64 + tz;
                    return Some((CellRef::new(self.base + ro, self.col), &items[idx]));
                }
            },
            MixedFormulaMode::DirtyDense { cells, idx } => {
                while *idx < cells.len() {
                    let ro = *idx;
                    *idx += 1;
                    if cells[ro].formula.is_some() {
                        return Some((CellRef::new(self.base + ro as u32, self.col), &cells[ro]));
                    }
                }
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn num(v: f64) -> Cell {
        Cell {
            value: Value::Number(v),
            formula: None,
        }
    }

    #[test]
    fn packed_style_pages_keep_explicit_defaults_and_snapshot_isolation() {
        let mut styles = CellStyles::default();
        for row in [513, 255, 63, 64, 0, 128, 127, 192] {
            styles.insert(CellRef::new(row, 80), row as u16);
        }
        let saved = styles.clone();
        let key = CellRef::new(64, 80);
        assert_eq!(styles.remove(&key), Some(64));
        assert_eq!(styles.insert(key, u16::MAX), None);
        assert_eq!(styles.get(&key), Some(&u16::MAX));
        assert_eq!(saved.get(&key), Some(&64));
        assert_eq!(styles.get(&CellRef::new(0, 80)), Some(&0));
        assert_eq!(styles.changed_keys(&saved).collect::<Vec<_>>(), vec![key]);
        assert_eq!(styles.iter().count(), styles.len());
        assert!(Arc::ptr_eq(
            styles.page_col(2, 80).unwrap(),
            saved.page_col(2, 80).unwrap()
        ));
    }

    #[test]
    fn uniform_style_pages_compress_and_share_single_arc() {
        let mut styles = CellStyles::default();
        styles.insert_rect(0, 0, 1023, 3, 7);
        assert_eq!(styles.len(), 1024 * 4);
        assert_eq!(styles.page_count(), 16);
        assert_eq!(styles.uniform_page_count(), 16);
        assert!(Arc::ptr_eq(
            styles.page_col(0, 0).unwrap(),
            styles.page_col(3, 3).unwrap()
        ));
        assert_eq!(styles.get(&CellRef::new(500, 2)), Some(&7));
        assert_eq!(styles.max_coords(), Some((1023, 3)));
        // Mutating a single cell in one page expands only that page, preserving Uniform elsewhere.
        styles.insert(CellRef::new(10, 1), 9);
        assert_eq!(styles.get(&CellRef::new(10, 1)), Some(&9));
        assert_eq!(styles.get(&CellRef::new(11, 1)), Some(&7));
        assert_eq!(styles.uniform_page_count(), 15);
        // Restoring that cell back to 7 re-compacts the page to Uniform(7).
        styles.insert(CellRef::new(10, 1), 7);
        assert_eq!(styles.uniform_page_count(), 16);
    }

    #[test]
    fn distant_column_xfd_allocates_only_occupied_slabs() {
        let mut s = Store::default();
        for p in 0..120u32 {
            s.set(p * PAGE_ROWS, 16_383, num(p as f64));
        }
        let (pages, slabs, slots) = s.stats();
        assert_eq!(pages, 120);
        assert_eq!(slabs, 120, "远端列 XFD 不应给前 16383 个空列分配空 Vec/Arc");
        assert!(slots <= 480, "slots={slots}");
        assert_eq!(s.iter_rect((0, 0, 120 * PAGE_ROWS, 16_383)).count(), 120);
    }

    #[test]
    fn sparse_far_rows_do_not_allocate_full_page_slabs() {
        let mut s = Store::default();
        for i in 0..10_000u32 {
            s.set(i * 104, 3, num(i as f64));
        }
        assert_eq!(s.len(), 10_000);
        let (pages, _slabs, slots) = s.stats();
        assert!(pages > 1000, "页数不真实：{pages}");
        assert!(
            slots < 1_200_000,
            "稀疏写入的槽位数仍然过大：{slots}（页 {pages}）"
        );
        assert_eq!(s.get(0, 3).unwrap().value.clone(), Value::Number(0.0));
        assert_eq!(
            s.get(104 * 9_999, 3).unwrap().value.clone(),
            Value::Number(9_999.0)
        );
        let n = s.iter().count();
        assert_eq!(n, 10_000);
    }

    #[test]
    fn dense_and_sparse_columns_coexist_in_one_page() {
        let mut s = Store::default();
        for r in 0..256u32 {
            s.set(r, 0, num(r as f64));
        }
        s.set(200, 3, num(42.0));
        assert_eq!(s.get(200, 3).unwrap().value.clone(), Value::Number(42.0));
        assert!(s.get(201, 3).is_none());
        assert_eq!(s.get(255, 0).unwrap().value.clone(), Value::Number(255.0));
        assert_eq!(s.iter().count(), 257);
    }

    #[test]
    fn clone_shares_columns_until_written() {
        let mut s = Store::default();
        for r in 0..256u32 {
            s.set(r, 0, num(r as f64));
        }
        let clone = s.clone();
        assert!(Arc::ptr_eq(
            s.page(0).unwrap(),
            clone.page(0).unwrap(),
        ));
        let mut clone = clone;
        clone.set(10, 0, num(999.0));
        assert_eq!(clone.get(10, 0).unwrap().value.clone(), Value::Number(999.0));
        assert_eq!(s.get(10, 0).unwrap().value.clone(), Value::Number(10.0));
        assert!(!Arc::ptr_eq(
            s.page(0).unwrap().cols.get(0).unwrap(),
            clone.page(0).unwrap().cols.get(0).unwrap(),
        ));
    }

    #[test]
    fn occupied_bounds_stay_cached_across_reads_and_independent_snapshots() {
        let mut store = Store::default();
        for r in 0..500u32 {
            store.set(r, (r % 4) + 2, num(r as f64));
        }
        assert_eq!(store.used_bounds(), Some((0, 2, 499, 5)));
        let mut fork = store.clone();
        fork.set(500, 1, num(1.0));
        assert_eq!(store.used_bounds(), Some((0, 2, 499, 5)));
        assert_eq!(fork.used_bounds(), Some((0, 1, 500, 5)));

        // Non-boundary edits keep the cached bounds intact; boundary removal recomputes lazily.
        fork.remove(250, 4);
        assert!(fork.bounds.get().is_some());
        assert_eq!(fork.used_bounds(), Some((0, 1, 500, 5)));

        fork.remove(500, 1);
        assert!(fork.bounds.get().is_none());
        assert_eq!(fork.used_bounds(), Some((0, 2, 499, 5)));

        let mut blank_boundary = fork.clone();
        blank_boundary.set_formula_cache(499, 5, Value::Empty);
        assert_eq!(blank_boundary.used_bounds(), Some((0, 2, 498, 5)));
        assert_eq!(fork.used_bounds(), Some((0, 2, 499, 5)));

        let mut in_place = fork.clone();
        *in_place.get_mut(0, 2).unwrap() = Cell::default();
        assert_eq!(in_place.used_bounds(), Some((1, 2, 499, 5)));
    }

    #[test]
    fn cell_styles_remove_rect_clears_full_partial_and_uniform_pages() {
        let mut styles = CellStyles::default();
        styles.insert_rect(0, 0, 1023, 3, 7);
        styles.insert(CellRef::new(500_000, 100), 12);
        let mut journal = CellJournal::default();

        // Partial slice out of uniform pages splits only the touched range.
        let removed = styles.remove_rect_recording(100, 1, 600, 2, &mut journal);
        assert_eq!(removed, (600 - 100 + 1) * 2);
        assert_eq!(journal.len(), removed);
        assert_eq!(styles.get(&CellRef::new(99, 1)), Some(&7));
        assert_eq!(styles.get(&CellRef::new(100, 1)), None);
        assert_eq!(styles.get(&CellRef::new(600, 2)), None);
        assert_eq!(styles.get(&CellRef::new(601, 2)), Some(&7));
        assert_eq!(styles.get(&CellRef::new(300, 0)), Some(&7));
        assert_eq!(styles.get(&CellRef::new(300, 3)), Some(&7));
        assert!(journal.contains(&CellRef::new(100, 1)));
        assert!(journal.contains(&CellRef::new(600, 2)));
        assert!(!journal.contains(&CellRef::new(99, 1)));
        assert!(!journal.contains(&CellRef::new(300, 0)));
        assert_eq!(styles.iter().count(), styles.len());

        // Full-sheet clear completes instantly without enumerating 1.7e10 empty coords.
        let rest = styles.len();
        let cleared_all = styles.remove_rect(0, 0, 1_048_575, 16_383);
        assert_eq!(cleared_all, rest);
        assert!(styles.is_empty());
        assert_eq!(styles.page_count(), 0);
        assert_eq!(styles.max_coords(), None);
    }

    #[test]
    fn store_shift_col_band_rows_inserts_and_deletes_without_touching_neighbors() {
        let mut store = Store::default();
        for r in 0..600u32 {
            store.set(r, 0, num(r as f64));
            store.set(r, 1, num(10_000.0 + r as f64));
            store.set(r, 2, num(20_000.0 + r as f64));
        }
        let mut cleared = CellJournal::default();
        // Shift col 1 down by 5 starting at row 100 (crosses page boundary 256/512).
        store.shift_col_band_rows(1, 1, 100, 5, false, &mut cleared);
        assert_eq!(store.len(), 1800);
        assert_eq!(store.get(100, 0).unwrap().value, Value::Number(100.0));
        assert_eq!(store.get(100, 2).unwrap().value, Value::Number(20_100.0));
        for r in 100..105 {
            assert!(store.get(r, 1).is_none());
            assert!(cleared.contains(&CellRef::new(r, 1)));
        }
        assert_eq!(store.get(105, 1).unwrap().value, Value::Number(10_100.0));
        assert_eq!(store.get(604, 1).unwrap().value, Value::Number(10_599.0));

        // Delete 5 rows starting at row 100 in col 1 -> restores exact original layout.
        store.shift_col_band_rows(1, 1, 100, 5, true, &mut cleared);
        assert_eq!(store.len(), 1800);
        for r in 0..600u32 {
            assert_eq!(store.get(r, 1).unwrap().value, Value::Number(10_000.0 + r as f64));
        }
        assert!(store.get(600, 1).is_none());

        // Exact PAGE_ROWS=256 shift fast path.
        store.shift_col_band_rows(1, 1, 256, 256, false, &mut cleared);
        assert_eq!(store.len(), 1800);
        assert_eq!(store.get(255, 1).unwrap().value, Value::Number(10_255.0));
        assert!(store.get(256, 1).is_none());
        assert_eq!(store.get(512, 1).unwrap().value, Value::Number(10_256.0));
        assert_eq!(store.get(855, 1).unwrap().value, Value::Number(10_599.0));
    }

    #[test]
    fn wave3_typed_col_slab_rw_and_upgrades() {
        let mut store = Store::default();
        // 1) Pure numeric column stays ColSlab::Numbers (~8.3 B/cell)
        for r in 0..256u32 {
            if r == 7 {
                continue; // leave an empty gap
            }
            let v = if r == 0 { -0.0 } else { r as f64 * 1.5 };
            store.set(r, 0, num(v));
        }
        assert!(matches!(
            store.page(0).unwrap().cols.get(0).unwrap().as_ref(),
            ColSlab::Numbers(_)
        ));
        assert_eq!(store.get_f64(0, 0).map(f64::to_bits), Some((-0.0f64).to_bits()));
        assert_eq!(store.get_f64(7, 0), None);
        assert_eq!(store.get_f64(255, 0), Some(255.0 * 1.5));
        assert_eq!(store.get_f64_plain(255, 0), Some(255.0 * 1.5));
        assert_eq!(store.formula_of(255, 0), None);
        assert_eq!(store.formula_cells().count(), 0);
        let num_bytes = store.unique_payload_bytes();
        assert!(
            num_bytes < 2_800,
            "255-cell Numbers page should be ~2.2 KB, got {num_bytes} B"
        );

        // 2) Pure value (Text/Bool) column uses ColSlab::Values (~24 B/cell)
        let mut val_store = Store::default();
        for r in 0..256u32 {
            val_store.set(r, 0, Cell { value: Value::Bool(r % 2 == 0), formula: None });
        }
        assert!(matches!(
            val_store.page(0).unwrap().cols.get(0).unwrap().as_ref(),
            ColSlab::Values(_)
        ));
        let val_bytes = val_store.unique_payload_bytes();
        assert!(
            val_bytes < 7_200,
            "256-cell Values page should be ~6.4 KB (24 B/cell), got {val_bytes} B"
        );

        // 3) Upgrade Numbers -> Values preserves all existing numbers & gap
        store.set(7, 0, Cell { value: Value::Text("升级".into()), formula: None });
        assert!(matches!(
            store.page(0).unwrap().cols.get(0).unwrap().as_ref(),
            ColSlab::Values(_)
        ));
        assert_eq!(store.get_f64(0, 0).map(f64::to_bits), Some((-0.0f64).to_bits()));
        assert_eq!(store.value_ref(7, 0).as_ref(), &Value::Text("升级".into()));
        assert_eq!(store.get_f64(255, 0), Some(255.0 * 1.5));
        assert_eq!(store.formula_cells().count(), 0);

        // 4) Upgrade Values -> Mixed on formula write
        store.set(10, 0, Cell { value: Value::Number(42.0), formula: Some("=21*2".into()) });
        assert!(matches!(
            store.page(0).unwrap().cols.get(0).unwrap().as_ref(),
            ColSlab::Mixed(_)
        ));
        assert_eq!(store.formula_of(10, 0), Some("=21*2"));
        assert_eq!(store.get_f64(10, 0), Some(42.0));
        assert_eq!(store.get_f64_plain(10, 0), None);
        assert_eq!(store.value_ref(7, 0).as_ref(), &Value::Text("升级".into()));
        assert_eq!(store.formula_cells().count(), 1);

        // 5) Direct upgrade Numbers -> Mixed on formula write
        store.set(0, 1, num(5.0));
        assert!(matches!(
            store.page(0).unwrap().cols.get(1).unwrap().as_ref(),
            ColSlab::Numbers(_)
        ));
        store.set(1, 1, Cell { value: Value::Number(10.0), formula: Some("=B1*2".into()) });
        assert!(matches!(
            store.page(0).unwrap().cols.get(1).unwrap().as_ref(),
            ColSlab::Mixed(_)
        ));
        assert_eq!(store.get_f64_plain(0, 1), Some(5.0));
        assert_eq!(store.formula_of(1, 1), Some("=B1*2"));
        assert_eq!(store.formula_cells().count(), 2);
    }

    #[test]
    fn wave3_cow_snapshot_isolation_across_slabs_and_page_cols() {
        let mut store = Store::default();
        for r in 0..16u32 {
            store.set(r, 0, num(r as f64));
            store.set(r, 1, Cell { value: Value::Text("文本".into()), formula: None });
            store.set(r, 2, Cell { value: Value::Number(r as f64), formula: Some("=A1".into()) });
        }
        assert!(matches!(store.page(0).unwrap().cols, PageCols::Dense { .. }));

        // Fork Dense -> Sparse on clone; original remains Dense
        let mut sparse_fork = store.clone();
        assert!(Arc::ptr_eq(store.page(0).unwrap(), sparse_fork.page(0).unwrap()));
        sparse_fork.set(5, 256, num(256.0));
        sparse_fork.set(5, 16_383, num(16_383.0));
        assert!(matches!(store.page(0).unwrap().cols, PageCols::Dense { .. }));
        assert!(matches!(sparse_fork.page(0).unwrap().cols, PageCols::Sparse { .. }));
        assert_eq!(store.get_f64(5, 16_383), None);
        assert_eq!(sparse_fork.get_f64(5, 16_383), Some(16_383.0));
        assert_eq!(sparse_fork.get_f64(3, 0), Some(3.0));

        // Fork from Sparse, upgrade slabs & remove distant cols -> canonical downgrade back to Dense
        let snap_sparse = sparse_fork.clone();
        sparse_fork.set(0, 0, Cell { value: Value::Text("变文本".into()), formula: None });
        sparse_fork.set(0, 1, Cell { value: Value::Number(1.0), formula: Some("=1".into()) });
        sparse_fork.remove(5, 256);
        sparse_fork.remove(5, 16_383);
        assert!(matches!(sparse_fork.page(0).unwrap().cols, PageCols::Dense { .. }));
        assert!(matches!(snap_sparse.page(0).unwrap().cols, PageCols::Sparse { .. }));
        assert!(matches!(
            snap_sparse.page(0).unwrap().cols.get(0).unwrap().as_ref(),
            ColSlab::Numbers(_)
        ));
        assert!(matches!(
            snap_sparse.page(0).unwrap().cols.get(1).unwrap().as_ref(),
            ColSlab::Values(_)
        ));
        assert_eq!(snap_sparse.get_f64(5, 16_383), Some(16_383.0));
        assert_eq!(snap_sparse.get_f64(0, 0), Some(0.0));
        assert_eq!(sparse_fork.value_ref(0, 0).as_ref(), &Value::Text("变文本".into()));
        assert_eq!(sparse_fork.formula_of(0, 1), Some("=1"));
        assert_eq!(sparse_fork.get(5, 16_383), None);
    }

    #[test]
    fn wave3_xfd_4096_pages_memory_bound_cells_and_styles() {
        let mut store = Store::default();
        let xfd = 16_383u32;
        for r in 0..1_048_576u32 {
            store.set(r, xfd, num(r as f64));
        }
        assert_eq!(store.len(), 1_048_576);
        assert_eq!(store.page_count(), 4096);
        assert_eq!(store.used_bounds(), Some((0, xfd, 1_048_575, xfd)));
        assert_eq!(store.get_f64(0, xfd), Some(0.0));
        assert_eq!(store.get_f64(255, xfd), Some(255.0));
        assert_eq!(store.get_f64(256, xfd), Some(256.0));
        assert_eq!(store.get_f64(524_288, xfd), Some(524_288.0));
        assert_eq!(store.get_f64(1_048_575, xfd), Some(1_048_575.0));
        let payload = store.unique_payload_bytes();
        // 1M f64s = 8.0 MiB + 4096 compact sparse page dirs + slab headers (~1 MiB) << 12 MiB
        // (Previously >520 MiB due to 128 KB/page dense Vec<Option<Arc<_>>> bloat)
        assert!(
            payload < 12 * 1024 * 1024,
            "1M rows in XFD must stay < 12 MiB (no 128KB/page bloat), got {:.2} MiB",
            payload as f64 / 1_048_576.0
        );

        // Also verify CellStyles across 4096 pages at XFD stay compact & accurate
        let mut styles = CellStyles::default();
        for p in 0..4096u32 {
            styles.insert(CellRef::new(p * 256, xfd), ((p % 17) + 1) as u16);
        }
        assert_eq!(styles.len(), 4096);
        assert_eq!(styles.get(&CellRef::new(0, xfd)), Some(&1));
        assert_eq!(styles.get(&CellRef::new(4095 * 256, xfd)), Some(&((4095 % 17 + 1) as u16)));
        assert_eq!(styles.iter_rect((0, xfd, 1_048_575, xfd)).count(), 4096);
    }

    #[test]
    fn wave3_gather_rows_and_shift_col_band_preserve_typed_slabs_and_arc_text() {
        let mut store = Store::default();
        let shared_a: Arc<str> = Arc::from("应收账款-华东");
        let shared_b: Arc<str> = Arc::from("应付账款-华南");
        let n = 600u32;
        for r in 0..n {
            store.set(r, 0, num(r as f64));
            let txt = if r % 2 == 0 {
                Arc::clone(&shared_a)
            } else {
                Arc::clone(&shared_b)
            };
            store.set(r, 1, Cell { value: Value::text(txt), formula: None });
            store.set(
                r,
                2,
                Cell {
                    value: Value::Number(r as f64 * 2.0),
                    formula: Some(format!("=A{}*2", r + 1).into()),
                },
            );
        }

        // Reverse all 600 rows via gather_rows
        let order: Vec<u32> = (0..n).rev().collect();
        let source = store.clone();
        let mut cleared = CellJournal::default();
        let changed = store.gather_rows(&source, (0, 0, n - 1, 2), &order, "Sheet1", &mut cleared);
        assert!(changed > 0);
        assert_eq!(store.len(), (n * 3) as usize);

        // Verify slab types are preserved directly (Numbers / Values / Mixed)
        for p in 0..3u32 {
            let page = store.page(p).unwrap();
            assert!(matches!(page.cols.get(0).unwrap().as_ref(), ColSlab::Numbers(_)));
            assert!(matches!(page.cols.get(1).unwrap().as_ref(), ColSlab::Values(_)));
            assert!(matches!(page.cols.get(2).unwrap().as_ref(), ColSlab::Mixed(_)));
        }
        // Verify values, translated formulas, and Arc<str> pointer identity
        assert_eq!(store.get_f64(0, 0), Some(599.0));
        assert_eq!(store.get_f64(599, 0), Some(0.0));
        assert_eq!(store.formula_of(0, 2), Some("=A1*2"));
        assert_eq!(store.formula_of(599, 2), Some("=A600*2"));
        match store.value_ref(0, 1).as_ref() {
            Value::Text(t) => assert!(Arc::ptr_eq(t, &shared_b)),
            other => panic!("expected Text, got {other:?}"),
        }
        match store.value_ref(599, 1).as_ref() {
            Value::Text(t) => assert!(Arc::ptr_eq(t, &shared_a)),
            other => panic!("expected Text, got {other:?}"),
        }

        // shift_col_band_rows preserves Numbers & Values + Arc<str> sharing
        store.shift_col_band_rows(0, 1, 100, 13, false, &mut cleared);
        for p in 0..3u32 {
            let page = store.page(p).unwrap();
            assert!(matches!(page.cols.get(0).unwrap().as_ref(), ColSlab::Numbers(_)));
            assert!(matches!(page.cols.get(1).unwrap().as_ref(), ColSlab::Values(_)));
        }
        assert_eq!(store.get_f64(113, 0), Some(499.0));
        match store.value_ref(612, 1).as_ref() {
            Value::Text(t) => assert!(Arc::ptr_eq(t, &shared_a)),
            other => panic!("expected Text, got {other:?}"),
        }
    }

    #[test]
    fn wave3_arc_text_zero_copy_across_values_upgrade_and_reads() {
        let mut store = Store::default();
        let shared: Arc<str> = Arc::from("零拷贝共享文本");
        store.set(0, 0, Cell { value: Value::text(Arc::clone(&shared)), formula: None });
        assert!(matches!(
            store.page(0).unwrap().cols.get(0).unwrap().as_ref(),
            ColSlab::Values(_)
        ));

        // value_ref, get, get_view, and Store::clone all preserve Arc::ptr_eq
        match store.value_ref(0, 0).as_ref() {
            Value::Text(t) => assert!(Arc::ptr_eq(t, &shared)),
            other => panic!("expected Text, got {other:?}"),
        }
        match &store.get(0, 0).unwrap().value {
            Value::Text(t) => assert!(Arc::ptr_eq(t, &shared)),
            other => panic!("expected Text, got {other:?}"),
        }
        let cloned = store.clone();
        match cloned.value_ref(0, 0).as_ref() {
            Value::Text(t) => assert!(Arc::ptr_eq(t, &shared)),
            other => panic!("expected Text, got {other:?}"),
        }

        // Upgrading Values -> Mixed preserves exact Arc<str> pointer in row 0
        store.set(1, 0, Cell { value: Value::Number(1.0), formula: Some("=1".into()) });
        assert!(matches!(
            store.page(0).unwrap().cols.get(0).unwrap().as_ref(),
            ColSlab::Mixed(_)
        ));
        match store.value_ref(0, 0).as_ref() {
            Value::Text(t) => assert!(Arc::ptr_eq(t, &shared)),
            other => panic!("expected Text, got {other:?}"),
        }
    }
}


#[cfg(test)]
mod state_machine;

#[cfg(test)]
mod wave5_storage_tests {
    use super::*;

    #[test]
    #[should_panic(expected = "injected page build failure")]
    fn parallel_row_remap_propagates_a_worker_failure() {
        let pages: Vec<_> = (0..16).collect();
        build_remapped_pages(&pages, |&page| {
            assert_ne!(page, 9, "injected page build failure");
            Some(page)
        });
    }

    #[test]
    fn failed_row_remap_preserves_cells_styles_and_journals() {
        let mut sheet = crate::model::Sheet::new("Ledger");
        sheet.set(1, 0, Cell { value: Value::Number(12.0), formula: None });
        sheet.set_style(PAGE_ROWS, 0, 1);
        sheet.cleared.insert(CellRef::new(3, 0));
        let before = sheet.clone();

        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            sheet.remap_cell_axis(true, 0, |row| {
                // Only the style remap reaches this page, after all value pages are ready.
                assert_ne!(row, PAGE_ROWS, "injected style remap failure");
                Some(row + 1)
            });
        }));
        assert!(result.is_err());
        assert_eq!(sheet.cell_version(), before.cell_version());
        assert_eq!(sheet.len(), 1);
        assert_eq!(sheet.value(1, 0), Value::Number(12.0));
        assert_eq!(sheet.styles, before.styles);
        assert_eq!(sheet.cleared, before.cleared);
        assert_eq!(sheet.style_edits, before.style_edits);
    }

    #[test]
    fn sparse_and_dict_text_slabs_bound_memory_and_demote_mixed_after_formula_removal() {
        let mut store = Store::default();
        // 1) Low-density page (5 text cells across 256 rows) stays Sparse without 256-slot Vec
        for r in [0u32, 50, 100, 180, 255] {
            store.set(
                r,
                0,
                Cell {
                    value: Value::Text(format!("sparse-{r}").into()),
                    formula: None,
                },
            );
        }
        match store.page(0).unwrap().cols.get(0).unwrap().as_ref() {
            ColSlab::Values(vs) => {
                assert!(vs.is_sparse());
                assert!(vs.heap_payload_bytes() <= 8 * std::mem::size_of::<Value>());
            }
            other => panic!("expected Values slab, got {other:?}"),
        }

        // 2) Categorical text column (256 rows, 4 categories) compresses to 1-byte DictText
        let cats: [Arc<str>; 4] = ["华东".into(), "华南".into(), "华北".into(), "西南".into()];
        for r in 0..256u32 {
            store.set(
                r,
                1,
                Cell {
                    value: Value::text(cats[(r as usize) % 4].clone()),
                    formula: None,
                },
            );
        }
        match store.page(0).unwrap().cols.get(1).unwrap().as_ref() {
            ColSlab::Values(vs) => {
                assert!(vs.is_dict_text());
                assert!(
                    vs.heap_payload_bytes() < 900,
                    "DictText should use < 900 B vs 4,096 B Dense Vec<Value>, got {}",
                    vs.heap_payload_bytes()
                );
            }
            other => panic!("expected Values slab, got {other:?}"),
        }

        // 3) MixedSlab auto-demotes to Numbers when all formulas are stripped or overwritten
        for r in 0..64u32 {
            store.set(
                r,
                2,
                Cell {
                    value: Value::Number(r as f64),
                    formula: (r < 2).then(|| format!("={r}").into()),
                },
            );
        }
        assert!(store.page(0).unwrap().cols.get(2).unwrap().is_mixed());
        let mut cleared = CellJournal::default();
        let stripped = store.strip_formulas_in_rect(0, 2, 10, 2, &mut cleared);
        assert_eq!(stripped, 2);
        assert!(
            matches!(
                store.page(0).unwrap().cols.get(2).unwrap().as_ref(),
                ColSlab::Numbers(_)
            ),
            "stripping all formulas in numeric MixedSlab must auto-demote to ColSlab::Numbers"
        );
    }

    #[test]
    fn parallel_non_aligned_remap_axis_preserves_prefix_cow_and_shifts_cells_and_styles() {
        let mut store = Store::default();
        let mut styles = CellStyles::default();
        let cats: [Arc<str>; 3] = ["甲".into(), "乙".into(), "丙".into()];
        // 6,000 rows (~24 pages >= 16 parallel threshold)
        for r in 0..6_000u32 {
            store.set(r, 0, Cell { value: Value::Number(r as f64), formula: None });
            store.set(
                r,
                1,
                Cell {
                    value: Value::text(cats[(r as usize) % 3].clone()),
                    formula: None,
                },
            );
            if r % 17 == 0 {
                styles.insert(CellRef::new(r, 0), 7);
            }
        }
        styles.insert_rect(512, 1, 1023, 1, 9);
        let prefix_cell_page = store.page(0).unwrap().clone();
        let prefix_style_page = styles.page(0).unwrap().clone();

        // Insert 5 rows at non-page-aligned row 260
        let mut cleared = CellJournal::default();
        store.remap_axis(
            true,
            260,
            |r| if r >= 260 { Some(r + 5) } else { Some(r) },
            &mut cleared,
        );
        styles.remap_axis(true, 260, |r| if r >= 260 { Some(r + 5) } else { Some(r) });

        // Prefix page 0 (< 256) must remain untouched Arc pointer!
        assert!(Arc::ptr_eq(store.page(0).unwrap(), &prefix_cell_page));
        assert!(Arc::ptr_eq(styles.page(0).unwrap(), &prefix_style_page));

        assert_eq!(store.get_f64(259, 0), Some(259.0));
        assert_eq!(store.get_f64(260, 0), None);
        assert_eq!(store.get_f64(264, 0), None);
        assert_eq!(store.get_f64(265, 0), Some(260.0));
        assert_eq!(store.get_f64(6_004, 0), Some(5_999.0));
        assert_eq!(
            store.value_ref(6_004, 1).as_ref(),
            &Value::text(cats[5_999 % 3].clone())
        );
        assert_eq!(styles.get(&CellRef::new(255, 0)), Some(&7)); // 255 = 15 * 17
        assert_eq!(styles.get(&CellRef::new(272 + 5, 0)), Some(&7)); // 272 = 16 * 17
        assert_eq!(styles.get(&CellRef::new(517, 1)), Some(&9));
        assert_eq!(styles.get(&CellRef::new(1028, 1)), Some(&9));
    }

    #[test]
    fn slab_remap_rect_and_existing_match_cell_by_cell_across_uniform_sparse_and_axes() {
        use crate::model::{Sheet, StyleRemapCache};
        use crate::style::{CellStyle, StyleTable};

        let mut styles_tbl = StyleTable::new();
        let bold_id = styles_tbl.intern(CellStyle {
            bold: true,
            ..Default::default()
        });
        let italic_id = styles_tbl.intern(CellStyle {
            italic: true,
            ..Default::default()
        });
        let red_bold_id = styles_tbl.intern(CellStyle {
            bold: true,
            fill: Some([255, 0, 0]),
            ..Default::default()
        });
        let col_id = styles_tbl.intern(CellStyle {
            fill: Some([0, 200, 0]),
            ..Default::default()
        });
        let row_id = styles_tbl.intern(CellStyle {
            fill: Some([0, 0, 200]),
            ..Default::default()
        });

        let build_sheet = || {
            let mut sh = Sheet::new("Remap");
            sh.set_col_style(1, col_id);
            sh.set_col_style(300, col_id); // Sparse PageCols (>= 256)
            sh.set_row_style(5, row_id);
            sh.set_row_style(260, row_id);
            // Uniform full pages on col 0 (pages 0..=1) and col 300 (page 1)
            sh.set_style_rect(0, 0, 511, 0, bold_id);
            sh.set_style_rect(256, 300, 511, 300, italic_id);
            // Sparse entries across pages 0..=2 including explicit 0 overriding col/row defaults
            sh.set_style(10, 1, 0);
            sh.set_style(5, 2, 0);
            sh.set_style(255, 2, red_bold_id);
            sh.set_style(256, 2, italic_id);
            sh.set_style(520, 1, bold_id);
            sh.set_style(520, 300, red_bold_id);
            sh.style_edits.clear();
            sh
        };

        // 1) Test `remap_style_rect` against cell-by-cell reference on partial + full pages.
        let mut fast = build_sheet();
        let mut ref_sh = build_sheet();
        let mut ref_tbl = styles_tbl.clone();
        let mut fast_tbl = styles_tbl.clone();

        let rect = (3u32, 0u32, 522u32, 302u32);
        fn apply_pair(
            rect: (u32, u32, u32, u32),
            fast: &mut Sheet,
            fast_tbl: &mut StyleTable,
            ref_sh: &mut Sheet,
            ref_tbl: &mut StyleTable,
            mut f: impl FnMut(&mut CellStyle),
        ) {
            let mut cache = StyleRemapCache::new(fast_tbl);
            fast.remap_style_rect(rect.0, rect.1, rect.2, rect.3, |old| {
                cache.map(fast_tbl, old, &mut f)
            });
            for r in rect.0..=rect.2 {
                for c in [0u32, 1, 2, 3, 299, 300, 301, 302] {
                    let old = ref_sh.style_of(r, c);
                    let mut st = ref_tbl.get(old).clone();
                    f(&mut st);
                    let new_id = ref_tbl.intern_derived(old, st);
                    if new_id != old {
                        ref_sh.set_style(r, c, new_id);
                    }
                }
            }
            for r in 0..=525u32 {
                for c in [0u32, 1, 2, 3, 299, 300, 301, 302] {
                    assert_eq!(
                        fast_tbl.get(fast.style_of(r, c)),
                        ref_tbl.get(ref_sh.style_of(r, c)),
                        "effective style mismatch at ({r},{c})"
                    );
                    assert_eq!(
                        fast.explicit_style_of(r, c).map(|id| fast_tbl.get(id)),
                        ref_sh.explicit_style_of(r, c).map(|id| ref_tbl.get(id)),
                        "explicit style mismatch at ({r},{c})"
                    );
                }
            }
            assert_eq!(fast.styles.len(), fast.styles.iter().count());
        }

        // Pass A: set underline = true (default_new != 0)
        apply_pair(rect, &mut fast, &mut fast_tbl, &mut ref_sh, &mut ref_tbl, |s| {
            s.underline = true;
        });
        // Verify full-page uniform compression stayed canonical
        assert!(fast.styles.page_col(1, 0).unwrap().is_uniform());
        // Pass B: idempotent re-apply (no-op) must not advance style version
        let v_before = fast.styles.version.clone();
        let mut cache = StyleRemapCache::new(&fast_tbl);
        assert!(!fast.remap_style_rect(rect.0, rect.1, rect.2, rect.3, |old| {
            cache.map(&mut fast_tbl, old, &mut |s| s.underline = true)
        }));
        assert_eq!(fast.styles.version, v_before);
        // Pass C: clear underline & bold back toward default 0 (tests removals & axis zero-guards)
        apply_pair(rect, &mut fast, &mut fast_tbl, &mut ref_sh, &mut ref_tbl, |s| {
            s.underline = false;
            s.bold = false;
        });

        // 2) Test `remap_existing_styles_in_rect` against cell-by-cell explicit remap.
        let mut ex_fast = build_sheet();
        let mut ex_ref = build_sheet();
        let mut ex_fast_tbl = styles_tbl.clone();
        let mut ex_ref_tbl = styles_tbl;
        let ex_rect = (10u32, 0u32, 520u32, 300u32);
        let mut ex_cache = StyleRemapCache::new(&ex_fast_tbl);
        ex_fast.remap_existing_styles_in_rect(ex_rect.0, ex_rect.1, ex_rect.2, ex_rect.3, |old| {
            ex_cache.map(&mut ex_fast_tbl, old, &mut |s| s.bold = false)
        });
        let keys: Vec<_> = ex_ref.styles.iter_rect(ex_rect).collect();
        for (k, old) in keys {
            let mut st = ex_ref_tbl.get(old).clone();
            st.bold = false;
            let new_id = ex_ref_tbl.intern_derived(old, st);
            ex_ref.set_style(k.row, k.col, new_id);
        }
        assert_eq!(ex_fast.styles.len(), ex_fast.styles.iter().count());
        for r in 0..=525u32 {
            for c in [0u32, 1, 2, 300] {
                assert_eq!(
                    ex_fast.explicit_style_of(r, c).map(|id| ex_fast_tbl.get(id)),
                    ex_ref.explicit_style_of(r, c).map(|id| ex_ref_tbl.get(id)),
                    "remap_existing explicit mismatch at ({r},{c})"
                );
            }
        }
    }

    #[test]
    fn has_formulas_caches_zero_after_sort_clear_and_structural_ops() {
        use crate::data_tools::CompactSort;
        use crate::model::{CellJournal, Sheet};

        let mut sh = Sheet::new("NoFormulas");
        let rows = 6_000u32;
        for r in 0..rows {
            sh.set(
                r,
                0,
                Cell {
                    value: Value::Number((rows - r) as f64),
                    formula: None,
                },
            );
            sh.set(
                r,
                1,
                Cell {
                    value: Value::Text(format!("K{:04}", r % 500).into()),
                    formula: None,
                },
            );
        }
        assert_eq!(sh.cells.formula_count.get(), Some(&0));

        // 1) CompactSort::apply_to_sheet (both NumericSort and general gather_rows ->
        //    install_gathered_columns) preserves cached 0 on formula-free sheets.
        let plan = CompactSort::plan_with_min_area(&sh, 0, (0, 0, rows - 1, 1), 0, true, false, 100)
            .unwrap()
            .unwrap();
        assert!(plan.apply_to_sheet(&mut sh) > 0);
        assert_eq!(sh.cells.formula_count.get(), Some(&0));
        assert!(!sh.cells.has_formulas());
        assert_eq!(sh.value(0, 0), Value::Number(1.0));

        // Sort by text column (general gather_rows path) also preserves cached 0.
        let plan_text =
            CompactSort::plan_with_min_area(&sh, 0, (0, 0, rows - 1, 1), 1, true, false, 100)
                .unwrap()
                .unwrap();
        assert!(plan_text.apply_to_sheet(&mut sh) > 0);
        assert_eq!(sh.cells.formula_count.get(), Some(&0));
        assert!(!sh.cells.has_formulas());

        // Subsequent Sheet::set writes stay O(1) with formula_count cached as 0.
        for r in 0..500u32 {
            sh.set(
                r,
                2,
                Cell {
                    value: Value::Number(r as f64),
                    formula: None,
                },
            );
        }
        assert_eq!(sh.cells.formula_count.get(), Some(&0));

        // 2) Partial clear_rect, remap_axis, permute_band, shift_col_band_rows all preserve Some(0).
        let mut cleared = CellJournal::default();
        assert!(sh.cells.clear_rect(0, 2, 499, 2, &mut cleared) == 500);
        assert_eq!(sh.cells.formula_count.get(), Some(&0));

        sh.cells
            .remap_axis(true, 100, |r| if r >= 100 { Some(r + 2) } else { Some(r) }, &mut cleared);
        assert_eq!(sh.cells.formula_count.get(), Some(&0));

        sh.cells.permute_band(true, 10, 30, |r| 39 - r, &mut cleared);
        assert_eq!(sh.cells.formula_count.get(), Some(&0));

        sh.cells
            .shift_col_band_rows(0, 0, 50, 3, true, &mut cleared);
        assert_eq!(sh.cells.formula_count.get(), Some(&0));

        // 3) get_mut invalidates formula_count; first has_formulas() caches 0 back on formula-free sheet.
        if let Some(cell) = sh.cells.get_mut(0, 0) {
            cell.value = Value::Number(42.0);
        }
        assert_eq!(sh.cells.formula_count.get(), None);
        assert!(!sh.cells.has_formulas());
        assert_eq!(sh.cells.formula_count.get(), Some(&0));

        // 4) Adding formulas, clearing an unrelated numeric column keeps exact count; clearing formulas
        //    invalidates and then has_formulas() caches 0 back.
        sh.set(
            5,
            3,
            Cell {
                value: Value::Number(1.0),
                formula: Some("=1+0".into()),
            },
        );
        sh.set(
            6,
            3,
            Cell {
                value: Value::Number(2.0),
                formula: Some("=1+1".into()),
            },
        );
        assert_eq!(sh.cells.formula_count.get(), Some(&2));
        assert!(sh.cells.has_formulas());

        // Clearing pure-numeric column 0 must not invalidate formula_count.
        assert!(sh.cells.clear_rect(0, 0, 10, 0, &mut cleared) > 0);
        assert_eq!(sh.cells.formula_count.get(), Some(&2));

        // Clearing formula column 3 removes all formulas; next has_formulas() re-caches 0.
        assert_eq!(sh.cells.clear_rect(0, 3, 20, 3, &mut cleared), 2);
        assert_eq!(sh.cells.formula_count.get(), None);
        assert!(!sh.cells.has_formulas());
        assert_eq!(sh.cells.formula_count.get(), Some(&0));

        // 5) Installing a formula-bearing GatheredColumn onto a formula-free store must NOT keep Some(0).
        let mut f_cells = vec![Cell::default(); 2];
        f_cells[0] = Cell {
            value: Value::Number(9.0),
            formula: Some("=4+5".into()),
        };
        let slab = ColSlab::Mixed(MixedSlab::from_vec(f_cells));
        let row_mask = slab.row_mask();
        let gathered = vec![GatheredColumn {
            col: 4,
            slabs: vec![Some(GatheredSlab {
                cells: Arc::new(slab),
                row_mask,
            })],
            len_delta: 1,
            has_formula: true,
            has_qual_formula: false,
            vacated_masks: Vec::new(),
            occupied_masks: Vec::new(),
        }];
        sh.cells.install_gathered_columns(0, 0, gathered, &mut cleared);
        assert_eq!(sh.cells.formula_count.get(), None);
        assert!(sh.cells.has_formulas());
        assert_eq!(sh.cells.formula_count(), 1);
    }

    #[test]
    fn loaded_pages_and_styles_builders_preserve_invariants_across_disjoint_and_overlap_merges() {
        let num = |n: f64| Cell {
            value: Value::Number(n),
            formula: None,
        };
        let txt = |s: &str| Cell {
            value: Value::Text(s.into()),
            formula: None,
        };
        let frm = |v: f64, f: &str| Cell {
            value: Value::Number(v),
            formula: Some(Arc::from(f)),
        };

        // 1) Formula-free multi-page batch (dense + dict text + far XFD column) keeps Some(0).
        let mut b0 = LoadedPagesBuilder::new(256);
        let mut ref_store = Store::default();
        for r in 0..600u32 {
            let c0 = num(r as f64);
            let c1 = txt(if r % 2 == 0 { "DeptA" } else { "DeptB" });
            b0.set(r, 0, c0.clone());
            b0.set(r, 1, c1.clone());
            ref_store.set(r, 0, c0);
            ref_store.set(r, 1, c1);
        }
        b0.set(300, 16_383, num(-0.0));
        ref_store.set(300, 16_383, num(-0.0));

        let mut store = Store::default();
        assert!(!store.install_loaded_pages(b0.finish()));
        assert_eq!(store.formula_count.get(), Some(&0));
        assert!(!store.has_formulas());
        assert_eq!(store.len(), ref_store.len());
        assert_eq!(store.used_bounds(), Some((0, 0, 599, 16_383)));
        assert_eq!(store.used_bounds(), ref_store.used_bounds());

        // 2) Overlapping mid-page merge + out-of-order rows + duplicate overwrites
        //    (num->num, num->formula, formula->num, formula->text, qualified '!').
        let mut b1 = LoadedPagesBuilder::new(64);
        // Out-of-order rows touching page 2, page 0, page 3
        let ops_b1: Vec<(u32, u32, Cell)> = vec![
            (550, 0, num(999.5)),
            (10, 0, frm(10.0, "=A1+1")),
            (11, 2, frm(20.0, "=Sheet2!B2*2")),
            (11, 2, frm(21.0, "=Sheet2!B3*2")), // duplicate within same chunk (last wins)
            (800, 5, frm(5.0, "=SUM(A1:A5)")),
            (800, 5, num(42.0)),                // formula overwritten by plain number in same chunk
            (260, 16_383, txt("FarText")),
        ];
        for (r, c, cell) in ops_b1 {
            b1.set(r, c, cell.clone());
            ref_store.set(r, c, cell);
        }
        assert!(store.install_loaded_pages(b1.finish()));
        assert_eq!(store.formula_count.get(), Some(&2));
        assert!(store.has_formulas());
        assert_eq!(store.len(), ref_store.len());
        assert_eq!(store.used_bounds(), ref_store.used_bounds());

        // 3) Second overlapping chunk overwrites a formula with a plain value and adds another formula.
        let mut b2 = LoadedPagesBuilder::new(16);
        let ops_b2: Vec<(u32, u32, Cell)> = vec![
            (10, 0, num(123.0)),                // overwrites formula at (10,0) across chunks
            (11, 2, txt("ReplacedFormula")),    // overwrites last formula on page 0
            (900, 4, frm(7.0, "=1+6")),         // disjoint new page with formula
        ];
        for (r, c, cell) in ops_b2 {
            b2.set(r, c, cell.clone());
            ref_store.set(r, c, cell);
        }
        assert!(store.install_loaded_pages(b2.finish()));
        assert_eq!(store.formula_count.get(), Some(&1));
        assert_eq!(store.formula_count(), 1);
        assert_eq!(store.len(), ref_store.len());
        assert_eq!(store.used_bounds(), ref_store.used_bounds());

        // Bit-for-bit equivalence across every occupied cell.
        let got: Vec<_> = store
            .iter()
            .map(|(k, c)| (k, c.into_owned()))
            .collect();
        let want: Vec<_> = ref_store
            .iter()
            .map(|(k, c)| (k, c.into_owned()))
            .collect();
        assert_eq!(got, want);
        assert_eq!(
            store.get_f64(300, 16_383).unwrap().to_bits(),
            (-0.0_f64).to_bits()
        );

        // 4) LoadedStylesBuilder + CellStyles::install_loaded_pages: uniform compression,
        //    Arc sharing across columns, sparse, far XFD, duplicates, and overlap merges.
        let mut sb0 = LoadedStylesBuilder::new(256);
        let mut ref_styles = CellStyles::default();
        for r in 0..256u32 {
            for c in [0u32, 1u32] {
                sb0.set(CellRef::new(r, c), 7);
                ref_styles.insert(CellRef::new(r, c), 7);
            }
            if r % 5 == 0 {
                sb0.set(CellRef::new(r, 2), (r % 13) as u16 + 1);
                ref_styles.insert(CellRef::new(r, 2), (r % 13) as u16 + 1);
            }
        }
        sb0.set(CellRef::new(500, 16_383), 9);
        ref_styles.insert(CellRef::new(500, 16_383), 9);

        let mut styles = CellStyles::default();
        let pages0 = sb0.finish();
        // Uniform columns 0 and 1 on page 0 share a single Arc<StyleColumn::Uniform(7)>.
        assert!(Arc::ptr_eq(
            pages0[0].page.get_col(0).unwrap(),
            pages0[0].page.get_col(1).unwrap()
        ));
        styles.install_loaded_pages(pages0);
        assert_eq!(styles.uniform_page_count(), 2);
        assert_eq!(styles.len(), ref_styles.len());
        assert_eq!(styles, ref_styles);

        // Overlapping chunk: sparse overwrite into uniform col 0, uniform overwrite over sparse col 2,
        // out-of-order + duplicate inside chunk.
        let mut sb1 = LoadedStylesBuilder::new(256);
        sb1.set(CellRef::new(10, 0), 3);
        sb1.set(CellRef::new(10, 0), 4); // duplicate last wins
        sb1.set(CellRef::new(2, 0), 8);  // out-of-order before 10
        ref_styles.insert(CellRef::new(10, 0), 3);
        ref_styles.insert(CellRef::new(10, 0), 4);
        ref_styles.insert(CellRef::new(2, 0), 8);
        for r in 0..256u32 {
            sb1.set(CellRef::new(r, 2), 11);
            ref_styles.insert(CellRef::new(r, 2), 11);
        }
        styles.install_loaded_pages(sb1.finish());
        assert_eq!(styles.len(), ref_styles.len());
        assert_eq!(styles, ref_styles);
        assert_eq!(styles.get(&CellRef::new(10, 0)), Some(&4));
        assert_eq!(styles.get(&CellRef::new(2, 0)), Some(&8));
        assert_eq!(styles.get(&CellRef::new(255, 2)), Some(&11));
        assert_eq!(styles.get(&CellRef::new(500, 16_383)), Some(&9));
    }

    #[test]
    fn or_shifted_bits_matches_bit_by_bit_oracle_across_all_boundaries() {
        let src: [u64; 4] = [
            0xA5A5_1234_5678_9ABC,
            0xF00D_CAFE_BABE_0123,
            0x0102_0408_1020_4080,
            0xDEAD_BEEF_7777_8889,
        ];
        let starts = [0usize, 1, 17, 63, 64, 65, 127, 128, 191, 192, 205, 255];
        let lens = [1usize, 2, 19, 50, 63, 64, 65, 128, 206, 256];
        let dsts = [0usize, 1, 13, 50, 63, 64, 65, 127, 128, 191, 192, 205, 255];
        for &s in &starts {
            for &len in &lens {
                if s + len > 256 {
                    continue;
                }
                for &d in &dsts {
                    if d + len > 256 {
                        continue;
                    }
                    let init: [u64; 4] = [0x0001_0000_0000_0000, 0, 0x8000_0000_0000_0000, 0];
                    let mut fast = init;
                    or_shifted_bits(&mut fast, &src, s, len, d);
                    let mut oracle = init;
                    for off in 0..len {
                        let sr = s + off;
                        if (src[sr / 64] & (1u64 << (sr % 64))) != 0 {
                            let dr = d + off;
                            oracle[dr / 64] |= 1u64 << (dr % 64);
                        }
                    }
                    assert_eq!(fast, oracle, "mismatch for s={s} len={len} d={d}");
                }
            }
        }
    }

    #[test]
    fn remap_axis_dict_lut_dense_skip_numbers_word_shift_and_styles_match_oracle() {
        use std::collections::BTreeMap;

        let build_fixture = || -> (Store, CellStyles, BTreeMap<(u32, u32), Cell>, BTreeMap<(u32, u32), u16>) {
            let mut store = Store::default();
            let mut styles = CellStyles::default();
            let mut oracle_cells = BTreeMap::new();
            let mut oracle_styles = BTreeMap::new();
            let cats: [Arc<str>; 5] = [
                "华东".into(),
                "华南".into(),
                "华北".into(),
                "西南".into(),
                "西北".into(),
            ];
            for r in 0..1_200u32 {
                // Col 0: Numbers with gaps across 64-bit word boundaries
                if r % 7 != 3 {
                    let c = Cell {
                        value: Value::Number(r as f64 * 1.25),
                        formula: None,
                    };
                    store.set(r, 0, c.clone());
                    oracle_cells.insert((r, 0), c);
                }
                // Col 1: Low-cardinality categorical text -> Dict slab (stays Dict after split)
                if r % 11 != 5 {
                    let c = Cell {
                        value: Value::text(cats[(r as usize) % cats.len()].clone()),
                        formula: None,
                    };
                    store.set(r, 1, c.clone());
                    oracle_cells.insert((r, 1), c);
                }
                // Col 2: Two pages with 90 disjoint Dict entries each -> split merges > 128 -> Dense fallback!
                let page_id = r / PAGE_ROWS;
                let tag = format!("D{page_id}_{}", (r % 90));
                let c2 = Cell {
                    value: Value::Text(tag.into()),
                    formula: None,
                };
                store.set(r, 2, c2.clone());
                oracle_cells.insert((r, 2), c2);
                // Col 3: High-cardinality text (> 128 unique per page) -> Dense slab (skip-dict path)
                let c3 = Cell {
                    value: Value::Text(format!("INV-{r:06}").into()),
                    formula: None,
                };
                store.set(r, 3, c3.clone());
                oracle_cells.insert((r, 3), c3);
                // Col 4: Sparse values (<= 32 per page)
                if r % 19 == 0 {
                    let c4 = Cell {
                        value: if r % 38 == 0 {
                            Value::Bool(true)
                        } else {
                            Value::Text(format!("SP-{r}").into())
                        },
                        formula: None,
                    };
                    store.set(r, 4, c4.clone());
                    oracle_cells.insert((r, 4), c4);
                }
                // Col 5: Mixed formulas + numbers
                let c5 = Cell {
                    value: Value::Number(r as f64),
                    formula: (r % 3 == 0).then(|| Arc::from(format!("=A{}+1", r + 1))),
                };
                store.set(r, 5, c5.clone());
                oracle_cells.insert((r, 5), c5);
                // Col 6: Far column XFD (16383)
                if r % 5 == 0 {
                    let c6 = Cell {
                        value: Value::Number((r * 10) as f64),
                        formula: None,
                    };
                    store.set(r, 16_383, c6.clone());
                    oracle_cells.insert((r, 16_383), c6);
                }

                // Styles:
                // Col 0: Uniform(7) across all rows
                styles.insert(CellRef::new(r, 0), 7);
                oracle_styles.insert((r, 0), 7);
                // Col 1: Uniform(11) on page 0..2, Uniform(12) on page 2.. (mixed Uniform across split!)
                let sid1 = if r < 512 { 11 } else { 12 };
                styles.insert(CellRef::new(r, 1), sid1);
                oracle_styles.insert((r, 1), sid1);
                // Col 2: Sparse styles across page boundaries
                if r % 4 == 1 || r % 13 == 0 {
                    let sid2 = ((r % 15) + 20) as u16;
                    styles.insert(CellRef::new(r, 2), sid2);
                    oracle_styles.insert((r, 2), sid2);
                }
                // Col 3: Uniform(3) with occasional gap at r == 600
                if r != 600 {
                    styles.insert(CellRef::new(r, 3), 3);
                    oracle_styles.insert((r, 3), 3);
                }
            }
            (store, styles, oracle_cells, oracle_styles)
        };

        let verify_against_oracle = |store: &Store,
                                     styles: &CellStyles,
                                     oracle_cells: &BTreeMap<(u32, u32), Cell>,
                                     oracle_styles: &BTreeMap<(u32, u32), u16>,
                                     label: &str| {
            let got_cells: BTreeMap<(u32, u32), Cell> = store
                .iter()
                .map(|(k, c)| ((k.row, k.col), c.into_owned()))
                .collect();
            assert_eq!(got_cells.len(), oracle_cells.len(), "{label}: cell count mismatch");
            assert_eq!(store.len(), oracle_cells.len(), "{label}: store.len() mismatch");
            assert_eq!(got_cells, *oracle_cells, "{label}: cell map mismatch");

            let got_styles: BTreeMap<(u32, u32), u16> = styles
                .iter()
                .map(|(k, &sid)| ((k.row, k.col), sid))
                .collect();
            assert_eq!(got_styles.len(), oracle_styles.len(), "{label}: style count mismatch");
            assert_eq!(styles.len(), oracle_styles.len(), "{label}: styles.len() mismatch");
            assert_eq!(got_styles, *oracle_styles, "{label}: style map mismatch");
        };

        let (mut store, mut styles, mut o_cells, mut o_styles) = build_fixture();
        // Verify source slab types before remap
        assert!(matches!(
            store.page(1).unwrap().cols.get(1).unwrap().as_ref(),
            ColSlab::Values(vs) if vs.is_dict_text()
        ));
        assert!(matches!(
            store.page(1).unwrap().cols.get(2).unwrap().as_ref(),
            ColSlab::Values(vs) if vs.is_dict_text()
        ));
        assert!(matches!(
            store.page(1).unwrap().cols.get(3).unwrap().as_ref(),
            ColSlab::Values(vs) if !vs.is_dict_text() && !vs.is_sparse()
        ));
        assert!(styles.page(1).unwrap().get_col(0).unwrap().is_uniform());

        // 1) Non-256-aligned InsertRows(at=17, n=50)
        let mut store_no_j = store.clone();
        let map_ins_r = |r: u32| Some(if r >= 17 { r + 50 } else { r });
        let mut cleared = CellJournal::default();
        store.remap_axis(true, 17, map_ins_r, &mut cleared);
        store_no_j.remap_axis_no_journal(true, 17, map_ins_r);
        styles.remap_axis(true, 17, map_ins_r);
        o_cells = o_cells
            .into_iter()
            .filter_map(|((r, c), v)| Some(((map_ins_r(r)?, c), v)))
            .collect();
        o_styles = o_styles
            .into_iter()
            .filter_map(|((r, c), v)| Some(((map_ins_r(r)?, c), v)))
            .collect();
        verify_against_oracle(&store, &styles, &o_cells, &o_styles, "InsertRows(17,50)");
        verify_against_oracle(&store_no_j, &styles, &o_cells, &o_styles, "InsertRows no_journal");
        // Col 1 Dict stays Dict on full split interior page 2!
        assert!(matches!(
            store.page(2).unwrap().cols.get(1).unwrap().as_ref(),
            ColSlab::Values(vs) if vs.is_dict_text()
        ));
        // Col 0 Uniform(7) stays Uniform(7) across non-aligned split on interior page 2!
        assert!(styles.page(2).unwrap().get_col(0).unwrap().is_uniform());

        // 2) Non-256-aligned DeleteRows(at=200, n=73)
        let map_del_r = |r: u32| {
            if r < 200 {
                Some(r)
            } else if r < 273 {
                None
            } else {
                Some(r - 73)
            }
        };
        store.remap_axis(true, 200, map_del_r, &mut cleared);
        store_no_j.remap_axis_no_journal(true, 200, map_del_r);
        styles.remap_axis(true, 200, map_del_r);
        o_cells = o_cells
            .into_iter()
            .filter_map(|((r, c), v)| Some(((map_del_r(r)?, c), v)))
            .collect();
        o_styles = o_styles
            .into_iter()
            .filter_map(|((r, c), v)| Some(((map_del_r(r)?, c), v)))
            .collect();
        verify_against_oracle(&store, &styles, &o_cells, &o_styles, "DeleteRows(200,73)");
        verify_against_oracle(&store_no_j, &styles, &o_cells, &o_styles, "DeleteRows no_journal");

        // 3) InsertCols(at=2, n=3) & DeleteCols(at=3, n=2)
        let map_ins_c = |c: u32| {
            if c >= 2 {
                c.checked_add(3).filter(|&nc| nc < crate::sync::MAX_COLS)
            } else {
                Some(c)
            }
        };
        store.remap_axis(false, 2, map_ins_c, &mut cleared);
        store_no_j.remap_axis_no_journal(false, 2, map_ins_c);
        styles.remap_axis(false, 2, map_ins_c);
        o_cells = o_cells
            .into_iter()
            .filter_map(|((r, c), v)| Some(((r, map_ins_c(c)?), v)))
            .collect();
        o_styles = o_styles
            .into_iter()
            .filter_map(|((r, c), v)| Some(((r, map_ins_c(c)?), v)))
            .collect();
        verify_against_oracle(&store, &styles, &o_cells, &o_styles, "InsertCols(2,3)");
        verify_against_oracle(&store_no_j, &styles, &o_cells, &o_styles, "InsertCols no_journal");

        let map_del_c = |c: u32| {
            if c < 3 {
                Some(c)
            } else if c < 5 {
                None
            } else {
                Some(c - 2)
            }
        };
        store.remap_axis(false, 3, map_del_c, &mut cleared);
        store_no_j.remap_axis_no_journal(false, 3, map_del_c);
        styles.remap_axis(false, 3, map_del_c);
        o_cells = o_cells
            .into_iter()
            .filter_map(|((r, c), v)| Some(((r, map_del_c(c)?), v)))
            .collect();
        o_styles = o_styles
            .into_iter()
            .filter_map(|((r, c), v)| Some(((r, map_del_c(c)?), v)))
            .collect();
        verify_against_oracle(&store, &styles, &o_cells, &o_styles, "DeleteCols(3,2)");
        verify_against_oracle(&store_no_j, &styles, &o_cells, &o_styles, "DeleteCols no_journal");
    }

    #[test]
    fn large_old_store_and_styles_off_thread_drop_releases_without_blocking() {
        use std::sync::atomic::Ordering;
        use std::time::{Duration, Instant};

        // 1) Small sheet (< LARGE_STORE_DISPOSAL_CELLS) drops synchronously without enqueueing.
        let mut small = crate::model::Sheet::new("Small");
        for r in 0..512u32 {
            small.set(
                r,
                0,
                Cell {
                    value: Value::Number(r as f64),
                    formula: None,
                },
            );
        }
        let enq_before_small = CORE_DISPOSAL_ENQUEUED.load(Ordering::Acquire);
        small.remap_cell_axis(true, 10, |r| Some(if r >= 10 { r + 5 } else { r }));
        assert_eq!(
            CORE_DISPOSAL_ENQUEUED.load(Ordering::Acquire),
            enq_before_small,
            "small sheet remap should not enqueue background disposal"
        );

        // 2) Large sheet (>= LARGE_STORE_DISPOSAL_CELLS) offloads displaced old Store & CellStyles
        //    and releases every old page Arc off-thread without leaking or blocking the caller.
        let mut large = crate::model::Sheet::new("Large");
        for r in 0..(LARGE_STORE_DISPOSAL_CELLS as u32 + 512) {
            large.set(
                r,
                0,
                Cell {
                    value: Value::Number(r as f64),
                    formula: None,
                },
            );
            large.styles.insert(CellRef::new(r, 0), 3);
        }
        let weak_old_page = Arc::downgrade(large.cells.page(10).expect("page 10 exists"));
        let weak_old_style = Arc::downgrade(large.styles.page(10).expect("style page 10 exists"));
        assert_eq!(weak_old_page.strong_count(), 1);
        assert_eq!(weak_old_style.strong_count(), 1);

        let enq_before = CORE_DISPOSAL_ENQUEUED.load(Ordering::Acquire);
        large.remap_cell_axis(true, 5, |r| Some(if r >= 5 { r + 13 } else { r }));
        assert!(
            CORE_DISPOSAL_ENQUEUED.load(Ordering::Acquire) > enq_before,
            "large sheet remap must offload old Store/CellStyles disposal"
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        while (weak_old_page.strong_count() > 0 || weak_old_style.strong_count() > 0)
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            weak_old_page.strong_count(),
            0,
            "disposal worker must release displaced Store pages"
        );
        assert_eq!(
            weak_old_style.strong_count(),
            0,
            "disposal worker must release displaced CellStyles pages"
        );

        // 3) Burst > channel capacity (32) must never deadlock or leak.
        let mut weaks = Vec::new();
        for _ in 0..48 {
            let sentinel = Arc::new(42u64);
            weaks.push(Arc::downgrade(&sentinel));
            offload_large_drop(sentinel);
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while weaks.iter().any(|w| w.strong_count() > 0) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            weaks.iter().all(|w| w.strong_count() == 0),
            "all burst offloaded items must be dropped cleanly"
        );
    }
}
