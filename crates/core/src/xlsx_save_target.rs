use crate::Workbook;
use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const CONFLICT_ERR: &str = "其他进程已修改或移走保存目标，请重新选择文件";

/// Lightweight file metadata captured on the UI thread without reading file contents.
/// Verified on the save worker thread right before and after streaming SHA-256.
#[derive(Clone, Debug, PartialEq, Eq)]
struct DeferredFileSnapshot {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(windows)]
    volume_serial: Option<u32>,
    #[cfg(windows)]
    index_high: u32,
    #[cfg(windows)]
    index_low: u32,
    #[cfg(windows)]
    creation_high: u32,
    #[cfg(windows)]
    creation_low: u32,
    #[cfg(windows)]
    write_high: u32,
    #[cfg(windows)]
    write_low: u32,
    /// Moves on every write, even when the writer restores the size and the write time.
    #[cfg(windows)]
    changed: Option<i64>,
}

impl DeferredFileSnapshot {
    /// The same file with the same data, whatever name it has now. Renaming moves the change
    /// time, and a reused name can inherit the creation time of the file it replaced.
    fn same_data(&self, other: &Self) -> bool {
        #[cfg(windows)]
        {
            self.len == other.len
                && self.volume_serial == other.volume_serial
                && self.index_high == other.index_high
                && self.index_low == other.index_low
                && self.write_high == other.write_high
                && self.write_low == other.write_low
        }
        #[cfg(not(windows))]
        {
            self.matches(other)
        }
    }

    fn matches(&self, other: &Self) -> bool {
        if self.len != other.len {
            return false;
        }
        #[cfg(windows)]
        {
            if self.volume_serial.is_some()
                && other.volume_serial.is_some()
                && (self.volume_serial != other.volume_serial
                    || self.index_high != other.index_high
                    || self.index_low != other.index_low)
            {
                return false;
            }
            self.creation_high == other.creation_high
                && self.creation_low == other.creation_low
                && self.write_high == other.write_high
                && self.write_low == other.write_low
                && self.changed.zip(other.changed).is_none_or(|(a, b)| a == b)
        }
        #[cfg(not(windows))]
        {
            self.modified == other.modified
        }
    }
}

#[cfg(windows)]
fn change_time(file: &File) -> Option<i64> {
    use std::os::windows::io::AsRawHandle;
    #[repr(C)]
    #[derive(Default)]
    struct FileBasicInfo {
        creation: i64,
        access: i64,
        write: i64,
        change: i64,
        attributes: u32,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandleEx(
            handle: *mut core::ffi::c_void,
            class: i32,
            info: *mut FileBasicInfo,
            size: u32,
        ) -> i32;
    }
    let mut info = FileBasicInfo::default();
    let size = std::mem::size_of::<FileBasicInfo>() as u32;
    // FileBasicInfo is class 0. A file system without change times reports zero.
    let ok = unsafe { GetFileInformationByHandleEx(file.as_raw_handle(), 0, &mut info, size) };
    (ok != 0 && info.change != 0).then_some(info.change)
}

/// A file this process has just published. Taking it back never removes what someone else has
/// put there or written into it since.
pub(crate) struct PublishedFile {
    path: PathBuf,
    /// Unknown when the file already differed right after publishing.
    version: Option<DeferredFileSnapshot>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum TakeBack {
    Removed,
    /// Changed or replaced since, so it was left alone.
    Changed,
    Busy,
}

/// Identity of a staged file, taken before it is moved to its final name.
pub(crate) struct StagedVersion(Option<DeferredFileSnapshot>);

impl StagedVersion {
    pub(crate) fn of(staged: &Path) -> Self {
        Self(capture_file_snapshot(staged).ok().flatten())
    }

    pub(crate) fn published(&self, path: PathBuf) -> PublishedFile {
        let version = capture_file_snapshot(&path)
            .ok()
            .flatten()
            .filter(|now| self.0.as_ref().is_some_and(|staged| staged.same_data(now)));
        PublishedFile { path, version }
    }
}

impl PublishedFile {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn into_path(self) -> PathBuf {
        self.path
    }

