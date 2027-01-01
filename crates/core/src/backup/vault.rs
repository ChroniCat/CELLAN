//! Local Incremental Backup Vault (`sheetcore::backup::vault`).
//!
//! Content-addressed, DPAPI+ChaCha20+HMAC-SHA256 encrypted, crash-safe incremental
//! backup storage supporting both OOXML part-level + FastCDC deduplication and
//! byte-exact FastCDC storage for encrypted, signed, and binary workbooks.

pub mod catalog;
pub mod cdc;
pub mod crypto;

#[cfg(test)]
mod tests;

pub use catalog::{
    BackupTrigger, CaptureFileRequest, CaptureOutcome, CaptureWorkbookRequest, DocCatalogEntry,
    DocKey, GcReport, RetentionPolicy, RetentionReport, SheetPreviewData, SnapshotManifest,
    SnapshotMeta, SnapshotPayload, SnapshotPreview, VaultCatalog, VaultStats, VerifyReport,
    ZipEntryMethod, ZipPartRef, CATALOG_VERSION, MANIFEST_VERSION,
};

use crate::xml_scope::UnqualifiedAttrs;
use catalog::{
    read_manifest, save_catalog, scan_object_disk_usage, summarize_doc, try_load_catalog,
    write_manifest_noclobber, write_manifest_replace,
};
use crypto::{open_lock_file, write_file_atomic_replace, VaultKeys};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Seek, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

const STREAM_BUF_SIZE: usize = 256 * 1024;
const CAPTURE_BUFFER_LIMIT: u64 = 16 * 1024 * 1024;
const LARGE_WORKSHEET_BYTES: u64 = 2 * 1024 * 1024;
const LARGE_MEDIA_BYTES: u64 = 16 * 1024 * 1024;
const LARGE_MEDIA_PACKAGE_BYTES: u64 = 16 * 1024 * 1024;
const SMALL_PART_CDC_THRESHOLD: u64 = cdc::AVG_CHUNK_SIZE as u64;
const MEDIA_CHUNK_BYTES: usize = crypto::MAX_CHUNK_RAW_BYTES;
const LARGE_CHUNK_BATCH_MAX_BYTES: usize = 16 * 1024 * 1024;
const MANUAL_PRESAVE_LOCK_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(50);
const DOC_META_INDEX_VERSION: u32 = 1;
const DOC_META_INDEX_FILE: &str = ".meta-index.json";
const DOC_META_INDEX_TMP_PREFIX: &str = ".meta-index.json.tmp-";
const CHUNK_BATCH_SIZE: usize = 24;
const BACKGROUND_CHUNK_WORKERS: usize = 2;
const MANUAL_CHUNK_WORKERS: usize = 8;

#[cfg(test)]
thread_local! {
    static MAX_CHUNK_BATCH_WORKERS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[inline]
pub(crate) fn chunk_worker_cap(trigger: BackupTrigger, low_cpu: bool) -> usize {
    if low_cpu
        || matches!(
            trigger,
            BackupTrigger::TimedIncremental | BackupTrigger::AutoRecover
        )
    {
        BACKGROUND_CHUNK_WORKERS
    } else {
        MANUAL_CHUNK_WORKERS
    }
}

/// Opaque handle to a workbook's local retained package copy in `%TEMP%`.
/// Keeps the underlying `BasePackage` alive via `Arc` so background backup workers
/// can wait for async retain I/O off the UI thread and read from local NVMe instead
/// of re-reading an SMB workbook path over the network.
#[derive(Clone, Debug)]
pub struct LocalPackageSource {
    preserved: std::sync::Arc<crate::model::BasePackage>,
    digest: Option<[u8; 32]>,
}

impl LocalPackageSource {
    /// Construct from an existing local file path and its expected SHA-256 digest.
    pub fn from_borrowed_path(path: PathBuf, digest: [u8; 32]) -> Self {
        Self {
            preserved: crate::model::BasePackage::borrowed(path),
            digest: Some(digest),
        }
    }

    /// Wait (off the UI thread) until any pending async retain write completes and return
    /// the local file path if it exists on disk.
    pub fn ready_path(&self) -> Option<PathBuf> {
        self.preserved.ready_path()
    }

    pub fn ready_digest(&self) -> Option<[u8; 32]> {
        self.digest.or_else(|| self.preserved.wait_digest())
    }

    pub fn digest(&self) -> [u8; 32] {
        self.ready_digest().unwrap_or([0; 32])
    }
}

/// Non-blocking UI-thread lookup of a workbook's local retained temp copy for `saved_path`.
/// Performs zero disk I/O and returns `None` for delegated guest rollback packages or when
/// no distinct local retained copy exists.
pub fn local_package_source_for_path(
    wb: &crate::model::Workbook,
    saved_path: &Path,
) -> Option<LocalPackageSource> {
    let source = wb.package_revision.snapshot(None)?;
    if source.delegated.is_some()
        || wb.path.as_deref() != Some(saved_path)
        || source.path != saved_path
        || source.preserved.path == saved_path
    {
        return None;
    }
    Some(LocalPackageSource {
        preserved: std::sync::Arc::clone(&source.preserved),
        digest: source.try_digest(),
    })
}

#[derive(Clone, Default)]
struct CaptureOptions {
    expected: Option<[u8; 32]>,
    large_autosave: bool,
    large_media_first_package: bool,
    non_blocking_locks: bool,
    lock_timeout: Option<std::time::Duration>,
    low_cpu: bool,
    skip_if_existing_snapshot: bool,
    require_source_digest: Option<[u8; 32]>,
    read_path_override: Option<PathBuf>,
}

fn is_local_source_fallback_err(err: &VaultError) -> bool {
    matches!(err, VaultError::Io(_) | VaultError::Other(_))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct DocMetaIndexEntry {
    file_name: String,
    file_len: u64,
    modified_ns: u128,
    meta: SnapshotMeta,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct DocMetaIndex {
    version: u32,
    entries: Vec<DocMetaIndexEntry>,
}

#[inline]
fn file_stamp(meta: &fs::Metadata) -> (u64, u128) {
    let len = meta.len();
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    (len, mtime_ns)
}

enum PrefixScan {
    Complete {
        version: u32,
        meta_range: Range<usize>,
    },
    NeedMore,
    Fallback,
}

fn skip_json_ws(buf: &[u8], i: &mut usize) {
    while *i < buf.len() && matches!(buf[*i], b' ' | b'\t' | b'\r' | b'\n') {
        *i += 1;
    }
}

fn skip_json_string(buf: &[u8], i: &mut usize) -> Option<Range<usize>> {
    if *i >= buf.len() || buf[*i] != b'"' {
        return None;
    }
    *i += 1;
    let start = *i;
    while *i < buf.len() {
        match buf[*i] {
            b'\\' => {
                if *i + 1 >= buf.len() {
                    return None;
                }
                *i += 2;
            }
            b'"' => {
                let end = *i;
                *i += 1;
                return Some(start..end);
            }
            _ => *i += 1,
        }
    }
    None
}

fn skip_json_value(buf: &[u8], i: &mut usize) -> Option<Range<usize>> {
    skip_json_ws(buf, i);
    if *i >= buf.len() {
        return None;
    }
    let start = *i;
    match buf[*i] {
        b'"' => {
            skip_json_string(buf, i)?;
            Some(start..*i)
        }
        b'{' | b'[' => {
            let mut depth = 0usize;
            while *i < buf.len() {
                match buf[*i] {
                    b'"' => {
                        skip_json_string(buf, i)?;
                    }
                    b'{' | b'[' => {
                        depth += 1;
                        *i += 1;
                    }
                    b'}' | b']' => {
                        depth = depth.saturating_sub(1);
                        *i += 1;
                        if depth == 0 {
                            return Some(start..*i);
                        }
                    }
                    _ => *i += 1,
                }
            }
            None
        }
        _ => {
            while *i < buf.len()
                && !matches!(buf[*i], b' ' | b'\t' | b'\r' | b'\n' | b',' | b'}' | b']')
            {
                *i += 1;
            }
            if *i == buf.len() {
                // Primitive token might be truncated at buffer boundary.
                None
            } else {
                Some(start..*i)
            }
        }
    }
}

fn scan_manifest_meta_prefix(buf: &[u8]) -> PrefixScan {
    let mut i = 0usize;
    skip_json_ws(buf, &mut i);
    if i >= buf.len() {
        return PrefixScan::NeedMore;
    }
    if buf[i] != b'{' {
        return PrefixScan::Fallback;
    }
    i += 1;

    let mut version: Option<u32> = None;
    let mut meta_range: Option<Range<usize>> = None;

    loop {
        skip_json_ws(buf, &mut i);
        if i >= buf.len() {
            return PrefixScan::NeedMore;
        }
        if buf[i] == b'}' {
            return PrefixScan::Fallback;
        }
        let Some(key_range) = skip_json_string(buf, &mut i) else {
            return PrefixScan::NeedMore;
        };
        skip_json_ws(buf, &mut i);
        if i >= buf.len() {
            return PrefixScan::NeedMore;
        }
        if buf[i] != b':' {
            return PrefixScan::Fallback;
        }
        i += 1;

        let key = &buf[key_range];
        if key == b"payload" {
            // Payload appeared before meta/version; fall back to full read.
            return PrefixScan::Fallback;
        }
        let Some(val_range) = skip_json_value(buf, &mut i) else {
            return PrefixScan::NeedMore;
        };
        if key == b"version" {
            let Ok(s) = std::str::from_utf8(&buf[val_range]) else {
                return PrefixScan::Fallback;
            };
            let Ok(v) = s.parse::<u32>() else {
                return PrefixScan::Fallback;
            };
            version = Some(v);
        } else if key == b"meta" {
            if buf[val_range.start] != b'{' {
                return PrefixScan::Fallback;
            }
            meta_range = Some(val_range);
        }

        if let (Some(ver), Some(mr)) = (version, meta_range.clone()) {
            return PrefixScan::Complete {
                version: ver,
                meta_range: mr,
            };
        }

        skip_json_ws(buf, &mut i);
        if i >= buf.len() {
            return PrefixScan::NeedMore;
        }
        if buf[i] == b',' {
            i += 1;
        } else {
            return PrefixScan::Fallback;
        }
    }
}

/// Fast header-only `.snap` metadata reader that skips the large `"payload"` chunk list while
/// remaining 100% compatible with all legacy `.snap` files on disk.
fn read_manifest_meta_fast(path: &Path) -> Result<SnapshotMeta, VaultError> {
    const INIT_READ: usize = 8 * 1024;
    const MAX_PREFIX_READ: usize = 256 * 1024;
    let mut file = File::open(path)?;
    let mut buf = Vec::with_capacity(INIT_READ);
    let mut chunk = [0u8; INIT_READ];
    loop {
        let n = file.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        match scan_manifest_meta_prefix(&buf) {
            PrefixScan::Complete {
                version,
                meta_range,
            } => {
                if version != MANIFEST_VERSION {
                    return read_manifest(path).map(|m| m.meta);
                }
                if let Ok(meta) = serde_json::from_slice::<SnapshotMeta>(&buf[meta_range]) {
                    return Ok(meta);
                }
                return read_manifest(path).map(|m| m.meta);
            }
            PrefixScan::NeedMore => {
                if buf.len() >= MAX_PREFIX_READ {
                    break;
                }
            }
            PrefixScan::Fallback => break,
        }
    }
    read_manifest(path).map(|m| m.meta)
}

trait CaptureReader: Read + Seek {}
impl<T: Read + Seek> CaptureReader for T {}

// Keep the same OS handle across hashing and ingestion, even if the path is
// atomically replaced. Deny concurrent in-place writes on Windows.
fn open_capture_source(path: &Path) -> io::Result<(File, u64)> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.share_mode(1 | 4);
    }
    let file = opts.open(path)?;
    let len = file.metadata()?.len();
    Ok((file, len))
}

/// 只有密码确实不对才让用户重输，其余失败照原样说明。
fn open_error(e: &anyhow::Error) -> VaultError {
    match crate::crypto::OpenDenied::of(e) {
        Some(crate::crypto::OpenDenied::WrongPassword) => VaultError::WrongPassword,
        _ => VaultError::Other(format!("{e:#}")),
    }
}

#[derive(Debug)]
pub enum VaultError {
    KeyUnreadable(String),
    SnapshotNotFound {
        doc_id: String,
        snap_id: String,
    },
    SnapshotPinned {
        doc_id: String,
        snap_id: String,
    },
    CorruptedChunk {
        chunk_id: String,
        detail: String,
    },
    CorruptedSnapshot {
        doc_id: String,
        snap_id: String,
        detail: String,
    },
    NeedsPassword,
    WrongPassword,
    Busy,
    Io(io::Error),
    Other(String),
}

impl fmt::Display for VaultError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::KeyUnreadable(msg) => write!(f, "{msg}"),
            Self::SnapshotNotFound { doc_id, snap_id } => {
                write!(f, "未找到指定备份快照：{doc_id}/{snap_id}")
            }
            Self::SnapshotPinned { doc_id, snap_id } => {
                write!(f, "该快照已收藏保护，请先取消收藏后再删除：{doc_id}/{snap_id}")
            }
            Self::CorruptedChunk { chunk_id, detail } => {
                write!(f, "备份数据块 {chunk_id} 校验失败：{detail}")
            }
            Self::CorruptedSnapshot {
                doc_id,
                snap_id,
                detail,
            } => write!(f, "备份快照 {doc_id}/{snap_id} 已损坏：{detail}"),
            Self::NeedsPassword => write!(f, "此备份快照受密码保护，请输入打开密码"),
            Self::WrongPassword => write!(f, "打开密码不正确"),
            Self::Busy => write!(f, "本地备份库正在维护中，已跳过本次后台快照"),
            Self::Io(e) => write!(f, "本地备份读写失败：{e}"),
            Self::Other(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for VaultError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for VaultError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<anyhow::Error> for VaultError {
    fn from(e: anyhow::Error) -> Self {
        Self::Other(format!("{e:#}"))
    }
}

/// A snapshot whose manifest cannot be understood. Its data references are
/// unknown, so maintenance stops until the user decides what to do with it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnreadableSnapshot {
    pub doc_id: String,
    pub snap_id: String,
    pub modified_unix_ms: u64,
}

/// Keeps a checked snapshot in the vault while a dependent operation runs.
/// On Windows this is a single read-only, non-deletable manifest handle.
/// Neither a document lock nor the vault-wide maintenance lock escapes.
#[derive(Debug)]
#[must_use]
pub struct SnapshotHold {
    _manifest: File,
}

/// RAII handle to a verified materialized backup file inside a private temp directory.
pub struct MaterializedSnapshot {
    _dir: tempfile::TempDir,
    path: PathBuf,
    meta: SnapshotMeta,
}

impl MaterializedSnapshot {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn meta(&self) -> &SnapshotMeta {
        &self.meta
    }
}

/// Normalize a filesystem path consistently with `backup::timeline` (Windows case-insensitive,
/// stripping extended-length `\\?\` / `\\?\UNC\` prefixes).
pub fn normalize_doc_path(path: &Path) -> String {
    doc_path_key(path, true)
}

/// The Windows document binding already carries a concrete spelling. Keep
/// that spelling for saves, queue coalescing and backup lookups without
/// probing a potentially disconnected share from the UI thread.
pub fn saved_doc_path(path: &Path) -> String {
    doc_path_key(path, !cfg!(windows))
}

pub fn saved_doc_id_for_path(path: &Path) -> String {
    doc_id_from_normalized_path(&saved_doc_path(path))
}

fn doc_path_key(path: &Path, compose: bool) -> String {
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let raw = abs.to_string_lossy().replace('\\', "/");
    let slash = if compose {
        crate::path_norm::normalize_nfc(&raw)
    } else {
        std::borrow::Cow::Borrowed(raw.as_str())
    };
    if cfg!(windows) {
        let lower = slash.to_lowercase();
        match lower.strip_prefix("//?/") {
            Some(rest) if rest.starts_with("unc/") => format!("//{}", &rest[4..]),
            Some(rest) => rest.to_owned(),
            None => lower,
        }
    } else {
        slash.into_owned()
    }
}

pub(crate) fn doc_id_from_normalized_path(norm: &str) -> String {
    let mut h = Sha256::new();
    h.update(b"path:");
    h.update(norm.as_bytes());
    crate::audit::hex_encode(&h.finalize())
}

pub fn doc_id_for_path(path: &Path) -> String {
    doc_id_from_normalized_path(&normalize_doc_path(path))
}

pub fn doc_id_for_untitled(untitled_uid: &str) -> String {
    let mut h = Sha256::new();
    h.update(b"untitled:");
    h.update(untitled_uid.as_bytes());
    crate::audit::hex_encode(&h.finalize())
}

/// Fast O(sheets) workbook fingerprint for background idle-skip detection.
/// Combines `coord_epoch`, per-sheet cell/formula/style/coordinate/merge revisions,
/// object counts, and dirty flags without scanning cells.
pub fn workbook_fingerprint(wb: &crate::model::Workbook) -> u64 {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

    #[inline]
    fn mix(h: &mut u64, v: u64) {
        *h ^= v;
        *h = h.wrapping_mul(FNV_PRIME);
    }

    #[inline]
    fn mix_bytes(h: &mut u64, bytes: &[u8]) {
        mix(h, bytes.len() as u64);
        for &b in bytes {
            *h ^= u64::from(b);
            *h = h.wrapping_mul(FNV_PRIME);
        }
    }

    let mut h = FNV_OFFSET;
    mix(&mut h, wb.coord_epoch());
    mix(&mut h, u64::from(wb.dirty));
    mix(&mut h, u64::from(wb.names_dirty));
    mix(&mut h, u64::from(wb.protection_dirty));
    mix(&mut h, u64::from(wb.file_sharing_dirty));
    mix(&mut h, u64::from(wb.calc_manual));
    mix(&mut h, u64::from(wb.calc_pending));
    match &wb.encryption {
        Some(enc) => {
            mix(&mut h, 1);
            // Non-reversible cryptographic digest of `(password, spin)` so password or spin changes
            // always invalidate idle-skip fingerprints without exposing plaintext bytes.
            let mut enc_hash = Sha256::new();
            enc_hash.update(b"cellan-wb-fp-open-pw-v1\0");
            enc_hash.update(enc.spin.to_le_bytes());
            enc_hash.update((enc.password.len() as u64).to_le_bytes());
            enc_hash.update(enc.password.as_bytes());
            let digest = enc_hash.finalize();
            mix(&mut h, u64::from_le_bytes(digest[0..8].try_into().unwrap()));
            mix(&mut h, u64::from_le_bytes(digest[8..16].try_into().unwrap()));
        }
        None => mix(&mut h, 0),
    }
    match &wb.file_sharing {
        Some(fs) => {
            mix(&mut h, 1);
            mix(&mut h, u64::from(fs.read_only_recommended));
            mix_bytes(&mut h, fs.user_name.as_bytes());
            mix_bytes(&mut h, fs.verifier.algorithm.as_bytes());
            mix_bytes(&mut h, fs.verifier.hash.as_bytes());
            mix_bytes(&mut h, fs.verifier.salt.as_bytes());
            mix(&mut h, u64::from(fs.verifier.spin));
            mix(
                &mut h,
                fs.verifier.legacy.map_or(0, |v| (u64::from(v) << 1) | 1),
            );
        }
        None => mix(&mut h, 0),
    }
    match &wb.protection {
        Some(prot) => {
            mix(&mut h, 1);
            mix(
                &mut h,
                u64::from(prot.lock_structure)
                    | (u64::from(prot.lock_windows) << 1)
                    | (u64::from(prot.lock_revision) << 2),
            );
            mix_bytes(&mut h, prot.algorithm.as_bytes());
            mix_bytes(&mut h, prot.hash.as_bytes());
            mix_bytes(&mut h, prot.salt.as_bytes());
            mix(&mut h, u64::from(prot.spin));
            mix(&mut h, prot.legacy.map_or(0, |v| (u64::from(v) << 1) | 1));
            mix_bytes(&mut h, prot.revisions_algorithm.as_bytes());
            mix_bytes(&mut h, prot.revisions_hash.as_bytes());
            mix_bytes(&mut h, prot.revisions_salt.as_bytes());
            mix(&mut h, u64::from(prot.revisions_spin));
            mix(
                &mut h,
                prot.revisions_legacy
                    .map_or(0, |v| (u64::from(v) << 1) | 1),
            );
        }
        None => mix(&mut h, 0),
    }
    mix(&mut h, wb.styles.len() as u64);
    mix(&mut h, wb.names.len() as u64);
    mix(&mut h, wb.pivots.len() as u64);
    mix(&mut h, wb.links.len() as u64);
    mix(&mut h, wb.sources.len() as u64);
    mix(&mut h, wb.cell_image_catalog.len() as u64);
    mix(&mut h, wb.chart_edits.len() as u64);
    mix(&mut h, wb.sheets.len() as u64);

    for sheet in &wb.sheets {
        mix(&mut h, sheet.identity);
        mix_bytes(&mut h, sheet.name.as_bytes());
        mix(&mut h, sheet.cell_revision());
        mix(&mut h, sheet.cells.len() as u64);
        mix(&mut h, sheet.formula_revision());
        mix(&mut h, sheet.display_style_revision());
        mix(&mut h, sheet.styles.len() as u64);
        mix(&mut h, sheet.coordinate_revision());
        mix(&mut h, sheet.merges_revision());
        mix(&mut h, sheet.merges.len() as u64);
        mix(&mut h, sheet.charts.len() as u64);
        mix(&mut h, sheet.pictures.len() as u64);
        mix(&mut h, sheet.textboxes.len() as u64);
        mix(&mut h, sheet.notes.len() as u64);
        mix(&mut h, sheet.threads.len() as u64);
        mix(&mut h, sheet.tables.len() as u64);
        mix(&mut h, sheet.cf.blocks.len() as u64);
        mix(&mut h, sheet.dv.len() as u64);
        mix(&mut h, sheet.rich.len() as u64);
        mix(&mut h, sheet.hyperlinks.len() as u64);
        mix(&mut h, sheet.sparklines.len() as u64);
        mix(&mut h, sheet.scenarios.len() as u64);
        mix(&mut h, sheet.zoom_scale as u64);
        mix(&mut h, u64::from(sheet.hidden) | (u64::from(sheet.very_hidden) << 1));

        let mut dirty_bits = 0u64;
        let flags = [
            sheet.edited,
            sheet.styles_dirty,
            sheet.row_styles_dirty,
            sheet.col_styles_dirty,
            sheet.merges_dirty,
            sheet.cf_dirty,
            sheet.dv_dirty,
            sheet.notes_dirty,
            sheet.threads_dirty,
            sheet.freeze_dirty,
            sheet.layout_dirty,
            sheet.filter_dirty,
            sheet.page_dirty,
            sheet.charts_dirty,
            sheet.pictures_dirty,
            sheet.textboxes_dirty,
            sheet.tables_dirty,
            sheet.protect_dirty,
            sheet.protected_ranges_dirty,
            sheet.rich_dirty,
            sheet.hyperlinks_dirty,
            sheet.sparklines_dirty,
            sheet.tab_color_dirty,
            sheet.scenarios_dirty,
            sheet.ignored_errors_dirty,
            sheet.outline_pr_dirty,
            sheet.foreign_anchors_dirty,
            sheet.hidden_dirty,
            sheet.view_dirty,
        ];
        for (idx, flag) in flags.into_iter().enumerate() {
            if flag {
                dirty_bits |= 1u64 << idx;
            }
        }
        mix(&mut h, dirty_bits);
    }
    h
}

fn now_unix_us() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros())
        .unwrap_or(0)
}

fn now_unix_ms() -> u64 {
    (now_unix_us() / 1_000) as u64
}

fn validate_doc_id(doc_id: &str) -> Result<(), VaultError> {
    if doc_id.len() == 64 && doc_id.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err(VaultError::Other(format!("无效的文档标识：{doc_id}")))
    }
}

fn validate_snap_id(snap_id: &str) -> Result<(), VaultError> {
    if !snap_id.is_empty()
        && snap_id.len() <= 64
        && snap_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        Ok(())
    } else {
        Err(VaultError::Other(format!("无效的快照标识：{snap_id}")))
    }
}

fn validate_chunk_id(chunk_id: &str) -> Result<(), VaultError> {
    if chunk_id.len() == 64 && chunk_id.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err(VaultError::CorruptedChunk {
            chunk_id: chunk_id.to_owned(),
            detail: "数据块标识格式无效".into(),
        })
    }
}

fn is_incompressible_part(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [
        ".png", ".jpg", ".jpeg", ".gif", ".webp", ".bmp", ".emf", ".wmf", ".tif", ".tiff", ".bin",
        ".zip",
    ]
    .iter()
    .any(|ext| lower.ends_with(ext))
}

fn sanitize_ext(raw: &str) -> String {
    let trimmed = raw.trim().trim_start_matches('.').to_ascii_lowercase();
    if !trimmed.is_empty()
        && trimmed.len() <= 10
        && trimmed.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        trimmed
    } else {
        "xlsx".to_owned()
    }
}

fn preferred_workbook_capture_ext(
    wb: &crate::model::Workbook,
    req_ext: Option<&str>,
) -> String {
    // Only preserve native `.xls` container staging when the workbook carries an active BIFF8
    // source container (VBA, drawings, WPS/Office streams, etc.). Plain/untitled workbooks
    // always stage as lossless OOXML `.xlsx`/`.xlsm` so non-OOXML `req.ext` never downgrades
    // an in-memory workbook into 65536x256 BIFF8.
    let allow_xls = wb.biff8_source.is_some();
    let is_supported = |e: &String| {
        matches!(e.as_str(), "xlsx" | "xlsm") || (allow_xls && e == "xls")
    };
    req_ext
        .map(sanitize_ext)
        .filter(is_supported)
        .or_else(|| {
            wb.path
                .clone()
                .or_else(|| wb.base_package.as_ref().and_then(|b| b.ready_path()))
                .and_then(|p| p.extension().and_then(|e| e.to_str()).map(sanitize_ext))
                .filter(is_supported)
        })
        .unwrap_or_else(|| {
            if allow_xls {
                "xls".to_owned()
            } else if wb.has_vba && !crate::xlsx::has_biff8_only_vba(wb) {
                "xlsm".to_owned()
            } else {
                "xlsx".to_owned()
            }
        })
}

/// Strip legacy BIFF8-only container bindings on a cloned `Workbook` when an emergency snapshot
/// (Crash Recovery or Backup Vault fallback) cannot write `.xls` due to modern OOXML-only edits.
/// The user's original `.xls` on disk remains untouched while all unsaved grid/formula/rule edits
/// are preserved in an OOXML `.xlsx` (or `.xlsm` if an OOXML VBA base exists) snapshot.
pub fn prepare_biff8_emergency_ooxml_fallback(
    mut wb: crate::model::Workbook,
) -> (crate::model::Workbook, &'static str, &'static str) {
    let stripped_biff_vba = crate::xlsx::has_biff8_only_vba(&wb);
    let had_unmodeled = wb.has_biff8_unmodeled_objects();
    if stripped_biff_vba {
        wb.has_vba = false;
    }
    wb.biff8_source = None;
    wb.biff8_row_ops.clear();
    wb.biff8_unmodeled_objects.clear();
    wb.biff8_source_file_sharing = None;
    wb.load_incomplete = false;
    let ext = if wb.has_vba { "xlsm" } else { "xlsx" };
    let note = if stripped_biff_vba || had_unmodeled {
        "（含未转换旧版 .xls 宏或原包对象，本次快照已降级为 .xlsx 备份表格数据）"
    } else {
        "（含新版表格特性，本次快照已按 .xlsx 格式保存）"
    };
    (wb, ext, note)
}

fn append_fallback_note(note: &mut String, suffix: &str) {
    if !note.contains(suffix) {
        note.push_str(suffix);
    }
}

fn extract_ooxml_sheet_names<R: Read + io::Seek>(zip: &mut ZipArchive<R>) -> Vec<String> {
    let Ok(entry) = zip.by_name("xl/workbook.xml") else {
        return Vec::new();
    };
    let mut xml = String::new();
    if entry.take(4 * 1024 * 1024).read_to_string(&mut xml).is_err() {
        return Vec::new();
    }
    let Ok(doc) = roxmltree::Document::parse(&xml) else {
        return Vec::new();
    };
    crate::xml_scope::sheet_names(&doc)
}

fn parse_snap_ts_us(snap_id: &str) -> u128 {
    snap_id
        .split_once('-')
        .and_then(|(ts, _)| ts.parse::<u128>().ok())
        .unwrap_or(0)
}

struct HashingReader<R> {
    inner: R,
    hasher: Sha256,
}

impl<R: Read> HashingReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
        }
    }

    fn finish_draining(mut self) -> io::Result<String> {
        let mut sink = [0u8; 8 * 1024];
        loop {
            let n = self.read(&mut sink)?;
            if n == 0 {
                break;
            }
        }
        Ok(crate::audit::hex_encode(&self.hasher.finalize()))
    }
}

impl<R: Read> Read for HashingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.hasher.update(&buf[..n]);
        }
        Ok(n)
    }
}

