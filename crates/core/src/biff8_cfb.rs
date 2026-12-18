//! Unified strict CFB sibling-stream validators and WPS `/ETExtData` XF-table extender
//! shared by preflight (`office_compat`, `office_records`), open routing (`xlsx`), and
//! `/Workbook` length-changing relocation (`biff8_reloc` / `biff8_native`).
//!
//! Safety invariants:
//! - Only verified root streams (`/Workbook`, `/Book`, `/ETExtData`, `/\x01CompObj`,
//!   `/\x05SummaryInformation`, `/\x05DocumentSummaryInformation`, `/Revision Log`) and
//!   known-safe storages (`_SX_DB_CUR`, `MsoDataStore`, `_VBA_PROJECT_CUR`) are allowed
//!   when relocating `/Workbook`.
//! - `/Revision Log` is accepted ONLY when strictly empty / header-only:
//!   `0x0196` (50B, empty head) -> `0x0195` (162B, all-zero info) -> zero or more `0x0194`
//!   (162B, user-view metadata with valid username & zero padding) -> `0x000A` (EOF, 0B),
//!   with zero tracked-change records and zero `/Workbook` byte offsets.
//! - `/ETExtData` is strictly validated record-by-record:
//!   `0x0809` (16B BOF) -> `0x0FFB` (+ `0x003C` CONTINUE chunks matching `6 + xf_count * 8`) ->
//!   optional sequential `0x0FF7` (12B per-sheet paper metadata) ->
//!   optional WPS 12 trailing metadata (`0x0FF6` sheet index + XLUnicodeString + 6 zero bytes,
//!   `0x0FF5` 4B, `0x0FF4` 2B, `0x0FF3` 4B) -> `0x000A` (EOF, 0B).
//! - The 4-byte prefix of `0x0FFB` is WPS's raw IEEE CRC-32 (JamCRC, poly `0xEDB88320`,
//!   init `0xFFFFFFFF`, no final XOR) over Workbook globals style records in stream order:
//!   each `FONT (0x0031)` (`body[0..15]` + UTF-16LE name), each `FORMAT (0x041E)` (UTF-16LE
//!   format string), and each `XF (0x00E0)` (20-byte body).

use anyhow::{Context, Result, bail, ensure};
use std::io::{BufReader, Read, Seek};
use std::path::{Component, Path, PathBuf};

pub(crate) const BOF: u16 = 0x0809;
pub(crate) const EOF: u16 = 0x000A;
pub(crate) const CONTINUE: u16 = 0x003C;
const FONT: u16 = 0x0031;
const FORMAT: u16 = 0x041E;
const XF: u16 = 0x00E0;

const RRD_HEAD: u16 = 0x0196;
const RRD_INFO: u16 = 0x0195;
const RRD_USER_VIEW: u16 = 0x0194;

const WPS_XF_EXT: u16 = 0x0FFB;
const WPS_SHEET_PAPER: u16 = 0x0FF7;
const WPS_SHEET_META: u16 = 0x0FF6;
const WPS_TAIL_FF5: u16 = 0x0FF5;
const WPS_TAIL_FF4: u16 = 0x0FF4;
const WPS_TAIL_FF3: u16 = 0x0FF3;

pub(crate) const MAX_BIFF_BODY: usize = 8224;
pub(crate) const MAX_REVISION_LOG_BYTES: usize = 1024 * 1024;
pub(crate) const MAX_ETEXTDATA_BYTES: usize = 4 * 1024 * 1024;

pub(crate) fn read_bounded_stream<R: Read>(
    reader: R,
    max_bytes: usize,
    label: &str,
) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    reader
        .take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut buf)?;
    ensure!(buf.len() <= max_bytes, "{label} 流体积超出安全校验上限");
    Ok(buf)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WpsExtInfo {
    pub xf_count: usize,
    pub sheet_count: usize,
}

#[inline]
fn word(b: &[u8], at: usize) -> Result<u16> {
    Ok(u16::from_le_bytes(
        b.get(at..at + 2)
            .context("BIFF8 记录字段截断")?
            .try_into()?,
    ))
}

