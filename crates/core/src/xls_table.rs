//! BIFF8 worksheet Table (`ListObject`) records:
//! - `FeatHdr11 (0x0871)` (MS-XLS §2.4.112)
//! - `Feature11 (0x0872)` / `Feature12 (0x0878)` + `ContinueFrt11 (0x0875)` / `ContinueFrt12 (0x087F)` / `CONTINUE (0x003C)` (MS-XLS §2.4.114–115, §2.5.266, §2.5.149)
//! - `List12 (0x0877)` (`List12BlockLevel` / `List12TableStyleClientInfo` / `List12DisplayName`, MS-XLS §2.4.155)
//!
//! Verified byte-for-byte against real WPS 12.0 (`wps_recon_attendance.xls`, `合同台账表`,
//! plus WPS `Feature12 (0x0878)` upgrades on `totals_row = true` re-saves) and Excel 16.0
//! (`features.xls`, `T1`) fixtures. Unmodeled BIFF8 table features (SharePoint/XML/Query
//! lists, non-table `Feature12`, custom totals formulas, calculated column formulas, custom
//! DXF block formatting, non-default style stripe flags, table comments, or
//! structured-reference formulas) are flagged honestly so no silent data loss occurs.

use crate::model::{Sheet, Workbook};
use crate::table::Table;
use anyhow::{Result, bail, ensure};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};

pub(crate) const FEATHDR11: u16 = 0x0871;
pub(crate) const FEATURE11: u16 = 0x0872;
pub(crate) const CONTINUEFRT11: u16 = 0x0875;
pub(crate) const LIST12: u16 = 0x0877;
pub(crate) const FEATURE12: u16 = 0x0878;

const BOF: u16 = 0x0809;
const EOF: u16 = 0x000A;
const CONTINUE: u16 = 0x003C;
const CONTINUEFRT12: u16 = 0x087F;

const ISF_LIST: u16 = 0x0005;
const MAX_RECORD_BODY: usize = 8224;
const FRT_HEADER_LEN: usize = 12;
const BIFF8_MAX_ROW: u32 = 65_535;
const BIFF8_MAX_COL: u32 = 255;
const MAX_NAME_UTF16_LEN: usize = 255;

const TABLE_FIXED_DATA_LEN: u32 = 64;
/// Allowed bits in `TableFeatureType.grbit`:
/// - `0x0002` / `0x0004`: persisted table AutoFilter header toggles (`WPS=0x009E0806`, `Excel=0x00DF0806`)
/// - `0x0040`: `fShownTotalRow`
/// - `0x0800`: standard Excel/WPS table flag
/// - `0x00FF_0000`: version/compatibility flags (`WPS=0x9E`, `Excel=0xDF`)
/// Disallows `fAutoFilter (0x0001)` active filter, `fShowInsertRow (0x0008)`,
/// `fInsertRowInsCells (0x0010)`, `fLoadPldwIdDeleted (0x0020)`,
/// `fNeedsRestoreData (0x0080)`, `fSingleCell (0x0100)`, `fForceInsertToBeVis (0x0200)`,
/// `fCompressXml (0x0400)`, and high reserved bits.
const TABLE_GRBIT_ALLOWED: u32 = 0x00FF_0846;
const TABLE_GRBIT_BASE_WRITE: u32 = 0x00DF_0800;
const TABLE_GRBIT_AUTOFILTER_HDR: u32 = 0x0000_0006;
const TABLE_GRBIT_SHOWN_TOTAL_ROW: u32 = 0x0000_0040;

/// Allowed bits in `Feat11FieldDataItem.grbit`:
/// - `0x0001`: `fAutoFilter` (column dropdown enabled)
/// - `0x0800`: `fAutoCreateCalcCol` (emitted by WPS on uniform formula columns with no embedded formula payload)
/// Disallows `fAutoFilterHidden (0x0002)`, `fLoadXmapi (0x0004)`, `fLoadFmla (0x0008)`,
/// `fCalcColRefersTo (0x0020)`, `fLoadCalcColArray (0x0040)`, `fLoadTotalFmla (0x0080)`,
/// `fLoadTotalArray (0x0100)`, `fSaveStyleName (0x0200)`, `fLoadTotalStr (0x0400)`, etc.
const COL_GRBIT_ALLOWED: u32 = 0x0000_0801;
const COL_GRBIT_AUTOFILTER: u32 = 0x0000_0001;

/// Default 36-byte `List12BlockLevel` payload emitted by Excel 16.0 when no
/// custom block-level DXF formatting overrides are attached.
const DEFAULT_LIST12_BLOCK_LEVEL: [u8; 36] = [
    0x00, 0x00, 0x00, 0x00, // cDxfHeader = 0
    0xFF, 0xFF, 0xFF, 0xFF, // idxfHeader = -1
    0x00, 0x00, 0x00, 0x00, // cDxfData = 0
    0xFF, 0xFF, 0xFF, 0xFF, // idxfData = -1
    0x00, 0x00, 0x00, 0x00, // cDxfAgg = 0
    0xFF, 0xFF, 0xFF, 0xFF, // idxfAgg = -1
    0x00, 0x00, 0x00, 0x00, // cDxfBorder = 0
    0x00, 0x00, 0x00, 0x00, // cDxfHeaderBorder = 0
    0x00, 0x00, 0x00, 0x00, // cDxfAggBorder = 0
];

/// `List12TableStyleClientInfo.grbit` lower nibble (`fFirstColumn=1`, `fLastColumn=2`,
/// `fRowStripes=4`, `fColumnStripes=8`) matching `crate::table::Table`'s fixed defaults.
const STYLE_CLIENT_STRIPE_MASK: u16 = 0x000F;
const STYLE_CLIENT_DEFAULT_STRIPES: u16 = 0x0004;

/// MS-XLS §2.5.149 `Feat11FieldDataItem.ilta` (0..=8) -> OOXML `totalsRowFunction`.
/// Value `9` (`custom`) is intentionally unmodeled and rejected.
const ILTA_TO_FN: [&str; 9] = [
    "none",
    "average",
    "count",
    "countNums",
    "max",
    "min",
    "sum",
    "stdDev",
    "var",
];

fn ilta_to_totals_fn(ilta: u32) -> Option<&'static str> {
    ILTA_TO_FN.get(ilta as usize).copied()
}

fn totals_fn_to_ilta(name: &str) -> Option<u32> {
    Some(match name {
        "" | "none" => 0,
        "average" => 1,
        "count" => 2,
        "countNums" => 3,
        "max" => 4,
        "min" => 5,
        "sum" => 6,
        "stdDev" => 7,
        "var" => 8,
        _ => return None,
    })
}

#[inline]
fn u16le(b: &[u8], i: usize) -> Option<u16> {
    let s = b.get(i..i + 2)?;
    Some(u16::from_le_bytes([s[0], s[1]]))
}

#[inline]
fn u32le(b: &[u8], i: usize) -> Option<u32> {
    let s = b.get(i..i + 4)?;
    Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn read_xl_unicode_string(b: &[u8], pos: &mut usize) -> Option<String> {
    let cch = usize::from(u16le(b, *pos)?);
    let flags = *b.get(*pos + 2)?;
    if flags & !0x01 != 0 {
        // Reject rich-text (`0x08`), phonetic (`0x04`), or reserved flag bits.
        return None;
    }
    let wide = flags & 1 != 0;
    let start = *pos + 3;
    let byte_len = cch.checked_mul(if wide { 2 } else { 1 })?;
    let end = start.checked_add(byte_len)?;
    let raw = b.get(start..end)?;
    let text = if wide {
        let units = raw
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]));
        char::decode_utf16(units).collect::<std::result::Result<String, _>>().ok()?
    } else {
        raw.iter().copied().map(char::from).collect()
    };
    if text.contains('\0') {
        return None;
    }
    *pos = end;
    Some(text)
}

fn push_xl_unicode_string(out: &mut Vec<u8>, s: &str) -> Result<()> {
    ensure!(!s.contains('\0'), "表格字符串不能包含空字符");
    if s.chars().all(|ch| u32::from(ch) <= 0xFF) {
        let len = u16::try_from(s.chars().count())
            .map_err(|_| anyhow::anyhow!("表格字符串超过 BIFF8 长度上限"))?;
        out.extend_from_slice(&len.to_le_bytes());
        out.push(0);
        for ch in s.chars() {
            out.push(ch as u8);
        }
    } else {
        let units: Vec<u16> = s.encode_utf16().collect();
        let len = u16::try_from(units.len())
            .map_err(|_| anyhow::anyhow!("表格字符串超过 BIFF8 长度上限"))?;
        out.extend_from_slice(&len.to_le_bytes());
        out.push(1);
        for u in units {
            out.extend_from_slice(&u.to_le_bytes());
        }
    }
    Ok(())
}

/// Mirror `crate::table::looks_like_cell_ref`: Excel rejects A1 / R1C1 cell-ref
/// style strings as a table `displayName` unless disambiguated with a trailing `_`.
fn looks_like_cell_ref(s: &str) -> bool {
    let b = s.as_bytes();
    if b.is_empty() || b.len() > 12 {
        return false;
    }
    let letters = b.iter().take_while(|c| c.is_ascii_alphabetic()).count();
    if (1..=3).contains(&letters) {
        let rest = &s[letters..];
        if !rest.is_empty() && rest.len() <= 7 && rest.bytes().all(|c| c.is_ascii_digit()) {
            return true;
        }
    }
    let up = s.to_ascii_uppercase();
    if let Some(rest) = up.strip_prefix('R')
        && let Some((r, c)) = rest.split_once('C')
    {
        return !r.is_empty()
            && !c.is_empty()
            && r.bytes().all(|x| x.is_ascii_digit())
            && c.bytes().all(|x| x.is_ascii_digit());
    }
    false
}

