//! Append-only BIFF8 SST/CONTINUE/EXTSST builder and cross-sheet pointer relocator.
//!
//! Safety invariants:
//! - Existing SST entries `0..orig_unique` are preserved byte-for-byte at their original indices
//!   (including rich-text runs, ExtRst phonetics, and CONTINUE-split character arrays), so
//!   `/ETExtData`, shared strings, charts, or unknown SST consumers are never mutated.
//! - New strings are appended at `orig_unique..` with valid `<= 8224`-byte `SST`/`CONTINUE`
//!   framing (emitting the mandatory 1-byte `fHighByte` flag only when a `CONTINUE` splits a
//!   string's character array, never before a fresh string header).
//! - `EXTSST` (`0x00FF`) is rebuilt with exact new absolute stream offsets (`ib`) and owning
//!   record relative offsets (`cb`).
//! - Every `BOUNDSHEET` (`0x0085`) `lbPlyPos` is relocated accurately (including chart/macro sheets).
//! - Every worksheet `INDEX` (`0x020B`) record is relocated accurately:
//!   * `INDEX[12..16]` is shifted ONLY when it originally equaled the absolute offset of
//!     `DefColWidth` (`0x0055`). WPS 12.0 writes a constant `1829` (`0x0725`) in `INDEX[12..16]`
//!     which is preserved verbatim; `0` is likewise preserved verbatim.
//!   * Every `DBCELL` (`0x00D7`) offset in `INDEX[16..]` is validated and relocated accurately.
//! - Length-changing relocation is gated on verified MS-XLS BIFF8 records (including validating
//!   `MSODRAWINGGROUP` `OfficeArtFBSE.foDelay == 0`) and known-safe CFB sibling streams.

use anyhow::{Context, Result, bail, ensure};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek};
use std::ops::Range;
use std::path::Path;

pub(crate) const BOF: u16 = 0x0809;
pub(crate) const EOF: u16 = 0x000A;
pub(crate) const CONTINUE: u16 = 0x003C;
pub(crate) const BOUNDSHEET: u16 = 0x0085;
pub(crate) const SST: u16 = 0x00FC;
pub(crate) const EXTSST: u16 = 0x00FF;
pub(crate) const RECALCID: u16 = 0x01C1;
pub(crate) const XF: u16 = 0x00E0;
pub(crate) const INDEX: u16 = 0x020B;
pub(crate) const DEF_COL_WIDTH: u16 = 0x0055;
pub(crate) const DBCELL: u16 = 0x00D7;
pub(crate) const MSODRAWINGGROUP: u16 = 0x00EB;
pub(crate) const MAX_BIFF_BODY: usize = 8224;
const MIN_WORKBOOK_STREAM_LEN: usize = 4096;
/// WPS 12.0 writes constant 1829 (0x0725) in INDEX[12..16] instead of DefColWidth stream offset.
const WPS_INDEX_IBNM_CONST: u32 = 1829;

#[inline]
fn word(b: &[u8], at: usize) -> Result<u16> {
    Ok(u16::from_le_bytes(
        b.get(at..at + 2)
            .context("BIFF8 字段截断")?
            .try_into()?,
    ))
}

#[inline]
fn dword(b: &[u8], at: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(
        b.get(at..at + 4)
            .context("BIFF8 位置字段截断")?
            .try_into()?,
    ))
}

#[inline]
fn next_record(data: &[u8], pos: &mut usize) -> Result<(usize, u16, Range<usize>)> {
    let rec_start = *pos;
    let id = word(data, rec_start)?;
    let len = usize::from(word(data, rec_start + 2)?);
    let body_start = rec_start + 4;
    let body_end = body_start
        .checked_add(len)
        .filter(|&p| p <= data.len())
        .context("BIFF8 记录截断")?;
    *pos = body_end;
    Ok((rec_start, id, body_start..body_end))
}

#[inline]
fn begin_rec(out: &mut Vec<u8>, tag: u16) -> usize {
    out.extend_from_slice(&tag.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.len()
}

#[inline]
fn end_rec(out: &mut Vec<u8>, body_start: usize) -> Result<()> {
    let body_len = out.len().saturating_sub(body_start);
    ensure!(body_len <= MAX_BIFF_BODY, "BIFF8 记录体超过 8224 字节上限");
    out[body_start - 2..body_start].copy_from_slice(&(body_len as u16).to_le_bytes());
    Ok(())
}

fn append_record(out: &mut Vec<u8>, tag: u16, body: &[u8]) -> Result<()> {
    ensure!(body.len() <= MAX_BIFF_BODY, "BIFF8 记录体超过 8224 字节上限");
    out.extend_from_slice(&tag.to_le_bytes());
    out.extend_from_slice(&(body.len() as u16).to_le_bytes());
    out.extend_from_slice(body);
    Ok(())
}

fn decode_biff_str(bytes: &[u8], wide: bool) -> Result<String> {
    if wide {
        ensure!(bytes.len() % 2 == 0, "UTF-16 字符串长度不完整");
        let units: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        Ok(String::from_utf16(&units)?)
    } else {
        Ok(bytes.iter().map(|&c| char::from(c)).collect())
    }
}

/// Verified CFB sibling stream/storage allowlist for length-changing `/Workbook` relocation.
/// Unknown vendor streams (e.g. `/VendorObjects/attachment`) are rejected for length-changing
/// relocation because we cannot prove they do not hold byte offsets into `/Workbook`.
pub(crate) fn is_relocatable_cfb_path(path: &Path) -> bool {
    let mut comps = path.components().filter_map(|c| match c {
        std::path::Component::Normal(s) => s.to_str(),
        _ => None,
    });
    let Some(first) = comps.next() else {
        return true; // Root storage "/"
    };
    let is_root_entry = comps.next().is_none();
    if is_root_entry {
        let lower = first.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "workbook"
                | "book"
                | "etextdata"
                | "\u{1}compobj"
                | "\u{5}summaryinformation"
                | "\u{5}documentsummaryinformation"
        ) {
            return true;
        }
    }
    let first_lower = first.to_ascii_lowercase();
    matches!(
        first_lower.as_str(),
        "_sx_db_cur" | "msodatastore" | "_vba_project_cur"
    )
}

/// Validate WPS `/ETExtData` stream structure (BOF 0x0809 -> 0x0FFB [+ 0x003C CONTINUE]
/// per-XF extended attributes -> 0x0FF7 per-sheet paper metadata -> EOF 0x000A).
/// Confirms zero SST indices, zero Workbook stream offsets, and matching XF/sheet counts.
fn validate_wps_etextdata(
    bytes: &[u8],
    expected_xf_count: usize,
    expected_sheet_count: usize,
) -> Result<()> {
    let mut pos = 0usize;
    let mut stage = 0u8;
    let mut ffb_expected = 0usize;
    let mut ffb_seen = 0usize;
    let mut xf_count = 0usize;
    let mut sheet_count = 0usize;

    while pos < bytes.len() {
        let (_, tag, body_r) = next_record(bytes, &mut pos)?;
        let size = body_r.len();
        let body = &bytes[body_r];
        match (stage, tag) {
            (0, BOF) if size == 16 => stage = 1,
            (1, 0x0FFB) if (6..=MAX_BIFF_BODY).contains(&size) => {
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
            (2 | 3, 0x0FF7) if size == 12 && ffb_seen == ffb_expected => {
                let idx = usize::from(word(body, 0)?);
                ensure!(idx == sheet_count, "ETExtData 0x0FF7 工作表索引不连续");
                sheet_count += 1;
                stage = 3;
            }
            (2 | 3, EOF) if size == 0 && ffb_seen == ffb_expected => stage = 4,
            _ => bail!("ETExtData 含未核验记录 0x{tag:04X} (len={size})"),
        }
    }
    ensure!(stage == 4 && ffb_seen == ffb_expected, "ETExtData 结构不完整");
    ensure!(
        xf_count == expected_xf_count
            && (sheet_count == 0 || sheet_count == expected_sheet_count),
        "ETExtData XF({xf_count}!={expected_xf_count}) 或工作表数({sheet_count}!={expected_sheet_count})不匹配"
    );
    Ok(())
}

/// Verify that a CFB container has no digital signatures, no encryption/DRM streams,
/// and only known-safe sibling streams/storages so `/Workbook` stream relocation is safe.
/// If `/ETExtData` is present, validates its record structure against `xf_count` and `sheet_count`.
pub(crate) fn check_relocatable_cfb<F: Read + Seek>(
    cf: &mut cfb::CompoundFile<F>,
    expected_xf_count: Option<usize>,
    expected_sheet_count: Option<usize>,
) -> Result<()> {
    ensure!(
        !cf.exists("/_signatures") && !cf.exists("/_xmlsignatures"),
        "工作簿含整份文档数字签名，不能重定位流"
    );
    ensure!(
        !cf.exists("/\u{6}DataSpaces") && !cf.exists("/EncryptedPackage"),
        "文件含访问控制或加密，不能重定位流"
    );
    let mut et_ext_path = None;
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
        if entry.is_stream()
            && p.parent() == Some(Path::new("/"))
            && entry.name().eq_ignore_ascii_case("ETExtData")
        {
            et_ext_path = Some(p.to_path_buf());
        }
    }
    if let (Some(et_path), Some(xfs), Some(sheets)) =
        (et_ext_path, expected_xf_count, expected_sheet_count)
    {
        let mut raw = Vec::new();
        cf.open_stream(&et_path)?.read_to_end(&mut raw)?;
        validate_wps_etextdata(&raw, xfs, sheets)?;
    }
    Ok(())
}