#[inline]
fn next_record<'a>(data: &'a [u8], pos: &mut usize) -> Result<(u16, &'a [u8])> {
    let rec_start = *pos;
    ensure!(rec_start + 4 <= data.len(), "BIFF8 记录头截断");
    let tag = u16::from_le_bytes([data[rec_start], data[rec_start + 1]]);
    let size = usize::from(u16::from_le_bytes([data[rec_start + 2], data[rec_start + 3]]));
    let body_start = rec_start + 4;
    let body_end = body_start
        .checked_add(size)
        .filter(|&e| e <= data.len())
        .context("BIFF8 记录体截断")?;
    *pos = body_end;
    Ok((tag, &data[body_start..body_end]))
}

fn validate_utf16le(bytes: &[u8]) -> Result<()> {
    ensure!(bytes.len() % 2 == 0, "UTF-16LE 字符串字节数不为偶数");
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    String::from_utf16(&units).context("UTF-16LE 字符串包含无效代理项")?;
    Ok(())
}

/// Verified CFB sibling stream/storage allowlist for length-changing `/Workbook` relocation.
/// Unknown vendor streams (e.g. `/VendorObjects/attachment`) are rejected because we cannot
/// prove they do not hold byte offsets into `/Workbook`.
pub(crate) fn is_relocatable_cfb_path(path: &Path) -> bool {
    let mut normal = Vec::new();
    for comp in path.components() {
        match comp {
            Component::RootDir => {}
            Component::Normal(os) => {
                let Some(s) = os.to_str() else {
                    return false;
                };
                normal.push(s);
            }
            _ => return false,
        }
    }
    let Some(&first) = normal.first() else {
        return true; // Root storage "/"
    };
    let first_lower = first.to_ascii_lowercase();
    if normal.len() == 1
        && matches!(
            first_lower.as_str(),
            "workbook"
                | "book"
                | "etextdata"
                | "cellan.biff8"
                | "\u{1}compobj"
                | "\u{5}summaryinformation"
                | "\u{5}documentsummaryinformation"
                | "revision log"
        )
    {
        return true;
    }
    matches!(
        first_lower.as_str(),
        "_sx_db_cur" | "msodatastore" | "_vba_project_cur"
    )
}

fn is_root_stream_name(lower_name: &str) -> bool {
    matches!(
        lower_name,
        "workbook"
            | "book"
            | "etextdata"
            | "cellan.biff8"
            | "\u{1}compobj"
            | "\u{5}summaryinformation"
            | "\u{5}documentsummaryinformation"
            | "revision log"
    )
}