    pub(crate) fn take_back(&self) -> io::Result<TakeBack> {
        match capture_file_snapshot(&self.path) {
            Ok(None) => return Ok(TakeBack::Removed),
            Ok(Some(now)) if self.version.as_ref().is_some_and(|v| v.matches(&now)) => {}
            Ok(Some(_)) => return Ok(TakeBack::Changed),
            Err(e) => return Err(e),
        }
        self.remove_unchanged()
    }

    /// Checked and removed through one handle that keeps writers and renames out meanwhile.
    #[cfg(windows)]
    fn remove_unchanged(&self) -> io::Result<TakeBack> {
        use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
        const DELETE: u32 = 0x0001_0000;
        const FILE_READ_ATTRIBUTES: u32 = 0x0000_0080;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn SetFileInformationByHandle(
                handle: *mut core::ffi::c_void,
                class: i32,
                info: *const u8,
                size: u32,
            ) -> i32;
        }
        let file = match File::options()
            .access_mode(DELETE | FILE_READ_ATTRIBUTES)
            .share_mode(1)
            .open(&self.path)
        {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(TakeBack::Removed),
            Err(e) if matches!(e.raw_os_error(), Some(5 | 32 | 33)) => return Ok(TakeBack::Busy),
            Err(e) => return Err(e),
        };
        let now = snapshot_from_handle(&file)?;
        if !self.version.as_ref().is_some_and(|v| v.matches(&now)) {
            return Ok(TakeBack::Changed);
        }
        // FileDispositionInfo { DeleteFile: TRUE }
        let delete = 1u8;
        if unsafe { SetFileInformationByHandle(file.as_raw_handle(), 4, &delete, 1) } == 0 {
            let e = io::Error::last_os_error();
            return if matches!(e.raw_os_error(), Some(5 | 32 | 33)) { Ok(TakeBack::Busy) } else { Err(e) };
        }
        Ok(TakeBack::Removed)
    }

    #[cfg(not(windows))]
    fn remove_unchanged(&self) -> io::Result<TakeBack> {
        std::fs::remove_file(&self.path).map(|()| TakeBack::Removed)
    }
}

#[cfg(windows)]
fn win_snapshot_from_handle(file: &File) -> Option<DeferredFileSnapshot> {
    use std::os::windows::io::AsRawHandle;
    #[repr(C)]
    #[derive(Default)]
    struct FileTime {
        low: u32,
        high: u32,
    }
    #[repr(C)]
    #[derive(Default)]
    struct ByHandleFileInformation {
        file_attributes: u32,
        creation_time: FileTime,
        last_access_time: FileTime,
        last_write_time: FileTime,
        volume_serial_number: u32,
        file_size_high: u32,
        file_size_low: u32,
        number_of_links: u32,
        file_index_high: u32,
        file_index_low: u32,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandle(
            handle: *mut core::ffi::c_void,
            info: *mut ByHandleFileInformation,
        ) -> i32;
    }
    let mut info = ByHandleFileInformation::default();
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return None;
    }
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
    if (info.file_attributes & FILE_ATTRIBUTE_DIRECTORY) != 0 {
        return None;
    }
    let len = (u64::from(info.file_size_high) << 32) | u64::from(info.file_size_low);
    let has_index =
        info.volume_serial_number != 0 || info.file_index_high != 0 || info.file_index_low != 0;
    Some(DeferredFileSnapshot {
        len,
        modified: file.metadata().ok().and_then(|m| m.modified().ok()),
        volume_serial: has_index.then_some(info.volume_serial_number),
        index_high: info.file_index_high,
        index_low: info.file_index_low,
        creation_high: info.creation_time.high,
        creation_low: info.creation_time.low,
        write_high: info.last_write_time.high,
        write_low: info.last_write_time.low,
        changed: change_time(file),
    })
}