/// Standard MS-XLS BIFF8 record IDs whose payloads are known not to store unmanaged absolute
/// offsets into the `/Workbook` stream (absolute-offset records `BOUNDSHEET`, `INDEX`, `EXTSST`,
/// and `MSODRAWINGGROUP` are explicitly parsed/relocated/validated; `FILEPASS` is rejected).
#[rustfmt::skip]
fn known_safe_reloc_biff8_tag(tag: u16) -> bool {
    matches!(
        tag,
        // Standard MS-XLS §2.3.2 records (excluding 0x002F FILEPASS and 0x0086 WRITEPROT)
        6 | 10 | 12..=21 | 23..=29 | 34..=35 | 38..=43 | 49 | 51 | 60..=61 | 64..=66 | 77
        | 80..=82 | 85 | 89..=97 | 99 | 125 | 128..=133 | 140..=141 | 144 | 146 | 151..=158
        | 160..=161 | 174..=178 | 180..=182 | 184..=185 | 189..=190 | 193 | 197..=211
        | 213..=218 | 220..=222 | 224..=227 | 229 | 233 | 235..=237 | 239..=242 | 244..=249
        | 251..=253 | 255..=256 | 259 | 290 | 311..=312 | 315 | 317..=320 | 330..=331
        | 333..=340 | 351..=353 | 401..=408 | 425..=434 | 437..=446 | 448..=450 | 512..=513
        | 515..=517 | 519..=520 | 523 | 545 | 549 | 566 | 574 | 638 | 659 | 1048 | 1054
        | 1084 | 1212 | 2048..=2064 | 2066..=2067 | 2128..=2138 | 2146..=2152 | 2154..=2156
        | 2161..=2162 | 2164..=2175 | 2180..=2192 | 2194..=2207 | 2211..=2215
        // Chart substream BIFF8 records (0x1001..=0x1068)
        | 4097..=4099 | 4102..=4103 | 4105..=4109 | 4116..=4130 | 4132..=4135 | 4146..=4149
        | 4154 | 4156..=4161 | 4163..=4166 | 4168 | 4170..=4171 | 4174..=4177 | 4187..=4189
        | 4191..=4200
    )
}

/// Validate an OfficeArt `MSODRAWINGGROUP` payload (`0x00EB` + any continuations).
/// Every `OfficeArtFBSE` (`0xF007`) inside `OfficeArtBStoreContainer` (`0xF001`) must have
/// `foDelay == 0` (inline BLIP, zero external Workbook stream byte offset).
fn validate_msodrawinggroup(buf: &[u8]) -> Result<()> {
    ensure!(buf.len() >= 8, "MSODRAWINGGROUP 记录过短");
    let rec_type = word(buf, 2)?;
    let rec_len = dword(buf, 4)? as usize;
    ensure!(
        rec_type == 0xF000 && 8usize.checked_add(rec_len) == Some(buf.len()),
        "MSODRAWINGGROUP 根节点不是完整的 OfficeArtDggContainer (0x{rec_type:04X})"
    );
    let mut p = 8usize;
    while p < buf.len() {
        ensure!(p + 8 <= buf.len(), "MSODRAWINGGROUP 子记录头截断");
        let child_type = word(buf, p + 2)?;
        let child_len = dword(buf, p + 4)? as usize;
        let child_end = p
            .checked_add(8)
            .and_then(|v| v.checked_add(child_len))
            .filter(|&e| e <= buf.len())
            .context("MSODRAWINGGROUP 子记录越界")?;
        let child_body = &buf[p + 8..child_end];
        match child_type {
            0xF006 | 0xF00B | 0xF11E | 0xF122 => {}
            0xF001 => {
                // OfficeArtBStoreContainer: walk every OfficeArtFBSE (0xF007)
                let mut bp = 0usize;
                while bp < child_body.len() {
                    ensure!(bp + 8 <= child_body.len(), "BStoreContainer 子记录头截断");
                    let btype = word(child_body, bp + 2)?;
                    let blen = dword(child_body, bp + 4)? as usize;
                    let bend = bp
                        .checked_add(8)
                        .and_then(|v| v.checked_add(blen))
                        .filter(|&e| e <= child_body.len())
                        .context("BStoreContainer 子记录越界")?;
                    ensure!(
                        btype == 0xF007 && blen >= 36,
                        "BStoreContainer 含未核验的绘图项 0x{btype:04X}"
                    );
                    let fo_delay = dword(child_body, bp + 8 + 28)?;
                    ensure!(
                        fo_delay == 0,
                        "OfficeArtFBSE 含非零延迟流偏移 foDelay={fo_delay}，不能重定位"
                    );
                    let blip_size = dword(child_body, bp + 8 + 20)? as usize;
                    let cb_name = usize::from(child_body[bp + 8 + 33]);
                    let inline_total = 36usize
                        .checked_add(cb_name)
                        .and_then(|v| v.checked_add(blip_size))
                        .context("OfficeArtFBSE 内联 BLIP 长度溢出")?;
                    ensure!(
                        inline_total == blen,
                        "OfficeArtFBSE 内联 BLIP 长度 ({inline_total}) 与记录体 ({blen}) 不匹配"
                    );
                    bp = bend;
                }
                ensure!(bp == child_body.len(), "BStoreContainer 边界不对齐");
            }
            other => bail!("MSODRAWINGGROUP 含未核验的绘图容器 0x{other:04X}"),
        }
        p = child_end;
    }
    ensure!(p == buf.len(), "MSODRAWINGGROUP 边界不对齐");
    Ok(())
}

/// Metadata for a worksheet's `INDEX` (`0x020B`) record.
#[allow(dead_code)]
#[derive(Clone, Debug)]
pub(crate) struct SheetIndexInfo {
    /// Sheet-relative offset of the `INDEX` record header.
    pub(crate) record_rel: usize,
    /// Original `INDEX` body length (`>= 16`, multiple of 4).
    pub(crate) body_len: usize,
    /// Original `INDEX[12..16]` value (DefColWidth offset in Excel; constant 1829 in WPS).
    pub(crate) ibnm_raw: u32,
    /// True iff `ibnm_raw` pointed to the original `DefColWidth` (`0x0055`) record.
    pub(crate) ibnm_is_defcol: bool,
    /// Sheet-relative offset of `DefColWidth` (`0x0055`), if present.
    pub(crate) defcol_rel: Option<usize>,
    /// Sheet-relative offsets of all top-level `DBCELL` (`0x00D7`) records.
    pub(crate) dbcell_rels: Vec<usize>,
}

/// Metadata for one `BOUNDSHEET` substream (worksheet, chart sheet, macro sheet, etc.).
#[allow(dead_code)]
#[derive(Clone, Debug)]
pub(crate) struct SheetSubstreamInfo {
    /// Index in `WorkbookLayout::substreams` (ordered by original stream offset).
    pub(crate) stream_order: usize,
    /// Offset of the 4-byte `lbPlyPos` field inside the `BOUNDSHEET` record in Globals.
    pub(crate) boundsheet_pos_field: usize,
    /// Byte range `start..end` of this substream (`BOF` through `EOF`, inclusive).
    pub(crate) range: Range<usize>,
    /// `BOUNDSHEET` `dt` byte (`0` = worksheet).
    pub(crate) dt: u8,
    /// Decoded sheet name.
    pub(crate) name: String,
    /// Top-level `INDEX` (`0x020B`) metadata, if present.
    pub(crate) index: Option<SheetIndexInfo>,
}

/// Parsed structure of a BIFF8 `Workbook` stream suitable for safe relocation.
#[allow(dead_code)]
#[derive(Clone, Debug)]
pub(crate) struct WorkbookLayout {
    pub(crate) original_len: usize,
    /// Byte offset of Globals `EOF` (`0x000A`) record header.
    pub(crate) globals_eof_pos: usize,
    /// Byte offset immediately after Globals `EOF` (`0x000A`).
    pub(crate) globals_end: usize,
    /// Byte range covering `SST` (`0x00FC`) + all immediately following `CONTINUE` (`0x003C`) records.
    pub(crate) sst_range: Option<Range<usize>>,
    /// Byte range covering `EXTSST` (`0x00FF`) immediately following `sst_range`, if present.
    pub(crate) extsst_range: Option<Range<usize>>,
    /// Byte range of the 4-byte engine version field in `RECALCID` (`0x01C1`), if present and valid.
    pub(crate) recalc_field: Option<Range<usize>>,
    /// Per-XF `fLocked` bit (`body[4] & 1 != 0`) from Globals `XF` (`0x00E0`) records.
    pub(crate) xf_locked: Vec<bool>,
    /// All `BOUNDSHEET` substreams ordered by original stream offset.
    pub(crate) substreams: Vec<SheetSubstreamInfo>,
    /// Worksheet (`dt == 0`) name -> index into `substreams`.
    pub(crate) sheet_by_name: HashMap<String, usize>,
    /// Byte offset where trailing zero padding starts (end of last substream).
    pub(crate) trailing_start: usize,
    /// If `Some(reason)`, length-changing pointer relocation is unsafe on this stream.
    pub(crate) reloc_issue: Option<String>,
}

