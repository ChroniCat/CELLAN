//! Office 打开密码：同时支持 ECMA-376 Standard（Excel 2007，AES-128/192/256-ECB + SHA-1）
//! 与 ECMA-376 Agile（Excel 2010/2013/2016/365，AES-128/192/256-CBC + SHA-1/256/384/512 + HMAC 完整性校验）。
//!
//! 文件是 CFB 容器，两个流：`EncryptionInfo`（版本头 + 二进制 Standard 头或 Agile XML）和
//! `EncryptedPackage`（8 字节明文长度 + 分段密文）。

#[path = "crypto_biff.rs"]
pub(crate) mod biff;
use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;
use sha2::{Digest, Sha256, Sha384, Sha512};
use std::io::{Read, Seek, Write};
use std::path::Path;

const BLOCK_VERIFIER_INPUT: [u8; 8] = [0xFE, 0xA7, 0xD2, 0x76, 0x3B, 0x4B, 0x9E, 0x79];
const BLOCK_VERIFIER_HASH: [u8; 8] = [0xD7, 0xAA, 0x0F, 0x6D, 0x30, 0x61, 0x34, 0x4E];
const BLOCK_KEY_VALUE: [u8; 8] = [0x14, 0x6E, 0x0B, 0xE7, 0xAB, 0xAC, 0xD0, 0xD6];
const BLOCK_HMAC_KEY: [u8; 8] = [0x5F, 0xB2, 0xAD, 0x01, 0x0C, 0xB9, 0xE1, 0xF6];
const BLOCK_HMAC_VALUE: [u8; 8] = [0xA0, 0x67, 0x7F, 0x02, 0xB2, 0x2C, 0x84, 0x33];
const SEGMENT: usize = 4096;
const SPIN: u32 = 100_000;

/// Excel 强加密要求 CFB 里有 \x06DataSpaces 结构；这些字节是 Excel 写出的固定模板
const DS_VERSION: &str = "PAAAAE0AaQBjAHIAbwBzAG8AZgB0AC4AQwBvAG4AdABhAGkAbgBlAHIALgBEAGEAdABhAFMAcABhAGMAZQBzAAEAAAABAAAAAQAAAA==";
const DS_MAP: &str = "CAAAAAEAAABoAAAAAQAAAAAAAAAgAAAARQBuAGMAcgB5AHAAdABlAGQAUABhAGMAawBhAGcAZQAyAAAAUwB0AHIAbwBuAGcARQBuAGMAcgB5AHAAdABpAG8AbgBEAGEAdABhAFMAcABhAGMAZQAAAA==";
const DS_STRONG: &str = "CAAAAAEAAAAyAAAAUwB0AHIAbwBuAGcARQBuAGMAcgB5AHAAdABpAG8AbgBUAHIAYQBuAHMAZgBvAHIAbQAAAA==";
const DS_PRIMARY: &str = "WAAAAAEAAABMAAAAewBGAEYAOQBBADMARgAwADMALQA1ADYARQBGAC0ANAA2ADEAMwAtAEIARABEADUALQA1AEEANAAxAEMAMQBEADAANwAyADQANgB9AE4AAABNAGkAYwByAG8AcwBvAGYAdAAuAEMAbwBuAHQAYQBpAG4AZQByAC4ARQBuAGMAcgB5AHAAdABpAG8AbgBUAHIAYQBuAHMAZgBvAHIAbQAAAAEAAAABAAAAAQAAAAAAAAAAAAAAAAAAAAQAAAA=";

/// Overwrite sensitive key material with zeros using volatile stores + a compiler fence
/// so the optimizer cannot elide clearing before drop.
#[inline(never)]
fn zeroize_bytes(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        // SAFETY: `b` is a valid, aligned, exclusively borrowed `&mut u8`.
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

#[inline]
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

struct ZeroizingArray<const N: usize>([u8; N]);

impl<const N: usize> ZeroizingArray<N> {
    fn new(bytes: [u8; N]) -> Self {
        Self(bytes)
    }

    fn as_slice(&self) -> &[u8] {
        &self.0
    }
}

impl<const N: usize> Drop for ZeroizingArray<N> {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.0);
    }
}

struct ZeroizingVec(Vec<u8>);

impl ZeroizingVec {
    fn new(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }

    fn as_slice(&self) -> &[u8] {
        &self.0
    }
}

impl Drop for ZeroizingVec {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.0);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KdfKind {
    Agile(HashAlg),
    StandardSha1,
}

struct CachedDecryptKdf {
    kind: KdfKind,
    salt: ZeroizingVec,
    spin: u32,
    pw_tag: ZeroizingArray<64>,
    h_final: ZeroizingVec,
}

struct CachedEncryptKdf {
    target_scope: std::path::PathBuf,
    spin: u32,
    pw_tag: ZeroizingArray<64>,
    salt: ZeroizingArray<16>,
    h_final: ZeroizingArray<64>,
    enc_verifier: Vec<u8>,
    enc_hash: Vec<u8>,
}

struct DerivedKeyCacheInner {
    decrypt: Option<CachedDecryptKdf>,
    encrypt: Option<CachedEncryptKdf>,
}

/// In-memory derived KDF key cache scoped to a single workbook session and password.
///
/// - Never persists derived keys or plaintext to disk.
/// - Binds passwords using a per-document random 32-byte pepper (no plaintext password stored).
/// - Encrypt entries are additionally scoped to the canonical logical target path and spin count;
///   every save still generates a fresh random DEK (`key`), `salt_pkg`, and `hmac_key`.
/// - Zeroizes all cached key material on eviction, password change, `clear()`, or `Drop`.
pub(crate) struct DerivedKeyCache {
    pepper: ZeroizingArray<32>,
    inner: std::sync::Mutex<DerivedKeyCacheInner>,
    #[cfg(test)]
    kdf_hits: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    kdf_misses: std::sync::atomic::AtomicUsize,
}

impl std::fmt::Debug for DerivedKeyCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DerivedKeyCache")
            .field("pepper", &"<redacted>")
            .finish()
    }
}

impl Default for DerivedKeyCache {
    fn default() -> Self {
        Self::new()
    }
}

impl DerivedKeyCache {
    pub(crate) fn new() -> Self {
        let mut pepper = [0u8; 32];
        if getrandom::fill(&mut pepper).is_err() {
            static FALLBACK_SEQ: std::sync::atomic::AtomicU64 =
                std::sync::atomic::AtomicU64::new(1);
            let seq = FALLBACK_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let mut d = Sha256::new();
            d.update(seq.to_le_bytes());
            d.update(std::process::id().to_le_bytes());
            d.update((&pepper as *const [u8; 32] as usize).to_le_bytes());
            pepper = d.finalize().into();
        }
        Self {
            pepper: ZeroizingArray::new(pepper),
            inner: std::sync::Mutex::new(DerivedKeyCacheInner {
                decrypt: None,
                encrypt: None,
            }),
            #[cfg(test)]
            kdf_hits: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            kdf_misses: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    fn pw_tag(&self, password: &str) -> ZeroizingArray<64> {
        let mut d = Sha512::new();
        d.update(self.pepper.as_slice());
        d.update(b"\0cellan-derived-kdf-pw\0");
        d.update(password.as_bytes());
        ZeroizingArray::new(d.finalize().into())
    }

    fn record_hit(&self) {
        #[cfg(test)]
        self.kdf_hits
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    fn record_miss(&self) {
        #[cfg(test)]
        self.kdf_misses
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(crate) fn kdf_stats(&self) -> (usize, usize) {
        (
            self.kdf_hits.load(std::sync::atomic::Ordering::Relaxed),
            self.kdf_misses.load(std::sync::atomic::Ordering::Relaxed),
        )
    }

    #[cfg(test)]
    pub(crate) fn reset_kdf_stats(&self) {
        self.kdf_hits.store(0, std::sync::atomic::Ordering::Relaxed);
        self.kdf_misses
            .store(0, std::sync::atomic::Ordering::Relaxed);
    }

    fn lookup_decrypt(
        &self,
        kind: KdfKind,
        salt: &[u8],
        spin: u32,
        password: &str,
    ) -> Option<ZeroizingVec> {
        let tag = self.pw_tag(password);
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.decrypt.as_ref()?;
        if entry.kind == kind
            && entry.spin == spin
            && entry.salt.as_slice() == salt
            && ct_eq(entry.pw_tag.as_slice(), tag.as_slice())
        {
            self.record_hit();
            Some(ZeroizingVec::new(entry.h_final.as_slice().to_vec()))
        } else {
            None
        }
    }

    fn store_decrypt(
        &self,
        kind: KdfKind,
        salt: &[u8],
        spin: u32,
        password: &str,
        h_final: &[u8],
    ) {
        let tag = self.pw_tag(password);
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.decrypt = Some(CachedDecryptKdf {
            kind,
            salt: ZeroizingVec::new(salt.to_vec()),
            spin,
            pw_tag: tag,
            h_final: ZeroizingVec::new(h_final.to_vec()),
        });
    }

    fn lookup_encrypt(
        &self,
        target_scope: &Path,
        spin: u32,
        password: &str,
    ) -> Option<(ZeroizingArray<16>, ZeroizingArray<64>, Vec<u8>, Vec<u8>)> {
        let tag = self.pw_tag(password);
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.encrypt.as_ref()?;
        if entry.target_scope == target_scope
            && entry.spin == spin
            && ct_eq(entry.pw_tag.as_slice(), tag.as_slice())
        {
            self.record_hit();
            Some((
                ZeroizingArray::new(entry.salt.0),
                ZeroizingArray::new(entry.h_final.0),
                entry.enc_verifier.clone(),
                entry.enc_hash.clone(),
            ))
        } else {
            None
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn store_encrypt(
        &self,
        target_scope: std::path::PathBuf,
        spin: u32,
        password: &str,
        salt: [u8; 16],
        h_final: [u8; 64],
        enc_verifier: Vec<u8>,
        enc_hash: Vec<u8>,
    ) {
        let tag = self.pw_tag(password);
        let tag_dec = ZeroizingArray::new(tag.0);
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.encrypt = Some(CachedEncryptKdf {
            target_scope,
            spin,
            pw_tag: tag,
            salt: ZeroizingArray::new(salt),
            h_final: ZeroizingArray::new(h_final),
            enc_verifier,
            enc_hash,
        });
        // Bind the decrypt slot to the freshly written salt & password so the next save's
        // base-package decrypt skips KDF and any prior password's decrypt entry is zeroized.
        guard.decrypt = Some(CachedDecryptKdf {
            kind: KdfKind::Agile(HashAlg::Sha512),
            salt: ZeroizingVec::new(salt.to_vec()),
            spin,
            pw_tag: tag_dec,
            h_final: ZeroizingVec::new(h_final.to_vec()),
        });
    }

    pub(crate) fn clear(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.decrypt = None;
        guard.encrypt = None;
    }
}

fn normalize_target_scope(path: &Path) -> std::path::PathBuf {
    let resolved = if let Ok(canon) = path.canonicalize() {
        canon
    } else {
        let mut tail: Vec<std::ffi::OsString> = Vec::new();
        let mut cur = path;
        let base = loop {
            if let Ok(canon) = cur.canonicalize() {
                break Some(canon);
            }
            let Some(name) = cur.file_name() else {
                break None;
            };
            tail.push(name.to_os_string());
            match cur.parent() {
                Some(p) if !p.as_os_str().is_empty() => cur = p,
                _ => {
                    break Path::new(".").canonicalize().ok();
                }
            }
        };
        match base {
            Some(mut b) => {
                for seg in tail.into_iter().rev() {
                    b.push(seg);
                }
                b
            }
            None => path.to_path_buf(),
        }
    };
    #[cfg(windows)]
    {
        let s = resolved.to_string_lossy().replace('/', "\\");
        std::path::PathBuf::from(crate::path_norm::normalize_nfc(&s).to_lowercase())
    }
    #[cfg(not(windows))]
    {
        crate::path_norm::normalize_path_nfc(&resolved)
    }
}

/// 打开密码相关设置，跟着工作簿走，另存时继续加密。
#[derive(Clone)]
pub struct EncryptionSettings {
    pub password: String,
    pub spin: u32,
}

impl std::fmt::Debug for EncryptionSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EncryptionSettings")
            .field("password", &"<redacted>")
            .field("spin", &self.spin)
            .finish()
    }
}

impl EncryptionSettings {
    pub fn new(password: impl Into<String>) -> Self {
        Self { password: password.into(), spin: SPIN }
    }

    /// 用的是 Office 内置的默认密码。这种文件谁都能直接打开，不算设了打开密码。
    pub fn is_default(&self) -> bool {
        self.password == biff::DEFAULT_PASSWORD
    }
}

/// 文件没能打开，而且和密码或权限有关。其余失败（损坏、算法不支持）不归到这里，
/// 界面靠它决定要不要让用户再输一次密码。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenDenied {
    PasswordRequired,
    /// 问过用户，用户没有给
    NoPassword,
    WrongPassword,
    /// 企业权限管理（IRM）或敏感度标签，密码解不开
    RightsManaged,
}

impl std::fmt::Display for OpenDenied {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::PasswordRequired => "这个工作簿设置了打开密码（Office 加密），请提供打开密码",
            Self::NoPassword => "没有输入打开密码，未读取这个文件",
            Self::WrongPassword => "打开密码不正确",
            Self::RightsManaged => {
                "这个文件受企业权限管理（IRM）保护，CELLAN 打不开，也不是输入密码能解决的。\
                 请用有权限的账号在 Excel 里打开，另存为不受保护的副本"
            }
        })
    }
}

impl std::error::Error for OpenDenied {}

impl OpenDenied {
    pub fn of(error: &anyhow::Error) -> Option<Self> {
        error.downcast_ref::<Self>().copied()
    }
}

/// 只读取文件头前 `magic.len()` 字节做魔数判断，避免将上百 MB 的工作簿整包读入内存。
pub fn has_magic(path: &Path, magic: &[u8]) -> bool {
    if magic.is_empty() {
        return true;
    }
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let mut stack = [0u8; 16];
    if magic.len() <= stack.len() {
        let buf = &mut stack[..magic.len()];
        return f.read_exact(buf).is_ok() && buf == magic;
    }
    let mut buf = vec![0u8; magic.len()];
    f.read_exact(&mut buf).is_ok() && buf.as_slice() == magic
}

type CfbFile = cfb::CompoundFile<std::io::BufReader<std::fs::File>>;

fn open_cfb(path: &Path) -> Option<CfbFile> {
    if !has_magic(path, &[0xD0, 0xCF, 0x11, 0xE0]) {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    cfb::CompoundFile::open(std::io::BufReader::with_capacity(64 * 1024, file)).ok()
}

/// 打开时要不要用户输入密码。只读 CFB 头、目录和加密参数，不整包扫描。
/// 用 Office 默认密码加密的文件能直接打开，返回 `false`。
pub fn needs_password(path: &Path) -> bool {
    open_cfb(path).is_some_and(|mut cf| {
        biff::encrypted(&mut cf) || (is_ooxml_encrypted(&cf) && !opens_with_default(&mut cf))
    })
}

/// 磁盘上是不是密文，不管用户要不要输入密码。读写原文件字节前用它判断。
pub fn is_encrypted(path: &Path) -> bool {
    open_cfb(path).is_some_and(|mut cf| is_cfb_encrypted(&mut cf))
}

pub(crate) fn is_cfb_encrypted<R: Read + Seek>(cf: &mut cfb::CompoundFile<R>) -> bool {
    is_ooxml_encrypted(cf) || biff::encrypted(cf)
}

fn is_ooxml_encrypted<R: Read + Seek>(cf: &cfb::CompoundFile<R>) -> bool {
    cf.is_stream("EncryptedPackage") && cf.is_stream("EncryptionInfo")
}

/// 加了打开密码的 OOXML 带 `EncryptionInfo`；受权限管理的没有，密钥在企业服务器上。
/// 受权限管理的 `.xls` 正文另存在 `\tDRMContent`，`Workbook` 流里只有一页说明。
fn is_rights_managed<R: Read + Seek>(cf: &cfb::CompoundFile<R>) -> bool {
    cf.is_stream("\u{9}DRMContent")
        || (cf.is_stream("EncryptedPackage") && !cf.is_stream("EncryptionInfo"))
}

/// 能不能用 Office 默认密码打开。结果按加密参数记住，同一个文件只推导一次密钥。
fn opens_with_default<R: Read + Seek>(cf: &mut cfb::CompoundFile<R>) -> bool {
    const MAX_INFO: u64 = 1024 * 1024;
    const MAX_KNOWN: usize = 64;
    static KNOWN: std::sync::Mutex<Vec<([u8; 32], bool)>> = std::sync::Mutex::new(Vec::new());

    let mut info = Vec::new();
    let read = cf.open_stream("EncryptionInfo").and_then(|s| s.take(MAX_INFO).read_to_end(&mut info));
    if read.is_err() {
        return false;
    }
    let key: [u8; 32] = Sha256::digest(&info).into();
    let known = || KNOWN.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(&(_, opens)) = known().iter().find(|(k, _)| *k == key) {
        return opens;
    }
    let password = biff::DEFAULT_PASSWORD;
    let opens = if is_standard_encryption_info(&info) {
        verify_and_extract_standard_key(&info, password, None).is_ok()
    } else {
        // Office 自己写的迭代次数不超过 10 万。更大的不试，免得白等几秒。
        parse_info(&info).is_ok_and(|xml| xml.spin_count <= SPIN)
            && verify_and_extract_key(&info, password, None).is_ok()
    };
    let mut known = known();
    if known.len() >= MAX_KNOWN {
        known.remove(0);
    }
    known.push((key, opens));
    opens
}

/// 普通打开流程先问一次：能直接打开时返回默认密码，被权限挡住时返回错误。
pub(crate) fn default_password_for(path: &Path) -> Result<Option<&'static str>> {
    let Some(mut cf) = open_cfb(path) else { return Ok(None) };
    if is_rights_managed(&cf) {
        return Err(OpenDenied::RightsManaged.into());
    }
    let opens = is_ooxml_encrypted(&cf) && opens_with_default(&mut cf);
    Ok(opens.then_some(biff::DEFAULT_PASSWORD))
}

/// 字节是不是密文，含义同 [`is_encrypted`]。
pub fn is_encrypted_bytes(bytes: &[u8]) -> bool {
    if !bytes.starts_with(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1]) {
        return false;
    }
    if let Ok(mut cf) = cfb::CompoundFile::open(std::io::Cursor::new(bytes)) {
        return is_cfb_encrypted(&mut cf);
    }
    false
}

