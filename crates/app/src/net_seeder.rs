//! Bounded-concurrent P2P self-update seeder and non-blocking host slice relay.
//!
//! Responsibilities:
//! - [`UpdateSeederQueue`]: serves up to [`MAX_CONCURRENT_SEED_WORKERS`] concurrent
//!   P2P update pulls with deduplication across both pending and active targets,
//!   per-slice stall timeouts, overall job deadlines, best-effort cancel sentinels,
//!   and panic-safe RAII worker/target cleanup.
//! - [`UpdateRelayQueue`]: relays guest-to-guest `UpdateSlice` payloads on the host
//!   without ever blocking the seeding guest's TCP read thread. Healthy targets use
//!   a zero-hop direct fast path; backpressured targets buffer in a bounded per-target
//!   FIFO drained round-robin by on-demand idle-exiting workers, dropping stalled
//!   targets' queued slices once [`RELAY_QUEUE_CAP`] is reached.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Read;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use sheetcore::sync::{Msg, encode_update_slice_compact};
use sheetcore::wire::{PreparedPayload, b64_encode, prepare_compact_payload, prepare_payload};

use crate::recalc_sched::CollectThreadHeapGuard;
use crate::update::{SignedManifest, local_signed_bundle, verify_manifest_sig};

pub(crate) const UPDATE_SLICE_RAW_BYTES: usize = 192 * 1024;
pub(crate) const MAX_PENDING_SEED_JOBS: usize = 16;
pub(crate) const MAX_CONCURRENT_SEED_WORKERS: usize = 4;
pub(crate) const DEFAULT_SEED_STALL_TIMEOUT: Duration = Duration::from_secs(15);
pub(crate) const DEFAULT_SEED_JOB_DEADLINE: Duration = Duration::from_secs(300);
pub(crate) const RELAY_QUEUE_CAP: usize = 16;
pub(crate) const MAX_RELAY_WORKERS: usize = 2;

const MAX_SEED_EXE_BYTES: u64 = 256 * 1024 * 1024;
const SEED_WORKER_IDLE_TTL: Duration = Duration::from_millis(100);
const DEFAULT_RELAY_IDLE_TTL: Duration = Duration::from_secs(5);
const CANCEL_SENTINEL_MAX_WAIT: Duration = Duration::from_millis(100);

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
}

impl Default for RelayConfig {
    fn default() -> Self {
        Self {
            max_workers: MAX_RELAY_WORKERS,
            queue_cap: RELAY_QUEUE_CAP,
            stall_timeout: DEFAULT_SEED_STALL_TIMEOUT,
            idle_ttl: DEFAULT_RELAY_IDLE_TTL,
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

pub(crate) fn make_update_slice_payload(
    from_site: u32,
    to_site: u32,
    version: &str,
    offset: u64,
    total: u64,
    chunk: &[u8],
    done: bool,
    compact_bin: bool,
) -> Arc<PreparedPayload> {
    if compact_bin {
        let raw = encode_update_slice_compact(
            from_site, to_site, version, offset, total, chunk, done,
        );
        prepare_compact_payload(raw, false)
    } else {
        let msg = Msg::UpdateSlice {
            from_site,
            to_site,
            version: version.to_string(),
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
    pub seed_override: SharedUpdateSeed,
    pub alive: Arc<AtomicBool>,
    pub use_compact_bin: Arc<AtomicBool>,
    pub send_slice: Box<dyn Fn(Arc<PreparedPayload>, Duration) -> SendSliceOutcome + Send + 'static>,
}

struct UpdateSeederInner {
    config: SeederConfig,
    queue: VecDeque<UpdateSeedJob>,
    active_targets: HashSet<(u32, String)>,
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
                    active_targets: HashSet::new(),
                    active_workers: 0,
                    idle_workers: 0,
                    stopped: false,
                }),
                Condvar::new(),
            )),
            stopped: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Enqueues a seeding job if the queue is active, capacity allows, and no identical
    /// `(to_site, req_version)` transfer is already pending or running.
    ///
    /// Returns `true` when accepted into the queue, `false` when stopped, deduplicated,
    /// or rejected due to queue saturation. Never blocks the calling thread.
    pub(crate) fn enqueue(&self, job: UpdateSeedJob) -> bool {
        let (lock, cvar) = &*self.inner;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        if g.stopped {
            return false;
        }
        let target_key = (job.to_site, job.req_version.clone());
        if g.active_targets.contains(&target_key)
            || g.queue
                .iter()
                .any(|j| j.to_site == job.to_site && j.req_version == job.req_version)
        {
            return false;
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
            );
            drop(g);
            // Strictly non-blocking best-effort busy reject so the caller never stalls.
            let _ = (job.send_slice)(reject, Duration::ZERO);
            return false;
        }
        g.queue.push_back(job);
        let max_workers = g.config.max_concurrent_workers.max(1);
        let need_spawn = g.queue.len() > g.idle_workers && g.active_workers < max_workers;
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
                    cvar.notify_one();
                    return true;
                }
                if let Some(pos) = g_err
                    .queue
                    .iter()
                    .rposition(|j| j.to_site == target_key.0 && j.req_version == target_key.1)
                {
                    let _ = g_err.queue.remove(pos);
                }
                return false;
            }
        } else {
            cvar.notify_one();
        }
        true
    }

    /// Stops the seeder pool, clears all pending jobs, and wakes waiting workers.
    pub(crate) fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        let (lock, cvar) = &*self.inner;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        g.stopped = true;
        g.queue.clear();
        cvar.notify_all();
    }

    #[cfg(test)]
    pub(crate) fn active_worker_count(&self) -> usize {
        self.inner.0.lock().unwrap_or_else(|e| e.into_inner()).active_workers
    }

    #[cfg(test)]
    pub(crate) fn pending_job_count(&self) -> usize {
        self.inner.0.lock().unwrap_or_else(|e| e.into_inner()).queue.len()
    }

    #[cfg(test)]
    pub(crate) fn active_target_count(&self) -> usize {
        self.inner.0.lock().unwrap_or_else(|e| e.into_inner()).active_targets.len()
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
    key: Option<(u32, String)>,
}

