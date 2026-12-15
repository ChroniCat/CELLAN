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

struct DispatchInner<T> {
    priority: VecDeque<T>,
    bulk: VecDeque<T>,
    stopped: bool,
}

/// Two-lane host command dispatch queue (`priority` strictly drained before `bulk`).
///
/// Cloning shares the same underlying queue without requiring `T: Clone`.
pub(crate) struct HostDispatchQueue<T> {
    inner: Arc<(Mutex<DispatchInner<T>>, Condvar)>,
}

impl<T> Clone for HostDispatchQueue<T> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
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
            inner: Arc::new((
                Mutex::new(DispatchInner {
                    priority: VecDeque::new(),
                    bulk: VecDeque::new(),
                    stopped: false,
                }),
                Condvar::new(),
            )),
        }
    }

    /// Enqueues a high-priority control command (e.g. `LockOk`, `LockDeny`, unicast reject).
    /// Returns `false` if the queue has been stopped.
    pub(crate) fn push_priority(&self, item: T) -> bool {
        let (lock, cvar) = &*self.inner;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        if g.stopped {
            return false;
        }
        g.priority.push_back(item);
        cvar.notify_one();
        true
    }

    /// Enqueues a normal/bulk command (cell/style batches, `LockRelease`, `Flush`, etc.).
    /// Returns `false` if the queue has been stopped.
    pub(crate) fn push_bulk(&self, item: T) -> bool {
        let (lock, cvar) = &*self.inner;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        if g.stopped {
            return false;
        }
        g.bulk.push_back(item);
        cvar.notify_one();
        true
    }

    /// Blocks until the next item is available, ALWAYS popping from `priority` ahead of `bulk`.
    ///
    /// Returns `None` once [`Self::stop`] has been called and both lanes are completely drained,
    /// ensuring any `Flush` barrier queued prior to `stop()` is delivered before exit.
    pub(crate) fn recv_next(&self) -> Option<T> {
        let (lock, cvar) = &*self.inner;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(item) = g.priority.pop_front() {
                return Some(item);
            }
            if let Some(item) = g.bulk.pop_front() {
                return Some(item);
            }
            if g.stopped {
                return None;
            }
            g = cvar.wait(g).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Non-blocking pop, ALWAYS preferring `priority` over `bulk`.
    #[allow(dead_code)]
    pub(crate) fn try_recv_next(&self) -> Option<T> {
        let (lock, _) = &*self.inner;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        g.priority.pop_front().or_else(|| g.bulk.pop_front())
    }

    /// Marks the queue stopped (rejecting new pushes) and wakes any waiting receiver.
    /// Already-queued items remain drainable via [`Self::recv_next`] until empty.
    pub(crate) fn stop(&self) {
        let (lock, cvar) = &*self.inner;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        g.stopped = true;
        cvar.notify_all();
    }

    /// Drops all currently queued items from both lanes (useful on forced transport teardown
    /// to release any queued flush guards immediately).
    #[allow(dead_code)]
    pub(crate) fn clear(&self) {
        let (lock, cvar) = &*self.inner;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        g.priority.clear();
        g.bulk.clear();
        cvar.notify_all();
    }

    /// Atomically stops the queue and drops all unread items from both lanes.
    #[allow(dead_code)]
    pub(crate) fn stop_and_clear(&self) {
        let (lock, cvar) = &*self.inner;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        g.stopped = true;
        g.priority.clear();
        g.bulk.clear();
        cvar.notify_all();
    }

    #[allow(dead_code)]
    pub(crate) fn is_stopped(&self) -> bool {
        self.inner.0.lock().unwrap_or_else(|e| e.into_inner()).stopped
    }

    #[cfg(test)]
    pub(crate) fn lens(&self) -> (usize, usize) {
        let g = self.inner.0.lock().unwrap_or_else(|e| e.into_inner());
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
}
