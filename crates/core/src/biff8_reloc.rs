//! BIFF8 SST/CONTINUE/EXTSST builder (with safe orphan scrubbing and slot reclamation)
//! and cross-sheet pointer relocator.
//!
//! Safety invariants:
//! - Live SST entries `0..orig_unique` keep their exact original indices (including rich-text
//!   runs, `ExtRst` phonetics, and UTF-16 code units) so shared strings, charts, or unknown SST
//!   consumers are never shifted or corrupted.
//! - Only strictly plain SST entries (`c_run == 0 && cb_ext == 0`, never `ExtRst`) are eligible
//!   for `plain_map` reuse.
//! - When top-level `LABELSST` refcounts across all substreams account for `SST.cstTotal`
//!   completely, newly orphaned entries (`orig_ref > 0 && post_ref == 0`) are scrubbed to 3-byte
//!   empty plain strings `[0, 0, 0]` (or trimmed when at the tail with no appended strings), and
//!   previously scrubbed 0-ref empty slots are reclaimed by `intern()` to prevent unbounded growth.
//! - New strings are written with valid `<= 8224`-byte `SST`/`CONTINUE` framing (emitting the
//!   mandatory 1-byte `fHighByte` flag only when a `CONTINUE` splits a string's character array,
//!   never before a fresh string header or inside `FormatRun`/`ExtRst`).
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

use anyhow::{Context, Result, anyhow, bail, ensure};
use crate::sort_filter::{FxHashMap, FxHasher};
use std::collections::{HashMap, HashSet};
use std::hash::Hasher;
use std::ops::Range;

pub(crate) const BOF: u16 = 0x0809;
pub(crate) const EOF: u16 = 0x000A;
pub(crate) const EXTERNSHEET: u16 = 0x0017;
pub(crate) const NAME_REC: u16 = 0x0018;
pub(crate) const EXTERNNAME: u16 = 0x0023;
pub(crate) const FONT: u16 = 0x0031;
pub(crate) const CONTINUE: u16 = 0x003C;
pub(crate) const XCT: u16 = 0x0059;
pub(crate) const CRN: u16 = 0x005A;
pub(crate) const BOUNDSHEET: u16 = 0x0085;
pub(crate) const COUNTRY: u16 = 0x008C;
pub(crate) const PALETTE: u16 = 0x0092;
pub(crate) const SST: u16 = 0x00FC;
pub(crate) const LABELSST: u16 = 0x00FD;
pub(crate) const EXTSST: u16 = 0x00FF;
pub(crate) const SUPBOOK: u16 = 0x01AE;
pub(crate) const RECALCID: u16 = 0x01C1;
pub(crate) const XF: u16 = 0x00E0;
pub(crate) const FORMAT: u16 = 0x041E;
pub(crate) const INDEX: u16 = 0x020B;
pub(crate) const DEF_COL_WIDTH: u16 = 0x0055;
pub(crate) const DBCELL: u16 = 0x00D7;
pub(crate) const MSODRAWINGGROUP: u16 = 0x00EB;
pub(crate) const XFCRC: u16 = 0x087C;
pub(crate) const XFEXT: u16 = 0x087D;
pub(crate) const MAX_BIFF_BODY: usize = 8224;
pub(crate) const MAX_BIFF8_XFS: usize = 4050;
pub(crate) const MAX_BIFF8_FONT_INDEX: usize = 1022;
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