fn find_bytes(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn b64(v: &str) -> Result<Vec<u8>> {
    base64::engine::general_purpose::STANDARD
        .decode(v.trim())
        .with_context(|| "base64 解码失败")
}

fn attr<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    let pat = format!("{name}=\"");
    let i = xml.find(&pat)? + pat.len();
    let rest = &xml[i..];
    let q = rest.find('"')?;
    Some(&rest[..q])
}

/// 截取一个元素起始标签块（支持 `<tag .../>` 及 `<tag ...>...</tag>` 的开始标签），找不到返回 None
fn tag_block<'a>(xml: &'a str, start_tag: &str) -> Option<&'a str> {
    let i = xml.find(start_tag)?;
    let rest = &xml[i..];
    let end = rest.find('>').map(|e| e + 1)?;
    Some(&rest[..end])
}

fn utf16le(s: &str) -> Vec<u8> {
    s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect()
}

const SHA256_IV: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
    0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

const SHA384_IV: [u64; 8] = [
    0xcbbb9d5dc1059ed8,
    0x629a292a367cd507,
    0x9159015a3070dd17,
    0x152fecd8f70e5939,
    0x67332667ffc00b31,
    0x8eb44a8768581511,
    0xdb0c2e0d64f98fa7,
    0x47b5481dbefa4fa4,
];

const SHA512_IV: [u64; 8] = [
    0x6a09e667f3bcc908,
    0xbb67ae8584caa73b,
    0x3c6ef372fe94f82b,
    0xa54ff53a5f1d36f1,
    0x510e527fade682d1,
    0x9b05688c2b3e6c1f,
    0x1f83d9abfb41bd6b,
    0x5be0cd19137e2179,
];

const PARALLEL_THRESHOLD: usize = 64 * 1024;

/// 迭代哈希到 H_final（spinCount 次）。
///
/// 热循环每轮固定输入 68 字节 `LE32(i) || H_prev(64B)`，恰好装入单个 128 字节 SHA-512 块，
/// 直接调用 `sha2::block_api::compress512` 消除每轮 `Sha512::new()/update()/finalize()` 抽象与拷贝开销。
fn hash_final(password: &str, salt: &[u8], spin: u32) -> [u8; 64] {
    use sha2::block_api::compress512;
    let mut h = Sha512::new();
    h.update(salt);
    h.update(utf16le(password));
    let init: [u8; 64] = h.finalize().into();

    let mut block = [0u8; 128];
    block[4..68].copy_from_slice(&init);
    block[68] = 0x80;
    block[120..128].copy_from_slice(&(68u64 * 8).to_be_bytes());
    for i in 0..spin {
        block[0..4].copy_from_slice(&i.to_le_bytes());
        let mut st = SHA512_IV;
        compress512(&mut st, std::slice::from_ref(&block));
        for k in 0..8 {
            block[4 + k * 8..12 + k * 8].copy_from_slice(&st[k].to_be_bytes());
        }
    }
    let mut cur = [0u8; 64];
    cur.copy_from_slice(&block[4..68]);
    cur
}

/// key = SHA512(H_final || blockKey) 的前 key_bytes 字节
fn derive_key(h_final: &[u8; 64], block: &[u8; 8], key_bytes: usize) -> Vec<u8> {
    let mut d = Sha512::new();
    d.update(h_final);
    d.update(block);
    d.finalize()[..key_bytes].to_vec()
}

/// AES-256-CBC 解密（小载荷单次调用；不做 PKCS#7，Office 分段为零填充）
fn aes_cbc_decrypt(key: &[u8], iv: &[u8], data: &[u8]) -> Result<Vec<u8>> {
    use aes::cipher::KeyInit;
    if key.len() != 32 || iv.len() != 16 {
        bail!("AES 密钥/IV 长度不对");
    }
    let cipher = aes::Aes256::new_from_slice(key).map_err(|e| anyhow!("AES key: {e}"))?;
    let iv_arr: [u8; 16] = iv.try_into().unwrap();
    let padded = data.len().div_ceil(16) * 16;
    let mut out = vec![0u8; padded];
    decrypt_chunk_into(&cipher, &iv_arr, data, &mut out);
    Ok(out)
}

/// 复用已展开轮密钥的 `Aes256` 对一段（最多 4 KB）做批量 CBC 解密（利用 `decrypt_blocks` AES-NI 流水线）。
fn decrypt_chunk_into(cipher: &aes::Aes256, iv: &[u8; 16], src: &[u8], dst: &mut [u8]) {
    use aes::cipher::{Array, BlockCipherDecrypt};
    if src.is_empty() {
        return;
    }
    // 常规 4 KB 分段走栈缓冲零堆分配；若传入超过 4 KB 则按 4 KB 分批
    let mut prev = u128::from_ne_bytes(*iv);
    let mut off = 0usize;
    let mut blocks = [Array::default(); SEGMENT / 16];
    while off < src.len() {
        let take = (src.len() - off).min(SEGMENT);
        let chunk = &src[off..off + take];
        let full = take / 16;
        let rem = take % 16;
        let n_blocks = full + usize::from(rem != 0);
        for i in 0..full {
            blocks[i].as_mut_slice().copy_from_slice(&chunk[i * 16..(i + 1) * 16]);
        }
        if rem != 0 {
            let b = blocks[full].as_mut_slice();
            b[..rem].copy_from_slice(&chunk[full * 16..]);
            b[rem..].fill(0);
        }
        cipher.decrypt_blocks(&mut blocks[..n_blocks]);
        for i in 0..full {
            let ct = u128::from_ne_bytes(chunk[i * 16..(i + 1) * 16].try_into().unwrap());
            let pt = u128::from_ne_bytes(blocks[i].into()) ^ prev;
            dst[off + i * 16..off + (i + 1) * 16].copy_from_slice(&pt.to_ne_bytes());
            prev = ct;
        }
        if rem != 0 {
            let pt = u128::from_ne_bytes(blocks[full].into()) ^ prev;
            dst[off + full * 16..off + (full + 1) * 16].copy_from_slice(&pt.to_ne_bytes());
            let mut last_ct = [0u8; 16];
            last_ct[..rem].copy_from_slice(&chunk[full * 16..]);
            prev = u128::from_ne_bytes(last_ct);
        }
        off += take;
    }
}

/// 复用已展开轮密钥的 `Aes256` 对一段做零分配 CBC 加密（不足 16 字节尾部自动补 0）。
fn encrypt_chunk_into(cipher: &aes::Aes256, iv: &[u8; 16], src: &[u8], dst: &mut [u8]) {
    use aes::cipher::{Array, BlockCipherEncrypt};
    let full = src.len() / 16;
    let rem = src.len() % 16;
    let mut prev = u128::from_ne_bytes(*iv);
    for i in 0..full {
        let pt = u128::from_ne_bytes(src[i * 16..(i + 1) * 16].try_into().unwrap());
        let mut b = Array::from((pt ^ prev).to_ne_bytes());
        cipher.encrypt_block(&mut b);
        let ct: [u8; 16] = b.into();
        dst[i * 16..(i + 1) * 16].copy_from_slice(&ct);
        prev = u128::from_ne_bytes(ct);
    }
    if rem != 0 {
        let mut tail = [0u8; 16];
        tail[..rem].copy_from_slice(&src[full * 16..]);
        let pt = u128::from_ne_bytes(tail);
        let mut b = Array::from((pt ^ prev).to_ne_bytes());
        cipher.encrypt_block(&mut b);
        let ct: [u8; 16] = b.into();
        dst[full * 16..(full + 1) * 16].copy_from_slice(&ct);
    }
}

/// AES-256-CBC 加密（小载荷单次调用，数据需 16 字节对齐）
fn aes_cbc_encrypt(key: &[u8], iv: &[u8], data: &[u8]) -> Result<Vec<u8>> {
    use aes::cipher::KeyInit;
    if key.len() != 32 || iv.len() != 16 {
        bail!("AES 密钥/IV 长度不对");
    }
    if data.len() % 16 != 0 {
        bail!("AES 明文未按 16 字节对齐");
    }
    let cipher = aes::Aes256::new_from_slice(key).map_err(|e| anyhow!("AES key: {e}"))?;
    let iv_arr: [u8; 16] = iv.try_into().unwrap();
    let mut out = vec![0u8; data.len()];
    encrypt_chunk_into(&cipher, &iv_arr, data, &mut out);
    Ok(out)
}

/// HMAC-SHA512（RFC 2104）流式分块版：直接对 `header || chunks[0] || ...` 计算，避免额外整包拼接拷贝。
fn hmac_sha512_chunks(key: &[u8], header: &[u8], chunks: &[Vec<u8>]) -> [u8; 64] {
    let mut k = [0u8; 128];
    if key.len() > 128 {
        let mut d = Sha512::new();
        d.update(key);
        let h = d.finalize();
        k[..64].copy_from_slice(&h);
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; 128];
    let mut opad = [0x5cu8; 128];
    for i in 0..128 {
        ipad[i] ^= k[i];
        opad[i] ^= k[i];
    }
    let mut inner = Sha512::new();
    inner.update(ipad);
    inner.update(header);
    for c in chunks {
        inner.update(c);
    }
    let ih = inner.finalize();
    let mut outer = Sha512::new();
    outer.update(opad);
    outer.update(ih);
    outer.finalize().into()
}

/// HMAC-SHA512（RFC 2104），密钥按 128 字节块补齐
fn hmac_sha512(key: &[u8], msg: &[u8]) -> [u8; 64] {
    let mut k = [0u8; 128];
    if key.len() > 128 {
        let mut d = Sha512::new();
        d.update(key);
        let h = d.finalize();
        k[..64].copy_from_slice(&h);
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; 128];
    let mut opad = [0x5cu8; 128];
    for i in 0..128 {
        ipad[i] ^= k[i];
        opad[i] ^= k[i];
    }
    let mut inner = Sha512::new();
    inner.update(ipad);
    inner.update(msg);
    let ih = inner.finalize();
    let mut outer = Sha512::new();
    outer.update(opad);
    outer.update(ih);
    outer.finalize().into()
}

fn dataspaces_templates() -> &'static [(&'static str, Vec<u8>); 4] {
    static TEMPLATES: std::sync::OnceLock<[(&'static str, Vec<u8>); 4]> = std::sync::OnceLock::new();
    TEMPLATES.get_or_init(|| {
        let dec = |v: &str| b64(v).unwrap_or_default();
        [
            ("\u{6}DataSpaces/Version", dec(DS_VERSION)),
            ("\u{6}DataSpaces/DataSpaceMap", dec(DS_MAP)),
            (
                "\u{6}DataSpaces/DataSpaceInfo/StrongEncryptionDataSpace",
                dec(DS_STRONG),
            ),
            (
                "\u{6}DataSpaces/TransformInfo/StrongEncryptionTransform/\u{6}Primary",
                dec(DS_PRIMARY),
            ),
        ]
    })
}

struct SegmentIvGen<'a> {
    salt: &'a [u8],
    template: Option<[u8; 128]>,
}

impl<'a> SegmentIvGen<'a> {
    fn new(salt: &'a [u8]) -> Self {
        let template = if salt.len() <= 107 {
            let mut block = [0u8; 128];
            block[..salt.len()].copy_from_slice(salt);
            block[salt.len() + 4] = 0x80;
            let bit_len = ((salt.len() + 4) as u64) * 8;
            block[120..128].copy_from_slice(&bit_len.to_be_bytes());
            Some(block)
        } else {
            None
        };
        Self { salt, template }
    }

    #[inline]
    fn iv(&self, index: u32) -> [u8; 16] {
        if let Some(mut block) = self.template {
            let off = self.salt.len();
            block[off..off + 4].copy_from_slice(&index.to_le_bytes());
            let mut st = SHA512_IV;
            sha2::block_api::compress512(&mut st, std::slice::from_ref(&block));
            let mut iv = [0u8; 16];
            iv[..8].copy_from_slice(&st[0].to_be_bytes());
            iv[8..16].copy_from_slice(&st[1].to_be_bytes());
            iv
        } else {
            segment_iv(self.salt, index)
        }
    }
}

fn segment_iv(salt: &[u8], index: u32) -> [u8; 16] {
    let mut d = Sha512::new();
    d.update(salt);
    d.update(index.to_le_bytes());
    let h = d.finalize();
    let mut iv = [0u8; 16];
    iv.copy_from_slice(&h[..16]);
    iv
}

fn crypto_parallel_cap(requested: usize) -> usize {
    let max_pool = crate::formula::pool::max_workers();
    if crate::xlsx::is_autosave_budget() {
        let cap = crate::xlsx::autosave_worker_limit(2);
        if cap <= 1 || crate::parallel_budget::available_helpers() == 0 {
            1
        } else {
            requested.min(cap).min(max_pool).max(1)
        }
    } else {
        requested.min(max_pool).max(1)
    }
}

fn segment_workers(payload_len: usize, num_segments: usize) -> usize {
    if payload_len < PARALLEL_THRESHOLD || num_segments < 16 {
        return 1;
    }
    let avail = if crate::xlsx::is_autosave_budget() {
        crate::xlsx::autosave_worker_limit(2)
    } else {
        crate::formula::pool::max_workers()
    };
    avail.min(8).min(num_segments / 8).max(1)
}

/// 哈希算法枚举（兼容 Agile SHA1/SHA256/SHA384/SHA512 及 Standard SHA1）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HashAlg {
    Sha1,
    Sha256,
    Sha384,
    Sha512,
}

impl HashAlg {
    pub(crate) fn from_name(name: &str) -> Result<Self> {
        match name.trim().to_ascii_uppercase().as_str() {
            "SHA1" | "SHA-1" => Ok(Self::Sha1),
            "SHA256" | "SHA-256" => Ok(Self::Sha256),
            "SHA384" | "SHA-384" => Ok(Self::Sha384),
            "SHA512" | "SHA-512" => Ok(Self::Sha512),
            other => bail!("不支持的哈希算法 {other}"),
        }
    }

    fn digest_len(self) -> usize {
        match self {
            Self::Sha1 => 20,
            Self::Sha256 => 32,
            Self::Sha384 => 48,
            Self::Sha512 => 64,
        }
    }

    fn block_len(self) -> usize {
        match self {
            Self::Sha1 | Self::Sha256 => 64,
            Self::Sha384 | Self::Sha512 => 128,
        }
    }

    pub(crate) fn hash_slices(self, parts: &[&[u8]]) -> Vec<u8> {
        match self {
            Self::Sha1 => sha1_slices(parts).to_vec(),
            Self::Sha256 => {
                let mut d = Sha256::new();
                for p in parts {
                    d.update(p);
                }
                d.finalize().to_vec()
            }
            Self::Sha384 => {
                let mut d = Sha384::new();
                for p in parts {
                    d.update(p);
                }
                d.finalize().to_vec()
            }
            Self::Sha512 => {
                let mut d = Sha512::new();
                for p in parts {
                    d.update(p);
                }
                d.finalize().to_vec()
            }
        }
    }
}

#[inline]
fn sha1_compress_block(h: &mut [u32; 5], blk: &[u8; 64]) {
    let mut w = [0u32; 80];
    for i in 0..16 {
        w[i] = u32::from_be_bytes([
            blk[i * 4],
            blk[i * 4 + 1],
            blk[i * 4 + 2],
            blk[i * 4 + 3],
        ]);
    }
    for i in 16..80 {
        w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
    }
    let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
    for (i, &wi) in w.iter().enumerate() {
        let (f, k) = match i {
            0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
            20..=39 => (b ^ c ^ d, 0x6ED9EBA1u32),
            40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDCu32),
            _ => (b ^ c ^ d, 0xCA62C1D6u32),
        };
        let temp = a
            .rotate_left(5)
            .wrapping_add(f)
            .wrapping_add(e)
            .wrapping_add(k)
            .wrapping_add(wi);
        e = d;
        d = c;
        c = b.rotate_left(30);
        b = a;
        a = temp;
    }
    h[0] = h[0].wrapping_add(a);
    h[1] = h[1].wrapping_add(b);
    h[2] = h[2].wrapping_add(c);
    h[3] = h[3].wrapping_add(d);
    h[4] = h[4].wrapping_add(e);
}

