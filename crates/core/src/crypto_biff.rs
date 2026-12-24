//! Read password-encrypted BIFF8 workbook streams (MS-XLS 2.2.10 and MS-OFFCRYPTO 2.3.5/6).
use super::{HashAlg, utf16le};
use anyhow::{Context, Result, bail, ensure};
use md5::{Digest, Md5};
use std::io::{Cursor, Read, Seek, SeekFrom, Write};

#[path = "biff_xor.rs"]
mod xor;
const FILEPASS: u16 = 0x002f;
/// Well-known MS-XLS default password used by Excel and WPS when protecting
/// workbook structure or write reservation without a user open password.
pub(crate) const DEFAULT_PASSWORD: &str = "VelvetSweatshop";

fn word(b: &[u8], at: usize) -> Result<u16> {
    Ok(u16::from_le_bytes(
        b.get(at..at + 2).context("XLS 加密参数截断")?.try_into()?,
    ))
}
fn dword(b: &[u8], at: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(
        b.get(at..at + 4).context("XLS 加密参数截断")?.try_into()?,
    ))
}

fn stream_name<R: Read + Seek>(cf: &cfb::CompoundFile<R>) -> Option<&'static str> {
    ["Workbook", "Book"].into_iter().find(|n| cf.is_stream(n))
}

fn filepass<R: Read + Seek>(cf: &mut cfb::CompoundFile<R>) -> Option<Vec<u8>> {
    let mut stream = cf.open_stream(stream_name(cf)?).ok()?;
    let mut hdr = [0; 4];
    // BIFF8 Globals begins BOF [WriteProtect] [FilePass].
    loop {
        stream.read_exact(&mut hdr).ok()?;
        let size = u16::from_le_bytes([hdr[2], hdr[3]]);
        match u16::from_le_bytes([hdr[0], hdr[1]]) {
            FILEPASS => {
                let mut b = vec![0; size as usize];
                stream.read_exact(&mut b).ok()?;
                return Some(b);
            }
            0x0809 | 0x0086 => {
                stream.seek(SeekFrom::Current(i64::from(size))).ok()?;
            }
            _ => return None,
        }
    }
}

fn has_default_password<R: Read + Seek>(cf: &mut cfb::CompoundFile<R>) -> bool {
    filepass(cf).is_some_and(|info| verified_key(&info, DEFAULT_PASSWORD).is_ok())
}

pub(crate) fn uses_default_password(path: &std::path::Path) -> bool {
    cfb::open(path).is_ok_and(|mut cf| has_default_password(&mut cf))
}

pub(super) fn encrypted<R: Read + Seek>(cf: &mut cfb::CompoundFile<R>) -> bool {
    filepass(cf).is_some_and(|info| verified_key(&info, DEFAULT_PASSWORD).is_err())
}

/// Transparently decrypt a raw BIFF8 Workbook/Book stream in-memory if it is
/// encrypted with the MS-XLS default password (`VelvetSweatshop`). Returns whether it was:
/// on `false` the stream is untouched, and still ciphertext if it carries a `FILEPASS`.
pub(crate) fn decrypt_workbook_stream_if_default(raw: &mut [u8]) -> Result<bool> {
    let mut at = 0usize;
    let mut fp_body: Option<Vec<u8>> = None;
    while at + 4 <= raw.len() {
        let id = word(raw, at)?;
        let len = usize::from(word(raw, at + 2)?);
        let next = at + 4 + len;
        if next > raw.len() {
            break;
        }
        match id {
            FILEPASS => {
                fp_body = Some(raw[at + 4..next].to_vec());
                break;
            }
            0x0809 | 0x0086 => at = next,
            _ => break,
        }
    }
    if let Some(info) = fp_body
        && let Ok(key) = verified_key(&info, DEFAULT_PASSWORD)
    {
        transform_stream(raw, &key, false)?;
        return Ok(true);
    }
    Ok(false)
}

