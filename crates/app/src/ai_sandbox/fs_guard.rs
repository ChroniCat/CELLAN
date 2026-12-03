//! Filesystem security boundary for CELLAN's Python sandbox:
//! 1. `ReadOnlyMounts`: wraps `monty_fs::MountTable` in strictly `MountMode::ReadOnly`
//!    with descriptor-based confinement (`cap-std`) and host-path scrubbing.
//! 2. `CreateOnlyOutputDir`: strictly create-only output folder guard that validates
//!    relative virtual paths, blocks symlinks/junctions/traversal/reserved names,
//!    enforces extension allowlist + size quotas, and atomically creates brand-new files
//!    via `OpenOptions::create_new(true)` (never overwriting or deleting existing files).

use std::collections::{BTreeSet, VecDeque};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use monty_fs::{MountCallOutcome, MountError, MountMode, MountTable};
use monty_types::unstable::{self, MontyNode};
use monty_types::{MontyException, MontyPath, OsFunctionCall, normalize_virtual_path};
use serde::{Deserialize, Serialize};

use super::protocol::{HostExcType, HostResponse, MountSpec};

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
const MAX_LIST_DIRS_VISITED: usize = 2_000;
const MAX_VIRTUAL_DEPTH: usize = 32;
const MAX_OUTPUT_DEPTH: usize = 16;
const MAX_OUTPUT_SEGMENT_BYTES: usize = 200;
const MAX_OUTPUT_PATH_BYTES: usize = 512;

/// Maps user-selected read-only host directories to clean virtual paths
/// (`/input`, `/input_2`, `/input_3`, ...).
#[must_use]
pub fn mount_specs_from_paths(paths: &[PathBuf]) -> Vec<MountSpec> {
    paths
        .iter()
        .enumerate()
        .map(|(idx, host_path)| MountSpec {
            virtual_path: if idx == 0 {
                "/input".to_owned()
            } else {
                format!("/input_{}", idx + 1)
            },
            host_path: host_path.clone(),
        })
        .collect()
}

/// Configuration for the optional Create-Only output directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputDirSpec {
    pub host_path: PathBuf,
    pub max_file_bytes: usize,
    pub max_total_bytes: usize,
    pub max_files: usize,
}

impl OutputDirSpec {
    #[must_use]
    pub fn new(host_path: PathBuf) -> Self {
        Self {
            host_path,
            max_file_bytes: DEFAULT_OUTPUT_MAX_FILE_BYTES,
            max_total_bytes: DEFAULT_OUTPUT_MAX_TOTAL_BYTES,
            max_files: DEFAULT_OUTPUT_MAX_FILES,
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
    pub is_file: bool,
    pub is_dir: bool,
}

/// Read-only mounted input directories backed by `monty_fs::MountTable` (`cap-std`).
pub struct ReadOnlyMounts {
    table: MountTable,
    #[allow(dead_code)]
    specs: Vec<MountSpec>,
    scrub_prefixes: Vec<String>,
}

impl ReadOnlyMounts {
    /// Opens and validates all configured read-only mounts.
    pub fn from_specs(specs: &[MountSpec]) -> Result<Self, GuardError> {
        let mut table = MountTable::new();
        let mut normalized_specs = Vec::with_capacity(specs.len());
        let mut scrub_set = BTreeSet::new();

        for spec in specs {
            let vpath = validate_mount_virtual_path(&spec.virtual_path)?;
            collect_scrub_variants(&spec.host_path, &mut scrub_set);

            let meta = fs::metadata(&spec.host_path).map_err(|_| {
                GuardError::new(
                    HostExcType::FileNotFoundError,
                    format!("挂载目录不存在或无法访问: {vpath}"),
                )
            })?;
            if !meta.is_dir() {
                return Err(GuardError::new(
                    HostExcType::ValueError,
                    format!("挂载目标不是有效文件夹: {vpath}"),
                ));
            }
            let canon = fs::canonicalize(&spec.host_path).map_err(|_| {
                GuardError::new(
                    HostExcType::PermissionError,
                    format!("无法规范化挂载目录: {vpath}"),
                )
            })?;
            collect_scrub_variants(&canon, &mut scrub_set);

            table
                .mount(&vpath, &canon, MountMode::ReadOnly, None)
                .map_err(|err| match err {
                    MountError::OverlappingMounts {
                        virtual_path,
                        existing_virtual_path,
                        ..
                    } => GuardError::new(
                        HostExcType::ValueError,
                        format!(
                            "挂载目录存在重叠（{virtual_path} 与 {existing_virtual_path}），请移除重复或包含关系的文件夹"
                        ),
                    ),
                    _ => GuardError::new(
                        HostExcType::PermissionError,
                        format!("无法以只读模式挂载目录: {vpath}"),
                    ),
                })?;

            normalized_specs.push(MountSpec {
                virtual_path: vpath,
                host_path: canon,
            });
        }

        let mut scrub_prefixes: Vec<String> = scrub_set.into_iter().collect();
        scrub_prefixes.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));

        Ok(Self {
            table,
            specs: normalized_specs,
            scrub_prefixes,
        })
    }

