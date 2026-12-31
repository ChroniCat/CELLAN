//! 后台自动恢复草稿（AutoRecover）：定期把未保存的工作簿（含新建未命名工作簿）
//! 异步写入独立恢复区 `%LOCALAPPDATA%\CELLAN\recovery\`，绝不覆盖原文件。
//! 正常保存或显式放弃更改后清理对应草稿；下次启动时自动发现崩溃残留草稿并提示恢复。

use sheetcore::Workbook;
use sheetcore::backup::recovery_wal::{
    self, DeltaOutcome, MAX_WAL_BYTES, MAX_WAL_FRAMES,
};
mod panel;
pub(crate) use panel::PendingRestore;
use sheetcore::crypto::OpenDenied;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex, mpsc};
use std::time::{SystemTime, UNIX_EPOCH};

/// Process-local index of `(recovery_dir, doc_uid)` pairs for which this process has
/// written, queued, or adopted a recovery draft. Lets `retire(None, uid)` skip 5
/// synchronous `std::fs::remove_file` syscalls on the UI thread on every clean save
/// when no recovery draft was ever written for `uid` (eliminating 5–13ms NTFS spikes
/// inside `poll_save` when healthy autosave keeps `recovery_worker == None`).
static ANY_WRITTEN_RECOVERY_DOC: AtomicBool = AtomicBool::new(false);
static WRITTEN_RECOVERY_DOCS: LazyLock<Mutex<HashSet<(PathBuf, u64)>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

/// Background-scanned file metadata for orphan recovery drafts, avoiding per-frame
/// UI-thread `metadata()` / `needs_password()` / `.meta` reads in Backup Center.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CachedDraftStats {
    pub(crate) size_bytes: u64,
    pub(crate) is_encrypted: bool,
}

const MAX_CACHED_DRAFT_STATS: usize = 512;

static DRAFT_STATS_CACHE: LazyLock<
    Mutex<HashMap<(PathBuf, String, u64, String), CachedDraftStats>>,
> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn draft_stats_key(dir: &Path, entry: &RecoveryEntry) -> (PathBuf, String, u64, String) {
    (
        dir.to_path_buf(),
        entry.token.clone(),
        entry.saved_unix_secs,
        entry.ext.clone(),
    )
}

pub(crate) fn cached_draft_stats(entry: &RecoveryEntry) -> Option<CachedDraftStats> {
    let dir = recovery_dir();
    DRAFT_STATS_CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&draft_stats_key(&dir, entry))
        .copied()
}

pub(crate) fn probe_and_cache_draft_stats(entry: &RecoveryEntry) -> CachedDraftStats {
    if let Some(hit) = cached_draft_stats(entry) {
        return hit;
    }
    let p = entry.snapshot_path();
    let size_bytes = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
    let is_encrypted = p.is_file()
        && sheetcore::crypto::needs_password(&p)
        && !draft_has_local_key(&p);
    let stats = CachedDraftStats {
        size_bytes,
        is_encrypted,
    };
    let dir = recovery_dir();
    let mut cache = DRAFT_STATS_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if cache.len() >= MAX_CACHED_DRAFT_STATS {
        cache.clear();
    }
    cache.insert(draft_stats_key(&dir, entry), stats);
    stats
}

fn invalidate_draft_stats_for_token(dir: &Path, token: &str) {
    DRAFT_STATS_CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|(d, t, _, _), _| d != dir || t != token);
}

pub(crate) fn invalidate_draft_stats_in_current_dir() {
    let dir = recovery_dir();
    DRAFT_STATS_CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|(d, _, _, _), _| d != &dir);
}

#[cfg(test)]
pub(crate) static RETIRE_DISK_REMOVALS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
#[cfg(test)]
pub(crate) static RECOVERY_FULL_SNAPSHOT_WRITES: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
#[cfg(test)]
pub(crate) static RECOVERY_WAL_FRAME_WRITES: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
#[cfg(test)]
thread_local! {
    static INJECT_NEXT_WAL_APPEND_PARTIAL_ERR: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

#[cfg(test)]
fn append_wal_frame_checked(wal: &Path, frame: &[u8], fresh: bool) -> std::io::Result<()> {
    use std::io::Write;
    if INJECT_NEXT_WAL_APPEND_PARTIAL_ERR.with(|f| f.replace(false)) {
        // Simulate the worst-case mid-write failure where partial corrupt bytes remain on disk.
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true);
        if fresh {
            opts.truncate(true);
        } else {
            opts.append(true);
        }
        if let Ok(mut file) = opts.open(wal) {
            let half = (frame.len() / 2).max(1);
            let _ = file.write_all(&frame[..half]);
        }
        return Err(std::io::Error::new(
            std::io::ErrorKind::WriteZero,
            "injected mid-write WAL append failure",
        ));
    }
    recovery_wal::append_wal_frame(wal, frame, fresh)
}

#[cfg(not(test))]
#[inline]
fn append_wal_frame_checked(wal: &Path, frame: &[u8], fresh: bool) -> std::io::Result<()> {
    recovery_wal::append_wal_frame(wal, frame, fresh)
}

fn note_written_recovery_doc(dir: PathBuf, pid: u32, doc_uid: u64) {
    if pid != std::process::id() {
        return;
    }
    WRITTEN_RECOVERY_DOCS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert((dir, doc_uid));
    ANY_WRITTEN_RECOVERY_DOC.store(true, Ordering::Release);
}

fn take_written_recovery_doc(dir: &Path, doc_uid: u64) -> bool {
    if !ANY_WRITTEN_RECOVERY_DOC.load(Ordering::Acquire) {
        return false;
    }
    WRITTEN_RECOVERY_DOCS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&(dir.to_path_buf(), doc_uid))
}

/// 恢复区里的一条可恢复工作簿元数据。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecoveryEntry {
    pub token: String,
    pub title: String,
    pub original_path: Option<String>,
    pub saved_unix_secs: u64,
    pub pid: u32,
    pub doc_uid: u64,
    /// 未命名工作簿的备份历史标识。旧草稿没有此字段，不能凭其进程内 UID 认领历史。
    pub backup_draft_id: Option<u128>,
    /// 快照文件扩展名（`xlsx` 或 `xlsm`，兼容旧版无此字段的 `.meta` 默认 `xlsx`）
    pub ext: String,
}

impl RecoveryEntry {
    pub fn snapshot_path(&self) -> PathBuf {
        let ext = if self.ext.is_empty() { "xlsx" } else { self.ext.as_str() };
        recovery_dir().join(format!("{}.{ext}", self.token))
    }

    pub fn meta_path(&self) -> PathBuf {
        recovery_dir().join(format!("{}.meta", self.token))
    }

    pub fn wal_path(&self) -> PathBuf {
        recovery_dir().join(format!("{}.wal", self.token))
    }

    fn encode_meta_with_epoch(&self, wal_epoch: u64) -> String {
        let orig = self.original_path.as_deref().unwrap_or("").replace('\n', " ");
        let title = self.title.replace('\n', " ");
        let ext = if self.ext.is_empty() { "xlsx" } else { self.ext.as_str() };
        let mut text = format!(
            "token={}\ntitle={}\noriginal_path={}\nsaved_unix_secs={}\npid={}\ndoc_uid={}\next={}\n",
            self.token, title, orig, self.saved_unix_secs, self.pid, self.doc_uid, ext
        );
        if wal_epoch != 0 {
            text.push_str(&format!("wal_epoch={wal_epoch}\n"));
        }
        if let Some(id) = self.backup_draft_id {
            text.push_str(&format!("backup_draft_id={id:032x}\n"));
        }
        text
    }

    fn decode_meta(text: &str) -> Option<Self> {
        let mut token = None;
        let mut title = String::new();
        let mut original_path = None;
        let mut saved_unix_secs = 0u64;
        let mut pid = 0u32;
        let mut doc_uid = 0u64;
        let mut backup_draft_id = None;
        let mut ext = String::from("xlsx");
        for line in text.lines() {
            let Some((k, v)) = line.split_once('=') else { continue };
            match k.trim() {
                "token" => token = Some(v.to_string()),
                "title" => title = v.to_string(),
                "original_path" => {
                    if !v.is_empty() {
                        original_path = Some(v.to_string());
                    }
                }
                "saved_unix_secs" => saved_unix_secs = v.trim().parse().unwrap_or(0),
                "pid" => pid = v.trim().parse().unwrap_or(0),
                "doc_uid" => doc_uid = v.trim().parse().unwrap_or(0),
                "backup_draft_id" if v.len() == 32 => backup_draft_id = u128::from_str_radix(v, 16).ok(),
                "ext" => {
                    let e = v.trim();
                    if !matches!(e, "xlsx" | "xlsm" | "xls") {
                        return None; // An absent extension is legacy. An unknown one is not.
                    }
                    ext = e.to_string();
                }
                _ => {}
            }
        }
        let token = token?;
        let legacy = format!("rec-{pid}-{doc_uid}");
        if token != legacy && token_generation(&token, pid, doc_uid).is_none() {
            return None;
        }
        Some(Self {
            token,
            title,
            original_path,
            saved_unix_secs,
            pid,
            doc_uid,
            backup_draft_id,
            ext,
        })
    }
}

pub fn recovery_dir() -> PathBuf {
    crate::debug_flags::app_dir().join("recovery")
}

pub fn make_token(pid: u32, doc_uid: u64) -> String {
    if pid != std::process::id() {
        return format!("rec-{pid}-{doc_uid}");
    }
    static GENERATION: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let generation = GENERATION.get_or_init(current_generation);
    format!("rec-{pid}-{doc_uid}-{generation:016x}")
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn token_generation(token: &str, pid: u32, uid: u64) -> Option<u64> {
    let suffix = token.strip_prefix(&format!("rec-{pid}-{uid}-"))?;
    (suffix.len() == 16 && suffix.bytes().all(|v| v.is_ascii_hexdigit()))
        .then(|| u64::from_str_radix(suffix, 16).ok()).flatten()
}

#[cfg(windows)]
fn creation_time(handle: windows_sys::Win32::Foundation::HANDLE) -> Option<u64> {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::GetProcessTimes;
    let mut times = [FILETIME::default(); 4];
    let [created, exited, kernel, user] = &mut times;
    let ok = unsafe { GetProcessTimes(handle, created, exited, kernel, user) };
    (ok != 0).then(|| u64::from(created.dwHighDateTime) << 32 | u64::from(created.dwLowDateTime))
}

fn current_generation() -> u64 {
    #[cfg(windows)]
    if let Some(time) = creation_time(unsafe {
        windows_sys::Win32::System::Threading::GetCurrentProcess()
    }) {
        return time;
    }
    // Fallback cannot collide with a stale draft from an earlier process.
    getrandom::u64().unwrap_or_else(|_| {
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos() as u64
    })
}

fn draft_owner_alive(entry: &RecoveryEntry) -> std::io::Result<bool> {
    let pid = entry.pid;
    if pid == 0 {
        return Ok(false);
    }
    if pid == std::process::id() {
        return Ok(entry.token == make_token(pid, entry.doc_uid));
    }
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
        use windows_sys::Win32::System::Threading::{
            GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            let err = std::io::Error::last_os_error();
            // Non-zero PID + invalid parameter means the process is gone. A denied
            // query or a transient failure does not allow replacing its snapshot.
            return if err.raw_os_error() == Some(87) {
                Ok(false)
            } else {
                Err(err)
            };
        }
        let mut code = 0;
        if GetExitCodeProcess(handle, &mut code) == 0 {
            let err = std::io::Error::last_os_error();
            CloseHandle(handle);
            return Err(err);
        }
        let created = creation_time(handle);
        CloseHandle(handle);
        if code != STILL_ACTIVE as u32 {
            return Ok(false);
        }
        let Some(created) = created else { return Ok(true) };
        if let Some(generation) = token_generation(&entry.token, pid, entry.doc_uid) {
            return Ok(generation == created);
        }
        // Legacy staging names do not carry a snapshot timestamp.
        const EPOCH: u64 = 116_444_736_000_000_000;
        Ok(entry.saved_unix_secs == 0 || created.saturating_sub(EPOCH) / 10_000_000 <= entry.saved_unix_secs)
    }
    #[cfg(not(windows))]
    Ok(false)
}

