use crate::Workbook;
use anyhow::{Context, Result};
use std::io;
use std::path::{Path, PathBuf};

/// The exact destination and file contents approved for this save. A missing
/// destination may only be created. The worker must never recapture it.
#[derive(Clone, Debug)]
pub struct SaveTarget {
    path: PathBuf,
    pub(super) expected: Option<[u8; 32]>,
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
        })
    }

    pub fn for_workbook(wb: &Workbook, path: &Path) -> Result<Self> {
        // In-place saves compare with the opened version, even if the public
        // file has already been replaced or removed before Ctrl+S.
        let expected = wb.package_revision.expected(path).or_else(|| {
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
        });
        match expected {
            Some(digest) => Ok(Self {
                path: path.to_owned(),
                expected: Some(digest),
            }),
            None => Self::capture(path),
        }
    }

    /// Digest bound to this target. Commit still verifies the file before replacing it.
    pub fn expected_digest(&self) -> Option<[u8; 32]> {
        self.expected
    }

    pub fn exists_at_selection(&self) -> bool {
        self.expected.is_some()
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Publish an export only when the selected destination is still the approved version.
    /// The producer receives a same-volume temporary path with the requested extension.
    pub fn write_export<T>(&self, write: impl FnOnce(&Path) -> Result<T>) -> Result<T> {
        let parent = self
            .path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let suffix = self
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
        self.commit_export(&temp)?;
        Ok(result)
    }

    pub(crate) fn commit_export(&self, staged: &Path) -> io::Result<()> {
        let saved_digest = super::binary::native::digest(staged).map_err(io::Error::other)?;
        self.commit(staged, saved_digest)
    }

    pub(super) fn commit(&self, staged: &Path, saved_digest: [u8; 32]) -> io::Result<()> {
        let target = self.path();
        if let Some(expected) = self.expected {
            #[cfg(windows)]
            return crate::document_sign::replace_verified(target, staged, expected, saved_digest)
                .map_err(|e| e.downcast::<io::Error>().unwrap_or_else(io::Error::other));
            #[cfg(not(windows))]
            {
                let _ = saved_digest;
                static COMMIT: std::sync::Mutex<()> = std::sync::Mutex::new(());
                let _commit = COMMIT.lock().unwrap_or_else(|e| e.into_inner());
                if super::binary::native::digest(target).ok() != Some(expected) {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        "其他进程已修改或移走保存目标，请重新选择文件",
                    ));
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

/// Publish a complete export folder without replacing another user's directory.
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
            // Windows never replaces an existing directory with a directory rename.
            match std::fs::rename(stage.path(), &path) {
                Ok(()) => return Ok(path),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists || path.try_exists()? => {}
                Err(e) => return Err(e.into()),
            }
        }
        suffix = Some(match suffix {
            None => first_suffix,
            Some(n) => n.checked_add(1).context("导出目录名称已用尽")?,
        });
    }
}