/// 纯 Rust FIPS 180-4 SHA-1（离线构建零新增依赖，用于 Excel 2007 Standard 与 2010 Agile-SHA1 解密）。
fn sha1_slices(parts: &[&[u8]]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let total_len: u64 = parts.iter().map(|p| p.len() as u64).sum();
    let mut buf = [0u8; 64];
    let mut used = 0usize;
    for part in parts {
        let mut off = 0usize;
        while off < part.len() {
            let take = (64 - used).min(part.len() - off);
            buf[used..used + take].copy_from_slice(&part[off..off + take]);
            used += take;
            off += take;
            if used == 64 {
                sha1_compress_block(&mut h, &buf);
                used = 0;
            }
        }
    }
    buf[used] = 0x80;
    used += 1;
    if used > 56 {
        buf[used..].fill(0);
        sha1_compress_block(&mut h, &buf);
        used = 0;
    }
    buf[used..56].fill(0);
    buf[56..64].copy_from_slice(&(total_len * 8).to_be_bytes());
    sha1_compress_block(&mut h, &buf);
    let mut out = [0u8; 20];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn sha1_spin_kdf(init: [u8; 20], spin: u32) -> [u8; 20] {
    const SHA1_IV: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let mut block = [0u8; 64];
    block[4..24].copy_from_slice(&init);
    block[24] = 0x80;
    block[56..64].copy_from_slice(&(24u64 * 8).to_be_bytes());
    for i in 0..spin {
        block[0..4].copy_from_slice(&i.to_le_bytes());
        let mut st = SHA1_IV;
        sha1_compress_block(&mut st, &block);
        for k in 0..5 {
            block[4 + k * 4..8 + k * 4].copy_from_slice(&st[k].to_be_bytes());
        }
    }
    let mut out = [0u8; 20];
    out.copy_from_slice(&block[4..24]);
    out
}

/// 流式纯 Rust FIPS 180-4 SHA-1（用于 >64 MiB 分段流式 HMAC 校验）。
struct StreamingSha1 {
    h: [u32; 5],
    buf: [u8; 64],
    used: usize,
    total_len: u64,
}

impl StreamingSha1 {
    fn new() -> Self {
        Self {
            h: [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0],
            buf: [0u8; 64],
            used: 0,
            total_len: 0,
        }
    }

    fn update(&mut self, data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        let mut off = 0usize;
        while off < data.len() {
            let take = (64 - self.used).min(data.len() - off);
            self.buf[self.used..self.used + take].copy_from_slice(&data[off..off + take]);
            self.used += take;
            off += take;
            if self.used == 64 {
                sha1_compress_block(&mut self.h, &self.buf);
                self.used = 0;
            }
        }
    }

    fn finalize(mut self) -> [u8; 20] {
        self.buf[self.used] = 0x80;
        self.used += 1;
        if self.used > 56 {
            self.buf[self.used..].fill(0);
            sha1_compress_block(&mut self.h, &self.buf);
            self.used = 0;
        }
        self.buf[self.used..56].fill(0);
        self.buf[56..64].copy_from_slice(&(self.total_len * 8).to_be_bytes());
        sha1_compress_block(&mut self.h, &self.buf);
        let mut out = [0u8; 20];
        for (i, word) in self.h.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }
}

enum StreamingHasher {
    Sha1(StreamingSha1),
    Sha256(Sha256),
    Sha384(Sha384),
    Sha512(Sha512),
}

impl StreamingHasher {
    fn new(alg: HashAlg) -> Self {
        match alg {
            HashAlg::Sha1 => Self::Sha1(StreamingSha1::new()),
            HashAlg::Sha256 => Self::Sha256(Sha256::new()),
            HashAlg::Sha384 => Self::Sha384(Sha384::new()),
            HashAlg::Sha512 => Self::Sha512(Sha512::new()),
        }
    }

    fn update(&mut self, data: &[u8]) {
        match self {
            Self::Sha1(h) => h.update(data),
            Self::Sha256(h) => h.update(data),
            Self::Sha384(h) => h.update(data),
            Self::Sha512(h) => h.update(data),
        }
    }

    fn finalize(self) -> Vec<u8> {
        match self {
            Self::Sha1(h) => h.finalize().to_vec(),
            Self::Sha256(h) => h.finalize().to_vec(),
            Self::Sha384(h) => h.finalize().to_vec(),
            Self::Sha512(h) => h.finalize().to_vec(),
        }
    }
}

struct StreamingHmac {
    alg: HashAlg,
    opad: ZeroizingVec,
    inner: StreamingHasher,
}

impl StreamingHmac {
    fn new(alg: HashAlg, key: &[u8]) -> Self {
        let bl = alg.block_len();
        let mut k = ZeroizingVec::new(vec![0u8; bl]);
        if key.len() > bl {
            let h = alg.hash_slices(&[key]);
            k.0[..h.len()].copy_from_slice(&h);
        } else {
            k.0[..key.len()].copy_from_slice(key);
        }
        let mut ipad = ZeroizingVec::new(vec![0x36u8; bl]);
        let mut opad = ZeroizingVec::new(vec![0x5cu8; bl]);
        for i in 0..bl {
            ipad.0[i] ^= k.0[i];
            opad.0[i] ^= k.0[i];
        }
        let mut inner = StreamingHasher::new(alg);
        inner.update(ipad.as_slice());
        Self { alg, opad, inner }
    }

    fn update(&mut self, data: &[u8]) {
        self.inner.update(data);
    }

    fn finalize(self) -> Vec<u8> {
        let ih = self.inner.finalize();
        let mut outer = StreamingHasher::new(self.alg);
        outer.update(self.opad.as_slice());
        outer.update(&ih);
        outer.finalize()
    }
}

fn read_segment(r: &mut impl Read, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0usize;
    while filled < buf.len() {
        match r.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

/// 通用 RFC 2104 HMAC（支持 SHA1 / SHA256 / SHA384 / SHA512）。
fn hmac_generic(alg: HashAlg, key: &[u8], msg: &[u8]) -> Vec<u8> {
    let bl = alg.block_len();
    let mut k = vec![0u8; bl];
    if key.len() > bl {
        let h = alg.hash_slices(&[key]);
        k[..h.len()].copy_from_slice(&h);
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut ipad = vec![0x36u8; bl];
    let mut opad = vec![0x5cu8; bl];
    for i in 0..bl {
        ipad[i] ^= k[i];
        opad[i] ^= k[i];
    }
    let ih = alg.hash_slices(&[&ipad, msg]);
    alg.hash_slices(&[&opad, &ih])
}

/// Agile 通用迭代哈希（全算法零堆分配单块压缩路径，严格保持 `spin` 轮迭代次数）。
fn hash_final_alg(alg: HashAlg, password: &str, salt: &[u8], spin: u32) -> Vec<u8> {
    match alg {
        HashAlg::Sha512 => hash_final(password, salt, spin).to_vec(),
        HashAlg::Sha1 => {
            let pw = utf16le(password);
            let init = sha1_slices(&[salt, &pw]);
            sha1_spin_kdf(init, spin).to_vec()
        }
        HashAlg::Sha256 => {
            use sha2::block_api::compress256;
            let mut h = Sha256::new();
            h.update(salt);
            h.update(utf16le(password));
            let init: [u8; 32] = h.finalize().into();
            let mut block = [0u8; 64];
            block[4..36].copy_from_slice(&init);
            block[36] = 0x80;
            block[56..64].copy_from_slice(&(36u64 * 8).to_be_bytes());
            for i in 0..spin {
                block[0..4].copy_from_slice(&i.to_le_bytes());
                let mut st = SHA256_IV;
                compress256(&mut st, std::slice::from_ref(&block));
                for k in 0..8 {
                    block[4 + k * 4..8 + k * 4].copy_from_slice(&st[k].to_be_bytes());
                }
            }
            block[4..36].to_vec()
        }
        HashAlg::Sha384 => {
            use sha2::block_api::compress512;
            let mut h = Sha384::new();
            h.update(salt);
            h.update(utf16le(password));
            let init: [u8; 48] = h.finalize().into();
            let mut block = [0u8; 128];
            block[4..52].copy_from_slice(&init);
            block[52] = 0x80;
            block[120..128].copy_from_slice(&(52u64 * 8).to_be_bytes());
            for i in 0..spin {
                block[0..4].copy_from_slice(&i.to_le_bytes());
                let mut st = SHA384_IV;
                compress512(&mut st, std::slice::from_ref(&block));
                for k in 0..6 {
                    block[4 + k * 8..12 + k * 8].copy_from_slice(&st[k].to_be_bytes());
                }
            }
            block[4..52].to_vec()
        }
    }
}

/// ECMA-376 §2.3.4.11：key = Hash(H_final || blockKey)，不足 key_bytes 补 `0x36`，超出截断。
fn derive_key_alg(alg: HashAlg, h_final: &[u8], block: &[u8], key_bytes: usize) -> Vec<u8> {
    let mut h = alg.hash_slices(&[h_final, block]);
    if h.len() < key_bytes {
        h.resize(key_bytes, 0x36);
    } else {
        h.truncate(key_bytes);
    }
    h
}

/// 通用 Agile 分段 IV：`Hash(salt || extra)`，不足 16 字节补 `0x36`，超出截断到 16 字节。
fn derive_iv_alg(alg: HashAlg, salt: &[u8], extra: &[u8]) -> [u8; 16] {
    let mut h = alg.hash_slices(&[salt, extra]);
    if h.len() < 16 {
        h.resize(16, 0x36);
    }
    let mut iv = [0u8; 16];
    iv.copy_from_slice(&h[..16]);
    iv
}

/// 通用 AES-128/192/256-CBC 解密（Office 分段零填充）。
fn aes_cbc_decrypt_any(key: &[u8], iv: &[u8], data: &[u8]) -> Result<Vec<u8>> {
    use aes::cipher::{Array, BlockCipherDecrypt, KeyInit};
    if iv.len() != 16 {
        bail!("AES IV 长度不对");
    }
    if key.len() == 32 {
        return aes_cbc_decrypt(key, iv, data);
    }
    let iv_arr: [u8; 16] = iv.try_into().unwrap();
    let padded = data.len().div_ceil(16) * 16;
    let mut out = vec![0u8; padded];
    let mut prev = u128::from_ne_bytes(iv_arr);
    let mut run = |dec: &dyn Fn(&mut Array<u8, _>), dst: &mut [u8]| {
        let full = data.len() / 16;
        let rem = data.len() % 16;
        for i in 0..full {
            let chunk: [u8; 16] = data[i * 16..(i + 1) * 16].try_into().unwrap();
            let mut b = Array::from(chunk);
            dec(&mut b);
            let pt = u128::from_ne_bytes(b.into()) ^ prev;
            dst[i * 16..(i + 1) * 16].copy_from_slice(&pt.to_ne_bytes());
            prev = u128::from_ne_bytes(chunk);
        }
        if rem != 0 {
            let mut last = [0u8; 16];
            last[..rem].copy_from_slice(&data[full * 16..]);
            let mut b = Array::from(last);
            dec(&mut b);
            let pt = u128::from_ne_bytes(b.into()) ^ prev;
            dst[full * 16..(full + 1) * 16].copy_from_slice(&pt.to_ne_bytes());
        }
    };
    match key.len() {
        16 => {
            let c = aes::Aes128::new_from_slice(key).map_err(|e| anyhow!("AES-128 key: {e}"))?;
            run(&|b| c.decrypt_block(b), &mut out);
        }
        24 => {
            let c = aes::Aes192::new_from_slice(key).map_err(|e| anyhow!("AES-192 key: {e}"))?;
            run(&|b| c.decrypt_block(b), &mut out);
        }
        other => bail!("不支持的 AES 密钥长度 {other}"),
    }
    Ok(out)
}

/// 通用 AES-128/192/256-CBC 加密（需 16 字节对齐，用于测试构造多种 Agile 加密包）。
fn aes_cbc_encrypt_any(key: &[u8], iv: &[u8], data: &[u8]) -> Result<Vec<u8>> {
    use aes::cipher::{Array, BlockCipherEncrypt, KeyInit};
    if iv.len() != 16 {
        bail!("AES IV 长度不对");
    }
    if key.len() == 32 && data.len() % 16 == 0 {
        return aes_cbc_encrypt(key, iv, data);
    }
    let padded = data.len().div_ceil(16) * 16;
    let mut out = vec![0u8; padded];
    let mut prev = u128::from_ne_bytes(iv.try_into().unwrap());
    let mut run = |enc: &dyn Fn(&mut Array<u8, _>), dst: &mut [u8]| {
        let full = data.len() / 16;
        let rem = data.len() % 16;
        for i in 0..full {
            let pt = u128::from_ne_bytes(data[i * 16..(i + 1) * 16].try_into().unwrap());
            let mut b = Array::from((pt ^ prev).to_ne_bytes());
            enc(&mut b);
            let ct: [u8; 16] = b.into();
            dst[i * 16..(i + 1) * 16].copy_from_slice(&ct);
            prev = u128::from_ne_bytes(ct);
        }
        if rem != 0 {
            let mut tail = [0u8; 16];
            tail[..rem].copy_from_slice(&data[full * 16..]);
            let pt = u128::from_ne_bytes(tail);
            let mut b = Array::from((pt ^ prev).to_ne_bytes());
            enc(&mut b);
            let ct: [u8; 16] = b.into();
            dst[full * 16..(full + 1) * 16].copy_from_slice(&ct);
        }
    };
    match key.len() {
        16 => {
            let c = aes::Aes128::new_from_slice(key).map_err(|e| anyhow!("AES-128 key: {e}"))?;
            run(&|b| c.encrypt_block(b), &mut out);
        }
        24 => {
            let c = aes::Aes192::new_from_slice(key).map_err(|e| anyhow!("AES-192 key: {e}"))?;
            run(&|b| c.encrypt_block(b), &mut out);
        }
        32 => {
            let c = aes::Aes256::new_from_slice(key).map_err(|e| anyhow!("AES-256 key: {e}"))?;
            run(&|b| c.encrypt_block(b), &mut out);
        }
        other => bail!("不支持的 AES 密钥长度 {other}"),
    }
    Ok(out)
}

/// AES-128/192/256-ECB 解密（用于 Excel 2007 Standard Encryption）。
fn aes_ecb_decrypt_any(key: &[u8], data: &[u8]) -> Result<Vec<u8>> {
    use aes::cipher::{Array, BlockCipherDecrypt, KeyInit};
    let blocks = data.len() / 16;
    let mut out = vec![0u8; blocks * 16];
    let run = |dec: &dyn Fn(&mut Array<u8, _>), dst: &mut [u8]| {
        for i in 0..blocks {
            let mut b = Array::from(<[u8; 16]>::try_from(&data[i * 16..(i + 1) * 16]).unwrap());
            dec(&mut b);
            let pt: [u8; 16] = b.into();
            dst[i * 16..(i + 1) * 16].copy_from_slice(&pt);
        }
    };
    match key.len() {
        16 => {
            let c = aes::Aes128::new_from_slice(key).map_err(|e| anyhow!("AES-128 key: {e}"))?;
            run(&|b| c.decrypt_block(b), &mut out);
        }
        24 => {
            let c = aes::Aes192::new_from_slice(key).map_err(|e| anyhow!("AES-192 key: {e}"))?;
            run(&|b| c.decrypt_block(b), &mut out);
        }
        32 => {
            let c = aes::Aes256::new_from_slice(key).map_err(|e| anyhow!("AES-256 key: {e}"))?;
            run(&|b| c.decrypt_block(b), &mut out);
        }
        other => bail!("不支持的 Standard AES 密钥长度 {other}"),
    }
    Ok(out)
}

fn aes_ecb_encrypt_any(key: &[u8], data: &[u8]) -> Result<Vec<u8>> {
    use aes::cipher::{Array, BlockCipherEncrypt, KeyInit};
    let padded = data.len().div_ceil(16) * 16;
    let mut out = vec![0u8; padded];
    let run = |enc: &dyn Fn(&mut Array<u8, _>), dst: &mut [u8]| {
        let blocks = padded / 16;
        for i in 0..blocks {
            let mut blk = [0u8; 16];
            let s = i * 16;
            let e = (s + 16).min(data.len());
            if e > s {
                blk[..e - s].copy_from_slice(&data[s..e]);
            }
            let mut b = Array::from(blk);
            enc(&mut b);
            let ct: [u8; 16] = b.into();
            dst[s..s + 16].copy_from_slice(&ct);
        }
    };
    match key.len() {
        16 => {
            let c = aes::Aes128::new_from_slice(key).map_err(|e| anyhow!("AES-128 key: {e}"))?;
            run(&|b| c.encrypt_block(b), &mut out);
        }
        24 => {
            let c = aes::Aes192::new_from_slice(key).map_err(|e| anyhow!("AES-192 key: {e}"))?;
            run(&|b| c.encrypt_block(b), &mut out);
        }
        32 => {
            let c = aes::Aes256::new_from_slice(key).map_err(|e| anyhow!("AES-256 key: {e}"))?;
            run(&|b| c.encrypt_block(b), &mut out);
        }
        other => bail!("不支持的 Standard AES 密钥长度 {other}"),
    }
    Ok(out)
}

/// 判断 `EncryptionInfo` 流是否为 ECMA-376 Standard Encryption（Excel 2007，minor == 2）。
fn is_standard_encryption_info(info: &[u8]) -> bool {
    if info.len() < 8 {
        return false;
    }
    let major = u16::from_le_bytes([info[0], info[1]]);
    let minor = u16::from_le_bytes([info[2], info[3]]);
    minor == 2 && matches!(major, 2 | 3 | 4)
}

/// ECMA-376 §2.3.4.7 Standard Encryption 密钥派生与口令校验（AES-128/192/256-ECB + SHA-1 50,000 轮）。
fn verify_and_extract_standard_key(
    info: &[u8],
    password: &str,
    cache: Option<&DerivedKeyCache>,
) -> Result<ZeroizingVec> {
    if info.len() < 48 {
        bail!("Standard EncryptionInfo 过短");
    }
    let rd_u32 = |off: usize| -> Result<u32> {
        let s = info
            .get(off..off + 4)
            .ok_or_else(|| anyhow!("Standard EncryptionInfo 越界"))?;
        Ok(u32::from_le_bytes(s.try_into().unwrap()))
    };
    let header_size = rd_u32(8)? as usize;
    let header_start = 12usize;
    let verifier_start = header_start
        .checked_add(header_size)
        .ok_or_else(|| anyhow!("Standard EncryptionHeader 长度溢出"))?;
    if header_size < 32 || verifier_start + 4 + 16 + 16 + 4 + 32 > info.len() {
        bail!("Standard EncryptionInfo 结构损坏");
    }
    let alg_id = rd_u32(header_start + 8)?;
    let alg_id_hash = rd_u32(header_start + 12)?;
    let key_size_bits = rd_u32(header_start + 16)?;
    let key_bytes = match (alg_id, key_size_bits) {
        (0x0000_660E, _) | (0, 0 | 128) => 16usize,
        (0x0000_660F, _) | (0, 192) => 24usize,
        (0x0000_6610, _) | (0, 256) => 32usize,
        _ => bail!("不支持的 Standard 加密算法 0x{alg_id:08X} ({key_size_bits} bit)"),
    };
    if alg_id_hash != 0 && alg_id_hash != 0x0000_8004 {
        bail!("不支持的 Standard 哈希算法 0x{alg_id_hash:08X}");
    }
    let salt_size = rd_u32(verifier_start)? as usize;
    if salt_size != 16 {
        bail!("Standard saltSize={salt_size} 非标准 16 字节");
    }
    let salt = &info[verifier_start + 4..verifier_start + 20];
    let enc_verifier = &info[verifier_start + 20..verifier_start + 36];
    let hash_size = rd_u32(verifier_start + 36)? as usize;
    let enc_verifier_hash = &info[verifier_start + 40..verifier_start + 72];
    if hash_size != 20 {
        bail!("Standard verifierHashSize={hash_size} 非 SHA-1");
    }

    // Standard KDF: H0 = SHA1(salt || UTF16LE(pw)); 50000 rounds Hi = SHA1(LE32(i) || H_{i-1})
    let cached_h = cache.and_then(|c| c.lookup_decrypt(KdfKind::StandardSha1, salt, 50_000, password));
    let mut from_cache = false;
    let h = if let Some(hit) = cached_h {
        from_cache = true;
        hit
    } else {
        if let Some(c) = cache {
            c.record_miss();
        }
        let pw = ZeroizingVec::new(utf16le(password));
        ZeroizingVec::new(sha1_spin_kdf(sha1_slices(&[salt, pw.as_slice()]), 50_000).to_vec())
    };
    let zero = 0u32.to_le_bytes();
    let h_final = ZeroizingArray::new(sha1_slices(&[h.as_slice(), &zero]));
    let mut b1 = ZeroizingArray::new([0x36u8; 64]);
    let mut b2 = ZeroizingArray::new([0x5Cu8; 64]);
    for i in 0..20 {
        b1.0[i] ^= h_final.0[i];
        b2.0[i] ^= h_final.0[i];
    }
    let x1 = ZeroizingArray::new(sha1_slices(&[b1.as_slice()]));
    let x2 = ZeroizingArray::new(sha1_slices(&[b2.as_slice()]));
    let mut x = ZeroizingArray::new([0u8; 40]);
    x.0[..20].copy_from_slice(x1.as_slice());
    x.0[20..].copy_from_slice(x2.as_slice());
    let key = ZeroizingVec::new(x.0[..key_bytes].to_vec());

    // 验证口令
    let verifier = ZeroizingVec::new(aes_ecb_decrypt_any(key.as_slice(), enc_verifier)?);
    let dec_hash = ZeroizingVec::new(aes_ecb_decrypt_any(key.as_slice(), enc_verifier_hash)?);
    let got_hash = sha1_slices(&[verifier.as_slice()]);
    if !ct_eq(&got_hash[..], &dec_hash.as_slice()[..20]) {
        return Err(OpenDenied::WrongPassword.into());
    }
    if !from_cache
        && let Some(c) = cache
    {
        c.store_decrypt(KdfKind::StandardSha1, salt, 50_000, password, h.as_slice());
    }
    Ok(key)
}

/// 构造 Excel 2007 Standard Encryption（AES-128-ECB + SHA-1）CFB 字节流（用于兼容性测试与互通验证）。
pub fn encrypt_standard_bytes(plain: &[u8], password: &str) -> Result<Vec<u8>> {
    let salt = random_bytes(16)?;
    let verifier = random_bytes(16)?;
    let pw = utf16le(password);
    let h = sha1_spin_kdf(sha1_slices(&[&salt, &pw]), 50_000);
    let h_final = sha1_slices(&[&h, &0u32.to_le_bytes()]);
    let mut b1 = [0x36u8; 64];
    let mut b2 = [0x5Cu8; 64];
    for i in 0..20 {
        b1[i] ^= h_final[i];
        b2[i] ^= h_final[i];
    }
    let x1 = sha1_slices(&[&b1]);
    let x2 = sha1_slices(&[&b2]);
    let mut x = [0u8; 40];
    x[..20].copy_from_slice(&x1);
    x[20..].copy_from_slice(&x2);
    let key = &x[..16];

    let enc_verifier = aes_ecb_encrypt_any(key, &verifier)?;
    let vhash = sha1_slices(&[&verifier]);
    let mut vhash_padded = [0u8; 32];
    vhash_padded[..20].copy_from_slice(&vhash);
    let enc_vhash = aes_ecb_encrypt_any(key, &vhash_padded)?;

    // EncryptionInfo: version(3,2) + flags(0x24) + headerSize + EncryptionHeader + EncryptionVerifier
    let csp = utf16le("Microsoft Enhanced RSA and AES Cryptographic Provider\0");
    let header_size = (32 + csp.len()) as u32;
    let mut info = Vec::new();
    info.extend_from_slice(&3u16.to_le_bytes()); // major
    info.extend_from_slice(&2u16.to_le_bytes()); // minor
    info.extend_from_slice(&0x0000_0024u32.to_le_bytes()); // fCryptoAPI | fAES
    info.extend_from_slice(&header_size.to_le_bytes());
    info.extend_from_slice(&0x0000_0024u32.to_le_bytes()); // flags
    info.extend_from_slice(&0u32.to_le_bytes()); // sizeExtra
    info.extend_from_slice(&0x0000_660Eu32.to_le_bytes()); // CALG_AES_128
    info.extend_from_slice(&0x0000_8004u32.to_le_bytes()); // CALG_SHA1
    info.extend_from_slice(&128u32.to_le_bytes()); // keySize
    info.extend_from_slice(&24u32.to_le_bytes()); // providerType (PROV_RSA_AES)
    info.extend_from_slice(&0u32.to_le_bytes()); // reserved1
    info.extend_from_slice(&0u32.to_le_bytes()); // reserved2
    info.extend_from_slice(&csp);
    info.extend_from_slice(&16u32.to_le_bytes()); // saltSize
    info.extend_from_slice(&salt);
    info.extend_from_slice(&enc_verifier);
    info.extend_from_slice(&20u32.to_le_bytes()); // verifierHashSize
    info.extend_from_slice(&enc_vhash);

    let enc_pkg = aes_ecb_encrypt_any(key, plain)?;
    let mut pkg = Vec::with_capacity(8 + enc_pkg.len());
    pkg.extend_from_slice(&(plain.len() as u64).to_le_bytes());
    pkg.extend_from_slice(&enc_pkg);

    let mut cur = std::io::Cursor::new(Vec::new());
    {
        let mut cf = cfb::CompoundFile::create(&mut cur)?;
        cf.create_stream("EncryptionInfo")?.write_all(&info)?;
        cf.create_stream("EncryptedPackage")?.write_all(&pkg)?;
        cf.flush()?;
    }
    Ok(cur.into_inner())
}

/// 构造自定义算法组合（AES-128/192/256-CBC + SHA1/SHA256/SHA384/SHA512 + dataIntegrity HMAC）的 Agile 加密包。
pub fn encrypt_agile_bytes_with(
    plain: &[u8],
    password: &str,
    key_bits: u32,
    hash_name: &str,
    spin: u32,
) -> Result<Vec<u8>> {
    let alg = HashAlg::from_name(hash_name)?;
    let key_bytes = (key_bits / 8) as usize;
    let hash_bytes = alg.digest_len();
    let salt = random_bytes(16)?;
    let salt_pkg = random_bytes(16)?;
    let verifier = random_bytes(16)?;
    let key = random_bytes(key_bytes)?;
    let hmac_key = random_bytes(hash_bytes)?;
    let spin = spin.max(1);

    let h = hash_final_alg(alg, password, &salt, spin);
    let k_vi = derive_key_alg(alg, &h, &BLOCK_VERIFIER_INPUT, key_bytes);
    let k_vh = derive_key_alg(alg, &h, &BLOCK_VERIFIER_HASH, key_bytes);
    let k_kv = derive_key_alg(alg, &h, &BLOCK_KEY_VALUE, key_bytes);
    let enc_vi = aes_cbc_encrypt_any(&k_vi, &salt, &verifier)?;
    let mut vhash = alg.hash_slices(&[&verifier]);
    let vhash_pad = vhash.len().div_ceil(16) * 16;
    vhash.resize(vhash_pad, 0);
    let enc_vh = aes_cbc_encrypt_any(&k_vh, &salt, &vhash)?;
    let enc_kv = aes_cbc_encrypt_any(&k_kv, &salt, &key)?;

    let mut pkg = Vec::with_capacity(8 + plain.len() + 16);
    pkg.extend_from_slice(&(plain.len() as u64).to_le_bytes());
    for (i, seg) in plain.chunks(SEGMENT).enumerate() {
        let iv = derive_iv_alg(alg, &salt_pkg, &(i as u32).to_le_bytes());
        let ct = aes_cbc_encrypt_any(&key, &iv, seg)?;
        pkg.extend_from_slice(&ct);
    }

    let hmac_val = hmac_generic(alg, &hmac_key, &pkg);
    let mut hk_pad = hmac_key.clone();
    let hk_pad_len = hk_pad.len().div_ceil(16) * 16;
    hk_pad.resize(hk_pad_len, 0);
    let mut hv_pad = hmac_val.clone();
    let hv_pad_len = hv_pad.len().div_ceil(16) * 16;
    hv_pad.resize(hv_pad_len, 0);
    let enc_hk = aes_cbc_encrypt_any(&key, &derive_iv_alg(alg, &salt_pkg, &BLOCK_HMAC_KEY), &hk_pad)?;
    let enc_hv = aes_cbc_encrypt_any(&key, &derive_iv_alg(alg, &salt_pkg, &BLOCK_HMAC_VALUE), &hv_pad)?;

    let b = |v: &[u8]| base64::engine::general_purpose::STANDARD.encode(v);
    let xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<encryption xmlns=\"http://schemas.microsoft.com/office/2006/encryption\" \
xmlns:p=\"http://schemas.microsoft.com/office/2006/keyEncryptor/password\">\
<keyData saltSize=\"16\" blockSize=\"16\" keyBits=\"{key_bits}\" hashSize=\"{hash_bytes}\" \
cipherAlgorithm=\"AES\" cipherChaining=\"ChainingModeCBC\" hashAlgorithm=\"{hash_name}\" \
saltValue=\"{}\"/>\
<dataIntegrity encryptedHmacKey=\"{}\" encryptedHmacValue=\"{}\"/>\
<keyEncryptors><keyEncryptor uri=\"http://schemas.microsoft.com/office/2006/keyEncryptor/password\">\
<p:encryptedKey spinCount=\"{spin}\" saltSize=\"16\" blockSize=\"16\" keyBits=\"{key_bits}\" \
hashSize=\"{hash_bytes}\" cipherAlgorithm=\"AES\" cipherChaining=\"ChainingModeCBC\" \
hashAlgorithm=\"{hash_name}\" saltValue=\"{}\" encryptedVerifierHashInput=\"{}\" \
encryptedVerifierHashValue=\"{}\" encryptedKeyValue=\"{}\"/>\
</keyEncryptor></keyEncryptors></encryption>",
        b(&salt_pkg),
        b(&enc_hk),
        b(&enc_hv),
        b(&salt),
        b(&enc_vi),
        b(&enc_vh),
        b(&enc_kv)
    );
    let mut info = Vec::with_capacity(8 + xml.len());
    info.extend_from_slice(&[4, 0, 4, 0, 0x40, 0, 0, 0]);
    info.extend_from_slice(xml.as_bytes());

    let mut cur = std::io::Cursor::new(Vec::new());
    {
        let mut cf = cfb::CompoundFile::create(&mut cur)?;
        cf.create_stream("EncryptionInfo")?.write_all(&info)?;
        cf.create_stream("EncryptedPackage")?.write_all(&pkg)?;
        cf.flush()?;
    }
    Ok(cur.into_inner())
}

struct AgileKeyMaterial {
    salt_pkg: Vec<u8>,
    key: Vec<u8>,
    key_bytes: usize,
    data_hash_alg: HashAlg,
    enc_hmac_key: Option<Vec<u8>>,
    enc_hmac_value: Option<Vec<u8>>,
}

impl Drop for AgileKeyMaterial {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.key);
    }
}

fn verify_and_extract_key(
    info: &[u8],
    password: &str,
    cache: Option<&DerivedKeyCache>,
) -> Result<AgileKeyMaterial> {
    let xml = parse_info(info)?;
    if let Some(obj) = xml.cipher_algorithm.as_deref() {
        if !obj.eq_ignore_ascii_case("AES") {
            bail!("不支持的加密算法 {obj}");
        }
    }
    let key_alg = HashAlg::from_name(&xml.hash_algorithm)?;
    let data_alg = HashAlg::from_name(&xml.data_hash_algorithm)?;
    if xml
        .cipher_chaining
        .as_deref()
        .is_none_or(|c| !c.eq_ignore_ascii_case("ChainingModeCBC"))
    {
        bail!("只支持 CBC 链接模式");
    }
    let salt_pkg = b64(&xml.salt_data)?;
    let salt = b64(&xml.salt_key)?;
    if !matches!(xml.key_bits, 128 | 192 | 256) || !matches!(xml.enc_key_bits, 128 | 192 | 256) {
        bail!("不支持的 AES 密钥位数（keyBits={}, encKeyBits={}）", xml.key_bits, xml.enc_key_bits);
    }
    const MAX_SPIN_COUNT: u32 = 10_000_000;
    if xml.spin_count > MAX_SPIN_COUNT {
        bail!("加密迭代次数超出安全上限（spinCount={}）", xml.spin_count);
    }
    let key_bytes = (xml.key_bits / 8) as usize;
    let enc_key_bytes = (xml.enc_key_bits / 8) as usize;
    let cached_h =
        cache.and_then(|c| c.lookup_decrypt(KdfKind::Agile(key_alg), &salt, xml.spin_count, password));
    let from_cache = cached_h.is_some();
    let h = match cached_h {
        Some(hit) => hit,
        None => {
            if let Some(c) = cache {
                c.record_miss();
            }
            ZeroizingVec::new(hash_final_alg(key_alg, password, &salt, xml.spin_count))
        }
    };
    let k_verifier = ZeroizingVec::new(derive_key_alg(key_alg, h.as_slice(), &BLOCK_VERIFIER_INPUT, enc_key_bytes));
    let k_hash = ZeroizingVec::new(derive_key_alg(key_alg, h.as_slice(), &BLOCK_VERIFIER_HASH, enc_key_bytes));
    let k_value = ZeroizingVec::new(derive_key_alg(key_alg, h.as_slice(), &BLOCK_KEY_VALUE, enc_key_bytes));
    let verifier = ZeroizingVec::new(aes_cbc_decrypt_any(
        k_verifier.as_slice(),
        &salt,
        &b64(&xml.enc_verifier_input)?,
    )?);
    let want_hash = ZeroizingVec::new(aes_cbc_decrypt_any(
        k_hash.as_slice(),
        &salt,
        &b64(&xml.enc_verifier_hash)?,
    )?);
    let got = key_alg.hash_slices(&[verifier.as_slice()]);
    let hlen = key_alg.digest_len();
    if want_hash.as_slice().len() < hlen || !ct_eq(&got[..hlen], &want_hash.as_slice()[..hlen]) {
        return Err(OpenDenied::WrongPassword.into());
    }
    if !from_cache
        && let Some(c) = cache
    {
        c.store_decrypt(KdfKind::Agile(key_alg), &salt, xml.spin_count, password, h.as_slice());
    }
    let mut key = aes_cbc_decrypt_any(k_value.as_slice(), &salt, &b64(&xml.enc_key_value)?)?;
    if key.len() < key_bytes {
        zeroize_bytes(&mut key);
        bail!("包密钥长度不足");
    }
    key.truncate(key_bytes);
    let enc_hmac_key = xml.enc_hmac_key.as_deref().map(b64).transpose()?;
    let enc_hmac_value = xml.enc_hmac_value.as_deref().map(b64).transpose()?;
    Ok(AgileKeyMaterial {
        salt_pkg,
        key,
        key_bytes,
        data_hash_alg: data_alg,
        enc_hmac_key,
        enc_hmac_value,
    })
}

/// 轻量口令校验：同时支持 Excel 2007 Standard 与 2010–365 Agile，不读取或解密正文。
pub fn verify_password(path: &Path, password: &str) -> Result<()> {
    let file = std::fs::File::open(path)
        .with_context(|| format!("读取 {} 失败", path.display()))?;
    let mut cf = cfb::CompoundFile::open(file)
        .map_err(|e| anyhow!("不是有效的 CFB 容器：{e}"))?;
    if !cf.is_stream("EncryptionInfo") { return biff::verify(&mut cf,password); }
    let mut info = Vec::new();
    cf.open_stream("EncryptionInfo")
        .map_err(|e| anyhow!("缺少 EncryptionInfo：{e}"))?
        .read_to_end(&mut info)?;
    if is_standard_encryption_info(&info) {
        let _ = verify_and_extract_standard_key(&info, password, None)?;
    } else {
        let _ = verify_and_extract_key(&info, password, None)?;
    }
    Ok(())
}

/// 解出明文 xlsx 字节
pub fn decrypt(path: &Path, password: &str) -> Result<Vec<u8>> {
    decrypt_cached(path, password, None)
}

pub(crate) fn decrypt_cached(
    path: &Path,
    password: &str,
    cache: Option<&DerivedKeyCache>,
) -> Result<Vec<u8>> {
    let bytes = std::fs::read(path).with_context(|| format!("读取 {} 失败", path.display()))?;
    decrypt_bytes_inner(&bytes, password, false, cache).map(|(plain, _)| plain)
}

/// Stream-decrypt an encrypted CFB workbook directly to `dst` in 4 KiB segments so >64 MiB
/// saves avoid holding file + EncryptedPackage + plaintext simultaneously in RAM.
/// Verifies HMAC integrity before returning `Ok(())` and removes `dst` on any error or tamper.
pub(crate) fn decrypt_to_file_cached(
    src: &Path,
    dst: &Path,
    password: &str,
    cache: Option<&DerivedKeyCache>,
) -> Result<()> {
    use aes::cipher::KeyInit;

    let file = std::fs::File::open(src)
        .with_context(|| format!("读取 {} 失败", src.display()))?;
    let file_len = file.metadata().map(|m| m.len() as usize).unwrap_or(usize::MAX);
    let mut cf = cfb::CompoundFile::open(std::io::BufReader::with_capacity(64 * 1024, file))
        .map_err(|e| anyhow!("不是有效的 CFB 容器：{e}"))?;
    if !cf.is_stream("EncryptionInfo") {
        drop(cf);
        let plain = decrypt_cached(src, password, cache)?;
        std::fs::write(dst, &plain).with_context(|| format!("写入 {} 失败", dst.display()))?;
        return Ok(());
    }
    let mut info = Vec::new();
    {
        let s = cf
            .open_stream("EncryptionInfo")
            .map_err(|e| anyhow!("缺少 EncryptionInfo：{e}"))?;
        let cap = (s.len() as usize).min(file_len).min(1024 * 1024);
        info.reserve(cap);
        s.take(1024 * 1024 + 1).read_to_end(&mut info)?;
        if info.len() > 1024 * 1024 {
            bail!("EncryptionInfo 流体积异常");
        }
    }

    struct RemoveOnDrop<'a> {
        path: &'a Path,
        armed: bool,
    }
    impl Drop for RemoveOnDrop<'_> {
        fn drop(&mut self) {
            if self.armed {
                let _ = std::fs::remove_file(self.path);
            }
        }
    }

    if is_standard_encryption_info(&info) {
        let key = verify_and_extract_standard_key(&info, password, cache)?;
        let mut st = cf
            .open_stream("EncryptedPackage")
            .map_err(|e| anyhow!("缺少 EncryptedPackage：{e}"))?;
        let stream_len = st.len();
        if stream_len < 8 {
            bail!("EncryptedPackage 太短");
        }
        let mut size_hdr = [0u8; 8];
        st.read_exact(&mut size_hdr)?;
        let size_u64 = u64::from_le_bytes(size_hdr);
        let payload_len = stream_len - 8;
        if size_u64 > payload_len {
            bail!("EncryptedPackage 声明大小超出密文长度");
        }
        let mut guard = RemoveOnDrop { path: dst, armed: true };
        let mut out = std::io::BufWriter::with_capacity(256 * 1024, std::fs::File::create(dst)?);
        let mut remaining = size_u64;
        let mut in_buf = [0u8; SEGMENT];
        while remaining > 0 {
            let n = read_segment(&mut st, &mut in_buf)?;
            if n == 0 {
                bail!("EncryptedPackage 意外提前结束");
            }
            let pt = aes_ecb_decrypt_any(key.as_slice(), &in_buf[..n])?;
            let take = (remaining as usize).min(pt.len());
            out.write_all(&pt[..take])?;
            remaining -= take as u64;
        }
        out.flush()?;
        drop(out);
        guard.armed = false;
        return Ok(());
    }

    let mat = verify_and_extract_key(&info, password, cache)?;
    let mut hmac_check: Option<(StreamingHmac, ZeroizingVec, usize)> =
        match (&mat.enc_hmac_key, &mat.enc_hmac_value) {
            (Some(enc_hk), Some(enc_hv)) => {
                let hlen = mat.data_hash_alg.digest_len();
                let iv_hk = derive_iv_alg(mat.data_hash_alg, &mat.salt_pkg, &BLOCK_HMAC_KEY);
                let iv_hv = derive_iv_alg(mat.data_hash_alg, &mat.salt_pkg, &BLOCK_HMAC_VALUE);
                let dec_hk = ZeroizingVec::new(aes_cbc_decrypt_any(&mat.key, &iv_hk, enc_hk)?);
                let dec_hv = ZeroizingVec::new(aes_cbc_decrypt_any(&mat.key, &iv_hv, enc_hv)?);
                if dec_hk.as_slice().len() < hlen || dec_hv.as_slice().len() < hlen {
                    bail!("加密包 dataIntegrity HMAC 字段长度异常：文件可能已被篡改或损坏");
                }
                let mac = StreamingHmac::new(mat.data_hash_alg, &dec_hk.as_slice()[..hlen]);
                Some((mac, dec_hv, hlen))
            }
            (Some(_), None) | (None, Some(_)) => {
                bail!("加密包 dataIntegrity 字段不完整：文件可能已被篡改或损坏");
            }
            (None, None) => None,
        };

    let mut st = cf
        .open_stream("EncryptedPackage")
        .map_err(|e| anyhow!("缺少 EncryptedPackage：{e}"))?;
    let stream_len = st.len();
    if stream_len < 8 {
        bail!("EncryptedPackage 太短");
    }
    let mut size_hdr = [0u8; 8];
    st.read_exact(&mut size_hdr)?;
    if let Some((mac, _, _)) = hmac_check.as_mut() {
        mac.update(&size_hdr);
    }
    let size_u64 = u64::from_le_bytes(size_hdr);
    let payload_len = stream_len - 8;

    let mut guard = RemoveOnDrop { path: dst, armed: true };
    let mut out = std::io::BufWriter::with_capacity(256 * 1024, std::fs::File::create(dst)?);
    let fast_aes256_sha512 = mat.key_bytes == 32 && mat.data_hash_alg == HashAlg::Sha512;
    let cipher = if fast_aes256_sha512 {
        Some(aes::Aes256::new_from_slice(&mat.key[..32]).map_err(|e| anyhow!("AES key: {e}"))?)
    } else {
        None
    };
    let iv_gen = fast_aes256_sha512.then(|| SegmentIvGen::new(&mat.salt_pkg));

    let mut in_buf = [0u8; SEGMENT];
    let mut pt_buf = [0u8; SEGMENT];
    let mut seg_idx: u32 = 0;
    let mut remaining = if size_u64 <= payload_len { size_u64 } else { 0 };
    let mut total_payload_read: u64 = 0;

    loop {
        let n = read_segment(&mut st, &mut in_buf)?;
        if n == 0 {
            break;
        }
        total_payload_read += n as u64;
        if let Some((mac, _, _)) = hmac_check.as_mut() {
            mac.update(&in_buf[..n]);
        }
        if remaining > 0 {
            if let (Some(c), Some(ivg)) = (&cipher, &iv_gen) {
                let dst_len = n.div_ceil(16) * 16;
                let iv = ivg.iv(seg_idx);
                decrypt_chunk_into(c, &iv, &in_buf[..n], &mut pt_buf[..dst_len]);
                let take = (remaining as usize).min(dst_len);
                out.write_all(&pt_buf[..take])?;
                remaining -= take as u64;
            } else {
                let iv = derive_iv_alg(mat.data_hash_alg, &mat.salt_pkg, &seg_idx.to_le_bytes());
                let pt = aes_cbc_decrypt_any(&mat.key, &iv, &in_buf[..n])?;
                let take = (remaining as usize).min(pt.len());
                out.write_all(&pt[..take])?;
                remaining -= take as u64;
            }
        }
        seg_idx = seg_idx.wrapping_add(1);
    }
    zeroize_bytes(&mut pt_buf);
    out.flush()?;
    drop(out);

    if let Some((mac, dec_hv, hlen)) = hmac_check {
        let computed = mac.finalize();
        if !ct_eq(&computed[..hlen], &dec_hv.as_slice()[..hlen]) {
            bail!("加密包 HMAC 完整性校验失败：文件可能已被篡改或损坏");
        }
    }
    if size_u64 > payload_len || total_payload_read < size_u64 {
        bail!("EncryptedPackage 声明大小超出密文长度");
    }
    guard.armed = false;
    Ok(())
}