    #[allow(dead_code)]
    #[must_use]
    pub fn specs(&self) -> &[MountSpec] {
        &self.specs
    }

    /// Routes an interpreter `OsFunctionCall` through the read-only `MountTable`.
    ///
    /// Defense-in-depth: rejects write operations upfront even before dispatch.
    pub fn handle_os_call(&mut self, call: OsFunctionCall) -> MountCallOutcome {
        let is_mutating_open = matches!(&call, OsFunctionCall::Open(a) if a.mode.writable());
        if call.is_write() || is_mutating_open {
            let vpath = call
                .fs_primary_path()
                .unwrap_or("<write>")
                .to_owned();
            return MountCallOutcome::Handled(Err(MountError::ReadOnly(vpath)));
        }
        self.table.handle_os_call(call)
    }

    /// Scrubs all mounted host paths (raw, canonical, slash-variant, case-insensitive
    /// on Windows) from an error or output string so host paths never leak.
    #[must_use]
    pub fn sanitize_error(&self, msg: &str) -> String {
        scrub_host_paths(msg, &self.scrub_prefixes)
    }

    /// Queries metadata for a single virtual path strictly through `MountTable`.
    pub fn stat(&mut self, virtual_path: &str) -> Result<VirtualFileEntry, GuardError> {
        let req_path = validate_virtual_query_path(virtual_path)?;
        let obj = match self
            .table
            .handle_os_call(OsFunctionCall::Stat(MontyPath::new(req_path.clone())))
        {
            MountCallOutcome::Handled(Ok(obj)) => obj,
            MountCallOutcome::Handled(Err(err)) => return Err(self.map_mount_error(err)),
            MountCallOutcome::NotHandled(_) => {
                return Err(GuardError::new(
                    HostExcType::PermissionError,
                    format!("[Errno 13] Permission denied: '{req_path}'"),
                ));
            }
        };

        let root_ref = obj.as_ref();
        let MontyNode::NamedTuple { values, .. } = unstable::node(root_ref) else {
            return Err(GuardError::new(
                HostExcType::RuntimeError,
                format!("unexpected stat payload for '{req_path}'"),
            ));
        };
        if values.len() < 7 {
            return Err(GuardError::new(
                HostExcType::RuntimeError,
                format!("incomplete stat payload for '{req_path}'"),
            ));
        }
        let st_mode = unstable::child(root_ref, values[0]).as_int().unwrap_or(0);
        let st_size = unstable::child(root_ref, values[6])
            .as_int()
            .unwrap_or(0)
            .max(0) as u64;

        let file_type_bits = st_mode & 0o170_000;
        let is_file = file_type_bits == 0o100_000;
        let is_dir = file_type_bits == 0o040_000;

        let norm = normalize_virtual_path(&req_path).into_owned();
        Ok(build_virtual_entry(norm, st_size, is_file, is_dir))
    }

