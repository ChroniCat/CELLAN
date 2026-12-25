//! 本机防篡改审计持久化存储：
//! 1. **设备签名身份**：Windows CNG ECDSA P-256 密钥对，私钥经 Windows DPAPI 保护存入 `%LOCALAPPDATA%\CELLAN\audit_identity.dpapi`；
//! 2. **去中心化防回滚水印（P2P Witnessing）**：记录本机见过的每个审计文档 `(doc_id -> max_seq, head_hash)` 与路径映射，
//!    一旦有人用昨天的旧备份覆盖共享盘文件或用外部软件剥离审计部件，任何曾打开过新版的同事再次打开立刻亮红灯告警；
//! 3. **TOFU 同事公钥信任簿**：首次见到某作者自动记住其公钥指纹，若同名或同账号更换了签名密钥立即标黄提醒防冒充。

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use sheetcore::audit::{
    AuditAuthor, AuditIssue, AuditIssueKind, AuditKeyPair, AuditLog, AuditSeverity,
    AuditVerification,
};
use sheetcore::model::Workbook;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

const IDENTITY_FILE: &str = "audit_identity.dpapi";
const WATERMARKS_FILE: &str = "audit_watermarks.json";
const TRUST_FILE: &str = "audit_trust.json";
const STORE_LOCK_FILE: &str = "audit_store.lock";
const KEY_ENTROPY: &[u8] = b"CELLAN-AUDIT-DEVICE-KEY-V1";
const MAX_WATERMARK_DOCS: usize = 2000;
const MAX_TRUST_ENTRIES: usize = 1000;

/// Returns a prefix of at most `max_chars` Unicode scalar values on a valid UTF-8 boundary,
/// preventing byte-slice panics on untrusted or deserialized audit identifiers/hashes.
pub(crate) fn safe_prefix(s: &str, max_chars: usize) -> &str {
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => &s[..idx],
        None => s,
    }
}

fn audit_path(name: &str) -> PathBuf {
    crate::update::app_dir().join(name)
}

#[cfg(windows)]
mod cross_process_lock {
    use std::fs::{File, OpenOptions};
    use std::os::windows::io::AsRawHandle;
    use std::path::Path;

    const LOCKFILE_EXCLUSIVE_LOCK: u32 = 0x0000_0002;
    pub(super) const LOCKFILE_FAIL_IMMEDIATELY: u32 = 0x0000_0001;

    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        h_event: *mut core::ffi::c_void,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LockFileEx(
            h_file: *mut core::ffi::c_void,
            dw_flags: u32,
            dw_reserved: u32,
            n_number_of_bytes_to_lock_low: u32,
            n_number_of_bytes_to_lock_high: u32,
            lp_overlapped: *mut Overlapped,
        ) -> i32;
        fn UnlockFileEx(
            h_file: *mut core::ffi::c_void,
            dw_reserved: u32,
            n_number_of_bytes_to_unlock_low: u32,
            n_number_of_bytes_to_unlock_high: u32,
            lp_overlapped: *mut Overlapped,
        ) -> i32;
    }

    pub(super) struct FileLock {
        file: File,
    }

    impl FileLock {
        pub(super) fn acquire(lock_path: &Path, flags: u32) -> std::io::Result<Self> {
            if let Some(parent) = lock_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .open(lock_path)?;
            let mut ov = Overlapped {
                internal: 0,
                internal_high: 0,
                offset: 0,
                offset_high: 0,
                h_event: std::ptr::null_mut(),
            };
            let ok = unsafe {
                LockFileEx(
                    file.as_raw_handle() as *mut core::ffi::c_void,
                    LOCKFILE_EXCLUSIVE_LOCK | flags,
                    0,
                    u32::MAX,
                    u32::MAX,
                    &mut ov,
                )
            };
            if ok == 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(Self { file })
        }

        /// Waits briefly for another CELLAN process. A stuck process must not leave every save
        /// here unfinished, so the caller then goes on without the cross-process lock.
        pub(super) fn acquire_timeout(
            lock_path: &Path,
            timeout: std::time::Duration,
        ) -> std::io::Result<Self> {
            const ERROR_LOCK_VIOLATION: i32 = 33;
            let deadline = std::time::Instant::now() + timeout;
            loop {
                match Self::acquire(lock_path, LOCKFILE_FAIL_IMMEDIATELY) {
                    Err(e)
                        if e.raw_os_error() == Some(ERROR_LOCK_VIOLATION)
                            && std::time::Instant::now() < deadline =>
                    {
                        std::thread::sleep(std::time::Duration::from_millis(15));
                    }
                    result => return result,
                }
            }
        }
    }

    impl Drop for FileLock {
        fn drop(&mut self) {
            let mut ov = Overlapped {
                internal: 0,
                internal_high: 0,
                offset: 0,
                offset_high: 0,
                h_event: std::ptr::null_mut(),
            };
            unsafe {
                let _ = UnlockFileEx(
                    self.file.as_raw_handle() as *mut core::ffi::c_void,
                    0,
                    u32::MAX,
                    u32::MAX,
                    &mut ov,
                );
            }
        }
    }
}

/// Combined in-process (`AUDIT_STORE_IO_LOCK`) + cross-process (`LockFileEx` on `audit_store.lock`)
/// guard. Drop order releases the OS file lock BEFORE releasing the in-process mutex.
struct AuditStoreLockGuard {
    #[cfg(windows)]
    _file: Option<cross_process_lock::FileLock>,
    _mem: std::sync::MutexGuard<'static, ()>,
}

impl AuditStoreLockGuard {
    fn lock_dir(dir: &Path) -> Self {
        let mem = AUDIT_STORE_IO_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        #[cfg(windows)]
        let file = cross_process_lock::FileLock::acquire_timeout(
            &dir.join(STORE_LOCK_FILE),
            std::time::Duration::from_secs(3),
        )
        .ok();
        #[cfg(not(windows))]
        let _ = dir;
        Self {
            #[cfg(windows)]
            _file: file,
            _mem: mem,
        }
    }

    fn lock_for_file(path: &Path) -> Self {
        let fallback = crate::update::app_dir();
        let dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(&fallback);
        Self::lock_dir(dir)
    }

    fn lock_default() -> Self {
        Self::lock_dir(&crate::update::app_dir())
    }
}

fn quarantine_corrupt_store_file(path: &Path) -> Option<PathBuf> {
    let fname = path.file_name()?.to_string_lossy();
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let ts = sheetcore::revision::now_ms();
    let pid = std::process::id();
    for _ in 0..8 {
        let seq = AUDIT_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let bak = parent.join(format!("{fname}.corrupt-{ts}-{pid}-{seq}.bak"));
        if bak.exists() {
            continue;
        }
        if std::fs::rename(path, &bak).is_ok() {
            eprintln!(
                "[audit_store] quarantined corrupt store {} -> {}",
                path.display(),
                bak.display()
            );
            return Some(bak);
        }
    }
    None
}

pub fn os_username() -> String {
    std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_default()
        .trim()
        .to_string()
}

pub fn machine_name() -> String {
    crate::session_lock::machine_name()
}

pub fn current_author(display_name: &str, kp: &AuditKeyPair) -> AuditAuthor {
    AuditAuthor {
        display_name: display_name.trim().to_string(),
        os_user: os_username(),
        machine: machine_name(),
        pubkey_hex: kp.pubkey_hex.clone(),
    }
}

/// Process-wide lock serializing all read-modify-write access to `audit_identity.dpapi`,
/// `audit_watermarks.json`, and `audit_trust.json` across UI, save, open-aux, and sync threads.
static AUDIT_STORE_IO_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
static AUDIT_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
#[allow(clippy::type_complexity)]
static DEVICE_KEYPAIR_CACHE: std::sync::Mutex<
    Option<(PathBuf, u64, Option<std::time::SystemTime>, AuditKeyPair)>,
> = std::sync::Mutex::new(None);
static DEVICE_KEYPAIR_PREWARM_STARTED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn key_file_stamp(path: &Path) -> Option<(u64, Option<std::time::SystemTime>)> {
    let meta = std::fs::metadata(path).ok()?;
    meta.is_file().then(|| (meta.len(), meta.modified().ok()))
}

/// 在应用启动阶段于后台线程提前加载/解锁本机 DPAPI 签名密钥对，避免首次打开文件或收到
/// `NetEvent::Welcome` 时在 UI 线程同步阻塞 Windows DPAPI RPC。
pub fn prewarm_device_keypair() {
    if cfg!(test) {
        return;
    }
    if DEVICE_KEYPAIR_PREWARM_STARTED
        .compare_exchange(
            false,
            true,
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Relaxed,
        )
        .is_err()
    {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("cellan-audit-keypair".into())
        .spawn(|| {
            let _ = load_or_create_device_keypair();
        });
}

/// 加载或首次自动生成本机 ECDSA P-256 签名密钥对（私钥经 DPAPI 加密绑定当前 Windows 用户）
pub fn load_or_create_device_keypair() -> Result<AuditKeyPair> {
    let path = audit_path(IDENTITY_FILE);
    if let Some((len, mtime)) = key_file_stamp(&path)
        && let Ok(cache) = DEVICE_KEYPAIR_CACHE.lock()
        && let Some((c_path, c_len, c_mtime, kp)) = cache.as_ref()
        && *c_path == path
        && *c_len == len
        && *c_mtime == mtime
    {
        return Ok(kp.clone());
    }
    let _guard = AuditStoreLockGuard::lock_for_file(&path);
    if let Some((len, mtime)) = key_file_stamp(&path)
        && let Ok(cache) = DEVICE_KEYPAIR_CACHE.lock()
        && let Some((c_path, c_len, c_mtime, kp)) = cache.as_ref()
        && *c_path == path
        && *c_len == len
        && *c_mtime == mtime
    {
        return Ok(kp.clone());
    }
    if path.is_file() {
        let raw = std::fs::read(&path)
            .with_context(|| format!("读取本机审计签名密钥失败: {}", path.display()))?;
        if let Ok(plain) = sheetcore::audit::dpapi_unprotect(&raw, KEY_ENTROPY) {
            if plain.len() == 96 {
                let blob: [u8; 96] = plain.try_into().unwrap();
                if let Ok(kp) = AuditKeyPair::from_priv_blob(blob) {
                    if let Some((len, mtime)) = key_file_stamp(&path)
                        && let Ok(mut cache) = DEVICE_KEYPAIR_CACHE.lock()
                    {
                        *cache = Some((path, len, mtime, kp.clone()));
                    }
                    return Ok(kp);
                }
            }
        }
        // 若密钥文件损坏或跨 Windows 账户迁移，隔离旧文件再生成新密钥对（避免覆盖历史备份）
        if quarantine_corrupt_store_file(&path).is_none() {
            let bak = path.with_extension("dpapi.bak");
            let _ = std::fs::rename(&path, &bak);
        }
    }

    let kp = sheetcore::audit::generate_keypair()?;
    let protected = sheetcore::audit::dpapi_protect(&kp.priv_blob, KEY_ENTROPY)?;
    write_atomic(&path, &protected)?;
    if let Some((len, mtime)) = key_file_stamp(&path)
        && let Ok(mut cache) = DEVICE_KEYPAIR_CACHE.lock()
    {
        *cache = Some((path, len, mtime, kp.clone()));
    }
    Ok(kp)
}

/// 为协作 `Hello` 握手签名身份证明（证明当前连接确实持有 `pubkey_hex` 对应私钥）
pub fn sign_collab_hello(
    kp: &AuditKeyPair,
    nonce: u64,
    site: u32,
    display_name: &str,
) -> Result<String> {
    let digest = collab_hello_digest(nonce, site, &kp.pubkey_hex, display_name);
    kp.sign_digest(&digest)
}

pub fn verify_collab_hello(
    nonce: u64,
    site: u32,
    pubkey_hex: &str,
    display_name: &str,
    sig_hex: &str,
) -> bool {
    if pubkey_hex.len() != 128 || sig_hex.len() != 128 {
        return false;
    }
    let digest = collab_hello_digest(nonce, site, pubkey_hex, display_name);
    sheetcore::audit::verify_digest_hex(pubkey_hex, &digest, sig_hex)
}

fn collab_hello_digest(nonce: u64, site: u32, pubkey_hex: &str, display_name: &str) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"CELLAN-COLLAB-ID-V1\n");
    h.update(nonce.to_le_bytes());
    h.update(site.to_le_bytes());
    h.update(pubkey_hex.to_ascii_lowercase().as_bytes());
    h.update(b"\n");
    h.update(display_name.as_bytes());
    h.finalize().into()
}

