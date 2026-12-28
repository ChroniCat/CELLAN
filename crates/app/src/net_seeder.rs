//! Bounded-concurrent P2P self-update seeder and non-blocking host slice relay.
//!
//! Responsibilities:
//! - [`UpdateSeederQueue`]: serves up to [`MAX_CONCURRENT_SEED_WORKERS`] concurrent
//!   P2P update pulls with version validation, per-target (`to_site`) concurrency/queue
//!   caps, explicit cancellation and `req_id` preemption, end-to-end credit-window flow
//!   control, per-slice stall timeouts, overall job deadlines, non-droppable cancel
//!   sentinel delivery, and panic-safe RAII worker/target cleanup.
//! - [`UpdateRelayQueue`]: relays guest-to-guest `UpdateSlice` payloads on the host
//!   without ever blocking the seeding guest's TCP read thread. Routes are isolated by
//!   `(from_site, to_site)` to prevent cross-peer sabotage; healthy routes use a zero-hop
//!   direct fast path; backpressured routes buffer in a bounded per-route FIFO drained
//!   with short-poll cooperative round-robin so stalled targets never starve healthy
//!   targets. Aborted routes block skipped-offset slices until explicitly reset and invoke
//!   an abort callback to notify both receiver and seeder.

use std::collections::{HashMap, VecDeque};
use std::io::Read;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use sheetcore::sync::{Msg, UpdateSliceMode, encode_update_slice_for_request};
use sheetcore::wire::{PreparedPayload, b64_encode, prepare_compact_payload, prepare_payload};

use crate::recalc_sched::CollectThreadHeapGuard;
use crate::update::{
    SignedManifest, VERSION, inspect_signed_exe_trailer_file, is_valid_version_str,
    local_signed_bundle, verify_manifest_sig,
};

pub(crate) const UPDATE_SLICE_RAW_BYTES: usize = 192 * 1024;
/// Default end-to-end credit window advertised by updated receivers (10 slices = 1.92 MiB),
/// comfortably below `LOW_PRIO_UPDATE_CAP (8) + RELAY_QUEUE_CAP (16)` so speed mismatches
/// across the host relay never overflow and drop slices.
pub(crate) const UPDATE_FLOW_WINDOW_BYTES: u64 = 10 * UPDATE_SLICE_RAW_BYTES as u64;
/// Receiver emits `Msg::UpdateCredit` every 4 slices (768 KiB) written to disk.
pub(crate) const UPDATE_FLOW_CREDIT_STEP_BYTES: u64 = 4 * UPDATE_SLICE_RAW_BYTES as u64;
pub(crate) const MAX_PENDING_SEED_JOBS: usize = 16;
pub(crate) const MAX_CONCURRENT_SEED_WORKERS: usize = 4;
pub(crate) const DEFAULT_SEED_STALL_TIMEOUT: Duration = Duration::from_secs(15);
pub(crate) const DEFAULT_SEED_JOB_DEADLINE: Duration = Duration::from_secs(300);
pub(crate) const RELAY_QUEUE_CAP: usize = 16;
pub(crate) const MAX_RELAY_WORKERS: usize = 4;

const MAX_SEED_EXE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_FLOW_WINDOW_BYTES: u64 = 32 * 1024 * 1024;
const SEED_WORKER_IDLE_TTL: Duration = Duration::from_millis(100);
const SEED_SEND_POLL_STEP: Duration = Duration::from_millis(250);
const DEFAULT_RELAY_IDLE_TTL: Duration = Duration::from_secs(5);
const DEFAULT_RELAY_POLL_STEP: Duration = Duration::from_millis(50);

/// Outcome of a bounded-wait P2P update slice send.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SendSliceOutcome {
    Sent,
    Stalled,
    Closed,
}

/// Outcome of a strictly non-blocking P2P update slice send attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TrySendSliceOutcome {
    Sent,
    Full,
    Closed,
}

/// Outcome returned by [`UpdateRelayQueue::try_relay`] / [`UpdateRelayQueue::try_relay_with`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RelayOutcome {
    SentDirect,
    Queued,
    DroppedSlowTarget,
    Closed,
    Stopped,
}

/// Configuration for [`UpdateSeederQueue`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SeederConfig {
    pub max_concurrent_workers: usize,
    pub stall_timeout: Duration,
    pub job_deadline: Duration,
}

impl Default for SeederConfig {
    fn default() -> Self {
        Self {
            max_concurrent_workers: MAX_CONCURRENT_SEED_WORKERS,
            stall_timeout: DEFAULT_SEED_STALL_TIMEOUT,
            job_deadline: DEFAULT_SEED_JOB_DEADLINE,
        }
    }
}

/// Configuration for [`UpdateRelayQueue`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RelayConfig {
    pub max_workers: usize,
    pub queue_cap: usize,
    pub stall_timeout: Duration,
    pub idle_ttl: Duration,
    pub poll_step: Duration,
}

impl Default for RelayConfig {
    fn default() -> Self {
        Self {
            max_workers: MAX_RELAY_WORKERS,
            queue_cap: RELAY_QUEUE_CAP,
            stall_timeout: DEFAULT_SEED_STALL_TIMEOUT,
            idle_ttl: DEFAULT_RELAY_IDLE_TTL,
            poll_step: DEFAULT_RELAY_POLL_STEP,
        }
    }
}

pub(crate) type SharedUpdateSeed = Arc<Mutex<Option<(PathBuf, SignedManifest)>>>;

pub(crate) fn resolve_local_seed(
    override_seed: &SharedUpdateSeed,
) -> Option<(PathBuf, SignedManifest)> {
    if let Ok(g) = override_seed.lock()
        && let Some(pair) = g.clone()
    {
        return Some(pair);
    }
    local_signed_bundle()
}

/// Fast non-blocking check verifying that `req_version` matches the version this node can seed,
/// preventing bogus version spam from consuming pending queue slots (M8).
fn matches_expected_seed_version(override_seed: &SharedUpdateSeed, req_version: &str) -> bool {
    if !is_valid_version_str(req_version) {
        return false;
    }
    if let Ok(g) = override_seed.lock()
        && let Some((_, manifest)) = g.as_ref()
    {
        return manifest.version == req_version;
    }
    req_version == VERSION
}

pub(crate) fn make_update_slice_payload(
    from_site: u32,
    to_site: u32,
    version: &str,
    offset: u64,
    total: u64,
    chunk: &[u8],
    done: bool,
    compact_bin: bool,
    req_id: u64,
) -> Arc<PreparedPayload> {
    if compact_bin {
        let raw = encode_update_slice_for_request(
            from_site, to_site, version, offset, total, chunk, done, req_id,
        );
        prepare_compact_payload(raw, false)
    } else {
        let msg = Msg::UpdateSlice {
            from_site,
            to_site,
            version: version.to_string(),
            req_id,
            offset,
            total,
            data_b64: b64_encode(chunk),
            raw_data: Vec::new(),
            done,
        };
        let json = serde_json::to_string(&msg).unwrap_or_default();
        prepare_payload(&json, false)
    }
}

/// One queued P2P self-update seeding job for a single requesting peer.
pub(crate) struct UpdateSeedJob {
    pub my_site: u32,
    pub to_site: u32,
    pub req_version: String,
    /// Monotonic pull attempt identifier (`0` for legacy Gen 12 receivers).
    /// Non-zero `req_id` enables clean preemption of an older active/pending job for the same `to_site`.
    pub req_id: u64,
    pub slice_mode: UpdateSliceMode,
    /// End-to-end flow-control window advertised by the receiver (`0` for legacy receivers).
    pub window_bytes: u64,
    pub seed_override: SharedUpdateSeed,
    pub alive: Arc<AtomicBool>,
    pub use_compact_bin: Arc<AtomicBool>,
    pub send_slice: Box<dyn Fn(Arc<PreparedPayload>, Duration) -> SendSliceOutcome + Send + 'static>,
    /// Priority / cap-bypass delivery for abort cancel sentinels (`total == 0, done == true`).
    /// Must never drop a cancel sentinel solely because the low-priority update queue is full (M7).
    pub send_cancel: Box<dyn Fn(Arc<PreparedPayload>) -> bool + Send + 'static>,
}

struct SeedJobControlState {
    cancelled: bool,
    acked_offset: u64,
    window_bytes: u64,
}

struct SeedJobControl {
    state: Mutex<SeedJobControlState>,
    cvar: Condvar,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WindowWait {
    Ready,
    Cancelled,
    Stalled,
}

impl SeedJobControl {
    fn new(window_bytes: u64) -> Self {
        Self {
            state: Mutex::new(SeedJobControlState {
                cancelled: false,
                acked_offset: 0,
                window_bytes: window_bytes.min(MAX_FLOW_WINDOW_BYTES),
            }),
            cvar: Condvar::new(),
        }
    }

    fn cancel(&self) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.cancelled = true;
        self.cvar.notify_all();
    }

    fn is_cancelled(&self) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).cancelled
    }

    fn note_credit(&self, acked_offset: u64, window_bytes: u64) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if acked_offset > s.acked_offset {
            s.acked_offset = acked_offset;
        }
        if window_bytes > 0 {
            s.window_bytes = window_bytes.min(MAX_FLOW_WINDOW_BYTES);
        }
        self.cvar.notify_all();
    }

    fn wait_for_window(
        &self,
        next_offset: u64,
        max_wait: Duration,
        stopped: &AtomicBool,
        alive: &AtomicBool,
    ) -> WindowWait {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.cancelled || stopped.load(Ordering::Acquire) || !alive.load(Ordering::Acquire) {
            return WindowWait::Cancelled;
        }
        if s.window_bytes == 0 {
            return WindowWait::Ready;
        }
        let deadline = Instant::now() + max_wait;
        while next_offset >= s.acked_offset.saturating_add(s.window_bytes) {
            if s.cancelled || stopped.load(Ordering::Acquire) || !alive.load(Ordering::Acquire) {
                return WindowWait::Cancelled;
            }
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                return WindowWait::Stalled;
            };
            if rem.is_zero() {
                return WindowWait::Stalled;
            }
            let step = rem.min(Duration::from_millis(100));
            let (next_s, _) = self
                .cvar
                .wait_timeout(s, step)
                .unwrap_or_else(|e| e.into_inner());
            s = next_s;
        }
        if s.cancelled || stopped.load(Ordering::Acquire) || !alive.load(Ordering::Acquire) {
            WindowWait::Cancelled
        } else {
            WindowWait::Ready
        }
    }
}

struct ActiveSeedEntry {
    req_version: String,
    req_id: u64,
    ctrl: Arc<SeedJobControl>,
}

struct UpdateSeederInner {
    config: SeederConfig,
    queue: VecDeque<UpdateSeedJob>,
    active_jobs: HashMap<u32, ActiveSeedEntry>,
    active_workers: usize,
    idle_workers: usize,
    stopped: bool,
}

/// Bounded-concurrency P2P update seeder pool.
#[derive(Clone)]
pub(crate) struct UpdateSeederQueue {
    inner: Arc<(Mutex<UpdateSeederInner>, Condvar)>,
    stopped: Arc<AtomicBool>,
}