impl Drop for ActiveTargetGuard {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            let (lock, cvar) = &*self.inner;
            let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
            g.active_targets.remove(&key);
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
        let (job, config, target_key) = {
            let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
            let mut idle_deadline: Option<Instant> = None;
            loop {
                if g.stopped {
                    g.queue.clear();
                    g.active_workers = g.active_workers.saturating_sub(1);
                    worker_guard.released = true;
                    return;
                }
                if let Some(j) = g.queue.pop_front() {
                    let key = (j.to_site, j.req_version.clone());
                    g.active_targets.insert(key.clone());
                    break (j, g.config, key);
                }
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
                if wait_res.timed_out() && g.queue.is_empty() && !g.stopped {
                    g.active_workers = g.active_workers.saturating_sub(1);
                    worker_guard.released = true;
                    return;
                }
            }
        };

        let _target_guard = ActiveTargetGuard {
            inner: Arc::clone(&runner),
            key: Some(target_key),
        };
        run_single_seed_job(job, &mut buf, config, &stopped);
    }
}

fn send_cancel_sentinel(job: &UpdateSeedJob, version: &str, timeout: Duration) {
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
    );
    let _ = (job.send_slice)(cancel, timeout);
}

fn run_single_seed_job(
    job: UpdateSeedJob,
    buf: &mut [u8],
    config: SeederConfig,
    stopped: &AtomicBool,
) {
    if stopped.load(Ordering::Acquire) || !job.alive.load(Ordering::Acquire) {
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

    while !stopped.load(Ordering::Acquire) && job.alive.load(Ordering::Acquire) {
        let remaining_job = match job_deadline_at {
            Some(dl) => match dl.checked_duration_since(Instant::now()) {
                Some(rem) if !rem.is_zero() => rem,
                _ => {
                    let cancel_wait = config.stall_timeout.min(CANCEL_SENTINEL_MAX_WAIT);
                    send_cancel_sentinel(&job, &manifest.version, cancel_wait);
                    break;
                }
            },
            None => config.stall_timeout,
        };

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
                        let cancel_wait = config.stall_timeout.min(CANCEL_SENTINEL_MAX_WAIT);
                        send_cancel_sentinel(&job, &manifest.version, cancel_wait);
                    }
                    return;
                }
            }
        };
        if n == 0 {
            if offset > 0 && offset < total {
                let cancel_wait = config.stall_timeout.min(CANCEL_SENTINEL_MAX_WAIT);
                send_cancel_sentinel(&job, &manifest.version, cancel_wait);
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
        );
        let slice_timeout = config.stall_timeout.min(remaining_job);
        match (job.send_slice)(payload, slice_timeout) {
            SendSliceOutcome::Sent => {
                offset = next_off;
                if done {
                    break;
                }
            }
            SendSliceOutcome::Stalled => {
                if !stopped.load(Ordering::Acquire) && job.alive.load(Ordering::Acquire) {
                    send_cancel_sentinel(&job, &manifest.version, Duration::ZERO);
                }
                break;
            }
            SendSliceOutcome::Closed => {
                break;
            }
        }
    }
}

