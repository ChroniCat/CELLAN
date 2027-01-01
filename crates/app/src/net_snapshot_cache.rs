//! Host-side streaming single-flight snapshot cache and protocol-profiled
//! snapshot frame builders (Cells, Styles, Merges) for Gen 8 / Gen 7 / legacy peers.
//!
//! When multiple peers join concurrently at the same `(kind, seed_gen, rev, profile)`,
//! only one leader runs the snapshot builder; every produced `Arc<PreparedPayload>`
//! chunk is appended to a shared in-flight buffer and broadcast via `Condvar`, so
//! followers begin forwarding chunk 0 immediately with zero duplicate iteration,
//! encoding, or compression.

use crate::net_sort::Grid;
use sheetcore::style::CellStyle;
use sheetcore::sync::{BaselineBook, Msg, Op, ProtocolCapabilities};
use sheetcore::wire::{PreparedPayload, WireCompression};
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

pub(crate) const MAX_SNAPSHOT_CACHE_BYTES: usize = 64 * 1024 * 1024;
pub(crate) const SNAPSHOT_CACHE_IDLE_TTL: Duration = Duration::from_secs(120);
pub(crate) const SNAPSHOT_V8_STYLE_REFS_CHUNK: usize = 32_768;
pub(crate) const SNAPSHOT_COMPACT_V7_PALETTE_STYLE_CHUNK: usize = 16_384;
pub(crate) const SNAPSHOT_V8_MERGE_CHUNK: usize = 4_096;

const MAX_LINE: usize = 64 * 1024 * 1024;
const MAX_PLAIN_LINE: usize = MAX_LINE / 4 * 3 - 64;
const SNAPSHOT_STYLE_CHUNK: usize = 1_024;
const SNAPSHOT_JSON_PALETTE_STYLE_CHUNK: usize = SNAPSHOT_STYLE_CHUNK * 2;
const SNAPSHOT_COMPACT_OP_CHUNK: usize = 8_192;
const SNAPSHOT_COMPACT_V7_MAX_PALETTE_PER_CHUNK: usize = 4_096;
const MAX_PROFILES_PER_KIND: usize = 2;

#[inline]
fn lock_unpoison<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum SnapshotProfile {
    CompactV8Lz4,
    CompactV7Deflate,
    JsonLz4,
    JsonDeflate,
    JsonLegacyDeflate,
}

impl SnapshotProfile {
    #[inline]
    pub(crate) const fn from_caps(caps: &ProtocolCapabilities) -> Self {
        if caps.supports_compact_perf_v8() {
            Self::CompactV8Lz4
        } else if caps.uses_compact_v3() {
            Self::CompactV7Deflate
        } else if caps.supports_lz4_v3() && caps.palette_styles {
            Self::JsonLz4
        } else if caps.palette_styles {
            Self::JsonDeflate
        } else {
            Self::JsonLegacyDeflate
        }
    }

    #[inline]
    pub(crate) const fn compression(self) -> WireCompression {
        match self {
            Self::CompactV8Lz4 | Self::JsonLz4 => WireCompression::Lz4,
            Self::CompactV7Deflate | Self::JsonDeflate | Self::JsonLegacyDeflate => {
                WireCompression::Deflate
            }
        }
    }

    #[inline]
    pub(crate) const fn is_compact(self) -> bool {
        matches!(self, Self::CompactV8Lz4 | Self::CompactV7Deflate)
    }

    #[inline]
    pub(crate) const fn supports_merge_snapshot(self) -> bool {
        matches!(self, Self::CompactV8Lz4 | Self::JsonLz4)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum SnapshotKind {
    Cells,
    Styles,
    Merges,
    AxisStyles,
    AxisStylesLegacy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct SnapshotCacheKey {
    pub kind: SnapshotKind,
    pub seed_gen: u64,
    pub rev: u64,
    pub profile: SnapshotProfile,
}

struct InFlightState {
    chunks: Vec<Arc<PreparedPayload>>,
    bytes: usize,
    followers: usize,
    finished: bool,
    aborted: bool,
}

struct InFlightChunks {
    state: Mutex<InFlightState>,
    cvar: Condvar,
}

impl InFlightChunks {
    fn new() -> Self {
        Self {
            state: Mutex::new(InFlightState {
                chunks: Vec::new(),
                bytes: 0,
                followers: 0,
                finished: false,
                aborted: false,
            }),
            cvar: Condvar::new(),
        }
    }
}

struct CachedSnapshotEntry {
    key: SnapshotCacheKey,
    chunks: Arc<[Arc<PreparedPayload>]>,
    bytes: usize,
    last_used: Instant,
}

struct SnapshotCacheState {
    max_bytes: usize,
    idle_ttl: Duration,
    entries: HashMap<SnapshotCacheKey, CachedSnapshotEntry>,
    in_flight: HashMap<SnapshotCacheKey, Arc<InFlightChunks>>,
    total_bytes: usize,
}

impl Default for SnapshotCacheState {
    fn default() -> Self {
        Self::with_limits(MAX_SNAPSHOT_CACHE_BYTES, SNAPSHOT_CACHE_IDLE_TTL)
    }
}

impl SnapshotCacheState {
    fn with_limits(max_bytes: usize, idle_ttl: Duration) -> Self {
        Self {
            max_bytes,
            idle_ttl,
            entries: HashMap::new(),
            in_flight: HashMap::new(),
            total_bytes: 0,
        }
    }

    fn remove_entry_locked(&mut self, key: &SnapshotCacheKey) {
        if let Some(removed) = self.entries.remove(key) {
            self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
        }
    }

    fn take_expired_locked(&mut self, now: Instant) -> Vec<CachedSnapshotEntry> {
        let ttl = self.idle_ttl;
        let expired_keys: Vec<SnapshotCacheKey> = self
            .entries
            .iter()
            .filter_map(|(&k, entry)| {
                (now.saturating_duration_since(entry.last_used) >= ttl).then_some(k)
            })
            .collect();
        let mut evicted = Vec::with_capacity(expired_keys.len());
        for k in expired_keys {
            if let Some(removed) = self.entries.remove(&k) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
                evicted.push(removed);
            }
        }
        evicted
    }

    fn evict_expired_locked(&mut self, now: Instant) {
        let _ = self.take_expired_locked(now);
    }

    fn insert_completed_locked(
        &mut self,
        key: SnapshotCacheKey,
        chunks: Arc<[Arc<PreparedPayload>]>,
        bytes: usize,
        now: Instant,
    ) {
        self.evict_expired_locked(now);

        // If a newer seed_gen or rev for this kind is already cached, do not replace it
        // with an older completed build.
        let superseded = self.entries.values().any(|entry| {
            entry.key.seed_gen > key.seed_gen
                || (entry.key.kind == key.kind
                    && entry.key.seed_gen == key.seed_gen
                    && entry.key.rev > key.rev)
        });
        if superseded {
            return;
        }

        // Evict entries from older seed generations and older revisions of the same kind.
        let stale_keys: Vec<SnapshotCacheKey> = self
            .entries
            .keys()
            .copied()
            .filter(|existing| {
                existing.seed_gen < key.seed_gen
                    || (existing.kind == key.kind
                        && existing.seed_gen == key.seed_gen
                        && existing.rev < key.rev)
            })
            .collect();
        for stale in stale_keys {
            self.remove_entry_locked(&stale);
        }

        // Remove any prior copy of the exact key before checking caps.
        self.remove_entry_locked(&key);

        // Oversized entries still shared across in-flight followers, but are not pinned in cache.
        if bytes > self.max_bytes {
            return;
        }

        // Keep at most `MAX_PROFILES_PER_KIND` active profiles per `SnapshotKind`.
        loop {
            let same_kind_count = self
                .entries
                .keys()
                .filter(|existing| existing.kind == key.kind)
                .count();
            if same_kind_count < MAX_PROFILES_PER_KIND {
                break;
            }
            let oldest_same_kind = self
                .entries
                .values()
                .filter(|entry| entry.key.kind == key.kind)
                .min_by_key(|entry| entry.last_used)
                .map(|entry| entry.key);
            if let Some(evict_key) = oldest_same_kind {
                self.remove_entry_locked(&evict_key);
            } else {
                break;
            }
        }

        // Enforce the global hard memory ceiling via global LRU eviction.
        while self.total_bytes.saturating_add(bytes) > self.max_bytes {
            let oldest = self
                .entries
                .values()
                .min_by_key(|entry| entry.last_used)
                .map(|entry| entry.key);
            if let Some(evict_key) = oldest {
                self.remove_entry_locked(&evict_key);
            } else {
                break;
            }
        }

        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.entries.insert(
            key,
            CachedSnapshotEntry {
                key,
                chunks,
                bytes,
                last_used: now,
            },
        );
    }
}

/// Lock ordering invariant (strict, deadlock-free):
/// Always acquire `HostSnapshotCache::inner` BEFORE `InFlightChunks::state`,
/// and NEVER acquire either lock while invoking `build_fn` or `on_chunk`.
#[derive(Clone)]
pub(crate) struct HostSnapshotCache {
    inner: Arc<Mutex<SnapshotCacheState>>,
}

impl Default for HostSnapshotCache {
    fn default() -> Self {
        Self::new()
    }
}

struct FollowerGuard {
    flight: Arc<InFlightChunks>,
}

impl Drop for FollowerGuard {
    fn drop(&mut self) {
        let mut st = lock_unpoison(&self.flight.state);
        st.followers = st.followers.saturating_sub(1);
    }
}

struct LeaderGuard<'a> {
    cache: &'a HostSnapshotCache,
    key: SnapshotCacheKey,
    flight: Arc<InFlightChunks>,
    completed: bool,
}

impl Drop for LeaderGuard<'_> {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        let mut cache_state = lock_unpoison(&self.cache.inner);
        if cache_state
            .in_flight
            .get(&self.key)
            .is_some_and(|cur| Arc::ptr_eq(cur, &self.flight))
        {
            cache_state.in_flight.remove(&self.key);
        }
        let mut st = lock_unpoison(&self.flight.state);
        st.aborted = true;
        self.flight.cvar.notify_all();
    }
}

enum LookupOutcome {
    Hit(Arc<[Arc<PreparedPayload>]>),
    Follow(Arc<InFlightChunks>),
    Lead(Arc<InFlightChunks>),
}

/// Outcome of a non-blocking chunk delivery attempt during leader snapshot construction (F34).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TryEmitOutcome {
    Sent,
    Full,
    Disconnected,
}