fn regular_file_present(path: &Path) -> std::io::Result<bool> {
    use std::io::ErrorKind;
    match std::fs::metadata(path) {
        Ok(meta) if meta.is_file() => Ok(true),
        Ok(_) => Err(ErrorKind::InvalidData.into()),
        #[cfg(windows)]
        Err(e) if e.raw_os_error() == Some(2) => Ok(false),
        #[cfg(not(windows))]
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

const MAX_CACHED_BASELINES: usize = 8;

#[cfg(test)]
fn read_meta_wal_epoch(meta_path: &Path) -> Option<u64> {
    checked_wal_epoch(&std::fs::read_to_string(meta_path).ok()?)
        .ok()
        .flatten()
}

fn checked_wal_epoch(text: &str) -> anyhow::Result<Option<u64>> {
    let mut epoch = None;
    for line in text.lines() {
        let (key, raw) = line.split_once('=').unwrap_or((line, ""));
        if key.trim() == "wal_epoch" {
            let value = raw.trim().parse::<u64>()?;
            anyhow::ensure!(value != 0 && epoch.is_none(), "恢复索引中的增量代次无效或重复");
            epoch = Some(value);
        }
    }
    Ok(epoch) // Only a successfully read index without the field is legacy.
}

const DRAFT_KEY_ENTROPY: &[u8] = b"CELLAN-RECOVERY-DRAFT-KEY-V1";

/// 草稿元数据里登记的本机密钥（DPAPI 密文的十六进制）。有这一项的草稿恢复时不用问密码。
fn read_draft_key_field(meta_path: &Path) -> Option<String> {
    draft_key_field(&std::fs::read_to_string(meta_path).ok()?)
}

fn draft_key_field(text: &str) -> Option<String> {
    text.lines()
        .rev()
        .find_map(|line| line.strip_prefix("draft_key="))
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

fn open_draft_key(field: &str) -> anyhow::Result<String> {
    let plain = sheetcore::audit::dpapi_unprotect(&hex::decode(field)?, DRAFT_KEY_ENTROPY)
        .map_err(|_| anyhow::anyhow!("此恢复草稿由另一个 Windows 用户加密，当前用户无法打开"))?;
    Ok(String::from_utf8(plain)?)
}

/// 该草稿用本机密钥加密，恢复时无需用户输入密码。
pub(crate) fn draft_has_local_key(snapshot: &Path) -> bool {
    read_draft_key_field(&snapshot.with_extension("meta")).is_some()
}

/// 主持人原文件有打开密码而本机不知道：草稿改用随机密钥加密，密钥交给 DPAPI 保管，
/// 既不留明文，断线或接管后崩溃也还能恢复。返回要写进元数据的密钥字段。
fn seal_draft_with_local_key(
    entry: &RecoveryEntry,
    wb: Workbook,
) -> anyhow::Result<(Workbook, Option<String>)> {
    if !wb.lacks_local_open_password() {
        return Ok((wb, None));
    }
    let meta = entry.meta_path();
    let existing = read_draft_key_field(&meta)
        .and_then(|field| open_draft_key(&field).ok().map(|key| (key, field)));
    let (key, field) = match existing {
        Some(pair) => pair,
        None => {
            let mut raw = [0u8; 32];
            getrandom::fill(&mut raw).map_err(|e| anyhow::anyhow!("{e}"))?;
            let key = hex::encode(raw);
            let field =
                hex::encode(sheetcore::audit::dpapi_protect(key.as_bytes(), DRAFT_KEY_ENTROPY)?);
            // 密钥先落盘再换草稿。反过来的话，两步之间崩溃会留下打不开的草稿。
            let mut text = std::fs::read_to_string(&meta)
                .unwrap_or_else(|_| entry.encode_meta_with_epoch(0));
            text.push_str(&format!("draft_key={field}\n"));
            write_metadata_text(&meta, &text)?;
            (key, field)
        }
    };
    let encryption = Some(sheetcore::crypto::EncryptionSettings::new(key));
    let mut sealed = wb;
    sealed.encryption = encryption;
    Ok((sealed, Some(field)))
}

fn latest_valid_wal_timestamp(entry: &RecoveryEntry, expected_epoch: Option<u64>) -> Option<u64> {
    recovery_wal::latest_valid_wal_timestamp(
        &entry.snapshot_path(),
        &entry.wal_path(),
        expected_epoch,
    )
}

// The background reader and the handoff must agree on the same index. The
// displayed timestamp may have been advanced by valid WAL frames during scan.
struct ObservedIndex {
    text: String,
    epoch: Option<u64>,
    has_wal: bool,
    indexed: RecoveryEntry,
}

impl ObservedIndex {
    fn read(snapshot: &Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(snapshot.with_extension("meta"))
            .map_err(|e| anyhow::anyhow!("无法读取恢复索引，请稍后重试：{e}"))?;
        let epoch = checked_wal_epoch(&text)?;
        let entry = RecoveryEntry::decode_meta(&text)
            .filter(|e| e.snapshot_path() == snapshot)
            .ok_or_else(|| anyhow::anyhow!("恢复索引与草稿不匹配"))?;
        let has_wal = regular_file_present(&entry.wal_path())?;
        anyhow::ensure!(
            !has_wal || epoch.is_some(),
            "恢复索引缺少增量代次，已保留原草稿，请重试"
        );
        Ok(Self {
            text,
            epoch,
            has_wal,
            indexed: entry,
        })
    }

    fn for_entry(entry: &RecoveryEntry) -> anyhow::Result<Self> {
        let index = Self::read(&entry.snapshot_path())?;
        // read() already matched token and extension via snapshot_path.
        anyhow::ensure!(
            index.indexed.pid == entry.pid && index.indexed.doc_uid == entry.doc_uid,
            "恢复索引与会话不匹配"
        );
        Ok(index)
    }

    fn verify(&self, snapshot: &Path) -> anyhow::Result<()> {
        anyhow::ensure!(
            std::fs::read_to_string(snapshot.with_extension("meta"))? == self.text
                && regular_file_present(&snapshot.with_extension("wal"))? == self.has_wal,
            "恢复草稿已变化，请刷新后重试"
        );
        Ok(())
    }
}

pub(crate) enum LoadRecoveryOutcome {
    Password(String),
    Ready(Workbook),
}

/// Test callers also load plain standalone snapshots with no index and no WAL.
#[cfg(test)]
pub(crate) fn load_recovery_workbook(
    entry: &RecoveryEntry,
    password: Option<&str>,
) -> anyhow::Result<LoadRecoveryOutcome> {
    let index = if regular_file_present(&entry.meta_path())? || regular_file_present(&entry.wal_path())? {
        Some(ObservedIndex::for_entry(entry)?)
    } else {
        None
    };
    load_with_index(entry, password, index.as_ref())
}

fn load_with_index(
    entry: &RecoveryEntry,
    password: Option<&str>,
    index: Option<&ObservedIndex>,
) -> anyhow::Result<LoadRecoveryOutcome> {
    let path = entry.snapshot_path();
    // 加密草稿没有增量日志。用默认密码加密的不用问密码，但同样是密文。
    let encrypted = sheetcore::crypto::is_encrypted(&path);
    let needs_password = sheetcore::crypto::needs_password(&path);
    let local = needs_password
        .then(|| index.and_then(|seen| draft_key_field(&seen.text)))
        .flatten()
        .map(|field| open_draft_key(&field))
        .transpose()?
        .map(|key| sheetcore::xlsx::load_with_password_diag(&path, &key));
    let local = match local {
        // 用户后来给副本设了自己的密码，元数据还没来得及更新：照常询问密码。
        Some(Err(e)) if OpenDenied::of(&e) == Some(OpenDenied::WrongPassword) => None,
        Some(opened) => {
            let (mut wb, diag) = opened?;
            // 临时密钥不是用户设的密码。另存时仍要问副本是否加密，因此恢复成原来的状态。
            wb.encryption = None;
            wb.host_has_open_password = true;
            Some((wb, diag))
        }
        None => None,
    };
    let (loaded, diag) = if let Some(opened) = local {
        opened
    } else if needs_password {
        let Some(pw) = password.filter(|p| !p.is_empty()) else {
            return Ok(LoadRecoveryOutcome::Password(String::new()));
        };
        match sheetcore::xlsx::load_with_password_diag(&path, pw) {
            Ok(pair) => pair,
            Err(e) if OpenDenied::of(&e) == Some(OpenDenied::WrongPassword) => {
                return Ok(LoadRecoveryOutcome::Password(format!("{e:#}")));
            }
            Err(e) => return Err(e),
        }
    } else {
        sheetcore::xlsx::load_diag(&path)?
    };
    anyhow::ensure!(
        !loaded.load_incomplete
            || sheetcore::xlsx::can_save_compat_diagnostics(&loaded, &diag),
        "恢复副本未能完整读取，已保留原草稿"
    );
    let wb = if !encrypted {
        let expected_epoch = index.and_then(|seen| seen.epoch);
        anyhow::ensure!(index.is_some() || !regular_file_present(&entry.wal_path())?, "恢复索引缺失");
        let (replayed, _applied) = recovery_wal::replay_wal_onto_workbook(
            &path,
            &entry.wal_path(),
            expected_epoch,
            loaded,
        )?;
        replayed
    } else {
        loaded
    };
    if let Some(seen) = index {
        seen.verify(&path)?;
    }
    Ok(LoadRecoveryOutcome::Ready(wb))
}

/// If a crash draft snapshot has an accompanying valid `.wal` delta journal, materialize
/// the merged workbook to `dest` (creating a new file without overwriting) and return `Ok(true)`.
/// Returns `Ok(false)` when no `.wal` exists (or encrypted), letting the caller copy the raw file.
pub(crate) fn export_crash_draft_if_wal(
    source_snapshot: &Path,
    dest: &Path,
) -> Result<bool, String> {
    if draft_has_local_key(source_snapshot) && sheetcore::crypto::needs_password(source_snapshot) {
        return Err(
            "此草稿来自设有打开密码的协作文件，只能在本机打开。请先恢复草稿，再使用「另存为」保存副本".into(),
        );
    }
    let wal_path = source_snapshot.with_extension("wal");
    if !regular_file_present(&wal_path).map_err(|e| format!("无法确认恢复日志：{e}"))?
        || sheetcore::crypto::is_encrypted(source_snapshot)
    {
        return Ok(false);
    }
    let index = ObservedIndex::read(source_snapshot).map_err(|e| format!("读取恢复索引失败：{e:#}"))?;
    if !index.has_wal {
        return Err("恢复日志已变化，请刷新后重试".into());
    }
    let expected_epoch = index.epoch;
    let (loaded, diag) = sheetcore::xlsx::load_diag(source_snapshot)
        .map_err(|e| format!("读取恢复草稿基准失败：{e:#}"))?;
    if loaded.load_incomplete && !sheetcore::xlsx::can_save_compat_diagnostics(&loaded, &diag) {
        return Err("恢复草稿未能完整读取，无法导出".into());
    }
    let (mut wb, applied) = recovery_wal::replay_wal_onto_workbook(
        source_snapshot,
        &wal_path,
        expected_epoch,
        loaded,
    )
    .map_err(|e| format!("重放恢复增量日志失败：{e:#}"))?;
    index.verify(source_snapshot).map_err(|e| format!("核对恢复索引失败：{e:#}"))?;
    if applied == 0 {
        return Ok(false);
    }
    if !dest.extension().is_some_and(|e| e.eq_ignore_ascii_case("xls"))
        && (wb.biff8_source.is_some() || sheetcore::xlsx::has_biff8_only_vba(&wb))
    {
        let (sanitized, _, _) = sheetcore::backup::vault::prepare_biff8_emergency_ooxml_fallback(wb);
        wb = sanitized;
    }
    let target = sheetcore::xlsx::SaveTarget::new_file(dest)
        .map_err(|e| format!("无法创建导出文件（目标可能已存在）：{e:#}"))?;
    let (_receipt, _wb) = sheetcore::xlsx::save_autosave_snapshot_to_target(&target, wb)
        .map_err(|e| format!("导出恢复副本失败：{e:#}"))?;
    Ok(true)
}

struct DraftJournalState {
    baseline: Workbook,
    base_sha256: [u8; 32],
    wal_epoch: u64,
    wal_frames: u32,
    wal_bytes: u64,
    ext: String,
    title: String,
    original_path: Option<String>,
    last_used_seq: u64,
}

fn resolve_entry_provenance(entry: &RecoveryEntry, explicit_title: bool) -> RecoveryEntry {
    let mut entry = entry.clone();
    if entry.original_path.is_none()
        && let Ok(text) = std::fs::read_to_string(entry.meta_path())
        && let Some(previous) = RecoveryEntry::decode_meta(&text)
        && previous.token == entry.token
    {
        // A restored workbook deliberately has no writable path. Keep the
        // provenance and macro extension through every subsequent checkpoint.
        entry.original_path = previous.original_path;
        entry.backup_draft_id = entry.backup_draft_id.or(previous.backup_draft_id);
        if !explicit_title {
            entry.title = previous.title;
        }
        if matches!(previous.ext.as_str(), "xlsm" | "xls") {
            entry.ext = previous.ext;
        }
    }
    entry
}

fn cleanup_other_recovery_exts(dir: &Path, token: &str, active_ext: &str) {
    for ext in ["xlsx", "xlsm", "xls"] {
        if ext != active_ext {
            let _ = std::fs::remove_file(dir.join(format!("{token}.{ext}")));
        }
    }
}

/// 同步写入一份恢复草稿（供单测调用；后台线程使用 `write_recovery_checkpoint_owned`）。
#[cfg(test)]
pub fn write_recovery_snapshot(entry: &RecoveryEntry, wb: &Workbook) -> anyhow::Result<()> {
    let dir = recovery_dir();
    note_written_recovery_doc(dir.clone(), entry.pid, entry.doc_uid);
    sheetcore::backup::timeline::protect_directory(&dir)?;
    let mut entry = resolve_entry_provenance(entry, false);
    if entry.ext != "xls" && wb.biff8_source.is_some() {
        entry.ext = "xls".into();
    }
    let (sealed, draft_key) = seal_draft_with_local_key(&entry, wb.clone())?;
    let wb = &sealed;
    let write_for = |e: &RecoveryEntry, book: &Workbook| -> anyhow::Result<()> {
        let snap = e.snapshot_path();
        if book.document_signature_source.is_some() || snap.is_file() {
            let nonce = getrandom::u64().map_err(|err| anyhow::anyhow!("{err}"))?;
            let draft = dir.join(format!("{}.draft-{nonce:016x}.{}", e.token, e.ext));
            sheetcore::xlsx::save_internal_snapshot(&draft, book)?;
            if let Err(error) = sheetcore::atomic_file::replace(&draft, &snap) {
                let _ = std::fs::remove_file(draft);
                return Err(error.into());
            }
        } else {
            sheetcore::xlsx::save_internal_snapshot(&snap, book)?;
        }
        Ok(())
    };
    let try_xls_safe = entry.ext == "xls"
        && (wb.biff8_source.is_some()
            || (sheetcore::xls_write::native_lossy_features(wb).is_empty()
                && !sheetcore::xls_write::has_modern_protection_for_xls(wb)));
    if try_xls_safe {
        if write_for(&entry, wb).is_err() {
            let (fb_wb, fb_ext, _) =
                sheetcore::backup::vault::prepare_biff8_emergency_ooxml_fallback(wb.clone());
            entry.ext = fb_ext.into();
            write_for(&entry, &fb_wb)?;
        }
    } else if entry.ext == "xls" || sheetcore::xlsx::has_biff8_only_vba(wb) {
        let (fb_wb, fb_ext, _) =
            sheetcore::backup::vault::prepare_biff8_emergency_ooxml_fallback(wb.clone());
        entry.ext = fb_ext.into();
        write_for(&entry, &fb_wb)?;
    } else {
        write_for(&entry, wb)?;
    }
    publish_metadata_with_epoch(&entry, 0, draft_key.as_deref())?;
    let _ = std::fs::remove_file(entry.wal_path());
    cleanup_other_recovery_exts(&dir, &entry.token, &entry.ext);
    Ok(())
}

#[cfg(test)]
fn write_recovery_checkpoint_owned(
    entry: &RecoveryEntry,
    wb: Workbook,
    journals: &mut HashMap<String, DraftJournalState>,
    seq_counter: &mut u64,
) -> anyhow::Result<()> {
    write_named_checkpoint(entry, wb, journals, seq_counter, false)
}

/// 后台自动恢复线程专用增量写盘入口：
/// - 首次落盘或结构/样式表/加密/签名/WAL 超限时，使用低核预算 `save_autosave_snapshot_to_target`
///   写出完整基准 `.xlsx`/`.xlsm`，并绑定 `(base_sha256, wal_epoch)`；
/// - 后续仅改动单元格值/公式/已有样式的周期，基于 CoW `Sheet` 快照 O(变更页) 增量差分，
///   仅向 `<token>.wal` 追加一条带 SHA-256 校验和的紧凑帧并单次 `sync_all()`，免除全量重建 ZIP 与双 `sync_all()`。
fn write_named_checkpoint(
    entry: &RecoveryEntry,
    wb: Workbook,
    journals: &mut HashMap<String, DraftJournalState>,
    seq_counter: &mut u64,
    explicit_title: bool,
) -> anyhow::Result<()> {
    let dir = recovery_dir();
    sheetcore::backup::timeline::protect_directory(&dir)?;
    let mut entry = resolve_entry_provenance(entry, explicit_title);
    if entry.ext != "xls" && wb.biff8_source.is_some() {
        entry.ext = "xls".into();
    }
    let wal = entry.wal_path();
    #[cfg(test)]
    let max_frame_bytes = wal_boundary_tests::frame_budget();
    #[cfg(not(test))]
    let max_frame_bytes = MAX_WAL_BYTES;
    let (wb, draft_key) = seal_draft_with_local_key(&entry, wb)?;
    if draft_key.is_some() {
        journals.remove(&entry.token);
    }

    // Fast path: incremental checksummed WAL append when an eligible base snapshot is active.
    if let Some(state) = journals.get_mut(&entry.token)
        && dir.join(format!("{}.{}", entry.token, state.ext)).is_file()
        && (state.wal_frames == 0 || wal.is_file())
        && (state.ext == entry.ext || (entry.ext == "xls" && state.ext == "xlsx"))
        && state.title == entry.title
        && state.original_path == entry.original_path
        && state.wal_frames < MAX_WAL_FRAMES
        && state.wal_bytes < max_frame_bytes
    {
        match recovery_wal::compute_wal_delta(&state.baseline, &wb) {
            DeltaOutcome::NoChange => {
                *seq_counter = seq_counter.wrapping_add(1);
                state.last_used_seq = *seq_counter;
                return Ok(());
            }
            DeltaOutcome::Delta(ops) => {
                if let Some(frame) = recovery_wal::encode_wal_frame_bounded(
                    state.wal_epoch,
                    entry.saved_unix_secs,
                    state.base_sha256,
                    &ops,
                    max_frame_bytes - state.wal_bytes,
                )
                {
                    let fresh = state.wal_frames == 0;
                    match append_wal_frame_checked(&wal, &frame, fresh) {
                        Ok(()) => {
                            #[cfg(test)]
                            RECOVERY_WAL_FRAME_WRITES.fetch_add(1, Ordering::Relaxed);
                            *seq_counter = seq_counter.wrapping_add(1);
                            state.baseline = wb;
                            state.wal_frames += 1;
                            state.wal_bytes = state.wal_bytes.saturating_add(frame.len() as u64);
                            state.last_used_seq = *seq_counter;
                            return Ok(());
                        }
                        Err(err) => {
                            // Replay stops at a torn frame. Keep the durable prefix, but never
                            // append behind that tail. The next tick must compact instead.
                            journals.remove(&entry.token);
                            return Err(err.into());
                        }
                    }
                }
            }
            DeltaOutcome::FullSnapshot => {}
        }
    }

    // Full base snapshot / compaction path.
    let prior_state = journals.remove(&entry.token);
    let old_base_sha256 = prior_state.as_ref().map(|s| s.base_sha256);
    // Until the new index is durable, the last good WAL still needs its original base.
    let old = WalBase::protect(&entry)?;
    let prior_epoch = match old.as_ref().map(|pin| pin.epoch)
        .or_else(|| prior_state.as_ref().map(|state| state.wal_epoch))
    {
        Some(value) => Some(value),
        None if regular_file_present(&entry.meta_path())? => {
            let text = std::fs::read_to_string(entry.meta_path())?;
            anyhow::ensure!(
                RecoveryEntry::decode_meta(&text).is_some_and(|e| e.token == entry.token),
                "自动恢复索引与草稿不匹配"
            );
            checked_wal_epoch(&text)?
        }
        None => {
            anyhow::ensure!(
                !regular_file_present(&entry.snapshot_path())?,
                "已有自动恢复副本缺少索引，已保留原稿，请重试"
            );
            None
        }
    };
    // 首次快照前先取得索引暂存文件。若索引目录暂时不可写，不能留下
    // 一份没有来源索引的基准，导致下次写入被上面的孤立草稿保护规则拒绝。
    let initial_index = if prior_epoch.is_none() {
        Some(std::fs::File::create(entry.meta_path().with_extension("meta.tmp"))?)
    } else {
        None
    };
    let next_epoch = prior_epoch.unwrap_or(0).wrapping_add(1).max(1);
    drop(prior_state);
    let cacheable = wb.encryption.is_none()
        && wb.source_encryption.is_none()
        && !wb.host_has_open_password
        && wb.document_signature_source.is_none();
    let write_base_recoverable = |e: &RecoveryEntry,
                                  book: Workbook|
     -> std::result::Result<Workbook, (anyhow::Error, Workbook)> {
        let target_snap = e.snapshot_path();
        if book.document_signature_source.is_some() || target_snap.is_file() {
            let nonce = match getrandom::u64() {
                Ok(n) => n,
                Err(err) => return Err((anyhow::anyhow!("{err}"), book)),
            };
            let draft = dir.join(format!("{}.draft-{nonce:016x}.{}", e.token, e.ext));
            let target = match sheetcore::xlsx::SaveTarget::for_workbook(&book, &draft) {
                Ok(t) => t,
                Err(err) => return Err((err, book)),
            };
            let (_receipt, saved_wb) =
                sheetcore::xlsx::save_autosave_snapshot_to_target_recoverable(&target, book)?;
            if let Err(error) = sheetcore::atomic_file::replace(&draft, &target_snap) {
                let _ = std::fs::remove_file(draft);
                return Err((error.into(), saved_wb));
            }
            Ok(saved_wb)
        } else {
            let target = match sheetcore::xlsx::SaveTarget::for_workbook(&book, &target_snap) {
                Ok(t) => t,
                Err(err) => return Err((err, book)),
            };
            let (_receipt, saved_wb) =
                sheetcore::xlsx::save_autosave_snapshot_to_target_recoverable(&target, book)?;
            Ok(saved_wb)
        }
    };
    let write_fallback_aligned = |e: &mut RecoveryEntry, book: Workbook| -> anyhow::Result<Workbook> {
        let orig_has_vba = book.has_vba;
        let orig_load_incomplete = book.load_incomplete;
        let orig_biff8_row_ops = book.biff8_row_ops.clone();
        let (fb_wb, fb_ext, _) =
            sheetcore::backup::vault::prepare_biff8_emergency_ooxml_fallback(book);
        e.ext = fb_ext.into();
        let mut saved_wb = write_base_recoverable(e, fb_wb).map_err(|(err, _)| err)?;
        // Align baseline markers with the live workbook so subsequent cell/style ticks
        // take the incremental WAL fast path onto `<token>.xlsx` instead of rewriting full
        // snapshots every tick.
        saved_wb.has_vba = orig_has_vba;
        saved_wb.load_incomplete = orig_load_incomplete;
        saved_wb.biff8_row_ops = orig_biff8_row_ops;
        Ok(saved_wb)
    };
    let try_xls_safe = entry.ext == "xls"
        && (wb.biff8_source.is_some()
            || (sheetcore::xls_write::native_lossy_features(&wb).is_empty()
                && !sheetcore::xls_write::has_modern_protection_for_xls(&wb)));
    let returned_wb = if try_xls_safe {
        match write_base_recoverable(&entry, wb) {
            Ok(saved_wb) => saved_wb,
            Err((_, wb_back)) => write_fallback_aligned(&mut entry, wb_back)?,
        }
    } else if entry.ext == "xls" || sheetcore::xlsx::has_biff8_only_vba(&wb) {
        write_fallback_aligned(&mut entry, wb)?
    } else {
        write_base_recoverable(&entry, wb).map_err(|(err, _)| err)?
    };
    let snap = entry.snapshot_path();
    #[cfg(test)]
    RECOVERY_FULL_SNAPSHOT_WRITES.fetch_add(1, Ordering::Relaxed);

    let new_base_sha256 = if cacheable || old_base_sha256.is_some() {
        Some(recovery_wal::sha256_file(&snap)?)
    } else {
        None
    };

    // Crash-atomic compaction ordering:
    // Publish the updated `.meta` (new `ext` + strictly bumped `wal_epoch`) BEFORE removing
    // stale `.wal` or previous-extension snapshot files so a crash at any point either recovers
    // the full prior snapshot+WAL or the full new snapshot (never a dangling `.meta`).
    if let Some(index) = initial_index {
        finish_metadata_write(
            &entry.meta_path(),
            index,
            &metadata_text(&entry, next_epoch, draft_key.as_deref()),
        )?;
    } else {
        publish_metadata_with_epoch(&entry, next_epoch, draft_key.as_deref())?;
    }
    if let Some(old) = old {
        old.commit();
    }
    let _ = std::fs::remove_file(&wal);
    cleanup_other_recovery_exts(&dir, &entry.token, &entry.ext);

    if cacheable && let Some(base_sha256) = new_base_sha256 {
        *seq_counter = seq_counter.wrapping_add(1);
        journals.insert(
            entry.token.clone(),
            DraftJournalState {
                baseline: returned_wb,
                base_sha256,
                wal_epoch: next_epoch,
                wal_frames: 0,
                wal_bytes: 0,
                ext: entry.ext,
                title: entry.title,
                original_path: entry.original_path,
                last_used_seq: *seq_counter,
            },
        );
        if journals.len() > MAX_CACHED_BASELINES
            && let Some(oldest_key) = journals
                .iter()
                .min_by_key(|(_, st)| st.last_used_seq)
                .map(|(k, _)| k.clone())
        {
            journals.remove(&oldest_key);
        }
    }
    Ok(())
}

/// A full checkpoint can replace the base before publishing its new epoch.
/// Pin the old file (normally one hard link) while it still backs a WAL.
struct WalBase {
    snapshot: PathBuf,
    saved: PathBuf,
    epoch: u64,
    committed: bool,
}

impl WalBase {
    fn path(snapshot: &Path, epoch: u64) -> PathBuf {
        snapshot.with_extension(format!("wal-base-{epoch:016x}"))
    }

    fn protect(entry: &RecoveryEntry) -> anyhow::Result<Option<Self>> {
        if !regular_file_present(&entry.wal_path())? {
            return Ok(None);
        }
        let text = std::fs::read_to_string(entry.meta_path())?;
        let epoch = checked_wal_epoch(&text)?
            .ok_or_else(|| anyhow::anyhow!("已有恢复增量缺少对应代次，已保留原稿，请重试"))?;
        let previous = RecoveryEntry::decode_meta(&text)
            .filter(|e| e.token == entry.token)
            .ok_or_else(|| anyhow::anyhow!("自动恢复索引与草稿不匹配"))?;
        let snapshot = previous.snapshot_path();
        let saved = Self::path(&snapshot, epoch);
        if saved.try_exists()? {
            anyhow::ensure!(std::fs::symlink_metadata(&saved)?.is_file(), "恢复基准副本无效");
        } else {
            // Do not expose a partially copied fallback on volumes without hard links.
            let nonce = getrandom::u64().map_err(|e| anyhow::anyhow!("{e}"))?;
            let tmp = snapshot.with_extension(format!("draft-{nonce:016x}.wal-base"));
            link_or_copy_exclusive(&snapshot, &tmp)?;
            if let Err(err) = sheetcore::atomic_file::replace(&tmp, &saved) {
                let _ = std::fs::remove_file(tmp);
                return Err(err.into());
            }
        }
        Ok(Some(Self { snapshot, saved, epoch, committed: false }))
    }

    fn commit(mut self) {
        self.committed = true;
        let _ = std::fs::remove_file(&self.saved);
    }
}

impl Drop for WalBase {
    fn drop(&mut self) {
        if !self.committed {
            // On failure leave the pinned file for the next orphan scan.
            let _ = sheetcore::atomic_file::replace(&self.saved, &self.snapshot);
        }
    }
}

fn publish_metadata_with_epoch(
    entry: &RecoveryEntry,
    wal_epoch: u64,
    draft_key: Option<&str>,
) -> anyhow::Result<()> {
    invalidate_draft_stats_for_token(&recovery_dir(), &entry.token);
    write_metadata_text(&entry.meta_path(), &metadata_text(entry, wal_epoch, draft_key))
}

fn metadata_text(entry: &RecoveryEntry, epoch: u64, draft_key: Option<&str>) -> String {
    let mut text = entry.encode_meta_with_epoch(epoch);
    if let Some(field) = draft_key {
        text.push_str(&format!("draft_key={field}\n"));
    }
    text
}

fn write_metadata_text(path: &Path, text: &str) -> anyhow::Result<()> {
    let file = std::fs::File::create(path.with_extension("meta.tmp"))?;
    finish_metadata_write(path, file, text)
}

fn finish_metadata_write(path: &Path, mut file: std::fs::File, text: &str) -> anyhow::Result<()> {
    use std::io::Write;
    let tmp = path.with_extension("meta.tmp");
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    drop(file);
    sheetcore::atomic_file::replace(&tmp, path)?;
    Ok(())
}

/// Publish an indexed draft owned by the new session before consuming the old
/// one. A second crash can occur at any point; at least one index stays valid.
#[cfg(test)]
pub fn adopt_draft(source: &RecoveryEntry, pid: u32, doc_uid: u64) -> anyhow::Result<()> {
    publish_successor(source, pid, doc_uid)?;
    remove_entry(source);
    Ok(())
}

fn link_or_copy_exclusive(from: &Path, to: &Path) -> anyhow::Result<()> {
    // A private local volume normally supports hard links. Copy to an
    // exclusively-created file on volumes where hard links are unavailable.
    if let Err(error) = std::fs::hard_link(from, to) {
        if error.kind() == std::io::ErrorKind::AlreadyExists {
            return Err(error.into());
        }
        let mut output = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(to)?;
        let copied = std::fs::File::open(from)
            .and_then(|mut input| std::io::copy(&mut input, &mut output))
            .and_then(|_| output.sync_all());
        drop(output);
        if let Err(error) = copied {
            let _ = std::fs::remove_file(to);
            return Err(error.into());
        }
    }
    Ok(())
}

#[cfg(test)]
fn publish_successor(source: &RecoveryEntry, pid: u32, doc_uid: u64) -> anyhow::Result<()> {
    let seen = ObservedIndex::for_entry(source)?;
    publish_observed(source, &seen, pid, doc_uid)
}

fn publish_observed(
    source: &RecoveryEntry,
    seen: &ObservedIndex,
    pid: u32,
    doc_uid: u64,
) -> anyhow::Result<()> {
    let dir = recovery_dir();
    sheetcore::backup::timeline::protect_directory(&dir)?;
    // Keep one provenance and one generation from the same read. The list may
    // display a later timestamp from its WAL, but not a different source.
    let mut original = seen.indexed.clone();
    original.saved_unix_secs = source.saved_unix_secs;
    anyhow::ensure!(&original == source, "恢复索引已变化，已保留原草稿，请刷新后重试");
    let adopted = RecoveryEntry {
        token: make_token(pid, doc_uid), pid, doc_uid, ..original
    };
    anyhow::ensure!(source.token != adopted.token, "恢复草稿标识冲突");
    let from = source.snapshot_path();
    let to = adopted.snapshot_path();
    let from_wal = source.wal_path();
    let to_wal = adopted.wal_path();
    let index_target = sheetcore::xlsx::SaveTarget::new_file(&adopted.meta_path())?;
    for ext in ["xlsx", "xlsm", "xls", "wal"] {
        anyhow::ensure!(!regular_file_present(&to.with_extension(ext))?, "继任恢复草稿已存在");
    }
    if let Some(epoch) = seen.epoch {
        anyhow::ensure!(
            !regular_file_present(&WalBase::path(&to, epoch))?,
            "继任恢复基准已存在"
        );
    }
    seen.verify(&from)?;
    link_or_copy_exclusive(&from, &to)?;
    let copied_wal = if seen.has_wal {
        if let Err(error) = link_or_copy_exclusive(&from_wal, &to_wal) {
            let _ = std::fs::remove_file(&to);
            return Err(error);
        }
        true
    } else {
        false
    };

    let field = draft_key_field(&seen.text);
    let text = metadata_text(&adopted, seen.epoch.unwrap_or(0), field.as_deref());
    let publish = index_target.write_export(|tmp| {
        std::fs::write(tmp, &text)?;
        seen.verify(&from)?;
        anyhow::ensure!(regular_file_present(&to_wal)? == copied_wal, "继任增量日志已变化");
        Ok(())
    });
    if let Err(error) = publish {
        let _ = std::fs::remove_file(&to);
        if copied_wal {
            let _ = std::fs::remove_file(&to_wal);
        }
        return Err(error);
    }
    note_written_recovery_doc(dir, pid, doc_uid);
    Ok(())
}

/// Group only CELLAN's own files. In particular rec-X-1 must not match
/// rec-X-10, and a file of unknown type is not evidence of ownership.
struct DraftFiles {
    files: HashMap<String, Vec<PathBuf>>,
}

impl DraftFiles {
    fn collect<'a>(tokens: impl Iterator<Item = &'a str>) -> std::io::Result<Self> {
        let mut files: HashMap<String, Vec<PathBuf>> =
            tokens.map(|token| (token.to_owned(), Vec::new())).collect();
        if files.is_empty() {
            return Ok(Self { files });
        }
        #[cfg(test)]
        m5p2b_jobs::record();
        let entries = match std::fs::read_dir(recovery_dir()) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self { files }),
            Err(e) => return Err(e),
        };
        let nonce = |s: &str| s.len() == 16 && s.bytes().all(|c| c.is_ascii_hexdigit());
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            let Some((id, suffix)) = name.to_str().and_then(|s| s.split_once('.')) else { continue };
            let Some(list) = files.get_mut(id) else { continue };
            if matches!(suffix, "xlsx" | "xlsm" | "xls" | "wal" | "wal.tmp" | "meta" | "meta.json" | "meta.tmp")
                || suffix.strip_prefix("wal-base-").is_some_and(nonce)
                || suffix.strip_prefix("draft-").and_then(|s| s.split_once('.')).is_some_and(|(n, ext)| {
                    nonce(n) && matches!(ext, "xlsx" | "xlsm" | "xls" | "wal-base")
                })
            {
                list.push(entry.path());
            }
        }
        Ok(Self { files })
    }

    fn delete(&mut self, token: &str, approved: Option<&RecoveryEntry>) -> anyhow::Result<()> {
        let dir = recovery_dir();
        let Some(mut files) = self.files.remove(token) else { anyhow::bail!("未选择该草稿") };
        if let Some(selected) = approved {
            // Scanning can advance the displayed time to that of the latest
            // WAL frame. Do not replay a workbook just to delete its files.
            let index = ObservedIndex::for_entry(selected)?;
            let mut current = index.indexed;
            if index.has_wal && current.saved_unix_secs <= selected.saved_unix_secs {
                current.saved_unix_secs = selected.saved_unix_secs;
            }
            anyhow::ensure!(&current == selected, "异常退出草稿已变化，请刷新后确认");
            anyhow::ensure!(files.contains(&selected.meta_path()), "恢复索引已变化，请刷新后确认");
        }
        let meta = dir.join(format!("{token}.meta"));
        let wal = dir.join(format!("{token}.wal"));
        // Check *every* existing member without truncation or deletion first.
        for path in &files {
            anyhow::ensure!(sheetcore::atomic_file::preflight_remove(path)?, "恢复文件已变化，请重试");
        }
        // No directory-wide transaction is promised. Retire the index last,
        // and never turn a later sharing error into a successful receipt.
        files.sort_unstable_by_key(|p| {
            if *p == meta { 3 } else if *p == wal { 2 }
            else if matches!(p.extension().and_then(|s| s.to_str()), Some("xlsx" | "xls" | "xlsm")) { 1 }
            else { 0 }
        });
        for path in files {
            std::fs::remove_file(&path)?;
            anyhow::ensure!(!path.try_exists()?, "恢复文件仍在使用中");
        }
        invalidate_draft_stats_for_token(&dir, token);
        Ok(())
    }
}

