//! 工作簿目录只放一个隐藏子目录。构造路径和注册后台任务不得访问网络盘。
use super::*;
use std::{fs, io};

pub(super) const SIDECAR_DIR: &str = ".~CELLAN";

pub(super) fn sidecar_dir(file: &Path) -> PathBuf {
    file.parent()
        .unwrap_or_else(|| Path::new("."))
        .join(SIDECAR_DIR)
}

fn sidecar_name(file: &Path, suffix: &str) -> std::ffi::OsString {
    let raw_name = file.file_name().unwrap_or_else(|| "workbook".as_ref());
    let norm_name = sheetcore::path_norm::normalize_os_str_nfc(raw_name);
    let mut name = std::ffi::OsString::from(".~sheetflow-");
    name.push(&*norm_name);
    name.push(".");
    name.push(suffix);
    name
}

pub(super) fn sidecar_path(file: &Path, suffix: &str) -> PathBuf {
    sidecar_dir(file).join(sidecar_name(file, suffix))
}

pub(super) fn legacy_path(file: &Path, suffix: &str) -> PathBuf {
    file.with_file_name(sidecar_name(file, suffix))
}

// 共享目录内可能已有同名文件或目录联接。拒绝沿联接写入、读取密钥或清理。
pub(super) fn has_sidecar_dir(file: &Path) -> io::Result<bool> {
    let dir = sidecar_dir(file);
    let meta = match fs::symlink_metadata(&dir) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // 同步盘占位目录也带 REPARSE_POINT，只有目录联接和软链接需要拒绝。
        if meta.file_attributes() & 0x400 != 0 && fs::read_link(&dir).is_ok() {
            return Err(io::Error::other("协作目录不能是链接"));
        }
    }
    if !meta.is_dir() {
        return Err(io::Error::other("协作目录已被同名文件占用"));
    }
    Ok(true)
}

pub(crate) fn ensure_sidecar_dir(file: &Path) -> io::Result<()> {
    if has_sidecar_dir(file)? {
        return Ok(());
    }
    let dir = sidecar_dir(file);
    match fs::create_dir(&dir) {
        Ok(()) => {
            hide_sidecar(&dir);
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && has_sidecar_dir(file)? => Ok(()),
        Err(e) => Err(e),
    }
}

// 最后一个宿主退出时只尝试删除空目录。别的工作簿、正在写入的临时文件
// 以及非 CELLAN 文件都会阻止 remove_dir，不递归清理。
pub(super) fn prune_empty_dir(file: &Path) {
    if has_sidecar_dir(file).unwrap_or(false) {
        let _ = fs::remove_dir(sidecar_dir(file));
    }
}

pub(super) fn cleanup_stale_aux_files(file: &Path) {
    let _ = remove_file_retry(&fw_hint_path(file));
    let prefix = sidecar_name(file, "dead-");
    let Some(prefix) = prefix.to_str() else {
        return;
    };
    if let Ok(entries) = fs::read_dir(sidecar_dir(file)) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            // foo.xlsx.dead-bar.xlsx 也可能是一份工作簿，不能只匹配前缀。
            // 仅清理龄期已超过 `STALE_SECS` 的残留 `.dead-<sid>`，绝不误删并发候选人正持有的活跃锁。
            if name
                .to_str()
                .and_then(|s| s.strip_prefix(prefix))
                .is_some_and(is_valid_session_id)
                && entry.file_type().is_ok_and(|t| t.is_file())
            {
                let path = entry.path();
                if marker_file_is_stale(&path) {
                    let _ = remove_file_retry(&path);
                }
            }
        }
    }
}