impl Default for UpdateSeederQueue {
    fn default() -> Self {
        Self::with_config(SeederConfig::default())
    }
}

impl UpdateSeederQueue {
    #[allow(dead_code)]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    #[allow(dead_code)]
    pub(crate) fn with_config(config: SeederConfig) -> Self {
        Self {
            inner: Arc::new((
                Mutex::new(UpdateSeederInner {
                    config,
                    queue: VecDeque::new(),
                    active_jobs: HashMap::new(),
                    active_workers: 0,
                    idle_workers: 0,
                    stopped: false,
                }),
                Condvar::new(),
            )),
            stopped: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Enqueues a seeding job if the queue is active, `req_version` matches the local seed,
    /// capacity allows, and per-`to_site` limits are satisfied.
    ///
    /// - Enforces at most 1 pending job per `to_site` (M8).
    /// - When `job.req_id != 0`, a newer `req_id` preempts/cancels an older active or pending
    ///   job for the same `to_site` and starts strictly after the old worker exits (H18).
    /// - Returns `true` when accepted, `false` when stopped, invalid version, deduplicated,
    ///   or rejected due to queue saturation. Never blocks the calling thread.
    pub(crate) fn enqueue(&self, job: UpdateSeedJob) -> bool {
        if !matches_expected_seed_version(&job.seed_override, &job.req_version) {
            return false;
        }
        let (lock, cvar) = &*self.inner;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        if g.stopped {
            return false;
        }

        // Per-`to_site` pending cap (M8) + replacement on newer `req_id` (H18).
        if let Some(pos) = g.queue.iter().position(|j| j.to_site == job.to_site) {
            let existing = &g.queue[pos];
            if job.req_id == 0
                || (existing.req_id == job.req_id && existing.req_version == job.req_version)
            {
                return false;
            }
            if let Some(active) = g.active_jobs.get(&job.to_site)
                && active.req_id != job.req_id
            {
                active.ctrl.cancel();
            }
            g.queue[pos] = job;
            cvar.notify_all();
            return true;
        }

        // Deduplicate or preempt an active job for the same `to_site`.
        if let Some(active) = g.active_jobs.get(&job.to_site) {
            if job.req_id == 0
                || (active.req_id == job.req_id && active.req_version == job.req_version)
            {
                return false;
            }
            active.ctrl.cancel();
        }

        if g.queue.len() >= MAX_PENDING_SEED_JOBS {
            let compact = job.use_compact_bin.load(Ordering::Acquire);
            let reject = make_update_slice_payload(
                job.my_site,
                job.to_site,
                &job.req_version,
                0,
                0,
                &[],
                true,
                compact,
                job.slice_mode.reply_id(job.req_id),
            );
            drop(g);
            // Strictly non-blocking best-effort busy reject so the caller never stalls.
            let _ = (job.send_cancel)(reject);
            return false;
        }

        let target_site = job.to_site;
        let target_req_id = job.req_id;
        g.queue.push_back(job);
        let max_workers = g.config.max_concurrent_workers.max(1);
        let runnable = g
            .queue
            .iter()
            .filter(|j| !g.active_jobs.contains_key(&j.to_site))
            .count();
        let need_spawn = (runnable > g.idle_workers && g.active_workers < max_workers)
            || g.active_workers == 0;
        if need_spawn {
            g.active_workers += 1;
            let runner = Arc::clone(&self.inner);
            let stopped = Arc::clone(&self.stopped);
            drop(g);
            let spawned = std::thread::Builder::new()
                .name("cellan-update-seeder".into())
                .spawn(move || {
                    let _heap_guard = CollectThreadHeapGuard;
                    run_seeder_worker(runner, stopped);
                });
            if spawned.is_err() {
                let mut g_err = lock.lock().unwrap_or_else(|e| e.into_inner());
                g_err.active_workers = g_err.active_workers.saturating_sub(1);
                if g_err.active_workers > 0 {
                    cvar.notify_all();
                    return true;
                }
                if let Some(pos) = g_err
                    .queue
                    .iter()
                    .rposition(|j| j.to_site == target_site && j.req_id == target_req_id)
                {
                    let _ = g_err.queue.remove(pos);
                }
                return false;
            }
        } else {
            cvar.notify_all();
        }
        true
    }

    /// Cancels any pending or active seed job for `to_site` (matching `req_id` when non-zero,
    /// or any job for `to_site` when `req_id == 0`). Does not emit a cancel sentinel.
    pub(crate) fn cancel_target(&self, to_site: u32, req_id: u64) -> bool {
        let (lock, cvar) = &*self.inner;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut cancelled = false;
        let before = g.queue.len();
        g.queue
            .retain(|j| !(j.to_site == to_site && (req_id == 0 || j.req_id == req_id)));
        if g.queue.len() != before {
            cancelled = true;
        }
        if let Some(active) = g.active_jobs.get(&to_site)
            && (req_id == 0 || active.req_id == req_id)
        {
            active.ctrl.cancel();
            cancelled = true;
        }
        if cancelled {
            cvar.notify_all();
        }
        cancelled
    }

    /// Advances end-to-end flow-control credit for an active seed job to `to_site`.
    pub(crate) fn note_credit(
        &self,
        to_site: u32,
        version: &str,
        req_id: u64,
        acked_offset: u64,
        window_bytes: u64,
    ) -> bool {
        let (lock, _) = &*self.inner;
        let g = lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(active) = g.active_jobs.get(&to_site)
            && active.req_version == version
            && (req_id == 0 || active.req_id == req_id)
        {
            active.ctrl.note_credit(acked_offset, window_bytes);
            return true;
        }
        false
    }

    /// Stops the seeder pool, cancels active jobs, clears all pending jobs, and wakes waiting workers.
    pub(crate) fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        let (lock, cvar) = &*self.inner;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        g.stopped = true;
        g.queue.clear();
        for active in g.active_jobs.values() {
            active.ctrl.cancel();
        }
        cvar.notify_all();
    }

    #[cfg(test)]
    pub(crate) fn active_worker_count(&self) -> usize {
        self.inner
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_workers
    }

    #[cfg(test)]
    pub(crate) fn pending_job_count(&self) -> usize {
        self.inner
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .queue
            .len()
    }

    #[cfg(test)]
    pub(crate) fn active_target_count(&self) -> usize {
        self.inner
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_jobs
            .len()
    }
}

struct SeederWorkerGuard {
    inner: Arc<(Mutex<UpdateSeederInner>, Condvar)>,
    released: bool,
}

impl Drop for SeederWorkerGuard {
    fn drop(&mut self) {
        if !self.released {
            let (lock, cvar) = &*self.inner;
            let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
            g.active_workers = g.active_workers.saturating_sub(1);
            cvar.notify_all();
        }
    }
}

struct ActiveTargetGuard {
    inner: Arc<(Mutex<UpdateSeederInner>, Condvar)>,
    to_site: Option<u32>,
}

impl Drop for ActiveTargetGuard {
    fn drop(&mut self) {
        if let Some(site) = self.to_site.take() {
            let (lock, cvar) = &*self.inner;
            let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
            g.active_jobs.remove(&site);
            cvar.notify_all();
        }
    }
}

fn run_seeder_worker(
    runner: Arc<(Mutex<UpdateSeederInner>, Condvar)>,
    stopped: Arc<AtomicBool>,
) {
    let mut worker_guard = SeederWorkerGuard {
        inner: Arc::clone(&runner),
        released: false,
    };
    let (lock, cvar) = &*runner;
    let mut buf = vec![0u8; UPDATE_SLICE_RAW_BYTES];
    loop {
        let (job, config, to_site, ctrl) = {
            let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
            let mut idle_deadline: Option<Instant> = None;
            loop {
                if g.stopped {
                    g.queue.clear();
                    g.active_workers = g.active_workers.saturating_sub(1);
                    worker_guard.released = true;
                    return;
                }
                // Pick the earliest queued job whose `to_site` is not currently active so a
                // preempting replacement job waits cleanly until the cancelled job exits.
                let next_pos = g
                    .queue
                    .iter()
                    .position(|j| !g.active_jobs.contains_key(&j.to_site));
                if let Some(pos) = next_pos
                    && let Some(j) = g.queue.remove(pos)
                {
                    let site = j.to_site;
                    let ctrl = Arc::new(SeedJobControl::new(j.window_bytes));
                    g.active_jobs.insert(
                        site,
                        ActiveSeedEntry {
                            req_version: j.req_version.clone(),
                            req_id: j.req_id,
                            ctrl: Arc::clone(&ctrl),
                        },
                    );
                    break (j, g.config, site, ctrl);
                }
                // If there is a queued job waiting for a preempted active job to finish and we
                // are the only non-active waiter, stay briefly without resetting idle TTL endlessly.
                let deadline =
                    *idle_deadline.get_or_insert_with(|| Instant::now() + SEED_WORKER_IDLE_TTL);
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    g.active_workers = g.active_workers.saturating_sub(1);
                    worker_guard.released = true;
                    return;
                };
                if rem.is_zero() {
                    g.active_workers = g.active_workers.saturating_sub(1);
                    worker_guard.released = true;
                    return;
                }
                g.idle_workers += 1;
                let (g2, wait_res) = cvar
                    .wait_timeout(g, rem)
                    .unwrap_or_else(|e| e.into_inner());
                g = g2;
                g.idle_workers = g.idle_workers.saturating_sub(1);
                if wait_res.timed_out()
                    && !g.stopped
                    && g.queue
                        .iter()
                        .all(|j| g.active_jobs.contains_key(&j.to_site))
                    && (g.queue.is_empty() || g.active_workers > 1)
                {
                    g.active_workers = g.active_workers.saturating_sub(1);
                    worker_guard.released = true;
                    return;
                }
            }
        };

        let _target_guard = ActiveTargetGuard {
            inner: Arc::clone(&runner),
            to_site: Some(to_site),
        };
        run_single_seed_job(job, &mut buf, config, &stopped, &ctrl);
    }
}

fn send_cancel_sentinel(job: &UpdateSeedJob, version: &str) {
    let compact = job.use_compact_bin.load(Ordering::Acquire);
    let cancel = make_update_slice_payload(
        job.my_site,
        job.to_site,
        version,
        0,
        0,
        &[],
        true,
        compact,
        job.slice_mode.reply_id(job.req_id),
    );
    let _ = (job.send_cancel)(cancel);
}