impl HostSnapshotCache {
    pub(crate) fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(SnapshotCacheState::default())),
        }
    }

    pub(crate) fn with_limits(max_bytes: usize, idle_ttl: Duration) -> Self {
        Self {
            inner: Arc::new(Mutex::new(SnapshotCacheState::with_limits(
                max_bytes, idle_ttl,
            ))),
        }
    }

    /// Stream cached chunks for `key`, join an in-flight leader's stream, or lead a new build.
    ///
    /// Returns `false` if `on_chunk` aborted early (or if an in-flight leader panicked).
    /// If the leader's own `on_chunk` returns `false`, the leader still completes `build_fn`
    /// and notifies all waiting followers via RAII so followers never hang.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn stream_or_build<F, S>(
        &self,
        key: SnapshotCacheKey,
        build_fn: F,
        mut on_chunk: S,
    ) -> bool
    where
        F: FnOnce(&mut dyn FnMut(Arc<PreparedPayload>)),
        S: FnMut(Arc<PreparedPayload>) -> bool,
    {
        self.stream_or_build_inner(key, build_fn, |chunk, _nonblocking| {
            if on_chunk(chunk) {
                TryEmitOutcome::Sent
            } else {
                TryEmitOutcome::Disconnected
            }
        })
    }

    /// Variant of [`Self::stream_or_build`] for bounded intro channels (F34):
    /// - During `build_fn`, the leader only calls non-blocking `try_on_leader_chunk` and
    ///   tracks `leader_sent_idx`. Once the leader's channel fills (`TryEmitOutcome::Full`),
    ///   `build_fn` keeps producing and waking followers at full speed without blocking on
    ///   the leader's TCP write rate.
    /// - After `build_fn` finishes and both cache/flight locks are released, the leader
    ///   drains `chunks[leader_sent_idx..]` via blocking `on_chunk`.
    /// - Cache hits and followers directly use `on_chunk`.
    pub(crate) fn stream_or_build_with_try_leader<F, T, S>(
        &self,
        key: SnapshotCacheKey,
        build_fn: F,
        mut try_on_leader_chunk: T,
        mut on_chunk: S,
    ) -> bool
    where
        F: FnOnce(&mut dyn FnMut(Arc<PreparedPayload>)),
        T: FnMut(Arc<PreparedPayload>) -> TryEmitOutcome,
        S: FnMut(Arc<PreparedPayload>) -> bool,
    {
        self.stream_or_build_inner(key, build_fn, |chunk, nonblocking| {
            if nonblocking {
                try_on_leader_chunk(chunk)
            } else if on_chunk(chunk) {
                TryEmitOutcome::Sent
            } else {
                TryEmitOutcome::Disconnected
            }
        })
    }

    fn stream_or_build_inner<F, E>(
        &self,
        key: SnapshotCacheKey,
        build_fn: F,
        mut emit_chunk: E,
    ) -> bool
    where
        F: FnOnce(&mut dyn FnMut(Arc<PreparedPayload>)),
        E: FnMut(Arc<PreparedPayload>, bool) -> TryEmitOutcome,
    {
        let now = Instant::now();
        let outcome = {
            let mut state = lock_unpoison(&self.inner);
            state.evict_expired_locked(now);
            if let Some(entry) = state.entries.get_mut(&key) {
                entry.last_used = now;
                LookupOutcome::Hit(Arc::clone(&entry.chunks))
            } else if let Some(flight) = state.in_flight.get(&key) {
                let flight = Arc::clone(flight);
                {
                    let mut st = lock_unpoison(&flight.state);
                    st.followers = st.followers.saturating_add(1);
                    #[cfg(test)]
                    flight.cvar.notify_all();
                }
                LookupOutcome::Follow(flight)
            } else {
                let flight = Arc::new(InFlightChunks::new());
                state.in_flight.insert(key, Arc::clone(&flight));
                LookupOutcome::Lead(flight)
            }
        };

        match outcome {
            LookupOutcome::Hit(chunks) => {
                for chunk in chunks.iter() {
                    if emit_chunk(Arc::clone(chunk), false) != TryEmitOutcome::Sent {
                        return false;
                    }
                }
                true
            }
            LookupOutcome::Follow(flight) => {
                let _follower_guard = FollowerGuard {
                    flight: Arc::clone(&flight),
                };
                let mut next_idx = 0usize;
                loop {
                    let (batch, done, aborted) = {
                        let mut st = lock_unpoison(&flight.state);
                        while next_idx >= st.chunks.len() && !st.finished && !st.aborted {
                            st = flight.cvar.wait(st).unwrap_or_else(|e| e.into_inner());
                        }
                        let batch = st.chunks[next_idx..].to_vec();
                        next_idx += batch.len();
                        (batch, st.finished, st.aborted)
                    };
                    for chunk in batch {
                        if emit_chunk(chunk, false) != TryEmitOutcome::Sent {
                            return false;
                        }
                    }
                    if done {
                        return true;
                    }
                    if aborted {
                        return false;
                    }
                }
            }
            LookupOutcome::Lead(flight) => {
                let mut leader_guard = LeaderGuard {
                    cache: self,
                    key,
                    flight: Arc::clone(&flight),
                    completed: false,
                };
                let mut leader_alive = true;
                let mut leader_backpressured = false;
                let mut leader_sent_idx = 0usize;
                {
                    let mut emit = |chunk: Arc<PreparedPayload>| {
                        let chunk_bytes = chunk.payload_len();
                        {
                            let mut st = lock_unpoison(&flight.state);
                            st.chunks.push(Arc::clone(&chunk));
                            st.bytes = st.bytes.saturating_add(chunk_bytes);
                            flight.cvar.notify_all();
                        }
                        if leader_alive && !leader_backpressured {
                            match emit_chunk(chunk, true) {
                                TryEmitOutcome::Sent => {
                                    leader_sent_idx += 1;
                                }
                                TryEmitOutcome::Full => {
                                    leader_backpressured = true;
                                }
                                TryEmitOutcome::Disconnected => {
                                    leader_alive = false;
                                }
                            }
                        }
                    };
                    build_fn(&mut emit);
                }
                let leader_tail: Option<Vec<Arc<PreparedPayload>>> = {
                    let mut cache_state = lock_unpoison(&self.inner);
                    let still_current = cache_state
                        .in_flight
                        .get(&key)
                        .is_some_and(|cur| Arc::ptr_eq(cur, &flight));
                    if still_current {
                        cache_state.in_flight.remove(&key);
                    }
                    let (cacheable, tail) = {
                        let mut st = lock_unpoison(&flight.state);
                        st.finished = true;
                        flight.cvar.notify_all();
                        leader_guard.completed = true;
                        let cacheable = if still_current && st.bytes <= cache_state.max_bytes {
                            Some((Arc::from(st.chunks.as_slice()), st.bytes))
                        } else {
                            None
                        };
                        let tail = (leader_alive && leader_sent_idx < st.chunks.len())
                            .then(|| st.chunks[leader_sent_idx..].to_vec());
                        (cacheable, tail)
                    };
                    if let Some((chunks, bytes)) = cacheable {
                        cache_state.insert_completed_locked(key, chunks, bytes, Instant::now());
                    }
                    tail
                };
                if let Some(tail) = leader_tail {
                    for chunk in tail {
                        if emit_chunk(chunk, false) != TryEmitOutcome::Sent {
                            return false;
                        }
                    }
                }
                leader_alive
            }
        }
    }

    /// Clear all cached snapshot entries and detach active flights from future lookups.
    pub(crate) fn clear(&self) {
        let mut state = lock_unpoison(&self.inner);
        state.entries.clear();
        state.in_flight.clear();
        state.total_bytes = 0;
    }

    /// Evict entries whose idle age has reached or exceeded the configured TTL,
    /// dropping evicted payload buffers outside the cache mutex.
    pub(crate) fn evict_expired(&self) -> usize {
        let evicted = {
            let mut state = lock_unpoison(&self.inner);
            if state.entries.is_empty() {
                return 0;
            }
            state.take_expired_locked(Instant::now())
        };
        let count = evicted.len();
        drop(evicted);
        count
    }

    #[cfg(test)]
    pub(crate) fn set_ttl_for_test(&self, idle_ttl: Duration) {
        lock_unpoison(&self.inner).idle_ttl = idle_ttl;
    }

    #[cfg(test)]
    pub(crate) fn wait_for_in_flight_followers(
        &self,
        key: SnapshotCacheKey,
        min_followers: usize,
        timeout: Duration,
    ) -> bool {
        let deadline = Instant::now() + timeout;
        let flight = loop {
            let found = lock_unpoison(&self.inner).in_flight.get(&key).cloned();
            if let Some(flight) = found {
                break flight;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(1));
        };
        let mut st = lock_unpoison(&flight.state);
        while st.followers < min_followers && !st.finished && !st.aborted {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let (g, _) = flight
                .cvar
                .wait_timeout(st, rem)
                .unwrap_or_else(|e| e.into_inner());
            st = g;
        }
        st.followers >= min_followers
    }

    /// Total prepared payload bytes currently retained in the cache.
    pub(crate) fn cached_bytes(&self) -> usize {
        lock_unpoison(&self.inner).total_bytes
    }
}

fn emit_cells_refs(
    refs: &[&Op],
    last: bool,
    profile: SnapshotProfile,
    emit: &mut dyn FnMut(Arc<PreparedPayload>),
) {
    if refs.is_empty() && !last {
        return;
    }
    let codec = profile.compression();
    if profile.is_compact() {
        let allow_utf16_tag = matches!(profile, SnapshotProfile::CompactV8Lz4);
        for raw in
            sheetcore::sync::encode_snapshot_chunk_ref_compact_frames(refs, last, allow_utf16_tag)
        {
            emit(sheetcore::wire::prepare_compact_payload_with_codec(raw, codec));
        }
    } else {
        let frame = sheetcore::sync::SnapshotChunkRef {
            t: "SnapshotChunk",
            ops: refs,
            last,
        };
        if let Ok(line) = serde_json::to_string(&frame) {
            emit(sheetcore::wire::prepare_payload_with_codec(&line, codec));
        }
    }
}

/// Build cell snapshot chunks from read-only `BaselineBook` + sparse `Grid<Op>` overlay.
///
/// When `mark_last == true`, the exact final emitted frame carries `last = true` (even if
/// Gen 7 UTF-16 isolation splits the final chunk into multiple frames, or if the snapshot is
/// empty). When `mark_last == false`, every chunk carries `last = false` so callers that send
/// trailing overlay/terminal frames (e.g. `shift_intro` + empty `Msg::Snapshot`) preserve exact
/// snapshot boundary ordering.
pub(crate) fn build_snapshot_cells_chunks(
    baseline: Option<&BaselineBook>,
    overlay: &Grid<Op>,
    profile: SnapshotProfile,
    mark_last: bool,
    emit: &mut dyn FnMut(Arc<PreparedPayload>),
) {
    let is_compact = profile.is_compact();
    let chunk_cap = if is_compact {
        SNAPSHOT_COMPACT_OP_CHUNK
    } else {
        sheetcore::sync::SNAPSHOT_CHUNK_OPS
    };
    let byte_cap = if is_compact {
        1024 * 1024
    } else {
        512 * 1024
    };
    let overlay_nonempty = overlay.range(..).next().is_some();
    let mut emitted_any = false;

    if let Some(base) = baseline {
        let mut chunk: Vec<Op> = Vec::with_capacity(chunk_cap.min(4096));
        let mut bytes = 0usize;
        for si in 0..base.sheet_count() {
            let sheet_has_overlay = overlay_nonempty
                && overlay
                    .range((si, 0, 0)..=(si, u32::MAX, u32::MAX))
                    .next()
                    .is_some();
            base.for_each_sheet_cell_try(si, |row, col, cell| {
                if sheet_has_overlay && overlay.get(&(si, row, col)).is_some() {
                    return true;
                }
                let op = Op {
                    sheet: si,
                    row,
                    col,
                    value: (&cell.value).into(),
                    formula: cell.formula.clone(),
                    ts: base.base_ts,
                    site: base.site,
                };
                let text_len = op.value.text_payload_len();
                let size = text_len + op.formula.as_deref().map_or(0, str::len) + 64;
                if !chunk.is_empty() && (chunk.len() >= chunk_cap || bytes + size > byte_cap) {
                    let refs: Vec<&Op> = chunk.iter().collect();
                    emit_cells_refs(&refs, false, profile, emit);
                    emitted_any = true;
                    chunk.clear();
                    bytes = 0;
                }
                bytes += size;
                chunk.push(op);
                true
            });
        }
        if !chunk.is_empty() {
            let refs: Vec<&Op> = chunk.iter().collect();
            let is_final = mark_last && !overlay_nonempty;
            emit_cells_refs(&refs, is_final, profile, emit);
            emitted_any = true;
        }
    }

    if overlay_nonempty {
        let mut refs: Vec<&Op> = Vec::with_capacity(chunk_cap.min(4096));
        let mut bytes = 0usize;
        for (_, op_arc) in overlay.range(..) {
            let op = op_arc.as_ref();
            let text_len = op.value.text_payload_len();
            let size = text_len + op.formula.as_deref().map_or(0, str::len) + 64;
            if !refs.is_empty() && (refs.len() >= chunk_cap || bytes + size > byte_cap) {
                emit_cells_refs(&refs, false, profile, emit);
                emitted_any = true;
                refs.clear();
                bytes = 0;
            }
            bytes += size;
            refs.push(op);
        }
        if !refs.is_empty() {
            emit_cells_refs(&refs, mark_last, profile, emit);
            emitted_any = true;
        }
    }

    if mark_last && !emitted_any {
        emit_cells_refs(&[], true, profile, emit);
    }
}

struct BoundedJsonCountWriter {
    written: usize,
    limit: usize,
    overflowed: bool,
}

impl std::io::Write for BoundedJsonCountWriter {
    #[inline]
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let next = self.written.saturating_add(data.len());
        if next > self.limit {
            self.overflowed = true;
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "json byte limit exceeded",
            ));
        }
        self.written = next;
        Ok(data.len())
    }

    #[inline]
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn json_len_within<T: serde::Serialize>(value: &T, limit: usize) -> Option<usize> {
    let mut w = BoundedJsonCountWriter {
        written: 0,
        limit,
        overflowed: false,
    };
    match serde_json::to_writer(&mut w, value) {
        Ok(()) => Some(w.written),
        Err(_) => None,
    }
}

