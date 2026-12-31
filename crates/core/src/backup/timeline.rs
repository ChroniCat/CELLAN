//! Persistent per-user workbook versions. Capture uses the bytes written by the
//! application's ordinary save, including its signature and unmodeled parts.
use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

pub const MAX_VERSIONS: usize = 10;
pub const MAX_BYTES: u64 = 512 * 1024 * 1024;
const BLOCK: usize = 1024 * 1024;
const ENTROPY: &[u8] = b"CELLAN local workbook versions v1";
const ENTROPY_V2: &[u8] = b"CELLAN local workbook versions v2";
const HEADER: &[u8; 8] = b"CLNHIST1";
const HEADER_V2: &[u8; 8] = b"CLNHIST2";
const V2_SALT_LEN: usize = 16;
const V2_TAG_LEN: usize = 32;
/// Authenticated header prefix per chunk: `HEADER_V2 (8) || file_salt (16) || chunk_idx_le (8) || plain_len_le (4)`.
const V2_AAD_LEN: usize = 8 + V2_SALT_LEN + 8 + 4;
const V2_MAX_WRAPPED_KEY_LEN: usize = 65536;
const PENDING: &str = ".capture.pending";

fn derive_v2_keys(master: &[u8; 32], salt: &[u8; V2_SALT_LEN]) -> ([u8; 32], [u8; 32]) {
    let derive = |label: &[u8]| -> [u8; 32] {
        let mut h = Sha256::new();
        h.update(label);
        h.update(salt);
        h.update(master);
        h.finalize().into()
    };
    (
        derive(b"CELLAN-timeline-v2:enc:"),
        derive(b"CELLAN-timeline-v2:mac:"),
    )
}

#[inline]
fn chunk_nonce_v2(salt: &[u8; V2_SALT_LEN], chunk_idx: u64) -> [u8; 12] {
    let mut nonce = [0u8; 12];
    nonce[..8].copy_from_slice(&chunk_idx.to_le_bytes());
    nonce[8..12].copy_from_slice(&salt[..4]);
    nonce
}

#[inline]
fn ct_eq_32(a: &[u8; 32], b: &[u8]) -> bool {
    if b.len() != 32 {
        return false;
    }
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

fn read_chunk_full(reader: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0usize;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

#[derive(Clone, Debug)]
pub struct Version {
    path: PathBuf,
    sha256: String,
    source_ext: Option<String>,
    pub created_unix_ms: u64,
    pub stamp: String,
    pub bytes: u64,
}

const PROTECTED_DIR_CACHE_CAP: usize = 512;

fn protected_dir_cache() -> &'static Mutex<HashSet<PathBuf>> {
    static CACHE: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Ensure `path` exists with owner-only ACLs (applied once per process per canonical directory,
/// or whenever the directory is newly created) and return its canonicalized path.
pub(crate) fn protect_directory_canonical(path: &Path) -> Result<PathBuf> {
    let existed = path.is_dir();
    if !existed {
        fs::create_dir_all(path)?;
    }
    let canonical = path.canonicalize()?;
    if existed
        && let Ok(cache) = protected_dir_cache().lock()
        && cache.contains(&canonical)
    {
        return Ok(canonical);
    }
    #[cfg(windows)]
    crate::office_compat::restrict_scratch(&canonical)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&canonical, fs::Permissions::from_mode(0o700))?;
    }
    if let Ok(mut cache) = protected_dir_cache().lock() {
        if cache.len() >= PROTECTED_DIR_CACHE_CAP {
            cache.clear();
        }
        cache.insert(canonical.clone());
    }
    Ok(canonical)
}

pub fn protect_directory(path: &Path) -> Result<()> {
    let _ = protect_directory_canonical(path)?;
    Ok(())
}

fn directory(root: &Path, file: &Path) -> Result<PathBuf> {
    directory_for_binding(root, file, true)
}

fn current_directory(root: &Path, file: &Path) -> Result<PathBuf> {
    directory_for_binding(root, file, !cfg!(windows))
}

fn directory_for_binding(root: &Path, file: &Path, compose: bool) -> Result<PathBuf> {
    let path = std::path::absolute(file)?;
    let raw = path.to_string_lossy().replace('\\', "/");
    let name = if compose {
        crate::path_norm::normalize_nfc(&raw)
    } else {
        std::borrow::Cow::Borrowed(raw.as_str())
    };
    let key = if cfg!(windows) {
        let lower = name.to_lowercase();
        match lower.strip_prefix("//?/") {
            Some(rest) if rest.starts_with("unc/") => format!("//{}", &rest[4..]),
            Some(rest) => rest.to_owned(),
            None => lower,
        }
    } else {
        name.into_owned()
    };
    Ok(root.join(crate::audit::hex_encode(&Sha256::digest(key.as_bytes()))))
}

fn version(path: PathBuf, bytes: u64) -> Option<(u128, Version)> {
    if path.extension()? != "clv" {
        return None;
    }
    let (ts, digest) = path.file_stem()?.to_str()?.split_once('-')?;
    if digest.len() != 64 || !digest.bytes().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let ts: u128 = ts.parse().ok()?;
    // 文件名使用微秒。列表与备份库按毫秒比较，显示时间按秒格式化。
    let created_unix_ms = u64::try_from(ts / 1_000).ok()?;
    let raw = super::format_stamp(created_unix_ms / 1_000);
    let stamp = format!(
        "{}-{}-{} {}:{}:{} UTC",
        &raw[..4],
        &raw[4..6],
        &raw[6..8],
        &raw[9..11],
        &raw[11..13],
        &raw[13..15]
    );
    Some((
        ts,
        Version {
            sha256: digest.into(),
            path,
            source_ext: None,
            created_unix_ms,
            stamp,
            bytes,
        },
    ))
}

fn entries(dir: &Path) -> Result<Vec<(u128, Version)>> {
    let iter = match fs::read_dir(dir) {
        Ok(iter) => iter,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut entries = Vec::new();
    for entry in iter {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == "clv")
                && let Some(v) = version(path, entry.metadata()?.len())
            {
                entries.push(v);
            }
        }
    }
    entries.sort_by(|a, b| b.0.cmp(&a.0));
    Ok(entries)
}

fn source_ext_of(file: &Path) -> Option<String> {
    file.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.trim().to_ascii_lowercase())
        .filter(|e| !e.is_empty())
}

pub fn list(root: &Path, file: &Path) -> Result<Vec<Version>> {
    versions_in(&current_directory(root, file)?, source_ext_of(file))
}

/// The archive catalog can contain old normalized IDs with an NFD display
/// path. A read-only bridge for that ID must use its historical CLV directory.
pub fn list_for_catalog(root: &Path, file: &Path, doc_id: &str) -> Result<Vec<Version>> {
    if cfg!(windows) && super::vault::saved_doc_id_for_path(file) != doc_id {
        if super::vault::doc_id_for_path(file) == doc_id {
            return versions_in(&directory(root, file)?, source_ext_of(file));
        }
        return Ok(Vec::new());
    }
    list(root, file)
}

