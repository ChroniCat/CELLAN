//! Collaboration binary media channel state, bounded caches, host whitelist catalog,
//! priority pull scheduler, and chunk reassembler (M7–M10).
//!
//! Narrow-interface module: strictly zero references to `SheetApp`, `Workbook`, `Sheet`,
//! `UndoStack`, or `Net` so it obeys M2/M6 isolation and incremental admission guardrails.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};

/// Maximum RAM retained by the host-side media byte LRU cache (64 MiB).
pub(crate) const HOST_MEDIA_LRU_MAX_BYTES: usize = 64 * 1024 * 1024;
/// Maximum entry count retained by the host-side media byte LRU cache.
pub(crate) const HOST_MEDIA_LRU_MAX_ENTRIES: usize = 512;

/// Maximum RAM retained by the guest-side media byte LRU cache (64 MiB).
pub(crate) const GUEST_MEDIA_LRU_MAX_BYTES: usize = 64 * 1024 * 1024;
/// Maximum entry count retained by the guest-side media byte LRU cache.
pub(crate) const GUEST_MEDIA_LRU_MAX_ENTRIES: usize = 512;

/// Maximum total size of the `TestEnv`-isolated disk media hash cache (256 MiB).
pub(crate) const DISK_CACHE_MAX_BYTES: u64 = 256 * 1024 * 1024;
/// Maximum file count in the `TestEnv`-isolated disk media hash cache.
pub(crate) const DISK_CACHE_MAX_FILES: usize = 2_000;

/// Maximum single media asset size accepted on the channel (64 MiB, matches core).
pub(crate) const MAX_MEDIA_ASSET_BYTES: u64 = 64 * 1024 * 1024;
/// Default raw chunk size for streaming media frames (128 KiB, matches core).
pub(crate) const MEDIA_CHUNK_DEFAULT_BYTES: usize = 128 * 1024;

/// Maximum aggregate RAM used by concurrent guest chunk reassemblies (32 MiB).
/// A single asset between 32 MiB and 64 MiB is still permitted when no other
/// reassembly is active so valid large assets up to `MAX_MEDIA_ASSET_BYTES` succeed.
pub(crate) const GUEST_REASSEMBLY_MAX_BYTES: usize = 32 * 1024 * 1024;
/// Maximum concurrent digests a guest scheduler keeps in flight at once.
pub(crate) const GUEST_MAX_IN_FLIGHT_DIGESTS: usize = 4;

/// Maximum invalid/unreferenced digest probes allowed per peer within a window.
const HOST_INVALID_PROBE_WINDOW: Duration = Duration::from_secs(10);
const HOST_INVALID_PROBE_MAX: u32 = 64;

/// Bounded host media seeder pool parameters.
pub(crate) const HOST_MEDIA_SEEDER_MAX_WORKERS: usize = 3;
pub(crate) const HOST_MEDIA_SEEDER_MAX_PENDING: usize = 256;
pub(crate) const HOST_MEDIA_SEEDER_MAX_PER_PEER: usize = 64;
const HOST_MEDIA_SEEDER_BATCH_MAX: usize = 32;
const HOST_MEDIA_SEEDER_IDLE_TTL: Duration = Duration::from_millis(250);
pub(crate) const HOST_MEDIA_CHUNK_STALL_TIMEOUT: Duration = Duration::from_secs(15);

/// Transient guest media retry cap, base backoff, and in-flight stall recovery timeout.
const GUEST_MEDIA_MAX_RETRIES: u8 = 2;
const GUEST_MEDIA_RETRY_BASE_MS: u64 = 350;
pub(crate) const GUEST_MEDIA_IN_FLIGHT_TIMEOUT: Duration = Duration::from_secs(30);

static DISK_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Compute raw 32-byte SHA-256 digest.
#[inline]
pub(crate) fn sha256_digest(bytes: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(bytes);
    let out = h.finalize();
    let mut arr = [0u8; 32];
    arr.copy_from_slice(&out);
    arr
}

/// Encode a 32-byte digest as lowercase 64-char hex.
#[inline]
pub(crate) fn digest_hex(digest: &[u8; 32]) -> String {
    hex::encode(digest)
}

/// Wire priority levels matching core (`MEDIA_PRIO_BACKGROUND/VIEWPORT/URGENT`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub(crate) enum MediaPriority {
    Background = 0,
    Viewport = 1,
    Urgent = 2,
}

impl MediaPriority {
    #[inline]
    pub(crate) const fn from_wire(v: u8) -> Self {
        match v {
            2.. => Self::Urgent,
            1 => Self::Viewport,
            0 => Self::Background,
        }
    }

    #[inline]
    pub(crate) const fn as_wire(self) -> u8 {
        self as u8
    }
}

// ============================================================================
// 1. Bounded Byte-Budget RAM LRU Cache (Host & Guest)
// ============================================================================

/// Strictly bounded LRU byte cache keyed by content SHA-256 digest.
pub(crate) struct BoundedMediaLru {
    entries: HashMap<[u8; 32], Arc<Vec<u8>>>,
    order: VecDeque<[u8; 32]>,
    bytes_used: usize,
    max_bytes: usize,
    max_entries: usize,
}

impl BoundedMediaLru {
    pub(crate) fn new(max_bytes: usize, max_entries: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            bytes_used: 0,
            max_bytes,
            max_entries: max_entries.max(1),
        }
    }

    pub(crate) fn get(&mut self, digest: &[u8; 32]) -> Option<Arc<Vec<u8>>> {
        let val = self.entries.get(digest).cloned()?;
        self.touch(digest);
        Some(val)
    }

    pub(crate) fn peek(&self, digest: &[u8; 32]) -> Option<Arc<Vec<u8>>> {
        self.entries.get(digest).cloned()
    }

    pub(crate) fn insert(&mut self, digest: [u8; 32], bytes: Arc<Vec<u8>>) {
        let new_len = bytes.len();
        if new_len == 0 || new_len > self.max_bytes {
            return;
        }
        if let Some(slot) = self.entries.get_mut(&digest) {
            let old_len = slot.len();
            *slot = bytes;
            self.bytes_used = self.bytes_used.saturating_sub(old_len).saturating_add(new_len);
            self.touch(&digest);
            self.evict_over_budget(Some(&digest));
            return;
        }
        while self.entries.len() >= self.max_entries
            || (!self.order.is_empty() && self.bytes_used.saturating_add(new_len) > self.max_bytes)
        {
            if !self.evict_oldest() {
                break;
            }
        }
        if self.bytes_used.saturating_add(new_len) > self.max_bytes {
            return;
        }
        self.entries.insert(digest, bytes);
        self.order.push_back(digest);
        self.bytes_used = self.bytes_used.saturating_add(new_len);
    }

    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.bytes_used = 0;
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn bytes_used(&self) -> usize {
        self.bytes_used
    }

    fn touch(&mut self, digest: &[u8; 32]) {
        if self.order.back() == Some(digest) {
            return;
        }
        if let Some(pos) = self.order.iter().position(|k| k == digest) {
            self.order.remove(pos);
        }
        self.order.push_back(*digest);
    }

    fn evict_oldest(&mut self) -> bool {
        while let Some(oldest) = self.order.pop_front() {
            if let Some(removed) = self.entries.remove(&oldest) {
                self.bytes_used = self.bytes_used.saturating_sub(removed.len());
                return true;
            }
        }
        false
    }

    fn evict_over_budget(&mut self, keep: Option<&[u8; 32]>) {
        while self.entries.len() > self.max_entries || self.bytes_used > self.max_bytes {
            let Some(oldest) = self.order.front().copied() else {
                break;
            };
            if keep == Some(&oldest) && self.order.len() == 1 {
                break;
            }
            if !self.evict_oldest() {
                break;
            }
        }
    }
}

// ============================================================================
// 2. Content-Addressed TestEnv-Isolated Disk Hash Cache + Two-Level Guest Cache
// ============================================================================

#[derive(Default)]
struct DiskSweep {
    writes: AtomicU64,
    lock: Mutex<()>,
}

// A media directory outlives individual room connections. Keep a bounded
// number of counters even when the last connection closes. Re-entering an
// evicted root triggers a fresh check instead of postponing it for 16 writes.
fn disk_sweep(root: &Path) -> Arc<DiskSweep> {
    static ROOTS: Mutex<std::collections::VecDeque<(PathBuf, Arc<DiskSweep>)>> =
        Mutex::new(std::collections::VecDeque::new());
    let mut roots = ROOTS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, state)) = roots.iter().find(|(dir, _)| dir == root) {
        return Arc::clone(state);
    }
    if roots.len() >= 32 {
        roots.pop_front();
    }
    let state = Arc::new(DiskSweep::default());
    roots.push_back((root.to_path_buf(), Arc::clone(&state)));
    state
}

/// Content-addressed disk cache under `%LOCALAPPDATA%\CELLAN\media-cache`
/// (resolved dynamically via `crate::debug_flags::app_dir()` so `TestEnv` isolates tests).
#[derive(Clone)]
pub(crate) struct MediaDiskCache {
    explicit_root: Option<PathBuf>,
    max_bytes: u64,
    max_files: usize,
}

impl Default for MediaDiskCache {
    fn default() -> Self {
        Self {
            explicit_root: None,
            max_bytes: DISK_CACHE_MAX_BYTES,
            max_files: DISK_CACHE_MAX_FILES,
        }
    }
}

impl MediaDiskCache {
    #[cfg(test)]
    pub(crate) fn with_root(root: PathBuf, max_bytes: u64, max_files: usize) -> Self {
        Self {
            explicit_root: Some(root),
            max_bytes,
            max_files: max_files.max(1),
        }
    }

    pub(crate) fn root_dir(&self) -> PathBuf {
        if let Some(root) = &self.explicit_root {
            root.clone()
        } else {
            crate::debug_flags::app_dir().join("media-cache")
        }
    }

    pub(crate) fn entry_path(&self, digest: &[u8; 32]) -> PathBuf {
        self.root_dir().join(format!("{}.bin", digest_hex(digest)))
    }

    /// Read and SHA-256 verify cached media bytes from disk. Corrupt/mismatched files are purged.
    pub(crate) fn get_verified(
        &self,
        digest: &[u8; 32],
        expected_len: Option<u64>,
    ) -> Option<Arc<Vec<u8>>> {
        let path = self.entry_path(digest);
        let meta = std::fs::metadata(&path).ok()?;
        let len = meta.len();
        if len == 0 || len > MAX_MEDIA_ASSET_BYTES {
            let _ = std::fs::remove_file(&path);
            return None;
        }
        if let Some(want) = expected_len
            && len != want
        {
            let _ = std::fs::remove_file(&path);
            return None;
        }
        let bytes = std::fs::read(&path).ok()?;
        if sha256_digest(&bytes) != *digest {
            let _ = std::fs::remove_file(&path);
            return None;
        }
        Some(Arc::new(bytes))
    }

    /// Atomically write verified content-addressed bytes into the disk cache and enforce bounds.
    pub(crate) fn put(&self, digest: &[u8; 32], bytes: &[u8]) -> std::io::Result<()> {
        let len = bytes.len() as u64;
        if len == 0 || len > self.max_bytes || len > MAX_MEDIA_ASSET_BYTES {
            return Ok(());
        }
        let root = self.root_dir();
        std::fs::create_dir_all(&root)?;
        let target = root.join(format!("{}.bin", digest_hex(digest)));
        if let Ok(meta) = std::fs::metadata(&target)
            && meta.len() == len
        {
            return Ok(());
        }
        let seq = DISK_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = root.join(format!(
            ".tmp-{}-{}-{}.part",
            std::process::id(),
            seq,
            &digest_hex(digest)[..12]
        ));
        let write_res = (|| -> std::io::Result<()> {
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(bytes)?;
            f.flush()?;
            Ok(())
        })();
        if let Err(err) = write_res {
            let _ = std::fs::remove_file(&tmp);
            return Err(err);
        }
        if let Err(err) = std::fs::rename(&tmp, &target) {
            // Concurrent writer may have won the race on Windows where rename fails over existing file.
            if std::fs::metadata(&target).is_ok_and(|m| m.len() == len) {
                let _ = std::fs::remove_file(&tmp);
            } else {
                let _ = std::fs::remove_file(&target);
                if std::fs::rename(&tmp, &target).is_err() {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(err);
                }
            }
        }
        let sweep = disk_sweep(&root);
        let count = sweep.writes.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        if count == 1 || count.is_multiple_of(16) || self.max_files <= 16 {
            self.sweep_root(&root, &sweep, Some(&target));
        }
        Ok(())
    }

    /// Enforce `max_bytes` and `max_files` by removing oldest `.bin` entries by mtime.
    pub(crate) fn evict_if_needed(&self) {
        let root = self.root_dir();
        self.sweep_root(&root, &disk_sweep(&root), None);
    }

    fn sweep_root(&self, root: &Path, sweep: &DiskSweep, recent: Option<&Path>) {
        // A writer hitting the next threshold must not miss its sweep while
        // another connection is enumerating an earlier set of files.
        let _guard = sweep.lock.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(read_dir) = std::fs::read_dir(root) else {
            return;
        };
        let now = SystemTime::now();
        let mut entries: Vec<(u128, u64, PathBuf)> = Vec::new();
        let mut total_bytes = 0u64;
        for item in read_dir.flatten() {
            let path = item.path();
            let Ok(meta) = item.metadata() else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let name = item.file_name();
            let name_str = name.to_string_lossy();
            if name_str.starts_with(".tmp-") && name_str.ends_with(".part") {
                if let Ok(modified) = meta.modified()
                    && now
                        .duration_since(modified)
                        .is_ok_and(|age| age > Duration::from_secs(300))
                {
                    let _ = std::fs::remove_file(&path);
                }
                continue;
            }
            if !name_str.ends_with(".bin") {
                continue;
            }
            let mtime_ns = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos());
            let size = meta.len();
            total_bytes = total_bytes.saturating_add(size);
            entries.push((mtime_ns, size, path));
        }
        if total_bytes <= self.max_bytes && entries.len() <= self.max_files {
            return;
        }
        entries.sort_unstable_by_key(|(mtime, _, path)| (Some(path.as_path()) == recent, *mtime));
        let mut remaining = entries.len();
        for (_, size, path) in entries {
            if total_bytes <= self.max_bytes && remaining <= self.max_files {
                break;
            }
            if std::fs::remove_file(&path).is_ok() {
                total_bytes = total_bytes.saturating_sub(size);
                remaining = remaining.saturating_sub(1);
            }
        }
    }
}

