//! One encrypted resume record per saved workbook. The caller owns task ordering,
//! the credential-free serialization type and authorization of all file paths.
use serde::{Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

const MAX_JSON: usize = 8 * 1024 * 1024;
const MAX_BLOB: usize = MAX_JSON + 64 * 1024;

/// Hash the bytes actually read, including on replacement with a same-size file.
/// The caller supplies an already authorized host path, never a model argument.
pub(crate) fn fingerprint(path: &Path) -> Result<String, String> {
    let mut options = File::options();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_SHARE_READ prevents writes and replacement during this single scan.
        options.share_mode(0x01);
    }
    let mut file = options
        .open(path)
        .map_err(|e| format!("无法打开待核对文件：{e}"))?;
    let before = file
        .metadata()
        .map_err(|e| format!("读取文件信息失败：{e}"))?;
    if !before.is_file() {
        return Err("只能核对普通文件".into());
    }
    let mut hash = Sha256::new();
    let mut buf = vec![0; 128 * 1024];
    let mut total = 0_u64;
    loop {
        let n = match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("读取待核对文件失败：{e}")),
        };
        hash.update(&buf[..n]);
        total += n as u64;
    }
    let after = file
        .metadata()
        .map_err(|e| format!("复核文件信息失败：{e}"))?;
    if total != before.len()
        || total != after.len()
        || before.modified().ok() != after.modified().ok()
    {
        return Err("文件在校验期间发生变化，请重新核对".into());
    }
    Ok(hex::encode(hash.finalize()))
}

struct Slot {
    path: PathBuf,
    entropy: String,
}

fn slot(workbook: &Path) -> Result<Slot, String> {
    // The non-Windows audit shim is a passthrough. Never use it for storage.
    if !cfg!(windows) {
        return Err("当前平台不支持 Windows 用户加密任务记录".into());
    }
    if workbook.file_name().is_none() {
        return Err("工作簿路径无效".into());
    }
    let absolute = std::path::absolute(workbook).map_err(|e| format!("无法定位工作簿：{e}"))?;
    // Use a path key, not the file ID or bytes. A normal atomic workbook save
    // replaces both. Match the path conventions of sheetcore's backup timeline.
    let name = absolute
        .to_str()
        .ok_or("工作簿路径编码无效")?
        .replace('\\', "/")
        .to_lowercase();
    let normalized = if let Some(unc) = name.strip_prefix("//?/unc/") {
        format!("//{unc}")
    } else {
        name.strip_prefix("//?/").unwrap_or(&name).to_owned()
    };
    let key = hex::encode(Sha256::digest(normalized.as_bytes()));
    let app = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .ok_or("无法定位当前用户的本地应用数据目录")?
        .join("CELLAN");
    let dir = app.join("ai_checkpoints");
    // Never apply the private directory ACL to a redirected folder.
    for parent in [&app, &dir] {
        match fs::symlink_metadata(parent) {
            Ok(meta) => {
                #[cfg(windows)]
                {
                    use std::os::windows::fs::MetadataExt;
                    if meta.file_attributes() & 0x400 != 0 {
                        return Err("任务存储目录不能是重解析点".into());
                    }
                }
                if !meta.is_dir() {
                    return Err("任务存储目录无效".into());
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("检查任务存储目录失败：{e}")),
        }
    }
    Ok(Slot {
        path: dir.join(format!("{key}.dpapi")),
        entropy: format!("CELLAN-AI-CHECKPOINT-V1:{key}"),
    })
}

// Bound serialization before allocating or encrypting an oversized record.
#[derive(Default)]
struct Payload(Vec<u8>);

impl Write for Payload {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.len() > MAX_JSON - self.0.len() {
            return Err(io::Error::other("任务记录超过 8 MiB"));
        }
        self.0.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

// Defense against accidentally passing a provider/config object as the task.
// User text is opaque and must already be sanitized by the task builder.
fn has_credentials(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Array(items) => items.iter().any(has_credentials),
        serde_json::Value::Object(fields) => fields.iter().any(|(name, child)| {
            let key = name.replace(['_', '-'], "").to_ascii_lowercase();
            matches!(
                key.as_str(),
                "apikey"
                    | "authorization"
                    | "password"
                    | "passphrase"
                    | "apisecret"
                    | "apitoken"
                    | "secretkey"
                    | "accesstoken"
                    | "refreshtoken"
                    | "clientsecret"
                    | "credentials"
                    | "privatekey"
                    | "bearertoken"
            ) || has_credentials(child)
        }),
        _ => false,
    }
}

pub(crate) fn save<T: Serialize + ?Sized>(workbook: &Path, task: &T) -> Result<(), String> {
    if !workbook.is_file() {
        return Err("只能为已保存的工作簿记录任务".into());
    }
    let Slot { path, entropy } = slot(workbook)?;
    let mut plain = Payload::default();
    serde_json::to_writer(&mut plain, task).map_err(|_| "任务无法序列化或超过 8 MiB")?;
    if has_credentials(&serde_json::from_slice(&plain.0).map_err(|_| "任务结构无效")?) {
        return Err("任务中含凭据字段，已拒绝保存".into());
    }
    let blob = sheetcore::audit::dpapi_protect(&plain.0, entropy.as_bytes())
        .map_err(|_| "Windows 用户加密失败，未保存任务")?;
    if blob.is_empty() || blob.len() > MAX_BLOB {
        return Err("加密任务记录长度无效".into());
    }
    let dir = path.parent().ok_or("任务目录无效")?;
    sheetcore::backup::timeline::protect_directory(dir)
        .map_err(|e| format!("保护任务目录失败：{e}"))?;
    let nonce = getrandom::u64().map_err(|_| "生成任务临时文件名失败")?;
    let tmp = dir.join(format!(".{nonce:016x}.tmp"));
    let mut file = File::options()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .map_err(|e| format!("创建任务临时文件失败：{e}"))?;
    let written = file.write_all(&blob).and_then(|_| file.sync_all());
    drop(file);
    // Same directory and volume. Never delete the old record before replacement.
    if let Err(e) = written.and_then(|_| fs::rename(&tmp, &path)) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("保存任务记录失败：{e}"));
    }
    Ok(())
}

