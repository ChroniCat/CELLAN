//! 最小 OLE2（CFB v3）写容器：只写一条 `Workbook` 流。
//!
//! 为什么不直接用 `cfb` crate：它写出来的文件 Excel 能开，但 calamine 的 CFB
//! 解析器会报 "Empty Root directory"，导致我们自己写出的 .xls 我们自己也读不了。
//! 这里按规范手写：512 字节扇区、支持超出 109 个 FAT 扇区时自动写 DIFAT 扩展链（支持 >6.8MB 大文件），
//! 使用流式 `BufWriter` 写出避免整份文件在内存中双倍拷贝，流一律放常规扇区
//! （调用方负责把流补到 ≥4096 字节，避开 mini-stream）。

use anyhow::{bail, Result};
use std::io::{BufWriter, Write};
use std::path::Path;

const SIGNATURE: [u8; 8] = [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];
const SECTOR: usize = 512;
const ENDOFCHAIN: u32 = 0xFFFF_FFFE;
const FREESECT: u32 = 0xFFFF_FFFF;
const FATSECT: u32 = 0xFFFF_FFFD;
const DIFSECT: u32 = 0xFFFF_FFFC;
const PER_FAT: usize = SECTOR / 4; // 一个 FAT 扇区 128 项
const MAX_HEADER_DIFAT: usize = 109;
const PER_DIFAT: usize = PER_FAT - 1; // 每个扩展 DIFAT 扇区存 127 个 FAT 扇区号 + 1 个 next 指针

#[inline]
fn put_u16(b: &mut [u8], at: usize, v: u16) {
    b[at..at + 2].copy_from_slice(&v.to_le_bytes());
}
#[inline]
fn put_u32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

/// 目录项（128 字节）
fn dir_entry(name: &str, kind: u8, start: u32, size: u64, child: u32) -> [u8; 128] {
    let mut e = [0u8; 128];
    let mut n = 0usize;
    for u in name.encode_utf16().take(31) {
        put_u16(&mut e, n * 2, u);
        n += 1;
    }
    put_u16(&mut e, 64, ((n + 1) * 2) as u16); // 名字字节数（含结尾 0）
    e[66] = kind; // 1=storage 2=stream 5=root
    e[67] = 1; // 黑色节点
    put_u32(&mut e, 68, FREESECT); // 左兄弟
    put_u32(&mut e, 72, FREESECT); // 右兄弟
    put_u32(&mut e, 76, child); // 子节点
    put_u32(&mut e, 116, start);
    put_u32(&mut e, 120, size as u32);
    put_u32(&mut e, 124, (size >> 32) as u32);
    e
}

/// 写一个只含 `Workbook` 流的 CFB。`stream` 必须 ≥ 4096 字节。
pub fn write(path: &Path, stream: &[u8]) -> Result<()> {
    check_len(stream)?;
    let file = std::fs::File::create(path)?;
    write_to(BufWriter::with_capacity(256 * 1024, file), stream)
}

/// 与 [`write`] 逐字节相同的容器，留在内存里供后续继续编辑。
pub(crate) fn to_bytes(stream: &[u8]) -> Result<Vec<u8>> {
    check_len(stream)?;
    // 容器开销约为每 128 个扇区一个 FAT 扇区，另加文件头和目录。
    let mut out = Vec::with_capacity(stream.len() + stream.len() / PER_FAT + 4 * SECTOR);
    write_to(&mut out, stream)?;
    Ok(out)
}

fn check_len(stream: &[u8]) -> Result<()> {
    if stream.len() < 4096 {
        bail!("Workbook 流太小（{} 字节），会落进 mini-stream", stream.len());
    }
    if stream.len() > u32::MAX as usize {
        bail!("Workbook 流超过 CFB v3 4GB 上限");
    }
    Ok(())
}