fn run_single_seed_job(
    job: UpdateSeedJob,
    buf: &mut [u8],
    config: SeederConfig,
    stopped: &AtomicBool,
    ctrl: &SeedJobControl,
) {
    if stopped.load(Ordering::Acquire)
        || !job.alive.load(Ordering::Acquire)
        || ctrl.is_cancelled()
    {
        return;
    }
    let Some((exe_path, manifest)) = resolve_local_seed(&job.seed_override) else {
        return;
    };
    if manifest.version != job.req_version || !verify_manifest_sig(&manifest) {
        return;
    }
    let Ok(mut f) = std::fs::File::open(&exe_path) else {
        return;
    };
    // Verify the exact opened file handle still matches the expected signed trailer (L6 guard
    // against serving v2 bytes under v1's manifest if `install_in_place` raced with open).
    let Some(file_manifest) = inspect_signed_exe_trailer_file(&mut f) else {
        return;
    };
    if file_manifest.version != manifest.version
        || file_manifest.size != manifest.size
        || !file_manifest.sha256.eq_ignore_ascii_case(&manifest.sha256)
    {
        return;
    }
    let Ok(md) = f.metadata() else {
        return;
    };
    let total = md.len();
    if total == 0 || total > MAX_SEED_EXE_BYTES {
        return;
    }

    let started = Instant::now();
    let job_deadline_at = started.checked_add(config.job_deadline);
    let mut offset = 0u64;

    while !stopped.load(Ordering::Acquire)
        && job.alive.load(Ordering::Acquire)
        && !ctrl.is_cancelled()
    {
        let remaining_job = match job_deadline_at {
            Some(dl) => match dl.checked_duration_since(Instant::now()) {
                Some(rem) if !rem.is_zero() => rem,
                _ => {
                    send_cancel_sentinel(&job, &manifest.version);
                    break;
                }
            },
            None => config.stall_timeout,
        };

        let window_wait = config.stall_timeout.min(remaining_job);
        match ctrl.wait_for_window(offset, window_wait, stopped, &job.alive) {
            WindowWait::Ready => {}
            WindowWait::Cancelled => break,
            WindowWait::Stalled => {
                if !stopped.load(Ordering::Acquire)
                    && job.alive.load(Ordering::Acquire)
                    && !ctrl.is_cancelled()
                {
                    send_cancel_sentinel(&job, &manifest.version);
                }
                break;
            }
        }

        let max_read = (total.saturating_sub(offset)).min(buf.len() as u64) as usize;
        if max_read == 0 {
            break;
        }
        let n = loop {
            match f.read(&mut buf[..max_read]) {
                Ok(n) => break n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    if offset > 0 && offset < total {
                        send_cancel_sentinel(&job, &manifest.version);
                    }
                    return;
                }
            }
        };
        if n == 0 {
            if offset > 0 && offset < total {
                send_cancel_sentinel(&job, &manifest.version);
            }
            break;
        }

        let next_off = offset + n as u64;
        let done = next_off >= total;
        let compact = job.use_compact_bin.load(Ordering::Acquire);
        let payload = make_update_slice_payload(
            job.my_site,
            job.to_site,
            &manifest.version,
            offset,
            total,
            &buf[..n],
            done,
            compact,
            job.slice_mode.reply_id(job.req_id),
        );
        let slice_timeout = config.stall_timeout.min(remaining_job);
        let slice_deadline = Instant::now() + slice_timeout;
        let outcome = loop {
            if stopped.load(Ordering::Acquire)
                || !job.alive.load(Ordering::Acquire)
                || ctrl.is_cancelled()
            {
                break SendSliceOutcome::Closed;
            }
            let Some(rem) = slice_deadline.checked_duration_since(Instant::now()) else {
                break SendSliceOutcome::Stalled;
            };
            if rem.is_zero() {
                break SendSliceOutcome::Stalled;
            }
            let step = rem.min(SEED_SEND_POLL_STEP);
            let t0 = Instant::now();
            match (job.send_slice)(Arc::clone(&payload), step) {
                SendSliceOutcome::Sent => break SendSliceOutcome::Sent,
                SendSliceOutcome::Closed => break SendSliceOutcome::Closed,
                SendSliceOutcome::Stalled => {
                    if Instant::now() >= slice_deadline {
                        break SendSliceOutcome::Stalled;
                    }
                    // Prevent busy spinning if a mock/non-blocking closure returns Stalled early.
                    if t0.elapsed() < Duration::from_millis(5) {
                        std::thread::sleep(
                            Duration::from_millis(5)
                                .min(slice_deadline.saturating_duration_since(Instant::now())),
                        );
                    }
                }
            }
        };
        match outcome {
            SendSliceOutcome::Sent => {
                offset = next_off;
                if done {
                    break;
                }
            }
            SendSliceOutcome::Stalled => {
                if !stopped.load(Ordering::Acquire)
                    && job.alive.load(Ordering::Acquire)
                    && !ctrl.is_cancelled()
                {
                    send_cancel_sentinel(&job, &manifest.version);
                }
                break;
            }
            SendSliceOutcome::Closed => {
                break;
            }
        }
    }
}

/// Callback invoked by background relay workers to deliver one queued slice with a bounded wait step.
pub(crate) type RelayBlockingSend =
    Arc<dyn Fn(Arc<PreparedPayload>, Duration) -> SendSliceOutcome + Send + Sync>;

/// Callback invoked when a background relay worker aborts a route due to stall timeout or peer close,
/// enabling the host to revoke the pull lease and notify both receiver and seeder (H17).
pub(crate) type RelayAbortCallback = Arc<dyn Fn() + Send + Sync>;

/// Relay route key isolating every `(from_site, to_site)` pair against cross-peer interference (H19).
pub(crate) type RelayRoute = (u32, u32);

struct TargetRelaySlot {
    generation: u64,
    queue: VecDeque<Arc<PreparedPayload>>,
    blocking_send: RelayBlockingSend,
    on_abort: Option<RelayAbortCallback>,
    in_flight: bool,
    scheduled: bool,
    discard_while_in_flight: bool,
    head_started: Option<Instant>,
    retry_after: Option<Instant>,
}

struct UpdateRelayInner {
    config: RelayConfig,
    targets: HashMap<RelayRoute, TargetRelaySlot>,
    /// Recently aborted routes blocked from passing skipped-offset slices until `clear_route` or expiry.
    aborted_routes: HashMap<RelayRoute, Instant>,
    ready_ring: VecDeque<RelayRoute>,
    active_workers: usize,
    idle_workers: usize,
    stopped: bool,
}

impl UpdateRelayInner {
    fn reap_expired_aborted(&mut self, now: Instant) {
        self.aborted_routes.retain(|_, until| *until > now);
    }

    fn abort_ttl(&self) -> Duration {
        self.config.stall_timeout.max(self.config.idle_ttl)
    }

    fn count_ready_now(&self, now: Instant) -> usize {
        self.ready_ring
            .iter()
            .filter(|route| {
                self.targets.get(route).is_some_and(|slot| {
                    !slot.in_flight
                        && !slot.discard_while_in_flight
                        && !slot.queue.is_empty()
                        && slot.retry_after.is_none_or(|t| now >= t)
                })
            })
            .count()
    }
}

/// Non-blocking host relay queue for guest-to-guest `UpdateSlice` forwarding.
///
/// Guarantees:
/// - The host TCP read thread never blocks waiting for a slow/stalled receiver peer.
/// - Slots are isolated by `(from_site, to_site)` so a third peer cannot flush another
///   seeder's in-flight queue to the same target (H19).
/// - Healthy routes with no backlog take a zero-hop direct path (`try_send`), with zero
///   queueing and zero worker thread spawns.
/// - Backpressured routes preserve strict per-route FIFO slice order while workers use
///   short-poll cooperative round-robin so stalled targets never starve healthy targets (H19).
/// - Aborted routes (either queue overflow or worker stall timeout) block skipped-offset
///   slices until reset via [`Self::clear_route`] and fire `on_abort` on worker stall/close (H17).
#[derive(Clone)]
pub(crate) struct UpdateRelayQueue {
    inner: Arc<(Mutex<UpdateRelayInner>, Condvar)>,
    stopped: Arc<AtomicBool>,
}

impl Default for UpdateRelayQueue {
    fn default() -> Self {
        Self::with_config(RelayConfig::default())
    }
}