fn remove_checked(token: &str) -> anyhow::Result<()> {
    DraftFiles::collect(std::iter::once(token))?.delete(token, None)
}

/// Only for automatic retirement after a successor or save is already durable.
pub fn remove_recovery(token: &str) {
    let _ = remove_checked(token);
}

/// 从 `<token>.draft-<nonce>.<ext>` 认出它属于哪份草稿。
fn draft_staging_owner(name: &str) -> Option<RecoveryEntry> {
    let (token, _) = name.split_once(".draft-")?;
    let mut parts = token.strip_prefix("rec-")?.split('-');
    let pid: u32 = parts.next()?.parse().ok()?;
    let doc_uid: u64 = parts.next()?.parse().ok()?;
    RecoveryEntry::decode_meta(&format!("token={token}\npid={pid}\ndoc_uid={doc_uid}\n"))
}

pub fn remove_for_doc(doc_uid: u64) {
    remove_recovery(&make_token(std::process::id(), doc_uid));
    let _ = take_written_recovery_doc(&recovery_dir(), doc_uid);
}

/// The receiver belongs to the same document as its confirmation. The
/// generation changes if the user or a collaborator edits during cleanup.
pub(crate) struct PendingDiscard {
    owner: (u64, u64, u64),
    receipt: mpsc::Receiver<Result<(), String>>,
}

/// Trigger at most one FIFO retirement. A false result keeps the tab and
/// window open. Only consume the written marker after acknowledgement.
pub(crate) fn discard_before_close(
    worker: Option<&RecoveryWorker>,
    pending: &mut Option<PendingDiscard>,
    owner: (u64, u64, u64),
) -> Result<bool, String> {
    let uid = owner.0;
    if let Some(job) = pending.take() {
        let done = match job.receipt.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => {
                *pending = Some(job);
                return Ok(false);
            }
            Err(mpsc::TryRecvError::Disconnected) => Err(crate::i18n::pick(
                "自动恢复线程已中断，请重试", "AutoRecover stopped. Please try again.",
            ).into()),
        };
        done?;
        if job.owner != owner {
            return Err(crate::i18n::pick(
                "工作簿已变化，请重新确认", "The workbook changed. Confirm again.",
            ).into());
        }
        let _ = take_written_recovery_doc(&recovery_dir(), uid);
        return Ok(true);
    }
    if !ANY_WRITTEN_RECOVERY_DOC.load(Ordering::Acquire) {
        return Ok(true);
    }
    let dir = recovery_dir();
    if !WRITTEN_RECOVERY_DOCS.lock().unwrap_or_else(|e| e.into_inner()).contains(&(dir.clone(), uid)) {
        return Ok(true);
    }
    let token = make_token(std::process::id(), uid);
    if let Some(worker) = worker {
        let (done, receipt) = mpsc::channel();
        if worker.tx.send(WorkerCmd::Remove(token, Some(done))).is_err() {
            return Err(crate::i18n::pick(
                "无法确认草稿删除，请重试", "Could not confirm recovery file removal. Please retry.",
            ).into());
        }
        *pending = Some(PendingDiscard { owner, receipt });
        return Ok(false);
    }
    // As in retire(None), this path covers a locally adopted draft with
    // no worker or earlier save pending. Propagate errors rather than exit.
    remove_checked(&token).map_err(|e| e.to_string())?;
    let _ = take_written_recovery_doc(&dir, uid);
    Ok(true)
}

pub fn retire(worker: Option<&RecoveryWorker>, uid: u64) {
    if !ANY_WRITTEN_RECOVERY_DOC.load(Ordering::Acquire) {
        return;
    }
    let dir = recovery_dir();
    if !take_written_recovery_doc(&dir, uid) {
        return;
    }
    let token = make_token(std::process::id(), uid);
    if let Some(worker) = worker
        && worker.enqueue_remove(token.clone())
    {
        return;
    }
    #[cfg(test)]
    RETIRE_DISK_REMOVALS.fetch_add(1, Ordering::Relaxed);
    remove_recovery(&token);
}

#[cfg(test)]
pub fn remove_entry(entry: &RecoveryEntry) {
    remove_recovery(&entry.token);
}

/// 扫描上次异常退出遗留的可恢复草稿（排除当前进程或其他仍在运行的 CELLAN 实例正在写的草稿）。
pub fn scan_orphaned_entries() -> Vec<RecoveryEntry> {
    scan_orphaned_entries_with(draft_owner_alive, regular_file_present)
}

fn scan_orphaned_entries_with(
    mut owner_alive: impl FnMut(&RecoveryEntry) -> std::io::Result<bool>,
    mut file_present: impl FnMut(&Path) -> std::io::Result<bool>,
) -> Vec<RecoveryEntry> {
    let dir = recovery_dir();
    let Ok(rd) = std::fs::read_dir(&dir) else {
        DRAFT_STATS_CACHE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(d, _, _, _), _| d != &dir);
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut scanned_stats = Vec::new();
    for item in rd.flatten() {
        let p = item.path();
        let Some(name) = p.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !name.ends_with(".meta") {
            if draft_staging_owner(name).is_some_and(|owner| matches!(owner_alive(&owner), Ok(false))) {
                let _ = std::fs::remove_file(&p);
            }
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&p) else {
            continue;
        };
        let Some(mut entry) = RecoveryEntry::decode_meta(&text) else {
            continue;
        };
        if entry.meta_path() != p || !matches!(owner_alive(&entry), Ok(false)) {
            continue;
        }
        let Ok(indexed) = checked_wal_epoch(&text) else { continue };
        let snapshot = entry.snapshot_path();
        let Ok(mut present) = file_present(&snapshot) else { continue };
        let Ok(has_wal) = file_present(&entry.wal_path()) else { continue };
        if has_wal && indexed.is_none() {
            continue;
        }
        if let Some(epoch) = indexed {
            let saved = WalBase::path(&snapshot, epoch);
            let Ok(pinned) = file_present(&saved) else { continue };
            if pinned {
                if sheetcore::atomic_file::replace(&saved, &snapshot).is_err() {
                    continue;
                }
                present = true;
            }
            if present {
                let _ = std::fs::remove_file(WalBase::path(&snapshot, epoch.wrapping_sub(1)));
            }
        }
        if present {
            if has_wal && let Some(wal_ts) = latest_valid_wal_timestamp(&entry, indexed) {
                entry.saved_unix_secs = entry.saved_unix_secs.max(wal_ts);
            }
            let size_bytes = std::fs::metadata(&snapshot).map(|m| m.len()).unwrap_or(0);
            let is_encrypted =
                draft_key_field(&text).is_none() && sheetcore::crypto::needs_password(&snapshot);
            scanned_stats.push((
                draft_stats_key(&dir, &entry),
                CachedDraftStats {
                    size_bytes,
                    is_encrypted,
                },
            ));
            out.push(entry);
        } else {
            let _ = std::fs::remove_file(&p);
            let _ = std::fs::remove_file(entry.wal_path());
        }
    }
    {
        let mut cache = DRAFT_STATS_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        cache.retain(|(d, _, _, _), _| d != &dir);
        if cache.len().saturating_add(scanned_stats.len()) > MAX_CACHED_DRAFT_STATS {
            cache.clear();
        }
        for (key, stats) in scanned_stats.into_iter().take(MAX_CACHED_DRAFT_STATS) {
            cache.insert(key, stats);
        }
    }
    out.sort_by(|a, b| b.saved_unix_secs.cmp(&a.saved_unix_secs));
    out
}

pub(crate) struct OrphanScanResult {
    pub entries: Vec<RecoveryEntry>,
    pub open_on_found: bool,
}

struct PendingOrphanScan {
    rx: mpsc::Receiver<Vec<RecoveryEntry>>,
    open_on_found: bool,
    scan_gen: u64,
}

/// 异步孤儿恢复草稿扫描状态（驻留在 `AppRuntimeState` 内，避免启动或打开备份中心时阻塞 UI 线程）。
#[derive(Default)]
pub(crate) struct OrphanScanState {
    pending: Option<PendingOrphanScan>,
    clearing: Option<mpsc::Receiver<Vec<RecoveryEntry>>>,
    refresh_after_clear: bool,
    wake_ctx: Option<eframe::egui::Context>,
    scan_gen: u64,
}

impl OrphanScanState {
    fn clear_batch(&mut self, approved: Vec<RecoveryEntry>) -> std::io::Result<()> {
        let wake = self.wake_ctx.clone();
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("cellan-recovery-clear".into())
            .spawn(move || {
                let _prio = crate::recalc_sched::ThreadPriorityGuard::automatic_backup();
                let mut drafts = approved;
                let mut files = DraftFiles::collect(drafts.iter().map(|e| e.token.as_str()));
                drafts.retain(|entry| {
                    !files
                        .as_mut()
                        .is_ok_and(|batch| batch.delete(&entry.token, Some(entry)).is_ok())
                });
                let _ = tx.send(drafts);
                if let Some(ctx) = wake {
                    ctx.request_repaint();
                }
            })?;
        self.clearing = Some(rx);
        Ok(())
    }

    pub(crate) fn set_wake_ctx(&mut self, ctx: &eframe::egui::Context) {
        if self.wake_ctx.is_none() {
            self.wake_ctx = Some(ctx.clone());
        }
    }

    pub(crate) fn start_startup_scan(&mut self, ctx: &eframe::egui::Context) {
        self.wake_ctx = Some(ctx.clone());
        self.spawn(Some(ctx.clone()), true);
    }

    pub(crate) fn request_async_refresh(&mut self, ctx: Option<&eframe::egui::Context>) {
        if self.clearing.is_some() {
            self.refresh_after_clear = true;
            return;
        }
        if let Some(c) = ctx {
            self.wake_ctx = Some(c.clone());
        }
        if let Some(pending) = &mut self.pending {
            // A scan is already running (e.g. startup scan); reuse it and suppress redundant auto-open.
            pending.open_on_found = false;
            return;
        }
        let wake = self.wake_ctx.clone();
        self.spawn(wake, false);
    }

    /// Call whenever the user explicitly restores or deletes an orphan on the UI thread so any
    /// older in-flight scan result cannot resurrect an already-consumed draft.
    pub(crate) fn invalidate_inflight(&mut self) {
        self.scan_gen = self.scan_gen.wrapping_add(1);
        self.pending = None;
    }

    pub(crate) fn is_pending(&self) -> bool {
        self.pending.is_some()
    }