    /// Reads raw bytes from a virtual file strictly through `MountTable`, enforcing
    /// `max_bytes` before and after reading.
    pub fn read_bytes(&mut self, virtual_path: &str, max_bytes: usize) -> Result<Vec<u8>, GuardError> {
        let meta = self.stat(virtual_path)?;
        if meta.is_dir {
            return Err(GuardError::new(
                HostExcType::OSError,
                format!("[Errno 21] Is a directory: '{}'", meta.path),
            ));
        }
        if !meta.is_file {
            return Err(GuardError::new(
                HostExcType::PermissionError,
                format!("path is not a regular file: '{}'", meta.path),
            ));
        }
        if meta.size > max_bytes as u64 {
            return Err(GuardError::new(
                HostExcType::ValueError,
                format!(
                    "file '{}' size ({} bytes) exceeds limit ({max_bytes} bytes)",
                    meta.path, meta.size
                ),
            ));
        }

        let obj = match self
            .table
            .handle_os_call(OsFunctionCall::ReadBytes(MontyPath::new(meta.path.clone())))
        {
            MountCallOutcome::Handled(Ok(obj)) => obj,
            MountCallOutcome::Handled(Err(err)) => return Err(self.map_mount_error(err)),
            MountCallOutcome::NotHandled(_) => {
                return Err(GuardError::new(
                    HostExcType::PermissionError,
                    format!("[Errno 13] Permission denied: '{}'", meta.path),
                ));
            }
        };

        let MontyNode::Bytes(bytes) = unstable::root_node(&obj) else {
            return Err(GuardError::new(
                HostExcType::RuntimeError,
                format!("unexpected non-bytes response for '{}'", meta.path),
            ));
        };
        if bytes.len() > max_bytes {
            return Err(GuardError::new(
                HostExcType::ValueError,
                format!(
                    "file '{}' size ({} bytes) exceeds limit ({max_bytes} bytes)",
                    meta.path,
                    bytes.len()
                ),
            ));
        }
        Ok(bytes.clone())
    }