enum Key {
    Xor([u8; 16]),
    Standard(Vec<u8>),
    CryptoApi(Vec<u8>, usize),
}
impl Key {
    fn block(&self, index: u32) -> Vec<u8> {
        match self {
            Self::Xor(_) => unreachable!("XOR does not use RC4 blocks"),
            Self::Standard(h) => {
                Md5::digest([h.as_slice(), &index.to_le_bytes()].concat()).to_vec()
            }
            Self::CryptoApi(h, n) => {
                let mut key = HashAlg::Sha1.hash_slices(&[h, &index.to_le_bytes()]);
                key.truncate(*n);
                if *n == 5 {
                    key.resize(16, 0);
                }
                key
            }
        }
    }
}

fn rc4(key: &[u8], data: &mut [u8]) {
    let mut state = std::array::from_fn::<_, 256, _>(|i| i as u8);
    let mut j = 0u8;
    for i in 0..256 {
        j = j.wrapping_add(state[i]).wrapping_add(key[i % key.len()]);
        state.swap(i, usize::from(j));
    }
    let (mut i, mut j) = (0u8, 0u8);
    for v in data {
        i = i.wrapping_add(1);
        j = j.wrapping_add(state[usize::from(i)]);
        state.swap(usize::from(i), usize::from(j));
        *v ^= state[usize::from(state[usize::from(i)].wrapping_add(state[usize::from(j)]))];
    }
}

fn verified_key(info: &[u8], pw: &str) -> Result<Key> {
    if word(info, 0)? == 0 {
        let (key, verifier, mask) = xor::derive(pw)?;
        ensure!(
            word(info, 2)? == key && word(info, 4)? == verifier,
            super::OpenDenied::WrongPassword
        );
        return Ok(Key::Xor(mask));
    }
    ensure!(word(info, 0)? == 1, "不支持的 XLS 密码类型");
    let pw = utf16le(pw);
    let (key, mut check, hash_len) = match (word(info, 2)?, word(info, 4)?) {
        (1, 1) => {
            let salt = info.get(6..22).context("XLS RC4 盐截断")?;
            let h = Md5::digest(pw);
            let h = Md5::digest([&h[..5], salt].concat().repeat(16));
            (
                Key::Standard(h[..5].to_vec()),
                info.get(22..54).context("XLS 口令校验信息截断")?.to_vec(),
                16,
            )
        }
        (2..=4, 2) => {
            let header = 14usize;
            let end = header
                .checked_add(dword(info, 10)? as usize)
                .context("XLS 加密头过长")?;
            ensure!(
                end >= header + 32 && end <= info.len(),
                "无效的 XLS CryptoAPI 加密头"
            );
            ensure!(
                dword(info, header + 8)? == 0x6801 && dword(info, header + 12)? == 0x8004,
                "不支持的 XLS CryptoAPI 算法"
            );
            let bits = dword(info, header + 16)?;
            let bits = if bits == 0 { 40 } else { bits };
            ensure!(
                (40..=128).contains(&bits) && bits % 8 == 0,
                "不支持的 XLS RC4 密钥长度"
            );
            ensure!(
                dword(info, end)? == 16 && dword(info, end + 36)? == 20,
                "无效的 XLS CryptoAPI 口令校验信息"
            );
            let salt = &info[end + 4..end + 20];
            let h = HashAlg::Sha1.hash_slices(&[salt, &pw]);
            let hash = info
                .get(end + 40..end + 60)
                .context("XLS 口令校验信息截断")?;
            (
                Key::CryptoApi(h, (bits / 8) as usize),
                [&info[end + 20..end + 36], hash].concat(),
                20,
            )
        }
        _ => bail!("不支持的 BIFF 加密版本，请使用原办公软件转换"),
    };
    rc4(&key.block(0), &mut check);
    let verifier = &check[..16];
    let hash = if hash_len == 16 {
        Md5::digest(verifier).to_vec()
    } else {
        HashAlg::Sha1.hash_slices(&[verifier])
    };
    ensure!(check[16..] == hash, super::OpenDenied::WrongPassword);
    Ok(key)
}

