//! 只处理本次成功安装时登记的备份。找不到凭据、文件换过或路径异常时保留。
use super::*;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, PartialEq)]
struct Stamp {
    bytes: u64,
    modified: std::time::SystemTime,
    digest: String,
}

fn stamp(path: &Path) -> Option<Stamp> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let modified = meta.modified().ok()?;
    let digest = sha256_prefix_of_file(path, meta.len()).ok()?;
    Some(Stamp { bytes: meta.len(), modified, digest })
}

fn record(target: &Path) -> Option<PathBuf> {
    let id = hex::encode(Sha256::digest(target.as_os_str().as_encoded_bytes()));
    Some(app_dir_opt()?.join("updates").join(format!("installed-{id}.json")))
}

#[derive(Serialize, Deserialize)]
struct Receipt {
    installed: Stamp,
    files: Vec<(String, Stamp)>,
}

fn legacy_pid(file: &str, name: &str) -> Option<u32> {
    let raw = file.strip_prefix(name)?.strip_prefix('.')?.strip_suffix(".rollback.old")?;
    let pid = raw.parse::<u32>().ok()?;
    (pid > 0 && pid.to_string() == raw).then_some(pid)
}

// 旧程序可能已留下成对的回滚和暂存文件。只接管与旧程序内容完全相同的
// .prev 以及同一目录中属于已退出安装进程的完整配对。孤立的同后缀文件不接管。
fn legacy_files(target: &Path, old: &Stamp, files: &mut Vec<(String, Stamp)>) -> Option<()> {
    let dir = target.parent()?;
    let name = target.file_name()?.to_str()?;
    let prev = format!("{name}.prev");
    let copy = stamp(&dir.join(&prev))?;
    if old.digest != copy.digest || inspect_signed_exe(&dir.join(&prev)).is_none() {
        return None;
    }
    files.push((prev, copy));
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let rollback = entry.file_name().to_string_lossy().into_owned();
        let Some(pid) = legacy_pid(&rollback, name) else { continue };
        if pid == std::process::id() || sheetcore::xlsx::is_process_alive(pid) {
            continue;
        }
        let new = format!(".{name}.{pid}.new");
        if let (Some(a), Some(b)) = (stamp(&entry.path()), stamp(&dir.join(&new))) {
            files.push((rollback, a));
            files.push((new, b));
        }
    }
    Some(())
}

pub(super) fn register(target: &Path, backup: &Path) -> Option<()> {
    let installed = stamp(target)?;
    let old = stamp(backup)?;
    let mut files = Vec::new();
    legacy_files(target, &old, &mut files);
    files.push((backup.file_name()?.to_str()?.to_owned(), old));
    let path = record(target)?;
    std::fs::create_dir_all(path.parent()?).ok()?;
    let bytes = serde_json::to_vec(&Receipt { installed, files }).ok()?;
    sheetcore::atomic_file::write(&path, &bytes).ok()
}

fn reserved(name: &str, file: &str, pid: u32) -> bool {
    if file == format!("{name}.old") || file == format!("{name}.prev") {
        return true;
    }
    if let Some(owner) = legacy_pid(file, name) {
        return owner != pid && !sheetcore::xlsx::is_process_alive(owner);
    }
    if let Some(owner) = file.strip_prefix(&format!(".{name}.")).and_then(|s| s.strip_suffix(".new")) {
        return finished_update_pid(owner, pid);
    }
    file.strip_prefix(&format!("{name}.")).and_then(|s| s.strip_suffix(".old"))
        .and_then(|s| s.split_once('.')).is_some_and(|(owner, idx)| owner.parse::<u32>().is_ok() && idx.parse::<u32>().is_ok())
}

pub(super) fn cleanup(target: &Path, pid: u32) -> Option<()> {
    let dir = target.parent()?;
    let name = target.file_name()?.to_str()?;
    let receipt = record(target)?;
    let original = std::fs::read(&receipt).ok()?;
    let plan: Receipt = serde_json::from_slice(&original).ok()?;
    if stamp(target)? != plan.installed { return None; }
    let mut retry = false;
    for (file, expected) in plan.files {
        if !reserved(name, &file, pid) { continue; }
        let path = dir.join(&file);
        if stamp(&path).as_ref() == Some(&expected) {
            retry |= std::fs::remove_file(&path).is_err();
        }
    }
    if !retry && std::fs::read(&receipt).ok().as_deref() == Some(original.as_slice()) {
        let _ = std::fs::remove_file(receipt);
    }
    Some(())
}

pub(super) fn pending(target: &Path) -> bool {
    record(target).is_some_and(|p| p.is_file())
}
