//! 公式重算调度、依赖图构建、后台重算轮询、公式追踪与筛选可见性重算（独立窄接口模块）。
//!
//! 约束：
//! - 本模块生产代码严禁出现 `SheetApp` 标识符，仅依赖窄状态视图 [`RecalcSchedCtx`] 与窄门面
//!   [`RecalcSchedHost`]；
//! - 所有写操作仅接收 `host: &mut impl RecalcSchedHost`，内部短生命周期借用 `host.ctx_mut()`，
//!   在调用宿主回调（外链同步、AI 重算通知、协作广播、切换视图等）前释放，避免双 `&mut self` 冲突；
//! - 保留 `wb` 字段名以确保既有 `wb.sheet_mut(` 裸写计数与 `arch_guard_tests` 棘轮 1:1 严格对齐。

use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::TryRecvError;
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui;
use sheetcore::formula::deps::{CellKey, Deps};
use sheetcore::model::{cell_name, CellRef, Workbook};

use crate::doc_session::{DocAnalysisState, DocCalcState};
use crate::document_tasks::{ApplyOutcome, CalculatedSnapshot, DocumentTasks, StructuralCalculation};
use crate::{filter_choices, open_formulas, OpenMsg};

/// Whether this document can publish the values currently visible to the UI.
/// Use immediately before taking the snapshot or reading the selected cells.
/// Workers send results to the UI thread, which checks their generation before
/// adoption. A queued result still belongs to the pending state.
#[derive(Clone, Copy)]
pub(crate) enum CalculationReadiness {
    Ready,
    ManualCache,
    Pending,
    NeedsRecalculation,
}

impl CalculationReadiness {
    pub(crate) fn blocking_reason(self) -> Option<&'static str> {
        match self {
            Self::Ready | Self::ManualCache => None,
            Self::Pending => Some(crate::i18n::pick(
                "公式正在计算，请在计算完成后重试",
                "Formulas are still being calculated. Try again when calculation finishes.",
            )),
            Self::NeedsRecalculation => Some(crate::i18n::pick(
                "公式结果尚未更新，请按 F9 重新计算后重试",
                "Formula results are out of date. Press F9 to recalculate and try again.",
            )),
        }
    }
}

pub(crate) fn calculation_readiness(
    wb: &Workbook,
    calc: &DocCalcState,
    tasks: &DocumentTasks,
) -> CalculationReadiness {
    if calc.manual_calc || wb.calc_manual {
        CalculationReadiness::ManualCache
    } else if tasks.has_pending_calculation(calc.deps_pending)
        || calc.bg_recalc_rx.is_some()
        || (tasks.recalc_cancel.is_some() && tasks.open_rx.is_some())
    {
        CalculationReadiness::Pending
    } else if wb.calc_pending || tasks.recalc_cancel.is_some() {
        // No worker is scheduled by this flag alone, e.g. after an incomplete calculation.
        CalculationReadiness::NeedsRecalculation
    } else {
        CalculationReadiness::Ready
    }
}

/// Evaluate an owned open snapshot. Offline BIFF8 inputs are temporary and
/// must not become live links in the workbook returned to the document.
pub(crate) fn calculate_open_snapshot(
    mut snapshot: Workbook,
    inputs: Vec<sheetcore::xlinks::ExternalBook>,
    dirty: Option<(&Deps, &[CellKey])>,
    cancel: &AtomicBool,
) -> Option<Workbook> {
    let live_links = (!inputs.is_empty()).then(|| std::mem::replace(&mut snapshot.links, inputs));
    let completed = match dirty {
        Some((deps, seeds)) => sheetcore::formula::recalc_dirty_cancelable(
            &mut snapshot, deps, seeds, cancel,
        ),
        None => sheetcore::formula::recalc_all_force_impl(&mut snapshot, Some(cancel), None),
    };
    let runtime_cycles = sheetcore::formula::take_cycle_cells();
    if !completed || cancel.load(Ordering::Relaxed) { return None; }
    if let Some(links) = live_links {
        snapshot.links = links;
    }
    crate::diagnostic_cache::stage_workbook_calc_cycles(
        &snapshot,
        dirty.is_none(),
        None,
        dirty.map(|(_, seeds)| seeds.to_vec()).unwrap_or_default(),
        runtime_cycles,
    );
    Some(snapshot)
}

/// 结构变更后的公式重算规划。
pub(crate) enum StructuralRecalc {
    Full,
    Local(Vec<CellKey>),
    Background(usize, sheetcore::structural::Structural, bool),
}

/// 公式重算调度所需的最小可变状态视图。
///
/// 保留 `wb` 字段名以便 `arch_guard_tests` 持续追踪存量 `wb.sheet_mut(` 计数。
pub(crate) struct RecalcSchedCtx<'a> {
    pub(crate) wb: &'a mut Workbook,
    pub(crate) sheet_idx: usize,
    pub(crate) sel: &'a mut (u32, u32),
    pub(crate) sel_end: &'a mut (u32, u32),
    pub(crate) extra_sel: &'a mut Vec<(u32, u32, u32, u32)>,
    pub(crate) nav_rect: &'a mut Option<(u32, u32, u32, u32)>,
    pub(crate) doc_gen: &'a mut u64,
    pub(crate) doc_uid: u64,
    pub(crate) wb_epoch: u64,
    pub(crate) tasks: &'a mut DocumentTasks,
    pub(crate) calc: &'a mut DocCalcState,
    pub(crate) analysis: &'a mut DocAnalysisState,
    pub(crate) cf_stats_gen: &'a mut u64,
    pub(crate) status: &'a mut String,
    pub(crate) joined_doc: bool,
    pub(crate) in_snapshot: bool,
    pub(crate) room_lost: bool,
    pub(crate) shared_cell_generation: &'a mut Option<(u64, u64)>,
}

/// 公式重算调度对应用宿主的窄回调门面。
pub(crate) trait RecalcSchedHost {
    fn processing_parked_book(&self) -> bool { false }
    fn ctx_mut(&mut self) -> RecalcSchedCtx<'_>;

    fn sel_rects(&self) -> Vec<(u32, u32, u32, u32)>;
    fn sel_rect(&self) -> (u32, u32, u32, u32);
    fn only_shared_cell_edits(&self) -> bool;
    fn is_delegated_collab_client(&self) -> bool;
    fn advance_pending_outbox_coverage_gen(&mut self, _prev_gen: u64, _next_gen: u64) {}

    fn sync_xlinks_from_open_tabs_inline(&mut self) -> Vec<String>;
    fn ai_recalculated(&mut self, gen_at: u64);
    fn broadcast_cells(&mut self, keys: &[(usize, u32, u32)]);
    fn push_goto_history(&mut self, si: usize, r: u32, c: u32);
    fn switch_sheet_view(&mut self, idx: usize) -> bool;
    fn ensure_visible(&mut self);
    fn filter_selectable_rects_on(
        &self,
        _sheet: usize,
        rects: Vec<(u32, u32, u32, u32)>,
    ) -> (Vec<(u32, u32, u32, u32)>, bool) {
        (rects, false)
    }
    fn block_selection(&mut self) {}
}

// ============================================================================
// 1. Large Workbook / Deps Background Disposal & Footprint Guards
// ============================================================================

#[cfg(all(windows, not(debug_assertions)))]
unsafe extern "C" {
    fn mi_collect(force: bool);
}

#[inline]
pub(crate) fn ensure_worker_heap_collect_hook() {
    static HOOK: std::sync::Once = std::sync::Once::new();
    HOOK.call_once(|| {
        sheetcore::formula::set_worker_idle_hook(collect_current_thread_heap);
    });
}

#[inline]
pub(crate) fn collect_current_thread_heap() {
    ensure_worker_heap_collect_hook();
    #[cfg(all(windows, not(debug_assertions)))]
    unsafe {
        mi_collect(true);
    }
}

#[inline]
pub(crate) fn collect_current_thread_heap_light() {
    ensure_worker_heap_collect_hook();
    #[cfg(all(windows, not(debug_assertions)))]
    unsafe {
        mi_collect(false);
    }
}

static DISPOSED: AtomicUsize = AtomicUsize::new(0);

fn dispose_and_collect(value: Box<dyn Send>) {
    drop(value);
    DISPOSED.fetch_add(1, Ordering::Relaxed);
    collect_current_thread_heap();
    sheetcore::formula::request_worker_heap_collect();
}

struct CollectHeapOnDrop;

impl Drop for CollectHeapOnDrop {
    fn drop(&mut self) {
        collect_current_thread_heap();
        sheetcore::formula::request_worker_heap_collect();
    }
}

/// Lightweight RAII guard that runs `collect_current_thread_heap()` (`mi_collect(true)` on
/// Windows release) when a spawned worker thread exits or unwinds, reclaiming thread-local and
/// abandoned mimalloc segments without spuriously waking formula pool workers.
pub(crate) struct CollectThreadHeapGuard;

impl Drop for CollectThreadHeapGuard {
    fn drop(&mut self) {
        collect_current_thread_heap();
    }
}

mod workers;
pub(crate) use workers::{BookJob, BookSchedule, bg_calc_worker_pool, calc_worker_pool, large_autosave_pool, save_worker_pool};
pub(crate) use workers::{Workload, cancel_queued, workload};
#[cfg(test)]
use workers::WorkerPool;

type BuiltGraph = (u64, u64, u64, Box<Deps>);

/// Replacing a receiver invalidates its computation, including on structure changes and rejoin.
pub(crate) struct DependencyBuild {
    rx: std::sync::mpsc::Receiver<BuiltGraph>,
    cancel: Arc<AtomicBool>,
}

impl DependencyBuild {
    pub(crate) fn new(rx: std::sync::mpsc::Receiver<BuiltGraph>, cancel: Arc<AtomicBool>) -> Self {
        Self { rx, cancel }
    }

    pub(crate) fn try_recv(&self) -> Result<BuiltGraph, TryRecvError> { self.rx.try_recv() }
}

impl Drop for DependencyBuild {
    fn drop(&mut self) {
        workers::cancel_queued(&self.cancel);
        if let Ok((_, _, _, deps)) = self.rx.try_recv() {
            drop_large_deps_and_collect(deps.into());
        }
    }
}

/// Own the thread handle so dropping a window or unwinding a backup always
/// restores the original thread, even when disposal runs on another worker.
pub(crate) struct ThreadPriorityGuard {
    #[cfg(windows)]
    thread: std::os::windows::io::OwnedHandle,
}

impl ThreadPriorityGuard {
    #[cfg(windows)]
    fn adjust(priority: i32) -> Option<Self> {
        use std::os::windows::io::{FromRawHandle, OwnedHandle};
        use windows_sys::Win32::{
            Foundation::DuplicateHandle,
            System::Threading::{
                GetCurrentProcess, GetCurrentThread, GetThreadPriority, SetThreadPriority,
                THREAD_PRIORITY_NORMAL, THREAD_SET_INFORMATION,
            },
        };
        // SAFETY: the pseudo-handles belong to this process. DuplicateHandle
        // returns a new non-inherited handle owned solely by the guard.
        unsafe {
            let thread = GetCurrentThread();
            if GetThreadPriority(thread) != THREAD_PRIORITY_NORMAL {
                return None;
            }
            let process = GetCurrentProcess();
            let mut handle = std::ptr::null_mut();
            if DuplicateHandle(process, thread, process, &mut handle, THREAD_SET_INFORMATION, 0, 0) == 0 {
                return None;
            }
            let owned = OwnedHandle::from_raw_handle(handle);
            if SetThreadPriority(thread, priority) == 0 {
                return None;
            }
            Some(Self { thread: owned })
        }
    }

    pub(crate) fn automatic_backup() -> Option<Self> {
        #[cfg(windows)]
        return Self::adjust(windows_sys::Win32::System::Threading::THREAD_PRIORITY_BELOW_NORMAL);
        #[cfg(not(windows))]
        None
    }

    pub(crate) fn shared_autosave() -> Option<Self> {
        #[cfg(windows)]
        return Self::adjust(windows_sys::Win32::System::Threading::THREAD_PRIORITY_ABOVE_NORMAL);
        #[cfg(not(windows))]
        None
    }
}

#[cfg(windows)]
impl Drop for ThreadPriorityGuard {
    fn drop(&mut self) {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::Threading::{SetThreadPriority, THREAD_PRIORITY_NORMAL};
        // SAFETY: the owned handle remains valid until after drop completes.
        unsafe { SetThreadPriority(self.thread.as_raw_handle(), THREAD_PRIORITY_NORMAL); }
    }
}

#[cfg(windows)]
#[test]
fn autosave_priority_is_local_to_one_operation_even_on_unwind() {
    let _env = crate::test_env::TestEnv::new("autosave-thread-priority");
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, GetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
        THREAD_PRIORITY_BELOW_NORMAL, THREAD_PRIORITY_NORMAL,
    };
    let current = || unsafe { GetThreadPriority(GetCurrentThread()) };
    assert_eq!(current(), THREAD_PRIORITY_NORMAL);
    let mut pace = crate::doc_io::save::AutosavePace::default();
    for _ in 0..3 {
        pace.prioritize_window(true);
        assert_eq!(current(), THREAD_PRIORITY_ABOVE_NORMAL);
        assert!(ThreadPriorityGuard::automatic_backup().is_none());
    }
    pace.prioritize_window(false);
    assert_eq!(current(), THREAD_PRIORITY_NORMAL);
    pace.prioritize_window(true);
    std::thread::spawn(move || drop(pace)).join().unwrap();
    assert_eq!(current(), THREAD_PRIORITY_NORMAL);
    let mut observed = None;
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = ThreadPriorityGuard::automatic_backup();
        observed = Some(current());
        panic!("simulate failed backup");
    }));
    assert!(result.is_err());
    assert_eq!(observed, Some(THREAD_PRIORITY_BELOW_NORMAL));
    assert_eq!(current(), THREAD_PRIORITY_NORMAL);
}

fn set_background_thread_priority() {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
        };
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
}

#[cfg(test)]
pub(crate) static DISPOSED_LARGE_WORKBOOKS: AtomicUsize = AtomicUsize::new(0);
#[cfg(test)]
pub(crate) static DISPOSED_BASE_PACKAGE_WORKBOOKS: AtomicUsize = AtomicUsize::new(0);
#[cfg(test)]
pub(crate) static DISPOSED_PENDING_RETAIN_WORKBOOKS: AtomicUsize = AtomicUsize::new(0);
#[cfg(test)]
pub(crate) static DISPOSED_LARGE_DEPS: AtomicUsize = AtomicUsize::new(0);

// Cached formula results can replace a large audit snapshot during first paint.
// Keep the UI nonblocking without retaining an unbounded queue of old workbooks.
pub(crate) fn disposal_worker() -> &'static std::sync::mpsc::SyncSender<Box<dyn Send>> {
    static WORKER: std::sync::OnceLock<std::sync::mpsc::SyncSender<Box<dyn Send>>> =
        std::sync::OnceLock::new();
    WORKER.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel(32);
        let _ = std::thread::Builder::new()
            .name("cellan-disposal".into())
            .spawn(move || {
                set_background_thread_priority();
                for value in rx {
                    dispose_and_collect(value);
                }
            });
        tx
    })
}

fn dispose_large(value: Box<dyn Send>) {
    use std::sync::mpsc::TrySendError;
    match disposal_worker().try_send(value) {
        Ok(()) => {}
        Err(TrySendError::Full(value) | TrySendError::Disconnected(value)) => {
            if let Err(_) = bg_calc_worker_pool().submit(move || dispose_and_collect(value)) {
                collect_current_thread_heap_light();
            }
        }
    }
}

pub(crate) fn dispose_large_value<T: Send + 'static>(value: T) {
    dispose_large(Box::new(value));
}

pub(crate) const LARGE_WORKBOOK_DISPOSAL_CELLS: usize = 32_768;

#[inline]
pub(crate) fn drop_large_sheets_and_collect(sheets: Vec<sheetcore::Sheet>) {
    let total_cells: usize = sheets.iter().map(|s| s.len()).sum();
    if total_cells >= LARGE_WORKBOOK_DISPOSAL_CELLS {
        #[cfg(test)]
        DISPOSED_LARGE_WORKBOOKS.fetch_add(1, Ordering::Relaxed);
        dispose_large(Box::new(sheets));
    }
}

#[inline]
pub(crate) fn drop_large_workbook_and_collect(wb: Workbook) {
    let total_cells: usize = wb.sheets.iter().map(|s| s.len()).sum();
    let is_large = total_cells >= LARGE_WORKBOOK_DISPOSAL_CELLS;
    let has_base_package = wb.base_package.is_some();
    // A still-running retain write makes `BasePackage::drop` wait for it.
    let retain_pending = wb.has_pending_package_retain();
    if is_large || has_base_package || retain_pending {
        #[cfg(test)]
        {
            if is_large {
                DISPOSED_LARGE_WORKBOOKS.fetch_add(1, Ordering::Relaxed);
            }
            if has_base_package {
                DISPOSED_BASE_PACKAGE_WORKBOOKS.fetch_add(1, Ordering::Relaxed);
            }
            if retain_pending {
                DISPOSED_PENDING_RETAIN_WORKBOOKS.fetch_add(1, Ordering::Relaxed);
            }
        }
        dispose_large(Box::new(wb));
    }
}

#[inline]
pub(crate) fn drop_large_boxed_workbook_and_collect(wb: Box<Workbook>) {
    let total_cells: usize = wb.sheets.iter().map(|s| s.len()).sum();
    let is_large = total_cells >= LARGE_WORKBOOK_DISPOSAL_CELLS;
    let has_base_package = wb.base_package.is_some();
    // A still-running retain write makes `BasePackage::drop` wait for it.
    let retain_pending = wb.has_pending_package_retain();
    if is_large || has_base_package || retain_pending {
        #[cfg(test)]
        {
            if is_large {
                DISPOSED_LARGE_WORKBOOKS.fetch_add(1, Ordering::Relaxed);
            }
            if has_base_package {
                DISPOSED_BASE_PACKAGE_WORKBOOKS.fetch_add(1, Ordering::Relaxed);
            }
            if retain_pending {
                DISPOSED_PENDING_RETAIN_WORKBOOKS.fetch_add(1, Ordering::Relaxed);
            }
        }
        dispose_large(wb);
    }
}

#[inline]
pub(crate) fn drop_large_deps_and_collect(deps: Arc<Deps>) {
    if Arc::strong_count(&deps) == 1 && !deps.is_empty() {
        #[cfg(test)]
        DISPOSED_LARGE_DEPS.fetch_add(1, Ordering::Relaxed);
        dispose_large(Box::new(deps));
    }
}

#[inline]
pub(crate) fn replace_deps(slot: &mut Arc<Deps>, next: Arc<Deps>) {
    let old = std::mem::replace(slot, next);
    drop_large_deps_and_collect(old);
}

/// 批量粘贴/写入守卫：仅当编辑区域实际覆盖某张表的动态数组溢出区 / CSE 数组公式区（或存在迭代/未对齐旧数组）时才回退全簿重算。
pub(crate) fn bulk_edit_touches_spill_or_array_footprint(
    wb: &Workbook,
    keys: &[(usize, u32, u32)],
) -> bool {
    let any_spill_or_array = wb.sheets.iter().any(|s| {
        s.has_pending_spill_invalidation()
            || !s.spill_shapes.is_empty()
            || !s.spilled.is_empty()
            || !s.arrays.is_empty()
    });
    if !any_spill_or_array {
        return false;
    }
    if wb.calc_iterate && wb.sheets.iter().any(|s| !s.spill_shapes.is_empty()) {
        return true;
    }
    for s in &wb.sheets {
        if s.has_pending_spill_invalidation()
            || (s.spill_shapes.is_empty() && !s.spilled.is_empty())
        {
            return true;
        }
        for &(anchor, (r1, c1, r2, c2)) in &s.arrays {
            if (anchor.row, anchor.col) == (r1, c1)
                && (r1, c1) == (r2, c2)
                && !s.spill_shapes.contains_key(&anchor)
                && s.get(r1, c1).is_some_and(|c| c.formula.is_some())
            {
                continue;
            }
            if anchor.row != r1
                || anchor.col != c1
                || r2 < r1
                || c2 < c1
                || s.spill_shapes.get(&anchor)
                    != Some(&(
                        r2.saturating_sub(r1).saturating_add(1),
                        c2.saturating_sub(c1).saturating_add(1),
                    ))
            {
                return true;
            }
        }
    }
    let mut sheet_bbox: Vec<Option<(u32, u32, u32, u32)>> = vec![None; wb.sheets.len()];
    for &(si, r, c) in keys {
        if let Some(slot) = sheet_bbox.get_mut(si) {
            *slot = Some(match *slot {
                Some((r1, c1, r2, c2)) => (r1.min(r), c1.min(c), r2.max(r), c2.max(c)),
                None => (r, c, r, c),
            });
        }
    }
    for (si, bbox) in sheet_bbox.into_iter().enumerate() {
        let Some((br1, bc1, br2, bc2)) = bbox else {
            continue;
        };
        let sh = &wb.sheets[si];
        if sh.spill_shapes.is_empty() && sh.arrays.is_empty() {
            continue;
        }
        for (anchor, &(rows, cols)) in &sh.spill_shapes {
            if rows == 0 || cols == 0 {
                if anchor.row <= br2 && anchor.col <= bc2 {
                    return true;
                }
                continue;
            }
            let sr2 = anchor.row.saturating_add(rows.max(1).saturating_sub(1));
            let sc2 = anchor.col.saturating_add(cols.max(1).saturating_sub(1));
            if anchor.row <= br2 && sr2 >= br1 && anchor.col <= bc2 && sc2 >= bc1 {
                return true;
            }
        }
        for &(_, (ar1, ac1, ar2, ac2)) in &sh.arrays {
            if ar1 <= br2 && ar2 >= br1 && ac1 <= bc2 && ac2 >= bc1 {
                return true;
            }
        }
    }
    false
}

/// 将后台全量/单表重算完成的工作簿结果合入当前活工作簿，保留未改写的表元数据与保存状态。
pub(crate) fn apply_recalculated_workbook(wb: &mut Workbook, mut calculated: Workbook) {
    let staged_cycles = crate::diagnostic_cache::take_staged_workbook_calc_cycles(&calculated);
    // The callers have checked the document generation. A save can still
    // acknowledge sheet edits and adopt a new path during that generation.
    for (live, result) in wb.sheets.iter_mut().zip(&mut calculated.sheets) {
        if live.identity == result.identity {
            live.take_calculation(result);
            std::mem::swap(live, result);
        }
    }
    wb.adopt_runtime_cycles(&calculated);
    let old_sheets: Vec<_> = wb.sheets.drain(..).collect();
    wb.sheets = calculated.sheets;
    // An open worker also refreshes external caches. F9 can finish after a
    // successful Save As with the same document generation but an old base path.
    // In that case the live document already owns the rebased links and caches.
    if wb.path == calculated.path {
        wb.links = calculated.links;
    }
    wb.calc_pending = calculated.calc_pending;
    wb.calc_pending_sheets = calculated.calc_pending_sheets;
    if let Some(staged) = staged_cycles {
        crate::diagnostic_cache::adopt_workbook_calc_cycles(wb, staged);
    }
    drop_large_sheets_and_collect(old_sheets);
    collect_current_thread_heap_light();
}

// ============================================================================
// 2. Explicit Async Recalculation (F9 / Calculate Sheet)
// ============================================================================

/// 显式 F9/“开始计算”必须绕过 calcMode=manual；算完仍保留手动模式标记。
pub(crate) fn recalc_all_async(host: &mut impl RecalcSchedHost) {
    recalc_async(host, None);
}

/// “计算工作表”：只把当前表及其下游拉进重算范围。
pub(crate) fn recalc_sheet_async(host: &mut impl RecalcSchedHost, sheet: usize) {
    recalc_async(host, Some(sheet));
}

pub(crate) fn recalc_async(host: &mut impl RecalcSchedHost, sheet: Option<usize>) {
    let ctx = host.ctx_mut();
    if ctx.in_snapshot {
        *ctx.status = "正在同步工作簿，请在同步完成后重算".into();
        return;
    }
    if ctx.tasks.open_rx.is_some() || ctx.tasks.busy {
        *ctx.status = "正在加载或重算，稍后再试".into();
        return;
    }
    let wb = ctx.wb.clone();
    ctx.tasks.open_recalc_revs = wb.sheets.iter().map(|s| s.cell_revision()).collect();
    let epoch = ctx.wb_epoch;
    let doc_gen = *ctx.doc_gen;
    let (tx, rx) = std::sync::mpsc::channel();
    ctx.tasks.open_rx = Some(rx);
    ctx.tasks.busy = true;
    *ctx.status = match sheet {
        Some(_) => "正在后台重算当前工作表…".into(),
        None => "正在后台重算全部公式…".into(),
    };
    let cancel = Arc::new(AtomicBool::new(false));
    let done = Arc::new(AtomicUsize::new(0));
    let total = Arc::new(AtomicUsize::new(0));
    ctx.tasks.recalc_cancel = Some(cancel.clone());
    ctx.tasks.recalc_done = Some(done.clone());
    ctx.tasks.recalc_total = Some(total.clone());
    let job = ctx.tasks.schedule.manual(&cancel);
    open_formulas::spawn_calculation(job, tx.clone(), move || {
        if cancel.load(Ordering::Relaxed) {
            let _ = tx.send(OpenMsg::RecalcCancelled);
            return;
        }
        #[cfg(panic = "unwind")]
        let tx2 = tx.clone();
        let run_recalc = move || {
            let mut wb = wb;
            let manual = wb.calc_manual;
            wb.calc_manual = false;
            let finished_all = match sheet {
                Some(si) => sheetcore::formula::recalc_sheet_with_progress(
                    &mut wb,
                    si,
                    Some(&cancel),
                    Some((&done, &total)),
                )
                .is_some(),
                None => sheetcore::formula::recalc_all_force_impl(
                    &mut wb,
                    Some(&cancel),
                    Some((&done, &total)),
                ),
            };
            let runtime_cycles = sheetcore::formula::take_cycle_cells();
            if !finished_all || cancel.load(Ordering::Relaxed) {
                let _ = tx.send(OpenMsg::RecalcCancelled);
                return;
            }
            wb.calc_manual = manual;
            crate::diagnostic_cache::stage_workbook_calc_cycles(
                &wb,
                sheet.is_none(),
                sheet,
                Vec::new(),
                runtime_cycles,
            );
            // 单表重算只清该表；全量重算由 recalc_all_force 清空（两者均支持 Esc 取消，避免取消后空等建图）。
            let Some(deps) = (if sheet.is_none() {
                Deps::build_after_recalc_cancellable(&wb, &cancel)
            } else {
                Deps::build_cancellable(&wb, &cancel)
            }) else {
                let _ = tx.send(OpenMsg::RecalcCancelled);
                return;
            };
            let _ = tx.send(OpenMsg::RecalcedWb(
                Box::new(wb),
                Box::new(deps),
                epoch,
                doc_gen,
                sheet.is_none(),
            ));
        };
        #[cfg(panic = "unwind")]
        if let Err(p) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run_recalc)) {
            let msg = p
                .downcast_ref::<&str>()
                .map(|x| x.to_string())
                .or_else(|| p.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "未知 panic".to_string());
            let _ = tx2.send(OpenMsg::Failed(format!("后台重算异常退出（panic）：{msg}")));
        }
        #[cfg(not(panic = "unwind"))]
        run_recalc();
    });
}