/// Shared two-level (RAM LRU + TestEnv-isolated disk) content-addressed media cache for guests.
#[derive(Clone)]
pub(crate) struct GuestMediaCache {
    ram: Arc<Mutex<BoundedMediaLru>>,
    disk: MediaDiskCache,
}

impl Default for GuestMediaCache {
    fn default() -> Self {
        Self {
            ram: Arc::new(Mutex::new(BoundedMediaLru::new(
                GUEST_MEDIA_LRU_MAX_BYTES,
                GUEST_MEDIA_LRU_MAX_ENTRIES,
            ))),
            disk: MediaDiskCache::default(),
        }
    }
}

impl GuestMediaCache {
    #[cfg(test)]
    pub(crate) fn with_limits(
        ram_bytes: usize,
        ram_entries: usize,
        disk_root: PathBuf,
        disk_bytes: u64,
        disk_files: usize,
    ) -> Self {
        Self {
            ram: Arc::new(Mutex::new(BoundedMediaLru::new(ram_bytes, ram_entries))),
            disk: MediaDiskCache::with_root(disk_root, disk_bytes, disk_files),
        }
    }

    pub(crate) fn get_ram(&self, digest: &[u8; 32]) -> Option<Arc<Vec<u8>>> {
        self.ram
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(digest)
    }

    pub(crate) fn get_verified(
        &self,
        digest: &[u8; 32],
        expected_len: Option<u64>,
    ) -> Option<Arc<Vec<u8>>> {
        if let Some(hit) = self.get_ram(digest) {
            if expected_len.is_none_or(|want| hit.len() as u64 == want) {
                return Some(hit);
            }
        }
        let disk_hit = self.disk.get_verified(digest, expected_len)?;
        self.ram
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(*digest, Arc::clone(&disk_hit));
        Some(disk_hit)
    }

    pub(crate) fn put(&self, digest: [u8; 32], bytes: Arc<Vec<u8>>, persist_disk: bool) {
        if persist_disk {
            let _ = self.disk.put(&digest, &bytes);
        }
        self.ram
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(digest, bytes);
    }

    pub(crate) fn clear_ram(&self) {
        self.ram.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    pub(crate) fn disk(&self) -> &MediaDiskCache {
        &self.disk
    }
}

// ============================================================================
// 3. Host-Side Room-Reference Security Whitelist Catalog & Batched Seeder Pool
// ============================================================================

/// Identifies an on-disk workbook package version for host digest index caching.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct PackageSourceKey {
    pub(crate) path: PathBuf,
    pub(crate) file_len: u64,
    pub(crate) modified_ns: u128,
    pub(crate) encrypted: bool,
}

impl PackageSourceKey {
    pub(crate) fn from_path(path: &Path, encrypted: bool) -> Option<Self> {
        let meta = std::fs::metadata(path).ok()?;
        let modified_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos());
        Some(Self {
            path: path.to_path_buf(),
            file_len: meta.len(),
            modified_ns,
            encrypted,
        })
    }
}

/// Backing storage for a whitelisted media asset on the host.
#[derive(Clone, Debug)]
pub(crate) enum HostMediaSource {
    InMemory(Arc<Vec<u8>>),
    PackagePart {
        path: PathBuf,
        part: String,
        enc_password: Option<String>,
    },
}

/// Authorized room media entry in `HostMediaCatalog`.
#[derive(Clone, Debug)]
pub(crate) struct HostMediaEntry {
    pub(crate) sha256: [u8; 32],
    pub(crate) byte_len: u64,
    pub(crate) source: HostMediaSource,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HostMediaLookupError {
    /// Requested SHA-256 is not referenced by the active room workbook.
    Unauthorized,
    /// Peer exceeded invalid-digest probe rate limit.
    RateLimited,
}

/// Maximum RAM retained by the host-side backup of pictures that members deleted. As large as
/// the history a member keeps, so undoing one large deletion finds every picture.
pub(crate) const HOST_UNDO_RETAINED_MAX_BYTES: usize = 256 * 1024 * 1024;
/// Maximum entry count retained by the host-side deleted-picture undo backup cache.
pub(crate) const HOST_UNDO_RETAINED_MAX_ENTRIES: usize = 64;

/// Different package parts and a new in-memory picture can all refer to the
/// same bytes. Dropping one must not revoke other live references.
#[derive(Default)]
struct HostMediaSources {
    memory: Option<HostMediaEntry>,
    parts: HashMap<String, HostMediaEntry>,
}

impl HostMediaSources {
    fn insert(&mut self, entry: HostMediaEntry) {
        match &entry.source {
            HostMediaSource::InMemory(_) => self.memory = Some(entry),
            HostMediaSource::PackagePart { part, .. } => {
                self.parts.insert(part.clone(), entry);
            }
        }
    }

    fn preferred(&self) -> Option<&HostMediaEntry> {
        self.memory.as_ref().or_else(|| self.parts.values().next())
    }
}

struct HostMediaCatalogInner {
    index_generation: u64,
    live_revision: u64,
    indexed_parts: std::collections::BTreeSet<String>,
    allowed: HashMap<[u8; 32], HostMediaSources>,
    lru: BoundedMediaLru,
    /// Retained bytes for recently deleted in-memory pictures (>8 MiB / batch >24 MiB)
    /// so Undo on Host restores bytes locally (even on unsaved books) and re-authorizes
    /// Gen 9 `collab_media` hydration for Guests. Survives `replace_whitelist`!
    undo_retained: BoundedMediaLru,
    part_digest_cache: Option<(PackageSourceKey, BTreeMap<String, (u64, [u8; 32])>)>,
    invalid_probes: HashMap<u32, (Instant, u32)>,
}

/// Thread-safe host media security whitelist, bounded LRU byte cache, and part digest index.
#[derive(Clone)]
pub(crate) struct HostMediaCatalog {
    inner: Arc<Mutex<HostMediaCatalogInner>>,
}

impl Default for HostMediaCatalog {
    fn default() -> Self {
        Self::with_lru_limits(HOST_MEDIA_LRU_MAX_BYTES, HOST_MEDIA_LRU_MAX_ENTRIES)
    }
}

impl HostMediaCatalog {
    pub(crate) fn with_lru_limits(max_bytes: usize, max_entries: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(HostMediaCatalogInner {
                allowed: HashMap::new(),
                index_generation: 0,
                live_revision: 0,
                indexed_parts: Default::default(),
                lru: BoundedMediaLru::new(max_bytes, max_entries),
                undo_retained: BoundedMediaLru::new(
                    HOST_UNDO_RETAINED_MAX_BYTES,
                    HOST_UNDO_RETAINED_MAX_ENTRIES,
                ),
                part_digest_cache: None,
                invalid_probes: HashMap::new(),
            })),
        }
    }

    /// Atomically replace the active room whitelist with the current workbook's referenced media.
    /// Any digest no longer referenced by the room is immediately removed from `allowed`.
    pub(crate) fn replace_whitelist(&self, entries: Vec<HostMediaEntry>) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.index_generation = g.index_generation.wrapping_add(1);
        g.indexed_parts.clear();
        g.allowed.clear();
        Self::install_entries(&mut g, entries);
    }

    /// Capture before dispatching a full overlay to a worker. A late result may
    /// still be used for this join, but must not overwrite the room's newer catalog.
    pub(crate) fn snapshot_revision(&self) -> (u64, u64) {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        (g.index_generation, g.live_revision)
    }

    pub(crate) fn publish_snapshot(
        &self,
        revision: (u64, u64),
        entries: Vec<HostMediaEntry>,
        cache: Option<(PackageSourceKey, BTreeMap<String, (u64, [u8; 32])>)>,
    ) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if (g.index_generation, g.live_revision) != revision {
            return;
        }
        g.index_generation = g.index_generation.wrapping_add(1);
        g.indexed_parts.clear();
        g.allowed.clear();
        Self::install_entries(&mut g, entries);
        if cache.is_some() {
            g.part_digest_cache = cache;
        }
    }

    pub(crate) fn begin_media_index(&self, parts: std::collections::BTreeSet<String>) -> u64 {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.index_generation = g.index_generation.wrapping_add(1);
        g.indexed_parts = parts;
        g.allowed.retain(|_, entry| {
            entry.parts.clear();
            entry.memory.is_some()
        });
        g.index_generation
    }

    pub(crate) fn retain_disk_parts(&self, parts: &std::collections::BTreeSet<String>) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.live_revision = g.live_revision.wrapping_add(1);
        g.indexed_parts.retain(|p| parts.contains(p));
        g.allowed.retain(|_, entry| {
            entry.parts.retain(|part, _| parts.contains(part));
            entry.preferred().is_some()
        });
    }

    pub(crate) fn finish_media_index(
        &self,
        generation: u64,
        mut entries: Vec<HostMediaEntry>,
        cache: Option<(PackageSourceKey, BTreeMap<String, (u64, [u8; 32])>)>,
    ) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if generation != g.index_generation {
            return;
        }
        entries.retain(
            |e| matches!(&e.source, HostMediaSource::PackagePart {part,..} if g.indexed_parts.contains(part)),
        );
        Self::install_entries(&mut g, entries);
        if cache.is_some() {
            g.part_digest_cache = cache;
        }
        g.indexed_parts.clear();
        g.index_generation = g.index_generation.wrapping_add(1);
    }

    fn install_entries(g: &mut HostMediaCatalogInner, entries: Vec<HostMediaEntry>) {
        for entry in entries {
            if entry.byte_len == 0 || entry.byte_len > MAX_MEDIA_ASSET_BYTES {
                continue;
            }
            g.allowed.entry(entry.sha256).or_default().insert(entry);
        }
    }

    /// Add or upgrade a single in-memory room asset (e.g., live picture or DISPIMG insert).
    pub(crate) fn upsert_in_memory(&self, sha256: [u8; 32], bytes: Arc<Vec<u8>>) {
        let byte_len = bytes.len() as u64;
        if byte_len == 0 || byte_len > MAX_MEDIA_ASSET_BYTES {
            return;
        }
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.live_revision = g.live_revision.wrapping_add(1);
        g.allowed.entry(sha256).or_default().insert(HostMediaEntry {
            sha256,
            byte_len,
            source: HostMediaSource::InMemory(Arc::clone(&bytes)),
        });
        g.lru.insert(sha256, bytes);
    }

    /// Stop serving, and holding, in-memory assets the workbook no longer shows. Undoing a
    /// deletion registers them again.
    pub(crate) fn release_unused_in_memory(&self, live: &BTreeMap<[u8; 32], Arc<Vec<u8>>>) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.live_revision = g.live_revision.wrapping_add(1);
        g.allowed.retain(|sha, entry| {
            if !live.contains_key(sha) {
                entry.memory = None;
            }
            entry.preferred().is_some()
        });
    }

    /// Retain raw bytes of a deleted floating picture so a subsequent room Undo can restore
    /// bytes locally on Host (even when unsaved) and re-authorize Gen 9 media pulls for Guests.
    pub(crate) fn retain_undo_bytes(&self, sha256: [u8; 32], bytes: Arc<Vec<u8>>) {
        let byte_len = bytes.len() as u64;
        if byte_len == 0 || byte_len > MAX_MEDIA_ASSET_BYTES {
            return;
        }
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .undo_retained
            .insert(sha256, bytes);
    }

    /// Retrieve previously retained deleted-picture bytes (falling back to the active LRU)
    /// and immediately re-authorize them in `allowed` for Guest pulls.
    pub(crate) fn restore_undo_bytes(&self, sha256: &[u8; 32]) -> Option<Arc<Vec<u8>>> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let bytes = g
            .undo_retained
            .get(sha256)
            .or_else(|| g.lru.get(sha256))?;
        let byte_len = bytes.len() as u64;
        if byte_len > 0 && byte_len <= MAX_MEDIA_ASSET_BYTES {
            g.live_revision = g.live_revision.wrapping_add(1);
            g.allowed.entry(*sha256).or_default().insert(HostMediaEntry {
                sha256: *sha256,
                byte_len,
                source: HostMediaSource::InMemory(Arc::clone(&bytes)),
            });
            g.lru.insert(*sha256, Arc::clone(&bytes));
        }
        Some(bytes)
    }

    /// Authorize a disk-backed package part in `allowed` without overriding an existing
    /// `InMemory` entry for the same digest (used when Undo restores a disk-backed >8 MiB picture).
    pub(crate) fn upsert_package_part(
        &self,
        sha256: [u8; 32],
        byte_len: u64,
        path: PathBuf,
        part: String,
        enc_password: Option<String>,
    ) {
        if byte_len == 0 || byte_len > MAX_MEDIA_ASSET_BYTES {
            return;
        }
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.live_revision = g.live_revision.wrapping_add(1);
        g.allowed.entry(sha256).or_default().insert(HostMediaEntry {
            sha256,
            byte_len,
            source: HostMediaSource::PackagePart { path, part, enc_password },
        });
    }

    /// Strict whitelist lookup for an authenticated peer's `MediaGet` request.
    pub(crate) fn lookup_allowed(
        &self,
        site: u32,
        sha256: &[u8; 32],
        now: Instant,
    ) -> Result<HostMediaEntry, HostMediaLookupError> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = g.allowed.get(sha256).and_then(HostMediaSources::preferred) {
            return Ok(entry.clone());
        }
        let slot = g.invalid_probes.entry(site).or_insert((now, 0));
        if now.saturating_duration_since(slot.0) >= HOST_INVALID_PROBE_WINDOW {
            *slot = (now, 1);
            return Err(HostMediaLookupError::Unauthorized);
        }
        slot.1 = slot.1.saturating_add(1);
        if slot.1 > HOST_INVALID_PROBE_MAX {
            Err(HostMediaLookupError::RateLimited)
        } else {
            Err(HostMediaLookupError::Unauthorized)
        }
    }

    pub(crate) fn get_cached_bytes(&self, sha256: &[u8; 32]) -> Option<Arc<Vec<u8>>> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .lru
            .get(sha256)
    }

    pub(crate) fn cache_bytes(&self, sha256: [u8; 32], bytes: Arc<Vec<u8>>) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .lru
            .insert(sha256, bytes);
    }

    pub(crate) fn cached_part_digests_if_fresh(
        &self,
        key: &PackageSourceKey,
    ) -> Option<BTreeMap<String, (u64, [u8; 32])>> {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.part_digest_cache
            .as_ref()
            .filter(|(k, _)| k == key)
            .map(|(_, map)| map.clone())
    }

    pub(crate) fn store_part_digests(
        &self,
        key: PackageSourceKey,
        map: BTreeMap<String, (u64, [u8; 32])>,
    ) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.part_digest_cache = Some((key, map));
    }

    pub(crate) fn invalidate_part_digests(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.part_digest_cache = None;
        g.index_generation = g.index_generation.wrapping_add(1);
        g.indexed_parts.clear();
    }

    pub(crate) fn forget_peer(&self, site: u32) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.invalid_probes.remove(&site);
    }

    pub(crate) fn clear(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.allowed.clear();
        g.index_generation = g.index_generation.wrapping_add(1);
        g.indexed_parts.clear();
        g.lru.clear();
        g.undo_retained.clear();
        g.part_digest_cache = None;
        g.invalid_probes.clear();
    }

    pub(crate) fn allowed_len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .allowed
            .len()
    }

    #[cfg(test)]
    pub(crate) fn lru_stats(&self) -> (usize, usize) {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        (g.lru.len(), g.lru.bytes_used())
    }
}