impl WorkbookLayout {
    /// Parse a BIFF8 `Workbook` stream, validating encryption/workbook-protection invariants
    /// and auditing relocation safety across Globals and all substreams.
    pub(crate) fn parse(data: &[u8]) -> Result<Self> {
        ensure!(
            data.len() >= 8
                && word(data, 0)? == BOF
                && word(data, 4)? == 0x0600
                && word(data, 6)? == 0x0005,
            "只支持 BIFF8 工作簿"
        );

        let mut sst_range: Option<Range<usize>> = None;
        let mut extsst_range: Option<Range<usize>> = None;
        let mut recalc_field: Option<Range<usize>> = None;
        let mut xf_locked = Vec::new();
        let mut raw_sheets: Vec<(usize, usize, u8, String)> = Vec::new();
        let mut seen_offsets = HashSet::new();
        let mut seen_ws_names = HashSet::new();
        let mut reloc_issue: Option<String> = None;
        let mut record_issue = |msg: String| {
            if reloc_issue.is_none() {
                reloc_issue = Some(msg);
            }
        };

        let mut p = 0usize;
        let globals_eof_pos;
        let globals_end;
        loop {
            let (rec_start, id, body_range) = next_record(data, &mut p)?;
            let b = &data[body_range.clone()];
            match id {
                EOF => {
                    ensure!(b.is_empty(), "全局 EOF 记录无效");
                    globals_eof_pos = rec_start;
                    globals_end = p;
                    break;
                }
                BOF => {
                    ensure!(rec_start == 0, "全局子流含嵌套 BOF");
                }
                0x002F | 0x0086 => bail!("文件含加密或写入保留设置"),
                0x0012 | 0x0013 | 0x0019 | 0x01AF | 0x01BC if word(b, 0)? != 0 => {
                    bail!("工作簿已受保护")
                }
                0x005B if b.len() < 6 || word(b, 0)? != 0 || word(b, 2)? != 0 => {
                    bail!("文件设置了修改权限")
                }
                XF => {
                    let locked = b.len() >= 6 && (word(b, 4)? & 1) != 0;
                    xf_locked.push(locked);
                }
                BOUNDSHEET => {
                    let offset = usize::try_from(dword(b, 0)?)?;
                    ensure!(
                        offset < data.len() && seen_offsets.insert(offset),
                        "工作表偏移错误"
                    );
                    let dt = *b.get(5).context("BOUNDSHEET 截断")?;
                    let chars = usize::from(*b.get(6).context("表名不完整")?);
                    let wide = (*b.get(7).context("表名不完整")? & 1) != 0;
                    let name = decode_biff_str(
                        b.get(8..8 + chars * if wide { 2 } else { 1 })
                            .context("表名不完整")?,
                        wide,
                    )?;
                    if dt == 0 {
                        ensure!(seen_ws_names.insert(name.clone()), "表名重复");
                    }
                    raw_sheets.push((offset, body_range.start, dt, name));
                }
                SST => {
                    ensure!(sst_range.is_none(), "多个共享字符串表");
                    ensure!(b.len() >= 8, "SST 记录头不完整");
                    let mut tail = p;
                    while tail + 4 <= data.len() && word(data, tail)? == CONTINUE {
                        let (_, _, _) = next_record(data, &mut tail)?;
                    }
                    sst_range = Some(rec_start..tail);
                    p = tail;
                }
                EXTSST => {
                    if extsst_range.is_some()
                        || sst_range.as_ref().is_none_or(|r| r.end != rec_start)
                    {
                        record_issue("ExtSST 位置不在 SST 紧随其后".into());
                    } else {
                        if let Err(e) = validate_extsst(data, sst_range.as_ref().unwrap(), b) {
                            record_issue(format!("ExtSST 校验失败: {e}"));
                        }
                        extsst_range = Some(rec_start..p);
                    }
                }
                RECALCID if b.len() == 8 && word(b, 0)? == RECALCID => {
                    recalc_field = Some(body_range.start + 4..body_range.end);
                }
                MSODRAWINGGROUP => {
                    // Collect contiguous MSODRAWINGGROUP (0x00EB) + CONTINUE (0x003C) payload
                    let mut dg = b.to_vec();
                    let mut tail = p;
                    while tail + 4 <= data.len() {
                        let next_tag = word(data, tail)?;
                        if next_tag != MSODRAWINGGROUP && next_tag != CONTINUE {
                            break;
                        }
                        let (_, _, nr) = next_record(data, &mut tail)?;
                        dg.extend_from_slice(&data[nr]);
                    }
                    if let Err(e) = validate_msodrawinggroup(&dg) {
                        record_issue(format!("绘图组重定位校验失败: {e}"));
                    }
                    p = tail;
                }
                _ => {
                    if !known_safe_reloc_biff8_tag(id) {
                        record_issue(format!("全局记录 0x{id:04X} 的重定位安全性尚未核验"));
                    }
                }
            }
        }

        // Sort substreams by original BOF offset in stream
        raw_sheets.sort_unstable_by_key(|s| s.0);
        let mut substreams = Vec::with_capacity(raw_sheets.len());
        let mut sheet_by_name = HashMap::new();
        let mut cursor = globals_end;

        for (stream_order, (start, boundsheet_pos_field, dt, name)) in
            raw_sheets.into_iter().enumerate()
        {
            if start != cursor {
                record_issue(format!(
                    "子流 {} 起点 {start} 与上一子流终点 {cursor} 不连续",
                    name
                ));
            }
            let (end, index, sheet_issue) = scan_substream(data, start, dt)?;
            if let Some(issue) = sheet_issue {
                record_issue(issue);
            }
            if dt == 0 {
                sheet_by_name.insert(name.clone(), stream_order);
            }
            substreams.push(SheetSubstreamInfo {
                stream_order,
                boundsheet_pos_field,
                range: start..end,
                dt,
                name,
                index,
            });
            cursor = end;
        }

        if cursor <= data.len() && !data[cursor..].iter().all(|&b| b == 0) {
            record_issue("工作表子流末尾存在非零未识别尾部数据".into());
        }

        Ok(Self {
            original_len: data.len(),
            globals_eof_pos,
            globals_end,
            sst_range,
            extsst_range,
            recalc_field,
            xf_locked,
            substreams,
            sheet_by_name,
            trailing_start: cursor,
            reloc_issue,
        })
    }

    /// Ensure this stream passed all safety checks required for length-changing pointer relocation.
    pub(crate) fn ensure_relocatable(&self) -> Result<()> {
        if let Some(issue) = &self.reloc_issue {
            bail!("{issue}");
        }
        Ok(())
    }

    /// Returns the combined byte range of `SST` + `CONTINUE`s + optional `EXTSST`, if present.
    pub(crate) fn sst_and_extsst_range(&self) -> Option<Range<usize>> {
        let sst = self.sst_range.as_ref()?;
        let end = self.extsst_range.as_ref().map_or(sst.end, |e| e.end);
        Some(sst.start..end)
    }
}

fn validate_extsst(data: &[u8], sst_range: &Range<usize>, body: &[u8]) -> Result<()> {
    ensure!(
        body.len() >= 2 && (body.len() - 2) % 8 == 0,
        "ExtSST 记录长度无效"
    );
    let dsst = usize::from(word(body, 0)?);
    let unique = dword(data, sst_range.start + 8)? as usize;
    let bucket_count = (body.len() - 2) / 8;
    if unique == 0 {
        ensure!(bucket_count == 0, "空 SST 不应有 ExtSST 桶");
        return Ok(());
    }
    ensure!(dsst > 0, "ExtSST 步长为 0");
    ensure!(
        bucket_count == unique.div_ceil(dsst),
        "ExtSST 桶数 {bucket_count} 与 SST 唯一串数 {unique}/步长 {dsst} 不匹配"
    );
    let mut owner = sst_range.start;
    let mut prev_abs = None;
    for chunk in body[2..].chunks_exact(8) {
        let abs = dword(chunk, 0)? as usize;
        let rel = usize::from(word(chunk, 4)?);
        let wanted_owner = abs.checked_sub(rel).context("ExtSST 偏移下溢")?;
        while owner < wanted_owner && owner < sst_range.end {
            let len = usize::from(word(data, owner + 2)?);
            owner += 4 + len;
        }
        ensure!(
            owner == wanted_owner && owner < sst_range.end,
            "ExtSST 指针未命中所属 SST/CONTINUE 记录"
        );
        let owner_len = usize::from(word(data, owner + 2)?);
        ensure!(
            rel >= if owner == sst_range.start { 12 } else { 4 }
                && rel < 4 + owner_len
                && prev_abs.is_none_or(|v| v < abs),
            "ExtSST 指针未命中所属 SST/CONTINUE 记录"
        );
        prev_abs = Some(abs);
    }
    Ok(())
}