    pub(crate) fn poll(&mut self) -> Option<OrphanScanResult> {
        let pending = self.pending.as_ref()?;
        match pending.rx.try_recv() {
            Ok(entries) => {
                let done = self.pending.take().unwrap();
                if done.scan_gen != self.scan_gen {
                    return None;
                }
                Some(OrphanScanResult {
                    entries,
                    open_on_found: done.open_on_found,
                })
            }
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.pending = None;
                None
            }
        }
    }

    fn spawn(&mut self, wake: Option<eframe::egui::Context>, open_on_found: bool) {
        self.scan_gen = self.scan_gen.wrapping_add(1);
        let scan_gen = self.scan_gen;
        let (tx, rx) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("cellan-recovery-scan".into())
            .spawn(move || {
                let _prio = crate::recalc_sched::ThreadPriorityGuard::automatic_backup();
                let entries = scan_orphaned_entries();
                drop(_prio);
                let _ = tx.send(entries);
                if let Some(ctx) = wake {
                    ctx.request_repaint();
                }
            });
        if spawned.is_ok() {
            self.pending = Some(PendingOrphanScan {
                rx,
                open_on_found,
                scan_gen,
            });
        }
    }
}

pub fn build_entry(
    doc_uid: u64,
    title: &str,
    original_path: Option<&Path>,
    has_vba: bool,
) -> RecoveryEntry {
    let pid = std::process::id();
    let orig_ext = original_path.and_then(|p| p.extension().and_then(|e| e.to_str()));
    let ext = if orig_ext.is_some_and(|e| e.eq_ignore_ascii_case("xls")) {
        "xls"
    } else if has_vba || orig_ext.is_some_and(|e| e.eq_ignore_ascii_case("xlsm")) {
        "xlsm"
    } else {
        "xlsx"
    };
    RecoveryEntry {
        token: make_token(pid, doc_uid),
        title: title.to_string(),
        original_path: original_path.map(|p| p.display().to_string()),
        saved_unix_secs: now_unix_secs(),
        pid,
        doc_uid,
        backup_draft_id: None,
        ext: ext.into(),
    }
}

enum WorkerCmd {
    #[cfg(test)]
    HoldForDiscard(mpsc::Sender<()>, mpsc::Receiver<()>),
    Save(RecoveryEntry, Workbook, u64, u64, u64),
    Remove(String, Option<mpsc::Sender<Result<(), String>>>),
}

pub struct RecoveryResult {
    dispatch: u64,
    name_revision: u64,
    pub doc_uid: u64,
    pub doc_gen: u64,
    pub err: Option<String>,
}

/// 常驻轻量后台写盘线程：把恢复草稿序列化与压缩移出界面线程。
pub struct RecoveryWorker {
    last_dispatch: std::cell::Cell<u64>,
    tx: mpsc::Sender<WorkerCmd>,
    rx: mpsc::Receiver<RecoveryResult>,
}

impl RecoveryWorker {
    pub fn new(wake: Option<eframe::egui::Context>) -> Self {
        let (tx, rx_cmd) = mpsc::channel::<WorkerCmd>();
        let (tx_res, rx) = mpsc::channel::<RecoveryResult>();
        let _ = std::thread::Builder::new()
            .name("cellan-recovery".into())
            .spawn(move || {
                let mut journals: HashMap<String, DraftJournalState> = HashMap::new();
                let mut seq_counter: u64 = 0;
                while let Ok(cmd) = rx_cmd.recv() {
                    match cmd {
                        #[cfg(test)]
                        WorkerCmd::HoldForDiscard(ready, release) => {
                            let _ = ready.send(());
                            let _ = release.recv_timeout(std::time::Duration::from_secs(15));
                        }
                        WorkerCmd::Save(entry, wb, doc_gen, name_revision, dispatch) => {
                            let doc_uid = entry.doc_uid;
                            let _prio = crate::recalc_sched::ThreadPriorityGuard::automatic_backup();
                            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                write_named_checkpoint(
                                    &entry,
                                    wb,
                                    &mut journals,
                                    &mut seq_counter,
                                    name_revision != 0,
                                )
                            }));
                            drop(_prio);
                            crate::recalc_sched::collect_current_thread_heap();
                            let err = match res {
                                Ok(Ok(())) => None,
                                Ok(Err(e)) => Some(format!("{e:#}")),
                                Err(_) => Some("自动恢复写入线程异常".into()),
                            };
                            let _ = tx_res.send(RecoveryResult {
                                dispatch,
                                name_revision,
                                doc_uid,
                                doc_gen,
                                err,
                            });
                            if let Some(ctx) = &wake { ctx.request_repaint(); }
                        }
                        WorkerCmd::Remove(token, confirm) => {
                            journals.remove(&token);
                            let removed = remove_checked(&token);
                            if let Some(done) = confirm {
                                let _ = done.send(removed.map_err(|e| e.to_string()));
                                if let Some(ctx) = &wake { ctx.request_repaint(); }
                            }
                        }
                    }
                }
            });
        Self { tx, rx, last_dispatch: std::cell::Cell::new(0) }
    }

    #[cfg(test)]
    pub fn enqueue_save(&self, entry: RecoveryEntry, wb: Workbook, doc_gen: u64) -> bool {
        self.enqueue_named(entry, wb, doc_gen, 0)
    }

    fn enqueue_named(&self, entry: RecoveryEntry, wb: Workbook, doc_gen: u64, name_revision: u64) -> bool {
        let pid = entry.pid;
        let uid = entry.doc_uid;
        let dispatch = self.last_dispatch.get().wrapping_add(1);
        let sent = self.tx.send(WorkerCmd::Save(entry, wb, doc_gen, name_revision, dispatch)).is_ok();
        if sent {
            self.last_dispatch.set(dispatch);
            note_written_recovery_doc(recovery_dir(), pid, uid);
        }
        sent
    }

    pub fn poll_results(&self) -> Vec<RecoveryResult> {
        let mut out = Vec::new();
        while let Ok(r) = self.rx.try_recv() {
            out.push(r);
        }
        out
    }

    pub fn enqueue_remove(&self, token: String) -> bool {
        self.tx.send(WorkerCmd::Remove(token, None)).is_ok()
    }
}

impl Default for RecoveryWorker {
    fn default() -> Self {
        Self::new(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_env::TestEnv;
    use sheetcore::{Cell, Value};

    // The parent starts just this test in an isolated TestEnv, waits for a
    // durable checkpoint, and terminates the process without Rust destructors.
    #[test]
    fn crash_process_helper() {
        let Ok(mode) = std::env::var("CELLAN_TEST_DRAFT_PHASE") else { return };
        let ready = PathBuf::from(std::env::var_os("CELLAN_TEST_DRAFT_READY").unwrap());
        assert!(ready.starts_with(crate::test_env::run_root()));
        assert!(recovery_dir().starts_with(crate::test_env::run_root()));
        match mode.as_str() {
            "edit" => {
                let mut wb = Workbook::new_blank();
                wb.sheet_mut(0).set(0,0,Cell {value:Value::Number(127.0),formula:None});
                let entry = build_entry(311,"未命名测试",None,false);
                write_recovery_snapshot(&entry,&wb).unwrap();
            }
            "restore" => {
                let old = scan_orphaned_entries().pop().unwrap();
                let path = old.snapshot_path();
                let mut wb = sheetcore::xlsx::load(&path).unwrap();
                sheetcore::xlsx::detach_as_base_package(&mut wb,&path).unwrap();
                adopt_draft(&old,std::process::id(),312).unwrap();
            }
            _ => panic!("unknown test phase"),
        }
        std::fs::write(ready,b"ready").unwrap();
        std::thread::sleep(std::time::Duration::from_secs(20));
    }

    #[test]
    fn recovery_scan_after_two_terminated_processes_keeps_the_unnamed_draft() {
        let env = TestEnv::new("second-crash-process");
        for phase in ["edit","restore"] {
            let ready = env.path(phase);
            let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact","recovery::tests::crash_process_helper","--nocapture"])
                .env("CELLAN_TEST_DRAFT_PHASE",phase)
                .env("CELLAN_TEST_DRAFT_READY",&ready)
                .spawn().unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
            while !ready.exists() && std::time::Instant::now() < deadline {
                if child.try_wait().unwrap().is_some() { break }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            let _ = child.kill();
            let exit = child.wait().unwrap();
            assert!(ready.exists() && !exit.success(), "failed to terminate test phase {phase}");
        }
        sheetcore::xlsx::cleanup_stale_workbook_temp_dirs();
        let entries = scan_orphaned_entries();
        assert_eq!(entries.len(),1);
        assert!(entries[0].original_path.is_none());
        assert_eq!(sheetcore::xlsx::load(&entries[0].snapshot_path()).unwrap().sheet(0).value(0,0), Value::Number(127.0));
    }

    #[test]
    fn draft_survives_a_second_crash_before_save_as_or_next_tick() {
        let env = TestEnv::new("recovery-adoption");
        for (uid, named) in [(7,false),(8,true)] {
            let original = env.path("finance.xlsx");
            let mut wb = Workbook::new_blank();
            if named {
                sheetcore::xlsx::save_atomic(&original, &wb).unwrap();
                wb.encryption = Some(sheetcore::crypto::EncryptionSettings {
                    password: "test-password".into(), spin: 1000,
                });
            }
            wb.sheet_mut(0).set(0, 0, Cell { value: Value::Text("draft".into()), formula: None });
            let entry = RecoveryEntry {
                token: make_token(0, uid), title: "草稿".into(),
                original_path: named.then(|| original.display().to_string()),
                saved_unix_secs: 1, pid: 0, doc_uid: uid, backup_draft_id: None, ext: "xlsx".into(),
            };
            write_recovery_snapshot(&entry,&wb).unwrap();
            let original_bytes = std::fs::read(entry.snapshot_path()).unwrap();
            // Use another dead process identity to model an immediate second kill.
            adopt_draft(&entry, 0, uid + 100).unwrap();
            let surviving = scan_orphaned_entries().pop().unwrap();
            assert_eq!(surviving.doc_uid, uid + 100);
            assert_eq!(surviving.original_path, entry.original_path);
            assert!(!entry.meta_path().exists());
            assert_eq!(std::fs::read(surviving.snapshot_path()).unwrap(), original_bytes);
            let path = surviving.snapshot_path();
            let loaded = if named {
                assert!(sheetcore::crypto::needs_password(&path));
                assert_eq!(sheetcore::xlsx::load(&original).unwrap().sheet(0).value(0,0),Value::Empty);
                sheetcore::xlsx::load_with_password(&path,"test-password").unwrap()
            } else { sheetcore::xlsx::load(&path).unwrap() };
            assert_eq!(loaded.sheet(0).value(0,0),Value::Text("draft".into()));
            let mut later = surviving.clone();
            later.original_path = None;
            later.title = "new unsaved tab".into();
            let mut edited = loaded;
            sheetcore::xlsx::detach_as_base_package(&mut edited, &path).unwrap();
            edited.sheet_mut(0).set(0, 0, Cell { value: Value::Number(77.0), formula: None });
            write_recovery_snapshot(&later, &edited).unwrap();
            let saved_again = scan_orphaned_entries().pop().unwrap();
            assert_eq!(saved_again.original_path, entry.original_path);
            assert_eq!(saved_again.title, entry.title);
            remove_entry(&surviving);
        }
    }

    #[test]
    fn reused_pid_and_document_number_cannot_hide_or_retire_older_drafts() {
        let _env = TestEnv::new("reused-recovery-pid");
        let current = build_entry(7, "current", None, false);
        let pid = current.pid;
        let wb = Workbook::new_blank();
        let mut old = current.clone();
        old.token = format!("rec-{pid}-7-0000000000000000");
        write_recovery_snapshot(&old, &wb).unwrap();
        let mut legacy = old.clone();
        legacy.token = format!("rec-{pid}-7");
        write_recovery_snapshot(&legacy, &wb).unwrap();
        write_recovery_snapshot(&current, &wb).unwrap();
        let found = scan_orphaned_entries();
        assert_eq!(found.len(), 2);
        assert!(found.contains(&legacy) && found.contains(&old));
        remove_for_doc(7);
        assert!(!current.snapshot_path().exists());
        assert!(old.snapshot_path().exists() && legacy.snapshot_path().exists());
    }

    #[test]
    fn recovery_snapshot_and_orphan_scan_isolated_in_test_env() {
        let _env = TestEnv::new("recovery-unit");
        let mut wb = Workbook::new_blank();
        wb.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Text("未命名草稿".into()),
                formula: None,
            },
        );
        // Simulate a dead process (pid = 0) so orphan scanner picks it up.
        let entry = RecoveryEntry {
            token: "rec-0-42".into(),
            title: "未命名.xlsx".into(),
            original_path: None,
            saved_unix_secs: 1_700_000_000,
            pid: 0,
            doc_uid: 42,
            backup_draft_id: None,
            ext: "xlsx".into(),
        };
        write_recovery_snapshot(&entry, &wb).unwrap();
        let found = scan_orphaned_entries();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].token, "rec-0-42");
        assert!(found[0].original_path.is_none());

        let loaded = sheetcore::xlsx::load(&found[0].snapshot_path()).unwrap();
        assert_eq!(loaded.sheet(0).value(0, 0), Value::Text("未命名草稿".into()));