pub(super) fn verify<R: Read + Seek>(cf: &mut cfb::CompoundFile<R>, password: &str) -> Result<()> {
    verified_key(&filepass(cf).context("缺少 XLS 打开密码记录")?, password)?;
    Ok(())
}

pub(super) fn decrypt(bytes: &[u8], password: &str) -> Result<Vec<u8>> {
    let mut cf = cfb::CompoundFile::open(Cursor::new(bytes.to_vec()))?;
    let key = verified_key(&filepass(&mut cf).context("缺少 XLS 加密参数")?, password)?;
    let name = stream_name(&cf).context("没有 BIFF 工作簿流")?;
    let mut stream = cf.open_stream(name)?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw)?;
    transform_stream(&mut raw, &key, false)?;
    stream.rewind()?;
    stream.write_all(&raw)?;
    drop(stream);
    cf.flush()?;
    Ok(cf.into_inner().into_inner())
}

/// Edit only the Workbook stream of a private converter output. For encrypted
/// BIFF, keep the original FILEPASS and re-encrypt at the new record offsets.
pub(crate) fn rewrite_staged_stream(
    path: &std::path::Path,
    password: Option<&str>,
    edit: impl FnOnce(&[u8], Option<(usize, usize)>) -> Result<Option<Vec<u8>>>,
) -> Result<()> {
    let mut package = cfb::open_rw(path)?;
    let name = stream_name(&package).context("没有 BIFF 工作簿流")?;
    let mut raw = Vec::new();
    package.open_stream(name)?.read_to_end(&mut raw)?;
    let cipher = if let Some(header) = filepass(&mut package) {
        let key = verified_key(&header, password.unwrap_or(DEFAULT_PASSWORD))?;
        let mut pos = 0;
        while word(&raw, pos)? != FILEPASS {
            pos += 4 + usize::from(word(&raw, pos + 2)?);
        }
        transform_stream(&mut raw, &key, false)?;
        Some((pos, header, key))
    } else {
        ensure!(password.is_none(), "转换后的工作簿缺少打开密码记录");
        None
    };
    let verified_header = cipher.as_ref().map(|(pos, bytes, _)| (*pos, bytes.len()));
    let Some(mut updated) = edit(&raw, verified_header)? else { return Ok(()) };
    if let Some((pos, header, key)) = cipher {
        let len = header.len();
        ensure!(word(&updated,pos)? == 0x003c && usize::from(word(&updated,pos+2)?) == len,
            "工作簿密码记录位置改变");
        let record = updated.get_mut(pos..pos + 4 + len).context("工作簿密码记录截断")?;
        record[..2].copy_from_slice(&FILEPASS.to_le_bytes());
        record[4..].copy_from_slice(&header);
        transform_stream(&mut updated, &key, true)?;
    }
    let mut stream = package.open_stream(name)?;
    stream.set_len(updated.len() as u64)?;
    stream.rewind()?;
    stream.write_all(&updated)?;
    drop(stream);
    package.flush()?;
    Ok(())
}

fn transform_stream(raw: &mut [u8], key: &Key, encrypt: bool) -> Result<()> {
    let mut mask = Vec::new();
    if !matches!(key, Key::Xor(_)) {
        mask.resize(raw.len(), 0);
        for (n, chunk) in mask.chunks_mut(1024).enumerate() {
            rc4(&key.block(n as u32), chunk);
        }
    }
    let mut at = 0;
    while at + 4 <= raw.len() {
        let id = word(raw, at)?;
        let len = usize::from(word(raw, at + 2)?);
        let next = at + 4 + len;
        ensure!(next <= raw.len(), "XLS 记录被截断");
        match id {
            FILEPASS if !encrypt => {
                raw[at..at + 2].copy_from_slice(&0x003cu16.to_le_bytes());
                raw[at + 4..next].fill(0);
            }
            FILEPASS | 0x0809 | 0x0194 | 0x0195 | 0x00e1 | 0x0196 | 0x0138 => {}
            _ => {
                let keep = if id == 0x0085 { 4 } else { 0 };
                let start = at + 4 + keep;
                ensure!(start <= next, "XLS 工作表偏移记录截断");
                match key {
                    Key::Xor(array) => {
                        for (offset, b) in raw[start..next].iter_mut().enumerate() {
                            let v = array[(next + keep + offset) & 15];
                            *b = if encrypt {
                                b.rotate_left(5) ^ v
                            } else {
                                (*b ^ v).rotate_right(5)
                            };
                        }
                    }
                    _ => {
                        for i in start..next {
                            raw[i] ^= mask[i];
                        }
                    }
                }
            }
        }
        at = next;
    }
    Ok(())
}