fn scan_substream(
    data: &[u8],
    start: usize,
    dt: u8,
) -> Result<(usize, Option<SheetIndexInfo>, Option<String>)> {
    let mut p = start;
    let (_, tag, bof_body) = next_record(data, &mut p)?;
    ensure!(
        tag == BOF && bof_body.len() >= 4 && word(&data[bof_body.clone()], 0)? == 0x0600,
        "工作表 BOF 头无效"
    );
    if dt == 0 {
        ensure!(
            word(&data[bof_body], 2)? == 0x0010,
            "普通工作表 BOF 类型不匹配"
        );
    }

    let mut nested = 0usize;
    let mut index_rec: Option<(usize, Range<usize>)> = None;
    let mut defcol_rel: Option<usize> = None;
    let mut dbcell_rels: Vec<usize> = Vec::new();
    let mut issue: Option<String> = None;
    let mut record_issue = |msg: String| {
        if issue.is_none() {
            issue = Some(msg);
        }
    };

    loop {
        let (rec_start, id, body_range) = next_record(data, &mut p)?;
        if id == BOF {
            nested += 1;
            continue;
        }
        if id == EOF {
            if nested == 0 {
                ensure!(body_range.is_empty(), "工作表 EOF 长度无效");
                break;
            }
            nested -= 1;
            continue;
        }
        if !known_safe_reloc_biff8_tag(id) {
            record_issue(format!(
                "工作表记录 0x{id:04X} (nested={nested}) 的重定位安全性尚未核验"
            ));
        }
        if nested > 0 {
            continue;
        }
        match id {
            INDEX => {
                if index_rec.is_some() || body_range.len() < 16 || body_range.len() % 4 != 0 {
                    record_issue("INDEX 记录重复或长度无效".into());
                } else {
                    index_rec = Some((rec_start - start, body_range));
                }
            }
            DEF_COL_WIDTH => {
                if defcol_rel.is_some() {
                    record_issue("重复的 DefColWidth 记录".into());
                } else {
                    defcol_rel = Some(rec_start - start);
                }
            }
            DBCELL => {
                dbcell_rels.push(rec_start - start);
            }
            _ => {}
        }
    }

    let index_info = if let Some((record_rel, body_range)) = index_rec {
        let body = &data[body_range.clone()];
        let ibnm_raw = dword(body, 12)?;
        let defcol_abs = defcol_rel.map(|rel| start + rel);
        let ibnm_is_defcol = defcol_abs.is_some_and(|abs| abs == ibnm_raw as usize);
        if !ibnm_is_defcol && ibnm_raw != 0 && ibnm_raw != WPS_INDEX_IBNM_CONST {
            record_issue(format!(
                "INDEX[12..16] 含未知偏移/常量 0x{ibnm_raw:08X}（既非 DefColWidth 也非 0/1829）"
            ));
        }
        let slot_count = (body.len() - 16) / 4;
        if slot_count != dbcell_rels.len() {
            record_issue(format!(
                "INDEX DBCELL 槽位数量 ({slot_count}) 与实际 DBCELL 记录数 ({}) 不一致",
                dbcell_rels.len()
            ));
        } else {
            for (k, &db_rel) in dbcell_rels.iter().enumerate() {
                let recorded = dword(body, 16 + k * 4)? as usize;
                let expected = start + db_rel;
                if recorded != expected {
                    record_issue(format!(
                        "INDEX DBCELL[{k}] 偏移 0x{recorded:X} 与实际位置 0x{expected:X} 不符"
                    ));
                    break;
                }
            }
        }
        Some(SheetIndexInfo {
            record_rel,
            body_len: body.len(),
            ibnm_raw,
            ibnm_is_defcol,
            defcol_rel,
            dbcell_rels,
        })
    } else {
        None
    };

    Ok((p, index_info, issue))
}

#[derive(Clone, Debug)]
struct OrigChunk {
    /// Offset of this `SST` or `CONTINUE` record header relative to `sst_range.start`.
    rec_rel: usize,
    /// Verbatim body bytes of this `SST` or `CONTINUE` record.
    body: Vec<u8>,
}

/// Append-only BIFF8 Shared String Table builder.
///
/// Preserves every original SST entry `0..orig_unique` byte-for-byte at its original index
/// and appends new plain strings at `orig_unique..`.
#[derive(Clone, Debug)]
pub(crate) struct SstAppender {
    orig_total: u32,
    orig_unique: u32,
    orig_chunks: Vec<OrigChunk>,
    /// `(entry_rel_to_sst, owning_record_rel_to_sst)` for every original entry `0..orig_unique`.
    orig_starts: Vec<(usize, usize)>,
    /// Plain (no rich-text runs, no phonetic ExtRst) text -> SST index (covers both original & appended).
    plain_map: HashMap<String, u32>,
    /// Newly appended plain strings (assigned indices `orig_unique..`).
    appended: Vec<String>,
    /// Net change to `cstTotal` across all edits.
    ref_delta: i64,
}

#[allow(dead_code)]
impl SstAppender {
    /// Parse existing `SST` + `CONTINUE` records from `data` according to `layout`.
    /// If the workbook has no `SST` record, creates an empty appender (`orig_unique = 0`).
    pub(crate) fn from_stream(data: &[u8], layout: &WorkbookLayout) -> Result<Self> {
        let Some(sst_range) = layout.sst_range.clone() else {
            return Ok(Self {
                orig_total: 0,
                orig_unique: 0,
                orig_chunks: Vec::new(),
                orig_starts: Vec::new(),
                plain_map: HashMap::new(),
                appended: Vec::new(),
                ref_delta: 0,
            });
        };

        let mut chunks = Vec::new();
        let mut p = sst_range.start;
        while p < sst_range.end {
            let (rec_start, id, body_range) = next_record(data, &mut p)?;
            let expected_id = if chunks.is_empty() { SST } else { CONTINUE };
            ensure!(id == expected_id, "SST/CONTINUE 记录序列异常");
            chunks.push(OrigChunk {
                rec_rel: rec_start - sst_range.start,
                body: data[body_range].to_vec(),
            });
        }
        ensure!(
            !chunks.is_empty() && chunks[0].body.len() >= 8,
            "SST 头记录不完整"
        );
        let orig_total = dword(&chunks[0].body, 0)?;
        let orig_unique = dword(&chunks[0].body, 4)?;

        let mut cursor = SstChunkCursor {
            chunks: &chunks,
            chunk_idx: 0,
            offset: 8,
        };
        let mut orig_starts = Vec::with_capacity((orig_unique as usize).min(65_536));
        let mut plain_map = HashMap::new();
        let mut u16_scratch = Vec::with_capacity(256);

        for index in 0..orig_unique {
            let (entry_rel, rec_rel) = cursor.align_next_string()?;
            orig_starts.push((entry_rel, rec_rel));

            let cch = usize::from(cursor.read_u16()?);
            let flags = cursor.read_u8()?;
            ensure!(flags & !0x0D == 0 && cch <= 32767, "SST 字符串标志或长度无效");
            let wide = (flags & 0x01) != 0;
            let c_run = if (flags & 0x08) != 0 {
                usize::from(cursor.read_u16()?)
            } else {
                0
            };
            let cb_ext = if (flags & 0x04) != 0 {
                let n = cursor.read_u32()?;
                ensure!(
                    (4..=u32::from(u16::MAX) + 4).contains(&n),
                    "SST ExtRst 长度无效"
                );
                n as usize
            } else {
                0
            };

            let is_plain = c_run == 0 && cb_ext == 0;
            if is_plain {
                let text = cursor.read_chars(cch, wide, &mut u16_scratch)?;
                plain_map.entry(text).or_insert(index);
            } else if c_run == 0 && cb_ext == 16 {
                // Excel writes a 16-byte blank phonetic settings record (`01 00 0C 00 ... 00`)
                // on ordinary strings (e.g. `features.xls`); reusing it for equal plain text is safe.
                let text = cursor.read_chars(cch, wide, &mut u16_scratch)?;
                let ext = cursor.read_raw_bytes(16)?;
                let empty_phonetic =
                    ext.starts_with(&[1, 0, 12, 0]) && ext[8..16].iter().all(|&b| b == 0);
                if empty_phonetic {
                    plain_map.entry(text).or_insert(index);
                }
            } else {
                cursor.skip_chars(cch, wide)?;
                if c_run > 0 {
                    cursor.skip_raw(c_run.checked_mul(4).context("SST 格式段溢出")?)?;
                }
                if cb_ext > 0 {
                    cursor.skip_raw(cb_ext)?;
                }
            }
        }
        ensure!(cursor.is_at_end(), "SST 记录末尾含未解析的冗余字节");

        Ok(Self {
            orig_total,
            orig_unique,
            orig_chunks: chunks,
            orig_starts,
            plain_map,
            appended: Vec::new(),
            ref_delta: 0,
        })
    }

    pub(crate) fn orig_unique(&self) -> u32 {
        self.orig_unique
    }

    pub(crate) fn unique_count(&self) -> u32 {
        self.orig_unique + self.appended.len() as u32
    }

    /// True if any new string was appended or `cstTotal` changed.
    pub(crate) fn is_dirty(&self) -> bool {
        !self.appended.is_empty() || self.ref_delta != 0
    }

    /// Look up an existing plain string's SST index without appending.
    pub(crate) fn find_plain(&self, text: &str) -> Option<u32> {
        self.plain_map.get(text).copied()
    }

