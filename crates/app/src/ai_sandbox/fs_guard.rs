//! Filesystem security boundary for CELLAN's Python sandbox:
//! 1. `ReadOnlyMounts`: Windows-safe confined read-only virtual filesystem serving
//!    both Python's `pathlib`/`os`/`open` (`OsFunctionCall`) and CELLAN host helpers
//!    (`list_files`, `read_text`, `read_table`, `image_info`, `wb_insert_image`).
//!    - Natively supports local paths, UNC network shares (`\\server\share\...`),
//!      mapped network drives (`Z:\...`), paths > 260 chars (`\\?\...`), Windows
//!      case-insensitive lookups, and OneDrive/DLP non-symlink reparse points without
//!      relying on `cap-primitives` Windows `get_path()` / `NtCreateFile` quirks.
//!    - Enforces strict read-only policy, component-wise symlink & NTFS junction
//!      confinement, virtual root `/` listing, and thorough host-path scrubbing.
//! 2. `CreateOnlyOutputDir`: strictly create-only output folder guard that validates
//!    relative virtual paths, blocks symlinks/junctions/traversal/reserved names,
//!    enforces extension allowlist + size quotas, and atomically creates brand-new files
//!    under a private name, published once complete (never overwriting or deleting existing files).

use std::collections::{BTreeSet, VecDeque};
use std::fmt;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Write};
use std::path::{Component, Path, PathBuf, Prefix};
use std::time::SystemTime;

use monty_fs::{MountCallOutcome, MountError};
use monty_types::scan::{EntryInfo, Listing, ScanArgs, ScanSource, collect_scan};
use monty_types::{
    MontyException, MontyFileHandle, MontyObject, OsFunctionCall, UnicodeErrorData,
    dir_stat, file_stat, normalize_virtual_path, utf8_error_reason,
};
use serde::{Deserialize, Serialize};

use super::SandboxCancel;
use super::protocol::{HostExcType, HostResponse, MountSpec, SandboxProgress};

/// Strict allowlist of file extensions allowed inside the Create-Only output directory.
pub const ALLOWED_OUTPUT_EXTS: &[&str] = &[
    "xlsx", "csv", "txt", "json", "png", "jpg", "jpeg", "gif", "bmp", "webp",
];

/// Default maximum size of a single created output file (20 MiB).
pub const DEFAULT_OUTPUT_MAX_FILE_BYTES: usize = 20 * 1024 * 1024;
/// Default maximum cumulative output bytes across one script run (64 MiB).
pub const DEFAULT_OUTPUT_MAX_TOTAL_BYTES: usize = 64 * 1024 * 1024;
/// Default maximum number of created output files in one script run.
pub const DEFAULT_OUTPUT_MAX_FILES: usize = 200;

const MAX_LIST_ENTRIES_HARD_CAP: usize = 20_000;
const MAX_LIST_DIRS_VISITED: usize = 10_000;
const MAX_VIRTUAL_DEPTH: usize = 32;
const MAX_VIRTUAL_PATH_BYTES: usize = 4_096;
const MAX_VIRTUAL_COMPONENT_BYTES: usize = 255;
const MAX_VIRTUAL_COMPONENTS: usize = 64;
const MAX_MONTY_READ_BYTES: u64 = 50 * 1024 * 1024;
const MAX_SCAN_VISITS: u64 = 200_000;
const LISTING_ENTRY_OVERHEAD: u64 = 128;
const MAX_OUTPUT_DEPTH: usize = 16;
const MAX_OUTPUT_SEGMENT_BYTES: usize = 200;
const MAX_OUTPUT_PATH_BYTES: usize = 512;

/// Sanitizes a host filename into a safe single virtual segment under `/files/...`.
fn sanitize_virtual_file_name(path: &Path) -> String {
    let raw = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .trim();
    let mut cleaned: String = raw
        .chars()
        .map(|c| {
            if c == '/' || c == '\\' || c == ':' || c == '\0' || (c as u32) < 0x20 || c == '\x7f' {
                '_'
            } else {
                c
            }
        })
        .collect();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        cleaned = "file".to_owned();
    }
    cleaned
}

/// Maps user-selected read-only host directories and single files to clean virtual paths:
/// - Directories -> `/input`, `/input_2`, `/input_3`, ...
/// - Single files -> `/files/<filename>` (deduplicated as `2_<filename>`, ...)
#[must_use]
pub fn mount_specs_from_paths(paths: &[PathBuf]) -> Vec<MountSpec> {
    mount_specs_with_types(paths, |p| fs::metadata(p).is_ok_and(|m| m.is_file()))
}

pub(crate) fn mount_specs_with_types(
    paths: &[PathBuf],
    is_file: impl Fn(&Path) -> bool,
) -> Vec<MountSpec> {
    let mut specs = Vec::with_capacity(paths.len());
    let mut dir_idx = 0usize;
    let mut used_file_names: BTreeSet<String> = BTreeSet::new();
    for host_path in paths {
        let is_file = is_file(host_path);
        let virtual_path = if is_file {
            let base = sanitize_virtual_file_name(host_path);
            let mut candidate = base.clone();
            let mut n = 2usize;
            while !used_file_names.insert(candidate.to_lowercase()) {
                candidate = format!("{n}_{base}");
                n += 1;
            }
            format!("/files/{candidate}")
        } else {
            dir_idx += 1;
            if dir_idx == 1 {
                "/input".to_owned()
            } else {
                format!("/input_{dir_idx}")
            }
        };
        specs.push(MountSpec {
            virtual_path,
            host_path: host_path.clone(),
        });
    }
    specs
}

/// Returns the assigned virtual path for `paths[idx]` consistent with [`mount_specs_from_paths`].
#[must_use]
pub fn virtual_path_for_mount(paths: &[PathBuf], idx: usize) -> Option<String> {
    mount_specs_from_paths(paths)
        .into_iter()
        .nth(idx)
        .map(|s| s.virtual_path)
}

/// Configuration for the optional Create-Only output directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputDirSpec {
    pub host_path: PathBuf,
    pub max_file_bytes: usize,
    pub max_total_bytes: usize,
    pub max_files: usize,
    /// When `true`, lazily creates `host_path` on the first actual file write rather than
    /// requiring the directory to already exist at initialization time.
    #[serde(default)]
    pub create_if_missing: bool,
}

impl OutputDirSpec {
    #[must_use]
    pub fn new(host_path: PathBuf) -> Self {
        Self {
            host_path,
            max_file_bytes: DEFAULT_OUTPUT_MAX_FILE_BYTES,
            max_total_bytes: DEFAULT_OUTPUT_MAX_TOTAL_BYTES,
            max_files: DEFAULT_OUTPUT_MAX_FILES,
            create_if_missing: false,
        }
    }

    #[must_use]
    pub fn new_lazy(host_path: PathBuf) -> Self {
        Self {
            create_if_missing: true,
            ..Self::new(host_path)
        }
    }
}

/// Structured, host-path-scrubbed filesystem guard error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuardError {
    pub exc_type: HostExcType,
    pub message: String,
}

impl GuardError {
    #[must_use]
    pub fn new(exc_type: HostExcType, message: impl Into<String>) -> Self {
        Self {
            exc_type,
            message: message.into(),
        }
    }

    #[allow(dead_code)]
    #[must_use]
    pub fn into_monty_exception(self) -> MontyException {
        MontyException::new(self.exc_type.into_exc_type(), Some(self.message))
    }
}

impl fmt::Display for GuardError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.exc_type, self.message)
    }
}

impl std::error::Error for GuardError {}

impl From<GuardError> for HostResponse {
    fn from(err: GuardError) -> Self {
        HostResponse::Err {
            exc_type: err.exc_type,
            message: err.message,
        }
    }
}

/// Sanitized virtual metadata for a file or directory under a read-only mount.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VirtualFileEntry {
    pub path: String,
    pub name: String,
    pub stem: String,
    pub ext: String,
    pub size: u64,
    /// Last-modified time as Unix epoch milliseconds (0 if unavailable).
    #[serde(default)]
    pub mtime_ms: i64,
    pub is_file: bool,
    pub is_dir: bool,
}

/// Offset counts only matching entries. Keep a one-entry lookahead, so exactly
/// filling a page is distinguishable from cutting off the next result.
#[derive(Default)]
pub(crate) struct FilePage {
    pub entries: Vec<VirtualFileEntry>,
    pub has_more: bool,
    pub incomplete: bool,
    skip: usize,
    limit: usize,
}

