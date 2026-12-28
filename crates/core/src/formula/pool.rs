//! Persistent global worker thread pool for formula engine parallelism.
//!
//! Eliminates per-pass / per-level `std::thread::scope` OS thread creation overhead
//! while remaining zero-dependency, panic-safe, re-entrancy-safe, and safe for
//! concurrent callers (e.g., parallel tests or simultaneous background recalc + deps build).

use std::cell::Cell;
use std::collections::VecDeque;
#[cfg(panic = "unwind")]
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

thread_local! {
    static IN_POOL_WORKER: Cell<bool> = const { Cell::new(false) };
}

struct JobState {
    /// Erased pointer to `&(dyn Fn(usize) + Sync)` living on the caller's stack.
    /// Soundness: caller MUST NOT return (even on panic) until `closed == true` and
    /// `helpers_finished == helpers_joined`, guaranteeing the pointed-to closure outlives
    /// all worker invocations.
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

// Safety: `func_ptr` points to a `Sync` closure valid until the caller waits on `done_cv`.
unsafe impl Send for JobState {}
unsafe impl Sync for JobState {}
unsafe impl Send for JobEntry {}
unsafe impl Sync for JobEntry {}

struct QueueState {
    jobs: VecDeque<Arc<JobEntry>>,
}

struct PoolShared {
    max_threads: usize,
    queue: Mutex<QueueState>,
    wake_cv: Condvar,
}

static POOL_SHARED: OnceLock<Arc<PoolShared>> = OnceLock::new();
static WORKER_IDLE_HOOK: OnceLock<fn()> = OnceLock::new();
static COLLECT_EPOCH: AtomicU64 = AtomicU64::new(0);

/// Register an optional allocator/heap cleanup callback executed once on a persistent
/// pool worker after it finishes a burst and stays idle for 250ms, or when explicitly
/// nudged after cross-thread drops.
pub(crate) fn set_worker_idle_hook(hook: fn()) {
    let _ = WORKER_IDLE_HOOK.set(hook);
}

#[inline]
pub(crate) fn worker_idle_hook() -> Option<fn()> {
    WORKER_IDLE_HOOK.get().copied()
}

#[inline]
pub(crate) fn invoke_worker_idle_hook() {
    crate::model::clear_short_str_tls();
    super::compiled::clear_tls();
    if let Some(hook) = worker_idle_hook() {
        hook();
    }
}

#[inline]
pub(crate) fn collect_epoch() -> u64 {
    COLLECT_EPOCH.load(Ordering::Acquire)
}

/// Nudge idle persistent core pool workers (`formula` and `data`) that have executed
/// work to clear thread-local caches and invoke the registered heap cleanup hook once
/// (e.g. `mi_collect(true)`) so cross-thread frees dropped on another worker/disposal
/// thread are reclaimed promptly.
pub(crate) fn request_worker_heap_collect() {
    super::compiled::clear_tls();
    super::compiled::trim_global_cache_cold();
    COLLECT_EPOCH.fetch_add(1, Ordering::AcqRel);
    if let Some(shared) = POOL_SHARED.get() {
        let _q = shared.queue.lock().unwrap_or_else(|e| e.into_inner());
        shared.wake_cv.notify_all();
    }
    if WORKER_IDLE_HOOK.get().is_some() {
        crate::sort_filter::data_pool::wake_for_collect();
    }
}

fn set_worker_below_normal_priority() {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
        };
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
}

fn shared_pool() -> &'static Arc<PoolShared> {
    POOL_SHARED.get_or_init(|| {
        let total = crate::parallel_budget::worker_limit().min(32);
        let bg_workers = total.saturating_sub(1);
        let shared = Arc::new(PoolShared {
            max_threads: total,
            queue: Mutex::new(QueueState {
                jobs: VecDeque::new(),
            }),
            wake_cv: Condvar::new(),
        });
        for idx in 0..bg_workers {
            let shared_clone = Arc::clone(&shared);
            let builder = std::thread::Builder::new()
                .name(format!("cellan-formula-{idx}"))
                .stack_size(8 * 1024 * 1024);
            let _ = builder.spawn(move || worker_loop(shared_clone));
        }
        shared
    })
}