/// Result of a single low-priority media frame send attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MediaSendOutcome {
    Sent,
    Stalled,
    Closed,
}

/// Error codes sent back by host media workers (mirrors core `MediaErrorCode`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HostMediaServeError {
    NotFound,
    TooLarge,
    Busy,
    IoError,
}

/// Callback interface allowing `HostMediaSeederQueue` to stay decoupled from `net.rs` wire types.
pub(crate) trait MediaStreamSink: Send + Sync + 'static {
    fn send_chunk(
        &self,
        req_id: u64,
        sha256: [u8; 32],
        offset: u64,
        total: u64,
        chunk: &[u8],
        done: bool,
        timeout: Duration,
    ) -> MediaSendOutcome;

    fn send_error(
        &self,
        req_id: u64,
        sha256: [u8; 32],
        err: HostMediaServeError,
        timeout: Duration,
    ) -> MediaSendOutcome;
}

/// Callback reading a batch of parts from a package (file or decrypted archive bytes) in ONE open.
pub(crate) type BatchPackageReader = Arc<
    dyn Fn(&HostMediaSource, &[String]) -> HashMap<String, Vec<u8>> + Send + Sync + 'static,
>;

/// One queued media pull job on the host seeder pool.
pub(crate) struct HostMediaJob {
    pub(crate) site: u32,
    pub(crate) conn_id: u64,
    pub(crate) req_id: u64,
    pub(crate) sha256: [u8; 32],
    pub(crate) offset: u64,
    pub(crate) max_bytes: u32,
    pub(crate) priority: MediaPriority,
    pub(crate) entry: HostMediaEntry,
    pub(crate) alive: Arc<AtomicBool>,
    pub(crate) cancelled: Arc<AtomicBool>,
    pub(crate) sink: Arc<dyn MediaStreamSink>,
}

struct HostMediaSeederInner {
    queue: VecDeque<HostMediaJob>,
    per_peer_queued: HashMap<(u32, u64), usize>,
    in_flight_cancels: HashMap<(u32, u64, u64), Arc<AtomicBool>>,
    active_workers: usize,
    idle_workers: usize,
    max_workers: usize,
    stopped: bool,
    #[cfg(test)]
    pause_dequeue: bool,
}

/// Bounded-concurrency, priority-aware host media seeder pool with same-archive batching.
#[derive(Clone)]
pub(crate) struct HostMediaSeederQueue {
    inner: Arc<(Mutex<HostMediaSeederInner>, Condvar)>,
    catalog: HostMediaCatalog,
    batch_reader: BatchPackageReader,
    stopped: Arc<AtomicBool>,
}

impl HostMediaSeederQueue {
    pub(crate) fn new(catalog: HostMediaCatalog, batch_reader: BatchPackageReader) -> Self {
        Self::with_max_workers(catalog, batch_reader, HOST_MEDIA_SEEDER_MAX_WORKERS)
    }