impl UpdateRelayQueue {
    #[allow(dead_code)]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    #[allow(dead_code)]
    pub(crate) fn with_config(config: RelayConfig) -> Self {
        Self {
            inner: Arc::new((
                Mutex::new(UpdateRelayInner {
                    config,
                    targets: HashMap::new(),
                    aborted_routes: HashMap::new(),
                    ready_ring: VecDeque::new(),
                    active_workers: 0,
                    idle_workers: 0,
                    stopped: false,
                }),
                Condvar::new(),
            )),
            stopped: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Relays one update slice along `(from_site, to_site)` without ever blocking the caller.
    #[allow(dead_code)]
    pub(crate) fn try_relay(
        &self,
        from_site: u32,
        to_site: u32,
        payload: Arc<PreparedPayload>,
        try_send: impl FnOnce(&Arc<PreparedPayload>) -> TrySendSliceOutcome,
        blocking_send: RelayBlockingSend,
        on_abort: Option<RelayAbortCallback>,
    ) -> RelayOutcome {
        self.try_relay_with(
            from_site,
            to_site,
            payload,
            try_send,
            || blocking_send,
            || on_abort,
        )
    }

    /// Like [`Self::try_relay`], constructing `blocking_send` and `on_abort` lazily so the
    /// zero-hop fast path incurs zero heap allocation.
    pub(crate) fn try_relay_with(
        &self,
        from_site: u32,
        to_site: u32,
        payload: Arc<PreparedPayload>,
        try_send: impl FnOnce(&Arc<PreparedPayload>) -> TrySendSliceOutcome,
        make_blocking_send: impl FnOnce() -> RelayBlockingSend,
        make_on_abort: impl FnOnce() -> Option<RelayAbortCallback>,
    ) -> RelayOutcome {
        if self.stopped.load(Ordering::Acquire) {
            return RelayOutcome::Stopped;
        }
        let route: RelayRoute = (from_site, to_site);
        let (lock, cvar) = &*self.inner;
        let has_backlog = {
            let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
            if g.stopped {
                return RelayOutcome::Stopped;
            }
            let now = Instant::now();
            g.reap_expired_aborted(now);
            if g.aborted_routes.contains_key(&route) {
                return RelayOutcome::DroppedSlowTarget;
            }
            g.targets.contains_key(&route)
        };
        if !has_backlog {
            match try_send(&payload) {
                TrySendSliceOutcome::Sent => return RelayOutcome::SentDirect,
                TrySendSliceOutcome::Closed => return RelayOutcome::Closed,
                TrySendSliceOutcome::Full => {}
            }
        }

        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        let inner = &mut *g;
        if inner.stopped {
            return RelayOutcome::Stopped;
        }
        let now = Instant::now();
        inner.reap_expired_aborted(now);
        if inner.aborted_routes.contains_key(&route) {
            return RelayOutcome::DroppedSlowTarget;
        }
        let queue_cap = inner.config.queue_cap.max(1);
        let max_workers = inner.config.max_workers.max(1);
        let abort_until = now + inner.abort_ttl();

        match inner.targets.entry(route) {
            std::collections::hash_map::Entry::Occupied(mut occ) => {
                let slot = occ.get_mut();
                if slot.discard_while_in_flight || slot.queue.len() >= queue_cap {
                    slot.queue.clear();
                    slot.head_started = None;
                    slot.retry_after = None;
                    if slot.in_flight {
                        slot.discard_while_in_flight = true;
                    } else {
                        occ.remove();
                    }
                    inner.aborted_routes.insert(route, abort_until);
                    return RelayOutcome::DroppedSlowTarget;
                }
                slot.blocking_send = make_blocking_send();
                slot.on_abort = make_on_abort();
                slot.queue.push_back(payload);
                if !slot.in_flight && !slot.scheduled {
                    slot.scheduled = true;
                    inner.ready_ring.push_back(route);
                }
            }
            std::collections::hash_map::Entry::Vacant(vac) => {
                let mut queue = VecDeque::with_capacity(queue_cap.min(8));
                queue.push_back(payload);
                vac.insert(TargetRelaySlot {
                    generation: 0,
                    queue,
                    blocking_send: make_blocking_send(),
                    on_abort: make_on_abort(),
                    in_flight: false,
                    scheduled: true,
                    discard_while_in_flight: false,
                    head_started: None,
                    retry_after: None,
                });
                inner.ready_ring.push_back(route);
            }
        }

        let ready_now = inner.count_ready_now(now);
        let need_spawn = (ready_now > inner.idle_workers && inner.active_workers < max_workers)
            || inner.active_workers == 0;
        if need_spawn {
            inner.active_workers += 1;
            let runner = Arc::clone(&self.inner);
            let stopped = Arc::clone(&self.stopped);
            drop(g);
            let spawned = std::thread::Builder::new()
                .name("cellan-update-relay".into())
                .spawn(move || {
                    let _heap_guard = CollectThreadHeapGuard;
                    run_relay_worker(runner, stopped);
                });
            if spawned.is_err() {
                let mut g_err = lock.lock().unwrap_or_else(|e| e.into_inner());
                g_err.active_workers = g_err.active_workers.saturating_sub(1);
                if g_err.active_workers > 0 {
                    cvar.notify_one();
                } else {
                    if let std::collections::hash_map::Entry::Occupied(mut occ) =
                        g_err.targets.entry(route)
                    {
                        occ.get_mut().queue.clear();
                        if !occ.get().in_flight {
                            occ.remove();
                        }
                    }
                    return RelayOutcome::DroppedSlowTarget;
                }
            }
        } else {
            cvar.notify_one();
        }
        RelayOutcome::Queued
    }

    /// Resets one `(from_site, to_site)` route (clearing queued slices and any aborted tombstone).
    /// Call when a fresh `UpdatePull` lease starts or an explicit `UpdateCancel` arrives.
    pub(crate) fn clear_route(&self, from_site: u32, to_site: u32) {
        let route: RelayRoute = (from_site, to_site);
        let (lock, cvar) = &*self.inner;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        g.aborted_routes.remove(&route);
        let remove = if let Some(slot) = g.targets.get_mut(&route) {
            slot.queue.clear();
            slot.head_started = None;
            slot.retry_after = None;
            slot.on_abort = None;
            slot.discard_while_in_flight = false;
            if slot.in_flight {
                // Bump generation so the stale in-flight completion ignores its result and lets
                // any newly queued retry slices proceed immediately without aborting the retry.
                slot.generation = slot.generation.wrapping_add(1);
                false
            } else {
                true
            }
        } else {
            false
        };
        if remove {
            g.targets.remove(&route);
        }
        cvar.notify_all();
    }

    /// Drops any buffered relay slices and aborted tombstones destined for `to_site`.
    #[allow(dead_code)]
    pub(crate) fn clear_target(&self, to_site: u32) {
        self.clear_matching(|(_, dst)| dst == to_site);
    }

    /// Drops any buffered relay slices and aborted tombstones where `site` is either seeder or target.
    pub(crate) fn clear_peer(&self, site: u32) {
        self.clear_matching(|(src, dst)| src == site || dst == site);
    }

    fn clear_matching(&self, pred: impl Fn(RelayRoute) -> bool) {
        let (lock, cvar) = &*self.inner;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        g.aborted_routes.retain(|&route, _| !pred(route));
        let mut to_remove = Vec::new();
        for (&route, slot) in &mut g.targets {
            if !pred(route) {
                continue;
            }
            slot.queue.clear();
            slot.head_started = None;
            slot.retry_after = None;
            slot.on_abort = None;
            slot.discard_while_in_flight = false;
            if slot.in_flight {
                slot.generation = slot.generation.wrapping_add(1);
            } else {
                to_remove.push(route);
            }
        }
        for route in to_remove {
            g.targets.remove(&route);
        }
        cvar.notify_all();
    }

    /// Stops all relay workers, clears buffered slices, and wakes waiting threads.
    pub(crate) fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        let (lock, cvar) = &*self.inner;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        g.stopped = true;
        g.ready_ring.clear();
        g.targets.clear();
        g.aborted_routes.clear();
        cvar.notify_all();
    }

    #[cfg(test)]
    pub(crate) fn active_worker_count(&self) -> usize {
        self.inner
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_workers
    }

    #[cfg(test)]
    pub(crate) fn target_count(&self) -> usize {
        self.inner
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .targets
            .len()
    }
}

struct RelayWorkerGuard {
    inner: Arc<(Mutex<UpdateRelayInner>, Condvar)>,
    released: bool,
}

impl Drop for RelayWorkerGuard {
    fn drop(&mut self) {
        if !self.released {
            let (lock, cvar) = &*self.inner;
            let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
            g.active_workers = g.active_workers.saturating_sub(1);
            cvar.notify_all();
        }
    }
}

struct RelayInFlightGuard {
    inner: Arc<(Mutex<UpdateRelayInner>, Condvar)>,
    route: Option<RelayRoute>,
}

impl Drop for RelayInFlightGuard {
    fn drop(&mut self) {
        if let Some(route) = self.route.take() {
            let (lock, cvar) = &*self.inner;
            let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
            g.targets.remove(&route);
            cvar.notify_all();
        }
    }
}

fn run_relay_worker(
    runner: Arc<(Mutex<UpdateRelayInner>, Condvar)>,
    stopped: Arc<AtomicBool>,
) {
    let mut worker_guard = RelayWorkerGuard {
        inner: Arc::clone(&runner),
        released: false,
    };
    let (lock, cvar) = &*runner;
    loop {
        let (route, work_gen, payload, blocking_send, step_timeout, head_started) = {
            let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
            let mut idle_deadline: Option<Instant> = None;
            loop {
                if g.stopped {
                    g.ready_ring.clear();
                    g.targets.clear();
                    g.aborted_routes.clear();
                    g.active_workers = g.active_workers.saturating_sub(1);
                    worker_guard.released = true;
                    return;
                }
                let now = Instant::now();
                g.reap_expired_aborted(now);
                let stall_timeout = g.config.stall_timeout;
                let poll_step = g.config.poll_step.max(Duration::from_millis(1));
                let mut next_work = None;
                let mut earliest_retry: Option<Instant> = None;
                {
                    let inner = &mut *g;
                    let ring_len = inner.ready_ring.len();
                    for _ in 0..ring_len {
                        let Some(route) = inner.ready_ring.pop_front() else {
                            break;
                        };
                        let action = if let Some(slot) = inner.targets.get_mut(&route) {
                            if slot.in_flight {
                                slot.scheduled = false;
                                None
                            } else if slot.discard_while_in_flight {
                                slot.scheduled = false;
                                Some(Err(()))
                            } else if let Some(retry_at) = slot.retry_after
                                && now < retry_at
                            {
                                // Route is in short retry backoff: defer it behind ready healthy routes.
                                earliest_retry = Some(
                                    earliest_retry.map_or(retry_at, |cur| cur.min(retry_at)),
                                );
                                inner.ready_ring.push_back(route);
                                None
                            } else if let Some(payload) = slot.queue.pop_front() {
                                slot.scheduled = false;
                                slot.in_flight = true;
                                slot.retry_after = None;
                                let started = *slot.head_started.get_or_insert(now);
                                let elapsed = now.saturating_duration_since(started);
                                let rem = stall_timeout.saturating_sub(elapsed);
                                let step = rem.min(poll_step);
                                Some(Ok((
                                    route,
                                    slot.generation,
                                    payload,
                                    Arc::clone(&slot.blocking_send),
                                    step,
                                    started,
                                )))
                            } else {
                                slot.scheduled = false;
                                Some(Err(()))
                            }
                        } else {
                            None
                        };
                        match action {
                            Some(Ok(work)) => {
                                next_work = Some(work);
                                break;
                            }
                            Some(Err(())) => {
                                inner.targets.remove(&route);
                            }
                            None => {}
                        }
                    }
                }
                if let Some(work) = next_work {
                    break work;
                }
                if let Some(retry_at) = earliest_retry {
                    // Pending routes are waiting on short retry backoff; wait until earliest retry
                    // or a newly queued healthy route wakes us.
                    idle_deadline = None;
                    let wait = retry_at.saturating_duration_since(Instant::now());
                    if wait.is_zero() {
                        continue;
                    }
                    g.idle_workers += 1;
                    let (g2, _) = cvar
                        .wait_timeout(g, wait)
                        .unwrap_or_else(|e| e.into_inner());
                    g = g2;
                    g.idle_workers = g.idle_workers.saturating_sub(1);
                    continue;
                }

                let idle_ttl = g.config.idle_ttl;
                let deadline = *idle_deadline.get_or_insert_with(|| Instant::now() + idle_ttl);
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    g.active_workers = g.active_workers.saturating_sub(1);
                    worker_guard.released = true;
                    return;
                };
                if rem.is_zero() {
                    g.active_workers = g.active_workers.saturating_sub(1);
                    worker_guard.released = true;
                    return;
                }
                g.idle_workers += 1;
                let (g2, wait_res) = cvar
                    .wait_timeout(g, rem)
                    .unwrap_or_else(|e| e.into_inner());
                g = g2;
                g.idle_workers = g.idle_workers.saturating_sub(1);
                if wait_res.timed_out() && g.ready_ring.is_empty() && !g.stopped {
                    g.active_workers = g.active_workers.saturating_sub(1);
                    worker_guard.released = true;
                    return;
                }
            }
        };

        let mut flight_guard = RelayInFlightGuard {
            inner: Arc::clone(&runner),
            route: Some(route),
        };
        let outcome = if stopped.load(Ordering::Acquire) {
            SendSliceOutcome::Closed
        } else if step_timeout.is_zero() {
            SendSliceOutcome::Stalled
        } else {
            (blocking_send)(Arc::clone(&payload), step_timeout)
        };

        let abort_cb = {
            let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
            flight_guard.route = None;
            if g.stopped {
                g.ready_ring.clear();
                g.targets.clear();
                g.aborted_routes.clear();
                continue;
            }
            let now = Instant::now();
            let stall_timeout = g.config.stall_timeout;
            let poll_step = g.config.poll_step.max(Duration::from_millis(1));
            let abort_until = now + g.abort_ttl();
            let stale_gen = g
                .targets
                .get(&route)
                .is_some_and(|slot| slot.generation != work_gen);
            if stale_gen {
                let inner = &mut *g;
                let remove_target = if let Some(slot) = inner.targets.get_mut(&route) {
                    slot.in_flight = false;
                    if slot.queue.is_empty() {
                        true
                    } else {
                        if !slot.scheduled {
                            slot.scheduled = true;
                            inner.ready_ring.push_back(route);
                            cvar.notify_one();
                        }
                        false
                    }
                } else {
                    false
                };
                if remove_target {
                    inner.targets.remove(&route);
                }
                None
            } else {
                match outcome {
                    SendSliceOutcome::Sent => {
                        let inner = &mut *g;
                        let remove_target = if let Some(slot) = inner.targets.get_mut(&route) {
                            slot.in_flight = false;
                            slot.head_started = None;
                            slot.retry_after = None;
                            if slot.discard_while_in_flight || slot.queue.is_empty() {
                                true
                            } else {
                                if !slot.scheduled {
                                    slot.scheduled = true;
                                    inner.ready_ring.push_back(route);
                                    cvar.notify_one();
                                }
                                false
                            }
                        } else {
                            false
                        };
                        if remove_target {
                            inner.targets.remove(&route);
                        }
                        None
                    }
                    SendSliceOutcome::Stalled => {
                        let inner = &mut *g;
                        let timed_out = now.saturating_duration_since(head_started) >= stall_timeout;
                        let (remove_target, cb) = if let Some(slot) = inner.targets.get_mut(&route) {
                            slot.in_flight = false;
                            if slot.discard_while_in_flight {
                                (true, None)
                            } else if timed_out {
                                slot.queue.clear();
                                slot.head_started = None;
                                slot.retry_after = None;
                                inner.aborted_routes.insert(route, abort_until);
                                (true, slot.on_abort.take())
                            } else {
                                // Put head slice back to preserve strict per-route FIFO and cooperatively
                                // yield this worker to healthy routes before retrying.
                                slot.queue.push_front(payload);
                                let backoff = poll_step.min(Duration::from_millis(25));
                                slot.retry_after = Some(now + backoff);
                                if !slot.scheduled {
                                    slot.scheduled = true;
                                    inner.ready_ring.push_back(route);
                                }
                                cvar.notify_one();
                                (false, None)
                            }
                        } else {
                            (false, None)
                        };
                        if remove_target {
                            inner.targets.remove(&route);
                        }
                        cb
                    }
                    SendSliceOutcome::Closed => {
                        let inner = &mut *g;
                        let cb = inner.targets.remove(&route).and_then(|mut s| s.on_abort.take());
                        inner.aborted_routes.insert(route, abort_until);
                        cb
                    }
                }
            }
        };
        if let Some(cb) = abort_cb {
            cb();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn decode_slice(payload: &PreparedPayload) -> (u32, u32, String, u64, u64, Vec<u8>, bool) {
        let raw = payload.decode_compact_bytes().expect("compact payload");
        match sheetcore::sync::decode_msg_compact(&raw).expect("valid compact Msg") {
            Msg::UpdateSlice {
                from_site,
                to_site,
                version,
                offset,
                total,
                raw_data,
                done,
                ..
            } => (from_site, to_site, version, offset, total, raw_data, done),
            other => panic!("expected Msg::UpdateSlice, got {other:?}"),
        }
    }

    fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if pred() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        pred()
    }

    #[cfg(windows)]
    #[test]
    fn seeder_queue_concurrent_workers_and_stall_timeout_do_not_block_healthy_peers() {
        let env = crate::test_env::TestEnv::new("seeder-concurrent-stall-timeout");
        let kp = crate::update::cng::TestKeyPair::generate();
        env.sc("SC_UPDATE_PUBKEY", &kp.pubkey_hex);

        // ~420 KiB payload -> 3 slices of 192 KiB.
        let raw_exe: Vec<u8> = (0usize..(420 * 1024))
            .map(|i| ((i.wrapping_mul(37).wrapping_add(11)) & 0xFF) as u8)
            .collect();
        let (manifest, full_exe) =
            crate::update::make_test_signed_release(&kp, "99.7", &raw_exe, "concurrent seeder");
        let seed_exe = env.path("seed-997.exe");
        std::fs::write(&seed_exe, &full_exe).unwrap();
        let seed_override: SharedUpdateSeed = Arc::new(Mutex::new(Some((seed_exe, manifest))));
        let alive = Arc::new(AtomicBool::new(true));
        let compact = Arc::new(AtomicBool::new(true));

        let seeder = UpdateSeederQueue::with_config(SeederConfig {
            max_concurrent_workers: 4,
            stall_timeout: Duration::from_millis(180),
            job_deadline: Duration::from_secs(5),
        });

        // Two stalled peers occupy 2 of 4 worker slots until stall_timeout fires.
        let stalled_entered = Arc::new((Mutex::new(0usize), Condvar::new()));
        let stalled_cancels = Arc::new(AtomicUsize::new(0));
        for to_site in [2u32, 3u32] {
            let entered = Arc::clone(&stalled_entered);
            let cancels = Arc::clone(&stalled_cancels);
            assert!(seeder.enqueue(UpdateSeedJob {
                my_site: 1,
                slice_mode: UpdateSliceMode::Legacy,
                to_site,
                req_version: "99.7".into(),
                req_id: 0,
                window_bytes: 0,
                seed_override: Arc::clone(&seed_override),
                alive: Arc::clone(&alive),
                use_compact_bin: Arc::clone(&compact),
                send_slice: Box::new(move |_payload, timeout| {
                    let (m, cv) = &*entered;
                    {
                        let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
                        *g += 1;
                        cv.notify_all();
                    }
                    std::thread::sleep(timeout.min(Duration::from_millis(200)));
                    SendSliceOutcome::Stalled
                }),
                send_cancel: Box::new(move |payload| {
                    let (_, dst, _, _, total, _, done) = decode_slice(&payload);
                    assert_eq!(dst, to_site);
                    assert_eq!(total, 0);
                    assert!(done);
                    cancels.fetch_add(1, Ordering::AcqRel);
                    true
                }),
            }));
        }

        // Wait until BOTH stalled peers are actively blocked in workers 1 & 2.
        {
            let (m, cv) = &*stalled_entered;
            let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
            let deadline = Instant::now() + Duration::from_secs(5);
            while *g < 2 {
                let rem = deadline.saturating_duration_since(Instant::now());
                assert!(!rem.is_zero(), "both stalled peers must start concurrently");
                let (next, _) = cv.wait_timeout(g, rem).unwrap_or_else(|e| e.into_inner());
                g = next;
            }
        }

        // Now enqueue two healthy peers: they must complete via workers 3 & 4 without waiting
        // for the stalled peers' stall_timeout.
        let healthy_buffers: Vec<Arc<Mutex<(Vec<u8>, bool)>>> = (0..2)
            .map(|_| Arc::new(Mutex::new((Vec::new(), false))))
            .collect();
        let healthy_start = Instant::now();
        for (idx, to_site) in [4u32, 5u32].into_iter().enumerate() {
            let sink = Arc::clone(&healthy_buffers[idx]);
            assert!(seeder.enqueue(UpdateSeedJob {
                my_site: 1,
                slice_mode: UpdateSliceMode::Legacy,
                to_site,
                req_version: "99.7".into(),
                req_id: 0,
                window_bytes: 0,
                seed_override: Arc::clone(&seed_override),
                alive: Arc::clone(&alive),
                use_compact_bin: Arc::clone(&compact),
                send_slice: Box::new(move |payload, _timeout| {
                    let (_, dst, ver, offset, total, bytes, done) = decode_slice(&payload);
                    assert_eq!(dst, to_site);
                    assert_eq!(ver, "99.7");
                    let mut g = sink.lock().unwrap_or_else(|e| e.into_inner());
                    assert_eq!(offset, g.0.len() as u64, "slices must arrive contiguously");
                    g.0.extend_from_slice(&bytes);
                    if done {
                        assert_eq!(g.0.len() as u64, total);
                        g.1 = true;
                    }
                    SendSliceOutcome::Sent
                }),
                send_cancel: Box::new(|_| true),
            }));
        }

        assert!(
            wait_until(Duration::from_secs(5), || {
                healthy_buffers.iter().all(|b| b.lock().unwrap().1)
            }),
            "healthy peers must complete while stalled peers occupy other workers"
        );
        let healthy_elapsed = healthy_start.elapsed();
        assert!(
            healthy_elapsed < Duration::from_secs(2),
            "healthy peers took too long ({healthy_elapsed:?})"
        );
        for buf in &healthy_buffers {
            let g = buf.lock().unwrap();
            assert_eq!(g.0, full_exe);
        }

        // Both stalled peers must time out, emit cancel sentinels, and release active targets/workers.
        assert!(
            wait_until(Duration::from_secs(5), || {
                stalled_cancels.load(Ordering::Acquire) == 2
                    && seeder.active_target_count() == 0
                    && seeder.active_worker_count() == 0
            }),
            "stalled peers must emit cancel sentinels and release worker/target slots"
        );
        seeder.stop();

        // Phase 2: overall job_deadline aborts a chronically slow transfer and emits cancel sentinel.
        let dl_seeder = UpdateSeederQueue::with_config(SeederConfig {
            max_concurrent_workers: 2,
            stall_timeout: Duration::from_secs(5),
            job_deadline: Duration::from_millis(80),
        });
        let dl_slices = Arc::new(AtomicUsize::new(0));
        let dl_cancel = Arc::new(AtomicBool::new(false));
        let dl_slices_cb = Arc::clone(&dl_slices);
        let dl_cancel_cb = Arc::clone(&dl_cancel);
        assert!(dl_seeder.enqueue(UpdateSeedJob {
            my_site: 1,
            slice_mode: UpdateSliceMode::Legacy,
            to_site: 9,
            req_version: "99.7".into(),
            req_id: 0,
            window_bytes: 0,
            seed_override: Arc::clone(&seed_override),
            alive: Arc::clone(&alive),
            use_compact_bin: Arc::clone(&compact),
            send_slice: Box::new(move |_payload, _timeout| {
                dl_slices_cb.fetch_add(1, Ordering::AcqRel);
                std::thread::sleep(Duration::from_millis(55));
                SendSliceOutcome::Sent
            }),
            send_cancel: Box::new(move |payload| {
                let (_, _, _, _, total, _, done) = decode_slice(&payload);
                assert!(total == 0 && done);
                dl_cancel_cb.store(true, Ordering::Release);
                true
            }),
        }));

        assert!(
            wait_until(Duration::from_secs(5), || {
                dl_cancel.load(Ordering::Acquire) && dl_seeder.active_target_count() == 0
            }),
            "job exceeding job_deadline must emit cancel sentinel and release active target"
        );
        assert!(
            dl_slices.load(Ordering::Acquire) < 3,
            "job_deadline must abort transfer before completing all 3 slices"
        );
        dl_seeder.stop();
    }

    #[cfg(windows)]
    #[test]
    fn seeder_queue_dedups_active_and_pending_jobs_and_stops_cleanly() {
        let env = crate::test_env::TestEnv::new("seeder-dedup-and-stop");
        let kp = crate::update::cng::TestKeyPair::generate();
        env.sc("SC_UPDATE_PUBKEY", &kp.pubkey_hex);

        let raw_exe = vec![0x5Au8; 64 * 1024];
        let (manifest, full_exe) =
            crate::update::make_test_signed_release(&kp, "99.8", &raw_exe, "dedup test");
        let seed_exe = env.path("seed-998.exe");
        std::fs::write(&seed_exe, &full_exe).unwrap();
        let seed_override: SharedUpdateSeed = Arc::new(Mutex::new(Some((seed_exe, manifest))));
        let alive = Arc::new(AtomicBool::new(true));
        let compact = Arc::new(AtomicBool::new(true));

        let seeder = UpdateSeederQueue::with_config(SeederConfig {
            max_concurrent_workers: 1,
            stall_timeout: Duration::from_secs(5),
            job_deadline: Duration::from_secs(10),
        });

        let gate = Arc::new((Mutex::new((false, false)), Condvar::new()));
        let gate_cb = Arc::clone(&gate);
        assert!(seeder.enqueue(UpdateSeedJob {
            my_site: 1,
            slice_mode: UpdateSliceMode::Legacy,
            to_site: 2,
            req_version: "99.8".into(),
            req_id: 0,
            window_bytes: 0,
            seed_override: Arc::clone(&seed_override),
            alive: Arc::clone(&alive),
            use_compact_bin: Arc::clone(&compact),
            send_slice: Box::new(move |_payload, _timeout| {
                let (m, cv) = &*gate_cb;
                let mut st = m.lock().unwrap_or_else(|e| e.into_inner());
                st.0 = true;
                cv.notify_all();
                while !st.1 {
                    st = cv.wait(st).unwrap_or_else(|e| e.into_inner());
                }
                SendSliceOutcome::Sent
            }),
            send_cancel: Box::new(|_| true),
        }));

        {
            let (m, cv) = &*gate;
            let mut st = m.lock().unwrap_or_else(|e| e.into_inner());
            let deadline = Instant::now() + Duration::from_secs(5);
            while !st.0 {
                let rem = deadline.saturating_duration_since(Instant::now());
                assert!(!rem.is_zero(), "active seeder job must start");
                let (next, _) = cv.wait_timeout(st, rem).unwrap_or_else(|e| e.into_inner());
                st = next;
            }
        }

        // Duplicate of ACTIVE legacy target must be rejected.
        assert!(
            !seeder.enqueue(UpdateSeedJob {
                my_site: 1,
                slice_mode: UpdateSliceMode::Legacy,
                to_site: 2,
                req_version: "99.8".into(),
                req_id: 0,
                window_bytes: 0,
                seed_override: Arc::clone(&seed_override),
                alive: Arc::clone(&alive),
                use_compact_bin: Arc::clone(&compact),
                send_slice: Box::new(|_, _| SendSliceOutcome::Sent),
                send_cancel: Box::new(|_| true),
            }),
            "duplicate of currently active target must be deduplicated"
        );

        let pending_ran = Arc::new(AtomicBool::new(false));
        let pending_ran_cb = Arc::clone(&pending_ran);
        assert!(seeder.enqueue(UpdateSeedJob {
            my_site: 1,
            slice_mode: UpdateSliceMode::Legacy,
            to_site: 3,
            req_version: "99.8".into(),
            req_id: 0,
            window_bytes: 0,
            seed_override: Arc::clone(&seed_override),
            alive: Arc::clone(&alive),
            use_compact_bin: Arc::clone(&compact),
            send_slice: Box::new(move |_, _| {
                pending_ran_cb.store(true, Ordering::Release);
                SendSliceOutcome::Sent
            }),
            send_cancel: Box::new(|_| true),
        }));
        assert!(
            !seeder.enqueue(UpdateSeedJob {
                my_site: 1,
                slice_mode: UpdateSliceMode::Legacy,
                to_site: 3,
                req_version: "99.8".into(),
                req_id: 0,
                window_bytes: 0,
                seed_override: Arc::clone(&seed_override),
                alive: Arc::clone(&alive),
                use_compact_bin: Arc::clone(&compact),
                send_slice: Box::new(|_, _| SendSliceOutcome::Sent),
                send_cancel: Box::new(|_| true),
            }),
            "duplicate of pending queued target must be deduplicated"
        );
        assert_eq!(seeder.pending_job_count(), 1);
        assert_eq!(seeder.active_target_count(), 1);

        seeder.stop();
        assert_eq!(seeder.pending_job_count(), 0);
        assert!(!seeder.enqueue(UpdateSeedJob {
            my_site: 1,
            slice_mode: UpdateSliceMode::Legacy,
            to_site: 4,
            req_version: "99.8".into(),
            req_id: 0,
            window_bytes: 0,
            seed_override: Arc::clone(&seed_override),
            alive: Arc::clone(&alive),
            use_compact_bin: Arc::clone(&compact),
            send_slice: Box::new(|_, _| SendSliceOutcome::Sent),
            send_cancel: Box::new(|_| true),
        }));

        {
            let (m, cv) = &*gate;
            let mut st = m.lock().unwrap_or_else(|e| e.into_inner());
            st.1 = true;
            cv.notify_all();
        }
        assert!(
            wait_until(Duration::from_secs(5), || {
                seeder.active_worker_count() == 0 && seeder.active_target_count() == 0
            }),
            "seeder worker must exit cleanly after stop()"
        );
        assert!(
            !pending_ran.load(Ordering::Acquire),
            "pending job cleared by stop() must never run"
        );
    }

    /// M7 regression: when `send_slice` hits a truly full bounded queue (without any fake
    /// cancel-sentinel bypass inside `send_slice`), `send_cancel` still delivers the cancel
    /// sentinel to the peer immediately upon `Stalled`.
    #[cfg(windows)]
    #[test]
    fn m7_stalled_seeder_delivers_cancel_sentinel_even_when_bounded_slice_queue_is_full() {
        let env = crate::test_env::TestEnv::new("seeder-m7-full-queue-cancel");
        let kp = crate::update::cng::TestKeyPair::generate();
        env.sc("SC_UPDATE_PUBKEY", &kp.pubkey_hex);

        let raw_exe = vec![0x33u8; 420 * 1024];
        let (manifest, full_exe) =
            crate::update::make_test_signed_release(&kp, "99.71", &raw_exe, "m7 test");
        let seed_exe = env.path("seed-m7.exe");
        std::fs::write(&seed_exe, &full_exe).unwrap();
        let seed_override: SharedUpdateSeed = Arc::new(Mutex::new(Some((seed_exe, manifest))));
        let alive = Arc::new(AtomicBool::new(true));
        let compact = Arc::new(AtomicBool::new(true));

        // Truly full bounded low-priority queue (cap = 2, pre-filled with 2 items, never drained).
        let cap = 2usize;
        let bounded_q = Arc::new((
            Mutex::new(VecDeque::<Arc<PreparedPayload>>::with_capacity(cap)),
            Condvar::new(),
        ));
        {
            let mut g = bounded_q.0.lock().unwrap();
            g.push_back(make_update_slice_payload(1, 7, "99.71", 0, 100, b"a", false, true, 0));
            g.push_back(make_update_slice_payload(1, 7, "99.71", 1, 100, b"b", false, true, 0));
        }
        let q_for_slice = Arc::clone(&bounded_q);
        let q_for_cancel = Arc::clone(&bounded_q);

        let seeder = UpdateSeederQueue::with_config(SeederConfig {
            max_concurrent_workers: 1,
            stall_timeout: Duration::from_millis(120),
            job_deadline: Duration::from_secs(5),
        });
        assert!(seeder.enqueue(UpdateSeedJob {
            my_site: 1,
            slice_mode: UpdateSliceMode::Legacy,
            to_site: 7,
            req_version: "99.71".into(),
            req_id: 1,
            window_bytes: 0,
            seed_override,
            alive,
            use_compact_bin: compact,
            send_slice: Box::new(move |payload, timeout| {
                let (m, cv) = &*q_for_slice;
                let mut g = m.lock().unwrap();
                if g.len() >= cap {
                    if timeout.is_zero() {
                        return SendSliceOutcome::Stalled;
                    }
                    let deadline = Instant::now() + timeout;
                    while g.len() >= cap {
                        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                            return SendSliceOutcome::Stalled;
                        };
                        let (g2, _) = cv.wait_timeout(g, rem).unwrap();
                        g = g2;
                    }
                }
                g.push_back(payload);
                SendSliceOutcome::Sent
            }),
            send_cancel: Box::new(move |payload| {
                // Priority bypass above cap (matching `net.rs` M7 fix without dropping MediaChunks).
                let mut g = q_for_cancel.0.lock().unwrap();
                g.push_back(payload);
                true
            }),
        }));

        assert!(
            wait_until(Duration::from_secs(5), || {
                seeder.active_target_count() == 0 && bounded_q.0.lock().unwrap().len() == cap + 1
            }),
            "cancel sentinel must be delivered via bypass even when low_prio queue is full"
        );
        let tail = bounded_q.0.lock().unwrap().back().cloned().unwrap();
        let (_, dst, ver, off, total, data, done) = decode_slice(&tail);
        assert_eq!((dst, ver.as_str(), off, total, data.is_empty(), done), (7, "99.71", 0, 0, true, true));
        seeder.stop();
    }