fn compact_sub_style_palette(
    palette: &[CellStyle],
    items: &[(usize, u32, u32, u16)],
) -> (Vec<CellStyle>, Vec<(usize, u32, u32, u16)>) {
    let mut remap: Vec<u32> = vec![u32::MAX; palette.len()];
    let mut sub_pal: Vec<CellStyle> = Vec::new();
    let mut sub_items: Vec<(usize, u32, u32, u16)> = Vec::with_capacity(items.len());
    for &(si, r, c, idx) in items {
        let i = idx as usize;
        let Some(st) = palette.get(i) else {
            continue;
        };
        let mapped = if remap[i] != u32::MAX {
            remap[i] as u16
        } else {
            let next = u16::try_from(sub_pal.len()).expect("sub-palette index fits in u16");
            sub_pal.push(st.clone());
            remap[i] = u32::from(next);
            next
        };
        sub_items.push((si, r, c, mapped));
    }
    (sub_pal, sub_items)
}

fn emit_style_snapshot_json_split(
    items: &[(usize, u32, u32, CellStyle)],
    codec: WireCompression,
    emit: &mut dyn FnMut(Arc<PreparedPayload>),
) {
    let limit = sheetcore::sync::max_json_frame_bytes_for_tag("StyleSnapshot").min(MAX_PLAIN_LINE);
    let mut from = 0usize;
    while from < items.len() {
        let mut count = (items.len() - from).min(256);
        loop {
            let msg = Msg::StyleSnapshot {
                items: items[from..from + count].to_vec(),
            };
            if let Ok(line) = serde_json::to_string(&msg)
                && line.len() <= limit
            {
                emit(sheetcore::wire::prepare_payload_with_codec(&line, codec));
                from += count;
                break;
            }
            if count == 1 {
                from += 1;
                break;
            }
            count /= 2;
        }
    }
}

fn emit_style_palette_snapshot_bounded(
    pal: Vec<CellStyle>,
    it: Vec<(usize, u32, u32, u16)>,
    profile: SnapshotProfile,
    emit: &mut dyn FnMut(Arc<PreparedPayload>),
) {
    if it.is_empty() {
        return;
    }
    let codec = profile.compression();
    let max_snap_json =
        sheetcore::sync::max_json_frame_bytes_for_tag("StylePaletteSnapshot").min(MAX_PLAIN_LINE);
    if profile.is_compact() {
        let max_pal_json = sheetcore::sync::MAX_COMPACT_PALETTE_JSON_BYTES;
        if let Some(pal_json_len) = json_len_within(&pal, max_pal_json)
            && 1usize
                .saturating_add(4)
                .saturating_add(pal_json_len)
                .saturating_add(4)
                .saturating_add(it.len().saturating_mul(14))
                <= MAX_LINE
        {
            let msg = Msg::StylePaletteSnapshot {
                palette: pal,
                items: it,
            };
            let raw = sheetcore::sync::encode_msg_compact(&msg);
            let fits_wire = if raw.first() == Some(&sheetcore::sync::COMPACT_TAG_JSON) {
                raw.len().saturating_sub(1) <= max_snap_json && raw.len() <= MAX_LINE
            } else {
                raw.len() <= MAX_LINE
            };
            if fits_wire {
                emit(sheetcore::wire::prepare_compact_payload_with_codec(raw, codec));
                return;
            }
            let Msg::StylePaletteSnapshot { palette, items } = msg else {
                unreachable!()
            };
            if items.len() > 1 {
                let mid = items.len() / 2;
                let (lp, li) = compact_sub_style_palette(&palette, &items[..mid]);
                let (rp, ri) = compact_sub_style_palette(&palette, &items[mid..]);
                emit_style_palette_snapshot_bounded(lp, li, profile, emit);
                emit_style_palette_snapshot_bounded(rp, ri, profile, emit);
                return;
            }
            let expanded: Vec<(usize, u32, u32, CellStyle)> = items
                .into_iter()
                .filter_map(|(s, r, c, idx)| {
                    palette.get(idx as usize).map(|st| (s, r, c, st.clone()))
                })
                .collect();
            emit_style_snapshot_json_split(&expanded, codec, emit);
            return;
        }
        if it.len() > 1 {
            let mid = it.len() / 2;
            let (lp, li) = compact_sub_style_palette(&pal, &it[..mid]);
            let (rp, ri) = compact_sub_style_palette(&pal, &it[mid..]);
            emit_style_palette_snapshot_bounded(lp, li, profile, emit);
            emit_style_palette_snapshot_bounded(rp, ri, profile, emit);
            return;
        }
    }
    if let Ok(line) = serde_json::to_string(&Msg::StylePaletteSnapshot {
        palette: pal.clone(),
        items: it.clone(),
    }) && line.len() <= max_snap_json
    {
        emit(sheetcore::wire::prepare_payload_with_codec(&line, codec));
        return;
    }
    if it.len() > 1 {
        let mid = it.len() / 2;
        let (lp, li) = compact_sub_style_palette(&pal, &it[..mid]);
        let (rp, ri) = compact_sub_style_palette(&pal, &it[mid..]);
        emit_style_palette_snapshot_bounded(lp, li, profile, emit);
        emit_style_palette_snapshot_bounded(rp, ri, profile, emit);
        return;
    }
    let expanded: Vec<(usize, u32, u32, CellStyle)> = it
        .into_iter()
        .filter_map(|(s, r, c, idx)| pal.get(idx as usize).map(|st| (s, r, c, st.clone())))
        .collect();
    emit_style_snapshot_json_split(&expanded, codec, emit);
}

fn emit_style_palette_snapshot_prepared(
    palette: &mut Vec<CellStyle>,
    items: &mut Vec<(usize, u32, u32, u16)>,
    profile: SnapshotProfile,
    emit: &mut dyn FnMut(Arc<PreparedPayload>),
) {
    if items.is_empty() {
        palette.clear();
        return;
    }
    let pal = std::mem::take(palette);
    let it = std::mem::take(items);
    emit_style_palette_snapshot_bounded(pal, it, profile, emit);
}

fn flush_v8_style_palette_chunk(
    palette: &[CellStyle],
    sent_palette_len: &mut usize,
    items: &mut Vec<(usize, u32, u32, u16)>,
    emit: &mut dyn FnMut(Arc<PreparedPayload>),
) {
    if items.is_empty() {
        return;
    }
    if *sent_palette_len < palette.len() {
        let new_styles = &palette[*sent_palette_len..];
        for raw_def in sheetcore::sync::encode_style_palette_def_compact_frames(new_styles) {
            emit(sheetcore::wire::prepare_compact_payload_with_codec(
                raw_def,
                WireCompression::Lz4,
            ));
        }
        *sent_palette_len = palette.len();
    }
    let raw_refs = sheetcore::sync::encode_style_palette_refs_compact(items);
    emit(sheetcore::wire::prepare_compact_payload_with_codec(
        raw_refs,
        WireCompression::Lz4,
    ));
    items.clear();
}

struct ChunkedOverlayStyleEmitter {
    palette: Vec<CellStyle>,
    ptr_to_pal: HashMap<usize, u16>,
    hash_buckets: HashMap<u64, Vec<u16>>,
    items: Vec<(usize, u32, u32, u16)>,
    chunk_limit: usize,
    max_palette: usize,
    profile: SnapshotProfile,
}

impl ChunkedOverlayStyleEmitter {
    fn new(chunk_limit: usize, max_palette: usize, profile: SnapshotProfile) -> Self {
        Self {
            palette: Vec::new(),
            ptr_to_pal: HashMap::new(),
            hash_buckets: HashMap::new(),
            items: Vec::with_capacity(chunk_limit.min(4096)),
            chunk_limit,
            max_palette,
            profile,
        }
    }

    fn push(
        &mut self,
        si: usize,
        row: u32,
        col: u32,
        style: &Arc<CellStyle>,
        emit: &mut dyn FnMut(Arc<PreparedPayload>),
    ) {
        let ptr = Arc::as_ptr(style) as usize;
        let idx = if let Some(&id) = self.ptr_to_pal.get(&ptr) {
            id
        } else {
            let h = sheetcore::sync::cell_style_hash(style);
            let mut found = None;
            if let Some(cands) = self.hash_buckets.get(&h) {
                for &id in cands {
                    if &self.palette[id as usize] == style.as_ref() {
                        found = Some(id);
                        break;
                    }
                }
            }
            let id = match found {
                Some(id) => id,
                None => {
                    if self.palette.len() >= self.max_palette && !self.items.is_empty() {
                        self.flush(emit);
                    }
                    let id = u16::try_from(self.palette.len()).unwrap_or(u16::MAX);
                    if (id as usize) == self.palette.len() {
                        self.palette.push(style.as_ref().clone());
                        self.hash_buckets.entry(h).or_default().push(id);
                    }
                    id
                }
            };
            self.ptr_to_pal.insert(ptr, id);
            id
        };
        self.items.push((si, row, col, idx));
        if self.items.len() >= self.chunk_limit {
            self.flush(emit);
        }
    }

    fn flush(&mut self, emit: &mut dyn FnMut(Arc<PreparedPayload>)) {
        self.ptr_to_pal.clear();
        self.hash_buckets.clear();
        emit_style_palette_snapshot_prepared(&mut self.palette, &mut self.items, self.profile, emit);
    }
}

