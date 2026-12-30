//! BIFF8 worksheet row-block rewriter (M1b).
//!
//! Rewrites a single BIFF8 worksheet substream (`BOF`..=`EOF`) to support variable-length
//! constant-cell edits while preserving every non-row-block record (including `MSODRAWING`,
//! `OBJ`, `TXO`, nested Chart `BOF..EOF` substreams, `NOTE`, `HLINK`, `CONDFMT`/`CF`/`CF12`,
//! `DVAL`/`DV`, `AUTOFILTER`, `Feature11`/`List12`, `SXVIEW`/`SXVD`, `PANE`, `WINDOW2`,
//! `PROTECT`/`PASSWORD`, `SETUP`, `HPageBreaks`, etc.) and every formula cell bundle
//! (`FORMULA` + `SHRFMLA`/`ARRAY`/`TABLE`/`STRING`/`CONTINUE`) verbatim.
//!
//! Supported constant-cell operations:
//! - Filling empty cells (overwriting `BLANK`, splitting `MULBLANK`, inserting into existing
//!   rows/blocks, or creating brand-new rows and brand-new 32-row blocks with `ROW` + `DBCELL`).
//! - Type widening / switching (`RK` -> `NUMBER`/`LABELSST`/`BOOLERR`, splitting `MULRK`
//!   around edited columns, `NUMBER`/`BOOLERR`/`LABEL`/`LABELSST` -> any constant type)
//!   while preserving each cell's original `ixfe`.
//! - Clearing constant cells (`Value::Empty`): retains `BLANK (0x0201)` with original `ixfe`
//!   whenever the cell carries a non-default style (or overrides a non-default row/column style),
//!   and removes the cell record otherwise.
//! - Recomputes `ROW (0x0208)` `colMic`/`colMac`, `DBCELL (0x00D7)` `dbRtrw`/`rgwOff`,
//!   `DIMENSIONS (0x0200)`, and resized `INDEX (0x020B)` (`rwMic`/`rwMac`, preserving WPS
//!   `ibnm=1829` or Excel `DefColWidth` slot verbatim and sizing `rgibRw` to `dbcell_count`).

use crate::formula::ErrKind;
use crate::model::Value;
use crate::xls_autofilter::{AUTOFILTER, AUTOFILTER12, AUTOFILTERINFO, CONTINUEFRT12, FILTERMODE};
use crate::xls_layout::{
    BOTTOMMARGIN, FOOTER, HCENTER, HEADER, HEADERFOOTER, HORIZONTALPAGEBREAKS, LEFTMARGIN,
    PRINTGRIDLINES, PRINTHEADERS, RIGHTMARGIN, SETUP, TOPMARGIN, VCENTER, VERTICALPAGEBREAKS,
    WSBOOL,
};
use anyhow::{Context, Result, bail, ensure};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;

const BOF: u16 = 0x0809;
const EOF: u16 = 0x000A;
const NOTE: u16 = 0x001C;
const SELECTION: u16 = 0x001D;
const PANE: u16 = 0x0041;
const DEF_COL_WIDTH: u16 = 0x0055;
const OBJ: u16 = 0x005D;
const INDEX: u16 = 0x020B;
const DIMENSIONS: u16 = 0x0200;
const DEFAULTROWHEIGHT: u16 = 0x0225;
const COLINFO: u16 = 0x007D;
const SCL: u16 = 0x00A0;
const MERGEDCELLS: u16 = 0x00E5;
const TXO: u16 = 0x01B6;
const HLINK: u16 = 0x01B8;
const DVAL: u16 = 0x01B2;
const HLINKTOOLTIP: u16 = 0x0800;
const SHEETEXT: u16 = 0x0862;
const FEATHEADR: u16 = 0x0867;
const WINDOW2: u16 = 0x023E;
const ROW: u16 = 0x0208;
const DBCELL: u16 = 0x00D7;
const BLANK: u16 = 0x0201;
const MULBLANK: u16 = 0x00BE;
const RK: u16 = 0x027E;
const MULRK: u16 = 0x00BD;
const NUMBER: u16 = 0x0203;
const LABELSST: u16 = 0x00FD;
const LABEL: u16 = 0x0204;
const RSTRING: u16 = 0x00D6;
const BOOLERR: u16 = 0x0205;
const FORMULA: u16 = 0x0006;
const STRING: u16 = 0x0207;
const SHRFMLA: u16 = 0x04BC;
const ARRAY_REC: u16 = 0x0221;
const TABLE_REC: u16 = 0x0236;
const CONTINUE: u16 = 0x003C;
const PROTECT: u16 = 0x0012;
const PASSWORD: u16 = 0x0013;
const PLS: u16 = 0x004D;
const GRIDSET: u16 = 0x0082;
const FEAT: u16 = 0x0868;

const MAX_BIFF_BODY: usize = 8224;
const MAX_MERGES_PER_RECORD: usize = 1027;
const MAX_PAGE_BREAKS_PER_RECORD: usize = 1023;
const DEFAULT_CELL_XF: u16 = 15;
/// WPS 12.0 default row height (13.5 pt = 270 twips) used only when the worksheet lacks
/// a `DEFAULTROWHEIGHT (0x0225)` record.
const FALLBACK_ROW_HEIGHT_TWIPS: u16 = 0x010E;
/// MS-XLS §2.4.221: `ROW.grbit` bit 8 (`reserved3`) MUST be 1.
const DEFAULT_ROW_GRBIT: u16 = 0x0100;
const MAX_BIFF8_ROW: u32 = u16::MAX as u32;
const MAX_BIFF8_COL: u32 = u8::MAX as u32;

/// Value edit for a single cell inside `WorksheetPatch`.
#[derive(Clone, Debug)]
pub(crate) enum CellValuePatch {
    /// Keep existing cell value/formula verbatim (used for style-only edits).
    KeepValue,
    /// Write a constant value (or clear when `Value::Empty`).
    Constant(Value),
    /// Write a compiled standalone `FORMULA (0x0006)` record (+ optional `STRING (0x0207)`).
    /// With `array`, the tokens go into a one-cell `ARRAY (0x0221)` record behind it.
    Formula {
        rgce: Vec<u8>,
        rgcb: Vec<u8>,
        array: bool,
        cached: Value,
    },
}

/// Combined value + optional style (`ixfe`) mutation for a single `(row, col)` cell.
#[derive(Clone, Debug)]
pub(crate) struct CellPatch {
    pub(crate) value: CellValuePatch,
    /// `Some(ixfe)` replaces the cell's `ixfe` (or inserts styled `BLANK` when empty).
    pub(crate) ixfe: Option<u16>,
}

/// Row height and visibility mutation (`ROW 0x0208`).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct RowLayoutPatch {
    pub(crate) outline_level: Option<u8>,
    /// `Some(Some(px))` sets explicit height in pixels; `Some(None)` resets to default height.
    pub(crate) height_px: Option<Option<f32>>,
    /// `Some(true)` clears `fUnsynced` (`auto_row_heights`); `Some(false)` sets `fUnsynced`.
    pub(crate) auto_height: Option<bool>,
    /// `Some(true)` hides the row (`fDyZero`); `Some(false)` unhides it.
    pub(crate) hidden: Option<bool>,
    /// `Some(Some(xf))` formats the whole row (`fGhostDirty`); `Some(None)` drops its format.
    pub(crate) ixfe: Option<Option<u16>>,
}

/// Column width and visibility mutation (`COLINFO 0x007D`).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ColLayoutPatch {
    pub(crate) outline_level: Option<u8>,
    /// `Some(Some(px))` sets explicit width in pixels; `Some(None)` resets to default width.
    pub(crate) width_px: Option<Option<f32>>,
    /// `Some(true)` hides the column (`fHidden`); `Some(false)` unhides it.
    pub(crate) hidden: Option<bool>,
    /// XF of the cells which are not stored in this column.
    pub(crate) ixfe: Option<u16>,
}

/// Target fields for patching `SETUP (0x00A1)` when any `SETUP` property changed.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SetupRecordPatch {
    pub(crate) paper: u16,
    pub(crate) scale: u16,
    pub(crate) landscape: bool,
    pub(crate) fit_width: u16,
    pub(crate) fit_height: u16,
    pub(crate) page_order_over_then_down: bool,
    pub(crate) first_page_number: Option<u32>,
    pub(crate) black_and_white: bool,
    pub(crate) draft: bool,
    pub(crate) print_comments: u8,
    pub(crate) print_errors: u8,
    /// `Some(v)` updates `numHdr` (offset 16..24); `None` preserves existing valid f64 bytes.
    pub(crate) header_margin: Option<f32>,
    /// Fallback `numHdr` if `SETUP` is synthesized or original bytes are invalid.
    pub(crate) fallback_header_margin: f32,
    /// `Some(v)` updates `numFtr` (offset 24..32); `None` preserves existing valid f64 bytes.
    pub(crate) footer_margin: Option<f32>,
    /// Fallback `numFtr` if `SETUP` is synthesized or original bytes are invalid.
    pub(crate) fallback_footer_margin: f32,
    /// True when `paper`, `landscape`, or `scale` changed: drops stale `PLS (0x004D)` DEVMODE.
    pub(crate) drop_pls: bool,
}

/// Field-granular BIFF8 worksheet `PageSetup` patch descriptor.
///
/// Only changed fields are populated (`Some(...)`), preserving untouched records
/// (such as existing `PLS`, 64-bit margin precision, and unrelated `WSBOOL` bits).
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct PageSetupPatch {
    pub(crate) headings: Option<bool>,
    pub(crate) gridlines: Option<bool>,
    pub(crate) fit_to_page: Option<bool>,
    /// Preserve existing WSBOOL summary bits unless an outline preference actually changed.
    pub(crate) update_outline_summary: bool,
    pub(crate) outline_summary_below: bool,
    pub(crate) outline_summary_right: bool,
    pub(crate) row_breaks: Option<Vec<u32>>,
    pub(crate) col_breaks: Option<Vec<u32>>,
    pub(crate) header: Option<String>,
    pub(crate) footer: Option<String>,
    pub(crate) center_h: Option<bool>,
    pub(crate) center_v: Option<bool>,
    /// `[left, right, top, bottom]` margins in inches (`0x0026..=0x0029`).
    pub(crate) margins: [Option<f32>; 4],
    /// `Some(...)` patches `SETUP (0x00A1)` (and drops stale `PLS` when needed).
    pub(crate) setup: Option<SetupRecordPatch>,
}

impl PageSetupPatch {
    pub(crate) fn is_empty(&self) -> bool {
        self.headings.is_none()
            && self.gridlines.is_none()
            && self.fit_to_page.is_none()
            && self.row_breaks.is_none()
            && self.col_breaks.is_none()
            && self.header.is_none()
            && self.footer.is_none()
            && self.center_h.is_none()
            && self.center_v.is_none()
            && self.margins.iter().all(Option::is_none)
            && self.setup.is_none()
    }
}

/// Cell-granular BIFF8 worksheet hyperlink patch (`HLINK 0x01B8` + `HLINKTOOLTIP 0x0800`).
///
/// Untouched `(row, col)` hyperlinks keep their original raw BIFF8 bytes verbatim (preserving
/// FileMoniker, UNC, displayName, targetFrameName, GUID, FILETIME, and existing tooltips).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct HyperlinkPatch {
    /// Cell coordinates whose existing `HLINK` and `HLINKTOOLTIP` records must be removed.
    pub(crate) removed: HashSet<(u32, u32)>,
    /// Cell coordinates whose `HLINK` (+ optional `HLINKTOOLTIP`) must be inserted or replaced.
    pub(crate) upserts: BTreeMap<(u32, u32), (Vec<u8>, Option<Vec<u8>>)>,
}

impl HyperlinkPatch {
    pub(crate) fn is_empty(&self) -> bool {
        self.removed.is_empty() && self.upserts.is_empty()
    }
}

/// Full Phase 2 incremental worksheet patch descriptor.
#[derive(Clone, Debug)]
pub(crate) struct WorksheetPatch {
    pub(crate) cells: HashMap<(u32, u32), CellPatch>,
    pub(crate) rows: HashMap<u32, RowLayoutPatch>,
    pub(crate) cols: HashMap<u32, ColLayoutPatch>,
    pub(crate) outline_gutters: Option<[u8; 8]>,
    /// `Some(merges)` rewrites all `MERGEDCELLS (0x00E5)` records (chunked at `<= 1027` per record).
    pub(crate) merges: Option<Vec<(u32, u32, u32, u32)>>,
    /// `Some(None)` removes freeze panes; `Some(Some((r, c)))` sets freeze panes at `(r, c)`.
    pub(crate) freeze: Option<Option<(u32, u32)>>,
    /// `Some(scale)` updates `SCL (0x00A0)` after the primary `WINDOW2` (`10..=400`; `100` removes `SCL`).
    pub(crate) zoom_scale: Option<u16>,
    /// Worksheet-level BIFF8 `PageSetup` record patch (`SETUP`, `MARGINS`, `WSBOOL`, `HEADER`/`FOOTER`, etc.).
    pub(crate) page: Option<PageSetupPatch>,
    /// Existing cell note text updates `(row, col) -> new_text` (patches `TXO` + `CONTINUE` only).
    pub(crate) note_texts: HashMap<(u32, u32), String>,
    /// `Some(None)` removes AutoFilter (`FILTERMODE`/`AUTOFILTERINFO`/`AUTOFILTER`);
    /// `Some(Some(recs))` replaces AutoFilter records with the encoded `(tag, body)` list.
    pub(crate) autofilter: Option<Option<Vec<(u16, Vec<u8>)>>>,
    /// Cell-granular `HLINK (0x01B8)` + `HLINKTOOLTIP (0x0800)` additions, edits, and deletions.
    pub(crate) hyperlinks: Option<HyperlinkPatch>,
    /// Default cell XF for newly inserted cells without an explicit/row/col style.
    pub(crate) default_cell_xf: u16,
}

impl Default for WorksheetPatch {
    fn default() -> Self {
        Self {
            cells: HashMap::new(),
            rows: HashMap::new(),
            cols: HashMap::new(),
            outline_gutters: None,
            merges: None,
            freeze: None,
            zoom_scale: None,
            page: None,
            note_texts: HashMap::new(),
            autofilter: None,
            hyperlinks: None,
            default_cell_xf: DEFAULT_CELL_XF,
        }
    }
}

impl WorksheetPatch {
    pub(crate) fn is_empty(&self) -> bool {
        self.cells.is_empty()
            && self.rows.is_empty()
            && self.cols.is_empty()
            && self.outline_gutters.is_none()
            && self.merges.is_none()
            && self.freeze.is_none()
            && self.zoom_scale.is_none()
            && self.page.as_ref().is_none_or(PageSetupPatch::is_empty)
            && self.note_texts.is_empty()
            && self.autofilter.is_none()
            && self.hyperlinks.as_ref().is_none_or(HyperlinkPatch::is_empty)
    }
}

/// Result of rewriting a single BIFF8 worksheet substream (`BOF`..=`EOF`).
#[derive(Debug, Clone)]
pub(crate) struct RewrittenSheet {
    /// Complete rewritten worksheet substream bytes (`BOF`..=`EOF` inclusive).
    ///
    /// If the original worksheet contained an `INDEX (0x020B)` record, it is emitted resized
    /// to `16 + 4 * dbcell_count` bytes with updated `rwMic`/`rwMac` at `[4..12]`, original
    /// bytes at `[12..16]` preserved verbatim (WPS `1829` or Excel `DefColWidth`), and
    /// `[16..]` zero-filled for `biff8_reloc` to populate with absolute stream offsets.
    pub(crate) bytes: Vec<u8>,
    /// Net delta in `LABELSST (0x00FD)` cell record count across this worksheet, used by
    /// the caller to update `SST.cstTotal`.
    pub(crate) sst_ref_delta: i64,
    /// Number of `DBCELL (0x00D7)` records emitted in `bytes`.
    #[allow(dead_code)]
    pub(crate) dbcell_count: usize,
}