/// Return the plaintext, encrypted length, cache fingerprint, full source digest, and
/// optional raw CFB bytes (<= 64 MiB for async baseline retention without re-opening `path`).
#[cfg(test)]
pub(crate) fn decrypt_with_fingerprint(
    path: &Path,
    password: &str,
) -> Result<(Vec<u8>, u64, [u8; 32], [u8; 32], Option<Vec<u8>>)> {
    decrypt_with_fingerprint_cached(path, password, None)
}

pub(crate) fn decrypt_with_fingerprint_cached(
    path: &Path,
    password: &str,
    cache: Option<&DerivedKeyCache>,
) -> Result<(Vec<u8>, u64, [u8; 32], [u8; 32], Option<Vec<u8>>)> {
    const RETAIN_MEM_LIMIT: usize = 64 * 1024 * 1024;
    let bytes = std::fs::read(path).with_context(|| format!("读取 {} 失败", path.display()))?;
    let len = bytes.len() as u64;
    let (plain, meta) = decrypt_bytes_inner(&bytes, password, true, cache)?;
    let (fp, digest) = meta.unwrap_or_else(|| {
        let fp = cfb_fingerprint_bytes(&bytes);
        let digest: [u8; 32] = Sha256::digest(&bytes).into();
        (fp, digest)
    });
    let raw = (bytes.len() <= RETAIN_MEM_LIMIT).then_some(bytes);
    Ok((plain, len, fp, digest, raw))
}