fn versions_in(dir: &Path, source_ext: Option<String>) -> Result<Vec<Version>> {
    Ok(entries(dir)?
        .into_iter()
        .map(|(_, mut v)| {
            v.source_ext = source_ext.clone();
            v
        })
        .collect())
}

pub fn autosave_due(root: &Path, file: &Path) -> Result<bool> {
    let versions = entries(&current_directory(root, file)?)?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_micros();
    Ok(versions
        .first()
        .is_none_or(|(stamp, _)| now < *stamp || now - stamp >= 300_000_000))
}

fn lock_file(path: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
}

fn exclusive_lock(path: &Path) -> Result<File> {
    let lock = lock_file(path)?;
    lock.lock()?;
    Ok(lock)
}

fn remove_pending(dir: &Path) -> std::io::Result<()> {
    // Unlink the entry itself. Creating its replacement uses CREATE_NEW, so a
    // link or an unexpectedly recreated file can never redirect the write.
    match fs::remove_file(dir.join(PENDING)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn reclaim_idle_preparation(dir: &Path) -> Result<()> {
    match fs::symlink_metadata(dir.join(PENDING)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        other => {
            other?;
        }
    }
    let lock = lock_file(&dir.join("capture.lock"))?;
    if let Err(e) = lock.try_lock() {
        let error = std::io::Error::from(e);
        if error.kind() == std::io::ErrorKind::WouldBlock {
            return Ok(());
        }
        return Err(error.into());
    }
    remove_pending(dir)?;
    Ok(())
}

// Consecutive saves can share a Windows clock tick. Reserve a strict order
// before a success receipt is visible to the next save. Existing files keep
// their on-disk time format. The counter is never held across I/O.
fn capture_order(floor: u128) -> u128 {
    static LAST: Mutex<u128> = Mutex::new(0);
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_micros();
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    *last = now.max(floor).max(last.saturating_add(1));
    *last
}

/// Position of a completed save whose history copy can be written later.
#[derive(Clone, Copy)]
pub struct PostSaveOrder(u128);

impl PostSaveOrder {
    pub fn reserve() -> Self {
        Self(capture_order(0))
    }

    pub fn capture(
        self,
        root: &Path,
        target: &Path,
        local: Option<(&Path, [u8; 32])>,
        committed: Option<[u8; 32]>,
    ) -> Result<()> {
        capture_ordered(root, target, local, committed, MAX_VERSIONS, MAX_BYTES, false, Some(self))
    }
}

/// Capture a newly saved version, sealing and hashing the same stream in one pass
/// using `CLNHIST2` envelope encryption (1 DPAPI key wrap + ChaCha20 + HMAC-SHA256).
pub fn capture(root: &Path, source: &Path) -> Result<()> {
    capture_with_limits_and_source(root, source, None, None, MAX_VERSIONS, MAX_BYTES, false)
}

/// A pre-save file normally already has an identical archived version. Hash the
/// existing handle first so ordinary saves do not reseal that version.
pub fn capture_existing(root: &Path, source: &Path) -> Result<()> {
    capture_with_limits_and_source(root, source, None, None, MAX_VERSIONS, MAX_BYTES, true)
}

/// Capture a version for `logical_target`, optionally reading from a verified local retained
/// copy (`read_source = Some((local_path, expected_digest))`) and/or short-circuiting
/// `check_existing` via a caller-verified `known_digest` without re-reading the file.
///
/// Always buckets history under `logical_target` (never `local_path`) and transparently
/// falls back to reading `logical_target` if opening or digest-verifying `local_path` fails.
pub fn capture_from_verified_source(
    root: &Path,
    logical_target: &Path,
    read_source: Option<(&Path, [u8; 32])>,
    known_digest: Option<[u8; 32]>,
    check_existing: bool,
) -> Result<()> {
    capture_with_limits_and_source(
        root,
        logical_target,
        read_source,
        known_digest,
        MAX_VERSIONS,
        MAX_BYTES,
        check_existing,
    )
}

fn open_capture_input(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.share_mode(1 | 4); // Allow atomic replacement, deny in-place writes during capture.
    }
    opts.open(path)
}

fn seal_stream_v2(
    input: &mut impl Read,
    dir: &Path,
    budget: u64,
) -> Result<(tempfile::NamedTempFile, String)> {
    let mut master_key = [0u8; 32];
    let mut file_salt = [0u8; V2_SALT_LEN];
    getrandom::fill(&mut master_key)
        .map_err(|e| anyhow::anyhow!("生成本地历史主密钥失败：{e}"))?;
    getrandom::fill(&mut file_salt)
        .map_err(|e| anyhow::anyhow!("生成本地历史随机盐失败：{e}"))?;
    let wrapped_key = crate::audit::dpapi_protect(&master_key, ENTROPY_V2)?;
    ensure!(
        !wrapped_key.is_empty() && wrapped_key.len() <= V2_MAX_WRAPPED_KEY_LEN,
        "历史文件密钥封装异常"
    );
    let (enc_key, mac_key) = derive_v2_keys(&master_key, &file_salt);

    let mut tmp = tempfile::Builder::new()
        .prefix(PENDING)
        .rand_bytes(0)
        .tempfile_in(dir)?;
    let mut hash = Sha256::new();
    let mut frame = vec![0u8; V2_AAD_LEN + BLOCK];
    frame[..8].copy_from_slice(HEADER_V2);
    frame[8..8 + V2_SALT_LEN].copy_from_slice(&file_salt);

    {
        let mut writer = BufWriter::with_capacity(256 * 1024, tmp.as_file_mut());
        writer.write_all(HEADER_V2)?;
        writer.write_all(&file_salt)?;
        writer.write_all(&(wrapped_key.len() as u32).to_le_bytes())?;
        writer.write_all(&wrapped_key)?;

        let mut chunk_idx = 0u64;
        loop {
            let got = read_chunk_full(input, &mut frame[V2_AAD_LEN..])?;
            if got == 0 {
                break;
            }
            hash.update(&frame[V2_AAD_LEN..V2_AAD_LEN + got]);
            frame[24..32].copy_from_slice(&chunk_idx.to_le_bytes());
            frame[32..36].copy_from_slice(&(got as u32).to_le_bytes());
            let nonce = chunk_nonce_v2(&file_salt, chunk_idx);
            crate::wire::apply_keystream(&enc_key, 1, &nonce, &mut frame[V2_AAD_LEN..V2_AAD_LEN + got]);
            let tag = crate::wire::hmac_sha256(&mac_key, &frame[..V2_AAD_LEN + got]);
            writer.write_all(&frame[32..36])?;
            writer.write_all(&frame[V2_AAD_LEN..V2_AAD_LEN + got])?;
            writer.write_all(&tag)?;
            chunk_idx = chunk_idx
                .checked_add(1)
                .context("历史文件数据块数量溢出")?;
        }
        frame[24..32].copy_from_slice(&chunk_idx.to_le_bytes());
        frame[32..36].copy_from_slice(&0u32.to_le_bytes());
        let eof_tag = crate::wire::hmac_sha256(&mac_key, &frame[..V2_AAD_LEN]);
        writer.write_all(&0u32.to_le_bytes())?;
        writer.write_all(&eof_tag)?;
        writer.flush()?;
    }

    tmp.as_file().sync_all()?;
    ensure!(
        tmp.as_file().metadata()?.len() <= budget,
        "此版本超过本地历史空间上限"
    );
    let digest = crate::audit::hex_encode(&hash.finalize());
    Ok((tmp, digest))
}

#[cfg(test)]
fn capture_with_limits(
    root: &Path,
    source: &Path,
    count: usize,
    budget: u64,
    check_existing: bool,
) -> Result<()> {
    capture_with_limits_and_source(root, source, None, None, count, budget, check_existing)
}

fn capture_with_limits_and_source(
    root: &Path,
    logical_target: &Path,
    read_source: Option<(&Path, [u8; 32])>,
    known_digest: Option<[u8; 32]>,
    count: usize,
    budget: u64,
    check_existing: bool,
) -> Result<()> {
    capture_ordered(root, logical_target, read_source, known_digest, count, budget, check_existing, None)
}

#[allow(clippy::too_many_arguments)]
fn capture_ordered(
    root: &Path,
    logical_target: &Path,
    read_source: Option<(&Path, [u8; 32])>,
    known_digest: Option<[u8; 32]>,
    count: usize,
    budget: u64,
    check_existing: bool,
    post: Option<PostSaveOrder>,
) -> Result<()> {
    ensure!(count > 0, "本地历史至少需保留一个版本");
    // Canonical Windows paths use the extended-length prefix, including on redirected profiles.
    let root = protect_directory_canonical(root)?;
    let dir = current_directory(&root, logical_target)?;
    fs::create_dir_all(&dir)?;
    // Acquire before opening the source: two writers for this document cannot
    // publish an older file handle after a newer one. Other documents prepare independently.
    let _document_lock = exclusive_lock(&dir.join("capture.lock"))?;
    remove_pending(&dir)?;
    let global_lock = root.join("history.lock");

    // Never rotate on a name match alone. Read only this document's candidate
    // outside the global lock. On Windows keep it stable across the final check.
    // Only another document's rotation can evict the latest entry under our capture lock.
    let history = entries(&dir)?;
    let expected_post = post.and(known_digest.or_else(|| read_source.map(|(_, d)| d)))
        .map(|d| crate::audit::hex_encode(&d));
    let latest = if let Some(order) = post {
        let later = history.partition_point(|(ts, _)| *ts > order.0);
        ensure!(
            expected_post.is_some(),
            "无法核实该次保存的来源，已保留原有历史，请检查本地副本"
        );
        // The next save's synchronous pre-capture may have already
        // archived these bytes. Only adjacent versions can subsume this
        // post-capture. A deliberate A -> B -> A must keep the second A.
        later.checked_sub(1).and_then(|i| history.get(i))
            .filter(|(_, v)| Some(&v.sha256) == expected_post.as_ref())
            .or_else(|| history.get(later))
    } else {
        history.first()
    }.map(|(_, v)| v);
    let mut rebuild = false;
    let mut reuse = |expected: &str| -> Result<bool> {
        let Some(previous) = latest.filter(|v| !rebuild && v.sha256 == expected) else {
            return Ok(false);
        };
        let mut opts = OpenOptions::new();
        opts.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            opts.share_mode(1); // FILE_SHARE_READ
        }
        let file = match opts.open(&previous.path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        if let Err(error) = previous.unpack_from(&file, &mut io::sink()) {
            // A short archive is not reusable. Do not diagnose a sharing or
            // device error as truncation, and do not prune on an unknown state.
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::UnexpectedEof)
            {
                rebuild = true;
                return Ok(false);
            }
            return Err(error);
        }
        let _publish = exclusive_lock(&global_lock)?;
        let present = entries(&dir)?;
        if let Some((_, head)) = present.first()
            && (head.path == previous.path
                || (post.is_some() && present.iter().any(|(_, v)| v.path == previous.path)))
        {
            prune_after_capture(&root, &dir, &head.path, count, budget)?;
            return Ok(true);
        }
        Ok(false)
    };

    if let Some(expected) = expected_post.as_deref()
        && reuse(expected)?
    {
        return Ok(());
    }

    // A known digest avoids reading the workbook, not validating its archive.
    if check_existing && let Some(expected_bytes) = known_digest {
        let meta_len = read_source
            .filter(|(_, d)| *d == expected_bytes)
            .and_then(|(p, _)| fs::metadata(p).ok().map(|m| m.len()))
            .or_else(|| fs::metadata(logical_target).ok().map(|m| m.len()));
        if meta_len.is_some_and(|len| len <= budget)
            && reuse(&crate::audit::hex_encode(&expected_bytes))?
        {
            return Ok(());
        }
    }

    // Attempt reading from a verified local retained copy (`%TEMP%`) first so SMB targets
    // are not re-read over the network; transparently fall back to `logical_target` on any
    // open/read failure or digest mismatch.
    let mut sealed_from_local: Option<(tempfile::NamedTempFile, String)> = None;
    if let Some((local_path, expected_local_digest)) = read_source {
        let expected_hex = crate::audit::hex_encode(&expected_local_digest);
        if let Ok(mut local_input) = open_capture_input(local_path)
            && let Ok(meta) = local_input.metadata()
            && meta.len() <= budget
        {
            if let Ok((tmp, digest)) = seal_stream_v2(&mut local_input, &dir, budget) {
                if digest == expected_hex {
                    sealed_from_local = Some((tmp, digest));
                }
                // On digest mismatch `tmp` drops and cleans `.capture.pending` automatically.
            }
        }
        if sealed_from_local.is_none() {
            let _ = remove_pending(&dir);
        }
    }

    let (tmp, digest) = if let Some(ready) = sealed_from_local {
        ready
    } else {
        let mut input = open_capture_input(logical_target)?;
        ensure!(
            input.metadata()?.len() <= budget,
            "此文件超过本地历史空间上限"
        );
        if check_existing && latest.is_some() {
            let mut buf = vec![0u8; BLOCK];
            let mut hash = Sha256::new();
            loop {
                let got = input.read(&mut buf)?;
                if got == 0 {
                    break;
                }
                hash.update(&buf[..got]);
            }
            let digest = crate::audit::hex_encode(&hash.finalize());
            if reuse(&digest)? {
                return Ok(());
            }
            input.rewind()?;
        }
        seal_stream_v2(&mut input, &dir, budget)?
    };

    ensure!(
        expected_post.as_ref().is_none_or(|expected| expected == &digest),
        "保存目标或暂存副本已改变，未将其他版本误记为本次历史"
    );
    if reuse(&digest)? {
        return Ok(());
    }
    if rebuild {
        ensure!(
            latest.as_ref().is_some_and(|v| v.sha256 == digest),
            "重建历史版本期间来源已变化，原历史已保留，请重试"
        );
        let staged = Version {
            path: tmp.path().to_owned(),
            sha256: digest.clone(),
            source_ext: None,
            created_unix_ms: 0,
            stamp: String::new(),
            bytes: tmp.as_file().metadata()?.len(),
        };
        let mut stream = tmp.as_file();
        stream.rewind()?;
        staged.unpack_from(stream, &mut io::sink())
            .context("修复副本未能通过读回校验，原历史已保留")?;
    }
    let _publish = exclusive_lock(&global_lock)?;
    let previous = entries(&dir)?;
    let ts = match post {
        Some(_) if rebuild && previous.first().is_some_and(|(_, v)| {
            latest.is_some_and(|broken| v.path == broken.path)
        }) => capture_order(previous[0].0.saturating_add(1)),
        Some(order) => {
            ensure!(!previous.iter().any(|(ts, _)| *ts == order.0), "历史版本次序已变化，未覆盖其他版本");
            order.0
        }
        None => capture_order(previous.first().map_or(0, |v| v.0.saturating_add(1))),
    };
    let newest_file = dir.join(format!("{ts}-{digest}.clv"));
    tmp.persist_noclobber(&newest_file)?;
    // The job that finishes last need not be the latest save.
    let protect = previous.first().filter(|(head, _)| *head > ts)
        .map_or(&newest_file, |(_, v)| &v.path);
    prune_after_capture(&root, &dir, protect, count, budget)?;
    if rebuild {
        bail!("历史版本已保留，原同内容版本损坏，已重建可读取的副本");
    }
    Ok(())
}