        remove_recovery(&entry.token);
        assert!(scan_orphaned_entries().is_empty());
    }

    #[test]
    fn retire_skips_disk_syscalls_for_never_written_docs_and_cleans_written_or_adopted_drafts() {
        use std::time::{Duration, Instant};

        let _env = TestEnv::new("recovery-retire-skip-unwritten");
        let mut wb = Workbook::new_blank();
        wb.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Number(42.0),
                formula: None,
            },
        );

        // 1. Retiring a doc_uid that never wrote or adopted a recovery draft must do ZERO
        //    synchronous disk removals even when `worker` is `None`.
        let before = RETIRE_DISK_REMOVALS.load(Ordering::Relaxed);
        retire(None, 50_001);
        assert_eq!(
            RETIRE_DISK_REMOVALS.load(Ordering::Relaxed),
            before,
            "never-written doc_uid must skip synchronous fs::remove_file syscalls in retire(None)"
        );

        // 2. Writing a draft for sibling doc_uid 50_002 still leaves 50_001 syscall-free,
        //    while retiring 50_002 cleans up its files and resets tracking for subsequent saves.
        let entry2 = build_entry(50_002, "draft2.xlsx", None, false);
        write_recovery_snapshot(&entry2, &wb).unwrap();
        assert!(entry2.snapshot_path().exists() && entry2.meta_path().exists());

        let before2 = RETIRE_DISK_REMOVALS.load(Ordering::Relaxed);
        retire(None, 50_001);
        assert_eq!(
            RETIRE_DISK_REMOVALS.load(Ordering::Relaxed),
            before2,
            "unrelated sibling draft must not cause synchronous removal syscalls for doc 50_001"
        );
        assert!(entry2.snapshot_path().exists());

        retire(None, 50_002);
        assert_eq!(RETIRE_DISK_REMOVALS.load(Ordering::Relaxed), before2 + 1);
        assert!(!entry2.snapshot_path().exists() && !entry2.meta_path().exists());

        // Subsequent clean autosave on 50_002 must again skip disk syscalls.
        retire(None, 50_002);
        assert_eq!(RETIRE_DISK_REMOVALS.load(Ordering::Relaxed), before2 + 1);

        // 3. Adopting an orphaned crash draft (`publish_successor` with current pid) into
        //    doc_uid 50_003 must track it so `retire(None, 50_003)` deletes it cleanly on save.
        let orphan = RecoveryEntry {
            token: "rec-0-50003".into(),
            title: "orphan.xlsx".into(),
            original_path: None,
            saved_unix_secs: 1_700_000_000,
            pid: 0,
            doc_uid: 50_003,
            backup_draft_id: None,
            ext: "xlsx".into(),
        };
        write_recovery_snapshot(&orphan, &wb).unwrap();
        adopt_draft(&orphan, std::process::id(), 50_003).unwrap();
        let adopted_entry = build_entry(50_003, "orphan.xlsx", None, false);
        assert!(adopted_entry.snapshot_path().exists() && adopted_entry.meta_path().exists());

        let before3 = RETIRE_DISK_REMOVALS.load(Ordering::Relaxed);
        retire(None, 50_003);
        assert_eq!(RETIRE_DISK_REMOVALS.load(Ordering::Relaxed), before3 + 1);
        assert!(!adopted_entry.snapshot_path().exists() && !adopted_entry.meta_path().exists());

        // 4. Draft written via `RecoveryWorker::enqueue_save` is removed both via `retire(Some)`
        //    and via `retire(None)` fallback if the worker was later dropped/restarted.
        let worker = RecoveryWorker::new(None);
        let entry4 = build_entry(50_004, "worker.xlsx", None, false);
        assert!(worker.enqueue_save(entry4.clone(), wb.clone(), 1));
        let dl = Instant::now() + Duration::from_secs(10);
        while worker.poll_results().is_empty() {
            assert!(Instant::now() < dl, "worker save timed out");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(entry4.snapshot_path().exists());
        retire(Some(&worker), 50_004);
        let dl2 = Instant::now() + Duration::from_secs(10);
        while entry4.snapshot_path().exists() {
            assert!(Instant::now() < dl2, "async worker retire did not remove draft");
            std::thread::sleep(Duration::from_millis(5));
        }

        // Write again via worker, then simulate worker drop -> `retire(None)` must still delete!
        assert!(worker.enqueue_save(entry4.clone(), wb, 2));
        let dl3 = Instant::now() + Duration::from_secs(10);
        while worker.poll_results().is_empty() {
            assert!(Instant::now() < dl3, "second worker save timed out");
            std::thread::sleep(Duration::from_millis(5));
        }
        drop(worker);
        assert!(entry4.snapshot_path().exists());
        let before4 = RETIRE_DISK_REMOVALS.load(Ordering::Relaxed);
        retire(None, 50_004);
        assert_eq!(RETIRE_DISK_REMOVALS.load(Ordering::Relaxed), before4 + 1);
        assert!(!entry4.snapshot_path().exists() && !entry4.meta_path().exists());
    }

    #[test]
    fn wal_preserves_explicit_general_and_removing_the_override_reveals_the_axis() {
        use crate::test_env::FixtureSheets as _;
        let _env = TestEnv::new("general-override-wal");
        for (i, (row, both)) in [(false, false), (true, false), (false, true), (true, true)]
            .into_iter()
            .enumerate()
        {
            let id = 5050 + i as u64;
            let e = RecoveryEntry {
                token: make_token(0, id),
                pid: 0,
                ..build_entry(id, "General", None, false)
            };
            let mut w = Workbook::new_blank();
            let pct = w.styles.intern(sheetcore::style::CellStyle {
                format: "0.00%".into(),
                ..Default::default()
            });
            let cell = |n| Cell {
                value: Value::Number(n),
                formula: None,
            };
            let sh = w.fixture_sheet_mut(0);
            if row {
                sh.set_row_style(0, pct);
            } else {
                sh.set_col_style(0, pct);
            }
            if !both {
                sh.set(0, 0, cell(0.25));
            }
            sh.set(1, 1, cell(90.));
            let mut journals = HashMap::new();
            let mut seq = 0;
            let mut save = |w: &Workbook| {
                write_recovery_checkpoint_owned(&e, w.clone(), &mut journals, &mut seq).unwrap();
                let LoadRecoveryOutcome::Ready(r) = load_recovery_workbook(&e, None).unwrap()
                else {
                    panic!("plain checkpoint")
                };
                assert_eq!(r.sheet(0).value(0, 0), w.sheet(0).value(0, 0));
                assert_eq!(r.display_cell(0, 0, 0), w.display_cell(0, 0, 0));
                // XLSX writes inherited formats for populated cells. The WAL
                // must still override that materialized XF with explicit General.
                if w.sheet(0).explicit_style_of(0, 0) == Some(0) {
                    assert_eq!(r.sheet(0).explicit_style_of(0, 0), Some(0));
                } else {
                    let id = r.sheet(0).style_of(0, 0);
                    assert_eq!(r.styles.get(id).format, "0.00%");
                }
                assert_eq!(r.sheet(0).value(1, 1), Value::Number(90.));
            };
            save(&w);
            assert_eq!(w.display_cell(0, 0, 0), if both { "" } else { "25.00%" });
            let base = w.clone();
            w.fixture_sheet_mut(0).set_style(0, 0, 0);
            assert!(matches!(
                recovery_wal::compute_wal_delta(&base, &w),
                DeltaOutcome::Delta(_)
            ));
            if both {
                // In the original case the format-only frame precedes input.
                save(&w);
                assert!(e.wal_path().is_file());
                w.fixture_sheet_mut(0).set(0, 0, cell(0.125));
            }
            save(&w);
            assert!(e.wal_path().is_file());
            assert_eq!(w.display_cell(0, 0, 0), if both { "0.125" } else { "0.25" });
            let explicit = w.clone();
            assert_eq!(
                w.fixture_sheet_mut(0)
                    .clear_explicit_styles_in_rect(0, 0, 0, 0),
                1
            );
            assert!(matches!(
                recovery_wal::compute_wal_delta(&explicit, &w),
                DeltaOutcome::FullSnapshot
            ));
            save(&w);
            assert_eq!(
                w.display_cell(0, 0, 0),
                if both { "12.50%" } else { "25.00%" }
            );
            w.fixture_sheet_mut(0).set_style(0, 0, 0);
            save(&w);
        }
    }

    #[test]
    fn incremental_wal_write_replay_torn_tail_structural_fallback_compaction_and_legacy() {
        use std::io::Write;
        use std::time::{Duration, Instant};

        let env = TestEnv::new("recovery-incremental-wal");
        let worker = RecoveryWorker::new(None);
        let wait_save = |worker: &RecoveryWorker| {
            let dl = Instant::now() + Duration::from_secs(15);
            loop {
                let results = worker.poll_results();
                if let Some(r) = results.into_iter().last() {
                    assert!(r.err.is_none(), "recovery worker failed: {:?}", r.err);
                    return;
                }
                assert!(Instant::now() < dl, "recovery worker timed out");
                std::thread::sleep(Duration::from_millis(2));
            }
        };

        // 1. Tick 1: writes full base `.xlsx` snapshot (no `.wal` yet).
        let mut wb = Workbook::new_blank();
        let bold_id = wb.styles.intern(sheetcore::style::CellStyle {
            bold: true,
            ..Default::default()
        });
        wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(10.0), formula: None });
        wb.sheet_mut(0).set(0, 1, Cell { value: Value::Text("delete-me".into()), formula: None });
        let entry = build_entry(60_001, "wal-draft.xlsx", None, false);

        let full_before = RECOVERY_FULL_SNAPSHOT_WRITES.load(Ordering::Relaxed);
        let wal_before = RECOVERY_WAL_FRAME_WRITES.load(Ordering::Relaxed);
        assert!(worker.enqueue_save(entry.clone(), wb.clone(), 1));
        wait_save(&worker);
        assert_eq!(RECOVERY_FULL_SNAPSHOT_WRITES.load(Ordering::Relaxed), full_before + 1);
        assert_eq!(RECOVERY_WAL_FRAME_WRITES.load(Ordering::Relaxed), wal_before);
        assert!(entry.snapshot_path().is_file());
        assert!(!entry.wal_path().exists());
        let base_bytes = std::fs::read(entry.snapshot_path()).unwrap();

        // 2. No-change tick: skips BOTH full snapshot and WAL append!
        assert!(worker.enqueue_save(entry.clone(), wb.clone(), 2));
        wait_save(&worker);
        assert_eq!(RECOVERY_FULL_SNAPSHOT_WRITES.load(Ordering::Relaxed), full_before + 1);
        assert_eq!(RECOVERY_WAL_FRAME_WRITES.load(Ordering::Relaxed), wal_before);
        assert!(!entry.wal_path().exists());

        // 3. Ticks 2 & 3: cell values, formulas, errors, clears, and existing style_id -> WAL frames!
        wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(25.5), formula: None });
        wb.sheet_mut(0).remove(0, 1);
        wb.sheet_mut(0).set(
            1,
            0,
            Cell {
                value: Value::Text("财务增量快照".into()),
                formula: None,
            },
        );
        wb.sheet_mut(0).set(1, 1, Cell { value: Value::Bool(true), formula: None });
        assert!(worker.enqueue_save(entry.clone(), wb.clone(), 3));
        wait_save(&worker);

        wb.sheet_mut(0).set(
            2,
            0,
            Cell {
                value: Value::Number(51.0),
                formula: Some("=A1*2".into()),
            },
        );
        wb.sheet_mut(0).set(
            2,
            1,
            Cell {
                value: Value::Error(sheetcore::formula::ErrKind::Div0),
                formula: Some("=1/0".into()),
            },
        );
        wb.sheet_mut(0).set_style(1, 0, bold_id);
        assert!(worker.enqueue_save(entry.clone(), wb.clone(), 4));
        wait_save(&worker);

        assert_eq!(
            RECOVERY_FULL_SNAPSHOT_WRITES.load(Ordering::Relaxed),
            full_before + 1,
            "cell-only ticks must NOT rewrite the full base .xlsx"
        );
        assert_eq!(RECOVERY_WAL_FRAME_WRITES.load(Ordering::Relaxed), wal_before + 2);
        assert!(entry.wal_path().is_file());
        assert_eq!(
            std::fs::read(entry.snapshot_path()).unwrap(),
            base_bytes,
            "base .xlsx must remain untouched while WAL frames append"
        );

        // Load via `load_recovery_workbook` and verify every single WAL edit replayed identically.
        let LoadRecoveryOutcome::Ready(replayed) =
            load_recovery_workbook(&entry, None).unwrap()
        else {
            panic!("expected unencrypted recovery workbook");
        };
        assert_eq!(replayed.sheet(0).value(0, 0), Value::Number(25.5));
        assert_eq!(replayed.sheet(0).value(0, 1), Value::Empty);
        assert_eq!(replayed.sheet(0).value(1, 0), Value::Text("财务增量快照".into()));
        assert_eq!(replayed.sheet(0).value(1, 1), Value::Bool(true));
        assert_eq!(replayed.sheet(0).value(2, 0), Value::Number(51.0));
        assert_eq!(replayed.sheet(0).formula_of(2, 0), Some("=A1*2"));
        assert_eq!(
            replayed.sheet(0).value(2, 1),
            Value::Error(sheetcore::formula::ErrKind::Div0)
        );
        let replayed_sid = replayed.sheet(0).style_of(1, 0);
        assert!(replayed_sid != 0 && replayed.styles.get(replayed_sid).bold);

        // Export crash draft must materialize WAL edits into the exported `.xlsx`.
        let exported = env.path("exported_crash_draft.xlsx");
        assert!(export_crash_draft_if_wal(&entry.snapshot_path(), &exported).unwrap());
        let exported_wb = sheetcore::xlsx::load(&exported).unwrap();
        assert_eq!(exported_wb.sheet(0).value(0, 0), Value::Number(25.5));
        assert_eq!(exported_wb.sheet(0).value(1, 0), Value::Text("财务增量快照".into()));

        // 4. Torn-tail resilience: append truncated garbage + corrupted frame to `.wal` tail.
        let valid_wal = std::fs::read(entry.wal_path()).unwrap();
        {
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(entry.wal_path())
                .unwrap();
            f.write_all(b"CLNWAL01\x01\x00\x00\x00corrupt-torn-tail-bytes")
                .unwrap();
        }
        let LoadRecoveryOutcome::Ready(torn_ok) =
            load_recovery_workbook(&entry, None).unwrap()
        else {
            panic!("expected torn-tail recovery to succeed");
        };
        assert_eq!(torn_ok.sheet(0).value(0, 0), Value::Number(25.5));
        assert_eq!(torn_ok.sheet(0).value(2, 0), Value::Number(51.0));
        // Restore clean WAL before continuing worker test.
        std::fs::write(entry.wal_path(), &valid_wal).unwrap();

        // 5. Second-crash adoption preserves `.wal` alongside base `.xlsx`.
        let orphan_wal = RecoveryEntry {
            token: make_token(0, 60_002),
            title: "orphan-wal.xlsx".into(),
            original_path: None,
            saved_unix_secs: 100,
            pid: 0,
            doc_uid: 60_002,
            backup_draft_id: None,
            ext: "xlsx".into(),
        };
        std::fs::copy(entry.snapshot_path(), orphan_wal.snapshot_path()).unwrap();
        std::fs::copy(entry.wal_path(), orphan_wal.wal_path()).unwrap();
        publish_metadata_with_epoch(
            &orphan_wal,
            read_meta_wal_epoch(&entry.meta_path()).unwrap_or(1),
            None,
        )
        .unwrap();
        adopt_draft(&orphan_wal, 0, 60_003).unwrap();
        let adopted_entry = RecoveryEntry {
            token: make_token(0, 60_003),
            pid: 0,
            doc_uid: 60_003,
            ..orphan_wal.clone()
        };
        assert!(adopted_entry.wal_path().is_file());
        let LoadRecoveryOutcome::Ready(adopted_wb) =
            load_recovery_workbook(&adopted_entry, None).unwrap()
        else {
            panic!("expected adopted WAL recovery");
        };
        assert_eq!(adopted_wb.sheet(0).value(0, 0), Value::Number(25.5));
        remove_entry(&adopted_entry);
        assert!(!adopted_entry.wal_path().exists());

        // 6. Structural fallback: adding a second sheet falls back cleanly to a full base snapshot
        //    and removes `.wal`.
        wb.sheets.push(sheetcore::model::Sheet::new("Sheet2"));
        wb.sheet_mut(1).set(0, 0, Cell { value: Value::Number(777.0), formula: None });
        let full_pre_struct = RECOVERY_FULL_SNAPSHOT_WRITES.load(Ordering::Relaxed);
        assert!(worker.enqueue_save(entry.clone(), wb.clone(), 5));
        wait_save(&worker);
        assert_eq!(
            RECOVERY_FULL_SNAPSHOT_WRITES.load(Ordering::Relaxed),
            full_pre_struct + 1,
            "structural change must fall back to a full base snapshot"
        );
        assert!(!entry.wal_path().exists(), "full snapshot must remove superseded .wal");
        let LoadRecoveryOutcome::Ready(after_struct) =
            load_recovery_workbook(&entry, None).unwrap()
        else {
            panic!("expected structural fallback recovery");
        };
        assert_eq!(after_struct.sheets.len(), 2);
        assert_eq!(after_struct.sheet(1).value(0, 0), Value::Number(777.0));

        // 7. Compaction: MAX_WAL_FRAMES cell edits stay in `.wal`; tick MAX_WAL_FRAMES + 1 compacts!
        let full_pre_compact = RECOVERY_FULL_SNAPSHOT_WRITES.load(Ordering::Relaxed);
        let wal_pre_compact = RECOVERY_WAL_FRAME_WRITES.load(Ordering::Relaxed);
        for step in 1..=(MAX_WAL_FRAMES as u64) {
            wb.sheet_mut(0)
                .set(5, 0, Cell { value: Value::Number(step as f64), formula: None });
            assert!(worker.enqueue_save(entry.clone(), wb.clone(), 10 + step));
            wait_save(&worker);
        }
        assert_eq!(
            RECOVERY_FULL_SNAPSHOT_WRITES.load(Ordering::Relaxed),
            full_pre_compact,
            "frames 1..=MAX_WAL_FRAMES must all stay incremental"
        );
        assert_eq!(
            RECOVERY_WAL_FRAME_WRITES.load(Ordering::Relaxed),
            wal_pre_compact + MAX_WAL_FRAMES as usize
        );
        assert!(entry.wal_path().is_file());

        // Tick MAX_WAL_FRAMES + 1 triggers compaction into fresh base `.xlsx` and deletes `.wal`.
        wb.sheet_mut(0)
            .set(5, 0, Cell { value: Value::Number(999.0), formula: None });
        assert!(worker.enqueue_save(entry.clone(), wb.clone(), 100));
        wait_save(&worker);
        assert_eq!(
            RECOVERY_FULL_SNAPSHOT_WRITES.load(Ordering::Relaxed),
            full_pre_compact + 1,
            "exceeding MAX_WAL_FRAMES must compact into a fresh base snapshot"
        );
        assert!(!entry.wal_path().exists(), "compaction must delete old .wal");
        let LoadRecoveryOutcome::Ready(compacted) =
            load_recovery_workbook(&entry, None).unwrap()
        else {
            panic!("expected compacted recovery");
        };
        assert_eq!(compacted.sheet(0).value(5, 0), Value::Number(999.0));

        // 8. Retire removes `.xlsx`, `.wal`, and `.meta`.
        wb.sheet_mut(0)
            .set(5, 0, Cell { value: Value::Number(1001.0), formula: None });
        assert!(worker.enqueue_save(entry.clone(), wb.clone(), 101));
        wait_save(&worker);
        assert!(entry.wal_path().is_file());
        retire(Some(&worker), 60_001);
        let dl_retire = Instant::now() + Duration::from_secs(10);
        while entry.snapshot_path().exists() || entry.wal_path().exists() || entry.meta_path().exists() {
            assert!(Instant::now() < dl_retire, "retire did not remove .xlsx/.wal/.meta");
            std::thread::sleep(Duration::from_millis(5));
        }

        // 9. Encrypted workbook never writes plaintext `.wal`.
        let mut enc_wb = Workbook::new_blank();
        enc_wb.encryption = Some(sheetcore::crypto::EncryptionSettings {
            password: "pw".into(),
            spin: 1000,
        });
        enc_wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(1.0), formula: None });
        let enc_entry = build_entry(60_004, "secret.xlsx", None, false);
        assert!(worker.enqueue_save(enc_entry.clone(), enc_wb.clone(), 1));
        wait_save(&worker);
        enc_wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(2.0), formula: None });
        assert!(worker.enqueue_save(enc_entry.clone(), enc_wb.clone(), 2));
        wait_save(&worker);
        assert!(!enc_entry.wal_path().exists(), "encrypted workbook must never write plaintext .wal");
        let LoadRecoveryOutcome::Ready(enc_loaded) =
            load_recovery_workbook(&enc_entry, Some("pw")).unwrap()
        else {
            panic!("expected encrypted recovery load");
        };
        assert_eq!(enc_loaded.sheet(0).value(0, 0), Value::Number(2.0));
        retire(Some(&worker), 60_004);

        // 10. Legacy `.xlsx`-only draft (no `wal_epoch`, no `.wal`) remains 100% compatible.
        let mut legacy_wb = Workbook::new_blank();
        legacy_wb.sheet_mut(0).set(0, 0, Cell { value: Value::Text("legacy-ok".into()), formula: None });
        let legacy_entry = RecoveryEntry {
            token: "rec-0-60005".into(),
            title: "legacy.xlsx".into(),
            original_path: None,
            saved_unix_secs: 1_700_000_000,
            pid: 0,
            doc_uid: 60_005,
            backup_draft_id: None,
            ext: "xlsx".into(),
        };
        write_recovery_snapshot(&legacy_entry, &legacy_wb).unwrap();
        assert!(!legacy_entry.wal_path().exists());
        let found = scan_orphaned_entries();
        assert!(found.iter().any(|e| e.token == legacy_entry.token));
        let LoadRecoveryOutcome::Ready(leg_loaded) =
            load_recovery_workbook(&legacy_entry, None).unwrap()
        else {
            panic!("expected legacy recovery load");
        };
        assert_eq!(leg_loaded.sheet(0).value(0, 0), Value::Text("legacy-ok".into()));
        remove_entry(&legacy_entry);
    }

    #[test]
    fn wal_compaction_interrupted_before_or_after_index_reopens_last_published_epoch() {
        let env = TestEnv::new("wal-epoch-switch");
        for publish in [false, true] {
            let uid = 61_200 + u64::from(publish);
            let entry = RecoveryEntry {
                token: make_token(0, uid),
                pid: 0,
                ..build_entry(uid, "epoch.xlsx", None, false)
            };
            let mut journals = HashMap::new();
            let mut seq = 0;
            let mut wb = Workbook::new_blank();
            for number in [10.0, 20.0] {
                wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(number), formula: None });
                write_recovery_checkpoint_owned(&entry, wb.clone(), &mut journals, &mut seq).unwrap();
            }
            let epoch = read_meta_wal_epoch(&entry.meta_path()).unwrap();
            let saved = WalBase::path(&entry.snapshot_path(), epoch);
            let staged = env.path("staged.xlsx");
            wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(30.0), formula: None });
            sheetcore::xlsx::save_internal_snapshot(&staged, &wb).unwrap();
            // Reconstruct the exact on-disk state after a process exit without destructors.
            link_or_copy_exclusive(&entry.snapshot_path(), &saved).unwrap();
            sheetcore::atomic_file::replace(&staged, &entry.snapshot_path()).unwrap();
            if publish {
                publish_metadata_with_epoch(&entry, epoch + 1, None).unwrap();
            }
            let orphan = scan_orphaned_entries().pop().unwrap();
            assert_eq!(orphan.token, entry.token);
            let LoadRecoveryOutcome::Ready(recovered) = load_recovery_workbook(&orphan, None).unwrap()
            else { panic!("expected replayable draft") };
            let expected = if publish { 30.0 } else { 20.0 };
            assert_eq!(recovered.sheet(0).value(0, 0), Value::Number(expected));
            assert!(!saved.exists());
            remove_entry(&entry);
        }
    }

    #[test]
    fn wal_append_failure_evicts_journal_and_next_tick_writes_replayable_full_snapshot() {
        let _env = TestEnv::new("recovery-wal-midwrite-eviction");
        let mut journals: HashMap<String, DraftJournalState> = HashMap::new();
        let mut seq_counter: u64 = 0;

        let mut wb = Workbook::new_blank();
        wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(10.0), formula: None });
        let entry = build_entry(61_001, "midwrite.xlsx", None, false);

        // Tick 1: base snapshot.
        write_recovery_checkpoint_owned(&entry, wb.clone(), &mut journals, &mut seq_counter)
            .unwrap();
        assert!(journals.contains_key(&entry.token));
        assert!(entry.snapshot_path().is_file());

        // Tick 2: healthy WAL frame 1.
        wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(20.0), formula: None });
        write_recovery_checkpoint_owned(&entry, wb.clone(), &mut journals, &mut seq_counter)
            .unwrap();
        assert!(entry.wal_path().is_file());

        // Tick 3: mid-write WAL append failure leaves partial tail before returning Err.
        // Evict the in-memory journal while preserving all previously durable frames.
        wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(30.0), formula: None });
        INJECT_NEXT_WAL_APPEND_PARTIAL_ERR.with(|f| f.set(true));
        let err = write_recovery_checkpoint_owned(
            &entry,
            wb.clone(),
            &mut journals,
            &mut seq_counter,
        );
        assert!(err.is_err(), "injected WAL append error must propagate");
        assert!(
            !journals.contains_key(&entry.token),
            "failed WAL append must evict stale journal entry"
        );
        let check_last_good = || {
            let LoadRecoveryOutcome::Ready(recovered) = load_recovery_workbook(&entry, None).unwrap()
            else { panic!("draft should be recoverable without a password") };
            assert_eq!(recovered.sheet(0).value(0, 0), Value::Number(20.0));
        };
        check_last_good();

        // The first attempt at compaction also fails, after replacing the base.
        let blocked = entry.meta_path().with_extension("meta.tmp");
        std::fs::create_dir(&blocked).unwrap();
        assert!(write_recovery_checkpoint_owned(&entry, wb.clone(), &mut journals, &mut seq_counter).is_err());
        std::fs::remove_dir(blocked).unwrap();
        check_last_good();

        // Tick 4: subsequent checkpoint must write a fresh full base snapshot (not append behind
        // corruption), followed by Tick 5 as a fresh WAL frame — all replayable with 0 data loss!
        let full_before = RECOVERY_FULL_SNAPSHOT_WRITES.load(Ordering::Relaxed);
        wb.sheet_mut(0).set(1, 0, Cell { value: Value::Number(40.0), formula: None });
        write_recovery_checkpoint_owned(&entry, wb.clone(), &mut journals, &mut seq_counter)
            .unwrap();
        assert_eq!(
            RECOVERY_FULL_SNAPSHOT_WRITES.load(Ordering::Relaxed),
            full_before + 1,
            "next tick after WAL append failure must write a fresh full base snapshot"
        );
        assert!(!entry.wal_path().exists());

        wb.sheet_mut(0).set(2, 0, Cell { value: Value::Text("tick5-ok".into()), formula: None });
        write_recovery_checkpoint_owned(&entry, wb.clone(), &mut journals, &mut seq_counter)
            .unwrap();
        assert!(entry.wal_path().is_file());

        // Also verify non-finite CellStyle falls back to full snapshot instead of writing corrupt WAL.
        let bad_sid = wb.styles.intern(sheetcore::style::CellStyle {
            size: f32::NAN,
            ..Default::default()
        });
        wb.sheet_mut(0).set_style(2, 0, bad_sid);
        let full_before_nan = RECOVERY_FULL_SNAPSHOT_WRITES.load(Ordering::Relaxed);
        write_recovery_checkpoint_owned(&entry, wb.clone(), &mut journals, &mut seq_counter)
            .unwrap();
        assert_eq!(
            RECOVERY_FULL_SNAPSHOT_WRITES.load(Ordering::Relaxed),
            full_before_nan + 1,
            "non-finite CellStyle must fall back to full base snapshot"
        );

        let LoadRecoveryOutcome::Ready(replayed) =
            load_recovery_workbook(&entry, None).unwrap()
        else {
            panic!("expected replayable recovery workbook");
        };
        assert_eq!(replayed.sheet(0).value(0, 0), Value::Number(30.0));
        assert_eq!(replayed.sheet(0).value(1, 0), Value::Number(40.0));
        assert_eq!(replayed.sheet(0).value(2, 0), Value::Text("tick5-ok".into()));
        remove_entry(&entry);
    }

    #[test]
    fn backup_center_retire_orders_behind_inflight_save_and_clears_journal_with_sync_fallback() {
        use std::time::{Duration, Instant};

        let _env = TestEnv::new("recovery-backup-retire-ordering");
        let worker = RecoveryWorker::new(None);
        let doc_uid = 61_002u64;
        let entry = build_entry(doc_uid, "restore-race.xlsx", None, false);

        // Seed a non-trivial workbook so the queued Save runs on the worker thread while the UI
        // thread immediately issues `retire(Some(&worker), doc_uid)` (Backup Center restore path).
        let mut stale_wb = Workbook::new_blank();
        for r in 0..400u32 {
            stale_wb.sheet_mut(0).set(
                r,
                0,
                Cell {
                    value: Value::Number(r as f64),
                    formula: None,
                },
            );
        }
        assert!(worker.enqueue_save(entry.clone(), stale_wb, 1));
        // Immediately retire on the UI thread BEFORE the worker finishes Save.
        retire(Some(&worker), doc_uid);

        // Wait for the in-flight Save result, then enqueue a sentinel save for a sibling doc so
        // receiving the sibling's completion proves our FIFO Remove command has already executed!
        let sibling_entry = build_entry(61_003, "sentinel.xlsx", None, false);
        assert!(worker.enqueue_save(sibling_entry.clone(), Workbook::new_blank(), 1));

        let dl = Instant::now() + Duration::from_secs(15);
        let mut saw_target = false;
        let mut saw_sibling = false;
        while !(saw_target && saw_sibling) {
            for r in worker.poll_results() {
                if r.doc_uid == doc_uid {
                    saw_target = true;
                } else if r.doc_uid == 61_003 {
                    saw_sibling = true;
                }
            }
            assert!(Instant::now() < dl, "worker queue timed out");
            std::thread::sleep(Duration::from_millis(2));
        }

        // In-flight Save MUST NOT have resurrected the retired draft on disk!
        assert!(
            !entry.snapshot_path().exists()
                && !entry.wal_path().exists()
                && !entry.meta_path().exists(),
            "retire(Some(worker)) must execute strictly after in-flight Save without resurrecting stale draft"
        );

        // Next save on the restored doc_uid must write a fresh full base snapshot (journal cleared).
        let mut restored_wb = Workbook::new_blank();
        restored_wb.sheet_mut(0).set(0, 0, Cell { value: Value::Text("restored".into()), formula: None });
        let full_before = RECOVERY_FULL_SNAPSHOT_WRITES.load(Ordering::Relaxed);
        assert!(worker.enqueue_save(entry.clone(), restored_wb, 2));
        let dl2 = Instant::now() + Duration::from_secs(15);
        while !worker.poll_results().iter().any(|r| r.doc_uid == doc_uid) {
            assert!(Instant::now() < dl2, "post-restore save timed out");
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(
            RECOVERY_FULL_SNAPSHOT_WRITES.load(Ordering::Relaxed),
            full_before + 1,
            "retire must evict worker journal so post-restore save writes a fresh full base snapshot"
        );
        assert!(entry.snapshot_path().is_file());

        // Sync fallback when `recovery_worker` is `None` still deletes the draft cleanly.
        drop(worker);
        retire(None, doc_uid);
        assert!(
            !entry.snapshot_path().exists()
                && !entry.wal_path().exists()
                && !entry.meta_path().exists(),
            "retire(None) fallback must delete the draft synchronously"
        );
        retire(None, 61_003);
    }

    #[test]
    fn biff8_fallback_to_xlsx_uses_wal_fast_path_and_replays_cleanly() {
        let _env = TestEnv::new("recovery-biff8-fallback-wal");
        let dir = crate::test_env::scratch("recovery-biff8-fallback-wal-src");
        let src_xls = dir.join("macro_like.xls");
        let mut seed = Workbook::new_blank();
        seed.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Number(10.0),
                formula: None,
            },
        );
        sheetcore::xls_write::write(&src_xls, &seed).unwrap();
        let mut wb = sheetcore::xlsx::load(&src_xls).unwrap();
        // Simulate a BIFF8 macro workbook with an unpatchable tab_color edit that forces `.xlsx` fallback.
        wb.has_vba = true;
        wb.load_incomplete = true;
        wb.sheets[0].tab_color = Some([0xAA, 0xBB, 0xCC]);
        wb.sheets[0].tab_color_dirty = true;
        wb.sheet_mut(0).set(
            1,
            0,
            Cell {
                value: Value::Text("fallback-base".into()),
                formula: None,
            },
        );

        let entry = build_entry(61_055, "macro_like.xls", Some(&src_xls), false);
        let mut journals = HashMap::new();
        let mut seq = 0u64;

        let full_before = RECOVERY_FULL_SNAPSHOT_WRITES.load(Ordering::Relaxed);
        let wal_before = RECOVERY_WAL_FRAME_WRITES.load(Ordering::Relaxed);
        write_recovery_checkpoint_owned(&entry, wb.clone(), &mut journals, &mut seq).unwrap();
        assert_eq!(
            RECOVERY_FULL_SNAPSHOT_WRITES.load(Ordering::Relaxed),
            full_before + 1
        );
        let state = journals.get(&entry.token).expect("journal state cached");
        assert_eq!(state.ext, "xlsx", "fallback must record ext=xlsx");
        assert!(recovery_dir().join(format!("{}.xlsx", entry.token)).is_file());
        assert!(!recovery_dir().join(format!("{}.xls", entry.token)).exists());

        // Tick 2: pure cell edit on the live VBA workbook must hit the WAL fast path onto `<token>.xlsx`!
        wb.sheet_mut(0).set(
            2,
            0,
            Cell {
                value: Value::Number(999.5),
                formula: None,
            },
        );
        write_recovery_checkpoint_owned(&entry, wb.clone(), &mut journals, &mut seq).unwrap();
        assert_eq!(
            RECOVERY_FULL_SNAPSHOT_WRITES.load(Ordering::Relaxed),
            full_before + 1,
            "post-fallback cell edit must NOT rewrite a full snapshot"
        );
        assert_eq!(
            RECOVERY_WAL_FRAME_WRITES.load(Ordering::Relaxed),
            wal_before + 1,
            "post-fallback cell edit must append an incremental WAL frame"
        );

        // Verify crash replay loads `<token>.xlsx` + replays `<token>.wal` cleanly.
        let meta_entry = RecoveryEntry::decode_meta(
            &std::fs::read_to_string(entry.meta_path()).unwrap(),
        )
        .unwrap();
        assert_eq!(meta_entry.ext, "xlsx");
        let LoadRecoveryOutcome::Ready(replayed) =
            load_recovery_workbook(&meta_entry, None).unwrap()
        else {
            panic!("expected replayable fallback recovery workbook");
        };
        assert_eq!(
            replayed.sheet(0).value(1, 0),
            Value::Text("fallback-base".into())
        );
        assert_eq!(replayed.sheet(0).value(2, 0), Value::Number(999.5));
        assert_eq!(replayed.sheets[0].tab_color, Some([0xAA, 0xBB, 0xCC]));
        remove_entry(&meta_entry);
    }
}