pub fn decrypt_bytes(bytes: &[u8], password: &str) -> Result<Vec<u8>> {
    decrypt_bytes_inner(bytes, password, false, None).map(|(plain, _)| plain)
}

fn decrypt_bytes_inner(
    bytes: &[u8],
    password: &str,
    compute_file_meta: bool,
    cache: Option<&DerivedKeyCache>,
) -> Result<(Vec<u8>, Option<([u8; 32], [u8; 32])>)> {
    use aes::cipher::KeyInit;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Mutex;

    let mut cf = cfb::CompoundFile::open(std::io::Cursor::new(bytes))
        .map_err(|e| anyhow!("不是有效的 CFB 容器：{e}"))?;
    if is_rights_managed(&cf) {
        return Err(OpenDenied::RightsManaged.into());
    }
    if !cf.is_stream("EncryptionInfo") {
        if compute_file_meta {
            let meta_claimed = AtomicBool::new(false);
            let meta_slot: Mutex<Option<([u8; 32], [u8; 32])>> = Mutex::new(None);
            let biff_slot: Mutex<Option<Result<Vec<u8>>>> = Mutex::new(None);
            crate::formula::pool::run_parallel(crypto_parallel_cap(2), |tid| {
                if tid == 0 {
                    let res = biff::decrypt(bytes, password);
                    *biff_slot.lock().unwrap() = Some(res);
                }
                if !meta_claimed.swap(true, Ordering::AcqRel) {
                    let fp = cfb_fingerprint_bytes(bytes);
                    let digest: [u8; 32] = Sha256::digest(bytes).into();
                    *meta_slot.lock().unwrap() = Some((fp, digest));
                }
            });
            let plain = biff_slot.into_inner().unwrap().expect("biff decrypt missing")?;
            return Ok((plain, meta_slot.into_inner().unwrap()));
        }
        return Ok((biff::decrypt(bytes, password)?, None));
    }
    let mut info = Vec::new();
    {
        let s = cf
            .open_stream("EncryptionInfo")
            .map_err(|e| anyhow!("缺少 EncryptionInfo：{e}"))?;
        let cap = (s.len() as usize).min(bytes.len()).min(1024 * 1024);
        info.reserve(cap);
        s.take(1024 * 1024 + 1).read_to_end(&mut info)?;
        if info.len() > 1024 * 1024 {
            bail!("EncryptionInfo 流体积异常");
        }
    }

    // 分支 1：Excel 2007 Standard Encryption（AES-128/192/256-ECB + SHA-1）
    if is_standard_encryption_info(&info) {
        let mut pkg = Vec::new();
        cf.open_stream("EncryptedPackage")
            .map_err(|e| anyhow!("缺少 EncryptedPackage：{e}"))?
            .read_to_end(&mut pkg)?;
        let (key_res, file_meta) = if compute_file_meta {
            let meta_claimed = AtomicBool::new(false);
            let meta_slot: Mutex<Option<([u8; 32], [u8; 32])>> = Mutex::new(None);
            let key_slot: Mutex<Option<Result<ZeroizingVec>>> = Mutex::new(None);
            crate::formula::pool::run_parallel(crypto_parallel_cap(2), |tid| {
                if tid == 0 {
                    *key_slot.lock().unwrap() =
                        Some(verify_and_extract_standard_key(&info, password, cache));
                }
                if !meta_claimed.swap(true, Ordering::AcqRel) {
                    let fp = cfb_fingerprint_bytes(bytes);
                    let digest: [u8; 32] = Sha256::digest(bytes).into();
                    *meta_slot.lock().unwrap() = Some((fp, digest));
                }
            });
            (
                key_slot.into_inner().unwrap().expect("standard kdf missing"),
                meta_slot.into_inner().unwrap(),
            )
        } else {
            (verify_and_extract_standard_key(&info, password, cache), None)
        };
        let key = key_res?;
        if pkg.len() < 8 {
            bail!("EncryptedPackage 太短");
        }
        let size_u64 = u64::from_le_bytes(pkg[..8].try_into().unwrap());
        let payload = &pkg[8..];
        if payload.is_empty() || size_u64 == 0 {
            return Ok((Vec::new(), file_meta));
        }
        if size_u64 > payload.len() as u64 {
            bail!("EncryptedPackage 声明大小超出密文长度");
        }
        let size = size_u64 as usize;
        let mut out = aes_ecb_decrypt_any(key.as_slice(), payload)?;
        out.truncate(size);
        return Ok((out, file_meta));
    }

    // 分支 2：Excel 2010/2013/2016/365 Agile Encryption（AES-128/192/256-CBC + SHA1/256/384/512 + HMAC 校验）
    // Phase 1: Overlap 100k-round KDF + CFB EncryptedPackage read + optional file fingerprint/SHA-256
    // on the persistent `formula::pool` (zero OS thread spawn / zero nested scopes).
    let (key_res, pkg_res, file_meta) = {
        let kdf_claimed = AtomicBool::new(false);
        let meta_claimed = AtomicBool::new(!compute_file_meta);
        let key_slot: Mutex<Option<Result<AgileKeyMaterial>>> = Mutex::new(None);
        let pkg_slot: Mutex<Option<Result<Vec<u8>>>> = Mutex::new(None);
        let meta_slot: Mutex<Option<([u8; 32], [u8; 32])>> = Mutex::new(None);
        let cf_slot = Mutex::new(cf);
        let phase1_threads = crypto_parallel_cap(if compute_file_meta { 3 } else { 2 });
        crate::formula::pool::run_parallel(phase1_threads, |tid| {
            if tid == 0 {
                let pkg = (|| -> Result<Vec<u8>> {
                    let mut cf_guard = cf_slot.lock().unwrap();
                    let mut st = cf_guard
                        .open_stream("EncryptedPackage")
                        .map_err(|e| anyhow!("缺少 EncryptedPackage：{e}"))?;
                    let cap = (st.len() as usize).min(bytes.len());
                    let mut buf = Vec::with_capacity(cap);
                    st.read_to_end(&mut buf)?;
                    Ok(buf)
                })();
                *pkg_slot.lock().unwrap() = Some(pkg);
            }
            if !kdf_claimed.swap(true, Ordering::AcqRel) {
                let res = verify_and_extract_key(&info, password, cache);
                *key_slot.lock().unwrap() = Some(res);
            }
            if !meta_claimed.swap(true, Ordering::AcqRel) {
                let fp = cfb_fingerprint_bytes(bytes);
                let digest: [u8; 32] = Sha256::digest(bytes).into();
                *meta_slot.lock().unwrap() = Some((fp, digest));
            }
        });
        (
            key_slot.into_inner().unwrap().expect("kdf result missing"),
            pkg_slot.into_inner().unwrap().expect("pkg read missing"),
            meta_slot.into_inner().unwrap(),
        )
    };
    let mat = key_res?;
    let pkg = pkg_res?;
    if pkg.len() < 8 {
        bail!("EncryptedPackage 太短");
    }

    // Extract & validate size header before parallel HMAC / AES decryption.
    let mut size_bytes = [0u8; 8];
    size_bytes.copy_from_slice(&pkg[..8]);
    let size_u64 = u64::from_le_bytes(size_bytes);
    let payload = &pkg[8..];

    // Prepare HMAC key/expected value up front (fail-closed on malformed/missing half).
    let hmac_check: Option<(ZeroizingVec, ZeroizingVec, usize)> = match (&mat.enc_hmac_key, &mat.enc_hmac_value) {
        (Some(enc_hk), Some(enc_hv)) => {
            let hlen = mat.data_hash_alg.digest_len();
            let iv_hk = derive_iv_alg(mat.data_hash_alg, &mat.salt_pkg, &BLOCK_HMAC_KEY);
            let iv_hv = derive_iv_alg(mat.data_hash_alg, &mat.salt_pkg, &BLOCK_HMAC_VALUE);
            let dec_hk = ZeroizingVec::new(aes_cbc_decrypt_any(&mat.key, &iv_hk, enc_hk)?);
            let dec_hv = ZeroizingVec::new(aes_cbc_decrypt_any(&mat.key, &iv_hv, enc_hv)?);
            if dec_hk.as_slice().len() < hlen || dec_hv.as_slice().len() < hlen {
                bail!("加密包 dataIntegrity HMAC 字段长度异常：文件可能已被篡改或损坏");
            }
            Some((dec_hk, dec_hv, hlen))
        }
        (Some(_), None) | (None, Some(_)) => {
            bail!("加密包 dataIntegrity 字段不完整：文件可能已被篡改或损坏");
        }
        (None, None) => None,
    };

    let verify_hmac_sync = |check: &Option<(ZeroizingVec, ZeroizingVec, usize)>| -> Result<()> {
        if let Some((dec_hk, dec_hv, hlen)) = check {
            let computed = if mat.data_hash_alg == HashAlg::Sha512 {
                hmac_sha512(&dec_hk.as_slice()[..*hlen], &pkg).to_vec()
            } else {
                hmac_generic(mat.data_hash_alg, &dec_hk.as_slice()[..*hlen], &pkg)
            };
            // 常量时间比对，防止密文被篡改静默解出损坏包
            if !ct_eq(&computed[..*hlen], &dec_hv.as_slice()[..*hlen]) {
                bail!("加密包 HMAC 完整性校验失败：文件可能已被篡改或损坏");
            }
        }
        Ok(())
    };

    if payload.is_empty() || size_u64 == 0 {
        verify_hmac_sync(&hmac_check)?;
        return Ok((Vec::new(), file_meta));
    }
    if size_u64 > payload.len() as u64 {
        verify_hmac_sync(&hmac_check)?;
        bail!("EncryptedPackage 声明大小超出密文长度");
    }
    let size = size_u64 as usize;

    // 非 AES-256 或非 SHA-512 路径（Excel 2010/2013 AES-128 + SHA-1/SHA-256 等）
    if mat.key_bytes != 32 || mat.data_hash_alg != HashAlg::Sha512 {
        verify_hmac_sync(&hmac_check)?;
        let mut out = Vec::with_capacity(size.min(payload.len()).saturating_add(16));
        for (i, seg) in payload.chunks(SEGMENT).enumerate() {
            let iv = derive_iv_alg(mat.data_hash_alg, &mat.salt_pkg, &(i as u32).to_le_bytes());
            let pt = aes_cbc_decrypt_any(&mat.key, &iv, seg)?;
            out.extend_from_slice(&pt);
        }
        out.truncate(size);
        return Ok((out, file_meta));
    }

    let cipher = aes::Aes256::new_from_slice(&mat.key[..32]).map_err(|e| anyhow!("AES key: {e}"))?;
    let n_segs = payload.len().div_ceil(SEGMENT);
    let last_len = payload.len() - (n_segs - 1) * SEGMENT;
    let total_out = (n_segs - 1) * SEGMENT + last_len.div_ceil(16) * 16;
    let mut out = vec![0u8; total_out];
    let iv_gen = SegmentIvGen::new(&mat.salt_pkg);
    let workers = segment_workers(payload.len(), n_segs);

    // Phase 2: Overlap HMAC-SHA512 verification in parallel with AES-256 segment decryption
    // on the persistent `formula::pool`, still failing closed before returning `out` on mismatch.
    let mut hmac_mismatch = false;
    if workers == 1 && payload.len() < PARALLEL_THRESHOLD {
        verify_hmac_sync(&hmac_check)?;
        for (i, seg) in payload.chunks(SEGMENT).enumerate() {
            let dst_off = i * SEGMENT;
            let dst_len = seg.len().div_ceil(16) * 16;
            let iv = iv_gen.iv(i as u32);
            decrypt_chunk_into(&cipher, &iv, seg, &mut out[dst_off..dst_off + dst_len]);
        }
    } else {
        const CHUNK_SEGS: usize = 16; // 64 KiB per work unit
        let mut chunk_tasks: Vec<Mutex<Option<(usize, &[u8], &mut [u8])>>> =
            Vec::with_capacity(n_segs.div_ceil(CHUNK_SEGS));
        {
            let mut rem_out = out.as_mut_slice();
            let mut seg_start = 0usize;
            while seg_start < n_segs {
                let seg_end = (seg_start + CHUNK_SEGS).min(n_segs);
                let src_start = seg_start * SEGMENT;
                let src_end = (seg_end * SEGMENT).min(payload.len());
                let src_slice = &payload[src_start..src_end];
                let out_len = if seg_end == n_segs {
                    rem_out.len()
                } else {
                    (seg_end - seg_start) * SEGMENT
                };
                let (dst_slice, rest) = rem_out.split_at_mut(out_len);
                rem_out = rest;
                chunk_tasks.push(Mutex::new(Some((seg_start, src_slice, dst_slice))));
                seg_start = seg_end;
            }
        }
        let next_chunk = AtomicUsize::new(0);
        let hmac_claimed = AtomicBool::new(hmac_check.is_none());
        let hmac_slot: Mutex<Option<[u8; 64]>> = Mutex::new(None);
        let total_threads = crypto_parallel_cap(workers + usize::from(hmac_check.is_some()));
        let cipher_ref = &cipher;
        let iv_gen_ref = &iv_gen;
        let hmac_check_ref = &hmac_check;
        let pkg_ref = &pkg;

        crate::formula::pool::run_parallel(total_threads, |tid| {
            // Let the first helper take HMAC so `tid == 0` starts decrypting immediately.
            if tid >= 1
                && !hmac_claimed.swap(true, Ordering::AcqRel)
                && let Some((dec_hk, _, hlen)) = hmac_check_ref
            {
                *hmac_slot.lock().unwrap() = Some(hmac_sha512(&dec_hk.as_slice()[..*hlen], pkg_ref));
            }
            loop {
                let idx = next_chunk.fetch_add(1, Ordering::Relaxed);
                if idx >= chunk_tasks.len() {
                    break;
                }
                if let Some((seg_start, src_slice, dst_slice)) =
                    chunk_tasks[idx].lock().unwrap().take()
                {
                    for (local_i, seg) in src_slice.chunks(SEGMENT).enumerate() {
                        let dst_off = local_i * SEGMENT;
                        let dst_len = seg.len().div_ceil(16) * 16;
                        let iv = iv_gen_ref.iv((seg_start + local_i) as u32);
                        decrypt_chunk_into(
                            cipher_ref,
                            &iv,
                            seg,
                            &mut dst_slice[dst_off..dst_off + dst_len],
                        );
                    }
                }
            }
            // Fallback if no helper joined (e.g., nested inside a pool worker).
            if !hmac_claimed.swap(true, Ordering::AcqRel)
                && let Some((dec_hk, _, hlen)) = hmac_check_ref
            {
                *hmac_slot.lock().unwrap() = Some(hmac_sha512(&dec_hk.as_slice()[..*hlen], pkg_ref));
            }
        });

        if let (Some(computed), Some((_, dec_hv, hlen))) =
            (hmac_slot.into_inner().unwrap(), &hmac_check)
        {
            hmac_mismatch = !ct_eq(&computed[..*hlen], &dec_hv.as_slice()[..*hlen]);
        }
    }
    if hmac_mismatch {
        drop(out);
        bail!("加密包 HMAC 完整性校验失败：文件可能已被篡改或损坏");
    }
    out.truncate(size);
    Ok((out, file_meta))
}

