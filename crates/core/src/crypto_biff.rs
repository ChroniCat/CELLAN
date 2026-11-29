//! Read password-encrypted BIFF8 workbook streams (MS-XLS 2.2.10 and MS-OFFCRYPTO 2.3.5/6).
use super::{HashAlg, utf16le};
use anyhow::{Context, Result, bail, ensure};
use md5::{Digest, Md5};
use std::io::{Cursor, Read, Seek, SeekFrom, Write};

const FILEPASS: u16 = 0x002f;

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

pub(super) fn encrypted<R: Read + Seek>(cf: &mut cfb::CompoundFile<R>) -> bool {
    filepass(cf).is_some()
}

enum Key {
    Standard(Vec<u8>),
    CryptoApi(Vec<u8>, usize),
}
impl Key {
    fn block(&self, index: u32) -> Vec<u8> {
        match self {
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
    ensure!(
        word(info, 0)? == 1,
        "当前版本不支持 XOR 混淆的早期 XLS，请先用原办公软件另存为加密 XLSX"
    );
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
    ensure!(check[16..] == hash, "打开密码不正确");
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
    let mut mask = vec![0; raw.len()];
    for (n, chunk) in mask.chunks_mut(1024).enumerate() {
        rc4(&key.block(n as u32), chunk);
    }
    let mut at = 0;
    while at + 4 <= raw.len() {
        let id = word(&raw, at)?;
        let len = usize::from(word(&raw, at + 2)?);
        let next = at + 4 + len;
        ensure!(next <= raw.len(), "XLS 记录在解密时截断");
        match id {
            FILEPASS => {
                // Keep all absolute BIFF offsets. A zero-filled continuation of BOF is ignored by our reader.
                raw[at..at + 2].copy_from_slice(&0x003cu16.to_le_bytes());
                raw[at + 4..next].fill(0);
            }
            0x0809 | 0x0194 | 0x0195 | 0x00e1 | 0x0196 | 0x0138 => {}
            _ => {
                let start = at + 4 + if id == 0x0085 { 4 } else { 0 };
                ensure!(start <= next, "XLS 工作表偏移记录截断");
                for i in start..next {
                    raw[i] ^= mask[i];
                }
            }
        }
        at = next;
    }
    stream.rewind()?;
    stream.write_all(&raw)?;
    drop(stream);
    cf.flush()?;
    Ok(cf.into_inner().into_inner())
}