// ---------------------------------------------------------------------------
// 去中心化防回滚水印表
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct WatermarkEntry {
    pub doc_id: String,
    pub max_seq: u64,
    pub head_hash: String,
    pub last_seen_ms: u64,
    pub last_author: String,
    pub last_path_hash: String,
    pub strict: bool,
}

impl WatermarkEntry {
    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "doc_id": self.doc_id,
            "max_seq": self.max_seq,
            "head_hash": self.head_hash,
            "last_seen_ms": self.last_seen_ms,
            "last_author": self.last_author,
            "last_path_hash": self.last_path_hash,
            "strict": self.strict,
        })
    }

    fn from_json(v: &serde_json::Value) -> Option<Self> {
        Some(Self {
            doc_id: v.get("doc_id")?.as_str()?.to_string(),
            max_seq: v.get("max_seq")?.as_u64()?,
            head_hash: v.get("head_hash")?.as_str()?.to_string(),
            last_seen_ms: v.get("last_seen_ms").and_then(|x| x.as_u64()).unwrap_or(0),
            last_author: v
                .get("last_author")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            last_path_hash: v
                .get("last_path_hash")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            strict: v.get("strict").and_then(|x| x.as_bool()).unwrap_or(false),
        })
    }
}

#[derive(Clone, Debug)]
pub struct PathWatermark {
    pub doc_id: String,
    pub max_seq: u64,
    pub head_hash: String,
    pub last_seen_ms: u64,
    pub strict: bool,
}

impl PathWatermark {
    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "doc_id": self.doc_id,
            "max_seq": self.max_seq,
            "head_hash": self.head_hash,
            "last_seen_ms": self.last_seen_ms,
            "strict": self.strict,
        })
    }

    fn from_json(v: &serde_json::Value) -> Option<Self> {
        Some(Self {
            doc_id: v.get("doc_id")?.as_str()?.to_string(),
            max_seq: v.get("max_seq")?.as_u64()?,
            head_hash: v.get("head_hash")?.as_str()?.to_string(),
            last_seen_ms: v.get("last_seen_ms").and_then(|x| x.as_u64()).unwrap_or(0),
            strict: v.get("strict").and_then(|x| x.as_bool()).unwrap_or(false),
        })
    }
}

#[derive(Clone, Debug, Default)]
struct WatermarkStore {
    by_doc_id: HashMap<String, WatermarkEntry>,
    by_path_hash: HashMap<String, PathWatermark>,
    /// True when reading or quarantining an existing file failed; prevents overwriting disk data.
    unwritable: bool,
}

struct WatermarkStoreCacheEntry {
    path: PathBuf,
    stamp: Option<(Option<std::time::SystemTime>, u64)>,
    store: std::sync::Arc<WatermarkStore>,
}

/// In-memory copy of `audit_watermarks.json`, validated against the file's path, mtime and
/// length on every load (one `metadata` call instead of a read and JSON parse). Any external
/// rewrite changes the stamp and forces a reparse, so rollback checks still see the file.
/// Lock order: always `AUDIT_STORE_IO_LOCK` first, then `WATERMARK_STORE_CACHE`.
static WATERMARK_STORE_CACHE: std::sync::Mutex<Option<WatermarkStoreCacheEntry>> =
    std::sync::Mutex::new(None);
#[cfg(test)]
static WATERMARK_DISK_PARSES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

const WATERMARKS_RESET_MSG: &str =
    "本机审计见证记录已损坏并重新建立，旧文件另行保留。此前见过的版本暂时无法核对是否被回退";
const WATERMARKS_UNREADABLE_MSG: &str =
    "本机审计见证记录暂时无法读取，本次未能核对文件是否被回退";
const TRUST_RESET_MSG: &str =
    "本机保存的作者签名指纹已损坏并重新建立，旧文件另行保留。此前信任过的作者需要重新核实";

/// 本机审计记录的异常（所在文件与说明），等界面提示一次。
static STORE_PROBLEMS: std::sync::Mutex<Vec<(PathBuf, &'static str)>> =
    std::sync::Mutex::new(Vec::new());

fn note_store_problem(path: &Path, message: &'static str) {
    let mut problems = STORE_PROBLEMS.lock().unwrap_or_else(|e| e.into_inner());
    if !problems.iter().any(|(p, m)| p == path && *m == message) {
        problems.push((path.to_path_buf(), message));
    }
}

/// 取出待提示的本机审计记录异常。记录重置或读不到时有些核对做不了，需要告诉用户。
pub fn take_store_problem_notice() -> Option<String> {
    let mut problems = STORE_PROBLEMS.lock().unwrap_or_else(|e| e.into_inner());
    if problems.is_empty() {
        return None;
    }
    let mine = [audit_path(WATERMARKS_FILE), audit_path(TRUST_FILE)];
    let mut messages = Vec::new();
    problems.retain(|(path, message)| {
        let keep = !mine.contains(path);
        if !keep {
            messages.push(*message);
        }
        keep
    });
    (!messages.is_empty()).then(|| messages.join("；"))
}

impl WatermarkStore {
    /// 供核验使用：读不到记录时如实登记，避免没有核对却显示正常。
    /// Callers must hold `AUDIT_STORE_IO_LOCK`.
    fn load_for_check() -> Self {
        let store = Self::load();
        if store.unwritable {
            note_store_problem(&audit_path(WATERMARKS_FILE), WATERMARKS_UNREADABLE_MSG);
        }
        store
    }

    /// Callers must hold `AUDIT_STORE_IO_LOCK`.
    fn load() -> Self {
        Self::load_at(&audit_path(WATERMARKS_FILE))
    }

    /// Callers must hold `AUDIT_STORE_IO_LOCK`.
    fn load_at(path: &Path) -> Self {
        (*Self::load_arc_under_io_lock(path)).clone()
    }

    /// Read-only cached lookup: validates file mtime/len and returns a shared `Arc` without
    /// acquiring `AUDIT_STORE_IO_LOCK` or cloning the maps on cache hit.
    fn load_cached_arc(path: &Path) -> std::sync::Arc<Self> {
        let stamp = trust_file_stamp(path);
        {
            let guard = WATERMARK_STORE_CACHE.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = guard.as_ref()
                && entry.path == path
                && entry.stamp == stamp
            {
                return std::sync::Arc::clone(&entry.store);
            }
        }
        let _guard = AuditStoreLockGuard::lock_for_file(path);
        Self::load_arc_under_io_lock(path)
    }

    /// Callers must hold `AuditStoreLockGuard`.
    fn load_arc_under_io_lock(path: &Path) -> std::sync::Arc<Self> {
        let stamp = trust_file_stamp(path);
        {
            let guard = WATERMARK_STORE_CACHE.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = guard.as_ref()
                && entry.path == path
                && entry.stamp == stamp
            {
                return std::sync::Arc::clone(&entry.store);
            }
        }
        let store = std::sync::Arc::new(Self::parse_from_disk(path));
        if !store.unwritable {
            let post_stamp = trust_file_stamp(path);
            let mut guard = WATERMARK_STORE_CACHE.lock().unwrap_or_else(|e| e.into_inner());
            *guard = Some(WatermarkStoreCacheEntry {
                path: path.to_path_buf(),
                stamp: post_stamp,
                store: std::sync::Arc::clone(&store),
            });
        }
        store
    }

    fn parse_from_disk(path: &Path) -> Self {
        #[cfg(test)]
        WATERMARK_DISK_PARSES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let bytes = match std::fs::read(path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Self::default(),
            Err(_) => {
                return Self {
                    unwritable: true,
                    ..Self::default()
                };
            }
        };
        let parsed = std::str::from_utf8(&bytes)
            .ok()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
            .filter(|val| {
                val.is_object()
                    && val.get("by_doc_id").is_none_or(|v| v.is_object())
                    && val.get("by_path_hash").is_none_or(|v| v.is_object())
            });
        let Some(val) = parsed else {
            // Corrupt JSON/UTF-8 or non-object payload: quarantine the raw bytes before
            // initializing a fresh store; if quarantine fails, refuse to overwrite disk.
            if quarantine_corrupt_store_file(path).is_some() {
                note_store_problem(path, WATERMARKS_RESET_MSG);
                return Self::default();
            }
            return Self {
                unwritable: true,
                ..Self::default()
            };
        };
        let mut store = Self::default();
        if let Some(map) = val.get("by_doc_id").and_then(|v| v.as_object()) {
            for (k, v) in map {
                if let Some(entry) = WatermarkEntry::from_json(v) {
                    store.by_doc_id.insert(k.clone(), entry);
                }
            }
        }
        if let Some(map) = val.get("by_path_hash").and_then(|v| v.as_object()) {
            for (k, v) in map {
                if let Some(entry) = PathWatermark::from_json(v) {
                    store.by_path_hash.insert(k.clone(), entry);
                }
            }
        }
        store
    }

    fn save(&mut self) {
        self.save_at(&audit_path(WATERMARKS_FILE));
    }

    fn save_at(&mut self, path: &Path) {
        if self.unwritable {
            let mut guard = WATERMARK_STORE_CACHE.lock().unwrap_or_else(|e| e.into_inner());
            *guard = None;
            return;
        }
        // LRU 裁剪，保证本地配置目录也有严格上界
        if self.by_doc_id.len() > MAX_WATERMARK_DOCS {
            let mut items: Vec<(String, u64)> = self
                .by_doc_id
                .iter()
                .map(|(k, v)| (k.clone(), v.last_seen_ms))
                .collect();
            items.sort_by_key(|(_, ts)| *ts);
            let drop_n = self.by_doc_id.len() - MAX_WATERMARK_DOCS;
            for (k, _) in items.into_iter().take(drop_n) {
                self.by_doc_id.remove(&k);
            }
        }
        if self.by_path_hash.len() > MAX_WATERMARK_DOCS {
            let mut items: Vec<(String, u64)> = self
                .by_path_hash
                .iter()
                .map(|(k, v)| (k.clone(), v.last_seen_ms))
                .collect();
            items.sort_by_key(|(_, ts)| *ts);
            let drop_n = self.by_path_hash.len() - MAX_WATERMARK_DOCS;
            for (k, _) in items.into_iter().take(drop_n) {
                self.by_path_hash.remove(&k);
            }
        }
        let mut by_doc_id = serde_json::Map::new();
        for (k, v) in &self.by_doc_id {
            by_doc_id.insert(k.clone(), v.to_json());
        }
        let mut by_path_hash = serde_json::Map::new();
        for (k, v) in &self.by_path_hash {
            by_path_hash.insert(k.clone(), v.to_json());
        }
        let val = serde_json::json!({
            "by_doc_id": by_doc_id,
            "by_path_hash": by_path_hash,
        });
        let written = serde_json::to_vec_pretty(&val)
            .ok()
            .is_some_and(|bytes| write_atomic(path, &bytes).is_ok());
        let stamp = trust_file_stamp(path);
        let mut guard = WATERMARK_STORE_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        // Only cache what is actually on disk; a failed write must not hide the file's state.
        *guard = written.then(|| WatermarkStoreCacheEntry {
            path: path.to_path_buf(),
            stamp,
            store: std::sync::Arc::new(self.clone()),
        });
    }
}

fn normalized_path_hash(path: &Path) -> String {
    // A renamed or not yet written file no longer resolves; its folder still does.
    let canon = path.canonicalize().unwrap_or_else(|_| {
        path.parent()
            .zip(path.file_name())
            .and_then(|(dir, name)| Some(dir.canonicalize().ok()?.join(name)))
            .unwrap_or_else(|| path.to_path_buf())
    });
    let raw = canon.to_string_lossy().replace('\\', "/");
    let mut s = sheetcore::path_norm::normalize_nfc_owned(&raw);
    if cfg!(windows) {
        s = s.to_lowercase();
    }
    if let Some(rest) = s.strip_prefix("//?/") {
        s = rest.to_string();
    }
    let mut h = Sha256::new();
    h.update(b"cellan-path-wm-v1:");
    h.update(s.as_bytes());
    sheetcore::audit::hex_encode(&h.finalize())
}

/// 快速检查本机防回滚水印中是否记录过此路径的审计历史：
/// 普通无审计 `.xlsx` 打开时可据此零克隆跳过全簿审计核验，同时对曾启用审计而被剥离的文件保持 100% 检出率。
pub fn has_path_watermark(path: Option<&Path>) -> bool {
    let Some(path) = path else {
        return false;
    };
    let wm_path = audit_path(WATERMARKS_FILE);
    if !wm_path.is_file() {
        return false;
    }
    let path_hash = normalized_path_hash(path);
    let store = WatermarkStore::load_cached_arc(&wm_path);
    store.by_path_hash.contains_key(&path_hash)
}

/// 推进本机防回滚水印（仅在保存成功或通过验签的正常打开/协作同步时调用）
pub fn record_verified_watermark(path: Option<&Path>, log: &AuditLog) {
    record_verified_watermark_at_inner(&audit_path(WATERMARKS_FILE), path, log, PathRebind::Never);
}

/// 路径水印属于另一条审计链时，本次写入能否改绑到当前文件。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathRebind {
    Never,
    /// 普通编辑审计被外部软件清理后，用户在原路径重新开启审计：只能替换非严格的旧记录。
    NonStrict,
    /// 用户在软件内确认过这个路径换成当前文件（另存为覆盖、改名、信任此文件）。
    Confirmed,
}