fn prune_after_capture(
    root: &Path,
    dir: &Path,
    newest: &Path,
    count: usize,
    budget: u64,
) -> Result<()> {
    // Publication is already durable. An old version may be open in another
    // process; retain the new checkpoint and retry pruning even for duplicate saves.
    enforce_limits(root, dir, newest, count, budget).context("历史版本已保留，旧版本清理未完成")
}

fn enforce_limits(root: &Path, dir: &Path, newest: &Path, count: usize, budget: u64) -> Result<()> {
    for (_, old) in entries(dir)?.into_iter().skip(count).rev() {
        fs::remove_file(old.path)?;
    }
    let mut all = Vec::new();
    for d in fs::read_dir(root)? {
        let d = d?;
        if d.file_type()?.is_dir()
            && d.file_name()
                .to_str()
                .is_some_and(|n| n.len() == 64 && n.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            let path = d.path();
            if path != dir {
                reclaim_idle_preparation(&path)?;
            }
            all.extend(entries(&path)?);
        }
    }
    all.sort_by(|a, b| b.0.cmp(&a.0));
    let mut total: u64 = all.iter().map(|(_, v)| v.bytes).sum();
    for (_, old) in all.into_iter().rev() {
        if total <= budget {
            break;
        }
        if old.path == newest {
            continue;
        }
        fs::remove_file(old.path)?;
        total -= old.bytes;
    }
    Ok(())
}