impl FilePage {
    fn push(&mut self, entry: VirtualFileEntry) {
        if self.skip > 0 {
            self.skip -= 1;
        } else if self.entries.len() < self.limit {
            self.entries.push(entry);
        } else {
            self.has_more = true;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MountKind {
    Directory,
    SingleFile,
}

#[derive(Debug, Clone)]
struct MountPoint {
    virtual_path: String,
    canonical_root: PathBuf,
    kind: MountKind,
}

// Only virtual listing metadata is reusable, never authorization to open a
// file. Each page resolves the requested mount again. Links are rechecked.
#[derive(Clone, Copy)]
enum ListedKind {
    File(u64, i64),
    Directory(i64),
    Link,
    Other,
    Retry,
}

struct SortedDirectory {
    modified: SystemTime,
    entries: Vec<(String, ListedKind)>,
    incomplete: bool,
}

#[derive(Default)]
struct ListingIndex {
    // Resume at the lookahead entry for a sequential, non-recursive query.
    cursor: Option<ListingCursor>,
    directories: std::collections::HashMap<PathBuf, SortedDirectory>,
    // Oversize folders are enumerated afresh, but a continuation must
    // still reject an offset from a different version of the directory.
    uncached_stamps: std::collections::HashMap<PathBuf, SystemTime>,
    bytes: usize,
}

struct ListingCursor {
    path: PathBuf,
    extensions: Option<BTreeSet<String>>,
    include_dirs: bool,
    offset: usize,
    position: usize,
}

// Budget per listing, shared across all visited directories, never per page.
const LISTING_RETAIN_BYTES: usize = 16 * 1024 * 1024;

/// Confined, strictly read-only mounted input directories and single files backed by `std::fs`.
pub struct ReadOnlyMounts {
    /// Sorted by `virtual_path.len()` descending for longest-prefix routing.
    mounts: Vec<MountPoint>,
    /// Registration order (used for `specs()` and deterministic synthetic directory listings).
    specs: Vec<MountSpec>,
    scrub_prefixes: Vec<String>,
    #[cfg(windows)]
    scrub_prefixes_lower: Vec<String>,
    min_scrub_prefix_len: usize,
    all_scrub_prefixes_have_sep: bool,
    listing: ListingIndex,
    listing_budget: usize,
}

impl ReadOnlyMounts {
    /// Opens and validates all configured read-only mounts (directories and single files).
    pub fn from_specs(specs: &[MountSpec]) -> Result<Self, GuardError> {
        let mut mounts: Vec<MountPoint> = Vec::with_capacity(specs.len());
        let mut normalized_specs = Vec::with_capacity(specs.len());
        let mut scrub_set = BTreeSet::new();

        for spec in specs {
            let vpath = validate_mount_virtual_path(&spec.virtual_path)?;
            collect_scrub_variants(&spec.host_path, &mut scrub_set);
            if let Some(parent) = spec.host_path.parent() {
                collect_scrub_variants(parent, &mut scrub_set);
            }

            let meta = fs::metadata(&spec.host_path).map_err(|_| {
                GuardError::new(
                    HostExcType::FileNotFoundError,
                    format!("挂载目标不存在或无法访问: {vpath}"),
                )
            })?;
            if vpath.starts_with("/files/") && !meta.is_file() {
                return Err(GuardError::new(
                    HostExcType::ValueError,
                    format!("所选文件的类型已改变，请移除后重新选择：{vpath}"),
                ));
            }
            let kind = if meta.is_dir() {
                MountKind::Directory
            } else if meta.is_file() {
                MountKind::SingleFile
            } else {
                return Err(GuardError::new(
                    HostExcType::ValueError,
                    format!("挂载目标不是有效文件夹或文件: {vpath}"),
                ));
            };
            let canon = normalize_host_dir(&spec.host_path, &vpath)?;
            collect_scrub_variants(&canon, &mut scrub_set);
            if let Some(parent) = canon.parent() {
                collect_scrub_variants(parent, &mut scrub_set);
            }

            if let Some(existing) = mounts.iter().find(|existing| {
                existing.virtual_path == vpath
                    || (kind == MountKind::Directory
                        && existing.kind == MountKind::Directory
                        && (path_is_within(&canon, &existing.canonical_root)
                            || path_is_within(&existing.canonical_root, &canon)))
            }) {
                return Err(GuardError::new(
                    HostExcType::ValueError,
                    format!(
                        "挂载目录存在重叠（{vpath} 与 {}），请移除重复或包含关系的文件夹",
                        existing.virtual_path
                    ),
                ));
            }

            let insert_at = mounts
                .partition_point(|existing| existing.virtual_path.len() > vpath.len());
            mounts.insert(
                insert_at,
                MountPoint {
                    virtual_path: vpath.clone(),
                    canonical_root: canon.clone(),
                    kind,
                },
            );
            normalized_specs.push(MountSpec {
                virtual_path: vpath,
                host_path: canon,
            });
        }

        let mut scrub_prefixes: Vec<String> =
            scrub_set.into_iter().filter(|p| !p.is_empty()).collect();
        scrub_prefixes.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        let min_scrub_prefix_len = scrub_prefixes
            .iter()
            .map(String::len)
            .min()
            .unwrap_or(usize::MAX);
        let all_scrub_prefixes_have_sep = !scrub_prefixes.is_empty()
            && scrub_prefixes
                .iter()
                .all(|p| p.contains('\\') || p.contains('/'));
        #[cfg(windows)]
        let scrub_prefixes_lower: Vec<String> =
            scrub_prefixes.iter().map(|p| p.to_lowercase()).collect();

        Ok(Self {
            mounts,
            specs: normalized_specs,
            scrub_prefixes,
            #[cfg(windows)]
            scrub_prefixes_lower,
            min_scrub_prefix_len,
            all_scrub_prefixes_have_sep,
            listing: ListingIndex::default(),
            listing_budget: LISTING_RETAIN_BYTES,
        })
    }

    #[allow(dead_code)]
    #[must_use]
    pub fn specs(&self) -> &[MountSpec] {
        &self.specs
    }

    /// Returns the preferred default virtual directory for `list_files()` when the caller omits
    /// an explicit path (`/input` if a folder is mounted, otherwise `/files` if files are attached).
    #[must_use]
    pub fn default_list_dir(&self) -> &'static str {
        if self
            .mounts
            .iter()
            .any(|m| m.virtual_path == "/input" || m.virtual_path.starts_with("/input/"))
        {
            "/input"
        } else if self.is_synthetic_dir("/files") {
            "/files"
        } else {
            "/input"
        }
    }

    /// Routes an interpreter `OsFunctionCall` through the confined read-only mounts.
    ///
    /// Defense-in-depth: rejects write operations upfront even before path lookup.
    #[allow(dead_code)]
    pub fn handle_os_call(&mut self, call: OsFunctionCall) -> MountCallOutcome {
        self.handle_os_call_with_progress(call, None, None)
    }

    /// Routes an interpreter `OsFunctionCall` through the confined read-only mounts
    /// while periodically refreshing `progress` and checking `cancel` during scans
    /// and directory listings.
    ///
    /// Defense-in-depth: rejects write operations upfront even before path lookup.
    pub fn handle_os_call_with_progress(
        &mut self,
        call: OsFunctionCall,
        progress: Option<&SandboxProgress>,
        cancel: Option<&SandboxCancel>,
    ) -> MountCallOutcome {
        touch_progress(progress);
        let is_mutating_open = matches!(&call, OsFunctionCall::Open(a) if a.mode.writable());
        if call.is_write() || is_mutating_open {
            let vpath = call
                .fs_primary_path()
                .unwrap_or("<write>")
                .to_owned();
            return MountCallOutcome::Handled(Err(MountError::ReadOnly(vpath)));
        }
        let Some(raw_path) = call.fs_primary_path().map(str::to_owned) else {
            return MountCallOutcome::NotHandled(call);
        };
        if is_cancelled(cancel) {
            return MountCallOutcome::Handled(Err(cancelled_mount_error(&raw_path)));
        }

        // O(1) length limit first, then NUL byte check (matching CPython/monty-fs semantics).
        let pre_err = reject_overlong_virtual_path(&raw_path).err().or_else(|| {
            raw_path
                .contains('\0')
                .then(|| MountError::EmbeddedNullByte(call.embedded_null_message(false)))
        });
        if let Some(err) = pre_err {
            return MountCallOutcome::Handled(if call.is_existence_check() {
                Ok(MontyObject::bool(false))
            } else {
                Err(err)
            });
        }

        // Reject host-shaped paths (Windows drives, UNC backslashes, NTFS ADS `:`, relative non-POSIX).
        if !raw_path.starts_with('/')
            || raw_path.contains('\\')
            || has_windows_drive_prefix(&raw_path)
        {
            return MountCallOutcome::Handled(Err(MountError::PathEscape {
                virtual_path: raw_path,
            }));
        }

        let has_dotdot = raw_path.split('/').any(|seg| seg == "..");
        let norm = normalize_virtual_path(&raw_path).into_owned();

        // Synthetic read-only virtual parent directories (`/` and `/files` when single files are attached).
        if self.is_synthetic_dir(&norm) {
            return MountCallOutcome::Handled(
                self.handle_synthetic_dir_call(&norm, call, progress, cancel),
            );
        }

        let Some(mount_idx) = self.find_mount_index(&norm) else {
            if has_dotdot {
                return MountCallOutcome::Handled(Err(MountError::PathEscape {
                    virtual_path: raw_path,
                }));
            }
            if call.is_existence_check() {
                return MountCallOutcome::Handled(Ok(MontyObject::bool(false)));
            }
            if norm.starts_with("/files/") && self.is_synthetic_dir("/files") {
                return MountCallOutcome::Handled(Err(mount_not_found(&norm)));
            }
            return MountCallOutcome::NotHandled(call);
        };

        MountCallOutcome::Handled(self.execute_on_mount(mount_idx, &norm, call, progress, cancel))
    }

    /// Returns `true` when at least one host path prefix must be scrubbed from
    /// strings returned to the worker or surfaced in error messages.
    #[inline]
    #[must_use]
    pub(crate) fn has_scrub_prefixes(&self) -> bool {
        !self.scrub_prefixes.is_empty()
    }

    #[inline]
    fn might_match_scrub_prefix(&self, s: &str) -> bool {
        if self.scrub_prefixes.is_empty() || s.len() < self.min_scrub_prefix_len {
            return false;
        }
        if self.all_scrub_prefixes_have_sep
            && !s.as_bytes().iter().any(|&b| b == b'\\' || b == b'/')
        {
            return false;
        }
        true
    }

    /// Returns `true` if `s` contains any mounted host path prefix that would be scrubbed.
    #[must_use]
    pub(crate) fn needs_sanitize(&self, s: &str) -> bool {
        if !self.might_match_scrub_prefix(s) {
            return false;
        }
        #[cfg(windows)]
        {
            let hay_lower = s.to_lowercase();
            self.scrub_prefixes
                .iter()
                .zip(&self.scrub_prefixes_lower)
                .any(|(prefix, prefix_lower)| {
                    if s.len() < prefix.len() || !hay_lower.contains(prefix_lower.as_str()) {
                        return false;
                    }
                    if hay_lower.len() != s.len() || prefix_lower.len() != prefix.len() {
                        s.contains(prefix.as_str())
                    } else {
                        true
                    }
                })
        }
        #[cfg(not(windows))]
        {
            self.scrub_prefixes
                .iter()
                .any(|prefix| s.len() >= prefix.len() && s.contains(prefix.as_str()))
        }
    }

    /// Scrubs all mounted host path prefixes from `s` in place without allocating
    /// when `s` does not match any prefix. Returns `true` if `s` was modified.
    pub(crate) fn sanitize_str_in_place(&self, s: &mut String) -> bool {
        if !self.might_match_scrub_prefix(s) {
            return false;
        }
        #[cfg(windows)]
        {
            let mut modified = false;
            let mut hay_lower = s.to_lowercase();
            for (prefix, prefix_lower) in self.scrub_prefixes.iter().zip(&self.scrub_prefixes_lower)
            {
                if s.len() < prefix.len() || !hay_lower.contains(prefix_lower.as_str()) {
                    continue;
                }
                let replaced = replace_with_precomputed_lower(
                    s,
                    &hay_lower,
                    prefix,
                    prefix_lower,
                    "<redacted>",
                );
                if replaced != *s {
                    *s = replaced;
                    hay_lower = s.to_lowercase();
                    modified = true;
                }
            }
            modified
        }
        #[cfg(not(windows))]
        {
            let mut modified = false;
            for prefix in &self.scrub_prefixes {
                if s.len() >= prefix.len() && s.contains(prefix.as_str()) {
                    *s = s.replace(prefix.as_str(), "<redacted>");
                    modified = true;
                }
            }
            modified
        }
    }

    /// Scrubs all mounted host paths (raw, canonical, UNC, slash-variant, case-insensitive
    /// on Windows) from an error or output string so host paths never leak.
    #[must_use]
    pub fn sanitize_error(&self, msg: &str) -> String {
        let mut out = msg.to_owned();
        self.sanitize_str_in_place(&mut out);
        out
    }

    /// Normalize an expected manifest name without reopening its file. A listed
    /// file may no longer exist by the time the script checks for missing work.
    pub(super) fn manifest_path(&self, path: &str) -> Result<String, GuardError> {
        let checked = validate_virtual_query_path(path)?;
        let normalized = normalize_virtual_path(&checked).into_owned();
        if self.find_mount_index(&normalized).is_none() {
            return Err(GuardError::new(
                HostExcType::PermissionError,
                "expected an attached virtual file path",
            ));
        }
        Ok(normalized)
    }

    /// Queries metadata for a single virtual path strictly within mounted directories.
    #[allow(dead_code)]
    pub fn stat(&mut self, virtual_path: &str) -> Result<VirtualFileEntry, GuardError> {
        let req_path = validate_virtual_query_path(virtual_path)?;
        let norm = normalize_virtual_path(&req_path).into_owned();
        if self.is_synthetic_dir(&norm) {
            return Ok(build_virtual_entry(norm, 0, 0, false, true));
        }
        let Some(mount_idx) = self.find_mount_index(&norm) else {
            return Err(GuardError::new(
                HostExcType::PermissionError,
                format!("[Errno 13] Permission denied: '{norm}'"),
            ));
        };
        let host_path = resolve_in_mount(&self.mounts[mount_idx], &norm, true)
            .map_err(|err| self.map_mount_error(err))?;
        let meta = fs::metadata(&host_path)
            .map_err(|e| self.map_mount_error(map_std_io(e, &norm)))?;
        let is_file = meta.is_file();
        let is_dir = meta.is_dir();
        let size = if is_file { meta.len() } else { 0 };
        let mtime_ms = meta_mtime_ms(&meta);
        Ok(build_virtual_entry(norm, size, mtime_ms, is_file, is_dir))
    }

    /// Opens a confined read-only regular file handle strictly within mounted directories,
    /// verifying path confinement, regular-file type, and `size <= max_bytes` both before
    /// and after opening the file handle.
    pub fn open_confined_file(
        &mut self,
        virtual_path: &str,
        max_bytes: usize,
    ) -> Result<(File, u64), GuardError> {
        let req_path = validate_virtual_query_path(virtual_path)?;
        let norm = normalize_virtual_path(&req_path).into_owned();
        if self.is_synthetic_dir(&norm) {
            return Err(GuardError::new(
                HostExcType::OSError,
                format!("[Errno 21] Is a directory: '{norm}'"),
            ));
        }
        let Some(mount_idx) = self.find_mount_index(&norm) else {
            return Err(GuardError::new(
                HostExcType::PermissionError,
                format!("[Errno 13] Permission denied: '{norm}'"),
            ));
        };
        let host_path = resolve_in_mount(&self.mounts[mount_idx], &norm, true)
            .map_err(|err| self.map_mount_error(err))?;
        // Defense-in-depth confinement check right before opening the file.
        verify_final_confinement(&host_path, &self.mounts[mount_idx].canonical_root, &norm)
            .map_err(|err| self.map_mount_error(err))?;

        let meta = fs::metadata(&host_path)
            .map_err(|e| self.map_mount_error(map_std_io(e, &norm)))?;
        if meta.is_dir() {
            return Err(GuardError::new(
                HostExcType::OSError,
                format!("[Errno 21] Is a directory: '{norm}'"),
            ));
        }
        if !meta.is_file() {
            return Err(GuardError::new(
                HostExcType::PermissionError,
                format!("path is not a regular file: '{norm}'"),
            ));
        }
        if meta.len() > max_bytes as u64 {
            return Err(GuardError::new(
                HostExcType::ValueError,
                format!(
                    "file '{norm}' size ({} bytes) exceeds limit ({max_bytes} bytes)",
                    meta.len()
                ),
            ));
        }

        let file = File::open(&host_path)
            .map_err(|e| self.map_mount_error(map_std_io(e, &norm)))?;
        let handle_meta = file
            .metadata()
            .map_err(|e| self.map_mount_error(map_std_io(e, &norm)))?;
        if handle_meta.is_dir() {
            return Err(GuardError::new(
                HostExcType::OSError,
                format!("[Errno 21] Is a directory: '{norm}'"),
            ));
        }
        if !handle_meta.is_file() {
            return Err(GuardError::new(
                HostExcType::PermissionError,
                format!("path is not a regular file: '{norm}'"),
            ));
        }
        if handle_meta.len() > max_bytes as u64 {
            return Err(GuardError::new(
                HostExcType::ValueError,
                format!(
                    "file '{norm}' size ({} bytes) exceeds limit ({max_bytes} bytes)",
                    handle_meta.len()
                ),
            ));
        }

        Ok((file, handle_meta.len()))
    }

    /// Reads raw bytes from a virtual file strictly within mounted directories, enforcing
    /// `max_bytes` before and after reading.
    pub fn read_bytes(&mut self, virtual_path: &str, max_bytes: usize) -> Result<Vec<u8>, GuardError> {
        let (file, file_len) = self.open_confined_file(virtual_path, max_bytes)?;
        let prealloc = usize::try_from(file_len)
            .unwrap_or(0)
            .min(max_bytes)
            .min(8 * 1024 * 1024);
        let mut bytes = Vec::with_capacity(prealloc);
        let norm = normalize_virtual_path(virtual_path).into_owned();
        file.take((max_bytes as u64).saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|e| self.map_mount_error(map_std_io(e, &norm)))?;
        if bytes.len() > max_bytes {
            return Err(GuardError::new(
                HostExcType::ValueError,
                format!(
                    "file '{norm}' size ({} bytes) exceeds limit ({max_bytes} bytes)",
                    bytes.len()
                ),
            ));
        }
        Ok(bytes)
    }

    /// Lists regular files under `virtual_dir` strictly within mounted directories,
    /// optionally descending recursively and filtering by lowercase extensions.
    #[allow(dead_code)]
    pub fn list_files(
        &mut self,
        virtual_dir: &str,
        recursive: bool,
        exts: Option<&[String]>,
        max_entries: usize,
    ) -> Result<Vec<VirtualFileEntry>, GuardError> {
        self.list_files_with_options(virtual_dir, recursive, exts, max_entries, false)
    }

    /// Lists files (and optionally subdirectories when `include_dirs` is `true`)
    /// under `virtual_dir` strictly within mounted directories.
    #[allow(dead_code)]
    pub fn list_files_with_options(
        &mut self,
        virtual_dir: &str,
        recursive: bool,
        exts: Option<&[String]>,
        max_entries: usize,
        include_dirs: bool,
    ) -> Result<Vec<VirtualFileEntry>, GuardError> {
        self.list_files_with_progress(
            virtual_dir,
            recursive,
            exts,
            max_entries,
            include_dirs,
            None,
            None,
        )
    }

    /// Lists files (and optionally subdirectories when `include_dirs` is `true`)
    /// under `virtual_dir` strictly within mounted directories, periodically refreshing
    /// `progress` and checking `cancel`.
    #[allow(clippy::too_many_arguments)]
    pub fn list_files_with_progress(
        &mut self,
        virtual_dir: &str,
        recursive: bool,
        exts: Option<&[String]>,
        max_entries: usize,
        include_dirs: bool,
        progress: Option<&SandboxProgress>,
        cancel: Option<&SandboxCancel>,
    ) -> Result<Vec<VirtualFileEntry>, GuardError> {
        let mut page = self.list_files_page(
            virtual_dir,
            recursive,
            exts,
            max_entries,
            include_dirs,
            0,
            progress,
            cancel,
        )?;
        page.entries.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(page.entries)
    }

    /// Stable breadth-first traversal with sorted siblings for an unchanged tree.
    /// An offset never allocates a buffer proportional to the skipped prefix.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn list_files_page(
        &mut self,
        virtual_dir: &str,
        recursive: bool,
        exts: Option<&[String]>,
        max_entries: usize,
        include_dirs: bool,
        offset: usize,
        progress: Option<&SandboxProgress>,
        cancel: Option<&SandboxCancel>,
    ) -> Result<FilePage, GuardError> {
        if is_cancelled(cancel) {
            return Err(cancelled_guard_error());
        }
        touch_progress(progress);

        let req_path = validate_virtual_query_path(virtual_dir)?;
        let root_norm = normalize_virtual_path(&req_path).into_owned();

        let ext_filter: Option<BTreeSet<String>> = exts.map(|list| {
            list.iter()
                .map(|s| s.trim().trim_start_matches('.').to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect()
        });
        let cap = max_entries.clamp(1, MAX_LIST_ENTRIES_HARD_CAP);
        let mut index = std::mem::take(&mut self.listing);
        if offset == 0 {
            index = ListingIndex::default();
        }

        let mut results = FilePage {
            skip: offset,
            limit: cap,
            ..Default::default()
        };
        let mut queue: VecDeque<(usize, String, PathBuf, usize)> = VecDeque::new();
        let mut dirs_visited = 0usize;

        if self.is_synthetic_dir(&root_norm) {
            let mut synth_queue: VecDeque<(String, usize)> = VecDeque::new();
            synth_queue.push_back((root_norm.clone(), 0));
            let mut scanned_synth = 0usize;
            while let Some((synth_dir, depth)) = synth_queue.pop_front() {
                if is_cancelled(cancel) {
                    return Err(cancelled_guard_error());
                }
                touch_progress(progress);
                if results.has_more {
                    break;
                }
                for (child_name, info) in self.synthetic_dir_children(&synth_dir) {
                    scanned_synth += 1;
                    if scanned_synth.is_multiple_of(64) {
                        if is_cancelled(cancel) {
                            return Err(cancelled_guard_error());
                        }
                        touch_progress(progress);
                    }
                    if results.has_more {
                        break;
                    }
                    let child_vpath = format_child_vpath(&synth_dir, &child_name);
                    if info.is_file {
                        if let Some(idx) = self.find_mount_index(&child_vpath) {
                            let host = &self.mounts[idx].canonical_root;
                            if let Ok(meta) = fs::metadata(host)
                                && meta.is_file()
                            {
                                let entry = build_virtual_entry(
                                    child_vpath,
                                    meta.len(),
                                    meta_mtime_ms(&meta),
                                    true,
                                    false,
                                );
                                let keep = match &ext_filter {
                                    Some(allowed) => allowed.contains(&entry.ext),
                                    None => true,
                                };
                                if keep {
                                    results.push(entry);
                                }
                            } else {
                                results.incomplete = true;
                            }
                        } else {
                            results.incomplete = true;
                        }
                    } else if info.is_dir {
                        let mtime_ms = self
                            .find_mount_index(&child_vpath)
                            .and_then(|idx| fs::metadata(&self.mounts[idx].canonical_root).ok())
                            .map(|m| meta_mtime_ms(&m))
                            .unwrap_or(0);
                        if include_dirs {
                            results.push(build_virtual_entry(
                                child_vpath.clone(),
                                0,
                                mtime_ms,
                                false,
                                true,
                            ));
                        }
                        if recursive && depth >= MAX_VIRTUAL_DEPTH {
                            results.incomplete = true;
                        } else if recursive {
                            if let Some(idx) = self.find_mount_index(&child_vpath)
                                && self.mounts[idx].kind == MountKind::Directory
                            {
                                queue.push_back((
                                    idx,
                                    child_vpath,
                                    self.mounts[idx].canonical_root.clone(),
                                    depth + 1,
                                ));
                            } else if self.is_synthetic_dir(&child_vpath) {
                                synth_queue.push_back((child_vpath, depth + 1));
                            }
                        }
                    }
                }
            }
        } else if root_norm == "/files" {
            // No single files attached: treat `/files` cleanly as empty instead of crashing.
            return Ok(results);
        } else {
            let Some(mount_idx) = self.find_mount_index(&root_norm) else {
                return Err(GuardError::new(
                    HostExcType::PermissionError,
                    format!("[Errno 13] Permission denied: '{root_norm}'"),
                ));
            };
            let root_host = resolve_in_mount(&self.mounts[mount_idx], &root_norm, true)
                .map_err(|err| self.map_mount_error(err))?;
            let root_meta = fs::metadata(&root_host)
                .map_err(|e| self.map_mount_error(map_std_io(e, &root_norm)))?;
            if !root_meta.is_dir() {
                return Err(GuardError::new(
                    HostExcType::ValueError,
                    format!("path is not a directory: '{root_norm}'"),
                ));
            }
            queue.push_back((mount_idx, root_norm, root_host, 0));
        }

        while let Some((mount_idx, dir_vpath, dir_host, depth)) = queue.pop_front() {
            if is_cancelled(cancel) {
                return Err(cancelled_guard_error());
            }
            touch_progress(progress);
            if results.has_more {
                break;
            }
            if dirs_visited >= MAX_LIST_DIRS_VISITED {
                results.incomplete = true;
                break;
            }
            dirs_visited += 1;

            let mount_root = &self.mounts[mount_idx].canonical_root;
            let modified = fs::metadata(&dir_host).and_then(|m| m.modified()).ok();
            let uncached;
            let mut retained = true;
            if index.uncached_stamps.get(&dir_host).is_some_and(|stamp| Some(*stamp) != modified) {
                return Err(GuardError::new(
                    HostExcType::ValueError,
                    format!("目录 {dir_vpath} 已变化，请从 offset=0 重新读取"),
                ));
            }
            let rows = if let Some(cached) = index.directories.get(&dir_host) {
                if modified != Some(cached.modified) {
                    return Err(GuardError::new(
                        HostExcType::ValueError,
                        format!("目录 {dir_vpath} 已变化，请从 offset=0 重新读取"),
                    ));
                }
                results.incomplete |= cached.incomplete;
                &cached.entries
            } else {
                let read_dir = match fs::read_dir(&dir_host) {
                    Ok(rd) => rd,
                    Err(err) => {
                        if depth == 0 {
                            return Err(self.map_mount_error(map_std_io(err, &dir_vpath)));
                        }
                        results.incomplete = true;
                        continue;
                    }
                };

                let mut raw_entries: Vec<(String, ListedKind)> = Vec::new();
                let mut incomplete = false;
                let mut names_bytes = 0usize;
                let mut read_count = 0usize;
                for item in read_dir {
                    #[cfg(test)]
                    m5p2b_jobs::record();
                    read_count += 1;
                    if read_count.is_multiple_of(64) {
                        if is_cancelled(cancel) {
                            return Err(cancelled_guard_error());
                        }
                        touch_progress(progress);
                    }
                    let Ok(entry) = item else {
                        incomplete = true;
                        continue;
                    };
                    let fname = entry.file_name();
                    let Some(name_str) = fname.to_str() else {
                        continue;
                    };
                    if name_str.is_empty()
                        || name_str == "."
                        || name_str == ".."
                        || name_str.contains(['/', '\\', '\0', ':'])
                    {
                        continue;
                    }
                    let kind = match entry.file_type() {
                        Ok(ft) if ft.is_symlink() => ListedKind::Link,
                        Ok(ft) if ft.is_dir() => ListedKind::Directory(
                            entry.metadata().ok().map_or(0, |m| meta_mtime_ms(&m)),
                        ),
                        Ok(ft) if ft.is_file() => match entry.metadata() {
                            Ok(m) => ListedKind::File(m.len(), meta_mtime_ms(&m)),
                            Err(_) => ListedKind::Retry,
                        },
                        Err(_) => ListedKind::Retry,
                        Ok(_) => ListedKind::Other,
                    };
                    names_bytes = names_bytes.saturating_add(name_str.len());
                    raw_entries.push((name_str.to_owned(), kind));
                }
                raw_entries.sort_by(|a, b| a.0.cmp(&b.0));

                results.incomplete |= incomplete;
                let bytes = names_bytes
                    .saturating_add(
                        raw_entries.capacity() * std::mem::size_of::<(String, ListedKind)>(),
                    )
                    .saturating_add(dir_host.as_os_str().len() + 256);
                let after = fs::metadata(&dir_host).and_then(|m| m.modified()).ok();
                if modified != after {
                    return Err(GuardError::new(
                        HostExcType::ValueError,
                        format!("目录 {dir_vpath} 已变化，请从 offset=0 重新读取"),
                    ));
                }
                if let Some(modified) = modified
                    && index.bytes.saturating_add(bytes) <= self.listing_budget
                {
                    index.bytes += bytes;
                    &index
                        .directories
                        .entry(dir_host.clone())
                        .or_insert(SortedDirectory {
                            modified,
                            entries: raw_entries,
                            incomplete,
                        })
                        .entries
                } else {
                    retained = false;
                    if !index.uncached_stamps.contains_key(&dir_host) {
                        let overhead = dir_host.as_os_str().len().saturating_add(256);
                        if let Some(stamp) = modified
                            && index.bytes.saturating_add(overhead) <= self.listing_budget
                        {
                            index.bytes += overhead;
                            index.uncached_stamps.insert(dir_host.clone(), stamp);
                        } else {
                            // No trustworthy identity or no space for even a stamp.
                            results.incomplete = true;
                        }
                    }
                    uncached = raw_entries;
                    &uncached
                }
            };

            // Skipping by raw index is valid only when no earlier entry
            // needs to be re-evaluated (in particular, no links).
            let mut can_resume = !recursive && depth == 0 && !results.incomplete && retained;
            let first = index
                .cursor
                .take()
                .filter(|c| {
                    can_resume
                        && c.path == dir_host
                        && c.offset == offset
                        && c.extensions == ext_filter
                        && c.include_dirs == include_dirs
                })
                .map_or(0, |c| {
                    results.skip = 0;
                    c.position
                });
            let mut last = first;
            for (idx, (name, entry)) in rows.iter().enumerate().skip(first) {
                if idx.is_multiple_of(64) {
                    if is_cancelled(cancel) {
                        return Err(cancelled_guard_error());
                    }
                    touch_progress(progress);
                }
                if results.has_more {
                    break;
                }
                last = idx;
                can_resume &= !matches!(entry, ListedKind::Link | ListedKind::Retry);
                #[cfg(test)]
                m5p2b_jobs::visited();
                let child_vpath = format_child_vpath(&dir_vpath, name);

                match *entry {
                    ListedKind::Link => {
                        // On Windows (Rust 1.75+), `FileType::is_symlink()` is true for both
                        // symlinks AND NTFS junctions (`mklink /J`), and false for OneDrive /
                        // Cloud / DLP non-surrogate reparse points. Confine links strictly.
                        let child_host = dir_host.join(name);
                        let Ok(canon) = fs::canonicalize(&child_host) else {
                            continue;
                        };
                        if !path_is_within(&canon, mount_root) {
                            continue;
                        }
                        let Ok(target_meta) = fs::metadata(&canon) else {
                            continue;
                        };
                        if target_meta.is_dir() {
                            if include_dirs {
                                results.push(build_virtual_entry(
                                    child_vpath.clone(),
                                    0,
                                    meta_mtime_ms(&target_meta),
                                    false,
                                    true,
                                ));
                            }
                            if recursive && depth >= MAX_VIRTUAL_DEPTH {
                                results.incomplete = true;
                            } else if recursive {
                                queue.push_back((mount_idx, child_vpath, canon, depth + 1));
                            }
                        } else if target_meta.is_file() {
                            if ext_filter_matches(name, ext_filter.as_ref()) {
                                results.push(build_virtual_entry(
                                    child_vpath,
                                    target_meta.len(),
                                    meta_mtime_ms(&target_meta),
                                    true,
                                    false,
                                ));
                            }
                        }
                    }
                    ListedKind::Directory(mtime_ms) => {
                        if include_dirs {
                            results.push(build_virtual_entry(
                                child_vpath.clone(),
                                0,
                                mtime_ms,
                                false,
                                true,
                            ));
                        }
                        if recursive && depth >= MAX_VIRTUAL_DEPTH {
                            results.incomplete = true;
                        } else if recursive {
                            queue.push_back((
                                mount_idx,
                                child_vpath,
                                dir_host.join(name),
                                depth + 1,
                            ));
                        }
                    }
                    ListedKind::File(len, mtime_ms) => {
                        if ext_filter_matches(name, ext_filter.as_ref()) {
                            results.push(build_virtual_entry(
                                child_vpath,
                                len,
                                mtime_ms,
                                true,
                                false,
                            ));
                        }
                    }
                    ListedKind::Other => {}
                    ListedKind::Retry => {
                        // Fallback if `DirEntry::file_type()` fails on an unusual filesystem.
                        let child_host = dir_host.join(name);
                        let Ok(sym_meta) = fs::symlink_metadata(&child_host) else {
                            continue;
                        };
                        let is_link = is_symlink_or_junction(&child_host, &sym_meta);
                        let (resolved_host, effective_meta) = if is_link {
                            let Ok(canon) = fs::canonicalize(&child_host) else {
                                continue;
                            };
                            if !path_is_within(&canon, mount_root) {
                                continue;
                            }
                            let Ok(target_meta) = fs::metadata(&canon) else {
                                continue;
                            };
                            (canon, target_meta)
                        } else {
                            (child_host, sym_meta)
                        };
                        if effective_meta.is_dir() {
                            if include_dirs {
                                results.push(build_virtual_entry(
                                    child_vpath.clone(),
                                    0,
                                    meta_mtime_ms(&effective_meta),
                                    false,
                                    true,
                                ));
                            }
                            if recursive && depth >= MAX_VIRTUAL_DEPTH {
                                results.incomplete = true;
                            } else if recursive {
                                queue.push_back((mount_idx, child_vpath, resolved_host, depth + 1));
                            }
                        } else if effective_meta.is_file()
                            && ext_filter_matches(name, ext_filter.as_ref())
                        {
                            results.push(build_virtual_entry(
                                child_vpath,
                                effective_meta.len(),
                                meta_mtime_ms(&effective_meta),
                                true,
                                false,
                            ));
                        }
                    }
                }
            }
            if can_resume
                && results.has_more
                && !results.incomplete
                && ext_filter
                    .as_ref()
                    .is_none_or(|set| set.len() <= 64 && set.iter().all(|x| x.len() <= 128))
            {
                index.cursor = Some(ListingCursor {
                    path: dir_host,
                    extensions: ext_filter.clone(),
                    include_dirs,
                    offset: offset.saturating_add(results.entries.len()),
                    position: last,
                });
            }
        }

        if results.has_more {
            self.listing = index;
        }
        touch_progress(progress);
        Ok(results)
    }

    fn find_mount_index(&self, normalized_vpath: &str) -> Option<usize> {
        self.mounts.iter().position(|m| match m.kind {
            MountKind::Directory => path_matches_mount(normalized_vpath, &m.virtual_path),
            MountKind::SingleFile => normalized_vpath == m.virtual_path,
        })
    }

    fn is_synthetic_dir(&self, norm: &str) -> bool {
        if norm == "/" {
            return true;
        }
        let prefix = format!("{norm}/");
        self.mounts
            .iter()
            .any(|m| m.virtual_path.starts_with(&prefix))
    }

    fn synthetic_dir_children(&self, dir_norm: &str) -> Vec<(String, EntryInfo)> {
        let mut children: std::collections::BTreeMap<String, EntryInfo> =
            std::collections::BTreeMap::new();
        for mount in &self.mounts {
            let rest = if dir_norm == "/" {
                mount.virtual_path.strip_prefix('/')
            } else {
                mount
                    .virtual_path
                    .strip_prefix(dir_norm)
                    .and_then(|s| s.strip_prefix('/'))
            };
            let Some(rest) = rest else {
                continue;
            };
            let (first, tail) = match rest.split_once('/') {
                Some((head, tail)) => (head, Some(tail)),
                None => (rest, None),
            };
            if first.is_empty() {
                continue;
            }
            let info = if tail.is_none() && mount.kind == MountKind::SingleFile {
                EntryInfo {
                    is_dir: false,
                    is_file: true,
                    is_symlink: false,
                }
            } else {
                EntryInfo {
                    is_dir: true,
                    is_file: false,
                    is_symlink: false,
                }
            };
            children.entry(first.to_owned()).or_insert(info);
        }
        children.into_iter().collect()
    }

    fn handle_synthetic_dir_call(
        &self,
        dir_norm: &str,
        call: OsFunctionCall,
        progress: Option<&SandboxProgress>,
        cancel: Option<&SandboxCancel>,
    ) -> Result<MontyObject, MountError> {
        match call {
            OsFunctionCall::Exists(_) | OsFunctionCall::IsDir(_) => Ok(MontyObject::bool(true)),
            OsFunctionCall::IsFile(_) | OsFunctionCall::IsSymlink(_) => {
                Ok(MontyObject::bool(false))
            }
            OsFunctionCall::Resolve(_) | OsFunctionCall::Absolute(_) => {
                Ok(MontyObject::path(dir_norm.to_owned()))
            }
            OsFunctionCall::Stat(_) => Ok(dir_stat(0o555, 0.0)),
            OsFunctionCall::Iterdir(_) => {
                let items = self
                    .synthetic_dir_children(dir_norm)
                    .into_iter()
                    .map(|(name, _)| MontyObject::path(format_child_vpath(dir_norm, &name)));
                Ok(MontyObject::list(items))
            }
            OsFunctionCall::Scan(args) => self.execute_scan(&args, dir_norm, progress, cancel),
            OsFunctionCall::ReadText(_)
            | OsFunctionCall::ReadBytes(_)
            | OsFunctionCall::Open(_) => Err(mount_io_err(
                ErrorKind::IsADirectory,
                "Is a directory",
                dir_norm,
            )),
            _ => Err(MountError::ReadOnly(dir_norm.to_owned())),
        }
    }

    fn execute_on_mount(
        &self,
        mount_idx: usize,
        norm: &str,
        call: OsFunctionCall,
        progress: Option<&SandboxProgress>,
        cancel: Option<&SandboxCancel>,
    ) -> Result<MontyObject, MountError> {
        let mount = &self.mounts[mount_idx];
        match call {
            OsFunctionCall::Resolve(_) | OsFunctionCall::Absolute(_) => {
                Ok(MontyObject::path(norm.to_owned()))
            }
            OsFunctionCall::Exists(_) => Ok(MontyObject::bool(
                resolve_in_mount(mount, norm, true)
                    .ok()
                    .is_some_and(|p| fs::metadata(&p).is_ok()),
            )),
            OsFunctionCall::IsFile(_) => Ok(MontyObject::bool(
                resolve_in_mount(mount, norm, true)
                    .ok()
                    .is_some_and(|p| fs::metadata(&p).is_ok_and(|m| m.is_file())),
            )),
            OsFunctionCall::IsDir(_) => Ok(MontyObject::bool(
                resolve_in_mount(mount, norm, true)
                    .ok()
                    .is_some_and(|p| fs::metadata(&p).is_ok_and(|m| m.is_dir())),
            )),
            OsFunctionCall::IsSymlink(_) => Ok(MontyObject::bool(
                resolve_in_mount(mount, norm, false)
                    .ok()
                    .is_some_and(|p| {
                        fs::symlink_metadata(&p)
                            .is_ok_and(|m| is_symlink_or_junction(&p, &m))
                    }),
            )),
            OsFunctionCall::Stat(_) => {
                let host_path = resolve_in_mount(mount, norm, true)?;
                let meta = fs::metadata(&host_path).map_err(|e| map_std_io(e, norm))?;
                let mtime = meta_mtime_secs(&meta);
                if meta.is_dir() {
                    Ok(dir_stat(0o555, mtime))
                } else if meta.is_file() {
                    Ok(file_stat(
                        0o444,
                        i64::try_from(meta.len()).unwrap_or(i64::MAX),
                        mtime,
                    ))
                } else {
                    Err(mount_io_err(
                        ErrorKind::PermissionDenied,
                        "Permission denied",
                        norm,
                    ))
                }
            }
            OsFunctionCall::ReadBytes(_) => {
                let bytes = read_file_confined(mount, norm, MAX_MONTY_READ_BYTES)?;
                Ok(MontyObject::bytes(bytes))
            }
            OsFunctionCall::ReadText(_) => {
                let bytes = read_file_confined(mount, norm, MAX_MONTY_READ_BYTES)?;
                let text = bytes_to_utf8(bytes)?;
                Ok(MontyObject::string(text))
            }
            OsFunctionCall::Open(args) => {
                let host_path = resolve_in_mount(mount, norm, true)?;
                verify_final_confinement(&host_path, &mount.canonical_root, norm)?;
                let meta = fs::metadata(&host_path).map_err(|e| map_std_io(e, norm))?;
                if meta.is_dir() {
                    return Err(mount_io_err(
                        ErrorKind::IsADirectory,
                        "Is a directory",
                        norm,
                    ));
                }
                if !meta.is_file() {
                    return Err(mount_io_err(
                        ErrorKind::PermissionDenied,
                        "Permission denied",
                        norm,
                    ));
                }
                Ok(MontyObject::file_handle(MontyFileHandle {
                    path: norm.to_owned(),
                    mode: args.mode,
                    position: 0,
                }))
            }
            OsFunctionCall::Iterdir(_) => {
                if is_cancelled(cancel) {
                    return Err(cancelled_mount_error(norm));
                }
                touch_progress(progress);
                let host_path = resolve_in_mount(mount, norm, true)?;
                let meta = fs::metadata(&host_path).map_err(|e| map_std_io(e, norm))?;
                if !meta.is_dir() {
                    return Err(mount_io_err(
                        ErrorKind::NotADirectory,
                        "Not a directory",
                        norm,
                    ));
                }
                let read_dir = fs::read_dir(&host_path).map_err(|e| map_std_io(e, norm))?;
                let mut names = Vec::new();
                let mut mem = 0u64;
                for (idx, item) in read_dir.enumerate() {
                    if idx.is_multiple_of(64) {
                        if is_cancelled(cancel) {
                            return Err(cancelled_mount_error(norm));
                        }
                        touch_progress(progress);
                    }
                    let Ok(entry) = item else {
                        continue;
                    };
                    let fname = entry.file_name();
                    let Some(name_str) = fname.to_str() else {
                        continue;
                    };
                    if name_str.is_empty()
                        || name_str == "."
                        || name_str == ".."
                        || name_str.contains(['/', '\\', '\0', ':'])
                    {
                        continue;
                    }
                    let child_vpath = format_child_vpath(norm, name_str);
                    mem = mem
                        .saturating_add(child_vpath.len() as u64)
                        .saturating_add(LISTING_ENTRY_OVERHEAD);
                    if mem > MAX_MONTY_READ_BYTES || names.len() >= MAX_LIST_ENTRIES_HARD_CAP {
                        return Err(MountError::MemoryUsageLimitExceeded(MAX_MONTY_READ_BYTES));
                    }
                    names.push(child_vpath);
                }
                names.sort();
                touch_progress(progress);
                Ok(MontyObject::list(
                    names.into_iter().map(MontyObject::path),
                ))
            }
            OsFunctionCall::Scan(args) => self.execute_scan(&args, norm, progress, cancel),
            _ => Err(MountError::ReadOnly(norm.to_owned())),
        }
    }

    fn execute_scan(
        &self,
        args: &ScanArgs,
        norm_root: &str,
        progress: Option<&SandboxProgress>,
        cancel: Option<&SandboxCancel>,
    ) -> Result<MontyObject, MountError> {
        if is_cancelled(cancel) {
            return Err(cancelled_mount_error(norm_root));
        }
        touch_progress(progress);
        if let Some(parts) = &args.pattern {
            reject_overlong_pattern(parts)?;
        }
        let mut source = ConfinedScanSource {
            mounts: self,
            root: norm_root.trim_end_matches('/'),
            used_bytes: 0,
            visits: 0,
            progress,
            cancel,
        };
        let reply = collect_scan(args, &mut source)?;
        touch_progress(progress);
        match reply {
            Some(reply) => Ok(reply.into_object()),
            None => Err(mount_not_found(norm_root)),
        }
    }

    fn lookup_scan_entry(&self, vpath: &str) -> Option<EntryInfo> {
        if reject_overlong_virtual_path(vpath).is_err()
            || vpath.contains(['\\', '\0', ':'])
        {
            return None;
        }
        let norm = normalize_virtual_path(vpath);
        if self.is_synthetic_dir(&norm) {
            return Some(EntryInfo {
                is_dir: true,
                is_file: false,
                is_symlink: false,
            });
        }
        let mount_idx = self.find_mount_index(&norm)?;
        let mount = &self.mounts[mount_idx];
        let link_path = resolve_in_mount(mount, &norm, false).ok()?;
        let sym_meta = fs::symlink_metadata(&link_path).ok()?;
        let is_symlink = is_symlink_or_junction(&link_path, &sym_meta);
        if is_symlink {
            let Ok(canon) = fs::canonicalize(&link_path) else {
                return None;
            };
            if !path_is_within(&canon, &mount.canonical_root) {
                return None;
            }
            let target_meta = fs::metadata(&canon).ok()?;
            return Some(EntryInfo {
                is_dir: target_meta.is_dir(),
                is_file: target_meta.is_file(),
                is_symlink: true,
            });
        }
        if is_reparse_point(&sym_meta)
            && let Ok(canon) = fs::canonicalize(&link_path)
            && !path_is_within(&canon, &mount.canonical_root)
        {
            return None;
        }
        Some(EntryInfo {
            is_dir: sym_meta.is_dir(),
            is_file: sym_meta.is_file(),
            is_symlink: false,
        })
    }

    fn list_scan_dir(
        &self,
        vpath: &str,
        is_scan_root: bool,
        progress: Option<&SandboxProgress>,
        cancel: Option<&SandboxCancel>,
    ) -> Result<Option<Vec<(String, EntryInfo)>>, MountError> {
        if is_cancelled(cancel) {
            return Err(cancelled_mount_error(vpath));
        }
        touch_progress(progress);
        if reject_overlong_virtual_path(vpath).is_err() {
            return Ok(None);
        }
        let norm = normalize_virtual_path(vpath);
        if self.is_synthetic_dir(&norm) {
            return Ok(Some(self.synthetic_dir_children(&norm)));
        }
        let Some(mount_idx) = self.find_mount_index(&norm) else {
            return if is_scan_root {
                Err(MountError::NoMountPoint(norm.into_owned()))
            } else {
                Ok(None)
            };
        };
        let mount = &self.mounts[mount_idx];
        let host_dir = match resolve_in_mount(mount, &norm, true) {
            Ok(p) => p,
            Err(err) => return if is_scan_root { Err(err) } else { Ok(None) },
        };
        let read_dir = match fs::read_dir(&host_dir) {
            Ok(rd) => rd,
            Err(err) => {
                return if is_scan_root {
                    Err(map_std_io(err, &norm))
                } else {
                    Ok(None)
                };
            }
        };

        let mut entries = Vec::new();
        for (idx, item) in read_dir.enumerate() {
            if idx.is_multiple_of(64) {
                if is_cancelled(cancel) {
                    return Err(cancelled_mount_error(&norm));
                }
                touch_progress(progress);
            }
            let Ok(entry) = item else {
                continue;
            };
            let fname = entry.file_name();
            let Some(name_str) = fname.to_str() else {
                continue;
            };
            if name_str.is_empty()
                || name_str == "."
                || name_str == ".."
                || name_str.contains(['/', '\\', '\0', ':'])
            {
                continue;
            }
            let info = match entry.file_type() {
                Ok(ft) if ft.is_symlink() => {
                    // On Windows (Rust 1.75+), `FileType::is_symlink()` is true for both
                    // symlinks and NTFS junctions (`mklink /J`), and false for OneDrive /
                    // Cloud / DLP non-surrogate reparse points.
                    let child_host = entry.path();
                    match fs::canonicalize(&child_host) {
                        Ok(canon) if path_is_within(&canon, &mount.canonical_root) => {
                            match fs::metadata(&canon) {
                                Ok(m) => EntryInfo {
                                    is_dir: m.is_dir(),
                                    is_file: m.is_file(),
                                    is_symlink: true,
                                },
                                Err(_) => EntryInfo {
                                    is_dir: false,
                                    is_file: false,
                                    is_symlink: true,
                                },
                            }
                        }
                        // Escaping or broken symlink/junction: mark non-dir/non-file so scan never descends.
                        _ => EntryInfo {
                            is_dir: false,
                            is_file: false,
                            is_symlink: true,
                        },
                    }
                }
                Ok(ft) => EntryInfo {
                    is_dir: ft.is_dir(),
                    is_file: ft.is_file(),
                    is_symlink: false,
                },
                Err(_) => {
                    // Fallback if `DirEntry::file_type()` fails on an unusual filesystem.
                    let child_host = entry.path();
                    let Ok(sym_meta) = fs::symlink_metadata(&child_host) else {
                        continue;
                    };
                    if is_symlink_or_junction(&child_host, &sym_meta) {
                        match fs::canonicalize(&child_host) {
                            Ok(canon) if path_is_within(&canon, &mount.canonical_root) => {
                                match fs::metadata(&canon) {
                                    Ok(m) => EntryInfo {
                                        is_dir: m.is_dir(),
                                        is_file: m.is_file(),
                                        is_symlink: true,
                                    },
                                    Err(_) => EntryInfo {
                                        is_dir: false,
                                        is_file: false,
                                        is_symlink: true,
                                    },
                                }
                            }
                            _ => EntryInfo {
                                is_dir: false,
                                is_file: false,
                                is_symlink: true,
                            },
                        }
                    } else {
                        EntryInfo {
                            is_dir: sym_meta.is_dir(),
                            is_file: sym_meta.is_file(),
                            is_symlink: false,
                        }
                    }
                }
            };
            entries.push((name_str.to_owned(), info));
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        touch_progress(progress);
        Ok(Some(entries))
    }

    fn map_mount_error(&self, err: MountError) -> GuardError {
        let exc_type = match &err {
            MountError::NoMountPoint(_)
            | MountError::PathEscape { .. }
            | MountError::ReadOnly(_) => HostExcType::PermissionError,
            MountError::EmbeddedNullByte(_) | MountError::InvalidArgument(_) => {
                HostExcType::ValueError
            }
            MountError::Io(io_err, _) => match io_err.kind() {
                ErrorKind::NotFound => HostExcType::FileNotFoundError,
                ErrorKind::AlreadyExists => HostExcType::FileExistsError,
                ErrorKind::PermissionDenied => HostExcType::PermissionError,
                _ => HostExcType::OSError,
            },
            MountError::InvalidUtf8 { .. } => HostExcType::ValueError,
            MountError::InvalidMount(_) | MountError::OverlappingMounts { .. } => {
                HostExcType::ValueError
            }
            MountError::CrossMountRename { .. }
            | MountError::WriteLimitExceeded(_)
            | MountError::MemoryUsageLimitExceeded(_)
            | MountError::ScanLimitExceeded(_) => HostExcType::OSError,
        };
        let raw_exc = err.into_exception();
        let message = raw_exc
            .message()
            .map(|m| self.sanitize_error(m))
            .unwrap_or_else(|| self.sanitize_error(&raw_exc.summary()));
        GuardError::new(exc_type, message)
    }
}

struct ConfinedScanSource<'a> {
    mounts: &'a ReadOnlyMounts,
    root: &'a str,
    used_bytes: u64,
    visits: u64,
    progress: Option<&'a SandboxProgress>,
    cancel: Option<&'a SandboxCancel>,
}

impl ConfinedScanSource<'_> {
    fn vpath(&self, rel: &str) -> String {
        match (self.root, rel) {
            ("", "") => "/".to_owned(),
            (root, "") => root.to_owned(),
            ("", rel) => format!("/{rel}"),
            (root, rel) => format!("{root}/{rel}"),
        }
    }

    fn charge_u64(&mut self, bytes: u64) -> Result<(), MountError> {
        self.used_bytes = self.used_bytes.saturating_add(bytes);
        if self.used_bytes > MAX_MONTY_READ_BYTES {
            Err(MountError::MemoryUsageLimitExceeded(MAX_MONTY_READ_BYTES))
        } else {
            Ok(())
        }
    }
}

impl ScanSource for ConfinedScanSource<'_> {
    type Error = MountError;