impl PathRebind {
    fn allows(self, prev_strict: bool) -> bool {
        match self {
            Self::Never => false,
            Self::NonStrict => !prev_strict,
            Self::Confirmed => true,
        }
    }
}

pub fn record_rebound_watermark(path: Option<&Path>, log: &AuditLog, rebind: PathRebind) {
    record_verified_watermark_at_inner(&audit_path(WATERMARKS_FILE), path, log, rebind);
}

/// 两个路径是否指向同一份文件（大小写、网络盘写法等差异不算）。
pub fn same_document_path(a: Option<&Path>, b: &Path) -> bool {
    a.is_some_and(|a| a == b || normalized_path_hash(a) == normalized_path_hash(b))
}

/// 用户确认当前文件就是该路径应有的文件，本机不再按旧的审计链比对。
pub fn trust_current_file(path: &Path, log: Option<&AuditLog>) {
    if let Some(log) = log {
        record_rebound_watermark(Some(path), log, PathRebind::Confirmed);
    } else if has_path_watermark(Some(path)) {
        update_path_watermarks(&audit_path(WATERMARKS_FILE), |paths| {
            paths.remove(&normalized_path_hash(path));
        });
    }
}

fn update_path_watermarks(store_path: &Path, change: impl FnOnce(&mut HashMap<String, PathWatermark>)) {
    let _guard = AuditStoreLockGuard::lock_for_file(store_path);
    let mut store = WatermarkStore::load_at(store_path);
    if !store.unwritable {
        change(&mut store.by_path_hash);
        store.save_at(store_path);
    }
}

struct WatermarkJob {
    store_path: PathBuf,
    doc_path: PathBuf,
    /// 改名前的路径：旧记录跟着文件走，腾出来的文件名不再绑定原来的审计链。
    renamed_from: Option<PathBuf>,
    log: Option<std::sync::Arc<AuditLog>>,
}

impl WatermarkJob {
    fn run(&self) {
        let rebind = if let Some(old) = &self.renamed_from {
            let (from, to) = (normalized_path_hash(old), normalized_path_hash(&self.doc_path));
            update_path_watermarks(&self.store_path, |paths| {
                match paths.remove(&from) {
                    Some(entry) => paths.insert(to, entry),
                    None => paths.remove(&to),
                };
            });
            PathRebind::Confirmed
        } else {
            PathRebind::Never
        };
        if let Some(log) = &self.log {
            record_verified_watermark_at_inner(&self.store_path, Some(&self.doc_path), log, rebind);
        }
    }
}

enum WatermarkWork {
    Record(WatermarkJob),
    Flush(std::sync::mpsc::Sender<()>),
}

static WATERMARK_WORKER: std::sync::OnceLock<
    Option<std::sync::Mutex<std::sync::mpsc::Sender<WatermarkWork>>>,
> = std::sync::OnceLock::new();

fn watermark_worker() -> Option<std::sync::mpsc::Sender<WatermarkWork>> {
    WATERMARK_WORKER
        .get_or_init(|| {
            let (tx, rx) = std::sync::mpsc::channel::<WatermarkWork>();
            std::thread::Builder::new()
                .name("cellan-audit-watermark".into())
                .spawn(move || {
                    for work in rx {
                        match work {
                            WatermarkWork::Record(job) => job.run(),
                            WatermarkWork::Flush(done) => {
                                let _ = done.send(());
                            }
                        }
                    }
                })
                .ok()
                .map(|_| std::sync::Mutex::new(tx))
        })
        .as_ref()
        .map(|tx| tx.lock().unwrap_or_else(|e| e.into_inner()).clone())
}

/// Advances the rollback watermark off the UI thread. The store location is resolved here, so
/// the write lands in the same profile directory as a synchronous call. Jobs run in FIFO order
/// on one worker; the watermark update itself is monotonic, so a delayed write never lowers it.
pub fn record_verified_watermark_in_background(path: PathBuf, log: std::sync::Arc<AuditLog>) {
    queue_watermark_job(WatermarkJob {
        store_path: audit_path(WATERMARKS_FILE),
        doc_path: path,
        renamed_from: None,
        log: Some(log),
    });
}

/// 软件内改名后让水印跟着文件走。`log` 为当前核验通过的审计链，没有时只移动旧记录。
pub fn move_watermark_in_background(
    old: PathBuf,
    new: PathBuf,
    log: Option<std::sync::Arc<AuditLog>>,
) {
    let store_path = audit_path(WATERMARKS_FILE);
    if log.is_some() || store_path.is_file() {
        queue_watermark_job(WatermarkJob { store_path, doc_path: new, renamed_from: Some(old), log });
    }
}

fn queue_watermark_job(job: WatermarkJob) {
    let job = match watermark_worker() {
        Some(tx) => match tx.send(WatermarkWork::Record(job)) {
            Ok(()) => return,
            Err(std::sync::mpsc::SendError(WatermarkWork::Record(job))) => job,
            Err(_) => return,
        },
        None => job,
    };
    job.run();
}

/// Waits until every watermark write queued before this call has finished.
pub fn flush_background_watermarks() {
    let Some(Some(tx)) = WATERMARK_WORKER.get() else {
        return;
    };
    let tx = tx.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    if tx.send(WatermarkWork::Flush(done_tx)).is_ok() {
        let _ = done_rx.recv();
    }
}

fn record_verified_watermark_at_inner(
    store_path: &Path,
    path: Option<&Path>,
    log: &AuditLog,
    rebind: PathRebind,
) {
    let path_hash = path.map(normalized_path_hash).unwrap_or_default();
    let _guard = AuditStoreLockGuard::lock_for_file(store_path);
    let mut store = WatermarkStore::load_at(store_path);
    if store.unwritable {
        return;
    }
    let seq = log.head_seq();
    let head_hash = log.head_hash().to_string();
    let now_ms = sheetcore::revision::now_ms();
    let last_author = log
        .head()
        .and_then(|c| log.author_of(c.committer_idx))
        .map(|a| a.short_label())
        .unwrap_or_default();

    let prev_doc_strict = store
        .by_doc_id
        .get(&log.doc_id)
        .is_some_and(|prev| prev.strict);
    let effective_strict = log.is_strict_tamper_alert() || prev_doc_strict;

    let should_update = store
        .by_doc_id
        .get(&log.doc_id)
        .is_none_or(|prev| seq > prev.max_seq || (seq == prev.max_seq && head_hash == prev.head_hash));
    if should_update {
        store.by_doc_id.insert(
            log.doc_id.clone(),
            WatermarkEntry {
                doc_id: log.doc_id.clone(),
                max_seq: seq,
                head_hash: head_hash.clone(),
                last_seen_ms: now_ms,
                last_author,
                last_path_hash: path_hash.clone(),
                strict: effective_strict,
            },
        );
    }
    if !path_hash.is_empty() {
        // Never overwrite an existing path watermark belonging to a different `doc_id`
        // (especially strict-mode path watermarks) and never overwrite on a same-`seq` fork.
        // Only explicit in-place re-opt-in on a previously non-strict path may rebind.
        let path_ok = store.by_path_hash.get(&path_hash).is_none_or(|prev| {
            if prev.doc_id == log.doc_id {
                seq > prev.max_seq || (seq == prev.max_seq && head_hash == prev.head_hash)
            } else {
                rebind.allows(prev.strict)
            }
        });
        if path_ok {
            let path_strict = effective_strict
                || store
                    .by_path_hash
                    .get(&path_hash)
                    .is_some_and(|prev| prev.doc_id == log.doc_id && prev.strict);
            store.by_path_hash.insert(
                path_hash,
                PathWatermark {
                    doc_id: log.doc_id.clone(),
                    max_seq: seq,
                    head_hash,
                    last_seen_ms: now_ms,
                    strict: path_strict,
                },
            );
        }
    }
    store.save_at(store_path);
}

// ---------------------------------------------------------------------------
// TOFU 同事身份公钥信任簿
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthorTrustBadge {
    SelfDevice,
    KnownTrusted,
    KeyChanged,
    FirstSeen,
}

#[derive(Clone, Debug)]
struct TrustRecord {
    pubkey_hex: String,
    fingerprint: String,
    first_seen_ms: u64,
    last_seen_ms: u64,
    display_name: String,
    os_user: String,
    machine: String,
}

impl TrustRecord {
    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "pubkey_hex": self.pubkey_hex,
            "fingerprint": self.fingerprint,
            "first_seen_ms": self.first_seen_ms,
            "last_seen_ms": self.last_seen_ms,
            "display_name": self.display_name,
            "os_user": self.os_user,
            "machine": self.machine,
        })
    }

    fn from_json(v: &serde_json::Value) -> Option<Self> {
        Some(Self {
            pubkey_hex: v.get("pubkey_hex")?.as_str()?.to_string(),
            fingerprint: v.get("fingerprint").and_then(|x| x.as_str()).unwrap_or("").to_string(),
            first_seen_ms: v.get("first_seen_ms").and_then(|x| x.as_u64()).unwrap_or(0),
            last_seen_ms: v.get("last_seen_ms").and_then(|x| x.as_u64()).unwrap_or(0),
            display_name: v
                .get("display_name")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            os_user: v.get("os_user").and_then(|x| x.as_str()).unwrap_or("").to_string(),
            machine: v.get("machine").and_then(|x| x.as_str()).unwrap_or("").to_string(),
        })
    }
}

#[derive(Clone, Debug, Default)]
struct TrustStore {
    /// 标准化名字/账号键 -> 已知的公钥列表（首个视为首次信任基准）
    by_identity: HashMap<String, Vec<TrustRecord>>,
    /// True when reading or quarantining an existing file failed; prevents overwriting disk data.
    unwritable: bool,
}

struct TrustStoreCacheEntry {
    path: PathBuf,
    stamp: Option<(Option<std::time::SystemTime>, u64)>,
    checked_at: std::time::Instant,
    store: std::sync::Arc<TrustStore>,
}

/// 内存缓存 `audit_trust.json`（按路径 + mtime/长度校验，500ms 内零 syscall / 零锁竞争），
/// 消除审计面板每行每帧同步读盘与 JSON 解析。
/// 锁序约定：同时持锁时始终先锁 `AUDIT_STORE_IO_LOCK`，再锁 `TRUST_STORE_CACHE`。
static TRUST_STORE_CACHE: std::sync::OnceLock<std::sync::Mutex<Option<TrustStoreCacheEntry>>> =
    std::sync::OnceLock::new();

fn trust_file_stamp(path: &Path) -> Option<(Option<std::time::SystemTime>, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok(), meta.len()))
}

impl TrustStore {
    fn parse_from_disk(path: &Path) -> Self {
        let bytes = match std::fs::read(path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Self::default(),
            Err(_) => {
                return Self {
                    unwritable: true,
                    ..Self::default()
                };
            }
        };
        let parsed = std::str::from_utf8(&bytes)
            .ok()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
            .filter(|val| {
                val.is_object() && val.get("by_identity").is_none_or(|v| v.is_object())
            });
        let Some(val) = parsed else {
            if quarantine_corrupt_store_file(path).is_some() {
                note_store_problem(path, TRUST_RESET_MSG);
                return Self::default();
            }
            return Self {
                unwritable: true,
                ..Self::default()
            };
        };
        let mut store = Self::default();
        if let Some(map) = val.get("by_identity").and_then(|v| v.as_object()) {
            for (k, arr) in map {
                if let Some(items) = arr.as_array() {
                    let recs: Vec<TrustRecord> =
                        items.iter().filter_map(TrustRecord::from_json).collect();
                    if !recs.is_empty() {
                        store.by_identity.insert(k.clone(), recs);
                    }
                }
            }
        }
        store
    }

