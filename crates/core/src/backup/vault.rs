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

use catalog::{
    read_manifest, save_catalog, scan_object_disk_usage, summarize_doc, try_load_catalog,
    write_manifest_noclobber, write_manifest_replace,
};
use crypto::{open_lock_file, VaultKeys};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

const STREAM_BUF_SIZE: usize = 256 * 1024;
const CAPTURE_BUFFER_LIMIT: u64 = 16 * 1024 * 1024;
const LARGE_WORKSHEET_BYTES: u64 = 2 * 1024 * 1024;
const SMALL_PART_CDC_THRESHOLD: u64 = cdc::AVG_CHUNK_SIZE as u64;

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
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let slash = abs.to_string_lossy().replace('\\', "/");
    if cfg!(windows) {
        let lower = slash.to_lowercase();
        match lower.strip_prefix("//?/") {
            Some(rest) if rest.starts_with("unc/") => format!("//{}", &rest[4..]),
            Some(rest) => rest.to_owned(),
            None => lower,
        }
    } else {
        slash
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
    mix(&mut h, u64::from(wb.calc_manual));
    mix(&mut h, u64::from(wb.calc_pending));
    mix(&mut h, u64::from(wb.encryption.is_some()));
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
    doc.descendants()
        .filter(|n| n.is_element() && n.tag_name().name() == "sheet")
        .filter_map(|n| n.attribute("name").map(str::to_owned))
        .collect()
}

fn parse_snap_ts_us(snap_id: &str) -> u128 {
    snap_id
        .split_once('-')
        .and_then(|(ts, _)| ts.parse::<u128>().ok())
        .unwrap_or(0)
}

