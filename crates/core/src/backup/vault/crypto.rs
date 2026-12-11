//! Vault master key management (Windows DPAPI protected) and encrypted
//! content-addressed chunk sealing/unsealing (`CLNCHK01`).

use super::VaultError;
use flate2::read::DeflateDecoder;
use flate2::write::DeflateEncoder;
use flate2::Compression;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::Path;

const VAULT_KEY_HEADER: &[u8; 8] = b"CLNVKEY1";
const VAULT_KEY_ENTROPY: &[u8] = b"CELLAN local backup vault key v1";
const CHUNK_MAGIC: &[u8; 8] = b"CLNCHK01";
const CHUNK_HEADER_LEN: usize = 8 + 1 + 4 + 12; // magic + flags + raw_len + nonce
const CHUNK_TAG_LEN: usize = 32;
const CHUNK_FLAG_RAW: u8 = 0;
const CHUNK_FLAG_DEFLATE: u8 = 1;
/// Hard safety cap on a single decrypted chunk to guard against corrupt length fields.
pub const MAX_CHUNK_RAW_BYTES: usize = 2 * 1024 * 1024;
const COMPRESS_MIN_BYTES: usize = 128;

#[derive(Clone)]
pub(crate) struct VaultKeys {
    dedup_key: [u8; 32],
    enc_key: [u8; 32],
    mac_key: [u8; 32],
}

impl std::fmt::Debug for VaultKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VaultKeys")
            .field("keys", &"<redacted>")
            .finish()
    }
}

impl VaultKeys {
    fn from_master(master: &[u8; 32]) -> Self {
        let derive = |label: &[u8]| -> [u8; 32] {
            let mut h = Sha256::new();
            h.update(label);
            h.update(master);
            h.finalize().into()
        };
        Self {
            dedup_key: derive(b"CELLAN-backup-vault-v1:dedup:"),
            enc_key: derive(b"CELLAN-backup-vault-v1:enc:"),
            mac_key: derive(b"CELLAN-backup-vault-v1:mac:"),
        }
    }

    /// Load an existing `vault.key` or create a fresh one under the caller's lock.
    /// Never overwrites or removes an existing unreadable key.
    pub(crate) fn load_or_create(root: &Path) -> Result<Self, VaultError> {
        let key_path = root.join("vault.key");
        if key_path.exists() {
            return Self::load_existing(&key_path);
        }

        let mut master = [0u8; 32];
        getrandom::fill(&mut master)
            .map_err(|e| VaultError::Io(std::io::Error::other(format!("生成备份主密钥失败：{e}"))))?;

        let sealed = crate::audit::dpapi_protect(&master, VAULT_KEY_ENTROPY)
            .map_err(|e| VaultError::KeyUnreadable(format!("加密备份主密钥失败：{e:#}")))?;

        let mut tmp = tempfile::Builder::new()
            .prefix(".vault.key.tmp-")
            .tempfile_in(root)?;
        tmp.write_all(VAULT_KEY_HEADER)?;
        tmp.write_all(&sealed)?;
        tmp.as_file().sync_all()?;

        match tmp.persist_noclobber(&key_path) {
            Ok(_) => Ok(Self::from_master(&master)),
            Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => {
                // Another process initialized vault.key concurrently.
                Self::load_existing(&key_path)
            }
            Err(e) => Err(VaultError::Io(e.error)),
        }
    }

    fn load_existing(key_path: &Path) -> Result<Self, VaultError> {
        let bytes = fs::read(key_path)
            .map_err(|e| VaultError::KeyUnreadable(format!("无法读取备份密钥文件：{e}")))?;
        if bytes.len() <= VAULT_KEY_HEADER.len() || &bytes[..8] != VAULT_KEY_HEADER {
            return Err(VaultError::KeyUnreadable(
                "备份密钥文件格式损坏，已保留现有备份数据".into(),
            ));
        }
        let plain = crate::audit::dpapi_unprotect(&bytes[8..], VAULT_KEY_ENTROPY).map_err(|e| {
            VaultError::KeyUnreadable(format!(
                "无法解密本地备份密钥（可能更换了 Windows 用户账户或密钥已损坏）：{e:#}"
            ))
        })?;
        let master: [u8; 32] = plain.try_into().map_err(|_| {
            VaultError::KeyUnreadable("备份密钥长度无效，已保留现有备份数据".into())
        })?;
        Ok(Self::from_master(&master))
    }

