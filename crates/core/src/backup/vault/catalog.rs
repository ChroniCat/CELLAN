//! Data models and catalog persistence for the Local Incremental Backup Vault.

use super::crypto::write_file_atomic_replace;
use super::VaultError;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

pub const CATALOG_VERSION: u32 = 1;
pub const MANIFEST_VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum DocKey {
    Path(String),
    Untitled(String),
}

impl DocKey {
    pub fn is_untitled(&self) -> bool {
        matches!(self, Self::Untitled(_))
    }

    pub fn doc_id(&self) -> String {
        match self {
            Self::Path(norm) => super::doc_id_from_normalized_path(norm),
            Self::Untitled(uid) => super::doc_id_for_untitled(uid),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackupTrigger {
    Manual,
    TimedIncremental,
    PreSave,
    PostSave,
    PreRestore,
    AutoRecover,
}

impl BackupTrigger {
    /// Automatic triggers skip creating a duplicate snapshot when content is identical.
    /// Explicit user checkpoints (`Manual`) and safety checkpoints (`PreRestore`) always record.
    pub fn skips_identical_content(self) -> bool {
        matches!(
            self,
            Self::TimedIncremental | Self::PreSave | Self::PostSave | Self::AutoRecover
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotMeta {
    pub snap_id: String,
    pub doc_id: String,
    pub doc_key: DocKey,
    pub title: String,
    #[serde(default)]
    pub original_path: Option<String>,
    /// Missing in pre-split archives. Previous rename code applied NFC
    /// even when it no longer described the actual on-disk spelling.
    #[serde(default)]
    pub path_spelling_recorded: bool,
    pub ext: String,
    pub trigger: BackupTrigger,
    pub created_unix_ms: u64,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub note: String,
    pub file_sha256: String,
    #[serde(default)]
    pub content_hash: String,
    pub logical_bytes: u64,
    pub added_bytes: u64,
    pub reused_bytes: u64,
    #[serde(default)]
    pub is_encrypted: bool,
    #[serde(default)]
    pub is_signed: bool,
    #[serde(default)]
    pub is_unsigned_draft: bool,
    #[serde(default)]
    pub load_incomplete: bool,
    #[serde(default)]
    pub sheet_count: usize,
    #[serde(default)]
    pub sheet_names: Vec<String>,
}

impl SnapshotMeta {
    /// Older normalized paths may describe either of two physical files.
    /// These snapshots can still be opened as detached copies or exported.
    pub fn requires_copy_for_path(&self) -> bool {
        if !cfg!(windows) || self.doc_key.is_untitled() || self.path_spelling_recorded {
            return false;
        }
        let DocKey::Path(key) = &self.doc_key else { return false; };
        let name = self.original_path.as_deref().unwrap_or(key);
        let ambiguous = |s: &str| !s.is_ascii() &&
            (crate::path_norm::normalize_nfc(s) != s || crate::path_norm::normalize_nfd_owned(s) != s);
        ambiguous(name) || (key.as_str() != name && ambiguous(key))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ZipEntryMethod {
    Stored,
    Deflated,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ZipPartRef {
    pub name: String,
    pub method: ZipEntryMethod,
    pub crc32: u32,
    pub uncompressed_size: u64,
    pub raw_hint_sha256: String,
    #[serde(default)]
    pub is_dir: bool,
    pub chunks: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SnapshotPayload {
    OoxmlParts { entries: Vec<ZipPartRef> },
    RawChunks { chunks: Vec<String> },
}

impl SnapshotPayload {
    pub fn for_each_chunk<'a>(&'a self, mut f: impl FnMut(&'a str)) {
        match self {
            Self::OoxmlParts { entries } => {
                for entry in entries {
                    for id in &entry.chunks {
                        f(id);
                    }
                }
            }
            Self::RawChunks { chunks } => {
                for id in chunks {
                    f(id);
                }
            }
        }
    }

    pub fn unique_chunks(&self) -> HashSet<String> {
        let mut set = HashSet::new();
        self.for_each_chunk(|id| {
            set.insert(id.to_owned());
        });
        set
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotManifest {
    pub version: u32,
    pub meta: SnapshotMeta,
    pub payload: SnapshotPayload,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocCatalogEntry {
    pub doc_id: String,
    pub doc_key: DocKey,
    pub title: String,
    #[serde(default)]
    pub original_path: Option<String>,
    pub ext: String,
    pub latest_snap_id: String,
    pub latest_created_unix_ms: u64,
    pub latest_logical_bytes: u64,
    pub snapshot_count: usize,
    pub pinned_count: usize,
    pub total_added_bytes: u64,
    pub total_logical_bytes: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultStats {
    pub doc_count: usize,
    pub snapshot_count: usize,
    pub pinned_count: usize,
    pub total_logical_bytes: u64,
    pub total_stored_bytes: u64,
    pub dedup_saved_bytes: u64,
    pub object_count: usize,
    #[serde(default)]
    pub pinned_stored_bytes: Option<u64>,
    #[serde(default)]
    pub pinned_exceeds_quota: bool,
}

impl VaultStats {
    /// Whether pinned snapshots' deduplicated on-disk chunks exceed `quota_bytes`.
    pub fn pinned_exceeds_quota_for(&self, quota_bytes: u64) -> bool {
        if quota_bytes == 0 || self.pinned_count == 0 {
            return false;
        }
        match self.pinned_stored_bytes {
            Some(pinned_bytes) => pinned_bytes > quota_bytes,
            None => self.pinned_exceeds_quota && self.total_stored_bytes > quota_bytes,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultCatalog {
    pub version: u32,
    pub updated_unix_ms: u64,
    #[serde(default)]
    pub docs: BTreeMap<String, DocCatalogEntry>,
    #[serde(default)]
    pub stats: VaultStats,
}

impl Default for VaultCatalog {
    fn default() -> Self {
        Self {
            version: CATALOG_VERSION,
            updated_unix_ms: 0,
            docs: BTreeMap::new(),
            stats: VaultStats::default(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CaptureFileRequest {
    pub source_path: PathBuf,
    pub doc_key: DocKey,
    pub title: String,
    pub original_path: Option<PathBuf>,
    pub ext: Option<String>,
    pub trigger: BackupTrigger,
    pub note: String,
    pub is_unsigned_draft: bool,
    pub load_incomplete: bool,
    pub sheet_names: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CaptureWorkbookRequest {
    pub doc_key: DocKey,
    pub title: String,
    pub original_path: Option<PathBuf>,
    pub ext: Option<String>,
    pub trigger: BackupTrigger,
    pub note: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptureOutcome {
    Created(SnapshotMeta),
    Unchanged(SnapshotMeta),
}

impl CaptureOutcome {
    pub fn meta(&self) -> &SnapshotMeta {
        match self {
            Self::Created(m) | Self::Unchanged(m) => m,
        }
    }

    pub fn is_created(&self) -> bool {
        matches!(self, Self::Created(_))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RetentionPolicy {
    /// Maximum unpinned snapshots kept per document (`0` = unlimited).
    pub max_versions_per_doc: usize,
    /// Maximum age in days for unpinned snapshots (`0` = forever).
    pub max_age_days: u32,
    /// Maximum total chunk bytes on disk across the vault (`0` = unlimited).
    pub max_total_bytes: u64,
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        Self {
            max_versions_per_doc: 50,
            max_age_days: 30,
            max_total_bytes: 1024 * 1024 * 1024, // 1 GiB
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GcReport {
    pub removed_chunks: usize,
    pub freed_bytes: u64,
    pub removed_temp_files: usize,
    pub live_chunks: usize,
    pub live_bytes: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RetentionReport {
    pub deleted_snapshots: usize,
    pub gc: GcReport,
    pub remaining_stored_bytes: u64,
    pub pinned_exceeds_quota: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifyReport {
    pub doc_id: String,
    pub snap_id: String,
    pub ok: bool,
    pub checked_chunks: usize,
    pub missing_chunks: Vec<String>,
    pub corrupted_chunks: Vec<String>,
    pub detail: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SheetPreviewData {
    pub name: String,
    pub start_row: u32,
    pub headers: Vec<String>,
    pub rows: Vec<Vec<String>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotPreview {
    pub doc_id: String,
    pub snap_id: String,
    pub sheets: Vec<SheetPreviewData>,
}

pub(crate) fn read_manifest(path: &Path) -> Result<SnapshotManifest, VaultError> {
    let bytes = fs::read(path)?;
    let manifest: SnapshotManifest = serde_json::from_slice(&bytes).map_err(|e| {
        let snap_id = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let doc_id = path
            .parent()
            .and_then(|p| p.file_name())
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        VaultError::CorruptedSnapshot {
            doc_id,
            snap_id,
            detail: format!("快照清单解析失败：{e}"),
        }
    })?;
    if manifest.version != MANIFEST_VERSION {
        return Err(VaultError::CorruptedSnapshot {
            doc_id: manifest.meta.doc_id,
            snap_id: manifest.meta.snap_id,
            detail: format!("不支持的快照清单版本：{}", manifest.version),
        });
    }
    Ok(manifest)
}

pub(crate) fn write_manifest_noclobber(
    doc_dir: &Path,
    snap_path: &Path,
    manifest: &SnapshotManifest,
) -> Result<(), VaultError> {
    fs::create_dir_all(doc_dir)?;
    let bytes = serde_json::to_vec(manifest)
        .map_err(|e| VaultError::Other(format!("序列化快照清单失败：{e}")))?;
    let mut tmp = tempfile::Builder::new()
        .prefix(".snap.tmp-")
        .tempfile_in(doc_dir)?;
    use std::io::Write;
    tmp.write_all(&bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist_noclobber(snap_path).map_err(|e| VaultError::Io(e.error))?;
    Ok(())
}

pub(crate) fn write_manifest_replace(
    doc_dir: &Path,
    snap_path: &Path,
    manifest: &SnapshotManifest,
) -> Result<(), VaultError> {
    let bytes = serde_json::to_vec(manifest)
        .map_err(|e| VaultError::Other(format!("序列化快照清单失败：{e}")))?;
    write_file_atomic_replace(doc_dir, ".snap.tmp-", snap_path, &bytes)?;
    Ok(())
}

pub(crate) fn catalog_path(root: &Path) -> PathBuf {
    root.join("catalog.json")
}

pub(crate) fn try_load_catalog(root: &Path) -> Option<VaultCatalog> {
    let bytes = fs::read(catalog_path(root)).ok()?;
    let catalog: VaultCatalog = serde_json::from_slice(&bytes).ok()?;
    (catalog.version == CATALOG_VERSION).then_some(catalog)
}

pub(crate) fn save_catalog(root: &Path, catalog: &VaultCatalog) -> Result<(), VaultError> {
    let bytes = serde_json::to_vec(catalog)
        .map_err(|e| VaultError::Other(format!("序列化备份目录索引失败：{e}")))?;
    write_file_atomic_replace(root, ".catalog.json.tmp-", &catalog_path(root), &bytes)?;
    Ok(())
}

/// Summarize one document's snapshots (expects `snaps` sorted newest-first).
pub(crate) fn summarize_doc(snaps: &[SnapshotMeta]) -> Option<DocCatalogEntry> {
    let newest = snaps.first()?;
    let pinned_count = snaps.iter().filter(|s| s.pinned).count();
    let total_added_bytes: u64 = snaps.iter().map(|s| s.added_bytes).sum();
    let total_logical_bytes: u64 = snaps.iter().map(|s| s.logical_bytes).sum();
    Some(DocCatalogEntry {
        doc_id: newest.doc_id.clone(),
        doc_key: newest.doc_key.clone(),
        title: newest.title.clone(),
        original_path: newest.original_path.clone(),
        ext: newest.ext.clone(),
        latest_snap_id: newest.snap_id.clone(),
        latest_created_unix_ms: newest.created_unix_ms,
        latest_logical_bytes: newest.logical_bytes,
        snapshot_count: snaps.len(),
        pinned_count,
        total_added_bytes,
        total_logical_bytes,
    })
}

/// Walk `objects/` and count existing `.chk` files and total bytes on disk.
pub(crate) fn scan_object_disk_usage(root: &Path) -> (usize, u64) {
    let objects = root.join("objects");
    let Ok(buckets) = fs::read_dir(&objects) else {
        return (0, 0);
    };
    let mut count = 0usize;
    let mut bytes = 0u64;
    for bucket in buckets.flatten() {
        if !bucket.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let Ok(entries) = fs::read_dir(bucket.path()) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.extension().is_some_and(|e| e == "chk") && entry.file_type().is_ok_and(|t| t.is_file()) {
                count += 1;
                bytes = bytes.saturating_add(entry.metadata().map(|m| m.len()).unwrap_or(0));
            }
        }
    }
    (count, bytes)
}