    /// Intern a plain text string: reuses an existing plain entry if present, otherwise appends
    /// at `orig_unique..` without mutating any original SST entry.
    pub(crate) fn intern(&mut self, text: &str) -> Result<u32> {
        let utf16_len = text.encode_utf16().count();
        ensure!(utf16_len <= 32767, "文本超出 Excel BIFF8 32767 字符上限");
        if let Some(&idx) = self.plain_map.get(text) {
            return Ok(idx);
        }
        let idx = self
            .orig_unique
            .checked_add(u32::try_from(self.appended.len())?)
            .context("SST 唯一字符串数量溢出")?;
        let owned = text.to_owned();
        self.plain_map.insert(owned.clone(), idx);
        self.appended.push(owned);
        Ok(idx)
    }

    /// Record a signed delta to `SST.cstTotal` (`+1` when a non-`LABELSST` cell becomes `LABELSST`,
    /// `-1` when a `LABELSST` cell is cleared or changed to non-text, `0` when repointing an
    /// existing `LABELSST` cell).
    pub(crate) fn adjust_total_refs(&mut self, delta: i64) {
        self.ref_delta = self.ref_delta.saturating_add(delta);
    }

    /// Serialize the updated `SST` + `CONTINUE` records and return `(sst_bytes, starts)` where
    /// `starts[i] = (entry_rel_to_sst, owning_record_rel_to_sst)`.
    pub(crate) fn build_sst_and_starts(&self) -> Result<(Vec<u8>, Vec<(usize, usize)>)> {
        let new_total_i64 = i64::from(self.orig_total)
            .checked_add(self.ref_delta)
            .context("SST 引用总数溢出")?;
        ensure!(new_total_i64 >= 0, "SST 引用总数变为负数");
        let new_total = u32::try_from(new_total_i64).context("SST 引用总数超出 u32")?;
        let new_unique = self
            .orig_unique
            .checked_add(u32::try_from(self.appended.len())?)
            .context("SST 唯一串数量超出 u32")?;

        if self.orig_chunks.is_empty() && self.appended.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }

        let mut out = Vec::new();
        let mut starts = self.orig_starts.clone();
        starts.reserve(self.appended.len());

        let mut rec_start = if self.orig_chunks.is_empty() {
            let start = begin_rec(&mut out, SST);
            out.extend_from_slice(&new_total.to_le_bytes());
            out.extend_from_slice(&new_unique.to_le_bytes());
            start
        } else {
            let last_idx = self.orig_chunks.len() - 1;
            for (idx, chunk) in self.orig_chunks[..last_idx].iter().enumerate() {
                let tag = if idx == 0 { SST } else { CONTINUE };
                append_record(&mut out, tag, &chunk.body)?;
            }
            let last_tag = if last_idx == 0 { SST } else { CONTINUE };
            let start = begin_rec(&mut out, last_tag);
            out.extend_from_slice(&self.orig_chunks[last_idx].body);
            // Patch cstTotal and cstUnique in the SST header (always at out[4..12])
            out[4..8].copy_from_slice(&new_total.to_le_bytes());
            out[8..12].copy_from_slice(&new_unique.to_le_bytes());
            start
        };

        let mut encoded = Vec::new();
        for s in &self.appended {
            let wide = !s.is_ascii();
            let (units_count, raw_bytes): (usize, &[u8]) = if wide {
                encoded.clear();
                let mut cnt = 0usize;
                for u in s.encode_utf16() {
                    encoded.extend_from_slice(&u.to_le_bytes());
                    cnt += 1;
                }
                (cnt, encoded.as_slice())
            } else {
                (s.len(), s.as_bytes())
            };
            ensure!(units_count <= 32767, "文本超出 Excel BIFF8 32767 字符上限");

            let header_len = 3usize;
            let min_space = if header_len + raw_bytes.len() <= MAX_BIFF_BODY {
                header_len + raw_bytes.len()
            } else {
                header_len + if wide { 4 } else { 1 }
            };
            if out.len() - rec_start + min_space > MAX_BIFF_BODY {
                end_rec(&mut out, rec_start)?;
                rec_start = begin_rec(&mut out, CONTINUE);
            }

            // Record exact string start relative to SST start and its owning SST/CONTINUE header
            starts.push((out.len(), rec_start - 4));
            out.extend_from_slice(&(units_count as u16).to_le_bytes());
            out.push(u8::from(wide));

            let mut rem = raw_bytes;
            while !rem.is_empty() {
                let cap = MAX_BIFF_BODY - (out.len() - rec_start);
                let mut take = rem.len().min(cap);
                if wide {
                    take -= take % 2;
                    // Never split a UTF-16 surrogate pair across CONTINUE
                    if take >= 2
                        && take < rem.len()
                        && (0xD8..=0xDB).contains(&rem[take - 1])
                    {
                        take -= 2;
                    }
                }
                ensure!(take > 0, "SST CONTINUE 字符切分空间不足");
                out.extend_from_slice(&rem[..take]);
                rem = &rem[take..];
                if !rem.is_empty() {
                    end_rec(&mut out, rec_start)?;
                    rec_start = begin_rec(&mut out, CONTINUE);
                    // Mandatory 1-byte continuation fHighByte flag inside character array
                    out.push(u8::from(wide));
                }
            }
        }
        end_rec(&mut out, rec_start)?;
        ensure!(starts.len() == new_unique as usize, "SST 起点索引计数不一致");
        Ok((out, starts))
    }
}

struct SstChunkCursor<'a> {
    chunks: &'a [OrigChunk],
    chunk_idx: usize,
    offset: usize,
}

impl<'a> SstChunkCursor<'a> {
    fn is_at_end(&self) -> bool {
        if self.chunk_idx >= self.chunks.len() {
            return true;
        }
        self.chunk_idx == self.chunks.len() - 1
            && self.offset == self.chunks[self.chunk_idx].body.len()
    }

    fn align_next_string(&mut self) -> Result<(usize, usize)> {
        while self.chunk_idx < self.chunks.len()
            && self.offset == self.chunks[self.chunk_idx].body.len()
        {
            self.chunk_idx += 1;
            self.offset = 0;
        }
        let ch = self.chunks.get(self.chunk_idx).context("SST 字符串提前结束")?;
        Ok((ch.rec_rel + 4 + self.offset, ch.rec_rel))
    }

    fn read_raw_byte(&mut self) -> Result<u8> {
        while self.chunk_idx < self.chunks.len()
            && self.offset == self.chunks[self.chunk_idx].body.len()
        {
            self.chunk_idx += 1;
            self.offset = 0;
        }
        let ch = self.chunks.get(self.chunk_idx).context("SST 字段截断")?;
        let b = ch.body[self.offset];
        self.offset += 1;
        Ok(b)
    }

    fn read_u8(&mut self) -> Result<u8> {
        self.read_raw_byte()
    }

    fn read_u16(&mut self) -> Result<u16> {
        let a = self.read_raw_byte()?;
        let b = self.read_raw_byte()?;
        Ok(u16::from_le_bytes([a, b]))
    }

    fn read_u32(&mut self) -> Result<u32> {
        let a = self.read_raw_byte()?;
        let b = self.read_raw_byte()?;
        let c = self.read_raw_byte()?;
        let d = self.read_raw_byte()?;
        Ok(u32::from_le_bytes([a, b, c, d]))
    }

    fn read_raw_bytes(&mut self, n: usize) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            out.push(self.read_raw_byte()?);
        }
        Ok(out)
    }

    fn skip_raw(&mut self, mut n: usize) -> Result<()> {
        while n > 0 {
            while self.chunk_idx < self.chunks.len()
                && self.offset == self.chunks[self.chunk_idx].body.len()
            {
                self.chunk_idx += 1;
                self.offset = 0;
            }
            let ch = self.chunks.get(self.chunk_idx).context("SST 扩展数据截断")?;
            let avail = ch.body.len() - self.offset;
            let take = avail.min(n);
            self.offset += take;
            n -= take;
        }
        Ok(())
    }

    fn walk_chars(
        &mut self,
        mut count: usize,
        mut wide: bool,
        mut visit: impl FnMut(&[u8], bool),
    ) -> Result<()> {
        while count > 0 {
            let cur = self.chunks.get(self.chunk_idx).context("SST 字符数据截断")?;
            let rem = &cur.body[self.offset..];
            if rem.is_empty() {
                self.chunk_idx += 1;
                self.offset = 0;
                let next = self
                    .chunks
                    .get(self.chunk_idx)
                    .context("SST 续接字符数据截断")?;
                let &cont_flags = next.body.first().context("SST CONTINUE 缺少压缩标志")?;
                ensure!(cont_flags <= 1, "SST CONTINUE 压缩标志无效: 0x{cont_flags:02X}");
                wide = (cont_flags & 1) != 0;
                self.offset = 1;
                continue;
            }
            let width = if wide { 2 } else { 1 };
            let n = (rem.len() / width).min(count);
            ensure!(n > 0, "SST UTF-16 字符在记录边界被半字截断");
            let byte_len = n * width;
            visit(&rem[..byte_len], wide);
            self.offset += byte_len;
            count -= n;
        }
        Ok(())
    }

    fn read_chars(
        &mut self,
        count: usize,
        wide: bool,
        scratch: &mut Vec<u16>,
    ) -> Result<String> {
        if count == 0 {
            return Ok(String::new());
        }
        let cur = self.chunks.get(self.chunk_idx).context("SST 字符数据截断")?;
        if !wide && let Some(all) = cur.body.get(self.offset..self.offset + count) {
            self.offset += count;
            return Ok(all.iter().map(|&b| char::from(b)).collect());
        }
        scratch.clear();
        scratch.reserve(count);
        self.walk_chars(count, wide, |raw, is_wide| {
            if is_wide {
                scratch.extend(
                    raw.chunks_exact(2)
                        .map(|c| u16::from_le_bytes([c[0], c[1]])),
                );
            } else {
                scratch.extend(raw.iter().map(|&b| u16::from(b)));
            }
        })?;
        Ok(String::from_utf16(scratch)?)
    }

    fn skip_chars(&mut self, count: usize, wide: bool) -> Result<()> {
        self.walk_chars(count, wide, |_, _| {})
    }
}