    /// M8 regression: bogus `req_version` values are rejected immediately before consuming
    /// pending queue slots, and one peer can never occupy more than 1 pending slot.
    #[cfg(windows)]
    #[test]
    fn m8_bogus_versions_and_per_peer_spam_cannot_saturate_seeder_queue() {
        let env = crate::test_env::TestEnv::new("seeder-m8-queue-dos");
        let kp = crate::update::cng::TestKeyPair::generate();
        env.sc("SC_UPDATE_PUBKEY", &kp.pubkey_hex);

        let raw_exe = vec![0x42u8; 32 * 1024];
        let (manifest, full_exe) =
            crate::update::make_test_signed_release(&kp, "99.80", &raw_exe, "m8 test");
        let seed_exe = env.path("seed-m8.exe");
        std::fs::write(&seed_exe, &full_exe).unwrap();
        let seed_override: SharedUpdateSeed = Arc::new(Mutex::new(Some((seed_exe, manifest))));
        let alive = Arc::new(AtomicBool::new(true));
        let compact = Arc::new(AtomicBool::new(true));

        let seeder = UpdateSeederQueue::with_config(SeederConfig {
            max_concurrent_workers: 1,
            stall_timeout: Duration::from_secs(5),
            job_deadline: Duration::from_secs(10),
        });

        let gate = Arc::new((Mutex::new((false, false)), Condvar::new()));
        let gate_cb = Arc::clone(&gate);
        assert!(seeder.enqueue(UpdateSeedJob {
            my_site: 1,
            slice_mode: UpdateSliceMode::Legacy,
            to_site: 2,
            req_version: "99.80".into(),
            req_id: 1,
            window_bytes: 0,
            seed_override: Arc::clone(&seed_override),
            alive: Arc::clone(&alive),
            use_compact_bin: Arc::clone(&compact),
            send_slice: Box::new(move |_, _| {
                let (m, cv) = &*gate_cb;
                let mut st = m.lock().unwrap();
                st.0 = true;
                cv.notify_all();
                while !st.1 {
                    st = cv.wait(st).unwrap();
                }
                SendSliceOutcome::Sent
            }),
            send_cancel: Box::new(|_| true),
        }));
        assert!(wait_until(Duration::from_secs(5), || gate.0.lock().unwrap().0));

        // Attacker peer (site 99) blasts 32 bogus versions: ALL must be rejected with 0 pending slots used.
        for i in 0..32u32 {
            assert!(
                !seeder.enqueue(UpdateSeedJob {
                    my_site: 1,
                    slice_mode: UpdateSliceMode::Legacy,
                    to_site: 99,
                    req_version: format!("99.{}", 100 + i),
                    req_id: i as u64 + 1,
                    window_bytes: 0,
                    seed_override: Arc::clone(&seed_override),
                    alive: Arc::clone(&alive),
                    use_compact_bin: Arc::clone(&compact),
                    send_slice: Box::new(|_, _| SendSliceOutcome::Sent),
                    send_cancel: Box::new(|_| true),
                }),
                "mismatched req_version must be rejected before queueing"
            );
        }
        assert_eq!(seeder.pending_job_count(), 0);

        // Same attacker sends 10 distinct valid-version req_ids: occupies at most 1 pending slot (replaced in place).
        for req_id in 1..=10u64 {
            assert!(seeder.enqueue(UpdateSeedJob {
                my_site: 1,
                slice_mode: UpdateSliceMode::Legacy,
                to_site: 99,
                req_version: "99.80".into(),
                req_id,
                window_bytes: 0,
                seed_override: Arc::clone(&seed_override),
                alive: Arc::clone(&alive),
                use_compact_bin: Arc::clone(&compact),
                send_slice: Box::new(|_, _| SendSliceOutcome::Sent),
                send_cancel: Box::new(|_| true),
            }));
        }
        assert_eq!(seeder.pending_job_count(), 1, "one peer must hold at most 1 pending slot");

        // Legitimate peer (site 3) can still enqueue freely.
        let got_legit = Arc::new(AtomicBool::new(false));
        let got_legit_cb = Arc::clone(&got_legit);
        assert!(seeder.enqueue(UpdateSeedJob {
            my_site: 1,
            slice_mode: UpdateSliceMode::Legacy,
            to_site: 3,
            req_version: "99.80".into(),
            req_id: 1,
            window_bytes: 0,
            seed_override,
            alive,
            use_compact_bin: compact,
            send_slice: Box::new(move |payload, _| {
                let (_, _, _, _, _, _, done) = decode_slice(&payload);
                if done {
                    got_legit_cb.store(true, Ordering::Release);
                }
                SendSliceOutcome::Sent
            }),
            send_cancel: Box::new(|_| true),
        }));
        assert_eq!(seeder.pending_job_count(), 2);

        {
            let (m, cv) = &*gate;
            m.lock().unwrap().1 = true;
            cv.notify_all();
        }
        assert!(wait_until(Duration::from_secs(5), || got_legit.load(Ordering::Acquire)));
        seeder.stop();
    }