    fn list(&mut self, dir: &str) -> Result<Option<Listing>, MountError> {
        let dir_vpath = self.vpath(dir);
        let Some(entries) = self.mounts.list_scan_dir(
            &dir_vpath,
            dir.is_empty(),
            self.progress,
            self.cancel,
        )? else {
            return Ok(None);
        };
        for (name, _) in &entries {
            self.charge_u64(
                (dir.len() + 1 + name.len()) as u64 + LISTING_ENTRY_OVERHEAD,
            )?;
        }
        Ok(Some(entries.into()))
    }

    fn lookup(&mut self, path: &str) -> Result<Option<EntryInfo>, MountError> {
        let vpath = self.vpath(path);
        if is_cancelled(self.cancel) {
            return Err(cancelled_mount_error(&vpath));
        }
        touch_progress(self.progress);
        let Some(info) = self.mounts.lookup_scan_entry(&vpath) else {
            return Ok(None);
        };
        self.charge_u64(path.len() as u64 + LISTING_ENTRY_OVERHEAD)?;
        Ok(Some(info))
    }

    fn visit(&mut self) -> Result<(), MountError> {
        self.visits += 1;
        if self.visits.is_multiple_of(64) {
            if is_cancelled(self.cancel) {
                return Err(cancelled_mount_error(self.root));
            }
            touch_progress(self.progress);
        }
        if self.visits > MAX_SCAN_VISITS {
            Err(MountError::ScanLimitExceeded(MAX_SCAN_VISITS))
        } else {
            Ok(())
        }
    }