/// Per-substream edit instruction passed to `WorkbookLayout::relocate`.
#[allow(dead_code)]
#[derive(Clone, Debug)]
pub(crate) enum SheetRewrite {
    /// Keep original substream bytes verbatim (still relocates `INDEX` absolute pointers).
    Unchanged,
    /// Apply fixed-length byte patches at **sheet-relative** offsets `(rel_offset, bytes)`.
    /// Does not alter substream length; still relocates `INDEX` absolute pointers.
    InPlacePatches(Vec<(usize, Vec<u8>)>),
    /// Replace the entire worksheet substream (`BOF`..`EOF`, inclusive) with M1b rewritten bytes.
    ///
    /// Contract for `Replaced`:
    /// - `ROW`, `DIMENSIONS`, cell records, and `DBCELL` records are finalized.
    /// - If the original sheet had an `INDEX` (`0x020B`) record, `bytes` must include `INDEX`
    ///   already sized to `16 + 4 * new_dbcell_count` with updated `rwMic`/`rwMac` at `[4..12]`
    ///   and original 4 bytes preserved at `[12..16]` (`[16..]` may be placeholder zeros).
    /// - `relocate` validates record envelopes, fills final absolute `DBCELL` offsets into
    ///   `INDEX[16..]`, updates `INDEX[12..16]` ONLY when original pointed to `DefColWidth`
    ///   (preserving WPS `1829` verbatim), and updates `BOUNDSHEET`.
    Replaced(Vec<u8>),
}

/// Options controlling global stream relocation.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct RelocOptions {
    /// Zero out `RECALCID` (`0x01C1`) engine version so WPS/Excel recalculates formulas & pivots.
    pub(crate) reset_recalc_id: bool,
}

fn build_extsst_body(new_sst_offset: usize, starts: &[(usize, usize)]) -> Result<Vec<u8>> {
    if starts.is_empty() {
        return Ok(8u16.to_le_bytes().to_vec());
    }
    let dsst = u16::try_from((starts.len() / 128 + 1).max(8)).context("ExtSST 步长超出 u16")?;
    let mut body = Vec::with_capacity(2 + starts.len().div_ceil(usize::from(dsst)) * 8);
    body.extend_from_slice(&dsst.to_le_bytes());
    for &(entry_rel, rec_rel) in starts.iter().step_by(usize::from(dsst)) {
        let abs = u32::try_from(
            new_sst_offset
                .checked_add(entry_rel)
                .context("ExtSST 绝对偏移溢出")?,
        )
        .context("ExtSST 绝对偏移超出 u32")?;
        let cb = u16::try_from(
            entry_rel
                .checked_sub(rec_rel)
                .context("ExtSST 相对偏移下溢")?,
        )
        .context("ExtSST 相对偏移超出 u16")?;
        body.extend_from_slice(&abs.to_le_bytes());
        body.extend_from_slice(&cb.to_le_bytes());
        body.extend_from_slice(&0u16.to_le_bytes());
    }
    ensure!(body.len() <= MAX_BIFF_BODY, "ExtSST 记录体超出 8224 字节");
    Ok(body)
}

/// Locate top-level `INDEX` `(rec_rel, body_len, rw_mic, rw_mac)`, `DefColWidth`, and all `DBCELL`
/// offsets inside a rewritten worksheet.
fn inspect_rewritten_sheet(
    bytes: &[u8],
) -> Result<(Option<(usize, usize, u32, u32)>, Option<usize>, Vec<usize>)> {
    let mut p = 0usize;
    let (_, bof_tag, bof_body) = next_record(bytes, &mut p)?;
    ensure!(
        bof_tag == BOF
            && bof_body.len() >= 4
            && word(&bytes[bof_body.clone()], 0)? == 0x0600
            && word(&bytes[bof_body], 2)? == 0x0010,
        "重写后的工作表 BOF 无效"
    );
    let mut nested = 0usize;
    let mut index_pos: Option<(usize, usize, u32, u32)> = None;
    let mut defcol_rel: Option<usize> = None;
    let mut dbcell_rels = Vec::new();
    let mut saw_eof = false;

    while p < bytes.len() {
        let (rec_start, id, body_range) = next_record(bytes, &mut p)?;
        if id == BOF {
            nested += 1;
            continue;
        }
        if id == EOF {
            if nested == 0 {
                ensure!(body_range.is_empty(), "重写后的工作表 EOF 长度无效");
                saw_eof = true;
                break;
            }
            nested -= 1;
            continue;
        }
        if nested > 0 {
            continue;
        }
        match id {
            INDEX => {
                ensure!(
                    index_pos.is_none() && body_range.len() >= 16 && body_range.len() % 4 == 0,
                    "重写后的工作表 INDEX 记录无效"
                );
                let idx_body = &bytes[body_range.clone()];
                let rw_mic = dword(idx_body, 4)?;
                let rw_mac = dword(idx_body, 8)?;
                ensure!(rw_mac >= rw_mic, "重写后的工作表 INDEX 行界无效 ({rw_mic}..{rw_mac})");
                index_pos = Some((rec_start, body_range.len(), rw_mic, rw_mac));
            }
            DEF_COL_WIDTH => {
                ensure!(defcol_rel.is_none(), "重写后的工作表含重复 DefColWidth");
                defcol_rel = Some(rec_start);
            }
            DBCELL => {
                dbcell_rels.push(rec_start);
            }
            _ => {}
        }
    }
    ensure!(
        saw_eof && p == bytes.len(),
        "重写后的工作表未在 EOF 处精确结束"
    );
    Ok((index_pos, defcol_rel, dbcell_rels))
}