    pub(crate) fn with_max_workers(
        catalog: HostMediaCatalog,
        batch_reader: BatchPackageReader,
        max_workers: usize,
    ) -> Self {
        Self {
            inner: Arc::new((
                Mutex::new(HostMediaSeederInner {
                    queue: VecDeque::new(),
                    per_peer_queued: HashMap::new(),
                    in_flight_cancels: HashMap::new(),
                    active_workers: 0,
                    idle_workers: 0,
                    max_workers: max_workers.max(1),
                    stopped: false,
                    #[cfg(test)]
                    pause_dequeue: false,
                }),
                Condvar::new(),
            )),
            catalog,
            batch_reader,
            stopped: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Enqueue a whitelisted media pull without blocking the caller.
    /// Returns `false` if stopped, duplicate `(site, conn_id, req_id)`, or peer/global queue full.
    pub(crate) fn enqueue(&self, job: HostMediaJob) -> bool {
        let (lock, cvar) = &*self.inner;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        if g.stopped {
            return false;
        }
        let req_key = (job.site, job.conn_id, job.req_id);
        if g.in_flight_cancels.contains_key(&req_key)
            || g.queue
                .iter()
                .any(|j| j.site == job.site && j.conn_id == job.conn_id && j.req_id == job.req_id)
        {
            return false;
        }
        let peer_key = (job.site, job.conn_id);
        let peer_count = g.per_peer_queued.get(&peer_key).copied().unwrap_or(0);
        if g.queue.len() >= HOST_MEDIA_SEEDER_MAX_PENDING
            || peer_count >= HOST_MEDIA_SEEDER_MAX_PER_PEER
        {
            let sink = Arc::clone(&job.sink);
            let req_id = job.req_id;
            let sha = job.sha256;
            drop(g);
            let _ = sink.send_error(
                req_id,
                sha,
                HostMediaServeError::Busy,
                Duration::from_millis(50),
            );
            return false;
        }
        *g.per_peer_queued.entry(peer_key).or_insert(0) += 1;
        // Insert in priority order (Urgent > Viewport > Background), FIFO within same priority.
        let insert_pos = g
            .queue
            .iter()
            .position(|existing| existing.priority < job.priority)
            .unwrap_or(g.queue.len());
        g.queue.insert(insert_pos, job);

        let need_spawn = g.queue.len() > g.idle_workers && g.active_workers < g.max_workers;
        if need_spawn {
            g.active_workers += 1;
            let runner = Arc::clone(&self.inner);
            let catalog = self.catalog.clone();
            let reader = Arc::clone(&self.batch_reader);
            let stopped = Arc::clone(&self.stopped);
            drop(g);
            let spawned = std::thread::Builder::new()
                .name("cellan-media-seeder".into())
                .spawn(move || {
                    set_media_worker_below_normal_priority();
                    let _heap_guard = crate::recalc_sched::CollectThreadHeapGuard;
                    run_media_seeder_worker(runner, catalog, reader, stopped);
                });
            if spawned.is_err() {
                let mut g_err = lock.lock().unwrap_or_else(|e| e.into_inner());
                g_err.active_workers = g_err.active_workers.saturating_sub(1);
                if g_err.active_workers > 0 {
                    cvar.notify_one();
                    return true;
                }
                let removed_job = g_err
                    .queue
                    .iter()
                    .rposition(|j| {
                        j.site == req_key.0 && j.conn_id == req_key.1 && j.req_id == req_key.2
                    })
                    .and_then(|pos| {
                        g_err.queue.remove(pos).inspect(|removed| {
                            decrement_peer_queued(
                                &mut g_err.per_peer_queued,
                                (removed.site, removed.conn_id),
                            );
                        })
                    });
                drop(g_err);
                if let Some(removed) = removed_job {
                    let _ = removed.sink.send_error(
                        removed.req_id,
                        removed.sha256,
                        HostMediaServeError::Busy,
                        Duration::from_millis(50),
                    );
                }
                return false;
            }
        } else {
            cvar.notify_one();
        }
        true
    }

    /// Cancel one request (`req_id != 0`) or all requests (`req_id == 0`) for a peer connection.
    pub(crate) fn cancel_peer(&self, site: u32, conn_id: u64, req_id: u64) {
        let (lock, cvar) = &*self.inner;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut removed_count = 0usize;
        g.queue.retain(|j| {
            let hit = j.site == site && j.conn_id == conn_id && (req_id == 0 || j.req_id == req_id);
            if hit {
                j.cancelled.store(true, Ordering::Release);
                removed_count += 1;
            }
            !hit
        });
        if removed_count > 0 {
            let key = (site, conn_id);
            if let Some(cnt) = g.per_peer_queued.get_mut(&key) {
                *cnt = cnt.saturating_sub(removed_count);
                if *cnt == 0 {
                    g.per_peer_queued.remove(&key);
                }
            }
        }
        for (&(s, c, r), flag) in &g.in_flight_cancels {
            if s == site && c == conn_id && (req_id == 0 || r == req_id) {
                flag.store(true, Ordering::Release);
            }
        }
        cvar.notify_all();
    }

    /// Stop the host media seeder pool, cancel all queued and active transfers, and wake workers.
    pub(crate) fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        let (lock, cvar) = &*self.inner;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        g.stopped = true;
        for j in g.queue.drain(..) {
            j.cancelled.store(true, Ordering::Release);
        }
        g.per_peer_queued.clear();
        for flag in g.in_flight_cancels.values() {
            flag.store(true, Ordering::Release);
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
}

fn decrement_peer_queued(map: &mut HashMap<(u32, u64), usize>, key: (u32, u64)) {
    if let Some(cnt) = map.get_mut(&key) {
        *cnt = cnt.saturating_sub(1);
        if *cnt == 0 {
            map.remove(&key);
        }
    }
}

fn same_archive_group(a: &HostMediaSource, b: &HostMediaSource) -> bool {
    match (a, b) {
        (
            HostMediaSource::PackagePart {
                path: pa,
                enc_password: ea,
                ..
            },
            HostMediaSource::PackagePart {
                path: pb,
                enc_password: eb,
                ..
            },
        ) => pa == pb && ea == eb,
        _ => false,
    }
}

fn source_part_name(src: &HostMediaSource) -> Option<&str> {
    match src {
        HostMediaSource::PackagePart { part, .. } => Some(part.as_str()),
        HostMediaSource::InMemory(_) => None,
    }
}

struct MediaWorkerGuard {
    inner: Arc<(Mutex<HostMediaSeederInner>, Condvar)>,
    released: bool,
}

impl Drop for MediaWorkerGuard {
    fn drop(&mut self) {
        if !self.released {
            let (lock, cvar) = &*self.inner;
            let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
            g.active_workers = g.active_workers.saturating_sub(1);
            cvar.notify_all();
        }
    }
}

struct MediaInFlightGuard {
    inner: Arc<(Mutex<HostMediaSeederInner>, Condvar)>,
    key: Option<(u32, u64, u64)>,
}

impl Drop for MediaInFlightGuard {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            let (lock, _) = &*self.inner;
            let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
            g.in_flight_cancels.remove(&key);
        }
    }
}

fn run_media_seeder_worker(
    runner: Arc<(Mutex<HostMediaSeederInner>, Condvar)>,
    catalog: HostMediaCatalog,
    batch_reader: BatchPackageReader,
    stopped: Arc<AtomicBool>,
) {
    let mut worker_guard = MediaWorkerGuard {
        inner: Arc::clone(&runner),
        released: false,
    };
    let (lock, cvar) = &*runner;
    loop {
        let (job, extra_batch_parts) = {
            let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
            let mut idle_deadline: Option<Instant> = None;
            loop {
                if g.stopped {
                    g.queue.clear();
                    g.per_peer_queued.clear();
                    g.active_workers = g.active_workers.saturating_sub(1);
                    worker_guard.released = true;
                    return;
                }
                #[cfg(test)]
                let paused = g.pause_dequeue;
                #[cfg(not(test))]
                let paused = false;
                if !paused && let Some(j) = g.queue.pop_front() {
                    decrement_peer_queued(&mut g.per_peer_queued, (j.site, j.conn_id));
                    let req_key = (j.site, j.conn_id, j.req_id);
                    g.in_flight_cancels.insert(req_key, Arc::clone(&j.cancelled));
                    // Collect up to HOST_MEDIA_SEEDER_BATCH_MAX additional queued parts from the
                    // same package archive so one ZIP/OLE open hydrates the host LRU for the whole wave.
                    let mut batch_parts: Vec<(String, [u8; 32], u64)> = Vec::new();
                    if let Some(first_part) = source_part_name(&j.entry.source) {
                        batch_parts.push((first_part.to_owned(), j.sha256, j.entry.byte_len));
                        let mut seen_parts = HashSet::new();
                        seen_parts.insert(first_part.to_owned());
                        for queued in &g.queue {
                            if batch_parts.len() >= HOST_MEDIA_SEEDER_BATCH_MAX {
                                break;
                            }
                            if same_archive_group(&j.entry.source, &queued.entry.source)
                                && let Some(p) = source_part_name(&queued.entry.source)
                                && seen_parts.insert(p.to_owned())
                            {
                                batch_parts.push((
                                    p.to_owned(),
                                    queued.sha256,
                                    queued.entry.byte_len,
                                ));
                            }
                        }
                    }
                    break (j, batch_parts);
                }
                let deadline = *idle_deadline
                    .get_or_insert_with(|| Instant::now() + HOST_MEDIA_SEEDER_IDLE_TTL);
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

        let _flight = MediaInFlightGuard {
            inner: Arc::clone(&runner),
            key: Some((job.site, job.conn_id, job.req_id)),
        };
        serve_single_media_job(&job, &extra_batch_parts, &catalog, &batch_reader, &stopped);
    }
}

fn serve_single_media_job(
    job: &HostMediaJob,
    batch_parts: &[(String, [u8; 32], u64)],
    catalog: &HostMediaCatalog,
    batch_reader: &BatchPackageReader,
    stopped: &AtomicBool,
) {
    if stopped.load(Ordering::Acquire)
        || !job.alive.load(Ordering::Acquire)
        || job.cancelled.load(Ordering::Acquire)
    {
        return;
    }

    let bytes: Arc<Vec<u8>> = if let HostMediaSource::InMemory(mem) = &job.entry.source {
        Arc::clone(mem)
    } else if let Some(cached) = catalog.get_cached_bytes(&job.sha256) {
        cached
    } else {
        // Filter out parts already in LRU so we only extract missing ones in a single archive open.
        let missing_parts: Vec<String> = batch_parts
            .iter()
            .filter(|(_, sha, _)| *sha == job.sha256 || catalog.get_cached_bytes(sha).is_none())
            .map(|(part, _, _)| part.clone())
            .collect();
        if missing_parts.is_empty() {
            let _ = job.sink.send_error(
                job.req_id,
                job.sha256,
                HostMediaServeError::NotFound,
                HOST_MEDIA_CHUNK_STALL_TIMEOUT,
            );
            return;
        }
        let mut loaded = (batch_reader)(&job.entry.source, &missing_parts);
        let mut target_bytes: Option<Arc<Vec<u8>>> = None;
        for (part, sha, expected_len) in batch_parts {
            let Some(raw) = loaded.remove(part) else {
                continue;
            };
            if raw.is_empty() || raw.len() as u64 > MAX_MEDIA_ASSET_BYTES {
                continue;
            }
            // Fail closed if the on-disk archive was modified externally after indexing.
            if raw.len() as u64 != *expected_len || sha256_digest(&raw) != *sha {
                continue;
            }
            let arc = Arc::new(raw);
            catalog.cache_bytes(*sha, Arc::clone(&arc));
            if *sha == job.sha256 {
                target_bytes = Some(arc);
            }
        }
        match target_bytes {
            Some(found) => found,
            None => {
                let _ = job.sink.send_error(
                    job.req_id,
                    job.sha256,
                    HostMediaServeError::IoError,
                    HOST_MEDIA_CHUNK_STALL_TIMEOUT,
                );
                return;
            }
        }
    };

    let total = bytes.len() as u64;
    if total == 0 || total > MAX_MEDIA_ASSET_BYTES {
        let _ = job.sink.send_error(
            job.req_id,
            job.sha256,
            HostMediaServeError::TooLarge,
            HOST_MEDIA_CHUNK_STALL_TIMEOUT,
        );
        return;
    }
    if job.offset >= total {
        let _ = job.sink.send_error(
            job.req_id,
            job.sha256,
            HostMediaServeError::NotFound,
            HOST_MEDIA_CHUNK_STALL_TIMEOUT,
        );
        return;
    }
    let end = if job.max_bytes == 0 {
        total
    } else {
        job.offset
            .saturating_add(u64::from(job.max_bytes))
            .min(total)
    };
    let mut cursor = job.offset as usize;
    let end_usize = end as usize;
    while cursor < end_usize {
        if stopped.load(Ordering::Acquire)
            || !job.alive.load(Ordering::Acquire)
            || job.cancelled.load(Ordering::Acquire)
        {
            return;
        }
        let next = cursor.saturating_add(MEDIA_CHUNK_DEFAULT_BYTES).min(end_usize);
        let done = next == end_usize;
        let outcome = job.sink.send_chunk(
            job.req_id,
            job.sha256,
            cursor as u64,
            total,
            &bytes[cursor..next],
            done,
            HOST_MEDIA_CHUNK_STALL_TIMEOUT,
        );
        if outcome != MediaSendOutcome::Sent {
            if outcome == MediaSendOutcome::Stalled
                && !stopped.load(Ordering::Acquire)
                && job.alive.load(Ordering::Acquire)
                && !job.cancelled.load(Ordering::Acquire)
            {
                let _ = job.sink.send_error(
                    job.req_id,
                    job.sha256,
                    HostMediaServeError::Busy,
                    Duration::from_millis(200),
                );
            }
            return;
        }
        cursor = next;
    }
}

fn set_media_worker_below_normal_priority() {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
        };
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
}

// ============================================================================
// 4. Guest-Side Bounded Chunk Reassembler (Net Reader Thread)
// ============================================================================

struct ActiveMediaAssembly {
    conn_gen: u64,
    sha256: [u8; 32],
    total: u64,
    received: u64,
    buf: Vec<u8>,
    hasher: Sha256,
}

#[derive(Debug)]
pub(crate) enum ReassemblyOutcome {
    InProgress {
        received: u64,
        #[allow(dead_code)]
        total: u64,
    },
    Completed {
        conn_gen: u64,
        sha256: [u8; 32],
        bytes: Arc<Vec<u8>>,
    },
    Failed {
        conn_gen: u64,
        sha256: [u8; 32],
        retryable: bool,
        reason: &'static str,
    },
    Ignored,
}

/// Maximum aborted request IDs remembered simultaneously to suppress trailing chunks.
const GUEST_REASSEMBLY_MAX_ABORTED: usize = 4_096;

/// Bounded chunk reassembler with sequential offset validation and streaming SHA-256 verification.
pub(crate) struct GuestMediaReassembler {
    conn_gen: u64,
    active: HashMap<u64, ActiveMediaAssembly>,
    /// Maps aborted `req_id` -> monotonic `abort_seq` so late-final-chunk tombstones can be
    /// compacted safely without colliding with or evicting newer entries.
    aborted: HashMap<u64, u64>,
    aborted_order: VecDeque<(u64, u64)>,
    next_abort_seq: u64,
    buffered_bytes: usize,
    reserved_bytes: usize,
    max_buffered_bytes: usize,
}

impl Default for GuestMediaReassembler {
    fn default() -> Self {
        Self::with_budget(GUEST_REASSEMBLY_MAX_BYTES)
    }
}

impl GuestMediaReassembler {
    pub(crate) fn with_budget(max_buffered_bytes: usize) -> Self {
        Self {
            conn_gen: 0,
            active: HashMap::new(),
            aborted: HashMap::new(),
            aborted_order: VecDeque::new(),
            next_abort_seq: 0,
            buffered_bytes: 0,
            reserved_bytes: 0,
            max_buffered_bytes,
        }
    }

    pub(crate) fn reset_for_connection(&mut self, conn_gen: u64) {
        self.conn_gen = conn_gen;
        self.clear();
    }

    pub(crate) fn clear(&mut self) {
        self.active.clear();
        self.aborted.clear();
        self.aborted_order.clear();
        if self.aborted_order.capacity() > GUEST_REASSEMBLY_MAX_ABORTED.saturating_mul(2) {
            self.aborted_order.shrink_to(GUEST_REASSEMBLY_MAX_ABORTED);
        }
        self.next_abort_seq = 0;
        self.buffered_bytes = 0;
        self.reserved_bytes = 0;
    }

    fn trim_stale_aborted_front(&mut self) {
        while let Some(&(id, seq)) = self.aborted_order.front() {
            if self.aborted.get(&id) == Some(&seq) {
                break;
            }
            self.aborted_order.pop_front();
        }
    }

    fn clear_aborted(&mut self, req_id: u64) {
        if self.aborted.remove(&req_id).is_some() {
            if self.aborted.is_empty() {
                self.aborted_order.clear();
            } else {
                self.trim_stale_aborted_front();
            }
        }
    }

    fn mark_aborted(&mut self, req_id: u64) {
        if req_id == 0 || self.aborted.contains_key(&req_id) {
            return;
        }
        self.next_abort_seq = self.next_abort_seq.wrapping_add(1);
        let seq = self.next_abort_seq;
        self.aborted.insert(req_id, seq);
        self.aborted_order.push_back((req_id, seq));
        self.trim_stale_aborted_front();
        if self.aborted_order.len() > GUEST_REASSEMBLY_MAX_ABORTED
            && self.aborted_order.len() > self.aborted.len()
        {
            self.aborted_order
                .retain(|&(id, s)| self.aborted.get(&id) == Some(&s));
        }
        while self.aborted.len() > GUEST_REASSEMBLY_MAX_ABORTED
            || self.aborted_order.len() > GUEST_REASSEMBLY_MAX_ABORTED
        {
            let Some((old_id, old_seq)) = self.aborted_order.pop_front() else {
                break;
            };
            if self.aborted.get(&old_id) == Some(&old_seq) {
                self.aborted.remove(&old_id);
            }
        }
    }

    pub(crate) fn cancel_request(&mut self, req_id: u64) {
        if let Some(removed) = self.active.remove(&req_id) {
            self.buffered_bytes = self.buffered_bytes.saturating_sub(removed.buf.len());
            self.reserved_bytes = self.reserved_bytes.saturating_sub(removed.total as usize);
        }
    }

    /// Cancel an active stream AND mark `req_id` aborted so any trailing in-flight chunks
    /// return `ReassemblyOutcome::Ignored` instead of emitting spurious `Failed` events.
    pub(crate) fn abort_request(&mut self, req_id: u64) {
        self.cancel_request(req_id);
        self.mark_aborted(req_id);
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn accept_chunk(
        &mut self,
        conn_gen: u64,
        req_id: u64,
        sha256: [u8; 32],
        offset: u64,
        total: u64,
        chunk: &[u8],
        done: bool,
    ) -> ReassemblyOutcome {
        if conn_gen != self.conn_gen || req_id == 0 {
            return ReassemblyOutcome::Ignored;
        }
        if self.aborted.contains_key(&req_id) {
            if done {
                self.clear_aborted(req_id);
            }
            return ReassemblyOutcome::Ignored;
        }
        if total == 0
            || total > MAX_MEDIA_ASSET_BYTES
            || offset.saturating_add(chunk.len() as u64) > total
            || (chunk.is_empty() && !done)
        {
            self.cancel_request(req_id);
            if !done {
                self.mark_aborted(req_id);
            }
            return ReassemblyOutcome::Failed {
                conn_gen,
                sha256,
                retryable: false,
                reason: "媒体分片偏移或长度异常",
            };
        }

        if !self.active.contains_key(&req_id) {
            if offset != 0 {
                if !done {
                    self.mark_aborted(req_id);
                }
                return ReassemblyOutcome::Failed {
                    conn_gen,
                    sha256,
                    retryable: true,
                    reason: "媒体首片偏移不为 0",
                };
            }
            let needed = total as usize;
            let budget_exceeded = !self.active.is_empty()
                && self.reserved_bytes.saturating_add(needed) > self.max_buffered_bytes;
            if budget_exceeded {
                if !done {
                    self.mark_aborted(req_id);
                }
                return ReassemblyOutcome::Failed {
                    conn_gen,
                    sha256,
                    retryable: true,
                    reason: "客户端媒体重组缓冲已满",
                };
            }
            let cap = needed.min(256 * 1024);
            self.reserved_bytes = self.reserved_bytes.saturating_add(needed);
            self.active.insert(
                req_id,
                ActiveMediaAssembly {
                    conn_gen,
                    sha256,
                    total,
                    received: 0,
                    buf: Vec::with_capacity(cap),
                    hasher: Sha256::new(),
                },
            );
        }

        let active_len = self.active.len();
        let Some(entry) = self.active.get_mut(&req_id) else {
            return ReassemblyOutcome::Ignored;
        };
        if entry.sha256 != sha256 || entry.total != total || offset != entry.received {
            self.cancel_request(req_id);
            if !done {
                self.mark_aborted(req_id);
            }
            return ReassemblyOutcome::Failed {
                conn_gen,
                sha256,
                retryable: true,
                reason: "媒体分片乱序或校验头不一致",
            };
        }
        let next_buffered = self.buffered_bytes.saturating_add(chunk.len());
        if active_len > 1 && next_buffered > self.max_buffered_bytes {
            self.cancel_request(req_id);
            if !done {
                self.mark_aborted(req_id);
            }
            return ReassemblyOutcome::Failed {
                conn_gen,
                sha256,
                retryable: true,
                reason: "客户端媒体重组缓冲超限",
            };
        }
        entry.buf.extend_from_slice(chunk);
        entry.hasher.update(chunk);
        entry.received = entry.received.saturating_add(chunk.len() as u64);
        self.buffered_bytes = next_buffered;

        if !done {
            return ReassemblyOutcome::InProgress {
                received: entry.received,
                total: entry.total,
            };
        }

        let finished = self.active.remove(&req_id).expect("active entry present");
        self.buffered_bytes = self.buffered_bytes.saturating_sub(finished.buf.len());
        self.reserved_bytes = self.reserved_bytes.saturating_sub(finished.total as usize);
        if finished.received != finished.total {
            return ReassemblyOutcome::Failed {
                conn_gen,
                sha256,
                retryable: true,
                reason: "媒体传输提前结束，字节不完整",
            };
        }
        let actual_digest = finished.hasher.finalize();
        if actual_digest.as_slice() != finished.sha256 {
            return ReassemblyOutcome::Failed {
                conn_gen,
                sha256,
                retryable: false,
                reason: "媒体 SHA-256 完整性校验未通过",
            };
        }
        ReassemblyOutcome::Completed {
            conn_gen: finished.conn_gen,
            sha256: finished.sha256,
            bytes: Arc::new(finished.buf),
        }
    }

    pub(crate) fn buffered_bytes(&self) -> usize {
        self.buffered_bytes
    }

    pub(crate) fn active_len(&self) -> usize {
        self.active.len()
    }
}

// ============================================================================
// 5. Guest-Side 3-Tier Pull Scheduler & Per-Document Media State (DocCollabState)
// ============================================================================

/// Floating picture manifest entry extracted from `CellShiftOverlay` for guest scheduling.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ManifestPictureRef {
    pub(crate) part: String,
    pub(crate) sha256: [u8; 32],
    pub(crate) byte_len: u64,
    pub(crate) needs_fetch: bool,
}

/// DISPIMG (`cell_images`) metadata entry extracted from `CellShiftOverlay` for guest scheduling.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PendingCellImageMeta {
    pub(crate) id: String,
    pub(crate) ext: String,
    pub(crate) alt: String,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) sha256: [u8; 32],
    pub(crate) byte_len: u64,
    pub(crate) needs_fetch: bool,
}

/// Render state queried by `grid/canvas.rs` for floating pictures whose `pic.data` is `None`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RemotePartState {
    NotTracked,
    Loading([u8; 32]),
    Failed([u8; 32]),
}

/// Outbound pull request scheduled by `GuestMediaState`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MediaDispatchReq {
    pub(crate) req_id: u64,
    pub(crate) sha256: [u8; 32],
    pub(crate) priority: MediaPriority,
}

/// Targets to hydrate into the workbook once a SHA-256 asset completes download or cache load.
#[derive(Clone, Debug)]
pub(crate) struct HydrationTargets {
    #[allow(dead_code)]
    pub(crate) sha256: [u8; 32],
    pub(crate) parts: Vec<String>,
    pub(crate) cell_images: Vec<PendingCellImageMeta>,
}

/// Deferred local Save-As queued while remote media backfill finishes.
pub(crate) struct DeferredMediaSave {
    pub(crate) doc_uid: u64,
    pub(crate) force_dialog: bool,
    pub(crate) chosen: Option<sheetcore::xlsx::SaveTarget>,
}