    /// H17 + H18 regression: credit-window flow control pauses at the advertised window until
    /// `note_credit` arrives, and explicit `cancel_target` + newer `req_id` preemption restart
    /// cleanly from offset 0 without interleaving old and new slices.
    #[cfg(windows)]
    #[test]
    fn h17_h18_credit_flow_control_and_req_id_preemption_work_without_interleaving() {
        let env = crate::test_env::TestEnv::new("seeder-h17-h18-flow-preempt");
        let kp = crate::update::cng::TestKeyPair::generate();
        env.sc("SC_UPDATE_PUBKEY", &kp.pubkey_hex);

        // ~800 KiB payload -> 5 slices of 192 KiB.
        let raw_exe: Vec<u8> = (0usize..(800 * 1024))
            .map(|i| ((i.wrapping_mul(17).wrapping_add(3)) & 0xFF) as u8)
            .collect();
        let (manifest, full_exe) =
            crate::update::make_test_signed_release(&kp, "99.81", &raw_exe, "h17 h18 test");
        let seed_exe = env.path("seed-h17-h18.exe");
        std::fs::write(&seed_exe, &full_exe).unwrap();
        let seed_override: SharedUpdateSeed = Arc::new(Mutex::new(Some((seed_exe, manifest))));
        let alive = Arc::new(AtomicBool::new(true));
        let compact = Arc::new(AtomicBool::new(true));

        let seeder = UpdateSeederQueue::with_config(SeederConfig {
            max_concurrent_workers: 2,
            stall_timeout: Duration::from_secs(5),
            job_deadline: Duration::from_secs(10),
        });

        // Window of 2 slices (384 KiB): job 1 (req_id=1) must pause after sending slices 0 and 1.
        let window = 2 * UPDATE_SLICE_RAW_BYTES as u64;
        let attempt1_offsets = Arc::new(Mutex::new(Vec::<u64>::new()));
        let attempt1_cancels = Arc::new(AtomicUsize::new(0));
        let a1_off = Arc::clone(&attempt1_offsets);
        let a1_can = Arc::clone(&attempt1_cancels);
        assert!(seeder.enqueue(UpdateSeedJob {
            my_site: 1,
            slice_mode: UpdateSliceMode::Legacy,
            to_site: 5,
            req_version: "99.81".into(),
            req_id: 1,
            window_bytes: window,
            seed_override: Arc::clone(&seed_override),
            alive: Arc::clone(&alive),
            use_compact_bin: Arc::clone(&compact),
            send_slice: Box::new(move |payload, _| {
                let (_, _, _, offset, _, _, _) = decode_slice(&payload);
                a1_off.lock().unwrap().push(offset);
                SendSliceOutcome::Sent
            }),
            send_cancel: Box::new(move |_| {
                a1_can.fetch_add(1, Ordering::AcqRel);
                true
            }),
        }));

        assert!(
            wait_until(Duration::from_secs(3), || attempt1_offsets.lock().unwrap().len() == 2),
            "seeder must deliver exactly 2 slices for a 2-slice window"
        );
        std::thread::sleep(Duration::from_millis(80));
        assert_eq!(
            attempt1_offsets.lock().unwrap().len(),
            2,
            "seeder must pause at window boundary until credit arrives"
        );

        // Preempt attempt 1 with attempt 2 (req_id=2) while attempt 1 is still active!
        // Attempt 2 uses credit window too and grants credit on each received slice.
        let attempt2_buf = Arc::new(Mutex::new((Vec::<u8>::new(), false)));
        let a2_buf = Arc::clone(&attempt2_buf);
        let seeder_credit = seeder.clone();
        assert!(seeder.enqueue(UpdateSeedJob {
            my_site: 1,
            slice_mode: UpdateSliceMode::Legacy,
            to_site: 5,
            req_version: "99.81".into(),
            req_id: 2,
            window_bytes: window,
            seed_override: Arc::clone(&seed_override),
            alive: Arc::clone(&alive),
            use_compact_bin: Arc::clone(&compact),
            send_slice: Box::new(move |payload, _| {
                let (_, dst, ver, offset, total, bytes, done) = decode_slice(&payload);
                assert_eq!(dst, 5);
                let mut g = a2_buf.lock().unwrap();
                assert_eq!(offset, g.0.len() as u64, "preempted retry must start cleanly at 0 with zero interleaving");
                g.0.extend_from_slice(&bytes);
                let written = g.0.len() as u64;
                if done {
                    assert_eq!(written, total);
                    g.1 = true;
                }
                drop(g);
                seeder_credit.note_credit(5, &ver, 2, written, window);
                SendSliceOutcome::Sent
            }),
            send_cancel: Box::new(|_| true),
        }));

        assert!(
            wait_until(Duration::from_secs(5), || attempt2_buf.lock().unwrap().1),
            "preempting req_id=2 must complete end-to-end with credit flow control"
        );
        assert_eq!(attempt2_buf.lock().unwrap().0, full_exe);
        assert_eq!(
            attempt1_cancels.load(Ordering::Acquire),
            0,
            "preempted job must not emit a cancel sentinel that could abort attempt 2"
        );
        assert_eq!(
            attempt1_offsets.lock().unwrap().len(),
            2,
            "preempted attempt 1 must not send further slices"
        );

        // Explicit `cancel_target` aborts a paused job promptly without emitting cancel sentinel.
        let a3_offsets = Arc::new(Mutex::new(Vec::<u64>::new()));
        let a3_cancels = Arc::new(AtomicUsize::new(0));
        let a3_off = Arc::clone(&a3_offsets);
        let a3_can = Arc::clone(&a3_cancels);
        assert!(seeder.enqueue(UpdateSeedJob {
            my_site: 1,
            slice_mode: UpdateSliceMode::Legacy,
            to_site: 6,
            req_version: "99.81".into(),
            req_id: 3,
            window_bytes: UPDATE_SLICE_RAW_BYTES as u64,
            seed_override,
            alive,
            use_compact_bin: compact,
            send_slice: Box::new(move |payload, _| {
                let (_, _, _, offset, _, _, _) = decode_slice(&payload);
                a3_off.lock().unwrap().push(offset);
                SendSliceOutcome::Sent
            }),
            send_cancel: Box::new(move |_| {
                a3_can.fetch_add(1, Ordering::AcqRel);
                true
            }),
        }));
        assert!(wait_until(Duration::from_secs(3), || a3_offsets.lock().unwrap().len() == 1));
        assert!(seeder.cancel_target(6, 3));
        assert!(
            wait_until(Duration::from_secs(2), || seeder.active_target_count() == 0),
            "cancel_target must abort paused job immediately"
        );
        assert_eq!(a3_cancels.load(Ordering::Acquire), 0);
        seeder.stop();
    }

