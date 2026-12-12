//! Process-wide application workers. A tab carries its scheduling identity across moves.
//! No worker holds the queue mutex while running, dropping a snapshot or waiting on I/O.
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use super::{CollectHeapOnDrop, dispose_large_value, set_background_thread_priority};

type Job = Box<dyn FnOnce() + Send + 'static>;

#[derive(Default)]
pub(crate) struct BookSchedule {
    parked: Arc<AtomicBool>,
    // Only tab navigation remaps the window epoch. Reloads and replacements still invalidate it.
    epoch_alias: Option<(u64, u64)>,
    pub(crate) open_cancel: Arc<AtomicBool>,
    graph: Option<Arc<AtomicBool>>,
    silent: Option<Arc<AtomicBool>>,
    manual: Option<Arc<AtomicBool>>,
}

impl BookSchedule {
    pub(crate) fn park(&mut self, window_epoch: u64) {
        self.epoch_alias = Some((window_epoch, self.calculation_epoch(window_epoch)));
        self.set_parked(true);
    }

    pub(crate) fn activate(&mut self, window_epoch: u64) {
        if let Some((_, original)) = self.epoch_alias {
            self.epoch_alias = Some((window_epoch, original));
        }
        self.set_parked(false);
    }

    pub(super) fn calculation_epoch(&self, window_epoch: u64) -> u64 {
        match self.epoch_alias {
            Some((activated, original))
                if self.parked.load(Ordering::Relaxed) || activated == window_epoch =>
            {
                original
            }
            _ => window_epoch,
        }
    }

    pub(super) fn set_parked(&self, parked: bool) {
        if self.parked.swap(parked, Ordering::Relaxed)
            && !parked
            && Arc::strong_count(&self.parked) > 1
            && let Some(pool) = CALC.get()
        {
            // A promoted job can now use the reserved worker, even if no job just finished.
            let _state = pool.state.lock().unwrap_or_else(|e| e.into_inner());
            pool.ready.notify_all();
        }
    }

    pub(crate) fn cancel_open(&self) {
        self.open_cancel.store(true, Ordering::Relaxed);
        if let Some(pool) = CALC.get() {
            pool.withdraw(|job| job.opening && Arc::ptr_eq(&self.parked, &job.parked));
        }
    }

    pub(crate) fn open(&self) -> BookJob {
        BookJob {
            parked: self.parked.clone(),
            opening: true,
            cancel: None,
        }
    }

    fn calculation(&self, cancel: &Arc<AtomicBool>) -> BookJob {
        BookJob {
            parked: self.parked.clone(),
            opening: false,
            cancel: Some(cancel.clone()),
        }
    }

    pub(super) fn graph(&mut self, cancel: &Arc<AtomicBool>) -> BookJob {
        if let Some(old) = self.graph.replace(cancel.clone()) {
            cancel_queued(&old);
        }
        self.calculation(cancel)
    }

    pub(super) fn silent(&mut self, cancel: &Arc<AtomicBool>) -> BookJob {
        if let Some(old) = self.silent.replace(cancel.clone()) {
            cancel_queued(&old);
        }
        self.calculation(cancel)
    }

    pub(super) fn manual(&mut self, cancel: &Arc<AtomicBool>) -> BookJob {
        self.manual = Some(cancel.clone());
        self.calculation(cancel)
    }
}

impl Drop for BookSchedule {
    fn drop(&mut self) {
        self.retire(CALC.get());
    }
}

impl BookSchedule {
    fn retire(&mut self, pool: Option<&WorkerPool>) {
        self.open_cancel.store(true, Ordering::Relaxed);
        for flag in [&self.graph, &self.silent, &self.manual]
            .into_iter()
            .flatten()
        {
            flag.store(true, Ordering::Relaxed);
        }
        // Only speculative work belongs to this queue. Never withdraw a committed save.
        if Arc::strong_count(&self.parked) > 1
            && let Some(pool) = pool
        {
            pool.withdraw(|job| Arc::ptr_eq(&self.parked, &job.parked));
        }
    }
}