    /// Lists regular files under `virtual_dir` strictly through `MountTable`,
    /// optionally descending recursively and filtering by lowercase extensions.
    pub fn list_files(
        &mut self,
        virtual_dir: &str,
        recursive: bool,
        exts: Option<&[String]>,
        max_entries: usize,
    ) -> Result<Vec<VirtualFileEntry>, GuardError> {
        let root_meta = self.stat(virtual_dir)?;
        if !root_meta.is_dir {
            return Err(GuardError::new(
                HostExcType::ValueError,
                format!("path is not a directory: '{}'", root_meta.path),
            ));
        }

        let ext_filter: Option<BTreeSet<String>> = exts.map(|list| {
            list.iter()
                .map(|s| s.trim().trim_start_matches('.').to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect()
        });
        let cap = max_entries.clamp(1, MAX_LIST_ENTRIES_HARD_CAP);

        let mut results = Vec::new();
        let mut queue = VecDeque::new();
        let mut dirs_visited = 0usize;
        queue.push_back((root_meta.path, 0usize));

        while let Some((dir_path, depth)) = queue.pop_front() {
            if results.len() >= cap || dirs_visited >= MAX_LIST_DIRS_VISITED {
                break;
            }
            dirs_visited += 1;

            let obj = match self
                .table
                .handle_os_call(OsFunctionCall::Iterdir(MontyPath::new(dir_path.clone())))
            {
                MountCallOutcome::Handled(Ok(obj)) => obj,
                MountCallOutcome::Handled(Err(err)) => {
                    if depth == 0 {
                        return Err(self.map_mount_error(err));
                    }
                    continue;
                }
                MountCallOutcome::NotHandled(_) => {
                    if depth == 0 {
                        return Err(GuardError::new(
                            HostExcType::PermissionError,
                            format!("[Errno 13] Permission denied: '{dir_path}'"),
                        ));
                    }
                    continue;
                }
            };

            let list_ref = obj.as_ref();
            let MontyNode::List(ids) = unstable::node(list_ref) else {
                continue;
            };
            let mut child_paths = Vec::with_capacity(ids.len());
            for &id in ids {
                let child = unstable::child(list_ref, id);
                match unstable::node(child) {
                    MontyNode::Path(p) | MontyNode::String(p) => child_paths.push(p.clone()),
                    _ => {}
                }
            }
            child_paths.sort();

            for child_path in child_paths {
                if results.len() >= cap {
                    break;
                }
                let Ok(entry) = self.stat(&child_path) else {
                    // Broken or escaping symlinks are rejected by cap-std; skip without leaking.
                    continue;
                };
                if entry.is_dir {
                    if recursive && depth < MAX_VIRTUAL_DEPTH {
                        queue.push_back((entry.path, depth + 1));
                    }
                } else if entry.is_file {
                    let keep = match &ext_filter {
                        Some(allowed) => allowed.contains(&entry.ext),
                        None => true,
                    };
                    if keep {
                        results.push(entry);
                    }
                }
            }
        }

        results.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(results)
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
    canonical_root: PathBuf,
    scrub_prefixes: Vec<String>,
    max_file_bytes: usize,
    max_total_bytes: usize,
    max_files: usize,
    total_bytes_written: usize,
    created: Vec<CreatedOutputFile>,
}

impl CreateOnlyOutputDir {
    /// Initializes a Create-Only output guard for an existing user-authorized directory.
    pub fn new(spec: OutputDirSpec) -> Result<Self, GuardError> {
        let meta = fs::metadata(&spec.host_path).map_err(|_| {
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
        let canonical_root = fs::canonicalize(&spec.host_path).map_err(|_| {
            GuardError::new(
                HostExcType::PermissionError,
                "无法规范化输出目录 (/output)",
            )
        })?;

        let mut scrub_set = BTreeSet::new();
        collect_scrub_variants(&spec.host_path, &mut scrub_set);
        collect_scrub_variants(&canonical_root, &mut scrub_set);
        let mut scrub_prefixes: Vec<String> = scrub_set.into_iter().collect();
        scrub_prefixes.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));

        Ok(Self {
            canonical_root,
            scrub_prefixes,
            max_file_bytes: spec.max_file_bytes.max(1),
            max_total_bytes: spec.max_total_bytes.max(1),
            max_files: spec.max_files.max(1),
            total_bytes_written: 0,
            created: Vec::new(),
        })
    }

    #[must_use]
    pub fn created_files(&self) -> &[CreatedOutputFile] {
        &self.created
    }

    #[allow(dead_code)]
    #[must_use]
    pub fn total_bytes_written(&self) -> usize {
        self.total_bytes_written
    }

    /// Validates a relative output path (or `/output/...` virtual path) against all
    /// security rules and checks that no symlink/junction escape or existing file collides.
    ///
    /// Returns the clean normalized relative POSIX path (e.g. `"dept/report.xlsx"`).
    pub fn validate_new_path(&self, rel_path: &str) -> Result<String, GuardError> {
        let segments = parse_and_validate_output_segments(rel_path)?;
        let norm_rel = segments.join("/");
        let vpath = format!("/output/{norm_rel}");

        // Walk existing ancestors to ensure no symlink / Windows junction escape.
        let mut cur = self.canonical_root.clone();
        let (parents, file_name) = segments.split_at(segments.len() - 1);
        for seg in parents {
            cur.push(seg);
            match fs::symlink_metadata(&cur) {
                Ok(meta) => {
                    if is_symlink_or_reparse(&meta) {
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
                    if !canon.starts_with(&self.canonical_root) {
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
                format!("output directory is create-only; existing file cannot be overwritten: '{vpath}'"),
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
        let norm_rel = self.validate_new_path(rel_path)?;
        let vpath = format!("/output/{norm_rel}");

        if self.created.len() >= self.max_files {
            return Err(GuardError::new(
                HostExcType::PermissionError,
                format!("output file count limit exceeded (max {} files)", self.max_files),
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

        let segments: Vec<&str> = norm_rel.split('/').collect();
        let (parents, file_name) = segments.split_at(segments.len() - 1);
        let mut cur = self.canonical_root.clone();

        for seg in parents {
            cur.push(seg);
            match fs::symlink_metadata(&cur) {
                Ok(meta) => {
                    if is_symlink_or_reparse(&meta) || !meta.is_dir() {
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
                    if is_symlink_or_reparse(&meta) || !meta.is_dir() {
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
            if !canon.starts_with(&self.canonical_root) {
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
                format!("output directory is create-only; existing file cannot be overwritten: '{vpath}'"),
            ));
        }

        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)
            .map_err(|err| match err.kind() {
                ErrorKind::AlreadyExists => GuardError::new(
                    HostExcType::FileExistsError,
                    format!("output directory is create-only; existing file cannot be overwritten: '{vpath}'"),
                ),
                ErrorKind::PermissionDenied => GuardError::new(
                    HostExcType::PermissionError,
                    format!("permission denied creating output file: '{vpath}'"),
                ),
                _ => GuardError::new(
                    HostExcType::OSError,
                    scrub_host_paths(
                        &format!("failed to create output file '{vpath}': {err}"),
                        &self.scrub_prefixes,
                    ),
                ),
            })?;

        if let Err(err) = file.write_all(bytes).and_then(|()| file.flush()) {
            drop(file);
            // Only remove the brand-new partial file we just created via create_new(true).
            let _ = fs::remove_file(&target);
            return Err(GuardError::new(
                HostExcType::OSError,
                scrub_host_paths(
                    &format!("failed to write output file '{vpath}': {err}"),
                    &self.scrub_prefixes,
                ),
            ));
        }
        drop(file);

        // Post-write confinement sanity check.
        let canon_target = fs::canonicalize(&target).map_err(|_| {
            GuardError::new(
                HostExcType::PermissionError,
                format!("cannot verify created output file: '{vpath}'"),
            )
        })?;
        if !canon_target.starts_with(&self.canonical_root) {
            return Err(GuardError::new(
                HostExcType::PermissionError,
                format!("created output file escaped authorized directory: '{vpath}'"),
            ));
        }

        self.total_bytes_written = next_total;
        let record = CreatedOutputFile {
            virtual_path: vpath,
            relative_path: norm_rel,
            bytes_written: bytes.len(),
        };
        self.created.push(record.clone());
        Ok(record)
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
    if vpath.contains('\\') || has_windows_drive_prefix(vpath) || vpath.split('/').any(|s| s == "..") {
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
fn is_symlink_or_reparse(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    meta.file_type().is_symlink() || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
}

#[cfg(not(windows))]
fn is_symlink_or_reparse(meta: &fs::Metadata) -> bool {
    meta.file_type().is_symlink()
}

fn build_virtual_entry(
    norm_path: String,
    size: u64,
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
        is_file,
        is_dir,
    }
}

fn collect_scrub_variants(path: &Path, out: &mut BTreeSet<String>) {
    let raw = path.to_string_lossy().to_string();
    if raw.len() >= 3 {
        out.insert(raw.clone());
        out.insert(raw.replace('\\', "/"));
        if let Some(stripped) = raw.strip_prefix(r"\\?\") {
            if stripped.len() >= 3 {
                out.insert(stripped.to_owned());
                out.insert(stripped.replace('\\', "/"));
            }
        }
    }
}

fn scrub_host_paths(msg: &str, prefixes: &[String]) -> String {
    let mut result = msg.to_owned();
    for prefix in prefixes {
        if prefix.is_empty() {
            continue;
        }
        #[cfg(windows)]
        {
            result = replace_ascii_case_insensitive(&result, prefix, "<redacted>");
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
fn replace_ascii_case_insensitive(haystack: &str, needle: &str, replacement: &str) -> String {
    if needle.is_empty() || haystack.len() < needle.len() {
        return haystack.to_owned();
    }
    let hay_lower = haystack.to_lowercase();
    let needle_lower = needle.to_lowercase();
    if !hay_lower.contains(&needle_lower) {
        return haystack.to_owned();
    }
    // Safe fallback when lowercasing changes UTF-8 byte lengths: try exact replace.
    if hay_lower.len() != haystack.len() || needle_lower.len() != needle.len() {
        return haystack.replace(needle, replacement);
    }
    let mut out = String::with_capacity(haystack.len());
    let mut start = 0usize;
    while let Some(rel) = hay_lower[start..].find(&needle_lower) {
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