    /// Deterministic keyed chunk ID (64 lowercase hex chars).
    pub(crate) fn chunk_id(&self, raw_plaintext: &[u8]) -> String {
        let mac = crate::wire::hmac_sha256(&self.dedup_key, raw_plaintext);
        crate::audit::hex_encode(&mac)
    }

    /// Seal plaintext bytes into the `CLNCHK01` authenticated encrypted wire format.
    pub(crate) fn seal_chunk(
        &self,
        raw_plaintext: &[u8],
        try_compress: bool,
    ) -> Result<Vec<u8>, VaultError> {
        let raw_len = u32::try_from(raw_plaintext.len())
            .map_err(|_| VaultError::Other("数据块超出最大长度限制".into()))?;

        let (flags, mut payload) = if try_compress && raw_plaintext.len() >= COMPRESS_MIN_BYTES {
            let mut enc = DeflateEncoder::new(Vec::new(), Compression::new(2));
            enc.write_all(raw_plaintext)?;
            let compressed = enc.finish()?;
            if compressed.len().saturating_mul(100) < raw_plaintext.len().saturating_mul(95) {
                (CHUNK_FLAG_DEFLATE, compressed)
            } else {
                (CHUNK_FLAG_RAW, raw_plaintext.to_vec())
            }
        } else {
            (CHUNK_FLAG_RAW, raw_plaintext.to_vec())
        };

        let mut nonce = [0u8; 12];
        getrandom::fill(&mut nonce)
            .map_err(|e| VaultError::Io(std::io::Error::other(format!("生成数据块随机数失败：{e}"))))?;

        crate::wire::apply_keystream(&self.enc_key, 1, &nonce, &mut payload);

        let mut out = Vec::with_capacity(CHUNK_HEADER_LEN + payload.len() + CHUNK_TAG_LEN);
        out.extend_from_slice(CHUNK_MAGIC);
        out.push(flags);
        out.extend_from_slice(&raw_len.to_le_bytes());
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&payload);
        let tag = crate::wire::hmac_sha256(&self.mac_key, &out);
        out.extend_from_slice(&tag);
        Ok(out)
    }

    /// Verify HMAC-SHA256, decrypt, optionally inflate, and verify keyed `chunk_id`.
    pub(crate) fn unseal_chunk(
        &self,
        expected_id: &str,
        sealed: &[u8],
    ) -> Result<Vec<u8>, VaultError> {
        if sealed.len() < CHUNK_HEADER_LEN + CHUNK_TAG_LEN {
            return Err(VaultError::CorruptedChunk {
                chunk_id: expected_id.to_owned(),
                detail: "数据块文件截断".into(),
            });
        }
        if &sealed[..8] != CHUNK_MAGIC {
            return Err(VaultError::CorruptedChunk {
                chunk_id: expected_id.to_owned(),
                detail: "数据块魔数无效".into(),
            });
        }

        let body_end = sealed.len() - CHUNK_TAG_LEN;
        let expected_tag = crate::wire::hmac_sha256(&self.mac_key, &sealed[..body_end]);
        let stored_tag = &sealed[body_end..];
        if !ct_eq_32(&expected_tag, stored_tag) {
            return Err(VaultError::CorruptedChunk {
                chunk_id: expected_id.to_owned(),
                detail: "数据块完整性认证失败（可能被篡改或磁盘损坏）".into(),
            });
        }

        let flags = sealed[8];
        if flags != CHUNK_FLAG_RAW && flags != CHUNK_FLAG_DEFLATE {
            return Err(VaultError::CorruptedChunk {
                chunk_id: expected_id.to_owned(),
                detail: format!("未知数据块标志位：{flags}"),
            });
        }
        let raw_len = u32::from_le_bytes([sealed[9], sealed[10], sealed[11], sealed[12]]) as usize;
        if raw_len > MAX_CHUNK_RAW_BYTES {
            return Err(VaultError::CorruptedChunk {
                chunk_id: expected_id.to_owned(),
                detail: format!("数据块声明长度异常：{raw_len}"),
            });
        }
        let mut nonce = [0u8; 12];
        nonce.copy_from_slice(&sealed[13..25]);

        let mut payload = sealed[CHUNK_HEADER_LEN..body_end].to_vec();
        crate::wire::apply_keystream(&self.enc_key, 1, &nonce, &mut payload);

        let plaintext = if flags == CHUNK_FLAG_DEFLATE {
            let mut decoder = DeflateDecoder::new(&payload[..]).take(raw_len as u64 + 1);
            let mut inflated = Vec::with_capacity(raw_len);
            decoder.read_to_end(&mut inflated).map_err(|e| {
                VaultError::CorruptedChunk {
                    chunk_id: expected_id.to_owned(),
                    detail: format!("数据块解压失败：{e}"),
                }
            })?;
            if inflated.len() != raw_len {
                return Err(VaultError::CorruptedChunk {
                    chunk_id: expected_id.to_owned(),
                    detail: format!(
                        "数据块解压长度不匹配（期望 {raw_len}，实际 {}）",
                        inflated.len()
                    ),
                });
            }
            inflated
        } else {
            if payload.len() != raw_len {
                return Err(VaultError::CorruptedChunk {
                    chunk_id: expected_id.to_owned(),
                    detail: format!(
                        "数据块明文长度不匹配（期望 {raw_len}，实际 {}）",
                        payload.len()
                    ),
                });
            }
            payload
        };

        let actual_id = self.chunk_id(&plaintext);
        if actual_id != expected_id {
            return Err(VaultError::CorruptedChunk {
                chunk_id: expected_id.to_owned(),
                detail: "数据块内容摘要与对象标识不匹配".into(),
            });
        }
        Ok(plaintext)
    }
}