struct InfoXml {
    /// keyData 的盐：包分段 IV
    salt_data: String,
    /// password keyEncryptor 的盐：口令派生/验证器
    salt_key: String,
    spin_count: u32,
    key_bits: u32,
    enc_key_bits: u32,
    hash_algorithm: String,
    data_hash_algorithm: String,
    cipher_algorithm: Option<String>,
    cipher_chaining: Option<String>,
    enc_verifier_input: String,
    enc_verifier_hash: String,
    enc_key_value: String,
    enc_hmac_key: Option<String>,
    enc_hmac_value: Option<String>,
}

/// EncryptionInfo 流：8 字节版本头（4,4,0x40,0）+ XML
fn parse_info(bytes: &[u8]) -> Result<InfoXml> {
    let start = bytes
        .windows(5)
        .position(|w| w == b"<?xml")
        .or_else(|| bytes.windows(12).position(|w| w == b"<encryption "))
        .ok_or_else(|| anyhow!("EncryptionInfo 里找不到 XML"))?;
    let xml = std::str::from_utf8(&bytes[start..]).context("EncryptionInfo 不是 UTF-8")?;
    // keyData 管包加密，p:encryptedKey 管口令校验，dataIntegrity 管 HMAC 校验
    let key_data = tag_block(xml, "<keyData").unwrap_or(xml);
    let data_integrity = tag_block(xml, "<dataIntegrity");
    let enc_key = tag_block(xml, "<p:encryptedKey")
        .or_else(|| tag_block(xml, "<encryptedKey"))
        .ok_or_else(|| anyhow!("缺少 encryptedKey（口令加密段）"))?;
    let key_bits = attr(key_data, "keyBits").and_then(|v| v.parse().ok()).unwrap_or(256);
    let enc_key_bits = attr(enc_key, "keyBits").and_then(|v| v.parse().ok()).unwrap_or(key_bits);
    let spin_count = attr(enc_key, "spinCount").and_then(|v| v.parse().ok()).unwrap_or(SPIN);
    let salt_data = attr(key_data, "saltValue")
        .ok_or_else(|| anyhow!("keyData 缺少 saltValue"))?
        .to_string();
    let key_hash = attr(enc_key, "hashAlgorithm")
        .unwrap_or("SHA512")
        .trim()
        .to_ascii_uppercase();
    let data_hash = attr(key_data, "hashAlgorithm")
        .unwrap_or(&key_hash)
        .trim()
        .to_ascii_uppercase();
    Ok(InfoXml {
        salt_data,
        salt_key: attr(enc_key, "saltValue")
            .ok_or_else(|| anyhow!("encryptedKey 缺少 saltValue"))?
            .into(),
        spin_count,
        key_bits,
        enc_key_bits,
        hash_algorithm: key_hash,
        data_hash_algorithm: data_hash,
        cipher_algorithm: attr(enc_key, "cipherAlgorithm").map(|s| s.to_string()),
        cipher_chaining: attr(enc_key, "cipherChaining").map(|s| s.to_string()),
        enc_verifier_input: attr(enc_key, "encryptedVerifierHashInput")
            .ok_or_else(|| anyhow!("缺少 encryptedVerifierHashInput"))?
            .into(),
        enc_verifier_hash: attr(enc_key, "encryptedVerifierHashValue")
            .ok_or_else(|| anyhow!("缺少 encryptedVerifierHashValue"))?
            .into(),
        enc_key_value: attr(enc_key, "encryptedKeyValue")
            .ok_or_else(|| anyhow!("缺少 encryptedKeyValue"))?
            .into(),
        enc_hmac_key: data_integrity
            .and_then(|di| attr(di, "encryptedHmacKey"))
            .map(str::to_string),
        enc_hmac_value: data_integrity
            .and_then(|di| attr(di, "encryptedHmacValue"))
            .map(str::to_string),
    })
}

fn random_bytes(n: usize) -> Result<Vec<u8>> {
    let mut v = vec![0u8; n];
    getrandom::fill(&mut v).map_err(|e| anyhow!("系统随机数失败：{e}"))?;
    Ok(v)
}

/// 计算加密 CFB 字节流的首尾指纹（与 `xlsx::encrypted_file_key` 保持字节级一致）：
/// `SHA256(len_le64 || head[..8192] || tail[len-4096..])`。
pub(crate) fn cfb_fingerprint_bytes(bytes: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let len = bytes.len() as u64;
    let mut hasher = Sha256::new();
    hasher.update(len.to_le_bytes());
    let hn = bytes.len().min(8192);
    hasher.update(&bytes[..hn]);
    if bytes.len() > 8192 {
        let tail_start = bytes.len().saturating_sub(4096).max(hn);
        hasher.update(&bytes[tail_start..]);
    }
    hasher.finalize().into()
}

/// 加密写盘后的内存产物与校验摘要，供 `save_atomic_model` 直接复用，
/// 免去写完 `staged` 后立刻重开读回（避免触发 Windows Defender 二次全量扫描与重复 `sync_all`）。
pub(crate) struct EncryptedStageMeta {
    pub(crate) len: u64,
    pub(crate) fingerprint: [u8; 32],
    pub(crate) digest: [u8; 32],
    pub(crate) bytes: Vec<u8>,
}

/// 把明文 xlsx 加密写成 CFB 容器（Agile，AES-256-CBC/SHA-512），始终经临时文件原子替换。
pub fn encrypt(path: &Path, plain: &[u8], settings: &EncryptionSettings) -> Result<()> {
    encrypt_to_path(path, None, plain, settings, true, None).map(|_| ())
}

/// 同 `encrypt`，并在内存构建 CFB 时顺手校验必要流并返回 `EncryptedStageMeta`，
/// 让原子保存直接复用内存字节与 SHA-256，免去立即二次 `File::open` 重读刚写出的 CFB 文件；
/// 当 `path` 本身就是原子保存创建的空暂存文件时直接顺序写盘 + `sync_all()`，避免冗余的 `.~cipher-` 二次改名开销。
#[cfg(test)]
pub(crate) fn encrypt_with_fingerprint(
    path: &Path,
    plain: &[u8],
    settings: &EncryptionSettings,
) -> Result<Option<EncryptedStageMeta>> {
    encrypt_to_path(path, None, plain, settings, false, None)
}

pub(crate) fn encrypt_with_fingerprint_cached(
    path: &Path,
    logical_target: Option<&Path>,
    plain: &[u8],
    settings: &EncryptionSettings,
    cache: Option<&DerivedKeyCache>,
) -> Result<Option<EncryptedStageMeta>> {
    encrypt_to_path(path, logical_target, plain, settings, false, cache)
}

#[allow(clippy::too_many_arguments)]
fn build_agile_encryption_info(
    spin: u32,
    salt_pkg: &[u8],
    salt_key: &[u8],
    enc_hmac_key: &[u8],
    enc_hmac_value: &[u8],
    enc_verifier: &[u8],
    enc_hash: &[u8],
    enc_key: &[u8],
) -> Vec<u8> {
    let b64s = |v: &[u8]| base64::engine::general_purpose::STANDARD.encode(v);
    let xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\r\n\
<encryption xmlns=\"http://schemas.microsoft.com/office/2006/encryption\" \
xmlns:p=\"http://schemas.microsoft.com/office/2006/keyEncryptor/password\">\
<keyData saltSize=\"16\" blockSize=\"16\" keyBits=\"256\" hashSize=\"64\" \
cipherAlgorithm=\"AES\" cipherChaining=\"ChainingModeCBC\" hashAlgorithm=\"SHA512\" \
saltValue=\"{salt_pkg}\"/>\
<dataIntegrity encryptedHmacKey=\"{hmac_key}\" encryptedHmacValue=\"{hmac_value}\"/>\
<keyEncryptors><keyEncryptor uri=\"http://schemas.microsoft.com/office/2006/keyEncryptor/password\">\
<p:encryptedKey spinCount=\"{spin}\" saltSize=\"16\" blockSize=\"16\" keyBits=\"256\" hashSize=\"64\" \
cipherAlgorithm=\"AES\" cipherChaining=\"ChainingModeCBC\" hashAlgorithm=\"SHA512\" \
saltValue=\"{salt_key}\" encryptedVerifierHashInput=\"{evi}\" \
encryptedVerifierHashValue=\"{evh}\" encryptedKeyValue=\"{ekv}\"/>\
</keyEncryptor></keyEncryptors></encryption>",
        salt_pkg = b64s(salt_pkg),
        hmac_key = b64s(enc_hmac_key),
        hmac_value = b64s(enc_hmac_value),
        salt_key = b64s(salt_key),
        evi = b64s(enc_verifier),
        evh = b64s(enc_hash),
        ekv = b64s(enc_key),
    );
    let mut info = vec![0x04u8, 0x00, 0x04, 0x00, 0x40, 0x00, 0x00, 0x00];
    info.extend_from_slice(xml.as_bytes());
    info
}

fn hmac_integrity_iv(salt_pkg: &[u8], block: &[u8; 8]) -> [u8; 16] {
    let mut d = Sha512::new();
    d.update(salt_pkg);
    d.update(block);
    let h = d.finalize();
    let mut iv = [0u8; 16];
    iv.copy_from_slice(&h[..16]);
    iv
}

/// Stream-encrypt a plaintext file in 4 KiB segments directly into a CFB container without
/// materializing the full plaintext or ciphertext in RAM (>64 MiB saves).
pub(crate) fn encrypt_file_cached(
    path: &Path,
    logical_target: Option<&Path>,
    plain_path: &Path,
    settings: &EncryptionSettings,
    cache: Option<&DerivedKeyCache>,
) -> Result<()> {
    use aes::cipher::KeyInit;

    let plain_file = std::fs::File::open(plain_path)
        .with_context(|| format!("读取临时明文失败：{}", plain_path.display()))?;
    let plain_len = plain_file.metadata()?.len();
    let len_header = plain_len.to_le_bytes();
    let n_segs = plain_len.div_ceil(SEGMENT as u64);
    let enc_payload_len = if n_segs == 0 {
        0u64
    } else {
        let last_len = plain_len - (n_segs - 1) * SEGMENT as u64;
        (n_segs - 1) * SEGMENT as u64 + last_len.div_ceil(16) * 16
    };
    let pkg_total_len = 8u64
        .checked_add(enc_payload_len)
        .ok_or_else(|| anyhow!("加密包体积溢出"))?;

    let spin = settings.spin.max(1);
    let target_scope = logical_target.map(normalize_target_scope);
    let cached_kdf = match (cache, target_scope.as_deref()) {
        (Some(c), Some(scope)) => c.lookup_encrypt(scope, spin, &settings.password),
        _ => None,
    };
    let (salt, h, enc_verifier, enc_hash) = if let Some(hit) = cached_kdf {
        hit
    } else {
        if let Some(c) = cache {
            c.record_miss();
        }
        let mut salt_arr = [0u8; 16];
        getrandom::fill(&mut salt_arr).map_err(|e| anyhow!("系统随机数失败：{e}"))?;
        let salt = ZeroizingArray::new(salt_arr);
        let verifier = ZeroizingVec::new(random_bytes(16)?);
        let h = ZeroizingArray::new(hash_final(&settings.password, salt.as_slice(), spin));
        let k_verifier = ZeroizingVec::new(derive_key(&h.0, &BLOCK_VERIFIER_INPUT, 32));
        let k_hash = ZeroizingVec::new(derive_key(&h.0, &BLOCK_VERIFIER_HASH, 32));
        let enc_verifier = aes_cbc_encrypt(k_verifier.as_slice(), salt.as_slice(), verifier.as_slice())?;
        let mut d = Sha512::new();
        d.update(verifier.as_slice());
        let vhash = ZeroizingArray::new(d.finalize().into());
        let enc_hash = aes_cbc_encrypt(k_hash.as_slice(), salt.as_slice(), vhash.as_slice())?;
        if let (Some(c), Some(scope)) = (cache, target_scope) {
            c.store_encrypt(
                scope,
                spin,
                &settings.password,
                salt.0,
                h.0,
                enc_verifier.clone(),
                enc_hash.clone(),
            );
        }
        (salt, h, enc_verifier, enc_hash)
    };

    let salt_pkg = random_bytes(16)?;
    let key = ZeroizingVec::new(random_bytes(32)?);
    let hmac_key = ZeroizingVec::new(random_bytes(64)?);
    let k_value = ZeroizingVec::new(derive_key(&h.0, &BLOCK_KEY_VALUE, 32));
    let enc_key = aes_cbc_encrypt(k_value.as_slice(), salt.as_slice(), key.as_slice())?;
    let cipher = aes::Aes256::new_from_slice(key.as_slice()).map_err(|e| anyhow!("AES key: {e}"))?;
    let iv_gen = SegmentIvGen::new(&salt_pkg);

    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir)?;

    let write_streaming_cfb = |writer: &mut dyn WriteSeek,
                               reader: &mut std::io::BufReader<std::fs::File>|
     -> Result<()> {
        let mut cf =
            cfb::CompoundFile::create(writer).map_err(|e| anyhow!("创建 CFB 失败：{e}"))?;
        cf.create_storage_all("\u{6}DataSpaces")?;
        cf.create_storage_all("\u{6}DataSpaces/DataSpaceInfo")?;
        cf.create_storage_all("\u{6}DataSpaces/TransformInfo")?;
        cf.create_storage_all("\u{6}DataSpaces/TransformInfo/StrongEncryptionTransform")?;
        for (name, data) in dataspaces_templates() {
            let mut st = cf.create_stream(*name)?;
            st.set_len(data.len() as u64)?;
            st.seek(std::io::SeekFrom::Start(0))?;
            st.write_all(data)?;
        }

        let mut hmac = StreamingHmac::new(HashAlg::Sha512, hmac_key.as_slice());
        hmac.update(&len_header);
        {
            let mut s = cf.create_stream("EncryptedPackage")?;
            s.set_len(pkg_total_len)?;
            s.seek(std::io::SeekFrom::Start(0))?;
            s.write_all(&len_header)?;
            let mut in_buf = [0u8; SEGMENT];
            let mut ct_buf = [0u8; SEGMENT];
            let mut seg_idx: u32 = 0;
            let mut total_read: u64 = 0;
            loop {
                let n = read_segment(reader, &mut in_buf)?;
                if n == 0 {
                    break;
                }
                total_read = total_read
                    .checked_add(n as u64)
                    .ok_or_else(|| anyhow!("明文流长度溢出"))?;
                if total_read > plain_len {
                    zeroize_bytes(&mut in_buf);
                    bail!("临时明文在流式加密期间发生膨胀");
                }
                let ct_len = n.div_ceil(16) * 16;
                let iv = iv_gen.iv(seg_idx);
                encrypt_chunk_into(&cipher, &iv, &in_buf[..n], &mut ct_buf[..ct_len]);
                hmac.update(&ct_buf[..ct_len]);
                s.write_all(&ct_buf[..ct_len])?;
                seg_idx = seg_idx.wrapping_add(1);
            }
            zeroize_bytes(&mut in_buf);
            if total_read != plain_len {
                bail!("临时明文在流式加密期间长度变化（期望 {plain_len}，实际 {total_read}）");
            }
        }

        let hmac_value = ZeroizingVec::new(hmac.finalize());
        let iv1 = hmac_integrity_iv(&salt_pkg, &BLOCK_HMAC_KEY);
        let iv2 = hmac_integrity_iv(&salt_pkg, &BLOCK_HMAC_VALUE);
        let mut enc_hmac_key = vec![0u8; hmac_key.as_slice().len()];
        encrypt_chunk_into(&cipher, &iv1, hmac_key.as_slice(), &mut enc_hmac_key);
        let mut enc_hmac_value = vec![0u8; hmac_value.as_slice().len()];
        encrypt_chunk_into(&cipher, &iv2, hmac_value.as_slice(), &mut enc_hmac_value);
        let info = build_agile_encryption_info(
            spin,
            &salt_pkg,
            salt.as_slice(),
            &enc_hmac_key,
            &enc_hmac_value,
            &enc_verifier,
            &enc_hash,
            &enc_key,
        );
        {
            let mut s = cf.create_stream("EncryptionInfo")?;
            s.set_len(info.len() as u64)?;
            s.seek(std::io::SeekFrom::Start(0))?;
            s.write_all(&info)?;
        }
        cf.flush()?;
        Ok(())
    };

    let mut plain_reader = std::io::BufReader::with_capacity(256 * 1024, plain_file);
    let write_directly = std::fs::metadata(path).map_or(true, |m| m.is_file() && m.len() == 0);
    if write_directly {
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)
            .with_context(|| format!("写入 {} 失败", path.display()))?;
        let mut bw = BufferedReadWriteFile::new(f);
        write_streaming_cfb(&mut bw, &mut plain_reader)?;
        let mut f = bw.into_inner()?;
        f.flush()?;
        f.sync_all()?;
    } else {
        let mut staged = tempfile::Builder::new().prefix(".~cipher-").tempfile_in(dir)?;
        {
            let mut bw = BufferedReadWriteFile::new(staged.as_file_mut());
            write_streaming_cfb(&mut bw, &mut plain_reader)?;
            bw.flush()?;
        }
        staged.as_file_mut().flush()?;
        staged.as_file().sync_all()?;
        staged
            .persist(path)
            .with_context(|| format!("写入 {} 失败", path.display()))?;
    }
    Ok(())
}

