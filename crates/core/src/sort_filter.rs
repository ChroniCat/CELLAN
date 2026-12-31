//! 排序与筛选。
//!
//! 排序按 Excel 的规矩：整行搬运（值、公式、样式一起走），空格永远排在最后；
//! 数字按大小、文本按不区分大小写的字典序、布尔按真假。
//! 筛选不删数据，只把不匹配的行隐藏起来（隐藏 = 行高 0，和 Excel 一致）。

use crate::model::{Sheet, Value};
use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};

/// Fast non-cryptographic FxHasher (zero external crate dependency) for sort key dedup.
#[derive(Default)]
pub(crate) struct FxHasher {
    hash: u64,
}

impl Hasher for FxHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        const K: u64 = 0x517cc1b727220a95;
        let mut h = self.hash;
        let mut chunks = bytes.chunks_exact(8);
        for chunk in &mut chunks {
            let v = u64::from_ne_bytes(chunk.try_into().unwrap());
            h = (h.rotate_left(5) ^ v).wrapping_mul(K);
        }
        let rem = chunks.remainder();
        if rem.len() >= 4 {
            let v = u32::from_ne_bytes(rem[..4].try_into().unwrap()) as u64;
            h = (h.rotate_left(5) ^ v).wrapping_mul(K);
            for &b in &rem[4..] {
                h = (h.rotate_left(5) ^ b as u64).wrapping_mul(K);
            }
        } else {
            for &b in rem {
                h = (h.rotate_left(5) ^ b as u64).wrapping_mul(K);
            }
        }
        self.hash = h;
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        const K: u64 = 0x517cc1b727220a95;
        self.hash = (self.hash.rotate_left(5) ^ (i as u64)).wrapping_mul(K);
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        const K: u64 = 0x517cc1b727220a95;
        self.hash = (self.hash.rotate_left(5) ^ i).wrapping_mul(K);
    }

    #[inline]
    fn finish(&self) -> u64 {
        self.hash
    }
}

pub(crate) type FxHashMap<K, V> = HashMap<K, V, BuildHasherDefault<FxHasher>>;
pub(crate) type FxHashSet<K> = HashSet<K, BuildHasherDefault<FxHasher>>;

#[inline]
pub(crate) fn prefix_u64(bytes: &[u8]) -> u64 {
    let mut buf = [0u8; 8];
    let n = bytes.len().min(8);
    buf[..n].copy_from_slice(&bytes[..n]);
    u64::from_be_bytes(buf)
}

#[inline]
fn append_lowercase_into(s: &str, arena: &mut Vec<u8>) {
    if s.is_ascii() {
        let start = arena.len();
        arena.extend_from_slice(s.as_bytes());
        arena[start..].make_ascii_lowercase();
    } else if s.contains('Σ') {
        arena.extend_from_slice(s.to_lowercase().as_bytes());
    } else {
        let mut buf = [0u8; 4];
        for ch in s.chars() {
            for lc in ch.to_lowercase() {
                arena.extend_from_slice(lc.encode_utf8(&mut buf).as_bytes());
            }
        }
    }
}

#[inline]
fn merge_two_stable<T: Copy, F: Fn(&T, &T) -> Ordering>(
    a: &[T],
    b: &[T],
    out: &mut [T],
    cmp: &F,
) {
    let (mut i, mut j, mut k) = (0usize, 0usize, 0usize);
    while i < a.len() && j < b.len() {
        if cmp(&a[i], &b[j]) != Ordering::Greater {
            out[k] = a[i];
            i += 1;
        } else {
            out[k] = b[j];
            j += 1;
        }
        k += 1;
    }
    if i < a.len() {
        out[k..k + (a.len() - i)].copy_from_slice(&a[i..]);
    } else if j < b.len() {
        out[k..k + (b.len() - j)].copy_from_slice(&b[j..]);
    }
}

/// Persistent worker thread pool for data operations (sort, search, collation, pivot).
/// Eliminates per-call Windows OS thread creation overhead while staying zero-dependency,
/// panic-safe, re-entrancy-safe, and safe under concurrent callers.
pub(crate) mod data_pool {
    use std::cell::Cell;
    use std::collections::VecDeque;
    #[cfg(panic = "unwind")]
    use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
    use std::sync::{Arc, Condvar, Mutex, OnceLock};

    thread_local! {
        static IN_DATA_WORKER: Cell<bool> = const { Cell::new(false) };
    }

    struct JobState {
        func_ptr: *const (),
        trampoline: fn(*const (), usize),
        max_helpers: usize,
        helpers_joined: usize,
        helpers_finished: usize,
        closed: bool,
        #[cfg(panic = "unwind")]
        panic_payload: Option<Box<dyn std::any::Any + Send>>,
    }

    struct JobEntry {
        state: Mutex<JobState>,
        done_cv: Condvar,
    }

    // Safety: `func_ptr` points to a `Sync` closure on caller's stack which remains valid
    // until `CloseGuard` marks `closed = true` and waits for all joined helpers to finish.
    unsafe impl Send for JobState {}
    unsafe impl Sync for JobState {}
    unsafe impl Send for JobEntry {}
    unsafe impl Sync for JobEntry {}

    struct PoolShared {
        max_threads: usize,
        queue: Mutex<VecDeque<Arc<JobEntry>>>,
        wake_cv: Condvar,
    }

    static POOL_SHARED: OnceLock<Arc<PoolShared>> = OnceLock::new();

    pub(crate) fn wake_for_collect() {
        if let Some(shared) = POOL_SHARED.get() {
            let _q = shared.queue.lock().unwrap_or_else(|e| e.into_inner());
            shared.wake_cv.notify_all();
        }
    }

    fn shared_pool() -> &'static Arc<PoolShared> {
        POOL_SHARED.get_or_init(|| {
            let total = crate::parallel_budget::worker_limit().min(16);
            let bg_workers = total.saturating_sub(1);
            let shared = Arc::new(PoolShared {
                max_threads: total,
                queue: Mutex::new(VecDeque::new()),
                wake_cv: Condvar::new(),
            });
            for idx in 0..bg_workers {
                let shared_clone = Arc::clone(&shared);
                let builder = std::thread::Builder::new()
                    .name(format!("cellan-data-{idx}"))
                    .stack_size(2 * 1024 * 1024);
                let _ = builder.spawn(move || worker_loop(shared_clone));
            }
            shared
        })
    }

    fn worker_loop(shared: Arc<PoolShared>) {
        IN_DATA_WORKER.with(|flag| flag.set(true));
        let mut ever_ran_work = false;
        let mut ran_work = false;
        let mut seen_epoch = crate::formula::pool::collect_epoch();
        loop {
            let claimed = {
                let mut q = shared.queue.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    let mut found = None;
                    for job_arc in q.iter() {
                        let mut job = job_arc.state.lock().unwrap_or_else(|e| e.into_inner());
                        if !job.closed && job.helpers_joined < job.max_helpers {
                            job.helpers_joined += 1;
                            let tid = job.helpers_joined;
                            found = Some((Arc::clone(job_arc), job.func_ptr, job.trampoline, tid));
                            break;
                        }
                    }
                    if let Some(item) = found {
                        break item;
                    }
                    let cur_epoch = crate::formula::pool::collect_epoch();
                    if ever_ran_work && seen_epoch != cur_epoch {
                        if let Some(hook) = crate::formula::pool::worker_idle_hook() {
                            drop(q);
                            hook();
                            seen_epoch = cur_epoch;
                            ran_work = false;
                            q = shared.queue.lock().unwrap_or_else(|e| e.into_inner());
                            continue;
                        }
                        seen_epoch = cur_epoch;
                    }
                    if ran_work && let Some(hook) = crate::formula::pool::worker_idle_hook() {
                        let (next_q, wait_res) = shared
                            .wake_cv
                            .wait_timeout(q, std::time::Duration::from_millis(250))
                            .unwrap_or_else(|e| e.into_inner());
                        q = next_q;
                        if wait_res.timed_out() {
                            let has_claimable = q.iter().any(|job_arc| {
                                let job = job_arc.state.lock().unwrap_or_else(|e| e.into_inner());
                                !job.closed && job.helpers_joined < job.max_helpers
                            });
                            if !has_claimable {
                                let epoch_now = crate::formula::pool::collect_epoch();
                                drop(q);
                                hook();
                                seen_epoch = epoch_now;
                                ran_work = false;
                                q = shared.queue.lock().unwrap_or_else(|e| e.into_inner());
                            }
                        }
                    } else {
                        q = shared.wake_cv.wait(q).unwrap_or_else(|e| e.into_inner());
                    }
                }
            };
            ever_ran_work = true;
            ran_work = true;

            let (job_arc, func_ptr, trampoline, tid) = claimed;
            #[cfg(panic = "unwind")]
            let res = catch_unwind(AssertUnwindSafe(|| {
                trampoline(func_ptr, tid);
            }));
            #[cfg(not(panic = "unwind"))]
            trampoline(func_ptr, tid);

            let mut job = job_arc.state.lock().unwrap_or_else(|e| e.into_inner());
            #[cfg(panic = "unwind")]
            if let Err(payload) = res {
                if job.panic_payload.is_none() {
                    job.panic_payload = Some(payload);
                }
            }
            job.helpers_finished += 1;
            if job.closed && job.helpers_finished == job.helpers_joined {
                job_arc.done_cv.notify_all();
            }
        }
    }

    #[inline]
    pub(crate) fn max_workers() -> usize {
        shared_pool().max_threads
    }

    /// Execute `f(worker_id)` across up to `requested_threads` threads (caller runs `0`,
    /// persistent helpers assist as `1..requested_threads`). Callers must use dynamic work
    /// distribution (e.g., an `AtomicUsize` index) so completion does not depend on helper count.
    pub(crate) fn run_parallel<F>(requested_threads: usize, f: F)
    where
        F: Fn(usize) + Sync,
    {
        let shared = shared_pool();
        let threads = requested_threads.min(shared.max_threads);
        if threads <= 1 || IN_DATA_WORKER.with(Cell::get) {
            f(0);
            return;
        }
        // Keep the reservation until CloseGuard has joined every helper, even on unwind.
        let helpers = crate::parallel_budget::reserve_helpers(threads - 1);
        let threads = 1 + helpers.count;
        if threads == 1 {
            f(0);
            return;
        }

        fn trampoline<F: Fn(usize) + Sync>(ptr: *const (), tid: usize) {
            let func = unsafe { &*(ptr as *const F) };
            func(tid);
        }

        let job_arc = Arc::new(JobEntry {
            state: Mutex::new(JobState {
                func_ptr: (&f as *const F) as *const (),
                trampoline: trampoline::<F>,
                max_helpers: threads - 1,
                helpers_joined: 0,
                helpers_finished: 0,
                closed: false,
                #[cfg(panic = "unwind")]
                panic_payload: None,
            }),
            done_cv: Condvar::new(),
        });

        {
            let mut q = shared.queue.lock().unwrap_or_else(|e| e.into_inner());
            q.push_back(Arc::clone(&job_arc));
            if threads == 2 {
                shared.wake_cv.notify_one();
            } else {
                shared.wake_cv.notify_all();
            }
        }

        struct CloseGuard<'a> {
            shared: &'a PoolShared,
            job_arc: Arc<JobEntry>,
        }

        impl Drop for CloseGuard<'_> {
            fn drop(&mut self) {
                {
                    let mut q = self.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
                    let mut job = self.job_arc.state.lock().unwrap_or_else(|e| e.into_inner());
                    job.closed = true;
                    q.retain(|j| !Arc::ptr_eq(j, &self.job_arc));
                }
                let mut job = self.job_arc.state.lock().unwrap_or_else(|e| e.into_inner());
                while job.helpers_finished < job.helpers_joined {
                    job = self
                        .job_arc
                        .done_cv
                        .wait(job)
                        .unwrap_or_else(|e| e.into_inner());
                }
            }
        }

        let guard = CloseGuard {
            shared,
            job_arc: Arc::clone(&job_arc),
        };

        #[cfg(panic = "unwind")]
        {
            let caller_res = catch_unwind(AssertUnwindSafe(|| {
                f(0);
            }));
            drop(guard);
            if let Err(payload) = caller_res {
                resume_unwind(payload);
            }
            let helper_panic = job_arc
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .panic_payload
                .take();
            if let Some(payload) = helper_panic {
                resume_unwind(payload);
            }
        }
        #[cfg(not(panic = "unwind"))]
        {
            f(0);
            drop(guard);
        }
    }
}

/// Stable parallel merge sort using the persistent data worker pool for slices > 16,384 elements.
pub(crate) fn parallel_stable_sort<T, F>(slice: &mut [T], cmp: &F)
where
    T: Copy + Send + Sync,
    F: Fn(&T, &T) -> Ordering + Sync,
{
    const PAR_THRESHOLD: usize = 16_384;
    if slice.len() <= PAR_THRESHOLD {
        slice.sort_by(cmp);
        return;
    }
    let n_threads = data_pool::max_workers().min(8);
    if n_threads <= 1 {
        slice.sort_by(cmp);
        return;
    }
    let chunk_size = slice.len().div_ceil(n_threads);
    let mut runs: Vec<std::ops::Range<usize>> = Vec::with_capacity(n_threads);
    {
        let mut start = 0usize;
        while start < slice.len() {
            let end = (start + chunk_size).min(slice.len());
            runs.push(start..end);
            start = end;
        }
    }
    {
        let base_ptr = slice.as_mut_ptr() as usize;
        let next_run = std::sync::atomic::AtomicUsize::new(0);
        data_pool::run_parallel(runs.len().min(n_threads), |_| {
            loop {
                let idx = next_run.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if idx >= runs.len() {
                    break;
                }
                let r = &runs[idx];
                // Safety: `runs` are disjoint sub-ranges covering `slice`, and each `idx` is claimed once.
                let chunk = unsafe {
                    std::slice::from_raw_parts_mut(
                        (base_ptr as *mut T).add(r.start),
                        r.end - r.start,
                    )
                };
                chunk.sort_by(cmp);
            }
        });
    }
    let mut scratch = slice.to_vec();
    let mut in_scratch = false;
    while runs.len() > 1 {
        let mut next_runs = Vec::with_capacity(runs.len().div_ceil(2));
        let (src, dst): (&[T], &mut [T]) = if in_scratch {
            (&scratch, slice)
        } else {
            (slice, &mut scratch)
        };
        let mut tasks: Vec<(std::ops::Range<usize>, Option<std::ops::Range<usize>>, usize)> =
            Vec::with_capacity(runs.len().div_ceil(2));
        let mut dst_off = 0usize;
        let mut idx = 0usize;
        while idx < runs.len() {
            if idx + 1 < runs.len() {
                let a = runs[idx].clone();
                let b = runs[idx + 1].clone();
                let len = b.end - a.start;
                next_runs.push(a.start..b.end);
                tasks.push((a, Some(b), dst_off));
                dst_off += len;
                idx += 2;
            } else {
                let a = runs[idx].clone();
                let len = a.end - a.start;
                next_runs.push(a.clone());
                tasks.push((a, None, dst_off));
                dst_off += len;
                idx += 1;
            }
        }
        if tasks.len() > 1 {
            let dst_ptr = dst.as_mut_ptr() as usize;
            let next_task = std::sync::atomic::AtomicUsize::new(0);
            data_pool::run_parallel(tasks.len().min(n_threads), |_| {
                loop {
                    let ti = next_task.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if ti >= tasks.len() {
                        break;
                    }
                    let (ref a, ref b_opt, off) = tasks[ti];
                    let a_slice = &src[a.clone()];
                    let len = b_opt
                        .as_ref()
                        .map_or(a.end - a.start, |b| b.end - a.start);
                    // Safety: each task writes to a disjoint `[off..off+len]` slice of `dst`.
                    let out = unsafe {
                        std::slice::from_raw_parts_mut((dst_ptr as *mut T).add(off), len)
                    };
                    match b_opt {
                        Some(b) => merge_two_stable(a_slice, &src[b.clone()], out, cmp),
                        None => out.copy_from_slice(a_slice),
                    }
                }
            });
        } else if let Some((a, b_opt, off)) = tasks.into_iter().next() {
            let len = b_opt.as_ref().map_or(a.end - a.start, |b| b.end - a.start);
            let out = &mut dst[off..off + len];
            match b_opt {
                Some(b) => merge_two_stable(&src[a], &src[b], out, cmp),
                None => out.copy_from_slice(&src[a]),
            }
        }
        runs = next_runs;
        in_scratch = !in_scratch;
    }
    if in_scratch {
        slice.copy_from_slice(&scratch);
    }
}

/// 排序不能拆开合并格或数组。动态数组仅保护真实锚点、覆盖矩形及已登记尾格。
pub fn validate_sort_region(sheet: &Sheet, region: (u32, u32, u32, u32)) -> Result<(), String> {
    let (r1, c1, r2, c2) = region;
    let inside = |r: u32, c: u32| r >= r1 && r <= r2 && c >= c1 && c <= c2;
    if sheet.merges.iter().any(|&(a, b, c, d)| a <= r2 && c >= r1 && b <= c2 && d >= c1) {
        return Err("选区里有合并单元格，先取消合并再排序".into());
    }
    let array_range = sheet.arrays.iter().any(|&(_, (a, b, c, d))| a <= r2 && c >= r1 && b <= c2 && d >= c1);
    let spill_tail = sheet.spilled.iter().any(|key| inside(key.row, key.col));
    let spill_anchor = sheet.spill_shapes.iter().any(|(anchor, &(h, w))| {
        (h > 1 || w > 1)
            && anchor.row <= r2
            && anchor.col <= c2
            && anchor.row.saturating_add(h.saturating_sub(1)) >= r1
            && anchor.col.saturating_add(w.saturating_sub(1)) >= c1
    });
    if array_range || spill_tail || spill_anchor {
        return Err("选区涉及数组公式或溢出结果，先将数组转换为数值再排序".into());
    }
    Ok(())
}

/// 在一个矩形区域里按 `col` 列排序（col 必须是区域内的一列）。
/// 调用方须在完成后重建工作簿依赖图并重算，更新移动公式的缓存及跨表下游。
pub fn sort_range(
    sheet: &mut Sheet,
    r1: u32,
    c1: u32,
    r2: u32,
    c2: u32,
    col: u32,
    asc: bool,
) -> Result<(), String> {
    let order = sort_order(sheet, (r1, c1, r2, c2), col, asc, false)?;
    if !order.is_empty() {
        crate::data_tools::apply_line_permutation(sheet, (r1, c1, r2, c2), order, false);
    }
    Ok(())
}

/// 按行排序，以 `row` 为关键字重排区域内的列。
pub fn sort_range_by_row(
    sheet: &mut Sheet,
    r1: u32,
    c1: u32,
    r2: u32,
    c2: u32,
    row: u32,
    asc: bool,
) -> Result<(), String> {
    let order = sort_order(sheet, (r1, c1, r2, c2), row, asc, true)?;
    if !order.is_empty() {
        crate::data_tools::apply_line_permutation(sheet, (r1, c1, r2, c2), order, true);
    }
    Ok(())
}

pub fn plan_sort_axis(
    sheet: &Sheet,
    sheet_idx: usize,
    region: (u32, u32, u32, u32),
    key: u32,
    asc: bool,
    horizontal: bool,
) -> Result<crate::data_tools::RowChanges, String> {
    let order = sort_order(sheet, region, key, asc, horizontal)?;
    if order.is_empty() { return Ok(Default::default()); }
    Ok(crate::data_tools::reorder_lines(sheet, sheet_idx, region, order, horizontal, false))
}

/// Large-region single-axis sort planner: uses zero-`CellDelta` columnar `CompactSort`
/// on dense regions (>16k cells) while falling back to `RowChanges` on small/sparse selections.
/// Identity permutations (`moved == 0`) short-circuit cleanly with an empty `RowChanges`.
pub fn plan_large_sort_axis(
    sheet: &Sheet,
    sheet_idx: usize,
    region: (u32, u32, u32, u32),
    key: u32,
    asc: bool,
    horizontal: bool,
) -> Result<crate::data_tools::MultiSortPlan, String> {
    let (r1, c1, r2, c2) = region;
    if r1 > r2 || c1 > c2 {
        return Ok(crate::data_tools::MultiSortPlan::Cells(Default::default()));
    }
    let area = u64::from(r2 - r1 + 1) * u64::from(c2 - c1 + 1);
    if area > 16_384 {
        if let Some(compact) = crate::data_tools::CompactSort::plan_with_min_area(
            sheet, sheet_idx, region, key, asc, horizontal, 16_384,
        )? {
            if compact.moved_lines() == 0 {
                return Ok(crate::data_tools::MultiSortPlan::Cells(Default::default()));
            }
            return Ok(crate::data_tools::MultiSortPlan::Compact(compact));
        }
    }
    Ok(crate::data_tools::MultiSortPlan::Cells(plan_sort_axis(
        sheet, sheet_idx, region, key, asc, horizontal,
    )?))
}

#[derive(Clone, Copy)]
struct SortEntry {
    /// For Number: `f64::to_bits()`.
    /// For Text/Error: big-endian 8-byte prefix (or dense `u32` rank when ranked).
    /// For Bool: 0 or 1. For Empty: 0.
    payload: u64,
    line: u32,
    /// Top 3 bits: kind (0=Number, 1=Text, 2=Bool, 3=Error, 4=Empty); bottom 29 bits: span index.
    kind_aux: u32,
}

impl SortEntry {
    const KIND_NUM: u8 = 0;
    const KIND_TEXT: u8 = 1;
    const KIND_BOOL: u8 = 2;
    const KIND_ERR: u8 = 3;
    const KIND_EMPTY: u8 = 4;

    #[inline]
    fn new(line: u32, kind: u8, aux: u32, payload: u64) -> Self {
        Self {
            payload,
            line,
            kind_aux: ((kind as u32) << 29) | (aux & 0x1fff_ffff),
        }
    }

    #[inline]
    fn empty(line: u32) -> Self {
        Self::new(line, Self::KIND_EMPTY, 0, 0)
    }

    #[inline]
    fn kind(self) -> u8 {
        (self.kind_aux >> 29) as u8
    }

    #[inline]
    fn aux(self) -> u32 {
        self.kind_aux & 0x1fff_ffff
    }
}

pub(crate) fn sort_order(
    sheet: &Sheet,
    region: (u32, u32, u32, u32),
    key: u32,
    asc: bool,
    horizontal: bool,
) -> Result<Vec<u32>, String> {
    let (r1, c1, r2, c2) = region;
    let (first, last, lo, hi) = if horizontal {
        (c1, c2, r1, r2)
    } else {
        (r1, r2, c1, c2)
    };
    if last <= first {
        return Ok(Default::default());
    }
    if !(lo..=hi).contains(&key) {
        return Err(if horizontal {
            "排序关键字行不在选区里"
        } else {
            "排序列不在选区里"
        }
        .into());
    }
    validate_sort_region(sheet, region)?;

    let len = (last - first + 1) as usize;
    let mut entries: Vec<SortEntry> = (first..=last).map(SortEntry::empty).collect();
    let mut arena: Vec<u8> = Vec::new();
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut ptr_cache: FxHashMap<usize, (u32, u64)> = FxHashMap::default();
    let mut text_count = 0usize;
    let mut num_count = 0usize;
    let mut text_reserved = false;

    let mut encode_value = |line: u32, v: &Value| -> SortEntry {
        match v {
            Value::Number(n) => {
                num_count += 1;
                SortEntry::new(line, SortEntry::KIND_NUM, 0, n.to_bits())
            }
            Value::Text(t) => {
                text_count += 1;
                if !text_reserved && len >= 1024 {
                    text_reserved = true;
                    arena.reserve(len.saturating_mul(12).min(16 * 1024 * 1024));
                    spans.reserve(len.min(1_048_576));
                }
                let shared = std::sync::Arc::strong_count(t) > 1;
                let ptr = std::sync::Arc::as_ptr(t) as *const () as usize;
                if shared
                    && let Some(&(span_id, pref)) = ptr_cache.get(&ptr)
                {
                    return SortEntry::new(line, SortEntry::KIND_TEXT, span_id, pref);
                }
                let off = arena.len();
                append_lowercase_into(t, &mut arena);
                let byte_len = arena.len() - off;
                let pref = prefix_u64(&arena[off..off + byte_len]);
                let span_id = spans.len() as u32;
                spans.push((off, byte_len));
                if shared {
                    ptr_cache.insert(ptr, (span_id, pref));
                }
                SortEntry::new(line, SortEntry::KIND_TEXT, span_id, pref)
            }
            Value::Bool(b) => SortEntry::new(line, SortEntry::KIND_BOOL, 0, u64::from(*b)),
            Value::Error(e) => {
                let s = e.text().as_bytes();
                let off = arena.len();
                arena.extend_from_slice(s);
                let byte_len = s.len();
                let pref = prefix_u64(s);
                let span_id = spans.len() as u32;
                spans.push((off, byte_len));
                SortEntry::new(line, SortEntry::KIND_ERR, span_id, pref)
            }
            Value::Empty => SortEntry::empty(line),
        }
    };

    let mut extra_text_hits = 0usize;
    let mut extra_num_hits = 0usize;
    if !horizontal {
        let p_lo = first / crate::store::PAGE_ROWS;
        let p_hi = last / crate::store::PAGE_ROWS;
        let slabs = sheet.cells().col_page_slices(key, p_lo, p_hi);
        for (page_idx, slab_opt) in slabs.into_iter().enumerate() {
            let Some(slab) = slab_opt else {
                continue;
            };
            let base = (p_lo + page_idx as u32) * crate::store::PAGE_ROWS;
            let lo = first.saturating_sub(base) as usize;
            let end = ((last - base) as usize + 1).min(slab.len());
            if lo >= end {
                continue;
            }
            match slab {
                crate::store::ColSlab::Numbers(ns) => {
                    if let Some(slice) = ns.contiguous_slice(lo, end) {
                        extra_num_hits += end - lo;
                        for (i, &n) in slice.iter().enumerate() {
                            let line = base + (lo + i) as u32;
                            entries[(line - first) as usize] = SortEntry::new(
                                line,
                                SortEntry::KIND_NUM,
                                0,
                                n.to_bits(),
                            );
                        }
                    } else {
                        ns.for_each_occupied_in(lo, end, |r_off, n| {
                            let line = base + r_off as u32;
                            extra_num_hits += 1;
                            entries[(line - first) as usize] = SortEntry::new(
                                line,
                                SortEntry::KIND_NUM,
                                0,
                                n.to_bits(),
                            );
                        });
                    }
                }
                crate::store::ColSlab::Values(vs) => {
                    if let Some((codes, dict)) = vs.dict_text() {
                        let mut dict_enc: [Option<(u8, u32, u64)>; crate::store::DICT_TEXT_TABLE_LEN] =
                            [None; crate::store::DICT_TEXT_TABLE_LEN];
                        for r_off in lo..end {
                            let code = codes[r_off] as usize;
                            if code == 0 {
                                continue;
                            }
                            let line = base + r_off as u32;
                            if let Some((k, aux, pay)) = dict_enc[code] {
                                if k == SortEntry::KIND_TEXT {
                                    extra_text_hits += 1;
                                } else if k == SortEntry::KIND_NUM {
                                    extra_num_hits += 1;
                                }
                                entries[(line - first) as usize] = SortEntry::new(line, k, aux, pay);
                            } else {
                                let e = encode_value(line, &dict[code]);
                                dict_enc[code] = Some((e.kind(), e.aux(), e.payload));
                                entries[(line - first) as usize] = e;
                            }
                        }
                    } else {
                        vs.for_each_view_in(lo, end, |r_off, view| {
                            let line = base + r_off as u32;
                            match view {
                                crate::store::CellView::Number(n) => {
                                    extra_num_hits += 1;
                                    entries[(line - first) as usize] = SortEntry::new(
                                        line,
                                        SortEntry::KIND_NUM,
                                        0,
                                        n.to_bits(),
                                    );
                                }
                                crate::store::CellView::Value(val) if !val.is_empty() => {
                                    entries[(line - first) as usize] = encode_value(line, val);
                                }
                                _ => {}
                            }
                        });
                    }
                }
                crate::store::ColSlab::Mixed(cs) => {
                    cs.for_each_view_in(lo, end, |r_off, view| {
                        let line = base + r_off as u32;
                        match view {
                            crate::store::CellView::Number(n) => {
                                extra_num_hits += 1;
                                entries[(line - first) as usize] = SortEntry::new(
                                    line,
                                    SortEntry::KIND_NUM,
                                    0,
                                    n.to_bits(),
                                );
                            }
                            crate::store::CellView::Value(val) if !val.is_empty() => {
                                entries[(line - first) as usize] = encode_value(line, val);
                            }
                            crate::store::CellView::Cell(cell) if !cell.value.is_empty() => {
                                entries[(line - first) as usize] = encode_value(line, &cell.value);
                            }
                            crate::store::CellView::Shared { value, .. } => match value {
                                crate::store::SharedCellValue::Empty => {}
                                crate::store::SharedCellValue::Number(n) => {
                                    extra_num_hits += 1;
                                    entries[(line - first) as usize] = SortEntry::new(
                                        line,
                                        SortEntry::KIND_NUM,
                                        0,
                                        n.to_bits(),
                                    );
                                }
                                crate::store::SharedCellValue::Value(val) if !val.is_empty() => {
                                    entries[(line - first) as usize] = encode_value(line, val);
                                }
                                _ => {}
                            },
                            _ => {}
                        }
                    });
                }
            }
        }
    } else {
        for i in 0..len {
            let line = first + i as u32;
            let v = sheet.value_ref(key, line);
            if !v.is_empty() {
                entries[i] = encode_value(line, v.as_ref());
            }
        }
    }

    // Deduplicated text rank fast path: use Chinese Pinyin collation when any non-ASCII text exists
    // (unifying Quick Sort with Multi-Key Sort and Chinese Excel!), keeping ASCII pure-byte fast path.
    drop(encode_value);
    text_count += extra_text_hits;
    num_count += extra_num_hits;
    let has_non_ascii = text_count > 0 && !arena.is_ascii();
    let text_ranked = if text_count > 0 && ((spans.len() * 2 <= text_count && spans.len() > 1) || (has_non_ascii && spans.len() > 1)) {
        if has_non_ascii {
            let (key_arena, key_spans) =
                crate::collate::build_sort_key_arena_from_spans(&arena, &spans);
            let mut unique: Vec<(u64, u32)> = key_spans
                .iter()
                .enumerate()
                .map(|(id, &(off, blen))| {
                    let bytes = &key_arena[off..off + blen];
                    (prefix_u64(bytes), id as u32)
                })
                .collect();
            let ka_ref = key_arena.as_slice();
            let ks_ref = key_spans.as_slice();
            parallel_stable_sort(&mut unique, &|a, b| {
                a.0.cmp(&b.0).then_with(|| {
                    let (oa, la) = ks_ref[a.1 as usize];
                    let (ob, lb) = ks_ref[b.1 as usize];
                    ka_ref[oa..oa + la]
                        .cmp(&ka_ref[ob..ob + lb])
                })
            });
            let mut ranks = vec![0u32; spans.len()];
            let mut cur_rank = 0u32;
            for i in 0..unique.len() {
                if i > 0 {
                    let (op, lp) = ks_ref[unique[i - 1].1 as usize];
                    let (oc, lc) = ks_ref[unique[i].1 as usize];
                    if ka_ref[op..op + lp]
                        != ka_ref[oc..oc + lc]
                    {
                        cur_rank += 1;
                    }
                }
                ranks[unique[i].1 as usize] = cur_rank;
            }
            for e in &mut entries {
                let k = e.kind();
                if k == SortEntry::KIND_TEXT || k == SortEntry::KIND_ERR {
                    e.payload = ranks[e.aux() as usize] as u64;
                }
            }
        } else {
            let mut unique: Vec<(u64, u32)> = spans
                .iter()
                .enumerate()
                .map(|(id, &(off, blen))| {
                    let bytes = &arena[off..off + blen];
                    (prefix_u64(bytes), id as u32)
                })
                .collect();
            let arena_ref = arena.as_slice();
            let spans_ref = spans.as_slice();
            parallel_stable_sort(&mut unique, &|a, b| {
                a.0.cmp(&b.0).then_with(|| {
                    let (oa, la) = spans_ref[a.1 as usize];
                    let (ob, lb) = spans_ref[b.1 as usize];
                    arena_ref[oa..oa + la]
                        .cmp(&arena_ref[ob..ob + lb])
                })
            });
            let mut ranks = vec![0u32; spans.len()];
            let mut cur_rank = 0u32;
            for i in 0..unique.len() {
                if i > 0 {
                    let prev_id = unique[i - 1].1 as usize;
                    let cur_id = unique[i].1 as usize;
                    let (op, lp) = spans[prev_id];
                    let (oc, lc) = spans[cur_id];
                    if arena[op..op + lp]
                        != arena[oc..oc + lc]
                    {
                        cur_rank += 1;
                    }
                }
                ranks[unique[i].1 as usize] = cur_rank;
            }
            for e in &mut entries {
                let k = e.kind();
                if k == SortEntry::KIND_TEXT || k == SortEntry::KIND_ERR {
                    e.payload = ranks[e.aux() as usize] as u64;
                }
            }
        }
        true
    } else {
        false
    };

    let arena_ref = arena.as_slice();
    let spans_ref = spans.as_slice();
    if num_count == len {
        if asc {
            parallel_stable_sort(&mut entries, &|a, b| {
                f64::from_bits(a.payload)
                    .partial_cmp(&f64::from_bits(b.payload))
                    .unwrap_or(Ordering::Equal)
            });
        } else {
            parallel_stable_sort(&mut entries, &|a, b| {
                f64::from_bits(b.payload)
                    .partial_cmp(&f64::from_bits(a.payload))
                    .unwrap_or(Ordering::Equal)
            });
        }
    } else if text_count == len {
        if text_ranked {
            if asc {
                parallel_stable_sort(&mut entries, &|a, b| a.payload.cmp(&b.payload));
            } else {
                parallel_stable_sort(&mut entries, &|a, b| b.payload.cmp(&a.payload));
            }
        } else {
            let cmp_text = |a: &SortEntry, b: &SortEntry| -> Ordering {
                a.payload.cmp(&b.payload).then_with(|| {
                    let (oa, la) = spans_ref[a.aux() as usize];
                    let (ob, lb) = spans_ref[b.aux() as usize];
                    if la >= 8 && lb >= 8 {
                        arena_ref[(oa + 8) as usize..(oa + la) as usize]
                            .cmp(&arena_ref[(ob + 8) as usize..(ob + lb) as usize])
                    } else {
                        arena_ref[oa..oa + la]
                            .cmp(&arena_ref[ob..ob + lb])
                    }
                })
            };
            if asc {
                parallel_stable_sort(&mut entries, &cmp_text);
            } else {
                parallel_stable_sort(&mut entries, &|a, b| cmp_text(b, a));
            }
        }
    } else {
        let cmp = |a: &SortEntry, b: &SortEntry| -> Ordering {
            let ka = a.kind();
            let kb = b.kind();
            if ka == SortEntry::KIND_EMPTY || kb == SortEntry::KIND_EMPTY {
                return ka.cmp(&kb);
            }
            let ord = ka.cmp(&kb).then_with(|| match ka {
                SortEntry::KIND_NUM => f64::from_bits(a.payload)
                    .partial_cmp(&f64::from_bits(b.payload))
                    .unwrap_or(Ordering::Equal),
                SortEntry::KIND_BOOL => a.payload.cmp(&b.payload),
                _ => {
                    if text_ranked {
                        a.payload.cmp(&b.payload)
                    } else {
                        a.payload.cmp(&b.payload).then_with(|| {
                            let (oa, la) = spans_ref[a.aux() as usize];
                            let (ob, lb) = spans_ref[b.aux() as usize];
                            if la >= 8 && lb >= 8 {
                                arena_ref[(oa + 8) as usize..(oa + la) as usize]
                                    .cmp(&arena_ref[(ob + 8) as usize..(ob + lb) as usize])
                            } else {
                                arena_ref[oa..oa + la]
                                    .cmp(&arena_ref[ob..ob + lb])
                            }
                        })
                    }
                }
            });
            if asc { ord } else { ord.reverse() }
        };
        parallel_stable_sort(&mut entries, &cmp);
    }
    Ok(entries.into_iter().map(|e| e.line).collect())
}

/// 区域第一列是不是表头列：整列都是非空文本，且右侧出现过数字（按行排序时跳过它）
pub fn has_header_col(sheet: &Sheet, r1: u32, c1: u32, r2: u32, c2: u32) -> bool {
    if c2 <= c1 {
        return false;
    }
    let all_text = (r1..=r2).all(|r| {
        sheet.value_ref(r, c1).as_str().is_some_and(|t| !t.is_empty())
    });
    if !all_text {
        return false;
    }
    has_numeric(sheet, (r1, c1 + 1, r2, c2))
}

/// 带表头列判断的按行排序
pub fn sort_region_by_row(
    sheet: &mut Sheet,
    region: (u32, u32, u32, u32),
    row: u32,
    asc: bool,
) -> Result<(), String> {
    let (r1, c1, r2, c2) = region;
    if has_header_col(sheet, r1, c1, r2, c2) {
        sort_range_by_row(sheet, r1, c1 + 1, r2, c2, row, asc)
    } else {
        sort_range_by_row(sheet, r1, c1, r2, c2, row, asc)
    }
}

/// 区域第一行是不是表头：整行都是非空文本，且下面出现过数字
pub fn has_header(sheet: &Sheet, r1: u32, c1: u32, r2: u32, c2: u32) -> bool {
    if r2 <= r1 {
        return false;
    }
    let all_text = (c1..=c2).all(|c| {
        sheet.value_ref(r1, c).as_str().is_some_and(|t| !t.is_empty())
    });
    if !all_text {
        return false;
    }
    has_numeric(sheet, (r1 + 1, c1, r2, c2))
}

/// 推断排序区域顶部应保留不参与重排的标题行数：
/// - `0`：无标题（全部行参与排序）；
/// - `1`：单行表头（含数值表表头、样式区分的纯文本表头、筛选/表格表头、纵向合并列头底行）；
/// - `2+`：顶部含整行横幅或多级合并分组表头（如钉钉考勤表 `A1:A2` + `B1:L1` + 第 2 行列头）。
pub fn sort_header_rows(sheet: &Sheet, region: (u32, u32, u32, u32)) -> u32 {
    let (r1, c1, r2, c2) = region;
    if r2 <= r1 {
        return 0;
    }

    // 1. 尝试识别顶部横幅 / 多级合并分组父表头（兼容整表选区、从第 2 行开始的选区与单列选区如 K1:K131）
    let mut table_r1 = r1;
    let mut table_c1 = c1;
    let mut table_r2 = r2;
    let mut table_c2 = c2;
    if c1 == c2 || r1 > 0 {
        let seed_r = first_nonempty_row_in_cols(sheet, r1, r2, c1, c2).unwrap_or(r1);
        let (tr1, tc1, tr2, tc2) = current_region(sheet, seed_r, c1);
        if tc2 > tc1 && tr1 <= r1 && tr2.max(r2) > r1 {
            table_r1 = tr1;
            table_c1 = tc1;
            table_r2 = tr2.max(r2);
            table_c2 = tc2;
        }
    }
    if table_c2 > table_c1 && table_r2 > table_r1 + 1 {
        let max_hdr = (table_r1 + 8).min(r2.saturating_sub(1));
        let sel_c = (c1 == c2).then_some(c1);
        let leaf_hdr = skip_super_header_rows(
            sheet,
            table_r1,
            table_c1,
            table_r2,
            table_c2,
            max_hdr,
            sel_c,
        );
        if leaf_hdr > r1 {
            return (leaf_hdr - r1 + 1).min(r2 - r1);
        }
        // 选区从多级表头的最末列头行开始（如 A2:BX131 / K2:K131），该行本身就是列头
        if table_r1 < r1 && leaf_hdr == r1 {
            return 1;
        }
    }

    // 2. 经典单行表头（整行非空文本 + 下方出现数字）
    if has_header(sheet, r1, c1, r2, c2) {
        return 1;
    }

    // 3. 当前区域顶行已挂自动筛选或表格标题行
    if has_declared_sort_header(sheet, region) {
        return 1;
    }

    // 4. 样式区分的纯文本表头行（如全文本导出的考勤/名册表，且防斑马纹误判）
    if row_is_styled_text_header(sheet, r1, c1, r2, c2) {
        return 1;
    }

    0
}

/// A reorder snapshot omits filters and table definitions. Capture just their
/// contribution to header detection without scanning the data on the UI thread.
pub fn has_declared_sort_header(sheet: &Sheet, (r1, c1, r2, c2): (u32, u32, u32, u32)) -> bool {
    let overlaps_top = |(top, left, bottom, right)| {
        top == r1 && left <= c2 && right >= c1 && bottom > r1
    };
    r2 > r1 && (sheet.filter.as_ref().is_some_and(|f| overlaps_top(f.range))
        || sheet.tables.iter().any(|t| t.header_row && overlaps_top(t.range)))
}

fn row_is_styled_text_header(sheet: &Sheet, r1: u32, c1: u32, r2: u32, c2: u32) -> bool {
    if r2 <= r1 {
        return false;
    }
    let width = c2 - c1 + 1;
    // 过宽选区不做逐格样式扫描；正常业务表列数远小于 512
    if width > 512 {
        return false;
    }
    let merges_at_top: Vec<(u32, u32, u32, u32)> = sheet
        .merges
        .iter()
        .copied()
        .filter(|&(mr1, mc1, mr2, mc2)| mr1 <= r1 && mr2 >= r1 && mc1 <= c2 && mc2 >= c1)
        .collect();
    // 顶行含横向合并但未在前面被判为分组父表头时，不在这里误判为普通单行表头
    if merges_at_top.iter().any(|&(_, mc1, _, mc2)| mc2 > mc1) {
        return false;
    }
    let mut style_diff = 0u32;
    for c in c1..=c2 {
        let (src_r, src_c) = merges_at_top
            .iter()
            .find(|&&(mr1, mc1, mr2, mc2)| r1 >= mr1 && r1 <= mr2 && c >= mc1 && c <= mc2)
            .map(|&(mr1, mc1, _, _)| (mr1, mc1))
            .unwrap_or((r1, c));
        let Some(view) = sheet.get_view(src_r, src_c) else {
            return false;
        };
        if view.formula().is_some() {
            return false;
        }
        let is_nonempty_text = matches!(view.value().as_ref(), Value::Text(s) if !s.trim().is_empty());
        if !is_nonempty_text {
            return false;
        }
        let st_hdr = sheet.style_of(r1, c);
        let st_d1 = sheet.style_of(r1 + 1, c);
        let distinct_from_d2 = r2 < r1 + 2 || st_hdr != sheet.style_of(r1 + 2, c);
        if st_hdr != st_d1 && distinct_from_d2 {
            style_diff += 1;
        }
    }
    if width <= 2 {
        style_diff == width
    } else {
        style_diff.saturating_mul(2) >= width
    }
}

fn has_numeric(sheet: &Sheet, rect: (u32, u32, u32, u32)) -> bool {
    let (r1, c1, r2, c2) = rect;
    if r2 < r1 || c2 < c1 { return false; }
    let area = u64::from(r2 - r1 + 1) * u64::from(c2 - c1 + 1);
    if area > 4096 && area > sheet.len() as u64 * 4 {
        sheet.stored_cells().any(|(k, cell)| (r1..=r2).contains(&k.row)
            && (c1..=c2).contains(&k.col) && cell.as_f64().is_some())
    } else {
        (r1..=r2).any(|r| (c1..=c2).any(|c| sheet.get_f64(r, c).is_some()))
    }
}

/// 带表头判断的排序：有表头（含多行合并分组表头）就只排序下面的数据行
pub fn sort_region(sheet: &mut Sheet, region: (u32, u32, u32, u32), col: u32, asc: bool) -> Result<(), String> {
    let (r1, c1, r2, c2) = region;
    let skip = sort_header_rows(sheet, region);
    sort_range(sheet, r1.saturating_add(skip), c1, r2, c2, col, asc)
}

/// 以 (r, c) 为中心找出连续的数据区域（Excel 的「当前区域」）。
/// 采用逐轮 1 格边界扩展：使用 `Store` 页级 `row_mask` 与 `col_nonempty` 位图，
/// 既可在微秒级跳过百万空行，又严格止步于空白分隔行/列，绝不误串隔空表。
pub fn current_region(sheet: &Sheet, r: u32, c: u32) -> (u32, u32, u32, u32) {
    let Some((ur1, uc1, ur2, uc2)) = sheet.used_bounds() else {
        return (r, c, r, c);
    };
    if r > ur2.saturating_add(1)
        || r.saturating_add(1) < ur1
        || c > uc2.saturating_add(1)
        || c.saturating_add(1) < uc1
    {
        return (r, c, r, c);
    }
    let min_r = ur1.min(r);
    let max_r = ur2.max(r);
    let min_c = uc1.min(c);
    let max_c = uc2.max(c);
    let cells = sheet.cells();

    let mut r1 = r;
    let mut r2 = r;
    let mut c1 = c;
    let mut c2 = c;
    loop {
        let mut changed = false;
        let c_lo = c1.saturating_sub(1).max(min_c);
        let c_hi = c2.saturating_add(1).min(max_c);
        while r1 > min_r && cells.row_has_any_in(r1 - 1, c_lo, c_hi) {
            r1 -= 1;
            changed = true;
        }
        while r2 < max_r && cells.row_has_any_in(r2 + 1, c_lo, c_hi) {
            r2 += 1;
            changed = true;
        }
        let r_lo = r1.saturating_sub(1).max(min_r);
        let r_hi = r2.saturating_add(1).min(max_r);
        while c1 > min_c && cells.col_has_any_in(c1 - 1, r_lo, r_hi) {
            c1 -= 1;
            changed = true;
        }
        while c2 < max_c && cells.col_has_any_in(c2 + 1, r_lo, r_hi) {
            c2 += 1;
            changed = true;
        }
        if !changed {
            break;
        }
    }
    (r1, c1, r2, c2)
}

/// 为自动筛选（`Ctrl+Shift+L` / 工具栏「筛选」/ 按所选单元格的值筛选）推断筛选区域 `(header_row, c1, r2, c2)`。
///
/// 与 Excel / WPS 体验对齐：
/// - 选中多格时：
///   - 选中单行局部区域（如 `D2:I2`）：表头固定在所选行，列固定为所选列，向下连续扩展至数据末尾；
///   - 选中整行（如 `2:2`）：表头固定在所选行（绝不向上串到第 1 行标题），横向覆盖该行及下方连续数据列，向下连续扩展；
///   - 选中多行局部区域（如 `A2:I50`）：直接使用所选区域（整行/整列选择自动收窄到实际有效数据边界）；
/// - 选中单格（或单个合并格）时：
///   - 以 `current_region` 为基底，若用户点击在顶行之下（例如在 `E2` 点筛选，而第 1 行是整行合并大标题、
///     仅 `A1` 有文字的标题行、或多级分组表头如「基本信息」/「考勤统计」），自动跳过上方的横幅/分组父表头，
///     将筛选箭头准确落在真实列头行（如第 2 行）而非误跑到 `A1`。
pub fn infer_autofilter_range(
    sheet: &Sheet,
    sel_start: (u32, u32),
    sel_end: (u32, u32),
) -> Option<(u32, u32, u32, u32)> {
    const MAX_ROW_IDX: u32 = crate::sync::MAX_ROWS - 1;
    const MAX_COL_IDX: u32 = crate::sync::MAX_COLS - 1;

    let sr1 = sel_start.0.min(sel_end.0);
    let sc1 = sel_start.1.min(sel_end.1);
    let sr2 = sel_start.0.max(sel_end.0);
    let sc2 = sel_start.1.max(sel_end.1);

    let single_merged = sheet
        .merges
        .iter()
        .any(|&(mr1, mc1, mr2, mc2)| mr1 == sr1 && mc1 == sc1 && mr2 == sr2 && mc2 == sc2);
    let is_single_cell = (sr1 == sr2 && sc1 == sc2) || single_merged;

    if !is_single_cell {
        let full_rows = sc1 == 0 && sc2 >= MAX_COL_IDX;
        let full_cols = sr1 == 0 && sr2 >= MAX_ROW_IDX;

        if full_rows && full_cols {
            let (r1, c1, r2, c2) = sheet.used_bounds()?;
            if r2 <= r1 {
                return None;
            }
            let r1 = skip_super_header_rows(
                sheet,
                r1,
                c1,
                r2,
                c2,
                (r1 + 8).min(r2 - 1),
                None,
            );
            return (r2 > r1).then_some((r1, c1, r2, c2));
        }

        if full_rows {
            // 整行选择（如点行标 2 选 2:2）：表头严格钉在 sr1，绝不向上跨到标题行
            let (c1, c2) = row_span_col_bounds(sheet, sr1, sr2)?;
            if sr1 == sr2 {
                let (c1, r2, c2) = expand_region_from_fixed_top(sheet, sr1, c1, c2);
                return (r2 > sr1).then_some((sr1, c1, r2, c2));
            }
            return (sr2 > sr1).then_some((sr1, c1, sr2, c2));
        }

        if full_cols {
            // 整列选择（如点列标 K 或 B:L）：列锁定为 sc1..=sc2，跳过顶部空串占位及横幅/分组父表头
            let (r1, r2) = col_span_row_bounds(sheet, sc1, sc2)?;
            if r2 <= r1 {
                return None;
            }
            let (tr1, tc1, tr2, tc2) = current_region(sheet, r1, sc1);
            let table_r2 = tr2.max(r2);
            let header_r = if tc2 > tc1 && tr1 <= r1 && table_r2 > r1 + 1 {
                let refined = skip_super_header_rows(
                    sheet,
                    tr1,
                    tc1,
                    table_r2,
                    tc2,
                    (tr1 + 8).min(r2 - 1),
                    Some(sc1),
                );
                refined.max(r1)
            } else {
                r1
            };
            return (r2 > header_r).then_some((header_r, sc1, r2, sc2));
        }

        if sr1 == sr2 {
            // 单行局部选择（如 A2:I2 或 D2:I2）：表头钉在 sr1，列钉在 sc1..=sc2，向下连续扩展数据行
            let r2 = expand_down_contiguous(sheet, sr1, sc1, sc2);
            return (r2 > sr1).then_some((sr1, sc1, r2, sc2));
        }

        // 多行局部选择（如 A2:I50）：严格尊重用户框选
        return Some((sr1, sc1, sr2, sc2));
    }

    let sel_r = if single_merged && sc1 == sc2 { sr2 } else { sr1 };
    let sel_c = sc1;
    let (r1, c1, r2, c2) = current_region(sheet, sel_r, sel_c);
    if r2 <= r1 {
        return None;
    }
    let r1 = skip_super_header_rows(sheet, r1, c1, r2, c2, sel_r, Some(sel_c));
    (r2 > r1).then_some((r1, c1, r2, c2))
}

fn cell_is_nonempty(sheet: &Sheet, r: u32, c: u32) -> bool {
    sheet.get_view(r, c).is_some_and(|v| {
        v.formula().is_some()
            || match v.value().as_ref() {
                Value::Empty => false,
                Value::Text(s) => !s.trim().is_empty(),
                _ => true,
            }
    })
}

fn expand_down_contiguous(sheet: &Sheet, top_r: u32, c1: u32, c2: u32) -> u32 {
    let Some((_, _, ur2, _)) = sheet.used_bounds() else {
        return top_r;
    };
    let cells = sheet.cells();
    let mut r2 = top_r;
    while r2 < ur2 && cells.row_has_any_in(r2 + 1, c1, c2) {
        r2 += 1;
    }
    r2
}

fn expand_region_from_fixed_top(
    sheet: &Sheet,
    top_r: u32,
    mut c1: u32,
    mut c2: u32,
) -> (u32, u32, u32) {
    let Some((_, uc1, ur2, uc2)) = sheet.used_bounds() else {
        return (c1, top_r, c2);
    };
    let min_c = uc1.min(c1);
    let max_c = uc2.max(c2);
    let max_r = ur2.max(top_r);
    let cells = sheet.cells();
    let mut r2 = top_r;
    loop {
        let mut changed = false;
        let c_lo = c1.saturating_sub(1).max(min_c);
        let c_hi = c2.saturating_add(1).min(max_c);
        while r2 < max_r && cells.row_has_any_in(r2 + 1, c_lo, c_hi) {
            r2 += 1;
            changed = true;
        }
        let r_hi = r2.saturating_add(1).min(max_r);
        while c1 > min_c && cells.col_has_any_in(c1 - 1, top_r, r_hi) {
            c1 -= 1;
            changed = true;
        }
        while c2 < max_c && cells.col_has_any_in(c2 + 1, top_r, r_hi) {
            c2 += 1;
            changed = true;
        }
        if !changed {
            break;
        }
    }
    (c1, r2, c2)
}

fn row_span_col_bounds(sheet: &Sheet, r1: u32, r2: u32) -> Option<(u32, u32)> {
    let (ur1, uc1, ur2, uc2) = sheet.used_bounds()?;
    let lo_r = r1.max(ur1);
    let hi_r = r2.min(ur2);
    if lo_r > hi_r {
        return None;
    }
    let cells = sheet.cells();
    let mut first = (uc1..=uc2).find(|&c| cells.col_has_any_in(c, lo_r, hi_r));
    let mut last = (uc1..=uc2).rev().find(|&c| cells.col_has_any_in(c, lo_r, hi_r));
    for &(mr1, mc1, mr2, mc2) in &sheet.merges {
        if mr1 <= hi_r && mr2 >= lo_r && cell_is_nonempty(sheet, mr1, mc1) {
            first = Some(first.map_or(mc1, |v| v.min(mc1)));
            last = Some(last.map_or(mc2, |v| v.max(mc2)));
        }
    }
    Some((first?, last?))
}

fn row_has_nonempty_in(sheet: &Sheet, r: u32, lo_c: u32, hi_c: u32) -> bool {
    if !sheet.cells().row_has_any_in(r, lo_c, hi_c) {
        return false;
    }
    if hi_c - lo_c <= 256 {
        (lo_c..=hi_c).any(|c| cell_is_nonempty(sheet, r, c))
    } else {
        sheet.iter_rect_views((r, lo_c, r, hi_c)).any(|(_, v)| {
            v.formula().is_some()
                || match v.value().as_ref() {
                    Value::Empty => false,
                    Value::Text(s) => !s.trim().is_empty(),
                    _ => true,
                }
        })
    }
}

fn formula_calls_subtotal_or_aggregate(formula: &str) -> bool {
    crate::formula_call_names(formula)
        .any(|name| name.eq_ignore_ascii_case("SUBTOTAL") || name.eq_ignore_ascii_case("AGGREGATE"))
}

fn row_is_trailing_summary_in(sheet: &Sheet, r: u32, lo_c: u32, hi_c: u32) -> bool {
    if !sheet.cells().row_has_any_in(r, lo_c, hi_c) {
        return false;
    }
    let mut leading_text_checked = false;
    let mut leading_is_summary = false;
    if hi_c - lo_c <= 256 {
        for c in lo_c..=hi_c {
            let Some(v) = sheet.get_view(r, c) else {
                continue;
            };
            if v.formula()
                .is_some_and(|f| formula_calls_subtotal_or_aggregate(f.as_ref()))
            {
                return true;
            }
            if !leading_text_checked {
                match v.value().as_ref() {
                    Value::Empty => {
                        if v.formula().is_some() {
                            leading_text_checked = true;
                        }
                    }
                    Value::Text(s) if !s.trim().is_empty() => {
                        leading_text_checked = true;
                        leading_is_summary = crate::flashfill::is_summary_label(s.as_ref());
                    }
                    Value::Text(_) => {
                        if v.formula().is_some() {
                            leading_text_checked = true;
                        }
                    }
                    _ => {
                        leading_text_checked = true;
                    }
                }
            }
        }
        leading_is_summary
    } else {
        let mut min_col = u32::MAX;
        for (cell_ref, v) in sheet.iter_rect_views((r, lo_c, r, hi_c)) {
            let c = cell_ref.col;
            if v.formula()
                .is_some_and(|f| formula_calls_subtotal_or_aggregate(f.as_ref()))
            {
                return true;
            }
            let non_empty = v.formula().is_some()
                || match v.value().as_ref() {
                    Value::Empty => false,
                    Value::Text(s) => !s.trim().is_empty(),
                    _ => true,
                };
            if non_empty && c < min_col {
                min_col = c;
                leading_is_summary = match v.value().as_ref() {
                    Value::Text(s) => crate::flashfill::is_summary_label(s.as_ref()),
                    _ => false,
                };
            }
        }
        leading_is_summary
    }
}

/// For an ordinary worksheet AutoFilter (`sheet.filter`, NOT a structured `Table` filter),
/// expand `range.2` downward across contiguous non-empty rows directly below `range.2`.
/// Stops before any blank row, overlapping `Table` or `PivotTable`, preserves full vertical
/// merges, and excludes trailing `SUBTOTAL` / `AGGREGATE` summary rows.
pub fn expanded_ordinary_autofilter_range(
    sheet: &Sheet,
    range: (u32, u32, u32, u32),
    pivot_rects: &[(u32, u32, u32, u32)],
) -> (u32, u32, u32, u32) {
    let (r1, c1, r2, c2) = range;
    if r2 < r1 || c2 < c1 {
        return range;
    }
    if sheet.tables.iter().any(|t| t.filter_range() == Some(range)) {
        return range;
    }
    let mut max_row = sheet.used_bounds().map(|(_, _, ur2, _)| ur2).unwrap_or(0);
    let mut spans = Vec::new();
    for &(mr1, mc1, mr2, mc2) in &sheet.merges {
        #[cfg(test)]
        crate::capacity::expansion_cost::add("filter.merge", 1);
        if mr2 > r2 && mc1 <= c2 && mc2 >= c1 {
            let nonempty = cell_is_nonempty(sheet, mr1, mc1);
            if nonempty {
                max_row = max_row.max(mr2);
            }
            spans.push((mr1, mr2, nonempty));
        }
    }
    max_row = max_row.min(crate::sync::MAX_ROWS - 1);
    if r2 >= max_row {
        return range;
    }
    let blocked_at = sheet.tables.iter().map(|t| t.range)
        .chain(pivot_rects.iter().copied())
        .filter(|&(_, left, bottom, right)| bottom >= r1 && left <= c2 && right >= c1)
        .map(|rect| rect.0)
        .min()
        .unwrap_or(u32::MAX);

    // A vertical span can extend the candidate into more merges, even
    // across columns. A blank anchor cannot start an extension by itself.
    spans.sort_unstable();
    let mut next_span = spans.iter().copied().peekable();
    let mut cur = r2;
    let mut last_merged = r2;
    while cur < max_row {
        let next = cur + 1;
        let mut present = row_has_nonempty_in(sheet, next, c1, c2);
        let mut end = next;
        let mut vertical = false;
        while let Some(&(a, b, nonempty)) = next_span.peek() {
            if a > end {
                break;
            }
            next_span.next();
            present |= a <= next && b >= next && nonempty;
            vertical |= a < b;
            end = end.max(b).min(crate::sync::MAX_ROWS - 1);
        }
        if !present || end >= blocked_at {
            break;
        }
        if vertical {
            last_merged = end;
        }
        cur = end;
    }

    while cur > last_merged && row_is_trailing_summary_in(sheet, cur, c1, c2) {
        cur -= 1;
    }

    (r1, c1, cur, c2)
}

pub fn first_nonempty_row_in_cols(
    sheet: &Sheet,
    r1: u32,
    r2: u32,
    c1: u32,
    c2: u32,
) -> Option<u32> {
    let (ur1, uc1, ur2, uc2) = sheet.used_bounds()?;
    let lo_r = r1.max(ur1);
    let hi_r = r2.min(ur2);
    let lo_c = c1.max(uc1);
    let hi_c = c2.min(uc2);
    if lo_r > hi_r || lo_c > hi_c {
        return None;
    }
    (lo_r..=hi_r).find(|&r| row_has_nonempty_in(sheet, r, lo_c, hi_c))
}

fn col_span_row_bounds(sheet: &Sheet, c1: u32, c2: u32) -> Option<(u32, u32)> {
    let (ur1, uc1, ur2, uc2) = sheet.used_bounds()?;
    let lo_c = c1.max(uc1);
    let hi_c = c2.min(uc2);
    if lo_c > hi_c {
        return None;
    }
    let first = (ur1..=ur2).find(|&r| row_has_nonempty_in(sheet, r, lo_c, hi_c))?;
    let last = (ur1..=ur2)
        .rev()
        .find(|&r| row_has_nonempty_in(sheet, r, lo_c, hi_c))?;
    Some((first, last))
}

fn row_header_metrics(
    sheet: &Sheet,
    merges: &[(u32, u32, u32, u32)],
    r: u32,
    c1: u32,
    c2: u32,
) -> (usize, usize) {
    let mut slots = 0usize;
    let mut horiz_merged_cols = 0usize;
    for c in c1..=c2 {
        if let Some(&(mr1, mc1, _mr2, mc2)) = merges
            .iter()
            .find(|&&(mr1, mc1, mr2, mc2)| r >= mr1 && r <= mr2 && c >= mc1 && c <= mc2)
        {
            if mc2 > mc1 {
                horiz_merged_cols += 1;
                if c == mc1.max(c1) && cell_is_nonempty(sheet, mr1, mc1) {
                    slots += 1;
                }
            } else if cell_is_nonempty(sheet, mr1, mc1) {
                slots += 1;
            }
        } else if cell_is_nonempty(sheet, r, c) {
            slots += 1;
        }
    }
    (slots, horiz_merged_cols)
}

fn cell_is_blank_or_non_anchor_horiz_merge(
    sheet: &Sheet,
    merges: &[(u32, u32, u32, u32)],
    r: u32,
    c: u32,
) -> bool {
    if let Some(&(_mr1, mc1, _mr2, mc2)) = merges
        .iter()
        .find(|&&(mr1, mc1, mr2, mc2)| r >= mr1 && r <= mr2 && c >= mc1 && c <= mc2)
    {
        return mc2 > mc1 && c > mc1;
    }
    !cell_is_nonempty(sheet, r, c)
}

fn row_looks_like_column_header(
    sheet: &Sheet,
    merges: &[(u32, u32, u32, u32)],
    row: u32,
    c1: u32,
    c2: u32,
    r2: u32,
) -> bool {
    if row >= r2 {
        return false;
    }
    let data_r = row + 1;
    let mut total = 0usize;
    let mut text_count = 0usize;
    let mut num_count = 0usize;
    let mut data_num_count = 0usize;
    let mut style_diff_count = 0usize;

    for c in c1..=c2 {
        let (src_r, src_c) = merges
            .iter()
            .find(|&&(mr1, mc1, mr2, mc2)| row >= mr1 && row <= mr2 && c >= mc1 && c <= mc2)
            .map(|&(mr1, mc1, _, _)| (mr1, mc1))
            .unwrap_or((row, c));
        if let Some(view) = sheet.get_view(src_r, src_c) {
            let is_nonempty = view.formula().is_some()
                || match view.value().as_ref() {
                    Value::Empty => false,
                    Value::Text(s) => !s.trim().is_empty(),
                    _ => true,
                };
            if is_nonempty {
                total += 1;
                if view.formula().is_none() && matches!(view.value().as_ref(), Value::Text(_)) {
                    text_count += 1;
                } else if matches!(view.value().as_ref(), Value::Number(_)) {
                    num_count += 1;
                }
                if sheet.style_of(row, c) != sheet.style_of(data_r, c) {
                    style_diff_count += 1;
                }
            }
        }
        if let Some(dv) = sheet.get_view(data_r, c) {
            if matches!(dv.value().as_ref(), Value::Number(_)) {
                data_num_count += 1;
            }
        }
    }

    if total < 2 {
        return false;
    }
    text_count == total
        || style_diff_count.saturating_mul(2) >= total
        || (text_count.saturating_mul(2) >= total && data_num_count > num_count)
        || (num_count > 0 && data_num_count == 0)
}

pub(crate) fn skip_super_header_rows(
    sheet: &Sheet,
    mut r1: u32,
    c1: u32,
    r2: u32,
    c2: u32,
    max_header_r: u32,
    sel_c: Option<u32>,
) -> u32 {
    if c2 <= c1 || max_header_r <= r1 || r2 <= r1 + 1 {
        return r1;
    }
    let limit = max_header_r.min(r2 - 1);
    let top_merges: Vec<(u32, u32, u32, u32)> = sheet
        .merges
        .iter()
        .copied()
        .filter(|&(mr1, mc1, mr2, mc2)| {
            mr1 <= limit && mr2 >= r1 && mc1 <= c2 && mc2 >= c1
        })
        .collect();

    while r1 < limit && r1 + 1 < r2 {
        let next_r = r1 + 1;
        let (slots_r, horiz_merged_r) = row_header_metrics(sheet, &top_merges, r1, c1, c2);
        let (slots_next, _horiz_merged_next) =
            row_header_metrics(sheet, &top_merges, next_r, c1, c2);

        if slots_next < 2 {
            break;
        }

        // 情况 A：顶行是单格大标题或整行合并横幅（如 A1:Z1 合并或仅 A1 有文字，B1..Z1 为空）
        let is_single_title_banner = slots_r <= 1 && slots_next >= 2;

        // 情况 B：顶行是含水平合并的多级分组父表头（如「基本信息」/「考勤统计」），下一行展开为各列明细表头
        let is_grouped_super_header = horiz_merged_r > 0
            && slots_next > slots_r
            && row_looks_like_column_header(sheet, &top_merges, next_r, c1, c2, r2);

        // 情况 C：顶行是未合并的稀疏元信息/分组行（如仅 A1、J1 有分组名，其余留空），
        // 且用户所点列在顶行为空、下一行具备明显列头特征
        let above_sel_blank_or_horiz_sub = sel_c
            .is_some_and(|sc| cell_is_blank_or_non_anchor_horiz_merge(sheet, &top_merges, r1, sc));
        let is_sparse_metadata_row = horiz_merged_r == 0
            && slots_r >= 2
            && slots_r.saturating_mul(2) <= slots_next
            && above_sel_blank_or_horiz_sub
            && row_looks_like_column_header(sheet, &top_merges, next_r, c1, c2, r2);

        if is_single_title_banner || is_grouped_super_header || is_sparse_metadata_row {
            r1 = next_r;
        } else {
            break;
        }
    }
    r1
}

/// 比价方式：
/// - 文本类：Contains/NotContains/Begins/Ends
/// - 数值类：Eq/Ne/Gt/Ge/Lt/Le/Between（两边都能转成数字就按数字比，否则按文本比）
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum CmpOp {
    Eq,
    Ne,
    Gt,
    Ge,
    Lt,
    Le,
    Between,
    Contains,
    NotContains,
    Begins,
    Ends,
}

impl CmpOp {
    /// 菜单里的中文名
    pub fn label(&self) -> &'static str {
        match self {
            CmpOp::Eq => "等于",
            CmpOp::Ne => "不等于",
            CmpOp::Gt => "大于",
            CmpOp::Ge => "大于或等于",
            CmpOp::Lt => "小于",
            CmpOp::Le => "小于或等于",
            CmpOp::Between => "介于",
            CmpOp::Contains => "包含",
            CmpOp::NotContains => "不包含",
            CmpOp::Begins => "开头是",
            CmpOp::Ends => "结尾是",
        }
    }

    /// xlsx customFilter 的 operator 属性
    pub fn xml_operator(&self) -> &'static str {
        match self {
            CmpOp::Eq => "equal",
            CmpOp::Ne => "notEqual",
            CmpOp::Gt => "greaterThan",
            CmpOp::Ge => "greaterThanOrEqual",
            CmpOp::Lt => "lessThan",
            CmpOp::Le => "lessThanOrEqual",
            CmpOp::Between => "between",
            CmpOp::Contains => "contains",
            CmpOp::NotContains => "notContains",
            CmpOp::Begins => "beginsWith",
            CmpOp::Ends => "endsWith",
        }
    }

    pub fn from_xml(op: &str) -> Option<Self> {
        Some(match op {
            "equal" => CmpOp::Eq,
            "notEqual" => CmpOp::Ne,
            "greaterThan" => CmpOp::Gt,
            "greaterThanOrEqual" => CmpOp::Ge,
            "lessThan" => CmpOp::Lt,
            "lessThanOrEqual" => CmpOp::Le,
            "between" => CmpOp::Between,
            "contains" => CmpOp::Contains,
            "notContains" => CmpOp::NotContains,
            "beginsWith" => CmpOp::Begins,
            "endsWith" => CmpOp::Ends,
            _ => return None,
        })
    }

    /// 文本类还是数值类（决定菜单里显示「文本筛选」还是「数字筛选」）
    pub fn is_text(&self) -> bool {
        matches!(
            self,
            CmpOp::Contains | CmpOp::NotContains | CmpOp::Begins | CmpOp::Ends
        )
    }

    /// 文本条件本身允许通配符。外加的尾星必须独立于原模式末尾的字面波浪号。
    pub(crate) fn text_pattern(self, val: &str) -> String {
        debug_assert!(self.is_text());
        let mut pattern = String::with_capacity(val.len() + 3);
        if self != Self::Begins {
            pattern.push('*');
        }
        pattern.push_str(val);
        if self != Self::Ends {
            if val.bytes().rev().take_while(|&b| b == b'~').count() % 2 == 1 {
                pattern.push('~');
            }
            pattern.push('*');
        }
        pattern
    }
}

#[derive(Clone, Copy)]
enum WildTok {
    Star,
    Any,
    Lit(char),
}

#[derive(Clone, Copy)]
enum AsciiWildTok {
    Star,
    Any,
    Lit(u8),
}

/// Precompiled case-insensitive Excel wildcard matcher (`*`, `?`, `~` escape).
/// Matches ASCII strings in O(n) with zero heap allocations and Unicode strings
/// using a 64-char stack buffer (zero heap allocations for normal cell lengths).
struct CompiledWildcard {
    toks: Vec<WildTok>,
    ascii_toks: Option<Vec<AsciiWildTok>>,
    min_chars: usize,
    anchor: String,
    anchor_exact_bytes: bool,
    anchor_ascii_ci: bool,
}

impl CompiledWildcard {
    fn compile(pattern: &str, prefix_star: bool, suffix_star: bool) -> Self {
        let pat_lower = pattern.to_lowercase();
        let mut toks: Vec<WildTok> = Vec::with_capacity(pat_lower.len() + 2);
        if prefix_star {
            toks.push(WildTok::Star);
        }
        let mut it = pat_lower.chars();
        while let Some(ch) = it.next() {
            match ch {
                '~' => {
                    if let Some(next) = it.next() {
                        toks.push(WildTok::Lit(next));
                    } else {
                        toks.push(WildTok::Lit('~'));
                    }
                }
                '*' => {
                    if !matches!(toks.last(), Some(WildTok::Star)) {
                        toks.push(WildTok::Star);
                    }
                }
                '?' => toks.push(WildTok::Any),
                other => toks.push(WildTok::Lit(other)),
            }
        }
        if suffix_star && !matches!(toks.last(), Some(WildTok::Star)) {
            toks.push(WildTok::Star);
        }

        let mut min_chars = 0usize;
        let mut all_ascii = true;
        let mut best_start = 0usize;
        let mut best_len = 0usize;
        let mut cur_start = 0usize;
        let mut cur_len = 0usize;
        for (i, &t) in toks.iter().enumerate() {
            match t {
                WildTok::Star => {
                    cur_len = 0;
                }
                WildTok::Any => {
                    min_chars += 1;
                    cur_len = 0;
                }
                WildTok::Lit(c) => {
                    min_chars += 1;
                    if !c.is_ascii() {
                        all_ascii = false;
                    }
                    if cur_len == 0 {
                        cur_start = i;
                    }
                    cur_len += 1;
                    if cur_len > best_len {
                        best_start = cur_start;
                        best_len = cur_len;
                    }
                }
            }
        }

        let ascii_toks = all_ascii.then(|| {
            toks.iter()
                .map(|&t| match t {
                    WildTok::Star => AsciiWildTok::Star,
                    WildTok::Any => AsciiWildTok::Any,
                    WildTok::Lit(c) => AsciiWildTok::Lit(c as u8),
                })
                .collect()
        });

        let mut anchor = String::new();
        if best_len > 0 {
            for &t in &toks[best_start..best_start + best_len] {
                if let WildTok::Lit(c) = t {
                    anchor.push(c);
                }
            }
        }
        let anchor_exact_bytes = !anchor.is_empty()
            && anchor.chars().all(|ch| {
                ('\u{4E00}'..='\u{9FFF}').contains(&ch)
                    || (ch.is_ascii() && !ch.is_ascii_alphabetic())
            });
        let anchor_ascii_ci = !anchor_exact_bytes && !anchor.is_empty() && anchor.is_ascii();

        Self {
            toks,
            ascii_toks,
            min_chars,
            anchor,
            anchor_exact_bytes,
            anchor_ascii_ci,
        }
    }

    #[inline]
    fn matches(&self, text: &str) -> bool {
        if text.len() < self.min_chars {
            return false;
        }
        if !self.anchor.is_empty() {
            if self.anchor_exact_bytes {
                if !text.contains(&self.anchor) {
                    return false;
                }
            } else if self.anchor_ascii_ci && text.is_ascii() {
                if !ascii_contains_ci(text.as_bytes(), self.anchor.as_bytes()) {
                    return false;
                }
            }
        }
        if text.is_ascii()
            && let Some(ref atoks) = self.ascii_toks
        {
            return match_ascii_wildcard_ci(text.as_bytes(), atoks);
        }
        match_unicode_wildcard_ci(text, &self.toks)
    }
}

#[inline]
fn match_ascii_wildcard_ci(hay: &[u8], toks: &[AsciiWildTok]) -> bool {
    let (mut ti, mut pi) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;
    let hlen = hay.len();
    let plen = toks.len();
    while ti < hlen {
        if pi < plen {
            match toks[pi] {
                AsciiWildTok::Star => {
                    star_pi = Some(pi);
                    star_ti = ti;
                    pi += 1;
                    continue;
                }
                AsciiWildTok::Any => {
                    ti += 1;
                    pi += 1;
                    continue;
                }
                AsciiWildTok::Lit(c) if hay[ti].to_ascii_lowercase() == c => {
                    ti += 1;
                    pi += 1;
                    continue;
                }
                _ => {}
            }
        }
        if let Some(sp) = star_pi {
            star_ti += 1;
            ti = star_ti;
            pi = sp + 1;
        } else {
            return false;
        }
    }
    while pi < plen && matches!(toks[pi], AsciiWildTok::Star) {
        pi += 1;
    }
    pi == plen
}

#[inline]
fn match_char_wildcard(t: &[char], toks: &[WildTok], source_width: &[u8]) -> bool {
    let width = |pos: usize| usize::from(source_width.get(pos).copied().unwrap_or(1));
    let (mut ti, mut pi) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;
    while ti < t.len() {
        if pi < toks.len() {
            match toks[pi] {
                WildTok::Star if width(ti) != 0 => {
                    star_pi = Some(pi);
                    star_ti = ti;
                    pi += 1;
                    continue;
                }
                WildTok::Any if width(ti) != 0 => {
                    ti += width(ti);
                    pi += 1;
                    continue;
                }
                WildTok::Lit(c) if c == t[ti] => {
                    ti += 1;
                    pi += 1;
                    continue;
                }
                _ => {}
            }
        }
        if let Some(sp) = star_pi {
            star_ti += width(star_ti).max(1);
            ti = star_ti;
            pi = sp + 1;
        } else {
            return false;
        }
    }
    while pi < toks.len() && matches!(toks[pi], WildTok::Star) {
        pi += 1;
    }
    pi == toks.len()
}

fn match_unicode_wildcard_ci(text: &str, toks: &[WildTok]) -> bool {
    let mut stack_buf = ['\0'; 64];
    let heap_buf: Vec<char>;
    let t: &[char] = if !text.contains('Σ') {
        let mut n = 0usize;
        let mut overflow = false;
        'fill: for ch in text.chars() {
            for lc in ch.to_lowercase() {
                if n < 64 {
                    stack_buf[n] = lc;
                    n += 1;
                } else {
                    overflow = true;
                    break 'fill;
                }
            }
        }
        if !overflow {
            &stack_buf[..n]
        } else {
            heap_buf = text.to_lowercase().chars().collect();
            &heap_buf
        }
    } else {
        heap_buf = text.to_lowercase().chars().collect();
        &heap_buf
    };
    // U+0130 expands to two lowercase code points. Literals use the complete
    // folded text, but wildcard steps must stay on source character boundaries.
    if text.contains('İ') {
        let mut widths = Vec::with_capacity(t.len());
        for ch in text.chars() {
            let len = ch.to_lowercase().count();
            widths.push(len as u8);
            widths.resize(widths.len() + len - 1, 0);
        }
        match_char_wildcard(t, toks, &widths)
    } else {
        match_char_wildcard(t, toks, &[])
    }
}

/// Excel 风格通配符匹配（大小写不敏感；`*` 任意串、`?` 单字符、`~` 转义；零分配快路径）。
pub fn wildcard_match_ci(text: &str, pattern: &str) -> bool {
    if text.is_ascii() && pattern.is_ascii() {
        let pb = pattern.as_bytes();
        let mut stack = [AsciiWildTok::Star; 64];
        let mut n = 0usize;
        let mut i = 0usize;
        let mut overflow = false;
        while i < pb.len() {
            let tok = match pb[i] {
                b'~' => {
                    i += 1;
                    let lit = if i < pb.len() { pb[i].to_ascii_lowercase() } else { b'~' };
                    AsciiWildTok::Lit(lit)
                }
                b'*' => {
                    if n > 0 && matches!(stack[n - 1], AsciiWildTok::Star) {
                        i += 1;
                        continue;
                    }
                    AsciiWildTok::Star
                }
                b'?' => AsciiWildTok::Any,
                other => AsciiWildTok::Lit(other.to_ascii_lowercase()),
            };
            i += 1;
            if n < stack.len() {
                stack[n] = tok;
                n += 1;
            } else {
                overflow = true;
                break;
            }
        }
        if !overflow {
            return match_ascii_wildcard_ci(text.as_bytes(), &stack[..n]);
        }
    } else if !pattern.contains('Σ') {
        let mut stack = [WildTok::Star; 64];
        let mut n = 0usize;
        let mut overflow = false;
        let mut it = pattern.chars();
        'parse: while let Some(ch) = it.next() {
            match ch {
                '~' => {
                    if let Some(next) = it.next() {
                        for lc in next.to_lowercase() {
                            if n < stack.len() {
                                stack[n] = WildTok::Lit(lc);
                                n += 1;
                            } else {
                                overflow = true;
                                break 'parse;
                            }
                        }
                    } else if n < stack.len() {
                        stack[n] = WildTok::Lit('~');
                        n += 1;
                    } else {
                        overflow = true;
                        break 'parse;
                    }
                }
                '*' => {
                    if n == 0 || !matches!(stack[n - 1], WildTok::Star) {
                        if n < stack.len() {
                            stack[n] = WildTok::Star;
                            n += 1;
                        } else {
                            overflow = true;
                            break 'parse;
                        }
                    }
                }
                '?' => {
                    if n < stack.len() {
                        stack[n] = WildTok::Any;
                        n += 1;
                    } else {
                        overflow = true;
                        break 'parse;
                    }
                }
                other => {
                    for lc in other.to_lowercase() {
                        if n < stack.len() {
                            stack[n] = WildTok::Lit(lc);
                            n += 1;
                        } else {
                            overflow = true;
                            break 'parse;
                        }
                    }
                }
            }
        }
        if !overflow {
            return match_unicode_wildcard_ci(text, &stack[..n]);
        }
    }
    CompiledWildcard::compile(pattern, false, false).matches(text)
}

#[inline]
pub(crate) fn pattern_has_wildcard(s: &str) -> bool {
    s.contains('*') || s.contains('?') || s.contains('~')
}

/// Excel 自定义筛选仅在去掉外围星号后只剩普通文本时才可转为文本操作。
/// 含通配符或转义的模式按原样交给匹配器，避免将字面星号重新解释成通配符。
pub(crate) fn normalize_wildcard_op(op: CmpOp, val: String, is_str: bool) -> (CmpOp, String) {
    if is_str && matches!(op, CmpOp::Eq | CmpOp::Ne) {
        let simple = if let Some(inner) = val.strip_prefix('*').and_then(|s| s.strip_suffix('*')) {
            let kind = if op == CmpOp::Eq { CmpOp::Contains } else { CmpOp::NotContains };
            Some((kind, inner))
        } else if op == CmpOp::Eq {
            val.strip_suffix('*').map(|s| (CmpOp::Begins, s))
                .or_else(|| val.strip_prefix('*').map(|s| (CmpOp::Ends, s)))
        } else {
            None
        };
        if let Some((kind, inner)) = simple && !pattern_has_wildcard(inner) {
            return (kind, inner.to_owned());
        }
    }
    (op, val)
}

fn between_numeric_bounds(a: &str, b: &str) -> (Option<f64>, Option<f64>) {
    let parse = |s: &str| s.trim().parse::<f64>().ok().filter(|n| n.is_finite());
    (parse(a), parse(b))
}

fn between_bounds_ordered(lo: &str, hi: &str) -> bool {
    match between_numeric_bounds(lo, hi) {
        (Some(a), Some(b)) => a <= b,
        (None, None) => lo.to_lowercase() <= hi.to_lowercase(),
        _ => false,
    }
}

// 非数字单元格仍按文本比较，但两个数字端点的顺序必须与写入的 >=、<= 一致。
// 否则 5..25 会被重新排成 "25".."5"，额外选中 "3x"。
fn between_text_bounds(a: String, b: String) -> (String, String) {
    let ordered = match between_numeric_bounds(&a, &b) {
        (Some(x), Some(y)) => x <= y,
        _ => a <= b,
    };
    if ordered { (a, b) } else { (b, a) }
}

const LARGE_INTEGER: f64 = 9_007_199_254_740_992.0;

/// 大整数的最短十进制拼写和它实际代表的整数可能相差末尾几位。
pub(crate) fn filter_number_text(op: CmpOp, n: f64) -> String {
    if matches!(op, CmpOp::Eq | CmpOp::Ne) && n.abs() >= LARGE_INTEGER {
        format!("{n:.0}")
    } else {
        n.to_string()
    }
}

/// 超过 2^53 后，相邻十进制编号可能被舍入为同一浮点数。等值条件和
/// 文本格只有在整数原文能通过数值往返时才使用数字比较，否则精确匹配文本。
#[inline]
pub(crate) fn filter_operand_number(op: CmpOp, text: &str) -> Option<f64> {
    let text = text.trim();
    let n = text.parse::<f64>().ok().filter(|n| n.is_finite())?;
    if matches!(op, CmpOp::Eq | CmpOp::Ne) && n.abs() >= LARGE_INTEGER {
        let digits = text.strip_prefix(['-', '+']).unwrap_or(text);
        let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
        if whole.bytes().all(|b| b.is_ascii_digit())
            && fraction.bytes().all(|b| b == b'0')
        {
            // 常用长编号逐行比较不分配字符串。超过 u128 后不能使用饱和转换。
            let exact = if n.abs() < u128::MAX as f64 {
                whole.parse::<u128>().ok() == Some(n.abs() as u128)
            } else {
                whole.trim_start_matches('0') == filter_number_text(op, n.abs())
            };
            if !exact {
                return None;
            }
        }
    }
    Some(n)
}

/// 小数保留既有的绝对容差。较大金额允许连续加减造成的几次末位舍入，
/// 但差额达到半分时永不合并，避免把可区别的分币或整数编号选在一起。
#[inline]
pub(crate) fn filter_numbers_equal(a: f64, b: f64) -> bool {
    let diff = (a - b).abs();
    a == b || diff <= 1e-12
        || (diff < 0.005 && diff <= 4.0 * f64::EPSILON * a.abs().max(b.abs()))
}

/// 一条筛选条件（支持 Between 及 Excel 双条件 AND / OR 组合与通配符 `*`/`?`/`~`）
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Criterion {
    pub op: CmpOp,
    pub val: String,
    /// 只有 Between 用
    pub val2: Option<String>,
    /// 可选第二子条件：`(is_and, op2, val2)`，对应 Excel 自定义筛选「与 / 或」
    pub second: Option<(bool, CmpOp, String)>,
}

impl Criterion {
    pub fn new(op: CmpOp, val: impl Into<String>) -> Self {
        Self {
            op,
            val: val.into(),
            val2: None,
            second: None,
        }
    }

    pub fn between(a: impl Into<String>, b: impl Into<String>) -> Self {
        Self {
            op: CmpOp::Between,
            val: a.into(),
            val2: Some(b.into()),
            second: None,
        }
    }

    pub fn compound(
        op1: CmpOp,
        val1: impl Into<String>,
        is_and: bool,
        op2: CmpOp,
        val2: impl Into<String>,
    ) -> Self {
        Self {
            op: op1,
            val: val1.into(),
            val2: None,
            second: Some((is_and, op2, val2.into())),
        }
    }

    /// 介于允许倒序输入，写为两个独立比较时需要先排好上下界。
    pub(crate) fn ordered_between_bounds(&self) -> (&str, &str) {
        debug_assert_eq!(self.op, CmpOp::Between);
        let a = self.val.as_str();
        let b = self.val2.as_deref().unwrap_or("");
        if !between_bounds_ordered(a, b) && between_bounds_ordered(b, a) {
            (b, a)
        } else {
            (a, b)
        }
    }

    // 数字与文本不能共同排序。文件中的 >= 和 <= 各自选用数值或文本比较，
    // 首次筛选也要保留输入顺序，不能把无法解析的上界替换成下界。
    fn mixed_between_bounds(&self) -> Option<(&str, &str)> {
        if self.op != CmpOp::Between || self.second.is_some() {
            return None;
        }
        let hi = self.val2.as_deref()?;
        let (a, b) = between_numeric_bounds(&self.val, hi);
        (a.is_some() != b.is_some()).then_some((&self.val, hi))
    }

    /// 读取两条独立比较。仅当区间有序时才合并，保留矛盾条件与 OR 的原意。
    pub(crate) fn from_custom_pair(
        op1: CmpOp,
        val1: String,
        is_and: bool,
        op2: CmpOp,
        val2: String,
    ) -> Self {
        match (is_and, op1, op2) {
            (true, CmpOp::Ge, CmpOp::Le) if between_bounds_ordered(&val1, &val2) => {
                Self::between(val1, val2)
            }
            (true, CmpOp::Le, CmpOp::Ge) if between_bounds_ordered(&val2, &val1) => {
                Self::between(val2, val1)
            }
            _ => Self::compound(op1, val1, is_and, op2, val2),
        }
    }

    fn matches_single(op: CmpOp, val: &str, val2: Option<&str>, text: &str) -> bool {
        match op {
            CmpOp::Contains => {
                if pattern_has_wildcard(val) {
                    wildcard_match_ci(text, &op.text_pattern(val))
                } else {
                    text.to_lowercase().contains(&val.to_lowercase())
                }
            }
            CmpOp::NotContains => !Self::matches_single(CmpOp::Contains, val, None, text),
            CmpOp::Begins => {
                if pattern_has_wildcard(val) {
                    wildcard_match_ci(text, &op.text_pattern(val))
                } else {
                    text.to_lowercase().starts_with(&val.to_lowercase())
                }
            }
            CmpOp::Ends => {
                if pattern_has_wildcard(val) {
                    wildcard_match_ci(text, &op.text_pattern(val))
                } else {
                    text.to_lowercase().ends_with(&val.to_lowercase())
                }
            }
            _ => {
                if matches!(op, CmpOp::Eq | CmpOp::Ne) && pattern_has_wildcard(val) {
                    let hit = wildcard_match_ci(text, val);
                    return if op == CmpOp::Eq { hit } else { !hit };
                }
                // 数值优先，转不动就按文本比
                if let (Some(a), Some(b)) = (filter_operand_number(op, text), filter_operand_number(op, val)) {
                    return match op {
                        CmpOp::Eq => filter_numbers_equal(a, b),
                        CmpOp::Ne => !filter_numbers_equal(a, b),
                        CmpOp::Gt => a > b,
                        CmpOp::Ge => a >= b,
                        CmpOp::Lt => a < b,
                        CmpOp::Le => a <= b,
                        CmpOp::Between => {
                            let hi = val2
                                .and_then(|v| v.trim().parse::<f64>().ok().filter(|n| n.is_finite()))
                                .unwrap_or(b);
                            a >= b.min(hi) && a <= b.max(hi)
                        }
                        _ => true,
                    };
                }
                let t = text.to_lowercase();
                let v = val.to_lowercase();
                match op {
                    CmpOp::Eq => t == v,
                    CmpOp::Ne => t != v,
                    CmpOp::Gt => t > v,
                    CmpOp::Ge => t >= v,
                    CmpOp::Lt => t < v,
                    CmpOp::Le => t <= v,
                    CmpOp::Between => {
                        let (lo, hi) = between_text_bounds(v, val2.unwrap_or("").to_lowercase());
                        t >= lo && t <= hi
                    }
                    _ => true,
                }
            }
        }
    }

    /// 这条条件是否放行某个显示文本
    pub fn matches(&self, text: &str) -> bool {
        if let Some((lo, hi)) = self.mixed_between_bounds() {
            return Self::matches_single(CmpOp::Ge, lo, None, text)
                && Self::matches_single(CmpOp::Le, hi, None, text);
        }
        let first = Self::matches_single(self.op, &self.val, self.val2.as_deref(), text);
        if let Some((is_and, op2, val2)) = &self.second {
            let second = Self::matches_single(*op2, val2, None, text);
            if *is_and { first && second } else { first || second }
        } else {
            first
        }
    }
}

/// 前 N 项 / 后 N 项 / 前 N% / 后 N% 筛选（OOXML `<top10>`）
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TopFilter {
    pub top: bool,
    pub count: u32,
    pub percent: bool,
}

impl TopFilter {
    pub const MAX_ITEMS: u32 = 500;
    pub const MAX_PERCENT: u32 = 100;

    #[inline]
    pub fn max_count(percent: bool) -> u32 {
        if percent {
            Self::MAX_PERCENT
        } else {
            Self::MAX_ITEMS
        }
    }

    #[inline]
    pub fn clamped_count(percent: bool, count: u32) -> u32 {
        count.clamp(1, Self::max_count(percent))
    }

    #[inline]
    pub fn normalized(self) -> Self {
        Self {
            top: self.top,
            count: Self::clamped_count(self.percent, self.count),
            percent: self.percent,
        }
    }
}

/// 动态筛选：高于/低于平均值与动态日期（OOXML `<dynamicFilter>`）
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum DynamicFilter {
    AboveAverage,
    BelowAverage,
    Today,
    Yesterday,
    Tomorrow,
    ThisWeek,
    LastWeek,
    NextWeek,
    ThisMonth,
    LastMonth,
    NextMonth,
    ThisYear,
    LastYear,
    NextYear,
}

impl DynamicFilter {
    pub fn from_ooxml(s: &str) -> Option<Self> {
        Some(match s {
            "aboveAverage" => Self::AboveAverage,
            "belowAverage" => Self::BelowAverage,
            "today" => Self::Today,
            "yesterday" => Self::Yesterday,
            "tomorrow" => Self::Tomorrow,
            "thisWeek" => Self::ThisWeek,
            "lastWeek" => Self::LastWeek,
            "nextWeek" => Self::NextWeek,
            "thisMonth" => Self::ThisMonth,
            "lastMonth" => Self::LastMonth,
            "nextMonth" => Self::NextMonth,
            "thisYear" => Self::ThisYear,
            "lastYear" => Self::LastYear,
            "nextYear" => Self::NextYear,
            _ => return None,
        })
    }
    pub fn as_ooxml(self) -> &'static str {
        match self {
            Self::AboveAverage => "aboveAverage",
            Self::BelowAverage => "belowAverage",
            Self::Today => "today",
            Self::Yesterday => "yesterday",
            Self::Tomorrow => "tomorrow",
            Self::ThisWeek => "thisWeek",
            Self::LastWeek => "lastWeek",
            Self::NextWeek => "nextWeek",
            Self::ThisMonth => "thisMonth",
            Self::LastMonth => "lastMonth",
            Self::NextMonth => "nextMonth",
            Self::ThisYear => "thisYear",
            Self::LastYear => "lastYear",
            Self::NextYear => "nextYear",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::AboveAverage => "高于平均值",
            Self::BelowAverage => "低于平均值",
            Self::Today => "今天",
            Self::Yesterday => "昨天",
            Self::Tomorrow => "明天",
            Self::ThisWeek => "本周",
            Self::LastWeek => "上周",
            Self::NextWeek => "下周",
            Self::ThisMonth => "本月",
            Self::LastMonth => "上月",
            Self::NextMonth => "下月",
            Self::ThisYear => "今年",
            Self::LastYear => "去年",
            Self::NextYear => "明年",
        }
    }
    pub fn is_date(self) -> bool {
        !matches!(self, Self::AboveAverage | Self::BelowAverage)
    }
    /// Precompute the inclusive Excel day-serial interval `[lo, hi]` for dynamic date filters
    /// once per filter evaluation so per-row checks need only two integer comparisons.
    pub(crate) fn date_serial_range(
        self,
        today_serial: i64,
        sys: crate::model::DateSystem,
    ) -> Option<(i64, i64)> {
        self.date_range_with_week_epoch(today_serial, sys, sys)
    }

    fn date_range_with_week_epoch(
        self,
        today_serial: i64,
        sys: crate::model::DateSystem,
        week_epoch: crate::model::DateSystem,
    ) -> Option<(i64, i64)> {
        let (ty, tm, _) =
            crate::formula::functions::serial_to_date_in(sys, today_serial as f64)?;
        let max_serial =
            crate::formula::functions::date_to_serial_in(sys, 9999, 12, 31)? as i64;
        let month_bounds = |y: i32, m: u32| -> Option<(i64, i64)> {
            let lo = if !sys.is_1904() && y == 1900 && m == 1 {
                0
            } else {
                crate::formula::functions::date_to_serial_in(sys, y, m, 1)? as i64
            };
            let hi = if y == 9999 && m == 12 {
                max_serial
            } else {
                let (ny, nm) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
                crate::formula::functions::date_to_serial_in(sys, ny, nm, 1)? as i64 - 1
            };
            Some((lo, hi))
        };
        let year_bounds = |y: i32| -> Option<(i64, i64)> {
            let lo = if !sys.is_1904() && y == 1900 {
                0
            } else {
                crate::formula::functions::date_to_serial_in(sys, y, 1, 1)? as i64
            };
            let hi = crate::formula::functions::date_to_serial_in(sys, y, 12, 31)? as i64;
            Some((lo, hi))
        };
        let (lo, hi) = match self {
            Self::Today => (today_serial, today_serial),
            Self::Yesterday => (today_serial - 1, today_serial - 1),
            Self::Tomorrow => (today_serial + 1, today_serial + 1),
            Self::ThisWeek | Self::LastWeek | Self::NextWeek => {
                let dow = crate::formula::functions::sunday_weekday(week_epoch, today_serial);
                let ws = today_serial - dow;
                match self {
                    Self::ThisWeek => (ws, ws + 6),
                    Self::LastWeek => (ws - 7, ws - 1),
                    Self::NextWeek => (ws + 7, ws + 13),
                    _ => unreachable!(),
                }
            }
            Self::ThisMonth => month_bounds(ty, tm)?,
            Self::LastMonth => {
                let (wy, wm) = if tm == 1 { (ty - 1, 12) } else { (ty, tm - 1) };
                month_bounds(wy, wm)?
            }
            Self::NextMonth => {
                let (wy, wm) = if tm == 12 { (ty + 1, 1) } else { (ty, tm + 1) };
                month_bounds(wy, wm)?
            }
            Self::ThisYear => year_bounds(ty)?,
            Self::LastYear => year_bounds(ty - 1)?,
            Self::NextYear => year_bounds(ty + 1)?,
            Self::AboveAverage | Self::BelowAverage => return None,
        };
        let lo = lo.max(0);
        let hi = hi.min(max_serial);
        (lo <= hi).then_some((lo, hi))
    }

    /// Compatibility predicate: week rules interpret serials on the original
    /// 1900 weekday grid. Workbook filters use date_serial_range with the workbook epoch.
    pub fn matches_date(self, serial: f64, today_serial: i64, sys: crate::model::DateSystem) -> bool {
        if !serial.is_finite() || serial < 0.0 {
            return false;
        }
        let Some((lo, hi)) = self.date_range_with_week_epoch(
            today_serial, sys, crate::model::DateSystem::D1900,
        ) else {
            return false;
        };
        let d = serial.floor() as i64;
        d >= lo && d <= hi
    }
}

/// 按颜色筛选（单元格填充色或字体颜色）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum ColorFilter {
    /// 匹配指定背景填充色（`None` 表示无填充）。
    Fill(Option<[u8; 3]>),
    /// 匹配指定字体颜色。
    Font([u8; 3]),
}

/// Hour / minute / second constraints on an imported complete calendar date.
/// Unspecified preserves the existing year / month / day matcher.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    serde::Serialize,
    serde::Deserialize,
)]
pub enum DateClock {
    #[default]
    Unspecified,
    Hour(u8),
    Minute(u8, u8),
    Second(u8, u8, u8),
}

impl DateClock {
    pub fn is_unspecified(&self) -> bool {
        *self == Self::Unspecified
    }
    fn matches(self, h: u8, m: u8, s: u8) -> bool {
        match self {
            Self::Unspecified => true,
            Self::Hour(hour) => h == hour,
            Self::Minute(hour, min) => (h, m) == (hour, min),
            Self::Second(hour, min, sec) => (h, m, s) == (hour, min, sec),
        }
    }
}

/// 日期层级筛选节点（年、月、日，或含完整年月日的时、分、秒）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub struct DateGroupItem {
    pub year: i32,
    pub month: Option<u32>,
    pub day: Option<u32>,
    #[serde(default, skip_serializing_if = "DateClock::is_unspecified")]
    pub clock: DateClock,
}

impl DateGroupItem {
    // Earlier files also contain year + day with no month. That wildcard is
    // valid only for the old day-or-coarser match, not for a clock constraint.
    pub(crate) fn valid_clock(&self) -> bool {
        let (h, m, s) = match self.clock {
            DateClock::Unspecified => return true,
            DateClock::Hour(h) => (h, 0, 0),
            DateClock::Minute(h, m) => (h, m, 0),
            DateClock::Second(h, m, s) => (h, m, s),
        };
        matches!(self.month, Some(1..=12))
            && matches!(self.day, Some(1..=31))
            && h < 24
            && m < 60
            && s < 60
    }
    #[inline]
    pub fn matches(&self, y: i32, m: u32, d: u32) -> bool {
        if self.year != y {
            return false;
        }
        if let Some(mo) = self.month
            && mo != m
        {
            return false;
        }
        if let Some(da) = self.day
            && da != d
        {
            return false;
        }
        true
    }
}

/// Compile once per filter application or popup refresh. Imported groups may
/// contain year/month wildcards, while the picker emits individual dates.
pub struct DateGroupMatcher<'a> {
    groups: &'a [DateGroupItem],
    index: Option<FxHashSet<DateGroupItem>>,
    timed: bool,
    timed_dates: Option<FxHashSet<(i32, u32, u32)>>,
}

impl<'a> DateGroupMatcher<'a> {
    pub fn new(groups: &'a [DateGroupItem]) -> Self {
        let timed = groups.iter().any(|g| !g.clock.is_unspecified());
        let timed_dates = (timed && groups.len() > 8).then(|| {
            groups
                .iter()
                .filter_map(|g| {
                    if g.clock.is_unspecified() {
                        return None;
                    }
                    Some((g.year, g.month?, g.day?))
                })
                .collect()
        });
        Self {
            groups,
            index: (groups.len() > 8).then(|| groups.iter().copied().collect()),
            timed,
            timed_dates,
        }
    }

    #[inline]
    pub fn matches(&self, year: i32, month: u32, day: u32) -> bool {
        let Some(index) = &self.index else {
            return self.groups.iter().any(|g| g.matches(year, month, day));
        };
        self.timed_dates
            .as_ref()
            .is_some_and(|dates| dates.contains(&(year, month, day)))
            || Self::whole_day(index, year, month, day)
    }

    fn whole_day(index: &FxHashSet<DateGroupItem>, year: i32, month: u32, day: u32) -> bool {
        let has = |month, day| index.contains(&DateGroupItem {
            year, month, day, clock: DateClock::Unspecified,
        });
        has(Some(month), Some(day)) || has(Some(month), None)
            || has(None, None) || has(None, Some(day))
    }

    fn matches_serial(&self, sys: crate::model::DateSystem, serial: f64) -> bool {
        let Some((year, month, day)) = crate::formula::functions::serial_to_date_in(sys, serial)
        else {
            return false;
        };
        if !self.timed {
            return self.matches(year, month, day);
        }
        // A 15-significant-digit serial can round down at a whole
        // second. Half its last decimal unit plus binary roundoff recovers
        // 45292.3753472222 as 09:00:30. Preserve subsecond values away
        // from that interval. The maximum tolerance is below 0.6 ms.
        let secs = serial.fract() * 86400.0;
        let decimal = if serial >= 1e6 {
            5e-9
        } else if serial >= 1e5 {
            5e-10
        } else if serial >= 1e4 {
            5e-11
        } else {
            5e-12
        };
        let roundoff = (decimal + serial.max(1.0) * f64::EPSILON * 2.0) * 86400.0;
        let seconds = (secs + roundoff).floor().min(86399.0) as u32;
        let (h, m, s) = (
            (seconds / 3600) as u8,
            (seconds / 60 % 60) as u8,
            (seconds % 60) as u8,
        );
        let Some(index) = &self.index else {
            return self
                .groups
                .iter()
                .any(|g| g.matches(year, month, day) && g.clock.matches(h, m, s));
        };
        let has = |clock| {
            index.contains(&DateGroupItem {
                year,
                month: Some(month),
                day: Some(day),
                clock,
            })
        };
        Self::whole_day(index, year, month, day)
            || has(DateClock::Hour(h))
            || has(DateClock::Minute(h, m))
            || has(DateClock::Second(h, m, s))
    }
}

/// 筛选列里的日期树（年 -> 月 -> 日）、各日期/颜色计数、唯一填充/字体颜色及空白格状态。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ColumnFilterMeta {
    pub dates: std::collections::BTreeMap<i32, std::collections::BTreeMap<u32, std::collections::BTreeSet<u32>>>,
    /// 每个 `(年, 月, 日)` 在当前筛选列中出现的行数
    pub date_counts: std::collections::BTreeMap<(i32, u32, u32), u32>,
    pub fill_colors: Vec<Option<[u8; 3]>>,
    /// 与 `fill_colors` 一一对应的单元格行数
    pub fill_color_counts: Vec<u32>,
    pub font_colors: Vec<[u8; 3]>,
    /// 与 `font_colors` 一一对应的单元格行数
    pub font_color_counts: Vec<u32>,
    /// 该列数据区内（含合并数据格展开与级联隐藏语义）是否存在空白值。
    pub has_blanks: bool,
    /// 该列数据区内（含合并数据格展开与级联隐藏语义）空白值的行数计数。
    pub blank_count: u32,
}

/// 一个筛选器：区域 + 每列允许的值 / 条件 / 日期分组 / 颜色筛选 / 多色筛选 / Top10 / 动态筛选
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Filter {
    pub range: (u32, u32, u32, u32),
    /// 列号 → 允许出现文本值；没有条目的列不过滤（CoW 共享，避免 Sheet 克隆深拷几万唯一值）
    pub allows: crate::model::CellMetadata<u32, HashSet<String>>,
    /// 列号 → 条件（文本筛选/数字筛选/AND-OR/通配符）；和 allows 是「与」关系
    pub criteria: HashMap<u32, Criterion>,
    /// 列号 → 允许的日期层级分组（年 / 月 / 日）
    pub date_groups: HashMap<u32, Vec<DateGroupItem>>,
    /// 列号 → 单色按单元格填充色或字体色筛选（OOXML 兼容）
    pub color_filters: HashMap<u32, ColorFilter>,
    /// 列号 → 多色按单元格填充色或字体色筛选（命中任一颜色即保留，OR 语义）
    pub multi_color_filters: HashMap<u32, Vec<ColorFilter>>,
    /// 列号 → 前/后 N 项或 N% 筛选
    pub top_filters: HashMap<u32, TopFilter>,
    /// 列号 → 高于/低于平均或动态日期筛选
    pub dynamic_filters: HashMap<u32, DynamicFilter>,
}

/// 将筛选数据区内的合并单元格坐标 `(row, col)` 解析为其左上锚点 `(mr1, mc1)`。
/// 仅处理起始行严格位于表头行之下（`mr1 > header_row && (mr2 > mr1 || col > mc1)`）的数据区合并格；
/// 表头行及以上的合并格（如多级分组表头 `A1:A2`）绝不改写。
#[inline]
pub fn filter_data_merge_anchor(
    sheet: &Sheet,
    header_row: u32,
    row: u32,
    col: u32,
) -> (u32, u32) {
    if sheet.merges.is_empty() || row <= header_row {
        return (row, col);
    }
    if let Some((mr1, mc1, mr2, _mc2)) = sheet.merges.at(row, col)
        && mr1 > header_row
        && (mr2 > mr1 || col > mc1)
    {
        return (mr1, mc1);
    }
    (row, col)
}

#[inline]
fn is_value_blank(v: &Value) -> bool {
    match v {
        Value::Empty => true,
        Value::Text(s) => s.is_empty(),
        _ => false,
    }
}

#[inline]
fn ascii_contains_ci(hay: &[u8], needle_lower: &[u8]) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    if hay.len() < needle_lower.len() {
        return false;
    }
    let b0 = needle_lower[0];
    let end = hay.len() - needle_lower.len();
    for i in 0..=end {
        if hay[i].to_ascii_lowercase() == b0
            && hay[i..i + needle_lower.len()].eq_ignore_ascii_case(needle_lower)
        {
            return true;
        }
    }
    false
}

/// 一次编译、逐行复用的筛选条件。网格、状态栏与核心计算共用同一匹配语义。
pub struct CompiledCriterion {
    op: CmpOp,
    num1: Option<f64>,
    num2: Option<f64>,
    lower1: String,
    lower2: String,
    ascii_only: bool,
    wildcard: Option<CompiledWildcard>,
    second: Option<(bool, Box<CompiledCriterion>)>,
}

impl CompiledCriterion {
    // An Advanced Filter condition cell may be a calculation result. Only
    // literal text needs the operator/wildcard parser.
    fn advanced(value: &Value) -> Option<Self> {
        if let Value::Number(n) = *value && n.is_finite() {
            return Some(Self {
                op: CmpOp::Eq,
                num1: Some(n),
                num2: None,
                lower1: filter_number_text(CmpOp::Eq, n),
                lower2: String::new(),
                ascii_only: true,
                wildcard: None,
                second: None,
            });
        }
        value.with_display_str(|text| {
            (!text.trim().is_empty()).then(|| Self::new(&parse_adv_cell_criterion(text)))
        })
    }

    pub fn new(c: &Criterion) -> Self {
        if let Some((lo, hi)) = c.mixed_between_bounds() {
            return Self::new(&Criterion::compound(CmpOp::Ge, lo, true, CmpOp::Le, hi));
        }
        let num1 = if c.op.is_text() {
            None
        } else {
            filter_operand_number(c.op, &c.val)
        };
        let num2 = if c.op == CmpOp::Between {
            c.val2
                .as_deref()
                .and_then(|v| v.trim().parse::<f64>().ok().filter(|n| n.is_finite()))
                .or(num1)
        } else {
            None
        };
        let lower1 = c.val.to_lowercase();
        let lower2 = c.val2.as_deref().unwrap_or("").to_lowercase();
        let (lower1, lower2) = if c.op == CmpOp::Between {
            between_text_bounds(lower1, lower2)
        } else {
            (lower1, lower2)
        };
        let ascii_only = lower1.is_ascii() && lower2.is_ascii();
        let wildcard = if pattern_has_wildcard(&c.val) {
            match c.op {
                CmpOp::Eq | CmpOp::Ne => Some(CompiledWildcard::compile(&c.val, false, false)),
                CmpOp::Contains | CmpOp::NotContains => {
                    Some(CompiledWildcard::compile(&c.val, true, true))
                }
                CmpOp::Begins => Some(CompiledWildcard::compile(&c.val, false, true)),
                CmpOp::Ends => Some(CompiledWildcard::compile(&c.val, true, false)),
                _ => None,
            }
        } else {
            None
        };
        let second = c.second.as_ref().map(|(is_and, op2, v2)| {
            (*is_and, Box::new(CompiledCriterion::new(&Criterion::new(*op2, v2.clone()))))
        });
        Self {
            op: c.op,
            num1,
            num2,
            lower1,
            lower2,
            ascii_only,
            wildcard,
            second,
        }
    }

    #[inline]
    fn matches_num(&self, a: f64, b: f64) -> bool {
        match self.op {
            CmpOp::Eq => filter_numbers_equal(a, b),
            CmpOp::Ne => !filter_numbers_equal(a, b),
            CmpOp::Gt => a > b,
            CmpOp::Ge => a >= b,
            CmpOp::Lt => a < b,
            CmpOp::Le => a <= b,
            CmpOp::Between => {
                let hi = self.num2.unwrap_or(b);
                a >= b.min(hi) && a <= b.max(hi)
            }
            _ => true,
        }
    }

    fn matches_str_single(&self, text: &str) -> bool {
        // 比较大小时 *、?、~ 是普通字符，只有模式匹配运算符会生成 wildcard。
        if let Some(w) = &self.wildcard {
            return w.matches(text) != matches!(self.op, CmpOp::Ne | CmpOp::NotContains);
        }
        if self.op.is_text() {
            if self.ascii_only && text.is_ascii() {
                let tb = text.as_bytes();
                let nb = self.lower1.as_bytes();
                return match self.op {
                    CmpOp::Contains => ascii_contains_ci(tb, nb),
                    CmpOp::NotContains => !ascii_contains_ci(tb, nb),
                    CmpOp::Begins => tb.len() >= nb.len() && tb[..nb.len()].eq_ignore_ascii_case(nb),
                    CmpOp::Ends => {
                        tb.len() >= nb.len() && tb[tb.len() - nb.len()..].eq_ignore_ascii_case(nb)
                    }
                    _ => unreachable!(),
                };
            }
            let low = text.to_lowercase();
            return match self.op {
                CmpOp::Contains => low.contains(&self.lower1),
                CmpOp::NotContains => !low.contains(&self.lower1),
                CmpOp::Begins => low.starts_with(&self.lower1),
                CmpOp::Ends => low.ends_with(&self.lower1),
                _ => unreachable!(),
            };
        }
        if let Some(b) = self.num1 {
            let trimmed = text.trim();
            if trimmed
                .as_bytes()
                .first()
                .is_some_and(|ch| ch.is_ascii_digit() || matches!(ch, b'+' | b'-' | b'.' | b'i' | b'I' | b'n' | b'N'))
                && let Some(a) = filter_operand_number(self.op, trimmed)
            {
                return self.matches_num(a, b);
            }
        }
        if self.ascii_only && text.is_ascii() {
            let tb = text.as_bytes();
            let vb = self.lower1.as_bytes();
            // 不为每个 ASCII 单元格分配大小写转换副本。
            let cmp = |lower: &[u8]| tb.iter().map(u8::to_ascii_lowercase).cmp(lower.iter().copied());
            return match self.op {
                CmpOp::Eq => tb.eq_ignore_ascii_case(vb),
                CmpOp::Ne => !tb.eq_ignore_ascii_case(vb),
                CmpOp::Gt => cmp(vb).is_gt(),
                CmpOp::Ge => cmp(vb).is_ge(),
                CmpOp::Lt => cmp(vb).is_lt(),
                CmpOp::Le => cmp(vb).is_le(),
                CmpOp::Between => cmp(vb).is_ge() && cmp(self.lower2.as_bytes()).is_le(),
                _ => true,
            };
        }
        let t = text.to_lowercase();
        let v = &self.lower1;
        match self.op {
            CmpOp::Eq => &t == v,
            CmpOp::Ne => &t != v,
            CmpOp::Gt => &t > v,
            CmpOp::Ge => &t >= v,
            CmpOp::Lt => &t < v,
            CmpOp::Le => &t <= v,
            CmpOp::Between => &t >= v && &t <= &self.lower2,
            _ => true,
        }
    }

    fn matches_str(&self, text: &str) -> bool {
        let a = self.matches_str_single(text);
        if let Some((is_and, b)) = &self.second {
            if *is_and { a && b.matches_str(text) } else { a || b.matches_str(text) }
        } else {
            a
        }
    }

    #[inline]
    fn matches_f64_single(&self, n: f64) -> bool {
        if !self.op.is_text() && self.wildcard.is_none() && n.is_finite()
            && let Some(b) = self.num1
        {
            return self.matches_num(n, b);
        }
        crate::model::with_formatted_number(n, |s| self.matches_str_single(s))
    }

    #[inline]
    fn matches_f64(&self, n: f64) -> bool {
        let a = self.matches_f64_single(n);
        if let Some((is_and, b)) = &self.second {
            if *is_and { a && b.matches_f64(n) } else { a || b.matches_f64(n) }
        } else {
            a
        }
    }

    #[inline]
    fn matches_value_single(&self, v: &Value) -> bool {
        match v {
            Value::Number(n) => self.matches_f64_single(*n),
            Value::Text(t) => self.matches_str_single(t),
            Value::Empty => self.matches_str_single(""),
            Value::Bool(b) => self.matches_str_single(if *b { "TRUE" } else { "FALSE" }),
            Value::Error(e) => self.matches_str_single(e.text()),
        }
    }

    #[inline]
    pub fn matches_value(&self, v: &Value) -> bool {
        let a = self.matches_value_single(v);
        if let Some((is_and, b)) = &self.second {
            if *is_and { a && b.matches_value(v) } else { a || b.matches_value(v) }
        } else {
            a
        }
    }
}

/// Compiled case-insensitive matcher for AutoFilter `allows` value sets
/// (matching Excel's AutoFilter checkbox and exact-equality semantics).
pub struct AllowsMatcher<'a> {
    exact: &'a HashSet<String>,
    /// Pre-lowercased entries when `exact` contains any non-lowercase string
    /// (e.g. `"ABC"`, `"TRUE"`, `"#N/A"`). When `None`, every entry in `exact`
    /// is already lowercase so lowercased lookups can probe `exact` directly.
    lower: Option<HashSet<String>>,
    /// Canonical `f64` bit patterns for numeric strings in `exact` whose canonical
    /// `format_number(n)` spelling matches the entry, eliminating per-row float formatting.
    nums: FxHashSet<u64>,
    /// Top-52-bit coarse buckets (`bits >> 12`, ±1 neighbor) for non-integer floats so
    /// 99.9999% of non-matching floats reject in O(1) while preserving 15-digit rounding parity.
    num_coarse: FxHashSet<u64>,
    allows_empty: bool,
    allows_true: bool,
    allows_false: bool,
    allows_num_err: bool,
}

#[inline]
fn is_already_lowercase(s: &str) -> bool {
    if s.is_ascii() {
        !s.bytes().any(|b| b.is_ascii_uppercase())
    } else {
        s.chars().all(|c| {
            let mut it = c.to_lowercase();
            it.next() == Some(c) && it.next().is_none()
        })
    }
}

impl<'a> AllowsMatcher<'a> {
    pub fn new(exact: &'a HashSet<String>) -> Self {
        let allows_empty = exact.contains("");
        let has_non_lower = exact.iter().any(|s| !is_already_lowercase(s));
        let lower = has_non_lower
            .then(|| exact.iter().map(|s| s.to_lowercase()).collect::<HashSet<String>>());
        let lookup_lower = lower.as_ref().unwrap_or(exact);
        let allows_true = lookup_lower.contains("true");
        let allows_false = lookup_lower.contains("false");
        let allows_num_err = lookup_lower.contains("#num!");
        let mut nums = FxHashSet::default();
        let mut num_coarse = FxHashSet::default();
        for s in exact {
            if let Some(n) = parse_fast_f64(s)
                && n.is_finite()
                && crate::model::with_formatted_number(n, |fmt| fmt.eq_ignore_ascii_case(s))
            {
                let bits = if n == 0.0 { 0u64 } else { n.to_bits() };
                nums.insert(bits);
                if n != 0.0 {
                    let bucket = bits >> 12;
                    num_coarse.insert(bucket.saturating_sub(1));
                    num_coarse.insert(bucket);
                    num_coarse.insert(bucket.saturating_add(1));
                }
            }
        }
        Self {
            exact,
            lower,
            nums,
            num_coarse,
            allows_empty,
            allows_true,
            allows_false,
            allows_num_err,
        }
    }

    #[inline]
    pub fn allows_empty(&self) -> bool {
        self.allows_empty
    }

    #[inline]
    pub fn allows_true(&self) -> bool {
        self.allows_true
    }

    #[inline]
    pub fn allows_false(&self) -> bool {
        self.allows_false
    }

    #[inline]
    pub fn matches_f64(&self, n: f64) -> bool {
        if !n.is_finite() {
            return self.allows_num_err;
        }
        if self.nums.is_empty() {
            return false;
        }
        let bits = if n == 0.0 { 0u64 } else { n.to_bits() };
        if self.nums.contains(&bits) {
            return true;
        }
        if n.fract() == 0.0 && n.abs() < 1e15 {
            return false;
        }
        if !self.num_coarse.contains(&(bits >> 12)) {
            return false;
        }
        crate::model::with_formatted_number(n, |s| self.matches_str(s))
    }

    #[inline]
    pub fn matches_str(&self, s: &str) -> bool {
        if self.exact.contains(s) {
            return true;
        }
        if s.is_ascii() {
            if self.lower.is_none() && !s.bytes().any(|b| b.is_ascii_uppercase()) {
                return false;
            }
            let lookup = self.lower.as_ref().unwrap_or(self.exact);
            if s.len() <= 128 {
                let mut buf = [0u8; 128];
                for (dst, &src) in buf.iter_mut().zip(s.as_bytes()) {
                    *dst = src.to_ascii_lowercase();
                }
                if let Ok(low) = std::str::from_utf8(&buf[..s.len()]) {
                    return lookup.contains(low);
                }
            }
            let low = s.to_ascii_lowercase();
            return lookup.contains(&low);
        }
        let lookup = self.lower.as_ref().unwrap_or(self.exact);
        lookup.contains(&s.to_lowercase())
    }

    #[inline]
    pub fn matches_value(&self, v: &Value) -> bool {
        match v {
            Value::Empty => self.allows_empty,
            Value::Text(t) => self.matches_str(t.as_ref()),
            Value::Bool(b) => {
                if *b {
                    self.allows_true
                } else {
                    self.allows_false
                }
            }
            Value::Error(e) => self.matches_str(e.text()),
            Value::Number(n) => self.matches_f64(*n),
        }
    }

    #[inline]
    pub fn matches_styled_value(
        &self,
        v: &Value,
        sid: u16,
        styles: &crate::style::StyleTable,
        sys: crate::model::DateSystem,
    ) -> bool {
        match v {
            Value::Empty => self.allows_empty,
            Value::Text(t) if t.is_empty() => self.allows_empty,
            _ => {
                let fmt = &styles.get(sid).format;
                if is_general_format(fmt) {
                    self.matches_value(v)
                } else {
                    let formatted = crate::style::format_value_in(sys, v, fmt);
                    self.matches_str(&formatted)
                }
            }
        }
    }
}

#[inline]
fn is_general_format(fmt: &str) -> bool {
    fmt.is_empty() || crate::style::is_general_format_code(fmt)
}

/// Single source of truth for Excel-compatible AutoFilter formatted display keys:
/// empty / `""` -> `""`; General/empty format -> `Value::display()`;
/// styled values -> `format_value_in(sys, v, fmt)`.
#[inline]
pub fn cell_filter_display_key(
    v: &Value,
    sid: u16,
    styles: &crate::style::StyleTable,
    sys: crate::model::DateSystem,
) -> String {
    match v {
        Value::Empty => String::new(),
        Value::Text(s) if s.is_empty() => String::new(),
        _ => {
            let fmt = &styles.get(sid).format;
            if is_general_format(fmt) {
                v.display()
            } else {
                crate::style::format_value_in(sys, v, fmt)
            }
        }
    }
}

fn col_has_non_general_style(
    sheet: &Sheet,
    col: u32,
    p_lo: u32,
    p_hi: u32,
    styles: &crate::style::StyleTable,
) -> bool {
    if styles.len() <= 1 {
        return false;
    }
    let col_fb = sheet.col_styles.get(&col).copied().unwrap_or(0);
    if !is_general_format(&styles.get(col_fb).format) {
        return true;
    }
    if !sheet.row_styles.is_empty() {
        let min_r = p_lo.saturating_mul(crate::store::PAGE_ROWS);
        let max_r = p_hi
            .saturating_add(1)
            .saturating_mul(crate::store::PAGE_ROWS)
            .saturating_sub(1);
        for sp in sheet.row_styles.spans() {
            if sp.end < min_r {
                continue;
            }
            if sp.start > max_r {
                break;
            }
            if !is_general_format(&styles.get(sp.style_id).format) {
                return true;
            }
        }
    }
    for pi in p_lo..=p_hi {
        if let Some(sc) = sheet.styles.page_col(pi, col) {
            match sc.as_ref() {
                crate::store::StyleColumn::Uniform(sid) => {
                    if !is_general_format(&styles.get(*sid).format) {
                        return true;
                    }
                }
                crate::store::StyleColumn::Sparse { ids, .. } => {
                    if ids
                        .iter()
                        .any(|&sid| !is_general_format(&styles.get(sid).format))
                    {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// 单列数据区合并单元格索引：把位于表头行下方的数据区合并从格 `(r, col)`
/// 映射到所属合并块的左上锚点 `(mr1, mc1)`，使筛选与计数按视觉归属生效（与 WPS 合并单元格筛选一致）。
/// 当该列不存在数据区合并单元格时为空，零分配零开销。
#[derive(Clone, Debug, Default)]
pub struct ColMergeIndex {
    /// 已按 `mr1` 升序排列且互不重叠的 `(mr1, mr2, mc1)`，均满足 `mr1 > header_row`。
    spans: Vec<(u32, u32, u32)>,
}

impl ColMergeIndex {
    pub fn for_col(sheet: &Sheet, header_row: u32, last_row: u32, col: u32) -> Self {
        if sheet.merges.is_empty() || last_row <= header_row {
            return Self::default();
        }
        let mut spans: Vec<(u32, u32, u32)> = sheet
            .merges
            .iter()
            .filter_map(|&(mr1, mc1, mr2, mc2)| {
                if mr1 > header_row
                    && mr1 <= last_row
                    && mc1 <= col
                    && col <= mc2
                    && (mr2 > mr1 || col > mc1)
                {
                    Some((mr1, mr2.min(last_row), mc1))
                } else {
                    None
                }
            })
            .collect();
        if spans.len() > 1 {
            spans.sort_unstable_by_key(|&(mr1, mr2, _)| (mr1, mr2));
            let mut clean: Vec<(u32, u32, u32)> = Vec::with_capacity(spans.len());
            for (mr1, mr2, mc1) in spans {
                if let Some(&(_, prev_end, _)) = clean.last()
                    && mr1 <= prev_end
                {
                    continue;
                }
                clean.push((mr1, mr2, mc1));
            }
            spans = clean;
        }
        Self { spans }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }

    #[inline]
    pub fn max_row(&self) -> u32 {
        self.spans.last().map_or(0, |&(_, mr2, _)| mr2)
    }

    #[inline]
    pub fn spans(&self) -> &[(u32, u32, u32)] {
        &self.spans
    }

    /// 若 `(r, col)` 是数据区合并块的从格，返回其锚点 `(mr1, mc1)`；否则返回 `None`。
    #[inline]
    pub fn anchor_for_slave(&self, r: u32, col: u32) -> Option<(u32, u32)> {
        if self.spans.is_empty() {
            return None;
        }
        let idx = self.spans.partition_point(|&(mr1, _, _)| mr1 <= r);
        let &(mr1, mr2, mc1) = self.spans.get(idx.checked_sub(1)?)?;
        if r <= mr2 && (r != mr1 || col != mc1) {
            Some((mr1, mc1))
        } else {
            None
        }
    }

    /// 解析 `(r, col)` 在筛选中的有效坐标（非从格返回自身，从格返回合并锚点）。
    #[inline]
    pub fn resolve(&self, r: u32, col: u32) -> (u32, u32) {
        self.anchor_for_slave(r, col).unwrap_or((r, col))
    }
}

/// 解析单元格静态样式的可见填充色，与网格渲染 (`retained.rs`/`cells.rs`) 口径一致：
/// 非纯色图案填充取 `display_pattern_of(sid).bg`，纯色/无图案取 `styles.get(sid).fill`。
#[inline]
pub(crate) fn effective_static_fill(
    styles: &crate::style::StyleTable,
    sid: u16,
) -> Option<[u8; 3]> {
    if let Some(p) = styles.display_pattern_of(sid)
        && !p.kind.is_empty()
        && p.kind != "solid"
        && p.kind != "none"
    {
        return p.bg;
    }
    styles.get(sid).fill
}

#[inline]
fn cf_rule_can_color(cf: &crate::cf::CfSheet, kind: &crate::cf::CfKind) -> bool {
    match kind {
        crate::cf::CfKind::Scale { points } => points.len() >= 2,
        other => other
            .dxf_id()
            .and_then(|id| cf.dxfs.get(id))
            .is_some_and(|d| d.fill.is_some() || d.color.is_some()),
    }
}

#[inline]
fn cf_block_can_color(cf: &crate::cf::CfSheet, block: &crate::cf::CfBlock) -> bool {
    block.rules.iter().any(|r| cf_rule_can_color(cf, &r.kind))
}

#[inline]
fn cf_rule_needs_stats(kind: &crate::cf::CfKind) -> bool {
    matches!(
        kind,
        crate::cf::CfKind::Dup { .. }
            | crate::cf::CfKind::Top { .. }
            | crate::cf::CfKind::Avg { .. }
            | crate::cf::CfKind::Scale { .. }
    )
}

#[inline]
fn cf_rule_needs_formula(kind: &crate::cf::CfKind) -> bool {
    match kind {
        crate::cf::CfKind::Expr { .. } => true,
        crate::cf::CfKind::CellIs { op, a, b, .. } => {
            let is_plain_lit = |s: &str| {
                let t = s.trim();
                t.is_empty()
                    || t.parse::<f64>().is_ok()
                    || (t.len() >= 2
                        && t.starts_with('"')
                        && t.ends_with('"')
                        && !t[1..t.len() - 1].contains('"'))
            };
            !is_plain_lit(a)
                || (matches!(op, crate::cf::CfOp::Between | crate::cf::CfOp::NotBetween)
                    && !is_plain_lit(b))
        }
        crate::cf::CfKind::Scale { points } => points
            .iter()
            .any(|(cfvo, _)| cfvo.kind == crate::cf::CfvoKind::Formula),
        crate::cf::CfKind::Bar { min, max, .. } => {
            min.kind == crate::cf::CfvoKind::Formula || max.kind == crate::cf::CfvoKind::Formula
        }
        crate::cf::CfKind::IconSet { thresholds, .. } => thresholds
            .iter()
            .any(|cfvo| cfvo.kind == crate::cf::CfvoKind::Formula),
        _ => false,
    }
}

fn cf_color_row_spans_for_col(
    cf: &crate::cf::CfSheet,
    r1: u32,
    r2: u32,
    col: u32,
) -> Vec<(u32, u32)> {
    if cf.blocks.is_empty() || r1 > r2 {
        return Vec::new();
    }
    let mut spans: Vec<(u32, u32)> = Vec::new();
    for block in &cf.blocks {
        if !cf_block_can_color(cf, block) {
            continue;
        }
        for &(br1, bc1, br2, bc2) in &block.ranges {
            if bc1 <= col && col <= bc2 && br1 <= r2 && br2 >= r1 {
                spans.push((br1.max(r1), br2.min(r2)));
            }
        }
    }
    if spans.len() > 1 {
        spans.sort_unstable();
        let mut merged: Vec<(u32, u32)> = Vec::with_capacity(spans.len());
        for (a, b) in spans {
            if let Some(last) = merged.last_mut()
                && a <= last.1.saturating_add(1)
            {
                last.1 = last.1.max(b);
            } else {
                merged.push((a, b));
            }
        }
        spans = merged;
    }
    spans
}

#[inline]
fn spans_intersect_range(spans: &[(u32, u32)], lo: u32, hi: u32) -> bool {
    if spans.is_empty() || lo > hi {
        return false;
    }
    let idx = spans.partition_point(|&(_, end)| end < lo);
    spans.get(idx).is_some_and(|&(start, _)| start <= hi)
}

/// 统计与 `(col, row_spans)` 存在重叠的全部 CF 块（含可能 `stop_if_true` 截断的非着色块）
/// 是否需要统计量 (`CfStats`) 或公式求值 (`Calc`)。
fn cf_requirements_for_spans(
    cf: &crate::cf::CfSheet,
    col_spans: &[(u32, Vec<(u32, u32)>)],
) -> (bool, bool) {
    let mut needs_stats = false;
    let mut needs_formula = false;
    for block in &cf.blocks {
        let overlaps = block.ranges.iter().any(|&(br1, bc1, br2, bc2)| {
            col_spans.iter().any(|(col, spans)| {
                bc1 <= *col && *col <= bc2 && spans_intersect_range(spans, br1, br2)
            })
        });
        if !overlaps {
            continue;
        }
        for rule in &block.rules {
            if cf_rule_needs_stats(&rule.kind) {
                needs_stats = true;
            }
            if cf_rule_needs_formula(&rule.kind) {
                needs_formula = true;
            }
        }
        if needs_stats && needs_formula {
            break;
        }
    }
    (needs_stats, needs_formula)
}

fn cf_requirements_sheet_wide(cf: &crate::cf::CfSheet) -> (bool, bool) {
    let mut needs_stats = false;
    let mut needs_formula = false;
    for block in &cf.blocks {
        for rule in &block.rules {
            if cf_rule_needs_stats(&rule.kind) {
                needs_stats = true;
            }
            if cf_rule_needs_formula(&rule.kind) {
                needs_formula = true;
            }
        }
        if needs_stats && needs_formula {
            break;
        }
    }
    (needs_stats, needs_formula)
}

fn maybe_local_cf_book(
    sheet: &Sheet,
    needs_formula: bool,
    workbook: Option<(&crate::Workbook, usize)>,
) -> Option<crate::Workbook> {
    if !needs_formula || workbook.is_some() {
        return None;
    }
    let mut book = crate::Workbook::new_blank();
    book.sheets = vec![sheet.clone()];
    Some(book)
}

struct CfColorEval<'a> {
    stats: crate::cf::CfStats,
    rule_index: crate::cf::RuleIndex,
    formulas: crate::formula::RuleFormulas,
    calc: Option<crate::formula::Calc<'a>>,
    sheet_index: usize,
    date_system: crate::model::DateSystem,
}

impl<'a> CfColorEval<'a> {
    fn new(
        sheet: &Sheet,
        needs_stats: bool,
        needs_formula: bool,
        workbook: Option<(&'a crate::Workbook, usize)>,
        date_system: crate::model::DateSystem,
    ) -> Self {
        let mut stats = crate::cf::CfStats::default();
        if needs_stats {
            crate::cf::compute_stats(&sheet.cf, sheet, &mut stats);
        }
        let rule_index = crate::cf::RuleIndex::new(&sheet.cf);
        let mut formulas = crate::formula::RuleFormulas::default();
        let (mut calc, sheet_index) = match (needs_formula, workbook) {
            (true, Some((wb, si))) => (Some(crate::formula::Calc::new(wb)), si),
            _ => (None, 0),
        };
        if needs_stats
            && needs_formula
            && let Some(calc_mut) = calc.as_mut()
        {
            stats.precompute_formula_cfvos(&sheet.cf, sheet, |f, dr, dc| {
                formulas.shifted(f, dr, dc).ok().map(|node| {
                    crate::formula::from_fvalue(
                        &calc_mut.eval_node_at(&node, sheet_index, (0, 0)),
                    )
                })
            });
        }
        Self {
            stats,
            rule_index,
            formulas,
            calc,
            sheet_index,
            date_system,
        }
    }

    #[inline]
    fn overlay(&mut self, sheet: &Sheet, r: u32, c: u32) -> crate::cf::Overlay {
        let row_rules = self.rule_index.row(&sheet.cf, r);
        row_rules.overlay_at_with_eval_in(
            &self.stats,
            sheet,
            c,
            |f, dr, dc| {
                let calc = self.calc.as_mut()?;
                self.formulas.shifted(f, dr, dc).ok().map(|node| {
                    crate::formula::from_fvalue(&calc.eval_node_at(&node, self.sheet_index, (r, c)))
                })
            },
            self.date_system,
        )
    }
}

/// 描述后台筛选弹窗线程为正确计算颜色筛选所需的条件格式快照级别。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CfColorSnapshotMode {
    /// 目标列及其他已生效的颜色筛选列均不受条件格式颜色影响（无需克隆 CF）。
    None,
    /// 存在影响颜色的条件格式，但不含公式求值（仅需克隆 `sheet.cf`）。
    SheetCf,
    /// 存在影响颜色的条件格式且含公式/引用求值（需要轻量工作簿快照以支持跨表与命名区域）。
    WorkbookCf,
}

/// 判断打开 `col` 列筛选弹窗时，后台线程计算颜色元数据与级联隐藏行需要何种级别的 CF 快照。
pub fn cf_color_filter_snapshot_mode(
    sheet: &Sheet,
    filter: &Filter,
    col: u32,
) -> CfColorSnapshotMode {
    if sheet.cf.blocks.is_empty() {
        return CfColorSnapshotMode::None;
    }
    let (r1, c1, r2_raw, c2) = filter.range;
    let r2 = effective_filter_last_row(sheet, r1, r2_raw);
    if r1 >= r2 {
        return CfColorSnapshotMode::None;
    }
    let first = r1 + 1;
    let mut cols: Vec<u32> = Vec::new();
    if (c1..=c2).contains(&col) {
        cols.push(col);
    }
    for &c in filter.color_filters.keys().chain(
        filter
            .multi_color_filters
            .iter()
            .filter(|(_, v)| !v.is_empty())
            .map(|(c, _)| c),
    ) {
        if (c1..=c2).contains(&c) && !cols.contains(&c) {
            cols.push(c);
        }
    }
    if cols.is_empty() {
        return CfColorSnapshotMode::None;
    }
    let has_merges = !sheet.merges.is_empty()
        && cols
            .iter()
            .any(|&c| !ColMergeIndex::for_col(sheet, r1, r2, c).is_empty());
    if has_merges {
        if !sheet
            .cf
            .blocks
            .iter()
            .any(|b| cf_block_can_color(&sheet.cf, b))
        {
            return CfColorSnapshotMode::None;
        }
        let (_, needs_formula) = cf_requirements_sheet_wide(&sheet.cf);
        return if needs_formula {
            CfColorSnapshotMode::WorkbookCf
        } else {
            CfColorSnapshotMode::SheetCf
        };
    }
    let mut col_spans: Vec<(u32, Vec<(u32, u32)>)> = Vec::new();
    for c in cols {
        let spans = cf_color_row_spans_for_col(&sheet.cf, first, r2, c);
        if !spans.is_empty() {
            col_spans.push((c, spans));
        }
    }
    if col_spans.is_empty() {
        return CfColorSnapshotMode::None;
    }
    let (_, needs_formula) = cf_requirements_for_spans(&sheet.cf, &col_spans);
    if needs_formula {
        CfColorSnapshotMode::WorkbookCf
    } else {
        CfColorSnapshotMode::SheetCf
    }
}

/// 解析工作簿中单元格 `(r, c)` 的最终可见 `(填充色, 字体色)`，与网格渲染口径一致：
/// 叠加条件格式（含公式/跨表公式/重复值/色阶等），回退到单元格/行/列静态样式（含图案背景色）。
pub fn effective_cell_colors_in_workbook(
    wb: &crate::Workbook,
    sheet_idx: usize,
    r: u32,
    c: u32,
) -> (Option<[u8; 3]>, [u8; 3]) {
    let Some(sheet) = wb.sheets.get(sheet_idx) else {
        return (None, [0, 0, 0]);
    };
    let sid = sheet.style_of(r, c);
    let static_fill = effective_static_fill(&wb.styles, sid);
    let static_font = wb.styles.get(sid).color;
    let spans = cf_color_row_spans_for_col(&sheet.cf, r, r, c);
    if spans.is_empty() {
        return (static_fill, static_font);
    }
    let (needs_stats, needs_formula) = cf_requirements_for_spans(&sheet.cf, &[(c, spans)]);
    let mut eval = CfColorEval::new(
        sheet,
        needs_stats,
        needs_formula,
        Some((wb, sheet_idx)),
        wb.date_system,
    );
    let ov = eval.overlay(sheet, r, c);
    (ov.fill.or(static_fill), ov.color.unwrap_or(static_font))
}

#[inline]
fn effective_filter_last_row(sheet: &Sheet, r1: u32, r2: u32) -> u32 {
    let mut used_max_r = sheet.used_bounds().map(|(_, _, ur2, _)| ur2).unwrap_or(r1);
    if !sheet.merges.is_empty() && r2 > used_max_r.saturating_add(64) {
        for &(mr1, _, mr2, _) in &sheet.merges {
            if mr1 > r1 && mr1 <= r2 {
                used_max_r = used_max_r.max(mr2.min(r2));
            }
        }
    }
    if r2 > used_max_r.saturating_add(64) {
        used_max_r.saturating_add(1).min(r2)
    } else {
        r2
    }
}

/// A blank cell may carry a filterable color well below the last value.
/// For entire columns, consult only populated style pages and formatting spans.
fn color_filter_last_row(
    sheet: &Sheet, first: u32, end: u32, col: u32, mut last: u32,
) -> u32 {
    if last >= end {
        return end;
    }
    for (pi, _) in sheet.styles.iter_pages_in(last / 256, end / 256) {
        if sheet.styles.page_col(pi, col).is_some() {
            last = end.min(pi * 256 + 255);
        }
    }
    if last < end {
        if let Some(span) = sheet.row_styles.spans_in_range(last + 1, end).last() {
            last = last.max(span.end.min(end));
        }
        for block in &sheet.cf.blocks {
            if cf_block_can_color(&sheet.cf, block) {
                for &(r1, c1, r2, c2) in &block.ranges {
                    if c1 <= col && col <= c2 && r1 <= end && r2 > first {
                        last = last.max(r2.min(end));
                    }
                }
            }
        }
    }
    last
}

#[inline]
fn page_span_mask(lo: usize, hi: usize) -> [u64; 4] {
    let mut mask = [0u64; 4];
    let sw = lo / 64;
    let ew = hi / 64;
    for w in sw..=ew {
        let mut bits = !0u64;
        if w == sw {
            bits &= !0u64 << (lo % 64);
        }
        if w == ew && (hi % 64) < 63 {
            bits &= (1u64 << ((hi % 64) + 1)) - 1;
        }
        mask[w] = bits;
    }
    mask
}

#[inline]
fn push_interval(intervals: &mut Vec<(u32, u32)>, lo: u32, hi: u32) {
    if let Some(last) = intervals.last_mut()
        && lo <= last.1.saturating_add(1)
    {
        if hi > last.1 {
            last.1 = hi;
        }
    } else {
        intervals.push((lo, hi));
    }
}

#[inline]
fn push_mask_intervals(base: u32, mask: [u64; 4], intervals: &mut Vec<(u32, u32)>) {
    for (w, mut bits) in mask.into_iter().enumerate() {
        let w_base = base + (w as u32) * 64;
        while bits != 0 {
            let start = bits.trailing_zeros();
            let shifted = bits >> start;
            let run_len = shifted.trailing_ones();
            let lo = w_base + start;
            let hi = lo + run_len - 1;
            push_interval(intervals, lo, hi);
            let end = start + run_len;
            if end >= 64 {
                break;
            }
            bits &= !0u64 << end;
        }
    }
}

impl Filter {
    pub fn uses_filter_time(&self) -> bool {
        self.date_groups
            .values()
            .flatten()
            .any(|g| !g.clock.is_unspecified())
    }
    pub fn new(r1: u32, c1: u32, r2: u32, c2: u32) -> Self {
        Self {
            range: (r1, c1, r2, c2),
            allows: Default::default(),
            criteria: HashMap::new(),
            date_groups: HashMap::new(),
            color_filters: HashMap::new(),
            multi_color_filters: HashMap::new(),
            top_filters: HashMap::new(),
            dynamic_filters: HashMap::new(),
        }
    }

    /// Returns `true` when any active `allows` column in this filter contains a cell/row/column
    /// with a non-General number format, or a label written in one the cells no longer have,
    /// requiring style-aware formatted-display evaluation.
    pub fn allows_need_styles(&self, sheet: &Sheet, styles: &crate::style::StyleTable) -> bool {
        if self.allows.is_empty() {
            return false;
        }
        let formatted = |key: &String| {
            number_of_label(key, crate::model::DateSystem::D1900).is_some_and(|n| n != *key)
        };
        if self.allows.values().flatten().any(formatted) {
            return true;
        }
        if styles.len() <= 1 {
            return false;
        }
        let (r1, c1, r2_raw, c2) = self.range;
        if r1 >= r2_raw {
            return false;
        }
        let r2 = effective_filter_last_row(sheet, r1, r2_raw);
        if r1 >= r2 {
            return false;
        }
        let first = r1 + 1;
        let p_lo = first / crate::store::PAGE_ROWS;
        let p_hi = r2 / crate::store::PAGE_ROWS;
        for &col in self.allows.keys() {
            if col < c1 || col > c2 {
                continue;
            }
            if col_has_non_general_style(sheet, col, p_lo, p_hi, styles) {
                return true;
            }
            if !sheet.merges.is_empty() {
                let cm = ColMergeIndex::for_col(sheet, r1, r2, col);
                if cm.spans().iter().any(|&(mr1, _, mc1)| {
                    !is_general_format(&styles.get(sheet.style_of(mr1, mc1)).format)
                }) {
                    return true;
                }
            }
        }
        false
    }

    /// Compute hidden rows directly as coalesced intervals (`HiddenIndices`),
    /// using page-level columnar slab evaluation (`DictText` dictionary-level evaluation,
    /// direct `ColSlab::Numbers` `f64` matching via `AllowsMatcher::matches_f64` /
    /// `CompiledCriterion::matches_f64`, and 256-row bitmask short-circuiting).
    /// Automatically resolves data merges (`mr1 > r1`) to their anchor
    /// with zero overhead when `sheet.merges.is_empty()`.
    fn hidden_row_intervals_skip(
        &self,
        sheet: &Sheet,
        skip_allows_cols: Option<&HashSet<u32>>,
    ) -> crate::layout::HiddenIndices {
        self.hidden_row_intervals_skip_styled(sheet, None, skip_allows_cols)
    }

    fn hidden_row_intervals_skip_styled(
        &self,
        sheet: &Sheet,
        styled_ctx: Option<(&crate::style::StyleTable, crate::model::DateSystem)>,
        skip_allows_cols: Option<&HashSet<u32>>,
    ) -> crate::layout::HiddenIndices {
        let (r1, c1, r2_raw, c2) = self.range;
        if (self.allows.is_empty() && self.criteria.is_empty()) || r1 >= r2_raw {
            return crate::layout::HiddenIndices::default();
        }
        let r2 = effective_filter_last_row(sheet, r1, r2_raw);
        if r1 >= r2 {
            return crate::layout::HiddenIndices::default();
        }
        let mut col_ids: Vec<u32> = self
            .allows
            .keys()
            .filter(|c| !skip_allows_cols.is_some_and(|s| s.contains(c)))
            .chain(self.criteria.keys())
            .copied()
            .filter(|&c| c >= c1 && c <= c2)
            .collect();
        col_ids.sort_unstable();
        col_ids.dedup();
        if col_ids.is_empty() {
            return crate::layout::HiddenIndices::default();
        }

        let first = r1 + 1;
        let p_lo = first / crate::store::PAGE_ROWS;
        let p_hi = r2 / crate::store::PAGE_ROWS;
        struct ColRule<'a> {
            col: u32,
            allows: Option<AllowsMatcher<'a>>,
            crit: Option<CompiledCriterion>,
            empty_ok: bool,
            merges: ColMergeIndex,
            needs_style: bool,
            col_fb: u16,
            num_fmt_cache: FxHashMap<(u64, u16), bool>,
        }
        impl<'a> ColRule<'a> {
            #[inline]
            fn passes(&self, v: &Value) -> bool {
                if matches!(v, Value::Empty) {
                    return self.empty_ok;
                }
                if let Some(allows) = &self.allows
                    && !allows.matches_value(v)
                {
                    return false;
                }
                if let Some(crit) = &self.crit {
                    return crit.matches_value(v);
                }
                true
            }

            #[inline]
            fn passes_f64(&self, n: f64) -> bool {
                if let Some(allows) = &self.allows
                    && !allows.matches_f64(n)
                {
                    return false;
                }
                if let Some(crit) = &self.crit {
                    return crit.matches_f64(n);
                }
                true
            }

            #[inline]
            fn passes_styled(
                &self,
                v: &Value,
                sid: u16,
                styles: &crate::style::StyleTable,
                sys: crate::model::DateSystem,
            ) -> bool {
                if matches!(v, Value::Empty) {
                    return self.empty_ok;
                }
                if let Some(allows) = &self.allows
                    && !allows.matches_styled_value(v, sid, styles, sys)
                {
                    return false;
                }
                if let Some(crit) = &self.crit {
                    return crit.matches_value(v);
                }
                true
            }

            #[inline]
            fn passes_f64_styled(
                &mut self,
                n: f64,
                sid: u16,
                styles: &crate::style::StyleTable,
                sys: crate::model::DateSystem,
            ) -> bool {
                if let Some(allows) = &self.allows {
                    let fmt = &styles.get(sid).format;
                    if is_general_format(fmt) {
                        if !allows.matches_f64(n) {
                            return false;
                        }
                    } else {
                        let nb = if n == 0.0 { 0u64 } else { n.to_bits() };
                        let ok = if let Some(&hit) = self.num_fmt_cache.get(&(nb, sid)) {
                            hit
                        } else {
                            let formatted =
                                crate::style::format_value_in(sys, &Value::Number(n), fmt);
                            let res = allows.matches_str(&formatted);
                            if self.num_fmt_cache.len() < 4096 {
                                self.num_fmt_cache.insert((nb, sid), res);
                            }
                            res
                        };
                        if !ok {
                            return false;
                        }
                    }
                }
                if let Some(crit) = &self.crit {
                    return crit.matches_f64(n);
                }
                true
            }
        }

        let keys: Vec<Option<Cow<'_, HashSet<String>>>> = col_ids
            .iter()
            .map(|col| {
                let set = self.allows.get(col)?;
                Some(match styled_ctx {
                    _ if skip_allows_cols.is_some_and(|s| s.contains(col)) => return None,
                    Some((styles, sys)) => current_filter_keys(sheet, self.range, *col, styles, sys, set),
                    None => Cow::Borrowed(set),
                })
            })
            .collect();
        let mut rules: Vec<ColRule<'_>> = col_ids
            .iter()
            .zip(&keys)
            .map(|(&col, keys)| {
                let allows = keys.as_deref().map(AllowsMatcher::new);
                let crit = self.criteria.get(&col).map(CompiledCriterion::new);
                let empty_ok = allows.as_ref().is_none_or(|a| a.allows_empty())
                    && crit.as_ref().is_none_or(|c| c.matches_str(""));
                let merges = ColMergeIndex::for_col(sheet, r1, r2, col);
                let needs_style = allows.is_some()
                    && styled_ctx.is_some_and(|(styles, _)| {
                        col_has_non_general_style(sheet, col, p_lo, p_hi, styles)
                            || merges.spans().iter().any(|&(mr1, _, mc1)| {
                                !is_general_format(&styles.get(sheet.style_of(mr1, mc1)).format)
                            })
                    });
                let col_fb = sheet.col_styles.get(&col).copied().unwrap_or(0);
                ColRule {
                    col,
                    allows,
                    crit,
                    empty_ok,
                    merges,
                    needs_style,
                    col_fb,
                    num_fmt_cache: FxHashMap::default(),
                }
            })
            .collect();

        if rules.iter().any(|r| !r.merges.is_empty()) {
            let mut intervals: Vec<(u32, u32)> = Vec::new();
            for r in first..=r2 {
                let keep = rules.iter().all(|rule| {
                    let (er, ec) = rule.merges.resolve(r, rule.col);
                    let val = sheet.value_ref(er, ec);
                    if rule.needs_style
                        && let Some((styles, sys)) = styled_ctx
                    {
                        rule.passes_styled(val.as_ref(), sheet.style_of(er, ec), styles, sys)
                    } else {
                        rule.passes(val.as_ref())
                    }
                });
                if !keep {
                    push_interval(&mut intervals, r, r);
                }
            }
            return crate::layout::HiddenIndices::from_intervals(intervals);
        }

        // Put `!empty_ok` rules first so empty/sparse pages short-circuit immediately.
        rules.sort_by_key(|r| r.empty_ok);

        let n_pages = (p_hi - p_lo + 1) as usize;
        let col_slabs: Vec<Vec<Option<&crate::store::ColSlab>>> = rules
            .iter()
            .map(|rule| sheet.cells().col_page_slices(rule.col, p_lo, p_hi))
            .collect();
        let has_row_styles = !sheet.row_styles.is_empty();

        let mut intervals: Vec<(u32, u32)> = Vec::new();
        for page_idx in 0..n_pages {
            let pi = p_lo + page_idx as u32;
            let base = pi * crate::store::PAGE_ROWS;
            let lo = first.saturating_sub(base) as usize;
            let hi = (r2 - base).min(crate::store::PAGE_ROWS - 1) as usize;
            let span_mask = page_span_mask(lo, hi);
            let mut keep_mask = span_mask;

            for (ri, rule) in rules.iter_mut().enumerate() {
                let style_info = if rule.needs_style {
                    styled_ctx.map(|(styles, sys)| {
                        let sc = sheet.styles.page_col(pi, rule.col);
                        let uniform_sid = match sc.map(std::sync::Arc::as_ref) {
                            Some(crate::store::StyleColumn::Uniform(sid)) => Some(*sid),
                            None if !has_row_styles => Some(rule.col_fb),
                            _ => None,
                        };
                        (styles, sys, sc, uniform_sid, rule.col_fb)
                    })
                } else {
                    None
                };
                match col_slabs[ri][page_idx] {
                    None => {
                        if !rule.empty_ok {
                            keep_mask = [0; 4];
                            break;
                        }
                    }
                    Some(crate::store::ColSlab::Numbers(ns)) => {
                        if !rule.empty_ok {
                            for w in 0..4 {
                                keep_mask[w] &= ns.present[w];
                            }
                        }
                        if let Some((styles, sys, sc, uniform_sid, col_fb)) = style_info {
                            for w in 0..4 {
                                let mut bits = keep_mask[w] & ns.present[w];
                                while bits != 0 {
                                    let tz = bits.trailing_zeros() as usize;
                                    bits &= bits - 1;
                                    let r_off = w * 64 + tz;
                                    let sid = uniform_sid.unwrap_or_else(|| {
                                        sc.and_then(|c| c.get(r_off as u32).copied())
                                            .or_else(|| {
                                                has_row_styles
                                                    .then(|| {
                                                        sheet
                                                            .row_styles
                                                            .get(&(base + r_off as u32))
                                                            .copied()
                                                    })
                                                    .flatten()
                                            })
                                            .unwrap_or(col_fb)
                                    });
                                    if !rule.passes_f64_styled(
                                        ns.get_present(r_off),
                                        sid,
                                        styles,
                                        sys,
                                    ) {
                                        keep_mask[w] &= !(1u64 << tz);
                                    }
                                }
                            }
                        } else {
                            for w in 0..4 {
                                let mut bits = keep_mask[w] & ns.present[w];
                                while bits != 0 {
                                    let tz = bits.trailing_zeros() as usize;
                                    bits &= bits - 1;
                                    if !rule.passes_f64(ns.get_present(w * 64 + tz)) {
                                        keep_mask[w] &= !(1u64 << tz);
                                    }
                                }
                            }
                        }
                    }
                    Some(crate::store::ColSlab::Values(vs)) => {
                        if let Some((codes, dict)) = vs.dict_text() {
                            if let Some((styles, sys, sc, uniform_sid, col_fb)) = style_info {
                                if let Some(sid) = uniform_sid {
                                    let mut dict_pass = [false; crate::store::DICT_TEXT_TABLE_LEN];
                                    dict_pass[0] = rule.empty_ok;
                                    let mut any_pass = rule.empty_ok;
                                    let mut all_pass = rule.empty_ok;
                                    for (code, val) in dict.iter().enumerate().skip(1) {
                                        let ok = rule.passes_styled(val, sid, styles, sys);
                                        dict_pass[code] = ok;
                                        any_pass |= ok;
                                        all_pass &= ok;
                                    }
                                    if !any_pass {
                                        keep_mask = [0; 4];
                                        break;
                                    }
                                    if all_pass {
                                        continue;
                                    }
                                    let clen = codes.len();
                                    for w in 0..4 {
                                        let mut bits = keep_mask[w];
                                        while bits != 0 {
                                            let tz = bits.trailing_zeros() as usize;
                                            bits &= bits - 1;
                                            let r_off = w * 64 + tz;
                                            let code = if r_off < clen {
                                                codes[r_off] as usize
                                            } else {
                                                0
                                            };
                                            if !dict_pass[code] {
                                                keep_mask[w] &= !(1u64 << tz);
                                            }
                                        }
                                    }
                                } else {
                                    let clen = codes.len();
                                    for w in 0..4 {
                                        let mut bits = keep_mask[w];
                                        while bits != 0 {
                                            let tz = bits.trailing_zeros() as usize;
                                            bits &= bits - 1;
                                            let r_off = w * 64 + tz;
                                            let code = if r_off < clen {
                                                codes[r_off] as usize
                                            } else {
                                                0
                                            };
                                            let ok = if code == 0 {
                                                rule.empty_ok
                                            } else {
                                                let sid = sc
                                                    .and_then(|c| c.get(r_off as u32).copied())
                                                    .or_else(|| {
                                                        has_row_styles
                                                            .then(|| {
                                                                sheet
                                                                    .row_styles
                                                                    .get(&(base + r_off as u32))
                                                                    .copied()
                                                            })
                                                            .flatten()
                                                    })
                                                    .unwrap_or(col_fb);
                                                rule.passes_styled(&dict[code], sid, styles, sys)
                                            };
                                            if !ok {
                                                keep_mask[w] &= !(1u64 << tz);
                                            }
                                        }
                                    }
                                }
                            } else {
                                let mut dict_pass = [false; crate::store::DICT_TEXT_TABLE_LEN];
                                dict_pass[0] = rule.empty_ok;
                                let mut any_pass = rule.empty_ok;
                                let mut all_pass = rule.empty_ok;
                                for (code, val) in dict.iter().enumerate().skip(1) {
                                    let ok = rule.passes(val);
                                    dict_pass[code] = ok;
                                    any_pass |= ok;
                                    all_pass &= ok;
                                }
                                if !any_pass {
                                    keep_mask = [0; 4];
                                    break;
                                }
                                if all_pass {
                                    continue;
                                }
                                let clen = codes.len();
                                for w in 0..4 {
                                    let mut bits = keep_mask[w];
                                    while bits != 0 {
                                        let tz = bits.trailing_zeros() as usize;
                                        bits &= bits - 1;
                                        let r_off = w * 64 + tz;
                                        let code = if r_off < clen { codes[r_off] as usize } else { 0 };
                                        if !dict_pass[code] {
                                            keep_mask[w] &= !(1u64 << tz);
                                        }
                                    }
                                }
                            }
                        } else {
                            if !rule.empty_ok {
                                for w in 0..4 {
                                    keep_mask[w] &= vs.present[w];
                                }
                            }
                            if let Some((styles, sys, sc, uniform_sid, col_fb)) = style_info {
                                for w in 0..4 {
                                    let mut bits = keep_mask[w] & vs.present[w];
                                    while bits != 0 {
                                        let tz = bits.trailing_zeros() as usize;
                                        bits &= bits - 1;
                                        let r_off = w * 64 + tz;
                                        let sid = uniform_sid.unwrap_or_else(|| {
                                            sc.and_then(|c| c.get(r_off as u32).copied())
                                                .or_else(|| {
                                                    has_row_styles
                                                        .then(|| {
                                                            sheet
                                                                .row_styles
                                                                .get(&(base + r_off as u32))
                                                                .copied()
                                                        })
                                                        .flatten()
                                                })
                                                .unwrap_or(col_fb)
                                        });
                                        if vs
                                            .get_val_cow(r_off)
                                            .is_none_or(|v| !rule.passes_styled(v.as_ref(), sid, styles, sys))
                                        {
                                            keep_mask[w] &= !(1u64 << tz);
                                        }
                                    }
                                }
                            } else {
                                for w in 0..4 {
                                    let mut bits = keep_mask[w] & vs.present[w];
                                    while bits != 0 {
                                        let tz = bits.trailing_zeros() as usize;
                                        bits &= bits - 1;
                                        if vs
                                            .get_val_cow(w * 64 + tz)
                                            .is_none_or(|v| !rule.passes(v.as_ref()))
                                        {
                                            keep_mask[w] &= !(1u64 << tz);
                                        }
                                    }
                                }
                            }
                        }
                    }
                    Some(crate::store::ColSlab::Mixed(cs)) => {
                        let pm = cs.row_mask();
                        if !rule.empty_ok {
                            for w in 0..4 {
                                keep_mask[w] &= pm[w];
                            }
                        }
                        if let Some((styles, sys, sc, uniform_sid, col_fb)) = style_info {
                            for w in 0..4 {
                                let mut bits = keep_mask[w] & pm[w];
                                while bits != 0 {
                                    let tz = bits.trailing_zeros() as usize;
                                    bits &= bits - 1;
                                    let r_off = w * 64 + tz;
                                    let sid = uniform_sid.unwrap_or_else(|| {
                                        sc.and_then(|c| c.get(r_off as u32).copied())
                                            .or_else(|| {
                                                has_row_styles
                                                    .then(|| {
                                                        sheet
                                                            .row_styles
                                                            .get(&(base + r_off as u32))
                                                            .copied()
                                                    })
                                                    .flatten()
                                            })
                                            .unwrap_or(col_fb)
                                    });
                                    if cs
                                        .value_ref(r_off)
                                        .is_none_or(|v| !rule.passes_styled(v.as_ref(), sid, styles, sys))
                                    {
                                        keep_mask[w] &= !(1u64 << tz);
                                    }
                                }
                            }
                        } else {
                            for w in 0..4 {
                                let mut bits = keep_mask[w] & pm[w];
                                while bits != 0 {
                                    let tz = bits.trailing_zeros() as usize;
                                    bits &= bits - 1;
                                    if cs
                                        .value_ref(w * 64 + tz)
                                        .is_none_or(|v| !rule.passes(v.as_ref()))
                                    {
                                        keep_mask[w] &= !(1u64 << tz);
                                    }
                                }
                            }
                        }
                    }
                }
                if keep_mask == [0; 4] {
                    break;
                }
            }

            let hide_mask = [
                span_mask[0] & !keep_mask[0],
                span_mask[1] & !keep_mask[1],
                span_mask[2] & !keep_mask[2],
                span_mask[3] & !keep_mask[3],
            ];
            if hide_mask == [0; 4] {
                continue;
            }
            if hide_mask == span_mask {
                push_interval(&mut intervals, base + lo as u32, base + hi as u32);
            } else {
                push_mask_intervals(base, hide_mask, &mut intervals);
            }
        }
        crate::layout::HiddenIndices::from_intervals(intervals)
    }

    pub fn hidden_row_intervals(&self, sheet: &Sheet) -> crate::layout::HiddenIndices {
        self.hidden_row_intervals_skip(sheet, None)
    }

    /// 按当前规则算出要隐藏的行（不含表头行）。
    /// 对整列自动筛选（如 `A1:D1048576`），裁剪到工作表实际数据边界（保留 1 行尾部空行语义），
    /// 避免遍历 104 万空行并往 `hidden_rows` 塞入百万条无效行号。
    pub fn hidden_rows(&self, sheet: &Sheet) -> HashSet<u32> {
        let intervals = self.hidden_row_intervals(sheet);
        let mut out = HashSet::with_capacity(intervals.len());
        for &(lo, hi) in intervals.intervals() {
            out.extend(lo..=hi);
        }
        out
    }

    /// 支持日期分组、单/多颜色（含条件格式叠加色与图案背景色）、Top-N 与动态筛选的完整隐藏行区间计算。
    pub fn hidden_row_intervals_with_styles(
        &self,
        sheet: &Sheet,
        styles: &crate::style::StyleTable,
        sys: crate::model::DateSystem,
    ) -> crate::layout::HiddenIndices {
        self.hidden_row_intervals_with_styles_in(sheet, styles, sys, None)
    }

    /// 在完整工作簿上下文中计算筛选隐藏行区间（支持跨表公式与命名区域驱动的条件格式颜色筛选）。
    pub fn hidden_row_intervals_in_workbook(
        &self,
        wb: &crate::Workbook,
        sheet_idx: usize,
    ) -> crate::layout::HiddenIndices {
        let Some(sheet) = wb.sheets.get(sheet_idx) else {
            return crate::layout::HiddenIndices::default();
        };
        self.hidden_row_intervals_with_styles_in(
            sheet,
            &wb.styles,
            wb.date_system,
            Some((wb, sheet_idx)),
        )
    }

    fn hidden_row_intervals_with_styles_in(
        &self,
        sheet: &Sheet,
        styles: &crate::style::StyleTable,
        sys: crate::model::DateSystem,
        workbook: Option<(&crate::Workbook, usize)>,
    ) -> crate::layout::HiddenIndices {
        let has_date_groups = self.date_groups.values().any(|g| !g.is_empty());
        let has_multi_colors = self.multi_color_filters.values().any(|v| !v.is_empty());
        if !has_date_groups
            && self.color_filters.is_empty()
            && !has_multi_colors
            && self.top_filters.is_empty()
            && self.dynamic_filters.is_empty()
        {
            return self.hidden_row_intervals_skip_styled(sheet, Some((styles, sys)), None);
        }
        let (r1, c1, r2_raw, c2) = self.range;
        if r1 >= r2_raw {
            return crate::layout::HiddenIndices::default();
        }
        let mut r2 = effective_filter_last_row(sheet, r1, r2_raw);
        for &col in self.color_filters.keys().chain(self.multi_color_filters.keys()) {
            if (c1..=c2).contains(&col) {
                r2 = color_filter_last_row(sheet, r1, r2_raw, col, r2);
            }
        }
        if r1 >= r2 {
            return crate::layout::HiddenIndices::default();
        }
        let first = r1 + 1;
        let or_cols: HashSet<u32> = self
            .date_groups
            .iter()
            .filter(|&(col, groups)| {
                *col >= c1 && *col <= c2 && !groups.is_empty() && self.allows.contains_key(col)
            })
            .map(|(&col, _)| col)
            .collect();
        let mut hidden = if or_cols.is_empty() {
            self.hidden_row_intervals_skip_styled(sheet, Some((styles, sys)), None)
        } else {
            self.hidden_row_intervals_skip_styled(sheet, Some((styles, sys)), Some(&or_cols))
        };

        let mut col_merges: HashMap<u32, ColMergeIndex> = HashMap::new();
        if !sheet.merges.is_empty() {
            for &col in self
                .date_groups
                .keys()
                .chain(self.color_filters.keys())
                .chain(self.multi_color_filters.keys())
                .chain(self.top_filters.keys())
                .chain(self.dynamic_filters.keys())
            {
                if col >= c1 && col <= c2 && !col_merges.contains_key(&col) {
                    let cm = ColMergeIndex::for_col(sheet, r1, r2, col);
                    if !cm.is_empty() {
                        col_merges.insert(col, cm);
                    }
                }
            }
        }

        // 预计算 Top-N 阈值与 Above/Below Average 均值（仅扫描非空格 + O(N) select_nth_unstable_by）
        let mut top_rules: Vec<(u32, Option<(bool, f64)>)> = Vec::new();
        for (&col, tf) in &self.top_filters {
            if col < c1 || col > c2 {
                continue;
            }
            let mut vals: Vec<f64> = Vec::new();
            if let Some(cm) = col_merges.get(&col) {
                for r in first..=r2 {
                    let (er, ec) = cm.resolve(r, col);
                    if let Value::Number(n) = sheet.value_ref(er, ec).as_ref()
                        && n.is_finite()
                    {
                        vals.push(*n);
                    }
                }
            } else {
                for (_, cell) in sheet.iter_rect_views((first, col, r2, col)) {
                    let v = cell.value();
                    if let Value::Number(n) = v.as_ref()
                        && n.is_finite()
                    {
                        vals.push(*n);
                    }
                }
            }
            let thresh = if !vals.is_empty() {
                let count = TopFilter::clamped_count(tf.percent, tf.count);
                let k = if tf.percent {
                    ((vals.len() as f64) * (count as f64) / 100.0).ceil().max(1.0) as usize
                } else {
                    count as usize
                }
                .min(vals.len());
                let idx = if tf.top { vals.len() - k } else { k - 1 };
                let (_, &mut thr, _) = vals.select_nth_unstable_by(idx, |a, b| a.total_cmp(b));
                Some((tf.top, thr))
            } else {
                None
            };
            top_rules.push((col, thresh));
        }

        let need_today = self
            .dynamic_filters
            .iter()
            .any(|(&col, df)| col >= c1 && col <= c2 && df.is_date());
        let today = if need_today {
            crate::cf::today_excel_serial_in(sys)
        } else {
            0
        };

        enum CompiledDynamic {
            AboveAvg(Option<f64>),
            BelowAvg(Option<f64>),
            DateRange(Option<(i64, i64)>),
        }
        impl CompiledDynamic {
            #[inline]
            fn matches_f64(&self, n: f64) -> bool {
                if !n.is_finite() {
                    return false;
                }
                match *self {
                    Self::AboveAvg(Some(a)) => n > a,
                    Self::BelowAvg(Some(a)) => n < a,
                    Self::DateRange(Some((lo, hi))) => {
                        n >= 0.0 && {
                            let d = n.floor() as i64;
                            d >= lo && d <= hi
                        }
                    }
                    _ => false,
                }
            }
        }
        let mut dyn_rules: Vec<(u32, CompiledDynamic)> = Vec::new();
        for (&col, df) in &self.dynamic_filters {
            if col < c1 || col > c2 {
                continue;
            }
            let compiled = match *df {
                DynamicFilter::AboveAverage | DynamicFilter::BelowAverage => {
                    let mut sum = crate::numeric_total::NumericTotal::new();
                    let mut cnt = 0u64;
                    if let Some(cm) = col_merges.get(&col) {
                        for r in first..=r2 {
                            let (er, ec) = cm.resolve(r, col);
                            if let Value::Number(n) = sheet.value_ref(er, ec).as_ref()
                                && n.is_finite()
                            {
                                sum.push(*n);
                                cnt += 1;
                            }
                        }
                    } else {
                        for (_, cell) in sheet.iter_rect_views((first, col, r2, col)) {
                            let v = cell.value();
                            if let Value::Number(n) = v.as_ref()
                                && n.is_finite()
                            {
                                sum.push(*n);
                                cnt += 1;
                            }
                        }
                    }
                    let avg = (cnt > 0).then(|| sum.mean(cnt));
                    if matches!(df, DynamicFilter::AboveAverage) {
                        CompiledDynamic::AboveAvg(avg)
                    } else {
                        CompiledDynamic::BelowAvg(avg)
                    }
                }
                other => CompiledDynamic::DateRange(other.date_serial_range(today, sys)),
            };
            dyn_rules.push((col, compiled));
        }

        // Precompute style-ID pass tables once for all single/multi color filters.
        struct CompiledColorRule {
            col: u32,
            lut: Vec<bool>,
            default_ok: bool,
            targets: Vec<ColorFilter>,
            cf_spans: Vec<(u32, u32)>,
        }
        let style_count = styles.len().max(1);
        let static_fills: Vec<Option<[u8; 3]>> =
            if !self.color_filters.is_empty() || has_multi_colors {
                (0..style_count)
                    .map(|sid| effective_static_fill(styles, sid as u16))
                    .collect()
            } else {
                Vec::new()
            };
        let match_color_filter = |sid: usize, cf: ColorFilter| -> bool {
            match cf {
                ColorFilter::Fill(target) => static_fills[sid] == target,
                ColorFilter::Font(target) => styles.get(sid as u16).color == target,
            }
        };
        let mut color_rules: Vec<CompiledColorRule> = Vec::new();
        for (&col, &cf) in &self.color_filters {
            if col < c1 || col > c2 {
                continue;
            }
            let mut lut = Vec::with_capacity(style_count);
            for sid in 0..style_count {
                lut.push(match_color_filter(sid, cf));
            }
            let default_ok = lut[0];
            let cf_spans = cf_color_row_spans_for_col(&sheet.cf, first, r2, col);
            color_rules.push(CompiledColorRule {
                col,
                lut,
                default_ok,
                targets: vec![cf],
                cf_spans,
            });
        }
        if has_multi_colors {
            for (&col, cfs) in &self.multi_color_filters {
                if col < c1 || col > c2 || cfs.is_empty() {
                    continue;
                }
                let mut lut = Vec::with_capacity(style_count);
                for sid in 0..style_count {
                    let ok = cfs.iter().any(|&cf| match_color_filter(sid, cf));
                    lut.push(ok);
                }
                let default_ok = lut[0];
                let cf_spans = cf_color_row_spans_for_col(&sheet.cf, first, r2, col);
                color_rules.push(CompiledColorRule {
                    col,
                    lut,
                    default_ok,
                    targets: cfs.clone(),
                    cf_spans,
                });
            }
        }
        let (need_cf_colors, cf_needs_stats, cf_needs_formula) =
            if color_rules.is_empty() || sheet.cf.blocks.is_empty() {
                (false, false, false)
            } else if !col_merges.is_empty() {
                let any = sheet
                    .cf
                    .blocks
                    .iter()
                    .any(|b| cf_block_can_color(&sheet.cf, b));
                if any {
                    let (ns, nf) = cf_requirements_sheet_wide(&sheet.cf);
                    (true, ns, nf)
                } else {
                    (false, false, false)
                }
            } else {
                let col_spans: Vec<(u32, Vec<(u32, u32)>)> = color_rules
                    .iter()
                    .filter(|r| !r.cf_spans.is_empty())
                    .map(|r| (r.col, r.cf_spans.clone()))
                    .collect();
                if col_spans.is_empty() {
                    (false, false, false)
                } else {
                    let (ns, nf) = cf_requirements_for_spans(&sheet.cf, &col_spans);
                    (true, ns, nf)
                }
            };
        let local_cf_book = maybe_local_cf_book(sheet, cf_needs_formula, workbook);
        let mut cf_eval = need_cf_colors.then(|| {
            let wb_ref = workbook
                .or_else(|| local_cf_book.as_ref().map(|b| (b, 0)));
            CfColorEval::new(sheet, cf_needs_stats, cf_needs_formula, wb_ref, sys)
        });

        let or_keys: Vec<(u32, Cow<'_, HashSet<String>>)> = or_cols
            .iter()
            .filter_map(|&col| {
                let set = self.allows.get(&col)?;
                Some((col, current_filter_keys(sheet, self.range, col, styles, sys, set)))
            })
            .collect();
        let or_allows: HashMap<u32, AllowsMatcher<'_>> =
            or_keys.iter().map(|(col, keys)| (*col, AllowsMatcher::new(keys))).collect();
        let date_matchers: Vec<_> = self
            .date_groups
            .iter()
            .filter(|&(col, groups)| (c1..=c2).contains(col) && !groups.is_empty())
            .map(|(&col, groups)| (col, DateGroupMatcher::new(groups)))
            .collect();
        let mut is_date_style_cache: Vec<Option<bool>> = if date_matchers.is_empty() {
            Vec::new()
        } else {
            vec![None; style_count]
        };

        let mut extra_intervals: Vec<(u32, u32)> = Vec::new();

        if col_merges.is_empty() {
            let p_lo = first / crate::store::PAGE_ROWS;
            let p_hi = r2 / crate::store::PAGE_ROWS;
            let n_pages = (p_hi - p_lo + 1) as usize;
            let has_row_styles = !sheet.row_styles.is_empty();
            let color_col_fbs: Vec<u16> = color_rules
                .iter()
                .map(|r| sheet.col_styles.get(&r.col).copied().unwrap_or(0))
                .collect();
            let top_slabs: Vec<Vec<Option<&crate::store::ColSlab>>> = top_rules
                .iter()
                .map(|&(col, _)| sheet.cells().col_page_slices(col, p_lo, p_hi))
                .collect();
            let dyn_slabs: Vec<Vec<Option<&crate::store::ColSlab>>> = dyn_rules
                .iter()
                .map(|(col, _)| sheet.cells().col_page_slices(*col, p_lo, p_hi))
                .collect();
            let date_slabs: Vec<Vec<Option<&crate::store::ColSlab>>> = date_matchers
                .iter()
                .map(|&(col, _)| sheet.cells().col_page_slices(col, p_lo, p_hi))
                .collect();
            let date_col_fbs: Vec<u16> = date_matchers
                .iter()
                .map(|&(col, _)| sheet.col_styles.get(&col).copied().unwrap_or(0))
                .collect();
            let mut date_day_cache: Vec<Option<(i64, bool)>> = vec![None; date_matchers.len()];

            for page_idx in 0..n_pages {
                let pi = p_lo + page_idx as u32;
                let base = pi * crate::store::PAGE_ROWS;
                let lo = first.saturating_sub(base) as usize;
                let hi = (r2 - base).min(crate::store::PAGE_ROWS - 1) as usize;
                let page_r_lo = base + lo as u32;
                let page_r_hi = base + hi as u32;

                let init_keep = if !hidden.is_empty() && hidden.intersects_range(page_r_lo, page_r_hi) {
                    let mut m = [0u64; 4];
                    for (va, vb) in hidden.complement_in(page_r_lo, page_r_hi) {
                        let sm = page_span_mask((va - base) as usize, (vb - base) as usize);
                        for w in 0..4 {
                            m[w] |= sm[w];
                        }
                    }
                    m
                } else {
                    page_span_mask(lo, hi)
                };
                if init_keep == [0; 4] {
                    continue;
                }
                let mut keep_mask = init_keep;

                // 1) Color filters: StyleColumn::Uniform whole-page O(1) pass/reject when no CF affects the page!
                for (ci, rule) in color_rules.iter().enumerate() {
                    let sc = sheet.styles.page_col(pi, rule.col);
                    let col_fb = color_col_fbs[ci];
                    let page_has_cf = cf_eval.is_some()
                        && spans_intersect_range(&rule.cf_spans, page_r_lo, page_r_hi);
                    let uniform_sid = match sc.map(std::sync::Arc::as_ref) {
                        Some(crate::store::StyleColumn::Uniform(sid)) => Some(*sid),
                        None if !has_row_styles => Some(col_fb),
                        _ => None,
                    };
                    if !page_has_cf {
                        if let Some(sid) = uniform_sid {
                            let ok = rule
                                .lut
                                .get(usize::from(sid))
                                .copied()
                                .unwrap_or(rule.default_ok);
                            if !ok {
                                keep_mask = [0; 4];
                                break;
                            }
                            continue;
                        }
                        for w in 0..4 {
                            let mut bits = keep_mask[w];
                            while bits != 0 {
                                let tz = bits.trailing_zeros() as usize;
                                bits &= bits - 1;
                                let r_off = (w * 64 + tz) as u32;
                                let sid = sc
                                    .and_then(|c| c.get(r_off).copied())
                                    .or_else(|| {
                                        has_row_styles
                                            .then(|| sheet.row_styles.get(&(base + r_off)).copied())
                                            .flatten()
                                    })
                                    .unwrap_or(col_fb);
                                if !rule
                                    .lut
                                    .get(usize::from(sid))
                                    .copied()
                                    .unwrap_or(rule.default_ok)
                                {
                                    keep_mask[w] &= !(1u64 << tz);
                                }
                            }
                        }
                    } else if let Some(eval) = cf_eval.as_mut() {
                        for w in 0..4 {
                            let mut bits = keep_mask[w];
                            while bits != 0 {
                                let tz = bits.trailing_zeros() as usize;
                                bits &= bits - 1;
                                let r_off = (w * 64 + tz) as u32;
                                let r = base + r_off;
                                let sid = uniform_sid.unwrap_or_else(|| {
                                    sc.and_then(|c| c.get(r_off).copied())
                                        .or_else(|| {
                                            has_row_styles
                                                .then(|| sheet.row_styles.get(&r).copied())
                                                .flatten()
                                        })
                                        .unwrap_or(col_fb)
                                });
                                let ov = eval.overlay(sheet, r, rule.col);
                                let ok = if ov.fill.is_none() && ov.color.is_none() {
                                    rule.lut
                                        .get(usize::from(sid))
                                        .copied()
                                        .unwrap_or(rule.default_ok)
                                } else {
                                    let static_fill = static_fills
                                        .get(usize::from(sid))
                                        .copied()
                                        .unwrap_or_else(|| effective_static_fill(styles, sid));
                                    let eff_fill = ov.fill.or(static_fill);
                                    let eff_font =
                                        ov.color.unwrap_or_else(|| styles.get(sid).color);
                                    rule.targets.iter().any(|t| match *t {
                                        ColorFilter::Fill(target) => eff_fill == target,
                                        ColorFilter::Font(target) => eff_font == target,
                                    })
                                };
                                if !ok {
                                    keep_mask[w] &= !(1u64 << tz);
                                }
                            }
                        }
                    }
                    if keep_mask == [0; 4] {
                        break;
                    }
                }

                // 2) Top-N filters on column slabs
                if keep_mask != [0; 4] {
                    for (ti, &(_, thresh)) in top_rules.iter().enumerate() {
                        let Some((is_top, thr)) = thresh else {
                            keep_mask = [0; 4];
                            break;
                        };
                        match top_slabs[ti][page_idx] {
                            None => {
                                keep_mask = [0; 4];
                                break;
                            }
                            Some(crate::store::ColSlab::Numbers(ns)) => {
                                for w in 0..4 {
                                    keep_mask[w] &= ns.present[w];
                                    let mut bits = keep_mask[w];
                                    while bits != 0 {
                                        let tz = bits.trailing_zeros() as usize;
                                        bits &= bits - 1;
                                        let v = ns.get_present(w * 64 + tz);
                                        let ok = v.is_finite() && if is_top { v >= thr } else { v <= thr };
                                        if !ok {
                                            keep_mask[w] &= !(1u64 << tz);
                                        }
                                    }
                                }
                            }
                            Some(crate::store::ColSlab::Values(vs)) => {
                                if vs.is_dict_text() {
                                    keep_mask = [0; 4];
                                    break;
                                }
                                for w in 0..4 {
                                    keep_mask[w] &= vs.present[w];
                                    let mut bits = keep_mask[w];
                                    while bits != 0 {
                                        let tz = bits.trailing_zeros() as usize;
                                        bits &= bits - 1;
                                        let ok = matches!(vs.get_f64(w * 64 + tz), Some(v) if v.is_finite() && if is_top { v >= thr } else { v <= thr });
                                        if !ok {
                                            keep_mask[w] &= !(1u64 << tz);
                                        }
                                    }
                                }
                            }
                            Some(crate::store::ColSlab::Mixed(cs)) => {
                                let pm = cs.row_mask();
                                for w in 0..4 {
                                    keep_mask[w] &= pm[w];
                                    let mut bits = keep_mask[w];
                                    while bits != 0 {
                                        let tz = bits.trailing_zeros() as usize;
                                        bits &= bits - 1;
                                        let ok = matches!(cs.get_f64(w * 64 + tz), Some(v) if v.is_finite() && if is_top { v >= thr } else { v <= thr });
                                        if !ok {
                                            keep_mask[w] &= !(1u64 << tz);
                                        }
                                    }
                                }
                            }
                        }
                        if keep_mask == [0; 4] {
                            break;
                        }
                    }
                }

                // 3) Dynamic filters (Above/Below Average + hoisted date serial ranges)
                if keep_mask != [0; 4] {
                    for (di, (_, rule)) in dyn_rules.iter().enumerate() {
                        match dyn_slabs[di][page_idx] {
                            None => {
                                keep_mask = [0; 4];
                                break;
                            }
                            Some(crate::store::ColSlab::Numbers(ns)) => {
                                for w in 0..4 {
                                    keep_mask[w] &= ns.present[w];
                                    let mut bits = keep_mask[w];
                                    while bits != 0 {
                                        let tz = bits.trailing_zeros() as usize;
                                        bits &= bits - 1;
                                        if !rule.matches_f64(ns.get_present(w * 64 + tz)) {
                                            keep_mask[w] &= !(1u64 << tz);
                                        }
                                    }
                                }
                            }
                            Some(crate::store::ColSlab::Values(vs)) => {
                                if vs.is_dict_text() {
                                    keep_mask = [0; 4];
                                    break;
                                }
                                for w in 0..4 {
                                    keep_mask[w] &= vs.present[w];
                                    let mut bits = keep_mask[w];
                                    while bits != 0 {
                                        let tz = bits.trailing_zeros() as usize;
                                        bits &= bits - 1;
                                        let ok = matches!(vs.get_f64(w * 64 + tz), Some(v) if rule.matches_f64(v));
                                        if !ok {
                                            keep_mask[w] &= !(1u64 << tz);
                                        }
                                    }
                                }
                            }
                            Some(crate::store::ColSlab::Mixed(cs)) => {
                                let pm = cs.row_mask();
                                for w in 0..4 {
                                    keep_mask[w] &= pm[w];
                                    let mut bits = keep_mask[w];
                                    while bits != 0 {
                                        let tz = bits.trailing_zeros() as usize;
                                        bits &= bits - 1;
                                        let ok = matches!(cs.get_f64(w * 64 + tz), Some(v) if rule.matches_f64(v));
                                        if !ok {
                                            keep_mask[w] &= !(1u64 << tz);
                                        }
                                    }
                                }
                            }
                        }
                        if keep_mask == [0; 4] {
                            break;
                        }
                    }
                }

                // 4) Date-group filters (with optional OR allows on the same column)
                if keep_mask != [0; 4] && !date_matchers.is_empty() {
                    let mut is_date_sid = |sid: u16| -> bool {
                        let idx = usize::from(sid);
                        if idx >= is_date_style_cache.len() {
                            is_date_style_cache.resize(idx + 1, None);
                        }
                        *is_date_style_cache[idx]
                            .get_or_insert_with(|| crate::style::is_date_format(&styles.get(sid).format))
                    };
                    for (gi, (col, groups)) in date_matchers.iter().enumerate() {
                        let sc = sheet.styles.page_col(pi, *col);
                        let col_fb = date_col_fbs[gi];
                        let uniform_sid = match sc.map(std::sync::Arc::as_ref) {
                            Some(crate::store::StyleColumn::Uniform(sid)) => Some(*sid),
                            None if !has_row_styles => Some(col_fb),
                            _ => None,
                        };
                        let uniform_is_date = uniform_sid.map(&mut is_date_sid);
                        let allow_opt = or_allows.get(col);
                        if uniform_is_date == Some(false) && allow_opt.is_none() {
                            keep_mask = [0; 4];
                            break;
                        }
                        let slab = date_slabs[gi][page_idx];
                        let empty_ok = allow_opt.is_some_and(AllowsMatcher::allows_empty);
                        if slab.is_none() {
                            if !empty_ok {
                                keep_mask = [0; 4];
                                break;
                            }
                            continue;
                        }
                        let slab = slab.unwrap();
                        let day_cache = &mut date_day_cache[gi];
                        let mut match_date_serial = |n: f64| -> bool {
                            if !n.is_finite() || n < 0.0 {
                                return false;
                            }
                            let day = if groups.timed {
                                n.to_bits() as i64
                            } else {
                                n.floor() as i64
                            };
                            if let Some((cached_day, hit)) = *day_cache
                                && cached_day == day
                            {
                                return hit;
                            }
                            let hit = groups.matches_serial(sys, n);
                            *day_cache = Some((day, hit));
                            hit
                        };
                        for w in 0..4 {
                            let mut bits = keep_mask[w];
                            while bits != 0 {
                                let tz = bits.trailing_zeros() as usize;
                                bits &= bits - 1;
                                let r_off = (w * 64 + tz) as u32;
                                let (sid, is_date_fmt) = match (uniform_sid, uniform_is_date) {
                                    (Some(sid), Some(b)) => (sid, b),
                                    _ => {
                                        let sid = sc
                                            .and_then(|c| c.get(r_off).copied())
                                            .or_else(|| {
                                                has_row_styles
                                                    .then(|| sheet.row_styles.get(&(base + r_off)).copied())
                                                    .flatten()
                                            })
                                            .unwrap_or(col_fb);
                                        (sid, is_date_sid(sid))
                                    }
                                };
                                let ok = match slab.value_ref(r_off) {
                                    None => empty_ok,
                                    Some(val_cow) => {
                                        let val = val_cow.as_ref();
                                        let date_hit = is_date_fmt
                                            && matches!(val, Value::Number(n) if match_date_serial(*n));
                                        date_hit
                                            || allow_opt
                                                .is_some_and(|a| a.matches_styled_value(val, sid, styles, sys))
                                    }
                                };
                                if !ok {
                                    keep_mask[w] &= !(1u64 << tz);
                                }
                            }
                        }
                        if keep_mask == [0; 4] {
                            break;
                        }
                    }
                }

                let newly_hidden = [
                    init_keep[0] & !keep_mask[0],
                    init_keep[1] & !keep_mask[1],
                    init_keep[2] & !keep_mask[2],
                    init_keep[3] & !keep_mask[3],
                ];
                if newly_hidden != [0; 4] {
                    push_mask_intervals(base, newly_hidden, &mut extra_intervals);
                }
            }
        } else {
            let resolve_cell = |r: u32, col: u32| -> (u32, u32) {
                col_merges
                    .get(&col)
                    .map_or((r, col), |cm| cm.resolve(r, col))
            };
            let vis_intervals = if hidden.is_empty() {
                vec![(first, r2)]
            } else {
                hidden.complement_in(first, r2)
            };
            for (va, vb) in vis_intervals {
                for r in va..=vb {
                    let mut keep = true;
                    for (col, groups) in &date_matchers {
                        let col = *col;
                        let (er, ec) = resolve_cell(r, col);
                        let val_cow = sheet.value_ref(er, ec);
                        let val = val_cow.as_ref();
                        let sid = sheet.style_of(er, ec);
                        let is_date_fmt = {
                            let idx = usize::from(sid);
                            if idx >= is_date_style_cache.len() {
                                is_date_style_cache.resize(idx + 1, None);
                            }
                            *is_date_style_cache[idx]
                                .get_or_insert_with(|| crate::style::is_date_format(&styles.get(sid).format))
                        };
                        let date_matched = match val {
                            Value::Number(n) if is_date_fmt => {
                                groups.matches_serial(sys, *n)
                            }
                            _ => false,
                        };
                        let allow_matched = or_allows
                            .get(&col)
                            .is_some_and(|a| a.matches_styled_value(val, sid, styles, sys));
                        if !(date_matched || allow_matched) {
                            keep = false;
                            break;
                        }
                    }
                    if keep {
                        for rule in &color_rules {
                            let (er, ec) = resolve_cell(r, rule.col);
                            let sid = sheet.style_of(er, ec);
                            let ok = if let Some(eval) = cf_eval.as_mut() {
                                let ov = eval.overlay(sheet, er, ec);
                                if ov.fill.is_none() && ov.color.is_none() {
                                    rule.lut
                                        .get(usize::from(sid))
                                        .copied()
                                        .unwrap_or(rule.default_ok)
                                } else {
                                    let static_fill = static_fills
                                        .get(usize::from(sid))
                                        .copied()
                                        .unwrap_or_else(|| effective_static_fill(styles, sid));
                                    let eff_fill = ov.fill.or(static_fill);
                                    let eff_font =
                                        ov.color.unwrap_or_else(|| styles.get(sid).color);
                                    rule.targets.iter().any(|t| match *t {
                                        ColorFilter::Fill(target) => eff_fill == target,
                                        ColorFilter::Font(target) => eff_font == target,
                                    })
                                }
                            } else {
                                rule.lut
                                    .get(usize::from(sid))
                                    .copied()
                                    .unwrap_or(rule.default_ok)
                            };
                            if !ok {
                                keep = false;
                                break;
                            }
                        }
                    }
                    if keep {
                        for &(col, thresh) in &top_rules {
                            let (er, ec) = resolve_cell(r, col);
                            let matched = match (thresh, sheet.value_ref(er, ec).as_ref()) {
                                (Some((is_top, thr)), Value::Number(v)) if v.is_finite() => {
                                    if is_top { *v >= thr } else { *v <= thr }
                                }
                                _ => false,
                            };
                            if !matched {
                                keep = false;
                                break;
                            }
                        }
                    }
                    if keep {
                        for (col, rule) in &dyn_rules {
                            let (er, ec) = resolve_cell(r, *col);
                            let matched = matches!(
                                sheet.value_ref(er, ec).as_ref(),
                                Value::Number(v) if rule.matches_f64(*v)
                            );
                            if !matched {
                                keep = false;
                                break;
                            }
                        }
                    }
                    if !keep {
                        push_interval(&mut extra_intervals, r, r);
                    }
                }
            }
        }

        if !extra_intervals.is_empty() {
            if hidden.is_empty() {
                hidden = crate::layout::HiddenIndices::from_intervals(extra_intervals);
            } else {
                let mut merged =
                    Vec::with_capacity(hidden.intervals().len() + extra_intervals.len());
                merged.extend_from_slice(hidden.intervals());
                merged.extend(extra_intervals);
                hidden = crate::layout::HiddenIndices::from_intervals(merged);
            }
        }
        hidden
    }

    pub fn hidden_rows_with_styles(
        &self,
        sheet: &Sheet,
        styles: &crate::style::StyleTable,
        sys: crate::model::DateSystem,
    ) -> HashSet<u32> {
        let intervals = self.hidden_row_intervals_with_styles(sheet, styles, sys);
        let mut out = HashSet::with_capacity(intervals.len());
        for &(lo, hi) in intervals.intervals() {
            out.extend(lo..=hi);
        }
        out
    }

    /// 获取某列全部活动的颜色筛选（合并 `color_filters` 与 `multi_color_filters`，去重保序）。
    pub fn col_colors(&self, col: u32) -> Vec<ColorFilter> {
        let mut out = Vec::new();
        if let Some(&cf) = self.color_filters.get(&col) {
            out.push(cf);
        }
        if let Some(list) = self.multi_color_filters.get(&col) {
            for &cf in list {
                if !out.contains(&cf) {
                    out.push(cf);
                }
            }
        }
        out
    }

    /// 设置某列的颜色筛选：
    /// - 0 个颜色：同时清除 `color_filters` 和 `multi_color_filters`；
    /// - 1 个颜色：写入 `color_filters`（保持 OOXML 单色兼容）并移除 `multi_color_filters`；
    /// - 2+ 个颜色：去重后写入 `multi_color_filters`（OR 语义）并移除 `color_filters`。
    pub fn set_col_colors(&mut self, col: u32, colors: Vec<ColorFilter>) {
        let mut dedup = Vec::with_capacity(colors.len());
        for c in colors {
            if !dedup.contains(&c) {
                dedup.push(c);
            }
        }
        match dedup.len() {
            0 => {
                self.color_filters.remove(&col);
                self.multi_color_filters.remove(&col);
            }
            1 => {
                self.color_filters.insert(col, dedup[0]);
                self.multi_color_filters.remove(&col);
            }
            _ => {
                self.color_filters.remove(&col);
                self.multi_color_filters.insert(col, dedup);
            }
        }
    }

    /// 清除指定列上的全部 7 类筛选条件。
    pub fn clear_col_all(&mut self, col: u32) {
        self.allows.remove(&col);
        self.criteria.remove(&col);
        self.date_groups.remove(&col);
        self.color_filters.remove(&col);
        self.multi_color_filters.remove(&col);
        self.top_filters.remove(&col);
        self.dynamic_filters.remove(&col);
    }

    /// 清除所有列上的全部 7 类筛选条件（保留 `range`）。
    pub fn clear_all_criteria(&mut self) {
        self.allows.clear();
        self.criteria.clear();
        self.date_groups.clear();
        self.color_filters.clear();
        self.multi_color_filters.clear();
        self.top_filters.clear();
        self.dynamic_filters.clear();
    }

    /// 构造去掉 `except_col` 筛选条件后的副本，用于级联筛选（仅展示其他列已放行行里的候选项）。
    pub fn without_col(&self, except_col: u32) -> Self {
        let mut f = self.clone();
        f.clear_col_all(except_col);
        f
    }

    /// 这列有没有任何筛选（值列表、条件、日期分组、单/多颜色、Top10 或动态筛选）
    pub fn is_filtered(&self, col: u32) -> bool {
        self.allows.get(&col).map(|a| !a.is_empty()).unwrap_or(false)
            || self.criteria.contains_key(&col)
            || self.date_groups.get(&col).is_some_and(|g| !g.is_empty())
            || self.color_filters.contains_key(&col)
            || self
                .multi_color_filters
                .get(&col)
                .is_some_and(|v| !v.is_empty())
            || self.top_filters.contains_key(&col)
            || self.dynamic_filters.contains_key(&col)
    }

    /// 这列是否存在活动筛选条目（包含显式空 `allows` 集与多色筛选）。
    pub fn has_col(&self, col: u32) -> bool {
        self.is_filtered(col) || self.allows.contains_key(&col)
    }

    /// 任意列是否存在单色或多色颜色筛选。
    pub fn has_any_color_filter(&self) -> bool {
        !self.color_filters.is_empty()
            || self.multi_color_filters.values().any(|v| !v.is_empty())
    }

    /// 该列是否带有任何筛选条件
    pub(crate) fn has_active_on(&self, col: u32) -> bool {
        self.allows.contains_key(&col)
            || self.criteria.contains_key(&col)
            || self.date_groups.contains_key(&col)
            || self.color_filters.contains_key(&col)
            || self.multi_color_filters.contains_key(&col)
            || self.top_filters.contains_key(&col)
            || self.dynamic_filters.contains_key(&col)
    }

    /// 任意列是否存在活动筛选
    pub fn has_any_active(&self) -> bool {
        !self.allows.is_empty()
            || !self.criteria.is_empty()
            || self.date_groups.values().any(|g| !g.is_empty())
            || !self.color_filters.is_empty()
            || self.multi_color_filters.values().any(|v| !v.is_empty())
            || !self.top_filters.is_empty()
            || !self.dynamic_filters.is_empty()
    }

    /// 候选列表只受其他列的条件限制，显式空允许集也算活动条件。
    pub fn has_active_except_col(&self, col: u32) -> bool {
        self.allows.keys().any(|&c| c != col)
            || self.criteria.keys().any(|&c| c != col)
            || self.date_groups.iter().any(|(&c, g)| c != col && !g.is_empty())
            || self.color_filters.keys().any(|&c| c != col)
            || self.multi_color_filters.iter().any(|(&c, v)| c != col && !v.is_empty())
            || self.top_filters.keys().any(|&c| c != col)
            || self.dynamic_filters.keys().any(|&c| c != col)
    }
}

/// Match the checkbox equivalence used by AllowsMatcher. Inputs are already
/// sorted, so the surviving spelling and its formatted label are deterministic.
/// Fold distinct keys only, after counting dictionary values and merged cells.
fn group_filter_choices<'a>(
    items: impl Iterator<Item = (&'a str, &'a mut u32)>,
    keep: impl Fn() -> bool,
) -> Option<()> {
    use std::borrow::Cow;
    use std::collections::hash_map::Entry;

    let mut groups: FxHashMap<Cow<'_, str>, &mut u32> = FxHashMap::default();
    for (i, (raw, count)) in items.enumerate() {
        if i % 1024 == 0 && !keep() {
            return None;
        }
        // Distinct decimal display keys cannot gain aliases by lowercasing.
        if raw.bytes().all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'-' | b'+')) {
            continue;
        }
        let key = if is_already_lowercase(raw) {
            Cow::Borrowed(raw)
        } else {
            Cow::Owned(raw.to_lowercase())
        };
        match groups.entry(key) {
            Entry::Vacant(first) => {
                first.insert(count);
            }
            Entry::Occupied(mut first) => {
                let total = first.get_mut();
                **total = total.saturating_add(*count);
                *count = 0;
            }
        }
    }
    Some(())
}

/// 级联筛选候选项：仅收集满足**其他列**筛选条件的行，同时返回 `(格式化显示键, 展示标签)`。
pub fn cascading_column_choices(
    sheet: &Sheet,
    filter: &Filter,
    col: u32,
    styles: &crate::style::StyleTable,
    sys: crate::model::DateSystem,
) -> (Vec<(String, String)>, bool) {
    let (items, numeric) = cascading_column_choices_with_counts(sheet, filter, col, styles, sys);
    (
        items.into_iter().map(|(k, lbl, _)| (k, lbl)).collect(),
        numeric,
    )
}

/// Compute rows hidden by all OTHER active filters affecting `filter` on `sheet`:
/// (1) other columns of `filter` itself (`filter.without_col(col)`), AND
/// (2) any active sibling worksheet/table filter whose data rows overlap `filter.range`.
pub fn other_active_filter_hidden_with_styles(
    sheet: &Sheet,
    styles: &crate::style::StyleTable,
    sys: crate::model::DateSystem,
    filter: &Filter,
    col: u32,
) -> Option<crate::layout::HiddenIndices> {
    let mut intervals: Vec<(u32, u32)> = Vec::new();
    let other = filter.without_col(col);
    if other.has_any_active() {
        intervals.extend_from_slice(
            other
                .hidden_row_intervals_with_styles(sheet, styles, sys)
                .intervals(),
        );
    }
    for sib in sheet.filters() {
        let same_filter = sib.range == filter.range
            || (sib.range.0 == filter.range.0
                && sib.range.1 == filter.range.1
                && sib.range.3 == filter.range.3);
        if !same_filter
            && sib.has_any_active()
            && sib.range.2 > filter.range.0
            && sib.range.0 < filter.range.2
        {
            intervals.extend_from_slice(
                sib.hidden_row_intervals_with_styles(sheet, styles, sys)
                    .intervals(),
            );
        }
    }
    (!intervals.is_empty()).then(|| crate::layout::HiddenIndices::from_intervals(intervals))
}

/// Workbook-context variant of [`other_active_filter_hidden_with_styles`] (supports cross-sheet formula CF).
pub fn other_active_filter_hidden_in_workbook(
    wb: &crate::Workbook,
    sheet_idx: usize,
    filter: &Filter,
    col: u32,
) -> Option<crate::layout::HiddenIndices> {
    let sheet = wb.sheets.get(sheet_idx)?;
    let mut intervals: Vec<(u32, u32)> = Vec::new();
    let other = filter.without_col(col);
    if other.has_any_active() {
        intervals.extend_from_slice(
            other
                .hidden_row_intervals_in_workbook(wb, sheet_idx)
                .intervals(),
        );
    }
    for sib in sheet.filters() {
        let same_filter = sib.range == filter.range
            || (sib.range.0 == filter.range.0
                && sib.range.1 == filter.range.1
                && sib.range.3 == filter.range.3);
        if !same_filter
            && sib.has_any_active()
            && sib.range.2 > filter.range.0
            && sib.range.0 < filter.range.2
        {
            intervals.extend_from_slice(
                sib.hidden_row_intervals_in_workbook(wb, sheet_idx)
                    .intervals(),
            );
        }
    }
    (!intervals.is_empty()).then(|| crate::layout::HiddenIndices::from_intervals(intervals))
}

/// 级联筛选候选项（含同类项计数）：仅收集满足**其他列及其他同表活跃筛选**条件的行，
/// 返回 `(格式化显示键, 展示标签, 同类项行数)` 及是否纯数值列。
pub fn cascading_column_choices_with_counts(
    sheet: &Sheet,
    filter: &Filter,
    col: u32,
    styles: &crate::style::StyleTable,
    sys: crate::model::DateSystem,
) -> (Vec<(String, String, u32)>, bool) {
    let other_hidden = other_active_filter_hidden_with_styles(sheet, styles, sys, filter, col);
    cascading_column_choices_with_counts_and_hidden(
        sheet,
        filter.range,
        col,
        styles,
        sys,
        other_hidden.as_ref(),
    )
}

/// Shared styled-display accumulator for both cascading (`<=100k` / active cascade) and
/// non-cascading (`>100k` `FilterColumn`) dropdown choices so formatted display keys and
/// deduplication (e.g. `1.001` & `1.004` with `"0.00"` -> single `"1.00"` item with count 2)
/// are 100% unified with [`AllowsMatcher::matches_styled_value`].
struct StyledChoiceAcc<'a> {
    sid_is_general: Vec<Option<bool>>,
    num_styled: FxHashMap<(u64, u16), (f64, u32)>,
    text_styled: FxHashMap<(&'a str, u16), u32>,
    ptr_styled: FxHashMap<(usize, u16), (&'a str, u32)>,
    special_styled: Vec<(&'static str, Value, u16, u32)>,
    empty_count: u32,
}

impl<'a> StyledChoiceAcc<'a> {
    fn new(style_len: usize, est_text: usize) -> Self {
        Self {
            sid_is_general: vec![None; style_len.max(1)],
            num_styled: FxHashMap::default(),
            text_styled: FxHashMap::with_capacity_and_hasher(est_text, Default::default()),
            ptr_styled: FxHashMap::default(),
            special_styled: Vec::new(),
            empty_count: 0,
        }
    }

    #[inline]
    fn norm_sid(&mut self, sid: u16, styles: &crate::style::StyleTable) -> u16 {
        let idx = usize::from(sid);
        if idx >= self.sid_is_general.len() {
            self.sid_is_general.resize(idx + 1, None);
        }
        let is_gen = *self.sid_is_general[idx]
            .get_or_insert_with(|| is_general_format(&styles.get(sid).format));
        if is_gen { 0 } else { sid }
    }

    #[inline]
    fn record_num(&mut self, n: f64, sid: u16, cnt: u32, styles: &crate::style::StyleTable) {
        let nb = if n == 0.0 { 0u64 } else { n.to_bits() };
        let eff_sid = self.norm_sid(sid, styles);
        self.num_styled
            .entry((nb, eff_sid))
            .and_modify(|e| e.1 = e.1.saturating_add(cnt))
            .or_insert((n, cnt));
    }

    #[inline]
    fn record_val(
        &mut self,
        v: &'a Value,
        sid: u16,
        cnt: u32,
        styles: &crate::style::StyleTable,
    ) {
        match v {
            Value::Empty => {
                self.empty_count = self.empty_count.saturating_add(cnt);
            }
            Value::Number(n) => {
                self.record_num(*n, sid, cnt, styles);
            }
            Value::Text(s) => {
                let s_ref: &'a str = s.as_ref();
                if s_ref.is_empty() {
                    self.empty_count = self.empty_count.saturating_add(cnt);
                } else {
                    let eff_sid = self.norm_sid(sid, styles);
                    if std::sync::Arc::strong_count(s) > 1 {
                        let ptr = s.as_ptr() as usize;
                        self.ptr_styled
                            .entry((ptr, eff_sid))
                            .and_modify(|e| e.1 = e.1.saturating_add(cnt))
                            .or_insert((s_ref, cnt));
                    } else {
                        self.text_styled
                            .entry((s_ref, eff_sid))
                            .and_modify(|c| *c = c.saturating_add(cnt))
                            .or_insert(cnt);
                    }
                }
            }
            Value::Bool(true) => {
                let eff_sid = self.norm_sid(sid, styles);
                if let Some(slot) = self
                    .special_styled
                    .iter_mut()
                    .find(|(k, _, s, _)| *k == "TRUE" && *s == eff_sid)
                {
                    slot.3 = slot.3.saturating_add(cnt);
                } else {
                    self.special_styled.push(("TRUE", Value::Bool(true), eff_sid, cnt));
                }
            }
            Value::Bool(false) => {
                let eff_sid = self.norm_sid(sid, styles);
                if let Some(slot) = self
                    .special_styled
                    .iter_mut()
                    .find(|(k, _, s, _)| *k == "FALSE" && *s == eff_sid)
                {
                    slot.3 = slot.3.saturating_add(cnt);
                } else {
                    self.special_styled.push(("FALSE", Value::Bool(false), eff_sid, cnt));
                }
            }
            Value::Error(e) => {
                let t = e.text();
                let eff_sid = self.norm_sid(sid, styles);
                if let Some(slot) = self
                    .special_styled
                    .iter_mut()
                    .find(|(k, _, s, _)| *k == t && *s == eff_sid)
                {
                    slot.3 = slot.3.saturating_add(cnt);
                } else {
                    self.special_styled.push((t, Value::Error(*e), eff_sid, cnt));
                }
            }
        }
    }

    fn finish(
        mut self,
        styles: &crate::style::StyleTable,
        sys: crate::model::DateSystem,
        keep: impl Fn() -> bool,
    ) -> Option<(Vec<(String, String, u32)>, bool)> {
        if !keep() {
            return None;
        }
        for ((_, eff_sid), (s_ref, cnt)) in self.ptr_styled {
            self.text_styled
                .entry((s_ref, eff_sid))
                .and_modify(|c| *c = c.saturating_add(cnt))
                .or_insert(cnt);
        }

        let mut display_groups: FxHashMap<String, (Option<f64>, u32)> =
            FxHashMap::with_capacity_and_hasher(
                self.num_styled.len() + self.text_styled.len() + self.special_styled.len(),
                Default::default(),
            );
        let mut any_nonempty = false;
        let mut all_numeric = true;

        let mut merge_group = |disp: String, sort_num: Option<f64>, cnt: u32, empty_count: &mut u32| {
            if disp.is_empty() {
                *empty_count = empty_count.saturating_add(cnt);
                return;
            }
            display_groups
                .entry(disp)
                .and_modify(|e| {
                    e.1 = e.1.saturating_add(cnt);
                    e.0 = match (e.0, sort_num) {
                        (Some(a), Some(b)) => Some(a.min(b)),
                        (Some(a), None) | (None, Some(a)) => Some(a),
                        (None, None) => None,
                    };
                })
                .or_insert((sort_num, cnt));
        };

        for ((_, eff_sid), (n, cnt)) in self.num_styled {
            let disp = if eff_sid == 0 {
                crate::model::format_number(n)
            } else {
                crate::style::format_value_in(sys, &Value::Number(n), &styles.get(eff_sid).format)
            };
            if disp.is_empty() {
                self.empty_count = self.empty_count.saturating_add(cnt);
                continue;
            }
            any_nonempty = true;
            let sort_num = if n.is_finite() {
                Some(n)
            } else {
                all_numeric = false;
                None
            };
            merge_group(disp, sort_num, cnt, &mut self.empty_count);
        }
        if !keep() {
            return None;
        }
        for ((s_ref, eff_sid), cnt) in self.text_styled {
            let trimmed = s_ref.trim();
            let parsed = parse_fast_f64(trimmed);
            if parsed.is_none() {
                all_numeric = false;
            }
            let disp = if eff_sid == 0 {
                s_ref.to_owned()
            } else {
                crate::style::format_value_in(
                    sys,
                    &Value::Text(s_ref.into()),
                    &styles.get(eff_sid).format,
                )
            };
            if !disp.is_empty() {
                any_nonempty = true;
            }
            merge_group(disp, parsed, cnt, &mut self.empty_count);
        }
        for (_, val, eff_sid, cnt) in self.special_styled {
            any_nonempty = true;
            all_numeric = false;
            let disp = if eff_sid == 0 {
                val.display()
            } else {
                crate::style::format_value_in(sys, &val, &styles.get(eff_sid).format)
            };
            merge_group(disp, None, cnt, &mut self.empty_count);
        }
        if !keep() {
            return None;
        }

        let mut num_items: Vec<(f64, String, u32)> = Vec::new();
        let mut txt_items: Vec<(String, u32)> = Vec::new();
        for (disp, (sort_num, cnt)) in display_groups {
            if let Some(x) = sort_num {
                num_items.push((x, disp, cnt));
            } else {
                txt_items.push((disp, cnt));
            }
        }

        let seen_empty = self.empty_count > 0;
        let mut out: Vec<(String, String, u32)> =
            Vec::with_capacity(usize::from(seen_empty) + num_items.len() + txt_items.len());
        if seen_empty {
            out.push((String::new(), String::new(), self.empty_count));
        }

        if num_items.len() > 8_192 {
            let mut idx: Vec<(u64, u32)> = num_items
                .iter()
                .enumerate()
                .map(|(i, (x, ..))| (x.to_bits(), i as u32))
                .collect();
            let nref = num_items.as_slice();
            parallel_stable_sort(&mut idx, &|a, b| {
                f64::from_bits(a.0)
                    .total_cmp(&f64::from_bits(b.0))
                    .then_with(|| nref[a.1 as usize].1.cmp(&nref[b.1 as usize].1))
            });
            let mut slots: Vec<Option<(String, u32)>> =
                num_items.into_iter().map(|(_, k, cnt)| Some((k, cnt))).collect();
            for (_, i) in idx {
                let (k, cnt) = slots[i as usize].take().unwrap();
                out.push((k.clone(), k, cnt));
            }
        } else {
            num_items.sort_unstable_by(|(an, a, _), (bn, b, _)| {
                an.total_cmp(bn).then_with(|| a.cmp(b))
            });
            for (_, k, cnt) in num_items {
                out.push((k.clone(), k, cnt));
            }
        }

        if txt_items.len() > 8_192 {
            let mut idx: Vec<(u64, u32)> = txt_items
                .iter()
                .enumerate()
                .map(|(i, (s, _))| (prefix_u64(s.as_bytes()), i as u32))
                .collect();
            let tref = txt_items.as_slice();
            parallel_stable_sort(&mut idx, &|a, b| {
                a.0.cmp(&b.0)
                    .then_with(|| tref[a.1 as usize].0.cmp(&tref[b.1 as usize].0))
            });
            let mut slots: Vec<Option<(String, u32)>> =
                txt_items.into_iter().map(Some).collect();
            for (_, i) in idx {
                let (k, cnt) = slots[i as usize].take().unwrap();
                out.push((k.clone(), k, cnt));
            }
        } else {
            txt_items.sort_unstable_by(|a, b| a.0.cmp(&b.0));
            for (k, cnt) in txt_items {
                out.push((k.clone(), k, cnt));
            }
        }

        group_filter_choices(
            out.iter_mut().map(|(key, _, count)| (key.as_str(), count)),
            &keep,
        )?;
        out.retain(|(_, _, count)| *count != 0);
        Some((out, any_nonempty && all_numeric))
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_styled_choices_for_intervals<'a>(
    sheet: &'a Sheet,
    col: u32,
    p_lo: u32,
    vis_intervals: &[(u32, u32)],
    merges: &ColMergeIndex,
    col_slabs: &[Option<&'a crate::store::ColSlab>],
    styles: &crate::style::StyleTable,
    est_text: usize,
) -> StyledChoiceAcc<'a> {
    let mut acc = StyledChoiceAcc::new(styles.len(), est_text);
    if merges.is_empty() {
        let has_row_styles = !sheet.row_styles.is_empty();
        let col_fb = sheet.col_styles.get(&col).copied().unwrap_or(0);
        for &(va, vb) in vis_intervals {
            let vp_lo = va / crate::store::PAGE_ROWS;
            let vp_hi = vb / crate::store::PAGE_ROWS;
            for pi in vp_lo..=vp_hi {
                let base = pi * crate::store::PAGE_ROWS;
                let lo = va.saturating_sub(base) as usize;
                let hi = (vb - base).min(crate::store::PAGE_ROWS - 1) as usize;
                let span_rows = (hi - lo + 1) as u32;
                let Some(slab) = col_slabs[(pi - p_lo) as usize] else {
                    acc.empty_count = acc.empty_count.saturating_add(span_rows);
                    continue;
                };
                let end = (hi + 1).min(slab.len());
                if lo >= end {
                    acc.empty_count = acc.empty_count.saturating_add(span_rows);
                    continue;
                }
                acc.empty_count = acc.empty_count.saturating_add((hi + 1 - end) as u32);

                let sc = sheet.styles.page_col(pi, col);
                let uniform_sid = match sc.map(std::sync::Arc::as_ref) {
                    Some(crate::store::StyleColumn::Uniform(sid)) => Some(*sid),
                    None if !has_row_styles => Some(col_fb),
                    _ => None,
                };
                let row_sid = |r_off: usize| -> u16 {
                    if let Some(sid) = uniform_sid {
                        return sid;
                    }
                    sc.and_then(|c| c.get(r_off as u32).copied())
                        .or_else(|| {
                            has_row_styles
                                .then(|| sheet.row_styles.get(&(base + r_off as u32)).copied())
                                .flatten()
                        })
                        .unwrap_or(col_fb)
                };

                let hi_idx = end - 1;
                let start_w = lo / 64;
                let end_w = hi_idx / 64;
                let span_present_cap = (end - lo) as u32;

                match slab {
                    crate::store::ColSlab::Numbers(ns) => {
                        let mut present_cnt = 0u32;
                        for w in start_w..=end_w {
                            let mut bits = ns.present[w];
                            if w == start_w {
                                bits &= !0u64 << (lo % 64);
                            }
                            if w == end_w && (hi_idx % 64) < 63 {
                                bits &= (1u64 << ((hi_idx % 64) + 1)) - 1;
                            }
                            present_cnt = present_cnt.saturating_add(bits.count_ones());
                            while bits != 0 {
                                let tz = bits.trailing_zeros() as usize;
                                bits &= bits - 1;
                                let r_off = w * 64 + tz;
                                acc.record_num(ns.get_present(r_off), row_sid(r_off), 1, styles);
                            }
                        }
                        acc.empty_count = acc
                            .empty_count
                            .saturating_add(span_present_cap.saturating_sub(present_cnt));
                    }
                    crate::store::ColSlab::Values(vs) => {
                        if let Some((codes, dict)) = vs.dict_text() {
                            if let Some(sid) = uniform_sid {
                                let mut code_counts =
                                    [0u32; crate::store::DICT_TEXT_TABLE_LEN];
                                for &code in &codes[lo..end] {
                                    code_counts[code as usize] += 1;
                                }
                                acc.empty_count = acc.empty_count.saturating_add(code_counts[0]);
                                for (code, &cnt) in
                                    code_counts.iter().enumerate().take(dict.len()).skip(1)
                                {
                                    if cnt > 0 {
                                        acc.record_val(&dict[code], sid, cnt, styles);
                                    }
                                }
                            } else {
                                for r_off in lo..end {
                                    let code = codes[r_off] as usize;
                                    if code == 0 {
                                        acc.empty_count = acc.empty_count.saturating_add(1);
                                    } else {
                                        acc.record_val(&dict[code], row_sid(r_off), 1, styles);
                                    }
                                }
                            }
                        } else {
                            let mut present_cnt = 0u32;
                            for w in start_w..=end_w {
                                let mut bits = vs.present[w];
                                if w == start_w {
                                    bits &= !0u64 << (lo % 64);
                                }
                                if w == end_w && (hi_idx % 64) < 63 {
                                    bits &= (1u64 << ((hi_idx % 64) + 1)) - 1;
                                }
                                present_cnt = present_cnt.saturating_add(bits.count_ones());
                                while bits != 0 {
                                    let tz = bits.trailing_zeros() as usize;
                                    bits &= bits - 1;
                                    let r_off = w * 64 + tz;
                                    match vs.get_view(r_off) {
                                        Some(crate::store::CellView::Number(n)) => {
                                            acc.record_num(n, row_sid(r_off), 1, styles);
                                        }
                                        Some(crate::store::CellView::Value(v)) => {
                                            acc.record_val(v, row_sid(r_off), 1, styles);
                                        }
                                        _ => {}
                                    }
                                }
                            }
                            acc.empty_count = acc
                                .empty_count
                                .saturating_add(span_present_cap.saturating_sub(present_cnt));
                        }
                    }
                    crate::store::ColSlab::Mixed(cs) => {
                        let pm = cs.row_mask();
                        let mut present_cnt = 0u32;
                        for w in start_w..=end_w {
                            let mut bits = pm[w];
                            if w == start_w {
                                bits &= !0u64 << (lo % 64);
                            }
                            if w == end_w && (hi_idx % 64) < 63 {
                                bits &= (1u64 << ((hi_idx % 64) + 1)) - 1;
                            }
                            present_cnt = present_cnt.saturating_add(bits.count_ones());
                            while bits != 0 {
                                let tz = bits.trailing_zeros() as usize;
                                bits &= bits - 1;
                                let r_off = w * 64 + tz;
                                match cs.get_view(r_off) {
                                    Some(crate::store::CellView::Number(n))
                                    | Some(crate::store::CellView::Shared {
                                        value: crate::store::SharedCellValue::Number(n),
                                        ..
                                    }) => {
                                        acc.record_num(n, row_sid(r_off), 1, styles);
                                    }
                                    Some(crate::store::CellView::Shared {
                                        value: crate::store::SharedCellValue::Empty,
                                        ..
                                    }) => {
                                        acc.empty_count = acc.empty_count.saturating_add(1);
                                    }
                                    Some(crate::store::CellView::Value(v))
                                    | Some(crate::store::CellView::Shared {
                                        value: crate::store::SharedCellValue::Value(v),
                                        ..
                                    }) => {
                                        acc.record_val(v, row_sid(r_off), 1, styles);
                                    }
                                    Some(crate::store::CellView::Cell(c)) => {
                                        acc.record_val(&c.value, row_sid(r_off), 1, styles);
                                    }
                                    None => {}
                                }
                            }
                        }
                        acc.empty_count = acc
                            .empty_count
                            .saturating_add(span_present_cap.saturating_sub(present_cnt));
                    }
                }
            }
        }
    } else {
        for &(va, vb) in vis_intervals {
            for r in va..=vb {
                let (eff_r, eff_c) = merges.resolve(r, col);
                let sid = sheet.style_of(eff_r, eff_c);
                match sheet.get_view(eff_r, eff_c) {
                    None
                    | Some(crate::store::CellView::Shared {
                        value: crate::store::SharedCellValue::Empty,
                        ..
                    }) => acc.empty_count = acc.empty_count.saturating_add(1),
                    Some(crate::store::CellView::Number(n))
                    | Some(crate::store::CellView::Shared {
                        value: crate::store::SharedCellValue::Number(n),
                        ..
                    }) => {
                        acc.record_num(n, sid, 1, styles);
                    }
                    Some(crate::store::CellView::Value(v))
                    | Some(crate::store::CellView::Shared {
                        value: crate::store::SharedCellValue::Value(v),
                        ..
                    }) => {
                        acc.record_val(v, sid, 1, styles);
                    }
                    Some(crate::store::CellView::Cell(c)) => {
                        acc.record_val(&c.value, sid, 1, styles);
                    }
                }
            }
        }
    }
    acc
}

/// The labels that stand for the chosen values `allowed` of column `col` now, sorted.
/// The rows, the drop-down list and this text all follow [`current_filter_keys`].
pub fn resolve_filter_allow_display_labels(
    sheet: &Sheet,
    range: (u32, u32, u32, u32),
    col: u32,
    styles: &crate::style::StyleTable,
    sys: crate::model::DateSystem,
    allowed: &HashSet<String>,
) -> Vec<String> {
    let mut selected: Vec<String> =
        current_filter_keys(sheet, range, col, styles, sys, allowed).iter().cloned().collect();
    selected.sort_unstable();
    selected
}

/// Values are chosen by the label a cell shows. When its number format changes, the choice still
/// stands for the value: a label that no cell shows any more is replaced by the labels the cells
/// with that value show now. A label still in use keeps its meaning, whatever its value.
pub fn current_filter_keys<'k>(
    sheet: &Sheet,
    range: (u32, u32, u32, u32),
    col: u32,
    styles: &crate::style::StyleTable,
    sys: crate::model::DateSystem,
    allowed: &'k HashSet<String>,
) -> Cow<'k, HashSet<String>> {
    if allowed.iter().all(String::is_empty) {
        return Cow::Borrowed(allowed);
    }
    FilterColumn::new(sheet, range, col).current_keys(styles, sys, allowed)
}

/// The number a label was made from, as a General cell shows it.
fn number_of_label(label: &str, sys: crate::model::DateSystem) -> Option<String> {
    if !label.bytes().any(|b| b.is_ascii_digit()) {
        return None;
    }
    let plain = parse_fast_f64(label);
    let n = plain.or_else(|| {
        // Two leap years apart: a date written without its year is no single number.
        let read = |year| {
            match crate::input_parse::parse_cell_input_with_year(label, "General", sys, year).value {
                Value::Number(n) => Some(n),
                _ => None,
            }
        };
        read(2000).filter(|n| read(2004) == Some(*n))
    })?;
    n.is_finite().then(|| crate::model::format_number(n))
}

/// 在已预计算 `other_hidden`（其他列筛选隐藏行）的前提下收集级联候选项及每项计数。
/// 采用列式页切片 + `HiddenIndices::complement_in` 区间扫描 + `DictText` 字典计数 + `StyleColumn::Uniform`
/// 整页样式缓存，避免逐行 `other_hidden.contains`、`Value::display()` 分配及 `parse::<f64>()`。
pub fn cascading_column_choices_with_counts_and_hidden(
    sheet: &Sheet,
    range: (u32, u32, u32, u32),
    col: u32,
    styles: &crate::style::StyleTable,
    sys: crate::model::DateSystem,
    other_hidden: Option<&crate::layout::HiddenIndices>,
) -> (Vec<(String, String, u32)>, bool) {
    let (r1, _, r2_raw, _) = range;
    let r2 = effective_filter_last_row(sheet, r1, r2_raw);
    if r1 >= r2 {
        return (Vec::new(), false);
    }
    let first = r1 + 1;
    let merges = ColMergeIndex::for_col(sheet, r1, r2, col);

    let vis_intervals: Vec<(u32, u32)> = match other_hidden {
        Some(h) if !h.is_empty() && h.intersects_range(first, r2) => h.complement_in(first, r2),
        _ => vec![(first, r2)],
    };
    if vis_intervals.is_empty() {
        return (Vec::new(), false);
    }

    // Track (first_row, first_sid, count) per distinct raw value so labels use the exact
    // style of the earliest visible row without formatting on every cell.
    struct TextAcc {
        first_row: u32,
        first_sid: u16,
        count: u32,
        /// Set only when a `Value::Number` collides with a `Value::Text` of the same display
        /// string and appeared on an earlier row, so label formatting uses the numeric value.
        num_override: Option<f64>,
    }

    let p_lo = first / crate::store::PAGE_ROWS;
    let p_hi = r2 / crate::store::PAGE_ROWS;
    let col_slabs = if merges.is_empty() {
        sheet.cells().col_page_slices(col, p_lo, p_hi)
    } else {
        Vec::new()
    };
    let est_text = match col_slabs.first().copied().flatten() {
        Some(crate::store::ColSlab::Values(vs))
            if !vs.is_dict_text() && vs.occupied_count() > 128 =>
        {
            (col_slabs.len() * 256).min(131_072)
        }
        _ => (col_slabs.len() * 64).min(4096),
    };

    let has_styled = styles.len() > 1
        && (col_has_non_general_style(sheet, col, p_lo, p_hi, styles)
            || merges.spans().iter().any(|&(mr1, _, mc1)| {
                !is_general_format(&styles.get(sheet.style_of(mr1, mc1)).format)
            }));
    if has_styled {
        let acc = collect_styled_choices_for_intervals(
            sheet,
            col,
            p_lo,
            &vis_intervals,
            &merges,
            &col_slabs,
            styles,
            est_text,
        );
        return acc.finish(styles, sys, || true).unwrap();
    }
    let mut text_counts: FxHashMap<&str, TextAcc> =
        FxHashMap::with_capacity_and_hasher(est_text, Default::default());
    let mut ptr_counts: FxHashMap<usize, (&str, u32, u16, u32)> = FxHashMap::default();
    let mut num_counts: FxHashMap<u64, (f64, u32, u16, u32)> = FxHashMap::default();
    let mut empty_count = 0u32;
    let mut true_acc: Option<(u32, u16, u32)> = None;
    let mut false_acc: Option<(u32, u16, u32)> = None;
    let mut err_counts: Vec<(&'static str, crate::formula::ErrKind, u32, u16, u32)> = Vec::new();
    let mut any_nonempty_num = false;

    macro_rules! record_val {
        ($v:expr, $row:expr, $sid:expr, $cnt:expr) => {{
            let row: u32 = $row;
            let sid: u16 = $sid;
            let cnt: u32 = $cnt;
            match $v {
                Value::Empty => {
                    empty_count = empty_count.saturating_add(cnt);
                }
                Value::Number(n) => {
                    any_nonempty_num = true;
                    let nb = if *n == 0.0 { 0u64 } else { n.to_bits() };
                    num_counts
                        .entry(nb)
                        .and_modify(|e| {
                            if row < e.1 {
                                e.1 = row;
                                e.2 = sid;
                            }
                            e.3 = e.3.saturating_add(cnt);
                        })
                        .or_insert((*n, row, sid, cnt));
                }
                Value::Text(s) => {
                    let s_ref: &str = s.as_ref();
                    if s_ref.is_empty() {
                        empty_count = empty_count.saturating_add(cnt);
                    } else if std::sync::Arc::strong_count(s) > 1 {
                        let ptr = s.as_ptr() as usize;
                        ptr_counts
                            .entry(ptr)
                            .and_modify(|e| {
                                if row < e.1 {
                                    e.1 = row;
                                    e.2 = sid;
                                }
                                e.3 = e.3.saturating_add(cnt);
                            })
                            .or_insert((s_ref, row, sid, cnt));
                    } else {
                        text_counts
                            .entry(s_ref)
                            .and_modify(|e| {
                                if row < e.first_row {
                                    e.first_row = row;
                                    e.first_sid = sid;
                                }
                                e.count = e.count.saturating_add(cnt);
                            })
                            .or_insert(TextAcc {
                                first_row: row,
                                first_sid: sid,
                                count: cnt,
                                num_override: None,
                            });
                    }
                }
                Value::Bool(true) => match &mut true_acc {
                    Some((fr, fs, c)) => {
                        if row < *fr {
                            *fr = row;
                            *fs = sid;
                        }
                        *c = c.saturating_add(cnt);
                    }
                    None => true_acc = Some((row, sid, cnt)),
                },
                Value::Bool(false) => match &mut false_acc {
                    Some((fr, fs, c)) => {
                        if row < *fr {
                            *fr = row;
                            *fs = sid;
                        }
                        *c = c.saturating_add(cnt);
                    }
                    None => false_acc = Some((row, sid, cnt)),
                },
                Value::Error(e) => {
                    let t = e.text();
                    if let Some((_, _, fr, fs, c)) = err_counts.iter_mut().find(|(k, ..)| *k == t) {
                        if row < *fr {
                            *fr = row;
                            *fs = sid;
                        }
                        *c = c.saturating_add(cnt);
                    } else {
                        err_counts.push((t, *e, row, sid, cnt));
                    }
                }
            }
        }};
    }

    if merges.is_empty() {
        let has_row_styles = !sheet.row_styles.is_empty();
        let col_fb = sheet.col_styles.get(&col).copied().unwrap_or(0);
        for &(va, vb) in &vis_intervals {
            let vp_lo = va / crate::store::PAGE_ROWS;
            let vp_hi = vb / crate::store::PAGE_ROWS;
            for pi in vp_lo..=vp_hi {
                let base = pi * crate::store::PAGE_ROWS;
                let lo = va.saturating_sub(base) as usize;
                let hi = (vb - base).min(crate::store::PAGE_ROWS - 1) as usize;
                let span_rows = (hi - lo + 1) as u32;
                let Some(slab) = col_slabs[(pi - p_lo) as usize] else {
                    empty_count = empty_count.saturating_add(span_rows);
                    continue;
                };
                let end = (hi + 1).min(slab.len());
                if lo >= end {
                    empty_count = empty_count.saturating_add(span_rows);
                    continue;
                }
                let tail_empty = (hi + 1 - end) as u32;
                empty_count = empty_count.saturating_add(tail_empty);

                let sc = sheet.styles.page_col(pi, col);
                let uniform_sid = match sc.map(std::sync::Arc::as_ref) {
                    Some(crate::store::StyleColumn::Uniform(sid)) => Some(*sid),
                    None if !has_row_styles => Some(col_fb),
                    _ => None,
                };
                let row_sid = |r_off: usize| -> u16 {
                    if let Some(sid) = uniform_sid {
                        return sid;
                    }
                    sc.and_then(|c| c.get(r_off as u32).copied())
                        .or_else(|| {
                            has_row_styles
                                .then(|| sheet.row_styles.get(&(base + r_off as u32)).copied())
                                .flatten()
                        })
                        .unwrap_or(col_fb)
                };

                let hi_idx = end - 1;
                let start_w = lo / 64;
                let end_w = hi_idx / 64;
                let span_present_cap = (end - lo) as u32;

                match slab {
                    crate::store::ColSlab::Numbers(ns) => {
                        let mut present_cnt = 0u32;
                        for w in start_w..=end_w {
                            let mut bits = ns.present[w];
                            if w == start_w {
                                bits &= !0u64 << (lo % 64);
                            }
                            if w == end_w && (hi_idx % 64) < 63 {
                                bits &= (1u64 << ((hi_idx % 64) + 1)) - 1;
                            }
                            present_cnt = present_cnt.saturating_add(bits.count_ones());
                            while bits != 0 {
                                let tz = bits.trailing_zeros() as usize;
                                bits &= bits - 1;
                                let r_off = w * 64 + tz;
                                let n = ns.get_present(r_off);
                                any_nonempty_num = true;
                                let nb = if n == 0.0 { 0u64 } else { n.to_bits() };
                                let row = base + r_off as u32;
                                let sid = row_sid(r_off);
                                num_counts
                                    .entry(nb)
                                    .and_modify(|e| {
                                        if row < e.1 {
                                            e.1 = row;
                                            e.2 = sid;
                                        }
                                        e.3 = e.3.saturating_add(1);
                                    })
                                    .or_insert((n, row, sid, 1));
                            }
                        }
                        empty_count =
                            empty_count.saturating_add(span_present_cap.saturating_sub(present_cnt));
                    }
                    crate::store::ColSlab::Values(vs) => {
                        if let Some((codes, dict)) = vs.dict_text() {
                            if let Some(sid) = uniform_sid {
                                let mut code_counts = [0u32; crate::store::DICT_TEXT_TABLE_LEN];
                                for &code in &codes[lo..end] {
                                    code_counts[code as usize] += 1;
                                }
                                empty_count = empty_count.saturating_add(code_counts[0]);
                                let page_first_row = base + lo as u32;
                                for (code, &cnt) in
                                    code_counts.iter().enumerate().take(dict.len()).skip(1)
                                {
                                    if cnt > 0 {
                                        record_val!(&dict[code], page_first_row, sid, cnt);
                                    }
                                }
                            } else {
                                for r_off in lo..end {
                                    let code = codes[r_off] as usize;
                                    if code == 0 {
                                        empty_count = empty_count.saturating_add(1);
                                    } else {
                                        record_val!(
                                            &dict[code],
                                            base + r_off as u32,
                                            row_sid(r_off),
                                            1
                                        );
                                    }
                                }
                            }
                        } else {
                            let mut present_cnt = 0u32;
                            for w in start_w..=end_w {
                                let mut bits = vs.present[w];
                                if w == start_w {
                                    bits &= !0u64 << (lo % 64);
                                }
                                if w == end_w && (hi_idx % 64) < 63 {
                                    bits &= (1u64 << ((hi_idx % 64) + 1)) - 1;
                                }
                                present_cnt = present_cnt.saturating_add(bits.count_ones());
                                while bits != 0 {
                                    let tz = bits.trailing_zeros() as usize;
                                    bits &= bits - 1;
                                    let r_off = w * 64 + tz;
                                    match vs.get_view(r_off) {
                                        Some(crate::store::CellView::Number(n)) => {
                                            any_nonempty_num = true;
                                            let nb = if n == 0.0 { 0u64 } else { n.to_bits() };
                                            let row = base + r_off as u32;
                                            let sid = row_sid(r_off);
                                            num_counts
                                                .entry(nb)
                                                .and_modify(|e| {
                                                    if row < e.1 {
                                                        e.1 = row;
                                                        e.2 = sid;
                                                    }
                                                    e.3 = e.3.saturating_add(1);
                                                })
                                                .or_insert((n, row, sid, 1));
                                        }
                                        Some(crate::store::CellView::Value(v)) => {
                                            record_val!(v, base + r_off as u32, row_sid(r_off), 1);
                                        }
                                        _ => {}
                                    }
                                }
                            }
                            empty_count = empty_count
                                .saturating_add(span_present_cap.saturating_sub(present_cnt));
                        }
                    }
                    crate::store::ColSlab::Mixed(cs) => {
                        let pm = cs.row_mask();
                        let mut present_cnt = 0u32;
                        for w in start_w..=end_w {
                            let mut bits = pm[w];
                            if w == start_w {
                                bits &= !0u64 << (lo % 64);
                            }
                            if w == end_w && (hi_idx % 64) < 63 {
                                bits &= (1u64 << ((hi_idx % 64) + 1)) - 1;
                            }
                            present_cnt = present_cnt.saturating_add(bits.count_ones());
                            while bits != 0 {
                                let tz = bits.trailing_zeros() as usize;
                                bits &= bits - 1;
                                let r_off = w * 64 + tz;
                                match cs.get_view(r_off) {
                                    Some(crate::store::CellView::Number(n))
                                    | Some(crate::store::CellView::Shared {
                                        value: crate::store::SharedCellValue::Number(n),
                                        ..
                                    }) => {
                                        any_nonempty_num = true;
                                        let nb = if n == 0.0 { 0u64 } else { n.to_bits() };
                                        let row = base + r_off as u32;
                                        let sid = row_sid(r_off);
                                        num_counts
                                            .entry(nb)
                                            .and_modify(|e| {
                                                if row < e.1 {
                                                    e.1 = row;
                                                    e.2 = sid;
                                                }
                                                e.3 = e.3.saturating_add(1);
                                            })
                                            .or_insert((n, row, sid, 1));
                                    }
                                    Some(crate::store::CellView::Shared {
                                        value: crate::store::SharedCellValue::Empty,
                                        ..
                                    }) => {
                                        empty_count = empty_count.saturating_add(1);
                                    }
                                    Some(crate::store::CellView::Value(v))
                                    | Some(crate::store::CellView::Shared {
                                        value: crate::store::SharedCellValue::Value(v),
                                        ..
                                    }) => {
                                        record_val!(v, base + r_off as u32, row_sid(r_off), 1);
                                    }
                                    Some(crate::store::CellView::Cell(c)) => {
                                        record_val!(&c.value, base + r_off as u32, row_sid(r_off), 1);
                                    }
                                    None => {}
                                }
                            }
                        }
                        empty_count =
                            empty_count.saturating_add(span_present_cap.saturating_sub(present_cnt));
                    }
                }
            }
        }
    } else {
        for &(va, vb) in &vis_intervals {
            for r in va..=vb {
                let (eff_r, eff_c) = merges.resolve(r, col);
                let sid = sheet.style_of(eff_r, eff_c);
                match sheet.get_view(eff_r, eff_c) {
                    None
                    | Some(crate::store::CellView::Shared {
                        value: crate::store::SharedCellValue::Empty,
                        ..
                    }) => empty_count = empty_count.saturating_add(1),
                    Some(crate::store::CellView::Number(n))
                    | Some(crate::store::CellView::Shared {
                        value: crate::store::SharedCellValue::Number(n),
                        ..
                    }) => {
                        any_nonempty_num = true;
                        let nb = if n == 0.0 { 0u64 } else { n.to_bits() };
                        num_counts
                            .entry(nb)
                            .and_modify(|e| {
                                if r < e.1 {
                                    e.1 = r;
                                    e.2 = sid;
                                }
                                e.3 = e.3.saturating_add(1);
                            })
                            .or_insert((n, r, sid, 1));
                    }
                    Some(crate::store::CellView::Value(v))
                    | Some(crate::store::CellView::Shared {
                        value: crate::store::SharedCellValue::Value(v),
                        ..
                    }) => {
                        record_val!(v, r, sid, 1);
                    }
                    Some(crate::store::CellView::Cell(c)) => {
                        record_val!(&c.value, r, sid, 1);
                    }
                }
            }
        }
    }

    for (_, (s_ref, fr, fs, cnt)) in ptr_counts {
        text_counts
            .entry(s_ref)
            .and_modify(|e| {
                if fr < e.first_row {
                    e.first_row = fr;
                    e.first_sid = fs;
                }
                e.count = e.count.saturating_add(cnt);
            })
            .or_insert(TextAcc {
                first_row: fr,
                first_sid: fs,
                count: cnt,
                num_override: None,
            });
    }

    let mut sid_is_general: Vec<Option<bool>> = vec![None; styles.len().max(1)];
    let is_gen_sid = |cache: &mut Vec<Option<bool>>, sid: u16| -> bool {
        let idx = usize::from(sid);
        if idx >= cache.len() {
            cache.resize(idx + 1, None);
        }
        *cache[idx].get_or_insert_with(|| {
            let fmt = &styles.get(sid).format;
            fmt.is_empty() || fmt.eq_ignore_ascii_case("General")
        })
    };
    let format_label = |cache: &mut Vec<Option<bool>>, raw: &str, sid: u16, val: &Value| -> String {
        if raw.is_empty() {
            return String::new();
        }
        if is_gen_sid(cache, sid) {
            raw.to_owned()
        } else {
            crate::style::format_value_in(sys, val, &styles.get(sid).format)
        }
    };

    let mut special_vals: FxHashMap<&'static str, (Value, u32, u16, u32)> = FxHashMap::default();
    if let Some((fr, fs, cnt)) = true_acc {
        special_vals.insert("TRUE", (Value::Bool(true), fr, fs, cnt));
    }
    if let Some((fr, fs, cnt)) = false_acc {
        special_vals.insert("FALSE", (Value::Bool(false), fr, fs, cnt));
    }
    for (t, ek, fr, fs, cnt) in err_counts {
        special_vals.insert(t, (Value::Error(ek), fr, fs, cnt));
    }

    let mut all_numeric = true;
    let mut any_nonempty = any_nonempty_num;
    if !special_vals.is_empty() {
        any_nonempty = true;
        all_numeric = false;
    }

    // Format distinct numbers ONCE (not per row!) and merge any collisions with text_counts.
    let mut num_owned_items: Vec<(f64, String, String, u32)> =
        Vec::with_capacity(num_counts.len());
    let mut extra_txt: Vec<(String, String, u32)> = Vec::new();
    if !num_counts.is_empty() {
        let mut seen_num_idx: FxHashMap<String, (usize, u32)> =
            FxHashMap::with_capacity_and_hasher(num_counts.len(), Default::default());
        let mut nonfinite: Option<(u32, u16, u32, f64)> = None;
        for (_, (n, fr, fs, cnt)) in num_counts {
            let s = crate::model::format_number(n);
            if let Some(tc) = text_counts.get_mut(s.as_str()) {
                if fr < tc.first_row {
                    tc.first_row = fr;
                    tc.first_sid = fs;
                    tc.num_override = Some(n);
                }
                tc.count = tc.count.saturating_add(cnt);
                continue;
            }
            if let Some(sp) = special_vals.get_mut(s.as_str()) {
                if fr < sp.1 {
                    sp.0 = Value::Number(n);
                    sp.1 = fr;
                    sp.2 = fs;
                }
                sp.3 = sp.3.saturating_add(cnt);
                continue;
            }
            if let Some(&(idx, prev_fr)) = seen_num_idx.get(&s) {
                num_owned_items[idx].3 = num_owned_items[idx].3.saturating_add(cnt);
                if fr < prev_fr {
                    num_owned_items[idx].2 =
                        format_label(&mut sid_is_general, &s, fs, &Value::Number(n));
                    seen_num_idx.insert(s, (idx, fr));
                }
                continue;
            }
            if let Some(parsed) = parse_fast_f64(&s) {
                let lbl = format_label(&mut sid_is_general, &s, fs, &Value::Number(n));
                let idx = num_owned_items.len();
                seen_num_idx.insert(s.clone(), (idx, fr));
                num_owned_items.push((parsed, s, lbl, cnt));
            } else {
                match &mut nonfinite {
                    Some((nf_fr, nf_fs, nf_cnt, nf_val)) => {
                        if fr < *nf_fr {
                            *nf_fr = fr;
                            *nf_fs = fs;
                            *nf_val = n;
                        }
                        *nf_cnt = nf_cnt.saturating_add(cnt);
                    }
                    None => nonfinite = Some((fr, fs, cnt, n)),
                }
            }
        }
        if let Some((fr, fs, cnt, n)) = nonfinite {
            if let Some(tc) = text_counts.get_mut("#NUM!") {
                if fr < tc.first_row {
                    tc.first_row = fr;
                    tc.first_sid = fs;
                    tc.num_override = Some(n);
                }
                tc.count = tc.count.saturating_add(cnt);
            } else if let Some(sp) = special_vals.get_mut("#NUM!") {
                if fr < sp.1 {
                    sp.0 = Value::Number(n);
                    sp.1 = fr;
                    sp.2 = fs;
                }
                sp.3 = sp.3.saturating_add(cnt);
            } else {
                let lbl = format_label(&mut sid_is_general, "#NUM!", fs, &Value::Number(n));
                extra_txt.push(("#NUM!".to_string(), lbl, cnt));
            }
        }
    }

    for (t, (val, fr, fs, cnt)) in special_vals {
        if let Some(tc) = text_counts.get_mut(t) {
            if fr < tc.first_row {
                tc.first_row = fr;
                tc.first_sid = fs;
                tc.num_override = None;
            }
            tc.count = tc.count.saturating_add(cnt);
        } else {
            let lbl = format_label(&mut sid_is_general, t, fs, &val);
            extra_txt.push((t.to_string(), lbl, cnt));
        }
    }

    let mut num_text_items: Vec<(f64, &str, TextAcc)> = Vec::new();
    let mut txt_items: Vec<(&str, TextAcc)> = Vec::new();
    for (s, acc) in text_counts {
        any_nonempty = true;
        let trimmed = s.trim();
        if let Some(x) = parse_fast_f64(trimmed) {
            num_text_items.push((x, s, acc));
        } else {
            all_numeric = false;
            txt_items.push((s, acc));
        }
    }

    let total_num = num_owned_items.len() + num_text_items.len();
    let seen_empty = empty_count > 0;
    let total_out = usize::from(seen_empty) + total_num + txt_items.len() + extra_txt.len();
    let mut out: Vec<(String, String, u32)> = Vec::with_capacity(total_out);
    if seen_empty {
        out.push((String::new(), String::new(), empty_count));
    }

    if total_num > 0 {
        num_owned_items.reserve(num_text_items.len());
        for (x, s, acc) in num_text_items {
            let lbl = if let Some(n) = acc.num_override {
                format_label(&mut sid_is_general, s, acc.first_sid, &Value::Number(n))
            } else if is_gen_sid(&mut sid_is_general, acc.first_sid) {
                s.to_owned()
            } else {
                crate::style::format_value_in(
                    sys,
                    &Value::Text(s.into()),
                    &styles.get(acc.first_sid).format,
                )
            };
            num_owned_items.push((x, s.to_owned(), lbl, acc.count));
        }
        if num_owned_items.len() > 8_192 {
            let mut idx: Vec<(u64, u32)> = num_owned_items
                .iter()
                .enumerate()
                .map(|(i, (x, ..))| (x.to_bits(), i as u32))
                .collect();
            let nref = num_owned_items.as_slice();
            parallel_stable_sort(&mut idx, &|a, b| {
                f64::from_bits(a.0)
                    .total_cmp(&f64::from_bits(b.0))
                    .then_with(|| nref[a.1 as usize].1.cmp(&nref[b.1 as usize].1))
            });
            let mut slots: Vec<Option<(String, String, u32)>> = num_owned_items
                .into_iter()
                .map(|(_, k, lbl, cnt)| Some((k, lbl, cnt)))
                .collect();
            for (_, i) in idx {
                out.push(slots[i as usize].take().unwrap());
            }
        } else {
            num_owned_items.sort_unstable_by(|(an, a, _, _), (bn, b, _, _)| {
                an.total_cmp(bn).then_with(|| a.cmp(b))
            });
            for (_, k, lbl, cnt) in num_owned_items {
                out.push((k, lbl, cnt));
            }
        }
    }

    let mut fmt_text_label = |s: &str, acc: &TextAcc| -> String {
        if let Some(n) = acc.num_override {
            return format_label(&mut sid_is_general, s, acc.first_sid, &Value::Number(n));
        }
        if is_gen_sid(&mut sid_is_general, acc.first_sid) {
            s.to_owned()
        } else {
            crate::style::format_value_in(
                sys,
                &Value::Text(s.into()),
                &styles.get(acc.first_sid).format,
            )
        }
    };

    if !extra_txt.is_empty() {
        let mut all_txt: Vec<(String, String, u32)> =
            Vec::with_capacity(txt_items.len() + extra_txt.len());
        for (s, acc) in txt_items {
            let lbl = fmt_text_label(s, &acc);
            all_txt.push((s.to_owned(), lbl, acc.count));
        }
        all_txt.extend(extra_txt);
        all_txt.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        out.extend(all_txt);
    } else if txt_items.len() > 8_192 {
        let mut idx: Vec<(u64, u32)> = txt_items
            .iter()
            .enumerate()
            .map(|(i, (s, _))| (prefix_u64(s.as_bytes()), i as u32))
            .collect();
        let tref = txt_items.as_slice();
        parallel_stable_sort(&mut idx, &|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| tref[a.1 as usize].0.cmp(tref[b.1 as usize].0))
        });
        for (_, i) in idx {
            let (s, ref acc) = txt_items[i as usize];
            let lbl = fmt_text_label(s, acc);
            out.push((s.to_owned(), lbl, acc.count));
        }
    } else if !txt_items.is_empty() {
        txt_items.sort_unstable_by(|a, b| a.0.cmp(b.0));
        for (s, acc) in txt_items {
            let lbl = fmt_text_label(s, &acc);
            out.push((s.to_owned(), lbl, acc.count));
        }
    }

    group_filter_choices(
        out.iter_mut().map(|(key, _, count)| (key.as_str(), count)),
        || true,
    )
    .unwrap();
    out.retain(|(_, _, count)| *count != 0);
    (out, any_nonempty && all_numeric)
}

/// 高级筛选结果
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AdvFilterReport {
    pub matched: usize,
    pub total: usize,
    pub copied_range: Option<(u32, u32, u32, u32)>,
}

fn parse_adv_cell_criterion(expr: &str) -> Criterion {
    let s = expr.trim();
    if let Some(rest) = s.strip_prefix(">=") {
        Criterion::new(CmpOp::Ge, rest.trim())
    } else if let Some(rest) = s.strip_prefix("<=") {
        Criterion::new(CmpOp::Le, rest.trim())
    } else if let Some(rest) = s.strip_prefix("<>") {
        Criterion::new(CmpOp::Ne, rest.trim())
    } else if let Some(rest) = s.strip_prefix('>') {
        Criterion::new(CmpOp::Gt, rest.trim())
    } else if let Some(rest) = s.strip_prefix('<') {
        Criterion::new(CmpOp::Lt, rest.trim())
    } else if let Some(rest) = s.strip_prefix('=') {
        Criterion::new(CmpOp::Eq, rest.trim())
    } else if pattern_has_wildcard(s) {
        Criterion::new(CmpOp::Eq, s)
    } else {
        Criterion::new(CmpOp::Eq, s)
    }
}

/// Keep the existing mixed rule (100 and "100" share a key). Only numeric
/// cells need a non-lossy spelling. Retain the exponent convention used for
/// large/small numbers, and normalize both signed zeros through the integer path.
#[inline]
fn with_advanced_key<R>(value: &Value, visit: impl FnOnce(&str) -> R) -> R {
    use std::fmt::Write;
    let Value::Number(n) = *value else { return value.with_display_str(visit) };
    if !n.is_finite() || (n.fract() == 0.0 && n.abs() < 1e15) {
        return value.with_display_str(visit);
    }
    // A round-tripping mantissa uses at most 17 significant digits. The
    // non-exponential branch adds at most ten leading fractional places.
    let mut key = crate::style::StackFmt::<48>::new();
    if !(1e-10..1e15).contains(&n.abs()) {
        write!(key, "{n:E}").unwrap();
        if let Some((m, e)) = key.as_str().split_once('E') && !e.starts_with('-') {
            let mut positive = crate::style::StackFmt::<48>::new();
            write!(positive, "{m}E+{e}").unwrap();
            return visit(positive.as_str());
        }
    } else {
        write!(key, "{n}").unwrap();
    }
    visit(key.as_str())
}

/// Zero-allocation hash of a row's comparison keys across `lc1..=lc2`, resolving
/// data-region merged slave cells to their anchor consistently with AutoFilter.
#[inline]
fn hash_row_display_values(
    sheet: &Sheet,
    row: u32,
    lc1: u32,
    lc2: u32,
    col_merges: &[ColMergeIndex],
) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for c in lc1..=lc2 {
        let (er, ec) = col_merges[(c - lc1) as usize].resolve(row, c);
        with_advanced_key(&sheet.value_ref(er, ec), |s| {
            h ^= (s.len() as u64).wrapping_add(1);
            h = h.wrapping_mul(0x0100_0000_01b3);
            for &b in s.as_bytes() {
                h ^= u64::from(b);
                h = h.wrapping_mul(0x0100_0000_01b3);
            }
            h ^= 0xff;
            h = h.wrapping_mul(0x0100_0000_01b3);
        });
    }
    h
}

/// Zero-allocation equality check of two rows' comparison keys across `lc1..=lc2`,
/// resolving data-region merged slave cells to their anchor consistently with AutoFilter.
#[inline]
fn rows_display_values_equal(
    sheet: &Sheet,
    r_a: u32,
    r_b: u32,
    lc1: u32,
    lc2: u32,
    col_merges: &[ColMergeIndex],
) -> bool {
    for c in lc1..=lc2 {
        let cm = &col_merges[(c - lc1) as usize];
        let (ra, ca) = cm.resolve(r_a, c);
        let (rb, cb) = cm.resolve(r_b, c);
        let same = with_advanced_key(&sheet.value_ref(ra, ca), |a| {
            with_advanced_key(&sheet.value_ref(rb, cb), |b| a == b)
        });
        if !same {
            return false;
        }
    }
    true
}

/// The rows an Advanced Filter lets through, found without changing the sheet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdvancedFilterMatches {
    pub rows: Vec<u32>,
    /// Data rows looked at.
    pub total: usize,
    last_row: u32,
}

/// Lists longer than this are tested on several threads.
const ADV_FILTER_PARALLEL_ROWS: u32 = 16_384;

fn eval_advanced_filter_matches(
    sheet: &Sheet,
    list_range: (u32, u32, u32, u32),
    criteria_range: Option<(u32, u32, u32, u32)>,
    unique_only: bool,
) -> Result<AdvancedFilterMatches, String> {
    let never = std::sync::atomic::AtomicBool::new(false);
    find_advanced_filter_matches(sheet, list_range, criteria_range, unique_only, &never)
        .map(|found| found.expect("not cancelled"))
}

#[cfg(test)]
fn observe_filter_work(key: &'static str, cancelled: &std::sync::atomic::AtomicBool) {
    use crate::capacity::expansion_cost;
    if expansion_cost::limit(key, 1) == 0 {
        cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
        expansion_cost::add(key, 1);
    }
}

/// Pure evaluation helper for Excel Advanced Filter: validates list/criteria ranges,
/// clamps trailing empty rows to `sheet.used_bounds()`, and finds the matching rows
/// without mutating `sheet`. `None` once `cancelled` is set.
pub fn find_advanced_filter_matches(
    sheet: &Sheet,
    list_range: (u32, u32, u32, u32),
    criteria_range: Option<(u32, u32, u32, u32)>,
    unique_only: bool,
    cancelled: &std::sync::atomic::AtomicBool,
) -> Result<Option<AdvancedFilterMatches>, String> {
    let (lr1, lc1, lr2, lc2) = list_range;
    if lr2 <= lr1 || lc2 < lc1 {
        return Err("列表区域至少包含表头和一行数据".into());
    }
    let stop = || cancelled.load(std::sync::atomic::Ordering::Relaxed);
    if stop() {
        return Ok(None);
    }
    let mut or_branches: Vec<Vec<(u32, CompiledCriterion)>> = Vec::new();
    if let Some((cr1, cc1, cr2, cc2)) = criteria_range {
        if cr2 <= cr1 {
            return Err("条件区域至少包含标题行和一行条件".into());
        }
        let mut headers = std::collections::HashMap::new();
        for col in lc1..=lc2 {
            if stop() {
                return Ok(None);
            }
            let name = sheet.value(lr1, col).display().trim().to_lowercase();
            if !name.is_empty() {
                headers.entry(name).or_insert(col);
            }
        }
        let mut crit_cols = Vec::new();
        for col in cc1..=cc2 {
            if stop() {
                return Ok(None);
            }
            let header = sheet.value(cr1, col).display();
            crit_cols.push(headers.get(&header.trim().to_lowercase()).copied().ok_or(header));
        }
        // Stored cells arrive in row order. Empty rows do not introduce
        // an OR branch. A formula with an empty result still needs a header.
        let mut last = cr1;
        for (p, cell) in sheet.iter_rect_views((cr1 + 1, cc1, cr2, cc2)) {
            if stop() {
                return Ok(None);
            }
            let criterion = CompiledCriterion::advanced(&cell.value());
            #[cfg(test)]
            crate::capacity::expansion_cost::add("advanced.terms", 1);
            let target_col = match &crit_cols[(p.col - cc1) as usize] {
                Ok(col) => *col,
                Err(_) if criterion.is_none() && cell.formula().is_none() => continue,
                Err(header) => {
                    let addr = crate::model::cell_name(cr1, p.col);
                    let header = header.trim();
                    return Err(if header.is_empty() {
                        format!("条件区域的表头 {addr} 为空，请填入列表中的列名")
                    } else {
                        format!("列表中找不到条件区域 {addr} 的列名「{header}」，请核对表头")
                    });
                }
            };
            if let Some(criterion) = criterion {
                if last != p.row {
                    or_branches.push(Vec::new());
                    last = p.row;
                }
                or_branches.last_mut().unwrap().push((target_col, criterion));
            }
        }
    }
    if stop() {
        return Ok(None);
    }

    // Clamp `lr2` to `sheet.used_bounds()` (and any data-region vertical merges extending past it)
    // so whole-column list ranges (e.g. `A:J`) never scan 1,048,575 trailing blank rows.
    let mut eff_lr2 = match sheet.used_bounds() {
        Some((_, _, ur2, _)) => lr2.min(ur2),
        None => lr1,
    };
    if !sheet.merges.is_empty() {
        for &(mr1, mc1, mr2, mc2) in sheet.merges.iter() {
            if stop() {
                return Ok(None);
            }
            if mr1 > lr1 && mr1 <= lr2 && mc1 <= lc2 && mc2 >= lc1 {
                eff_lr2 = eff_lr2.max(mr2.min(lr2));
            }
        }
    }
    if stop() {
        return Ok(None);
    }
    if eff_lr2 <= lr1 {
        return Ok(Some(AdvancedFilterMatches { rows: Vec::new(), total: 0, last_row: eff_lr2 }));
    }

    let mut col_merges = Vec::new();
    for col in lc1..=lc2 {
        if stop() {
            return Ok(None);
        }
        col_merges.push(ColMergeIndex::for_col(sheet, lr1, eff_lr2, col));
    }

    let total = (eff_lr2 - lr1) as usize;
    // Hash the same keys that will be checked for equality when removing duplicates.
    let test_rows = |from: u32, to: u32| -> Vec<(u32, u64)> {
        let mut out = Vec::new();
        let mut compared = 0usize;
        for r in from..=to {
            if stop() {
                break;
            }
            // A single row can visit the whole criteria range before it fails.
            let mut passes = or_branches.is_empty();
            'branches: for branch in &or_branches {
                for (col, crit) in branch {
                    #[cfg(test)]
                    observe_filter_work("advanced.compared", cancelled);
                    compared += 1;
                    if compared % 256 == 0 && stop() {
                        return out;
                    }
                    let (er, ec) = col_merges[(*col - lc1) as usize].resolve(r, *col);
                    if !crit.matches_value(sheet.value_ref(er, ec).as_ref()) {
                        continue 'branches;
                    }
                }
                passes = true;
                break;
            }
            if passes {
                let hash = if unique_only { hash_row_display_values(sheet, r, lc1, lc2, &col_merges) } else { 0 };
                out.push((r, hash));
            }
        }
        out
    };
    let rows = eff_lr2 - lr1;
    let workers = if rows > ADV_FILTER_PARALLEL_ROWS {
        std::thread::available_parallelism().map_or(1, |n| n.get().clamp(1, 8)) as u32
    } else {
        1
    };
    let passed: Vec<Vec<(u32, u64)>> = if workers == 1 {
        vec![test_rows(lr1 + 1, eff_lr2)]
    } else {
        let part = rows.div_ceil(workers);
        let test_rows = &test_rows;
        std::thread::scope(|scope| {
            let parts: Vec<_> = (0..workers)
                .map(|i| (lr1 + 1 + i * part, eff_lr2.min(lr1 + (i + 1) * part)))
                .filter(|(from, to)| from <= to)
                .map(|(from, to)| scope.spawn(move || test_rows(from, to)))
                .collect();
            parts.into_iter().map(|h| h.join().expect("row test")).collect()
        })
    };
    if stop() {
        return Ok(None);
    }
    let mut matched_rows: Vec<u32> = Vec::with_capacity(passed.iter().map(Vec::len).sum());
    // The first row with each hash, and the rare further ones that only share the hash.
    let mut first_rows: FxHashMap<u64, u32> = FxHashMap::default();
    let mut colliding: FxHashMap<u64, Vec<u32>> = FxHashMap::default();
    for (r, hash) in passed.into_iter().flatten() {
        if stop() {
            return Ok(None);
        }
        if unique_only {
            #[cfg(test)]
            observe_filter_work("advanced.unique", cancelled);
            match first_rows.entry(hash) {
                std::collections::hash_map::Entry::Vacant(slot) => {
                    slot.insert(r);
                }
                std::collections::hash_map::Entry::Occupied(slot) => {
                    let same = |prev: u32| rows_display_values_equal(sheet, r, prev, lc1, lc2, &col_merges);
                    let others = colliding.get(&hash).map_or(&[][..], Vec::as_slice);
                    if same(*slot.get()) || others.iter().any(|&prev| same(prev)) {
                        continue;
                    }
                    colliding.entry(hash).or_default().push(r);
                }
            }
        }
        matched_rows.push(r);
    }
    if stop() {
        return Ok(None);
    }
    Ok(Some(AdvancedFilterMatches { rows: matched_rows, total, last_row: eff_lr2 }))
}

/// Pre-evaluated read-only plan for Advanced Filter "Copy to Another Location", allowing callers
/// to preflight and allocate undo snapshots strictly for the exact `output_rect` (`(matched + 1) × w`).
#[derive(Clone, Debug)]
pub struct AdvancedFilterCopyPlan {
    pub list_range: (u32, u32, u32, u32),
    pub copy_to: (u32, u32),
    pub matched_rows: Vec<u32>,
    pub total: usize,
    pub output_rect: (u32, u32, u32, u32),
}

/// Evaluate Advanced Filter matches read-only and validate output bounds without mutating `sheet`.
pub fn plan_advanced_filter_copy(
    sheet: &Sheet,
    list_range: (u32, u32, u32, u32),
    criteria_range: Option<(u32, u32, u32, u32)>,
    copy_to: (u32, u32),
    unique_only: bool,
) -> Result<AdvancedFilterCopyPlan, String> {
    plan_advanced_filter_copy_of(
        eval_advanced_filter_matches(sheet, list_range, criteria_range, unique_only)?,
        list_range,
        copy_to,
    )
}

/// [`plan_advanced_filter_copy`] for matches that were found earlier.
pub fn plan_advanced_filter_copy_of(
    matches: AdvancedFilterMatches,
    list_range: (u32, u32, u32, u32),
    copy_to: (u32, u32),
) -> Result<AdvancedFilterCopyPlan, String> {
    let (_, lc1, _, lc2) = list_range;
    let AdvancedFilterMatches { rows: matched_rows, total, .. } = matches;
    let (dr, dc) = copy_to;
    let width = lc2 - lc1 + 1;
    let total_rows = matched_rows.len() as u64 + 1;
    let end_r_u64 = u64::from(dr) + total_rows - 1;
    let end_c_u64 = u64::from(dc) + u64::from(width) - 1;
    if end_r_u64 >= u64::from(crate::sync::MAX_ROWS)
        || end_c_u64 >= u64::from(crate::sync::MAX_COLS)
    {
        return Err(format!(
            "高级筛选复制目标超出工作表行列上限（需写入 {total_rows} 行 × {width} 列，超出最大行 {} / 最大列 {}）",
            crate::sync::MAX_ROWS,
            crate::sync::MAX_COLS
        ));
    }
    let output_rect = (dr, dc, end_r_u64 as u32, end_c_u64 as u32);
    Ok(AdvancedFilterCopyPlan {
        list_range,
        copy_to,
        matched_rows,
        total,
        output_rect,
    })
}

// 数据行复制与筛选、去重一样取合并锚点，保留原单元格内容和显示样式。表头仍按原列复制。
fn advanced_filter_copy_cell(
    sheet: &Sheet,
    fixed: &std::collections::HashSet<crate::CellRef>,
    header_row: u32,
    row: u32,
    col: u32,
) -> (crate::model::Cell, u16) {
    let (r, c) = filter_data_merge_anchor(sheet, header_row, row, col);
    let mut cell = sheet
        .get(r, c)
        .map(|cell| cell.into_owned())
        .unwrap_or_default();
    // An advanced filter copies independent records. Even a retained anchor
    // must not be allowed to populate rows outside the matched records.
    let at = crate::CellRef::new(r, c);
    if cell.formula.as_deref().is_some_and(|f| {
        fixed.contains(&at)
            || sheet.formula_output_shape(at).is_some()
            || crate::formula::is_table_formula(f)
    }) {
        cell.formula = None;
    }
    (cell, sheet.style_of(r, c))
}

/// Build a declarative [`crate::tx::SheetPasteIntent`] for an [`AdvancedFilterCopyPlan`],
/// snapshotting all source header & matched rows read-only (safe even when `copy_to` overlaps
/// `list_range`). Returns `(intent, any_style_change, clears_target_rich)`.
pub fn build_advanced_filter_copy_intent(
    sheet: &Sheet,
    sheet_idx: usize,
    plan: &AdvancedFilterCopyPlan,
) -> (crate::tx::SheetPasteIntent, bool, bool) {
    let (lr1, lc1, _, lc2) = plan.list_range;
    let (dr, dc) = plan.copy_to;
    let width = lc2 - lc1 + 1;
    let fixed = sheet.arrays.iter().map(|v| v.0).collect();
    let total_rows = plan.matched_rows.len() + 1;
    let mut intent = crate::tx::SheetPasteIntent::new(sheet_idx);
    intent.writes.reserve(total_rows.saturating_mul(width as usize));
    let mut any_style_change = false;
    let mut clears_rich = false;
    let src_rows = std::iter::once(lr1).chain(plan.matched_rows.iter().copied());
    for (row_off, src_r) in src_rows.enumerate() {
        let dst_r = dr + row_off as u32;
        for col_off in 0..width {
            let src_c = lc1 + col_off;
            let dst_c = dc + col_off;
            let (cell, src_sid) = advanced_filter_copy_cell(sheet, &fixed, lr1, src_r, src_c);
            let dst_sid = sheet.style_of(dst_r, dst_c);
            let style_changed = src_sid != dst_sid;
            if style_changed {
                any_style_change = true;
            }
            if sheet.rich.contains_key(&(dst_r, dst_c))
                || sheet.has_source_character_data(dst_r, dst_c)
            {
                clears_rich = true;
            }
            intent.writes.push(crate::tx::PasteCellWrite {
                row: dst_r,
                col: dst_c,
                cell: Some(cell),
                dynamic: None,
                style: style_changed.then_some(crate::tx::PasteStyleWrite::Id(src_sid)),
                rich: crate::tx::PasteRichWrite::Clear,
            });
        }
    }
    (intent, any_style_change, clears_rich)
}

/// Apply a previously computed [`AdvancedFilterCopyPlan`] to `sheet` without re-evaluating criteria.
pub fn apply_advanced_filter_copy(
    sheet: &mut Sheet,
    plan: &AdvancedFilterCopyPlan,
) -> AdvFilterReport {
    let (lr1, lc1, _, lc2) = plan.list_range;
    let (dr, dc) = plan.copy_to;
    let width = lc2 - lc1 + 1;
    // 先完整快照表头与命中行，避免 copy_to 与源区重叠时读到刚覆写的新值
    let fixed = sheet.arrays.iter().map(|v| v.0).collect();
    let mut snapshot: Vec<Vec<(crate::model::Cell, u16)>> =
        Vec::with_capacity(plan.matched_rows.len() + 1);
    for src_r in std::iter::once(lr1).chain(plan.matched_rows.iter().copied()) {
        let row_cells: Vec<(crate::model::Cell, u16)> = (0..width)
            .map(|off| advanced_filter_copy_cell(sheet, &fixed, lr1, src_r, lc1 + off))
            .collect();
        snapshot.push(row_cells);
    }
    for (row_off, row_cells) in snapshot.into_iter().enumerate() {
        let dst_r = dr + row_off as u32;
        for (col_off, (cell, sid)) in row_cells.into_iter().enumerate() {
            let dst_c = dc + col_off as u32;
            sheet.set(dst_r, dst_c, cell);
            sheet.set_style(dst_r, dst_c, sid);
            if !sheet.rich.is_empty() && sheet.rich.remove(&(dst_r, dst_c)).is_some() {
                sheet.rich_dirty = true;
            }
        }
    }
    sheet.edited = true;
    AdvFilterReport {
        matched: plan.matched_rows.len(),
        total: plan.total,
        copied_range: Some(plan.output_rect),
    }
}

/// Pure in-place Advanced Filter evaluation: returns `(AdvFilterReport, hidden_rows)`
/// without mutating `sheet`, so callers can atomically preserve table filters and roll back on error.
pub(crate) fn compute_advanced_filter_hidden(
    sheet: &Sheet,
    list_range: (u32, u32, u32, u32),
    criteria_range: Option<(u32, u32, u32, u32)>,
    unique_only: bool,
) -> Result<(AdvFilterReport, crate::layout::HiddenIndices), String> {
    let matches = eval_advanced_filter_matches(sheet, list_range, criteria_range, unique_only)?;
    Ok(advanced_filter_hidden(&matches, list_range))
}

/// The gaps between the matching rows, which are in ascending order.
pub(crate) fn advanced_filter_hidden(
    matches: &AdvancedFilterMatches,
    list_range: (u32, u32, u32, u32),
) -> (AdvFilterReport, crate::layout::HiddenIndices) {
    let mut ivs: Vec<(u32, u32)> = Vec::new();
    let mut next = list_range.0 + 1;
    for &row in &matches.rows {
        if row > next {
            ivs.push((next, row - 1));
        }
        next = row + 1;
    }
    if next <= matches.last_row {
        ivs.push((next, matches.last_row));
    }
    (
        AdvFilterReport {
            matched: matches.rows.len(),
            total: matches.total,
            copied_range: None,
        },
        crate::layout::HiddenIndices::from_intervals(ivs),
    )
}

/// Excel 高级筛选：支持条件区域（同行 AND、多行 OR、比较运算符与 `*`/`?` 通配符）、原地隐藏或复制到目标位置、选择不重复记录。
pub fn advanced_filter(
    sheet: &mut Sheet,
    list_range: (u32, u32, u32, u32),
    criteria_range: Option<(u32, u32, u32, u32)>,
    copy_to: Option<(u32, u32)>,
    unique_only: bool,
) -> Result<AdvFilterReport, String> {
    if let Some(dst) = copy_to {
        let plan = plan_advanced_filter_copy(sheet, list_range, criteria_range, dst, unique_only)?;
        return Ok(apply_advanced_filter_copy(sheet, &plan));
    }
    // 原地筛选：隐藏未命中的行
    let (report, hidden) = compute_advanced_filter_hidden(sheet, list_range, criteria_range, unique_only)?;
    sheet.hidden_rows = hidden;
    sheet.filter_dirty = true;
    Ok(report)
}

/// 扫描筛选列内的日期层级（年 -> 月 -> 日）、各日期/颜色计数、出现的填充色/字体色以及空白格状态。
/// 自动识别数据区内的合并格（起始行 `> r1`），按左上锚点解析值、空白与样式（含条件格式叠加色与图案背景色）。
pub fn collect_column_dates_and_colors(
    sheet: &Sheet,
    styles: &crate::style::StyleTable,
    sys: crate::model::DateSystem,
    range: (u32, u32, u32, u32),
    col: u32,
) -> ColumnFilterMeta {
    collect_column_dates_and_colors_with_hidden_in(sheet, styles, sys, range, col, None, None)
}

/// 在完整工作簿上下文中扫描筛选列内的日期层级与颜色元数据（支持跨表公式与命名区域条件格式）。
pub fn collect_column_dates_and_colors_in_workbook(
    wb: &crate::Workbook,
    sheet_idx: usize,
    range: (u32, u32, u32, u32),
    col: u32,
) -> ColumnFilterMeta {
    let Some(sheet) = wb.sheets.get(sheet_idx) else {
        return ColumnFilterMeta::default();
    };
    collect_column_dates_and_colors_with_hidden_in(
        sheet,
        &wb.styles,
        wb.date_system,
        range,
        col,
        None,
        Some((wb, sheet_idx)),
    )
}

/// 扫描筛选列内的日期层级与颜色元数据，支持按其他列已生效的筛选条件级联过滤。
pub fn collect_column_dates_and_colors_for_filter(
    sheet: &Sheet,
    styles: &crate::style::StyleTable,
    sys: crate::model::DateSystem,
    filter: &Filter,
    col: u32,
) -> ColumnFilterMeta {
    let other_hidden = other_active_filter_hidden_with_styles(sheet, styles, sys, filter, col);
    collect_column_dates_and_colors_with_hidden_in(
        sheet,
        styles,
        sys,
        filter.range,
        col,
        other_hidden.as_ref(),
        None,
    )
}

/// 在完整工作簿上下文中扫描筛选列内的日期层级与颜色元数据（支持级联与跨表条件格式）。
pub fn collect_column_dates_and_colors_for_filter_in_workbook(
    wb: &crate::Workbook,
    sheet_idx: usize,
    filter: &Filter,
    col: u32,
) -> ColumnFilterMeta {
    let Some(sheet) = wb.sheets.get(sheet_idx) else {
        return ColumnFilterMeta::default();
    };
    let other_hidden = other_active_filter_hidden_in_workbook(wb, sheet_idx, filter, col);
    collect_column_dates_and_colors_with_hidden_in(
        sheet,
        &wb.styles,
        wb.date_system,
        filter.range,
        col,
        other_hidden.as_ref(),
        Some((wb, sheet_idx)),
    )
}

/// 在已预计算 `other_hidden` 的前提下扫描筛选列内的日期层级（含每日计数）、空白格计数与颜色（含每色计数）。
pub fn collect_column_dates_and_colors_with_hidden(
    sheet: &Sheet,
    styles: &crate::style::StyleTable,
    sys: crate::model::DateSystem,
    range: (u32, u32, u32, u32),
    col: u32,
    other_hidden: Option<&crate::layout::HiddenIndices>,
) -> ColumnFilterMeta {
    collect_column_dates_and_colors_with_hidden_in(
        sheet,
        styles,
        sys,
        range,
        col,
        other_hidden,
        None,
    )
}

/// Combine another-column filter hidden mask with manually hidden / collapsed outline rows
/// (`sheet.hidden_rows_user`) within `first..=last`. Zero allocation when `user_hidden` does
/// not intersect `first..=last`.
pub fn merge_hidden_with_user_hidden(
    other_hidden: Option<crate::layout::HiddenIndices>,
    user_hidden: &crate::layout::HiddenIndices,
    first: u32,
    last: u32,
) -> Option<crate::layout::HiddenIndices> {
    if first > last || !user_hidden.intersects_range(first, last) {
        return other_hidden;
    }
    let mut intervals = other_hidden
        .map(|h| h.intervals().to_vec())
        .unwrap_or_default();
    let spans = user_hidden.intervals();
    let start = spans.partition_point(|&(_, end)| end < first);
    for &(lo, hi) in &spans[start..] {
        if lo > last {
            break;
        }
        intervals.push((lo.max(first), hi.min(last)));
    }
    Some(crate::layout::HiddenIndices::from_intervals(intervals))
}

/// 在已预计算 `other_hidden` 与完整工作簿上下文中扫描筛选列内的日期层级与颜色元数据。
pub fn collect_column_dates_and_colors_with_hidden_in_workbook(
    wb: &crate::Workbook,
    sheet_idx: usize,
    range: (u32, u32, u32, u32),
    col: u32,
    other_hidden: Option<&crate::layout::HiddenIndices>,
) -> ColumnFilterMeta {
    let Some(sheet) = wb.sheets.get(sheet_idx) else {
        return ColumnFilterMeta::default();
    };
    collect_column_dates_and_colors_with_hidden_in(
        sheet,
        &wb.styles,
        wb.date_system,
        range,
        col,
        other_hidden,
        Some((wb, sheet_idx)),
    )
}

fn collect_column_dates_and_colors_with_hidden_in(
    sheet: &Sheet,
    styles: &crate::style::StyleTable,
    sys: crate::model::DateSystem,
    range: (u32, u32, u32, u32),
    col: u32,
    other_hidden: Option<&crate::layout::HiddenIndices>,
    workbook: Option<(&crate::Workbook, usize)>,
) -> ColumnFilterMeta {
    let (r1, _, r2_raw, _) = range;
    let r2 = color_filter_last_row(sheet, r1, r2_raw, col, effective_filter_last_row(sheet, r1, r2_raw));
    let mut meta = ColumnFilterMeta::default();
    if r1 >= r2 {
        return meta;
    }
    let first = r1 + 1;
    let merges = ColMergeIndex::for_col(sheet, r1, r2, col);
    let cf_spans = if merges.is_empty() {
        cf_color_row_spans_for_col(&sheet.cf, first, r2, col)
    } else {
        Vec::new()
    };
    let (need_cf, cf_needs_stats, cf_needs_formula) = if sheet.cf.blocks.is_empty() {
        (false, false, false)
    } else if !merges.is_empty() {
        let any = sheet
            .cf
            .blocks
            .iter()
            .any(|b| cf_block_can_color(&sheet.cf, b));
        if any {
            let (ns, nf) = cf_requirements_sheet_wide(&sheet.cf);
            (true, ns, nf)
        } else {
            (false, false, false)
        }
    } else if !cf_spans.is_empty() {
        let (ns, nf) = cf_requirements_for_spans(&sheet.cf, &[(col, cf_spans.clone())]);
        (true, ns, nf)
    } else {
        (false, false, false)
    };
    let local_cf_book = maybe_local_cf_book(sheet, cf_needs_formula, workbook);
    let mut cf_eval = need_cf.then(|| {
        let wb_ref = workbook
            .or_else(|| local_cf_book.as_ref().map(|b| (b, 0)));
        CfColorEval::new(sheet, cf_needs_stats, cf_needs_formula, wb_ref, sys)
    });

    struct ColorMetaAcc<'a> {
        styles: &'a crate::style::StyleTable,
        meta: &'a mut ColumnFilterMeta,
        seen_fills: FxHashMap<Option<[u8; 3]>, usize>,
        seen_fonts: FxHashMap<[u8; 3], usize>,
        /// Pure static properties per `sid`: `(static_fill, static_font, is_date)`.
        sid_static: Vec<Option<(Option<[u8; 3]>, [u8; 3], bool)>>,
        /// Cached indices into `meta` for un-overridden `sid` fast path.
        sid_color_idx: Vec<Option<(usize, usize, bool)>>,
    }

    impl<'a> ColorMetaAcc<'a> {
        #[inline]
        fn static_props(&mut self, sid: u16) -> (Option<[u8; 3]>, [u8; 3], bool) {
            let idx = usize::from(sid);
            if idx >= self.sid_static.len() {
                self.sid_static.resize(idx + 1, None);
            }
            if let Some(v) = self.sid_static[idx] {
                return v;
            }
            let st = self.styles.get(sid);
            let props = (
                effective_static_fill(self.styles, sid),
                st.color,
                crate::style::is_date_format(&st.format),
            );
            self.sid_static[idx] = Some(props);
            props
        }

        #[inline]
        fn record_color_pair(&mut self, fill: Option<[u8; 3]>, font: [u8; 3], n: u32) -> (usize, usize) {
            let fi = *self.seen_fills.entry(fill).or_insert_with(|| {
                let i = self.meta.fill_colors.len();
                self.meta.fill_colors.push(fill);
                self.meta.fill_color_counts.push(0);
                i
            });
            let foi = *self.seen_fonts.entry(font).or_insert_with(|| {
                let i = self.meta.font_colors.len();
                self.meta.font_colors.push(font);
                self.meta.font_color_counts.push(0);
                i
            });
            self.meta.fill_color_counts[fi] = self.meta.fill_color_counts[fi].saturating_add(n);
            self.meta.font_color_counts[foi] = self.meta.font_color_counts[foi].saturating_add(n);
            (fi, foi)
        }

        #[inline]
        fn record_sid_n(&mut self, sid: u16, n: u32) -> bool {
            let idx = usize::from(sid);
            if idx >= self.sid_color_idx.len() {
                self.sid_color_idx.resize(idx + 1, None);
            }
            if let Some((fi, foi, is_date)) = self.sid_color_idx[idx] {
                self.meta.fill_color_counts[fi] = self.meta.fill_color_counts[fi].saturating_add(n);
                self.meta.font_color_counts[foi] =
                    self.meta.font_color_counts[foi].saturating_add(n);
                return is_date;
            }
            let (fill, font, is_date) = self.static_props(sid);
            let (fi, foi) = self.record_color_pair(fill, font, n);
            self.sid_color_idx[idx] = Some((fi, foi, is_date));
            is_date
        }

        #[inline]
        fn record_sid_with_overlay(&mut self, sid: u16, ov: &crate::cf::Overlay) -> bool {
            if ov.fill.is_none() && ov.color.is_none() {
                return self.record_sid_n(sid, 1);
            }
            let (static_fill, static_font, is_date) = self.static_props(sid);
            let eff_fill = ov.fill.or(static_fill);
            let eff_font = ov.color.unwrap_or(static_font);
            let _ = self.record_color_pair(eff_fill, eff_font, 1);
            is_date
        }
    }

    let style_cap = styles.len().max(1);
    let mut acc = ColorMetaAcc {
        styles,
        meta: &mut meta,
        seen_fills: FxHashMap::default(),
        seen_fonts: FxHashMap::default(),
        sid_static: vec![None; style_cap],
        sid_color_idx: vec![None; style_cap],
    };
    let mut day_counts: FxHashMap<i64, u32> = FxHashMap::default();

    let mut record_date = |n: f64| {
        if !n.is_finite() || n < 0.0 {
            return;
        }
        let day = n.floor() as i64;
        day_counts
            .entry(day)
            .and_modify(|c| *c = c.saturating_add(1))
            .or_insert(1);
    };

    if !merges.is_empty() {
        for r in first..=r2 {
            if other_hidden.is_some_and(|h| h.contains(&r)) {
                continue;
            }
            let (er, ec) = merges.resolve(r, col);
            let sid = sheet.style_of(er, ec);
            let is_date = if let Some(eval) = cf_eval.as_mut() {
                let ov = eval.overlay(sheet, er, ec);
                acc.record_sid_with_overlay(sid, &ov)
            } else {
                acc.record_sid_n(sid, 1)
            };
            let v = sheet.value_ref(er, ec);
            if is_value_blank(v.as_ref()) {
                acc.meta.blank_count = acc.meta.blank_count.saturating_add(1);
            } else if is_date && let Value::Number(n) = v.as_ref() {
                record_date(*n);
            }
        }
        acc.meta.has_blanks = acc.meta.blank_count > 0;
        for (day, cnt) in day_counts {
            if let Some((y, m, d)) = crate::formula::functions::serial_to_date_in(sys, day as f64) {
                acc.meta.dates.entry(y).or_default().entry(m).or_default().insert(d);
                acc.meta.date_counts
                    .entry((y, m, d))
                    .and_modify(|c| *c = c.saturating_add(cnt))
                    .or_insert(cnt);
            }
        }
        return meta;
    }

    let p_lo = first / crate::store::PAGE_ROWS;
    let p_hi = r2 / crate::store::PAGE_ROWS;
    let col_slabs = sheet.cells().col_page_slices(col, p_lo, p_hi);
    let has_row_styles = !sheet.row_styles.is_empty();
    let col_fb = sheet.col_styles.get(&col).copied().unwrap_or(0);

    for page_idx in 0..col_slabs.len() {
        let pi = p_lo + page_idx as u32;
        let base = pi * crate::store::PAGE_ROWS;
        let lo = first.saturating_sub(base) as usize;
        let hi = (r2 - base).min(crate::store::PAGE_ROWS - 1) as usize;
        if lo > hi {
            continue;
        }
        let page_r_lo = base + lo as u32;
        let page_r_hi = base + hi as u32;
        let page_hidden = other_hidden.filter(|h| h.intersects_range(page_r_lo, page_r_hi));
        let visible_rows = match page_hidden {
            Some(h) => h
                .complement_in(page_r_lo, page_r_hi)
                .into_iter()
                .map(|(a, b)| b - a + 1)
                .sum::<u32>(),
            None => (hi - lo + 1) as u32,
        };
        if visible_rows == 0 {
            continue;
        }
        let page_blanks = match col_slabs[page_idx] {
            None => visible_rows,
            Some(slab) => {
                if let Some(h) = page_hidden {
                    let mut blanks = 0u32;
                    for (a, b) in h.complement_in(page_r_lo, page_r_hi) {
                        for r in a..=b {
                            let r_off = r - base;
                            if slab
                                .value_ref(r_off)
                                .is_none_or(|v| is_value_blank(v.as_ref()))
                            {
                                blanks = blanks.saturating_add(1);
                            }
                        }
                    }
                    blanks
                } else {
                    let end = (hi + 1).min(slab.len());
                    let nonblank = if lo >= end {
                        0
                    } else {
                        match slab {
                            crate::store::ColSlab::Numbers(ns) => {
                                crate::store::NumberSlab::present_count_in(
                                    &ns.present,
                                    lo,
                                    end - lo,
                                ) as u32
                            }
                            crate::store::ColSlab::Values(vs) => {
                                if let Some((codes, dict)) = vs.dict_text() {
                                    if !dict.iter().skip(1).any(is_value_blank) {
                                        crate::store::NumberSlab::present_count_in(
                                            &vs.present,
                                            lo,
                                            end - lo,
                                        ) as u32
                                    } else {
                                        codes[lo..end]
                                            .iter()
                                            .filter(|&&code| {
                                                code != 0 && !is_value_blank(&dict[code as usize])
                                            })
                                            .count() as u32
                                    }
                                } else {
                                    let hi_idx = end - 1;
                                    let mut nb = 0u32;
                                    for w in (lo / 64)..=(hi_idx / 64) {
                                        let mut bits = vs.present[w];
                                        if w == lo / 64 {
                                            bits &= !0u64 << (lo % 64);
                                        }
                                        if w == hi_idx / 64 && (hi_idx % 64) < 63 {
                                            bits &= (1u64 << ((hi_idx % 64) + 1)) - 1;
                                        }
                                        while bits != 0 {
                                            let tz = bits.trailing_zeros() as usize;
                                            bits &= bits - 1;
                                            if vs
                                                .get_val(w * 64 + tz)
                                                .is_some_and(|v| !is_value_blank(v))
                                            {
                                                nb += 1;
                                            }
                                        }
                                    }
                                    nb
                                }
                            }
                            crate::store::ColSlab::Mixed(cs) => {
                                let pm = cs.row_mask();
                                let hi_idx = end - 1;
                                let mut nb = 0u32;
                                for w in (lo / 64)..=(hi_idx / 64) {
                                    let mut bits = pm[w];
                                    if w == lo / 64 {
                                        bits &= !0u64 << (lo % 64);
                                    }
                                    if w == hi_idx / 64 && (hi_idx % 64) < 63 {
                                        bits &= (1u64 << ((hi_idx % 64) + 1)) - 1;
                                    }
                                    while bits != 0 {
                                        let tz = bits.trailing_zeros() as usize;
                                        bits &= bits - 1;
                                        if cs
                                            .get_cell(w * 64 + tz)
                                            .is_some_and(|c| !is_value_blank(&c.value))
                                        {
                                            nb += 1;
                                        }
                                    }
                                }
                                nb
                            }
                        }
                    };
                    visible_rows.saturating_sub(nonblank)
                }
            }
        };
        acc.meta.blank_count = acc.meta.blank_count.saturating_add(page_blanks);
        let sc = sheet.styles.page_col(pi, col);
        let uniform_sid = match sc.map(std::sync::Arc::as_ref) {
            Some(crate::store::StyleColumn::Uniform(sid)) => Some(*sid),
            None if !has_row_styles => Some(col_fb),
            _ => None,
        };
        let page_has_cf = cf_eval.is_some()
            && spans_intersect_range(&cf_spans, page_r_lo, page_r_hi);
        if !page_has_cf && let Some(sid) = uniform_sid {
            let is_date = acc.record_sid_n(sid, visible_rows);
            if !is_date {
                continue;
            }
            let Some(slab) = col_slabs[page_idx] else {
                continue;
            };
            let end = (hi + 1).min(slab.len());
            if lo >= end {
                continue;
            }
            let hi_idx = end - 1;
            match slab {
                crate::store::ColSlab::Numbers(ns) => {
                    for w in (lo / 64)..=(hi_idx / 64) {
                        let mut bits = ns.present[w];
                        if w == lo / 64 {
                            bits &= !0u64 << (lo % 64);
                        }
                        if w == hi_idx / 64 && (hi_idx % 64) < 63 {
                            bits &= (1u64 << ((hi_idx % 64) + 1)) - 1;
                        }
                        while bits != 0 {
                            let tz = bits.trailing_zeros() as usize;
                            bits &= bits - 1;
                            let r_off = w * 64 + tz;
                            if page_hidden.is_some_and(|h| h.contains(&(base + r_off as u32))) {
                                continue;
                            }
                            record_date(ns.get_present(r_off));
                        }
                    }
                }
                crate::store::ColSlab::Values(vs) => {
                    if vs.is_dict_text() {
                        continue;
                    }
                    for w in (lo / 64)..=(hi_idx / 64) {
                        let mut bits = vs.present[w];
                        if w == lo / 64 {
                            bits &= !0u64 << (lo % 64);
                        }
                        if w == hi_idx / 64 && (hi_idx % 64) < 63 {
                            bits &= (1u64 << ((hi_idx % 64) + 1)) - 1;
                        }
                        while bits != 0 {
                            let tz = bits.trailing_zeros() as usize;
                            bits &= bits - 1;
                            let r_off = w * 64 + tz;
                            if page_hidden.is_some_and(|h| h.contains(&(base + r_off as u32))) {
                                continue;
                            }
                            if let Some(n) = vs.get_f64(r_off) {
                                record_date(n);
                            }
                        }
                    }
                }
                crate::store::ColSlab::Mixed(cs) => {
                    let pm = cs.row_mask();
                    for w in (lo / 64)..=(hi_idx / 64) {
                        let mut bits = pm[w];
                        if w == lo / 64 {
                            bits &= !0u64 << (lo % 64);
                        }
                        if w == hi_idx / 64 && (hi_idx % 64) < 63 {
                            bits &= (1u64 << ((hi_idx % 64) + 1)) - 1;
                        }
                        while bits != 0 {
                            let tz = bits.trailing_zeros() as usize;
                            bits &= bits - 1;
                            let r_off = w * 64 + tz;
                            if page_hidden.is_some_and(|h| h.contains(&(base + r_off as u32))) {
                                continue;
                            }
                            if let Some(n) = cs.get_f64(r_off) {
                                record_date(n);
                            }
                        }
                    }
                }
            }
        } else {
            let slab = col_slabs[page_idx];
            for r_off in lo..=hi {
                let r = base + r_off as u32;
                if page_hidden.is_some_and(|h| h.contains(&r)) {
                    continue;
                }
                let sid = uniform_sid.unwrap_or_else(|| {
                    sc.and_then(|c| c.get(r_off as u32).copied())
                        .or_else(|| {
                            has_row_styles
                                .then(|| sheet.row_styles.get(&r).copied())
                                .flatten()
                        })
                        .unwrap_or(col_fb)
                });
                let is_date = if page_has_cf && let Some(eval) = cf_eval.as_mut() {
                    let ov = eval.overlay(sheet, r, col);
                    acc.record_sid_with_overlay(sid, &ov)
                } else {
                    acc.record_sid_n(sid, 1)
                };
                if is_date
                    && let Some(s) = slab
                    && let Some(v) = s.value_ref(r_off as u32)
                    && let Value::Number(n) = v.as_ref()
                {
                    record_date(*n);
                }
            }
        }
    }
    acc.meta.has_blanks = acc.meta.blank_count > 0;
    for (day, cnt) in day_counts {
        if let Some((y, m, d)) = crate::formula::functions::serial_to_date_in(sys, day as f64) {
            acc.meta.dates.entry(y).or_default().entry(m).or_default().insert(d);
            acc.meta.date_counts
                .entry((y, m, d))
                .and_modify(|c| *c = c.saturating_add(cnt))
                .or_insert(cnt);
        }
    }
    meta
}

#[inline]
fn parse_fast_f64(s: &str) -> Option<f64> {
    let bytes = s.as_bytes();
    let first = *bytes.first()?;
    if !matches!(first, b'0'..=b'9' | b'+' | b'-' | b'.' | b'i' | b'I' | b'n' | b'N') {
        return None;
    }
    // Exact fast path for 1..=15 ASCII digit integers (all <= 10^15 - 1 < 2^53).
    let (neg, digits) = if first == b'-' {
        (true, &bytes[1..])
    } else {
        (false, bytes)
    };
    if !digits.is_empty() && digits.len() <= 15 && digits.iter().all(u8::is_ascii_digit) {
        let mut acc = 0u64;
        for &b in digits {
            acc = acc * 10 + u64::from(b - b'0');
        }
        let v = acc as f64;
        return Some(if neg { -v } else { v });
    }
    s.parse::<f64>().ok().filter(|n| n.is_finite())
}

/// 某列在筛选区域里的去重值（按显示文本，排序后返回）
pub fn unique_values(sheet: &Sheet, range: (u32, u32, u32, u32), col: u32) -> Vec<String> {
    FilterColumn::new(sheet, range, col).choices().0
}

/// Shares the source column's pages; a pending popup never retains drawings or other columns.
#[derive(Clone)]
pub struct FilterColumn {
    pages: Vec<(u32, std::sync::Arc<crate::store::ColSlab>)>,
    style_pages: Vec<(u32, Option<std::sync::Arc<crate::store::StyleColumn>>)>,
    col_style: u16,
    row_styles: crate::layout::AxisStyles,
    header: u32,
    last: u32,
    col: u32,
    /// 数据区合并块预解析快照 `(mr1, mr2, mc1, anchor_value, anchor_sid)`，仅当该列存在数据区合并单元格时非空。
    merged_overrides: Vec<(u32, u32, u32, Value, u16)>,
}

impl FilterColumn {
    pub fn new(sheet: &Sheet, range: (u32, u32, u32, u32), col: u32) -> Self {
        let last = effective_filter_last_row(sheet, range.0, range.2);
        let mut pages = sheet.column_pages(col);
        pages.retain(|(base, cells)| {
            *base <= last && base.saturating_add(cells.len() as u32) > range.0.saturating_add(1)
        });
        pages.sort_unstable_by_key(|(base, _)| *base);
        let style_pages = pages
            .iter()
            .map(|&(base, _)| {
                let pi = base / crate::store::PAGE_ROWS;
                (base, sheet.styles.page_col(pi, col).cloned())
            })
            .collect();
        let col_style = sheet.col_styles.get(&col).copied().unwrap_or(0);
        let row_styles = sheet.row_styles.clone();
        let merges = ColMergeIndex::for_col(sheet, range.0, last, col);
        let merged_overrides = if merges.is_empty() {
            Vec::new()
        } else {
            merges
                .spans()
                .iter()
                .map(|&(mr1, mr2, mc1)| {
                    (mr1, mr2, mc1, sheet.value(mr1, mc1), sheet.style_of(mr1, mc1))
                })
                .collect()
        };
        Self {
            pages,
            style_pages,
            col_style,
            row_styles,
            header: range.0,
            last,
            col,
            merged_overrides,
        }
    }

    pub fn same_pages(&self, other: &Self) -> bool {
        self.header == other.header
            && self.last == other.last
            && self.col == other.col
            && self.col_style == other.col_style
            && self.row_styles == other.row_styles
            && self.merged_overrides == other.merged_overrides
            && self.pages.len() == other.pages.len()
            && self
                .pages
                .iter()
                .zip(&other.pages)
                .all(|((a, x), (b, y))| a == b && std::sync::Arc::ptr_eq(x, y))
            && self.style_pages.len() == other.style_pages.len()
            && self.style_pages.iter().zip(&other.style_pages).all(
                |((a, sx), (b, sy))| {
                    a == b
                        && match (sx, sy) {
                            (None, None) => true,
                            (Some(x), Some(y)) => std::sync::Arc::ptr_eq(x, y),
                            _ => false,
                        }
                },
            )
    }

    #[inline]
    fn is_slave_row(&self, r: u32) -> bool {
        if self.merged_overrides.is_empty() {
            return false;
        }
        let idx = self.merged_overrides.partition_point(|&(mr1, _, _, _, _)| mr1 <= r);
        let Some(&(mr1, mr2, mc1, _, _)) = idx.checked_sub(1).and_then(|i| self.merged_overrides.get(i)) else {
            return false;
        };
        r <= mr2 && (r != mr1 || self.col != mc1)
    }

    fn has_non_general_style(&self, styles: &crate::style::StyleTable) -> bool {
        if styles.len() <= 1 {
            return false;
        }
        if !is_general_format(&styles.get(self.col_style).format) {
            return true;
        }
        if !self.row_styles.is_empty() {
            let first = self.header.saturating_add(1);
            for sp in self.row_styles.spans() {
                if sp.end < first {
                    continue;
                }
                if sp.start > self.last {
                    break;
                }
                if !is_general_format(&styles.get(sp.style_id).format) {
                    return true;
                }
            }
        }
        if self
            .merged_overrides
            .iter()
            .any(|&(_, _, _, _, sid)| !is_general_format(&styles.get(sid).format))
        {
            return true;
        }
        for (_, sc_opt) in &self.style_pages {
            if let Some(sc) = sc_opt {
                match sc.as_ref() {
                    crate::store::StyleColumn::Uniform(sid) => {
                        if !is_general_format(&styles.get(*sid).format) {
                            return true;
                        }
                    }
                    crate::store::StyleColumn::Sparse { ids, .. } => {
                        if ids
                            .iter()
                            .any(|&sid| !is_general_format(&styles.get(sid).format))
                        {
                            return true;
                        }
                    }
                }
            }
        }
        false
    }

    /// Every non-empty cell of the column, a merged one once and with the row it starts in.
    fn each_cell(&self, mut visit: impl FnMut(u32, &Value)) {
        for &(base, ref cells) in &self.pages {
            let lo = self.header.saturating_add(1).saturating_sub(base);
            for off in lo..(cells.len() as u32).min((self.last + 1).saturating_sub(base)) {
                if let Some(v) = cells.value_ref(off)
                    && !self.is_slave_row(base + off)
                {
                    visit(base + off, &v);
                }
            }
        }
        for (row, _, col, v, _) in &self.merged_overrides {
            if *col != self.col {
                visit(*row, v);
            }
        }
    }

    fn style_at(&self, row: u32) -> u16 {
        let idx = self.merged_overrides.partition_point(|&(mr1, ..)| mr1 <= row);
        if let Some(&(_, mr2, _, _, sid)) = idx.checked_sub(1).and_then(|i| self.merged_overrides.get(i))
            && row <= mr2
        {
            return sid;
        }
        let idx = self.style_pages.partition_point(|&(base, _)| base <= row);
        idx.checked_sub(1)
            .and_then(|i| self.style_pages[i].1.as_ref()?.get(row - self.style_pages[i].0).copied())
            .or_else(|| self.row_styles.get(&row).copied())
            .unwrap_or(self.col_style)
    }

    /// See [`current_filter_keys`].
    pub fn current_keys<'k>(
        &self,
        styles: &crate::style::StyleTable,
        sys: crate::model::DateSystem,
        allowed: &'k HashSet<String>,
    ) -> Cow<'k, HashSet<String>> {
        let styled = self.has_non_general_style(styles);
        let mut by_number: HashMap<String, Vec<&'k str>> = HashMap::new();
        for key in allowed {
            // Without number formats a plain number is matched as it is.
            if let Some(n) = number_of_label(key, sys).filter(|n| styled || n != key) {
                by_number.entry(n).or_default().push(key);
            }
        }
        if by_number.is_empty() && !styled {
            return Cow::Borrowed(allowed);
        }
        let numbers: HashSet<String> = by_number.keys().cloned().collect();
        let matcher = AllowsMatcher::new(&numbers);
        let label_of = |v: &Value, sid: u16| {
            crate::style::format_value_in(sys, v, &styles.get(sid).format)
        };
        // Formats such as `"No. "@` change the text of a cell too.
        let mut changes_text: FxHashMap<u16, bool> = FxHashMap::default();
        let mut seen: FxHashSet<(u64, u16)> = FxHashSet::default();
        let mut now: HashMap<&'k str, HashSet<String>> = HashMap::new();
        self.each_cell(|row, v| match v {
            Value::Number(n) if matcher.matches_f64(*n) => {
                let sid = self.style_at(row);
                if !seen.insert((n.to_bits(), sid)) {
                    return;
                }
                let label = label_of(v, sid);
                for key in by_number.get(&crate::model::format_number(*n)).into_iter().flatten() {
                    now.entry(key).or_default().insert(label.clone());
                }
            }
            Value::Text(t) if styled => {
                let sid = self.style_at(row);
                let changes = *changes_text.entry(sid).or_insert_with(|| {
                    let probe = Value::Text("\u{1}".into());
                    label_of(&probe, sid) != "\u{1}"
                });
                if changes && let Some(key) = allowed.get(t.as_ref()) {
                    now.entry(key).or_default().insert(label_of(v, sid));
                }
            }
            _ => {}
        });
        for labels in now.values_mut() {
            labels.remove("");
        }
        now.retain(|key, labels| {
            !labels.is_empty() && !labels.iter().any(|l| l.eq_ignore_ascii_case(key))
        });
        if now.is_empty() {
            return Cow::Borrowed(allowed);
        }
        // Only now, with a format that did change, it takes every label to tell which are in use.
        seen.clear();
        self.each_cell(|row, v| {
            let sid = self.style_at(row);
            if let Value::Number(n) = v
                && !seen.insert((n.to_bits(), sid))
            {
                return;
            }
            now.remove(label_of(v, sid).as_str());
        });
        if now.is_empty() {
            return Cow::Borrowed(allowed);
        }
        Cow::Owned(
            allowed
                .iter()
                .flat_map(|key| {
                    now.remove(key.as_str()).unwrap_or_else(|| HashSet::from([key.clone()]))
                })
                .collect(),
        )
    }

    /// Collect formatted display choices `(display_key, display_label, count)` for large
    /// (`>100k`) non-cascading columns while preserving date/number/percent/currency formats
    /// and deduplicating visually identical formatted values identically to cascading choices.
    pub fn choices_with_counts_styled_while(
        self,
        styles: &crate::style::StyleTable,
        sys: crate::model::DateSystem,
        keep: impl Fn() -> bool,
    ) -> Option<(Vec<(String, String, u32)>, bool)> {
        if !self.has_non_general_style(styles) {
            let (raw, numeric) = self.choices_with_counts_while(keep)?;
            let out = raw
                .into_iter()
                .map(|(k, cnt)| (k.clone(), k, cnt))
                .collect();
            return Some((out, numeric));
        }

        let est_text = match self.pages.first().map(|(_, s)| s.as_ref()) {
            Some(crate::store::ColSlab::Values(vs))
                if !vs.is_dict_text() && vs.occupied_count() > 128 =>
            {
                (self.pages.len() * 256).min(131_072)
            }
            _ => (self.pages.len() * 64).min(4096),
        };
        let mut acc = StyledChoiceAcc::new(styles.len(), est_text);
        let mut counted_rows = 0u32;
        let has_merges = !self.merged_overrides.is_empty();
        let has_row_styles = !self.row_styles.is_empty();
        let col_fb = self.col_style;

        for (page_i, &(base, ref cells)) in self.pages.iter().enumerate() {
            if !keep() {
                return None;
            }
            let start = self.header.saturating_add(1).saturating_sub(base) as usize;
            if self.last < base || start >= cells.len() {
                continue;
            }
            let end = ((self.last - base) as usize + 1).min(cells.len());
            if start >= end {
                continue;
            }
            let hi = end - 1;
            let start_w = start / 64;
            let end_w = hi / 64;
            let sc = self.style_pages.get(page_i).and_then(|(_, s)| s.as_ref());
            let uniform_sid = match sc.map(std::sync::Arc::as_ref) {
                Some(crate::store::StyleColumn::Uniform(sid)) => Some(*sid),
                None if !has_row_styles => Some(col_fb),
                _ => None,
            };
            let row_sid = |r_off: usize| -> u16 {
                if let Some(sid) = uniform_sid {
                    return sid;
                }
                sc.and_then(|c| c.get(r_off as u32).copied())
                    .or_else(|| {
                        has_row_styles
                            .then(|| self.row_styles.get(&(base + r_off as u32)).copied())
                            .flatten()
                    })
                    .unwrap_or(col_fb)
            };

            match cells.as_ref() {
                crate::store::ColSlab::Numbers(ns) => {
                    for w in start_w..=end_w {
                        let mut bits = ns.present[w];
                        if w == start_w {
                            bits &= !0u64 << (start % 64);
                        }
                        if w == end_w && (hi % 64) < 63 {
                            bits &= (1u64 << ((hi % 64) + 1)) - 1;
                        }
                        if !has_merges {
                            counted_rows = counted_rows.saturating_add(bits.count_ones());
                        }
                        while bits != 0 {
                            let tz = bits.trailing_zeros() as usize;
                            bits &= bits - 1;
                            let r_off = w * 64 + tz;
                            if has_merges {
                                if self.is_slave_row(base + r_off as u32) {
                                    continue;
                                }
                                counted_rows = counted_rows.saturating_add(1);
                            }
                            acc.record_num(ns.get_present(r_off), row_sid(r_off), 1, styles);
                        }
                    }
                }
                crate::store::ColSlab::Values(vs) => {
                    if let Some((codes, dict)) = vs.dict_text() {
                        if let Some(sid) = uniform_sid {
                            let mut code_counts = [0u32; crate::store::DICT_TEXT_TABLE_LEN];
                            if has_merges {
                                for r_off in start..end {
                                    if self.is_slave_row(base + r_off as u32) {
                                        continue;
                                    }
                                    code_counts[codes[r_off] as usize] += 1;
                                }
                            } else {
                                for &code in &codes[start..end] {
                                    code_counts[code as usize] += 1;
                                }
                            }
                            for (code, &cnt) in
                                code_counts.iter().enumerate().take(dict.len()).skip(1)
                            {
                                if cnt > 0 {
                                    counted_rows = counted_rows.saturating_add(cnt);
                                    acc.record_val(&dict[code], sid, cnt, styles);
                                }
                            }
                        } else {
                            for r_off in start..end {
                                if has_merges && self.is_slave_row(base + r_off as u32) {
                                    continue;
                                }
                                let code = codes[r_off] as usize;
                                if code != 0 {
                                    counted_rows = counted_rows.saturating_add(1);
                                    acc.record_val(&dict[code], row_sid(r_off), 1, styles);
                                }
                            }
                        }
                    } else {
                        vs.for_each_view_in(start, end, |r_off, view| {
                            if has_merges && self.is_slave_row(base + r_off as u32) {
                                return;
                            }
                            match view {
                                crate::store::CellView::Number(n) => {
                                    counted_rows = counted_rows.saturating_add(1);
                                    acc.record_num(n, row_sid(r_off), 1, styles);
                                }
                                crate::store::CellView::Value(v) => {
                                    counted_rows = counted_rows.saturating_add(1);
                                    acc.record_val(v, row_sid(r_off), 1, styles);
                                }
                                _ => {}
                            }
                        });
                    }
                }
                crate::store::ColSlab::Mixed(cs) => {
                    cs.for_each_view_in(start, end, |r_off, view| {
                        if has_merges && self.is_slave_row(base + r_off as u32) {
                            return;
                        }
                        match view {
                            crate::store::CellView::Number(n) => {
                                counted_rows = counted_rows.saturating_add(1);
                                acc.record_num(n, row_sid(r_off), 1, styles);
                            }
                            crate::store::CellView::Value(v) => {
                                counted_rows = counted_rows.saturating_add(1);
                                acc.record_val(v, row_sid(r_off), 1, styles);
                            }
                            crate::store::CellView::Cell(cell) => {
                                counted_rows = counted_rows.saturating_add(1);
                                acc.record_val(&cell.value, row_sid(r_off), 1, styles);
                            }
                            crate::store::CellView::Shared { value, .. } => match value {
                                crate::store::SharedCellValue::Empty => {
                                    counted_rows = counted_rows.saturating_add(1);
                                    acc.empty_count = acc.empty_count.saturating_add(1);
                                }
                                crate::store::SharedCellValue::Number(n) => {
                                    counted_rows = counted_rows.saturating_add(1);
                                    acc.record_num(n, row_sid(r_off), 1, styles);
                                }
                                crate::store::SharedCellValue::Value(v) => {
                                    counted_rows = counted_rows.saturating_add(1);
                                    acc.record_val(v, row_sid(r_off), 1, styles);
                                }
                            },
                        }
                    });
                }
            }
        }
        for &(mr1, mr2, mc1, ref anchor_val, anchor_sid) in &self.merged_overrides {
            let slave_count = if mc1 == self.col {
                mr2.saturating_sub(mr1)
            } else {
                mr2.saturating_sub(mr1).saturating_add(1)
            };
            if slave_count > 0 {
                counted_rows = counted_rows.saturating_add(slave_count);
                acc.record_val(anchor_val, anchor_sid, slave_count, styles);
            }
        }
        let total_rows = self.last.saturating_sub(self.header);
        if counted_rows < total_rows {
            acc.empty_count = acc.empty_count.saturating_add(total_rows - counted_rows);
        }
        acc.finish(styles, sys, keep)
    }

    pub fn choices(self) -> (Vec<String>, bool) {
        self.choices_while(|| true).unwrap()
    }

    pub fn choices_while(self, keep: impl Fn() -> bool) -> Option<(Vec<String>, bool)> {
        let (items, numeric) = self.choices_with_counts_while(keep)?;
        Some((items.into_iter().map(|(s, _)| s).collect(), numeric))
    }

    pub fn choices_with_counts(self) -> (Vec<(String, u32)>, bool) {
        self.choices_with_counts_while(|| true).unwrap()
    }

    pub fn choices_with_counts_while(
        self,
        keep: impl Fn() -> bool,
    ) -> Option<(Vec<(String, u32)>, bool)> {
        // Pre-size `text_counts` for dense high-cardinality non-dict text columns to avoid rehashing.
        let est_text = match self.pages.first().map(|(_, s)| s.as_ref()) {
            Some(crate::store::ColSlab::Values(vs)) if !vs.is_dict_text() && vs.occupied_count() > 128 => {
                (self.pages.len() * 256).min(131_072)
            }
            _ => (self.pages.len() * 64).min(4096),
        };
        let mut text_counts: FxHashMap<&str, u32> =
            FxHashMap::with_capacity_and_hasher(est_text, Default::default());
        let mut ptr_counts: FxHashMap<usize, (&str, u32)> = FxHashMap::default();
        let mut num_counts: FxHashMap<u64, (f64, u32)> = FxHashMap::default();
        let mut empty_count = 0u32;
        let mut true_count = 0u32;
        let mut false_count = 0u32;
        let mut err_counts: Vec<(&'static str, u32)> = Vec::new();
        let mut counted_rows = 0u32;
        let has_merges = !self.merged_overrides.is_empty();

        macro_rules! record_value {
            ($v:expr, $cnt:expr) => {{
                let cnt: u32 = $cnt;
                counted_rows = counted_rows.saturating_add(cnt);
                match $v {
                    Value::Empty => {
                        empty_count = empty_count.saturating_add(cnt);
                    }
                    Value::Number(n) => {
                        let nb = if *n == 0.0 { 0u64 } else { n.to_bits() };
                        num_counts
                            .entry(nb)
                            .and_modify(|e| e.1 = e.1.saturating_add(cnt))
                            .or_insert((*n, cnt));
                    }
                    Value::Text(s) => {
                        let s_ref: &str = s.as_ref();
                        if s_ref.is_empty() {
                            empty_count = empty_count.saturating_add(cnt);
                        } else if std::sync::Arc::strong_count(s) > 1 {
                            let ptr = s.as_ptr() as usize;
                            ptr_counts
                                .entry(ptr)
                                .and_modify(|e| e.1 = e.1.saturating_add(cnt))
                                .or_insert((s_ref, cnt));
                        } else {
                            text_counts
                                .entry(s_ref)
                                .and_modify(|c| *c = c.saturating_add(cnt))
                                .or_insert(cnt);
                        }
                    }
                    Value::Bool(true) => {
                        true_count = true_count.saturating_add(cnt);
                    }
                    Value::Bool(false) => {
                        false_count = false_count.saturating_add(cnt);
                    }
                    Value::Error(e) => {
                        let t = e.text();
                        if let Some((_, c)) = err_counts.iter_mut().find(|(k, _)| *k == t) {
                            *c = c.saturating_add(cnt);
                        } else {
                            err_counts.push((t, cnt));
                        }
                    }
                }
            }};
        }

        for &(base, ref cells) in &self.pages {
            if !keep() { return None; }
            let start = self.header.saturating_add(1).saturating_sub(base) as usize;
            if self.last < base || start >= cells.len() { continue; }
            let end = ((self.last - base) as usize + 1).min(cells.len());
            if start >= end { continue; }
            let hi = end - 1;
            let start_w = start / 64;
            let end_w = hi / 64;

            match cells.as_ref() {
                crate::store::ColSlab::Numbers(ns) => {
                    for w in start_w..=end_w {
                        let mut bits = ns.present[w];
                        if w == start_w {
                            bits &= !0u64 << (start % 64);
                        }
                        if w == end_w && (hi % 64) < 63 {
                            bits &= (1u64 << ((hi % 64) + 1)) - 1;
                        }
                        if !has_merges {
                            counted_rows = counted_rows.saturating_add(bits.count_ones());
                        }
                        while bits != 0 {
                            let tz = bits.trailing_zeros() as usize;
                            bits &= bits - 1;
                            let r_off = w * 64 + tz;
                            if has_merges {
                                if self.is_slave_row(base + r_off as u32) {
                                    continue;
                                }
                                counted_rows = counted_rows.saturating_add(1);
                            }
                            let n = ns.get_present(r_off);
                            let nb = if n == 0.0 { 0u64 } else { n.to_bits() };
                            num_counts
                                .entry(nb)
                                .and_modify(|e| e.1 = e.1.saturating_add(1))
                                .or_insert((n, 1));
                        }
                    }
                }
                crate::store::ColSlab::Values(vs) => {
                    if let Some((codes, dict)) = vs.dict_text() {
                        let mut code_counts = [0u32; crate::store::DICT_TEXT_TABLE_LEN];
                        if has_merges {
                            for r_off in start..end {
                                if self.is_slave_row(base + r_off as u32) {
                                    continue;
                                }
                                code_counts[codes[r_off] as usize] += 1;
                            }
                        } else {
                            for &code in &codes[start..end] {
                                code_counts[code as usize] += 1;
                            }
                        }
                        for (code, &cnt) in code_counts.iter().enumerate().take(dict.len()).skip(1) {
                            if cnt > 0 {
                                record_value!(&dict[code], cnt);
                            }
                        }
                    } else {
                        vs.for_each_view_in(start, end, |r_off, view| {
                            if has_merges && self.is_slave_row(base + r_off as u32) {
                                return;
                            }
                            match view {
                                crate::store::CellView::Number(n) => {
                                    counted_rows = counted_rows.saturating_add(1);
                                    let nb = if n == 0.0 { 0u64 } else { n.to_bits() };
                                    num_counts
                                        .entry(nb)
                                        .and_modify(|e| e.1 = e.1.saturating_add(1))
                                        .or_insert((n, 1));
                                }
                                crate::store::CellView::Value(v) => {
                                    record_value!(v, 1);
                                }
                                _ => {}
                            }
                        });
                    }
                }
                crate::store::ColSlab::Mixed(cs) => {
                    cs.for_each_view_in(start, end, |r_off, view| {
                        if has_merges && self.is_slave_row(base + r_off as u32) {
                            return;
                        }
                        match view {
                            crate::store::CellView::Number(n) => {
                                counted_rows = counted_rows.saturating_add(1);
                                let nb = if n == 0.0 { 0u64 } else { n.to_bits() };
                                num_counts
                                    .entry(nb)
                                    .and_modify(|e| e.1 = e.1.saturating_add(1))
                                    .or_insert((n, 1));
                            }
                            crate::store::CellView::Value(v) => {
                                record_value!(v, 1);
                            }
                            crate::store::CellView::Cell(cell) => {
                                record_value!(&cell.value, 1);
                            }
                            crate::store::CellView::Shared { value, .. } => match value {
                                crate::store::SharedCellValue::Empty => {
                                    counted_rows = counted_rows.saturating_add(1);
                                    empty_count = empty_count.saturating_add(1);
                                }
                                crate::store::SharedCellValue::Number(n) => {
                                    counted_rows = counted_rows.saturating_add(1);
                                    let nb = if n == 0.0 { 0u64 } else { n.to_bits() };
                                    num_counts
                                        .entry(nb)
                                        .and_modify(|e| e.1 = e.1.saturating_add(1))
                                        .or_insert((n, 1));
                                }
                                crate::store::SharedCellValue::Value(v) => {
                                    record_value!(v, 1);
                                }
                            },
                        }
                    });
                }
            }
        }
        for &(mr1, mr2, mc1, ref anchor_val, _) in &self.merged_overrides {
            let slave_count = if mc1 == self.col {
                mr2.saturating_sub(mr1)
            } else {
                mr2.saturating_sub(mr1).saturating_add(1)
            };
            if slave_count > 0 {
                record_value!(anchor_val, slave_count);
            }
        }
        let total_rows = self.last.saturating_sub(self.header);
        if counted_rows < total_rows {
            empty_count = empty_count.saturating_add(total_rows - counted_rows);
        }
        let seen_empty = empty_count > 0;
        if !keep() { return None; }

        for (_, (s_ref, cnt)) in ptr_counts {
            text_counts
                .entry(s_ref)
                .and_modify(|c| *c = c.saturating_add(cnt))
                .or_insert(cnt);
        }
        if true_count > 0 {
            text_counts
                .entry("TRUE")
                .and_modify(|c| *c = c.saturating_add(true_count))
                .or_insert(true_count);
        }
        if false_count > 0 {
            text_counts
                .entry("FALSE")
                .and_modify(|c| *c = c.saturating_add(false_count))
                .or_insert(false_count);
        }
        for (e, cnt) in err_counts {
            text_counts
                .entry(e)
                .and_modify(|c| *c = c.saturating_add(cnt))
                .or_insert(cnt);
        }

        // Partition distinct strings into:
        // 1. "" (if seen_empty) -> always first
        // 2. Numeric strings (parse_fast_f64 == Some) -> sorted by f64::total_cmp then string
        // 3. Non-empty non-numeric strings -> sorted by byte order
        let mut num_owned_items: Vec<(f64, String, u32)> = Vec::with_capacity(num_counts.len());
        let mut num_text_items: Vec<(f64, &str, u32)> = Vec::new();
        let mut txt_items: Vec<(&str, u32)> = Vec::new();
        let mut extra_txt: Vec<(String, u32)> = Vec::new();
        let mut any_nonempty = false;
        let mut all_trim_numeric = true;

        if !num_counts.is_empty() {
            let mut seen_num_idx: FxHashMap<String, usize> =
                FxHashMap::with_capacity_and_hasher(num_counts.len(), Default::default());
            let mut nonfinite_num_count = 0u32;
            for (_, (n, cnt)) in num_counts {
                let s = crate::model::format_number(n);
                if let Some(tc) = text_counts.get_mut(s.as_str()) {
                    *tc = tc.saturating_add(cnt);
                    continue;
                }
                if let Some(&idx) = seen_num_idx.get(&s) {
                    num_owned_items[idx].2 = num_owned_items[idx].2.saturating_add(cnt);
                    continue;
                }
                any_nonempty = true;
                if let Some(parsed) = parse_fast_f64(&s) {
                    let idx = num_owned_items.len();
                    seen_num_idx.insert(s.clone(), idx);
                    num_owned_items.push((parsed, s, cnt));
                } else {
                    all_trim_numeric = false;
                    nonfinite_num_count = nonfinite_num_count.saturating_add(cnt);
                }
            }
            if nonfinite_num_count > 0 {
                if let Some(tc) = text_counts.get_mut("#NUM!") {
                    *tc = tc.saturating_add(nonfinite_num_count);
                } else {
                    extra_txt.push(("#NUM!".to_string(), nonfinite_num_count));
                }
            }
        }

        if let Some((&first_s, _)) = text_counts.iter().next() {
            if parse_fast_f64(first_s).is_some() {
                num_text_items.reserve(text_counts.len());
            } else {
                txt_items.reserve(text_counts.len());
            }
        }
        for (s, cnt) in text_counts {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                any_nonempty = true;
            }
            if let Some(x) = parse_fast_f64(s) {
                num_text_items.push((x, s, cnt));
            } else {
                if all_trim_numeric && !trimmed.is_empty() && parse_fast_f64(trimmed).is_none() {
                    all_trim_numeric = false;
                }
                txt_items.push((s, cnt));
            }
        }
        let numeric = any_nonempty && all_trim_numeric;

        if !keep() { return None; }

        let total_num = num_owned_items.len() + num_text_items.len();
        let total_out = usize::from(seen_empty) + total_num + txt_items.len() + extra_txt.len();
        let mut out = Vec::with_capacity(total_out);
        if seen_empty {
            out.push((String::new(), empty_count));
        }

        if num_owned_items.is_empty() && !num_text_items.is_empty() {
            // Pure borrowed numeric text strings (e.g. 65k numeric IDs): zero String allocs before sort!
            if num_text_items.len() > 8_192 {
                let mut idx: Vec<(u64, u32)> = num_text_items
                    .iter()
                    .enumerate()
                    .map(|(i, (x, _, _))| (x.to_bits(), i as u32))
                    .collect();
                let nref = num_text_items.as_slice();
                parallel_stable_sort(&mut idx, &|a, b| {
                    f64::from_bits(a.0)
                        .total_cmp(&f64::from_bits(b.0))
                        .then_with(|| nref[a.1 as usize].1.cmp(nref[b.1 as usize].1))
                });
                for (_, i) in idx {
                    let (_, s, cnt) = num_text_items[i as usize];
                    out.push((s.to_string(), cnt));
                }
            } else {
                num_text_items
                    .sort_unstable_by(|(an, a, _), (bn, b, _)| an.total_cmp(bn).then_with(|| a.cmp(b)));
                for (_, s, cnt) in num_text_items {
                    out.push((s.to_string(), cnt));
                }
            }
        } else if total_num > 0 {
            num_owned_items.reserve(num_text_items.len());
            for (x, s, cnt) in num_text_items {
                num_owned_items.push((x, s.to_string(), cnt));
            }
            if num_owned_items.len() > 8_192 {
                let mut idx: Vec<(u64, u32)> = num_owned_items
                    .iter()
                    .enumerate()
                    .map(|(i, (x, _, _))| (x.to_bits(), i as u32))
                    .collect();
                let nref = num_owned_items.as_slice();
                parallel_stable_sort(&mut idx, &|a, b| {
                    f64::from_bits(a.0)
                        .total_cmp(&f64::from_bits(b.0))
                        .then_with(|| nref[a.1 as usize].1.cmp(&nref[b.1 as usize].1))
                });
                let mut slots: Vec<Option<(String, u32)>> = num_owned_items
                    .into_iter()
                    .map(|(_, s, cnt)| Some((s, cnt)))
                    .collect();
                for (_, i) in idx {
                    out.push(slots[i as usize].take().unwrap());
                }
            } else {
                num_owned_items
                    .sort_unstable_by(|(an, a, _), (bn, b, _)| an.total_cmp(bn).then_with(|| a.cmp(b)));
                for (_, s, cnt) in num_owned_items {
                    out.push((s, cnt));
                }
            }
        }

        if !extra_txt.is_empty() {
            let mut all_txt: Vec<(String, u32)> =
                Vec::with_capacity(txt_items.len() + extra_txt.len());
            all_txt.extend(txt_items.into_iter().map(|(s, c)| (s.to_string(), c)));
            all_txt.extend(extra_txt);
            all_txt.sort_unstable_by(|a, b| a.0.cmp(&b.0));
            out.extend(all_txt);
        } else if txt_items.len() > 8_192 {
            let mut idx: Vec<(u64, u32)> = txt_items
                .iter()
                .enumerate()
                .map(|(i, (s, _))| (prefix_u64(s.as_bytes()), i as u32))
                .collect();
            let tref = txt_items.as_slice();
            parallel_stable_sort(&mut idx, &|a, b| {
                a.0.cmp(&b.0)
                    .then_with(|| tref[a.1 as usize].0.cmp(tref[b.1 as usize].0))
            });
            for (_, i) in idx {
                let (s, cnt) = txt_items[i as usize];
                out.push((s.to_string(), cnt));
            }
        } else if !txt_items.is_empty() {
            txt_items.sort_unstable_by(|a, b| a.0.cmp(b.0));
            for (s, cnt) in txt_items {
                out.push((s.to_string(), cnt));
            }
        }

        group_filter_choices(
            out.iter_mut().map(|(key, count)| (key.as_str(), count)),
            &keep,
        )?;
        out.retain(|(_, count)| *count != 0);
        keep().then_some((out, numeric))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Cell;

    fn sheet() -> Sheet {
        let mut s = Sheet::new("T");
        let rows = [
            ("张三", 30.0),
            ("李四", 10.0),
            ("王五", 20.0),
            ("赵六", 0.0),
        ];
        for (i, (n, v)) in rows.iter().enumerate() {
            let r = (i + 1) as u32;
            s.set(r, 0, Cell { value: Value::Text((*n).into()), formula: None });
            s.set(r, 1, Cell { value: Value::Number(*v), formula: None });
        }
        s.set(0, 0, Cell { value: Value::Text("姓名".into()), formula: None });
        s.set(0, 1, Cell { value: Value::Text("分数".into()), formula: None });
        s
    }

    #[test]
    fn criteria_filter_by_text_and_number() {
        let s = sheet();
        let mut f = Filter::new(0, 0, 4, 1);
        f.criteria.insert(0, Criterion::new(CmpOp::Contains, "张"));
        let hid = f.hidden_rows(&s);
        assert_eq!(hid.len(), 3, "只有张三含「张」");

        let mut f2 = Filter::new(0, 0, 4, 1);
        f2.criteria.insert(1, Criterion::new(CmpOp::Gt, "15"));
        let hid2 = f2.hidden_rows(&s);
        // 分数 30/10/20/0 → 大于 15 只有 30、20
        assert_eq!(hid2.len(), 2);

        let mut f3 = Filter::new(0, 0, 4, 1);
        f3.criteria.insert(1, Criterion::between("5", "25"));
        assert_eq!(f3.hidden_rows(&s).len(), 2, "10、20 落在 5..25");

        let mut f4 = Filter::new(0, 0, 4, 1);
        f4.criteria.insert(0, Criterion::new(CmpOp::Begins, "李"));
        assert_eq!(f4.hidden_rows(&s).len(), 3);
    }

    #[test]
    fn integer_text_filter_keeps_distinct_ids_through_xls_and_xlsx() {
        let dir = tempfile::tempdir().unwrap();
        for id in ["340282366920938463463374607431768211455", "340282366920938463463374607431768211457"] {
            assert!(filter_operand_number(CmpOp::Eq, id).is_none());
        }
        assert_eq!(filter_operand_number(CmpOp::Eq, "340282366920938463463374607431768211456"), Some(2.0f64.powi(128)));
        let ids = [
            "9007199254740992", "9007199254740993",
            "-9007199254740992", "-9007199254740993",
            "6225880123456789000", "6225880123456789001",
            "18446744073709551616", "18446744073709551617",
        ];
        for ext in ["xls", "xlsx"] {
            let mut wb = crate::Workbook::new_blank();
            for (index, &target) in ids.iter().enumerate() {
                for (k, op) in [CmpOp::Eq, CmpOp::Ne].into_iter().enumerate() {
                    let tab = 2 * index + k;
                    if tab > 0 {
                        wb.sheets.push(Sheet::new(format!("ID{tab}")));
                    }
                    let sh = wb.sheet_mut(tab);
                    let rule = Criterion::new(op, target);
                    let compiled = CompiledCriterion::new(&rule);
                    let parsed = target.parse::<f64>().unwrap();
                    let expected = (op == CmpOp::Eq) == (target == format!("{parsed:.0}"));
                    assert_eq!(compiled.matches_value(&Value::Number(parsed)), expected);
                    let pivot = crate::pivot_field_filter::PivotPredicate { rule: rule.clone(), inverted: false };
                    assert_eq!(pivot.matches_number(parsed), expected);
                    sh.set(0, 0, Cell { value: Value::text("ID"), formula: None });
                    for (r, &id) in (1..).zip(&ids) {
                        let expected = (op == CmpOp::Eq) == (id == target);
                        assert_eq!(rule.matches(id), expected, "{id} {op:?} {target}");
                        assert_eq!(compiled.matches_value(&Value::text(id)), expected);
                        sh.set(r, 0, Cell { value: Value::text(id), formula: None });
                    }
                    let mut filter = Filter::new(0, 0, ids.len() as u32, 0);
                    filter.criteria.insert(0, rule);
                    sh.filter = Some(filter);
                    sh.filter_dirty = true;
                }
            }
            for pass in 1..=2 {
                let path = dir.path().join(format!("ids-{pass}.{ext}"));
                crate::xlsx::save_atomic(&path, &wb).unwrap();
                wb = crate::xlsx::load(&path).unwrap();
                assert_eq!(wb.sheets.len(), 2 * ids.len());
                for (tab, sh) in wb.sheets.iter_mut().enumerate() {
                    let filter = sh.filter.as_ref().unwrap();
                    let op = if tab % 2 == 0 { CmpOp::Eq } else { CmpOp::Ne };
                    assert_eq!(filter.criteria.get(&0), Some(&Criterion::new(op, ids[tab / 2])));
                    let hidden = filter.hidden_rows(sh);
                    for (r, &id) in (1..).zip(&ids) {
                        assert_eq!(sh.value(r, 0), Value::text(id));
                        assert_eq!(hidden.contains(&r), (tab % 2 == 0) != (id == ids[tab / 2]),
                            "{ext} pass {pass} tab {tab} target {} id {id}", ids[tab / 2]);
                    }
                    sh.filter_dirty = true;
                }
            }
        }
    }

    #[test]
    fn numeric_filter_distinguishes_adjacent_ids_amounts_and_roundoff() {
        for (target, candidate, equal) in [
            ("1000000000000", 1_000_000_000_000.0, true),
            ("1000000000000", 1_000_000_000_001.0, false),
            ("-1000000000000", -1_000_000_000_001.0, false),
            ("9007199254740991", 9_007_199_254_740_992.0, false),
            ("1000000000000", 1_000_000_000_000.01, false),
            ("40000000000000", 40_000_000_000_000.01, false),
            ("-40000000000000", -40_000_000_000_000.01, false),
            ("10000.30", 10_000.1 + 0.2, true),
            ("-10000.30", -10_000.1 - 0.2, true),
            ("10000.20", 10_000.0 + 0.05 + 0.05 + 0.05 + 0.05, true),
            ("-10000.20", -10_000.0 - 0.05 - 0.05 - 0.05 - 0.05, true),
            ("10000.30", 10_000.3 + 1e-10, false),
            ("10000.30", 10_000.31, false),
            ("0.3", 0.1 + 0.2, true),
            ("1", 1.0 + 1e-13, true),
            ("1", 1.0 + 1e-10, false),
            ("0", -0.0, true),
        ] {
            for (op, expected) in [(CmpOp::Eq, equal), (CmpOp::Ne, !equal)] {
                let rule = Criterion::new(op, target);
                let compiled = CompiledCriterion::new(&rule);
                let text = candidate.to_string();
                assert_eq!(rule.matches(&text), expected, "{text} {op:?} {target}");
                assert_eq!(compiled.matches_str(&text), expected);
                assert_eq!(compiled.matches_f64(candidate), expected);
                let pivot = crate::pivot_field_filter::PivotPredicate { rule, inverted: false };
                assert_eq!(pivot.matches_number(candidate), expected);
            }
        }
    }

    #[test]
    fn criterion_xml_operator_roundtrip() {
        for op in [
            CmpOp::Eq,
            CmpOp::Ne,
            CmpOp::Gt,
            CmpOp::Ge,
            CmpOp::Lt,
            CmpOp::Le,
            CmpOp::Between,
            CmpOp::Contains,
            CmpOp::NotContains,
            CmpOp::Begins,
            CmpOp::Ends,
        ] {
            assert_eq!(CmpOp::from_xml(op.xml_operator()), Some(op), "{op:?}");
        }
    }

    #[test]
    fn sorts_ascending_and_descending() {
        let mut s = sheet();
        sort_range(&mut s, 1, 0, 4, 1, 1, true).unwrap();
        let names: Vec<String> = (1..=4)
            .map(|r| s.get(r, 0).map(|c| c.value.display()).unwrap_or_default())
            .collect();
        assert_eq!(names, vec!["赵六", "李四", "王五", "张三"], "按分数升序");
        sort_range(&mut s, 1, 0, 4, 1, 1, false).unwrap();
        let names: Vec<String> = (1..=4)
            .map(|r| s.get(r, 0).map(|c| c.value.display()).unwrap_or_default())
            .collect();
        assert_eq!(names, vec!["张三", "王五", "李四", "赵六"], "降序");
    }

    #[test]
    fn blanks_go_last() {
        let mut s = sheet();
        s.remove(3, 1); // 王五那行分数留空（第 3 行是王五）
        sort_range(&mut s, 1, 0, 4, 1, 1, true).unwrap();
        let last = s.get(4, 0).map(|c| c.value.display()).unwrap_or_default();
        assert_eq!(last, "王五", "空格应排到最后，不受升降序影响");
    }

    #[test]
    fn styles_move_with_rows() {
        let mut s = sheet();
        let mut st = crate::style::CellStyle::default();
        st.bold = true;
        let id = {
            let mut t = crate::style::StyleTable::new();
            t.intern(st)
        };
        // 给王五（第 3 行，20 分）加样式
        s.set_style_loaded(3, 0, id);
        sort_range(&mut s, 1, 0, 4, 1, 1, true).unwrap();
        // 排序后找到王五所在行，样式应跟着它
        let mut found = None;
        for r in 1..=4 {
            if s.get(r, 0).map(|c| c.value.display()) == Some("王五".to_string()) {
                found = Some(r);
            }
        }
        let r = found.expect("王五应在表内");
        assert_eq!(s.style_of(r, 0), id, "样式应跟着王五走");
    }

    #[test]
    fn rejects_merged_range() {
        let mut s = sheet();
        s.merge_range(1, 0, 2, 0);
        assert!(sort_range(&mut s, 1, 0, 4, 1, 1, true).is_err());
    }

    #[test]
    fn filter_hides_non_matching_rows() {
        let s = sheet();
        let mut f = Filter::new(0, 0, 4, 1);
        let mut allow = HashSet::new();
        allow.insert("张三".to_string());
        allow.insert("王五".to_string());
        f.allows.insert(0, allow);
        let hidden = f.hidden_rows(&s);
        assert!(hidden.contains(&2), "李四应被隐藏");
        assert!(hidden.contains(&4), "赵六应被隐藏");
        assert!(!hidden.contains(&1), "张三应保留");
        assert!(!hidden.contains(&0), "表头不参与");
    }

    #[test]
    fn region_expands_to_contiguous_block() {
        let s = sheet();
        // 从中间任意一格出发应拿到 A1:B5（0 基：(0,0)-(4,1)）
        assert_eq!(current_region(&s, 2, 1), (0, 0, 4, 1));
        assert_eq!(current_region(&s, 0, 0), (0, 0, 4, 1));
        // 远处空格自成一块
        let (r1, c1, r2, c2) = current_region(&s, 20, 5);
        assert_eq!((r1, c1, r2, c2), (20, 5, 20, 5));
    }

    #[test]
    fn sparse_filter_preserves_blank_criteria_and_one_trailing_row() {
        let mut sh = Sheet::new("Sparse");
        let cell = |s: &str| Cell { value: Value::Text(s.into()), formula: None };
        sh.set(0, 0, cell("Header"));
        sh.set(17, 0, cell("drop"));
        sh.set(9000, 0, cell("keep"));
        sh.set(9000, 1, cell("no"));
        let mut f = Filter::new(0, 0, 1_048_575, 1);
        f.allows.insert(0, ["".into(), "keep".into()].into_iter().collect());
        assert_eq!(f.hidden_rows(&sh), [17].into_iter().collect());
        f.allows.insert(1, ["".into()].into_iter().collect());
        assert_eq!(f.hidden_rows(&sh), [17,9000].into_iter().collect());
        f.allows.insert(0, ["keep".into()].into_iter().collect());
        assert_eq!(f.hidden_rows(&sh), (1..=9001).collect());
        f.allows.remove(&1);
        let hidden = f.hidden_rows(&sh);
        assert_eq!(hidden.len(), 9000);
        assert!(hidden.contains(&9001) && !hidden.contains(&9000));
    }

    #[test]
    fn unique_values_sorted() {
        let s = sheet();
        let u = unique_values(&s, (0, 0, 4, 1), 0);
        assert_eq!(u, vec!["张三", "李四", "王五", "赵六"]);
    }
    #[test]
    fn sort_region_by_row_reorders_columns_and_keeps_header_col() {
        let mut s = Sheet::new("S");
        // A 列是行标题（文本），B..D 是数据
        let rows = [
            ("一月", 30.0, 10.0, 20.0),
            ("二月", 5.0, 40.0, 15.0),
            ("三月", 12.0, 7.0, 25.0),
        ];
        for (i, (label, a, b, c)) in rows.iter().enumerate() {
            let r = i as u32;
            s.set(r, 0, crate::model::Cell { value: Value::Text((*label).into()), formula: None });
            s.set(r, 1, crate::model::Cell { value: Value::Number(*a), formula: None });
            s.set(r, 2, crate::model::Cell { value: Value::Number(*b), formula: None });
            s.set(r, 3, crate::model::Cell { value: Value::Number(*c), formula: None });
        }
        // 以第 3 行（r=2，值 12 / 7 / 25）为关键字升序 → 列顺序应收成 7,12,25
        sort_region_by_row(&mut s, (0, 0, 2, 3), 2, true).unwrap();
        let row2: Vec<String> = (0..4).map(|c| s.get(2, c).map(|x| x.value.display()).unwrap_or_default()).collect();
        assert_eq!(row2, vec!["三月", "7", "12", "25"], "标题列不动，数据列按第 3 行升序");
        let row0: Vec<String> = (1..4).map(|c| s.get(0, c).map(|x| x.value.display()).unwrap_or_default()).collect();
        assert_eq!(row0, vec!["10", "30", "20"], "整列跟着移动");
    }

    #[test]
    fn sort_region_by_row_rejects_key_row_outside() {
        let mut s = Sheet::new("S");
        s.set(0, 0, crate::model::Cell { value: Value::Number(1.0), formula: None });
        s.set(0, 1, crate::model::Cell { value: Value::Number(2.0), formula: None });
        assert!(sort_region_by_row(&mut s, (0, 0, 0, 1), 5, true).is_err());
    }

    #[test]
    fn wave5_choices_while_short_circuits_dict_text_and_number_bits_with_blanks() {
        let mut s = Sheet::new("Choices");
        s.set(0, 0, crate::model::Cell { value: Value::Text("状态".into()), formula: None });
        s.set(0, 1, crate::model::Cell { value: Value::Text("金额".into()), formula: None });
        let items: [std::sync::Arc<str>; 3] = ["已完成".into(), "处理中".into(), "待审核".into()];
        for r in 1..=600u32 {
            if r != 300 {
                s.set(
                    r,
                    0,
                    crate::model::Cell {
                        value: Value::text(items[(r as usize) % 3].clone()),
                        formula: None,
                    },
                );
            }
            let n = if r % 2 == 0 { -0.0 } else { 12.5 };
            s.set(r, 1, crate::model::Cell { value: Value::Number(n), formula: None });
        }
        let (text_choices, text_numeric) = FilterColumn::new(&s, (0, 0, 600, 1), 0).choices();
        assert!(!text_numeric);
        assert!(text_choices.iter().any(String::is_empty), "row 300 blank must insert empty choice");
        assert_eq!(text_choices.len(), 4);

        let (num_choices, num_numeric) = FilterColumn::new(&s, (0, 0, 600, 1), 1).choices();
        assert!(num_numeric);
        assert_eq!(num_choices, vec!["0".to_string(), "12.5".to_string()]);

        // Column 2: 100% populated by unevaluated formulas (`formula: Some`, cached `Value::Empty`)
        // must still include `""` in `choices()`.
        s.set(0, 2, crate::model::Cell { value: Value::Text("待算".into()), formula: None });
        for r in 1..=600u32 {
            s.set(
                r,
                2,
                crate::model::Cell {
                    value: Value::Empty,
                    formula: Some("=B2".into()),
                },
            );
        }
        let (empty_f_choices, empty_f_numeric) = FilterColumn::new(&s, (0, 0, 600, 2), 2).choices();
        assert!(!empty_f_numeric);
        assert_eq!(empty_f_choices, vec![String::new()]);
    }

    #[test]
    fn infer_autofilter_skips_banner_and_grouped_superheader_rows_from_e2() {
        let txt = |s: &str| crate::model::Cell {
            value: Value::Text(s.into()),
            formula: None,
        };
        let num = |n: f64| crate::model::Cell {
            value: Value::Number(n),
            formula: None,
        };
        let fill_headers_and_data = |sh: &mut Sheet, header_row: u32, cols: usize| {
            let headers = [
                "姓名", "考勤组", "部门", "组织架构", "性别", "职务", "人员类型", "员工状态",
                "合同公司", "工号", "入职日期", "离职日期",
            ];
            for (c, &h) in headers.iter().take(cols).enumerate() {
                sh.set(header_row, c as u32, txt(h));
            }
            for r in (header_row + 1)..=(header_row + 4) {
                sh.set(r, 0, txt("张三"));
                sh.set(r, 1, txt("设计组"));
                sh.set(r, 2, txt("设计部"));
                sh.set(r, 3, txt("卡是纺科技"));
                sh.set(r, 4, txt("女"));
                sh.set(r, 5, txt("花型设计师"));
                if cols > 6 {
                    sh.set(r, 6, txt("正式"));
                }
                if cols > 7 {
                    sh.set(r, 7, txt("在职"));
                }
                if cols > 8 {
                    sh.set(r, 8, txt("响飞"));
                }
                if cols > 9 {
                    sh.set(r, 9, txt("-"));
                }
                if cols > 10 {
                    sh.set(r, 10, txt("2026-11-02"));
                }
                if cols > 11 {
                    sh.set(r, 11, txt("-"));
                }
            }
        };

        // 1. 整行合并大标题横幅（A1:I1 合并）+ 第 2 行列头：在 E2 或数据格 E4 点筛选都应落在第 2 行
        let mut s_banner = Sheet::new("Banner");
        s_banner.set(0, 0, txt("日统计_20261101_20261130"));
        s_banner.merge_range(0, 0, 0, 8);
        fill_headers_and_data(&mut s_banner, 1, 9);
        assert_eq!(infer_autofilter_range(&s_banner, (1, 4), (1, 4)), Some((1, 0, 5, 8)));
        assert_eq!(infer_autofilter_range(&s_banner, (3, 4), (3, 4)), Some((1, 0, 5, 8)));

        // 2. 钉钉式二级分组表头（A1:A2 纵向合并 + C1:I1 水平合并「基本信息」+ J1:L1「考勤统计」）
        let mut s_grouped = Sheet::new("DingTalk");
        fill_headers_and_data(&mut s_grouped, 1, 12);
        s_grouped.set(0, 0, txt("姓名"));
        s_grouped.set(1, 0, crate::model::Cell::default());
        s_grouped.merge_range(0, 0, 1, 0);
        s_grouped.set(0, 1, txt("考勤组"));
        s_grouped.set(1, 1, crate::model::Cell::default());
        s_grouped.merge_range(0, 1, 1, 1);
        s_grouped.set(0, 2, txt("基本信息"));
        s_grouped.merge_range(0, 2, 0, 8);
        s_grouped.set(0, 9, txt("考勤统计"));
        s_grouped.merge_range(0, 9, 0, 11);
        assert_eq!(infer_autofilter_range(&s_grouped, (1, 4), (1, 4)), Some((1, 0, 5, 11)));
        assert_eq!(infer_autofilter_range(&s_grouped, (3, 4), (3, 4)), Some((1, 0, 5, 11)));
        // 点击纵向合并列头 A1:A2（「姓名」）同样落在第 2 行
        assert_eq!(infer_autofilter_range(&s_grouped, (0, 0), (1, 0)), Some((1, 0, 5, 11)));

        // 3. 未合并的单格标题行（仅 A1 有标题，B1:I1 空白）
        let mut s_unmerged_title = Sheet::new("UnmergedTitle");
        s_unmerged_title.set(0, 0, txt("考勤统计总表"));
        fill_headers_and_data(&mut s_unmerged_title, 1, 9);
        assert_eq!(infer_autofilter_range(&s_unmerged_title, (1, 4), (1, 4)), Some((1, 0, 5, 8)));

        // 4. 双层横幅 + 分组表头（第 1 行合并大标题，第 2 行合并分组头，第 3 行真实列头）
        let mut s_two_level = Sheet::new("TwoLevel");
        s_two_level.set(0, 0, txt("公司考勤日报"));
        s_two_level.merge_range(0, 0, 0, 8);
        s_two_level.set(1, 0, txt("组织信息"));
        s_two_level.merge_range(1, 0, 1, 4);
        s_two_level.set(1, 5, txt("任职信息"));
        s_two_level.merge_range(1, 5, 1, 8);
        fill_headers_and_data(&mut s_two_level, 2, 9);
        assert_eq!(infer_autofilter_range(&s_two_level, (2, 4), (2, 4)), Some((2, 0, 6, 8)));

        // 5. 未合并稀疏分组提示行（仅 A1、F1 有字，E1 为空）+ 第 2 行纯文本列头
        let mut s_sparse_meta = Sheet::new("SparseMeta");
        s_sparse_meta.set(0, 0, txt("基本信息"));
        s_sparse_meta.set(0, 5, txt("岗位信息"));
        fill_headers_and_data(&mut s_sparse_meta, 1, 9);
        assert_eq!(infer_autofilter_range(&s_sparse_meta, (1, 4), (1, 4)), Some((1, 0, 5, 8)));

        // 6. 显式多选：整行 2:2、单行局部 D2:I2、多行局部 D2:I4、整列 E:E 均须精确生效
        assert_eq!(
            infer_autofilter_range(&s_banner, (1, 0), (1, crate::sync::MAX_COLS - 1)),
            Some((1, 0, 5, 8))
        );
        assert_eq!(
            infer_autofilter_range(&s_banner, (1, 3), (1, 8)),
            Some((1, 3, 5, 8))
        );
        assert_eq!(
            infer_autofilter_range(&s_banner, (1, 3), (3, 8)),
            Some((1, 3, 3, 8))
        );
        assert_eq!(
            infer_autofilter_range(&s_unmerged_title, (0, 4), (crate::sync::MAX_ROWS - 1, 4)),
            Some((1, 4, 5, 4))
        );

        // 7. 普通首行表头（无横幅）：在任意数据格或表头格点筛选均应保持第 1 行
        let mut s_plain = Sheet::new("Plain");
        fill_headers_and_data(&mut s_plain, 0, 6);
        assert_eq!(infer_autofilter_range(&s_plain, (0, 0), (0, 0)), Some((0, 0, 4, 5)));
        assert_eq!(infer_autofilter_range(&s_plain, (1, 4), (1, 4)), Some((0, 0, 4, 5)));
        assert_eq!(infer_autofilter_range(&s_plain, (3, 4), (3, 4)), Some((0, 0, 4, 5)));

        // 8. 正常带局部合并的第 1 行表头 + 第 2 行即数值数据（样式相同）：不得误跳过第 1 行
        let mut s_data_row2 = Sheet::new("DataRow2");
        s_data_row2.set(0, 0, txt("金额"));
        s_data_row2.merge_range(0, 0, 0, 1);
        s_data_row2.set(0, 2, txt("日期"));
        for r in 1..=4u32 {
            s_data_row2.set(r, 0, num(f64::from(r) * 100.0));
            s_data_row2.set(r, 1, txt("CNY"));
            s_data_row2.set(r, 2, num(46000.0 + f64::from(r)));
        }
        assert_eq!(infer_autofilter_range(&s_data_row2, (0, 0), (0, 0)), Some((0, 0, 4, 2)));
        assert_eq!(infer_autofilter_range(&s_data_row2, (1, 0), (1, 0)), Some((0, 0, 4, 2)));
        assert_eq!(infer_autofilter_range(&s_data_row2, (1, 1), (1, 1)), Some((0, 0, 4, 2)));
        assert_eq!(infer_autofilter_range(&s_data_row2, (3, 2), (3, 2)), Some((0, 0, 4, 2)));

        // 9. 仅带底色样式/空白字符的空合并横幅行 + 第 2 行列头
        let mut s_styled_blank_banner = Sheet::new("StyledBlankBanner");
        s_styled_blank_banner.set(0, 0, txt("   "));
        s_styled_blank_banner.set_style(0, 0, 1);
        s_styled_blank_banner.merge_range(0, 0, 0, 8);
        fill_headers_and_data(&mut s_styled_blank_banner, 1, 9);
        assert_eq!(
            infer_autofilter_range(&s_styled_blank_banner, (1, 4), (1, 4)),
            Some((1, 0, 5, 8))
        );
    }

    #[test]
    fn whole_column_autofilter_and_sort_on_dingtalk_double_merged_header() {
        let txt = |s: &str| crate::model::Cell {
            value: Value::Text(s.into()),
            formula: None,
        };
        let mut sh = Sheet::new("Sheet1");
        // 复现真实钉钉月度汇总表结构：
        // - 第 1 行：A1:A2 纵向合并「姓名」、B1:L1 横向合并「基本信息」、M1「考勤组信息」、N1:P1「出勤统计」
        // - 且非锚点从格 C1..=L1、O1..=P1 显式写入空字符串 `""`（与 xlsx sharedStrings[2]="" 一致）
        // - 第 2 行：B2..=P2 明细列头（K2 = 入职日期），全表纯文本且表头样式 1 != 数据样式 2
        sh.set(0, 0, txt("姓名"));
        sh.set_style_loaded(0, 0, 1);
        sh.set_style_loaded(1, 0, 1);
        sh.merge_range(0, 0, 1, 0);

        sh.set(0, 1, txt("基本信息"));
        for c in 2..=11u32 {
            sh.set(0, c, txt(""));
        }
        for c in 1..=11u32 {
            sh.set_style_loaded(0, c, 1);
        }
        sh.merge_range(0, 1, 0, 11);

        sh.set(0, 12, txt("考勤组信息"));
        sh.set_style_loaded(0, 12, 1);

        sh.set(0, 13, txt("出勤统计"));
        sh.set(0, 14, txt(""));
        sh.set(0, 15, txt(""));
        for c in 13..=15u32 {
            sh.set_style_loaded(0, c, 1);
        }
        sh.merge_range(0, 13, 0, 15);

        let headers = [
            (1, "工号"), (2, "部门"), (3, "组织架构"), (4, "性别"), (5, "职务"),
            (6, "人员类型"), (7, "员工状态"), (8, "合同公司"), (9, "工作地点"),
            (10, "入职日期"), (11, "离职日期"), (12, "考勤组"),
            (13, "应出勤天数"), (14, "应出勤时长"), (15, "工作日出勤天数"),
        ];
        for (c, h) in headers {
            sh.set(1, c, txt(h));
            sh.set_style_loaded(1, c, 1);
        }

        let rows_data = [
            ("杨帆", "2024-09-09", "21"),
            ("Mike", "-", "5"),
            ("张小雷", "2010-01-01", "5"),
            ("刘艺晖", "2025-02-06", "21"),
            ("Isaac", "2026-11-05", "18"),
        ];
        for (idx, (name, hire, days)) in rows_data.iter().enumerate() {
            let r = 2 + idx as u32;
            sh.set(r, 0, txt(name));
            for c in 1..=15u32 {
                let v = match c {
                    10 => *hire,
                    13 => *days,
                    _ => "-",
                };
                sh.set(r, c, txt(v));
                sh.set_style_loaded(r, c, 2);
            }
            sh.set_style_loaded(r, 0, 2);
        }

        let max_r = crate::sync::MAX_ROWS - 1;
        let max_c = crate::sync::MAX_COLS - 1;

        // 1. 整列筛选（含 K:K、B:B、A:A、B:L 与全选）均应跳过第 1 行分组表头并落在第 2 行
        assert_eq!(infer_autofilter_range(&sh, (0, 10), (max_r, 10)), Some((1, 10, 6, 10)));
        assert_eq!(infer_autofilter_range(&sh, (0, 1), (max_r, 1)), Some((1, 1, 6, 1)));
        assert_eq!(infer_autofilter_range(&sh, (0, 0), (max_r, 0)), Some((1, 0, 6, 0)));
        assert_eq!(infer_autofilter_range(&sh, (0, 1), (max_r, 11)), Some((1, 1, 6, 11)));
        assert_eq!(infer_autofilter_range(&sh, (0, 0), (max_r, max_c)), Some((1, 0, 6, 15)));
        assert_eq!(infer_autofilter_range(&sh, (1, 10), (1, 10)), Some((1, 0, 6, 15)));

        // 2. 排序表头行数识别：整表/单列均跳过 2 行，第 2 行起跳 1 行，纯数据区跳 0 行
        assert_eq!(sort_header_rows(&sh, (0, 0, 6, 15)), 2);
        assert_eq!(sort_header_rows(&sh, (0, 10, 6, 10)), 2);
        assert_eq!(sort_header_rows(&sh, (1, 0, 6, 15)), 1);
        assert_eq!(sort_header_rows(&sh, (2, 0, 6, 15)), 0);

        // 3. 整表按 K 列升序排序：保住第 1–2 行合并表头，第 3–7 行整行正确重排
        sort_region(&mut sh, (0, 0, 6, 15), 10, true).expect("应跳过顶部双行合并表头完成排序");
        assert_eq!(sh.value(0, 0), Value::Text("姓名".into()));
        assert_eq!(sh.value(0, 1), Value::Text("基本信息".into()));
        assert_eq!(sh.value(1, 10), Value::Text("入职日期".into()));
        let got_asc: Vec<(String, String)> = (2..=6u32)
            .map(|r| (sh.value(r, 0).display(), sh.value(r, 10).display()))
            .collect();
        assert_eq!(
            got_asc,
            vec![
                ("Mike".into(), "-".into()),
                ("张小雷".into(), "2010-01-01".into()),
                ("杨帆".into(), "2024-09-09".into()),
                ("刘艺晖".into(), "2025-02-06".into()),
                ("Isaac".into(), "2026-11-05".into()),
            ]
        );

        // 4. 多级排序（header=true）同样跳过双行合并表头并按 K 列降序排列
        let key_desc = crate::data_tools::SortKey::text(10, false);
        let changes = crate::data_tools::plan_sort_multi(&sh, 0, (0, 0, 6, 15), &[key_desc], true)
            .expect("多级排序勾选含标题时应跳过双行合并表头");
        changes.apply(&mut sh);
        assert_eq!(sh.value(1, 10), Value::Text("入职日期".into()));
        let got_desc: Vec<String> = (2..=6u32).map(|r| sh.value(r, 0).display()).collect();
        assert_eq!(got_desc, vec!["Isaac", "刘艺晖", "杨帆", "张小雷", "Mike"]);

        // 5. 若数据区内部出现合并单元格，排序仍须严格拒绝
        sh.merge_range(3, 1, 4, 1);
        assert!(sort_region(&mut sh, (0, 0, 6, 15), 10, true).is_err());

        // 6. 斑马纹无表头纯文本数据不得误判为含表头
        let mut zebra = Sheet::new("Zebra");
        for (r, s, sid) in [(0, "Cherry", 1), (1, "Apple", 2), (2, "Banana", 1)] {
            zebra.set(r, 0, txt(s));
            zebra.set_style_loaded(r, 0, sid);
        }
        assert_eq!(sort_header_rows(&zebra, (0, 0, 2, 0)), 0);
    }

    #[test]
    fn cascading_choices_dates_and_colors_include_visible_rows_beyond_200k() {
        let mut sheet = Sheet::new("Tail");
        let mut styles = crate::style::StyleTable::new();
        let sys = crate::model::DateSystem::D1900;
        let fill = Some([23, 41, 59]);
        let font = [61, 73, 89];
        let date = styles.intern(crate::style::CellStyle {
            format: "yyyy-mm-dd".into(), fill, color: font, ..Default::default()
        });
        let last = 200_004;
        let mut filter = Filter::new(0, 0, last, 1);
        filter.allows.insert(0, ["yes".to_owned()].into_iter().collect());
        for r in [1, last - 2, last - 1, last] {
            let state = if r == last - 2 { "no" } else { "yes" };
            sheet.set(r, 0, Cell { value: Value::Text(state.into()), formula: None });
            if r != last - 1 {
                sheet.set(r, 1, Cell { value: Value::Number(45_658.0), formula: None });
                sheet.set_style(r, 1, date);
            }
        }
        let (choices, _) = cascading_column_choices_with_counts(&sheet, &filter, 1, &styles, sys);
        assert_eq!(choices.len(), 2);
        assert_eq!(choices[0], (String::new(), String::new(), 1));
        assert_eq!(choices[1].2, 2);
        let meta = collect_column_dates_and_colors_for_filter(&sheet, &styles, sys, &filter, 1);
        assert_eq!(meta.date_counts[&(2025, 1, 1)], 2);
        assert_eq!(meta.blank_count, 1);
        let fi = meta.fill_colors.iter().position(|color| *color == fill).unwrap();
        let ti = meta.font_colors.iter().position(|color| *color == font).unwrap();
        assert_eq!(meta.fill_color_counts[fi], 2);
        assert_eq!(meta.font_color_counts[ti], 2);
    }

    #[test]
    fn cascading_and_column_choices_with_counts_cover_duplicates_blanks_mixed_types_and_dates() {
        use crate::formula::ErrKind;
        use crate::style::{CellStyle, StyleTable};

        let mut styles = StyleTable::new();
        let num_fmt = styles.intern(CellStyle {
            format: "#,##0.00".into(),
            fill: Some([230, 244, 234]),
            ..CellStyle::default()
        });
        let date_fmt = styles.intern(CellStyle {
            format: "yyyy-mm-dd".into(),
            color: [180, 40, 40],
            ..CellStyle::default()
        });

        // 1. 级联筛选计数：验证重复值、格式化展示、空白计数及按其他列级联过滤
        let mut sh = Sheet::new("CascadingCounts");
        let txt = |s: &str| Cell { value: Value::Text(s.into()), formula: None };
        let num = |n: f64| Cell { value: Value::Number(n), formula: None };
        sh.set(0, 0, txt("客户"));
        sh.set(0, 1, txt("金额"));
        sh.set(0, 2, txt("日期"));
        let rows: [(&str, Option<f64>, f64); 7] = [
            ("甲", Some(20_000.0), 45_658.0), // 2025-01-01
            ("甲", Some(20_000.0), 45_658.0), // 2025-01-01
            ("甲", Some(18_362.4), 45_659.0), // 2025-01-02
            ("甲", None, 45_689.0),           // 2025-02-01
            ("乙", Some(20_000.0), 45_658.0), // 2025-01-01
            ("乙", Some(30_000.0), 45_689.0), // 2025-02-01
            ("乙", None, 45_689.0),           // 2025-02-01
        ];
        for (i, (cust, amt, serial)) in rows.into_iter().enumerate() {
            let r = (i + 1) as u32;
            sh.set(r, 0, txt(cust));
            if let Some(v) = amt {
                sh.set(r, 1, num(v));
                sh.set_style(r, 1, num_fmt);
            }
            sh.set(r, 2, num(serial));
            sh.set_style(r, 2, date_fmt);
        }

        let mut f = Filter::new(0, 0, 7, 2);
        let (all_amt, numeric) = cascading_column_choices_with_counts(
            &sh,
            &f,
            1,
            &styles,
            crate::model::DateSystem::D1900,
        );
        assert!(numeric);
        assert_eq!(
            all_amt,
            vec![
                ("".into(), "".into(), 2),
                ("18,362.40".into(), "18,362.40".into(), 1),
                ("20,000.00".into(), "20,000.00".into(), 3),
                ("30,000.00".into(), "30,000.00".into(), 1),
            ]
        );
        assert_eq!(all_amt.iter().map(|x| x.2).sum::<u32>(), 7);

        // 客户列筛选为「甲」后，金额列和日期/颜色元数据都应只统计「甲」对应的 4 行
        f.allows.insert(0, ["甲".to_string()].into_iter().collect());
        let (cust_a_amt, _) = cascading_column_choices_with_counts(
            &sh,
            &f,
            1,
            &styles,
            crate::model::DateSystem::D1900,
        );
        assert_eq!(
            cust_a_amt,
            vec![
                ("".into(), "".into(), 1),
                ("18,362.40".into(), "18,362.40".into(), 1),
                ("20,000.00".into(), "20,000.00".into(), 2),
            ]
        );

        let meta_all = collect_column_dates_and_colors(
            &sh,
            &styles,
            crate::model::DateSystem::D1900,
            f.range,
            2,
        );
        assert_eq!(meta_all.date_counts.get(&(2025, 1, 1)), Some(&3));
        assert_eq!(meta_all.date_counts.get(&(2025, 1, 2)), Some(&1));
        assert_eq!(meta_all.date_counts.get(&(2025, 2, 1)), Some(&3));
        assert_eq!(meta_all.font_color_counts, vec![7]);

        let meta_casc = collect_column_dates_and_colors_for_filter(
            &sh,
            &styles,
            crate::model::DateSystem::D1900,
            &f,
            2,
        );
        assert_eq!(meta_casc.date_counts.get(&(2025, 1, 1)), Some(&2));
        assert_eq!(meta_casc.date_counts.get(&(2025, 1, 2)), Some(&1));
        assert_eq!(meta_casc.date_counts.get(&(2025, 2, 1)), Some(&1));
        assert_eq!(meta_casc.font_color_counts, vec![4]);

        let meta_amt = collect_column_dates_and_colors_for_filter(
            &sh,
            &styles,
            crate::model::DateSystem::D1900,
            &f,
            1,
        );
        let fill_map: HashMap<Option<[u8; 3]>, u32> = meta_amt
            .fill_colors
            .into_iter()
            .zip(meta_amt.fill_color_counts)
            .collect();
        assert_eq!(fill_map.get(&Some([230, 244, 234])), Some(&3));
        assert_eq!(fill_map.get(&None), Some(&1));

        // 2. FilterColumn::choices_with_counts：验证 DictText、-0.0/+0.0、同显示值混合类型合并与空白精确计数
        let mut big = Sheet::new("BigCounts");
        big.set(0, 0, txt("状态"));
        big.set(0, 1, txt("混合"));
        let shared: [std::sync::Arc<str>; 2] = ["正常".into(), "作废".into()];
        for r in 1..=300u32 {
            if r <= 200 {
                big.set(r, 0, Cell { value: Value::text(shared[0].clone()), formula: None });
            } else if r <= 280 {
                big.set(r, 0, Cell { value: Value::text(shared[1].clone()), formula: None });
            }
            // 281..=300 留空（20 行）
        }
        let (st_counts, st_num) = FilterColumn::new(&big, (0, 0, 300, 1), 0).choices_with_counts();
        assert!(!st_num);
        assert_eq!(
            st_counts,
            vec![
                ("".into(), 20),
                ("作废".into(), 80),
                ("正常".into(), 200),
            ]
        );

        // 混合列：数值 10 与文本 "10" 合并计数；-0.0 与 0.0 合并；TRUE 与 "TRUE" 合并；#NUM! 与 NaN 合并；空串/Empty/缺格合并
        big.set(1, 1, num(10.0));
        big.set(2, 1, txt("10"));
        big.set(3, 1, num(-0.0));
        big.set(4, 1, num(0.0));
        big.set(5, 1, Cell { value: Value::Bool(true), formula: None });
        big.set(6, 1, txt("TRUE"));
        big.set(7, 1, Cell { value: Value::Error(ErrKind::Num), formula: None });
        big.set(8, 1, num(f64::NAN));
        big.set(9, 1, txt(""));
        big.set(10, 1, Cell { value: Value::Empty, formula: Some("=Z1".into()) });
        // row 11, 12 缺失 -> 共 4 个空白（9, 10, 11, 12）
        let (mix_counts, mix_num) = FilterColumn::new(&big, (0, 1, 12, 1), 1).choices_with_counts();
        assert!(!mix_num);
        assert_eq!(
            mix_counts,
            vec![
                ("".into(), 4),
                ("0".into(), 2),
                ("10".into(), 2),
                ("#NUM!".into(), 2),
                ("TRUE".into(), 2),
            ]
        );
        assert_eq!(mix_counts.iter().map(|x| x.1).sum::<u32>(), 12);
    }

    #[test]
    fn vertical_merged_cells_inherit_anchor_for_filter_choices_counts_and_hidden_rows() {
        use crate::style::{CellStyle, StyleTable};

        let mut styles = StyleTable::new();
        let yellow_date = styles.intern(CellStyle {
            format: "yyyy-mm-dd".into(),
            fill: Some([255, 250, 200]),
            ..CellStyle::default()
        });

        let mut sh = Sheet::new("MergedFilter");
        let txt = |s: &str| Cell { value: Value::Text(s.into()), formula: None };
        let num = |n: f64| Cell { value: Value::Number(n), formula: None };
        // Row 10 (1-based row 11) is header
        sh.set(10, 0, txt("客户"));
        sh.set(10, 1, txt("单号"));
        sh.set(10, 2, txt("日期"));

        // Rows 11..=13 (A12:A14): vertical merge "Mohammed-冈比亚" (3 rows, slaves A13/A14 empty)
        sh.set(11, 0, txt("Mohammed-冈比亚"));
        sh.merge_range(11, 0, 13, 0);
        sh.set(11, 1, txt("ORD-1"));
        sh.set(12, 1, txt("ORD-2"));
        sh.set(13, 1, txt("ORD-3"));
        sh.set(11, 2, num(45_658.0)); // 2025-01-01 merged across 3 rows
        sh.set_style(11, 2, yellow_date);
        sh.merge_range(11, 2, 13, 2);

        // Rows 14..=17 (A15:A18): vertical merge "大客户B" (4 rows)
        sh.set(14, 0, txt("大客户B"));
        sh.merge_range(14, 0, 17, 0);
        for r in 14..=17u32 {
            sh.set(r, 1, txt(&format!("ORD-{r}")));
        }

        // Row 18 (A19): genuinely empty customer
        sh.set(18, 1, txt("ORD-EMPTY"));
        // Row 19 (A20): whitespace-only customer (" ")
        sh.set(19, 0, txt(" "));
        sh.set(19, 1, txt("ORD-SPACE"));

        let mut f = Filter::new(10, 0, 19, 2);

        // 1. 候选项与计数：合并从格归属锚点，绝不误计入空白
        let (casc, numeric) = cascading_column_choices_with_counts(
            &sh,
            &f,
            0,
            &styles,
            crate::model::DateSystem::D1900,
        );
        assert!(!numeric);
        assert_eq!(
            casc,
            vec![
                ("".into(), "".into(), 1),
                (" ".into(), " ".into(), 1),
                ("Mohammed-冈比亚".into(), "Mohammed-冈比亚".into(), 3),
                ("大客户B".into(), "大客户B".into(), 4),
            ]
        );
        let (fc_counts, _) = FilterColumn::new(&sh, f.range, 0).choices_with_counts();
        assert_eq!(
            fc_counts,
            vec![
                ("".into(), 1),
                (" ".into(), 1),
                ("Mohammed-冈比亚".into(), 3),
                ("大客户B".into(), 4),
            ]
        );

        // 2. 仅筛选「空白」：只保留真正空白的 row 18，合并从格 12/13/15/16/17 必须隐藏！
        f.allows.insert(0, ["".to_string()].into_iter().collect());
        let hid_blank = f.hidden_rows(&sh);
        assert!(!hid_blank.contains(&18), "真正空白行 18 应保留");
        for r in [11, 12, 13, 14, 15, 16, 17, 19] {
            assert!(hid_blank.contains(&r), "有值/合并从格行 {r} 不得出现在空白筛选结果中");
        }

        // 3. 仅筛选「Mohammed-冈比亚」：rows 11, 12, 13 整块保留不漏行！
        f.allows.insert(0, ["Mohammed-冈比亚".to_string()].into_iter().collect());
        let hid_m = f.hidden_rows(&sh);
        for r in [11, 12, 13] {
            assert!(!hid_m.contains(&r), "合并块行 {r} 应全部保留");
        }
        for r in 14..=19 {
            assert!(hid_m.contains(&r), "其他行 {r} 应隐藏");
        }

        // 4. 级联筛选：按单号仅保留合并从格所在行 12（ORD-2），客户列级联候选项仍识别为 Mohammed-冈比亚（计数 1）而非空白！
        f.allows.clear();
        f.allows.insert(1, ["ORD-2".to_string()].into_iter().collect());
        let (casc_slave, _) = cascading_column_choices_with_counts(
            &sh,
            &f,
            0,
            &styles,
            crate::model::DateSystem::D1900,
        );
        assert_eq!(
            casc_slave,
            vec![("Mohammed-冈比亚".into(), "Mohammed-冈比亚".into(), 1)]
        );

        // 5. 合并日期与颜色筛选：3 行合并的日期与底色计数为 3，按颜色筛选保留整块 3 行
        f.allows.clear();
        let meta = collect_column_dates_and_colors(
            &sh,
            &styles,
            crate::model::DateSystem::D1900,
            f.range,
            2,
        );
        assert_eq!(meta.date_counts.get(&(2025, 1, 1)), Some(&3));
        let fill_map: HashMap<Option<[u8; 3]>, u32> = meta
            .fill_colors
            .into_iter()
            .zip(meta.fill_color_counts)
            .collect();
        assert_eq!(fill_map.get(&Some([255, 250, 200])), Some(&3));

        f.color_filters
            .insert(2, ColorFilter::Fill(Some([255, 250, 200])));
        let hid_color = f.hidden_rows_with_styles(&sh, &styles, crate::model::DateSystem::D1900);
        for r in [11, 12, 13] {
            assert!(!hid_color.contains(&r));
        }
        for r in 14..=19 {
            assert!(hid_color.contains(&r));
        }
    }

    #[test]
    fn vertical_data_merge_autofilter_choices_cascading_and_header_merge_preservation() {
        let txt = |s: &str| Cell { value: Value::Text(s.into()), formula: None };
        let num = |n: f64| Cell { value: Value::Number(n), formula: None };
        let mut styles = crate::style::StyleTable::new();
        let yellow = [255u8, 255, 0];
        let blue = [180u8, 210, 255];
        let green = [190u8, 240, 190];
        let yellow_sid = styles.intern(crate::style::CellStyle { fill: Some(yellow), ..Default::default() });
        let blue_sid = styles.intern(crate::style::CellStyle { fill: Some(blue), ..Default::default() });
        let green_sid = styles.intern(crate::style::CellStyle { fill: Some(green), ..Default::default() });

        let mut sh = Sheet::new("MergedData");
        // Multi-row header (rows 0..=1): A1:A2 vertical header merge, B1:C1 grouped banner, row 1 = filter header
        sh.set(0, 0, txt("客户"));
        sh.merge_range(0, 0, 1, 0);
        sh.set(0, 1, txt("明细"));
        sh.merge_range(0, 1, 0, 2);
        sh.set(1, 1, txt("型号"));
        sh.set(1, 2, txt("金额"));

        // Data rows 2..=10:
        // - Rows 2..=5: Col A vertically merged "客户甲" (yellow fill)
        sh.set(2, 0, txt("客户甲"));
        sh.set_style(2, 0, yellow_sid);
        sh.merge_range(2, 0, 5, 0);
        // - Rows 6..=8: Col A vertically merged "客户乙" (blue fill)
        sh.set(6, 0, txt("客户乙"));
        sh.set_style(6, 0, blue_sid);
        sh.merge_range(6, 0, 8, 0);
        // - Row 9: unmerged "客户丙" (green fill)
        sh.set(9, 0, txt("客户丙"));
        sh.set_style(9, 0, green_sid);
        // - Row 10: unmerged blank in Col A

        for (i, r) in (2..=10u32).enumerate() {
            sh.set(r, 1, txt(&format!("M{}", i + 1)));
            sh.set(r, 2, num(((i + 1) * 10) as f64));
        }

        // 1. Header merge A1:A2 (mr1=0 <= header_row=1) must NOT be treated as a data merge.
        assert_eq!(filter_data_merge_anchor(&sh, 1, 1, 0), (1, 0));
        assert_eq!(filter_data_merge_anchor(&sh, 1, 4, 0), (2, 0));

        // 2. Filter Col A == "客户甲" keeps ALL merged detail rows 2..=5 and hides 6..=10 (header row 1 untouched).
        let mut f = Filter::new(1, 0, 10, 2);
        f.allows.insert(0, ["客户甲".to_string()].into_iter().collect());
        let hid = f.hidden_row_intervals(&sh);
        for r in 1..=5u32 {
            assert!(!hid.contains(&r), "row {r} must remain visible for merged 客户甲");
        }
        for r in 6..=10u32 {
            assert!(hid.contains(&r), "row {r} must be hidden");
        }

        // 3. Filter Col A == "" OR "客户丙" (`empty_ok == true`) must NOT treat slave rows 3..=5, 7..=8 as blank!
        let mut f_blanks = Filter::new(1, 0, 10, 2);
        f_blanks.allows.insert(0, ["".to_string(), "客户丙".to_string()].into_iter().collect());
        let hid_b = f_blanks.hidden_row_intervals(&sh);
        for r in 2..=8u32 {
            assert!(hid_b.contains(&r), "merged non-blank row {r} must be hidden when filtering blanks+客户丙");
        }
        assert!(!hid_b.contains(&9), "客户丙 row 9 visible");
        assert!(!hid_b.contains(&10), "true blank row 10 visible");

        // 4. Compound filter: Col A == "客户甲" AND Col C > 25 -> keeps only rows 4 (30) and 5 (40).
        let mut f_combo = Filter::new(1, 0, 10, 2);
        f_combo.allows.insert(0, ["客户甲".to_string()].into_iter().collect());
        f_combo.criteria.insert(2, Criterion::new(CmpOp::Gt, "25"));
        let hid_c = f_combo.hidden_row_intervals(&sh);
        assert!(hid_c.contains(&2) && hid_c.contains(&3));
        assert!(!hid_c.contains(&4) && !hid_c.contains(&5));
        for r in 6..=10u32 {
            assert!(hid_c.contains(&r));
        }

        // 5. Color filter on Col A = yellow fill keeps ALL merged rows 2..=5!
        let mut f_col = Filter::new(1, 0, 10, 2);
        f_col.set_col_colors(0, vec![ColorFilter::Fill(Some(yellow))]);
        let hid_col = f_col.hidden_row_intervals_with_styles(&sh, &styles, crate::model::DateSystem::D1900);
        for r in 2..=5u32 {
            assert!(!hid_col.contains(&r), "merged yellow row {r} must stay visible");
        }
        for r in 6..=10u32 {
            assert!(hid_col.contains(&r));
        }

        // 6. FilterColumn::choices on rows 2..=9 (no true blanks) must NOT emit a spurious empty choice.
        let (choices_no_blank, _) = FilterColumn::new(&sh, (1, 0, 9, 2), 0).choices();
        assert!(!choices_no_blank.iter().any(String::is_empty), "no spurious blank in {choices_no_blank:?}");
        assert_eq!(choices_no_blank.len(), 3);
        let (choices_with_blank, _) = FilterColumn::new(&sh, (1, 0, 10, 2), 0).choices();
        assert!(choices_with_blank.iter().any(String::is_empty), "true blank row 10 must appear");

        // 7. Cascading choices: filter Col B to "M3" (row 4, a non-anchor slave row in A3:A6) -> Col A shows "客户甲"!
        let mut f_casc = Filter::new(1, 0, 10, 2);
        f_casc.allows.insert(1, ["M3".to_string()].into_iter().collect());
        let (casc_a, _) = cascading_column_choices(&sh, &f_casc, 0, &styles, crate::model::DateSystem::D1900);
        assert_eq!(casc_a, vec![("客户甲".to_string(), "客户甲".to_string())]);

        // 8. collect_column_dates_and_colors inherits anchor styles and reports exact has_blanks.
        let meta_no_blank = collect_column_dates_and_colors(
            &sh,
            &styles,
            crate::model::DateSystem::D1900,
            (1, 0, 9, 2),
            0,
        );
        assert!(!meta_no_blank.has_blanks);
        assert_eq!(meta_no_blank.fill_colors, vec![Some(yellow), Some(blue), Some(green)]);
        let meta_with_blank = collect_column_dates_and_colors(
            &sh,
            &styles,
            crate::model::DateSystem::D1900,
            (1, 0, 10, 2),
            0,
        );
        assert!(meta_with_blank.has_blanks);
    }

    #[test]
    fn multi_color_filter_or_semantics_and_helpers() {
        let mut styles = crate::style::StyleTable::new();
        let yellow = [255u8, 255, 0];
        let blue = [180u8, 210, 255];
        let red_font = [220u8, 0, 0];
        let s_yellow = styles.intern(crate::style::CellStyle { fill: Some(yellow), ..Default::default() });
        let s_blue = styles.intern(crate::style::CellStyle { fill: Some(blue), ..Default::default() });
        let s_red = styles.intern(crate::style::CellStyle { color: red_font, ..Default::default() });

        let mut sh = Sheet::new("Colors");
        sh.set(0, 0, Cell { value: Value::Text("项目".into()), formula: None });
        for r in 1..=4u32 {
            sh.set(r, 0, Cell { value: Value::Text(format!("R{r}").into()), formula: None });
        }
        sh.set_style(1, 0, s_yellow);
        sh.set_style(2, 0, s_blue);
        sh.set_style(3, 0, s_red);
        // row 4 default style

        let mut f = Filter::new(0, 0, 4, 0);
        // 1 color -> stored in `color_filters` (OOXML compatible)
        f.set_col_colors(0, vec![ColorFilter::Fill(Some(yellow))]);
        assert_eq!(f.color_filters.get(&0), Some(&ColorFilter::Fill(Some(yellow))));
        assert!(f.multi_color_filters.is_empty());
        assert_eq!(f.col_colors(0), vec![ColorFilter::Fill(Some(yellow))]);
        assert!(f.has_col(0) && f.is_filtered(0) && f.has_any_active() && f.has_any_color_filter());

        // 2+ colors (with duplicate) -> deduplicated in `multi_color_filters`, removed from `color_filters`
        f.set_col_colors(
            0,
            vec![
                ColorFilter::Fill(Some(yellow)),
                ColorFilter::Fill(Some(blue)),
                ColorFilter::Fill(Some(yellow)),
            ],
        );
        assert!(f.color_filters.is_empty());
        assert_eq!(
            f.col_colors(0),
            vec![ColorFilter::Fill(Some(yellow)), ColorFilter::Fill(Some(blue))]
        );
        let hid = f.hidden_row_intervals_with_styles(&sh, &styles, crate::model::DateSystem::D1900);
        assert!(!hid.contains(&1), "yellow row kept");
        assert!(!hid.contains(&2), "blue row kept");
        assert!(hid.contains(&3), "red-font row hidden");
        assert!(hid.contains(&4), "default row hidden");

        // Mixed fill + font multi-color OR semantics
        f.set_col_colors(0, vec![ColorFilter::Fill(Some(yellow)), ColorFilter::Font(red_font)]);
        let hid_mix = f.hidden_row_intervals_with_styles(&sh, &styles, crate::model::DateSystem::D1900);
        assert!(!hid_mix.contains(&1) && !hid_mix.contains(&3));
        assert!(hid_mix.contains(&2) && hid_mix.contains(&4));

        // 0 colors -> clears both
        f.set_col_colors(0, vec![]);
        assert!(!f.has_col(0) && !f.has_any_active() && !f.has_any_color_filter());

        // clear_col_all & clear_all_criteria clear all 7 filter maps
        f.allows.insert(0, ["R1".into()].into_iter().collect());
        f.criteria.insert(0, Criterion::new(CmpOp::Contains, "R"));
        f.date_groups.insert(
            0,
            vec![DateGroupItem {
                year: 2026,
                month: None,
                day: None,
                clock: Default::default(),
            }],
        );
        f.color_filters.insert(0, ColorFilter::Fill(Some(yellow)));
        f.multi_color_filters.insert(0, vec![ColorFilter::Fill(Some(blue)), ColorFilter::Font(red_font)]);
        f.top_filters.insert(0, TopFilter { top: true, count: 2, percent: false });
        f.dynamic_filters.insert(0, DynamicFilter::AboveAverage);
        assert!(!f.without_col(0).has_any_active());

        let mut f2 = f.clone();
        f2.clear_col_all(0);
        assert!(!f2.has_col(0) && !f2.has_any_active());

        f.clear_all_criteria();
        assert!(!f.has_any_active());
        assert_eq!(f.range, (0, 0, 4, 0));
    }

    #[test]
    fn indexed_date_groups_match_linear_wildcards_duplicates_and_thresholds() {
        let mut groups = vec![
            DateGroupItem {
                year: 2023,
                month: None,
                day: None,
                clock: Default::default(),
            },
            DateGroupItem {
                year: 2024,
                month: Some(2),
                day: None,
                clock: Default::default(),
            },
            DateGroupItem {
                year: 2025,
                month: None,
                day: Some(7),
                clock: Default::default(),
            },
        ];
        groups.extend((0..1000).map(|i| DateGroupItem {
            year: 2026 + i / 28, month: Some(3), day: Some((i % 28 + 1) as u32),
            clock: Default::default(),
        }));
        groups.push(groups[3]);
        for n in [0, 1, 7, 8, 9, groups.len()] {
            let items = &groups[..n];
            let matcher = DateGroupMatcher::new(items);
            assert_eq!(matcher.index.is_some(), n > 8);
            for y in [2022, 2023, 2024, 2025, 2026, 2052] {
                for m in 1..=12 {
                    for d in 1..=28 {
                        assert_eq!(matcher.matches(y, m, d), items.iter().any(|g| g.matches(y, m, d)));
                    }
                }
            }
        }
    }

    #[test]
    fn date_filter_blanks_meta_and_or_filtering() {
        let mut styles = crate::style::StyleTable::new();
        let date_sid = styles.intern(crate::style::CellStyle {
            format: "yyyy-mm-dd".into(),
            ..Default::default()
        });
        let mut sh = Sheet::new("Dates");
        sh.set(0, 0, Cell { value: Value::Text("日期".into()), formula: None });
        // 2026-07-12 = 46215, 2026-08-05 = 46239, 2025-12-01 = 45992
        let d_jul = crate::formula::functions::date_to_serial_in(crate::model::DateSystem::D1900, 2026, 7, 12).unwrap();
        let d_aug = crate::formula::functions::date_to_serial_in(crate::model::DateSystem::D1900, 2026, 8, 5).unwrap();
        let d_old = crate::formula::functions::date_to_serial_in(crate::model::DateSystem::D1900, 2025, 12, 1).unwrap();

        // Rows 1..=2 vertically merged 2026-07-12
        sh.set(1, 0, Cell { value: Value::Number(d_jul), formula: None });
        sh.set_style(1, 0, date_sid);
        sh.merge_range(1, 0, 2, 0);
        // Row 3: 2026-08-05
        sh.set(3, 0, Cell { value: Value::Number(d_aug), formula: None });
        sh.set_style(3, 0, date_sid);
        // Row 4: 2025-12-01
        sh.set(4, 0, Cell { value: Value::Number(d_old), formula: None });
        sh.set_style(4, 0, date_sid);
        // Row 5: blank date, non-empty col B
        sh.set(5, 1, Cell { value: Value::Text("空白行".into()), formula: None });

        let meta_full = collect_column_dates_and_colors(&sh, &styles, crate::model::DateSystem::D1900, (0, 0, 4, 1), 0);
        assert!(!meta_full.has_blanks, "rows 1..=4 are all populated (with 1..=2 merged)");
        assert!(meta_full.dates.get(&2026).and_then(|m| m.get(&7)).is_some_and(|ds| ds.contains(&12)));

        let meta_with_blank = collect_column_dates_and_colors(&sh, &styles, crate::model::DateSystem::D1900, (0, 0, 5, 1), 0);
        assert!(meta_with_blank.has_blanks, "row 5 blank must set has_blanks=true");

        // (a) date_groups (2026-07) + allows {""} -> keeps merged rows 1, 2 AND blank row 5; hides 3, 4!
        let mut f_or = Filter::new(0, 0, 5, 1);
        f_or.date_groups.insert(
            0,
            vec![DateGroupItem {
                year: 2026,
                month: Some(7),
                day: None,
                clock: Default::default(),
            }],
        );
        f_or.allows.insert(0, [String::new()].into_iter().collect());
        let hid_or = f_or.hidden_row_intervals_with_styles(&sh, &styles, crate::model::DateSystem::D1900);
        assert!(!hid_or.contains(&1) && !hid_or.contains(&2), "2026-07 merged rows kept");
        assert!(hid_or.contains(&3) && hid_or.contains(&4), "other dates hidden");
        assert!(!hid_or.contains(&5), "blank row kept via OR");

        // (b) date_groups empty + allows {""} -> keeps ONLY blank row 5; hides 1..=4 (including merged slave row 2)!
        let mut f_blanks_only = Filter::new(0, 0, 5, 1);
        f_blanks_only.allows.insert(0, [String::new()].into_iter().collect());
        let hid_bo = f_blanks_only.hidden_row_intervals_with_styles(&sh, &styles, crate::model::DateSystem::D1900);
        for r in 1..=4u32 {
            assert!(hid_bo.contains(&r), "populated date row {r} must be hidden");
        }
        assert!(!hid_bo.contains(&5), "blank row 5 kept");
    }

    #[test]
    fn checkbox_choices_group_case_variants_after_cascading_and_keep_display_keys() {
        let mut sh = Sheet::new("Case");
        let txt = |s: &str| Cell { value: Value::Text(s.into()), formula: None };
        let values = ["ABC", "abc", "Abc", "Ä", "ä", "TRUE", "true", "01", "1", "xyz"];
        for (i, raw) in values.iter().enumerate() {
            let row = i as u32 + 1;
            sh.set(row, 0, txt(raw));
            sh.set(row, 1, txt(if row == 2 { "drop" } else { "keep" }));
        }
        sh.set(11, 0, Cell { value: Value::Bool(true), formula: None });
        sh.set(11, 1, txt("keep"));
        let mut filter = Filter::new(0, 0, 11, 1);
        let (plain, _) = FilterColumn::new(&sh, filter.range, 0).choices_with_counts();
        let expected = [("01", 1), ("1", 1), ("ABC", 3), ("TRUE", 3), ("xyz", 1), ("Ä", 2)];
        assert_eq!(plain, expected.map(|(k, n)| (k.to_owned(), n)));
        let styles = crate::style::StyleTable::new();
        let sys = crate::model::DateSystem::D1900;
        for cascade in [false, true] {
            if cascade {
                filter.allows.insert(1, HashSet::from(["keep".to_owned()]));
            }
            let (choices, _) = cascading_column_choices_with_counts(&sh, &filter, 0, &styles, sys);
            assert_eq!(choices.len(), expected.len());
            for ((key, label, count), (raw, n)) in choices.iter().zip(expected) {
                assert_eq!(key, raw);
                assert_eq!(label, raw);
                assert_eq!(*count, if cascade && raw == "ABC" { 2 } else { n });
                let mut chosen = filter.clone();
                chosen.allows.insert(0, HashSet::from([key.clone()]));
                let hidden = chosen.hidden_row_intervals(&sh);
                assert_eq!(*count as usize, (1..=11).filter(|r| !hidden.contains(r)).count());
            }
        }
    }

    #[test]
    fn allows_matching_is_case_insensitive_for_text_bool_error_and_unicode() {
        let mut sh = Sheet::new("CaseCI");
        sh.set(0, 0, Cell { value: Value::Text("Name".into()), formula: None });
        sh.set(1, 0, Cell { value: Value::Text("ABC".into()), formula: None });
        sh.set(2, 0, Cell { value: Value::Text("abc".into()), formula: None });
        sh.set(3, 0, Cell { value: Value::Text("AbC".into()), formula: None });
        sh.set(4, 0, Cell { value: Value::Text("xyz".into()), formula: None });
        sh.set(5, 0, Cell { value: Value::Text("ПРИВЕТ".into()), formula: None });
        sh.set(6, 0, Cell { value: Value::Bool(true), formula: None });
        sh.set(7, 0, Cell { value: Value::Error(crate::formula::ErrKind::Na), formula: None });
        sh.set(8, 0, Cell { value: Value::Text("01".into()), formula: None });
        sh.set(9, 0, Cell { value: Value::Number(1.0), formula: None });

        // Lowercase allow entry matches uppercase/mixed-case ASCII and Unicode
        let mut f = Filter::new(0, 0, 9, 0);
        f.allows.insert(0, HashSet::from(["abc".to_owned(), "привет".to_owned()]));
        assert_eq!(f.hidden_rows(&sh), HashSet::from([4, 6, 7, 8, 9]));

        // Uppercase allow entry matches lowercase/mixed-case ASCII
        let mut f_up = Filter::new(0, 0, 9, 0);
        f_up.allows.insert(0, HashSet::from(["ABC".to_owned()]));
        assert_eq!(f_up.hidden_rows(&sh), HashSet::from([4, 5, 6, 7, 8, 9]));

        // Lowercase bool/error entries match Value::Bool / Value::Error
        let mut f_be = Filter::new(0, 0, 9, 0);
        f_be.allows.insert(0, HashSet::from(["true".to_owned(), "#n/a".to_owned()]));
        assert_eq!(f_be.hidden_rows(&sh), HashSet::from([1, 2, 3, 4, 5, 8, 9]));

        // Numeric "1" does NOT falsely match text "01"
        let mut f_num = Filter::new(0, 0, 9, 0);
        f_num.allows.insert(0, HashSet::from(["1".to_owned()]));
        assert_eq!(f_num.hidden_rows(&sh), HashSet::from([1, 2, 3, 4, 5, 6, 7, 8]));
    }

    #[test]
    fn cascading_column_choices_columnar_matches_reference_across_types_styles_merges_and_hidden() {
        use crate::layout::HiddenIndices;
        use crate::style::{CellStyle, StyleTable};

        let mut styles = StyleTable::new();
        let cur_sid = styles.intern(CellStyle {
            format: "$#,##0.00".into(),
            ..Default::default()
        });
        let date_sid = styles.intern(CellStyle {
            format: "yyyy-mm-dd".into(),
            ..Default::default()
        });
        let sys = crate::model::DateSystem::D1900;

        // Reference oracle matching Excel formatted-display key grouping semantics.
        let oracle = |sheet: &Sheet,
                      range: (u32, u32, u32, u32),
                      col: u32,
                      other_hidden: Option<&HiddenIndices>|
         -> (Vec<(String, String, u32)>, bool) {
            let (r1, _, r2_raw, _) = range;
            let r2 = effective_filter_last_row(sheet, r1, r2_raw);
            let mut map: FxHashMap<String, (Option<f64>, u32)> = FxHashMap::default();
            let mut all_numeric = true;
            let mut any_nonempty = false;
            let merges = ColMergeIndex::for_col(sheet, r1, r2, col);
            for r in (r1 + 1)..=r2 {
                if other_hidden.is_some_and(|h| h.contains(&r)) {
                    continue;
                }
                let (eff_r, eff_c) = merges.resolve(r, col);
                let v = sheet.value_ref(eff_r, eff_c);
                let sid = sheet.style_of(eff_r, eff_c);
                let disp_key = cell_filter_display_key(v.as_ref(), sid, &styles, sys);
                let sort_num = match v.as_ref() {
                    Value::Number(n) if n.is_finite() => Some(*n),
                    Value::Text(s) => s.trim().parse::<f64>().ok().filter(|n| n.is_finite()),
                    _ => None,
                };
                if !disp_key.is_empty() {
                    any_nonempty = true;
                    if sort_num.is_none() {
                        all_numeric = false;
                    }
                }
                map.entry(disp_key)
                    .and_modify(|e| {
                        e.1 = e.1.saturating_add(1);
                        e.0 = match (e.0, sort_num) {
                            (Some(a), Some(b)) => Some(a.min(b)),
                            (Some(a), None) | (None, Some(a)) => Some(a),
                            (None, None) => None,
                        };
                    })
                    .or_insert((sort_num, 1));
            }
            let mut pairs: Vec<(Option<f64>, String, String, u32)> = map
                .into_iter()
                .map(|(k, (sn, cnt))| (sn, k.clone(), k, cnt))
                .collect();
            pairs.sort_unstable_by(|(an, a, _, _), (bn, b, _, _)| match (an, bn) {
                (Some(x), Some(y)) => x.total_cmp(y).then_with(|| a.cmp(b)),
                (Some(_), None) if !b.is_empty() => Ordering::Less,
                (None, Some(_)) if !a.is_empty() => Ordering::Greater,
                _ => a.cmp(b),
            });
            group_filter_choices(
                pairs.iter_mut().map(|(_, key, _, count)| (key.as_str(), count)),
                || true,
            )
            .unwrap();
            let out = pairs
                .into_iter()
                .filter(|(_, _, _, count)| *count != 0)
                .map(|(_, k, lbl, cnt)| (k, lbl, cnt))
                .collect();
            (out, any_nonempty && all_numeric)
        };

        // Case 1: Multi-page DictText + Numbers + Mixed (collision between Number 100 and Text "100",
        // bools, errors, blanks, custom formats) + multi-interval other_hidden.
        let mut sh = Sheet::new("Cascading");
        sh.set(0, 0, Cell { value: Value::Text("Dept".into()), formula: None });
        sh.set(0, 1, Cell { value: Value::Text("Amount".into()), formula: None });
        sh.set(0, 2, Cell { value: Value::Text("Mix".into()), formula: None });
        sh.set(0, 3, Cell { value: Value::Text("Date".into()), formula: None });
        let depts = ["Alpha", "ALPHA", "Beta", "研发部"];
        for r in 1..=600u32 {
            if r % 19 != 0 {
                sh.set(r, 0, Cell { value: Value::Text(depts[(r as usize) % 4].into()), formula: None });
            }
            if r % 13 != 0 {
                sh.set(r, 1, Cell { value: Value::Number((r % 25) as f64 * 10.5), formula: None });
                sh.set_style(r, 1, cur_sid);
            }
            let mix_cell = match r % 7 {
                0 => Cell { value: Value::Number(100.0), formula: None },
                1 => Cell { value: Value::Text("100".into()), formula: None },
                2 => Cell { value: Value::Bool(true), formula: None },
                3 => Cell { value: Value::Text("true".into()), formula: None },
                4 => Cell { value: Value::Error(crate::formula::ErrKind::Na), formula: None },
                5 => Cell { value: Value::Number(f64::NAN), formula: Some("=0/0".into()) },
                _ => Cell { value: Value::Text(" 42 ".into()), formula: None },
            };
            sh.set(r, 2, mix_cell);
            if r == 7 {
                sh.set_style(r, 2, cur_sid);
            }
            sh.set(r, 3, Cell { value: Value::Number(45000.0 + (r % 5) as f64), formula: None });
            sh.set_style(r, 3, date_sid);
        }
        let hidden = HiddenIndices::from_intervals(vec![(1, 5), (200, 310), (500, 550)]);
        let range = (0, 0, 600, 3);
        for col in 0..=3 {
            for h_opt in [None, Some(&hidden)] {
                let got = cascading_column_choices_with_counts_and_hidden(
                    &sh, range, col, &styles, sys, h_opt,
                );
                let exp = oracle(&sh, range, col, h_opt);
                assert_eq!(got, exp, "cascading mismatch col={col} hidden={}", h_opt.is_some());
            }
        }

        // Case 2: Data merges + hidden intervals.
        sh.merges.push((10, 0, 14, 0));
        sh.set(10, 0, Cell { value: Value::Text("MergedAnchor".into()), formula: None });
        for r in 11..=14 {
            sh.remove(r, 0);
        }
        let got_m = cascading_column_choices_with_counts_and_hidden(
            &sh, range, 0, &styles, sys, Some(&hidden),
        );
        let exp_m = oracle(&sh, range, 0, Some(&hidden));
        assert_eq!(got_m, exp_m, "cascading mismatch with merges");
    }

    #[test]
    fn wildcard_zero_alloc_matcher_matches_ascii_unicode_escapes_and_advanced_filter() {
        // Basic wildcards, escapes, case-insensitivity, CJK, long (>64) strings, Greek sigma.
        assert!(wildcard_match_ci("HelloWorld", "hello*"));
        assert!(wildcard_match_ci("HelloWorld", "*WORLD"));
        assert!(wildcard_match_ci("HelloWorld", "h?llo*d"));
        assert!(!wildcard_match_ci("HelloWorld", "h?ll?d"));
        assert!(wildcard_match_ci("price*100?", "PRICE~*100~?"));
        assert!(!wildcard_match_ci("priceX100Y", "PRICE~*100~?"));
        assert!(wildcard_match_ci("a~b", "a~~b"));
        assert!(wildcard_match_ci("trail~", "trail~"));
        assert!(wildcard_match_ci("财务报表2026Q1", "财务*2026?1"));
        assert!(!wildcard_match_ci("财务报表2026Q12", "财务*2026?1"));
        assert!(wildcard_match_ci("ΣΟΦΟΣ", "σοφος"));

        let long_ascii = format!("Prefix_{}_Suffix", "aB".repeat(50));
        let long_pat = format!("prefix_{}*suffix", "ab".repeat(35));
        assert!(wildcard_match_ci(&long_ascii, &long_pat));
        let long_cjk = format!("部门_{}_汇总", "甲乙".repeat(40));
        assert!(wildcard_match_ci(&long_cjk, "部门_*甲乙*_汇总"));

        // CompiledCriterion wildcard parity across Eq/Ne/Contains/NotContains/Begins/Ends.
        let cases = [
            (CmpOp::Eq, "ab?d*"),
            (CmpOp::Ne, "ab?d*"),
            (CmpOp::Contains, "c?e"),
            (CmpOp::NotContains, "c?e"),
            (CmpOp::Begins, "a~*"),
            (CmpOp::Ends, "?z"),
        ];
        let samples = ["abXd123", "ABcDE", "a*hello", "aXhello", "fooYz", "财务c1e表", ""];
        for (op, pat) in cases {
            let crit = Criterion::new(op, pat);
            let comp = CompiledCriterion::new(&crit);
            for s in samples {
                assert_eq!(
                    comp.matches_str(s),
                    crit.matches(s),
                    "CompiledCriterion parity failed op={op:?} pat={pat:?} s={s:?}"
                );
            }
        }

        // Advanced filter precompiled criterion parity.
        let mut sh = Sheet::new("AdvWild");
        sh.set(0, 0, Cell { value: Value::Text("Code".into()), formula: None });
        sh.set(0, 1, Cell { value: Value::Text("Val".into()), formula: None });
        for (i, (code, val)) in [
            ("AB-01", 10.0),
            ("ab-02", 50.0),
            ("CD-01", 80.0),
            ("AB*99", 100.0),
        ]
        .into_iter()
        .enumerate()
        {
            let r = (i + 1) as u32;
            sh.set(r, 0, Cell { value: Value::Text(code.into()), formula: None });
            sh.set(r, 1, Cell { value: Value::Number(val), formula: None });
        }
        // Criteria block at D1:E2: Code matches "ab-??" AND Val >= 20
        sh.set(0, 3, Cell { value: Value::Text("Code".into()), formula: None });
        sh.set(0, 4, Cell { value: Value::Text("Val".into()), formula: None });
        sh.set(1, 3, Cell { value: Value::Text("ab-??".into()), formula: None });
        sh.set(1, 4, Cell { value: Value::Text(">=20".into()), formula: None });
        let (rep, hidden) =
            compute_advanced_filter_hidden(&sh, (0, 0, 4, 1), Some((0, 3, 1, 4)), false)
                .expect("adv filter");
        assert_eq!(rep.matched, 1);
        assert!(!hidden.contains(&2));
        assert!(hidden.contains(&1) && hidden.contains(&3) && hidden.contains(&4));
    }

    #[test]
    fn filter_eval_dict_text_uniform_color_numeric_allows_and_hoisted_dynamic_date_parity() {
        use crate::style::{CellStyle, StyleTable};

        let mut styles = StyleTable::new();
        let red_sid = styles.intern(CellStyle {
            fill: Some([255, 0, 0]),
            ..Default::default()
        });
        let blue_sid = styles.intern(CellStyle {
            fill: Some([0, 0, 255]),
            ..Default::default()
        });
        let green_sid = styles.intern(CellStyle {
            fill: Some([0, 255, 0]),
            ..Default::default()
        });

        // 1) Multi-page DictText + Numbers + StyleColumn::Uniform color skip.
        let mut sh = Sheet::new("ColEval");
        sh.set(0, 0, Cell { value: Value::Text("Cat".into()), formula: None });
        sh.set(0, 1, Cell { value: Value::Text("Num".into()), formula: None });
        sh.set(0, 2, Cell { value: Value::Text("Tag".into()), formula: None });
        let cats = ["East", "West", "North", "South"];
        for r in 1..=900u32 {
            sh.set(r, 0, Cell { value: Value::Text(cats[(r as usize) % 4].into()), formula: None });
            let n = if r == 10 {
                0.1 + 0.2 // 0.30000000000000004 -> formats to "0.3"
            } else if r == 11 {
                -0.0
            } else if r == 12 {
                1e20
            } else {
                (r % 50) as f64
            };
            sh.set(r, 1, Cell { value: Value::Number(n), formula: None });
            sh.set(r, 2, Cell { value: Value::Text(format!("Item-{r}").into()), formula: None });
        }
        // Page 0 (rows 0..255): Uniform red; Page 1 (rows 256..511): Uniform blue;
        // Page 2 (rows 512..767): Uniform green; Page 3 (rows 768..900): sparse mixed red/blue.
        sh.set_style_rect(0, 0, 255, 0, red_sid);
        sh.set_style_rect(256, 0, 511, 0, blue_sid);
        sh.set_style_rect(512, 0, 767, 0, green_sid);
        sh.set_style(800, 0, red_sid);
        sh.set_style(801, 0, blue_sid);

        // DictText wildcard + canonical numeric allows (including 0.1+0.2=="0.3", -0.0=="0", 1e20=="1E+20")
        let mut f = Filter::new(0, 0, 900, 2);
        f.allows.insert(0, HashSet::from(["east".to_owned(), "NORTH".to_owned()]));
        f.allows.insert(
            1,
            HashSet::from([
                "0.3".to_owned(),
                "0".to_owned(),
                "1e+20".to_owned(),
                "25".to_owned(),
            ]),
        );
        let h_basic = f.hidden_row_intervals(&sh);
        let m0 = AllowsMatcher::new(&f.allows[&0]);
        let m1 = AllowsMatcher::new(&f.allows[&1]);
        for r in 1..=900u32 {
            let keep = m0.matches_value(sh.value_ref(r, 0).as_ref())
                && m1.matches_value(sh.value_ref(r, 1).as_ref());
            assert_eq!(h_basic.contains(&r), !keep, "basic filter mismatch at row {r}");
        }
        assert!(!h_basic.contains(&10), "0.1+0.2 must match \"0.3\"");
        assert!(!h_basic.contains(&12), "1e20 must match \"1e+20\"");
        // Verify AllowsMatcher rejects "01" for Number(1.0)
        let leading_zero = HashSet::from(["01".to_owned()]);
        assert!(!AllowsMatcher::new(&leading_zero).matches_f64(1.0));

        // StyleColumn::Uniform single-color & multi-color filter parity.
        let mut f_col = Filter::new(0, 0, 900, 2);
        f_col.set_col_colors(0, vec![ColorFilter::Fill(Some([255, 0, 0]))]);
        let h_red = f_col.hidden_row_intervals_with_styles(&sh, &styles, crate::model::DateSystem::D1900);
        for r in 1..=900u32 {
            let is_red = styles.get(sh.style_of(r, 0)).fill == Some([255, 0, 0]);
            assert_eq!(h_red.contains(&r), !is_red, "red color filter mismatch at row {r}");
        }
        f_col.set_col_colors(
            0,
            vec![
                ColorFilter::Fill(Some([255, 0, 0])),
                ColorFilter::Fill(Some([0, 255, 0])),
            ],
        );
        let h_rg = f_col.hidden_row_intervals_with_styles(&sh, &styles, crate::model::DateSystem::D1900);
        for r in 1..=900u32 {
            let fill = styles.get(sh.style_of(r, 0)).fill;
            let keep = fill == Some([255, 0, 0]) || fill == Some([0, 255, 0]);
            assert_eq!(h_rg.contains(&r), !keep, "multi-color filter mismatch at row {r}");
        }

        // 2) Hoisted DynamicFilter date_serial_range parity across all 12 variants, D1900 & D1904,
        // including Jan/Dec year rollovers and leap years.
        let all_date_dfs = [
            DynamicFilter::Today,
            DynamicFilter::Yesterday,
            DynamicFilter::Tomorrow,
            DynamicFilter::ThisWeek,
            DynamicFilter::LastWeek,
            DynamicFilter::NextWeek,
            DynamicFilter::ThisMonth,
            DynamicFilter::LastMonth,
            DynamicFilter::NextMonth,
            DynamicFilter::ThisYear,
            DynamicFilter::LastYear,
            DynamicFilter::NextYear,
        ];
        let oracle_date = |df: DynamicFilter, serial: f64, today_serial: i64, sys: crate::model::DateSystem| -> bool {
            let Some((y, m, _)) = crate::formula::functions::serial_to_date_in(sys, serial) else {
                return false;
            };
            let Some((ty, tm, _)) =
                crate::formula::functions::serial_to_date_in(sys, today_serial as f64)
            else {
                return false;
            };
            let d = serial.floor() as i64;
            match df {
                DynamicFilter::Today => d == today_serial,
                DynamicFilter::Yesterday => d == today_serial - 1,
                DynamicFilter::Tomorrow => d == today_serial + 1,
                DynamicFilter::ThisWeek | DynamicFilter::LastWeek | DynamicFilter::NextWeek => {
                    let dow = (today_serial - 1).rem_euclid(7);
                    let ws = today_serial - dow;
                    let (lo, hi) = match df {
                        DynamicFilter::ThisWeek => (ws, ws + 6),
                        DynamicFilter::LastWeek => (ws - 7, ws - 1),
                        DynamicFilter::NextWeek => (ws + 7, ws + 13),
                        _ => unreachable!(),
                    };
                    d >= lo && d <= hi
                }
                DynamicFilter::ThisMonth => y == ty && m == tm,
                DynamicFilter::LastMonth => {
                    let (wy, wm) = if tm == 1 { (ty - 1, 12) } else { (ty, tm - 1) };
                    y == wy && m == wm
                }
                DynamicFilter::NextMonth => {
                    let (wy, wm) = if tm == 12 { (ty + 1, 1) } else { (ty, tm + 1) };
                    y == wy && m == wm
                }
                DynamicFilter::ThisYear => y == ty,
                DynamicFilter::LastYear => y == ty - 1,
                DynamicFilter::NextYear => y == ty + 1,
                _ => false,
            }
        };
        for sys in [crate::model::DateSystem::D1900, crate::model::DateSystem::D1904] {
            for (ty, tm, td) in [(2024, 1, 1), (2024, 2, 29), (2025, 12, 31), (1904, 1, 5)] {
                let today_s = crate::formula::functions::date_to_serial_in(sys, ty, tm, td)
                    .expect("today") as i64;
                for df in all_date_dfs {
                    for delta in -400..=400i64 {
                        let s = (today_s + delta) as f64 + 0.5;
                        assert_eq!(
                            df.matches_date(s, today_s, sys),
                            oracle_date(df, s, today_s, sys),
                            "date range mismatch sys={sys:?} today=({ty},{tm},{td}) df={df:?} delta={delta}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn conditional_formatting_color_filter_collects_and_matches_overrides_formulas_dups_scales_and_merges() {
        use crate::cf::{CfBlock, CfKind, CfOp, CfRule, Cfvo, Dxf};
        use crate::model::{Cell, Sheet, Workbook};

        let pink = [255, 199, 206];
        let dark_red = [156, 0, 6];
        let orange = [237, 125, 49];
        let green_font = [0, 128, 0];

        // 1. User scenario: rows 1..=6 have static Pink fill + Dark Red font, rows 7..=8 have No Fill + Black font.
        // Cross-sheet formula CF (`=COUNTIF(Marked!$A$1:$A$3, A2)>0`) overlays Orange fill (preserving Dark Red font)
        // on rows 1, 2, 4, 6.
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Detail".into();
        let mut marked = Sheet::new("Marked");
        marked.set(0, 0, Cell { value: Value::Text("C-01".into()), formula: None });
        marked.set(1, 0, Cell { value: Value::Text("C-02".into()), formula: None });
        marked.set(2, 0, Cell { value: Value::Text("C-04".into()), formula: None });
        wb.sheets.push(marked);

        let pink_red_sid = wb.styles.intern(crate::style::CellStyle {
            fill: Some(pink),
            color: dark_red,
            ..Default::default()
        });
        {
            let sh = &mut wb.sheets[0];
            sh.set(0, 0, Cell { value: Value::Text("柜号".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("金额".into()), formula: None });
            let rows: &[(&str, f64, bool)] = &[
                ("C-01", 100.0, true), // r=1: static pink -> CF orange
                ("C-02", 200.0, true), // r=2: static pink -> CF orange
                ("C-03", 300.0, true), // r=3: stays pink
                ("C-04", 400.0, true), // r=4: static pink -> CF orange
                ("C-05", 500.0, true), // r=5: stays pink
                ("C-01", 600.0, true), // r=6: static pink -> CF orange
                ("C-06", 700.0, false), // r=7: no fill
                ("C-07", 800.0, false), // r=8: no fill
            ];
            for (i, &(code, amt, has_pink)) in rows.iter().enumerate() {
                let r = (i + 1) as u32;
                sh.set(r, 0, Cell { value: Value::Text(code.into()), formula: None });
                sh.set(r, 1, Cell { value: Value::Number(amt), formula: None });
                if has_pink {
                    sh.set_style(r, 0, pink_red_sid);
                }
            }
            sh.cf.dxfs.push(Dxf { fill: Some(orange), ..Default::default() });
            sh.cf.blocks.push(CfBlock {
                ranges: vec![(1, 0, 8, 0)],
                pivot: false,
                rules: vec![CfRule {
                    priority: 1,
                    stop: false,
                    kind: CfKind::Expr {
                        formula: "COUNTIF(Marked!$A$1:$A$3,A2)>0".into(),
                        dxf: 0,
                    },
                }],
            });
            sh.filter = Some(Filter::new(0, 0, 8, 1));
        }

        // Snapshot mode must detect WorkbookCf for formula CF on col 0 and None on col 1.
        let f_snap = wb.sheet(0).filter.as_ref().unwrap();
        assert_eq!(
            cf_color_filter_snapshot_mode(wb.sheet(0), f_snap, 0),
            CfColorSnapshotMode::WorkbookCf
        );
        assert_eq!(
            cf_color_filter_snapshot_mode(wb.sheet(0), f_snap, 1),
            CfColorSnapshotMode::None
        );

        // Effective cell colors match grid rendering.
        assert_eq!(effective_cell_colors_in_workbook(&wb, 0, 1, 0), (Some(orange), dark_red));
        assert_eq!(effective_cell_colors_in_workbook(&wb, 0, 3, 0), (Some(pink), dark_red));
        assert_eq!(effective_cell_colors_in_workbook(&wb, 0, 7, 0), (None, [0, 0, 0]));

        // Collection must expose Orange (4), Pink (2), No Fill (2), and Dark Red (6) / Black (2) fonts.
        let meta = collect_column_dates_and_colors_in_workbook(&wb, 0, (0, 0, 8, 1), 0);
        let fill_count = |c: Option<[u8; 3]>| {
            meta.fill_colors
                .iter()
                .position(|&x| x == c)
                .map(|i| meta.fill_color_counts[i])
                .unwrap_or(0)
        };
        let font_count = |c: [u8; 3]| {
            meta.font_colors
                .iter()
                .position(|&x| x == c)
                .map(|i| meta.font_color_counts[i])
                .unwrap_or(0)
        };
        assert_eq!(fill_count(Some(orange)), 4, "4 rows visually orange via cross-sheet CF");
        assert_eq!(fill_count(Some(pink)), 2, "only 2 rows remain visually pink");
        assert_eq!(fill_count(None), 2, "2 rows have no fill");
        assert_eq!(font_count(dark_red), 6, "dark red font preserved under CF fill");
        assert_eq!(font_count([0, 0, 0]), 2);

        // Filter by Orange fill keeps rows 1, 2, 4, 6.
        let mut f_orange = Filter::new(0, 0, 8, 1);
        f_orange.set_col_colors(0, vec![ColorFilter::Fill(Some(orange))]);
        let h_orange = f_orange.hidden_row_intervals_in_workbook(&wb, 0);
        let vis_orange: Vec<u32> = (1..=8).filter(|r| !h_orange.contains(r)).collect();
        assert_eq!(vis_orange, vec![1, 2, 4, 6]);

        // Filter by Pink fill keeps ONLY rows 3, 5 (NOT the rows overridden to orange!).
        let mut f_pink = Filter::new(0, 0, 8, 1);
        f_pink.set_col_colors(0, vec![ColorFilter::Fill(Some(pink))]);
        let h_pink = f_pink.hidden_row_intervals_in_workbook(&wb, 0);
        let vis_pink: Vec<u32> = (1..=8).filter(|r| !h_pink.contains(r)).collect();
        assert_eq!(vis_pink, vec![3, 5]);

        // Filter by Dark Red font keeps rows 1..=6.
        let mut f_font = Filter::new(0, 0, 8, 1);
        f_font.set_col_colors(0, vec![ColorFilter::Font(dark_red)]);
        let h_font = f_font.hidden_row_intervals_in_workbook(&wb, 0);
        let vis_font: Vec<u32> = (1..=8).filter(|r| !h_font.contains(r)).collect();
        assert_eq!(vis_font, vec![1, 2, 3, 4, 5, 6]);

        // Cascading into Col B when Col A filters by CF Orange: only 4 orange rows counted.
        let meta_b = collect_column_dates_and_colors_for_filter_in_workbook(&wb, 0, &f_orange, 1);
        assert_eq!(meta_b.fill_colors, vec![None]);
        assert_eq!(meta_b.fill_color_counts, vec![4]);

        // XLSX save & reload roundtrip preserves CF orange color filter and hidden rows.
        wb.apply_filter_for_range(0, (0, 0, 8, 1), Some(f_orange.clone())).unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let dir = workspace.path();
        let path = dir.join("cf_orange_filter.xlsx");
        let _ = std::fs::remove_file(&path);
        crate::xlsx::save_atomic(&path, &wb).unwrap();
        let mut reloaded = crate::xlsx::load(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(
            reloaded.sheet(0).filter.as_ref().unwrap().col_colors(0),
            vec![ColorFilter::Fill(Some(orange))]
        );
        let vis_reloaded: Vec<u32> = (1..=8)
            .filter(|r| !reloaded.sheet(0).hidden_rows.contains(r))
            .collect();
        assert_eq!(vis_reloaded, vec![1, 2, 4, 6]);
        assert_eq!(reloaded.reapply_sheet_filters(0), Some((4, false)));

        // 2. When ALL pink cells are overridden by CF Orange, Pink must NOT appear with count 0.
        let mut wb_full = Workbook::new_blank();
        let p_sid = wb_full.styles.intern(crate::style::CellStyle {
            fill: Some(pink),
            ..Default::default()
        });
        {
            let sh = &mut wb_full.sheets[0];
            sh.set(0, 0, Cell { value: Value::Text("H".into()), formula: None });
            for r in 1..=3u32 {
                sh.set(r, 0, Cell { value: Value::Number(10.0 * r as f64), formula: None });
                sh.set_style(r, 0, p_sid);
            }
            sh.cf.dxfs.push(Dxf { fill: Some(orange), color: Some(green_font), ..Default::default() });
            sh.cf.blocks.push(CfBlock {
                ranges: vec![(1, 0, 3, 0)],
                pivot: false,
                rules: vec![CfRule {
                    priority: 1,
                    stop: false,
                    kind: CfKind::CellIs {
                        op: CfOp::Greater,
                        a: "0".into(),
                        b: String::new(),
                        dxf: 0,
                    },
                }],
            });
        }
        let meta_full = collect_column_dates_and_colors_in_workbook(&wb_full, 0, (0, 0, 3, 0), 0);
        assert_eq!(meta_full.fill_colors, vec![Some(orange)]);
        assert_eq!(meta_full.fill_color_counts, vec![3]);
        assert_eq!(meta_full.font_colors, vec![green_font]);
        assert_eq!(meta_full.font_color_counts, vec![3]);

        // 3. Dup CF + stop_if_true (non-color priority-1 rule suppresses priority-2 orange fill) + ColorScale + ROW() + Merges.
        let mut wb_adv = Workbook::new_blank();
        {
            let sh = &mut wb_adv.sheets[0];
            sh.set(0, 0, Cell { value: Value::Text("Dup".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("Scale".into()), formula: None });
            sh.set(0, 2, Cell { value: Value::Text("Merge".into()), formula: None });
            for (r, txt, num) in [
                (1u32, "A", 0.0),
                (2, "A", 50.0),
                (3, "B", 100.0),
                (4, "C", 0.0),
            ] {
                sh.set(r, 0, Cell { value: Value::Text(txt.into()), formula: None });
                sh.set(r, 1, Cell { value: Value::Number(num), formula: None });
            }
            // Merge C2:C3 (rows 1..=2, col 2) with anchor value 100; C4 (row 3) = 1; C5 (row 4) = 100.
            sh.set(1, 2, Cell { value: Value::Number(100.0), formula: None });
            sh.set(3, 2, Cell { value: Value::Number(1.0), formula: None });
            sh.set(4, 2, Cell { value: Value::Number(100.0), formula: None });
            sh.merges.push((1, 2, 2, 2));

            // dxf 0: bold only (no fill/color) with stop_if_true on ROW()=2 (row index 1)
            // dxf 1: orange fill on Dup
            sh.cf.dxfs.push(Dxf { bold: true, ..Default::default() });
            sh.cf.dxfs.push(Dxf { fill: Some(orange), ..Default::default() });
            sh.cf.blocks.push(CfBlock {
                ranges: vec![(1, 0, 4, 0)],
                pivot: false,
                rules: vec![
                    CfRule {
                        priority: 1,
                        stop: true,
                        kind: CfKind::Expr { formula: "ROW()=2".into(), dxf: 0 },
                    },
                    CfRule {
                        priority: 2,
                        stop: false,
                        kind: CfKind::Dup { unique: false, dxf: 1 },
                    },
                ],
            });
            // Col 1: 2-color Scale [255,0,0] -> [0,0,255]
            sh.cf.blocks.push(CfBlock {
                ranges: vec![(1, 1, 4, 1)],
                pivot: false,
                rules: vec![CfRule {
                    priority: 3,
                    stop: false,
                    kind: CfKind::Scale {
                        points: vec![
                            (Cfvo::min(), [255, 0, 0]),
                            (Cfvo::max(), [0, 0, 255]),
                        ],
                    },
                }],
            });
            // Col 2: CellIs >= 50 -> orange
            sh.cf.blocks.push(CfBlock {
                ranges: vec![(1, 2, 4, 2)],
                pivot: false,
                rules: vec![CfRule {
                    priority: 4,
                    stop: false,
                    kind: CfKind::CellIs {
                        op: CfOp::GreaterEq,
                        a: "50".into(),
                        b: String::new(),
                        dxf: 1,
                    },
                }],
            });
        }
        // Col 0: row 1 ("A") is suppressed by priority-1 ROW()=2 stop_if_true; ONLY row 2 ("A") gets orange!
        let meta_dup = collect_column_dates_and_colors_in_workbook(&wb_adv, 0, (0, 0, 4, 2), 0);
        assert!(meta_dup.fill_colors.contains(&Some(orange)));
        let mut f_dup = Filter::new(0, 0, 4, 2);
        f_dup.set_col_colors(0, vec![ColorFilter::Fill(Some(orange))]);
        let h_dup = f_dup.hidden_row_intervals_in_workbook(&wb_adv, 0);
        assert_eq!((1..=4).filter(|r| !h_dup.contains(r)).collect::<Vec<_>>(), vec![2]);

        // Col 1: ColorScale min=[255,0,0] on rows 1 & 4, mid=[128,0,128] on row 2, max=[0,0,255] on row 3.
        let meta_scale = collect_column_dates_and_colors_in_workbook(&wb_adv, 0, (0, 0, 4, 2), 1);
        assert!(meta_scale.fill_colors.contains(&Some([255, 0, 0])));
        assert!(meta_scale.fill_colors.contains(&Some([0, 0, 255])));
        let mut f_scale = Filter::new(0, 0, 4, 2);
        f_scale.set_col_colors(1, vec![ColorFilter::Fill(Some([0, 0, 255]))]);
        let h_scale = f_scale.hidden_row_intervals_in_workbook(&wb_adv, 0);
        assert_eq!((1..=4).filter(|r| !h_scale.contains(r)).collect::<Vec<_>>(), vec![3]);

        // Col 2 (merged C2:C3): rows 1, 2 (merged anchor=100) and row 4 (100) match orange; row 3 (1) does not.
        let meta_merge = collect_column_dates_and_colors_in_workbook(&wb_adv, 0, (0, 0, 4, 2), 2);
        let orange_merge_cnt = meta_merge
            .fill_colors
            .iter()
            .position(|&c| c == Some(orange))
            .map(|i| meta_merge.fill_color_counts[i])
            .unwrap_or(0);
        assert_eq!(orange_merge_cnt, 3);
        let mut f_merge = Filter::new(0, 0, 4, 2);
        f_merge.set_col_colors(2, vec![ColorFilter::Fill(Some(orange))]);
        let h_merge = f_merge.hidden_row_intervals_in_workbook(&wb_adv, 0);
        assert_eq!((1..=4).filter(|r| !h_merge.contains(r)).collect::<Vec<_>>(), vec![1, 2, 4]);
    }

    #[test]
    fn formatted_display_duplicates_dedup_choices_match_and_roundtrip() {
        use crate::Workbook;
        let mut wb = Workbook::new_blank();
        let fmt_2dec = wb.styles.intern(crate::style::CellStyle {
            format: "0.00".into(),
            ..Default::default()
        });
        let fmt_date = wb.styles.intern(crate::style::CellStyle {
            format: "yyyy-mm-dd".into(),
            ..Default::default()
        });
        let fmt_pct = wb.styles.intern(crate::style::CellStyle {
            format: "0%".into(),
            ..Default::default()
        });
        let fmt_curr = wb.styles.intern(crate::style::CellStyle {
            format: "$#,##0.00".into(),
            ..Default::default()
        });
        let expected_date = crate::style::format_value_in(
            wb.date_system,
            &Value::Number(46095.0),
            "yyyy-mm-dd",
        );
        {
            let sh = wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Text("Val".into()), formula: None });
            // Rows 1 & 2 both format as "1.00" (distinct raw floats 1.001 vs 1.004).
            sh.set(1, 0, Cell { value: Value::Number(1.001), formula: None });
            sh.set_style(1, 0, fmt_2dec);
            sh.set(2, 0, Cell { value: Value::Number(1.004), formula: None });
            sh.set_style(2, 0, fmt_2dec);
            // Row 3: 2.00
            sh.set(3, 0, Cell { value: Value::Number(2.0), formula: None });
            sh.set_style(3, 0, fmt_2dec);
            // Row 4: General 1 (distinct formatted display key "1")
            sh.set(4, 0, Cell { value: Value::Number(1.0), formula: None });
            // Row 5: Date serial 46095
            sh.set(5, 0, Cell { value: Value::Number(46095.0), formula: None });
            sh.set_style(5, 0, fmt_date);
            // Row 6: Percentage 0.15 -> "15%"
            sh.set(6, 0, Cell { value: Value::Number(0.15), formula: None });
            sh.set_style(6, 0, fmt_pct);
            // Row 7: Currency 1234.5 -> "$1,234.50"
            sh.set(7, 0, Cell { value: Value::Number(1234.5), formula: None });
            sh.set_style(7, 0, fmt_curr);
        }

        let range = (0, 0, 7, 0);
        // 1. Cascading choices deduplicate 1.001 & 1.004 into a single "1.00" (count 2) and keep formatted strings.
        let (casc, numeric) = cascading_column_choices_with_counts_and_hidden(
            wb.sheet(0),
            range,
            0,
            &wb.styles,
            wb.date_system,
            None,
        );
        assert!(numeric);
        let keys_counts: Vec<(&str, u32)> = casc.iter().map(|(k, _, c)| (k.as_str(), *c)).collect();
        assert_eq!(
            keys_counts.iter().filter(|&&(k, _)| k == "1.00").count(),
            1,
            "1.001 and 1.004 formatted as 0.00 must appear as ONE '1.00' item: {keys_counts:?}"
        );
        assert!(keys_counts.contains(&("1.00", 2)));
        assert!(keys_counts.contains(&("1", 1)));
        assert!(keys_counts.contains(&("2.00", 1)));
        assert!(keys_counts.contains(&(expected_date.as_str(), 1)));
        assert!(keys_counts.contains(&("15%", 1)));
        assert!(keys_counts.contains(&("$1,234.50", 1)));
        assert!(!keys_counts.iter().any(|&(k, _)| k == "46095" || k == "0.15" || k == "1.001" || k == "1.004"));

        // 2. Non-cascading FilterColumn styled path (>100k path) matches cascading choices identically.
        let col_snap = FilterColumn::new(wb.sheet(0), range, 0);
        let (col_styled, col_num) = col_snap
            .choices_with_counts_styled_while(&wb.styles, wb.date_system, || true)
            .expect("styled choices");
        assert_eq!(col_num, numeric);
        let col_keys_counts: Vec<(&str, u32)> =
            col_styled.iter().map(|(k, _, c)| (k.as_str(), *c)).collect();
        assert_eq!(col_keys_counts, keys_counts);

        // 3. Filtering allows = {"1.00"} shows BOTH 1.001 (row 1) and 1.004 (row 2), hides all others.
        let mut f = Filter::new(0, 0, 7, 0);
        f.allows.insert(0, ["1.00".to_string()].into_iter().collect());
        assert!(f.allows_need_styles(wb.sheet(0), &wb.styles));
        let hidden = f.hidden_row_intervals_in_workbook(&wb, 0);
        let visible: Vec<u32> = (1..=7).filter(|r| !hidden.contains(r)).collect();
        assert_eq!(visible, vec![1, 2]);
        assert_eq!(
            f.hidden_row_intervals_with_styles(wb.sheet(0), &wb.styles, wb.date_system),
            hidden
        );

        // 4. Filtering allows = {expected_date, "15%"} shows rows 5 and 6.
        f.allows.insert(
            0,
            [expected_date.clone(), "15%".to_string()].into_iter().collect(),
        );
        let hidden_dp = f.hidden_row_intervals_in_workbook(&wb, 0);
        assert_eq!(
            (1..=7).filter(|r| !hidden_dp.contains(r)).collect::<Vec<_>>(),
            vec![5, 6]
        );

        // 5. XLSX save/reopen roundtrip preserves formatted allows = {"1.00"} and hidden rows.
        f.allows.insert(0, ["1.00".to_string()].into_iter().collect());
        wb.sheet_mut(0).filter = Some(f.clone());
        wb.sheet_mut(0).hidden_rows = hidden.clone();
        let tmp = std::env::temp_dir().join(format!(
            "cellan_fmt_dup_rt_{}.xlsx",
            std::process::id()
        ));
        crate::xlsx::save_atomic(&tmp, &wb).expect("save xlsx");
        let reloaded = crate::xlsx::load(&tmp).expect("load xlsx");
        let _ = std::fs::remove_file(&tmp);
        let rf = reloaded.sheet(0).filter.as_ref().expect("filter roundtripped");
        assert_eq!(rf.allows.get(&0), Some(&HashSet::from(["1.00".to_string()])));
        assert_eq!(
            rf.hidden_row_intervals_in_workbook(&reloaded, 0),
            hidden
        );
    }

    #[test]
    fn side_by_side_tables_cascading_choices_and_meta_exclude_sibling_hidden_rows() {
        use crate::table::Table;
        use crate::Workbook;

        let mut wb = Workbook::new_blank();
        let red_sid = wb.styles.intern(crate::style::CellStyle {
            fill: Some([255, 0, 0]),
            ..Default::default()
        });
        let blue_sid = wb.styles.intern(crate::style::CellStyle {
            fill: Some([0, 0, 255]),
            ..Default::default()
        });
        let date_sid = wb.styles.intern(crate::style::CellStyle {
            format: "yyyy-mm-dd".into(),
            ..Default::default()
        });
        {
            let sh = wb.sheet_mut(0);
            // Left table A1:B5: keep only rows where col A == "Keep" (rows 1 & 3 visible, rows 2 & 4 hidden).
            sh.set(0, 0, Cell { value: Value::Text("L".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("LVal".into()), formula: None });
            for (r, k) in [(1, "Keep"), (2, "Hide"), (3, "Keep"), (4, "Hide")] {
                sh.set(r, 0, Cell { value: Value::Text(k.into()), formula: None });
                sh.set(r, 1, Cell { value: Value::Number(r as f64), formula: None });
            }
            // Right table D1:E5 (side-by-side on overlapping rows 0..=4):
            // Col D: "ShownA" (r=1, red), "HiddenB" (r=2, blue), "ShownA" (r=3, red), "HiddenC" (r=4, blue)
            // Col E: dates 2025-01-10 (r=1), 2025-02-20 (r=2), 2025-01-10 (r=3), 2025-03-15 (r=4)
            sh.set(0, 3, Cell { value: Value::Text("R".into()), formula: None });
            sh.set(0, 4, Cell { value: Value::Text("Date".into()), formula: None });
            let right_rows = [
                (1u32, "ShownA", red_sid, 45667.0),  // 2025-01-10
                (2u32, "HiddenB", blue_sid, 45708.0), // 2025-02-20
                (3u32, "ShownA", red_sid, 45667.0),  // 2025-01-10
                (4u32, "HiddenC", blue_sid, 45731.0), // 2025-03-15
            ];
            for (r, txt, sid, dt) in right_rows {
                sh.set(r, 3, Cell { value: Value::Text(txt.into()), formula: None });
                sh.set_style(r, 3, sid);
                sh.set(r, 4, Cell { value: Value::Number(dt), formula: None });
                sh.set_style(r, 4, date_sid);
            }

            let mut f_left = Filter::new(0, 0, 4, 1);
            f_left.allows.insert(0, ["Keep".to_string()].into_iter().collect());
            sh.tables.push(Table {
                name: "LeftTbl".into(),
                display: "LeftTbl".into(),
                range: (0, 0, 4, 1),
                header_row: true,
                columns: vec!["L".into(), "LVal".into()],
                filter: Some(Box::new(f_left)),
                ..Default::default()
            });
            sh.tables.push(Table {
                name: "RightTbl".into(),
                display: "RightTbl".into(),
                range: (0, 3, 4, 4),
                header_row: true,
                columns: vec!["R".into(), "Date".into()],
                filter: Some(Box::new(Filter::new(0, 3, 4, 4))),
                ..Default::default()
            });
        }
        {
            let h = wb.filtered_rows_for_sheet(0);
            wb.sheet_mut(0).hidden_rows = h;
        }

        let right_filter = wb.sheet(0).filter_for_range((0, 3, 4, 4)).unwrap().clone();
        let other_hidden = other_active_filter_hidden_in_workbook(&wb, 0, &right_filter, 3)
            .expect("sibling filter hides rows 2 and 4");
        assert!(other_hidden.contains(&2) && other_hidden.contains(&4));
        assert!(!other_hidden.contains(&1) && !other_hidden.contains(&3));

        // Cascading choices on RightTbl col D must ONLY include "ShownA" (count 2), excluding HiddenB & HiddenC!
        let (choices, _) = cascading_column_choices_with_counts(
            wb.sheet(0),
            &right_filter,
            3,
            &wb.styles,
            wb.date_system,
        );
        let pairs: Vec<(&str, u32)> = choices.iter().map(|(k, _, c)| (k.as_str(), *c)).collect();
        assert_eq!(pairs, vec![("ShownA", 2)]);

        // Date & color metadata on RightTbl must exclude hidden sibling rows 2 & 4!
        let color_meta = collect_column_dates_and_colors_for_filter_in_workbook(&wb, 0, &right_filter, 3);
        assert_eq!(color_meta.fill_colors, vec![Some([255, 0, 0])]);
        assert_eq!(color_meta.fill_color_counts, vec![2]);

        let date_meta = collect_column_dates_and_colors_for_filter_in_workbook(&wb, 0, &right_filter, 4);
        assert_eq!(date_meta.date_counts.len(), 1);
        assert_eq!(date_meta.date_counts.values().copied().collect::<Vec<_>>(), vec![2]);
    }

    #[test]
    fn ordinary_autofilter_expansion_and_user_hidden_merge_cover_boundaries_merges_totals_tables_and_pivots() {
        use crate::layout::HiddenIndices;
        use crate::model::Workbook;
        use crate::pivot_parse::external::ExternalPivot;
        use crate::table::Table;

        // 1. Contiguous append expands downward, excludes trailing SUBTOTAL / _xlfn.AGGREGATE,
        // ignores string literal "SUBTOTAL(", and stops at a blank row.
        let mut wb = Workbook::new_blank();
        {
            let sh = &mut wb.sheets[0];
            sh.set(1, 0, Cell { value: Value::Text("柜号".into()), formula: None });
            sh.set(1, 1, Cell { value: Value::Text("金额".into()), formula: None });
            for (r, code, amt) in [
                (2u32, "A1", 10.0),
                (3, "A1", 20.0),
                (4, "B1", 30.0),
                (5, "C1", 40.0), // contiguous appended row 1
                (6, "D1", 50.0), // contiguous appended row 2 with literal string mentioning SUBTOTAL(
            ] {
                sh.set(r, 0, Cell { value: Value::Text(code.into()), formula: None });
                sh.set(r, 1, Cell { value: Value::Number(amt), formula: None });
            }
            sh.set(
                6,
                0,
                Cell {
                    value: Value::Text("SUBTOTAL(ok)".into()),
                    formula: Some("=\"SUBTOTAL(ok)\"".into()),
                },
            );
            // Trailing summary rows directly below data (SUBTOTAL, _xlfn.AGGREGATE, and static "Total"/"合计")
            sh.set(7, 0, Cell { value: Value::Text("小计".into()), formula: None });
            sh.set(7, 1, Cell { value: Value::Number(150.0), formula: Some("=SUBTOTAL(109,B3:B7)".into()) });
            sh.set(8, 0, Cell { value: Value::Text("总计".into()), formula: None });
            sh.set(8, 1, Cell { value: Value::Number(150.0), formula: Some("=_xlfn.AGGREGATE(9,5,B3:B7)".into()) });
            sh.set(9, 0, Cell { value: Value::Text("Total".into()), formula: None });
            sh.set(9, 1, Cell { value: Value::Number(150.0), formula: None });
            // Row 10 is blank; row 11 is separate block below blank row
            sh.set(11, 0, Cell { value: Value::Text("备注".into()), formula: None });
        }
        assert_eq!(
            wb.expanded_ordinary_autofilter_range(0, (1, 0, 4, 1)),
            (1, 0, 6, 1),
            "must absorb rows 5..=6, exclude trailing SUBTOTAL/AGGREGATE/Total rows 7..=9, and not cross blank row 10"
        );

        // 2. Vertical merges below filter.range.2 are kept intact and never split mid-merge.
        let mut sh_m = Sheet::new("Merges");
        sh_m.set(0, 0, Cell { value: Value::Text("Code".into()), formula: None });
        sh_m.set(1, 0, Cell { value: Value::Text("X".into()), formula: None });
        sh_m.set(2, 0, Cell { value: Value::Text("Y".into()), formula: None });
        sh_m.merges.push((2, 0, 4, 0)); // rows 2..=4 vertically merged; rows 3..=4 have empty slave cells
        sh_m.set(5, 0, Cell { value: Value::Text("Z".into()), formula: None });
        assert_eq!(
            expanded_ordinary_autofilter_range(&sh_m, (0, 0, 1, 0), &[]),
            (0, 0, 5, 0),
            "vertical merge anchor on row 2 must keep rows 2..=4 intact and continue to contiguous row 5"
        );

        // 3. Structured Table filter never expands; ordinary filter stops before downstream Table or Pivot.
        let mut wb_tp = Workbook::new_blank();
        {
            let sh = &mut wb_tp.sheets[0];
            for r in 0..=8u32 {
                sh.set(r, 0, Cell { value: Value::Text(format!("R{r}").into()), formula: None });
            }
            sh.tables.push(Table {
                name: "DownTbl".into(),
                display: "DownTbl".into(),
                range: (5, 0, 7, 1),
                columns: vec!["K".into(), "V".into()],
                column_ids: vec![1, 2],
                header_row: true,
                ..Default::default()
            });
        }
        // Table's own filter range returns unchanged even though row 8 is contiguous below it.
        assert_eq!(
            wb_tp.expanded_ordinary_autofilter_range(0, (5, 0, 7, 1)),
            (5, 0, 7, 1)
        );
        // Ordinary filter above table expands to row 4 and stops before table starting at row 5.
        assert_eq!(
            wb_tp.expanded_ordinary_autofilter_range(0, (0, 0, 2, 0)),
            (0, 0, 4, 0)
        );
        // External pivot starting at row 4 stops ordinary filter at row 3.
        let sid = wb_tp.sheets[0].identity;
        wb_tp.external_pivots.push(ExternalPivot::stub_for_test(
            sid,
            "PivotStub".into(),
            "xl/pivotTables/pivotTable1.xml".into(),
            (4, 0, 4, 0),
        ));
        assert_eq!(
            wb_tp.expanded_ordinary_autofilter_range(0, (0, 0, 2, 0)),
            (0, 0, 3, 0)
        );

        // 4. reapply_sheet_filters expands active ordinary filter across contiguous rows,
        // while keeping inactive ordinary filter untouched (clean no-op).
        let mut wb_re = Workbook::new_blank();
        {
            let sh = &mut wb_re.sheets[0];
            sh.set(0, 0, Cell { value: Value::Text("Key".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("Tag".into()), formula: None });
            for (r, k, t) in [(1u32, "Keep", "X"), (2, "Drop", "X"), (3, "NewDrop", "X"), (4, "Keep", "Y")] {
                sh.set(r, 0, Cell { value: Value::Text(k.into()), formula: None });
                sh.set(r, 1, Cell { value: Value::Text(t.into()), formula: None });
            }
            sh.filter = Some(Filter::new(0, 0, 2, 1));
            sh.filter_dirty = false;
        }
        assert_eq!(wb_re.reapply_sheet_filters(0), Some((0, false)));
        assert_eq!(wb_re.sheets[0].filter.as_ref().unwrap().range, (0, 0, 2, 1));
        assert!(!wb_re.sheets[0].filter_dirty);

        wb_re.sheets[0]
            .filter
            .as_mut()
            .unwrap()
            .allows
            .insert(0, ["Keep".to_owned()].into_iter().collect());
        assert_eq!(wb_re.reapply_sheet_filters(0), Some((2, true)));
        assert_eq!(wb_re.sheets[0].filter.as_ref().unwrap().range, (0, 0, 4, 1));
        assert!(wb_re.sheets[0].hidden_rows.contains(&2));
        assert!(wb_re.sheets[0].hidden_rows.contains(&3));
        assert!(!wb_re.sheets[0].hidden_rows.contains(&1));
        assert!(!wb_re.sheets[0].hidden_rows.contains(&4));

        // 5. apply_cell_filter_for_range preserves existing other-column criteria when expanding downward.
        wb_re.sheets[0].set(5, 0, Cell { value: Value::Text("Keep".into()), formula: None });
        wb_re.sheets[0].set(5, 1, Cell { value: Value::Text("X".into()), formula: None });
        let expanded = wb_re.expanded_ordinary_autofilter_range(0, (0, 0, 4, 1));
        assert_eq!(expanded, (0, 0, 5, 1));
        wb_re
            .apply_cell_filter_for_range(0, expanded, None, 1, |f| {
                f.allows.insert(1, ["X".to_owned()].into_iter().collect());
            })
            .expect("expand + filter col 1");
        let f_after = wb_re.sheets[0].filter.as_ref().unwrap();
        assert_eq!(f_after.range, (0, 0, 5, 1));
        assert_eq!(
            f_after.allows.get(&0),
            Some(&["Keep".to_owned()].into_iter().collect()),
            "other-column filter on col 0 must survive downward expansion"
        );
        assert!(wb_re.sheets[0].hidden_rows.contains(&4), "row 4 (Tag=Y) must be hidden");
        assert!(!wb_re.sheets[0].hidden_rows.contains(&5), "row 5 (Keep, X) must stay visible");

        // 6. merge_hidden_with_user_hidden: zero-op outside range, exact clamped union inside range.
        let mut user_h = HiddenIndices::new();
        user_h.insert_range(2, 4);
        user_h.insert_range(10, 12);
        let other_h = HiddenIndices::from_intervals([(5, 6)]);
        assert_eq!(
            merge_hidden_with_user_hidden(Some(other_h.clone()), &user_h, 5, 9),
            Some(other_h.clone()),
            "non-intersecting hidden_rows_user must return other_hidden unchanged"
        );
        assert_eq!(
            merge_hidden_with_user_hidden(None, &user_h, 5, 9),
            None
        );
        let merged = merge_hidden_with_user_hidden(Some(other_h), &user_h, 3, 10).unwrap();
        assert_eq!(merged.intervals(), &[(3, 6), (10, 10)]);
    }

    #[test]
    fn advanced_filter_rejects_unknown_criteria_before_copy_or_hide() {
        let mut sh = Sheet::new("List");
        let text = |s: &str| Cell { value: Value::text(s), formula: None };
        sh.set(0, 0, text("Dept"));
        sh.set(0, 1, text("Amount"));
        sh.set(1, 0, text("a"));
        sh.set(2, 0, text("b"));
        sh.set(1, 1, Cell { value: Value::Number(10.), formula: None });
        sh.set(2, 1, Cell { value: Value::Number(20.), formula: None });
        sh.set(0, 3, text("Deppt"));
        sh.set(1, 3, text("a"));
        sh.set(0, 4, text("Amount"));
        sh.set(1, 4, text(">0"));
        sh.set(2, 6, text("keep"));
        sh.hidden_rows.insert(2);
        let list = (0, 0, 2, 1);
        let hidden = sh.hidden_rows.clone();
        let filter_dirty = sh.filter_dirty;
        for criteria in [Some((0, 3, 1, 3)), Some((0, 3, 1, 4))] {
            let err = plan_advanced_filter_copy(&sh, list, criteria, (0, 6), false).unwrap_err();
            assert!(err.contains("D1") && err.contains("Deppt"), "{err}");
            for dest in [Some((0, 6)), None] {
                assert_eq!(advanced_filter(&mut sh, list, criteria, dest, false).unwrap_err(), err);
                assert_eq!(sh.value(0, 6), Value::Empty);
                assert_eq!(sh.value(2, 6), Value::text("keep"));
                assert_eq!(sh.hidden_rows, hidden);
                assert_eq!(sh.filter_dirty, filter_dirty);
            }
        }
        // A later OR branch with a missing header must also reject the entire request.
        sh.remove(0, 3);
        sh.remove(1, 3);
        sh.set(2, 3, Cell { value: Value::Empty, formula: Some("=A2".into()) });
        let err = plan_advanced_filter_copy(&sh, list, Some((0, 3, 2, 4)), (0, 6), true).unwrap_err();
        assert!(err.contains("D1") && err.contains("为空"), "{err}");
    }

    #[test]
    fn advanced_filter_keeps_empty_criteria_formula_values_and_unique_only() {
        let mut sh = Sheet::new("List");
        let text = |s: &str| Cell { value: Value::text(s), formula: None };
        sh.set(0, 0, text("Dept"));
        sh.set(1, 0, text("a"));
        sh.set(2, 0, text("b"));
        sh.set(3, 0, text("b"));
        sh.set(0, 3, text("Unused"));
        sh.set(0, 4, text(" dept "));
        let list = (0, 0, 3, 0);
        let criteria = Some((0, 3, 1, 4));
        let rows = |sh: &Sheet, criteria, unique| {
            eval_advanced_filter_matches(sh, list, criteria, unique).unwrap().rows
        };
        assert_eq!(rows(&sh, None, true), vec![1, 2]);
        assert_eq!(rows(&sh, criteria, false), vec![1, 2, 3]);
        sh.set(1, 4, Cell { value: Value::text(""), formula: Some("=\"\"".into()) });
        assert_eq!(rows(&sh, criteria, false), vec![1, 2, 3]);
        sh.set(1, 4, Cell { value: Value::text("b"), formula: Some("=A3".into()) });
        assert_eq!(rows(&sh, criteria, false), vec![2, 3]);
        assert_eq!(rows(&sh, criteria, true), vec![2]);
    }

    #[test]
    fn advanced_filter_copies_merged_fields_through_intent_direct_and_unique_paths() {
        let mut wb = crate::Workbook::new_blank();
        let sid = wb.styles.intern(crate::style::CellStyle { bold: true, ..Default::default() });
        let sh = wb.sheet_mut(0);
        let txt = |s: &str| Cell { value: Value::text(s), formula: None };
        let amount = |n| Cell { value: Value::Number(n), formula: None };
        for col in [0, 3] {
            sh.set(0, col, txt("Dept"));
            sh.set(0, col + 1, txt("Amount"));
            sh.set(1, col, txt("a"));
        }
        sh.set(1, 1, amount(10.0));
        sh.set(2, 1, amount(20.0));
        sh.set(1, 4, txt(">15"));
        sh.set_style(1, 0, sid);
        sh.merges.push((1, 0, 2, 0));
        let list = (0, 0, 2, 1);
        let criteria = Some((0, 3, 1, 4));
        let plan = plan_advanced_filter_copy(sh, list, criteria, (0, 6), false).unwrap();
        assert_eq!(plan.matched_rows, [2]);
        let (intent, format_change, _) = build_advanced_filter_copy_intent(sh, 0, &plan);
        assert!(format_change);
        assert_eq!(intent.writes[2].cell.as_ref(), Some(&txt("a")));
        assert_eq!(intent.writes[2].style, Some(crate::tx::PasteStyleWrite::Id(sid)));
        assert_eq!(sh.value(1, 6), Value::Empty);
        let check = |sheet: &Sheet| {
            assert_eq!(sheet.value(0, 6), Value::text("Dept"));
            assert_eq!(sheet.value(1, 6), Value::text("a"));
            assert_eq!(sheet.style_of(1, 6), sid);
            assert_eq!(sheet.value(1, 7), Value::Number(20.0));
            assert_eq!(sheet.value(2, 0), Value::Empty);
        };
        let mut direct = sh.clone();
        advanced_filter(&mut direct, list, criteria, Some((0, 6)), false).unwrap();
        check(&direct);

        let commit = crate::tx::WorkbookTx::execute_with_label(
            &mut wb,
            crate::tx::TxIntent::SheetPaste(Box::new(intent)),
            Some("高级筛选".into()),
            (0, 0, 6),
        )
        .unwrap();
        check(wb.sheet(0));
        let mut undo = crate::undo::UndoStack::default();
        undo.push_tx(commit);
        assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
        let sh = wb.sheet_mut(0);
        assert_eq!(sh.value(1, 6), Value::Empty);
        assert_eq!(sh.style_of(1, 6), 0);

        // 第一条命中来自合并区域的从格，后续值相同的独立记录应被去重。
        sh.set(3, 0, txt("a"));
        sh.set(3, 1, amount(20.0));
        let unique = plan_advanced_filter_copy(sh, (0, 0, 3, 1), criteria, (0, 6), true).unwrap();
        assert_eq!(unique.matched_rows, [2]);
        assert_eq!(apply_advanced_filter_copy(sh, &unique).matched, 1);
        check(sh);
        assert_eq!(sh.value(2, 6), Value::Empty);
    }

    #[test]
    fn m9_c3_advanced_filter_resolves_vertical_merges_and_clears_target_rich() {
        let mut sh = Sheet::new("AdvMerge");
        // Header row 0: Region | Item
        sh.set(0, 0, Cell { value: Value::Text("Region".into()), formula: None });
        sh.set(0, 1, Cell { value: Value::Text("Item".into()), formula: None });
        // Rows 1..=2 merged vertically on col 0 with anchor "East"
        sh.set(1, 0, Cell { value: Value::Text("East".into()), formula: None });
        sh.set(1, 1, Cell { value: Value::Text("Apple".into()), formula: None });
        sh.set(2, 1, Cell { value: Value::Text("Apple".into()), formula: None }); // duplicate of row 1 once merge resolved!
        sh.merges.push((1, 0, 2, 0));
        // Rows 3..=4 merged vertically on col 0 with anchor "East"
        sh.set(3, 0, Cell { value: Value::Text("East".into()), formula: None });
        sh.set(3, 1, Cell { value: Value::Text("Banana".into()), formula: None });
        sh.merges.push((3, 0, 4, 0));
        // Row 5: "West" / "Apple"
        sh.set(5, 0, Cell { value: Value::Text("West".into()), formula: None });
        sh.set(5, 1, Cell { value: Value::Text("Apple".into()), formula: None });
        // Criteria in D1:D2 -> Region = East
        sh.set(0, 3, Cell { value: Value::Text("Region".into()), formula: None });
        sh.set(1, 3, Cell { value: Value::Text("East".into()), formula: None });

        // 1. Without unique_only: rows 1, 2 (slave of East!), 3, 4 (slave of East!) all match; row 5 does not.
        let plan_all = plan_advanced_filter_copy(&sh, (0, 0, 5, 1), Some((0, 3, 1, 3)), (0, 6), false)
            .expect("plan_all");
        assert_eq!(plan_all.matched_rows, vec![1, 2, 3, 4]);

        // 2. With unique_only: row 2 ("East", "Apple") duplicates row 1 and is dropped;
        //    row 3 ("East", "Banana") and row 4 ("East", "") remain unique.
        let plan_uniq = plan_advanced_filter_copy(&sh, (0, 0, 5, 1), Some((0, 3, 1, 3)), (0, 6), true)
            .expect("plan_uniq");
        assert_eq!(plan_uniq.matched_rows, vec![1, 3, 4]);

        // 3. Target rich text is flagged in `build_advanced_filter_copy_intent` and cleared by `apply_advanced_filter_copy`.
        sh.set(1, 6, Cell { value: Value::Text("Old".into()), formula: None });
        sh.rich.insert((1, 6), vec![crate::richtext::RichRun::plain("Old")]);
        let (intent, _any_style, clears_rich) = build_advanced_filter_copy_intent(&sh, 0, &plan_uniq);
        assert!(clears_rich);
        assert!(intent.writes.iter().all(|w| matches!(w.rich, crate::tx::PasteRichWrite::Clear)));
        apply_advanced_filter_copy(&mut sh, &plan_uniq);
        assert!(!sh.rich.contains_key(&(1, 6)), "apply_advanced_filter_copy must clear stale rich runs");
        assert!(sh.rich_dirty);
    }

    #[test]
    fn perf_stalls_long_advanced_filter_matches_a_row_by_row_reading() {
        use std::sync::atomic::AtomicBool;
        let text = |s: String| Cell { value: Value::text(s), formula: None };
        let number = |n: u32| Cell { value: Value::Number(f64::from(n)), formula: None };
        let last = ADV_FILTER_PARALLEL_ROWS + 3_001;
        let mut sh = Sheet::new("List");
        sh.set(0, 0, text("Name".into()));
        sh.set(0, 1, text("Amount".into()));
        for r in 1..=last {
            if r % 11 != 0 {
                sh.set(r, 0, text(format!("n{}", r % 701)));
            }
            sh.set(r, 1, if r % 13 == 0 { text((r % 90).to_string()) } else { number(r * 7 % 160) });
        }
        // A merge across the place where two threads meet, whatever their number.
        for at in (900..last - 40).step_by(500) {
            sh.merge_range(at, 0, at + 30, 0);
        }
        sh.set(0, 4, text("Name".into()));
        sh.set(0, 5, text("Amount".into()));
        sh.set(1, 5, text(">100".into()));
        sh.set(2, 4, text("n5".into()));
        let owner = |r: u32| {
            let at = r.saturating_sub(900) / 500 * 500 + 900;
            if r >= 900 && at < last - 40 && r <= at + 30 { at } else { r }
        };
        let list = (0, 0, last, 1);
        for (crit, unique) in [(None, false), (None, true), (Some((0, 4, 2, 5)), false), (Some((0, 4, 2, 5)), true)] {
            let mut seen = HashSet::new();
            let expected: Vec<u32> = (1..=last)
                .filter(|&r| {
                    let (name, amount) = (sh.value(owner(r), 0), sh.value(r, 1));
                    crit.is_none()
                        || matches!(amount, Value::Number(n) if n > 100.)
                        || name.display() == "n5"
                })
                .filter(|&r| !unique || seen.insert((sh.value(owner(r), 0).display(), sh.value(r, 1).display())))
                .collect();
            let never = AtomicBool::new(false);
            let found = find_advanced_filter_matches(&sh, list, crit, unique, &never).unwrap().unwrap();
            assert_eq!(found.total, last as usize);
            assert!(found.rows == expected, "{crit:?} {unique}: {} {}", found.rows.len(), expected.len());
            let (report, hidden) = advanced_filter_hidden(&found, list);
            assert_eq!(report.matched, expected.len());
            let kept: HashSet<u32> = expected.into_iter().collect();
            assert!((0..=last + 1).all(|r| hidden.contains(&r) == ((1..=last).contains(&r) && !kept.contains(&r))));
            let stop = AtomicBool::new(true);
            assert_eq!(find_advanced_filter_matches(&sh, list, crit, unique, &stop), Ok(None));
        }
    }

    #[test]
    fn timed_filter_matches_fractional_seconds_across_index_threshold_and_epoch() {
        use crate::model::DateSystem::{D1900, D1904};
        // Literal decimal forms exercise ordinary 15-digit OOXML cache values.
        for (clock, serial) in [
            (DateClock::Second(9, 0, 30), 45292.3753472222_f64),
            (DateClock::Minute(9, 30), 45292.3958333333),
            (DateClock::Second(23, 59, 59), 45292.9999884259),
        ] {
            let imported = [DateGroupItem {
                year: 2024,
                month: Some(1),
                day: Some(1),
                clock,
            }];
            let matcher = DateGroupMatcher::new(&imported);
            assert!(matcher.matches_serial(D1900, serial), "{clock:?} {serial}");
            assert!(!matcher.matches_serial(D1900, serial - 0.001 / 86400.0));
        }
        for sys in [D1900, D1904] {
            let midnight = crate::formula::functions::date_to_serial_in(sys, 2024, 1, 1).unwrap();
            let at = |sec: f64| midnight + (9.0 * 3600.0 + sec) / 86400.0;
            for len in [1usize, 8, 9, 64] {
                for (clock, seconds) in [
                    (DateClock::Hour(9), 3600.0),
                    (DateClock::Minute(9, 0), 60.0),
                    (DateClock::Second(9, 0, 0), 1.0),
                ] {
                    let mut groups = vec![DateGroupItem {
                        year: 2024,
                        month: Some(1),
                        day: Some(1),
                        clock,
                    }];
                    for k in 1..len {
                        groups.push(DateGroupItem {
                            year: 2100 + k as i32,
                            month: None,
                            day: None,
                            clock: DateClock::Unspecified,
                        });
                    }
                    let matcher = DateGroupMatcher::new(&groups);
                    assert!(matcher.matches(2024, 1, 1));
                    assert!(!matcher.matches(2024, 1, 2));
                    for (t, wanted) in [
                        (-0.001, false),
                        (0.0, true),
                        (0.9, true),
                        (seconds - 0.001, true),
                        (seconds, false),
                        (seconds + 0.001, false),
                    ] {
                        assert_eq!(
                            matcher.matches_serial(sys, at(t)),
                            wanted,
                            "{sys:?} {clock:?}/{len} @ {t}"
                        );
                    }
                    assert!(!matcher.matches_serial(sys, at(0.) + 1.));
                    groups.push(DateGroupItem {
                        year: 2024,
                        month: Some(1),
                        day: Some(1),
                        clock: DateClock::Unspecified,
                    });
                    assert!(DateGroupMatcher::new(&groups).matches_serial(sys, at(seconds + 1.)));
                }
            }
        }
    }
}