// ============================================================================
// 3. Dependency Graph & Silent Background Recalculation Engine
// ============================================================================

pub(crate) fn ensure_deps_ready_or_bg(host: &mut impl RecalcSchedHost) {
    let parked = host.processing_parked_book();
    let ctx = host.ctx_mut();
    let total_cells: usize = ctx.wb.sheets.iter().map(|s| s.len()).sum();
    if total_cells <= 1_200 {
        if !ctx.calc.deps_built || ctx.calc.deps.is_empty() {
            let has_formula = ctx.wb.sheets.iter().any(|s| s.has_formulas());
            if has_formula {
                let new_deps: Arc<Deps> = Deps::build(ctx.wb).into();
                replace_deps(&mut ctx.calc.deps, new_deps);
                ctx.calc.pending_dep_updates.clear();
            }
            ctx.calc.deps_built = true;
            ctx.calc.bg_deps_rx = None;
        }
        return;
    }
    if ctx.calc.deps_built {
        return;
    }
    // The open worker is already building the dependency graph in the background;
    // never spawn a second redundant full-workbook `Deps::build` competing for CPU/RAM.
    if ctx.tasks.open_rx.is_some() && !ctx.joined_doc && !ctx.in_snapshot {
        return;
    }
    let has_any_formula = ctx.wb.sheets.iter().any(|s| s.has_formulas());
    if !has_any_formula {
        replace_deps(&mut ctx.calc.deps, Deps::empty().into());
        ctx.calc.pending_dep_updates.clear();
        ctx.calc.deps_built = true;
        ctx.calc.bg_deps_rx = None;
        return;
    }
    if ctx.calc.bg_deps_rx.is_none() {
        let sk = ctx.wb.clone_for_calc();
        let uid = ctx.doc_uid;
        let epoch = ctx.tasks.schedule.calculation_epoch(ctx.wb_epoch);
        let generation = *ctx.doc_gen;
        let (tx, rx) = std::sync::mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        ctx.calc.bg_deps_rx = Some(DependencyBuild::new(rx, cancel.clone()));
        ctx.tasks.schedule.set_parked(parked);
        let job = ctx.tasks.schedule.graph(&cancel);
        let _ = calc_worker_pool().submit_for_book(job, move || {
            let Some(deps) = Deps::build_cancellable(&sk, &cancel) else { return };
            let _ = tx.send((uid, epoch, generation, Box::new(deps)));
        });
    }
}

pub(crate) fn set_deps(host: &mut impl RecalcSchedHost, new_deps: Arc<Deps>) {
    let ctx = host.ctx_mut();
    replace_deps(&mut ctx.calc.deps, new_deps);
    ctx.calc.pending_dep_updates.clear();
}

/// Return `Some(Arc<Deps>)` for a save/AI background worker ONLY when `deps_built` is true and
/// all queued `pending_dep_updates` have been flushed into `calc.deps`. Returns `None` if an
/// active worker still holds an `Arc<Deps>` while formula edits are pending so saves/AI never
/// compute with a stale dependency graph.
pub(crate) fn fresh_deps_for_worker(host: &mut impl RecalcSchedHost) -> Option<Arc<Deps>> {
    let flushed = flush_pending_dep_updates(host);
    let ctx = host.ctx_mut();
    // An empty graph beside existing formulas was built before those formulas arrived.
    let outdated = ctx.calc.deps.is_empty() && ctx.wb.sheets.iter().any(|sheet| sheet.has_formulas());
    (ctx.calc.deps_built && flushed && !outdated).then(|| ctx.calc.deps.clone())
}

/// Quiet window that coalesces a rapid burst of edits into one background wave. An isolated
/// edit dispatches immediately; only consecutive edits closer than this wait for quiet.
pub(crate) const BG_RECALC_BURST_DEBOUNCE: Duration = Duration::from_millis(100);
/// Anti-starvation ceiling: continuous typing still dispatches a wave at least this often.
pub(crate) const BG_RECALC_MAX_DEBOUNCE: Duration = Duration::from_millis(600);

/// Rebuild the whole dependency graph only when a bulk edit replaces at least this many
/// formula dependencies AND they make up at least half of all formulas in the workbook.
/// Below that, batched incremental updates are always cheaper than a full rebuild plus a
/// full-workbook recalculation.
pub(crate) const BULK_DEP_REBUILD_MIN_UPDATES: usize = 50_000;

/// Largest formula dependency batch updated synchronously on the UI thread during
/// `fast_recalc_cells`. Larger batches either rebuild in full off the UI thread (when
/// replacing at least half of all workbook formulas) or apply incrementally on the
/// background recalculation worker so UI frames never stall.
pub(crate) const SYNC_DEP_UPDATE_MAX_CELLS: usize = 4_096;

/// Largest edited-cell set still recalculated incrementally (seeding the dependency closure)
/// after a CoW batch, sort, or undo. Beyond it the commit falls back to a full recalculation.
/// Constants without dependents cost almost nothing as seeds, so this is generous.
pub(crate) const INCREMENTAL_RECALC_MAX_KEYS: usize = 500_000;

/// Edits tracked while an open-time calculation or a recalculating save is in flight; up to
/// this many are replayed into the worker's dependency graph instead of discarding its result.
pub(crate) const CONCURRENT_EDIT_REPLAY_MAX_KEYS: usize = sheetcore::formula::deps::SnapshotReads::MAX_EDIT_KEYS;

/// Observe `tasks.last_edit` transitions for edits that defer to background recalculation.
/// An isolated edit (gap >= 100ms [`BG_RECALC_BURST_DEBOUNCE`] since prior bg-recalc edit/dispatch)
/// dispatches immediately; rapid consecutive edits (< 100ms apart) switch the current wave into
/// burst debounce mode.
fn note_bg_recalc_edit_activity(tasks: &mut DocumentTasks) {
    let Some(edit_ts) = tasks.last_edit else {
        return;
    };
    if tasks.bg_recalc_prev_edit == Some(edit_ts) {
        return;
    }
    let rapid_after_prev = tasks.bg_recalc_prev_edit.is_some_and(|prev| {
        edit_ts >= prev && edit_ts.duration_since(prev) < BG_RECALC_BURST_DEBOUNCE
    });
    let rapid_after_dispatch = tasks.bg_recalc_prev_edit.is_none()
        && tasks.bg_recalc_last_dispatch.is_some_and(|disp| {
            edit_ts >= disp && edit_ts.duration_since(disp) < BG_RECALC_BURST_DEBOUNCE
        });
    if rapid_after_prev || rapid_after_dispatch {
        tasks.bg_recalc_debouncing = true;
    }
    tasks.bg_recalc_prev_edit = Some(edit_ts);
}

#[inline]
fn mark_save_concurrent_overflow(tasks: &mut DocumentTasks) {
    if tasks.saving.is_some() && tasks.save_recalculating {
        tasks.save_concurrent_edits.clear();
        tasks.save_concurrent_edits_overflow = true;
    }
}

/// Remote merge runs and corrections have already been journalled. Queue one
/// calculation for the complete layout, without another dirty/generation bump.
/// A merge may obstruct or release a spill even if no authored values changed.
pub(crate) fn queue_merge_refresh(host: &mut impl RecalcSchedHost) {
    let context = host.ctx_mut();
    context.wb.calc_manual |= context.calc.manual_calc;
    context.wb.calc_pending = true;
    schedule_full_refresh(host, true);
}

pub(crate) fn request_silent_bg_recalc(host: &mut impl RecalcSchedHost) {
    {
        let ctx = host.ctx_mut();
        if ctx.tasks.open_rx.is_some() {
            ctx.calc.open_edited_keys_overflow = true;
        }
        mark_save_concurrent_overflow(ctx.tasks);
        ctx.tasks.structural_recalc = None;
        ctx.tasks.needs_full = true;
        ctx.tasks.dirty_recalc_seeds.clear();
        note_bg_recalc_edit_activity(ctx.tasks);
    }
    cancel_silent_recalc(host);
}

pub(crate) fn update_dependency(host: &mut impl RecalcSchedHost, key: CellKey) {
    let ctx = host.ctx_mut();
    if !ctx.calc.deps.cell_needs_update(ctx.wb, key) {
        return;
    }
    if Arc::strong_count(&ctx.calc.deps) > 1 || !ctx.calc.pending_dep_updates.is_empty() {
        ctx.calc.pending_dep_updates.push(key);
    } else {
        Arc::make_mut(&mut ctx.calc.deps).update_cell(ctx.wb, key);
    }
}

/// Apply already-filtered dependency updates to a uniquely owned graph in one batch.
///
/// Pasting or filling `N` formulas must not degrade into `N` independent graph edits
/// (each re-sorting the shared referenced column); the batch API seals every touched
/// column once at the end.
pub(crate) fn deps_update_cells_batch(deps: &mut Deps, wb: &Workbook, keys: &[CellKey]) {
    match keys {
        [] => {}
        [key] => deps.update_cell(wb, *key),
        _ => deps.update_cells_batch(wb, keys),
    }
}

/// Bring a uniquely owned graph (fresh from a worker) up to date with edits made meanwhile.
pub(crate) fn catch_up_graph(
    deps: &mut Deps,
    wb: &Workbook,
    edits: impl IntoIterator<Item = CellKey>,
) {
    deps.catch_up(wb, edits);
}

/// Batched counterpart of [`update_dependency`] for multi-cell edits (paste, fill, Ctrl+Enter,
/// structural local updates, open/save concurrent-edit replay).
pub(crate) fn update_dependencies_batch(host: &mut impl RecalcSchedHost, keys: &[CellKey]) {
    if keys.len() <= 1 {
        if let Some(&key) = keys.first() {
            update_dependency(host, key);
        }
        return;
    }
    let ctx = host.ctx_mut();
    let mut changed: Vec<CellKey> = keys
        .iter()
        .copied()
        .filter(|&k| ctx.calc.deps.cell_needs_update(ctx.wb, k))
        .collect();
    if changed.is_empty() {
        return;
    }
    if Arc::strong_count(&ctx.calc.deps) > 1 || !ctx.calc.pending_dep_updates.is_empty() {
        ctx.calc.pending_dep_updates.append(&mut changed);
        return;
    }
    changed.sort_unstable();
    changed.dedup();
    deps_update_cells_batch(Arc::make_mut(&mut ctx.calc.deps), ctx.wb, &changed);
}

/// Flush queued incremental dependency updates once no background worker shares `Arc<Deps>`.
/// Returns `true` when `calc.deps` is fully up to date (or empty), `false` if a worker still holds it
/// or if a large deferred batch is intentionally left for the background recalculation worker.
pub(crate) fn flush_pending_dep_updates(host: &mut impl RecalcSchedHost) -> bool {
    let ctx = host.ctx_mut();
    if ctx.calc.pending_dep_updates.is_empty() {
        return true;
    }
    if !ctx.calc.deps_built {
        ctx.calc.pending_dep_updates.clear();
        return true;
    }
    if Arc::strong_count(&ctx.calc.deps) > 1 {
        return false;
    }
    if ctx.calc.pending_dep_updates.len() > SYNC_DEP_UPDATE_MAX_CELLS
        && !ctx.wb.calc_manual
        && !ctx.calc.manual_calc
        && !ctx.tasks.needs_full
        && !ctx.tasks.dirty_recalc_seeds.is_empty()
    {
        return false;
    }
    let mut pending = std::mem::take(&mut ctx.calc.pending_dep_updates);
    pending.sort_unstable();
    pending.dedup();
    let deps = Arc::make_mut(&mut ctx.calc.deps);
    let changed: Vec<CellKey> = pending
        .iter()
        .copied()
        .filter(|&k| deps.cell_needs_update(ctx.wb, k))
        .collect();
    deps_update_cells_batch(deps, ctx.wb, &changed);
    for key in pending {
        let has_spill = ctx
            .wb
            .sheets
            .get(key.0)
            .is_some_and(|sh| sh.spill_shapes.contains_key(&CellRef::new(key.1, key.2)));
        if has_spill || deps.tracks_spill(key) {
            deps.refresh_spill_watch(ctx.wb, key);
        }
    }
    true
}

pub(crate) fn cancel_silent_recalc(host: &mut impl RecalcSchedHost) {
    cancel_document_recalc(host.ctx_mut().calc);
}

pub(crate) fn cancel_document_recalc(calc: &mut DocCalcState) {
    calc.bg_recalc_concurrent_edits.clear();
    if let Some(c) = calc.bg_recalc_cancel.take() {
        workers::cancel_queued(&c);
    }
    if let Some(rx) = calc.bg_recalc_rx.take()
        && let Ok((_, _, _, calculated, deps)) = rx.try_recv()
    {
        drop(calculated);
        if let Some(d) = deps {
            drop_large_deps_and_collect(d.into());
        }
    }
}

/// O(1) `Arc`-cloned snapshot of per-sheet `spill_shapes` taken immediately before incremental
/// evaluation or snapshot adoption so `Deps` spill watches can be refreshed for anchors whose
/// materialized shape or `#SPILL!` status changed.
#[inline]
fn capture_spill_shapes(
    wb: &Workbook,
) -> Vec<sheetcore::model::CellMetadata<CellRef, (u32, u32)>> {
    wb.sheets.iter().map(|s| s.spill_shapes.clone()).collect()
}

fn collect_changed_spill_anchors(
    before: &[sheetcore::model::CellMetadata<CellRef, (u32, u32)>],
    wb: &Workbook,
    extra_candidates: &[CellKey],
) -> Vec<CellKey> {
    let mut changed = Vec::new();
    for (si, sh) in wb.sheets.iter().enumerate() {
        let Some(prev) = before.get(si) else {
            for (&anchor, _) in &sh.spill_shapes {
                changed.push((si, anchor.row, anchor.col));
            }
            continue;
        };
        if prev.ptr_eq(&sh.spill_shapes) {
            continue;
        }
        for (&anchor, &shape) in &sh.spill_shapes {
            if prev.get(&anchor) != Some(&shape) || shape == (0, 0) {
                changed.push((si, anchor.row, anchor.col));
            }
        }
        for (&anchor, _) in prev {
            if !sh.spill_shapes.contains_key(&anchor) {
                changed.push((si, anchor.row, anchor.col));
            }
        }
    }
    for &key in extra_candidates {
        if let Some(sh) = wb.sheets.get(key.0) {
            let anchor = CellRef::new(key.1, key.2);
            if sh.spill_shapes.get(&anchor) == Some(&(0, 0)) {
                changed.push(key);
            }
        }
    }
    changed.sort_unstable();
    changed.dedup();
    changed
}

fn refresh_changed_spill_watches(
    calc: &mut DocCalcState,
    wb: &Workbook,
    before: &[sheetcore::model::CellMetadata<CellRef, (u32, u32)>],
    extra_candidates: &[CellKey],
) {
    if !calc.deps_built {
        return;
    }
    let changed = collect_changed_spill_anchors(before, wb, extra_candidates);
    if changed.is_empty() {
        return;
    }
    if Arc::strong_count(&calc.deps) > 1 {
        calc.pending_dep_updates.extend(changed);
    } else {
        let deps = Arc::make_mut(&mut calc.deps);
        for key in changed {
            deps.refresh_spill_watch(wb, key);
        }
    }
}

/// Visible cell window to prioritize during interactive recalculation: uses the exact viewport
/// painted by `grid/mod.rs` when it matches the active sheet, or a screen-sized window around
/// the active selection before the first paint frame / immediately after switching sheets.
#[inline]
fn active_viewport_hint(ctx: &RecalcSchedCtx<'_>) -> Option<(usize, u32, u32, u32, u32)> {
    match ctx.calc.last_viewport {
        Some(vp) if vp.0 == ctx.sheet_idx => Some(vp),
        _ => {
            let (sr, sc) = *ctx.sel;
            Some((
                ctx.sheet_idx,
                sr.saturating_sub(25),
                sr.saturating_add(45),
                sc.saturating_sub(8),
                sc.saturating_add(16),
            ))
        }
    }
}

pub(crate) fn poll_silent_recalc(host: &mut impl RecalcSchedHost) {
    if host.ctx_mut().in_snapshot { return; }
    let _ = flush_pending_dep_updates(host);
    {
        let ctx = host.ctx_mut();
        if let Some(rx) = &ctx.calc.bg_deps_rx {
            match rx.try_recv() {
                Ok((uid, epoch, generation, mut deps)) => {
                    // A standalone build has no complete concurrent-edit log. Never let an
                    // old graph overwrite newer dependencies, even after returning to its tab.
                    if uid == ctx.doc_uid && generation == *ctx.doc_gen && !ctx.calc.deps_built
                        && epoch == ctx.tasks.schedule.calculation_epoch(ctx.wb_epoch)
                    {
                        let pending = std::mem::take(&mut ctx.calc.pending_dep_updates);
                        catch_up_graph(
                            &mut deps,
                            ctx.wb,
                            ctx.calc.bg_recalc_concurrent_edits.iter().copied().chain(pending),
                        );
                        replace_deps(&mut ctx.calc.deps, deps.into());
                        ctx.calc.deps_built = true;
                    } else {
                        drop_large_deps_and_collect(deps.into());
                    }
                    ctx.calc.bg_deps_rx = None;
                }
                Err(TryRecvError::Disconnected) => {
                    ctx.calc.bg_deps_rx = None;
                }
                Err(TryRecvError::Empty) => {}
            }
        }
    }

    let recv_recalc = {
        let ctx = host.ctx_mut();
        // Do not cancel an already-running background recalc when a save starts, so in-flight
        // progress is never starved or wasted if the save fails or has concurrent edits. Defer
        // draining `bg_recalc_rx` ONLY while the save worker is actively running in-save formula
        // calculation (`save_recalc_in_progress()`); once the save moves on to audit hashing,
        // ZIP compression, and disk I/O, adopt finished `bg_recalc_rx` results immediately so
        // the UI never experiences a multi-second formula result blackout.
        if ctx.tasks.save_recalc_in_progress() {
            None
        } else {
            match ctx.calc.bg_recalc_rx.as_ref().map(|rx| rx.try_recv()) {
                Some(Ok(msg)) => {
                    ctx.calc.bg_recalc_rx = None;
                    ctx.calc.bg_recalc_cancel = None;
                    let concurrent = std::mem::take(&mut ctx.calc.bg_recalc_concurrent_edits);
                    Some((msg, concurrent))
                }
                Some(Err(TryRecvError::Disconnected)) => {
                    ctx.calc.bg_recalc_rx = None;
                    ctx.calc.bg_recalc_cancel = None;
                    ctx.calc.bg_recalc_concurrent_edits.clear();
                    None
                }
                Some(Err(TryRecvError::Empty)) | None => None,
            }
        }
    };

    let Some(((uid, epoch, gen_at, calculated, d), concurrent)) = recv_recalc else {
        return;
    };
    let staged_worker_cycles =
        crate::diagnostic_cache::take_staged_bg_worker_cycles(uid, epoch, gen_at);

    enum RecalcFollowup {
        None,
        SpawnWorker(Option<egui::Context>),
        RequestFullBg,
    }

    let was_incremental = d.is_none();
    let (outcome, matches_doc, post_recalc_save_inflight, clean_pre_save_match) = {
        let ctx = host.ctx_mut();
        if uid == ctx.doc_uid && epoch == ctx.tasks.schedule.calculation_epoch(ctx.wb_epoch) {
            let post_recalc_save_inflight =
                ctx.tasks.saving.is_some() && ctx.tasks.save_recalculating;
            let clean_pre_save_match = post_recalc_save_inflight
                && !ctx.wb.dirty
                && !ctx.tasks.save_superseded_by_bg_recalc
                && !ctx.tasks.save_concurrent_edits_overflow
                && ctx.tasks.save_concurrent_edits.is_empty()
                && ctx.tasks.save_tracked_revs.len() == ctx.wb.sheets.len()
                && ctx
                    .wb
                    .sheets
                    .iter()
                    .zip(&ctx.tasks.save_tracked_revs)
                    .all(|(sh, &rev)| sh.cell_revision() == rev);
            let spill_before_apply = was_incremental.then(|| capture_spill_shapes(ctx.wb));
            let graph_ref = d
                .as_deref()
                .or_else(|| ctx.calc.deps_built.then_some(ctx.calc.deps.as_ref()));
            let outcome = calculated.apply_with_deps_and_edits(ctx.wb, graph_ref, &concurrent);
            if let Some(mut d) = d {
                if matches!(outcome, ApplyOutcome::FullySynced | ApplyOutcome::PartialUntaintedAdopted) {
                    let pending = std::mem::take(&mut ctx.calc.pending_dep_updates);
                    catch_up_graph(&mut d, ctx.wb, concurrent.iter().copied().chain(pending));
                    replace_deps(&mut ctx.calc.deps, d.into());
                    ctx.calc.deps_built = true;
                } else {
                    drop_large_deps_and_collect(d.into());
                }
            } else if let Some(before) = spill_before_apply {
                refresh_changed_spill_watches(ctx.calc, ctx.wb, &before, &[]);
            }
            (Some(outcome), true, post_recalc_save_inflight, clean_pre_save_match)
        } else {
            drop(calculated);
            if let Some(d) = d {
                drop_large_deps_and_collect(d.into());
            }
            (None, false, false, false)
        }
    };

    if !matches_doc {
        return;
    }

    let _ = flush_pending_dep_updates(host);
    let Some(outcome) = outcome else {
        return;
    };

    let deps_fresh = flush_pending_dep_updates(host);
    let (followup, gen_transition, ai_recalc_prev_gen) = {
        let ctx = host.ctx_mut();
        let doc_gen_before = *ctx.doc_gen;
        let was_shared_gen_covered =
            *ctx.shared_cell_generation == Some((ctx.doc_uid, doc_gen_before));
        let today_serial = ctx.calc.bg_recalc_today_serial.take();
        let follow = match outcome {
            ApplyOutcome::FullySynced => {
                // A dirty worker calculates the complete queued seed set but inherits
                // the snapshot's pending flags. Only certify the accepted revision.
                if !ctx.calc.manual_calc
                    && !ctx.wb.calc_manual
                    && !ctx.tasks.needs_full
                    && !ctx.tasks.dirty_recalc_seeds.is_empty()
                    && deps_fresh
                    && concurrent.is_empty()
                    && (ctx.wb.calc_pending || !ctx.wb.calc_pending_sheets.is_empty())
                {
                    ctx.wb.calc_pending = false;
                    ctx.wb.calc_pending_sheets.clear();
                    ctx.wb.mark_recalc_synced();
                }
                if let Some(serial) = today_serial
                    && Arc::strong_count(&ctx.calc.deps) == 1
                {
                    Arc::make_mut(&mut ctx.calc.deps).note_today_evaluated(serial);
                }
                ctx.tasks.needs_full = false;
                ctx.tasks.structural_recalc = None;
                ctx.tasks.dirty_recalc_seeds.clear();
                ctx.calc.bg_recalc_first_dirty = None;
                ctx.calc.deps_built = true;
                if let Some((is_full, worker_seeds, worker_cycles)) = staged_worker_cycles {
                    if is_full {
                        crate::diagnostic_cache::record_runtime_cycles_full(
                            Some(ctx.doc_uid),
                            ctx.wb,
                            worker_cycles,
                        );
                    } else {
                        crate::diagnostic_cache::record_runtime_cycles_incremental(
                            Some(ctx.doc_uid),
                            ctx.wb,
                            ctx.calc.deps_built.then_some(ctx.calc.deps.as_ref()),
                            &worker_seeds,
                            true,
                            worker_cycles,
                        );
                    }
                }
                // No forced CF invalidation: adopting results changes the active sheet's
                // `cell_version` only when its values changed, which conditional formatting
                // already detects (`Rules::refresh_responsive`); cross-sheet CF formulas follow
                // the `doc_gen` bump below.
                *ctx.doc_gen = ctx.doc_gen.wrapping_add(1);
                ctx.calc.note_recalc_gen_bump();
                RecalcFollowup::None
            }
            ApplyOutcome::PartialUntaintedAdopted
                if !concurrent.is_empty() && ctx.calc.deps_built && !ctx.tasks.needs_full =>
            {
                // 其余工作表与无关单元格已完成写回，仅对并发编辑过的种子运行带时间预算的
                // `recalc_interactive_plan`；超预算或闭包过大时立刻派发后台增量重算，绝不在 UI 线程卡死。
                let mut seeds = concurrent;
                seeds.extend(ctx.tasks.dirty_recalc_seeds.iter().copied());
                // Untainted dynamic-array anchors whose output changed are re-evaluated on the
                // live workbook so their spill tails are rewritten consistently.
                seeds.extend(crate::document_tasks::take_partial_spill_reseeds());
                seeds.sort_unstable();
                seeds.dedup();
                if let Some((is_full, worker_seeds, worker_cycles)) = staged_worker_cycles {
                    if is_full {
                        crate::diagnostic_cache::record_runtime_cycles_full(
                            Some(ctx.doc_uid),
                            ctx.wb,
                            worker_cycles,
                        );
                    } else {
                        crate::diagnostic_cache::record_runtime_cycles_incremental(
                            Some(ctx.doc_uid),
                            ctx.wb,
                            ctx.calc.deps_built.then_some(ctx.calc.deps.as_ref()),
                            &worker_seeds,
                            false,
                            worker_cycles,
                        );
                    }
                }
                let mut follow = RecalcFollowup::None;
                if ctx.calc.manual_calc || ctx.wb.calc_manual {
                    ctx.wb.calc_manual = true;
                    ctx.tasks.needs_full = !deps_fresh;
                    ctx.tasks.structural_recalc = None;
                    ctx.tasks.dirty_recalc_seeds.clear();
                    ctx.calc.bg_recalc_first_dirty = None;
                    if deps_fresh {
                        sheetcore::formula::mark_pending(ctx.wb, &ctx.calc.deps, &seeds);
                    } else {
                        ctx.wb.calc_pending = true;
                        ctx.wb.calc_pending_sheets.extend(0..ctx.wb.sheets.len());
                    }
                } else {
                    let (plan, interactive_cycles) = if deps_fresh {
                        let viewport = active_viewport_hint(&ctx);
                        let spill_before = capture_spill_shapes(ctx.wb);
                        let plan = sheetcore::formula::recalc_interactive_plan_with_viewport(
                            ctx.wb,
                            &ctx.calc.deps,
                            &seeds,
                            true,
                            None,
                            viewport,
                        );
                        let cyc = sheetcore::formula::take_cycle_cells();
                        refresh_changed_spill_watches(ctx.calc, ctx.wb, &spill_before, &seeds);
                        (plan, Some(cyc))
                    } else {
                        (sheetcore::formula::InteractiveRecalc::BackgroundDirty, None)
                    };
                    match plan {
                        sheetcore::formula::InteractiveRecalc::Complete => {
                            ctx.tasks.needs_full = false;
                            ctx.tasks.structural_recalc = None;
                            ctx.tasks.dirty_recalc_seeds.clear();
                            ctx.calc.bg_recalc_first_dirty = None;
                            ctx.wb.calc_pending = false;
                            ctx.wb.calc_pending_sheets.clear();
                            ctx.wb.mark_recalc_synced();
                        }
                        sheetcore::formula::InteractiveRecalc::BackgroundDirty => {
                            ctx.tasks.needs_full = false;
                            ctx.tasks.structural_recalc = None;
                            ctx.tasks.dirty_recalc_seeds.extend(seeds.iter().copied());
                            ctx.wb.calc_pending = true;
                            ctx.calc.bg_recalc_first_dirty = Some(Instant::now());
                            if ctx.calc.bg_recalc_rx.is_none()
                                && !ctx.tasks.busy
                                && !ctx.tasks.save_recalc_in_progress()
                                && !ctx.calc.manual_calc
                                && !ctx.wb.calc_manual
                                && deps_fresh
                            {
                                follow = RecalcFollowup::SpawnWorker(ctx.calc.bg_recalc_wake.clone());
                            }
                        }
                        sheetcore::formula::InteractiveRecalc::BackgroundFull => {
                            ctx.tasks.needs_full = true;
                            ctx.tasks.structural_recalc = None;
                            ctx.wb.calc_pending = true;
                            ctx.calc.bg_recalc_first_dirty = Some(Instant::now());
                            if ctx.calc.bg_recalc_rx.is_none()
                                && !ctx.tasks.busy
                                && !ctx.tasks.save_recalc_in_progress()
                                && !ctx.calc.manual_calc
                                && !ctx.wb.calc_manual
                            {
                                follow = RecalcFollowup::SpawnWorker(ctx.calc.bg_recalc_wake.clone());
                            }
                        }
                    }
                    if let Some(cyc) = interactive_cycles {
                        crate::diagnostic_cache::record_runtime_cycles_incremental(
                            Some(ctx.doc_uid),
                            ctx.wb,
                            ctx.calc.deps_built.then_some(ctx.calc.deps.as_ref()),
                            &seeds,
                            matches!(plan, sheetcore::formula::InteractiveRecalc::Complete),
                            cyc,
                        );
                    }
                }
                *ctx.doc_gen = ctx.doc_gen.wrapping_add(1);
                ctx.calc.note_recalc_gen_bump();
                follow
            }
            ApplyOutcome::NeedsIncrementalRetry
                if was_incremental
                    && !ctx.tasks.needs_full
                    && ctx.calc.deps_built
                    && !ctx.calc.deps.requires_full_recalc()
                    && !ctx.wb.calc_iterate
                    && !ctx.wb.precision_as_displayed =>
            {
                // Concurrent edits tainted too many cells for a UI-thread partial diff, but the
                // dependency graph is still valid: retry incrementally with merged seeds instead
                // of downgrading to a full-workbook recalculation.
                ctx.tasks.dirty_recalc_seeds.extend(concurrent);
                ctx.wb.calc_pending = !ctx.tasks.dirty_recalc_seeds.is_empty();
                ctx.calc.bg_recalc_first_dirty = Some(Instant::now());
                let follow = if ctx.calc.bg_recalc_rx.is_none()
                    && !ctx.tasks.busy
                    && !ctx.tasks.save_recalc_in_progress()
                    && !ctx.calc.manual_calc
                    && !ctx.wb.calc_manual
                    && deps_fresh
                {
                    RecalcFollowup::SpawnWorker(ctx.calc.bg_recalc_wake.clone())
                } else {
                    RecalcFollowup::None
                };
                follow
            }
            _ => {
                // 未能覆盖全部工作表（含动态数组溢出/迭代计算/未知动态依赖或并发结构变更）：
                // 绝不清掉 needs_full，确保继续后台全算且期间保存仍写 fullCalcOnLoad="1"。
                ctx.tasks.needs_full = true;
                ctx.wb.calc_pending = true;
                ctx.calc.bg_recalc_first_dirty = Some(Instant::now());
                let follow = if gen_at == *ctx.doc_gen {
                    ctx.calc.deps_built = false;
                    RecalcFollowup::RequestFullBg
                } else {
                    RecalcFollowup::None
                };
                *ctx.cf_stats_gen = u64::MAX;
                *ctx.doc_gen = ctx.doc_gen.wrapping_add(1);
                ctx.calc.note_recalc_gen_bump();
                follow
            }
        };
        if *ctx.doc_gen != doc_gen_before && was_shared_gen_covered && !ctx.room_lost {
            *ctx.shared_cell_generation = Some((ctx.doc_uid, *ctx.doc_gen));
        }
        if post_recalc_save_inflight {
            let gen_bumped = u64::from(*ctx.doc_gen != doc_gen_before);
            if clean_pre_save_match && !ctx.wb.dirty {
                let post_revs: Vec<u64> =
                    ctx.wb.sheets.iter().map(|sh| sh.cell_revision()).collect();
                ctx.tasks.save_bg_adopted_revs = Some(post_revs.clone());
                ctx.tasks.save_tracked_revs = post_revs;
                ctx.tasks.save_bg_adopted_gen_bumps = ctx
                    .tasks
                    .save_bg_adopted_gen_bumps
                    .saturating_add(gen_bumped);
            } else if matches!(
                outcome,
                ApplyOutcome::FullySynced | ApplyOutcome::PartialUntaintedAdopted
            ) {
                ctx.tasks.save_superseded_by_bg_recalc = true;
                mark_save_concurrent_overflow(ctx.tasks);
            }
        }
        let gen_transition = (*ctx.doc_gen != doc_gen_before && !ctx.room_lost)
            .then_some((doc_gen_before, *ctx.doc_gen));
        let ai_recalc_prev_gen = (*ctx.doc_gen != doc_gen_before).then_some(doc_gen_before);
        (follow, gen_transition, ai_recalc_prev_gen)
    };
    if let Some((prev_gen, next_gen)) = gen_transition {
        host.advance_pending_outbox_coverage_gen(prev_gen, next_gen);
    }
    if let Some(prev_gen) = ai_recalc_prev_gen
        && !host.processing_parked_book()
    {
        host.ai_recalculated(prev_gen);
    }

    match followup {
        RecalcFollowup::None => {}
        RecalcFollowup::SpawnWorker(wake) => spawn_silent_recalc_worker(host, wake),
        RecalcFollowup::RequestFullBg => request_silent_bg_recalc(host),
    }
}