pub(crate) fn filepass_bytes(path: &std::path::Path) -> Option<Vec<u8>> {
    cfb::open(path).ok().and_then(|mut cf| filepass(&mut cf))
}

pub(crate) struct WriteCipher {
    pub(crate) header: Vec<u8>,
    key: Key,
}
impl WriteCipher {
    pub(crate) fn for_workbook(wb: &crate::Workbook) -> Result<Option<Self>> {
        let Some(settings) = &wb.encryption else {
            return Ok(None);
        };
        let original = wb.path.as_deref().and_then(filepass_bytes);
        Ok(Some(Self::from_settings_and_original(
            settings,
            original.as_deref(),
        )?))
    }

    pub(crate) fn from_settings_and_original(
        settings: &super::EncryptionSettings,
        original: Option<&[u8]>,
    ) -> Result<Self> {
        let pw = &settings.password;
        let mut hdr = Vec::new();
        // Legacy XOR only supports 1..=15 ASCII characters; longer or non-ASCII passwords
        // transparently upgrade to 128-bit CryptoAPI RC4 instead of failing save.
        let key = if original.is_some_and(|h| h.starts_with(&[0, 0]))
            && let Ok((k, verify, mask)) = xor::derive(pw)
        {
            hdr.extend([0, 0]);
            hdr.extend(k.to_le_bytes());
            hdr.extend(verify.to_le_bytes());
            Key::Xor(mask)
        } else {
            let salt = super::random_bytes(16)?;
            let mut verifier = super::random_bytes(16)?;
            let is_standard = original.is_some_and(|s| s.starts_with(&[1, 0, 1, 0, 1, 0]));
            let (key, hash) = if is_standard {
                hdr.extend([1, 0, 1, 0, 1, 0]);
                hdr.extend(&salt);
                let h = Md5::digest(utf16le(pw));
                let h = Md5::digest([&h[..5], &salt].concat().repeat(16));
                (
                    Key::Standard(h[..5].to_vec()),
                    Md5::digest(&verifier).to_vec(),
                )
            } else {
                let mut h = Vec::new();
                for v in [4u32, 0, 0x6801, 0x8004, 128, 1, 0, 0] {
                    h.extend(v.to_le_bytes());
                }
                h.extend(
                    "Microsoft Enhanced Cryptographic Provider v1.0"
                        .encode_utf16()
                        .chain([0])
                        .flat_map(u16::to_le_bytes),
                );
                hdr.extend([1, 0, 4, 0, 2, 0]);
                hdr.extend(4u32.to_le_bytes());
                hdr.extend((h.len() as u32).to_le_bytes());
                hdr.extend(h);
                hdr.extend(16u32.to_le_bytes());
                hdr.extend(&salt);
                (
                    Key::CryptoApi(HashAlg::Sha1.hash_slices(&[&salt, &utf16le(pw)]), 16),
                    HashAlg::Sha1.hash_slices(&[&verifier]),
                )
            };
            verifier.extend(hash);
            rc4(&key.block(0), &mut verifier);
            hdr.extend(&verifier[..16]);
            if !is_standard {
                hdr.extend(20u32.to_le_bytes());
            }
            hdr.extend(&verifier[16..]);
            key
        };
        Ok(Self { header: hdr, key })
    }

    pub(crate) fn encrypt(&self, data: &mut [u8]) -> Result<()> {
        transform_stream(data, &self.key, true)
    }
}