fn resolved_display_name(table: &Table) -> String {
    let raw = if table.display.is_empty() {
        table.name.as_str()
    } else {
        table.display.as_str()
    };
    if looks_like_cell_ref(raw) {
        format!("{raw}_")
    } else {
        raw.to_owned()
    }
}

fn valid_table_name(s: &str) -> bool {
    if s.is_empty()
        || s.contains('\0')
        || s.chars().any(char::is_whitespace)
        || s.encode_utf16().count() > MAX_NAME_UTF16_LEN
    {
        return false;
    }
    if s.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        return false;
    }
    !matches!(s, "C" | "c" | "R" | "r")
}

fn valid_column_caption(s: &str) -> bool {
    !s.is_empty() && !s.contains('\0') && s.encode_utf16().count() <= MAX_NAME_UTF16_LEN
}

fn rects_overlap(a: (u32, u32, u32, u32), b: (u32, u32, u32, u32)) -> bool {
    a.0 <= b.2 && b.0 <= a.2 && a.1 <= b.3 && b.1 <= a.3
}

fn parse_feathdr11(body: &[u8]) -> Option<u32> {
    if body.len() != 29 {
        return None;
    }
    if u16le(body, 0)? != FEATHDR11 || u16le(body, 2)? != 0 || body[4..12] != [0; 8] {
        return None;
    }
    if u16le(body, 12)? != ISF_LIST || body[14] != 1 {
        return None;
    }
    if u32le(body, 15)? != 0xFFFF_FFFF || u32le(body, 19)? != 0xFFFF_FFFF {
        return None;
    }
    let id_list_next = u32le(body, 23)?;
    if u16le(body, 27)? != 0 {
        return None;
    }
    Some(id_list_next)
}

#[derive(Debug, Clone)]
struct ParsedFeature11 {
    id_list: u32,
    range: (u32, u32, u32, u32),
    name: String,
    header_row: bool,
    totals_row: bool,
    columns: Vec<String>,
    column_ids: Vec<u32>,
    totals_fns: Vec<String>,
}

/// 仅提取候选开关，工作表读取完成后再绑定到验证通过的表格范围。
pub(crate) fn arrow_range(body: &[u8]) -> Option<(u32, u32, u32, u32)> {
    if u32le(body, 35 + 28)? & TABLE_GRBIT_AUTOFILTER_HDR != TABLE_GRBIT_AUTOFILTER_HDR {
        return None;
    }
    Some((u16le(body, 27)? as u32, u16le(body, 31)? as u32,
        u16le(body, 29)? as u32, u16le(body, 33)? as u32))
}