fn encrypt_to_path(
    path: &Path,
    logical_target: Option<&Path>,
    plain: &[u8],
    settings: &EncryptionSettings,
    force_atomic_temp: bool,
    cache: Option<&DerivedKeyCache>,
) -> Result<Option<EncryptedStageMeta>> {
    use aes::cipher::KeyInit;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Condvar, Mutex};

    let spin = settings.spin.max(1);
    let target_scope = logical_target.map(normalize_target_scope);
    let cached_kdf = match (cache, target_scope.as_deref()) {
        (Some(c), Some(scope)) => c.lookup_encrypt(scope, spin, &settings.password),
        _ => None,
    };
    let salt = match &cached_kdf {
        Some((s, _, _, _)) => ZeroizingArray::new(s.0),
        None => {
            if let Some(c) = cache {
                c.record_miss();
            }
            let mut salt_arr = [0u8; 16];
            getrandom::fill(&mut salt_arr).map_err(|e| anyhow!("系统随机数失败：{e}"))?;
            ZeroizingArray::new(salt_arr)
        }
    };
    let salt_pkg = random_bytes(16)?;  // 包分段 IV（每次保存独立随机）
    let key = ZeroizingVec::new(random_bytes(32)?);       // 每次保存独立随机 DEK
    let hmac_key = ZeroizingVec::new(random_bytes(64)?);  // 每次保存独立随机 HMAC 密钥
    let cipher = aes::Aes256::new_from_slice(key.as_slice()).map_err(|e| anyhow!("AES key: {e}"))?;

    // 包：8 字节长度 + 4096 字节分段；在常驻线程池中一次性扁平并行执行：
    // 10 万轮口令 KDF（若未命中缓存） || 多核 AES-256-CBC 分块加密 -> 流式 HMAC-SHA512（零嵌套 OS 线程、零整包 pkg 拷贝）。
    let len_header = (plain.len() as u64).to_le_bytes();
    let n_segs = plain.len().div_ceil(SEGMENT);
    let enc_payload_len = if n_segs == 0 {
        0
    } else {
        let last_len = plain.len() - (n_segs - 1) * SEGMENT;
        (n_segs - 1) * SEGMENT + last_len.div_ceil(16) * 16
    };
    let pkg_total_len = 8 + enc_payload_len;

    const CHUNK_SEGS: usize = 16; // 64 KiB per work unit
    let total_chunks = n_segs.div_ceil(CHUNK_SEGS);
    let iv_gen = SegmentIvGen::new(&salt_pkg);
    let workers = segment_workers(plain.len(), n_segs);
    let need_kdf = cached_kdf.is_none();

    let (h, hmac_value, mut enc_chunks) = {
        let kdf_claimed = AtomicBool::new(!need_kdf);
        let h_slot: Mutex<Option<[u8; 64]>> = Mutex::new(cached_kdf.as_ref().map(|(_, h, _, _)| h.0));
        let hmac_slot: Mutex<Option<[u8; 64]>> = Mutex::new(None);
        let chunk_slots: Vec<Mutex<Option<Vec<u8>>>> =
            (0..total_chunks).map(|_| Mutex::new(None)).collect();
        let next_chunk = AtomicUsize::new(0);
        let done_state = (Mutex::new(0usize), Condvar::new());
        let cipher_ref = &cipher;
        let iv_gen_ref = &iv_gen;
        let hmac_key_ref = hmac_key.as_slice();
        let salt_ref = salt.as_slice();
        let password_ref = settings.password.as_str();

        let encrypt_one_chunk = |chunk_idx: usize| {
            let seg_start = chunk_idx * CHUNK_SEGS;
            let seg_end = (seg_start + CHUNK_SEGS).min(n_segs);
            let src_start = seg_start * SEGMENT;
            let src_end = (seg_end * SEGMENT).min(plain.len());
            let src_slice = &plain[src_start..src_end];
            let out_len = if seg_end == n_segs {
                let last_len = plain.len() - (n_segs - 1) * SEGMENT;
                (seg_end - 1 - seg_start) * SEGMENT + last_len.div_ceil(16) * 16
            } else {
                (seg_end - seg_start) * SEGMENT
            };
            let mut buf = vec![0u8; out_len];
            for (local_i, seg) in src_slice.chunks(SEGMENT).enumerate() {
                let dst_off = local_i * SEGMENT;
                let dst_len = seg.len().div_ceil(16) * 16;
                let iv = iv_gen_ref.iv((seg_start + local_i) as u32);
                encrypt_chunk_into(cipher_ref, &iv, seg, &mut buf[dst_off..dst_off + dst_len]);
            }
            *chunk_slots[chunk_idx].lock().unwrap() = Some(buf);
            let mut done = done_state.0.lock().unwrap();
            *done += 1;
            if *done == total_chunks {
                done_state.1.notify_one();
            }
        };

        let requested = crypto_parallel_cap(usize::from(need_kdf) + workers);
        crate::formula::pool::run_parallel(requested, |tid| {
            if tid >= 1 && !kdf_claimed.swap(true, Ordering::AcqRel) {
                let res = hash_final(password_ref, salt_ref, spin);
                *h_slot.lock().unwrap() = Some(res);
                // After finishing KDF, assist with any remaining AES chunks.
                loop {
                    let idx = next_chunk.fetch_add(1, Ordering::Relaxed);
                    if idx >= total_chunks {
                        break;
                    }
                    encrypt_one_chunk(idx);
                }
                return;
            }
            loop {
                let idx = next_chunk.fetch_add(1, Ordering::Relaxed);
                if idx >= total_chunks {
                    break;
                }
                encrypt_one_chunk(idx);
            }
            if tid == 0 {
                // Wait only for in-flight AES chunks (not KDF!), then compute streaming HMAC-SHA512
                // while helper 1 is still finishing the 100k-round KDF.
                if total_chunks > 0 {
                    let mut done = done_state.0.lock().unwrap();
                    while *done < total_chunks {
                        done = done_state.1.wait(done).unwrap();
                    }
                }
                let mut k = ZeroizingArray::new([0u8; 128]);
                k.0[..hmac_key_ref.len()].copy_from_slice(hmac_key_ref);
                let mut ipad = ZeroizingArray::new([0x36u8; 128]);
                let mut opad = ZeroizingArray::new([0x5cu8; 128]);
                for i in 0..128 {
                    ipad.0[i] ^= k.0[i];
                    opad.0[i] ^= k.0[i];
                }
                let mut inner = Sha512::new();
                inner.update(ipad.as_slice());
                inner.update(len_header);
                for slot in &chunk_slots {
                    let guard = slot.lock().unwrap();
                    if let Some(chunk) = guard.as_deref() {
                        inner.update(chunk);
                    }
                }
                let ih = inner.finalize();
                let mut outer = Sha512::new();
                outer.update(opad.as_slice());
                outer.update(ih);
                *hmac_slot.lock().unwrap() = Some(outer.finalize().into());

                // Fallback if no helper joined the pool (single-threaded / nested call).
                if !kdf_claimed.swap(true, Ordering::AcqRel) {
                    let res = hash_final(password_ref, salt_ref, spin);
                    *h_slot.lock().unwrap() = Some(res);
                }
            }
        });

        let enc_chunks: Vec<Vec<u8>> = chunk_slots
            .into_iter()
            .map(|s| s.into_inner().unwrap().unwrap_or_default())
            .collect();
        let hmac_val = hmac_slot
            .into_inner()
            .unwrap()
            .unwrap_or_else(|| hmac_sha512_chunks(hmac_key.as_slice(), &len_header, &enc_chunks));
        let h = ZeroizingArray::new(h_slot.into_inner().unwrap().expect("kdf result missing"));
        (h, hmac_val, enc_chunks)
    };

    let k_value = ZeroizingVec::new(derive_key(&h.0, &BLOCK_KEY_VALUE, 32));
    let (enc_verifier, enc_hash) = if let Some((_, _, evi, evh)) = cached_kdf {
        (evi, evh)
    } else {
        let verifier = ZeroizingVec::new(random_bytes(16)?);
        let k_verifier = ZeroizingVec::new(derive_key(&h.0, &BLOCK_VERIFIER_INPUT, 32));
        let k_hash = ZeroizingVec::new(derive_key(&h.0, &BLOCK_VERIFIER_HASH, 32));
        let enc_verifier = aes_cbc_encrypt(k_verifier.as_slice(), salt.as_slice(), verifier.as_slice())?;
        let mut d = Sha512::new();
        d.update(verifier.as_slice());
        let vhash = ZeroizingArray::new(d.finalize().into());
        let enc_hash = aes_cbc_encrypt(k_hash.as_slice(), salt.as_slice(), vhash.as_slice())?;
        if let (Some(c), Some(scope)) = (cache, target_scope) {
            c.store_encrypt(
                scope,
                spin,
                &settings.password,
                salt.0,
                h.0,
                enc_verifier.clone(),
                enc_hash.clone(),
            );
        }
        (enc_verifier, enc_hash)
    };
    let enc_key = aes_cbc_encrypt(k_value.as_slice(), salt.as_slice(), key.as_slice())?;

    let iv1 = hmac_integrity_iv(&salt_pkg, &BLOCK_HMAC_KEY);
    let iv2 = hmac_integrity_iv(&salt_pkg, &BLOCK_HMAC_VALUE);
    let mut enc_hmac_key = vec![0u8; hmac_key.as_slice().len()];
    encrypt_chunk_into(&cipher, &iv1, hmac_key.as_slice(), &mut enc_hmac_key);
    let mut enc_hmac_value = vec![0u8; hmac_value.len()];
    encrypt_chunk_into(&cipher, &iv2, &hmac_value, &mut enc_hmac_value);
    let info = build_agile_encryption_info(
        spin,
        &salt_pkg,
        salt.as_slice(),
        &enc_hmac_key,
        &enc_hmac_value,
        &enc_verifier,
        &enc_hash,
        &enc_key,
    );

    let dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir)?;
    let write_cfb = |writer: &mut dyn WriteSeek, enc_chunks: &mut Vec<Vec<u8>>| -> Result<()> {
        let mut cf = cfb::CompoundFile::create(writer)
            .map_err(|e| anyhow!("创建 CFB 失败：{e}"))?;
        // DataSpaces：Excel 打开强加密文件必需
        cf.create_storage_all("\u{6}DataSpaces")?;
        cf.create_storage_all("\u{6}DataSpaces/DataSpaceInfo")?;
        cf.create_storage_all("\u{6}DataSpaces/TransformInfo")?;
        cf.create_storage_all("\u{6}DataSpaces/TransformInfo/StrongEncryptionTransform")?;
        for (name, data) in dataspaces_templates() {
            let mut st = cf.create_stream(*name)?;
            st.set_len(data.len() as u64)?;
            st.seek(std::io::SeekFrom::Start(0))?;
            st.write_all(data)?;
        }
        {
            let mut s = cf.create_stream("EncryptionInfo")?;
            s.set_len(info.len() as u64)?;
            s.seek(std::io::SeekFrom::Start(0))?;
            s.write_all(&info)?;
        }
        {
            let mut s = cf.create_stream("EncryptedPackage")?;
            s.set_len(pkg_total_len as u64)?;
            s.seek(std::io::SeekFrom::Start(0))?;
            s.write_all(&len_header)?;
            // Drain and drop each 64 KiB encrypted chunk immediately after writing so
            // `enc_chunks` shrinks as the CFB container grows (eliminating the 2x duplicate peak).
            for slot in enc_chunks.iter_mut() {
                let chunk = std::mem::take(slot);
                s.write_all(&chunk)?;
                drop(chunk);
            }
            enc_chunks.clear();
            enc_chunks.shrink_to_fit();
        }
        cf.flush()?;
        Ok(())
    };

    // When `encrypt_with_fingerprint` is invoked by `xlsx::save_atomic_model` targeting an already
    // isolated empty staging file, write + sync directly to avoid redundant `.~cipher-` tempfile
    // creation and rename churn. Public `encrypt()` or existing non-empty targets still use
    // atomic `.~cipher-` tempfile + `persist()`.
    let write_directly = !force_atomic_temp
        && std::fs::metadata(path).map_or(true, |m| m.is_file() && m.len() == 0);

    let meta_info = if pkg_total_len <= 64 * 1024 * 1024 {
        // 内存构建 CFB 再一次性顺序写出，消除 Windows 上数百次 512B/4KB 随机 seek/write 系统调用；
        // 同时在写出过程中逐块释放 `enc_chunks`，避免 `enc_chunks` + `cfb_bytes` 同时双份驻留内存。
        let mut mem = std::io::Cursor::new(Vec::with_capacity(pkg_total_len + 32 * 1024));
        write_cfb(&mut mem, &mut enc_chunks)?;
        drop(enc_chunks);
        let cfb_bytes = mem.into_inner();
        // O(1) header + size sanity check on the freshly flushed in-memory CFB container
        // (avoids re-parsing the entire FAT sector chain via `CompoundFile::open`).
        if !cfb_bytes.starts_with(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1])
            || info.len() < 8
            || pkg_total_len < 8
            || cfb_bytes.len() < 512 + pkg_total_len
        {
            bail!(
                "生成的加密流长度异常（cfb={}, EncryptionInfo={}, EncryptedPackage={}）",
                cfb_bytes.len(),
                info.len(),
                pkg_total_len
            );
        }
        let fp = cfb_fingerprint_bytes(&cfb_bytes);
        let digest: [u8; 32] = Sha256::digest(&cfb_bytes).into();
        let total_len = cfb_bytes.len() as u64;
        if write_directly {
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(path)
                .with_context(|| format!("写入 {} 失败", path.display()))?;
            f.write_all(&cfb_bytes)?;
            f.flush()?;
            f.sync_all()?;
        } else {
            let mut staged = tempfile::Builder::new().prefix(".~cipher-").tempfile_in(dir)?;
            staged.as_file_mut().write_all(&cfb_bytes)?;
            staged.as_file_mut().flush()?;
            staged.as_file().sync_all()?;
            staged
                .persist(path)
                .with_context(|| format!("写入 {} 失败", path.display()))?;
        }
        Some(EncryptedStageMeta {
            len: total_len,
            fingerprint: fp,
            digest,
            bytes: cfb_bytes,
        })
    } else {
        // >64 MiB: stream CFB sectors through a 256 KiB write-buffered Read+Write+Seek
        // adapter while dropping each encrypted chunk on write, avoiding both unbuffered
        // 4 KiB Windows syscalls and multi-hundred-MiB duplicate RAM peaks.
        if write_directly {
            let f = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(path)
                .with_context(|| format!("写入 {} 失败", path.display()))?;
            let mut bw = BufferedReadWriteFile::new(f);
            write_cfb(&mut bw, &mut enc_chunks)?;
            let mut f = bw.into_inner()?;
            f.flush()?;
            f.sync_all()?;
        } else {
            let mut staged = tempfile::Builder::new().prefix(".~cipher-").tempfile_in(dir)?;
            {
                let mut bw = BufferedReadWriteFile::new(staged.as_file_mut());
                write_cfb(&mut bw, &mut enc_chunks)?;
                bw.flush()?;
            }
            staged.as_file_mut().flush()?;
            staged.as_file().sync_all()?;
            staged
                .persist(path)
                .with_context(|| format!("写入 {} 失败", path.display()))?;
        }
        None
    };
    Ok(meta_info)
}

/// Write-buffered adapter implementing `Read + Write + Seek` for `cfb::CompoundFile`
/// over large files (>64 MiB), coalescing contiguous 4 KiB sector writes into 256 KiB
/// syscalls while automatically flushing before any read or seek.
struct BufferedReadWriteFile<F: Read + Write + Seek> {
    inner: F,
    buf: Vec<u8>,
}