    fn charge(&mut self, bytes: usize) -> Result<(), MountError> {
        self.charge_u64(bytes as u64)
    }
}

/// Metadata returned when a new file is created in the Create-Only output directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreatedOutputFile {
    pub virtual_path: String,
    pub relative_path: String,
    pub bytes_written: usize,
}

/// Strictly Create-Only output directory guard:
/// - NEVER overwrites or deletes existing files.
/// - Blocks traversal (`..`), drive prefixes, backslashes, NTFS ADS (`:`), null bytes,
///   Windows reserved device names, and symlink/junction escapes.
/// - Enforces extension allowlist, per-file byte limit, total byte limit, and file count limit.
pub struct CreateOnlyOutputDir {
    canonical_root: Option<PathBuf>,
    pending_root: PathBuf,
    display_root: PathBuf,
    scrub_prefixes: Vec<String>,
    max_file_bytes: usize,
    max_total_bytes: usize,
    max_files: usize,
    total_bytes_written: usize,
    created: Vec<CreatedOutputFile>,
    unverified_created: Vec<CreatedOutputFile>,
    // Consumed at the start of the next XLSX export, including failed attempts.
    pub(super) report_check: Option<SandboxCancel>,
}

impl CreateOnlyOutputDir {
    /// Initializes a Create-Only output guard for an authorized directory.
    ///
    /// When `spec.create_if_missing` is `true` and the directory does not yet exist on disk,
    /// creation is deferred lazily until the first successful [`Self::write_new_file`] call so
    /// read-only scripts never leave behind empty export folders.
    pub fn new(spec: OutputDirSpec) -> Result<Self, GuardError> {
        let display_root = std::path::absolute(&spec.host_path)
            .unwrap_or_else(|_| spec.host_path.clone());
        let mut scrub_set = BTreeSet::new();
        collect_scrub_variants(&spec.host_path, &mut scrub_set);
        collect_scrub_variants(&display_root, &mut scrub_set);

        let canonical_root = match fs::metadata(&spec.host_path) {
            Ok(meta) => {
                if !meta.is_dir() {
                    return Err(GuardError::new(
                        HostExcType::ValueError,
                        "输出路径不是有效文件夹 (/output)",
                    ));
                }
                let canon = normalize_host_dir(&spec.host_path, "/output")?;
                collect_scrub_variants(&canon, &mut scrub_set);
                Some(canon)
            }
            Err(err) if err.kind() == ErrorKind::NotFound && spec.create_if_missing => {
                if let Some(parent) = display_root.parent() {
                    if let Ok(pmeta) = fs::metadata(parent) {
                        if !pmeta.is_dir() {
                            return Err(GuardError::new(
                                HostExcType::ValueError,
                                "输出目录的上级路径不是有效文件夹 (/output)",
                            ));
                        }
                        if let Ok(pcanon) = fs::canonicalize(parent)
                            && let Some(leaf) = display_root.file_name()
                        {
                            collect_scrub_variants(&pcanon.join(leaf), &mut scrub_set);
                        }
                    }
                }
                None
            }
            Err(_) => {
                return Err(GuardError::new(
                    HostExcType::FileNotFoundError,
                    "输出目录不存在或无法访问 (/output)",
                ));
            }
        };

        let mut scrub_prefixes: Vec<String> = scrub_set.into_iter().collect();
        scrub_prefixes.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));

        Ok(Self {
            canonical_root,
            pending_root: display_root.clone(),
            display_root,
            scrub_prefixes,
            max_file_bytes: spec.max_file_bytes.max(1),
            max_total_bytes: spec.max_total_bytes.max(1),
            max_files: spec.max_files.max(1),
            total_bytes_written: 0,
            created: Vec::new(),
            unverified_created: Vec::new(),
            report_check: None,
        })
    }

    #[must_use]
    pub fn created_files(&self) -> &[CreatedOutputFile] {
        &self.created
    }

    /// Files that were written to disk before post-write final-path verification failed
    /// (for example on virtual/DLP/WebDAV filesystems where `canonicalize` is unsupported).
    /// Callers must surface these receipts and avoid blindly retrying the same destination.
    #[must_use]
    pub fn unverified_files(&self) -> &[CreatedOutputFile] {
        &self.unverified_created
    }

    /// Clean host-side directory path suitable for UI links and Explorer reveal (non-verbatim).
    #[must_use]
    pub fn host_root_path(&self) -> &Path {
        &self.display_root
    }

    #[allow(dead_code)]
    #[must_use]
    pub fn total_bytes_written(&self) -> usize {
        self.total_bytes_written
    }

    fn ensure_root_created(&mut self) -> Result<PathBuf, GuardError> {
        if let Some(canon) = &self.canonical_root {
            return Ok(canon.clone());
        }
        if let Err(err) = fs::create_dir_all(&self.pending_root) {
            return Err(GuardError::new(
                HostExcType::OSError,
                scrub_host_paths(
                    &format!("无法创建输出目录 (/output): {err}"),
                    &self.scrub_prefixes,
                ),
            ));
        }
        let meta = fs::metadata(&self.pending_root).map_err(|_| {
            GuardError::new(
                HostExcType::FileNotFoundError,
                "输出目录不存在或无法访问 (/output)",
            )
        })?;
        if !meta.is_dir() {
            return Err(GuardError::new(
                HostExcType::ValueError,
                "输出路径不是有效文件夹 (/output)",
            ));
        }
        let canon = normalize_host_dir(&self.pending_root, "/output")?;
        let mut scrub_set: BTreeSet<String> = self.scrub_prefixes.iter().cloned().collect();
        collect_scrub_variants(&canon, &mut scrub_set);
        let mut scrub_prefixes: Vec<String> = scrub_set.into_iter().collect();
        scrub_prefixes.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        self.scrub_prefixes = scrub_prefixes;
        self.canonical_root = Some(canon.clone());
        Ok(canon)
    }

    /// Validates a relative output path (or `/output/...` virtual path) against all
    /// security rules and checks that no symlink/junction escape or existing file collides.
    ///
    /// Returns the clean normalized relative POSIX path (e.g. `"dept/report.xlsx"`).
    pub fn validate_new_path(&self, rel_path: &str) -> Result<String, GuardError> {
        let segments = parse_and_validate_output_segments(rel_path)?;
        let norm_rel = segments.join("/");
        let vpath = format!("/output/{norm_rel}");

        let Some(canonical_root) = self.canonical_root.as_ref() else {
            // Lazy output root has not been created yet; nothing exists inside it.
            return Ok(norm_rel);
        };

        // Walk existing ancestors to ensure no symlink / Windows junction escape.
        let mut cur = canonical_root.clone();
        let (parents, file_name) = segments.split_at(segments.len() - 1);
        for seg in parents {
            cur.push(seg);
            match fs::symlink_metadata(&cur) {
                Ok(meta) => {
                    if is_symlink_or_junction(&cur, &meta) {
                        return Err(GuardError::new(
                            HostExcType::PermissionError,
                            format!("output path traverses a symlink or junction: '{vpath}'"),
                        ));
                    }
                    if !meta.is_dir() {
                        return Err(GuardError::new(
                            HostExcType::OSError,
                            format!("output parent is not a directory: '{vpath}'"),
                        ));
                    }
                    let canon = fs::canonicalize(&cur).map_err(|_| {
                        GuardError::new(
                            HostExcType::PermissionError,
                            format!("cannot resolve output parent: '{vpath}'"),
                        )
                    })?;
                    if !path_is_within(&canon, canonical_root) {
                        return Err(GuardError::new(
                            HostExcType::PermissionError,
                            format!("output path escapes authorized directory: '{vpath}'"),
                        ));
                    }
                }
                Err(err) if err.kind() == ErrorKind::NotFound => {
                    // Missing intermediate dirs will be created safely during write.
                    return Ok(norm_rel);
                }
                Err(_) => {
                    return Err(GuardError::new(
                        HostExcType::PermissionError,
                        format!("cannot inspect output parent: '{vpath}'"),
                    ));
                }
            }
        }

        let target = cur.join(file_name[0]);
        match fs::symlink_metadata(&target) {
            Ok(_) => Err(GuardError::new(
                HostExcType::FileExistsError,
                format!(
                    "output directory is create-only; existing file cannot be overwritten: '{vpath}'"
                ),
            )),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(norm_rel),
            Err(_) => Err(GuardError::new(
                HostExcType::PermissionError,
                format!("cannot inspect output path: '{vpath}'"),
            )),
        }
    }

    /// Atomically creates a brand-new file inside the Create-Only output directory.
    ///
    /// Fails with `FileExistsError` if the target already exists (never overwrites).
    pub fn write_new_file(
        &mut self,
        rel_path: &str,
        bytes: &[u8],
    ) -> Result<CreatedOutputFile, GuardError> {
        self.write_impl(rel_path, bytes, false)
    }

    /// Stream an existing temporary file into a brand-new create-only output file
    /// without reading the entire payload back into RAM.
    pub fn write_new_file_from_path(
        &mut self,
        rel_path: &str,
        src_path: &Path,
    ) -> Result<CreatedOutputFile, GuardError> {
        let norm_rel = self.validate_new_path(rel_path)?;
        let vpath = format!("/output/{norm_rel}");
        if self.created.len().saturating_add(self.unverified_created.len()) >= self.max_files {
            return Err(GuardError::new(
                HostExcType::PermissionError,
                format!(
                    "output file count limit exceeded (max {} files)",
                    self.max_files
                ),
            ));
        }
        let mut src_file = fs::File::open(src_path).map_err(|e| {
            GuardError::new(
                HostExcType::OSError,
                format!("failed to open generated output file: {}", e.kind()),
            )
        })?;
        let byte_len_u64 = src_file
            .metadata()
            .map_err(|e| {
                GuardError::new(
                    HostExcType::OSError,
                    format!("failed to stat generated output file: {}", e.kind()),
                )
            })?
            .len();
        let byte_len = usize::try_from(byte_len_u64).unwrap_or(usize::MAX);
        if byte_len > self.max_file_bytes {
            return Err(GuardError::new(
                HostExcType::ValueError,
                format!(
                    "output file '{vpath}' size ({byte_len} bytes) exceeds per-file limit ({} bytes)",
                    self.max_file_bytes
                ),
            ));
        }
        let next_total = self.total_bytes_written.saturating_add(byte_len);
        if next_total > self.max_total_bytes {
            return Err(GuardError::new(
                HostExcType::ValueError,
                format!(
                    "output directory total size ({next_total} bytes) exceeds limit ({} bytes)",
                    self.max_total_bytes
                ),
            ));
        }

        let canonical_root = self.ensure_root_created()?;
        let segments: Vec<&str> = norm_rel.split('/').collect();
        let (parents, file_name) = segments.split_at(segments.len() - 1);
        let mut cur = canonical_root.clone();
        for seg in parents {
            cur.push(seg);
            match fs::symlink_metadata(&cur) {
                Ok(meta) => {
                    if is_symlink_or_junction(&cur, &meta) || !meta.is_dir() {
                        return Err(GuardError::new(
                            HostExcType::PermissionError,
                            format!("output parent is invalid or symlinked: '{vpath}'"),
                        ));
                    }
                }
                Err(err) if err.kind() == ErrorKind::NotFound => {
                    fs::create_dir(&cur).map_err(|_| {
                        GuardError::new(
                            HostExcType::OSError,
                            format!("failed to create output subdirectory for '{vpath}'"),
                        )
                    })?;
                    let meta = fs::symlink_metadata(&cur).map_err(|_| {
                        GuardError::new(
                            HostExcType::PermissionError,
                            format!("cannot verify created output subdirectory: '{vpath}'"),
                        )
                    })?;
                    if is_symlink_or_junction(&cur, &meta) || !meta.is_dir() {
                        return Err(GuardError::new(
                            HostExcType::PermissionError,
                            format!("created output subdirectory failed symlink check: '{vpath}'"),
                        ));
                    }
                }
                Err(_) => {
                    return Err(GuardError::new(
                        HostExcType::PermissionError,
                        format!("cannot access output subdirectory for '{vpath}'"),
                    ));
                }
            }
            let canon = fs::canonicalize(&cur).map_err(|_| {
                GuardError::new(
                    HostExcType::PermissionError,
                    format!("cannot verify output subdirectory confinement: '{vpath}'"),
                )
            })?;
            if !path_is_within(&canon, &canonical_root) {
                return Err(GuardError::new(
                    HostExcType::PermissionError,
                    format!("output subdirectory escapes authorized directory: '{vpath}'"),
                ));
            }
        }

        let target = cur.join(file_name[0]);
        if fs::symlink_metadata(&target).is_ok() {
            return Err(GuardError::new(
                HostExcType::FileExistsError,
                format!(
                    "output directory is create-only; existing file cannot be overwritten: '{vpath}'"
                ),
            ));
        }
        let max_file_bytes = self.max_file_bytes;
        self.publish_new(&target, &canonical_root, norm_rel, vpath, |dst_file| {
            let mut buf = [0u8; 64 * 1024];
            let mut copied = 0u64;
            loop {
                let n = src_file.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                copied = copied.saturating_add(n as u64);
                if copied > max_file_bytes as u64 {
                    return Err(io::Error::other("output file grew past per-file limit"));
                }
                dst_file.write_all(&buf[..n])?;
                #[cfg(test)]
                export_visibility::observe(&target)?;
            }
            dst_file.flush()?;
            Ok(usize::try_from(copied).unwrap_or(byte_len))
        })
    }

    /// Create `target` only once its content is complete.
    ///
    /// Distinguishes pre-write failures (nothing published on disk) from post-write
    /// final-path verification failures (file already written on disk; recorded in
    /// `self.unverified_created` so callers never lose its receipt or blindly retry).
    fn publish_new(
        &mut self,
        target: &Path,
        canonical_root: &Path,
        norm_rel: String,
        vpath: String,
        write: impl FnOnce(&mut File) -> io::Result<usize>,
    ) -> Result<CreatedOutputFile, GuardError> {
        let bytes_written = sheetcore::xlsx::write_new_file(target, write).map_err(|err| match err.kind() {
            ErrorKind::AlreadyExists => GuardError::new(
                HostExcType::FileExistsError,
                format!(
                    "output directory is create-only; existing file cannot be overwritten: '{vpath}'"
                ),
            ),
            ErrorKind::PermissionDenied => GuardError::new(
                HostExcType::PermissionError,
                format!("permission denied creating output file: '{vpath}'"),
            ),
            _ => GuardError::new(
                HostExcType::OSError,
                scrub_host_paths(
                    &format!("failed to write output file '{vpath}': {err}"),
                    &self.scrub_prefixes,
                ),
            ),
        })?;
        // The parent was checked before writing. If post-write canonicalization is unsupported
        // or fails, leave the file alone AND record it as unverified rather than losing its receipt.
        let verify_err = match canonicalize_created_target(target) {
            Ok(canon_target) if path_is_within(&canon_target, canonical_root) => None,
            Ok(_) => Some(GuardError::new(
                HostExcType::PermissionError,
                format!(
                    "output file '{vpath}' was written to disk but escaped authorized directory during post-write verification; check the output folder before retrying"
                ),
            )),
            Err(err) if is_unsupported_canonicalize_error(&err) => Some(GuardError::new(
                HostExcType::PermissionError,
                format!(
                    "output file '{vpath}' was written to disk, but the filesystem does not support final-path verification; check the output folder before retrying"
                ),
            )),
            Err(_) => Some(GuardError::new(
                HostExcType::PermissionError,
                format!(
                    "output file '{vpath}' was written to disk, but final-path verification failed; check the output folder before retrying"
                ),
            )),
        };

        self.total_bytes_written = self.total_bytes_written.saturating_add(bytes_written);
        let record = CreatedOutputFile {
            virtual_path: vpath,
            relative_path: norm_rel,
            bytes_written,
        };
        if let Some(err) = verify_err {
            self.unverified_created.push(record);
            return Err(err);
        }
        self.created.push(record.clone());
        Ok(record)
    }

    // Only read back a file created by this request, on its original handle.
    pub(super) fn write_verified_file(
        &mut self,
        rel_path: &str,
        bytes: &[u8],
    ) -> Result<CreatedOutputFile, GuardError> {
        self.write_impl(rel_path, bytes, true)
    }

    fn write_impl(
        &mut self,
        rel_path: &str,
        bytes: &[u8],
        verify: bool,
    ) -> Result<CreatedOutputFile, GuardError> {
        let norm_rel = self.validate_new_path(rel_path)?;
        let vpath = format!("/output/{norm_rel}");

        if self.created.len().saturating_add(self.unverified_created.len()) >= self.max_files {
            return Err(GuardError::new(
                HostExcType::PermissionError,
                format!(
                    "output file count limit exceeded (max {} files)",
                    self.max_files
                ),
            ));
        }
        if bytes.len() > self.max_file_bytes {
            return Err(GuardError::new(
                HostExcType::ValueError,
                format!(
                    "output file '{vpath}' size ({} bytes) exceeds per-file limit ({} bytes)",
                    bytes.len(),
                    self.max_file_bytes
                ),
            ));
        }
        let next_total = self.total_bytes_written.saturating_add(bytes.len());
        if next_total > self.max_total_bytes {
            return Err(GuardError::new(
                HostExcType::ValueError,
                format!(
                    "output directory total size ({next_total} bytes) exceeds limit ({} bytes)",
                    self.max_total_bytes
                ),
            ));
        }

        let canonical_root = self.ensure_root_created()?;
        let segments: Vec<&str> = norm_rel.split('/').collect();
        let (parents, file_name) = segments.split_at(segments.len() - 1);
        let mut cur = canonical_root.clone();

        for seg in parents {
            cur.push(seg);
            match fs::symlink_metadata(&cur) {
                Ok(meta) => {
                    if is_symlink_or_junction(&cur, &meta) || !meta.is_dir() {
                        return Err(GuardError::new(
                            HostExcType::PermissionError,
                            format!("output parent is invalid or symlinked: '{vpath}'"),
                        ));
                    }
                }
                Err(err) if err.kind() == ErrorKind::NotFound => {
                    fs::create_dir(&cur).map_err(|_| {
                        GuardError::new(
                            HostExcType::OSError,
                            format!("failed to create output subdirectory for '{vpath}'"),
                        )
                    })?;
                    let meta = fs::symlink_metadata(&cur).map_err(|_| {
                        GuardError::new(
                            HostExcType::PermissionError,
                            format!("cannot verify created output subdirectory: '{vpath}'"),
                        )
                    })?;
                    if is_symlink_or_junction(&cur, &meta) || !meta.is_dir() {
                        return Err(GuardError::new(
                            HostExcType::PermissionError,
                            format!("created output subdirectory failed symlink check: '{vpath}'"),
                        ));
                    }
                }
                Err(_) => {
                    return Err(GuardError::new(
                        HostExcType::PermissionError,
                        format!("cannot access output subdirectory for '{vpath}'"),
                    ));
                }
            }
            let canon = fs::canonicalize(&cur).map_err(|_| {
                GuardError::new(
                    HostExcType::PermissionError,
                    format!("cannot verify output subdirectory confinement: '{vpath}'"),
                )
            })?;
            if !path_is_within(&canon, &canonical_root) {
                return Err(GuardError::new(
                    HostExcType::PermissionError,
                    format!("output subdirectory escapes authorized directory: '{vpath}'"),
                ));
            }
        }

        let target = cur.join(file_name[0]);
        if fs::symlink_metadata(&target).is_ok() {
            return Err(GuardError::new(
                HostExcType::FileExistsError,
                format!(
                    "output directory is create-only; existing file cannot be overwritten: '{vpath}'"
                ),
            ));
        }

        self.publish_new(&target, &canonical_root, norm_rel, vpath, |file| {
            file.write_all(bytes)?;
            file.flush()?;
            #[cfg(test)]
            export_visibility::observe(&target)?;
            if verify {
                use std::io::Seek;
                file.rewind()?;
                let mut buf = [0u8; 16384];
                for part in bytes.chunks(buf.len()) {
                    file.read_exact(&mut buf[..part.len()])?;
                    if &buf[..part.len()] != part {
                        return Err(io::Error::other("report readback mismatch"));
                    }
                }
                if file.metadata()?.len() != bytes.len() as u64 {
                    return Err(io::Error::other("report length mismatch"));
                }
            }
            Ok(bytes.len())
        })
    }
}