/// Formulas done / total of the running full background recalculation, if known.
pub(crate) fn silent_recalc_progress(calc: &DocCalcState) -> Option<(usize, usize)> {
    let total = calc.bg_recalc_progress.1.load(Ordering::Relaxed);
    (calc.bg_recalc_rx.is_some() && total > 0)
        .then(|| (calc.bg_recalc_progress.0.load(Ordering::Relaxed), total))
}

pub(crate) fn spawn_silent_recalc_worker(
    host: &mut impl RecalcSchedHost,
    wake: Option<egui::Context>,
) {
    let parked = host.processing_parked_book();
    let Some(permit) = workers::SnapshotPermit::acquire(parked) else {
        // No state has been consumed. The next poll retries the same dirty inputs.
        if let Some(ctx) = wake { ctx.request_repaint_after(Duration::from_millis(50)); }
        return;
    };
    let ctx = host.ctx_mut();
    ctx.calc.bg_recalc_concurrent_edits.clear();
    ctx.calc.bg_recalc_first_dirty = None;
    ctx.tasks.bg_recalc_last_dispatch = Some(Instant::now());
    ctx.tasks.bg_recalc_debouncing = false;
    let wb_now = ctx.wb.clone_for_bg_recalc();
    let revisions = wb_now.sheets.iter().map(|sh| sh.cell_revision()).collect();
    let incremental = (!ctx.tasks.needs_full && ctx.calc.deps_built).then(|| {
        let seeds: Vec<_> = ctx.tasks.dirty_recalc_seeds.iter().copied().collect();
        let deferred_deps = ctx.calc.pending_dep_updates.clone();
        (ctx.calc.deps.clone(), deferred_deps, seeds)
    });
    // A full pass certifies TODAY() inside `Deps::build_after_recalc*`; an incremental pass
    // that owes the day's refresh is certified when its result is adopted in full.
    ctx.calc.bg_recalc_today_serial = incremental
        .as_ref()
        .filter(|(deps, _, _)| deps.today_refresh_due(ctx.wb))
        .map(|_| Deps::today_clock_serial(ctx.wb));
    let structure = ctx
        .tasks
        .structural_recalc
        .as_ref()
        .filter(|s| s.generation == *ctx.doc_gen)
        .cloned();
    let uid = ctx.doc_uid;
    let epoch = ctx.tasks.schedule.calculation_epoch(ctx.wb_epoch);
    let doc_gen = *ctx.doc_gen;
    let cancel = Arc::new(AtomicBool::new(false));
    ctx.calc.bg_recalc_cancel = Some(cancel.clone());
    let progress: Arc<(AtomicUsize, AtomicUsize)> = Default::default();
    ctx.calc.bg_recalc_progress = progress.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    ctx.calc.bg_recalc_rx = Some(rx);
    // User edits are waiting for this result (and a close/save may wait for it too), so run
    // it on the normal-priority calculation pool rather than the below-normal housekeeping pool.
    ctx.tasks.schedule.set_parked(parked);
    let job = ctx.tasks.schedule.silent(&cancel);
    let _ = calc_worker_pool().submit_for_book(job, move || {
        let _permit = permit;
        if cancel.load(Ordering::Relaxed) { return; }
        let mut wb2 = wb_now;
        let mut worker_is_full = true;
        let mut worker_seeds: Vec<CellKey> = Vec::new();
        let rebuilt = if let Some((deps, mut deferred_deps, seeds)) = incremental {
            if deferred_deps.is_empty() && !deps.has_dynamic_references() {
                if !sheetcore::formula::recalc_dirty_cancelable(&mut wb2, &deps, &seeds, &cancel) {
                    return;
                }
                worker_is_full = false;
                worker_seeds = seeds;
                None
            } else {
                // The change set may itself introduce the first dynamic formula.
                // Never let a discarded evaluation mutate the live watch table.
                let mut deps_owned = deps.fork_isolated();
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                deferred_deps.sort_unstable();
                deferred_deps.dedup();
                let changed: Vec<CellKey> = deferred_deps
                    .iter()
                    .copied()
                    .filter(|&k| deps_owned.cell_needs_update(&wb2, k))
                    .collect();
                deps_update_cells_batch(&mut deps_owned, &wb2, &changed);
                for key in deferred_deps {
                    let has_spill = wb2
                        .sheets
                        .get(key.0)
                        .is_some_and(|sh| sh.spill_shapes.contains_key(&CellRef::new(key.1, key.2)));
                    if has_spill || deps_owned.tracks_spill(key) {
                        deps_owned.refresh_spill_watch(&wb2, key);
                    }
                }
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                if deps_owned.requires_full_recalc() {
                    let (done, total): &(AtomicUsize, AtomicUsize) = &progress;
                    if !sheetcore::formula::recalc_all_force_impl(
                        &mut wb2,
                        Some(&cancel),
                        Some((done, total)),
                    ) || cancel.load(Ordering::Relaxed)
                    {
                        return;
                    }
                    let Some(graph) = Deps::build_after_recalc_cancellable(&wb2, &cancel) else {
                        return;
                    };
                    Some(Box::new(graph))
                } else {
                    let spill_before = capture_spill_shapes(&wb2);
                    if !sheetcore::formula::recalc_dirty_cancelable(
                        &mut wb2,
                        &deps_owned,
                        &seeds,
                        &cancel,
                    ) {
                        return;
                    }
                    let changed_spills = collect_changed_spill_anchors(&spill_before, &wb2, &seeds);
                    for key in changed_spills {
                        deps_owned.refresh_spill_watch(&wb2, key);
                    }
                    worker_is_full = false;
                    worker_seeds = seeds;
                    Some(Box::new(deps_owned))
                }
            }
        } else if let Some(structure) = structure {
            match structure.apply(&mut wb2, &cancel) {
                Some(index) => Some(Box::new(index)),
                None if cancel.load(Ordering::Relaxed) => return,
                None => {
                    let (done, total): &(AtomicUsize, AtomicUsize) = &progress;
                    if !sheetcore::formula::recalc_all_force_impl(
                        &mut wb2,
                        Some(&cancel),
                        Some((done, total)),
                    ) {
                        return;
                    }
                    // Cancellable so a superseded worker releases its pool slot promptly.
                    let Some(graph) = Deps::build_after_recalc_cancellable(&wb2, &cancel) else {
                        return;
                    };
                    Some(Box::new(graph))
                }
            }
        } else {
            let (done, total): &(AtomicUsize, AtomicUsize) = &progress;
            if !sheetcore::formula::recalc_all_force_impl(
                &mut wb2,
                Some(&cancel),
                Some((done, total)),
            ) || cancel.load(Ordering::Relaxed)
            {
                return;
            }
            let Some(graph) = Deps::build_after_recalc_cancellable(&wb2, &cancel) else {
                return;
            };
            Some(Box::new(graph))
        };
        let worker_cycles = sheetcore::formula::take_cycle_cells();
        if !cancel.load(Ordering::Relaxed) {
            crate::diagnostic_cache::stage_bg_worker_cycles(
                uid,
                epoch,
                doc_gen,
                worker_is_full,
                worker_seeds,
                worker_cycles,
            );
            let _ = tx.send((
                uid,
                epoch,
                doc_gen,
                CalculatedSnapshot {
                    revisions,
                    workbook: Box::new(wb2),
                },
                rebuilt,
            ));
            if let Some(wake) = wake {
                wake.request_repaint();
            }
        }
    });
}

#[cfg(test)]
std::thread_local! {
    static TEST_SILENT_RECALC_NOW: std::cell::Cell<Option<Instant>> =
        const { std::cell::Cell::new(None) };
}

#[inline]
fn silent_recalc_now() -> Instant {
    #[cfg(test)]
    if let Some(now) = TEST_SILENT_RECALC_NOW.with(std::cell::Cell::get) {
        return now;
    }
    Instant::now()
}

pub(crate) fn start_silent_recalc(host: &mut impl RecalcSchedHost, egui_ctx: &egui::Context) {
    let (should_spawn, needs_flush_check, repaint_wait) = {
        let ctx = host.ctx_mut();
        if ctx.in_snapshot { return; }
        ctx.calc.bg_recalc_wake = Some(egui_ctx.clone());
        // The open worker owns the first calculation. Edits made meanwhile remain pending.
        if ctx.tasks.open_path.is_some() && !ctx.joined_doc && !ctx.in_snapshot {
            return;
        }
        // The assistant waits for this job instead of calculating its own copy.
        let pending_recalc =
            !ctx.calc.manual_calc && !ctx.wb.calc_manual && ctx.tasks.recalc_pending();
        if !pending_recalc {
            ctx.tasks.bg_recalc_debouncing = false;
            return;
        }
        let now = silent_recalc_now();
        note_bg_recalc_edit_activity(ctx.tasks);
        if ctx.calc.bg_recalc_first_dirty.is_none() {
            ctx.calc.bg_recalc_first_dirty = Some(now);
            // Guard same-tick / unchanged `last_edit` bursts right after a prior dispatch.
            if let (Some(edit_ts), Some(disp)) =
                (ctx.tasks.last_edit, ctx.tasks.bg_recalc_last_dispatch)
                && edit_ts <= disp
                && now.saturating_duration_since(disp) < BG_RECALC_BURST_DEBOUNCE
            {
                ctx.tasks.bg_recalc_debouncing = true;
            }
        }
        let debounce_ready = if !ctx.tasks.bg_recalc_debouncing {
            true
        } else {
            ctx.tasks
                .last_edit
                .map(|t| now.saturating_duration_since(t) >= BG_RECALC_BURST_DEBOUNCE)
                .unwrap_or(true)
                || ctx
                    .calc
                    .bg_recalc_first_dirty
                    .is_some_and(|t| now.saturating_duration_since(t) >= BG_RECALC_MAX_DEBOUNCE)
        };
        let save_blocks_spawn = ctx.tasks.save_recalc_in_progress();
        if ctx.calc.bg_recalc_rx.is_none()
            && !ctx.tasks.busy
            && !save_blocks_spawn
            && debounce_ready
        {
            (true, !ctx.tasks.needs_full && ctx.calc.deps_built, None)
        } else if ctx.calc.bg_recalc_rx.is_none() {
            let wait = if !debounce_ready {
                let rem_edit = ctx.tasks.last_edit.map(|t| {
                    BG_RECALC_BURST_DEBOUNCE.saturating_sub(now.saturating_duration_since(t))
                });
                let rem_max = ctx.calc.bg_recalc_first_dirty.map(|t| {
                    BG_RECALC_MAX_DEBOUNCE.saturating_sub(now.saturating_duration_since(t))
                });
                match (rem_edit, rem_max) {
                    (Some(a), Some(b)) => a.min(b),
                    (Some(a), None) => a,
                    (None, Some(b)) => b,
                    (None, None) => Duration::from_millis(50),
                }
                .max(Duration::from_millis(1))
            } else {
                Duration::from_millis(50)
            };
            (false, false, Some(wait))
        } else {
            (false, false, None)
        }
    };

    if should_spawn {
        if needs_flush_check && !flush_pending_dep_updates(host) {
            let offload_dep_batch = {
                let ctx = host.ctx_mut();
                ctx.calc.pending_dep_updates.len() > SYNC_DEP_UPDATE_MAX_CELLS
                    && !ctx.tasks.needs_full
                    && ctx.calc.deps_built
            };
            if !offload_dep_batch {
                // Previous cancelled worker is still unwinding its `Arc<Deps>`; wait briefly so
                // pending incremental updates apply in-place without cloning `Deps` on UI thread.
                egui_ctx.request_repaint_after(Duration::from_millis(50));
                return;
            }
        }
        spawn_silent_recalc_worker(host, Some(egui_ctx.clone()));
    } else if let Some(wait) = repaint_wait {
        egui_ctx.request_repaint_after(wait);
    }
}

pub(crate) fn fast_recalc_cells(host: &mut impl RecalcSchedHost, keys: &[(usize, u32, u32)]) {
    fast_recalc_cells_with_deadline(
        host,
        keys,
        Instant::now() + sheetcore::formula::INTERACTIVE_FRAME_BUDGET,
        false,
        false,
    );
}

/// A later tracked edit must never certify a sheet after an earlier untracked
/// write. Keep open/save revision checks and their replay cap in one place.
fn record_snapshot_edits(
    wb: &Workbook,
    keys: &[CellKey],
    revisions: &mut [u64],
    edits: &mut Vec<CellKey>,
    overflow: &mut bool,
) {
    if *overflow {
        return;
    }
    if revisions.len() == wb.sheets.len()
        && edits.len().saturating_add(keys.len()) <= CONCURRENT_EDIT_REPLAY_MAX_KEYS
    {
        let touched: std::collections::HashSet<_> = keys.iter().map(|key| key.0).collect();
        if wb.sheets.iter().enumerate().all(|(si, sh)| {
            touched.contains(&si) || sh.cell_revision() == revisions[si]
        }) {
            edits.extend_from_slice(keys);
            for si in touched {
                if let Some(sh) = wb.sheets.get(si) {
                    revisions[si] = sh.cell_revision();
                }
            }
            return;
        }
    }
    edits.clear();
    *overflow = true;
}

/// Register every committed input before choosing synchronous or deferred
/// calculation. Even a fully synchronous edit can race an older snapshot.
pub(crate) fn record_concurrent_inputs(host: &mut impl RecalcSchedHost, keys: &[CellKey]) {
    let ctx = host.ctx_mut();
    if ctx.tasks.open_rx.is_some() && !ctx.calc.deps_built && !ctx.joined_doc && !ctx.in_snapshot {
        record_snapshot_edits(
            ctx.wb, keys, &mut ctx.tasks.open_tracked_revs,
            &mut ctx.calc.open_edited_keys, &mut ctx.calc.open_edited_keys_overflow,
        );
    }
    if ctx.tasks.saving.is_some() && ctx.tasks.save_recalculating {
        record_snapshot_edits(
            ctx.wb, keys, &mut ctx.tasks.save_tracked_revs,
            &mut ctx.tasks.save_concurrent_edits, &mut ctx.tasks.save_concurrent_edits_overflow,
        );
    }
    if ctx.calc.bg_recalc_rx.is_some() {
        let edits = &mut ctx.calc.bg_recalc_concurrent_edits;
        if keys.len() <= 64 && edits.len().saturating_add(keys.len()) <= CONCURRENT_EDIT_REPLAY_MAX_KEYS {
            edits.extend_from_slice(keys);
        } else {
            // The dispatched seeds are still pending. Retry them against current
            // inputs instead of adopting the old result with an incomplete log.
            cancel_document_recalc(ctx.calc);
        }
    }
}

pub(crate) fn fast_recalc_cells_with_deadline(
    host: &mut impl RecalcSchedHost,
    keys: &[(usize, u32, u32)],
    deadline: Instant,
    seeds_already_evaluated: bool,
    deps_already_updated: bool,
) {
    if keys.is_empty() {
        return;
    }
    let has_links = {
        let ctx = host.ctx_mut();
        !ctx.wb.links.is_empty()
    };
    if has_links {
        let _ = host.sync_xlinks_from_open_tabs_inline();
    }
    record_concurrent_inputs(host, keys);
    let _ = flush_pending_dep_updates(host);
    let mut seeds_already_evaluated = seeds_already_evaluated;
    let mut deps_already_updated = deps_already_updated;
    // Bulk edits (> 2,000 cells): batch-update dependencies and try budgeted interactive closure
    // before falling back to background incremental dirty recalc, instead of throwing away the
    // dependency graph or forcing a full-workbook recalculation when few/no formulas are affected.
    if keys.len() > 2_000 {
        let mut dep_update_keys: Vec<CellKey> = Vec::new();
        let mut run_interactive_bulk = false;
        let mut defer_bulk_dep_updates = false;
        let needs_adaptive = {
            let ctx = host.ctx_mut();
            let mut too_many_dep_updates = false;
            if ctx.calc.deps_built && !ctx.calc.deps.requires_full_recalc()
                && !ctx.calc.deps.no_cell_updates_possible(ctx.wb)
            {
                // Pasting/filling formulas past `SYNC_DEP_UPDATE_MAX_CELLS` must never block
                // the UI thread with synchronous dependency graph mutation:
                // - When replacing >= half of all workbook formulas (or reaching the exact
                //   `BULK_DEP_REBUILD_MIN_UPDATES` threshold, fixed off-by-one by checking after
                //   push), fall back to `recalc_all_and_deps_adaptive` off the UI thread.
                // - Otherwise keep the graph incremental, but hand the batch update off to the
                //   background recalculation worker.
                let mut total_formulas: Option<usize> = None;
                for &k in keys {
                    if ctx.calc.deps.cell_needs_update(ctx.wb, k) {
                        dep_update_keys.push(k);
                        if dep_update_keys.len() > SYNC_DEP_UPDATE_MAX_CELLS {
                            let total = *total_formulas.get_or_insert_with(|| {
                                ctx.wb.sheets.iter().map(|s| s.formula_count()).sum()
                            });
                            let half = total / 2;
                            if dep_update_keys.len() >= half
                                || dep_update_keys.len() >= BULK_DEP_REBUILD_MIN_UPDATES
                            {
                                too_many_dep_updates = true;
                                break;
                            }
                        }
                    }
                }
                if !too_many_dep_updates && dep_update_keys.len() > SYNC_DEP_UPDATE_MAX_CELLS {
                    defer_bulk_dep_updates = true;
                }
            }
            let needs_full_for_spills_or_formulas = !ctx.calc.deps_built
                || ctx.wb.precision_as_displayed
                || ctx.calc.deps.requires_full_recalc()
                || bulk_edit_touches_spill_or_array_footprint(ctx.wb, keys)
                || too_many_dep_updates;
            if ctx.calc.manual_calc || ctx.wb.calc_manual || needs_full_for_spills_or_formulas {
                ctx.wb.calc_manual |= ctx.calc.manual_calc;
                true
            } else {
                false
            }
        };
        if needs_adaptive {
            recalc_all_and_deps_adaptive(host);
        } else if defer_bulk_dep_updates {
            {
                let ctx = host.ctx_mut();
                ctx.calc.pending_dep_updates.append(&mut dep_update_keys);
                if !ctx.tasks.needs_full {
                    ctx.tasks.dirty_recalc_seeds.extend(keys.iter().copied());
                    ctx.wb.calc_pending = true;
                    note_bg_recalc_edit_activity(ctx.tasks);
                }
            }
            cancel_silent_recalc(host);
        } else {
            update_dependencies_batch(host, &dep_update_keys);
            enum BulkAction {
                Done,
                CancelSilent,
                Interactive { no_formula_seeds: bool },
            }
            let action = {
                let ctx = host.ctx_mut();
                if ctx.tasks.needs_full {
                    if ctx.calc.bg_recalc_rx.is_some() {
                        BulkAction::CancelSilent
                    } else {
                        BulkAction::Done
                    }
                } else if ctx.calc.deps.is_empty() && dep_update_keys.is_empty() {
                    BulkAction::Done
                } else if !ctx.calc.pending_dep_updates.is_empty()
                    || !ctx.tasks.dirty_recalc_seeds.is_empty()
                    || ctx.calc.bg_recalc_rx.is_some()
                    || dep_update_keys.len() > 64
                {
                    ctx.tasks.dirty_recalc_seeds.extend(keys.iter().copied());
                    note_bg_recalc_edit_activity(ctx.tasks);
                    BulkAction::CancelSilent
                } else {
                    BulkAction::Interactive {
                        no_formula_seeds: dep_update_keys.is_empty(),
                    }
                }
            };
            match action {
                BulkAction::Done => {}
                BulkAction::CancelSilent => cancel_silent_recalc(host),
                BulkAction::Interactive { no_formula_seeds } => {
                    deps_already_updated = true;
                    seeds_already_evaluated = no_formula_seeds;
                    run_interactive_bulk = true;
                }
            }
        }
        if !run_interactive_bulk {
            return;
        }
    }
    if !deps_already_updated {
        ensure_deps_ready_or_bg(host);
        let deps_built = host.ctx_mut().calc.deps_built;
        if deps_built {
            update_dependencies_batch(host, keys);
        }
    }
    enum EarlyExit {
        Continue,
        Done,
        CancelAndDone,
    }
    let early = {
        let ctx = host.ctx_mut();
        if ctx.calc.manual_calc {
            ctx.wb.calc_manual = true;
            if ctx.calc.deps_built && ctx.calc.pending_dep_updates.is_empty() {
                sheetcore::formula::mark_pending(ctx.wb, &ctx.calc.deps, keys);
            } else {
                ctx.wb.calc_pending = true;
                ctx.wb.calc_pending_sheets.extend(0..ctx.wb.sheets.len());
            }
            *ctx.status = "手动计算：已标记待计算（按 F9 或“开始计算”重算）".into();
            EarlyExit::Done
        } else if !ctx.calc.pending_dep_updates.is_empty() {
            // If a background worker still holds `Arc<Deps>` and formula dependencies are queued in
            // `pending_dep_updates`, avoid mutating/cloning `Deps` on UI thread: defer to incremental BG dirty recalc.
            let need_cancel = ctx.calc.bg_recalc_rx.is_none();
            if !ctx.tasks.needs_full {
                ctx.tasks.dirty_recalc_seeds.extend(keys.iter().copied());
                ctx.wb.calc_pending = true;
                note_bg_recalc_edit_activity(ctx.tasks);
            }
            if need_cancel {
                EarlyExit::CancelAndDone
            } else {
                EarlyExit::Done
            }
        } else {
            // Guard UI thread when pasting many complex formula seeds into a large workbook:
            // `recalc_interactive_plan` evaluates all edited formula seeds synchronously before budgeting.
            let total_cells: usize = ctx.wb.sheets.iter().map(|s| s.len()).sum();
            if !seeds_already_evaluated
                && total_cells > 1_200
                && ctx.calc.deps_built
                && !ctx.tasks.needs_full
                && !ctx.wb.calc_manual
            {
                let formula_seeds = keys
                    .iter()
                    .filter(|&&(si, r, c)| {
                        ctx.wb
                            .sheets
                            .get(si)
                            .and_then(|s| s.get(r, c))
                            .is_some_and(|cell| cell.formula.is_some())
                    })
                    .take(65)
                    .count();
                if formula_seeds > 64 {
                    ctx.tasks.dirty_recalc_seeds.extend(keys.iter().copied());
                    note_bg_recalc_edit_activity(ctx.tasks);
                    EarlyExit::CancelAndDone
                } else {
                    EarlyExit::Continue
                }
            } else {
                EarlyExit::Continue
            }
        }
    };
    match early {
        EarlyExit::Done => return,
        EarlyExit::CancelAndDone => {
            cancel_silent_recalc(host);
            return;
        }
        EarlyExit::Continue => {}
    }

    enum PlanAction {
        None,
        CancelSilent,
        RequestSilentBg,
    }
    let action = {
        let ctx = host.ctx_mut();
        let today_serial = (ctx.calc.deps_built && ctx.calc.deps.today_refresh_due(ctx.wb))
            .then(|| Deps::today_clock_serial(ctx.wb));
        let viewport = active_viewport_hint(&ctx);
        let spill_before = capture_spill_shapes(ctx.wb);
        let plan = sheetcore::formula::recalc_interactive_plan_with_deadline_and_viewport(
            ctx.wb,
            &ctx.calc.deps,
            keys,
            ctx.calc.deps_built,
            deadline,
            seeds_already_evaluated,
            viewport,
        );
        let interactive_cycles = sheetcore::formula::take_cycle_cells();
        refresh_changed_spill_watches(ctx.calc, ctx.wb, &spill_before, keys);
        // Refresh tracked save revisions after interactive formula evaluation so formula-cache
        // updates produced by this tracked edit (same-sheet or cross-sheet) do not invalidate
        // `tracked_revs_ok` or trigger false overflow on subsequent edits during the save.
        if ctx.tasks.saving.is_some()
            && ctx.tasks.save_recalculating
            && !ctx.tasks.save_concurrent_edits_overflow
            && ctx.tasks.save_tracked_revs.len() == ctx.wb.sheets.len()
        {
            for (slot, sh) in ctx.tasks.save_tracked_revs.iter_mut().zip(&ctx.wb.sheets) {
                *slot = sh.cell_revision();
            }
        }
        use sheetcore::formula::InteractiveRecalc;
        crate::diagnostic_cache::record_runtime_cycles_incremental(
            Some(ctx.doc_uid),
            ctx.wb,
            ctx.calc.deps_built.then_some(ctx.calc.deps.as_ref()),
            keys,
            matches!(plan, InteractiveRecalc::Complete),
            interactive_cycles,
        );
        match plan {
            InteractiveRecalc::BackgroundFull => {
                mark_save_concurrent_overflow(ctx.tasks);
                if ctx.tasks.open_rx.is_some()
                    && !ctx.calc.deps_built
                    && !ctx.calc.open_edited_keys_overflow
                {
                    // `keys` were already tracked in `open_edited_keys` / `open_tracked_revs`;
                    // keep `open_edited_keys_overflow = false` so `OpenMsg::DepsReady`/`Recalced`
                    // can still patch loaded `Deps` incrementally once the open worker returns.
                    ctx.tasks.structural_recalc = None;
                    ctx.tasks.needs_full = true;
                    ctx.tasks.dirty_recalc_seeds.clear();
                    note_bg_recalc_edit_activity(ctx.tasks);
                    PlanAction::CancelSilent
                } else if ctx.calc.bg_recalc_rx.is_none()
                    || keys.len() > 64
                    || !ctx.tasks.needs_full
                {
                    // If an incremental worker (`!needs_full`) was in flight, cancel it and
                    // schedule a full background recalculation so it can never return and
                    // overwrite/downgrade `needs_full` while Hop 3+ dependents remain stale.
                    PlanAction::RequestSilentBg
                } else {
                    ctx.tasks.needs_full = true;
                    note_bg_recalc_edit_activity(ctx.tasks);
                    PlanAction::None
                }
            }
            InteractiveRecalc::BackgroundDirty if !ctx.tasks.needs_full => {
                ctx.tasks.dirty_recalc_seeds.extend(keys.iter().copied());
                note_bg_recalc_edit_activity(ctx.tasks);
                if ctx.calc.bg_recalc_rx.is_none() || keys.len() > 64 {
                    PlanAction::CancelSilent
                } else {
                    PlanAction::None
                }
            }
            InteractiveRecalc::Complete => {
                if let Some(serial) = today_serial
                    && Arc::strong_count(&ctx.calc.deps) == 1
                {
                    Arc::make_mut(&mut ctx.calc.deps).note_today_evaluated(serial);
                }
                PlanAction::None
            }
            _ => PlanAction::None,
        }
    };
    match action {
        PlanAction::None => {}
        PlanAction::CancelSilent => cancel_silent_recalc(host),
        PlanAction::RequestSilentBg => request_silent_bg_recalc(host),
    }
}