/// Build style snapshot chunks from read-only `BaselineBook` + sparse `Grid<CellStyle>` overlay.
///
/// - `CompactV8Lz4`: single streaming pass emitting incremental `StylePaletteDef` (`0x0B`) for
///   newly seen styles followed by `StylePaletteRefs` (`0x0C`, 32,768 items/chunk) with LZ4.
/// - `CompactV7Deflate`: Gen 7 compatible `StylePaletteSnapshot` (`0x06`, 16,384 items/chunk)
///   with Deflate.
/// - `JsonLz4` / `JsonDeflate`: JSON `StylePaletteSnapshot` (2,048 items/chunk).
/// - `JsonLegacyDeflate`: legacy JSON `StyleSnapshot` (1,024 items/chunk).
pub(crate) fn build_snapshot_styles_chunks(
    baseline: Option<&BaselineBook>,
    overlay: &Grid<CellStyle>,
    delta_styles: Option<&Grid<CellStyle>>,
    profile: SnapshotProfile,
    emit: &mut dyn FnMut(Arc<PreparedPayload>),
) {
    let overlay_nonempty = overlay.range(..).next().is_some();
    let delta_nonempty = delta_styles.is_some_and(|ds| ds.range(..).next().is_some());

    match profile {
        SnapshotProfile::CompactV8Lz4 => {
            const MAX_SHARED_PALETTE: usize = u16::MAX as usize + 1;
            let mut palette: Vec<CellStyle> = Vec::new();
            let mut sent_palette_len = 0usize;
            let mut items: Vec<(usize, u32, u32, u16)> = Vec::with_capacity(4096);

            if let Some(base) = baseline {
                let mut base_id_to_pal: Vec<u32> = vec![u32::MAX; base.styles.len()];
                for si in 0..base.sheet_count() {
                    let sheet_has_overlay = overlay_nonempty
                        && overlay
                            .range((si, 0, 0)..=(si, u32::MAX, u32::MAX))
                            .next()
                            .is_some();
                    let sheet_has_delta = delta_nonempty
                        && delta_styles.is_some_and(|ds| {
                            ds.range((si, 0, 0)..=(si, u32::MAX, u32::MAX))
                                .next()
                                .is_some()
                        });
                    // Preserve explicit `sid == 0` entries (they mask row/column default styles),
                    // while skipping any cell superseded by `overlay` or cleared in `delta_styles`.
                    base.for_each_sheet_style_try(si, |row, col, id| {
                        if (sheet_has_overlay && overlay.get(&(si, row, col)).is_some())
                            || (sheet_has_delta
                                && delta_styles.is_some_and(|ds| ds.get(&(si, row, col)).is_some()))
                        {
                            return true;
                        }
                        let id_idx = id as usize;
                        if id_idx >= base_id_to_pal.len() {
                            base_id_to_pal.resize(id_idx + 1, u32::MAX);
                        }
                        let pal_idx = if base_id_to_pal[id_idx] != u32::MAX {
                            base_id_to_pal[id_idx] as u16
                        } else {
                            let idx = u16::try_from(palette.len())
                                .expect("StyleTable IDs fit within u16");
                            palette.push(base.styles.get(id).clone());
                            base_id_to_pal[id_idx] = u32::from(idx);
                            idx
                        };
                        items.push((si, row, col, pal_idx));
                        if items.len() >= SNAPSHOT_V8_STYLE_REFS_CHUNK {
                            flush_v8_style_palette_chunk(
                                &palette,
                                &mut sent_palette_len,
                                &mut items,
                                emit,
                            );
                        }
                        true
                    });
                }
            }

            if overlay_nonempty {
                let mut ptr_to_pal: HashMap<usize, u16> = HashMap::new();
                let mut hash_buckets: HashMap<u64, Vec<u16>> =
                    HashMap::with_capacity(palette.len());
                for (idx, st) in palette.iter().enumerate() {
                    let h = sheetcore::sync::cell_style_hash(st);
                    hash_buckets.entry(h).or_default().push(idx as u16);
                }
                let mut overflow_emitter: Option<ChunkedOverlayStyleEmitter> = None;

                for (&(si, row, col), style) in overlay.range(..) {
                    let ptr = Arc::as_ptr(style) as usize;
                    let resolved = if let Some(&id) = ptr_to_pal.get(&ptr) {
                        Some(id)
                    } else {
                        let h = sheetcore::sync::cell_style_hash(style);
                        let mut found = None;
                        if let Some(cands) = hash_buckets.get(&h) {
                            for &id in cands {
                                if &palette[id as usize] == style.as_ref() {
                                    found = Some(id);
                                    break;
                                }
                            }
                        }
                        if let Some(id) = found {
                            ptr_to_pal.insert(ptr, id);
                            Some(id)
                        } else if palette.len() < MAX_SHARED_PALETTE {
                            let id = palette.len() as u16;
                            palette.push(style.as_ref().clone());
                            hash_buckets.entry(h).or_default().push(id);
                            ptr_to_pal.insert(ptr, id);
                            Some(id)
                        } else {
                            None
                        }
                    };

                    if let Some(pal_idx) = resolved {
                        items.push((si, row, col, pal_idx));
                        if items.len() >= SNAPSHOT_V8_STYLE_REFS_CHUNK {
                            flush_v8_style_palette_chunk(
                                &palette,
                                &mut sent_palette_len,
                                &mut items,
                                emit,
                            );
                        }
                    } else {
                        flush_v8_style_palette_chunk(
                            &palette,
                            &mut sent_palette_len,
                            &mut items,
                            emit,
                        );
                        overflow_emitter
                            .get_or_insert_with(|| {
                                ChunkedOverlayStyleEmitter::new(
                                    SNAPSHOT_COMPACT_V7_PALETTE_STYLE_CHUNK,
                                    SNAPSHOT_COMPACT_V7_MAX_PALETTE_PER_CHUNK,
                                    SnapshotProfile::CompactV8Lz4,
                                )
                            })
                            .push(si, row, col, style, emit);
                    }
                }
                flush_v8_style_palette_chunk(&palette, &mut sent_palette_len, &mut items, emit);
                if let Some(mut extra) = overflow_emitter {
                    extra.flush(emit);
                }
            } else {
                flush_v8_style_palette_chunk(&palette, &mut sent_palette_len, &mut items, emit);
            }
        }
        SnapshotProfile::CompactV7Deflate
        | SnapshotProfile::JsonLz4
        | SnapshotProfile::JsonDeflate => {
            let chunk_limit = if profile == SnapshotProfile::CompactV7Deflate {
                SNAPSHOT_COMPACT_V7_PALETTE_STYLE_CHUNK
            } else {
                SNAPSHOT_JSON_PALETTE_STYLE_CHUNK
            };
            let max_palette = if profile == SnapshotProfile::CompactV7Deflate {
                SNAPSHOT_COMPACT_V7_MAX_PALETTE_PER_CHUNK
            } else {
                chunk_limit
            };

            if let Some(base) = baseline {
                let mut palette: Vec<CellStyle> = Vec::new();
                let mut id_to_pal: Vec<u32> = vec![u32::MAX; base.styles.len()];
                let mut used_ids: Vec<usize> = Vec::new();
                let mut items: Vec<(usize, u32, u32, u16)> =
                    Vec::with_capacity(chunk_limit.min(4096));

                for si in 0..base.sheet_count() {
                    let sheet_has_overlay = overlay_nonempty
                        && overlay
                            .range((si, 0, 0)..=(si, u32::MAX, u32::MAX))
                            .next()
                            .is_some();
                    let sheet_has_delta = delta_nonempty
                        && delta_styles.is_some_and(|ds| {
                            ds.range((si, 0, 0)..=(si, u32::MAX, u32::MAX))
                                .next()
                                .is_some()
                        });
                    base.for_each_sheet_style_try(si, |row, col, id| {
                        if (sheet_has_overlay && overlay.get(&(si, row, col)).is_some())
                            || (sheet_has_delta
                                && delta_styles.is_some_and(|ds| ds.get(&(si, row, col)).is_some()))
                        {
                            return true;
                        }
                        let id_idx = id as usize;
                        if id_idx >= id_to_pal.len() {
                            id_to_pal.resize(id_idx + 1, u32::MAX);
                        }
                        if id_to_pal[id_idx] == u32::MAX
                            && palette.len() >= max_palette
                            && !items.is_empty()
                        {
                            for used in used_ids.drain(..) {
                                id_to_pal[used] = u32::MAX;
                            }
                            emit_style_palette_snapshot_prepared(
                                &mut palette,
                                &mut items,
                                profile,
                                emit,
                            );
                        }
                        let pal_idx = if id_to_pal[id_idx] != u32::MAX {
                            id_to_pal[id_idx] as u16
                        } else {
                            let idx = palette.len() as u16;
                            palette.push(base.styles.get(id).clone());
                            id_to_pal[id_idx] = u32::from(idx);
                            used_ids.push(id_idx);
                            idx
                        };
                        items.push((si, row, col, pal_idx));
                        if items.len() >= chunk_limit {
                            for used in used_ids.drain(..) {
                                id_to_pal[used] = u32::MAX;
                            }
                            emit_style_palette_snapshot_prepared(
                                &mut palette,
                                &mut items,
                                profile,
                                emit,
                            );
                        }
                        true
                    });
                }
                emit_style_palette_snapshot_prepared(&mut palette, &mut items, profile, emit);
            }

            if overlay_nonempty {
                let mut emitter = ChunkedOverlayStyleEmitter::new(chunk_limit, max_palette, profile);
                for (&(si, row, col), style) in overlay.range(..) {
                    emitter.push(si, row, col, style, emit);
                }
                emitter.flush(emit);
            }
        }
        SnapshotProfile::JsonLegacyDeflate => {
            let mut buf: Vec<(usize, u32, u32, CellStyle)> =
                Vec::with_capacity(SNAPSHOT_STYLE_CHUNK);
            if let Some(base) = baseline {
                for si in 0..base.sheet_count() {
                    let sheet_has_overlay = overlay_nonempty
                        && overlay
                            .range((si, 0, 0)..=(si, u32::MAX, u32::MAX))
                            .next()
                            .is_some();
                    let sheet_has_delta = delta_nonempty
                        && delta_styles.is_some_and(|ds| {
                            ds.range((si, 0, 0)..=(si, u32::MAX, u32::MAX))
                                .next()
                                .is_some()
                        });
                    base.for_each_sheet_style_try(si, |row, col, id| {
                        if (sheet_has_overlay && overlay.get(&(si, row, col)).is_some())
                            || (sheet_has_delta
                                && delta_styles.is_some_and(|ds| ds.get(&(si, row, col)).is_some()))
                        {
                            return true;
                        }
                        buf.push((si, row, col, base.styles.get(id).clone()));
                        if buf.len() >= SNAPSHOT_STYLE_CHUNK {
                            emit_style_snapshot_json_split(&buf, WireCompression::Deflate, emit);
                            buf.clear();
                        }
                        true
                    });
                }
            }
            if overlay_nonempty {
                for (&(si, row, col), style) in overlay.range(..) {
                    buf.push((si, row, col, style.as_ref().clone()));
                    if buf.len() >= SNAPSHOT_STYLE_CHUNK {
                        emit_style_snapshot_json_split(&buf, WireCompression::Deflate, emit);
                        buf.clear();
                    }
                }
            }
            if !buf.is_empty() {
                emit_style_snapshot_json_split(&buf, WireCompression::Deflate, emit);
            }
        }
    }
}

/// Build merge snapshot chunks from a merge slice (`delta_merges`).
///
/// - `CompactV8Lz4`: batches up to 4,096 merges into `COMPACT_TAG_MERGE_SNAPSHOT` (`0x0D`) + LZ4.
/// - `JsonLz4`: batches up to 4,096 merges into JSON `Msg::MergeSnapshot` + LZ4.
/// - Gen 7 / legacy profiles: emits individual JSON `Msg::MergeOp` frames (`prepare_payload`).
pub(crate) fn build_snapshot_merges_chunks(
    merges: &[(usize, u32, u32, u32, u32, bool)],
    profile: SnapshotProfile,
    emit: &mut dyn FnMut(Arc<PreparedPayload>),
) {
    if merges.is_empty() {
        return;
    }
    if profile.supports_merge_snapshot() {
        let codec = profile.compression();
        for chunk in merges.chunks(SNAPSHOT_V8_MERGE_CHUNK) {
            if profile.is_compact() {
                let raw = sheetcore::sync::encode_merge_snapshot_compact(chunk);
                emit(sheetcore::wire::prepare_compact_payload_with_codec(raw, codec));
            } else if let Ok(line) = serde_json::to_string(&Msg::MergeSnapshot {
                items: chunk.to_vec(),
            }) {
                emit(sheetcore::wire::prepare_payload_with_codec(&line, codec));
            }
        }
        return;
    }
    for &(sheet, r1, c1, r2, c2, on) in merges {
        let msg = Msg::MergeOp {
            site: 0,
            sheet,
            ts: 0,
            r1,
            c1,
            r2,
            c2,
            on,
        };
        if let Ok(line) = serde_json::to_string(&msg) {
            emit(sheetcore::wire::prepare_payload(&line, true));
        }
    }
}

/// Build merge snapshot chunks directly from an iterator (e.g. watermark delta merge log slice)
/// without collecting the full merge list first.
pub(crate) fn build_snapshot_merges_iter<I>(
    merges: I,
    profile: SnapshotProfile,
    emit: &mut dyn FnMut(Arc<PreparedPayload>),
) where
    I: IntoIterator<Item = (usize, u32, u32, u32, u32, bool)>,
{
    if profile.supports_merge_snapshot() {
        let mut batch: Vec<(usize, u32, u32, u32, u32, bool)> = Vec::new();
        for item in merges {
            batch.push(item);
            if batch.len() >= SNAPSHOT_V8_MERGE_CHUNK {
                build_snapshot_merges_chunks(&batch, profile, emit);
                batch.clear();
            }
        }
        if !batch.is_empty() {
            build_snapshot_merges_chunks(&batch, profile, emit);
        }
    } else {
        for (sheet, r1, c1, r2, c2, on) in merges {
            let msg = Msg::MergeOp {
                site: 0,
                sheet,
                ts: 0,
                r1,
                c1,
                r2,
                c2,
                on,
            };
            if let Ok(line) = serde_json::to_string(&msg) {
                emit(sheetcore::wire::prepare_payload(&line, true));
            }
        }
    }
}

fn compact_axis_span_subpatch(
    palette: &[CellStyle],
    spans: &[(u32, u32, Option<u16>)],
    is_rows: bool,
) -> sheetcore::sync::AxisStyleSpanPatch {
    let mut remap: Vec<u32> = vec![u32::MAX; palette.len()];
    let mut sub_pal: Vec<CellStyle> = Vec::new();
    let mut sub_spans: Vec<(u32, u32, Option<u16>)> = Vec::with_capacity(spans.len());
    for &(lo, hi, idx_opt) in spans {
        let mapped = idx_opt.and_then(|idx| {
            let i = idx as usize;
            let st = palette.get(i)?;
            if remap[i] != u32::MAX {
                Some(remap[i] as u16)
            } else {
                let next = u16::try_from(sub_pal.len()).ok()?;
                sub_pal.push(st.clone());
                remap[i] = u32::from(next);
                Some(next)
            }
        });
        sub_spans.push((lo, hi, mapped));
    }
    if is_rows {
        sheetcore::sync::AxisStyleSpanPatch {
            palette: sub_pal,
            rows: sub_spans,
            cols: Vec::new(),
        }
    } else {
        sheetcore::sync::AxisStyleSpanPatch {
            palette: sub_pal,
            rows: Vec::new(),
            cols: sub_spans,
        }
    }
}