/// Validate that a `/Revision Log` stream is strictly empty / header-only (no tracked changes
/// and no `/Workbook` stream offsets).
///
/// Real Excel/WPS files commonly retain an empty 390-byte `/Revision Log` consisting solely of:
/// - `0x0196` (RRDHead, 50 bytes, version/default header with all-zero tail `6..50`)
/// - `0x0195` (RRDInfo, 162 bytes, strictly all-zero)
/// - `0x0194` (RRDUserView, 162 bytes, 0 or more user-view entries with bounded username + zero padding)
/// - `0x000A` (EOF, 0 bytes)
///
/// Any tracked-change record (`0x0138`, `0x0137`, `0x013B`, `0x013D`, etc.), non-zero `0x0195`,
/// malformed length, or trailing data is rejected.
pub(crate) fn validate_empty_revision_log(bytes: &[u8]) -> Result<()> {
    ensure!(!bytes.is_empty(), "Revision Log 为空或已截断");
    let mut pos = 0usize;
    let mut stage = 0u8;

    while pos < bytes.len() {
        let (tag, body) = next_record(bytes, &mut pos)?;
        let size = body.len();
        match (stage, tag) {
            (0, RRD_HEAD) if size == 50 => {
                let version = word(body, 0)?;
                let reserved = word(body, 2)?;
                let header_flag = word(body, 4)?;
                ensure!(
                    version <= 0x0006
                        && reserved == 0
                        && matches!(header_flag, 0 | 0x0010)
                        && body[6..50].iter().all(|&b| b == 0),
                    "Revision Log 头记录 0x0196 含活动修订标记，无法验证偏移安全"
                );
                stage = 1;
            }
            (1, RRD_INFO) if size == 162 => {
                ensure!(
                    body.iter().all(|&b| b == 0),
                    "Revision Log 记录 0x0195 非全零，可能包含活动修订信息"
                );
                stage = 2;
            }
            (2, RRD_USER_VIEW) if size == 162 => {
                let cch = usize::from(word(body, 12)?);
                let flags = body[14];
                ensure!(
                    flags <= 1,
                    "Revision Log 用户视图记录 0x0194 字符串标志无效 (0x{flags:02X})"
                );
                let wide = (flags & 1) != 0;
                let name_bytes = cch
                    .checked_mul(if wide { 2 } else { 1 })
                    .context("Revision Log 用户名长度溢出")?;
                let name_end = 15usize
                    .checked_add(name_bytes)
                    .filter(|&e| e <= 162)
                    .context("Revision Log 用户视图记录 0x0194 用户名越界")?;
                if wide {
                    validate_utf16le(&body[15..name_end])?;
                }
                ensure!(
                    body[name_end..162].iter().all(|&b| b == 0),
                    "Revision Log 用户视图记录 0x0194 尾部含非零数据"
                );
            }
            (2, EOF) if size == 0 => {
                stage = 3;
            }
            _ => {
                bail!("Revision Log 含修订变更或未核验记录 0x{tag:04X} (len={size})");
            }
        }
    }

    ensure!(stage == 3, "Revision Log 缺少 EOF 或结构不完整");
    Ok(())
}

/// Validate a WPS 12 `0x0FF6` trailing sheet metadata record:
/// `u16 prefix` + `u16 sheet_idx` + `XLUnicodeString(cch: u16, flags: u8, chars)` + 6 zero bytes.
fn validate_wps_0ff6_record(body: &[u8]) -> Result<usize> {
    ensure!(
        body.len() >= 13,
        "ETExtData 0x0FF6 记录过短 (len={})",
        body.len()
    );
    let sheet_idx = usize::from(word(body, 2)?);
    let cch = usize::from(word(body, 4)?);
    let flags = body[6];
    ensure!(
        flags <= 1 && cch <= 255,
        "ETExtData 0x0FF6 字符串头无效 (cch={cch}, flags=0x{flags:02X})"
    );
    let wide = (flags & 1) != 0;
    let char_bytes = cch
        .checked_mul(if wide { 2 } else { 1 })
        .context("ETExtData 0x0FF6 字符串长度溢出")?;
    let expected_len = 7usize
        .checked_add(char_bytes)
        .and_then(|n| n.checked_add(6))
        .context("ETExtData 0x0FF6 记录长度溢出")?;
    ensure!(
        body.len() == expected_len,
        "ETExtData 0x0FF6 长度不匹配 (len={}, expected={expected_len})",
        body.len()
    );
    if wide {
        validate_utf16le(&body[7..7 + char_bytes])?;
    }
    ensure!(
        body[7 + char_bytes..].iter().all(|&b| b == 0),
        "ETExtData 0x0FF6 尾部保留字节非零"
    );
    Ok(sheet_idx)
}