#[inline]
fn u16le(b: &[u8], off: usize) -> Result<u16> {
    let slice = b.get(off..off + 2).context("BIFF8 工作表字段截断")?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

#[inline]
fn u32le(b: &[u8], off: usize) -> Result<u32> {
    let slice = b.get(off..off + 4).context("BIFF8 工作表字段截断")?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

/// Lossless BIFF8 RK encoder (covers all 4 RK modes and verifies bit-exact `f64` roundtrip,
/// including `-0.0` as IEEE float RK `0x8000_0000`).
#[inline]
pub(crate) fn encode_rk(value: f64) -> Option<u32> {
    if !value.is_finite() {
        return None;
    }
    let target = value.to_bits();
    for (scaled, bit) in [(value, 0u32), (value * 100.0, 1u32)] {
        let integer = scaled.round();
        if (-536_870_912.0..=536_870_911.0).contains(&integer) {
            let stored = integer as i32;
            let decoded = if bit == 1 {
                f64::from(stored) / 100.0
            } else {
                f64::from(stored)
            };
            if decoded.to_bits() == target {
                return Some(((stored as u32) << 2) | 2 | bit);
            }
        }
        let bits = scaled.to_bits();
        if (bits & 0x0000_0003_FFFF_FFFF) == 0 {
            let rk = ((bits >> 32) as u32) | bit;
            let raw_float = f64::from_bits(((rk as u64) & 0xFFFF_FFFC) << 32);
            let decoded = if bit == 1 {
                raw_float / 100.0
            } else {
                raw_float
            };
            if decoded.to_bits() == target {
                return Some(rk);
            }
        }
    }
    None
}

/// Lossless BIFF8 `BOOLERR` error code mapping. Modern OOXML-only errors (`#SPILL!`,
/// `#CALC!`, `#FIELD!`, circular) have no lossless BIFF8 representation and return `None`.
#[inline]
fn biff_error_code(e: ErrKind) -> Option<u8> {
    Some(match e {
        ErrKind::Null => 0x00,
        ErrKind::Div0 => 0x07,
        ErrKind::Value => 0x0F,
        ErrKind::Ref => 0x17,
        ErrKind::Name => 0x1D,
        ErrKind::Num => 0x24,
        ErrKind::Na => 0x2A,
        ErrKind::Spill | ErrKind::Calc | ErrKind::Field | ErrKind::Circular => return None,
    })
}

#[inline]
fn push_rec(out: &mut Vec<u8>, id: u16, body: &[u8]) -> Result<()> {
    let len = u16::try_from(body.len()).context("BIFF8 记录体超过 65535 字节")?;
    ensure!(len <= 8224, "BIFF8 记录体超过 8224 字节上限");
    out.extend_from_slice(&id.to_le_bytes());
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(body);
    Ok(())
}

#[inline]
fn emit_blank(out: &mut Vec<u8>, rw: u16, col: u16, ixfe: u16) {
    out.extend_from_slice(&BLANK.to_le_bytes());
    out.extend_from_slice(&6u16.to_le_bytes());
    out.extend_from_slice(&rw.to_le_bytes());
    out.extend_from_slice(&col.to_le_bytes());
    out.extend_from_slice(&ixfe.to_le_bytes());
}

fn emit_mulblank(out: &mut Vec<u8>, rw: u16, col_first: u16, xfs: &[u16]) {
    if xfs.is_empty() {
        return;
    }
    if xfs.len() == 1 {
        emit_blank(out, rw, col_first, xfs[0]);
        return;
    }
    let col_last = col_first + (xfs.len() as u16) - 1;
    let body_len = (6 + xfs.len() * 2) as u16;
    out.extend_from_slice(&MULBLANK.to_le_bytes());
    out.extend_from_slice(&body_len.to_le_bytes());
    out.extend_from_slice(&rw.to_le_bytes());
    out.extend_from_slice(&col_first.to_le_bytes());
    for &xf in xfs {
        out.extend_from_slice(&xf.to_le_bytes());
    }
    out.extend_from_slice(&col_last.to_le_bytes());
}

#[inline]
fn emit_rk(out: &mut Vec<u8>, rw: u16, col: u16, ixfe: u16, rk: u32) {
    out.extend_from_slice(&RK.to_le_bytes());
    out.extend_from_slice(&10u16.to_le_bytes());
    out.extend_from_slice(&rw.to_le_bytes());
    out.extend_from_slice(&col.to_le_bytes());
    out.extend_from_slice(&ixfe.to_le_bytes());
    out.extend_from_slice(&rk.to_le_bytes());
}

fn emit_mulrk(out: &mut Vec<u8>, rw: u16, col_first: u16, entries: &[(u16, u32)]) {
    if entries.is_empty() {
        return;
    }
    if entries.len() == 1 {
        let (xf, rk) = entries[0];
        emit_rk(out, rw, col_first, xf, rk);
        return;
    }
    let col_last = col_first + (entries.len() as u16) - 1;
    let body_len = (6 + entries.len() * 6) as u16;
    out.extend_from_slice(&MULRK.to_le_bytes());
    out.extend_from_slice(&body_len.to_le_bytes());
    out.extend_from_slice(&rw.to_le_bytes());
    out.extend_from_slice(&col_first.to_le_bytes());
    for &(xf, rk) in entries {
        out.extend_from_slice(&xf.to_le_bytes());
        out.extend_from_slice(&rk.to_le_bytes());
    }
    out.extend_from_slice(&col_last.to_le_bytes());
}

#[inline]
fn emit_number(out: &mut Vec<u8>, rw: u16, col: u16, ixfe: u16, n: f64) {
    out.extend_from_slice(&NUMBER.to_le_bytes());
    out.extend_from_slice(&14u16.to_le_bytes());
    out.extend_from_slice(&rw.to_le_bytes());
    out.extend_from_slice(&col.to_le_bytes());
    out.extend_from_slice(&ixfe.to_le_bytes());
    out.extend_from_slice(&n.to_le_bytes());
}

#[inline]
fn emit_labelsst(out: &mut Vec<u8>, rw: u16, col: u16, ixfe: u16, isst: u32) {
    out.extend_from_slice(&LABELSST.to_le_bytes());
    out.extend_from_slice(&10u16.to_le_bytes());
    out.extend_from_slice(&rw.to_le_bytes());
    out.extend_from_slice(&col.to_le_bytes());
    out.extend_from_slice(&ixfe.to_le_bytes());
    out.extend_from_slice(&isst.to_le_bytes());
}

#[inline]
fn emit_boolerr(out: &mut Vec<u8>, rw: u16, col: u16, ixfe: u16, val: u8, is_err: u8) {
    out.extend_from_slice(&BOOLERR.to_le_bytes());
    out.extend_from_slice(&8u16.to_le_bytes());
    out.extend_from_slice(&rw.to_le_bytes());
    out.extend_from_slice(&col.to_le_bytes());
    out.extend_from_slice(&ixfe.to_le_bytes());
    out.push(val);
    out.push(is_err);
}

/// Encode BIFF8 `FORMULA (0x0006)` 8-byte cached result field (`Xnum` / special union).
pub(crate) fn encode_formula_cached(val: &Value) -> Result<([u8; 8], Option<&str>)> {
    let mut b = [0u8; 8];
    match val {
        Value::Number(n) => {
            ensure!(n.is_finite(), "BIFF8 公式缓存值不支持 NaN 或无穷大");
            b.copy_from_slice(&n.to_le_bytes());
            Ok((b, None))
        }
        Value::Text(s) => {
            ensure!(
                s.encode_utf16().count() <= 32767,
                "公式结果文本超出 BIFF8 32767 字符上限"
            );
            b[0] = 0;
            b[6] = 0xFF;
            b[7] = 0xFF;
            Ok((b, Some(s.as_ref())))
        }
        Value::Bool(v) => {
            b[0] = 1;
            b[2] = u8::from(*v);
            b[6] = 0xFF;
            b[7] = 0xFF;
            Ok((b, None))
        }
        Value::Error(e) => {
            let code = biff_error_code(*e).context("BIFF8 公式缓存值不支持该错误类型")?;
            b[0] = 2;
            b[2] = code;
            b[6] = 0xFF;
            b[7] = 0xFF;
            Ok((b, None))
        }
        Value::Empty => {
            b[0] = 3;
            b[6] = 0xFF;
            b[7] = 0xFF;
            Ok((b, None))
        }
    }
}

/// Emit `STRING (0x0207)` + optional `CONTINUE (0x003C)` chunks for a formula's cached text.
pub(crate) fn emit_string_rec(out: &mut Vec<u8>, text: &str) -> Result<()> {
    let wide = !text.is_ascii();
    let encoded_utf16: Vec<u8>;
    let (cch, mut rem): (usize, &[u8]) = if wide {
        let mut buf = Vec::with_capacity(text.len() * 2);
        let mut count = 0usize;
        for u in text.encode_utf16() {
            buf.extend_from_slice(&u.to_le_bytes());
            count += 1;
        }
        encoded_utf16 = buf;
        (count, encoded_utf16.as_slice())
    } else {
        (text.len(), text.as_bytes())
    };
    ensure!(cch <= 32767, "公式结果文本超出 BIFF8 32767 字符上限");

    let mut body = Vec::with_capacity(3 + rem.len().min(MAX_BIFF_BODY - 3));
    body.extend_from_slice(&(cch as u16).to_le_bytes());
    body.push(u8::from(wide));
    let mut take = rem.len().min(MAX_BIFF_BODY - 3);
    if wide {
        take -= take % 2;
        if take >= 2 && take < rem.len() && (0xD8..=0xDB).contains(&rem[take - 1]) {
            take -= 2;
        }
    }
    body.extend_from_slice(&rem[..take]);
    push_rec(out, STRING, &body)?;
    rem = &rem[take..];

    while !rem.is_empty() {
        let mut ctake = rem.len().min(MAX_BIFF_BODY - 1);
        if wide {
            ctake -= ctake % 2;
            if ctake >= 2 && ctake < rem.len() && (0xD8..=0xDB).contains(&rem[ctake - 1]) {
                ctake -= 2;
            }
        }
        ensure!(ctake > 0, "STRING CONTINUE 字符切分空间不足");
        let mut cbody = Vec::with_capacity(1 + ctake);
        cbody.push(u8::from(wide));
        cbody.extend_from_slice(&rem[..ctake]);
        push_rec(out, CONTINUE, &cbody)?;
        rem = &rem[ctake..];
    }
    Ok(())
}

/// Emit a standalone `FORMULA (0x0006)` record, its one-cell `ARRAY (0x0221)` record when `array`,
/// and trailing `STRING (0x0207)` when cached is Text.
#[allow(clippy::too_many_arguments)]
fn emit_formula_cell(
    out: &mut Vec<u8>,
    rw: u16,
    col: u16,
    ixfe: u16,
    cached: &Value,
    rgce: &[u8],
    rgcb: &[u8],
    array: bool,
) -> Result<()> {
    let (cached_8, text_opt) = encode_formula_cached(cached)?;
    let exp = crate::xls_array::exp_token(rw, col);
    let array_body = array
        .then(|| {
            let col = u8::try_from(col).context("数组公式超出 .xls 的 256 列")?;
            crate::xls_array::array_record((rw, col, rw, col), rgce, rgcb)
        })
        .transpose()?;
    let (rgce, rgcb) = if array { (&exp[..], &[][..]) } else { (rgce, rgcb) };
    let total_len = 22usize
        .checked_add(rgce.len())
        .and_then(|v| v.checked_add(rgcb.len()))
        .context("FORMULA 记录长度溢出")?;
    ensure!(
        total_len <= MAX_BIFF_BODY,
        "FORMULA 记录体 ({total_len}) 超出 BIFF8 8224 字节上限"
    );
    let cce = u16::try_from(rgce.len()).context("FORMULA rgce 长度超出 u16")?;
    let mut body = Vec::with_capacity(total_len);
    body.extend_from_slice(&rw.to_le_bytes());
    body.extend_from_slice(&col.to_le_bytes());
    body.extend_from_slice(&ixfe.to_le_bytes());
    body.extend_from_slice(&cached_8);
    body.extend_from_slice(&0u16.to_le_bytes()); // grbit (fShrFmla = 0)
    body.extend_from_slice(&0u32.to_le_bytes()); // chn
    body.extend_from_slice(&cce.to_le_bytes());
    body.extend_from_slice(rgce);
    body.extend_from_slice(rgcb);
    push_rec(out, FORMULA, &body)?;
    if let Some(body) = array_body {
        push_rec(out, ARRAY_REC, &body)?;
    }
    if let Some(text) = text_opt {
        emit_string_rec(out, text)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn emit_materialized_formula_cell(
    out: &mut Vec<u8>,
    rw: u16,
    col: u16,
    ixfe: u16,
    cached_8: &[u8; 8],
    orig_grbit: u16,
    rgce: &[u8],
    rgcb: &[u8],
    raw_string_tail: &[u8],
) -> Result<()> {
    let total_len = 22usize
        .checked_add(rgce.len())
        .and_then(|v| v.checked_add(rgcb.len()))
        .context("物化公式记录长度溢出")?;
    ensure!(
        total_len <= MAX_BIFF_BODY,
        "物化共享公式后记录体 ({total_len}) 超出 BIFF8 8224 字节上限"
    );
    let cce = u16::try_from(rgce.len()).context("物化公式 rgce 长度超出 u16")?;
    let mut body = Vec::with_capacity(total_len);
    body.extend_from_slice(&rw.to_le_bytes());
    body.extend_from_slice(&col.to_le_bytes());
    body.extend_from_slice(&ixfe.to_le_bytes());
    body.extend_from_slice(cached_8);
    // Clear fShrFmla (0x0008) because this cell is now standalone.
    body.extend_from_slice(&(orig_grbit & !0x0008).to_le_bytes());
    body.extend_from_slice(&0u32.to_le_bytes());
    body.extend_from_slice(&cce.to_le_bytes());
    body.extend_from_slice(rgce);
    body.extend_from_slice(rgcb);
    push_rec(out, FORMULA, &body)?;
    out.extend_from_slice(raw_string_tail);
    Ok(())
}

/// Convert `SHRFMLA` `rgce` (anchored at `origin`) into standalone `rgce` for `cell`.
fn materialize_shrfmla_rgce(
    shr_rgce: &[u8],
    origin: (u16, u16),
    cell: (u16, u16),
) -> Result<Vec<u8>> {
    let mut out = shr_rgce.to_vec();
    let dr_origin = cell.0.wrapping_sub(origin.0);
    let dc_origin = (cell.1 as u8).wrapping_sub(origin.1 as u8);
    let mut i = 0usize;
    while i < out.len() {
        let len = crate::biff8_reloc::ptg_token_len(&out[i..])?;
        let tok = &mut out[i..i + len];
        let ptg = tok[0];
        if (0x20..=0x7F).contains(&ptg) {
            let class_bits = ptg & 0x60;
            let base = (ptg & 0x1F) | 0x20;
            match base {
                0x2C => {
                    // PtgRefN -> PtgRef (exact same 5 bytes)
                    let rw = u16le(tok, 1)?;
                    let cw = u16le(tok, 3)?;
                    let abs_r = if (cw & 0x8000) != 0 {
                        cell.0.wrapping_add(rw)
                    } else {
                        rw
                    };
                    let abs_c = if (cw & 0x4000) != 0 {
                        u16::from((cell.1 as u8).wrapping_add(cw as u8))
                    } else {
                        cw & 0x00FF
                    };
                    tok[0] = class_bits | 0x04;
                    tok[1..3].copy_from_slice(&abs_r.to_le_bytes());
                    tok[3..5].copy_from_slice(&((cw & 0xC000) | abs_c).to_le_bytes());
                }
                0x2D => {
                    // PtgAreaN -> PtgArea (exact same 9 bytes)
                    let r1 = u16le(tok, 1)?;
                    let r2 = u16le(tok, 3)?;
                    let c1_w = u16le(tok, 5)?;
                    let c2_w = u16le(tok, 7)?;
                    let ar1 = if (c1_w & 0x8000) != 0 {
                        cell.0.wrapping_add(r1)
                    } else {
                        r1
                    };
                    let ar2 = if (c2_w & 0x8000) != 0 {
                        cell.0.wrapping_add(r2)
                    } else {
                        r2
                    };
                    let ac1 = if (c1_w & 0x4000) != 0 {
                        u16::from((cell.1 as u8).wrapping_add(c1_w as u8))
                    } else {
                        c1_w & 0x00FF
                    };
                    let ac2 = if (c2_w & 0x4000) != 0 {
                        u16::from((cell.1 as u8).wrapping_add(c2_w as u8))
                    } else {
                        c2_w & 0x00FF
                    };
                    tok[0] = class_bits | 0x05;
                    tok[1..3].copy_from_slice(&ar1.to_le_bytes());
                    tok[3..5].copy_from_slice(&ar2.to_le_bytes());
                    tok[5..7].copy_from_slice(&((c1_w & 0xC000) | ac1).to_le_bytes());
                    tok[7..9].copy_from_slice(&((c2_w & 0xC000) | ac2).to_le_bytes());
                }
                0x24 => {
                    let rw = u16le(tok, 1)?;
                    let cw = u16le(tok, 3)?;
                    let abs_r = if (cw & 0x8000) != 0 {
                        rw.wrapping_add(dr_origin)
                    } else {
                        rw
                    };
                    let abs_c = if (cw & 0x4000) != 0 {
                        u16::from((cw as u8).wrapping_add(dc_origin))
                    } else {
                        cw & 0x00FF
                    };
                    tok[1..3].copy_from_slice(&abs_r.to_le_bytes());
                    tok[3..5].copy_from_slice(&((cw & 0xC000) | abs_c).to_le_bytes());
                }
                0x25 => {
                    let r1 = u16le(tok, 1)?;
                    let r2 = u16le(tok, 3)?;
                    let c1_w = u16le(tok, 5)?;
                    let c2_w = u16le(tok, 7)?;
                    let ar1 = if (c1_w & 0x8000) != 0 {
                        r1.wrapping_add(dr_origin)
                    } else {
                        r1
                    };
                    let ar2 = if (c2_w & 0x8000) != 0 {
                        r2.wrapping_add(dr_origin)
                    } else {
                        r2
                    };
                    let ac1 = if (c1_w & 0x4000) != 0 {
                        u16::from((c1_w as u8).wrapping_add(dc_origin))
                    } else {
                        c1_w & 0x00FF
                    };
                    let ac2 = if (c2_w & 0x4000) != 0 {
                        u16::from((c2_w as u8).wrapping_add(dc_origin))
                    } else {
                        c2_w & 0x00FF
                    };
                    tok[1..3].copy_from_slice(&ar1.to_le_bytes());
                    tok[3..5].copy_from_slice(&ar2.to_le_bytes());
                    tok[5..7].copy_from_slice(&((c1_w & 0xC000) | ac1).to_le_bytes());
                    tok[7..9].copy_from_slice(&((c2_w & 0xC000) | ac2).to_le_bytes());
                }
                0x3A => {
                    let rw = u16le(tok, 3)?;
                    let cw = u16le(tok, 5)?;
                    let abs_r = if (cw & 0x8000) != 0 {
                        rw.wrapping_add(dr_origin)
                    } else {
                        rw
                    };
                    let abs_c = if (cw & 0x4000) != 0 {
                        u16::from((cw as u8).wrapping_add(dc_origin))
                    } else {
                        cw & 0x00FF
                    };
                    tok[3..5].copy_from_slice(&abs_r.to_le_bytes());
                    tok[5..7].copy_from_slice(&((cw & 0xC000) | abs_c).to_le_bytes());
                }
                0x3B => {
                    let r1 = u16le(tok, 3)?;
                    let r2 = u16le(tok, 5)?;
                    let c1_w = u16le(tok, 7)?;
                    let c2_w = u16le(tok, 9)?;
                    let ar1 = if (c1_w & 0x8000) != 0 {
                        r1.wrapping_add(dr_origin)
                    } else {
                        r1
                    };
                    let ar2 = if (c2_w & 0x8000) != 0 {
                        r2.wrapping_add(dr_origin)
                    } else {
                        r2
                    };
                    let ac1 = if (c1_w & 0x4000) != 0 {
                        u16::from((c1_w as u8).wrapping_add(dc_origin))
                    } else {
                        c1_w & 0x00FF
                    };
                    let ac2 = if (c2_w & 0x4000) != 0 {
                        u16::from((c2_w as u8).wrapping_add(dc_origin))
                    } else {
                        c2_w & 0x00FF
                    };
                    tok[3..5].copy_from_slice(&ar1.to_le_bytes());
                    tok[5..7].copy_from_slice(&ar2.to_le_bytes());
                    tok[7..9].copy_from_slice(&((c1_w & 0xC000) | ac1).to_le_bytes());
                    tok[9..11].copy_from_slice(&((c2_w & 0xC000) | ac2).to_le_bytes());
                }
                _ => {}
            }
        }
        i += len;
    }
    Ok(out)
}

#[derive(Clone, Debug)]
struct ShrFmlaInfo {
    origin: (u16, u16),
    rect: (u16, u16, u16, u16), // r1, c1, r2, c2
    rgce: Vec<u8>,
    rgcb: Vec<u8>,
}

#[derive(Clone, Debug)]
struct FormulaBundleInfo {
    ixfe: u16,
    cached_8: [u8; 8],
    grbit: u16,
    ptg_exp: Option<(u16, u16)>,
    ptg_tbl: Option<(u16, u16)>,
    shrfmla: Option<ShrFmlaInfo>,
    array_rect: Option<(u16, u16, u16, u16)>,
    table_rect: Option<(u16, u16, u16, u16)>,
    string_tail: Range<usize>,
}

fn inspect_formula_bundle(rw: u16, col: u16, raw: &[u8]) -> Result<FormulaBundleInfo> {
    ensure!(raw.len() >= 26, "FORMULA 记录截断");
    let fid = u16le(raw, 0)?;
    let flen = usize::from(u16le(raw, 2)?);
    ensure!(fid == FORMULA && flen >= 22 && 4 + flen <= raw.len(), "FORMULA 记录头无效");
    let fbody = &raw[4..4 + flen];
    let ixfe = u16le(fbody, 4)?;
    let mut cached_8 = [0u8; 8];
    cached_8.copy_from_slice(&fbody[6..14]);
    let grbit = u16le(fbody, 14)?;
    let cce = usize::from(u16le(fbody, 20)?);
    let rgce_end = 22usize
        .checked_add(cce)
        .filter(|&e| e <= fbody.len())
        .context("FORMULA rgce 长度越界")?;
    let rgce = &fbody[22..rgce_end];
    let ptg_exp = if rgce.len() == 5 && rgce[0] == 0x01 {
        Some((u16le(rgce, 1)?, u16le(rgce, 3)?))
    } else {
        None
    };
    let ptg_tbl = if rgce.len() == 5 && rgce[0] == 0x02 {
        Some((u16le(rgce, 1)?, u16le(rgce, 3)?))
    } else {
        None
    };

    let mut shrfmla = None;
    let mut array_rect = None;
    let mut table_rect = None;
    let mut string_tail = raw.len()..raw.len();

    let mut p = 4 + flen;
    while p < raw.len() {
        let rec_start = p;
        let aid = u16le(raw, p)?;
        let alen = usize::from(u16le(raw, p + 2)?);
        let rec_end = p + 4 + alen;
        ensure!(rec_end <= raw.len(), "FORMULA 辅助记录 0x{aid:04X} 截断");
        let abody = &raw[p + 4..rec_end];
        p = rec_end;

        match aid {
            SHRFMLA => {
                let mut payload = abody.to_vec();
                while p < raw.len() && u16le(raw, p)? == CONTINUE {
                    let clen = usize::from(u16le(raw, p + 2)?);
                    let cend = p + 4 + clen;
                    ensure!(cend <= raw.len(), "SHRFMLA CONTINUE 截断");
                    payload.extend_from_slice(&raw[p + 4..cend]);
                    p = cend;
                }
                ensure!(payload.len() >= 10, "SHRFMLA 记录体过短");
                let r1 = u16le(&payload, 0)?;
                let r2 = u16le(&payload, 2)?;
                let c1 = u16::from(payload[4]);
                let c2 = u16::from(payload[5]);
                let scce = usize::from(u16le(&payload, 8)?);
                let s_end = 10usize
                    .checked_add(scce)
                    .filter(|&e| e <= payload.len())
                    .context("SHRFMLA rgce 长度越界")?;
                shrfmla = Some(ShrFmlaInfo {
                    origin: (rw, col),
                    rect: (r1, c1, r2, c2),
                    rgce: payload[10..s_end].to_vec(),
                    rgcb: payload[s_end..].to_vec(),
                });
            }
            ARRAY_REC => {
                ensure!(abody.len() >= 6, "ARRAY 记录体过短");
                let r1 = u16le(abody, 0)?;
                let r2 = u16le(abody, 2)?;
                let c1 = u16::from(abody[4]);
                let c2 = u16::from(abody[5]);
                array_rect = Some((r1, c1, r2, c2));
                while p < raw.len() && u16le(raw, p)? == CONTINUE {
                    let clen = usize::from(u16le(raw, p + 2)?);
                    p += 4 + clen;
                }
            }
            TABLE_REC => {
                ensure!(abody.len() >= 6, "TABLE 记录体过短");
                let r1 = u16le(abody, 0)?;
                let r2 = u16le(abody, 2)?;
                let c1 = u16::from(abody[4]);
                let c2 = u16::from(abody[5]);
                table_rect = Some((r1, c1, r2, c2));
            }
            STRING => {
                let mut tail_end = rec_end;
                while p < raw.len() && u16le(raw, p)? == CONTINUE {
                    let clen = usize::from(u16le(raw, p + 2)?);
                    tail_end = p + 4 + clen;
                    p = tail_end;
                }
                string_tail = rec_start..tail_end;
            }
            CONTINUE => {}
            _ => {}
        }
    }

    Ok(FormulaBundleInfo {
        ixfe,
        cached_8,
        grbit,
        ptg_exp,
        ptg_tbl,
        shrfmla,
        array_rect,
        table_rect,
        string_tail,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ColState {
    pub(crate) coldx: u16,
    pub(crate) ixfe: u16,
    pub(crate) grbit: u16,
    pub(crate) reserved: u16,
}

fn px_to_row_twips(px: f32) -> u16 {
    let mut tw = (px * 15.0).round().clamp(20.0, 8190.0) as u16;
    // xls_layout.rs treats 0x00FF (255 twips) as Excel's default-height sentinel.
    if tw == 0x00FF {
        tw = 0x0100;
    }
    tw
}

fn default_coldx() -> u16 {
    crate::xls_layout::DEFAULT_COLDX
}

fn px_to_coldx(px: f32) -> u16 {
    let chars = ((px - 5.0) / 8.0).max(0.0);
    (chars * 256.0).round().clamp(1.0, 65535.0) as u16
}

pub(crate) fn build_colinfo_bytes(
    col_states: &[Option<ColState>; 256],
    col256_marker: Option<ColState>,
) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut runs: Vec<(u16, u16, ColState)> = Vec::new();
    let mut c = 0usize;
    while c < 256 {
        if let Some(st) = col_states[c] {
            let start = c as u16;
            let mut end = start;
            while c + 1 < 256 && col_states[c + 1] == Some(st) {
                c += 1;
                end = c as u16;
            }
            runs.push((start, end, st));
        }
        c += 1;
    }
    let mut trailing_256 = col256_marker;
    if let (Some(last_run), Some(m256)) = (runs.last_mut(), trailing_256)
        && last_run.1 == 255
        && last_run.2 == m256
    {
        last_run.1 = 256;
        trailing_256 = None;
    }
    if let Some(m256) = trailing_256 {
        runs.push((256, 256, m256));
    }
    for (c1, c2, st) in runs {
        let mut body = [0u8; 12];
        body[0..2].copy_from_slice(&c1.to_le_bytes());
        body[2..4].copy_from_slice(&c2.to_le_bytes());
        body[4..6].copy_from_slice(&st.coldx.to_le_bytes());
        body[6..8].copy_from_slice(&st.ixfe.to_le_bytes());
        body[8..10].copy_from_slice(&st.grbit.to_le_bytes());
        body[10..12].copy_from_slice(&st.reserved.to_le_bytes());
        push_rec(&mut out, COLINFO, &body)?;
    }
    Ok(out)
}

fn build_mergedcells_bytes(merges: &[(u32, u32, u32, u32)]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    for chunk in merges.chunks(MAX_MERGES_PER_RECORD) {
        let mut body = Vec::with_capacity(2 + chunk.len() * 8);
        body.extend_from_slice(&(chunk.len() as u16).to_le_bytes());
        for &(r1, c1, r2, c2) in chunk {
            ensure!(
                r1 <= r2 && r2 <= MAX_BIFF8_ROW && c1 <= c2 && c2 <= MAX_BIFF8_COL,
                "合并单元格区间 ({r1},{c1})..({r2},{c2}) 超出 BIFF8 范围"
            );
            body.extend_from_slice(&(r1 as u16).to_le_bytes());
            body.extend_from_slice(&(r2 as u16).to_le_bytes());
            body.extend_from_slice(&(c1 as u16).to_le_bytes());
            body.extend_from_slice(&(c2 as u16).to_le_bytes());
        }
        push_rec(&mut out, MERGEDCELLS, &body)?;
    }
    Ok(out)
}

fn build_pane_record(r: u32, c: u32) -> Result<Vec<u8>> {
    ensure!(r <= MAX_BIFF8_ROW && c <= MAX_BIFF8_COL, "冻结窗格超出 BIFF8 范围");
    let pnn: u16 = if r == 0 {
        1
    } else if c == 0 {
        2
    } else {
        0
    };
    let mut body = [0u8; 10];
    body[0..2].copy_from_slice(&(c as u16).to_le_bytes());
    body[2..4].copy_from_slice(&(r as u16).to_le_bytes());
    body[4..6].copy_from_slice(&(r as u16).to_le_bytes());
    body[6..8].copy_from_slice(&(c as u16).to_le_bytes());
    body[8..10].copy_from_slice(&pnn.to_le_bytes());
    let mut rec = Vec::with_capacity(14);
    push_rec(&mut rec, PANE, &body)?;
    Ok(rec)
}

fn build_scl_record(zoom: u16) -> Result<Vec<u8>> {
    ensure!((10..=400).contains(&zoom), "工作表缩放比例 {zoom}% 超出 BIFF8 有效范围 10..=400");
    let mut body = [0u8; 4];
    body[0..2].copy_from_slice(&zoom.to_le_bytes());
    body[2..4].copy_from_slice(&100u16.to_le_bytes());
    let mut rec = Vec::with_capacity(8);
    push_rec(&mut rec, SCL, &body)?;
    Ok(rec)
}

fn validate_page_setup_patch(p: &PageSetupPatch) -> Result<()> {
    for &m_opt in &p.margins {
        if let Some(m) = m_opt {
            ensure!(
                m.is_finite() && (0.0..=50.0).contains(&f64::from(m)),
                "页边距值 {m} 超出 BIFF8 有效范围 0..=50 英寸"
            );
        }
    }
    if let Some(ref h) = p.header {
        crate::xls_layout::check_print_text("页眉", h)?;
    }
    if let Some(ref f) = p.footer {
        crate::xls_layout::check_print_text("页脚", f)?;
    }
    if let Some(ref rbs) = p.row_breaks {
        ensure!(
            rbs.iter().all(|&r| (1..=MAX_BIFF8_ROW).contains(&r)),
            "水平分页符超出 BIFF8 有效行范围 2..=65536"
        );
    }
    if let Some(ref cbs) = p.col_breaks {
        ensure!(
            cbs.iter().all(|&c| (1..=MAX_BIFF8_COL).contains(&c)),
            "垂直分页符超出 BIFF8 有效列范围 B..=IV"
        );
    }
    if let Some(ref sp) = p.setup {
        ensure!(sp.paper > 0, "纸张编号 {} 无效，无法写回 BIFF8", sp.paper);
        ensure!(
            (10..=400).contains(&sp.scale),
            "打印缩放比例 {}% 超出 BIFF8 有效范围 10..=400",
            sp.scale
        );
        ensure!(
            sp.print_comments <= 2,
            "批注打印选项 {} 超出 BIFF8 有效范围",
            sp.print_comments
        );
        ensure!(
            sp.print_errors <= 3,
            "错误值打印选项 {} 超出 BIFF8 有效范围",
            sp.print_errors
        );
        crate::xls_layout::check_first_page_number(sp.first_page_number)?;
        for m in [
            sp.header_margin.unwrap_or(sp.fallback_header_margin),
            sp.footer_margin.unwrap_or(sp.fallback_footer_margin),
        ] {
            ensure!(
                m.is_finite() && (0.0..=50.0).contains(&f64::from(m)),
                "页眉/页脚边距值 {m} 超出 BIFF8 有效范围 0..=50 英寸"
            );
        }
    }
    Ok(())
}

fn build_u16_rec(id: u16, value: u16) -> Result<Vec<u8>> {
    let mut rec = Vec::with_capacity(6);
    push_rec(&mut rec, id, &value.to_le_bytes())?;
    Ok(rec)
}

fn build_f64_rec(id: u16, value: f32) -> Result<Vec<u8>> {
    let mut rec = Vec::with_capacity(12);
    push_rec(&mut rec, id, &f64::from(value).to_le_bytes())?;
    Ok(rec)
}

fn build_header_footer_rec(id: u16, text: &str, had_existing: bool) -> Result<Vec<u8>> {
    if text.is_empty() {
        if had_existing {
            let mut rec = Vec::with_capacity(4);
            push_rec(&mut rec, id, &[])?;
            return Ok(rec);
        }
        return Ok(Vec::new());
    }
    let mut body = Vec::with_capacity(3 + text.len() * 2);
    if text.is_ascii() {
        let cch = u16::try_from(text.len()).context("页眉/页脚长度超出 u16")?;
        body.extend_from_slice(&cch.to_le_bytes());
        body.push(0);
        body.extend_from_slice(text.as_bytes());
    } else {
        let units: Vec<u16> = text.encode_utf16().collect();
        let cch = u16::try_from(units.len()).context("页眉/页脚 UTF-16 长度超出 u16")?;
        body.extend_from_slice(&cch.to_le_bytes());
        body.push(1);
        for u in units {
            body.extend_from_slice(&u.to_le_bytes());
        }
    }
    let mut rec = Vec::with_capacity(4 + body.len());
    push_rec(&mut rec, id, &body)?;
    Ok(rec)
}

fn build_page_breaks_bytes(id: u16, breaks: &[u32], is_row: bool) -> Result<Vec<u8>> {
    let mut vals: Vec<u16> = breaks.iter().copied().map(|v| v as u16).collect();
    vals.sort_unstable();
    vals.dedup();
    if vals.is_empty() {
        return Ok(Vec::new());
    }
    let span_end: u16 = if is_row { 255 } else { 65535 };
    let mut out = Vec::with_capacity(vals.len() * 6 + 8);
    for chunk in vals.chunks(MAX_PAGE_BREAKS_PER_RECORD) {
        let mut body = Vec::with_capacity(2 + chunk.len() * 6);
        body.extend_from_slice(&(chunk.len() as u16).to_le_bytes());
        for &v in chunk {
            body.extend_from_slice(&v.to_le_bytes());
            body.extend_from_slice(&0u16.to_le_bytes());
            body.extend_from_slice(&span_end.to_le_bytes());
        }
        push_rec(&mut out, id, &body)?;
    }
    Ok(out)
}

fn build_wsbool_rec(
    orig_body: Option<&[u8]>,
    fit_to_page: bool,
    update_outline_summary: bool,
    outline_summary_below: bool,
    outline_summary_right: bool,
) -> Result<Vec<u8>> {
    let mut body = if let Some(orig) = orig_body {
        ensure!(orig.len() >= 2, "WSBOOL 记录长度无效");
        orig.to_vec()
    } else {
        let init: u16 = 0x0401
            | (u16::from(outline_summary_below) << 6)
            | (u16::from(outline_summary_right) << 7);
        init.to_le_bytes().to_vec()
    };
    let mut bits = u16le(&body, 0)?;
    if update_outline_summary {
        bits = (bits & !0x00c0) | (u16::from(outline_summary_below) << 6)
            | (u16::from(outline_summary_right) << 7);
    }
    if fit_to_page {
        bits |= 0x0100;
    } else {
        bits &= !0x0100;
    }
    body[0..2].copy_from_slice(&bits.to_le_bytes());
    let mut rec = Vec::with_capacity(4 + body.len());
    push_rec(&mut rec, WSBOOL, &body)?;
    Ok(rec)
}

/// Build patched `SETUP (0x00A1)` record bytes and return `(record_bytes, old_no_pls)`.
fn build_setup_rec(orig_body: Option<&[u8]>, sp: &SetupRecordPatch) -> Result<(Vec<u8>, bool)> {
    let mut old_no_pls = false;
    let mut body = if let Some(orig) = orig_body {
        ensure!(orig.len() >= 34, "SETUP 记录长度无效");
        let old_grbit = u16le(orig, 10)?;
        old_no_pls = (old_grbit & 0x0004) != 0;
        orig.to_vec()
    } else {
        vec![0u8; 34]
    };
    let had_valid_orig = orig_body.is_some() && !old_no_pls;
    let old_page_start = if orig_body.is_some() {
        u16le(&body, 4)?
    } else {
        1
    };
    let old_grbit = if orig_body.is_some() {
        u16le(&body, 10)?
    } else {
        0
    };
    let old_ires = if had_valid_orig {
        u16le(&body, 12)?
    } else {
        0
    };
    let old_ivres = if had_valid_orig {
        u16le(&body, 14)?
    } else {
        0
    };
    let old_copies = if had_valid_orig {
        u16le(&body, 32)?
    } else {
        0
    };

    // Preserve reserved/unused bits (bit 8 and bits 12..15); explicitly clear fNoPls (0x0004) & fNoOrient (0x0040).
    let mut grbit = old_grbit & 0xF100;
    if sp.page_order_over_then_down {
        grbit |= 0x0001;
    }
    // MS-XLS §2.4.254: bit 1 (`fLandscape`) = 1 for Portrait, 0 for Landscape.
    if !sp.landscape {
        grbit |= 0x0002;
    }
    if sp.black_and_white {
        grbit |= 0x0008;
    }
    if sp.draft {
        grbit |= 0x0010;
    }
    match sp.print_comments {
        1 => grbit |= 0x0020 | 0x0200,
        2 => grbit |= 0x0020,
        _ => {}
    }
    let page_start = match sp.first_page_number {
        Some(n) => {
            grbit |= 0x0080;
            n as u16
        }
        None => {
            if old_page_start > 0 {
                old_page_start
            } else {
                1
            }
        }
    };
    grbit |= u16::from(sp.print_errors & 0x03) << 10;

    body[0..2].copy_from_slice(&sp.paper.to_le_bytes());
    body[2..4].copy_from_slice(&sp.scale.to_le_bytes());
    body[4..6].copy_from_slice(&page_start.to_le_bytes());
    body[6..8].copy_from_slice(&sp.fit_width.to_le_bytes());
    body[8..10].copy_from_slice(&sp.fit_height.to_le_bytes());
    body[10..12].copy_from_slice(&grbit.to_le_bytes());
    let ires = if old_ires > 0 { old_ires } else { 600 };
    let ivres = if old_ivres > 0 { old_ivres } else { 600 };
    let copies = if old_copies > 0 { old_copies } else { 1 };
    body[12..14].copy_from_slice(&ires.to_le_bytes());
    body[14..16].copy_from_slice(&ivres.to_le_bytes());

    let valid_f64_margin = |slice: &[u8]| -> bool {
        let v = f64::from_le_bytes([
            slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
        ]);
        v.is_finite() && (0.0..=50.0).contains(&v)
    };
    if let Some(hdr) = sp.header_margin {
        body[16..24].copy_from_slice(&f64::from(hdr).to_le_bytes());
    } else if orig_body.is_none() || !valid_f64_margin(&body[16..24]) {
        body[16..24].copy_from_slice(&f64::from(sp.fallback_header_margin).to_le_bytes());
    }
    if let Some(ftr) = sp.footer_margin {
        body[24..32].copy_from_slice(&f64::from(ftr).to_le_bytes());
    } else if orig_body.is_none() || !valid_f64_margin(&body[24..32]) {
        body[24..32].copy_from_slice(&f64::from(sp.fallback_footer_margin).to_le_bytes());
    }
    body[32..34].copy_from_slice(&copies.to_le_bytes());

    let mut rec = Vec::with_capacity(4 + body.len());
    push_rec(&mut rec, SETUP, &body)?;
    Ok((rec, old_no_pls))
}

#[derive(Default)]
struct PageSetupEditPlan {
    replacements: HashMap<usize, Vec<u8>>,
    skips: HashSet<usize>,
    insert_before: BTreeMap<usize, Vec<Vec<u8>>>,
}

#[allow(clippy::too_many_arguments)]
fn build_page_setup_edits(
    sheet_bytes: &[u8],
    top_items: &[TopItem],
    ct_start: usize,
    index_item_idx: Option<usize>,
    defcolwidth_item_idx: Option<usize>,
    first_colinfo_item_idx: Option<usize>,
    dimensions_item_idx: Option<usize>,
    page_patch: &PageSetupPatch,
) -> Result<PageSetupEditPlan> {
    let mut print_headers_all = Vec::new();
    let mut print_gridlines_all = Vec::new();
    let mut gridset_all = Vec::new();
    let mut wsbool_all = Vec::new();
    let mut wsbool_last_body: Option<&[u8]> = None;
    let mut hpb_all = Vec::new();
    let mut hpb_cont = Vec::new();
    let mut vpb_all = Vec::new();
    let mut vpb_cont = Vec::new();
    let mut header_all = Vec::new();
    let mut header_cont = Vec::new();
    let mut footer_all = Vec::new();
    let mut footer_cont = Vec::new();
    let mut hcenter_all = Vec::new();
    let mut vcenter_all = Vec::new();
    let mut margins_all: [Vec<usize>; 4] = Default::default();
    let mut pls_all = Vec::new();
    let mut pls_cont = Vec::new();
    let mut setup_all = Vec::new();
    let mut setup_last_body: Option<&[u8]> = None;
    let mut hf_089c_first: Option<usize> = None;

    let mut prev_cont_owner: Option<u16> = None;
    for (idx, item) in top_items.iter().enumerate() {
        let TopItem::Record { id, span } = item else {
            prev_cont_owner = None;
            continue;
        };
        let body = &sheet_bytes[span.start + 4..span.end];
        if *id == CONTINUE {
            match prev_cont_owner {
                Some(HORIZONTALPAGEBREAKS) => hpb_cont.push(idx),
                Some(VERTICALPAGEBREAKS) => vpb_cont.push(idx),
                Some(HEADER) => header_cont.push(idx),
                Some(FOOTER) => footer_cont.push(idx),
                Some(PLS) => pls_cont.push(idx),
                _ => {}
            }
            continue;
        }
        prev_cont_owner = match *id {
            HORIZONTALPAGEBREAKS | VERTICALPAGEBREAKS | HEADER | FOOTER | PLS => Some(*id),
            _ => None,
        };
        match *id {
            PRINTHEADERS => print_headers_all.push(idx),
            PRINTGRIDLINES => print_gridlines_all.push(idx),
            GRIDSET => gridset_all.push(idx),
            WSBOOL => {
                wsbool_all.push(idx);
                wsbool_last_body = Some(body);
            }
            HORIZONTALPAGEBREAKS => hpb_all.push(idx),
            VERTICALPAGEBREAKS => vpb_all.push(idx),
            HEADER => header_all.push(idx),
            FOOTER => footer_all.push(idx),
            HCENTER => hcenter_all.push(idx),
            VCENTER => vcenter_all.push(idx),
            LEFTMARGIN => margins_all[0].push(idx),
            RIGHTMARGIN => margins_all[1].push(idx),
            TOPMARGIN => margins_all[2].push(idx),
            BOTTOMMARGIN => margins_all[3].push(idx),
            PLS => pls_all.push(idx),
            SETUP => {
                setup_all.push(idx);
                setup_last_body = Some(body);
            }
            HEADERFOOTER => {
                hf_089c_first.get_or_insert(idx);
            }
            _ => {}
        }
    }

    let min_after_index = index_item_idx.map_or(1, |i| i + 1);
    let header_min = |candidates: &[Option<usize>]| -> Option<usize> {
        candidates
            .iter()
            .flatten()
            .copied()
            .filter(|&i| i >= min_after_index && i < ct_start)
            .min()
    };
    let page_tail_anchor = header_min(&[
        hf_089c_first,
        defcolwidth_item_idx,
        first_colinfo_item_idx,
        dimensions_item_idx,
    ])
    .unwrap_or(ct_start)
    .max(min_after_index)
    .min(ct_start);

    let first_of = |v: &[usize]| -> Option<usize> { v.first().copied() };
    let mut plan = PageSetupEditPlan::default();

    let mut apply_slot = |all: &[usize],
                          cont: &[usize],
                          bytes: Vec<u8>,
                          successors: &[Option<usize>]| {
        if let Some(&first_idx) = all.first() {
            if bytes.is_empty() {
                plan.skips.insert(first_idx);
            } else {
                plan.replacements.insert(first_idx, bytes);
            }
            for &dup in &all[1..] {
                plan.skips.insert(dup);
            }
            for &cidx in cont {
                plan.skips.insert(cidx);
            }
        } else if !bytes.is_empty() {
            let anchor = header_min(successors)
                .unwrap_or(page_tail_anchor)
                .min(page_tail_anchor);
            plan.insert_before.entry(anchor).or_default().push(bytes);
        }
    };

    let f_pg = first_of(&print_gridlines_all);
    let f_gs = first_of(&gridset_all);
    let f_wsb = first_of(&wsbool_all);
    let f_hpb = first_of(&hpb_all);
    let f_vpb = first_of(&vpb_all);
    let f_hdr = first_of(&header_all);
    let f_ftr = first_of(&footer_all);
    let f_hc = first_of(&hcenter_all);
    let f_vc = first_of(&vcenter_all);
    let f_lm = first_of(&margins_all[0]);
    let f_rm = first_of(&margins_all[1]);
    let f_tm = first_of(&margins_all[2]);
    let f_bm = first_of(&margins_all[3]);
    let f_pls = first_of(&pls_all);
    let f_stp = first_of(&setup_all);

    if let Some(headings) = page_patch.headings {
        let bytes = build_u16_rec(PRINTHEADERS, u16::from(headings))?;
        apply_slot(
            &print_headers_all,
            &[],
            bytes,
            &[
                f_pg, f_gs, f_wsb, f_hpb, f_vpb, f_hdr, f_ftr, f_hc, f_vc, f_lm, f_rm, f_tm, f_bm,
                f_pls, f_stp,
            ],
        );
    }

    if let Some(gridlines) = page_patch.gridlines {
        let bytes = build_u16_rec(PRINTGRIDLINES, u16::from(gridlines))?;
        apply_slot(
            &print_gridlines_all,
            &[],
            bytes,
            &[
                f_gs, f_wsb, f_hpb, f_vpb, f_hdr, f_ftr, f_hc, f_vc, f_lm, f_rm, f_tm, f_bm, f_pls,
                f_stp,
            ],
        );
        // MS-XLS §2.4.132: GRIDSET=1 tells Excel the user explicitly set PRINTGRIDLINES.
        if !gridset_all.is_empty() {
            let gs_bytes = build_u16_rec(GRIDSET, 1)?;
            apply_slot(&gridset_all, &[], gs_bytes, &[]);
        }
    }

    if let Some(fit_to_page) = page_patch.fit_to_page {
        let bytes = build_wsbool_rec(
            wsbool_last_body,
            fit_to_page,
            page_patch.update_outline_summary,
            page_patch.outline_summary_below,
            page_patch.outline_summary_right,
        )?;
        apply_slot(
            &wsbool_all,
            &[],
            bytes,
            &[
                f_hpb, f_vpb, f_hdr, f_ftr, f_hc, f_vc, f_lm, f_rm, f_tm, f_bm, f_pls, f_stp,
            ],
        );
    }

    if let Some(ref rbs) = page_patch.row_breaks {
        let bytes = build_page_breaks_bytes(HORIZONTALPAGEBREAKS, rbs, true)?;
        apply_slot(
            &hpb_all,
            &hpb_cont,
            bytes,
            &[f_vpb, f_hdr, f_ftr, f_hc, f_vc, f_lm, f_rm, f_tm, f_bm, f_pls, f_stp],
        );
    }

    if let Some(ref cbs) = page_patch.col_breaks {
        let bytes = build_page_breaks_bytes(VERTICALPAGEBREAKS, cbs, false)?;
        apply_slot(
            &vpb_all,
            &vpb_cont,
            bytes,
            &[f_hdr, f_ftr, f_hc, f_vc, f_lm, f_rm, f_tm, f_bm, f_pls, f_stp],
        );
    }

    if let Some(ref header) = page_patch.header {
        let bytes = build_header_footer_rec(HEADER, header, !header_all.is_empty())?;
        apply_slot(
            &header_all,
            &header_cont,
            bytes,
            &[f_ftr, f_hc, f_vc, f_lm, f_rm, f_tm, f_bm, f_pls, f_stp],
        );
    }

    if let Some(ref footer) = page_patch.footer {
        let bytes = build_header_footer_rec(FOOTER, footer, !footer_all.is_empty())?;
        apply_slot(
            &footer_all,
            &footer_cont,
            bytes,
            &[f_hc, f_vc, f_lm, f_rm, f_tm, f_bm, f_pls, f_stp],
        );
    }

    if let Some(center_h) = page_patch.center_h {
        let bytes = build_u16_rec(HCENTER, u16::from(center_h))?;
        apply_slot(
            &hcenter_all,
            &[],
            bytes,
            &[f_vc, f_lm, f_rm, f_tm, f_bm, f_pls, f_stp],
        );
    }

    if let Some(center_v) = page_patch.center_v {
        let bytes = build_u16_rec(VCENTER, u16::from(center_v))?;
        apply_slot(
            &vcenter_all,
            &[],
            bytes,
            &[f_lm, f_rm, f_tm, f_bm, f_pls, f_stp],
        );
    }

    if let Some(left) = page_patch.margins[0] {
        let bytes = build_f64_rec(LEFTMARGIN, left)?;
        apply_slot(&margins_all[0], &[], bytes, &[f_rm, f_tm, f_bm, f_pls, f_stp]);
    }
    if let Some(right) = page_patch.margins[1] {
        let bytes = build_f64_rec(RIGHTMARGIN, right)?;
        apply_slot(&margins_all[1], &[], bytes, &[f_tm, f_bm, f_pls, f_stp]);
    }
    if let Some(top) = page_patch.margins[2] {
        let bytes = build_f64_rec(TOPMARGIN, top)?;
        apply_slot(&margins_all[2], &[], bytes, &[f_bm, f_pls, f_stp]);
    }
    if let Some(bottom) = page_patch.margins[3] {
        let bytes = build_f64_rec(BOTTOMMARGIN, bottom)?;
        apply_slot(&margins_all[3], &[], bytes, &[f_pls, f_stp]);
    }

    if let Some(ref sp) = page_patch.setup {
        let (bytes, old_no_pls) = build_setup_rec(setup_last_body, sp)?;
        apply_slot(&setup_all, &[], bytes, &[]);
        if sp.drop_pls || old_no_pls {
            for &pidx in &pls_all {
                plan.skips.insert(pidx);
            }
            for &cidx in &pls_cont {
                plan.skips.insert(cidx);
            }
        }
    }

    Ok(plan)
}

fn build_patched_txo_bytes(orig_txo_body: &[u8], first_ifnt: u16, new_text: &str) -> Result<Vec<u8>> {
    ensure!(orig_txo_body.len() >= 18, "TXO 记录长度无效");
    let wide = !new_text.is_ascii();
    let encoded_utf16: Vec<u8>;
    let (units, mut rem): (usize, &[u8]) = if wide {
        let mut buf = Vec::with_capacity(new_text.len() * 2);
        let mut count = 0usize;
        for u in new_text.encode_utf16() {
            buf.extend_from_slice(&u.to_le_bytes());
            count += 1;
        }
        encoded_utf16 = buf;
        (count, encoded_utf16.as_slice())
    } else {
        (new_text.len(), new_text.as_bytes())
    };
    ensure!(units <= 32767, "批注文本超出 BIFF8 32767 个 UTF-16 码元上限");

    let mut txo_body = orig_txo_body.to_vec();
    txo_body[10..12].copy_from_slice(&(units as u16).to_le_bytes());
    let cb_runs: u16 = if units == 0 { 0 } else { 16 };
    txo_body[12..14].copy_from_slice(&cb_runs.to_le_bytes());

    let mut out = Vec::with_capacity(22 + rem.len() + 32);
    push_rec(&mut out, TXO, &txo_body)?;
    if units > 0 {
        while !rem.is_empty() {
            let mut take = rem.len().min(MAX_BIFF_BODY - 1);
            if wide {
                take -= take % 2;
                if take >= 2 && take < rem.len() && (0xD8..=0xDB).contains(&rem[take - 1]) {
                    take -= 2;
                }
            }
            ensure!(take > 0, "TXO CONTINUE 字符切分空间不足");
            let mut cbody = Vec::with_capacity(1 + take);
            cbody.push(u8::from(wide));
            cbody.extend_from_slice(&rem[..take]);
            push_rec(&mut out, CONTINUE, &cbody)?;
            rem = &rem[take..];
        }
        let mut runs = [0u8; 16];
        runs[2..4].copy_from_slice(&first_ifnt.to_le_bytes());
        runs[8..10].copy_from_slice(&(units as u16).to_le_bytes());
        push_rec(&mut out, CONTINUE, &runs)?;
    }
    Ok(out)
}

/// Emits a non-empty constant cell record. Returns `Ok(true)` iff a `LABELSST` record was emitted.
fn emit_value_cell(
    out: &mut Vec<u8>,
    rw: u16,
    col: u16,
    ixfe: u16,
    val: &Value,
    intern_sst: &mut dyn FnMut(&str) -> Result<u32>,
) -> Result<bool> {
    match val {
        Value::Number(n) => {
            ensure!(n.is_finite(), "BIFF8 不支持 NaN 或无穷大数值");
            if let Some(rk) = encode_rk(*n) {
                emit_rk(out, rw, col, ixfe, rk);
            } else {
                emit_number(out, rw, col, ixfe, *n);
            }
            Ok(false)
        }
        Value::Text(s) => {
            ensure!(
                !s.is_empty(),
                "BIFF8 原包写回不支持空字符串常量单元格"
            );
            ensure!(
                s.encode_utf16().count() <= 32767,
                "文本超出 BIFF8 单元格 32767 字符上限"
            );
            let isst = intern_sst(s.as_ref())?;
            emit_labelsst(out, rw, col, ixfe, isst);
            Ok(true)
        }
        Value::Bool(b) => {
            emit_boolerr(out, rw, col, ixfe, u8::from(*b), 0);
            Ok(false)
        }
        Value::Error(e) => {
            let code = biff_error_code(*e).context("BIFF8 原包写回不支持该错误类型")?;
            emit_boolerr(out, rw, col, ixfe, code, 1);
            Ok(false)
        }
        Value::Empty => bail!("内部错误：Value::Empty 不应直接进入 emit_value_cell"),
    }
}

#[inline]
fn ensure_cell_unlocked(
    sheet_protected: bool,
    xf_locked: Option<&[bool]>,
    ixfe: u16,
) -> Result<()> {
    if !sheet_protected {
        return Ok(());
    }
    let locked = xf_locked
        .and_then(|table| table.get(usize::from(ixfe)).copied())
        .unwrap_or(true);
    ensure!(!locked, "工作表已受保护，无法修改锁定单元格");
    Ok(())
}

#[inline]
fn should_keep_blank_on_clear(
    ixfe: u16,
    row_default_xf: Option<u16>,
    col_default_xf: Option<u16>,
    default_cell_xf: u16,
) -> bool {
    let explicit_non_default = ixfe != 0 && ixfe != DEFAULT_CELL_XF && ixfe != default_cell_xf;
    let axis_xf = row_default_xf.or(col_default_xf);
    let overrides_non_default_axis = axis_xf
        .is_some_and(|ax| ax != 0 && ax != DEFAULT_CELL_XF && ax != default_cell_xf && ax != ixfe);
    explicit_non_default || overrides_non_default_axis
}

#[inline]
fn row_default_xf(row_body: &[u8; 16]) -> Option<u16> {
    let grbit = u16::from_le_bytes([row_body[12], row_body[13]]);
    if grbit & 0x0080 != 0 {
        Some(u16::from_le_bytes([row_body[14], row_body[15]]) & 0x0FFF)
    } else {
        None
    }
}

#[inline]
fn default_row_body(rw: u16, default_row_height: u16) -> [u8; 16] {
    let mut b = [0u8; 16];
    b[0..2].copy_from_slice(&rw.to_le_bytes());
    b[6..8].copy_from_slice(&default_row_height.to_le_bytes());
    b[12..14].copy_from_slice(&DEFAULT_ROW_GRBIT.to_le_bytes());
    b[14..16].copy_from_slice(&DEFAULT_CELL_XF.to_le_bytes());
    b
}

enum TopItem {
    /// A top-level worksheet record. `span` covers the full `[id, len, body]` bytes.
    Record { id: u16, span: Range<usize> },
    /// A nested substream (`BOF`..=`EOF`, e.g. embedded Chart) kept 100% verbatim.
    NestedSubstream { span: Range<usize> },
}

impl TopItem {
    #[inline]
    fn span(&self) -> Range<usize> {
        match self {
            TopItem::Record { span, .. } | TopItem::NestedSubstream { span } => span.clone(),
        }
    }
}

enum CellItem<'a> {
    /// Single-column constant cell (`BLANK`, `RK`, `NUMBER`, `LABELSST`, `BOOLERR`,
    /// `LABEL`+`CONTINUE`s, `RSTRING`+`CONTINUE`s).
    Single {
        col: u16,
        id: u16,
        ixfe: u16,
        raw: &'a [u8],
    },
    /// `MULBLANK (0x00BE)` covering `col_first..=col_last`.
    MulBlank {
        col_first: u16,
        col_last: u16,
        raw: &'a [u8],
    },
    /// `MULRK (0x00BD)` covering `col_first..=col_last`.
    MulRk {
        col_first: u16,
        col_last: u16,
        raw: &'a [u8],
    },
    /// `FORMULA (0x0006)` plus all immediately attached auxiliary records (`SHRFMLA`,
    /// `ARRAY`, `TABLE`, `STRING`, `CONTINUE`).
    Formula { col: u16, raw: &'a [u8] },
}

impl CellItem<'_> {
    #[inline]
    fn col_first(&self) -> u16 {
        match *self {
            CellItem::Single { col, .. } | CellItem::Formula { col, .. } => col,
            CellItem::MulBlank { col_first, .. } | CellItem::MulRk { col_first, .. } => col_first,
        }
    }

    #[inline]
    fn col_last(&self) -> u16 {
        match *self {
            CellItem::Single { col, .. } | CellItem::Formula { col, .. } => col,
            CellItem::MulBlank { col_last, .. } | CellItem::MulRk { col_last, .. } => col_last,
        }
    }

    #[inline]
    fn raw(&self) -> &[u8] {
        match self {
            CellItem::Single { raw, .. }
            | CellItem::MulBlank { raw, .. }
            | CellItem::MulRk { raw, .. }
            | CellItem::Formula { raw, .. } => raw,
        }
    }
}

struct RowData<'a> {
    body: [u8; 16],
    had_explicit_row_rec: bool,
    items: Vec<CellItem<'a>>,
}

struct RowEmitter<'a> {
    out: &'a mut Vec<u8>,
    min_col: Option<u16>,
    max_col: Option<u16>,
}

impl<'a> RowEmitter<'a> {
    fn new(out: &'a mut Vec<u8>) -> Self {
        Self {
            out,
            min_col: None,
            max_col: None,
        }
    }

    #[inline]
    fn note_cols(&mut self, c1: u16, c2: u16) {
        self.min_col = Some(self.min_col.map_or(c1, |m| m.min(c1)));
        self.max_col = Some(self.max_col.map_or(c2, |m| m.max(c2)));
    }

    #[inline]
    fn push_raw(&mut self, c1: u16, c2: u16, raw: &[u8]) {
        self.note_cols(c1, c2);
        self.out.extend_from_slice(raw);
    }

    #[inline]
    fn push_raw_patched_ixfe(&mut self, col: u16, raw: &[u8], new_ixfe: u16) {
        self.note_cols(col, col);
        let start = self.out.len();
        self.out.extend_from_slice(raw);
        self.out[start + 8..start + 10].copy_from_slice(&new_ixfe.to_le_bytes());
    }

    #[inline]
    fn emit_blank(&mut self, rw: u16, col: u16, ixfe: u16) {
        self.note_cols(col, col);
        emit_blank(self.out, rw, col, ixfe);
    }

    fn emit_mulblank(&mut self, rw: u16, col_first: u16, xfs: &[u16]) {
        if xfs.is_empty() {
            return;
        }
        let col_last = col_first + (xfs.len() as u16) - 1;
        self.note_cols(col_first, col_last);
        emit_mulblank(self.out, rw, col_first, xfs);
    }

    fn emit_mulrk(&mut self, rw: u16, col_first: u16, entries: &[(u16, u32)]) {
        if entries.is_empty() {
            return;
        }
        let col_last = col_first + (entries.len() as u16) - 1;
        self.note_cols(col_first, col_last);
        emit_mulrk(self.out, rw, col_first, entries);
    }

    fn emit_value(
        &mut self,
        rw: u16,
        col: u16,
        ixfe: u16,
        val: &Value,
        intern_sst: &mut dyn FnMut(&str) -> Result<u32>,
    ) -> Result<bool> {
        self.note_cols(col, col);
        emit_value_cell(self.out, rw, col, ixfe, val, intern_sst)
    }

    fn emit_formula(
        &mut self,
        rw: u16,
        col: u16,
        ixfe: u16,
        cached: &Value,
        rgce: &[u8],
        rgcb: &[u8],
        array: bool,
    ) -> Result<()> {
        self.note_cols(col, col);
        emit_formula_cell(self.out, rw, col, ixfe, cached, rgce, rgcb, array)
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_materialized_formula(
        &mut self,
        rw: u16,
        col: u16,
        ixfe: u16,
        cached_8: &[u8; 8],
        orig_grbit: u16,
        rgce: &[u8],
        rgcb: &[u8],
        raw_string_tail: &[u8],
    ) -> Result<()> {
        self.note_cols(col, col);
        emit_materialized_formula_cell(
            self.out,
            rw,
            col,
            ixfe,
            cached_8,
            orig_grbit,
            rgce,
            rgcb,
            raw_string_tail,
        )
    }
}

/// Rewrite a single BIFF8 worksheet substream (`BOF`..=`EOF`) to apply constant-cell edits (M1b).
pub(crate) fn rewrite_worksheet(
    sheet_bytes: &[u8],
    edits: &HashMap<(u32, u32), Value>,
    xf_locked: Option<&[bool]>,
    intern_sst: &mut dyn FnMut(&str) -> Result<u32>,
) -> Result<RewrittenSheet> {
    rewrite_worksheet_inner(sheet_bytes, edits, xf_locked, intern_sst, false)
}

/// Build ROW and DBCELL records for a fresh grid with an empty INDEX.
pub(crate) fn index_generated_sheet(
    sheet_bytes: &[u8],
    intern_sst: &mut dyn FnMut(&str) -> Result<u32>,
) -> Result<RewrittenSheet> {
    rewrite_worksheet_inner(sheet_bytes, &HashMap::new(), None, intern_sst, true)
}

fn rewrite_worksheet_inner(
    sheet_bytes: &[u8],
    edits: &HashMap<(u32, u32), Value>,
    xf_locked: Option<&[bool]>,
    intern_sst: &mut dyn FnMut(&str) -> Result<u32>,
    force_rebuild: bool,
) -> Result<RewrittenSheet> {
    let mut patch = WorksheetPatch::default();
    for (&coord, val) in edits {
        patch.cells.insert(
            coord,
            CellPatch {
                value: CellValuePatch::Constant(val.clone()),
                ixfe: None,
            },
        );
    }
    rewrite_worksheet_patch_inner(sheet_bytes, &patch, xf_locked, intern_sst, false, force_rebuild)
}

/// Rewrite a single BIFF8 worksheet substream (`BOF`..=`EOF`) to apply full Phase 2 incremental
/// edits: constants, formulas (with `SHRFMLA` master/slave materialization), cell styles (`ixfe`),
/// row heights/hidden, col widths/hidden, merged cells, freeze panes, zoom, and existing note text.
pub(crate) fn rewrite_worksheet_patch(
    sheet_bytes: &[u8],
    patch: &WorksheetPatch,
    xf_locked: Option<&[bool]>,
    intern_sst: &mut dyn FnMut(&str) -> Result<u32>,
) -> Result<RewrittenSheet> {
    rewrite_worksheet_patch_inner(sheet_bytes, patch, xf_locked, intern_sst, true, false)
}

fn rewrite_worksheet_patch_inner(
    sheet_bytes: &[u8],
    patch: &WorksheetPatch,
    xf_locked: Option<&[bool]>,
    intern_sst: &mut dyn FnMut(&str) -> Result<u32>,
    allow_formula_edits: bool,
    force_rebuild: bool,
) -> Result<RewrittenSheet> {
    // 1. Validate edit coordinates and values upfront.
    let mut edits_by_row: BTreeMap<u16, BTreeMap<u16, &CellPatch>> = BTreeMap::new();
    for (&(row, col), cp) in &patch.cells {
        ensure!(
            row <= MAX_BIFF8_ROW && col <= MAX_BIFF8_COL,
            "单元格坐标 ({}, {}) 超出 BIFF8 上限（65536 行 / 256 列）",
            row + 1,
            col + 1
        );
        match &cp.value {
            CellValuePatch::KeepValue => {
                ensure!(cp.ixfe.is_some(), "内部错误：空单元格补丁无值也无样式");
            }
            CellValuePatch::Constant(val) => match val {
                Value::Number(n) => ensure!(n.is_finite(), "BIFF8 不支持 NaN 或无穷大数值"),
                Value::Text(s) => {
                    ensure!(!s.is_empty(), "BIFF8 原包写回不支持空字符串常量单元格");
                    ensure!(
                        s.encode_utf16().count() <= 32767,
                        "文本超出 BIFF8 单元格 32767 字符上限"
                    );
                }
                Value::Error(e) => {
                    ensure!(biff_error_code(*e).is_some(), "BIFF8 原包写回不支持该错误类型");
                }
                Value::Bool(_) | Value::Empty => {}
            },
            CellValuePatch::Formula { rgce, rgcb, cached, .. } => {
                ensure!(
                    22usize
                        .checked_add(rgce.len())
                        .and_then(|v| v.checked_add(rgcb.len()))
                        .is_some_and(|n| n <= MAX_BIFF_BODY),
                    "FORMULA 记录体超出 BIFF8 8224 字节上限"
                );
                let _ = encode_formula_cached(cached)?;
            }
        }
        edits_by_row
            .entry(row as u16)
            .or_default()
            .insert(col as u16, cp);
    }

    let mut row_layout_by_row: BTreeMap<u16, RowLayoutPatch> = BTreeMap::new();
    for (&row, &rp) in &patch.rows {
        ensure!(
            row <= MAX_BIFF8_ROW,
            "行号 {} 超出 BIFF8 65536 行上限",
            row + 1
        );
        ensure!(rp.outline_level.is_none_or(|lv| lv <= 7), "行分组超出 BIFF8 大纲范围");
        if rp.height_px.is_some() || rp.hidden.is_some() || rp.ixfe.is_some() || rp.outline_level.is_some() {
            row_layout_by_row.insert(row as u16, rp);
        }
    }

    for (&col, cp) in &patch.cols {
        ensure!(cp.outline_level.is_none_or(|lv| lv <= 7), "列分组超出 BIFF8 大纲范围");
        ensure!(
            col <= MAX_BIFF8_COL,
            "列号 {} 超出 BIFF8 256 列上限",
            col + 1
        );
    }

    if let Some(zoom) = patch.zoom_scale {
        ensure!(
            (10..=400).contains(&zoom),
            "工作表缩放比例 {zoom}% 超出 BIFF8 有效范围 10..=400"
        );
    }
    if let Some(Some((r, c))) = patch.freeze {
        ensure!(
            r <= MAX_BIFF8_ROW && c <= MAX_BIFF8_COL,
            "冻结窗格 ({}, {}) 超出 BIFF8 范围",
            r + 1,
            c + 1
        );
    }
    if let Some(ref page_patch) = patch.page {
        validate_page_setup_patch(page_patch)?;
    }

    // 2. Parse top-level records of the worksheet substream, keeping nested substreams opaque.
    let mut top_items = Vec::<TopItem>::new();
    let mut pos = 0usize;
    {
        let id = u16le(sheet_bytes, pos)?;
        let len = usize::from(u16le(sheet_bytes, pos + 2)?);
        let end = pos + 4 + len;
        ensure!(end <= sheet_bytes.len(), "工作表 BOF 记录截断");
        let body = &sheet_bytes[pos + 4..end];
        ensure!(
            id == BOF && body.len() >= 4 && u16le(body, 0)? == 0x0600 && u16le(body, 2)? == 0x0010,
            "工作表子流 BOF 不匹配"
        );
        top_items.push(TopItem::Record { id, span: pos..end });
        pos = end;
    }

    let mut saw_eof = false;
    while pos < sheet_bytes.len() {
        let rec_start = pos;
        let id = u16le(sheet_bytes, pos)?;
        let len = usize::from(u16le(sheet_bytes, pos + 2)?);
        let rec_end = pos
            .checked_add(4 + len)
            .filter(|&e| e <= sheet_bytes.len())
            .context("工作表 BIFF8 记录截断")?;
        pos = rec_end;

        if id == crate::xls_layout::USERSVIEWBEGIN {
            pos = crate::xls_layout::after_saved_view(sheet_bytes, rec_end)
                .context("BIFF8 自定义视图不完整")?;
            top_items.push(TopItem::NestedSubstream { span: rec_start..pos });
            continue;
        }
        if id == BOF {
            let mut depth = 1usize;
            while depth > 0 {
                let nid = u16le(sheet_bytes, pos)?;
                let nlen = usize::from(u16le(sheet_bytes, pos + 2)?);
                let nend = pos
                    .checked_add(4 + nlen)
                    .filter(|&e| e <= sheet_bytes.len())
                    .context("工作表嵌套子流截断")?;
                pos = nend;
                if nid == BOF {
                    depth += 1;
                } else if nid == EOF {
                    ensure!(nlen == 0, "嵌套子流 EOF 长度无效");
                    depth -= 1;
                }
            }
            top_items.push(TopItem::NestedSubstream {
                span: rec_start..pos,
            });
            continue;
        }

        if id == EOF {
            ensure!(len == 0, "工作表 EOF 记录长度无效");
            top_items.push(TopItem::Record {
                id,
                span: rec_start..rec_end,
            });
            saw_eof = true;
            break;
        }

        top_items.push(TopItem::Record {
            id,
            span: rec_start..rec_end,
        });
    }
    ensure!(
        saw_eof && pos == sheet_bytes.len(),
        "工作表子流缺少 EOF 或含多余尾部字节"
    );

    // Fast path when no edits requested and rebuild not forced.
    if patch.is_empty() && !force_rebuild {
        let orig_dbcells = top_items
            .iter()
            .filter(|it| matches!(it, TopItem::Record { id: DBCELL, .. }))
            .count();
        return Ok(RewrittenSheet {
            bytes: sheet_bytes.to_vec(),
            sst_ref_delta: 0,
            dbcell_count: orig_dbcells,
        });
    }

    // 3. Scan top-level metadata, header COLINFOs, cell-table span, and epilogue anchors.
    let mut index_item_idx: Option<usize> = None;
    let mut dimensions_item_idx: Option<usize> = None;
    let mut defcolwidth_item_idx: Option<usize> = None;
    let mut first_colinfo_item_idx: Option<usize> = None;
    let mut last_colinfo_item_idx: Option<usize> = None;
    let mut default_row_height: u16 = FALLBACK_ROW_HEIGHT_TWIPS;
    let mut default_hidden = false;
    let mut col_states: [Option<ColState>; 256] = [None; 256];
    let mut col256_marker: Option<ColState> = None;
    let mut col_default_xfs = [None::<u16>; 256];
    let mut sheet_protected = false;
    let mut orig_dbcell_count = 0usize;
    let mut saw_unmodeled_af = false;
    let mut af_record_indices: Vec<usize> = Vec::new();

    let mut ct_first_idx: Option<usize> = None;
    let mut ct_last_idx: Option<usize> = None;
    let mut prev_allows_ct_continue = false;
    let mut is_cell_table = vec![false; top_items.len()];

    for (idx, item) in top_items.iter().enumerate() {
        let TopItem::Record { id, span } = item else {
            prev_allows_ct_continue = false;
            continue;
        };
        let body = &sheet_bytes[span.start + 4..span.end];
        match *id {
            INDEX => {
                ensure!(
                    index_item_idx.replace(idx).is_none()
                        && body.len() >= 16
                        && (body.len() - 16) % 4 == 0,
                    "工作表 INDEX 记录无效或重复"
                );
                prev_allows_ct_continue = false;
            }
            DIMENSIONS => {
                ensure!(
                    dimensions_item_idx.replace(idx).is_none() && body.len() == 14,
                    "工作表 DIMENSIONS 记录无效或重复"
                );
                prev_allows_ct_continue = false;
            }
            DEF_COL_WIDTH => {
                defcolwidth_item_idx.get_or_insert(idx);
                prev_allows_ct_continue = false;
            }
            DEFAULTROWHEIGHT => {
                if body.len() >= 4 {
                    default_row_height = u16le(body, 2)?;
                    default_hidden = body[0] & 2 != 0;
                }
                prev_allows_ct_continue = false;
            }
            COLINFO => {
                first_colinfo_item_idx.get_or_insert(idx);
                last_colinfo_item_idx = Some(idx);
                if body.len() >= 10 {
                    let c1 = usize::from(u16le(body, 0)?);
                    let c2 = usize::from(u16le(body, 2)?);
                    let coldx = u16le(body, 4)?;
                    let ixfe = u16le(body, 6)?;
                    let grbit = u16le(body, 8)?;
                    let reserved = if body.len() >= 12 { u16le(body, 10)? } else { 0 };
                    let st = ColState {
                        coldx,
                        ixfe,
                        grbit,
                        reserved,
                    };
                    if c1 <= 255 && c1 <= c2 {
                        let phys_end = c2.min(255);
                        for col_i in c1..=phys_end {
                            col_states[col_i] = Some(st);
                            col_default_xfs[col_i] = Some(ixfe);
                        }
                        if c2 >= 256 {
                            col256_marker = Some(st);
                        }
                    } else if c1 == 256 && c2 == 256 {
                        col256_marker = Some(st);
                    }
                }
                prev_allows_ct_continue = false;
            }
            PROTECT | PASSWORD => {
                if body.len() >= 2 && u16le(body, 0)? != 0 {
                    sheet_protected = true;
                }
                prev_allows_ct_continue = false;
            }
            FEAT => {
                if (!edits_by_row.is_empty() || !row_layout_by_row.is_empty())
                    && (body.len() < 14 || u16le(body, 12)? == 2)
                {
                    bail!("工作表包含允许编辑的受保护区域");
                }
                prev_allows_ct_continue = false;
            }
            CONTINUEFRT12 if af_record_indices.last().is_some_and(|&last| last + 1 == idx)
                && idx > 0
                && matches!(top_items[idx - 1], TopItem::Record { id, .. } if matches!(id, AUTOFILTER12 | CONTINUEFRT12)) =>
            {
                af_record_indices.push(idx);
                prev_allows_ct_continue = false;
            }
            FILTERMODE | AUTOFILTERINFO | AUTOFILTER | AUTOFILTER12 => {
                af_record_indices.push(idx);
                if !crate::xls_autofilter::is_modeled_filter_record(*id, body) {
                    saw_unmodeled_af = true;
                }
                prev_allows_ct_continue = false;
            }
            ROW | DBCELL | BLANK | MULBLANK | RK | MULRK | NUMBER | LABELSST | LABEL | RSTRING
            | BOOLERR | FORMULA | STRING | SHRFMLA | ARRAY_REC | TABLE_REC => {
                if *id == DBCELL {
                    orig_dbcell_count += 1;
                }
                is_cell_table[idx] = true;
                ct_first_idx.get_or_insert(idx);
                ct_last_idx = Some(idx);
                prev_allows_ct_continue = matches!(
                    *id,
                    FORMULA | SHRFMLA | ARRAY_REC | STRING | LABEL | RSTRING
                );
            }
            CONTINUE if prev_allows_ct_continue => {
                is_cell_table[idx] = true;
                ct_last_idx = Some(idx);
            }
            _ => {
                prev_allows_ct_continue = false;
            }
        }
    }

    // Protected-sheet guards for layout / formatting / merge / page setup / note / filter / hyperlink mutations.
    if sheet_protected {
        ensure!(
            row_layout_by_row.is_empty()
                && patch.cols.is_empty()
                && patch.outline_gutters.is_none()
                && patch.merges.is_none()
                && patch.page.as_ref().is_none_or(PageSetupPatch::is_empty)
                && patch.note_texts.is_empty()
                && patch.autofilter.is_none()
                && patch.hyperlinks.as_ref().is_none_or(HyperlinkPatch::is_empty),
            "工作表已受保护，无法修改行列版式、合并单元格、页面设置、自动筛选、超链接或批注"
        );
        ensure!(
            patch.cells.values().all(|cp| cp.ixfe.is_none()),
            "工作表已受保护，无法修改单元格样式"
        );
    }

    // Fail closed if the caller modifies AutoFilter on a sheet containing unmodeled
    // Excel 2007+ filter (a colour or dynamic `AUTOFILTER12`) or malformed AutoFilter records.
    if patch.autofilter.is_some() {
        ensure!(
            !saw_unmodeled_af,
            "工作表包含颜色、动态等未支持的筛选条件，原包写回不支持修改该筛选，请另存为 .xlsx"
        );
    }

    // Apply COLINFO edits into `col_states` and build replacement bytes when `patch.cols` non-empty.
    let rebuilt_colinfo_bytes = if !patch.cols.is_empty() {
        let def_dx = default_coldx();
        for (&col, &cp) in &patch.cols {
            let ci = col as usize;
            let state = col_states[ci].get_or_insert(ColState {
                coldx: def_dx,
                ixfe: patch.default_cell_xf,
                grbit: 0,
                reserved: 0,
            });
            if let Some(w_opt) = cp.width_px {
                state.coldx = match w_opt {
                    Some(px) => {
                        state.grbit |= crate::xls_layout::COL_USER_SET;
                        px_to_coldx(px)
                    }
                    None => {
                        state.grbit &= !crate::xls_layout::COL_USER_SET;
                        def_dx
                    }
                };
            }
            if let Some(hidden) = cp.hidden {
                if hidden {
                    state.grbit |= 1;
                } else {
                    state.grbit &= !1;
                }
            }
            if let Some(ixfe) = cp.ixfe {
                state.ixfe = ixfe;
            }
            if let Some(level) = cp.outline_level {
                state.grbit = (state.grbit & !0x0700) | (u16::from(level) << 8);
            }
            col_default_xfs[ci] = Some(state.ixfe);
        }
        Some(build_colinfo_bytes(&col_states, col256_marker)?)
    } else {
        None
    };

    // Determine cell-table replacement range `[ct_start..ct_end)` in `top_items`.
    let (ct_start, ct_end) = match (ct_first_idx, ct_last_idx) {
        (Some(first), Some(last)) => {
            for idx in first..=last {
                ensure!(
                    is_cell_table[idx],
                    "工作表单元格区块间夹杂未支持的记录，无法安全重写"
                );
            }
            (first, last + 1)
        }
        _ => {
            let dim_idx = dimensions_item_idx.context("工作表缺少 DIMENSIONS 记录")?;
            let anchor = match last_colinfo_item_idx {
                Some(ci) if ci > dim_idx => ci,
                _ => dim_idx,
            };
            (anchor + 1, anchor + 1)
        }
    };
    ensure!(
        index_item_idx.is_none_or(|idx| idx < ct_start)
            && dimensions_item_idx.is_none_or(|idx| idx < ct_start),
        "工作表 INDEX 或 DIMENSIONS 位于单元格区块之后，无法安全重写"
    );

    // 4. Rebuild cell table only when cells/rows changed (or forced rebuild).
    let cell_table_dirty =
        !edits_by_row.is_empty() || !row_layout_by_row.is_empty() || force_rebuild;

    let mut cell_table_bytes = Vec::new();
    let mut sst_ref_delta: i64 = 0;
    let mut dbcell_count = orig_dbcell_count;
    let mut updated_bounds: Option<(u32, u32, u16, u16)> = None;

    if cell_table_dirty {
        let new_row = |rw| {
            let mut body = default_row_body(rw, default_row_height);
            if default_hidden {
                body[12] |= 0x20;
            }
            body
        };
        let mut rows: BTreeMap<u16, RowData<'_>> = BTreeMap::new();
        let mut i = ct_start;
        while i < ct_end {
            let TopItem::Record { id, ref span } = top_items[i] else {
                unreachable!();
            };
            let rec_start = span.start;
            let rec_end = span.end;
            let body = &sheet_bytes[rec_start + 4..rec_end];

            match id {
                ROW => {
                    ensure!(body.len() == 16, "ROW 记录长度无效");
                    let rw = u16le(body, 0)?;
                    let mut arr = [0u8; 16];
                    arr.copy_from_slice(body);
                    match rows.entry(rw) {
                        std::collections::btree_map::Entry::Vacant(v) => {
                            v.insert(RowData {
                                body: arr,
                                had_explicit_row_rec: true,
                                items: Vec::new(),
                            });
                        }
                        std::collections::btree_map::Entry::Occupied(mut o) => {
                            ensure!(!o.get().had_explicit_row_rec, "工作表存在重复的 ROW 记录");
                            o.get_mut().body = arr;
                            o.get_mut().had_explicit_row_rec = true;
                        }
                    }
                    i += 1;
                }
                DBCELL => {
                    ensure!(
                        body.len() >= 4 && (body.len() - 4) % 2 == 0,
                        "DBCELL 记录长度无效"
                    );
                    i += 1;
                }
                BLANK | RK | NUMBER | LABELSST | BOOLERR => {
                    let expected_len = match id {
                        BLANK => 6,
                        BOOLERR => 8,
                        RK | LABELSST => 10,
                        NUMBER => 14,
                        _ => unreachable!(),
                    };
                    ensure!(body.len() == expected_len, "单元格记录 0x{id:04X} 长度无效");
                    let rw = u16le(body, 0)?;
                    let col = u16le(body, 2)?;
                    let ixfe = u16le(body, 4)?;
                    ensure!(col <= MAX_BIFF8_COL as u16, "单元格列号超出 BIFF8 范围");
                    rows.entry(rw)
                        .or_insert_with(|| RowData {
                            body: new_row(rw),
                            had_explicit_row_rec: false,
                            items: Vec::new(),
                        })
                        .items
                        .push(CellItem::Single {
                            col,
                            id,
                            ixfe,
                            raw: &sheet_bytes[rec_start..rec_end],
                        });
                    i += 1;
                }
                LABEL | RSTRING => {
                    ensure!(body.len() >= 8, "文本单元格记录 0x{id:04X} 长度无效");
                    let rw = u16le(body, 0)?;
                    let col = u16le(body, 2)?;
                    let ixfe = u16le(body, 4)?;
                    ensure!(col <= MAX_BIFF8_COL as u16, "单元格列号超出 BIFF8 范围");
                    let mut bundle_end = rec_end;
                    i += 1;
                    while i < ct_end {
                        if let TopItem::Record {
                            id: CONTINUE,
                            span: ref cspan,
                        } = top_items[i]
                        {
                            bundle_end = cspan.end;
                            i += 1;
                        } else {
                            break;
                        }
                    }
                    rows.entry(rw)
                        .or_insert_with(|| RowData {
                            body: new_row(rw),
                            had_explicit_row_rec: false,
                            items: Vec::new(),
                        })
                        .items
                        .push(CellItem::Single {
                            col,
                            id,
                            ixfe,
                            raw: &sheet_bytes[rec_start..bundle_end],
                        });
                }
                MULBLANK => {
                    ensure!(
                        body.len() >= 8 && (body.len() - 6) % 2 == 0,
                        "MULBLANK 记录长度无效"
                    );
                    let rw = u16le(body, 0)?;
                    let col_first = u16le(body, 2)?;
                    let col_last = u16le(body, body.len() - 2)?;
                    let count = (body.len() - 6) / 2;
                    ensure!(
                        count >= 1
                            && col_last <= MAX_BIFF8_COL as u16
                            && usize::from(col_first) + count - 1 == usize::from(col_last),
                        "MULBLANK 列范围无效"
                    );
                    rows.entry(rw)
                        .or_insert_with(|| RowData {
                            body: new_row(rw),
                            had_explicit_row_rec: false,
                            items: Vec::new(),
                        })
                        .items
                        .push(CellItem::MulBlank {
                            col_first,
                            col_last,
                            raw: &sheet_bytes[rec_start..rec_end],
                        });
                    i += 1;
                }
                MULRK => {
                    ensure!(
                        body.len() >= 12 && (body.len() - 6) % 6 == 0,
                        "MULRK 记录长度无效"
                    );
                    let rw = u16le(body, 0)?;
                    let col_first = u16le(body, 2)?;
                    let col_last = u16le(body, body.len() - 2)?;
                    let count = (body.len() - 6) / 6;
                    ensure!(
                        count >= 1
                            && col_last <= MAX_BIFF8_COL as u16
                            && usize::from(col_first) + count - 1 == usize::from(col_last),
                        "MULRK 列范围无效"
                    );
                    rows.entry(rw)
                        .or_insert_with(|| RowData {
                            body: new_row(rw),
                            had_explicit_row_rec: false,
                            items: Vec::new(),
                        })
                        .items
                        .push(CellItem::MulRk {
                            col_first,
                            col_last,
                            raw: &sheet_bytes[rec_start..rec_end],
                        });
                    i += 1;
                }
                FORMULA => {
                    ensure!(body.len() >= 22, "FORMULA 记录长度无效");
                    let rw = u16le(body, 0)?;
                    let col = u16le(body, 2)?;
                    ensure!(col <= MAX_BIFF8_COL as u16, "公式单元格列号超出 BIFF8 范围");
                    let mut bundle_end = rec_end;
                    i += 1;
                    while i < ct_end {
                        if let TopItem::Record {
                            id: aux_id,
                            span: ref aspan,
                        } = top_items[i]
                            && matches!(
                                aux_id,
                                SHRFMLA | ARRAY_REC | TABLE_REC | STRING | CONTINUE
                            )
                        {
                            bundle_end = aspan.end;
                            i += 1;
                        } else {
                            break;
                        }
                    }
                    rows.entry(rw)
                        .or_insert_with(|| RowData {
                            body: new_row(rw),
                            had_explicit_row_rec: false,
                            items: Vec::new(),
                        })
                        .items
                        .push(CellItem::Formula {
                            col,
                            raw: &sheet_bytes[rec_start..bundle_end],
                        });
                }
                STRING | SHRFMLA | ARRAY_REC | TABLE_REC | CONTINUE => {
                    bail!("工作表单元格区块存在未关联到主单元格的辅助记录 0x{id:04X}");
                }
                _ => unreachable!(),
            }
        }

        // 4b. Pre-pass over all FORMULA bundles: map SHRFMLA / ARRAY / TABLE groups and detect
        //     any SHRFMLA host modified/cleared so every remaining slave cell is materialized.
        let mut shrfmla_by_host: HashMap<(u16, u16), ShrFmlaInfo> = HashMap::new();
        let mut shrfmla_rects: Vec<((u16, u16, u16, u16), (u16, u16))> = Vec::new();
        let mut array_hosts: HashSet<(u16, u16)> = HashSet::new();
        let mut array_rects: Vec<(u16, u16, u16, u16)> = Vec::new();
        let mut table_hosts: HashSet<(u16, u16)> = HashSet::new();
        let mut table_rects: Vec<(u16, u16, u16, u16)> = Vec::new();
        let mut formula_infos: HashMap<(u16, u16), FormulaBundleInfo> = HashMap::new();

        if !edits_by_row.is_empty() {
            for (&rw, row_data) in &rows {
                for item in &row_data.items {
                    if let CellItem::Formula { col, raw } = *item {
                        let info = inspect_formula_bundle(rw, col, raw)?;
                        if let Some(ref shr) = info.shrfmla {
                            shrfmla_by_host.insert((rw, col), shr.clone());
                            shrfmla_rects.push((shr.rect, (rw, col)));
                        }
                        if let Some(rect) = info.array_rect {
                            array_hosts.insert((rw, col));
                            array_rects.push(rect);
                        }
                        if let Some(rect) = info.table_rect {
                            table_hosts.insert((rw, col));
                            table_rects.push(rect);
                        }
                        formula_infos.insert((rw, col), info);
                    }
                }
            }
        }

        let mut broken_shrfmla_hosts: HashSet<(u16, u16)> = HashSet::new();
        for (&rw, row_edits) in &edits_by_row {
            for (&col, cp) in row_edits {
                if matches!(cp.value, CellValuePatch::KeepValue) {
                    continue;
                }
                if let Some(finfo) = formula_infos.get(&(rw, col)) {
                    ensure!(
                        allow_formula_edits,
                        "原包写回不改写公式单元格 ({}, {})",
                        rw + 1,
                        col + 1
                    );
                    // A one-cell array goes away together with its cell.
                    let own_array = finfo.array_rect == Some((rw, col, rw, col));
                    let in_array = !own_array
                        && (finfo.array_rect.is_some()
                        || finfo.ptg_exp.is_some_and(|h| array_hosts.contains(&h))
                        || array_rects
                            .iter()
                            .any(|&(r1, c1, r2, c2)| (r1..=r2).contains(&rw) && (c1..=c2).contains(&col)));
                    ensure!(
                        !in_array,
                        "原包写回暂不支持修改或清除数组公式单元格 ({}, {})",
                        rw + 1,
                        col + 1
                    );
                    let in_table = finfo.table_rect.is_some()
                        || finfo.ptg_tbl.is_some()
                        || finfo.ptg_exp.is_some_and(|h| table_hosts.contains(&h))
                        || table_rects
                            .iter()
                            .any(|&(r1, c1, r2, c2)| (r1..=r2).contains(&rw) && (c1..=c2).contains(&col));
                    ensure!(
                        !in_table,
                        "原包写回暂不支持修改或清除模拟运算表单元格 ({}, {})",
                        rw + 1,
                        col + 1
                    );
                    if finfo.shrfmla.is_some() {
                        broken_shrfmla_hosts.insert((rw, col));
                    }
                }
            }
        }

        // Map every remaining slave cell of a broken SHRFMLA host to its host coordinate.
        let mut slaves_to_materialize: BTreeMap<u16, BTreeMap<u16, (u16, u16)>> = BTreeMap::new();
        if !broken_shrfmla_hosts.is_empty() {
            for (&(rw, col), finfo) in &formula_infos {
                if let Some(target) = finfo.ptg_exp {
                    let host = if shrfmla_by_host.contains_key(&target) {
                        Some(target)
                    } else {
                        shrfmla_rects
                            .iter()
                            .find(|&&((r1, c1, r2, c2), _)| {
                                (r1..=r2).contains(&target.0) && (c1..=c2).contains(&target.1)
                            })
                            .map(|&(_, h)| h)
                    };
                    if let Some(host_coord) = host
                        && broken_shrfmla_hosts.contains(&host_coord)
                        && (rw, col) != host_coord
                    {
                        let has_value_edit = edits_by_row
                            .get(&rw)
                            .and_then(|m| m.get(&col))
                            .is_some_and(|cp| !matches!(cp.value, CellValuePatch::KeepValue));
                        if !has_value_edit {
                            slaves_to_materialize
                                .entry(rw)
                                .or_default()
                                .insert(col, host_coord);
                        }
                    }
                }
            }
        }

        // 5. Ensure brand-new rows exist for any cell insert/style or row-layout patch.
        let emit_blocks = index_item_idx.is_some() || orig_dbcell_count > 0;
        for (&rw, row_edits) in &edits_by_row {
            if rows.contains_key(&rw) {
                continue;
            }
            let needs_row = row_edits.values().any(|cp| match &cp.value {
                CellValuePatch::Formula { .. } => true,
                CellValuePatch::Constant(v) => !matches!(v, Value::Empty) || cp.ixfe.is_some(),
                CellValuePatch::KeepValue => cp.ixfe.is_some(),
            });
            if !needs_row {
                continue;
            }
            rows.insert(
                rw,
                RowData {
                    body: new_row(rw),
                    had_explicit_row_rec: emit_blocks,
                    items: Vec::new(),
                },
            );
        }
        for (&rw, &rp) in &row_layout_by_row {
            let entry = rows.entry(rw).or_insert_with(|| RowData {
                body: new_row(rw),
                had_explicit_row_rec: true,
                items: Vec::new(),
            });
            entry.had_explicit_row_rec = true;
            let mut grbit = u16le(&entry.body, 12)? | DEFAULT_ROW_GRBIT;
            if let Some(h_opt) = rp.height_px {
                match h_opt {
                    Some(px) => {
                        let tw = px_to_row_twips(px);
                        entry.body[6..8].copy_from_slice(&tw.to_le_bytes());
                        if rp.auto_height == Some(true) {
                            grbit &= !0x0040; // auto-sized row keeps fUnsynced = 0
                        } else {
                            grbit |= 0x0040; // manual row height sets fUnsynced = 1
                        }
                    }
                    None => {
                        let reset_tw = if (crate::layout::pt_to_px(default_row_height as f32 / 20.0)
                            - crate::layout::DEFAULT_ROW_H)
                            .abs()
                            <= 0.5
                        {
                            default_row_height
                        } else {
                            0x00FF
                        };
                        entry.body[6..8].copy_from_slice(&reset_tw.to_le_bytes());
                        grbit &= !0x0040;
                    }
                }
            } else if let Some(is_auto) = rp.auto_height {
                if is_auto {
                    grbit &= !0x0040;
                } else {
                    grbit |= 0x0040;
                }
            }
            if let Some(hidden) = rp.hidden {
                if hidden {
                    grbit |= 0x0020; // fDyZero
                } else {
                    grbit &= !0x0020;
                }
            }
            if let Some(level) = rp.outline_level {
                grbit = (grbit & !7) | u16::from(level);
            }
            if let Some(style) = rp.ixfe {
                // The upper four bits describe borders, not the format.
                let flags = u16le(&entry.body, 14)? & 0xF000;
                let ixfe = style.unwrap_or(patch.default_cell_xf);
                entry.body[14..16].copy_from_slice(&(flags | ixfe).to_le_bytes());
                grbit = if style.is_some() { grbit | 0x0080 } else { grbit & !0x0080 };
            }
            entry.body[12..14].copy_from_slice(&grbit.to_le_bytes());
        }

        // 6. Rewrite each row's cells and compute updated ROW bodies and sheet bounds.
        struct BuiltRow {
            rw: u16,
            body: [u8; 16],
            emit_row_rec: bool,
            cell_bytes: Vec<u8>,
        }

        let mut built_rows: Vec<BuiltRow> = Vec::with_capacity(rows.len());
        let mut sheet_min_col: Option<u16> = None;
        let mut sheet_max_col: Option<u16> = None;
        let def_cell_xf = patch.default_cell_xf;

        for (rw, mut row_data) in rows {
            let mut cell_bytes = Vec::new();
            let mut emitter = RowEmitter::new(&mut cell_bytes);
            let row_edits_opt = edits_by_row.remove(&rw);
            let mut row_slaves = slaves_to_materialize.remove(&rw).unwrap_or_default();

            if row_edits_opt.is_some() || !row_slaves.is_empty() {
                let mut row_edits = row_edits_opt.unwrap_or_default();
                row_data.items.sort_by_key(CellItem::col_first);
                let mut prev_end: Option<u16> = None;
                for item in &row_data.items {
                    if let Some(pe) = prev_end {
                        ensure!(
                            item.col_first() >= pe,
                            "工作表第 {} 行存在重叠单元格记录",
                            rw + 1
                        );
                    }
                    prev_end = Some(item.col_last() + 1);
                }

                let row_xf = row_default_xf(&row_data.body);

                let emit_pending_before = |limit_col: Option<u16>,
                                           row_edits: &mut BTreeMap<u16, &CellPatch>,
                                           emitter: &mut RowEmitter<'_>,
                                           sst_ref_delta: &mut i64,
                                           intern_sst: &mut dyn FnMut(&str) -> Result<u32>|
                 -> Result<()> {
                    let keys: Vec<u16> = match limit_col {
                        Some(lim) => row_edits.range(..lim).map(|(&c, _)| c).collect(),
                        None => row_edits.keys().copied().collect(),
                    };
                    for col in keys {
                        let cp = row_edits.remove(&col).unwrap();
                        let base_xf = row_xf
                            .or(col_default_xfs[usize::from(col)])
                            .unwrap_or(def_cell_xf);
                        let target_xf = cp.ixfe.unwrap_or(base_xf);
                        match &cp.value {
                            CellValuePatch::KeepValue | CellValuePatch::Constant(Value::Empty) => {
                                if let Some(explicit_xf) = cp.ixfe {
                                    ensure_cell_unlocked(sheet_protected, xf_locked, base_xf)?;
                                    emitter.emit_blank(rw, col, explicit_xf);
                                }
                            }
                            CellValuePatch::Constant(val) => {
                                ensure_cell_unlocked(sheet_protected, xf_locked, base_xf)?;
                                if emitter.emit_value(rw, col, target_xf, val, intern_sst)? {
                                    *sst_ref_delta += 1;
                                }
                            }
                            CellValuePatch::Formula { rgce, rgcb, array, cached } => {
                                ensure_cell_unlocked(sheet_protected, xf_locked, base_xf)?;
                                emitter.emit_formula(rw, col, target_xf, cached, rgce, rgcb, *array)?;
                            }
                        }
                    }
                    Ok(())
                };

                for item in &row_data.items {
                    emit_pending_before(
                        Some(item.col_first()),
                        &mut row_edits,
                        &mut emitter,
                        &mut sst_ref_delta,
                        intern_sst,
                    )?;

                    match *item {
                        CellItem::Formula { col, raw } => {
                            let slave_host = row_slaves.remove(&col);
                            if let Some(cp) = row_edits.remove(&col) {
                                let finfo = formula_infos
                                    .get(&(rw, col))
                                    .context("内部错误：缺少公式元数据")?;
                                let orig_xf = finfo.ixfe;
                                let target_xf = cp.ixfe.unwrap_or(orig_xf);
                                match &cp.value {
                                    CellValuePatch::KeepValue => {
                                        if let Some(host_coord) = slave_host {
                                            let shr = &shrfmla_by_host[&host_coord];
                                            let mat_rgce = materialize_shrfmla_rgce(
                                                &shr.rgce,
                                                shr.origin,
                                                (rw, col),
                                            )?;
                                            emitter.emit_materialized_formula(
                                                rw,
                                                col,
                                                target_xf,
                                                &finfo.cached_8,
                                                finfo.grbit,
                                                &mat_rgce,
                                                &shr.rgcb,
                                                &raw[finfo.string_tail.clone()],
                                            )?;
                                        } else {
                                            emitter.push_raw_patched_ixfe(col, raw, target_xf);
                                        }
                                    }
                                    CellValuePatch::Constant(val) => {
                                        ensure!(
                                            allow_formula_edits,
                                            "原包写回不改写公式单元格 ({}, {})",
                                            rw + 1,
                                            col + 1
                                        );
                                        ensure_cell_unlocked(sheet_protected, xf_locked, orig_xf)?;
                                        if matches!(val, Value::Empty) {
                                            let col_xf = col_default_xfs[usize::from(col)];
                                            if should_keep_blank_on_clear(
                                                target_xf,
                                                row_xf,
                                                col_xf,
                                                def_cell_xf,
                                            ) || cp.ixfe.is_some()
                                            {
                                                emitter.emit_blank(rw, col, target_xf);
                                            }
                                        } else if emitter.emit_value(
                                            rw,
                                            col,
                                            target_xf,
                                            val,
                                            intern_sst,
                                        )? {
                                            sst_ref_delta += 1;
                                        }
                                    }
                                    CellValuePatch::Formula { rgce, rgcb, array, cached } => {
                                        ensure!(
                                            allow_formula_edits,
                                            "原包写回不改写公式单元格 ({}, {})",
                                            rw + 1,
                                            col + 1
                                        );
                                        ensure_cell_unlocked(sheet_protected, xf_locked, orig_xf)?;
                                        emitter.emit_formula(
                                            rw, col, target_xf, cached, rgce, rgcb, *array,
                                        )?;
                                    }
                                }
                            } else if let Some(host_coord) = slave_host {
                                let finfo = formula_infos
                                    .get(&(rw, col))
                                    .context("内部错误：缺少共享公式从格元数据")?;
                                let shr = &shrfmla_by_host[&host_coord];
                                let mat_rgce =
                                    materialize_shrfmla_rgce(&shr.rgce, shr.origin, (rw, col))?;
                                emitter.emit_materialized_formula(
                                    rw,
                                    col,
                                    finfo.ixfe,
                                    &finfo.cached_8,
                                    finfo.grbit,
                                    &mat_rgce,
                                    &shr.rgcb,
                                    &raw[finfo.string_tail.clone()],
                                )?;
                            } else {
                                emitter.push_raw(col, col, raw);
                            }
                        }
                        CellItem::Single {
                            col,
                            id,
                            ixfe,
                            raw,
                        } => {
                            if let Some(cp) = row_edits.remove(&col) {
                                let target_xf = cp.ixfe.unwrap_or(ixfe);
                                match &cp.value {
                                    CellValuePatch::KeepValue => {
                                        emitter.push_raw_patched_ixfe(col, raw, target_xf);
                                    }
                                    CellValuePatch::Constant(val) => {
                                        ensure!(id != RSTRING, "原包写回不改写富文本内联单元格");
                                        ensure_cell_unlocked(sheet_protected, xf_locked, ixfe)?;
                                        let was_labelsst = id == LABELSST;
                                        if matches!(val, Value::Empty) {
                                            if was_labelsst {
                                                sst_ref_delta -= 1;
                                            }
                                            let col_xf = col_default_xfs[usize::from(col)];
                                            if should_keep_blank_on_clear(
                                                target_xf,
                                                row_xf,
                                                col_xf,
                                                def_cell_xf,
                                            ) || cp.ixfe.is_some()
                                            {
                                                emitter.emit_blank(rw, col, target_xf);
                                            }
                                        } else {
                                            let is_labelsst = emitter.emit_value(
                                                rw,
                                                col,
                                                target_xf,
                                                val,
                                                intern_sst,
                                            )?;
                                            sst_ref_delta +=
                                                i64::from(is_labelsst) - i64::from(was_labelsst);
                                        }
                                    }
                                    CellValuePatch::Formula { rgce, rgcb, array, cached } => {
                                        ensure!(id != RSTRING, "原包写回不改写富文本内联单元格");
                                        ensure_cell_unlocked(sheet_protected, xf_locked, ixfe)?;
                                        if id == LABELSST {
                                            sst_ref_delta -= 1;
                                        }
                                        emitter.emit_formula(
                                            rw, col, target_xf, cached, rgce, rgcb, *array,
                                        )?;
                                    }
                                }
                            } else {
                                emitter.push_raw(col, col, raw);
                            }
                        }
                        CellItem::MulBlank {
                            col_first,
                            col_last,
                            raw,
                        } => {
                            let intersects =
                                row_edits.range(col_first..=col_last).next().is_some();
                            if !intersects {
                                emitter.push_raw(col_first, col_last, raw);
                            } else {
                                let body = &raw[4..];
                                let n = usize::from(col_last - col_first) + 1;
                                let mut blank_run: Vec<u16> = Vec::new();
                                let mut run_start_col = col_first;
                                for k in 0..n {
                                    let col = col_first + (k as u16);
                                    let ixfe = u16le(body, 4 + k * 2)?;
                                    if let Some(cp) = row_edits.remove(&col) {
                                        let target_xf = cp.ixfe.unwrap_or(ixfe);
                                        match &cp.value {
                                            CellValuePatch::KeepValue => {
                                                if blank_run.is_empty() {
                                                    run_start_col = col;
                                                }
                                                blank_run.push(target_xf);
                                            }
                                            CellValuePatch::Constant(Value::Empty) => {
                                                ensure_cell_unlocked(
                                                    sheet_protected,
                                                    xf_locked,
                                                    ixfe,
                                                )?;
                                                let col_xf = col_default_xfs[usize::from(col)];
                                                if should_keep_blank_on_clear(
                                                    target_xf,
                                                    row_xf,
                                                    col_xf,
                                                    def_cell_xf,
                                                ) || cp.ixfe.is_some()
                                                {
                                                    if blank_run.is_empty() {
                                                        run_start_col = col;
                                                    }
                                                    blank_run.push(target_xf);
                                                } else if !blank_run.is_empty() {
                                                    emitter.emit_mulblank(
                                                        rw,
                                                        run_start_col,
                                                        &blank_run,
                                                    );
                                                    blank_run.clear();
                                                }
                                            }
                                            CellValuePatch::Constant(val) => {
                                                ensure_cell_unlocked(
                                                    sheet_protected,
                                                    xf_locked,
                                                    ixfe,
                                                )?;
                                                if !blank_run.is_empty() {
                                                    emitter.emit_mulblank(
                                                        rw,
                                                        run_start_col,
                                                        &blank_run,
                                                    );
                                                    blank_run.clear();
                                                }
                                                if emitter.emit_value(
                                                    rw,
                                                    col,
                                                    target_xf,
                                                    val,
                                                    intern_sst,
                                                )? {
                                                    sst_ref_delta += 1;
                                                }
                                            }
                                            CellValuePatch::Formula { rgce, rgcb, array, cached } => {
                                                ensure_cell_unlocked(
                                                    sheet_protected,
                                                    xf_locked,
                                                    ixfe,
                                                )?;
                                                if !blank_run.is_empty() {
                                                    emitter.emit_mulblank(
                                                        rw,
                                                        run_start_col,
                                                        &blank_run,
                                                    );
                                                    blank_run.clear();
                                                }
                                                emitter.emit_formula(
                                                    rw, col, target_xf, cached, rgce, rgcb, *array,
                                                )?;
                                            }
                                        }
                                    } else {
                                        if blank_run.is_empty() {
                                            run_start_col = col;
                                        }
                                        blank_run.push(ixfe);
                                    }
                                }
                                if !blank_run.is_empty() {
                                    emitter.emit_mulblank(rw, run_start_col, &blank_run);
                                }
                            }
                        }
                        CellItem::MulRk {
                            col_first,
                            col_last,
                            raw,
                        } => {
                            let intersects =
                                row_edits.range(col_first..=col_last).next().is_some();
                            if !intersects {
                                emitter.push_raw(col_first, col_last, raw);
                            } else {
                                let body = &raw[4..];
                                let n = usize::from(col_last - col_first) + 1;
                                let mut rk_run: Vec<(u16, u32)> = Vec::new();
                                let mut run_start_col = col_first;
                                for k in 0..n {
                                    let col = col_first + (k as u16);
                                    let ixfe = u16le(body, 4 + k * 6)?;
                                    let orig_rk = u32le(body, 6 + k * 6)?;
                                    if let Some(cp) = row_edits.remove(&col) {
                                        let target_xf = cp.ixfe.unwrap_or(ixfe);
                                        match &cp.value {
                                            CellValuePatch::KeepValue => {
                                                if rk_run.is_empty() {
                                                    run_start_col = col;
                                                }
                                                rk_run.push((target_xf, orig_rk));
                                            }
                                            CellValuePatch::Constant(Value::Number(num))
                                                if encode_rk(*num).is_some() =>
                                            {
                                                ensure_cell_unlocked(
                                                    sheet_protected,
                                                    xf_locked,
                                                    ixfe,
                                                )?;
                                                if rk_run.is_empty() {
                                                    run_start_col = col;
                                                }
                                                rk_run
                                                    .push((target_xf, encode_rk(*num).unwrap()));
                                            }
                                            CellValuePatch::Constant(val) => {
                                                ensure_cell_unlocked(
                                                    sheet_protected,
                                                    xf_locked,
                                                    ixfe,
                                                )?;
                                                if !rk_run.is_empty() {
                                                    emitter.emit_mulrk(
                                                        rw,
                                                        run_start_col,
                                                        &rk_run,
                                                    );
                                                    rk_run.clear();
                                                }
                                                if matches!(val, Value::Empty) {
                                                    let col_xf = col_default_xfs[usize::from(col)];
                                                    if should_keep_blank_on_clear(
                                                        target_xf,
                                                        row_xf,
                                                        col_xf,
                                                        def_cell_xf,
                                                    ) || cp.ixfe.is_some()
                                                    {
                                                        emitter.emit_blank(rw, col, target_xf);
                                                    }
                                                } else if emitter.emit_value(
                                                    rw,
                                                    col,
                                                    target_xf,
                                                    val,
                                                    intern_sst,
                                                )? {
                                                    sst_ref_delta += 1;
                                                }
                                            }
                                            CellValuePatch::Formula { rgce, rgcb, array, cached } => {
                                                ensure_cell_unlocked(
                                                    sheet_protected,
                                                    xf_locked,
                                                    ixfe,
                                                )?;
                                                if !rk_run.is_empty() {
                                                    emitter.emit_mulrk(
                                                        rw,
                                                        run_start_col,
                                                        &rk_run,
                                                    );
                                                    rk_run.clear();
                                                }
                                                emitter.emit_formula(
                                                    rw, col, target_xf, cached, rgce, rgcb, *array,
                                                )?;
                                            }
                                        }
                                    } else {
                                        if rk_run.is_empty() {
                                            run_start_col = col;
                                        }
                                        rk_run.push((ixfe, orig_rk));
                                    }
                                }
                                if !rk_run.is_empty() {
                                    emitter.emit_mulrk(rw, run_start_col, &rk_run);
                                }
                            }
                        }
                    }
                }

                emit_pending_before(
                    None,
                    &mut row_edits,
                    &mut emitter,
                    &mut sst_ref_delta,
                    intern_sst,
                )?;

                let col_mic = emitter.min_col.unwrap_or(0);
                let col_mac = emitter.max_col.map_or(0, |m| m + 1);
                row_data.body[2..4].copy_from_slice(&col_mic.to_le_bytes());
                row_data.body[4..6].copy_from_slice(&col_mac.to_le_bytes());
            } else {
                for item in &row_data.items {
                    emitter.push_raw(item.col_first(), item.col_last(), item.raw());
                }
            }

            if let Some(c) = emitter.min_col {
                sheet_min_col = Some(sheet_min_col.map_or(c, |m| m.min(c)));
            }
            if let Some(c) = emitter.max_col {
                sheet_max_col = Some(sheet_max_col.map_or(c, |m| m.max(c)));
            }

            built_rows.push(BuiltRow {
                rw,
                body: row_data.body,
                emit_row_rec: emit_blocks || row_data.had_explicit_row_rec,
                cell_bytes,
            });
        }

        // 7. Serialize the cell table into rwMic-anchored 32-row blocks when indexed.
        dbcell_count = 0;
        if emit_blocks && !built_rows.is_empty() {
            let first_rw = built_rows[0].rw;
            let last_rw = built_rows[built_rows.len() - 1].rw;
            let num_blocks = usize::from(last_rw - first_rw) / 32 + 1;
            let mut cursor = 0usize;
            for blk in 0..num_blocks {
                let start_idx = cursor;
                while cursor < built_rows.len()
                    && usize::from(built_rows[cursor].rw - first_rw) / 32 == blk
                {
                    cursor += 1;
                }
                if start_idx == cursor {
                    push_rec(&mut cell_table_bytes, DBCELL, &[0u8; 4])?;
                    dbcell_count += 1;
                    continue;
                }
                let block = &built_rows[start_idx..cursor];
                let k = block.len();
                let block_start = cell_table_bytes.len();

                for row in block {
                    push_rec(&mut cell_table_bytes, ROW, &row.body)?;
                }

                let mut row_cell_lens = Vec::with_capacity(k);
                for row in block {
                    let before = cell_table_bytes.len();
                    cell_table_bytes.extend_from_slice(&row.cell_bytes);
                    row_cell_lens.push(cell_table_bytes.len() - before);
                }

                let db_rtrw = u32::try_from(cell_table_bytes.len() - block_start)
                    .context("DBCELL 回溯偏移超出 u32 范围")?;
                let mut db_body = Vec::with_capacity(4 + 2 * k);
                db_body.extend_from_slice(&db_rtrw.to_le_bytes());
                let first_off = u16::try_from(20 * (k - 1))
                    .context("DBCELL 首行偏移超出 u16 范围")?;
                db_body.extend_from_slice(&first_off.to_le_bytes());
                for &prev_len in &row_cell_lens[..k - 1] {
                    let off = u16::try_from(prev_len)
                        .context("单行 BIFF8 单元格记录超出 DBCELL 65535 字节偏移上限")?;
                    db_body.extend_from_slice(&off.to_le_bytes());
                }
                push_rec(&mut cell_table_bytes, DBCELL, &db_body)?;
                dbcell_count += 1;
            }
            debug_assert_eq!(cursor, built_rows.len());
        } else if !emit_blocks {
            for row in &built_rows {
                if row.emit_row_rec {
                    push_rec(&mut cell_table_bytes, ROW, &row.body)?;
                }
            }
            for row in &built_rows {
                cell_table_bytes.extend_from_slice(&row.cell_bytes);
            }
        }

        let (rw_mic, rw_mac) = match (built_rows.first(), built_rows.last()) {
            (Some(first), Some(last)) => (u32::from(first.rw), u32::from(last.rw) + 1),
            _ => (0, 0),
        };
        let (col_mic, col_mac) = match (sheet_min_col, sheet_max_col) {
            (Some(c1), Some(c2)) => (c1, c2 + 1),
            _ => (0, 0),
        };
        updated_bounds = Some((rw_mic, rw_mac, col_mic, col_mac));
    }

    // 8. Scan epilogue (`ct_end..`) for MERGEDCELLS, primary WINDOW2/SCL/PANE/SELECTION, HLINK/HLINKTOOLTIP, and NOTE/OBJ/TXO.
    let mut first_merge_idx: Option<usize> = None;
    let mut last_merge_idx: Option<usize> = None;
    let mut primary_w2_idx: Option<usize> = None;
    let mut primary_scl_idx: Option<usize> = None;
    let mut primary_pane_idx: Option<usize> = None;
    let mut primary_sel_indices: Vec<usize> = Vec::new();
    let mut first_protect_or_eof_idx: Option<usize> = None;
    let mut first_post_hlink_idx: Option<usize> = None;
    let mut last_hlink_idx: Option<usize> = None;
    let mut hlink_skips: HashSet<usize> = HashSet::new();
    let mut in_primary_view = false;

    let mut note_id_by_cell: HashMap<(u32, u32), u16> = HashMap::new();
    let mut txo_by_obj_id: HashMap<u16, (usize, usize, u16)> = HashMap::new();
    let mut last_comment_obj: Option<u16> = None;

    let hlink_patch = patch.hyperlinks.as_ref().filter(|hp| !hp.is_empty());

    let mut ei = ct_end;
    while ei < top_items.len() {
        let TopItem::Record { id, ref span } = top_items[ei] else {
            last_comment_obj = None;
            ei += 1;
            continue;
        };
        let body = &sheet_bytes[span.start + 4..span.end];
        match id {
            MERGEDCELLS => {
                first_merge_idx.get_or_insert(ei);
                last_merge_idx = Some(ei);
                ei += 1;
            }
            WINDOW2 => {
                if primary_w2_idx.is_none() {
                    primary_w2_idx = Some(ei);
                    in_primary_view = true;
                } else {
                    in_primary_view = false;
                }
                ei += 1;
            }
            SCL if in_primary_view => {
                primary_scl_idx.get_or_insert(ei);
                ei += 1;
            }
            PANE if in_primary_view => {
                primary_pane_idx.get_or_insert(ei);
                ei += 1;
            }
            SELECTION if in_primary_view => {
                primary_sel_indices.push(ei);
                ei += 1;
            }
            HLINK => {
                last_hlink_idx = Some(ei);
                if let Some(hp) = hlink_patch
                    && body.len() >= 8
                {
                    let key = (u32::from(u16le(body, 0)?), u32::from(u16le(body, 4)?));
                    if hp.removed.contains(&key) || hp.upserts.contains_key(&key) {
                        hlink_skips.insert(ei);
                    }
                }
                ei += 1;
            }
            HLINKTOOLTIP => {
                if body.len() >= 10 && u16le(body, 0)? == HLINKTOOLTIP {
                    last_hlink_idx = Some(ei);
                    if let Some(hp) = hlink_patch {
                        let key = (u32::from(u16le(body, 2)?), u32::from(u16le(body, 6)?));
                        if hp.removed.contains(&key) || hp.upserts.contains_key(&key) {
                            hlink_skips.insert(ei);
                        }
                    }
                }
                ei += 1;
            }
            DVAL | SHEETEXT | FEATHEADR => {
                first_post_hlink_idx.get_or_insert(ei);
                ei += 1;
            }
            PROTECT | PASSWORD | EOF => {
                first_protect_or_eof_idx.get_or_insert(ei);
                first_post_hlink_idx.get_or_insert(ei);
                ei += 1;
            }
            NOTE if body.len() >= 8 => {
                let rw = u32::from(u16le(body, 0)?);
                let col = u32::from(u16le(body, 2)?);
                let id_obj = u16le(body, 6)?;
                if id_obj != 0 {
                    note_id_by_cell.insert((rw, col), id_obj);
                }
                ei += 1;
            }
            OBJ if body.len() >= 8 => {
                let ft = u16le(body, 0)?;
                let ot = u16le(body, 4)?;
                let oid = u16le(body, 6)?;
                if ft == 0x0015 && ot == 0x0019 {
                    last_comment_obj = Some(oid);
                } else {
                    last_comment_obj = None;
                }
                ei += 1;
            }
            TXO if body.len() >= 18 => {
                let start_idx = ei;
                let orig_cch = usize::from(u16le(body, 10)?);
                let orig_cb_runs = usize::from(u16le(body, 12)?);
                ei += 1;
                let mut rem_chars = orig_cch;
                while rem_chars > 0 && ei < top_items.len() {
                    let TopItem::Record {
                        id: CONTINUE,
                        span: ref cspan,
                    } = top_items[ei]
                    else {
                        break;
                    };
                    let cbody = &sheet_bytes[cspan.start + 4..cspan.end];
                    if let Some((&flags, raw)) = cbody.split_first() {
                        let step = if flags & 1 != 0 {
                            raw.len() / 2
                        } else {
                            raw.len()
                        };
                        rem_chars = rem_chars.saturating_sub(step);
                    } else {
                        break;
                    }
                    ei += 1;
                }
                let mut rem_runs = orig_cb_runs;
                let mut runs_buf = Vec::new();
                while rem_runs > 0 && ei < top_items.len() {
                    let TopItem::Record {
                        id: CONTINUE,
                        span: ref cspan,
                    } = top_items[ei]
                    else {
                        break;
                    };
                    let cbody = &sheet_bytes[cspan.start + 4..cspan.end];
                    if runs_buf.len() < 4 {
                        runs_buf.extend_from_slice(cbody);
                    }
                    rem_runs = rem_runs.saturating_sub(cbody.len());
                    ei += 1;
                }
                let first_ifnt = if runs_buf.len() >= 4 {
                    u16le(&runs_buf, 2)?
                } else {
                    0
                };
                if let Some(oid) = last_comment_obj.take() {
                    txo_by_obj_id.insert(oid, (start_idx, ei, first_ifnt));
                }
            }
            _ => {
                ei += 1;
            }
        }
    }

    // Build TXO replacements for existing note text edits (zero MSODRAWING/OBJ/NOTE mutation).
    let mut txo_replacements: HashMap<usize, (usize, Vec<u8>)> = HashMap::new();
    for (&(r, c), new_text) in &patch.note_texts {
        let oid = *note_id_by_cell.get(&(r, c)).with_context(|| {
            format!(
                "工作表未找到 ({}, {}) 对应的原 BIFF8 批注对象，不能原地修改批注",
                r + 1,
                c + 1
            )
        })?;
        let &(txo_start_idx, txo_end_idx, first_ifnt) =
            txo_by_obj_id.get(&oid).with_context(|| {
                format!(
                    "工作表批注 ({}, {}) 缺少可匹配的 TXO 文本框记录 (idObj={oid})",
                    r + 1,
                    c + 1
                )
            })?;
        let txo_span = top_items[txo_start_idx].span();
        let orig_txo_body = &sheet_bytes[txo_span.start + 4..txo_span.end];
        let patched_bytes = build_patched_txo_bytes(orig_txo_body, first_ifnt, new_text)?;
        txo_replacements.insert(txo_start_idx, (txo_end_idx, patched_bytes));
    }

    let rebuilt_merges_bytes = match &patch.merges {
        Some(merges) => Some(build_mergedcells_bytes(merges)?),
        None => None,
    };

    let norm_freeze: Option<Option<(u32, u32)>> = patch
        .freeze
        .map(|f| f.filter(|&(r, c)| r != 0 || c != 0));
    let new_pane_bytes: Option<Vec<u8>> = match norm_freeze {
        Some(Some((r, c))) => Some(build_pane_record(r, c)?),
        _ => None,
    };
    let new_scl_bytes: Option<Vec<u8>> = match patch.zoom_scale {
        Some(z) if z != 100 => Some(build_scl_record(z)?),
        _ => None,
    };
    let target_sel_pnn: Option<u8> = norm_freeze.map(|f| match f {
        None => 3,
        Some((0, _)) => 1,
        Some((_, 0)) => 2,
        Some(_) => 0,
    });
    let need_view_patch = norm_freeze.is_some() || patch.zoom_scale.is_some();

    // Determine insertion anchor when adding MERGEDCELLS to a sheet that had none.
    let merge_insert_after_idx: Option<usize> = if rebuilt_merges_bytes.is_some()
        && first_merge_idx.is_none()
    {
        primary_sel_indices
            .last()
            .copied()
            .or(primary_pane_idx)
            .or(primary_scl_idx)
            .or(primary_w2_idx)
    } else {
        None
    };

    let page_edit_plan = match patch.page.as_ref() {
        Some(pp) if !pp.is_empty() => Some(build_page_setup_edits(
            sheet_bytes,
            &top_items,
            ct_start,
            index_item_idx,
            defcolwidth_item_idx,
            first_colinfo_item_idx,
            dimensions_item_idx,
            pp,
        )?),
        _ => None,
    };

    // AutoFilter header plan (`FILTERMODE`, `AUTOFILTERINFO`, `AUTOFILTER`).
    let af_skips: HashSet<usize> = if patch.autofilter.is_some() {
        af_record_indices.iter().copied().collect()
    } else {
        HashSet::new()
    };
    let first_af_header_idx: Option<usize> = if patch.autofilter.is_some() {
        af_record_indices.iter().copied().find(|&i| i < ct_start)
    } else {
        None
    };
    let rebuilt_af_bytes: Vec<u8> = match &patch.autofilter {
        Some(Some(recs)) => {
            let mut buf = Vec::new();
            for (tag, body) in recs {
                push_rec(&mut buf, *tag, body)?;
            }
            buf
        }
        _ => Vec::new(),
    };
    let af_insert_before_idx: Option<usize> = if !rebuilt_af_bytes.is_empty()
        && first_af_header_idx.is_none()
    {
        Some(
            defcolwidth_item_idx
                .or(first_colinfo_item_idx)
                .or(dimensions_item_idx)
                .unwrap_or(ct_start),
        )
    } else {
        None
    };

    // Hyperlink epilogue upsert payload (`HLINK` + optional `HLINKTOOLTIP` in deterministic order).
    let mut hlink_upserts_bytes = Vec::new();
    if let Some(hp) = hlink_patch {
        for (hlink_body, tip_opt) in hp.upserts.values() {
            push_rec(&mut hlink_upserts_bytes, HLINK, hlink_body)?;
            if let Some(tip_body) = tip_opt {
                push_rec(&mut hlink_upserts_bytes, HLINKTOOLTIP, tip_body)?;
            }
        }
    }
    let eof_idx = top_items.len() - 1;
    let synth_view_before_idx = first_protect_or_eof_idx.unwrap_or(eof_idx);
    let hlink_insert_after_idx: Option<usize> = if !hlink_upserts_bytes.is_empty() {
        last_hlink_idx
            .or(last_merge_idx)
            .or(merge_insert_after_idx)
            .or_else(|| {
                primary_sel_indices
                    .last()
                    .copied()
                    .or(primary_pane_idx)
                    .or(primary_scl_idx)
                    .or(primary_w2_idx)
            })
    } else {
        None
    };
    let hlink_insert_before_idx: Option<usize> = if !hlink_upserts_bytes.is_empty()
        && hlink_insert_after_idx.is_none()
    {
        Some(first_post_hlink_idx.unwrap_or(eof_idx))
    } else {
        None
    };

    // 9. Assemble the final worksheet substream (`BOF`..=`EOF`).
    let mut out = Vec::with_capacity(
        sheet_bytes.len() + 256 + rebuilt_af_bytes.len() + hlink_upserts_bytes.len(),
    );
    let mut emitted_colinfo = false;
    let mut emitted_af = false;
    // GUTS precedes DEFAULTROWHEIGHT and WSBOOL. Preserve an existing record's unused words.
    let guts_at = if patch.outline_gutters.is_some() {
        let header = &top_items[..ct_start];
        header.iter().position(|item| matches!(item, TopItem::Record { id: crate::xls_layout::GUTS, .. }))
            .or_else(|| header.iter().position(|item| {
                matches!(item, TopItem::Record { id: DEFAULTROWHEIGHT | WSBOOL | COLINFO | DIMENSIONS, .. })
            }))
    } else {
        None
    };

    for (idx, item) in top_items[..ct_start].iter().enumerate() {
        if let Some(ref page_plan) = page_edit_plan
            && let Some(chunks) = page_plan.insert_before.get(&idx)
        {
            for chunk in chunks {
                out.extend_from_slice(chunk);
            }
        }
        if Some(idx) == guts_at && let Some(mut guts) = patch.outline_gutters {
            let existing = matches!(item, TopItem::Record { id: crate::xls_layout::GUTS, .. });
            if existing {
                let span = item.span();
                ensure!(span.len() == 12, "GUTS 记录长度无效");
                guts[..4].copy_from_slice(&sheet_bytes[span.start + 4..span.start + 8]);
            }
            push_rec(&mut out, crate::xls_layout::GUTS, &guts)?;
            if existing {
                continue;
            }
        }
        if !emitted_af && af_insert_before_idx == Some(idx) {
            out.extend_from_slice(&rebuilt_af_bytes);
            emitted_af = true;
        }
        if af_skips.contains(&idx) {
            if !emitted_af && first_af_header_idx == Some(idx) {
                out.extend_from_slice(&rebuilt_af_bytes);
                emitted_af = true;
            }
            continue;
        }
        if let Some(ref page_plan) = page_edit_plan {
            if page_plan.skips.contains(&idx) {
                continue;
            }
            if let Some(repl) = page_plan.replacements.get(&idx) {
                out.extend_from_slice(repl);
                continue;
            }
        }
        if let Some(ref ci_bytes) = rebuilt_colinfo_bytes {
            if matches!(item, TopItem::Record { id: COLINFO, .. }) {
                if !emitted_colinfo {
                    out.extend_from_slice(ci_bytes);
                    emitted_colinfo = true;
                }
                continue;
            }
            if !emitted_colinfo
                && first_colinfo_item_idx.is_none()
                && Some(idx) == dimensions_item_idx
            {
                out.extend_from_slice(ci_bytes);
                emitted_colinfo = true;
            }
        }

        if Some(idx) == index_item_idx
            && let Some((rw_mic, rw_mac, _, _)) = updated_bounds
        {
            let span = item.span();
            let orig_body = &sheet_bytes[span.start + 4..span.end];
            let mut body = Vec::with_capacity(16 + 4 * dbcell_count);
            body.extend_from_slice(&orig_body[0..4]);
            body.extend_from_slice(&rw_mic.to_le_bytes());
            body.extend_from_slice(&rw_mac.to_le_bytes());
            body.extend_from_slice(&orig_body[12..16]);
            body.resize(16 + 4 * dbcell_count, 0);
            push_rec(&mut out, INDEX, &body)?;
        } else if Some(idx) == dimensions_item_idx
            && let Some((rw_mic, rw_mac, col_mic, col_mac)) = updated_bounds
        {
            let span = item.span();
            let orig_body = &sheet_bytes[span.start + 4..span.end];
            let mut body = [0u8; 14];
            body[0..4].copy_from_slice(&rw_mic.to_le_bytes());
            body[4..8].copy_from_slice(&rw_mac.to_le_bytes());
            body[8..10].copy_from_slice(&col_mic.to_le_bytes());
            body[10..12].copy_from_slice(&col_mac.to_le_bytes());
            body[12..14].copy_from_slice(&orig_body[12..14]);
            push_rec(&mut out, DIMENSIONS, &body)?;
        } else {
            out.extend_from_slice(&sheet_bytes[item.span()]);
        }
        let _ = defcolwidth_item_idx;
    }

    if let Some(ref page_plan) = page_edit_plan
        && let Some(chunks) = page_plan.insert_before.get(&ct_start)
    {
        for chunk in chunks {
            out.extend_from_slice(chunk);
        }
    }

    if !emitted_af && !rebuilt_af_bytes.is_empty() {
        out.extend_from_slice(&rebuilt_af_bytes);
        emitted_af = true;
    }
    let _ = emitted_af;

    if let Some(ref ci_bytes) = rebuilt_colinfo_bytes
        && !emitted_colinfo
    {
        out.extend_from_slice(ci_bytes);
    }

    if cell_table_dirty {
        out.extend_from_slice(&cell_table_bytes);
    } else {
        for item in &top_items[ct_start..ct_end] {
            out.extend_from_slice(&sheet_bytes[item.span()]);
        }
    }

    let mut emitted_merges = false;
    let mut emitted_synth_view = false;
    let mut emitted_hlinks = false;

    let mut idx = ct_end;
    while idx < top_items.len() {
        // Synthesize primary WINDOW2 (+ SCL + PANE) before PROTECT/EOF if the original sheet had none.
        if need_view_patch
            && primary_w2_idx.is_none()
            && !emitted_synth_view
            && idx == synth_view_before_idx
        {
            let mut flags = 0x00B6u16;
            if matches!(norm_freeze, Some(Some(_))) {
                flags |= 0x0108;
            }
            let mut w2 = [0u8; 18];
            w2[0..2].copy_from_slice(&flags.to_le_bytes());
            w2[6] = 0x40;
            push_rec(&mut out, WINDOW2, &w2)?;
            if let Some(ref scl) = new_scl_bytes {
                out.extend_from_slice(scl);
            }
            if let Some(ref pane) = new_pane_bytes {
                out.extend_from_slice(pane);
            }
            emitted_synth_view = true;
        }

        // Emit MERGEDCELLS before PROTECT/EOF if no earlier anchor existed.
        if let Some(ref mb) = rebuilt_merges_bytes
            && !emitted_merges
            && first_merge_idx.is_none()
            && merge_insert_after_idx.is_none()
            && idx == synth_view_before_idx
        {
            out.extend_from_slice(mb);
            emitted_merges = true;
        }

        // Emit HLINK / HLINKTOOLTIP before DVAL/SHEETEXT/FEATHEADR/PROTECT/EOF if no earlier anchor existed.
        if !emitted_hlinks && hlink_insert_before_idx == Some(idx) {
            out.extend_from_slice(&hlink_upserts_bytes);
            emitted_hlinks = true;
        }

        // Skip replaced/removed AutoFilter records if any appeared in the epilogue.
        if af_skips.contains(&idx) {
            idx += 1;
            continue;
        }

        // Skip replaced/removed HLINK / HLINKTOOLTIP records, preserving upsert anchor if last.
        if hlink_skips.contains(&idx) {
            if !emitted_hlinks && hlink_insert_after_idx == Some(idx) {
                out.extend_from_slice(&hlink_upserts_bytes);
                emitted_hlinks = true;
            }
            idx += 1;
            continue;
        }

        // TXO note text replacement (skips original TXO + its text/runs CONTINUEs).
        if let Some((end_idx, repl_bytes)) = txo_replacements.get(&idx) {
            out.extend_from_slice(repl_bytes);
            idx = *end_idx;
            continue;
        }
        if let Some(ref page_plan) = page_edit_plan {
            if page_plan.skips.contains(&idx) {
                idx += 1;
                continue;
            }
            if let Some(repl) = page_plan.replacements.get(&idx) {
                out.extend_from_slice(repl);
                idx += 1;
                continue;
            }
        }

        let item = &top_items[idx];
        let mut emit_merge_after = merge_insert_after_idx == Some(idx);

        if Some(idx) == primary_w2_idx && need_view_patch {
            let span = item.span();
            let mut body = sheet_bytes[span.start + 4..span.end].to_vec();
            ensure!(body.len() >= 10, "WINDOW2 记录长度无效");
            if let Some(f_opt) = norm_freeze {
                let mut opts = u16le(&body, 0)?;
                if f_opt.is_some() {
                    opts |= 0x0108;
                } else {
                    opts &= !0x0108;
                }
                body[0..2].copy_from_slice(&opts.to_le_bytes());
            }
            push_rec(&mut out, WINDOW2, &body)?;
            if primary_scl_idx.is_none()
                && let Some(ref scl) = new_scl_bytes
            {
                out.extend_from_slice(scl);
            }
            if primary_pane_idx.is_none()
                && primary_scl_idx.is_none()
                && let Some(ref pane) = new_pane_bytes
            {
                out.extend_from_slice(pane);
            }
        } else if Some(idx) == primary_scl_idx && need_view_patch {
            match patch.zoom_scale {
                Some(100) => { /* remove SCL */ }
                Some(_) => {
                    if let Some(ref scl) = new_scl_bytes {
                        out.extend_from_slice(scl);
                    }
                }
                None => {
                    out.extend_from_slice(&sheet_bytes[item.span()]);
                }
            }
            if primary_pane_idx.is_none()
                && let Some(ref pane) = new_pane_bytes
            {
                out.extend_from_slice(pane);
            }
        } else if Some(idx) == primary_pane_idx && norm_freeze.is_some() {
            if let Some(ref pane) = new_pane_bytes {
                out.extend_from_slice(pane);
            }
        } else if let Some(pnn) = target_sel_pnn
            && primary_sel_indices.contains(&idx)
        {
            if primary_sel_indices.first() == Some(&idx) {
                let span = item.span();
                let mut body = sheet_bytes[span.start + 4..span.end].to_vec();
                if !body.is_empty() {
                    body[0] = pnn;
                }
                push_rec(&mut out, SELECTION, &body)?;
            }
            // Drop extra stale pane SELECTION records; emit merges after the last original SELECTION slot.
        } else if rebuilt_merges_bytes.is_some()
            && matches!(item, TopItem::Record { id: MERGEDCELLS, .. })
        {
            if !emitted_merges {
                out.extend_from_slice(rebuilt_merges_bytes.as_ref().unwrap());
                emitted_merges = true;
            }
            emit_merge_after = false;
        } else {
            out.extend_from_slice(&sheet_bytes[item.span()]);
        }

        if emit_merge_after
            && !emitted_merges
            && let Some(ref mb) = rebuilt_merges_bytes
        {
            out.extend_from_slice(mb);
            emitted_merges = true;
        }

        if !emitted_hlinks && hlink_insert_after_idx == Some(idx) {
            out.extend_from_slice(&hlink_upserts_bytes);
            emitted_hlinks = true;
        }

        idx += 1;
    }
    ensure!(
        emitted_hlinks || hlink_upserts_bytes.is_empty(),
        "内部错误：超链接记录未写入工作表子流"
    );

    Ok(RewrittenSheet {
        bytes: out,
        sst_ref_delta,
        dbcell_count,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::path::Path;

    const FIXTURE_INVOICE: &str = "tests/fixtures/xls-m0/wps_invoice_ledger.xls";
    const FIXTURE_RECON: &str = "tests/fixtures/xls-m0/wps_recon_attendance.xls";
    const FIXTURE_FEATURES: &str = "tests/fixtures/qa01/formats/features.xls";
    const FIXTURE_REAL_EXCEL: &str = "tests/fixtures/real_excel.xls";

    fn read_workbook_stream(rel_path: &str) -> Vec<u8> {
        let full = Path::new(env!("CARGO_MANIFEST_DIR")).join(rel_path);
        let mut cf = cfb::open(&full).unwrap_or_else(|e| panic!("open {}: {e}", full.display()));
        let part = if cf.is_stream("/Workbook") {
            "/Workbook"
        } else {
            "/Book"
        };
        let mut buf = Vec::new();
        cf.open_stream(part).unwrap().read_to_end(&mut buf).unwrap();
        buf
    }

    fn extract_worksheets(stream: &[u8]) -> (Vec<(String, usize, Vec<u8>)>, Vec<bool>) {
        let mut sheets = Vec::new();
        let mut xf_locked = Vec::new();
        let mut p = 0usize;
        while p + 4 <= stream.len() {
            let id = u16::from_le_bytes([stream[p], stream[p + 1]]);
            let len = usize::from(u16::from_le_bytes([stream[p + 2], stream[p + 3]]));
            let body = &stream[p + 4..p + 4 + len];
            p += 4 + len;
            match id {
                0x00E0 => {
                    xf_locked.push(body.get(4).is_some_and(|&b| b & 1 != 0));
                }
                0x0085 => {
                    let bof_off = u32::from_le_bytes(body[0..4].try_into().unwrap()) as usize;
                    if body[5] != 0 {
                        continue;
                    }
                    let cch = usize::from(body[6]);
                    let wide = body[7] & 1 != 0;
                    let name = if wide {
                        let units: Vec<u16> = body[8..8 + cch * 2]
                            .chunks_exact(2)
                            .map(|c| u16::from_le_bytes([c[0], c[1]]))
                            .collect();
                        String::from_utf16(&units).unwrap()
                    } else {
                        body[8..8 + cch].iter().map(|&c| char::from(c)).collect()
                    };
                    // Extract exact BOF..=EOF substream slice
                    let mut sp = bof_off;
                    let mut depth = 0usize;
                    loop {
                        let sid = u16::from_le_bytes([stream[sp], stream[sp + 1]]);
                        let slen =
                            usize::from(u16::from_le_bytes([stream[sp + 2], stream[sp + 3]]));
                        sp += 4 + slen;
                        if sid == BOF {
                            depth += 1;
                        } else if sid == EOF {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                    }
                    sheets.push((name, bof_off, stream[bof_off..sp].to_vec()));
                }
                EOF => break,
                _ => {}
            }
        }
        (sheets, xf_locked)
    }

    fn parse_top_records(sheet: &[u8]) -> Vec<(usize, u16, Vec<u8>)> {
        let mut out = Vec::new();
        let mut p = 0usize;
        let mut depth = 0usize;
        while p + 4 <= sheet.len() {
            let start = p;
            let id = u16::from_le_bytes([sheet[p], sheet[p + 1]]);
            let len = usize::from(u16::from_le_bytes([sheet[p + 2], sheet[p + 3]]));
            let body = sheet[p + 4..p + 4 + len].to_vec();
            p += 4 + len;
            if id == BOF {
                depth += 1;
            }
            if depth == 1 {
                out.push((start, id, body));
            }
            if id == EOF {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
        }
        out
    }

    /// Validates all DBCELL records, ROW colMic/colMac, DIMENSIONS, and INDEX structure inside
    /// a rewritten worksheet substream.
    fn assert_valid_biff8_worksheet(sheet: &[u8]) {
        let recs = parse_top_records(sheet);
        let dbcells: Vec<(usize, &[u8])> = recs
            .iter()
            .filter(|(_, id, _)| *id == DBCELL)
            .map(|(off, _, b)| (*off, b.as_slice()))
            .collect();

        // Check INDEX record sizing and rwMic/rwMac block-count compliance if present.
        let mut index_rw_mic: Option<u16> = None;
        if let Some((_, _, idx_body)) = recs.iter().find(|(_, id, _)| *id == INDEX) {
            let rw_mic = u32::from_le_bytes(idx_body[4..8].try_into().unwrap());
            let rw_mac = u32::from_le_bytes(idx_body[8..12].try_into().unwrap());
            let expected_slots = if rw_mac > rw_mic {
                (rw_mac - rw_mic).div_ceil(32) as usize
            } else {
                0
            };
            assert_eq!(dbcells.len(), expected_slots, "INDEX rwMic..rwMac block count mismatch");
            assert_eq!(idx_body.len(), 16 + 4 * dbcells.len());
            if rw_mac > rw_mic {
                index_rw_mic = Some(rw_mic as u16);
            }
        }

        // Verify every DBCELL dbRtrw + rgwOff math (including empty 4-byte intermediate DBCELLs).
        for (blk_idx, &(dbc_off, dbc_body)) in dbcells.iter().enumerate() {
            let db_rtrw = u32::from_le_bytes(dbc_body[0..4].try_into().unwrap()) as usize;
            if dbc_body.len() == 4 {
                assert_eq!(db_rtrw, 0, "empty DBCELL must have dbRtrw == 0");
                continue;
            }
            let first_row_off = dbc_off.checked_sub(db_rtrw).expect("valid dbRtrw");
            let block_recs: Vec<&(usize, u16, Vec<u8>)> = recs
                .iter()
                .filter(|(o, _, _)| *o >= first_row_off && *o < dbc_off)
                .collect();
            let row_count = block_recs.iter().take_while(|(_, id, _)| *id == ROW).count();
            assert!(row_count >= 1 && row_count <= 32, "invalid row_count={row_count}");
            assert_eq!(
                dbc_body.len(),
                4 + 2 * row_count,
                "DBCELL rgwOff length mismatch"
            );
            let row_ids: Vec<u16> = block_recs[..row_count]
                .iter()
                .map(|(_, _, b)| u16::from_le_bytes([b[0], b[1]]))
                .collect();
            // Verify strictly ascending and anchored to `rwMic` 32-row bucket `blk_idx`.
            let anchor = index_rw_mic.unwrap_or(row_ids[0]);
            for &r in &row_ids {
                assert_eq!(
                    usize::from(r - anchor) / 32,
                    blk_idx,
                    "row {r} (anchor={anchor}) landed in wrong 32-row block {blk_idx}: {row_ids:?}"
                );
            }
            for w in row_ids.windows(2) {
                assert!(w[0] < w[1], "rows not strictly ascending: {row_ids:?}");
            }
            // Compute expected rgwOff from actual byte positions in block.
            let mut row_cell_lens: HashMap<u16, usize> = row_ids.iter().map(|&r| (r, 0)).collect();
            let mut cur_row: Option<u16> = None;
            for &&(_, id, ref b) in &block_recs[row_count..] {
                assert_ne!(id, ROW, "ROW interleaved after cells");
                if matches!(
                    id,
                    BLANK | MULBLANK | RK | MULRK | NUMBER | LABELSST | LABEL | RSTRING | BOOLERR
                        | FORMULA
                ) {
                    cur_row = Some(u16::from_le_bytes([b[0], b[1]]));
                }
                let r = cur_row.expect("cell aux without owner");
                *row_cell_lens.get_mut(&r).expect("cell row in block") += 4 + b.len();
            }
            let actual_rgw: Vec<u16> = dbc_body[4..]
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect();
            let mut expected_rgw = vec![(20 * (row_count - 1)) as u16];
            for j in 0..row_count - 1 {
                expected_rgw.push(row_cell_lens[&row_ids[j]] as u16);
            }
            assert_eq!(actual_rgw, expected_rgw, "DBCELL rgwOff mismatch");
        }
    }

    fn cell_table_slice(sheet: &[u8]) -> Range<usize> {
        let recs = parse_top_records(sheet);
        let first = recs
            .iter()
            .find(|(_, id, _)| *id == ROW)
            .map(|(o, _, _)| *o)
            .unwrap();
        let last = recs
            .iter()
            .rev()
            .find(|(_, id, _)| *id == DBCELL)
            .map(|(o, _, b)| *o + 4 + b.len())
            .unwrap();
        first..last
    }

    #[test]
    fn noop_rebuild_is_byte_for_byte_identical_across_all_real_fixtures() {
        for fixture in [
            FIXTURE_INVOICE,
            FIXTURE_RECON,
            FIXTURE_FEATURES,
            FIXTURE_REAL_EXCEL,
        ] {
            let stream = read_workbook_stream(fixture);
            let (sheets, _) = extract_worksheets(&stream);
            assert!(!sheets.is_empty(), "{fixture}");
            for (name, _, orig_sheet) in sheets {
                let edits = HashMap::new();
                let mut next_sst = 10_000u32;
                let rebuilt = rewrite_worksheet_inner(
                    &orig_sheet,
                    &edits,
                    None,
                    &mut |_| {
                        let id = next_sst;
                        next_sst += 1;
                        Ok(id)
                    },
                    true,
                )
                .unwrap_or_else(|e| panic!("{fixture}::{name}: {e:#}"));

                assert_valid_biff8_worksheet(&rebuilt.bytes);
                assert_eq!(rebuilt.sst_ref_delta, 0);

                // Cell table (every ROW, cell record, FORMULA+SHRFMLA/STRING, DBCELL) must be
                // 100% byte-for-byte identical to the original WPS/Excel binary!
                let orig_ct = cell_table_slice(&orig_sheet);
                let new_ct = cell_table_slice(&rebuilt.bytes);
                assert_eq!(
                    &rebuilt.bytes[new_ct.clone()],
                    &orig_sheet[orig_ct.clone()],
                    "{fixture}::{name} cell table bytes diverged"
                );
                // Epilogue (everything after last DBCELL, including nested Charts, PivotTables,
                // Drawings, AutoFilter, CF, DV, Tables, Protect, EOF) must be 100% byte-for-byte identical!
                assert_eq!(
                    &rebuilt.bytes[new_ct.end..],
                    &orig_sheet[orig_ct.end..],
                    "{fixture}::{name} epilogue diverged"
                );
                // INDEX header [0..16] (rwMic, rwMac, ibnm/DefColWidth) and length must match!
                let orig_recs = parse_top_records(&orig_sheet);
                let new_recs = parse_top_records(&rebuilt.bytes);
                let orig_idx = orig_recs.iter().find(|(_, id, _)| *id == INDEX).unwrap();
                let new_idx = new_recs.iter().find(|(_, id, _)| *id == INDEX).unwrap();
                assert_eq!(new_idx.2.len(), orig_idx.2.len(), "{fixture}::{name} INDEX len");
                assert_eq!(
                    &new_idx.2[0..16],
                    &orig_idx.2[0..16],
                    "{fixture}::{name} INDEX header"
                );
            }
        }
    }

    #[test]
    fn overwrite_styled_blank_preserves_ixfe_and_updates_sst_delta() {
        let stream = read_workbook_stream(FIXTURE_INVOICE);
        let (sheets, _) = extract_worksheets(&stream);
        let (_, _, sheet) = &sheets[0]; // 发票明细

        let mut edits = HashMap::new();
        // I10 (row 9, col 8) is BLANK with ixfe=0x5c
        edits.insert((9, 8), Value::Text("新增备注".into()));
        // E12 (row 11, col 4) is BLANK with ixfe=0x5a
        edits.insert((11, 4), Value::Number(250.0));

        let mut interned = Vec::new();
        let rebuilt = rewrite_worksheet(sheet, &edits, None, &mut |s| {
            let id = 500 + interned.len() as u32;
            interned.push(s.to_owned());
            Ok(id)
        })
        .unwrap();

        assert_valid_biff8_worksheet(&rebuilt.bytes);
        assert_eq!(rebuilt.sst_ref_delta, 1);
        assert_eq!(interned, vec!["新增备注"]);

        let recs = parse_top_records(&rebuilt.bytes);
        let i10 = recs
            .iter()
            .find(|(_, id, b)| {
                *id == LABELSST
                    && u16::from_le_bytes([b[0], b[1]]) == 9
                    && u16::from_le_bytes([b[2], b[3]]) == 8
            })
            .expect("I10 LABELSST");
        assert_eq!(u16::from_le_bytes([i10.2[4], i10.2[5]]), 0x005c);
        assert_eq!(u32::from_le_bytes(i10.2[6..10].try_into().unwrap()), 500);

        let e12 = recs
            .iter()
            .find(|(_, id, b)| {
                *id == RK
                    && u16::from_le_bytes([b[0], b[1]]) == 11
                    && u16::from_le_bytes([b[2], b[3]]) == 4
            })
            .expect("E12 RK");
        assert_eq!(u16::from_le_bytes([e12.2[4], e12.2[5]]), 0x005a);
    }

    #[test]
    fn split_mulblank_preserves_every_columns_ixfe() {
        let stream = read_workbook_stream(FIXTURE_INVOICE);
        let (sheets, _) = extract_worksheets(&stream);
        let (_, _, sheet) = &sheets[0]; // 发票明细

        let mut edits = HashMap::new();
        // Row 42 has MULBLANK cols 1..=2 (ixfe=0x5e); fill col 1 -> leaves BLANK(col=2, ixfe=0x5e)
        edits.insert((42, 1), Value::Text("小计注".into()));
        // Row 44 has MULBLANK cols 0..=8 (ixfe=0x63); fill col 1 and col 5 ->
        // BLANK(0) + NUMBER(1) + MULBLANK(2..=4) + BOOLERR(5) + MULBLANK(6..=8)
        edits.insert((44, 1), Value::Number(1234.56789));
        edits.insert((44, 5), Value::Bool(true));

        let mut next_sst = 700u32;
        let rebuilt = rewrite_worksheet(sheet, &edits, None, &mut |_| {
            let id = next_sst;
            next_sst += 1;
            Ok(id)
        })
        .unwrap();

        assert_valid_biff8_worksheet(&rebuilt.bytes);
        assert_eq!(rebuilt.sst_ref_delta, 1);

        let recs = parse_top_records(&rebuilt.bytes);
        // Check row 42 col 1 (LABELSST, ixfe=0x5e) and col 2 (BLANK, ixfe=0x5e)
        let r42_c1 = recs
            .iter()
            .find(|(_, id, b)| {
                *id == LABELSST
                    && u16::from_le_bytes([b[0], b[1]]) == 42
                    && u16::from_le_bytes([b[2], b[3]]) == 1
            })
            .expect("row 42 col 1");
        assert_eq!(u16::from_le_bytes([r42_c1.2[4], r42_c1.2[5]]), 0x005e);
        let r42_c2 = recs
            .iter()
            .find(|(_, id, b)| {
                *id == BLANK
                    && u16::from_le_bytes([b[0], b[1]]) == 42
                    && u16::from_le_bytes([b[2], b[3]]) == 2
            })
            .expect("row 42 col 2 BLANK");
        assert_eq!(u16::from_le_bytes([r42_c2.2[4], r42_c2.2[5]]), 0x005e);

        // Check row 44 exact split sequence: BLANK(0), NUMBER(1), MULBLANK(2..=4), BOOLERR(5), MULBLANK(6..=8)
        let r44_cells: Vec<(u16, u16, u16, u16)> = recs
            .iter()
            .filter(|(_, id, b)| {
                matches!(*id, BLANK | MULBLANK | NUMBER | BOOLERR)
                    && u16::from_le_bytes([b[0], b[1]]) == 44
            })
            .map(|(_, id, b)| {
                let c1 = u16::from_le_bytes([b[2], b[3]]);
                let ixfe = u16::from_le_bytes([b[4], b[5]]);
                let c2 = if *id == MULBLANK {
                    u16::from_le_bytes([b[b.len() - 2], b[b.len() - 1]])
                } else {
                    c1
                };
                (*id, c1, c2, ixfe)
            })
            .collect();
        assert_eq!(
            r44_cells,
            vec![
                (BLANK, 0, 0, 0x0063),
                (NUMBER, 1, 1, 0x0063),
                (MULBLANK, 2, 4, 0x0063),
                (BOOLERR, 5, 5, 0x0063),
                (MULBLANK, 6, 8, 0x0063),
            ]
        );
    }

    #[test]
    fn split_mulrk_on_number_widening_keeps_shrfmla_verbatim() {
        let stream = read_workbook_stream(FIXTURE_INVOICE);
        let (sheets, _) = extract_worksheets(&stream);
        let (_, _, sheet) = &sheets[0]; // 发票明细

        let orig_recs = parse_top_records(sheet);
        let orig_shrfmlas: Vec<Vec<u8>> = orig_recs
            .iter()
            .filter(|(_, id, _)| *id == SHRFMLA)
            .map(|(_, _, b)| b.clone())
            .collect();
        assert!(!orig_shrfmlas.is_empty());

        // Row 4 has MULRK cols 3..=4 (D5 ixfe=0x58, E5 ixfe=0x5a).
        // Widen E5 (row 4, col 4) to high-precision f64 that cannot fit RK.
        let mut edits = HashMap::new();
        edits.insert((4, 4), Value::Number(123.456789));

        let rebuilt = rewrite_worksheet(sheet, &edits, None, &mut |_| Ok(0)).unwrap();
        assert_valid_biff8_worksheet(&rebuilt.bytes);
        assert_eq!(rebuilt.sst_ref_delta, 0);

        let recs = parse_top_records(&rebuilt.bytes);
        // D5 (4,3) becomes standalone RK with ixfe=0x58; E5 (4,4) becomes NUMBER with ixfe=0x5a.
        let d5 = recs
            .iter()
            .find(|(_, id, b)| {
                *id == RK
                    && u16::from_le_bytes([b[0], b[1]]) == 4
                    && u16::from_le_bytes([b[2], b[3]]) == 3
            })
            .expect("D5 split to RK");
        assert_eq!(u16::from_le_bytes([d5.2[4], d5.2[5]]), 0x0058);

        let e5 = recs
            .iter()
            .find(|(_, id, b)| {
                *id == NUMBER
                    && u16::from_le_bytes([b[0], b[1]]) == 4
                    && u16::from_le_bytes([b[2], b[3]]) == 4
            })
            .expect("E5 widened to NUMBER");
        assert_eq!(u16::from_le_bytes([e5.2[4], e5.2[5]]), 0x005a);
        let val = f64::from_le_bytes(e5.2[6..14].try_into().unwrap());
        assert_eq!(val.to_bits(), 123.456789f64.to_bits());

        // All SHRFMLA records remain 100% byte-for-byte intact.
        let new_shrfmlas: Vec<Vec<u8>> = recs
            .iter()
            .filter(|(_, id, _)| *id == SHRFMLA)
            .map(|(_, _, b)| b.clone())
            .collect();
        assert_eq!(new_shrfmlas, orig_shrfmlas);
    }

    #[test]
    fn clear_cell_keeps_styled_blank_and_drops_default_cell() {
        let stream = read_workbook_stream(FIXTURE_INVOICE);
        let (sheets, _) = extract_worksheets(&stream);
        let (_, _, sheet) = &sheets[0]; // 发票明细

        let mut edits = HashMap::new();
        // I5 (4, 8): LABELSST with ixfe=0x5c (non-default) -> must become BLANK(4, 8, 0x5c)
        edits.insert((4, 8), Value::Empty);
        // J5 (4, 9): LABELSST with ixfe=0x0f (default) -> must be removed, shrinking ROW 4 colMac to 9
        edits.insert((4, 9), Value::Empty);

        let rebuilt = rewrite_worksheet(sheet, &edits, None, &mut |_| Ok(0)).unwrap();
        assert_valid_biff8_worksheet(&rebuilt.bytes);
        assert_eq!(rebuilt.sst_ref_delta, -2);

        let recs = parse_top_records(&rebuilt.bytes);
        let i5 = recs
            .iter()
            .find(|(_, id, b)| {
                *id == BLANK
                    && u16::from_le_bytes([b[0], b[1]]) == 4
                    && u16::from_le_bytes([b[2], b[3]]) == 8
            })
            .expect("I5 preserved as styled BLANK");
        assert_eq!(u16::from_le_bytes([i5.2[4], i5.2[5]]), 0x005c);

        let j5_exists = recs.iter().any(|(_, id, b)| {
            matches!(*id, BLANK | LABELSST | RK | NUMBER | BOOLERR)
                && u16::from_le_bytes([b[0], b[1]]) == 4
                && u16::from_le_bytes([b[2], b[3]]) == 9
        });
        assert!(!j5_exists, "J5 default-styled cell should be dropped");

        let row4 = recs
            .iter()
            .find(|(_, id, b)| *id == ROW && u16::from_le_bytes([b[0], b[1]]) == 4)
            .unwrap();
        assert_eq!(u16::from_le_bytes([row4.2[2], row4.2[3]]), 0);
        assert_eq!(u16::from_le_bytes([row4.2[4], row4.2[5]]), 9);
    }

    #[test]
    fn insert_new_rows_in_existing_and_brand_new_32row_blocks() {
        let stream = read_workbook_stream(FIXTURE_INVOICE);
        let (sheets, _) = extract_worksheets(&stream);
        let (_, _, sheet) = &sheets[0]; // 发票明细: 2 blocks (0..31, 32..44), WPS ibnm=1829

        let mut edits = HashMap::new();
        // Row 45 -> appends to existing block 1 (rows 32..63)
        edits.insert((45, 0), Value::Text("补录行".into()));
        edits.insert((45, 8), Value::Number(99.5));
        // Row 70 -> brand-new block 2 (rows 64..95)!
        edits.insert((70, 2), Value::Error(ErrKind::Na));

        let mut next_sst = 900u32;
        let rebuilt = rewrite_worksheet(sheet, &edits, None, &mut |_| {
            let id = next_sst;
            next_sst += 1;
            Ok(id)
        })
        .unwrap();

        assert_valid_biff8_worksheet(&rebuilt.bytes);
        assert_eq!(rebuilt.dbcell_count, 3);
        assert_eq!(rebuilt.sst_ref_delta, 1);

        let recs = parse_top_records(&rebuilt.bytes);
        let idx = recs.iter().find(|(_, id, _)| *id == INDEX).unwrap();
        assert_eq!(idx.2.len(), 16 + 4 * 3);
        assert_eq!(u32::from_le_bytes(idx.2[4..8].try_into().unwrap()), 0);
        assert_eq!(u32::from_le_bytes(idx.2[8..12].try_into().unwrap()), 71);
        // WPS ibnm=1829 preserved verbatim!
        assert_eq!(u32::from_le_bytes(idx.2[12..16].try_into().unwrap()), 1829);

        let dim = recs.iter().find(|(_, id, _)| *id == DIMENSIONS).unwrap();
        assert_eq!(u32::from_le_bytes(dim.2[0..4].try_into().unwrap()), 0);
        assert_eq!(u32::from_le_bytes(dim.2[4..8].try_into().unwrap()), 71);
        assert_eq!(u16::from_le_bytes([dim.2[8], dim.2[9]]), 0);
        assert_eq!(u16::from_le_bytes([dim.2[10], dim.2[11]]), 10);

        let row45 = recs
            .iter()
            .find(|(_, id, b)| *id == ROW && u16::from_le_bytes([b[0], b[1]]) == 45)
            .expect("new ROW 45");
        assert_eq!(u16::from_le_bytes([row45.2[2], row45.2[3]]), 0);
        assert_eq!(u16::from_le_bytes([row45.2[4], row45.2[5]]), 9);
        assert_eq!(u16::from_le_bytes([row45.2[6], row45.2[7]]), 270);
        assert_eq!(u16::from_le_bytes([row45.2[12], row45.2[13]]), 0x0100);
        assert_eq!(u16::from_le_bytes([row45.2[14], row45.2[15]]), 0x000F);

        let row70 = recs
            .iter()
            .find(|(_, id, b)| *id == ROW && u16::from_le_bytes([b[0], b[1]]) == 70)
            .expect("new ROW 70");
        assert_eq!(u16::from_le_bytes([row70.2[2], row70.2[3]]), 2);
        assert_eq!(u16::from_le_bytes([row70.2[4], row70.2[5]]), 3);

        // Verify Excel sheet (real_excel.xls) also grows INDEX preserving DefColWidth slot [12..16]
        let excel_stream = read_workbook_stream(FIXTURE_REAL_EXCEL);
        let (excel_sheets, _) = extract_worksheets(&excel_stream);
        let orig_excel_recs = parse_top_records(&excel_sheets[0].2);
        let orig_ibnm = u32::from_le_bytes(
            orig_excel_recs
                .iter()
                .find(|(_, id, _)| *id == INDEX)
                .unwrap()
                .2[12..16]
                .try_into()
                .unwrap(),
        );
        let mut ex_edits = HashMap::new();
        ex_edits.insert((50, 1), Value::Number(42.0));
        let ex_rebuilt = rewrite_worksheet(&excel_sheets[0].2, &ex_edits, None, &mut |_| Ok(0))
            .unwrap();
        assert_valid_biff8_worksheet(&ex_rebuilt.bytes);
        assert_eq!(ex_rebuilt.dbcell_count, 2);
        let new_ex_idx = parse_top_records(&ex_rebuilt.bytes)
            .into_iter()
            .find(|(_, id, _)| *id == INDEX)
            .unwrap();
        assert_eq!(new_ex_idx.2.len(), 24);
        assert_eq!(
            u32::from_le_bytes(new_ex_idx.2[12..16].try_into().unwrap()),
            orig_ibnm
        );
    }

    #[test]
    fn formula_cells_cannot_be_edited_or_cleared() {
        let stream = read_workbook_stream(FIXTURE_INVOICE);
        let (sheets, _) = extract_worksheets(&stream);
        let (_, _, sheet) = &sheets[0];

        // F5 (row 4, col 5) is FORMULA + SHRFMLA
        for val in [Value::Number(1.0), Value::Text("x".into()), Value::Empty] {
            let mut edits = HashMap::new();
            edits.insert((4, 5), val);
            let err = rewrite_worksheet(sheet, &edits, None, &mut |_| Ok(0)).unwrap_err();
            assert!(format!("{err:#}").contains("公式"), "{err:#}");
        }
        // I43 (row 42, col 8) is FORMULA + STRING
        let mut edits = HashMap::new();
        edits.insert((42, 8), Value::Text("override".into()));
        let err = rewrite_worksheet(sheet, &edits, None, &mut |_| Ok(0)).unwrap_err();
        assert!(format!("{err:#}").contains("公式"), "{err:#}");
    }

    #[test]
    fn protected_sheet_enforces_xf_locked_per_cell() {
        let stream = read_workbook_stream(FIXTURE_RECON);
        let (sheets, xf_locked) = extract_worksheets(&stream);
        let (_, _, attendance) = sheets
            .iter()
            .find(|(name, _, _)| name == "考勤表")
            .expect("考勤表");

        // 1. Locked cell (3, 0) must be rejected.
        let mut locked_edit = HashMap::new();
        locked_edit.insert((3, 0), Value::Text("非法修改".into()));
        let err = rewrite_worksheet(attendance, &locked_edit, Some(&xf_locked), &mut |_| Ok(100))
            .unwrap_err();
        assert!(format!("{err:#}").contains("受保护"), "{err:#}");

        // 2. Without xf_locked table, even unlocked cells must be rejected.
        let mut unlocked_edit = HashMap::new();
        unlocked_edit.insert((3, 3), Value::Text("请假".into()));
        let err = rewrite_worksheet(attendance, &unlocked_edit, None, &mut |_| Ok(100))
            .unwrap_err();
        assert!(format!("{err:#}").contains("受保护"), "{err:#}");

        // 3. With xf_locked, unlocked LABELSST (3, 3) and unlocked BLANK (4, 9) both succeed!
        unlocked_edit.insert((4, 9), Value::Text("备注".into()));
        let mut next_sst = 300u32;
        let rebuilt =
            rewrite_worksheet(attendance, &unlocked_edit, Some(&xf_locked), &mut |_| {
                let id = next_sst;
                next_sst += 1;
                Ok(id)
            })
            .unwrap();
        assert_valid_biff8_worksheet(&rebuilt.bytes);
        assert_eq!(rebuilt.sst_ref_delta, 1); // (3,3) was LABELSST (0), (4,9) was BLANK (+1)
        let j5 = parse_top_records(&rebuilt.bytes)
            .into_iter()
            .find(|(_, id, b)| {
                *id == LABELSST
                    && u16::from_le_bytes([b[0], b[1]]) == 4
                    && u16::from_le_bytes([b[2], b[3]]) == 9
            })
            .expect("unlocked J5");
        assert_eq!(u16::from_le_bytes([j5.2[4], j5.2[5]]), 71);
    }

    #[test]
    fn empty_sheet_inserts_first_row_block_after_dimensions() {
        // Construct a minimal empty BIFF8 worksheet with BOF, INDEX, DEFAULTROWHEIGHT, DIMENSIONS, EOF.
        let mut sheet = Vec::new();
        let mut bof = [0u8; 16];
        bof[0..2].copy_from_slice(&0x0600u16.to_le_bytes());
        bof[2..4].copy_from_slice(&0x0010u16.to_le_bytes());
        push_rec(&mut sheet, BOF, &bof).unwrap();
        let mut idx = [0u8; 16];
        idx[12..16].copy_from_slice(&1829u32.to_le_bytes());
        push_rec(&mut sheet, INDEX, &idx).unwrap();
        push_rec(&mut sheet, DEFAULTROWHEIGHT, &[0, 0, 0x1D, 0x01]).unwrap();
        push_rec(&mut sheet, DIMENSIONS, &[0u8; 14]).unwrap();
        push_rec(&mut sheet, EOF, &[]).unwrap();

        let mut edits = HashMap::new();
        edits.insert((3, 2), Value::Number(-0.0));
        edits.insert((3, 4), Value::Text("hello".into()));

        let rebuilt = rewrite_worksheet(&sheet, &edits, None, &mut |_| Ok(0)).unwrap();
        assert_valid_biff8_worksheet(&rebuilt.bytes);
        assert_eq!(rebuilt.dbcell_count, 1);
        assert_eq!(rebuilt.sst_ref_delta, 1);

        let recs = parse_top_records(&rebuilt.bytes);
        let idx_rec = recs.iter().find(|(_, id, _)| *id == INDEX).unwrap();
        assert_eq!(idx_rec.2.len(), 20);
        assert_eq!(u32::from_le_bytes(idx_rec.2[4..8].try_into().unwrap()), 3);
        assert_eq!(u32::from_le_bytes(idx_rec.2[8..12].try_into().unwrap()), 4);
        assert_eq!(u32::from_le_bytes(idx_rec.2[12..16].try_into().unwrap()), 1829);

        let dim = recs.iter().find(|(_, id, _)| *id == DIMENSIONS).unwrap();
        assert_eq!(u32::from_le_bytes(dim.2[0..4].try_into().unwrap()), 3);
        assert_eq!(u32::from_le_bytes(dim.2[4..8].try_into().unwrap()), 4);
        assert_eq!(u16::from_le_bytes([dim.2[8], dim.2[9]]), 2);
        assert_eq!(u16::from_le_bytes([dim.2[10], dim.2[11]]), 5);

        // Verify -0.0 encoded losslessly as IEEE float RK 0x8000_0000
        let rk = recs.iter().find(|(_, id, _)| *id == RK).unwrap();
        let bits = u32::from_le_bytes(rk.2[6..10].try_into().unwrap());
        assert_eq!(bits, 0x8000_0000);
    }

    #[test]
    fn rk_encoding_roundtrips_all_edge_cases() {
        for v in [0.0, -0.0, 1.0, -1.0, 42.5, 100.0, 12.34, -9999.99, 536_870_911.0, -536_870_912.0] {
            let rk = encode_rk(v).unwrap_or_else(|| panic!("{v} should fit RK"));
            let cents = rk & 1 != 0;
            let is_int = rk & 2 != 0;
            let mut decoded = if is_int {
                (rk as i32 >> 2) as f64
            } else {
                f64::from_bits(((rk as u64) & 0xFFFF_FFFC) << 32)
            };
            if cents {
                decoded /= 100.0;
            }
            assert_eq!(decoded.to_bits(), v.to_bits(), "RK mismatch for {v}");
        }
        for v in [123.456789, 1.0 / 3.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(encode_rk(v).is_none(), "{v} must not fit RK");
        }
    }

    fn build_synthetic_sheet(
        colinfos: &[(u16, u16, u16)],
        rows_and_cells: &[(u16, [u8; 16], Vec<u8>)],
    ) -> Vec<u8> {
        let mut sheet = Vec::new();
        let mut bof = [0u8; 16];
        bof[0..2].copy_from_slice(&0x0600u16.to_le_bytes());
        bof[2..4].copy_from_slice(&0x0010u16.to_le_bytes());
        push_rec(&mut sheet, BOF, &bof).unwrap();
        // Placeholder INDEX (updated cleanly after cell table)
        let mut idx = [0u8; 16];
        idx[12..16].copy_from_slice(&1829u32.to_le_bytes());
        push_rec(&mut sheet, INDEX, &idx).unwrap();
        push_rec(&mut sheet, DEFAULTROWHEIGHT, &[0, 0, 0x0E, 0x01]).unwrap();
        for &(c1, c2, xf) in colinfos {
            let mut ci = [0u8; 12];
            ci[0..2].copy_from_slice(&c1.to_le_bytes());
            ci[2..4].copy_from_slice(&c2.to_le_bytes());
            ci[4..6].copy_from_slice(&2560u16.to_le_bytes());
            ci[6..8].copy_from_slice(&xf.to_le_bytes());
            push_rec(&mut sheet, COLINFO, &ci).unwrap();
        }
        push_rec(&mut sheet, DIMENSIONS, &[0u8; 14]).unwrap();
        // Group into 32-row blocks with valid DBCELL
        let mut i = 0;
        while i < rows_and_cells.len() {
            let bucket = rows_and_cells[i].0 / 32;
            let mut j = i + 1;
            while j < rows_and_cells.len() && rows_and_cells[j].0 / 32 == bucket {
                j += 1;
            }
            let block = &rows_and_cells[i..j];
            let block_start = sheet.len();
            for (_, body, _) in block {
                push_rec(&mut sheet, ROW, body).unwrap();
            }
            let mut lens = Vec::new();
            for (_, _, cells) in block {
                sheet.extend_from_slice(cells);
                lens.push(cells.len());
            }
            let db_rtrw = (sheet.len() - block_start) as u32;
            let mut db = Vec::new();
            db.extend_from_slice(&db_rtrw.to_le_bytes());
            db.extend_from_slice(&((20 * (block.len() - 1)) as u16).to_le_bytes());
            for &l in &lens[..block.len() - 1] {
                db.extend_from_slice(&(l as u16).to_le_bytes());
            }
            push_rec(&mut sheet, DBCELL, &db).unwrap();
            i = j;
        }
        push_rec(&mut sheet, EOF, &[]).unwrap();
        // Normalize INDEX/DIMENSIONS via forced no-op rebuild
        rewrite_worksheet_inner(&sheet, &HashMap::new(), None, &mut |_| Ok(0), true)
            .unwrap()
            .bytes
    }

    #[test]
    fn split_mulrk_middle_multi_edit_and_clear_and_inplace_rk() {
        let mut row0_cells = Vec::new();
        let entries = [
            (20u16, encode_rk(10.0).unwrap()),
            (21u16, encode_rk(20.0).unwrap()),
            (22u16, encode_rk(30.0).unwrap()),
            (23u16, encode_rk(40.0).unwrap()),
            (24u16, encode_rk(50.0).unwrap()),
        ];
        emit_mulrk(&mut row0_cells, 0, 0, &entries);
        let mut r0 = default_row_body(0, 270);
        r0[4..6].copy_from_slice(&5u16.to_le_bytes());
        let sheet = build_synthetic_sheet(&[], &[(0, r0, row0_cells)]);

        let mut edits = HashMap::new();
        edits.insert((0, 0), Value::Number(55.0)); // stays in MULRK!
        edits.insert((0, 2), Value::Number(3.14159265)); // widens to NUMBER
        edits.insert((0, 3), Value::Empty); // styled ixfe=23 -> BLANK

        let rebuilt = rewrite_worksheet(&sheet, &edits, None, &mut |_| Ok(0)).unwrap();
        assert_valid_biff8_worksheet(&rebuilt.bytes);
        assert_eq!(rebuilt.sst_ref_delta, 0);

        let recs = parse_top_records(&rebuilt.bytes);
        let seq: Vec<(u16, u16, u16)> = recs
            .iter()
            .filter(|(_, id, _)| matches!(*id, MULRK | RK | NUMBER | BLANK))
            .map(|(_, id, b)| {
                let c1 = u16::from_le_bytes([b[2], b[3]]);
                let c2 = if *id == MULRK {
                    u16::from_le_bytes([b[b.len() - 2], b[b.len() - 1]])
                } else {
                    c1
                };
                (*id, c1, c2)
            })
            .collect();
        assert_eq!(
            seq,
            vec![
                (MULRK, 0, 1),
                (NUMBER, 2, 2),
                (BLANK, 3, 3),
                (RK, 4, 4),
            ]
        );
        // Check col 0 inside MULRK(0..=1) got updated to 55.0 with ixfe=20
        let mulrk = recs.iter().find(|(_, id, _)| *id == MULRK).unwrap();
        assert_eq!(u16::from_le_bytes([mulrk.2[4], mulrk.2[5]]), 20);
        assert_eq!(
            u32::from_le_bytes(mulrk.2[6..10].try_into().unwrap()),
            encode_rk(55.0).unwrap()
        );
        // Check NUMBER(2) kept ixfe=22, BLANK(3) kept ixfe=23, RK(4) kept ixfe=24
        let num = recs.iter().find(|(_, id, _)| *id == NUMBER).unwrap();
        assert_eq!(u16::from_le_bytes([num.2[4], num.2[5]]), 22);
        let blk = recs.iter().find(|(_, id, _)| *id == BLANK).unwrap();
        assert_eq!(u16::from_le_bytes([blk.2[4], blk.2[5]]), 23);
        let rk = recs.iter().find(|(_, id, _)| *id == RK).unwrap();
        assert_eq!(u16::from_le_bytes([rk.2[4], rk.2[5]]), 24);
    }

    #[test]
    fn type_switching_matrix_preserves_ixfe_sst_delta_and_rejects_invalid() {
        let mut cells = Vec::new();
        emit_rk(&mut cells, 0, 0, 30, encode_rk(1.0).unwrap());
        emit_number(&mut cells, 0, 1, 31, 1.0 / 3.0);
        emit_labelsst(&mut cells, 0, 2, 32, 7);
        emit_boolerr(&mut cells, 0, 3, 33, 1, 0);
        // Inline LABEL (0x0204) at col 4 with ixfe=34
        let mut lbl = Vec::new();
        lbl.extend_from_slice(&0u16.to_le_bytes());
        lbl.extend_from_slice(&4u16.to_le_bytes());
        lbl.extend_from_slice(&34u16.to_le_bytes());
        lbl.extend_from_slice(&2u16.to_le_bytes());
        lbl.push(0); // 8-bit
        lbl.extend_from_slice(b"hi");
        push_rec(&mut cells, LABEL, &lbl).unwrap();

        let mut r0 = default_row_body(0, 270);
        r0[4..6].copy_from_slice(&5u16.to_le_bytes());
        let sheet = build_synthetic_sheet(&[], &[(0, r0, cells)]);

        let mut edits = HashMap::new();
        edits.insert((0, 0), Value::Text("from-rk".into())); // RK -> LABELSST (+1)
        edits.insert((0, 1), Value::Bool(false)); // NUMBER -> BOOLERR (0)
        edits.insert((0, 2), Value::Error(ErrKind::Div0)); // LABELSST -> BOOLERR(err) (-1)
        edits.insert((0, 3), Value::Number(123.456789)); // BOOLERR -> NUMBER (0)
        edits.insert((0, 4), Value::Text("from-label".into())); // LABEL -> LABELSST (+1)

        let mut next_sst = 100u32;
        let rebuilt = rewrite_worksheet(&sheet, &edits, None, &mut |_| {
            let id = next_sst;
            next_sst += 1;
            Ok(id)
        })
        .unwrap();
        assert_valid_biff8_worksheet(&rebuilt.bytes);
        assert_eq!(rebuilt.sst_ref_delta, 1); // +1 - 1 + 1 = +1

        let recs = parse_top_records(&rebuilt.bytes);
        let by_col: HashMap<u16, (u16, u16)> = recs
            .iter()
            .filter(|(_, id, _)| matches!(*id, LABELSST | BOOLERR | NUMBER | RK))
            .map(|(_, id, b)| {
                let col = u16::from_le_bytes([b[2], b[3]]);
                let ixfe = u16::from_le_bytes([b[4], b[5]]);
                (col, (*id, ixfe))
            })
            .collect();
        assert_eq!(by_col[&0], (LABELSST, 30));
        assert_eq!(by_col[&1], (BOOLERR, 31));
        assert_eq!(by_col[&2], (BOOLERR, 32));
        assert_eq!(by_col[&3], (NUMBER, 33));
        assert_eq!(by_col[&4], (LABELSST, 34));

        // Verify error cell (0,2) has (0x07, 1)
        let err_rec = recs
            .iter()
            .find(|(_, id, b)| *id == BOOLERR && u16::from_le_bytes([b[2], b[3]]) == 2)
            .unwrap();
        assert_eq!((err_rec.2[6], err_rec.2[7]), (0x07, 1));

        // Reject unsupported values and out-of-range coordinates
        for (coord, bad_val) in [
            ((0, 0), Value::Number(f64::NAN)),
            ((0, 0), Value::Number(f64::INFINITY)),
            ((0, 0), Value::Error(ErrKind::Spill)),
            ((0, 0), Value::Text("".into())),
            ((65536, 0), Value::Number(1.0)),
            ((0, 256), Value::Number(1.0)),
        ] {
            let mut bad = HashMap::new();
            bad.insert(coord, bad_val);
            assert!(
                rewrite_worksheet(&sheet, &bad, None, &mut |_| Ok(0)).is_err(),
                "expected error for {coord:?}"
            );
        }
    }

    #[test]
    fn clear_all_cells_in_row_and_axis_xf_inheritance() {
        // Row 0: custom row style ixfe=33 (fGhostDirty=0x0080), hidden (0x0020), height=400.
        // Row 1: default row style, col 2 has COLINFO ixfe=42; cell (1,2) has explicit ixfe=15 overriding col 42;
        //        cell (1,0) has default ixfe=15 on default col -> clearing drops it.
        let mut r0 = default_row_body(0, 400);
        r0[12..14].copy_from_slice(&(0x0100u16 | 0x0080 | 0x0020).to_le_bytes());
        r0[14..16].copy_from_slice(&33u16.to_le_bytes());
        let mut r1 = default_row_body(1, 270);
        r1[4..6].copy_from_slice(&3u16.to_le_bytes());
        let mut r1_cells = Vec::new();
        emit_rk(&mut r1_cells, 1, 0, 15, encode_rk(5.0).unwrap());
        emit_rk(&mut r1_cells, 1, 2, 15, encode_rk(6.0).unwrap());
        let sheet = build_synthetic_sheet(&[(2, 2, 42)], &[(0, r0, vec![]), (1, r1, r1_cells)]);

        let mut edits = HashMap::new();
        // Insert into row 0 col 2 -> row XF (33) takes precedence over col XF (42)!
        edits.insert((0, 2), Value::Number(7.0));
        // Insert into row 1 col 3 -> no row/col XF -> default XF 15
        // Insert into row 2 col 2 -> brand-new row, inherits col XF 42!
        edits.insert((2, 2), Value::Number(8.0));
        // Clear (1, 0) (default 15 on default col -> dropped)
        edits.insert((1, 0), Value::Empty);
        // Clear (1, 2) (explicit 15 overriding col 42 -> kept as BLANK with ixfe=15!)
        edits.insert((1, 2), Value::Empty);

        let rebuilt = rewrite_worksheet(&sheet, &edits, None, &mut |_| Ok(0)).unwrap();
        assert_valid_biff8_worksheet(&rebuilt.bytes);

        let recs = parse_top_records(&rebuilt.bytes);
        // Check (0,2) inherited row XF 33, and row 0 kept height=400 & hidden/ghostDirty flags
        let c02 = recs
            .iter()
            .find(|(_, id, b)| {
                *id == RK
                    && u16::from_le_bytes([b[0], b[1]]) == 0
                    && u16::from_le_bytes([b[2], b[3]]) == 2
            })
            .unwrap();
        assert_eq!(u16::from_le_bytes([c02.2[4], c02.2[5]]), 33);
        let row0 = recs
            .iter()
            .find(|(_, id, b)| *id == ROW && u16::from_le_bytes([b[0], b[1]]) == 0)
            .unwrap();
        assert_eq!(u16::from_le_bytes([row0.2[6], row0.2[7]]), 400);
        assert_eq!(u16::from_le_bytes([row0.2[12], row0.2[13]]), 0x01A0);

        // Check (2,2) inherited COLINFO XF 42
        let c22 = recs
            .iter()
            .find(|(_, id, b)| {
                *id == RK
                    && u16::from_le_bytes([b[0], b[1]]) == 2
                    && u16::from_le_bytes([b[2], b[3]]) == 2
            })
            .unwrap();
        assert_eq!(u16::from_le_bytes([c22.2[4], c22.2[5]]), 42);

        // Check (1,0) was dropped, while (1,2) was preserved as BLANK(ixfe=15)
        assert!(!recs.iter().any(|(_, id, b)| {
            matches!(*id, BLANK | RK)
                && u16::from_le_bytes([b[0], b[1]]) == 1
                && u16::from_le_bytes([b[2], b[3]]) == 0
        }));
        let b12 = recs
            .iter()
            .find(|(_, id, b)| {
                *id == BLANK
                    && u16::from_le_bytes([b[0], b[1]]) == 1
                    && u16::from_le_bytes([b[2], b[3]]) == 2
            })
            .expect("(1,2) BLANK kept to override col XF 42");
        assert_eq!(u16::from_le_bytes([b12.2[4], b12.2[5]]), 15);
    }

    #[test]
    fn insert_before_first_block_and_between_blocks() {
        // Start with only row 70 (block 2), then insert row 5 (block 0) and row 40 (block 1).
        let mut r70 = default_row_body(70, 270);
        r70[4..6].copy_from_slice(&1u16.to_le_bytes());
        let mut c70 = Vec::new();
        emit_rk(&mut c70, 70, 0, 15, encode_rk(70.0).unwrap());
        let sheet = build_synthetic_sheet(&[], &[(70, r70, c70)]);

        let mut edits = HashMap::new();
        edits.insert((5, 3), Value::Number(5.0));
        edits.insert((40, 1), Value::Text("middle".into()));

        let rebuilt = rewrite_worksheet(&sheet, &edits, None, &mut |_| Ok(12)).unwrap();
        assert_valid_biff8_worksheet(&rebuilt.bytes);
        assert_eq!(rebuilt.dbcell_count, 3);
        assert_eq!(rebuilt.sst_ref_delta, 1);

        let recs = parse_top_records(&rebuilt.bytes);
        let idx = recs.iter().find(|(_, id, _)| *id == INDEX).unwrap();
        assert_eq!(idx.2.len(), 16 + 4 * 3);
        assert_eq!(u32::from_le_bytes(idx.2[4..8].try_into().unwrap()), 5);
        assert_eq!(u32::from_le_bytes(idx.2[8..12].try_into().unwrap()), 71);

        let dim = recs.iter().find(|(_, id, _)| *id == DIMENSIONS).unwrap();
        assert_eq!(u32::from_le_bytes(dim.2[0..4].try_into().unwrap()), 5);
        assert_eq!(u32::from_le_bytes(dim.2[4..8].try_into().unwrap()), 71);
        assert_eq!(u16::from_le_bytes([dim.2[8], dim.2[9]]), 0);
        assert_eq!(u16::from_le_bytes([dim.2[10], dim.2[11]]), 4);
    }

    #[test]
    fn sparse_a100_on_wps_invoice_ledger_aux_sheet_emits_dense_index_and_empty_dbcells() {
        use crate::biff8_reloc::{RelocOptions, SheetRewrite, SstAppender, WorkbookLayout};
        let stream = read_workbook_stream(FIXTURE_INVOICE);
        let layout = WorkbookLayout::parse(&stream).unwrap();
        layout.ensure_relocatable().unwrap();
        let aux_idx = *layout.sheet_by_name.get("辅助参数").expect("辅助参数 sheet");
        let orig_sheet = &stream[layout.substreams[aux_idx].range.clone()];

        let mut sst = SstAppender::from_stream(&stream, &layout).unwrap();
        let mut edits = HashMap::new();
        edits.insert((99, 0), Value::Text("稀疏A100标记".into()));
        let rebuilt = rewrite_worksheet(orig_sheet, &edits, None, &mut |s| sst.intern(s)).unwrap();
        assert_valid_biff8_worksheet(&rebuilt.bytes);
        // rwMic=0, rwMac=100 -> 4 blocks: [0..31], [32..63 empty], [64..95 empty], [96..99]
        assert_eq!(rebuilt.dbcell_count, 4);

        let recs = parse_top_records(&rebuilt.bytes);
        let idx = recs.iter().find(|(_, id, _)| *id == INDEX).unwrap();
        assert_eq!(u32::from_le_bytes(idx.2[4..8].try_into().unwrap()), 0);
        assert_eq!(u32::from_le_bytes(idx.2[8..12].try_into().unwrap()), 100);
        assert_eq!(idx.2.len(), 16 + 4 * 4);
        let dbcells: Vec<&Vec<u8>> = recs
            .iter()
            .filter(|(_, id, _)| *id == DBCELL)
            .map(|(_, _, b)| b)
            .collect();
        assert_eq!(dbcells.len(), 4);
        assert!(dbcells[0].len() > 4, "block 0 has rows 0..4");
        assert_eq!(dbcells[1].as_slice(), &[0, 0, 0, 0], "block 1 empty 4-byte DBCELL");
        assert_eq!(dbcells[2].as_slice(), &[0, 0, 0, 0], "block 2 empty 4-byte DBCELL");
        assert_eq!(dbcells[3].len(), 6, "block 3 has 1 row (rw=99)");

        sst.adjust_total_refs(rebuilt.sst_ref_delta);
        let mut rewrites = vec![SheetRewrite::Unchanged; layout.substreams.len()];
        rewrites[aux_idx] = SheetRewrite::Replaced(rebuilt.bytes);
        let relocated = layout
            .relocate(&stream, &sst, &rewrites, RelocOptions::default())
            .expect("relocate sparse A100 worksheet");
        let check_layout = WorkbookLayout::parse(&relocated).unwrap();
        check_layout.ensure_relocatable().unwrap();
        let aux_info = check_layout.substreams[aux_idx].index.as_ref().unwrap();
        assert_eq!(aux_info.dbcell_rels.len(), 4);
    }

    #[test]
    fn sparse_nonzero_rwmic_a40_and_a100_anchors_blocks_at_rwmic() {
        // Real Excel 16.0 & WPS 12.0 ground truth: A40 (rw=39) + A100 (rw=99) -> rwMic=39, rwMac=100,
        // `(100 - 39).div_ceil(32) = 2` blocks (NOT 3!): block 0 covers 39..=70, block 1 covers 71..=102.
        let mut r39 = default_row_body(39, 270);
        r39[4..6].copy_from_slice(&1u16.to_le_bytes());
        let mut c39 = Vec::new();
        emit_rk(&mut c39, 39, 0, 15, encode_rk(40.0).unwrap());
        let sheet = build_synthetic_sheet(&[], &[(39, r39, c39)]);

        let mut edits = HashMap::new();
        edits.insert((99, 0), Value::Number(100.0));
        let rebuilt = rewrite_worksheet(&sheet, &edits, None, &mut |_| Ok(0)).unwrap();
        assert_valid_biff8_worksheet(&rebuilt.bytes);
        assert_eq!(rebuilt.dbcell_count, 2);

        let recs = parse_top_records(&rebuilt.bytes);
        let idx = recs.iter().find(|(_, id, _)| *id == INDEX).unwrap();
        assert_eq!(u32::from_le_bytes(idx.2[4..8].try_into().unwrap()), 39);
        assert_eq!(u32::from_le_bytes(idx.2[8..12].try_into().unwrap()), 100);
        assert_eq!(idx.2.len(), 16 + 4 * 2);
        let dbcells: Vec<&Vec<u8>> = recs
            .iter()
            .filter(|(_, id, _)| *id == DBCELL)
            .map(|(_, _, b)| b)
            .collect();
        assert_eq!(dbcells.len(), 2);
        assert_eq!(dbcells[0].len(), 6, "block 0 holds row 39");
        assert_eq!(dbcells[1].len(), 6, "block 1 holds row 99");
    }

    #[test]
    fn phase2_shrfmla_master_edit_materializes_all_slaves_and_slave_edit_keeps_host() {
        let stream = read_workbook_stream(FIXTURE_INVOICE);
        let (sheets, _) = extract_worksheets(&stream);
        let (_, _, sheet) = &sheets[0]; // 发票明细: F5 (4,5) is SHRFMLA host with slaves F6..F42

        // 1. Editing a slave cell (5,5) leaves host (4,5) SHRFMLA intact and replaces only (5,5).
        let mut p_slave = WorksheetPatch::default();
        p_slave.cells.insert(
            (5, 5),
            CellPatch {
                value: CellValuePatch::Formula {
                    array: false,
                    rgce: vec![0x1E, 0x2A, 0x00], // =42
                    rgcb: Vec::new(),
                    cached: Value::Number(42.0),
                },
                ixfe: None,
            },
        );
        let res_slave = rewrite_worksheet_patch(sheet, &p_slave, None, &mut |_| Ok(0)).unwrap();
        assert_valid_biff8_worksheet(&res_slave.bytes);
        let recs_slave = parse_top_records(&res_slave.bytes);
        assert!(
            recs_slave.iter().any(|(_, id, _)| *id == SHRFMLA),
            "editing slave must keep host SHRFMLA intact"
        );

        // 2. Editing the SHRFMLA host (4,5) must materialize all remaining slaves (5..=41, 5)
        //    so zero dangling PtgExp references to (4,5) remain!
        let mut p_master = WorksheetPatch::default();
        p_master.cells.insert(
            (4, 5),
            CellPatch {
                value: CellValuePatch::Formula {
                    array: false,
                    rgce: vec![0x1E, 0x63, 0x00], // =99
                    rgcb: Vec::new(),
                    cached: Value::Number(99.0),
                },
                ixfe: None,
            },
        );
        let res_master = rewrite_worksheet_patch(sheet, &p_master, None, &mut |_| Ok(0)).unwrap();
        assert_valid_biff8_worksheet(&res_master.bytes);
        let recs_master = parse_top_records(&res_master.bytes);
        for (_, id, body) in &recs_master {
            if *id == FORMULA && body.len() >= 27 {
                let rw = u16::from_le_bytes([body[0], body[1]]);
                let col = u16::from_le_bytes([body[2], body[3]]);
                let cce = usize::from(u16::from_le_bytes([body[20], body[21]]));
                let rgce = &body[22..22 + cce];
                if col == 5 && (5..=41).contains(&rw) {
                    assert_ne!(
                        rgce.first().copied(),
                        Some(0x01),
                        "slave ({rw},{col}) must be materialized without PtgExp"
                    );
                    let grbit = u16::from_le_bytes([body[14], body[15]]);
                    assert_eq!(grbit & 0x0008, 0, "materialized slave must clear fShrFmla");
                }
            }
        }
    }

    #[test]
    fn phase2_layout_merges_freeze_zoom_and_note_text_patch_keep_msodrawing_verbatim() {
        let stream = read_workbook_stream("tests/fixtures/office-compat/metadata.xls");
        let (sheets, _) = extract_worksheets(&stream);
        let (_, _, sheet) = &sheets[0];

        let orig_recs = parse_top_records(sheet);
        let orig_msodrawings: Vec<Vec<u8>> = orig_recs
            .iter()
            .filter(|(_, id, _)| *id == 0x00EC)
            .map(|(_, _, b)| b.clone())
            .collect();
        let orig_objs: Vec<Vec<u8>> = orig_recs
            .iter()
            .filter(|(_, id, _)| *id == OBJ)
            .map(|(_, _, b)| b.clone())
            .collect();
        let first_note = orig_recs
            .iter()
            .find(|(_, id, _)| *id == NOTE)
            .expect("metadata.xls has NOTE");
        let note_r = u32::from(u16::from_le_bytes([first_note.2[0], first_note.2[1]]));
        let note_c = u32::from(u16::from_le_bytes([first_note.2[2], first_note.2[3]]));

        let mut patch = WorksheetPatch::default();
        patch.rows.insert(
            2,
            RowLayoutPatch {
                outline_level: None,
                height_px: Some(Some(36.0)),
                hidden: Some(true),
                auto_height: None,
                ixfe: None,
            },
        );
        patch.cols.insert(
            1,
            ColLayoutPatch {
                outline_level: None,
                width_px: Some(Some(140.0)),
                hidden: Some(true),
                ixfe: None,
            },
        );
        patch.merges = Some(vec![(10, 0, 11, 2), (12, 0, 12, 3)]);
        patch.freeze = Some(Some((2, 1)));
        patch.zoom_scale = Some(85);
        patch
            .note_texts
            .insert((note_r, note_c), "已更新的中文批注内容-Phase2".into());

        let res = rewrite_worksheet_patch(sheet, &patch, None, &mut |_| Ok(0)).unwrap();
        assert_valid_biff8_worksheet(&res.bytes);
        let new_recs = parse_top_records(&res.bytes);

        // MSODRAWING and OBJ must remain 100% byte-for-byte untouched!
        let new_msodrawings: Vec<Vec<u8>> = new_recs
            .iter()
            .filter(|(_, id, _)| *id == 0x00EC)
            .map(|(_, _, b)| b.clone())
            .collect();
        let new_objs: Vec<Vec<u8>> = new_recs
            .iter()
            .filter(|(_, id, _)| *id == OBJ)
            .map(|(_, _, b)| b.clone())
            .collect();
        assert_eq!(new_msodrawings, orig_msodrawings);
        assert_eq!(new_objs, orig_objs);

        // Verify note text decodes via XlsSheetNoteState!
        let mut ns = crate::notes::XlsSheetNoteState::default();
        for (_, id, b) in &new_recs {
            if matches!(*id, OBJ | TXO | CONTINUE | NOTE) {
                ns.feed(*id, b);
            }
        }
        let notes = ns.flush();
        let updated = notes
            .iter()
            .find(|n| n.r == note_r && n.c == note_c)
            .expect("updated note");
        assert_eq!(updated.text, "已更新的中文批注内容-Phase2");

        // Verify MERGEDCELLS chunking (> 1027 ranges splits into 2 records).
        let many: Vec<(u32, u32, u32, u32)> = (0..1100u32).map(|r| (r, 0, r, 1)).collect();
        let mut p_many = WorksheetPatch::default();
        p_many.merges = Some(many);
        let res_many = rewrite_worksheet_patch(sheet, &p_many, None, &mut |_| Ok(0)).unwrap();
        let merge_recs: Vec<usize> = parse_top_records(&res_many.bytes)
            .into_iter()
            .filter(|(_, id, _)| *id == MERGEDCELLS)
            .map(|(_, _, b)| usize::from(u16::from_le_bytes([b[0], b[1]])))
            .collect();
        assert_eq!(merge_recs, vec![1027, 73]);
    }

    #[test]
    fn page_setup_patch_updates_synthesizes_drops_pls_preserves_wsbool_and_rejects_protected() {
        let build_rec_raw = |id: u16, body: &[u8]| -> Vec<u8> {
            let mut v = Vec::with_capacity(4 + body.len());
            push_rec(&mut v, id, body).unwrap();
            v
        };
        let decode_page = |sheet: &[u8]| -> crate::page::PageSetup {
            let mut ps = crate::page::PageSetup::default();
            for (_, id, body) in parse_top_records(sheet) {
                crate::xls_layout::apply_page_record(&mut ps, id, &body);
            }
            ps
        };

        // --- A. Worksheet with existing PageSetup records + PLS + CONTINUEs + fNoPls=1 + WSBOOL outline bits + MSODRAWING/OBJ ---
        let mut rich = Vec::new();
        let mut bof = [0u8; 16];
        bof[0..2].copy_from_slice(&0x0600u16.to_le_bytes());
        bof[2..4].copy_from_slice(&0x0010u16.to_le_bytes());
        rich.extend_from_slice(&build_rec_raw(BOF, &bof));
        let mut idx_body = [0u8; 20];
        idx_body[4..8].copy_from_slice(&0u32.to_le_bytes());
        idx_body[8..12].copy_from_slice(&1u32.to_le_bytes());
        rich.extend_from_slice(&build_rec_raw(INDEX, &idx_body));
        rich.extend_from_slice(&build_rec_raw(PRINTHEADERS, &0u16.to_le_bytes()));
        rich.extend_from_slice(&build_rec_raw(PRINTGRIDLINES, &0u16.to_le_bytes()));
        rich.extend_from_slice(&build_rec_raw(GRIDSET, &0u16.to_le_bytes()));
        rich.extend_from_slice(&build_rec_raw(WSBOOL, &0x04C1u16.to_le_bytes()));
        // Existing HEADER + trailing CONTINUE (must both be replaced cleanly)
        let mut old_hdr = Vec::new();
        old_hdr.extend_from_slice(&3u16.to_le_bytes());
        old_hdr.push(0);
        old_hdr.extend_from_slice(b"OLD");
        rich.extend_from_slice(&build_rec_raw(HEADER, &old_hdr));
        rich.extend_from_slice(&build_rec_raw(CONTINUE, &[0u8, b'X', b'Y']));
        rich.extend_from_slice(&build_rec_raw(FOOTER, &[]));
        rich.extend_from_slice(&build_rec_raw(HCENTER, &0u16.to_le_bytes()));
        rich.extend_from_slice(&build_rec_raw(VCENTER, &0u16.to_le_bytes()));
        rich.extend_from_slice(&build_rec_raw(LEFTMARGIN, &0.75f64.to_le_bytes()));
        rich.extend_from_slice(&build_rec_raw(RIGHTMARGIN, &0.75f64.to_le_bytes()));
        rich.extend_from_slice(&build_rec_raw(TOPMARGIN, &1.0f64.to_le_bytes()));
        rich.extend_from_slice(&build_rec_raw(BOTTOMMARGIN, &1.0f64.to_le_bytes()));
        // Existing PLS + CONTINUE
        rich.extend_from_slice(&build_rec_raw(PLS, &[0xAA; 16]));
        rich.extend_from_slice(&build_rec_raw(CONTINUE, &[0xBB; 12]));
        // Existing SETUP with fNoPls=1, paper=0, scale=285, reserved bits 0x3000
        let mut setup = [0u8; 34];
        setup[2..4].copy_from_slice(&285u16.to_le_bytes());
        setup[6..8].copy_from_slice(&1u16.to_le_bytes());
        setup[8..10].copy_from_slice(&1u16.to_le_bytes());
        setup[10..12].copy_from_slice(&0x3004u16.to_le_bytes());
        setup[16..24].copy_from_slice(&0.5f64.to_le_bytes());
        setup[24..32].copy_from_slice(&0.5f64.to_le_bytes());
        rich.extend_from_slice(&build_rec_raw(SETUP, &setup));
        let mut hf089c = [0u8; 38];
        hf089c[0..2].copy_from_slice(&HEADERFOOTER.to_le_bytes());
        rich.extend_from_slice(&build_rec_raw(HEADERFOOTER, &hf089c));
        rich.extend_from_slice(&build_rec_raw(DEF_COL_WIDTH, &8u16.to_le_bytes()));
        let mut dim = [0u8; 14];
        dim[0..4].copy_from_slice(&0u32.to_le_bytes());
        dim[4..8].copy_from_slice(&1u32.to_le_bytes());
        dim[8..10].copy_from_slice(&0u16.to_le_bytes());
        dim[10..12].copy_from_slice(&1u16.to_le_bytes());
        rich.extend_from_slice(&build_rec_raw(DIMENSIONS, &dim));
        // Minimal 1-row cell table (ROW 0 + RK + DBCELL)
        let mut row0 = [0u8; 16];
        row0[2..4].copy_from_slice(&0u16.to_le_bytes());
        row0[4..6].copy_from_slice(&1u16.to_le_bytes());
        row0[6..8].copy_from_slice(&270u16.to_le_bytes());
        row0[12..14].copy_from_slice(&0x0100u16.to_le_bytes());
        rich.extend_from_slice(&build_rec_raw(ROW, &row0));
        let mut rk = [0u8; 10];
        rk[4..6].copy_from_slice(&15u16.to_le_bytes());
        rk[6..10].copy_from_slice(&((100u32 << 2) | 2).to_le_bytes());
        rich.extend_from_slice(&build_rec_raw(RK, &rk));
        let mut dbc = [0u8; 6];
        dbc[0..4].copy_from_slice(&34u32.to_le_bytes());
        dbc[4..6].copy_from_slice(&0u16.to_le_bytes());
        rich.extend_from_slice(&build_rec_raw(DBCELL, &dbc));
        let orig_drawing = vec![0x11u8, 0x22, 0x33, 0x44];
        let orig_obj = vec![0x55u8, 0x66, 0x77, 0x88];
        rich.extend_from_slice(&build_rec_raw(0x00EC, &orig_drawing));
        rich.extend_from_slice(&build_rec_raw(OBJ, &orig_obj));
        rich.extend_from_slice(&build_rec_raw(EOF, &[]));

        // A1: Margin + gridlines + fit_to_page only -> MUST preserve PLS (+CONTINUE) and WSBOOL non-fit bits, set GRIDSET=1.
        let mut p1 = WorksheetPatch::default();
        p1.page = Some(PageSetupPatch {
            gridlines: Some(true),
            fit_to_page: Some(true),
            margins: [Some(0.25), None, None, None],
            ..Default::default()
        });
        let r1 = rewrite_worksheet_patch(&rich, &p1, None, &mut |_| Ok(0)).unwrap();
        assert_valid_biff8_worksheet(&r1.bytes);
        let recs1 = parse_top_records(&r1.bytes);
        assert!(recs1.iter().any(|(_, id, b)| *id == PLS && b == &[0xAA; 16]));
        assert!(recs1.iter().any(|(_, id, b)| *id == GRIDSET && b == &1u16.to_le_bytes()));
        assert!(recs1.iter().any(|(_, id, b)| *id == WSBOOL && b == &0x05C1u16.to_le_bytes()));
        assert!(recs1.iter().any(|(_, id, b)| *id == 0x00EC && b == &orig_drawing));
        assert!(recs1.iter().any(|(_, id, b)| *id == OBJ && b == &orig_obj));
        let ps1 = decode_page(&r1.bytes);
        assert!(ps1.gridlines && ps1.fit_to_page);
        assert_eq!(ps1.margins[0], 0.25);
        assert_eq!(ps1.margins[1], 0.75);

        // A2: Full PageSetup patch with drop_pls=true, Unicode header/footer, breaks, SETUP fields.
        let mut p2 = WorksheetPatch::default();
        p2.page = Some(PageSetupPatch {
            headings: Some(true),
            gridlines: Some(true),
            fit_to_page: Some(true),
            row_breaks: Some(vec![20, 5]),
            col_breaks: Some(vec![3]),
            header: Some("&L财务部&C出差申请表".into()),
            footer: Some("&R第 &P 页".into()),
            center_h: Some(true),
            center_v: Some(true),
            margins: [Some(0.4), Some(0.5), Some(0.6), Some(0.7)],
            setup: Some(SetupRecordPatch {
                paper: 8,
                scale: 80,
                landscape: true,
                fit_width: 2,
                fit_height: 0,
                page_order_over_then_down: true,
                first_page_number: Some(4),
                black_and_white: true,
                draft: true,
                print_comments: 1,
                print_errors: 2,
                header_margin: Some(0.25),
                fallback_header_margin: 0.25,
                footer_margin: None,
                fallback_footer_margin: 0.5,
                drop_pls: true,
            }),
            ..Default::default()
        });
        let r2 = rewrite_worksheet_patch(&rich, &p2, None, &mut |_| Ok(0)).unwrap();
        assert_valid_biff8_worksheet(&r2.bytes);
        let recs2 = parse_top_records(&r2.bytes);
        assert!(!recs2.iter().any(|(_, id, _)| *id == PLS), "stale PLS must be dropped");
        assert!(!recs2.iter().any(|(_, id, _)| *id == CONTINUE), "stale HEADER/PLS CONTINUEs must be dropped");
        let setup_rec = recs2.iter().find(|(_, id, _)| *id == SETUP).unwrap();
        let grbit = u16::from_le_bytes([setup_rec.2[10], setup_rec.2[11]]);
        assert_eq!(grbit & 0x0004, 0, "fNoPls must be cleared");
        assert_eq!(grbit & 0x0040, 0, "fNoOrient must be cleared");
        assert_eq!(grbit & 0xF000, 0x3000, "reserved grbit high bits must be preserved");
        // Verify breaks inserted before HEADER and after WSBOOL.
        let pos_of = |tid: u16| recs2.iter().position(|(_, id, _)| *id == tid).unwrap();
        assert!(pos_of(WSBOOL) < pos_of(HORIZONTALPAGEBREAKS));
        assert!(pos_of(HORIZONTALPAGEBREAKS) < pos_of(VERTICALPAGEBREAKS));
        assert!(pos_of(VERTICALPAGEBREAKS) < pos_of(HEADER));
        assert!(pos_of(SETUP) < pos_of(HEADERFOOTER));
        assert!(recs2.iter().any(|(_, id, b)| *id == 0x00EC && b == &orig_drawing));
        assert!(recs2.iter().any(|(_, id, b)| *id == OBJ && b == &orig_obj));
        let ps2 = decode_page(&r2.bytes);
        assert!(ps2.landscape && ps2.headings && ps2.gridlines && ps2.fit_to_page);
        assert!(ps2.center_h && ps2.center_v && ps2.page_order_over_then_down);
        assert!(ps2.black_and_white && ps2.draft);
        assert_eq!(ps2.paper, 8);
        assert_eq!(ps2.scale, 80);
        assert_eq!(ps2.fit_width, 2);
        assert_eq!(ps2.fit_height, 0);
        assert_eq!(ps2.first_page_number, Some(4));
        assert_eq!(ps2.print_comments, 1);
        assert_eq!(ps2.print_errors, 2);
        assert_eq!(ps2.margins, [0.4, 0.5, 0.6, 0.7, 0.25, 0.5]);
        assert_eq!(ps2.header, "&L财务部&C出差申请表");
        assert_eq!(ps2.footer, "&R第 &P 页");
        assert_eq!(ps2.row_breaks, vec![5, 20]);
        assert_eq!(ps2.col_breaks, vec![3]);

        // A3: Clearing header/footer & breaks produces empty 0-byte HEADER/FOOTER and drops break records.
        let mut p3 = WorksheetPatch::default();
        p3.page = Some(PageSetupPatch {
            header: Some(String::new()),
            footer: Some(String::new()),
            row_breaks: Some(Vec::new()),
            col_breaks: Some(Vec::new()),
            ..Default::default()
        });
        let r3 = rewrite_worksheet_patch(&r2.bytes, &p3, None, &mut |_| Ok(0)).unwrap();
        assert_valid_biff8_worksheet(&r3.bytes);
        let recs3 = parse_top_records(&r3.bytes);
        assert!(recs3.iter().any(|(_, id, b)| *id == HEADER && b.is_empty()));
        assert!(recs3.iter().any(|(_, id, b)| *id == FOOTER && b.is_empty()));
        assert!(!recs3.iter().any(|(_, id, _)| *id == HORIZONTALPAGEBREAKS));
        assert!(!recs3.iter().any(|(_, id, _)| *id == VERTICALPAGEBREAKS));
        let ps3 = decode_page(&r3.bytes);
        assert!(ps3.header.is_empty() && ps3.footer.is_empty());
        assert!(ps3.row_breaks.is_empty() && ps3.col_breaks.is_empty());

        // --- B. Minimal sheet missing ALL page setup records -> synthesized in MS-XLS order before DEFCOLWIDTH/DIMENSIONS ---
        let mut minimal = Vec::new();
        minimal.extend_from_slice(&build_rec_raw(BOF, &bof));
        minimal.extend_from_slice(&build_rec_raw(INDEX, &idx_body));
        minimal.extend_from_slice(&build_rec_raw(DEF_COL_WIDTH, &8u16.to_le_bytes()));
        minimal.extend_from_slice(&build_rec_raw(DIMENSIONS, &dim));
        minimal.extend_from_slice(&build_rec_raw(ROW, &row0));
        minimal.extend_from_slice(&build_rec_raw(RK, &rk));
        minimal.extend_from_slice(&build_rec_raw(DBCELL, &dbc));
        minimal.extend_from_slice(&build_rec_raw(EOF, &[]));
        let r_min = rewrite_worksheet_patch(&minimal, &p2, None, &mut |_| Ok(0)).unwrap();
        assert_valid_biff8_worksheet(&r_min.bytes);
        let recs_min = parse_top_records(&r_min.bytes);
        let pos_min = |tid: u16| recs_min.iter().position(|(_, id, _)| *id == tid).unwrap();
        let expected_order = [
            INDEX,
            PRINTHEADERS,
            PRINTGRIDLINES,
            WSBOOL,
            HORIZONTALPAGEBREAKS,
            VERTICALPAGEBREAKS,
            HEADER,
            FOOTER,
            HCENTER,
            VCENTER,
            LEFTMARGIN,
            RIGHTMARGIN,
            TOPMARGIN,
            BOTTOMMARGIN,
            SETUP,
            DEF_COL_WIDTH,
            DIMENSIONS,
        ];
        for win in expected_order.windows(2) {
            assert!(
                pos_min(win[0]) < pos_min(win[1]),
                "synthesized record 0x{:04X} must precede 0x{:04X}",
                win[0],
                win[1]
            );
        }
        let ps_min = decode_page(&r_min.bytes);
        assert_eq!(ps_min, ps2);

        // --- C. Protected sheet must reject PageSetup patch ---
        let mut protected = Vec::new();
        protected.extend_from_slice(&build_rec_raw(BOF, &bof));
        protected.extend_from_slice(&build_rec_raw(INDEX, &idx_body));
        protected.extend_from_slice(&build_rec_raw(PROTECT, &1u16.to_le_bytes()));
        protected.extend_from_slice(&build_rec_raw(DIMENSIONS, &dim));
        protected.extend_from_slice(&build_rec_raw(ROW, &row0));
        protected.extend_from_slice(&build_rec_raw(RK, &rk));
        protected.extend_from_slice(&build_rec_raw(DBCELL, &dbc));
        protected.extend_from_slice(&build_rec_raw(EOF, &[]));
        let err = rewrite_worksheet_patch(&protected, &p1, None, &mut |_| Ok(0))
            .expect_err("protected sheet must reject PageSetup patch");
        assert!(format!("{err:#}").contains("受保护"), "{err:#}");
    }
}