impl Version {
    /// Stable within one workbook's timeline. The display stamp loses fractions
    /// of a second, whereas version() validated the complete file stem.
    pub fn id(&self) -> &str {
        self.path.file_stem().and_then(|s| s.to_str()).expect("validated version stem")
    }

    fn unpack(&self, out: &mut impl Write) -> Result<()> {
        let input = File::open(&self.path).context("此版本已轮转或暂时不可读")?;
        self.unpack_from(&input, out)
    }

    fn unpack_from(&self, input: &File, out: &mut impl Write) -> Result<()> {
        let mut reader = BufReader::with_capacity(256 * 1024, input);
        let mut header = [0; 8];
        reader.read_exact(&mut header)?;
        match &header {
            h if h == HEADER => self.unpack_v1(&mut reader, out),
            h if h == HEADER_V2 => self.unpack_v2(&mut reader, out),
            _ => bail!("历史文件格式不正确"),
        }
    }

    fn unpack_v1(&self, input: &mut impl Read, out: &mut impl Write) -> Result<()> {
        let mut writer = BufWriter::with_capacity(256 * 1024, out);
        let mut hash = Sha256::new();
        loop {
            let mut n = [0; 4];
            input.read_exact(&mut n)?;
            let n = u32::from_le_bytes(n) as usize;
            if n == 0 {
                break;
            }
            ensure!(n <= BLOCK + 65536, "历史文件数据块异常");
            let mut bytes = vec![0; n];
            input.read_exact(&mut bytes)?;
            let raw = crate::audit::dpapi_unprotect(&bytes, ENTROPY)?;
            hash.update(&raw);
            writer.write_all(&raw)?;
        }
        writer.flush()?;
        let mut extra = [0];
        ensure!(
            input.read(&mut extra)? == 0
                && crate::audit::hex_encode(&hash.finalize()) == self.sha256,
            "历史版本未通过完整性校验"
        );
        Ok(())
    }