/// Validate WPS `/ETExtData` stream structure:
/// - `0x0809` (16B BOF)
/// - `0x0FFB` (+ optional `0x003C` CONTINUE chunks <= 8224B totaling `6 + xf_count * 8`)
/// - optional `0x0FF7` (12B each, sequential `0..sheet_count`)
/// - optional WPS 12 trailing metadata: `0x0FF6` (sheet metadata), `0x0FF5` (4B),
///   `0x0FF4` (2B), `0x0FF3` (4B)
/// - `0x000A` (0B EOF, no trailing bytes)
///
/// Confirms strict framing/bounds/lengths and zero `/Workbook` byte offsets.
pub(crate) fn validate_wps_etextdata(
    bytes: &[u8],
    expected_xf_count: Option<usize>,
    expected_sheet_count: Option<usize>,
) -> Result<WpsExtInfo> {
    let mut pos = 0usize;
    let mut stage = 0u8;
    let mut ffb_expected = 0usize;
    let mut ffb_seen = 0usize;
    let mut xf_count = 0usize;
    let mut sheet_count = 0usize;
    let mut ff6_sheet_indices = Vec::new();

    while pos < bytes.len() {
        let (tag, body) = next_record(bytes, &mut pos)?;
        let size = body.len();
        match (stage, tag) {
            (0, BOF) if size == 16 => stage = 1,
            (1, WPS_XF_EXT) if (6..=MAX_BIFF_BODY).contains(&size) => {
                xf_count = usize::from(word(body, 4)?);
                ffb_expected = 6usize
                    .checked_add(xf_count.checked_mul(8).context("ETExtData XF 溢出")?)
                    .context("ETExtData 长度溢出")?;
                ensure!(size <= ffb_expected, "ETExtData 0x0FFB 长度超过声明 XF 数");
                ffb_seen = size;
                stage = 2;
            }
            (2, CONTINUE)
                if size > 0
                    && size <= MAX_BIFF_BODY
                    && ffb_seen < ffb_expected
                    && ffb_seen.checked_add(size).is_some_and(|n| n <= ffb_expected) =>
            {
                ffb_seen += size;
            }
            (2 | 3, WPS_SHEET_PAPER) if size == 12 && ffb_seen == ffb_expected => {
                let idx = usize::from(word(body, 0)?);
                ensure!(idx == sheet_count, "ETExtData 0x0FF7 工作表索引不连续");
                sheet_count += 1;
                stage = 3;
            }
            (2 | 3 | 4, WPS_SHEET_META) if ffb_seen == ffb_expected => {
                let idx = validate_wps_0ff6_record(body)?;
                ff6_sheet_indices.push(idx);
                stage = 4;
            }
            (2 | 3 | 4, WPS_TAIL_FF5) if size == 4 && ffb_seen == ffb_expected => {
                stage = 5;
            }
            (2 | 3 | 4 | 5, WPS_TAIL_FF4) if size == 2 && ffb_seen == ffb_expected => {
                stage = 6;
            }
            (2 | 3 | 4 | 5 | 6, WPS_TAIL_FF3) if size == 4 && ffb_seen == ffb_expected => {
                stage = 7;
            }
            (2 | 3 | 4 | 5 | 6 | 7, EOF) if size == 0 && ffb_seen == ffb_expected => {
                stage = 8;
            }
            _ => bail!(
                "WPS 扩展流含未识别的记录 0x{tag:04X} 或长度 {size}，无法验证其中的位置引用"
            ),
        }
    }

    ensure!(stage == 8 && ffb_seen == ffb_expected, "WPS 扩展流不完整");
    if let Some(expected_xfs) = expected_xf_count {
        ensure!(
            xf_count == expected_xfs,
            "ETExtData XF 数 ({xf_count}) 与工作簿 ({expected_xfs}) 不匹配"
        );
    }
    if let Some(expected_sheets) = expected_sheet_count {
        ensure!(
            sheet_count == 0 || sheet_count == expected_sheets,
            "ETExtData 工作表数 ({sheet_count}) 与工作簿 ({expected_sheets}) 不匹配"
        );
    }
    for idx in ff6_sheet_indices {
        if sheet_count > 0 {
            ensure!(
                idx < sheet_count,
                "ETExtData 0x0FF6 工作表索引 ({idx}) 越界 (sheet_count={sheet_count})"
            );
        }
        if let Some(expected_sheets) = expected_sheet_count {
            ensure!(
                idx < expected_sheets,
                "ETExtData 0x0FF6 工作表索引 ({idx}) 越界 (workbook_sheets={expected_sheets})"
            );
        }
    }

    Ok(WpsExtInfo {
        xf_count,
        sheet_count,
    })
}