#[inline]
fn ct_eq_32(a: &[u8; 32], b: &[u8]) -> bool {
    if b.len() != 32 {
        return false;
    }
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

/// Atomically replace `dest` with `tmp` (which must already be synced and closed).
pub(crate) fn replace_file_atomic(tmp: &Path, dest: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
        const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn MoveFileExW(src: *const u16, dst: *const u16, flags: u32) -> i32;
        }
        let src_w: Vec<u16> = tmp.as_os_str().encode_wide().chain([0]).collect();
        let dst_w: Vec<u16> = dest.as_os_str().encode_wide().chain([0]).collect();
        let ok = unsafe {
            MoveFileExW(
                src_w.as_ptr(),
                dst_w.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if ok != 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
    #[cfg(not(windows))]
    {
        fs::rename(tmp, dest)
    }
}

/// Write `bytes` to a same-directory temp file, fsync, and atomically replace `dest`.
pub(crate) fn write_file_atomic_replace(
    dir: &Path,
    prefix: &str,
    dest: &Path,
    bytes: &[u8],
) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    let mut tmp = tempfile::Builder::new().prefix(prefix).tempfile_in(dir)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    let tmp_path = tmp.into_temp_path();
    if let Err(e) = replace_file_atomic(&tmp_path, dest) {
        return Err(e);
    }
    // `tmp_path` has been moved to `dest`; disable auto-delete on Drop.
    let _ = tmp_path.keep();
    Ok(())
}

/// Open or create a lock file for OS-level shared/exclusive locking.
pub(crate) fn open_lock_file(path: &Path) -> std::io::Result<File> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
}
