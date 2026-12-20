//! Low-latency cursor coalescing mailbox and two-lane host dispatch queue.
//!
//! Responsibilities:
//! - [`PeerCursorMailbox`]: per-peer coalescing mailbox attached to each outbound peer
//!   sender/writer so high-frequency cursor presence updates bypass the bulk dispatcher,
//!   overwrite stale positions per sender site in O(1), emit at most one wake frame per
//!   drain cycle, and flush in a single batch without lost wakeups.
//! - [`HostDispatchQueue`]: two-lane MPSC-style host command queue that strictly drains
//!   latency-sensitive control commands (`priority`) ahead of bulk cell/style fanout
//!   (`bulk`) while preserving graceful flush-before-exit teardown semantics.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use sheetcore::wire::PreparedPayload;

#[derive(Default)]
struct MailboxInner {
    latest: HashMap<u32, Arc<PreparedPayload>>,
    wake_pending: bool,
    closed: bool,
}

/// Per-peer coalescing cursor mailbox.
///
/// Storing `latest` and `wake_pending` under the same mutex guarantees linearizable
/// wake coalescing with zero lost wakeups between concurrent producers and the peer writer.
#[derive(Clone, Default)]
pub(crate) struct PeerCursorMailbox {
    inner: Arc<Mutex<MailboxInner>>,
}

impl PeerCursorMailbox {
    #[allow(dead_code)]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Inserts or overwrites the latest prepared cursor payload for `sender_site`.
    ///
    /// Returns `true` ONLY when `wake_pending` transitions `false -> true`, telling the
    /// caller to emit a single `LiveFrame::PumpCursors` wake notification to the peer writer.
    pub(crate) fn enqueue(&self, sender_site: u32, payload: Arc<PreparedPayload>) -> bool {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.closed {
            return false;
        }
        g.latest.insert(sender_site, payload);
        if g.wake_pending {
            false
        } else {
            g.wake_pending = true;
            true
        }
    }

    /// Clears `wake_pending` and moves all currently queued per-sender latest payloads into
    /// `out` under a single lock acquisition.
    pub(crate) fn drain(&self, out: &mut Vec<Arc<PreparedPayload>>) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.wake_pending = false;
        if g.latest.is_empty() {
            return;
        }
        out.reserve(g.latest.len());
        out.extend(g.latest.drain().map(|(_, payload)| payload));
    }

    /// Returns `true` if no cursor payloads are currently buffered.
    #[allow(dead_code)]
    pub(crate) fn is_empty(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .latest
            .is_empty()
    }

    /// Clears buffered payloads and resets the pending wake flag (reusable after clear).
    pub(crate) fn clear(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.latest.clear();
        g.wake_pending = false;
        if g.latest.capacity() > 32 {
            g.latest.shrink_to_fit();
        }
    }

    /// Permanently closes the mailbox on peer disconnect and drops any buffered payloads.
    #[allow(dead_code)]
    pub(crate) fn close(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.closed = true;
        g.latest.clear();
        g.wake_pending = false;
        g.latest.shrink_to_fit();
    }

    #[cfg(test)]
    pub(crate) fn pending_len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .latest
            .len()
    }
}

/// Live depth and byte-budget telemetry for [`HostDispatchQueue`] (F05).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct HostDispatchStats {
    pub(crate) priority_len: usize,
    pub(crate) bulk_len: usize,
    pub(crate) priority_bytes: usize,
    pub(crate) bulk_bytes: usize,
    pub(crate) high_water_bytes: usize,
    pub(crate) backpressure_waits: u64,
}

struct DispatchInner<T> {
    priority: VecDeque<(T, usize)>,
    bulk: VecDeque<(T, usize)>,
    priority_bytes: usize,
    bulk_bytes: usize,
    high_water_bytes: usize,
    backpressure_waits: u64,
    priority_in_flight: usize,
    stopped: bool,
}