pub(crate) fn cancel_queued(flag: &Arc<AtomicBool>) {
    flag.store(true, Ordering::Relaxed);
    if Arc::strong_count(flag) > 1
        && let Some(pool) = CALC.get()
    {
        pool.withdraw(|job| job.cancel.as_ref().is_some_and(|c| Arc::ptr_eq(c, flag)));
    }
}

pub(crate) struct BookJob {
    parked: Arc<AtomicBool>,
    opening: bool,
    cancel: Option<Arc<AtomicBool>>,
}

struct Entry {
    book: Option<BookJob>,
    run: Job,
}

#[derive(Default)]
struct WorkerPoolState {
    queue: VecDeque<Entry>,
    foreground_streak: u8,
    restricted_running: usize,
    spawned: usize,
    idle: usize,
}

impl WorkerPoolState {
    // FIFO within each live priority. Give a waiting parked book every fourth eligible turn.
    // Reserve capacity for interactive calculations even during a burst of slow file opens.
    fn next_job(&mut self, workers: usize) -> Option<(Entry, bool)> {
        let mut active = None;
        let mut background = None;
        let mut parked_waiting = false;
        for (index, entry) in self.queue.iter().enumerate() {
            let parked = entry
                .book
                .as_ref()
                .is_some_and(|b| b.parked.load(Ordering::Relaxed));
            parked_waiting |= parked;
            let restricted = parked || entry.book.as_ref().is_some_and(|b| b.opening);
            if restricted && self.restricted_running >= workers.saturating_sub(1).max(1) {
                continue;
            }
            let next = if parked { &mut background } else { &mut active };
            next.get_or_insert((index, restricted));
            if active.is_some() && background.is_some() {
                break;
            }
            if entry.book.is_none() {
                break;
            } // independent save and maintenance FIFOs
        }
        let (index, restricted) = match (active, background) {
            (Some(a), Some(_)) if self.foreground_streak < 3 => {
                self.foreground_streak += 1;
                a
            }
            (a, b) => {
                // Another worker finding no eligible work must not reset the fairness counter.
                if b.is_some() || !parked_waiting {
                    self.foreground_streak = 0;
                }
                b.or(a)?
            }
        };
        self.restricted_running += usize::from(restricted);
        Some((self.queue.remove(index).unwrap(), restricted))
    }
}

#[derive(Default)]
struct Activity {
    queued: AtomicUsize,
    running: AtomicUsize,
    finished: AtomicUsize,
    withdrawn: AtomicUsize,
}

#[derive(Default)]
pub(crate) struct Workload {
    pub queued: usize,
    pub running: usize,
    pub finished: usize,
    pub withdrawn: usize,
    pub snapshots: usize,
    pub disposed: usize,
}

static LIVE_SNAPSHOTS: AtomicUsize = AtomicUsize::new(0);

// Diagnostic readings may straddle a dispatch. Never block a slow frame on the queue.
pub(crate) fn workload() -> Workload {
    let activity = CALC.get().map(|pool| &pool.activity);
    Workload {
        queued: activity.map_or(0, |a| a.queued.load(Ordering::Relaxed)),
        running: activity.map_or(0, |a| a.running.load(Ordering::Relaxed)),
        finished: activity.map_or(0, |a| a.finished.load(Ordering::Relaxed)),
        withdrawn: activity.map_or(0, |a| a.withdrawn.load(Ordering::Relaxed)),
        snapshots: LIVE_SNAPSHOTS.load(Ordering::Relaxed),
        disposed: super::DISPOSED.load(Ordering::Relaxed),
    }
}

pub(crate) struct WorkerPool {
    activity: Arc<Activity>,
    name: &'static str,
    max_workers: usize,
    stack_size: usize,
    below_normal: bool,
    state: Arc<Mutex<WorkerPoolState>>,
    ready: Arc<Condvar>,
}

impl WorkerPool {
    pub(super) fn new(
        name: &'static str,
        max_workers: usize,
        stack_size: usize,
        below_normal: bool,
    ) -> Self {
        Self {
            name,
            max_workers,
            stack_size,
            below_normal,
            activity: Arc::default(),
            state: Arc::default(),
            ready: Arc::default(),
        }
    }

