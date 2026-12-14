//! Persistent per-user workbook versions. Capture uses the bytes written by the
//! application's ordinary save, including its signature and unmodeled parts.
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

pub const MAX_VERSIONS: usize = 10;
pub const MAX_BYTES: u64 = 512 * 1024 * 1024;
const BLOCK: usize = 1024 * 1024;
const ENTROPY: &[u8] = b"CELLAN local workbook versions v1";
const HEADER: &[u8; 8] = b"CLNHIST1";
const PENDING: &str = ".capture.pending";

#[derive(Clone, Debug)]
pub struct Version {
    path: PathBuf,
    sha256: String,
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
    let path = std::path::absolute(file)?;
    let name = path.to_string_lossy().replace('\\', "/");
    let key = if cfg!(windows) {
        let lower = name.to_lowercase();
        match lower.strip_prefix("//?/") {
            Some(rest) if rest.starts_with("unc/") => format!("//{}", &rest[4..]),
            Some(rest) => rest.to_owned(),
            None => lower,
        }
    } else {
        name
    };
    Ok(root.join(crate::audit::hex_encode(&Sha256::digest(key.as_bytes()))))
}

fn version(path: PathBuf) -> Option<(u128, Version)> {
    if path.extension()? != "clv" {
        return None;
    }
    let (ts, digest) = path.file_stem()?.to_str()?.split_once('-')?;
    if digest.len() != 64 || !digest.bytes().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let ts: u128 = ts.parse().ok()?;
    let bytes = path.metadata().ok()?.len();
    let raw = super::format_stamp(u64::try_from(ts / 1_000_000).ok()?);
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
            if let Some(v) = version(entry.path()) {
                entries.push(v);
            }
        }
    }
    entries.sort_by(|a, b| b.0.cmp(&a.0));
    Ok(entries)
}

pub fn list(root: &Path, file: &Path) -> Result<Vec<Version>> {
    Ok(entries(&directory(root, file)?)?
        .into_iter()
        .map(|(_, v)| v)
        .collect())
}

pub fn autosave_due(root: &Path, file: &Path) -> Result<bool> {
    let versions = entries(&directory(root, file)?)?;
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

/// Capture a newly saved version, sealing and hashing the same stream in one pass.
pub fn capture(root: &Path, source: &Path) -> Result<()> {
    capture_with_limits(root, source, MAX_VERSIONS, MAX_BYTES, false)
}

/// A pre-save file normally already has an identical archived version. Hash the
/// existing handle first so ordinary saves do not reseal that version with DPAPI.
pub fn capture_existing(root: &Path, source: &Path) -> Result<()> {
    capture_with_limits(root, source, MAX_VERSIONS, MAX_BYTES, true)
}

fn capture_with_limits(
    root: &Path,
    source: &Path,
    count: usize,
    budget: u64,
    check_existing: bool,
) -> Result<()> {
    ensure!(count > 0, "本地历史至少需保留一个版本");
    // Canonical Windows paths use the extended-length prefix, including on redirected profiles.
    let root = protect_directory_canonical(root)?;
    let dir = directory(&root, source)?;
    fs::create_dir_all(&dir)?;
    // Acquire before opening the source: two writers for this document cannot
    // publish an older file handle after a newer one. Other documents prepare independently.
    let _document_lock = exclusive_lock(&dir.join("capture.lock"))?;
    remove_pending(&dir)?;
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.share_mode(1 | 4); // Allow atomic replacement, deny in-place writes during capture.
    }
    let mut input = opts.open(source)?;
    ensure!(
        input.metadata()?.len() <= budget,
        "此文件超过本地历史空间上限"
    );
    let global_lock = root.join("history.lock");
    let mut buf = vec![0u8; BLOCK];
    if check_existing && let Some((_, previous)) = entries(&dir)?.first() {
        let mut hash = Sha256::new();
        loop {
            let got = input.read(&mut buf)?;
            if got == 0 {
                break;
            }
            hash.update(&buf[..got]);
        }
        let digest = crate::audit::hex_encode(&hash.finalize());
        if digest == previous.sha256 {
            let _publish = exclusive_lock(&global_lock)?;
            // Rotation on another document may have evicted this version while hashing.
            if let Some((_, latest)) = entries(&dir)?.first()
                && latest.sha256 == digest
            {
                return prune_after_capture(&root, &dir, &latest.path, count, budget);
            }
        }
        input.rewind()?;
    }
    let mut hash = Sha256::new();
    let mut tmp = tempfile::Builder::new()
        .prefix(PENDING)
        .rand_bytes(0)
        .tempfile_in(&dir)?;
    tmp.write_all(HEADER)?;
    loop {
        let got = input.read(&mut buf)?;
        if got == 0 {
            break;
        }
        hash.update(&buf[..got]);
        let sealed = crate::audit::dpapi_protect(&buf[..got], ENTROPY)?;
        tmp.write_all(&(sealed.len() as u32).to_le_bytes())?;
        tmp.write_all(&sealed)?;
    }
    tmp.write_all(&0u32.to_le_bytes())?;
    tmp.as_file().sync_all()?;
    ensure!(
        tmp.as_file().metadata()?.len() <= budget,
        "此版本超过本地历史空间上限"
    );
    let digest = crate::audit::hex_encode(&hash.finalize());
    let _publish = exclusive_lock(&global_lock)?;
    let previous = entries(&dir)?;
    if let Some((_, latest)) = previous.first()
        && latest.sha256 == digest
    {
        return prune_after_capture(&root, &dir, &latest.path, count, budget);
    }
    let newest = previous.first().map_or(0, |v| v.0 + 1);
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_micros()
        .max(newest);
    let newest_file = dir.join(format!("{ts}-{digest}.clv"));
    tmp.persist_noclobber(&newest_file)?;
    prune_after_capture(&root, &dir, &newest_file, count, budget)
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
    fn unpack(&self, out: &mut File) -> Result<()> {
        let mut input = File::open(&self.path).context("此版本已轮转或暂时不可读")?;
        let mut header = [0; 8];
        input.read_exact(&mut header)?;
        ensure!(&header == HEADER, "历史文件格式不正确");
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
            out.write_all(&raw)?;
        }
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
}