pub(crate) fn load<T: DeserializeOwned>(workbook: &Path) -> Result<Option<T>, String> {
    let Slot { path, entropy } = slot(workbook)?;
    let file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("打开任务记录失败：{e}")),
    };
    let mut blob = Vec::new();
    file.take((MAX_BLOB + 1) as u64)
        .read_to_end(&mut blob)
        .map_err(|e| format!("读取任务记录失败：{e}"))?;
    if blob.is_empty() || blob.len() > MAX_BLOB {
        return Err("任务记录已损坏或过大".into());
    }
    let plain = sheetcore::audit::dpapi_unprotect(&blob, entropy.as_bytes())
        .map_err(|_| "任务记录已损坏或不属于当前用户和工作簿")?;
    if plain.len() > MAX_JSON {
        return Err("解密后的任务记录过大".into());
    }
    serde_json::from_slice(&plain)
        .map(Some)
        .map_err(|_| "任务记录格式无效或版本不兼容".into())
}

pub(crate) fn remove(workbook: &Path) -> Result<(), String> {
    match fs::remove_file(slot(workbook)?.path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("删除任务记录失败：{e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_env::TestEnv;
    use serde_json::{Value, json};

    #[test]
    #[cfg(windows)]
    fn checkpoint_encrypts_replaces_and_isolates_saved_workbooks() {
        let env = TestEnv::new("ai-checkpoint-save");
        let first = env.path("项目.xlsx");
        let second = env.path("other.xlsx");
        let dir = env.profile().join("CELLAN").join("ai_checkpoints");
        assert!(save(&first, &json!({"step":1})).is_err());
        fs::write(&first, b"same workbook bytes").unwrap();
        fs::write(&second, b"same workbook bytes").unwrap();
        assert!(load::<Value>(&first).unwrap().is_none());
        remove(&first).unwrap();
        assert!(!dir.exists());

        let marker = "checkpoint-only-private-task-marker";
        let old = json!({"step":1, "label":marker, "workbook":fingerprint(&first).unwrap()});
        save(&first, &old).unwrap();
        let path = slot(&first).unwrap().path;
        assert_eq!(path.parent(), Some(dir.as_path()));
        assert!(!path.file_name().unwrap().to_string_lossy().contains("项目"));
        let encrypted = fs::read(&path).unwrap();
        assert!(
            !encrypted
                .windows(marker.len())
                .any(|w| w == marker.as_bytes())
        );
        assert_eq!(load::<Value>(&first).unwrap(), Some(old.clone()));
        assert_eq!(
            load::<Value>(&first.canonicalize().unwrap()).unwrap(),
            Some(old.clone())
        );
        assert!(load::<Value>(&second).unwrap().is_none());

        save(&second, &old).unwrap();
        let new = json!({"step":2, "label":"后续任务"});
        save(&first, &new).unwrap();
        assert_eq!(load::<Value>(&first).unwrap(), Some(new));
        assert_eq!(load::<Value>(&second).unwrap(), Some(old.clone()));
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
        fs::remove_file(&first).unwrap();
        remove(&first).unwrap();
        remove(&first).unwrap();
        assert!(load::<Value>(&first).unwrap().is_none());
        assert_eq!(load::<Value>(&second).unwrap(), Some(old));
        assert_eq!(fs::read_dir(dir).unwrap().count(), 1);
    }

    #[test]
    #[cfg(windows)]
    fn checkpoint_rejects_damaged_misbound_and_credential_records() {
        let env = TestEnv::new("ai-checkpoint-reject");
        let book = env.path("saved.xlsx");
        let other = env.path("other.xlsx");
        fs::write(&book, b"first book").unwrap();
        fs::write(&other, b"second book").unwrap();
        let task = json!({"batches":[1,2],"step":4});
        save(&book, &task).unwrap();
        let path = slot(&book).unwrap().path;
        let old = fs::read(&path).unwrap();
        for rejected in [
            json!({"provider":{"api_key":"test-only"}}),
            json!({"nested":[{"accessToken":"test-only"}]}),
            json!({"headers":{"Authorization":"test-only"}}),
        ] {
            assert!(save(&book, &rejected).is_err());
        }
        assert!(save(&book, &"x".repeat(MAX_JSON + 1)).is_err());
        assert_eq!(fs::read(&path).unwrap(), old);
        assert_eq!(load::<Value>(&book).unwrap(), Some(task));
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
        // Force a rename failure after the encrypted temporary file has been
        // flushed. Only this test's empty destination directory may remain.
        let blocked = slot(&other).unwrap().path;
        fs::create_dir(&blocked).unwrap();
        assert!(save(&other, &json!({"step":5})).is_err());
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 2);
        assert_eq!(fs::read(&path).unwrap(), old);
        fs::remove_dir(&blocked).unwrap();
        fs::write(&blocked, &old).unwrap();
        assert!(load::<Value>(&other).is_err());
        assert!(load::<Vec<u32>>(&book).is_err());
        fs::write(&path, &old[..old.len() / 2]).unwrap();
        assert!(load::<Value>(&book).is_err());
        File::create(&path)
            .unwrap()
            .set_len((MAX_BLOB + 1) as u64)
            .unwrap();
        assert!(load::<Value>(&book).is_err());
        remove(&book).unwrap();
        assert!(load::<Value>(&book).unwrap().is_none());
    }

    #[test]
    fn checkpoint_fingerprint_tracks_same_length_edits_and_missing_files() {
        let env = TestEnv::new("ai-checkpoint-hash");
        for name in ["saved.xlsx", "source.csv", "export.pdf"] {
            let file = env.path(name);
            assert!(fingerprint(&file).is_err());
            fs::write(&file, b"abc").unwrap();
            let initial = fingerprint(&file).unwrap();
            assert_eq!(
                initial,
                "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
            );
            fs::write(&file, b"abd").unwrap();
            assert_ne!(fingerprint(&file).unwrap(), initial);
        }
        let big = env.path("many-blocks.bin");
        let bytes = vec![0x42_u8; 300_001];
        fs::write(&big, &bytes).unwrap();
        assert_eq!(
            fingerprint(&big).unwrap(),
            hex::encode(Sha256::digest(&bytes))
        );
        assert!(fingerprint(env.root()).is_err());
    }
}