fn worker_loop(shared: Arc<PoolShared>) {
    set_worker_below_normal_priority();
    IN_POOL_WORKER.with(|flag| flag.set(true));
    let mut ever_ran_work = false;
    let mut ran_work = false;
    let mut seen_epoch = collect_epoch();
    loop {
        let claimed: (Arc<JobEntry>, *const (), fn(*const (), usize), usize) = {
            let mut q = shared.queue.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                let mut found = None;
                for job_arc in &q.jobs {
                    let mut job = job_arc.state.lock().unwrap_or_else(|e| e.into_inner());
                    if !job.closed && job.helpers_joined < job.max_helpers {
                        job.helpers_joined += 1;
                        let tid = job.helpers_joined; // caller runs tid 0; helpers run 1..=max_helpers
                        found = Some((Arc::clone(job_arc), job.func_ptr, job.trampoline, tid));
                        break;
                    }
                }
                if let Some(item) = found {
                    break item;
                }
                let cur_epoch = collect_epoch();
                if ever_ran_work && seen_epoch != cur_epoch {
                    drop(q);
                    invoke_worker_idle_hook();
                    seen_epoch = cur_epoch;
                    ran_work = false;
                    q = shared.queue.lock().unwrap_or_else(|e| e.into_inner());
                    continue;
                }
                if ran_work {
                    let (next_q, wait_res) = shared
                        .wake_cv
                        .wait_timeout(q, std::time::Duration::from_millis(250))
                        .unwrap_or_else(|e| e.into_inner());
                    q = next_q;
                    if wait_res.timed_out() {
                        let has_claimable = q.jobs.iter().any(|job_arc| {
                            let job = job_arc.state.lock().unwrap_or_else(|e| e.into_inner());
                            !job.closed && job.helpers_joined < job.max_helpers
                        });
                        if !has_claimable {
                            let epoch_now = collect_epoch();
                            drop(q);
                            invoke_worker_idle_hook();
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

/// Maximum number of threads available in the persistent formula pool (capped at 32).
#[inline]
pub(crate) fn max_workers() -> usize {
    shared_pool().max_threads
}

/// Execute `f(worker_id)` across up to `requested_threads` threads (the calling thread
/// participates as `worker_id = 0`, and persistent pool threads assist as `1..requested_threads`).
///
/// Callers MUST use dynamic work distribution (e.g. atomic chunk index or shared work queue)
/// so that completion does not require a specific number of helper threads to join.
pub(crate) fn run_parallel<F>(requested_threads: usize, f: F)
where
    F: Fn(usize) + Sync,
{
    let shared = shared_pool();
    let threads = requested_threads.min(shared.max_threads);
    if threads <= 1 || IN_POOL_WORKER.with(Cell::get) {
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
        // Safety: `ptr` points to `f: F` on caller's stack which stays alive until all helpers finish.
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
        q.jobs.push_back(Arc::clone(&job_arc));
        if threads == 2 {
            shared.wake_cv.notify_one();
        } else {
            shared.wake_cv.notify_all();
        }
    }

    // Ensure that even if caller's `f(0)` panics, we close the job and wait for all
    // active helpers to finish BEFORE unwinding `f`'s stack frame!
    struct CloseGuard<'a> {
        shared: &'a PoolShared,
        job_arc: Arc<JobEntry>,
    }

    impl Drop for CloseGuard<'_> {
        fn drop(&mut self) {
            // Remove from global queue first so no new helpers can claim it.
            {
                let mut q = self.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
                let mut job = self.job_arc.state.lock().unwrap_or_else(|e| e.into_inner());
                job.closed = true;
                q.jobs.retain(|j| !Arc::ptr_eq(j, &self.job_arc));
            }
            // Wait until every helper that already joined finishes executing `trampoline`.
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
        // Under `panic = "abort"`, any panic terminates the process immediately without
        // unwinding `f`'s stack frame; on normal return `drop(guard)` joins all active helpers.
        f(0);
        drop(guard);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn max_workers_reserves_ui_core_on_multicore_and_runs_parallel_jobs() {
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
        let workers = max_workers();
        assert!(workers >= 1);
        if cores >= 2 {
            assert!(
                workers <= cores.saturating_sub(1).min(32),
                "expected at least one logical core reserved for UI (cores={cores}, workers={workers})"
            );
        }
        let next = AtomicUsize::new(0);
        let sum = AtomicUsize::new(0);
        run_parallel(workers.max(2), |_| {
            loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                if i >= 64 {
                    break;
                }
                sum.fetch_add(i + 1, Ordering::Relaxed);
            }
        });
        assert_eq!(sum.load(Ordering::Relaxed), 64 * 65 / 2);
    }

    #[test]
    fn worker_idle_hook_and_collect_epoch_wake_formula_and_data_pools() {
        // The worker hook is a process-wide OnceLock. Keep a full-suite run
        // independent of the other tests' helper reservations and collection epochs.
        const CHILD: &str = "CELLAN_TEST_POOL_IDLE_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "formula::pool::tests::worker_idle_hook_and_collect_epoch_wake_formula_and_data_pools",
                       "--test-threads=1", "--color=never"])
                .env(CHILD, "1")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&child.stdout);
            assert!(child.status.success() && stdout.contains("1 passed; 0 failed; 0 ignored;"),
                    "{stdout}\n{}", String::from_utf8_lossy(&child.stderr));
            return;
        }
        use std::time::{Duration, Instant};
        thread_local! {
            static WATCH: std::cell::Cell<Option<(u64, std::sync::Arc<AtomicUsize>)>> = const {
                std::cell::Cell::new(None)
            };
        }
        fn observed_idle() {
            WATCH.with(|slot| {
                if let Some((epoch, signal)) = slot.take() {
                    if epoch == collect_epoch() {
                        slot.set(Some((epoch, signal)));
                    } else {
                        signal.fetch_add(1, Ordering::Release);
                    }
                }
            });
        }
        set_worker_idle_hook(observed_idle);
        let round = |expect_helpers: bool| {
            let mut hooks = Vec::new();
            for data in [false, true] {
                let started = AtomicUsize::new(0);
                let ran = std::sync::Arc::new(AtomicUsize::new(0));
                let f = |tid: usize| {
                    if tid != 0 {
                        WATCH.with(|slot| slot.set(Some((collect_epoch(), std::sync::Arc::clone(&ran)))));
                        started.fetch_add(1, Ordering::Release);
                    } else if expect_helpers {
                        let end = Instant::now() + Duration::from_secs(3);
                        while started.load(Ordering::Acquire) == 0 && Instant::now() < end {
                            std::thread::sleep(Duration::from_millis(1));
                        }
                    }
                };
                if data { crate::sort_filter::data_pool::run_parallel(2, f); }
                else { run_parallel(2, f); }
                assert_eq!(started.load(Ordering::Acquire), usize::from(expect_helpers),
                           "fresh task participation, data_pool={data}");
                hooks.push(ran);
            }
            request_worker_heap_collect();
            if expect_helpers {
                let end = Instant::now() + Duration::from_secs(3);
                while hooks.iter().any(|h| h.load(Ordering::Acquire) == 0) && Instant::now() < end {
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
            for (index, hook) in hooks.iter().enumerate() {
                assert_eq!(hook.load(Ordering::Acquire), usize::from(expect_helpers),
                           "round-local callbacks, data_pool={}", index == 1);
            }
        };
        // Before and after a successful parallel job, even if existing workers now wake.
        {
            let _held = crate::parallel_budget::reserve_helpers(usize::MAX);
            round(false);
        }
        if max_workers().min(crate::sort_filter::data_pool::max_workers()) == 1 {
            round(false); // only serial behavior is observable on this machine
            return;
        }
        round(true);
        {
            let _held = crate::parallel_budget::reserve_helpers(usize::MAX);
            round(false);
        }
        round(true);
    }

    /// F17: verify formula pool workers invoke `invoke_worker_idle_hook()` -> `compiled::clear_tls()`
    /// rather than bypassing it, releasing `Weak<str>` slots pinned in worker `PTR_CACHE`.
    #[test]
    fn formula_pool_workers_clear_compiled_tls_on_collect() {
        let shared_a: Arc<str> = Arc::from("=IF(E1>0,E1+6421,0)");
        let _shared_b = Arc::clone(&shared_a);
        let next = AtomicUsize::new(0);
        run_parallel(max_workers().min(4).max(2), |_| {
            while next.fetch_add(1, Ordering::Relaxed) < 128 {
                let _ = super::super::compiled::with_eval_arc(&shared_a, 1, 4, |_, _, _, _| ());
            }
        });
        assert!(
            Arc::weak_count(&shared_a) > 0,
            "expected formula pool workers to cache Weak<str> in compiled PTR_CACHE"
        );
        request_worker_heap_collect();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while Arc::weak_count(&shared_a) > 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(
            Arc::weak_count(&shared_a),
            0,
            "expected formula pool workers to release compiled TLS Weak<str> refs on collect"
        );
    }
}