/// Encrypt a plain (unencrypted) BIFF8 CFB container's `/Workbook` (or `/Book`) stream
/// in-place with a fresh `FILEPASS` header.
///
/// Reuses a zeroed `0x003C` (`CONTINUE`) placeholder left by [`decrypt`] when its length
/// matches `cipher.header.len()` (zero byte shift); otherwise inserts/resizes `FILEPASS`
/// right after `BOF` (+ optional `WriteProtect`) and relocates all absolute stream offsets
/// (`BOUNDSHEET`, `EXTSST`, and worksheet `INDEX` records) before encrypting.
pub(crate) fn encrypt_container_file(
    path: &std::path::Path,
    settings: &super::EncryptionSettings,
    original_filepass: Option<&[u8]>,
) -> Result<()> {
    let cipher = WriteCipher::from_settings_and_original(settings, original_filepass)?;
    ensure!(
        cipher.header.len() <= usize::from(u16::MAX),
        "BIFF8 加密头过长"
    );
    let mut package = cfb::open_rw(path)?;
    let name = stream_name(&package).context("没有 BIFF 工作簿流")?;
    let mut raw = Vec::new();
    package.open_stream(name)?.read_to_end(&mut raw)?;
    ensure!(raw.len() >= 4 && word(&raw, 0)? == 0x0809, "只支持加密 BIFF8 工作簿流");

    // Locate insertion point right after BOF (0x0809) and any WriteProtect (0x0086).
    let mut insert_pos = 0usize;
    while insert_pos + 4 <= raw.len() {
        let id = word(&raw, insert_pos)?;
        let len = usize::from(word(&raw, insert_pos + 2)?);
        let next = insert_pos
            .checked_add(4 + len)
            .filter(|&n| n <= raw.len())
            .context("BIFF8 记录截断")?;
        if id == 0x0809 || id == 0x0086 {
            insert_pos = next;
        } else {
            ensure!(id != FILEPASS, "BIFF8 工作簿流已含加密记录");
            break;
        }
    }

    // Check whether a zeroed CONTINUE (0x003C) placeholder left by `decrypt` sits at `insert_pos`.
    let placeholder_total = if insert_pos + 4 <= raw.len() && word(&raw, insert_pos)? == 0x003c {
        let plen = usize::from(word(&raw, insert_pos + 2)?);
        let pend = insert_pos + 4 + plen;
        if pend <= raw.len() && raw[insert_pos + 4..pend].iter().all(|&b| b == 0) {
            Some(4 + plen)
        } else {
            None
        }
    } else {
        None
    };

    let new_rec_total = 4 + cipher.header.len();
    let mut updated = if placeholder_total == Some(new_rec_total) {
        // Exact same-size placeholder: zero offset shift needed.
        raw[insert_pos..insert_pos + 2].copy_from_slice(&FILEPASS.to_le_bytes());
        raw[insert_pos + 2..insert_pos + 4]
            .copy_from_slice(&(cipher.header.len() as u16).to_le_bytes());
        raw[insert_pos + 4..insert_pos + new_rec_total].copy_from_slice(&cipher.header);
        raw
    } else {
        let layout = crate::xlsx::biff8_reloc::WorkbookLayout::parse(&raw)?;
        layout.ensure_relocatable()?;
        let removed_total = placeholder_total.unwrap_or(0);
        let delta: isize = new_rec_total as isize - removed_total as isize;
        let shift_u32 = |val: u32| -> Result<u32> {
            let shifted = (val as isize)
                .checked_add(delta)
                .context("BIFF8 加密偏移溢出")?;
            u32::try_from(shifted).context("BIFF8 加密偏移越界")
        };
        let shift_pos = |pos: usize| -> Result<usize> {
            let shifted = (pos as isize)
                .checked_add(delta)
                .context("BIFF8 加密位置溢出")?;
            usize::try_from(shifted).context("BIFF8 加密位置越界")
        };

        let new_len = shift_pos(raw.len())?;
        let mut buf = Vec::with_capacity(new_len);
        buf.extend_from_slice(&raw[..insert_pos]);
        buf.extend_from_slice(&FILEPASS.to_le_bytes());
        buf.extend_from_slice(&(cipher.header.len() as u16).to_le_bytes());
        buf.extend_from_slice(&cipher.header);
        buf.extend_from_slice(&raw[insert_pos + removed_total..]);

        // Relocate EXTSST (0x00FF) absolute stream offsets (ISSTINF.ib) when EXTSST follows insert_pos.
        if let Some(ext_range) = &layout.extsst_range
            && ext_range.start >= insert_pos + removed_total
        {
            let ext_start = shift_pos(ext_range.start)?;
            let ext_end = shift_pos(ext_range.end)?;
            let mut cursor = ext_start + 6; // skip 4-byte header + 2-byte DsStrings
            while cursor + 8 <= ext_end {
                let old_ib = dword(&buf, cursor)?;
                let new_ib = shift_u32(old_ib)?;
                buf[cursor..cursor + 4].copy_from_slice(&new_ib.to_le_bytes());
                cursor += 8;
            }
        }

        // Relocate every BOUNDSHEET lbPlyPos and every worksheet INDEX (0x020B) absolute offset.
        for sub in &layout.substreams {
            let bs_field = shift_pos(sub.boundsheet_pos_field)?;
            let old_lb = dword(&buf, bs_field)?;
            let new_lb = shift_u32(old_lb)?;
            buf[bs_field..bs_field + 4].copy_from_slice(&new_lb.to_le_bytes());

            if let Some(idx) = &sub.index {
                let new_sub_start = shift_pos(sub.range.start)?;
                let idx_body = new_sub_start + idx.record_rel + 4;
                ensure!(
                    idx_body + idx.body_len <= buf.len() && idx.body_len >= 16,
                    "BIFF8 INDEX 记录越界"
                );
                if idx.ibnm_is_defcol {
                    let new_ibnm = shift_u32(idx.ibnm_raw)?;
                    buf[idx_body + 12..idx_body + 16].copy_from_slice(&new_ibnm.to_le_bytes());
                }
                let mut pos = 16;
                while pos + 4 <= idx.body_len {
                    let old_db = dword(&buf, idx_body + pos)?;
                    let new_db = shift_u32(old_db)?;
                    buf[idx_body + pos..idx_body + pos + 4].copy_from_slice(&new_db.to_le_bytes());
                    pos += 4;
                }
            }
        }
        buf
    };

    cipher.encrypt(&mut updated)?;
    let mut stream = package.open_stream(name)?;
    stream.set_len(updated.len() as u64)?;
    stream.rewind()?;
    stream.write_all(&updated)?;
    drop(stream);
    package.flush()?;
    Ok(())
}