/// Result produced by a background local-cache / local-ZIP verification worker for a snapshot.
pub(crate) struct CacheProbeBatch {
    pub(crate) conn_gen: u64,
    pub(crate) hits: Vec<([u8; 32], Arc<Vec<u8>>)>,
    pub(crate) local_disk_verified_parts: Vec<String>,
    pub(crate) needs_network_digests: Vec<[u8; 32]>,
}

struct PendingMediaAsset {
    sha256: [u8; 32],
    byte_len: u64,
    priority: MediaPriority,
    order_seq: u64,
    parts: Vec<String>,
    cell_images: Vec<PendingCellImageMeta>,
    in_flight_req_id: Option<u64>,
    in_flight_since: Option<Instant>,
    retries: u8,
    retry_after: Option<Instant>,
    awaiting_cache_probe: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct FailedMediaAsset {
    #[allow(dead_code)]
    pub(crate) sha256: [u8; 32],
    pub(crate) parts: Vec<String>,
    #[allow(dead_code)]
    pub(crate) cell_images: Vec<PendingCellImageMeta>,
    #[allow(dead_code)]
    pub(crate) reason: String,
}

/// Per-document guest media pull scheduler, progress tracker, and Save-As guard state.
/// Owned by `DocCollabState` inside `DocSession` so it travels cleanly across active/parked tabs.
#[derive(Default)]
pub(crate) struct GuestMediaState {
    conn_gen: u64,
    media_channel_active: bool,
    part_to_digest: HashMap<String, [u8; 32]>,
    /// Remote `DISPIMG` cell-image IDs advertised by a Gen 9 snapshot (`needs_fetch == true`)
    /// that have not yet finished hydrating locally. Kept separate from offline/arbitrary
    /// `=DISPIMG(...)` formulas and retained across `LeaveRoom` until hydrated or host failover.
    /// Boxed to stay within `DocState`'s stack-size ratchet.
    unhydrated_remote_dispimg: Option<Box<std::collections::BTreeSet<String>>>,
    pending: HashMap<[u8; 32], PendingMediaAsset>,
    failed: HashMap<[u8; 32], FailedMediaAsset>,
    total_assets: usize,
    completed_assets: usize,
    total_bytes: u64,
    completed_bytes: u64,
    next_req_id: u64,
    next_order_seq: u64,
    save_after_media: Option<DeferredMediaSave>,
    cache_probe_rx: Option<Receiver<CacheProbeBatch>>,
    cache_probe_cancel: Option<Arc<AtomicBool>>,
    /// Session-scoped counters for diagnostics & automated tests.
    pub(crate) network_requests_sent: u64,
    pub(crate) cache_hits: u64,
    pub(crate) disk_fast_path_skipped: u64,
}

impl GuestMediaState {
    pub(crate) fn clear(&mut self) {
        self.clear_keeping_unhydrated_remote_dispimg();
        self.unhydrated_remote_dispimg = None;
    }

    /// Tear down active media-channel scheduling (e.g. on `LeaveRoom` or reconnect error)
    /// while preserving `unhydrated_remote_dispimg` so a guest that exited mid-sync still
    /// cannot silently save broken remote `DISPIMG` cells.
    pub(crate) fn clear_keeping_unhydrated_remote_dispimg(&mut self) {
        self.cancel_cache_probe();
        self.conn_gen = 0;
        self.media_channel_active = false;
        self.part_to_digest.clear();
        self.pending.clear();
        self.failed.clear();
        self.total_assets = 0;
        self.completed_assets = 0;
        self.total_bytes = 0;
        self.completed_bytes = 0;
        self.save_after_media = None;
    }

    /// Return sorted remote `DISPIMG` IDs that were queued by a Gen 9 snapshot and are still
    /// missing from `wb.cell_images` while referenced by the live workbook.
    pub(crate) fn unhydrated_remote_dispimg_ids(&self, wb: &sheetcore::Workbook) -> Vec<String> {
        let Some(set) = self.unhydrated_remote_dispimg.as_deref() else {
            return Vec::new();
        };
        if set.is_empty() {
            return Vec::new();
        }
        let has_dynamic = sheetcore::cell_images::has_dynamic_dispimg_formulas(wb);
        let live_ids = if has_dynamic {
            HashSet::new()
        } else {
            sheetcore::cell_images::formula_image_ids(wb)
        };
        set.iter()
            .filter(|id| {
                !wb.cell_images.contains_key(id.as_str())
                    && (has_dynamic || live_ids.contains(id.as_str()))
            })
            .cloned()
            .collect()
    }

    /// Whether the room lists another picture under one of these ids that is still on its way.
    pub(crate) fn awaits_other_cell_image(&self, incoming: &sheetcore::cell_images::Assets) -> bool {
        let waiting = self
            .pending
            .values()
            .flat_map(|p| &p.cell_images)
            .chain(self.failed.values().flat_map(|f| &f.cell_images));
        waiting.into_iter().any(|meta| {
            incoming.get(&meta.id).is_some_and(|img| {
                img.media_digest().sha256 != meta.sha256
                    || (img.ext.as_str(), img.alt.as_str()) != (meta.ext.as_str(), meta.alt.as_str())
                    || (img.width, img.height) != (meta.width, meta.height)
            })
        })
    }

    pub(crate) fn has_unhydrated_remote_dispimg(&self, wb: &sheetcore::Workbook) -> bool {
        !self.unhydrated_remote_dispimg_ids(wb).is_empty()
    }

    pub(crate) fn cancel_cache_probe(&mut self) {
        if let Some(flag) = self.cache_probe_cancel.take() {
            flag.store(true, Ordering::Release);
        }
        self.cache_probe_rx = None;
    }

    pub(crate) fn conn_gen(&self) -> u64 {
        self.conn_gen
    }

    pub(crate) fn is_active(&self) -> bool {
        self.media_channel_active
    }

    pub(crate) fn set_conn_gen(&mut self, conn_gen: u64, media_channel_active: bool) {
        if self.conn_gen != conn_gen {
            self.cancel_cache_probe();
            self.conn_gen = conn_gen;
            for item in self.pending.values_mut() {
                item.in_flight_req_id = None;
                item.in_flight_since = None;
                item.retry_after = None;
                item.awaiting_cache_probe = false;
            }
        }
        self.media_channel_active = media_channel_active;
    }

    /// Reconcile guest media tracking against the latest authoritative overlay manifest.
    pub(crate) fn reset_from_manifest(
        &mut self,
        conn_gen: u64,
        media_channel_active: bool,
        pictures: Vec<ManifestPictureRef>,
        cell_images: Vec<PendingCellImageMeta>,
        defer_until_cache_probe: bool,
    ) {
        self.cancel_cache_probe();
        self.conn_gen = conn_gen;
        self.media_channel_active = media_channel_active;
        self.part_to_digest.clear();
        self.unhydrated_remote_dispimg = None;
        self.pending.clear();
        self.failed.clear();
        self.total_assets = 0;
        self.completed_assets = 0;
        self.total_bytes = 0;
        self.completed_bytes = 0;

        for pic in pictures {
            self.part_to_digest.insert(pic.part.clone(), pic.sha256);
            if !pic.needs_fetch {
                self.disk_fast_path_skipped = self.disk_fast_path_skipped.saturating_add(1);
                continue;
            }
            let seq = self.next_order_seq;
            self.next_order_seq = self.next_order_seq.saturating_add(1);
            let entry = self.pending.entry(pic.sha256).or_insert_with(|| PendingMediaAsset {
                sha256: pic.sha256,
                byte_len: pic.byte_len,
                priority: MediaPriority::Background,
                order_seq: seq,
                parts: Vec::new(),
                cell_images: Vec::new(),
                in_flight_req_id: None,
                in_flight_since: None,
                retries: 0,
                retry_after: None,
                awaiting_cache_probe: defer_until_cache_probe,
            });
            if !entry.parts.iter().any(|p| p == &pic.part) {
                entry.parts.push(pic.part);
            }
        }

        for img in cell_images {
            if !img.needs_fetch {
                self.disk_fast_path_skipped = self.disk_fast_path_skipped.saturating_add(1);
                continue;
            }
            self.unhydrated_remote_dispimg
                .get_or_insert_with(|| Box::new(std::collections::BTreeSet::new()))
                .insert(img.id.clone());
            let seq = self.next_order_seq;
            self.next_order_seq = self.next_order_seq.saturating_add(1);
            let entry = self.pending.entry(img.sha256).or_insert_with(|| PendingMediaAsset {
                sha256: img.sha256,
                byte_len: img.byte_len,
                priority: MediaPriority::Background,
                order_seq: seq,
                parts: Vec::new(),
                cell_images: Vec::new(),
                in_flight_req_id: None,
                in_flight_since: None,
                retries: 0,
                retry_after: None,
                awaiting_cache_probe: defer_until_cache_probe,
            });
            if !entry.cell_images.iter().any(|c| c.id == img.id) {
                entry.cell_images.push(img);
            }
        }

        self.total_assets = self.pending.len();
        self.total_bytes = self.pending.values().map(|p| p.byte_len).sum();
    }

    pub(crate) fn install_cache_probe(
        &mut self,
        rx: Receiver<CacheProbeBatch>,
        cancel: Arc<AtomicBool>,
    ) {
        self.cancel_cache_probe();
        self.cache_probe_rx = Some(rx);
        self.cache_probe_cancel = Some(cancel);
    }

    /// Poll completed off-UI-thread cache/local-disk probes, returning `(conn_gen, hits)` to hydrate.
    pub(crate) fn poll_cache_probe(&mut self) -> Option<Vec<(HydrationTargets, Arc<Vec<u8>>)>> {
        let rx = self.cache_probe_rx.as_ref()?;
        let batch = match rx.try_recv() {
            Ok(b) => b,
            Err(std::sync::mpsc::TryRecvError::Empty) => return None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.cache_probe_rx = None;
                self.cache_probe_cancel = None;
                for item in self.pending.values_mut() {
                    item.awaiting_cache_probe = false;
                }
                return Some(Vec::new());
            }
        };
        self.cache_probe_rx = None;
        self.cache_probe_cancel = None;
        if batch.conn_gen != self.conn_gen {
            return None;
        }
        // Release local-disk verified parts without network fetch.
        if !batch.local_disk_verified_parts.is_empty() {
            let verified_set: HashSet<&str> = batch
                .local_disk_verified_parts
                .iter()
                .map(String::as_str)
                .collect();
            let mut drop_digests = Vec::new();
            for (&sha, item) in &mut self.pending {
                item.parts.retain(|p| !verified_set.contains(p.as_str()));
                if item.parts.is_empty() && item.cell_images.is_empty() {
                    drop_digests.push(sha);
                }
            }
            for sha in drop_digests {
                if let Some(done) = self.pending.remove(&sha) {
                    self.completed_assets = self.completed_assets.saturating_add(1);
                    self.completed_bytes = self.completed_bytes.saturating_add(done.byte_len);
                    self.disk_fast_path_skipped = self.disk_fast_path_skipped.saturating_add(1);
                }
            }
        }
        let mut hydrated = Vec::with_capacity(batch.hits.len());
        for (sha, bytes) in batch.hits {
            if let Some(targets) = self.on_asset_ready(batch.conn_gen, sha) {
                self.cache_hits = self.cache_hits.saturating_add(1);
                hydrated.push((targets, bytes));
            }
        }
        for sha in batch.needs_network_digests {
            if let Some(item) = self.pending.get_mut(&sha) {
                item.awaiting_cache_probe = false;
            }
        }
        for item in self.pending.values_mut() {
            item.awaiting_cache_probe = false;
        }
        Some(hydrated)
    }

    pub(crate) fn pending_digests_snapshot(&self) -> Vec<([u8; 32], u64, usize)> {
        self.pending
            .values()
            .map(|p| (p.sha256, p.byte_len, p.parts.len() + p.cell_images.len()))
            .collect()
    }

    /// O(1) lookup for texture cache keying (`media#<hex>@<max_dim>`).
    pub(crate) fn digest_for_part(&self, part: &str) -> Option<[u8; 32]> {
        self.part_to_digest.get(part).copied()
    }

    /// O(1) render state query for floating pictures whose `pic.data` is `None`.
    pub(crate) fn part_state(&self, part: &str) -> RemotePartState {
        let Some(&sha) = self.part_to_digest.get(part) else {
            return RemotePartState::NotTracked;
        };
        if self.pending.contains_key(&sha) {
            RemotePartState::Loading(sha)
        } else if self.failed.contains_key(&sha) {
            RemotePartState::Failed(sha)
        } else {
            RemotePartState::NotTracked
        }
    }

    /// Promote visible viewport digests so on-screen pictures download before off-screen ones.
    pub(crate) fn mark_viewport_digest(&mut self, sha256: [u8; 32]) {
        if let Some(item) = self.pending.get_mut(&sha256)
            && item.priority < MediaPriority::Viewport
        {
            item.priority = MediaPriority::Viewport;
        }
    }

    /// Promote all remaining pending digests to `Urgent` (used when Save-As is waiting).
    pub(crate) fn promote_all_urgent(&mut self) {
        for item in self.pending.values_mut() {
            item.priority = MediaPriority::Urgent;
            item.retry_after = None;
        }
    }

    /// Expire in-flight requests stuck longer than `GUEST_MEDIA_IN_FLIGHT_TIMEOUT`.
    /// Returns `(cancelled_req_ids, any_permanent_failure)`.
    pub(crate) fn expire_stalled_in_flight(&mut self, now: Instant) -> (Vec<u64>, bool) {
        if !self.media_channel_active || self.pending.is_empty() {
            return (Vec::new(), false);
        }
        let timed_out: Vec<([u8; 32], u64)> = self
            .pending
            .values()
            .filter_map(|p| {
                let req_id = p.in_flight_req_id?;
                let started = p.in_flight_since?;
                (now.saturating_duration_since(started) >= GUEST_MEDIA_IN_FLIGHT_TIMEOUT)
                    .then_some((p.sha256, req_id))
            })
            .collect();
        if timed_out.is_empty() {
            return (Vec::new(), false);
        }
        let conn_gen = self.conn_gen;
        let mut cancelled = Vec::with_capacity(timed_out.len());
        let mut any_permanent = false;
        for (sha, req_id) in timed_out {
            cancelled.push(req_id);
            if self.on_asset_failed_for_req(conn_gen, req_id, sha, true, "媒体传输超时".into(), now) {
                any_permanent = true;
            }
        }
        (cancelled, any_permanent)
    }