fn canonicalize_created_target(target: &Path) -> io::Result<PathBuf> {
    #[cfg(test)]
    if let Some(res) = post_write_verify_test_hook::canonicalize(target) {
        return res;
    }
    fs::canonicalize(target)
}

fn normalize_host_dir(host_path: &Path, vpath: &str) -> Result<PathBuf, GuardError> {
    match fs::canonicalize(host_path) {
        Ok(canon) => Ok(canon),
        Err(err) if is_unsupported_canonicalize_error(&err) => {
            std::path::absolute(host_path).map_err(|_| {
                GuardError::new(
                    HostExcType::PermissionError,
                    format!("无法规范化挂载目录: {vpath}"),
                )
            })
        }
        Err(_) => Err(GuardError::new(
            HostExcType::PermissionError,
            format!("无法规范化挂载目录: {vpath}"),
        )),
    }
}

fn is_unsupported_canonicalize_error(err: &io::Error) -> bool {
    if err.kind() == ErrorKind::Unsupported {
        return true;
    }
    #[cfg(windows)]
    {
        // ERROR_INVALID_FUNCTION (1) / ERROR_NOT_SUPPORTED (50) on some virtual/DLP/WebDAV filesystems.
        matches!(err.raw_os_error(), Some(1 | 50))
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn resolve_in_mount(
    mount: &MountPoint,
    vpath_norm: &str,
    follow_final: bool,
) -> Result<PathBuf, MountError> {
    let rel = if vpath_norm == mount.virtual_path {
        ""
    } else if let Some(rest) = vpath_norm.strip_prefix(&mount.virtual_path) {
        rest.strip_prefix('/').unwrap_or(rest)
    } else {
        return Err(MountError::NoMountPoint(vpath_norm.to_owned()));
    };

    let mut cur = mount.canonical_root.clone();
    if rel.is_empty() {
        return Ok(cur);
    }
    if mount.kind == MountKind::SingleFile {
        return Err(mount_io_err(
            ErrorKind::NotADirectory,
            "Not a directory",
            vpath_norm,
        ));
    }

    let segments: Vec<&str> = rel.split('/').collect();
    for (idx, &seg) in segments.iter().enumerate() {
        if seg.is_empty()
            || seg == "."
            || seg == ".."
            || seg.contains('\\')
            || seg.contains(':')
            || seg.contains('\0')
        {
            return Err(MountError::PathEscape {
                virtual_path: vpath_norm.to_owned(),
            });
        }
        cur.push(seg);
        let is_last = idx + 1 == segments.len();
        let meta = fs::symlink_metadata(&cur).map_err(|e| map_std_io(e, vpath_norm))?;
        let is_link = is_symlink_or_junction(&cur, &meta);
        if is_link {
            if !is_last || follow_final {
                let canon = fs::canonicalize(&cur).map_err(|e| {
                    if e.kind() == ErrorKind::NotFound {
                        mount_not_found(vpath_norm)
                    } else {
                        MountError::PathEscape {
                            virtual_path: vpath_norm.to_owned(),
                        }
                    }
                })?;
                if !path_is_within(&canon, &mount.canonical_root) {
                    return Err(MountError::PathEscape {
                        virtual_path: vpath_norm.to_owned(),
                    });
                }
                cur = canon;
            }
        } else if is_reparse_point(&meta)
            && (!is_last || follow_final)
            && let Ok(canon) = fs::canonicalize(&cur)
            && !path_is_within(&canon, &mount.canonical_root)
        {
            return Err(MountError::PathEscape {
                virtual_path: vpath_norm.to_owned(),
            });
        }
    }

    Ok(cur)
}

fn verify_final_confinement(
    host_path: &Path,
    canonical_root: &Path,
    vpath: &str,
) -> Result<(), MountError> {
    match fs::canonicalize(host_path) {
        Ok(canon) => {
            if path_is_within(&canon, canonical_root) {
                Ok(())
            } else {
                Err(MountError::PathEscape {
                    virtual_path: vpath.to_owned(),
                })
            }
        }
        Err(err) if is_unsupported_canonicalize_error(&err) => {
            if path_is_within(host_path, canonical_root) {
                Ok(())
            } else {
                Err(MountError::PathEscape {
                    virtual_path: vpath.to_owned(),
                })
            }
        }
        Err(err) => Err(map_std_io(err, vpath)),
    }
}

fn read_file_confined(
    mount: &MountPoint,
    vpath_norm: &str,
    limit_bytes: u64,
) -> Result<Vec<u8>, MountError> {
    let host_path = resolve_in_mount(mount, vpath_norm, true)?;
    verify_final_confinement(&host_path, &mount.canonical_root, vpath_norm)?;

    let meta = fs::metadata(&host_path).map_err(|e| map_std_io(e, vpath_norm))?;
    if meta.is_dir() {
        return Err(mount_io_err(
            ErrorKind::IsADirectory,
            "Is a directory",
            vpath_norm,
        ));
    }
    if !meta.is_file() {
        return Err(mount_io_err(
            ErrorKind::PermissionDenied,
            "Permission denied",
            vpath_norm,
        ));
    }
    if meta.len() > limit_bytes {
        return Err(MountError::MemoryUsageLimitExceeded(limit_bytes));
    }

    let file = File::open(&host_path).map_err(|e| map_std_io(e, vpath_norm))?;
    let handle_meta = file.metadata().map_err(|e| map_std_io(e, vpath_norm))?;
    if handle_meta.is_dir() {
        return Err(mount_io_err(
            ErrorKind::IsADirectory,
            "Is a directory",
            vpath_norm,
        ));
    }
    if !handle_meta.is_file() {
        return Err(mount_io_err(
            ErrorKind::PermissionDenied,
            "Permission denied",
            vpath_norm,
        ));
    }
    if handle_meta.len() > limit_bytes {
        return Err(MountError::MemoryUsageLimitExceeded(limit_bytes));
    }

    let prealloc = usize::try_from(handle_meta.len())
        .unwrap_or(0)
        .min(8 * 1024 * 1024);
    let mut content = Vec::with_capacity(prealloc);
    file.take(limit_bytes.saturating_add(1))
        .read_to_end(&mut content)
        .map_err(|e| map_std_io(e, vpath_norm))?;
    if content.len() as u64 > limit_bytes {
        return Err(MountError::MemoryUsageLimitExceeded(limit_bytes));
    }
    Ok(content)
}

fn bytes_to_utf8(bytes: Vec<u8>) -> Result<String, MountError> {
    String::from_utf8(bytes).map_err(|err| {
        let utf8_error = err.utf8_error();
        let start = utf8_error.valid_up_to();
        let end = utf8_error
            .error_len()
            .map_or(err.as_bytes().len(), |len| start + len);
        let reason = utf8_error_reason(err.as_bytes()[start], utf8_error.error_len());
        MountError::InvalidUtf8 {
            start,
            end,
            first_byte: err.as_bytes()[start],
            reason,
            data: UnicodeErrorData::decode("utf-8", err.as_bytes(), start, end, reason),
        }
    })
}

#[inline]
fn touch_progress(progress: Option<&SandboxProgress>) {
    if let Some(p) = progress {
        p.touch_activity();
    }
}

#[inline]
fn is_cancelled(cancel: Option<&SandboxCancel>) -> bool {
    cancel.is_some_and(SandboxCancel::is_cancelled)
}

fn cancelled_guard_error() -> GuardError {
    GuardError::new(HostExcType::RuntimeError, "operation cancelled")
}

fn cancelled_mount_error(vpath: &str) -> MountError {
    MountError::Io(
        io::Error::new(ErrorKind::Interrupted, "operation cancelled"),
        vpath.to_owned(),
    )
}

fn ext_filter_matches(name: &str, ext_filter: Option<&BTreeSet<String>>) -> bool {
    let Some(allowed) = ext_filter else {
        return true;
    };
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => allowed.contains(&ext.to_ascii_lowercase()),
        _ => false,
    }
}

fn mount_io_err(kind: ErrorKind, msg: &str, vpath: &str) -> MountError {
    MountError::Io(io::Error::new(kind, msg), vpath.to_owned())
}

fn mount_not_found(vpath: &str) -> MountError {
    mount_io_err(ErrorKind::NotFound, "No such file or directory", vpath)
}

fn map_std_io(err: io::Error, vpath: &str) -> MountError {
    MountError::Io(err, vpath.to_owned())
}

fn path_matches_mount(normalized_path: &str, mount_virtual_path: &str) -> bool {
    normalized_path == mount_virtual_path
        || (normalized_path.starts_with(mount_virtual_path)
            && normalized_path.as_bytes().get(mount_virtual_path.len()) == Some(&b'/'))
}

fn format_child_vpath(parent: &str, child: &str) -> String {
    if parent == "/" || parent.ends_with('/') {
        format!("{parent}{child}")
    } else {
        format!("{parent}/{child}")
    }
}

fn reject_overlong_virtual_path(path: &str) -> Result<(), MountError> {
    if path.len() > MAX_VIRTUAL_PATH_BYTES {
        return Err(MountError::Io(
            io::Error::new(ErrorKind::InvalidFilename, "File name too long"),
            path.chars().take(128).collect(),
        ));
    }
    let mut count = 0usize;
    for seg in path.split('/') {
        if seg.is_empty() {
            continue;
        }
        count += 1;
        if count > MAX_VIRTUAL_COMPONENTS || seg.len() > MAX_VIRTUAL_COMPONENT_BYTES {
            return Err(MountError::Io(
                io::Error::new(ErrorKind::InvalidFilename, "File name too long"),
                path.chars().take(128).collect(),
            ));
        }
    }
    Ok(())
}

fn reject_overlong_pattern(parts: &[String]) -> Result<(), MountError> {
    const MAX_PARTS: usize = MAX_VIRTUAL_COMPONENTS + 1;
    let mut joined = String::new();
    for (idx, seg) in parts.iter().flat_map(|p| p.split('/')).take(MAX_PARTS).enumerate() {
        let mut end = seg.len().min(MAX_VIRTUAL_COMPONENT_BYTES + 1);
        while !seg.is_char_boundary(end) {
            end += 1;
        }
        if idx > 0 {
            joined.push('/');
        }
        joined.push_str(&seg[..end]);
    }
    reject_overlong_virtual_path(&joined)
}

/// Checks whether `candidate` equals or lies strictly inside `root` component-wise.
///
/// On Windows, compares drive letters, UNC server/share names, verbatim vs non-verbatim
/// prefixes (`\\?\C:` vs `C:`, `\\?\UNC\srv\sh` vs `\\srv\sh`), and directory names
/// case-insensitively.
pub(crate) fn path_is_within(candidate: &Path, root: &Path) -> bool {
    #[cfg(windows)]
    {
        let mut cand_it = candidate.components();
        for root_comp in root.components() {
            let Some(cand_comp) = cand_it.next() else {
                return false;
            };
            if !windows_component_eq(&cand_comp, &root_comp) {
                return false;
            }
        }
        true
    }
    #[cfg(not(windows))]
    {
        candidate.starts_with(root)
    }
}

#[cfg(windows)]
fn windows_component_eq(a: &Component<'_>, b: &Component<'_>) -> bool {
    match (a, b) {
        (Component::RootDir, Component::RootDir)
        | (Component::CurDir, Component::CurDir)
        | (Component::ParentDir, Component::ParentDir) => true,
        (Component::Normal(na), Component::Normal(nb)) => {
            na.to_string_lossy().to_lowercase() == nb.to_string_lossy().to_lowercase()
        }
        (Component::Prefix(pa), Component::Prefix(pb)) => {
            windows_prefix_eq(pa.kind(), pb.kind())
        }
        _ => false,
    }
}

#[cfg(windows)]
fn windows_prefix_eq(a: Prefix<'_>, b: Prefix<'_>) -> bool {
    match (a, b) {
        (Prefix::Disk(da) | Prefix::VerbatimDisk(da), Prefix::Disk(db) | Prefix::VerbatimDisk(db)) => {
            da.eq_ignore_ascii_case(&db)
        }
        (
            Prefix::UNC(sa, sha) | Prefix::VerbatimUNC(sa, sha),
            Prefix::UNC(sb, shb) | Prefix::VerbatimUNC(sb, shb),
        ) => {
            sa.to_string_lossy().to_lowercase() == sb.to_string_lossy().to_lowercase()
                && sha.to_string_lossy().to_lowercase() == shb.to_string_lossy().to_lowercase()
        }
        (Prefix::Verbatim(va), Prefix::Verbatim(vb)) => {
            va.to_string_lossy().to_lowercase() == vb.to_string_lossy().to_lowercase()
        }
        (Prefix::DeviceNS(da), Prefix::DeviceNS(db)) => {
            da.to_string_lossy().to_lowercase() == db.to_string_lossy().to_lowercase()
        }
        _ => false,
    }
}

fn validate_mount_virtual_path(vpath: &str) -> Result<String, GuardError> {
    if vpath.is_empty() || !vpath.starts_with('/') {
        return Err(GuardError::new(
            HostExcType::ValueError,
            format!("mount virtual path must start with '/': '{vpath}'"),
        ));
    }
    if vpath.contains('\0') || vpath.contains('\\') || vpath.contains(':') {
        return Err(GuardError::new(
            HostExcType::ValueError,
            "mount virtual path contains forbidden characters",
        ));
    }
    if vpath.split('/').any(|seg| seg == "..") {
        return Err(GuardError::new(
            HostExcType::ValueError,
            "mount virtual path cannot contain '..'",
        ));
    }
    let norm = normalize_virtual_path(vpath).into_owned();
    if norm == "/" {
        return Err(GuardError::new(
            HostExcType::ValueError,
            "cannot mount directly at root '/'",
        ));
    }
    Ok(norm)
}

fn validate_virtual_query_path(vpath: &str) -> Result<String, GuardError> {
    if vpath.is_empty() {
        return Err(GuardError::new(
            HostExcType::ValueError,
            "virtual path cannot be empty",
        ));
    }
    if vpath.contains('\0') {
        return Err(GuardError::new(
            HostExcType::ValueError,
            "embedded null byte in path",
        ));
    }
    if vpath.contains('\\')
        || has_windows_drive_prefix(vpath)
        || vpath.split('/').any(|s| s == "..")
    {
        return Err(GuardError::new(
            HostExcType::PermissionError,
            format!("[Errno 13] Permission denied: '{vpath}'"),
        ));
    }
    if !vpath.starts_with('/') {
        return Err(GuardError::new(
            HostExcType::PermissionError,
            format!("virtual path must be absolute (e.g. '/input/...'): '{vpath}'"),
        ));
    }
    Ok(vpath.to_owned())
}

fn has_windows_drive_prefix(path: &str) -> bool {
    path.split('/').any(|seg| {
        let b = seg.as_bytes();
        b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
    }) || path.contains(':')
}

fn parse_and_validate_output_segments(raw_path: &str) -> Result<Vec<&str>, GuardError> {
    if raw_path.is_empty() {
        return Err(GuardError::new(
            HostExcType::ValueError,
            "output path cannot be empty",
        ));
    }
    if raw_path.len() > MAX_OUTPUT_PATH_BYTES {
        return Err(GuardError::new(
            HostExcType::ValueError,
            "output path exceeds maximum length",
        ));
    }
    if raw_path.contains('\0') {
        return Err(GuardError::new(
            HostExcType::ValueError,
            "embedded null byte in output path",
        ));
    }
    if raw_path.contains('\\') || raw_path.contains(':') {
        return Err(GuardError::new(
            HostExcType::PermissionError,
            "output path cannot contain backslashes, drive letters, or ':'",
        ));
    }
    if raw_path.chars().any(|c| (c as u32) < 0x20 || c == '\x7f') {
        return Err(GuardError::new(
            HostExcType::ValueError,
            "output path contains control characters",
        ));
    }

    let rel = if let Some(rest) = raw_path.strip_prefix("/output/") {
        rest
    } else if raw_path.starts_with('/') {
        return Err(GuardError::new(
            HostExcType::PermissionError,
            "output path must be relative or start with '/output/'",
        ));
    } else {
        raw_path
    };

    if rel.is_empty() || rel.ends_with('/') {
        return Err(GuardError::new(
            HostExcType::ValueError,
            "output path must name a file, not a directory",
        ));
    }

    let segments: Vec<&str> = rel.split('/').collect();
    if segments.len() > MAX_OUTPUT_DEPTH {
        return Err(GuardError::new(
            HostExcType::ValueError,
            "output path nesting depth exceeds limit",
        ));
    }

    for &seg in &segments {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(GuardError::new(
                HostExcType::PermissionError,
                "output path contains disallowed segment (empty, '.', or '..')",
            ));
        }
        if seg.len() > MAX_OUTPUT_SEGMENT_BYTES {
            return Err(GuardError::new(
                HostExcType::ValueError,
                "output path component exceeds maximum length",
            ));
        }
        if seg.starts_with(' ') || seg.ends_with(' ') || seg.ends_with('.') {
            return Err(GuardError::new(
                HostExcType::ValueError,
                "output path component cannot start/end with space or end with '.'",
            ));
        }
        if seg
            .chars()
            .any(|c| matches!(c, '<' | '>' | '"' | '|' | '?' | '*'))
        {
            return Err(GuardError::new(
                HostExcType::ValueError,
                "output path contains invalid filename character",
            ));
        }
        if is_windows_reserved_device_name(seg) {
            return Err(GuardError::new(
                HostExcType::ValueError,
                "output path uses a reserved Windows device name",
            ));
        }
    }

    let file_name = segments[segments.len() - 1];
    let Some((stem, ext)) = file_name.rsplit_once('.') else {
        return Err(GuardError::new(
            HostExcType::ValueError,
            format!("output file must have an allowed extension: {ALLOWED_OUTPUT_EXTS:?}"),
        ));
    };
    if stem.is_empty() {
        return Err(GuardError::new(
            HostExcType::ValueError,
            "output filename stem cannot be empty",
        ));
    }
    let ext_lower = ext.to_ascii_lowercase();
    if !ALLOWED_OUTPUT_EXTS.contains(&ext_lower.as_str()) {
        return Err(GuardError::new(
            HostExcType::ValueError,
            format!(
                "unsupported output file extension '.{ext_lower}'; allowed: {}",
                ALLOWED_OUTPUT_EXTS.join(", ")
            ),
        ));
    }

    Ok(segments)
}