/// Update a raw IEEE CRC-32 (reflected polynomial `0xEDB88320`, no final XOR / JamCRC)
/// over `bytes`. WPS initializes the register to `0xFFFFFFFF` and stores the final register
/// value directly in `/ETExtData` `0x0FFB[0..4]`.
fn jam_crc32_update(mut crc: u32, bytes: &[u8]) -> u32 {
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    crc
}

/// Compute WPS's exact 4-byte `0x0FFB` style-table checksum (JamCRC, init `0xFFFFFFFF`)
/// over a BIFF8 `/Workbook` stream's globals `FONT (0x0031)`, `FORMAT (0x041E)`, and
/// `XF (0x00E0)` records.
#[allow(dead_code)]
pub(crate) fn compute_wps_style_checksum(workbook_stream: &[u8]) -> Result<u32> {
    let mut pos = 0usize;
    let mut crc = 0xFFFF_FFFFu32;
    let mut saw_bof = false;

    while pos < workbook_stream.len() {
        let (tag, body) = next_record(workbook_stream, &mut pos)?;
        if !saw_bof {
            ensure!(tag == BOF, "Workbook 流起始记录不是 BOF");
            saw_bof = true;
            continue;
        }
        match tag {
            EOF => return Ok(crc),
            FONT => {
                ensure!(body.len() >= 16, "FONT 记录截断");
                let cch = usize::from(body[14]);
                let wide = (body[15] & 1) != 0;
                crc = jam_crc32_update(crc, &body[..15]);
                if wide {
                    let end = 16usize
                        .checked_add(cch.checked_mul(2).context("FONT 名称长度溢出")?)
                        .filter(|&e| e <= body.len())
                        .context("FONT 名称截断")?;
                    crc = jam_crc32_update(crc, &body[16..end]);
                } else {
                    let end = 16usize
                        .checked_add(cch)
                        .filter(|&e| e <= body.len())
                        .context("FONT 名称截断")?;
                    for &ch in &body[16..end] {
                        crc = jam_crc32_update(crc, &[ch, 0]);
                    }
                }
            }
            FORMAT => {
                ensure!(body.len() >= 5, "FORMAT 记录截断");
                let cch = usize::from(word(body, 2)?);
                let wide = (body[4] & 1) != 0;
                if wide {
                    let end = 5usize
                        .checked_add(cch.checked_mul(2).context("FORMAT 字符串长度溢出")?)
                        .filter(|&e| e <= body.len())
                        .context("FORMAT 字符串截断")?;
                    crc = jam_crc32_update(crc, &body[5..end]);
                } else {
                    let end = 5usize
                        .checked_add(cch)
                        .filter(|&e| e <= body.len())
                        .context("FORMAT 字符串截断")?;
                    for &ch in &body[5..end] {
                        crc = jam_crc32_update(crc, &[ch, 0]);
                    }
                }
            }
            XF => {
                ensure!(body.len() == 20, "XF 记录长度异常 ({})", body.len());
                crc = jam_crc32_update(crc, body);
            }
            _ => {}
        }
    }

    bail!("Workbook 全局子流缺少 EOF");
}

/// Extend a validated WPS `/ETExtData` stream's `0x0FFB` (+ `0x003C` CONTINUE) XF table
/// from `old_xf_count` to `new_xf_count`, appending `(new_xf_count - old_xf_count) * 8`
/// zero bytes and preserving all trailing metadata records (`0x0FF7..0x0FF3`, `0x000A`).
///
/// When the caller has rebuilt the `/Workbook` stream with new `FONT`/`FORMAT`/`XF` records,
/// prefer [`extend_wps_etextdata_xfs_with_checksum`] with [`compute_wps_style_checksum`] so
/// WPS 12 validates the updated `0x0FFB[0..4]` JamCRC prefix cleanly.
#[allow(dead_code)]
pub(crate) fn extend_wps_etextdata_xfs(
    bytes: &[u8],
    old_xf_count: usize,
    new_xf_count: usize,
) -> Result<Vec<u8>> {
    extend_wps_etextdata_xfs_with_checksum(bytes, old_xf_count, new_xf_count, None)
}

