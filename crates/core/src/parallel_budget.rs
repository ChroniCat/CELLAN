//! The formula and data pools share a limit on *active* helpers. The app registers
//! its running workbook jobs, including their calling threads, against this limit.
//! Existing work is never preempted. A new caller can always make progress alone.

use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};

static BUDGET: LazyLock<Budget> = LazyLock::new(|| {
    // A separate test binary gets one fixed pool size before either pool starts.
    // Processor affinity alone does not change available_parallelism on all Windows hosts.
    #[cfg(test)]
    if let Ok(raw) = std::env::var("CELLAN_TEST_BUDGET_CPUS") {
        let cpus = raw.parse::<usize>().unwrap();
        assert!((1..=32).contains(&cpus));
        return Budget::new(cpus);
    }
    Budget::new(std::thread::available_parallelism().map_or(1, usize::from))
});

// One atomic snapshot prevents simultaneous reservations in the two pools from
// both spending the same capacity. The upper half counts running workbook jobs
// and the lower half counts their reserved helpers. No payload is published here.
const JOB: u64 = 1 << 32;

struct Budget {
    limit: usize,
    state: AtomicU64,
}

impl Budget {
    fn new(cores: usize) -> Self {
        Self {
            limit: cores.saturating_sub(1).clamp(1, 32),
            state: AtomicU64::new(0),
        }
    }

    fn enter(&self) -> WorkbookJob<'_> {
        self.state.fetch_add(JOB, Ordering::Relaxed);
        WorkbookJob(self)
    }

    fn available(&self) -> usize {
        let state = self.state.load(Ordering::Relaxed);
        let callers = ((state >> 32) as usize).max(1);
        let reserved = state as u32 as usize;
        self.limit.saturating_sub(callers).saturating_sub(reserved)
    }

    fn reserve(&self, requested: usize) -> Helpers<'_> {
        let mut state = self.state.load(Ordering::Relaxed);
        loop {
            // Standalone core calls also run worker 0 on the caller.
            let callers = ((state >> 32) as usize).max(1);
            let reserved = state as u32 as usize;
            let free = self.limit.saturating_sub(callers).saturating_sub(reserved);
            let count = requested.min(free);
            if count == 0 {
                return Helpers {
                    budget: self,
                    count,
                };
            }
            match self.state.compare_exchange_weak(
                state,
                state + count as u64,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    return Helpers {
                        budget: self,
                        count,
                    };
                }
                Err(actual) => state = actual,
            }
        }
    }
}

/// Register one running outer job after dequeueing it. Hold the guard for the
/// whole job, including cancellation paths. Registering never waits for space.
pub fn workbook_job() -> WorkbookJob<'static> {
    BUDGET.enter()
}

#[must_use = "keep the guard alive while the workbook job runs"]
pub struct WorkbookJob<'a>(&'a Budget);

impl Drop for WorkbookJob<'_> {
    fn drop(&mut self) {
        self.0.state.fetch_sub(JOB, Ordering::Relaxed);
    }
}

pub(crate) fn worker_limit() -> usize {
    BUDGET.limit
}

pub(crate) fn available_helpers() -> usize {
    BUDGET.available()
}

pub(crate) fn reserve_helpers(requested: usize) -> Helpers<'static> {
    BUDGET.reserve(requested)
}

pub(crate) struct Helpers<'a> {
    budget: &'a Budget,
    pub(crate) count: usize,
}