struct DispatchState<T> {
    mu: Mutex<DispatchInner<T>>,
    priority_cv: Condvar,
    bulk_cv: Condvar,
    space_cv: Condvar,
    any_cv: Condvar,
}

/// RAII guard marking one in-flight priority control item on the dedicated priority
/// dispatcher thread so `wait_priority_idle()` (used by `Cmd::Flush`) waits until all
/// queued priority control commands have finished pushing to per-peer queues.
pub(crate) struct PriorityFlightGuard<T> {
    state: Arc<DispatchState<T>>,
}

impl<T> Drop for PriorityFlightGuard<T> {
    fn drop(&mut self) {
        let mut g = self.state.mu.lock().unwrap_or_else(|e| e.into_inner());
        g.priority_in_flight = g.priority_in_flight.saturating_sub(1);
        if g.priority.is_empty() && g.priority_in_flight == 0 {
            self.state.space_cv.notify_all();
        }
    }
}

/// Two-lane host command dispatch queue (`priority` strictly drained before `bulk`),
/// with byte-budget metrics, pre-`room_order` bulk backpressure, and independent
/// priority/bulk consumer entry points to avoid single-dispatcher HoL blocking (F05).
///
/// Cloning shares the same underlying queue without requiring `T: Clone`.
pub(crate) struct HostDispatchQueue<T> {
    state: Arc<DispatchState<T>>,
}

impl<T> Clone for HostDispatchQueue<T> {
    fn clone(&self) -> Self {
        Self {
            state: Arc::clone(&self.state),
        }
    }
}

impl<T> Default for HostDispatchQueue<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> HostDispatchQueue<T> {
    pub(crate) fn new() -> Self {
        Self {
            state: Arc::new(DispatchState {
                mu: Mutex::new(DispatchInner {
                    priority: VecDeque::new(),
                    bulk: VecDeque::new(),
                    priority_bytes: 0,
                    bulk_bytes: 0,
                    high_water_bytes: 0,
                    backpressure_waits: 0,
                    priority_in_flight: 0,
                    stopped: false,
                }),
                priority_cv: Condvar::new(),
                bulk_cv: Condvar::new(),
                space_cv: Condvar::new(),
                any_cv: Condvar::new(),
            }),
        }
    }

    /// Enqueues a high-priority control command (e.g. `LockOk`, `LockDeny`, unicast reject).
    /// Returns `false` if the queue has been stopped.
    pub(crate) fn push_priority(&self, item: T) -> bool {
        self.push_priority_weighted(item, 0)
    }

    /// Enqueues a high-priority control command with estimated byte weight (F05).
    pub(crate) fn push_priority_weighted(&self, item: T, bytes: usize) -> bool {
        let mut g = self.state.mu.lock().unwrap_or_else(|e| e.into_inner());
        if g.stopped {
            return false;
        }
        g.priority.push_back((item, bytes));
        g.priority_bytes = g.priority_bytes.saturating_add(bytes);
        let total = g.priority_bytes.saturating_add(g.bulk_bytes);
        if total > g.high_water_bytes {
            g.high_water_bytes = total;
        }
        self.state.priority_cv.notify_one();
        self.state.any_cv.notify_one();
        true
    }