#[cfg(test)]
mod wal_boundary_tests {
    use super::*;
    use crate::test_env::TestEnv;
    use sheetcore::model::{Cell, Value};

    thread_local! {
        static CAP: std::cell::Cell<u64> = const { std::cell::Cell::new(MAX_WAL_BYTES) };
    }

    pub(super) fn frame_budget() -> u64 {
        CAP.get().min(MAX_WAL_BYTES)
    }

    #[test]
    fn checkpoint_uses_remaining_bytes_and_compacts_without_losing_the_edit() {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                CAP.set(MAX_WAL_BYTES);
            }
        }
        let _env = TestEnv::new("m1-wal-bytes");
        let _reset = Reset;
        for (i, prior, short) in [(0, false, false), (1, false, true), (2, true, false), (3, true, true)] {
            CAP.set(MAX_WAL_BYTES);
            let entry = build_entry(96_700 + i, "月结", None, false);
            let mut w = Workbook::new_blank();
            let mut seq = 0;
            let mut journals = HashMap::new();
            w.sheets[0].set(0, 0, Cell { value: Value::Number(15.0), formula: None });
            write_recovery_checkpoint_owned(&entry, w.clone(), &mut journals, &mut seq).unwrap();
            let first_base = std::fs::read(entry.snapshot_path()).unwrap();
            if prior {
                w.sheets[0].set(0, 0, Cell { value: Value::Number(17.0), formula: None });
                write_recovery_checkpoint_owned(&entry, w.clone(), &mut journals, &mut seq).unwrap();
            }
            let old = std::fs::metadata(entry.wal_path()).map(|m| m.len()).unwrap_or(0);
            assert_eq!(old > 0, prior);
            let text = Value::Text("会计月结".repeat(48).into());
            let mut next = w.clone();
            next.sheets[0].set(1, 0, Cell { value: text.clone(), formula: None });
            let DeltaOutcome::Delta(ops) = recovery_wal::compute_wal_delta(&w, &next) else {
                panic!("此编辑必须走单格增量");
            };
            let delta = recovery_wal::encode_wal_frame(1, 1, [0; 32], &ops).unwrap().len() as u64;
            CAP.set(old + delta - u64::from(short));
            write_recovery_checkpoint_owned(&entry, next, &mut journals, &mut seq).unwrap();
            let new = std::fs::metadata(entry.wal_path()).map(|m| m.len()).unwrap_or(0);
            let base_changed = first_base != std::fs::read(entry.snapshot_path()).unwrap();
            eprintln!(
                "prior={prior} short={short} limit={} old={old} delta={delta} after={new} base_changed={base_changed}",
                frame_budget()
            );
            assert_eq!(base_changed, short);
            assert_eq!(new, if short { 0 } else { old + delta });
            let LoadRecoveryOutcome::Ready(after) = load_recovery_workbook(&entry, None).unwrap() else {
                panic!("需能直接重开合成恢复稿");
            };
            assert_eq!(after.sheets[0].value(0, 0), w.sheets[0].value(0, 0));
            assert_eq!(after.sheets[0].value(1, 0), text);
        }
    }
}

#[cfg(test)]
#[cfg(windows)]
mod m3_draft_handoff {
    use super::*;
    use crate::test_env::FixtureSheets as _;
    use crate::test_env::TestEnv;
    use sheetcore::{Cell, Value};
    use std::{fs, os::windows::fs::OpenOptionsExt};

    fn orphan(doc: u64) -> RecoveryEntry {
        RecoveryEntry {
            token: make_token(0, doc),
            pid: 0,
            ..build_entry(doc, "月末金额", None, false)
        }
    }

    fn book(n: f64) -> Workbook {
        let mut b = Workbook::new_blank();
        put(&mut b, n);
        b
    }

    fn put(b: &mut Workbook, n: f64) {
        b.fixture_sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Number(n),
                formula: None,
            },
        );
    }

    fn reopen(e: &RecoveryEntry) -> Value {
        let LoadRecoveryOutcome::Ready(w) = load_recovery_workbook(e, None).unwrap() else {
            panic!("not an ordinary draft")
        };
        w.sheets[0].value(0, 0)
    }

    fn epoch(e: &RecoveryEntry) -> Option<u64> {
        // Independent check on the written index. Absence is valid only for a legacy index.
        let raw = fs::read_to_string(e.meta_path()).unwrap();
        let mut fields = raw.lines().filter_map(|line| line.strip_prefix("wal_epoch="));
        let epoch = fields.next().map(|field| field.parse::<u64>().unwrap());
        assert!(fields.next().is_none());
        epoch
    }

    fn handoff(src: &RecoveryEntry, dst: &RecoveryEntry, expected: f64, busy: bool, failed: &mut Vec<String>) {
        let generation = epoch(src);
        let prior_index = fs::read(src.meta_path()).unwrap();
        let prior_wal = fs::read(src.wal_path()).ok();
        let prior_base = fs::read(src.snapshot_path()).unwrap();
        assert_eq!(reopen(src), Value::Number(expected));
        if busy {
            let guard = fs::File::options()
                .read(true)
                .share_mode(0)
                .open(src.meta_path())
                .unwrap();
            assert!(fs::read(src.meta_path()).is_err());
            let result = publish_successor(src, 0, dst.doc_uid);
            drop(guard);
            if result.is_ok() {
                failed.push(format!(
                    "uid={} WAL={} busy index accepted; epoch/value {generation:?}/{expected} -> {:?}/{:?}",
                    src.doc_uid,
                    prior_wal.is_some(),
                    epoch(dst),
                    reopen(dst),
                ));
                return;
            }
            assert!(!dst.meta_path().exists() && !dst.wal_path().exists() && !dst.snapshot_path().exists());
            assert_eq!(fs::read(src.meta_path()).unwrap(), prior_index);
            assert_eq!(fs::read(src.wal_path()).ok(), prior_wal);
            assert_eq!(fs::read(src.snapshot_path()).unwrap(), prior_base);
            assert_eq!(reopen(src), Value::Number(expected));
        }
        publish_successor(src, 0, dst.doc_uid).unwrap();
        assert_eq!(
            epoch(dst),
            generation,
            "handoff must preserve the exact index generation"
        );
        assert_eq!(reopen(dst), Value::Number(expected));
        assert_eq!(fs::read(dst.wal_path()).ok(), prior_wal);
        assert_eq!(fs::read(dst.snapshot_path()).unwrap(), prior_base);
        assert_eq!(
            reopen(src),
            Value::Number(expected),
            "retirement belongs to UI acceptance"
        );
    }

    #[test]
    fn stale_wal_783_requires_a_readable_source_index_in_the_full_natural_matrix() {
        let _env = TestEnv::new("m3-783-natural");
        let mut failed = Vec::new();
        assert_eq!(
            MAX_WAL_FRAMES, 32,
            "revisit the 15 -> 47 boundary case if this changes"
        );
        for bits in [7, 3, 5, 6, 0, 1, 2, 4_u64] {
            let equal = bits & 1 != 0;
            let retain_old_wal = bits & 2 != 0;
            let busy = bits & 4 != 0;
            let src = orphan(1100 + bits);
            let dst = orphan(1200 + bits);
            let mut journals = HashMap::new();
            let mut seq = 0;
            let mut w = book(15.);
            write_recovery_checkpoint_owned(&src, w.clone(), &mut journals, &mut seq).unwrap();
            let initial = fs::read(src.snapshot_path()).unwrap();
            for i in 1..=MAX_WAL_FRAMES {
                put(&mut w, 15. + i as f64);
                write_recovery_checkpoint_owned(&src, w.clone(), &mut journals, &mut seq).unwrap();
            }
            assert_eq!(reopen(&src), Value::Number(47.));
            assert_eq!(epoch(&src), Some(1));
            let guard = retain_old_wal.then(|| {
                fs::File::options()
                    .read(true)
                    .share_mode(3)
                    .open(src.wal_path())
                    .unwrap()
            });
            let current = if equal { 15. } else { 16. };
            put(&mut w, current);
            write_recovery_checkpoint_owned(&src, w, &mut journals, &mut seq).unwrap();
            drop(guard);
            assert_eq!(
                fs::read(src.snapshot_path()).unwrap() == initial,
                equal,
                "wrong setup {bits}"
            );
            assert_eq!(src.wal_path().is_file(), retain_old_wal);
            assert_eq!(epoch(&src), Some(2));
            println!("M3-783 natural same_base={equal} old_log={retain_old_wal} busy={busy} amount={current}");
            handoff(&src, &dst, current, busy, &mut failed);
        }
        assert!(failed.is_empty(), "{failed:?}");
    }

    #[test]
    fn normal_or_stale_delta_783_and_a_real_legacy_index_are_distinct() {
        let _env = TestEnv::new("m3-783-short");
        let mut failed = Vec::new();
        for bits in [3, 0, 1, 2_u64] {
            let stale = bits & 1 != 0;
            let src = orphan(1300 + bits);
            let mut journals = HashMap::new();
            let mut seq = 0;
            let mut w = book(11.);
            write_recovery_checkpoint_owned(&src, w.clone(), &mut journals, &mut seq).unwrap();
            let before = fs::read(src.snapshot_path()).unwrap();
            put(&mut w, 22.);
            write_recovery_checkpoint_owned(&src, w.clone(), &mut journals, &mut seq).unwrap();
            assert_eq!(reopen(&src), Value::Number(22.));
            if stale {
                let held = fs::File::options()
                    .read(true)
                    .share_mode(3)
                    .open(src.wal_path())
                    .unwrap();
                journals.clear();
                put(&mut w, 11.);
                write_recovery_checkpoint_owned(&src, w, &mut journals, &mut seq).unwrap();
                drop(held);
            }
            assert_eq!(fs::read(src.snapshot_path()).unwrap(), before);
            assert!(src.wal_path().is_file());
            assert_eq!(epoch(&src), Some(if stale { 2 } else { 1 }));
            handoff(
                &src,
                &orphan(1400 + bits),
                if stale { 11. } else { 22. },
                bits & 2 != 0,
                &mut failed,
            );
        }
        let legacy = orphan(1500);
        write_recovery_snapshot(&legacy, &book(99.)).unwrap();
        assert!(legacy.meta_path().is_file() && !legacy.wal_path().exists());
        assert_eq!(epoch(&legacy), None);
        handoff(&legacy, &orphan(1501), 99., false, &mut failed);
        assert!(failed.is_empty(), "{failed:?}");
    }

    #[test]
    fn read_and_export_783_must_not_replay_a_stale_frame_while_the_index_is_unreadable() {
        let env = TestEnv::new("m3-783-index");
        let src = orphan(1600);
        let mut journals = HashMap::new();
        let mut seq = 0;
        let base = book(11.);
        write_recovery_checkpoint_owned(&src, base.clone(), &mut journals, &mut seq).unwrap();
        let mut next = base.clone();
        put(&mut next, 22.);
        write_recovery_checkpoint_owned(&src, next, &mut journals, &mut seq).unwrap();
        let held = fs::File::options()
            .read(true)
            .share_mode(3)
            .open(src.wal_path())
            .unwrap();
        journals.clear();
        write_recovery_checkpoint_owned(&src, base, &mut journals, &mut seq).unwrap();
        drop(held);
        assert!(src.wal_path().is_file());
        assert_eq!(reopen(&src), Value::Number(11.));
        let target = env.path("copy.xlsx");
        let guard = fs::File::options()
            .read(true)
            .share_mode(0)
            .open(src.meta_path())
            .unwrap();
        assert!(load_recovery_workbook(&src, None).is_err());
        assert!(export_crash_draft_if_wal(&src.snapshot_path(), &target).is_err());
        assert!(!target.exists());
        let dst = orphan(1601);
        assert!(adopt_draft(&src, 0, dst.doc_uid).is_err());
        drop(guard);
        assert_eq!(reopen(&src), Value::Number(11.));
        adopt_draft(&src, 0, dst.doc_uid).unwrap();
        assert!(!src.meta_path().exists());
        assert_eq!(reopen(&dst), Value::Number(11.));
    }

    #[test]
    fn unknown_783_generation_or_frame_version_is_not_a_plain_snapshot() {
        let env = TestEnv::new("m3-783-newer");
        let src = orphan(2100);
        let mut journals = HashMap::new();
        let mut seq = 0;
        let mut baseline = Workbook::new_blank();
        for n in [11., 22.] {
            put(&mut baseline, n);
            write_recovery_checkpoint_owned(&src, baseline.clone(), &mut journals, &mut seq).unwrap();
        }
        let base = fs::read(src.snapshot_path()).unwrap();
        let index = fs::read_to_string(src.meta_path()).unwrap();
        let wal = fs::read(src.wal_path()).unwrap();
        assert_eq!(reopen(&src), Value::Number(22.));
        let export = env.path("copy.xlsx");
        let mut future = wal.clone();
        future[8..12].copy_from_slice(&(recovery_wal::WAL_VERSION + 1).to_le_bytes());
        let absent = index.replace("wal_epoch=1\n", "");
        assert_ne!(absent, index);
        for (raw, delta) in [(&index, &future), (&absent, &wal)] {
            fs::write(src.meta_path(), raw).unwrap();
            fs::write(src.wal_path(), delta).unwrap();
            assert!(load_recovery_workbook(&src, None).is_err());
            assert!(export_crash_draft_if_wal(&src.snapshot_path(), &export).is_err());
            assert!(!export.exists());
            assert_eq!(fs::read(src.snapshot_path()).unwrap(), base);
            assert_eq!(fs::read_to_string(src.meta_path()).unwrap(), *raw);
            assert_eq!(fs::read(src.wal_path()).unwrap(), *delta);
        }
        fs::write(src.meta_path(), index).unwrap();
        fs::write(src.wal_path(), wal).unwrap();
        assert_eq!(reopen(&src), Value::Number(22.));
        assert!(export_crash_draft_if_wal(&src.snapshot_path(), &export).unwrap());
        assert_eq!(
            sheetcore::xlsx::load(&export).unwrap().sheet(0).value(0, 0),
            Value::Number(22.)
        );
    }

    #[test]
    fn handoff_783_checks_source_generation_and_never_overwrites_an_existing_target() {
        let _env = TestEnv::new("m3-swap-783");
        let src = orphan(2010);
        let dst = orphan(2011);
        let mut journals = HashMap::new();
        let mut seq = 0;
        let mut baseline = Workbook::new_blank();
        for n in [11., 22.] {
            put(&mut baseline, n);
            write_recovery_checkpoint_owned(&src, baseline.clone(), &mut journals, &mut seq).unwrap();
        }
        assert_eq!(reopen(&src), Value::Number(22.));
        let first = ObservedIndex::for_entry(&src).unwrap();
        let initial = fs::read_to_string(src.meta_path()).unwrap();
        assert_eq!(epoch(&src), Some(1));
        for invalid in ["0", "abc", "2\nwal_epoch=1"] {
            let raw = initial.replace("wal_epoch=1", &format!("wal_epoch={invalid}"));
            fs::write(src.meta_path(), raw).unwrap();
            assert!(load_recovery_workbook(&src, None).is_err());
            assert!(publish_successor(&src, 0, dst.doc_uid).is_err());
            assert!(!dst.meta_path().exists() && !dst.snapshot_path().exists());
        }
        fs::write(src.meta_path(), initial).unwrap();
        journals.clear();
        write_recovery_checkpoint_owned(&src, book(33.), &mut journals, &mut seq).unwrap();
        assert_eq!(epoch(&src), Some(2));
        let mut wrong = src.clone();
        wrong.backup_draft_id = Some(888);
        assert!(publish_successor(&wrong, 0, dst.doc_uid).is_err());
        assert!(!dst.meta_path().exists() && !dst.snapshot_path().exists());
        assert!(publish_observed(&src, &first, 0, dst.doc_uid).is_err());
        assert!(!dst.meta_path().exists() && !dst.wal_path().exists() && !dst.snapshot_path().exists());
        assert_eq!(reopen(&src), Value::Number(33.));

        for occupied in [
            dst.meta_path(),
            dst.wal_path(),
            dst.snapshot_path(),
            dst.snapshot_path().with_extension("xlsm"),
            dst.snapshot_path().with_extension("xls"),
            WalBase::path(&dst.snapshot_path(), 2),
        ] {
            fs::write(&occupied, b"prior").unwrap();
            assert!(publish_successor(&src, 0, dst.doc_uid).is_err());
            assert_eq!(fs::read(&occupied).unwrap(), b"prior");
            fs::remove_file(occupied).unwrap();
            assert_eq!(reopen(&src), Value::Number(33.));
            assert!(!dst.meta_path().exists() && !dst.snapshot_path().exists() && !dst.wal_path().exists());
        }
        publish_successor(&src, 0, dst.doc_uid).unwrap();
        assert_eq!(reopen(&dst), Value::Number(33.));
    }

    #[test]
    fn orphan_783_unknown_log_type_is_not_the_same_as_no_log() {
        let env = TestEnv::new("m3-kind-783");
        let src = orphan(2020);
        let mut journals = HashMap::new();
        let mut seq = 0;
        write_recovery_checkpoint_owned(&src, book(51.), &mut journals, &mut seq).unwrap();
        assert!(!src.wal_path().exists());
        fs::create_dir(src.wal_path()).unwrap();
        let dst = env.path("not-exported.xlsx");
        assert!(export_crash_draft_if_wal(&src.snapshot_path(), &dst).is_err());
        assert!(load_recovery_workbook(&src, None).is_err());
        assert!(publish_successor(&src, 0, 2021).is_err());
        assert!(!dst.exists());
        fs::remove_dir(src.wal_path()).unwrap();
        assert_eq!(reopen(&src), Value::Number(51.));
        assert!(!export_crash_draft_if_wal(&src.snapshot_path(), &dst).unwrap());
    }
}