    fn unpack_v2(&self, input: &mut impl Read, out: &mut impl Write) -> Result<()> {
        let mut file_salt = [0u8; V2_SALT_LEN];
        input.read_exact(&mut file_salt)?;
        let mut wrapped_len_bytes = [0u8; 4];
        input.read_exact(&mut wrapped_len_bytes)?;
        let wrapped_len = u32::from_le_bytes(wrapped_len_bytes) as usize;
        ensure!(
            wrapped_len > 0 && wrapped_len <= V2_MAX_WRAPPED_KEY_LEN,
            "历史文件密钥头异常"
        );
        let mut wrapped_key = vec![0u8; wrapped_len];
        input.read_exact(&mut wrapped_key)?;
        let raw_master = crate::audit::dpapi_unprotect(&wrapped_key, ENTROPY_V2)
            .context("无法解密本地历史版本密钥")?;
        let master_key: [u8; 32] = raw_master
            .try_into()
            .map_err(|_| anyhow::anyhow!("历史文件密钥长度无效"))?;
        let (enc_key, mac_key) = derive_v2_keys(&master_key, &file_salt);

        let mut writer = BufWriter::with_capacity(256 * 1024, out);
        let mut hash = Sha256::new();
        let mut frame = vec![0u8; V2_AAD_LEN + BLOCK];
        frame[..8].copy_from_slice(HEADER_V2);
        frame[8..8 + V2_SALT_LEN].copy_from_slice(&file_salt);

        let mut chunk_idx = 0u64;
        loop {
            let mut len_bytes = [0u8; 4];
            input.read_exact(&mut len_bytes)?;
            let n = u32::from_le_bytes(len_bytes) as usize;
            if n == 0 {
                let mut stored_eof_tag = [0u8; V2_TAG_LEN];
                input.read_exact(&mut stored_eof_tag)?;
                frame[24..32].copy_from_slice(&chunk_idx.to_le_bytes());
                frame[32..36].copy_from_slice(&0u32.to_le_bytes());
                let expected_eof_tag = crate::wire::hmac_sha256(&mac_key, &frame[..V2_AAD_LEN]);
                ensure!(
                    ct_eq_32(&expected_eof_tag, &stored_eof_tag),
                    "历史版本未通过完整性校验"
                );
                break;
            }
            ensure!(n <= BLOCK, "历史文件数据块异常");
            frame[24..32].copy_from_slice(&chunk_idx.to_le_bytes());
            frame[32..36].copy_from_slice(&len_bytes);
            input.read_exact(&mut frame[V2_AAD_LEN..V2_AAD_LEN + n])?;
            let mut stored_tag = [0u8; V2_TAG_LEN];
            input.read_exact(&mut stored_tag)?;
            let expected_tag = crate::wire::hmac_sha256(&mac_key, &frame[..V2_AAD_LEN + n]);
            ensure!(
                ct_eq_32(&expected_tag, &stored_tag),
                "历史版本未通过完整性校验"
            );
            let nonce = chunk_nonce_v2(&file_salt, chunk_idx);
            crate::wire::apply_keystream(&enc_key, 1, &nonce, &mut frame[V2_AAD_LEN..V2_AAD_LEN + n]);
            hash.update(&frame[V2_AAD_LEN..V2_AAD_LEN + n]);
            writer.write_all(&frame[V2_AAD_LEN..V2_AAD_LEN + n])?;
            chunk_idx = chunk_idx
                .checked_add(1)
                .context("历史文件数据块数量溢出")?;
        }
        writer.flush()?;
        let mut extra = [0];
        ensure!(
            input.read(&mut extra)? == 0
                && crate::audit::hex_encode(&hash.finalize()) == self.sha256,
            "历史版本未通过完整性校验"
        );
        Ok(())
    }

    /// The destination is always new. Existing originals, hard links and network
    /// aliases cannot be overwritten, even if another process creates one mid-copy.
    pub fn export_new(&self, to: &Path) -> Result<()> {
        if let Some(expected) = self.source_ext.as_deref()
            && let Some(actual) = to.extension().and_then(|e| e.to_str())
            && !actual.eq_ignore_ascii_case(expected)
        {
            bail!(
                "历史版本为原始格式副本（.{expected}），不支持直接另存为 .{actual}，请保留 .{expected} 扩展名"
            );
        }
        let absolute = std::path::absolute(to)?;
        let parent = absolute.parent().context("无目标目录")?.canonicalize()?;
        let to = parent.join(absolute.file_name().context("缺少副本文件名")?);
        let target = crate::xlsx::SaveTarget::new_file(&to)?;
        let mut tmp = tempfile::NamedTempFile::new_in(&parent)?;
        self.unpack(tmp.as_file_mut())?;
        tmp.as_file().sync_all()?;
        target.commit_export(&tmp.into_temp_path())?;
        Ok(())
    }