/// Variant of [`extend_wps_etextdata_xfs`] that optionally writes a newly computed WPS style
/// JamCRC checksum (see [`compute_wps_style_checksum`]) into `0x0FFB[0..4]`.
#[allow(dead_code)]
pub(crate) fn extend_wps_etextdata_xfs_with_checksum(
    bytes: &[u8],
    old_xf_count: usize,
    new_xf_count: usize,
    new_checksum: Option<u32>,
) -> Result<Vec<u8>> {
    let info = validate_wps_etextdata(bytes, Some(old_xf_count), None)?;
    ensure!(
        new_xf_count >= old_xf_count,
        "ETExtData XF 数量不能缩减 ({old_xf_count} -> {new_xf_count})"
    );
    ensure!(
        new_xf_count <= usize::from(u16::MAX),
        "ETExtData XF 数量超过 BIFF8 上限 ({new_xf_count})"
    );
    if new_xf_count == old_xf_count && new_checksum.is_none() {
        return Ok(bytes.to_vec());
    }

    let mut pos = 0usize;
    let (bof_tag, bof_body) = next_record(bytes, &mut pos)?;
    ensure!(bof_tag == BOF && bof_body.len() == 16, "ETExtData BOF 无效");
    let bof_end = pos;

    let (ffb_tag, ffb_body) = next_record(bytes, &mut pos)?;
    ensure!(ffb_tag == WPS_XF_EXT, "ETExtData 缺少 0x0FFB 记录");
    let mut payload = Vec::with_capacity(6 + new_xf_count * 8);
    payload.extend_from_slice(ffb_body);

    while pos < bytes.len() {
        let peek_tag = word(bytes, pos)?;
        if peek_tag != CONTINUE {
            break;
        }
        let (_, cont_body) = next_record(bytes, &mut pos)?;
        payload.extend_from_slice(cont_body);
    }
    let tail_start = pos;

    ensure!(
        payload.len() == 6 + old_xf_count * 8,
        "ETExtData 0x0FFB 负载长度不一致"
    );
    if let Some(crc) = new_checksum {
        payload[0..4].copy_from_slice(&crc.to_le_bytes());
    }
    payload[4..6].copy_from_slice(&(new_xf_count as u16).to_le_bytes());
    payload.resize(6 + new_xf_count * 8, 0);

    let mut out = Vec::with_capacity(bof_end + payload.len() + 32 + (bytes.len() - tail_start));
    out.extend_from_slice(&bytes[..bof_end]);
    for (idx, chunk) in payload.chunks(MAX_BIFF_BODY).enumerate() {
        let tag = if idx == 0 { WPS_XF_EXT } else { CONTINUE };
        out.extend_from_slice(&tag.to_le_bytes());
        out.extend_from_slice(&(chunk.len() as u16).to_le_bytes());
        out.extend_from_slice(chunk);
    }
    out.extend_from_slice(&bytes[tail_start..]);

    let verified = validate_wps_etextdata(&out, Some(new_xf_count), None)?;
    ensure!(
        verified.sheet_count == info.sheet_count,
        "ETExtData 重建后工作表数量发生变化"
    );
    Ok(out)
}

/// Used only when preflight did not supply the real counts. An exact match needs no
/// whole Workbook allocation or worksheet scan, including through the file-only API.
fn read_workbook_counts(mut reader: impl Read) -> Result<(usize, usize)> {
    let mut header = [0u8; 4];
    let mut buffer = [0u8; MAX_BIFF_BODY];
    let (mut xfs, mut sheets) = (0, 0);
    let mut first = true;
    loop {
        reader.read_exact(&mut header)?;
        let tag = word(&header, 0)?;
        let size = usize::from(word(&header, 2)?);
        let body = buffer.get_mut(..size).context("Workbook 记录长度超限")?;
        reader.read_exact(body)?;
        if first {
            ensure!(
                tag == BOF && size == 16 && word(body, 0)? == 0x0600 && word(body, 2)? == 5,
                "Workbook 缺少 BIFF8 全局子流"
            );
            first = false;
        } else {
            match tag {
                BOF => bail!("Workbook 全局子流缺少 EOF"),
                EOF => {
                    ensure!(size == 0, "Workbook 全局 EOF 损坏");
                    return Ok((xfs, sheets));
                }
                XF => xfs += 1,
                0x0085 => sheets += 1, // BoundSheet8
                _ => {}
            }
        }
    }
}

