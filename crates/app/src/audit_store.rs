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
const KEY_ENTROPY: &[u8] = b"CELLAN-AUDIT-DEVICE-KEY-V1";
const MAX_WATERMARK_DOCS: usize = 2000;
const MAX_TRUST_ENTRIES: usize = 1000;

fn audit_path(name: &str) -> PathBuf {
    crate::update::app_dir().join(name)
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
    let _guard = AUDIT_STORE_IO_LOCK.lock().unwrap_or_else(|e| e.into_inner());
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
        // 若密钥文件损坏或跨 Windows 账户迁移，备份旧文件并生成新密钥对
        let bak = path.with_extension("dpapi.bak");
        let _ = std::fs::rename(&path, &bak);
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

impl WatermarkStore {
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
        let _guard = AUDIT_STORE_IO_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        Self::load_arc_under_io_lock(path)
    }

    /// Callers must hold `AUDIT_STORE_IO_LOCK`.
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
        let mut guard = WATERMARK_STORE_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(WatermarkStoreCacheEntry {
            path: path.to_path_buf(),
            stamp,
            store: std::sync::Arc::clone(&store),
        });
        store
    }

    fn parse_from_disk(path: &Path) -> Self {
        #[cfg(test)]
        WATERMARK_DISK_PARSES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let Ok(raw) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
            return Self::default();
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
    let canon = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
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
    record_verified_watermark_at(&audit_path(WATERMARKS_FILE), path, log);
}

struct WatermarkJob {
    store_path: PathBuf,
    doc_path: PathBuf,
    log: std::sync::Arc<AuditLog>,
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
                            WatermarkWork::Record(job) => record_verified_watermark_at(
                                &job.store_path,
                                Some(&job.doc_path),
                                &job.log,
                            ),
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
    let job = WatermarkJob { store_path: audit_path(WATERMARKS_FILE), doc_path: path, log };
    let job = match watermark_worker() {
        Some(tx) => match tx.send(WatermarkWork::Record(job)) {
            Ok(()) => return,
            Err(std::sync::mpsc::SendError(WatermarkWork::Record(job))) => job,
            Err(_) => return,
        },
        None => job,
    };
    record_verified_watermark_at(&job.store_path, Some(&job.doc_path), &job.log);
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

fn record_verified_watermark_at(store_path: &Path, path: Option<&Path>, log: &AuditLog) {
    let path_hash = path.map(normalized_path_hash).unwrap_or_default();
    let _guard = AUDIT_STORE_IO_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut store = WatermarkStore::load_at(store_path);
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
        let path_ok = store.by_path_hash.get(&path_hash).is_none_or(|prev| {
            prev.doc_id != log.doc_id || seq >= prev.max_seq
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
        let Ok(raw) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
            return Self::default();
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
        let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(TrustStoreCacheEntry {
            path: path.to_path_buf(),
            stamp,
            checked_at: std::time::Instant::now(),
            store: std::sync::Arc::clone(&store),
        });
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
        let _guard = AUDIT_STORE_IO_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        Self::load_under_io_lock(&path)
    }

    fn load() -> Self {
        let path = audit_path(TRUST_FILE);
        (*Self::load_under_io_lock(&path)).clone()
    }

    fn save(&mut self) {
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
        let path = audit_path(TRUST_FILE);
        if let Ok(bytes) = serde_json::to_vec_pretty(&val) {
            let _ = write_atomic(&path, &bytes);
        }
        let stamp = trust_file_stamp(&path);
        let cache = TRUST_STORE_CACHE.get_or_init(|| std::sync::Mutex::new(None));
        let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(TrustStoreCacheEntry {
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
                    kind: AuditIssueKind::RollbackDetected,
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

    let _guard = AUDIT_STORE_IO_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut wm_store = WatermarkStore::load();

    // 1. 去中心化防回滚 / 分叉 / 策略降级水印核验
    let seq = log.head_seq();
    let head_hash = log.head_hash();
    let log_strict = log.is_strict_tamper_alert();
    let prev_strict = wm_store
        .by_doc_id
        .get(&log.doc_id)
        .is_some_and(|p| p.strict);
    let effective_strict = log_strict || prev_strict;
    if let Some(prev) = wm_store.by_doc_id.get(&log.doc_id) {
        if seq < prev.max_seq {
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
            verification.push_issue(AuditIssue {
                severity: AuditSeverity::Tampered,
                kind: AuditIssueKind::ForkDetected,
                seq: Some(seq),
                message: format!(
                    "检测到审计链分叉！同为第 #{} 版，当前提交哈希（{}…）与本机此前见证（{}…）不一致",
                    seq,
                    &head_hash[..head_hash.len().min(10)],
                    &prev.head_hash[..prev.head_hash.len().min(10)],
                ),
            });
        }
        if prev.strict && !log_strict {
            verification.strict_tamper_alert = true;
            verification.push_issue(AuditIssue {
                severity: AuditSeverity::Tampered,
                kind: AuditIssueKind::RollbackDetected,
                seq: Some(seq),
                message: "检测到严格防篡改策略被降级！本机曾见证此文档开启严格防篡改模式，但当前文件显示为普通审计模式".to_string(),
            });
        }
    }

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
        if let Some(ph) = path_hash {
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

    let _guard = AUDIT_STORE_IO_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut wm_store = WatermarkStore::load();

    let seq = log.head_seq();
    let head_hash = log.head_hash();
    let log_strict = log.is_strict_tamper_alert();
    let prev_strict = wm_store
        .by_doc_id
        .get(&log.doc_id)
        .is_some_and(|p| p.strict);
    let effective_strict = log_strict || prev_strict;
    if let Some(prev) = wm_store.by_doc_id.get(&log.doc_id) {
        if seq < prev.max_seq {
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
            verification.push_issue(AuditIssue {
                severity: AuditSeverity::Tampered,
                kind: AuditIssueKind::ForkDetected,
                seq: Some(seq),
                message: format!(
                    "检测到审计链分叉！同为第 #{} 版，当前提交哈希（{}…）与本机此前见证（{}…）不一致",
                    seq,
                    &head_hash[..head_hash.len().min(10)],
                    &prev.head_hash[..prev.head_hash.len().min(10)],
                ),
            });
        }
        if prev.strict && !log_strict {
            verification.strict_tamper_alert = true;
            verification.push_issue(AuditIssue {
                severity: AuditSeverity::Tampered,
                kind: AuditIssueKind::RollbackDetected,
                seq: Some(seq),
                message: "检测到严格防篡改策略被降级！本机曾见证此文档开启严格防篡改模式，但当前文件显示为普通审计模式".to_string(),
            });
        }
    }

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
        if let Some(ph) = path_hash {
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
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let seq = AUDIT_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = path.with_extension(format!("tmp-{}-{seq}", std::process::id()));
    std::fs::write(&tmp, bytes)?;
    if std::fs::rename(&tmp, path).is_err() {
        let replaced = {
            #[cfg(windows)]
            {
                use std::os::windows::ffi::OsStrExt;
                use windows_sys::Win32::Storage::FileSystem::{
                    MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
                };
                let src_w: Vec<u16> = tmp.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
                let dst_w: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
                unsafe {
                    MoveFileExW(
                        src_w.as_ptr(),
                        dst_w.as_ptr(),
                        MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
                    ) != 0
                }
            }
            #[cfg(not(windows))]
            {
                false
            }
        };
        if !replaced {
            std::fs::write(path, bytes)?;
            let _ = std::fs::remove_file(&tmp);
        }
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
        assert!(sv_strip.issues.iter().any(|i| i.kind == AuditIssueKind::RollbackDetected));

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
}