impl WorkbookLayout {
    /// Relocate the entire BIFF8 `Workbook` stream with updated `SST`/`EXTSST`, optional
    /// `RECALCID` reset, and per-substream edits (in-place patches or full M1b replacements).
    ///
    /// `rewrites` must have length `self.substreams.len()`, indexed by `SheetSubstreamInfo::stream_order`.
    pub(crate) fn relocate(
        &self,
        data: &[u8],
        sst: &SstAppender,
        rewrites: &[SheetRewrite],
        opts: RelocOptions,
    ) -> Result<Vec<u8>> {
        self.ensure_relocatable()?;
        ensure!(data.len() == self.original_len, "工作簿流长度已变化");
        ensure!(
            rewrites.len() == self.substreams.len(),
            "工作表重写清单数量与工作簿子流数不符"
        );

        let mut out = Vec::with_capacity(data.len() + 4096);

        // 1. Rebuild Globals with updated SST + EXTSST (or synthesized SST + EXTSST before EOF)
        let (sst_bytes, starts) = sst.build_sst_and_starts()?;
        let emit_extsst = self.extsst_range.is_some()
            || (self.sst_range.is_none() && !sst_bytes.is_empty());

        let old_sst_block = self.sst_and_extsst_range();
        let new_sst_block_end;

        if let Some(old_block) = &old_sst_block {
            out.extend_from_slice(&data[..old_block.start]);
            let new_sst_block_start = out.len();
            out.extend_from_slice(&sst_bytes);
            if emit_extsst {
                let ext_body = build_extsst_body(new_sst_block_start, &starts)?;
                append_record(&mut out, EXTSST, &ext_body)?;
            }
            new_sst_block_end = out.len();
            out.extend_from_slice(&data[old_block.end..self.globals_end]);
        } else if !sst_bytes.is_empty() {
            // Synthesize SST + EXTSST right before Globals EOF (0x000A)
            out.extend_from_slice(&data[..self.globals_eof_pos]);
            let new_sst_block_start = out.len();
            out.extend_from_slice(&sst_bytes);
            if emit_extsst {
                let ext_body = build_extsst_body(new_sst_block_start, &starts)?;
                append_record(&mut out, EXTSST, &ext_body)?;
            }
            new_sst_block_end = out.len();
            out.extend_from_slice(&data[self.globals_eof_pos..self.globals_end]);
        } else {
            out.extend_from_slice(&data[..self.globals_end]);
            new_sst_block_end = self.globals_eof_pos;
        }

        // Helper to map an original Globals offset to its new offset inside `out`
        let map_global_offset = |old_pos: usize| -> Result<usize> {
            ensure!(old_pos < self.globals_end, "全局偏移越界");
            if let Some(old_block) = &old_sst_block {
                if old_pos < old_block.start {
                    Ok(old_pos)
                } else {
                    ensure!(old_pos >= old_block.end, "目标偏移落在被替换的 SST 区间内");
                    Ok(new_sst_block_end + (old_pos - old_block.end))
                }
            } else if !sst_bytes.is_empty() && old_pos >= self.globals_eof_pos {
                Ok(new_sst_block_end + (old_pos - self.globals_eof_pos))
            } else {
                Ok(old_pos)
            }
        };

        // Optional RECALCID reset in Globals
        if opts.reset_recalc_id {
            let recalc = self
                .recalc_field
                .as_ref()
                .context("缺少可验证的自动重算记录")?;
            let new_start = map_global_offset(recalc.start)?;
            ensure!(recalc.len() == 4, "RECALCID 长度无效");
            out[new_start..new_start + 4].copy_from_slice(&[0u8; 4]);
        }

        // 2. Emit every substream in original stream order, relocating BOUNDSHEET + INDEX
        for (info, rewrite) in self.substreams.iter().zip(rewrites) {
            let new_sheet_bof = out.len();
            let bs_field = map_global_offset(info.boundsheet_pos_field)?;
            let new_bof_u32 = u32::try_from(new_sheet_bof).context("工作表偏移超出 u32")?;
            out[bs_field..bs_field + 4].copy_from_slice(&new_bof_u32.to_le_bytes());

            match rewrite {
                SheetRewrite::Unchanged => {
                    out.extend_from_slice(&data[info.range.clone()]);
                    relocate_unchanged_index(&mut out, new_sheet_bof, info.index.as_ref())?;
                }
                SheetRewrite::InPlacePatches(patches) => {
                    let orig_len = info.range.len();
                    out.extend_from_slice(&data[info.range.clone()]);
                    for (rel_off, patch_bytes) in patches {
                        let end = rel_off
                            .checked_add(patch_bytes.len())
                            .filter(|&e| e <= orig_len)
                            .context("工作表原位补丁越界")?;
                        out[new_sheet_bof + rel_off..new_sheet_bof + end]
                            .copy_from_slice(patch_bytes);
                    }
                    relocate_unchanged_index(&mut out, new_sheet_bof, info.index.as_ref())?;
                }
                SheetRewrite::Replaced(new_bytes) => {
                    ensure!(info.dt == 0, "只能重写普通工作表子流");
                    let (index_pos, defcol_rel, dbcell_rels) = inspect_rewritten_sheet(new_bytes)?;
                    out.extend_from_slice(new_bytes);
                    match (info.index.as_ref(), index_pos) {
                        (Some(orig_idx), Some((idx_rel, idx_body_len, rw_mic, rw_mac))) => {
                            let expected_blocks = if rw_mac > rw_mic {
                                (rw_mac - rw_mic).div_ceil(32) as usize
                            } else {
                                0
                            };
                            ensure!(
                                dbcell_rels.len() == expected_blocks,
                                "重写后的工作表 DBCELL 数量 ({}) 与 INDEX 行区间 {rw_mic}..{rw_mac} 块数 ({expected_blocks}) 不匹配",
                                dbcell_rels.len()
                            );
                            let expected_body_len = 16 + dbcell_rels.len() * 4;
                            ensure!(
                                idx_body_len == expected_body_len,
                                "重写后的工作表 INDEX 长度 ({idx_body_len}) 与 DBCELL 数量 ({}) 不匹配",
                                dbcell_rels.len()
                            );
                            let idx_body_abs = new_sheet_bof + idx_rel + 4;
                            // INDEX[12..16]: shift ONLY when original pointed to DefColWidth;
                            // preserve WPS constant 1829 (0x0725) or 0 verbatim!
                            if orig_idx.ibnm_is_defcol {
                                let dc_rel = defcol_rel
                                    .context("原 INDEX 指向 DefColWidth，但重写后的工作表缺少 DefColWidth")?;
                                let dc_abs = u32::try_from(new_sheet_bof + dc_rel)
                                    .context("DefColWidth 偏移超出 u32")?;
                                out[idx_body_abs + 12..idx_body_abs + 16]
                                    .copy_from_slice(&dc_abs.to_le_bytes());
                            } else {
                                out[idx_body_abs + 12..idx_body_abs + 16]
                                    .copy_from_slice(&orig_idx.ibnm_raw.to_le_bytes());
                            }
                            for (k, &db_rel) in dbcell_rels.iter().enumerate() {
                                let db_abs = u32::try_from(new_sheet_bof + db_rel)
                                    .context("DBCELL 偏移超出 u32")?;
                                let slot = idx_body_abs + 16 + k * 4;
                                out[slot..slot + 4].copy_from_slice(&db_abs.to_le_bytes());
                            }
                        }
                        (None, None) => {}
                        (Some(_), None) => bail!("重写后的工作表丢失了原有 INDEX 记录"),
                        (None, Some(_)) => bail!("原工作表无 INDEX，但重写结果新增了未登记的 INDEX"),
                    }
                }
            }
        }

        // 3. Preserve CFB regular-sector (>= 4096 bytes) alignment so Workbook never moves into mini-stream
        if out.len() < MIN_WORKBOOK_STREAM_LEN {
            out.resize(MIN_WORKBOOK_STREAM_LEN, 0);
        }

        // Self-check: re-parse the relocated stream to prove all BOUNDSHEET/INDEX/EXTSST pointers are valid!
        let verify = Self::parse(&out).context("重定位后的工作簿流结构自检失败")?;
        verify
            .ensure_relocatable()
            .context("重定位后的工作簿流指针自检失败")?;

        Ok(out)
    }
}