fn write_to(mut w: impl Write, stream: &[u8]) -> Result<()> {
    let n_stream = stream.len().div_ceil(SECTOR);

    // FAT 扇区与 DIFAT 扇区自己也占 FAT 条目，迭代到不动点
    let mut n_fat = 1usize;
    let mut n_difat = 0usize;
    loop {
        let need_difat = if n_fat > MAX_HEADER_DIFAT {
            (n_fat - MAX_HEADER_DIFAT).div_ceil(PER_DIFAT)
        } else {
            0
        };
        let total = n_fat + need_difat + 1 + n_stream;
        let need_fat = total.div_ceil(PER_FAT);
        if need_fat <= n_fat && need_difat <= n_difat {
            break;
        }
        n_fat = need_fat;
        n_difat = need_difat;
    }

    let difat_start = if n_difat > 0 { n_fat as u32 } else { ENDOFCHAIN };
    let dir_sector = (n_fat + n_difat) as u32;
    let stream_start = dir_sector + 1;
    let total_sectors = n_fat + n_difat + 1 + n_stream;

    let mut header = [0u8; SECTOR];
    header[0..8].copy_from_slice(&SIGNATURE);
    put_u16(&mut header, 24, 0x003E); // minor
    put_u16(&mut header, 26, 0x0003); // major：512 字节扇区
    put_u16(&mut header, 28, 0xFFFE); // 小端
    put_u16(&mut header, 30, 9); // sector shift
    put_u16(&mut header, 32, 6); // mini sector shift
    put_u32(&mut header, 40, 0); // 目录扇区数（v3 必须 0）
    put_u32(&mut header, 44, n_fat as u32);
    put_u32(&mut header, 48, dir_sector);
    put_u32(&mut header, 56, 4096); // mini stream 截断
    put_u32(&mut header, 60, ENDOFCHAIN); // mini FAT 起始
    put_u32(&mut header, 64, 0); // mini FAT 数
    put_u32(&mut header, 68, difat_start);
    put_u32(&mut header, 72, n_difat as u32);
    for i in 0..MAX_HEADER_DIFAT {
        put_u32(
            &mut header,
            76 + i * 4,
            if i < n_fat { i as u32 } else { FREESECT },
        );
    }

    w.write_all(&header)?;

    // 按扇区顺序流式写出 FAT（无需把整个 FAT Vec<u32> 再拷贝一次）
    let mut sec_buf = [0u8; SECTOR];
    for fat_idx in 0..n_fat {
        let base_sid = fat_idx * PER_FAT;
        for slot in 0..PER_FAT {
            let sid = base_sid + slot;
            let val = if sid >= total_sectors {
                FREESECT
            } else if sid < n_fat {
                FATSECT
            } else if sid < n_fat + n_difat {
                DIFSECT
            } else if sid == dir_sector as usize {
                ENDOFCHAIN
            } else {
                let k = sid - stream_start as usize;
                if k + 1 == n_stream {
                    ENDOFCHAIN
                } else {
                    (sid + 1) as u32
                }
            };
            put_u32(&mut sec_buf, slot * 4, val);
        }
        w.write_all(&sec_buf)?;
    }

    // 若 n_fat > 109，写出 DIFAT 扩展链扇区
    for d in 0..n_difat {
        let first_fat = MAX_HEADER_DIFAT + d * PER_DIFAT;
        for slot in 0..PER_DIFAT {
            let fat_id = first_fat + slot;
            let val = if fat_id < n_fat {
                fat_id as u32
            } else {
                FREESECT
            };
            put_u32(&mut sec_buf, slot * 4, val);
        }
        let next = if d + 1 < n_difat {
            (n_fat + d + 1) as u32
        } else {
            ENDOFCHAIN
        };
        put_u32(&mut sec_buf, PER_DIFAT * 4, next);
        w.write_all(&sec_buf)?;
    }

    // 目录扇区：根 + Workbook
    sec_buf.fill(0);
    sec_buf[0..128].copy_from_slice(&dir_entry("Root Entry", 5, ENDOFCHAIN, 0, 1));
    sec_buf[128..256].copy_from_slice(&dir_entry(
        "Workbook",
        2,
        stream_start,
        stream.len() as u64,
        FREESECT,
    ));
    w.write_all(&sec_buf)?;

    // 直接写出 Workbook 流及尾扇区补零（零整包拷贝）
    w.write_all(stream)?;
    let rem = stream.len() % SECTOR;
    if rem != 0 {
        let pad = SECTOR - rem;
        sec_buf[..pad].fill(0);
        w.write_all(&sec_buf[..pad])?;
    }
    w.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn in_memory_container_matches_the_file_byte_for_byte() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("container.xls");
        // The last size needs more FAT sectors than the header can list.
        for len in [4096, 4097, 70_000, 8 * 1024 * 1024 + 3] {
            let stream: Vec<u8> = (0..len).map(|i| (i * 31 % 251) as u8).collect();
            super::write(&path, &stream).unwrap();
            let bytes = super::to_bytes(&stream).unwrap();
            assert!(bytes == std::fs::read(&path).unwrap(), "{len}");
            let parsed = crate::cfb::parse_biff_container_bytes(&bytes).unwrap();
            assert!(parsed.stream == stream, "{len}");
        }
        assert!(super::to_bytes(&[0; 4095]).is_err());
    }
}