fn read_exact_or_eof(reader: &mut impl Read, max_len: usize) -> io::Result<Vec<u8>> {
    let mut out = Vec::with_capacity(max_len);
    let mut scratch = [0u8; 64 * 1024];
    while out.len() < max_len {
        let want = (max_len - out.len()).min(scratch.len());
        match reader.read(&mut scratch[..want]) {
            Ok(0) => break,
            Ok(n) => out.extend_from_slice(&scratch[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(out)
}

fn classify_large_package_headers<R: Read + Seek>(
    zip: &mut ZipArchive<R>,
    package_bytes: u64,
    allow_large_worksheet: bool,
    allow_large_media: bool,
) -> bool {
    let mut worksheet_bytes = 0u64;
    let mut media_bytes = 0u64;
    for i in 0..zip.len() {
        let Ok(part) = zip.by_index_raw(i) else {
            return false;
        };
        if !matches!(
            part.compression(),
            CompressionMethod::Stored | CompressionMethod::Deflated
        ) {
            return false;
        }
        let Ok(name) = part.name() else {
            return false;
        };
        if part.is_dir() || name.ends_with('/') {
            continue;
        }
        if name.starts_with("xl/worksheets/") && name.ends_with(".xml") {
            worksheet_bytes = worksheet_bytes.saturating_add(part.size());
        } else if is_incompressible_part(&name) {
            media_bytes = media_bytes.saturating_add(part.size());
        }
    }
    let worksheet_fast = allow_large_worksheet
        && worksheet_bytes >= LARGE_WORKSHEET_BYTES
        && package_bytes <= worksheet_bytes / 2;
    let media_fast = allow_large_media
        && package_bytes >= LARGE_MEDIA_PACKAGE_BYTES
        && ((media_bytes >= LARGE_MEDIA_BYTES && media_bytes >= package_bytes / 2)
            || (worksheet_bytes >= LARGE_WORKSHEET_BYTES && package_bytes <= worksheet_bytes / 2));
    worksheet_fast || media_fast
}

fn verify_zip_all_crcs<R: Read + Seek>(zip: &mut ZipArchive<R>) -> Result<(), VaultError> {
    let mut buf = vec![0u8; STREAM_BUF_SIZE];
    for i in 0..zip.len() {
        let mut part = zip
            .by_index(i)
            .map_err(|e| VaultError::Other(format!("读取 OOXML 部件失败：{e}")))?;
        if part.is_dir() {
            continue;
        }
        let mut crc = flate2::Crc::new();
        let mut total = 0u64;
        loop {
            let n = part.read(&mut buf)?;
            if n == 0 {
                break;
            }
            crc.update(&buf[..n]);
            total = total.saturating_add(n as u64);
            if total > part.size() {
                break;
            }
        }
        if total != part.size() || crc.sum() != part.crc32() {
            let part_name = part.name().map(|n| n.into_owned()).unwrap_or_else(|_| format!("#{i}"));
            return Err(VaultError::Other(format!(
                "OOXML 部件 {part_name} 完整性校验失败，已中止备份",
            )));
        }
    }
    Ok(())
}

// Trade part-level deduplication for a byte-exact first checkpoint when either:
// 1. (`allow_large_worksheet`) chunking the package processes at most half the worksheet bytes, or
// 2. (`allow_large_media`) the package is a >=16 MiB media-heavy (or huge XML) workbook so cold
//    PreSave never decompresses hundreds of PNG/JPEGs synchronously into thousands of tiny chunks.
// Retain full ZIP CRC verification unless the source bytes match the exact SHA-256 digest already
// verified by CELLAN's own load/save pipeline (`skip_full_crc`).
fn validate_large_package<R: Read + Seek>(
    zip: &mut ZipArchive<R>,
    package_bytes: u64,
    allow_large_worksheet: bool,
    allow_large_media: bool,
    skip_full_crc: bool,
) -> Result<bool, VaultError> {
    if !classify_large_package_headers(
        zip,
        package_bytes,
        allow_large_worksheet,
        allow_large_media,
    ) {
        return Ok(false);
    }
    if skip_full_crc {
        return Ok(true);
    }
    verify_zip_all_crcs(zip)?;
    Ok(true)
}

#[derive(Clone, Debug)]
pub struct Vault {
    root: PathBuf,
    keys: VaultKeys,
}

impl Vault {
    /// Open or initialize a local incremental backup vault at `root`.
    /// Applies owner-only directory ACLs and loads/creates the DPAPI-protected `vault.key`.
    pub fn open(root: PathBuf) -> Result<Self, VaultError> {
        let root = crate::backup::timeline::protect_directory_canonical(&root)?;
        for sub in ["objects", "snapshots", "locks"] {
            let dir = root.join(sub);
            if !dir.is_dir() {
                fs::create_dir_all(&dir)?;
            }
        }

        let init_lock = open_lock_file(&root.join("locks").join("gc.lock"))?;
        init_lock.lock_shared()?;
        let key_lock = open_lock_file(&root.join("locks").join("key.lock"))?;
        key_lock.lock()?;
        let keys = VaultKeys::load_or_create(&root)?;
        drop(key_lock);
        drop(init_lock);

        Ok(Self { root, keys })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn gc_lock_shared(&self) -> Result<File, VaultError> {
        let f = open_lock_file(&self.root.join("locks").join("gc.lock"))?;
        f.lock_shared()?;
        Ok(f)
    }

    fn try_gc_lock_shared(&self) -> Result<Option<File>, VaultError> {
        let f = open_lock_file(&self.root.join("locks").join("gc.lock"))?;
        match f.try_lock_shared() {
            Ok(()) => Ok(Some(f)),
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(fs::TryLockError::Error(e)) => Err(VaultError::Io(e)),
        }
    }

    fn acquire_gc_lock_shared(
        &self,
        non_blocking: bool,
        timeout: Option<std::time::Duration>,
    ) -> Result<File, VaultError> {
        if non_blocking {
            return self.try_gc_lock_shared()?.ok_or(VaultError::Busy);
        }
        if let Some(limit) = timeout {
            let deadline = std::time::Instant::now() + limit;
            loop {
                if let Some(lock) = self.try_gc_lock_shared()? {
                    return Ok(lock);
                }
                if std::time::Instant::now() >= deadline {
                    return Err(VaultError::Busy);
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        self.gc_lock_shared()
    }

    fn gc_lock_exclusive(&self) -> Result<File, VaultError> {
        let f = open_lock_file(&self.root.join("locks").join("gc.lock"))?;
        f.lock()?;
        Ok(f)
    }

    fn doc_lock(&self, doc_id: &str) -> Result<File, VaultError> {
        validate_doc_id(doc_id)?;
        let f = open_lock_file(&self.root.join("locks").join(format!("doc-{doc_id}.lock")))?;
        f.lock()?;
        Ok(f)
    }

    fn try_doc_lock(&self, doc_id: &str) -> Result<Option<File>, VaultError> {
        validate_doc_id(doc_id)?;
        let f = open_lock_file(&self.root.join("locks").join(format!("doc-{doc_id}.lock")))?;
        match f.try_lock() {
            Ok(()) => Ok(Some(f)),
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(fs::TryLockError::Error(e)) => Err(VaultError::Io(e)),
        }
    }

    fn acquire_doc_lock(
        &self,
        doc_id: &str,
        non_blocking: bool,
        timeout: Option<std::time::Duration>,
    ) -> Result<File, VaultError> {
        if non_blocking {
            return self.try_doc_lock(doc_id)?.ok_or(VaultError::Busy);
        }
        if let Some(limit) = timeout {
            let deadline = std::time::Instant::now() + limit;
            loop {
                if let Some(lock) = self.try_doc_lock(doc_id)? {
                    return Ok(lock);
                }
                if std::time::Instant::now() >= deadline {
                    return Err(VaultError::Busy);
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        self.doc_lock(doc_id)
    }

    fn catalog_lock(&self) -> Result<File, VaultError> {
        let f = open_lock_file(&self.root.join("locks").join("catalog.lock"))?;
        f.lock()?;
        Ok(f)
    }

    fn object_path(&self, chunk_id: &str) -> Result<PathBuf, VaultError> {
        validate_chunk_id(chunk_id)?;
        Ok(self
            .root
            .join("objects")
            .join(&chunk_id[..2])
            .join(format!("{chunk_id}.chk")))
    }

    fn doc_dir(&self, doc_id: &str) -> Result<PathBuf, VaultError> {
        validate_doc_id(doc_id)?;
        Ok(self.root.join("snapshots").join(doc_id))
    }

    fn snap_path(&self, doc_id: &str, snap_id: &str) -> Result<PathBuf, VaultError> {
        validate_doc_id(doc_id)?;
        validate_snap_id(snap_id)?;
        Ok(self
            .root
            .join("snapshots")
            .join(doc_id)
            .join(format!("{snap_id}.snap")))
    }

    /// Store one raw plaintext chunk in the content-addressed object store.
    /// Returns `(chunk_id, added_disk_bytes, reused_plaintext_bytes)`.
    fn put_chunk(
        &self,
        raw_plaintext: &[u8],
        try_compress: bool,
    ) -> Result<(String, u64, u64), VaultError> {
        let id = self.keys.chunk_id(raw_plaintext);
        let obj_path = self.object_path(&id)?;
        if obj_path.is_file() {
            return Ok((id, 0, raw_plaintext.len() as u64));
        }
        let sealed = self.keys.seal_chunk(raw_plaintext, try_compress)?;
        let bucket_dir = obj_path
            .parent()
            .ok_or_else(|| VaultError::Other("缺少对象分桶目录".into()))?;
        fs::create_dir_all(bucket_dir)?;
        let mut tmp = tempfile::Builder::new()
            .prefix(".chk.tmp-")
            .tempfile_in(bucket_dir)?;
        tmp.write_all(&sealed)?;
        // Avoid per-64KiB FlushFileBuffers storms on large workbooks: chunks are immutable,
        // content-addressed, atomically linked via `persist_noclobber`, AEAD-verified on read,
        // and only become reachable once the committing `.snap` manifest is `sync_all()`ed.
        match tmp.persist_noclobber(&obj_path) {
            Ok(_) => Ok((id, sealed.len() as u64, 0)),
            Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => {
                // Concurrent dedup hit by another writer.
                Ok((id, 0, raw_plaintext.len() as u64))
            }
            Err(e) => Err(VaultError::Io(e.error)),
        }
    }

    /// Store a batch of plaintext chunks in parallel on `formula::pool` (compress + encrypt +
    /// content-addressed atomic write), deduplicating both against existing on-disk chunks and
    /// duplicate chunks within the same batch, bounded by `max_workers_cap`.
    fn put_chunk_batch(
        &self,
        batch: &[(Vec<u8>, bool)],
        max_workers_cap: usize,
    ) -> Result<(Vec<String>, u64, u64, usize), VaultError> {
        if batch.is_empty() {
            return Ok((Vec::new(), 0, 0, 0));
        }
        let cap = max_workers_cap.max(1);
        if batch.len() < 4 || cap <= 1 {
            #[cfg(test)]
            MAX_CHUNK_BATCH_WORKERS.with(|cell| cell.set(cell.get().max(1)));
            let mut ids = Vec::with_capacity(batch.len());
            let mut added_bytes = 0u64;
            let mut reused_bytes = 0u64;
            let mut added_chunks = 0usize;
            for (raw, try_compress) in batch {
                let (id, added, reused) = self.put_chunk(raw, *try_compress)?;
                added_bytes = added_bytes.saturating_add(added);
                reused_bytes = reused_bytes.saturating_add(reused);
                added_chunks += usize::from(added > 0);
                ids.push(id);
            }
            return Ok((ids, added_bytes, reused_bytes, added_chunks));
        }

        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Mutex;

        // Phase A: compute keyed chunk IDs + check on-disk presence in parallel.
        let n = batch.len();
        let workers = crate::formula::pool::max_workers().min(cap).min(n).max(1);
        #[cfg(test)]
        MAX_CHUNK_BATCH_WORKERS.with(|cell| cell.set(cell.get().max(workers)));
        let id_slots: Vec<Mutex<Option<Result<(String, PathBuf, bool), VaultError>>>> =
            (0..n).map(|_| Mutex::new(None)).collect();
        let next_a = AtomicUsize::new(0);
        crate::formula::pool::run_parallel(workers, |_| loop {
            let idx = next_a.fetch_add(1, Ordering::Relaxed);
            if idx >= n {
                break;
            }
            let id = self.keys.chunk_id(&batch[idx].0);
            let res = self.object_path(&id).map(|path| {
                let exists = path.is_file();
                (id, path, exists)
            });
            *id_slots[idx].lock().unwrap() = Some(res);
        });

        let mut ids = Vec::with_capacity(n);
        let mut to_seal: Vec<(usize, String, PathBuf)> = Vec::new();
        let mut seen_new: HashSet<String> = HashSet::new();
        let mut reused_bytes = 0u64;
        for (idx, slot) in id_slots.into_iter().enumerate() {
            let (id, path, exists) = slot.into_inner().unwrap().expect("chunk id missing")?;
            if exists || !seen_new.insert(id.clone()) {
                reused_bytes = reused_bytes.saturating_add(batch[idx].0.len() as u64);
            } else {
                to_seal.push((idx, id.clone(), path));
            }
            ids.push(id);
        }

        if to_seal.is_empty() {
            return Ok((ids, 0, reused_bytes, 0));
        }

        // Phase B: compress, encrypt, authenticate, and persist unique new chunks in parallel.
        let m = to_seal.len();
        let seal_workers = crate::formula::pool::max_workers().min(cap).min(m).max(1);
        #[cfg(test)]
        MAX_CHUNK_BATCH_WORKERS.with(|cell| cell.set(cell.get().max(seal_workers)));
        let seal_slots: Vec<Mutex<Option<Result<(u64, u64), VaultError>>>> =
            (0..m).map(|_| Mutex::new(None)).collect();
        let next_b = AtomicUsize::new(0);
        let to_seal_ref = &to_seal;
        crate::formula::pool::run_parallel(seal_workers, |_| loop {
            let pos = next_b.fetch_add(1, Ordering::Relaxed);
            if pos >= m {
                break;
            }
            let (batch_idx, _, ref obj_path) = to_seal_ref[pos];
            let (ref raw, try_compress) = batch[batch_idx];
            let res = (|| -> Result<(u64, u64), VaultError> {
                let sealed = self.keys.seal_chunk(raw, try_compress)?;
                let bucket_dir = obj_path
                    .parent()
                    .ok_or_else(|| VaultError::Other("缺少对象分桶目录".into()))?;
                fs::create_dir_all(bucket_dir)?;
                let mut tmp = tempfile::Builder::new()
                    .prefix(".chk.tmp-")
                    .tempfile_in(bucket_dir)?;
                tmp.write_all(&sealed)?;
                match tmp.persist_noclobber(obj_path) {
                    Ok(_) => Ok((sealed.len() as u64, 0)),
                    Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => {
                        Ok((0, raw.len() as u64))
                    }
                    Err(e) => Err(VaultError::Io(e.error)),
                }
            })();
            *seal_slots[pos].lock().unwrap() = Some(res);
        });

        let mut added_bytes = 0u64;
        let mut added_chunks = 0usize;
        for slot in seal_slots {
            let (added, reused) = slot.into_inner().unwrap().expect("seal result missing")?;
            added_bytes = added_bytes.saturating_add(added);
            reused_bytes = reused_bytes.saturating_add(reused);
            added_chunks += usize::from(added > 0);
        }
        Ok((ids, added_bytes, reused_bytes, added_chunks))
    }

    fn read_chunk(&self, chunk_id: &str) -> Result<Vec<u8>, VaultError> {
        let obj_path = self.object_path(chunk_id)?;
        let sealed = match fs::read(&obj_path) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(VaultError::CorruptedChunk {
                    chunk_id: chunk_id.to_owned(),
                    detail: "数据块文件丢失".into(),
                });
            }
            Err(e) => return Err(VaultError::Io(e)),
        };
        self.keys.unseal_chunk(chunk_id, &sealed)
    }

    fn meta_index_path(&self, doc_id: &str) -> Result<PathBuf, VaultError> {
        Ok(self.doc_dir(doc_id)?.join(DOC_META_INDEX_FILE))
    }

    fn try_load_doc_meta_index(&self, doc_id: &str) -> Option<DocMetaIndex> {
        let path = self.meta_index_path(doc_id).ok()?;
        let bytes = fs::read(&path).ok()?;
        let idx: DocMetaIndex = serde_json::from_slice(&bytes).ok()?;
        (idx.version == DOC_META_INDEX_VERSION).then_some(idx)
    }

    fn save_doc_meta_index(&self, doc_id: &str, entries: &[DocMetaIndexEntry]) {
        let Ok(doc_dir) = self.doc_dir(doc_id) else {
            return;
        };
        if entries.is_empty() {
            let _ = fs::remove_file(doc_dir.join(DOC_META_INDEX_FILE));
            return;
        }
        let idx = DocMetaIndex {
            version: DOC_META_INDEX_VERSION,
            entries: entries.to_vec(),
        };
        if let Ok(bytes) = serde_json::to_vec(&idx) {
            let _ = write_file_atomic_replace(
                &doc_dir,
                DOC_META_INDEX_TMP_PREFIX,
                &doc_dir.join(DOC_META_INDEX_FILE),
                &bytes,
            );
        }
    }

    fn remove_empty_doc_dir(&self, doc_id: &str) {
        if let Ok(doc_dir) = self.doc_dir(doc_id) {
            let _ = fs::remove_file(doc_dir.join(DOC_META_INDEX_FILE));
            let _ = fs::remove_dir(&doc_dir);
        }
    }

    /// Load lightweight `SnapshotMeta` entries for `doc_id`, newest-first, using the per-doc
    /// `.meta-index.json` sidecar + header-only `.snap` prefix parsing so 50+ `.snap` chunk lists
    /// (~20 MB JSON) are never parsed during captures or listings.
    fn load_doc_meta_entries_unlocked(
        &self,
        doc_id: &str,
        persist_index: bool,
    ) -> Result<Vec<DocMetaIndexEntry>, VaultError> {
        let dir = self.doc_dir(doc_id)?;
        let iter = match fs::read_dir(&dir) {
            Ok(i) => i,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(VaultError::Io(e)),
        };
        let mut cached: HashMap<String, DocMetaIndexEntry> = self
            .try_load_doc_meta_index(doc_id)
            .map(|idx| {
                idx.entries
                    .into_iter()
                    .map(|e| (e.file_name.clone(), e))
                    .collect()
            })
            .unwrap_or_default();
        let had_cache = !cached.is_empty();
        let mut dirty = false;
        let mut out = Vec::new();
        for entry in iter.flatten() {
            let p = entry.path();
            if p.extension().is_some_and(|e| e == "snap")
                && entry.file_type().is_ok_and(|t| t.is_file())
            {
                let file_name = entry.file_name().to_string_lossy().into_owned();
                let (file_len, modified_ns) = entry
                    .metadata()
                    .map(|m| file_stamp(&m))
                    .unwrap_or((0, 0));
                if let Some(hit) = cached.remove(&file_name)
                    && hit.file_len == file_len
                    && hit.modified_ns == modified_ns
                    && modified_ns != 0
                {
                    out.push(hit);
                    continue;
                }
                dirty = true;
                if let Ok(meta) = read_manifest_meta_fast(&p) {
                    out.push(DocMetaIndexEntry {
                        file_name,
                        file_len,
                        modified_ns,
                        meta,
                    });
                }
            }
        }
        if !cached.is_empty() || (!had_cache && !out.is_empty()) {
            dirty = true;
        }
        out.sort_by(|a, b| {
            b.meta
                .created_unix_ms
                .cmp(&a.meta.created_unix_ms)
                .then_with(|| b.meta.snap_id.cmp(&a.meta.snap_id))
        });
        if persist_index && dirty {
            self.save_doc_meta_index(doc_id, &out);
        }
        Ok(out)
    }

    fn upsert_doc_meta_index_entry(
        &self,
        doc_id: &str,
        snap_path: &Path,
        meta: &SnapshotMeta,
    ) -> Result<Vec<SnapshotMeta>, VaultError> {
        let mut entries = self.load_doc_meta_entries_unlocked(doc_id, false)?;
        let file_name = format!("{}.snap", meta.snap_id);
        let (file_len, modified_ns) = fs::metadata(snap_path)
            .map(|m| file_stamp(&m))
            .unwrap_or((0, 0));
        if let Some(existing) = entries.iter_mut().find(|e| e.file_name == file_name) {
            existing.file_len = file_len;
            existing.modified_ns = modified_ns;
            existing.meta = meta.clone();
        } else {
            entries.push(DocMetaIndexEntry {
                file_name,
                file_len,
                modified_ns,
                meta: meta.clone(),
            });
        }
        entries.sort_by(|a, b| {
            b.meta
                .created_unix_ms
                .cmp(&a.meta.created_unix_ms)
                .then_with(|| b.meta.snap_id.cmp(&a.meta.snap_id))
        });
        self.save_doc_meta_index(doc_id, &entries);
        Ok(entries.into_iter().map(|e| e.meta).collect())
    }

    fn load_doc_metas_unlocked(
        &self,
        doc_id: &str,
        persist_index: bool,
    ) -> Result<Vec<SnapshotMeta>, VaultError> {
        Ok(self
            .load_doc_meta_entries_unlocked(doc_id, persist_index)?
            .into_iter()
            .map(|e| e.meta)
            .collect())
    }

    fn load_doc_manifests_unlocked(&self, doc_id: &str) -> Result<Vec<SnapshotManifest>, VaultError> {
        let dir = self.doc_dir(doc_id)?;
        let iter = match fs::read_dir(&dir) {
            Ok(i) => i,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(VaultError::Io(e)),
        };
        let mut out = Vec::new();
        // Used only for rekey. Confirm every source before publishing
        // any renamed manifest, including snapshots held by active restores.
        for entry in iter {
            let p = entry?.path();
            if p.extension().is_some_and(|e| e == "snap") {
                if !crate::atomic_file::preflight_remove(&p)? {
                    return Err(VaultError::Busy);
                }
                let id = p.file_stem().and_then(|name| name.to_str())
                    .ok_or_else(|| VaultError::Other("备份清单名称无效".into()))?;
                out.push(Self::read_owned_manifest(&p, doc_id, id)?);
            }
        }
        out.sort_by(|a, b| {
            b.meta
                .created_unix_ms
                .cmp(&a.meta.created_unix_ms)
                .then_with(|| b.meta.snap_id.cmp(&a.meta.snap_id))
        });
        Ok(out)
    }

    fn allocate_snap_id(&self, doc_id: &str, existing: &[DocMetaIndexEntry]) -> String {
        let newest_ts = existing
            .iter()
            .map(|m| parse_snap_ts_us(&m.meta.snap_id))
            .max()
            .unwrap_or(0);
        let ts_us = now_unix_us().max(newest_ts.saturating_add(1));
        let mut seq = 0u32;
        loop {
            let candidate = format!("{ts_us:020}-{seq:04}");
            let Ok(path) = self.snap_path(doc_id, &candidate) else {
                seq = seq.saturating_add(1);
                continue;
            };
            if !path.exists() {
                return candidate;
            }
            seq = seq.saturating_add(1);
        }
    }

    /// Capture an existing file on disk into the incremental backup vault.
    pub fn capture_file(&self, req: CaptureFileRequest) -> Result<CaptureOutcome, VaultError> {
        self.capture_with_options(req, CaptureOptions::default(), open_capture_source)
    }

    /// Capture an existing file using low-CPU background chunk worker budget.
    pub fn capture_file_low_cpu(&self, req: CaptureFileRequest) -> Result<CaptureOutcome, VaultError> {
        self.capture_with_options(
            req,
            CaptureOptions {
                low_cpu: true,
                ..Default::default()
            },
            open_capture_source,
        )
    }

    /// The original pathname is no longer a source after rename. Accept
    /// only the retained, committed copy for this queued job.
    pub fn capture_retained_post_save(
        &self,
        mut req: CaptureFileRequest,
        source: &LocalPackageSource,
        low_cpu: bool,
    ) -> Result<CaptureOutcome, VaultError> {
        let Some((path, digest)) = source.ready_path().zip(source.ready_digest()) else {
            return Err(VaultError::Other("文件已改名，无法核实原保存版本，请在新路径手动备份".into()));
        };
        req.source_path = path;
        self.capture_with_options(
            req,
            CaptureOptions {
                low_cpu,
                require_source_digest: Some(digest),
                ..Default::default()
            },
            open_capture_source,
        ).map_err(|e| VaultError::Other(format!("原保存副本不可用，请在新路径手动备份。{e}")))
    }

    /// Capture a newly saved workbook (`PostSave`), preferring a verified local retained copy in
    /// `%TEMP%` when available so `cellan-backup` avoids re-reading SMB paths over the network.
    /// Always preserves `req.doc_key` / `req.original_path` and falls back to `req.source_path`.
    pub fn capture_post_save(
        &self,
        req: CaptureFileRequest,
        local_source: Option<&LocalPackageSource>,
        low_cpu: bool,
    ) -> Result<CaptureOutcome, VaultError> {
        if let Some(local) = local_source
            && let Some(local_path) = local.ready_path()
            && let Some(local_digest) = local.ready_digest()
        {
            let mut local_req = req.clone();
            local_req.source_path = local_path;
            let opts = CaptureOptions {
                low_cpu,
                require_source_digest: Some(local_digest),
                ..Default::default()
            };
            if let Ok(outcome) = self.capture_with_options(local_req, opts, open_capture_source) {
                return Ok(outcome);
            }
        }
        self.capture_with_options(
            req,
            CaptureOptions {
                low_cpu,
                ..Default::default()
            },
            open_capture_source,
        )
    }

    /// Capture the approved original before a conditional save. The caller must
    /// still verify this exact digest at replacement time. A hit proves only that
    /// the approved bytes have a backup, not that the path is still unchanged.
    pub fn capture_before_save(
        &self,
        req: CaptureFileRequest,
        expected: Option<[u8; 32]>,
    ) -> Result<CaptureOutcome, VaultError> {
        self.capture_with_options(
            req,
            CaptureOptions {
                expected,
                large_media_first_package: true,
                ..Default::default()
            },
            open_capture_source,
        )
    }

    /// Fast `PreSave` entry point for manual saves:
    /// - Prefers a verified local retained copy (`local_source`) in `%TEMP%` whose digest
    ///   matches `expected` (eliminating SMB re-reads) and transparently falls back to
    ///   `req.source_path` on local open/read/digest mismatch;
    /// - Uses a bounded lock grace window (`MANUAL_PRESAVE_LOCK_TIMEOUT`) so Ctrl+S never
    ///   stalls indefinitely behind background GC or a prior `PostSave`;
    /// - Enables the large-package first checkpoint fast path (2 MiB raw chunks, single pass,
    ///   zero decompression when `expected` matches) for >=16 MiB media/XML workbooks.
    pub fn capture_before_manual_save(
        &self,
        req: CaptureFileRequest,
        expected: Option<[u8; 32]>,
        local_source: Option<&LocalPackageSource>,
    ) -> Result<CaptureOutcome, VaultError> {
        let base_opts = CaptureOptions {
            expected,
            large_media_first_package: true,
            lock_timeout: Some(MANUAL_PRESAVE_LOCK_TIMEOUT),
            ..Default::default()
        };
        if let (Some(exp), Some(local)) = (expected, local_source)
            && let Some(local_path) = local.ready_path()
            && local.ready_digest() == Some(exp)
        {
            let mut local_opts = base_opts.clone();
            local_opts.require_source_digest = Some(exp);
            local_opts.read_path_override = Some(local_path);
            match self.capture_with_options(req.clone(), local_opts, open_capture_source) {
                Ok(outcome) => return Ok(outcome),
                Err(err) if !is_local_source_fallback_err(&err) => return Err(err),
                Err(_) => {}
            }
        }
        self.capture_with_options(req, base_opts, open_capture_source)
    }

    /// Like `capture_before_save`, with a byte-exact first checkpoint for
    /// large, highly compressed worksheets or media-heavy packages, non-blocking
    /// `gc.lock`/`doc.lock` acquisition (returns `Err(VaultError::Busy)` rather than stalling
    /// `cellan-autosave`), and bounded background chunk parallelism.
    pub fn capture_before_large_autosave(
        &self,
        req: CaptureFileRequest,
        expected: Option<[u8; 32]>,
    ) -> Result<CaptureOutcome, VaultError> {
        self.capture_with_options(
            req,
            CaptureOptions {
                expected,
                large_autosave: true,
                large_media_first_package: true,
                non_blocking_locks: true,
                low_cpu: true,
                ..Default::default()
            },
            open_capture_source,
        )
    }

    /// Non-blocking, low-CPU `PreSave` entry point for automatic saves.
    /// When `own_prior_save` is true (the on-disk file's `expected` digest matches a save
    /// already committed by this session) and at least one snapshot already exists for the
    /// document in the vault, returns `Unchanged` without opening or decompressing the
    /// workbook file synchronously on the autosave worker.
    pub fn capture_before_autosave_if_needed(
        &self,
        req: CaptureFileRequest,
        expected: Option<[u8; 32]>,
        large_autosave: bool,
        own_prior_save: bool,
    ) -> Result<CaptureOutcome, VaultError> {
        self.capture_before_autosave_with_source(req, expected, large_autosave, own_prior_save, None)
    }

    /// Like `capture_before_autosave_if_needed`, also preferring a verified local `%TEMP%`
    /// retained copy (`local_source`) when its digest matches `expected`.
    pub fn capture_before_autosave_with_source(
        &self,
        req: CaptureFileRequest,
        expected: Option<[u8; 32]>,
        large_autosave: bool,
        own_prior_save: bool,
        local_source: Option<&LocalPackageSource>,
    ) -> Result<CaptureOutcome, VaultError> {
        let base_opts = CaptureOptions {
            expected,
            large_autosave,
            large_media_first_package: true,
            non_blocking_locks: true,
            lock_timeout: None,
            low_cpu: true,
            skip_if_existing_snapshot: own_prior_save && expected.is_some(),
            require_source_digest: None,
            read_path_override: None,
        };
        if let (Some(exp), Some(local)) = (expected, local_source)
            && let Some(local_path) = local.ready_path()
            && local.ready_digest() == Some(exp)
        {
            let mut local_opts = base_opts.clone();
            local_opts.require_source_digest = Some(exp);
            local_opts.read_path_override = Some(local_path);
            match self.capture_with_options(req.clone(), local_opts, open_capture_source) {
                Ok(outcome) => return Ok(outcome),
                Err(err) if !is_local_source_fallback_err(&err) => return Err(err),
                Err(_) => {}
            }
        }
        self.capture_with_options(req, base_opts, open_capture_source)
    }

    /// Stage an in-memory `Workbook` into a private temporary directory and ingest it.
    pub fn capture_workbook(
        &self,
        wb: &crate::model::Workbook,
        req: CaptureWorkbookRequest,
    ) -> Result<CaptureOutcome, VaultError> {
        if wb.lacks_local_open_password() {
            return Err(VaultError::Other(
                "原协作工作簿设有打开密码，本机不持有原密码，已阻止写入未加密的本地备份快照；请先使用「另存为」为副本设置打开密码".into(),
            ));
        }
        let mut ext = preferred_workbook_capture_ext(wb, req.ext.as_deref());
        let mut note = req.note;

        // `xlsx::save_atomic` advances `wb.package_revision` via interior mutability when
        // `wb.path.is_none()`. Restore it on exit so an untitled workbook never keeps a
        // dangling reference to the deleted temporary staging path.
        struct PackageRevisionGuard<'a> {
            wb: &'a crate::model::Workbook,
            previous: Option<crate::model::PackageSource>,
        }
        impl Drop for PackageRevisionGuard<'_> {
            fn drop(&mut self) {
                self.wb.package_revision.advance(self.previous.take());
            }
        }
        let _rev_guard = wb.path.is_none().then(|| PackageRevisionGuard {
            wb,
            previous: wb.package_revision.snapshot(None),
        });

        let scratch = crate::xlsx::private_workbook_dir()?;
        let is_unsigned_draft = wb.document_signature_source.is_some();
        let sheet_names: Vec<String> = wb.sheets.iter().map(|s| s.name.clone()).collect();
        let mut load_incomplete = wb.load_incomplete;

        let staged = if ext == "xls" && wb.biff8_source.is_some() {
            let candidate = scratch.path().join("backup-stage.xls");
            match crate::xlsx::save_internal_snapshot(&candidate, wb) {
                Ok(()) => candidate,
                Err(_) => {
                    let _ = fs::remove_file(&candidate);
                    let (fallback_wb, fb_ext, fb_note) =
                        prepare_biff8_emergency_ooxml_fallback(wb.clone());
                    ext = fb_ext.to_owned();
                    load_incomplete = false;
                    append_fallback_note(&mut note, fb_note);
                    let fb_path = scratch.path().join(format!("backup-stage.{ext}"));
                    crate::xlsx::save_internal_snapshot(&fb_path, &fallback_wb)?;
                    fb_path
                }
            }
        } else if ext == "xls" || crate::xlsx::has_biff8_only_vba(wb) {
            let (fallback_wb, fb_ext, fb_note) = prepare_biff8_emergency_ooxml_fallback(wb.clone());
            ext = fb_ext.to_owned();
            load_incomplete = false;
            append_fallback_note(&mut note, fb_note);
            let fb_path = scratch.path().join(format!("backup-stage.{ext}"));
            crate::xlsx::save_internal_snapshot(&fb_path, &fallback_wb)?;
            fb_path
        } else {
            let candidate = scratch.path().join(format!("backup-stage.{ext}"));
            crate::xlsx::save_internal_snapshot(&candidate, wb)?;
            candidate
        };

        let file_req = CaptureFileRequest {
            source_path: staged,
            doc_key: req.doc_key,
            title: req.title,
            original_path: req.original_path,
            ext: Some(ext),
            trigger: req.trigger,
            note,
            is_unsigned_draft,
            load_incomplete,
            sheet_names,
        };
        let outcome = self.capture_file(file_req)?;
        drop(scratch);
        Ok(outcome)
    }

    /// Stage an owned `Workbook` snapshot into a private temp directory and ingest it.
    /// When `low_cpu` is true (timed background backups), runs XLSX serialization under
    /// `save_autosave_snapshot_to_target` (single-core compression) and caps chunk workers,
    /// releasing the cloned `Workbook` before chunk ingestion begins.
    pub fn capture_workbook_owned(
        &self,
        wb: crate::model::Workbook,
        req: CaptureWorkbookRequest,
        low_cpu: bool,
    ) -> Result<CaptureOutcome, VaultError> {
        if wb.lacks_local_open_password() {
            return Err(VaultError::Other(
                "原协作工作簿设有打开密码，本机不持有原密码，已阻止写入未加密的本地备份快照；请先使用「另存为」为副本设置打开密码".into(),
            ));
        }
        let mut ext = preferred_workbook_capture_ext(&wb, req.ext.as_deref());
        let mut note = req.note;

        let scratch = crate::xlsx::private_workbook_dir()?;
        let is_unsigned_draft = wb.document_signature_source.is_some();
        let mut load_incomplete = wb.load_incomplete;
        let sheet_names: Vec<String> = wb.sheets.iter().map(|s| s.name.clone()).collect();

        let stage_one_recoverable = |book: crate::model::Workbook,
                                     path: &Path|
         -> std::result::Result<(), (VaultError, crate::model::Workbook)> {
            if low_cpu {
                let target = match crate::xlsx::SaveTarget::for_workbook(&book, path) {
                    Ok(t) => t,
                    Err(e) => return Err((e.into(), book)),
                };
                match crate::xlsx::save_autosave_snapshot_to_target_recoverable(&target, book) {
                    Ok((_receipt, _wb)) => Ok(()),
                    Err((e, wb_back)) => Err((e.into(), wb_back)),
                }
            } else {
                match crate::xlsx::save_internal_snapshot(path, &book) {
                    Ok(()) => {
                        drop(book);
                        Ok(())
                    }
                    Err(e) => Err((e.into(), book)),
                }
            }
        };

        let staged = if ext == "xls" && wb.biff8_source.is_some() {
            let candidate = scratch.path().join("backup-stage.xls");
            match stage_one_recoverable(wb, &candidate) {
                Ok(()) => candidate,
                Err((_, wb_back)) => {
                    let _ = fs::remove_file(&candidate);
                    let (fallback_wb, fb_ext, fb_note) =
                        prepare_biff8_emergency_ooxml_fallback(wb_back);
                    ext = fb_ext.to_owned();
                    load_incomplete = false;
                    append_fallback_note(&mut note, fb_note);
                    let fb_path = scratch.path().join(format!("backup-stage.{ext}"));
                    stage_one_recoverable(fallback_wb, &fb_path).map_err(|(e, _)| e)?;
                    fb_path
                }
            }
        } else if ext == "xls" || crate::xlsx::has_biff8_only_vba(&wb) {
            let (fallback_wb, fb_ext, fb_note) = prepare_biff8_emergency_ooxml_fallback(wb);
            ext = fb_ext.to_owned();
            load_incomplete = false;
            append_fallback_note(&mut note, fb_note);
            let fb_path = scratch.path().join(format!("backup-stage.{ext}"));
            stage_one_recoverable(fallback_wb, &fb_path).map_err(|(e, _)| e)?;
            fb_path
        } else {
            let candidate = scratch.path().join(format!("backup-stage.{ext}"));
            stage_one_recoverable(wb, &candidate).map_err(|(e, _)| e)?;
            candidate
        };

        let file_req = CaptureFileRequest {
            source_path: staged,
            doc_key: req.doc_key,
            title: req.title,
            original_path: req.original_path,
            ext: Some(ext),
            trigger: req.trigger,
            note,
            is_unsigned_draft,
            load_incomplete,
            sheet_names,
        };
        let outcome = self.capture_with_options(
            file_req,
            CaptureOptions {
                low_cpu,
                ..Default::default()
            },
            open_capture_source,
        )?;
        drop(scratch);
        Ok(outcome)
    }

    // Keep the existing object-presence guarantee for incremental deduplication.
    // Missing objects can be recreated from the original. Authenticate objects
    // touched since publication instead of accepting a possibly damaged chunk.
    fn presave_objects_available(&self, latest: &SnapshotManifest) -> Result<bool, VaultError> {
        let path = self.snap_path(&latest.meta.doc_id, &latest.meta.snap_id)?;
        // Pin and note changes rewrite the manifest without recapturing objects.
        let created = UNIX_EPOCH
            .checked_add(std::time::Duration::from_millis(latest.meta.created_unix_ms))
            .unwrap_or(UNIX_EPOCH);
        let published = fs::metadata(path)?.modified()?.min(created);
        let chunks = latest.payload.unique_chunks();
        let mut complete = !chunks.is_empty() || latest.meta.logical_bytes == 0;
        // A recapture will reuse existing objects by ID. Check the remaining
        // objects even after finding a missing one.
        for id in chunks {
            let Ok(path) = self.object_path(&id) else {
                complete = false;
                continue;
            };
            let Ok(meta) = fs::metadata(path) else {
                complete = false;
                continue;
            };
            if !meta.is_file() {
                complete = false;
            } else if meta.len() == 0 || meta.modified()? >= published {
                self.read_chunk(&id)?;
            }
        }
        Ok(complete)
    }

    #[cfg(test)]
    fn capture_with_source<R: Read + Seek>(
        &self,
        req: CaptureFileRequest,
        expected: Option<[u8; 32]>,
        large_autosave: bool,
        open: impl FnOnce(&Path) -> io::Result<(R, u64)>,
    ) -> Result<CaptureOutcome, VaultError> {
        self.capture_with_options(
            req,
            CaptureOptions {
                expected,
                large_autosave,
                large_media_first_package: true,
                non_blocking_locks: large_autosave,
                lock_timeout: None,
                low_cpu: large_autosave,
                skip_if_existing_snapshot: false,
                require_source_digest: None,
                read_path_override: None,
            },
            open,
        )
    }

    fn capture_with_options<R: Read + Seek>(
        &self,
        req: CaptureFileRequest,
        opts: CaptureOptions,
        open: impl FnOnce(&Path) -> io::Result<(R, u64)>,
    ) -> Result<CaptureOutcome, VaultError> {
        let _gc = self.acquire_gc_lock_shared(opts.non_blocking_locks, opts.lock_timeout)?;
        let doc_key = match req.doc_key {
            DocKey::Path(p) => DocKey::Path(saved_doc_path(Path::new(&p))),
            DocKey::Untitled(u) => DocKey::Untitled(u),
        };
        let doc_id = doc_key.doc_id();
        let _doc_lock = self.acquire_doc_lock(&doc_id, opts.non_blocking_locks, opts.lock_timeout)?;

        let mut existing = self.load_doc_meta_entries_unlocked(&doc_id, true)?;
        let latest_meta = existing
            .first()
            .filter(|e| e.meta.doc_id == doc_id && e.meta.doc_key == doc_key)
            .filter(|e| !e.meta.requires_copy_for_path())
            .map(|e| &e.meta);

        // For subsequent automatic saves in a session that already protected this document,
        // avoid re-opening and synchronously decompressing the workbook on `cellan-autosave`
        // when at least one snapshot already exists in the vault.
        if opts.skip_if_existing_snapshot
            && req.trigger == BackupTrigger::PreSave
            && opts.expected.is_some()
            && let Some(m_meta) = latest_meta
        {
            return Ok(CaptureOutcome::Unchanged(m_meta.clone()));
        }

        let open_path = opts
            .read_path_override
            .as_deref()
            .unwrap_or(&req.source_path);
        let (mut source, source_len) = open(open_path)?;
        let mut latest_manifest: Option<SnapshotManifest> = None;
        let mut use_latest = latest_meta.is_some();

        if req.trigger == BackupTrigger::PreSave
            && let Some(expected) = opts.expected
            && let Some(m_meta) = latest_meta
            && m_meta.logical_bytes == source_len
            && m_meta.file_sha256 == crate::audit::hex_encode(&expected)
            && matches!(&doc_key, DocKey::Path(p) if *p == saved_doc_path(&req.source_path))
        {
            let m = read_manifest(&self.snap_path(&doc_id, &m_meta.snap_id)?)?;
            if self.presave_objects_available(&m)? {
                return Ok(CaptureOutcome::Unchanged(m.meta));
            }
            // Also bypass both ordinary duplicate checks and parent reuse so
            // that missing objects are really ingested again.
            use_latest = false;
        }

        let ext = req
            .ext
            .as_deref()
            .or_else(|| req.source_path.extension().and_then(|e| e.to_str()))
            .map(sanitize_ext)
            .unwrap_or_else(|| "xlsx".to_owned());
        let ooxml_ext = matches!(ext.as_str(), "xlsx" | "xlsm" | "xltx" | "xltm");
        let path_matches_doc_key =
            matches!(&doc_key, DocKey::Path(p) if *p == saved_doc_path(&req.source_path));
        let first_package_for_autosave = opts.large_autosave
            && req.trigger == BackupTrigger::PreSave
            && existing.is_empty()
            && ooxml_ext
            && path_matches_doc_key;
        let first_package_for_media = opts.large_media_first_package
            && req.trigger == BackupTrigger::PreSave
            && existing.is_empty()
            && ooxml_ext
            && path_matches_doc_key;
        let first_package = first_package_for_autosave || first_package_for_media;
        let max_chunk_workers = chunk_worker_cap(req.trigger, opts.low_cpu);
        let mut sheet_names = req.sheet_names;

        // Single-pass fast path for large (>16 MiB) cold first-checkpoint OOXML PreSaves
        // with a known expected digest: inspect only the ZIP central directory, then stream
        // the file ONCE into 2 MiB chunks while computing its SHA-256 in the same pass.
        // If actual SHA-256 differs from `expected`, enforce full ZIP CRC checks before publishing.
        let mut single_pass_result: Option<(
            SnapshotPayload,
            String,
            String,
            u64,
            u64,
            u64,
            usize,
        )> = None;
        if first_package
            && source_len > CAPTURE_BUFFER_LIMIT
            && let Some(expected_digest) = opts.expected
        {
            let mut probe = [0u8; 4];
            if source.read_exact(&mut probe).is_ok() && &probe == b"PK\x03\x04" {
                source.rewind()?;
                let eligible = if let Ok(mut zip) =
                    ZipArchive::new(BufReader::with_capacity(64 * 1024, &mut source))
                {
                    let has_wb = zip.index_for_name("xl/workbook.xml").is_some();
                    let signed = crate::document_sign::signed_opc(&mut zip).unwrap_or(false);
                    if has_wb
                        && !signed
                        && classify_large_package_headers(
                            &mut zip,
                            source_len,
                            first_package_for_autosave,
                            first_package_for_media,
                        )
                    {
                        if sheet_names.is_empty() {
                            sheet_names = extract_ooxml_sheet_names(&mut zip);
                        }
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };
                source.rewind()?;
                if eligible {
                    let (payload, actual_sha256, total_read, added_bytes, reused_bytes, added_chunks) =
                        self.ingest_raw_fixed_chunks(
                            &mut source,
                            MEDIA_CHUNK_BYTES,
                            max_chunk_workers,
                        )?;
                    if total_read != source_len {
                        return Err(VaultError::Other(
                            "备份源文件内容在读取期间发生变化，已中止本次快照".into(),
                        ));
                    }
                    if let Some(required) = opts.require_source_digest
                        && actual_sha256 != crate::audit::hex_encode(&required)
                    {
                        return Err(VaultError::Other(
                            "本地暂存副本摘要不匹配，将回退至保存路径重新读取".into(),
                        ));
                    }
                    if actual_sha256 != crate::audit::hex_encode(&expected_digest) {
                        // Source diverged from CELLAN's verified digest: enforce full ZIP CRC check
                        // fail-closed before publishing any snapshot manifest.
                        source.rewind()?;
                        let mut zip = ZipArchive::new(BufReader::with_capacity(
                            64 * 1024,
                            &mut source,
                        ))
                        .map_err(|e| VaultError::Other(format!("读取 OOXML 部件失败：{e}")))?;
                        verify_zip_all_crcs(&mut zip)?;
                    }
                    let content_hash = actual_sha256.clone();
                    single_pass_result = Some((
                        payload,
                        actual_sha256,
                        content_hash,
                        total_read,
                        added_bytes,
                        reused_bytes,
                        added_chunks,
                    ));
                }
            } else {
                source.rewind()?;
            }
        }

        let (
            payload,
            file_sha256,
            content_hash,
            logical_bytes,
            added_bytes,
            reused_bytes,
            added_chunks,
            is_encrypted,
            is_signed,
        ) = if let Some((
            payload,
            file_sha256,
            content_hash,
            logical_bytes,
            added_bytes,
            reused_bytes,
            added_chunks,
        )) = single_pass_result
        {
            (
                payload,
                file_sha256,
                content_hash,
                logical_bytes,
                added_bytes,
                reused_bytes,
                added_chunks,
                false,
                false,
            )
        } else {
            // Pass 1: Compute full-file SHA-256, exact length, and leading magic bytes.
            let mut buffered = None;
            let mut hasher = Sha256::new();
            let mut buf = vec![0u8; STREAM_BUF_SIZE];
            let mut head = [0u8; 8];
            let mut head_len = 0usize;
            let mut logical_bytes = 0u64;
            loop {
                let n = source.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                if head_len < head.len() {
                    let take = (head.len() - head_len).min(n);
                    head[head_len..head_len + take].copy_from_slice(&buf[..take]);
                    head_len += take;
                }
                if logical_bytes == 0
                    && source_len <= CAPTURE_BUFFER_LIMIT
                    && (req.trigger == BackupTrigger::PostSave
                        || (first_package && buf[..n].starts_with(b"PK\x03\x04")))
                {
                    buffered = Some(Vec::with_capacity(source_len as usize));
                }
                hasher.update(&buf[..n]);
                logical_bytes = logical_bytes.saturating_add(n as u64);
                if logical_bytes > source_len {
                    buffered = None;
                } else if let Some(bytes) = &mut buffered {
                    bytes.extend_from_slice(&buf[..n]);
                }
            }
            let file_sha256 = crate::audit::hex_encode(&hasher.finalize());
            if let Some(required) = opts.require_source_digest
                && file_sha256 != crate::audit::hex_encode(&required)
            {
                return Err(VaultError::Other(
                    "本地暂存副本摘要不匹配，将回退至保存路径重新读取".into(),
                ));
            }
            let expected_digest_matches = opts
                .expected
                .is_some_and(|exp| file_sha256 == crate::audit::hex_encode(&exp));

            if req.trigger.skips_identical_content()
                && use_latest
                && let Some(m_meta) = latest_meta
                && m_meta.file_sha256 == file_sha256
            {
                return Ok(CaptureOutcome::Unchanged(m_meta.clone()));
            }

            // Reuse exactly the bytes hashed above for format detection and ingestion.
            // Large workbooks keep streaming through the original handle.
            let mut cursor = buffered.map(io::Cursor::new);
            let mut src_file: &mut dyn CaptureReader = match &mut cursor {
                Some(bytes) => bytes,
                None => &mut source,
            };

            let looks_like_zip = head_len >= 4 && &head[..4] == b"PK\x03\x04";
            let looks_like_cfb = head_len >= 4 && &head[..4] == &[0xD0, 0xCF, 0x11, 0xE0];
            let mut is_encrypted = false;
            let mut is_signed = false;
            if looks_like_cfb {
                src_file.rewind()?;
                if let Ok(mut cf) =
                    cfb::CompoundFile::open(BufReader::with_capacity(64 * 1024, &mut src_file))
                {
                    is_encrypted = crate::crypto::is_cfb_encrypted(&mut cf);
                    if head_len == 8
                        && head == [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1]
                    {
                        is_signed = cf.exists("/_signatures") || cf.exists("/_xmlsignatures");
                    }
                }
            } else if looks_like_zip {
                src_file.rewind()?;
                if let Ok(mut zip) =
                    ZipArchive::new(BufReader::with_capacity(64 * 1024, &mut src_file))
                {
                    is_signed = crate::document_sign::signed_opc(&mut zip).unwrap_or(false);
                }
            }
            // Only parse the single newest `.snap` payload when we actually need `parent_ooxml`.
            if use_latest
                && looks_like_zip
                && ooxml_ext
                && !is_encrypted
                && !is_signed
                && let Some(m_meta) = latest_meta
            {
                latest_manifest = read_manifest(&self.snap_path(&doc_id, &m_meta.snap_id)?).ok();
            }
            let parent_ooxml = latest_manifest.as_ref().and_then(|m| match &m.payload {
                SnapshotPayload::OoxmlParts { entries } => Some(entries.as_slice()),
                SnapshotPayload::RawChunks { .. } => None,
            });

            let (payload, content_hash, added_bytes, reused_bytes, added_chunks) =
                if looks_like_zip && ooxml_ext && !is_encrypted && !is_signed {
                    src_file.rewind()?;
                    match self.ingest_ooxml_parts(
                        &mut src_file,
                        parent_ooxml,
                        &mut sheet_names,
                        first_package.then_some((
                            logical_bytes,
                            file_sha256.as_str(),
                            first_package_for_autosave,
                            first_package_for_media,
                            expected_digest_matches,
                        )),
                        max_chunk_workers,
                    )? {
                        Some(res) => res,
                        None => {
                            src_file.rewind()?;
                            self.ingest_raw_chunks(
                                &mut src_file,
                                !is_encrypted,
                                logical_bytes,
                                &file_sha256,
                                max_chunk_workers,
                            )?
                        }
                    }
                } else {
                    src_file.rewind()?;
                    self.ingest_raw_chunks(
                        &mut src_file,
                        !is_encrypted,
                        logical_bytes,
                        &file_sha256,
                        max_chunk_workers,
                    )?
                };
            (
                payload,
                file_sha256,
                content_hash,
                logical_bytes,
                added_bytes,
                reused_bytes,
                added_chunks,
                is_encrypted,
                is_signed,
            )
        };

        if req.trigger.skips_identical_content()
            && use_latest
            && let Some(m_meta) = latest_meta
            && !m_meta.content_hash.is_empty()
            && m_meta.content_hash == content_hash
        {
            return Ok(CaptureOutcome::Unchanged(m_meta.clone()));
        }

        let snap_id = self.allocate_snap_id(&doc_id, &existing);
        let created_unix_ms = now_unix_ms();
        let path_spelling_recorded = match &doc_key {
            DocKey::Path(key) => req.original_path.as_deref()
                .is_some_and(|p| saved_doc_path(p) == *key),
            DocKey::Untitled(_) => false,
        };
        let original_path = req
            .original_path
            .map(|p| p.to_string_lossy().into_owned())
            .or_else(|| match &doc_key {
                DocKey::Path(p) => Some(p.clone()),
                DocKey::Untitled(_) => None,
            });
        let title = if req.title.trim().is_empty() {
            original_path
                .as_deref()
                .and_then(|p| Path::new(p).file_name())
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "未命名工作簿".to_owned())
        } else {
            req.title
        };

        let meta = SnapshotMeta {
            snap_id: snap_id.clone(),
            doc_id: doc_id.clone(),
            doc_key,
            title,
            original_path,
            path_spelling_recorded,
            ext,
            trigger: req.trigger,
            created_unix_ms,
            pinned: false,
            note: req.note,
            file_sha256,
            content_hash,
            logical_bytes,
            added_bytes,
            reused_bytes,
            is_encrypted,
            is_signed,
            is_unsigned_draft: req.is_unsigned_draft,
            load_incomplete: req.load_incomplete,
            sheet_count: sheet_names.len(),
            sheet_names,
        };

        let manifest = SnapshotManifest {
            version: MANIFEST_VERSION,
            meta: meta.clone(),
            payload,
        };

        let doc_dir = self.doc_dir(&doc_id)?;
        let snap_path = self.snap_path(&doc_id, &snap_id)?;
        write_manifest_noclobber(&doc_dir, &snap_path, &manifest)?;

        // Update per-doc sidecar meta index & catalog directly from in-memory `existing`
        // (eliminating the redundant second full-directory `.snap` parse pass).
        let (new_len, new_mtime_ns) = fs::metadata(&snap_path)
            .map(|m| file_stamp(&m))
            .unwrap_or((0, 0));
        existing.push(DocMetaIndexEntry {
            file_name: format!("{snap_id}.snap"),
            file_len: new_len,
            modified_ns: new_mtime_ns,
            meta: meta.clone(),
        });
        existing.sort_by(|a, b| {
            b.meta
                .created_unix_ms
                .cmp(&a.meta.created_unix_ms)
                .then_with(|| b.meta.snap_id.cmp(&a.meta.snap_id))
        });
        self.save_doc_meta_index(&doc_id, &existing);
        let all_metas: Vec<SnapshotMeta> = existing.into_iter().map(|e| e.meta).collect();

        // Update catalog cache atomically under catalog.lock (incremental object stats, no full objects/ walk).
        self.update_catalog_for_doc_with_metas(
            &doc_id,
            &all_metas,
            Some((added_chunks, added_bytes)),
        )?;

        Ok(CaptureOutcome::Created(meta))
    }

    fn ingest_ooxml_parts(
        &self,
        src_file: &mut impl CaptureReader,
        parent_entries: Option<&[ZipPartRef]>,
        sheet_names: &mut Vec<String>,
        first_package: Option<(u64, &str, bool, bool, bool)>,
        max_chunk_workers: usize,
    ) -> Result<Option<(SnapshotPayload, String, u64, u64, usize)>, VaultError> {
        let Ok(mut zip) = ZipArchive::new(BufReader::with_capacity(64 * 1024, &mut *src_file))
        else {
            return Ok(None);
        };
        if zip.index_for_name("xl/workbook.xml").is_none() {
            return Ok(None);
        }
        if sheet_names.is_empty() {
            *sheet_names = extract_ooxml_sheet_names(&mut zip);
        }
        if let Some((len, hash, allow_ws, allow_media, skip_full_crc)) = first_package
            && validate_large_package(&mut zip, len, allow_ws, allow_media, skip_full_crc)?
        {
            drop(zip);
            src_file.rewind()?;
            if len >= LARGE_MEDIA_PACKAGE_BYTES {
                let (payload, actual_sha, total, added, reused, cnt) =
                    self.ingest_raw_fixed_chunks(src_file, MEDIA_CHUNK_BYTES, max_chunk_workers)?;
                if total != len || actual_sha != hash {
                    return Err(VaultError::Other(
                        "备份源文件内容在读取期间发生变化，已中止本次快照".into(),
                    ));
                }
                return Ok(Some((payload, actual_sha, added, reused, cnt)));
            }
            return self
                .ingest_raw_chunks(src_file, false, len, hash, max_chunk_workers)
                .map(Some);
        }

        let parent_map: HashMap<&str, &ZipPartRef> = parent_entries
            .unwrap_or(&[])
            .iter()
            .map(|e| (e.name.as_str(), e))
            .collect();

        let mut entries: Vec<ZipPartRef> = Vec::with_capacity(zip.len());
        let mut added_bytes = 0u64;
        let mut reused_bytes = 0u64;
        let mut added_chunks = 0usize;
        let mut raw_buf = vec![0u8; 64 * 1024];

        // Bounded cross-entry batch so incompressible media parts (<= 2 MiB chunks) and small
        // parts are hashed, encrypted, and written in parallel across `max_chunk_workers`.
        let mut pending_batch: Vec<(usize, Vec<u8>, bool)> = Vec::with_capacity(CHUNK_BATCH_SIZE);
        let mut pending_bytes: usize = 0;

        struct PendingMediaEntry {
            entry_idx: usize,
            name: String,
            method: ZipEntryMethod,
            crc32: u32,
            uncompressed_size: u64,
            raw_bytes: Vec<u8>,
            parent_candidate: Option<(String, Vec<String>)>,
        }
        let mut pending_media: Vec<PendingMediaEntry> = Vec::with_capacity(CHUNK_BATCH_SIZE);
        let mut pending_media_bytes: usize = 0;

        let flush_pending = |pending: &mut Vec<(usize, Vec<u8>, bool)>,
                             pending_bytes: &mut usize,
                             entries: &mut Vec<ZipPartRef>,
                             added_bytes: &mut u64,
                             reused_bytes: &mut u64,
                             added_chunks: &mut usize|
         -> Result<(), VaultError> {
            if pending.is_empty() {
                return Ok(());
            }
            let batch_input: Vec<(Vec<u8>, bool)> = pending
                .iter_mut()
                .map(|(_, data, compress)| (std::mem::take(data), *compress))
                .collect();
            let (ids, added, reused, cnt) =
                self.put_chunk_batch(&batch_input, max_chunk_workers)?;
            *added_bytes = added_bytes.saturating_add(added);
            *reused_bytes = reused_bytes.saturating_add(reused);
            *added_chunks += cnt;
            for ((entry_idx, _, _), id) in pending.drain(..).zip(ids) {
                entries[entry_idx].chunks.push(id);
            }
            *pending_bytes = 0;
            Ok(())
        };

        let flush_pending_media = |pending: &mut Vec<PendingMediaEntry>,
                                   pending_bytes: &mut usize,
                                   entries: &mut Vec<ZipPartRef>,
                                   added_bytes: &mut u64,
                                   reused_bytes: &mut u64,
                                   added_chunks: &mut usize|
         -> Result<(), VaultError> {
            if pending.is_empty() {
                return Ok(());
            }
            use std::sync::atomic::{AtomicUsize, Ordering};
            use std::sync::Mutex;

            type MediaOut = Result<(String, Vec<String>, u64, u64, usize), VaultError>;
            let items = std::mem::take(pending);
            *pending_bytes = 0;
            let n = items.len();
            let cap = max_chunk_workers.max(1);
            let workers = if n < 2 || cap <= 1 {
                1
            } else {
                crate::formula::pool::max_workers().min(cap).min(n).max(1)
            };
            #[cfg(test)]
            MAX_CHUNK_BATCH_WORKERS.with(|cell| cell.set(cell.get().max(workers)));

            let process_one = |item: &PendingMediaEntry| -> MediaOut {
                let raw_hint = crate::audit::hex_encode(&Sha256::digest(&item.raw_bytes));
                if let Some((ref prev_hint, ref prev_chunks)) = item.parent_candidate
                    && *prev_hint == raw_hint
                    && prev_chunks
                        .iter()
                        .all(|id| self.object_path(id).is_ok_and(|p| p.is_file()))
                {
                    return Ok((
                        raw_hint,
                        prev_chunks.clone(),
                        0,
                        item.uncompressed_size,
                        0,
                    ));
                }
                let plain: std::borrow::Cow<'_, [u8]> = match item.method {
                    ZipEntryMethod::Stored => std::borrow::Cow::Borrowed(&item.raw_bytes),
                    ZipEntryMethod::Deflated => {
                        let mut dec = flate2::read::DeflateDecoder::new(&item.raw_bytes[..])
                            .take(item.uncompressed_size.saturating_add(1));
                        let mut out = Vec::with_capacity(item.uncompressed_size as usize);
                        dec.read_to_end(&mut out)?;
                        std::borrow::Cow::Owned(out)
                    }
                };
                let mut crc = flate2::Crc::new();
                crc.update(&plain);
                if plain.len() as u64 != item.uncompressed_size || crc.sum() != item.crc32 {
                    return Err(VaultError::Other(format!(
                        "OOXML 部件 {} 完整性校验失败，已中止备份",
                        item.name
                    )));
                }
                let (id, added, reused) = self.put_chunk(&plain, false)?;
                Ok((raw_hint, vec![id], added, reused, usize::from(added > 0)))
            };

            let results: Vec<MediaOut> = if workers <= 1 {
                items.iter().map(process_one).collect()
            } else {
                let slots: Vec<Mutex<Option<MediaOut>>> =
                    (0..n).map(|_| Mutex::new(None)).collect();
                let next = AtomicUsize::new(0);
                let items_ref = &items;
                crate::formula::pool::run_parallel(workers, |_| loop {
                    let idx = next.fetch_add(1, Ordering::Relaxed);
                    if idx >= n {
                        break;
                    }
                    let res = process_one(&items_ref[idx]);
                    *slots[idx].lock().unwrap() = Some(res);
                });
                slots
                    .into_iter()
                    .map(|s| s.into_inner().unwrap().expect("media worker slot missing"))
                    .collect()
            };

            for (item, res) in items.into_iter().zip(results) {
                let (raw_hint, chunks, added, reused, cnt) = res?;
                entries[item.entry_idx].raw_hint_sha256 = raw_hint;
                entries[item.entry_idx].chunks = chunks;
                *added_bytes = added_bytes.saturating_add(added);
                *reused_bytes = reused_bytes.saturating_add(reused);
                *added_chunks += cnt;
            }
            Ok(())
        };

        for i in 0..zip.len() {
            let (name, method, crc32, uncompressed_size, compressed_size, is_dir) = {
                let raw = match zip.by_index_raw(i) {
                    Ok(r) => r,
                    Err(_) => return Ok(None),
                };
                let method = match raw.compression() {
                    CompressionMethod::Stored => ZipEntryMethod::Stored,
                    CompressionMethod::Deflated => ZipEntryMethod::Deflated,
                    _ => return Ok(None),
                };
                let Ok(name) = raw.name().map(|n| n.into_owned()) else {
                    return Ok(None);
                };
                let crc32 = raw.crc32();
                let uncompressed_size = raw.size();
                let compressed_size = raw.compressed_size();
                let is_dir = raw.is_dir() || name.ends_with('/');
                (name, method, crc32, uncompressed_size, compressed_size, is_dir)
            };

            if is_dir {
                let mut raw = match zip.by_index_raw(i) {
                    Ok(r) => r,
                    Err(_) => return Ok(None),
                };
                let mut rh = Sha256::new();
                loop {
                    let n = raw.read(&mut raw_buf)?;
                    if n == 0 {
                        break;
                    }
                    rh.update(&raw_buf[..n]);
                }
                let raw_hint_sha256 = crate::audit::hex_encode(&rh.finalize());
                entries.push(ZipPartRef {
                    name,
                    method,
                    crc32,
                    uncompressed_size: 0,
                    raw_hint_sha256,
                    is_dir: true,
                    chunks: Vec::new(),
                });
                continue;
            }

            let incompressible = is_incompressible_part(&name);

            // Fast parallel path for incompressible media parts <= 2 MiB (e.g. PNG/JPEG):
            // read compressed/stored payload sequentially in one pass and offload raw-hint
            // SHA-256, parent reuse, parallel inflate (for Deflated media), CRC32, and
            // encryption/persist onto `max_chunk_workers` in bounded <= 16 MiB batches.
            if incompressible
                && uncompressed_size > 0
                && uncompressed_size <= MEDIA_CHUNK_BYTES as u64
                && compressed_size <= MEDIA_CHUNK_BYTES as u64 + 65536
            {
                let mut raw = match zip.by_index_raw(i) {
                    Ok(r) => r,
                    Err(_) => return Ok(None),
                };
                let mut raw_bytes = Vec::with_capacity(compressed_size as usize);
                raw.read_to_end(&mut raw_bytes)?;
                let parent_candidate = parent_map.get(name.as_str()).and_then(|prev| {
                    (!prev.is_dir
                        && prev.method == method
                        && prev.crc32 == crc32
                        && prev.uncompressed_size == uncompressed_size)
                        .then(|| (prev.raw_hint_sha256.clone(), prev.chunks.clone()))
                });
                let entry_idx = entries.len();
                entries.push(ZipPartRef {
                    name: name.clone(),
                    method,
                    crc32,
                    uncompressed_size,
                    raw_hint_sha256: String::new(),
                    is_dir: false,
                    chunks: Vec::new(),
                });
                pending_media_bytes = pending_media_bytes.saturating_add(raw_bytes.len());
                pending_media.push(PendingMediaEntry {
                    entry_idx,
                    name,
                    method,
                    crc32,
                    uncompressed_size,
                    raw_bytes,
                    parent_candidate,
                });
                if pending_media.len() >= CHUNK_BATCH_SIZE
                    || pending_media_bytes >= LARGE_CHUNK_BATCH_MAX_BYTES
                {
                    flush_pending_media(
                        &mut pending_media,
                        &mut pending_media_bytes,
                        &mut entries,
                        &mut added_bytes,
                        &mut reused_bytes,
                        &mut added_chunks,
                    )?;
                }
                continue;
            }

            // Fast parent-reuse path: only hash raw bytes up front when parent metadata matches
            // AND every referenced chunk file still exists on disk (zero decompression on hit).
            let mut known_raw_hint: Option<String> = None;
            if let Some(prev) = parent_map.get(name.as_str())
                && !prev.is_dir
                && prev.method == method
                && prev.crc32 == crc32
                && prev.uncompressed_size == uncompressed_size
                && prev
                    .chunks
                    .iter()
                    .all(|id| self.object_path(id).is_ok_and(|p| p.is_file()))
            {
                let mut raw = match zip.by_index_raw(i) {
                    Ok(r) => r,
                    Err(_) => return Ok(None),
                };
                let mut rh = Sha256::new();
                loop {
                    let n = raw.read(&mut raw_buf)?;
                    if n == 0 {
                        break;
                    }
                    rh.update(&raw_buf[..n]);
                }
                let raw_hint_sha256 = crate::audit::hex_encode(&rh.finalize());
                if prev.raw_hint_sha256 == raw_hint_sha256 {
                    reused_bytes = reused_bytes.saturating_add(uncompressed_size);
                    entries.push(ZipPartRef {
                        name,
                        method,
                        crc32,
                        uncompressed_size,
                        raw_hint_sha256,
                        is_dir: false,
                        chunks: prev.chunks.clone(),
                    });
                    continue;
                }
                known_raw_hint = Some(raw_hint_sha256);
            }

            let entry_idx = entries.len();
            entries.push(ZipPartRef {
                name: name.clone(),
                method,
                crc32,
                uncompressed_size,
                raw_hint_sha256: String::new(),
                is_dir: false,
                chunks: Vec::new(),
            });

            let try_compress = method != ZipEntryMethod::Stored && !incompressible;
            let mut crc_check = flate2::Crc::new();

            if uncompressed_size == 0 {
                let raw_hint = match known_raw_hint {
                    Some(h) => h,
                    None => {
                        let mut raw = match zip.by_index_raw(i) {
                            Ok(r) => r,
                            Err(_) => return Ok(None),
                        };
                        let mut rh = Sha256::new();
                        loop {
                            let n = raw.read(&mut raw_buf)?;
                            if n == 0 {
                                break;
                            }
                            rh.update(&raw_buf[..n]);
                        }
                        crate::audit::hex_encode(&rh.finalize())
                    }
                };
                entries[entry_idx].raw_hint_sha256 = raw_hint;
            } else if incompressible || uncompressed_size < SMALL_PART_CDC_THRESHOLD {
                // Single-pass read for incompressible media (up to 2 MiB chunks, avoiding 64 KiB
                // FastCDC NTFS file storms) and small parts (< 64 KiB), computing `raw_hint_sha256`
                // and CRC32 in one pass and sealing chunks in parallel batches.
                let mut total = 0u64;
                let raw_hint = match method {
                    ZipEntryMethod::Stored => {
                        let raw = zip
                            .by_index_raw(i)
                            .map_err(|e| VaultError::Other(format!("读取 OOXML 部件 {name} 失败：{e}")))?;
                        let mut hashing = HashingReader::new(raw);
                        loop {
                            let cap = ((uncompressed_size.saturating_add(1).saturating_sub(total))
                                as usize)
                                .clamp(1, MEDIA_CHUNK_BYTES);
                            let chunk = read_exact_or_eof(&mut hashing, cap)?;
                            if chunk.is_empty() {
                                break;
                            }
                            crc_check.update(&chunk);
                            total = total.saturating_add(chunk.len() as u64);
                            if total > uncompressed_size {
                                break;
                            }
                            pending_bytes = pending_bytes.saturating_add(chunk.len());
                            pending_batch.push((entry_idx, chunk, try_compress));
                            if pending_batch.len() >= CHUNK_BATCH_SIZE
                                || pending_bytes >= LARGE_CHUNK_BATCH_MAX_BYTES
                            {
                                flush_pending(
                                    &mut pending_batch,
                                    &mut pending_bytes,
                                    &mut entries,
                                    &mut added_bytes,
                                    &mut reused_bytes,
                                    &mut added_chunks,
                                )?;
                            }
                        }
                        hashing.finish_draining()?
                    }
                    ZipEntryMethod::Deflated => {
                        let raw = zip
                            .by_index_raw(i)
                            .map_err(|e| VaultError::Other(format!("读取 OOXML 部件 {name} 失败：{e}")))?;
                        let mut hashing = HashingReader::new(raw);
                        {
                            let mut dec = flate2::read::DeflateDecoder::new(&mut hashing)
                                .take(uncompressed_size.saturating_add(1));
                            loop {
                                let cap = ((uncompressed_size
                                    .saturating_add(1)
                                    .saturating_sub(total))
                                    as usize)
                                    .clamp(1, MEDIA_CHUNK_BYTES);
                                let chunk = read_exact_or_eof(&mut dec, cap)?;
                                if chunk.is_empty() {
                                    break;
                                }
                                crc_check.update(&chunk);
                                total = total.saturating_add(chunk.len() as u64);
                                if total > uncompressed_size {
                                    break;
                                }
                                pending_bytes = pending_bytes.saturating_add(chunk.len());
                                pending_batch.push((entry_idx, chunk, try_compress));
                                if pending_batch.len() >= CHUNK_BATCH_SIZE
                                    || pending_bytes >= LARGE_CHUNK_BATCH_MAX_BYTES
                                {
                                    flush_pending(
                                        &mut pending_batch,
                                        &mut pending_bytes,
                                        &mut entries,
                                        &mut added_bytes,
                                        &mut reused_bytes,
                                        &mut added_chunks,
                                    )?;
                                }
                            }
                        }
                        let computed = hashing.finish_draining()?;
                        known_raw_hint.unwrap_or(computed)
                    }
                };
                if total != uncompressed_size || crc_check.sum() != crc32 {
                    return Err(VaultError::Other(format!(
                        "OOXML 部件 {name} 完整性校验失败，已中止备份"
                    )));
                }
                entries[entry_idx].raw_hint_sha256 = raw_hint;
            } else {
                // Compressible large parts (e.g. large worksheet XML) keep 64 KiB FastCDC for
                // sub-part incremental dedup, while still using a single-pass HashingReader.
                flush_pending(
                    &mut pending_batch,
                    &mut pending_bytes,
                    &mut entries,
                    &mut added_bytes,
                    &mut reused_bytes,
                    &mut added_chunks,
                )?;
                let mut part_chunks = Vec::new();
                let mut cdc_pending: Vec<(Vec<u8>, bool)> = Vec::with_capacity(CHUNK_BATCH_SIZE);
                let raw = zip
                    .by_index_raw(i)
                    .map_err(|e| VaultError::Other(format!("读取 OOXML 部件 {name} 失败：{e}")))?;
                let mut hashing = HashingReader::new(raw);
                let total = match method {
                    ZipEntryMethod::Stored => cdc::chunk_stream(
                        (&mut hashing).take(uncompressed_size.saturating_add(1)),
                        |chunk| -> Result<(), VaultError> {
                            crc_check.update(chunk);
                            cdc_pending.push((chunk.to_vec(), try_compress));
                            if cdc_pending.len() >= CHUNK_BATCH_SIZE {
                                let (ids, added, reused, cnt) =
                                    self.put_chunk_batch(&cdc_pending, max_chunk_workers)?;
                                added_bytes = added_bytes.saturating_add(added);
                                reused_bytes = reused_bytes.saturating_add(reused);
                                added_chunks += cnt;
                                part_chunks.extend(ids);
                                cdc_pending.clear();
                            }
                            Ok(())
                        },
                    )?,
                    ZipEntryMethod::Deflated => {
                        let dec = flate2::read::DeflateDecoder::new(&mut hashing)
                            .take(uncompressed_size.saturating_add(1));
                        cdc::chunk_stream(dec, |chunk| -> Result<(), VaultError> {
                            crc_check.update(chunk);
                            cdc_pending.push((chunk.to_vec(), try_compress));
                            if cdc_pending.len() >= CHUNK_BATCH_SIZE {
                                let (ids, added, reused, cnt) =
                                    self.put_chunk_batch(&cdc_pending, max_chunk_workers)?;
                                added_bytes = added_bytes.saturating_add(added);
                                reused_bytes = reused_bytes.saturating_add(reused);
                                added_chunks += cnt;
                                part_chunks.extend(ids);
                                cdc_pending.clear();
                            }
                            Ok(())
                        })?
                    }
                };
                if !cdc_pending.is_empty() {
                    let (ids, added, reused, cnt) =
                        self.put_chunk_batch(&cdc_pending, max_chunk_workers)?;
                    added_bytes = added_bytes.saturating_add(added);
                    reused_bytes = reused_bytes.saturating_add(reused);
                    added_chunks += cnt;
                    part_chunks.extend(ids);
                }
                let raw_hint = known_raw_hint.unwrap_or(hashing.finish_draining()?);
                if total != uncompressed_size || crc_check.sum() != crc32 {
                    return Err(VaultError::Other(format!(
                        "OOXML 部件 {name} 流式完整性校验失败，已中止备份"
                    )));
                }
                entries[entry_idx].raw_hint_sha256 = raw_hint;
                entries[entry_idx].chunks = part_chunks;
            }
        }

        flush_pending_media(
            &mut pending_media,
            &mut pending_media_bytes,
            &mut entries,
            &mut added_bytes,
            &mut reused_bytes,
            &mut added_chunks,
        )?;
        flush_pending(
            &mut pending_batch,
            &mut pending_bytes,
            &mut entries,
            &mut added_bytes,
            &mut reused_bytes,
            &mut added_chunks,
        )?;

        // Canonical content hash independent of ZIP entry timestamps.
        let mut sorted: Vec<&ZipPartRef> = entries.iter().collect();
        sorted.sort_by(|a, b| a.name.cmp(&b.name));
        let mut ch = Sha256::new();
        ch.update(b"ooxml-parts-v1:");
        for e in sorted {
            ch.update((e.name.len() as u32).to_le_bytes());
            ch.update(e.name.as_bytes());
            ch.update([u8::from(e.is_dir)]);
            ch.update(e.crc32.to_le_bytes());
            ch.update(e.uncompressed_size.to_le_bytes());
            for id in &e.chunks {
                ch.update(id.as_bytes());
            }
        }
        let content_hash = crate::audit::hex_encode(&ch.finalize());

        Ok(Some((
            SnapshotPayload::OoxmlParts { entries },
            content_hash,
            added_bytes,
            reused_bytes,
            added_chunks,
        )))
    }

    fn ingest_raw_fixed_chunks(
        &self,
        src_file: &mut impl Read,
        chunk_size: usize,
        max_chunk_workers: usize,
    ) -> Result<(SnapshotPayload, String, u64, u64, u64, usize), VaultError> {
        let chunk_cap = chunk_size.clamp(cdc::AVG_CHUNK_SIZE, crypto::MAX_CHUNK_RAW_BYTES);
        let mut reader = BufReader::with_capacity(STREAM_BUF_SIZE, src_file);
        let mut chunks = Vec::new();
        let mut added_bytes = 0u64;
        let mut reused_bytes = 0u64;
        let mut added_chunks = 0usize;
        let mut total = 0u64;
        let mut hash = Sha256::new();
        let mut pending: Vec<(Vec<u8>, bool)> = Vec::new();
        let mut pending_bytes = 0usize;

        loop {
            let chunk = read_exact_or_eof(&mut reader, chunk_cap)?;
            if chunk.is_empty() {
                break;
            }
            hash.update(&chunk);
            total = total.saturating_add(chunk.len() as u64);
            pending_bytes = pending_bytes.saturating_add(chunk.len());
            pending.push((chunk, false));
            if pending.len() >= CHUNK_BATCH_SIZE || pending_bytes >= LARGE_CHUNK_BATCH_MAX_BYTES {
                let (ids, added, reused, cnt) =
                    self.put_chunk_batch(&pending, max_chunk_workers)?;
                added_bytes = added_bytes.saturating_add(added);
                reused_bytes = reused_bytes.saturating_add(reused);
                added_chunks += cnt;
                chunks.extend(ids);
                pending.clear();
                pending_bytes = 0;
            }
        }
        if !pending.is_empty() {
            let (ids, added, reused, cnt) = self.put_chunk_batch(&pending, max_chunk_workers)?;
            added_bytes = added_bytes.saturating_add(added);
            reused_bytes = reused_bytes.saturating_add(reused);
            added_chunks += cnt;
            chunks.extend(ids);
        }

        let sha256 = crate::audit::hex_encode(&hash.finalize());
        Ok((
            SnapshotPayload::RawChunks { chunks },
            sha256,
            total,
            added_bytes,
            reused_bytes,
            added_chunks,
        ))
    }

    fn ingest_raw_chunks(
        &self,
        src_file: &mut impl CaptureReader,
        try_compress: bool,
        expected_bytes: u64,
        expected_sha256: &str,
        max_chunk_workers: usize,
    ) -> Result<(SnapshotPayload, String, u64, u64, usize), VaultError> {
        let reader = BufReader::with_capacity(STREAM_BUF_SIZE, src_file);
        let mut chunks = Vec::new();
        let mut added_bytes = 0u64;
        let mut reused_bytes = 0u64;
        let mut added_chunks = 0usize;
        let mut hash = Sha256::new();
        let mut pending: Vec<(Vec<u8>, bool)> = Vec::with_capacity(CHUNK_BATCH_SIZE);

        let total = cdc::chunk_stream(reader, |chunk| -> Result<(), VaultError> {
            hash.update(chunk);
            pending.push((chunk.to_vec(), try_compress));
            if pending.len() >= CHUNK_BATCH_SIZE {
                let (ids, added, reused, cnt) =
                    self.put_chunk_batch(&pending, max_chunk_workers)?;
                added_bytes = added_bytes.saturating_add(added);
                reused_bytes = reused_bytes.saturating_add(reused);
                added_chunks += cnt;
                chunks.extend(ids);
                pending.clear();
            }
            Ok(())
        })?;
        if !pending.is_empty() {
            let (ids, added, reused, cnt) = self.put_chunk_batch(&pending, max_chunk_workers)?;
            added_bytes = added_bytes.saturating_add(added);
            reused_bytes = reused_bytes.saturating_add(reused);
            added_chunks += cnt;
            chunks.extend(ids);
        }

        let content_hash = crate::audit::hex_encode(&hash.finalize());
        if total != expected_bytes || content_hash != expected_sha256 {
            return Err(VaultError::Other(
                "备份源文件内容在读取期间发生变化，已中止本次快照".into(),
            ));
        }
        Ok((
            SnapshotPayload::RawChunks { chunks },
            content_hash,
            added_bytes,
            reused_bytes,
            added_chunks,
        ))
    }

    fn update_catalog_for_doc(
        &self,
        doc_id: &str,
        added_objects: Option<(usize, u64)>,
    ) -> Result<(), VaultError> {
        let snaps = self.load_doc_metas_unlocked(doc_id, true)?;
        self.update_catalog_for_doc_with_metas(doc_id, &snaps, added_objects)
    }

    fn update_catalog_for_doc_with_metas(
        &self,
        doc_id: &str,
        snaps: &[SnapshotMeta],
        added_objects: Option<(usize, u64)>,
    ) -> Result<(), VaultError> {
        let _cat_lock = self.catalog_lock()?;
        let Some(mut catalog) = try_load_catalog(&self.root) else {
            let rebuilt = self.build_catalog_from_disk_unlocked(false)?;
            save_catalog(&self.root, &rebuilt)?;
            return Ok(());
        };

        let old_doc_pinned = catalog.docs.get(doc_id).map_or(0, |d| d.pinned_count);
        if let Some(summary) = summarize_doc(snaps) {
            catalog.docs.insert(doc_id.to_owned(), summary);
        } else {
            catalog.docs.remove(doc_id);
        }
        let new_doc_pinned = catalog.docs.get(doc_id).map_or(0, |d| d.pinned_count);
        let (object_count, total_stored_bytes) = match added_objects {
            Some((added_cnt, added_sz)) => (
                catalog.stats.object_count.saturating_add(added_cnt),
                catalog.stats.total_stored_bytes.saturating_add(added_sz),
            ),
            None => scan_object_disk_usage(&self.root),
        };
        let mut snapshot_count = 0usize;
        let mut pinned_count = 0usize;
        let mut total_logical_bytes = 0u64;
        for doc in catalog.docs.values() {
            snapshot_count += doc.snapshot_count;
            pinned_count += doc.pinned_count;
            total_logical_bytes = total_logical_bytes.saturating_add(doc.total_logical_bytes);
        }
        let pinned_stored_bytes = if pinned_count == 0 {
            Some(0)
        } else if old_doc_pinned != new_doc_pinned || catalog.stats.pinned_stored_bytes.is_none() {
            Some(self.compute_pinned_stored_bytes_unlocked(&catalog.docs))
        } else {
            catalog.stats.pinned_stored_bytes
        };
        catalog.updated_unix_ms = now_unix_ms();
        catalog.stats = VaultStats {
            doc_count: catalog.docs.len(),
            snapshot_count,
            pinned_count,
            total_logical_bytes,
            total_stored_bytes,
            dedup_saved_bytes: total_logical_bytes.saturating_sub(total_stored_bytes),
            object_count,
            pinned_stored_bytes,
            pinned_exceeds_quota: pinned_count > 0 && catalog.stats.pinned_exceeds_quota,
        };
        save_catalog(&self.root, &catalog)
    }

    fn compute_pinned_stored_bytes_unlocked(
        &self,
        docs: &BTreeMap<String, DocCatalogEntry>,
    ) -> u64 {
        if !docs.values().any(|d| d.pinned_count > 0) {
            return 0;
        }
        let mut pinned_chunks: HashSet<String> = HashSet::new();
        for (doc_id, entry) in docs {
            if entry.pinned_count == 0 {
                continue;
            }
            let Ok(doc_dir) = self.doc_dir(doc_id) else {
                continue;
            };
            let Ok(files) = fs::read_dir(&doc_dir) else {
                continue;
            };
            for f in files.flatten() {
                let p = f.path();
                if !p.extension().is_some_and(|e| e.eq_ignore_ascii_case("snap")) {
                    continue;
                }
                let is_pinned = read_manifest_meta_fast(&p).is_ok_and(|m| m.pinned);
                if !is_pinned {
                    continue;
                }
                if let Ok(manifest) = read_manifest(&p)
                    && manifest.meta.pinned
                {
                    manifest.payload.for_each_chunk(|id| {
                        pinned_chunks.insert(id.to_owned());
                    });
                }
            }
        }
        let mut total = 0u64;
        for chunk_id in pinned_chunks {
            if let Ok(p) = self.object_path(&chunk_id)
                && let Ok(md) = fs::metadata(p)
            {
                total = total.saturating_add(md.len());
            }
        }
        total
    }

    fn build_catalog_from_disk_unlocked(
        &self,
        pinned_exceeds_quota: bool,
    ) -> Result<VaultCatalog, VaultError> {
        let mut docs = BTreeMap::new();
        let snaps_root = self.root.join("snapshots");
        if let Ok(entries) = fs::read_dir(&snaps_root) {
            for entry in entries.flatten() {
                if !entry.file_type().is_ok_and(|t| t.is_dir()) {
                    continue;
                }
                let Some(doc_id) = entry.file_name().to_str().map(str::to_owned) else {
                    continue;
                };
                if validate_doc_id(&doc_id).is_err() {
                    continue;
                }
                let snaps = self.load_doc_metas_unlocked(&doc_id, false)?;
                if let Some(summary) = summarize_doc(&snaps) {
                    docs.insert(doc_id, summary);
                }
            }
        }
        let (object_count, total_stored_bytes) = scan_object_disk_usage(&self.root);
        let mut snapshot_count = 0usize;
        let mut pinned_count = 0usize;
        let mut total_logical_bytes = 0u64;
        for doc in docs.values() {
            snapshot_count += doc.snapshot_count;
            pinned_count += doc.pinned_count;
            total_logical_bytes = total_logical_bytes.saturating_add(doc.total_logical_bytes);
        }
        let pinned_stored_bytes = Some(self.compute_pinned_stored_bytes_unlocked(&docs));
        Ok(VaultCatalog {
            version: CATALOG_VERSION,
            updated_unix_ms: now_unix_ms(),
            docs,
            stats: VaultStats {
                doc_count: 0, // filled below
                snapshot_count,
                pinned_count,
                total_logical_bytes,
                total_stored_bytes,
                dedup_saved_bytes: total_logical_bytes.saturating_sub(total_stored_bytes),
                object_count,
                pinned_stored_bytes,
                pinned_exceeds_quota,
            },
        })
        .map(|mut c| {
            c.stats.doc_count = c.docs.len();
            c
        })
    }

    fn load_or_rebuild_catalog_under_gc(&self) -> Result<VaultCatalog, VaultError> {
        let _cat_lock = self.catalog_lock()?;
        if let Some(catalog) = try_load_catalog(&self.root) {
            return Ok(catalog);
        }
        let rebuilt = self.build_catalog_from_disk_unlocked(false)?;
        save_catalog(&self.root, &rebuilt)?;
        Ok(rebuilt)
    }

    /// Rebuild `catalog.json` from immutable `snapshots/*/*.snap` manifests.
    pub fn rebuild_catalog(&self) -> Result<VaultStats, VaultError> {
        let _gc = self.gc_lock_shared()?;
        let _cat_lock = self.catalog_lock()?;
        let rebuilt = self.build_catalog_from_disk_unlocked(false)?;
        save_catalog(&self.root, &rebuilt)?;
        Ok(rebuilt.stats)
    }

    /// List all backed-up documents sorted by latest backup timestamp descending.
    pub fn list_docs(&self) -> Result<Vec<DocCatalogEntry>, VaultError> {
        let _gc = self.gc_lock_shared()?;
        let catalog = self.load_or_rebuild_catalog_under_gc()?;
        let mut docs: Vec<DocCatalogEntry> = catalog.docs.into_values().collect();
        docs.sort_by(|a, b| {
            b.latest_created_unix_ms
                .cmp(&a.latest_created_unix_ms)
                .then_with(|| a.title.cmp(&b.title))
        });
        Ok(docs)
    }

    /// List all snapshots for `doc_id`, newest first.
    pub fn list_snapshots(&self, doc_id: &str) -> Result<Vec<SnapshotMeta>, VaultError> {
        validate_doc_id(doc_id)?;
        let _gc = self.gc_lock_shared()?;
        self.load_doc_metas_unlocked(doc_id, false)
    }

    /// List the snapshots that block maintenance because their manifest is damaged,
    /// misplaced or written in an unknown format. Files that are merely in use are
    /// left out, since they may be readable again later.
    pub fn list_unreadable(&self, only: Option<&str>) -> Result<Vec<UnreadableSnapshot>, VaultError> {
        let _gc = self.gc_lock_shared()?;
        let mut out = Vec::new();
        for dir in fs::read_dir(self.root.join("snapshots"))?.flatten() {
            let doc_id = dir.file_name().to_string_lossy().into_owned();
            if only.is_some_and(|id| id != doc_id) || validate_doc_id(&doc_id).is_err() {
                continue;
            }
            let Ok(files) = fs::read_dir(dir.path()) else { continue };
            for file in files.flatten() {
                let path = file.path();
                let Some(snap_id) = path.file_stem().and_then(|s| s.to_str()) else { continue };
                if path.extension().is_none_or(|e| e != "snap") || validate_snap_id(snap_id).is_err() {
                    continue;
                }
                if matches!(
                    Self::read_owned_manifest(&path, &doc_id, snap_id),
                    Err(VaultError::CorruptedSnapshot { .. })
                ) {
                    let modified_unix_ms = file.metadata().ok()
                        .and_then(|m| m.modified().ok())
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map_or(0, |d| d.as_millis() as u64);
                    out.push(UnreadableSnapshot { doc_id: doc_id.clone(), snap_id: snap_id.to_owned(), modified_unix_ms });
                }
            }
        }
        out.sort_by(|a, b| b.modified_unix_ms.cmp(&a.modified_unix_ms).then_with(|| a.snap_id.cmp(&b.snap_id)));
        Ok(out)
    }

    /// Fetch metadata for a single snapshot.
    pub fn get_snapshot_meta(
        &self,
        doc_id: &str,
        snap_id: &str,
    ) -> Result<SnapshotMeta, VaultError> {
        let _gc = self.gc_lock_shared()?;
        let path = self.snap_path(doc_id, snap_id)?;
        if !path.is_file() {
            return Err(VaultError::SnapshotNotFound {
                doc_id: doc_id.to_owned(),
                snap_id: snap_id.to_owned(),
            });
        }
        read_manifest_meta_fast(&path)
    }

    /// Return aggregate vault storage & deduplication statistics.
    pub fn stats(&self) -> Result<VaultStats, VaultError> {
        let _gc = self.gc_lock_shared()?;
        let mut catalog = self.load_or_rebuild_catalog_under_gc()?;
        if catalog.stats.pinned_stored_bytes.is_none() {
            let pinned_bytes = self.compute_pinned_stored_bytes_unlocked(&catalog.docs);
            catalog.stats.pinned_stored_bytes = Some(pinned_bytes);
            if let Ok(_cat_lock) = self.catalog_lock() {
                let _ = save_catalog(&self.root, &catalog);
            }
        }
        Ok(catalog.stats)
    }

    /// Toggle pin protection on a snapshot. Pinned snapshots are immune to deletion and GC eviction.
    pub fn set_pinned(
        &self,
        doc_id: &str,
        snap_id: &str,
        pinned: bool,
    ) -> Result<SnapshotMeta, VaultError> {
        validate_doc_id(doc_id)?;
        validate_snap_id(snap_id)?;
        let _gc = self.gc_lock_shared()?;
        let _doc_lock = self.doc_lock(doc_id)?;
        let path = self.snap_path(doc_id, snap_id)?;
        if !path.is_file() {
            return Err(VaultError::SnapshotNotFound {
                doc_id: doc_id.to_owned(),
                snap_id: snap_id.to_owned(),
            });
        }
        let mut manifest = read_manifest(&path)?;
        manifest.meta.pinned = pinned;
        let doc_dir = self.doc_dir(doc_id)?;
        write_manifest_replace(&doc_dir, &path, &manifest)?;
        let snaps = self.upsert_doc_meta_index_entry(doc_id, &path, &manifest.meta)?;
        self.update_catalog_for_doc_with_metas(doc_id, &snaps, Some((0, 0)))?;
        Ok(manifest.meta)
    }

    /// Update the user note/label on a snapshot.
    pub fn set_note(
        &self,
        doc_id: &str,
        snap_id: &str,
        note: String,
    ) -> Result<SnapshotMeta, VaultError> {
        validate_doc_id(doc_id)?;
        validate_snap_id(snap_id)?;
        let _gc = self.gc_lock_shared()?;
        let _doc_lock = self.doc_lock(doc_id)?;
        let path = self.snap_path(doc_id, snap_id)?;
        if !path.is_file() {
            return Err(VaultError::SnapshotNotFound {
                doc_id: doc_id.to_owned(),
                snap_id: snap_id.to_owned(),
            });
        }
        let mut manifest = read_manifest(&path)?;
        manifest.meta.note = note;
        let doc_dir = self.doc_dir(doc_id)?;
        write_manifest_replace(&doc_dir, &path, &manifest)?;
        let snaps = self.upsert_doc_meta_index_entry(doc_id, &path, &manifest.meta)?;
        self.update_catalog_for_doc_with_metas(doc_id, &snaps, Some((0, 0)))?;
        Ok(manifest.meta)
    }

    /// Delete an unpinned snapshot. Refuses pinned snapshots with `VaultError::SnapshotPinned`.
    pub fn delete_snapshot(&self, doc_id: &str, snap_id: &str) -> Result<(), VaultError> {
        validate_doc_id(doc_id)?;
        validate_snap_id(snap_id)?;
        let _gc = self.gc_lock_shared()?;
        let _doc_lock = self.doc_lock(doc_id)?;
        let path = self.snap_path(doc_id, snap_id)?;
        if !path.is_file() {
            return Err(VaultError::SnapshotNotFound {
                doc_id: doc_id.to_owned(),
                snap_id: snap_id.to_owned(),
            });
        }
        // A damaged manifest may be deleted, since its pin can never be cleared.
        // One that is only in use might be pinned, so leave it alone for now.
        match Self::read_owned_manifest(&path, doc_id, snap_id) {
            Ok(manifest) if manifest.meta.pinned => {
                return Err(VaultError::SnapshotPinned {
                    doc_id: doc_id.to_owned(),
                    snap_id: snap_id.to_owned(),
                });
            }
            Ok(_) | Err(VaultError::CorruptedSnapshot { .. }) => {}
            Err(e) => return Err(e),
        }
        fs::remove_file(&path)?;
        let remaining = self.load_doc_meta_entries_unlocked(doc_id, true)?;
        if remaining.is_empty() {
            self.remove_empty_doc_dir(doc_id);
        }
        let snaps: Vec<SnapshotMeta> = remaining.into_iter().map(|e| e.meta).collect();
        self.update_catalog_for_doc_with_metas(doc_id, &snaps, Some((0, 0)))?;
        Ok(())
    }

    /// Migrate/merge snapshots of an untitled workbook into its saved path bucket on first Save As.
    /// Returns `Ok(Some(new_doc_id))` if at least one snapshot was migrated, or `Ok(None)` if none existed.
    pub fn rekey_untitled(
        &self,
        untitled_uid: &str,
        saved_path: &Path,
        new_title: &str,
    ) -> Result<Option<String>, VaultError> {
        let old_doc_id = doc_id_for_untitled(untitled_uid);
        self.rekey_doc_id(&old_doc_id, saved_path, new_title)
    }

    /// Migrate local backup snapshots from a renamed disk path to its new path bucket.
    /// When `old_path` and `new_path` normalize to the same `doc_id` (e.g. case-only rename
    /// on Windows), updates each snapshot's `title` and `original_path` metadata in place.
    pub fn rekey_path(
        &self,
        old_path: &Path,
        new_path: &Path,
        new_title: &str,
    ) -> Result<Option<String>, VaultError> {
        let old_doc_id = saved_doc_id_for_path(old_path);
        self.rekey_doc_id(&old_doc_id, new_path, new_title)
    }

    fn rekey_doc_id(
        &self,
        old_doc_id: &str,
        saved_path: &Path,
        new_title: &str,
    ) -> Result<Option<String>, VaultError> {
        let norm_saved = saved_doc_path(saved_path);
        let new_doc_id = doc_id_from_normalized_path(&norm_saved);
        let saved_display = if cfg!(windows) {
            saved_path.to_string_lossy().into_owned()
        } else {
            crate::path_norm::normalize_nfc_owned(&saved_path.to_string_lossy())
        };
        let saved_ext = saved_path
            .extension()
            .and_then(|e| e.to_str())
            .map(sanitize_ext);

        let _gc = self.gc_lock_shared()?;
        if old_doc_id == new_doc_id {
            let _lock = self.doc_lock(&new_doc_id)?;
            let manifests = self.load_doc_manifests_unlocked(&new_doc_id)?;
            if manifests.is_empty() {
                return Ok(None);
            }
            let doc_dir = self.doc_dir(&new_doc_id)?;
            let mut updated = 0usize;
            for mut manifest in manifests {
                // A previous release sometimes replaced NFD with NFC during rename.
                // Leave ambiguous historical records at their original location.
                if manifest.meta.requires_copy_for_path() {
                    continue;
                }
                manifest.meta.path_spelling_recorded = true;
                let snap_path = self.snap_path(&new_doc_id, &manifest.meta.snap_id)?;
                manifest.meta.original_path = Some(saved_display.clone());
                if !new_title.trim().is_empty() {
                    manifest.meta.title = new_title.to_owned();
                }
                write_manifest_replace(&doc_dir, &snap_path, &manifest)?;
                updated += 1;
            }
            if updated == 0 {
                return Ok(None);
            }
            self.update_catalog_for_doc(&new_doc_id, Some((0, 0)))?;
            return Ok(Some(new_doc_id));
        }

        // Lock the two doc buckets in lexicographical order to guarantee deadlock freedom.
        let (_lock_a, _lock_b) = if old_doc_id < new_doc_id.as_str() {
            (self.doc_lock(old_doc_id)?, self.doc_lock(&new_doc_id)?)
        } else {
            (self.doc_lock(&new_doc_id)?, self.doc_lock(old_doc_id)?)
        };

        let old_manifests = self.load_doc_manifests_unlocked(old_doc_id)?;
        if old_manifests.iter().all(|m| m.meta.requires_copy_for_path()) {
            return Ok(None);
        }

        let new_doc_dir = self.doc_dir(&new_doc_id)?;
        fs::create_dir_all(&new_doc_dir)?;

        let mut migrated = 0usize;
        for mut manifest in old_manifests {
            // A previous release sometimes replaced NFD with NFC during rename.
            // Leave ambiguous historical records at their original location.
            if manifest.meta.requires_copy_for_path() {
                continue;
            }
            manifest.meta.path_spelling_recorded = true;
            let old_snap_path = self.snap_path(old_doc_id, &manifest.meta.snap_id)?;
            let mut target_snap_id = manifest.meta.snap_id.clone();
            let mut target_path = self.snap_path(&new_doc_id, &target_snap_id)?;
            if target_path.exists() {
                let ts = parse_snap_ts_us(&target_snap_id);
                let mut seq = 1u32;
                loop {
                    let cand = format!("{ts:020}-{seq:04}");
                    let p = self.snap_path(&new_doc_id, &cand)?;
                    if !p.exists() {
                        target_snap_id = cand;
                        target_path = p;
                        break;
                    }
                    seq = seq.saturating_add(1);
                }
            }

            manifest.meta.doc_id = new_doc_id.clone();
            manifest.meta.snap_id = target_snap_id;
            manifest.meta.doc_key = DocKey::Path(norm_saved.clone());
            manifest.meta.original_path = Some(saved_display.clone());
            if !new_title.trim().is_empty() {
                manifest.meta.title = new_title.to_owned();
            }
            if let Some(ext) = &saved_ext
                && manifest.meta.ext.is_empty()
            {
                manifest.meta.ext = ext.clone();
            }

            write_manifest_noclobber(&new_doc_dir, &target_path, &manifest)?;
            if let Err(error) = fs::remove_file(&old_snap_path) {
                // This exact target was newly created under both document
                // locks. Never remove a manifest that existed before rekey.
                fs::remove_file(&target_path)?;
                return Err(error.into());
            }
            migrated += 1;
        }

        self.remove_empty_doc_dir(old_doc_id);

        self.update_catalog_for_doc(old_doc_id, Some((0, 0)))?;
        self.update_catalog_for_doc(&new_doc_id, Some((0, 0)))?;
        Ok((migrated > 0).then_some(new_doc_id))
    }

    fn assemble_to_file(
        &self,
        manifest: &SnapshotManifest,
        out_path: &Path,
    ) -> Result<(), VaultError> {
        match &manifest.payload {
            SnapshotPayload::OoxmlParts { entries } => {
                let file = File::create(out_path)?;
                let mut zw = ZipWriter::new(BufWriter::with_capacity(128 * 1024, file));
                for entry in entries {
                    if entry.is_dir {
                        zw.add_directory(
                            entry.name.as_str(),
                            SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
                        )
                        .map_err(|e| VaultError::Other(format!("重建 ZIP 目录项失败：{e}")))?;
                        continue;
                    }
                    let opts = match entry.method {
                        ZipEntryMethod::Stored => SimpleFileOptions::default()
                            .compression_method(CompressionMethod::Stored),
                        ZipEntryMethod::Deflated => SimpleFileOptions::default()
                            .compression_method(CompressionMethod::Deflated)
                            .compression_level(Some(2)),
                    };
                    zw.start_file(entry.name.as_str(), opts)
                        .map_err(|e| VaultError::Other(format!("写入 OOXML 部件失败：{e}")))?;
                    let mut crc = flate2::Crc::new();
                    let mut written = 0u64;
                    for chunk_id in &entry.chunks {
                        let raw = self.read_chunk(chunk_id)?;
                        crc.update(&raw);
                        zw.write_all(&raw)?;
                        written = written.saturating_add(raw.len() as u64);
                    }
                    if written != entry.uncompressed_size || crc.sum() != entry.crc32 {
                        return Err(VaultError::CorruptedSnapshot {
                            doc_id: manifest.meta.doc_id.clone(),
                            snap_id: manifest.meta.snap_id.clone(),
                            detail: format!(
                                "部件 {} 校验失败（期望 size={} crc={:#x}，实际 size={} crc={:#x}）",
                                entry.name,
                                entry.uncompressed_size,
                                entry.crc32,
                                written,
                                crc.sum()
                            ),
                        });
                    }
                }
                let mut writer = zw
                    .finish()
                    .map_err(|e| VaultError::Other(format!("完成 OOXML 打包失败：{e}")))?;
                writer.flush()?;
                writer.get_ref().sync_all()?;
            }
            SnapshotPayload::RawChunks { chunks } => {
                let file = File::create(out_path)?;
                let mut writer = BufWriter::with_capacity(128 * 1024, file);
                let mut hash = Sha256::new();
                let mut written = 0u64;
                for chunk_id in chunks {
                    let raw = self.read_chunk(chunk_id)?;
                    hash.update(&raw);
                    writer.write_all(&raw)?;
                    written = written.saturating_add(raw.len() as u64);
                }
                writer.flush()?;
                writer.get_ref().sync_all()?;
                let actual_sha = crate::audit::hex_encode(&hash.finalize());
                if written != manifest.meta.logical_bytes || actual_sha != manifest.meta.file_sha256 {
                    return Err(VaultError::CorruptedSnapshot {
                        doc_id: manifest.meta.doc_id.clone(),
                        snap_id: manifest.meta.snap_id.clone(),
                        detail: "原始文件摘要或长度校验失败".into(),
                    });
                }
            }
        }
        Ok(())
    }

    /// Confirm the exact snapshot after retention, before promising a recoverable copy.
    /// Only explicit protection operations should pay for full reassembly.
    pub fn hold_verified_snapshot(&self, expected: &SnapshotMeta) -> Result<SnapshotHold, VaultError> {
        let path = self.snap_path(&expected.doc_id, &expected.snap_id)?;
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.share_mode(1); // FILE_SHARE_READ, no replacement during use
        }
        let hold = SnapshotHold { _manifest: options.open(&path)? };
        let rebuilt = self.materialize_to_temp(&expected.doc_id, &expected.snap_id)?;
        let actual = rebuilt.meta();
        if actual.doc_key != expected.doc_key
            || actual.trigger != expected.trigger
            || actual.created_unix_ms != expected.created_unix_ms
            || actual.file_sha256 != expected.file_sha256
            || actual.content_hash != expected.content_hash
            || actual.logical_bytes != expected.logical_bytes
            || actual.ext != expected.ext
        {
            return Err(VaultError::Other("本次备份内容已变化，请重试".into()));
        }
        Ok(hold)
    }

    /// Reconstruct and verify a snapshot into an owner-only private temp directory.
    pub fn materialize_to_temp(
        &self,
        doc_id: &str,
        snap_id: &str,
    ) -> Result<MaterializedSnapshot, VaultError> {
        validate_doc_id(doc_id)?;
        validate_snap_id(snap_id)?;
        let _gc = self.gc_lock_shared()?;
        let snap_path = self.snap_path(doc_id, snap_id)?;
        if !snap_path.is_file() {
            return Err(VaultError::SnapshotNotFound {
                doc_id: doc_id.to_owned(),
                snap_id: snap_id.to_owned(),
            });
        }
        let manifest = Self::read_owned_manifest(&snap_path, doc_id, snap_id)?;
        let dir = crate::xlsx::private_workbook_dir()?;
        let ext = sanitize_ext(&manifest.meta.ext);
        let file_name = format!("snapshot.{ext}");
        let out_path = dir.path().join(file_name);
        self.assemble_to_file(&manifest, &out_path)?;
        Ok(MaterializedSnapshot {
            _dir: dir,
            path: out_path,
            meta: manifest.meta,
        })
    }

    /// Load a snapshot into a compact display-formatted grid preview.
    /// Uses `sheetcore::style::format_cell_display` (never bare `Value::display()`).
    /// For OOXML (`.xlsx`/`.xlsm`), streams only the first `max_rows` rows of each sheet
    /// instead of loading a 300 MB workbook into RAM.
    pub fn preview_snapshot(
        &self,
        doc_id: &str,
        snap_id: &str,
        password: Option<&str>,
        max_rows: usize,
        max_cols: usize,
    ) -> Result<SnapshotPreview, VaultError> {
        let materialized = self.materialize_to_temp(doc_id, snap_id)?;
        let path = materialized.path();

        if let Some(sheets) = preview_ooxml_file(path, password, max_rows, max_cols)? {
            return Ok(SnapshotPreview {
                doc_id: doc_id.to_owned(),
                snap_id: snap_id.to_owned(),
                sheets,
            });
        }

        let book = if crate::crypto::needs_password(path) {
            let Some(pw) = password else {
                return Err(VaultError::NeedsPassword);
            };
            match crate::xlsx::load_with_password(path, pw) {
                Ok(wb) => wb,
                Err(e) => return Err(open_error(&e)),
            }
        } else {
            crate::xlsx::load(path)?
        };

        let row_cap = max_rows.clamp(1, 200) as u32;
        let col_cap = max_cols.clamp(1, 64) as u32;

        let sheets = book
            .sheets
            .iter()
            .map(|sheet| {
                let mut start_row = 1u32;
                let mut headers = Vec::new();
                let mut rows = Vec::new();
                if let Some((r1, c1, r2, c2)) = sheet.used_bounds() {
                    start_row = r1 + 1;
                    let r_end = r2.min(r1.saturating_add(row_cap - 1));
                    let c_end = c2.min(c1.saturating_add(col_cap - 1));
                    headers = (c1..=c_end).map(crate::model::col_label).collect();
                    for r in r1..=r_end {
                        let cells = (c1..=c_end)
                            .map(|c| {
                                crate::style::format_cell_display(
                                    sheet,
                                    &book.styles,
                                    book.date_system,
                                    r,
                                    c,
                                )
                                .chars()
                                .take(120)
                                .collect()
                            })
                            .collect();
                        rows.push(cells);
                    }
                }
                SheetPreviewData {
                    name: sheet.name.clone(),
                    start_row,
                    headers,
                    rows,
                }
            })
            .collect();

        Ok(SnapshotPreview {
            doc_id: doc_id.to_owned(),
            snap_id: snap_id.to_owned(),
            sheets,
        })
    }

    /// Export a verified snapshot to a brand-new destination file via `SaveTarget::new_file`.
    /// Existing files at `dest` are never overwritten.
    pub fn export_snapshot(
        &self,
        doc_id: &str,
        snap_id: &str,
        dest: &Path,
    ) -> Result<(), VaultError> {
        validate_doc_id(doc_id)?;
        validate_snap_id(snap_id)?;
        let _gc = self.gc_lock_shared()?;
        let snap_path = self.snap_path(doc_id, snap_id)?;
        if !snap_path.is_file() {
            return Err(VaultError::SnapshotNotFound {
                doc_id: doc_id.to_owned(),
                snap_id: snap_id.to_owned(),
            });
        }
        let manifest = read_manifest(&snap_path)?;
        let expected_ext = sanitize_ext(&manifest.meta.ext);
        let dest_matches_ext = dest
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case(&expected_ext));
        if !dest_matches_ext {
            let actual_ext = dest
                .extension()
                .and_then(|e| e.to_str())
                .filter(|e| !e.is_empty());
            let detail = match actual_ext {
                Some(actual) => format!(
                    "该快照为原始格式副本（.{expected_ext}），不支持直接另存为 .{actual}，请保留 .{expected_ext} 扩展名"
                ),
                None => format!(
                    "该快照为原始格式副本（.{expected_ext}），请使用 .{expected_ext} 扩展名另存"
                ),
            };
            return Err(VaultError::Other(detail));
        }

        let absolute = std::path::absolute(dest)?;
        let parent_raw = absolute
            .parent()
            .ok_or_else(|| VaultError::Other("缺少导出目标目录".into()))?;
        fs::create_dir_all(parent_raw)?;
        let parent = parent_raw.canonicalize()?;
        let file_name = absolute
            .file_name()
            .ok_or_else(|| VaultError::Other("缺少导出文件名".into()))?;
        let final_dest = parent.join(file_name);

        let target = crate::xlsx::SaveTarget::new_file(&final_dest)?;
        let tmp = tempfile::Builder::new()
            .prefix(".cellan-backup-export-")
            .tempfile_in(&parent)?;
        let tmp_path = tmp.into_temp_path();
        self.assemble_to_file(&manifest, &tmp_path)?;
        target.commit_export(&tmp_path)?;
        Ok(())
    }

    /// Verify every chunk of a snapshot (existence, HMAC, decrypt, inflate, chunk ID).
    pub fn verify_snapshot(
        &self,
        doc_id: &str,
        snap_id: &str,
    ) -> Result<VerifyReport, VaultError> {
        validate_doc_id(doc_id)?;
        validate_snap_id(snap_id)?;
        let _gc = self.gc_lock_shared()?;
        let snap_path = self.snap_path(doc_id, snap_id)?;
        if !snap_path.is_file() {
            return Err(VaultError::SnapshotNotFound {
                doc_id: doc_id.to_owned(),
                snap_id: snap_id.to_owned(),
            });
        }
        let manifest = match read_manifest(&snap_path) {
            Ok(m) => m,
            Err(e) => {
                return Ok(VerifyReport {
                    doc_id: doc_id.to_owned(),
                    snap_id: snap_id.to_owned(),
                    ok: false,
                    checked_chunks: 0,
                    missing_chunks: Vec::new(),
                    corrupted_chunks: Vec::new(),
                    detail: Some(e.to_string()),
                });
            }
        };

        let mut seen = HashSet::new();
        let mut missing_chunks = Vec::new();
        let mut corrupted_chunks = Vec::new();
        let mut first_detail = None;

        manifest.payload.for_each_chunk(|id| {
            if !seen.insert(id.to_owned()) {
                return;
            }
            match self.object_path(id) {
                Ok(p) if !p.is_file() => {
                    missing_chunks.push(id.to_owned());
                }
                Ok(_) => {
                    if let Err(e) = self.read_chunk(id) {
                        if first_detail.is_none() {
                            first_detail = Some(e.to_string());
                        }
                        corrupted_chunks.push(id.to_owned());
                    }
                }
                Err(e) => {
                    if first_detail.is_none() {
                        first_detail = Some(e.to_string());
                    }
                    corrupted_chunks.push(id.to_owned());
                }
            }
        });

        let ok = missing_chunks.is_empty() && corrupted_chunks.is_empty();
        if !ok && first_detail.is_none() && !missing_chunks.is_empty() {
            first_detail = Some(format!("缺少 {} 个备份数据块", missing_chunks.len()));
        }

        Ok(VerifyReport {
            doc_id: doc_id.to_owned(),
            snap_id: snap_id.to_owned(),
            ok,
            checked_chunks: seen.len(),
            missing_chunks,
            corrupted_chunks,
            detail: first_detail,
        })
    }

    fn read_owned_manifest(
        path: &Path,
        doc_id: &str,
        snap_id: &str,
    ) -> Result<SnapshotManifest, VaultError> {
        validate_doc_id(doc_id)?;
        validate_snap_id(snap_id)?;
        let manifest = read_manifest(path)?;
        let meta = &manifest.meta;
        if meta.doc_id != doc_id || meta.snap_id != snap_id || meta.doc_key.doc_id() != doc_id {
            return Err(VaultError::CorruptedSnapshot {
                doc_id: doc_id.into(),
                snap_id: snap_id.into(),
                detail: "清单归属与快照位置不符".into(),
            });
        }
        let mut invalid_chunk = false;
        manifest.payload.for_each_chunk(|id| {
            invalid_chunk |= validate_chunk_id(id).is_err();
        });
        if invalid_chunk {
            return Err(VaultError::CorruptedSnapshot {
                doc_id: doc_id.into(),
                snap_id: snap_id.into(),
                detail: "清单中的数据块标识无效".into(),
            });
        }
        Ok(manifest)
    }

    // Called only under the exclusive GC lock. Project one manifest at a time
    // and finish one document at a time. Do not publish or reclaim until every
    // relevant directory and manifest has been visited successfully.
    fn visit_manifests<T>(
        &self,
        mut map: impl FnMut(SnapshotManifest) -> T,
        mut finish: impl FnMut(String, Vec<T>),
    ) -> Result<usize, VaultError> {
        let mut temps = Vec::new();
        for entry in fs::read_dir(self.root.join("snapshots"))? {
            let entry = entry?;
            let doc_id = entry.file_name().to_string_lossy().into_owned();
            if !entry.file_type()?.is_dir() {
                if validate_doc_id(&doc_id).is_ok()
                    || entry.path().extension().is_some_and(|ext| ext.eq_ignore_ascii_case("snap"))
                {
                    return Err(VaultError::Other("快照目录结构异常，未执行清理".into()));
                }
                continue;
            }
            let mut records = Vec::new();
            for f in fs::read_dir(entry.path())? {
                let f = f?;
                let path = f.path();
                let name = f.file_name();
                let name = name.to_string_lossy();
                let is_manifest = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("snap"));
                if !is_manifest {
                    if name.starts_with(".snap.tmp-")
                        || name.starts_with(DOC_META_INDEX_TMP_PREFIX)
                        || name.ends_with(".tmp")
                    {
                        temps.push(path);
                    }
                    continue;
                }
                // Unknown version, bad name/owner or incomplete enumeration must
                // not drop a live reference, including in a misplaced directory.
                if !f.file_type()?.is_file() || !name.ends_with(".snap") {
                    return Err(VaultError::Other("备份清单类型异常，未执行清理".into()));
                }
                let snap_id = path.file_stem().and_then(|s| s.to_str())
                    .ok_or_else(|| VaultError::Other("无法识别快照文件名，已停止维护".into()))?;
                records.push(map(Self::read_owned_manifest(&path, &doc_id, snap_id)?));
            }
            if !records.is_empty() || validate_doc_id(&doc_id).is_ok() {
                finish(doc_id, records);
            }
        }
        Ok(temps.into_iter().filter(|p| fs::remove_file(p).is_ok()).count())
    }

    /// Deduplicated full-vault verification + mark-and-sweep GC + catalog rebuild in one pass:
    /// verifies every unique referenced `.chk` chunk ONCE in parallel via `crate::formula::pool`
    /// instead of re-decrypting shared chunks `O(Snapshots * Chunks)` times sequentially.
    pub fn verify_all_dedup(&self) -> Result<VerifyAllDedupReport, VaultError> {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Mutex;

        let _gc = self.gc_lock_exclusive()?;

        let mut docs: BTreeMap<String, DocCatalogEntry> = BTreeMap::new();
        let mut snap_chunks = Vec::new();
        let mut live_chunks: HashSet<String> = HashSet::new();
        let mut pinned_chunks: HashSet<String> = HashSet::new();
        let mut checked_snapshots = 0usize;
        let mut corrupted_ids = Vec::new();

        let mut removed_temp_files = self.visit_manifests(
            |manifest| {
                checked_snapshots += 1;
                let is_pinned = manifest.meta.pinned;
                let mut chunks = Vec::new();
                manifest.payload.for_each_chunk(|id| {
                    live_chunks.insert(id.to_owned());
                    if is_pinned {
                        pinned_chunks.insert(id.to_owned());
                    }
                    chunks.push(id.to_owned());
                });
                snap_chunks.push((manifest.meta.doc_id.clone(), manifest.meta.snap_id.clone(), chunks));
                manifest.meta
            },
            |doc_id, mut metas| {
                metas.sort_by(|a, b| {
                    b.created_unix_ms
                        .cmp(&a.created_unix_ms)
                        .then_with(|| b.snap_id.cmp(&a.snap_id))
                });
                if let Some(summary) = summarize_doc(&metas) {
                    docs.insert(doc_id, summary);
                }
            },
        )?;

        // Clean orphan catalog/key temps in root.
        if let Ok(root_files) = fs::read_dir(&self.root) {
            for f in root_files.flatten() {
                let fname = f.file_name().to_string_lossy().into_owned();
                if (fname.starts_with(".catalog.json.tmp-") || fname.starts_with(".vault.key.tmp-"))
                    && fs::remove_file(f.path()).is_ok()
                {
                    removed_temp_files += 1;
                }
            }
        }

        // Verify each unique referenced chunk ONCE in parallel.
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum ChunkVerdict {
            Ok,
            Missing,
            Corrupted,
        }
        let unique_list: Vec<String> = live_chunks.iter().cloned().collect();
        let unique_chunks_verified = unique_list.len();
        let verdicts_vec: Vec<ChunkVerdict> = if unique_list.len() >= 2 {
            let slots: Vec<Mutex<ChunkVerdict>> = (0..unique_list.len())
                .map(|_| Mutex::new(ChunkVerdict::Ok))
                .collect();
            let next = AtomicUsize::new(0);
            let workers = crate::formula::pool::max_workers()
                .min(8)
                .min(unique_list.len())
                .max(1);
            crate::formula::pool::run_parallel(workers, |_| loop {
                let idx = next.fetch_add(1, Ordering::Relaxed);
                if idx >= unique_list.len() {
                    break;
                }
                let id = &unique_list[idx];
                let v = match self.object_path(id) {
                    Ok(p) if !p.is_file() => ChunkVerdict::Missing,
                    Ok(_) => match self.read_chunk(id) {
                        Ok(_) => ChunkVerdict::Ok,
                        Err(_) => ChunkVerdict::Corrupted,
                    },
                    Err(_) => ChunkVerdict::Corrupted,
                };
                *slots[idx].lock().unwrap_or_else(|e| e.into_inner()) = v;
            });
            slots
                .into_iter()
                .map(|m| m.into_inner().unwrap_or_else(|e| e.into_inner()))
                .collect()
        } else {
            unique_list
                .iter()
                .map(|id| match self.object_path(id) {
                    Ok(p) if !p.is_file() => ChunkVerdict::Missing,
                    Ok(_) => match self.read_chunk(id) {
                        Ok(_) => ChunkVerdict::Ok,
                        Err(_) => ChunkVerdict::Corrupted,
                    },
                    Err(_) => ChunkVerdict::Corrupted,
                })
                .collect()
        };

        let mut missing_chunks = 0usize;
        let mut corrupted_chunks = 0usize;
        let mut bad_chunks: HashSet<&str> = HashSet::new();
        for (id, verdict) in unique_list.iter().zip(verdicts_vec.iter().copied()) {
            match verdict {
                ChunkVerdict::Ok => {}
                ChunkVerdict::Missing => {
                    missing_chunks += 1;
                    bad_chunks.insert(id.as_str());
                }
                ChunkVerdict::Corrupted => {
                    corrupted_chunks += 1;
                    bad_chunks.insert(id.as_str());
                }
            }
        }
        if !bad_chunks.is_empty() {
            for (doc_id, snap_id, chunks) in snap_chunks {
                if chunks.iter().any(|id| bad_chunks.contains(id.as_str())) {
                    corrupted_ids.push((doc_id, snap_id));
                }
            }
        }

        // Sweep unreferenced `.chk` files & orphan `.tmp` files in the same pass while tallying
        // live object counts and disk bytes for the rebuilt catalog.
        let mut removed_chunks = 0usize;
        let mut freed_bytes = 0u64;
        let mut live_bytes = 0u64;
        let mut pinned_live_bytes = 0u64;
        let mut live_present = 0usize;
        let objects = self.root.join("objects");
        if let Ok(buckets) = fs::read_dir(&objects) {
            for bucket in buckets.flatten() {
                if !bucket.file_type().is_ok_and(|t| t.is_dir()) {
                    continue;
                }
                let Ok(files) = fs::read_dir(bucket.path()) else {
                    continue;
                };
                for f in files.flatten() {
                    let p = f.path();
                    let fname = f.file_name().to_string_lossy().into_owned();
                    if fname.starts_with(".chk.tmp-") || fname.ends_with(".tmp") {
                        if fs::remove_file(&p).is_ok() {
                            removed_temp_files += 1;
                        }
                        continue;
                    }
                    if p.extension().is_some_and(|e| e == "chk")
                        && let Some(stem) = p.file_stem().and_then(|s| s.to_str())
                    {
                        let len = f.metadata().map(|m| m.len()).unwrap_or(0);
                        if live_chunks.contains(stem) {
                            live_present += 1;
                            live_bytes = live_bytes.saturating_add(len);
                            if pinned_chunks.contains(stem) {
                                pinned_live_bytes = pinned_live_bytes.saturating_add(len);
                            }
                        } else if fs::remove_file(&p).is_ok() {
                            removed_chunks += 1;
                            freed_bytes = freed_bytes.saturating_add(len);
                        }
                    }
                }
            }
        }

        let mut snapshot_count = 0usize;
        let mut pinned_count = 0usize;
        let mut total_logical_bytes = 0u64;
        for doc in docs.values() {
            snapshot_count += doc.snapshot_count;
            pinned_count += doc.pinned_count;
            total_logical_bytes = total_logical_bytes.saturating_add(doc.total_logical_bytes);
        }
        let stats = VaultStats {
            doc_count: docs.len(),
            snapshot_count,
            pinned_count,
            total_logical_bytes,
            total_stored_bytes: live_bytes,
            dedup_saved_bytes: total_logical_bytes.saturating_sub(live_bytes),
            object_count: live_present,
            pinned_stored_bytes: Some(pinned_live_bytes),
            pinned_exceeds_quota: false,
        };
        let catalog = VaultCatalog {
            version: CATALOG_VERSION,
            updated_unix_ms: now_unix_ms(),
            docs,
            stats: stats.clone(),
        };
        {
            let _cat = self.catalog_lock()?;
            save_catalog(&self.root, &catalog)?;
        }

        Ok(VerifyAllDedupReport {
            stats,
            checked_snapshots,
            corrupted_snapshots: corrupted_ids.len(),
            corrupted_ids,
            unique_chunks_verified,
            missing_chunks,
            corrupted_chunks,
            gc: GcReport {
                removed_chunks,
                freed_bytes,
                removed_temp_files,
                live_chunks: live_present,
                live_bytes,
            },
        })
    }

    /// Run mark-and-sweep garbage collection under exclusive `gc.lock`, reclaiming
    /// unreferenced `.chk` objects and orphan `.tmp` files left by terminated writers.
    pub fn gc(&self) -> Result<GcReport, VaultError> {
        let _gc = self.gc_lock_exclusive()?;
        let report = self.gc_sweep_exclusive()?;
        let _cat = self.catalog_lock()?;
        let pinned_warn = try_load_catalog(&self.root)
            .is_some_and(|c| c.stats.pinned_exceeds_quota);
        let rebuilt = self.build_catalog_from_disk_unlocked(pinned_warn)?;
        save_catalog(&self.root, &rebuilt)?;
        Ok(report)
    }

    /// Fast lock-free check against `catalog.json` to decide whether a post-capture
    /// retention sweep (which acquires exclusive `gc.lock`) is actually needed right now.
    pub fn needs_retention(
        &self,
        doc_id: &str,
        policy: &RetentionPolicy,
        check_age: bool,
    ) -> bool {
        let Some(catalog) = try_load_catalog(&self.root) else {
            return true;
        };
        if policy.max_total_bytes > 0
            && catalog.stats.total_stored_bytes > policy.max_total_bytes
            && !(catalog.stats.pinned_exceeds_quota_for(policy.max_total_bytes)
                && catalog.stats.snapshot_count <= catalog.stats.pinned_count)
        {
            return true;
        }
        if policy.max_versions_per_doc > 0
            && let Some(doc) = catalog.docs.get(doc_id)
            && doc.snapshot_count.saturating_sub(doc.pinned_count) > policy.max_versions_per_doc
        {
            return true;
        }
        check_age && policy.max_age_days > 0
    }

    /// Enforce retention policy (`max_versions_per_doc`, `max_age_days`, `max_total_bytes`)
    /// while strictly exempting `pinned` snapshots, then run mark-and-sweep GC in a single
    /// snapshot + object pass and write the rebuilt catalog without re-walking disk.
    pub fn enforce_retention(
        &self,
        policy: &RetentionPolicy,
    ) -> Result<RetentionReport, VaultError> {
        let _gc = self.gc_lock_exclusive()?;
        let now_ms = now_unix_ms();
        let cutoff_ms = if policy.max_age_days > 0 {
            Some(now_ms.saturating_sub(u64::from(policy.max_age_days) * 86_400_000))
        } else {
            None
        };

        let mut per_doc: BTreeMap<String, Vec<SnapshotManifest>> = BTreeMap::new();
        let mut removed_temp_files = self.visit_manifests(
            |m| m,
            |doc_id, mut list| {
                list.sort_by(|a, b| {
                    b.meta.created_unix_ms
                        .cmp(&a.meta.created_unix_ms)
                        .then_with(|| b.meta.snap_id.cmp(&a.meta.snap_id))
                });
                // Empty directories are handled after the complete scan below.
                per_doc.insert(doc_id, list);
            },
        )?;

        // Clean orphan catalog/key temps in root.
        if let Ok(root_files) = fs::read_dir(&self.root) {
            for f in root_files.flatten() {
                let fname = f.file_name().to_string_lossy().into_owned();
                if (fname.starts_with(".catalog.json.tmp-") || fname.starts_with(".vault.key.tmp-"))
                    && fs::remove_file(f.path()).is_ok()
                {
                    removed_temp_files += 1;
                }
            }
        }

        let mut deleted_snapshots = 0usize;

        // Pass 1 & 2: Per-document unpinned count cap and age cutoff.
        for (doc_id, list) in &mut per_doc {
            let mut unpinned_kept = 0usize;
            let mut kept = Vec::with_capacity(list.len());
            for manifest in list.drain(..) {
                if manifest.meta.pinned {
                    kept.push(manifest);
                    continue;
                }
                let over_count = policy.max_versions_per_doc > 0
                    && unpinned_kept >= policy.max_versions_per_doc;
                let over_age = cutoff_ms.is_some_and(|c| manifest.meta.created_unix_ms < c);
                if over_count || over_age {
                    if let Ok(p) = self.snap_path(doc_id, &manifest.meta.snap_id) {
                        if fs::remove_file(&p).is_ok() {
                            deleted_snapshots += 1;
                            continue;
                        }
                    }
                }
                unpinned_kept += 1;
                kept.push(manifest);
            }
            *list = kept;
        }

        // Pass 3 + single-pass object sweep: scan `objects/` at most ONCE.
        let mut pinned_exceeds_quota = false;
        let mut removed_chunks = 0usize;
        let mut freed_bytes = 0u64;
        let mut live_bytes = 0u64;
        let mut pinned_live_bytes = 0u64;
        let mut live_present = 0usize;

        if policy.max_total_bytes > 0 {
            let mut disk_chunks: HashMap<String, (PathBuf, u64)> = HashMap::new();
            let objects = self.root.join("objects");
            if let Ok(buckets) = fs::read_dir(&objects) {
                for b in buckets.flatten() {
                    if !b.file_type().is_ok_and(|t| t.is_dir()) {
                        continue;
                    }
                    if let Ok(files) = fs::read_dir(b.path()) {
                        for f in files.flatten() {
                            let p = f.path();
                            let fname = f.file_name().to_string_lossy().into_owned();
                            if fname.starts_with(".chk.tmp-") || fname.ends_with(".tmp") {
                                if fs::remove_file(&p).is_ok() {
                                    removed_temp_files += 1;
                                }
                                continue;
                            }
                            if p.extension().is_some_and(|e| e == "chk")
                                && let Some(stem) = p.file_stem().and_then(|s| s.to_str())
                            {
                                let len = f.metadata().map(|m| m.len()).unwrap_or(0);
                                disk_chunks.insert(stem.to_owned(), (p, len));
                            }
                        }
                    }
                }
            }

            let mut refcounts: HashMap<String, usize> = HashMap::new();
            let mut pinned_chunks: HashSet<String> = HashSet::new();
            let mut unpinned_candidates: Vec<(u64, String, String, HashSet<String>)> = Vec::new();
            for (doc_id, list) in &per_doc {
                for manifest in list {
                    let unique = manifest.payload.unique_chunks();
                    for id in &unique {
                        *refcounts.entry(id.clone()).or_insert(0) += 1;
                    }
                    if manifest.meta.pinned {
                        for id in &unique {
                            pinned_chunks.insert(id.clone());
                        }
                    } else {
                        unpinned_candidates.push((
                            manifest.meta.created_unix_ms,
                            doc_id.clone(),
                            manifest.meta.snap_id.clone(),
                            unique,
                        ));
                    }
                }
            }

            let mut est_live_bytes: u64 = refcounts
                .keys()
                .map(|id| disk_chunks.get(id).map_or(0, |(_, len)| *len))
                .sum();

            // Oldest unpinned snapshots first.
            unpinned_candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.2.cmp(&b.2)));

            let mut quota_deleted: HashSet<(String, String)> = HashSet::new();
            for (_, doc_id, snap_id, unique) in unpinned_candidates {
                if est_live_bytes <= policy.max_total_bytes {
                    break;
                }
                if let Ok(p) = self.snap_path(&doc_id, &snap_id)
                    && fs::remove_file(&p).is_ok()
                {
                    deleted_snapshots += 1;
                    quota_deleted.insert((doc_id, snap_id));
                    for id in unique {
                        if let Some(rc) = refcounts.get_mut(&id) {
                            *rc = rc.saturating_sub(1);
                            if *rc == 0 {
                                let sz = disk_chunks.get(&id).map_or(0, |(_, len)| *len);
                                est_live_bytes = est_live_bytes.saturating_sub(sz);
                            }
                        }
                    }
                }
            }

            if !quota_deleted.is_empty() {
                for (doc_id, list) in &mut per_doc {
                    list.retain(|m| !quota_deleted.contains(&(doc_id.clone(), m.meta.snap_id.clone())));
                }
            }

            if est_live_bytes > policy.max_total_bytes {
                pinned_exceeds_quota = true;
            }

            // Sweep unreferenced chunks directly from our single `disk_chunks` map.
            for (stem, (p, len)) in disk_chunks {
                if refcounts.get(&stem).copied().unwrap_or(0) > 0 {
                    live_present += 1;
                    live_bytes = live_bytes.saturating_add(len);
                    if pinned_chunks.contains(&stem) {
                        pinned_live_bytes = pinned_live_bytes.saturating_add(len);
                    }
                } else if fs::remove_file(&p).is_ok() {
                    removed_chunks += 1;
                    freed_bytes = freed_bytes.saturating_add(len);
                }
            }
        } else {
            let mut live_chunks: HashSet<String> = HashSet::new();
            let mut pinned_chunks: HashSet<String> = HashSet::new();
            for list in per_doc.values() {
                for manifest in list {
                    let is_pinned = manifest.meta.pinned;
                    manifest.payload.for_each_chunk(|id| {
                        live_chunks.insert(id.to_owned());
                        if is_pinned {
                            pinned_chunks.insert(id.to_owned());
                        }
                    });
                }
            }
            let objects = self.root.join("objects");
            if let Ok(buckets) = fs::read_dir(&objects) {
                for bucket in buckets.flatten() {
                    if !bucket.file_type().is_ok_and(|t| t.is_dir()) {
                        continue;
                    }
                    let Ok(files) = fs::read_dir(bucket.path()) else {
                        continue;
                    };
                    for f in files.flatten() {
                        let p = f.path();
                        let fname = f.file_name().to_string_lossy().into_owned();
                        if fname.starts_with(".chk.tmp-") || fname.ends_with(".tmp") {
                            if fs::remove_file(&p).is_ok() {
                                removed_temp_files += 1;
                            }
                            continue;
                        }
                        if p.extension().is_some_and(|e| e == "chk")
                            && let Some(stem) = p.file_stem().and_then(|s| s.to_str())
                        {
                            let len = f.metadata().map(|m| m.len()).unwrap_or(0);
                            if live_chunks.contains(stem) {
                                live_present += 1;
                                live_bytes = live_bytes.saturating_add(len);
                                if pinned_chunks.contains(stem) {
                                    pinned_live_bytes = pinned_live_bytes.saturating_add(len);
                                }
                            } else if fs::remove_file(&p).is_ok() {
                                removed_chunks += 1;
                                freed_bytes = freed_bytes.saturating_add(len);
                            }
                        }
                    }
                }
            }
        }

        // Remove empty snapshot directories directly from surviving `per_doc`.
        let mut docs = BTreeMap::new();
        let mut snapshot_count = 0usize;
        let mut pinned_count = 0usize;
        let mut total_logical_bytes = 0u64;
        for (doc_id, list) in per_doc {
            if list.is_empty() {
                self.remove_empty_doc_dir(&doc_id);
                continue;
            }
            if deleted_snapshots > 0 {
                // Keep per-doc `.meta-index.json` sidecar in sync after retention deletions.
                let mut entries = Vec::with_capacity(list.len());
                for m in &list {
                    let file_name = format!("{}.snap", m.meta.snap_id);
                    let (file_len, modified_ns) = self
                        .snap_path(&doc_id, &m.meta.snap_id)
                        .ok()
                        .and_then(|p| fs::metadata(p).ok())
                        .map(|md| file_stamp(&md))
                        .unwrap_or((0, 0));
                    entries.push(DocMetaIndexEntry {
                        file_name,
                        file_len,
                        modified_ns,
                        meta: m.meta.clone(),
                    });
                }
                self.save_doc_meta_index(&doc_id, &entries);
            }
            let snaps: Vec<SnapshotMeta> = list.into_iter().map(|m| m.meta).collect();
            if let Some(summary) = summarize_doc(&snaps) {
                snapshot_count += summary.snapshot_count;
                pinned_count += summary.pinned_count;
                total_logical_bytes = total_logical_bytes.saturating_add(summary.total_logical_bytes);
                docs.insert(doc_id, summary);
            }
        }

        let gc = GcReport {
            removed_chunks,
            freed_bytes,
            removed_temp_files,
            live_chunks: live_present,
            live_bytes,
        };
        let remaining_stored_bytes = gc.live_bytes;
        pinned_exceeds_quota = policy.max_total_bytes > 0
            && pinned_count > 0
            && (pinned_live_bytes > policy.max_total_bytes
                || (pinned_exceeds_quota && remaining_stored_bytes > policy.max_total_bytes));

        let _cat = self.catalog_lock()?;
        let rebuilt = VaultCatalog {
            version: CATALOG_VERSION,
            updated_unix_ms: now_unix_ms(),
            stats: VaultStats {
                doc_count: docs.len(),
                snapshot_count,
                pinned_count,
                total_logical_bytes,
                total_stored_bytes: remaining_stored_bytes,
                dedup_saved_bytes: total_logical_bytes.saturating_sub(remaining_stored_bytes),
                object_count: live_present,
                pinned_stored_bytes: Some(pinned_live_bytes),
                pinned_exceeds_quota,
            },
            docs,
        };
        save_catalog(&self.root, &rebuilt)?;

        Ok(RetentionReport {
            deleted_snapshots,
            gc,
            remaining_stored_bytes,
            pinned_exceeds_quota,
        })
    }

    fn gc_sweep_exclusive(&self) -> Result<GcReport, VaultError> {
        let mut live_chunks: HashSet<String> = HashSet::new();
        let mut removed_temp_files = self.visit_manifests(
            |manifest| {
                manifest.payload.for_each_chunk(|id| {
                    live_chunks.insert(id.to_owned());
                });
            },
            |_, _| {},
        )?;

        // Clean orphan catalog/key temps in root.
        if let Ok(root_files) = fs::read_dir(&self.root) {
            for f in root_files.flatten() {
                let fname = f.file_name().to_string_lossy().into_owned();
                if (fname.starts_with(".catalog.json.tmp-") || fname.starts_with(".vault.key.tmp-"))
                    && fs::remove_file(f.path()).is_ok()
                {
                    removed_temp_files += 1;
                }
            }
        }

        // Step 2: Sweep unreferenced `.chk` files and orphan `.chk.tmp-*` files in `objects/`.
        let mut removed_chunks = 0usize;
        let mut freed_bytes = 0u64;
        let mut live_bytes = 0u64;
        let mut live_present = 0usize;

        let objects = self.root.join("objects");
        if let Ok(buckets) = fs::read_dir(&objects) {
            for bucket in buckets.flatten() {
                if !bucket.file_type().is_ok_and(|t| t.is_dir()) {
                    continue;
                }
                let Ok(files) = fs::read_dir(bucket.path()) else {
                    continue;
                };
                for f in files.flatten() {
                    let p = f.path();
                    let fname = f.file_name().to_string_lossy().into_owned();
                    if fname.starts_with(".chk.tmp-") || fname.ends_with(".tmp") {
                        if fs::remove_file(&p).is_ok() {
                            removed_temp_files += 1;
                        }
                        continue;
                    }
                    if p.extension().is_some_and(|e| e == "chk")
                        && let Some(stem) = p.file_stem().and_then(|s| s.to_str())
                    {
                        let len = f.metadata().map(|m| m.len()).unwrap_or(0);
                        if live_chunks.contains(stem) {
                            live_present += 1;
                            live_bytes = live_bytes.saturating_add(len);
                        } else if fs::remove_file(&p).is_ok() {
                            removed_chunks += 1;
                            freed_bytes = freed_bytes.saturating_add(len);
                        }
                    }
                }
            }
        }

        Ok(GcReport {
            removed_chunks,
            freed_bytes,
            removed_temp_files,
            live_chunks: live_present,
            live_bytes,
        })
    }
}

/// Summary returned by [`Vault::verify_all_dedup`].
#[derive(Debug, Clone)]
pub struct VerifyAllDedupReport {
    pub stats: VaultStats,
    pub checked_snapshots: usize,
    pub corrupted_snapshots: usize,
    pub corrupted_ids: Vec<(String, String)>,
    pub unique_chunks_verified: usize,
    pub missing_chunks: usize,
    pub corrupted_chunks: usize,
    pub gc: GcReport,
}

/// Fast streaming OOXML preview: reads ONLY the first `max_rows` occupied rows of each
/// worksheet via `quick_xml` and resolves only the referenced shared strings, avoiding
/// loading a 300 MB workbook into RAM for a 6x5 preview grid.
/// Returns `Ok(None)` for non-OOXML formats (`.xls`, `.xlsb`, `.ods`, `.csv`, etc.)
/// so callers fall back cleanly to `crate::xlsx::load`.
pub fn preview_ooxml_file(
    path: &Path,
    password: Option<&str>,
    max_rows: usize,
    max_cols: usize,
) -> Result<Option<Vec<SheetPreviewData>>, VaultError> {
    if crate::crypto::needs_password(path) {
        let Some(pw) = password.filter(|p| !p.is_empty()) else {
            return Err(VaultError::NeedsPassword);
        };
        let plain = match crate::crypto::decrypt(path, pw) {
            Ok(bytes) => bytes,
            Err(e) => return Err(open_error(&e)),
        };
        if !plain.starts_with(b"PK") {
            return Ok(None);
        }
        let Ok(mut zip) = zip::ZipArchive::new(std::io::Cursor::new(plain)) else {
            return Ok(None);
        };
        return preview_ooxml_zip(&mut zip, max_rows, max_cols);
    }

    let mut head = [0u8; 2];
    {
        let mut f = fs::File::open(path)?;
        if f.read(&mut head)? < 2 || &head != b"PK" {
            return Ok(None);
        }
    }
    let file = fs::File::open(path)?;
    let Ok(mut zip) = zip::ZipArchive::new(std::io::BufReader::with_capacity(64 * 1024, file)) else {
        return Ok(None);
    };
    preview_ooxml_zip(&mut zip, max_rows, max_cols)
}

/// Small streaming view of the native worksheet and SST paths. Skip a whole
/// extension at once, including any nested grid/item or rebinding inside it.
/// The stack holds at most the depth of the supported worksheet and SST paths.
struct PreviewXml<R: Read> {
    reader: quick_xml::Reader<BufReader<R>>,
    root: &'static str,
    path: Vec<&'static str>,
    bindings: crate::xlsx::sheets::PartNamespace,
    skip: Vec<u8>,
}

impl<R: Read> PreviewXml<R> {
    fn new(entry: R, root: &'static str) -> Option<Self> {
        use std::io::BufRead;
        let mut input = BufReader::with_capacity(64 * 1024, entry);
        // Leave UTF-16 to the normal workbook loader, including BOM-less XML.
        if matches!(input.fill_buf().ok()?, [0xff, 0xfe, ..] | [0xfe, 0xff, ..]
            | [b'<', 0, ..] | [0, b'<', ..])
        {
            return None;
        }
        Some(Self {
            reader: quick_xml::Reader::from_reader(input),
            root,
            path: Vec::with_capacity(7),
            bindings: Default::default(),
            skip: Vec::new(),
        })
    }

    fn enter(&mut self, tag: &quick_xml::events::BytesStart<'_>, paired: bool) -> anyhow::Result<bool> {
        let local = tag.local_name();
        let Some(&parent) = self.path.last() else {
            anyhow::ensure!(local.as_ref() == self.root, "无法识别预览部件");
            self.bindings.set_root(tag)?;
            if paired {
                self.path.push(self.root);
            }
            return Ok(true);
        };
        let child = match (parent, local.as_ref()) {
            ("worksheet", "sheetData") => "sheetData",
            ("sheetData", "row") => "row",
            ("row", "c") => "c",
            ("c", "v") => "v",
            ("c", "is") => "is",
            ("sst", "si") => "si",
            ("is" | "si", "r") => "r",
            ("is" | "si" | "r", "t") => "t",
            _ => return Ok(false),
        };
        if !self.bindings.enter(tag, paired)? {
            return Ok(false);
        }
        if paired {
            self.path.push(child);
        }
        Ok(true)
    }

    fn next<'a>(&mut self, buf: &'a mut Vec<u8>) -> anyhow::Result<Option<quick_xml::events::Event<'a>>> {
        use quick_xml::events::Event;
        let event = self.reader.read_event_into(buf)?;
        match &event {
            Event::Start(tag) | Event::Empty(tag) => {
                let paired = matches!(&event, Event::Start(_));
                if !self.enter(tag, paired)? {
                    if paired {
                        self.skip.clear();
                        self.reader.read_to_end_into(tag.name(), &mut self.skip)?;
                    }
                    return Ok(None);
                }
            }
            Event::End(_) => {
                self.path.pop();
                self.bindings.leave();
            }
            Event::Decl(decl) => {
                if let Some(encoding) = decl.encoding() {
                    let encoding = encoding?;
                    anyhow::ensure!(["utf-8", "utf8", "us-ascii"].iter()
                        .any(|s| encoding.eq_ignore_ascii_case(s)), "预览部件需由常规读取器转码");
                }
            }
            Event::Eof => anyhow::ensure!(self.path.is_empty(), "预览部件未闭合"),
            _ => {}
        }
        Ok(Some(event))
    }
}