pub(crate) fn recalc_and_broadcast(host: &mut impl RecalcSchedHost, keys: &[(usize, u32, u32)]) {
    fast_recalc_cells(host, keys);
    host.broadcast_cells(keys);
}

// ============================================================================
// 4. Structural Recalculation & Adaptive Full Recalc
// ============================================================================

pub(crate) fn structural_updates(
    wb: &Workbook,
    calc: &DocCalcState,
    tasks: &DocumentTasks,
    sheet: usize,
    op: &sheetcore::structural::Structural,
) -> StructuralRecalc {
    if !calc.deps_built
        || calc.deps_pending
        || tasks.recalc_pending()
        || wb.calc_pending
        || !calc.deps.can_reuse_calculated_sheets(wb)
    {
        return StructuralRecalc::Full;
    }
    if !calc.deps.supports_structural(wb) {
        return StructuralRecalc::Background(sheet, op.clone(), true);
    }
    match calc.deps.structural_updates(wb, sheet, op, 2_000) {
        Some(keys) => StructuralRecalc::Local(keys),
        None if wb.calc_manual || calc.manual_calc => StructuralRecalc::Full,
        None => StructuralRecalc::Background(sheet, op.clone(), false),
    }
}

pub(crate) fn recalc_after_structural(
    host: &mut impl RecalcSchedHost,
    updates: StructuralRecalc,
) {
    {
        let ctx = host.ctx_mut();
        if ctx.tasks.open_rx.is_some() {
            ctx.calc.open_edited_keys_overflow = true;
        }
        mark_save_concurrent_overflow(ctx.tasks);
    }
    let keys = match updates {
        StructuralRecalc::Local(keys) => keys,
        StructuralRecalc::Full => {
            recalc_all_and_deps_adaptive(host);
            return;
        }
        StructuralRecalc::Background(sheet, op, complex) => {
            let flushed = flush_pending_dep_updates(host);
            let deps_fresh = host.ctx_mut().calc.deps_built && flushed;
            if deps_fresh && complex {
                let maybe_graph = {
                    let ctx = host.ctx_mut();
                    if ctx.wb.sheets.iter().map(|s| s.len()).sum::<usize>() <= 2_000 {
                        ctx.calc
                            .deps
                            .recalc_structural_sheets(ctx.wb, sheet, &false.into())
                    } else {
                        None
                    }
                };
                if let Some(graph) = maybe_graph {
                    let cyc = sheetcore::formula::take_cycle_cells();
                    {
                        let ctx = host.ctx_mut();
                        crate::diagnostic_cache::record_runtime_cycles_full(
                            Some(ctx.doc_uid),
                            ctx.wb,
                            cyc,
                        );
                    }
                    set_deps(host, graph.into());
                    return;
                }
            }
            request_silent_bg_recalc(host);
            let ctx = host.ctx_mut();
            if deps_fresh {
                ctx.tasks.structural_recalc = Some(StructuralCalculation {
                    generation: *ctx.doc_gen,
                    sheet,
                    op,
                    complex,
                    graph: ctx.calc.deps.clone(),
                });
            }
            ctx.calc.deps_built = false;
            return;
        }
    };
    if keys.is_empty() {
        return;
    }
    update_dependencies_batch(host, &keys);
    let flushed = flush_pending_dep_updates(host);
    let need_cancel = {
        let ctx = host.ctx_mut();
        let deps_fresh = ctx.calc.deps_built && flushed;
        if ctx.wb.calc_manual || ctx.calc.manual_calc {
            ctx.wb.calc_manual = true;
            if deps_fresh {
                sheetcore::formula::mark_pending(ctx.wb, &ctx.calc.deps, &keys);
            } else {
                ctx.wb.calc_pending = true;
                ctx.wb.calc_pending_sheets.extend(0..ctx.wb.sheets.len());
            }
            false
        } else if deps_fresh && ctx.wb.sheets.iter().map(|s| s.len()).sum::<usize>() <= 2_000 {
            let spill_before = capture_spill_shapes(ctx.wb);
            sheetcore::formula::recalc_dirty(ctx.wb, &ctx.calc.deps, &keys);
            let cyc = sheetcore::formula::take_cycle_cells();
            refresh_changed_spill_watches(ctx.calc, ctx.wb, &spill_before, &keys);
            for &key in &keys {
                let has_spill = ctx
                    .wb
                    .sheets
                    .get(key.0)
                    .is_some_and(|sh| sh.spill_shapes.contains_key(&CellRef::new(key.1, key.2)));
                if has_spill || ctx.calc.deps.tracks_spill(key) {
                    if Arc::strong_count(&ctx.calc.deps) > 1 {
                        ctx.calc.pending_dep_updates.push(key);
                    } else {
                        Arc::make_mut(&mut ctx.calc.deps).refresh_spill_watch(ctx.wb, key);
                    }
                }
            }
            ctx.wb.mark_recalc_synced();
            crate::diagnostic_cache::record_runtime_cycles_incremental(
                Some(ctx.doc_uid),
                ctx.wb,
                Some(ctx.calc.deps.as_ref()),
                &keys,
                true,
                cyc,
            );
            false
        } else {
            ctx.tasks.dirty_recalc_seeds.extend(keys);
            ctx.wb.calc_pending = true;
            note_bg_recalc_edit_activity(ctx.tasks);
            true
        }
    };
    if need_cancel {
        cancel_silent_recalc(host);
    }
}

/// 同步全表重算与后台静默重算切换阈值（按全工作簿非空单元格总数，供 M5.5 `T-1/T/T+1` 阈值回归直接引用）。
pub(crate) const SYNC_RECALC_CELL_THRESHOLD: usize = 2_000;

/// Choosing synchronous or background recalculation only reads per-sheet counts.
pub(crate) fn recalc_all_and_deps_adaptive(host: &mut impl RecalcSchedHost) {
    schedule_full_refresh(host, false);
}

/// Reuse the same cancellation, receipt and manual-mode rules for a remote
/// layout change. Defer those jobs past the current network polling frame.
fn schedule_full_refresh(host: &mut impl RecalcSchedHost, defer: bool) {
    {
        let ctx = host.ctx_mut();
        if ctx.tasks.open_rx.is_some() {
            ctx.calc.open_edited_keys_overflow = true;
        }
        mark_save_concurrent_overflow(ctx.tasks);
        ctx.tasks.structural_recalc = None;
    }
    cancel_silent_recalc(host);
    let need_bg = {
        let ctx = host.ctx_mut();
        if let Some(rx) = ctx.calc.bg_deps_rx.take()
            && let Ok((_, _, _, deps)) = rx.try_recv()
        {
            drop_large_deps_and_collect(deps.into());
        }
        ctx.calc.pending_dep_updates.clear();
        ctx.tasks.dirty_recalc_seeds.clear();
        ctx.tasks.needs_full = false;
        if ctx.wb.sheets.iter().all(|s| {
            !s.has_formulas()
                && s.arrays.is_empty()
                && s.spilled.is_empty()
                && s.spill_shapes.is_empty()
        }) {
            ctx.wb.calc_pending = false;
            ctx.wb.calc_pending_sheets.clear();
            replace_deps(&mut ctx.calc.deps, Default::default());
            ctx.calc.pending_dep_updates.clear();
            ctx.calc.deps_built = true;
            crate::diagnostic_cache::record_runtime_cycles_full(
                Some(ctx.doc_uid),
                ctx.wb,
                HashSet::new(),
            );
            return;
        }
        if !defer
            && ctx.wb.sheets.iter().map(|sh| sh.len()).sum::<usize>() <= SYNC_RECALC_CELL_THRESHOLD
        {
            let was_manual = ctx.wb.calc_manual;
            sheetcore::formula::recalc_all(ctx.wb);
            let cyc = sheetcore::formula::take_cycle_cells();
            if !was_manual {
                crate::diagnostic_cache::record_runtime_cycles_full(
                    Some(ctx.doc_uid),
                    ctx.wb,
                    cyc,
                );
            }
            let rebuilt: Arc<Deps> = Deps::build_after_recalc(ctx.wb).into();
            replace_deps(&mut ctx.calc.deps, rebuilt);
            ctx.calc.pending_dep_updates.clear();
            ctx.calc.deps_built = true;
            false
        } else if ctx.wb.calc_manual {
            sheetcore::formula::recalc_all(ctx.wb); // Manual mode only marks sheets that contain formulas.
            ctx.calc.deps_built = false;
            false
        } else {
            ctx.calc.deps_built = false;
            true
        }
    };
    if need_bg {
        request_silent_bg_recalc(host);
    }
}

// ============================================================================
// 5. Filter Visibility Recalculation
// ============================================================================

/// 按当前规则重算筛选隐藏的行（使用零分配原生 `Value` 匹配与多核分块求值，消除百万行 `display()` 阻塞；含日期分组或颜色筛选时自动走样式感知路径）
pub(crate) fn recalc_filter_hidden(host: &mut impl RecalcSchedHost) {
    let si = host.ctx_mut().sheet_idx;
    recalc_filter_hidden_on(host, si);
}

pub(crate) fn recalc_filter_hidden_on(host: &mut impl RecalcSchedHost, sheet_idx: usize) {
    let shared = host.only_shared_cell_edits();
    let delegated = host.is_delegated_collab_client();
    let visibility_changed = {
        let ctx = host.ctx_mut();
        let Some(sheet) = ctx.wb.sheets.get(sheet_idx) else {
            return;
        };
        if sheet.filters().next().is_none() && sheet.hidden_rows.is_empty() {
            return;
        }
        // Preserve explicitly active In-Place Advanced Filter hidden rows (never wipe them
        // on Sort/Dedup/CellShift/Table-growth). Ordinary filtered Excel Tables always have
        // `in_place_advanced_filter == false` and recompute normally.
        if sheet.has_active_in_place_advanced_filter() {
            return;
        }
        let hidden = if sheet.tables.iter().any(|t| t.filter.is_some()) {
            ctx.wb.filtered_rows_for_sheet(sheet_idx)
        } else {
            sheet
                .filter
                .as_ref()
                .map(|f| {
                    let needs_rich = !f.date_groups.is_empty()
                        || !f.color_filters.is_empty()
                        || !f.multi_color_filters.is_empty()
                        || !f.top_filters.is_empty()
                        || !f.dynamic_filters.is_empty()
                        || f.allows_need_styles(sheet, &ctx.wb.styles)
                        || sheet.merges.iter().any(|&(mr1, mc1, mr2, mc2)| {
                            mr1 > f.range.0 && mr2 > mr1 && mc1 <= f.range.3 && mc2 >= f.range.1
                        })
                        || f.criteria.values().any(|c| {
                            c.second.is_some()
                                || c.val.contains('*')
                                || c.val.contains('?')
                                || c.val.contains('~')
                        });
                    if !needs_rich {
                        filter_choices::compute_filter_hidden_fast(sheet, f)
                    } else {
                        f.hidden_row_intervals_in_workbook(&ctx.wb, sheet_idx)
                    }
                })
                .unwrap_or_default()
        };
        let sh = ctx.wb.sheet_mut(sheet_idx);
        let visibility_changed = sh.hidden_rows != hidden;
        if visibility_changed {
            sh.hidden_rows = hidden;
        }
        sh.in_place_advanced_filter = false;
        sh.filter_dirty = true;
        *ctx.doc_gen = ctx.doc_gen.wrapping_add(1);
        visibility_changed
    };
    if visibility_changed {
        recalc_after_filter_visibility_change(host, sheet_idx);
    }
    let ctx = host.ctx_mut();
    if shared && delegated && !ctx.room_lost {
        *ctx.shared_cell_generation = Some((ctx.doc_uid, *ctx.doc_gen));
    }
}

/// 筛选隐藏行集合变化后立即重算 `SUBTOTAL` / `AGGREGATE` 等可见性敏感公式（自动筛选与高级筛选共用）。
pub(crate) fn recalc_after_filter_visibility_change(
    host: &mut impl RecalcSchedHost,
    sheet_idx: usize,
) {
    {
        let ctx = host.ctx_mut();
        mark_save_concurrent_overflow(ctx.tasks);
        if ctx.calc.deps.is_empty() && ctx.wb.sheets.iter().any(|sheet| sheet.has_formulas()) {
            ctx.calc.deps_built = false;
        }
    }
    let flushed = flush_pending_dep_updates(host);
    enum VisAction {
        None,
        FullAdaptive,
        CancelSilent,
    }
    let action = {
        let ctx = host.ctx_mut();
        let seeds = (ctx.calc.deps_built && flushed)
            .then(|| ctx.calc.deps.visibility_seeds(sheet_idx))
            .flatten();
        match seeds {
            None => VisAction::FullAdaptive,
            Some(seeds) if seeds.is_empty() => VisAction::None,
            Some(seeds) if ctx.wb.calc_manual || ctx.calc.manual_calc => {
                sheetcore::formula::mark_pending(ctx.wb, &ctx.calc.deps, &seeds);
                VisAction::None
            }
            Some(seeds) if ctx.wb.sheets.iter().map(|sheet| sheet.len()).sum::<usize>() <= 2_000 => {
                let spill_before = capture_spill_shapes(ctx.wb);
                sheetcore::formula::recalc_dirty(ctx.wb, &ctx.calc.deps, &seeds);
                let cyc = sheetcore::formula::take_cycle_cells();
                refresh_changed_spill_watches(ctx.calc, ctx.wb, &spill_before, &seeds);
                crate::diagnostic_cache::record_runtime_cycles_incremental(
                    Some(ctx.doc_uid),
                    ctx.wb,
                    Some(ctx.calc.deps.as_ref()),
                    &seeds,
                    true,
                    cyc,
                );
                VisAction::None
            }
            Some(seeds) if !ctx.tasks.needs_full => {
                ctx.tasks.dirty_recalc_seeds.extend(seeds);
                note_bg_recalc_edit_activity(ctx.tasks);
                VisAction::CancelSilent
            }
            Some(_) => VisAction::None,
        }
    };
    match action {
        VisAction::None => {}
        VisAction::FullAdaptive => recalc_all_and_deps_adaptive(host),
        VisAction::CancelSilent => cancel_silent_recalc(host),
    }
}

// ============================================================================
// 6. Formula Precedents / Dependents Tracing & Audit Jump
// ============================================================================

/// 公式里引用了 `rects` 的单元格，不含 `rects` 本身；`all_levels` 时接着找引用它们的单元格。
/// 易失函数等只在重算时才牵连到的公式不算。近的在前，超过 4096 格时只给前面一部分并返回 `true`。
fn dependents_by_reference(
    wb: &Workbook,
    deps: &Deps,
    si: usize,
    rects: &[(u32, u32, u32, u32)],
    all_levels: bool,
) -> (Vec<CellKey>, bool) {
    const MOST: usize = 4096;
    // 一次最多取这么多，其中可能有选区内的和已经找到的。
    const BATCH: usize = 65_536;
    let selected = |&(s, r, c): &CellKey| {
        s == si && rects.iter().any(|&(r1, c1, r2, c2)| (r1..=r2).contains(&r) && (c1..=c2).contains(&c))
    };
    // 数组公式的整块结果都随公式变化。
    let result_of = |(s, r, c): CellKey| {
        let sh = &wb.sheets[s];
        let at = CellRef::new(r, c);
        let spill = sh.spill_shapes.get(&at).map(|&(h, w)| (r, c, r + h.max(1) - 1, c + w.max(1) - 1));
        let array = || sh.arrays.iter().find(|(anchor, _)| *anchor == at).map(|&(_, rect)| rect);
        (s, spill.or_else(array).unwrap_or((r, c, r, c)))
    };
    let mut found: Vec<CellKey> = Vec::new();
    let mut seen: HashSet<CellKey> = HashSet::new();
    let mut more = false;
    let mut level: Vec<(usize, (u32, u32, u32, u32))> = rects.iter().map(|&rect| (si, rect)).collect();
    while !level.is_empty() {
        let from = found.len();
        for (s, (r1, c1, r2, c2)) in level.drain(..) {
            let (local, cross) = deps.direct_dependents_of_rect(s, r1, c1, r2, c2, BATCH, BATCH);
            more |= local.len() == BATCH || cross.len() == BATCH;
            let cells = local.into_iter().map(|(r, c)| (s, r, c)).chain(cross);
            found.extend(cells.filter(|key| !selected(key) && seen.insert(*key)));
            if found.len() > MOST {
                break;
            }
        }
        found[from..].sort_unstable();
        if found.len() > MOST {
            found.truncate(MOST);
            return (found, true);
        }
        if all_levels {
            level.extend(found[from..].iter().map(|&key| result_of(key)));
        }
    }
    (found, more)
}

/// Ctrl+[ / Ctrl+]（含 Ctrl+Shift+[ / ]）及定位条件「引用/从属单元格」：
/// 支持单格或多格选区，追踪直接或所有级别引用/从属（支持跨表并写入返回栈）。
pub(crate) fn jump_precedents_or_dependents(
    host: &mut impl RecalcSchedHost,
    precedents: bool,
    all_levels: bool,
) {
    let rects = host.sel_rects();
    if !precedents {
        let (need_build, bg_running, is_large) = {
            let ctx = host.ctx_mut();
            let bg = ctx.calc.bg_deps_rx.is_some()
                || ctx.calc.bg_recalc_rx.is_some()
                || (ctx.tasks.open_rx.is_some() && !ctx.joined_doc && !ctx.in_snapshot);
            let total_cells: usize = ctx.wb.sheets.iter().map(|s| s.len()).sum();
            (!ctx.calc.deps_built, bg, total_cells > 1_200)
        };
        if need_build {
            if bg_running || is_large {
                if !bg_running {
                    ensure_deps_ready_or_bg(host);
                }
                *host.ctx_mut().status = "正在后台构建公式依赖索引，请稍后再试".into();
                return;
            }
            let built: Arc<Deps> = Deps::build(host.ctx_mut().wb).into();
            set_deps(host, built);
            host.ctx_mut().calc.deps_built = true;
        } else if !flush_pending_dep_updates(host) {
            *host.ctx_mut().status = "公式依赖正在更新，请稍后再试".into();
            return;
        }
    }
    let jump_plan = {
        let ctx = host.ctx_mut();
        let si = ctx.sheet_idx;
        let (ar, ac) = *ctx.sel;
        // 引用单元格逐格读选区里的公式（单格时即 sel，多格时上限 4096 格防整列卡死）。
        let mut seeds: Vec<(u32, u32)> = Vec::new();
        let mut cut_off = false;
        let sh_used = ctx.wb.sheet(si).used_bounds().filter(|_| precedents);
        'seed_loop: for &(mut r1, mut c1, mut r2, mut c2) in &rects {
            if !precedents {
                break;
            }
            if (r1 == 0 && r2 >= 1_048_000) || (c1 == 0 && c2 >= 16_000) {
                if let Some((ur1, uc1, ur2, uc2)) = sh_used {
                    r1 = r1.max(ur1);
                    c1 = c1.max(uc1);
                    r2 = r2.min(ur2);
                    c2 = c2.min(uc2);
                    if r1 > r2 || c1 > c2 {
                        continue;
                    }
                } else {
                    continue;
                }
            }
            for r in r1..=r2 {
                for c in c1..=c2 {
                    if seeds.len() >= 4096 {
                        cut_off = true;
                        break 'seed_loop;
                    }
                    seeds.push((r, c));
                }
            }
        }
        if seeds.is_empty() {
            seeds.push((ar, ac));
        }
        let mut targets: Vec<(usize, u32, u32, u32, u32)> = Vec::new();
        if precedents {
            let mut formulas_found = 0usize;
            let mut unique = HashSet::new();
            let mut push_refs = |wb: &Workbook,
                             (src_si, row, col): CellKey,
                             formula: &str,
                             out: &mut Vec<(usize, u32, u32, u32, u32)>| {
                for rr in sheetcore::formula::deps::refs_of_at(wb, src_si, row, col, formula) {
                    if rr.r1 < 0 || rr.c1 < 0 {
                        continue;
                    }
                    let t = (
                        rr.sheet,
                        rr.r1 as u32,
                        rr.c1 as u32,
                        rr.r2.max(rr.r1) as u32,
                        rr.c2.max(rr.c1) as u32,
                    );
                    if unique.insert(t) {
                        out.push(t);
                        if out.len() > 4096 {
                            break;
                        }
                    }
                }
            };
            for &(sr, sc) in &seeds {
                if let Some(f) = ctx.wb.sheet(si).get(sr, sc).and_then(|x| x.formula.clone()) {
                    formulas_found += 1;
                    push_refs(ctx.wb, (si, sr, sc), &f, &mut targets);
                    if targets.len() > 4096 {
                        break;
                    }
                }
            }
            if formulas_found == 0 && !cut_off {
                *ctx.status = "选中单元格没有公式".into();
                return;
            }
            if all_levels {
                // Traverse only occupied cells in each rectangle. The UI budget is
                // shared across all levels, including overlapping rectangles.
                let mut seen: HashSet<CellKey> = HashSet::new();
                let mut scanned = 0usize;
                let mut cursor = 0usize;
                'walk: while cursor < targets.len() && targets.len() <= 4096 {
                    let (sheet, r1, c1, r2, c2) = targets[cursor];
                    cursor += 1;
                    let Some(sh) = ctx.wb.sheets.get(sheet) else {
                        continue;
                    };
                    for (at, cell) in sh.iter_rect_views((r1, c1, r2, c2)) {
                        if scanned >= 65_536 {
                            cut_off = true;
                            break 'walk;
                        }
                        scanned += 1;
                        let Some(formula) = cell.formula_ref() else {
                            continue;
                        };
                        let key = (sheet, at.row, at.col);
                        if !seen.insert(key) {
                            continue;
                        }
                        if seen.len() > 4096 {
                            cut_off = true;
                            break 'walk;
                        }
                        push_refs(ctx.wb, key, formula.as_cow().as_ref(), &mut targets);
                        if targets.len() > 4096 {
                            break 'walk;
                        }
                    }
                }
            }
            if targets.len() > 4096 {
                cut_off = true;
                targets.truncate(4096);
            }
        } else {
            let (cells, more) = dependents_by_reference(ctx.wb, &ctx.calc.deps, si, &rects, all_levels);
            targets.extend(cells.into_iter().map(|(tsi, r, c)| (tsi, r, c, r, c)));
            cut_off = more;
        }
        if targets.is_empty() {
            *ctx.status = if cut_off {
                crate::structural_ops::PARTIAL_SELECTION_MSG.into()
            } else if precedents {
                "选中的单元格未引用其他单元格".into()
            } else {
                "没有其他单元格引用选中的单元格".into()
            };
            return;
        }
        let mut sheet_order: Vec<usize> = Vec::new();
        if targets.iter().any(|t| t.0 == si) {
            sheet_order.push(si);
        }
        for t in &targets {
            if !sheet_order.contains(&t.0) {
                sheet_order.push(t.0);
            }
        }
        let grouped: Vec<(usize, Vec<(u32, u32, u32, u32)>)> = sheet_order
            .into_iter()
            .map(|tsi| {
                let rects = targets
                    .iter()
                    .filter(|t| t.0 == tsi)
                    .map(|&(_, a, b, c2, d)| (a, b, c2, d))
                    .collect();
                (tsi, rects)
            })
            .collect();
        (si, ar, ac, grouped, cut_off)
    };

    let (si, ar, ac, grouped, cut_off) = jump_plan;
    let mut selected_target: Option<(usize, Vec<(u32, u32, u32, u32)>, bool)> = None;
    let mut only_hidden = true;
    for (tsi, rects) in grouped {
        if host.ctx_mut().wb.sheet(tsi).is_hidden() {
            continue;
        }
        only_hidden = false;
        let (filtered, partial) = host.filter_selectable_rects_on(tsi, rects);
        if !filtered.is_empty() {
            selected_target = Some((tsi, filtered, partial));
            break;
        }
    }
    let Some((target_sheet, on_sheet, partial)) = selected_target else {
        if only_hidden {
            *host.ctx_mut().status = "相关单元格都在隐藏的工作表里，请先取消隐藏".into();
        } else {
            host.block_selection();
        }
        return;
    };
    if target_sheet != host.ctx_mut().sheet_idx && !host.switch_sheet_view(target_sheet) {
        return;
    }
    host.push_goto_history(si, ar, ac);
    let first = on_sheet[0];
    let partial = partial || cut_off || on_sheet.len() > 1025;
    {
        let ctx = host.ctx_mut();
        *ctx.sel = (first.0, first.1);
        *ctx.sel_end = (first.2, first.3);
        *ctx.extra_sel = on_sheet.into_iter().skip(1).take(1024).collect();
        *ctx.nav_rect = None;
    }
    host.ensure_visible();
    *host.ctx_mut().status = format!(
        "已跳转到{}{} {}（按 Ctrl+G / F5 回车可返回原位）",
        if all_levels { "所有级别" } else { "直接" },
        if precedents { "引用单元格" } else { "从属单元格" },
        cell_name(first.0, first.1)
    );
    if partial {
        host.ctx_mut().status.push_str("。");
        host.ctx_mut().status.push_str(crate::structural_ops::PARTIAL_SELECTION_MSG);
    }
}