/// The password family and effective key length in a BIFF8 FilePass header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PasswordMode {
    Xor,
    Standard,
    CryptoApi(u32),
}

pub(crate) fn password_mode(path: &std::path::Path) -> Result<Option<PasswordMode>> {
    let mut package = cfb::open(path)?;
    let Some(header) = filepass(&mut package) else {
        return Ok(None);
    };
    if verified_key(&header, DEFAULT_PASSWORD).is_ok() {
        return Ok(None);
    }
    let mode = if header.starts_with(&[0, 0]) {
        PasswordMode::Xor
    } else if header.starts_with(&[1, 0, 1, 0, 1, 0]) {
        PasswordMode::Standard
    } else if matches!(
        (word(&header, 0)?, word(&header, 2)?, word(&header, 4)?),
        (1, 2..=4, 2)
    ) {
        ensure!(
            dword(&header, 22)? == 0x6801 && dword(&header, 26)? == 0x8004,
            "原生软件使用未知的 XLS 加密算法"
        );
        let bits = dword(&header, 30)?;
        let bits = if bits == 0 { 40 } else { bits };
        ensure!(
            (40..=128).contains(&bits) && bits % 8 == 0,
            "XLS 密钥长度异常"
        );
        PasswordMode::CryptoApi(bits)
    } else {
        bail!("不支持的 XLS 密码方案")
    };
    Ok(Some(mode))
}