    /// Dynamically enqueue a floating picture part for Gen 9 `collab_media` hydration
    /// (e.g., when room Undo restores a deleted >8 MiB / batch >24 MiB picture without inline bytes).
    pub(crate) fn enqueue_picture_hydration(
        &mut self,
        conn_gen: u64,
        media_channel_active: bool,
        part: String,
        sha256: [u8; 32],
        byte_len: u64,
        priority: MediaPriority,
    ) {
        if byte_len == 0 || byte_len > MAX_MEDIA_ASSET_BYTES {
            return;
        }
        self.set_conn_gen(conn_gen, media_channel_active);
        self.part_to_digest.insert(part.clone(), sha256);
        self.failed.remove(&sha256);
        let mut is_new = false;
        let seq = self.next_order_seq;
        let entry = self.pending.entry(sha256).or_insert_with(|| {
            is_new = true;
            self.next_order_seq = self.next_order_seq.saturating_add(1);
            PendingMediaAsset {
                sha256,
                byte_len,
                priority,
                order_seq: seq,
                parts: Vec::new(),
                cell_images: Vec::new(),
                in_flight_req_id: None,
                in_flight_since: None,
                retries: 0,
                retry_after: None,
                awaiting_cache_probe: false,
            }
        });
        if priority > entry.priority {
            entry.priority = priority;
        }
        entry.awaiting_cache_probe = false;
        entry.retry_after = None;
        if !entry.parts.iter().any(|p| p == &part) {
            entry.parts.push(part);
        }
        if is_new {
            self.total_assets = self.total_assets.saturating_add(1);
            self.total_bytes = self.total_bytes.saturating_add(byte_len);
        }
    }

    /// Prune obsolete pending/failed media entries whose floating picture parts and `DISPIMG`
    /// IDs are no longer unhydrated/referenced in the live workbook. A `DISPIMG` download under way
    /// only stops once the image is there (`cell_image_missing`): undo can bring its cell back,
    /// and nothing asks for the image again.
    /// Returns `(cancelled_in_flight_req_ids, cleared_all_failed)`.
    pub(crate) fn prune_unreferenced(
        &mut self,
        part_needed: impl Fn(&str) -> bool,
        cell_image_needed: impl Fn(&str) -> bool,
        cell_image_missing: impl Fn(&str) -> bool,
    ) -> (Vec<u64>, bool) {
        let had_failed = !self.failed.is_empty();
        let mut cancelled_reqs = Vec::new();
        let mut drop_pending = Vec::new();
        for (&sha, item) in &mut self.pending {
            item.parts.retain(|p| part_needed(p));
            item.cell_images.retain(|ci| cell_image_missing(&ci.id));
            if item.parts.is_empty() && item.cell_images.is_empty() {
                if let Some(req_id) = item.in_flight_req_id {
                    cancelled_reqs.push(req_id);
                }
                drop_pending.push(sha);
            }
        }
        for sha in drop_pending {
            if let Some(removed) = self.pending.remove(&sha) {
                self.total_assets = self.total_assets.saturating_sub(1);
                self.total_bytes = self.total_bytes.saturating_sub(removed.byte_len);
            }
        }
        for item in self.failed.values_mut() {
            item.parts.retain(|p| part_needed(p));
            item.cell_images.retain(|ci| cell_image_needed(&ci.id));
        }
        self.failed
            .retain(|_, item| !item.parts.is_empty() || !item.cell_images.is_empty());
        if let Some(set) = self.unhydrated_remote_dispimg.as_deref_mut() {
            set.retain(|id| cell_image_missing(id));
            if set.is_empty() {
                self.unhydrated_remote_dispimg = None;
            }
        }
        self.part_to_digest.retain(|part, sha| {
            part_needed(part)
                && (self.pending.contains_key(sha) || self.failed.contains_key(sha))
        });
        (cancelled_reqs, had_failed && self.failed.is_empty())
    }