    fn load_under_io_lock(path: &Path) -> std::sync::Arc<Self> {
        let stamp = trust_file_stamp(path);
        let cache = TRUST_STORE_CACHE.get_or_init(|| std::sync::Mutex::new(None));
        {
            let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = guard.as_mut() {
                if entry.path == path && entry.stamp == stamp {
                    entry.checked_at = std::time::Instant::now();
                    return std::sync::Arc::clone(&entry.store);
                }
            }
        }
        let store = std::sync::Arc::new(Self::parse_from_disk(path));
        if !store.unwritable {
            let post_stamp = trust_file_stamp(path);
            let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
            *guard = Some(TrustStoreCacheEntry {
                path: path.to_path_buf(),
                stamp: post_stamp,
                checked_at: std::time::Instant::now(),
                store: std::sync::Arc::clone(&store),
            });
        }
        store
    }

    fn load_cached() -> std::sync::Arc<Self> {
        const RECHECK_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);
        let path = audit_path(TRUST_FILE);
        let cache = TRUST_STORE_CACHE.get_or_init(|| std::sync::Mutex::new(None));
        {
            let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = guard.as_mut() {
                if entry.path == path {
                    if entry.checked_at.elapsed() < RECHECK_INTERVAL {
                        return std::sync::Arc::clone(&entry.store);
                    }
                    let stamp = trust_file_stamp(&path);
                    if entry.stamp == stamp {
                        entry.checked_at = std::time::Instant::now();
                        return std::sync::Arc::clone(&entry.store);
                    }
                }
            }
        }
        let _guard = AuditStoreLockGuard::lock_for_file(&path);
        Self::load_under_io_lock(&path)
    }

    fn load() -> Self {
        let path = audit_path(TRUST_FILE);
        (*Self::load_under_io_lock(&path)).clone()
    }

    fn save(&mut self) {
        let path = audit_path(TRUST_FILE);
        let cache = TRUST_STORE_CACHE.get_or_init(|| std::sync::Mutex::new(None));
        if self.unwritable {
            let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
            *guard = None;
            return;
        }
        if self.by_identity.len() > MAX_TRUST_ENTRIES {
            let mut items: Vec<(String, u64)> = self
                .by_identity
                .iter()
                .map(|(k, v)| (k.clone(), v.iter().map(|r| r.last_seen_ms).max().unwrap_or(0)))
                .collect();
            items.sort_by_key(|(_, ts)| *ts);
            let drop_n = self.by_identity.len() - MAX_TRUST_ENTRIES;
            for (k, _) in items.into_iter().take(drop_n) {
                self.by_identity.remove(&k);
            }
        }
        let mut by_identity = serde_json::Map::new();
        for (k, recs) in &self.by_identity {
            let arr: Vec<serde_json::Value> = recs.iter().map(TrustRecord::to_json).collect();
            by_identity.insert(k.clone(), serde_json::Value::Array(arr));
        }
        let val = serde_json::json!({
            "by_identity": by_identity,
        });
        let written = serde_json::to_vec_pretty(&val)
            .ok()
            .is_some_and(|bytes| write_atomic(&path, &bytes).is_ok());
        let stamp = trust_file_stamp(&path);
        let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        // Only cache what actually landed on disk; a failed write must invalidate stale memory.
        *guard = written.then(|| TrustStoreCacheEntry {
            path,
            stamp,
            checked_at: std::time::Instant::now(),
            store: std::sync::Arc::new(self.clone()),
        });
    }

    fn identity_keys(author: &AuditAuthor) -> Vec<String> {
        let mut keys = Vec::new();
        let dn = author.display_name.trim().to_ascii_lowercase();
        if !dn.is_empty() {
            keys.push(format!("name:{dn}"));
        }
        let u = author.os_user.trim().to_ascii_lowercase();
        let m = author.machine.trim().to_ascii_lowercase();
        if !u.is_empty() && !m.is_empty() {
            keys.push(format!("acct:{u}@{m}"));
        }
        keys
    }
}

pub fn trust_badge_for_author(author: &AuditAuthor, my_pubkey: Option<&str>) -> AuthorTrustBadge {
    if my_pubkey.is_some_and(|pk| !pk.is_empty() && pk.eq_ignore_ascii_case(&author.pubkey_hex)) {
        return AuthorTrustBadge::SelfDevice;
    }
    let store = TrustStore::load_cached();
    let keys = TrustStore::identity_keys(author);
    let mut saw_known = false;
    for k in &keys {
        if let Some(list) = store.by_identity.get(k) {
            if let Some(first) = list.first() {
                if first.pubkey_hex.eq_ignore_ascii_case(&author.pubkey_hex) {
                    saw_known = true;
                } else {
                    return AuthorTrustBadge::KeyChanged;
                }
            }
        }
    }
    if saw_known {
        AuthorTrustBadge::KnownTrusted
    } else {
        AuthorTrustBadge::FirstSeen
    }
}

// ---------------------------------------------------------------------------
// 完整综合核验入口（核心哈希链/签名/状态根 + 本地防回滚水印 + TOFU 身份簿）
// ---------------------------------------------------------------------------

pub fn verify_workbook_full(
    path: Option<&Path>,
    wb: &Workbook,
    my_pubkey: Option<&str>,
) -> Option<AuditVerification> {
    // Perform expensive CPU verification and path hashing outside the local-store I/O lock
    // so concurrent tabs verify in parallel while JSON watermark/trust read-modify-writes stay serialized.
    let path_hash = path.map(normalized_path_hash);
    let core_verification = sheetcore::audit::verify_workbook_audit(wb);
    let stripped_prev = if core_verification.is_none() {
        let wm_store = WatermarkStore::load_cached_arc(&audit_path(WATERMARKS_FILE));
        path_hash
            .as_deref()
            .and_then(|ph| wm_store.by_path_hash.get(ph).cloned())
    } else {
        None
    };

    let Some(mut verification) = core_verification else {
        // 文件当前没有任何审计日志，但检查本机路径水印：
        // - 严格防篡改模式下，被剥离或旧备份覆盖属于高危红警（Tampered / RollbackDetected）；
        // - 普通编辑审计模式下，WPS / Excel 另存往往会清理 customXml，仅温和记录为 Warning(AuditStripped)，不弹顶栏红警。
        if let Some(prev) = stripped_prev {
            let mut v = AuditVerification {
                severity: if prev.strict {
                    AuditSeverity::Tampered
                } else {
                    AuditSeverity::Warning
                },
                strict_tamper_alert: prev.strict,
                doc_id: Some(prev.doc_id),
                head_seq: 0,
                head_hash: String::new(),
                current_state_hash: sheetcore::audit::workbook_state_hash(wb),
                expected_state_hash: None,
                embedded_bytes: 0,
                detailed_commit_count: 0,
                rolled_up_commit_count: 0,
                blame_count: 0,
                issues: Vec::new(),
            };
            if prev.strict {
                v.push_issue(AuditIssue {
                    severity: AuditSeverity::Tampered,
                    kind: AuditIssueKind::PathReplaced,
                    seq: None,
                    message: format!(
                        "高危告警：此路径文件曾启用严格防篡改审计（本机记录至第 #{} 版），但当前文件不含任何审计记录！可能被外部软件清除了审计数据，或被启用审计前的旧备份覆盖。",
                        prev.max_seq
                    ),
                });
            } else {
                v.push_issue(AuditIssue {
                    severity: AuditSeverity::Warning,
                    kind: AuditIssueKind::AuditStripped,
                    seq: None,
                    message: format!(
                        "审计记录已被外部软件清理：此路径文件此前开启了编辑审计（本机记录至第 #{} 版），当前文件已不含审计数据（WPS / Excel 另存时常会移除扩展 XML）。如需继续记录，可在审计面板中重新开启。",
                        prev.max_seq
                    ),
                });
            }
            return Some(v);
        }
        return None;
    };

    let Some(log) = wb.audit.log.as_ref() else {
        // 若核心验签检出普通模式的外部剥离，再交叉核对本机水印是否曾见证该文档/路径为严格模式，
        // 防止外部同时剥离 customXml 并降级 _sc_audit_meta 中的 strict 标记。
        if !verification.strict_tamper_alert
            && verification
                .issues
                .iter()
                .any(|i| i.kind == AuditIssueKind::AuditStripped)
        {
            let wm_store = WatermarkStore::load_cached_arc(&audit_path(WATERMARKS_FILE));
            let known_strict = verification
                .doc_id
                .as_deref()
                .and_then(|id| wm_store.by_doc_id.get(id))
                .is_some_and(|e| e.strict)
                || path_hash
                    .as_deref()
                    .and_then(|ph| wm_store.by_path_hash.get(ph))
                    .is_some_and(|e| e.strict);
            if known_strict {
                verification.strict_tamper_alert = true;
                verification.push_issue(AuditIssue {
                    severity: AuditSeverity::Tampered,
                    kind: AuditIssueKind::AuditStripped,
                    seq: None,
                    message: "高危告警：本机水印记录此文件曾开启严格防篡改模式，但当前文件的审计数据已被清除！".to_string(),
                });
            }
        }
        return Some(verification);
    };

    let _guard = AuditStoreLockGuard::lock_default();
    let mut wm_store = WatermarkStore::load_for_check();

    // 1. 去中心化防回滚 / 分叉 / 策略降级 / 路径 doc_id 替换水印核验
    let seq = log.head_seq();
    let head_hash = log.head_hash();
    let log_strict = log.is_strict_tamper_alert();
    let prev_doc_strict = wm_store
        .by_doc_id
        .get(&log.doc_id)
        .is_some_and(|p| p.strict);
    let mut saw_rollback = false;
    let mut saw_fork = false;
    let mut saw_downgrade = false;
    if let Some(prev) = wm_store.by_doc_id.get(&log.doc_id) {
        if seq < prev.max_seq {
            saw_rollback = true;
            verification.push_issue(AuditIssue {
                severity: AuditSeverity::Tampered,
                kind: AuditIssueKind::RollbackDetected,
                seq: Some(seq),
                message: format!(
                    "检测到版本回退！本机曾见证此文档达到第 #{} 版（上次由 {} 提交），当前文件仅为第 #{} 版（疑似被旧备份覆盖）",
                    prev.max_seq, prev.last_author, seq
                ),
            });
        } else if seq == prev.max_seq && head_hash != prev.head_hash {
            saw_fork = true;
            verification.push_issue(AuditIssue {
                severity: AuditSeverity::Tampered,
                kind: AuditIssueKind::ForkDetected,
                seq: Some(seq),
                message: format!(
                    "检测到审计链分叉！同为第 #{} 版，当前提交哈希（{}…）与本机此前见证（{}…）不一致",
                    seq,
                    safe_prefix(&head_hash, 10),
                    safe_prefix(&prev.head_hash, 10),
                ),
            });
        }
        if prev.strict && !log_strict {
            saw_downgrade = true;
            verification.strict_tamper_alert = true;
            verification.push_issue(AuditIssue {
                severity: AuditSeverity::Tampered,
                kind: AuditIssueKind::RollbackDetected,
                seq: Some(seq),
                message: "检测到严格防篡改策略被降级！本机曾见证此文档开启严格防篡改模式，但当前文件显示为普通审计模式".to_string(),
            });
        }
    }
    let mut allow_path_watermark_update = true;
    let mut prev_path_same_doc_strict = false;
    if let Some(prev_path) = path_hash
        .as_deref()
        .and_then(|ph| wm_store.by_path_hash.get(ph))
    {
        if prev_path.doc_id != log.doc_id {
            allow_path_watermark_update = false;
            if prev_path.strict {
                verification.strict_tamper_alert = true;
                verification.push_issue(AuditIssue {
                    severity: AuditSeverity::Tampered,
                    kind: AuditIssueKind::PathReplaced,
                    seq: Some(seq),
                    message: format!(
                        "高危告警：此路径文件曾启用严格防篡改审计（原文档已见证至第 #{} 版），当前文件却换成了全新的审计链！疑似被剥离后重建审计链或被其他文件覆盖。",
                        prev_path.max_seq
                    ),
                });
            } else {
                verification.push_issue(AuditIssue {
                    severity: AuditSeverity::Warning,
                    kind: AuditIssueKind::PathReplaced,
                    seq: Some(seq),
                    message: format!(
                        "审计链身份变更：此路径文件此前见证的审计文档（第 #{} 版）与当前文件的审计链标识不一致（可能被其他副本覆盖，或经外部软件清除后重新开启了审计）",
                        prev_path.max_seq
                    ),
                });
            }
        } else {
            prev_path_same_doc_strict = prev_path.strict;
            if !saw_rollback && seq < prev_path.max_seq {
                verification.push_issue(AuditIssue {
                    severity: AuditSeverity::Tampered,
                    kind: AuditIssueKind::RollbackDetected,
                    seq: Some(seq),
                    message: format!(
                        "检测到版本回退！本机曾见证此路径文档达到第 #{} 版，当前文件仅为第 #{} 版（疑似被旧备份覆盖）",
                        prev_path.max_seq, seq
                    ),
                });
            } else if !saw_fork && seq == prev_path.max_seq && head_hash != prev_path.head_hash {
                verification.push_issue(AuditIssue {
                    severity: AuditSeverity::Tampered,
                    kind: AuditIssueKind::ForkDetected,
                    seq: Some(seq),
                    message: format!(
                        "检测到审计链分叉！同为第 #{} 版，当前提交哈希（{}…）与本机路径水印此前见证（{}…）不一致",
                        seq,
                        safe_prefix(&head_hash, 10),
                        safe_prefix(&prev_path.head_hash, 10),
                    ),
                });
            }
            if !saw_downgrade && prev_path.strict && !log_strict {
                verification.strict_tamper_alert = true;
                verification.push_issue(AuditIssue {
                    severity: AuditSeverity::Tampered,
                    kind: AuditIssueKind::RollbackDetected,
                    seq: Some(seq),
                    message: "检测到严格防篡改策略被降级！本机路径水印曾见证此文档开启严格防篡改模式，但当前文件显示为普通审计模式".to_string(),
                });
            }
        }
    }
    let effective_strict = log_strict || prev_doc_strict || prev_path_same_doc_strict;

    // 2. TOFU 作者身份公钥指纹核验
    let mut trust_store = TrustStore::load();
    let now_ms = sheetcore::revision::now_ms();
    let mut warned_keys: std::collections::HashSet<String> = std::collections::HashSet::new();
    for author in &log.author_dict {
        if author.pubkey_hex.is_empty() {
            continue;
        }
        if my_pubkey.is_some_and(|pk| pk.eq_ignore_ascii_case(&author.pubkey_hex)) {
            continue;
        }
        let fp = author.fingerprint();
        for key in TrustStore::identity_keys(author) {
            if let Some(records) = trust_store.by_identity.get(&key) {
                if let Some(first) = records.first() {
                    if !first.pubkey_hex.eq_ignore_ascii_case(&author.pubkey_hex)
                        && warned_keys.insert(format!("{key}|{}", author.pubkey_hex))
                    {
                        verification.push_issue(AuditIssue {
                            severity: AuditSeverity::Warning,
                            kind: AuditIssueKind::IdentityKeyChanged,
                            seq: None,
                            message: format!(
                                "作者身份指纹变化：{} 本次签名指纹为 {}，与本机首次信任记录（{}）不同（请核实是否更换设备或同名冒充）",
                                author.short_label(),
                                fp,
                                first.fingerprint
                            ),
                        });
                    }
                }
            }
        }
    }

    // 3. 仅在非 Tampered 状态下推进本机水印与 TOFU 信任库（防止恶意文件污染本机信任基准）
    if verification.severity != AuditSeverity::Tampered {
        let last_author = log
            .head()
            .and_then(|c| log.author_of(c.committer_idx))
            .map(|a| a.short_label())
            .unwrap_or_default();
        let ph_str = path_hash.clone().unwrap_or_default();
        let doc_ok = wm_store
            .by_doc_id
            .get(&log.doc_id)
            .is_none_or(|p| seq > p.max_seq || (seq == p.max_seq && head_hash == p.head_hash));
        if doc_ok {
            wm_store.by_doc_id.insert(
                log.doc_id.clone(),
                WatermarkEntry {
                    doc_id: log.doc_id.clone(),
                    max_seq: seq,
                    head_hash: head_hash.to_string(),
                    last_seen_ms: now_ms,
                    last_author,
                    last_path_hash: ph_str.clone(),
                    strict: effective_strict,
                },
            );
        }
        if allow_path_watermark_update
            && let Some(ph) = path_hash
        {
            let path_ok = wm_store.by_path_hash.get(&ph).is_none_or(|p| {
                p.doc_id == log.doc_id
                    && (seq > p.max_seq || (seq == p.max_seq && head_hash == p.head_hash))
            });
            if path_ok {
                let path_strict = effective_strict
                    || wm_store
                        .by_path_hash
                        .get(&ph)
                        .is_some_and(|p| p.doc_id == log.doc_id && p.strict);
                wm_store.by_path_hash.insert(
                    ph,
                    PathWatermark {
                        doc_id: log.doc_id.clone(),
                        max_seq: seq,
                        head_hash: head_hash.to_string(),
                        last_seen_ms: now_ms,
                        strict: path_strict,
                    },
                );
            }
        }
        wm_store.save();

        let mut trust_dirty = false;
        for author in &log.author_dict {
            if author.pubkey_hex.is_empty() {
                continue;
            }
            for key in TrustStore::identity_keys(author) {
                let list = trust_store.by_identity.entry(key).or_default();
                if let Some(existing) = list
                    .iter_mut()
                    .find(|r| r.pubkey_hex.eq_ignore_ascii_case(&author.pubkey_hex))
                {
                    existing.last_seen_ms = now_ms;
                } else {
                    list.push(TrustRecord {
                        pubkey_hex: author.pubkey_hex.clone(),
                        fingerprint: author.fingerprint(),
                        first_seen_ms: now_ms,
                        last_seen_ms: now_ms,
                        display_name: author.display_name.clone(),
                        os_user: author.os_user.clone(),
                        machine: author.machine.clone(),
                    });
                }
                trust_dirty = true;
            }
        }
        if trust_dirty {
            trust_store.save();
        }
    }

    Some(verification)
}