#[cfg(test)]
mod m3_orphan_scan {
    use super::*;
    use crate::test_env::FixtureSheets as _;
    use crate::test_env::TestEnv;
    use sheetcore::{Cell, Value};
    use std::{fs, io, path::Path};

    fn amount(w: &mut Workbook, n: f64) {
        w.fixture_sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Number(n),
                formula: None,
            },
        );
    }

    fn seed(doc: u64) -> RecoveryEntry {
        // Arbitrary synthetic owner, never queried through an OS handle.
        let owner = 44_321;
        let e = RecoveryEntry {
            token: make_token(owner, doc),
            pid: owner,
            ..build_entry(doc, "账目", None, false)
        };
        let mut w = Workbook::new_blank();
        let mut journals = HashMap::new();
        let mut seq = 0;
        for n in [11., 22.] {
            amount(&mut w, n);
            write_recovery_checkpoint_owned(&e, w.clone(), &mut journals, &mut seq).unwrap();
        }
        assert!(e.wal_path().is_file());
        e
    }

    fn metadata(path: &Path) -> io::Result<bool> {
        match fs::metadata(path) {
            Ok(m) if m.is_file() => Ok(true),
            Ok(_) => Err(io::ErrorKind::InvalidData.into()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err),
        }
    }

    fn assert_22(e: &RecoveryEntry) {
        let LoadRecoveryOutcome::Ready(w) = load_recovery_workbook(e, None).unwrap() else {
            panic!("expected plain draft")
        };
        assert_eq!(w.sheets[0].value(0, 0), Value::Number(22.));
    }

    #[test]
    fn orphan_772_unknown_or_live_owner_preserves_stage_and_prior_epoch_until_confirmed_exit() {
        let _env = TestEnv::new("m3-scan-772");
        let e = seed(1700);
        let stage = recovery_dir().join(format!("{}.draft-0123456789abcdef.xlsx", e.token));
        let current = e.snapshot_path();
        let saved = WalBase::path(&current, 1);
        let old = fs::read(&current).unwrap();
        fs::write(&saved, &old).unwrap();
        fs::write(&stage, b"not published").unwrap();
        let mut ahead = Workbook::new_blank();
        amount(&mut ahead, 33.);
        let fresh = recovery_dir().join("new-unpublished.xlsx");
        sheetcore::xlsx::save_atomic(&fresh, &ahead).unwrap();
        let swapped = fs::read(&fresh).unwrap();
        assert_ne!(old, swapped);
        fs::write(&current, &swapped).unwrap();
        for unknown in [true, false] {
            let mut checked = 0;
            let result = scan_orphaned_entries_with(
                |candidate| {
                    assert_eq!(candidate.token, e.token);
                    checked += 1;
                    if unknown {
                        Err(io::ErrorKind::PermissionDenied.into())
                    } else {
                        Ok(true)
                    }
                },
                metadata,
            );
            assert!(checked > 0);
            assert!(result.is_empty());
            assert_eq!(fs::read(&stage).unwrap(), b"not published");
            assert_eq!(fs::read(&saved).unwrap(), old);
            assert_eq!(fs::read(&current).unwrap(), swapped);
        }
        let found = scan_orphaned_entries_with(|_| Ok(false), metadata);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].token, e.token);
        assert!(!stage.exists() && !saved.exists());
        assert_eq!(fs::read(&current).unwrap(), old);
        assert_22(&found[0]);
    }

    #[test]
    fn orphan_775_unknown_snapshot_or_wal_base_attributes_preserve_the_entire_chain() {
        let _env = TestEnv::new("m3-scan-775");
        let e = seed(1800);
        let snapshot = e.snapshot_path();
        let meta = fs::read(e.meta_path()).unwrap();
        let wal = fs::read(e.wal_path()).unwrap();
        let base = fs::read(&snapshot).unwrap();
        let saved = WalBase::path(&snapshot, 1);
        let log_path = e.wal_path();
        for key in [&snapshot, &saved, &log_path] {
            let mut observed = false;
            let result = scan_orphaned_entries_with(
                |_| Ok(false),
                |p| {
                    if p == key {
                        observed = true;
                        Err(io::ErrorKind::PermissionDenied.into())
                    } else {
                        metadata(p)
                    }
                },
            );
            assert!(observed && result.is_empty());
            assert_eq!(fs::read(e.meta_path()).unwrap(), meta);
            assert_eq!(fs::read(e.wal_path()).unwrap(), wal);
            assert_eq!(fs::read(&snapshot).unwrap(), base);
        }
        let unknown = String::from_utf8(meta.clone())
            .unwrap()
            .replace("ext=xlsx", "ext=future");
        assert_ne!(unknown.as_bytes(), meta);
        fs::write(e.meta_path(), &unknown).unwrap();
        assert!(scan_orphaned_entries_with(|_| Ok(false), metadata).is_empty());
        assert_eq!(fs::read(e.meta_path()).unwrap(), unknown.as_bytes());
        assert_eq!(fs::read(e.wal_path()).unwrap(), wal);
        assert_eq!(fs::read(&snapshot).unwrap(), base);
        fs::write(e.meta_path(), &meta).unwrap();
        let normal = scan_orphaned_entries_with(|_| Ok(false), metadata);
        assert_eq!(normal.len(), 1);
        assert_22(&normal[0]);
        fs::remove_file(&snapshot).unwrap();
        assert!(scan_orphaned_entries_with(|_| Ok(false), metadata).is_empty());
        assert!(!e.meta_path().exists() && !e.wal_path().exists());
    }
}

#[cfg(test)]
mod m3_o09 {
    use super::{
        LoadRecoveryOutcome, RecoveryEntry, build_entry, load_recovery_workbook,
        write_recovery_checkpoint_owned,
    };
    use crate::test_env::{FixtureSheets, TestEnv};
    use sheetcore::backup::recovery_wal::{DeltaOutcome, compute_wal_delta};
    use sheetcore::{Cell, CellRef, Value, Workbook, xlsx};
    use std::collections::HashMap;
    use std::sync::Arc;

    fn number(n: f64) -> Cell {
        Cell {
            value: Value::Number(n),
            formula: None,
        }
    }
    fn reopen(e: &RecoveryEntry) -> Workbook {
        let LoadRecoveryOutcome::Ready(w) = load_recovery_workbook(e, None).unwrap() else {
            panic!("plain fixture expected")
        };
        w
    }

    #[test]
    fn checkpoint_after_compression_undo_restores_dispimg_bytes_and_neighbour_amount() {
        use sheetcore::workbook_slim::{
            CompressedMediaResult, MediaRefKind, SlimOptions, analyze_workbook_with_disk, build_slim_intent,
        };
        let env = TestEnv::new("o09-dispimg");
        let png = |n| {
            let mut cur = std::io::Cursor::new(Vec::new());
            image::RgbImage::from_pixel(n, n, image::Rgb([42u8, 51, 8]))
                .write_to(&mut cur, image::ImageFormat::Png)
                .unwrap();
            Arc::new(cur.into_inner())
        };
        let (big, small) = (png(320), png(24));
        let id = "ID_LIVE_1";
        let path = env.path("photo.xlsx");
        let mut original = Workbook::new_blank();
        original.cell_images.insert(
            id.into(),
            sheetcore::cell_images::CellImage {
                data: big.clone(),
                ext: "png".into(),
                alt: "sample".into(),
                width: 320,
                height: 320,
            },
        );
        original.cell_image_catalog.insert(id.into());
        original.fixture_sheet_mut(0).set(
            0,
            5,
            Cell {
                value: Value::Empty,
                formula: Some("=DISPIMG(\"ID_LIVE_1\",1)".into()),
            },
        );
        xlsx::save_atomic(&path, &original).unwrap();
        let mut w = xlsx::load(&path).unwrap();
        let opts = SlimOptions {
            clean_ghost_ranges: false,
            clean_broken_names: false,
            clean_unreferenced_names: false,
            clean_styles: false,
            compress_images: true,
            dedup_media: false,
            clean_orphan_cell_images: false,
            ..Default::default()
        };
        let media = CompressedMediaResult {
            kind: MediaRefKind::CellImage { id: id.into() },
            original_bytes: big.clone(),
            new_bytes: small.clone(),
            new_ext: "png".into(),
            new_width: Some(24),
            new_height: Some(24),
            was_compressed: true,
            was_deduplicated: false,
        };
        let plan = build_slim_intent(&w, &analyze_workbook_with_disk(&w), &opts, &[media]);
        let tx = sheetcore::tx::WorkbookTx::execute_with_label(
            &mut w,
            sheetcore::tx::TxIntent::WorkbookSlim(Box::new(plan)),
            Some("工作簿瘦身".into()),
            (0, 0, 0),
        )
        .unwrap();
        let mut undo = sheetcore::undo::UndoStack::new();
        undo.push_tx(tx);
        assert_eq!(w.cell_images[id].data, small);
        let compressed = w.clone();
        assert!(undo.undo_workbook(&mut w, |_, _, _, _| true).is_some());
        assert_eq!(w.cell_images[id].data, big);
        assert_eq!(w.cell_image_catalog, compressed.cell_image_catalog);
        let mut observations = Vec::new();
        for (i, amount) in [false, true].into_iter().enumerate() {
            let mut seq = 0;
            let mut journals = HashMap::new();
            let e = build_entry(390 + i as u64, "unchanged-id", None, false);
            write_recovery_checkpoint_owned(&e, compressed.clone(), &mut journals, &mut seq).unwrap();
            assert_eq!(reopen(&e).cell_images[id].data, small);
            let mut next = w.clone();
            if amount {
                next.fixture_sheet_mut(0).set(0, 0, number(99.));
            }
            let full = matches!(compute_wal_delta(&compressed, &next), DeltaOutcome::FullSnapshot);
            write_recovery_checkpoint_owned(&e, next.clone(), &mut journals, &mut seq).unwrap();
            let got = reopen(&e);
            let full_entry = build_entry(395 + i as u64, "independent", None, false);
            write_recovery_checkpoint_owned(&full_entry, next, &mut HashMap::new(), &mut seq).unwrap();
            assert_eq!(reopen(&full_entry).cell_images[id].data, big);
            assert_eq!(
                got.sheet(0).value(0, 0),
                if amount { Value::Number(99.) } else { Value::Empty }
            );
            observations.push((full, got.cell_images[id].data == big));
        }
        assert_eq!(observations, [(true, true), (true, true)]);
    }

    // Keep a valid amount delta in front of a full media replacement. A failed
    // publication must preserve the original old-image + WAL pairing and support retry.
    #[cfg(windows)]
    #[test]
    fn wal_766_failed_native_rebind_with_live_frames_keeps_prior_epoch_and_retries() {
        use crate::data_reorder::vm05;
        use std::os::windows::fs::OpenOptionsExt;
        let env = TestEnv::new("o09-epoch");
        let path = env.path("prior-rows.xlsx");
        let mut w = vm05::source(&path, vm05::Seed::Rows);
        let e = build_entry(407, "binding boundary", None, false);
        let mut seq = 0;
        let mut journals = HashMap::new();
        write_recovery_checkpoint_owned(&e, w.clone(), &mut journals, &mut seq).unwrap();
        w.fixture_sheet_mut(0).set(0, 2, number(42.));
        w.dirty = true;
        write_recovery_checkpoint_owned(&e, w.clone(), &mut journals, &mut seq).unwrap();
        let old_meta = std::fs::read(e.meta_path()).unwrap();
        let old_wal = std::fs::read(e.wal_path()).unwrap();
        let old_base = std::fs::read(e.snapshot_path()).unwrap();
        assert!(!old_wal.is_empty());
        let check = |v, ids: [usize; 3]| {
            let back = reopen(&e);
            assert_eq!(back.sheet(0).value(0, 2), Value::Number(v));
            let actual = [0u32, 1, 2].map(|r| vm05::rgb(&e.snapshot_path(), &back, 0, r, 0));
            assert_eq!(actual, ids.map(vm05::rgb_for));
        };
        check(42., [0, 1, 2]);
        let sh = w.fixture_sheet_mut(0);
        sh.rich_vm.insert(CellRef::new(0, 0), 2);
        sh.rich_vm.insert(CellRef::new(1, 0), 1);
        sh.set(0, 2, number(99.));
        sh.edited = true;
        let pin = std::fs::File::options()
            .read(true)
            .share_mode(1)
            .open(e.meta_path())
            .unwrap();
        let failed = write_recovery_checkpoint_owned(&e, w.clone(), &mut journals, &mut seq);
        drop(pin);
        assert!(
            failed.is_err(),
            "unrepresentable image edit was incorrectly accepted as a value frame"
        );
        assert!(!journals.contains_key(&e.token));
        assert_eq!(std::fs::read(e.meta_path()).unwrap(), old_meta);
        assert_eq!(std::fs::read(e.wal_path()).unwrap(), old_wal);
        assert_eq!(std::fs::read(e.snapshot_path()).unwrap(), old_base);
        check(42., [0, 1, 2]);
        write_recovery_checkpoint_owned(&e, w, &mut journals, &mut seq).unwrap();
        assert!(!e.wal_path().try_exists().unwrap());
        assert_ne!(std::fs::read(e.meta_path()).unwrap(), old_meta);
        check(99., [1, 0, 2]);
    }