    /// Before recording a failure for `(conn_gen, req_id, sha256)`, check whether the failure
    /// belongs to a stale `conn_gen` / `req_id` or whether every target for `sha256` is already
    /// gone/hydrated from the live workbook. Returns `true` when handled/dropped cleanly (no
    /// retry burned, no `failed` entry inserted, no error banner shown).
    ///
    /// A `DISPIMG` whose bytes never arrived (`cell_image_missing`) keeps its save guard even while
    /// no formula shows it, because undo can bring the formula back. While retries remain it also
    /// stays queued, so the picture is there when the formula returns.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn drop_if_stale_or_unreferenced(
        &mut self,
        conn_gen: u64,
        req_id: u64,
        sha256: [u8; 32],
        retryable: bool,
        part_needed: impl Fn(&str) -> bool,
        cell_image_needed: impl Fn(&str) -> bool,
        cell_image_missing: impl Fn(&str) -> bool,
    ) -> bool {
        if conn_gen != self.conn_gen {
            return true;
        }
        let Some(item) = self.pending.get_mut(&sha256) else {
            return true;
        };
        if req_id != 0 && item.in_flight_req_id != Some(req_id) {
            return true;
        }
        item.parts.retain(|p| part_needed(p));
        let will_retry = retryable && item.retries < GUEST_MEDIA_MAX_RETRIES;
        item.cell_images.retain(|ci| {
            let missing = cell_image_missing(&ci.id);
            let keep = cell_image_needed(&ci.id) || (missing && will_retry);
            if !missing && let Some(set) = self.unhydrated_remote_dispimg.as_deref_mut() {
                set.remove(&ci.id);
            }
            keep
        });
        if self
            .unhydrated_remote_dispimg
            .as_deref()
            .is_some_and(|set| set.is_empty())
        {
            self.unhydrated_remote_dispimg = None;
        }
        if item.parts.is_empty() && item.cell_images.is_empty() {
            if let Some(removed) = self.pending.remove(&sha256) {
                self.total_assets = self.total_assets.saturating_sub(1);
                self.total_bytes = self.total_bytes.saturating_sub(removed.byte_len);
            }
            self.failed.remove(&sha256);
            return true;
        }
        false
    }

    /// Select up to `max_in_flight` requests ordered by `Urgent > Viewport > Background`, then FIFO,
    /// respecting the `GUEST_REASSEMBLY_MAX_BYTES` concurrent byte budget (while still allowing a
    /// single >32 MiB asset up to 64 MiB to run solo when `in_flight == 0`).
    pub(crate) fn next_requests_to_dispatch(
        &mut self,
        now: Instant,
        max_in_flight: usize,
    ) -> Vec<MediaDispatchReq> {
        if !self.media_channel_active || self.pending.is_empty() {
            return Vec::new();
        }
        let mut in_flight_count = 0usize;
        let mut in_flight_bytes = 0u64;
        for p in self.pending.values() {
            if p.in_flight_req_id.is_some() {
                in_flight_count += 1;
                in_flight_bytes = in_flight_bytes.saturating_add(p.byte_len);
            }
        }
        let slots = max_in_flight.saturating_sub(in_flight_count);
        if slots == 0 {
            return Vec::new();
        }
        let mut candidates: Vec<([u8; 32], MediaPriority, u64, u64)> = self
            .pending
            .values()
            .filter(|p| {
                p.in_flight_req_id.is_none()
                    && !p.awaiting_cache_probe
                    && p.retry_after.is_none_or(|at| now >= at)
            })
            .map(|p| (p.sha256, p.priority, p.order_seq, p.byte_len))
            .collect();
        candidates.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.2.cmp(&b.2)));
        let mut out = Vec::with_capacity(slots.min(candidates.len()));
        let mut blocked_priority: Option<MediaPriority> = None;
        let budget = GUEST_REASSEMBLY_MAX_BYTES as u64;
        for (sha, priority, _, byte_len) in candidates {
            if out.len() >= slots {
                break;
            }
            if blocked_priority.is_some_and(|bp| priority < bp) {
                break;
            }
            let fits =
                in_flight_count == 0 || in_flight_bytes.saturating_add(byte_len) <= budget;
            if !fits {
                if byte_len > budget {
                    // Solo-only asset (>32 MiB): stop adding concurrent work so in-flight drains
                    // to zero immediately and this asset never starves.
                    break;
                }
                blocked_priority.get_or_insert(priority);
                continue;
            }
            self.next_req_id = self.next_req_id.wrapping_add(1).max(1);
            let req_id = self.next_req_id;
            if let Some(item) = self.pending.get_mut(&sha) {
                item.in_flight_req_id = Some(req_id);
                item.in_flight_since = Some(now);
                item.retry_after = None;
                in_flight_count += 1;
                in_flight_bytes = in_flight_bytes.saturating_add(byte_len);
                self.network_requests_sent = self.network_requests_sent.saturating_add(1);
                out.push(MediaDispatchReq {
                    req_id,
                    sha256: sha,
                    priority,
                });
            }
        }
        out
    }

    /// Mark an asset downloaded/cached and return all workbook targets to hydrate.
    /// Rejects stale events whose `conn_gen` does not match the active connection.
    pub(crate) fn on_asset_ready(
        &mut self,
        conn_gen: u64,
        sha256: [u8; 32],
    ) -> Option<HydrationTargets> {
        if conn_gen != self.conn_gen {
            return None;
        }
        let done = self.pending.remove(&sha256)?;
        self.failed.remove(&sha256);
        if let Some(set) = self.unhydrated_remote_dispimg.as_deref_mut() {
            for ci in &done.cell_images {
                set.remove(&ci.id);
            }
            if set.is_empty() {
                self.unhydrated_remote_dispimg = None;
            }
        }
        self.completed_assets = self.completed_assets.saturating_add(1);
        self.completed_bytes = self.completed_bytes.saturating_add(done.byte_len);
        Some(HydrationTargets {
            sha256,
            parts: done.parts,
            cell_images: done.cell_images,
        })
    }

    /// Record a media failure for the active connection; retries transient errors with backoff.
    /// Returns `true` if the asset permanently failed (no retries remaining).
    pub(crate) fn on_asset_failed(
        &mut self,
        conn_gen: u64,
        sha256: [u8; 32],
        retryable: bool,
        reason: String,
        now: Instant,
    ) -> bool {
        self.on_asset_failed_for_req(conn_gen, 0, sha256, retryable, reason, now)
    }

    /// Record a media failure for a specific `(conn_gen, req_id)`; ignores failures whose
    /// `req_id` does not match the current `in_flight_req_id` (when `req_id != 0`) so stale
    /// or trailing error frames never burn retries or mark the asset permanently failed.
    pub(crate) fn on_asset_failed_for_req(
        &mut self,
        conn_gen: u64,
        req_id: u64,
        sha256: [u8; 32],
        retryable: bool,
        reason: String,
        now: Instant,
    ) -> bool {
        if conn_gen != self.conn_gen {
            return false;
        }
        if let Some(item) = self.pending.get(&sha256)
            && req_id != 0
            && item.in_flight_req_id != Some(req_id)
        {
            return false;
        }
        if retryable
            && let Some(item) = self.pending.get_mut(&sha256)
            && item.retries < GUEST_MEDIA_MAX_RETRIES
        {
            item.retries = item.retries.saturating_add(1);
            item.in_flight_req_id = None;
            item.in_flight_since = None;
            let delay_ms = GUEST_MEDIA_RETRY_BASE_MS.saturating_mul(1u64 << (item.retries - 1));
            item.retry_after = Some(now + Duration::from_millis(delay_ms));
            return false;
        }
        let Some(failed_item) = self.pending.remove(&sha256) else {
            return false;
        };
        self.failed.insert(
            sha256,
            FailedMediaAsset {
                sha256,
                parts: failed_item.parts,
                cell_images: failed_item.cell_images,
                reason,
            },
        );
        true
    }

    /// Called on transient disconnect: keep pending digests queued but clear in-flight handles.
    pub(crate) fn on_disconnected(&mut self) {
        self.cancel_cache_probe();
        for item in self.pending.values_mut() {
            item.in_flight_req_id = None;
            item.in_flight_since = None;
            item.retry_after = None;
            item.awaiting_cache_probe = false;
        }
    }

    pub(crate) fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    pub(crate) fn pending_count(&self) -> usize {
        self.pending.len()
    }

    pub(crate) fn failed_count(&self) -> usize {
        self.failed.len()
    }

    pub(crate) fn progress_summary(&self) -> Option<(usize, usize)> {
        (self.total_assets > 0 && !self.pending.is_empty())
            .then_some((self.completed_assets, self.total_assets))
    }

    pub(crate) fn queue_save_after_media(
        &mut self,
        doc_uid: u64,
        force_dialog: bool,
        chosen: Option<sheetcore::xlsx::SaveTarget>,
    ) {
        self.save_after_media = Some(DeferredMediaSave {
            doc_uid,
            force_dialog,
            chosen,
        });
        self.promote_all_urgent();
    }

    pub(crate) fn has_deferred_save(&self) -> bool {
        self.save_after_media.is_some()
    }

    pub(crate) fn take_deferred_save(&mut self) -> Option<DeferredMediaSave> {
        self.save_after_media.take()
    }

    pub(crate) fn clear_deferred_save(&mut self) {
        self.save_after_media = None;
    }

    pub(crate) fn next_wakeup_at(&self) -> Option<Instant> {
        let retry = self.pending.values().filter_map(|p| p.retry_after).min();
        let in_flight_deadline = self
            .pending
            .values()
            .filter_map(|p| p.in_flight_since.map(|t| t + GUEST_MEDIA_IN_FLIGHT_TIMEOUT))
            .min();
        match (retry, in_flight_deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn bounded_lru_respects_bytes_and_entry_caps_and_mru_order() {
        let mut lru = BoundedMediaLru::new(10, 3);
        let d1 = sha256_digest(b"aaaa"); // 4B
        let d2 = sha256_digest(b"bbbb"); // 4B
        let d3 = sha256_digest(b"cc"); // 2B -> total 10B, 3 entries
        lru.insert(d1, Arc::new(b"aaaa".to_vec()));
        lru.insert(d2, Arc::new(b"bbbb".to_vec()));
        lru.insert(d3, Arc::new(b"cc".to_vec()));
        assert_eq!(lru.len(), 3);
        assert_eq!(lru.bytes_used(), 10);

        // Touch d1 so d2 becomes oldest.
        assert!(lru.get(&d1).is_some());
        let d4 = sha256_digest(b"dddd"); // 4B -> evicts d2 (4B)
        lru.insert(d4, Arc::new(b"dddd".to_vec()));
        assert!(lru.peek(&d1).is_some());
        assert!(lru.peek(&d2).is_none());
        assert!(lru.peek(&d3).is_some());
        assert!(lru.peek(&d4).is_some());
        assert!(lru.bytes_used() <= 10);

        // Oversize single entry must not clear existing items.
        let huge = sha256_digest(b"0123456789abcdef");
        lru.insert(huge, Arc::new(b"0123456789abcdef".to_vec()));
        assert!(lru.peek(&huge).is_none());
        assert_eq!(lru.len(), 3);
    }

    #[test]
    fn disk_cache_is_test_env_isolated_verifies_sha_and_evicts_lru() {
        let env = crate::test_env::TestEnv::new("collab-media-disk-cache");
        let default_cache = MediaDiskCache::default();
        assert!(
            default_cache.root_dir().starts_with(env.profile()),
            "disk cache must stay strictly inside TestEnv LOCALAPPDATA: {:?}",
            default_cache.root_dir()
        );

        let root = env.path("custom-media-cache");
        let cache = MediaDiskCache::with_root(root.clone(), 20, 2);
        let b1 = b"11111111".to_vec(); // 8B
        let d1 = sha256_digest(&b1);
        cache.put(&d1, &b1).unwrap();
        assert_eq!(cache.get_verified(&d1, Some(8)).unwrap().as_slice(), b1.as_slice());

        // Corrupt file on disk must fail SHA-256 verification and self-heal (delete).
        let path1 = root.join(format!("{}.bin", digest_hex(&d1)));
        std::fs::write(&path1, b"corrupt!").unwrap();
        assert!(cache.get_verified(&d1, Some(8)).is_none());
        assert!(!path1.exists());

        // Re-insert 3 files under max_files=2 -> oldest evicted.
        cache.put(&d1, &b1).unwrap();
        std::thread::sleep(Duration::from_millis(15));
        let b2 = b"22222222".to_vec();
        let d2 = sha256_digest(&b2);
        cache.put(&d2, &b2).unwrap();
        std::thread::sleep(Duration::from_millis(15));
        let b3 = b"33333333".to_vec();
        let d3 = sha256_digest(&b3);
        cache.put(&d3, &b3).unwrap();
        cache.evict_if_needed();
        let remaining_bins = std::fs::read_dir(&root)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".bin"))
            .count();
        assert!(remaining_bins <= 2, "expected <=2 files, got {remaining_bins}");
        assert!(cache.get_verified(&d3, Some(8)).is_some());
    }

    #[test]
    fn host_catalog_enforces_whitelist_and_rate_limit() {
        let cat = HostMediaCatalog::default();
        let bytes = Arc::new(b"swatch-png".to_vec());
        let ok_sha = sha256_digest(&bytes);
        let bad_sha = sha256_digest(b"secret-file");
        cat.upsert_in_memory(ok_sha, Arc::clone(&bytes));

        let now = Instant::now();
        assert!(cat.lookup_allowed(2, &ok_sha, now).is_ok());
        for _ in 0..HOST_INVALID_PROBE_MAX {
            assert_eq!(
                cat.lookup_allowed(2, &bad_sha, now).unwrap_err(),
                HostMediaLookupError::Unauthorized
            );
        }
        assert_eq!(
            cat.lookup_allowed(2, &bad_sha, now).unwrap_err(),
            HostMediaLookupError::RateLimited
        );

        // Replacing whitelist immediately revokes previously allowed digest.
        cat.replace_whitelist(Vec::new());
        assert_eq!(cat.allowed_len(), 0);
        assert!(cat.lookup_allowed(3, &ok_sha, now).is_err());
    }

    #[test]
    fn reassembler_verifies_sha_order_bounds_and_conn_gen_fencing() {
        let mut r = GuestMediaReassembler::with_budget(1024);
        r.reset_for_connection(5);
        let payload = b"hello binary media chunk world".to_vec();
        let sha = sha256_digest(&payload);

        // Stale conn_gen ignored.
        assert!(matches!(
            r.accept_chunk(4, 1, sha, 0, payload.len() as u64, &payload, true),
            ReassemblyOutcome::Ignored
        ));
        // Valid 2-chunk assembly succeeds.
        assert!(matches!(
            r.accept_chunk(5, 10, sha, 0, payload.len() as u64, &payload[..10], false),
            ReassemblyOutcome::InProgress { received: 10, .. }
        ));
        match r.accept_chunk(5, 10, sha, 10, payload.len() as u64, &payload[10..], true) {
            ReassemblyOutcome::Completed { conn_gen, sha256, bytes } => {
                assert_eq!(conn_gen, 5);
                assert_eq!(sha256, sha);
                assert_eq!(bytes.as_slice(), payload.as_slice());
            }
            other => panic!("expected Completed, got {other:?}"),
        }
        assert_eq!(r.buffered_bytes(), 0);
        assert_eq!(r.active_len(), 0);

        // Corrupt bytes fail SHA-256 verification.
        let mut tampered = payload.clone();
        tampered[0] ^= 0xFF;
        assert!(matches!(
            r.accept_chunk(5, 11, sha, 0, tampered.len() as u64, &tampered, true),
            ReassemblyOutcome::Failed { retryable: false, .. }
        ));
        assert_eq!(r.buffered_bytes(), 0);
    }

    #[test]
    fn scheduler_prioritizes_viewport_dedups_digests_and_fences_conn_gen() {
        let mut st = GuestMediaState::default();
        let d_bg = sha256_digest(b"bg-photo");
        let d_vp = sha256_digest(b"vp-photo");
        st.reset_from_manifest(
            7,
            true,
            vec![
                ManifestPictureRef {
                    part: "xl/media/image1.png".into(),
                    sha256: d_bg,
                    byte_len: 100,
                    needs_fetch: true,
                },
                ManifestPictureRef {
                    part: "xl/media/image2.png".into(),
                    sha256: d_vp,
                    byte_len: 200,
                    needs_fetch: true,
                },
                // Duplicate digest on another part must dedup into 1 pull.
                ManifestPictureRef {
                    part: "xl/media/image3.png".into(),
                    sha256: d_vp,
                    byte_len: 200,
                    needs_fetch: true,
                },
            ],
            Vec::new(),
            false,
        );
        assert_eq!(st.pending_count(), 2);
        assert_eq!(st.part_state("xl/media/image2.png"), RemotePartState::Loading(d_vp));

        st.mark_viewport_digest(d_vp);
        let now = Instant::now();
        let first = st.next_requests_to_dispatch(now, 1);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].sha256, d_vp);
        assert_eq!(first[0].priority, MediaPriority::Viewport);

        // Stale conn_gen completion is ignored.
        assert!(st.on_asset_ready(6, d_vp).is_none());
        let hydrated = st.on_asset_ready(7, d_vp).unwrap();
        assert_eq!(hydrated.parts, vec!["xl/media/image2.png", "xl/media/image3.png"]);
        assert_eq!(st.pending_count(), 1);

        // Urgent Save-As promotes remaining background digest.
        st.queue_save_after_media(42, true, None);
        let second = st.next_requests_to_dispatch(now, 4);
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].sha256, d_bg);
        assert_eq!(second[0].priority, MediaPriority::Urgent);
    }

    #[test]
    fn host_seeder_batches_same_archive_parts_into_single_read() {
        let catalog = HostMediaCatalog::default();
        let data1 = b"first-photo-bytes".to_vec();
        let data2 = b"second-photo-bytes".to_vec();
        let sha1 = sha256_digest(&data1);
        let sha2 = sha256_digest(&data2);
        let dummy_path = PathBuf::from("dummy.xlsx");
        let e1 = HostMediaEntry {
            sha256: sha1,
            byte_len: data1.len() as u64,
            source: HostMediaSource::PackagePart {
                path: dummy_path.clone(),
                part: "xl/media/image1.png".into(),
                enc_password: None,
            },
        };
        let e2 = HostMediaEntry {
            sha256: sha2,
            byte_len: data2.len() as u64,
            source: HostMediaSource::PackagePart {
                path: dummy_path,
                part: "xl/media/image2.png".into(),
                enc_password: None,
            },
        };
        catalog.replace_whitelist(vec![e1.clone(), e2.clone()]);

        let reader_calls = Arc::new(AtomicUsize::new(0));
        let requested_batches: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
        let calls_c = Arc::clone(&reader_calls);
        let batches_c = Arc::clone(&requested_batches);
        let d1_c = data1.clone();
        let d2_c = data2.clone();
        let reader: BatchPackageReader = Arc::new(move |_src, parts| {
            calls_c.fetch_add(1, Ordering::AcqRel);
            batches_c.lock().unwrap().push(parts.to_vec());
            let mut m = HashMap::new();
            for p in parts {
                if p == "xl/media/image1.png" {
                    m.insert(p.clone(), d1_c.clone());
                } else if p == "xl/media/image2.png" {
                    m.insert(p.clone(), d2_c.clone());
                }
            }
            m
        });

        struct CollectSink(Mutex<Vec<(u64, Vec<u8>)>>);
        impl MediaStreamSink for CollectSink {
            fn send_chunk(
                &self,
                req_id: u64,
                _sha256: [u8; 32],
                _offset: u64,
                _total: u64,
                chunk: &[u8],
                _done: bool,
                _timeout: Duration,
            ) -> MediaSendOutcome {
                self.0
                    .lock()
                    .unwrap()
                    .push((req_id, chunk.to_vec()));
                MediaSendOutcome::Sent
            }
            fn send_error(
                &self,
                _req_id: u64,
                _sha256: [u8; 32],
                _err: HostMediaServeError,
                _timeout: Duration,
            ) -> MediaSendOutcome {
                MediaSendOutcome::Sent
            }
        }

        let seeder = HostMediaSeederQueue::with_max_workers(catalog.clone(), reader, 1);
        let sink = Arc::new(CollectSink(Mutex::new(Vec::new())));
        let alive = Arc::new(AtomicBool::new(true));
        // Hold worker dequeue until BOTH same-archive jobs are queued so batching is deterministic.
        {
            let (lock, _) = &*seeder.inner;
            lock.lock().unwrap().pause_dequeue = true;
        }
        for (req_id, sha, entry) in [(1, sha1, e1), (2, sha2, e2)] {
            assert!(seeder.enqueue(HostMediaJob {
                site: 2,
                conn_id: 1,
                req_id,
                sha256: sha,
                offset: 0,
                max_bytes: 0,
                priority: MediaPriority::Viewport,
                entry,
                alive: Arc::clone(&alive),
                cancelled: Arc::new(AtomicBool::new(false)),
                sink: sink.clone(),
            }));
        }
        {
            let (lock, cvar) = &*seeder.inner;
            let mut g = lock.lock().unwrap();
            assert_eq!(g.queue.len(), 2, "both same-archive jobs must be queued before worker dequeues");
            g.pause_dequeue = false;
            cvar.notify_all();
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if sink.0.lock().unwrap().len() == 2 {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        seeder.stop();
        let delivered = sink.0.lock().unwrap().clone();
        assert_eq!(delivered.len(), 2);
        assert!(delivered.iter().any(|(id, bytes)| *id == 1 && bytes == &data1));
        assert!(delivered.iter().any(|(id, bytes)| *id == 2 && bytes == &data2));
        // Deterministically assert exactly 1 batched package read covering both parts.
        assert_eq!(
            reader_calls.load(Ordering::Acquire),
            1,
            "two queued same-archive parts must coalesce into exactly 1 batch package read"
        );
        let batches = requested_batches.lock().unwrap().clone();
        assert_eq!(batches.len(), 1);
        assert!(batches[0].iter().any(|p| p == "xl/media/image1.png"));
        assert!(batches[0].iter().any(|p| p == "xl/media/image2.png"));
        assert_eq!(catalog.lru_stats().0, 2);
    }

    #[test]
    fn scheduler_expires_stalled_in_flight_requests_with_retry_and_permanent_fail() {
        let mut sched = GuestMediaState::default();
        let sha = sha256_digest(b"stalled-media-blob");
        sched.reset_from_manifest(
            7,
            true,
            vec![ManifestPictureRef {
                part: "xl/media/stalled.png".into(),
                sha256: sha,
                byte_len: 18,
                needs_fetch: true,
            }],
            Vec::new(),
            false,
        );
        let t0 = Instant::now();
        let batch0 = sched.next_requests_to_dispatch(t0, 4);
        assert_eq!(batch0.len(), 1);
        assert_eq!(
            sched.next_wakeup_at(),
            Some(t0 + GUEST_MEDIA_IN_FLIGHT_TIMEOUT),
            "next_wakeup_at must schedule repaint at the in-flight timeout boundary"
        );
        // Not expired yet before timeout.
        let (exp_early, perm_early) =
            sched.expire_stalled_in_flight(t0 + GUEST_MEDIA_IN_FLIGHT_TIMEOUT - Duration::from_secs(1));
        assert!(exp_early.is_empty() && !perm_early);

        // First timeout -> cancels req0 and schedules retry 1 with backoff.
        let t1 = t0 + GUEST_MEDIA_IN_FLIGHT_TIMEOUT;
        let (exp1, perm1) = sched.expire_stalled_in_flight(t1);
        assert_eq!(exp1, vec![batch0[0].req_id]);
        assert!(!perm1);
        assert!(sched.has_pending());
        let retry1_at = sched.next_wakeup_at().expect("retry1 backoff scheduled");
        assert!(retry1_at > t1);

        // Retry 1 dispatches, then stalls and times out -> schedules retry 2.
        let batch1 = sched.next_requests_to_dispatch(retry1_at, 4);
        assert_eq!(batch1.len(), 1);
        let t2 = retry1_at + GUEST_MEDIA_IN_FLIGHT_TIMEOUT;
        let (exp2, perm2) = sched.expire_stalled_in_flight(t2);
        assert_eq!(exp2, vec![batch1[0].req_id]);
        assert!(!perm2);

        // Retry 2 dispatches, then stalls and times out -> permanent failure (no indefinite wedge!).
        let retry2_at = sched.next_wakeup_at().expect("retry2 backoff scheduled");
        let batch2 = sched.next_requests_to_dispatch(retry2_at, 4);
        assert_eq!(batch2.len(), 1);
        let t3 = retry2_at + GUEST_MEDIA_IN_FLIGHT_TIMEOUT;
        let (exp3, perm3) = sched.expire_stalled_in_flight(t3);
        assert_eq!(exp3, vec![batch2[0].req_id]);
        assert!(perm3, "exhausting retries on stalled transfers must fail cleanly");
        assert!(!sched.has_pending());
        assert_eq!(sched.failed_count(), 1);
        assert_eq!(sched.next_wakeup_at(), None);
    }

    #[test]
    fn c7_scheduler_enforces_32mb_concurrent_byte_budget_and_runs_over_32mb_solo() {
        let mut sched = GuestMediaState::default();
        let ten_mb = 10 * 1024 * 1024u64;
        let forty_mb = 40 * 1024 * 1024u64;
        let shas: Vec<[u8; 32]> = (0..4u8).map(|i| sha256_digest(&[i; 16])).collect();
        let solo_sha = sha256_digest(&[0xFF; 16]);
        let mut pics: Vec<ManifestPictureRef> = shas
            .iter()
            .enumerate()
            .map(|(i, &sha)| ManifestPictureRef {
                part: format!("xl/media/ten_{i}.png"),
                sha256: sha,
                byte_len: ten_mb,
                needs_fetch: true,
            })
            .collect();
        pics.push(ManifestPictureRef {
            part: "xl/media/solo_40mb.png".into(),
            sha256: solo_sha,
            byte_len: forty_mb,
            needs_fetch: true,
        });
        sched.reset_from_manifest(11, true, pics, Vec::new(), false);

        let now = Instant::now();
        // With 4 concurrent slots, 4 x 10 MiB = 40 MiB > 32 MiB budget -> at most 3 (30 MiB) dispatch!
        let batch1 = sched.next_requests_to_dispatch(now, 4);
        assert_eq!(
            batch1.len(),
            3,
            "byte-budget must cap concurrent dispatches to 30 MiB <= 32 MiB"
        );
        // Dispatching again while 30 MiB is in-flight must emit 0 (4th 10 MiB would exceed 32 MiB).
        assert!(sched.next_requests_to_dispatch(now, 4).is_empty());

        // Complete 1st 10 MiB -> now 20 MiB in-flight -> 4th 10 MiB fits cleanly (30 MiB <= 32 MiB).
        assert!(sched.on_asset_ready(11, batch1[0].sha256).is_some());
        let batch2 = sched.next_requests_to_dispatch(now, 4);
        assert_eq!(batch2.len(), 1);
        assert_eq!(batch2[0].sha256, shas[3]);

        // 40 MiB solo asset must NOT dispatch while anything is in flight...
        assert!(sched.next_requests_to_dispatch(now, 4).is_empty());
        // ...and MUST dispatch solo once all in-flight complete (in_flight == 0).
        assert!(sched.on_asset_ready(11, batch1[1].sha256).is_some());
        assert!(sched.on_asset_ready(11, batch1[2].sha256).is_some());
        assert!(sched.on_asset_ready(11, batch2[0].sha256).is_some());
        let solo_batch = sched.next_requests_to_dispatch(now, 4);
        assert_eq!(solo_batch.len(), 1);
        assert_eq!(solo_batch[0].sha256, solo_sha);
    }

    #[test]
    fn c7_reassembler_suppresses_trailing_chunks_after_abort_and_ignores_stale_req_id_failures() {
        let mut r = GuestMediaReassembler::with_budget(1024);
        r.reset_for_connection(3);
        let p1 = vec![0xAA; 800];
        let p2 = vec![0xBB; 600]; // 800 + 600 > 1024 -> rejected on chunk 0!
        let sha1 = sha256_digest(&p1);
        let sha2 = sha256_digest(&p2);

        assert!(matches!(
            r.accept_chunk(3, 1, sha1, 0, 800, &p1[..200], false),
            ReassemblyOutcome::InProgress { .. }
        ));
        // Second stream exceeds budget -> emits ONE Failed, marks req_id 2 aborted.
        assert!(matches!(
            r.accept_chunk(3, 2, sha2, 0, 600, &p2[..200], false),
            ReassemblyOutcome::Failed {
                retryable: true,
                ..
            }
        ));
        // Trailing chunks for aborted req_id 2 MUST return Ignored (never spam Failed!).
        assert!(matches!(
            r.accept_chunk(3, 2, sha2, 200, 600, &p2[200..400], false),
            ReassemblyOutcome::Ignored
        ));
        assert!(matches!(
            r.accept_chunk(3, 2, sha2, 400, 600, &p2[400..], true),
            ReassemblyOutcome::Ignored
        ));

        // Explicit abort_request also suppresses subsequent chunks.
        r.abort_request(1);
        assert!(matches!(
            r.accept_chunk(3, 1, sha1, 200, 800, &p1[200..400], false),
            ReassemblyOutcome::Ignored
        ));

        // Stale req_id failure in GuestMediaState must NOT burn retries or fail active request.
        let mut sched = GuestMediaState::default();
        sched.reset_from_manifest(
            3,
            true,
            vec![ManifestPictureRef {
                part: "xl/media/retry_guard.png".into(),
                sha256: sha2,
                byte_len: 600,
                needs_fetch: true,
            }],
            Vec::new(),
            false,
        );
        let t0 = Instant::now();
        let reqs = sched.next_requests_to_dispatch(t0, 4);
        assert_eq!(reqs.len(), 1);
        let active_req_id = reqs[0].req_id;
        let stale_req_id = active_req_id + 99;
        assert!(
            !sched.on_asset_failed_for_req(3, stale_req_id, sha2, false, "stale".into(), t0),
            "stale req_id failure must be ignored even if non-retryable"
        );
        assert_eq!(sched.failed_count(), 0);
        assert!(sched.has_pending());
        // Matching req_id non-retryable failure is recorded properly.
        assert!(sched.on_asset_failed_for_req(3, active_req_id, sha2, false, "real".into(), t0));
        assert_eq!(sched.failed_count(), 1);
    }

    #[test]
    fn h17_host_catalog_undo_retained_survives_replace_whitelist_and_restores_bytes() {
        // Use a tight normal-LRU cap (200 KiB / 2 entries) so capacity pressure genuinely evicts
        // `big` from the normal LRU before undo restore, proving restoration uses `undo_retained`.
        let cat = HostMediaCatalog::with_lru_limits(200 * 1024, 2);
        let big = Arc::new(vec![0x5E; 128 * 1024]);
        let sha = sha256_digest(&big);
        let unretained = Arc::new(vec![0x41; 64 * 1024]);
        let unretained_sha = sha256_digest(&unretained);
        cat.upsert_in_memory(sha, Arc::clone(&big));
        cat.retain_undo_bytes(sha, Arc::clone(&big));
        cat.upsert_in_memory(unretained_sha, Arc::clone(&unretained));

        // Drive normal-LRU eviction with two 128 KiB assets so BOTH `big` and `unretained` are
        // evicted from the normal LRU while `big` remains solely in `undo_retained`.
        let filler1 = Arc::new(vec![0xA1; 128 * 1024]);
        let filler2 = Arc::new(vec![0xB2; 128 * 1024]);
        cat.upsert_in_memory(sha256_digest(&filler1), filler1);
        cat.upsert_in_memory(sha256_digest(&filler2), filler2);
        assert!(
            cat.get_cached_bytes(&sha).is_none(),
            "big must be evicted from normal LRU before testing undo_retained restore"
        );
        assert!(
            cat.get_cached_bytes(&unretained_sha).is_none(),
            "unretained control must also be evicted from normal LRU"
        );

        // Deleting picture revokes it from active whitelist via replace_whitelist.
        cat.replace_whitelist(Vec::new());
        assert_eq!(cat.allowed_len(), 0);
        assert!(cat.lookup_allowed(2, &sha, Instant::now()).is_err());

        // Negative control: an asset evicted from normal LRU and NOT retained for undo cannot restore.
        assert!(
            cat.restore_undo_bytes(&unretained_sha).is_none(),
            "evicted asset absent from undo_retained must NOT restore"
        );

        // Undo restores bytes strictly from `undo_retained`, repopulates normal LRU, AND
        // re-authorizes whitelist for Guests.
        let restored = cat
            .restore_undo_bytes(&sha)
            .expect("undo_retained must survive normal LRU eviction and replace_whitelist");
        assert_eq!(restored.as_slice(), big.as_slice());
        assert!(cat.get_cached_bytes(&sha).is_some());
        assert!(cat.lookup_allowed(2, &sha, Instant::now()).is_ok());

        // Session teardown (`clear()`) clears undo_retained too.
        cat.clear();
        assert!(cat.restore_undo_bytes(&sha).is_none());
    }

    #[test]
    fn h19_cell_image_download_survives_clearing_its_cell() {
        let mut sched = GuestMediaState::default();
        let sha = sha256_digest(b"cell-image");
        sched.reset_from_manifest(
            9,
            true,
            Vec::new(),
            vec![PendingCellImageMeta {
                id: "ID_CELL".into(),
                ext: "png".into(),
                alt: String::new(),
                width: 16,
                height: 16,
                sha256: sha,
                byte_len: 100,
                needs_fetch: true,
            }],
            false,
        );
        assert_eq!(sched.next_requests_to_dispatch(Instant::now(), 4).len(), 1);
        // The formula is gone, the image has not arrived yet.
        let (cancelled, _) = sched.prune_unreferenced(|_| false, |_| false, |_| true);
        assert!(cancelled.is_empty());
        assert_eq!(sched.pending_count(), 1);
        assert_eq!(sched.on_asset_ready(9, sha).unwrap().cell_images[0].id, "ID_CELL");
    }

    #[test]
    fn h19_guest_media_prune_and_drop_unreferenced_clear_obsolete_pending_and_failed() {
        let mut sched = GuestMediaState::default();
        let sha_keep = sha256_digest(b"keep-pic");
        let sha_del = sha256_digest(b"deleted-pic");
        let sha_late = sha256_digest(b"late-unauth");
        sched.reset_from_manifest(
            9,
            true,
            vec![
                ManifestPictureRef {
                    part: "xl/media/keep.png".into(),
                    sha256: sha_keep,
                    byte_len: 100,
                    needs_fetch: true,
                },
                ManifestPictureRef {
                    part: "xl/media/del.png".into(),
                    sha256: sha_del,
                    byte_len: 100,
                    needs_fetch: true,
                },
                ManifestPictureRef {
                    part: "xl/media/late.png".into(),
                    sha256: sha_late,
                    byte_len: 100,
                    needs_fetch: true,
                },
            ],
            Vec::new(),
            false,
        );
        let t0 = Instant::now();
        let dispatched = sched.next_requests_to_dispatch(t0, 4);
        assert_eq!(dispatched.len(), 3);
        let del_req = dispatched
            .iter()
            .find(|r| r.sha256 == sha_del)
            .unwrap()
            .req_id;
        let late_req = dispatched
            .iter()
            .find(|r| r.sha256 == sha_late)
            .unwrap()
            .req_id;

        // Pruning xl/media/del.png cancels its in-flight req_id and drops it from pending.
        let (cancelled, cleared_failed) = sched.prune_unreferenced(
            |p| p == "xl/media/keep.png" || p == "xl/media/late.png",
            |_| false,
            |_| false,
        );
        assert_eq!(cancelled, vec![del_req]);
        assert!(!cleared_failed);
        assert_eq!(sched.pending_count(), 2);

        // Late Unauthorized for xl/media/late.png after it is gone from workbook drops cleanly
        // without inserting into failed!
        assert!(sched.drop_if_stale_or_unreferenced(
            9,
            late_req,
            sha_late,
            false,
            |p| p == "xl/media/keep.png",
            |_| false,
            |_| false,
        ));
        assert_eq!(sched.failed_count(), 0);
        assert_eq!(sched.pending_count(), 1);
    }
}

#[cfg(test)]
mod m5p2b_history;

#[cfg(test)]
mod m5p3b_tests {
    #[test]
    fn m5p3b_716_abort_then_late_final_chunk_keeps_aborted_order_bounded() {
        let _env = crate::test_env::TestEnv::new("m5p3b-716-abort-order-queue");
        let bytes = b"abcd";
        let digest = super::sha256_digest(bytes);
        let cap = super::GUEST_REASSEMBLY_MAX_ABORTED;

        // Case 1: Repeated abort followed by a late final chunk (done = true) must keep
        // `aborted_order` bounded and consistent with `aborted` (no unbounded stale IDs).
        let mut receiver = super::GuestMediaReassembler::default();
        receiver.reset_for_connection(4);
        for req in 1..=(cap as u64 + 2_048) {
            let _ = receiver.accept_chunk(4, req, digest, 0, 4, &bytes[..2], false);
            receiver.abort_request(req);
            assert!(matches!(
                receiver.accept_chunk(4, req, digest, 2, 4, &bytes[2..], true),
                super::ReassemblyOutcome::Ignored
            ));
        }
        assert_eq!(receiver.active_len(), 0);
        assert_eq!(receiver.reserved_bytes, 0);
        assert_eq!(receiver.aborted.len(), 0);
        assert!(
            receiver.aborted_order.len() <= cap,
            "#716 Case 1: aborted_order grew unboundedly past cap {cap}: len={}",
            receiver.aborted_order.len()
        );

        // Case 2: One live aborted request pinned at the head (no trailing done = true) followed
        // by many aborted + late-final-chunk requests must still keep `aborted_order` bounded
        // without prematurely evicting the live aborted request.
        receiver.reset_for_connection(5);
        let _ = receiver.accept_chunk(5, 1, digest, 0, 4, &bytes[..2], false);
        receiver.abort_request(1);
        for req in 2..=(cap as u64 + 2_048) {
            let _ = receiver.accept_chunk(5, req, digest, 0, 4, &bytes[..2], false);
            receiver.abort_request(req);
            assert!(matches!(
                receiver.accept_chunk(5, req, digest, 2, 4, &bytes[2..], true),
                super::ReassemblyOutcome::Ignored
            ));
        }
        assert_eq!(receiver.aborted.len(), 1);
        assert!(
            receiver.aborted_order.len() <= cap,
            "#716 Case 2: head-pinned live abort caused aborted_order to grow past cap {cap}: len={}",
            receiver.aborted_order.len()
        );
        assert!(matches!(
            receiver.accept_chunk(5, 1, digest, 2, 4, &bytes[2..], false),
            super::ReassemblyOutcome::Ignored
        ));

        // Case 3: Pure aborts without trailing done = true remain strictly capped at `cap`
        // for both `aborted` and `aborted_order`, and reconnect/clear resets both to 0.
        receiver.reset_for_connection(6);
        for req in 1..=(cap as u64 + 512) {
            receiver.abort_request(req);
        }
        assert_eq!(receiver.aborted.len(), cap);
        assert_eq!(receiver.aborted_order.len(), cap);

        receiver.clear();
        assert_eq!(receiver.aborted.len(), 0);
        assert_eq!(receiver.aborted_order.len(), 0);
    }
}