fn emit_axis_span_slice_bounded(
    sheet: usize,
    palette: &[CellStyle],
    spans: &[(u32, u32, Option<u16>)],
    is_rows: bool,
    limit: usize,
    codec: WireCompression,
    emit: &mut dyn FnMut(Arc<PreparedPayload>),
) {
    let mut from = 0usize;
    while from < spans.len() {
        let mut count = spans.len() - from;
        loop {
            let sub = compact_axis_span_subpatch(palette, &spans[from..from + count], is_rows);
            let msg = Msg::AxisStyleSpanSnapshot { sheet, patch: sub };
            if let Ok(line) = serde_json::to_string(&msg)
                && line.len() <= limit
            {
                emit(sheetcore::wire::prepare_payload_with_codec(&line, codec));
                from += count;
                break;
            }
            if count == 1 {
                from += 1;
                break;
            }
            count /= 2;
        }
    }
}

fn emit_legacy_axis_slice_bounded(
    sheet: usize,
    items: &[(u32, Option<CellStyle>)],
    is_rows: bool,
    limit: usize,
    codec: WireCompression,
    emit: &mut dyn FnMut(Arc<PreparedPayload>),
) {
    let mut from = 0usize;
    while from < items.len() {
        let mut count = items.len() - from;
        loop {
            let slice = items[from..from + count].to_vec();
            let patch = if is_rows {
                sheetcore::sync::AxisStylePatch {
                    rows: slice,
                    cols: Vec::new(),
                }
            } else {
                sheetcore::sync::AxisStylePatch {
                    rows: Vec::new(),
                    cols: slice,
                }
            };
            let msg = Msg::AxisStyleSnapshot { sheet, patch };
            if let Ok(line) = serde_json::to_string(&msg)
                && line.len() <= limit
            {
                emit(sheetcore::wire::prepare_payload_with_codec(&line, codec));
                from += count;
                break;
            }
            if count == 1 {
                from += 1;
                break;
            }
            count /= 2;
        }
    }
}