    // Independent O09/M2 interaction. The same placeholders can point to different photographs
    // without changing the text, formula, style or page revision.
    #[test]
    fn checkpoint_after_native_binding_change_reopens_the_bound_photos_in_slot_order() {
        use crate::data_reorder::vm05;
        let env = TestEnv::new("o09-native");
        let path = env.path("rows.xlsx");
        let before = vm05::source(&path, vm05::Seed::Rows);
        let mut observations = Vec::new();
        for (i, changed) in [false, true, true].into_iter().enumerate() {
            let e = build_entry(401 + i as u64, "native", None, false);
            let mut seq = 0;
            let mut journals = HashMap::new();
            write_recovery_checkpoint_owned(&e, before.clone(), &mut journals, &mut seq).unwrap();
            let mut after = before.clone();
            if changed {
                let sh = after.fixture_sheet_mut(0);
                sh.rich_vm.insert(CellRef::new(0, 0), 2);
                sh.rich_vm.insert(CellRef::new(1, 0), 1);
                sh.edited = true;
                assert_eq!(sh.cell_version(), before.sheet(0).cell_version());
            }
            if i != 1 {
                after.fixture_sheet_mut(0).set(0, 2, number(99.));
            }
            after.dirty = true;
            let decision = compute_wal_delta(&before, &after);
            let correct_kind = if changed {
                matches!(decision, DeltaOutcome::FullSnapshot)
            } else {
                matches!(decision, DeltaOutcome::Delta(_))
            };
            write_recovery_checkpoint_owned(&e, after, &mut journals, &mut seq).unwrap();
            let got = reopen(&e);
            let colors = [0u32, 1, 2].map(|r| vm05::rgb(&e.snapshot_path(), &got, 0, r, 0));
            let expected = (if changed { [1, 0, 2] } else { [0, 1, 2] }).map(vm05::rgb_for);
            assert_eq!(
                got.sheet(0).value(0, 2),
                if i == 1 { Value::Empty } else { Value::Number(99.) }
            );
            observations.push((correct_kind, colors == expected));
        }
        assert_eq!(observations, [(true, true); 3]);
    }
}

#[cfg(all(test, windows))]
#[test]
fn o13_held_wal_during_clear_all_retires_only_completed_owners() {
    use crate::{
        SheetApp,
        backup_center::{BackupHostEffect, types::CrashDraftItem},
        test_env::{FixtureSheets, TestEnv},
    };
    use eframe::egui;
    use std::os::windows::fs::OpenOptionsExt;
    let env = TestEnv::new("o13-wal-busy");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.app.autosave = false;
    app.app.prefs.autorecover = false;
    app.app.prefs.backup_enabled = false;
    let mut seq = 0;
    let mut journals = HashMap::new();
    let mut wb = Workbook::new_blank();
    let mut amount = |v: f64| {
        wb.fixture_sheet_mut(0).set(
            0,
            0,
            sheetcore::Cell {
                value: sheetcore::Value::Number(v),
                formula: None,
            },
        );
        wb.clone()
    };
    let draft = |uid: u64| {
        let mut e = build_entry(uid, "claim", None, false);
        e.pid = 0;
        e.token = make_token(0, uid);
        e
    };
    let locked = draft(43);
    let easy = draft(430);
    let unchosen = draft(4300);
    write_recovery_checkpoint_owned(&locked, amount(5.), &mut journals, &mut seq).unwrap();
    write_recovery_checkpoint_owned(&locked, amount(8.), &mut journals, &mut seq).unwrap();
    write_recovery_snapshot(&easy, &amount(2.)).unwrap();
    write_recovery_snapshot(&unchosen, &amount(3.)).unwrap();
    let data =
        || [locked.meta_path(), locked.snapshot_path(), locked.wal_path()].map(|p| std::fs::read(p).unwrap());
    let before = data();
    assert!(!before[2].is_empty());
    let unknown = locked.meta_path().with_extension("draft-keep.xlsx");
    std::fs::write(&unknown, b"unowned").unwrap();
    let item = |e: &RecoveryEntry| CrashDraftItem {
        token: e.token.clone(),
        ext: e.ext.clone(),
        title: e.title.clone(),
        saved_unix_secs: e.saved_unix_secs,
        backup_draft_id: e.backup_draft_id,
        original_path: e.original_path.clone(),
        ..Default::default()
    };
    app.app.recovery_orphans = vec![easy.clone(), locked.clone()];
    let pin = std::fs::File::options()
        .read(true)
        .share_mode(3)
        .open(locked.wal_path())
        .unwrap();
    app.apply_backup_host_effects(
        &ctx,
        vec![BackupHostEffect::ClearAllCrashDrafts(vec![
            item(&easy),
            item(&locked),
        ])],
    );
    drop(pin);
    assert!(!easy.snapshot_path().exists() && !easy.meta_path().exists());
    assert_eq!(app.app.recovery_orphans, vec![locked.clone()]);
    assert_eq!(data(), before);
    assert!(
        app.app
            .backup_center
            .last_feedback_for_test()
            .is_some_and(|(_, error)| error)
    );
    let LoadRecoveryOutcome::Ready(check) = load_recovery_workbook(&locked, None).unwrap() else {
        panic!()
    };
    assert_eq!(check.sheet(0).value(0, 0), sheetcore::Value::Number(8.));
    drop(check);
    // Stale bulk confirmation is still refused after the successful sibling goes away.
    app.apply_backup_host_effects(
        &ctx,
        vec![BackupHostEffect::ClearAllCrashDrafts(vec![
            item(&easy),
            item(&locked),
        ])],
    );
    assert_eq!(data(), before);
    app.apply_backup_host_effects(
        &ctx,
        vec![BackupHostEffect::ClearAllCrashDrafts(vec![item(&locked)])],
    );
    assert!(!locked.meta_path().exists() && !locked.snapshot_path().exists() && !locked.wal_path().exists());
    assert!(unchosen.meta_path().is_file() && unchosen.snapshot_path().is_file());
    assert_eq!(std::fs::read(&unknown).unwrap(), b"unowned");
}

#[cfg(test)]
fn o13_window_discard_case(pin_draft: bool, edit: bool, abort: bool) {
    use crate::{SheetApp, test_env::TestEnv};
    use eframe::egui::{
        self,
        accesskit::{Action, ActionRequest, Role},
    };
    use std::time::{Duration, Instant};
    let env = TestEnv::new("o13-close");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.has_open_workbook = true;
    app.workspace.show_start = false;
    app.app.autosave = false;
    app.app.prefs.autorecover = true;
    app.app.prefs.autorecover_secs = 10;
    app.app.prefs.backup_enabled = false;
    app.doc.collab.auto_share = false;
    let uid = app.doc_uid;
    let e = build_entry(uid, "held", None, false);
    assert!(e.snapshot_path().starts_with(env.profile()));
    let dispatch = |a: &mut SheetApp, val: &str| {
        crate::audit_history_tests::type_in(a, 0, 0, val);
        a.app.recovery_last_tick = Instant::now() - Duration::from_secs(600);
        a.tick_recovery(&ctx);
        assert_eq!(a.app.recovery_inflight_gen.get(&uid), Some(&a.doc_gen));
    };
    dispatch(&mut app, "42");
    let deadline = Instant::now() + Duration::from_secs(15);
    while app.app.recovery_saved_gen.get(&uid) != Some(&app.doc_gen) {
        assert!(Instant::now() < deadline);
        app.tick_recovery(&ctx);
        std::thread::sleep(Duration::from_millis(3));
    }
    assert_eq!(
        sheetcore::xlsx::load(&e.snapshot_path())
            .unwrap()
            .sheet(0)
            .value(0, 0),
        sheetcore::Value::Number(42.)
    );
    let (ready, entered) = mpsc::channel();
    let (release, hold) = mpsc::channel();
    assert!(
        app.app
            .recovery_worker
            .as_ref()
            .unwrap()
            .tx
            .send(WorkerCmd::HoldForDiscard(ready, hold))
            .is_ok()
    );
    entered.recv_timeout(Duration::from_secs(5)).unwrap();
    dispatch(&mut app, "84");

    let raw = || egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(980., 720.),
        )),
        ..Default::default()
    };
    let mut close = raw();
    close
        .viewports
        .get_mut(&egui::ViewportId::ROOT)
        .unwrap()
        .events
        .push(egui::ViewportEvent::Close);
    let cancelled = ctx.run(close, |c| app.commit_edit_before_close(c));
    assert!(
        cancelled.viewport_output[&egui::ViewportId::ROOT]
            .commands
            .contains(&egui::ViewportCommand::CancelClose)
    );
    let _ = ctx.run(raw(), |c| app.advance_save_and_exit(c));
    assert_eq!(app.workspace.tab_close_confirm, Some(uid));
    let _ = ctx.run(raw(), |c| app.tab_close_confirm_dialog(c));
    let nodes = ctx
        .run(raw(), |c| app.tab_close_confirm_dialog(c))
        .platform_output
        .accesskit_update
        .unwrap()
        .nodes;
    let target = nodes
        .iter()
        .find(|(_, n)| {
            n.role() == Role::Button && matches!(n.label(), Some("不保存" | "Don't Save")) && !n.is_disabled()
        })
        .unwrap()
        .0;
    let mut click = raw();
    click
        .events
        .push(egui::Event::AccessKitActionRequest(ActionRequest {
            target,
            action: Action::Click,
            data: None,
        }));
    let close_sent = |o: egui::FullOutput| {
        o.viewport_output[&egui::ViewportId::ROOT]
            .commands
            .contains(&egui::ViewportCommand::Close)
    };
    #[cfg(windows)]
    let pin = pin_draft.then(|| {
        use std::os::windows::fs::OpenOptionsExt;
        std::fs::File::options()
            .read(true)
            .share_mode(3)
            .open(e.snapshot_path())
            .unwrap()
    });
    let click_output = ctx.run(click, |c| app.tab_close_confirm_dialog(c));
    let frame = ctx.run(raw(), |c| app.advance_save_and_exit(c));
    let early = close_sent(click_output) || close_sent(frame);
    if edit && !early {
        crate::audit_history_tests::type_in(&mut app, 0, 0, "99");
    }
    let mut stale_result_gate = None;
    if abort && !early {
        // Keep the next checkpoint out until the older completion with the
        // same doc_uid + doc_gen is actually read by the UI.
        let (sent, entered) = mpsc::channel();
        let (go, receive) = mpsc::channel();
        assert!(
            app.app
                .recovery_worker
                .as_ref()
                .unwrap()
                .tx
                .send(WorkerCmd::HoldForDiscard(sent, receive))
                .is_ok()
        );
        stale_result_gate = Some((entered, go));
        let mut cancel = raw();
        cancel.events.push(egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Default::default(),
        });
        let _ = ctx.run(cancel, |c| app.tab_close_confirm_dialog(c));
        app.app.recovery_last_tick = Instant::now() - Duration::from_secs(600);
        app.tick_recovery(&ctx);
    }
    let explicitly_released = release.send(()).is_ok();
    let limit = Instant::now() + Duration::from_secs(20);
    let mut final_close = early;
    if let Some((entered, go)) = stale_result_gate {
        entered.recv_timeout(Duration::from_secs(5)).unwrap();
        app.tick_recovery(&ctx);
        let stale = app.app.recovery_saved_gen.contains_key(&uid);
        let busy = app.app.recovery_inflight_gen.get(&uid) == Some(&app.doc_gen);
        go.send(()).unwrap();
        assert!(busy && !stale);
    }
    if pin_draft || edit || abort {
        while app.workspace.tab_close_confirm.is_some() || !app.app.recovery_inflight_gen.is_empty() {
            assert!(Instant::now() < limit, "no discard receipt");
            app.tick_recovery(&ctx);
            final_close |= close_sent(ctx.run(raw(), |c| {
                app.tab_close_confirm_dialog(c);
                app.advance_save_and_exit(c);
            }));
            std::thread::sleep(Duration::from_millis(3));
        }
        assert!(!final_close && explicitly_released);
        assert_eq!(app.doc_uid, uid);
        assert!(app.wb.dirty);
        let expected = if edit { 99. } else { 84. };
        assert_eq!(app.wb.sheet(0).value(0, 0), sheetcore::Value::Number(expected));
        #[cfg(windows)]
        drop(pin);
        if pin_draft {
            let LoadRecoveryOutcome::Ready(current) = load_recovery_workbook(&e, None).unwrap() else {
                panic!()
            };
            assert_eq!(current.sheet(0).value(0, 0), sheetcore::Value::Number(84.));
            drop(current);
        }
        if !abort {
            // The unresolved draft must remain eligible; a newer checkpoint
            // for an intervening edit may already have started.
            app.app.recovery_last_tick = Instant::now() - Duration::from_secs(600);
            app.tick_recovery(&ctx);
        }
        while app.app.recovery_saved_gen.get(&uid) != Some(&app.doc_gen) {
            assert!(Instant::now() < limit, "no retry after discard stopped");
            app.tick_recovery(&ctx);
            std::thread::sleep(Duration::from_millis(3));
        }
        // A UI ack of the earlier 84 while removal and rewrite are still
        // queued must not count as proof. Read after the worker FIFO barrier.
        let (sent, entered) = mpsc::channel();
        let (release, held) = mpsc::channel();
        assert!(
            app.app
                .recovery_worker
                .as_ref()
                .unwrap()
                .tx
                .send(WorkerCmd::HoldForDiscard(sent, held))
                .is_ok()
        );
        entered.recv_timeout(Duration::from_secs(5)).unwrap();
        release.send(()).unwrap();
        let LoadRecoveryOutcome::Ready(current) = load_recovery_workbook(&e, None).unwrap() else {
            panic!()
        };
        assert_eq!(current.sheet(0).value(0, 0), sheetcore::Value::Number(expected));
        return;
    }
    while !final_close
        || [e.meta_path(), e.snapshot_path(), e.wal_path()]
            .iter()
            .any(|p| p.try_exists().unwrap())
    {
        assert!(Instant::now() < limit, "no confirmed retirement");
        app.tick_recovery(&ctx);
        final_close |= close_sent(ctx.run(raw(), |c| {
            app.tab_close_confirm_dialog(c);
            app.advance_save_and_exit(c);
        }));
        std::thread::sleep(Duration::from_millis(3));
    }
    assert!(
        explicitly_released,
        "worker watchdog expired instead of a UI-side release"
    );
    assert!(
        !early,
        "window could exit while 42 was visible and 84 had not been processed"
    );
    assert!(!app.app.recovery_inflight_gen.contains_key(&uid));
    assert!(!app.app.recovery_saved_gen.contains_key(&uid));
}

#[cfg(test)]
#[test]
fn o13_window_discard_waits_for_earlier_checkpoint_before_acknowledging_exit() {
    o13_window_discard_case(false, false, false);
}

#[cfg(all(test, windows))]
#[test]
fn o13_window_discard_sharing_failure_keeps_active_book_dirty_and_recoverable() {
    o13_window_discard_case(true, false, false);
}

#[cfg(test)]
#[test]
fn o13_window_discard_never_closes_a_newer_edit_or_cancelled_prompt() {
    o13_window_discard_case(false, true, false);
    o13_window_discard_case(false, false, true);
}

#[cfg(all(test, windows))]
#[test]
fn o09_766_picture_change_at_last_wal_slot_publishes_only_the_new_epoch() {
    use crate::{
        data_reorder::vm05,
        test_env::{FixtureSheets, TestEnv},
    };
    use sheetcore::{Cell, CellRef, Value};
    use std::{fs, os::windows::fs::OpenOptionsExt};
    let env = TestEnv::new("o09-photo-last-slot");
    let seed = vm05::source(&env.path("input.xlsx"), vm05::Seed::Rows);
    let mut outcomes = Vec::new();
    let amount = |book: &mut Workbook, value: f64| {
        book.fixture_sheet_mut(0).set(
            0,
            2,
            Cell {
                value: Value::Number(value),
                formula: None,
            },
        );
        book.dirty = true;
    };
    assert_eq!(
        MAX_WAL_FRAMES, 32,
        "revisit the last-slot checkpoint when the configured limit changes"
    );
    // The control reaches the unconditional compaction branch even on the old build.
    for count in [MAX_WAL_FRAMES, MAX_WAL_FRAMES - 1] {
        let mut wb = seed.clone();
        let entry = build_entry(10009 + u64::from(count), "last-slot", None, false);
        let mut seq = 0;
        let mut cache = HashMap::new();
        let checkpoint = |w: &Workbook, cache: &mut HashMap<String, DraftJournalState>, seq: &mut u64| {
            write_recovery_checkpoint_owned(&entry, w.clone(), cache, seq).unwrap();
        };
        checkpoint(&wb, &mut cache, &mut seq);
        for n in 1..=count {
            amount(&mut wb, f64::from(n));
            checkpoint(&wb, &mut cache, &mut seq);
        }
        assert_eq!(cache[&entry.token].wal_frames, count);
        let inspect = |expected: f64| {
            let LoadRecoveryOutcome::Ready(got) = load_recovery_workbook(&entry, None).unwrap() else {
                panic!()
            };
            assert_eq!(got.sheet(0).value(0, 2), Value::Number(expected));
            [0, 1, 2].map(|r| vm05::rgb(&entry.snapshot_path(), &got, 0, r, 0))
        };
        assert_eq!(inspect(f64::from(count)), [0, 1, 2].map(vm05::rgb_for));
        let old_epoch = cache[&entry.token].wal_epoch;
        let stale = fs::read(entry.wal_path()).unwrap();
        let pin = fs::File::options()
            .read(true)
            .share_mode(3)
            .open(entry.wal_path())
            .unwrap();
        let sh = wb.fixture_sheet_mut(0);
        sh.rich_vm.insert(CellRef::new(0, 0), 2);
        sh.rich_vm.insert(CellRef::new(1, 0), 1);
        sh.edited = true;
        amount(&mut wb, 99.);
        checkpoint(&wb, &mut cache, &mut seq);
        drop(pin);
        let isolated = cache[&entry.token].wal_epoch != old_epoch
            && cache[&entry.token].wal_frames == 0
            && fs::read(entry.wal_path()).unwrap() == stale;
        let rebound = [1, 0, 2].map(vm05::rgb_for);
        let first = inspect(99.) == rebound;
        amount(&mut wb, 101.);
        checkpoint(&wb, &mut cache, &mut seq);
        let incremental = cache[&entry.token].wal_frames == 1 && inspect(101.) == rebound;
        outcomes.push((count, isolated, first, incremental));
    }
    assert_eq!(outcomes, [(32, true, true, true), (31, true, true, true)]);
}

#[cfg(test)]
#[test]
fn o14_renaming_a_restored_draft_preserves_source_and_new_checkpoint_name() {
    let env = crate::test_env::TestEnv::new("o14-source-title");
    let path = env.path("ledger.xlsx");
    let mut wb = Workbook::new_blank();
    sheetcore::xlsx::save_atomic(&path, &wb).unwrap();
    let original = std::fs::read(&path).unwrap();
    let entry = build_entry(25143, "ledger.xlsx", Some(&path), false);
    write_recovery_snapshot(&entry, &wb).unwrap();
    let mut next = build_entry(entry.doc_uid, "Saved as a draft", None, false);
    next.backup_draft_id = Some(137431);
    use crate::test_env::FixtureSheets;
    wb.fixture_sheet_mut(0).set(
        0,
        0,
        sheetcore::Cell {
            value: sheetcore::Value::Number(77.),
            formula: None,
        },
    );
    let mut journals = HashMap::new();
    let mut generation = 0;
    write_named_checkpoint(&next, wb, &mut journals, &mut generation, true).unwrap();
    let observed = ObservedIndex::for_entry(&entry).unwrap().indexed;
    assert_eq!(observed.original_path, entry.original_path);
    assert_eq!(observed.title, next.title);
    assert_eq!(observed.backup_draft_id, next.backup_draft_id);
    assert_eq!(std::fs::read(path).unwrap(), original);
}

#[cfg(test)]
mod m5p2b_jobs;