    /// Strict raw-copy export for user-facing Save As flows: requires `to` to carry the
    /// exact original extension (case-insensitive) when `expected_ext` is non-empty.
    pub fn export_new_with_expected_ext(&self, expected_ext: &str, to: &Path) -> Result<()> {
        let expected = expected_ext.trim().trim_start_matches('.');
        if !expected.is_empty() {
            let matches = to
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case(expected));
            ensure!(
                matches,
                "历史版本为原始格式副本（.{expected}），请使用 .{expected} 扩展名另存"
            );
        }
        self.export_new(to)
    }

    pub fn preview<T>(&self, original: &Path, read: impl FnOnce(&Path) -> Result<T>) -> Result<T> {
        let tmp = crate::xlsx::private_workbook_dir()?;
        let path = tmp
            .path()
            .join(original.file_name().context("缺少工作簿名")?);
        let mut out = File::create(&path)?;
        self.unpack(&mut out)?;
        drop(out);
        read(&path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn locked_old_version_keeps_newest_after_partial_rotation_and_duplicate_retries() {
        use std::os::windows::fs::OpenOptionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("versions");
        let book = tmp.path().join("budget.xlsx");
        for value in [b"first".as_slice(), b"locked", b"third"] {
            fs::write(&book, value).unwrap();
            capture(&root, &book).unwrap();
        }
        let old = list(&root, &book).unwrap();
        let locked = OpenOptions::new()
            .read(true)
            .share_mode(1 | 2)
            .open(&old[1].path)
            .unwrap();
        fs::write(&book, b"latest").unwrap();
        let warning = capture_with_limits(&root, &book, 1, MAX_BYTES, false).unwrap_err();
        assert!(format!("{warning:#}").contains("历史版本已保留"));
        assert!(
            !old[2].path.exists(),
            "one old version has already been pruned"
        );
        let latest = list(&root, &book).unwrap().remove(0);
        let copy = tmp.path().join("latest-copy.xlsx");
        latest.export_new(&copy).unwrap();
        assert_eq!(fs::read(&copy).unwrap(), b"latest");
        // Both paths retry retention, including the pre-save hash-only path.
        assert!(capture_with_limits(&root, &book, 1, MAX_BYTES, false).is_err());
        drop(locked);
        capture_with_limits(&root, &book, 1, MAX_BYTES, true).unwrap();
        let remaining = list(&root, &book).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].path, latest.path);
    }

    #[test]
    fn terminated_preparations_are_reclaimed_without_touching_live_writers() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("versions");
        let a = temp.path().join("a.xlsx");
        let b = temp.path().join("b.xlsx");
        fs::write(&a, b"saved A").unwrap();
        fs::write(&b, b"saved B").unwrap();
        capture(&root, &a).unwrap();
        let dir = directory(&root, &a).unwrap();
        let pending = dir.join(PENDING);
        fs::write(&pending, b"partial sealed block").unwrap();
        // Starting this document again reclaims a leftover even on a duplicate.
        capture_existing(&root, &a).unwrap();
        assert!(!pending.exists());

        let active = exclusive_lock(&dir.join("capture.lock")).unwrap();
        fs::write(&pending, b"live sealed block").unwrap();
        capture(&root, &b).unwrap();
        assert_eq!(fs::read(&pending).unwrap(), b"live sealed block");
        drop(active); // As after OS releases a terminated process's locks.
        capture_existing(&root, &b).unwrap();
        assert!(!pending.exists());
        let out = temp.path().join("a-copy.xlsx");
        list(&root, &a).unwrap().remove(0).export_new(&out).unwrap();
        assert_eq!(fs::read(out).unwrap(), b"saved A");
    }

    #[test]
    fn document_preparation_lock_serializes_only_its_own_source() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("versions");
        let slow = tmp.path().join("slow.xlsx");
        let other = tmp.path().join("other.xlsx");
        fs::write(&slow, b"old").unwrap();
        fs::write(&other, b"independent").unwrap();
        capture(&root, &slow).unwrap();
        let gate = exclusive_lock(&directory(&root, &slow).unwrap().join("capture.lock")).unwrap();
        std::thread::scope(|s| {
            let pending = s.spawn(|| capture(&root, &slow));
            capture(&root, &other).unwrap();
            fs::write(&slow, b"new").unwrap();
            drop(gate);
            pending.join().unwrap().unwrap();
        });
        let latest = list(&root, &slow).unwrap().remove(0);
        let dest = tmp.path().join("copy.xlsx");
        latest.export_new(&dest).unwrap();
        assert_eq!(fs::read(dest).unwrap(), b"new");
        assert_eq!(list(&root, &other).unwrap().len(), 1);
    }

    #[cfg(windows)]
    #[test]
    fn long_redirected_profile_and_destination_keep_both_versions() {
        let temp = tempfile::tempdir().unwrap();
        let long = temp
            .path()
            .join("versions-and-export".repeat(6))
            .join("redirected-profile".repeat(5));
        fs::create_dir_all(&long).unwrap();
        let book = temp.path().join("book.xlsx");
        fs::write(&book, b"first").unwrap();
        capture(&long, &book).unwrap();
        fs::write(&book, b"second").unwrap();
        capture(&long, &book).unwrap();
        let versions = list(&long, &book.canonicalize().unwrap()).unwrap();
        assert_eq!(versions.len(), 2);
        assert!(versions[0].path.as_os_str().len() > 260);
        let export = long.join("historical-copy".repeat(5));
        versions[1].export_new(&export).unwrap();
        assert_eq!(fs::read(export).unwrap(), b"first");
    }

    #[test]
    fn versions_roundtrip_rotate_and_leave_original_intact() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("history");
        let book = tmp.path().join("signed.xlsm");
        let secret = b"historical salary value that must only appear in the exported copy";
        for value in [b"one".as_slice(), secret.as_slice(), secret, b"end"] {
            fs::write(&book, value).unwrap();
            capture_with_limits(&root, &book, 2, 1 << 20, false).unwrap();
        }
        let old = list(&root, &book).unwrap();
        assert_eq!(old.len(), 2);
        assert!(old[1].export_new(&book).is_err());
        let target = tmp.path().join("restored.xlsm");
        old[1].export_new(&target).unwrap();
        assert_eq!(fs::read(target).unwrap(), secret);
        assert_eq!(fs::read(&book).unwrap(), b"end");
        #[cfg(windows)]
        assert!(
            !fs::read(&old[1].path)
                .unwrap()
                .windows(secret.len())
                .any(|w| w == secret)
        );
        let data = vec![42; 16_384];
        let second = tmp.path().join("other.xlsx");
        fs::write(&second, &data).unwrap();
        capture(&root, &second).unwrap();
        let cap = list(&root, &second).unwrap()[0].bytes + 32;
        fs::write(&second, vec![43; data.len()]).unwrap();
        capture_with_limits(&root, &second, 10, cap, false).unwrap();
        assert!(list(&root, &book).unwrap().is_empty());
        let latest = list(&root, &second).unwrap().remove(0);
        fs::write(&latest.path, HEADER).unwrap();
        let bad_copy = tmp.path().join("damaged-copy.xlsx");
        assert!(latest.export_new(&bad_copy).is_err());
        assert!(!bad_copy.exists());
    }

    #[test]
    fn envelope_v2_roundtrip_tamper_detection_and_legacy_v1_compat() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("history");
        let book = tmp.path().join("multi_chunk.xlsx");

        // Multi-chunk payload (> 2 MiB) spanning 3 CLNHIST2 blocks with known marker bytes.
        let mut payload = vec![0u8; 2 * BLOCK + 137_513];
        let mut state = 0xD00D_F00D_1234_5678u64;
        for b in &mut payload {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            *b = (state >> 33) as u8;
        }
        let marker = b"CONFIDENTIAL_CELLAN_TIMELINE_V2_PAYLOAD_MARKER";
        payload[512..512 + marker.len()].copy_from_slice(marker);
        fs::write(&book, &payload).unwrap();

        capture(&root, &book).unwrap();
        let versions = list(&root, &book).unwrap();
        assert_eq!(versions.len(), 1);
        let v2 = &versions[0];
        let raw_clv = fs::read(&v2.path).unwrap();
        assert!(raw_clv.starts_with(HEADER_V2), "new captures must write CLNHIST2 header");
        assert!(
            !raw_clv.windows(marker.len()).any(|w| w == marker),
            "CLNHIST2 ciphertext must never leak plaintext"
        );

        let exported = tmp.path().join("restored_v2.xlsx");
        v2.export_new(&exported).unwrap();
        assert_eq!(fs::read(&exported).unwrap(), payload);

        // Tamper detection across salt, wrapped key, ciphertext, tag, truncation, and trailing bytes.
        let wrapped_len =
            u32::from_le_bytes(raw_clv[24..28].try_into().unwrap()) as usize;
        let first_chunk_ct_pos = 28 + wrapped_len + 4 + 16;
        let tamper_cases: Vec<(&str, Vec<u8>)> = vec![
            ("salt_flip", {
                let mut b = raw_clv.clone();
                b[10] ^= 0x01;
                b
            }),
            ("wrapped_key_flip", {
                let mut b = raw_clv.clone();
                b[28] ^= 0x80;
                b
            }),
            ("ciphertext_flip", {
                let mut b = raw_clv.clone();
                b[first_chunk_ct_pos] ^= 0x40;
                b
            }),
            ("eof_tag_flip", {
                let mut b = raw_clv.clone();
                let last = b.len() - 1;
                b[last] ^= 0x01;
                b
            }),
            ("truncated_eof", raw_clv[..raw_clv.len() - 8].to_vec()),
            ("trailing_garbage", {
                let mut b = raw_clv.clone();
                b.push(0x99);
                b
            }),
        ];
        for (idx, (label, corrupted)) in tamper_cases.into_iter().enumerate() {
            fs::write(&v2.path, corrupted).unwrap();
            let dest = tmp.path().join(format!("tampered_{idx}_{label}.xlsx"));
            assert!(
                v2.export_new(&dest).is_err(),
                "CLNHIST2 tamper case `{label}` must be rejected"
            );
            assert!(
                !dest.exists(),
                "rejected tamper case `{label}` must not leave partial export"
            );
        }
        // Restore valid v2 file.
        fs::write(&v2.path, &raw_clv).unwrap();

        // Synthesize a legacy CLNHIST1 `.clv` file alongside CLNHIST2 and verify full read/export/preview compat.
        let legacy_plain = b"legacy CLNHIST1 workbook content for backward compatibility";
        let legacy_sha = crate::audit::hex_encode(&Sha256::digest(legacy_plain));
        let dir = directory(&protect_directory_canonical(&root).unwrap(), &book).unwrap();
        let legacy_path = dir.join(format!("1000000-{legacy_sha}.clv"));
        {
            let mut f = File::create(&legacy_path).unwrap();
            f.write_all(HEADER).unwrap();
            let sealed = crate::audit::dpapi_protect(legacy_plain, ENTROPY).unwrap();
            f.write_all(&(sealed.len() as u32).to_le_bytes()).unwrap();
            f.write_all(&sealed).unwrap();
            f.write_all(&0u32.to_le_bytes()).unwrap();
        }

        let both = list(&root, &book).unwrap();
        assert_eq!(both.len(), 2);
        let legacy_out = tmp.path().join("restored_v1.xlsx");
        both[1].export_new(&legacy_out).unwrap();
        assert_eq!(fs::read(&legacy_out).unwrap(), legacy_plain);
        let preview_bytes = both[1]
            .preview(&book, |p| Ok(fs::read(p)?))
            .unwrap();
        assert_eq!(preview_bytes, legacy_plain);
    }

    #[test]
    fn capture_from_verified_source_reuses_local_copy_falls_back_on_mismatch_and_skips_known_digest()
    {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("history");
        let logical = tmp.path().join("smb_book.xlsx");
        let local_copy = tmp.path().join("temp_base.xlsx");

        let v1 = b"version-one-retained-on-local-nvme";
        let v1_digest: [u8; 32] = Sha256::digest(v1).into();
        fs::write(&local_copy, v1).unwrap();

        // 1. Capture from local retained copy even when `logical` is absent on disk.
        capture_from_verified_source(&root, &logical, Some((&local_copy, v1_digest)), Some(v1_digest), false)
            .unwrap();
        let listed = list(&root, &logical).unwrap();
        assert_eq!(listed.len(), 1);
        let out1 = tmp.path().join("out1.xlsx");
        listed[0].export_new(&out1).unwrap();
        assert_eq!(fs::read(&out1).unwrap(), v1);

        // 2. check_existing with matching known_digest skips reading `logical` completely.
        assert!(!logical.exists());
        capture_from_verified_source(&root, &logical, Some((&local_copy, v1_digest)), Some(v1_digest), true)
            .unwrap();
        assert_eq!(list(&root, &logical).unwrap().len(), 1);

        // 3. Mismatched local copy digest falls back cleanly to `logical`.
        let v2 = b"version-two-authoritative-on-logical-target";
        fs::write(&logical, v2).unwrap();
        let mut wrong_digest = v1_digest;
        wrong_digest[0] ^= 0xFF;
        capture_from_verified_source(&root, &logical, Some((&local_copy, wrong_digest)), None, false)
            .unwrap();
        let listed2 = list(&root, &logical).unwrap();
        assert_eq!(listed2.len(), 2);
        let out2 = tmp.path().join("out2.xlsx");
        listed2[0].export_new(&out2).unwrap();
        assert_eq!(fs::read(&out2).unwrap(), v2);
    }

    #[test]
    fn timeline_directory_maps_nfc_and_nfd_paths_to_same_bucket() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let nfc = tmp.path().join("レポート_が_Café.xlsx");
        let nfd = tmp.path().join("レホ\u{309A}ート_か\u{3099}_Cafe\u{0301}.xlsx");
        assert_eq!(directory(&root, &nfc).unwrap(), directory(&root, &nfd).unwrap());
    }
}