fn snapshot_from_metadata(meta: &std::fs::Metadata) -> io::Result<DeferredFileSnapshot> {
    if meta.is_dir() {
        return Err(io::Error::other("保存目标是目录，请选择文件"));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        let creation = meta.creation_time();
        let write = meta.last_write_time();
        Ok(DeferredFileSnapshot {
            len: meta.file_size(),
            modified: meta.modified().ok(),
            volume_serial: None,
            index_high: 0,
            index_low: 0,
            creation_high: (creation >> 32) as u32,
            creation_low: creation as u32,
            write_high: (write >> 32) as u32,
            write_low: write as u32,
            changed: None,
        })
    }
    #[cfg(not(windows))]
    {
        Ok(DeferredFileSnapshot {
            len: meta.len(),
            modified: meta.modified().ok(),
        })
    }
}

fn snapshot_from_handle(file: &File) -> io::Result<DeferredFileSnapshot> {
    #[cfg(windows)]
    if let Some(snap) = win_snapshot_from_handle(file) {
        return Ok(snap);
    }
    snapshot_from_metadata(&file.metadata()?)
}

fn capture_file_snapshot(path: &Path) -> io::Result<Option<DeferredFileSnapshot>> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_READ_ATTRIBUTES (0x80) inspects only MFT metadata without requesting data access,
        // avoiding whole-file reads over SMB and Defender on-access scans on the UI thread.
        const FILE_READ_ATTRIBUTES: u32 = 0x0000_0080;
        match File::options()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(1 | 2 | 4)
            .open(path)
        {
            Ok(file) => {
                if let Some(snap) = win_snapshot_from_handle(&file) {
                    return Ok(Some(snap));
                }
                return snapshot_from_metadata(&file.metadata()?).map(Some);
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(_) => {}
        }
    }
    match std::fs::metadata(path) {
        Ok(meta) => snapshot_from_metadata(&meta).map(Some),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn resolve_deferred_digest(path: &Path, expected_snap: &DeferredFileSnapshot) -> Result<[u8; 32]> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, CONFLICT_ERR).into());
        }
        Err(e) => {
            return Err(e).with_context(|| format!("无法核验保存目标 {}", path.display()));
        }
    };
    let before = snapshot_from_handle(&file)
        .with_context(|| format!("无法核验保存目标 {}", path.display()))?;
    if !expected_snap.matches(&before) {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, CONFLICT_ERR).into());
    }
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut total_read = 0u64;
    loop {
        let n = file
            .read(&mut buf)
            .with_context(|| format!("无法核验保存目标 {}", path.display()))?;
        if n == 0 {
            break;
        }
        total_read = total_read.saturating_add(n as u64);
        hasher.update(&buf[..n]);
    }
    let after = snapshot_from_handle(&file)
        .with_context(|| format!("无法核验保存目标 {}", path.display()))?;
    if total_read != expected_snap.len || !expected_snap.matches(&after) {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, CONFLICT_ERR).into());
    }
    Ok(hasher.finalize().into())
}

fn known_workbook_digest_nonblocking(
    wb: &Workbook,
    path: &Path,
) -> Option<crate::model::NonblockingDigest> {
    if let Some(source) = wb.package_revision.snapshot(Some(path)) {
        return Some(source.try_expected_or_pending());
    }
    wb.path
        .as_deref()
        .filter(|source| super::same_file(source, path))
        .and_then(|_| {
            wb.document_signature_source
                .or(wb.biff8_source)
                .or(wb.xlsb_source)
                .or_else(|| wb.office_source.as_ref().map(|source| source.original_digest))
        })
        .map(crate::model::NonblockingDigest::Ready)
}

fn known_workbook_digest(wb: &Workbook, path: &Path) -> Option<[u8; 32]> {
    // In-place saves compare with the opened version, even if the public
    // file has already been replaced or removed before Ctrl+S.
    wb.package_revision.expected(path).or_else(|| {
        wb.path
            .as_deref()
            .filter(|source| super::same_file(source, path))?;
        wb.document_signature_source
            .or(wb.biff8_source)
            .or(wb.xlsb_source)
            .or_else(|| {
                wb.office_source
                    .as_ref()
                    .map(|source| source.original_digest)
            })
    })
}