    /// Enqueues a normal/bulk command (cell/style batches, `Watermark`, `Flush`, etc.).
    /// Returns `false` if the queue has been stopped.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn push_bulk(&self, item: T) -> bool {
        self.push_bulk_weighted(item, 0)
    }

    /// Enqueues a normal/bulk command with estimated byte weight for queue metrics and
    /// pre-`room_order` reader backpressure (F05).
    pub(crate) fn push_bulk_weighted(&self, item: T, bytes: usize) -> bool {
        let mut g = self.state.mu.lock().unwrap_or_else(|e| e.into_inner());
        if g.stopped {
            return false;
        }
        g.bulk.push_back((item, bytes));
        g.bulk_bytes = g.bulk_bytes.saturating_add(bytes);
        let total = g.priority_bytes.saturating_add(g.bulk_bytes);
        if total > g.high_water_bytes {
            g.high_water_bytes = total;
        }
        self.state.bulk_cv.notify_one();
        self.state.any_cv.notify_one();
        true
    }

    /// Blocks until the next item is available, ALWAYS popping from `priority` ahead of `bulk`.
    ///
    /// Returns `None` once [`Self::stop`] has been called and both lanes are completely drained,
    /// ensuring any `Flush` barrier queued prior to `stop()` is delivered before exit.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn recv_next(&self) -> Option<T> {
        let mut g = self.state.mu.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some((item, bytes)) = g.priority.pop_front() {
                g.priority_bytes = g.priority_bytes.saturating_sub(bytes);
                if g.priority.is_empty() && g.priority_in_flight == 0 {
                    self.state.space_cv.notify_all();
                }
                return Some(item);
            }
            if let Some((item, bytes)) = g.bulk.pop_front() {
                g.bulk_bytes = g.bulk_bytes.saturating_sub(bytes);
                self.state.space_cv.notify_all();
                return Some(item);
            }
            if g.stopped {
                return None;
            }
            g = self.state.any_cv.wait(g).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Dedicated priority-lane consumer so control frames (`LockOk`/`LockDeny`/`LockRelease`
    /// etc.) are never blocked behind a large bulk compression running on the bulk thread (F05).
    pub(crate) fn recv_priority(&self) -> Option<(T, PriorityFlightGuard<T>)> {
        let mut g = self.state.mu.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some((item, bytes)) = g.priority.pop_front() {
                g.priority_bytes = g.priority_bytes.saturating_sub(bytes);
                g.priority_in_flight = g.priority_in_flight.saturating_add(1);
                return Some((
                    item,
                    PriorityFlightGuard {
                        state: Arc::clone(&self.state),
                    },
                ));
            }
            if g.stopped {
                return None;
            }
            g = self
                .state
                .priority_cv
                .wait(g)
                .unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Dedicated bulk-lane consumer preserving strict FIFO order of cells, styles,
    /// `Watermark`, `SortCommitted`, and `Flush`.
    pub(crate) fn recv_bulk(&self) -> Option<T> {
        let mut g = self.state.mu.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some((item, bytes)) = g.bulk.pop_front() {
                g.bulk_bytes = g.bulk_bytes.saturating_sub(bytes);
                self.state.space_cv.notify_all();
                return Some(item);
            }
            if g.stopped {
                return None;
            }
            g = self.state.bulk_cv.wait(g).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Waits until all currently queued and in-flight priority commands have finished
    /// dispatching to per-peer queues (used by the bulk dispatcher on `Cmd::Flush`).
    /// Never waits on the bulk lane, so it cannot deadlock.
    pub(crate) fn wait_priority_idle(&self) {
        let mut g = self.state.mu.lock().unwrap_or_else(|e| e.into_inner());
        while (!g.priority.is_empty() || g.priority_in_flight > 0) && !g.stopped {
            g = self
                .state
                .space_cv
                .wait(g)
                .unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Pre-`room_order` reader backpressure (F05): if queued bulk bytes reach
    /// `high_water_bytes`, pauses the caller up to `max_wait` until queued bulk bytes
    /// drain to `low_water_bytes` (or the queue stops). MUST NEVER be called while
    /// holding `room_order`.
    pub(crate) fn wait_for_bulk_budget(
        &self,
        high_water_bytes: usize,
        low_water_bytes: usize,
        max_wait: Duration,
    ) -> bool {
        let mut g = self.state.mu.lock().unwrap_or_else(|e| e.into_inner());
        if g.stopped || g.bulk_bytes < high_water_bytes {
            return false;
        }
        g.backpressure_waits = g.backpressure_waits.saturating_add(1);
        let deadline = Instant::now() + max_wait;
        while !g.stopped && g.bulk_bytes > low_water_bytes {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            if rem.is_zero() {
                break;
            }
            let (next_g, wait_res) = self
                .state
                .space_cv
                .wait_timeout(g, rem)
                .unwrap_or_else(|e| e.into_inner());
            g = next_g;
            if wait_res.timed_out() {
                break;
            }
        }
        true
    }

    /// Non-blocking pop, ALWAYS preferring `priority` over `bulk`.
    #[allow(dead_code)]
    pub(crate) fn try_recv_next(&self) -> Option<T> {
        let mut g = self.state.mu.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((item, bytes)) = g.priority.pop_front() {
            g.priority_bytes = g.priority_bytes.saturating_sub(bytes);
            if g.priority.is_empty() && g.priority_in_flight == 0 {
                self.state.space_cv.notify_all();
            }
            return Some(item);
        }
        if let Some((item, bytes)) = g.bulk.pop_front() {
            g.bulk_bytes = g.bulk_bytes.saturating_sub(bytes);
            self.state.space_cv.notify_all();
            return Some(item);
        }
        None
    }

    /// Marks the queue stopped (rejecting new pushes) and wakes any waiting receivers.
    /// Already-queued items remain drainable until empty.
    pub(crate) fn stop(&self) {
        let mut g = self.state.mu.lock().unwrap_or_else(|e| e.into_inner());
        g.stopped = true;
        self.state.priority_cv.notify_all();
        self.state.bulk_cv.notify_all();
        self.state.space_cv.notify_all();
        self.state.any_cv.notify_all();
    }

    /// Drops all currently queued items from both lanes (useful on forced transport teardown
    /// to release any queued flush guards immediately).
    #[allow(dead_code)]
    pub(crate) fn clear(&self) {
        let mut g = self.state.mu.lock().unwrap_or_else(|e| e.into_inner());
        g.priority.clear();
        g.bulk.clear();
        g.priority_bytes = 0;
        g.bulk_bytes = 0;
        self.state.space_cv.notify_all();
        self.state.any_cv.notify_all();
    }

    /// Atomically stops the queue and drops all unread items from both lanes.
    #[allow(dead_code)]
    pub(crate) fn stop_and_clear(&self) {
        let mut g = self.state.mu.lock().unwrap_or_else(|e| e.into_inner());
        g.stopped = true;
        g.priority.clear();
        g.bulk.clear();
        g.priority_bytes = 0;
        g.bulk_bytes = 0;
        self.state.priority_cv.notify_all();
        self.state.bulk_cv.notify_all();
        self.state.space_cv.notify_all();
        self.state.any_cv.notify_all();
    }

    #[allow(dead_code)]
    pub(crate) fn is_stopped(&self) -> bool {
        self.state.mu.lock().unwrap_or_else(|e| e.into_inner()).stopped
    }

    /// Snapshot of queue depths, estimated bytes, high-water bytes, and backpressure waits.
    pub(crate) fn stats(&self) -> HostDispatchStats {
        let g = self.state.mu.lock().unwrap_or_else(|e| e.into_inner());
        HostDispatchStats {
            priority_len: g.priority.len(),
            bulk_len: g.bulk.len(),
            priority_bytes: g.priority_bytes,
            bulk_bytes: g.bulk_bytes,
            high_water_bytes: g.high_water_bytes,
            backpressure_waits: g.backpressure_waits,
        }
    }

    #[cfg(test)]
    pub(crate) fn lens(&self) -> (usize, usize) {
        let g = self.state.mu.lock().unwrap_or_else(|e| e.into_inner());
        (g.priority.len(), g.bulk.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sheetcore::sync::{Cursor, Msg, decode_msg_compact, encode_msg_compact};
    use sheetcore::wire::prepare_compact_payload;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    fn make_cursor_payload(site: u32, row: u32, col: u32) -> Arc<PreparedPayload> {
        let cur = Cursor {
            site,
            name: format!("User#{site}"),
            color: (site % 7) as u8,
            sheet: 0,
            row,
            col,
            end_row: None,
            end_col: None,
        };
        let raw = encode_msg_compact(&Msg::CursorMsg(cur));
        prepare_compact_payload(raw, false)
    }

    fn decode_cursor(payload: &PreparedPayload) -> Cursor {
        let raw = payload.decode_compact_bytes().expect("compact cursor payload");
        match decode_msg_compact(&raw).expect("valid compact cursor msg") {
            Msg::CursorMsg(c) => c,
            other => panic!("expected Msg::CursorMsg, got {other:?}"),
        }
    }

    #[test]
    fn cursor_mailbox_coalesces_burst_per_sender_and_bypasses_bulk_hol_blocking() {
        // 1. Deterministic burst coalescing per sender with a single wake notification.
        let mailbox = PeerCursorMailbox::new();
        let mut wakes = 0usize;
        for r in 0..50u32 {
            if mailbox.enqueue(2, make_cursor_payload(2, r, 1)) {
                wakes += 1;
            }
        }
        for r in 100..130u32 {
            if mailbox.enqueue(3, make_cursor_payload(3, r, 2)) {
                wakes += 1;
            }
        }
        assert_eq!(wakes, 1, "burst of 80 cursor updates must emit exactly 1 wake signal");
        assert_eq!(mailbox.pending_len(), 2);

        let mut drained = Vec::new();
        mailbox.drain(&mut drained);
        assert_eq!(drained.len(), 2, "drain must yield exactly 1 latest cursor per sender");
        assert!(mailbox.is_empty());

        let mut by_site = HashMap::new();
        for p in &drained {
            let c = decode_cursor(p);
            by_site.insert(c.site, (c.row, c.col));
        }
        assert_eq!(by_site.get(&2), Some(&(49, 1)));
        assert_eq!(by_site.get(&3), Some(&(129, 2)));

        // Re-arming after drain must emit a fresh wake signal.
        assert!(mailbox.enqueue(2, make_cursor_payload(2, 50, 1)));
        mailbox.clear();
        assert!(mailbox.is_empty());
        drained.clear();
        mailbox.drain(&mut drained);
        assert!(drained.is_empty());
        assert!(
            mailbox.enqueue(2, make_cursor_payload(2, 51, 1)),
            "clear() must reset wake_pending so the next enqueue wakes"
        );
        mailbox.clear();

        // 2. Concurrent stress check: 2 producers x 500 updates -> zero lost wakeups.
        let stress_mb = PeerCursorMailbox::new();
        let (wake_tx, wake_rx) = std::sync::mpsc::channel::<()>();
        let total_wakes = Arc::new(AtomicUsize::new(0));
        let consumer_mb = stress_mb.clone();
        let consumer = std::thread::spawn(move || {
            let mut latest_row: HashMap<u32, u32> = HashMap::new();
            let mut batch = Vec::new();
            while wake_rx.recv().is_ok() {
                batch.clear();
                consumer_mb.drain(&mut batch);
                for p in &batch {
                    let c = decode_cursor(p);
                    latest_row.insert(c.site, c.row);
                }
            }
            latest_row
        });

        let mut producers = Vec::new();
        for site in [2u32, 3u32] {
            let mb = stress_mb.clone();
            let tx = wake_tx.clone();
            let wakes_ctr = Arc::clone(&total_wakes);
            producers.push(std::thread::spawn(move || {
                for row in 0..500u32 {
                    if mb.enqueue(site, make_cursor_payload(site, row, 0)) {
                        wakes_ctr.fetch_add(1, Ordering::Relaxed);
                        let _ = tx.send(());
                    }
                }
            }));
        }
        drop(wake_tx);
        for p in producers {
            p.join().expect("producer thread must succeed");
        }
        let final_rows = consumer.join().expect("consumer thread must succeed");
        assert_eq!(final_rows.get(&2), Some(&499), "zero lost wakeups for site 2");
        assert_eq!(final_rows.get(&3), Some(&499), "zero lost wakeups for site 3");
        assert!(total_wakes.load(Ordering::Relaxed) >= 1);

        // 3. Bypass bulk dispatcher HoL blocking: even while a bulk host dispatcher is
        // completely stuck compressing a huge batch, direct cursor mailbox delivery finishes
        // immediately on the peer writer path.
        let bulk_queue: HostDispatchQueue<u32> = HostDispatchQueue::new();
        let bulk_started = Arc::new((Mutex::new(false), Condvar::new()));
        let bulk_release = Arc::new((Mutex::new(false), Condvar::new()));
        let bulk_q_worker = bulk_queue.clone();
        let bulk_started_w = Arc::clone(&bulk_started);
        let bulk_release_w = Arc::clone(&bulk_release);
        let bulk_worker = std::thread::spawn(move || {
            while let Some(job) = bulk_q_worker.recv_next() {
                if job == 0 {
                    {
                        let (m, cv) = &*bulk_started_w;
                        *m.lock().unwrap_or_else(|e| e.into_inner()) = true;
                        cv.notify_all();
                    }
                    let (m, cv) = &*bulk_release_w;
                    let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
                    while !*g {
                        g = cv.wait(g).unwrap_or_else(|e| e.into_inner());
                    }
                }
            }
        });

        assert!(bulk_queue.push_bulk(0));
        for i in 1..=20u32 {
            assert!(bulk_queue.push_bulk(i));
        }
        {
            let (m, cv) = &*bulk_started;
            let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
            let deadline = Instant::now() + Duration::from_secs(5);
            while !*g {
                let rem = deadline.saturating_duration_since(Instant::now());
                assert!(!rem.is_zero(), "bulk dispatcher must start blocking job");
                let (next, _) = cv.wait_timeout(g, rem).unwrap_or_else(|e| e.into_inner());
                g = next;
            }
        }

        // Direct cursor path completes instantaneously while bulk dispatcher is blocked.
        let peer_mb = PeerCursorMailbox::new();
        let (peer_tx, peer_rx) = std::sync::mpsc::sync_channel::<()>(16);
        let t0 = Instant::now();
        if peer_mb.enqueue(7, make_cursor_payload(7, 88, 9)) {
            peer_tx.try_send(()).unwrap();
        }
        peer_rx
            .recv_timeout(Duration::from_millis(200))
            .expect("peer cursor wake must not wait behind blocked bulk dispatcher");
        let mut peer_out = Vec::new();
        peer_mb.drain(&mut peer_out);
        assert!(
            t0.elapsed() < Duration::from_millis(200),
            "cursor mailbox delivery must bypass bulk HoL blocking"
        );
        assert_eq!(peer_out.len(), 1);
        let delivered = decode_cursor(&peer_out[0]);
        assert_eq!((delivered.site, delivered.row, delivered.col), (7, 88, 9));

        // Clean teardown of bulk dispatcher.
        {
            let (m, cv) = &*bulk_release;
            *m.lock().unwrap_or_else(|e| e.into_inner()) = true;
            cv.notify_all();
        }
        bulk_queue.stop();
        bulk_worker.join().expect("bulk worker must exit cleanly");
    }

    #[test]
    fn host_dispatch_queue_prioritizes_lock_control_ahead_of_bulk_paste() {
        #[derive(Debug, PartialEq, Eq)]
        enum TestCmd {
            BulkPaste(u32),
            LockOk(u32),
            LockDeny(u32),
            WriteDeny(u32),
            FlushMarker,
        }

        // 1. Deterministic single-thread lane ordering: all priority commands drain before any bulk.
        let q: HostDispatchQueue<TestCmd> = HostDispatchQueue::new();
        for i in 0..100u32 {
            assert!(q.push_bulk(TestCmd::BulkPaste(i)));
        }
        assert!(q.push_priority(TestCmd::LockOk(1)));
        assert!(q.push_priority(TestCmd::LockDeny(2)));
        assert!(q.push_priority(TestCmd::WriteDeny(3)));
        assert_eq!(q.lens(), (3, 100));

        assert_eq!(q.try_recv_next(), Some(TestCmd::LockOk(1)));
        assert_eq!(q.try_recv_next(), Some(TestCmd::LockDeny(2)));
        assert_eq!(q.try_recv_next(), Some(TestCmd::WriteDeny(3)));
        for i in 0..100u32 {
            assert_eq!(q.try_recv_next(), Some(TestCmd::BulkPaste(i)));
        }
        assert_eq!(q.try_recv_next(), None);

        // 2. Live dispatcher preemption: LockOk pushed while 50 bulk paste chunks are queued
        // jumps straight ahead of all 50 remaining bulk chunks as soon as the current chunk finishes.
        let live_q: HostDispatchQueue<TestCmd> = HostDispatchQueue::new();
        let entered = Arc::new((Mutex::new(false), Condvar::new()));
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let observed = Arc::new(Mutex::new(Vec::<TestCmd>::new()));

        let worker_q = live_q.clone();
        let entered_w = Arc::clone(&entered);
        let release_w = Arc::clone(&release);
        let observed_w = Arc::clone(&observed);
        let worker = std::thread::spawn(move || {
            while let Some(cmd) = worker_q.recv_next() {
                if cmd == TestCmd::BulkPaste(0) {
                    {
                        let (m, cv) = &*entered_w;
                        *m.lock().unwrap_or_else(|e| e.into_inner()) = true;
                        cv.notify_all();
                    }
                    let (m, cv) = &*release_w;
                    let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
                    while !*g {
                        g = cv.wait(g).unwrap_or_else(|e| e.into_inner());
                    }
                }
                observed_w.lock().unwrap_or_else(|e| e.into_inner()).push(cmd);
            }
        });

        for i in 0..=50u32 {
            assert!(live_q.push_bulk(TestCmd::BulkPaste(i)));
        }
        {
            let (m, cv) = &*entered;
            let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
            let deadline = Instant::now() + Duration::from_secs(5);
            while !*g {
                let rem = deadline.saturating_duration_since(Instant::now());
                assert!(!rem.is_zero(), "dispatcher must start BulkPaste(0)");
                let (next, _) = cv.wait_timeout(g, rem).unwrap_or_else(|e| e.into_inner());
                g = next;
            }
        }

        // Push lock control into priority lane while BulkPaste(1..=50) wait in bulk lane.
        assert!(live_q.push_priority(TestCmd::LockOk(7)));
        assert!(live_q.push_bulk(TestCmd::FlushMarker));
        live_q.stop();
        assert!(
            !live_q.push_bulk(TestCmd::BulkPaste(999)),
            "pushes after stop() must return false"
        );
        assert!(
            !live_q.push_priority(TestCmd::LockDeny(999)),
            "priority pushes after stop() must return false"
        );

        {
            let (m, cv) = &*release;
            *m.lock().unwrap_or_else(|e| e.into_inner()) = true;
            cv.notify_all();
        }
        worker.join().expect("dispatcher thread must drain and exit cleanly");

        let log = observed.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(log.len(), 53, "must drain BulkPaste(0..=50), LockOk(7), and FlushMarker");
        assert_eq!(log[0], TestCmd::BulkPaste(0));
        assert_eq!(
            log[1],
            TestCmd::LockOk(7),
            "LockOk priority control must preempt all 50 queued BulkPaste chunks"
        );
        assert_eq!(log[2], TestCmd::BulkPaste(1));
        assert_eq!(log[51], TestCmd::BulkPaste(50));
        assert_eq!(
            log[52],
            TestCmd::FlushMarker,
            "FlushMarker queued before stop() must drain cleanly before recv_next returns None"
        );

        // 3. Stopping an empty queue immediately wakes a blocked receiver with None.
        let empty_q: HostDispatchQueue<u32> = HostDispatchQueue::new();
        let rx_q = empty_q.clone();
        let waiter = std::thread::spawn(move || rx_q.recv_next());
        std::thread::sleep(Duration::from_millis(15));
        empty_q.stop();
        assert_eq!(
            waiter.join().expect("waiter thread must not panic"),
            None,
            "stop() must wake blocked recv_next() on empty queue"
        );
    }

    #[test]
    fn f05_host_dispatch_tracks_byte_metrics_and_pre_lock_backpressure_wakes_on_drain() {
        let q: HostDispatchQueue<u32> = HostDispatchQueue::new();
        assert!(q.push_bulk_weighted(1, 800));
        assert!(q.push_bulk_weighted(2, 800));
        let st = q.stats();
        assert_eq!(st.bulk_len, 2);
        assert_eq!(st.bulk_bytes, 1_600);
        assert_eq!(st.high_water_bytes, 1_600);
        assert_eq!(st.backpressure_waits, 0);

        // Above high-water (1_000), a reader calling wait_for_bulk_budget pauses until
        // bulk drains down to low-water (800).
        let q_wait = q.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<bool>();
        let waiter = std::thread::spawn(move || {
            let waited = q_wait.wait_for_bulk_budget(1_000, 800, Duration::from_secs(3));
            let _ = done_tx.send(waited);
        });
        // Wait until waiter enters backpressure wait.
        let spin_deadline = Instant::now() + Duration::from_secs(2);
        while q.stats().backpressure_waits == 0 && Instant::now() < spin_deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(q.stats().backpressure_waits, 1);
        assert!(done_rx.try_recv().is_err(), "reader must stay paused above low-water");

        // Drain 1 item -> bulk_bytes drops to 800 (<= low_water) -> wakes reader immediately.
        assert_eq!(q.recv_bulk(), Some(1));
        assert_eq!(
            done_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("waiter must wake once bulk_bytes <= low_water"),
            true
        );
        waiter.join().unwrap();
        assert_eq!(q.stats().bulk_bytes, 800);
        assert_eq!(q.stats().high_water_bytes, 1_600);
    }

    #[test]
    fn f05_dedicated_priority_lane_dispatches_while_bulk_lane_is_busy_and_flush_waits_for_priority_idle() {
        let q: HostDispatchQueue<u32> = HostDispatchQueue::new();
        assert!(q.push_bulk_weighted(10, 4096));
        assert!(q.push_priority_weighted(99, 128));

        // Simulate bulk thread currently busy encoding item 10: priority lane MUST still
        // pop item 99 immediately without waiting for the bulk thread to finish.
        let bulk_item = q.recv_bulk().expect("bulk item");
        assert_eq!(bulk_item, 10);
        let (prio_item, flight_guard) = q.recv_priority().expect("priority item");
        assert_eq!(prio_item, 99);

        // `wait_priority_idle` (used by Cmd::Flush) waits until `flight_guard` drops.
        let q_flush = q.clone();
        let (flushed_tx, flushed_rx) = std::sync::mpsc::channel::<()>();
        let flush_waiter = std::thread::spawn(move || {
            q_flush.wait_priority_idle();
            let _ = flushed_tx.send(());
        });
        std::thread::sleep(Duration::from_millis(15));
        assert!(
            flushed_rx.try_recv().is_err(),
            "wait_priority_idle must wait while priority control command is in flight"
        );
        drop(flight_guard);
        flushed_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("wait_priority_idle must complete once priority flight finishes");
        flush_waiter.join().unwrap();
        q.stop();
        assert!(q.recv_priority().is_none());
        assert!(q.recv_bulk().is_none());
    }
}