/// Callback invoked by background relay workers to deliver one queued slice with a bounded stall timeout.
pub(crate) type RelayBlockingSend =
    Arc<dyn Fn(Arc<PreparedPayload>, Duration) -> SendSliceOutcome + Send + Sync>;

struct TargetRelaySlot {
    queue: VecDeque<Arc<PreparedPayload>>,
    blocking_send: RelayBlockingSend,
    in_flight: bool,
    scheduled: bool,
    discard_while_in_flight: bool,
}

struct UpdateRelayInner {
    config: RelayConfig,
    targets: HashMap<u32, TargetRelaySlot>,
    ready_ring: VecDeque<u32>,
    active_workers: usize,
    idle_workers: usize,
    stopped: bool,
}

/// Non-blocking host relay queue for guest-to-guest `UpdateSlice` forwarding.
///
/// Guarantees:
/// - The host TCP read thread never blocks waiting for a slow/stalled receiver peer.
/// - Healthy targets with no backlog take a zero-hop direct path (`try_send`), with zero
///   queueing and zero worker thread spawns.
/// - Backpressured targets preserve strict per-target FIFO slice order (never concurrently
///   sending two slices to the same target, never bypassing queued/in-flight slices).
/// - Stalled targets hitting [`RELAY_QUEUE_CAP`] drop their buffered slices without affecting
///   the seeding guest or other healthy targets.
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

    /// Relays one update slice to `to_site` without ever blocking the caller.
    #[allow(dead_code)]
    pub(crate) fn try_relay(
        &self,
        to_site: u32,
        payload: Arc<PreparedPayload>,
        try_send: impl FnOnce(&Arc<PreparedPayload>) -> TrySendSliceOutcome,
        blocking_send: RelayBlockingSend,
    ) -> RelayOutcome {
        self.try_relay_with(to_site, payload, try_send, || blocking_send)
    }

    /// Like [`Self::try_relay`], constructing `blocking_send` lazily so the zero-hop fast path
    /// incurs zero heap allocation.
    pub(crate) fn try_relay_with(
        &self,
        to_site: u32,
        payload: Arc<PreparedPayload>,
        try_send: impl FnOnce(&Arc<PreparedPayload>) -> TrySendSliceOutcome,
        make_blocking_send: impl FnOnce() -> RelayBlockingSend,
    ) -> RelayOutcome {
        if self.stopped.load(Ordering::Acquire) {
            return RelayOutcome::Stopped;
        }
        let (lock, cvar) = &*self.inner;
        let has_backlog = {
            let g = lock.lock().unwrap_or_else(|e| e.into_inner());
            if g.stopped {
                return RelayOutcome::Stopped;
            }
            g.targets.contains_key(&to_site)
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
        let queue_cap = inner.config.queue_cap.max(1);
        let max_workers = inner.config.max_workers.max(1);

        match inner.targets.entry(to_site) {
            std::collections::hash_map::Entry::Occupied(mut occ) => {
                let slot = occ.get_mut();
                if slot.discard_while_in_flight || slot.queue.len() >= queue_cap {
                    slot.queue.clear();
                    if slot.in_flight {
                        slot.discard_while_in_flight = true;
                    } else {
                        occ.remove();
                    }
                    return RelayOutcome::DroppedSlowTarget;
                }
                slot.blocking_send = make_blocking_send();
                slot.queue.push_back(payload);
                if !slot.in_flight && !slot.scheduled {
                    slot.scheduled = true;
                    inner.ready_ring.push_back(to_site);
                }
            }
            std::collections::hash_map::Entry::Vacant(vac) => {
                let mut queue = VecDeque::with_capacity(queue_cap.min(8));
                queue.push_back(payload);
                vac.insert(TargetRelaySlot {
                    queue,
                    blocking_send: make_blocking_send(),
                    in_flight: false,
                    scheduled: true,
                    discard_while_in_flight: false,
                });
                inner.ready_ring.push_back(to_site);
            }
        }

        let need_spawn =
            inner.ready_ring.len() > inner.idle_workers && inner.active_workers < max_workers;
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
                        g_err.targets.entry(to_site)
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

    /// Drops any buffered relay slices for a disconnected target peer.
    #[allow(dead_code)]
    pub(crate) fn clear_target(&self, to_site: u32) {
        let (lock, _) = &*self.inner;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        let inner = &mut *g;
        let remove = if let Some(slot) = inner.targets.get_mut(&to_site) {
            slot.queue.clear();
            if slot.in_flight {
                slot.discard_while_in_flight = true;
                false
            } else {
                true
            }
        } else {
            false
        };
        if remove {
            inner.targets.remove(&to_site);
        }
    }

    /// Stops all relay workers, clears buffered slices, and wakes waiting threads.
    pub(crate) fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        let (lock, cvar) = &*self.inner;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        g.stopped = true;
        g.ready_ring.clear();
        g.targets.clear();
        cvar.notify_all();
    }

    #[cfg(test)]
    pub(crate) fn active_worker_count(&self) -> usize {
        self.inner.0.lock().unwrap_or_else(|e| e.into_inner()).active_workers
    }

    #[cfg(test)]
    pub(crate) fn target_count(&self) -> usize {
        self.inner.0.lock().unwrap_or_else(|e| e.into_inner()).targets.len()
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
    to_site: Option<u32>,
}

impl Drop for RelayInFlightGuard {
    fn drop(&mut self) {
        if let Some(site) = self.to_site.take() {
            let (lock, cvar) = &*self.inner;
            let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
            g.targets.remove(&site);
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
        let (to_site, payload, blocking_send, stall_timeout) = {
            let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
            let mut idle_deadline: Option<Instant> = None;
            loop {
                if g.stopped {
                    g.ready_ring.clear();
                    g.targets.clear();
                    g.active_workers = g.active_workers.saturating_sub(1);
                    worker_guard.released = true;
                    return;
                }
                let mut next_work = None;
                let stall_timeout = g.config.stall_timeout;
                {
                    let inner = &mut *g;
                    while let Some(site) = inner.ready_ring.pop_front() {
                        let action = if let Some(slot) = inner.targets.get_mut(&site) {
                            slot.scheduled = false;
                            if slot.in_flight {
                                None
                            } else if slot.discard_while_in_flight {
                                Some(Err(()))
                            } else if let Some(payload) = slot.queue.pop_front() {
                                slot.in_flight = true;
                                Some(Ok((site, payload, Arc::clone(&slot.blocking_send), stall_timeout)))
                            } else {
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
                                inner.targets.remove(&site);
                            }
                            None => {}
                        }
                    }
                }
                if let Some(work) = next_work {
                    break work;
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
            to_site: Some(to_site),
        };
        let outcome = if stopped.load(Ordering::Acquire) {
            SendSliceOutcome::Closed
        } else {
            (blocking_send)(payload, stall_timeout)
        };

        {
            let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
            flight_guard.to_site = None;
            if g.stopped {
                g.ready_ring.clear();
                g.targets.clear();
                continue;
            }
            match outcome {
                SendSliceOutcome::Sent => {
                    let inner = &mut *g;
                    let remove_target = if let Some(slot) = inner.targets.get_mut(&to_site) {
                        slot.in_flight = false;
                        if slot.discard_while_in_flight || slot.queue.is_empty() {
                            true
                        } else {
                            if !slot.scheduled {
                                slot.scheduled = true;
                                inner.ready_ring.push_back(to_site);
                                cvar.notify_one();
                            }
                            false
                        }
                    } else {
                        false
                    };
                    if remove_target {
                        inner.targets.remove(&to_site);
                    }
                }
                SendSliceOutcome::Stalled | SendSliceOutcome::Closed => {
                    g.targets.remove(&to_site);
                }
            }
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
                to_site,
                req_version: "99.7".into(),
                seed_override: Arc::clone(&seed_override),
                alive: Arc::clone(&alive),
                use_compact_bin: Arc::clone(&compact),
                send_slice: Box::new(move |payload, timeout| {
                    let (_, _, _, _, total, _, done) = decode_slice(&payload);
                    if total == 0 && done {
                        cancels.fetch_add(1, Ordering::AcqRel);
                        return SendSliceOutcome::Sent;
                    }
                    let (m, cv) = &*entered;
                    {
                        let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
                        *g += 1;
                        cv.notify_all();
                    }
                    std::thread::sleep(timeout.min(Duration::from_millis(200)));
                    SendSliceOutcome::Stalled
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
                to_site,
                req_version: "99.7".into(),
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
            }));
        }

        assert!(
            wait_until(Duration::from_secs(5), || {
                healthy_buffers.iter().all(|b| b.lock().unwrap().1)
            }),
            "healthy peers must complete while stalled peers occupy other workers"
        );
        // Both healthy peers should finish promptly without blocking behind both stalled peers.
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
            to_site: 9,
            req_version: "99.7".into(),
            seed_override: Arc::clone(&seed_override),
            alive: Arc::clone(&alive),
            use_compact_bin: Arc::clone(&compact),
            send_slice: Box::new(move |payload, _timeout| {
                let (_, _, _, _, total, _, done) = decode_slice(&payload);
                if total == 0 && done {
                    dl_cancel_cb.store(true, Ordering::Release);
                    return SendSliceOutcome::Sent;
                }
                dl_slices_cb.fetch_add(1, Ordering::AcqRel);
                std::thread::sleep(Duration::from_millis(55));
                SendSliceOutcome::Sent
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

        // 1 worker so we deterministically observe 1 active job and >=1 pending jobs.
        let seeder = UpdateSeederQueue::with_config(SeederConfig {
            max_concurrent_workers: 1,
            stall_timeout: Duration::from_secs(5),
            job_deadline: Duration::from_secs(10),
        });

        let gate = Arc::new((Mutex::new((false, false)), Condvar::new()));
        let gate_cb = Arc::clone(&gate);
        assert!(seeder.enqueue(UpdateSeedJob {
            my_site: 1,
            to_site: 2,
            req_version: "99.8".into(),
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
        }));

        // Wait until (2, "99.8") is actively running on the worker.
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

        // Duplicate of ACTIVE target must be rejected.
        assert!(
            !seeder.enqueue(UpdateSeedJob {
                my_site: 1,
                to_site: 2,
                req_version: "99.8".into(),
                seed_override: Arc::clone(&seed_override),
                alive: Arc::clone(&alive),
                use_compact_bin: Arc::clone(&compact),
                send_slice: Box::new(|_, _| SendSliceOutcome::Sent),
            }),
            "duplicate of currently active target must be deduplicated"
        );

        // Distinct target (3, "99.8") is queued as pending; its duplicate must be deduplicated.
        let pending_ran = Arc::new(AtomicBool::new(false));
        let pending_ran_cb = Arc::clone(&pending_ran);
        assert!(seeder.enqueue(UpdateSeedJob {
            my_site: 1,
            to_site: 3,
            req_version: "99.8".into(),
            seed_override: Arc::clone(&seed_override),
            alive: Arc::clone(&alive),
            use_compact_bin: Arc::clone(&compact),
            send_slice: Box::new(move |_, _| {
                pending_ran_cb.store(true, Ordering::Release);
                SendSliceOutcome::Sent
            }),
        }));
        assert!(
            !seeder.enqueue(UpdateSeedJob {
                my_site: 1,
                to_site: 3,
                req_version: "99.8".into(),
                seed_override: Arc::clone(&seed_override),
                alive: Arc::clone(&alive),
                use_compact_bin: Arc::clone(&compact),
                send_slice: Box::new(|_, _| SendSliceOutcome::Sent),
            }),
            "duplicate of pending queued target must be deduplicated"
        );
        assert_eq!(seeder.pending_job_count(), 1);
        assert_eq!(seeder.active_target_count(), 1);

        // Stopping clears pending jobs and rejects future enqueues without executing pending ones.
        seeder.stop();
        assert_eq!(seeder.pending_job_count(), 0);
        assert!(!seeder.enqueue(UpdateSeedJob {
            my_site: 1,
            to_site: 4,
            req_version: "99.8".into(),
            seed_override: Arc::clone(&seed_override),
            alive: Arc::clone(&alive),
            use_compact_bin: Arc::clone(&compact),
            send_slice: Box::new(|_, _| SendSliceOutcome::Sent),
        }));

        // Release active job -> worker must exit promptly and never run the cleared pending job.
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

    #[test]
    fn host_update_relay_never_blocks_seeding_guest_read_thread_on_slow_target() {
        let relay = UpdateRelayQueue::with_config(RelayConfig {
            max_workers: MAX_RELAY_WORKERS,
            queue_cap: RELAY_QUEUE_CAP,
            stall_timeout: Duration::from_millis(250),
            idle_ttl: Duration::from_millis(80),
        });

        let mk_slice = |to_site: u32, seq: u64| {
            make_update_slice_payload(2, to_site, "99.9", seq * 1024, 100 * 1024, &[seq as u8; 16], false, true)
        };

        // 1. Zero-hop fast path: healthy target returns SentDirect with zero worker spawns.
        let fast_blocking: RelayBlockingSend = Arc::new(|_, _| {
            panic!("blocking_send must not run on zero-hop fast path");
        });
        let fast_outcome = relay.try_relay(
            10,
            mk_slice(10, 0),
            |_| TrySendSliceOutcome::Sent,
            fast_blocking,
        );
        assert_eq!(fast_outcome, RelayOutcome::SentDirect);
        assert_eq!(relay.active_worker_count(), 0);
        assert_eq!(relay.target_count(), 0);

        // 2. Slow target (site=3): blocking_send blocks until stall_timeout and returns Stalled.
        let slow_entered = Arc::new((Mutex::new(false), Condvar::new()));
        let slow_entered_cb = Arc::clone(&slow_entered);
        let slow_blocking: RelayBlockingSend = Arc::new(move |_payload, timeout| {
            assert_eq!(timeout, Duration::from_millis(250));
            {
                let (m, cv) = &*slow_entered_cb;
                let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
                *g = true;
                cv.notify_all();
            }
            std::thread::sleep(timeout);
            SendSliceOutcome::Stalled
        });

        // Enqueue slice 0 for slow target and wait until Worker 1 is actively stalled on it.
        assert_eq!(
            relay.try_relay(
                3,
                mk_slice(3, 0),
                |_| TrySendSliceOutcome::Full,
                Arc::clone(&slow_blocking),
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

        // Flood RELAY_QUEUE_CAP + 8 more slices to stalled target 3 from the simulated host read thread:
        // must NEVER block and must return DroppedSlowTarget once cap is hit.
        let flood_started = Instant::now();
        let mut queued_count = 0usize;
        let mut dropped_count = 0usize;
        for seq in 1..=(RELAY_QUEUE_CAP as u64 + 8) {
            match relay.try_relay(
                3,
                mk_slice(3, seq),
                |_| TrySendSliceOutcome::Full,
                Arc::clone(&slow_blocking),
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

        // 3. Concurrently relay 8 ordered slices to a healthy-but-backpressured target (site=4):
        // Worker 2 must drain all 8 in exact strict FIFO order while Worker 1 is stalled on site=3.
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
                    4,
                    mk_slice(4, seq),
                    |_| TrySendSliceOutcome::Full,
                    Arc::clone(&healthy_blocking),
                ),
                RelayOutcome::Queued
            );
        }
        assert!(
            wait_until(Duration::from_secs(5), || {
                delivered.lock().unwrap_or_else(|e| e.into_inner()).len() == 8
            }),
            "second relay worker must drain healthy target while first is stalled"
        );
        assert_eq!(
            *delivered.lock().unwrap_or_else(|e| e.into_inner()),
            vec![0, 1, 2, 3, 4, 5, 6, 7],
            "per-target relayed slices must preserve strict FIFO ordering"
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
                4,
                mk_slice(4, 99),
                |_| TrySendSliceOutcome::Sent,
                healthy_blocking,
            ),
            RelayOutcome::Stopped
        );
    }
}