/// 追踪引用单元格：给选区里的公式格画「来源 → 本格」的箭头（含跨工作表虚线箭头与可跳转图标）
pub(crate) fn trace_precedents(host: &mut impl RecalcSchedHost) {
    let (r1, c1, r2, c2) = host.sel_rect();
    let ctx = host.ctx_mut();
    let used = ctx.wb.sheet(ctx.sheet_idx).used_bounds();
    let mut arrows: Vec<((u32, u32, u32, u32), (u32, u32))> = Vec::new();
    let mut cross_map: BTreeMap<(u32, u32), Vec<(usize, u32, u32, u32, u32)>> = BTreeMap::new();
    for r in r1..=r2.min(r1 + 20) {
        for c in c1..=c2.min(c1 + 20) {
            let Some(f) = ctx
                .wb
                .sheet(ctx.sheet_idx)
                .get(r, c)
                .and_then(|x| x.formula.clone())
            else {
                continue;
            };
            for rect in sheetcore::formula::deps::refs_of_at(ctx.wb, ctx.sheet_idx, r, c, &f) {
                if rect.r1 < 0 || rect.c1 < 0 {
                    continue;
                }
                let (mut fr1, mut fc1) = (rect.r1 as u32, rect.c1 as u32);
                let (mut fr2, mut fc2) = (rect.r2.max(0) as u32, rect.c2.max(0) as u32);
                if rect.sheet != ctx.sheet_idx {
                    // These coordinates drive navigation, not just rendering.
                    if rect.sheet < ctx.wb.sheets.len() {
                        let list = cross_map.entry((r, c)).or_default();
                        let item = (rect.sheet, fr1, fc1, fr2, fc2);
                        if !list.contains(&item) && list.len() < 64 {
                            list.push(item);
                        }
                    }
                    continue;
                }
                // 整列/整行引用会是巨大区域：裁到已用范围，否则箭头算到几千列外去
                if let Some((_ur1, _uc1, ur2, uc2)) = used {
                    fr2 = fr2.min(ur2);
                    fc2 = fc2.min(uc2);
                    if fr1 > fr2 {
                        fr1 = fr2;
                    }
                    if fc1 > fc2 {
                        fc1 = fc2;
                    }
                }
                arrows.push(((fr1, fc1, fr2, fc2), (r, c)));
                if arrows.len() >= 64 {
                    break;
                }
            }
            if arrows.len() >= 64 {
                break;
            }
        }
    }
    let cross: Vec<((u32, u32), Vec<(usize, u32, u32, u32, u32)>)> =
        cross_map.into_iter().collect();
    let cross_total: usize = cross.iter().map(|(_, v)| v.len()).sum();
    if arrows.is_empty() && cross.is_empty() {
        *ctx.status = "选中的单元格没有公式引用".into();
    } else {
        let n = arrows.len();
        ctx.analysis.trace_sheet_idx = ctx.sheet_idx;
        ctx.analysis.trace_arrows = arrows;
        ctx.analysis.cross_sheet_traces = cross;
        ctx.analysis.cross_trace_popup = None;
        *ctx.status = if cross_total > 0 {
            format!(
                "已标出 {n} 条本表引用、{cross_total} 条跨表引用（点击虚线表图标可跳转，移去箭头可清除）"
            )
        } else {
            format!("已标出 {n} 条引用（移去箭头可清除）")
        };
    }
}

/// 追踪从属单元格：找出本表及其他工作表中哪些公式引用了选区，画「本格 → 它们」的箭头（含跨表虚线图标）
pub(crate) fn trace_dependents(host: &mut impl RecalcSchedHost) {
    let (r1, c1, r2, c2) = host.sel_rect();
    let use_deps = if host.ctx_mut().calc.deps_built {
        flush_pending_dep_updates(host)
    } else {
        false
    };
    let ctx = host.ctx_mut();
    let cur_si = ctx.sheet_idx;
    let mut arrows: Vec<((u32, u32, u32, u32), (u32, u32))> = Vec::new();
    let mut cross_targets: Vec<(usize, u32, u32, u32, u32)> = Vec::new();
    if use_deps {
        let (local_deps, cross_deps) =
            ctx.calc
                .deps
                .direct_dependents_of_rect(cur_si, r1, c1, r2, c2, 64, 64);
        for (r, c) in local_deps {
            arrows.push(((r1, c1, r2, c2), (r, c)));
        }
        for (si, r, c) in cross_deps {
            cross_targets.push((si, r, c, r, c));
        }
    } else {
        for si in 0..ctx.wb.sheets.len() {
            if arrows.len() >= 64 && cross_targets.len() >= 64 {
                break;
            }
            if (si == cur_si && arrows.len() >= 64)
                || (si != cur_si && cross_targets.len() >= 64)
            {
                continue;
            }
            for (k, view) in ctx.wb.sheet(si).formula_cells() {
                let Some(f_ref) = view.formula_ref() else {
                    continue;
                };
                let f_cow = f_ref.as_cow();
                let refs =
                    sheetcore::formula::deps::refs_of_at(ctx.wb, si, k.row, k.col, f_cow.as_ref());
                let hit = refs.iter().any(|x| {
                    x.sheet == cur_si
                        && x.r1 <= r2 as i64
                        && x.r2 >= r1 as i64
                        && x.c1 <= c2 as i64
                        && x.c2 >= c1 as i64
                });
                if hit {
                    if si == cur_si {
                        arrows.push(((r1, c1, r2, c2), (k.row, k.col)));
                        if arrows.len() >= 64 {
                            break;
                        }
                    } else {
                        cross_targets.push((si, k.row, k.col, k.row, k.col));
                        if cross_targets.len() >= 64 {
                            break;
                        }
                    }
                }
            }
        }
    }
    let cross = if cross_targets.is_empty() {
        Vec::new()
    } else {
        vec![((r1, c1), cross_targets)]
    };
    let cross_total: usize = cross.iter().map(|(_, v)| v.len()).sum();
    if arrows.is_empty() && cross.is_empty() {
        *ctx.status = "没有公式引用选中的单元格".into();
    } else {
        let n = arrows.len();
        ctx.analysis.trace_sheet_idx = ctx.sheet_idx;
        ctx.analysis.trace_arrows = arrows;
        ctx.analysis.cross_sheet_traces = cross;
        ctx.analysis.cross_trace_popup = None;
        *ctx.status = if cross_total > 0 {
            format!("已标出 {n} 个本表从属、{cross_total} 个跨表从属单元格（点击虚线表图标可跳转）")
        } else {
            format!("已标出 {n} 个从属单元格")
        };
    }
}

// ============================================================================
// 7. Standalone Unit Tests (MockHost, Zero SheetApp Dependency)
// ============================================================================

#[cfg(test)]
mod tests {
    mod dynamic_receipts;

    use super::*;
    use sheetcore::model::{Cell, Sheet, Value};
    use sheetcore::sort_filter::{CmpOp, Criterion, Filter};
    use sheetcore::structural::Structural;

    struct MockRecalcHost {
        wb: Workbook,
        sheet_idx: usize,
        sel: (u32, u32),
        sel_end: (u32, u32),
        extra_sel: Vec<(u32, u32, u32, u32)>,
        nav_rect: Option<(u32, u32, u32, u32)>,
        doc_gen: u64,
        doc_uid: u64,
        wb_epoch: u64,
        tasks: DocumentTasks,
        calc: DocCalcState,
        analysis: DocAnalysisState,
        cf_stats_gen: u64,
        status: String,
        joined_doc: bool,
        in_snapshot: bool,
        room_lost: bool,
        shared_cell_generation: Option<(u64, u64)>,
        broadcasted: Vec<(usize, u32, u32)>,
        ai_recalc_gens: Vec<u64>,
        goto_history: Vec<(usize, u32, u32)>,
        ensure_visible_calls: usize,
    }

    impl MockRecalcHost {
        fn new() -> Self {
            Self {
                wb: Workbook::new_blank(),
                sheet_idx: 0,
                sel: (0, 0),
                sel_end: (0, 0),
                extra_sel: Vec::new(),
                nav_rect: None,
                doc_gen: 1,
                doc_uid: 7,
                wb_epoch: 1,
                tasks: DocumentTasks::default(),
                calc: DocCalcState::new_blank(),
                analysis: DocAnalysisState::default(),
                cf_stats_gen: 0,
                status: String::new(),
                joined_doc: false,
                in_snapshot: false,
                room_lost: false,
                shared_cell_generation: None,
                broadcasted: Vec::new(),
                ai_recalc_gens: Vec::new(),
                goto_history: Vec::new(),
                ensure_visible_calls: 0,
            }
        }
    }

    impl RecalcSchedHost for MockRecalcHost {
        fn ctx_mut(&mut self) -> RecalcSchedCtx<'_> {
            RecalcSchedCtx {
                wb: &mut self.wb,
                sheet_idx: self.sheet_idx,
                sel: &mut self.sel,
                sel_end: &mut self.sel_end,
                extra_sel: &mut self.extra_sel,
                nav_rect: &mut self.nav_rect,
                doc_gen: &mut self.doc_gen,
                doc_uid: self.doc_uid,
                wb_epoch: self.wb_epoch,
                tasks: &mut self.tasks,
                calc: &mut self.calc,
                analysis: &mut self.analysis,
                cf_stats_gen: &mut self.cf_stats_gen,
                status: &mut self.status,
                joined_doc: self.joined_doc,
                in_snapshot: self.in_snapshot,
                room_lost: self.room_lost,
                shared_cell_generation: &mut self.shared_cell_generation,
            }
        }

        fn sel_rects(&self) -> Vec<(u32, u32, u32, u32)> {
            let mut v = self.extra_sel.clone();
            v.push(self.sel_rect());
            v
        }

        fn sel_rect(&self) -> (u32, u32, u32, u32) {
            (
                self.sel.0.min(self.sel_end.0),
                self.sel.1.min(self.sel_end.1),
                self.sel.0.max(self.sel_end.0),
                self.sel.1.max(self.sel_end.1),
            )
        }

        fn only_shared_cell_edits(&self) -> bool {
            false
        }

        fn is_delegated_collab_client(&self) -> bool {
            false
        }

        fn sync_xlinks_from_open_tabs_inline(&mut self) -> Vec<String> {
            Vec::new()
        }

        fn ai_recalculated(&mut self, gen_at: u64) {
            self.ai_recalc_gens.push(gen_at);
        }

        fn broadcast_cells(&mut self, keys: &[(usize, u32, u32)]) {
            self.broadcasted.extend_from_slice(keys);
        }

        fn push_goto_history(&mut self, si: usize, r: u32, c: u32) {
            self.goto_history.push((si, r, c));
        }

        fn switch_sheet_view(&mut self, idx: usize) -> bool {
            if idx < self.wb.sheets.len() {
                self.sheet_idx = idx;
                true
            } else {
                false
            }
        }