/// Keep surplus private slots opaque only when the main Workbook itself can be
/// relocated and every supported style reference resolves within its current XF table.
fn check_surplus_xf_coverage(data: &[u8], xf_count: usize, sheet_count: usize) -> Result<()> {
    use crate::xlsx::biff8_reloc::{WorkbookLayout, XFCRC, compute_globals_xfcrc};

    let layout = WorkbookLayout::parse(data)?;
    layout.ensure_relocatable()?;
    ensure!(
        layout.xf_locked.len() == xf_count && layout.substreams.len() == sheet_count,
        "Workbook 样式或工作表数量与预检不一致"
    );
    ensure!(
        layout.substreams.iter().all(|s| s.dt == 0),
        "无法核验非普通工作表的样式引用"
    );

    let expected_crc = compute_globals_xfcrc(data)?;
    let check_index = |index: u16| {
        ensure!(
            usize::from(index) < xf_count,
            "样式索引 {index} 超出主 XF 表"
        );
        Ok(())
    };
    let mut saw_crc = false;
    let mut pos = 0;
    while pos < layout.trailing_start {
        let globals = pos < layout.globals_end;
        let (tag, body) = next_record(data, &mut pos)?;
        ensure!(body.len() <= MAX_BIFF_BODY, "Workbook 记录长度超限");
        match tag {
            XF if globals => {
                ensure!(body.len() == 20, "Workbook XF 记录长度异常");
                let flags = word(body, 4)?;
                if flags & 0x0004 == 0 || flags >> 4 != 0x0FFF {
                    check_index(flags >> 4)?;
                }
            }
            XFCRC if globals => {
                ensure!(
                    !saw_crc && body.len() == 20 && word(body, 0)? == XFCRC,
                    "Workbook XFCRC 记录损坏或重复"
                );
                let stored_crc = (
                    word(body, 14)?,
                    u32::from_le_bytes(body[16..20].try_into()?),
                );
                ensure!(
                    stored_crc == expected_crc,
                    "Workbook XFCRC 与主样式表不匹配"
                );
                saw_crc = true;
            }
            0x0293 if globals => check_index(word(body, 0)? & 0x0FFF)?, // STYLE
            0x087D if globals => check_index(word(body, 14)?)?,         // XFExt
            // BLANK, NUMBER, LABEL, BOOLERR, FORMULA, RSTRING, LABELSST, RK.
            0x0201 | 0x0203 | 0x0204 | 0x0205 | 0x0006 | 0x00D6 | 0x00FD | 0x027E if !globals => {
                check_index(word(body, 4)?)?
            }
            0x00BE | 0x00BD if !globals => {
                // MULBLANK or MULRK
                let stride = if tag == 0x00BE { 2 } else { 6 };
                ensure!(body.len() >= 6 + stride, "多单元格记录被截断");
                let first = usize::from(word(body, 2)?);
                let last = usize::from(word(body, body.len() - 2)?);
                ensure!(
                    first <= last && last < 256 && body.len() == 6 + (last - first + 1) * stride,
                    "多单元格记录的样式索引与列范围不一致"
                );
                for entry in body[4..body.len() - 2].chunks_exact(stride) {
                    check_index(word(entry, 0)?)?;
                }
            }
            0x0208 if !globals && word(body, 12)? & 0x0080 != 0 => {
                check_index(word(body, 14)? & 0x0FFF)?
            }
            0x007D if !globals => check_index(word(body, 6)?)?, // COLINFO
            _ => {}
        }
    }
    ensure!(saw_crc, "Workbook 缺少 XFCRC，无法保留多余的 WPS 扩展槽");
    Ok(())
}