fn is_windows_reserved_device_name(segment: &str) -> bool {
    let base = segment.split('.').next().unwrap_or(segment);
    let upper = base.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

#[cfg(windows)]
fn is_reparse_point(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
}

#[cfg(not(windows))]
fn is_reparse_point(_meta: &fs::Metadata) -> bool {
    false
}

/// Detects real symbolic links and Windows NTFS directory junctions (`mklink /J`),
/// without falsely rejecting OneDrive/Cloud/DLP non-link reparse points.
#[cfg(windows)]
fn is_symlink_or_junction(path: &Path, meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    if is_reparse_point(meta) {
        // On Windows, `std::fs::read_link` succeeds strictly for `IO_REPARSE_TAG_SYMLINK`
        // and `IO_REPARSE_TAG_MOUNT_POINT` (NTFS junctions), and returns Err for cloud/DLP tags.
        return fs::read_link(path).is_ok();
    }
    false
}

#[cfg(not(windows))]
fn is_symlink_or_junction(_path: &Path, meta: &fs::Metadata) -> bool {
    meta.file_type().is_symlink()
}

fn meta_mtime_secs(meta: &fs::Metadata) -> f64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map_or(0.0, |d| d.as_secs_f64())
}

fn meta_mtime_ms(meta: &fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

fn build_virtual_entry(
    norm_path: String,
    size: u64,
    mtime_ms: i64,
    is_file: bool,
    is_dir: bool,
) -> VirtualFileEntry {
    let name = norm_path
        .rsplit('/')
        .next()
        .unwrap_or(norm_path.as_str())
        .to_owned();
    let (stem, ext) = if is_file {
        match name.rsplit_once('.') {
            Some((s, e)) if !s.is_empty() => (s.to_owned(), e.to_ascii_lowercase()),
            _ => (name.clone(), String::new()),
        }
    } else {
        (name.clone(), String::new())
    };
    VirtualFileEntry {
        path: norm_path,
        name,
        stem,
        ext,
        size,
        mtime_ms,
        is_file,
        is_dir,
    }
}

pub(crate) fn collect_scrub_variants(path: &Path, out: &mut BTreeSet<String>) {
    let raw = path.to_string_lossy().to_string();
    if raw.len() >= 3 {
        out.insert(raw.clone());
        out.insert(raw.replace('\\', "/"));
        if let Some(stripped) = raw.strip_prefix(r"\\?\") {
            if stripped.len() >= 3 {
                out.insert(stripped.to_owned());
                out.insert(stripped.replace('\\', "/"));
            }
            // Handle verbatim UNC paths (`\\?\UNC\server\share\...` -> `\\server\share\...`).
            if let Some((prefix, unc_tail)) = stripped.split_at_checked(4)
                && prefix.eq_ignore_ascii_case(r"UNC\")
                && unc_tail.len() >= 3
            {
                let unc = format!(r"\\{unc_tail}");
                out.insert(unc.clone());
                out.insert(unc.replace('\\', "/"));
            }
        }
    }
}

fn scrub_host_paths(msg: &str, prefixes: &[String]) -> String {
    let mut result = msg.to_owned();
    for prefix in prefixes {
        if prefix.is_empty() || result.len() < prefix.len() {
            continue;
        }
        #[cfg(windows)]
        {
            let hay_lower = result.to_lowercase();
            let needle_lower = prefix.to_lowercase();
            if hay_lower.contains(&needle_lower) {
                result = replace_with_precomputed_lower(
                    &result,
                    &hay_lower,
                    prefix,
                    &needle_lower,
                    "<redacted>",
                );
            }
        }
        #[cfg(not(windows))]
        {
            if result.contains(prefix.as_str()) {
                result = result.replace(prefix.as_str(), "<redacted>");
            }
        }
    }
    result
}

#[cfg(windows)]
fn replace_with_precomputed_lower(
    haystack: &str,
    hay_lower: &str,
    needle: &str,
    needle_lower: &str,
    replacement: &str,
) -> String {
    // Safe fallback when lowercasing changes UTF-8 byte lengths: try exact replace.
    if hay_lower.len() != haystack.len() || needle_lower.len() != needle.len() {
        return haystack.replace(needle, replacement);
    }
    let mut out = String::with_capacity(haystack.len());
    let mut start = 0usize;
    while let Some(rel) = hay_lower[start..].find(needle_lower) {
        let idx = start + rel;
        out.push_str(&haystack[start..idx]);
        out.push_str(replacement);
        start = idx + needle.len();
    }
    out.push_str(&haystack[start..]);
    out
}

// Compile-time guarantee that fs_guard types can move across background worker threads.
const _: fn() = || {
    fn assert_send<T: Send>() {}
    assert_send::<ReadOnlyMounts>();
    assert_send::<CreateOnlyOutputDir>();
};

#[cfg(test)]
mod export_visibility {
    use super::*;
    use crate::test_env::TestEnv;
    use std::cell::RefCell;
    use std::io::Write;

    #[derive(Clone, Copy, Debug)]
    enum AtWrite { Observe, Fail, Compete }
    thread_local! {
        static AT_WRITE: RefCell<Option<AtWrite>> = const { RefCell::new(None) };
    }

    pub(super) fn observe(final_path: &Path) -> io::Result<()> {
        let Some(action) = AT_WRITE.with(|p| p.borrow_mut().take()) else { return Ok(()) };
        assert_eq!(final_path.file_name().unwrap(), "ledger.csv");
        assert!(!final_path.try_exists()?, "完成前已见正式名称");
        match action {
            AtWrite::Observe => Ok(()),
            AtWrite::Fail => Err(io::Error::other("合成写入中断")),
            AtWrite::Compete => {
                let mut other = fs::OpenOptions::new().write(true).create_new(true).open(final_path)?;
                other.write_all(b"prior,88\n")?;
                other.sync_all()
            }
        }
    }

    #[test]
    fn o03_stream_bytes_and_verified_reports_publish_complete_files_without_replacing_a_peer() {
        let env = TestEnv::new("o03-visible");
        let payload = b"amount,8\n".repeat(16_384);
        let input = env.path("generated.csv");
        fs::write(&input, &payload).unwrap();
        for mode in ["stream", "bytes", "verified"] {
            for action in [AtWrite::Observe, AtWrite::Fail, AtWrite::Compete] {
                let root = env.path(&format!("output-{mode}-{action:?}"));
                fs::create_dir_all(&root).unwrap();
                let mut spec = OutputDirSpec::new(root.clone());
                spec.max_files = 1;
                spec.max_file_bytes = payload.len();
                spec.max_total_bytes = payload.len();
                let mut output = CreateOnlyOutputDir::new(spec).unwrap();
                let run = |dir: &mut CreateOnlyOutputDir, name: &str| match mode {
                    "stream" => dir.write_new_file_from_path(name, &input),
                    "verified" => dir.write_verified_file(name, &payload),
                    _ => dir.write_new_file(name, &payload),
                };
                AT_WRITE.with(|p| *p.borrow_mut() = Some(action));
                let out = run(&mut output, "ledger.csv");
                assert!(AT_WRITE.with(|p| p.borrow().is_none()), "观测点未到达");
                let target = root.join("ledger.csv");
                match action {
                    AtWrite::Observe => {
                        out.unwrap();
                        assert_eq!(fs::read(&target).unwrap(), payload);
                        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
                    }
                    AtWrite::Fail | AtWrite::Compete => {
                        assert!(out.is_err());
                        assert_eq!(output.total_bytes_written(), 0);
                        assert!(output.created_files().is_empty());
                        if matches!(action, AtWrite::Compete) {
                            assert_eq!(fs::read(&target).unwrap(), b"prior,88\n");
                            assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
                            run(&mut output, "retry.csv").unwrap();
                            assert_eq!(fs::read(root.join("retry.csv")).unwrap(), payload);
                            assert_eq!(fs::read(&target).unwrap(), b"prior,88\n");
                        } else {
                            assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
                            run(&mut output, "ledger.csv").unwrap();
                            assert_eq!(fs::read(&target).unwrap(), payload);
                        }
                    }
                }
                assert!(run(&mut output, "ledger.csv").is_err());
                assert_eq!(output.total_bytes_written(), payload.len());
                assert_eq!(output.created_files().len(), 1);
                assert_eq!(fs::read(&input).unwrap(), payload);
            }
        }
    }
}

#[cfg(test)]
mod m5p2b_jobs;

#[cfg(test)]
pub(crate) mod post_write_verify_test_hook {
    use super::*;
    use std::cell::Cell;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum Mode {
        Normal,
        Unsupported,
        Escaped,
    }

    thread_local! {
        static MODE: Cell<Mode> = const { Cell::new(Mode::Normal) };
    }

    pub(crate) struct HookGuard;

    impl Drop for HookGuard {
        fn drop(&mut self) {
            MODE.with(|m| m.set(Mode::Normal));
        }
    }

    pub(crate) fn set_mode(mode: Mode) -> HookGuard {
        MODE.with(|m| m.set(mode));
        HookGuard
    }

    pub(super) fn canonicalize(_target: &Path) -> Option<io::Result<PathBuf>> {
        match MODE.with(Cell::get) {
            Mode::Normal => None,
            Mode::Unsupported => Some(Err(io::Error::new(
                ErrorKind::Unsupported,
                "injected unsupported final-path canonicalize",
            ))),
            Mode::Escaped => Some(Ok(PathBuf::from("Z:\\__m5p3b_escaped__\\file.csv"))),
        }
    }
}

#[cfg(test)]
mod m5p3b_tests {
    use super::*;
    use crate::test_env::TestEnv;

    #[test]
    fn m5p3b_892_post_write_canonicalize_unsupported_records_unverified_receipt() {
        let env = TestEnv::new("m5p3b-892-unverified");
        let payload = b"col1,col2\n10,20\n";
        let src_path = env.path("staged.csv");
        fs::write(&src_path, payload).unwrap();

        for mode in ["bytes", "stream", "verified"] {
            let root = env.path(&format!("out-{mode}"));
            fs::create_dir_all(&root).unwrap();
            let mut spec = OutputDirSpec::new(root.clone());
            spec.max_files = 3;
            let mut dir = CreateOnlyOutputDir::new(spec).unwrap();

            // 1. Normal path records in created_files() and leaves unverified_files() empty.
            let ok = match mode {
                "stream" => dir.write_new_file_from_path("ok.csv", &src_path),
                "verified" => dir.write_verified_file("ok.csv", payload),
                _ => dir.write_new_file("ok.csv", payload),
            }
            .expect("normal write must succeed");
            assert_eq!(ok.virtual_path, "/output/ok.csv");
            assert_eq!(dir.created_files().len(), 1);
            assert!(dir.unverified_files().is_empty());

            // 2. Pre-write failure (duplicate target) adds to neither created nor unverified.
            let pre_err = match mode {
                "stream" => dir.write_new_file_from_path("ok.csv", &src_path),
                "verified" => dir.write_verified_file("ok.csv", payload),
                _ => dir.write_new_file("ok.csv", payload),
            }
            .expect_err("duplicate must fail pre-write");
            assert_eq!(pre_err.exc_type, HostExcType::FileExistsError);
            assert_eq!(dir.created_files().len(), 1);
            assert!(dir.unverified_files().is_empty());

            // 3. Post-write Unsupported canonicalize: file landed on disk, error warns against
            //    blind retry, and receipt is recorded in unverified_files() (plus quota accounted).
            {
                let _hook = post_write_verify_test_hook::set_mode(
                    post_write_verify_test_hook::Mode::Unsupported,
                );
                let post_err = match mode {
                    "stream" => dir.write_new_file_from_path("unverified.csv", &src_path),
                    "verified" => dir.write_verified_file("unverified.csv", payload),
                    _ => dir.write_new_file("unverified.csv", payload),
                }
                .expect_err("unsupported post-write canonicalize must return error");
                assert_eq!(post_err.exc_type, HostExcType::PermissionError);
                assert!(
                    post_err.message.contains("written to disk")
                        && post_err.message.contains("before retrying"),
                    "{mode}: unexpected error message: {}",
                    post_err.message
                );
            }
            assert!(root.join("unverified.csv").is_file());
            assert_eq!(fs::read(root.join("unverified.csv")).unwrap(), payload);
            assert_eq!(dir.created_files().len(), 1);
            assert_eq!(dir.unverified_files().len(), 1);
            assert_eq!(dir.unverified_files()[0].virtual_path, "/output/unverified.csv");
            assert_eq!(dir.unverified_files()[0].bytes_written, payload.len());
            assert_eq!(dir.total_bytes_written(), payload.len() * 2);

            // 4. Post-write confinement escape also records unverified receipt and warns.
            {
                let _hook = post_write_verify_test_hook::set_mode(
                    post_write_verify_test_hook::Mode::Escaped,
                );
                let esc_err = match mode {
                    "stream" => dir.write_new_file_from_path("escaped.csv", &src_path),
                    "verified" => dir.write_verified_file("escaped.csv", payload),
                    _ => dir.write_new_file("escaped.csv", payload),
                }
                .expect_err("escaped post-write path must return error");
                assert_eq!(esc_err.exc_type, HostExcType::PermissionError);
                assert!(esc_err.message.contains("written to disk"));
            }
            assert_eq!(dir.created_files().len(), 1);
            assert_eq!(dir.unverified_files().len(), 2);
            assert_eq!(dir.unverified_files()[1].virtual_path, "/output/escaped.csv");

            // Quota (max_files = 3) counts created + unverified so a 4th file is blocked.
            let cap_err = dir
                .write_new_file("fourth.csv", b"x")
                .expect_err("created + unverified must count toward max_files");
            assert_eq!(cap_err.exc_type, HostExcType::PermissionError);
        }
    }
}