impl Drop for Helpers<'_> {
    fn drop(&mut self) {
        if self.count != 0 {
            self.budget
                .state
                .fetch_sub(self.count as u64, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{formula::pool, sort_filter::data_pool};
    use std::sync::Barrier;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn small_machine_worker_limits_and_batch_eligibility() {
        if let Ok(raw) = std::env::var("CELLAN_TEST_BUDGET_CPUS") {
            let cpus = raw.parse::<usize>().unwrap();
            let expected = cpus.saturating_sub(1).clamp(1, 32);
            assert_eq!(worker_limit(), expected);
            assert_eq!(crate::formula::pool::max_workers(), expected);
            assert_eq!(crate::sort_filter::data_pool::max_workers(), expected.min(16));
            return;
        }
        for (cpus, limit, cap, eligible) in [
            (1,1,1,false), (2,1,1,false), (3,2,2,true), (4,3,3,true),
            (8,7,7,true), (9,8,8,true), (24,23,8,true),
        ] {
            let b = Budget::new(cpus);
            assert_eq!(b.limit, limit);
            assert_eq!(b.limit.min(8), cap);
            let held = b.reserve(usize::MAX);
            assert_eq!(held.count, limit - 1);
            assert_eq!(held.count > 0, eligible);
            assert_eq!(b.reserve(1).count, 0);
            drop(held);
            assert_eq!(b.available(), limit - 1);
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "--test-threads=1", "--color=never",
                       "parallel_budget::tests::small_machine_worker_limits_and_batch_eligibility",
                       "formula::scalar_batch::tests::large_mixed_batch_reuses_numeric_results_and_preserves_spill_passes",
                       "crypto::tests::autosave_budget_caps_crypto_parallel_workers_and_roundtrips_payload",
                       "formula::pool::tests::worker_idle_hook_and_collect_epoch_wake_formula_and_data_pools"])
                .env("CELLAN_TEST_BUDGET_CPUS", cpus.to_string())
                .env("CELLAN_TEST_POOL_IDLE_CHILD", "1")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&child.stdout);
            assert!(child.status.success() && stdout.contains("4 passed; 0 failed; 0 ignored;"),
                    "cpus={cpus} {stdout}\n{}", String::from_utf8_lossy(&child.stderr));
            eprintln!("budget matrix processors={cpus} workers={limit} manual_cap={cap}");
        }
    }

    #[test]
    fn reserves_ui_and_caller_without_penalizing_a_single_job() {
        for (cores, helpers) in [(1, 0), (2, 0), (3, 1), (8, 6), (24, 22), (64, 31)] {
            let budget = Budget::new(cores);
            assert_eq!(budget.available(), helpers);
            assert_eq!(budget.reserve(usize::MAX).count, helpers);
            let _job = budget.enter();
            assert_eq!(budget.available(), helpers);
            let held = budget.reserve(helpers);
            assert_eq!(budget.available(), 0);
            drop(held);
            assert_eq!(budget.reserve(usize::MAX).count, helpers);
            assert_eq!(budget.reserve(2).count, helpers.min(2));
        }
    }

    #[test]
    fn simultaneous_pools_share_remaining_capacity_and_release_it() {
        let budget = Budget::new(8);
        let barrier = Barrier::new(2);
        let claim = || {
            let _job = budget.enter();
            barrier.wait();
            let helpers = budget.reserve(4);
            barrier.wait();
            helpers.count
        };
        let sum = std::thread::scope(|scope| {
            let other = scope.spawn(&claim);
            claim() + other.join().unwrap()
        });
        assert_eq!(sum, 5); // 8 logical CPUs less the UI and two callers.
        assert_eq!(budget.state.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn late_jobs_do_not_wait_for_or_revoke_existing_reservations() {
        let budget = Budget::new(4);
        let _first = budget.enter();
        let active = budget.reserve(8);
        let second = budget.enter();
        assert_eq!(active.count, 2);
        assert_eq!(budget.reserve(1).count, 0);
        drop(active);
        assert_eq!(budget.reserve(8).count, 1);
        drop(second);
        assert_eq!(budget.reserve(8).count, 2);
    }

    #[cfg(panic = "unwind")]
    #[test]
    fn unwinding_releases_job_and_helper_reservations() {
        let budget = Budget::new(8);
        let result = std::panic::catch_unwind(|| {
            let _job = budget.enter();
            let _helpers = budget.reserve(6);
            panic!("interrupted workbook operation");
        });
        assert!(result.is_err());
        assert_eq!(budget.state.load(Ordering::Relaxed), 0);
        assert_eq!(budget.reserve(8).count, 6);
    }

    #[test]
    fn nested_formula_and_data_pools_process_each_chunk_once() {
        let _job = workbook_job();
        let next = AtomicUsize::new(0);
        let chunks = [const { AtomicUsize::new(0) }; 257];
        pool::run_parallel(8, |_| {
            data_pool::run_parallel(8, |_| {
                pool::run_parallel(4, |_| {
                    while let Some(chunk) = chunks.get(next.fetch_add(1, Ordering::Relaxed)) {
                        chunk.fetch_add(1, Ordering::Relaxed);
                    }
                });
            });
        });
        assert!(chunks.iter().all(|n| n.load(Ordering::Relaxed) == 1));
    }
}