impl<F: Read + Write + Seek> BufferedReadWriteFile<F> {
    const CAP: usize = 256 * 1024;

    fn new(inner: F) -> Self {
        Self {
            inner,
            buf: Vec::with_capacity(Self::CAP),
        }
    }

    fn flush_buf(&mut self) -> std::io::Result<()> {
        if !self.buf.is_empty() {
            self.inner.write_all(&self.buf)?;
            self.buf.clear();
        }
        Ok(())
    }

    fn into_inner(mut self) -> std::io::Result<F> {
        self.flush_buf()?;
        Ok(self.inner)
    }
}

impl<F: Read + Write + Seek> Write for BufferedReadWriteFile<F> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        if data.len() >= Self::CAP {
            self.flush_buf()?;
            self.inner.write_all(data)?;
            return Ok(data.len());
        }
        if self.buf.len() + data.len() > Self::CAP {
            self.flush_buf()?;
        }
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.flush_buf()?;
        self.inner.flush()
    }
}

impl<F: Read + Write + Seek> Read for BufferedReadWriteFile<F> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        self.flush_buf()?;
        self.inner.read(out)
    }
}

impl<F: Read + Write + Seek> Seek for BufferedReadWriteFile<F> {
    fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
        self.flush_buf()?;
        self.inner.seek(pos)
    }
}

trait WriteSeek: Read + Write + Seek {}
impl<T: Read + Write + Seek> WriteSeek for T {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encrypted_workbook_survives_save_and_reload() {
        let dir = std::env::temp_dir().join("sheets_native_crypto");
        std::fs::create_dir_all(&dir).unwrap();
        let plain = dir.join(format!("enc_plain_{}.xlsx", std::process::id()));
        let enc = dir.join(format!("enc_book_{}.xlsx", std::process::id()));
        let _ = std::fs::remove_file(&plain);
        let _ = std::fs::remove_file(&enc);
        let mut wb = crate::model::Workbook::new_blank();
        wb.sheets[0].set(0, 0, crate::model::Cell { value: crate::model::Value::Text("机密".into()), formula: None });
        crate::xlsx::save(&plain, &wb).unwrap();
        let bytes = std::fs::read(&plain).unwrap();
        encrypt(&enc, &bytes, &EncryptionSettings::new("pw-123")).unwrap();
        let mut back = crate::xlsx::load_with_password(&enc, "pw-123").unwrap();
        assert_eq!(back.sheets[0].value(0, 0).display(), "机密");
        assert!(back.encryption.is_some());
        back.sheets[0].set(1, 0, crate::model::Cell { value: crate::model::Value::Text("改过".into()), formula: None });
        let out = dir.join(format!("enc_out_{}.xlsx", std::process::id()));
        let _ = std::fs::remove_file(&out);
        crate::xlsx::save(&out, &back).unwrap();
        assert!(needs_password(&out));
        let again = crate::xlsx::load_with_password(&out, "pw-123").unwrap();
        assert_eq!(again.sheets[0].value(1, 0).display(), "改过");
    }

    #[test]
    fn agile_round_trip_and_wrong_password() {
        let dir = std::env::temp_dir().join("sheets_native_crypto");
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(format!("enc_{}.xlsx", std::process::id()));
        let _ = std::fs::remove_file(&p);
        let plain = b"PK\x03\x04hello-office-encryption".to_vec();
        encrypt(&p, &plain, &EncryptionSettings::new("p@ss word")).unwrap();
        assert!(needs_password(&p));
        verify_password(&p, "p@ss word").unwrap();
        assert!(verify_password(&p, "wrong").is_err());
        assert_eq!(decrypt(&p, "p@ss word").unwrap(), plain);
        let err = decrypt(&p, "wrong").unwrap_err().to_string();
        assert!(err.contains("密码"), "{err}");
    }

    #[test]
    fn compress512_kdf_and_parallel_segments_match_reference() {
        let salt = [0x11u8, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF, 0x00];
        let pw = "Cellan测试Password!2026";
        for spin in [0u32, 1, 17, 257] {
            let fast = hash_final(pw, &salt, spin);
            let mut h = Sha512::new();
            h.update(salt);
            h.update(utf16le(pw));
            let mut slow: [u8; 64] = h.finalize().into();
            for i in 0..spin {
                let mut d = Sha512::new();
                d.update(i.to_le_bytes());
                d.update(slow);
                slow = d.finalize().into();
            }
            assert_eq!(fast, slow, "mismatch at spin={spin}");
        }
        let iv_gen = SegmentIvGen::new(&salt);
        for idx in [0u32, 1, 15, 255, 1024] {
            assert_eq!(iv_gen.iv(idx), segment_iv(&salt, idx));
        }

        // > 64 KB 非 16 字节对齐载荷，触发并行 4 KB 分段加解密
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("big_enc.xlsx");
        let plain: Vec<u8> = (0..(150 * 1024 + 13)).map(|i| ((i * 131 + 17) & 0xFF) as u8).collect();
        encrypt(&p, &plain, &EncryptionSettings { password: pw.into(), spin: 32 }).unwrap();
        verify_password(&p, pw).unwrap();
        assert!(verify_password(&p, "bad").is_err());
        assert_eq!(decrypt(&p, pw).unwrap(), plain);
    }

    #[test]
    fn pool_encrypt_with_fingerprint_direct_and_atomic_paths_roundtrip_and_reject_tamper() {
        let dir = tempfile::tempdir().unwrap();
        let settings = EncryptionSettings {
            password: "VaultCryptoPool!2026".into(),
            spin: 64,
        };

        // 1. Direct write path on an empty pre-created staging file (as used by save_atomic_model)
        //    with > 256 KiB payload (exercises multi-chunk `formula::pool` AES-CBC + streaming HMAC).
        let direct_path = dir.path().join("staged_empty.xlsx");
        std::fs::File::create(&direct_path).unwrap();
        let big_plain: Vec<u8> = (0usize..(300 * 1024 + 7))
            .map(|i| ((i.wrapping_mul(251) ^ (i >> 5)) & 0xFF) as u8)
            .collect();
        let meta = encrypt_with_fingerprint(&direct_path, &big_plain, &settings)
            .expect("direct encrypt_with_fingerprint must succeed")
            .expect("<=64MiB must return EncryptedStageMeta");
        let on_disk = std::fs::read(&direct_path).unwrap();
        assert_eq!(meta.len, on_disk.len() as u64);
        assert_eq!(meta.bytes, on_disk);
        assert_eq!(meta.fingerprint, cfb_fingerprint_bytes(&on_disk));
        let expected_sha: [u8; 32] = Sha256::digest(&on_disk).into();
        assert_eq!(meta.digest, expected_sha);

        // Verify decrypt_with_fingerprint matches on_disk & plaintext identically.
        let (dec_plain, dec_len, dec_fp, dec_sha, dec_raw) =
            decrypt_with_fingerprint(&direct_path, &settings.password).unwrap();
        assert_eq!(dec_plain, big_plain);
        assert_eq!(dec_len, meta.len);
        assert_eq!(dec_fp, meta.fingerprint);
        assert_eq!(dec_sha, meta.digest);
        assert_eq!(dec_raw.as_deref(), Some(on_disk.as_slice()));

        // Verify parallel HMAC rejects a 1-bit ciphertext tamper inside EncryptedPackage.
        let mut tampered = on_disk.clone();
        let flip_pos = tampered.len() / 2;
        tampered[flip_pos] ^= 0x01;
        assert!(
            decrypt_bytes(&tampered, &settings.password).is_err(),
            "1-bit tamper must fail closed on parallel HMAC / CFB verification"
        );

        // 2. Existing non-empty target path exercises atomic `.~cipher-` tempfile + persist.
        let empty_plain: Vec<u8> = Vec::new();
        let meta2 = encrypt_with_fingerprint(&direct_path, &empty_plain, &settings)
            .expect("atomic overwrite encrypt_with_fingerprint must succeed")
            .expect("empty payload returns EncryptedStageMeta");
        assert_eq!(decrypt(&direct_path, &settings.password).unwrap(), empty_plain);
        assert_eq!(meta2.len, std::fs::metadata(&direct_path).unwrap().len());

        // Ensure zero leftover `.~cipher-` temp files remain in the directory.
        for entry in std::fs::read_dir(dir.path()).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            assert!(
                !name.starts_with(".~cipher-"),
                "unexpected leftover temp file: {name}"
            );
        }
    }

    #[test]
    fn autosave_budget_caps_crypto_parallel_workers_and_roundtrips_payload() {
        let manual = crypto_parallel_cap(8);
        let pool = crate::formula::pool::max_workers();
        assert_eq!(manual, 8.min(pool), "manual save respects the persistent pool limit");
        assert_eq!(crypto_parallel_cap(1), 1);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("autosave-enc.xlsx");
        let settings = EncryptionSettings::new("autosave-pw");
        let payload: Vec<u8> = (0..(192 * 1024))
            .map(|i| ((i * 73 + 19) % 251) as u8)
            .collect();

        let (cap_during_autosave, meta) = crate::xlsx::with_autosave_budget(|| {
            let cap = crypto_parallel_cap(16);
            let meta = encrypt_with_fingerprint(&path, &payload, &settings)
                .expect("autosave encrypted write must succeed")
                .expect("small payload must return metadata");
            (cap, meta)
        });
        assert!(
            (1..=2).contains(&cap_during_autosave),
            "autosave budget must cap crypto parallelism to <= 2 workers, got {cap_during_autosave}"
        );
        assert!(cap_during_autosave <= pool);
        assert_eq!(crypto_parallel_cap(8), manual, "autosave budget must restore after closure");

        let decrypted = decrypt(&path, &settings.password).unwrap();
        assert_eq!(decrypted, payload);
        let on_disk = std::fs::read(&path).unwrap();
        assert_eq!(meta.len, on_disk.len() as u64);
        assert_eq!(meta.bytes, on_disk);
    }

    #[test]
    fn buffered_read_write_file_matches_cursor_and_drains_chunks_cleanly() {
        use std::io::{Read, Seek, SeekFrom, Write};
        let mut cursor = std::io::Cursor::new(Vec::<u8>::new());
        let mut bw = BufferedReadWriteFile::new(std::io::Cursor::new(Vec::<u8>::new()));

        let chunk_a = vec![0xABu8; 4096];
        let chunk_b = vec![0xCDu8; 300_000];
        cursor.write_all(&chunk_a).unwrap();
        bw.write_all(&chunk_a).unwrap();
        cursor.write_all(&chunk_b).unwrap();
        bw.write_all(&chunk_b).unwrap();

        // Seek backwards into middle, overwrite, seek again, read back.
        cursor.seek(SeekFrom::Start(2000)).unwrap();
        bw.seek(SeekFrom::Start(2000)).unwrap();
        cursor.write_all(b"PATCHED-BLOCK").unwrap();
        bw.write_all(b"PATCHED-BLOCK").unwrap();

        cursor.seek(SeekFrom::Start(1990)).unwrap();
        bw.seek(SeekFrom::Start(1990)).unwrap();
        let mut got_c = [0u8; 32];
        let mut got_b = [0u8; 32];
        cursor.read_exact(&mut got_c).unwrap();
        bw.read_exact(&mut got_b).unwrap();
        assert_eq!(got_b, got_c);

        bw.flush().unwrap();
        assert_eq!(bw.into_inner().unwrap().into_inner(), cursor.into_inner());

        // Encrypt & decrypt a multi-chunk (>512 KiB) payload exercising chunk draining.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chunk_drain.xlsx");
        let settings = EncryptionSettings::new("drain-pw");
        let payload: Vec<u8> = (0..(512 * 1024 + 137))
            .map(|i| ((i * 29 + 7) % 251) as u8)
            .collect();
        encrypt_with_fingerprint(&path, &payload, &settings).unwrap();
        assert_eq!(decrypt(&path, &settings.password).unwrap(), payload);
    }

    #[test]
    fn derived_key_cache_isolates_documents_invalidates_on_password_and_zeroizes() {
        // Direct zeroize_bytes verification.
        let mut secret = [0xA5u8; 64];
        zeroize_bytes(&mut secret);
        assert!(secret.iter().all(|&b| b == 0), "zeroize_bytes must wipe every byte");

        let dir = tempfile::tempdir().unwrap();
        let target_a = dir.path().join("doc-a.xlsx");
        let target_b = dir.path().join("doc-b.xlsx");
        let cache_a = DerivedKeyCache::new();
        let cache_b = DerivedKeyCache::new();
        let plain = b"PK\x03\x04derived-key-cache-test-payload".to_vec();
        let settings = EncryptionSettings {
            password: "shared-password".into(),
            spin: 64,
        };

        // 1st encrypt on doc A: KDF miss -> populates cache_a.
        encrypt_with_fingerprint_cached(&target_a, Some(&target_a), &plain, &settings, Some(&cache_a))
            .unwrap();
        assert_eq!(cache_a.kdf_stats(), (0, 1));

        // 2nd encrypt on doc A with same password & target: KDF hit (0 new misses).
        encrypt_with_fingerprint_cached(&target_a, Some(&target_a), &plain, &settings, Some(&cache_a))
            .unwrap();
        assert_eq!(cache_a.kdf_stats(), (1, 1));

        // Decrypting doc A with cache_a hits the decrypt slot (0 new misses).
        assert_eq!(decrypt_cached(&target_a, "shared-password", Some(&cache_a)).unwrap(), plain);
        assert_eq!(cache_a.kdf_stats(), (2, 1));

        // Separate document cache_b with identical password must NOT share cache_a.
        encrypt_with_fingerprint_cached(&target_b, Some(&target_b), &plain, &settings, Some(&cache_b))
            .unwrap();
        assert_eq!(cache_b.kdf_stats(), (0, 1));

        // Wrong password must fail and never hit cache_a.
        assert!(decrypt_cached(&target_a, "wrong-password", Some(&cache_a)).is_err());

        // clear() wipes cached keys so the next operation misses KDF.
        cache_a.clear();
        cache_a.reset_kdf_stats();
        assert_eq!(decrypt_cached(&target_a, "shared-password", Some(&cache_a)).unwrap(), plain);
        assert_eq!(cache_a.kdf_stats(), (0, 1));
    }

    #[test]
    fn streaming_4kib_encrypt_and_decrypt_roundtrip_and_reject_tamper() {
        let dir = tempfile::tempdir().unwrap();
        let settings = EncryptionSettings {
            password: "StreamCrypto!2026".into(),
            spin: 64,
        };
        let cache = DerivedKeyCache::new();

        // 1) Streaming encrypt -> standard decrypt + streaming decrypt (empty, 1B, >150 KiB non-aligned).
        for (tag, payload) in [
            ("empty", Vec::new()),
            ("one", vec![0x42u8]),
            (
                "multi",
                (0usize..(150 * 1024 + 13))
                    .map(|i| ((i.wrapping_mul(131) ^ (i >> 3)) & 0xFF) as u8)
                    .collect(),
            ),
        ] {
            let plain_in = dir.path().join(format!("in-{tag}.xlsx"));
            let cipher_out = dir.path().join(format!("enc-{tag}.xlsx"));
            let plain_out = dir.path().join(format!("dec-{tag}.xlsx"));
            std::fs::write(&plain_in, &payload).unwrap();

            encrypt_file_cached(
                &cipher_out,
                Some(&cipher_out),
                &plain_in,
                &settings,
                Some(&cache),
            )
            .unwrap();
            verify_password(&cipher_out, &settings.password).unwrap();
            assert!(verify_password(&cipher_out, "bad-pw").is_err());
            assert_eq!(decrypt(&cipher_out, &settings.password).unwrap(), payload);

            // Streaming decrypt must hit the derived key cached by encrypt_file_cached.
            cache.reset_kdf_stats();
            decrypt_to_file_cached(&cipher_out, &plain_out, &settings.password, Some(&cache))
                .unwrap();
            assert_eq!(cache.kdf_stats(), (1, 0), "streaming decrypt of {tag} must reuse KDF");
            assert_eq!(std::fs::read(&plain_out).unwrap(), payload);
        }

        // 2) Streaming decrypt rejects 1-bit ciphertext tamper and removes partial plaintext output.
        let cipher_multi = dir.path().join("enc-multi.xlsx");
        let tampered = dir.path().join("enc-tampered.xlsx");
        let mut raw = std::fs::read(&cipher_multi).unwrap();
        let mid = raw.len() / 2;
        raw[mid] ^= 0x01;
        std::fs::write(&tampered, &raw).unwrap();
        let dec_bad = dir.path().join("dec-bad.xlsx");
        assert!(
            decrypt_to_file_cached(&tampered, &dec_bad, &settings.password, None).is_err(),
            "tampered ciphertext must fail closed in streaming decrypt"
        );
        assert!(!dec_bad.exists(), "failed streaming decrypt must delete partial plaintext");

        // 3) Streaming decrypt also supports Agile AES-128/SHA-256 and Excel 2007 Standard Encryption.
        let sample: Vec<u8> = (0usize..(10 * 1024 + 5)).map(|i| (i % 251) as u8).collect();
        let agile128 = dir.path().join("agile128.xlsx");
        std::fs::write(
            &agile128,
            encrypt_agile_bytes_with(&sample, "pw128", 128, "SHA256", 32).unwrap(),
        )
        .unwrap();
        let out128 = dir.path().join("out128.xlsx");
        let cache128 = DerivedKeyCache::new();
        decrypt_to_file_cached(&agile128, &out128, "pw128", Some(&cache128)).unwrap();
        assert_eq!(std::fs::read(&out128).unwrap(), sample);
        assert_eq!(cache128.kdf_stats(), (0, 1));
        decrypt_to_file_cached(&agile128, &out128, "pw128", Some(&cache128)).unwrap();
        assert_eq!(cache128.kdf_stats(), (1, 1));

        let std_path = dir.path().join("standard.xlsx");
        std::fs::write(&std_path, encrypt_standard_bytes(&sample, "pwstd").unwrap()).unwrap();
        let out_std = dir.path().join("out-std.xlsx");
        let cache_std = DerivedKeyCache::new();
        decrypt_to_file_cached(&std_path, &out_std, "pwstd", Some(&cache_std)).unwrap();
        assert_eq!(std::fs::read(&out_std).unwrap(), sample);
        assert_eq!(cache_std.kdf_stats(), (0, 1));
        decrypt_to_file_cached(&std_path, &out_std, "pwstd", Some(&cache_std)).unwrap();
        assert_eq!(cache_std.kdf_stats(), (1, 1));
    }
}