    #[test]
    fn host_update_relay_never_blocks_seeding_guest_read_thread_on_slow_target() {
        let relay = UpdateRelayQueue::with_config(RelayConfig {
            max_workers: MAX_RELAY_WORKERS,
            queue_cap: RELAY_QUEUE_CAP,
            stall_timeout: Duration::from_millis(250),
            idle_ttl: Duration::from_millis(80),
            poll_step: Duration::from_millis(40),
        });

        let mk_slice = |from_site: u32, to_site: u32, seq: u64| {
            make_update_slice_payload(
                from_site,
                to_site,
                "99.9",
                seq * 1024,
                100 * 1024,
                &[seq as u8; 16],
                false,
                true,
                0,
            )
        };

        // 1. Zero-hop fast path: healthy target returns SentDirect with zero worker spawns.
        let fast_blocking: RelayBlockingSend = Arc::new(|_, _| {
            panic!("blocking_send must not run on zero-hop fast path");
        });
        let fast_outcome = relay.try_relay(
            2,
            10,
            mk_slice(2, 10, 0),
            |_| TrySendSliceOutcome::Sent,
            fast_blocking,
            None,
        );
        assert_eq!(fast_outcome, RelayOutcome::SentDirect);
        assert_eq!(relay.active_worker_count(), 0);
        assert_eq!(relay.target_count(), 0);

        // 2. Slow target (2 -> 3): blocking_send blocks per poll_step and returns Stalled.
        let slow_entered = Arc::new((Mutex::new(false), Condvar::new()));
        let slow_entered_cb = Arc::clone(&slow_entered);
        let slow_blocking: RelayBlockingSend = Arc::new(move |_payload, timeout| {
            assert!(timeout <= Duration::from_millis(250));
            {
                let (m, cv) = &*slow_entered_cb;
                let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
                *g = true;
                cv.notify_all();
            }
            std::thread::sleep(timeout);
            SendSliceOutcome::Stalled
        });

        assert_eq!(
            relay.try_relay(
                2,
                3,
                mk_slice(2, 3, 0),
                |_| TrySendSliceOutcome::Full,
                Arc::clone(&slow_blocking),
                None,
            ),
            RelayOutcome::Queued
        );
        {
            let (m, cv) = &*slow_entered;
            let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
            let deadline = Instant::now() + Duration::from_secs(5);
            while !*g {
                let rem = deadline.saturating_duration_since(Instant::now());
                assert!(!rem.is_zero(), "relay worker must pick up slow target slice");
                let (next, _) = cv.wait_timeout(g, rem).unwrap_or_else(|e| e.into_inner());
                g = next;
            }
        }

        // Flood RELAY_QUEUE_CAP + 8 more slices to stalled route (2 -> 3): must never block and
        // must return DroppedSlowTarget once cap is hit (and keep blocking skipped offsets!).
        let flood_started = Instant::now();
        let mut queued_count = 0usize;
        let mut dropped_count = 0usize;
        for seq in 1..=(RELAY_QUEUE_CAP as u64 + 8) {
            match relay.try_relay(
                2,
                3,
                mk_slice(2, 3, seq),
                |_| TrySendSliceOutcome::Full,
                Arc::clone(&slow_blocking),
                None,
            ) {
                RelayOutcome::Queued => queued_count += 1,
                RelayOutcome::DroppedSlowTarget => dropped_count += 1,
                other => panic!("unexpected relay outcome during slow-target flood: {other:?}"),
            }
        }
        let flood_elapsed = flood_started.elapsed();
        assert!(
            flood_elapsed < Duration::from_millis(120),
            "host read thread must never block on slow target (elapsed={flood_elapsed:?})"
        );
        assert_eq!(queued_count, RELAY_QUEUE_CAP);
        assert_eq!(dropped_count, 8);

        // 3. Concurrently relay 8 ordered slices to a healthy-but-backpressured route (2 -> 4).
        let delivered = Arc::new(Mutex::new(Vec::<u64>::new()));
        let delivered_cb = Arc::clone(&delivered);
        let healthy_blocking: RelayBlockingSend = Arc::new(move |payload, _timeout| {
            let (_, dst, _, offset, _, _, _) = decode_slice(&payload);
            assert_eq!(dst, 4);
            std::thread::sleep(Duration::from_millis(2));
            delivered_cb
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(offset / 1024);
            SendSliceOutcome::Sent
        });
        for seq in 0..8u64 {
            assert_eq!(
                relay.try_relay(
                    2,
                    4,
                    mk_slice(2, 4, seq),
                    |_| TrySendSliceOutcome::Full,
                    Arc::clone(&healthy_blocking),
                    None,
                ),
                RelayOutcome::Queued
            );
        }
        assert!(
            wait_until(Duration::from_secs(5), || {
                delivered.lock().unwrap_or_else(|e| e.into_inner()).len() == 8
            }),
            "relay must drain healthy target while another target is stalled"
        );
        assert_eq!(
            *delivered.lock().unwrap_or_else(|e| e.into_inner()),
            vec![0, 1, 2, 3, 4, 5, 6, 7],
            "per-route relayed slices must preserve strict FIFO ordering"
        );

        // 4. After stall_timeout + idle_ttl, all targets and workers must self-clean (M9 zero thread leak).
        assert!(
            wait_until(Duration::from_secs(5), || {
                relay.target_count() == 0 && relay.active_worker_count() == 0
            }),
            "relay workers must exit automatically after idle_ttl"
        );

        relay.stop();
        assert_eq!(
            relay.try_relay(
                2,
                4,
                mk_slice(2, 4, 99),
                |_| TrySendSliceOutcome::Sent,
                healthy_blocking,
                None,
            ),
            RelayOutcome::Stopped
        );
    }