/// 针对“保存前已知干净且本次由本机密钥新签/续签提交”的保存快速核验路径：
/// 复用保存线程刚刚算出的 `current_state_hash`，单次获取本机存储锁完成防回滚/分叉检查、
/// TOFU 身份核验与水印/信任库落盘，彻底省去保存后第 3 遍整簿 SHA-256 与重复 JSON 读写。
pub fn verify_after_clean_save(
    path: Option<&Path>,
    log: &AuditLog,
    current_state_hash: String,
    my_pubkey: Option<&str>,
) -> AuditVerification {
    verify_after_clean_save_with_rebind(path, log, current_state_hash, my_pubkey, PathRebind::Never)
}

pub fn verify_after_clean_save_with_rebind(
    path: Option<&Path>,
    log: &AuditLog,
    current_state_hash: String,
    my_pubkey: Option<&str>,
    rebind: PathRebind,
) -> AuditVerification {
    let path_hash = path.map(normalized_path_hash);
    let embedded_bytes = log.encoded_compact_len().unwrap_or(0);
    let mut verification = AuditVerification {
        severity: AuditSeverity::Verified,
        strict_tamper_alert: log.is_strict_tamper_alert(),
        doc_id: Some(log.doc_id.clone()),
        head_seq: log.head_seq(),
        head_hash: log.head_hash().to_string(),
        current_state_hash,
        expected_state_hash: log.head_state_hash().map(|s| s.to_string()),
        embedded_bytes,
        detailed_commit_count: log.commits.len(),
        rolled_up_commit_count: log.rolled_up_count(),
        blame_count: log.blame.len(),
        issues: Vec::new(),
    };

    let _guard = AuditStoreLockGuard::lock_default();
    let mut wm_store = WatermarkStore::load_for_check();

    let seq = log.head_seq();
    let head_hash = log.head_hash();
    let log_strict = log.is_strict_tamper_alert();
    let prev_doc_strict = wm_store
        .by_doc_id
        .get(&log.doc_id)
        .is_some_and(|p| p.strict);
    let mut saw_rollback = false;
    let mut saw_fork = false;
    let mut saw_downgrade = false;
    if let Some(prev) = wm_store.by_doc_id.get(&log.doc_id) {
        if seq < prev.max_seq {
            saw_rollback = true;
            verification.push_issue(AuditIssue {
                severity: AuditSeverity::Tampered,
                kind: AuditIssueKind::RollbackDetected,
                seq: Some(seq),
                message: format!(
                    "检测到版本回退！本机曾见证此文档达到第 #{} 版（上次由 {} 提交），当前文件仅为第 #{} 版（疑似被旧备份覆盖）",
                    prev.max_seq, prev.last_author, seq
                ),
            });
        } else if seq == prev.max_seq && head_hash != prev.head_hash {
            saw_fork = true;
            verification.push_issue(AuditIssue {
                severity: AuditSeverity::Tampered,
                kind: AuditIssueKind::ForkDetected,
                seq: Some(seq),
                message: format!(
                    "检测到审计链分叉！同为第 #{} 版，当前提交哈希（{}…）与本机此前见证（{}…）不一致",
                    seq,
                    safe_prefix(&head_hash, 10),
                    safe_prefix(&prev.head_hash, 10),
                ),
            });
        }
        if prev.strict && !log_strict {
            saw_downgrade = true;
            verification.strict_tamper_alert = true;
            verification.push_issue(AuditIssue {
                severity: AuditSeverity::Tampered,
                kind: AuditIssueKind::RollbackDetected,
                seq: Some(seq),
                message: "检测到严格防篡改策略被降级！本机曾见证此文档开启严格防篡改模式，但当前文件显示为普通审计模式".to_string(),
            });
        }
    }
    let mut allow_path_watermark_update = true;
    let mut prev_path_same_doc_strict = false;
    if let Some(prev_path) = path_hash
        .as_deref()
        .and_then(|ph| wm_store.by_path_hash.get(ph))
    {
        if prev_path.doc_id != log.doc_id {
            if rebind.allows(prev_path.strict) {
                // The user chose this file name in the save dialog, so the old entry is retired.
            } else if prev_path.strict {
                allow_path_watermark_update = false;
                verification.strict_tamper_alert = true;
                verification.push_issue(AuditIssue {
                    severity: AuditSeverity::Tampered,
                    kind: AuditIssueKind::PathReplaced,
                    seq: Some(seq),
                    message: format!(
                        "高危告警：此路径文件曾启用严格防篡改审计（原文档已见证至第 #{} 版），当前保存的文档属于另一条审计链，未覆盖原有严格路径水印。",
                        prev_path.max_seq
                    ),
                });
            } else {
                allow_path_watermark_update = false;
                verification.push_issue(AuditIssue {
                    severity: AuditSeverity::Warning,
                    kind: AuditIssueKind::PathReplaced,
                    seq: Some(seq),
                    message: format!(
                        "审计链身份变更：此路径文件此前见证的审计文档（第 #{} 版）与当前文件的审计链标识不一致",
                        prev_path.max_seq
                    ),
                });
            }
        } else {
            prev_path_same_doc_strict = prev_path.strict;
            if !saw_rollback && seq < prev_path.max_seq {
                verification.push_issue(AuditIssue {
                    severity: AuditSeverity::Tampered,
                    kind: AuditIssueKind::RollbackDetected,
                    seq: Some(seq),
                    message: format!(
                        "检测到版本回退！本机曾见证此路径文档达到第 #{} 版，当前文件仅为第 #{} 版",
                        prev_path.max_seq, seq
                    ),
                });
            } else if !saw_fork && seq == prev_path.max_seq && head_hash != prev_path.head_hash {
                verification.push_issue(AuditIssue {
                    severity: AuditSeverity::Tampered,
                    kind: AuditIssueKind::ForkDetected,
                    seq: Some(seq),
                    message: format!(
                        "检测到审计链分叉！同为第 #{} 版，当前提交哈希（{}…）与本机路径水印此前见证（{}…）不一致",
                        seq,
                        safe_prefix(&head_hash, 10),
                        safe_prefix(&prev_path.head_hash, 10),
                    ),
                });
            }
            if !saw_downgrade && prev_path.strict && !log_strict {
                verification.strict_tamper_alert = true;
                verification.push_issue(AuditIssue {
                    severity: AuditSeverity::Tampered,
                    kind: AuditIssueKind::RollbackDetected,
                    seq: Some(seq),
                    message: "检测到严格防篡改策略被降级！本机路径水印曾见证此文档开启严格防篡改模式，但当前文件显示为普通审计模式".to_string(),
                });
            }
        }
    }
    let effective_strict = log_strict || prev_doc_strict || prev_path_same_doc_strict;

    let mut trust_store = TrustStore::load();
    let now_ms = sheetcore::revision::now_ms();
    let mut warned_keys: std::collections::HashSet<String> = std::collections::HashSet::new();
    for author in &log.author_dict {
        if author.pubkey_hex.is_empty() {
            continue;
        }
        if my_pubkey.is_some_and(|pk| pk.eq_ignore_ascii_case(&author.pubkey_hex)) {
            continue;
        }
        let fp = author.fingerprint();
        for key in TrustStore::identity_keys(author) {
            if let Some(records) = trust_store.by_identity.get(&key) {
                if let Some(first) = records.first() {
                    if !first.pubkey_hex.eq_ignore_ascii_case(&author.pubkey_hex)
                        && warned_keys.insert(format!("{key}|{}", author.pubkey_hex))
                    {
                        verification.push_issue(AuditIssue {
                            severity: AuditSeverity::Warning,
                            kind: AuditIssueKind::IdentityKeyChanged,
                            seq: None,
                            message: format!(
                                "作者身份指纹变化：{} 本次签名指纹为 {}，与本机首次信任记录（{}）不同（请核实是否更换设备或同名冒充）",
                                author.short_label(),
                                fp,
                                first.fingerprint
                            ),
                        });
                    }
                }
            }
        }
    }

    if verification.severity != AuditSeverity::Tampered {
        let last_author = log
            .head()
            .and_then(|c| log.author_of(c.committer_idx))
            .map(|a| a.short_label())
            .unwrap_or_default();
        let ph_str = path_hash.clone().unwrap_or_default();
        let doc_ok = wm_store
            .by_doc_id
            .get(&log.doc_id)
            .is_none_or(|p| seq > p.max_seq || (seq == p.max_seq && head_hash == p.head_hash));
        if doc_ok {
            wm_store.by_doc_id.insert(
                log.doc_id.clone(),
                WatermarkEntry {
                    doc_id: log.doc_id.clone(),
                    max_seq: seq,
                    head_hash: head_hash.to_string(),
                    last_seen_ms: now_ms,
                    last_author,
                    last_path_hash: ph_str,
                    strict: effective_strict,
                },
            );
        }
        if allow_path_watermark_update
            && let Some(ph) = path_hash
        {
            let path_ok = wm_store.by_path_hash.get(&ph).is_none_or(|p| {
                if p.doc_id == log.doc_id {
                    seq > p.max_seq || (seq == p.max_seq && head_hash == p.head_hash)
                } else {
                    rebind.allows(p.strict)
                }
            });
            if path_ok {
                let path_strict = effective_strict
                    || wm_store
                        .by_path_hash
                        .get(&ph)
                        .is_some_and(|p| p.doc_id == log.doc_id && p.strict);
                wm_store.by_path_hash.insert(
                    ph,
                    PathWatermark {
                        doc_id: log.doc_id.clone(),
                        max_seq: seq,
                        head_hash: head_hash.to_string(),
                        last_seen_ms: now_ms,
                        strict: path_strict,
                    },
                );
            }
        }
        wm_store.save();

        let mut trust_dirty = false;
        for author in &log.author_dict {
            if author.pubkey_hex.is_empty() {
                continue;
            }
            for key in TrustStore::identity_keys(author) {
                let list = trust_store.by_identity.entry(key).or_default();
                if let Some(existing) = list
                    .iter_mut()
                    .find(|r| r.pubkey_hex.eq_ignore_ascii_case(&author.pubkey_hex))
                {
                    existing.last_seen_ms = now_ms;
                } else {
                    list.push(TrustRecord {
                        pubkey_hex: author.pubkey_hex.clone(),
                        fingerprint: author.fingerprint(),
                        first_seen_ms: now_ms,
                        last_seen_ms: now_ms,
                        display_name: author.display_name.clone(),
                        os_user: author.os_user.clone(),
                        machine: author.machine.clone(),
                    });
                }
                trust_dirty = true;
            }
        }
        if trust_dirty {
            trust_store.save();
        }
    }

    verification
}

