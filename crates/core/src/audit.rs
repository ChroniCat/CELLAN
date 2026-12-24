//! 不可篡改审计日志核心引擎（Tamper-Evident Audit Log）
//!
//! 设计目标（去中心化、单文件内嵌、有界体积、防抵赖与篡改必露馅）：
//! 1. **内嵌于 `.xlsx` 标准 OOXML Custom XML 部件**：`customXml/cellanAudit.xml`（兼容 Excel/WPS，
//!    即使被 Excel 重命名为 `customXml/itemN.xml` 也能按命名空间 `urn:cellan:audit:v1` 精准识别），
//!    并辅以 `docProps/custom.xml` 中的轻量标记 `_sc_audit_meta` 用于检测外部软件剥离审计部件。
//! 2. **防无限增长（有界体积）**：
//!    - 按「保存（Commit）」合并净变更，抵消会话内中间修改；
//!    - 字典去重作者/工作表名 + 单次大块变更截断摘要（保留全量 `overflow_digest`）+ 紧凑二进制 Delta-Varint
//!      编码单元格溯源表（`BlameMap`）+ DEFLATE 压缩；
//!    - 超出体积上限（默认 512 KB）或条数上限（默认 500 条）时，自动将最老提交折叠为带哈希锚点与
//!      Merkle 根的 `AuditRollup` 归档节点，链条永不断裂，且支持导出/验证 `.cellan-audit` 冷归档包。
//! 3. **密码学防篡改与不可抵赖**：
//!    - 哈希链（`prev_hash` + 单调 `seq`）防止删改历史记录；
//!    - 业务数据规范化状态根（`state_hash`）绑定整本工作簿的值、公式、结构、合并区、名称与保护状态，
//!      一旦绕过 CELLAN 用 Excel/WPS 偷偷改数，重新打开立即告警；
//!    - Windows CNG（`bcrypt.dll`）原生 ECDSA P-256 非对称签名与验签（零外部依赖，支持离线构建），
//!      支持多人协作提交的联署签名（`CoSignerAttestation`）与 Windows DPAPI 私钥保护。

use crate::audit_ops::{CellLineage, KeptCellSelector, KeptCells, KIND_OVERFLOW, KIND_STRUCTURAL};
use crate::model::{Cell, Sheet, Value, Workbook};
use crate::store::{CellView, PAGE_ROWS};
use anyhow::{Context, Result};
use base64::Engine as _;
use flate2::read::DeflateDecoder;
use flate2::write::DeflateEncoder;
use flate2::Compression;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{Read, Seek, Write};
use std::path::Path;
use std::sync::Arc;

pub const AUDIT_FORMAT_VERSION: u16 = 2;
pub const AUDIT_XML_NS: &str = "urn:cellan:audit:v1";
pub const AUDIT_CUSTOM_XML_PART: &str = "customXml/cellanAudit.xml";
pub const AUDIT_CUSTOM_XML_PROPS_PART: &str = "customXml/cellanAuditProps.xml";
pub const AUDIT_CUSTOM_XML_RELS_PART: &str = "customXml/_rels/cellanAudit.xml.rels";
pub const AUDIT_CUSTOM_PROP_NAME: &str = "_sc_audit_meta";
pub const GENESIS_HASH: &str = "0000000000000000000000000000000000000000000000000000000000000000";

/// 紧凑二进制载荷魔数
const PAYLOAD_MAGIC: &[u8; 8] = b"CLNAUD01";
/// 默认内嵌压缩后体积硬上限（512 KB）
pub const DEFAULT_MAX_EMBEDDED_BYTES: u32 = 512 * 1024;
/// 默认内嵌保留的详细提交条数上限
pub const DEFAULT_MAX_DETAILED_COMMITS: u32 = 500;
/// 单次提交明细最多精确记录多少个变更单元格（超出部分以摘要 + SHA-256 覆盖）
pub const MAX_COMMIT_CELLS: usize = 120;
/// 审计快照里单个文本值的最大保留字节数
pub const MAX_SNAP_TEXT_LEN: usize = 512;
/// 单元格最后修改溯源表（Blame）条数硬上限
pub const MAX_BLAME_ENTRIES: usize = 100_000;
/// 允许的局域网本机时钟误差（60 秒内不报时钟倒退）
/// 本机归档持续写入失败时，内存中最多保留的待归档批次
const MAX_UNARCHIVED: usize = 64;
const CLOCK_SKEW_TOLERANCE_MS: u64 = 60_000;

// ---------------------------------------------------------------------------
// 密码学原语：Windows CNG (bcrypt.dll) ECDSA P-256 签名/验签 + DPAPI 保护
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuditKeyPair {
    /// 64 字节未压缩公钥 X||Y 的小写十六进制（128 字符）
    pub pubkey_hex: String,
    /// Windows CNG ECCPRIVATEBLOB 载荷：X(32) || Y(32) || d(32)
    pub priv_blob: [u8; 96],
}

impl AuditKeyPair {
    pub fn fingerprint(&self) -> String {
        pubkey_fingerprint(&self.pubkey_hex)
    }

    pub fn sign_digest(&self, digest: &[u8; 32]) -> Result<String> {
        let sig = crypto_cng::sign_p256_sha256(&self.priv_blob, digest)?;
        Ok(hex_encode(&sig))
    }

    pub fn from_priv_blob(priv_blob: [u8; 96]) -> Result<Self> {
        let pubkey_hex = hex_encode(&priv_blob[..64]);
        let kp = Self { pubkey_hex, priv_blob };
        // 自检密钥对可用性
        let probe = [0x42u8; 32];
        let sig = kp.sign_digest(&probe).context("本地审计私钥格式无效")?;
        anyhow::ensure!(
            verify_digest_hex(&kp.pubkey_hex, &probe, &sig),
            "本地审计密钥对自检验签失败"
        );
        Ok(kp)
    }
}

pub fn generate_keypair() -> Result<AuditKeyPair> {
    let priv_blob = crypto_cng::generate_p256_keypair()?;
    let pubkey_hex = hex_encode(&priv_blob[..64]);
    Ok(AuditKeyPair { pubkey_hex, priv_blob })
}

pub fn verify_digest_hex(pubkey_hex: &str, digest: &[u8; 32], sig_hex: &str) -> bool {
    let Some(pub_bytes) = hex_decode_64(pubkey_hex) else {
        return false;
    };
    let Some(sig_bytes) = hex_decode_64(sig_hex) else {
        return false;
    };
    crypto_cng::verify_p256_sha256(&pub_bytes, digest, &sig_bytes)
}

pub fn pubkey_fingerprint(pubkey_hex: &str) -> String {
    let mut h = Sha256::new();
    h.update(b"cellan-key-fp-v1:");
    h.update(pubkey_hex.to_ascii_lowercase().as_bytes());
    let d = h.finalize();
    format!(
        "{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}",
        d[0], d[1], d[2], d[3], d[4], d[5], d[6], d[7]
    )
}

pub fn dpapi_protect(plaintext: &[u8], entropy: &[u8]) -> Result<Vec<u8>> {
    crypto_cng::dpapi_protect(plaintext, entropy)
}

pub fn dpapi_unprotect(ciphertext: &[u8], entropy: &[u8]) -> Result<Vec<u8>> {
    crypto_cng::dpapi_unprotect(ciphertext, entropy)
}

#[cfg(windows)]
mod crypto_cng {
    use anyhow::{bail, Result};
    use core::ffi::c_void;

    type NtStatus = i32;
    type AlgHandle = *mut c_void;
    type KeyHandle = *mut c_void;

    const BCRYPT_ECDSA_PUBLIC_P256_MAGIC: u32 = 0x3153_4345; // "ECS1"
    const BCRYPT_ECDSA_PRIVATE_P256_MAGIC: u32 = 0x3253_4345; // "ECS2"

    #[link(name = "bcrypt")]
    unsafe extern "system" {
        fn BCryptOpenAlgorithmProvider(
            ph_algorithm: *mut AlgHandle,
            psz_alg_id: *const u16,
            psz_implementation: *const u16,
            dw_flags: u32,
        ) -> NtStatus;
        fn BCryptCloseAlgorithmProvider(h_algorithm: AlgHandle, dw_flags: u32) -> NtStatus;
        fn BCryptGenerateKeyPair(
            h_algorithm: AlgHandle,
            ph_key: *mut KeyHandle,
            dw_length: u32,
            dw_flags: u32,
        ) -> NtStatus;
        fn BCryptFinalizeKeyPair(h_key: KeyHandle, dw_flags: u32) -> NtStatus;
        fn BCryptExportKey(
            h_key: KeyHandle,
            h_export_key: KeyHandle,
            psz_blob_type: *const u16,
            pb_output: *mut u8,
            cb_output: u32,
            pcb_result: *mut u32,
            dw_flags: u32,
        ) -> NtStatus;
        fn BCryptImportKeyPair(
            h_algorithm: AlgHandle,
            h_import_key: KeyHandle,
            psz_blob_type: *const u16,
            ph_key: *mut KeyHandle,
            pb_input: *const u8,
            cb_input: u32,
            dw_flags: u32,
        ) -> NtStatus;
        fn BCryptDestroyKey(h_key: KeyHandle) -> NtStatus;
        fn BCryptSignHash(
            h_key: KeyHandle,
            p_padding_info: *const c_void,
            pb_input: *const u8,
            cb_input: u32,
            pb_output: *mut u8,
            cb_output: u32,
            pcb_result: *mut u32,
            dw_flags: u32,
        ) -> NtStatus;
        fn BCryptVerifySignature(
            h_key: KeyHandle,
            p_padding_info: *const c_void,
            pb_hash: *const u8,
            cb_hash: u32,
            pb_signature: *const u8,
            cb_signature: u32,
            dw_flags: u32,
        ) -> NtStatus;
    }

    #[repr(C)]
    struct CryptDataBlob {
        cb_data: u32,
        pb_data: *mut u8,
    }

    #[link(name = "crypt32")]
    unsafe extern "system" {
        fn CryptProtectData(
            p_data_in: *const CryptDataBlob,
            sz_data_descr: *const u16,
            p_optional_entropy: *const CryptDataBlob,
            pv_reserved: *mut c_void,
            p_prompt_struct: *const c_void,
            dw_flags: u32,
            p_data_out: *mut CryptDataBlob,
        ) -> i32;
        fn CryptUnprotectData(
            p_data_in: *const CryptDataBlob,
            ppsz_data_descr: *mut *mut u16,
            p_optional_entropy: *const CryptDataBlob,
            pv_reserved: *mut c_void,
            p_prompt_struct: *const c_void,
            dw_flags: u32,
            p_data_out: *mut CryptDataBlob,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LocalFree(h_mem: *mut c_void) -> *mut c_void;
    }

    fn wide_z(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(core::iter::once(0)).collect()
    }

    struct AlgGuard(AlgHandle);
    impl Drop for AlgGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    let _ = BCryptCloseAlgorithmProvider(self.0, 0);
                }
            }
        }
    }

    struct KeyGuard(KeyHandle);
    impl Drop for KeyGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    let _ = BCryptDestroyKey(self.0);
                }
            }
        }
    }

    fn open_p256() -> Result<AlgGuard> {
        let alg_name = wide_z("ECDSA_P256");
        let mut alg: AlgHandle = core::ptr::null_mut();
        let st = unsafe {
            BCryptOpenAlgorithmProvider(&mut alg, alg_name.as_ptr(), core::ptr::null(), 0)
        };
        if st != 0 || alg.is_null() {
            bail!("打开 Windows CNG ECDSA_P256 算法提供器失败 (NTSTATUS=0x{st:08x})");
        }
        Ok(AlgGuard(alg))
    }

    pub fn generate_p256_keypair() -> Result<[u8; 96]> {
        let alg = open_p256()?;
        let mut key: KeyHandle = core::ptr::null_mut();
        let st = unsafe { BCryptGenerateKeyPair(alg.0, &mut key, 256, 0) };
        if st != 0 || key.is_null() {
            bail!("生成 ECDSA P-256 密钥对失败 (NTSTATUS=0x{st:08x})");
        }
        let key = KeyGuard(key);
        let st = unsafe { BCryptFinalizeKeyPair(key.0, 0) };
        if st != 0 {
            bail!("定型 ECDSA P-256 密钥对失败 (NTSTATUS=0x{st:08x})");
        }
        let blob_type = wide_z("ECCPRIVATEBLOB");
        let mut buf = [0u8; 8 + 96];
        let mut got = 0u32;
        let st = unsafe {
            BCryptExportKey(
                key.0,
                core::ptr::null_mut(),
                blob_type.as_ptr(),
                buf.as_mut_ptr(),
                buf.len() as u32,
                &mut got,
                0,
            )
        };
        if st != 0 || got != 104 {
            bail!("导出 ECDSA P-256 私钥块失败 (NTSTATUS=0x{st:08x}, len={got})");
        }
        let mut out = [0u8; 96];
        out.copy_from_slice(&buf[8..104]);
        Ok(out)
    }

    pub fn sign_p256_sha256(priv_blob: &[u8; 96], digest: &[u8; 32]) -> Result<[u8; 64]> {
        let alg = open_p256()?;
        let blob_type = wide_z("ECCPRIVATEBLOB");
        let mut raw = [0u8; 8 + 96];
        raw[0..4].copy_from_slice(&BCRYPT_ECDSA_PRIVATE_P256_MAGIC.to_le_bytes());
        raw[4..8].copy_from_slice(&32u32.to_le_bytes());
        raw[8..104].copy_from_slice(priv_blob);

        let mut key: KeyHandle = core::ptr::null_mut();
        let st = unsafe {
            BCryptImportKeyPair(
                alg.0,
                core::ptr::null_mut(),
                blob_type.as_ptr(),
                &mut key,
                raw.as_ptr(),
                raw.len() as u32,
                0,
            )
        };
        if st != 0 || key.is_null() {
            bail!("导入 ECDSA P-256 私钥失败 (NTSTATUS=0x{st:08x})");
        }
        let key = KeyGuard(key);
        let mut sig = [0u8; 64];
        let mut got = 0u32;
        let st = unsafe {
            BCryptSignHash(
                key.0,
                core::ptr::null(),
                digest.as_ptr(),
                digest.len() as u32,
                sig.as_mut_ptr(),
                sig.len() as u32,
                &mut got,
                0,
            )
        };
        if st != 0 || got != 64 {
            bail!("ECDSA P-256 签名失败 (NTSTATUS=0x{st:08x}, len={got})");
        }
        Ok(sig)
    }

    pub fn verify_p256_sha256(pubkey_xy: &[u8; 64], digest: &[u8; 32], sig_rs: &[u8; 64]) -> bool {
        let Ok(alg) = open_p256() else {
            return false;
        };
        let blob_type = wide_z("ECCPUBLICBLOB");
        let mut raw = [0u8; 8 + 64];
        raw[0..4].copy_from_slice(&BCRYPT_ECDSA_PUBLIC_P256_MAGIC.to_le_bytes());
        raw[4..8].copy_from_slice(&32u32.to_le_bytes());
        raw[8..72].copy_from_slice(pubkey_xy);

        let mut key: KeyHandle = core::ptr::null_mut();
        let st = unsafe {
            BCryptImportKeyPair(
                alg.0,
                core::ptr::null_mut(),
                blob_type.as_ptr(),
                &mut key,
                raw.as_ptr(),
                raw.len() as u32,
                0,
            )
        };
        if st != 0 || key.is_null() {
            return false;
        }
        let key = KeyGuard(key);
        let verify_st = unsafe {
            BCryptVerifySignature(
                key.0,
                core::ptr::null(),
                digest.as_ptr(),
                digest.len() as u32,
                sig_rs.as_ptr(),
                sig_rs.len() as u32,
                0,
            )
        };
        verify_st == 0
    }

    pub struct BatchVerifier {
        alg: Option<AlgGuard>,
        blob_type: Vec<u16>,
        keys: std::collections::HashMap<[u8; 64], Option<KeyGuard>>,
    }

    impl BatchVerifier {
        pub fn new() -> Self {
            Self {
                alg: open_p256().ok(),
                blob_type: wide_z("ECCPUBLICBLOB"),
                keys: std::collections::HashMap::new(),
            }
        }

        pub fn verify_p256_sha256(
            &mut self,
            pubkey_xy: &[u8; 64],
            digest: &[u8; 32],
            sig_rs: &[u8; 64],
        ) -> bool {
            let Some(alg) = &self.alg else {
                return false;
            };
            let alg_h = alg.0;
            let blob_ptr = self.blob_type.as_ptr();
            let entry = self.keys.entry(*pubkey_xy).or_insert_with(|| {
                let mut raw = [0u8; 8 + 64];
                raw[0..4].copy_from_slice(&BCRYPT_ECDSA_PUBLIC_P256_MAGIC.to_le_bytes());
                raw[4..8].copy_from_slice(&32u32.to_le_bytes());
                raw[8..72].copy_from_slice(pubkey_xy);
                let mut key: KeyHandle = core::ptr::null_mut();
                let st = unsafe {
                    BCryptImportKeyPair(
                        alg_h,
                        core::ptr::null_mut(),
                        blob_ptr,
                        &mut key,
                        raw.as_ptr(),
                        raw.len() as u32,
                        0,
                    )
                };
                if st != 0 || key.is_null() {
                    None
                } else {
                    Some(KeyGuard(key))
                }
            });
            let Some(key) = entry.as_ref() else {
                return false;
            };
            let verify_st = unsafe {
                BCryptVerifySignature(
                    key.0,
                    core::ptr::null(),
                    digest.as_ptr(),
                    digest.len() as u32,
                    sig_rs.as_ptr(),
                    sig_rs.len() as u32,
                    0,
                )
            };
            verify_st == 0
        }
    }

    pub fn dpapi_protect(plaintext: &[u8], entropy: &[u8]) -> Result<Vec<u8>> {
        const CRYPTPROTECT_UI_FORBIDDEN: u32 = 0x1;
        let in_blob = CryptDataBlob {
            cb_data: plaintext.len() as u32,
            pb_data: plaintext.as_ptr() as *mut u8,
        };
        let ent_blob = CryptDataBlob {
            cb_data: entropy.len() as u32,
            pb_data: entropy.as_ptr() as *mut u8,
        };
        let descr = wide_z("CELLAN Audit Signing Key");
        let mut out_blob = CryptDataBlob { cb_data: 0, pb_data: core::ptr::null_mut() };
        let ok = unsafe {
            CryptProtectData(
                &in_blob,
                descr.as_ptr(),
                if entropy.is_empty() { core::ptr::null() } else { &ent_blob },
                core::ptr::null_mut(),
                core::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out_blob,
            )
        };
        if ok == 0 || out_blob.pb_data.is_null() {
            bail!("Windows DPAPI 加密本地签名密钥失败");
        }
        let slice = unsafe { core::slice::from_raw_parts(out_blob.pb_data, out_blob.cb_data as usize) };
        let res = slice.to_vec();
        unsafe {
            let _ = LocalFree(out_blob.pb_data as *mut c_void);
        }
        Ok(res)
    }

    pub fn dpapi_unprotect(ciphertext: &[u8], entropy: &[u8]) -> Result<Vec<u8>> {
        const CRYPTPROTECT_UI_FORBIDDEN: u32 = 0x1;
        let in_blob = CryptDataBlob {
            cb_data: ciphertext.len() as u32,
            pb_data: ciphertext.as_ptr() as *mut u8,
        };
        let ent_blob = CryptDataBlob {
            cb_data: entropy.len() as u32,
            pb_data: entropy.as_ptr() as *mut u8,
        };
        let mut out_blob = CryptDataBlob { cb_data: 0, pb_data: core::ptr::null_mut() };
        let ok = unsafe {
            CryptUnprotectData(
                &in_blob,
                core::ptr::null_mut(),
                if entropy.is_empty() { core::ptr::null() } else { &ent_blob },
                core::ptr::null_mut(),
                core::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out_blob,
            )
        };
        if ok == 0 || out_blob.pb_data.is_null() {
            bail!("Windows DPAPI 解密本地签名密钥失败（可能更换了 Windows 用户账户）");
        }
        let slice = unsafe { core::slice::from_raw_parts(out_blob.pb_data, out_blob.cb_data as usize) };
        let res = slice.to_vec();
        unsafe {
            let _ = LocalFree(out_blob.pb_data as *mut c_void);
        }
        Ok(res)
    }
}

#[cfg(not(windows))]
mod crypto_cng {
    use anyhow::Result;
    use sha2::{Digest, Sha256};

    pub fn generate_p256_keypair() -> Result<[u8; 96]> {
        let mut blob = [0u8; 96];
        getrandom::fill(&mut blob).map_err(|e| anyhow::anyhow!("随机数失败: {e}"))?;
        let d_pub = Sha256::digest(&blob[64..96]);
        let d_pub2 = Sha256::digest(&d_pub);
        blob[0..32].copy_from_slice(&d_pub);
        blob[32..64].copy_from_slice(&d_pub2);
        Ok(blob)
    }

    pub fn sign_p256_sha256(priv_blob: &[u8; 96], digest: &[u8; 32]) -> Result<[u8; 64]> {
        let mut sig = [0u8; 64];
        let mut h1 = Sha256::new();
        h1.update(b"nonwin-fallback-sig-1:");
        h1.update(&priv_blob[0..64]);
        h1.update(digest);
        sig[0..32].copy_from_slice(&h1.finalize());
        let mut h2 = Sha256::new();
        h2.update(b"nonwin-fallback-sig-2:");
        h2.update(&priv_blob[0..64]);
        h2.update(digest);
        sig[32..64].copy_from_slice(&h2.finalize());
        Ok(sig)
    }

    pub fn verify_p256_sha256(pubkey_xy: &[u8; 64], digest: &[u8; 32], sig_rs: &[u8; 64]) -> bool {
        let mut expect = [0u8; 64];
        let mut h1 = Sha256::new();
        h1.update(b"nonwin-fallback-sig-1:");
        h1.update(pubkey_xy);
        h1.update(digest);
        expect[0..32].copy_from_slice(&h1.finalize());
        let mut h2 = Sha256::new();
        h2.update(b"nonwin-fallback-sig-2:");
        h2.update(pubkey_xy);
        h2.update(digest);
        expect[32..64].copy_from_slice(&h2.finalize());
        expect == *sig_rs
    }

    pub struct BatchVerifier;

    impl BatchVerifier {
        pub fn new() -> Self {
            Self
        }

        pub fn verify_p256_sha256(
            &mut self,
            pubkey_xy: &[u8; 64],
            digest: &[u8; 32],
            sig_rs: &[u8; 64],
        ) -> bool {
            verify_p256_sha256(pubkey_xy, digest, sig_rs)
        }
    }

    pub fn dpapi_protect(plaintext: &[u8], _entropy: &[u8]) -> Result<Vec<u8>> {
        Ok(plaintext.to_vec())
    }

    pub fn dpapi_unprotect(ciphertext: &[u8], _entropy: &[u8]) -> Result<Vec<u8>> {
        Ok(ciphertext.to_vec())
    }
}

// ---------------------------------------------------------------------------
// 核心数据结构
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct AuditAuthor {
    #[serde(rename = "n")]
    pub display_name: String,
    #[serde(rename = "u", default)]
    pub os_user: String,
    #[serde(rename = "m", default)]
    pub machine: String,
    /// 64 字节 ECDSA P-256 公钥十六进制（128 字符）
    #[serde(rename = "k")]
    pub pubkey_hex: String,
}

impl AuditAuthor {
    pub fn fingerprint(&self) -> String {
        pubkey_fingerprint(&self.pubkey_hex)
    }

    pub fn short_label(&self) -> String {
        let name = if self.display_name.trim().is_empty() {
            if self.os_user.is_empty() { "未知用户" } else { self.os_user.as_str() }
        } else {
            self.display_name.as_str()
        };
        if self.machine.is_empty() {
            name.to_string()
        } else {
            format!("{name} ({})", self.machine)
        }
    }
}

/// 紧凑单元格语义快照（不含样式）
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub enum AuditSnap {
    #[default]
    #[serde(rename = "e")]
    Empty,
    #[serde(rename = "n")]
    Num(f64),
    #[serde(rename = "s")]
    Text(String),
    #[serde(rename = "b")]
    Bool(bool),
    #[serde(rename = "x")]
    Err(String),
    #[serde(rename = "f")]
    Formula(String),
}

impl AuditSnap {
    pub fn from_cell_view(v: Option<CellView<'_>>) -> Self {
        let Some(v) = v else {
            return Self::Empty;
        };
        if let Some(f) = v.formula() {
            return Self::Formula(normalize_formula_for_audit(f));
        }
        Self::from_value(&v.value())
    }

    pub fn from_cell(c: Option<&Cell>) -> Self {
        let Some(c) = c else {
            return Self::Empty;
        };
        if let Some(f) = c.formula.as_deref() {
            return Self::Formula(normalize_formula_for_audit(f));
        }
        Self::from_value(&c.value)
    }

    pub fn from_value(v: &Value) -> Self {
        match v {
            Value::Empty => Self::Empty,
            Value::Number(n) => {
                if !n.is_finite() {
                    // 与 xlsx_fresh 落盘规则保持一致：NaN / ±Infinity 落盘为错误单元格 #NUM!
                    Self::Err("#NUM!".into())
                } else {
                    let norm = if *n == 0.0 { 0.0 } else { *n };
                    Self::Num(norm)
                }
            }
            Value::Bool(b) => Self::Bool(*b),
            Value::Error(e) => Self::Err(e.text().to_string()),
            Value::Text(s) => {
                let norm = normalize_text_for_audit(s);
                if norm.is_empty() {
                    Self::Empty
                } else {
                    Self::Text(truncate_snap_text(&norm))
                }
            }
        }
    }

    pub fn summary(&self) -> String {
        match self {
            Self::Empty => "(空)".into(),
            Self::Num(n) => crate::model::format_number(*n),
            Self::Text(s) => format_snap_text_summary(s),
            Self::Bool(b) => if *b { "TRUE".into() } else { "FALSE".into() },
            Self::Err(e) => e.clone(),
            Self::Formula(f) => f.clone(),
        }
    }

    fn write_canonical(&self, h: &mut Sha256) {
        self.write_canonical_to(|b| h.update(b));
    }

    fn write_canonical_to(&self, mut w: impl FnMut(&[u8])) {
        match self {
            Self::Empty => w(b"E;"),
            Self::Num(n) => {
                w(b"N:");
                let bits = canonical_f64_bits(*n);
                w(&bits.to_le_bytes());
                w(b";");
            }
            Self::Text(s) => {
                w(b"S:");
                w(&(s.len() as u32).to_le_bytes());
                w(s.as_bytes());
                w(b";");
            }
            Self::Bool(b) => {
                w(if *b { b"B:1;" } else { b"B:0;" });
            }
            Self::Err(e) => {
                w(b"X:");
                w(&(e.len() as u32).to_le_bytes());
                w(e.as_bytes());
                w(b";");
            }
            Self::Formula(f) => {
                w(b"F:");
                w(&(f.len() as u32).to_le_bytes());
                w(f.as_bytes());
                w(b";");
            }
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct AuditCellChange {
    #[serde(rename = "s")]
    pub sheet_idx: u16,
    #[serde(rename = "r")]
    pub row: u32,
    #[serde(rename = "c")]
    pub col: u32,
    #[serde(rename = "b")]
    pub before: AuditSnap,
    #[serde(rename = "a")]
    pub after: AuditSnap,
    #[serde(rename = "u")]
    pub author_idx: u16,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuditBulkOp {
    #[serde(rename = "u")]
    pub author_idx: u16,
    #[serde(rename = "s")]
    pub sheet_idx: u16,
    #[serde(rename = "k")]
    pub kind: String,
    #[serde(rename = "m")]
    pub summary: String,
    #[serde(rename = "d", default, skip_serializing_if = "String::is_empty")]
    pub range_digest: String,
}

/// 局域网协作多作者联署证明
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CoSignerAttestation {
    #[serde(rename = "u")]
    pub author_idx: u16,
    #[serde(rename = "n")]
    pub change_count: u32,
    #[serde(rename = "d")]
    pub changes_digest: String,
    #[serde(rename = "g", default, skip_serializing_if = "String::is_empty")]
    pub sig_hex: String,
    /// `true` 表示由该协作者本人私钥签名；`false` 表示仅由保存宿主代为署名（如对方已离线或旧版客户端）
    #[serde(rename = "p", default)]
    pub attested_by_peer: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct AuditCommit {
    #[serde(rename = "q")]
    pub seq: u64,
    #[serde(rename = "t")]
    pub ts_ms: u64,
    #[serde(rename = "p")]
    pub prev_hash: String,
    #[serde(rename = "st")]
    pub state_hash: String,
    /// 若打开文件时检测到绕过审计的外部修改（Excel/WPS 等），在后续合规保存时永久记下当时观察到的外部状态哈希
    #[serde(rename = "eg", default, skip_serializing_if = "Option::is_none")]
    pub external_gap_hash: Option<String>,
    #[serde(rename = "u")]
    pub committer_idx: u16,
    #[serde(rename = "ac")]
    pub action: String,
    #[serde(rename = "cs", default, skip_serializing_if = "Vec::is_empty")]
    pub cells: Vec<AuditCellChange>,
    #[serde(rename = "tc", default)]
    pub total_cell_changes: u32,
    #[serde(rename = "od", default, skip_serializing_if = "String::is_empty")]
    pub overflow_digest: String,
    #[serde(rename = "bo", default, skip_serializing_if = "Vec::is_empty")]
    pub bulk_ops: Vec<AuditBulkOp>,
    #[serde(rename = "co", default, skip_serializing_if = "Vec::is_empty")]
    pub co_signers: Vec<CoSignerAttestation>,
    /// 是否从此提交起启用严格防篡改告警（外部软件修改/剥离触发红警）；`false` 时跳过序列化以与旧 v2 完全兼容
    #[serde(rename = "sa", default, skip_serializing_if = "std::ops::Not::not")]
    pub strict_alert: bool,
    #[serde(rename = "h")]
    pub commit_hash: String,
    #[serde(rename = "g")]
    pub sig_hex: String,
}

impl AuditCommit {
    pub fn compute_hash(&self, doc_id: &str) -> [u8; 32] {
        let mut h = Sha256::new();
        h.update(b"CELLAN-AUDIT-COMMIT-V1\n");
        write_str(&mut h, doc_id);
        h.update(self.seq.to_le_bytes());
        h.update(self.ts_ms.to_le_bytes());
        write_str(&mut h, &self.prev_hash);
        write_str(&mut h, &self.state_hash);
        match &self.external_gap_hash {
            Some(eg) => {
                h.update([1u8]);
                write_str(&mut h, eg);
            }
            None => h.update([0u8]),
        }
        h.update(self.committer_idx.to_le_bytes());
        write_str(&mut h, &self.action);
        h.update((self.cells.len() as u32).to_le_bytes());
        for ch in &self.cells {
            h.update(ch.sheet_idx.to_le_bytes());
            h.update(ch.row.to_le_bytes());
            h.update(ch.col.to_le_bytes());
            ch.before.write_canonical(&mut h);
            ch.after.write_canonical(&mut h);
            h.update(ch.author_idx.to_le_bytes());
        }
        h.update(self.total_cell_changes.to_le_bytes());
        write_str(&mut h, &self.overflow_digest);
        h.update((self.bulk_ops.len() as u32).to_le_bytes());
        for op in &self.bulk_ops {
            h.update(op.author_idx.to_le_bytes());
            h.update(op.sheet_idx.to_le_bytes());
            write_str(&mut h, &op.kind);
            write_str(&mut h, &op.summary);
            write_str(&mut h, &op.range_digest);
        }
        h.update((self.co_signers.len() as u32).to_le_bytes());
        for co in &self.co_signers {
            h.update(co.author_idx.to_le_bytes());
            h.update(co.change_count.to_le_bytes());
            write_str(&mut h, &co.changes_digest);
            write_str(&mut h, &co.sig_hex);
            h.update([u8::from(co.attested_by_peer)]);
        }
        if self.strict_alert {
            h.update(b"strict-alert:1");
        }
        h.finalize().into()
    }
}

/// 滚动归档折叠节点（封顶内嵌体积同时维持哈希链连续性）
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuditRollup {
    #[serde(rename = "fq")]
    pub from_seq: u64,
    #[serde(rename = "tq")]
    pub to_seq: u64,
    #[serde(rename = "ft")]
    pub from_ts_ms: u64,
    #[serde(rename = "tt")]
    pub to_ts_ms: u64,
    #[serde(rename = "pa")]
    pub prev_anchor_hash: String,
    #[serde(rename = "ah")]
    pub anchor_hash: String,
    #[serde(rename = "mr")]
    pub commit_merkle_root: String,
    #[serde(rename = "ac")]
    pub author_counts: Vec<(u16, u32)>,
    #[serde(rename = "tc")]
    pub total_cell_changes: u64,
    #[serde(rename = "cu")]
    pub compacted_by_idx: u16,
    #[serde(rename = "ct")]
    pub compacted_ts_ms: u64,
    #[serde(rename = "h")]
    pub rollup_hash: String,
    #[serde(rename = "g")]
    pub sig_hex: String,
}

impl AuditRollup {
    pub fn compute_hash(&self, doc_id: &str) -> [u8; 32] {
        let mut h = Sha256::new();
        h.update(b"CELLAN-AUDIT-ROLLUP-V1\n");
        write_str(&mut h, doc_id);
        h.update(self.from_seq.to_le_bytes());
        h.update(self.to_seq.to_le_bytes());
        h.update(self.from_ts_ms.to_le_bytes());
        h.update(self.to_ts_ms.to_le_bytes());
        write_str(&mut h, &self.prev_anchor_hash);
        write_str(&mut h, &self.anchor_hash);
        write_str(&mut h, &self.commit_merkle_root);
        h.update((self.author_counts.len() as u32).to_le_bytes());
        for &(au, cnt) in &self.author_counts {
            h.update(au.to_le_bytes());
            h.update(cnt.to_le_bytes());
        }
        h.update(self.total_cell_changes.to_le_bytes());
        h.update(self.compacted_by_idx.to_le_bytes());
        h.update(self.compacted_ts_ms.to_le_bytes());
        h.finalize().into()
    }
}

/// 单元格级最后修改溯源记录（Blame）
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlameRecord {
    pub sheet_idx: u16,
    pub row: u32,
    pub col: u32,
    pub author_idx: u16,
    pub seq: u64,
    pub ts_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlameView {
    pub author: AuditAuthor,
    pub seq: u64,
    pub ts_ms: u64,
    /// `true` 表示该记录仅来自开启审计时的创世基线（#1），开启审计后尚未发生实际修改
    pub is_baseline: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CellHistoryHit {
    pub seq: u64,
    pub ts_ms: u64,
    pub action: String,
    pub author: AuditAuthor,
    pub before: AuditSnap,
    pub after: AuditSnap,
}

/// 独立可验证的冷归档包（`.cellan-audit`）
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct AuditColdArchive {
    pub version: u16,
    pub doc_id: String,
    pub author_dict: Vec<AuditAuthor>,
    pub sheet_dict: Vec<String>,
    pub rollup: AuditRollup,
    pub commits: Vec<Arc<AuditCommit>>,
}

/// 协作联署待提交输入
#[derive(Clone, Debug)]
pub struct PeerAttestationInput {
    pub author: AuditAuthor,
    pub changes_digest: String,
    pub sig_hex: String,
    pub attested_by_peer: bool,
}

/// 挂在 `Workbook` 上的审计状态（`Arc` 克隆零开销）
#[derive(Clone, Debug, Default)]
pub struct WorkbookAudit {
    pub log: Option<Arc<AuditLog>>,
    /// 若 `docProps/custom.xml` 留有 `_sc_audit_meta` 标记但 `customXml` 审计主体被剥离
    pub stripped_marker: Option<String>,
    /// 若 `customXml` 审计部件存在但解析/解压失败（疑似损坏或篡改）
    pub parse_error: Option<String>,
    /// 保存干净副本时置为 `true`：强制清除输出 `.xlsx` 中的所有审计部件与自定义属性标记
    pub strip_on_save: bool,
}

impl WorkbookAudit {
    pub fn is_enabled(&self) -> bool {
        self.log.is_some()
    }

    pub fn has_anomaly(&self) -> bool {
        self.stripped_marker.is_some() || self.parse_error.is_some()
    }
}

/// 主审计日志对象（内嵌于 `.xlsx` 的 `customXml/cellanAudit.xml`）
#[derive(Clone, Debug, PartialEq)]
pub struct AuditLog {
    pub version: u16,
    pub doc_id: String,
    pub created_ts_ms: u64,
    pub created_by_idx: u16,
    pub max_embedded_bytes: u32,
    pub max_detailed_commits: u32,
    pub author_dict: Vec<AuditAuthor>,
    pub sheet_dict: Vec<String>,
    /// 当前存活工作表名称 -> 持久化审计槽位 `sheet_idx`（跨重命名、新建同名表、保存与重开精确识别同一张表）
    pub live_sheet_slots: Vec<(String, u16)>,
    pub rollups: Vec<AuditRollup>,
    pub commits: Vec<Arc<AuditCommit>>,
    /// 按 `(sheet_idx, row, col)` 严格升序排列的单元格最后修改溯源表
    pub blame: Vec<BlameRecord>,
    /// 是否启用严格防篡改告警（`true` 时外部软件修改/剥离触发高危红警；`false` 时按 WPS/Excel 兼容的中性外部编辑提示处理）
    pub strict_tamper_alert: bool,
    /// 最近一次压缩落盘时刚被折叠掉的详细提交（供 UI 立即导出 `.cellan-audit` 冷归档，不重复写入 `.xlsx`）
    pub last_compacted: Option<Arc<AuditColdArchive>>,
    /// 已从文件折叠、尚未写入本机归档目录的明细（不写入 `.xlsx`；写入失败时留待下次保存重试）
    pub unarchived: Vec<Arc<AuditColdArchive>>,
    /// 等待随下一次提交签入的操作步骤（不写入 `.xlsx`；本身不会触发提交）
    pub staged_steps: Vec<crate::audit_ops::OpStep>,
    /// 紧凑编码字节缓存（按 128-bit 结构指纹自校验，避免 `compact_if_needed` / `verify_against_workbook` / 保存落盘重复执行 JSON + Varint + Level-6 DEFLATE）
    compact_cache: CompactBytesCache,
}

#[derive(Clone)]
struct CompactCacheEntry {
    epoch: u64,
    fp: Option<u128>,
    bytes: Arc<[u8]>,
}

struct CompactBytesCache {
    epoch: u64,
    sealed: bool,
    cached: std::sync::Mutex<Option<CompactCacheEntry>>,
}

impl Default for CompactBytesCache {
    fn default() -> Self {
        Self {
            epoch: 1,
            sealed: false,
            cached: std::sync::Mutex::new(None),
        }
    }
}

impl CompactBytesCache {
    #[inline]
    fn mark_mutated(&mut self) {
        self.epoch = self.epoch.wrapping_add(1).max(1);
        self.sealed = false;
        *self.cached.get_mut().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

impl Clone for CompactBytesCache {
    fn clone(&self) -> Self {
        let guard = self.cached.lock().unwrap_or_else(|e| e.into_inner());
        let carried = guard.as_ref().filter(|e| e.fp.is_some()).cloned();
        Self {
            epoch: self.epoch.wrapping_add(1).max(1),
            sealed: false,
            cached: std::sync::Mutex::new(carried),
        }
    }
}

impl PartialEq for CompactBytesCache {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl std::fmt::Debug for CompactBytesCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CompactBytesCache(..)")
    }
}

#[cfg(test)]
thread_local! {
    static COMPACT_ENCODE_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static COMPACT_KEY_SCAN_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

struct FastFp128 {
    h1: u64,
    h2: u64,
}

impl FastFp128 {
    #[inline]
    fn new() -> Self {
        Self {
            h1: 0x243f_6a88_85a3_08d3,
            h2: 0x1319_8a2e_0370_7344,
        }
    }

    #[inline]
    fn mix_u64(&mut self, v: u64) {
        const K1: u64 = 0x517c_c1b7_2722_0a95;
        const K2: u64 = 0x9e37_79b9_7f4a_7c15;
        self.h1 = (self.h1.rotate_left(5) ^ v).wrapping_mul(K1);
        self.h2 = (self.h2.rotate_right(7) ^ v.wrapping_add(K2)).wrapping_mul(K2);
    }

    #[inline]
    fn mix_bytes(&mut self, mut bytes: &[u8]) {
        self.mix_u64(bytes.len() as u64);
        while bytes.len() >= 8 {
            let v = u64::from_le_bytes(bytes[..8].try_into().unwrap());
            self.mix_u64(v);
            bytes = &bytes[8..];
        }
        if !bytes.is_empty() {
            let mut tail = [0u8; 8];
            tail[..bytes.len()].copy_from_slice(bytes);
            self.mix_u64(u64::from_le_bytes(tail));
        }
    }

    #[inline]
    fn mix_str(&mut self, s: &str) {
        self.mix_bytes(s.as_bytes());
    }

    #[inline]
    fn mix_snap(&mut self, snap: &AuditSnap) {
        match snap {
            AuditSnap::Empty => self.mix_u64(0),
            AuditSnap::Num(n) => {
                self.mix_u64(1);
                self.mix_u64(n.to_bits());
            }
            AuditSnap::Text(s) => {
                self.mix_u64(2);
                self.mix_str(s);
            }
            AuditSnap::Bool(b) => {
                self.mix_u64(3);
                self.mix_u64(u64::from(*b));
            }
            AuditSnap::Err(s) => {
                self.mix_u64(4);
                self.mix_str(s);
            }
            AuditSnap::Formula(s) => {
                self.mix_u64(5);
                self.mix_str(s);
            }
        }
    }

    #[inline]
    fn finish(self) -> u128 {
        ((self.h1 as u128) << 64) | (self.h2 as u128)
    }
}

/// 序列化用内部头结构（不含 `blame`，`blame` 走独立 Delta-Varint 二进制段）
#[derive(Serialize, Deserialize)]
struct AuditLogHeader {
    #[serde(rename = "v")]
    version: u16,
    #[serde(rename = "id")]
    doc_id: String,
    #[serde(rename = "ct")]
    created_ts_ms: u64,
    #[serde(rename = "cu")]
    created_by_idx: u16,
    #[serde(rename = "mb")]
    max_embedded_bytes: u32,
    #[serde(rename = "mc")]
    max_detailed_commits: u32,
    #[serde(rename = "ad")]
    author_dict: Vec<AuditAuthor>,
    #[serde(rename = "sd")]
    sheet_dict: Vec<String>,
    #[serde(rename = "ls", default, skip_serializing_if = "Vec::is_empty")]
    live_sheet_slots: Vec<(String, u16)>,
    #[serde(rename = "ro", default, skip_serializing_if = "Vec::is_empty")]
    rollups: Vec<AuditRollup>,
    #[serde(rename = "cm", default, skip_serializing_if = "Vec::is_empty")]
    commits: Vec<Arc<AuditCommit>>,
    #[serde(rename = "sa", default, skip_serializing_if = "std::ops::Not::not")]
    strict_tamper_alert: bool,
}

/// 当前工作簿单张表相对上次已提交基线的持久槽位绑定信息
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SheetAuditBinding {
    pub identity: u64,
    pub audit_slot_hint: Option<u16>,
    pub old_name: Option<String>,
    pub new_name: String,
}

/// 本次保存相比上次已落盘基线的净变更集
#[derive(Clone, Debug, Default)]
pub struct PendingAuditDelta {
    /// `(sheet_name, row, col, before, after, author)`
    pub cells: Vec<(String, u32, u32, AuditSnap, AuditSnap, AuditAuthor)>,
    /// `(sheet_name, author, kind, summary, range_digest)`
    pub bulk_ops: Vec<(String, AuditAuthor, String, String, String)>,
    /// 当前工作簿所有存活表的槽位继承/新建描述（用于重命名与新建同名表防串号）
    pub sheet_bindings: Vec<SheetAuditBinding>,
    /// 本次保存前最终留存（未被撤销）的插删行列结构操作：`(sheet_name, author, Structural)`
    pub structural_ops: Vec<(String, AuditAuthor, crate::structural::Structural)>,
    /// 与 `structural_ops` 一一对应的摘要补充（被删内容样本）；可短于前者
    pub structural_notes: Vec<String>,
}

impl PendingAuditDelta {
    pub fn is_empty(&self) -> bool {
        self.cells.is_empty() && self.bulk_ops.is_empty() && self.structural_ops.is_empty()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum AuditSeverity {
    Verified,
    Warning,
    Tampered,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuditIssueKind {
    BrokenHashChain,
    InvalidCommitSignature,
    InvalidRollupSignature,
    InvalidCoSignerSignature,
    ExternalModification,
    AuditStripped,
    CorruptPayload,
    RollbackDetected,
    /// The file at this path now belongs to another audit chain (or has none).
    PathReplaced,
    ForkDetected,
    ClockRollback,
    IdentityKeyChanged,
    HistoricalExternalGap,
    UnattestedCollabEdits,
    LegacyStateHashFormat,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuditIssue {
    pub severity: AuditSeverity,
    pub kind: AuditIssueKind,
    pub seq: Option<u64>,
    pub message: String,
}

#[derive(Clone, Debug)]
pub struct AuditVerification {
    pub severity: AuditSeverity,
    pub doc_id: Option<String>,
    pub head_seq: u64,
    pub head_hash: String,
    pub current_state_hash: String,
    pub expected_state_hash: Option<String>,
    pub embedded_bytes: usize,
    pub detailed_commit_count: usize,
    pub rolled_up_commit_count: u64,
    pub blame_count: usize,
    /// 当前核验对象是否处于严格防篡改告警模式
    pub strict_tamper_alert: bool,
    pub issues: Vec<AuditIssue>,
}

impl AuditVerification {
    pub fn has_external_gap(&self) -> bool {
        self.issues
            .iter()
            .any(|i| i.kind == AuditIssueKind::ExternalModification)
    }

    /// 是否需要弹出顶部横幅提醒：仅在真正高危（密码学篡改/回退/分叉，或严格防篡改文档被外部修改/剥离）
    /// 或同事签名密钥指纹突变（TOFU 身份异常）时弹横幅；普通审计文档经 WPS/Excel 修改或清除不弹顶部红/黄条。
    pub fn should_show_top_banner(&self) -> bool {
        self.severity == AuditSeverity::Tampered
            || self
                .issues
                .iter()
                .any(|i| i.kind == AuditIssueKind::IdentityKeyChanged)
    }

    /// 非严格模式下仅包含外部编辑/剥离/历史衔接等常规提示（无签名密钥变更等安全告警）
    pub fn is_external_or_info_only(&self) -> bool {
        self.severity == AuditSeverity::Warning
            && !self
                .issues
                .iter()
                .any(|i| i.kind == AuditIssueKind::IdentityKeyChanged)
    }

    pub fn push_issue(&mut self, issue: AuditIssue) {
        if issue.severity == AuditSeverity::Tampered {
            self.severity = AuditSeverity::Tampered;
        } else if issue.severity == AuditSeverity::Warning && self.severity == AuditSeverity::Verified {
            self.severity = AuditSeverity::Warning;
        }
        self.issues.push(issue);
    }

    /// True when the only alarm is that another file took over this path. The user can vouch
    /// for such a file; rollbacks, forks and broken chains can never be waved through.
    pub fn path_replacement_can_be_trusted(&self) -> bool {
        self.issues.iter().any(|i| i.kind == AuditIssueKind::PathReplaced)
            && !self.issues.iter().any(|i| {
                i.severity == AuditSeverity::Tampered && i.kind != AuditIssueKind::PathReplaced
            })
    }

    pub fn short_badge(&self) -> &'static str {
        match self.severity {
            AuditSeverity::Verified => "审计完整",
            AuditSeverity::Warning => "审计提醒",
            AuditSeverity::Tampered => "审计异常",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColdArchiveVerifyResult {
    pub valid: bool,
    pub matched_rollup_idx: Option<usize>,
    pub commit_count: usize,
    pub summary: String,
}

// ---------------------------------------------------------------------------
// 规范化业务数据状态哈希（State Root）
// ---------------------------------------------------------------------------

/// 规范化自定义名称公式正文：与 `patch::write_user_names` 对齐，剥离首尾空白及前导 `=`，
/// 避免内存带 `=`（如 `=0.05`）而写入 OOXML 后不带 `=`（`0.05`）导致 CELLAN 保存后重开误报外部修改。
#[inline]
pub fn canonical_defined_name_formula(f: &str) -> &str {
    f.trim().trim_start_matches('=').trim()
}

/// 计算整本工作簿业务数据的规范化 SHA-256 哈希。
///
/// 覆盖：日期体系、工作簿保护、自定义名称（不含内部 `_sc_*`）、工作表顺序/名称/可见性/保护/合并区、
/// 所有非空单元格（含公式文本或值，不含易变的公式缓存计算结果与 UI/样式表内部索引）。
/// 无损写入单个单元格的规范化审计字节（长文本直接哈希完整正文，绝不截断；
/// `<= MAX_SNAP_TEXT_LEN` 的短文本与旧版 v1 字节流保持完全一致）。
#[cfg(test)]
fn write_cell_view_canonical(v: CellView<'_>, h: &mut Sha256) -> bool {
    if let Some(f) = v.formula() {
        let norm = normalize_formula_for_audit(f);
        h.update(b"F:");
        h.update((norm.len() as u32).to_le_bytes());
        h.update(norm.as_bytes());
        h.update(b";");
        return true;
    }
    match v.value().as_ref() {
        Value::Empty => false,
        Value::Number(n) => {
            if !n.is_finite() {
                // 与 xlsx_fresh 写盘保持一致：非有限浮点落盘为 #NUM! 错误格
                let txt = "#NUM!";
                h.update(b"X:");
                h.update((txt.len() as u32).to_le_bytes());
                h.update(txt.as_bytes());
                h.update(b";");
                true
            } else {
                let norm = if *n == 0.0 { 0.0 } else { *n };
                h.update(b"N:");
                h.update(canonical_f64_bits(norm).to_le_bytes());
                h.update(b";");
                true
            }
        }
        Value::Bool(b) => {
            h.update(if *b { b"B:1;" } else { b"B:0;" });
            true
        }
        Value::Error(e) => {
            let txt = e.text();
            h.update(b"X:");
            h.update((txt.len() as u32).to_le_bytes());
            h.update(txt.as_bytes());
            h.update(b";");
            true
        }
        Value::Text(s) => {
            let norm = normalize_text_for_audit(s);
            if norm.is_empty() {
                return false;
            }
            if norm.len() <= MAX_SNAP_TEXT_LEN {
                h.update(b"S:");
                h.update((norm.len() as u32).to_le_bytes());
                h.update(norm.as_bytes());
                h.update(b";");
            } else {
                h.update(b"L:");
                h.update((norm.len() as u64).to_le_bytes());
                h.update(norm.as_bytes());
                h.update(b";");
            }
            true
        }
    }
}

#[inline]
fn normalize_cr_into<'a>(s: &'a str, scratch: &'a mut Vec<u8>) -> &'a str {
    if !s.as_bytes().contains(&b'\r') {
        return s;
    }
    scratch.clear();
    scratch.reserve(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\r' {
            scratch.push(b'\n');
            if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                i += 2;
            } else {
                i += 1;
            }
        } else {
            scratch.push(bytes[i]);
            i += 1;
        }
    }
    // Replacing ASCII \r / \r\n with ASCII \n preserves UTF-8 validity.
    unsafe { std::str::from_utf8_unchecked(scratch.as_slice()) }
}

#[inline]
fn audit_text_eq(a: &str, b: &str) -> bool {
    if !a.as_bytes().contains(&b'\r') && !b.as_bytes().contains(&b'\r') {
        return a == b;
    }
    normalize_text_for_audit(a) == normalize_text_for_audit(b)
}

#[inline]
fn audit_formula_eq(a: &str, b: &str) -> bool {
    if !a.as_bytes().contains(&b'\r') && !b.as_bytes().contains(&b'\r') {
        let ta = a.trim();
        let tb = b.trim();
        let sa = ta.strip_prefix('=').unwrap_or(ta);
        let sb = tb.strip_prefix('=').unwrap_or(tb);
        return sa == sb;
    }
    normalize_formula_for_audit(a) == normalize_formula_for_audit(b)
}

#[inline]
fn cell_view_is_empty(v: CellView<'_>) -> bool {
    if v.formula().is_some() {
        return false;
    }
    match v.value().as_ref() {
        Value::Empty => true,
        Value::Text(s) => s.is_empty(),
        _ => false,
    }
}

/// 精确比较两个单元格视图在完整规范化语义下是否等价（不经由有损截断快照，确保长文本改动必被识别）。
fn cells_audit_equal(a: CellView<'_>, b: CellView<'_>) -> bool {
    match (a.formula(), b.formula()) {
        (Some(fa), Some(fb)) => {
            if std::ptr::eq(fa, fb) {
                true
            } else {
                audit_formula_eq(fa, fb)
            }
        }
        (Some(_), None) | (None, Some(_)) => false,
        (None, None) => match (a.value().as_ref(), b.value().as_ref()) {
            (Value::Empty, Value::Empty) => true,
            (Value::Number(na), Value::Number(nb)) => {
                if !na.is_finite() && !nb.is_finite() {
                    true
                } else if !na.is_finite() || !nb.is_finite() {
                    false
                } else {
                    let na = if *na == 0.0 { 0.0 } else { *na };
                    let nb = if *nb == 0.0 { 0.0 } else { *nb };
                    canonical_f64_bits(na) == canonical_f64_bits(nb)
                }
            }
            (Value::Number(n), Value::Error(e)) | (Value::Error(e), Value::Number(n)) => {
                !n.is_finite() && e.text() == "#NUM!"
            }
            (Value::Bool(ba), Value::Bool(bb)) => ba == bb,
            (Value::Error(ea), Value::Error(eb)) => ea.text() == eb.text(),
            (Value::Text(sa), Value::Text(sb)) => {
                Arc::ptr_eq(sa, sb) || audit_text_eq(sa, sb)
            }
            (Value::Text(s), Value::Empty) | (Value::Empty, Value::Text(s)) => s.is_empty(),
            _ => false,
        },
    }
}

#[inline]
fn push_formula_canonical_buf(f: &str, out: &mut Vec<u8>, scratch: &mut Vec<u8>) {
    let norm = normalize_cr_into(f, scratch);
    let t = norm.trim();
    out.extend_from_slice(b"F:");
    if t.starts_with('=') {
        out.extend_from_slice(&(t.len() as u32).to_le_bytes());
        out.extend_from_slice(t.as_bytes());
    } else {
        out.extend_from_slice(&((t.len() + 1) as u32).to_le_bytes());
        out.push(b'=');
        out.extend_from_slice(t.as_bytes());
    }
    out.push(b';');
}

#[inline]
fn push_number_canonical_buf(n: f64, out: &mut Vec<u8>) {
    if !n.is_finite() {
        out.extend_from_slice(b"X:\x05\0\0\0#NUM!;");
    } else {
        let norm = if n == 0.0 { 0.0 } else { n };
        let mut tmp = [0u8; 11];
        tmp[0] = b'N';
        tmp[1] = b':';
        tmp[2..10].copy_from_slice(&canonical_f64_bits(norm).to_le_bytes());
        tmp[10] = b';';
        out.extend_from_slice(&tmp);
    }
}

#[inline]
fn push_cell_view_snap_canonical_buf(
    v: Option<CellView<'_>>,
    out: &mut Vec<u8>,
    scratch: &mut Vec<u8>,
) {
    let Some(v) = v else {
        out.extend_from_slice(b"E;");
        return;
    };
    if let Some(fr) = v.formula_ref() {
        let f = fr.as_cow();
        push_formula_canonical_buf(f.as_ref(), out, scratch);
        return;
    }
    match v {
        CellView::Number(n) => push_number_canonical_buf(n, out),
        CellView::Value(val) => push_snap_value_canonical_buf(val, out, scratch),
        CellView::Cell(c) => push_snap_value_canonical_buf(&c.value, out, scratch),
        CellView::Shared { .. } => unreachable!("shared formula handled above"),
    }
}

/// 溢出摘要中一格的规范字节（与流式路径逐格写入的布局一致）。
pub(crate) fn push_change_canonical_buf(c: &AuditCellChange, out: &mut Vec<u8>) {
    out.extend_from_slice(&c.sheet_idx.to_le_bytes());
    out.extend_from_slice(&c.row.to_le_bytes());
    out.extend_from_slice(&c.col.to_le_bytes());
    c.before.write_canonical_to(|b| out.extend_from_slice(b));
    c.after.write_canonical_to(|b| out.extend_from_slice(b));
    out.extend_from_slice(&c.author_idx.to_le_bytes());
}

#[inline]
fn push_snap_value_canonical_buf(val: &Value, out: &mut Vec<u8>, scratch: &mut Vec<u8>) {
    match val {
        Value::Empty => out.extend_from_slice(b"E;"),
        Value::Number(n) => push_number_canonical_buf(*n, out),
        Value::Bool(b) => out.extend_from_slice(if *b { b"B:1;" } else { b"B:0;" }),
        Value::Error(e) => {
            let txt = e.text();
            out.extend_from_slice(b"X:");
            out.extend_from_slice(&(txt.len() as u32).to_le_bytes());
            out.extend_from_slice(txt.as_bytes());
            out.push(b';');
        }
        Value::Text(s) => {
            if s.is_empty() {
                out.extend_from_slice(b"E;");
                return;
            }
            let norm = normalize_cr_into(s, scratch);
            if norm.is_empty() {
                out.extend_from_slice(b"E;");
            } else if norm.len() <= MAX_SNAP_TEXT_LEN {
                out.extend_from_slice(b"S:");
                out.extend_from_slice(&(norm.len() as u32).to_le_bytes());
                out.extend_from_slice(norm.as_bytes());
                out.push(b';');
            } else {
                let trunc = truncate_snap_text(norm);
                out.extend_from_slice(b"S:");
                out.extend_from_slice(&(trunc.len() as u32).to_le_bytes());
                out.extend_from_slice(trunc.as_bytes());
                out.push(b';');
            }
        }
    }
}

/// 内存有界的 Blame 收集器：无论单次大操作改动 10 万还是 200 万格，
/// 始终把内存控制在 `<= 2 * MAX_BLAME_ENTRIES`（约 4.8 MB），并保持与全量排序淘汰完全等价的语义。
struct BoundedBlameCollector {
    buf: Vec<(BlameRecord, usize)>,
    sorted_so_far: bool,
    last_key: Option<(u16, u32, u32)>,
}

impl BoundedBlameCollector {
    fn with_capacity(cap: usize) -> Self {
        Self {
            buf: Vec::with_capacity(cap.min(MAX_BLAME_ENTRIES * 2)),
            sorted_so_far: true,
            last_key: None,
        }
    }

    #[inline]
    fn push(&mut self, rec: BlameRecord, order: usize) {
        let key = (rec.sheet_idx, rec.row, rec.col);
        if self.sorted_so_far {
            if let Some(prev) = self.last_key {
                if key < prev {
                    self.sorted_so_far = false;
                } else if key == prev {
                    *self.buf.last_mut().unwrap() = (rec, order);
                    return;
                }
            }
            self.last_key = Some(key);
        }
        self.buf.push((rec, order));
        if self.buf.len() >= MAX_BLAME_ENTRIES * 2 {
            self.compact();
        }
    }

    fn sort_and_dedup(&mut self) {
        if self.sorted_so_far {
            return;
        }
        self.buf
            .sort_unstable_by_key(|(b, order)| ((b.sheet_idx, b.row, b.col), *order));
        let mut write = 0usize;
        for read in 0..self.buf.len() {
            let item = self.buf[read];
            if write > 0 {
                let prev = &mut self.buf[write - 1];
                if (prev.0.sheet_idx, prev.0.row, prev.0.col)
                    == (item.0.sheet_idx, item.0.row, item.0.col)
                {
                    *prev = item;
                    continue;
                }
            }
            self.buf[write] = item;
            write += 1;
        }
        self.buf.truncate(write);
        self.sorted_so_far = true;
        self.last_key = self
            .buf
            .last()
            .map(|(b, _)| (b.sheet_idx, b.row, b.col));
    }

    fn compact(&mut self) {
        self.sort_and_dedup();
        if self.buf.len() > MAX_BLAME_ENTRIES {
            let drop_n = self.buf.len() - MAX_BLAME_ENTRIES;
            self.buf.drain(..drop_n);
        }
    }

    fn finish_into(mut self, blame: &mut Vec<BlameRecord>, commit_seq: u64) {
        if self.buf.is_empty() {
            return;
        }
        self.sort_and_dedup();
        // 当本轮去重后的新增 Blame 已不少于 MAX_BLAME_ENTRIES 且严格新于全部旧记录时，
        // 全部旧 Blame 必然被淘汰，直接保留末尾 MAX_BLAME_ENTRIES 条即可，免去归并与 O(N) select_nth。
        if self.buf.len() >= MAX_BLAME_ENTRIES && blame.iter().all(|b| b.seq < commit_seq) {
            let start = self.buf.len() - MAX_BLAME_ENTRIES;
            *blame = self.buf[start..].iter().map(|(r, _)| *r).collect();
            return;
        }
        let dedup_updates: Vec<BlameRecord> = self.buf.into_iter().map(|(r, _)| r).collect();
        // Fast path: when updates are tiny and all hit existing keys, update in place with O(K log N).
        let mut all_in_place = dedup_updates.len() <= 64 && !blame.is_empty();
        if all_in_place {
            let mut positions = Vec::with_capacity(dedup_updates.len());
            for rec in &dedup_updates {
                match blame.binary_search_by_key(&(rec.sheet_idx, rec.row, rec.col), |b| {
                    (b.sheet_idx, b.row, b.col)
                }) {
                    Ok(pos) => positions.push(pos),
                    Err(_) => {
                        all_in_place = false;
                        break;
                    }
                }
            }
            if all_in_place {
                for (pos, rec) in positions.into_iter().zip(dedup_updates) {
                    blame[pos] = rec;
                }
                return;
            }
        }
        let old = std::mem::take(blame);
        let mut merged = Vec::with_capacity(old.len() + dedup_updates.len());
        let (mut i, mut j) = (0usize, 0usize);
        while i < old.len() && j < dedup_updates.len() {
            let ka = (old[i].sheet_idx, old[i].row, old[i].col);
            let kb = (
                dedup_updates[j].sheet_idx,
                dedup_updates[j].row,
                dedup_updates[j].col,
            );
            match ka.cmp(&kb) {
                std::cmp::Ordering::Less => {
                    merged.push(old[i]);
                    i += 1;
                }
                std::cmp::Ordering::Greater => {
                    merged.push(dedup_updates[j]);
                    j += 1;
                }
                std::cmp::Ordering::Equal => {
                    merged.push(dedup_updates[j]);
                    i += 1;
                    j += 1;
                }
            }
        }
        merged.extend_from_slice(&old[i..]);
        merged.extend_from_slice(&dedup_updates[j..]);
        *blame = merged;
        if blame.len() > MAX_BLAME_ENTRIES {
            let excess = blame.len() - MAX_BLAME_ENTRIES;
            let len = blame.len();
            let mut by_age: Vec<usize> = (0..len).collect();
            by_age.select_nth_unstable_by_key(excess - 1, |&i| (blame[i].seq, blame[i].ts_ms, i));
            let mut drop_mask = vec![false; len];
            for &i in &by_age[..excess] {
                drop_mask[i] = true;
            }
            let mut idx = 0usize;
            blame.retain(|_| {
                let keep = !drop_mask[idx];
                idx += 1;
                keep
            });
        }
    }
}

#[inline]
fn push_value_canonical_buf(
    val: &Value,
    legacy_v1_lossy: bool,
    out: &mut Vec<u8>,
    scratch: &mut Vec<u8>,
) -> bool {
    match val {
        Value::Empty => false,
        Value::Number(n) => {
            push_number_canonical_buf(*n, out);
            true
        }
        Value::Bool(b) => {
            out.extend_from_slice(if *b { b"B:1;" } else { b"B:0;" });
            true
        }
        Value::Error(e) => {
            let txt = e.text();
            out.extend_from_slice(b"X:");
            out.extend_from_slice(&(txt.len() as u32).to_le_bytes());
            out.extend_from_slice(txt.as_bytes());
            out.push(b';');
            true
        }
        Value::Text(s) => {
            if s.is_empty() {
                return false;
            }
            let norm = normalize_cr_into(s, scratch);
            if norm.len() <= MAX_SNAP_TEXT_LEN {
                out.extend_from_slice(b"S:");
                out.extend_from_slice(&(norm.len() as u32).to_le_bytes());
                out.extend_from_slice(norm.as_bytes());
                out.push(b';');
            } else if legacy_v1_lossy {
                let mut end = MAX_SNAP_TEXT_LEN;
                while end > 0 && !norm.is_char_boundary(end) {
                    end -= 1;
                }
                let d = Sha256::digest(norm.as_bytes());
                let trunc = format!(
                    "{}…[len={},sha={:02x}{:02x}{:02x}{:02x}]",
                    &norm[..end],
                    norm.len(),
                    d[0],
                    d[1],
                    d[2],
                    d[3]
                );
                out.extend_from_slice(b"S:");
                out.extend_from_slice(&(trunc.len() as u32).to_le_bytes());
                out.extend_from_slice(trunc.as_bytes());
                out.push(b';');
            } else {
                out.extend_from_slice(b"L:");
                out.extend_from_slice(&(norm.len() as u64).to_le_bytes());
                out.extend_from_slice(norm.as_bytes());
                out.push(b';');
            }
            true
        }
    }
}

/// Serialize one 256-row `Page` directly from column slabs in strict ascending `(row, col)` order,
/// producing the EXACT byte stream as `sheet.iter_views()` with zero per-cell heap allocations.
fn serialize_page_canonical(
    pi: u32,
    page: &crate::store::Page,
    legacy_v1_lossy: bool,
    out: &mut Vec<u8>,
    scratch: &mut Vec<u8>,
) -> u64 {
    use crate::store::{ColSlab, MixedSlabRepr, ValueSlabRepr};

    enum ColState<'a> {
        Numbers(&'a crate::store::NumberSlab),
        ValuesDict {
            codes: &'a [u8],
            dict_base: usize,
            dict_len: usize,
        },
        ValuesSparse {
            items: &'a [Value],
            idx: usize,
        },
        ValuesDense(&'a [Value]),
        ValuesBySlab(&'a crate::store::ValueSlab),
        MixedSparse {
            items: &'a [Cell],
            idx: usize,
        },
        MixedDense(&'a [Cell]),
        MixedBySlab(&'a crate::store::MixedSlab),
    }

    struct ColCursor<'a> {
        col: u32,
        present: [u64; 4],
        state: ColState<'a>,
    }

    let mut dict_buf: Vec<u8> = Vec::new();
    let mut dict_spans: Vec<(usize, usize)> = Vec::new();
    let mut cursors: Vec<ColCursor<'_>> = Vec::with_capacity(16);

    for (col, slab) in page.cols.iter_entries() {
        match slab.as_ref() {
            ColSlab::Numbers(ns) => {
                cursors.push(ColCursor {
                    col,
                    present: ns.present,
                    state: ColState::Numbers(ns),
                });
            }
            ColSlab::Values(vs) => match &vs.repr {
                ValueSlabRepr::Dict { codes, dict } => {
                    let dict_base = dict_spans.len();
                    for val in dict.iter() {
                        let start = dict_buf.len();
                        let wrote =
                            push_value_canonical_buf(val, legacy_v1_lossy, &mut dict_buf, scratch);
                        let len = if wrote { dict_buf.len() - start } else { 0 };
                        dict_spans.push((start, len));
                    }
                    cursors.push(ColCursor {
                        col,
                        present: vs.present,
                        state: ColState::ValuesDict {
                            codes,
                            dict_base,
                            dict_len: dict.len(),
                        },
                    });
                }
                ValueSlabRepr::Sparse(items) => {
                    cursors.push(ColCursor {
                        col,
                        present: vs.present,
                        state: ColState::ValuesSparse { items, idx: 0 },
                    });
                }
                ValueSlabRepr::Dense(vals) => {
                    cursors.push(ColCursor {
                        col,
                        present: vs.present,
                        state: ColState::ValuesDense(vals),
                    });
                }
                ValueSlabRepr::NumericWithExceptions(_) => {
                    cursors.push(ColCursor {
                        col,
                        present: vs.present,
                        state: ColState::ValuesBySlab(vs),
                    });
                }
            },
            ColSlab::Mixed(cs) => match &cs.repr {
                MixedSlabRepr::Sparse(items) => {
                    cursors.push(ColCursor {
                        col,
                        present: cs.present,
                        state: ColState::MixedSparse { items, idx: 0 },
                    });
                }
                MixedSlabRepr::Dense(cells) => {
                    cursors.push(ColCursor {
                        col,
                        present: cs.present,
                        state: ColState::MixedDense(cells),
                    });
                }
                MixedSlabRepr::NumericWithExceptions(_) | MixedSlabRepr::Shared(_) => {
                    cursors.push(ColCursor {
                        col,
                        present: cs.present,
                        state: ColState::MixedBySlab(cs),
                    });
                }
            },
        }
    }

    if cursors.is_empty() {
        return 0;
    }

    let base_row = pi * PAGE_ROWS;
    let mut count = 0u64;
    let mut active_indices: Vec<usize> = Vec::with_capacity(cursors.len());

    for w in 0..4 {
        active_indices.clear();
        let mut word_mask = 0u64;
        for (ci, cur) in cursors.iter().enumerate() {
            let pm = cur.present[w];
            if pm != 0 {
                word_mask |= pm;
                active_indices.push(ci);
            }
        }
        while word_mask != 0 {
            let tz = word_mask.trailing_zeros() as usize;
            let bit = 1u64 << tz;
            word_mask &= word_mask - 1;
            let ro = w * 64 + tz;
            let row = base_row + ro as u32;
            let row_le = row.to_le_bytes();

            for &ci in &active_indices {
                let cur = &mut cursors[ci];
                if (cur.present[w] & bit) == 0 {
                    continue;
                }
                let col_le = cur.col.to_le_bytes();
                match &mut cur.state {
                    ColState::Numbers(ns) => {
                        let n = ns.get_present(ro);
                        if n.is_finite() {
                            let norm = if n == 0.0 { 0.0 } else { n };
                            let mut rec = [0u8; 19];
                            rec[0..4].copy_from_slice(&row_le);
                            rec[4..8].copy_from_slice(&col_le);
                            rec[8] = b'N';
                            rec[9] = b':';
                            rec[10..18].copy_from_slice(&canonical_f64_bits(norm).to_le_bytes());
                            rec[18] = b';';
                            out.extend_from_slice(&rec);
                        } else {
                            out.extend_from_slice(&row_le);
                            out.extend_from_slice(&col_le);
                            out.extend_from_slice(b"X:\x05\0\0\0#NUM!;");
                        }
                        count += 1;
                    }
                    ColState::ValuesDict {
                        codes,
                        dict_base,
                        dict_len,
                    } => {
                        let code = codes[ro] as usize;
                        if code < *dict_len {
                            let (off, len) = dict_spans[*dict_base + code];
                            if len != 0 {
                                out.extend_from_slice(&row_le);
                                out.extend_from_slice(&col_le);
                                out.extend_from_slice(&dict_buf[off..off + len]);
                                count += 1;
                            }
                        }
                    }
                    ColState::ValuesSparse { items, idx } => {
                        let val = &items[*idx];
                        *idx += 1;
                        let is_empty = match val {
                            Value::Empty => true,
                            Value::Text(s) => s.is_empty(),
                            _ => false,
                        };
                        if !is_empty {
                            out.extend_from_slice(&row_le);
                            out.extend_from_slice(&col_le);
                            push_value_canonical_buf(val, legacy_v1_lossy, out, scratch);
                            count += 1;
                        }
                    }
                    ColState::ValuesDense(vals) => {
                        let val = &vals[ro];
                        let is_empty = match val {
                            Value::Empty => true,
                            Value::Text(s) => s.is_empty(),
                            _ => false,
                        };
                        if !is_empty {
                            out.extend_from_slice(&row_le);
                            out.extend_from_slice(&col_le);
                            push_value_canonical_buf(val, legacy_v1_lossy, out, scratch);
                            count += 1;
                        }
                    }
                    ColState::ValuesBySlab(vs) => {
                        if let Some(val) = vs.get_val_cow(ro) {
                            let is_empty = match val.as_ref() {
                                Value::Empty => true,
                                Value::Text(s) => s.is_empty(),
                                _ => false,
                            };
                            if !is_empty {
                                out.extend_from_slice(&row_le);
                                out.extend_from_slice(&col_le);
                                push_value_canonical_buf(val.as_ref(), legacy_v1_lossy, out, scratch);
                                count += 1;
                            }
                        }
                    }
                    ColState::MixedSparse { items, idx } => {
                        let cell = &items[*idx];
                        *idx += 1;
                        if let Some(f) = cell.formula.as_deref() {
                            out.extend_from_slice(&row_le);
                            out.extend_from_slice(&col_le);
                            push_formula_canonical_buf(f, out, scratch);
                            count += 1;
                        } else {
                            let is_empty = match &cell.value {
                                Value::Empty => true,
                                Value::Text(s) => s.is_empty(),
                                _ => false,
                            };
                            if !is_empty {
                                out.extend_from_slice(&row_le);
                                out.extend_from_slice(&col_le);
                                push_value_canonical_buf(&cell.value, legacy_v1_lossy, out, scratch);
                                count += 1;
                            }
                        }
                    }
                    ColState::MixedDense(cells) => {
                        let cell = &cells[ro];
                        if let Some(f) = cell.formula.as_deref() {
                            out.extend_from_slice(&row_le);
                            out.extend_from_slice(&col_le);
                            push_formula_canonical_buf(f, out, scratch);
                            count += 1;
                        } else {
                            let is_empty = match &cell.value {
                                Value::Empty => true,
                                Value::Text(s) => s.is_empty(),
                                _ => false,
                            };
                            if !is_empty {
                                out.extend_from_slice(&row_le);
                                out.extend_from_slice(&col_le);
                                push_value_canonical_buf(&cell.value, legacy_v1_lossy, out, scratch);
                                count += 1;
                            }
                        }
                    }
                    ColState::MixedBySlab(cs) => {
                        if let Some(view) = cs.get_view(ro) {
                            if let Some(fr) = view.formula_ref() {
                                let f = fr.as_cow();
                                out.extend_from_slice(&row_le);
                                out.extend_from_slice(&col_le);
                                push_formula_canonical_buf(f.as_ref(), out, scratch);
                                count += 1;
                            } else {
                                let val = view.value();
                                let is_empty = match val.as_ref() {
                                    Value::Empty => true,
                                    Value::Text(s) => s.is_empty(),
                                    _ => false,
                                };
                                if !is_empty {
                                    out.extend_from_slice(&row_le);
                                    out.extend_from_slice(&col_le);
                                    push_value_canonical_buf(
                                        val.as_ref(),
                                        legacy_v1_lossy,
                                        out,
                                        scratch,
                                    );
                                    count += 1;
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    count
}

/// V2 页级 Merkle 状态根前缀（与旧版 64 字符十六进制 V1 顺序 SHA-256 严格区分，零歧义）
const STATE_HASH_V2_PREFIX: &str = "v2:";
const STATE_HASH_KIND_V1: u8 = 0;
const STATE_HASH_KIND_V1_LOSSY: u8 = 1;
const STATE_HASH_KIND_V2: u8 = 2;

#[inline]
pub fn is_v2_state_hash(h: &str) -> bool {
    h.starts_with(STATE_HASH_V2_PREFIX)
}

type StateHashCacheKey = (u8, [u8; 32], Vec<crate::store::CellVersion>);

fn state_hash_cache() -> &'static std::sync::Mutex<std::collections::VecDeque<(StateHashCacheKey, String)>> {
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::VecDeque<(StateHashCacheKey, String)>>,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::VecDeque::with_capacity(4)))
}

fn workbook_meta_fingerprint(wb: &Workbook) -> [u8; 32] {
    let mut mh = Sha256::new();
    mh.update([u8::from(wb.date_system.is_1904())]);
    match &wb.protection {
        Some(p) => {
            mh.update([1u8, u8::from(p.lock_structure), u8::from(p.lock_windows)]);
            write_str(&mut mh, &p.hash);
            mh.update(p.legacy.unwrap_or(0).to_le_bytes());
        }
        None => mh.update([0u8]),
    }
    let mut names: Vec<(&str, i32, &str)> = wb
        .names
        .iter()
        .filter(|(n, _, _)| !n.starts_with("_sc_") && !n.eq_ignore_ascii_case("_xlnm._FilterDatabase"))
        .map(|(n, scope, f)| {
            (
                n.as_str(),
                scope.map(|i| i as i32).unwrap_or(-1),
                canonical_defined_name_formula(f),
            )
        })
        .collect();
    names.sort_unstable();
    mh.update((names.len() as u32).to_le_bytes());
    for (n, scope, f) in names {
        write_str(&mut mh, n);
        mh.update(scope.to_le_bytes());
        write_str(&mut mh, f);
    }
    mh.update((wb.sheets.len() as u32).to_le_bytes());
    for sheet in &wb.sheets {
        write_str(&mut mh, &sheet.name);
        mh.update([u8::from(sheet.hidden), u8::from(sheet.very_hidden)]);
        match &sheet.protection {
            Some(sp) => {
                mh.update([1u8]);
                write_str(&mut mh, &sp.hash);
                mh.update(sp.legacy.unwrap_or(0).to_le_bytes());
            }
            None => mh.update([0u8]),
        }
        let mut merges: Vec<(u32, u32, u32, u32)> = sheet.merges.iter().copied().collect();
        merges.sort_unstable();
        mh.update((merges.len() as u32).to_le_bytes());
        for (r1, c1, r2, c2) in merges {
            mh.update(r1.to_le_bytes());
            mh.update(c1.to_le_bytes());
            mh.update(r2.to_le_bytes());
            mh.update(c2.to_le_bytes());
        }
    }
    mh.finalize().into()
}

fn workbook_state_hash_inner(wb: &Workbook, legacy_v1_lossy: bool) -> String {
    let total_pages: usize = wb.sheets.iter().map(|s| s.cells().page_count()).sum();
    let kind = if legacy_v1_lossy {
        STATE_HASH_KIND_V1_LOSSY
    } else {
        STATE_HASH_KIND_V1
    };
    let cache_key = if total_pages >= 4 {
        // Revision numbers are local to a store. Retain lineage as well so
        // independently loaded or divergently edited snapshots cannot alias.
        let versions = wb.sheets.iter().map(|s| s.cell_version().clone()).collect();
        let key = (kind, workbook_meta_fingerprint(wb), versions);
        if let Ok(guard) = state_hash_cache().lock() {
            if let Some((_, hit)) = guard.iter().find(|(k, _)| *k == key) {
                return hit.clone();
            }
        }
        Some(key)
    } else {
        None
    };

    let mut h = Sha256::new();
    h.update(b"CELLAN-WB-STATE-V1\n");
    h.update(if wb.date_system.is_1904() { b"D1904" } else { b"D1900" });

    // 工作簿保护
    match &wb.protection {
        Some(p) => {
            h.update([1u8, u8::from(p.lock_structure), u8::from(p.lock_windows)]);
            write_str(&mut h, &p.hash);
            h.update(p.legacy.unwrap_or(0).to_le_bytes());
        }
        None => h.update([0u8]),
    }

    // 自定义名称（过滤内部保留前缀 _sc_ 与 _xlnm._FilterDatabase 等易变项，与 OOXML 规范对齐剥离前导 '='）
    let mut names: Vec<(&str, i32, &str)> = wb
        .names
        .iter()
        .filter(|(n, _, _)| !n.starts_with("_sc_") && !n.eq_ignore_ascii_case("_xlnm._FilterDatabase"))
        .map(|(n, scope, f)| {
            (
                n.as_str(),
                scope.map(|i| i as i32).unwrap_or(-1),
                canonical_defined_name_formula(f),
            )
        })
        .collect();
    names.sort_unstable();
    h.update((names.len() as u32).to_le_bytes());
    for (n, scope, f) in names {
        write_str(&mut h, n);
        h.update(scope.to_le_bytes());
        write_str(&mut h, f);
    }

    let n_threads = if total_pages >= 16 {
        crate::formula::pool::max_workers().min(8)
    } else {
        1
    };

    let mut single_buf = Vec::with_capacity(64 * 1024);
    let mut single_scratch = Vec::new();

    // 工作表顺序与内容
    h.update((wb.sheets.len() as u32).to_le_bytes());
    for sheet in &wb.sheets {
        write_str(&mut h, &sheet.name);
        h.update([u8::from(sheet.hidden), u8::from(sheet.very_hidden)]);
        match &sheet.protection {
            Some(sp) => {
                h.update([1u8]);
                write_str(&mut h, &sp.hash);
                h.update(sp.legacy.unwrap_or(0).to_le_bytes());
            }
            None => h.update([0u8]),
        }

        // 合并区（排序后哈希）
        let mut merges: Vec<(u32, u32, u32, u32)> = sheet.merges.iter().copied().collect();
        merges.sort_unstable();
        h.update((merges.len() as u32).to_le_bytes());
        for (r1, c1, r2, c2) in merges {
            h.update(r1.to_le_bytes());
            h.update(c1.to_le_bytes());
            h.update(r2.to_le_bytes());
            h.update(c2.to_le_bytes());
        }

        let pages: Vec<(u32, &Arc<crate::store::Page>)> = sheet.cells().iter_pages().collect();
        let mut cell_count = 0u64;

        if n_threads <= 1 || pages.len() < 16 {
            for &(pi, page) in &pages {
                single_buf.clear();
                cell_count += serialize_page_canonical(
                    pi,
                    page,
                    legacy_v1_lossy,
                    &mut single_buf,
                    &mut single_scratch,
                );
                if !single_buf.is_empty() {
                    h.update(&single_buf);
                }
            }
        } else {
            // Wave-pipelined parallel page serialization on the persistent formula worker pool
            // (zero per-wave OS thread creation, bounded working set, strict in-order SHA-256).
            let workers = n_threads.min(pages.len() / 4).max(2);
            let wave_pages = workers * 4;
            let mut wave_slots: Vec<std::sync::Mutex<(Vec<u8>, u64)>> = (0..wave_pages)
                .map(|_| std::sync::Mutex::new((Vec::with_capacity(32 * 1024), 0)))
                .collect();
            for wave in pages.chunks(wave_pages) {
                let next_idx = std::sync::atomic::AtomicUsize::new(0);
                let wave_len = wave.len();
                let slots_ref = &wave_slots[..wave_len];
                crate::formula::pool::run_parallel(workers, |_| {
                    let mut scratch = Vec::new();
                    loop {
                        let i = next_idx.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if i >= wave_len {
                            break;
                        }
                        let (pi, page) = wave[i];
                        let mut guard = slots_ref[i].lock().unwrap_or_else(|e| e.into_inner());
                        guard.0.clear();
                        guard.1 = serialize_page_canonical(
                            pi,
                            page,
                            legacy_v1_lossy,
                            &mut guard.0,
                            &mut scratch,
                        );
                    }
                });
                for slot in &mut wave_slots[..wave_len] {
                    let (buf, cnt) = slot.get_mut().unwrap_or_else(|e| e.into_inner());
                    if !buf.is_empty() {
                        h.update(buf.as_slice());
                    }
                    cell_count += *cnt;
                    *cnt = 0;
                }
            }
        }
        h.update(cell_count.to_le_bytes());
    }

    let digest = hex_encode(&h.finalize());
    if let Some(key) = cache_key {
        if let Ok(mut guard) = state_hash_cache().lock() {
            if guard.len() >= 4 {
                guard.pop_front();
            }
            guard.push_back((key, digest.clone()));
        }
    }
    digest
}

fn compute_page_hash_v2(
    pi: u32,
    page: &crate::store::Page,
    buf: &mut Vec<u8>,
    scratch: &mut Vec<u8>,
) -> ([u8; 32], u64) {
    buf.clear();
    let cnt = serialize_page_canonical(pi, page, false, buf, scratch);
    let digest: [u8; 32] = if cnt == 0 {
        [0u8; 32]
    } else {
        let mut ph = Sha256::new();
        ph.update(b"CELLAN-WB-PAGE-V2\n");
        ph.update(pi.to_le_bytes());
        ph.update(buf.as_slice());
        ph.update(cnt.to_le_bytes());
        ph.finalize().into()
    };
    page.audit_v2_cache.set_for_page(pi, digest, cnt);
    (digest, cnt)
}

/// V2 页级 Merkle 工作簿状态根：每张表对非空 256 行数据页独立计算叶摘要并缓存在 CoW `Page` 上，
/// 单格修改仅重算脏页（其余未改页 O(1) 复用 `Page::audit_v2_cache`），冷加载仍走线程池并行。
fn workbook_state_hash_v2_inner(
    wb: &Workbook,
    misses_out: Option<&std::sync::atomic::AtomicUsize>,
) -> String {
    let total_pages: usize = wb.sheets.iter().map(|s| s.cells().page_count()).sum();
    let cache_key = if total_pages >= 4 {
        let versions = wb.sheets.iter().map(|s| s.cell_version().clone()).collect();
        let key = (STATE_HASH_KIND_V2, workbook_meta_fingerprint(wb), versions);
        if let Ok(guard) = state_hash_cache().lock() {
            if let Some((_, hit)) = guard.iter().find(|(k, _)| *k == key) {
                return hit.clone();
            }
        }
        Some(key)
    } else {
        None
    };

    let mut h = Sha256::new();
    h.update(b"CELLAN-WB-STATE-V2\n");
    h.update(if wb.date_system.is_1904() { b"D1904" } else { b"D1900" });

    match &wb.protection {
        Some(p) => {
            h.update([1u8, u8::from(p.lock_structure), u8::from(p.lock_windows)]);
            write_str(&mut h, &p.hash);
            h.update(p.legacy.unwrap_or(0).to_le_bytes());
        }
        None => h.update([0u8]),
    }

    let mut names: Vec<(&str, i32, &str)> = wb
        .names
        .iter()
        .filter(|(n, _, _)| !n.starts_with("_sc_") && !n.eq_ignore_ascii_case("_xlnm._FilterDatabase"))
        .map(|(n, scope, f)| {
            (
                n.as_str(),
                scope.map(|i| i as i32).unwrap_or(-1),
                canonical_defined_name_formula(f),
            )
        })
        .collect();
    names.sort_unstable();
    h.update((names.len() as u32).to_le_bytes());
    for (n, scope, f) in names {
        write_str(&mut h, n);
        h.update(scope.to_le_bytes());
        write_str(&mut h, f);
    }

    let max_threads = crate::formula::pool::max_workers().min(8);
    let mut single_buf = Vec::new();
    let mut single_scratch = Vec::new();

    h.update((wb.sheets.len() as u32).to_le_bytes());
    for sheet in &wb.sheets {
        write_str(&mut h, &sheet.name);
        h.update([u8::from(sheet.hidden), u8::from(sheet.very_hidden)]);
        match &sheet.protection {
            Some(sp) => {
                h.update([1u8]);
                write_str(&mut h, &sp.hash);
                h.update(sp.legacy.unwrap_or(0).to_le_bytes());
            }
            None => h.update([0u8]),
        }

        let mut merges: Vec<(u32, u32, u32, u32)> = sheet.merges.iter().copied().collect();
        merges.sort_unstable();
        h.update((merges.len() as u32).to_le_bytes());
        for (r1, c1, r2, c2) in merges {
            h.update(r1.to_le_bytes());
            h.update(c1.to_le_bytes());
            h.update(r2.to_le_bytes());
            h.update(c2.to_le_bytes());
        }

        let pages: Vec<(u32, &Arc<crate::store::Page>)> = sheet.cells().iter_pages().collect();
        let mut results: Vec<([u8; 32], u64)> = vec![([0u8; 32], 0u64); pages.len()];
        let mut misses: Vec<usize> = Vec::new();

        for (idx, &(pi, page)) in pages.iter().enumerate() {
            if let Some(hit) = page.audit_v2_cache.get_for_page(pi) {
                results[idx] = hit;
            } else {
                misses.push(idx);
            }
        }
        if let Some(counter) = misses_out {
            counter.fetch_add(misses.len(), std::sync::atomic::Ordering::Relaxed);
        }

        if misses.len() < 16 || max_threads <= 1 {
            if !misses.is_empty() && single_buf.capacity() == 0 {
                single_buf.reserve(64 * 1024);
            }
            for &idx in &misses {
                let (pi, page) = pages[idx];
                results[idx] = compute_page_hash_v2(pi, page, &mut single_buf, &mut single_scratch);
            }
        } else {
            let workers = max_threads.min(misses.len() / 4).max(2);
            let miss_out: Vec<std::sync::Mutex<([u8; 32], u64)>> =
                (0..misses.len()).map(|_| std::sync::Mutex::new(([0u8; 32], 0u64))).collect();
            let next_i = std::sync::atomic::AtomicUsize::new(0);
            let misses_ref = &misses;
            let pages_ref = &pages;
            let out_ref = &miss_out;
            crate::formula::pool::run_parallel(workers, |_| {
                let mut buf = Vec::with_capacity(32 * 1024);
                let mut scratch = Vec::new();
                loop {
                    let mi = next_i.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if mi >= misses_ref.len() {
                        break;
                    }
                    let (pi, page) = pages_ref[misses_ref[mi]];
                    let res = compute_page_hash_v2(pi, page, &mut buf, &mut scratch);
                    *out_ref[mi].lock().unwrap_or_else(|e| e.into_inner()) = res;
                }
            });
            for (mi, &idx) in misses.iter().enumerate() {
                results[idx] = *miss_out[mi].lock().unwrap_or_else(|e| e.into_inner());
            }
        }

        let mut non_empty_pages = 0u64;
        let mut total_cells = 0u64;
        for (&(pi, _), &(digest, cnt)) in pages.iter().zip(results.iter()) {
            if cnt > 0 {
                h.update(pi.to_le_bytes());
                h.update(cnt.to_le_bytes());
                h.update(digest);
                non_empty_pages += 1;
                total_cells += cnt;
            }
        }
        h.update(non_empty_pages.to_le_bytes());
        h.update(total_cells.to_le_bytes());
    }

    let digest = format!("{STATE_HASH_V2_PREFIX}{}", hex_encode(&h.finalize()));
    if let Some(key) = cache_key {
        if let Ok(mut guard) = state_hash_cache().lock() {
            if guard.len() >= 4 {
                guard.pop_front();
            }
            guard.push_back((key, digest.clone()));
        }
    }
    digest
}

/// 尝试从原磁盘路径加载未加密工作簿并核对其审计链头 `(doc_id, head_seq, expected_hash)`，
/// 核验一致时将各工作表运行时 `Sheet.identity` 对齐到 `target` 以便后续 CoW 净差按逻辑表匹配。
pub fn load_verified_recovery_baseline(
    orig_path: &Path,
    expected_hash: &str,
    log: &AuditLog,
    target: &Workbook,
) -> Option<Workbook> {
    if !orig_path.is_file() || crate::crypto::needs_password(orig_path) {
        return None;
    }
    let mut orig_wb = crate::xlsx::load(orig_path).ok()?;
    let same_doc = orig_wb
        .audit
        .log
        .as_ref()
        .is_some_and(|l| l.doc_id == log.doc_id && l.head_seq() == log.head_seq());
    if !same_doc || !workbook_state_hash_matches(&orig_wb, expected_hash) {
        return None;
    }
    for osh in &mut orig_wb.sheets {
        if let Some(csh) = target.sheets.iter().find(|c| {
            (osh.audit_sheet_idx.is_some() && c.audit_sheet_idx == osh.audit_sheet_idx)
                || c.name == osh.name
        }) {
            osh.identity = csh.identity;
        }
    }
    Some(orig_wb)
}

#[cfg(test)]
fn audit_snap_from_cell_view_v1_legacy(v: CellView<'_>) -> AuditSnap {
    if let Some(f) = v.formula() {
        return AuditSnap::Formula(normalize_formula_for_audit(f));
    }
    match v.value().as_ref() {
        Value::Empty => AuditSnap::Empty,
        Value::Number(n) => {
            if !n.is_finite() {
                AuditSnap::Err("#NUM!".into())
            } else {
                AuditSnap::Num(if *n == 0.0 { 0.0 } else { *n })
            }
        }
        Value::Bool(b) => AuditSnap::Bool(*b),
        Value::Error(e) => AuditSnap::Err(e.text().to_string()),
        Value::Text(s) => {
            let norm = normalize_text_for_audit(s);
            if norm.is_empty() {
                AuditSnap::Empty
            } else if norm.len() <= MAX_SNAP_TEXT_LEN {
                AuditSnap::Text(norm)
            } else {
                let mut end = MAX_SNAP_TEXT_LEN;
                while end > 0 && !norm.is_char_boundary(end) {
                    end -= 1;
                }
                let d = Sha256::digest(norm.as_bytes());
                AuditSnap::Text(format!(
                    "{}…[len={},sha={:02x}{:02x}{:02x}{:02x}]",
                    &norm[..end],
                    norm.len(),
                    d[0],
                    d[1],
                    d[2],
                    d[3]
                ))
            }
        }
    }
}

pub fn workbook_state_hash(wb: &Workbook) -> String {
    workbook_state_hash_v2_inner(wb, None)
}

/// 旧版 V1 扁平顺序状态哈希（用于向后兼容验签历史 V1 文件）。
pub fn workbook_state_hash_v1(wb: &Workbook) -> String {
    workbook_state_hash_inner(wb, false)
}

/// 按 `expected` 的版本前缀自动分发 V2 页级 Merkle 或 V1 顺序状态哈希并比对。
pub fn workbook_state_hash_matches(wb: &Workbook, expected: &str) -> bool {
    if is_v2_state_hash(expected) {
        workbook_state_hash(wb) == expected
    } else {
        workbook_state_hash_v1(wb) == expected
    }
}

// ---------------------------------------------------------------------------
// CoW 增量净差计算（O(变化页数)）
// ---------------------------------------------------------------------------

/// 计算 `baseline` 与 `current` 之间的净业务变更。
///
/// 利用 `Sheet::same_page` 在 O(1) 内跳过所有未修改的 256 行数据页；
/// 对发生变更的格子，自动按 `cell_attributions` 归属到真实修改者（多人协作时精确区分各成员），
/// 会话内先改后还原的格子（`before == after`）自动抵消不入账。
pub fn compute_net_diff(
    baseline: &Workbook,
    current: &Workbook,
    default_author: &AuditAuthor,
    cell_attributions: &HashMap<(u64, u32, u32), AuditAuthor>,
    extra_bulk_ops: &[(String, AuditAuthor, String, String)],
) -> PendingAuditDelta {
    compute_net_diff_full(
        baseline,
        current,
        default_author,
        cell_attributions,
        &HashMap::new(),
        extra_bulk_ops,
        &[],
    )
}

/// 计算工作表/名称/保护/合并等元数据净变更（不含逐格正文）。
#[allow(clippy::too_many_arguments)]
fn compute_net_diff_metadata(
    baseline: &Workbook,
    current: &Workbook,
    default_author: &AuditAuthor,
    merge_attributions: &HashMap<(u64, (u32, u32, u32, u32)), AuditAuthor>,
    extra_bulk_ops: &[(String, AuditAuthor, String, String)],
    structural_ops: &[(String, AuditAuthor, crate::structural::Structural)],
) -> PendingAuditDelta {
    let mut delta = PendingAuditDelta::default();
    for (sheet_name, author, kind, summary) in extra_bulk_ops {
        delta.bulk_ops.push((
            sheet_name.clone(),
            author.clone(),
            kind.clone(),
            summary.clone(),
            String::new(),
        ));
    }
    delta.structural_ops.extend(structural_ops.iter().cloned());

    // 按 identity 匹配基准表
    let base_by_id: HashMap<u64, &Sheet> = baseline.sheets.iter().map(|s| (s.identity, s)).collect();
    let cur_ids: HashSet<u64> = current.sheets.iter().map(|s| s.identity).collect();

    // 记录当前所有存活表的槽位绑定（供 append_commit 精确区分重命名与新建同名表）
    for csh in &current.sheets {
        let base_sh = base_by_id.get(&csh.identity).copied();
        delta.sheet_bindings.push(SheetAuditBinding {
            identity: csh.identity,
            audit_slot_hint: csh.audit_sheet_idx.or_else(|| base_sh.and_then(|b| b.audit_sheet_idx)),
            old_name: base_sh.map(|b| b.name.clone()),
            new_name: csh.name.clone(),
        });
    }

    // 删除的工作表
    for bsh in &baseline.sheets {
        if !cur_ids.contains(&bsh.identity) {
            delta.bulk_ops.push((
                bsh.name.clone(),
                default_author.clone(),
                "工作表变更".into(),
                format!("删除工作表「{}」（原有 {} 个非空格）", bsh.name, bsh.len()),
                String::new(),
            ));
        }
    }

    // 自定义名称变更（与 workbook_state_hash 使用同一套规范化规则）
    let canon_names = |wb: &Workbook| -> BTreeMap<(String, Option<usize>), String> {
        wb.names
            .iter()
            .filter(|(n, _, _)| !n.starts_with("_sc_") && !n.eq_ignore_ascii_case("_xlnm._FilterDatabase"))
            .map(|(n, sc, f)| ((n.clone(), *sc), canonical_defined_name_formula(f).to_string()))
            .collect()
    };
    let b_names = canon_names(baseline);
    let c_names = canon_names(current);
    if b_names != c_names {
        let mut added = 0usize;
        let mut changed = 0usize;
        let mut removed = 0usize;
        let mut sample = Vec::new();
        for (k, v) in &c_names {
            match b_names.get(k) {
                None => {
                    added += 1;
                    if sample.len() < 3 {
                        sample.push(format!("+{}", k.0));
                    }
                }
                Some(old_v) if old_v != v => {
                    changed += 1;
                    if sample.len() < 3 {
                        sample.push(format!("~{}", k.0));
                    }
                }
                _ => {}
            }
        }
        for k in b_names.keys() {
            if !c_names.contains_key(k) {
                removed += 1;
                if sample.len() < 3 {
                    sample.push(format!("-{}", k.0));
                }
            }
        }
        delta.bulk_ops.push((
            "(工作簿)".into(),
            default_author.clone(),
            "名称变更".into(),
            format!(
                "自定义名称变更（新增 {added} / 修改 {changed} / 删除 {removed}：{}）",
                sample.join("、")
            ),
            String::new(),
        ));
    }

    // 工作簿保护/加密变更
    if baseline.protection != current.protection {
        let msg = if current.protection.is_some() {
            "启用/修改工作簿结构保护"
        } else {
            "取消工作簿结构保护"
        };
        delta.bulk_ops.push((
            "(工作簿)".into(),
            default_author.clone(),
            "保护变更".into(),
            msg.into(),
            String::new(),
        ));
    }
    if baseline.has_open_password() != current.has_open_password() {
        let msg = if current.has_open_password() {
            "设置工作簿打开密码"
        } else {
            "取消工作簿打开密码"
        };
        delta.bulk_ops.push((
            "(工作簿)".into(),
            default_author.clone(),
            "保护变更".into(),
            msg.into(),
            String::new(),
        ));
    }

    for csh in &current.sheets {
        let Some(&bsh) = base_by_id.get(&csh.identity) else {
            delta.bulk_ops.push((
                csh.name.clone(),
                default_author.clone(),
                "工作表变更".into(),
                format!("新增工作表「{}」（{} 个非空格）", csh.name, csh.len()),
                String::new(),
            ));
            continue;
        };

        if bsh.name != csh.name {
            delta.bulk_ops.push((
                csh.name.clone(),
                default_author.clone(),
                "工作表变更".into(),
                format!("重命名工作表「{}」→「{}」", bsh.name, csh.name),
                String::new(),
            ));
        }
        if bsh.protection != csh.protection {
            delta.bulk_ops.push((
                csh.name.clone(),
                default_author.clone(),
                "保护变更".into(),
                if csh.protection.is_some() {
                    "启用/修改工作表保护".into()
                } else {
                    "取消工作表保护".into()
                },
                String::new(),
            ));
        }

        // 合并区变更：逐块对比并按真实操作者（支持协作访客归属）分组记录
        if bsh.merges.len() != csh.merges.len()
            || bsh.merges.iter().ne(csh.merges.iter())
        {
            let b_set: BTreeSet<(u32, u32, u32, u32)> = bsh.merges.iter().copied().collect();
            let c_set: BTreeSet<(u32, u32, u32, u32)> = csh.merges.iter().copied().collect();
            let mut per_author_merges: Vec<(AuditAuthor, Vec<String>)> = Vec::new();
            let mut push_merge = |author: AuditAuthor, desc: String| {
                if let Some((_, list)) = per_author_merges.iter_mut().find(|(a, _)| *a == author) {
                    list.push(desc);
                } else {
                    per_author_merges.push((author, vec![desc]));
                }
            };
            for &rect in c_set.difference(&b_set) {
                let au = merge_attributions
                    .get(&(csh.identity, rect))
                    .unwrap_or(default_author)
                    .clone();
                let desc = format!(
                    "合并 {}:{}",
                    crate::model::cell_name(rect.0, rect.1),
                    crate::model::cell_name(rect.2, rect.3)
                );
                push_merge(au, desc);
            }
            for &rect in b_set.difference(&c_set) {
                let au = merge_attributions
                    .get(&(csh.identity, rect))
                    .unwrap_or(default_author)
                    .clone();
                let desc = format!(
                    "取消合并 {}:{}",
                    crate::model::cell_name(rect.0, rect.1),
                    crate::model::cell_name(rect.2, rect.3)
                );
                push_merge(au, desc);
            }
            for (au, items) in per_author_merges {
                let preview = if items.len() <= 3 {
                    items.join("、")
                } else {
                    format!("{} 等 {} 处", items[..3].join("、"), items.len())
                };
                delta.bulk_ops.push((
                    csh.name.clone(),
                    au,
                    "结构变更".into(),
                    format!(
                        "合并区域变更（{} → {} 处：{}）",
                        bsh.merges.len(),
                        csh.merges.len(),
                        preview
                    ),
                    String::new(),
                ));
            }
        }
    }

    delta
}

/// 逐页（CoW O(1) 跳过未改页）以零堆分配 `CellView` 流式回调每格净变更（严格保持 `(sheet, page, row, col)` 顺序）。
/// Fast CoW page-and-slab diff between two snapshots of the same sheet:
/// invokes `on_cell(row, col)` for every cell whose audited value/formula changed,
/// skipping identical pages (`same_page`) and identical column slabs (`Arc::ptr_eq`) in O(1).
pub fn for_each_changed_cell(
    before: &Sheet,
    after: &Sheet,
    mut on_cell: impl FnMut(u32, u32),
) {
    let max_row_b = before.used_bounds().map(|b| b.2);
    let max_row_c = after.used_bounds().map(|b| b.2);
    let Some(max_row) = (match (max_row_b, max_row_c) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }) else {
        return;
    };
    let last_page = max_row / PAGE_ROWS;
    for page_idx in 0..=last_page {
        if before.same_page(after, page_idx) {
            continue;
        }
        let base_row = page_idx * PAGE_ROWS;
        let bp = before.cells().page(page_idx);
        let cp = after.cells().page(page_idx);
        crate::store::PageCols::for_each_union_col_in(
            bp.map(|p| &p.cols),
            cp.map(|p| &p.cols),
            0,
            u32::MAX,
            |col, sa, sb| match (sa, sb) {
                (Some(a), Some(b)) => {
                    if Arc::ptr_eq(a, b) {
                        return;
                    }
                    let ma = a.row_mask();
                    let mb = b.row_mask();
                    for w in 0..4 {
                        let mut bits = ma[w] | mb[w];
                        while bits != 0 {
                            let tz = bits.trailing_zeros();
                            bits &= bits - 1;
                            let ro = (w as u32) * 64 + tz;
                            let diff = match (a.get_view(ro), b.get_view(ro)) {
                                (Some(vb), Some(vc)) => !cells_audit_equal(vb, vc),
                                (Some(vb), None) => !cell_view_is_empty(vb),
                                (None, Some(vc)) => !cell_view_is_empty(vc),
                                (None, None) => false,
                            };
                            if diff {
                                on_cell(base_row + ro, col);
                            }
                        }
                    }
                }
                (Some(a), None) => {
                    let ma = a.row_mask();
                    for w in 0..4 {
                        let mut bits = ma[w];
                        while bits != 0 {
                            let tz = bits.trailing_zeros();
                            bits &= bits - 1;
                            let ro = (w as u32) * 64 + tz;
                            if a.get_view(ro).is_some_and(|vb| !cell_view_is_empty(vb)) {
                                on_cell(base_row + ro, col);
                            }
                        }
                    }
                }
                (None, Some(b)) => {
                    let mb = b.row_mask();
                    for w in 0..4 {
                        let mut bits = mb[w];
                        while bits != 0 {
                            let tz = bits.trailing_zeros();
                            bits &= bits - 1;
                            let ro = (w as u32) * 64 + tz;
                            if b.get_view(ro).is_some_and(|vc| !cell_view_is_empty(vc)) {
                                on_cell(base_row + ro, col);
                            }
                        }
                    }
                }
                (None, None) => {}
            },
        );
    }
}

fn stream_net_diff_cells<'a>(
    baseline: &'a Workbook,
    current: &'a Workbook,
    default_author: &'a AuditAuthor,
    cell_attributions: &'a HashMap<(u64, u32, u32), AuditAuthor>,
    mut on_cell: impl FnMut(&'a Sheet, u32, u32, Option<CellView<'a>>, Option<CellView<'a>>, &'a AuditAuthor),
) {
    let base_by_id: HashMap<u64, &Sheet> = baseline.sheets.iter().map(|s| (s.identity, s)).collect();
    let has_cell_attr = !cell_attributions.is_empty();
    let mut page_diffs: Vec<(u32, u32)> = Vec::new();

    for csh in &current.sheets {
        let Some(&bsh) = base_by_id.get(&csh.identity) else {
            for (cref, view) in csh.iter_views() {
                if cell_view_is_empty(view) {
                    continue;
                }
                let author = if has_cell_attr {
                    cell_attributions
                        .get(&(csh.identity, cref.row, cref.col))
                        .unwrap_or(default_author)
                } else {
                    default_author
                };
                on_cell(csh, cref.row, cref.col, None, Some(view), author);
            }
            continue;
        };

        // 页级跳过（CoW O(1) 比对！）
        let max_row_b = bsh.used_bounds().map(|b| b.2);
        let max_row_c = csh.used_bounds().map(|b| b.2);
        let Some(max_row) = (match (max_row_b, max_row_c) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }) else {
            continue;
        };
        let last_page = max_row / PAGE_ROWS;
        for page_idx in 0..=last_page {
            if bsh.same_page(csh, page_idx) {
                continue;
            }
            let base_row = page_idx * PAGE_ROWS;
            let bp = bsh.cells().page(page_idx);
            let cp = csh.cells().page(page_idx);
            page_diffs.clear();
            crate::store::PageCols::for_each_union_col_in(
                bp.map(|p| &p.cols),
                cp.map(|p| &p.cols),
                0,
                u32::MAX,
                |col, sa, sb| {
                    if let (Some(a), Some(b)) = (sa, sb) {
                        if Arc::ptr_eq(a, b) {
                            return;
                        }
                        let ma = a.row_mask();
                        let mb = b.row_mask();
                        for w in 0..4 {
                            let mut bits = ma[w] | mb[w];
                            while bits != 0 {
                                let tz = bits.trailing_zeros();
                                bits &= bits - 1;
                                let ro = (w as u32) * 64 + tz;
                                match (a.get_view(ro), b.get_view(ro)) {
                                    (Some(vb), Some(vc)) => {
                                        if !cells_audit_equal(vb, vc) {
                                            page_diffs.push((ro, col));
                                        }
                                    }
                                    (Some(vb), None) => {
                                        if !cell_view_is_empty(vb) {
                                            page_diffs.push((ro, col));
                                        }
                                    }
                                    (None, Some(vc)) => {
                                        if !cell_view_is_empty(vc) {
                                            page_diffs.push((ro, col));
                                        }
                                    }
                                    (None, None) => {}
                                }
                            }
                        }
                    } else if let Some(a) = sa {
                        let ma = a.row_mask();
                        for w in 0..4 {
                            let mut bits = ma[w];
                            while bits != 0 {
                                let tz = bits.trailing_zeros();
                                bits &= bits - 1;
                                let ro = (w as u32) * 64 + tz;
                                if let Some(vb) = a.get_view(ro)
                                    && !cell_view_is_empty(vb)
                                {
                                    page_diffs.push((ro, col));
                                }
                            }
                        }
                    } else if let Some(b) = sb {
                        let mb = b.row_mask();
                        for w in 0..4 {
                            let mut bits = mb[w];
                            while bits != 0 {
                                let tz = bits.trailing_zeros();
                                bits &= bits - 1;
                                let ro = (w as u32) * 64 + tz;
                                if let Some(vc) = b.get_view(ro)
                                    && !cell_view_is_empty(vc)
                                {
                                    page_diffs.push((ro, col));
                                }
                            }
                        }
                    }
                },
            );
            page_diffs.sort_unstable();
            for &(ro, col) in &page_diffs {
                let row = base_row + ro;
                let vb = bp
                    .and_then(|p| p.cols.get(col))
                    .and_then(|s| s.get_view(ro));
                let vc = cp
                    .and_then(|p| p.cols.get(col))
                    .and_then(|s| s.get_view(ro));
                let author = if has_cell_attr {
                    cell_attributions
                        .get(&(csh.identity, row, col))
                        .unwrap_or(default_author)
                } else {
                    default_author
                };
                on_cell(csh, row, col, vb, vc, author);
            }
        }
    }
}

/// 完整版净差计算：额外支持按合并区域精确归属作者（协作访客合并不再误归宿主）以及携带待落盘结构操作。
#[allow(clippy::too_many_arguments)]
pub fn compute_net_diff_full(
    baseline: &Workbook,
    current: &Workbook,
    default_author: &AuditAuthor,
    cell_attributions: &HashMap<(u64, u32, u32), AuditAuthor>,
    merge_attributions: &HashMap<(u64, (u32, u32, u32, u32)), AuditAuthor>,
    extra_bulk_ops: &[(String, AuditAuthor, String, String)],
    structural_ops: &[(String, AuditAuthor, crate::structural::Structural)],
) -> PendingAuditDelta {
    let aligned = crate::audit_ops::align_baseline(baseline, current, structural_ops);
    let mut delta = compute_net_diff_metadata(
        &aligned.workbook,
        current,
        default_author,
        merge_attributions,
        extra_bulk_ops,
        structural_ops,
    );
    delta.structural_notes = aligned.notes;
    stream_net_diff_cells(
        &aligned.workbook,
        current,
        default_author,
        cell_attributions,
        |csh, row, col, vb, vc, author| {
            delta.cells.push((
                csh.name.clone(),
                row,
                col,
                AuditSnap::from_cell_view(vb),
                AuditSnap::from_cell_view(vc),
                author.clone(),
            ));
        },
    );
    delta
}

/// 为协作联署计算某一位作者在本轮变更集合中的规范化摘要（签名对象）
pub fn author_contribution_digest(
    doc_id: &str,
    base_seq: u64,
    cells: &[(String, u32, u32, AuditSnap, AuditSnap)],
) -> [u8; 32] {
    let mut sorted: Vec<&(String, u32, u32, AuditSnap, AuditSnap)> = cells.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)).then_with(|| a.2.cmp(&b.2)));
    let mut h = Sha256::new();
    h.update(b"CELLAN-AUDIT-CONTRIB-V1\n");
    write_str(&mut h, doc_id);
    h.update(base_seq.to_le_bytes());
    h.update((sorted.len() as u32).to_le_bytes());
    for (sheet, r, c, b, a) in sorted {
        write_str(&mut h, sheet);
        h.update(r.to_le_bytes());
        h.update(c.to_le_bytes());
        b.write_canonical(&mut h);
        a.write_canonical(&mut h);
    }
    h.finalize().into()
}

fn author_contribution_digest_refs(
    doc_id: &str,
    base_seq: u64,
    cells: &[(&str, u32, u32, &AuditSnap, &AuditSnap)],
) -> [u8; 32] {
    let mut sorted: Vec<&(&str, u32, u32, &AuditSnap, &AuditSnap)> = cells.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(b.0).then_with(|| a.1.cmp(&b.1)).then_with(|| a.2.cmp(&b.2)));
    let mut h = Sha256::new();
    h.update(b"CELLAN-AUDIT-CONTRIB-V1\n");
    write_str(&mut h, doc_id);
    h.update(base_seq.to_le_bytes());
    h.update((sorted.len() as u32).to_le_bytes());
    for (sheet, r, c, b, a) in sorted {
        write_str(&mut h, sheet);
        h.update(r.to_le_bytes());
        h.update(c.to_le_bytes());
        b.write_canonical(&mut h);
        a.write_canonical(&mut h);
    }
    h.finalize().into()
}

fn author_contribution_digest_by_slot<'a, F>(
    doc_id: &str,
    base_seq: u64,
    cells: &[(u16, u32, u32, AuditSnap, AuditSnap)],
    sheet_name_of: F,
) -> [u8; 32]
where
    F: Fn(u16) -> &'a str,
{
    let mut sorted: Vec<&(u16, u32, u32, AuditSnap, AuditSnap)> = cells.iter().collect();
    sorted.sort_by(|a, b| {
        sheet_name_of(a.0)
            .cmp(sheet_name_of(b.0))
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    let mut h = Sha256::new();
    h.update(b"CELLAN-AUDIT-CONTRIB-V1\n");
    write_str(&mut h, doc_id);
    h.update(base_seq.to_le_bytes());
    h.update((sorted.len() as u32).to_le_bytes());
    for (si, r, c, b, a) in sorted {
        write_str(&mut h, sheet_name_of(*si));
        h.update(r.to_le_bytes());
        h.update(c.to_le_bytes());
        b.write_canonical(&mut h);
        a.write_canonical(&mut h);
    }
    h.finalize().into()
}

// ---------------------------------------------------------------------------
// AuditLog 核心逻辑：启用、追加提交、滚动折叠、Blame、验签
// ---------------------------------------------------------------------------

impl AuditLog {
    /// 为工作簿启用审计记录（生成唯一 `doc_id` 与创世提交 `#1`；默认普通追踪模式，兼容 WPS/Excel 混用）
    pub fn enable(
        wb: &Workbook,
        author: AuditAuthor,
        keypair: &AuditKeyPair,
        ts_ms: u64,
    ) -> Result<Self> {
        Self::enable_with_policy(wb, author, keypair, ts_ms, false)
    }

    /// 按指定策略启用审计记录：`strict_tamper_alert = true` 表示开启严格防篡改告警（外部修改/剥离触发红警）
    pub fn enable_with_policy(
        wb: &Workbook,
        author: AuditAuthor,
        keypair: &AuditKeyPair,
        ts_ms: u64,
        strict_tamper_alert: bool,
    ) -> Result<Self> {
        let mut raw_id = [0u8; 16];
        getrandom::fill(&mut raw_id).map_err(|e| anyhow::anyhow!("生成文档审计标识失败: {e}"))?;
        let doc_id = hex_encode(&raw_id);
        let state_hash = workbook_state_hash(wb);

        let mut log = Self {
            version: AUDIT_FORMAT_VERSION,
            doc_id,
            created_ts_ms: ts_ms,
            created_by_idx: 0,
            max_embedded_bytes: DEFAULT_MAX_EMBEDDED_BYTES,
            max_detailed_commits: DEFAULT_MAX_DETAILED_COMMITS,
            author_dict: Vec::new(),
            sheet_dict: Vec::new(),
            live_sheet_slots: Vec::new(),
            rollups: Vec::new(),
            commits: Vec::new(),
            blame: Vec::new(),
            strict_tamper_alert,
            last_compacted: None,
            unarchived: Vec::new(),
            staged_steps: Vec::new(),
            compact_cache: CompactBytesCache::default(),
        };
        let committer_idx = log.intern_author(author);
        log.created_by_idx = committer_idx;

        let total_cells: usize = wb.sheets.iter().map(|s| s.len()).sum();
        let sheet_idx = log.intern_sheet("(工作簿)");
        let mut commit = AuditCommit {
            seq: 1,
            ts_ms,
            prev_hash: GENESIS_HASH.to_string(),
            state_hash,
            external_gap_hash: None,
            committer_idx,
            action: if strict_tamper_alert {
                "启用严格防篡改审计".into()
            } else {
                "启用编辑审计".into()
            },
            cells: Vec::new(),
            total_cell_changes: 0,
            overflow_digest: String::new(),
            bulk_ops: vec![AuditBulkOp {
                author_idx: committer_idx,
                sheet_idx,
                kind: "启用审计".into(),
                summary: format!(
                    "初始化基线：{} 张工作表，共 {} 个非空单元格{}",
                    wb.sheets.len(),
                    total_cells,
                    if strict_tamper_alert { "（严格防篡改模式）" } else { "" }
                ),
                range_digest: String::new(),
            }],
            co_signers: Vec::new(),
            strict_alert: strict_tamper_alert,
            commit_hash: String::new(),
            sig_hex: String::new(),
        };
        let digest = commit.compute_hash(&log.doc_id);
        commit.commit_hash = hex_encode(&digest);
        commit.sig_hex = keypair.sign_digest(&digest)?;
        log.commits.push(Arc::new(commit));

        // 为现有每张工作表分配独立持久化槽位，再为非空单元格建立初始基线 Blame（若不超过上限）
        let mut blame = Vec::new();
        let mut sheet_slots = Vec::with_capacity(wb.sheets.len());
        for sh in &wb.sheets {
            let si = log.alloc_new_sheet_slot(&sh.name);
            log.live_sheet_slots.push((sh.name.clone(), si));
            sheet_slots.push(si);
        }
        'outer: for (sh, &si) in wb.sheets.iter().zip(&sheet_slots) {
            for (cref, view) in sh.iter_views() {
                if cell_view_is_empty(view) {
                    continue;
                }
                blame.push(BlameRecord {
                    sheet_idx: si,
                    row: cref.row,
                    col: cref.col,
                    author_idx: committer_idx,
                    seq: 1,
                    ts_ms,
                });
                if blame.len() >= MAX_BLAME_ENTRIES {
                    break 'outer;
                }
            }
        }
        blame.sort_unstable_by_key(|b| (b.sheet_idx, b.row, b.col));
        log.blame = blame;
        Ok(log)
    }

    pub fn head(&self) -> Option<&AuditCommit> {
        self.commits.last().map(Arc::as_ref)
    }

    /// 是否处于严格防篡改告警模式（头标记或任一已签名提交开启严格模式即为 `true`，防止未签名降级）
    pub fn is_strict_tamper_alert(&self) -> bool {
        self.strict_tamper_alert || self.commits.iter().any(|c| c.strict_alert)
    }

    /// 将当前审计链升级为严格防篡改告警模式（下一次保存签入 `strict_alert = true` 的不可抵赖提交）
    pub fn set_strict_tamper_alert(&mut self) {
        self.strict_tamper_alert = true;
        self.compact_cache.mark_mutated();
    }

    /// 封装为不可变共享 `Arc<AuditLog>` 并封存紧凑字节缓存版本号：
    /// 后续 `encode_base64` / `encoded_compact_len` / `encode_compact_bytes` 在 O(1) 校验版本号命中缓存，
    /// 彻底省去 `compact_cache_key` 对 `commits + blame` 的线性全扫。
    pub fn into_shared(mut self) -> Arc<Self> {
        self.compact_cache.sealed = true;
        Arc::new(self)
    }

    pub fn head_seq(&self) -> u64 {
        self.commits
            .last()
            .map(|c| c.seq)
            .or_else(|| self.rollups.last().map(|r| r.to_seq))
            .unwrap_or(0)
    }

    pub fn head_hash(&self) -> &str {
        self.commits
            .last()
            .map(|c| c.commit_hash.as_str())
            .or_else(|| self.rollups.last().map(|r| r.anchor_hash.as_str()))
            .unwrap_or(GENESIS_HASH)
    }

    pub fn head_state_hash(&self) -> Option<&str> {
        self.commits.last().map(|c| c.state_hash.as_str())
    }

    pub fn rolled_up_count(&self) -> u64 {
        self.rollups
            .iter()
            .map(|r| r.to_seq.saturating_sub(r.from_seq).saturating_add(1))
            .sum()
    }

    pub fn intern_author(&mut self, author: AuditAuthor) -> u16 {
        if let Some(pos) = self.author_dict.iter().position(|a| *a == author) {
            return pos as u16;
        }
        let idx = self.author_dict.len().min(u16::MAX as usize) as u16;
        if self.author_dict.len() < u16::MAX as usize {
            self.author_dict.push(author);
            self.compact_cache.mark_mutated();
        }
        idx
    }

    fn intern_author_ref(&mut self, author: &AuditAuthor) -> u16 {
        if let Some(pos) = self.author_dict.iter().position(|a| a == author) {
            return pos as u16;
        }
        let idx = self.author_dict.len().min(u16::MAX as usize) as u16;
        if self.author_dict.len() < u16::MAX as usize {
            self.author_dict.push(author.clone());
            self.compact_cache.mark_mutated();
        }
        idx
    }

    pub fn intern_sheet(&mut self, name: &str) -> u16 {
        if let Some((_, si)) = self.live_sheet_slots.iter().find(|(n, _)| n == name) {
            return *si;
        }
        if let Some(pos) = self.sheet_dict.iter().position(|s| s == name) {
            return pos as u16;
        }
        self.alloc_new_sheet_slot(name)
    }

    fn alloc_new_sheet_slot(&mut self, name: &str) -> u16 {
        let idx = self.sheet_dict.len().min(u16::MAX as usize) as u16;
        if self.sheet_dict.len() < u16::MAX as usize {
            self.sheet_dict.push(name.to_string());
            self.compact_cache.mark_mutated();
        }
        idx
    }

    /// 将当前已提交日志中的存活工作表槽位绑定回 `wb.sheets[*].audit_sheet_idx`，
    /// 使工作表即使在内存中被重命名、重排，也能始终追踪同一逻辑表。
    pub fn bind_workbook_sheets(&self, wb: &mut Workbook) {
        for sh in &mut wb.sheets {
            sh.audit_sheet_idx = self.resolve_sheet_slot_by_name(&sh.name);
        }
    }

    /// 按当前存活工作表名解析持久槽位（严格区分重命名旧表与新建同名表）。
    pub fn resolve_sheet_slot_by_name(&self, name: &str) -> Option<u16> {
        if !self.live_sheet_slots.is_empty() {
            return self
                .live_sheet_slots
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, si)| *si);
        }
        self.sheet_dict
            .iter()
            .position(|s| s == name)
            .map(|i| i as u16)
    }

    /// 在活动工作簿中解析某张 `Sheet` 的持久槽位（支持未保存前刚改名/新建同名表的实时查询）。
    pub fn resolve_sheet_slot_in_wb(&self, wb: &Workbook, sheet: &Sheet) -> Option<u16> {
        if let Some(si) = sheet.audit_sheet_idx {
            return Some(si);
        }
        let cand = self.resolve_sheet_slot_by_name(&sheet.name)?;
        if wb
            .sheets
            .iter()
            .any(|other| other.identity != sheet.identity && other.audit_sheet_idx == Some(cand))
        {
            return None;
        }
        Some(cand)
    }

    pub fn author_of(&self, idx: u16) -> Option<&AuditAuthor> {
        self.author_dict.get(idx as usize)
    }

    pub fn sheet_of(&self, idx: u16) -> &str {
        if let Some((cur_name, _)) = self.live_sheet_slots.iter().find(|(_, s)| *s == idx) {
            return cur_name.as_str();
        }
        self.sheet_dict
            .get(idx as usize)
            .map(|s| s.as_str())
            .unwrap_or("?")
    }

    /// 按持久槽位同步平移 Blame 坐标，确保插删行列后单元格溯源仍对准真实数据
    pub fn apply_structural_shift_slot(&mut self, si: u16, op: &crate::structural::Structural) {
        let mut next = Vec::with_capacity(self.blame.len());
        for mut b in std::mem::take(&mut self.blame) {
            if b.sheet_idx == si {
                if let Some((nr, nc)) = crate::sync::shift_structural_coord(b.row, b.col, op) {
                    b.row = nr;
                    b.col = nc;
                    next.push(b);
                }
            } else {
                next.push(b);
            }
        }
        next.sort_unstable_by_key(|b| (b.sheet_idx, b.row, b.col));
        self.blame = next;
        self.compact_cache.mark_mutated();
    }

    /// 按表名同步平移 Blame 坐标（兼容旧调用方）
    pub fn apply_structural_shift(&mut self, sheet_name: &str, op: &crate::structural::Structural) {
        let Some(si) = self.resolve_sheet_slot_by_name(sheet_name) else {
            return;
        };
        self.apply_structural_shift_slot(si, op);
    }

    /// 根据本次提交的 `sheet_bindings` 与 `wb.sheets` 刷新 `live_sheet_slots`，
    /// 返回 `(当前表名 -> 持久槽位, 变动前旧表名 -> 持久槽位)`。
    fn reconcile_sheet_slots(
        &mut self,
        wb: &Workbook,
        bindings: &[SheetAuditBinding],
    ) -> (HashMap<String, u16>, HashMap<String, u16>) {
        // 兼容旧版 v1.82 日志（live_sheet_slots 为空时从 sheet_dict 反推）
        let prev_live: HashMap<String, u16> = if !self.live_sheet_slots.is_empty() {
            self.live_sheet_slots.iter().cloned().collect()
        } else {
            self.sheet_dict
                .iter()
                .enumerate()
                .filter(|(_, n)| n.as_str() != "(工作簿)")
                .map(|(i, n)| (n.clone(), i as u16))
                .collect()
        };

        let mut used_slots: HashSet<u16> = HashSet::new();
        let mut new_live: Vec<(String, u16)> = Vec::with_capacity(wb.sheets.len());
        let mut live_by_name: HashMap<String, u16> = HashMap::with_capacity(wb.sheets.len());

        // 第一遍：先保留已绑定旧槽位的存活表（包括重命名后的旧表），确保新表绝不会抢占旧槽位
        let mut resolved: Vec<Option<u16>> = vec![None; wb.sheets.len()];
        for (i, sh) in wb.sheets.iter().enumerate() {
            let bind = bindings.iter().find(|b| b.identity == sh.identity);
            let existing = if let Some(b) = bind {
                if b.old_name.is_some() {
                    b.audit_slot_hint
                        .or_else(|| b.old_name.as_deref().and_then(|o| prev_live.get(o).copied()))
                } else {
                    // 明确为新建/复制表：绝不继承任何旧槽位
                    None
                }
            } else {
                sh.audit_sheet_idx
                    .or_else(|| prev_live.get(&sh.name).copied())
            };
            if let Some(si) = existing {
                if used_slots.insert(si) {
                    resolved[i] = Some(si);
                }
            }
        }

        // 第二遍：为所有新建表分配全新的 sheet_dict 槽位
        for (i, sh) in wb.sheets.iter().enumerate() {
            let si = match resolved[i] {
                Some(si) => si,
                None => self.alloc_new_sheet_slot(&sh.name),
            };
            new_live.push((sh.name.clone(), si));
            live_by_name.insert(sh.name.clone(), si);
        }

        self.live_sheet_slots = new_live;
        (live_by_name, prev_live)
    }

    /// 把结构操作、摘要事件与按人溢出汇总转成签名载荷，并登记非提交者作者。
    fn assemble_bulk_ops(
        &mut self,
        delta: &PendingAuditDelta,
        kept: &KeptCells,
        committer_idx: u16,
        resolve_slot: &dyn Fn(&mut AuditLog, &str) -> u16,
        per_author_counts: &mut HashMap<u16, u32>,
        per_author_has_bulk: &mut HashSet<u16>,
    ) -> Vec<AuditBulkOp> {
        let mut note_author = |au: u16| {
            if au != committer_idx {
                per_author_counts.entry(au).or_insert(0);
                per_author_has_bulk.insert(au);
            }
        };
        let mut bulk_ops = Vec::with_capacity(
            delta.bulk_ops.len() + delta.structural_ops.len() + kept.omitted.len(),
        );
        for (i, (sheet_name, author, op)) in delta.structural_ops.iter().enumerate() {
            let sheet_idx = resolve_slot(self, sheet_name);
            let author_idx = self.intern_author_ref(author);
            note_author(author_idx);
            let mut summary = op.label();
            if let Some(note) = delta.structural_notes.get(i) {
                summary.push_str(note);
            }
            bulk_ops.push(AuditBulkOp {
                author_idx,
                sheet_idx,
                kind: KIND_STRUCTURAL.into(),
                summary,
                range_digest: String::new(),
            });
        }
        for (sheet_name, author, kind, summary, range_digest) in &delta.bulk_ops {
            let sheet_idx = resolve_slot(self, sheet_name);
            let author_idx = self.intern_author_ref(author);
            note_author(author_idx);
            bulk_ops.push(AuditBulkOp {
                author_idx,
                sheet_idx,
                kind: kind.clone(),
                summary: summary.clone(),
                range_digest: range_digest.clone(),
            });
        }
        let steps = std::mem::take(&mut self.staged_steps);
        for s in crate::audit_ops::condense_steps(steps, crate::audit_ops::MAX_COMMIT_STEPS) {
            let sheet_idx = resolve_slot(self, &s.sheet_name);
            let author_idx = self.intern_author_ref(&s.author);
            note_author(author_idx);
            bulk_ops.push(AuditBulkOp {
                author_idx,
                sheet_idx,
                summary: s.summary(),
                range_digest: s.meta_string(),
                kind: s.action,
            });
        }
        for o in &kept.omitted {
            bulk_ops.push(AuditBulkOp {
                author_idx: o.author_idx,
                sheet_idx: o.sheet_idx,
                kind: KIND_OVERFLOW.into(),
                summary: format!(
                    "本次共变更 {} 格（已精确记录 {} 格，其余 {} 格已以 SHA-256 锚定防篡改）",
                    o.total,
                    o.kept,
                    o.total - o.kept
                ),
                range_digest: kept.overflow_digest.clone(),
            });
        }
        bulk_ops
    }

    /// 追加一条经 ECDSA P-256 签名的防篡改提交，并自动维护 Blame 与滚动压缩上限。
    #[allow(clippy::too_many_arguments)]
    pub fn append_commit(
        &mut self,
        wb: &Workbook,
        committer: AuditAuthor,
        keypair: &AuditKeyPair,
        action: &str,
        delta: &PendingAuditDelta,
        co_signers_in: &[PeerAttestationInput],
        external_gap_hash: Option<String>,
        ts_ms: u64,
    ) -> Result<&AuditCommit> {
        let state_hash = workbook_state_hash(wb);
        self.append_commit_with_state_hash(
            wb,
            state_hash,
            committer,
            keypair,
            action,
            delta,
            co_signers_in,
            external_gap_hash,
            ts_ms,
        )
    }

    /// 同 `append_commit`，但复用调用方已计算的 `state_hash`，避免保存路径对大工作簿重复全量哈希扫描。
    #[allow(clippy::too_many_arguments)]
    pub fn append_commit_with_state_hash(
        &mut self,
        wb: &Workbook,
        state_hash: String,
        committer: AuditAuthor,
        keypair: &AuditKeyPair,
        action: &str,
        delta: &PendingAuditDelta,
        co_signers_in: &[PeerAttestationInput],
        external_gap_hash: Option<String>,
        ts_ms: u64,
    ) -> Result<&AuditCommit> {
        let prev_hash = self.head_hash().to_string();
        let seq = self.head_seq().saturating_add(1);
        self.version = AUDIT_FORMAT_VERSION;
        let committer_idx = self.intern_author(committer.clone());

        // 1. 刷新存活工作表持久槽位映射（重命名继承旧槽位，新建同名表分配全新槽位）
        let (live_by_name, prev_live) = self.reconcile_sheet_slots(wb, &delta.sheet_bindings);
        let resolve_slot = |log: &mut AuditLog, name: &str| -> u16 {
            if let Some(&si) = live_by_name.get(name) {
                return si;
            }
            if let Some(&si) = prev_live.get(name) {
                return si;
            }
            log.intern_sheet(name)
        };

        // 2. 仅在落盘签名时将留存（未被撤销）的插删行列操作应用到 Blame 坐标
        for (sheet_name, _, op) in &delta.structural_ops {
            let si = resolve_slot(self, sheet_name);
            self.apply_structural_shift_slot(si, op);
        }

        let total_cell_changes = delta.cells.len() as u32;
        let mut selector = KeptCellSelector::default();

        // 统计每位非提交者作者的单元格数与批量事件
        let mut per_author_counts: HashMap<u16, u32> = HashMap::new();
        let mut per_author_cells: HashMap<u16, Vec<(&str, u32, u32, &AuditSnap, &AuditSnap)>> =
            HashMap::new();
        let mut per_author_has_bulk: HashSet<u16> = HashSet::new();

        // 收集本次真实修改的 Blame 更新（内存上限 2 * MAX_BLAME_ENTRIES，避免百万格操作爆内存）
        let mut blame_collector = BoundedBlameCollector::with_capacity(delta.cells.len());

        for (idx, (sheet_name, row, col, before, after, author)) in delta.cells.iter().enumerate() {
            let si = resolve_slot(self, sheet_name);
            let au = self.intern_author_ref(author);
            if au != committer_idx {
                *per_author_counts.entry(au).or_insert(0) += 1;
                per_author_cells.entry(au).or_default().push((
                    sheet_name.as_str(),
                    *row,
                    *col,
                    before,
                    after,
                ));
            }
            blame_collector.push(
                BlameRecord {
                    sheet_idx: si,
                    row: *row,
                    col: *col,
                    author_idx: au,
                    seq,
                    ts_ms,
                },
                idx,
            );
            let change = AuditCellChange {
                sheet_idx: si,
                row: *row,
                col: *col,
                before: before.clone(),
                after: after.clone(),
                author_idx: au,
            };
            if selector.admit(au) {
                selector.keep(change);
            } else {
                push_change_canonical_buf(&change, selector.overflow_buf());
                selector.overflow_written();
            }
        }
        let kept = selector.finish();

        let bulk_ops = self.assemble_bulk_ops(
            delta,
            &kept,
            committer_idx,
            &resolve_slot,
            &mut per_author_counts,
            &mut per_author_has_bulk,
        );

        // 3. 严格核对并组装协作联署记录：
        // 仅当远端联署摘要与该作者最终落盘的单元格集合完全一致且 ECDSA 验签通过时，才标记 `attested_by_peer = true`；
        // 若期间有他人覆写导致最终集合变化，则如实降级为宿主代签并写入真实集合摘要，避免“已联署”与最终修改集失配。
        let mut attest_by_pubkey: HashMap<String, &PeerAttestationInput> = HashMap::new();
        for inp in co_signers_in {
            if !inp.author.pubkey_hex.is_empty() {
                attest_by_pubkey.insert(inp.author.pubkey_hex.to_ascii_lowercase(), inp);
            }
        }
        let mut co_signers = Vec::new();
        for (au, cnt) in per_author_counts {
            if au == committer_idx {
                continue;
            }
            if cnt == 0 && !per_author_has_bulk.contains(&au) {
                continue;
            }
            let expected_digest_bytes = per_author_cells
                .get(&au)
                .filter(|c| !c.is_empty())
                .map(|c| author_contribution_digest_refs(&self.doc_id, seq.saturating_sub(1), c))
                .unwrap_or([0u8; 32]);
            let expected_digest_hex = hex_encode(&expected_digest_bytes);
            let author_pk = self
                .author_of(au)
                .map(|a| a.pubkey_hex.to_ascii_lowercase())
                .unwrap_or_default();
            let matched_attest = if cnt > 0 && !author_pk.is_empty() {
                attest_by_pubkey.get(&author_pk).copied().filter(|inp| {
                    inp.attested_by_peer
                        && inp.changes_digest.eq_ignore_ascii_case(&expected_digest_hex)
                        && verify_digest_hex(&author_pk, &expected_digest_bytes, &inp.sig_hex)
                })
            } else {
                None
            };
            if let Some(inp) = matched_attest {
                co_signers.push(CoSignerAttestation {
                    author_idx: au,
                    change_count: cnt,
                    changes_digest: expected_digest_hex,
                    sig_hex: inp.sig_hex.clone(),
                    attested_by_peer: true,
                });
            } else {
                co_signers.push(CoSignerAttestation {
                    author_idx: au,
                    change_count: cnt,
                    changes_digest: expected_digest_hex,
                    sig_hex: String::new(),
                    attested_by_peer: false,
                });
            }
        }
        co_signers.sort_by_key(|c| c.author_idx);

        let strict_alert = self.is_strict_tamper_alert();
        let mut commit = AuditCommit {
            seq,
            ts_ms,
            prev_hash,
            state_hash,
            external_gap_hash,
            committer_idx,
            action: action.to_string(),
            cells: kept.cells,
            total_cell_changes,
            overflow_digest: kept.overflow_digest,
            bulk_ops,
            co_signers,
            strict_alert,
            commit_hash: String::new(),
            sig_hex: String::new(),
        };
        let digest = commit.compute_hash(&self.doc_id);
        commit.commit_hash = hex_encode(&digest);
        commit.sig_hex = keypair.sign_digest(&digest)?;
        self.commits.push(Arc::new(commit));

        // 4. 归并有序 Blame（内存有界、百万格批量操作 O(MAX_BLAME_ENTRIES)）
        blame_collector.finish_into(&mut self.blame, seq);
        self.compact_cache.mark_mutated();

        // 若超限，自动执行滚动折叠（保留链条连续性，同时产生可导出冷归档包）
        self.compact_if_needed(committer_idx, keypair, ts_ms)?;

        Ok(self.commits.last().map(Arc::as_ref).expect("commit just pushed"))
    }

    /// 流式比对 `baseline` 与 `current` 并直接生成签名提交：
    /// 绝不构造百万格 `PendingAuditDelta::cells`，超出 `MAX_COMMIT_CELLS` 的变更以零堆分配直接流式送入 SHA-256，
    /// 并与 `compute_net_diff_full` + `append_commit_with_state_hash` 产生完全比特一致的 `commit_hash` / `overflow_digest` / `blame`。
    /// 若无任何净变更且 `!force_commit && external_gap_hash.is_none()`，则不修改日志并返回 `Ok(None)`。
    #[allow(clippy::too_many_arguments)]
    pub fn append_commit_from_diff_with_state_hash(
        &mut self,
        baseline: &Workbook,
        current: &Workbook,
        state_hash: String,
        committer: AuditAuthor,
        keypair: &AuditKeyPair,
        action: &str,
        cell_attributions: &HashMap<(u64, u32, u32), AuditAuthor>,
        merge_attributions: &HashMap<(u64, (u32, u32, u32, u32)), AuditAuthor>,
        extra_bulk_ops: &[(String, AuditAuthor, String, String)],
        structural_ops: &[(String, AuditAuthor, crate::structural::Structural)],
        co_signers_in: &[PeerAttestationInput],
        external_gap_hash: Option<String>,
        ts_ms: u64,
        force_commit: bool,
    ) -> Result<Option<&AuditCommit>> {
        let prev_hash = self.head_hash().to_string();
        let seq = self.head_seq().saturating_add(1);
        let committer_ref = &committer;
        let aligned = crate::audit_ops::align_baseline(baseline, current, structural_ops);
        let baseline: &Workbook = &aligned.workbook;
        let mut meta = compute_net_diff_metadata(
            baseline,
            current,
            committer_ref,
            merge_attributions,
            extra_bulk_ops,
            structural_ops,
        );
        meta.structural_notes = aligned.notes;

        let mut initialized = false;
        let mut committer_idx = 0u16;
        let mut live_by_name: HashMap<String, u16> = HashMap::new();
        let mut prev_live: HashMap<String, u16> = HashMap::new();
        let mut last_sheet_slot: Option<(u64, u16)> = None;

        let mut selector = KeptCellSelector::default();
        let mut canon_scratch: Vec<u8> = Vec::new();

        let mut per_author_counts: HashMap<u16, u32> = HashMap::new();
        let mut per_author_sheet_names: Vec<&str> = Vec::with_capacity(current.sheets.len());
        let mut per_author_sheet_id_map: HashMap<u64, u16> = HashMap::new();
        let mut last_author_sheet: Option<(u64, u16)> = None;
        let mut per_author_cells: HashMap<u16, Vec<(u16, u32, u32, AuditSnap, AuditSnap)>> =
            HashMap::new();
        let mut per_author_has_bulk: HashSet<u16> = HashSet::new();
        let mut blame_collector = BoundedBlameCollector::with_capacity(1024);

        let ensure_init = |log: &mut AuditLog,
                           initialized: &mut bool,
                           committer_idx: &mut u16,
                           live_by_name: &mut HashMap<String, u16>,
                           prev_live: &mut HashMap<String, u16>| {
            if *initialized {
                return;
            }
            log.version = AUDIT_FORMAT_VERSION;
            *committer_idx = log.intern_author(committer_ref.clone());
            let (live, prev) = log.reconcile_sheet_slots(current, &meta.sheet_bindings);
            *live_by_name = live;
            *prev_live = prev;
            for (sheet_name, _, op) in &meta.structural_ops {
                let si = live_by_name
                    .get(sheet_name)
                    .copied()
                    .or_else(|| prev_live.get(sheet_name).copied())
                    .unwrap_or_else(|| log.intern_sheet(sheet_name));
                log.apply_structural_shift_slot(si, op);
            }
            *initialized = true;
        };

        if !meta.bulk_ops.is_empty()
            || !meta.structural_ops.is_empty()
            || force_commit
            || external_gap_hash.is_some()
        {
            ensure_init(
                self,
                &mut initialized,
                &mut committer_idx,
                &mut live_by_name,
                &mut prev_live,
            );
        }

        stream_net_diff_cells(
            baseline,
            current,
            committer_ref,
            cell_attributions,
            |csh, row, col, vb, vc, author| {
                if !initialized {
                    ensure_init(
                        self,
                        &mut initialized,
                        &mut committer_idx,
                        &mut live_by_name,
                        &mut prev_live,
                    );
                }
                let si = if let Some((id, slot)) = last_sheet_slot
                    && id == csh.identity
                {
                    slot
                } else {
                    let slot = live_by_name
                        .get(&csh.name)
                        .copied()
                        .or_else(|| prev_live.get(&csh.name).copied())
                        .unwrap_or_else(|| self.intern_sheet(&csh.name));
                    last_sheet_slot = Some((csh.identity, slot));
                    slot
                };
                let au = if std::ptr::eq(author, committer_ref) {
                    committer_idx
                } else {
                    self.intern_author_ref(author)
                };
                let idx = selector.total();
                let admitted = selector.admit(au);

                if au != committer_idx {
                    *per_author_counts.entry(au).or_insert(0) += 1;
                    let local_si = if let Some((id, idx)) = last_author_sheet
                        && id == csh.identity
                    {
                        idx
                    } else {
                        let idx = *per_author_sheet_id_map.entry(csh.identity).or_insert_with(|| {
                            let idx = per_author_sheet_names.len() as u16;
                            per_author_sheet_names.push(csh.name.as_str());
                            idx
                        });
                        last_author_sheet = Some((csh.identity, idx));
                        idx
                    };
                    per_author_cells.entry(au).or_default().push((
                        local_si,
                        row,
                        col,
                        AuditSnap::from_cell_view(vb),
                        AuditSnap::from_cell_view(vc),
                    ));
                }
                blame_collector.push(
                    BlameRecord {
                        sheet_idx: si,
                        row,
                        col,
                        author_idx: au,
                        seq,
                        ts_ms,
                    },
                    idx,
                );
                if admitted {
                    selector.keep(AuditCellChange {
                        sheet_idx: si,
                        row,
                        col,
                        before: AuditSnap::from_cell_view(vb),
                        after: AuditSnap::from_cell_view(vc),
                        author_idx: au,
                    });
                } else {
                    let buf = selector.overflow_buf();
                    buf.extend_from_slice(&si.to_le_bytes());
                    buf.extend_from_slice(&row.to_le_bytes());
                    buf.extend_from_slice(&col.to_le_bytes());
                    push_cell_view_snap_canonical_buf(vb, buf, &mut canon_scratch);
                    push_cell_view_snap_canonical_buf(vc, buf, &mut canon_scratch);
                    buf.extend_from_slice(&au.to_le_bytes());
                    selector.overflow_written();
                }
            },
        );

        if !initialized {
            return Ok(None);
        }
        let total_cell_changes = selector.total();
        let kept = selector.finish();

        let resolve_slot = |log: &mut AuditLog, name: &str| -> u16 {
            if let Some(&si) = live_by_name.get(name) {
                return si;
            }
            if let Some(&si) = prev_live.get(name) {
                return si;
            }
            log.intern_sheet(name)
        };

        let bulk_ops = self.assemble_bulk_ops(
            &meta,
            &kept,
            committer_idx,
            &resolve_slot,
            &mut per_author_counts,
            &mut per_author_has_bulk,
        );

        let mut attest_by_pubkey: HashMap<String, &PeerAttestationInput> = HashMap::new();
        for inp in co_signers_in {
            if !inp.author.pubkey_hex.is_empty() {
                attest_by_pubkey.insert(inp.author.pubkey_hex.to_ascii_lowercase(), inp);
            }
        }
        let mut co_signers = Vec::new();
        for (au, cnt) in per_author_counts {
            if au == committer_idx {
                continue;
            }
            if cnt == 0 && !per_author_has_bulk.contains(&au) {
                continue;
            }
            let expected_digest_bytes = per_author_cells
                .get(&au)
                .filter(|c| !c.is_empty())
                .map(|c| {
                    author_contribution_digest_by_slot(&self.doc_id, seq.saturating_sub(1), c, |idx| {
                        per_author_sheet_names[idx as usize]
                    })
                })
                .unwrap_or([0u8; 32]);
            let expected_digest_hex = hex_encode(&expected_digest_bytes);
            let author_pk = self
                .author_of(au)
                .map(|a| a.pubkey_hex.to_ascii_lowercase())
                .unwrap_or_default();
            let matched_attest = if cnt > 0 && !author_pk.is_empty() {
                attest_by_pubkey.get(&author_pk).copied().filter(|inp| {
                    inp.attested_by_peer
                        && inp.changes_digest.eq_ignore_ascii_case(&expected_digest_hex)
                        && verify_digest_hex(&author_pk, &expected_digest_bytes, &inp.sig_hex)
                })
            } else {
                None
            };
            if let Some(inp) = matched_attest {
                co_signers.push(CoSignerAttestation {
                    author_idx: au,
                    change_count: cnt,
                    changes_digest: expected_digest_hex,
                    sig_hex: inp.sig_hex.clone(),
                    attested_by_peer: true,
                });
            } else {
                co_signers.push(CoSignerAttestation {
                    author_idx: au,
                    change_count: cnt,
                    changes_digest: expected_digest_hex,
                    sig_hex: String::new(),
                    attested_by_peer: false,
                });
            }
        }
        co_signers.sort_by_key(|c| c.author_idx);

        let strict_alert = self.is_strict_tamper_alert();
        let mut commit = AuditCommit {
            seq,
            ts_ms,
            prev_hash,
            state_hash,
            external_gap_hash,
            committer_idx,
            action: action.to_string(),
            cells: kept.cells,
            total_cell_changes: total_cell_changes as u32,
            overflow_digest: kept.overflow_digest,
            bulk_ops,
            co_signers,
            strict_alert,
            commit_hash: String::new(),
            sig_hex: String::new(),
        };
        let digest = commit.compute_hash(&self.doc_id);
        commit.commit_hash = hex_encode(&digest);
        commit.sig_hex = keypair.sign_digest(&digest)?;
        self.commits.push(Arc::new(commit));

        blame_collector.finish_into(&mut self.blame, seq);
        self.compact_cache.mark_mutated();
        self.compact_if_needed(committer_idx, keypair, ts_ms)?;

        Ok(Some(self.commits.last().map(Arc::as_ref).expect("commit just pushed")))
    }

    /// 检查提交数与压缩后字节体积是否超过硬上限；超出则将最老的一批提交折叠为带签名与 Merkle 根的 `AuditRollup`
    pub fn compact_if_needed(
        &mut self,
        compacted_by_idx: u16,
        keypair: &AuditKeyPair,
        ts_ms: u64,
    ) -> Result<bool> {
        let mut compacted_any = false;
        let max_bytes = self.max_embedded_bytes.max(1024) as usize;
        let max_commits = self.max_detailed_commits.max(4) as usize;

        loop {
            let over_count = self.commits.len() > max_commits;
            // F50: Fold over-count commits BEFORE measuring compressed size so we never run a
            // throwaway JSON + Varint + Level-6 DEFLATE pass on commits we are about to drain.
            let over_bytes = if over_count {
                false
            } else {
                self.encode_compact_shared_mut()?.len() > max_bytes
            };
            if !over_count && !over_bytes {
                break;
            }
            // 始终至少保留最新的 2 条详细提交（确保最近状态与增量审计可见）
            if self.commits.len() <= 2 {
                // 若 Blame 自身导致超限，按最老 ts_ms 裁剪一部分 Blame
                if over_bytes && self.blame.len() > 256 {
                    let len = self.blame.len();
                    let target = len / 2;
                    let excess = len - target;
                    let mut by_age: Vec<usize> = (0..len).collect();
                    by_age.select_nth_unstable_by_key(excess - 1, |&i| {
                        (self.blame[i].seq, self.blame[i].ts_ms, i)
                    });
                    let mut drop_mask = vec![false; len];
                    for &i in &by_age[..excess] {
                        drop_mask[i] = true;
                    }
                    let mut idx = 0usize;
                    self.blame.retain(|_| {
                        let keep = !drop_mask[idx];
                        idx += 1;
                        keep
                    });
                    self.compact_cache.mark_mutated();
                    compacted_any = true;
                    continue;
                }
                break;
            }

            // 每次折叠最老的一半提交（或至少超出部分 + 20%）
            let fold_count = if over_count {
                (self.commits.len() - max_commits + (max_commits / 5).max(1))
                    .min(self.commits.len() - 2)
            } else {
                (self.commits.len() / 2).max(1).min(self.commits.len() - 2)
            };

            let folded: Vec<Arc<AuditCommit>> = self.commits.drain(0..fold_count).collect();
            let first = folded.first().unwrap();
            let last = folded.last().unwrap();

            let mut counts: BTreeMap<u16, u32> = BTreeMap::new();
            let mut total_cells = 0u64;
            let mut commit_hashes: Vec<&str> = Vec::with_capacity(folded.len());
            for c in &folded {
                *counts.entry(c.committer_idx).or_insert(0) += 1;
                for co in &c.co_signers {
                    *counts.entry(co.author_idx).or_insert(0) += 1;
                }
                total_cells = total_cells.saturating_add(c.total_cell_changes as u64);
                commit_hashes.push(&c.commit_hash);
            }
            let merkle = compute_merkle_root(&commit_hashes);
            let mut rollup = AuditRollup {
                from_seq: first.seq,
                to_seq: last.seq,
                from_ts_ms: first.ts_ms,
                to_ts_ms: last.ts_ms,
                prev_anchor_hash: first.prev_hash.clone(),
                anchor_hash: last.commit_hash.clone(),
                commit_merkle_root: merkle,
                author_counts: counts.into_iter().collect(),
                total_cell_changes: total_cells,
                compacted_by_idx,
                compacted_ts_ms: ts_ms,
                rollup_hash: String::new(),
                sig_hex: String::new(),
            };
            let digest = rollup.compute_hash(&self.doc_id);
            rollup.rollup_hash = hex_encode(&digest);
            rollup.sig_hex = keypair.sign_digest(&digest)?;

            let archive = Arc::new(AuditColdArchive {
                version: AUDIT_FORMAT_VERSION,
                doc_id: self.doc_id.clone(),
                author_dict: self.author_dict.clone(),
                sheet_dict: self.sheet_dict.clone(),
                rollup: rollup.clone(),
                commits: folded,
            });
            if self.unarchived.len() >= MAX_UNARCHIVED {
                self.unarchived.remove(0);
            }
            self.unarchived.push(Arc::clone(&archive));
            self.last_compacted = Some(archive);
            self.rollups.push(rollup);
            self.compact_cache.mark_mutated();
            compacted_any = true;
        }

        Ok(compacted_any)
    }

    /// 按持久槽位 O(log N) 查询某格最后修改人；若超出 Blame 索引上限被裁剪，则自动回退检索近期详细提交窗口
    pub fn lookup_blame_by_slot(&self, si: u16, row: u32, col: u32) -> Option<BlameView> {
        if let Ok(idx) = self
            .blame
            .binary_search_by_key(&(si, row, col), |b| (b.sheet_idx, b.row, b.col))
        {
            let rec = self.blame[idx];
            if let Some(author) = self.author_of(rec.author_idx) {
                return Some(BlameView {
                    author: author.clone(),
                    seq: rec.seq,
                    ts_ms: rec.ts_ms,
                    is_baseline: rec.seq == 1,
                });
            }
        }
        // 回退补查近期详细提交窗口（防止超过 10 万格 Blame 上限时近期修改查不到作者）
        let mut lineage = CellLineage::new(si, row, col);
        for c in self.commits.iter().rev() {
            if let Some(author) = lineage.step_back(c).and_then(|ch| self.author_of(ch.author_idx)) {
                return Some(BlameView {
                    author: author.clone(),
                    seq: c.seq,
                    ts_ms: c.ts_ms,
                    is_baseline: c.seq == 1,
                });
            }
            if lineage.is_finished() {
                break;
            }
        }
        None
    }

    /// O(log N) 查询某格最后修改人（优先按 `live_sheet_slots` 解析当前工作表槽位，不与已改名/已删除旧表串号）
    pub fn lookup_blame(&self, sheet_name: &str, row: u32, col: u32) -> Option<BlameView> {
        let si = self.resolve_sheet_slot_by_name(sheet_name)?;
        self.lookup_blame_by_slot(si, row, col)
    }

    /// 在活动工作簿上下文中查询某格最后修改人（即使工作表刚改名尚未保存也能精准命中）
    pub fn lookup_blame_for_sheet(
        &self,
        wb: &Workbook,
        sheet: &Sheet,
        row: u32,
        col: u32,
    ) -> Option<BlameView> {
        let si = self.resolve_sheet_slot_in_wb(wb, sheet)?;
        self.lookup_blame_by_slot(si, row, col)
    }

    /// 按持久槽位查询当前内嵌明细窗口中该格的修改历史（新在前）。
    /// 途经插删行列时坐标随数据回退，因此历史始终跟着数据走，而不是停留在固定地址。
    pub fn cell_history_by_slot(&self, si: u16, row: u32, col: u32) -> Vec<CellHistoryHit> {
        self.cell_history_with_archives(si, row, col, &[])
    }

    /// 同 [`Self::cell_history_by_slot`]，并继续追溯到本机归档的已折叠明细（`archives` 按序号升序）。
    /// 归档不连续时停止追溯：缺失区间内可能有插删行列，继续按旧坐标查会张冠李戴。
    pub fn cell_history_with_archives(
        &self,
        si: u16,
        row: u32,
        col: u32,
        archives: &[Arc<AuditColdArchive>],
    ) -> Vec<CellHistoryHit> {
        let mut out = Vec::new();
        let mut lineage = CellLineage::new(si, row, col);
        let mut visit = |c: &AuditCommit, authors: &[AuditAuthor]| {
            if let Some(ch) = lineage.step_back(c)
                && let Some(author) = authors.get(ch.author_idx as usize)
            {
                out.push(CellHistoryHit {
                    seq: c.seq,
                    ts_ms: c.ts_ms,
                    action: c.action.clone(),
                    author: author.clone(),
                    before: ch.before.clone(),
                    after: ch.after.clone(),
                });
            }
            !lineage.is_finished()
        };
        for c in self.commits.iter().rev() {
            if !visit(c, &self.author_dict) {
                return out;
            }
        }
        let mut next_seq = self.commits.first().map_or(0, |c| c.seq);
        for a in archives.iter().rev() {
            if a.rollup.to_seq >= next_seq {
                continue;
            }
            if a.rollup.to_seq + 1 != next_seq {
                break;
            }
            for c in a.commits.iter().rev() {
                if !visit(c, &a.author_dict) {
                    return out;
                }
            }
            next_seq = a.rollup.from_seq;
        }
        out
    }

    /// 查询当前内嵌明细窗口中所有涉及 `(sheet_name, row, col)` 的修改历史（新在前）
    pub fn cell_history(&self, sheet_name: &str, row: u32, col: u32) -> Vec<CellHistoryHit> {
        let Some(si) = self.resolve_sheet_slot_by_name(sheet_name) else {
            return Vec::new();
        };
        self.cell_history_by_slot(si, row, col)
    }

    /// 在活动工作簿上下文中查询某格修改历史（跨重命名/新建同名表不串号）
    pub fn cell_history_for_sheet(
        &self,
        wb: &Workbook,
        sheet: &Sheet,
        row: u32,
        col: u32,
    ) -> Vec<CellHistoryHit> {
        let Some(si) = self.resolve_sheet_slot_in_wb(wb, sheet) else {
            return Vec::new();
        };
        self.cell_history_by_slot(si, row, col)
    }

    /// 全量密码学校验：哈希链 + ECDSA P-256 签名 + Rollup 锚点 + 协作联署 + 时钟顺序 + 工作簿业务状态根
    pub fn verify_against_workbook(&self, wb: &Workbook) -> AuditVerification {
        let current_state_hash = match self.head_state_hash() {
            Some(exp) if !is_v2_state_hash(exp) => workbook_state_hash_v1(wb),
            _ => workbook_state_hash(wb),
        };
        let embedded_bytes = self.encoded_compact_len().unwrap_or(0);
        let strict = self.is_strict_tamper_alert();
        let mut res = AuditVerification {
            severity: AuditSeverity::Verified,
            doc_id: Some(self.doc_id.clone()),
            head_seq: self.head_seq(),
            head_hash: self.head_hash().to_string(),
            current_state_hash: current_state_hash.clone(),
            expected_state_hash: self.head_state_hash().map(|s| s.to_string()),
            embedded_bytes,
            detailed_commit_count: self.commits.len(),
            rolled_up_commit_count: self.rolled_up_count(),
            blame_count: self.blame.len(),
            strict_tamper_alert: strict,
            issues: Vec::new(),
        };

        let mut expected_prev_hash = GENESIS_HASH.to_string();
        let mut expected_next_seq = 1u64;
        let mut prev_ts = 0u64;

        struct SigCheckJob<'a> {
            pubkey_hex: Option<&'a str>,
            digest: [u8; 32],
            sig_hex: &'a str,
            on_fail: AuditIssue,
        }
        enum PendingEntry {
            Immediate(AuditIssue),
            SigJob(usize),
        }
        let mut pending_entries: Vec<PendingEntry> = Vec::new();
        let mut sig_jobs: Vec<SigCheckJob<'_>> =
            Vec::with_capacity(self.rollups.len() + self.commits.len());

        // 1. 校验全部 Rollup 归档锚点
        for r in &self.rollups {
            if r.from_seq != expected_next_seq || r.to_seq < r.from_seq {
                pending_entries.push(PendingEntry::Immediate(AuditIssue {
                    severity: AuditSeverity::Tampered,
                    kind: AuditIssueKind::BrokenHashChain,
                    seq: Some(r.from_seq),
                    message: format!(
                        "归档节点序号不连续：期望 #{expected_next_seq}，实际 #{}..#{}",
                        r.from_seq, r.to_seq
                    ),
                }));
            }
            if r.prev_anchor_hash != expected_prev_hash {
                pending_entries.push(PendingEntry::Immediate(AuditIssue {
                    severity: AuditSeverity::Tampered,
                    kind: AuditIssueKind::BrokenHashChain,
                    seq: Some(r.from_seq),
                    message: format!("归档节点 #{}..#{} 前驱哈希不匹配（疑似被删改）", r.from_seq, r.to_seq),
                }));
            }
            let digest = r.compute_hash(&self.doc_id);
            let hex_d = hex_encode(&digest);
            if hex_d != r.rollup_hash {
                pending_entries.push(PendingEntry::Immediate(AuditIssue {
                    severity: AuditSeverity::Tampered,
                    kind: AuditIssueKind::BrokenHashChain,
                    seq: Some(r.to_seq),
                    message: format!("归档节点 #{}..#{} 摘要被篡改", r.from_seq, r.to_seq),
                }));
            } else {
                let job_idx = sig_jobs.len();
                sig_jobs.push(SigCheckJob {
                    pubkey_hex: self.author_of(r.compacted_by_idx).map(|a| a.pubkey_hex.as_str()),
                    digest,
                    sig_hex: &r.sig_hex,
                    on_fail: AuditIssue {
                        severity: AuditSeverity::Tampered,
                        kind: AuditIssueKind::InvalidRollupSignature,
                        seq: Some(r.to_seq),
                        message: format!("归档节点 #{}..#{} ECDSA 数字签名验证失败", r.from_seq, r.to_seq),
                    },
                });
                pending_entries.push(PendingEntry::SigJob(job_idx));
            }
            expected_prev_hash = r.anchor_hash.clone();
            expected_next_seq = r.to_seq.saturating_add(1);
            prev_ts = r.to_ts_ms;
        }

        // 2. 校验每条详细提交
        if self.commits.is_empty() && self.rollups.is_empty() {
            pending_entries.push(PendingEntry::Immediate(AuditIssue {
                severity: AuditSeverity::Tampered,
                kind: AuditIssueKind::BrokenHashChain,
                seq: None,
                message: "审计日志为空，缺少创世提交".into(),
            }));
        }
        for c in &self.commits {
            if c.seq != expected_next_seq {
                pending_entries.push(PendingEntry::Immediate(AuditIssue {
                    severity: AuditSeverity::Tampered,
                    kind: AuditIssueKind::BrokenHashChain,
                    seq: Some(c.seq),
                    message: format!("提交序号断裂：期望 #{expected_next_seq}，实际 #{}", c.seq),
                }));
            }
            if c.prev_hash != expected_prev_hash {
                pending_entries.push(PendingEntry::Immediate(AuditIssue {
                    severity: AuditSeverity::Tampered,
                    kind: AuditIssueKind::BrokenHashChain,
                    seq: Some(c.seq),
                    message: format!("提交 #{} 的前驱哈希链断裂（历史记录可能被删除或篡改）", c.seq),
                }));
            }
            let digest = c.compute_hash(&self.doc_id);
            let hex_d = hex_encode(&digest);
            if hex_d != c.commit_hash {
                pending_entries.push(PendingEntry::Immediate(AuditIssue {
                    severity: AuditSeverity::Tampered,
                    kind: AuditIssueKind::BrokenHashChain,
                    seq: Some(c.seq),
                    message: format!("提交 #{} 内容哈希校验失败（记录字段已被擅改）", c.seq),
                }));
            } else {
                let job_idx = sig_jobs.len();
                sig_jobs.push(SigCheckJob {
                    pubkey_hex: self.author_of(c.committer_idx).map(|a| a.pubkey_hex.as_str()),
                    digest,
                    sig_hex: &c.sig_hex,
                    on_fail: AuditIssue {
                        severity: AuditSeverity::Tampered,
                        kind: AuditIssueKind::InvalidCommitSignature,
                        seq: Some(c.seq),
                        message: format!("提交 #{} 的作者 ECDSA 数字签名无效", c.seq),
                    },
                });
                pending_entries.push(PendingEntry::SigJob(job_idx));
            }

            // 校验联署签名
            for co in &c.co_signers {
                if co.attested_by_peer {
                    let Some(digest_32) = hex_decode_32(&co.changes_digest) else {
                        pending_entries.push(PendingEntry::Immediate(AuditIssue {
                            severity: AuditSeverity::Tampered,
                            kind: AuditIssueKind::InvalidCoSignerSignature,
                            seq: Some(c.seq),
                            message: format!("提交 #{} 的协作联署摘要格式损坏", c.seq),
                        }));
                        continue;
                    };
                    let name = self
                        .author_of(co.author_idx)
                        .map(|a| a.short_label())
                        .unwrap_or_else(|| "未知成员".into());
                    let job_idx = sig_jobs.len();
                    sig_jobs.push(SigCheckJob {
                        pubkey_hex: self.author_of(co.author_idx).map(|a| a.pubkey_hex.as_str()),
                        digest: digest_32,
                        sig_hex: &co.sig_hex,
                        on_fail: AuditIssue {
                            severity: AuditSeverity::Tampered,
                            kind: AuditIssueKind::InvalidCoSignerSignature,
                            seq: Some(c.seq),
                            message: format!("提交 #{} 中协作者「{name}」的联署签名校验失败", c.seq),
                        },
                    });
                    pending_entries.push(PendingEntry::SigJob(job_idx));
                } else {
                    let name = self
                        .author_of(co.author_idx)
                        .map(|a| a.short_label())
                        .unwrap_or_else(|| "未知成员".into());
                    pending_entries.push(PendingEntry::Immediate(AuditIssue {
                        severity: AuditSeverity::Warning,
                        kind: AuditIssueKind::UnattestedCollabEdits,
                        seq: Some(c.seq),
                        message: format!("提交 #{} 中「{name}」的改动由保存宿主代签（无成员独立联署）", c.seq),
                    }));
                }
            }

            // 历史外部修改缺口提醒
            if c.external_gap_hash.is_some() {
                pending_entries.push(PendingEntry::Immediate(AuditIssue {
                    severity: AuditSeverity::Warning,
                    kind: AuditIssueKind::HistoricalExternalGap,
                    seq: Some(c.seq),
                    message: if strict {
                        format!("提交 #{} 之前曾检测到绕过审计的外部软件修改（已永久留痕）", c.seq)
                    } else {
                        format!("提交 #{} 之前曾有外部软件（如 WPS / Excel）修改衔接，期间变更未逐格记录", c.seq)
                    },
                }));
            }

            // 时钟倒退检测
            if prev_ts > 0 && c.ts_ms.saturating_add(CLOCK_SKEW_TOLERANCE_MS) < prev_ts {
                pending_entries.push(PendingEntry::Immediate(AuditIssue {
                    severity: AuditSeverity::Warning,
                    kind: AuditIssueKind::ClockRollback,
                    seq: Some(c.seq),
                    message: format!("提交 #{} 本机时间戳早于前一条记录（本机时钟可能异常或被回调）", c.seq),
                }));
            }

            expected_prev_hash = c.commit_hash.clone();
            expected_next_seq = c.seq.saturating_add(1);
            prev_ts = c.ts_ms;
        }

        // Batch verify ECDSA signatures with per-thread cached CNG provider & imported keys.
        let sig_ok_vec: Vec<std::sync::atomic::AtomicBool> = (0..sig_jobs.len())
            .map(|_| std::sync::atomic::AtomicBool::new(false))
            .collect();
        let run_verify = |job: &SigCheckJob<'_>, verifier: &mut crypto_cng::BatchVerifier| -> bool {
            let Some(pk_hex) = job.pubkey_hex else {
                return false;
            };
            let (Some(pk), Some(sig)) = (hex_decode_64(pk_hex), hex_decode_64(job.sig_hex)) else {
                return false;
            };
            verifier.verify_p256_sha256(&pk, &job.digest, &sig)
        };
        if sig_jobs.len() >= 16 {
            let workers = crate::formula::pool::max_workers()
                .min(8)
                .min(sig_jobs.len() / 4)
                .max(1);
            let next_idx = std::sync::atomic::AtomicUsize::new(0);
            let jobs_ref = &sig_jobs;
            let out_ref = &sig_ok_vec;
            crate::formula::pool::run_parallel(workers, |_| {
                let mut verifier = crypto_cng::BatchVerifier::new();
                loop {
                    let start = next_idx.fetch_add(4, std::sync::atomic::Ordering::Relaxed);
                    if start >= jobs_ref.len() {
                        break;
                    }
                    let end = (start + 4).min(jobs_ref.len());
                    for i in start..end {
                        if run_verify(&jobs_ref[i], &mut verifier) {
                            out_ref[i].store(true, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                }
            });
        } else if !sig_jobs.is_empty() {
            let mut verifier = crypto_cng::BatchVerifier::new();
            for (job, out) in sig_jobs.iter().zip(sig_ok_vec.iter()) {
                if run_verify(job, &mut verifier) {
                    out.store(true, std::sync::atomic::Ordering::Relaxed);
                }
            }
        }
        let mut sig_fail_issues: Vec<Option<AuditIssue>> =
            sig_jobs.into_iter().map(|j| Some(j.on_fail)).collect();
        for entry in pending_entries {
            match entry {
                PendingEntry::Immediate(issue) => res.push_issue(issue),
                PendingEntry::SigJob(idx) => {
                    if !sig_ok_vec[idx].load(std::sync::atomic::Ordering::Relaxed)
                        && let Some(issue) = sig_fail_issues[idx].take()
                    {
                        res.push_issue(issue);
                    }
                }
            }
        }

        // 3. 核对当前工作簿正文状态哈希与最新提交是否一致（抓出 Excel/WPS 静默改数！）
        if let Some(expected_st) = self.head_state_hash() {
            if expected_st != current_state_hash {
                let legacy_match = self.version < AUDIT_FORMAT_VERSION
                    && expected_st == workbook_state_hash_inner(wb, true);
                if legacy_match {
                    res.push_issue(AuditIssue {
                        severity: AuditSeverity::Warning,
                        kind: AuditIssueKind::LegacyStateHashFormat,
                        seq: Some(self.head_seq()),
                        message: format!(
                            "提交 #{} 使用旧版 v{} 有损长文本状态哈希，建议重新保存以升级至 v{} 完整正文校验",
                            self.head_seq(),
                            self.version,
                            AUDIT_FORMAT_VERSION
                        ),
                    });
                } else {
                    let last_who = self
                        .head()
                        .and_then(|c| self.author_of(c.committer_idx))
                        .map(|a| a.short_label())
                        .unwrap_or_else(|| "未知".into());
                    res.push_issue(AuditIssue {
                        severity: if strict {
                            AuditSeverity::Tampered
                        } else {
                            AuditSeverity::Warning
                        },
                        kind: AuditIssueKind::ExternalModification,
                        seq: Some(self.head_seq()),
                        message: if strict {
                            format!(
                                "检测到绕过严格防篡改审计的外部修改：当前表格数据与最新合规提交 #{}（{last_who}）不一致（可能曾用 Excel/WPS 修改或被直接篡改）",
                                self.head_seq()
                            )
                        } else {
                            format!(
                                "该文件在提交 #{}（{last_who}）之后曾通过外部软件（如 WPS / Excel）修改，期间变更未纳入记录；在 CELLAN 中保存后将自动衔接新基线",
                                self.head_seq()
                            )
                        },
                    });
                }
            }
        }

        res
    }

    /// 验证一份外部导入的 `.cellan-audit` 冷归档包是否与当前文件中的 `AuditRollup` 锚点严丝合缝匹配
    pub fn verify_cold_archive(&self, archive: &AuditColdArchive) -> ColdArchiveVerifyResult {
        if archive.doc_id != self.doc_id {
            return ColdArchiveVerifyResult {
                valid: false,
                matched_rollup_idx: None,
                commit_count: archive.commits.len(),
                summary: format!(
                    "归档包文档标识不匹配（归档={}，当前={}）",
                    &archive.doc_id[..archive.doc_id.len().min(8)],
                    &self.doc_id[..self.doc_id.len().min(8)]
                ),
            };
        }
        let Some(rollup_idx) = self.rollups.iter().position(|r| {
            r.from_seq == archive.rollup.from_seq
                && r.to_seq == archive.rollup.to_seq
                && r.anchor_hash == archive.rollup.anchor_hash
                && r.commit_merkle_root == archive.rollup.commit_merkle_root
        }) else {
            return ColdArchiveVerifyResult {
                valid: false,
                matched_rollup_idx: None,
                commit_count: archive.commits.len(),
                summary: "当前文件中不存在与该归档包匹配的折叠锚点（可能已被伪造或不属于本阶段）".into(),
            };
        };

        let target = &self.rollups[rollup_idx];
        let mut expected_prev = target.prev_anchor_hash.clone();
        let mut expected_seq = target.from_seq;
        let mut hashes: Vec<&str> = Vec::with_capacity(archive.commits.len());

        for c in &archive.commits {
            if c.seq != expected_seq || c.prev_hash != expected_prev {
                return ColdArchiveVerifyResult {
                    valid: false,
                    matched_rollup_idx: Some(rollup_idx),
                    commit_count: archive.commits.len(),
                    summary: format!("归档包内提交 #{} 哈希链断裂", c.seq),
                };
            }
            let mut digest = c.compute_hash(&archive.doc_id);
            if hex_encode(&digest) != c.commit_hash {
                let mut repaired = (**c).clone();
                if repair_legacy_float_drift_commit(
                    &archive.doc_id,
                    &archive.author_dict,
                    &mut repaired,
                ) {
                    digest = repaired.compute_hash(&archive.doc_id);
                } else {
                    return ColdArchiveVerifyResult {
                        valid: false,
                        matched_rollup_idx: Some(rollup_idx),
                        commit_count: archive.commits.len(),
                        summary: format!("归档包内提交 #{} 内容哈希被篡改", c.seq),
                    };
                }
            }
            let sig_ok = archive
                .author_dict
                .get(c.committer_idx as usize)
                .is_some_and(|a| verify_digest_hex(&a.pubkey_hex, &digest, &c.sig_hex));
            if !sig_ok {
                return ColdArchiveVerifyResult {
                    valid: false,
                    matched_rollup_idx: Some(rollup_idx),
                    commit_count: archive.commits.len(),
                    summary: format!("归档包内提交 #{} ECDSA 签名验证失败", c.seq),
                };
            }
            hashes.push(&c.commit_hash);
            expected_prev = c.commit_hash.clone();
            expected_seq = expected_seq.saturating_add(1);
        }

        if expected_seq != target.to_seq.saturating_add(1)
            || expected_prev != target.anchor_hash
            || compute_merkle_root(&hashes) != target.commit_merkle_root
        {
            return ColdArchiveVerifyResult {
                valid: false,
                matched_rollup_idx: Some(rollup_idx),
                commit_count: archive.commits.len(),
                summary: "归档包 Merkle 根或尾锚点哈希与文件内嵌记录不一致（已篡改）".into(),
            };
        }

        ColdArchiveVerifyResult {
            valid: true,
            matched_rollup_idx: Some(rollup_idx),
            commit_count: archive.commits.len(),
            summary: format!(
                "验真通过：完整还原历史提交 #{}..#{}（共 {} 条，Merkle 根与全部 ECDSA 签名匹配）",
                target.from_seq,
                target.to_seq,
                archive.commits.len()
            ),
        }
    }

    /// 导出可读 CSV 审计报告（含 UTF-8 BOM，Excel 双击打开不乱码）
    pub fn export_csv(&self) -> String {
        let mut out = String::from("\u{FEFF}序号,时间(UTC),提交者,Windows账户,设备,公钥指纹,动作,工作表,位置/摘要,原值,新值,联署状态,提交哈希\r\n");
        let csv_esc = crate::audit_ops::csv_field;
        for r in &self.rollups {
            let who = self.author_of(r.compacted_by_idx);
            let line = [
                format!("#{}..#{}", r.from_seq, r.to_seq),
                format_utc_ms(r.to_ts_ms),
                who.map(|a| a.display_name.as_str()).unwrap_or("").to_string(),
                who.map(|a| a.os_user.as_str()).unwrap_or("").to_string(),
                who.map(|a| a.machine.as_str()).unwrap_or("").to_string(),
                who.map(|a| a.fingerprint()).unwrap_or_default(),
                "历史归档折叠".into(),
                "(归档锚点)".into(),
                format!("共折叠 {} 条提交 / {} 格变更", r.to_seq - r.from_seq + 1, r.total_cell_changes),
                String::new(),
                String::new(),
                "锚点已签".into(),
                r.anchor_hash.clone(),
            ];
            out.push_str(&line.iter().map(|s| csv_esc(s)).collect::<Vec<_>>().join(","));
            out.push_str("\r\n");
        }
        for c in &self.commits {
            let committer = self.author_of(c.committer_idx);
            let co_note = if c.co_signers.is_empty() {
                "单人已签".to_string()
            } else {
                let peer_ok = c.co_signers.iter().filter(|x| x.attested_by_peer).count();
                format!("多人协作（{peer_ok}/{} 独立联署）", c.co_signers.len())
            };
            if c.cells.is_empty() && c.bulk_ops.is_empty() {
                let line = [
                    format!("#{}", c.seq),
                    format_utc_ms(c.ts_ms),
                    committer.map(|a| a.display_name.as_str()).unwrap_or("").to_string(),
                    committer.map(|a| a.os_user.as_str()).unwrap_or("").to_string(),
                    committer.map(|a| a.machine.as_str()).unwrap_or("").to_string(),
                    committer.map(|a| a.fingerprint()).unwrap_or_default(),
                    c.action.clone(),
                    String::new(),
                    String::new(),
                    String::new(),
                    String::new(),
                    co_note.clone(),
                    c.commit_hash.clone(),
                ];
                out.push_str(&line.iter().map(|s| csv_esc(s)).collect::<Vec<_>>().join(","));
                out.push_str("\r\n");
            }
            for ch in &c.cells {
                let who = self.author_of(ch.author_idx).or(committer);
                let line = [
                    format!("#{}", c.seq),
                    format_utc_ms(c.ts_ms),
                    who.map(|a| a.display_name.as_str()).unwrap_or("").to_string(),
                    who.map(|a| a.os_user.as_str()).unwrap_or("").to_string(),
                    who.map(|a| a.machine.as_str()).unwrap_or("").to_string(),
                    who.map(|a| a.fingerprint()).unwrap_or_default(),
                    c.action.clone(),
                    self.sheet_of(ch.sheet_idx).to_string(),
                    crate::model::cell_name(ch.row, ch.col),
                    ch.before.summary(),
                    ch.after.summary(),
                    co_note.clone(),
                    c.commit_hash.clone(),
                ];
                out.push_str(&line.iter().map(|s| csv_esc(s)).collect::<Vec<_>>().join(","));
                out.push_str("\r\n");
            }
            for bo in &c.bulk_ops {
                let who = self.author_of(bo.author_idx).or(committer);
                let line = [
                    format!("#{}", c.seq),
                    format_utc_ms(c.ts_ms),
                    who.map(|a| a.display_name.as_str()).unwrap_or("").to_string(),
                    who.map(|a| a.os_user.as_str()).unwrap_or("").to_string(),
                    who.map(|a| a.machine.as_str()).unwrap_or("").to_string(),
                    who.map(|a| a.fingerprint()).unwrap_or_default(),
                    bo.kind.clone(),
                    self.sheet_of(bo.sheet_idx).to_string(),
                    bo.summary.clone(),
                    String::new(),
                    String::new(),
                    co_note.clone(),
                    c.commit_hash.clone(),
                ];
                out.push_str(&line.iter().map(|s| csv_esc(s)).collect::<Vec<_>>().join(","));
                out.push_str("\r\n");
            }
        }
        out
    }

    // -----------------------------------------------------------------------
    // 紧凑二进制 + DEFLATE 编解码
    // -----------------------------------------------------------------------

    fn encode_compact_into<W: Write>(&self, writer: W) -> Result<W> {
        #[derive(Serialize)]
        struct AuditLogHeaderRef<'a> {
            #[serde(rename = "v")]
            version: u16,
            #[serde(rename = "id")]
            doc_id: &'a str,
            #[serde(rename = "ct")]
            created_ts_ms: u64,
            #[serde(rename = "cu")]
            created_by_idx: u16,
            #[serde(rename = "mb")]
            max_embedded_bytes: u32,
            #[serde(rename = "mc")]
            max_detailed_commits: u32,
            #[serde(rename = "ad")]
            author_dict: &'a [AuditAuthor],
            #[serde(rename = "sd")]
            sheet_dict: &'a [String],
            #[serde(rename = "ls", skip_serializing_if = "<[_]>::is_empty")]
            live_sheet_slots: &'a [(String, u16)],
            #[serde(rename = "ro", skip_serializing_if = "<[_]>::is_empty")]
            rollups: &'a [AuditRollup],
            #[serde(rename = "cm", skip_serializing_if = "<[_]>::is_empty")]
            commits: &'a [Arc<AuditCommit>],
            #[serde(rename = "sa", skip_serializing_if = "std::ops::Not::not")]
            strict_tamper_alert: bool,
        }
        let header = AuditLogHeaderRef {
            version: self.version,
            doc_id: &self.doc_id,
            created_ts_ms: self.created_ts_ms,
            created_by_idx: self.created_by_idx,
            max_embedded_bytes: self.max_embedded_bytes,
            max_detailed_commits: self.max_detailed_commits,
            author_dict: &self.author_dict,
            sheet_dict: &self.sheet_dict,
            live_sheet_slots: &self.live_sheet_slots,
            rollups: &self.rollups,
            commits: &self.commits,
            strict_tamper_alert: self.is_strict_tamper_alert(),
        };
        let json = serde_json::to_vec(&header).context("序列化审计日志头失败")?;
        let blame_raw = encode_blame_varint(&self.blame);

        let mut enc = DeflateEncoder::new(writer, Compression::default());
        enc.write_all(&(json.len() as u32).to_le_bytes())
            .context("压缩审计载荷失败")?;
        enc.write_all(&json).context("压缩审计载荷失败")?;
        enc.write_all(&(blame_raw.len() as u32).to_le_bytes())
            .context("压缩审计载荷失败")?;
        enc.write_all(&blame_raw).context("压缩审计载荷失败")?;
        enc.finish().context("完成审计载荷压缩失败")
    }

    fn compact_cache_key(&self) -> u128 {
        #[cfg(test)]
        COMPACT_KEY_SCAN_CALLS.with(|c| c.set(c.get() + 1));
        let mut fp = FastFp128::new();
        fp.mix_u64(u64::from(self.version));
        fp.mix_str(&self.doc_id);
        fp.mix_u64(self.created_ts_ms);
        fp.mix_u64(u64::from(self.created_by_idx));
        fp.mix_u64(u64::from(self.max_embedded_bytes));
        fp.mix_u64(u64::from(self.max_detailed_commits));
        fp.mix_u64(u64::from(self.is_strict_tamper_alert()));

        fp.mix_u64(self.author_dict.len() as u64);
        for a in &self.author_dict {
            fp.mix_str(&a.display_name);
            fp.mix_str(&a.os_user);
            fp.mix_str(&a.machine);
            fp.mix_str(&a.pubkey_hex);
        }
        fp.mix_u64(self.sheet_dict.len() as u64);
        for s in &self.sheet_dict {
            fp.mix_str(s);
        }
        fp.mix_u64(self.live_sheet_slots.len() as u64);
        for (name, slot) in &self.live_sheet_slots {
            fp.mix_str(name);
            fp.mix_u64(u64::from(*slot));
        }
        fp.mix_u64(self.rollups.len() as u64);
        for r in &self.rollups {
            fp.mix_u64(r.from_seq);
            fp.mix_u64(r.to_seq);
            fp.mix_u64(r.from_ts_ms);
            fp.mix_u64(r.to_ts_ms);
            fp.mix_str(&r.prev_anchor_hash);
            fp.mix_str(&r.anchor_hash);
            fp.mix_str(&r.commit_merkle_root);
            fp.mix_u64(r.author_counts.len() as u64);
            for &(au, cnt) in &r.author_counts {
                fp.mix_u64((u64::from(au) << 32) | u64::from(cnt));
            }
            fp.mix_u64(r.total_cell_changes);
            fp.mix_u64(u64::from(r.compacted_by_idx));
            fp.mix_u64(r.compacted_ts_ms);
            fp.mix_str(&r.rollup_hash);
            fp.mix_str(&r.sig_hex);
        }
        fp.mix_u64(self.commits.len() as u64);
        for c in &self.commits {
            fp.mix_u64(c.seq);
            fp.mix_u64(c.ts_ms);
            fp.mix_str(&c.prev_hash);
            fp.mix_str(&c.state_hash);
            match &c.external_gap_hash {
                Some(eg) => {
                    fp.mix_u64(1);
                    fp.mix_str(eg);
                }
                None => fp.mix_u64(0),
            }
            fp.mix_u64(u64::from(c.committer_idx));
            fp.mix_str(&c.action);
            fp.mix_u64(c.cells.len() as u64);
            for ch in &c.cells {
                fp.mix_u64(
                    (u64::from(ch.sheet_idx) << 48)
                        | (u64::from(ch.author_idx) << 32)
                        | u64::from(ch.col),
                );
                fp.mix_u64(u64::from(ch.row));
                fp.mix_snap(&ch.before);
                fp.mix_snap(&ch.after);
            }
            fp.mix_u64(u64::from(c.total_cell_changes));
            fp.mix_str(&c.overflow_digest);
            fp.mix_u64(c.bulk_ops.len() as u64);
            for bo in &c.bulk_ops {
                fp.mix_u64((u64::from(bo.author_idx) << 16) | u64::from(bo.sheet_idx));
                fp.mix_str(&bo.kind);
                fp.mix_str(&bo.summary);
                fp.mix_str(&bo.range_digest);
            }
            fp.mix_u64(c.co_signers.len() as u64);
            for co in &c.co_signers {
                fp.mix_u64(
                    (u64::from(co.author_idx) << 33)
                        | (u64::from(co.attested_by_peer) << 32)
                        | u64::from(co.change_count),
                );
                fp.mix_str(&co.changes_digest);
                fp.mix_str(&co.sig_hex);
            }
            fp.mix_u64(u64::from(c.strict_alert));
            fp.mix_str(&c.commit_hash);
            fp.mix_str(&c.sig_hex);
        }
        fp.mix_u64(self.blame.len() as u64);
        for b in &self.blame {
            fp.mix_u64(
                (u64::from(b.sheet_idx) << 48)
                    | (u64::from(b.author_idx) << 32)
                    | u64::from(b.col),
            );
            fp.mix_u64((u64::from(b.row) << 32) ^ b.seq);
            fp.mix_u64(b.ts_ms);
        }
        fp.finish()
    }

    fn encode_compact_fresh(&self) -> Result<Arc<[u8]>> {
        #[cfg(test)]
        COMPACT_ENCODE_CALLS.with(|c| c.set(c.get() + 1));
        let mut out = Vec::with_capacity(PAYLOAD_MAGIC.len() + 1024);
        out.extend_from_slice(PAYLOAD_MAGIC);
        let out = self.encode_compact_into(out)?;
        Ok(Arc::from(out))
    }

    /// Mutable-receiver fast path (e.g. `compact_if_needed`): keys by monotonic mutation epoch
    /// without linearly scanning `commits + blame` to compute a fingerprint.
    fn encode_compact_shared_mut(&mut self) -> Result<Arc<[u8]>> {
        let epoch = self.compact_cache.epoch;
        if let Some(entry) = self.compact_cache.cached.get_mut().unwrap_or_else(|e| e.into_inner()).as_ref()
            && entry.epoch == epoch
        {
            return Ok(Arc::clone(&entry.bytes));
        }
        let shared = self.encode_compact_fresh()?;
        *self.compact_cache.cached.get_mut().unwrap_or_else(|e| e.into_inner()) = Some(CompactCacheEntry {
            epoch,
            fp: None,
            bytes: Arc::clone(&shared),
        });
        Ok(shared)
    }

    fn encode_compact_shared(&self) -> Result<Arc<[u8]>> {
        if self.compact_cache.sealed {
            let epoch = self.compact_cache.epoch;
            {
                let guard = self.compact_cache.cached.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(entry) = guard.as_ref()
                    && entry.epoch == epoch
                {
                    return Ok(Arc::clone(&entry.bytes));
                }
            }
            let shared = self.encode_compact_fresh()?;
            let mut guard = self.compact_cache.cached.lock().unwrap_or_else(|e| e.into_inner());
            *guard = Some(CompactCacheEntry {
                epoch,
                fp: None,
                bytes: Arc::clone(&shared),
            });
            return Ok(shared);
        }
        let key = self.compact_cache_key();
        {
            let guard = self.compact_cache.cached.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = guard.as_ref()
                && entry.fp == Some(key)
            {
                return Ok(Arc::clone(&entry.bytes));
            }
        }
        let shared = self.encode_compact_fresh()?;
        let mut guard = self.compact_cache.cached.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(CompactCacheEntry {
            epoch: self.compact_cache.epoch,
            fp: Some(key),
            bytes: Arc::clone(&shared),
        });
        Ok(shared)
    }

    pub fn encoded_compact_len(&self) -> Result<usize> {
        Ok(self.encode_compact_shared()?.len())
    }

    pub fn encode_compact_bytes(&self) -> Result<Vec<u8>> {
        Ok(self.encode_compact_shared()?.to_vec())
    }

    #[cfg(test)]
    fn encode_compact_bytes_uncached(&self) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(PAYLOAD_MAGIC.len() + 1024);
        out.extend_from_slice(PAYLOAD_MAGIC);
        self.encode_compact_into(out)
    }

    pub fn decode_compact_bytes(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < PAYLOAD_MAGIC.len() || &bytes[..PAYLOAD_MAGIC.len()] != PAYLOAD_MAGIC {
            anyhow::bail!("审计载荷魔数不匹配或已损坏");
        }
        let dec = DeflateDecoder::new(&bytes[PAYLOAD_MAGIC.len()..]);
        let mut plain = Vec::new();
        // 解压安全上限（16 MB 防 zip bomb）
        dec.take(16 * 1024 * 1024 + 1)
            .read_to_end(&mut plain)
            .context("解压审计载荷失败")?;
        anyhow::ensure!(plain.len() <= 16 * 1024 * 1024, "审计载荷解压超限");
        anyhow::ensure!(plain.len() >= 8, "审计载荷被截断");

        let json_len = u32::from_le_bytes(plain[0..4].try_into().unwrap()) as usize;
        anyhow::ensure!(plain.len() >= 4 + json_len + 4, "审计头长度越界");
        let header: AuditLogHeader =
            serde_json::from_slice(&plain[4..4 + json_len]).context("解析审计日志头失败")?;
        let blame_off = 4 + json_len;
        let blame_len = u32::from_le_bytes(plain[blame_off..blame_off + 4].try_into().unwrap()) as usize;
        anyhow::ensure!(plain.len() >= blame_off + 4 + blame_len, "审计溯源段长度越界");
        let blame = decode_blame_varint(&plain[blame_off + 4..blame_off + 4 + blame_len])?;

        let strict_tamper_alert =
            header.strict_tamper_alert || header.commits.iter().any(|c| c.strict_alert);
        let mut log = Self {
            version: header.version,
            doc_id: header.doc_id,
            created_ts_ms: header.created_ts_ms,
            created_by_idx: header.created_by_idx,
            max_embedded_bytes: header.max_embedded_bytes,
            max_detailed_commits: header.max_detailed_commits,
            author_dict: header.author_dict,
            sheet_dict: header.sheet_dict,
            live_sheet_slots: header.live_sheet_slots,
            rollups: header.rollups,
            commits: header.commits,
            blame,
            strict_tamper_alert,
            last_compacted: None,
            unarchived: Vec::new(),
            staged_steps: Vec::new(),
            compact_cache: CompactBytesCache::default(),
        };
        // 对旧版未开启 serde_json/float_roundtrip 时因重开再保存写入磁盘的 ±1~2 ULP 浮点漂移，
        // 仅在能够完整还原出匹配原始 256-bit commit_hash 且通过作者 ECDSA 验签的精确位模式时自动无损修复。
        log.repair_legacy_float_drift();
        Ok(log)
    }

    fn repair_legacy_float_drift(&mut self) {
        let doc_id = self.doc_id.clone();
        let mut repaired_any = false;
        for c in &mut self.commits {
            if c.cells
                .iter()
                .any(|ch| matches!(ch.before, AuditSnap::Num(_)) || matches!(ch.after, AuditSnap::Num(_)))
                && repair_legacy_float_drift_commit(&doc_id, &self.author_dict, Arc::make_mut(c))
            {
                repaired_any = true;
            }
        }
        if repaired_any {
            self.compact_cache.mark_mutated();
        }
    }

    pub fn encode_base64(&self) -> Result<String> {
        let raw = self.encode_compact_shared()?;
        Ok(base64::engine::general_purpose::STANDARD.encode(raw.as_ref()))
    }

    pub fn decode_base64(b64: &str) -> Result<Self> {
        // F04：载荷解压后上限 16 MiB，压缩体不会超过其两倍；先按 Base64 长度拒绝超限载荷再分配
        const MAX_AUDIT_BASE64_BYTES: usize = 48 * 1024 * 1024;
        anyhow::ensure!(
            b64.len() <= MAX_AUDIT_BASE64_BYTES,
            "审计 Base64 载荷超出安全上限"
        );
        let cleaned: String = b64.chars().filter(|c| !c.is_ascii_whitespace()).collect();
        let raw = base64::engine::general_purpose::STANDARD
            .decode(cleaned.as_bytes())
            .context("解码审计 Base64 载荷失败")?;
        Self::decode_compact_bytes(&raw)
    }
}

/// 独立校验 `WorkbookAudit`（包括处理审计部件被剥离、损坏的异常状态）
pub fn verify_workbook_audit(wb: &Workbook) -> Option<AuditVerification> {
    if let Some(log) = wb.audit.log.as_ref() {
        return Some(log.verify_against_workbook(wb));
    }
    if let Some(marker) = wb.audit.stripped_marker.as_ref() {
        let strict_marker = marker.split('|').nth(3) == Some("strict");
        let severity = if strict_marker {
            AuditSeverity::Tampered
        } else {
            AuditSeverity::Warning
        };
        let mut v = AuditVerification {
            severity,
            doc_id: marker.split('|').nth(1).map(|s| s.to_string()),
            head_seq: 0,
            head_hash: String::new(),
            current_state_hash: workbook_state_hash(wb),
            expected_state_hash: None,
            embedded_bytes: 0,
            detailed_commit_count: 0,
            rolled_up_commit_count: 0,
            blame_count: 0,
            strict_tamper_alert: strict_marker,
            issues: Vec::new(),
        };
        v.push_issue(AuditIssue {
            severity,
            kind: AuditIssueKind::AuditStripped,
            seq: None,
            message: if strict_marker {
                format!(
                    "审计记录被剥离！文档属性标明此文件曾启用严格防篡改审计（{marker}），但内嵌审计部件已丢失（可能被外部软件清除或人为删除）"
                )
            } else {
                "该文件原有的编辑审计记录在外部软件（如 WPS / Excel）保存时已被清除；如需继续留痕，可在审计面板中重新开启。".into()
            },
        });
        return Some(v);
    }
    if let Some(err) = wb.audit.parse_error.as_ref() {
        let mut v = AuditVerification {
            severity: AuditSeverity::Tampered,
            doc_id: None,
            head_seq: 0,
            head_hash: String::new(),
            current_state_hash: workbook_state_hash(wb),
            expected_state_hash: None,
            embedded_bytes: 0,
            detailed_commit_count: 0,
            rolled_up_commit_count: 0,
            blame_count: 0,
            strict_tamper_alert: false,
            issues: Vec::new(),
        };
        v.push_issue(AuditIssue {
            severity: AuditSeverity::Tampered,
            kind: AuditIssueKind::CorruptPayload,
            seq: None,
            message: format!("内嵌审计数据损坏或遭非法篡改：{err}"),
        });
        return Some(v);
    }
    None
}

// ---------------------------------------------------------------------------
// OOXML 读写与干净副本剥离（支持 Excel 重命名 customXml/itemN.xml 往返）
// ---------------------------------------------------------------------------

/// 从已打开的 OOXML ZIP 中读取内嵌审计日志及剥离检测标记
pub fn read_from_zip<R: Read + Seek>(zip: &mut zip::ZipArchive<R>) -> WorkbookAudit {
    let mut out = WorkbookAudit::default();
    let names: Vec<String> = zip.file_names().map(str::to_owned).collect();

    // 1. 扫描所有 customXml/*.xml（兼容 Excel 重命名为 customXml/item1.xml 等情况）
    for name in &names {
        let lower = name.to_ascii_lowercase();
        if !lower.starts_with("customxml/")
            || !lower.ends_with(".xml")
            || lower.contains("_rels/")
            || lower.contains("props")
        {
            continue;
        }
        // F04：超过 64 MiB 解压上限的 customXml 项（不可能是 CELLAN 审计部件）安全跳过
        let Some(xml) = crate::fixups::read_zip_part_string_limited(
            zip,
            name,
            crate::fixups::MAX_META_PART_BYTES,
        ) else {
            continue;
        };
        if !xml.contains(AUDIT_XML_NS) || !xml.contains("cellanAudit") {
            continue;
        }
        match extract_payload_from_audit_xml(&xml).and_then(|b64| AuditLog::decode_base64(&b64)) {
            Ok(log) => {
                out.log = Some(Arc::new(log));
                break;
            }
            Err(e) => {
                out.parse_error = Some(format!("{e:#}"));
                break;
            }
        }
    }

    // 2. 检查 docProps/custom.xml 中的轻量防剥离标记 `_sc_audit_meta`
    if out.log.is_none() && out.parse_error.is_none() {
        if let Some(xml) = crate::fixups::read_zip_part_string_limited(
            zip,
            "docProps/custom.xml",
            crate::fixups::MAX_META_PART_BYTES,
        ) {
            if let Some(marker) = extract_custom_prop(&xml, AUDIT_CUSTOM_PROP_NAME) {
                out.stripped_marker = Some(marker);
            }
        }
    }
    out
}

/// 供 `xlsx_fresh::write_direct` 单遍原生直写直接内嵌的全新审计部件集（零二次 ZIP 重写）
pub(crate) struct FreshAuditParts {
    pub(crate) audit_xml: Vec<u8>,
    pub(crate) props_xml: Vec<u8>,
    pub(crate) item_rels_xml: Vec<u8>,
    pub(crate) custom_props_xml: Vec<u8>,
}

fn build_audit_xml_parts(log: &AuditLog) -> Result<(Vec<u8>, Vec<u8>, Vec<u8>, String)> {
    let payload_b64 = log.encode_base64()?;
    let guid = doc_id_to_guid(&log.doc_id);
    let audit_xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\r\n\
         <cellanAudit xmlns=\"{AUDIT_XML_NS}\" version=\"{}\" docId=\"{}\" headSeq=\"{}\" headHash=\"{}\">\
         <payload>{payload_b64}</payload></cellanAudit>",
        log.version,
        crate::model::xml_escape(&log.doc_id),
        log.head_seq(),
        crate::model::xml_escape(log.head_hash()),
    );
    let props_xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\r\n\
         <ds:datastoreItem ds:itemID=\"{guid}\" xmlns:ds=\"http://schemas.openxmlformats.org/officeDocument/2006/customXml\">\
         <ds:schemaRefs><ds:schemaRef ds:uri=\"{AUDIT_XML_NS}\"/></ds:schemaRefs></ds:datastoreItem>"
    );
    let item_rels_xml = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\r\n\
        <Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\
        <Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/customXmlProps\" Target=\"cellanAuditProps.xml\"/>\
        </Relationships>";
    let marker = if log.is_strict_tamper_alert() {
        format!("v1|{}|{}|strict", log.doc_id, log.head_seq())
    } else {
        format!("v1|{}|{}", log.doc_id, log.head_seq())
    };
    Ok((
        audit_xml.into_bytes(),
        props_xml.into_bytes(),
        item_rels_xml.as_bytes().to_vec(),
        marker,
    ))
}

/// 为全新工作簿单遍直写构造内嵌审计 XML 部件与 `docProps/custom.xml` 标记。
pub(crate) fn build_fresh_audit_parts(wb: &Workbook) -> Result<Option<FreshAuditParts>> {
    if wb.audit.strip_on_save {
        return Ok(None);
    }
    let Some(log) = wb.audit.log.as_ref() else {
        return Ok(None);
    };
    let (audit_xml, props_xml, item_rels_xml, marker) = build_audit_xml_parts(log)?;
    let custom_props_xml = match upsert_custom_prop_xml(None, AUDIT_CUSTOM_PROP_NAME, Some(&marker)) {
        CustomPropUpdate::CreateNew(xml) | CustomPropUpdate::Write(xml) => xml.into_bytes(),
        _ => Vec::new(),
    };
    Ok(Some(FreshAuditParts {
        audit_xml,
        props_xml,
        item_rels_xml,
        custom_props_xml,
    }))
}

/// 在单遍 ZIP 写出窗口内规划全部审计部件的新增/替换/删除及关系与内容类型更新，
/// 彻底消除保存受审计工作簿时对 10–100 MB ZIP 包的第二次全包重写。
///
/// 返回 `Ok(true)` 表示已完整规划（无论写入审计或剥离审计），调用方无需再跑 `sync_package_audit`。
pub(crate) fn plan_zip_audit_patch<R: Read + Seek>(
    zip: &mut zip::ZipArchive<R>,
    wb: &Workbook,
    replace_parts: &mut HashMap<String, Vec<u8>>,
    new_parts: &mut HashMap<String, Vec<u8>>,
    deleted: &mut HashSet<String>,
) -> Result<bool> {
    if wb.audit.log.is_none() && !wb.audit.strip_on_save {
        return Ok(false);
    }

    let read_part_text = |zip: &mut zip::ZipArchive<R>,
                          replace_parts: &HashMap<String, Vec<u8>>,
                          new_parts: &HashMap<String, Vec<u8>>,
                          deleted: &HashSet<String>,
                          name: &str|
     -> Option<String> {
        if deleted.contains(name) {
            return None;
        }
        if let Some(b) = replace_parts.get(name).or_else(|| new_parts.get(name)) {
            return String::from_utf8(b.clone()).ok();
        }
        let mut entry = zip.by_name(name).ok()?;
        let bytes = crate::fixups::read_zip_entry_limited(
            &mut entry,
            crate::fixups::MAX_META_PART_BYTES,
        )
        .ok()?;
        String::from_utf8(bytes).ok()
    };

    let put_part = |zip: &zip::ZipArchive<R>,
                    replace_parts: &mut HashMap<String, Vec<u8>>,
                    new_parts: &mut HashMap<String, Vec<u8>>,
                    deleted: &mut HashSet<String>,
                    name: String,
                    bytes: Vec<u8>| {
        deleted.remove(&name);
        if zip.index_for_name(&name).is_some() {
            new_parts.remove(&name);
            replace_parts.insert(name, bytes);
        } else {
            replace_parts.remove(&name);
            new_parts.insert(name, bytes);
        }
    };

    let del_part = |replace_parts: &mut HashMap<String, Vec<u8>>,
                    new_parts: &mut HashMap<String, Vec<u8>>,
                    deleted: &mut HashSet<String>,
                    name: &str| {
        replace_parts.remove(name);
        new_parts.remove(name);
        deleted.insert(name.to_owned());
    };

    // 1. 扫描并标记删除包里所有旧的 cellanAudit 部件（包括 Excel 改名后的 customXml/itemN.xml）
    let candidate_names: Vec<String> = zip
        .file_names()
        .filter(|name| {
            let lower = name.to_ascii_lowercase();
            lower.starts_with("customxml/")
                && lower.ends_with(".xml")
                && !lower.contains("_rels/")
                && !lower.contains("props")
        })
        .map(str::to_owned)
        .collect();
    let mut old_parts = Vec::new();
    for name in candidate_names {
        if let Some(xml) = read_part_text(zip, replace_parts, new_parts, deleted, &name)
            && xml.contains(AUDIT_XML_NS)
            && xml.contains("cellanAudit")
        {
            old_parts.push(name);
        }
    }

    for part in &old_parts {
        del_part(replace_parts, new_parts, deleted, part);
        if let Some(rels_part) = customxml_rels_path(part) {
            if let Some(rels_xml) =
                read_part_text(zip, replace_parts, new_parts, deleted, &rels_part)
            {
                for prop_target in extract_rel_targets(&rels_xml) {
                    let resolved = resolve_customxml_target(&prop_target);
                    del_part(replace_parts, new_parts, deleted, &resolved);
                    if let Some(ct_xml) = read_part_text(
                        zip,
                        replace_parts,
                        new_parts,
                        deleted,
                        "[Content_Types].xml",
                    ) && let Some(next_ct) =
                        remove_content_type_override_xml(&ct_xml, &format!("/{resolved}"))
                    {
                        put_part(
                            zip,
                            replace_parts,
                            new_parts,
                            deleted,
                            "[Content_Types].xml".to_owned(),
                            next_ct.into_bytes(),
                        );
                    }
                }
            }
            del_part(replace_parts, new_parts, deleted, &rels_part);
        }
        if let Some(wb_rels) = read_part_text(
            zip,
            replace_parts,
            new_parts,
            deleted,
            "xl/_rels/workbook.xml.rels",
        ) && let Some(next_rels) = remove_workbook_rel_by_target_xml(&wb_rels, part)
        {
            put_part(
                zip,
                replace_parts,
                new_parts,
                deleted,
                "xl/_rels/workbook.xml.rels".to_owned(),
                next_rels.into_bytes(),
            );
        }
        if let Some(ct_xml) = read_part_text(
            zip,
            replace_parts,
            new_parts,
            deleted,
            "[Content_Types].xml",
        ) && let Some(next_ct) = remove_content_type_override_xml(&ct_xml, &format!("/{part}"))
        {
            put_part(
                zip,
                replace_parts,
                new_parts,
                deleted,
                "[Content_Types].xml".to_owned(),
                next_ct.into_bytes(),
            );
        }
    }

    if wb.audit.strip_on_save || wb.audit.log.is_none() {
        let existing_custom = read_part_text(
            zip,
            replace_parts,
            new_parts,
            deleted,
            "docProps/custom.xml",
        );
        match upsert_custom_prop_xml(existing_custom.as_deref(), AUDIT_CUSTOM_PROP_NAME, None) {
            CustomPropUpdate::Unchanged => {}
            CustomPropUpdate::Write(xml) | CustomPropUpdate::CreateNew(xml) => {
                put_part(
                    zip,
                    replace_parts,
                    new_parts,
                    deleted,
                    "docProps/custom.xml".to_owned(),
                    xml.into_bytes(),
                );
            }
            CustomPropUpdate::RemovePart => {
                del_part(replace_parts, new_parts, deleted, "docProps/custom.xml");
                if let Some(ct_xml) = read_part_text(
                    zip,
                    replace_parts,
                    new_parts,
                    deleted,
                    "[Content_Types].xml",
                ) && let Some(next_ct) =
                    remove_content_type_override_xml(&ct_xml, "/docProps/custom.xml")
                {
                    put_part(
                        zip,
                        replace_parts,
                        new_parts,
                        deleted,
                        "[Content_Types].xml".to_owned(),
                        next_ct.into_bytes(),
                    );
                }
                if let Some(root_rels) =
                    read_part_text(zip, replace_parts, new_parts, deleted, "_rels/.rels")
                    && let Some(next_rels) = remove_root_custom_props_rel_xml(&root_rels)
                {
                    put_part(
                        zip,
                        replace_parts,
                        new_parts,
                        deleted,
                        "_rels/.rels".to_owned(),
                        next_rels.into_bytes(),
                    );
                }
            }
        }
        return Ok(true);
    }

    let log = wb.audit.log.as_ref().unwrap();
    let (audit_xml, props_xml, item_rels_xml, marker) = build_audit_xml_parts(log)?;

    // 2. 写出标准 OOXML Custom XML Part + Props + Rels
    put_part(
        zip,
        replace_parts,
        new_parts,
        deleted,
        AUDIT_CUSTOM_XML_PART.to_owned(),
        audit_xml,
    );
    put_part(
        zip,
        replace_parts,
        new_parts,
        deleted,
        AUDIT_CUSTOM_XML_PROPS_PART.to_owned(),
        props_xml,
    );
    put_part(
        zip,
        replace_parts,
        new_parts,
        deleted,
        AUDIT_CUSTOM_XML_RELS_PART.to_owned(),
        item_rels_xml,
    );

    // 3. 在 xl/_rels/workbook.xml.rels 注册 customXml 关系
    if let Some(wb_rels) = read_part_text(
        zip,
        replace_parts,
        new_parts,
        deleted,
        "xl/_rels/workbook.xml.rels",
    ) && let Some(next_rels) =
        add_workbook_customxml_rel_xml(&wb_rels, "../customXml/cellanAudit.xml")
    {
        put_part(
            zip,
            replace_parts,
            new_parts,
            deleted,
            "xl/_rels/workbook.xml.rels".to_owned(),
            next_rels.into_bytes(),
        );
    }

    // 4. 在 [Content_Types].xml 注册 Override
    for (part_slash, ct) in [
        ("/customXml/cellanAudit.xml", "application/xml"),
        (
            "/customXml/cellanAuditProps.xml",
            "application/vnd.openxmlformats-officedocument.customXmlProperties+xml",
        ),
    ] {
        if let Some(ct_xml) = read_part_text(
            zip,
            replace_parts,
            new_parts,
            deleted,
            "[Content_Types].xml",
        ) && let Some(next_ct) = ensure_content_type_override_xml(&ct_xml, part_slash, ct)
        {
            put_part(
                zip,
                replace_parts,
                new_parts,
                deleted,
                "[Content_Types].xml".to_owned(),
                next_ct.into_bytes(),
            );
        }
    }

    // 5. 在 docProps/custom.xml 写入轻量防剥离标记 `_sc_audit_meta`
    let existing_custom = read_part_text(
        zip,
        replace_parts,
        new_parts,
        deleted,
        "docProps/custom.xml",
    );
    match upsert_custom_prop_xml(
        existing_custom.as_deref(),
        AUDIT_CUSTOM_PROP_NAME,
        Some(&marker),
    ) {
        CustomPropUpdate::CreateNew(xml) => {
            put_part(
                zip,
                replace_parts,
                new_parts,
                deleted,
                "docProps/custom.xml".to_owned(),
                xml.into_bytes(),
            );
            if let Some(root_rels) =
                read_part_text(zip, replace_parts, new_parts, deleted, "_rels/.rels")
                && let Some(next_rels) = ensure_root_custom_props_rel_xml(&root_rels)
            {
                put_part(
                    zip,
                    replace_parts,
                    new_parts,
                    deleted,
                    "_rels/.rels".to_owned(),
                    next_rels.into_bytes(),
                );
            }
            if let Some(ct_xml) = read_part_text(
                zip,
                replace_parts,
                new_parts,
                deleted,
                "[Content_Types].xml",
            ) && let Some(next_ct) = ensure_content_type_override_xml(
                &ct_xml,
                "/docProps/custom.xml",
                "application/vnd.openxmlformats-officedocument.custom-properties+xml",
            ) {
                put_part(
                    zip,
                    replace_parts,
                    new_parts,
                    deleted,
                    "[Content_Types].xml".to_owned(),
                    next_ct.into_bytes(),
                );
            }
        }
        CustomPropUpdate::Write(xml) => {
            put_part(
                zip,
                replace_parts,
                new_parts,
                deleted,
                "docProps/custom.xml".to_owned(),
                xml.into_bytes(),
            );
        }
        CustomPropUpdate::Unchanged | CustomPropUpdate::RemovePart => {}
    }

    Ok(true)
}

/// 在调用方已打开的 `crate::patch::begin_stage_for(path)` 窗口内暂存审计部件改动（不自行落盘）。
pub(crate) fn stage_package_audit(path: &Path, wb: &Workbook) -> Result<()> {
    if wb.audit.log.is_none() && !wb.audit.strip_on_save {
        return Ok(());
    }

    // 1. 清理包里所有旧的 cellanAudit 部件（包括 Excel 改名后的 customXml/itemN.xml）
    let old_parts = find_existing_audit_customxml_parts(path);
    for part in &old_parts {
        let _ = crate::patch::remove_entry(path, part);
        if let Some(rels_part) = customxml_rels_path(part) {
            if let Some(rels_bytes) = crate::fixups::read_part(path, &rels_part) {
                if let Ok(rels_xml) = String::from_utf8(rels_bytes) {
                    for prop_target in extract_rel_targets(&rels_xml) {
                        let resolved = resolve_customxml_target(&prop_target);
                        let _ = crate::patch::remove_entry(path, &resolved);
                        remove_content_type_override(path, &format!("/{resolved}"))?;
                    }
                }
            }
            let _ = crate::patch::remove_entry(path, &rels_part);
        }
        remove_workbook_rel_by_target(path, part)?;
        remove_content_type_override(path, &format!("/{part}"))?;
    }

    if wb.audit.strip_on_save || wb.audit.log.is_none() {
        // 干净副本导出：同时移除 docProps/custom.xml 里的 _sc_audit_meta 标记
        upsert_custom_prop(path, AUDIT_CUSTOM_PROP_NAME, None)?;
        return Ok(());
    }

    let log = wb.audit.log.as_ref().unwrap();
    let (audit_xml, props_xml, item_rels_xml, marker) = build_audit_xml_parts(log)?;

    // 2. 写出标准 OOXML Custom XML Part + Props + Rels
    crate::fixups::write_parts(
        path,
        &[
            (AUDIT_CUSTOM_XML_PART.to_string(), audit_xml),
            (AUDIT_CUSTOM_XML_PROPS_PART.to_string(), props_xml),
            (AUDIT_CUSTOM_XML_RELS_PART.to_string(), item_rels_xml),
        ],
    )?;

    // 3. 在 xl/_rels/workbook.xml.rels 注册 customXml 关系
    add_workbook_customxml_rel(path, "../customXml/cellanAudit.xml")?;

    // 4. 在 [Content_Types].xml 注册 Override
    ensure_content_type_override(path, "/customXml/cellanAudit.xml", "application/xml")?;
    ensure_content_type_override(
        path,
        "/customXml/cellanAuditProps.xml",
        "application/vnd.openxmlformats-officedocument.customXmlProperties+xml",
    )?;

    // 5. 在 docProps/custom.xml 写入轻量防剥离标记 `_sc_audit_meta`
    upsert_custom_prop(path, AUDIT_CUSTOM_PROP_NAME, Some(&marker))?;
    Ok(())
}

/// 将 `wb.audit` 同步写入已生成的 OOXML 包，或在 `strip_on_save` 时彻底剥离全部审计部件。
pub fn sync_package_audit(path: &Path, wb: &Workbook) -> Result<()> {
    if wb.audit.log.is_none() && !wb.audit.strip_on_save {
        return Ok(());
    }
    let already_staged = crate::patch::stage_active_for(path);
    if !already_staged {
        crate::patch::begin_stage_for(path);
    }
    stage_package_audit(path, wb)?;
    if !already_staged {
        let ctx = if wb.audit.strip_on_save || wb.audit.log.is_none() {
            "剥离审计记录失败"
        } else {
            "写入防篡改审计记录失败"
        };
        crate::patch::commit_stage(path).context(ctx)?;
    }
    Ok(())
}

/// 导出不含任何审计日志与标记的「干净副本」`.xlsx`（用于对外发给客户/供应商）
pub fn save_clean_copy(path: &Path, wb: &Workbook) -> Result<()> {
    let selected = crate::xlsx::SaveTarget::for_workbook(wb, path)?;
    save_clean_copy_to(&selected, wb)
}

pub fn save_clean_copy_to(target: &crate::xlsx::SaveTarget, wb: &Workbook) -> Result<()> {
    anyhow::ensure!(!wb.path.as_deref().is_some_and(|source| crate::xlsx::same_file(source, target.path())),
        "对外干净副本不能覆盖当前受审计原文件，请选择新文件名");
    let mut clean = wb.clone();
    clean.audit.log = None;
    clean.audit.stripped_marker = None;
    clean.audit.parse_error = None;
    clean.audit.strip_on_save = true;
    crate::xlsx::save_snapshot_to_target(target, clean).map(|_| ())
}

// ---------------------------------------------------------------------------
// Delta-Varint 编解码（BlameMap 极致压缩：每格约 2~4 字节）
// ---------------------------------------------------------------------------

fn write_varint(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let mut b = (v & 0x7F) as u8;
        v >>= 7;
        if v != 0 {
            b |= 0x80;
        }
        out.push(b);
        if v == 0 {
            break;
        }
    }
}

fn read_varint(input: &[u8], pos: &mut usize) -> Result<u64> {
    let mut out = 0u64;
    let mut shift = 0u32;
    loop {
        anyhow::ensure!(*pos < input.len(), "varint 意外截断");
        let b = input[*pos];
        *pos += 1;
        out |= ((b & 0x7F) as u64) << shift;
        if (b & 0x80) == 0 {
            return Ok(out);
        }
        shift += 7;
        anyhow::ensure!(shift < 64, "varint 溢出");
    }
}

fn encode_blame_varint(records: &[BlameRecord]) -> Vec<u8> {
    let mut out = Vec::with_capacity(records.len() * 6 + 4);
    write_varint(&mut out, records.len() as u64);
    let mut prev_sheet = 0u16;
    let mut prev_row = 0u32;
    let mut prev_col = 0u32;
    for r in records {
        let ds = r.sheet_idx.wrapping_sub(prev_sheet) as u64;
        let dr = if r.sheet_idx == prev_sheet {
            r.row.wrapping_sub(prev_row) as u64
        } else {
            r.row as u64
        };
        let dc = if r.sheet_idx == prev_sheet && r.row == prev_row {
            r.col.wrapping_sub(prev_col) as u64
        } else {
            r.col as u64
        };
        write_varint(&mut out, ds);
        write_varint(&mut out, dr);
        write_varint(&mut out, dc);
        write_varint(&mut out, r.author_idx as u64);
        write_varint(&mut out, r.seq);
        write_varint(&mut out, r.ts_ms);
        prev_sheet = r.sheet_idx;
        prev_row = r.row;
        prev_col = r.col;
    }
    out
}

fn decode_blame_varint(input: &[u8]) -> Result<Vec<BlameRecord>> {
    if input.is_empty() {
        return Ok(Vec::new());
    }
    let mut pos = 0usize;
    let count = read_varint(input, &mut pos)? as usize;
    anyhow::ensure!(count <= MAX_BLAME_ENTRIES * 2, "Blame 条数超限");
    let mut out = Vec::with_capacity(count);
    let mut prev_sheet = 0u16;
    let mut prev_row = 0u32;
    let mut prev_col = 0u32;
    for _ in 0..count {
        let ds = read_varint(input, &mut pos)? as u16;
        let dr = read_varint(input, &mut pos)? as u32;
        let dc = read_varint(input, &mut pos)? as u32;
        let author_idx = read_varint(input, &mut pos)? as u16;
        let seq = read_varint(input, &mut pos)?;
        let ts_ms = read_varint(input, &mut pos)?;
        let sheet_idx = prev_sheet.wrapping_add(ds);
        let row = if sheet_idx == prev_sheet {
            prev_row.wrapping_add(dr)
        } else {
            dr
        };
        let col = if sheet_idx == prev_sheet && row == prev_row {
            prev_col.wrapping_add(dc)
        } else {
            dc
        };
        out.push(BlameRecord { sheet_idx, row, col, author_idx, seq, ts_ms });
        prev_sheet = sheet_idx;
        prev_row = row;
        prev_col = col;
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// 辅助函数：XML / Merkle / 编码 / 时间格式化
// ---------------------------------------------------------------------------

fn compute_merkle_root(hashes: &[&str]) -> String {
    if hashes.is_empty() {
        return GENESIS_HASH.to_string();
    }
    let mut level: Vec<[u8; 32]> = hashes
        .iter()
        .map(|h| {
            let mut sh = Sha256::new();
            sh.update(b"leaf:");
            sh.update(h.as_bytes());
            sh.finalize().into()
        })
        .collect();
    while level.len() > 1 {
        let mut next = Vec::with_capacity((level.len() + 1) / 2);
        for chunk in level.chunks(2) {
            let left = chunk[0];
            let right = if chunk.len() == 2 { chunk[1] } else { chunk[0] };
            let mut sh = Sha256::new();
            sh.update(b"node:");
            sh.update(left);
            sh.update(right);
            next.push(sh.finalize().into());
        }
        level = next;
    }
    hex_encode(&level[0])
}

fn write_str(h: &mut Sha256, s: &str) {
    h.update((s.len() as u32).to_le_bytes());
    h.update(s.as_bytes());
}

fn canonical_f64_bits(n: f64) -> u64 {
    if n == 0.0 {
        0.0f64.to_bits()
    } else if n.is_nan() {
        u64::MAX
    } else {
        n.to_bits()
    }
}

fn normalize_formula_for_audit(f: &str) -> String {
    let norm = normalize_text_for_audit(f);
    let t = norm.trim();
    if t.starts_with('=') {
        t.to_string()
    } else {
        format!("={t}")
    }
}

/// 复现旧版未开启 `serde_json/float_roundtrip` 时的近似浮点反序列化路径（`significand as f64 * / POW10[|exp|]`），
/// 仅用于识别已被旧版重开再保存写回磁盘的 ±1~2 ULP 漂移浮点数并做密码学精确还原。
fn legacy_serde_json_parse_f64(s: &str) -> Option<f64> {
    static POW10: std::sync::OnceLock<[f64; 309]> = std::sync::OnceLock::new();
    let pow10 = POW10.get_or_init(|| {
        let mut arr = [0.0f64; 309];
        for (i, slot) in arr.iter_mut().enumerate() {
            *slot = format!("1e{i}").parse::<f64>().unwrap_or(f64::INFINITY);
        }
        arr
    });

    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let mut i = 0usize;
    let positive = if bytes[i] == b'-' {
        i += 1;
        false
    } else {
        true
    };
    if i >= bytes.len() || !bytes[i].is_ascii_digit() {
        return None;
    }

    let mut significand: u64 = 0;
    let mut exponent: i32 = 0;
    let mut overflowed = false;

    while i < bytes.len() && bytes[i].is_ascii_digit() {
        let d = (bytes[i] - b'0') as u64;
        if !overflowed {
            if let Some(next) = significand.checked_mul(10).and_then(|v| v.checked_add(d)) {
                significand = next;
            } else {
                overflowed = true;
                exponent = exponent.saturating_add(1);
            }
        } else {
            exponent = exponent.saturating_add(1);
        }
        i += 1;
    }

    if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            let d = (bytes[i] - b'0') as u64;
            if !overflowed {
                if let Some(next) = significand.checked_mul(10).and_then(|v| v.checked_add(d)) {
                    significand = next;
                    exponent = exponent.saturating_sub(1);
                } else {
                    overflowed = true;
                }
            }
            i += 1;
        }
    }

    if i < bytes.len() && (bytes[i] == b'e' || bytes[i] == b'E') {
        i += 1;
        let exp_pos = if i < bytes.len() && bytes[i] == b'-' {
            i += 1;
            false
        } else {
            if i < bytes.len() && bytes[i] == b'+' {
                i += 1;
            }
            true
        };
        if i >= bytes.len() || !bytes[i].is_ascii_digit() {
            return None;
        }
        let mut parsed_exp: i32 = 0;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            let d = (bytes[i] - b'0') as i32;
            parsed_exp = parsed_exp.saturating_mul(10).saturating_add(d);
            i += 1;
        }
        exponent = if exp_pos {
            exponent.saturating_add(parsed_exp)
        } else {
            exponent.saturating_sub(parsed_exp)
        };
    }

    if i != bytes.len() {
        return None;
    }

    let mut f = significand as f64;
    loop {
        if let Some(&pow) = pow10.get(exponent.unsigned_abs() as usize) {
            if exponent >= 0 {
                f *= pow;
                if f.is_infinite() {
                    return None;
                }
            } else {
                f /= pow;
            }
            break;
        }
        if f == 0.0 {
            break;
        }
        if exponent >= 0 {
            return None;
        }
        f /= 1e308;
        exponent += 308;
    }
    Some(if positive { f } else { -f })
}

fn legacy_serde_json_roundtrip_f64(v: f64) -> Option<f64> {
    if !v.is_finite() {
        return None;
    }
    let s = serde_json::to_string(&v).ok()?;
    legacy_serde_json_parse_f64(&s)
}

fn step_f64_ulp(v: f64, delta: i64) -> Option<f64> {
    if !v.is_finite() || v == 0.0 {
        return None;
    }
    if v < 0.0 {
        return step_f64_ulp(-v, -delta).map(|x| -x);
    }
    let next_bits = v.to_bits().checked_add_signed(delta)?;
    let out = f64::from_bits(next_bits);
    (out.is_finite() && out > 0.0).then_some(out)
}

fn legacy_float_drift_preimages(stored: f64) -> Vec<f64> {
    let mut out = Vec::new();
    let stored_bits = canonical_f64_bits(stored);
    // 优先尝试 ±1 ULP（单次旧版重开再保存最常见），再尝试 ±2 ULP（连续两次旧版保存或大指数）
    for delta in [-1i64, 1, -2, 2] {
        let Some(cand) = step_f64_ulp(stored, delta) else {
            continue;
        };
        let Some(step1) = legacy_serde_json_roundtrip_f64(cand) else {
            continue;
        };
        let reaches = canonical_f64_bits(step1) == stored_bits
            || (delta.abs() == 2
                && legacy_serde_json_roundtrip_f64(step1)
                    .is_some_and(|step2| canonical_f64_bits(step2) == stored_bits));
        if reaches {
            out.push(cand);
        }
    }
    out
}

fn is_high_precision_float(v: f64) -> bool {
    let Ok(s) = serde_json::to_string(&v) else {
        return false;
    };
    let digits = s.bytes().filter(|b| b.is_ascii_digit()).count();
    digits >= 14 || s.contains('e') || s.contains('E')
}

/// 严格密码学验证下的旧版浮点 ±1~2 ULP 漂移自愈：
/// 仅当还原后的完整 `AuditCommit` 同时满足
/// 1) 256-bit SHA-256 `compute_hash` 与 `commit.commit_hash` 逐字节相等，且
/// 2) 原作者公钥对 `commit.sig_hex` 的 ECDSA P-256 验签通过
/// 时才写回原始精确位模式；任何人为篡改均绝对无法通过。
fn repair_legacy_float_drift_commit(
    doc_id: &str,
    authors: &[AuditAuthor],
    commit: &mut AuditCommit,
) -> bool {
    if commit.cells.is_empty() || commit.commit_hash.len() != 64 {
        return false;
    }
    let cur_digest = commit.compute_hash(doc_id);
    if hex_encode(&cur_digest) == commit.commit_hash {
        return false;
    }
    let Some(author) = authors.get(commit.committer_idx as usize) else {
        return false;
    };
    if author.pubkey_hex.is_empty() {
        return false;
    }

    struct DriftSlot {
        cell_idx: usize,
        is_after: bool,
        stored: f64,
        preimages: Vec<f64>,
    }

    let mut high_slots = Vec::new();
    let mut low_slots = Vec::new();
    for (cell_idx, ch) in commit.cells.iter().enumerate() {
        for (is_after, snap) in [(false, &ch.before), (true, &ch.after)] {
            if let AuditSnap::Num(y) = *snap {
                if !y.is_finite() || y == 0.0 {
                    continue;
                }
                let preimages = legacy_float_drift_preimages(y);
                if preimages.is_empty() {
                    continue;
                }
                let slot = DriftSlot {
                    cell_idx,
                    is_after,
                    stored: y,
                    preimages,
                };
                if is_high_precision_float(y) {
                    high_slots.push(slot);
                } else {
                    low_slots.push(slot);
                }
            }
        }
    }
    if high_slots.is_empty() && low_slots.is_empty() {
        return false;
    }

    let set_slot = |cells: &mut [AuditCellChange], slot: &DriftSlot, val: f64| {
        if slot.is_after {
            cells[slot.cell_idx].after = AuditSnap::Num(val);
        } else {
            cells[slot.cell_idx].before = AuditSnap::Num(val);
        }
    };
    let matches_signed = |c: &AuditCommit| -> bool {
        let digest = c.compute_hash(doc_id);
        hex_encode(&digest) == c.commit_hash
            && verify_digest_hex(&author.pubkey_hex, &digest, &c.sig_hex)
    };

    let mut cand = commit.clone();
    let mut budget: usize = 8192;

    // 阶段 0：若全部高精度槽位同时发生了 1 步漂移（例如批量粘贴的一批高精小数），一次尝试直达
    if high_slots.len() > 1 {
        for slot in &high_slots {
            set_slot(&mut cand.cells, slot, slot.preimages[0]);
        }
        budget = budget.saturating_sub(1);
        if matches_signed(&cand) {
            commit.cells = cand.cells;
            return true;
        }
        for slot in &high_slots {
            set_slot(&mut cand.cells, slot, slot.stored);
        }
    }

    // 阶段 1：任意单个数值槽位漂移（覆盖全部高精与普通数值）
    for slot in high_slots.iter().chain(low_slots.iter()) {
        for &p in &slot.preimages {
            if budget == 0 {
                return false;
            }
            set_slot(&mut cand.cells, slot, p);
            budget -= 1;
            if matches_signed(&cand) {
                commit.cells = cand.cells;
                return true;
            }
        }
        set_slot(&mut cand.cells, slot, slot.stored);
    }

    // 阶段 2：在高精度槽位中做有界多槽组合搜索（2..=8 个同时漂移的高精浮点，总哈希预算封顶）
    fn dfs_combos(
        start: usize,
        remaining_k: usize,
        slots: &[DriftSlot],
        cand: &mut AuditCommit,
        budget: &mut usize,
        set_slot: &dyn Fn(&mut [AuditCellChange], &DriftSlot, f64),
        matches_signed: &dyn Fn(&AuditCommit) -> bool,
    ) -> bool {
        if remaining_k == 0 {
            if *budget == 0 {
                return false;
            }
            *budget -= 1;
            return matches_signed(cand);
        }
        if start + remaining_k > slots.len() || *budget == 0 {
            return false;
        }
        for i in start..=(slots.len() - remaining_k) {
            let slot = &slots[i];
            for &p in &slot.preimages {
                if *budget == 0 {
                    break;
                }
                set_slot(&mut cand.cells, slot, p);
                if dfs_combos(i + 1, remaining_k - 1, slots, cand, budget, set_slot, matches_signed) {
                    return true;
                }
            }
            set_slot(&mut cand.cells, slot, slot.stored);
        }
        false
    }

    let max_k = high_slots.len().min(8);
    for k in 2..=max_k {
        if budget == 0 {
            break;
        }
        if dfs_combos(0, k, &high_slots, &mut cand, &mut budget, &set_slot, &matches_signed) {
            commit.cells = cand.cells;
            return true;
        }
    }

    false
}

fn normalize_text_for_audit(s: &str) -> String {
    if s.contains('\r') {
        s.replace("\r\n", "\n").replace('\r', "\n")
    } else {
        s.to_string()
    }
}

fn truncate_snap_text(s: &str) -> String {
    if s.len() <= MAX_SNAP_TEXT_LEN {
        return s.to_string();
    }
    let mut end = MAX_SNAP_TEXT_LEN;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    let d = Sha256::digest(s.as_bytes());
    format!("{}…[len={},sha256={}]", &s[..end], s.len(), hex_encode(&d))
}

/// 界面展示用摘要：对完整 256-bit `sha256=` 后缀折叠为 8 位短摘要，底层 `AuditSnap` 仍保持完整抗碰撞身份。
fn format_snap_text_summary(s: &str) -> String {
    if let Some(idx) = s.rfind(",sha256=") {
        let rest = &s[idx + ",sha256=".len()..];
        if rest.len() == 65 && rest.ends_with(']') && rest[..64].bytes().all(|b| b.is_ascii_hexdigit()) {
            return format!("{},sha={}]", &s[..idx], &rest[..8]);
        }
    }
    s.to_string()
}

pub fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

fn hex_decode_n<const N: usize>(hex: &str) -> Option<[u8; N]> {
    let bytes = hex.as_bytes();
    if bytes.len() != N * 2 {
        return None;
    }
    let mut out = [0u8; N];
    let nibble = |b: u8| -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    };
    for i in 0..N {
        let hi = nibble(bytes[i * 2])?;
        let lo = nibble(bytes[i * 2 + 1])?;
        out[i] = (hi << 4) | lo;
    }
    Some(out)
}

fn hex_decode_64(hex: &str) -> Option<[u8; 64]> {
    hex_decode_n::<64>(hex)
}

fn hex_decode_32(hex: &str) -> Option<[u8; 32]> {
    hex_decode_n::<32>(hex)
}

fn doc_id_to_guid(doc_id: &str) -> String {
    let hex: String = doc_id
        .chars()
        .filter(|c| c.is_ascii_hexdigit())
        .take(32)
        .collect::<String>()
        .to_ascii_uppercase();
    let padded = format!("{hex:0<32}");
    format!(
        "{{{}-{}-{}-{}-{}}}",
        &padded[0..8],
        &padded[8..12],
        &padded[12..16],
        &padded[16..20],
        &padded[20..32]
    )
}

fn extract_payload_from_audit_xml(xml: &str) -> Result<String> {
    let start_tag = "<payload>";
    let end_tag = "</payload>";
    let s = xml
        .find(start_tag)
        .context("审计 XML 缺少 <payload> 节点")?
        + start_tag.len();
    let e = xml[s..]
        .find(end_tag)
        .context("审计 XML 缺少 </payload> 闭合标签")?;
    Ok(xml[s..s + e].to_string())
}

fn find_existing_audit_customxml_parts(path: &Path) -> Vec<String> {
    let mut found = Vec::new();
    for name in crate::fixups::entries_of(path) {
        let lower = name.to_ascii_lowercase();
        if !lower.starts_with("customxml/")
            || !lower.ends_with(".xml")
            || lower.contains("_rels/")
            || lower.contains("props")
        {
            continue;
        }
        if let Some(bytes) = crate::fixups::read_part(path, &name) {
            if let Ok(xml) = String::from_utf8(bytes) {
                if xml.contains(AUDIT_XML_NS) && xml.contains("cellanAudit") {
                    found.push(name);
                }
            }
        }
    }
    found
}

fn customxml_rels_path(part: &str) -> Option<String> {
    let file = part.strip_prefix("customXml/").or_else(|| part.strip_prefix("customxml/"))?;
    Some(format!("customXml/_rels/{file}.rels"))
}

fn resolve_customxml_target(target: &str) -> String {
    let t = target.trim_start_matches('/');
    if t.starts_with("customXml/") || t.starts_with("customxml/") {
        t.to_string()
    } else {
        format!("customXml/{}", t.trim_start_matches("./"))
    }
}

fn extract_rel_targets(rels_xml: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut reader = quick_xml::Reader::from_str(rels_xml);
    loop {
        match reader.read_event() {
            Ok(quick_xml::events::Event::Empty(e)) | Ok(quick_xml::events::Event::Start(e))
                if e.local_name().as_ref() == "Relationship" =>
            {
                for a in e.attributes().flatten() {
                    if a.key.as_ref() == "Target" {
                        out.push(a.value.to_string());
                    }
                }
            }
            Ok(quick_xml::events::Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    out
}

fn remove_workbook_rel_by_target_xml(xml: &str, part_name: &str) -> Option<String> {
    let want_rel = format!("../{part_name}");
    let want_abs = format!("/{part_name}");
    let mut out = String::with_capacity(xml.len());
    let mut rest = xml;
    let mut changed = false;
    while let Some(pos) = crate::patch::find_exact_open_tag(rest, "<Relationship") {
        out.push_str(&rest[..pos]);
        let end = crate::patch::xml_element_end(rest, pos, "</Relationship>")
            .unwrap_or(rest.len());
        let tag = &rest[pos..end];
        if tag.contains(&format!("Target=\"{want_rel}\""))
            || tag.contains(&format!("Target=\"{want_abs}\""))
            || tag.contains(&format!("Target=\"{part_name}\""))
        {
            changed = true;
        } else {
            out.push_str(tag);
        }
        rest = &rest[end..];
    }
    out.push_str(rest);
    changed.then_some(out)
}

fn remove_workbook_rel_by_target(path: &Path, part_name: &str) -> Result<()> {
    let Some(bytes) = crate::fixups::read_part(path, "xl/_rels/workbook.xml.rels") else {
        return Ok(());
    };
    let Ok(xml) = String::from_utf8(bytes) else {
        return Ok(());
    };
    if let Some(updated) = remove_workbook_rel_by_target_xml(&xml, part_name) {
        crate::patch::append_entry(path, "xl/_rels/workbook.xml.rels", updated.as_bytes())?;
    }
    Ok(())
}

fn add_workbook_customxml_rel_xml(xml: &str, target: &str) -> Option<String> {
    if xml.contains(&format!("Target=\"{target}\"")) {
        return None;
    }
    let max_id = xml
        .match_indices("Id=\"rId")
        .filter_map(|(i, _)| {
            xml[i + 7..]
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect::<String>()
                .parse::<u32>()
                .ok()
        })
        .max()
        .unwrap_or(0);
    let rel = format!(
        "<Relationship Id=\"rId{}\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/customXml\" Target=\"{target}\"/>",
        max_id + 1
    );
    let pos = xml.rfind("</Relationships>")?;
    let mut updated = String::with_capacity(xml.len() + rel.len());
    updated.push_str(&xml[..pos]);
    updated.push_str(&rel);
    updated.push_str(&xml[pos..]);
    Some(updated)
}

fn add_workbook_customxml_rel(path: &Path, target: &str) -> Result<()> {
    let Some(bytes) = crate::fixups::read_part(path, "xl/_rels/workbook.xml.rels") else {
        return Ok(());
    };
    let Ok(xml) = String::from_utf8(bytes) else {
        return Ok(());
    };
    if let Some(updated) = add_workbook_customxml_rel_xml(&xml, target) {
        crate::patch::append_entry(path, "xl/_rels/workbook.xml.rels", updated.as_bytes())?;
    }
    Ok(())
}

fn remove_content_type_override_xml(xml: &str, part_name_with_slash: &str) -> Option<String> {
    let pat = format!("PartName=\"{part_name_with_slash}\"");
    if !xml.contains(&pat) {
        return None;
    }
    let mut out = String::with_capacity(xml.len());
    let mut rest = xml;
    while let Some(pos) = crate::patch::find_exact_open_tag(rest, "<Override") {
        out.push_str(&rest[..pos]);
        let end = crate::patch::xml_element_end(rest, pos, "</Override>")
            .unwrap_or(rest.len());
        let tag = &rest[pos..end];
        if !tag.contains(&pat) {
            out.push_str(tag);
        }
        rest = &rest[end..];
    }
    out.push_str(rest);
    Some(out)
}

fn remove_content_type_override(path: &Path, part_name_with_slash: &str) -> Result<()> {
    let Some(bytes) = crate::fixups::read_part(path, "[Content_Types].xml") else {
        return Ok(());
    };
    let Ok(xml) = String::from_utf8(bytes) else {
        return Ok(());
    };
    if let Some(updated) = remove_content_type_override_xml(&xml, part_name_with_slash) {
        crate::patch::append_entry(path, "[Content_Types].xml", updated.as_bytes())?;
    }
    Ok(())
}

fn ensure_content_type_override_xml(
    xml: &str,
    part_name_with_slash: &str,
    content_type: &str,
) -> Option<String> {
    if xml.contains(&format!("PartName=\"{part_name_with_slash}\"")) {
        return None;
    }
    let pos = xml.rfind("</Types>")?;
    let tag = format!(
        "<Override PartName=\"{part_name_with_slash}\" ContentType=\"{content_type}\"/>"
    );
    let mut updated = String::with_capacity(xml.len() + tag.len());
    updated.push_str(&xml[..pos]);
    updated.push_str(&tag);
    updated.push_str(&xml[pos..]);
    Some(updated)
}

fn ensure_content_type_override(
    path: &Path,
    part_name_with_slash: &str,
    content_type: &str,
) -> Result<()> {
    let Some(bytes) = crate::fixups::read_part(path, "[Content_Types].xml") else {
        return Ok(());
    };
    let Ok(xml) = String::from_utf8(bytes) else {
        return Ok(());
    };
    if let Some(updated) =
        ensure_content_type_override_xml(&xml, part_name_with_slash, content_type)
    {
        crate::patch::append_entry(path, "[Content_Types].xml", updated.as_bytes())?;
    }
    Ok(())
}

fn ensure_root_custom_props_rel_xml(rels: &str) -> Option<String> {
    if rels.contains("custom-properties") {
        return None;
    }
    let max_id = rels
        .match_indices("Id=\"rId")
        .filter_map(|(i, _)| {
            rels[i + 7..]
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect::<String>()
                .parse::<u32>()
                .ok()
        })
        .max()
        .unwrap_or(0);
    let rel = format!(
        "<Relationship Id=\"rId{}\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/custom-properties\" Target=\"docProps/custom.xml\"/>",
        max_id + 1
    );
    let pos = rels.rfind("</Relationships>")?;
    Some(format!("{}{}{}", &rels[..pos], rel, &rels[pos..]))
}

fn remove_root_custom_props_rel_xml(rels: &str) -> Option<String> {
    if !rels.contains("docProps/custom.xml") {
        return None;
    }
    let mut out = String::with_capacity(rels.len());
    let mut r = rels;
    while let Some(pos) = crate::patch::find_exact_open_tag(r, "<Relationship") {
        out.push_str(&r[..pos]);
        let end = crate::patch::xml_element_end(r, pos, "</Relationship>").unwrap_or(r.len());
        let tag = &r[pos..end];
        if !tag.contains("docProps/custom.xml") {
            out.push_str(tag);
        }
        r = &r[end..];
    }
    out.push_str(r);
    Some(out)
}

enum CustomPropUpdate {
    Unchanged,
    CreateNew(String),
    Write(String),
    RemovePart,
}

fn upsert_custom_prop_xml(
    existing_xml: Option<&str>,
    prop_name: &str,
    value: Option<&str>,
) -> CustomPropUpdate {
    const CP_NS: &str = "http://schemas.openxmlformats.org/officeDocument/2006/custom-properties";
    const VT_NS: &str = "http://schemas.openxmlformats.org/officeDocument/2006/docPropsVTypes";

    let Some(existing_xml) = existing_xml else {
        let Some(val) = value else {
            return CustomPropUpdate::Unchanged;
        };
        let xml = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\r\n\
             <Properties xmlns=\"{CP_NS}\" xmlns:vt=\"{VT_NS}\">\
             <property fmtid=\"{{D5CDD505-2E9C-101B-9397-08002B2CF9AE}}\" pid=\"2\" name=\"{}\">\
             <vt:lpwstr>{}</vt:lpwstr></property></Properties>",
            crate::model::xml_escape(prop_name),
            crate::model::xml_escape(val)
        );
        return CustomPropUpdate::CreateNew(xml);
    };

    // 剥掉已有的同名属性片段并计算最大 pid
    let mut max_pid = 1u32;
    let mut kept_xml = String::with_capacity(existing_xml.len());
    let mut rest = existing_xml;
    let mut removed_any = false;
    let mut remaining_props = 0usize;
    while let Some(pos) = rest.find("<property").or_else(|| rest.find("<cp:property")) {
        kept_xml.push_str(&rest[..pos]);
        let is_cp = rest[pos..].starts_with("<cp:property");
        let close_tag = if is_cp { "</cp:property>" } else { "</property>" };
        let end = if let Some(cpos) = rest[pos..].find(close_tag) {
            pos + cpos + close_tag.len()
        } else if let Some(epos) = rest[pos..].find("/>") {
            pos + epos + 2
        } else {
            rest.len()
        };
        let frag = &rest[pos..end];
        if let Some(pidx) = frag.find("pid=\"") {
            if let Ok(p) = frag[pidx + 5..]
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect::<String>()
                .parse::<u32>()
            {
                max_pid = max_pid.max(p);
            }
        }
        if frag.contains(&format!("name=\"{prop_name}\""))
            || frag.contains(&format!("name='{prop_name}'"))
        {
            removed_any = true;
        } else {
            remaining_props += 1;
            kept_xml.push_str(frag);
        }
        rest = &rest[end..];
    }
    kept_xml.push_str(rest);

    match value {
        None => {
            if !removed_any {
                return CustomPropUpdate::Unchanged;
            }
            if remaining_props == 0 {
                CustomPropUpdate::RemovePart
            } else {
                CustomPropUpdate::Write(kept_xml)
            }
        }
        Some(val) => {
            let pid = max_pid + 1;
            let prop_prefix = if kept_xml.contains("<cp:Properties") {
                "cp:"
            } else {
                ""
            };
            let prop_frag = format!(
                "<{prop_prefix}property fmtid=\"{{D5CDD505-2E9C-101B-9397-08002B2CF9AE}}\" pid=\"{pid}\" name=\"{}\"><vt:lpwstr>{}</vt:lpwstr></{prop_prefix}property>",
                crate::model::xml_escape(prop_name),
                crate::model::xml_escape(val)
            );
            let close_pos = kept_xml
                .rfind("</cp:Properties>")
                .or_else(|| kept_xml.rfind("</Properties>"));
            if let Some(pos) = close_pos {
                // 确保根元素声明了 xmlns:vt
                if !kept_xml[..pos].contains("xmlns:vt=") {
                    if let Some(root_end) = kept_xml
                        .find("Properties")
                        .and_then(|i| kept_xml[i..].find('>').map(|j| i + j))
                    {
                        kept_xml.insert_str(root_end, &format!(" xmlns:vt=\"{VT_NS}\""));
                    }
                }
                let pos = kept_xml
                    .rfind("</cp:Properties>")
                    .or_else(|| kept_xml.rfind("</Properties>"))
                    .unwrap_or(kept_xml.len());
                kept_xml.insert_str(pos, &prop_frag);
                CustomPropUpdate::Write(kept_xml)
            } else {
                CustomPropUpdate::Unchanged
            }
        }
    }
}

fn extract_custom_prop(xml: &str, want_name: &str) -> Option<String> {
    let mut reader = quick_xml::Reader::from_str(xml);
    let mut in_target = false;
    let mut in_val = false;
    let mut text = String::new();
    loop {
        match reader.read_event() {
            Ok(quick_xml::events::Event::Start(e)) => {
                let local = e.local_name();
                if local.as_ref() == "property" {
                    let mut matched = false;
                    for a in e.attributes().flatten() {
                        if a.key.local_name().as_ref() == "name" && a.value.as_ref() == want_name {
                            matched = true;
                        }
                    }
                    in_target = matched;
                } else if in_target && local.as_ref() == "lpwstr" {
                    in_val = true;
                }
            }
            Ok(quick_xml::events::Event::Text(t)) if in_val => {
                text.push_str(t.as_ref());
            }
            Ok(quick_xml::events::Event::End(e)) => {
                let local = e.local_name();
                if local.as_ref() == "lpwstr" && in_val {
                    return Some(crate::model::xml_unescape(&text));
                }
                if local.as_ref() == "property" && in_target {
                    in_target = false;
                    in_val = false;
                }
            }
            Ok(quick_xml::events::Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    None
}

/// 在 `docProps/custom.xml` 中写入或删除 `_sc_audit_meta`，原样保留第三方属性及 `_sc_src_*` 数据源属性。
fn upsert_custom_prop(path: &Path, prop_name: &str, value: Option<&str>) -> Result<()> {
    const PART: &str = "docProps/custom.xml";
    let existing = crate::fixups::read_part(path, PART).and_then(|b| String::from_utf8(b).ok());
    match upsert_custom_prop_xml(existing.as_deref(), prop_name, value) {
        CustomPropUpdate::Unchanged => {}
        CustomPropUpdate::CreateNew(xml) => {
            crate::patch::append_entry(path, PART, xml.as_bytes())?;
            if let Some(rels) = crate::fixups::read_part(path, "_rels/.rels")
                .and_then(|b| String::from_utf8(b).ok())
                && let Some(updated) = ensure_root_custom_props_rel_xml(&rels)
            {
                crate::patch::append_entry(path, "_rels/.rels", updated.as_bytes())?;
            }
            ensure_content_type_override(
                path,
                "/docProps/custom.xml",
                "application/vnd.openxmlformats-officedocument.custom-properties+xml",
            )?;
        }
        CustomPropUpdate::Write(xml) => {
            crate::patch::append_entry(path, PART, xml.as_bytes())?;
        }
        CustomPropUpdate::RemovePart => {
            let _ = crate::patch::remove_entry(path, PART);
            remove_content_type_override(path, "/docProps/custom.xml")?;
            if let Some(rels) = crate::fixups::read_part(path, "_rels/.rels")
                .and_then(|b| String::from_utf8(b).ok())
                && let Some(updated) = remove_root_custom_props_rel_xml(&rels)
            {
                crate::patch::append_entry(path, "_rels/.rels", updated.as_bytes())?;
            }
        }
    }
    Ok(())
}

/// 格式化 Unix 毫秒时间为 `YYYY-MM-DD HH:MM:SS`（UTC+8 本地办公友好或 UTC）
pub fn format_utc_ms(ts_ms: u64) -> String {
    format_time_with_offset(ts_ms, 0)
}

pub fn format_local_ms(ts_ms: u64) -> String {
    // Windows 办公环境默认东八区；简洁无外部时区库依赖
    format_time_with_offset(ts_ms, 8 * 3600)
}

fn format_time_with_offset(ts_ms: u64, offset_secs: i64) -> String {
    let secs = (ts_ms / 1000) as i64 + offset_secs;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400) as u64;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

// ---------------------------------------------------------------------------
// 单元测试（覆盖 CNG 签名、DPAPI、净差抵消、哈希链篡改、Excel 改数、滚动归档、冷归档验真、干净导出）
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Cell, Value, Workbook};

    fn test_author(name: &str, kp: &AuditKeyPair) -> AuditAuthor {
        AuditAuthor {
            display_name: name.into(),
            os_user: name.into(),
            machine: "TEST-PC".into(),
            pubkey_hex: kp.pubkey_hex.clone(),
        }
    }

    #[test]
    fn cng_keypair_sign_verify_and_dpapi_roundtrip() {
        let kp = generate_keypair().expect("生成 CNG ECDSA P-256 密钥对");
        assert_eq!(kp.pubkey_hex.len(), 128);
        let msg = Sha256::digest(b"hello cellan audit");
        let digest: [u8; 32] = msg.into();
        let sig = kp.sign_digest(&digest).expect("签名");
        assert_eq!(sig.len(), 128);
        assert!(verify_digest_hex(&kp.pubkey_hex, &digest, &sig));

        // 篡改 1 字节摘要必须验签失败
        let mut bad_digest = digest;
        bad_digest[0] ^= 0x01;
        assert!(!verify_digest_hex(&kp.pubkey_hex, &bad_digest, &sig));

        // DPAPI 加密与解密私钥块
        let enc = dpapi_protect(&kp.priv_blob, b"cellan-test-entropy").expect("DPAPI 加密");
        let dec = dpapi_unprotect(&enc, b"cellan-test-entropy").expect("DPAPI 解密");
        assert_eq!(dec.as_slice(), &kp.priv_blob);
        let restored = AuditKeyPair::from_priv_blob(dec.try_into().unwrap()).expect("恢复密钥");
        assert_eq!(restored.pubkey_hex, kp.pubkey_hex);
    }

    #[test]
    fn net_diff_cancels_reverted_edits_and_attributes_multi_authors() {
        let kp_a = generate_keypair().unwrap();
        let kp_b = generate_keypair().unwrap();
        let alice = test_author("张三", &kp_a);
        let bob = test_author("李四", &kp_b);

        let mut base = Workbook::new_blank();
        base.sheets[0].set(0, 0, Cell { value: Value::Number(100.0), formula: None });
        base.sheets[0].set(0, 1, Cell { value: Value::Text("初始".into()), formula: None });

        let mut cur = base.clone();
        // A1 改成 200 再改回 100 -> 净差抵消
        cur.sheets[0].set(0, 0, Cell { value: Value::Number(200.0), formula: None });
        cur.sheets[0].set(0, 0, Cell { value: Value::Number(100.0), formula: None });
        // B1 由李四修改
        cur.sheets[0].set(0, 1, Cell { value: Value::Text("已审核".into()), formula: None });
        // C1 由张三新增公式
        cur.sheets[0].set(0, 2, Cell { value: Value::Number(200.0), formula: Some("=A1*2".into()) });

        let mut attrs = HashMap::new();
        attrs.insert((cur.sheets[0].identity, 0, 1), bob.clone());
        attrs.insert((cur.sheets[0].identity, 0, 2), alice.clone());

        let diff = compute_net_diff(&base, &cur, &alice, &attrs, &[]);
        assert_eq!(diff.cells.len(), 2, "A1 改回原值必须被净差抵消");
        assert_eq!(diff.cells[0].2, 1);
        assert_eq!(diff.cells[0].5.display_name, "李四");
        assert_eq!(diff.cells[1].2, 2);
        assert_eq!(diff.cells[1].5.display_name, "张三");
        assert_eq!(diff.cells[1].4, AuditSnap::Formula("=A1*2".into()));
    }

    #[test]
    fn hash_chain_tamper_and_external_edit_detection() {
        let kp = generate_keypair().unwrap();
        let alice = test_author("张三", &kp);

        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(100.0), formula: None });
        let mut log = AuditLog::enable(&wb, alice.clone(), &kp, 1_700_000_000_000).unwrap();

        let base = wb.clone();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(250.0), formula: None });
        let diff = compute_net_diff(&base, &wb, &alice, &HashMap::new(), &[]);
        log.append_commit(&wb, alice.clone(), &kp, "保存修改", &diff, &[], None, 1_700_000_060_000)
            .unwrap();

        // 正常校验应为 Verified
        let ok = log.verify_against_workbook(&wb);
        assert_eq!(ok.severity, AuditSeverity::Verified, "{:?}", ok.issues);

        // 1. 普通审计模式下，模拟 Excel/WPS 外部改数 -> 温和记录为 Warning(ExternalModification)，不弹顶栏红警
        let mut ext_wb = wb.clone();
        ext_wb.sheets[0].set(0, 0, Cell { value: Value::Number(999.0), formula: None });
        let ext_v = log.verify_against_workbook(&ext_wb);
        assert_eq!(ext_v.severity, AuditSeverity::Warning);
        assert!(!ext_v.strict_tamper_alert);
        assert!(!ext_v.should_show_top_banner());
        assert!(ext_v.is_external_or_info_only());
        assert!(ext_v.issues.iter().any(|i| i.kind == AuditIssueKind::ExternalModification));

        // 1b. 严格防篡改模式下，外部改数必须升格为 Tampered 且触发顶部红警，且篡改 strict_alert 字段必破链/验签失败
        let mut strict_log =
            AuditLog::enable_with_policy(&wb, alice.clone(), &kp, 1_700_000_000_000, true).unwrap();
        let strict_ext_v = strict_log.verify_against_workbook(&ext_wb);
        assert_eq!(strict_ext_v.severity, AuditSeverity::Tampered);
        assert!(strict_ext_v.strict_tamper_alert);
        assert!(strict_ext_v.should_show_top_banner());
        assert!(strict_ext_v.issues.iter().any(|i| i.kind == AuditIssueKind::ExternalModification));
        // 仅改 header 标志位无法降级（commit.strict_alert 仍为 true）
        strict_log.strict_tamper_alert = false;
        assert!(strict_log.is_strict_tamper_alert());
        // 企图连 commit.strict_alert 一并抹除 -> 必须触发 BrokenHashChain / InvalidCommitSignature 红警
        Arc::make_mut(&mut strict_log.commits[0]).strict_alert = false;
        let downgrade_v = strict_log.verify_against_workbook(&wb);
        assert_eq!(downgrade_v.severity, AuditSeverity::Tampered);
        assert!(downgrade_v.issues.iter().any(|i| i.kind == AuditIssueKind::BrokenHashChain));

        // 2. 模拟人为修改内嵌日志里的金额 -> 即使普通模式也必须报 BrokenHashChain 红警
        let mut tampered_log = log.clone();
        Arc::make_mut(&mut tampered_log.commits[1]).cells[0].after = AuditSnap::Num(100.0);
        let tam_v = tampered_log.verify_against_workbook(&wb);
        assert_eq!(tam_v.severity, AuditSeverity::Tampered);
        assert!(tam_v.should_show_top_banner());
        assert!(tam_v.issues.iter().any(|i| i.kind == AuditIssueKind::BrokenHashChain));

        // 3. 模拟修改日志并重算 commit_hash 但伪造签名 -> 必须报 InvalidCommitSignature 红警
        let mut forged = tampered_log.clone();
        let new_h = forged.commits[1].compute_hash(&forged.doc_id);
        Arc::make_mut(&mut forged.commits[1]).commit_hash = hex_encode(&new_h);
        let forge_v = forged.verify_against_workbook(&wb);
        assert_eq!(forge_v.severity, AuditSeverity::Tampered);
        assert!(forge_v.should_show_top_banner());
        assert!(forge_v.issues.iter().any(|i| i.kind == AuditIssueKind::InvalidCommitSignature));
    }

    #[test]
    fn bounded_rollup_compaction_and_cold_archive_verification_and_blame() {
        let kp = generate_keypair().unwrap();
        let alice = test_author("张三", &kp);

        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(1.0), formula: None });
        let mut log = AuditLog::enable(&wb, alice.clone(), &kp, 1_700_000_000_000).unwrap();
        // 调低上限强制触发滚动折叠
        log.max_detailed_commits = 5;
        log.max_embedded_bytes = 2500;

        for step in 1..=12u32 {
            let base = wb.clone();
            wb.sheets[0].set(step, 0, Cell { value: Value::Number(step as f64 * 10.0), formula: None });
            let diff = compute_net_diff(&base, &wb, &alice, &HashMap::new(), &[]);
            log.append_commit(
                &wb,
                alice.clone(),
                &kp,
                "保存修改",
                &diff,
                &[],
                None,
                1_700_000_000_000 + step as u64 * 60_000,
            )
            .unwrap();
        }

        // 压缩后仍在硬上限内、链条完整且产生 Rollup 与可验证冷归档
        assert!(!log.rollups.is_empty(), "应触发滚动折叠");
        assert!(log.commits.len() <= 5, "详细提交条数应受上限约束: {}", log.commits.len());
        let v = log.verify_against_workbook(&wb);
        assert_eq!(v.severity, AuditSeverity::Verified, "{:?}", v.issues);
        assert!(v.embedded_bytes <= 2500, "压缩体积应受硬上限控制: {}", v.embedded_bytes);

        // 冷归档包验真必须通过，篡改 1 格必须失败
        let archive = log.last_compacted.clone().expect("折叠时应产出冷归档包");
        let av = log.verify_cold_archive(&archive);
        assert!(av.valid, "{}", av.summary);

        let mut bad_archive = (*archive).clone();
        Arc::make_mut(&mut bad_archive.commits[0]).action = "伪造动作".into();
        assert!(!log.verify_cold_archive(&bad_archive).valid);

        // 即使第 1 行早已被折叠进 Rollup，单元格 Blame 依然能精准查出修改人与序号！
        let blame = log.lookup_blame("Sheet1", 1, 0).expect("Blame 应保留早期的最后修改人");
        assert_eq!(blame.author.display_name, "张三");
        assert_eq!(blame.seq, 2);
    }

    #[test]
    fn compact_binary_roundtrip_preserves_all_fields_and_blame() {
        let kp = generate_keypair().unwrap();
        let alice = test_author("王会计", &kp);
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(5, 3, Cell { value: Value::Number(888.88), formula: None });
        let mut log = AuditLog::enable(&wb, alice.clone(), &kp, 1_700_000_000_000).unwrap();
        let base = wb.clone();
        wb.sheets[0].set(5, 3, Cell { value: Value::Number(999.99), formula: None });
        let diff = compute_net_diff(&base, &wb, &alice, &HashMap::new(), &[]);
        log.append_commit(&wb, alice, &kp, "保存修改", &diff, &[], None, 1_700_000_120_000)
            .unwrap();

        let bytes = log.encode_compact_bytes().unwrap();
        let decoded = AuditLog::decode_compact_bytes(&bytes).unwrap();
        assert_eq!(decoded.doc_id, log.doc_id);
        assert_eq!(decoded.commits, log.commits);
        assert_eq!(decoded.blame, log.blame);
        assert_eq!(decoded.verify_against_workbook(&wb).severity, AuditSeverity::Verified);
    }

    #[test]
    fn co_signer_peer_attestation_verifies_and_rejects_forgery() {
        let kp_host = generate_keypair().unwrap();
        let kp_guest = generate_keypair().unwrap();
        let host = test_author("宿主张三", &kp_host);
        let guest = test_author("访客李四", &kp_guest);

        let mut wb = Workbook::new_blank();
        let mut log = AuditLog::enable(&wb, host.clone(), &kp_host, 1_700_000_000_000).unwrap();

        let base = wb.clone();
        wb.sheets[0].set(2, 1, Cell { value: Value::Number(520.0), formula: None });
        let mut attrs = HashMap::new();
        attrs.insert((wb.sheets[0].identity, 2, 1), guest.clone());
        let diff = compute_net_diff(&base, &wb, &host, &attrs, &[]);

        let guest_cells = vec![(
            "Sheet1".to_string(),
            2,
            1,
            AuditSnap::Empty,
            AuditSnap::Num(520.0),
        )];
        let g_digest = author_contribution_digest(&log.doc_id, log.head_seq(), &guest_cells);
        let g_sig = kp_guest.sign_digest(&g_digest).unwrap();
        let co = vec![PeerAttestationInput {
            author: guest.clone(),
            changes_digest: hex_encode(&g_digest),
            sig_hex: g_sig,
            attested_by_peer: true,
        }];

        log.append_commit(&wb, host, &kp_host, "协作保存", &diff, &co, None, 1_700_000_060_000)
            .unwrap();
        let v = log.verify_against_workbook(&wb);
        assert_eq!(v.severity, AuditSeverity::Verified, "{:?}", v.issues);

        // 篡改访客联署签名 -> 必须检测失败
        let mut bad = log.clone();
        Arc::make_mut(&mut bad.commits[1]).co_signers[0].sig_hex = "00".repeat(64);
        let bad_h = bad.commits[1].compute_hash(&bad.doc_id);
        Arc::make_mut(&mut bad.commits[1]).commit_hash = hex_encode(&bad_h);
        Arc::make_mut(&mut bad.commits[1]).sig_hex = kp_host.sign_digest(&bad_h).unwrap();
        let bv = bad.verify_against_workbook(&wb);
        assert_eq!(bv.severity, AuditSeverity::Tampered);
        assert!(bv.issues.iter().any(|i| i.kind == AuditIssueKind::InvalidCoSignerSignature));
    }

    #[test]
    fn clock_rollback_triggers_warning() {
        let kp = generate_keypair().unwrap();
        let alice = test_author("张三", &kp);
        let mut wb = Workbook::new_blank();
        let mut log = AuditLog::enable(&wb, alice.clone(), &kp, 1_700_000_500_000).unwrap();
        let base = wb.clone();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(1.0), formula: None });
        let diff = compute_net_diff(&base, &wb, &alice, &HashMap::new(), &[]);
        // 故意回调本机时钟 5 分钟
        log.append_commit(&wb, alice, &kp, "保存修改", &diff, &[], None, 1_700_000_200_000)
            .unwrap();
        let v = log.verify_against_workbook(&wb);
        assert_eq!(v.severity, AuditSeverity::Warning);
        assert!(v.issues.iter().any(|i| i.kind == AuditIssueKind::ClockRollback));
    }

    #[test]
    fn ooxml_roundtrip_encrypted_excel_rename_strip_and_clean_export() {
        let dir = tempfile::tempdir().unwrap();
        let plain_path = dir.path().join("audited.xlsx");
        let enc_path = dir.path().join("audited_enc.xlsx");
        let clean_path = dir.path().join("clean_export.xlsx");

        let kp = generate_keypair().unwrap();
        let alice = test_author("财务张三", &kp);

        // 1. 新建启用审计 -> save_atomic -> load -> 100% Verified
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(1234.56), formula: None });
        wb.sheets[0].set(0, 1, Cell { value: Value::Number(2469.12), formula: Some("=A1*2".into()) });
        wb.sheets[0].set(1, 0, Cell { value: Value::Text("合同金额".into()), formula: None });
        let mut log = AuditLog::enable(&wb, alice.clone(), &kp, 1_700_000_000_000).unwrap();
        wb.audit.log = Some(Arc::new(log.clone()));

        crate::xlsx::save_atomic(&plain_path, &wb).expect("保存带审计明文 xlsx");
        let loaded = crate::xlsx::load(&plain_path).expect("重开带审计明文 xlsx");
        let v = verify_workbook_audit(&loaded).expect("应加载到审计日志");
        assert_eq!(v.severity, AuditSeverity::Verified, "{:?}", v.issues);
        assert_eq!(v.head_seq, 1);

        // 2. 增量修改并二次保存 -> 增量 delta 写盘 + 审计链追加 #2
        let base = loaded.clone();
        let mut edited = loaded.clone();
        edited.sheets[0].set(0, 0, Cell { value: Value::Number(2000.0), formula: None });
        let diff = compute_net_diff(&base, &edited, &alice, &HashMap::new(), &[]);
        log = (*edited.audit.log.as_ref().unwrap().as_ref()).clone();
        log.append_commit(&edited, alice.clone(), &kp, "保存修改", &diff, &[], None, 1_700_000_060_000)
            .unwrap();
        edited.audit.log = Some(Arc::new(log.clone()));
        crate::xlsx::save_atomic(&plain_path, &edited).expect("二次保存带审计 xlsx");

        let loaded2 = crate::xlsx::load(&plain_path).expect("二次重开");
        let v2 = verify_workbook_audit(&loaded2).expect("应存在审计日志");
        assert_eq!(v2.severity, AuditSeverity::Verified, "{:?}", v2.issues);
        assert_eq!(v2.head_seq, 2);
        let hist = loaded2.audit.log.as_ref().unwrap().cell_history("Sheet1", 0, 0);
        assert_eq!(hist.len(), 1);
        assert_eq!(hist[0].before, AuditSnap::Num(1234.56));
        assert_eq!(hist[0].after, AuditSnap::Num(2000.0));

        // 3. 加密工作簿往返：审计部件随整包加密并在解密打开后验证通过
        let mut enc_wb = loaded2.clone();
        enc_wb.encryption = Some(crate::crypto::EncryptionSettings::new("secret-2026"));
        crate::xlsx::save_atomic(&enc_path, &enc_wb).expect("保存加密审计 xlsx");
        let loaded_enc = crate::xlsx::load_with_password(&enc_path, "secret-2026").expect("解密重开");
        let ve = verify_workbook_audit(&loaded_enc).expect("加密文件应保留审计日志");
        assert_eq!(ve.severity, AuditSeverity::Verified, "{:?}", ve.issues);
        assert_eq!(ve.head_seq, 2);

        // 4. 模拟 Excel 把 customXml/cellanAudit.xml 改名为 customXml/item1.xml 并静默修改单元格
        let excel_path = dir.path().join("excel_edited.xlsx");
        std::fs::copy(&plain_path, &excel_path).unwrap();
        {
            let audit_xml = crate::fixups::read_part_file(&excel_path, AUDIT_CUSTOM_XML_PART).unwrap();
            crate::patch::begin_stage_for(&excel_path);
            let _ = crate::patch::remove_entry(&excel_path, AUDIT_CUSTOM_XML_PART);
            crate::patch::append_entry(&excel_path, "customXml/item1.xml", &audit_xml).unwrap();
            crate::patch::commit_stage(&excel_path).unwrap();
        }
        let reloaded_renamed = crate::xlsx::load(&excel_path).expect("Excel 改名后仍应识别");
        assert!(reloaded_renamed.audit.log.is_some(), "按命名空间识别 item1.xml");
        assert_eq!(
            verify_workbook_audit(&reloaded_renamed).unwrap().severity,
            AuditSeverity::Verified
        );

        // 5. 模拟外部工具彻底剥离 customXml 但保留 docProps/custom.xml：
        // 5a. 普通审计模式下温和提示 Warning(AuditStripped)，不弹顶栏红警
        let stripped_path = dir.path().join("stripped.xlsx");
        std::fs::copy(&plain_path, &stripped_path).unwrap();
        {
            crate::patch::begin_stage_for(&stripped_path);
            let _ = crate::patch::remove_entry(&stripped_path, AUDIT_CUSTOM_XML_PART);
            crate::patch::commit_stage(&stripped_path).unwrap();
        }
        let loaded_stripped = crate::xlsx::load(&stripped_path).unwrap();
        let vs = verify_workbook_audit(&loaded_stripped).expect("应检出外部清理审计");
        assert_eq!(vs.severity, AuditSeverity::Warning);
        assert!(!vs.strict_tamper_alert);
        assert!(!vs.should_show_top_banner());
        assert!(vs.issues.iter().any(|i| i.kind == AuditIssueKind::AuditStripped));

        // 5b. 严格防篡改模式下剥离 customXml -> _sc_audit_meta 带 |strict 标记，必须触发 Tampered 红警
        let strict_path = dir.path().join("strict_audit.xlsx");
        let mut strict_wb = Workbook::new_blank();
        strict_wb.sheets[0].set(0, 0, Cell { value: Value::Number(888.0), formula: None });
        let strict_log =
            AuditLog::enable_with_policy(&strict_wb, alice.clone(), &kp, 1_700_000_200_000, true)
                .unwrap();
        strict_log.bind_workbook_sheets(&mut strict_wb);
        strict_wb.audit.log = Some(Arc::new(strict_log));
        crate::xlsx::save_atomic(&strict_path, &strict_wb).expect("保存严格防篡改 xlsx");
        {
            crate::patch::begin_stage_for(&strict_path);
            let _ = crate::patch::remove_entry(&strict_path, AUDIT_CUSTOM_XML_PART);
            crate::patch::commit_stage(&strict_path).unwrap();
        }
        let loaded_strict_stripped = crate::xlsx::load(&strict_path).unwrap();
        assert!(
            loaded_strict_stripped
                .audit
                .stripped_marker
                .as_deref()
                .is_some_and(|m| m.ends_with("|strict")),
            "严格模式 _sc_audit_meta 必须携带 |strict 后缀"
        );
        let vs_strict = verify_workbook_audit(&loaded_strict_stripped).expect("严格模式剥离必报红警");
        assert_eq!(vs_strict.severity, AuditSeverity::Tampered);
        assert!(vs_strict.strict_tamper_alert);
        assert!(vs_strict.should_show_top_banner());
        assert!(vs_strict.issues.iter().any(|i| i.kind == AuditIssueKind::AuditStripped));

        // 6. 导出干净副本：零审计自定义部件、零 _sc_audit_meta 标记、打开干净无异常
        save_clean_copy(&clean_path, &loaded2).expect("导出干净副本");
        let loaded_clean = crate::xlsx::load(&clean_path).expect("打开干净副本");
        assert!(loaded_clean.audit.log.is_none());
        assert!(!loaded_clean.audit.has_anomaly());
        assert!(verify_workbook_audit(&loaded_clean).is_none());
        let zip_parts = crate::fixups::parts(&clean_path);
        assert!(
            !zip_parts.iter().any(|p| p.to_ascii_lowercase().starts_with("customxml/")),
            "干净副本不得残留任何 customXml 审计部件: {zip_parts:?}"
        );
    }

    fn make_author(name: &str, kp: &AuditKeyPair) -> AuditAuthor {
        AuditAuthor {
            display_name: name.to_string(),
            os_user: "testuser".into(),
            machine: "TEST-PC".into(),
            pubkey_hex: kp.pubkey_hex.clone(),
        }
    }

    #[test]
    fn review_182_defined_name_leading_equals_roundtrip_has_no_false_external_mod() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("names_audit.xlsx");
        let kp = generate_keypair().unwrap();
        let alice = make_author("李会计", &kp);

        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(100.0), formula: None });
        let mut log = AuditLog::enable(&wb, alice.clone(), &kp, 1_700_000_000_000).unwrap();
        log.bind_workbook_sheets(&mut wb);
        wb.audit.log = Some(Arc::new(log.clone()));

        let base = wb.clone();
        // 按内存约定新增带前导 '=' 的名称常量（写入 OOXML 时 patch::write_user_names 会去掉前导 '='）
        wb.names.push(("LedgerRate".into(), None, "=0.05".into()));
        wb.names_dirty = true;
        let delta = compute_net_diff(&base, &wb, &alice, &HashMap::new(), &[]);
        assert!(
            delta.bulk_ops.iter().any(|b| b.2 == "名称变更"),
            "新增名称常量应记录名称变更摘要"
        );
        log.append_commit(&wb, alice, &kp, "保存修改", &delta, &[], None, 1_700_000_060_000)
            .unwrap();
        wb.audit.log = Some(Arc::new(log));

        crate::xlsx::save_atomic(&path, &wb).unwrap();
        let reopened = crate::xlsx::load(&path).unwrap();
        let ver = verify_workbook_audit(&reopened).expect("重开后应含审计日志");
        assert_eq!(
            ver.severity,
            AuditSeverity::Verified,
            "保存带前导 '=' 名称常量后重开绝不能误报外部修改: {:?}",
            ver.issues
        );
    }

    #[test]
    fn review_182_sheet_rename_and_new_sheet_with_old_name_keeps_blame_isolated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rename_audit.xlsx");
        let kp = generate_keypair().unwrap();
        let alice = make_author("张三", &kp);

        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(100.0), formula: None });
        let mut log = AuditLog::enable(&wb, alice.clone(), &kp, 1_700_000_000_000).unwrap();
        log.bind_workbook_sheets(&mut wb);
        wb.audit.log = Some(Arc::new(log.clone()));

        // #2 修改 Sheet1!A1 = 250
        let base1 = wb.clone();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(250.0), formula: None });
        let d2 = compute_net_diff(&base1, &wb, &alice, &HashMap::new(), &[]);
        log.append_commit(&wb, alice.clone(), &kp, "保存修改", &d2, &[], None, 1_700_000_060_000)
            .unwrap();
        log.bind_workbook_sheets(&mut wb);
        wb.audit.log = Some(Arc::new(log.clone()));

        // 把 Sheet1 改名为 Revenue，并新建一张名为 Sheet1 的空表
        let base2 = wb.clone();
        wb.sheets[0].name = "Revenue".into();
        wb.sheets.push(Sheet::new("Sheet1"));

        // 保存前实时查询也必须正确隔离
        let pre_rev = log.lookup_blame_for_sheet(&wb, &wb.sheets[0], 0, 0).expect("改名后保存前原表应保留 Blame");
        assert_eq!(pre_rev.seq, 2);
        assert!(
            log.lookup_blame_for_sheet(&wb, &wb.sheets[1], 0, 0).is_none(),
            "新建的同名空表在保存前绝不能串用旧表 Blame"
        );

        let d3 = compute_net_diff(&base2, &wb, &alice, &HashMap::new(), &[]);
        log.append_commit(&wb, alice, &kp, "保存修改", &d3, &[], None, 1_700_000_120_000)
            .unwrap();
        wb.audit.log = Some(Arc::new(log));

        // 写盘并重开后核验
        crate::xlsx::save_atomic(&path, &wb).unwrap();
        let reopened = crate::xlsx::load(&path).unwrap();
        let ver = verify_workbook_audit(&reopened).unwrap();
        assert_eq!(ver.severity, AuditSeverity::Verified, "{:?}", ver.issues);
        let rlog = reopened.audit.log.as_ref().unwrap();

        let rev_blame = rlog.lookup_blame("Revenue", 0, 0).expect("重开后 Revenue!A1 必须保留原作者");
        assert_eq!(rev_blame.seq, 2);
        assert!(!rev_blame.is_baseline);
        let rev_hist = rlog.cell_history("Revenue", 0, 0);
        assert_eq!(rev_hist.len(), 1);
        assert_eq!(rev_hist[0].after, AuditSnap::Num(250.0));

        assert!(
            rlog.lookup_blame("Sheet1", 0, 0).is_none(),
            "重开后新建同名空表 Sheet1!A1 不得显示旧表作者"
        );
        assert!(
            rlog.cell_history("Sheet1", 0, 0).is_empty(),
            "重开后新建同名空表 Sheet1!A1 修改历史必须为空"
        );
    }

    #[test]
    fn review_182_cosigner_mismatch_downgrades_and_merge_attributes_to_guest() {
        let host_kp = generate_keypair().unwrap();
        let guest_kp = generate_keypair().unwrap();
        let host = make_author("宿主", &host_kp);
        let guest = make_author("访客", &guest_kp);

        let mut wb = Workbook::new_blank();
        let mut log = AuditLog::enable(&wb, host.clone(), &host_kp, 1_700_000_000_000).unwrap();
        log.bind_workbook_sheets(&mut wb);
        let base = wb.clone();

        // 访客先改了 B1=10 与 B2=20 并对两格联署；随后宿主覆写了 B2=99，访客又合并了 C1:D1
        let stale_guest_cells = vec![
            ("Sheet1".to_string(), 0, 1, AuditSnap::Empty, AuditSnap::Num(10.0)),
            ("Sheet1".to_string(), 1, 1, AuditSnap::Empty, AuditSnap::Num(20.0)),
        ];
        let stale_digest = author_contribution_digest(&log.doc_id, 1, &stale_guest_cells);
        let stale_sig = guest_kp.sign_digest(&stale_digest).unwrap();
        let stale_att = PeerAttestationInput {
            author: guest.clone(),
            changes_digest: hex_encode(&stale_digest),
            sig_hex: stale_sig,
            attested_by_peer: true,
        };

        wb.sheets[0].set(0, 1, Cell { value: Value::Number(10.0), formula: None });
        wb.sheets[0].set(1, 1, Cell { value: Value::Number(99.0), formula: None });
        wb.sheets[0].merge_range(0, 2, 0, 3);
        let sid = wb.sheets[0].identity;

        let mut cell_attr = HashMap::new();
        cell_attr.insert((sid, 0, 1), guest.clone());
        cell_attr.insert((sid, 1, 1), host.clone());
        let mut merge_attr = HashMap::new();
        merge_attr.insert((sid, (0, 2, 0, 3)), guest.clone());

        let delta = compute_net_diff_full(&base, &wb, &host, &cell_attr, &merge_attr, &[], &[]);
        let merge_op = delta
            .bulk_ops
            .iter()
            .find(|b| b.2 == "结构变更" && b.3.contains("合并"))
            .expect("应生成合并结构摘要");
        assert_eq!(merge_op.1.pubkey_hex, guest.pubkey_hex, "访客合并空白区域必须归属访客而非宿主");

        let commit = log
            .append_commit(&wb, host.clone(), &host_kp, "协作保存", &delta, &[stale_att], None, 1_700_000_060_000)
            .unwrap()
            .clone();
        assert_eq!(commit.co_signers.len(), 1);
        assert_eq!(commit.co_signers[0].change_count, 1);
        assert!(
            !commit.co_signers[0].attested_by_peer,
            "联署摘要与最终落盘集合不一致时绝不能继续标为已联署"
        );
        let expected_single = author_contribution_digest(
            &log.doc_id,
            1,
            &[("Sheet1".to_string(), 0, 1, AuditSnap::Empty, AuditSnap::Num(10.0))],
        );
        assert_eq!(commit.co_signers[0].changes_digest, hex_encode(&expected_single));
        let ver = log.verify_against_workbook(&wb);
        assert_eq!(ver.severity, AuditSeverity::Warning);
        assert!(ver.issues.iter().any(|i| i.kind == AuditIssueKind::UnattestedCollabEdits));
    }

    #[test]
    fn review_182_blame_baseline_distinction_and_over_100k_cap_fallback() {
        let kp = generate_keypair().unwrap();
        let alice = make_author("开启人", &kp);
        let bob_kp = generate_keypair().unwrap();
        let bob = make_author("编辑人", &bob_kp);

        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(100.0), formula: None });
        let mut log = AuditLog::enable(&wb, alice.clone(), &kp, 1_700_000_000_000).unwrap();
        let base_blame = log.lookup_blame("Sheet1", 0, 0).unwrap();
        assert!(base_blame.is_baseline, "开启审计时已有单元格必须标记为基线登记人而非最后修改人");

        // 人为填满 MAX_BLAME_ENTRIES 条 seq=1 基线记录，模拟 10 万格大表
        let si = log.resolve_sheet_slot_by_name("Sheet1").unwrap();
        log.blame.clear();
        log.blame.reserve(MAX_BLAME_ENTRIES);
        for i in 0..MAX_BLAME_ENTRIES {
            log.blame.push(BlameRecord {
                sheet_idx: si,
                row: (i / 100) as u32,
                col: (i % 100) as u32,
                author_idx: 0,
                seq: 1,
                ts_ms: 1_700_000_000_000,
            });
        }
        log.blame.sort_unstable_by_key(|b| (b.sheet_idx, b.row, b.col));

        // 超过 10 万格后再新填一个单元格 (2000, 5)
        let base = wb.clone();
        wb.sheets[0].set(2000, 5, Cell { value: Value::Number(777.0), formula: None });
        let mut attr = HashMap::new();
        attr.insert((wb.sheets[0].identity, 2000, 5), bob.clone());
        let d2 = compute_net_diff(&base, &wb, &bob, &attr, &[]);
        log.append_commit(&wb, bob.clone(), &bob_kp, "保存修改", &d2, &[], None, 1_700_000_060_000)
            .unwrap();
        assert!(log.blame.len() <= MAX_BLAME_ENTRIES);

        let b_new = log.lookup_blame("Sheet1", 2000, 5).expect("超过 10 万格后新编辑格必须查得到最后修改人");
        assert_eq!(b_new.seq, 2);
        assert!(!b_new.is_baseline);
        assert_eq!(b_new.author.pubkey_hex, bob.pubkey_hex);

        // 即使从 blame 索引中移除，也应通过近期提交明细窗口补查命中
        log.blame.retain(|r| !(r.sheet_idx == si && r.row == 2000 && r.col == 5));
        let b_fallback = log.lookup_blame("Sheet1", 2000, 5).expect("Blame 裁剪后应从近期明细回退命中");
        assert_eq!(b_fallback.seq, 2);
        assert_eq!(b_fallback.author.pubkey_hex, bob.pubkey_hex);
    }

    #[test]
    fn high_precision_float_commit_roundtrip_never_false_tamper() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("float_roundtrip.xlsx");
        let kp = generate_keypair().unwrap();
        let alice = make_author("财务张三", &kp);

        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(100.0), formula: None });
        let mut log = AuditLog::enable(&wb, alice.clone(), &kp, 1_700_000_000_000).unwrap();
        log.bind_workbook_sheets(&mut wb);
        wb.audit.log = Some(Arc::new(log.clone()));

        // #2: 普通修改
        let base1 = wb.clone();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(200.0), formula: None });
        let d2 = compute_net_diff(&base1, &wb, &alice, &HashMap::new(), &[]);
        log.append_commit(&wb, alice.clone(), &kp, "保存修改", &d2, &[], None, 1_700_000_060_000)
            .unwrap();
        log.bind_workbook_sheets(&mut wb);
        wb.audit.log = Some(Arc::new(log.clone()));

        // #3: 写入常见 16-17 位高精度浮点数（日期时间序列、税率小数、公式值）
        let base2 = wb.clone();
        let floats = [
            51.248178375505404_f64,
            -93.31137037688033_f64,
            97.45365320034685_f64,
            45000.0 + 12.0 / 86400.0, // 45000.000138888892（Excel 日期时间）
            100.0 / 1.13,
            2.0030397744267762e-253_f64,
        ];
        for (i, &val) in floats.iter().enumerate() {
            wb.sheets[0].set((i + 1) as u32, 0, Cell { value: Value::Number(val), formula: None });
        }
        let d3 = compute_net_diff(&base2, &wb, &alice, &HashMap::new(), &[]);
        log.append_commit(&wb, alice, &kp, "保存修改", &d3, &[], None, 1_700_000_120_000)
            .unwrap();
        wb.audit.log = Some(Arc::new(log));

        crate::xlsx::save_atomic(&path, &wb).unwrap();
        let reopened = crate::xlsx::load(&path).unwrap();
        let ver = verify_workbook_audit(&reopened).expect("应读取到完整审计日志");
        assert_eq!(
            ver.severity,
            AuditSeverity::Verified,
            "高精度浮点数落盘重开绝不能误报篡改: {:?}",
            ver.issues
        );
    }

    #[test]
    fn non_finite_float_and_crlf_formula_roundtrip_never_false_tamper() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nonfinite_crlf.xlsx");
        let kp = generate_keypair().unwrap();
        let alice = make_author("财务张三", &kp);

        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(100.0), formula: None });
        let mut log = AuditLog::enable(&wb, alice.clone(), &kp, 1_700_000_000_000).unwrap();
        log.bind_workbook_sheets(&mut wb);
        wb.audit.log = Some(Arc::new(log.clone()));

        let base = wb.clone();
        wb.sheets[0].set(1, 0, Cell { value: Value::Number(f64::NAN), formula: None });
        wb.sheets[0].set(2, 0, Cell { value: Value::Number(f64::INFINITY), formula: None });
        wb.sheets[0].set(
            3,
            0,
            Cell {
                value: Value::Number(101.0),
                formula: Some("=A1\r\n+1".into()),
            },
        );
        let d2 = compute_net_diff(&base, &wb, &alice, &HashMap::new(), &[]);
        log.append_commit(&wb, alice, &kp, "保存修改", &d2, &[], None, 1_700_000_060_000)
            .unwrap();
        wb.audit.log = Some(Arc::new(log));

        crate::xlsx::save_atomic(&path, &wb).unwrap();
        let reopened = crate::xlsx::load(&path).unwrap();
        let ver = verify_workbook_audit(&reopened).expect("应读取到完整审计日志");
        assert_eq!(
            ver.severity,
            AuditSeverity::Verified,
            "非有限浮点数与含 CRLF 多行公式落盘重开绝不能误报篡改: {:?}",
            ver.issues
        );
    }

    #[test]
    fn legacy_resaved_1ulp_drifted_commit_self_heals_and_rejects_real_tampering() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy_drifted_resaved.xlsx");
        let kp = generate_keypair().unwrap();
        let alice = make_author("财务张三", &kp);

        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(100.0), formula: None });
        let mut log = AuditLog::enable(&wb, alice.clone(), &kp, 1_700_000_000_000).unwrap();
        log.bind_workbook_sheets(&mut wb);

        let base = wb.clone();
        let exact_floats = [
            51.248178375505404_f64,
            -93.31137037688033_f64,
            97.45365320034685_f64,
            45000.0 + 12.0 / 86400.0,
            2.0030397744267762e-253_f64,
        ];
        for (i, &v) in exact_floats.iter().enumerate() {
            wb.sheets[0].set((i + 1) as u32, 0, Cell { value: Value::Number(v), formula: None });
        }
        let d2 = compute_net_diff(&base, &wb, &alice, &HashMap::new(), &[]);
        log.append_commit(&wb, alice, &kp, "保存修改", &d2, &[], None, 1_700_000_060_000)
            .unwrap();

        // 模拟旧版未开启 float_roundtrip 时重开再保存：把提交 #2 的浮点按旧解析器劣化后落盘
        let mut drifted_log = log.clone();
        let mut drifted_count = 0usize;
        for ch in &mut Arc::make_mut(&mut drifted_log.commits[1]).cells {
            if let AuditSnap::Num(v) = ch.after {
                let legacy = legacy_serde_json_roundtrip_f64(v).unwrap();
                if legacy.to_bits() != v.to_bits() {
                    drifted_count += 1;
                }
                ch.after = AuditSnap::Num(legacy);
            }
        }
        assert!(drifted_count >= 3, "测试用例应实际触发旧版浮点漂移，实际漂移数={drifted_count}");
        assert_ne!(
            hex_encode(&drifted_log.commits[1].compute_hash(&drifted_log.doc_id)),
            drifted_log.commits[1].commit_hash,
            "漂移后的原始提交哈希必须失配"
        );

        // 1. 写入 .xlsx 并重新打开：必须自动还原精确位模式并通过完整核验
        wb.audit.log = Some(Arc::new(drifted_log.clone()));
        crate::xlsx::save_atomic(&path, &wb).unwrap();
        let reopened = crate::xlsx::load(&path).unwrap();
        let ver = verify_workbook_audit(&reopened).expect("应加载到审计日志");
        assert_eq!(
            ver.severity,
            AuditSeverity::Verified,
            "旧版 1-ULP 浮点漂移重存文件打开时必须自动密码学自愈: {:?}",
            ver.issues
        );
        let healed_log = reopened.audit.log.as_ref().unwrap();
        for (orig, healed) in log.commits[1].cells.iter().zip(&healed_log.commits[1].cells) {
            assert_eq!(orig, healed, "自愈后的每个单元格值必须与原签名完全按位一致");
        }

        // 2. 真实篡改（哪怕仅改小数点后几位，或签名无效）必须 100% 拦截，绝不可被自愈逻辑放过
        let mut tampered = log.clone();
        Arc::make_mut(&mut tampered.commits[1]).cells[0].after = AuditSnap::Num(51.2481783755_f64);
        let tampered_bytes = tampered.encode_compact_bytes().unwrap();
        let tampered_dec = AuditLog::decode_compact_bytes(&tampered_bytes).unwrap();
        let tv = tampered_dec.verify_against_workbook(&wb);
        assert_eq!(tv.severity, AuditSeverity::Tampered);
        assert!(tv.issues.iter().any(|i| i.kind == AuditIssueKind::BrokenHashChain));

        let mut bad_sig = drifted_log;
        Arc::make_mut(&mut bad_sig.commits[1]).sig_hex = "00".repeat(64);
        let bad_sig_bytes = bad_sig.encode_compact_bytes().unwrap();
        let bad_sig_dec = AuditLog::decode_compact_bytes(&bad_sig_bytes).unwrap();
        let bsv = bad_sig_dec.verify_against_workbook(&wb);
        assert_eq!(bsv.severity, AuditSeverity::Tampered);
        assert!(bsv.issues.iter().any(|i| i.kind == AuditIssueKind::BrokenHashChain));
    }

    #[test]
    fn cold_archive_high_precision_float_and_legacy_drift_verification() {
        let kp = generate_keypair().unwrap();
        let alice = make_author("张三", &kp);

        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(1.0), formula: None });
        let mut log = AuditLog::enable(&wb, alice.clone(), &kp, 1_700_000_000_000).unwrap();
        log.max_detailed_commits = 4;
        log.max_embedded_bytes = 2500;

        let samples = [
            51.248178375505404_f64,
            -93.31137037688033_f64,
            97.45365320034685_f64,
            45000.0 + 12.0 / 86400.0,
            100.0 / 1.13,
            2.0030397744267762e-253_f64,
        ];
        for (i, &val) in samples.iter().enumerate() {
            let base = wb.clone();
            wb.sheets[0].set((i + 1) as u32, 0, Cell { value: Value::Number(val), formula: None });
            let diff = compute_net_diff(&base, &wb, &alice, &HashMap::new(), &[]);
            log.append_commit(
                &wb,
                alice.clone(),
                &kp,
                "保存修改",
                &diff,
                &[],
                None,
                1_700_000_000_000 + (i as u64 + 1) * 60_000,
            )
            .unwrap();
        }

        let archive = log.last_compacted.clone().expect("应产生冷归档包");
        // JSON 往返必须保持浮点按位一致
        let json = serde_json::to_vec_pretty(&archive).unwrap();
        let decoded_archive: AuditColdArchive = serde_json::from_slice(&json).unwrap();
        let res = log.verify_cold_archive(&decoded_archive);
        assert!(res.valid, "{}", res.summary);

        // 模拟旧版导出的 1-ULP 漂移冷归档包也可密码学自愈验真
        let mut legacy_archive = decoded_archive;
        for c in &mut legacy_archive.commits {
            for ch in &mut Arc::make_mut(c).cells {
                if let AuditSnap::Num(v) = ch.after {
                    ch.after = AuditSnap::Num(legacy_serde_json_roundtrip_f64(v).unwrap());
                }
            }
        }
        let legacy_res = log.verify_cold_archive(&legacy_archive);
        assert!(legacy_res.valid, "{}", legacy_res.summary);
    }

    #[test]
    fn fast_slab_parallel_state_hash_is_bit_for_bit_identical_to_reference() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "MixSheet".into();
        let sh = &mut wb.sheets[0];
        let long_text = "超长测试文本_".repeat(120); // > MAX_SNAP_TEXT_LEN
        assert!(long_text.len() > MAX_SNAP_TEXT_LEN);

        // Populate 20 pages (> 16 parallel wave threshold) covering Numbers, Values (Dict/Sparse/Dense), and Mixed slabs.
        for page in 0u32..20 {
            let base_r = page * 1024;
            // Col 0: pure numbers slab including -0.0, NaN, Inf, normal floats
            sh.set(base_r, 0, Cell { value: Value::Number(-0.0), formula: None });
            sh.set(base_r + 1, 0, Cell { value: Value::Number(f64::NAN), formula: None });
            sh.set(base_r + 2, 0, Cell { value: Value::Number(f64::INFINITY), formula: None });
            sh.set(base_r + 3, 0, Cell { value: Value::Number(12345.6789 + page as f64), formula: None });
            // Col 1: repeated text -> Dict value slab + empty string + CRLF + long text
            for k in 0u32..32 {
                let s = match k % 4 {
                    0 => "重复字典项".to_string(),
                    1 => "带换行\r\n第二行\r第三行".to_string(),
                    2 => String::new(),
                    _ => long_text.clone(),
                };
                sh.set(base_r + k, 1, Cell { value: Value::Text(s.into()), formula: None });
            }
            // Col 2: mixed bool / error / number / text -> Values slab
            sh.set(base_r, 2, Cell { value: Value::Bool(true), formula: None });
            sh.set(base_r + 1, 2, Cell { value: Value::Bool(false), formula: None });
            sh.set(base_r + 2, 2, Cell { value: Value::Error(crate::formula::ErrKind::Div0), formula: None });
            sh.set(base_r + 3, 2, Cell { value: Value::Number(0.0), formula: None });
            // Col 3: Mixed slab with formulas (leading '=', whitespace, CRLF) & cached results that must be ignored
            sh.set(
                base_r,
                3,
                Cell {
                    value: Value::Number(999.0),
                    formula: Some("  = SUM(A1:A4)\r\n ".into()),
                },
            );
            sh.set(
                base_r + 1,
                3,
                Cell {
                    value: Value::Empty,
                    formula: Some("A1+B1".into()),
                },
            );
            sh.set(
                base_r + 2,
                3,
                Cell {
                    value: Value::Text("非公式格".into()),
                    formula: None,
                },
            );
        }

        // Reference implementation iterating sheet.iter_views() directly with write_cell_view_canonical / audit_snap_from_cell_view_v1_legacy.
        let ref_hash = |wb: &Workbook, legacy_v1_lossy: bool| -> String {
            let mut h = Sha256::new();
            h.update(b"CELLAN-WB-STATE-V1\n");
            h.update(if wb.date_system.is_1904() { b"D1904" } else { b"D1900" });
            match &wb.protection {
                Some(p) => {
                    h.update([1u8, u8::from(p.lock_structure), u8::from(p.lock_windows)]);
                    write_str(&mut h, &p.hash);
                    h.update(p.legacy.unwrap_or(0).to_le_bytes());
                }
                None => h.update([0u8]),
            }
            let mut names: Vec<(&str, i32, &str)> = wb
                .names
                .iter()
                .filter(|(n, _, _)| !n.starts_with("_sc_") && !n.eq_ignore_ascii_case("_xlnm._FilterDatabase"))
                .map(|(n, scope, f)| {
                    (
                        n.as_str(),
                        scope.map(|i| i as i32).unwrap_or(-1),
                        canonical_defined_name_formula(f),
                    )
                })
                .collect();
            names.sort_unstable();
            h.update((names.len() as u32).to_le_bytes());
            for (n, scope, f) in names {
                write_str(&mut h, n);
                h.update(scope.to_le_bytes());
                write_str(&mut h, f);
            }
            h.update((wb.sheets.len() as u32).to_le_bytes());
            for sh in &wb.sheets {
                write_str(&mut h, &sh.name);
                h.update([u8::from(sh.hidden), u8::from(sh.very_hidden)]);
                match &sh.protection {
                    Some(sp) => {
                        h.update([1u8]);
                        write_str(&mut h, &sp.hash);
                        h.update(sp.legacy.unwrap_or(0).to_le_bytes());
                    }
                    None => h.update([0u8]),
                }
                let mut merges: Vec<(u32, u32, u32, u32)> = sh.merges.iter().copied().collect();
                merges.sort_unstable();
                h.update((merges.len() as u32).to_le_bytes());
                for (r1, c1, r2, c2) in merges {
                    h.update(r1.to_le_bytes());
                    h.update(c1.to_le_bytes());
                    h.update(r2.to_le_bytes());
                    h.update(c2.to_le_bytes());
                }
                let mut cells: Vec<(u32, u32, CellView<'_>)> = sh
                    .iter_views()
                    .map(|(k, v)| (k.row, k.col, v))
                    .collect();
                cells.sort_unstable_by_key(|&(r, c, _)| (r, c));
                let mut cell_count = 0u64;
                for (r, c, v) in cells {
                    if legacy_v1_lossy {
                        let snap = audit_snap_from_cell_view_v1_legacy(v);
                        if !matches!(snap, AuditSnap::Empty) {
                            h.update(r.to_le_bytes());
                            h.update(c.to_le_bytes());
                            snap.write_canonical(&mut h);
                            cell_count += 1;
                        }
                    } else if !cell_view_is_empty(v) {
                        h.update(r.to_le_bytes());
                        h.update(c.to_le_bytes());
                        write_cell_view_canonical(v, &mut h);
                        cell_count += 1;
                    }
                }
                h.update(cell_count.to_le_bytes());
            }
            hex_encode(&h.finalize())
        };

        assert_eq!(workbook_state_hash_inner(&wb, false), ref_hash(&wb, false));
        assert_eq!(workbook_state_hash_inner(&wb, true), ref_hash(&wb, true));
        // Second call hits state_hash_cache and must return identical digest
        assert_eq!(workbook_state_hash_inner(&wb, false), ref_hash(&wb, false));
        // Editing a cell advances cell_revision and invalidates cache
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(42.0), formula: None });
        assert_eq!(workbook_state_hash_inner(&wb, false), ref_hash(&wb, false));
        assert_eq!(workbook_state_hash_inner(&wb, true), ref_hash(&wb, true));
    }

    #[test]
    fn streaming_append_commit_from_diff_matches_materialized_path_bit_for_bit() {
        let kp_a = generate_keypair().unwrap();
        let kp_b = generate_keypair().unwrap();
        let author_a = test_author("Alice", &kp_a);
        let author_b = test_author("Bob", &kp_b);

        let mut base = Workbook::new_blank();
        base.sheets[0].name = "Data".into();
        base.sheets.push(Sheet::new("Extra"));
        for r in 0..300u32 {
            base.sheets[0].set(r, 0, Cell { value: Value::Number(r as f64), formula: None });
            base.sheets[0].set(r, 1, Cell { value: Value::Text(format!("row_{r}").into()), formula: None });
        }
        base.sheets[0].set(0, 2, Cell { value: Value::Number(-0.0), formula: None });
        base.sheets[0].set(1, 2, Cell { value: Value::Number(f64::NAN), formula: None });
        base.sheets[0].set(2, 2, Cell { value: Value::Bool(true), formula: None });
        base.sheets[0].set(3, 2, Cell { value: Value::Error(crate::formula::ErrKind::Div0), formula: None });
        base.sheets[0].set(4, 2, Cell { value: Value::Number(10.0), formula: Some("=SUM(A1:A5)".into()) });

        let mut cur = base.clone();
        let long_text = "超长审计文本_".repeat(120);
        assert!(long_text.len() > MAX_SNAP_TEXT_LEN);
        let mut cell_attrs: HashMap<(u64, u32, u32), AuditAuthor> = HashMap::new();
        let s0_id = cur.sheets[0].identity;
        // Modify > MAX_COMMIT_CELLS (120) so overflow_digest + co_signers + blame are all exercised.
        for r in 0..220u32 {
            cur.sheets[0].set(r, 0, Cell { value: Value::Number((r as f64) * 1.5 + 0.125), formula: None });
            if r % 3 == 0 {
                cell_attrs.insert((s0_id, r, 0), author_b.clone());
            }
        }
        cur.sheets[0].set(0, 1, Cell { value: Value::Text("多行\r\n文本\r结束".into()), formula: None });
        cur.sheets[0].set(1, 1, Cell { value: Value::Text(long_text.into()), formula: None });
        cur.sheets[0].set(2, 1, Cell { value: Value::Empty, formula: None });
        cur.sheets[0].set(0, 2, Cell { value: Value::Number(f64::NAN), formula: None });
        cur.sheets[0].set(1, 2, Cell { value: Value::Number(0.0), formula: None });
        cur.sheets[0].set(4, 2, Cell { value: Value::Number(99.0), formula: Some("  = SUM(A1:A10)\r\n".into()) });
        cur.sheets[0].merges.push((0, 0, 1, 1));
        cur.sheets.remove(1);

        let ts0 = 1_700_000_000_000u64;
        let ts1 = 1_700_000_060_000u64;
        let mut log_mat = AuditLog::enable(&base, author_a.clone(), &kp_a, ts0).unwrap();
        let mut log_stream = log_mat.clone();
        let state_hash = workbook_state_hash(&cur);

        // Path A: legacy materialized compute_net_diff_full + append_commit_with_state_hash
        let delta = compute_net_diff_full(
            &base,
            &cur,
            &author_a,
            &cell_attrs,
            &HashMap::new(),
            &[],
            &[],
        );
        let c_mat = log_mat
            .append_commit_with_state_hash(
                &cur,
                state_hash.clone(),
                author_a.clone(),
                &kp_a,
                "保存修改",
                &delta,
                &[],
                None,
                ts1,
            )
            .unwrap()
            .clone();

        // Path B: zero-materialization streaming append_commit_from_diff_with_state_hash
        let c_stream = log_stream
            .append_commit_from_diff_with_state_hash(
                &base,
                &cur,
                state_hash,
                author_a,
                &kp_a,
                "保存修改",
                &cell_attrs,
                &HashMap::new(),
                &[],
                &[],
                &[],
                None,
                ts1,
                false,
            )
            .unwrap()
            .expect("must append commit")
            .clone();

        assert_eq!(c_stream.seq, c_mat.seq);
        assert_eq!(c_stream.prev_hash, c_mat.prev_hash);
        assert_eq!(c_stream.state_hash, c_mat.state_hash);
        assert_eq!(c_stream.total_cell_changes, c_mat.total_cell_changes);
        assert_eq!(c_stream.cells, c_mat.cells);
        assert_eq!(c_stream.overflow_digest, c_mat.overflow_digest);
        assert_eq!(c_stream.bulk_ops, c_mat.bulk_ops);
        assert_eq!(c_stream.co_signers, c_mat.co_signers);
        assert_eq!(c_stream.commit_hash, c_mat.commit_hash);
        assert_eq!(log_stream.blame, log_mat.blame);

        let verify_stream = log_stream.verify_against_workbook(&cur);
        let verify_mat = log_mat.verify_against_workbook(&cur);
        assert_eq!(verify_stream.severity, verify_mat.severity);
        assert_eq!(verify_stream.issues.len(), verify_mat.issues.len());
        assert_ne!(verify_stream.severity, AuditSeverity::Tampered);
        assert!(!verify_stream.issues.iter().any(|i| i.kind == AuditIssueKind::ExternalModification));
    }

    #[test]
    fn bounded_blame_collector_caps_memory_and_matches_full_eviction() {
        let mut blame: Vec<BlameRecord> = (0..1000u32)
            .map(|r| BlameRecord {
                sheet_idx: 0,
                row: r,
                col: 0,
                author_idx: 0,
                seq: 1,
                ts_ms: 1000,
            })
            .collect();
        // Exceed MAX_BLAME_ENTRIES in a single newer commit (seq=2, ts_ms=2000).
        let total_new = MAX_BLAME_ENTRIES + 5_000;
        let mut collector = BoundedBlameCollector::with_capacity(total_new);
        for i in 0..total_new {
            collector.push(
                BlameRecord {
                    sheet_idx: 0,
                    row: i as u32,
                    col: 1,
                    author_idx: 1,
                    seq: 2,
                    ts_ms: 2000,
                },
                i,
            );
            assert!(
                collector.buf.len() <= MAX_BLAME_ENTRIES * 2,
                "collector must stay bounded during streaming"
            );
        }
        collector.finish_into(&mut blame, 2);
        assert_eq!(blame.len(), MAX_BLAME_ENTRIES);
        assert!(blame.iter().all(|r| r.seq == 2 && r.ts_ms == 2000));
        // Must remain strictly sorted by (sheet_idx, row, col).
        assert!(blame.windows(2).all(|w| (w[0].sheet_idx, w[0].row, w[0].col) < (w[1].sheet_idx, w[1].row, w[1].col)));
    }

    #[test]
    fn workbook_state_hash_pool_parallel_matches_serial_canonical_digest() {
        let mut wb = Workbook::new_blank();
        {
            let sh = wb.sheet_mut(0);
            // Populate 40 distinct pages (40 * 256 = 10,240 rows) to force the wave-parallel pool path.
            for p in 0..40u32 {
                let r = p * 256 + (p % 7);
                sh.set(r, 0, Cell { value: Value::Number((p as f64) * 1.25), formula: None });
                sh.set(r, 1, Cell { value: Value::Text(format!("row-{p}").into()), formula: None });
                if p % 3 == 0 {
                    sh.set(r, 2, Cell { value: Value::Number(0.0), formula: Some(format!("=A{}+1", r + 1).into()) });
                }
            }
        }
        let parallel_hash = workbook_state_hash(&wb);

        // Compute the exact serial V2 reference digest using `serialize_page_canonical` directly.
        let mut h = Sha256::new();
        let write_str = |h: &mut Sha256, s: &str| {
            h.update((s.len() as u32).to_le_bytes());
            h.update(s.as_bytes());
        };
        h.update(b"CELLAN-WB-STATE-V2\n");
        h.update(if wb.date_system.is_1904() { b"D1904" } else { b"D1900" });
        h.update([0u8]); // no workbook protection
        h.update(0u32.to_le_bytes()); // no defined names
        h.update((wb.sheets.len() as u32).to_le_bytes());
        let sh = &wb.sheets[0];
        write_str(&mut h, &sh.name);
        h.update([u8::from(sh.hidden), u8::from(sh.very_hidden), 0u8]);
        h.update(0u32.to_le_bytes()); // no merges
        let mut buf = Vec::new();
        let mut scratch = Vec::new();
        let mut non_empty_pages = 0u64;
        let mut cnt = 0u64;
        for (pi, page) in sh.cells().iter_pages() {
            buf.clear();
            let pcnt = serialize_page_canonical(pi, page, false, &mut buf, &mut scratch);
            if pcnt > 0 {
                let mut ph = Sha256::new();
                ph.update(b"CELLAN-WB-PAGE-V2\n");
                ph.update(pi.to_le_bytes());
                ph.update(&buf);
                ph.update(pcnt.to_le_bytes());
                let pd: [u8; 32] = ph.finalize().into();
                h.update(pi.to_le_bytes());
                h.update(pcnt.to_le_bytes());
                h.update(pd);
                non_empty_pages += 1;
                cnt += pcnt;
            }
        }
        h.update(non_empty_pages.to_le_bytes());
        h.update(cnt.to_le_bytes());
        let serial_hash = format!("{STATE_HASH_V2_PREFIX}{}", hex_encode(&h.finalize()));
        assert_eq!(parallel_hash, serial_hash);

        // Also keep V1 parallel-vs-serial equivalence verified for legacy files.
        let parallel_v1 = workbook_state_hash_v1(&wb);
        let mut h1 = Sha256::new();
        h1.update(b"CELLAN-WB-STATE-V1\n");
        h1.update(if wb.date_system.is_1904() { b"D1904" } else { b"D1900" });
        h1.update([0u8]);
        h1.update(0u32.to_le_bytes());
        h1.update((wb.sheets.len() as u32).to_le_bytes());
        write_str(&mut h1, &sh.name);
        h1.update([u8::from(sh.hidden), u8::from(sh.very_hidden), 0u8]);
        h1.update(0u32.to_le_bytes());
        let mut cnt1 = 0u64;
        for (pi, page) in sh.cells().iter_pages() {
            buf.clear();
            cnt1 += serialize_page_canonical(pi, page, false, &mut buf, &mut scratch);
            if !buf.is_empty() {
                h1.update(&buf);
            }
        }
        h1.update(cnt1.to_le_bytes());
        assert_eq!(parallel_v1, hex_encode(&h1.finalize()));
    }

    #[test]
    fn encoded_compact_len_cache_equivalence_and_pub_field_invalidation() {
        let kp = generate_keypair().unwrap();
        let alice = test_author("Alice", &kp);
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(10.5), formula: None });
        wb.sheets[0].set(0, 1, Cell { value: Value::Text("hello".into()), formula: None });
        let mut log = AuditLog::enable(&wb, alice.clone(), &kp, 1_700_000_000_000).unwrap();

        let base = wb.clone();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(42.25), formula: None });
        wb.sheets[0].set(0, 2, Cell { value: Value::Bool(true), formula: None });
        let diff = compute_net_diff(&base, &wb, &alice, &HashMap::new(), &[]);
        log.append_commit(&wb, alice, &kp, "编辑", &diff, &[], None, 1_700_000_010_000)
            .unwrap();

        let check_eq = |l: &AuditLog, label: &str| {
            let uncached = l.encode_compact_bytes_uncached().unwrap();
            assert_eq!(l.encoded_compact_len().unwrap(), uncached.len(), "{label}: len mismatch");
            assert_eq!(l.encode_compact_bytes().unwrap(), uncached, "{label}: bytes mismatch");
            let b64 = l.encode_base64().unwrap();
            let decoded = AuditLog::decode_base64(&b64).unwrap();
            assert_eq!(decoded, *l, "{label}: base64 roundtrip mismatch");
        };

        // Prime cache and verify repeated hits stay identical.
        check_eq(&log, "initial");
        check_eq(&log, "cached-hit");

        // Directly mutate public fields and verify cache invalidates immediately.
        log.doc_id.push_str("-mut");
        check_eq(&log, "mut-doc_id");

        log.strict_tamper_alert = true;
        check_eq(&log, "mut-strict_tamper_alert");

        log.max_embedded_bytes = 256 * 1024;
        check_eq(&log, "mut-max_embedded_bytes");

        Arc::make_mut(&mut log.commits[1]).action = "改名操作".into();
        check_eq(&log, "mut-commit-action");

        Arc::make_mut(&mut log.commits[1]).cells[0].after = AuditSnap::Num(42.5);
        check_eq(&log, "mut-cell-snap");

        if let Some(b) = log.blame.first_mut() {
            b.ts_ms += 1;
        }
        check_eq(&log, "mut-blame-ts");
    }

    #[test]
    fn single_pass_audit_save_parity_fresh_delta_rebuild_tamper_and_clean_copy() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("single-pass-audit.xlsx");
        let kp = generate_keypair().unwrap();
        let alice = test_author("张三", &kp);

        // 1. Fresh direct save (`write_direct`) with audit folded into single ZIP pass.
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(100.0), formula: None });
        wb.sheets[0].set(0, 1, Cell { value: Value::Text("凭证A".into()), formula: None });
        let mut log = AuditLog::enable(&wb, alice.clone(), &kp, 1_700_000_000_000).unwrap();
        log.strict_tamper_alert = true;
        wb.audit.log = Some(Arc::new(log));

        let r1 = crate::xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
        assert!(!r1.used_cell_delta);
        assert!(crate::fixups::read_part_file(&path, AUDIT_CUSTOM_XML_PART).is_some());
        assert!(crate::fixups::read_part_file(&path, AUDIT_CUSTOM_XML_PROPS_PART).is_some());
        assert!(crate::fixups::read_part_file(&path, AUDIT_CUSTOM_XML_RELS_PART).is_some());
        let custom_props = String::from_utf8(
            crate::fixups::read_part_file(&path, "docProps/custom.xml").unwrap(),
        )
        .unwrap();
        assert!(custom_props.contains(AUDIT_CUSTOM_PROP_NAME));

        let mut loaded = crate::xlsx::load(&path).unwrap();
        let v1 = verify_workbook_audit(&loaded).expect("fresh audited workbook must verify");
        assert_eq!(v1.severity, AuditSeverity::Verified);
        assert_eq!(v1.head_seq, 1);

        // Inject a third-party custom property into `docProps/custom.xml` AND simulate Excel
        // renaming `customXml/cellanAudit.xml` -> `customXml/item1.xml`.
        let extra_custom = custom_props.replacen(
            "</Properties>",
            "<property fmtid=\"{D5CDD505-2E9C-101B-9397-08002B2CF9AE}\" pid=\"9\" name=\"ClientTag\"><vt:lpwstr>KeepMe</vt:lpwstr></property></Properties>",
            1,
        );
        let audit_bytes = crate::fixups::read_part_file(&path, AUDIT_CUSTOM_XML_PART).unwrap();
        let props_bytes = crate::fixups::read_part_file(&path, AUDIT_CUSTOM_XML_PROPS_PART).unwrap();
        let item1_rels = b"<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?><Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/customXmlProps\" Target=\"itemProps1.xml\"/></Relationships>".to_vec();
        crate::patch::begin_stage_for(&path);
        let _ = crate::patch::remove_entry(&path, AUDIT_CUSTOM_XML_PART);
        let _ = crate::patch::remove_entry(&path, AUDIT_CUSTOM_XML_PROPS_PART);
        let _ = crate::patch::remove_entry(&path, AUDIT_CUSTOM_XML_RELS_PART);
        crate::fixups::write_parts(
            &path,
            &[
                ("docProps/custom.xml".into(), extra_custom.into_bytes()),
                ("customXml/item1.xml".into(), audit_bytes),
                ("customXml/itemProps1.xml".into(), props_bytes),
                ("customXml/_rels/item1.xml.rels".into(), item1_rels),
            ],
        )
        .unwrap();
        crate::patch::commit_stage(&path).unwrap();

        // 2. Single-pass delta save (`write_delta_core`) after edit + commit.
        loaded = crate::xlsx::load(&path).unwrap();
        assert_eq!(verify_workbook_audit(&loaded).unwrap().severity, AuditSeverity::Verified);
        let base_snap = loaded.clone();
        loaded.sheets[0].set(0, 0, Cell { value: Value::Number(250.0), formula: None });
        let diff = compute_net_diff(&base_snap, &loaded, &alice, &HashMap::new(), &[]);
        let mut log_arc = loaded.audit.log.take().unwrap();
        Arc::make_mut(&mut log_arc)
            .append_commit(&loaded, alice.clone(), &kp, "增量修改", &diff, &[], None, 1_700_000_020_000)
            .unwrap();
        loaded.audit.log = Some(log_arc);
        let r2 = crate::xlsx::save_atomic_with_receipt(&path, &loaded).unwrap();
        assert!(r2.used_cell_delta, "audited edit must stay on single-pass delta save");
        assert!(
            crate::fixups::read_part_file(&path, "customXml/item1.xml").is_none(),
            "Excel-renamed old customXml/item1.xml must be cleaned up during single-pass delta"
        );
        assert!(crate::fixups::read_part_file(&path, AUDIT_CUSTOM_XML_PART).is_some());
        let custom_after_delta = String::from_utf8(
            crate::fixups::read_part_file(&path, "docProps/custom.xml").unwrap(),
        )
        .unwrap();
        assert!(custom_after_delta.contains("ClientTag") && custom_after_delta.contains("KeepMe"));

        let mut loaded2 = crate::xlsx::load(&path).unwrap();
        let v2 = verify_workbook_audit(&loaded2).unwrap();
        assert_eq!(v2.severity, AuditSeverity::Verified);
        assert_eq!(v2.head_seq, 2);

        // 3. Single-pass rebuild save (`rebuild_from_base`, triggered by adding a sheet).
        let base_snap2 = loaded2.clone();
        let mut s2 = crate::model::Sheet::new("Sheet2");
        s2.set(0, 0, Cell { value: Value::Number(99.0), formula: None });
        loaded2.sheets.push(s2);
        let diff2 = compute_net_diff(&base_snap2, &loaded2, &alice, &HashMap::new(), &[]);
        let mut log_arc2 = loaded2.audit.log.take().unwrap();
        Arc::make_mut(&mut log_arc2)
            .append_commit(&loaded2, alice.clone(), &kp, "新增工作表", &diff2, &[], None, 1_700_000_040_000)
            .unwrap();
        loaded2.audit.log = Some(log_arc2);
        crate::xlsx::save_atomic_with_receipt(&path, &loaded2).unwrap();
        let loaded3 = crate::xlsx::load(&path).unwrap();
        let v3 = verify_workbook_audit(&loaded3).unwrap();
        assert_eq!(v3.severity, AuditSeverity::Verified);
        assert_eq!(v3.head_seq, 3);

        // 4. Tamper detection: alter a cell in the ZIP without updating the audit log.
        let tampered_path = dir.path().join("tampered.xlsx");
        std::fs::copy(&path, &tampered_path).unwrap();
        let s1_xml = String::from_utf8(
            crate::fixups::read_part_file(&tampered_path, "xl/worksheets/sheet1.xml").unwrap(),
        )
        .unwrap();
        let hacked_xml = s1_xml.replacen("<v>250</v>", "<v>999</v>", 1);
        assert_ne!(s1_xml, hacked_xml);
        crate::fixups::write_parts(
            &tampered_path,
            &[("xl/worksheets/sheet1.xml".into(), hacked_xml.into_bytes())],
        )
        .unwrap();
        let tampered_wb = crate::xlsx::load(&tampered_path).unwrap();
        let vt = verify_workbook_audit(&tampered_wb).unwrap();
        assert_eq!(vt.severity, AuditSeverity::Tampered);

        // 5. Stripped-audit detection: delete `customXml/cellanAudit.xml` leaving `_sc_audit_meta`.
        let stripped_path = dir.path().join("stripped.xlsx");
        std::fs::copy(&path, &stripped_path).unwrap();
        crate::patch::begin_stage_for(&stripped_path);
        let _ = crate::patch::remove_entry(&stripped_path, AUDIT_CUSTOM_XML_PART);
        crate::patch::commit_stage(&stripped_path).unwrap();
        let stripped_wb = crate::xlsx::load(&stripped_path).unwrap();
        let vs = verify_workbook_audit(&stripped_wb).unwrap();
        assert_eq!(vs.severity, AuditSeverity::Tampered);
        assert!(vs.issues.iter().any(|i| i.kind == AuditIssueKind::AuditStripped));

        // 6. `save_clean_copy`: strips all audit parts & `_sc_audit_meta`, preserves `ClientTag`.
        let clean_path = dir.path().join("clean-copy.xlsx");
        save_clean_copy(&clean_path, &loaded3).unwrap();
        assert!(crate::fixups::read_part_file(&clean_path, AUDIT_CUSTOM_XML_PART).is_none());
        assert!(crate::fixups::read_part_file(&clean_path, AUDIT_CUSTOM_XML_PROPS_PART).is_none());
        let clean_custom = String::from_utf8(
            crate::fixups::read_part_file(&clean_path, "docProps/custom.xml").unwrap(),
        )
        .unwrap();
        assert!(!clean_custom.contains(AUDIT_CUSTOM_PROP_NAME));
        assert!(clean_custom.contains("ClientTag") && clean_custom.contains("KeepMe"));
        let clean_wb = crate::xlsx::load(&clean_path).unwrap();
        assert!(verify_workbook_audit(&clean_wb).is_none());
    }

    #[test]
    fn non_self_closing_rels_and_overrides_preserve_root_and_siblings() {
        let rels = concat!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#,
            r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">"#,
            r#"<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/customXml" Target="../customXml/cellanAudit.xml"></Relationship>"#,
            r#"<Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"></Relationship>"#,
            r#"</Relationships>"#,
        );
        let updated = remove_workbook_rel_by_target_xml(rels, "customXml/cellanAudit.xml").unwrap();
        let doc = roxmltree::Document::parse(&updated).expect("updated rels must be well-formed");
        assert_eq!(doc.root_element().tag_name().name(), "Relationships");
        assert!(!updated.contains("cellanAudit.xml"), "{updated}");
        assert!(updated.contains("worksheets/sheet1.xml"), "{updated}");

        let root_rels = concat!(
            r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">"#,
            r#"<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/custom-properties" Target="docProps/custom.xml"></Relationship>"#,
            r#"<Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"></Relationship>"#,
            r#"</Relationships>"#,
        );
        let updated_root = remove_root_custom_props_rel_xml(root_rels).unwrap();
        roxmltree::Document::parse(&updated_root).expect("updated root rels must be well-formed");
        assert!(!updated_root.contains("docProps/custom.xml"), "{updated_root}");
        assert!(updated_root.contains("xl/workbook.xml"), "{updated_root}");

        let ct = concat!(
            r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">"#,
            r#"<Override PartName="/customXml/cellanAudit.xml" ContentType="application/xml"></Override>"#,
            r#"<Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"></Override>"#,
            r#"</Types>"#,
        );
        let updated_ct = remove_content_type_override_xml(ct, "/customXml/cellanAudit.xml").unwrap();
        roxmltree::Document::parse(&updated_ct).expect("updated [Content_Types].xml must be well-formed");
        assert!(!updated_ct.contains("cellanAudit.xml"), "{updated_ct}");
        assert!(updated_ct.contains("/xl/workbook.xml"), "{updated_ct}");
    }

    #[test]
    fn audit_log_clone_shares_commit_and_cold_archive_arcs() {
        let kp = generate_keypair().unwrap();
        let alice = test_author("张三", &kp);
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(1.0), formula: None });
        let mut log = AuditLog::enable(&wb, alice.clone(), &kp, 1_700_000_000_000).unwrap();
        log.max_detailed_commits = 4;

        for step in 1..=6u32 {
            let base = wb.clone();
            wb.sheets[0].set(step, 0, Cell { value: Value::Number(step as f64), formula: None });
            let diff = compute_net_diff(&base, &wb, &alice, &HashMap::new(), &[]);
            log.append_commit(
                &wb,
                alice.clone(),
                &kp,
                "保存",
                &diff,
                &[],
                None,
                1_700_000_000_000 + step as u64 * 1000,
            )
            .unwrap();
        }
        assert!(!log.rollups.is_empty(), "must compact into at least one rollup");
        let arch_before = log.last_compacted.as_ref().expect("compaction must populate last_compacted");
        let cloned = log.clone();
        assert_eq!(cloned.commits.len(), log.commits.len());
        for (a, b) in log.commits.iter().zip(cloned.commits.iter()) {
            assert!(Arc::ptr_eq(a, b), "AuditLog::clone must share Arc<AuditCommit> entries");
        }
        let arch_cloned = cloned.last_compacted.as_ref().expect("cloned log must retain last_compacted");
        assert!(
            Arc::ptr_eq(arch_before, arch_cloned),
            "AuditLog::clone must share Option<Arc<AuditColdArchive>>"
        );
        // Compact binary and cold archive JSON roundtrip must remain identical.
        let bytes = log.encode_compact_bytes().unwrap();
        let decoded = AuditLog::decode_compact_bytes(&bytes).unwrap();
        assert_eq!(decoded.commits, log.commits);
        let arch_json = serde_json::to_vec(arch_before.as_ref()).unwrap();
        let decoded_arch: AuditColdArchive = serde_json::from_slice(&arch_json).unwrap();
        assert!(log.verify_cold_archive(&decoded_arch).valid);
    }

    #[test]
    fn compact_over_count_skips_pre_fold_encode_and_sealed_arc_skips_key_scan() {
        let kp = generate_keypair().unwrap();
        let alice = test_author("张三", &kp);
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(1.0), formula: None });
        let mut log = AuditLog::enable(&wb, alice.clone(), &kp, 1_700_000_000_000).unwrap();
        log.max_detailed_commits = 4;

        // Bring commits right to max_detailed_commits = 4.
        for step in 1..=3u32 {
            let base = wb.clone();
            wb.sheets[0].set(step, 0, Cell { value: Value::Number(step as f64), formula: None });
            let diff = compute_net_diff(&base, &wb, &alice, &HashMap::new(), &[]);
            log.append_commit(
                &wb,
                alice.clone(),
                &kp,
                "保存",
                &diff,
                &[],
                None,
                1_700_000_000_000 + step as u64 * 1000,
            )
            .unwrap();
        }
        assert_eq!(log.commits.len(), 4);

        // Next commit triggers over_count (5 > 4): must fold BEFORE compressing, so only ONE
        // DEFLATE encode runs (the post-fold size check) and ZERO linear compact_cache_key scans.
        let base = wb.clone();
        wb.sheets[0].set(4, 0, Cell { value: Value::Number(4.0), formula: None });
        let diff = compute_net_diff(&base, &wb, &alice, &HashMap::new(), &[]);
        let enc_before = COMPACT_ENCODE_CALLS.with(|c| c.get());
        let scan_before = COMPACT_KEY_SCAN_CALLS.with(|c| c.get());
        log.append_commit(&wb, alice, &kp, "保存", &diff, &[], None, 1_700_000_005_000)
            .unwrap();
        let enc_after_compact = COMPACT_ENCODE_CALLS.with(|c| c.get());
        let scan_after_compact = COMPACT_KEY_SCAN_CALLS.with(|c| c.get());
        assert_eq!(log.rollups.len(), 1);
        assert_eq!(
            enc_after_compact - enc_before,
            1,
            "over_count compaction must fold before encoding (1 encode instead of 2)"
        );
        assert_eq!(
            scan_after_compact - scan_before,
            0,
            "compact_if_needed must not run linear compact_cache_key scan"
        );

        // Sealing into Arc<AuditLog> reuses the post-fold compressed bytes across encode_base64,
        // encoded_compact_len, and encode_compact_bytes with 0 re-encodes and 0 key scans.
        let shared = log.into_shared();
        let b64 = shared.encode_base64().unwrap();
        let len = shared.encoded_compact_len().unwrap();
        let raw = shared.encode_compact_bytes().unwrap();
        assert_eq!(len, raw.len());
        assert_eq!(
            COMPACT_ENCODE_CALLS.with(|c| c.get()),
            enc_after_compact,
            "sealed Arc<AuditLog> must hit epoch cache without re-encoding"
        );
        assert_eq!(
            COMPACT_KEY_SCAN_CALLS.with(|c| c.get()),
            scan_after_compact,
            "sealed Arc<AuditLog> must validate by epoch without scanning commits/blame"
        );
        let decoded = AuditLog::decode_base64(&b64).unwrap();
        assert_eq!(decoded.commits, shared.commits);
        assert_eq!(decoded.rollups, shared.rollups);
        assert_eq!(decoded.blame, shared.blame);
        assert!(decoded.last_compacted.is_none());
    }

    #[test]
    fn workbook_state_hash_v2_page_merkle_cache_reuses_unchanged_pages_and_verifies_v1_legacy() {
        let mut wb = Workbook::new_blank();
        {
            let sh = wb.sheet_mut(0);
            for p in 0..40u32 {
                let r = p * 256 + 3;
                sh.set(r, 0, Cell { value: Value::Number(p as f64 * 10.0), formula: None });
                sh.set(r, 1, Cell { value: Value::Text(format!("p-{p}").into()), formula: None });
            }
        }

        // 1. Cold hash computes all 40 pages.
        let m1 = std::sync::atomic::AtomicUsize::new(0);
        let h1 = workbook_state_hash_v2_inner(&wb, Some(&m1));
        assert!(is_v2_state_hash(&h1));
        assert_eq!(m1.load(std::sync::atomic::Ordering::Relaxed), 40);

        // 2. Single-cell edit on page 5 invalidates ONLY page 5 (1 page serialized, 39 reused!).
        let baseline = wb.clone();
        wb.sheets[0].set(5 * 256 + 3, 0, Cell { value: Value::Number(9999.0), formula: None });
        let m2 = std::sync::atomic::AtomicUsize::new(0);
        let h2 = workbook_state_hash_v2_inner(&wb, Some(&m2));
        assert_ne!(h1, h2);
        assert_eq!(
            m2.load(std::sync::atomic::Ordering::Relaxed),
            1,
            "single-cell edit must serialize only the 1 dirty page"
        );

        // 3. Untouched CoW baseline clone shares page caches (0 misses even on state_hash_cache miss).
        let mut baseline_copy = baseline.clone();
        baseline_copy.sheets[0].name = "RenamedSheet".into(); // bypass top-level state_hash_cache
        let m_base = std::sync::atomic::AtomicUsize::new(0);
        let _ = workbook_state_hash_v2_inner(&baseline_copy, Some(&m_base));
        assert_eq!(
            m_base.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "metadata-only rename must reuse all 40 cached page digests"
        );

        // 4. Empty-page canonical invariance: setting and clearing a distant page restores h2.
        wb.sheets[0].set(55 * 256, 0, Cell { value: Value::Text("tmp".into()), formula: None });
        assert_ne!(workbook_state_hash(&wb), h2);
        wb.sheets[0].set(55 * 256, 0, Cell { value: Value::Text("".into()), formula: None });
        assert_eq!(workbook_state_hash(&wb), h2, "empty-text page must hash identically to absent page");

        // 5. Save and reload .xlsx produces the exact same V2 state hash.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v2-merkle.xlsx");
        crate::xlsx::save_atomic(&path, &wb).unwrap();
        let reloaded = crate::xlsx::load(&path).unwrap();
        assert_eq!(workbook_state_hash(&reloaded), h2);

        // 6. Legacy V1 AuditLog verifies cleanly and still catches tampering.
        let kp = generate_keypair().unwrap();
        let alice = test_author("张三", &kp);
        let mut v1_log = AuditLog::enable(&wb, alice.clone(), &kp, 1_700_000_000_000).unwrap();
        let v1_hash = workbook_state_hash_v1(&wb);
        assert!(!is_v2_state_hash(&v1_hash));
        {
            let c0 = Arc::make_mut(&mut v1_log.commits[0]);
            c0.state_hash = v1_hash.clone();
            let digest = c0.compute_hash(&v1_log.doc_id);
            c0.commit_hash = hex_encode(&digest);
            c0.sig_hex = kp.sign_digest(&digest).unwrap();
        }
        assert!(workbook_state_hash_matches(&wb, &v1_hash));
        let v_ok = v1_log.verify_against_workbook(&wb);
        assert_eq!(v_ok.severity, AuditSeverity::Verified, "{:?}", v_ok.issues);
        assert_eq!(v_ok.current_state_hash, v1_hash);

        let mut tampered_wb = wb.clone();
        tampered_wb.sheets[0].set(0 * 256 + 3, 0, Cell { value: Value::Number(12345.0), formula: None });
        assert!(!workbook_state_hash_matches(&tampered_wb, &v1_hash));
        let v_bad = v1_log.verify_against_workbook(&tampered_wb);
        assert!(v_bad.issues.iter().any(|i| i.kind == AuditIssueKind::ExternalModification));

        // 7. Page shift (insert 256 rows -> moves Arc<Page> verbatim to pi+1) invalidates cached pi.
        let mut shifted = wb.clone();
        let mut cleared = crate::model::CellJournal::default();
        shifted.sheets[0].cells.remap_axis(true, 0, |r| r.checked_add(256), &mut cleared);
        let h_shifted_cached = workbook_state_hash(&shifted);
        let dir2 = tempfile::tempdir().unwrap();
        let path2 = dir2.path().join("v2-shifted.xlsx");
        crate::xlsx::save_atomic(&path2, &shifted).unwrap();
        let reloaded_shifted = crate::xlsx::load(&path2).unwrap();
        assert_eq!(h_shifted_cached, workbook_state_hash(&reloaded_shifted));
    }
}