        fn ensure_visible(&mut self) {
            self.ensure_visible_calls += 1;
        }
    }

    #[test]
    fn fast_recalc_cells_updates_dependents_and_respects_manual_calc() {
        let mut host = MockRecalcHost::new();
        host.wb.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Number(10.0),
                formula: None,
            },
        );
        host.wb.sheet_mut(0).set(
            1,
            0,
            Cell {
                value: Value::Empty,
                formula: Some("=A1*3".into()),
            },
        );
        host.calc.deps_built = false;

        recalc_and_broadcast(&mut host, &[(0, 0, 0), (0, 1, 0)]);
        assert_eq!(host.wb.sheet(0).value(1, 0), Value::Number(30.0));
        assert!(host.calc.deps_built);
        assert_eq!(host.broadcasted, vec![(0, 0, 0), (0, 1, 0)]);

        // Manual calc marks pending without overwriting evaluated cached value.
        host.calc.manual_calc = true;
        host.wb.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Number(20.0),
                formula: None,
            },
        );
        fast_recalc_cells(&mut host, &[(0, 0, 0)]);
        assert!(host.wb.calc_manual);
        assert!(host.wb.calc_pending);
        assert_eq!(host.wb.sheet(0).value(1, 0), Value::Number(30.0));
        assert!(host.status.contains("手动计算"));
    }

    #[test]
    fn bulk_formula_fill_past_old_512_cliff_keeps_graph_and_stays_incremental() {
        // 3,000 lookup keys plus 2,500 newly filled formulas: far above the former 512-update
        // cliff that threw the dependency graph away and forced a full-workbook recalculation.
        let mut host = MockRecalcHost::new();
        for r in 0..3_000u32 {
            host.wb.sheet_mut(0).set(r, 0, Cell { value: Value::Number(f64::from(r)), formula: None });
        }
        host.calc.deps = Arc::new(Deps::build(&host.wb));
        host.calc.deps_built = true;
        let keys: Vec<CellKey> = (0..2_500u32).map(|r| (0, r, 2)).collect();
        for &(_, r, c) in &keys {
            host.wb.sheet_mut(0).set(
                r,
                c,
                Cell { value: Value::Empty, formula: Some(format!("=A{}*2", r + 1).as_str().into()) },
            );
        }
        fast_recalc_cells(&mut host, &keys);
        assert!(host.calc.deps_built, "bulk fill must not discard the dependency graph");
        assert!(!host.tasks.needs_full, "bulk fill must not degrade into a full recalculation");
        assert!(host.tasks.dirty_recalc_seeds.contains(&(0, 0, 2)));
        // Every filled formula is registered by the batch update: editing a lookup key reaches it.
        assert!(host.calc.deps.edit_closure(&[(0, 41, 0)]).contains(&(0, 41, 2)));
        assert!(host.calc.deps.edit_closure(&[(0, 2_499, 0)]).contains(&(0, 2_499, 2)));
    }

    #[test]
    fn fast_recalc_cells_prioritizes_visible_viewport_when_closure_exceeds_sync_cap() {
        // Large workbook (>1,200 cells) where editing A1 dirties 200 formulas (exceeding the 96-cell
        // synchronous closure cap). With `last_viewport` covering rows 1..=20, visible rows update
        // synchronously while off-screen rows are scheduled for background completion.
        let mut host = MockRecalcHost::new();
        host.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(1.0), formula: None });
        for r in 0..1_300u32 {
            host.wb.sheet_mut(0).set(r, 5, Cell { value: Value::Number(f64::from(r)), formula: None });
        }
        for r in 1..=200u32 {
            host.wb.sheet_mut(0).set(
                r,
                1,
                Cell { value: Value::Number(10.0), formula: Some("=$A$1*10".into()) },
            );
        }
        host.calc.deps = Arc::new(Deps::build(&host.wb));
        host.calc.deps_built = true;
        host.calc.last_viewport = Some((0, 1, 20, 0, 3));

        host.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(7.0), formula: None });
        fast_recalc_cells(&mut host, &[(0, 0, 0)]);

        assert_eq!(
            host.wb.sheet(0).value(1, 1),
            Value::Number(70.0),
            "visible viewport row must update synchronously"
        );
        assert_eq!(
            host.wb.sheet(0).value(20, 1),
            Value::Number(70.0),
            "bottom of visible viewport must update synchronously"
        );
        assert!(
            host.tasks.dirty_recalc_seeds.contains(&(0, 0, 0)),
            "off-screen rows remain scheduled for incremental background completion"
        );
        assert!(!host.tasks.needs_full, "viewport-priority fallback must stay incremental");
    }

    #[test]
    fn deferred_pending_dep_updates_block_worker_snapshot_until_released() {
        let mut host = MockRecalcHost::new();
        host.wb.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Number(2.0),
                formula: None,
            },
        );
        host.wb.sheet_mut(0).set(
            1,
            0,
            Cell {
                value: Value::Number(4.0),
                formula: Some("=A1*2".into()),
            },
        );
        recalc_all_and_deps_adaptive(&mut host);
        assert!(host.calc.deps_built);

        let worker_hold = host.calc.deps.clone();
        host.wb.sheet_mut(0).set(
            1,
            0,
            Cell {
                value: Value::Empty,
                formula: Some("=A1+B1".into()),
            },
        );
        update_dependency(&mut host, (0, 1, 0));
        assert_eq!(host.calc.pending_dep_updates, vec![(0, 1, 0)]);
        assert!(fresh_deps_for_worker(&mut host).is_none());

        drop(worker_hold);
        let fresh = fresh_deps_for_worker(&mut host);
        assert!(fresh.is_some());
        assert!(host.calc.pending_dep_updates.is_empty());
    }

    #[test]
    fn structural_updates_and_recalc_after_structural_recomputes_shifted_formulas() {
        let mut host = MockRecalcHost::new();
        host.wb.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Number(5.0),
                formula: None,
            },
        );
        host.wb.sheet_mut(0).set(
            1,
            0,
            Cell {
                value: Value::Number(15.0),
                formula: Some("=A1*3".into()),
            },
        );
        recalc_all_and_deps_adaptive(&mut host);

        let op = Structural::InsertRows { at: 0, n: 1 };
        let plan = structural_updates(&host.wb, &host.calc, &host.tasks, 0, &op);
        sheetcore::structural::apply_structural_wb(&mut host.wb, 0, &op);
        recalc_after_structural(&mut host, plan);

        assert_eq!(host.wb.sheet(0).formula_of(2, 0), Some("=A2*3"));
        assert_eq!(host.wb.sheet(0).value(2, 0), Value::Number(15.0));
    }

    #[test]
    fn poll_silent_recalc_adopts_snapshot_and_notifies_ai() {
        let mut host = MockRecalcHost::new();
        host.wb.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Number(4.0),
                formula: None,
            },
        );
        host.wb.sheet_mut(0).set(
            1,
            0,
            Cell {
                value: Value::Empty,
                formula: Some("=A1+6".into()),
            },
        );
        host.tasks.needs_full = true;
        let revisions = host.wb.sheets.iter().map(|s| s.cell_revision()).collect();
        let mut calc_wb = host.wb.clone();
        sheetcore::formula::recalc_all(&mut calc_wb);
        let rebuilt = Box::new(Deps::build_after_recalc(&calc_wb));

        let (tx, rx) = std::sync::mpsc::channel();
        host.calc.bg_recalc_rx = Some(rx);
        tx.send((
            host.doc_uid,
            host.wb_epoch,
            host.doc_gen,
            CalculatedSnapshot {
                revisions,
                workbook: Box::new(calc_wb),
            },
            Some(rebuilt),
        ))
        .unwrap();

        let prev_gen = host.doc_gen;
        poll_silent_recalc(&mut host);

        assert!(!host.tasks.needs_full);
        assert_eq!(host.wb.sheet(0).value(1, 0), Value::Number(10.0));
        assert_eq!(host.doc_gen, prev_gen.wrapping_add(1));
        assert_eq!(host.ai_recalc_gens, vec![prev_gen]);
    }

    #[test]
    fn trace_and_jump_precedents_dependents_cover_cross_sheet_refs() {
        let mut host = MockRecalcHost::new();
        host.wb.sheets.push(Sheet::new("Sheet2"));
        host.wb.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Number(10.0),
                formula: None,
            },
        );
        host.wb.sheet_mut(0).set(
            1,
            0,
            Cell {
                value: Value::Number(20.0),
                formula: Some("=A1*2".into()),
            },
        );
        host.wb.sheet_mut(1).set(
            0,
            0,
            Cell {
                value: Value::Number(30.0),
                formula: Some("=Sheet1!A1+Sheet1!A2".into()),
            },
        );
        recalc_all_and_deps_adaptive(&mut host);

        host.sheet_idx = 1;
        host.sel = (0, 0);
        host.sel_end = (0, 0);
        trace_precedents(&mut host);
        assert_eq!(host.analysis.cross_sheet_traces.len(), 1);
        assert_eq!(host.analysis.cross_sheet_traces[0].1.len(), 2);

        host.sheet_idx = 0;
        host.sel = (0, 0);
        host.sel_end = (0, 0);
        trace_dependents(&mut host);
        assert_eq!(host.analysis.trace_arrows.len(), 1);
        assert_eq!(host.analysis.cross_sheet_traces.len(), 1);

        // Jump from Sheet1!A2 to its precedent A1.
        host.sel = (1, 0);
        host.sel_end = (1, 0);
        jump_precedents_or_dependents(&mut host, true, false);
        assert_eq!(host.sel, (0, 0));
        assert_eq!(host.goto_history, vec![(0, 1, 0)]);
        assert_eq!(host.ensure_visible_calls, 1);
    }

    fn scoped_rate_host(index_names: bool, reverse: bool) -> MockRecalcHost {
        let mut host = MockRecalcHost::new();
        let wb = &mut host.wb;
        wb.sheets[0].name = "First".into();
        wb.sheets.push(Sheet::new("Second"));
        for (r, amount) in [(0, 10.0), (1, 99.0)] {
            wb.sheets[0].set(r, 0, Cell { value: Value::Number(amount), formula: None });
        }
        wb.names.extend([
            ("Rate".into(), None, "First!$A$1".into()),
            ("Rate".into(), Some(0), "First!$A$2".into()),
            ("GlobalDoubleRate".into(), None, "Rate*2".into()),
        ]);
        // 三个名称走顺序查找，五个名称触发 NameIndex。与是否已有从属索引分开验证。
        if index_names {
            wb.names.extend([
                ("Alias".into(), None, "GlobalDoubleRate".into()),
                ("LocalDouble".into(), Some(0), "Rate*2".into()),
            ]);
        }
        if reverse {
            wb.names.reverse();
        }
        for sheet in &mut wb.sheets {
            for (r, formula) in [(2, "=Rate"), (3, "=GlobalDoubleRate")] {
                sheet.set(r, 1, Cell { value: Value::Empty, formula: Some(formula.into()) });
            }
        }
        host
    }

    #[test]
    fn named_precedents_trace_and_jump_use_definition_scope_across_sheets() {
        let _env = crate::test_env::TestEnv::new("name-precedents-and-jump");
        for index_names in [false, true] {
            for reverse in [false, true] {
                let mut host = scoped_rate_host(index_names, reverse);
                recalc_all_and_deps_adaptive(&mut host);
                assert_eq!(host.wb.sheet(0).value(2, 1), Value::Number(99.0));
                assert_eq!(host.wb.sheet(1).value(2, 1), Value::Number(10.0));
                for si in 0..2 {
                    assert_eq!(host.wb.sheet(si).value(3, 1), Value::Number(20.0));
                    host.sheet_idx = si;
                    host.sel = (2, 1);
                    host.sel_end = (3, 1);
                    trace_precedents(&mut host);
                    assert_eq!(host.analysis.trace_sheet_idx, si);
                    if si == 0 {
                        assert_eq!(host.analysis.trace_arrows, [
                            ((1, 0, 1, 0), (2, 1)),
                            ((0, 0, 0, 0), (3, 1)),
                        ]);
                        assert!(host.analysis.cross_sheet_traces.is_empty());
                    } else {
                        assert!(host.analysis.trace_arrows.is_empty());
                        assert_eq!(host.analysis.cross_sheet_traces, [
                            ((2, 1), vec![(0, 0, 0, 0, 0)]),
                            ((3, 1), vec![(0, 0, 0, 0, 0)]),
                        ]);
                    }
                }
                for (si, row, source) in [(0, 2, 1), (0, 3, 0), (1, 2, 0), (1, 3, 0)] {
                    host.sheet_idx = si;
                    host.sel = (row, 1);
                    host.sel_end = host.sel;
                    jump_precedents_or_dependents(&mut host, true, false);
                    assert_eq!((host.sheet_idx, host.sel, host.sel_end), (0, (source, 0), (source, 0)));
                    assert!(host.extra_sel.is_empty());
                }
                assert_eq!(host.goto_history, [(0, 2, 1), (0, 3, 1), (1, 2, 1), (1, 3, 1)]);
                assert_eq!(host.ensure_visible_calls, 4);
            }
        }
    }

    #[test]
    fn named_dependents_trace_and_jump_agree_with_and_without_dependency_index() {
        let _env = crate::test_env::TestEnv::new("name-dependents-and-jump");
        for index_names in [false, true] {
            for built in [false, true] {
                let mut host = scoped_rate_host(index_names, true);
                if built {
                    recalc_all_and_deps_adaptive(&mut host);
                } else {
                    sheetcore::formula::recalc_all_force(&mut host.wb);
                    host.calc.deps_built = false;
                }
                // First!A1 只被本表 B4 和另一表 B3:B4 引用。A2 只被本表 B3 引用。
                host.sel = (0, 0);
                host.sel_end = host.sel;
                trace_dependents(&mut host);
                assert_eq!(host.analysis.trace_arrows, [((0, 0, 0, 0), (3, 1))]);
                assert_eq!(host.analysis.cross_sheet_traces.len(), 1);
                host.analysis.cross_sheet_traces[0].1.sort_unstable();
                assert_eq!(host.analysis.cross_sheet_traces, [
                    ((0, 0), vec![(1, 2, 1, 2, 1), (1, 3, 1, 3, 1)]),
                ]);
                host.sel = (1, 0);
                host.sel_end = host.sel;
                trace_dependents(&mut host);
                assert_eq!(host.analysis.trace_arrows, [((1, 0, 1, 0), (2, 1))]);
                assert!(host.analysis.cross_sheet_traces.is_empty());
                assert_eq!(host.calc.deps_built, built);
                for (source, row) in [(0, 3), (1, 2)] {
                    host.sel = (source, 0);
                    host.sel_end = host.sel;
                    jump_precedents_or_dependents(&mut host, false, false);
                    assert_eq!((host.sheet_idx, host.sel, host.sel_end), (0, (row, 1), (row, 1)));
                    assert!(host.extra_sel.is_empty());
                    assert!(host.calc.deps_built);
                }
                assert_eq!(host.goto_history, [(0, 0, 0), (0, 1, 0)]);
                assert_eq!(host.ensure_visible_calls, 2);
            }

            // 无本表从属时跳到另一表的全部命中格，不能误选使用局部 Rate 的 First!B3。
            let mut host = scoped_rate_host(index_names, false);
            host.wb.sheets[0].set(3, 1, Cell { value: Value::Empty, formula: None });
            recalc_all_and_deps_adaptive(&mut host);
            jump_precedents_or_dependents(&mut host, false, false);
            assert_eq!(host.sheet_idx, 1);
            let mut selected = host.sel_rects();
            selected.sort_unstable();
            assert_eq!(selected, [(2, 1, 2, 1), (3, 1, 3, 1)]);
            assert_eq!(host.goto_history, [(0, 0, 0)]);
            assert_eq!(host.ensure_visible_calls, 1);
        }
    }

    #[test]
    fn recalc_filter_hidden_on_recomputes_subtotal_visibility_formulas() {
        let mut host = MockRecalcHost::new();
        {
            let sh = host.wb.sheet_mut(0);
            sh.set(
                0,
                0,
                Cell {
                    value: Value::Text("Val".into()),
                    formula: None,
                },
            );
            sh.set(
                1,
                0,
                Cell {
                    value: Value::Number(10.0),
                    formula: None,
                },
            );
            sh.set(
                2,
                0,
                Cell {
                    value: Value::Number(20.0),
                    formula: None,
                },
            );
            sh.set(
                3,
                0,
                Cell {
                    value: Value::Empty,
                    formula: Some("=SUBTOTAL(109,A2:A3)".into()),
                },
            );
            let mut filter = Filter::new(0, 0, 2, 0);
            filter.criteria.insert(0, Criterion::new(CmpOp::Gt, "15"));
            sh.filter = Some(filter);
        }
        recalc_all_and_deps_adaptive(&mut host);
        assert_eq!(host.wb.sheet(0).value(3, 0), Value::Number(30.0));

        recalc_filter_hidden(&mut host);
        assert!(host.wb.sheet(0).hidden_rows.contains(&1));
        assert!(!host.wb.sheet(0).hidden_rows.contains(&2));
        assert_eq!(host.wb.sheet(0).value(3, 0), Value::Number(20.0));
    }

    #[test]
    fn apply_recalculated_workbook_swaps_calculated_values_cleanly() {
        let mut live = Workbook::new_blank();
        live.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Number(7.0),
                formula: None,
            },
        );
        live.sheet_mut(0).set(
            0,
            1,
            Cell {
                value: Value::Empty,
                formula: Some("=A1+1".into()),
            },
        );
        let mut calc = live.clone();
        sheetcore::formula::recalc_all(&mut calc);
        calc.calc_pending = false;

        apply_recalculated_workbook(&mut live, calc);
        assert_eq!(live.sheet(0).value(0, 1), Value::Number(8.0));
        assert!(!live.calc_pending);
    }

    #[test]
    fn single_edit_dispatches_bg_recalc_immediately_while_rapid_burst_debounces_with_ceiling() {
        let ctx = egui::Context::default();
        let make_host = |a1: f64| {
            let mut h = MockRecalcHost::new();
            h.wb.sheet_mut(0).set(
                0,
                0,
                Cell {
                    value: Value::Number(a1),
                    formula: None,
                },
            );
            h.wb.sheet_mut(0).set(
                1,
                0,
                Cell {
                    value: Value::Empty,
                    formula: Some("=A1*4".into()),
                },
            );
            h
        };
        let start_silent_recalc_at =
            |h: &mut MockRecalcHost, c: &egui::Context, now: Instant| {
                struct Reset;
                impl Drop for Reset {
                    fn drop(&mut self) {
                        TEST_SILENT_RECALC_NOW.with(|cell| cell.set(None));
                    }
                }
                TEST_SILENT_RECALC_NOW.with(|cell| cell.set(Some(now)));
                let _reset = Reset;
                start_silent_recalc(h, c);
            };
        let wait_bg_done = |h: &mut MockRecalcHost| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while (h.tasks.recalc_pending() || h.calc.bg_recalc_rx.is_some())
                && Instant::now() < deadline
            {
                poll_silent_recalc(h);
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(
                !h.tasks.recalc_pending() && h.calc.bg_recalc_rx.is_none(),
                "background recalc worker did not complete before deadline"
            );
        };

        // 1) Isolated first-dispatch verification (decoupled from subsequent synthetic clock checks).
        {
            let mut first_host = make_host(5.0);
            let t0 = Instant::now();
            first_host.tasks.last_edit = Some(t0);
            first_host.tasks.needs_full = true;
            start_silent_recalc_at(&mut first_host, &ctx, t0);
            assert!(
                first_host.calc.bg_recalc_rx.is_some(),
                "isolated first edit must dispatch background recalc immediately"
            );
            assert!(!first_host.tasks.bg_recalc_debouncing);
            wait_bg_done(&mut first_host);
            assert_eq!(first_host.wb.sheet(0).value(1, 0), Value::Number(20.0));
        }

        // 2) Deterministic synthetic-timestamp debounce boundaries (BG_RECALC_BURST_DEBOUNCE = 100ms):
        //    gaps < 100ms (5ms, 99ms) must enter burst debounce mode and schedule exact remaining wait;
        //    gaps >= 100ms (100ms, 120ms) must dispatch immediately without entering debounce.
        let base = Instant::now();
        for gap_ms in [5u64, 99u64] {
            let mut h = make_host(9.0);
            h.tasks.bg_recalc_prev_edit = Some(base);
            h.tasks.bg_recalc_last_dispatch = Some(base);
            let edit_ts = base + Duration::from_millis(gap_ms);
            h.tasks.last_edit = Some(edit_ts);
            h.tasks.needs_full = true;
            let out = ctx.run(egui::RawInput::default(), |c| {
                start_silent_recalc_at(&mut h, c, edit_ts);
            });
            assert!(
                h.calc.bg_recalc_rx.is_none(),
                "rapid consecutive edit at {gap_ms}ms (< 100ms) must debounce"
            );
            assert!(h.tasks.bg_recalc_debouncing);
            let delay = out.viewport_output[&egui::ViewportId::ROOT].repaint_delay;
            assert!(
                delay <= BG_RECALC_BURST_DEBOUNCE,
                "repaint_delay ({delay:?}) must reflect exact remaining 100ms debounce"
            );

            // Still debounced at 99ms of quiet after edit_ts; flushes immediately at 100ms quiet.
            let still_quiet = edit_ts + Duration::from_millis(99);
            let out_quiet = ctx.run(egui::RawInput::default(), |c| {
                start_silent_recalc_at(&mut h, c, still_quiet);
            });
            assert!(
                h.calc.bg_recalc_rx.is_none(),
                "debounce window must still hold at 99ms after rapid edit"
            );
            let rem_delay = out_quiet.viewport_output[&egui::ViewportId::ROOT].repaint_delay;
            assert!(
                rem_delay <= Duration::from_millis(5),
                "remaining repaint_delay ({rem_delay:?}) at 99ms must be ~1ms"
            );

            let flush_ts = edit_ts + BG_RECALC_BURST_DEBOUNCE;
            start_silent_recalc_at(&mut h, &ctx, flush_ts);
            assert!(
                h.calc.bg_recalc_rx.is_some(),
                "quiet gap reaching 100ms must flush debounced edit immediately"
            );
            cancel_silent_recalc(&mut h);
        }

        for gap_ms in [100u64, 120u64] {
            let mut h = make_host(9.0);
            h.tasks.bg_recalc_prev_edit = Some(base);
            h.tasks.bg_recalc_last_dispatch = Some(base);
            let edit_ts = base + Duration::from_millis(gap_ms);
            h.tasks.last_edit = Some(edit_ts);
            h.tasks.needs_full = true;
            start_silent_recalc_at(&mut h, &ctx, edit_ts);
            assert!(
                h.calc.bg_recalc_rx.is_some(),
                "isolated edit at {gap_ms}ms (>= 100ms) must dispatch immediately"
            );
            assert!(!h.tasks.bg_recalc_debouncing);
            cancel_silent_recalc(&mut h);
        }

        // 3) Anti-starvation ceiling with deterministic synthetic timestamps:
        //    approaching BG_RECALC_MAX_DEBOUNCE clamps repaint_delay to the remaining ceiling gap,
        //    and reaching the ceiling flushes continuous bursts immediately.
        let mut cap_host = make_host(9.0);
        cap_host.tasks.bg_recalc_prev_edit = Some(base);
        cap_host.tasks.bg_recalc_last_dispatch = Some(base);
        let t_first = base + Duration::from_millis(10);
        cap_host.tasks.last_edit = Some(t_first);
        cap_host.tasks.needs_full = true;
        start_silent_recalc_at(&mut cap_host, &ctx, t_first);
        assert!(cap_host.calc.bg_recalc_rx.is_none());
        assert!(cap_host.tasks.bg_recalc_debouncing);
        assert_eq!(cap_host.calc.bg_recalc_first_dirty, Some(t_first));

        let near_cap = t_first + BG_RECALC_MAX_DEBOUNCE.saturating_sub(Duration::from_millis(50));
        cap_host.tasks.last_edit = Some(near_cap);
        let out_near_cap = ctx.run(egui::RawInput::default(), |c| {
            start_silent_recalc_at(&mut cap_host, c, near_cap);
        });
        assert!(cap_host.calc.bg_recalc_rx.is_none());
        let cap_delay = out_near_cap.viewport_output[&egui::ViewportId::ROOT].repaint_delay;
        assert!(
            cap_delay <= Duration::from_millis(55),
            "repaint_delay ({cap_delay:?}) must clamp to the remaining 50ms ceiling gap"
        );

        let at_cap = t_first + BG_RECALC_MAX_DEBOUNCE;
        cap_host.tasks.last_edit = Some(at_cap);
        start_silent_recalc_at(&mut cap_host, &ctx, at_cap);
        assert!(
            cap_host.calc.bg_recalc_rx.is_some(),
            "anti-starvation ceiling must flush continuous edit bursts"
        );
        wait_bg_done(&mut cap_host);
        assert_eq!(cap_host.wb.sheet(0).value(1, 0), Value::Number(36.0));
    }

    #[test]
    fn poll_silent_recalc_preserves_bg_recalc_during_recalc_save_and_allows_non_recalc_save() {
        let ctx = egui::Context::default();
        let mut host = MockRecalcHost::new();
        host.wb.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Number(6.0),
                formula: None,
            },
        );
        host.wb.sheet_mut(0).set(
            1,
            0,
            Cell {
                value: Value::Empty,
                formula: Some("=A1*5".into()),
            },
        );
        host.tasks.needs_full = true;

        // Pre-populate a completed bg_recalc result on the channel.
        let revisions = host.wb.sheets.iter().map(|s| s.cell_revision()).collect();
        let mut calc_wb = host.wb.clone();
        sheetcore::formula::recalc_all(&mut calc_wb);
        let rebuilt = Box::new(Deps::build_after_recalc(&calc_wb));
        let (tx, rx) = std::sync::mpsc::channel();
        let cancel_flag = Arc::new(AtomicBool::new(false));
        host.calc.bg_recalc_rx = Some(rx);
        host.calc.bg_recalc_cancel = Some(cancel_flag.clone());
        tx.send((
            host.doc_uid,
            host.wb_epoch,
            host.doc_gen,
            CalculatedSnapshot {
                revisions,
                workbook: Box::new(calc_wb),
            },
            Some(rebuilt),
        ))
        .unwrap();

        // A) While a recalculating save is in flight, poll_silent_recalc must NOT cancel the
        //    already-running bg_recalc; it defers draining so live revisions match the save receipt.
        let (_save_tx, save_rx) = std::sync::mpsc::channel();
        host.tasks.saving = Some(crate::document_tasks::PendingSave {
            target: std::path::PathBuf::from("recalc.xlsx"),
            rx: save_rx,
            quiet: true,
            used_dirty_graph: false,
            host: None,
            original: None,
            adopted_encryption: None,
        });
        host.tasks.save_recalculating = true;
        poll_silent_recalc(&mut host);
        assert!(
            !cancel_flag.load(Ordering::Relaxed),
            "recalculating save must not cancel already-running bg_recalc"
        );
        assert!(host.calc.bg_recalc_rx.is_some());
        assert_eq!(host.wb.sheet(0).value(1, 0), Value::Empty);

        // If the save finishes without applying (e.g. failed or errored), the parked bg_recalc
        // result is adopted immediately on the next poll with zero wasted computation.
        host.tasks.saving = None;
        host.tasks.save_recalculating = false;
        poll_silent_recalc(&mut host);
        assert_eq!(host.wb.sheet(0).value(1, 0), Value::Number(30.0));
        assert!(!host.tasks.needs_full);

        // B) While a NON-recalculating save (pure disk/ZIP I/O) is in flight, a new edit's
        //    bg_recalc can start and complete without being blocked or cancelled.
        let (_save_tx2, save_rx2) = std::sync::mpsc::channel();
        host.tasks.saving = Some(crate::document_tasks::PendingSave {
            target: std::path::PathBuf::from("io-only.xlsx"),
            rx: save_rx2,
            quiet: true,
            used_dirty_graph: false,
            host: None,
            original: None,
            adopted_encryption: None,
        });
        host.tasks.save_recalculating = false;
        host.wb.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Number(8.0),
                formula: None,
            },
        );
        host.tasks.needs_full = true;
        host.tasks.bg_recalc_prev_edit = None;
        host.tasks.bg_recalc_last_dispatch = None;
        host.tasks.last_edit = Some(Instant::now());
        start_silent_recalc(&mut host, &ctx);
        assert!(
            host.calc.bg_recalc_rx.is_some(),
            "non-recalculating save must not block starting bg_recalc"
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        while (host.tasks.recalc_pending() || host.calc.bg_recalc_rx.is_some())
            && Instant::now() < deadline
        {
            poll_silent_recalc(&mut host);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(host.wb.sheet(0).value(1, 0), Value::Number(40.0));
    }

    #[test]
    fn cancel_silent_recalc_offloads_ready_large_snapshot_disposal() {
        let mut live = Workbook::new_blank();
        {
            let sh = live.sheet_mut(0);
            for r in 0..LARGE_WORKBOOK_DISPOSAL_CELLS as u32 {
                sh.set(
                    r,
                    0,
                    Cell {
                        value: Value::Number(f64::from(r)),
                        formula: None,
                    },
                );
            }
        }
        // Cancelling a silent recalc with a ready large snapshot in its channel offloads drop.
        let mut host = MockRecalcHost::new();
        let (tx, rx) = std::sync::mpsc::channel();
        host.calc.bg_recalc_rx = Some(rx);
        tx.send((
            host.doc_uid,
            host.wb_epoch,
            host.doc_gen,
            CalculatedSnapshot {
                revisions: vec![live.sheet(0).cell_revision()],
                workbook: Box::new(live),
            },
            None,
        ))
        .unwrap();
        let before_cancel = DISPOSED_LARGE_WORKBOOKS.load(Ordering::Relaxed);
        cancel_silent_recalc(&mut host);
        let after_cancel = DISPOSED_LARGE_WORKBOOKS.load(Ordering::Relaxed);
        assert!(
            after_cancel > before_cancel,
            "cancel_silent_recalc must offload ready large snapshot to disposal worker"
        );
    }

    #[test]
    fn fast_recalc_cells_during_recalculating_save_preserves_tracked_revs_for_partial_adoption() {
        let env = crate::test_env::TestEnv::new("fast-recalc-during-save");
        let path = env.path("interactive_during_save.xlsx");
        let mut host = MockRecalcHost::new();
        host.wb.sheets[0].name = "SelfContained".into();
        host.wb.sheets.push(Sheet::new("Shared"));
        host.wb.sheets.push(Sheet::new("CrossRef"));
        host.wb.sheets[0].set(0, 0, Cell { value: Value::Number(7.0), formula: None });
        host.wb.sheets[0].set(0, 1, Cell { value: Value::Empty, formula: Some("=A1*2".into()) });
        host.wb.sheets[1].set(0, 0, Cell { value: Value::Number(5.0), formula: None });
        host.wb.sheets[1].set(1, 0, Cell { value: Value::Number(3.0), formula: None });
        host.wb.sheets[1].set(0, 1, Cell { value: Value::Number(10.0), formula: None });
        host.wb.sheets[2].set(0, 0, Cell { value: Value::Empty, formula: Some("=Shared!A1+1".into()) });
        host.wb.sheets[2].set(1, 0, Cell { value: Value::Empty, formula: Some("=Shared!A2+2".into()) });
        host.wb.sheets[2].set(0, 1, Cell { value: Value::Empty, formula: Some("=Shared!B1*10".into()) });
        host.calc.deps = Deps::build(&host.wb).into();
        host.calc.deps_built = true;

        host.tasks.needs_full = true;
        host.tasks.start_save(&mut host.wb, path.clone());
        assert!(host.tasks.save_recalculating);

        // Two consecutive real interactive edits via `fast_recalc_cells` during the save,
        // each updating cross-sheet formula caches on Sheet 2 (`CrossRef`).
        host.wb.sheets[1].set(0, 0, Cell { value: Value::Number(50.0), formula: None });
        host.wb.dirty = true;
        fast_recalc_cells(&mut host, &[(1, 0, 0)]);
        assert_eq!(host.wb.sheets[2].value(0, 0), Value::Number(51.0));
        assert!(!host.tasks.save_concurrent_edits_overflow);

        host.wb.sheets[1].set(1, 0, Cell { value: Value::Number(60.0), formula: None });
        host.wb.dirty = true;
        fast_recalc_cells(&mut host, &[(1, 1, 0)]);
        assert_eq!(host.wb.sheets[2].value(1, 0), Value::Number(62.0));
        assert!(!host.tasks.save_concurrent_edits_overflow);

        let start = Instant::now();
        let adoption = loop {
            host.tasks.save_poll_deps = Some(host.calc.deps.clone());
            let res = host.tasks.poll_save(&mut host.wb);
            host.tasks.save_poll_deps = None;
            if let Some(res) = res {
                let (saved_path, applied) = res.unwrap();
                assert_eq!(saved_path, path);
                assert!(!applied);
                break host.tasks.last_save_adoption;
            }
            assert!(start.elapsed() < Duration::from_secs(20));
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(adoption, crate::document_tasks::SaveCalcAdoption::PartialAdopted);
        assert_eq!(host.wb.sheets[0].value(0, 1), Value::Number(14.0));
        assert_eq!(host.wb.sheets[2].value(0, 1), Value::Number(100.0));
        assert_eq!(host.wb.sheets[2].value(0, 0), Value::Number(51.0));
        assert_eq!(host.wb.sheets[2].value(1, 0), Value::Number(62.0));
        assert!(!host.tasks.needs_full);
        assert!(host.tasks.dirty_recalc_seeds.contains(&(1, 0, 0)));
        assert!(host.tasks.dirty_recalc_seeds.contains(&(1, 1, 0)));
        assert!(host.wb.dirty);
    }

    #[test]
    fn filter_visibility_change_during_recalculating_save_preserves_subtotal_and_needs_full() {
        let env = crate::test_env::TestEnv::new("filter-vis-during-save");
        let path = env.path("filter_vis_save.xlsx");
        let mut host = MockRecalcHost::new();
        {
            let sh = &mut host.wb.sheets[0];
            sh.name = "Filtered".into();
            sh.set(0, 0, Cell { value: Value::Text("Val".into()), formula: None });
            sh.set(1, 0, Cell { value: Value::Number(10.0), formula: None });
            sh.set(2, 0, Cell { value: Value::Number(20.0), formula: None });
            sh.set(3, 0, Cell { value: Value::Number(30.0), formula: Some("=SUBTOTAL(109,A2:A3)".into()) });
            let mut filter = Filter::new(0, 0, 2, 0);
            filter.criteria.insert(0, Criterion::new(CmpOp::Gt, "15"));
            sh.filter = Some(filter);
        }
        host.wb.sheets.push(Sheet::new("Edited"));
        host.wb.sheets[1].set(0, 0, Cell { value: Value::Number(5.0), formula: None });
        host.calc.deps = Deps::build(&host.wb).into();
        host.calc.deps_built = true;

        // Start a recalculating save with `needs_full = true` before the filter hides row 1.
        host.tasks.needs_full = true;
        host.tasks.start_save(&mut host.wb, path.clone());
        assert!(host.tasks.save_recalculating);

        // Concurrent tracked edit on Sheet 1 + AutoFilter visibility change on Sheet 0.
        host.wb.sheets[1].set(0, 0, Cell { value: Value::Number(42.0), formula: None });
        host.wb.dirty = true;
        fast_recalc_cells(&mut host, &[(1, 0, 0)]);
        recalc_filter_hidden(&mut host);
        assert!(host.wb.sheets[0].hidden_rows.contains(&1));
        assert_eq!(host.wb.sheets[0].value(3, 0), Value::Number(20.0));
        assert!(
            host.tasks.save_concurrent_edits_overflow,
            "filter visibility change during recalculating save must set overflow even when needs_full=true"
        );

        let start = Instant::now();
        loop {
            host.tasks.save_poll_deps = Some(host.calc.deps.clone());
            let res = host.tasks.poll_save(&mut host.wb);
            host.tasks.save_poll_deps = None;
            if let Some(res) = res {
                let (saved_path, applied) = res.unwrap();
                assert_eq!(saved_path, path);
                assert!(!applied);
                break;
            }
            assert!(start.elapsed() < Duration::from_secs(20));
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            host.wb.sheets[0].value(3, 0),
            Value::Number(20.0),
            "save completion must not overwrite post-filter SUBTOTAL(20) with pre-filter cache(30)"
        );
        assert!(host.tasks.needs_full);
        assert!(host.wb.dirty);
    }

    #[test]
    fn poll_silent_recalc_structural_merge_offloads_old_deps_from_structural_recalc() {
        let mut host = MockRecalcHost::new();
        host.wb.sheets[0].set(0, 0, Cell { value: Value::Number(10.0), formula: None });
        host.wb.sheets[0].set(
            0,
            1,
            Cell {
                value: Value::Empty,
                formula: Some("=A1*2".into()),
            },
        );
        let old_deps: Arc<Deps> = Deps::build(&host.wb).into();
        let old_weak = Arc::downgrade(&old_deps);
        host.calc.deps = old_deps.clone();
        host.calc.deps_built = false;
        host.tasks.needs_full = true;
        host.tasks.structural_recalc = Some(StructuralCalculation {
            generation: host.doc_gen,
            sheet: 0,
            op: sheetcore::structural::Structural::InsertRows { at: 0, n: 1 },
            complex: false,
            graph: old_deps,
        });
        assert_eq!(Arc::strong_count(&host.calc.deps), 2);

        let mut calculated_wb = host.wb.clone();
        sheetcore::formula::recalc_all(&mut calculated_wb);
        let new_deps = Box::new(Deps::build_after_recalc(&calculated_wb));
        let revisions = host.wb.sheets.iter().map(|s| s.cell_revision()).collect();
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send((
            host.doc_uid,
            host.wb_epoch,
            host.doc_gen,
            CalculatedSnapshot {
                revisions,
                workbook: Box::new(calculated_wb),
            },
            Some(new_deps),
        ))
        .unwrap();
        host.calc.bg_recalc_rx = Some(rx);

        let before = DISPOSED_LARGE_DEPS.load(Ordering::Relaxed);
        poll_silent_recalc(&mut host);
        let after = DISPOSED_LARGE_DEPS.load(Ordering::Relaxed);

        assert!(host.tasks.structural_recalc.is_none());
        assert!(!host.tasks.needs_full);
        assert_eq!(host.wb.sheets[0].value(0, 1), Value::Number(20.0));
        assert!(
            after > before,
            "clearing structural_recalc after replace_deps must offload the last old Arc<Deps> ref"
        );
        let start = Instant::now();
        while old_weak.strong_count() > 0 && start.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(
            old_weak.strong_count(),
            0,
            "offloaded old Arc<Deps> should be freed by disposal worker"
        );
    }

    #[test]
    fn cancel_manual_recalc_rejects_already_delivered_result_and_leaves_open_alone() {
        let _env = crate::test_env::TestEnv::new("manual-recalc-cancel");
        let mut tasks = DocumentTasks::default();
        let (tx, rx) = std::sync::mpsc::channel();
        tasks.open_rx = Some(rx);
        tasks.busy = true;
        assert!(!tasks.cancel_manual_recalc());
        assert!(tasks.open_rx.is_some() && tasks.busy);
        let flag = Arc::new(AtomicBool::new(false));
        tasks.recalc_cancel = Some(flag.clone());
        tx.send(OpenMsg::RecalcedWb(
            Box::new(Workbook::new_blank()), Box::new(Deps::empty()), 7, 9, true,
        )).unwrap();
        assert!(tasks.cancel_manual_recalc());
        assert!(tasks.cancel_manual_recalc());
        assert!(flag.load(Ordering::Relaxed));
        let rx = tasks.open_rx.take().unwrap();
        assert!(matches!(rx.try_recv(), Ok(OpenMsg::RecalcCancelled)));
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Disconnected)));
    }

    #[test]
    fn invalidating_dependency_receiver_cancels_build_and_rejects_late_graph() {
        let _env = crate::test_env::TestEnv::new("graph-invalidated");
        let (tx, rx) = std::sync::mpsc::channel();
        let flag = Arc::new(AtomicBool::new(false));
        let build = DependencyBuild::new(rx, flag.clone());
        assert!(!flag.load(Ordering::Relaxed));
        drop(build);
        assert!(flag.load(Ordering::Relaxed));
        assert!(tx.send((1, 2, 3, Box::new(Deps::empty()))).is_err());
    }

    #[test]
    fn late_graph_cannot_overwrite_edited_formula_after_switch() {
        let _env = crate::test_env::TestEnv::new("late-graph-after-switch");
        for rebuilt in [false, true] {
            let mut host = MockRecalcHost::new();
            let formula = |s: &str| sheetcore::Cell {
                value: sheetcore::Value::Empty, formula: Some(s.into()),
            };
            host.wb.sheets[0].set(0, 2, formula("=A1+1"));
            let old = Box::new(Deps::build(&host.wb));
            let generation = host.doc_gen;
            let epoch = host.wb_epoch;
            let (tx, rx) = std::sync::mpsc::channel();
            host.calc.bg_deps_rx = Some(DependencyBuild::new(rx, Arc::default()));
            host.wb.sheets[0].set(0, 2, formula("=B1+1"));
            host.doc_gen += 1;
            host.tasks.schedule.park(epoch);
            host.wb_epoch += 2;
            host.tasks.schedule.activate(host.wb_epoch);
            if rebuilt {
                host.calc.deps = Deps::build(&host.wb).into();
            }
            host.calc.deps_built = rebuilt;
            let current = host.calc.deps.clone();
            tx.send((host.doc_uid, epoch, generation, old)).unwrap();
            poll_silent_recalc(&mut host);
            assert!(host.calc.bg_deps_rx.is_none());
            assert_eq!(host.calc.deps_built, rebuilt);
            assert!(Arc::ptr_eq(&current, &host.calc.deps));
        }
    }

    #[test]
    fn foreground_work_yields_to_parked_books_without_reordering() {
        let _env = crate::test_env::TestEnv::new("worker-queue");
        let (tx, rx) = std::sync::mpsc::channel();
        workers::test_priority_order(&[10, 11, 1, 2, 3, 4, 5, 6, 7], tx);
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [1, 2, 3, 10, 4, 5, 6, 11, 7]);
    }

    #[test]
    fn worker_pool_reuses_persistent_threads_and_survives_panics() {
        let pool = WorkerPool::new("test-pool", 1, 0, false);
        let (tx, rx) = std::sync::mpsc::channel();
        let tx1 = tx.clone();
        pool.submit(move || {
            let _ = tx1.send(std::thread::current().id());
        })
        .unwrap();
        let tid1 = rx.recv_timeout(Duration::from_secs(5)).unwrap();

        #[cfg(panic = "unwind")]
        {
            pool.submit(|| panic!("intentional worker pool panic test")).unwrap();
        }

        pool.submit(move || {
            let _ = tx.send(std::thread::current().id());
        })
        .unwrap();
        let tid2 = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(
            tid1, tid2,
            "single-worker persistent pool must reuse the same OS thread across jobs"
        );
    }

    #[test]
    fn apply_recalculated_workbook_offloads_large_old_sheets() {
        let mut live = Workbook::new_blank();
        for r in 0..LARGE_WORKBOOK_DISPOSAL_CELLS as u32 {
            live.sheets[0].set(
                r,
                0,
                Cell {
                    value: Value::Number(r as f64),
                    formula: None,
                },
            );
        }
        let mut calc = live.clone();
        calc.sheets[0].set(
            0,
            1,
            Cell {
                value: Value::Number(42.0),
                formula: Some("=42".into()),
            },
        );
        let before = DISPOSED_LARGE_WORKBOOKS.load(Ordering::Relaxed);
        apply_recalculated_workbook(&mut live, calc);
        let after = DISPOSED_LARGE_WORKBOOKS.load(Ordering::Relaxed);
        assert!(
            after > before,
            "apply_recalculated_workbook must offload large displaced sheets off the UI thread"
        );
        assert_eq!(live.sheets[0].value(0, 1), Value::Number(42.0));
    }

    #[test]
    fn small_workbook_with_base_package_is_offloaded_without_inflating_large_counter() {
        let env = crate::test_env::TestEnv::new("base-package-bg-dispose");
        let make_small_with_pkg = |tag: &str| {
            let dir = env.path(&format!("cellan-workbook-{tag}"));
            std::fs::create_dir_all(&dir).unwrap();
            let file = dir.join("base.xlsx");
            std::fs::write(&file, b"PK\x03\x04dummy").unwrap();
            let pkg = sheetcore::model::BasePackage::retained_temp(file.clone());
            let weak = Arc::downgrade(&pkg);
            let mut wb = Workbook::new_blank();
            wb.sheets[0].set(
                0,
                0,
                Cell {
                    value: Value::Number(1.0),
                    formula: None,
                },
            );
            wb.base_package = Some(pkg);
            (wb, weak, dir)
        };

        let (wb1, weak1, dir1) = make_small_with_pkg("owned");
        let (wb2, weak2, dir2) = make_small_with_pkg("boxed");
        let large_before = DISPOSED_LARGE_WORKBOOKS.load(Ordering::Relaxed);
        let pkg_before = DISPOSED_BASE_PACKAGE_WORKBOOKS.load(Ordering::Relaxed);

        drop_large_workbook_and_collect(wb1);
        drop_large_boxed_workbook_and_collect(Box::new(wb2));

        let large_after = DISPOSED_LARGE_WORKBOOKS.load(Ordering::Relaxed);
        let pkg_after = DISPOSED_BASE_PACKAGE_WORKBOOKS.load(Ordering::Relaxed);
        assert!(
            pkg_after >= pkg_before + 2,
            "small workbooks with base_package must be offloaded to background disposal"
        );
        assert_eq!(
            large_after, large_before,
            "small base_package workbooks must not inflate DISPOSED_LARGE_WORKBOOKS"
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        while (weak1.strong_count() > 0 || weak2.strong_count() > 0 || dir1.exists() || dir2.exists())
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(weak1.strong_count(), 0);
        assert_eq!(weak2.strong_count(), 0);
        assert!(!dir1.exists(), "background disposal must clean temp base_package dir");
        assert!(!dir2.exists(), "background disposal must clean boxed base_package dir");
    }

    #[test]
    fn small_workbook_with_pending_package_retain_is_offloaded_and_waits_before_cleanup() {
        let env = crate::test_env::TestEnv::new("pending-retain-bg-dispose");
        let make_small_with_pending_retain = |tag: &str| {
            let dir = env.path(&format!("cellan-workbook-pending-{tag}"));
            std::fs::create_dir_all(&dir).unwrap();
            let file = dir.join("base.xlsx");
            std::fs::write(&file, b"PK\x03\x04pending").unwrap();
            let src = env.path(&format!("source-{tag}.xlsx"));
            let mut wb = Workbook::new_blank();
            wb.sheets[0].set(
                0,
                0,
                Cell {
                    value: Value::Number(42.0),
                    formula: None,
                },
            );
            let gate = wb.attach_blocked_package_retain_for_test(src, file);
            assert!(wb.base_package.is_none());
            assert!(wb.has_pending_package_retain());
            (wb, gate, dir)
        };

        let (wb1, gate1, dir1) = make_small_with_pending_retain("owned");
        let (wb2, gate2, dir2) = make_small_with_pending_retain("boxed");
        let pending_before = DISPOSED_PENDING_RETAIN_WORKBOOKS.load(Ordering::Relaxed);

        // Both calls must return without blocking even while `gate1` and `gate2` remain unfinished.
        drop_large_workbook_and_collect(wb1);
        drop_large_boxed_workbook_and_collect(Box::new(wb2));

        let pending_after = DISPOSED_PENDING_RETAIN_WORKBOOKS.load(Ordering::Relaxed);
        assert!(
            pending_after >= pending_before + 2,
            "small workbooks with pending package retain must be offloaded to background disposal"
        );

        // The disposal worker runs `BasePackage::drop` which cancels `gate1` and waits for
        // `wait_ready()` BEFORE deleting the temp directory.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !gate1.is_cancelled() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(gate1.is_cancelled(), "disposal worker must signal cancel on pending retain");
        assert!(dir1.exists(), "BasePackage::drop must wait_ready() before removing temp dir");

        gate1.finish(false);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !gate2.is_cancelled() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(gate2.is_cancelled(), "disposal worker must cancel boxed workbook pending retain");
        assert!(dir2.exists(), "boxed BasePackage::drop must wait_ready() before removing temp dir");

        gate2.finish(false);
        let deadline = Instant::now() + Duration::from_secs(5);
        while (dir1.exists() || dir2.exists()) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!dir1.exists(), "background disposal must remove temp dir once retain finishes");
        assert!(!dir2.exists(), "background disposal must remove boxed temp dir once retain finishes");
    }

    #[test]
    fn post_recalc_save_io_phase_unblocks_bg_recalc_adoption_for_both_clean_and_concurrent_edits() {
        use crate::document_tasks::{
            SaveCalcAdoption, SavePhaseHookPoint, lock_save_phase_hook_for_test,
            set_save_phase_hook,
        };
        use std::sync::{Condvar, Mutex};

        let _hook_lock = lock_save_phase_hook_for_test();
        let env = crate::test_env::TestEnv::new("save-post-recalc-unblocks-bg");

        struct HookResetGuard;
        impl Drop for HookResetGuard {
            fn drop(&mut self) {
                set_save_phase_hook(None);
            }
        }
        let _reset = HookResetGuard;

        // Part A: Clean (`!wb.dirty`) save finishes in-save recalc and pauses in post-recalc I/O
        // (simulating multi-second audit/ZIP/SMB commit). A ready `bg_recalc_rx` result MUST be
        // adopted immediately on the UI thread (no blackout), and when the save finishes, `poll_save`
        // must still reconcile cleanly (`applied == true`, `!wb.dirty`, exact `=RAND()` disk parity).
        {
            let path = env.path("clean_post_recalc.xlsx");
            let mut host = MockRecalcHost::new();
            host.wb.sheets[0].set(0, 0, Cell { value: Value::Number(10.0), formula: None });
            host.wb.sheets[0].set(0, 1, Cell { value: Value::Empty, formula: Some("=A1*3".into()) });
            host.wb.sheets[0].set(0, 2, Cell { value: Value::Empty, formula: Some("=RAND()".into()) });
            host.wb.path = Some(path.clone());
            host.wb.dirty = true;
            host.doc_gen = 5;

            let revisions: Vec<u64> = host.wb.sheets.iter().map(|s| s.cell_revision()).collect();
            let mut bg_wb = host.wb.clone();
            sheetcore::formula::recalc_all(&mut bg_wb);
            let bg_deps = Box::new(Deps::build_after_recalc(&bg_wb));
            let (bg_tx, bg_rx) = std::sync::mpsc::channel();
            host.calc.bg_recalc_rx = Some(bg_rx);
            host.calc.bg_recalc_cancel = Some(Arc::new(AtomicBool::new(false)));
            bg_tx
                .send((
                    host.doc_uid,
                    host.wb_epoch,
                    host.doc_gen,
                    CalculatedSnapshot {
                        revisions,
                        workbook: Box::new(bg_wb),
                    },
                    Some(bg_deps),
                ))
                .unwrap();

            let gate = Arc::new((Mutex::new((false, false)), Condvar::new()));
            let gate_cb = Arc::clone(&gate);
            set_save_phase_hook(Some(Arc::new(move |point, _| {
                if point == SavePhaseHookPoint::AfterInSaveRecalc {
                    let (m, cv) = &*gate_cb;
                    let mut st = m.lock().unwrap();
                    st.0 = true;
                    cv.notify_all();
                    while !st.1 {
                        st = cv.wait(st).unwrap();
                    }
                }
            })));

            host.tasks.needs_full = true;
            host.tasks.start_save_checked(&mut host.wb, path.clone(), None, Some(host.doc_gen), None, |_| None);
            assert!(host.tasks.save_recalculating);

            // Wait until in-save recalc finishes and the save worker enters post-recalc I/O pause.
            {
                let (m, cv) = &*gate;
                let mut st = m.lock().unwrap();
                let deadline = Instant::now() + Duration::from_secs(10);
                while !st.0 {
                    let rem = deadline.saturating_duration_since(Instant::now());
                    assert!(!rem.is_zero(), "save worker must finish in-save recalc promptly");
                    let (next, _) = cv.wait_timeout(st, rem).unwrap();
                    st = next;
                }
            }

            assert!(host.tasks.saving.is_some());
            assert!(host.tasks.save_recalculating);
            assert!(
                !host.tasks.save_recalc_in_progress(),
                "save_recalc_in_progress must flip false immediately after in-save recalc"
            );

            // UI adopts `bg_recalc_rx` immediately while the save is still paused in I/O!
            poll_silent_recalc(&mut host);
            assert!(
                host.calc.bg_recalc_rx.is_none(),
                "bg_recalc_rx must not stay blocked during post-recalc save I/O"
            );
            assert_eq!(
                host.wb.sheet(0).value(0, 1),
                Value::Number(30.0),
                "formula result must be visible on UI immediately without waiting for ZIP/SMB I/O"
            );

            // Release the save worker to finish writing disk and complete `poll_save`.
            {
                let (m, cv) = &*gate;
                let mut st = m.lock().unwrap();
                st.1 = true;
                cv.notify_all();
            }
            let deadline = Instant::now() + Duration::from_secs(15);
            let applied = loop {
                if let Some(res) = host.tasks.poll_save(&mut host.wb) {
                    let (saved_path, applied) = res.unwrap();
                    assert_eq!(saved_path, path);
                    break applied;
                }
                assert!(Instant::now() < deadline, "clean save must finish");
                std::thread::sleep(Duration::from_millis(5));
            };
            assert!(applied, "clean post-preview save must still apply_all cleanly");
            assert_eq!(host.tasks.last_save_adoption, SaveCalcAdoption::FullySynced);
            assert!(
                !host.wb.dirty,
                "clean save after post-recalc bg preview must NOT flip wb.dirty back to true"
            );
            let expected_end_gen = host.doc_gen.wrapping_add(1);
            assert_eq!(host.tasks.clean_save_generations, Some((5, expected_end_gen)));
            let reopened = sheetcore::xlsx::load(&path).unwrap();
            assert_eq!(reopened.sheet(0).value(0, 1), Value::Number(30.0));
            assert_eq!(
                host.wb.sheet(0).value(0, 2),
                reopened.sheet(0).value(0, 2),
                "volatile =RAND() on screen must match exact saved disk value"
            );
        }

        // Part B: Concurrent user edit during post-recalc save I/O phase spawns and adopts
        // `bg_recalc_rx` immediately, and later `poll_save` MUST NOT overwrite the newer result.
        {
            let path = env.path("concurrent_post_recalc.xlsx");
            let mut host = MockRecalcHost::new();
            host.wb.sheets[0].set(0, 0, Cell { value: Value::Number(10.0), formula: None });
            host.wb.sheets[0].set(0, 1, Cell { value: Value::Empty, formula: Some("=A1*3".into()) });
            host.wb.dirty = true;

            let gate = Arc::new((Mutex::new((false, false)), Condvar::new()));
            let gate_cb = Arc::clone(&gate);
            set_save_phase_hook(Some(Arc::new(move |point, _| {
                if point == SavePhaseHookPoint::AfterInSaveRecalc {
                    let (m, cv) = &*gate_cb;
                    let mut st = m.lock().unwrap();
                    st.0 = true;
                    cv.notify_all();
                    while !st.1 {
                        st = cv.wait(st).unwrap();
                    }
                }
            })));

            host.tasks.needs_full = true;
            host.tasks.start_save(&mut host.wb, path.clone());

            {
                let (m, cv) = &*gate;
                let mut st = m.lock().unwrap();
                let deadline = Instant::now() + Duration::from_secs(10);
                while !st.0 {
                    let rem = deadline.saturating_duration_since(Instant::now());
                    assert!(!rem.is_zero(), "save worker must reach AfterInSaveRecalc");
                    let (next, _) = cv.wait_timeout(st, rem).unwrap();
                    st = next;
                }
            }
            assert!(!host.tasks.save_recalc_in_progress());

            // User edits A1 = 99 while save (which calculated A1=10 -> B1=30) is stuck in I/O.
            host.wb.sheets[0].set(0, 0, Cell { value: Value::Number(99.0), formula: None });
            host.wb.dirty = true;
            host.tasks.needs_full = true;
            host.tasks.bg_recalc_prev_edit = None;
            host.tasks.bg_recalc_last_dispatch = None;
            host.tasks.last_edit = Some(Instant::now());
            let ctx = egui::Context::default();
            start_silent_recalc(&mut host, &ctx);
            assert!(
                host.calc.bg_recalc_rx.is_some(),
                "new edit during post-recalc save I/O must immediately start bg_recalc"
            );
            let calc_deadline = Instant::now() + Duration::from_secs(10);
            while (host.tasks.recalc_pending() || host.calc.bg_recalc_rx.is_some())
                && Instant::now() < calc_deadline
            {
                poll_silent_recalc(&mut host);
                std::thread::sleep(Duration::from_millis(2));
            }
            assert_eq!(
                host.wb.sheet(0).value(0, 1),
                Value::Number(297.0),
                "newer edit's formula value must render on UI before slow save completes"
            );
            assert!(!host.tasks.needs_full);
            assert!(host.tasks.save_superseded_by_bg_recalc);

            // Release the older save worker and finish `poll_save`.
            {
                let (m, cv) = &*gate;
                let mut st = m.lock().unwrap();
                st.1 = true;
                cv.notify_all();
            }
            let save_deadline = Instant::now() + Duration::from_secs(15);
            loop {
                if let Some(res) = host.tasks.poll_save(&mut host.wb) {
                    let (saved_path, applied) = res.unwrap();
                    assert_eq!(saved_path, path);
                    assert!(!applied);
                    break;
                }
                assert!(Instant::now() < save_deadline, "superseded save must complete");
                std::thread::sleep(Duration::from_millis(5));
            }

            assert_eq!(
                host.wb.sheet(0).value(0, 1),
                Value::Number(297.0),
                "stale save snapshot (30.0) must NEVER overwrite newer UI result (297.0)"
            );
            assert!(host.wb.dirty, "post-snapshot edit A1=99 must stay dirty for follow-up save");
            assert!(!host.tasks.needs_full, "already-recalculated UI state must stay clean of needs_full");
            assert!(host.tasks.dirty_recalc_seeds.is_empty());
            let reopened = sheetcore::xlsx::load(&path).unwrap();
            assert_eq!(reopened.sheet(0).value(0, 0), Value::Number(10.0));
            assert_eq!(reopened.sheet(0).value(0, 1), Value::Number(30.0));
        }
    }

    #[test]
    fn poll_silent_recalc_preserves_guest_shared_cell_generation_and_guards_unconfirmed_local_edits() {
        // 1. FullySynced arm: Guest with covered `shared_cell_generation` keeps coverage across
        //    `poll_silent_recalc`'s `doc_gen` bump (fixes Guest InsertRows/formula poisoning).
        {
            let mut host = MockRecalcHost::new();
            host.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(10.0), formula: None });
            host.wb.sheet_mut(0).set(
                0,
                1,
                Cell { value: Value::Number(0.0), formula: Some("=A1*2".into()) },
            );
            host.wb.dirty = true;
            host.doc_gen = 7;
            host.shared_cell_generation = Some((host.doc_uid, 7));

            let mut calc_wb = host.wb.clone();
            sheetcore::formula::recalc_all(&mut calc_wb);
            let revs = vec![host.wb.sheet(0).cell_revision()];
            let (tx, rx) = std::sync::mpsc::channel();
            tx.send((
                host.doc_uid,
                host.wb_epoch,
                host.doc_gen,
                CalculatedSnapshot { revisions: revs, workbook: Box::new(calc_wb) },
                None,
            ))
            .unwrap();
            host.calc.bg_recalc_rx = Some(rx);
            host.tasks.needs_full = true;

            poll_silent_recalc(&mut host);
            assert_eq!(host.doc_gen, 8);
            assert_eq!(
                host.shared_cell_generation,
                Some((host.doc_uid, 8)),
                "FullySynced poll_silent_recalc must preserve covered Guest shared_cell_generation"
            );
            assert_eq!(host.wb.sheet(0).value(0, 1), Value::Number(20.0));
        }

        // 2. PartialUntaintedAdopted arm: concurrent shared edit during bg_recalc preserves coverage.
        {
            let mut host = MockRecalcHost::new();
            host.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(5.0), formula: None });
            host.wb.sheet_mut(0).set(
                0,
                1,
                Cell { value: Value::Number(0.0), formula: Some("=A1*2".into()) },
            );
            host.wb.sheet_mut(0).set(1, 0, Cell { value: Value::Number(3.0), formula: None });
            host.wb.sheet_mut(0).set(
                1,
                1,
                Cell { value: Value::Number(0.0), formula: Some("=A2*3".into()) },
            );
            host.calc.deps = Arc::new(sheetcore::formula::deps::Deps::build(&host.wb));
            host.calc.deps_built = true;

            let revs = vec![host.wb.sheet(0).cell_revision()];
            let mut calc_wb = host.wb.clone();
            sheetcore::formula::recalc_all(&mut calc_wb);
            let gen_at = host.doc_gen;

            // Simulate a concurrent replicated edit on A2 while bg_recalc was in flight.
            host.wb.sheet_mut(0).set(1, 0, Cell { value: Value::Number(4.0), formula: None });
            host.wb.dirty = true;
            host.doc_gen = 10;
            host.shared_cell_generation = Some((host.doc_uid, 10));
            host.calc.bg_recalc_concurrent_edits.push((0, 1, 0));

            let (tx, rx) = std::sync::mpsc::channel();
            tx.send((
                host.doc_uid,
                host.wb_epoch,
                gen_at,
                CalculatedSnapshot { revisions: revs, workbook: Box::new(calc_wb) },
                None,
            ))
            .unwrap();
            host.calc.bg_recalc_rx = Some(rx);

            poll_silent_recalc(&mut host);
            assert_eq!(host.doc_gen, 11);
            assert_eq!(
                host.shared_cell_generation,
                Some((host.doc_uid, 11)),
                "PartialUntaintedAdopted poll_silent_recalc must preserve covered shared_cell_generation"
            );
            assert_eq!(host.wb.sheet(0).value(0, 1), Value::Number(10.0));
            assert_eq!(host.wb.sheet(0).value(1, 1), Value::Number(12.0));
        }

        // 3. Fallback `_ =>` arm (NeedsFullRecalc on structural/name mismatch): still preserves
        //    covered shared_cell_generation when it bumps `doc_gen`.
        {
            let mut host = MockRecalcHost::new();
            host.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(1.0), formula: None });
            let mut calc_wb = host.wb.clone();
            // Force workbook_invariants_match() == false -> ApplyOutcome::NeedsFullRecalc.
            calc_wb.date_system = sheetcore::DateSystem::D1904;
            host.wb.dirty = true;
            host.doc_gen = 15;
            host.shared_cell_generation = Some((host.doc_uid, 15));

            let (tx, rx) = std::sync::mpsc::channel();
            tx.send((
                host.doc_uid,
                host.wb_epoch,
                14,
                CalculatedSnapshot {
                    revisions: vec![host.wb.sheet(0).cell_revision()],
                    workbook: Box::new(calc_wb),
                },
                None,
            ))
            .unwrap();
            host.calc.bg_recalc_rx = Some(rx);

            poll_silent_recalc(&mut host);
            assert_eq!(host.doc_gen, 16);
            assert_eq!(
                host.shared_cell_generation,
                Some((host.doc_uid, 16)),
                "fallback poll_silent_recalc must preserve covered shared_cell_generation"
            );
        }

        // 4. M10 negative guard: unconfirmed/unshared local edit (shared_cell_generation stale or
        //    None) MUST NEVER be promoted to covered by `poll_silent_recalc`!
        for stale_shared in [None, Some((1u64, 19u64))] {
            let mut host = MockRecalcHost::new();
            host.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(9.0), formula: None });
            host.wb.sheet_mut(0).set(
                0,
                1,
                Cell { value: Value::Number(0.0), formula: Some("=A1+1".into()) },
            );
            host.wb.dirty = true;
            host.doc_gen = 20;
            host.shared_cell_generation = stale_shared;

            let mut calc_wb = host.wb.clone();
            sheetcore::formula::recalc_all(&mut calc_wb);
            let (tx, rx) = std::sync::mpsc::channel();
            tx.send((
                host.doc_uid,
                host.wb_epoch,
                host.doc_gen,
                CalculatedSnapshot {
                    revisions: vec![host.wb.sheet(0).cell_revision()],
                    workbook: Box::new(calc_wb),
                },
                None,
            ))
            .unwrap();
            host.calc.bg_recalc_rx = Some(rx);

            poll_silent_recalc(&mut host);
            assert_eq!(host.doc_gen, 21);
            assert_eq!(
                host.shared_cell_generation, stale_shared,
                "unshared/unconfirmed local edit must NEVER gain shared_cell_generation via poll_silent_recalc"
            );
        }

        // 5. Room-lost negative guard: disconnected Guest must never extend shared_cell_generation.
        {
            let mut host = MockRecalcHost::new();
            host.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(2.0), formula: None });
            host.wb.sheet_mut(0).set(
                0,
                1,
                Cell { value: Value::Number(0.0), formula: Some("=A1+1".into()) },
            );
            host.wb.dirty = true;
            host.room_lost = true;
            host.doc_gen = 25;
            host.shared_cell_generation = Some((host.doc_uid, 25));

            let mut calc_wb = host.wb.clone();
            sheetcore::formula::recalc_all(&mut calc_wb);
            let (tx, rx) = std::sync::mpsc::channel();
            tx.send((
                host.doc_uid,
                host.wb_epoch,
                host.doc_gen,
                CalculatedSnapshot {
                    revisions: vec![host.wb.sheet(0).cell_revision()],
                    workbook: Box::new(calc_wb),
                },
                None,
            ))
            .unwrap();
            host.calc.bg_recalc_rx = Some(rx);

            poll_silent_recalc(&mut host);
            assert_eq!(host.doc_gen, 26);
            assert_eq!(
                host.shared_cell_generation,
                Some((host.doc_uid, 25)),
                "disconnected room_lost Guest must never advance shared_cell_generation"
            );
        }
    }

    #[test]
    fn bulk_50k_formula_fill_triggers_adaptive_bg_rebuild_without_off_by_one() {
        // Exactly BULK_DEP_REBUILD_MIN_UPDATES (50,000) newly filled formulas must trigger
        // `too_many_dep_updates` -> `recalc_all_and_deps_adaptive`, instead of missing the
        // boundary by 1 and synchronously running `update_dependencies_batch` on the UI thread.
        let mut host = MockRecalcHost::new();
        host.calc.deps = Arc::new(Deps::build(&host.wb));
        host.calc.deps_built = true;

        let keys: Vec<CellKey> = (0..BULK_DEP_REBUILD_MIN_UPDATES as u32)
            .map(|r| (0, r, 1))
            .collect();
        for &(_, r, c) in &keys {
            host.wb.sheet_mut(0).set(
                r,
                c,
                Cell {
                    value: Value::Empty,
                    formula: Some(format!("=A{}+1", r + 1).as_str().into()),
                },
            );
        }

        fast_recalc_cells(&mut host, &keys);
        assert!(
            !host.calc.deps_built,
            "exact 50,000 formula fill must hand graph rebuild off the UI thread"
        );
        assert!(
            host.tasks.needs_full,
            "exact 50,000 formula fill must schedule background full recalc + deps build"
        );
        assert!(host.calc.pending_dep_updates.is_empty());
    }

    #[test]
    fn bulk_50k_formula_fill_in_large_120k_formula_workbook_hits_50k_threshold_without_off_by_one() {
        // Pre-populate 120,000 existing formulas so `total = 170,000` and `half = 85,000 > 50,000`.
        // - 49,999 new formulas (< 50,000 and < half) stay incremental with deferred bg dep batch.
        // - Exact 50,000 new formulas (== BULK_DEP_REBUILD_MIN_UPDATES) trigger adaptive full bg rebuild.
        let mut host = MockRecalcHost::new();
        {
            let sh = host.wb.sheet_mut(0);
            for r in 0..120_000u32 {
                sh.set(
                    r,
                    0,
                    Cell {
                        value: Value::Number(1.0),
                        formula: Some("1".into()),
                    },
                );
            }
        }
        host.calc.deps = Arc::new(Deps::build(&host.wb));
        host.calc.deps_built = true;

        let keys_below: Vec<CellKey> = (0..(BULK_DEP_REBUILD_MIN_UPDATES - 1) as u32)
            .map(|r| (0, r, 1))
            .collect();
        {
            let sh = host.wb.sheet_mut(0);
            for &(_, r, c) in &keys_below {
                sh.set(
                    r,
                    c,
                    Cell {
                        value: Value::Empty,
                        formula: Some(format!("=A{}+1", r + 1).as_str().into()),
                    },
                );
            }
        }
        fast_recalc_cells(&mut host, &keys_below);
        assert!(
            host.calc.deps_built && !host.tasks.needs_full,
            "49,999 formulas (< BULK_DEP_REBUILD_MIN_UPDATES and < half) must stay incremental"
        );
        assert_eq!(
            host.calc.pending_dep_updates.len(),
            BULK_DEP_REBUILD_MIN_UPDATES - 1,
            "49,999 dep updates must defer off the UI thread"
        );

        // Now test exact 50,000 formulas on the same 120k-formula workbook (half = 85,000 > 50,000).
        host.calc.pending_dep_updates.clear();
        host.tasks.dirty_recalc_seeds.clear();
        let last_row = (BULK_DEP_REBUILD_MIN_UPDATES - 1) as u32;
        host.wb.sheet_mut(0).set(
            last_row,
            1,
            Cell {
                value: Value::Empty,
                formula: Some(format!("=A{}+1", last_row + 1).as_str().into()),
            },
        );
        let mut keys_exact = keys_below;
        keys_exact.push((0, last_row, 1));
        assert_eq!(keys_exact.len(), BULK_DEP_REBUILD_MIN_UPDATES);

        fast_recalc_cells(&mut host, &keys_exact);
        assert!(
            !host.calc.deps_built,
            "exact 50,000 formula fill must hit BULK_DEP_REBUILD_MIN_UPDATES even when half > 50,000"
        );
        assert!(
            host.tasks.needs_full,
            "exact 50,000 formula fill must schedule adaptive background rebuild"
        );
        assert!(host.calc.pending_dep_updates.is_empty());
    }

    #[test]
    fn large_partial_formula_fill_above_sync_cap_defers_dep_batch_to_background_worker() {
        // Workbook already has 12,000 formulas (`half = 6,000`). Filling 4,500 new formulas
        // (> SYNC_DEP_UPDATE_MAX_CELLS = 4,096, < half = 6,000) must stay incremental without
        // blocking the UI thread in `update_dependencies_batch`, then finish both dep updates
        // and formula recalculation on the background worker.
        let ctx = egui::Context::default();
        let mut host = MockRecalcHost::new();
        for r in 0..12_000u32 {
            host.wb.sheet_mut(0).set(
                r,
                0,
                Cell {
                    value: Value::Number(f64::from(r + 1)),
                    formula: None,
                },
            );
            host.wb.sheet_mut(0).set(
                r,
                1,
                Cell {
                    value: Value::Number(f64::from(r + 1) * 2.0),
                    formula: Some(format!("=A{}*2", r + 1).as_str().into()),
                },
            );
        }
        host.calc.deps = Arc::new(Deps::build(&host.wb));
        host.calc.deps_built = true;

        let new_count = (SYNC_DEP_UPDATE_MAX_CELLS + 404) as u32; // 4,500
        let keys: Vec<CellKey> = (0..new_count).map(|r| (0, r, 2)).collect();
        for &(_, r, c) in &keys {
            host.wb.sheet_mut(0).set(
                r,
                c,
                Cell {
                    value: Value::Empty,
                    formula: Some(format!("=A{}*3", r + 1).as_str().into()),
                },
            );
        }

        fast_recalc_cells(&mut host, &keys);
        assert!(host.calc.deps_built, "partial large fill must keep incremental graph");
        assert!(!host.tasks.needs_full, "partial large fill must not force full recalc");
        assert_eq!(
            host.calc.pending_dep_updates.len(),
            new_count as usize,
            "dep batch above SYNC_DEP_UPDATE_MAX_CELLS must defer off the UI thread"
        );
        // Calling flush_pending_dep_updates on the UI thread must NOT synchronously flush it.
        assert!(!flush_pending_dep_updates(&mut host));

        host.tasks.last_edit = Some(Instant::now() - Duration::from_secs(1));
        start_silent_recalc(&mut host, &ctx);
        assert!(host.calc.bg_recalc_rx.is_some());

        let deadline = Instant::now() + Duration::from_secs(15);
        while (host.tasks.recalc_pending() || host.calc.bg_recalc_rx.is_some())
            && Instant::now() < deadline
        {
            poll_silent_recalc(&mut host);
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(host.calc.pending_dep_updates.is_empty());
        assert_eq!(host.wb.sheet(0).value(0, 2), Value::Number(3.0));
        assert_eq!(
            host.wb.sheet(0).value(new_count - 1, 2),
            Value::Number(f64::from(new_count) * 3.0)
        );
        // Background-updated dependency graph tracks the newly filled formulas.
        assert!(
            host.calc
                .deps
                .edit_closure(&[(0, new_count - 1, 0)])
                .contains(&(0, new_count - 1, 2))
        );
    }

    #[test]
    fn pf_track2_trace_dependents_uses_deps_caps_and_jump_skips_sync_build_when_bg_running() {
        let mut host = MockRecalcHost::new();
        host.wb.sheets.push(sheetcore::Sheet::new("Sheet2"));
        host.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(42.0), formula: None });
        // 90 local dependents on Sheet1 + 90 cross-sheet dependents on Sheet2
        for r in 1..=90u32 {
            host.wb.sheet_mut(0).set(
                r,
                1,
                Cell {
                    value: Value::Empty,
                    formula: Some("=A1+1".into()),
                },
            );
            host.wb.sheet_mut(1).set(
                r,
                0,
                Cell {
                    value: Value::Empty,
                    formula: Some("=Sheet1!A1*2".into()),
                },
            );
        }
        host.sheet_idx = 0;
        host.sel = (0, 0);
        host.sel_end = (0, 0);

        // Part A: With `deps_built = true`, `trace_dependents` queries `Deps::direct_dependents_of_rect`
        // directly and caps at 64 local + 64 cross-sheet arrows.
        let built: Arc<Deps> = Deps::build(&host.wb).into();
        set_deps(&mut host, built);
        host.calc.deps_built = true;
        trace_dependents(&mut host);
        let local_arrows = host.analysis.trace_arrows.len();
        let cross_arrows: usize = host.analysis.cross_sheet_traces.iter().map(|(_, v)| v.len()).sum();
        assert_eq!(local_arrows, 64, "local dependent arrows must cap at 64 via Deps fast path");
        assert_eq!(cross_arrows, 64, "cross-sheet dependent arrows must cap at 64 via Deps fast path");

        // Part B: With `deps_built = false`, streaming fallback also caps at 64 + 64 without Vec<String> clone.
        host.calc.deps_built = false;
        host.analysis.trace_arrows.clear();
        host.analysis.cross_sheet_traces.clear();
        trace_dependents(&mut host);
        let local_fb = host.analysis.trace_arrows.len();
        let cross_fb: usize = host.analysis.cross_sheet_traces.iter().map(|(_, v)| v.len()).sum();
        assert_eq!(local_fb, 64, "streaming fallback must cap local arrows at 64");
        assert_eq!(cross_fb, 64, "streaming fallback must cap cross-sheet arrows at 64");

        // Part C: `jump_precedents_or_dependents` must NOT run synchronous `Deps::build` on UI thread
        // when a background dependency build (`bg_deps_rx`) is already in flight.
        let (_tx, rx) = std::sync::mpsc::channel();
        host.calc.bg_deps_rx = Some(DependencyBuild::new(rx, Arc::default()));
        host.calc.deps_built = false;
        host.status.clear();
        jump_precedents_or_dependents(&mut host, false, false);
        assert!(
            !host.calc.deps_built,
            "jump_precedents_or_dependents must not run sync Deps::build while bg_deps_rx is active"
        );
        assert!(
            !host.status.is_empty(),
            "jump_precedents_or_dependents should inform user that background index is building"
        );
    }

    #[test]
    fn bg_deps_and_silent_recalc_adopt_results_with_lightweight_clones_preserving_cleared_and_meta() {
        let _env = crate::test_env::TestEnv::new("bg-lightweight-clones");
        let mut host = MockRecalcHost::new();
        for r in 0..1_300u32 {
            host.wb.sheet_mut(0).set(
                r,
                0,
                Cell {
                    value: Value::Number(f64::from(r + 1)),
                    formula: None,
                },
            );
        }
        host.wb.sheet_mut(0).set(
            0,
            1,
            Cell {
                value: Value::Empty,
                formula: Some("=SUM(A1:A1300)".into()),
            },
        );
        host.wb.sheet_mut(0).cleared.insert(CellRef::new(5_000, 0));
        host.wb.sheet_mut(0).notes.insert(
            CellRef::new(0, 0),
            sheetcore::notes::Note {
                r: 0,
                c: 0,
                author: "u".into(),
                text: "keep-me".into(),
            },
        );
        host.calc.deps_built = false;
        ensure_deps_ready_or_bg(&mut host);
        assert!(host.calc.bg_deps_rx.is_some(), "expected background dependency build");
        let deadline = Instant::now() + Duration::from_secs(20);
        while !host.calc.deps_built {
            assert!(Instant::now() < deadline, "bg deps build timed out");
            poll_silent_recalc(&mut host);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            host.calc.deps.edit_closure(&[(0, 0, 0)]).contains(&(0, 0, 1)),
            "bg deps built from clone_for_calc must track SUM formula"
        );

        host.tasks.needs_full = true;
        spawn_silent_recalc_worker(&mut host, None);
        assert!(host.calc.bg_recalc_rx.is_some(), "expected silent bg recalc");
        let deadline = Instant::now() + Duration::from_secs(20);
        while host.calc.bg_recalc_rx.is_some() {
            assert!(Instant::now() < deadline, "silent bg recalc timed out");
            poll_silent_recalc(&mut host);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(host.wb.sheet(0).value(0, 1), Value::Number(845_650.0));
        assert!(
            host.wb.sheet(0).cleared.contains(&CellRef::new(5_000, 0)),
            "take_calculation must preserve pre-existing cleared journal"
        );
        assert_eq!(
            host.wb.sheet(0).notes.get(&CellRef::new(0, 0)).map(|n| n.text.as_str()),
            Some("keep-me"),
            "live workbook presentation metadata must remain intact after bg recalc adoption"
        );
    }

    #[test]
    fn c1_inflight_incremental_worker_and_concurrent_background_full_never_downgrades_needs_full() {
        let _env = crate::test_env::TestEnv::new("c1-bg-full-no-downgrade");
        let mut host = MockRecalcHost::new();

        // Build a >1,200-cell workbook with a 3-hop dynamic-array spill chain so
        // `recalc_interactive_plan` takes the budgeted large-workbook path where Hop 1 (B1) and
        // Hop 2 (C1) mutate live spill tails and return `InteractiveRecalc::BackgroundFull`,
        // stranding Hop 3 (D1) if `needs_full` is downgraded to `false`:
        //   A1 = 2
        //   B1 = =SEQUENCE(A1)             (Hop 1: B1:B2 -> grows to B1:B4 when A1=4)
        //   C1 = =SEQUENCE(B4+1)           (Hop 2: reads B4 -> grows from 1 to C1:C5)
        //   D1 = =SUM(C2:C6)               (Hop 3: reads C2:C6 tails, stranded at 0 without full recalc)
        //   F1 = 10, F2 = =F1*2            (unrelated cell calculated by an in-flight incremental worker)
        for r in 0..1_250u32 {
            host.wb.sheet_mut(0).set(
                r,
                25,
                Cell {
                    value: Value::Number(f64::from(r)),
                    formula: None,
                },
            );
        }
        host.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(2.0), formula: None });
        host.wb.sheet_mut(0).set(0, 1, Cell { value: Value::Empty, formula: Some("=SEQUENCE(A1)".into()) });
        host.wb.sheet_mut(0).set(0, 2, Cell { value: Value::Empty, formula: Some("=SEQUENCE(B4+1)".into()) });
        host.wb.sheet_mut(0).set(0, 3, Cell { value: Value::Empty, formula: Some("=SUM(C2:C6)".into()) });
        host.wb.sheet_mut(0).set(0, 5, Cell { value: Value::Number(10.0), formula: None });
        host.wb.sheet_mut(0).set(1, 5, Cell { value: Value::Empty, formula: Some("=F1*2".into()) });
        sheetcore::formula::recalc_all_force(&mut host.wb);
        host.calc.deps = Arc::new(Deps::build_after_recalc(&host.wb));
        host.calc.deps_built = true;
        assert_eq!(host.wb.sheet(0).value(0, 3), Value::Number(0.0)); // C2:C6 empty when B4=0

        // Part A: An incremental background worker is in flight (`!tasks.needs_full`), and a
        // concurrent small edit (`A1 = 4`) returns `InteractiveRecalc::BackgroundFull`:
        // `fast_recalc_cells` MUST cancel the obsolete incremental worker and keep `needs_full = true`.
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let (_hold_tx, hold_rx) = std::sync::mpsc::channel();
        host.calc.bg_recalc_rx = Some(hold_rx);
        host.calc.bg_recalc_cancel = Some(cancel_flag.clone());
        host.tasks.needs_full = false;

        // Snapshot before the concurrent edit to simulate an already-completed incremental worker
        // that finished recalculating unrelated `F2` just before cancellation.
        let pre_edit_revs = vec![host.wb.sheet(0).cell_revision()];
        let mut inc_worker_wb = host.wb.clone();
        inc_worker_wb.sheet_mut(0).set_formula_cache(1, 5, Value::Number(20.0));

        host.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(4.0), formula: None });
        host.doc_gen += 1;
        fast_recalc_cells(&mut host, &[(0, 0, 0)]);

        assert!(
            cancel_flag.load(Ordering::Relaxed),
            "BackgroundFull concurrent with an incremental worker must cancel the obsolete incremental worker"
        );
        assert!(
            host.calc.bg_recalc_rx.is_none(),
            "cancelled incremental worker receiver must be cleared"
        );
        assert!(
            host.tasks.needs_full,
            "BackgroundFull must escalate tasks.needs_full = true"
        );
        // Hop 1 & Hop 2 tails mutated live wb while Hop 3 (D1) is still stranded at 0.0!
        assert_eq!(host.wb.sheet(0).value(3, 1), Value::Number(4.0));
        assert_eq!(host.wb.sheet(0).value(4, 2), Value::Number(5.0));
        assert_eq!(host.wb.sheet(0).value(0, 3), Value::Number(0.0));

        // Part B: Even if a worker finishes with `ApplyOutcome::PartialUntaintedAdopted` while
        // `tasks.needs_full == true` (e.g. race where the result arrived right before cancel or
        // from an in-flight worker), `poll_silent_recalc` MUST NOT downgrade `needs_full` to `false`!
        let (tx, rx) = std::sync::mpsc::channel();
        host.calc.bg_recalc_rx = Some(rx);
        host.calc.bg_recalc_concurrent_edits.push((0, 0, 0));
        tx.send((
            host.doc_uid,
            host.wb_epoch,
            host.doc_gen.saturating_sub(1),
            CalculatedSnapshot {
                revisions: pre_edit_revs,
                workbook: Box::new(inc_worker_wb),
            },
            None,
        ))
        .unwrap();

        poll_silent_recalc(&mut host);
        assert!(
            host.tasks.needs_full,
            "poll_silent_recalc PartialUntaintedAdopted must NEVER downgrade needs_full = true to false"
        );
        assert!(
            host.wb.calc_pending,
            "calc_pending must remain true until full recalc completes"
        );

        // Spawn and poll the follow-up full background worker -> Hop 3+ (D1) converges to exact
        // `recalc_all_force` value!
        spawn_silent_recalc_worker(&mut host, None);
        let deadline = Instant::now() + Duration::from_secs(15);
        while host.calc.bg_recalc_rx.is_some() {
            assert!(Instant::now() < deadline, "full bg recalc timed out");
            poll_silent_recalc(&mut host);
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(!host.tasks.needs_full);

        let mut expected_wb = host.wb.clone();
        sheetcore::formula::recalc_all_force(&mut expected_wb);
        assert_eq!(
            host.wb.sheet(0).value(0, 3),
            expected_wb.sheet(0).value(0, 3),
            "Hop 3+ dependent D1 must converge to exact recalc_all_force value (SUM(2..=5)=14)"
        );
        assert_eq!(host.wb.sheet(0).value(0, 3), Value::Number(14.0));
    }

    #[test]
    fn h2_app_fast_recalc_and_bg_incremental_refresh_spill_watches_after_evaluation() {
        let _env = crate::test_env::TestEnv::new("h2-app-spill-watch-refresh");
        let mut host = MockRecalcHost::new();

        // Setup: A1 = 5, C1 = =SEQUENCE(A1) (spills C1:C5, blocking C3).
        host.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(5.0), formula: None });
        host.wb.sheet_mut(0).set(
            0,
            2,
            Cell {
                value: Value::Empty,
                formula: Some("=SEQUENCE(A1)".into()),
            },
        );
        recalc_all_and_deps_adaptive(&mut host);
        assert_eq!(host.wb.sheet(0).value(2, 2), Value::Number(3.0)); // C3 = 3

        // 1) Author newly blocked dynamic array `B3 = =SEQUENCE(1, 3)` via `fast_recalc_cells`.
        //    Before eval, `spill_shapes[B3]` does not exist; after eval, `spill_shapes[B3] == (0, 0)`.
        //    `fast_recalc_cells` MUST refresh `Deps` spill watches AFTER evaluation!
        host.wb.sheet_mut(0).set(
            2,
            1,
            Cell {
                value: Value::Empty,
                formula: Some("=SEQUENCE(1, 3)".into()),
            },
        );
        fast_recalc_cells(&mut host, &[(0, 2, 1)]);
        assert_eq!(
            host.wb.sheet(0).value(2, 1),
            Value::Error(sheetcore::formula::ErrKind::Spill),
            "B3 must be blocked (#SPILL!) by C3"
        );
        assert!(
            host.calc.deps.tracks_spill((0, 2, 1)),
            "fast_recalc_cells must register spill watch for newly authored blocked B3"
        );
        assert!(
            host.calc.deps.edit_closure(&[(0, 2, 2)]).contains(&(0, 2, 1)),
            "Deps spill watch on B3 must include obstacle coordinate C3=(0,2,2)"
        );

        // 2) Direct obstacle removal scenario: author `B6 = =SEQUENCE(1, 3)` blocked by literal `C6 = 99`,
        //    then clear `C6` via `fast_recalc_cells` -> `B6` unblocks immediately and updates watch!
        host.wb.sheet_mut(0).set(5, 2, Cell { value: Value::Number(99.0), formula: None });
        host.wb.sheet_mut(0).set(
            5,
            1,
            Cell {
                value: Value::Empty,
                formula: Some("=SEQUENCE(1, 3)".into()),
            },
        );
        fast_recalc_cells(&mut host, &[(0, 5, 1)]);
        assert_eq!(
            host.wb.sheet(0).value(5, 1),
            Value::Error(sheetcore::formula::ErrKind::Spill)
        );
        assert!(host.calc.deps.tracks_spill((0, 5, 1)));

        host.wb.sheet_mut(0).remove(5, 2);
        fast_recalc_cells(&mut host, &[(0, 5, 2)]);
        assert_eq!(host.wb.sheet(0).value(5, 1), Value::Number(1.0));
        assert_eq!(host.wb.sheet(0).value(5, 2), Value::Number(2.0));
        assert_eq!(host.wb.sheet(0).value(5, 3), Value::Number(3.0));
        assert!(host.calc.deps.tracks_spill((0, 5, 1)));
        assert!(
            host.calc.deps.edit_closure(&[(0, 5, 3)]).contains(&(0, 5, 1)),
            "after unblocking, B6 watch must cover its full materialized D6=(0,5,3) footprint"
        );

        // 3) Background incremental adoption (`poll_silent_recalc` with `d = None`) adopting a
        //    newly grown spill (`E1 = =SEQUENCE(E10)` growing from 1 -> 4 rows) must ALSO refresh
        //    `Deps` spill watch so writing an obstacle into E4 re-evaluates E1!
        host.wb.sheet_mut(0).set(9, 4, Cell { value: Value::Number(1.0), formula: None });
        host.wb.sheet_mut(0).set(
            0,
            4,
            Cell {
                value: Value::Empty,
                formula: Some("=SEQUENCE(E10)".into()),
            },
        );
        recalc_all_and_deps_adaptive(&mut host);
        assert!(!host.calc.deps.tracks_spill((0, 0, 4)), "1x1 result needs no spill watch");

        host.wb.sheet_mut(0).set(9, 4, Cell { value: Value::Number(4.0), formula: None });
        let revs = vec![host.wb.sheet(0).cell_revision()];
        let mut bg_wb = host.wb.clone();
        sheetcore::formula::recalc_dirty(&mut bg_wb, &host.calc.deps, &[(0, 9, 4)]);
        let (tx, rx) = std::sync::mpsc::channel();
        host.calc.bg_recalc_rx = Some(rx);
        tx.send((
            host.doc_uid,
            host.wb_epoch,
            host.doc_gen,
            CalculatedSnapshot {
                revisions: revs,
                workbook: Box::new(bg_wb),
            },
            None,
        ))
        .unwrap();

        poll_silent_recalc(&mut host);
        assert_eq!(host.wb.sheet(0).value(3, 4), Value::Number(4.0));
        assert!(
            host.calc.deps.tracks_spill((0, 0, 4)),
            "poll_silent_recalc incremental adoption must refresh spill watch for grown spill E1"
        );
        assert!(
            host.calc.deps.edit_closure(&[(0, 3, 4)]).contains(&(0, 0, 4)),
            "refreshed spill watch for E1 must watch E4=(0,3,4)"
        );
    }

    #[test]
    fn ocr_e2e_h2_core_and_app_spill_unblock_small_and_large_workbooks() {
        let _env = crate::test_env::TestEnv::new("ocr-e2e-h2-spill-unblock");

        // 1. Small workbook: author blocked B3 via fast_recalc_cells, then shrink C1 via A1=2 ->
        //    H2-core Guard 2 unblocks B3:D3=[1,2,3] and H2-app refreshes B3's spill watch.
        let mut small = MockRecalcHost::new();
        small.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(5.0), formula: None });
        small.wb.sheet_mut(0).set(
            0,
            2,
            Cell {
                value: Value::Empty,
                formula: Some("=SEQUENCE(A1)".into()),
            },
        );
        recalc_all_and_deps_adaptive(&mut small);
        small.wb.sheet_mut(0).set(
            2,
            1,
            Cell {
                value: Value::Empty,
                formula: Some("=SEQUENCE(1,3)".into()),
            },
        );
        fast_recalc_cells(&mut small, &[(0, 2, 1)]);
        assert_eq!(small.wb.sheet(0).value(2, 1), Value::Error(sheetcore::formula::ErrKind::Spill));
        assert!(small.calc.deps.tracks_spill((0, 2, 1)));

        small.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(2.0), formula: None });
        fast_recalc_cells(&mut small, &[(0, 0, 0)]);
        assert_eq!(small.wb.sheet(0).value(0, 2), Value::Number(1.0));
        assert_eq!(small.wb.sheet(0).value(1, 2), Value::Number(2.0));
        assert_eq!(small.wb.sheet(0).value(2, 1), Value::Number(1.0));
        assert_eq!(small.wb.sheet(0).value(2, 2), Value::Number(2.0));
        assert_eq!(small.wb.sheet(0).value(2, 3), Value::Number(3.0));
        assert!(
            small.calc.deps.edit_closure(&[(0, 2, 3)]).contains(&(0, 2, 1)),
            "unblocked B3 watch must cover full materialized D3=(0,2,3)"
        );

        // 2. Large (>1,200 cells) workbook: shrinking C1 escalates interactive plan to BackgroundFull;
        //    spawning and polling the full worker unblocks B3:D3=[1,2,3] cleanly.
        let mut large = MockRecalcHost::new();
        for r in 50..1350u32 {
            large.wb.sheet_mut(0).set(r, 10, Cell { value: Value::Number(1.0), formula: None });
        }
        large.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(5.0), formula: None });
        large.wb.sheet_mut(0).set(
            0,
            2,
            Cell {
                value: Value::Empty,
                formula: Some("=SEQUENCE(A1)".into()),
            },
        );
        sheetcore::formula::recalc_all_force(&mut large.wb);
        large.calc.deps = Arc::new(Deps::build_after_recalc(&large.wb));
        large.calc.deps_built = true;

        large.wb.sheet_mut(0).set(
            2,
            1,
            Cell {
                value: Value::Empty,
                formula: Some("=SEQUENCE(1,3)".into()),
            },
        );
        fast_recalc_cells(&mut large, &[(0, 2, 1)]);
        assert_eq!(large.wb.sheet(0).value(2, 1), Value::Error(sheetcore::formula::ErrKind::Spill));
        assert!(large.calc.deps.tracks_spill((0, 2, 1)));

        large.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(2.0), formula: None });
        fast_recalc_cells(&mut large, &[(0, 0, 0)]);
        assert!(
            large.tasks.needs_full,
            "shrinking spill on large sheet with (0,0) blocked anchor must escalate to BackgroundFull"
        );
        spawn_silent_recalc_worker(&mut large, None);
        let deadline = Instant::now() + Duration::from_secs(15);
        while large.calc.bg_recalc_rx.is_some() {
            assert!(Instant::now() < deadline, "full bg recalc timed out");
            poll_silent_recalc(&mut large);
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(!large.tasks.needs_full);
        assert_eq!(large.wb.sheet(0).value(2, 1), Value::Number(1.0));
        assert_eq!(large.wb.sheet(0).value(2, 2), Value::Number(2.0));
        assert_eq!(large.wb.sheet(0).value(2, 3), Value::Number(3.0));
    }
}