// ---------------------------------------------------------------------------
// 已折叠审计明细的本机归档
// ---------------------------------------------------------------------------

const ARCHIVE_DIR: &str = "audit-archive";
const ARCHIVE_EXT: &str = "clnarc";
const ARCHIVE_ENTROPY: &[u8] = b"CELLAN-AUDIT-ARCHIVE-V1";
/// 面板一次最多载入的归档明细行数，超出的更早批次仍可导出查看。
const MAX_LOADED_ARCHIVE_ROWS: usize = 60_000;

/// 文档标识来自文件内容，不可直接拼进路径，这里取哈希作目录名。
fn archive_dir(doc_id: &str) -> PathBuf {
    let digest = Sha256::digest(doc_id.as_bytes());
    audit_path(ARCHIVE_DIR).join(sheetcore::audit::hex_encode(&digest[..16]))
}

/// 把刚从文件折叠掉的明细写入本机归档（DPAPI 加密，仅当前 Windows 用户可读）。
/// 写入失败的批次留在 `log.unarchived`，下次保存时重试，不阻断保存。
pub fn archive_folded(log: &mut AuditLog) {
    if log.unarchived.is_empty() {
        return;
    }
    let dir = archive_dir(&log.doc_id);
    log.unarchived.retain(|a| {
        let name = format!(
            "{:010}-{:010}-{}.{ARCHIVE_EXT}",
            a.rollup.from_seq,
            a.rollup.to_seq,
            a.rollup.anchor_hash.get(..16).unwrap_or("0")
        );
        let written = sheetcore::audit_ops::pack_archive(a)
            .and_then(|raw| sheetcore::audit::dpapi_protect(&raw, ARCHIVE_ENTROPY))
            .and_then(|enc| write_atomic(&dir.join(name), &enc));
        written.is_err()
    });
}

#[derive(Clone, Default)]
pub struct LoadedArchives {
    /// 已通过 Merkle 与签名核验的归档，按序号升序且彼此连续、紧接文件内明细
    pub archives: Vec<std::sync::Arc<sheetcore::audit::AuditColdArchive>>,
    /// 因数量上限未载入的更早批次
    pub skipped: usize,
}