    /// H19 + H17 regression:
    /// 1. Route isolation by `(from_site, to_site)` ensures peer C flooding target B cannot flush
    ///    peer A's in-flight slices to B.
    /// 2. Multiple stalled targets (more than `max_workers`) with long `stall_timeout` do NOT starve
    ///    healthy targets thanks to short-poll cooperative round-robin.
    /// 3. Aborted routes fire `on_abort` and block skipped-offset slices until `clear_route`.
    #[test]
    fn h19_h17_relay_isolates_routes_avoids_starvation_and_signals_abort() {
        let relay = UpdateRelayQueue::with_config(RelayConfig {
            max_workers: 2,
            queue_cap: 4,
            stall_timeout: Duration::from_secs(2),
            idle_ttl: Duration::from_millis(80),
            poll_step: Duration::from_millis(25),
        });

        let mk_slice = |from_site: u32, to_site: u32, seq: u64| {
            make_update_slice_payload(
                from_site,
                to_site,
                "99.91",
                seq * 1024,
                100 * 1024,
                &[seq as u8; 8],
                false,
                true,
                0,
            )
        };

        // Part A: 4 stalled routes occupy MORE slots than `max_workers = 2` with a 2s stall_timeout.
        let stalled_send: RelayBlockingSend = Arc::new(|_, timeout| {
            std::thread::sleep(timeout);
            SendSliceOutcome::Stalled
        });
        for dst in [20u32, 21, 22, 23] {
            assert_eq!(
                relay.try_relay(
                    2,
                    dst,
                    mk_slice(2, dst, 0),
                    |_| TrySendSliceOutcome::Full,
                    Arc::clone(&stalled_send),
                    None,
                ),
                RelayOutcome::Queued
            );
        }

        // Healthy route (2 -> 30) enters while all 4 stalled routes are active and must complete
        // rapidly (<600ms, nowhere near the 2s stall_timeout!).
        let healthy_out = Arc::new(Mutex::new(Vec::<u64>::new()));
        let healthy_out_cb = Arc::clone(&healthy_out);
        let healthy_send: RelayBlockingSend = Arc::new(move |payload, _| {
            let (_, _, _, off, _, _, _) = decode_slice(&payload);
            healthy_out_cb.lock().unwrap().push(off / 1024);
            SendSliceOutcome::Sent
        });
        let t0 = Instant::now();
        for seq in 0..4u64 {
            assert_eq!(
                relay.try_relay(
                    2,
                    30,
                    mk_slice(2, 30, seq),
                    |_| TrySendSliceOutcome::Full,
                    Arc::clone(&healthy_send),
                    None,
                ),
                RelayOutcome::Queued
            );
        }
        assert!(
            wait_until(Duration::from_millis(800), || healthy_out.lock().unwrap().len() == 4),
            "4 stalled routes must not starve a healthy route behind 2 workers"
        );
        assert!(
            t0.elapsed() < Duration::from_secs(1),
            "healthy route waited too long behind stalled targets ({:?})",
            t0.elapsed()
        );
        assert_eq!(*healthy_out.lock().unwrap(), vec![0, 1, 2, 3]);

        // Part B: Cross-peer route isolation — legitimate (10 -> 40) is paused behind a gate while
        // malicious (99 -> 40) overflows its own queue to DroppedSlowTarget. (10 -> 40) must stay intact!
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let gate_cb = Arc::clone(&gate);
        let legit_out = Arc::new(Mutex::new(Vec::<u64>::new()));
        let legit_out_cb = Arc::clone(&legit_out);
        let legit_send: RelayBlockingSend = Arc::new(move |payload, timeout| {
            let (m, cv) = &*gate_cb;
            let mut open = m.lock().unwrap();
            if !*open {
                let (next, _) = cv.wait_timeout(open, timeout).unwrap();
                open = next;
                if !*open {
                    return SendSliceOutcome::Stalled;
                }
            }
            let (src, dst, _, off, _, _, _) = decode_slice(&payload);
            assert_eq!((src, dst), (10, 40));
            legit_out_cb.lock().unwrap().push(off / 1024);
            SendSliceOutcome::Sent
        });
        for seq in 0..3u64 {
            assert_eq!(
                relay.try_relay(
                    10,
                    40,
                    mk_slice(10, 40, seq),
                    |_| TrySendSliceOutcome::Full,
                    Arc::clone(&legit_send),
                    None,
                ),
                RelayOutcome::Queued
            );
        }
        // Peer 99 floods (99 -> 40) past queue_cap=4 until DroppedSlowTarget triggers.
        let mut saw_drop = false;
        for seq in 0..10u64 {
            if relay.try_relay(
                99,
                40,
                mk_slice(99, 40, seq),
                |_| TrySendSliceOutcome::Full,
                Arc::clone(&stalled_send),
                None,
            ) == RelayOutcome::DroppedSlowTarget
            {
                saw_drop = true;
            }
        }
        assert!(saw_drop, "flooding route (99 -> 40) must trigger DroppedSlowTarget");

        // Subsequent skipped-offset slice on aborted (99 -> 40) must NEVER slip through SentDirect
        // until `clear_route(99, 40)` is called!
        assert_eq!(
            relay.try_relay(
                99,
                40,
                mk_slice(99, 40, 999),
                |_| TrySendSliceOutcome::Sent,
                Arc::clone(&stalled_send),
                None,
            ),
            RelayOutcome::DroppedSlowTarget,
            "aborted route must block skipped-offset slices until reset"
        );
        relay.clear_route(99, 40);
        assert_eq!(
            relay.try_relay(
                99,
                40,
                mk_slice(99, 40, 0),
                |_| TrySendSliceOutcome::Sent,
                Arc::clone(&stalled_send),
                None,
            ),
            RelayOutcome::SentDirect,
            "clear_route must allow a fresh transfer after retry"
        );

        // Release gate for legitimate (10 -> 40): all 3 slices must arrive intact in strict FIFO order!
        {
            let (m, cv) = &*gate;
            *m.lock().unwrap() = true;
            cv.notify_all();
        }
        assert!(
            wait_until(Duration::from_secs(2), || legit_out.lock().unwrap().len() == 3),
            "peer 99 flooding target 40 must not drop peer 10's in-flight slices to 40"
        );
        assert_eq!(*legit_out.lock().unwrap(), vec![0, 1, 2]);
        relay.stop();

        // Part C: background worker stall_timeout invokes `on_abort` callback.
        let abort_relay = UpdateRelayQueue::with_config(RelayConfig {
            max_workers: 1,
            queue_cap: 4,
            stall_timeout: Duration::from_millis(80),
            idle_ttl: Duration::from_millis(50),
            poll_step: Duration::from_millis(20),
        });
        let aborted = Arc::new(AtomicBool::new(false));
        let aborted_cb = Arc::clone(&aborted);
        assert_eq!(
            abort_relay.try_relay(
                2,
                55,
                mk_slice(2, 55, 0),
                |_| TrySendSliceOutcome::Full,
                Arc::clone(&stalled_send),
                Some(Arc::new(move || {
                    aborted_cb.store(true, Ordering::Release);
                })),
            ),
            RelayOutcome::Queued
        );
        assert!(
            wait_until(Duration::from_secs(2), || aborted.load(Ordering::Acquire)),
            "background stall timeout must invoke on_abort callback"
        );
        abort_relay.stop();
    }
}