#[cfg(test)]
#[cfg(windows)]
mod m3_restore_points {
    use super::*;
    use std::os::windows::fs::OpenOptionsExt;

    fn version_value(v: &Version, p: &Path) -> crate::Value {
        v.preview(p, |temp| Ok(crate::xlsx::load(temp)?.sheet(0).value(0, 0)))
            .unwrap()
    }

    #[test]
    fn identical_capture_739_repairs_truncated_history_and_reuses_the_newest_healthy_version() {
        let mut failed = Vec::new();
        for path in ["capture", "existing", "digest", "retained"] {
            let env = tempfile::tempdir().unwrap();
            let root = env.path().join("timeline");
            let book = env.path().join("record.xlsx");
            for n in [10., 20., 30.] {
                let mut w = crate::Workbook::new_blank();
                w.sheets.get_mut(0).expect("sheet 0").set(
                    0,
                    0,
                    crate::Cell {
                        value: crate::Value::Number(n),
                        formula: None,
                    },
                );
                crate::xlsx::save_atomic(&book, &w).unwrap();
                capture(&root, &book).unwrap();
            }
            let mut old = list(&root, &book).unwrap();
            assert_eq!(old.len(), 3);
            let latest = old.remove(0);
            let original = fs::read(&book).unwrap();
            let digest: [u8; 32] = Sha256::digest(&original).into();
            let retained = env.path().join("retained.xlsx");
            fs::write(&retained, &original).unwrap();
            let _no_source =
                (path == "retained").then(|| OpenOptions::new().read(true).share_mode(0).open(&book).unwrap());
            assert_eq!(version_value(&latest, &book), crate::Value::Number(30.));
            assert!(
                latest
                    .path
                    .canonicalize()
                    .unwrap()
                    .starts_with(root.canonicalize().unwrap())
            );
            fs::write(&latest.path, []).unwrap();
            let invalid = env.path().join("invalid.xlsx");
            assert!(latest.export_new(&invalid).is_err());
            assert!(!invalid.exists());
            let recapture = || match path {
                "capture" => capture(&root, &book),
                "existing" => capture_existing(&root, &book),
                "digest" => capture_from_verified_source(&root, &book, None, Some(digest), true),
                "retained" => {
                    capture_from_verified_source(&root, &book, Some((&retained, digest)), Some(digest), true)
                }
                _ => unreachable!(),
            };
            let result = recapture();
            let healthy = list(&root, &book).unwrap();
            let out = env.path().join("fresh.xlsx");
            if let Err(export) = healthy[0].export_new(&out) {
                failed.push(format!(
                    "{path}: capture={result:?}, latest_bytes={}, export={export:#}",
                    healthy[0].bytes,
                ));
                continue;
            }
            assert_eq!(fs::read(&out).unwrap(), original, "{path}");
            let msg = format!(
                "{:#}",
                result.expect_err("repair must report the previous damaged copy")
            );
            assert!(msg.contains("已保留") && msg.contains("损坏"), "{msg}");
            assert_ne!(healthy[0].path, latest.path);
            assert_eq!(version_value(&healthy[0], &book), crate::Value::Number(30.));
            for (entry, expected) in old.iter().zip([20., 10.]) {
                assert_eq!(version_value(entry, &book), crate::Value::Number(expected));
            }
            recapture().unwrap();
            let after = list(&root, &book).unwrap();
            assert_eq!(after.len(), healthy.len(), "duplicate growth: {path}");
            assert_eq!(after[0].path, healthy[0].path);
            drop(_no_source);
            assert_eq!(fs::read(&book).unwrap(), original);
        }
        assert!(failed.is_empty(), "{failed:?}");
    }