/// Cache `Msg::AxisStyleSpanSnapshot` for connections that negotiated style wire v1,
/// splitting oversized patches strictly within `max_json_frame_bytes_for_tag("AxisStyleSpanSnapshot")`
/// (16 MiB). Original Gen 9 and Gen 8 peers receive bounded `Msg::AxisStyleSnapshot` chunks
/// within `max_json_frame_bytes_for_tag("AxisStyleSnapshot")` (16 MiB).
pub(crate) fn build_snapshot_axis_styles_chunks(
    sheets: &[(usize, sheetcore::sync::AxisStyleSpanPatch)],
    profile: SnapshotProfile,
    use_span_wire: bool,
    emit: &mut dyn FnMut(Arc<PreparedPayload>),
) {
    const LEGACY_AXIS_STYLE_CHUNK_ENTRIES: usize = 2_048;
    let codec = profile.compression();
    let span_limit =
        sheetcore::sync::max_json_frame_bytes_for_tag("AxisStyleSpanSnapshot").min(MAX_PLAIN_LINE);
    let legacy_limit =
        sheetcore::sync::max_json_frame_bytes_for_tag("AxisStyleSnapshot").min(MAX_PLAIN_LINE);
    for (sheet, span_patch) in sheets {
        if span_patch.is_empty() {
            continue;
        }
        if use_span_wire {
            let msg = Msg::AxisStyleSpanSnapshot {
                sheet: *sheet,
                patch: span_patch.clone(),
            };
            if let Ok(line) = serde_json::to_string(&msg)
                && line.len() <= span_limit
            {
                emit(sheetcore::wire::prepare_payload_with_codec(&line, codec));
            } else {
                if !span_patch.rows.is_empty() {
                    emit_axis_span_slice_bounded(
                        *sheet,
                        &span_patch.palette,
                        &span_patch.rows,
                        true,
                        span_limit,
                        codec,
                        emit,
                    );
                }
                if !span_patch.cols.is_empty() {
                    emit_axis_span_slice_bounded(
                        *sheet,
                        &span_patch.palette,
                        &span_patch.cols,
                        false,
                        span_limit,
                        codec,
                        emit,
                    );
                }
            }
        } else {
            span_patch.for_each_legacy_chunk(LEGACY_AXIS_STYLE_CHUNK_ENTRIES, |legacy_chunk| {
                let msg = Msg::AxisStyleSnapshot {
                    sheet: *sheet,
                    patch: legacy_chunk,
                };
                if let Ok(line) = serde_json::to_string(&msg)
                    && line.len() <= legacy_limit
                {
                    emit(sheetcore::wire::prepare_payload_with_codec(&line, codec));
                } else {
                    let Msg::AxisStyleSnapshot { patch, .. } = msg else {
                        unreachable!()
                    };
                    if !patch.rows.is_empty() {
                        emit_legacy_axis_slice_bounded(
                            *sheet,
                            &patch.rows,
                            true,
                            legacy_limit,
                            codec,
                            emit,
                        );
                    }
                    if !patch.cols.is_empty() {
                        emit_legacy_axis_slice_bounded(
                            *sheet,
                            &patch.cols,
                            false,
                            legacy_limit,
                            codec,
                            emit,
                        );
                    }
                }
                true
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sheetcore::model::CellText;
    use sheetcore::sync::{
        COMPACT_TAG_JSON, COMPACT_TAG_MERGE_SNAPSHOT, COMPACT_TAG_SNAPSHOT_CHUNK,
        COMPACT_TAG_STYLE_PALETTE_DEF, COMPACT_TAG_STYLE_PALETTE_REFS,
        COMPACT_TAG_STYLE_PALETTE_SNAP, ValueWire, decode_msg_compact,
    };
    use sheetcore::{Cell, Sheet, Value, Workbook};
    use std::collections::BTreeMap;
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn make_payload(tag: &str, repeat: usize) -> Arc<PreparedPayload> {
        let s = format!("{tag}:{}", "x".repeat(repeat));
        sheetcore::wire::prepare_payload_with_codec(&s, WireCompression::None)
    }

    fn decode_prepared_msg(payload: &PreparedPayload) -> Msg {
        if payload.is_compact_bin() {
            let raw = payload.decode_compact_bytes().expect("decode compact bytes");
            decode_msg_compact(&raw).expect("decode compact Msg")
        } else {
            let plain = payload.decode_plain_bytes().expect("decode plain bytes");
            serde_json::from_slice(&plain).expect("decode JSON Msg")
        }
    }

    #[test]
    fn snapshot_cache_coalesces_10_concurrent_joiners_into_single_build_and_invalidates_on_mutation()
    {
        let cache = HostSnapshotCache::new();
        let key_v1 = SnapshotCacheKey {
            kind: SnapshotKind::Cells,
            seed_gen: 1,
            rev: 1,
            profile: SnapshotProfile::CompactV8Lz4,
        };
        let builds = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(Barrier::new(10));
        let chunk0_seen = Arc::new((Mutex::new(0usize), Condvar::new()));

        let mut handles = Vec::with_capacity(10);
        for _ in 0..10 {
            let c = cache.clone();
            let b = Arc::clone(&builds);
            let bar = Arc::clone(&barrier);
            let c0 = Arc::clone(&chunk0_seen);
            handles.push(std::thread::spawn(move || {
                bar.wait();
                let mut got = Vec::new();
                let ok = c.stream_or_build(
                    key_v1,
                    |emit| {
                        b.fetch_add(1, Ordering::SeqCst);
                        for idx in 0..5 {
                            emit(make_payload(&format!("chunk-{idx}"), 128));
                            if idx == 0 {
                                // Synchronize on all 9 followers subscribing and receiving chunk 0
                                // before producing the rest so coalescing is deterministic.
                                assert!(
                                    c.wait_for_in_flight_followers(
                                        key_v1,
                                        9,
                                        Duration::from_secs(3),
                                    ),
                                    "all 9 concurrent followers must subscribe to the same in-flight build"
                                );
                                let deadline = Instant::now() + Duration::from_secs(3);
                                let mut seen = lock_unpoison(&c0.0);
                                while *seen < 10 {
                                    let rem = deadline
                                        .checked_duration_since(Instant::now())
                                        .expect("all 10 joiners must receive chunk 0 while in-flight");
                                    seen = c0
                                        .1
                                        .wait_timeout(seen, rem)
                                        .unwrap_or_else(|e| e.into_inner())
                                        .0;
                                }
                            }
                        }
                    },
                    |chunk| {
                        got.push(chunk);
                        if got.len() == 1 {
                            let mut seen = lock_unpoison(&c0.0);
                            *seen += 1;
                            c0.1.notify_all();
                        }
                        true
                    },
                );
                assert!(ok);
                got
            }));
        }

        let results: Vec<Vec<Arc<PreparedPayload>>> = handles
            .into_iter()
            .map(|h| h.join().expect("joiner thread"))
            .collect();
        assert_eq!(
            builds.load(Ordering::SeqCst),
            1,
            "10 concurrent joiners must coalesce into exactly 1 snapshot build"
        );
        assert_eq!(results[0].len(), 5);
        for peer_chunks in &results[1..] {
            assert_eq!(peer_chunks.len(), results[0].len());
            for (a, b) in peer_chunks.iter().zip(results[0].iter()) {
                assert!(Arc::ptr_eq(a, b), "all joiners must share identical Arc chunks");
            }
        }
        let bytes_v1 = cache.cached_bytes();
        assert!(bytes_v1 > 0);

        // Sequential joiner #11 hits warm cache with 0 builds.
        let mut seq_chunks = Vec::new();
        let hit_ok = cache.stream_or_build(
            key_v1,
            |_| {
                builds.fetch_add(1, Ordering::SeqCst);
            },
            |chunk| {
                seq_chunks.push(chunk);
                true
            },
        );
        assert!(hit_ok);
        assert_eq!(builds.load(Ordering::SeqCst), 1);
        assert_eq!(seq_chunks.len(), 5);
        assert!(Arc::ptr_eq(&seq_chunks[0], &results[0][0]));

        // Mutation bumps `rev` -> invalidates v1 and builds v2 once.
        let key_v2 = SnapshotCacheKey { rev: 2, ..key_v1 };
        let mut v2_chunks = Vec::new();
        let v2_ok = cache.stream_or_build(
            key_v2,
            |emit| {
                builds.fetch_add(1, Ordering::SeqCst);
                emit(make_payload("v2-only", 64));
            },
            |chunk| {
                v2_chunks.push(chunk);
                true
            },
        );
        assert!(v2_ok);
        assert_eq!(builds.load(Ordering::SeqCst), 2);
        assert_eq!(v2_chunks.len(), 1);
        assert_eq!(
            cache.cached_bytes(),
            v2_chunks[0].payload_len(),
            "stale rev=1 entry must be evicted when rev=2 is inserted"
        );

        // Leader early abort must NOT hang waiting followers (100% barrier-synchronized).
        let key_v3 = SnapshotCacheKey { rev: 3, ..key_v1 };
        let leader_aborted = Arc::new(Barrier::new(2));
        let follower_got_chunk0 = Arc::new(Barrier::new(2));
        let c_leader = cache.clone();
        let b_aborted = Arc::clone(&leader_aborted);
        let b_got0 = Arc::clone(&follower_got_chunk0);
        let leader_h = std::thread::spawn(move || {
            let mut seen = 0usize;
            let ok = c_leader.stream_or_build(
                key_v3,
                |emit| {
                    emit(make_payload("abort-0", 64));
                    b_aborted.wait();
                    b_got0.wait();
                    emit(make_payload("abort-1", 64));
                },
                |_| {
                    seen += 1;
                    false // Leader's own peer disconnects after chunk 0.
                },
            );
            (ok, seen)
        });
        leader_aborted.wait();
        let mut follower_chunks = Vec::new();
        let follower_ok = cache.stream_or_build(
            key_v3,
            |_| panic!("follower must attach to leader's active flight"),
            |chunk| {
                follower_chunks.push(chunk);
                if follower_chunks.len() == 1 {
                    follower_got_chunk0.wait();
                }
                true
            },
        );
        let (leader_ok, leader_seen) = leader_h.join().expect("leader thread");
        assert!(!leader_ok, "aborted leader must report false");
        assert_eq!(leader_seen, 1, "aborted leader callback must not be invoked again");
        assert!(follower_ok, "waiting follower must complete cleanly");
        assert_eq!(follower_chunks.len(), 2);
    }

    #[test]
    fn snapshot_cache_preserves_style_cache_hit_across_value_only_edits_and_enforces_memory_cap() {
        let cap = 2_048usize;
        let cache = HostSnapshotCache::with_limits(cap, Duration::from_secs(120));

        let cells_r1 = SnapshotCacheKey {
            kind: SnapshotKind::Cells,
            seed_gen: 1,
            rev: 1,
            profile: SnapshotProfile::CompactV8Lz4,
        };
        let styles_r1 = SnapshotCacheKey {
            kind: SnapshotKind::Styles,
            seed_gen: 1,
            rev: 1,
            profile: SnapshotProfile::CompactV8Lz4,
        };

        let mut cells_builds = 0usize;
        let mut styles_builds = 0usize;
        let mut style_chunks_1 = Vec::new();

        assert!(cache.stream_or_build(
            cells_r1,
            |emit| {
                cells_builds += 1;
                emit(make_payload("cells-r1", 256));
            },
            |_| true,
        ));
        assert!(cache.stream_or_build(
            styles_r1,
            |emit| {
                styles_builds += 1;
                emit(make_payload("styles-r1", 256));
            },
            |chunk| {
                style_chunks_1.push(chunk);
                true
            },
        ));
        assert_eq!((cells_builds, styles_builds), (1, 1));

        // Value-only edit advances `cells_rev` (1 -> 2) while `styles_rev` stays at 1.
        let cells_r2 = SnapshotCacheKey { rev: 2, ..cells_r1 };
        assert!(cache.stream_or_build(
            cells_r2,
            |emit| {
                cells_builds += 1;
                emit(make_payload("cells-r2", 256));
            },
            |_| true,
        ));
        let mut style_chunks_2 = Vec::new();
        assert!(cache.stream_or_build(
            styles_r1,
            |_| {
                styles_builds += 1;
            },
            |chunk| {
                style_chunks_2.push(chunk);
                true
            },
        ));
        assert_eq!(cells_builds, 2);
        assert_eq!(
            styles_builds, 1,
            "Styles cache must remain hot across value-only edits"
        );
        assert!(Arc::ptr_eq(&style_chunks_1[0], &style_chunks_2[0]));

        // Max 2 active profiles per kind: adding a 3rd profile evicts the LRU profile.
        std::thread::sleep(Duration::from_millis(5));
        let styles_v7 = SnapshotCacheKey {
            profile: SnapshotProfile::CompactV7Deflate,
            ..styles_r1
        };
        assert!(cache.stream_or_build(
            styles_v7,
            |emit| {
                styles_builds += 1;
                emit(make_payload("styles-v7", 256));
            },
            |_| true,
        ));
        std::thread::sleep(Duration::from_millis(5));
        let styles_json = SnapshotCacheKey {
            profile: SnapshotProfile::JsonDeflate,
            ..styles_r1
        };
        assert!(cache.stream_or_build(
            styles_json,
            |emit| {
                styles_builds += 1;
                emit(make_payload("styles-json", 256));
            },
            |_| true,
        ));
        // `styles_r1` (oldest of 3 profiles for Styles) should have been evicted.
        assert!(cache.stream_or_build(
            styles_r1,
            |emit| {
                styles_builds += 1;
                emit(make_payload("styles-r1-rebuilt", 256));
            },
            |_| true,
        ));
        assert_eq!(styles_builds, 4);

        // Global memory cap enforcement: adding large entries evicts LRU to stay <= cap.
        for i in 0..6u64 {
            let k = SnapshotCacheKey {
                kind: SnapshotKind::Merges,
                seed_gen: 1,
                rev: i + 1,
                profile: if i % 2 == 0 {
                    SnapshotProfile::CompactV8Lz4
                } else {
                    SnapshotProfile::JsonLz4
                },
            };
            assert!(cache.stream_or_build(
                k,
                |emit| {
                    emit(make_payload(&format!("merge-{i}"), 900));
                },
                |_| true,
            ));
            assert!(
                cache.cached_bytes() <= cap,
                "cached_bytes {} exceeded hard cap {}",
                cache.cached_bytes(),
                cap
            );
        }

        // Oversized entry (> cap) still coalesces concurrent followers without pinning in cache.
        let oversized_key = SnapshotCacheKey {
            kind: SnapshotKind::Cells,
            seed_gen: 2,
            rev: 1,
            profile: SnapshotProfile::CompactV8Lz4,
        };
        let oversized_builds = Arc::new(AtomicUsize::new(0));
        let bar = Arc::new(Barrier::new(2));
        let chunk0_seen = Arc::new((Mutex::new(0usize), Condvar::new()));
        let mut hs = Vec::new();
        for _ in 0..2 {
            let c = cache.clone();
            let ob = Arc::clone(&oversized_builds);
            let b = Arc::clone(&bar);
            let c0 = Arc::clone(&chunk0_seen);
            hs.push(std::thread::spawn(move || {
                b.wait();
                let mut got = Vec::new();
                let ok = c.stream_or_build(
                    oversized_key,
                    |emit| {
                        ob.fetch_add(1, Ordering::SeqCst);
                        emit(make_payload("big-0", 1_500));
                        // Wait until the follower has actually subscribed to `in_flight` AND
                        // observed the first chunk before emitting the second chunk.
                        assert!(
                            c.wait_for_in_flight_followers(
                                oversized_key,
                                1,
                                Duration::from_secs(3),
                            ),
                            "follower must subscribe to in-flight oversized build"
                        );
                        let deadline = Instant::now() + Duration::from_secs(3);
                        let mut seen = lock_unpoison(&c0.0);
                        while *seen < 2 {
                            let rem = deadline
                                .checked_duration_since(Instant::now())
                                .expect("both readers must observe first chunk while build is in-flight");
                            seen = c0
                                .1
                                .wait_timeout(seen, rem)
                                .unwrap_or_else(|e| e.into_inner())
                                .0;
                        }
                        drop(seen);
                        emit(make_payload("big-1", 1_500));
                    },
                    |chunk| {
                        got.push(chunk);
                        if got.len() == 1 {
                            let mut seen = lock_unpoison(&c0.0);
                            *seen += 1;
                            c0.1.notify_all();
                        }
                        true
                    },
                );
                assert!(ok);
                got
            }));
        }
        let oversized_results: Vec<Vec<Arc<PreparedPayload>>> = hs
            .into_iter()
            .map(|h| h.join().expect("oversized joiner"))
            .collect();
        assert_eq!(oversized_results[0].len(), 2);
        assert_eq!(oversized_results[1].len(), 2);
        for (a, b) in oversized_results[0].iter().zip(oversized_results[1].iter()) {
            assert!(
                Arc::ptr_eq(a, b),
                "both readers must share the exact same Arc chunks from one in-flight build"
            );
        }
        assert_eq!(oversized_builds.load(Ordering::SeqCst), 1);
        assert!(cache.cached_bytes() <= cap);
        // Oversized entry was not pinned in cache, so next call rebuilds.
        assert!(cache.stream_or_build(
            oversized_key,
            |emit| {
                oversized_builds.fetch_add(1, Ordering::SeqCst);
                emit(make_payload("big-again", 3_000));
            },
            |_| true,
        ));
        assert_eq!(oversized_builds.load(Ordering::SeqCst), 2);
        assert!(cache.cached_bytes() <= cap);

        // clear() drops everything to 0 bytes.
        cache.clear();
        assert_eq!(cache.cached_bytes(), 0);

        // TTL eviction drops idle entries.
        let ttl_cache = HostSnapshotCache::with_limits(cap, Duration::from_millis(15));
        assert!(ttl_cache.stream_or_build(
            styles_r1,
            |emit| emit(make_payload("ttl", 128)),
            |_| true,
        ));
        assert!(ttl_cache.cached_bytes() > 0);
        std::thread::sleep(Duration::from_millis(30));
        ttl_cache.evict_expired();
        assert_eq!(ttl_cache.cached_bytes(), 0);
    }

    #[test]
    fn snapshot_v8_builders_roundtrip_styles_merges_and_isolated_utf16_cells() {
        let unpaired_units_a = vec![0x0041u16, 0xD800, 0x0042, 0x4E2D];
        let unpaired_units_b = vec![0x0058u16, 0xDC00, 0x0059];
        let unpaired_a = CellText::from_utf16(unpaired_units_a.clone());
        let unpaired_b = CellText::from_utf16(unpaired_units_b.clone());

        let mut book = Workbook::new_blank();
        book.sheets.push(Sheet::new("Second"));

        let st_bold = CellStyle { bold: true, ..Default::default() };
        let st_fill = CellStyle {
            fill: Some([0xDD, 0xEE, 0xFF]),
            format: "#,##0.00".into(),
            ..Default::default()
        };
        let st_italic = CellStyle { italic: true, underline: true, ..Default::default() };
        let st_overlay_new = CellStyle {
            color: [0xB9, 0x1C, 0x1C],
            strikethrough: true,
            ..Default::default()
        };

        let sid_bold = book.styles.intern(st_bold.clone());
        let sid_fill = book.styles.intern(st_fill.clone());
        let sid_italic = book.styles.intern(st_italic.clone());

        // Set column 0 default style so explicit `sid = 0` cells are preserved in `sh.styles`.
        book.sheet_mut(0).set_col_style(0, sid_bold);

        // Populate baseline cells (including 1 unpaired UTF-16 cell and explicit sid=0 style).
        for r in 0..120u32 {
            let val = if r == 50 {
                Value::Text(unpaired_a.clone())
            } else if r % 2 == 0 {
                Value::Number(f64::from(r) * 1.5)
            } else {
                Value::Text(format!("baseline-cell-value-{r:04}").into())
            };
            let formula = (r % 15 == 0).then(|| Arc::<str>::from(format!("=A{}", r + 1)));
            book.sheet_mut(0).set(r, 0, Cell { value: val, formula });
            let sid = match r % 4 {
                0 => sid_bold,
                1 => sid_fill,
                2 => sid_italic,
                _ => 0, // explicit default style masking column style
            };
            book.sheet_mut(0).set_style(r, 0, sid);
        }
        book.sheet_mut(1).set(
            2,
            3,
            Cell {
                value: Value::Text("sheet-two-val".into()),
                formula: None,
            },
        );
        book.sheet_mut(1).set_style(2, 3, sid_fill);

        let baseline = BaselineBook::from_workbook(1, &book);

        // Sparse overlays: override baseline (0, 10, 0) and add new cells/styles on both sheets.
        let mut ops_overlay: Grid<Op> = Grid::new();
        ops_overlay.insert_cow(
            (0, 10, 0),
            Arc::new(Op {
                sheet: 0,
                row: 10,
                col: 0,
                value: ValueWire::Text("overlay-override".into()),
                formula: None,
                ts: 99,
                site: 2,
            }),
        );
        ops_overlay.insert_cow(
            (1, 5, 5),
            Arc::new(Op {
                sheet: 1,
                row: 5,
                col: 5,
                value: ValueWire::Text(unpaired_b.clone()),
                formula: None,
                ts: 100,
                site: 2,
            }),
        );

        let mut styles_overlay: Grid<CellStyle> = Grid::new();
        // Overrides (0, 10, 0) with a style ALREADY in baseline (`st_italic`) -> must dedup!
        styles_overlay.insert_cow((0, 10, 0), Arc::new(st_italic.clone()));
        // Adds a brand-new style at (1, 5, 5).
        styles_overlay.insert_cow((1, 5, 5), Arc::new(st_overlay_new.clone()));

        // Expected authoritative cells and styles maps.
        let mut expected_cells: BTreeMap<(usize, u32, u32), Op> = BTreeMap::new();
        for si in 0..baseline.sheet_count() {
            baseline.for_each_sheet_cell_try(si, |r, c, cell| {
                expected_cells.insert(
                    (si, r, c),
                    Op {
                        sheet: si,
                        row: r,
                        col: c,
                        value: (&cell.value).into(),
                        formula: cell.formula.clone(),
                        ts: 1,
                        site: baseline.site,
                    },
                );
                true
            });
        }
        for (&k, op) in ops_overlay.range(..) {
            expected_cells.insert(k, (**op).clone());
        }

        let mut expected_styles: BTreeMap<(usize, u32, u32), CellStyle> = BTreeMap::new();
        for si in 0..baseline.sheet_count() {
            baseline.for_each_sheet_style_try(si, |r, c, sid| {
                expected_styles.insert((si, r, c), baseline.styles.get(sid).clone());
                true
            });
        }
        for (&k, st) in styles_overlay.range(..) {
            expected_styles.insert(k, (**st).clone());
        }

        // 1. Cells across all profiles: verify exact parity, `last` flag, LZ4/Deflate, UTF-16 isolation.
        for profile in [
            SnapshotProfile::CompactV8Lz4,
            SnapshotProfile::CompactV7Deflate,
            SnapshotProfile::JsonLz4,
            SnapshotProfile::JsonDeflate,
            SnapshotProfile::JsonLegacyDeflate,
        ] {
            let mut chunks = Vec::new();
            build_snapshot_cells_chunks(
                Some(&baseline),
                &ops_overlay,
                profile,
                true,
                &mut |p| chunks.push(p),
            );
            assert!(!chunks.is_empty(), "profile {profile:?} emitted no cell chunks");

            if profile == SnapshotProfile::CompactV8Lz4 {
                // Baseline + overlay = 2 compact chunks, NO JSON fallback for unpaired UTF-16!
                assert_eq!(chunks.len(), 2);
                for ch in &chunks {
                    let raw = ch.decode_compact_bytes().expect("v8 compact bytes");
                    assert_eq!(raw[0], COMPACT_TAG_SNAPSHOT_CHUNK);
                }
                assert_eq!(chunks[0].compression(), WireCompression::Lz4);
            } else if profile == SnapshotProfile::CompactV7Deflate {
                // Baseline splits around unpaired UTF-16 at row 50 -> [0..50] bin, [50] JSON, [51..120+sheet1] bin
                // Overlay splits -> [overlay (0,10,0)] bin, [overlay (1,5,5)] JSON.
                let tags: Vec<u8> = chunks
                    .iter()
                    .map(|p| p.decode_compact_bytes().expect("v7 compact bytes")[0])
                    .collect();
                assert_eq!(
                    tags.iter().filter(|&&t| t == COMPACT_TAG_SNAPSHOT_CHUNK).count(),
                    3
                );
                assert_eq!(
                    tags.iter().filter(|&&t| t == COMPACT_TAG_JSON).count(),
                    2
                );
                assert_eq!(chunks[0].compression(), WireCompression::Deflate);
            }

            let mut decoded_cells: BTreeMap<(usize, u32, u32), Op> = BTreeMap::new();
            for (idx, ch) in chunks.iter().enumerate() {
                let is_final = idx + 1 == chunks.len();
                match decode_prepared_msg(ch) {
                    Msg::SnapshotChunk { ops, last } => {
                        assert_eq!(
                            last, is_final,
                            "exact `last` flag mismatch at frame {idx}/{} for {profile:?}",
                            chunks.len()
                        );
                        for op in ops {
                            decoded_cells.insert((op.sheet, op.row, op.col), op);
                        }
                    }
                    other => panic!("unexpected cell msg for {profile:?}: {other:?}"),
                }
            }
            assert_eq!(decoded_cells, expected_cells, "cells mismatch for {profile:?}");
            match &decoded_cells[&(0, 50, 0)].value {
                ValueWire::Text(t) => assert_eq!(t.unpaired_units(), Some(unpaired_units_a.as_slice())),
                other => panic!("expected unpaired UTF-16 at (0,50,0), got {other:?}"),
            }
            match &decoded_cells[&(1, 5, 5)].value {
                ValueWire::Text(t) => assert_eq!(t.unpaired_units(), Some(unpaired_units_b.as_slice())),
                other => panic!("expected unpaired UTF-16 at (1,5,5), got {other:?}"),
            }
        }

        // 2. Styles across all profiles: Gen 8 shared palette dedups baseline+overlay into 5 unique styles!
        for profile in [
            SnapshotProfile::CompactV8Lz4,
            SnapshotProfile::CompactV7Deflate,
            SnapshotProfile::JsonLz4,
            SnapshotProfile::JsonDeflate,
            SnapshotProfile::JsonLegacyDeflate,
        ] {
            let mut chunks = Vec::new();
            build_snapshot_styles_chunks(Some(&baseline), &styles_overlay, None, profile, &mut |p| {
                chunks.push(p)
            });
            assert!(!chunks.is_empty(), "profile {profile:?} emitted no style chunks");

            let mut shared_palette: Vec<CellStyle> = Vec::new();
            let mut decoded_styles: BTreeMap<(usize, u32, u32), CellStyle> = BTreeMap::new();
            let mut saw_v8_def = false;
            let mut saw_v8_refs = false;
            let mut saw_v7_snap = false;
            let mut saw_legacy_snap = false;

            for ch in &chunks {
                if ch.is_compact_bin() {
                    let tag = ch.decode_compact_bytes().expect("compact style bytes")[0];
                    if profile == SnapshotProfile::CompactV8Lz4 {
                        assert!(
                            tag == COMPACT_TAG_STYLE_PALETTE_DEF
                                || tag == COMPACT_TAG_STYLE_PALETTE_REFS
                        );
                    } else if profile == SnapshotProfile::CompactV7Deflate {
                        assert_eq!(tag, COMPACT_TAG_STYLE_PALETTE_SNAP);
                    }
                }
                match decode_prepared_msg(ch) {
                    Msg::StylePaletteDef { styles } => {
                        saw_v8_def = true;
                        shared_palette.extend(styles);
                    }
                    Msg::StylePaletteRefs { items } => {
                        saw_v8_refs = true;
                        for (sh, r, c, idx) in items {
                            let st = shared_palette
                                .get(idx as usize)
                                .expect("valid shared palette index")
                                .clone();
                            decoded_styles.insert((sh, r, c), st);
                        }
                    }
                    Msg::StylePaletteSnapshot { palette, items } => {
                        saw_v7_snap = true;
                        for (sh, r, c, idx) in items {
                            let st = palette.get(idx as usize).expect("valid palette idx").clone();
                            decoded_styles.insert((sh, r, c), st);
                        }
                    }
                    Msg::StyleSnapshot { items } => {
                        saw_legacy_snap = true;
                        for (sh, r, c, st) in items {
                            decoded_styles.insert((sh, r, c), st);
                        }
                    }
                    other => panic!("unexpected style msg for {profile:?}: {other:?}"),
                }
            }
            assert_eq!(decoded_styles, expected_styles, "styles mismatch for {profile:?}");
            match profile {
                SnapshotProfile::CompactV8Lz4 => {
                    assert!(saw_v8_def && saw_v8_refs && !saw_v7_snap && !saw_legacy_snap);
                    // 4 baseline unique styles (default, bold, fill, italic) + 1 new overlay style = 5!
                    // Overlay reuse of `st_italic` must deduplicate against baseline palette.
                    assert_eq!(shared_palette.len(), 5);
                }
                SnapshotProfile::CompactV7Deflate
                | SnapshotProfile::JsonLz4
                | SnapshotProfile::JsonDeflate => {
                    assert!(saw_v7_snap && !saw_v8_def && !saw_v8_refs && !saw_legacy_snap);
                }
                SnapshotProfile::JsonLegacyDeflate => {
                    assert!(saw_legacy_snap && !saw_v8_def && !saw_v8_refs && !saw_v7_snap);
                }
            }
        }

        // 3. Merges: 5,000 merges -> 2 batched MergeSnapshot chunks on Gen 8, individual MergeOp on Gen 7.
        let merges: Vec<(usize, u32, u32, u32, u32, bool)> = (0..5_000u32)
            .map(|i| (0usize, i * 2, 0, i * 2 + 1, 2, i % 3 != 0))
            .collect();

        for profile in [SnapshotProfile::CompactV8Lz4, SnapshotProfile::JsonLz4] {
            let mut chunks = Vec::new();
            build_snapshot_merges_chunks(&merges, profile, &mut |p| chunks.push(p));
            assert_eq!(
                chunks.len(),
                2,
                "5,000 merges with 4,096 chunk size must emit 2 frames for {profile:?}"
            );
            assert_eq!(chunks[0].compression(), WireCompression::Lz4);
            if profile == SnapshotProfile::CompactV8Lz4 {
                assert_eq!(
                    chunks[0].decode_compact_bytes().expect("v8 merges")[0],
                    COMPACT_TAG_MERGE_SNAPSHOT
                );
            }
            let mut decoded = Vec::new();
            for ch in &chunks {
                match decode_prepared_msg(ch) {
                    Msg::MergeSnapshot { items } => decoded.extend(items),
                    other => panic!("expected MergeSnapshot for {profile:?}, got {other:?}"),
                }
            }
            assert_eq!(decoded, merges);
        }

        // Gen 7 / legacy merge fallback (test on a small slice via both slice & iter builders).
        let small_merges = &merges[..12];
        for profile in [
            SnapshotProfile::CompactV7Deflate,
            SnapshotProfile::JsonDeflate,
            SnapshotProfile::JsonLegacyDeflate,
        ] {
            let mut chunks = Vec::new();
            build_snapshot_merges_iter(small_merges.iter().copied(), profile, &mut |p| {
                chunks.push(p)
            });
            assert_eq!(chunks.len(), small_merges.len());
            let mut decoded = Vec::new();
            for ch in &chunks {
                assert!(!ch.is_compact_bin(), "Gen 7/legacy merges must be JSON MergeOp");
                match decode_prepared_msg(ch) {
                    Msg::MergeOp {
                        site,
                        sheet,
                        ts,
                        r1,
                        c1,
                        r2,
                        c2,
                        on,
                    } => {
                        assert_eq!((site, ts), (0, 0));
                        decoded.push((sheet, r1, c1, r2, c2, on));
                    }
                    other => panic!("expected MergeOp for {profile:?}, got {other:?}"),
                }
            }
            assert_eq!(decoded.as_slice(), small_merges);
        }
    }

    #[test]
    fn f34_slow_leader_never_stalls_concurrent_follower_and_drains_remaining_in_order() {
        let cache = HostSnapshotCache::new();
        let key = SnapshotCacheKey {
            kind: SnapshotKind::Cells,
            seed_gen: 77,
            rev: 1,
            profile: SnapshotProfile::CompactV8Lz4,
        };
        let total_chunks = 12usize;
        // Bounded channel of size 2 simulates a slow leader whose intro channel fills immediately.
        let (leader_tx, leader_rx) = std::sync::mpsc::sync_channel::<Arc<PreparedPayload>>(2);
        let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
        let (follower_first_chunk_tx, follower_first_chunk_rx) =
            std::sync::mpsc::sync_channel::<()>(1);
        let build_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let c_leader = cache.clone();
        let bc = Arc::clone(&build_calls);
        let leader_handle = std::thread::spawn(move || {
            c_leader.stream_or_build_with_try_leader(
                key,
                |emit| {
                    bc.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                    // Emit chunk 0 (uses 1 of 2 leader_tx slots without blocking) and wait
                    // until the follower has both subscribed to `in_flight` AND received chunk 0.
                    let line0 = "{\"t\":\"Watermark\",\"seq\":0}";
                    emit(sheetcore::wire::prepare_payload(line0, false));
                    let _ = started_tx.send(());
                    follower_first_chunk_rx
                        .recv_timeout(Duration::from_secs(3))
                        .expect("follower must observe chunk 0 before leader emits remaining chunks");
                    for i in 1..total_chunks {
                        let line = format!("{{\"t\":\"Watermark\",\"seq\":{i}}}");
                        emit(sheetcore::wire::prepare_payload(&line, false));
                    }
                },
                |chunk| match leader_tx.try_send(chunk) {
                    Ok(()) => TryEmitOutcome::Sent,
                    Err(std::sync::mpsc::TrySendError::Full(_)) => TryEmitOutcome::Full,
                    Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                        TryEmitOutcome::Disconnected
                    }
                },
                |chunk| leader_tx.send(chunk).is_ok(),
            )
        });

        started_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        let c_follower = cache.clone();
        let (follower_done_tx, follower_done_rx) = std::sync::mpsc::channel::<Vec<u64>>();
        let follower_handle = std::thread::spawn(move || {
            let mut seqs = Vec::new();
            let ok = c_follower.stream_or_build_with_try_leader(
                key,
                |_| panic!("follower must never run build_fn"),
                |_| unreachable!("follower uses on_chunk"),
                |chunk| {
                    if let Msg::Watermark { seq, .. } = decode_prepared_msg(&chunk) {
                        seqs.push(seq);
                        if seq == 0 {
                            let _ = follower_first_chunk_tx.send(());
                        }
                    }
                    true
                },
            );
            assert!(ok);
            let _ = follower_done_tx.send(seqs);
        });
        // Synchronize on real `in_flight` follower subscription instead of sleeping.
        assert!(
            cache.wait_for_in_flight_followers(key, 1, Duration::from_secs(3)),
            "follower must deterministically subscribe to the in-flight leader build"
        );

        // CRITICAL F34 ASSERTION: follower MUST finish receiving ALL 12 chunks BEFORE we ever
        // read a single item from `leader_rx` (whose capacity is only 2)!
        let follower_seqs = follower_done_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("follower must NOT stall on a backpressured leader");
        assert_eq!(follower_seqs, (0..total_chunks as u64).collect::<Vec<_>>());
        follower_handle.join().unwrap();

        // Now drain `leader_rx` and verify the leader receives all 12 chunks in exact FIFO order
        // (chunks 0..2 streamed eagerly via try_send, chunks 2..12 drained after build_fn).
        let mut leader_seqs = Vec::new();
        while let Ok(chunk) = leader_rx.recv() {
            if let Msg::Watermark { seq, .. } = decode_prepared_msg(&chunk) {
                leader_seqs.push(seq);
            }
            if leader_seqs.len() == total_chunks {
                break;
            }
        }
        assert!(leader_handle.join().unwrap());
        assert_eq!(leader_seqs, (0..total_chunks as u64).collect::<Vec<_>>());
        assert_eq!(build_calls.load(std::sync::atomic::Ordering::Acquire), 1);
    }

    #[test]
    fn h8_build_snapshot_styles_chunks_respects_delta_styles_clear_markers_across_all_profiles() {
        let mut wb = Workbook::new_blank();
        let red = CellStyle {
            fill: Some([220, 40, 40]),
            ..CellStyle::default_dark()
        };
        let blue = CellStyle {
            fill: Some([40, 80, 220]),
            ..CellStyle::default_dark()
        };
        let green = CellStyle {
            fill: Some([40, 180, 80]),
            ..CellStyle::default_dark()
        };
        let red_id = wb.styles.intern(red.clone());
        let blue_id = wb.styles.intern(blue.clone());
        wb.sheets[0].set_style(0, 0, red_id);
        wb.sheets[0].set_style(0, 1, blue_id);
        wb.sheets[0].set_style(0, 2, red_id);
        let baseline = BaselineBook::from_workbook(1, &wb);

        // (0, 0) was cleared by CellShift/RoomTx/PivotSync (present in `delta_styles`, absent from `overlay`).
        // (0, 2) was overwritten with green (present in both `overlay` and `delta_styles`).
        // (0, 1) untouched -> stays blue from baseline.
        let mut overlay = Grid::new();
        overlay.insert_cow((0, 0, 2), Arc::new(green.clone()));
        let mut delta_styles = Grid::new();
        delta_styles.insert_cow((0, 0, 0), Arc::new(CellStyle::default_dark()));
        delta_styles.insert_cow((0, 0, 2), Arc::new(green.clone()));

        for profile in [
            SnapshotProfile::CompactV8Lz4,
            SnapshotProfile::CompactV7Deflate,
            SnapshotProfile::JsonLz4,
            SnapshotProfile::JsonDeflate,
            SnapshotProfile::JsonLegacyDeflate,
        ] {
            let mut chunks = Vec::new();
            build_snapshot_styles_chunks(
                Some(&baseline),
                &overlay,
                Some(&delta_styles),
                profile,
                &mut |p| chunks.push(p),
            );
            let mut shared_palette: Vec<CellStyle> = Vec::new();
            let mut decoded: BTreeMap<(usize, u32, u32), CellStyle> = BTreeMap::new();
            for ch in &chunks {
                match decode_prepared_msg(ch) {
                    Msg::StylePaletteDef { styles } => shared_palette.extend(styles),
                    Msg::StylePaletteRefs { items } => {
                        for (sh, r, c, idx) in items {
                            decoded.insert((sh, r, c), shared_palette[idx as usize].clone());
                        }
                    }
                    Msg::StylePaletteSnapshot { palette, items } => {
                        for (sh, r, c, idx) in items {
                            decoded.insert((sh, r, c), palette[idx as usize].clone());
                        }
                    }
                    Msg::StyleSnapshot { items } => {
                        for (sh, r, c, st) in items {
                            decoded.insert((sh, r, c), st);
                        }
                    }
                    other => panic!("unexpected style snapshot msg {other:?}"),
                }
            }
            assert!(
                !decoded.contains_key(&(0, 0, 0)),
                "profile {profile:?} must not resurrect cleared baseline style at (0,0)"
            );
            assert_eq!(decoded.get(&(0, 0, 1)), Some(&blue), "profile {profile:?} keeps untouched baseline");
            assert_eq!(decoded.get(&(0, 0, 2)), Some(&green), "profile {profile:?} uses overlay style");
        }

        // Also test when `overlay` is completely empty (`overlay_nonempty == false`) and only `delta_styles` clears (0,0).
        let empty_overlay = Grid::new();
        let mut only_clear_delta = Grid::new();
        only_clear_delta.insert_cow((0, 0, 0), Arc::new(CellStyle::default_dark()));
        let mut chunks = Vec::new();
        build_snapshot_styles_chunks(
            Some(&baseline),
            &empty_overlay,
            Some(&only_clear_delta),
            SnapshotProfile::CompactV8Lz4,
            &mut |p| chunks.push(p),
        );
        let mut pal = Vec::new();
        let mut decoded = BTreeMap::new();
        for ch in &chunks {
            match decode_prepared_msg(ch) {
                Msg::StylePaletteDef { styles } => pal.extend(styles),
                Msg::StylePaletteRefs { items } => {
                    for (sh, r, c, idx) in items {
                        decoded.insert((sh, r, c), pal[idx as usize].clone());
                    }
                }
                other => panic!("unexpected msg {other:?}"),
            }
        }
        assert!(!decoded.contains_key(&(0, 0, 0)));
        assert_eq!(decoded.get(&(0, 0, 1)), Some(&blue));
        assert_eq!(decoded.get(&(0, 0, 2)), Some(&red));
    }

    #[test]
    fn h6_snapshot_palette_and_axis_builders_respect_per_tag_wire_limits() {
        // 1. Compact `StylePaletteSnapshot` exceeding 8 MiB palette JSON splits cleanly & decodes!
        let n_styles = 2_400usize;
        let mut pal: Vec<CellStyle> = Vec::with_capacity(n_styles);
        let mut items: Vec<(usize, u32, u32, u16)> = Vec::with_capacity(n_styles);
        let pad = "a".repeat(3_600);
        for i in 0..n_styles {
            pal.push(CellStyle {
                format: format!("\"{pad}_{i}\""),
                ..CellStyle::default_dark()
            });
            items.push((0, i as u32, 0, i as u16));
        }
        assert!(
            serde_json::to_vec(&pal).unwrap().len() > sheetcore::sync::MAX_COMPACT_PALETTE_JSON_BYTES,
            "test fixture must exceed 8 MiB compact palette JSON cap"
        );
        let mut chunks = Vec::new();
        let mut pal_in = pal.clone();
        let mut items_in = items.clone();
        emit_style_palette_snapshot_prepared(
            &mut pal_in,
            &mut items_in,
            SnapshotProfile::CompactV7Deflate,
            &mut |p| chunks.push(p),
        );
        assert!(chunks.len() >= 2, "oversize compact palette snapshot must split");
        let mut decoded_v7 = BTreeMap::new();
        for ch in &chunks {
            let Msg::StylePaletteSnapshot { palette, items } = decode_prepared_msg(ch) else {
                panic!("expected StylePaletteSnapshot");
            };
            for (sh, r, c, idx) in items {
                decoded_v7.insert((sh, r, c), palette[idx as usize].clone());
            }
        }
        assert_eq!(decoded_v7.len(), n_styles);
        assert_eq!(decoded_v7.get(&(0, 0, 0)), Some(&pal[0]));
        assert_eq!(decoded_v7.get(&(0, (n_styles - 1) as u32, 0)), Some(&pal[n_styles - 1]));

        // 2. V8 `flush_v8_style_palette_chunk` with >4096-byte format strings exceeding 16 MiB
        // JSON fallback chunks `StylePaletteDef` strictly <= 16 MiB without index shift!
        let big_pad = "b".repeat(7_600);
        let big_n = 2_300usize;
        let mut v8_pal: Vec<CellStyle> = Vec::with_capacity(big_n);
        let mut v8_items: Vec<(usize, u32, u32, u16)> = Vec::with_capacity(big_n);
        for i in 0..big_n {
            v8_pal.push(CellStyle {
                format: format!("\"{big_pad}_{i}\""),
                ..CellStyle::default_dark()
            });
            v8_items.push((0, i as u32, 1, i as u16));
        }
        let max_def_json = sheetcore::sync::max_json_frame_bytes_for_tag("StylePaletteDef");
        let mut sent_len = 0usize;
        let mut v8_chunks = Vec::new();
        flush_v8_style_palette_chunk(&v8_pal, &mut sent_len, &mut v8_items, &mut |p| {
            v8_chunks.push(p)
        });
        assert_eq!(sent_len, big_n);
        let mut def_count = 0usize;
        let mut rebuilt_pal = Vec::new();
        let mut rebuilt_refs = BTreeMap::new();
        for ch in &v8_chunks {
            let raw = ch.decode_compact_bytes().expect("compact v8 bytes");
            if raw[0] == COMPACT_TAG_JSON {
                assert!(
                    raw.len() - 1 <= max_def_json,
                    "StylePaletteDef JSON fallback {} exceeded 16 MiB cap {}",
                    raw.len() - 1,
                    max_def_json
                );
            }
            match decode_msg_compact(&raw).expect("every chunk must decode under strict cap") {
                Msg::StylePaletteDef { styles } => {
                    def_count += 1;
                    rebuilt_pal.extend(styles);
                }
                Msg::StylePaletteRefs { items } => {
                    for (sh, r, c, idx) in items {
                        rebuilt_refs.insert((sh, r, c), rebuilt_pal[idx as usize].clone());
                    }
                }
                other => panic!("unexpected v8 chunk {other:?}"),
            }
        }
        assert!(def_count >= 2, "oversize StylePaletteDef JSON fallback must split across chunks");
        assert_eq!(rebuilt_pal.len(), big_n);
        assert_eq!(rebuilt_refs.get(&(0, 0, 1)), Some(&v8_pal[0]));
        assert_eq!(rebuilt_refs.get(&(0, (big_n - 1) as u32, 1)), Some(&v8_pal[big_n - 1]));

        // 3. `build_snapshot_axis_styles_chunks` splits >16 MiB `AxisStyleSpanSnapshot` cleanly!
        let span_patch = sheetcore::sync::AxisStyleSpanPatch {
            palette: v8_pal.clone(),
            rows: (0..big_n).map(|i| (i as u32, i as u32, Some(i as u16))).collect(),
            cols: Vec::new(),
        };
        let max_axis_json = sheetcore::sync::max_json_frame_bytes_for_tag("AxisStyleSpanSnapshot");
        assert!(
            serde_json::to_string(&Msg::AxisStyleSpanSnapshot {
                sheet: 0,
                patch: span_patch.clone(),
            })
            .unwrap()
            .len()
                > max_axis_json,
            "axis span fixture must exceed 16 MiB cap"
        );
        let mut axis_chunks = Vec::new();
        build_snapshot_axis_styles_chunks(
            &[(0, span_patch)],
            SnapshotProfile::CompactV8Lz4,
            true,
            &mut |p| axis_chunks.push(p),
        );
        assert!(axis_chunks.len() >= 2, "oversize AxisStyleSpanSnapshot must split");
        let mut decoded_rows: BTreeMap<u32, CellStyle> = BTreeMap::new();
        for ch in &axis_chunks {
            let plain = ch.decode_plain_bytes().expect("axis plain bytes");
            assert!(
                plain.len() <= max_axis_json,
                "AxisStyleSpanSnapshot chunk {} exceeded 16 MiB cap {}",
                plain.len(),
                max_axis_json
            );
            let Msg::AxisStyleSpanSnapshot { sheet, patch } =
                sheetcore::sync::decode_msg_json_bounded(&plain)
                    .expect("chunk must pass strict bounded JSON decoder")
            else {
                panic!("expected AxisStyleSpanSnapshot");
            };
            assert_eq!(sheet, 0);
            for (lo, hi, idx_opt) in patch.rows {
                assert_eq!(lo, hi);
                let st = patch.palette[idx_opt.unwrap() as usize].clone();
                decoded_rows.insert(lo, st);
            }
        }
        assert_eq!(decoded_rows.len(), big_n);
        assert_eq!(decoded_rows.get(&0), Some(&v8_pal[0]));
        assert_eq!(decoded_rows.get(&((big_n - 1) as u32)), Some(&v8_pal[big_n - 1]));
    }
}
