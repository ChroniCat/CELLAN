//! Replacing a file in one step, so a crash leaves either the old content or the new.
//!
//! Renames that must not overwrite, and replacements that keep a backup, are different operations
//! and stay with their callers.
use std::ffi::{OsStr, OsString};
use std::fs::OpenOptions;
use std::io::{ErrorKind, Result, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Waits between attempts while another program holds the file.
const BACKOFF_MS: [u64; 8] = [5, 10, 20, 40, 80, 100, 150, 200];

/// Non-destructive preflight for a locally owned file before retiring a set.
/// Returns false for a missing path, never unlinks anything. Recheck the
/// actual deletion result: another process can change sharing after return.
pub fn preflight_remove(path: &Path) -> Result<bool> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };
    if !meta.is_file() || meta.permissions().readonly() {
        return Err(std::io::Error::new(ErrorKind::PermissionDenied, "文件只读或并非常规文件"));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const DELETE: u32 = 0x0001_0000;
        OpenOptions::new().access_mode(DELETE).share_mode(1 | 4).open(path)?;
    }
    Ok(true)
}

/// Moves `from` over `to`. `from` must be closed and already flushed to disk.
pub fn replace(from: &Path, to: &Path) -> Result<()> {
    // The standard rename also gets past readers that share delete access.
    move_through(from, to).or_else(|err| std::fs::rename(from, to).map_err(|_| err))
}

#[cfg(windows)]
fn move_through(from: &Path, to: &Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MoveFileExW(from: *const u16, to: *const u16, flags: u32) -> i32;
    }
    let wide = |path: &Path| path.as_os_str().encode_wide().chain([0]).collect::<Vec<u16>>();
    let (from, to) = (wide(from), wide(to));
    // SAFETY: both strings end in NUL and outlive the call.
    match unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH) } {
        0 => Err(std::io::Error::last_os_error()),
        _ => Ok(()),
    }
}

#[cfg(not(windows))]
fn move_through(from: &Path, to: &Path) -> Result<()> {
    std::fs::rename(from, to)
}

/// Replaces the content of `path`, whose directory must exist.
pub fn write(path: &Path, bytes: &[u8]) -> Result<()> {
    write_as(path, &default_prefix(path), bytes, &[])
}

/// Like [`write`], but waits up to about 0.6 s for another program to let go of the file.
pub fn write_retrying(path: &Path, bytes: &[u8]) -> Result<()> {
    write_as(path, &default_prefix(path), bytes, &BACKOFF_MS)
}

/// Like [`write`], with a chosen start of the temporary name for owners that sweep leftovers.
pub(crate) fn write_with_prefix(path: &Path, prefix: &str, bytes: &[u8]) -> Result<()> {
    write_as(path, OsStr::new(prefix), bytes, &[])
}

fn default_prefix(path: &Path) -> OsString {
    let mut prefix = OsString::from(".");
    prefix.push(path.file_name().unwrap_or(OsStr::new("file")));
    prefix.push(".tmp-");
    prefix
}

fn write_as(path: &Path, prefix: &OsStr, bytes: &[u8], waits: &[u64]) -> Result<()> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let (tmp, mut file) = loop {
        let mut name = prefix.to_owned();
        name.push(format!("{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let tmp = path.with_file_name(name);
        match OpenOptions::new().write(true).create_new(true).open(&tmp) {
            Ok(file) => break (tmp, file),
            // Left behind by a crashed process that had the same id.
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
    };
    let written = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    let done = written.and_then(|()| {
        let mut waits = waits.iter();
        loop {
            let Err(err) = replace(&tmp, path) else { return Ok(()) };
            // Access denied, sharing violation, lock violation.
            let held = matches!(err.raw_os_error(), Some(5 | 32 | 33));
            match waits.next() {
                Some(ms) if held => std::thread::sleep(Duration::from_millis(*ms)),
                _ => return Err(err),
            }
        }
    });
    if done.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    done
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect()
    }

    #[test]
    fn replaces_content_and_leaves_no_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("设置.ini");
        for body in [b"first, longer".as_slice(), b"second"] {
            write(&path, body).unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), body);
        }
        write_retrying(&path, b"third").unwrap();
        write_with_prefix(&path, ".x.tmp-", b"fourth").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"fourth");
        assert_eq!(names(dir.path()), ["设置.ini"]);
    }

    #[test]
    fn failure_keeps_the_old_content_and_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        assert!(write(&dir.path().join("missing/a"), b"x").is_err());
        let taken = dir.path().join("taken");
        std::fs::create_dir(&taken).unwrap();
        std::fs::write(taken.join("inside"), b"old").unwrap();
        assert!(write(&taken, b"x").is_err());
        assert_eq!(std::fs::read(taken.join("inside")).unwrap(), b"old");
        assert_eq!(names(dir.path()), ["taken"]);
    }

    #[cfg(windows)]
    #[test]
    fn a_file_in_use_is_retried_only_when_asked() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("held");
        std::fs::write(&path, b"old").unwrap();
        let hold = || OpenOptions::new().read(true).share_mode(1).open(&path).unwrap();

        let held = hold();
        assert!(write(&path, b"new").is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"old");
        drop(held);

        let held = hold();
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            drop(held);
        });
        write_retrying(&path, b"new").unwrap();
        release.join().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        assert_eq!(names(dir.path()), ["held"]);
    }

    /// Backup and sync tools skip files that Windows marks as temporary.
    #[cfg(windows)]
    #[test]
    fn written_files_are_not_marked_temporary() {
        use std::os::windows::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("catalog.json");
        crate::backup::vault::crypto::write_file_atomic_replace(dir.path(), ".catalog.json.tmp-", &path, b"{}").unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().file_attributes() & 0x100, 0);
    }
}