// Only trade part-level deduplication for a byte-exact first checkpoint when
// chunking the package will process at most half the worksheet bytes. Retain
// the ordinary ZIP content checks before publishing any object.
fn validate_large_package<R: Read + Seek>(
    zip: &mut ZipArchive<R>,
    package_bytes: u64,
) -> Result<bool, VaultError> {
    let mut worksheet_bytes = 0u64;
    for i in 0..zip.len() {
        let Ok(part) = zip.by_index_raw(i) else {
            return Ok(false);
        };
        if !matches!(
            part.compression(),
            CompressionMethod::Stored | CompressionMethod::Deflated
        ) {
            return Ok(false);
        }
        if part.name().starts_with("xl/worksheets/") && part.name().ends_with(".xml") {
            worksheet_bytes = worksheet_bytes.saturating_add(part.size());
        }
    }
    if worksheet_bytes < LARGE_WORKSHEET_BYTES || package_bytes > worksheet_bytes / 2 {
        return Ok(false);
    }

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
            return Err(VaultError::Other(format!(
                "OOXML 部件 {} 完整性校验失败，已中止备份",
                part.name()
            )));
        }
    }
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
        crate::backup::timeline::protect_directory(&root)?;
        let root = root.canonicalize()?;
        fs::create_dir_all(root.join("objects"))?;
        fs::create_dir_all(root.join("snapshots"))?;
        fs::create_dir_all(root.join("locks"))?;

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

    fn load_doc_manifests_unlocked(&self, doc_id: &str) -> Result<Vec<SnapshotManifest>, VaultError> {
        let dir = self.doc_dir(doc_id)?;
        let iter = match fs::read_dir(&dir) {
            Ok(i) => i,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(VaultError::Io(e)),
        };
        let mut out = Vec::new();
        for entry in iter.flatten() {
            let p = entry.path();
            if p.extension().is_some_and(|e| e == "snap")
                && entry.file_type().is_ok_and(|t| t.is_file())
            {
                if let Ok(manifest) = read_manifest(&p) {
                    out.push(manifest);
                }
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

    fn allocate_snap_id(&self, doc_id: &str, existing: &[SnapshotManifest]) -> String {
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
        self.capture_with_source(req, None, false, open_capture_source)
    }

    /// Capture the approved original before a conditional save. The caller must
    /// still verify this exact digest at replacement time. A hit proves only that
    /// the approved bytes have a backup, not that the path is still unchanged.
    pub fn capture_before_save(
        &self,
        req: CaptureFileRequest,
        expected: Option<[u8; 32]>,
    ) -> Result<CaptureOutcome, VaultError> {
        self.capture_with_source(req, expected, false, open_capture_source)
    }

    /// Like `capture_before_save`, with a byte-exact first checkpoint for
    /// large, highly compressed worksheets. Only opt in for automatic saves.
    pub fn capture_before_large_autosave(
        &self,
        req: CaptureFileRequest,
        expected: Option<[u8; 32]>,
    ) -> Result<CaptureOutcome, VaultError> {
        self.capture_with_source(req, expected, true, open_capture_source)
    }

    /// Stage an in-memory `Workbook` into a private temporary directory and ingest it.
    pub fn capture_workbook(
        &self,
        wb: &crate::model::Workbook,
        req: CaptureWorkbookRequest,
    ) -> Result<CaptureOutcome, VaultError> {
        let ext = req
            .ext
            .as_deref()
            .map(sanitize_ext)
            .filter(|e| e == "xlsx" || e == "xlsm")
            .or_else(|| {
                wb.path
                    .as_deref()
                    .and_then(|p| p.extension())
                    .and_then(|e| e.to_str())
                    .map(sanitize_ext)
                    .filter(|e| e == "xlsx" || e == "xlsm")
            })
            .unwrap_or_else(|| if wb.has_vba { "xlsm" } else { "xlsx" }.to_owned());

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
        let staged = scratch.path().join(format!("backup-stage.{ext}"));
        let is_unsigned_draft = wb.document_signature_source.is_some();

        crate::xlsx::save_atomic(&staged, wb)?;

        let sheet_names: Vec<String> = wb.sheets.iter().map(|s| s.name.clone()).collect();
        let file_req = CaptureFileRequest {
            source_path: staged,
            doc_key: req.doc_key,
            title: req.title,
            original_path: req.original_path,
            ext: Some(ext),
            trigger: req.trigger,
            note: req.note,
            is_unsigned_draft,
            load_incomplete: wb.load_incomplete,
            sheet_names,
        };
        let outcome = self.capture_file(file_req)?;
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

    fn capture_with_source<R: Read + Seek>(
        &self,
        req: CaptureFileRequest,
        expected: Option<[u8; 32]>,
        large_autosave: bool,
        open: impl FnOnce(&Path) -> io::Result<(R, u64)>,
    ) -> Result<CaptureOutcome, VaultError> {
        let _gc = self.gc_lock_shared()?;
        let doc_key = match req.doc_key {
            DocKey::Path(p) => DocKey::Path(normalize_doc_path(Path::new(&p))),
            DocKey::Untitled(u) => DocKey::Untitled(u),
        };
        let doc_id = doc_key.doc_id();
        let _doc_lock = self.doc_lock(&doc_id)?;

        let (mut source, source_len) = open(&req.source_path)?;
        let existing = self.load_doc_manifests_unlocked(&doc_id)?;
        let mut latest = existing
            .first()
            .filter(|m| m.meta.doc_id == doc_id && m.meta.doc_key == doc_key);
        if req.trigger == BackupTrigger::PreSave
            && let Some(expected) = expected
            && let Some(m) = latest
            && m.meta.logical_bytes == source_len
            && m.meta.file_sha256 == crate::audit::hex_encode(&expected)
            && matches!(&doc_key, DocKey::Path(p) if *p == normalize_doc_path(&req.source_path))
        {
            if self.presave_objects_available(m)? {
                return Ok(CaptureOutcome::Unchanged(m.meta.clone()));
            }
            // Also bypass both ordinary duplicate checks and parent reuse so
            // that missing objects are really ingested again.
            latest = None;
        }

        let ext = req
            .ext
            .as_deref()
            .or_else(|| req.source_path.extension().and_then(|e| e.to_str()))
            .map(sanitize_ext)
            .unwrap_or_else(|| "xlsx".to_owned());
        let ooxml_ext = matches!(ext.as_str(), "xlsx" | "xlsm" | "xltx" | "xltm");
        let first_package = large_autosave
            && req.trigger == BackupTrigger::PreSave
            && existing.is_empty()
            && ooxml_ext
            && matches!(&doc_key, DocKey::Path(p) if *p == normalize_doc_path(&req.source_path));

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

        if req.trigger.skips_identical_content()
            && let Some(latest) = latest
            && latest.meta.file_sha256 == file_sha256
        {
            return Ok(CaptureOutcome::Unchanged(latest.meta.clone()));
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
        let parent_ooxml = latest.and_then(|m| match &m.payload {
            SnapshotPayload::OoxmlParts { entries } => Some(entries.as_slice()),
            SnapshotPayload::RawChunks { .. } => None,
        });

        let mut sheet_names = req.sheet_names;
        let (payload, content_hash, added_bytes, reused_bytes, added_chunks) =
            if looks_like_zip && ooxml_ext && !is_encrypted && !is_signed {
                src_file.rewind()?;
                match self.ingest_ooxml_parts(
                    &mut src_file,
                    parent_ooxml,
                    &mut sheet_names,
                    first_package.then_some((logical_bytes, file_sha256.as_str())),
                )? {
                    Some(res) => res,
                    None => {
                        src_file.rewind()?;
                        self.ingest_raw_chunks(
                            &mut src_file,
                            !is_encrypted,
                            logical_bytes,
                            &file_sha256,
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
                )?
            };

        if req.trigger.skips_identical_content()
            && let Some(latest) = latest
            && !latest.meta.content_hash.is_empty()
            && latest.meta.content_hash == content_hash
        {
            return Ok(CaptureOutcome::Unchanged(latest.meta.clone()));
        }

        let snap_id = self.allocate_snap_id(&doc_id, &existing);
        let created_unix_ms = now_unix_ms();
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

        // Update catalog cache atomically under catalog.lock (incremental object stats, no full objects/ walk).
        self.update_catalog_for_doc(&doc_id, Some((added_chunks, added_bytes)))?;

        Ok(CaptureOutcome::Created(meta))
    }

    fn ingest_ooxml_parts(
        &self,
        src_file: &mut impl CaptureReader,
        parent_entries: Option<&[ZipPartRef]>,
        sheet_names: &mut Vec<String>,
        first_package: Option<(u64, &str)>,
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
        if let Some((len, hash)) = first_package
            && validate_large_package(&mut zip, len)?
        {
            drop(zip);
            src_file.rewind()?;
            return self.ingest_raw_chunks(src_file, false, len, hash).map(Some);
        }

        let parent_map: HashMap<&str, &ZipPartRef> = parent_entries
            .unwrap_or(&[])
            .iter()
            .map(|e| (e.name.as_str(), e))
            .collect();

        let mut entries = Vec::with_capacity(zip.len());
        let mut added_bytes = 0u64;
        let mut reused_bytes = 0u64;
        let mut added_chunks = 0usize;
        let mut raw_buf = vec![0u8; 64 * 1024];

        for i in 0..zip.len() {
            let (name, method, crc32, uncompressed_size, is_dir, raw_hint_sha256) = {
                let mut raw = match zip.by_index_raw(i) {
                    Ok(r) => r,
                    Err(_) => return Ok(None),
                };
                let method = match raw.compression() {
                    CompressionMethod::Stored => ZipEntryMethod::Stored,
                    CompressionMethod::Deflated => ZipEntryMethod::Deflated,
                    _ => return Ok(None),
                };
                let name = raw.name().to_owned();
                let crc32 = raw.crc32();
                let uncompressed_size = raw.size();
                let is_dir = raw.is_dir() || name.ends_with('/');
                let mut rh = Sha256::new();
                loop {
                    let n = raw.read(&mut raw_buf)?;
                    if n == 0 {
                        break;
                    }
                    rh.update(&raw_buf[..n]);
                }
                let raw_hint_sha256 = crate::audit::hex_encode(&rh.finalize());
                (
                    name,
                    method,
                    crc32,
                    uncompressed_size,
                    is_dir,
                    raw_hint_sha256,
                )
            };

            if is_dir {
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

            // Fast parent-reuse path: zero decompression if entry metadata + raw compressed bytes match
            // AND every referenced chunk file still exists on disk.
            if let Some(prev) = parent_map.get(name.as_str())
                && !prev.is_dir
                && prev.method == method
                && prev.crc32 == crc32
                && prev.uncompressed_size == uncompressed_size
                && prev.raw_hint_sha256 == raw_hint_sha256
                && prev.chunks.iter().all(|id| {
                    self.object_path(id)
                        .is_ok_and(|p| p.is_file())
                })
            {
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

            let try_compress = method != ZipEntryMethod::Stored && !is_incompressible_part(&name);
            let mut chunks = Vec::new();
            let mut crc_check = flate2::Crc::new();

            if uncompressed_size == 0 {
                // Empty file entry needs 0 chunks.
            } else if uncompressed_size < SMALL_PART_CDC_THRESHOLD {
                let mut entry = zip
                    .by_index(i)
                    .map_err(|e| VaultError::Other(format!("读取 OOXML 部件 {name} 失败：{e}")))?;
                let mut data = Vec::with_capacity(uncompressed_size as usize);
                entry.read_to_end(&mut data)?;
                crc_check.update(&data);
                if data.len() as u64 != uncompressed_size || crc_check.sum() != crc32 {
                    return Err(VaultError::Other(format!(
                        "OOXML 部件 {name} 完整性校验失败，已中止备份"
                    )));
                }
                let (id, added, reused) = self.put_chunk(&data, try_compress)?;
                added_bytes = added_bytes.saturating_add(added);
                reused_bytes = reused_bytes.saturating_add(reused);
                added_chunks += usize::from(added > 0);
                chunks.push(id);
            } else {
                let entry = zip
                    .by_index(i)
                    .map_err(|e| VaultError::Other(format!("读取 OOXML 部件 {name} 失败：{e}")))?;
                let total = cdc::chunk_stream(entry, |chunk| -> Result<(), VaultError> {
                    crc_check.update(chunk);
                    let (id, added, reused) = self.put_chunk(chunk, try_compress)?;
                    added_bytes = added_bytes.saturating_add(added);
                    reused_bytes = reused_bytes.saturating_add(reused);
                    added_chunks += usize::from(added > 0);
                    chunks.push(id);
                    Ok(())
                })?;
                if total != uncompressed_size || crc_check.sum() != crc32 {
                    return Err(VaultError::Other(format!(
                        "OOXML 部件 {name} 流式完整性校验失败，已中止备份"
                    )));
                }
            }

            entries.push(ZipPartRef {
                name,
                method,
                crc32,
                uncompressed_size,
                raw_hint_sha256,
                is_dir: false,
                chunks,
            });
        }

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

    fn ingest_raw_chunks(
        &self,
        src_file: &mut impl CaptureReader,
        try_compress: bool,
        expected_bytes: u64,
        expected_sha256: &str,
    ) -> Result<(SnapshotPayload, String, u64, u64, usize), VaultError> {
        let reader = BufReader::with_capacity(STREAM_BUF_SIZE, src_file);
        let mut chunks = Vec::new();
        let mut added_bytes = 0u64;
        let mut reused_bytes = 0u64;
        let mut added_chunks = 0usize;
        let mut hash = Sha256::new();

        let total = cdc::chunk_stream(reader, |chunk| -> Result<(), VaultError> {
            hash.update(chunk);
            let (id, added, reused) = self.put_chunk(chunk, try_compress)?;
            added_bytes = added_bytes.saturating_add(added);
            reused_bytes = reused_bytes.saturating_add(reused);
            added_chunks += usize::from(added > 0);
            chunks.push(id);
            Ok(())
        })?;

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
        let _cat_lock = self.catalog_lock()?;
        let Some(mut catalog) = try_load_catalog(&self.root) else {
            let rebuilt = self.build_catalog_from_disk_unlocked(false)?;
            save_catalog(&self.root, &rebuilt)?;
            return Ok(());
        };

        let snaps: Vec<SnapshotMeta> = self
            .load_doc_manifests_unlocked(doc_id)?
            .into_iter()
            .map(|m| m.meta)
            .collect();
        if let Some(summary) = summarize_doc(&snaps) {
            catalog.docs.insert(doc_id.to_owned(), summary);
        } else {
            catalog.docs.remove(doc_id);
        }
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
        catalog.updated_unix_ms = now_unix_ms();
        catalog.stats = VaultStats {
            doc_count: catalog.docs.len(),
            snapshot_count,
            pinned_count,
            total_logical_bytes,
            total_stored_bytes,
            dedup_saved_bytes: total_logical_bytes.saturating_sub(total_stored_bytes),
            object_count,
            pinned_exceeds_quota: catalog.stats.pinned_exceeds_quota,
        };
        save_catalog(&self.root, &catalog)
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
                let snaps: Vec<SnapshotMeta> = self
                    .load_doc_manifests_unlocked(&doc_id)?
                    .into_iter()
                    .map(|m| m.meta)
                    .collect();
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
        Ok(self
            .load_doc_manifests_unlocked(doc_id)?
            .into_iter()
            .map(|m| m.meta)
            .collect())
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
        Ok(read_manifest(&path)?.meta)
    }

    /// Return aggregate vault storage & deduplication statistics.
    pub fn stats(&self) -> Result<VaultStats, VaultError> {
        let _gc = self.gc_lock_shared()?;
        let catalog = self.load_or_rebuild_catalog_under_gc()?;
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
        self.update_catalog_for_doc(doc_id, Some((0, 0)))?;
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
        self.update_catalog_for_doc(doc_id, Some((0, 0)))?;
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
        if let Ok(manifest) = read_manifest(&path)
            && manifest.meta.pinned
        {
            return Err(VaultError::SnapshotPinned {
                doc_id: doc_id.to_owned(),
                snap_id: snap_id.to_owned(),
            });
        }
        fs::remove_file(&path)?;
        let doc_dir = self.doc_dir(doc_id)?;
        if self.load_doc_manifests_unlocked(doc_id)?.is_empty() {
            let _ = fs::remove_dir(&doc_dir);
        }
        self.update_catalog_for_doc(doc_id, Some((0, 0)))?;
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
        let norm_saved = normalize_doc_path(saved_path);
        let new_doc_id = doc_id_from_normalized_path(&norm_saved);
        let saved_display = saved_path.to_string_lossy().into_owned();
        let saved_ext = saved_path
            .extension()
            .and_then(|e| e.to_str())
            .map(sanitize_ext);

        let _gc = self.gc_lock_shared()?;
        // Lock the two doc buckets in lexicographical order to guarantee deadlock freedom.
        let (_lock_a, _lock_b) = if old_doc_id < new_doc_id {
            (self.doc_lock(&old_doc_id)?, self.doc_lock(&new_doc_id)?)
        } else if old_doc_id > new_doc_id {
            (self.doc_lock(&new_doc_id)?, self.doc_lock(&old_doc_id)?)
        } else {
            return Ok(None);
        };

        let old_manifests = self.load_doc_manifests_unlocked(&old_doc_id)?;
        if old_manifests.is_empty() {
            return Ok(None);
        }

        let new_doc_dir = self.doc_dir(&new_doc_id)?;
        fs::create_dir_all(&new_doc_dir)?;

        let mut migrated = 0usize;
        for mut manifest in old_manifests {
            let old_snap_path = self.snap_path(&old_doc_id, &manifest.meta.snap_id)?;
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
            let _ = fs::remove_file(&old_snap_path);
            migrated += 1;
        }

        let old_doc_dir = self.doc_dir(&old_doc_id)?;
        let _ = fs::remove_dir(&old_doc_dir);

        self.update_catalog_for_doc(&old_doc_id, Some((0, 0)))?;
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
        let manifest = read_manifest(&snap_path)?;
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

        let book = if crate::crypto::needs_password(path) {
            let Some(pw) = password else {
                return Err(VaultError::NeedsPassword);
            };
            match crate::xlsx::load_with_password(path, pw) {
                Ok(wb) => wb,
                Err(e) => {
                    let msg = format!("{e:#}");
                    if msg.contains("打开密码不正确") || msg.contains("密码不正确") {
                        return Err(VaultError::WrongPassword);
                    }
                    return Err(VaultError::Other(msg));
                }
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
        if policy.max_total_bytes > 0 && catalog.stats.total_stored_bytes > policy.max_total_bytes {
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

        let mut removed_temp_files = 0usize;
        let snaps_root = self.root.join("snapshots");
        let mut per_doc: BTreeMap<String, Vec<SnapshotManifest>> = BTreeMap::new();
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
                let mut list = Vec::new();
                if let Ok(files) = fs::read_dir(entry.path()) {
                    for f in files.flatten() {
                        let p = f.path();
                        let fname = f.file_name().to_string_lossy().into_owned();
                        if fname.starts_with(".snap.tmp-") || fname.ends_with(".tmp") {
                            if fs::remove_file(&p).is_ok() {
                                removed_temp_files += 1;
                            }
                            continue;
                        }
                        if p.extension().is_some_and(|e| e == "snap")
                            && let Ok(manifest) = read_manifest(&p)
                        {
                            list.push(manifest);
                        }
                    }
                }
                list.sort_by(|a, b| {
                    b.meta
                        .created_unix_ms
                        .cmp(&a.meta.created_unix_ms)
                        .then_with(|| b.meta.snap_id.cmp(&a.meta.snap_id))
                });
                if !list.is_empty() {
                    per_doc.insert(doc_id, list);
                } else {
                    let _ = fs::remove_dir(entry.path());
                }
            }
        }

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
            let mut unpinned_candidates: Vec<(u64, String, String, HashSet<String>)> = Vec::new();
            for (doc_id, list) in &per_doc {
                for manifest in list {
                    let unique = manifest.payload.unique_chunks();
                    for id in &unique {
                        *refcounts.entry(id.clone()).or_insert(0) += 1;
                    }
                    if !manifest.meta.pinned {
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
                } else if fs::remove_file(&p).is_ok() {
                    removed_chunks += 1;
                    freed_bytes = freed_bytes.saturating_add(len);
                }
            }
        } else {
            let mut live_chunks: HashSet<String> = HashSet::new();
            for list in per_doc.values() {
                for manifest in list {
                    manifest.payload.for_each_chunk(|id| {
                        live_chunks.insert(id.to_owned());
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
                if let Ok(d) = self.doc_dir(&doc_id) {
                    let _ = fs::remove_dir(&d);
                }
                continue;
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
        if policy.max_total_bytes > 0 && remaining_stored_bytes > policy.max_total_bytes {
            pinned_exceeds_quota = true;
        }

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
        let mut removed_temp_files = 0usize;

        // Step 1: Mark all chunks referenced by surviving manifests, and clean orphan snapshot temps.
        let snaps_root = self.root.join("snapshots");
        if let Ok(doc_dirs) = fs::read_dir(&snaps_root) {
            for doc_entry in doc_dirs.flatten() {
                if !doc_entry.file_type().is_ok_and(|t| t.is_dir()) {
                    continue;
                }
                let doc_path = doc_entry.path();
                if let Ok(files) = fs::read_dir(&doc_path) {
                    for f in files.flatten() {
                        let p = f.path();
                        let fname = f.file_name().to_string_lossy().into_owned();
                        if fname.starts_with(".snap.tmp-") || fname.ends_with(".tmp") {
                            if fs::remove_file(&p).is_ok() {
                                removed_temp_files += 1;
                            }
                            continue;
                        }
                        if p.extension().is_some_and(|e| e == "snap")
                            && let Ok(manifest) = read_manifest(&p)
                        {
                            manifest.payload.for_each_chunk(|id| {
                                live_chunks.insert(id.to_owned());
                            });
                        }
                    }
                }
            }
        }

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