fn parse_feature(expected_rt: u16, body: &[u8]) -> Option<ParsedFeature11> {
    if body.len() < 35 + TABLE_FIXED_DATA_LEN as usize {
        return None;
    }
    let rt = u16le(body, 0)?;
    let grbit_frt = u16le(body, 2)?;
    if rt != expected_rt || grbit_frt & !0x0001 != 0 {
        return None;
    }
    let hdr_r1 = u16le(body, 4)?;
    let hdr_r2 = u16le(body, 6)?;
    let hdr_c1 = u16le(body, 8)?;
    let hdr_c2 = u16le(body, 10)?;

    let isf = u16le(body, 12)?;
    let res1 = body[14];
    let res2 = u32le(body, 15)?;
    let cref2 = u16le(body, 19)?;
    let cb_feat_data = u32le(body, 21)?;
    let res3 = u16le(body, 25)?;
    if isf != ISF_LIST || res1 != 0 || res2 != 0 || cref2 != 1 || res3 != 0 {
        return None;
    }
    let r1 = u16le(body, 27)?;
    let r2 = u16le(body, 29)?;
    let c1 = u16le(body, 31)?;
    let c2 = u16le(body, 33)?;
    if (hdr_r1, hdr_r2, hdr_c1, hdr_c2) != (r1, r2, c1, c2) {
        return None;
    }
    if r1 > r2 || c1 > c2 || c2 > BIFF8_MAX_COL as u16 {
        return None;
    }
    let feat_start = 35usize;
    if cb_feat_data != 0 && cb_feat_data as usize != body.len() - feat_start {
        return None;
    }

    // TableFeatureType fixed 64-byte header (MS-XLS §2.5.266).
    let lt = u32le(body, feat_start)?;
    let id_list = u32le(body, feat_start + 4)?;
    let crw_header = u32le(body, feat_start + 8)?;
    let crw_totals = u32le(body, feat_start + 12)?;
    let _id_field_next = u32le(body, feat_start + 16)?;
    let cb_fs_data = u32le(body, feat_start + 20)?;
    let _rup_build = u16le(body, feat_start + 24)?;
    let _unused_short = u16le(body, feat_start + 26)?;
    let grbit = u32le(body, feat_start + 28)?;
    let l_pos_stm_cache = u32le(body, feat_start + 32)?;
    let cb_stm_cache = u32le(body, feat_start + 36)?;
    let cch_stm_cache = u32le(body, feat_start + 40)?;
    let lem = u32le(body, feat_start + 44)?;
    let rgb_hash_param = body.get(feat_start + 48..feat_start + 64)?;

    // Only pure worksheet tables (`lt == 0`) with standard fixed header and no
    // external cache/SharePoint/XML/SingleCell/active-filter features are modeled.
    if lt != 0 || id_list == 0 || crw_header > 1 || crw_totals > 1 || cb_fs_data != TABLE_FIXED_DATA_LEN
    {
        return None;
    }
    let row_span = u32::from(r2) - u32::from(r1) + 1;
    if row_span < crw_header + crw_totals {
        return None;
    }
    if grbit & !TABLE_GRBIT_ALLOWED != 0 {
        return None;
    }
    if l_pos_stm_cache != 0
        || cb_stm_cache != 0
        || cch_stm_cache != 0
        || lem != 0
        || rgb_hash_param != [0u8; 16]
    {
        return None;
    }

    let mut pos = feat_start + TABLE_FIXED_DATA_LEN as usize;
    let name = read_xl_unicode_string(body, &mut pos)?;
    if name.is_empty() {
        return None;
    }
    let c_cols = usize::from(u16le(body, pos)?);
    pos += 2;
    let col_span = usize::from(c2 - c1) + 1;
    if c_cols == 0 || c_cols != col_span {
        return None;
    }
    let _str_list_id = read_xl_unicode_string(body, &mut pos)?;

    let mut columns = Vec::with_capacity(c_cols);
    let mut column_ids = Vec::with_capacity(c_cols);
    let mut totals_fns = Vec::with_capacity(c_cols);
    let mut seen_col_ids = HashSet::with_capacity(c_cols);

    for _ in 0..c_cols {
        if pos + 36 > body.len() {
            return None;
        }
        let id_field = u32le(body, pos)?;
        let lfdt = u32le(body, pos + 4)?;
        let lfxidt = u32le(body, pos + 8)?;
        let ilta = u32le(body, pos + 12)?;
        let cb_fmt_agg = u32le(body, pos + 16)?;
        let istn_agg = u32le(body, pos + 20)?;
        let col_grbit = u32le(body, pos + 24)?;
        let cb_fmt_insert_row = u32le(body, pos + 28)?;
        let istn_insert_row = u32le(body, pos + 32)?;
        pos += 36;

        if id_field == 0 || !seen_col_ids.insert(id_field) {
            return None;
        }
        if lfdt != 0 || lfxidt != 0 {
            return None;
        }
        let fn_name = ilta_to_totals_fn(ilta)?;
        if cb_fmt_agg != 0 || istn_agg != 0xFFFF_FFFF {
            return None;
        }
        if col_grbit & !COL_GRBIT_ALLOWED != 0 {
            return None;
        }
        if cb_fmt_insert_row != 0 || istn_insert_row != 0xFFFF_FFFF {
            return None;
        }

        let _str_field_name = read_xl_unicode_string(body, &mut pos)?;
        let caption = read_xl_unicode_string(body, &mut pos)?;
        if caption.is_empty() {
            return None;
        }

        // Feat11FieldDataItem 的 AutoFilter 数据只在该列标志置位时存在。
        // 旧文件在无标题行时也可能带空负载，不能把它读成下一列的 id。
        if col_grbit & COL_GRBIT_AUTOFILTER != 0
            || (crw_header == 0 && u32le(body, pos) == Some(0))
        {
            let size = u32le(body, pos)?;
            let tail = u16le(body, pos + 4)?;
            pos += 6;
            if size != 0 || !matches!(tail, 0 | 0xFFFF) {
                return None;
            }
        }

        column_ids.push(id_field);
        columns.push(caption);
        totals_fns.push(fn_name.to_owned());
    }

    // Must consume the entire payload with no unmodeled trailing extensions
    // (such as `Feat11RgInvalidCells` or `rgdwIdDeleted`).
    if pos != body.len() {
        return None;
    }

    let totals_row = crw_totals == 1;
    if !totals_row && totals_fns.iter().all(|f| f == "none") {
        totals_fns.clear();
    }

    Some(ParsedFeature11 {
        id_list,
        range: (u32::from(r1), u32::from(c1), u32::from(r2), u32::from(c2)),
        name,
        header_row: crw_header == 1,
        totals_row,
        columns,
        column_ids,
        totals_fns,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ParsedList12 {
    BlockLevel { id_list: u32 },
    TableStyle { id_list: u32, style_name: String },
    DisplayName { id_list: u32, display_name: String },
}

impl ParsedList12 {
    fn id_list(&self) -> u32 {
        match *self {
            Self::BlockLevel { id_list }
            | Self::TableStyle { id_list, .. }
            | Self::DisplayName { id_list, .. } => id_list,
        }
    }

    fn lsd(&self) -> u16 {
        match self {
            Self::BlockLevel { .. } => 0,
            Self::TableStyle { .. } => 1,
            Self::DisplayName { .. } => 2,
        }
    }
}

fn parse_list12(body: &[u8]) -> Option<ParsedList12> {
    if body.len() < 18 {
        return None;
    }
    if u16le(body, 0)? != LIST12 || u16le(body, 2)? != 0 || body[4..12] != [0; 8] {
        return None;
    }
    let lsd = u16le(body, 12)?;
    let id_list = u32le(body, 14)?;
    if id_list == 0 {
        return None;
    }
    let payload = &body[18..];
    match lsd {
        0 => {
            if payload == DEFAULT_LIST12_BLOCK_LEVEL {
                Some(ParsedList12::BlockLevel { id_list })
            } else {
                None
            }
        }
        1 => {
            let grbit = u16le(payload, 0)?;
            // `crate::table::Table` always writes `showFirstColumn=0, showLastColumn=0,
            // showRowStripes=1, showColumnStripes=0`. Ignore `unused1` / `fDefaultStyle (0x40)`
            // / `unused2`, matching both Excel (`0x0004`) and WPS (`0x0044`).
            if grbit & STYLE_CLIENT_STRIPE_MASK != STYLE_CLIENT_DEFAULT_STRIPES {
                return None;
            }
            let mut pos = 2usize;
            let style_name = read_xl_unicode_string(payload, &mut pos)?;
            if style_name.is_empty() || pos != payload.len() {
                return None;
            }
            Some(ParsedList12::TableStyle {
                id_list,
                style_name,
            })
        }
        2 => {
            let mut pos = 0usize;
            let display_name = read_xl_unicode_string(payload, &mut pos)?;
            let comment = read_xl_unicode_string(payload, &mut pos)?;
            if display_name.is_empty() || !comment.is_empty() || pos != payload.len() {
                return None;
            }
            Some(ParsedList12::DisplayName {
                id_list,
                display_name,
            })
        }
        _ => None,
    }
}

/// Returns `true` ONLY when this single BIFF8 table record can be losslessly decoded
/// into `crate::table::Table` and round-tripped back to BIFF8 without silent loss.
///
/// Supports `Feature12 (0x0878)` (emitted by WPS 12.0 when re-saving `totals_row = true`
/// tables) ONLY when it conforms to the exact same strict `isf == 5`, `lt == 0`, allowed
/// flags, `ilta 0..=8`, and default-DXF layout as `Feature11 (0x0872)`.
///
/// Unmodeled features (non-table `Feature12`, SharePoint/XML/Query lists, custom totals
/// formulas, calculated-column payloads, custom DXF overrides, table comments, or
/// truncated/continued single-chunk bodies) return `false`.
pub(crate) fn is_modeled_table_record(tag: u16, body: &[u8]) -> bool {
    match tag {
        FEATHDR11 => parse_feathdr11(body).is_some(),
        FEATURE11 => parse_feature(FEATURE11, body).is_some(),
        FEATURE12 => parse_feature(FEATURE12, body).is_some(),
        LIST12 => parse_list12(body).is_some(),
        _ => false,
    }
}

/// Assemble a top-level FRT record body together with any immediately following
/// `ContinueFrt11 (0x0875)`, `ContinueFrt12 (0x087F)`, or legacy `CONTINUE (0x003C)`
/// continuation chunks.
fn assemble_frt_continued<'a>(
    stream: &'a [u8],
    body_start: usize,
    len: usize,
    allow_frt11: bool,
    allow_frt12: bool,
) -> (Cow<'a, [u8]>, usize, bool) {
    let body_end = body_start + len;
    let mut next = body_end;
    let is_cont = |tag: u16| {
        tag == CONTINUE
            || (allow_frt11 && tag == CONTINUEFRT11)
            || (allow_frt12 && tag == CONTINUEFRT12)
    };
    if next + 4 > stream.len() || !u16le(stream, next).is_some_and(is_cont) {
        return (Cow::Borrowed(&stream[body_start..body_end]), next, true);
    }
    let mut buf = Vec::with_capacity(len.saturating_mul(2));
    buf.extend_from_slice(&stream[body_start..body_end]);
    let mut valid = true;
    while next + 4 <= stream.len() {
        let Some(ctag) = u16le(stream, next) else {
            break;
        };
        if !is_cont(ctag) {
            break;
        }
        let Some(clen) = u16le(stream, next + 2).map(usize::from) else {
            valid = false;
            break;
        };
        let cs = next + 4;
        let Some(ce) = cs.checked_add(clen).filter(|&e| e <= stream.len()) else {
            valid = false;
            next = stream.len();
            break;
        };
        let cbody = &stream[cs..ce];
        if ctag == CONTINUE {
            buf.extend_from_slice(cbody);
        } else {
            // `ContinueFrt11` / `ContinueFrt12` begins with a 12-byte `FrtHeader`.
            if cbody.len() < FRT_HEADER_LEN || u16le(cbody, 0) != Some(ctag) {
                valid = false;
            } else {
                buf.extend_from_slice(&cbody[FRT_HEADER_LEN..]);
            }
        }
        next = ce;
    }
    (Cow::Owned(buf), next, valid)
}

/// Decode all worksheet-level BIFF8 table objects (`FeatHdr11` + `Feature11` + `List12`)
/// from a worksheet substream (either a complete `BOF..EOF` substream or a raw top-level
/// record slice), ignoring any nested substreams (e.g., embedded Chart `BOF..EOF`).
///
/// Returns `(decoded_tables, all_modeled)`. `all_modeled` is `true` iff every table
/// record encountered on the worksheet was completely and losslessly decoded.
pub(crate) fn decode_sheet_tables(sheet_stream: &[u8], sheet: &Sheet) -> (Vec<Table>, bool) {
    let starts_with_bof = u16le(sheet_stream, 0) == Some(BOF);
    let mut pos = 0usize;
    let mut depth = 0usize;
    let mut all_modeled = true;
    let mut seen_feathdr11 = false;
    let mut tables: Vec<(u32, Table)> = Vec::new();
    let mut id_to_idx: HashMap<u32, usize> = HashMap::new();
    let mut seen_list12_lsd: HashSet<(u32, u16)> = HashSet::new();

    while pos + 4 <= sheet_stream.len() {
        let typ = u16le(sheet_stream, pos).unwrap();
        let len = usize::from(u16le(sheet_stream, pos + 2).unwrap());
        if typ == 0 && len == 0 && sheet_stream[pos..].iter().all(|&b| b == 0) {
            break;
        }
        let body_start = pos + 4;
        let Some(body_end) = body_start.checked_add(len).filter(|&e| e <= sheet_stream.len()) else {
            break;
        };

        if typ == BOF {
            depth += 1;
            pos = body_end;
            continue;
        }
        if typ == EOF {
            if starts_with_bof {
                if depth <= 1 {
                    break;
                }
                depth -= 1;
            } else {
                depth = depth.saturating_sub(1);
            }
            pos = body_end;
            continue;
        }

        let is_top_level = if starts_with_bof { depth == 1 } else { depth == 0 };
        if !is_top_level {
            pos = body_end;
            continue;
        }

        match typ {
            FEATHDR11 => {
                let body = &sheet_stream[body_start..body_end];
                if seen_feathdr11 || parse_feathdr11(body).is_none() {
                    all_modeled = false;
                }
                seen_feathdr11 = true;
                pos = body_end;
            }
            FEATURE11 | FEATURE12 => {
                let (payload, after, cont_ok) = assemble_frt_continued(
                    sheet_stream,
                    body_start,
                    len,
                    true,
                    typ == FEATURE12,
                );
                pos = after;
                if !cont_ok {
                    all_modeled = false;
                    continue;
                }
                let Some(parsed) = parse_feature(typ, &payload) else {
                    all_modeled = false;
                    continue;
                };
                if id_to_idx.contains_key(&parsed.id_list)
                    || tables
                        .iter()
                        .any(|(_, existing)| rects_overlap(existing.range, parsed.range))
                {
                    all_modeled = false;
                    continue;
                }
                let mut columns = parsed.columns;
                if parsed.header_row {
                    let (r1, c1, _, _) = parsed.range;
                    for (idx, col_name) in columns.iter_mut().enumerate() {
                        if col_name.is_empty() {
                            let hdr = sheet.value(r1, c1 + idx as u32).display();
                            if !hdr.is_empty() {
                                *col_name = hdr;
                            }
                        }
                    }
                }
                let table = Table {
                    name: parsed.name.clone(),
                    display: parsed.name,
                    range: parsed.range,
                    columns,
                    column_ids: parsed.column_ids,
                    header_row: parsed.header_row,
                    totals_row: parsed.totals_row,
                    style_name: "TableStyleMedium2".to_string(),
                    totals_fns: parsed.totals_fns,
                    calculated_columns: BTreeMap::new(),
                    filter: None,
                };
                let idx = tables.len();
                id_to_idx.insert(parsed.id_list, idx);
                tables.push((parsed.id_list, table));
            }
            LIST12 => {
                let (payload, after, cont_ok) =
                    assemble_frt_continued(sheet_stream, body_start, len, false, true);
                pos = after;
                if !cont_ok {
                    all_modeled = false;
                    continue;
                }
                let Some(parsed) = parse_list12(&payload) else {
                    all_modeled = false;
                    continue;
                };
                let id_list = parsed.id_list();
                let lsd = parsed.lsd();
                let Some(&idx) = id_to_idx.get(&id_list) else {
                    all_modeled = false;
                    continue;
                };
                if !seen_list12_lsd.insert((id_list, lsd)) {
                    all_modeled = false;
                    continue;
                }
                match parsed {
                    ParsedList12::BlockLevel { .. } => {}
                    ParsedList12::TableStyle { style_name, .. } => {
                        tables[idx].1.style_name = style_name;
                    }
                    ParsedList12::DisplayName { display_name, .. } => {
                        tables[idx].1.display = display_name;
                    }
                }
            }
            _ => {
                pos = body_end;
            }
        }
    }

    (tables.into_iter().map(|(_, t)| t).collect(), all_modeled)
}

fn validate_table_for_biff8(table: &Table) -> Result<()> {
    let (r1, c1, r2, c2) = table.range;
    ensure!(
        r1 <= r2 && c1 <= c2 && r2 <= BIFF8_MAX_ROW && c2 <= BIFF8_MAX_COL,
        "表格 {} 的区域超出 .xls 上限（65536 行 × 256 列）",
        table.name
    );
    let min_rows = u32::from(table.header_row) + u32::from(table.totals_row) + 1;
    ensure!(
        r2 - r1 + 1 >= min_rows,
        "表格 {} 的行数不足以容纳标题/数据/汇总行",
        table.name
    );
    let width = (c2 - c1 + 1) as usize;
    ensure!(
        !table.columns.is_empty() && table.columns.len() == width,
        "表格 {} 的列定义数量与区域列宽不一致",
        table.name
    );
    ensure!(
        valid_table_name(&table.name),
        "表格名称 {:?} 不符合 .xls 命名规范",
        table.name
    );
    let display = resolved_display_name(table);
    ensure!(
        valid_table_name(&display),
        "表格显示名称 {:?} 不符合 .xls 命名规范",
        display
    );
    ensure!(
        !table.style_name.contains('\0')
            && table.style_name.encode_utf16().count() <= MAX_NAME_UTF16_LEN,
        "表格 {} 的样式名称无法写入 .xls",
        table.name
    );
    let mut seen_cols = HashSet::with_capacity(width);
    for col in &table.columns {
        ensure!(
            valid_column_caption(col),
            "表格 {} 包含空列标题或超出 .xls 长度上限的列名",
            table.name
        );
        ensure!(
            seen_cols.insert(col.to_lowercase()),
            "表格 {} 存在重复列名 {:?}",
            table.name,
            col
        );
    }
    ensure!(
        table.totals_fns.len() <= width,
        "表格 {} 的汇总行函数数量超过列数",
        table.name
    );
    for func in &table.totals_fns {
        ensure!(
            totals_fn_to_ilta(func).is_some(),
            "表格 {} 的汇总行函数 {:?} 无法写入 .xls",
            table.name,
            func
        );
    }
    ensure!(
        table.calculated_columns.is_empty(),
        "表格 {} 包含计算列公式，无法由原生 .xls 写入器完整保存",
        table.name
    );
    if let Some(filter) = table.filter.as_deref() {
        ensure!(
            !filter.has_any_active() && table.filter_range() == Some(filter.range),
            "表格 {} 包含表格级筛选条件，无法由原生 .xls 写入器完整保存",
            table.name
        );
    }
    Ok(())
}

/// Per-table lossless BIFF8 writability check.
pub(crate) fn can_write_table(table: &Table) -> bool {
    validate_table_for_biff8(table).is_ok()
}

/// Per-workbook degraded BIFF8 table summary for `xls_write::lossy_features`.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct DegradedInfo {
    /// Degraded table identifiers in `Sheet!Table` form (failed validation, overlapping, or duplicate name).
    pub objects: Vec<String>,
    /// True when any workbook formula or defined name uses modern structured references (`Table[Col]` / `[@Col]`).
    pub has_structured_refs: bool,
}

impl DegradedInfo {
    pub(crate) fn is_empty(&self) -> bool {
        self.objects.is_empty() && !self.has_structured_refs
    }
}

/// Inspect all tables & structured references across `wb` and report any objects that cannot
/// be written losslessly into BIFF8 (`FeatHdr11`/`Feature11`/`List12`).
pub(crate) fn degraded_info(wb: &Workbook) -> DegradedInfo {
    let mut info = DegradedInfo::default();
    if wb.sheets.iter().all(|s| s.tables.is_empty()) {
        return info;
    }

    let mut seen_names: HashSet<String> = HashSet::new();
    for sheet in &wb.sheets {
        let mut accepted_ranges: Vec<(u32, u32, u32, u32)> = Vec::with_capacity(sheet.tables.len());
        for table in &sheet.tables {
            let name_key = table.name.to_lowercase();
            let display_key = resolved_display_name(table).to_lowercase();
            let overlaps = accepted_ranges
                .iter()
                .any(|&r| rects_overlap(r, table.range));
            let dup_name = seen_names.contains(&name_key) || seen_names.contains(&display_key);
            if can_write_table(table) && !overlaps && !dup_name {
                accepted_ranges.push(table.range);
                seen_names.insert(name_key);
                seen_names.insert(display_key);
            } else {
                let label = if table.name.is_empty() {
                    format!("{}!(未命名表格)", sheet.name)
                } else {
                    format!("{}!{}", sheet.name, table.name)
                };
                info.objects.push(label);
            }
        }
    }

    // BIFF8 `xls_formula` does not emit `PtgList (0x18 0x19)` structured references.
    'outer: for (si, sheet) in wb.sheets.iter().enumerate() {
        for (pos, cell) in sheet.formula_cells() {
            if let Some(fr) = cell.formula_ref()
                && fr.has_bracket()
            {
                let formula = fr.as_cow();
                if crate::table::expand_structured_at(
                    wb,
                    si,
                    Some(pos.row),
                    Some(pos.col),
                    formula.trim_start_matches('='),
                )
                .is_some()
                {
                    info.has_structured_refs = true;
                    break 'outer;
                }
            }
        }
    }
    if !info.has_structured_refs {
        for (_, scope, formula) in &wb.names {
            if formula.as_bytes().contains(&b'[')
                && crate::table::expand_structured(
                    wb,
                    scope.unwrap_or(0),
                    formula.trim_start_matches('='),
                )
                .is_some()
            {
                info.has_structured_refs = true;
                break;
            }
        }
    }

    info
}