/// The exact destination and file contents approved for this save. A missing
/// destination may only be created. The worker must never recapture it.
#[derive(Clone, Debug)]
pub struct SaveTarget {
    path: PathBuf,
    pub(super) expected: Option<[u8; 32]>,
    deferred: Option<DeferredFileSnapshot>,
    pending_base: Option<std::sync::Arc<crate::model::BasePackage>>,
}

impl SaveTarget {
    pub fn capture(path: &Path) -> Result<Self> {
        let expected = match super::binary::native::digest(path) {
            Ok(digest) => Some(digest),
            Err(e)
                if e.downcast_ref::<io::Error>()
                    .is_some_and(|e| e.kind() == io::ErrorKind::NotFound) =>
            {
                None
            }
            Err(e) => {
                return Err(e).with_context(|| format!("无法核验保存目标 {}", path.display()));
            }
        };
        Ok(Self {
            path: path.to_owned(),
            expected,
            deferred: None,
            pending_base: None,
        })
    }

    /// Capture lightweight target file identity without reading file contents on the UI thread.
    /// Call [`SaveTarget::resolve`] on the background save worker before committing to stream
    /// SHA-256 and verify no external modification occurred since selection.
    pub fn capture_deferred(path: &Path) -> Result<Self> {
        let deferred = capture_file_snapshot(path)
            .with_context(|| format!("无法核验保存目标 {}", path.display()))?;
        Ok(Self {
            path: path.to_owned(),
            expected: None,
            deferred,
            pending_base: None,
        })
    }

    /// Create-only exports always require an unused path, including when a
    /// destination appears after file selection but before the worker starts.
    pub fn new_file(path: &Path) -> Result<Self> {
        anyhow::ensure!(
            !path.try_exists()?,
            "请选择尚不存在的新文件名，已有文件已保留"
        );
        Ok(Self {
            path: path.to_owned(),
            expected: None,
            deferred: None,
            pending_base: None,
        })
    }

    pub fn for_workbook(wb: &Workbook, path: &Path) -> Result<Self> {
        match known_workbook_digest(wb, path) {
            Some(digest) => Ok(Self {
                path: path.to_owned(),
                expected: Some(digest),
                deferred: None,
                pending_base: None,
            }),
            None => Self::capture(path),
        }
    }

    /// Non-blocking UI-thread target binding for workbook saves:
    /// reuses any precomputed or in-flight open-time retain immediately (zero disk I/O),
    /// and otherwise records lightweight file identity so the background save worker streams
    /// SHA-256 off the UI thread.
    pub fn prepare_deferred(wb: &Workbook, path: &Path) -> Result<Self> {
        match known_workbook_digest_nonblocking(wb, path) {
            Some(crate::model::NonblockingDigest::Ready(digest)) => Ok(Self {
                path: path.to_owned(),
                expected: Some(digest),
                deferred: None,
                pending_base: None,
            }),
            Some(crate::model::NonblockingDigest::Pending(base)) => Ok(Self {
                path: path.to_owned(),
                expected: None,
                deferred: None,
                pending_base: Some(base),
            }),
            None => Self::capture_deferred(path),
        }
    }

    pub(super) fn has_pending_base(&self) -> bool {
        self.pending_base.is_some()
    }

    /// Resolve any deferred target identity or in-flight open retain into an authoritative
    /// SHA-256 digest on a worker thread, failing closed if another process modified or
    /// removed the target since selection.
    pub fn resolve(self) -> Result<Self> {
        if let Some(base) = self.pending_base {
            if let Some(digest) = base.wait_digest() {
                return Ok(Self {
                    path: self.path,
                    expected: Some(digest),
                    deferred: None,
                    pending_base: None,
                });
            }
            anyhow::bail!("打开时的基准文件摘要不可用，为避免覆盖外部修改请重新打开后再保存");
        }
        let Some(snapshot) = self.deferred else {
            return Ok(self);
        };
        let digest = resolve_deferred_digest(&self.path, &snapshot)?;
        Ok(Self {
            path: self.path,
            expected: Some(digest),
            deferred: None,
            pending_base: None,
        })
    }