fn preview_ooxml_zip<R: Read + Seek>(
    zip: &mut zip::ZipArchive<R>,
    max_rows: usize,
    max_cols: usize,
) -> Result<Option<Vec<SheetPreviewData>>, VaultError> {
    use quick_xml::events::Event;

    if zip.index_for_name("xl/workbook.bin").is_some()
        || zip.index_for_name("xl/workbook.xml").is_none()
    {
        return Ok(None);
    }
    let Ok(wb_xml) = crate::xlsx::read_zip_text(zip, "xl/workbook.xml") else {
        return Ok(None);
    };
    let rels_xml = crate::xlsx::read_zip_text(zip, "xl/_rels/workbook.xml.rels").ok();
    let targets = crate::patch::sheet_targets_xml(Some(&wb_xml), rels_xml.as_deref());
    let Ok(wb_doc) = roxmltree::Document::parse(&wb_xml) else {
        return Ok(None);
    };
    let sheet_names = crate::xml_scope::sheet_names(&wb_doc);
    if sheet_names.is_empty() {
        return Ok(None);
    }
    let date_system = if crate::patch::date1904_xml(&wb_xml) {
        crate::model::DateSystem::D1904
    } else {
        crate::model::DateSystem::D1900
    };

    // Parse xf -> numFmt code map from `xl/styles.xml` so dates/numbers format identically
    // through `format_cell_display`.
    let xf_formats: Vec<String> = if zip.index_for_name("xl/styles.xml").is_some() {
        if let Ok(styles_xml) = crate::xlsx::read_zip_text(zip, "xl/styles.xml") {
            parse_preview_xf_formats(&styles_xml)
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };

    let row_cap = max_rows.clamp(1, 200) as u32;
    let col_cap = max_cols.clamp(1, 64) as u32;

    enum RawVal {
        Num(f64),
        Sst(usize),
        Text(String),
        Bool(bool),
        Err(String),
    }

    struct RawSheet {
        name: String,
        // Keep the extent separately. A nonempty cell at the far right may
        // establish the final (blank in the preview) row or a gap in headers.
        bounds: (u32, u32, u32, u32),
        cells: BTreeMap<(u32, u32), (Option<u32>, RawVal)>, // (column, row)
    }

    // A later value to the left can move the window left, never right.
    let fits = |pos: u32, first: u32, cap: u32| {
        crate::capacity::checked_total(1, pos.saturating_sub(first) as usize, 1, cap as usize)
            .is_some()
    };
    let mut raw_sheets: Vec<RawSheet> = Vec::with_capacity(sheet_names.len());
    let mut needed_sst: HashSet<usize> = HashSet::new();

    for name in sheet_names {
        let (mut r1, mut c1, mut r2, mut c2) = (u32::MAX, u32::MAX, 0, 0);
        let mut cells = BTreeMap::new();
        if let Some(part) = targets.get(&name)
            && let Ok(entry) = zip.by_name(part)
        {
            let Some(mut reader) = PreviewXml::new(entry, "worksheet") else { return Ok(None) };
            let mut buf = Vec::with_capacity(4096);
            let mut in_sheet_data = false;
            let mut cur_row: u32 = 0;
            let mut cur_col: u32 = 0;
            let mut in_cell = false;
            let mut capture = false;
            let mut skipped_text = false;
            let mut cell_r: u32 = 0;
            let mut cell_c: u32 = 0;
            let mut cell_xf: Option<u32> = None;
            let mut cell_ty: u8 = 0; // 0=n, 1=s, 2=b, 3=e, 4=str, 5=inlineStr
            let mut in_v = false;
            let mut in_is = false;
            let mut in_is_t = false;
            let mut text_buf = String::new();

            loop {
                buf.clear();
                match reader.next(&mut buf) {
                    Err(_) => return Ok(None),
                    Ok(None) => continue,
                    Ok(Some(Event::Start(ref e))) => {
                        let ln = e.local_name();
                        match ln.as_ref() {
                            "sheetData" => in_sheet_data = true,
                            "row" if in_sheet_data => {
                                let mut parsed_r = None;
                                for a in e.attributes().flatten() {
                                    if a.key.as_ref() == "r"
                                        && let Ok(v) = a.value.as_ref().parse::<u32>()
                                        && v > 0
                                    {
                                        parsed_r = Some(v - 1);
                                    }
                                }
                                cur_row = parsed_r.unwrap_or(cur_row);
                                cur_col = 0;
                                if !fits(cur_row, r1, row_cap) {
                                    break;
                                }
                            }
                            "c" if in_sheet_data => {
                                cell_r = cur_row;
                                cell_c = cur_col;
                                cell_xf = None;
                                cell_ty = 0;
                                // 坐标无效或越界的格子不预览，避免内容落到推算出的位置上。
                                let mut valid_ref = true;
                                for a in e.attributes().flatten() {
                                    match a.key.as_ref() {
                                        "r" => {
                                            match crate::a1::parse_cell(a.value.as_ref()) {
                                                Some((rr, cc)) => {
                                                    cell_r = rr;
                                                    cell_c = cc;
                                                }
                                                None => valid_ref = false,
                                            }
                                        }
                                        "s" => {
                                            cell_xf = a.value.as_ref().parse::<u32>().ok();
                                        }
                                        "t" => {
                                            cell_ty = match a.value.as_ref() {
                                                "s" => 1,
                                                "b" => 2,
                                                "e" => 3,
                                                "str" => 4,
                                                "inlineStr" => 5,
                                                _ => 0,
                                            };
                                        }
                                        _ => {}
                                    }
                                }
                                if valid_ref {
                                    cur_col = cell_c.saturating_add(1);
                                }
                                in_cell = valid_ref && fits(cell_r, r1, row_cap);
                                // Validate SST indices even for extent-only cells, but
                                // don't decode or accumulate inline text outside the window.
                                capture = cell_ty == 1 || fits(cell_c, c1, col_cap);
                                skipped_text = false;
                                text_buf.clear();
                            }
                            "v" if in_cell => {
                                in_v = true;
                                text_buf.clear();
                            }
                            "is" if in_cell => {
                                in_is = true;
                                text_buf.clear();
                            }
                            "t" if in_is => in_is_t = true,
                            _ => {}
                        }
                    }
                    Ok(Some(Event::Empty(ref e))) => {
                        let ln = e.local_name();
                        if ln.as_ref() == "sheetData" {
                            break;
                        }
                        if in_sheet_data && ln.as_ref() == "row" {
                            cur_row = cur_row.saturating_add(1);
                        }
                    }
                    Ok(Some(Event::Text(_)
                        | Event::GeneralRef(_)
                        | Event::CData(_)))
                        if (in_v || in_is_t) && !capture =>
                    {
                        skipped_text = true;
                    }
                    Ok(Some(Event::Text(ref e))) => {
                        if in_v || in_is_t {
                            text_buf.push_str(&crate::model::xml_unescape(e.as_ref()));
                        }
                    }
                    Ok(Some(Event::GeneralRef(ref e))) => {
                        if in_v || in_is_t {
                            let entity = format!("&{};", e.as_ref());
                            text_buf.push_str(&crate::model::xml_unescape(&entity));
                        }
                    }
                    Ok(Some(Event::CData(ref e))) => {
                        if in_v || in_is_t {
                            text_buf.push_str(e.as_ref());
                        }
                    }
                    Ok(Some(Event::End(ref e))) => {
                        let ln = e.local_name();
                        match ln.as_ref() {
                            "sheetData" => break,
                            "row" if in_sheet_data => {
                                cur_row = cur_row.saturating_add(1);
                            }
                            "v" if in_v => in_v = false,
                            "t" if in_is_t => in_is_t = false,
                            "is" if in_is => in_is = false,
                            "c" if in_cell => {
                                in_cell = false;
                                if text_buf.is_empty() && !skipped_text {
                                    continue;
                                }
                                let index = if cell_ty == 1 {
                                    let Ok(idx) = text_buf.trim().parse::<usize>() else {
                                        continue;
                                    };
                                    Some(idx)
                                } else {
                                    None
                                };
                                if cell_r < r1 {
                                    r1 = cell_r;
                                    cells.retain(|&(_, r), _| fits(r, r1, row_cap));
                                }
                                r2 = r2.max(cell_r);
                                c2 = c2.max(cell_c);
                                if cell_c < c1 {
                                    c1 = cell_c;
                                    while cells.last_key_value().is_some_and(|(&(c, _), _)| {
                                        !fits(c, c1, col_cap)
                                    }) {
                                        let _ = cells.pop_last();
                                    }
                                }
                                if !fits(cell_c, c1, col_cap) {
                                    continue;
                                }
                                let val = match (index, cell_ty) {
                                    (Some(idx), _) => RawVal::Sst(idx),
                                    (_, 2) => RawVal::Bool(
                                        text_buf.trim() == "1"
                                            || text_buf.trim().eq_ignore_ascii_case("true"),
                                    ),
                                    (_, 3) => RawVal::Err(std::mem::take(&mut text_buf)),
                                    (_, 4 | 5) => RawVal::Text(std::mem::take(&mut text_buf)),
                                    _ => match text_buf.trim().parse::<f64>() {
                                        Ok(n) if n.is_finite() => RawVal::Num(n),
                                        _ => RawVal::Text(std::mem::take(&mut text_buf)),
                                    },
                                };
                                cells.insert((cell_c, cell_r), (cell_xf, val));
                            }
                            _ => {}
                        }
                    }
                    Ok(Some(Event::Eof)) => break,
                    _ => {}
                }
            }
        }
        // No index from a displaced column should extend the shared-string scan.
        needed_sst.extend(cells.values().filter_map(|(_, value)| match value {
            RawVal::Sst(index) => Some(*index),
            _ => None,
        }));
        raw_sheets.push(RawSheet { name, bounds: (r1, c1, r2, c2), cells });
    }

    // Stream the workbook-linked dictionary ONLY up to `max_needed_sst` and retain ONLY needed entries.
    let mut sst_map: HashMap<usize, String> = HashMap::new();
    if let Some(&max_sst) = needed_sst.iter().max()
    {
        let links = rels_xml.as_deref().map(crate::package_rels::list).unwrap_or_default();
        let Ok(sst) = crate::package_rels::shared_strings(zip, &links) else { return Ok(None) };
        let Ok(entry) = zip.by_name(&sst) else { return Ok(None) };
        let Some(mut reader) = PreviewXml::new(entry, "sst") else { return Ok(None) };
        let mut buf = Vec::with_capacity(4096);
        let mut si_idx: usize = 0;
        let mut in_si = false;
        let mut want_cur = false;
        let mut in_t = false;
        let mut cur_text = String::new();
        loop {
            buf.clear();
            match reader.next(&mut buf) {
                Err(_) => return Ok(None),
                Ok(None) => continue,
                Ok(Some(Event::Start(ref e))) => match e.local_name().as_ref() {
                    "si" => {
                        if si_idx > max_sst {
                            break;
                        }
                        in_si = true;
                        want_cur = needed_sst.contains(&si_idx);
                        cur_text.clear();
                    }
                    "t" if in_si && want_cur => in_t = true,
                    _ => {}
                },
                Ok(Some(Event::Empty(ref e))) => {
                    if e.local_name().as_ref() == "si" {
                        if needed_sst.contains(&si_idx) {
                            sst_map.insert(si_idx, String::new());
                        }
                        si_idx += 1;
                        if si_idx > max_sst {
                            break;
                        }
                    }
                }
                Ok(Some(Event::Text(ref e))) if in_t => {
                    cur_text.push_str(&crate::model::xml_unescape(e.as_ref()));
                }
                Ok(Some(Event::GeneralRef(ref e))) if in_t => {
                    let entity = format!("&{};", e.as_ref());
                    cur_text.push_str(&crate::model::xml_unescape(&entity));
                }
                Ok(Some(Event::CData(ref e))) if in_t => {
                    cur_text.push_str(e.as_ref());
                }
                Ok(Some(Event::End(ref e))) => match e.local_name().as_ref() {
                    "t" if in_t => in_t = false,
                    "si" if in_si => {
                        if want_cur {
                            sst_map.insert(si_idx, std::mem::take(&mut cur_text));
                        }
                        in_si = false;
                        want_cur = false;
                        si_idx += 1;
                        if si_idx > max_sst {
                            break;
                        }
                    }
                    _ => {}
                },
                Ok(Some(Event::Eof)) => break,
                _ => {}
            }
        }
    }

    let mut mini_styles = crate::style::StyleTable::new();
    let mut xf_to_sid: HashMap<u32, u16> = HashMap::new();
    let mut out_sheets = Vec::with_capacity(raw_sheets.len());

    for raw in raw_sheets {
        if raw.cells.is_empty() {
            out_sheets.push(SheetPreviewData {
                name: raw.name,
                start_row: 1,
                headers: Vec::new(),
                rows: Vec::new(),
            });
            continue;
        }
        let (r1, c1, r2, c2) = raw.bounds;
        let r_end = r2.min(r1.saturating_add(row_cap - 1));
        let c_end = c2.min(c1.saturating_add(col_cap - 1));
        let mut mini_sheet = crate::model::Sheet::new(&raw.name);
        for ((c, r), (xf_opt, rv)) in raw.cells {
            let value = match rv {
                RawVal::Num(n) => crate::model::Value::Number(n),
                RawVal::Sst(idx) => {
                    crate::model::Value::Text(sst_map.get(&idx).cloned().unwrap_or_default().into())
                }
                RawVal::Text(s) => crate::model::Value::Text(s.into()),
                RawVal::Bool(b) => crate::model::Value::Bool(b),
                RawVal::Err(e) => crate::model::Value::Error(parse_preview_err_kind(&e)),
            };
            mini_sheet.set(r, c, crate::model::Cell { value, formula: None });
            let xf = xf_opt.unwrap_or(0);
            if let Some(fmt) = xf_formats.get(xf as usize)
                && !fmt.is_empty()
                && !fmt.eq_ignore_ascii_case("General")
            {
                let sid = *xf_to_sid.entry(xf).or_insert_with(|| {
                    let mut st = crate::style::CellStyle::default();
                    st.format = fmt.clone();
                    mini_styles.intern(st)
                });
                if sid != 0 {
                    mini_sheet.set_style(r, c, sid);
                }
            }
        }
        let headers = (c1..=c_end).map(crate::model::col_label).collect();
        let mut rows = Vec::with_capacity((r_end - r1 + 1) as usize);
        for r in r1..=r_end {
            let row_cells = (c1..=c_end)
                .map(|c| {
                    crate::style::format_cell_display(&mini_sheet, &mini_styles, date_system, r, c)
                        .chars()
                        .take(120)
                        .collect()
                })
                .collect();
            rows.push(row_cells);
        }
        out_sheets.push(SheetPreviewData {
            name: raw.name,
            start_row: r1 + 1,
            headers,
            rows,
        });
    }

    Ok(Some(out_sheets))
}

fn parse_preview_err_kind(s: &str) -> crate::formula::ErrKind {
    use crate::formula::ErrKind;
    match s.trim() {
        "#NULL!" => ErrKind::Null,
        "#DIV/0!" => ErrKind::Div0,
        "#VALUE!" => ErrKind::Value,
        "#REF!" => ErrKind::Ref,
        "#NAME?" => ErrKind::Name,
        "#NUM!" => ErrKind::Num,
        "#N/A" => ErrKind::Na,
        "#SPILL!" => ErrKind::Spill,
        "#CALC!" => ErrKind::Calc,
        "#FIELD!" => ErrKind::Field,
        _ => ErrKind::Value,
    }
}

fn parse_preview_xf_formats(styles_xml: &str) -> Vec<String> {
    let Ok(doc) = roxmltree::Document::parse(styles_xml) else {
        return Vec::new();
    };
    let root = doc.root_element();
    let mut custom: HashMap<u32, String> = HashMap::new();
    if let Some(nf_node) = root.children().find(|n| n.has_tag_name("numFmts")) {
        for nf in nf_node.children().filter(|n| n.has_tag_name("numFmt")) {
            if let (Some(id), Some(code)) = (
                nf.unqualified_attr("numFmtId").and_then(|s| s.parse::<u32>().ok()),
                nf.unqualified_attr("formatCode"),
            ) {
                custom.insert(id, code.to_owned());
            }
        }
    }
    let mut out = Vec::new();
    if let Some(xfs) = root.children().find(|n| n.has_tag_name("cellXfs")) {
        for xf in xfs.children().filter(|n| n.has_tag_name("xf")) {
            let id = xf
                .unqualified_attr("numFmtId")
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(0);
            let code = custom
                .get(&id)
                .cloned()
                .or_else(|| {
                    u16::try_from(id)
                        .ok()
                        .and_then(crate::xls_style::builtin_format)
                        .map(str::to_owned)
                })
                .unwrap_or_default();
            out.push(code);
        }
    }
    out
}

#[cfg(test)]
mod perf_w3_tests {
    use super::*;
    use crate::model::{Cell, Value, Workbook};

    #[test]
    fn legacy_snap_without_meta_index_and_fast_header_parser_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let vault = Vault::open(tmp.path().join("vault")).unwrap();
        let src = tmp.path().join("legacy_compat.xlsx");

        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Text("LegacyCompat".into()), formula: None });
        crate::xlsx::save_atomic(&src, &wb).unwrap();

        let tricky_note = "note with {\"braces\": \"escaped \\\"}\\\" inside\"} & 中文".to_owned();
        let first = vault
            .capture_file(CaptureFileRequest {
                source_path: src.clone(),
                doc_key: DocKey::Path(normalize_doc_path(&src)),
                title: "legacy_compat.xlsx".into(),
                original_path: Some(src.clone()),
                ext: Some("xlsx".into()),
                trigger: BackupTrigger::Manual,
                note: tricky_note.clone(),
                is_unsigned_draft: false,
                load_incomplete: false,
                sheet_names: vec!["Sheet1".into()],
            })
            .unwrap()
            .meta()
            .clone();

        // Delete `.meta-index.json` to simulate a pre-Wave-3 legacy vault directory on disk.
        let index_path = vault.meta_index_path(&first.doc_id).unwrap();
        assert!(index_path.is_file(), "capture must populate .meta-index.json");
        fs::remove_file(&index_path).unwrap();
        assert!(!index_path.exists());

        // Fast prefix parser must decode `"meta"` accurately even with braces/quotes inside strings.
        let snap_path = vault.snap_path(&first.doc_id, &first.snap_id).unwrap();
        let fast_meta = read_manifest_meta_fast(&snap_path).unwrap();
        assert_eq!(fast_meta.snap_id, first.snap_id);
        assert_eq!(fast_meta.note, tricky_note);

        // Re-order keys in the `.snap` file (`payload` BEFORE `meta`) to simulate a non-standard
        // legacy JSON layout and confirm seamless fallback to full `read_manifest`.
        let raw_manifest = read_manifest(&snap_path).unwrap();
        let reordered = format!(
            "{{\"payload\":{},\"meta\":{},\"version\":{}}}",
            serde_json::to_string(&raw_manifest.payload).unwrap(),
            serde_json::to_string(&raw_manifest.meta).unwrap(),
            raw_manifest.version
        );
        fs::write(&snap_path, reordered).unwrap();
        let fallback_meta = read_manifest_meta_fast(&snap_path).unwrap();
        assert_eq!(fallback_meta.snap_id, first.snap_id);
        assert_eq!(fallback_meta.note, tricky_note);

        // `list_snapshots` reads legacy `.snap` without `.meta-index.json` (read-only, no disk write),
        // and a subsequent mutating call rebuilds `.meta-index.json` transparently; restore/verify succeed.
        let listed = vault.list_snapshots(&first.doc_id).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].note, tricky_note);
        let _ = vault
            .set_pinned(&first.doc_id, &first.snap_id, false)
            .unwrap();
        assert!(index_path.is_file(), "mutating call must rebuild .meta-index.json");

        let report = vault.verify_snapshot(&first.doc_id, &first.snap_id).unwrap();
        assert!(report.ok);
        let restored = vault.materialize_to_temp(&first.doc_id, &first.snap_id).unwrap();
        let re_wb = crate::xlsx::load(restored.path()).unwrap();
        assert_eq!(re_wb.sheets[0].value(0, 0), Value::Text("LegacyCompat".into()));
    }

    #[test]
    fn set_note_and_set_pinned_same_length_invalidate_meta_index() {
        let tmp = tempfile::tempdir().unwrap();
        let vault = Vault::open(tmp.path().join("vault")).unwrap();
        let src = tmp.path().join("note_pin.bin");
        fs::write(&src, b"payload-for-note-and-pin-test").unwrap();

        let snap = vault
            .capture_file(CaptureFileRequest {
                source_path: src.clone(),
                doc_key: DocKey::Path(normalize_doc_path(&src)),
                title: "note_pin.bin".into(),
                original_path: Some(src.clone()),
                ext: Some("bin".into()),
                trigger: BackupTrigger::Manual,
                note: "AAAA".into(),
                is_unsigned_draft: false,
                load_incomplete: false,
                sheet_names: Vec::new(),
            })
            .unwrap()
            .meta()
            .clone();

        // Same-length note update within the same filesystem timestamp tick must not hit stale cache.
        let updated_note = vault
            .set_note(&snap.doc_id, &snap.snap_id, "BBBB".into())
            .unwrap();
        assert_eq!(updated_note.note, "BBBB");
        let listed = vault.list_snapshots(&snap.doc_id).unwrap();
        assert_eq!(listed[0].note, "BBBB");
        assert_eq!(
            vault.get_snapshot_meta(&snap.doc_id, &snap.snap_id).unwrap().note,
            "BBBB"
        );

        let pinned = vault.set_pinned(&snap.doc_id, &snap.snap_id, true).unwrap();
        assert!(pinned.pinned);
        assert!(vault.list_snapshots(&snap.doc_id).unwrap()[0].pinned);
    }

    #[test]
    fn parallel_chunk_batch_ingestion_and_intra_batch_dedup_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let vault = Vault::open(tmp.path().join("vault")).unwrap();
        let src = tmp.path().join("large_raw.bin");

        // Build > 3 MiB payload (> 48 average FastCDC chunks, exceeding CHUNK_BATCH_SIZE = 24)
        // with repeated pseudo-random blocks >= MAX_CHUNK_SIZE so FastCDC resynchronizes inside
        // each copy and hits intra-batch dedup cleanly.
        let blk_size = cdc::MAX_CHUNK_SIZE;
        let mut raw = Vec::with_capacity(14 * blk_size + 123);
        let mut s = 0x5EED_CAFE_1234_5678u64;
        let mut block_a = vec![0u8; blk_size];
        for b in &mut block_a {
            s = s.wrapping_mul(6364136223846793005).wrapping_add(1);
            *b = (s >> 33) as u8;
        }
        // Consecutive copies of `block_a` inside the first batch guarantee identical CDC chunks in the same batch.
        raw.extend_from_slice(&block_a);
        raw.extend_from_slice(&block_a);
        raw.extend_from_slice(&block_a);
        for _ in 0..11usize {
            let mut blk = vec![0u8; blk_size];
            for b in &mut blk {
                s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                *b = (s >> 33) as u8;
            }
            raw.extend_from_slice(&blk);
        }
        raw.extend_from_slice(&[0xABu8; 123]);
        fs::write(&src, &raw).unwrap();

        let snap = vault
            .capture_file(CaptureFileRequest {
                source_path: src.clone(),
                doc_key: DocKey::Path(normalize_doc_path(&src)),
                title: "large_raw.bin".into(),
                original_path: Some(src.clone()),
                ext: Some("bin".into()),
                trigger: BackupTrigger::Manual,
                note: String::new(),
                is_unsigned_draft: false,
                load_incomplete: false,
                sheet_names: Vec::new(),
            })
            .unwrap()
            .meta()
            .clone();

        assert!(snap.reused_bytes > 0, "intra-batch duplicate blocks must dedup");
        let report = vault.verify_snapshot(&snap.doc_id, &snap.snap_id).unwrap();
        assert!(report.ok, "verify_snapshot failed: {:?}", report.detail);
        assert!(
            report.checked_chunks > CHUNK_BATCH_SIZE,
            "expected > {} unique chunks to exercise multi-batch parallel sealing, got {}",
            CHUNK_BATCH_SIZE,
            report.checked_chunks
        );

        let restored = vault.materialize_to_temp(&snap.doc_id, &snap.snap_id).unwrap();
        assert_eq!(fs::read(restored.path()).unwrap(), raw);
    }

    #[test]
    fn large_autosave_skips_redundant_crc_only_when_expected_digest_matches() {
        let tmp = tempfile::tempdir().unwrap();
        let vault = Vault::open(tmp.path().join("vault")).unwrap();
        let book = tmp.path().join("autosave_large.xlsx");

        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Text("TrustedSave".into()), formula: None });
        crate::xlsx::save_atomic(&book, &wb).unwrap();

        // Inflate sheet1.xml uncompressed size >= LARGE_WORKSHEET_BYTES (2 MiB of compressible spaces)
        // so `capture_before_large_autosave` enters `validate_large_package(..., skip_full_crc)` + `RawChunks`.
        {
            let orig = fs::read(&book).unwrap();
            let mut zip = ZipArchive::new(io::Cursor::new(orig)).unwrap();
            let mut out = ZipWriter::new(io::Cursor::new(Vec::new()));
            for i in 0..zip.len() {
                let raw = zip.by_index_raw(i).unwrap();
                if raw.name().unwrap().as_ref() != "xl/worksheets/sheet1.xml" {
                    out.raw_copy_file(raw).unwrap();
                    continue;
                }
                drop(raw);
                let mut part = zip.by_index(i).unwrap();
                let part_name = part.name().unwrap().into_owned();
                out.start_file(
                    part_name,
                    SimpleFileOptions::default().compression_method(CompressionMethod::Deflated),
                )
                .unwrap();
                io::copy(&mut part, &mut out).unwrap();
                out.write_all(&vec![b' '; LARGE_WORKSHEET_BYTES as usize]).unwrap();
            }
            fs::write(&book, out.finish().unwrap().into_inner()).unwrap();
        }

        let file_bytes = fs::read(&book).unwrap();
        let digest: [u8; 32] = Sha256::digest(&file_bytes).into();

        // Trusted fast path: matching `expected` digest enters RawChunks fast path and restores bit-for-bit.
        let req = CaptureFileRequest {
            source_path: book.clone(),
            doc_key: DocKey::Path(normalize_doc_path(&book)),
            title: "autosave_large.xlsx".into(),
            original_path: Some(book.clone()),
            ext: Some("xlsx".into()),
            trigger: BackupTrigger::PreSave,
            note: String::new(),
            is_unsigned_draft: false,
            load_incomplete: false,
            sheet_names: vec!["Sheet1".into()],
        };
        let cap = vault
            .capture_before_large_autosave(req.clone(), Some(digest))
            .expect("verified digest fast path must succeed")
            .meta()
            .clone();
        let manifest = read_manifest(&vault.snap_path(&cap.doc_id, &cap.snap_id).unwrap()).unwrap();
        assert!(matches!(manifest.payload, SnapshotPayload::RawChunks { .. }));
        let restored = vault.materialize_to_temp(&cap.doc_id, &cap.snap_id).unwrap();
        assert_eq!(fs::read(restored.path()).unwrap(), file_bytes);

        // Untrusted / mismatched `expected` digest on a corrupted ZIP must NOT skip CRC and must fail closed!
        let book2 = tmp.path().join("autosave_corrupt.xlsx");
        {
            let mut zip = ZipArchive::new(io::Cursor::new(&file_bytes)).unwrap();
            let mut out = ZipWriter::new(io::Cursor::new(Vec::new()));
            for i in 0..zip.len() {
                out.raw_copy_file(zip.by_index_raw(i).unwrap()).unwrap();
            }
            out.start_file(
                "xl/media/crc_probe.bin",
                SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
            )
            .unwrap();
            out.write_all(b"corrupt-me-probe-123456").unwrap();
            let mut damaged = out.finish().unwrap().into_inner();
            let off = damaged
                .windows(b"corrupt-me-probe-123456".len())
                .position(|w| w == b"corrupt-me-probe-123456")
                .unwrap();
            damaged[off] ^= 0x01;
            fs::write(&book2, damaged).unwrap();
        }
        let mut wrong = digest;
        wrong[0] ^= 0xFF;
        let req2 = CaptureFileRequest {
            source_path: book2.clone(),
            doc_key: DocKey::Path(normalize_doc_path(&book2)),
            title: "autosave_corrupt.xlsx".into(),
            original_path: Some(book2.clone()),
            ext: Some("xlsx".into()),
            trigger: BackupTrigger::PreSave,
            note: String::new(),
            is_unsigned_draft: false,
            load_incomplete: false,
            sheet_names: vec!["Sheet1".into()],
        };
        assert!(
            vault.capture_before_large_autosave(req2, Some(wrong)).is_err(),
            "mismatched expected digest must enforce full ZIP CRC check and reject corrupted ZIP"
        );
    }

    #[test]
    fn rekey_path_migrates_snapshots_and_handles_case_only_rename() {
        let tmp = tempfile::tempdir().unwrap();
        let vault = Vault::open(tmp.path().join("vault")).unwrap();
        let old_path = tmp.path().join("ledger_old.xlsx");
        let new_path = tmp.path().join("ledger_new.xlsx");
        let case_path = tmp.path().join("Ledger_New.xlsx");

        let mut wb = Workbook::new_blank();
        wb.sheet_mut(0)
            .set(0, 0, Cell { value: Value::Text("备份验证".into()), formula: None });
        crate::xlsx::save_atomic(&old_path, &wb).unwrap();

        let cap = vault
            .capture_workbook(
                &wb,
                CaptureWorkbookRequest {
                    doc_key: DocKey::Path(normalize_doc_path(&old_path)),
                    title: "ledger_old.xlsx".into(),
                    original_path: Some(old_path.clone()),
                    ext: Some("xlsx".into()),
                    trigger: BackupTrigger::Manual,
                    note: String::new(),
                },
            )
            .unwrap();
        let old_id = cap.meta().doc_id.clone();

        let migrated_id = vault
            .rekey_path(&old_path, &new_path, "ledger_new.xlsx")
            .unwrap()
            .expect("must migrate snapshot to renamed path");
        assert_ne!(migrated_id, old_id);
        assert!(vault.list_snapshots(&old_id).unwrap().is_empty());
        let snaps = vault.list_snapshots(&migrated_id).unwrap();
        assert_eq!(snaps.len(), 1);
        assert_eq!(snaps[0].title, "ledger_new.xlsx");

        let updated_id = vault
            .rekey_path(&new_path, &case_path, "Ledger_New.xlsx")
            .unwrap()
            .expect("case-only rename must update snapshot metadata in place");
        let snaps2 = vault.list_snapshots(&updated_id).unwrap();
        assert_eq!(snaps2.len(), 1);
        assert_eq!(snaps2[0].title, "Ledger_New.xlsx");
        assert_eq!(
            snaps2[0].original_path.as_deref(),
            Some(case_path.to_string_lossy().as_ref())
        );
    }

    #[test]
    fn presave_nonblocking_returns_busy_promptly_when_gc_or_doc_lock_held() {
        let tmp = tempfile::tempdir().unwrap();
        let vault = Vault::open(tmp.path().join("vault")).unwrap();
        let path = tmp.path().join("locked_presave.xlsx");

        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Text("V1".into()), formula: None });
        crate::xlsx::save_atomic(&path, &wb).unwrap();
        let bytes = fs::read(&path).unwrap();
        let digest: [u8; 32] = Sha256::digest(&bytes).into();
        let doc_id = doc_id_for_path(&path);

        let make_req = || CaptureFileRequest {
            source_path: path.clone(),
            doc_key: DocKey::Path(normalize_doc_path(&path)),
            title: "locked_presave.xlsx".into(),
            original_path: Some(path.clone()),
            ext: Some("xlsx".into()),
            trigger: BackupTrigger::PreSave,
            note: String::new(),
            is_unsigned_draft: false,
            load_incomplete: false,
            sheet_names: vec!["Sheet1".into()],
        };

        // 1. Exclusive gc.lock held (e.g. retention GC running) -> non-blocking PreSave returns Busy promptly.
        let gc_guard = vault.gc_lock_exclusive().unwrap();
        let t0 = std::time::Instant::now();
        let res_large = vault.capture_before_large_autosave(make_req(), Some(digest));
        let res_auto = vault.capture_before_autosave_if_needed(make_req(), Some(digest), false, false);
        assert!(
            t0.elapsed() < std::time::Duration::from_millis(500),
            "non-blocking PreSave must not stall behind exclusive gc.lock"
        );
        assert!(matches!(res_large, Err(VaultError::Busy)));
        assert!(matches!(res_auto, Err(VaultError::Busy)));
        drop(gc_guard);

        // 2. Per-doc lock held (e.g. PostSave actively capturing this doc) -> returns Busy promptly.
        let doc_guard = vault.doc_lock(&doc_id).unwrap();
        let t1 = std::time::Instant::now();
        let res_doc = vault.capture_before_large_autosave(make_req(), Some(digest));
        assert!(t1.elapsed() < std::time::Duration::from_millis(500));
        assert!(matches!(res_doc, Err(VaultError::Busy)));
        drop(doc_guard);

        // 3. Once locks are released, initial PreSave succeeds.
        let first = vault
            .capture_before_large_autosave(make_req(), Some(digest))
            .unwrap();
        assert!(first.is_created());

        // 4. Subsequent autosave matching own prior save skips synchronous PreSave without reading source.
        fs::remove_file(&path).unwrap();
        let mut fake_next_digest = digest;
        fake_next_digest[0] ^= 0x55;
        let skipped = vault
            .capture_before_autosave_if_needed(make_req(), Some(fake_next_digest), true, true)
            .expect("own_prior_save with existing snapshot must skip without opening source path");
        assert!(!skipped.is_created());
        assert_eq!(skipped.meta().snap_id, first.meta().snap_id);
    }

    #[test]
    fn background_and_autosave_captures_bound_chunk_worker_parallelism() {
        assert_eq!(chunk_worker_cap(BackupTrigger::Manual, false), MANUAL_CHUNK_WORKERS);
        assert!(chunk_worker_cap(BackupTrigger::PostSave, true) <= BACKGROUND_CHUNK_WORKERS);
        assert!(chunk_worker_cap(BackupTrigger::PreSave, true) <= BACKGROUND_CHUNK_WORKERS);
        assert!(chunk_worker_cap(BackupTrigger::TimedIncremental, false) <= BACKGROUND_CHUNK_WORKERS);
        assert!(chunk_worker_cap(BackupTrigger::AutoRecover, false) <= BACKGROUND_CHUNK_WORKERS);

        let tmp = tempfile::tempdir().unwrap();
        let vault = Vault::open(tmp.path().join("vault")).unwrap();
        let raw_path = tmp.path().join("bg_workers.bin");

        // Build > 2 MiB pseudo-random payload to trigger multi-batch `put_chunk_batch`.
        let mut data = vec![0u8; 2 * 1024 * 1024 + 4096];
        let mut s = 0x1234_5678_9ABC_DEF0u64;
        for b in &mut data {
            s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            *b = (s >> 33) as u8;
        }
        fs::write(&raw_path, &data).unwrap();

        MAX_CHUNK_BATCH_WORKERS.with(|cell| cell.set(0));
        let out = vault
            .capture_file_low_cpu(CaptureFileRequest {
                source_path: raw_path.clone(),
                doc_key: DocKey::Path(normalize_doc_path(&raw_path)),
                title: "bg_workers.bin".into(),
                original_path: Some(raw_path.clone()),
                ext: Some("bin".into()),
                trigger: BackupTrigger::PostSave,
                note: String::new(),
                is_unsigned_draft: false,
                load_incomplete: false,
                sheet_names: Vec::new(),
            })
            .unwrap();
        let used_workers = MAX_CHUNK_BATCH_WORKERS.with(|cell| cell.get());
        assert!(
            (1..=BACKGROUND_CHUNK_WORKERS).contains(&used_workers),
            "low-CPU background capture must cap chunk workers to <= {}, got {}",
            BACKGROUND_CHUNK_WORKERS,
            used_workers
        );
        let mat = vault
            .materialize_to_temp(&out.meta().doc_id, &out.meta().snap_id)
            .unwrap();
        assert_eq!(fs::read(mat.path()).unwrap(), data);

        // Verify `capture_workbook_owned` with low_cpu=true roundtrips faithfully.
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Text("LowCpuBook".into()), formula: None });
        let wb_out = vault
            .capture_workbook_owned(
                wb,
                CaptureWorkbookRequest {
                    doc_key: DocKey::Untitled("low-cpu-wb".into()),
                    title: "low_cpu.xlsx".into(),
                    original_path: None,
                    ext: Some("xlsx".into()),
                    trigger: BackupTrigger::TimedIncremental,
                    note: String::new(),
                },
                true,
            )
            .unwrap();
        let wb_mat = vault
            .materialize_to_temp(&wb_out.meta().doc_id, &wb_out.meta().snap_id)
            .unwrap();
        let loaded = crate::xlsx::load(wb_mat.path()).unwrap();
        assert_eq!(loaded.sheets[0].value(0, 0), Value::Text("LowCpuBook".into()));
    }

    #[test]
    fn capture_post_save_reads_local_retained_copy_and_falls_back_on_mismatch() {
        let tmp = tempfile::tempdir().unwrap();
        let vault = Vault::open(tmp.path().join("vault")).unwrap();
        let real_path = tmp.path().join("smb_share_book.xlsx");

        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Text("RetainedV1".into()), formula: None });
        crate::xlsx::save_atomic(&real_path, &wb).unwrap();
        wb = crate::xlsx::load(&real_path).unwrap();
        wb.sheets[0].set(0, 0, Cell { value: Value::Text("RetainedV2".into()), formula: None });
        let receipt = crate::xlsx::save_atomic_with_receipt(&real_path, &wb).unwrap();
        receipt.adopt_document(&mut wb, &real_path, true);

        let local_src = local_package_source_for_path(&wb, &real_path)
            .expect("saved OOXML workbook must expose local retained copy");
        let saved_bytes = fs::read(&real_path).unwrap();

        // Remove `real_path` to prove `capture_post_save` reads exclusively from local NVMe `%TEMP%`.
        fs::remove_file(&real_path).unwrap();
        let req = CaptureFileRequest {
            source_path: real_path.clone(),
            doc_key: DocKey::Path(normalize_doc_path(&real_path)),
            title: "smb_share_book.xlsx".into(),
            original_path: Some(real_path.clone()),
            ext: Some("xlsx".into()),
            trigger: BackupTrigger::PostSave,
            note: String::new(),
            is_unsigned_draft: false,
            load_incomplete: false,
            sheet_names: Vec::new(),
        };
        let cap = vault
            .capture_post_save(req.clone(), Some(&local_src), true)
            .expect("capture_post_save must read from LocalPackageSource without touching real_path");
        assert!(cap.is_created());
        assert_eq!(cap.meta().doc_id, doc_id_for_path(&real_path));
        assert_eq!(
            cap.meta().original_path.as_deref(),
            Some(real_path.to_string_lossy().as_ref())
        );
        let mat = vault
            .materialize_to_temp(&cap.meta().doc_id, &cap.meta().snap_id)
            .unwrap();
        let reloaded = crate::xlsx::load(mat.path()).unwrap();
        assert_eq!(reloaded.sheets[0].value(0, 0), Value::Text("RetainedV2".into()));

        // Verify fallback when local copy digest mismatches: restore `real_path` with V3 and pass wrong local copy.
        let mut wb3 = Workbook::new_blank();
        wb3.sheets[0].set(0, 0, Cell { value: Value::Text("FallbackV3".into()), formula: None });
        crate::xlsx::save_atomic(&real_path, &wb3).unwrap();
        let bad_local_path = tmp.path().join("bad_local.xlsx");
        fs::write(&bad_local_path, &saved_bytes).unwrap();
        let mut wrong_digest = local_src.digest();
        wrong_digest[0] ^= 0xFF;
        let bad_src = LocalPackageSource::from_borrowed_path(bad_local_path, wrong_digest);
        let fallback_cap = vault
            .capture_post_save(req, Some(&bad_src), true)
            .expect("digest mismatch on local copy must fall back cleanly to real_path");
        assert!(fallback_cap.is_created());
        let mat3 = vault
            .materialize_to_temp(&fallback_cap.meta().doc_id, &fallback_cap.meta().snap_id)
            .unwrap();
        assert_eq!(
            crate::xlsx::load(mat3.path()).unwrap().sheets[0].value(0, 0),
            Value::Text("FallbackV3".into())
        );
    }

    #[test]
    fn needs_retention_stops_looping_when_only_pinned_snapshots_exceed_quota() {
        let tmp = tempfile::tempdir().unwrap();
        let vault = Vault::open(tmp.path().join("vault")).unwrap();
        let src = tmp.path().join("pinned_big.bin");
        fs::write(&src, vec![0x7Au8; 64 * 1024]).unwrap();

        let snap = vault
            .capture_file(CaptureFileRequest {
                source_path: src.clone(),
                doc_key: DocKey::Path(normalize_doc_path(&src)),
                title: "pinned_big.bin".into(),
                original_path: Some(src.clone()),
                ext: Some("bin".into()),
                trigger: BackupTrigger::Manual,
                note: String::new(),
                is_unsigned_draft: false,
                load_incomplete: false,
                sheet_names: Vec::new(),
            })
            .unwrap()
            .meta()
            .clone();
        vault.set_pinned(&snap.doc_id, &snap.snap_id, true).unwrap();

        let tiny_quota = RetentionPolicy {
            max_versions_per_doc: 50,
            max_age_days: 0,
            max_total_bytes: 16,
        };
        let rep = vault.enforce_retention(&tiny_quota).unwrap();
        assert!(rep.pinned_exceeds_quota);
        assert!(
            !vault.needs_retention(&snap.doc_id, &tiny_quota, false),
            "needs_retention must not spin forever when every snapshot is pinned over quota"
        );
    }

    #[test]
    fn verify_all_dedup_verifies_shared_chunks_once_and_detects_corruption() {
        let tmp = tempfile::tempdir().unwrap();
        let vault = Vault::open(tmp.path().join("vault")).unwrap();
        let src = tmp.path().join("shared.bin");
        let base_payload: Vec<u8> = (0..(128 * 1024)).map(|i| ((i * 31 + 11) % 251) as u8).collect();

        // Capture 3 distinct snapshots sharing most chunks (only last byte differs).
        let mut metas = Vec::new();
        for v in 0..3u8 {
            let mut bytes = base_payload.clone();
            let last = bytes.len() - 1;
            bytes[last] = v;
            fs::write(&src, &bytes).unwrap();
            let meta = vault
                .capture_file(CaptureFileRequest {
                    source_path: src.clone(),
                    doc_key: DocKey::Path(normalize_doc_path(&src)),
                    title: "shared.bin".into(),
                    original_path: Some(src.clone()),
                    ext: Some("bin".into()),
                    trigger: BackupTrigger::Manual,
                    note: format!("v{v}"),
                    is_unsigned_draft: false,
                    load_incomplete: false,
                    sheet_names: Vec::new(),
                })
                .unwrap()
                .meta()
                .clone();
            metas.push(meta);
        }

        let rep = vault.verify_all_dedup().unwrap();
        assert_eq!(rep.checked_snapshots, 3);
        assert_eq!(rep.corrupted_snapshots, 0);
        assert_eq!(rep.missing_chunks, 0);
        assert_eq!(rep.corrupted_chunks, 0);
        assert!(rep.unique_chunks_verified >= 1);

        // Corrupt one stored `.chk` file and verify dedup verifier reports it cleanly.
        let mut corrupted_one = false;
        let objects = tmp.path().join("vault").join("objects");
        'outer: for b in fs::read_dir(&objects).unwrap().flatten() {
            if !b.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            for f in fs::read_dir(b.path()).unwrap().flatten() {
                if f.path().extension().is_some_and(|e| e == "chk") {
                    let mut raw = fs::read(f.path()).unwrap();
                    let mid = raw.len() / 2;
                    raw[mid] ^= 0x5A;
                    fs::write(f.path(), &raw).unwrap();
                    corrupted_one = true;
                    break 'outer;
                }
            }
        }
        assert!(corrupted_one);
        let rep2 = vault.verify_all_dedup().unwrap();
        assert_eq!(rep2.checked_snapshots, 3);
        assert_eq!(rep2.corrupted_chunks, 1);
        assert!(rep2.corrupted_snapshots >= 1);
    }

    #[test]
    fn preview_ooxml_file_streams_bounded_rows_with_dates_and_sst() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("preview_sample.xlsx");
        let mut wb = Workbook::new_blank();
        let date_sid = wb.styles.intern(crate::style::CellStyle {
            format: "yyyy-mm-dd".into(),
            ..Default::default()
        });
        let amt_sid = wb.styles.intern(crate::style::CellStyle {
            format: "#,##0.00".into(),
            ..Default::default()
        });
        {
            let sh = &mut wb.sheets[0];
            sh.name = "总账".into();
            sh.set(0, 0, Cell { value: Value::Text("日期".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("金额".into()), formula: None });
            sh.set(0, 2, Cell { value: Value::Text("摘要".into()), formula: None });
            for r in 1..200u32 {
                sh.set(r, 0, Cell { value: Value::Number(45292.0 + r as f64), formula: None });
                sh.set_style(r, 0, date_sid);
                sh.set(r, 1, Cell { value: Value::Number(1234.5 + r as f64), formula: None });
                sh.set_style(r, 1, amt_sid);
                sh.set(r, 2, Cell { value: Value::Text(format!("凭证-{r}").into()), formula: None });
            }
        }
        let mut sh2 = crate::model::Sheet::new("汇总");
        sh2.set(0, 0, Cell { value: Value::Bool(true), formula: None });
        sh2.set(0, 1, Cell { value: Value::Error(crate::formula::ErrKind::Div0), formula: None });
        wb.sheets.push(sh2);
        crate::xlsx::save(&path, &wb).unwrap();

        let fast = preview_ooxml_file(&path, None, 6, 5)
            .unwrap()
            .expect("unencrypted xlsx must use streaming OOXML preview");
        assert_eq!(fast.len(), 2);
        assert_eq!(fast[0].name, "总账");
        assert_eq!(fast[0].rows.len(), 6);
        assert_eq!(fast[0].rows[0], vec!["日期", "金额", "摘要"]);
        assert_eq!(fast[0].rows[1][0], wb.display_cell(0, 1, 0));
        assert_eq!(fast[0].rows[1][1], wb.display_cell(0, 1, 1));
        assert_eq!(fast[0].rows[1][2], "凭证-1");
        assert_eq!(fast[1].name, "汇总");
        assert_eq!(fast[1].rows[0], vec!["TRUE", "#DIV/0!"]);
    }

    #[test]
    fn preview_ooxml_window_reads_only_final_shared_strings() {
        // Observe actual reads in the stored SST part, excluding the ZIP directory.
        struct SstReads<'a> {
            source: io::Cursor<Vec<u8>>,
            span: Range<u64>,
            count: &'a std::cell::Cell<u64>,
        }
        impl Read for SstReads<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let start = self.source.position().max(self.span.start);
                let n = self.source.read(buf)?;
                let end = self.source.position().min(self.span.end);
                self.count.set(self.count.get() + end.saturating_sub(start));
                Ok(n)
            }
        }
        impl Seek for SstReads<'_> {
            fn seek(&mut self, pos: io::SeekFrom) -> io::Result<u64> {
                self.source.seek(pos)
            }
        }

        let body = "x".repeat(4096);
        let items = (0..256).map(|i| format!("<si><t>n{i}-{body}</t></si>")).collect::<String>();
        let sst = format!("<sst>{items}</sst>");
        let read = |rows: &str| {
            let ws = format!("<worksheet><sheetData>{rows}</sheetData></worksheet>");
            let mut out = ZipWriter::new(io::Cursor::new(Vec::new()));
            let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
            for (part, text) in [
                ("xl/workbook.xml", r#"<workbook><sheets><sheet name="S"/></sheets></workbook>"#),
                ("xl/worksheets/sheet1.xml", ws.as_str()),
                ("xl/sharedStrings.xml", sst.as_str()),
            ] {
                out.start_file(part, opts).unwrap();
                out.write_all(text.as_bytes()).unwrap();
            }
            let bytes = out.finish().unwrap().into_inner();
            let mut archive = ZipArchive::new(io::Cursor::new(&bytes)).unwrap();
            let start = archive.by_name("xl/sharedStrings.xml").unwrap().data_start().unwrap();
            drop(archive);
            let count = std::cell::Cell::new(0);
            let mut archive = ZipArchive::new(SstReads {
                source: io::Cursor::new(bytes),
                span: start..start + sst.len() as u64,
                count: &count,
            }).unwrap();
            count.set(0);
            let mut sheets = preview_ooxml_zip(&mut archive, 6, 5).unwrap().unwrap();
            (sheets.remove(0), count.get())
        };
        for width in [5, 64, 256] {
            let cells = (0..width).map(|i| {
                let col = crate::model::col_label(i);
                format!(r#"<c r="{col}1" t="s"><v>{i}</v></c>"#)
            }).collect::<String>();
            let (view, bytes) = read(&format!(r#"<row r="1">{cells}</row>"#));
            assert_eq!(view.headers, ["A", "B", "C", "D", "E"]);
            assert_eq!(view.rows[0].iter().map(String::len).sum::<usize>(), 600);
            assert!(view.rows[0][4].starts_with("n4-"));
            assert!((1..=64 * 1024).contains(&bytes), "width={width} SST={bytes}");
        }
        let (view, bytes) = read(concat!(
            r#"<row r="9"><c r="F9" t="s"><v>4</v></c><c r="K9" t="s"><v>255</v></c></row>"#,
            r#"<row r="11"><c r="C11" t="inlineStr"><is><t>左&amp;右</t></is></c></row>"#,
            r#"<row r="14"><c r="J14" t="inlineStr"><is><t>外</t></is></c></row>"#,
            r#"<row r="15"><c r="B15" t="s"><v>255</v></c></row>"#,
        ));
        assert_eq!(view.start_row, 9);
        assert_eq!(view.headers, ["C", "D", "E", "F", "G"]);
        assert_eq!(view.rows.len(), 6);
        assert!(view.rows[0][3].starts_with("n4-"));
        assert_eq!(view.rows[2][0], "左&右");
        assert!(view.rows[5].iter().all(String::is_empty));
        assert!((1..=64 * 1024).contains(&bytes));
        let (view, bytes) = read(concat!(
            r#"<row r="1"><c r="K1" t="s"><v>255</v></c></row>"#,
            r#"<row r="2"><c r="A2"><v>1</v></c></row>"#,
        ));
        assert_eq!(bytes, 0, "late left edge evicted the only SST reference");
        assert_eq!(view.rows.len(), 2);
        assert!(view.rows[0].iter().all(String::is_empty));
        assert_eq!(view.rows[1][0], "1");
        let (view, bytes) = read(r#"<row r="1"><c r="K1" t="s"><v>255</v></c></row>"#);
        assert!(view.rows[0][0].starts_with("n255-"));
        assert!(bytes > 1024 * 1024, "a visible late reference still requires a scan");
    }

    #[test]
    fn preview_ooxml_file_skips_cells_with_out_of_range_refs() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("bad_ref.xlsx");
        let sheet = r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData><row r="1"><c r="A1"><v>1</v></c><c r="XFE1"><v>99</v></c><c r="A4294967297"><v>98</v></c><c><v>2</v></c></row></sheetData></worksheet>"#;
        let source = tmp.path().join("ok.xlsx");
        crate::xlsx::save(&source, &Workbook::new_blank()).unwrap();
        let mut zin = zip::ZipArchive::new(std::fs::File::open(&source).unwrap()).unwrap();
        let mut zout = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
        for i in 0..zin.len() {
            let mut entry = zin.by_index(i).unwrap();
            let name = entry.name().unwrap().into_owned();
            let mut body = Vec::new();
            entry.read_to_end(&mut body).unwrap();
            if name.starts_with("xl/worksheets/sheet") {
                body = sheet.as_bytes().to_vec();
            }
            zout.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
            zout.write_all(&body).unwrap();
        }
        zout.finish().unwrap();

        let preview = preview_ooxml_file(&path, None, 6, 5).unwrap().unwrap();
        assert_eq!(preview[0].rows[0], vec!["1", "2"]);
    }

    #[test]
    fn normalize_doc_path_and_doc_id_unify_nfc_and_nfd_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let nfc = tmp.path().join("財務部").join("レポート_が_Café.xlsx");
        let nfd = tmp.path().join("財務部").join("レホ\u{309A}ート_か\u{3099}_Cafe\u{0301}.xlsx");
        assert_eq!(normalize_doc_path(&nfc), normalize_doc_path(&nfd));
        assert_eq!(doc_id_for_path(&nfc), doc_id_for_path(&nfd));
    }

    #[test]
    fn c1_vault_rejects_host_open_password_without_local_password() {
        let tmp = tempfile::tempdir().unwrap();
        let vault = Vault::open(tmp.path().join("vault")).unwrap();
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Text("机密协作表".into()), formula: None });
        wb.host_has_open_password = true;
        wb.encryption = None;
        assert!(wb.password_protected());
        assert!(wb.lacks_local_open_password());

        let make_req = || CaptureWorkbookRequest {
            doc_key: DocKey::Untitled("host-pw-guest-1".into()),
            title: "机密协作表".into(),
            original_path: None,
            ext: Some("xlsx".into()),
            trigger: BackupTrigger::Manual,
            note: String::new(),
        };

        let err1 = vault
            .capture_workbook(&wb, make_req())
            .expect_err("capture_workbook must reject host_has_open_password without local password");
        assert!(err1.to_string().contains("打开密码"), "{err1}");

        let err2 = vault
            .capture_workbook_owned(wb.clone(), make_req(), true)
            .expect_err("capture_workbook_owned must reject host_has_open_password without local password");
        assert!(err2.to_string().contains("打开密码"), "{err2}");

        assert!(
            vault.list_docs().unwrap().is_empty(),
            "rejected captures must leave zero snapshots in vault"
        );

        // Once the guest sets a local copy password, capture succeeds and stores encrypted bytes.
        wb.encryption = Some(crate::crypto::EncryptionSettings {
            password: "GuestCopy#1".into(),
            spin: 1000,
        });
        assert!(!wb.lacks_local_open_password());
        let outcome = vault.capture_workbook_owned(wb, make_req(), false).unwrap();
        assert!(outcome.meta().is_encrypted);
    }

    #[test]
    fn h2_workbook_fingerprint_tracks_open_password_spin_and_file_sharing_policy() {
        let mut wb = Workbook::new_blank();
        let fp_plain = workbook_fingerprint(&wb);

        wb.encryption = Some(crate::crypto::EncryptionSettings {
            password: "PassA#1".into(),
            spin: 1000,
        });
        let fp_pass_a = workbook_fingerprint(&wb);
        assert_ne!(fp_plain, fp_pass_a);

        wb.encryption = Some(crate::crypto::EncryptionSettings {
            password: "PassB#2".into(),
            spin: 1000,
        });
        let fp_pass_b = workbook_fingerprint(&wb);
        assert_ne!(
            fp_pass_a, fp_pass_b,
            "changing open password text must change workbook_fingerprint"
        );

        wb.encryption = Some(crate::crypto::EncryptionSettings {
            password: "PassB#2".into(),
            spin: 5000,
        });
        let fp_spin = workbook_fingerprint(&wb);
        assert_ne!(
            fp_pass_b, fp_spin,
            "changing encryption spin count must change workbook_fingerprint"
        );

        // FileSharing persistent policy fields must affect fingerprint, while runtime `authorized` must not.
        let mut sharing = crate::file_sharing::FileSharing::new(
            false,
            "Owner".into(),
            Some(crate::protection::legacy_hash("modpw1")),
        );
        wb.file_sharing = Some(sharing.clone());
        let fp_fs_locked = workbook_fingerprint(&wb);
        assert_ne!(fp_spin, fp_fs_locked);

        assert!(sharing.authorize("modpw1"));
        wb.file_sharing = Some(sharing.clone());
        assert_eq!(
            fp_fs_locked,
            workbook_fingerprint(&wb),
            "runtime-only FileSharing::authorized must not perturb workbook_fingerprint"
        );

        let mut sharing_ro = sharing.clone();
        sharing_ro.read_only_recommended = true;
        wb.file_sharing = Some(sharing_ro);
        let fp_fs_ro = workbook_fingerprint(&wb);
        assert_ne!(fp_fs_locked, fp_fs_ro);

        let mut sharing_pw2 = sharing.clone();
        sharing_pw2.set_password("modpw2");
        wb.file_sharing = Some(sharing_pw2);
        let fp_fs_pw2 = workbook_fingerprint(&wb);
        assert_ne!(fp_fs_locked, fp_fs_pw2);

        // Workbook structure/window protection changes must also change fingerprint.
        wb.protection = Some(crate::protection::WorkbookProtection::new_with_password(
            "struct1", true, false,
        ));
        let fp_prot1 = workbook_fingerprint(&wb);
        assert_ne!(fp_fs_pw2, fp_prot1);
        wb.protection = Some(crate::protection::WorkbookProtection::new_with_password(
            "struct2", true, true,
        ));
        let fp_prot2 = workbook_fingerprint(&wb);
        assert_ne!(fp_prot1, fp_prot2);
    }

    #[test]
    fn h18_verify_all_dedup_rebuilds_catalog_with_newest_snapshot_not_oldest() {
        let tmp = tempfile::tempdir().unwrap();
        let vault = Vault::open(tmp.path().join("vault")).unwrap();
        let src = tmp.path().join("ledger.xlsx");

        // Capture 3 distinct snapshots with strictly increasing timestamps and payload sizes.
        let doc_key = DocKey::Path(normalize_doc_path(&src));
        let mut captured = Vec::new();
        for i in 1..=3usize {
            let payload = vec![b'A' + (i as u8); i * 4096];
            fs::write(&src, &payload).unwrap();
            let orig = PathBuf::from(format!("D:\\财务\\季度报表-v{i}.xlsx"));
            let meta = vault
                .capture_file(CaptureFileRequest {
                    source_path: src.clone(),
                    doc_key: doc_key.clone(),
                    title: format!("季度报表-v{i}"),
                    original_path: Some(orig),
                    ext: Some("xlsx".into()),
                    trigger: BackupTrigger::Manual,
                    note: format!("v{i}"),
                    is_unsigned_draft: false,
                    load_incomplete: false,
                    sheet_names: Vec::new(),
                })
                .unwrap()
                .meta()
                .clone();
            captured.push(meta);
            std::thread::sleep(std::time::Duration::from_millis(15));
        }

        let oldest = &captured[0];
        let newest = &captured[2];
        assert_ne!(oldest.snap_id, newest.snap_id);
        assert!(newest.created_unix_ms >= oldest.created_unix_ms);
        assert_ne!(oldest.logical_bytes, newest.logical_bytes);

        let before = vault.list_docs().unwrap();
        assert_eq!(before.len(), 1);
        assert_eq!(before[0].latest_snap_id, newest.snap_id);

        let report = vault.verify_all_dedup().unwrap();
        assert_eq!(report.checked_snapshots, 3);
        assert_eq!(report.corrupted_snapshots, 0);

        let after = vault.list_docs().unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(
            after[0].latest_snap_id, newest.snap_id,
            "verify_all_dedup must record newest snapshot in rebuilt catalog, not oldest ({})",
            oldest.snap_id
        );
        assert_eq!(after[0].latest_created_unix_ms, newest.created_unix_ms);
        assert_eq!(after[0].latest_logical_bytes, newest.logical_bytes);
        assert_eq!(after[0].title, "季度报表-v3");
        assert_eq!(
            after[0].original_path.as_deref(),
            Some("D:\\财务\\季度报表-v3.xlsx")
        );
        assert_eq!(after[0].snapshot_count, 3);
    }
}

#[cfg(test)]
mod m5p2d_edits_799;