/// Workbook-level lossless BIFF8 writability check for `xls_write::lossy_features`.
/// Returns `true` when there are no tables OR every table across all sheets can be
/// encoded losslessly into BIFF8 `FeatHdr11`/`Feature11`/`List12` AND no formula or
/// defined name in the workbook uses modern structured references (`Table[Col]` / `[@Col]`).
#[allow(dead_code)]
pub(crate) fn can_write(wb: &Workbook) -> bool {
    degraded_info(wb).is_empty()
}

fn push_record(out: &mut Vec<u8>, tag: u16, body: &[u8]) {
    debug_assert!(body.len() <= MAX_RECORD_BODY);
    out.extend_from_slice(&tag.to_le_bytes());
    out.extend_from_slice(&(body.len() as u16).to_le_bytes());
    out.extend_from_slice(body);
}

fn push_frt_record_continued(out: &mut Vec<u8>, tag: u16, cont_tag: u16, body: &[u8]) {
    if body.len() <= MAX_RECORD_BODY {
        push_record(out, tag, body);
        return;
    }
    push_record(out, tag, &body[..MAX_RECORD_BODY]);
    let mut rest = &body[MAX_RECORD_BODY..];
    let chunk_cap = MAX_RECORD_BODY - FRT_HEADER_LEN;
    let mut chunk_buf = Vec::with_capacity(MAX_RECORD_BODY);
    while !rest.is_empty() {
        let take = rest.len().min(chunk_cap);
        chunk_buf.clear();
        chunk_buf.extend_from_slice(&cont_tag.to_le_bytes());
        chunk_buf.extend_from_slice(&[0u8; 10]);
        chunk_buf.extend_from_slice(&rest[..take]);
        push_record(out, cont_tag, &chunk_buf);
        rest = &rest[take..];
    }
}

fn encode_feathdr11(id_list_next: u32) -> [u8; 29] {
    let mut body = [0u8; 29];
    body[0..2].copy_from_slice(&FEATHDR11.to_le_bytes());
    // grbitFrt = 0, reserved = 0 (bytes 2..12)
    body[12..14].copy_from_slice(&ISF_LIST.to_le_bytes());
    body[14] = 1;
    body[15..19].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    body[19..23].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    body[23..27].copy_from_slice(&id_list_next.to_le_bytes());
    // bytes 27..29 = 0
    body
}

/// 标准带表头下拉的 Feature11 记录。
fn encode_feature11_body(table: &Table, id_list: u32) -> Result<Vec<u8>> {
    encode_table_feature(table, id_list, table.header_row)
}