fn relocate_unchanged_index(
    out: &mut [u8],
    new_sheet_bof: usize,
    index: Option<&SheetIndexInfo>,
) -> Result<()> {
    let Some(idx) = index else {
        return Ok(());
    };
    let idx_body_abs = new_sheet_bof + idx.record_rel + 4;
    if idx.ibnm_is_defcol {
        let dc_rel = idx.defcol_rel.context("INDEX 缺少 DefColWidth 相对位置")?;
        let dc_abs = u32::try_from(new_sheet_bof + dc_rel).context("DefColWidth 偏移超出 u32")?;
        out[idx_body_abs + 12..idx_body_abs + 16].copy_from_slice(&dc_abs.to_le_bytes());
    } else {
        // Explicitly preserve WPS constant 1829 (0x0725) or 0 verbatim
        out[idx_body_abs + 12..idx_body_abs + 16].copy_from_slice(&idx.ibnm_raw.to_le_bytes());
    }
    for (k, &db_rel) in idx.dbcell_rels.iter().enumerate() {
        let db_abs = u32::try_from(new_sheet_bof + db_rel).context("DBCELL 偏移超出 u32")?;
        let slot = idx_body_abs + 16 + k * 4;
        out[slot..slot + 4].copy_from_slice(&db_abs.to_le_bytes());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn read_workbook_stream(fixture_rel: &str) -> Vec<u8> {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(fixture_rel);
        let mut cf = cfb::open(&path).unwrap_or_else(|e| panic!("open {fixture_rel}: {e}"));
        let part = if cf.is_stream("/Workbook") {
            "/Workbook"
        } else {
            "/Book"
        };
        let mut buf = Vec::new();
        cf.open_stream(part).unwrap().read_to_end(&mut buf).unwrap();
        let layout = WorkbookLayout::parse(&buf)
            .unwrap_or_else(|e| panic!("parse {fixture_rel}: {e:#}"));
        check_relocatable_cfb(
            &mut cf,
            Some(layout.xf_locked.len()),
            Some(layout.substreams.len()),
        )
        .unwrap_or_else(|e| panic!("relocatable CFB check failed for {fixture_rel}: {e:#}"));
        buf
    }

    #[test]
    fn all_four_baseline_fixtures_parse_and_validate_relocatable() {
        for (rel, expect_wps_ibnm) in [
            ("tests/fixtures/xls-m0/wps_invoice_ledger.xls", true),
            ("tests/fixtures/xls-m0/wps_recon_attendance.xls", true),
            ("tests/fixtures/qa01/formats/features.xls", false),
            ("tests/fixtures/real_excel.xls", false),
        ] {
            let stream = read_workbook_stream(rel);
            let layout = WorkbookLayout::parse(&stream)
                .unwrap_or_else(|e| panic!("parse {rel}: {e:#}"));
            layout
                .ensure_relocatable()
                .unwrap_or_else(|e| panic!("ensure_relocatable {rel}: {e:#}"));
            let sst = SstAppender::from_stream(&stream, &layout)
                .unwrap_or_else(|e| panic!("SstAppender::from_stream {rel}: {e:#}"));
            assert!(sst.orig_unique() > 0, "{rel} should have SST entries");
            if expect_wps_ibnm {
                assert!(
                    layout.substreams.iter().all(|s| s
                        .index
                        .as_ref()
                        .is_some_and(|i| !i.ibnm_is_defcol && i.ibnm_raw == WPS_INDEX_IBNM_CONST)),
                    "{rel} expected WPS ibnm=1829 in INDEX[12..16]"
                );
            } else {
                assert!(
                    layout.substreams.iter().any(|s| s
                        .index
                        .as_ref()
                        .is_some_and(|i| i.ibnm_is_defcol)),
                    "{rel} expected Excel DefColWidth pointer in INDEX[12..16]"
                );
            }
        }
    }

    #[test]
    fn sst_append_across_continue_and_two_consecutive_relocations() {
        for rel in [
            "tests/fixtures/xls-m0/wps_invoice_ledger.xls",
            "tests/fixtures/xls-m0/wps_recon_attendance.xls",
            "tests/fixtures/qa01/formats/features.xls",
            "tests/fixtures/real_excel.xls",
        ] {
            let stream0 = read_workbook_stream(rel);
            let layout0 = WorkbookLayout::parse(&stream0).unwrap();
            let mut sst0 = SstAppender::from_stream(&stream0, &layout0).unwrap();
            let orig_unique = sst0.orig_unique();

            // Round 1: append ASCII + Chinese + >8224B multi-CONTINUE string
            let long_str = "跨CONTINUE超长中文测试-2026-".repeat(250);
            let idx_a = sst0.intern("ASCII-Only-Remark-1").unwrap();
            let idx_b = sst0.intern("紧急专票已核验-需财务总监复核并附合同扫描件2026-Q4").unwrap();
            let idx_c = sst0.intern(&long_str).unwrap();
            assert_eq!(idx_a, orig_unique);
            assert_eq!(idx_b, orig_unique + 1);
            assert_eq!(idx_c, orig_unique + 2);
            // Re-interning returns exact same index
            assert_eq!(sst0.intern(&long_str).unwrap(), idx_c);

            let rewrites = vec![SheetRewrite::Unchanged; layout0.substreams.len()];
            let stream1 = layout0
                .relocate(&stream0, &sst0, &rewrites, RelocOptions::default())
                .unwrap_or_else(|e| panic!("round 1 relocate {rel}: {e:#}"));

            // Verify SST parses back completely with xls_read::parse_sst_full
            let layout1 = WorkbookLayout::parse(&stream1).unwrap();
            layout1.ensure_relocatable().unwrap();
            let sst1_rec = layout1.sst_range.as_ref().unwrap();
            let first_len = usize::from(word(&stream1, sst1_rec.start + 2).unwrap());
            let (parsed1, _) = crate::xls_read::parse_sst_full(&stream1, sst1_rec.start + 4, first_len);
            assert!(!parsed1.incomplete, "{rel} round 1 SST incomplete");
            assert_eq!(parsed1.texts.len(), (orig_unique + 3) as usize);
            assert_eq!(parsed1.texts[idx_a as usize].as_ref(), "ASCII-Only-Remark-1");
            assert_eq!(
                parsed1.texts[idx_b as usize].as_ref(),
                "紧急专票已核验-需财务总监复核并附合同扫描件2026-Q4"
            );
            assert_eq!(parsed1.texts[idx_c as usize].as_ref(), long_str);

            // Round 2: relocate the already-relocated stream!
            let mut sst1 = SstAppender::from_stream(&stream1, &layout1).unwrap();
            assert_eq!(sst1.orig_unique(), orig_unique + 3);
            let idx_d = sst1.intern("第二次连续保存新增备注").unwrap();
            assert_eq!(idx_d, orig_unique + 3);
            let rewrites2 = vec![SheetRewrite::Unchanged; layout1.substreams.len()];
            let stream2 = layout1
                .relocate(&stream1, &sst1, &rewrites2, RelocOptions::default())
                .unwrap_or_else(|e| panic!("round 2 relocate {rel}: {e:#}"));

            let layout2 = WorkbookLayout::parse(&stream2).unwrap();
            layout2.ensure_relocatable().unwrap();
            let sst2_rec = layout2.sst_range.as_ref().unwrap();
            let first_len2 = usize::from(word(&stream2, sst2_rec.start + 2).unwrap());
            let (parsed2, _) = crate::xls_read::parse_sst_full(&stream2, sst2_rec.start + 4, first_len2);
            assert!(!parsed2.incomplete, "{rel} round 2 SST incomplete");
            assert_eq!(parsed2.texts.len(), (orig_unique + 4) as usize);
            assert_eq!(parsed2.texts[idx_d as usize].as_ref(), "第二次连续保存新增备注");
            // All original entries 0..orig_unique preserved verbatim!
            let orig_sst_rec = layout0.sst_range.as_ref().unwrap();
            let orig_first_len = usize::from(word(&stream0, orig_sst_rec.start + 2).unwrap());
            let (parsed0, _) = crate::xls_read::parse_sst_full(&stream0, orig_sst_rec.start + 4, orig_first_len);
            assert_eq!(&parsed2.texts[..orig_unique as usize], &parsed0.texts[..orig_unique as usize]);
        }
    }

    #[test]
    fn synthesize_sst_when_original_workbook_has_no_sst() {
        // Minimal valid BIFF8 stream with 1 worksheet and NO SST record
        let mut orig = Vec::new();
        append_record(&mut orig, BOF, &[0x00, 0x06, 0x05, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]).unwrap();
        let bs_pos_field = orig.len() + 4;
        append_record(&mut orig, BOUNDSHEET, &[0, 0, 0, 0, 0, 0, 1, 0, b'S']).unwrap();
        append_record(&mut orig, EOF, &[]).unwrap();
        let sheet_start = orig.len() as u32;
        orig[bs_pos_field..bs_pos_field + 4].copy_from_slice(&sheet_start.to_le_bytes());
        append_record(&mut orig, BOF, &[0x00, 0x06, 0x10, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]).unwrap();
        append_record(&mut orig, EOF, &[]).unwrap();

        let layout = WorkbookLayout::parse(&orig).unwrap();
        layout.ensure_relocatable().unwrap();
        assert!(layout.sst_range.is_none());

        let mut sst = SstAppender::from_stream(&orig, &layout).unwrap();
        let idx = sst.intern("全新合成SST").unwrap();
        assert_eq!(idx, 0);
        sst.adjust_total_refs(1);

        let out = layout
            .relocate(&orig, &sst, &[SheetRewrite::Unchanged], RelocOptions::default())
            .unwrap();
        assert!(out.len() >= MIN_WORKBOOK_STREAM_LEN);
        let layout2 = WorkbookLayout::parse(&out).unwrap();
        layout2.ensure_relocatable().unwrap();
        assert!(layout2.sst_range.is_some());
        assert!(layout2.extsst_range.is_some());
        let sst_r = layout2.sst_range.unwrap();
        let fl = usize::from(word(&out, sst_r.start + 2).unwrap());
        let (parsed, _) = crate::xls_read::parse_sst_full(&out, sst_r.start + 4, fl);
        assert!(!parsed.incomplete);
        assert_eq!(parsed.texts.len(), 1);
        assert_eq!(parsed.texts[0].as_ref(), "全新合成SST");
    }

    #[test]
    fn rejects_nonzero_fodelay_and_unknown_vendor_cfb_stream() {
        // Fake MSODRAWINGGROUP with non-zero foDelay=1234 in OfficeArtFBSE
        let mut fbse_body = vec![0u8; 36];
        fbse_body[28..32].copy_from_slice(&1234u32.to_le_bytes());
        let mut fbse = Vec::new();
        fbse.extend_from_slice(&0x0002u16.to_le_bytes());
        fbse.extend_from_slice(&0xF007u16.to_le_bytes());
        fbse.extend_from_slice(&(fbse_body.len() as u32).to_le_bytes());
        fbse.extend_from_slice(&fbse_body);

        let mut bstore = Vec::new();
        bstore.extend_from_slice(&0x001Fu16.to_le_bytes());
        bstore.extend_from_slice(&0xF001u16.to_le_bytes());
        bstore.extend_from_slice(&(fbse.len() as u32).to_le_bytes());
        bstore.extend_from_slice(&fbse);

        let mut dgg = Vec::new();
        dgg.extend_from_slice(&0x000Fu16.to_le_bytes());
        dgg.extend_from_slice(&0xF000u16.to_le_bytes());
        dgg.extend_from_slice(&(bstore.len() as u32).to_le_bytes());
        dgg.extend_from_slice(&bstore);

        assert!(validate_msodrawinggroup(&dgg).is_err());

        // Zero foDelay + matching inline BLIP length passes!
        dgg[8 + 8 + 8 + 28..8 + 8 + 8 + 32].copy_from_slice(&0u32.to_le_bytes());
        assert!(validate_msodrawinggroup(&dgg).is_ok());

        // Mismatched inline BLIP size (e.g. external/truncated payload) fails!
        dgg[8 + 8 + 8 + 20..8 + 8 + 8 + 24].copy_from_slice(&100u32.to_le_bytes());
        assert!(validate_msodrawinggroup(&dgg).is_err());

        // CFB allowlist checks
        assert!(is_relocatable_cfb_path(Path::new("/Workbook")));
        assert!(is_relocatable_cfb_path(Path::new("/ETExtData")));
        assert!(is_relocatable_cfb_path(Path::new("/_SX_DB_CUR/0001")));
        assert!(is_relocatable_cfb_path(Path::new("/MsoDataStore/Item1")));
        assert!(is_relocatable_cfb_path(Path::new("/_VBA_PROJECT_CUR/VBA/dir")));
        assert!(!is_relocatable_cfb_path(Path::new("/VendorObjects/attachment")));
        assert!(!is_relocatable_cfb_path(Path::new("/_signatures")));
    }
}