    pub(crate) fn submit(&self, job: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
        self.enqueue(Entry {
            book: None,
            run: Box::new(job),
        })
    }

    pub(crate) fn submit_for_book(
        &self,
        book: BookJob,
        job: impl FnOnce() + Send + 'static,
    ) -> std::io::Result<()> {
        self.enqueue(Entry {
            book: Some(book),
            run: Box::new(job),
        })
    }

    fn withdraw(&self, matches: impl Fn(&BookJob) -> bool) {
        let mut removed = Vec::new();
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let mut i = 0;
            while i < state.queue.len() {
                if state.queue[i].book.as_ref().is_some_and(&matches) {
                    removed.push(state.queue.remove(i).unwrap());
                } else {
                    i += 1;
                }
            }
            self.activity
                .queued
                .store(state.queue.len(), Ordering::Relaxed);
        }
        if !removed.is_empty() {
            self.activity
                .withdrawn
                .fetch_add(removed.len(), Ordering::Relaxed);
            dispose_large_value(removed);
        }
    }

    fn enqueue(&self, entry: Entry) -> std::io::Result<()> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        // Publish only after the first worker is available. A failed spawn must not pop
        // a different caller's job or leave the only queued sender disconnected silently.
        if state.queue.len() >= state.idle && state.spawned < self.max_workers {
            let activity = self.activity.clone();
            let idx = state.spawned;
            let (lock, ready) = (self.state.clone(), self.ready.clone());
            let (limit, below_normal) = (self.max_workers, self.below_normal);
            let mut builder = std::thread::Builder::new().name(format!("{}-{idx}", self.name));
            if self.stack_size > 0 {
                builder = builder.stack_size(self.stack_size);
            }
            let worker = builder.spawn(move || {
                if below_normal {
                    set_background_thread_priority();
                }
                loop {
                    let (entry, restricted) = {
                        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
                        loop {
                            if let Some(job) = state.next_job(limit) {
                                activity.queued.store(state.queue.len(), Ordering::Relaxed);
                                activity.running.fetch_add(1, Ordering::Relaxed);
                                break job;
                            }
                            state.idle += 1;
                            state = ready.wait(state).unwrap_or_else(|e| e.into_inner());
                            state.idle -= 1;
                        }
                    };
                    {
                        let _collect = CollectHeapOnDrop;
                        let _job = sheetcore::parallel_budget::workbook_job();
                        #[cfg(panic = "unwind")]
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(entry.run));
                        #[cfg(not(panic = "unwind"))]
                        (entry.run)();
                    }
                    activity.running.fetch_sub(1, Ordering::Relaxed);
                    activity.finished.fetch_add(1, Ordering::Relaxed);
                    if restricted {
                        lock.lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .restricted_running -= 1;
                        ready.notify_one();
                    }
                }
            });
            match worker {
                Ok(_) => state.spawned += 1,
                Err(err) if state.spawned == 0 => return Err(err),
                Err(_) => {} // Existing workers will drain this job.
            }
        }
        state.queue.push_back(entry);
        self.activity
            .queued
            .store(state.queue.len(), Ordering::Relaxed);
        self.ready.notify_one();
        Ok(())
    }
}

static CALC: OnceLock<WorkerPool> = OnceLock::new();

fn processors() -> usize {
    std::thread::available_parallelism().map_or(4, usize::from)
}

pub(crate) fn calc_worker_pool() -> &'static WorkerPool {
    CALC.get_or_init(|| {
        WorkerPool::new(
            "workbook-calculation",
            processors().saturating_sub(1).clamp(2, 4),
            16 * 1024 * 1024,
            false,
        )
    })
}

/// Keep manual saves and close requests runnable even on a two-core machine.
/// The UI admits one large automatic snapshot per window before submitting here.
pub(crate) fn large_autosave_pool() -> &'static WorkerPool {
    static POOL: OnceLock<WorkerPool> = OnceLock::new();
    POOL.get_or_init(|| WorkerPool::new("cellan-autosave", 1, 8 * 1024 * 1024, true))
}