    /// Whether whole-file SHA-256 hashing is deferred until [`SaveTarget::resolve`].
    pub fn is_deferred(&self) -> bool {
        self.deferred.is_some()
    }

    /// Digest bound to this target. Commit still verifies the file before replacing it.
    pub fn expected_digest(&self) -> Option<[u8; 32]> {
        self.expected
            .or_else(|| self.pending_base.as_ref().and_then(|base| base.wait_digest()))
    }

    pub fn exists_at_selection(&self) -> bool {
        self.expected.is_some() || self.deferred.is_some() || self.pending_base.is_some()
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Publish an export only when the selected destination is still the approved version.
    /// The producer receives a same-volume temporary path with the requested extension.
    pub fn write_export<T>(&self, write: impl FnOnce(&Path) -> Result<T>) -> Result<T> {
        let resolved = if self.deferred.is_some() || self.pending_base.is_some() {
            Some(self.clone().resolve()?)
        } else {
            None
        };
        let target = resolved.as_ref().unwrap_or(self);
        let parent = target
            .path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let suffix = target
            .path
            .extension()
            .map(|s| format!(".{}", s.to_string_lossy()))
            .unwrap_or_default();
        let temp = tempfile::Builder::new()
            .prefix(".cellan-export-")
            .suffix(&suffix)
            .tempfile_in(parent)?
            .into_temp_path();
        let result = write(&temp)?;
        std::fs::File::options()
            .write(true)
            .open(&temp)?
            .sync_all()?;
        target.commit_export(&temp)?;
        Ok(result)
    }

    pub(crate) fn commit_export(&self, staged: &Path) -> io::Result<()> {
        let saved_digest = super::binary::native::digest(staged).map_err(io::Error::other)?;
        self.commit(staged, saved_digest)
    }

    pub(super) fn commit(&self, staged: &Path, saved_digest: [u8; 32]) -> io::Result<()> {
        let target = self.path();
        let expected = match (self.expected, &self.pending_base, &self.deferred) {
            (Some(digest), _, _) => Some(digest),
            (None, Some(base), _) => match base.wait_digest() {
                Some(digest) => Some(digest),
                None => {
                    return Err(io::Error::other(
                        "打开时的基准文件摘要不可用，为避免覆盖外部修改请重新打开后再保存",
                    ));
                }
            },
            (None, None, Some(snapshot)) => Some(
                resolve_deferred_digest(target, snapshot)
                    .map_err(|e| e.downcast::<io::Error>().unwrap_or_else(io::Error::other))?,
            ),
            (None, None, None) => None,
        };
        if let Some(expected) = expected {
            #[cfg(windows)]
            return crate::document_sign::replace_verified(target, staged, expected, saved_digest)
                .map_err(|e| e.downcast::<io::Error>().unwrap_or_else(io::Error::other));
            #[cfg(not(windows))]
            {
                let _ = saved_digest;
                static COMMIT: std::sync::Mutex<()> = std::sync::Mutex::new(());
                let _commit = COMMIT.lock().unwrap_or_else(|e| e.into_inner());
                if super::binary::native::digest(target).ok() != Some(expected) {
                    return Err(io::Error::new(io::ErrorKind::AlreadyExists, CONFLICT_ERR));
                }
                return std::fs::rename(staged, target);
            }
        }
        // persist_noclobber uses a same-volume non-replacing move on Windows.
        // Keep ownership of the caller's stage on failure for its retry/cleanup.
        let mut temporary = tempfile::TempPath::try_from_path(staged.to_owned())?;
        temporary.disable_cleanup(true);
        temporary.persist_noclobber(target).map_err(|failure| {
            let error = failure.error;
            if error.kind() == io::ErrorKind::AlreadyExists {
                io::Error::new(error.kind(), "保存目标已由其他进程创建，请重新选择文件名")
            } else {
                error
            }
        })
    }
}

/// Write a new file under a private name beside `path`, then publish it. Readers never see
/// a partial file, and one that appears at `path` meanwhile is kept (`AlreadyExists`).
pub fn write_new_file<T>(
    path: &Path,
    write: impl FnOnce(&mut std::fs::File) -> io::Result<T>,
) -> io::Result<T> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let (mut file, mut staged) = tempfile::Builder::new()
        .prefix(".cellan-export-")
        .tempfile_in(parent)?
        .into_parts();
    let result = write(&mut file)?;
    drop(file);
    let mut waits = [15u64, 25, 40, 60, 90, 120, 150].into_iter();
    loop {
        let Err(failure) = staged.persist_noclobber(path) else { return Ok(result) };
        // A scanner may hold the finished file for a moment. Never retry over another file.
        let busy = cfg!(windows) && matches!(failure.error.raw_os_error(), Some(5 | 32 | 33));
        match waits.next().filter(|_| busy && !path.try_exists().unwrap_or(true)) {
            Some(ms) => std::thread::sleep(std::time::Duration::from_millis(ms)),
            None if busy && path.try_exists().unwrap_or(false) => {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            None => return Err(failure.error),
        }
        staged = failure.path;
    }
}

/// Publish a complete export folder without replacing another user's directory.
/// Retries transient Windows antivirus/search-indexer sharing violations (`5 | 32 | 33`)
/// with bounded backoff before failing.
pub fn export_folder(
    parent: &Path,
    base: &str,
    first_suffix: u32,
    write: impl FnOnce(&Path) -> Result<()>,
) -> Result<PathBuf> {
    let stage = tempfile::Builder::new().prefix(".cellan-export-").tempdir_in(parent)?;
    write(stage.path())?;
    let mut suffix: Option<u32> = None;
    loop {
        let name = suffix.map_or_else(|| base.to_owned(), |n| format!("{base} ({n})"));
        let path = parent.join(name);
        if !path.try_exists()? {
            let mut waits = [15u64, 25, 40, 60, 90, 120, 150].into_iter();
            loop {
                // Windows never replaces an existing directory with a directory rename.
                match std::fs::rename(stage.path(), &path) {
                    Ok(()) => return Ok(path),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists || path.try_exists()? => {
                        break;
                    }
                    Err(e) => {
                        let busy =
                            cfg!(windows) && matches!(e.raw_os_error(), Some(5 | 32 | 33));
                        match waits.next().filter(|_| busy) {
                            Some(ms) => std::thread::sleep(std::time::Duration::from_millis(ms)),
                            None => return Err(e.into()),
                        }
                    }
                }
            }
        }
        suffix = Some(match suffix {
            None => first_suffix,
            Some(n) => n.checked_add(1).context("导出目录名称已用尽")?,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cell, Value};

    /// The approved version is fixed when the user picks the file, not when the worker first
    /// reads it: a rewrite of the same size that puts the old write time back is a change too.
    #[cfg(windows)]
    #[test]
    fn m314x_an_equal_sized_update_before_the_first_digest_is_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report.csv");
        for resized in [false, true] {
            std::fs::write(&path, "1,2").unwrap();
            let old = std::fs::metadata(&path).unwrap().modified().unwrap();
            let target = SaveTarget::capture_deferred(&path).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(40));
            let update = if resized { "78" } else { "7,8" };
            std::fs::write(&path, update).unwrap();
            File::options().write(true).open(&path).unwrap().set_modified(old).unwrap();
            assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), old);
            assert!(target.clone().resolve().is_err());
            assert!(target.write_export(|stage| Ok(std::fs::write(stage, "3,4")?)).is_err());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), update);
        }
        // Reading the file, as a virus scanner or a preview does, is not a change.
        std::fs::write(&path, "1,2").unwrap();
        let target = SaveTarget::capture_deferred(&path).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(40));
        std::fs::read(&path).unwrap();
        target.write_export(|stage| Ok(std::fs::write(stage, "3,4")?)).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "3,4");
    }

    #[test]
    fn prepare_deferred_reuses_known_workbook_digest_without_deferral() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("known.xlsx");
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Text("hello".into()),
                formula: None,
            },
        );
        crate::xlsx::save(&path, &wb).unwrap();
        let loaded = crate::xlsx::load(&path).unwrap();

        let target = SaveTarget::prepare_deferred(&loaded, &path).unwrap();
        assert!(!target.is_deferred(), "loaded workbook has known digest and needs no deferred read");
        assert!(target.exists_at_selection());
        assert_eq!(
            target.expected_digest(),
            SaveTarget::capture(&path).unwrap().expected_digest()
        );
    }

    #[test]
    fn prepare_deferred_defers_hashing_and_detects_external_changes_before_and_after_resolve() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("existing.xlsx");
        std::fs::write(&path, b"original-payload-v1").unwrap();

        // A blank workbook without package_revision mimics a Save As / stale-digest path where
        // SaveTarget::for_workbook previously read & hashed the full target on the UI thread.
        let wb = Workbook::new_blank();
        let deferred = SaveTarget::prepare_deferred(&wb, &path).unwrap();
        assert!(deferred.is_deferred(), "existing file without known digest must defer SHA-256");
        assert!(deferred.exists_at_selection());
        assert!(
            deferred.expected_digest().is_none(),
            "UI-thread prepare_deferred must not compute whole-file SHA-256 synchronously"
        );

        // Unchanged file resolves to the exact same digest as synchronous SaveTarget::capture.
        let resolved = deferred.clone().resolve().unwrap();
        assert!(!resolved.is_deferred());
        assert_eq!(
            resolved.expected_digest(),
            SaveTarget::capture(&path).unwrap().expected_digest()
        );

        // External atomic replacement before resolve must fail closed and preserve external bytes.
        let external_v2 = b"external-writer-v2";
        let staging = dir.path().join("external.tmp");
        std::fs::write(&staging, external_v2).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::fs::rename(&staging, &path).unwrap();

        let err = deferred.clone().resolve().unwrap_err();
        assert!(
            err.to_string().contains("其他进程"),
            "resolve must report external conflict, got: {err:#}"
        );
        let export_err = deferred
            .write_export(|tmp| {
                std::fs::write(tmp, b"should-not-overwrite")?;
                Ok(())
            })
            .unwrap_err();
        assert!(
            export_err.to_string().contains("其他进程"),
            "write_export on stale deferred target must fail closed, got: {export_err:#}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), external_v2);

        // External modification after resolve (before commit) must also fail closed.
        let after_err = resolved
            .write_export(|tmp| {
                std::fs::write(tmp, b"should-not-overwrite-2")?;
                Ok(())
            })
            .unwrap_err();
        assert!(
            after_err.to_string().contains("其他进程"),
            "resolved target commit must reject post-resolve changes, got: {after_err:#}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), external_v2);

        // External deletion before resolve must also fail closed.
        let deferred_v2 = SaveTarget::prepare_deferred(&wb, &path).unwrap();
        assert!(deferred_v2.is_deferred());
        std::fs::remove_file(&path).unwrap();
        let del_err = deferred_v2.resolve().unwrap_err();
        assert!(
            del_err.to_string().contains("其他进程"),
            "resolve after external removal must fail closed, got: {del_err:#}"
        );
    }

    #[test]
    fn prepare_deferred_missing_file_rejects_concurrent_creation_without_clobber() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("brand-new.csv");
        let wb = Workbook::new_blank();

        let target = SaveTarget::prepare_deferred(&wb, &path).unwrap();
        assert!(!target.is_deferred());
        assert!(!target.exists_at_selection());
        assert!(target.expected_digest().is_none());

        std::fs::write(&path, b"raced-creator").unwrap();
        let err = target
            .write_export(|tmp| {
                std::fs::write(tmp, b"our-export")?;
                Ok(())
            })
            .unwrap_err();
        assert!(
            err.to_string().contains("其他进程"),
            "missing target created concurrently must fail noclobber, got: {err:#}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"raced-creator");
    }

    #[test]
    fn prepare_deferred_never_falls_back_to_disk_when_async_retain_finishes_or_lacks_digest() {
        let dir = tempfile::tempdir().unwrap();

        // Case A: completed async retain with missing digest (`done == true && digest == None`)
        // must never fall through to `capture_deferred(path)` and silently adopt external disk edits.
        let fail_closed_path = dir.path().join("fail-closed.xlsx");
        std::fs::write(&fail_closed_path, b"external-writer-modified").unwrap();
        let (base, blocker) = crate::model::BasePackage::retained_temp_blocked_for_test(
            dir.path().join("unused-temp.xlsx"),
        );
        blocker.finish(false);
        let mut wb = Workbook::new_blank();
        wb.path = Some(fail_closed_path.clone());
        wb.package_revision.set(Some(crate::model::PackageSource::new_async(
            fail_closed_path.clone(),
            true,
            base,
        )));

        let target = SaveTarget::prepare_deferred(&wb, &fail_closed_path).unwrap();
        assert!(
            !target.is_deferred(),
            "known PackageSource must never fall back to capture_deferred(path)"
        );
        assert!(target.has_pending_base());
        assert!(target.exists_at_selection());
        assert!(
            target.clone().resolve().is_err(),
            "missing async retain digest must fail closed instead of accepting current disk bytes"
        );
        let export_err = target
            .write_export(|tmp| {
                std::fs::write(tmp, b"should-not-overwrite")?;
                Ok(())
            })
            .unwrap_err();
        assert!(
            export_err.to_string().contains("摘要不可用"),
            "commit/write_export must fail closed, got: {export_err:#}"
        );
        assert_eq!(std::fs::read(&fail_closed_path).unwrap(), b"external-writer-modified");

        // Case B: single-lock atomic handoff across concurrent async retain completion.
        let race_path = dir.path().join("race-open.xlsx");
        let mut orig = Workbook::new_blank();
        orig.sheets[0].set(0, 0, Cell { value: Value::Number(42.0), formula: None });
        crate::xlsx::save(&race_path, &orig).unwrap();
        let opened_digest = SaveTarget::capture(&race_path).unwrap().expected_digest().unwrap();

        let gate = crate::model::OpenRetainPauseGate::new();
        crate::model::install_open_retain_pause_for_test(&race_path, std::sync::Arc::clone(&gate));
        let loaded = crate::xlsx::load(&race_path).unwrap();
        assert!(gate.wait_entered(std::time::Duration::from_secs(5)));

        let gate_rel = std::sync::Arc::clone(&gate);
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(2));
            gate_rel.release();
        });
        for _ in 0..200 {
            let t = SaveTarget::prepare_deferred(&loaded, &race_path).unwrap();
            assert!(!t.is_deferred(), "must never race into deferred disk capture");
            assert!(t.exists_at_selection());
            assert_eq!(t.resolve().unwrap().expected_digest(), Some(opened_digest));
        }
        releaser.join().unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn export_folder_retries_transient_directory_lock() {
        use std::os::windows::fs::OpenOptionsExt;
        let parent = tempfile::tempdir().unwrap();
        let holder: std::sync::Mutex<Option<std::thread::JoinHandle<()>>> =
            std::sync::Mutex::new(None);
        let out = export_folder(parent.path(), "拆分结果", 1, |stage| {
            let file_path = stage.join("a.xlsx");
            std::fs::write(&file_path, b"data")?;
            // 持有目录内文件的共享读句柄（无 FILE_SHARE_DELETE），在 Windows 上会短暂阻止父目录 rename（OS 5/32）
            let held = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(&file_path)?;
            let handle = std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(60));
                drop(held);
            });
            *holder.lock().unwrap() = Some(handle);
            Ok(())
        })
        .unwrap();
        if let Some(h) = holder.lock().unwrap().take() {
            h.join().unwrap();
        }
        assert_eq!(out, parent.path().join("拆分结果"));
        assert_eq!(std::fs::read(out.join("a.xlsx")).unwrap(), b"data");
    }
}
