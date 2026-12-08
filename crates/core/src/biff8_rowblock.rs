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
use anyhow::{Context, Result, bail, ensure};
use std::collections::{BTreeMap, HashMap};
use std::ops::Range;

const BOF: u16 = 0x0809;
const EOF: u16 = 0x000A;
const INDEX: u16 = 0x020B;
const DIMENSIONS: u16 = 0x0200;
const DEFAULTROWHEIGHT: u16 = 0x0225;
const COLINFO: u16 = 0x007D;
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
const FEAT: u16 = 0x0868;

const DEFAULT_CELL_XF: u16 = 15;
/// WPS 12.0 default row height (13.5 pt = 270 twips) used only when the worksheet lacks
/// a `DEFAULTROWHEIGHT (0x0225)` record.
const FALLBACK_ROW_HEIGHT_TWIPS: u16 = 0x010E;
/// MS-XLS §2.4.221: `ROW.grbit` bit 8 (`reserved3`) MUST be 1.
const DEFAULT_ROW_GRBIT: u16 = 0x0100;
const MAX_BIFF8_ROW: u32 = u16::MAX as u32;
const MAX_BIFF8_COL: u32 = u8::MAX as u32;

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
) -> bool {
    let explicit_non_default = ixfe != 0 && ixfe != DEFAULT_CELL_XF;
    let axis_xf = row_default_xf.or(col_default_xf);
    let overrides_non_default_axis =
        axis_xf.is_some_and(|ax| ax != 0 && ax != DEFAULT_CELL_XF && ax != ixfe);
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
    /// `ARRAY`, `TABLE`, `STRING`, `CONTINUE`) preserved verbatim and never edited.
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
}

/// Rewrite a single BIFF8 worksheet substream (`BOF`..=`EOF`) to apply constant-cell edits.
pub(crate) fn rewrite_worksheet(
    sheet_bytes: &[u8],
    edits: &HashMap<(u32, u32), Value>,
    xf_locked: Option<&[bool]>,
    intern_sst: &mut dyn FnMut(&str) -> Result<u32>,
) -> Result<RewrittenSheet> {
    rewrite_worksheet_inner(sheet_bytes, edits, xf_locked, intern_sst, false)
}