/// 由新到旧读取与 `log` 折叠锚点匹配的本机归档。遇到缺失或核验不过的批次即停止：
/// 中间断档时无法确定更早记录的坐标，不能当作连续历史展示。`limited` 为假时不设行数上限。
pub fn load_archives(log: &AuditLog, limited: bool) -> LoadedArchives {
    let mut by_range: HashMap<(u64, u64), Vec<PathBuf>> = HashMap::new();
    if let Ok(entries) = std::fs::read_dir(archive_dir(&log.doc_id)) {
        for path in entries.flatten().map(|e| e.path()) {
            if path.extension().is_none_or(|e| e != ARCHIVE_EXT) {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else { continue };
            let mut parts = stem.split('-').map(str::parse::<u64>);
            if let (Some(Ok(from)), Some(Ok(to))) = (parts.next(), parts.next()) {
                by_range.entry((from, to)).or_default().push(path);
            }
        }
    }
    let mut out = LoadedArchives::default();
    let mut rows = 0usize;
    for (i, r) in log.rollups.iter().enumerate().rev() {
        if limited && rows >= MAX_LOADED_ARCHIVE_ROWS {
            out.skipped = i + 1;
            break;
        }
        let found = by_range.get(&(r.from_seq, r.to_seq)).and_then(|paths| {
            paths.iter().find_map(|p| {
                let enc = std::fs::read(p).ok()?;
                let raw = sheetcore::audit::dpapi_unprotect(&enc, ARCHIVE_ENTROPY).ok()?;
                let a = sheetcore::audit_ops::unpack_archive(&raw).ok()?;
                log.verify_cold_archive(&a).valid.then_some(a)
            })
        });
        let Some(a) = found else { break };
        rows += a.commits.iter().map(|c| c.cells.len() + c.bulk_ops.len()).sum::<usize>();
        out.archives.push(std::sync::Arc::new(a));
    }
    out.archives.reverse();
    out
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let seq = AUDIT_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let fname = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "store".into());
    let tmp = parent.join(format!(".{fname}.tmp-{}-{seq}", std::process::id()));
    {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }

    #[cfg(windows)]
    let replace_res: std::io::Result<()> = {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{
            MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
        };
        let src_w: Vec<u16> = tmp
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let dst_w: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        const BACKOFF_MS: [u64; 8] = [5, 10, 20, 40, 80, 100, 150, 200];
        let mut last_err = None;
        for (attempt, &delay_ms) in std::iter::once(&0u64).chain(BACKOFF_MS.iter()).enumerate() {
            if attempt > 0 {
                std::thread::sleep(std::time::Duration::from_millis(delay_ms));
            }
            let ok = unsafe {
                MoveFileExW(
                    src_w.as_ptr(),
                    dst_w.as_ptr(),
                    MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
                ) != 0
            };
            if ok {
                last_err = None;
                break;
            }
            let err = std::io::Error::last_os_error();
            let retryable = matches!(err.raw_os_error(), Some(5 | 32 | 33));
            last_err = Some(err);
            if !retryable {
                break;
            }
        }
        match last_err {
            None => Ok(()),
            Some(err) => Err(err),
        }
    };

    #[cfg(not(windows))]
    let replace_res: std::io::Result<()> = std::fs::rename(&tmp, path);

    if let Err(err) = replace_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(err).with_context(|| format!("原子写入 {} 失败", path.display()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sheetcore::audit::{compute_net_diff, AuditLog};
    use sheetcore::model::{Cell, Value, Workbook};
    use std::sync::Arc;

    #[test]
    fn watermark_store_cache_background_write_and_external_rewrite_keep_rollback_checks() {
        let env = crate::test_env::TestEnv::new("audit-wm-cache");
        let file = env.root().join("cached.xlsx");
        let kp = sheetcore::audit::generate_keypair().unwrap();
        let author = AuditAuthor {
            display_name: "王出纳".into(),
            os_user: "wang".into(),
            machine: "FIN-03".into(),
            pubkey_hex: kp.pubkey_hex.clone(),
        };
        let mut wb1 = Workbook::new_blank();
        wb1.sheets[0].set(0, 0, Cell { value: Value::Number(1.0), formula: None });
        let mut log = AuditLog::enable(&wb1, author.clone(), &kp, 1_700_000_000_000).unwrap();
        wb1.audit.log = Some(Arc::new(log.clone()));
        let mut wb2 = wb1.clone();
        wb2.sheets[0].set(0, 0, Cell { value: Value::Number(2.0), formula: None });
        let diff = compute_net_diff(&wb1, &wb2, &author, &HashMap::new(), &[]);
        log.append_commit(&wb2, author, &kp, "保存", &diff, &[], None, 1_700_000_060_000).unwrap();
        let log2 = Arc::new(log);
        wb2.audit.log = Some(Arc::clone(&log2));

        // The rename/fallback path queues the write; the store path is resolved in this profile.
        record_verified_watermark_in_background(file.clone(), Arc::clone(&log2));
        flush_background_watermarks();
        let wm_file = env.profile().join("CELLAN").join(WATERMARKS_FILE);
        assert!(wm_file.is_file(), "background write must land in the isolated profile");
        assert!(has_path_watermark(Some(&file)));

        // Repeated read-only and RMW loads hit memory: no reparse while the file stamp is unchanged.
        {
            let before = WATERMARK_DISK_PARSES.load(std::sync::atomic::Ordering::Relaxed);
            for _ in 0..5 {
                assert!(has_path_watermark(Some(&file)));
            }
            let _guard = AUDIT_STORE_IO_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            for _ in 0..5 {
                assert!(WatermarkStore::load().by_doc_id.contains_key(&log2.doc_id));
            }
            assert_eq!(WATERMARK_DISK_PARSES.load(std::sync::atomic::Ordering::Relaxed), before);
        }

        // Rollback to version 1 is still detected through the cached store.
        let v_rb = verify_workbook_full(Some(&file), &wb1, None).unwrap();
        assert!(v_rb.issues.iter().any(|i| i.kind == AuditIssueKind::RollbackDetected));

        // An external rewrite of the file changes the stamp and is reparsed, never masked.
        std::fs::write(&wm_file, b"{\"by_doc_id\":{},\"by_path_hash\":{}}").unwrap();
        assert!(!has_path_watermark(Some(&file)), "cache must follow the rewritten file");
        let v_after = verify_workbook_full(Some(&file), &wb1, None).unwrap();
        assert!(!v_after.issues.iter().any(|i| i.kind == AuditIssueKind::RollbackDetected));
        drop(env);
    }

    #[test]
    fn device_identity_dpapi_persists_isolated_and_detects_rollback_and_tofu_change() {
        let env = crate::test_env::TestEnv::new("audit-store");
        let kp1 = load_or_create_device_keypair().expect("首次创建本机密钥");
        let kp2 = load_or_create_device_keypair().expect("再次读取应返回同一把私钥");
        assert_eq!(kp1.pubkey_hex, kp2.pubkey_hex);
        assert!(env.profile().join("CELLAN").join(IDENTITY_FILE).is_file());

        // 构造文档并见证第 2 版
        let file = env.root().join("ledger.xlsx");
        let alice_kp = sheetcore::audit::generate_keypair().unwrap();
        let alice = AuditAuthor {
            display_name: "李会计".into(),
            os_user: "li".into(),
            machine: "FIN-02".into(),
            pubkey_hex: alice_kp.pubkey_hex.clone(),
        };
        let mut wb1 = Workbook::new_blank();
        wb1.sheets[0].set(0, 0, Cell { value: Value::Number(100.0), formula: None });
        let mut log1 = AuditLog::enable(&wb1, alice.clone(), &alice_kp, 1_700_000_000_000).unwrap();
        wb1.audit.log = Some(Arc::new(log1.clone()));

        let mut wb2 = wb1.clone();
        wb2.sheets[0].set(0, 0, Cell { value: Value::Number(200.0), formula: None });
        let diff = compute_net_diff(&wb1, &wb2, &alice, &HashMap::new(), &[]);
        log1.append_commit(&wb2, alice.clone(), &alice_kp, "保存修改", &diff, &[], None, 1_700_000_060_000)
            .unwrap();
        wb2.audit.log = Some(Arc::new(log1.clone()));

        // 本机打开第 2 版 -> Verified，写入水印 #2 与 李会计 TOFU 公钥
        let v2 = verify_workbook_full(Some(&file), &wb2, Some(&kp1.pubkey_hex)).unwrap();
        assert_eq!(v2.severity, AuditSeverity::Verified, "{:?}", v2.issues);

        // 1. 回滚测试：有人把昨天的 wb1（第 1 版）拷回来覆盖 -> 必须报 RollbackDetected
        let v_rb = verify_workbook_full(Some(&file), &wb1, Some(&kp1.pubkey_hex)).unwrap();
        assert_eq!(v_rb.severity, AuditSeverity::Tampered);
        assert!(v_rb.issues.iter().any(|i| i.kind == AuditIssueKind::RollbackDetected));

        // 2. 普通模式下路径剥离测试：WPS/Excel 另存覆盖导致无审计 -> 温和记录 Warning(AuditStripped)，不弹顶栏红警
        let clean_wb = Workbook::new_blank();
        let v_strip = verify_workbook_full(Some(&file), &clean_wb, Some(&kp1.pubkey_hex)).unwrap();
        assert_eq!(v_strip.severity, AuditSeverity::Warning);
        assert!(!v_strip.strict_tamper_alert);
        assert!(!v_strip.should_show_top_banner());
        assert!(v_strip.issues.iter().any(|i| i.kind == AuditIssueKind::AuditStripped));

        // 2b. 严格防篡改模式下路径剥离 & 策略降级测试 -> 必须触发高危 Tampered 红警
        let strict_file = env.root().join("strict_ledger.xlsx");
        let mut swb = Workbook::new_blank();
        swb.sheets[0].set(0, 0, Cell { value: Value::Number(300.0), formula: None });
        let slog = AuditLog::enable_with_policy(&swb, alice.clone(), &alice_kp, 1_700_000_000_000, true).unwrap();
        swb.audit.log = Some(Arc::new(slog.clone()));
        let sv1 = verify_workbook_full(Some(&strict_file), &swb, Some(&kp1.pubkey_hex)).unwrap();
        assert_eq!(sv1.severity, AuditSeverity::Verified);
        assert!(sv1.strict_tamper_alert);

        let sv_strip = verify_workbook_full(Some(&strict_file), &clean_wb, Some(&kp1.pubkey_hex)).unwrap();
        assert_eq!(sv_strip.severity, AuditSeverity::Tampered);
        assert!(sv_strip.strict_tamper_alert);
        assert!(sv_strip.should_show_top_banner());
        assert!(sv_strip.issues.iter().any(|i| i.kind == AuditIssueKind::PathReplaced));

        // 策略降级检测：同一 doc_id 在本机曾见证为 strict=true，企图加载非 strict 日志必报 Tampered
        let mut downgraded_wb = swb.clone();
        let mut downgraded_log = AuditLog::enable_with_policy(&downgraded_wb, alice.clone(), &alice_kp, 1_700_000_010_000, false).unwrap();
        downgraded_log.doc_id = slog.doc_id.clone();
        downgraded_wb.audit.log = Some(Arc::new(downgraded_log));
        let sv_down = verify_workbook_full(Some(&strict_file), &downgraded_wb, Some(&kp1.pubkey_hex)).unwrap();
        assert_eq!(sv_down.severity, AuditSeverity::Tampered);
        assert!(sv_down.should_show_top_banner());

        // 3. TOFU 冒充测试：陌生人改名叫“李会计”并用另一把私钥提交第 3 版 -> 必须报 IdentityKeyChanged 且触发顶栏提醒
        let imposter_kp = sheetcore::audit::generate_keypair().unwrap();
        let imposter = AuditAuthor {
            display_name: "李会计".into(),
            os_user: "hacker".into(),
            machine: "OTHER-PC".into(),
            pubkey_hex: imposter_kp.pubkey_hex.clone(),
        };
        let mut wb3 = wb2.clone();
        wb3.sheets[0].set(0, 0, Cell { value: Value::Number(9999.0), formula: None });
        let diff3 = compute_net_diff(&wb2, &wb3, &imposter, &HashMap::new(), &[]);
        let mut log3 = log1.clone();
        log3.append_commit(&wb3, imposter, &imposter_kp, "保存修改", &diff3, &[], None, 1_700_000_120_000)
            .unwrap();
        wb3.audit.log = Some(Arc::new(log3));
        let v3 = verify_workbook_full(Some(&file), &wb3, Some(&kp1.pubkey_hex)).unwrap();
        assert_eq!(v3.severity, AuditSeverity::Warning);
        assert!(v3.should_show_top_banner(), "作者身份指纹变更必须触发顶部提醒横幅");
        assert!(v3.issues.iter().any(|i| i.kind == AuditIssueKind::IdentityKeyChanged));
    }

    #[test]
    fn normalized_path_hash_matches_across_nfc_and_nfd_paths() {
        let nfc = Path::new("/Volumes/SharedNAS/財務/レポート_が_Café.xlsx");
        let nfd = Path::new("/Volumes/SharedNAS/財務/レホ\u{309A}ート_か\u{3099}_Cafe\u{0301}.xlsx");
        assert_eq!(normalized_path_hash(nfc), normalized_path_hash(nfd));
    }

    #[test]
    fn c12_damaged_or_unreadable_local_records_are_reported() {
        let env = crate::test_env::TestEnv::new("audit-store-problems");
        let app_dir = env.profile().join("CELLAN");
        std::fs::create_dir_all(&app_dir).unwrap();
        assert_eq!(take_store_problem_notice(), None);

        std::fs::write(app_dir.join(TRUST_FILE), b"not json").unwrap();
        std::fs::write(app_dir.join(WATERMARKS_FILE), b"not json").unwrap();
        {
            let _guard = AuditStoreLockGuard::lock_default();
            TrustStore::load();
            WatermarkStore::load_for_check();
        }
        let notice = take_store_problem_notice().expect("both resets are reported");
        assert!(notice.contains(TRUST_RESET_MSG) && notice.contains(WATERMARKS_RESET_MSG));
        assert_eq!(take_store_problem_notice(), None, "reported once");

        // 同名文件夹让读取失败，效果等同于文件被占用。
        std::fs::create_dir(app_dir.join(WATERMARKS_FILE)).unwrap();
        {
            let _guard = AuditStoreLockGuard::lock_default();
            assert!(WatermarkStore::load_for_check().unwritable);
        }
        assert_eq!(take_store_problem_notice().as_deref(), Some(WATERMARKS_UNREADABLE_MSG));
    }

    #[test]
    fn c12_cross_process_lock_write_atomic_fail_closed_quarantine_and_trust_cache() {
        let env = crate::test_env::TestEnv::new("audit-store-c12");
        let app_dir = env.profile().join("CELLAN");
        std::fs::create_dir_all(&app_dir).unwrap();

        // 1. OS-level exclusive cross-process file lock blocks a second handle until released.
        #[cfg(windows)]
        {
            let lock_path = app_dir.join(STORE_LOCK_FILE);
            let guard1 = cross_process_lock::FileLock::acquire(&lock_path, 0)
                .expect("first lock acquisition must succeed");
            let second = cross_process_lock::FileLock::acquire(
                &lock_path,
                cross_process_lock::LOCKFILE_FAIL_IMMEDIATELY,
            );
            assert!(
                second.is_err(),
                "second non-blocking lock on audit_store.lock must fail while held"
            );
            drop(guard1);
            let third = cross_process_lock::FileLock::acquire(
                &lock_path,
                cross_process_lock::LOCKFILE_FAIL_IMMEDIATELY,
            );
            assert!(third.is_ok(), "lock must succeed immediately after holder drops");
        }

        // 2. Corrupt non-empty watermark & trust JSON are quarantined to `.corrupt-*.bak`
        //    instead of silently wiped by `Self::default()`.
        let wm_path = app_dir.join(WATERMARKS_FILE);
        let corrupt_wm = b"{\"by_doc_id\": CORRUPT_TRUNCATED";
        std::fs::write(&wm_path, corrupt_wm).unwrap();
        {
            let _g = AuditStoreLockGuard::lock_for_file(&wm_path);
            let loaded = WatermarkStore::load_at(&wm_path);
            assert!(!loaded.unwritable);
            assert!(loaded.by_doc_id.is_empty());
        }
        let wm_quarantined = std::fs::read_dir(&app_dir)
            .unwrap()
            .flatten()
            .find(|e| {
                let n = e.file_name().to_string_lossy().into_owned();
                n.starts_with("audit_watermarks.json.corrupt-") && n.ends_with(".bak")
            })
            .expect("corrupt watermark store must be quarantined to .corrupt-*.bak");
        assert_eq!(std::fs::read(wm_quarantined.path()).unwrap(), corrupt_wm);

        let trust_path = app_dir.join(TRUST_FILE);
        let corrupt_trust = b"not-valid-json-at-all";
        std::fs::write(&trust_path, corrupt_trust).unwrap();
        {
            let _g = AuditStoreLockGuard::lock_for_file(&trust_path);
            let loaded = TrustStore::load();
            assert!(!loaded.unwritable);
            assert!(loaded.by_identity.is_empty());
        }
        let trust_quarantined = std::fs::read_dir(&app_dir)
            .unwrap()
            .flatten()
            .find(|e| {
                let n = e.file_name().to_string_lossy().into_owned();
                n.starts_with("audit_trust.json.corrupt-") && n.ends_with(".bak")
            })
            .expect("corrupt trust store must be quarantined to .corrupt-*.bak");
        assert_eq!(std::fs::read(trust_quarantined.path()).unwrap(), corrupt_trust);

        // 3. `write_atomic` fails closed without leaving temp files or falling back to std::fs::write.
        let dir_as_target = app_dir.join("cannot_replace_dir");
        std::fs::create_dir_all(&dir_as_target).unwrap();
        assert!(write_atomic(&dir_as_target, b"payload").is_err());
        assert!(
            !std::fs::read_dir(&app_dir)
                .unwrap()
                .flatten()
                .any(|e| e.file_name().to_string_lossy().contains(".tmp-")),
            "failed write_atomic must clean up its temp file"
        );

        // 4. Failed `TrustStore::save` must NOT cache unsaved entries in `TRUST_STORE_CACHE`.
        let _ = std::fs::remove_file(&trust_path);
        std::fs::create_dir_all(&trust_path).unwrap(); // make TRUST_FILE a directory so save fails
        let mut fake_trust = TrustStore::default();
        fake_trust.by_identity.insert(
            "name:ghost".into(),
            vec![TrustRecord {
                pubkey_hex: "aa".repeat(64),
                fingerprint: "AAAA".into(),
                first_seen_ms: 1,
                last_seen_ms: 1,
                display_name: "Ghost".into(),
                os_user: "g".into(),
                machine: "m".into(),
            }],
        );
        {
            let _g = AuditStoreLockGuard::lock_for_file(&trust_path);
            fake_trust.save();
        }
        let ghost = AuditAuthor {
            display_name: "Ghost".into(),
            os_user: "g".into(),
            machine: "m".into(),
            pubkey_hex: "bb".repeat(64),
        };
        assert_eq!(
            trust_badge_for_author(&ghost, None),
            AuthorTrustBadge::FirstSeen,
            "failed TrustStore::save must not poison in-memory TRUST_STORE_CACHE"
        );
        let _ = std::fs::remove_dir(&trust_path);
        drop(env);
    }

    #[test]
    fn h15_path_watermark_blocks_new_doc_id_bypass_and_same_seq_fork() {
        let env = crate::test_env::TestEnv::new("audit-store-h15");
        let kp = sheetcore::audit::generate_keypair().unwrap();
        let author = AuditAuthor {
            display_name: "张审核".into(),
            os_user: "zhang".into(),
            machine: "FIN-09".into(),
            pubkey_hex: kp.pubkey_hex.clone(),
        };

        // Witness strict-audited doc A (#2, strict=true) at `strict_path`.
        let strict_path = env.root().join("strict_budget.xlsx");
        let mut wb_a1 = Workbook::new_blank();
        wb_a1.sheets[0].set(0, 0, Cell { value: Value::Number(10.0), formula: None });
        let mut log_a =
            AuditLog::enable_with_policy(&wb_a1, author.clone(), &kp, 1_700_000_000_000, true)
                .unwrap();
        let mut wb_a2 = wb_a1.clone();
        wb_a2.sheets[0].set(0, 0, Cell { value: Value::Number(20.0), formula: None });
        let diff_a = compute_net_diff(&wb_a1, &wb_a2, &author, &HashMap::new(), &[]);
        log_a
            .append_commit(&wb_a2, author.clone(), &kp, "保存", &diff_a, &[], None, 1_700_000_060_000)
            .unwrap();
        let doc_a_id = log_a.doc_id.clone();
        let doc_a_hash = log_a.head_hash().to_string();
        wb_a2.audit.log = Some(Arc::new(log_a.clone()));
        let v_a = verify_workbook_full(Some(&strict_path), &wb_a2, None).unwrap();
        assert_eq!(v_a.severity, AuditSeverity::Verified);

        // Attacker strips audit, re-enables fresh non-strict audit -> brand-new doc B at SAME path.
        let mut wb_b = Workbook::new_blank();
        wb_b.sheets[0].set(0, 0, Cell { value: Value::Number(999.0), formula: None });
        let log_b =
            AuditLog::enable_with_policy(&wb_b, author.clone(), &kp, 1_700_000_120_000, false)
                .unwrap();
        assert_ne!(log_b.doc_id, doc_a_id);
        wb_b.audit.log = Some(Arc::new(log_b.clone()));

        // 1. `verify_workbook_full` MUST flag Tampered + RollbackDetected and NOT overwrite path watermark.
        let v_bypass = verify_workbook_full(Some(&strict_path), &wb_b, None).unwrap();
        assert_eq!(v_bypass.severity, AuditSeverity::Tampered);
        assert!(v_bypass.strict_tamper_alert);
        assert!(v_bypass.should_show_top_banner());
        assert!(
            v_bypass.issues.iter().any(|i| i.kind == AuditIssueKind::PathReplaced),
            "replacing strict-audited path with new doc_id must raise RollbackDetected"
        );

        // 2. `verify_after_clean_save` and `record_verified_watermark` MUST ALSO refuse overwriting doc A.
        let v_save = verify_after_clean_save(
            Some(&strict_path),
            &log_b,
            sheetcore::audit::workbook_state_hash(&wb_b),
            None,
        );
        assert_eq!(v_save.severity, AuditSeverity::Tampered);
        assert!(v_save.issues.iter().any(|i| i.kind == AuditIssueKind::PathReplaced));

        record_verified_watermark(Some(&strict_path), &log_b);
        let ph = normalized_path_hash(&strict_path);
        {
            let _g = AuditStoreLockGuard::lock_default();
            let store = WatermarkStore::load();
            let pw = store.by_path_hash.get(&ph).expect("path watermark must remain");
            assert_eq!(pw.doc_id, doc_a_id, "strict path watermark must NOT be overwritten by doc B");
            assert!(pw.strict);
            assert_eq!(pw.max_seq, 2);
            assert_eq!(pw.head_hash, doc_a_hash);
        }

        // 3. Same-seq fork on doc A at `strict_path`: `record_verified_watermark` must NOT overwrite head_hash.
        let mut wb_fork = wb_a1.clone();
        wb_fork.sheets[0].set(0, 0, Cell { value: Value::Number(777.0), formula: None });
        let mut log_fork =
            AuditLog::enable_with_policy(&wb_a1, author.clone(), &kp, 1_700_000_000_000, true)
                .unwrap();
        log_fork.doc_id = doc_a_id.clone();
        let diff_f = compute_net_diff(&wb_a1, &wb_fork, &author, &HashMap::new(), &[]);
        log_fork
            .append_commit(&wb_fork, author.clone(), &kp, "分叉", &diff_f, &[], None, 1_700_000_060_000)
            .unwrap();
        assert_eq!(log_fork.head_seq(), 2);
        assert_ne!(log_fork.head_hash(), doc_a_hash);
        record_verified_watermark(Some(&strict_path), &log_fork);
        {
            let _g = AuditStoreLockGuard::lock_default();
            let store = WatermarkStore::load();
            let pw = store.by_path_hash.get(&ph).unwrap();
            assert_eq!(pw.head_hash, doc_a_hash, "same-seq fork must NOT overwrite path watermark");
        }

        // 4. Non-strict path replaced by a different doc_id -> Warning + RollbackDetected, path watermark preserved.
        let normal_path = env.root().join("normal_budget.xlsx");
        let mut wb_c = Workbook::new_blank();
        wb_c.sheets[0].set(0, 0, Cell { value: Value::Number(1.0), formula: None });
        let log_c =
            AuditLog::enable_with_policy(&wb_c, author.clone(), &kp, 1_700_000_000_000, false)
                .unwrap();
        let doc_c_id = log_c.doc_id.clone();
        wb_c.audit.log = Some(Arc::new(log_c));
        assert_eq!(
            verify_workbook_full(Some(&normal_path), &wb_c, None).unwrap().severity,
            AuditSeverity::Verified
        );

        let v_norm_swap = verify_workbook_full(Some(&normal_path), &wb_b, None).unwrap();
        assert_eq!(v_norm_swap.severity, AuditSeverity::Warning);
        assert!(v_norm_swap.issues.iter().any(|i| i.kind == AuditIssueKind::PathReplaced));
        let ph_norm = normalized_path_hash(&normal_path);
        {
            let _g = AuditStoreLockGuard::lock_default();
            let store = WatermarkStore::load();
            assert_eq!(
                store.by_path_hash.get(&ph_norm).unwrap().doc_id,
                doc_c_id,
                "non-strict path watermark must NOT be silently overwritten on doc_id mismatch"
            );
        }
        drop(env);
    }

    #[test]
    fn h19_safe_prefix_and_watermark_fork_handle_multibyte_utf8_without_panic() {
        let env = crate::test_env::TestEnv::new("save-ocr-h19-audit-store");

        // 1) Direct prefix truncation checks across multi-byte CJK and 4-byte emoji.
        assert_eq!(safe_prefix("abcdef0123456789", 10), "abcdef0123");
        assert_eq!(safe_prefix("财务报表2025年终决算总账", 10), "财务报表2025年终");
        assert_eq!(safe_prefix("🎉🎊财务审计", 4), "🎉🎊财务");
        assert_eq!(safe_prefix("短", 10), "短");

        // 2) Exercise all 4 fork message formatting paths in `verify_workbook_full` and
        //    `verify_after_clean_save` with multi-byte UTF-8 `doc_id` and `commit_hash`
        //    whose byte index 10 falls mid-character.
        let kp = sheetcore::audit::generate_keypair().unwrap();
        let author = current_author("审计员", &kp);
        let doc_path = env.root().join("utf8_fork.xlsx");
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(1.0), formula: None });

        let mut log1 = AuditLog::enable_with_policy(&wb, author.clone(), &kp, 1_700_000_000_000, false)
            .unwrap();
        log1.doc_id = "财务报表文档标识二零二五".into();
        let witnessed_hash = "哈希值甲乙丙丁戊己庚辛壬癸".to_string();
        let ph = normalized_path_hash(&doc_path);
        // Seed both doc_id and path_hash watermarks directly with multi-byte UTF-8 hashes
        // (simulating persisted/deserialized watermark state before observing a forked file).
        {
            let _g = AuditStoreLockGuard::lock_default();
            let mut store = WatermarkStore::load();
            store.by_doc_id.insert(
                log1.doc_id.clone(),
                WatermarkEntry {
                    doc_id: log1.doc_id.clone(),
                    max_seq: 1,
                    head_hash: witnessed_hash.clone(),
                    last_seen_ms: 1_700_000_000_000,
                    last_author: "审计员".into(),
                    last_path_hash: ph.clone(),
                    strict: false,
                },
            );
            store.by_path_hash.insert(
                ph.clone(),
                PathWatermark {
                    doc_id: log1.doc_id.clone(),
                    max_seq: 1,
                    head_hash: witnessed_hash,
                    last_seen_ms: 1_700_000_000_000,
                    strict: false,
                },
            );
            store.save();
        }

        // Trigger doc-watermark fork (same doc_id, same seq, different multi-byte head_hash).
        let mut log_fork = log1.clone();
        Arc::make_mut(&mut log_fork.commits[0]).commit_hash = "分叉哈希子丑寅卯辰巳午未申酉".into();
        wb.audit.log = Some(Arc::new(log_fork.clone()));

        let v_full = verify_workbook_full(Some(&doc_path), &wb, None).unwrap();
        assert!(
            v_full.issues.iter().any(|i| i.kind == AuditIssueKind::ForkDetected),
            "expected ForkDetected on doc_id fork without UTF-8 panic"
        );
        let v_clean = verify_after_clean_save(
            Some(&doc_path),
            &log_fork,
            sheetcore::audit::workbook_state_hash(&wb),
            None,
        );
        assert!(
            v_clean.issues.iter().any(|i| i.kind == AuditIssueKind::ForkDetected),
            "expected ForkDetected in verify_after_clean_save without UTF-8 panic"
        );

        // Also trigger path-watermark-only fork by clearing `by_doc_id` entry while keeping `by_path_hash`.
        {
            let _g = AuditStoreLockGuard::lock_default();
            let mut store = WatermarkStore::load();
            store.by_doc_id.remove(&log1.doc_id);
            let _ = store.save();
        }
        let v_path_full = verify_workbook_full(Some(&doc_path), &wb, None).unwrap();
        assert!(v_path_full.issues.iter().any(|i| i.kind == AuditIssueKind::ForkDetected));
        let v_path_clean = verify_after_clean_save(
            Some(&doc_path),
            &log_fork,
            sheetcore::audit::workbook_state_hash(&wb),
            None,
        );
        assert!(v_path_clean.issues.iter().any(|i| i.kind == AuditIssueKind::ForkDetected));
        drop(env);
    }
}