    #[test]
    fn unreadable_current_version_739_never_means_verified_or_an_excuse_to_prune() {
        let env = tempfile::tempdir().unwrap();
        let root = env.path().join("timeline");
        let book = env.path().join("record.xlsx");
        for amount in [b"v10", b"v20"] {
            fs::write(&book, amount).unwrap();
            capture(&root, &book).unwrap();
        }
        let versions = list(&root, &book).unwrap();
        let busy = OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&versions[0].path)
            .unwrap();
        assert!(File::open(&versions[0].path).is_err());
        // Deliberately set count=1 only for this attempt. A blind duplicate shortcut
        // would remove v10 although v20 is currently unreadable.
        assert!(capture_with_limits(&root, &book, 1, MAX_BYTES, true).is_err());
        drop(busy);
        for (i, version) in versions.iter().enumerate() {
            let out = env.path().join(format!("v{i}.xlsx"));
            version.export_new(&out).unwrap();
            assert_eq!(fs::read(out).unwrap().as_slice(), [b"v20", b"v10"][i].as_slice());
        }
    }

    #[test]
    fn unknown_history_format_739_does_not_rotate_or_replace_a_prior_version() {
        let env = tempfile::tempdir().unwrap();
        let root = env.path().join("timeline");
        let current = env.path().join("sample.xlsx");
        for data in [b"prior", b"today"] {
            fs::write(&current, data).unwrap();
            capture(&root, &current).unwrap();
        }
        let versions = list(&root, &current).unwrap();
        let older = fs::read(&versions[1].path).unwrap();
        let mut opaque = fs::read(&versions[0].path).unwrap();
        opaque[..8].copy_from_slice(b"CLNHIST9");
        fs::write(&versions[0].path, &opaque).unwrap();
        for check_existing in [false, true] {
            let result = capture_with_limits(&root, &current, 1, MAX_BYTES, check_existing);
            assert!(result.is_err(), "the archive format has no supported decoder");
            assert_eq!(fs::read(&current).unwrap(), b"today");
            assert_eq!(list(&root, &current).unwrap().len(), 2);
            assert_eq!(fs::read(&versions[0].path).unwrap(), opaque);
            assert_eq!(fs::read(&versions[1].path).unwrap(), older);
        }
    }
}

#[cfg(test)]
mod m3_delayed_history {
    use super::*;

    #[test]
    fn queued_post_806_tracks_the_adjacent_preimage_and_preserves_the_ordered_revert() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("history");
        let target = temp.path().join("report.xlsx");
        let mut tasks = Vec::new();
        fs::write(&target, b"0").unwrap();
        for n in [1u8, 2, 1, 3, 4, 5, 6, 7, 8, 9, 0, 1] {
            capture_existing(&root, &target).unwrap();
            let data = [b'0' + n];
            fs::write(&target, data).unwrap();
            let digest: [u8; 32] = Sha256::digest(data).into();
            let local = temp.path().join(format!("save-{}", tasks.len()));
            fs::write(&local, data).unwrap();
            tasks.push((PostSaveOrder::reserve(), local, digest));
        }
        for (order, local, digest) in tasks {
            order
                .capture(&root, &target, Some((&local, digest)), Some(digest))
                .unwrap();
        }
        let mut actual = Vec::new();
        for (i, v) in list(&root, &target).unwrap().iter().enumerate() {
            let out = temp.path().join(format!("version-{i}"));
            v.export_new(&out).unwrap();
            actual.extend(fs::read(out).unwrap());
        }
        assert_eq!(&actual, b"1098765431");
    }

    #[test]
    fn queued_post_806_rejects_a_different_reused_path_without_promoting_or_dropping_newer_history() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("history");
        let path = temp.path().join("x.xlsx");
        let old = PostSaveOrder::reserve();
        let digest: [u8; 32] = Sha256::digest(b"A").into();
        fs::write(&path, b"B").unwrap();
        assert!(old.capture(&root, &path, None, None).is_err());
        assert!(list(&root, &path).unwrap().is_empty());
        capture_existing(&root, &path).unwrap();
        let latest = list(&root, &path).unwrap()[0].id().to_string();
        assert!(old.capture(&root, &path, None, Some(digest)).is_err());
        assert!(old.capture(&root, &path, None, None).is_err());
        let actual = list(&root, &path).unwrap();
        assert_eq!(actual.len(), 1);
        assert_eq!(actual[0].id(), latest);
        let retained = temp.path().join("prior.tmp");
        fs::write(&retained, b"A").unwrap();
        old.capture(&root, &path, Some((&retained, digest)), Some(digest))
            .unwrap();
        let actual = list(&root, &path).unwrap();
        assert_eq!(actual.len(), 2);
        assert_eq!(actual[0].id(), latest);
        actual[1].export_new(&temp.path().join("one")).unwrap();
        assert_eq!(fs::read(temp.path().join("one")).unwrap(), b"A");
    }
}

#[cfg(all(test, windows))]
#[test]
fn o15_806_repair_an_unreadable_adjacent_preimage_without_superseding_a_later_save() {
    for later in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ledger.xlsx");
        let retained = dir.path().join("prior.bin");
        let root = dir.path().join("history");
        let digest: [u8; 32] = Sha256::digest(b"1").into();
        let pending = PostSaveOrder::reserve();
        fs::write(&file, b"1").unwrap();
        fs::write(&retained, b"1").unwrap();
        capture_existing(&root, &file).unwrap();
        let bad = list(&root, &file).unwrap().remove(0);
        if later {
            fs::write(&file, b"2").unwrap();
            capture_existing(&root, &file).unwrap();
        }
        fs::write(&bad.path, b"").unwrap();
        let report = pending
            .capture(&root, &file, Some((&retained, digest)), Some(digest))
            .unwrap_err();
        assert!(format!("{report:#}").contains("已重建"));
        let history = list(&root, &file).unwrap();
        let check = dir.path().join("head");
        history[0].export_new(&check).unwrap();
        assert_eq!(fs::read(check).unwrap(), if later { b"2" } else { b"1" });
        assert!(bad.path.exists());
        let healthy = history
            .iter()
            .filter(|v| v.path != bad.path && v.sha256 == bad.sha256)
            .collect::<Vec<_>>();
        assert_eq!(healthy.len(), 1);
        let restored = dir.path().join("prior");
        healthy[0].export_new(&restored).unwrap();
        assert_eq!(fs::read(restored).unwrap(), b"1");
    }
}