fn rewrite_worksheet_inner(
    sheet_bytes: &[u8],
    edits: &HashMap<(u32, u32), Value>,
    xf_locked: Option<&[bool]>,
    intern_sst: &mut dyn FnMut(&str) -> Result<u32>,
    force_rebuild: bool,
) -> Result<RewrittenSheet> {
    // 1. Validate edit coordinates and values upfront.
    let mut edits_by_row: BTreeMap<u16, BTreeMap<u16, &Value>> = BTreeMap::new();
    for (&(row, col), val) in edits {
        ensure!(
            row <= MAX_BIFF8_ROW && col <= MAX_BIFF8_COL,
            "单元格坐标 ({}, {}) 超出 BIFF8 上限（65536 行 / 256 列）",
            row + 1,
            col + 1
        );
        match val {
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
        }
        edits_by_row
            .entry(row as u16)
            .or_default()
            .insert(col as u16, val);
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

        if id == BOF {
            // Nested substream (e.g., embedded Chart BOF..EOF): consume verbatim until matching EOF.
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
    ensure!(saw_eof && pos == sheet_bytes.len(), "工作表子流缺少 EOF 或含多余尾部字节");

    // Fast path when no edits requested and rebuild not forced.
    if edits_by_row.is_empty() && !force_rebuild {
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

    // 3. Scan top-level metadata and identify the contiguous cell-table record span.
    let mut index_item_idx: Option<usize> = None;
    let mut dimensions_item_idx: Option<usize> = None;
    let mut last_colinfo_item_idx: Option<usize> = None;
    let mut default_row_height: u16 = FALLBACK_ROW_HEIGHT_TWIPS;
    let mut col_default_xfs = [None::<u16>; 256];
    let mut sheet_protected = false;
    let mut orig_dbcell_count = 0usize;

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
            DEFAULTROWHEIGHT => {
                if body.len() >= 4 {
                    default_row_height = u16le(body, 2)?;
                }
                prev_allows_ct_continue = false;
            }
            COLINFO => {
                last_colinfo_item_idx = Some(idx);
                if body.len() >= 8 {
                    let c1 = usize::from(u16le(body, 0)?);
                    let c2 = usize::from(u16le(body, 2)?).min(255);
                    let ixfe = u16le(body, 6)?;
                    if c1 <= 255 && c1 <= c2 {
                        for slot in &mut col_default_xfs[c1..=c2] {
                            *slot = Some(ixfe);
                        }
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
                if !edits_by_row.is_empty() && (body.len() < 14 || u16le(body, 12)? == 2) {
                    bail!("工作表包含允许编辑的受保护区域");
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
            // Empty worksheet (zero existing rows/cells): insert immediately after DIMENSIONS
            // (or after trailing COLINFO if any COLINFO follows DIMENSIONS).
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

    // 4. Parse all existing ROW and cell records inside `top_items[ct_start..ct_end]`.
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
                        body: default_row_body(rw, default_row_height),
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
                        body: default_row_body(rw, default_row_height),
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
                        body: default_row_body(rw, default_row_height),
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
                        body: default_row_body(rw, default_row_height),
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
                        body: default_row_body(rw, default_row_height),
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

    // 5. Ensure brand-new rows exist for any non-Empty edits targeting rows not yet in `rows`.
    let emit_blocks = index_item_idx.is_some() || orig_dbcell_count > 0;
    for (&rw, row_edits) in &edits_by_row {
        if rows.contains_key(&rw) {
            continue;
        }
        let has_non_empty = row_edits.values().any(|v| !matches!(v, Value::Empty));
        if !has_non_empty {
            continue;
        }
        rows.insert(
            rw,
            RowData {
                body: default_row_body(rw, default_row_height),
                had_explicit_row_rec: emit_blocks,
                items: Vec::new(),
            },
        );
    }

    // 6. Rewrite each row's cells and compute updated ROW bodies and sheet bounds.
    struct BuiltRow {
        rw: u16,
        body: [u8; 16],
        emit_row_rec: bool,
        cell_bytes: Vec<u8>,
    }

    let mut built_rows: Vec<BuiltRow> = Vec::with_capacity(rows.len());
    let mut sst_ref_delta: i64 = 0;
    let mut sheet_min_col: Option<u16> = None;
    let mut sheet_max_col: Option<u16> = None;

    for (rw, mut row_data) in rows {
        let mut cell_bytes = Vec::new();
        let mut emitter = RowEmitter::new(&mut cell_bytes);

        if let Some(mut row_edits) = edits_by_row.remove(&rw) {
            // Sort existing items by col_first and verify non-overlap before rewriting.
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

            // Helper closure to drain pending brand-new inserts strictly before `limit_col`.
            let emit_pending_before = |limit_col: Option<u16>,
                                       row_edits: &mut BTreeMap<u16, &Value>,
                                       emitter: &mut RowEmitter<'_>,
                                       sst_ref_delta: &mut i64,
                                       intern_sst: &mut dyn FnMut(&str) -> Result<u32>|
             -> Result<()> {
                let keys: Vec<u16> = match limit_col {
                    Some(lim) => row_edits.range(..lim).map(|(&c, _)| c).collect(),
                    None => row_edits.keys().copied().collect(),
                };
                for col in keys {
                    let val = row_edits.remove(&col).unwrap();
                    if matches!(val, Value::Empty) {
                        continue;
                    }
                    let ixfe = row_xf
                        .or(col_default_xfs[usize::from(col)])
                        .unwrap_or(DEFAULT_CELL_XF);
                    ensure_cell_unlocked(sheet_protected, xf_locked, ixfe)?;
                    if emitter.emit_value(rw, col, ixfe, val, intern_sst)? {
                        *sst_ref_delta += 1;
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
                        ensure!(
                            !row_edits.contains_key(&col),
                            "原包写回不改写公式单元格 ({}, {})",
                            rw + 1,
                            col + 1
                        );
                        emitter.push_raw(col, col, raw);
                    }
                    CellItem::Single {
                        col,
                        id,
                        ixfe,
                        raw,
                    } => {
                        if let Some(val) = row_edits.remove(&col) {
                            ensure!(id != RSTRING, "原包写回不改写富文本内联单元格");
                            ensure_cell_unlocked(sheet_protected, xf_locked, ixfe)?;
                            let was_labelsst = id == LABELSST;
                            if matches!(val, Value::Empty) {
                                if was_labelsst {
                                    sst_ref_delta -= 1;
                                }
                                let col_xf = col_default_xfs[usize::from(col)];
                                if should_keep_blank_on_clear(ixfe, row_xf, col_xf) {
                                    emitter.emit_blank(rw, col, ixfe);
                                }
                            } else {
                                let is_labelsst =
                                    emitter.emit_value(rw, col, ixfe, val, intern_sst)?;
                                sst_ref_delta += i64::from(is_labelsst) - i64::from(was_labelsst);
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
                        let intersects = row_edits.range(col_first..=col_last).next().is_some();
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
                                if let Some(val) = row_edits.remove(&col) {
                                    ensure_cell_unlocked(sheet_protected, xf_locked, ixfe)?;
                                    if matches!(val, Value::Empty) {
                                        let col_xf = col_default_xfs[usize::from(col)];
                                        if should_keep_blank_on_clear(ixfe, row_xf, col_xf) {
                                            if blank_run.is_empty() {
                                                run_start_col = col;
                                            }
                                            blank_run.push(ixfe);
                                        } else if !blank_run.is_empty() {
                                            emitter.emit_mulblank(rw, run_start_col, &blank_run);
                                            blank_run.clear();
                                        }
                                    } else {
                                        if !blank_run.is_empty() {
                                            emitter.emit_mulblank(rw, run_start_col, &blank_run);
                                            blank_run.clear();
                                        }
                                        if emitter.emit_value(rw, col, ixfe, val, intern_sst)? {
                                            sst_ref_delta += 1;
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
                        let intersects = row_edits.range(col_first..=col_last).next().is_some();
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
                                if let Some(val) = row_edits.remove(&col) {
                                    ensure_cell_unlocked(sheet_protected, xf_locked, ixfe)?;
                                    if let Value::Number(num) = val
                                        && let Some(new_rk) = encode_rk(*num)
                                    {
                                        if rk_run.is_empty() {
                                            run_start_col = col;
                                        }
                                        rk_run.push((ixfe, new_rk));
                                    } else {
                                        if !rk_run.is_empty() {
                                            emitter.emit_mulrk(rw, run_start_col, &rk_run);
                                            rk_run.clear();
                                        }
                                        if matches!(val, Value::Empty) {
                                            let col_xf = col_default_xfs[usize::from(col)];
                                            if should_keep_blank_on_clear(ixfe, row_xf, col_xf) {
                                                emitter.emit_blank(rw, col, ixfe);
                                            }
                                        } else if emitter
                                            .emit_value(rw, col, ixfe, val, intern_sst)?
                                        {
                                            sst_ref_delta += 1;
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

            // Drain any remaining brand-new inserts after the last existing column in this row.
            emit_pending_before(
                None,
                &mut row_edits,
                &mut emitter,
                &mut sst_ref_delta,
                intern_sst,
            )?;

            // Update `ROW.colMic` and `ROW.colMac` for modified/new rows, keeping bytes 6..16 intact.
            let col_mic = emitter.min_col.unwrap_or(0);
            let col_mac = emitter.max_col.map_or(0, |m| m + 1);
            row_data.body[2..4].copy_from_slice(&col_mic.to_le_bytes());
            row_data.body[4..6].copy_from_slice(&col_mac.to_le_bytes());
        } else {
            // Untouched row: copy every cell item verbatim and preserve original ROW header verbatim.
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

    // 7. Serialize the cell table into `rwMic`-anchored 32-row blocks (MS-XLS §2.4.144 / Excel 16.0 /
    //    WPS 12.0: `block_idx(rw) = (rw - rwMic) / 32`, total slots = `(rwMac - rwMic).div_ceil(32)`,
    //    emitting an empty 4-byte `DBCELL` (`dbRtrw=0`) for empty intermediate blocks) when indexed,
    //    or flat ROW* + cell records when the original file had neither INDEX nor DBCELL.
    let mut cell_table_bytes = Vec::new();
    let mut dbcell_count = 0usize;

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
                // Empty intermediate 32-row block: emit 4-byte empty DBCELL (`dbRtrw = 0, rgwOff = []`).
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

            // MS-XLS §2.4.77 DBCell:
            // - dbRtrw: bytes from start of DBCell back to start of first ROW in this block.
            // - rgwOff[0]: offset from end of first ROW (`first_row + 20`) to first row's cell
            //   stream position (`20 * (k - 1)`).
            // - rgwOff[j] (j >= 1): offset from start of row `j-1`'s cell stream position to
            //   start of row `j`'s cell stream position (`row_cell_lens[j - 1]`).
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

    // 8. Compute updated DIMENSIONS / INDEX bounds and assemble the final worksheet substream.
    let (rw_mic, rw_mac) = match (built_rows.first(), built_rows.last()) {
        (Some(first), Some(last)) => (u32::from(first.rw), u32::from(last.rw) + 1),
        _ => (0, 0),
    };
    let (col_mic, col_mac) = match (sheet_min_col, sheet_max_col) {
        (Some(c1), Some(c2)) => (c1, c2 + 1),
        _ => (0, 0),
    };

    let mut out = Vec::with_capacity(sheet_bytes.len() + 64);

    for (idx, item) in top_items[..ct_start].iter().enumerate() {
        if Some(idx) == index_item_idx {
            let span = item.span();
            let orig_body = &sheet_bytes[span.start + 4..span.end];
            let mut body = Vec::with_capacity(16 + 4 * dbcell_count);
            body.extend_from_slice(&orig_body[0..4]); // reserved1
            body.extend_from_slice(&rw_mic.to_le_bytes());
            body.extend_from_slice(&rw_mac.to_le_bytes());
            // Preserve original [12..16] verbatim (WPS ibnm=1829 or Excel DefColWidth slot).
            body.extend_from_slice(&orig_body[12..16]);
            // Placeholder zeroed DBCell pointers; biff8_reloc populates exact stream offsets.
            body.resize(16 + 4 * dbcell_count, 0);
            push_rec(&mut out, INDEX, &body)?;
        } else if Some(idx) == dimensions_item_idx {
            let span = item.span();
            let orig_body = &sheet_bytes[span.start + 4..span.end];
            let mut body = [0u8; 14];
            body[0..4].copy_from_slice(&rw_mic.to_le_bytes());
            body[4..8].copy_from_slice(&rw_mac.to_le_bytes());
            body[8..10].copy_from_slice(&col_mic.to_le_bytes());
            body[10..12].copy_from_slice(&col_mac.to_le_bytes());
            body[12..14].copy_from_slice(&orig_body[12..14]); // reserved
            push_rec(&mut out, DIMENSIONS, &body)?;
        } else {
            out.extend_from_slice(&sheet_bytes[item.span()]);
        }
    }

    out.extend_from_slice(&cell_table_bytes);

    for item in &top_items[ct_end..] {
        out.extend_from_slice(&sheet_bytes[item.span()]);
    }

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
}