fn encode_table_feature(table: &Table, id_list: u32, arrows: bool) -> Result<Vec<u8>> {
    let (r1, c1, r2, c2) = table.range;
    let r1 = r1 as u16;
    let r2 = r2 as u16;
    let c1 = c1 as u16;
    let c2 = c2 as u16;

    let col_ids = table.stable_column_ids();
    let id_field_next = col_ids.iter().copied().max().unwrap_or(0).saturating_add(1);
    let mut grbit = TABLE_GRBIT_BASE_WRITE;
    if arrows {
        grbit |= TABLE_GRBIT_AUTOFILTER_HDR;
    }
    if table.totals_row {
        grbit |= TABLE_GRBIT_SHOWN_TOTAL_ROW;
    }

    let mut body = Vec::with_capacity(128 + table.columns.len() * 64);
    // FrtRefHeaderU (12 bytes)
    body.extend_from_slice(&FEATURE11.to_le_bytes());
    body.extend_from_slice(&0x0001u16.to_le_bytes()); // fFrtRef = 1
    for v in [r1, r2, c1, c2] {
        body.extend_from_slice(&v.to_le_bytes());
    }
    // SharedFeature header (15 bytes)
    body.extend_from_slice(&ISF_LIST.to_le_bytes());
    body.push(0); // reserved1
    body.extend_from_slice(&0u32.to_le_bytes()); // reserved2
    body.extend_from_slice(&1u16.to_le_bytes()); // cref2 = 1
    body.extend_from_slice(&0u32.to_le_bytes()); // cbFeatData = 0
    body.extend_from_slice(&0u16.to_le_bytes()); // reserved3
    // refs2[0] (8 bytes)
    for v in [r1, r2, c1, c2] {
        body.extend_from_slice(&v.to_le_bytes());
    }

    // TableFeatureType fixed 64-byte header
    body.extend_from_slice(&0u32.to_le_bytes()); // lt = 0 (worksheet table)
    body.extend_from_slice(&id_list.to_le_bytes());
    body.extend_from_slice(&u32::from(table.header_row).to_le_bytes()); // crwHeader
    body.extend_from_slice(&u32::from(table.totals_row).to_le_bytes()); // crwTotals
    body.extend_from_slice(&id_field_next.to_le_bytes());
    body.extend_from_slice(&TABLE_FIXED_DATA_LEN.to_le_bytes()); // cbFSData = 64
    body.extend_from_slice(&0u16.to_le_bytes()); // rupBuild
    body.extend_from_slice(&0u16.to_le_bytes()); // unusedShort
    body.extend_from_slice(&grbit.to_le_bytes());
    body.extend_from_slice(&[0u8; 32]); // lPosStmCache, cbStmCache, cchStmCache, lem, rgbHashParam

    // Table name + column count + strListId
    push_xl_unicode_string(&mut body, &table.name)?;
    body.extend_from_slice(&(table.columns.len() as u16).to_le_bytes());
    push_xl_unicode_string(&mut body, &id_list.to_string())?;

    // Column items (`Feat11FieldDataItem`)
    let col_grbit = if arrows {
        COL_GRBIT_AUTOFILTER
    } else {
        0
    };
    for (idx, caption) in table.columns.iter().enumerate() {
        let id_field = col_ids[idx];
        let fn_str = table
            .totals_fns
            .get(idx)
            .map(String::as_str)
            .unwrap_or("none");
        let ilta = totals_fn_to_ilta(fn_str)
            .ok_or_else(|| anyhow::anyhow!("表格 {} 的汇总行函数 {:?} 无法写入 .xls", table.name, fn_str))?;

        body.extend_from_slice(&id_field.to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes()); // lfdt
        body.extend_from_slice(&0u32.to_le_bytes()); // lfxidt
        body.extend_from_slice(&ilta.to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes()); // cbFmtAgg
        body.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes()); // istnAgg
        body.extend_from_slice(&col_grbit.to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes()); // cbFmtInsertRow
        body.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes()); // istnInsertRow
        push_xl_unicode_string(&mut body, "0")?; // strFieldName (matches Excel 16.0)
        push_xl_unicode_string(&mut body, caption)?; // strCaption
        if col_grbit & COL_GRBIT_AUTOFILTER != 0 {
            body.extend_from_slice(&0u32.to_le_bytes());
            body.extend_from_slice(&0xFFFFu16.to_le_bytes());
        }
    }

    Ok(body)
}

fn push_list12_header(out: &mut Vec<u8>, lsd: u16, id_list: u32) {
    out.extend_from_slice(&LIST12.to_le_bytes());
    out.extend_from_slice(&[0u8; 10]); // grbitFrt = 0, reserved = 0
    out.extend_from_slice(&lsd.to_le_bytes());
    out.extend_from_slice(&id_list.to_le_bytes());
}

fn encode_list12_block_level(id_list: u32) -> Vec<u8> {
    let mut body = Vec::with_capacity(18 + DEFAULT_LIST12_BLOCK_LEVEL.len());
    push_list12_header(&mut body, 0, id_list);
    body.extend_from_slice(&DEFAULT_LIST12_BLOCK_LEVEL);
    body
}

fn encode_list12_style(id_list: u32, style_name: &str) -> Result<Vec<u8>> {
    let effective = if style_name.is_empty() {
        "TableStyleMedium2"
    } else {
        style_name
    };
    let mut body = Vec::with_capacity(24 + effective.len() * 2);
    push_list12_header(&mut body, 1, id_list);
    body.extend_from_slice(&STYLE_CLIENT_DEFAULT_STRIPES.to_le_bytes());
    push_xl_unicode_string(&mut body, effective)?;
    ensure!(body.len() <= MAX_RECORD_BODY, "表格样式记录超过 BIFF8 长度上限");
    Ok(body)
}

fn encode_list12_display_name(id_list: u32, display_name: &str) -> Result<Vec<u8>> {
    let mut body = Vec::with_capacity(24 + display_name.len() * 2);
    push_list12_header(&mut body, 2, id_list);
    push_xl_unicode_string(&mut body, display_name)?;
    push_xl_unicode_string(&mut body, "")?; // empty stListComment
    ensure!(body.len() <= MAX_RECORD_BODY, "表格显示名记录超过 BIFF8 长度上限");
    Ok(body)
}

fn encode_validated_tables(tables: &[&Table], next_table_id: &mut u32) -> Result<Vec<u8>> {
    if tables.is_empty() {
        return Ok(Vec::new());
    }
    if *next_table_id == 0 {
        *next_table_id = 1;
    }

    let mut assigned_ids = Vec::with_capacity(tables.len());
    for _ in tables {
        let id = *next_table_id;
        *next_table_id = id
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("工作簿表格编号超出 BIFF8 上限"))?;
        assigned_ids.push(id);
    }
    let id_list_next = *next_table_id;

    let mut out = Vec::with_capacity(33 + tables.len() * 384);
    let hdr = encode_feathdr11(id_list_next);
    push_record(&mut out, FEATHDR11, &hdr);

    for (table, id_list) in tables.iter().zip(assigned_ids) {
        let feat_body = if table.filter.is_some() {
            encode_feature11_body(table, id_list)?
        } else {
            encode_table_feature(table, id_list, false)?
        };
        push_frt_record_continued(&mut out, FEATURE11, CONTINUEFRT11, &feat_body);

        let block_body = encode_list12_block_level(id_list);
        push_record(&mut out, LIST12, &block_body);

        let style_body = encode_list12_style(id_list, &table.style_name)?;
        push_record(&mut out, LIST12, &style_body);

        let display = resolved_display_name(table);
        let disp_body = encode_list12_display_name(id_list, &display)?;
        push_record(&mut out, LIST12, &disp_body);
    }

    Ok(out)
}

/// Encode all tables on `sheet` strictly into framed BIFF8 records (`FeatHdr11`, followed by
/// `Feature11` [+ `ContinueFrt11` if >8224 bytes] and `List12` `lsd=0,1,2` per table),
/// ready to append to the worksheet substream before `PROTECT`/`EOF`.
#[allow(dead_code)]
pub(crate) fn encode_sheet_tables(sheet: &Sheet, next_table_id: &mut u32) -> Result<Vec<u8>> {
    if sheet.tables.is_empty() {
        return Ok(Vec::new());
    }

    let mut seen_names: HashSet<String> = HashSet::with_capacity(sheet.tables.len() * 2);
    for (idx, table) in sheet.tables.iter().enumerate() {
        validate_table_for_biff8(table)?;
        for other in &sheet.tables[idx + 1..] {
            if rects_overlap(table.range, other.range) {
                bail!("工作表 {} 中存在重叠的表格区域", sheet.name);
            }
        }
        let name_key = table.name.to_lowercase();
        let display_key = resolved_display_name(table).to_lowercase();
        if seen_names.contains(&name_key) || seen_names.contains(&display_key) {
            bail!("工作表 {} 中存在重名的表格 {:?}", sheet.name, table.name);
        }
        seen_names.insert(name_key);
        seen_names.insert(display_key);
    }

    let refs: Vec<&Table> = sheet.tables.iter().collect();
    encode_validated_tables(&refs, next_table_id)
}