// Single source of truth for CFB relocatability & WPS `/ETExtData` / `/Revision Log` validation.
pub(crate) use crate::biff8_cfb::check_relocatable_cfb;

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
    /// Globals has a `RECALCID` this module cannot reset. Without any such record nothing needs
    /// resetting: Excel recalculates the workbook whenever it opens it.
    pub(crate) recalc_malformed: bool,
    /// Per-XF `fLocked` bit (`body[4] & 1 != 0`) from Globals `XF` (`0x00E0`) records.
    pub(crate) xf_locked: Vec<bool>,
    /// Physical count of `FONT` (`0x0031`) records in Globals.
    pub(crate) font_count_phys: usize,
    /// Byte offset of the first `FORMAT` (`0x041E`) record, if present.
    pub(crate) first_format_start: Option<usize>,
    /// Byte offset of the first `XF` (`0x00E0`) record, if present.
    pub(crate) first_xf_start: Option<usize>,
    /// Byte offset immediately after the last `FONT` (`0x0031`) record.
    pub(crate) last_font_end: Option<usize>,
    /// Byte offset immediately after the last `FORMAT` (`0x041E`) record.
    pub(crate) last_format_end: Option<usize>,
    /// Byte offset immediately after the last `XF` (`0x00E0`) record.
    pub(crate) last_xf_end: Option<usize>,
    /// Byte offset of the `XFCRC` (`0x087C`) record header, if present and well-formed.
    pub(crate) xfcrc_pos: Option<usize>,
    /// True if Globals contained any `XFCRC` (`0x087C`) record (even if malformed).
    pub(crate) has_any_xfcrc: bool,
    /// Byte offset immediately after the last `XFExt` (`0x087D`) following `XFCRC`, if any.
    pub(crate) last_xfext_end: Option<usize>,
    /// Byte offset immediately after the last `BOUNDSHEET` (`0x0085`) record.
    pub(crate) last_boundsheet_end: Option<usize>,
    /// Byte offset immediately after `COUNTRY` (`0x008C`), if present.
    pub(crate) country_end: Option<usize>,
    /// Byte offset immediately after the last `SUPBOOK` (+ trailing `EXTERNNAME`/`XCT`/`CRN`) group.
    pub(crate) last_supbook_group_end: Option<usize>,
    /// Byte range covering `EXTERNSHEET` (`0x0017`) + any trailing `CONTINUE` (`0x003C`) records.
    pub(crate) externsheet_range: Option<Range<usize>>,
    /// Byte offset of the first `NAME` (`0x0018`) record, if present.
    pub(crate) first_name_start: Option<usize>,
    /// Byte offset immediately after the last `NAME` (`0x0018`) + trailing `CONTINUE`s.
    pub(crate) last_name_end: Option<usize>,
    /// Byte spans of every `NAME` (`0x0018`) record (including trailing `CONTINUE`s) in Globals order.
    pub(crate) name_records: Vec<Range<usize>>,
    /// All `BOUNDSHEET` names in original file order (the index space of `EXTERNSHEET` and `NAME.itab`).
    pub(crate) bof_sheet_names: Vec<String>,
    /// Worksheet (`dt == 0`) name -> 0-based `BOUNDSHEET` index.
    pub(crate) ws_bof_idx_by_name: HashMap<String, usize>,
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
        let mut recalc_malformed = false;
        let mut xf_locked = Vec::new();
        let mut font_count_phys = 0usize;
        let mut first_format_start: Option<usize> = None;
        let mut first_xf_start: Option<usize> = None;
        let mut last_font_end: Option<usize> = None;
        let mut last_format_end: Option<usize> = None;
        let mut last_xf_end: Option<usize> = None;
        let mut xfcrc_pos: Option<usize> = None;
        let mut has_any_xfcrc = false;
        let mut last_xfext_end: Option<usize> = None;
        let mut last_boundsheet_end: Option<usize> = None;
        let mut country_end: Option<usize> = None;
        let mut last_supbook_group_end: Option<usize> = None;
        let mut in_supbook_group = false;
        let mut externsheet_range: Option<Range<usize>> = None;
        let mut first_name_start: Option<usize> = None;
        let mut last_name_end: Option<usize> = None;
        let mut name_records: Vec<Range<usize>> = Vec::new();
        let mut bof_sheet_names: Vec<String> = Vec::new();
        let mut ws_bof_idx_by_name: HashMap<String, usize> = HashMap::new();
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
            if in_supbook_group && !matches!(id, SUPBOOK | EXTERNNAME | XCT | CRN | CONTINUE) {
                in_supbook_group = false;
            }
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
                0x005B if b.len() < 6 => {
                    bail!("FILESHARING 记录截断")
                }
                FONT => {
                    font_count_phys += 1;
                    last_font_end = Some(p);
                }
                FORMAT => {
                    first_format_start.get_or_insert(rec_start);
                    last_format_end = Some(p);
                }
                XF => {
                    first_xf_start.get_or_insert(rec_start);
                    let locked = b.len() >= 6 && (word(b, 4)? & 1) != 0;
                    xf_locked.push(locked);
                    last_xf_end = Some(p);
                }
                XFCRC => {
                    has_any_xfcrc = true;
                    if b.len() == 20 && word(b, 0)? == XFCRC && xfcrc_pos.is_none() {
                        xfcrc_pos = Some(rec_start);
                    }
                }
                XFEXT => {
                    if xfcrc_pos.is_some() {
                        last_xfext_end = Some(p);
                    }
                }
                COUNTRY => {
                    country_end = Some(p);
                }
                SUPBOOK => {
                    let mut tail = p;
                    while tail + 4 <= data.len() && word(data, tail)? == CONTINUE {
                        let (_, _, _) = next_record(data, &mut tail)?;
                    }
                    p = tail;
                    in_supbook_group = true;
                    last_supbook_group_end = Some(p);
                }
                EXTERNNAME | XCT | CRN if in_supbook_group => {
                    let mut tail = p;
                    while tail + 4 <= data.len() && word(data, tail)? == CONTINUE {
                        let (_, _, _) = next_record(data, &mut tail)?;
                    }
                    p = tail;
                    last_supbook_group_end = Some(p);
                }
                EXTERNSHEET => {
                    let mut tail = p;
                    while tail + 4 <= data.len() && word(data, tail)? == CONTINUE {
                        let (_, _, _) = next_record(data, &mut tail)?;
                    }
                    if externsheet_range.is_some() {
                        record_issue("全局子流含重复 EXTERNSHEET 记录".into());
                    } else {
                        externsheet_range = Some(rec_start..tail);
                    }
                    p = tail;
                }
                NAME_REC => {
                    let mut tail = p;
                    while tail + 4 <= data.len() && word(data, tail)? == CONTINUE {
                        let (_, _, _) = next_record(data, &mut tail)?;
                    }
                    first_name_start.get_or_insert(rec_start);
                    last_name_end = Some(tail);
                    name_records.push(rec_start..tail);
                    p = tail;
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
                    let bof_idx = bof_sheet_names.len();
                    bof_sheet_names.push(name.clone());
                    if dt == 0 {
                        ensure!(seen_ws_names.insert(name.clone()), "表名重复");
                        ws_bof_idx_by_name.insert(name.clone(), bof_idx);
                    }
                    raw_sheets.push((offset, body_range.start, dt, name));
                    last_boundsheet_end = Some(p);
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
                    } else if b.len() < 2 || (b.len() - 2) % 8 != 0 {
                        record_issue("ExtSST 记录长度无效".into());
                    } else {
                        // WPS-saved `.xls` files can carry stale `abs` offsets inside advisory
                        // `ExtSST` buckets; `relocate_with_globals` rebuilds `ExtSST` from scratch
                        // and strictly validates the emitted buckets via `validate_extsst`.
                        extsst_range = Some(rec_start..p);
                    }
                }
                RECALCID if b.len() == 8 && word(b, 0)? == RECALCID => {
                    recalc_malformed |= recalc_field.is_some();
                    recalc_field = Some(body_range.start + 4..body_range.end);
                }
                RECALCID => recalc_malformed = true,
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
            recalc_malformed,
            xf_locked,
            font_count_phys,
            first_format_start,
            first_xf_start,
            last_font_end,
            last_format_end,
            last_xf_end,
            xfcrc_pos,
            has_any_xfcrc,
            last_xfext_end,
            last_boundsheet_end,
            country_end,
            last_supbook_group_end,
            externsheet_range,
            first_name_start,
            last_name_end,
            name_records,
            bof_sheet_names,
            ws_bof_idx_by_name,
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

    /// True when the file already carries `ExtSST` bucket pointers that miss their strings (WPS
    /// leaves such files behind). Rebuilding the `SST` block repairs them.
    pub(crate) fn has_stale_extsst(&self, data: &[u8]) -> bool {
        match (&self.sst_range, &self.extsst_range) {
            (Some(sst), Some(ext)) => {
                validate_extsst(data, sst, &data[ext.start + 4..ext.end]).is_err()
            }
            _ => false,
        }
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

/// Scan top-level `LABELSST (0x00FD)` records in a substream (`BOF`..`EOF`, skipping nested
/// substreams) and increment `counts[isst]`. Returns `(total_labelsst, all_valid)` where
/// `all_valid` is false if any `LABELSST` has an invalid body length or out-of-range index.
fn count_labelsst_in_substream(bytes: &[u8], counts: &mut [u32]) -> Result<(usize, bool)> {
    let mut p = 0usize;
    let (_, bof_tag, _) = next_record(bytes, &mut p)?;
    ensure!(bof_tag == BOF, "子流缺少 BOF 头");
    let mut nested = 0usize;
    let mut total = 0usize;
    let mut all_valid = true;
    while p < bytes.len() {
        let (_, id, body_range) = next_record(bytes, &mut p)?;
        if id == BOF {
            nested += 1;
            continue;
        }
        if id == EOF {
            if nested == 0 {
                break;
            }
            nested -= 1;
            continue;
        }
        if nested > 0 {
            continue;
        }
        if id == LABELSST {
            if body_range.len() != 10 {
                all_valid = false;
            } else {
                let isst = dword(bytes, body_range.start + 6)? as usize;
                if let Some(slot) = counts.get_mut(isst) {
                    *slot = slot.saturating_add(1);
                    total += 1;
                } else {
                    all_valid = false;
                }
            }
        }
    }
    Ok((total, all_valid))
}

/// Accumulate per-slot `LABELSST (0x00FD)` reference count deltas for indices `< orig_unique`.
fn accumulate_labelsst_in_substream(
    bytes: &[u8],
    orig_unique: u32,
    delta_step: i64,
    deltas: &mut HashMap<u32, i64>,
) -> Result<()> {
    let mut p = 0usize;
    let (_, bof_tag, _) = next_record(bytes, &mut p)?;
    ensure!(bof_tag == BOF, "子流缺少 BOF 头");
    let mut nested = 0usize;
    while p < bytes.len() {
        let (_, id, body_range) = next_record(bytes, &mut p)?;
        if id == BOF {
            nested += 1;
            continue;
        }
        if id == EOF {
            if nested == 0 {
                break;
            }
            nested -= 1;
            continue;
        }
        if nested > 0 {
            continue;
        }
        if id == LABELSST && body_range.len() == 10 {
            let isst = dword(bytes, body_range.start + 6)?;
            if isst < orig_unique {
                *deltas.entry(isst).or_insert(0) += delta_step;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    static SST_APPENDER_CONSTRUCTIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static SST_ACCOUNTING_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_sst_appender_counters_for_test() {
    SST_APPENDER_CONSTRUCTIONS.with(|c| c.set(0));
    SST_ACCOUNTING_SCANS.with(|c| c.set(0));
}

#[cfg(test)]
pub(crate) fn sst_appender_counters_for_test() -> (usize, usize) {
    (
        SST_APPENDER_CONSTRUCTIONS.with(|c| c.get()),
        SST_ACCOUNTING_SCANS.with(|c| c.get()),
    )
}

#[derive(Clone, Debug)]
struct OrigChunk {
    /// Offset of this `SST` or `CONTINUE` record header relative to `sst_range.start`.
    rec_rel: usize,
    /// Verbatim body bytes of this `SST` or `CONTINUE` record.
    body: Vec<u8>,
}

/// Lazily computed `LABELSST` reference accounting across all workbook substreams.
#[derive(Clone, Debug)]
struct SstRefAccounting {
    /// Known pre-edit LABELSST references. Even an incomplete inventory can tell us
    /// when an edit would remove the last visible reference to an entry.
    orig_refs: Vec<u32>,
    /// True iff top-level `LABELSST` counts across all substreams equal `orig_total` and every
    /// `isst < orig_unique`.
    accounting_complete: bool,
    /// Original indices that are already empty plain strings (`cch == 0`, `c_run == 0`,
    /// `cb_ext == 0`) with `orig_refs[idx] == 0` under complete accounting, in ascending order.
    orig_free_list: Vec<u32>,
    /// Snapshot of initial `orig_free_list` for trimming unreclaimed empty tail slots.
    orig_free_slots: HashSet<u32>,
    /// First empty plain entry that is NOT a 0-ref free slot (i.e. a live `""` string).
    live_empty_plain: Option<u32>,
}

/// BIFF8 Shared String Table builder with orphan scrubbing and slot reclamation.
///
/// Preserves live original SST entries `0..orig_unique` at their exact original indices,
/// scrubs newly orphaned slots (`orig_ref > 0 && post_ref == 0`) when complete `cstTotal`
/// accounting holds, and reclaims previously scrubbed empty 0-ref slots before appending.
#[derive(Clone, Debug)]
pub(crate) struct SstAppender<'a> {
    stream: &'a [u8],
    substreams: &'a [SheetSubstreamInfo],
    orig_total: u32,
    orig_unique: u32,
    orig_chunks: Vec<OrigChunk>,
    /// `(entry_rel_to_sst, owning_record_rel_to_sst)` for every original entry `0..orig_unique`.
    orig_starts: Vec<(usize, usize)>,
    /// Strictly plain (`c_run == 0 && cb_ext == 0`) live text -> SST index (covers original
    /// non-empty, reclaimed, and appended entries; never includes `ExtRst` or free scrubbed slots).
    plain_map: HashMap<String, u32>,
    /// Ascending indices of empty plain entries (`cch == 0`, `c_run == 0`, `cb_ext == 0`) in the
    /// original SST; classified lazily into free slots vs live `""` when accounting runs.
    empty_plain_indices: Vec<u32>,
    /// Newly appended plain strings (assigned indices `orig_unique..`).
    appended: Vec<String>,
    /// Net change to `cstTotal` across all edits.
    ref_delta: i64,
    /// Deferred `count_labelsst_in_substream` accounting, initialized only when slot reclamation,
    /// empty-string lookup, tail-slot trimming, or orphan detection actually needs it.
    accounting: std::cell::OnceCell<SstRefAccounting>,
    /// Cursor into `accounting.orig_free_list` for slot reclamation in `intern()`.
    free_slot_cursor: usize,
    /// Free slots reclaimed by `intern()` during this save (`orig_idx -> new plain string`).
    reclaimed: HashMap<u32, String>,
}

#[allow(dead_code)]
impl<'a> SstAppender<'a> {
    /// Parse existing `SST` + `CONTINUE` records from `data` according to `layout`.
    /// If the workbook has no `SST` record, creates an empty appender (`orig_unique = 0`).
    /// Defers `count_labelsst_in_substream` scans until slot reclamation or orphan checks need them.
    pub(crate) fn from_stream(data: &'a [u8], layout: &'a WorkbookLayout) -> Result<Self> {
        #[cfg(test)]
        SST_APPENDER_CONSTRUCTIONS.with(|c| c.set(c.get() + 1));

        let Some(sst_range) = layout.sst_range.clone() else {
            let accounting = std::cell::OnceCell::new();
            let _ = accounting.set(SstRefAccounting {
                orig_refs: Vec::new(),
                accounting_complete: true,
                orig_free_list: Vec::new(),
                orig_free_slots: HashSet::new(),
                live_empty_plain: None,
            });
            return Ok(Self {
                stream: data,
                substreams: &layout.substreams,
                orig_total: 0,
                orig_unique: 0,
                orig_chunks: Vec::new(),
                orig_starts: Vec::new(),
                plain_map: HashMap::new(),
                empty_plain_indices: Vec::new(),
                appended: Vec::new(),
                ref_delta: 0,
                accounting,
                free_slot_cursor: 0,
                reclaimed: HashMap::new(),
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
        let mut empty_plain_indices = Vec::new();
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

            // Only strictly plain entries (`c_run == 0 && cb_ext == 0`) belong in `plain_map`.
            // Entries carrying `ExtRst` (including Excel's 16-byte blank phonetic header) decode
            // with `BiffText { phonetics: Some(..) }` in `xls_read`, so reusing them for newly
            // entered plain text (`biff_text == None`) breaks `CellText::same_stored_value`.
            if c_run == 0 && cb_ext == 0 {
                let text = cursor.read_chars(cch, wide, &mut u16_scratch)?;
                if cch == 0 {
                    empty_plain_indices.push(index);
                } else {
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
            stream: data,
            substreams: &layout.substreams,
            orig_total,
            orig_unique,
            orig_chunks: chunks,
            orig_starts,
            plain_map,
            empty_plain_indices,
            appended: Vec::new(),
            ref_delta: 0,
            accounting: std::cell::OnceCell::new(),
            free_slot_cursor: 0,
            reclaimed: HashMap::new(),
        })
    }

    fn ensure_accounting(&self) -> Result<&SstRefAccounting> {
        if let Some(acc) = self.accounting.get() {
            return Ok(acc);
        }
        #[cfg(test)]
        SST_ACCOUNTING_SCANS.with(|c| c.set(c.get() + 1));

        let mut orig_refs = vec![0u32; self.orig_unique as usize];
        let mut ref_sum = 0usize;
        let mut all_valid = true;
        for sub in self.substreams {
            let (cnt, valid) =
                count_labelsst_in_substream(&self.stream[sub.range.clone()], &mut orig_refs)?;
            ref_sum += cnt;
            all_valid &= valid;
        }
        let accounting_complete = all_valid && ref_sum == self.orig_total as usize;

        let mut orig_free_list = Vec::new();
        let mut orig_free_slots = HashSet::new();
        let mut live_empty_plain = None;
        for &idx in &self.empty_plain_indices {
            if accounting_complete && orig_refs[idx as usize] == 0 {
                orig_free_list.push(idx);
                orig_free_slots.insert(idx);
            } else if live_empty_plain.is_none() {
                live_empty_plain = Some(idx);
            }
        }
        let _ = self.accounting.set(SstRefAccounting {
            orig_refs,
            accounting_complete,
            orig_free_list,
            orig_free_slots,
            live_empty_plain,
        });
        Ok(self.accounting.get().expect("accounting initialized"))
    }

    pub(crate) fn orig_unique(&self) -> u32 {
        self.orig_unique
    }

    pub(crate) fn unique_count(&self) -> u32 {
        self.orig_unique + self.appended.len() as u32
    }

    pub(crate) fn has_complete_accounting(&self) -> bool {
        self.ensure_accounting()
            .is_ok_and(|acc| acc.accounting_complete)
    }

    /// True if any new string was appended, a free slot was reclaimed, or `cstTotal` changed.
    pub(crate) fn is_dirty(&self) -> bool {
        !self.appended.is_empty() || !self.reclaimed.is_empty() || self.ref_delta != 0
    }

    /// True if any pre-existing SST slot index `< orig_unique` was reclaimed in place.
    pub(crate) fn has_reclaimed(&self) -> bool {
        !self.reclaimed.is_empty()
    }

    /// Look up an existing plain string's SST index without appending.
    pub(crate) fn find_plain(&self, text: &str) -> Option<u32> {
        if let Some(&idx) = self.plain_map.get(text) {
            return Some(idx);
        }
        if text.is_empty() && !self.empty_plain_indices.is_empty() {
            return self.ensure_accounting().ok().and_then(|acc| acc.live_empty_plain);
        }
        None
    }

    /// Intern a plain text string: reuses an existing strictly-plain entry if present, otherwise
    /// reclaims a previously scrubbed 0-ref empty slot if available, or appends at `orig_unique..`.
    pub(crate) fn intern(&mut self, text: &str) -> Result<u32> {
        let utf16_len = text.encode_utf16().count();
        ensure!(utf16_len <= 32767, "文本超出 Excel BIFF8 32767 字符上限");
        if let Some(&idx) = self.plain_map.get(text) {
            return Ok(idx);
        }
        if !self.empty_plain_indices.is_empty() {
            let acc = self.ensure_accounting()?;
            if text.is_empty()
                && let Some(idx) = acc.live_empty_plain
            {
                self.plain_map.insert(String::new(), idx);
                return Ok(idx);
            }
            if let Some(&slot) = acc.orig_free_list.get(self.free_slot_cursor) {
                self.free_slot_cursor += 1;
                let owned = text.to_owned();
                self.plain_map.insert(owned.clone(), slot);
                self.reclaimed.insert(slot, owned);
                return Ok(slot);
            }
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
        self.build_sst_and_starts_with_scrub(&HashSet::new())
    }

    /// Serialize `SST` + `CONTINUE` records, scrubbing every slot in `scrub_slots` to a 3-byte
    /// empty plain string `[0, 0, 0]` (or trimming trailing dead slots when no strings were
    /// appended) and writing any reclaimed slots in-place without shifting live SST indices.
    pub(crate) fn build_sst_and_starts_with_scrub(
        &self,
        scrub_slots: &HashSet<u32>,
    ) -> Result<(Vec<u8>, Vec<(usize, usize)>)> {
        let new_total_i64 = i64::from(self.orig_total)
            .checked_add(self.ref_delta)
            .context("SST 引用总数溢出")?;
        ensure!(new_total_i64 >= 0, "SST 引用总数变为负数");
        let new_total = u32::try_from(new_total_i64).context("SST 引用总数超出 u32")?;

        if self.orig_chunks.is_empty() && self.appended.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }

        // Only trim trailing dead original slots when `self.appended` is empty, so indices of
        // newly appended entries (`orig_unique..`) never shift.
        let mut kept_orig_unique = self.orig_unique as usize;
        if self.appended.is_empty() && kept_orig_unique > 0 {
            let last = (kept_orig_unique - 1) as u32;
            let tail_candidate = scrub_slots.contains(&last)
                || self.empty_plain_indices.last().copied() == Some(last);
            if tail_candidate {
                let acc = self.ensure_accounting()?;
                if acc.accounting_complete {
                    while kept_orig_unique > 0 {
                        let last = (kept_orig_unique - 1) as u32;
                        if scrub_slots.contains(&last)
                            || (acc.orig_free_slots.contains(&last)
                                && !self.reclaimed.contains_key(&last))
                        {
                            kept_orig_unique -= 1;
                        } else {
                            break;
                        }
                    }
                }
            }
        }

        let new_unique = u32::try_from(kept_orig_unique)
            .context("SST 唯一串数量超出 u32")?
            .checked_add(u32::try_from(self.appended.len())?)
            .context("SST 唯一串数量超出 u32")?;

        let needs_rebuild = !self.reclaimed.is_empty()
            || !scrub_slots.is_empty()
            || kept_orig_unique != self.orig_unique as usize;

        let mut encoded = Vec::new();
        if !needs_rebuild {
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

            for s in &self.appended {
                write_plain_sst_string(&mut out, &mut rec_start, &mut starts, s, &mut encoded)?;
            }
            end_rec(&mut out, rec_start)?;
            ensure!(starts.len() == new_unique as usize, "SST 起点索引计数不一致");
            return Ok((out, starts));
        }

        // Rebuild SST + CONTINUE from scratch, scrubbing orphaned slots, writing reclaimed slots,
        // and preserving every untouched live entry (including FormatRuns and ExtRst) verbatim.
        let mut out = Vec::with_capacity(
            self.orig_chunks.iter().map(|c| c.body.len() + 4).sum::<usize>() + 256,
        );
        let mut starts = Vec::with_capacity(new_unique as usize);
        let mut rec_start = begin_rec(&mut out, SST);
        out.extend_from_slice(&new_total.to_le_bytes());
        out.extend_from_slice(&new_unique.to_le_bytes());

        let mut cursor = SstChunkCursor {
            chunks: &self.orig_chunks,
            chunk_idx: 0,
            offset: 8,
        };
        for index in 0..kept_orig_unique as u32 {
            let _ = cursor.align_next_string()?;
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

            if scrub_slots.contains(&index) {
                cursor.skip_chars(cch, wide)?;
                if c_run > 0 {
                    cursor.skip_raw(c_run.checked_mul(4).context("SST 格式段溢出")?)?;
                }
                if cb_ext > 0 {
                    cursor.skip_raw(cb_ext)?;
                }
                write_raw_sst_entry(&mut out, &mut rec_start, &mut starts, 0, false, &[], &[], &[])?;
            } else if let Some(new_text) = self.reclaimed.get(&index) {
                cursor.skip_chars(cch, wide)?;
                if c_run > 0 {
                    cursor.skip_raw(c_run.checked_mul(4).context("SST 格式段溢出")?)?;
                }
                if cb_ext > 0 {
                    cursor.skip_raw(cb_ext)?;
                }
                write_plain_sst_string(
                    &mut out,
                    &mut rec_start,
                    &mut starts,
                    new_text,
                    &mut encoded,
                )?;
            } else {
                let (entry_wide, raw_chars) = cursor.read_orig_chars(cch, wide)?;
                let runs_raw = if c_run > 0 {
                    cursor.read_raw_bytes(c_run.checked_mul(4).context("SST 格式段溢出")?)?
                } else {
                    Vec::new()
                };
                let ext_raw = if cb_ext > 0 {
                    cursor.read_raw_bytes(cb_ext)?
                } else {
                    Vec::new()
                };
                write_raw_sst_entry(
                    &mut out,
                    &mut rec_start,
                    &mut starts,
                    cch,
                    entry_wide,
                    &raw_chars,
                    &runs_raw,
                    &ext_raw,
                )?;
            }
        }

        for s in &self.appended {
            write_plain_sst_string(&mut out, &mut rec_start, &mut starts, s, &mut encoded)?;
        }
        end_rec(&mut out, rec_start)?;
        ensure!(starts.len() == new_unique as usize, "SST 起点索引计数不一致");
        Ok((out, starts))
    }
}

fn write_plain_sst_string(
    out: &mut Vec<u8>,
    rec_start: &mut usize,
    starts: &mut Vec<(usize, usize)>,
    s: &str,
    encoded: &mut Vec<u8>,
) -> Result<()> {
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
    write_raw_sst_entry(
        out,
        rec_start,
        starts,
        units_count,
        wide,
        raw_bytes,
        &[],
        &[],
    )
}

#[allow(clippy::too_many_arguments)]
fn write_raw_sst_entry(
    out: &mut Vec<u8>,
    rec_start: &mut usize,
    starts: &mut Vec<(usize, usize)>,
    cch: usize,
    wide: bool,
    raw_chars: &[u8],
    runs_raw: &[u8],
    ext_raw: &[u8],
) -> Result<()> {
    ensure!(cch <= 32767, "文本超出 Excel BIFF8 32767 字符上限");
    ensure!(runs_raw.len() % 4 == 0, "SST FormatRun 字节长度无效");
    let c_run = runs_raw.len() / 4;
    let cb_ext = ext_raw.len();
    let header_len = 3 + if c_run > 0 { 2 } else { 0 } + if cb_ext > 0 { 4 } else { 0 };
    let min_space = if raw_chars.is_empty() {
        header_len
    } else if header_len + raw_chars.len() <= MAX_BIFF_BODY {
        header_len + raw_chars.len()
    } else {
        header_len + if wide { 4 } else { 1 }
    };
    if out.len() - *rec_start + min_space > MAX_BIFF_BODY {
        end_rec(out, *rec_start)?;
        *rec_start = begin_rec(out, CONTINUE);
    }

    // Record exact string start relative to SST start and its owning SST/CONTINUE header
    starts.push((out.len(), *rec_start - 4));
    out.extend_from_slice(&(cch as u16).to_le_bytes());
    let flags =
        u8::from(wide) | (u8::from(c_run > 0) << 3) | (u8::from(cb_ext > 0) << 2);
    out.push(flags);
    if c_run > 0 {
        out.extend_from_slice(
            &u16::try_from(c_run)
                .context("SST 格式段数量超出 u16")?
                .to_le_bytes(),
        );
    }
    if cb_ext > 0 {
        out.extend_from_slice(
            &u32::try_from(cb_ext)
                .context("SST ExtRst 长度超出 u32")?
                .to_le_bytes(),
        );
    }

    let mut rem = raw_chars;
    while !rem.is_empty() {
        let cap = MAX_BIFF_BODY - (out.len() - *rec_start);
        let mut take = rem.len().min(cap);
        if wide {
            take -= take % 2;
            // Never split a UTF-16 surrogate pair across CONTINUE
            if take >= 2 && take < rem.len() && (0xD8..=0xDB).contains(&rem[take - 1]) {
                take -= 2;
            }
        }
        ensure!(take > 0, "SST CONTINUE 字符切分空间不足");
        out.extend_from_slice(&rem[..take]);
        rem = &rem[take..];
        if !rem.is_empty() {
            end_rec(out, *rec_start)?;
            *rec_start = begin_rec(out, CONTINUE);
            // Mandatory 1-byte continuation fHighByte flag inside character array
            out.push(u8::from(wide));
        }
    }

    // FormatRun entries (4 bytes each): CONTINUE inside rgRun has NO fHighByte byte.
    for run in runs_raw.chunks_exact(4) {
        if out.len() - *rec_start + 4 > MAX_BIFF_BODY {
            end_rec(out, *rec_start)?;
            *rec_start = begin_rec(out, CONTINUE);
        }
        out.extend_from_slice(run);
    }

    // ExtRst payload: CONTINUE inside ExtRst has NO fHighByte byte.
    if !ext_raw.is_empty() {
        if ext_raw.len() <= MAX_BIFF_BODY {
            if out.len() - *rec_start + ext_raw.len() > MAX_BIFF_BODY {
                end_rec(out, *rec_start)?;
                *rec_start = begin_rec(out, CONTINUE);
            }
            out.extend_from_slice(ext_raw);
        } else {
            let structured_ext = (|| -> Option<(usize, usize)> {
                if ext_raw.len() < 14
                    || word(ext_raw, 0).ok()? != 1
                    || usize::from(word(ext_raw, 2).ok()?) + 4 != ext_raw.len()
                {
                    return None;
                }
                let ph_runs = usize::from(word(ext_raw, 8).ok()?);
                let ph_chars = usize::from(word(ext_raw, 10).ok()?);
                let chars_end = 14usize.checked_add(ph_chars.checked_mul(2)?)?;
                let runs_end = chars_end.checked_add(ph_runs.checked_mul(6)?)?;
                (runs_end <= ext_raw.len()).then_some((chars_end, runs_end))
            })();
            if let Some((chars_end, runs_end)) = structured_ext {
                write_raw_part(out, rec_start, &ext_raw[..14], 14, false)?;
                write_raw_part(out, rec_start, &ext_raw[14..chars_end], 2, true)?;
                write_raw_part(out, rec_start, &ext_raw[chars_end..runs_end], 6, false)?;
                write_raw_part(out, rec_start, &ext_raw[runs_end..], 1, false)?;
            } else {
                write_raw_part(out, rec_start, ext_raw, 1, false)?;
            }
        }
    }
    Ok(())
}

fn write_raw_part(
    out: &mut Vec<u8>,
    rec_start: &mut usize,
    mut bytes: &[u8],
    width: usize,
    surrogate_safe: bool,
) -> Result<()> {
    while !bytes.is_empty() {
        let room = MAX_BIFF_BODY - (out.len() - *rec_start);
        let mut take = (room.min(bytes.len()) / width) * width;
        if surrogate_safe
            && take >= 2
            && take < bytes.len()
            && (0xD8..=0xDB).contains(&bytes[take - 1])
            && (take > 2 || out.len() > *rec_start)
        {
            take -= 2;
        }
        if take == 0 {
            end_rec(out, *rec_start)?;
            *rec_start = begin_rec(out, CONTINUE);
            continue;
        }
        out.extend_from_slice(&bytes[..take]);
        bytes = &bytes[take..];
        if !bytes.is_empty() {
            end_rec(out, *rec_start)?;
            *rec_start = begin_rec(out, CONTINUE);
        }
    }
    Ok(())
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

    fn read_orig_chars(&mut self, count: usize, initial_wide: bool) -> Result<(bool, Vec<u8>)> {
        if count == 0 {
            return Ok((initial_wide, Vec::new()));
        }
        let mut wide = initial_wide;
        let mut buf = Vec::with_capacity(count * if initial_wide { 2 } else { 1 });
        self.walk_chars(count, initial_wide, |raw, is_wide| {
            if !wide && is_wide {
                let mut promoted = Vec::with_capacity(buf.len() * 2 + raw.len());
                for &b in &buf {
                    promoted.push(b);
                    promoted.push(0);
                }
                buf = promoted;
                wide = true;
            }
            if wide {
                if is_wide {
                    buf.extend_from_slice(raw);
                } else {
                    for &b in raw {
                        buf.push(b);
                        buf.push(0);
                    }
                }
            } else {
                buf.extend_from_slice(raw);
            }
        })?;
        Ok((wide, buf))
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

/// Append-only Globals table extensions applied during relocation while preserving
/// 100% of existing `FONT` / `FORMAT` / `XF` / `SUPBOOK` / `EXTERNSHEET` / `NAME` indices.
#[derive(Clone, Debug, Default)]
pub(crate) struct GlobalsAppend {
    /// New `FONT (0x0031)` record bodies appended after the last existing `FONT`.
    pub(crate) new_fonts: Vec<Vec<u8>>,
    /// New `FORMAT (0x041E)` record bodies appended after the last existing `FORMAT`.
    pub(crate) new_formats: Vec<Vec<u8>>,
    /// New 20-byte `XF (0x00E0)` record bodies appended after the last existing `XF`.
    pub(crate) new_xfs: Vec<Vec<u8>>,
    /// New `XFExt (0x087D)` record bodies carrying exact 24-bit RGB overrides for newly appended XFs.
    pub(crate) new_xfexts: Vec<Vec<u8>>,
    /// New `SUPBOOK (0x01AE)` record bodies appended after the last existing `SUPBOOK` group.
    pub(crate) new_supbooks: Vec<Vec<u8>>,
    /// Existing `SUPBOOK` spans (with their `CONTINUE`s) and the complete records replacing them.
    pub(crate) patched_supbooks: Vec<(Range<usize>, Vec<u8>)>,
    /// Full `EXTERNSHEET (0x0017)` XTI list (existing + appended) when any new XTI was added.
    pub(crate) updated_extern_sheets: Option<Vec<crate::xls_formula::DecodedExternSheet>>,
    /// In-place `NAME (0x0018)` record replacements (`Some(body)`) or deletions (`None`)
    /// keyed by exact original Globals byte span (`WorkbookLayout::name_records[k]`).
    pub(crate) patched_names: Vec<(Range<usize>, Option<Vec<u8>>)>,
    /// New `NAME (0x0018)` record bodies (e.g. `_xlfn.*` stubs or `_FilterDatabase`) appended after the last `NAME`.
    pub(crate) new_names: Vec<Vec<u8>>,
}

impl GlobalsAppend {
    #[allow(dead_code)]
    pub(crate) fn is_empty(&self) -> bool {
        self.new_fonts.is_empty()
            && self.new_formats.is_empty()
            && self.new_xfs.is_empty()
            && self.new_xfexts.is_empty()
            && self.new_supbooks.is_empty()
            && self.patched_supbooks.is_empty()
            && self.updated_extern_sheets.is_none()
            && self.patched_names.is_empty()
            && self.new_names.is_empty()
    }
}

/// Output of `WorkbookLayout::relocate_with_globals`, exposing `(old_xf_count, new_xf_count)`
/// so `biff8_native` can extend sibling `/ETExtData` XF metadata when new XFs are appended.
#[derive(Clone, Debug)]
pub(crate) struct RelocResult {
    pub(crate) bytes: Vec<u8>,
    pub(crate) old_xf_count: usize,
    pub(crate) new_xf_count: usize,
    /// True if any pre-existing SST entry `< orig_unique` was scrubbed or reclaimed in place.
    pub(crate) sst_slots_mutated: bool,
    /// Structure of exactly `bytes`, as parsed by the closing self-check.
    pub(crate) layout: WorkbookLayout,
}

/// Non-reflected MSB-first CRC-32 with MS-XLS §2.4.354 `XFCRC` polynomial `0x0000_00AF`.
fn xfcrc_step(mut crc: u32, bytes: &[u8]) -> u32 {
    for &byte in bytes {
        crc ^= u32::from(byte) << 24;
        for _ in 0..8 {
            if (crc & 0x8000_0000) != 0 {
                crc = (crc << 1) ^ 0x0000_00AF;
            } else {
                crc <<= 1;
            }
        }
    }
    crc
}

/// Compute `(cxfs, crc)` over every `XF (0x00E0)` record body in the Globals substream of `data`.
pub(crate) fn compute_globals_xfcrc(data: &[u8]) -> Result<(u16, u32)> {
    let mut p = 0usize;
    let mut count = 0usize;
    let mut crc = 0u32;
    while p < data.len() {
        let (_, id, body_range) = next_record(data, &mut p)?;
        if id == EOF {
            break;
        }
        if id == XF {
            crc = xfcrc_step(crc, &data[body_range]);
            count += 1;
        }
    }
    let cxfs = u16::try_from(count).context("XF 数量超出 u16")?;
    Ok((cxfs, crc))
}

/// Serialize a complete `EXTERNSHEET (0x0017)` (+ `CONTINUE 0x003C` chunks when > 1370 entries)
/// record sequence, splitting cleanly on 6-byte `XTI` boundaries.
fn serialize_externsheet(xtis: &[crate::xls_formula::DecodedExternSheet]) -> Result<Vec<u8>> {
    let count = u16::try_from(xtis.len()).context("EXTERNSHEET 条目数超出 u16")?;
    let mut out = Vec::with_capacity(6 + xtis.len() * 6);
    const MAX_XTIS_PER_REC: usize = (MAX_BIFF_BODY - 2) / 6; // 1370
    let first_take = xtis.len().min(MAX_XTIS_PER_REC);
    let mut body = Vec::with_capacity(2 + first_take * 6);
    body.extend_from_slice(&count.to_le_bytes());
    for xti in &xtis[..first_take] {
        body.extend_from_slice(&xti.supbook.to_le_bytes());
        body.extend_from_slice(&xti.first_sheet.to_le_bytes());
        body.extend_from_slice(&xti.last_sheet.to_le_bytes());
    }
    append_record(&mut out, EXTERNSHEET, &body)?;
    for chunk in xtis[first_take..].chunks(MAX_XTIS_PER_REC) {
        let mut cbody = Vec::with_capacity(chunk.len() * 6);
        for xti in chunk {
            cbody.extend_from_slice(&xti.supbook.to_le_bytes());
            cbody.extend_from_slice(&xti.first_sheet.to_le_bytes());
            cbody.extend_from_slice(&xti.last_sheet.to_le_bytes());
        }
        append_record(&mut out, CONTINUE, &cbody)?;
    }
    Ok(out)
}

/// Byte length of the next BIFF8 RPN token in `rgce` (MS-XLS §2.5.198).
pub(crate) fn ptg_token_len(rgce: &[u8]) -> Result<usize> {
    let &ptg = rgce.first().context("BIFF8 RPN 记号流为空")?;
    let need = match ptg {
        0x01 | 0x02 => 5, // PtgExp, PtgTbl
        0x03..=0x16 => 1, // binary/unary ops, PtgParen, PtgMissArg
        0x17 => {
            let cch = usize::from(*rgce.get(1).context("PtgStr 截断")?);
            let flags = *rgce.get(2).context("PtgStr 标志截断")?;
            ensure!(flags <= 1, "PtgStr 标志位无效: 0x{flags:02X}");
            3 + cch * (1 + usize::from(flags))
        }
        0x18 => {
            let etpg = *rgce.get(1).context("PtgExtend 截断")?;
            match etpg {
                0x19 => 13, // PtgList
                0x1D => 5,  // PtgSxName
                other => bail!("BIFF8 公式含未支持的扩展记号 PtgExtend(0x{other:02X})"),
            }
        }
        0x19 => {
            let grbit = *rgce.get(1).context("PtgAttr 截断")?;
            let w_attr = usize::from(word(rgce, 2)?);
            if grbit & 0x04 != 0 {
                4 + (w_attr + 1) * 2
            } else {
                4
            }
        }
        0x1C | 0x1D => 2, // PtgErr, PtgBool
        0x1E => 3,        // PtgInt
        0x1F => 9,        // PtgNum
        0x20..=0x7F => {
            let base = (ptg & 0x1F) | 0x20;
            match base {
                0x20 => 8,        // PtgArray
                0x21 => 3,        // PtgFunc
                0x22 => 4,        // PtgFuncVar
                0x23 => 5,        // PtgName
                0x24 => 5,        // PtgRef
                0x25 => 9,        // PtgArea
                0x26..=0x28 => 7, // PtgMemArea, PtgMemErr, PtgMemNoMem
                0x29 => 3,        // PtgMemFunc
                0x2A => 5,        // PtgRefErr
                0x2B => 9,        // PtgAreaErr
                0x2C => 5,        // PtgRefN
                0x2D => 9,        // PtgAreaN
                0x2E | 0x2F => 3, // PtgMemAreaN, PtgMemNoMemN
                0x39 => 7,        // PtgNameX
                0x3A | 0x3C => 7, // PtgRef3d, PtgRefErr3d
                0x3B | 0x3D => 11, // PtgArea3d, PtgAreaErr3d
                _ => bail!("未知 BIFF8 RPN 记号 0x{ptg:02X}"),
            }
        }
        _ => bail!("未知 BIFF8 RPN 记号 0x{ptg:02X}"),
    };
    ensure!(need <= rgce.len(), "BIFF8 RPN 记号 0x{ptg:02X} 截断");
    Ok(need)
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
    fn compute_post_labelsst_refs(
        &self,
        data: &[u8],
        sst: &SstAppender<'_>,
        accounting_complete: bool,
        rewrites: &[SheetRewrite],
    ) -> Result<(Vec<u32>, bool)> {
        let expected_total = i64::from(sst.orig_total)
            .checked_add(sst.ref_delta)
            .context("SST 引用总数溢出")?;
        ensure!(expected_total >= 0, "SST 引用总数变为负数");
        let mut post_refs = vec![0u32; sst.unique_count() as usize];
        let mut post_sum = 0usize;
        let mut all_valid = true;
        for (info, rewrite) in self.substreams.iter().zip(rewrites) {
            let (cnt, valid) = match rewrite {
                SheetRewrite::Unchanged => {
                    count_labelsst_in_substream(&data[info.range.clone()], &mut post_refs)?
                }
                SheetRewrite::InPlacePatches(patches) => {
                    let mut patched = data[info.range.clone()].to_vec();
                    for (rel_off, patch_bytes) in patches {
                        let end = rel_off
                            .checked_add(patch_bytes.len())
                            .filter(|&e| e <= patched.len())
                            .context("工作表原位补丁越界")?;
                        patched[*rel_off..end].copy_from_slice(patch_bytes);
                    }
                    count_labelsst_in_substream(&patched, &mut post_refs)?
                }
                SheetRewrite::Replaced(new_bytes) => {
                    count_labelsst_in_substream(new_bytes, &mut post_refs)?
                }
            };
            post_sum += cnt;
            all_valid &= valid;
        }
        let complete = accounting_complete && all_valid && post_sum == expected_total as usize;
        Ok((post_refs, complete))
    }

    fn newly_orphaned_sst_slots(
        &self,
        data: &[u8],
        sst: &SstAppender<'_>,
        rewrites: &[SheetRewrite],
    ) -> Result<HashSet<u32>> {
        if sst.orig_unique == 0 {
            return Ok(HashSet::new());
        }
        let expected_total = i64::from(sst.orig_total)
            .checked_add(sst.ref_delta)
            .context("SST 引用总数溢出")?;
        ensure!(expected_total >= 0, "SST 引用总数变为负数");

        // Fast delta scan on changed substreams only: a slot `< orig_unique` can become newly
        // orphaned (`orig_refs > 0 && post_refs == 0`) only if changed substreams strictly
        // reduced its LABELSST count. When no slot lost references, `scrub` is guaranteed empty,
        // avoiding full-workbook `orig_refs` / unchanged-substream scans.
        let mut deltas: HashMap<u32, i64> = HashMap::new();
        for (info, rewrite) in self.substreams.iter().zip(rewrites) {
            match rewrite {
                SheetRewrite::Unchanged => continue,
                SheetRewrite::InPlacePatches(patches) => {
                    let mut patched = data[info.range.clone()].to_vec();
                    for (rel_off, patch_bytes) in patches {
                        let end = rel_off
                            .checked_add(patch_bytes.len())
                            .filter(|&e| e <= patched.len())
                            .context("工作表原位补丁越界")?;
                        patched[*rel_off..end].copy_from_slice(patch_bytes);
                    }
                    accumulate_labelsst_in_substream(
                        &data[info.range.clone()],
                        sst.orig_unique,
                        -1,
                        &mut deltas,
                    )?;
                    accumulate_labelsst_in_substream(&patched, sst.orig_unique, 1, &mut deltas)?;
                }
                SheetRewrite::Replaced(new_bytes) => {
                    accumulate_labelsst_in_substream(
                        &data[info.range.clone()],
                        sst.orig_unique,
                        -1,
                        &mut deltas,
                    )?;
                    accumulate_labelsst_in_substream(new_bytes, sst.orig_unique, 1, &mut deltas)?;
                }
            }
        }
        if !deltas.values().any(|&d| d < 0) {
            return Ok(HashSet::new());
        }

        let acc = sst.ensure_accounting()?;
        let (post_refs, complete) =
            self.compute_post_labelsst_refs(data, sst, acc.accounting_complete, rewrites)?;
        let mut scrub = HashSet::new();
        for idx in 0..sst.orig_unique {
            if !sst.reclaimed.contains_key(&idx)
                && acc.orig_refs[idx as usize] > 0
                && post_refs[idx as usize] == 0
            {
                scrub.insert(idx);
            }
        }
        // Unknown consumers prohibit erasing their source. Preserving the newly
        // orphaned bytes would silently retain the user's removed text instead.
        ensure!(
            complete || scrub.is_empty(),
            "无法核实共享文本引用，不能安全清除原文本，请另存副本"
        );
        Ok(scrub)
    }

    /// Returns true if applying `rewrites` orphans at least one previously referenced SST entry
    /// (under complete `cstTotal` accounting), so callers on the fixed-length in-place path can
    /// escalate to `relocate` and scrub the stale text from `/Workbook`.
    pub(crate) fn has_newly_orphaned_sst(
        &self,
        data: &[u8],
        sst: &SstAppender<'_>,
        rewrites: &[SheetRewrite],
    ) -> Result<bool> {
        if sst.orig_unique == 0
            || rewrites.iter().all(|r| matches!(r, SheetRewrite::Unchanged))
        {
            return Ok(false);
        }
        Ok(!self.newly_orphaned_sst_slots(data, sst, rewrites)?.is_empty())
    }

    /// Relocate the entire BIFF8 `Workbook` stream with updated `SST`/`EXTSST`, optional
    /// `RECALCID` reset, and per-substream edits (in-place patches or full M1b replacements).
    ///
    /// `rewrites` must have length `self.substreams.len()`, indexed by `SheetSubstreamInfo::stream_order`.
    pub(crate) fn relocate(
        &self,
        data: &[u8],
        sst: &SstAppender<'_>,
        rewrites: &[SheetRewrite],
        opts: RelocOptions,
    ) -> Result<Vec<u8>> {
        let res = self.relocate_with_globals_inner(
            data,
            None,
            Some(sst),
            &GlobalsAppend::default(),
            rewrites,
            opts,
        )?;
        Ok(res.bytes)
    }

    /// Relocate the BIFF8 `Workbook` stream using an in-place patched copy of the Globals
    /// section (`patched_globals.len() == self.globals_end`) without cloning the entire
    /// `/Workbook` stream.
    pub(crate) fn relocate_with_patched_globals(
        &self,
        data: &[u8],
        patched_globals: Option<&[u8]>,
        sst: &SstAppender<'_>,
        rewrites: &[SheetRewrite],
        opts: RelocOptions,
    ) -> Result<Vec<u8>> {
        let res = self.relocate_with_globals_inner(
            data,
            patched_globals,
            Some(sst),
            &GlobalsAppend::default(),
            rewrites,
            opts,
        )?;
        Ok(res.bytes)
    }

    /// Relocate the BIFF8 `Workbook` stream while optionally appending new Globals table records
    /// (`FONT`, `FORMAT`, `XF`, `SUPBOOK`, `EXTERNSHEET`, `NAME`), updating `XFCRC (0x087C)`,
    /// rebuilding `SST`/`EXTSST`, and relocating every `BOUNDSHEET` and worksheet `INDEX`/`DBCELL`.
    pub(crate) fn relocate_with_globals(
        &self,
        data: &[u8],
        sst: &SstAppender<'_>,
        globals_append: &GlobalsAppend,
        rewrites: &[SheetRewrite],
        opts: RelocOptions,
    ) -> Result<RelocResult> {
        self.relocate_with_globals_inner(data, None, Some(sst), globals_append, rewrites, opts)
    }

    /// Like `relocate_with_globals`, allowing `sst == None` when `globals_append` is empty and no
    /// SST/LABELSST entries were added, modified, or removed (preserving the original `SST`/`EXTSST`
    /// block verbatim while still running the full closing `Self::parse` + `validate_extsst` check).
    pub(crate) fn relocate_with_globals_opt(
        &self,
        data: &[u8],
        sst: Option<&SstAppender<'_>>,
        globals_append: &GlobalsAppend,
        rewrites: &[SheetRewrite],
        opts: RelocOptions,
    ) -> Result<RelocResult> {
        self.relocate_with_globals_inner(data, None, sst, globals_append, rewrites, opts)
    }

    fn relocate_with_globals_inner(
        &self,
        data: &[u8],
        patched_globals: Option<&[u8]>,
        sst: Option<&SstAppender<'_>>,
        globals_append: &GlobalsAppend,
        rewrites: &[SheetRewrite],
        opts: RelocOptions,
    ) -> Result<RelocResult> {
        self.ensure_relocatable()?;
        ensure!(data.len() == self.original_len, "工作簿流长度已变化");
        if let Some(pg) = patched_globals {
            ensure!(pg.len() == self.globals_end, "修补后的全局流长度不匹配");
        }
        let globals_src = patched_globals.unwrap_or(&data[..self.globals_end]);
        ensure!(
            rewrites.len() == self.substreams.len(),
            "工作表重写清单数量与工作簿子流数不符"
        );

        let old_xf_count = self.xf_locked.len();
        let new_xf_count = old_xf_count
            .checked_add(globals_append.new_xfs.len())
            .context("XF 数量溢出")?;
        ensure!(
            new_xf_count <= MAX_BIFF8_XFS,
            "工作簿样式数量 ({new_xf_count}) 超出 .xls 上限 {MAX_BIFF8_XFS}"
        );

        // 1. Prepare SST + EXTSST payload (scrubbing newly orphaned slots when complete accounting holds).
        let (scrub_slots, sst_payload) = if let Some(sst) = sst {
            let scrub_slots = self.newly_orphaned_sst_slots(data, sst, rewrites)?;
            let (sst_bytes, starts) = sst.build_sst_and_starts_with_scrub(&scrub_slots)?;
            let emit_extsst = self.extsst_range.is_some()
                || (self.sst_range.is_none() && !sst_bytes.is_empty());
            (scrub_slots, Some((sst_bytes, starts, emit_extsst)))
        } else {
            ensure!(
                globals_append.is_empty(),
                "省略 SST 重建仅适用于无全局表新增的重定位"
            );
            (HashSet::new(), None)
        };
        let old_sst_block = self.sst_and_extsst_range();

        // 2. Assemble ordered, non-overlapping Globals splices at spec-correct MS-XLS anchors.
        enum SpliceKind {
            Bytes(Vec<u8>),
            SynthXfcrcAndXfexts(Vec<u8>),
            SstBlock,
        }
        struct GlobalsSplice {
            old_range: Range<usize>,
            priority: u8,
            kind: SpliceKind,
        }
        let mut splices: Vec<GlobalsSplice> = Vec::new();

        if !globals_append.new_fonts.is_empty() {
            let pos = self
                .last_font_end
                .or(self.first_format_start)
                .or(self.first_xf_start)
                .unwrap_or(self.globals_eof_pos);
            let mut buf = Vec::new();
            for body in &globals_append.new_fonts {
                append_record(&mut buf, FONT, body)?;
            }
            splices.push(GlobalsSplice {
                old_range: pos..pos,
                priority: 10,
                kind: SpliceKind::Bytes(buf),
            });
        }

        if !globals_append.new_formats.is_empty() {
            let pos = self
                .last_format_end
                .or(self.first_xf_start)
                .or(self.last_font_end)
                .unwrap_or(self.globals_eof_pos);
            let mut buf = Vec::new();
            for body in &globals_append.new_formats {
                append_record(&mut buf, FORMAT, body)?;
            }
            splices.push(GlobalsSplice {
                old_range: pos..pos,
                priority: 20,
                kind: SpliceKind::Bytes(buf),
            });
        }

        if !globals_append.new_xfs.is_empty() {
            let pos = self
                .last_xf_end
                .or(self.last_format_end)
                .or(self.last_font_end)
                .unwrap_or(self.globals_eof_pos);
            let mut buf = Vec::new();
            for body in &globals_append.new_xfs {
                ensure!(body.len() == 20, "新增 XF 记录长度必须为 20 字节");
                append_record(&mut buf, XF, body)?;
            }
            splices.push(GlobalsSplice {
                old_range: pos..pos,
                priority: 30,
                kind: SpliceKind::Bytes(buf),
            });
        }

        if !globals_append.new_xfexts.is_empty() {
            if let Some(orig_xfcrc_pos) = self.xfcrc_pos {
                let pos = self.last_xfext_end.unwrap_or(orig_xfcrc_pos + 24);
                let mut buf = Vec::new();
                for body in &globals_append.new_xfexts {
                    append_record(&mut buf, XFEXT, body)?;
                }
                splices.push(GlobalsSplice {
                    old_range: pos..pos,
                    priority: 35,
                    kind: SpliceKind::Bytes(buf),
                });
            } else {
                ensure!(
                    !self.has_any_xfcrc,
                    "原工作簿 XFCRC 记录异常，无法安全追加 XFExt 颜色扩展"
                );
                let mut buf = Vec::new();
                let mut xfcrc_body = [0u8; 20];
                xfcrc_body[0..2].copy_from_slice(&XFCRC.to_le_bytes());
                append_record(&mut buf, XFCRC, &xfcrc_body)?;
                for body in &globals_append.new_xfexts {
                    append_record(&mut buf, XFEXT, body)?;
                }
                // Excel writes these records directly after the last XF.
                let pos = self.last_xf_end.unwrap_or(self.globals_eof_pos);
                splices.push(GlobalsSplice {
                    old_range: pos..pos,
                    priority: if self.last_xf_end.is_some() { 35 } else { 80 },
                    kind: SpliceKind::SynthXfcrcAndXfexts(buf),
                });
            }
        }

        let supbook_anchor = self
            .last_supbook_group_end
            .or_else(|| self.externsheet_range.as_ref().map(|r| r.start))
            .or(self.first_name_start)
            .or_else(|| {
                self.country_end
                    .filter(|&e| e >= self.last_boundsheet_end.unwrap_or(0))
            })
            .or(self.last_boundsheet_end)
            .unwrap_or(self.globals_eof_pos);

        for (old_range, records) in &globals_append.patched_supbooks {
            splices.push(GlobalsSplice {
                old_range: old_range.clone(),
                priority: 38,
                kind: SpliceKind::Bytes(records.clone()),
            });
        }

        if !globals_append.new_supbooks.is_empty() {
            if let Some(es_r) = &self.externsheet_range {
                ensure!(
                    supbook_anchor <= es_r.start,
                    "原工作簿 SUPBOOK 位于 EXTERNSHEET 之后，无法安全追加外部簿记录"
                );
            }
            let mut buf = Vec::new();
            for body in &globals_append.new_supbooks {
                append_record(&mut buf, SUPBOOK, body)?;
            }
            splices.push(GlobalsSplice {
                old_range: supbook_anchor..supbook_anchor,
                priority: 40,
                kind: SpliceKind::Bytes(buf),
            });
        }

        if let Some(all_xtis) = &globals_append.updated_extern_sheets {
            let es_bytes = serialize_externsheet(all_xtis)?;
            let old_range = self
                .externsheet_range
                .clone()
                .unwrap_or(supbook_anchor..supbook_anchor);
            splices.push(GlobalsSplice {
                old_range,
                priority: 50,
                kind: SpliceKind::Bytes(es_bytes),
            });
        }

        for (old_range, body_opt) in &globals_append.patched_names {
            let mut buf = Vec::new();
            if let Some(body) = body_opt {
                append_record(&mut buf, NAME_REC, body)?;
            }
            splices.push(GlobalsSplice {
                old_range: old_range.clone(),
                priority: 55,
                kind: SpliceKind::Bytes(buf),
            });
        }

        if !globals_append.new_names.is_empty() {
            let pos = self
                .last_name_end
                .or_else(|| self.externsheet_range.as_ref().map(|r| r.end))
                .unwrap_or(supbook_anchor);
            let mut buf = Vec::new();
            for body in &globals_append.new_names {
                append_record(&mut buf, NAME_REC, body)?;
            }
            splices.push(GlobalsSplice {
                old_range: pos..pos,
                priority: 60,
                kind: SpliceKind::Bytes(buf),
            });
        }

        if let Some((sst_bytes, _, _)) = &sst_payload {
            if let Some(old_block) = &old_sst_block {
                splices.push(GlobalsSplice {
                    old_range: old_block.clone(),
                    priority: 70,
                    kind: SpliceKind::SstBlock,
                });
            } else if !sst_bytes.is_empty() {
                splices.push(GlobalsSplice {
                    old_range: self.globals_eof_pos..self.globals_eof_pos,
                    priority: 70,
                    kind: SpliceKind::SstBlock,
                });
            }
        }

        splices.sort_by_key(|s| (s.old_range.start, s.priority));

        let mut out = Vec::with_capacity(data.len() + 8192);
        let mut applied_splices: Vec<(Range<usize>, Range<usize>)> =
            Vec::with_capacity(splices.len());
        let mut synth_xfcrc_pos: Option<usize> = None;
        let mut cursor = 0usize;
        for splice in splices {
            ensure!(
                splice.old_range.start >= cursor && splice.old_range.end <= self.globals_end,
                "Globals 追加区间重叠或越界 ({}..{}, cursor={cursor})",
                splice.old_range.start,
                splice.old_range.end
            );
            out.extend_from_slice(&globals_src[cursor..splice.old_range.start]);
            let new_start = out.len();
            match splice.kind {
                SpliceKind::Bytes(bytes) => out.extend_from_slice(&bytes),
                SpliceKind::SynthXfcrcAndXfexts(bytes) => {
                    synth_xfcrc_pos = Some(new_start);
                    out.extend_from_slice(&bytes);
                }
                SpliceKind::SstBlock => {
                    let (sst_bytes, starts, emit_extsst) =
                        sst_payload.as_ref().expect("SstBlock splice requires sst_payload");
                    out.extend_from_slice(sst_bytes);
                    if *emit_extsst {
                        let ext_body = build_extsst_body(new_start, starts)?;
                        append_record(&mut out, EXTSST, &ext_body)?;
                    }
                }
            }
            let new_end = out.len();
            applied_splices.push((splice.old_range.clone(), new_start..new_end));
            cursor = splice.old_range.end;
        }
        out.extend_from_slice(&globals_src[cursor..self.globals_end]);
        let new_globals_end = out.len();

        // Map an original Globals byte offset into its relocated offset inside `out`.
        let map_global_offset = |old_pos: usize| -> Result<usize> {
            ensure!(old_pos < self.globals_end, "全局偏移越界");
            let mut shift: isize = 0;
            for (old_r, new_r) in &applied_splices {
                if old_pos < old_r.start {
                    break;
                }
                if old_r.start < old_r.end {
                    ensure!(old_pos >= old_r.end, "目标偏移落在被替换的全局区间内");
                }
                shift += new_r.len() as isize - old_r.len() as isize;
            }
            usize::try_from(old_pos as isize + shift).context("全局偏移重定位下溢")
        };

        // Update XFCRC (0x087C) whenever new XF or XFExt records were appended so Excel/WPS load XFExt.
        let target_xfcrc_pos = if let Some(pos) = synth_xfcrc_pos {
            Some(pos)
        } else if (!globals_append.new_xfs.is_empty() || !globals_append.new_xfexts.is_empty())
            && let Some(orig_xfcrc_pos) = self.xfcrc_pos
        {
            Some(map_global_offset(orig_xfcrc_pos)?)
        } else {
            None
        };
        if let Some(new_xfcrc_pos) = target_xfcrc_pos {
            let (cxfs, crc) = compute_globals_xfcrc(&out[..new_globals_end])?;
            ensure!(
                usize::from(cxfs) == new_xf_count,
                "XFCRC 重算 XF 计数 ({cxfs}) 与预期 ({new_xf_count}) 不符"
            );
            out[new_xfcrc_pos + 4 + 14..new_xfcrc_pos + 4 + 16]
                .copy_from_slice(&cxfs.to_le_bytes());
            out[new_xfcrc_pos + 4 + 16..new_xfcrc_pos + 4 + 20]
                .copy_from_slice(&crc.to_le_bytes());
        }

        // Optional RECALCID reset in Globals
        if opts.reset_recalc_id
            && let Some(recalc) = &self.recalc_field
        {
            let new_start = map_global_offset(recalc.start)?;
            ensure!(recalc.len() == 4, "RECALCID 长度无效");
            out[new_start..new_start + 4].copy_from_slice(&[0u8; 4]);
        }

        // 3. Emit every substream in original stream order, relocating BOUNDSHEET + INDEX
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

        // 4. Preserve CFB regular-sector (>= 4096 bytes) alignment so Workbook never moves into mini-stream
        if out.len() < MIN_WORKBOOK_STREAM_LEN {
            out.resize(MIN_WORKBOOK_STREAM_LEN, 0);
        }

        // Self-check: re-parse the relocated stream to prove all BOUNDSHEET/INDEX/EXTSST pointers are valid!
        let verify = Self::parse(&out).context("重定位后的工作簿流结构自检失败")?;
        verify
            .ensure_relocatable()
            .context("重定位后的工作簿流指针自检失败")?;
        // `ExtSST` is an advisory lookup index. A block copied verbatim keeps whatever pointers the
        // file already had, so only hold it to the strict check when it was rebuilt or was valid.
        if let (Some(sr), Some(er)) = (&verify.sst_range, &verify.extsst_range)
            && (sst_payload.is_some() || !self.has_stale_extsst(data))
        {
            validate_extsst(&out, sr, &out[er.start + 4..er.end])
                .context("重定位后的 ExtSST 指针自检失败")?;
        }

        let sst_slots_mutated =
            !scrub_slots.is_empty() || sst.is_some_and(SstAppender::has_reclaimed);
        Ok(RelocResult {
            bytes: out,
            old_xf_count,
            new_xf_count,
            sst_slots_mutated,
            layout: verify,
        })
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

// ============================================================================
// Incremental Globals Style Appender (PALETTE / FORMAT / FONT / XF)
// ============================================================================

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct StyleFontKey {
    norm_name: String,
    height_twips: u16,
    bold: bool,
    italic: bool,
    strikethrough: bool,
    vert_align: u8,
    uls: u8,
    color: [u8; 3],
}

fn biff_border_code(style: u8) -> u8 {
    match style {
        0 => 0,
        1 => 1,
        2 => 2,
        3 => 5,
        4 => 6,
        5 => 3,
        6 => 4,
        7 | 12 | 13 => style,
        8 => 9,
        9 => 11,
        10 => 8,
        11 => 10,
        _ => 1,
    }
}

fn safe_builtin_format_id(code: &str) -> Option<u16> {
    Some(match code {
        "" => 0,
        "0" => 1,
        "0.00" => 2,
        "#,##0" => 3,
        "#,##0.00" => 4,
        "0%" => 9,
        "0.00%" => 10,
        "0.00E+00" => 11,
        "mm-dd-yy" => 14,
        "d-mmm-yy" => 15,
        "h:mm" => 20,
        "h:mm:ss" => 21,
        "@" => 49,
        _ => return None,
    })
}

fn encode_format_body(id: u16, code: &str) -> Result<Vec<u8>> {
    let wide = !code.is_ascii();
    let mut b = Vec::with_capacity(5 + code.len() * if wide { 2 } else { 1 });
    b.extend_from_slice(&id.to_le_bytes());
    if wide {
        let units: Vec<u16> = code.encode_utf16().collect();
        ensure!(
            units.len() <= (MAX_BIFF_BODY - 5) / 2,
            "自定义数字格式过长，超出 BIFF8 记录上限"
        );
        b.extend_from_slice(&(units.len() as u16).to_le_bytes());
        b.push(1);
        for u in units {
            b.extend_from_slice(&u.to_le_bytes());
        }
    } else {
        ensure!(
            code.len() <= MAX_BIFF_BODY - 5,
            "自定义数字格式过长，超出 BIFF8 记录上限"
        );
        b.extend_from_slice(&(code.len() as u16).to_le_bytes());
        b.push(0);
        b.extend_from_slice(code.as_bytes());
    }
    Ok(b)
}

fn encode_font_body(
    name: &str,
    height_twips: u16,
    bold: bool,
    italic: bool,
    strikethrough: bool,
    vert_align: u8,
    uls: u8,
    icv: u16,
) -> Result<Vec<u8>> {
    let units: Vec<u16> = name.encode_utf16().collect();
    ensure!(
        !units.is_empty() && units.len() <= 31 && !name.contains('\0'),
        "字体名称为空、含空字符或超过 31 个 UTF-16 码元"
    );
    let mut b = Vec::with_capacity(16 + units.len() * 2);
    b.extend_from_slice(&height_twips.to_le_bytes());
    let flags = u16::from(bold)
        | (u16::from(italic) << 1)
        | (u16::from(uls != 0) << 2)
        | (u16::from(strikethrough) << 3);
    b.extend_from_slice(&flags.to_le_bytes());
    b.extend_from_slice(&icv.to_le_bytes());
    b.extend_from_slice(&(if bold { 700u16 } else { 400u16 }).to_le_bytes());
    b.extend_from_slice(&u16::from(vert_align).to_le_bytes());
    b.push(uls);
    b.push(crate::xls_style::FONT_FAMILY);
    b.push(crate::xls_style::FONT_CHARSET);
    b.push(0); // reserved
    b.push(units.len() as u8);
    b.push(1); // UTF-16LE
    for u in units {
        b.extend_from_slice(&u.to_le_bytes());
    }
    Ok(b)
}

/// Incremental Globals style table appender for pure-Rust BIFF8 patching.
///
#[inline]
fn canon_f32_bits(v: f32) -> u32 {
    if v == 0.0 { 0u32 } else { v.to_bits() }
}

/// Hash every field of `CellStyle` consistently with `PartialEq` so `a == b => hash(a) == hash(b)`.
#[cfg(test)]
fn hash_cell_style(st: &crate::style::CellStyle) -> u64 {
    hash_cell_style_with_quote(st, false)
}

fn hash_cell_style_with_quote(st: &crate::style::CellStyle, quote_prefix: bool) -> u64 {
    let mut h = FxHasher::default();
    let flags: u32 = u32::from(st.bold)
        | (u32::from(st.italic) << 1)
        | (u32::from(st.underline) << 2)
        | (u32::from(st.double_underline) << 3)
        | (u32::from(st.accounting_underline) << 4)
        | (u32::from(st.vertical_text) << 5)
        | (u32::from(st.strikethrough) << 6)
        | (u32::from(st.wrap) << 7)
        | (u32::from(st.shrink_to_fit) << 8)
        | (u32::from(st.locked) << 9)
        | (u32::from(st.hidden) << 10)
        | (u32::from(st.vert_align) << 11)
        | (u32::from(st.halign) << 14)
        | (u32::from(st.valign) << 18)
        | (u32::from(st.indent) << 22)
        | (u32::from(quote_prefix) << 26);
    h.write_u32(flags);
    h.write_i16(st.rotation);
    h.write_u32(canon_f32_bits(st.size));
    h.write(&st.color);
    h.write_usize(st.font.len());
    h.write(st.font.as_bytes());
    h.write_usize(st.format.len());
    h.write(st.format.as_bytes());
    match st.fill {
        Some(rgb) => {
            h.write_u8(1);
            h.write(&rgb);
        }
        None => h.write_u8(0),
    }
    match st.fill_pattern {
        Some(fp) => {
            h.write_u8(1);
            h.write_u8(fp.kind);
            h.write(&fp.fg);
        }
        None => h.write_u8(0),
    }
    for b in &st.border {
        h.write_u8(b.style);
        h.write(&b.color);
    }
    match &st.diagonal {
        Some(d) => {
            h.write_u8(1);
            h.write_u8(u8::from(d.up) | (u8::from(d.down) << 1));
            h.write_usize(d.style.len());
            h.write(d.style.as_bytes());
            h.write(&d.color);
            match d.color_theme {
                Some((theme, tint)) => {
                    h.write_u8(1);
                    h.write_u8(theme);
                    h.write_u32(canon_f32_bits(tint));
                }
                None => h.write_u8(0),
            }
        }
        None => h.write_u8(0),
    }
    h.finish()
}

/// Decodes the workbook's existing `PALETTE`, `FORMAT`, `FONT`, `XF`, and `XFExt` records using
/// `crate::xls_style::BiffStyleBuilder`, reuses existing cell XFs whenever possible, and appends
/// minimal new `FORMAT` / `FONT` / `XF` records while keeping every existing index unchanged.
#[derive(Clone, Debug)]
pub(crate) struct StyleAppender {
    palette: [[u8; 3]; 64],
    orig_phys_font_count: usize,
    orig_xf_count: usize,
    default_font_name: String,
    default_font_twips: u16,
    implicit_default: Option<(String, u16)>,
    /// Existing/appended canonical font key -> BIFF8 logical font index (with index 4 skipped).
    font_map: HashMap<StyleFontKey, u16>,
    /// Existing explicit `FORMAT` records (id -> code).
    explicit_formats: HashMap<u16, String>,
    /// Existing/appended format code -> BIFF8 format ID.
    format_map: HashMap<String, u16>,
    next_custom_format_id: u16,
    /// Per-XF decoded `Option<CellStyle>` matching `BiffStyleBuilder::finish()`.
    decoded_xfs: Vec<Option<crate::style::CellStyle>>,
    /// Per-XF `f123Prefix` (`body[4] & 0x08 != 0` / `quotePrefix`).
    xf_quote: Vec<bool>,
    /// Per-XF `fStyle == 0` flag (only cell XFs may be assigned to cells).
    xf_is_cell: Vec<bool>,
    /// Per-XF `fLocked` bit (`body[4] & 1 != 0`).
    xf_locked: Vec<bool>,
    /// Default cell XF index (typically 15).
    default_cell_xf: u16,
    /// O(1) hash index: `hash_cell_style_with_quote(&st, quote) -> ascending cell XF indices`.
    xf_hash_index: FxHashMap<u64, Vec<u16>>,
    /// Smallest cell XF index whose decoded style is `(None, false)` (implicit default).
    first_none_cell_xf: Option<u16>,
    /// Smallest cell XF index whose decoded style is `(None, true)` (implicit default + quotePrefix).
    first_none_quoted_cell_xf: Option<u16>,
    /// O(1) cache from `Workbook::styles` `style_id` to resolved BIFF8 `ixfe`.
    style_id_cache: FxHashMap<u16, u16>,
    /// Newly appended Globals record bodies.
    new_fonts: Vec<Vec<u8>>,
    new_formats: Vec<Vec<u8>>,
    new_xfs: Vec<Vec<u8>>,
    new_xfexts: Vec<Vec<u8>>,
    /// True when Globals has no malformed `XFCRC`, so `XFExt` + valid `XFCRC` can be emitted.
    can_emit_xfext: bool,
}

fn encode_xfext_body(ixfe: u16, props: &[(u16, [u8; 3])]) -> Vec<u8> {
    let mut b = Vec::with_capacity(20 + props.len() * 20);
    // MS-XLS §2.4.355: FrtHeader (rt=0x087D, grbitFrt=0, reserved=0)
    b.extend_from_slice(&XFEXT.to_le_bytes());
    b.extend_from_slice(&[0u8; 10]);
    // reserved1(2), ixfe(2), reserved2(2), cexts(2)
    b.extend_from_slice(&0u16.to_le_bytes());
    b.extend_from_slice(&ixfe.to_le_bytes());
    b.extend_from_slice(&0u16.to_le_bytes());
    b.extend_from_slice(&(props.len() as u16).to_le_bytes());
    for &(ext_type, rgb) in props {
        // MS-XLS §2.5.108 ExtProp + §2.5.155 FullColorExt (20 bytes total)
        b.extend_from_slice(&ext_type.to_le_bytes());
        b.extend_from_slice(&20u16.to_le_bytes());
        b.extend_from_slice(&2u16.to_le_bytes()); // xclrType = XCLRTYPERGB
        b.extend_from_slice(&0i16.to_le_bytes()); // nTintShade = 0
        b.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 0xFF]);
        b.extend_from_slice(&[0u8; 8]);
    }
    b
}

#[allow(dead_code)]
impl StyleAppender {
    pub(crate) fn from_stream(data: &[u8], layout: &WorkbookLayout) -> Result<Self> {
        let mut palette = crate::xls_style::DEFAULT_PALETTE;
        let mut builder = crate::xls_style::BiffStyleBuilder::new();
        let mut explicit_formats: HashMap<u16, String> = HashMap::new();
        let mut xf_is_cell: Vec<bool> = Vec::new();
        let mut xf_locked: Vec<bool> = Vec::new();
        let mut orig_phys_font_count = 0usize;

        let mut p = 0usize;
        while p < layout.globals_eof_pos {
            let (_, id, body_range) = next_record(data, &mut p)?;
            let body = &data[body_range.clone()];
            if id == crate::xls_layout::THEME
                && let Some(pal) = crate::xls_layout::parse_biff_theme_palette(
                    data,
                    body_range.start,
                    body_range.len(),
                )
            {
                builder.set_theme_palette(pal);
            }
            builder.feed_record(id, body);
            match id {
                PALETTE if body.len() >= 2 => {
                    let ccv = usize::from(word(body, 0)?);
                    for k in 0..ccv {
                        let off = 2 + k * 4;
                        if off + 3 <= body.len() && 8 + k < palette.len() {
                            palette[8 + k] = [body[off], body[off + 1], body[off + 2]];
                        }
                    }
                }
                FONT => {
                    orig_phys_font_count += 1;
                }
                FORMAT if body.len() >= 5 => {
                    let fmt_id = word(body, 0)?;
                    let cch = usize::from(word(body, 2)?);
                    let wide = (body[4] & 1) != 0;
                    let end = (5 + cch * if wide { 2 } else { 1 }).min(body.len());
                    let s = if wide {
                        let units: Vec<u16> = body[5..end]
                            .chunks(2)
                            .map(|c| u16::from_le_bytes([c[0], *c.get(1).unwrap_or(&0)]))
                            .collect();
                        String::from_utf16_lossy(&units)
                    } else {
                        body[5..end].iter().map(|&b| char::from(b)).collect()
                    };
                    explicit_formats.insert(fmt_id, s);
                }
                XF => {
                    let flags = if body.len() >= 6 { word(body, 4)? } else { 0 };
                    xf_is_cell.push((flags & 0x0004) == 0);
                    xf_locked.push((flags & 0x0001) != 0);
                }
                _ => {}
            }
        }

        let (decoded_xfs, xf_quote, resolved_fonts) = builder.finish();
        let orig_xf_count = decoded_xfs.len();

        let (default_font_name, default_font_twips, implicit_default) =
            if orig_phys_font_count >= 4 && !resolved_fonts.is_empty() {
                let f0 = &resolved_fonts[0];
                let name = if f0.name.is_empty() {
                    "宋体".to_string()
                } else {
                    f0.name.clone()
                };
                let tw = if f0.height_twips >= 20 {
                    f0.height_twips
                } else {
                    220
                };
                (name, tw, Some((f0.norm_name.clone(), f0.height_twips)))
            } else if !resolved_fonts.is_empty() {
                let f0 = &resolved_fonts[0];
                let name = if f0.name.is_empty() {
                    "宋体".to_string()
                } else {
                    f0.name.clone()
                };
                let tw = if f0.height_twips >= 20 {
                    f0.height_twips
                } else {
                    220
                };
                (name, tw, Some((f0.norm_name.clone(), f0.height_twips)))
            } else {
                ("宋体".to_string(), 220, None)
            };

        let inserted_slot_zero =
            orig_phys_font_count < 4 && resolved_fonts.len() > orig_phys_font_count;
        let mut font_map: HashMap<StyleFontKey, u16> = HashMap::new();
        for (logical_idx, f) in resolved_fonts.iter().enumerate() {
            // Skip the synthetic duplicate slot inserted at index 4 (when >=4 fonts) or 0 (when 1-based <4).
            if orig_phys_font_count >= 4 && logical_idx == 4 {
                continue;
            }
            if inserted_slot_zero && logical_idx == 0 {
                continue;
            }
            let uls = if !f.underline {
                0
            } else {
                (if f.double_underline { 2 } else { 1 })
                    | (if f.accounting_underline { 0x20 } else { 0 })
            };
            let key = StyleFontKey {
                norm_name: f.norm_name.clone(),
                height_twips: f.height_twips,
                bold: f.bold,
                italic: f.italic,
                strikethrough: f.strikethrough,
                vert_align: f.vert_align,
                uls,
                color: f.color,
            };
            font_map.entry(key).or_insert(logical_idx as u16);
        }

        // Build format_map: first non-overridden built-ins, then explicit FORMAT records.
        // Built-in 22 is intentionally excluded so explicit "yyyy-mm-dd h:mm" emits a custom FORMAT (>= 164).
        let mut format_map: HashMap<String, u16> = HashMap::new();
        for id in [0u16, 1, 2, 3, 4, 9, 10, 11, 14, 15, 20, 21, 49] {
            if !explicit_formats.contains_key(&id)
                && let Some(code) = crate::xls_style::biff8_builtin_format(id)
            {
                format_map.entry(code.to_string()).or_insert(id);
            }
        }
        let mut explicit_sorted: Vec<(u16, &String)> =
            explicit_formats.iter().map(|(&id, s)| (id, s)).collect();
        explicit_sorted.sort_unstable_by_key(|(id, _)| *id);
        for (id, code) in explicit_sorted {
            format_map.entry(code.clone()).or_insert(id);
        }
        let next_custom_format_id = explicit_formats
            .keys()
            .copied()
            .max()
            .unwrap_or(163)
            .saturating_add(1)
            .max(164);

        let mut xf_hash_index: FxHashMap<u64, Vec<u16>> =
            FxHashMap::with_capacity_and_hasher(orig_xf_count, Default::default());
        let mut first_none_cell_xf: Option<u16> = None;
        let mut first_none_quoted_cell_xf: Option<u16> = None;
        for (i, decoded) in decoded_xfs.iter().enumerate() {
            if !xf_is_cell[i] {
                continue;
            }
            if let Ok(ixfe) = u16::try_from(i) {
                let q = xf_quote.get(i).copied().unwrap_or(false);
                match decoded {
                    Some(st) => {
                        xf_hash_index
                            .entry(hash_cell_style_with_quote(st, q))
                            .or_default()
                            .push(ixfe);
                    }
                    None if q => {
                        if first_none_quoted_cell_xf.is_none() {
                            first_none_quoted_cell_xf = Some(ixfe);
                        }
                    }
                    None => {
                        if first_none_cell_xf.is_none() {
                            first_none_cell_xf = Some(ixfe);
                        }
                    }
                }
            }
        }

        let default_cell_xf = if 15 < orig_xf_count
            && xf_is_cell[15]
            && decoded_xfs[15].is_none()
            && !xf_quote.get(15).copied().unwrap_or(false)
        {
            15
        } else if let Some(idx) = first_none_cell_xf {
            idx
        } else if 15 < orig_xf_count && xf_is_cell[15] && !xf_quote.get(15).copied().unwrap_or(false) {
            15
        } else {
            (0..orig_xf_count)
                .find(|&i| xf_is_cell[i])
                .map_or(0, |i| i as u16)
        };

        Ok(Self {
            palette,
            orig_phys_font_count,
            orig_xf_count,
            default_font_name,
            default_font_twips,
            implicit_default,
            font_map,
            explicit_formats,
            format_map,
            next_custom_format_id,
            decoded_xfs,
            xf_quote,
            xf_is_cell,
            xf_locked,
            default_cell_xf,
            xf_hash_index,
            first_none_cell_xf,
            first_none_quoted_cell_xf,
            style_id_cache: FxHashMap::default(),
            new_fonts: Vec::new(),
            new_formats: Vec::new(),
            new_xfs: Vec::new(),
            new_xfexts: Vec::new(),
            can_emit_xfext: !layout.has_any_xfcrc || layout.xfcrc_pos.is_some(),
        })
    }

    pub(crate) fn orig_xf_count(&self) -> usize {
        self.orig_xf_count
    }

    pub(crate) fn xf_count(&self) -> usize {
        self.decoded_xfs.len()
    }

    pub(crate) fn default_cell_xf(&self) -> u16 {
        self.default_cell_xf
    }

    pub(crate) fn xf_locked(&self) -> &[bool] {
        &self.xf_locked
    }

    /// A decoded implicit XF is interned as style ID 0 by finish_interned.
    /// StyleTable::new initializes that slot with the 11-point workbook default.
    pub(crate) fn projected_style(&self, ixfe: u16) -> crate::style::CellStyle {
        self.decoded_xfs
            .get(usize::from(ixfe))
            .and_then(|o| o.clone())
            .unwrap_or_else(crate::style::CellStyle::default_dark)
    }

    fn nearest_palette_index(&self, rgb: [u8; 3]) -> (u16, [u8; 3]) {
        for idx in 8..64 {
            if self.palette[idx] == rgb {
                return (idx as u16, rgb);
            }
        }
        let mut best_idx = 8usize;
        let mut best_dist = u32::MAX;
        for idx in 8..64 {
            let c = self.palette[idx];
            let dr = i32::from(c[0]) - i32::from(rgb[0]);
            let dg = i32::from(c[1]) - i32::from(rgb[1]);
            let db = i32::from(c[2]) - i32::from(rgb[2]);
            let dist = (dr * dr + dg * dg + db * db) as u32;
            if dist < best_dist {
                best_dist = dist;
                best_idx = idx;
            }
        }
        (best_idx as u16, self.palette[best_idx])
    }

    fn palette_for_font(&self, rgb: [u8; 3]) -> (u16, [u8; 3]) {
        if rgb == [0, 0, 0] {
            return (0x7FFF, [0, 0, 0]);
        }
        self.nearest_palette_index(rgb)
    }

    fn palette_for_border(&self, rgb: [u8; 3]) -> (u16, [u8; 3]) {
        if rgb == [0, 0, 0] {
            return (0x40, [0, 0, 0]);
        }
        self.nearest_palette_index(rgb)
    }

    fn palette_for_fill(&self, rgb: [u8; 3]) -> (u16, [u8; 3]) {
        if rgb == [0, 0, 0] && !self.palette[8..64].contains(&[0, 0, 0]) {
            return (0x40, [0, 0, 0]);
        }
        self.nearest_palette_index(rgb)
    }

    fn matches_implicit_default(&self, st: &crate::style::CellStyle) -> bool {
        if *st == crate::style::CellStyle::default() {
            return true;
        }
        let Some((norm_name, tw)) = &self.implicit_default else {
            return false;
        };
        let font_ok = st.font.is_empty() || crate::style::normalize_font(&st.font) == *norm_name;
        let size_ok = st.size == 0.0 || (st.size - (*tw as f32 / 20.0)).abs() < 0.01;
        font_ok
            && size_ok
            && !st.bold
            && !st.italic
            && !st.underline
            && !st.double_underline
            && !st.strikethrough
            && st.vert_align == 0
            && !st.vertical_text
            && st.rotation == 0
            && !st.hidden
            && st.color == [0, 0, 0]
            && st.halign == 0
            && st.valign == 0
            && !st.wrap
            && !st.shrink_to_fit
            && st.indent == 0
            && st.format.is_empty()
            && st.locked
            && st.fill.is_none()
            && st.fill_pattern.is_none()
            && st.diagonal.is_none()
            && st.border.iter().all(|b| b.style == 0)
    }

    fn normalize_for_match(&self, st: &crate::style::CellStyle) -> crate::style::CellStyle {
        let mut out = st.clone();
        if out.font.is_empty() {
            out.font = crate::style::normalize_font(&self.default_font_name);
        } else {
            out.font = crate::style::normalize_font(&out.font);
        }
        let twips = if out.size > 0.0 {
            (out.size * 20.0).round().clamp(20.0, 8191.0) as u16
        } else {
            self.default_font_twips
        };
        out.size = (twips as f32 / 20.0 * 4.0).round() / 4.0;
        if !out.underline {
            out.double_underline = false;
            out.accounting_underline = false;
        }
        if out.vertical_text {
            out.rotation = 0;
        } else {
            out.rotation = out.rotation.clamp(-90, 90);
        }
        out.indent = out.indent.min(15);
        out.halign = out.halign.min(5);
        out.valign = out.valign.min(3);
        out.vert_align = out.vert_align.min(2);
        for b in &mut out.border {
            if b.style == 0 {
                b.color = [0, 0, 0];
            } else {
                b.style = crate::xls_style::map_border(biff_border_code(b.style));
            }
        }
        if let Some(d) = &mut out.diagonal {
            let code = biff_border_code(crate::style::Border::from_ooxml_name(&d.style));
            if (!d.up && !d.down) || code == 0 {
                out.diagonal = None;
            } else {
                d.style = crate::style::Border::ooxml_name(crate::xls_style::map_border(code)).into();
                d.color_theme = None;
            }
        }
        if let Some(fp) = &mut out.fill_pattern {
            if fp.biff_fls() == 0 {
                out.fill_pattern = None;
            }
        }
        out
    }

    fn find_matching_cell_xf(&self, target: &crate::style::CellStyle, quote_prefix: bool) -> Option<u16> {
        let h = hash_cell_style_with_quote(target, quote_prefix);
        let bucket = self.xf_hash_index.get(&h)?;
        for &ixfe in bucket {
            let idx = usize::from(ixfe);
            if self.xf_quote.get(idx).copied().unwrap_or(false) == quote_prefix
                && self.decoded_xfs[idx].as_ref() == Some(target)
            {
                return Some(ixfe);
            }
        }
        None
    }

    fn resolve_or_append_format(&mut self, code: &str) -> Result<u16> {
        if let Some(&id) = self.format_map.get(code) {
            return Ok(id);
        }
        if let Some(id) = safe_builtin_format_id(code)
            && !self.explicit_formats.contains_key(&id)
        {
            self.format_map.insert(code.to_string(), id);
            return Ok(id);
        }
        let id = self.next_custom_format_id;
        ensure!(id < u16::MAX, "自定义数字格式编号超出 BIFF8 u16 上限");
        ensure!(
            self.explicit_formats.keys().filter(|&&id| id >= 164).count()
                < crate::xls_style::MAX_CUSTOM_FORMATS,
            "工作簿的自定义数字格式已达到 .xls 上限 {} 种，再新增会让 Excel 丢失格式或打不开文件。请改用已有格式，或另存为 .xlsx",
            crate::xls_style::MAX_CUSTOM_FORMATS
        );
        self.next_custom_format_id = id + 1;
        let body = encode_format_body(id, code)?;
        self.new_formats.push(body);
        self.explicit_formats.insert(id, code.to_string());
        self.format_map.insert(code.to_string(), id);
        Ok(id)
    }

    fn resolve_or_append_font(&mut self, st: &crate::style::CellStyle) -> Result<(u16, [u8; 3])> {
        let raw_name = if st.font.is_empty() {
            self.default_font_name.clone()
        } else {
            st.font.clone()
        };
        let norm_name = crate::style::normalize_font(&raw_name);
        let height_twips = if st.size > 0.0 {
            (st.size * 20.0).round().clamp(20.0, 8191.0) as u16
        } else {
            self.default_font_twips
        };
        let uls = if !st.underline {
            0
        } else {
            (if st.double_underline { 2 } else { 1 })
                | (if st.accounting_underline { 0x20 } else { 0 })
        };
        let (icv, quant_color) = self.palette_for_font(st.color);
        let key = StyleFontKey {
            norm_name,
            height_twips,
            bold: st.bold,
            italic: st.italic,
            strikethrough: st.strikethrough,
            vert_align: st.vert_align.min(2),
            uls,
            color: quant_color,
        };
        if let Some(&existing) = self.font_map.get(&key) {
            return Ok((existing, quant_color));
        }
        ensure!(
            self.orig_phys_font_count >= 4,
            "原工作簿字体表少于 4 条，无法安全追加新 BIFF8 FONT 记录"
        );
        let phys_idx = self.orig_phys_font_count + self.new_fonts.len();
        // MS-XLS §2.4.122: font index 4 is reserved and skipped.
        let logical_idx = if phys_idx < 4 { phys_idx } else { phys_idx + 1 };
        ensure!(
            logical_idx <= MAX_BIFF8_FONT_INDEX,
            "工作簿字体数量超出 .xls 上限 {MAX_BIFF8_FONT_INDEX}"
        );
        let body = encode_font_body(
            &raw_name,
            height_twips,
            st.bold,
            st.italic,
            st.strikethrough,
            key.vert_align,
            uls,
            icv,
        )?;
        self.new_fonts.push(body);
        self.font_map.insert(key, logical_idx as u16);
        Ok((logical_idx as u16, quant_color))
    }

    /// Cached O(1) resolution for a `StyleTable` style ID.
    pub(crate) fn resolve_or_append_style_id(
        &mut self,
        styles: &crate::style::StyleTable,
        style_id: u16,
    ) -> Result<u16> {
        if let Some(&ixfe) = self.style_id_cache.get(&style_id) {
            return Ok(ixfe);
        }
        let ixfe =
            self.resolve_or_append_with_quote(styles.get(style_id), styles.quote_of(style_id))?;
        self.style_id_cache.insert(style_id, ixfe);
        Ok(ixfe)
    }

    /// Resolve `style` to an existing matching cell `ixfe`, or append minimal new
    /// `FORMAT` / `FONT` / `XF` records and return the new `ixfe`.
    pub(crate) fn resolve_or_append(&mut self, style: &crate::style::CellStyle) -> Result<u16> {
        self.resolve_or_append_with_quote(style, false)
    }

    pub(crate) fn resolve_or_append_with_quote(
        &mut self,
        style: &crate::style::CellStyle,
        quote_prefix: bool,
    ) -> Result<u16> {
        if self.matches_implicit_default(style) {
            if !quote_prefix {
                if self.decoded_xfs.get(usize::from(self.default_cell_xf)) == Some(&None)
                    && !self
                        .xf_quote
                        .get(usize::from(self.default_cell_xf))
                        .copied()
                        .unwrap_or(false)
                {
                    return Ok(self.default_cell_xf);
                }
                if let Some(idx) = self.first_none_cell_xf {
                    return Ok(idx);
                }
            } else if let Some(idx) = self.first_none_quoted_cell_xf {
                return Ok(idx);
            }
        }

        // First try exact match (including existing XFExt true-color XFs).
        let norm = self.normalize_for_match(style);
        if let Some(ixfe) = self.find_matching_cell_xf(&norm, quote_prefix) {
            return Ok(ixfe);
        }

        // Quantize colors against the workbook's fixed 56-color palette (without mutating PALETTE)
        // and check again before allocating any new records.
        let mut quant = norm.clone();
        let (_, font_rgb) = self.palette_for_font(quant.color);
        quant.color = font_rgb;
        let fill_resolved = quant.fill.map(|rgb| self.palette_for_fill(rgb));
        quant.fill = fill_resolved.map(|(_, rgb)| rgb);
        // Matching, roundtrip verification and encoding must use the same palette projection.
        let pattern_fore = quant.fill_pattern.as_mut().map(|fp| {
            let (icv, rgb) = self.palette_for_border(fp.fg);
            fp.fg = rgb;
            icv
        });
        let mut border_codes = [0u8; 4];
        let mut border_icvs = [0x40u16; 4];
        for k in 0..4 {
            let code = biff_border_code(quant.border[k].style);
            border_codes[k] = code;
            if code != 0 {
                let (icv, rgb) = self.palette_for_border(quant.border[k].color);
                border_icvs[k] = icv;
                quant.border[k].color = rgb;
            }
        }
        let diag_encoded = if let Some(d) = &mut quant.diagonal {
            let code = biff_border_code(crate::style::Border::from_ooxml_name(&d.style));
            let flags = u8::from(d.down) | (u8::from(d.up) << 1);
            if code != 0 && flags != 0 {
                let (icv, rgb) = self.palette_for_border(d.color);
                d.color = rgb;
                (flags, code, icv)
            } else {
                (0, 0, 0)
            }
        } else {
            (0, 0, 0)
        };

        let mut ext_props: Vec<(u16, [u8; 3])> = Vec::new();
        if let Some(fp) = &norm.fill_pattern {
            if let Some(q_fp) = &quant.fill_pattern
                && fp.fg != q_fp.fg
            {
                ext_props.push((4, fp.fg));
            }
            if let (Some(bg), Some(q_bg)) = (norm.fill, quant.fill)
                && bg != q_bg
            {
                ext_props.push((5, bg));
            }
        } else if let (Some(bg), Some(q_bg)) = (norm.fill, quant.fill)
            && bg != q_bg
        {
            ext_props.push((4, bg));
        }
        const BORDER_EXT_TYPES: [u16; 4] = [9, 10, 7, 8];
        for k in 0..4 {
            if border_codes[k] != 0 && norm.border[k].color != quant.border[k].color {
                ext_props.push((BORDER_EXT_TYPES[k], norm.border[k].color));
            }
        }
        if diag_encoded.0 != 0
            && diag_encoded.1 != 0
            && let (Some(nd), Some(qd)) = (&norm.diagonal, &quant.diagonal)
            && nd.color != qd.color
        {
            ext_props.push((11, nd.color));
        }
        if norm.color != quant.color {
            ext_props.push((13, norm.color));
        }

        let emit_xfext = self.can_emit_xfext && !ext_props.is_empty();
        if !emit_xfext {
            if self.matches_implicit_default(&quant) {
                if !quote_prefix
                    && let Some(idx) = self.first_none_cell_xf
                {
                    return Ok(idx);
                }
                if quote_prefix
                    && let Some(idx) = self.first_none_quoted_cell_xf
                {
                    return Ok(idx);
                }
            }
            if let Some(ixfe) = self.find_matching_cell_xf(&quant, quote_prefix) {
                return Ok(ixfe);
            }
        }

        // Append minimal new FORMAT / FONT / XF (and optional XFExt) records.
        ensure!(
            self.decoded_xfs.len() < MAX_BIFF8_XFS,
            "工作簿样式数量已达 .xls 上限 {MAX_BIFF8_XFS}，无法追加新样式"
        );
        let ifmt = self.resolve_or_append_format(&quant.format)?;
        let (ifnt, _) = self.resolve_or_append_font(style)?;

        let mut b = [0u8; 20];
        b[0..2].copy_from_slice(&ifnt.to_le_bytes());
        b[2..4].copy_from_slice(&ifmt.to_le_bytes());
        let prot = u16::from(quant.locked)
            | (u16::from(quant.hidden) << 1)
            | (u16::from(quote_prefix) << 3);
        b[4..6].copy_from_slice(&prot.to_le_bytes());
        let biff_halign = match quant.halign {
            4 => 6,
            5 => 7,
            o => o.min(7),
        };
        let biff_valign = match quant.valign {
            1 => 0,
            2 => 1,
            _ => 2,
        };
        b[6] = (biff_halign & 7) | (u8::from(quant.wrap) << 3) | (biff_valign << 4);
        b[7] = if quant.vertical_text {
            255
        } else if quant.rotation < 0 {
            (90 - quant.rotation.clamp(-90, 0)) as u8
        } else {
            quant.rotation.min(90) as u8
        };
        b[8] = quant.indent.min(15) | (u8::from(quant.shrink_to_fit) << 4);
        let (biff_fls, fill_fore, fill_back) = if let (Some(fp), Some(fg_icv)) = (quant.fill_pattern, pattern_fore) {
            let bg_icv = fill_resolved.map_or(0x41u16, |(icv, _)| icv);
            (fp.biff_fls(), fg_icv, bg_icv)
        } else if let Some((icv, _)) = fill_resolved {
            (1u8, icv, 0x41u16)
        } else {
            (0u8, 0x40u16, 0x41u16)
        };
        let has_biff_fill = biff_fls != 0;
        // CRITICAL: xls_style.rs only decodes valign when bit 0x10 (fAtrAlc) is set!
        b[9] = 0x04
            | 0x08
            | (if quant.valign != 0 { 0x10 } else { 0 })
            | 0x20
            | (if has_biff_fill { 0x40 } else { 0 })
            | (if !quant.locked || quant.hidden || quote_prefix { 0x80 } else { 0 });

        let [left, right, top, bottom] = border_codes.map(u32::from);
        let [lc, rc, tc, bc] = border_icvs.map(u32::from);
        let (diag_flags, diag_kind, diag_icv) = diag_encoded;
        let edges = left
            | (right << 4)
            | (top << 8)
            | (bottom << 12)
            | (lc << 16)
            | (rc << 23)
            | (u32::from(diag_flags) << 30);
        let border_fill = tc
            | (bc << 7)
            | (u32::from(diag_icv) << 14)
            | (u32::from(diag_kind) << 21)
            // fHasXFExt: Excel ignores the exact colours of a cell XF without it.
            | (u32::from(emit_xfext) << 25)
            | (u32::from(biff_fls & 0x3F) << 26);
        b[10..14].copy_from_slice(&edges.to_le_bytes());
        b[14..18].copy_from_slice(&border_fill.to_le_bytes());
        let fill_colors = (fill_fore & 0x007F) | ((fill_back & 0x007F) << 7);
        b[18..20].copy_from_slice(&fill_colors.to_le_bytes());

        let new_ixfe = u16::try_from(self.decoded_xfs.len()).context("XF 索引超出 u16")?;
        self.new_xfs.push(b.to_vec());
        if emit_xfext {
            self.new_xfexts.push(encode_xfext_body(new_ixfe, &ext_props));
        }
        let effective = if emit_xfext { norm } else { quant };
        self.xf_is_cell.push(true);
        self.xf_locked.push(effective.locked);
        self.xf_quote.push(quote_prefix);
        let decoded = if self.matches_implicit_default(&effective) {
            if quote_prefix {
                if self.first_none_quoted_cell_xf.is_none() {
                    self.first_none_quoted_cell_xf = Some(new_ixfe);
                }
            } else if self.first_none_cell_xf.is_none() {
                self.first_none_cell_xf = Some(new_ixfe);
            }
            None
        } else {
            self.xf_hash_index
                .entry(hash_cell_style_with_quote(&effective, quote_prefix))
                .or_default()
                .push(new_ixfe);
            Some(effective)
        };
        self.decoded_xfs.push(decoded);
        Ok(new_ixfe)
    }

    pub(crate) fn apply_to_globals_append(&self, append: &mut GlobalsAppend) {
        append.new_fonts.extend(self.new_fonts.iter().cloned());
        append.new_formats.extend(self.new_formats.iter().cloned());
        append.new_xfs.extend(self.new_xfs.iter().cloned());
        append.new_xfexts.extend(self.new_xfexts.iter().cloned());
    }
}

// ============================================================================
// Incremental Globals Formula Context Appender (SUPBOOK / EXTERNSHEET / NAME)
// ============================================================================

/// Reject Excel 365 dynamic-array / lambda functions and unsafe XLM/external-call functions
/// that cannot be safely stored in BIFF8 `.xls` without breaking evaluation or security.
fn validate_biff8_formula_ast(node: &crate::formula::Node) -> Result<()> {
    use crate::formula::Node;
    match node {
        Node::Empty
        | Node::Name(_)
        | Node::Number(_)
        | Node::Text(_)
        | Node::Bool(_)
        | Node::Err(_)
        | Node::Ref(_)
        | Node::Range(_, _)
        | Node::Array(_, _, _) => Ok(()),
        Node::Spill(_) => bail!("动态数组溢出引用 A1# 不能写入 .xls 原包"),
        Node::Implicit(inner) => validate_biff8_formula_ast(inner),
        Node::ScopedName { .. } => bail!("作用域限定名称暂不支持写入 .xls 原包"),
        Node::DynRange(a, b) | Node::Intersect(a, b) | Node::Binary(_, a, b) => {
            validate_biff8_formula_ast(a)?;
            validate_biff8_formula_ast(b)
        }
        Node::Unary(_, a) | Node::Percent(a) => validate_biff8_formula_ast(a),
        Node::Union(items) => {
            for item in items {
                validate_biff8_formula_ast(item)?;
            }
            Ok(())
        }
        Node::Func(name, args) => {
            let upper = name.to_ascii_uppercase();
            let bare = upper
                .strip_prefix("_XLFN._XLWS.")
                .or_else(|| upper.strip_prefix("_XLFN."))
                .unwrap_or(&upper);
            if matches!(
                bare,
                "LAMBDA"
                    | "LET"
                    | "FILTER"
                    | "SORT"
                    | "SORTBY"
                    | "UNIQUE"
                    | "SEQUENCE"
                    | "RANDARRAY"
                    | "MAP"
                    | "REDUCE"
                    | "SCAN"
                    | "BYROW"
                    | "BYCOL"
                    | "MAKEARRAY"
                    | "ISOMITTED"
                    | "VSTACK"
                    | "HSTACK"
                    | "TOCOL"
                    | "TOROW"
                    | "TAKE"
                    | "DROP"
                    | "CHOOSEROWS"
                    | "CHOOSECOLS"
                    | "WRAPROWS"
                    | "WRAPCOLS"
                    | "EXPAND"
                    | "TEXTSPLIT"
                    | "GROUPBY"
                    | "PIVOTBY"
                    | "IMAGE"
                    | "CALL"
                    | "REGISTER"
                    | "REGISTER.ID"
                    | "EXEC"
                    | "WEBSERVICE"
                    | "RTD"
                    | "SQL.REQUEST"
                    | "RUN"
                    | "EVALUATE"
            ) {
                bail!("BIFF8 (.xls) 原包不支持现代动态数组或外部调用函数 {bare}()");
            }
            for a in args {
                validate_biff8_formula_ast(a)?;
            }
            Ok(())
        }
    }
}

/// Remap 1-based `PtgName` (`0x23 | 0x43 | 0x63`) indices inside compiled `rgce`.
fn remap_ptg_names(rgce: &mut [u8], remap: &HashMap<u16, u16>) -> Result<()> {
    if remap.is_empty() {
        return Ok(());
    }
    let mut pos = 0usize;
    while pos < rgce.len() {
        let len = ptg_token_len(&rgce[pos..])?;
        let ptg = rgce[pos];
        if matches!(ptg, 0x23 | 0x43 | 0x63) {
            let old_idx = word(rgce, pos + 1)?;
            if let Some(&new_idx) = remap.get(&old_idx) {
                rgce[pos + 1..pos + 3].copy_from_slice(&new_idx.to_le_bytes());
            }
        }
        pos += len;
    }
    Ok(())
}

/// Incremental Globals formula context builder.
///
/// Parses the workbook's existing `SUPBOOK` / `EXTERNSHEET` / `NAME` records and compiles
/// modified worksheet formulas against the exact existing index space. When a formula references
/// another worksheet (or an existing external workbook's sheet) not yet in `EXTERNSHEET`, or
/// uses a supported Excel 2007+ `_xlfn.*` function (`IFERROR`, `SUMIFS`, `COUNTIFS`, `XLOOKUP`,
/// etc.), appends only the minimal new `SUPBOOK` / `EXTERNSHEET` / `NAME` entries without shifting
/// any pre-existing index.
#[derive(Clone, Debug)]
pub(crate) struct FormulaGlobalsAppender {
    bof_sheet_names: Vec<String>,
    supbooks: Vec<crate::xls_formula::DecodedSupBook>,
    self_supbook_idx: Option<u16>,
    addin_supbook_idx: Option<u16>,
    orig_extern_count: usize,
    all_extern_sheets: Vec<crate::xls_formula::DecodedExternSheet>,
    all_names: Vec<crate::xls_formula::DecodedName>,
    orig_name_spans: Vec<Range<usize>>,
    orig_name_bodies: Vec<Vec<u8>>,
    patched_names: HashMap<usize, Option<Vec<u8>>>,
    new_supbooks: Vec<Vec<u8>>,
    new_names: Vec<Vec<u8>>,
}

fn rgce_references_ptg_name_above(globals: &FormulaGlobalsAppender, rgce: &[u8], min_1based_excl: u16) -> Result<bool> {
    let mut pos = 0usize;
    while pos < rgce.len() {
        let len = ptg_token_len(&rgce[pos..])?;
        let ptg = rgce[pos];
        let index = match ptg {
            0x23 | 0x43 | 0x63 => Some(word(rgce, pos + 1)?),
            0x39 | 0x59 | 0x79 => {
                let xti = usize::from(word(rgce, pos + 1)?);
                let Some(book) = globals.all_extern_sheets.get(xti)
                    .and_then(|xti| globals.supbooks.get(usize::from(xti.supbook)))
                else { return Ok(true); };
                match book {
                    crate::xls_formula::DecodedSupBook::SelfBook => Some(word(rgce, pos + 3)?),
                    crate::xls_formula::DecodedSupBook::External { .. }
                    | crate::xls_formula::DecodedSupBook::AddIn => None,
                    _ => return Ok(true),
                }
            }
            _ => None,
        };
        if index.is_some_and(|idx| idx > min_1based_excl) {
            return Ok(true);
        }
        pos += len;
    }
    Ok(false)
}

fn stream_may_reference_ptg_name_above(
    globals: &FormulaGlobalsAppender,
    data: &[u8],
    layout: &WorkbookLayout,
    deleted_indices: &HashSet<usize>,
    min_1based_excl: u16,
) -> Result<bool> {
    for (idx, body) in globals.orig_name_bodies.iter().enumerate() {
        if deleted_indices.contains(&idx) || body.len() < 15 {
            continue;
        }
        let cch = usize::from(body[3]);
        let cce = usize::from(word(body, 4)?);
        if cce == 0 {
            continue;
        }
        let wide = (body[14] & 1) != 0;
        let rgce_start = 15 + cch * if wide { 2 } else { 1 };
        let Some(rgce) = body.get(rgce_start..rgce_start + cce) else {
            return Ok(true);
        };
        if rgce_references_ptg_name_above(globals, rgce, min_1based_excl)? {
            return Ok(true);
        }
    }
    for sub in &layout.substreams {
        if sub.dt != 0 {
            return Ok(true);
        }
        let mut p = sub.range.start;
        let mut depth = 0usize;
        while p < sub.range.end {
            let (_, id, br) = next_record(data, &mut p)?;
            let body = &data[br];
            if id == BOF {
                depth += 1;
                // A worksheet may contain BIFF8 chart substreams (BOF type 0x20).
                // Only these have a known link layout. Other nested objects remain opaque.
                if depth > 1 && (depth != 2 || body.len() < 4
                    || word(body, 0)? != 0x0600 || word(body, 2)? != 0x0020)
                {
                    return Ok(true);
                }
                continue;
            }
            if id == EOF {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    break;
                }
                continue;
            }
            match id {
                // BRAI (chart source link). A worksheet link carries a formula
                // at offset 8, whereas automatic and literal sources carry none.
                0x1051 => {
                    if depth != 2 || body.len() < 8 || body[0] > 3 {
                        return Ok(true);
                    }
                    let cce = usize::from(word(body, 6)?);
                    match body[1] {
                        0 | 1 if cce == 0 && body.len() == 8 => {}
                        2 if cce > 0 && body.len() == 8 + cce => {
                            if rgce_references_ptg_name_above(globals, &body[8..], min_1based_excl)? {
                                return Ok(true);
                            }
                        }
                        _ => return Ok(true),
                    }
                }
                // FORMULA (0x0006): cce at 20..22, rgce at 22..22+cce
                0x0006 => {
                    if body.len() < 22 {
                        return Ok(true);
                    }
                    let cce = usize::from(word(body, 20)?);
                    let Some(rgce) = body.get(22..22 + cce) else {
                        return Ok(true);
                    };
                    if rgce_references_ptg_name_above(globals, rgce, min_1based_excl)? {
                        return Ok(true);
                    }
                }
                // SHRFMLA (0x04BC): cce at 8..10, rgce at 10..10+cce
                0x04BC => {
                    if body.len() < 10 {
                        return Ok(true);
                    }
                    let cce = usize::from(word(body, 8)?);
                    let Some(rgce) = body.get(10..10 + cce) else {
                        return Ok(true);
                    };
                    if rgce_references_ptg_name_above(globals, rgce, min_1based_excl)? {
                        return Ok(true);
                    }
                }
                // ARRAY (0x0221): cce at 12..14, rgce at 14..14+cce
                0x0221 => {
                    if body.len() < 14 {
                        return Ok(true);
                    }
                    let cce = usize::from(word(body, 12)?);
                    let Some(rgce) = body.get(14..14 + cce) else {
                        return Ok(true);
                    };
                    if rgce_references_ptg_name_above(globals, rgce, min_1based_excl)? {
                        return Ok(true);
                    }
                }
                0x01B1 | 0x087A | 0x01BE => {
                    if crate::biff8_structural::any_rule_formula(id, body, |rgce| {
                        rgce_references_ptg_name_above(globals, rgce, min_1based_excl)
                    }).context("移除自动筛选前无法核实条件格式或数据验证的名称引用")? {
                        return Ok(true);
                    }
                }
                _ => {}
            }
        }
    }
    Ok(false)
}

#[allow(dead_code)]
impl FormulaGlobalsAppender {
    pub(crate) fn from_stream(data: &[u8], layout: &WorkbookLayout) -> Result<Self> {
        use crate::xls_formula::{
            DecodedExternSheet, DecodedName, DecodedSupBook, parse_externsheet, parse_name_record,
            parse_supbook,
        };
        let mut supbooks: Vec<DecodedSupBook> = Vec::new();
        let mut all_extern_sheets: Vec<DecodedExternSheet> = Vec::new();
        let mut all_names: Vec<DecodedName> = Vec::new();
        let mut orig_name_spans: Vec<Range<usize>> = Vec::new();
        let mut orig_name_bodies: Vec<Vec<u8>> = Vec::new();

        let mut p = 0usize;
        while p < layout.globals_eof_pos {
            let (rec_start, id, body_range) = next_record(data, &mut p)?;
            let body = &data[body_range];
            match id {
                SUPBOOK => {
                    let mut owned: Option<Vec<u8>> = None;
                    let mut tail = p;
                    while tail + 4 <= layout.globals_eof_pos && word(data, tail)? == CONTINUE {
                        let (_, _, cr) = next_record(data, &mut tail)?;
                        owned
                            .get_or_insert_with(|| body.to_vec())
                            .extend_from_slice(&data[cr]);
                    }
                    p = tail;
                    supbooks.push(parse_supbook(owned.as_deref().unwrap_or(body)));
                }
                EXTERNSHEET => {
                    let mut owned: Option<Vec<u8>> = None;
                    let mut tail = p;
                    while tail + 4 <= layout.globals_eof_pos && word(data, tail)? == CONTINUE {
                        let (_, _, cr) = next_record(data, &mut tail)?;
                        owned
                            .get_or_insert_with(|| body.to_vec())
                            .extend_from_slice(&data[cr]);
                    }
                    p = tail;
                    parse_externsheet(owned.as_deref().unwrap_or(body), &mut all_extern_sheets);
                }
                NAME_REC => {
                    let mut owned: Option<Vec<u8>> = None;
                    let mut tail = p;
                    while tail + 4 <= layout.globals_eof_pos && word(data, tail)? == CONTINUE {
                        let (_, _, cr) = next_record(data, &mut tail)?;
                        owned
                            .get_or_insert_with(|| body.to_vec())
                            .extend_from_slice(&data[cr]);
                    }
                    p = tail;
                    let full_body = owned.unwrap_or_else(|| body.to_vec());
                    let dn = parse_name_record(&full_body).unwrap_or(DecodedName {
                        name: String::new(),
                        is_builtin: false,
                        scope_sheet: 0,
                    });
                    all_names.push(dn);
                    orig_name_spans.push(rec_start..tail);
                    orig_name_bodies.push(full_body);
                }
                _ => {}
            }
        }

        let self_supbook_idx = supbooks
            .iter()
            .position(|sb| matches!(sb, DecodedSupBook::SelfBook))
            .map(|i| i as u16);
        let addin_supbook_idx = supbooks
            .iter()
            .position(|sb| matches!(sb, DecodedSupBook::AddIn))
            .map(|i| i as u16);
        let orig_extern_count = all_extern_sheets.len();

        Ok(Self {
            bof_sheet_names: layout.bof_sheet_names.clone(),
            supbooks,
            self_supbook_idx,
            addin_supbook_idx,
            orig_extern_count,
            all_extern_sheets,
            all_names,
            orig_name_spans,
            orig_name_bodies,
            patched_names: HashMap::new(),
            new_supbooks: Vec::new(),
            new_names: Vec::new(),
        })
    }

    /// Ensure the workbook has a self-workbook `SUPBOOK (0x0401)` and an `EXTERNSHEET (0x0017)`
    /// XTI entry targeting `(bof_idx, bof_idx)`, returning its 0-based `ixti`.
    pub(crate) fn ensure_self_sheet_xti(&mut self, bof_idx: usize) -> Result<u16> {
        use crate::xls_formula::{DecodedExternSheet, DecodedSupBook};
        let sheet_i16 = i16::try_from(bof_idx).context("工作表序号超出 i16")?;
        let self_sup = match self.self_supbook_idx {
            Some(idx) => idx,
            None => {
                let idx = u16::try_from(self.supbooks.len()).context("SUPBOOK 数量超出 u16")?;
                let ctab =
                    u16::try_from(self.bof_sheet_names.len()).context("工作表数量超出 u16")?;
                let mut body = Vec::with_capacity(4);
                body.extend_from_slice(&ctab.to_le_bytes());
                body.extend_from_slice(&0x0401u16.to_le_bytes());
                self.supbooks.push(DecodedSupBook::SelfBook);
                self.new_supbooks.push(body);
                self.self_supbook_idx = Some(idx);
                idx
            }
        };
        if let Some(pos) = self.all_extern_sheets.iter().position(|x| {
            x.supbook == self_sup && x.first_sheet == sheet_i16 && x.last_sheet == sheet_i16
        }) {
            return u16::try_from(pos).context("EXTERNSHEET 索引超出 u16");
        }
        let pos = self.all_extern_sheets.len();
        ensure!(
            pos < usize::from(u16::MAX),
            "EXTERNSHEET 表项超出 BIFF8 u16 上限"
        );
        self.all_extern_sheets.push(DecodedExternSheet {
            supbook: self_sup,
            first_sheet: sheet_i16,
            last_sheet: sheet_i16,
        });
        Ok(pos as u16)
    }

    /// Stage Globals `_FilterDatabase` (`NAME 0x0018`, `code = 0x0D`) removals and in-place
    /// updates BEFORE compiling modified worksheet formulas.
    ///
    /// - Existing modeled `_FilterDatabase` records for `Some(range)` are replaced in-place
    ///   (zero `PtgName` index shift anywhere in the workbook).
    /// - Existing modeled `_FilterDatabase` records for `None` are validated for `PtgName`
    ///   index stability and spliced out (popping trailing slots from `all_names` so any
    ///   subsequent `_xlfn.*` appends receive exact post-deletion 1-based indices).
    /// - Brand-new `(bof_idx, range)` additions (for sheets without an existing `_FilterDatabase`)
    ///   are returned so the caller can append them AFTER `compile_formula` via
    ///   [`Self::append_new_filter_database`].
    pub(crate) fn stage_filter_database_edits_before_formulas(
        &mut self,
        data: &[u8],
        layout: &WorkbookLayout,
        updates: &[(usize, Option<(u32, u32, u32, u32)>)],
    ) -> Result<Vec<(usize, (u32, u32, u32, u32))>> {
        use crate::xls_autofilter::is_modeled_filter_database_name;
        use crate::xls_print_names::{
            BIFF8_MAX_COL, BIFF8_MAX_ROW, BUILTIN_FILTER_DATABASE, BuiltinNameKind,
            encode_area3d_ptg, encode_builtin_name_body, inspect_builtin_name_kind,
        };

        if updates.is_empty() {
            return Ok(Vec::new());
        }

        let mut pending_adds: Vec<(usize, (u32, u32, u32, u32))> = Vec::new();
        let mut planned_removals: Vec<usize> = Vec::new();
        let mut planned_replacements: Vec<(usize, usize, (u32, u32, u32, u32))> = Vec::new();

        for &(bof_idx, range_opt) in updates {
            let want_itab = u16::try_from(bof_idx + 1).context("工作表序号超出 u16")?;
            let matches: Vec<usize> = self
                .orig_name_bodies
                .iter()
                .enumerate()
                .filter_map(|(k, body)| match inspect_builtin_name_kind(body) {
                    Some((BuiltinNameKind::FilterDatabase, itab, _)) if itab == want_itab => {
                        Some(k)
                    }
                    _ => None,
                })
                .collect();
            ensure!(
                matches.len() <= 1,
                "工作簿包含重复的 _FilterDatabase 定义，无法安全原包改写自动筛选，请另存为 .xlsx"
            );
            if let Some(&k) = matches.first() {
                ensure!(
                    is_modeled_filter_database_name(&self.orig_name_bodies[k]),
                    "工作簿包含未建模的 _FilterDatabase 定义，无法安全原包改写自动筛选，请另存为 .xlsx"
                );
                match range_opt {
                    Some(range) => {
                        let (r1, c1, r2, c2) = range;
                        ensure!(
                            r1 <= r2 && c1 <= c2 && r2 <= BIFF8_MAX_ROW && c2 <= BIFF8_MAX_COL,
                            "自动筛选区域超出 BIFF8 65536 行 / 256 列上限，请另存为 .xlsx"
                        );
                        planned_replacements.push((k, bof_idx, range));
                    }
                    None => {
                        planned_removals.push(k);
                    }
                }
            } else if let Some(range) = range_opt {
                let (r1, c1, r2, c2) = range;
                ensure!(
                    r1 <= r2 && c1 <= c2 && r2 <= BIFF8_MAX_ROW && c2 <= BIFF8_MAX_COL,
                    "自动筛选区域超出 BIFF8 65536 行 / 256 列上限，请另存为 .xlsx"
                );
                pending_adds.push((bof_idx, range));
            }
        }

        // Validate NAME index stability before committing any deletions.
        if !planned_removals.is_empty() {
            let del_set: HashSet<usize> = planned_removals.iter().copied().collect();
            let min_del = *planned_removals.iter().min().unwrap();
            let surviving_after: Vec<usize> = ((min_del + 1)..self.orig_name_bodies.len())
                .filter(|j| !del_set.contains(j))
                .collect();
            if !surviving_after.is_empty() {
                // Only allow deleting a non-trailing `_FilterDatabase` when EVERY surviving
                // NAME after it is a built-in (`_FilterDatabase`/`Print_Area`/`Print_Titles`)
                // AND no PtgName tokens reference a removed or shifted index.
                for &j in &surviving_after {
                    ensure!(
                        inspect_builtin_name_kind(&self.orig_name_bodies[j]).is_some(),
                        "工作簿在自动筛选名称之后包含其他定义名称，移除该自动筛选会偏移公式名称索引，请另存为 .xlsx"
                    );
                }
            }
            // A one-based name token equal to min_del+1 refers to the
            // *deleted* slot. Even a trailing slot may be reused by a
            // future-function stub compiled later in this same save.
            ensure!(
                !stream_may_reference_ptg_name_above(
                    self, data, layout, &del_set, u16::try_from(min_del)?,
                )?,
                "工作簿中的公式可能引用将移除或重排的自动筛选名称，请保留该筛选或另存为 .xlsx"
            );

            // Apply removals and shrink `self.all_names` in exact post-deletion order so any
            // subsequent `compile_formula` `_xlfn.*` stubs receive valid 1-based NAME indices.
            for &k in &planned_removals {
                self.patched_names.insert(k, None);
            }
            let mut compacted = Vec::with_capacity(self.all_names.len() - del_set.len());
            for (idx, dn) in self.all_names.iter().enumerate() {
                if !del_set.contains(&idx) {
                    compacted.push(dn.clone());
                }
            }
            self.all_names = compacted;
        }

        // Commit in-place `_FilterDatabase` replacements.
        for (k, bof_idx, (r1, c1, r2, c2)) in planned_replacements {
            let ixti = self.ensure_self_sheet_xti(bof_idx)?;
            let rgce = encode_area3d_ptg(ixti, r1 as u16, r2 as u16, c1 as u16, c2 as u16);
            let body = encode_builtin_name_body(
                0x0021,
                (bof_idx + 1) as u16,
                BUILTIN_FILTER_DATABASE,
                &rgce,
            );
            self.patched_names.insert(k, Some(body));
        }

        Ok(pending_adds)
    }

    /// Append a brand-new `_FilterDatabase` (`NAME 0x0018`, `code = 0x0D`) at the end of Globals
    /// `NAME` records (called AFTER `compile_formula` so formula `PtgName` indices are never shifted).
    pub(crate) fn append_new_filter_database(
        &mut self,
        bof_idx: usize,
        range: (u32, u32, u32, u32),
    ) -> Result<()> {
        use crate::xls_formula::DecodedName;
        use crate::xls_print_names::{
            BIFF8_MAX_COL, BIFF8_MAX_ROW, BUILTIN_FILTER_DATABASE, encode_area3d_ptg,
            encode_builtin_name_body,
        };
        let (r1, c1, r2, c2) = range;
        ensure!(
            r1 <= r2 && c1 <= c2 && r2 <= BIFF8_MAX_ROW && c2 <= BIFF8_MAX_COL,
            "自动筛选区域超出 BIFF8 65536 行 / 256 列上限，请另存为 .xlsx"
        );
        ensure!(
            self.all_names.len() < usize::from(u16::MAX),
            "NAME 数量超出 BIFF8 u16 上限"
        );
        let ixti = self.ensure_self_sheet_xti(bof_idx)?;
        let rgce = encode_area3d_ptg(ixti, r1 as u16, r2 as u16, c1 as u16, c2 as u16);
        let body = encode_builtin_name_body(
            0x0021,
            (bof_idx + 1) as u16,
            BUILTIN_FILTER_DATABASE,
            &rgce,
        );
        self.all_names.push(DecodedName {
            name: "_FilterDatabase".into(),
            is_builtin: true,
            scope_sheet: (bof_idx + 1) as u16,
        });
        self.new_names.push(body);
        Ok(())
    }

    pub(crate) fn has_name_mutations(&self) -> bool {
        !self.patched_names.is_empty() || !self.new_names.is_empty()
    }

    /// Compile `formula` (with or without leading `=`) for worksheet at `BOUNDSHEET` index
    /// `cur_bof_idx` (as the body of an `ARRAY` record when `array`), returning `(rgce, rgcb)`. Transactional: if compilation fails, no Globals
    /// entries are mutated.
    pub(crate) fn compile_formula(
        &mut self,
        cur_bof_idx: usize,
        formula: &str,
        array: bool,
    ) -> Result<(Vec<u8>, Vec<u8>)> {
        use crate::xls_formula::{
            BookSheets, Compiler, DecodedExternSheet, DecodedName, DecodedSupBook, Externs,
            NameSpace, future_rgce, name_record,
        };
        let trimmed = formula.trim().trim_start_matches('=');
        let node = crate::formula::parse(trimmed)
            .map_err(|e| anyhow!("BIFF8 公式 `{formula}` 解析失败: {e:?}"))?;
        validate_biff8_formula_ast(&node)?;

        // Seed Externs + Books with exact 1:1 alignment to `self.all_extern_sheets`.
        let mut externs = Externs::default();
        let mut books: Vec<BookSheets> = Vec::new();
        let mut ext_sup_to_book_sup: HashMap<u16, u16> = HashMap::new();
        let mut book_sup_to_orig_sup: HashMap<u16, u16> = HashMap::new();
        for (si, sb) in self.supbooks.iter().enumerate() {
            if let DecodedSupBook::External { file, sheets } = sb {
                let bsup = externs.book(file, sheets.clone());
                books.push(BookSheets {
                    file: file.clone(),
                    sheets: sheets.clone(),
                });
                ext_sup_to_book_sup.insert(si as u16, bsup);
                book_sup_to_orig_sup.insert(bsup, si as u16);
            }
        }
        let orig_books_len = externs.books.len();

        for (k, xti) in self.all_extern_sheets.iter().enumerate() {
            let mapped = if Some(xti.supbook) == self.self_supbook_idx
                && xti.first_sheet >= 0
                && xti.last_sheet >= 0
            {
                (0u16, xti.first_sheet as u16, xti.last_sheet as u16)
            } else if Some(xti.supbook) == self.addin_supbook_idx
                && xti.first_sheet == -2
                && xti.last_sheet == -2
            {
                (Externs::ADDIN_SUPBOOK, 0xFFFE, 0xFFFE)
            } else if let Some(&bsup) = ext_sup_to_book_sup.get(&xti.supbook)
                && xti.first_sheet >= 0
                && xti.last_sheet >= 0
            {
                (bsup, xti.first_sheet as u16, xti.last_sheet as u16)
            } else {
                (0xFFFDu16, k as u16, 0xFFFDu16)
            };
            let prev_len = externs.entries.len();
            let _ = externs.add(mapped.0, mapped.1, mapped.2);
            if externs.entries.len() == prev_len {
                let _ = externs.add(0xFFFCu16, k as u16, 0xFFFCu16);
            }
        }
        let cur_xti_count = externs.entries.len();

        // Seed NameSpace preserving exact 1-based NAME indices (1..=self.all_names.len()).
        let cur_scope = (cur_bof_idx + 1) as u16;
        let sheet_local_names: HashSet<String> = self
            .all_names
            .iter()
            .filter(|dn| !dn.is_builtin && !dn.name.is_empty() && dn.scope_sheet == cur_scope)
            .map(|dn| dn.name.to_lowercase())
            .collect();
        let mut names = NameSpace::default();
        for (idx, dn) in self.all_names.iter().enumerate() {
            if dn.is_builtin || dn.name.is_empty() {
                names.push_user(format!("\0builtin_{idx}"), None);
            } else if dn.scope_sheet == cur_scope {
                names.push_user(dn.name.clone(), Some(cur_bof_idx));
            } else if dn.scope_sheet == 0 {
                if sheet_local_names.contains(&dn.name.to_lowercase()) {
                    names.push_user(format!("\0shadowed_global_{idx}"), None);
                } else {
                    names.push_user(dn.name.clone(), None);
                }
            } else {
                names.push_user(format!("\0other_scope_{idx}"), None);
            }
        }
        let cur_name_count = self.all_names.len();

        let mut compiler = Compiler {
            sheets: &self.bof_sheet_names,
            cur_sheet: cur_bof_idx,
            externs: &mut externs,
            names: &mut names,
            books: &books,
            extra: Vec::new(),
        };
        let mut rgce = Vec::new();
        if array {
            compiler.compile_array_into(&node, &mut rgce)
        } else {
            compiler.compile_into(&node, &mut rgce)
        }
        .with_context(|| format!("BIFF8 公式 `{formula}` 编译失败"))?;
        let rgcb = compiler.extra;

        ensure!(
            externs.books.len() == orig_books_len,
            "公式 `{formula}` 引用了工作簿中尚不存在的新外部文件链接，无法原包写入"
        );
        ensure!(
            22usize
                .checked_add(rgce.len())
                .and_then(|v| v.checked_add(rgcb.len()))
                .is_some_and(|n| n <= MAX_BIFF_BODY),
            "公式 `{formula}` 编译后超出 BIFF8 8224 字节单记录上限"
        );

        // Stage new SUPBOOK / EXTERNSHEET / NAME additions transactionally.
        let mut pending_supbooks: Vec<(DecodedSupBook, Vec<u8>)> = Vec::new();
        let mut next_self_sup = self.self_supbook_idx;
        let mut next_addin_sup = self.addin_supbook_idx;
        let mut pending_xtis: Vec<DecodedExternSheet> = Vec::new();

        for &(comp_sup, first, last) in &externs.entries[cur_xti_count..] {
            if comp_sup == 0 {
                let sup_idx = match next_self_sup {
                    Some(idx) => idx,
                    None => {
                        let idx = u16::try_from(self.supbooks.len() + pending_supbooks.len())
                            .context("SUPBOOK 数量超出 u16")?;
                        let ctab = u16::try_from(self.bof_sheet_names.len())
                            .context("工作表数量超出 u16")?;
                        let mut body = Vec::with_capacity(4);
                        body.extend_from_slice(&ctab.to_le_bytes());
                        body.extend_from_slice(&0x0401u16.to_le_bytes());
                        pending_supbooks.push((DecodedSupBook::SelfBook, body));
                        next_self_sup = Some(idx);
                        idx
                    }
                };
                pending_xtis.push(DecodedExternSheet {
                    supbook: sup_idx,
                    first_sheet: first as i16,
                    last_sheet: last as i16,
                });
            } else if comp_sup == Externs::ADDIN_SUPBOOK {
                let sup_idx = match next_addin_sup {
                    Some(idx) => idx,
                    None => {
                        let idx = u16::try_from(self.supbooks.len() + pending_supbooks.len())
                            .context("SUPBOOK 数量超出 u16")?;
                        let mut body = Vec::with_capacity(4);
                        body.extend_from_slice(&1u16.to_le_bytes());
                        body.extend_from_slice(&0x3A01u16.to_le_bytes());
                        pending_supbooks.push((DecodedSupBook::AddIn, body));
                        next_addin_sup = Some(idx);
                        idx
                    }
                };
                pending_xtis.push(DecodedExternSheet {
                    supbook: sup_idx,
                    first_sheet: -2,
                    last_sheet: -2,
                });
            } else if let Some(&orig_sup) = book_sup_to_orig_sup.get(&comp_sup) {
                pending_xtis.push(DecodedExternSheet {
                    supbook: orig_sup,
                    first_sheet: first as i16,
                    last_sheet: last as i16,
                });
            } else {
                bail!("公式 `{formula}` 生成了不支持的 EXTERNSHEET 引用 (supbook={comp_sup})");
            }
        }

        ensure!(
            self.all_extern_sheets.len() + pending_xtis.len() <= usize::from(u16::MAX),
            "EXTERNSHEET 表项超出 BIFF8 u16 上限"
        );

        let mut pending_names: Vec<(DecodedName, Vec<u8>)> = Vec::new();
        let mut name_remap: HashMap<u16, u16> = HashMap::new();
        for (f_idx, tag) in names.future.iter().enumerate() {
            let compiled_idx = u16::try_from(cur_name_count + 1 + f_idx)
                .context("NAME 索引超出 u16")?;
            let existing = self
                .all_names
                .iter()
                .enumerate()
                .find(|(_, dn)| {
                    !dn.is_builtin && dn.scope_sheet == 0 && dn.name.eq_ignore_ascii_case(tag)
                })
                .map(|(i, _)| (i + 1) as u16)
                .or_else(|| {
                    pending_names
                        .iter()
                        .enumerate()
                        .find(|(_, (dn, _))| dn.name.eq_ignore_ascii_case(tag))
                        .map(|(i, _)| (cur_name_count + 1 + i) as u16)
                });
            let target_idx = match existing {
                Some(idx) => idx,
                None => {
                    let idx = u16::try_from(cur_name_count + 1 + pending_names.len())
                        .context("NAME 数量超出 u16")?;
                    let body = name_record(tag, None, &future_rgce(), true);
                    pending_names.push((
                        DecodedName {
                            name: tag.clone(),
                            is_builtin: false,
                            scope_sheet: 0,
                        },
                        body,
                    ));
                    idx
                }
            };
            if target_idx != compiled_idx {
                name_remap.insert(compiled_idx, target_idx);
            }
        }
        remap_ptg_names(&mut rgce, &name_remap)?;

        // Commit staged Globals updates.
        self.self_supbook_idx = next_self_sup;
        self.addin_supbook_idx = next_addin_sup;
        for (sb, body) in pending_supbooks {
            self.supbooks.push(sb);
            self.new_supbooks.push(body);
        }
        self.all_extern_sheets.extend(pending_xtis);
        for (dn, body) in pending_names {
            self.all_names.push(dn);
            self.new_names.push(body);
        }

        Ok((rgce, rgcb))
    }

    pub(crate) fn apply_to_globals_append(&self, append: &mut GlobalsAppend) {
        append
            .new_supbooks
            .extend(self.new_supbooks.iter().cloned());
        if self.all_extern_sheets.len() > self.orig_extern_count {
            append.updated_extern_sheets = Some(self.all_extern_sheets.clone());
        }
        let mut patched: Vec<(usize, &Option<Vec<u8>>)> =
            self.patched_names.iter().map(|(&k, v)| (k, v)).collect();
        patched.sort_unstable_by_key(|&(k, _)| k);
        for (k, body_opt) in patched {
            append
                .patched_names
                .push((self.orig_name_spans[k].clone(), body_opt.clone()));
        }
        append.new_names.extend(self.new_names.iter().cloned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::biff8_cfb::is_relocatable_cfb_path;
    use std::io::Read;
    use std::path::Path;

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
            Some(&buf),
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

    #[test]
    fn sst_scrub_and_reclaim_preserves_rich_extrst_and_guards_incomplete_accounting() {
        // Build a synthetic BIFF8 stream with 3 SST entries:
        //  0: plain "SECRET_0" (ref=1 at A1)
        //  1: rich + ExtRst "日本" (ref=1 at A2, 1 FormatRun + 16-byte ExtRst)
        //  2: long >8224B plain string split across CONTINUE (ref=1 at A3)
        let long_s = "跨CONTINUE保留验证-".repeat(450);
        let mut orig = Vec::new();
        append_record(&mut orig, BOF, &[0x00, 0x06, 0x05, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]).unwrap();
        let bs_pos_field = orig.len() + 4;
        append_record(&mut orig, BOUNDSHEET, &[0, 0, 0, 0, 0, 0, 1, 0, b'S']).unwrap();

        // Build initial SST (cstTotal=3, cstUnique=3)
        let sst_start = orig.len();
        let mut sst_buf = Vec::new();
        let mut starts = Vec::new();
        let mut rec_start = begin_rec(&mut sst_buf, SST);
        sst_buf.extend_from_slice(&3u32.to_le_bytes());
        sst_buf.extend_from_slice(&3u32.to_le_bytes());
        let mut enc = Vec::new();
        write_plain_sst_string(&mut sst_buf, &mut rec_start, &mut starts, "SECRET_0", &mut enc).unwrap();
        // Entry 1: "日本" with 1 FormatRun (ich=1, ifnt=5) and 16-byte ExtRst
        let jp_bytes: Vec<u8> = "日本".encode_utf16().flat_map(u16::to_le_bytes).collect();
        let run_bytes: [u8; 4] = [1, 0, 5, 0];
        let ext_bytes: [u8; 16] = [1, 0, 12, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        write_raw_sst_entry(
            &mut sst_buf,
            &mut rec_start,
            &mut starts,
            2,
            true,
            &jp_bytes,
            &run_bytes,
            &ext_bytes,
        )
        .unwrap();
        write_plain_sst_string(&mut sst_buf, &mut rec_start, &mut starts, &long_s, &mut enc).unwrap();
        end_rec(&mut sst_buf, rec_start).unwrap();
        orig.extend_from_slice(&sst_buf);
        let ext_body = build_extsst_body(sst_start, &starts).unwrap();
        append_record(&mut orig, EXTSST, &ext_body).unwrap();
        append_record(&mut orig, EOF, &[]).unwrap();

        let sheet_start = orig.len();
        orig[bs_pos_field..bs_pos_field + 4].copy_from_slice(&(sheet_start as u32).to_le_bytes());
        append_record(&mut orig, BOF, &[0x00, 0x06, 0x10, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]).unwrap();
        let a1_isst_rel = orig.len() - sheet_start + 4 + 6;
        append_record(&mut orig, LABELSST, &[0, 0, 0, 0, 15, 0, 0, 0, 0, 0]).unwrap();
        append_record(&mut orig, LABELSST, &[1, 0, 0, 0, 15, 0, 1, 0, 0, 0]).unwrap();
        append_record(&mut orig, LABELSST, &[2, 0, 0, 0, 15, 0, 2, 0, 0, 0]).unwrap();
        append_record(&mut orig, EOF, &[]).unwrap();

        let layout0 = WorkbookLayout::parse(&orig).unwrap();
        let mut sst0 = SstAppender::from_stream(&orig, &layout0).unwrap();
        assert!(sst0.has_complete_accounting());
        // Entry 1 has FormatRun + ExtRst, so find_plain("日本") MUST return None (Issue 08)!
        assert_eq!(sst0.find_plain("日本"), None);

        // Save 1: replace A1 ("SECRET_0" -> "NEW_VAL_1") -> slot 0 scrubbed, "NEW_VAL_1" appended at 3
        let idx1 = sst0.intern("NEW_VAL_1").unwrap();
        assert_eq!(idx1, 3);
        let stream1 = layout0
            .relocate(
                &orig,
                &sst0,
                &[SheetRewrite::InPlacePatches(vec![(
                    a1_isst_rel,
                    idx1.to_le_bytes().to_vec(),
                )])],
                RelocOptions::default(),
            )
            .unwrap();
        assert!(
            !stream1.windows(b"SECRET_0".len()).any(|w| w == b"SECRET_0"),
            "SECRET_0 must be scrubbed from stream1"
        );
        // Verify entry 1 (rich + ExtRst) and entry 2 (long CONTINUE string) survived verbatim!
        let layout1 = WorkbookLayout::parse(&stream1).unwrap();
        let sr1 = layout1.sst_range.as_ref().unwrap();
        let fl1 = usize::from(word(&stream1, sr1.start + 2).unwrap());
        let (parsed1, _) = crate::xls_read::parse_sst_full(&stream1, sr1.start + 4, fl1);
        assert!(!parsed1.incomplete);
        assert_eq!(parsed1.texts.len(), 4);
        assert_eq!(parsed1.texts[0].as_ref(), "");
        assert_eq!(parsed1.texts[1].as_ref(), "日本");
        let fmt1 = parsed1.formats.get(&1).expect("entry 1 must retain format");
        assert_eq!(fmt1.runs.as_slice(), &[(1u16, 5u16)][..]);
        assert_eq!(fmt1.extension.as_deref(), Some(&ext_bytes[..]));
        assert_eq!(parsed1.texts[2].as_ref(), long_s);
        assert_eq!(parsed1.texts[3].as_ref(), "NEW_VAL_1");

        // Save 2: replace A1 ("NEW_VAL_1" -> "RECLAIMED_2") -> must reclaim scrubbed slot 0 and
        // trim newly orphaned tail slot 3, returning cstUnique back to 3!
        let mut sst1 = SstAppender::from_stream(&stream1, &layout1).unwrap();
        assert!(sst1.has_complete_accounting());
        let idx2 = sst1.intern("RECLAIMED_2").unwrap();
        assert_eq!(idx2, 0, "must reclaim scrubbed empty slot 0");
        let stream2 = layout1
            .relocate(
                &stream1,
                &sst1,
                &[SheetRewrite::InPlacePatches(vec![(
                    a1_isst_rel,
                    idx2.to_le_bytes().to_vec(),
                )])],
                RelocOptions::default(),
            )
            .unwrap();
        assert!(
            !stream2.windows(b"NEW_VAL_1".len()).any(|w| w == b"NEW_VAL_1"),
            "NEW_VAL_1 must be scrubbed/trimmed from stream2"
        );
        let layout2 = WorkbookLayout::parse(&stream2).unwrap();
        let sr2 = layout2.sst_range.as_ref().unwrap();
        let fl2 = usize::from(word(&stream2, sr2.start + 2).unwrap());
        let (parsed2, _) = crate::xls_read::parse_sst_full(&stream2, sr2.start + 4, fl2);
        assert!(!parsed2.incomplete);
        assert_eq!(parsed2.texts.len(), 3, "trailing orphaned slot 3 must be trimmed");
        assert_eq!(parsed2.texts[0].as_ref(), "RECLAIMED_2");
        assert_eq!(parsed2.texts[1].as_ref(), "日本");
        let fmt2 = parsed2.formats.get(&1).expect("entry 1 must retain format");
        assert_eq!(fmt2.runs.as_slice(), &[(1u16, 5u16)][..]);
        assert_eq!(fmt2.extension.as_deref(), Some(&ext_bytes[..]));
        assert_eq!(parsed2.texts[2].as_ref(), long_s);

        // Incomplete cstTotal accounting guard: bump cstTotal from 3 -> 4 (simulating an
        // unaccounted consumer) -> has_complete_accounting() MUST be false and slot 0 MUST NOT
        // be scrubbed or reclaimed!
        let mut unaccounted = orig.clone();
        unaccounted[sst_start + 4..sst_start + 8].copy_from_slice(&4u32.to_le_bytes());
        let layout_u = WorkbookLayout::parse(&unaccounted).unwrap();
        let mut sst_u = SstAppender::from_stream(&unaccounted, &layout_u).unwrap();
        assert!(!sst_u.has_complete_accounting());
        let idx_u = sst_u.intern("SAFE_APPEND").unwrap();
        assert_eq!(idx_u, 3);
        let err = layout_u
            .relocate(
                &unaccounted,
                &sst_u,
                &[SheetRewrite::InPlacePatches(vec![(
                    a1_isst_rel,
                    idx_u.to_le_bytes().to_vec(),
                )])],
                RelocOptions::default(),
            )
            .expect_err("cannot safely scrub or silently retain the last known reference");
        assert!(format!("{err:#}").contains("共享文本"));
        // No known references are dropped by an unchanged rewrite.
        let unchanged = layout_u.relocate(
            &unaccounted,
            &SstAppender::from_stream(&unaccounted, &layout_u).unwrap(),
            &[SheetRewrite::Unchanged],
            RelocOptions::default(),
        ).unwrap();
        assert!(unchanged.windows(b"SECRET_0".len()).any(|w| w == b"SECRET_0"));
    }

    #[test]
    fn xfcrc_matches_all_real_fixtures() {
        for rel in [
            "tests/fixtures/xls-m0/wps_invoice_ledger.xls",
            "tests/fixtures/xls-m0/wps_recon_attendance.xls",
            "tests/fixtures/qa01/formats/features.xls",
            "tests/fixtures/real_excel.xls",
            "tests/fixtures/office-compat/metadata.xls",
        ] {
            let stream = read_workbook_stream(rel);
            let layout = WorkbookLayout::parse(&stream).unwrap();
            let Some(pos) = layout.xfcrc_pos else {
                continue;
            };
            let stored_cxfs = word(&stream, pos + 4 + 14).unwrap();
            let stored_crc = dword(&stream, pos + 4 + 16).unwrap();
            let (calc_cxfs, calc_crc) = compute_globals_xfcrc(&stream).unwrap();
            assert_eq!(calc_cxfs, stored_cxfs, "{rel} XFCRC cxfs mismatch");
            assert_eq!(calc_crc, stored_crc, "{rel} XFCRC crc mismatch");
        }
    }

    #[test]
    fn style_appender_reuses_and_appends_with_font_skip_and_valid_xfcrc() {
        let stream0 = read_workbook_stream("tests/fixtures/office-compat/metadata.xls");
        let layout0 = WorkbookLayout::parse(&stream0).unwrap();
        let mut sa = StyleAppender::from_stream(&stream0, &layout0).unwrap();
        let orig_xfs = sa.orig_xf_count();

        // Default style reuses existing default cell XF (zero new XFs).
        let def_ixfe = sa.resolve_or_append(&crate::style::CellStyle::default()).unwrap();
        assert!(usize::from(def_ixfe) < orig_xfs);
        assert_eq!(sa.xf_count(), orig_xfs);

        // Append a brand new rich style (bold + italic + fill + custom format + thin border).
        let mut custom = crate::style::CellStyle {
            bold: true,
            italic: true,
            color: [255, 0, 0],
            fill: Some([255, 255, 0]),
            size: 14.0,
            halign: 2,
            valign: 2,
            wrap: true,
            format: "#,##0.000".into(),
            ..Default::default()
        };
        custom.set_all_borders(1, [0, 0, 255]);
        let ixfe1 = sa.resolve_or_append(&custom).unwrap();
        assert_eq!(usize::from(ixfe1), orig_xfs);
        // Resolving identical style reuses the just-appended XF!
        assert_eq!(sa.resolve_or_append(&custom).unwrap(), ixfe1);

        let mut ga = GlobalsAppend::default();
        sa.apply_to_globals_append(&mut ga);
        let sst0 = SstAppender::from_stream(&stream0, &layout0).unwrap();
        let rewrites = vec![SheetRewrite::Unchanged; layout0.substreams.len()];
        let reloc = layout0
            .relocate_with_globals(&stream0, &sst0, &ga, &rewrites, RelocOptions::default())
            .unwrap();
        assert_eq!(reloc.old_xf_count, orig_xfs);
        assert_eq!(reloc.new_xf_count, orig_xfs + 1);

        // Verify XFCRC in relocated stream matches recomputed CRC!
        let layout1 = WorkbookLayout::parse(&reloc.bytes).unwrap();
        let xfcrc_pos = layout1.xfcrc_pos.expect("metadata.xls has XFCRC");
        let stored_cxfs = word(&reloc.bytes, xfcrc_pos + 4 + 14).unwrap();
        let stored_crc = dword(&reloc.bytes, xfcrc_pos + 4 + 16).unwrap();
        let (calc_cxfs, calc_crc) = compute_globals_xfcrc(&reloc.bytes).unwrap();
        assert_eq!(stored_cxfs, (orig_xfs + 1) as u16);
        assert_eq!(stored_cxfs, calc_cxfs);
        assert_eq!(stored_crc, calc_crc);

        // Decode with xls_style::BiffStyleBuilder and confirm projected_style matches!
        let sa1 = StyleAppender::from_stream(&reloc.bytes, &layout1).unwrap();
        let decoded = sa1.projected_style(ixfe1);
        assert_eq!(decoded, sa.projected_style(ixfe1));
        assert!(decoded.bold && decoded.italic && decoded.wrap);
        assert_eq!(decoded.format, "#,##0.000");
        assert_eq!(decoded.halign, 2);
        assert_eq!(decoded.valign, 2);
        assert!((decoded.size - 14.0).abs() < 0.01);
        assert_eq!(decoded.color, [255, 0, 0]);
        assert_eq!(decoded.fill, Some([255, 255, 0]));
        assert!(decoded.border.iter().all(|b| b.style == 1 && b.color == [0, 0, 255]));
    }

    #[test]
    fn formula_globals_appender_appends_externsheet_and_xlfn_without_shifting_existing() {
        let stream0 = read_workbook_stream("tests/fixtures/office-compat/metadata.xls");
        let layout0 = WorkbookLayout::parse(&stream0).unwrap();
        let mut fga = FormulaGlobalsAppender::from_stream(&stream0, &layout0).unwrap();
        let orig_names_len = fga.all_names.len();
        let orig_xtis_len = fga.all_extern_sheets.len();

        // Modern dynamic array function rejected cleanly without mutating state.
        assert!(fga.compile_formula(0, "=LAMBDA(x,x+1)(5)", false).is_err());
        assert!(fga.compile_formula(0, "=A1#", false).is_err());
        assert_eq!(fga.all_names.len(), orig_names_len);
        assert_eq!(fga.all_extern_sheets.len(), orig_xtis_len);

        // Supported Excel 2007+ _xlfn function + cross-sheet reference succeed and append!
        let sheet_b = layout0.bof_sheet_names.last().unwrap().clone();
        let f_expr = format!("=IFERROR(SUM('{sheet_b}'!A1:A5), 0)");
        let (rgce, _rgcb) = fga.compile_formula(0, &f_expr, false).unwrap();
        assert!(!rgce.is_empty());

        let mut ga = GlobalsAppend::default();
        fga.apply_to_globals_append(&mut ga);
        let sst0 = SstAppender::from_stream(&stream0, &layout0).unwrap();
        let rewrites = vec![SheetRewrite::Unchanged; layout0.substreams.len()];
        let reloc = layout0
            .relocate_with_globals(&stream0, &sst0, &ga, &rewrites, RelocOptions::default())
            .unwrap();

        let layout1 = WorkbookLayout::parse(&reloc.bytes).unwrap();
        let fga1 = FormulaGlobalsAppender::from_stream(&reloc.bytes, &layout1).unwrap();
        assert!(fga1.all_names.iter().any(|n| n.name.eq_ignore_ascii_case("_xlfn.IFERROR")));
        assert!(fga1.all_extern_sheets.len() >= orig_xtis_len);
        // Existing names prefix preserved verbatim!
        assert_eq!(&fga1.all_names[..orig_names_len], &fga.all_names[..orig_names_len]);
    }

    #[test]
    fn stale_wps_extsst_offsets_are_accepted_on_input_and_rebuilt_strictly_on_relocate() {
        let mut stream = read_workbook_stream("tests/fixtures/xls-m0/wps_invoice_ledger.xls");
        let layout0 = WorkbookLayout::parse(&stream).unwrap();
        let extsst = layout0.extsst_range.clone().expect("has EXTSST");
        // Corrupt the first EXTSST bucket's abs offset by +148104 bytes (simulating WPS stale EXTSST).
        let first_abs_off = extsst.start + 4 + 2;
        let orig_abs = dword(&stream, first_abs_off).unwrap();
        stream[first_abs_off..first_abs_off + 4]
            .copy_from_slice(&orig_abs.wrapping_add(148_104).to_le_bytes());

        let layout_stale = WorkbookLayout::parse(&stream).unwrap();
        layout_stale
            .ensure_relocatable()
            .expect("stale advisory EXTSST offsets must not block relocation");
        let sst = SstAppender::from_stream(&stream, &layout_stale).unwrap();
        let rewrites = vec![SheetRewrite::Unchanged; layout_stale.substreams.len()];
        let out = layout_stale
            .relocate(&stream, &sst, &rewrites, RelocOptions::default())
            .expect("relocate rebuilds EXTSST strictly");
        let layout1 = WorkbookLayout::parse(&out).unwrap();
        let sr1 = layout1.sst_range.as_ref().unwrap();
        let er1 = layout1.extsst_range.as_ref().unwrap();
        validate_extsst(&out, sr1, &out[er1.start + 4..er1.end])
            .expect("rebuilt EXTSST must pass strict pointer validation");
    }

    #[test]
    fn style_appender_hash_index_and_style_id_cache_match_linear_scan() {
        for rel in [
            "tests/fixtures/office-compat/metadata.xls",
            "tests/fixtures/xls-m0/wps_invoice_ledger.xls",
        ] {
            let stream = read_workbook_stream(rel);
            let layout = WorkbookLayout::parse(&stream).unwrap();
            let mut sa = StyleAppender::from_stream(&stream, &layout).unwrap();

            // Verify hash lookup matches brute-force linear scan for every existing cell XF.
            for idx in 0..sa.decoded_xfs.len() {
                if !sa.xf_is_cell[idx] {
                    continue;
                }
                if let Some(st) = sa.decoded_xfs[idx].clone() {
                    let quote = sa.xf_quote.get(idx).copied().unwrap_or(false);
                    let linear_first = sa
                        .decoded_xfs
                        .iter()
                        .enumerate()
                        .find(|&(i, x)| {
                            sa.xf_is_cell[i]
                                && sa.xf_quote.get(i).copied().unwrap_or(false) == quote
                                && x.as_ref() == Some(&st)
                        })
                        .map(|(i, _)| i as u16);
                    assert_eq!(
                        sa.find_matching_cell_xf(&st, quote),
                        linear_first,
                        "{rel}: hash index mismatch at XF {idx}"
                    );
                }
            }

            // Build a StyleTable with edge cases: default, -0.0 size, custom colors, borders, diagonal.
            let mut st_table = crate::style::StyleTable::default();
            let s_neg_zero = crate::style::CellStyle {
                size: -0.0,
                ..Default::default()
            };
            assert_eq!(
                hash_cell_style(&s_neg_zero),
                hash_cell_style(&crate::style::CellStyle::default()),
                "-0.0 and +0.0 font sizes must hash identically"
            );
            let id_def = st_table.intern(crate::style::CellStyle::default());
            let mut s_rich = crate::style::CellStyle {
                bold: true,
                color: [12, 34, 200],
                fill: Some([250, 240, 200]),
                size: 11.5,
                format: "0.00%".into(),
                halign: 2,
                valign: 1,
                diagonal: Some(crate::style_ext::DiagBorder {
                    up: true,
                    down: false,
                    style: "thin".into(),
                    color: [10, 20, 30],
                    color_theme: None,
                }),
                ..Default::default()
            };
            s_rich.set_all_borders(1, [40, 50, 60]);
            let id_rich = st_table.intern(s_rich.clone());
            let id_rich_dup = st_table.intern(crate::style::CellStyle {
                // Slightly perturbed RGB that quantizes to the same palette entry
                color: [13, 35, 201],
                ..s_rich.clone()
            });

            let xf_def_1 = sa.resolve_or_append_style_id(&st_table, id_def).unwrap();
            let xf_def_2 = sa.resolve_or_append_style_id(&st_table, id_def).unwrap();
            assert_eq!(xf_def_1, xf_def_2);
            assert_eq!(xf_def_1, sa.resolve_or_append(&crate::style::CellStyle::default()).unwrap());

            let xf_rich_1 = sa.resolve_or_append_style_id(&st_table, id_rich).unwrap();
            let xf_rich_2 = sa.resolve_or_append_style_id(&st_table, id_rich).unwrap();
            let xf_rich_direct = sa.resolve_or_append(&s_rich).unwrap();
            assert_eq!(xf_rich_1, xf_rich_2);
            assert_eq!(xf_rich_1, xf_rich_direct);

            // Confirm cached ID lookup agrees with uncached lookup on newly appended XF too.
            let xf_dup = sa.resolve_or_append_style_id(&st_table, id_rich_dup).unwrap();
            assert_eq!(
                xf_dup,
                sa.resolve_or_append(st_table.get(id_rich_dup)).unwrap()
            );
        }
    }

    #[test]
    fn sst_appender_defers_labelsst_ref_scan_until_slot_reclamation_or_orphan_drop() {
        let mut orig = Vec::new();
        append_record(&mut orig, BOF, &[0x00, 0x06, 0x05, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]).unwrap();
        let bs_pos_field = orig.len() + 4;
        let mut bs = vec![0u8; 8];
        bs.push(6);
        bs.push(0);
        bs.extend_from_slice(b"Sheet1");
        append_record(&mut orig, BOUNDSHEET, &bs).unwrap();

        let sst_start = orig.len();
        let mut sst_buf = Vec::new();
        let mut starts = Vec::new();
        let mut encoded = Vec::new();
        let mut rec_start = begin_rec(&mut sst_buf, SST);
        sst_buf.extend_from_slice(&2u32.to_le_bytes()); // cstTotal
        sst_buf.extend_from_slice(&2u32.to_le_bytes()); // cstUnique
        write_plain_sst_string(&mut sst_buf, &mut rec_start, &mut starts, "SLOT_ZERO", &mut encoded).unwrap();
        write_plain_sst_string(&mut sst_buf, &mut rec_start, &mut starts, "SLOT_ONE", &mut encoded).unwrap();
        end_rec(&mut sst_buf, rec_start).unwrap();
        orig.extend_from_slice(&sst_buf);
        let ext_body = build_extsst_body(sst_start, &starts).unwrap();
        append_record(&mut orig, EXTSST, &ext_body).unwrap();
        append_record(&mut orig, EOF, &[]).unwrap();

        let sheet_start = orig.len();
        orig[bs_pos_field..bs_pos_field + 4].copy_from_slice(&(sheet_start as u32).to_le_bytes());
        append_record(&mut orig, BOF, &[0x00, 0x06, 0x10, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]).unwrap();
        let a1_isst_rel = orig.len() - sheet_start + 4 + 6;
        append_record(&mut orig, LABELSST, &[0, 0, 0, 0, 15, 0, 0, 0, 0, 0]).unwrap();
        append_record(&mut orig, LABELSST, &[1, 0, 0, 0, 15, 0, 1, 0, 0, 0]).unwrap();
        append_record(&mut orig, EOF, &[]).unwrap();

        let layout0 = WorkbookLayout::parse(&orig).unwrap();
        reset_sst_appender_counters_for_test();
        let mut sst0 = SstAppender::from_stream(&orig, &layout0).unwrap();
        assert_eq!(sst_appender_counters_for_test(), (1, 0), "from_stream must defer ref scan");
        assert_eq!(sst0.find_plain("SLOT_ONE"), Some(1));
        assert_eq!(sst_appender_counters_for_test(), (1, 0), "find_plain must not trigger ref scan");
        let idx_new = sst0.intern("APPENDED_TWO").unwrap();
        assert_eq!(idx_new, 2);
        assert_eq!(
            sst_appender_counters_for_test(),
            (1, 0),
            "intern without empty plain slots must not trigger ref scan"
        );
        // Relocating with no dropped LABELSST still skips full ref scan.
        let _unchanged = layout0
            .relocate(&orig, &sst0, &[SheetRewrite::Unchanged], RelocOptions::default())
            .unwrap();
        assert_eq!(sst_appender_counters_for_test(), (1, 0));

        // Replacing A1 (slot 0 -> slot 2) drops slot 0 -> triggers deferred accounting once and scrubs slot 0.
        let stream1 = layout0
            .relocate(
                &orig,
                &sst0,
                &[SheetRewrite::InPlacePatches(vec![(a1_isst_rel, idx_new.to_le_bytes().to_vec())])],
                RelocOptions::default(),
            )
            .unwrap();
        assert_eq!(sst_appender_counters_for_test(), (1, 1));
        assert!(!stream1.windows(b"SLOT_ZERO".len()).any(|w| w == b"SLOT_ZERO"));

        // Stream1 now has scrubbed empty slot 0: from_stream & live lookup still defer ref scan,
        // and only interning a new string triggers accounting to reclaim slot 0!
        let layout1 = WorkbookLayout::parse(&stream1).unwrap();
        reset_sst_appender_counters_for_test();
        let mut sst1 = SstAppender::from_stream(&stream1, &layout1).unwrap();
        assert_eq!(sst_appender_counters_for_test(), (1, 0));
        assert_eq!(sst1.find_plain("SLOT_ONE"), Some(1));
        assert_eq!(sst_appender_counters_for_test(), (1, 0));
        let reclaimed = sst1.intern("RECLAIMED_ZERO").unwrap();
        assert_eq!(reclaimed, 0, "must reclaim scrubbed slot 0 once accounting runs");
        assert_eq!(sst_appender_counters_for_test(), (1, 1));
    }

    #[test]
    fn h16_style_appender_emits_xfext_and_synthesizes_xfcrc_when_missing() {
        // Synthesize a minimal relocatable BIFF8 stream WITHOUT XFCRC (as emitted by xls_write/Excel 2003).
        let mut wb = crate::model::Workbook::new_blank();
        wb.sheets[0].set(
            0,
            0,
            crate::model::Cell {
                value: crate::model::Value::Number(1.0),
                formula: None,
            },
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("no_xfcrc.xls");
        crate::xls_write::write_atomic_payload(&path, &wb).unwrap();
        let stream0 = crate::cfb::read_workbook_stream_file(&path).unwrap();
        let layout0 = WorkbookLayout::parse(&stream0).unwrap();
        assert!(layout0.xfcrc_pos.is_none(), "fresh xls_write stream has no XFCRC");

        let mut sa = StyleAppender::from_stream(&stream0, &layout0).unwrap();
        let mut custom = crate::style::CellStyle {
            color: [0x12, 0x34, 0x56],
            fill: Some([0xAB, 0xCD, 0xEF]),
            diagonal: Some(crate::style_ext::DiagBorder {
                up: true,
                down: false,
                style: "thin".into(),
                color: [0x21, 0x43, 0x65],
                color_theme: None,
            }),
            ..Default::default()
        };
        custom.set_all_borders(1, [0x77, 0x88, 0x99]);
        let ixfe = sa.resolve_or_append(&custom).unwrap();
        assert_eq!(sa.projected_style(ixfe).color, [0x12, 0x34, 0x56]);
        assert_eq!(sa.projected_style(ixfe).fill, Some([0xAB, 0xCD, 0xEF]));
        assert_eq!(
            sa.projected_style(ixfe).diagonal.as_ref().map(|d| d.color),
            Some([0x21, 0x43, 0x65])
        );
        assert!(sa.projected_style(ixfe).border.iter().all(|b| b.color == [0x77, 0x88, 0x99]));

        let mut ga = GlobalsAppend::default();
        sa.apply_to_globals_append(&mut ga);
        assert_eq!(ga.new_xfexts.len(), 1);
        let sst0 = SstAppender::from_stream(&stream0, &layout0).unwrap();
        let rewrites = vec![SheetRewrite::Unchanged; layout0.substreams.len()];
        let reloc = layout0
            .relocate_with_globals(&stream0, &sst0, &ga, &rewrites, RelocOptions::default())
            .unwrap();

        let layout1 = WorkbookLayout::parse(&reloc.bytes).unwrap();
        let xfcrc_pos = layout1.xfcrc_pos.expect("relocate must synthesize XFCRC for new XFExt");
        // Excel reads the extension only when the XF announces it, and expects it after the XFs.
        assert_ne!(ga.new_xfs.last().unwrap()[17] & 0x02, 0, "fHasXFExt");
        assert_eq!(Some(xfcrc_pos), layout1.last_xf_end);
        let stored_cxfs = word(&reloc.bytes, xfcrc_pos + 4 + 14).unwrap();
        let stored_crc = dword(&reloc.bytes, xfcrc_pos + 4 + 16).unwrap();
        let (calc_cxfs, calc_crc) = compute_globals_xfcrc(&reloc.bytes).unwrap();
        assert_eq!((stored_cxfs, stored_crc), (calc_cxfs, calc_crc));

        let sa1 = StyleAppender::from_stream(&reloc.bytes, &layout1).unwrap();
        let reloaded = sa1.projected_style(ixfe);
        assert_eq!(reloaded.color, [0x12, 0x34, 0x56]);
        assert_eq!(reloaded.fill, Some([0xAB, 0xCD, 0xEF]));
        assert_eq!(reloaded.diagonal.as_ref().map(|d| d.color), Some([0x21, 0x43, 0x65]));
        assert!(reloaded.border.iter().all(|b| b.color == [0x77, 0x88, 0x99]));
    }

    #[test]
    fn h17_style_appender_loads_custom_biff_theme_palette() {
        let mut bof_g = [0u8; 16];
        bof_g[0..2].copy_from_slice(&0x0600u16.to_le_bytes());
        bof_g[2..4].copy_from_slice(&0x0005u16.to_le_bytes());
        let mut bof_s = [0u8; 16];
        bof_s[0..2].copy_from_slice(&0x0600u16.to_le_bytes());
        bof_s[2..4].copy_from_slice(&0x0010u16.to_le_bytes());

        // Custom THEME (0x0896) with accent1 = #112233 (distinct from Office default #4F81BD).
        let theme_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<a:theme xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><a:themeElements><a:clrScheme name="Custom">
  <a:dk1><a:srgbClr val="000000"/></a:dk1><a:lt1><a:srgbClr val="FFFFFF"/></a:lt1>
  <a:dk2><a:srgbClr val="1F2937"/></a:dk2><a:lt2><a:srgbClr val="F3F4F6"/></a:lt2>
  <a:accent1><a:srgbClr val="112233"/></a:accent1><a:accent2><a:srgbClr val="AABBCC"/></a:accent2>
  <a:accent3><a:srgbClr val="334455"/></a:accent3><a:accent4><a:srgbClr val="445566"/></a:accent4>
  <a:accent5><a:srgbClr val="556677"/></a:accent5><a:accent6><a:srgbClr val="667788"/></a:accent6>
  <a:hlink><a:srgbClr val="0000FF"/></a:hlink><a:folHlink><a:srgbClr val="800080"/></a:folHlink>
</a:clrScheme></a:themeElements></a:theme>"#;
        let mut zip_buf = Vec::new();
        {
            let mut zw = zip::ZipWriter::new(std::io::Cursor::new(&mut zip_buf));
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            zw.start_file("theme/theme/theme1.xml", opts).unwrap();
            std::io::Write::write_all(&mut zw, theme_xml.as_bytes()).unwrap();
            zw.finish().unwrap();
        }
        let mut theme_body = vec![0u8; 16];
        theme_body[0..2].copy_from_slice(&crate::xls_layout::THEME.to_le_bytes());
        theme_body[12..16].copy_from_slice(&166925u32.to_le_bytes());
        theme_body.extend_from_slice(&zip_buf);

        let mut stream = Vec::new();
        append_record(&mut stream, BOF, &bof_g).unwrap();
        for _ in 0..4 {
            let f = encode_font_body("宋体", 220, false, false, false, 0, 0, 0x7FFF).unwrap();
            append_record(&mut stream, FONT, &f).unwrap();
        }
        // XF 0..=15 (cell XF 15 default), XF 16 = solid fill whose XFExt uses Theme(4, 0) = accent1
        let mut cell_xf_def = [0u8; 20];
        cell_xf_def[4] = 1; // locked
        for _ in 0..16 {
            append_record(&mut stream, XF, &cell_xf_def).unwrap();
        }
        let mut xf_themed = cell_xf_def;
        xf_themed[9] = 0x40;
        xf_themed[17] = 1 << 2; // solid fill
        xf_themed[18] = 64;
        append_record(&mut stream, XF, &xf_themed).unwrap(); // ixfe = 16

        // XFExt for ixfe=16: kind=4 (fill fg), xclrType=3 (theme), tint=0, theme_idx=4 (accent1)
        let mut xfext = vec![0u8; 40];
        xfext[0..2].copy_from_slice(&XFEXT.to_le_bytes());
        xfext[14..16].copy_from_slice(&16u16.to_le_bytes());
        xfext[18..20].copy_from_slice(&1u16.to_le_bytes());
        xfext[20..22].copy_from_slice(&4u16.to_le_bytes()); // extType = 4 (interiorFgColor)
        xfext[22..24].copy_from_slice(&20u16.to_le_bytes()); // cb = 20
        xfext[24..26].copy_from_slice(&3u16.to_le_bytes()); // xclrType = theme
        xfext[28..32].copy_from_slice(&4u32.to_le_bytes()); // accent1
        append_record(&mut stream, XFEXT, &xfext).unwrap();
        append_record(&mut stream, crate::xls_layout::THEME, &theme_body).unwrap();

        let bs_patch = stream.len() + 4;
        let mut bs = vec![0u8; 8];
        bs[6] = 6;
        bs.extend_from_slice(b"Sheet1");
        append_record(&mut stream, BOUNDSHEET, &bs).unwrap();
        append_record(&mut stream, EOF, &[]).unwrap();
        let sheet_off = stream.len() as u32;
        stream[bs_patch..bs_patch + 4].copy_from_slice(&sheet_off.to_le_bytes());
        append_record(&mut stream, BOF, &bof_s).unwrap();
        append_record(&mut stream, EOF, &[]).unwrap();

        let layout = WorkbookLayout::parse(&stream).unwrap();
        let mut sa = StyleAppender::from_stream(&stream, &layout).unwrap();
        assert_eq!(
            sa.projected_style(16).fill,
            Some([0x11, 0x22, 0x33]),
            "StyleAppender must resolve XFExt theme color using workbook THEME palette"
        );
        let reused = sa
            .resolve_or_append(&crate::style::CellStyle {
                fill: Some([0x11, 0x22, 0x33]),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(reused, 16, "matching custom theme RGB must reuse existing themed XF 16");
        assert_eq!(sa.xf_count(), 17, "must not append duplicate XF");
    }
}