pub(crate) fn save_worker_pool() -> &'static WorkerPool {
    static POOL: OnceLock<WorkerPool> = OnceLock::new();
    // A busy open/parser must never take the last slot for a save or close.
    POOL.get_or_init(|| {
        WorkerPool::new(
            "cellan-save",
            if processors() >= 6 { 2 } else { 1 },
            8 * 1024 * 1024,
            false,
        )
    })
}

pub(crate) fn bg_calc_worker_pool() -> &'static WorkerPool {
    static POOL: OnceLock<WorkerPool> = OnceLock::new();
    POOL.get_or_init(|| WorkerPool::new("cellan-bg-calc", 1, 16 * 1024 * 1024, true))
}

/// Acquire before cloning, never block the frame on a worker. Leave a slot for visible edits.
/// This limits queued + running silent snapshots, independently of the number of open tabs.
pub(super) struct SnapshotPermit<'a>(&'a AtomicUsize);

impl SnapshotPermit<'static> {
    pub(super) fn acquire(parked: bool) -> Option<Self> {
        SnapshotPermit::reserve(&LIVE_SNAPSHOTS, calc_worker_pool().max_workers * 2, parked)
    }
}

impl<'a> SnapshotPermit<'a> {
    fn reserve(live: &'a AtomicUsize, capacity: usize, parked: bool) -> Option<Self> {
        let limit = capacity - usize::from(parked);
        live.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
            (n < limit).then_some(n + 1)
        })
        .ok()
        .map(|_| Self(live))
    }
}