pub(crate) fn verify_native_cipher(
    source: Option<PasswordMode>,
    native: Option<PasswordMode>,
) -> Result<()> {
    let supported = match (source, native) {
        (None, _) => true,
        (Some(a), Some(b)) if a == b => true,
        (Some(PasswordMode::Xor | PasswordMode::Standard), Some(PasswordMode::CryptoApi(128))) => {
            true
        }
        (Some(PasswordMode::CryptoApi(old)), Some(PasswordMode::CryptoApi(new))) => new >= old,
        _ => false,
    };
    ensure!(
        supported,
        "本机软件无法保持 XLS 的打开密码保护强度，请保留原件并另存受密码保护的 XLSX"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cell, Value, Workbook, crypto::EncryptionSettings};

    fn write_encrypted_xls(path: &std::path::Path, password: &str) {
        let mut wb = Workbook::new_blank();
        wb.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Text("结构保护测试".into()),
                formula: None,
            },
        );
        wb.encryption = Some(EncryptionSettings::new(password));
        crate::xlsx::save_atomic(path, &wb).unwrap();
    }

    #[test]
    fn velvet_sweatshop_biff8_is_transparently_decrypted_while_user_passwords_stay_protected() {
        let dir = tempfile::tempdir().unwrap();

        let default_pw = dir.path().join("wb_protected.xls");
        write_encrypted_xls(&default_pw, DEFAULT_PASSWORD);
        assert!(!crate::crypto::needs_password(&default_pw));
        assert!(!encrypted(&mut cfb::open(&default_pw).unwrap()));
        assert!(uses_default_password(&default_pw));
        assert_eq!(password_mode(&default_pw).unwrap(), None);
        crate::office_compat::inspect(&default_pw)
            .expect("VelvetSweatshop BIFF8 stream must decrypt cleanly during office_compat inspect");
        let (loaded, diag) = crate::xlsx::load_diag(&default_pw).unwrap();
        assert!(!diag.has_fatal(), "unexpected fatal diag: {diag:?}");
        assert_eq!(loaded.sheet(0).value(0, 0), Value::Text("结构保护测试".into()));

        let user_pw = dir.path().join("user_encrypted.xls");
        write_encrypted_xls(&user_pw, "real-secret");
        assert!(crate::crypto::needs_password(&user_pw));
        assert!(encrypted(&mut cfb::open(&user_pw).unwrap()));
        assert!(!uses_default_password(&user_pw));
        assert!(password_mode(&user_pw).unwrap().is_some());
        assert!(crate::xlsx::load_diag(&user_pw).is_err());
    }

    /// A workbook with the user's own password must be refused by its FILEPASS record. It was once
    /// taken for a decrypted one, so the loader parsed ciphertext: usually an error, but now and
    /// then (depending on the random salt) it opened as a workbook of garbage without a password.
    #[test]
    fn user_password_biff8_is_refused_before_its_ciphertext_is_parsed() {
        let dir = tempfile::tempdir().unwrap();
        let default_pw = dir.path().join("default.xls");
        write_encrypted_xls(&default_pw, DEFAULT_PASSWORD);
        let pf = crate::office_compat::preflight_biff(&default_pw).unwrap().unwrap();
        assert!(pf.uses_default_password && !pf.is_password_encrypted);

        let user_pw = dir.path().join("user.xls");
        write_encrypted_xls(&user_pw, "real-secret");
        let pf = crate::office_compat::preflight_biff(&user_pw).unwrap().unwrap();
        assert!(pf.is_password_encrypted, "preflight must report the user's password");
        assert!(!pf.uses_default_password);
        let err = format!("{:#}", crate::xlsx::load_diag(&user_pw).unwrap_err());
        assert!(err.contains("打开密码"), "must ask for the password, got: {err}");
    }
}