/// Encode every individually supported, non-overlapping, workbook-unique table on `sheet`,
/// skipping only unsupported tables (e.g. calculated columns, active table filters, out-of-bounds
/// ranges, overlapping ranges, or cross-sheet duplicate names) so unsupported tables on one sheet
/// never drop ordinary supported tables on other sheets.
pub(crate) fn encode_sheet_tables_supported(
    sheet: &Sheet,
    next_table_id: &mut u32,
    seen_names: &mut HashSet<String>,
) -> Result<Vec<u8>> {
    if sheet.tables.is_empty() {
        return Ok(Vec::new());
    }
    let mut accepted_ranges: Vec<(u32, u32, u32, u32)> = Vec::with_capacity(sheet.tables.len());
    let mut writable: Vec<&Table> = Vec::with_capacity(sheet.tables.len());
    for table in &sheet.tables {
        if !can_write_table(table) {
            continue;
        }
        if accepted_ranges
            .iter()
            .any(|&r| rects_overlap(r, table.range))
        {
            continue;
        }
        let name_key = table.name.to_lowercase();
        let display_key = resolved_display_name(table).to_lowercase();
        if seen_names.contains(&name_key) || seen_names.contains(&display_key) {
            continue;
        }
        accepted_ranges.push(table.range);
        seen_names.insert(name_key);
        seen_names.insert(display_key);
        writable.push(table);
    }
    encode_validated_tables(&writable, next_table_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Cell, Value};
    use crate::sort_filter::Filter;
    use std::path::Path;

    fn extract_sheet_substream(xls_path: &Path, target_sheet: &str) -> Vec<u8> {
        let stream = crate::cfb::read_workbook_stream_file(xls_path)
            .unwrap_or_else(|| panic!("failed to read Workbook stream from {}", xls_path.display()));
        let mut slots: Vec<(usize, String)> = Vec::new();
        let mut pos = 0usize;
        while pos + 4 <= stream.len() {
            let tag = u16le(&stream, pos).unwrap();
            let len = usize::from(u16le(&stream, pos + 2).unwrap());
            let body = &stream[pos + 4..pos + 4 + len];
            if tag == 0x0085 && body.len() >= 8 {
                let bof = u32le(body, 0).unwrap() as usize;
                let cch = usize::from(body[6]);
                let wide = body[7] & 1 != 0;
                let raw = &body[8..8 + cch * if wide { 2 } else { 1 }];
                let name = if wide {
                    let units: Vec<u16> = raw
                        .chunks_exact(2)
                        .map(|c| u16::from_le_bytes([c[0], c[1]]))
                        .collect();
                    String::from_utf16(&units).unwrap()
                } else {
                    raw.iter().copied().map(char::from).collect()
                };
                slots.push((bof, name));
            } else if tag == EOF {
                break;
            }
            pos += 4 + len;
        }
        slots.sort_by_key(|(off, _)| *off);
        let idx = slots
            .iter()
            .position(|(_, n)| n == target_sheet)
            .unwrap_or_else(|| panic!("sheet {target_sheet:?} not found in {slots:?}"));
        let start = slots[idx].0;
        let end = slots.get(idx + 1).map_or(stream.len(), |(o, _)| *o);
        stream[start..end].to_vec()
    }

    fn iter_top_level_records(stream: &[u8]) -> Vec<(u16, Vec<u8>)> {
        let mut out = Vec::new();
        let mut pos = 0usize;
        let mut depth = 0usize;
        let starts_with_bof = u16le(stream, 0) == Some(BOF);
        while pos + 4 <= stream.len() {
            let tag = u16le(stream, pos).unwrap();
            let len = usize::from(u16le(stream, pos + 2).unwrap());
            let body = &stream[pos + 4..pos + 4 + len];
            if tag == BOF {
                depth += 1;
            } else if tag == EOF {
                if starts_with_bof && depth <= 1 {
                    break;
                }
                depth = depth.saturating_sub(1);
            } else if (starts_with_bof && depth == 1) || (!starts_with_bof && depth == 0) {
                out.push((tag, body.to_vec()));
            }
            pos += 4 + len;
        }
        out
    }

    fn fixture_path(rel: &str) -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join(rel)
    }

    #[test]
    fn decodes_real_wps_recon_attendance_table_and_modeled_predicates() {
        let path = fixture_path("tests/fixtures/xls-m0/wps_recon_attendance.xls");
        let sub = extract_sheet_substream(&path, "合同超级表");
        let recs = iter_top_level_records(&sub);
        let table_recs: Vec<_> = recs
            .iter()
            .filter(|(t, _)| matches!(*t, FEATHDR11 | FEATURE11 | LIST12 | FEATURE12))
            .collect();
        assert_eq!(table_recs.len(), 4, "expected FeatHdr11 + Feature11 + 2x List12");
        for (tag, body) in &table_recs {
            assert!(
                is_modeled_table_record(*tag, body),
                "WPS record 0x{tag:04X} (len={}) should be modeled",
                body.len()
            );
        }

        let (tables, all_modeled) = decode_sheet_tables(&sub, &Sheet::new("合同超级表"));
        assert!(all_modeled);
        assert_eq!(tables.len(), 1);
        let t = &tables[0];
        assert_eq!(t.name, "合同台账表");
        assert_eq!(t.display, "合同台账表");
        assert_eq!(t.range, (0, 0, 8, 4));
        assert!(t.header_row);
        assert!(!t.totals_row);
        assert_eq!(
            t.columns,
            vec!["合同号", "供应商", "签订金额", "已付金额", "待付余额"]
        );
        assert_eq!(t.column_ids, vec![1, 2, 3, 4, 5]);
        assert_eq!(t.style_name, "TableStylePreset3_Accent1");
        assert!(t.totals_fns.is_empty());
        assert!(t.calculated_columns.is_empty());
        assert!(t.filter.is_none());

        // Re-encoding the decoded WPS table must round-trip back identically.
        let mut sheet = Sheet::new("合同超级表");
        sheet.tables.push(t.clone());
        let mut next_id = 1u32;
        let encoded = encode_sheet_tables(&sheet, &mut next_id).unwrap();
        let (re_tables, re_ok) = decode_sheet_tables(&encoded, &sheet);
        assert!(re_ok);
        assert_eq!(re_tables, vec![t.clone()]);
    }

    #[test]
    fn decodes_real_excel_features_table_and_modeled_predicates() {
        let path = fixture_path("tests/fixtures/qa01/formats/features.xls");
        let sub = extract_sheet_substream(&path, "Feat");
        let recs = iter_top_level_records(&sub);
        let table_recs: Vec<_> = recs
            .iter()
            .filter(|(t, _)| matches!(*t, FEATHDR11 | FEATURE11 | LIST12 | FEATURE12))
            .collect();
        assert_eq!(table_recs.len(), 5, "expected FeatHdr11 + Feature11 + 3x List12");
        for (tag, body) in &table_recs {
            assert!(
                is_modeled_table_record(*tag, body),
                "Excel record 0x{tag:04X} (len={}) should be modeled",
                body.len()
            );
        }

        let (tables, all_modeled) = decode_sheet_tables(&sub, &Sheet::new("Feat"));
        assert!(all_modeled);
        assert_eq!(tables.len(), 1);
        let t = &tables[0];
        assert_eq!(t.name, "T1");
        assert_eq!(t.display, "T1_");
        assert_eq!(t.range, (0, 0, 4, 1));
        assert!(t.header_row);
        assert!(!t.totals_row);
        assert_eq!(t.columns, vec!["名称", "金额"]);
        assert_eq!(t.column_ids, vec![1, 2]);
        assert_eq!(t.style_name, "TableStyleMedium2");
        assert!(t.totals_fns.is_empty());
        assert!(t.calculated_columns.is_empty());
        assert!(t.filter.is_none());

        // Re-encoding the decoded Excel table must produce byte-identical List12 records!
        let mut sheet = Sheet::new("Feat");
        sheet.tables.push(t.clone());
        let mut next_id = 1u32;
        let encoded = encode_sheet_tables(&sheet, &mut next_id).unwrap();
        let orig_list12: Vec<Vec<u8>> = table_recs
            .iter()
            .filter(|(tag, _)| *tag == LIST12)
            .map(|(_, body)| body.clone())
            .collect();
        let re_list12: Vec<Vec<u8>> = iter_top_level_records(&encoded)
            .into_iter()
            .filter(|(tag, _)| *tag == LIST12)
            .map(|(_, body)| body)
            .collect();
        assert_eq!(re_list12, orig_list12, "List12 records must match Excel 16.0 byte-for-byte");
    }

    #[test]
    fn roundtrips_multi_table_totals_headerless_and_cellref_display_names() {
        let mut sheet = Sheet::new("台账");
        sheet.tables.push(Table {
            name: "合同台账表".into(),
            display: "合同台账表".into(),
            range: (0, 0, 10, 8),
            columns: vec![
                "项".into(),
                "均值".into(),
                "计数".into(),
                "数值数".into(),
                "最大".into(),
                "最小".into(),
                "求和".into(),
                "标准差".into(),
                "方差".into(),
            ],
            column_ids: vec![10, 20, 30, 40, 50, 60, 70, 80, 90],
            header_row: true,
            totals_row: true,
            style_name: "TableStyleMedium7".into(),
            totals_fns: vec![
                "none".into(),
                "average".into(),
                "count".into(),
                "countNums".into(),
                "max".into(),
                "min".into(),
                "sum".into(),
                "stdDev".into(),
                "var".into(),
            ],
            calculated_columns: BTreeMap::new(),
            filter: None,
        });
        sheet.tables.push(Table {
            name: "T1".into(),
            display: String::new(), // should auto-sanitize to "T1_"
            range: (15, 0, 19, 1),
            columns: vec!["Key".into(), "Val".into()],
            column_ids: vec![1, 2],
            header_row: true,
            totals_row: false,
            style_name: String::new(), // defaults to TableStyleMedium2
            totals_fns: Vec::new(),
            calculated_columns: BTreeMap::new(),
            filter: None,
        });
        sheet.tables.push(Table {
            name: "NoHeader".into(),
            display: "NoHeader".into(),
            range: (25, 2, 27, 3),
            columns: vec!["C1".into(), "C2".into()],
            column_ids: vec![1, 2],
            header_row: false,
            totals_row: false,
            style_name: "TableStyleLight1".into(),
            totals_fns: Vec::new(),
            calculated_columns: BTreeMap::new(),
            filter: None,
        });

        let mut next_id = 1u32;
        let encoded = encode_sheet_tables(&sheet, &mut next_id).unwrap();
        assert_eq!(next_id, 4);

        let recs = iter_top_level_records(&encoded);
        // 1 FeatHdr11 + 3 * (1 Feature11 + 3 List12) = 13 records
        assert_eq!(recs.len(), 13);
        assert_eq!(recs[0].0, FEATHDR11);
        assert_eq!(parse_feathdr11(&recs[0].1), Some(4));
        for (tag, body) in &recs {
            assert!(body.len() <= MAX_RECORD_BODY);
            assert!(is_modeled_table_record(*tag, body), "tag=0x{tag:04X}");
        }

        let (decoded, all_modeled) = decode_sheet_tables(&encoded, &sheet);
        assert!(all_modeled);
        assert_eq!(decoded.len(), 3);
        assert_eq!(decoded[0], sheet.tables[0]);
        assert_eq!(decoded[1].name, "T1");
        assert_eq!(decoded[1].display, "T1_");
        assert_eq!(decoded[1].style_name, "TableStyleMedium2");
        assert_eq!(decoded[2], sheet.tables[2]);
    }

    #[test]
    fn roundtrips_wide_table_exceeding_8224_bytes_via_continuefrt11_and_legacy_continue() {
        let cols: Vec<String> = (0..180)
            .map(|i| format!("第{i:03}列_超长表头名称_用于触发八千二百二十四字节续接分片"))
            .collect();
        let mut sheet = Sheet::new("宽表");
        sheet.tables.push(Table {
            name: "宽表对象".into(),
            display: "宽表对象".into(),
            range: (0, 0, 5, 179),
            columns: cols.clone(),
            column_ids: (1..=180).collect(),
            header_row: true,
            totals_row: false,
            style_name: "TableStyleMedium2".into(),
            totals_fns: Vec::new(),
            calculated_columns: BTreeMap::new(),
            filter: None,
        });

        let mut next_id = 1u32;
        let encoded = encode_sheet_tables(&sheet, &mut next_id).unwrap();
        let recs = iter_top_level_records(&encoded);
        assert!(
            recs.iter().any(|(t, _)| *t == CONTINUEFRT11),
            "expected ContinueFrt11 (0x0875) for >8224B Feature11"
        );
        for (_, body) in &recs {
            assert!(body.len() <= MAX_RECORD_BODY);
        }

        let (decoded, all_modeled) = decode_sheet_tables(&encoded, &sheet);
        assert!(all_modeled);
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].columns, cols);
        assert_eq!(decoded[0].column_ids, (1..=180).collect::<Vec<u32>>());

        // Also verify legacy CONTINUE (0x003C) reassembly on decode.
        let mut legacy_stream = Vec::new();
        for (tag, body) in &recs {
            if *tag == CONTINUEFRT11 {
                push_record(&mut legacy_stream, CONTINUE, &body[FRT_HEADER_LEN..]);
            } else {
                push_record(&mut legacy_stream, *tag, body);
            }
        }
        let (decoded_legacy, legacy_ok) = decode_sheet_tables(&legacy_stream, &sheet);
        assert!(legacy_ok);
        assert_eq!(decoded_legacy, decoded);
    }

    #[test]
    fn rejects_unmodeled_and_malformed_table_records_honestly() {
        // 1. 20-byte stub Feature11 / List12 (as tested in biff8_m0_baseline)
        for tag in [FEATURE11, LIST12] {
            let mut stub = vec![0u8; 20];
            stub[0..2].copy_from_slice(&tag.to_le_bytes());
            assert!(!is_modeled_table_record(tag, &stub));
            let mut stream = Vec::new();
            push_record(&mut stream, tag, &stub);
            let (tables, ok) = decode_sheet_tables(&stream, &Sheet::new("S"));
            assert!(tables.is_empty());
            assert!(!ok);
        }

        // Start from a valid encoded table and mutate specific fields to unmodeled states.
        let base_table = Table {
            name: "Sales".into(),
            display: "Sales".into(),
            range: (0, 0, 3, 1),
            columns: vec!["Item".into(), "Amt".into()],
            column_ids: vec![1, 2],
            ..Default::default()
        };
        let valid_feat = encode_feature11_body(&base_table, 1).unwrap();
        assert!(is_modeled_table_record(FEATURE11, &valid_feat));

        // 2. Non-worksheet list type (SharePoint=1, XML=2, Query=3)
        for lt in [1u32, 2, 3] {
            let mut bad = valid_feat.clone();
            bad[35..39].copy_from_slice(&lt.to_le_bytes());
            assert!(!is_modeled_table_record(FEATURE11, &bad));
        }

        // 3. Unmodeled TableFeatureType flags (fAutoFilter=0x01, fLoadPldwIdDeleted=0x20, fSingleCell=0x100)
        for bit in [0x0001u32, 0x0008, 0x0020, 0x0100, 0x0400] {
            let mut bad = valid_feat.clone();
            let cur = u32le(&bad, 35 + 28).unwrap();
            bad[35 + 28..35 + 32].copy_from_slice(&(cur | bit).to_le_bytes());
            assert!(!is_modeled_table_record(FEATURE11, &bad));
        }

        // 4. Custom totals formula ilta=9, non-zero cbFmtAgg, or fLoadFmla/fLoadTotalFmla/fLoadTotalStr
        // Column 0 starts after 35 + 64 + (3+5 "Sales") + 2 (cCols) + (3+1 "1") = 113.
        let col0 = 35 + 64 + 8 + 2 + 4;
        {
            let mut bad = valid_feat.clone();
            bad[col0 + 12..col0 + 16].copy_from_slice(&9u32.to_le_bytes());
            assert!(!is_modeled_table_record(FEATURE11, &bad));
        }
        {
            let mut bad = valid_feat.clone();
            bad[col0 + 16..col0 + 20].copy_from_slice(&4u32.to_le_bytes());
            assert!(!is_modeled_table_record(FEATURE11, &bad));
        }
        for col_bit in [0x0004u32, 0x0008, 0x0080, 0x0200, 0x0400] {
            let mut bad = valid_feat.clone();
            let cur = u32le(&bad, col0 + 24).unwrap();
            bad[col0 + 24..col0 + 28].copy_from_slice(&(cur | col_bit).to_le_bytes());
            assert!(!is_modeled_table_record(FEATURE11, &bad));
        }

        // 5. Feature12 (0x0878) rejects mismatched rt, non-table isf, custom totals, calc-col, and stubs
        assert!(!is_modeled_table_record(FEATURE12, &valid_feat)); // rt is still 0x0872
        let mut f12_stub = vec![0u8; 20];
        f12_stub[0..2].copy_from_slice(&FEATURE12.to_le_bytes());
        assert!(!is_modeled_table_record(FEATURE12, &f12_stub));
        let mut f12_bad_isf = valid_feat.clone();
        f12_bad_isf[0..2].copy_from_slice(&FEATURE12.to_le_bytes());
        f12_bad_isf[12..14].copy_from_slice(&0x0002u16.to_le_bytes()); // isf != ISF_LIST
        assert!(!is_modeled_table_record(FEATURE12, &f12_bad_isf));
        let mut f12_total_str = valid_feat.clone();
        f12_total_str[0..2].copy_from_slice(&FEATURE12.to_le_bytes());
        let cur_c0 = u32le(&f12_total_str, col0 + 24).unwrap();
        f12_total_str[col0 + 24..col0 + 28].copy_from_slice(&(cur_c0 | 0x0400).to_le_bytes());
        assert!(!is_modeled_table_record(FEATURE12, &f12_total_str));

        // 6. List12 unmodeled variants
        let mut bad_block = encode_list12_block_level(1);
        bad_block[18..22].copy_from_slice(&1u32.to_le_bytes()); // cDxfHeader = 1
        assert!(!is_modeled_table_record(LIST12, &bad_block));

        let mut bad_style = encode_list12_style(1, "TableStyleMedium2").unwrap();
        bad_style[18..20].copy_from_slice(&0x0005u16.to_le_bytes()); // fFirstColumn | fRowStripes
        assert!(!is_modeled_table_record(LIST12, &bad_style));

        let mut comment_disp = Vec::new();
        push_list12_header(&mut comment_disp, 2, 1);
        push_xl_unicode_string(&mut comment_disp, "Sales").unwrap();
        push_xl_unicode_string(&mut comment_disp, "note").unwrap();
        assert!(!is_modeled_table_record(LIST12, &comment_disp));

        // 7. Orphan List12 with no matching Feature11 marks all_modeled = false
        let mut orphan_stream = Vec::new();
        let valid_style = encode_list12_style(99, "TableStyleMedium2").unwrap();
        assert!(is_modeled_table_record(LIST12, &valid_style));
        push_record(&mut orphan_stream, LIST12, &valid_style);
        let (tables, ok) = decode_sheet_tables(&orphan_stream, &Sheet::new("S"));
        assert!(tables.is_empty());
        assert!(!ok);

        // 8. Nested Chart BOF..EOF containing a Feature11 is ignored by decode_sheet_tables
        let mut nested_stream = Vec::new();
        let mut ws_bof = [0u8; 16];
        ws_bof[0..2].copy_from_slice(&0x0600u16.to_le_bytes());
        ws_bof[2..4].copy_from_slice(&0x0010u16.to_le_bytes());
        push_record(&mut nested_stream, BOF, &ws_bof);
        let mut chart_bof = [0u8; 16];
        chart_bof[0..2].copy_from_slice(&0x0600u16.to_le_bytes());
        chart_bof[2..4].copy_from_slice(&0x0020u16.to_le_bytes());
        push_record(&mut nested_stream, BOF, &chart_bof);
        push_record(&mut nested_stream, FEATURE11, &valid_feat);
        push_record(&mut nested_stream, EOF, &[]);
        push_record(&mut nested_stream, EOF, &[]);
        let (nested_tables, nested_ok) = decode_sheet_tables(&nested_stream, &Sheet::new("S"));
        assert!(nested_tables.is_empty());
        assert!(nested_ok);
    }

    #[test]
    fn can_write_honestly_flags_incompatibilities() {
        let mut wb = Workbook::new_blank();
        assert!(can_write(&wb));

        let base = Table {
            name: "Sales".into(),
            display: "Sales".into(),
            range: (0, 0, 5, 1),
            columns: vec!["Item".into(), "Amount".into()],
            column_ids: vec![1, 2],
            header_row: true,
            totals_row: false,
            style_name: "TableStyleMedium2".into(),
            totals_fns: Vec::new(),
            calculated_columns: BTreeMap::new(),
            filter: None,
        };
        wb.sheets[0].tables.push(base.clone());
        assert!(can_write(&wb));

        // Inactive matching table filter is lossless (header AutoFilter arrow only).
        wb.sheets[0].tables[0].filter = Some(Box::new(Filter::new(0, 0, 5, 1)));
        assert!(can_write(&wb));

        // Active table-owned filter criteria cannot be written into Feature11.
        let mut active_filter = Filter::new(0, 0, 5, 1);
        active_filter.allows.insert(0, ["A".to_string()].into_iter().collect());
        wb.sheets[0].tables[0].filter = Some(Box::new(active_filter));
        assert!(!can_write(&wb));
        wb.sheets[0].tables[0].filter = None;

        // Calculated columns -> false
        wb.sheets[0]
            .tables[0]
            .calculated_columns
            .insert("Amount".into(), "=A2*2".into());
        assert!(!can_write(&wb));
        wb.sheets[0].tables[0].calculated_columns.clear();

        // Custom totals function -> false
        wb.sheets[0].tables[0].totals_row = true;
        wb.sheets[0].tables[0].totals_fns = vec!["none".into(), "custom".into()];
        assert!(!can_write(&wb));
        wb.sheets[0].tables[0].totals_fns = vec!["none".into(), "sum".into()];
        assert!(can_write(&wb));
        wb.sheets[0].tables[0].totals_row = false;
        wb.sheets[0].tables[0].totals_fns.clear();

        // Out-of-bounds BIFF8 range -> false
        wb.sheets[0].tables[0].range = (0, 0, 70_000, 1);
        assert!(!can_write(&wb));
        wb.sheets[0].tables[0].range = (0, 255, 5, 256);
        assert!(!can_write(&wb));
        wb.sheets[0].tables[0].range = base.range;

        // Structured reference formula in cell -> false
        wb.sheets[0].set(
            6,
            1,
            Cell {
                value: Value::Number(0.0),
                formula: Some("=SUM(Sales[Amount])".into()),
            },
        );
        assert!(!can_write(&wb));
        wb.sheets[0].set(
            6,
            1,
            Cell {
                value: Value::Number(0.0),
                formula: Some("=SUM(B2:B6)".into()),
            },
        );
        assert!(can_write(&wb));

        // Structured reference in defined name -> false
        wb.names.push(("TotalAmt".into(), None, "SUM(Sales[Amount])".into()));
        assert!(!can_write(&wb));
        wb.names.clear();
        assert!(can_write(&wb));

        // Duplicate table name across sheets -> false
        let mut s2 = Sheet::new("Sheet2");
        s2.tables.push(Table {
            name: "sales".into(),
            display: "sales".into(),
            ..base.clone()
        });
        wb.sheets.push(s2);
        assert!(!can_write(&wb));
        wb.sheets.pop();

        // Overlapping tables on same sheet -> false
        wb.sheets[0].tables.push(Table {
            name: "Overlap".into(),
            display: "Overlap".into(),
            range: (3, 1, 8, 2),
            columns: vec!["A".into(), "B".into()],
            ..Default::default()
        });
        assert!(!can_write(&wb));
        wb.sheets[0].tables.pop();

        // Invalid table name (whitespace or leading digit) -> false
        wb.sheets[0].tables[0].name = "Bad Name".into();
        assert!(!can_write(&wb));
        wb.sheets[0].tables[0].name = "1Table".into();
        assert!(!can_write(&wb));
    }

    #[test]
    fn decodes_wps_feature12_totals_table_and_rejects_unmodeled_feature12() {
        // Mirror WPS 12.0 re-save of a totals_row=true Table (`RevenueTable`, A1:D4):
        // FeatHdr11 (0x0871) + Feature12 (0x0878, grbitFrt=0, grbit=0x009E0846, 6B zero tails) + 2x List12.
        let expected = Table {
            name: "RevenueTable".into(),
            display: "RevenueTable".into(),
            range: (0, 0, 3, 3),
            columns: vec!["部门".into(), "收入".into(), "成本".into(), "单数".into()],
            column_ids: vec![1, 2, 3, 4],
            header_row: true,
            totals_row: true,
            style_name: "TableStyleMedium2".into(),
            totals_fns: vec!["none".into(), "sum".into(), "average".into(), "count".into()],
            calculated_columns: BTreeMap::new(),
            filter: None,
        };

        let mut feat12 = encode_feature11_body(&expected, 1).unwrap();
        feat12[0..2].copy_from_slice(&FEATURE12.to_le_bytes());
        feat12[2..4].copy_from_slice(&0u16.to_le_bytes()); // WPS grbitFrt = 0
        feat12[35 + 28..35 + 32].copy_from_slice(&0x009E_0846u32.to_le_bytes()); // WPS totals grbit
        // Replace Excel's 0xFFFF column tail sentinels with WPS's 0x0000 sentinels
        let mut p = 35 + 64;
        let _ = read_xl_unicode_string(&feat12, &mut p).unwrap();
        p += 2; // cCols
        let _ = read_xl_unicode_string(&feat12, &mut p).unwrap();
        for _ in 0..4 {
            p += 36;
            let _ = read_xl_unicode_string(&feat12, &mut p).unwrap();
            let _ = read_xl_unicode_string(&feat12, &mut p).unwrap();
            feat12[p + 4..p + 6].copy_from_slice(&0x0000u16.to_le_bytes());
            p += 6;
        }
        assert_eq!(p, feat12.len());
        assert!(is_modeled_table_record(FEATURE12, &feat12));

        let mut stream = Vec::new();
        push_record(&mut stream, FEATHDR11, &encode_feathdr11(2));
        push_record(&mut stream, FEATURE12, &feat12);
        push_record(&mut stream, LIST12, &encode_list12_style(1, "TableStyleMedium2").unwrap());
        push_record(&mut stream, LIST12, &encode_list12_display_name(1, "RevenueTable").unwrap());

        let (tables, all_modeled) = decode_sheet_tables(&stream, &Sheet::new("Sheet1"));
        assert!(all_modeled);
        assert_eq!(tables, vec![expected.clone()]);

        // Also verify ContinueFrt12 (0x087F) reassembly for a split Feature12 record.
        let split = 120usize;
        let mut split_stream = Vec::new();
        push_record(&mut split_stream, FEATHDR11, &encode_feathdr11(2));
        push_record(&mut split_stream, FEATURE12, &feat12[..split]);
        let mut cont12 = Vec::with_capacity(FRT_HEADER_LEN + (feat12.len() - split));
        cont12.extend_from_slice(&CONTINUEFRT12.to_le_bytes());
        cont12.extend_from_slice(&[0u8; 10]);
        cont12.extend_from_slice(&feat12[split..]);
        push_record(&mut split_stream, CONTINUEFRT12, &cont12);
        push_record(&mut split_stream, LIST12, &encode_list12_style(1, "TableStyleMedium2").unwrap());
        push_record(&mut split_stream, LIST12, &encode_list12_display_name(1, "RevenueTable").unwrap());
        let (split_tables, split_ok) = decode_sheet_tables(&split_stream, &Sheet::new("Sheet1"));
        assert!(split_ok);
        assert_eq!(split_tables, vec![expected]);

        // Unmodeled Feature12 cases must still be rejected cleanly:
        // (a) external/SharePoint lt = 1
        let mut bad_lt = feat12.clone();
        bad_lt[35..39].copy_from_slice(&1u32.to_le_bytes());
        assert!(!is_modeled_table_record(FEATURE12, &bad_lt));
        // (b) trailing Excel 2007+ extension bytes
        let mut bad_tail = feat12.clone();
        bad_tail.extend_from_slice(&[0u8; 4]);
        assert!(!is_modeled_table_record(FEATURE12, &bad_tail));
        // (c) fLoadTotalFmla (0x0080) or ilta=9 (custom totals)
        let mut bad_total = feat12.clone();
        let col0 = 35 + 64 + (3 + "RevenueTable".len()) + 2 + (3 + 1);
        bad_total[col0 + 12..col0 + 16].copy_from_slice(&9u32.to_le_bytes());
        assert!(!is_modeled_table_record(FEATURE12, &bad_total));
        let mut bad_stream = Vec::new();
        push_record(&mut bad_stream, FEATURE12, &bad_total);
        let (bad_tables, bad_ok) = decode_sheet_tables(&bad_stream, &Sheet::new("Sheet1"));
        assert!(bad_tables.is_empty());
        assert!(!bad_ok);
    }

    #[test]
    fn encode_sheet_tables_supported_preserves_valid_tables_and_reports_degraded() {
        let valid_a = Table {
            name: "OrdersA".into(),
            display: "OrdersA".into(),
            range: (0, 0, 3, 2),
            columns: vec!["ID".into(), "Item".into(), "Amount".into()],
            column_ids: vec![1, 2, 3],
            header_row: true,
            totals_row: false,
            style_name: "TableStyleMedium2".into(),
            totals_fns: Vec::new(),
            calculated_columns: BTreeMap::new(),
            filter: None,
        };
        let mut bad_calc = valid_a.clone();
        bad_calc.name = "CalcB".into();
        bad_calc.display = "CalcB".into();
        bad_calc.calculated_columns.insert("Amount".into(), "=[@Amount]*2".into());

        let mut valid_b = valid_a.clone();
        valid_b.name = "ValidB".into();
        valid_b.display = "ValidB".into();
        valid_b.range = (0, 5, 3, 7);

        let mut dup_name = valid_a.clone();
        dup_name.name = "ordersa".into();
        dup_name.display = "ordersa".into();
        dup_name.range = (10, 0, 13, 2);

        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "SheetA".into();
        wb.sheets[0].tables.push(valid_a.clone());

        let mut sb = Sheet::new("SheetB");
        sb.tables.push(bad_calc);
        sb.tables.push(valid_b.clone());
        sb.tables.push(dup_name);
        wb.sheets.push(sb);

        assert!(!can_write(&wb));
        let info = degraded_info(&wb);
        assert!(!info.has_structured_refs);
        assert_eq!(
            info.objects,
            vec!["SheetB!CalcB".to_string(), "SheetB!ordersa".to_string()]
        );

        let mut next_id = 1u32;
        let mut seen = HashSet::new();
        let bytes_a = encode_sheet_tables_supported(&wb.sheets[0], &mut next_id, &mut seen).unwrap();
        let bytes_b = encode_sheet_tables_supported(&wb.sheets[1], &mut next_id, &mut seen).unwrap();
        assert_eq!(next_id, 3);

        let (dec_a, ok_a) = decode_sheet_tables(&bytes_a, &wb.sheets[0]);
        let (dec_b, ok_b) = decode_sheet_tables(&bytes_b, &wb.sheets[1]);
        assert!(ok_a && ok_b);
        assert_eq!(dec_a, vec![valid_a]);
        assert_eq!(dec_b, vec![valid_b]);
    }
}