/// Verify that a CFB container has no digital signatures, no encryption/DRM streams,
/// and only known-safe sibling streams/storages so `/Workbook` stream relocation is safe.
///
/// - When `/Revision Log` exists, strictly validates it via [`validate_empty_revision_log`].
/// - When `/ETExtData` exists, verifies its framing, sheet references and XF coverage.
pub(crate) fn check_relocatable_cfb<F: Read + Seek>(
    cf: &mut cfb::CompoundFile<F>,
    expected_xf_count: Option<usize>,
    expected_sheet_count: Option<usize>,
    workbook_stream: Option<&[u8]>,
) -> Result<()> {
    ensure!(
        !cf.exists("/_signatures") && !cf.exists("/_xmlsignatures"),
        "工作簿含整份文档数字签名，不能重定位流"
    );
    ensure!(
        !cf.exists("/\u{6}DataSpaces") && !cf.exists("/EncryptedPackage"),
        "文件含访问控制或加密，不能重定位流"
    );

    let mut et_ext_path: Option<PathBuf> = None;
    let mut rev_log_path: Option<PathBuf> = None;

    for entry in cf.walk() {
        let p = entry.path();
        if p == Path::new("/") {
            continue;
        }
        ensure!(
            is_relocatable_cfb_path(p),
            "容器含未核验的私有流 {}，不能改变工作簿流长度",
            p.display()
        );
        if p.parent() == Some(Path::new("/")) {
            let lower = entry.name().to_ascii_lowercase();
            if is_root_stream_name(&lower) {
                ensure!(
                    entry.is_stream(),
                    "容器根条目 {} 不是标准流，不能改变工作簿流长度",
                    p.display()
                );
                if lower == "etextdata" {
                    et_ext_path = Some(p.to_path_buf());
                } else if lower == "revision log" {
                    rev_log_path = Some(p.to_path_buf());
                }
            }
        }
    }

    if let Some(rev_path) = rev_log_path {
        let raw = read_bounded_stream(
            cf.open_stream(&rev_path)?,
            MAX_REVISION_LOG_BYTES,
            "Revision Log",
        )?;
        validate_empty_revision_log(&raw)?;
    }

    if let Some(et_path) = et_ext_path {
        let raw =
            read_bounded_stream(cf.open_stream(&et_path)?, MAX_ETEXTDATA_BYTES, "WPS 扩展流")?;
        let info = validate_wps_etextdata(&raw, None, expected_sheet_count)?;
        if expected_xf_count == Some(info.xf_count) && expected_sheet_count.is_some() {
            return Ok(());
        }
        let part = if cf.is_stream("/Workbook") {
            "/Workbook"
        } else {
            "/Book"
        };
        let (xfs, sheets) = match (expected_xf_count, expected_sheet_count) {
            (Some(xfs), Some(sheets)) => (xfs, sheets),
            _ => {
                let counts = if let Some(bytes) = workbook_stream {
                    read_workbook_counts(bytes)?
                } else {
                    read_workbook_counts(BufReader::new(cf.open_stream(part)?))?
                };
                ensure!(
                    expected_xf_count.is_none_or(|n| n == counts.0)
                        && expected_sheet_count.is_none_or(|n| n == counts.1),
                    "Workbook 样式或工作表数量与预检不一致"
                );
                counts
            }
        };
        if expected_sheet_count.is_none() {
            validate_wps_etextdata(&raw, None, Some(sheets))?;
        }
        if info.xf_count != xfs {
            use crate::xlsx::biff8_reloc::MAX_BIFF8_XFS;
            ensure!(
                (16..=MAX_BIFF8_XFS).contains(&xfs) && info.xf_count > xfs,
                "ETExtData 样式槽数 ({}) 与工作簿 ({xfs}) 不兼容",
                info.xf_count
            );
            if let Some(bytes) = workbook_stream {
                check_surplus_xf_coverage(bytes, xfs, sheets)?;
            } else {
                // Open and save already hold the stream. Bound the exceptional second copy
                // for standalone CFB inspection when only a file handle is available.
                let bytes =
                    read_bounded_stream(cf.open_stream(part)?, 64 * 1024 * 1024, "Workbook")?;
                check_surplus_xf_coverage(&bytes, xfs, sheets)?;
            }
        }
    }

    Ok(())
}