impl Drop for SnapshotPermit<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
pub(super) fn test_priority_order(sequence: &[usize], tx: std::sync::mpsc::Sender<usize>) {
    let mut state = WorkerPoolState::default();
    let books: Vec<_> = sequence
        .iter()
        .map(|&n| {
            let book = BookSchedule::default();
            book.set_parked(n >= 10);
            let channel = tx.clone();
            state.queue.push_back(Entry {
                book: Some(book.calculation(&Arc::default())),
                run: Box::new(move || channel.send(n).unwrap()),
            });
            book
        })
        .collect();
    while let Some((entry, restricted)) = state.next_job(2) {
        (entry.run)();
        state.restricted_running -= usize::from(restricted);
    }
    drop(books);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_env::TestEnv;
    use std::sync::mpsc;
    use std::time::Duration;

    fn entry(book: BookJob, id: usize, tx: &mpsc::Sender<usize>) -> Entry {
        let tx = tx.clone();
        Entry {
            book: Some(book),
            run: Box::new(move || tx.send(id).unwrap()),
        }
    }

    #[test]
    fn queued_priority_follows_visibility_and_preserves_order() {
        let _env = TestEnv::new("scheduler-priority");
        let (tx, rx) = mpsc::channel();
        let old = BookSchedule::default();
        let new = BookSchedule::default();
        new.set_parked(true);
        let mut state = WorkerPoolState::default();
        for (n, book) in [(1, &old), (2, &new), (3, &new)] {
            state.queue.push_back(entry(book.open(), n, &tx));
        }
        old.set_parked(true);
        new.set_parked(false);
        for _ in 0..3 {
            let (e, restricted) = state.next_job(2).unwrap();
            (e.run)();
            state.restricted_running -= usize::from(restricted);
        }
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [2, 3, 1]);
        assert!(state.queue.is_empty());
    }

    #[test]
    fn reserved_worker_polling_cannot_reset_parked_fairness() {
        let _env = TestEnv::new("scheduler-starvation");
        let (tx, rx) = mpsc::channel();
        let hidden = BookSchedule::default();
        hidden.set_parked(true);
        let visible = BookSchedule::default();
        let mut state = WorkerPoolState::default();
        state.queue.push_back(entry(hidden.open(), 0, &tx));
        for id in 1..=5 {
            state.queue.push_back(entry(visible.open(), id, &tx));
        }
        for _ in 0..4 {
            let (e, restricted) = state.next_job(2).unwrap();
            assert!(restricted);
            (e.run)();
            assert!(state.next_job(2).is_none());
            state
                .queue
                .push_back(entry(visible.calculation(&Arc::default()), 9, &tx));
            let (interactive, restricted) = state.next_job(2).unwrap();
            assert!(!restricted);
            (interactive.run)();
            state.restricted_running -= 1;
        }
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [1, 9, 2, 9, 3, 9, 0, 9]);
    }

    #[test]
    fn blocked_open_leaves_interactive_worker_and_drains_queue() {
        let _env = TestEnv::new("scheduler-blocked-open");
        let pool = WorkerPool::new("test-open", 2, 0, false);
        let book = BookSchedule::default();
        let (tx, rx) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let start = tx.clone();
        let timeout = Duration::from_secs(5);
        pool.submit_for_book(book.open(), move || {
            start.send(1).unwrap();
            let _ = wait.recv_timeout(timeout);
        })
        .unwrap();
        assert_eq!(rx.recv_timeout(timeout).unwrap(), 1);
        let other = tx.clone();
        pool.submit_for_book(book.open(), move || other.send(2).unwrap())
            .unwrap();
        pool.submit_for_book(book.calculation(&Arc::default()), move || {
            tx.send(3).unwrap()
        })
        .unwrap();
        assert_eq!(rx.recv_timeout(timeout).unwrap(), 3);
        release.send(()).unwrap();
        assert_eq!(rx.recv_timeout(timeout).unwrap(), 2);
    }

    #[test]
    fn snapshot_pressure_reserves_visible_capacity_and_releases_on_drop() {
        let _env = TestEnv::new("scheduler-snapshot");
        let live = AtomicUsize::new(0);
        for _ in 0..100 {
            let hidden: Vec<_> = (0..10)
                .filter_map(|_| SnapshotPermit::reserve(&live, 4, true))
                .collect();
            assert_eq!(hidden.len(), 3);
            let active = SnapshotPermit::reserve(&live, 4, false).unwrap();
            assert!(SnapshotPermit::reserve(&live, 4, false).is_none());
            drop(hidden);
            assert!(SnapshotPermit::reserve(&live, 4, true).is_some());
            drop(active);
            assert_eq!(live.load(Ordering::Relaxed), 0);
        }
    }

    #[test]
    fn retiring_document_cancels_only_its_own_work_and_withdraws_snapshots() {
        let _env = TestEnv::new("scheduler-retire");
        let mut old = BookSchedule::default();
        let mut new = BookSchedule::default();
        let (tx, rx) = mpsc::channel::<()>();
        let graph = Arc::default();
        let silent = Arc::default();
        let manual = Arc::default();
        let live = Arc::default();
        old.graph(&graph);
        old.manual(&manual);
        let old_job = old.silent(&silent);
        let new_job = new.silent(&live);
        // Add unstarted tasks under the queue mutex without starting a worker.
        let pool = WorkerPool::new("test-retire", 2, 0, false);
        let mut state = pool.state.lock().unwrap();
        state.queue.push_back(Entry {
            book: Some(old_job),
            run: Box::new(move || drop(tx)),
        });
        state.queue.push_back(Entry {
            book: Some(new_job),
            run: Box::new(|| {}),
        });
        drop(state);
        old.retire(Some(&pool));
        assert_eq!(pool.activity.withdrawn.load(Ordering::Relaxed), 1);
        assert_eq!(pool.activity.queued.load(Ordering::Relaxed), 1);
        let mut state = pool.state.lock().unwrap();
        assert_eq!(state.queue.len(), 1);
        let survivor = state.next_job(2).unwrap().0;
        drop(state);
        assert!(Arc::ptr_eq(
            &new.parked,
            &survivor.book.as_ref().unwrap().parked
        ));
        assert!(!live.load(Ordering::Relaxed));
        assert!(
            [graph, silent, manual]
                .iter()
                .all(|flag| flag.load(Ordering::Relaxed))
        );
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(5)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        ));
        drop(new);
    }
}
