//! Pure-Rust BIFF8 (`.xls`) whole-row structural patcher (`InsertRows` / `DeleteRows`)
//! plus post-structural constant & standalone formula cell edits (M3).
//!
//! Preserves all unmodeled BIFF8 records and CFB sibling streams (PivotCaches `/_SX_DB_CUR/*`,
//! WPS `/ETExtData`, VBA, charts, drawings, comments, AutoFilters, tables, conditional
//! formatting, data validation, hyperlinks, page setup) while accurately relocating every
//! row-dependent coordinate across Globals, the target worksheet, all other worksheets, and
//! nested/standalone charts.

use crate::biff8_reloc::{RelocOptions, SheetRewrite, SstAppender, WorkbookLayout};
use crate::biff8_rowblock::encode_rk;
use crate::formula::ErrKind;
use crate::model::{BiffRowOp, Value};
use crate::xls_formula::{
    BookSheets, Compiler, DecodedExternSheet, DecodedName, DecodedSupBook, Externs, NameSpace,
    parse_externsheet, parse_name_record, parse_supbook,
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;

/// Cell-level edit applied on final post-structural `(row, col)` coordinates.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum StructuralCellEdit {
    Constant(Value),
    /// `array`: only correct when stored in an `ARRAY` record (see `xls_array`).
    Formula { formula: String, array: bool, cached: Value },
}

// BIFF8 record IDs
const FORMULA: u16 = 0x0006;
const EOF: u16 = 0x000A;
const PROTECT: u16 = 0x0012;
const PASSWORD: u16 = 0x0013;
const EXTERNSHEET: u16 = 0x0017;
const NAME_REC: u16 = 0x0018;
const HPAGEBREAKS: u16 = 0x001B;
const NOTE: u16 = 0x001C;
const SELECTION: u16 = 0x001D;
const CONTINUE: u16 = 0x003C;
const PANE: u16 = 0x0041;
const DCONREF: u16 = 0x0051;
const COLINFO: u16 = 0x007D;
const BOUNDSHEET: u16 = 0x0085;
const AUTOFILTERINFO: u16 = 0x009D;
const SCENMAN: u16 = 0x00AE;
const SCENARIO: u16 = 0x00AF;
const SXVIEW: u16 = 0x00B0;
const MULRK: u16 = 0x00BD;
const MULBLANK: u16 = 0x00BE;
const RSTRING: u16 = 0x00D6;
const DBCELL: u16 = 0x00D7;
const MERGEDCELLS: u16 = 0x00E5;
const MSODRAWING: u16 = 0x00EC;
const LABELSST: u16 = 0x00FD;
const SUPBOOK: u16 = 0x01AE;
const CONDFMT: u16 = 0x01B0;
const CF: u16 = 0x01B1;
const DVAL: u16 = 0x01B2;
const HLINK: u16 = 0x01B8;
const DV: u16 = 0x01BE;
const DIMENSIONS: u16 = 0x0200;
const BLANK: u16 = 0x0201;
const NUMBER: u16 = 0x0203;
const LABEL: u16 = 0x0204;
const BOOLERR: u16 = 0x0205;
const STRING: u16 = 0x0207;
const ROW: u16 = 0x0208;
const INDEX: u16 = 0x020B;
const ARRAY_REC: u16 = 0x0221;
const DEFAULTROWHEIGHT: u16 = 0x0225;
const TABLE_REC: u16 = 0x0236;
const WINDOW2: u16 = 0x023E;
const RK: u16 = 0x027E;
const SHRFMLA: u16 = 0x04BC;
const HLINKTOOLTIP: u16 = 0x0800;
const BOF: u16 = 0x0809;
const FEAT: u16 = 0x0868;
const FEATURE11: u16 = 0x0872;
const FEATURE12: u16 = 0x0878;
const CONDFMT12: u16 = 0x0879;
const CF12: u16 = 0x087A;
const CFEX: u16 = 0x087B;
const AUTOFILTER12: u16 = 0x087E;
const CONTINUE_FRT: u16 = 0x0812;
const CONTINUE_FRT12: u16 = 0x087F;
const BRAI: u16 = 0x1051;

const MAX_BIFF_BODY: usize = 8224;
const MAX_BIFF8_ROW: u32 = u16::MAX as u32;
const MAX_BIFF8_COL: u32 = u8::MAX as u32;
const DEFAULT_CELL_XF: u16 = 15;
const FALLBACK_ROW_HEIGHT_TWIPS: u16 = 0x010E;
const DEFAULT_ROW_GRBIT: u16 = 0x0100;

const FLAG_NFMT: u32 = 1 << 25;
const FLAG_FONT: u32 = 1 << 26;
const FLAG_ALIGN: u32 = 1 << 27;
const FLAG_BORD: u32 = 1 << 28;
const FLAG_PATT: u32 = 1 << 29;
const FLAG_PROT: u32 = 1 << 30;

const HLINK_GUID: [u8; 16] = [
    0xd0, 0xc9, 0xea, 0x79, 0xf9, 0xba, 0xce, 0x11, 0x8c, 0x82, 0, 0xaa, 0, 0x4b, 0xa9, 0x0b,
];
const MAX_ESCHER_DEPTH: usize = 64;

#[inline]
fn u16le(b: &[u8], off: usize) -> Result<u16> {
    let s = b.get(off..off + 2).context("BIFF8 u16 字段截断")?;
    Ok(u16::from_le_bytes([s[0], s[1]]))
}

#[inline]
fn u32le(b: &[u8], off: usize) -> Result<u32> {
    let s = b.get(off..off + 4).context("BIFF8 u32 字段截断")?;
    Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

#[inline]
fn write_u16le(b: &mut [u8], off: usize, v: u16) {
    b[off..off + 2].copy_from_slice(&v.to_le_bytes());
}

#[inline]
fn write_u32le(b: &mut [u8], off: usize, v: u32) {
    b[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

#[inline]
fn push_rec(out: &mut Vec<u8>, id: u16, body: &[u8]) -> Result<()> {
    ensure!(body.len() <= MAX_BIFF_BODY, "BIFF8 记录 0x{id:04X} 体超出 8224 字节");
    out.extend_from_slice(&id.to_le_bytes());
    out.extend_from_slice(&(body.len() as u16).to_le_bytes());
    out.extend_from_slice(body);
    Ok(())
}

#[inline]
fn next_rec(data: &[u8], pos: &mut usize) -> Result<(usize, u16, Range<usize>)> {
    let start = *pos;
    let id = u16le(data, start)?;
    let len = usize::from(u16le(data, start + 2)?);
    let bs = start + 4;
    let be = bs
        .checked_add(len)
        .filter(|&e| e <= data.len())
        .context("BIFF8 记录体截断")?;
    *pos = be;
    Ok((start, id, bs..be))
}

fn decode_biff_chars(raw: &[u8], wide: bool) -> Result<String> {
    if wide {
        ensure!(raw.len() % 2 == 0, "BIFF8 UTF-16 字符串长度不是偶数");
        let units: Vec<u16> = raw
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        Ok(String::from_utf16(&units)?)
    } else {
        Ok(raw.iter().map(|&b| char::from(b)).collect())
    }
}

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

/// Whole-row shift operation on a single BIFF8 worksheet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RowShift {
    at: u32,
    count: u32,
    delete: bool,
    /// When `true` on `DeleteRows` (e.g., undoing or deleting after a saved `InsertRows`
    /// where BIFF8 clamped `r2 >= 65535` to `65535` on disk), bottom-pinned ranges
    /// (`r2 == 65535`) preserve `r2 = 65535` rather than shrinking to `65535 - count`.
    pin_bottom_on_delete: bool,
}

impl RowShift {
    #[inline]
    fn del_end(self) -> u32 {
        self.at.saturating_add(self.count)
    }

    #[inline]
    fn contains_deleted(self, r: u16) -> bool {
        let ru = u32::from(r);
        self.delete && ru >= self.at && ru < self.del_end()
    }

    #[inline]
    fn intersects_deleted(self, r1: u16, r2: u16) -> bool {
        if !self.delete {
            return false;
        }
        let a = u32::from(r1.min(r2));
        let b = u32::from(r1.max(r2));
        a < self.del_end() && b >= self.at
    }

    /// Map a single BIFF8 row coordinate `0..=65535`.
    /// Returns `Ok(None)` if deleted, `Err` if inserting overflows `65535`.
    fn map_row(self, r: u16) -> Result<Option<u16>> {
        let ru = u32::from(r);
        if self.delete {
            if ru < self.at {
                Ok(Some(r))
            } else if ru < self.del_end() {
                Ok(None)
            } else {
                Ok(Some((ru - self.count) as u16))
            }
        } else if ru >= self.at {
            let nr = ru
                .checked_add(self.count)
                .filter(|&v| v <= MAX_BIFF8_ROW)
                .context("插行导致 BIFF8 行号超出 65536 上限")?;
            Ok(Some(nr as u16))
        } else {
            Ok(Some(r))
        }
    }

    /// Map an inclusive BIFF8 row range `[r1..=r2]` matching `refs::Shift::map_range_bounded`.
    /// Whole-column spans `0..=65535` remain `0..=65535` on `InsertRows` and on `DeleteRows`
    /// with `pin_bottom_on_delete`; on direct `DeleteRows` they shrink consistently with
    /// in-memory `structural.rs` (where explicit `0..=65535` is not OOXML `0..=1_048_575`).
    fn map_row_range(self, r1: u16, r2: u16) -> Result<Option<(u16, u16)>> {
        let (a, b) = if r1 <= r2 { (r1, r2) } else { (r2, r1) };
        if a == 0 && b == u16::MAX && (!self.delete || self.pin_bottom_on_delete) {
            return Ok(Some((0, u16::MAX)));
        }
        if !self.delete {
            let na = self.map_row(a)?.unwrap();
            let nb = self.map_row(b)?.unwrap();
            return Ok(Some((na, nb)));
        }
        let au = u32::from(a);
        let bu = u32::from(b);
        let de = self.del_end();
        if bu < self.at {
            return Ok(Some((a, b)));
        }
        if au >= de {
            return Ok(Some(((au - self.count) as u16, (bu - self.count) as u16)));
        }
        if au >= self.at && bu < de {
            return Ok(None);
        }
        let new_a = if au < self.at { au } else { self.at };
        let new_b = if bu >= de {
            bu - self.count
        } else {
            self.at.saturating_sub(1)
        };
        if new_a > new_b {
            return Ok(None);
        }
        Ok(Some((new_a as u16, new_b as u16)))
    }

    /// Map a BIFF8 row range (`CONDFMT` / `CONDFMT12` / `CFEx` / `DV` / `PtgArea*`) with Excel
    /// 16.0 bottom-pinned row-65536 semantics (`r2 == u16::MAX`, e.g. `A20:A65536` or
    /// `$A$20:$A$65536` in real WPS/Excel `.xls` workbooks):
    /// - Whole-column `0..=65535` stays `0..=65535` on insert and on pinned delete.
    /// - Bottom-pinned `r1..=65535` on `InsertRows` shifts `r1` (failing closed if `r1`
    ///   itself overflows `65535`) and keeps `r2 = 65535`.
    /// - On `DeleteRows` with `pin_bottom_on_delete = true` (e.g., Undo/Delete after a saved
    ///   `InsertRows`), `r1..=65535` shifts `r1` and keeps `r2 = 65535` (unless all rows
    ///   through `65535` are deleted).
    /// - Finite `r2 < 65535` and direct `DeleteRows` (`pin_bottom_on_delete = false`) delegate
    ///   to `map_row_range`.
    fn map_row_range_pin_bottom(self, r1: u16, r2: u16) -> Result<Option<(u16, u16)>> {
        let (a, b) = if r1 <= r2 { (r1, r2) } else { (r2, r1) };
        if b == u16::MAX {
            if !self.delete {
                if a == 0 {
                    return Ok(Some((0, u16::MAX)));
                }
                let na = self.map_row(a)?.unwrap();
                return Ok(Some((na, u16::MAX)));
            }
            if self.pin_bottom_on_delete {
                let au = u32::from(a);
                let de = self.del_end();
                if de > MAX_BIFF8_ROW && au >= self.at {
                    return Ok(None);
                }
                let new_a = if au < self.at {
                    au
                } else if au >= de {
                    au - self.count
                } else {
                    self.at
                };
                if new_a > MAX_BIFF8_ROW {
                    return Ok(None);
                }
                return Ok(Some((new_a as u16, u16::MAX)));
            }
        }
        self.map_row_range(r1, r2)
    }

    /// Map a worksheet table (`Feature11`/`Feature12`) row range matching
    /// `structural.rs::adjust_tables_for_row_insert` and `shift_tables`.
    fn map_table_range(
        self,
        r1: u16,
        r2: u16,
        has_header: bool,
        has_totals: bool,
    ) -> Result<(u16, u16)> {
        let au = u32::from(r1);
        let bu = u32::from(r2);
        if !self.delete {
            if self.at <= au {
                let nr1 = au
                    .checked_add(self.count)
                    .filter(|&v| v <= MAX_BIFF8_ROW)
                    .context("插行导致表格起始行超出 65536 上限")?;
                let nr2 = bu
                    .checked_add(self.count)
                    .filter(|&v| v <= MAX_BIFF8_ROW)
                    .context("插行导致表格结束行超出 65536 上限")?;
                Ok((nr1 as u16, nr2 as u16))
            } else if self.at <= bu.saturating_add(u32::from(!has_totals)) {
                let nr2 = bu
                    .checked_add(self.count)
                    .filter(|&v| v <= MAX_BIFF8_ROW)
                    .context("插行导致表格扩展超出 65536 上限")?;
                Ok((r1, nr2 as u16))
            } else {
                Ok((r1, r2))
            }
        } else {
            if has_header && self.contains_deleted(r1) {
                bail!("不能通过 BIFF8 原包删行删除超级表表头行");
            }
            if has_totals && self.contains_deleted(r2) {
                bail!("不能通过 BIFF8 原包删行删除超级表汇总行");
            }
            let Some((nr1, nr2)) = self.map_row_range(r1, r2)? else {
                bail!("不能通过 BIFF8 原包删行删除整张超级表");
            };
            let min_rows = u32::from(has_header) + u32::from(has_totals);
            ensure!(
                u32::from(nr2) - u32::from(nr1) + 1 >= min_rows,
                "删行后超级表行数不足"
            );
            Ok((nr1, nr2))
        }
    }
}

/// Piecewise-linear row map compiled from a sequence of `RowShift` ops on a single worksheet.
///
/// Guarantees exact equivalence with sequential `RowShift::map_row` replay across all 65,536
/// BIFF8 rows (including intermediate deletion and intermediate >65535 overflow detection) in
/// O(log K) per row lookup.
#[derive(Clone, Debug)]
struct CompiledRowMap {
    segments: Vec<RowMapSegment>,
    shifts: Vec<RowShift>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RowSegmentTarget {
    Shifted(i32),
    Deleted(usize),
    Overflow,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RowMapSegment {
    old_start: u16,
    old_end: u16,
    target: RowSegmentTarget,
}

impl CompiledRowMap {
    fn compile(shifts: &[RowShift]) -> Self {
        let mut segments = vec![RowMapSegment {
            old_start: 0,
            old_end: u16::MAX,
            target: RowSegmentTarget::Shifted(0),
        }];
        let mut next = Vec::with_capacity(segments.len() + 4);

        let push_seg = |out: &mut Vec<RowMapSegment>, seg: RowMapSegment| {
            if let Some(last) = out.last_mut()
                && last.target == seg.target
                && u32::from(last.old_end) + 1 == u32::from(seg.old_start)
            {
                last.old_end = seg.old_end;
                return;
            }
            out.push(seg);
        };

        for (step_idx, &sh) in shifts.iter().enumerate() {
            if sh.count == 0 {
                continue;
            }
            next.clear();
            for seg in &segments {
                let RowSegmentTarget::Shifted(delta) = seg.target else {
                    push_seg(&mut next, *seg);
                    continue;
                };
                let cur_start = (i32::from(seg.old_start) + delta) as u32;
                let cur_end = (i32::from(seg.old_end) + delta) as u32;
                if !sh.delete {
                    // Insert `sh.count` rows at `sh.at`.
                    if cur_end < sh.at {
                        push_seg(&mut next, *seg);
                        continue;
                    }
                    // Prefix before `sh.at` stays unchanged.
                    if cur_start < sh.at {
                        let pre_len = sh.at - cur_start;
                        let pre_old_end = (u32::from(seg.old_start) + pre_len - 1) as u16;
                        push_seg(
                            &mut next,
                            RowMapSegment {
                                old_start: seg.old_start,
                                old_end: pre_old_end,
                                target: RowSegmentTarget::Shifted(delta),
                            },
                        );
                    }
                    let rem_cur_start = cur_start.max(sh.at);
                    let rem_old_start = (i64::from(rem_cur_start) - i64::from(delta)) as u16;
                    let max_ok_cur = MAX_BIFF8_ROW.checked_sub(sh.count);
                    match max_ok_cur {
                        Some(max_ok) if rem_cur_start <= max_ok => {
                            let ok_cur_end = cur_end.min(max_ok);
                            let ok_old_end = (i64::from(ok_cur_end) - i64::from(delta)) as u16;
                            push_seg(
                                &mut next,
                                RowMapSegment {
                                    old_start: rem_old_start,
                                    old_end: ok_old_end,
                                    target: RowSegmentTarget::Shifted(delta + sh.count as i32),
                                },
                            );
                            if cur_end > max_ok {
                                push_seg(
                                    &mut next,
                                    RowMapSegment {
                                        old_start: ok_old_end + 1,
                                        old_end: seg.old_end,
                                        target: RowSegmentTarget::Overflow,
                                    },
                                );
                            }
                        }
                        _ => {
                            push_seg(
                                &mut next,
                                RowMapSegment {
                                    old_start: rem_old_start,
                                    old_end: seg.old_end,
                                    target: RowSegmentTarget::Overflow,
                                },
                            );
                        }
                    }
                } else {
                    // Delete `[sh.at .. sh.del_end())`.
                    let de = sh.del_end();
                    if cur_end < sh.at {
                        push_seg(&mut next, *seg);
                        continue;
                    }
                    if cur_start < sh.at {
                        let pre_len = sh.at - cur_start;
                        let pre_old_end = (u32::from(seg.old_start) + pre_len - 1) as u16;
                        push_seg(
                            &mut next,
                            RowMapSegment {
                                old_start: seg.old_start,
                                old_end: pre_old_end,
                                target: RowSegmentTarget::Shifted(delta),
                            },
                        );
                    }
                    let del_cur_start = cur_start.max(sh.at);
                    if del_cur_start < de && del_cur_start <= cur_end {
                        let del_cur_end = cur_end.min(de - 1);
                        let del_old_start = (i64::from(del_cur_start) - i64::from(delta)) as u16;
                        let del_old_end = (i64::from(del_cur_end) - i64::from(delta)) as u16;
                        push_seg(
                            &mut next,
                            RowMapSegment {
                                old_start: del_old_start,
                                old_end: del_old_end,
                                target: RowSegmentTarget::Deleted(step_idx),
                            },
                        );
                    }
                    if cur_end >= de {
                        let suf_cur_start = cur_start.max(de);
                        let suf_old_start = (i64::from(suf_cur_start) - i64::from(delta)) as u16;
                        push_seg(
                            &mut next,
                            RowMapSegment {
                                old_start: suf_old_start,
                                old_end: seg.old_end,
                                target: RowSegmentTarget::Shifted(delta - sh.count as i32),
                            },
                        );
                    }
                }
            }
            std::mem::swap(&mut segments, &mut next);
        }

        Self {
            segments,
            shifts: shifts.to_vec(),
        }
    }

    #[inline]
    fn segment_for(&self, r: u16) -> RowSegmentTarget {
        let idx = self.segments.partition_point(|seg| seg.old_end < r);
        self.segments[idx].target
    }

    #[inline]
    fn map_row(&self, r: u16) -> Result<Option<u16>> {
        match self.segment_for(r) {
            RowSegmentTarget::Shifted(delta) => Ok(Some((i32::from(r) + delta) as u16)),
            RowSegmentTarget::Deleted(_) => Ok(None),
            RowSegmentTarget::Overflow => bail!("插行导致 BIFF8 行号超出 65536 上限"),
        }
    }

    #[inline]
    fn deleted_step(&self, r: u16) -> Option<usize> {
        match self.segment_for(r) {
            RowSegmentTarget::Deleted(step) => Some(step),
            _ => None,
        }
    }

    #[inline]
    fn map_row_range(&self, r1: u16, r2: u16) -> Result<Option<(u16, u16)>> {
        let mut cur = (r1, r2);
        for &sh in &self.shifts {
            let Some(next) = sh.map_row_range(cur.0, cur.1)? else {
                return Ok(None);
            };
            cur = next;
        }
        Ok(Some(cur))
    }

    #[inline]
    fn map_row_range_pin_bottom(&self, r1: u16, r2: u16) -> Result<Option<(u16, u16)>> {
        let mut cur = (r1, r2);
        for &sh in &self.shifts {
            let Some(next) = sh.map_row_range_pin_bottom(cur.0, cur.1)? else {
                return Ok(None);
            };
            cur = next;
        }
        Ok(Some(cur))
    }
}

// ============================================================================
// Globals Context (BOUNDSHEET / SUPBOOK / EXTERNSHEET / NAME / DCONREF)
// ============================================================================

#[derive(Clone, Debug)]
struct BoundSheetEntry {
    name: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExternTargetKind {
    TargetSingleSheet,
    Other,
}

struct GlobalsContext {
    bound_sheets: Vec<BoundSheetEntry>,
    ws_to_bof: Vec<usize>,
    ws_to_stream: Vec<usize>,
    bof_sheet_names: Vec<String>,
    supbooks: Vec<DecodedSupBook>,
    extern_sheets: Vec<DecodedExternSheet>,
    names: Vec<DecodedName>,
    self_supbook_idx: Option<u16>,
}

impl GlobalsContext {
    fn parse(data: &[u8], layout: &WorkbookLayout) -> Result<Self> {
        // Build offset -> stream_order map from WorkbookLayout::substreams.
        let mut offset_to_stream = HashMap::with_capacity(layout.substreams.len());
        for sub in &layout.substreams {
            offset_to_stream.insert(sub.range.start, sub.stream_order);
        }

        let mut bound_sheets = Vec::new();
        let mut ws_to_bof = Vec::new();
        let mut ws_to_stream = Vec::new();
        let mut bof_sheet_names = Vec::new();
        let mut supbooks = Vec::new();
        let mut extern_sheets = Vec::new();
        let mut names = Vec::new();

        let mut p = 0usize;
        while p < layout.globals_end {
            let (_rec_start, id, body_range) = next_rec(data, &mut p)?;
            let body = &data[body_range.clone()];
            match id {
                EOF => break,
                BOUNDSHEET => {
                    ensure!(body.len() >= 8, "BOUNDSHEET 截断");
                    let bof_off = usize::try_from(u32le(body, 0)?)?;
                    let dt = body[5];
                    let cch = usize::from(body[6]);
                    let wide = (body[7] & 1) != 0;
                    let raw = body
                        .get(8..8 + cch * if wide { 2 } else { 1 })
                        .context("BOUNDSHEET 表名截断")?;
                    let name = decode_biff_chars(raw, wide)?;
                    let stream_order = *offset_to_stream
                        .get(&bof_off)
                        .context("BOUNDSHEET 偏移未命中已解析子流")?;
                    let bof_idx = bound_sheets.len();
                    if dt == 0 {
                        ws_to_bof.push(bof_idx);
                        ws_to_stream.push(stream_order);
                    }
                    bof_sheet_names.push(name.clone());
                    bound_sheets.push(BoundSheetEntry { name });
                }
                SUPBOOK => {
                    supbooks.push(parse_supbook(body));
                }
                EXTERNSHEET => {
                    parse_externsheet(body, &mut extern_sheets);
                }
                NAME_REC => {
                    // Consume any trailing CONTINUE records so we stay aligned.
                    let mut payload_owned: Option<Vec<u8>> = None;
                    let mut tail = p;
                    while tail + 4 <= layout.globals_end && u16le(data, tail)? == CONTINUE {
                        let (_, _, cr) = next_rec(data, &mut tail)?;
                        let buf = payload_owned.get_or_insert_with(|| body.to_vec());
                        buf.extend_from_slice(&data[cr]);
                    }
                    p = tail;
                    let slice = payload_owned.as_deref().unwrap_or(body);
                    let dn = parse_name_record(slice).unwrap_or(DecodedName {
                        name: String::new(),
                        is_builtin: false,
                        scope_sheet: 0,
                    });
                    names.push(dn);
                }
                _ => {}
            }
        }

        let self_supbook_idx = supbooks
            .iter()
            .position(|sb| matches!(sb, DecodedSupBook::SelfBook))
            .map(|i| i as u16);

        Ok(Self {
            bound_sheets,
            ws_to_bof,
            ws_to_stream,
            bof_sheet_names,
            supbooks,
            extern_sheets,
            names,
            self_supbook_idx,
        })
    }

    fn classify_ixti(&self, ixti: u16, target_bof_idx: usize) -> ExternTargetKind {
        let Some(xti) = self.extern_sheets.get(usize::from(ixti)) else {
            return ExternTargetKind::Other;
        };
        if !matches!(
            self.supbooks.get(usize::from(xti.supbook)),
            Some(DecodedSupBook::SelfBook)
        ) {
            return ExternTargetKind::Other;
        }
        if xti.first_sheet < 0 || xti.last_sheet < 0 {
            return ExternTargetKind::Other;
        }
        let f = xti.first_sheet as usize;
        let l = xti.last_sheet as usize;
        // Excel/WPS/CELLAN (`refs.rs:shift_applies`) only shift single-sheet 3D refs targeting
        // `target_bof_idx`; multi-sheet 3D spans like `Sheet1:Sheet3!B2` stay fixed on single-sheet edits.
        if f == target_bof_idx && l == target_bof_idx {
            ExternTargetKind::TargetSingleSheet
        } else {
            ExternTargetKind::Other
        }
    }

    /// Build seeded `Externs`, `NameSpace`, and external `BookSheets` matching exact on-disk
    /// `EXTERNSHEET` and 1-based `NAME` indices for compiling new standalone formulas on `cur_bof_idx`.
    fn build_compile_seed(
        &self,
        cur_bof_idx: usize,
    ) -> (Externs, NameSpace, Vec<BookSheets>, usize) {
        let mut externs = Externs::default();
        let mut books: Vec<BookSheets> = Vec::new();
        let mut ext_sup_to_book_sup: HashMap<u16, u16> = HashMap::new();
        for (si, sb) in self.supbooks.iter().enumerate() {
            if let DecodedSupBook::External { file, sheets } = sb {
                let bsup = externs.book(file, sheets.clone());
                books.push(BookSheets {
                    file: file.clone(),
                    sheets: sheets.clone(),
                });
                ext_sup_to_book_sup.insert(si as u16, bsup);
            }
        }
        for (k, xti) in self.extern_sheets.iter().enumerate() {
            let mapped = if Some(xti.supbook) == self.self_supbook_idx
                && xti.first_sheet >= 0
                && xti.last_sheet >= 0
            {
                (0u16, xti.first_sheet as u16, xti.last_sheet as u16)
            } else if let Some(&bsup) = ext_sup_to_book_sup.get(&xti.supbook)
                && xti.first_sheet >= 0
                && xti.last_sheet >= 0
            {
                (bsup, xti.first_sheet as u16, xti.last_sheet as u16)
            } else {
                (0xFFFEu16, k as u16, 0xFFFEu16)
            };
            let prev_len = externs.entries.len();
            let _ = externs.add(mapped.0, mapped.1, mapped.2);
            if externs.entries.len() == prev_len {
                // Preserve exact 1-to-1 ixti slot alignment even if on-disk EXTERNSHEET has duplicates.
                let _ = externs.add(0xFFFDu16, k as u16, 0xFFFDu16);
            }
        }
        let orig_externs_len = externs.entries.len();

        // Populate NameSpace preserving exact 1-based NAME indices.
        // Sheet-scoped names for `cur_bof_idx` shadow workbook-scoped names of the same name;
        // names scoped to other sheets keep their 1-based slot under an unreachable sentinel key.
        let cur_scope = (cur_bof_idx + 1) as u16;
        let sheet_local_names: HashSet<String> = self
            .names
            .iter()
            .filter(|dn| !dn.is_builtin && !dn.name.is_empty() && dn.scope_sheet == cur_scope)
            .map(|dn| dn.name.to_lowercase())
            .collect();
        let mut names = NameSpace::default();
        for (idx, dn) in self.names.iter().enumerate() {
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

        (externs, names, books, orig_externs_len)
    }
}

// ============================================================================
// BIFF8 RPN Token Shifting & SHRFMLA Materialization
// ============================================================================

/// Byte length of the next BIFF8 RPN token in `rgce` (strict MS-XLS §2.5.198).
fn ptg_token_len(rgce: &[u8]) -> Result<usize> {
    let &ptg = rgce.first().context("RPN 记号流为空")?;
    let need = match ptg {
        0x01 | 0x02 => 5, // PtgExp, PtgTbl
        0x03..=0x16 => 1, // binary/unary ops, PtgParen, PtgMissArg
        0x17 => {
            // PtgStr: ptg(1) + cch(1) + fHighByte(1) + chars
            let cch = usize::from(*rgce.get(1).context("PtgStr 截断")?);
            let flags = *rgce.get(2).context("PtgStr 标志截断")?;
            ensure!(flags <= 1, "PtgStr 标志位无效: 0x{flags:02X}");
            3 + cch * (1 + usize::from(flags))
        }
        0x18 => {
            // PtgExtend (PtgList / PtgSxName)
            let etpg = *rgce.get(1).context("PtgExtend 截断")?;
            match etpg {
                0x19 => 13, // PtgList
                0x1D => 5,  // PtgSxName
                other => bail!("BIFF8 结构化改写暂不支持 PtgExtend(0x{other:02X})"),
            }
        }
        0x19 => {
            // PtgAttr: ptg(1) + grbit(1) + wAttr(2) [+ jump table if bitAttrChoose]
            let grbit = *rgce.get(1).context("PtgAttr 截断")?;
            let w_attr = usize::from(u16le(rgce, 2)?);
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

/// Skip one `PtgExtraArray` entry in `rgcb`, advancing `pos`.
fn skip_ptg_extra_array(rgcb: &[u8], pos: &mut usize) -> Result<()> {
    let cols_m1 = *rgcb.get(*pos).context("PtgExtraArray 列数截断")?;
    let rows_m1 = u16le(rgcb, *pos + 1)?;
    *pos += 3;
    let total = (usize::from(cols_m1) + 1) * (usize::from(rows_m1) + 1);
    for _ in 0..total {
        let tag = *rgcb.get(*pos).context("PtgExtraArray 元素截断")?;
        *pos += 1;
        match tag {
            0x00 | 0x01 | 0x04 | 0x10 => {
                ensure!(*pos + 8 <= rgcb.len(), "PtgExtraArray 固定元素截断");
                *pos += 8;
            }
            0x02 => {
                let cch = usize::from(u16le(rgcb, *pos)?);
                let flags = *rgcb.get(*pos + 2).context("PtgExtraArray 字符串标志截断")?;
                let wide = (flags & 1) != 0;
                let has_ext = (flags & 4) != 0;
                let has_rich = (flags & 8) != 0;
                let mut at = *pos + 3;
                let runs = if has_rich {
                    let n = usize::from(u16le(rgcb, at)?);
                    at += 2;
                    n
                } else {
                    0
                };
                let ext = if has_ext {
                    let n = u32le(rgcb, at)? as usize;
                    at += 4;
                    n
                } else {
                    0
                };
                at += cch * if wide { 2 } else { 1 } + runs * 4 + ext;
                ensure!(at <= rgcb.len(), "PtgExtraArray 字符串越界");
                *pos = at;
            }
            other => bail!("PtgExtraArray 未知元素类型 0x{other:02X}"),
        }
    }
    Ok(())
}

/// Relative-row anchoring strategy for `shift_rgce_in_place_with_mode`.
#[derive(Clone, Copy, Debug)]
enum RelAnchorMode {
    /// Standard cell/NAME/BRAI/CFVO formula: `PtgRef`/`PtgArea` hold absolute rows.
    None,
    /// Classic `CF`/`DV` formula: `PtgRef`/`PtgArea` hold absolute rows; `PtgRefN`/`PtgAreaN`
    /// with `rowRelative=1` hold offsets relative to `(old_r, new_r)`.
    RefNOnly { old_r: u16, new_r: u16 },
    /// `CF12` (`CFParsedFormulaNoCCE`/`CFParsedFormula`): both `PtgRefN`/`PtgAreaN` and
    /// WPS-emitted `PtgRef`/`PtgArea` with `rowRelative=1` hold offsets relative to
    /// `(old_r, new_r)`. Absolute rows (`rowRelative=0`) shift as absolute coordinates.
    Cf12Relative { old_r: u16, new_r: u16 },
}

/// Shift BIFF8 RPN `rgce` (and optional trailing `rgcb` `PtgExtraMem`) in-place.
///
/// - `own_sheet_is_target`: whether 2D tokens (`PtgRef`, `PtgArea`, `PtgRefN`, `PtgAreaN`)
///   belong to the shifted sheet.
/// - `rel_anchor`: `Some((old_anchor_row, new_anchor_row))` for `CF`/`DV` formulas whose
///   `PtgRefN`/`PtgAreaN` relative row offsets are anchored at the rule's top-left cell.
///   Returns `Ok(true)` iff at least one byte was modified.
fn shift_rgce_in_place(
    rgce: &mut [u8],
    rgcb: Option<&mut [u8]>,
    globals: &GlobalsContext,
    target_bof_idx: usize,
    shift: RowShift,
    own_sheet_is_target: bool,
    rel_anchor: Option<(u16, u16)>,
) -> Result<bool> {
    let mode = match rel_anchor {
        Some((old_r, new_r)) => RelAnchorMode::RefNOnly { old_r, new_r },
        None => RelAnchorMode::None,
    };
    shift_rgce_in_place_with_mode(
        rgce,
        rgcb,
        globals,
        target_bof_idx,
        shift,
        own_sheet_is_target,
        mode,
    )
}

fn shift_rgce_in_place_with_mode(
    rgce: &mut [u8],
    mut rgcb: Option<&mut [u8]>,
    globals: &GlobalsContext,
    target_bof_idx: usize,
    shift: RowShift,
    own_sheet_is_target: bool,
    rel_anchor: RelAnchorMode,
) -> Result<bool> {
    let mut i = 0usize;
    let mut rgcb_pos = 0usize;
    let mut changed = false;

    while i < rgce.len() {
        let len = ptg_token_len(&rgce[i..])?;
        let tok = &mut rgce[i..i + len];
        let ptg = tok[0];
        if ptg == 0x18 {
            if own_sheet_is_target {
                bail!("目标工作表公式含 PtgExtend（结构化引用或透视名称），不支持二进制行位移");
            }
            i += len;
            continue;
        }
        if (0x20..=0x7F).contains(&ptg) {
            let class_bits = ptg & 0x60;
            let base = (ptg & 0x1F) | 0x20;
            match base {
                0x20 => {
                    // PtgArray consumes PtgExtraArray in rgcb
                    if let Some(ref mut cb) = rgcb {
                        skip_ptg_extra_array(cb, &mut rgcb_pos)?;
                    }
                }
                0x26 => {
                    // PtgMemArea consumes PtgExtraMem (cref: u16 + cref * Ref8U) in rgcb
                    if let Some(ref mut cb) = rgcb {
                        let cref = usize::from(u16le(cb, rgcb_pos)?);
                        let end = rgcb_pos + 2 + cref * 8;
                        ensure!(end <= cb.len(), "PtgExtraMem 截断");
                        if own_sheet_is_target {
                            for k in 0..cref {
                                let at = rgcb_pos + 2 + k * 8;
                                let r1 = u16le(cb, at)?;
                                let r2 = u16le(cb, at + 2)?;
                                match shift.map_row_range(r1, r2)? {
                                    Some((nr1, nr2)) => {
                                        if (nr1, nr2) != (r1, r2) {
                                            write_u16le(cb, at, nr1);
                                            write_u16le(cb, at + 2, nr2);
                                            changed = true;
                                        }
                                    }
                                    None => {
                                        bail!("PtgMemArea 缓存区域在删行后被清空");
                                    }
                                }
                            }
                        }
                        rgcb_pos = end;
                    }
                }
                0x24 if own_sheet_is_target => {
                    // PtgRef: op(1), rw(2), col_word(2)
                    let rw = u16le(tok, 1)?;
                    let cw = u16le(tok, 3)?;
                    let row_rel = (cw & 0x8000) != 0;
                    if row_rel
                        && let RelAnchorMode::Cf12Relative { old_r, new_r } = rel_anchor
                    {
                        let old_t = old_r.wrapping_add(rw);
                        match shift.map_row(old_t)? {
                            Some(new_t) => {
                                let new_dr = new_t.wrapping_sub(new_r);
                                if new_dr != rw {
                                    write_u16le(tok, 1, new_dr);
                                    changed = true;
                                }
                            }
                            None => {
                                // Convert to PtgRefErr (same 5 bytes)
                                tok[0] = class_bits | 0x0A;
                                tok[1..5].fill(0);
                                changed = true;
                            }
                        }
                    } else {
                        match shift.map_row(rw)? {
                            Some(nrw) => {
                                if nrw != rw {
                                    write_u16le(tok, 1, nrw);
                                    changed = true;
                                }
                            }
                            None => {
                                // Convert to PtgRefErr (same 5 bytes)
                                tok[0] = class_bits | 0x0A;
                                tok[1..5].fill(0);
                                changed = true;
                            }
                        }
                    }
                }
                0x25 if own_sheet_is_target => {
                    // PtgArea: op(1), r1(2), r2(2), c1_w(2), c2_w(2)
                    let r1 = u16le(tok, 1)?;
                    let r2 = u16le(tok, 3)?;
                    let c1_w = u16le(tok, 5)?;
                    let c2_w = u16le(tok, 7)?;
                    let r1_rel = (c1_w & 0x8000) != 0;
                    let r2_rel = (c2_w & 0x8000) != 0;
                    if (r1_rel || r2_rel)
                        && let RelAnchorMode::Cf12Relative { old_r, new_r } = rel_anchor
                    {
                        let old_t1 = if r1_rel { old_r.wrapping_add(r1) } else { r1 };
                        let old_t2 = if r2_rel { old_r.wrapping_add(r2) } else { r2 };
                        match shift.map_row_range_pin_bottom(old_t1, old_t2)? {
                            Some((nt1, nt2)) => {
                                let nr1 = if r1_rel { nt1.wrapping_sub(new_r) } else { nt1 };
                                let nr2 = if r2_rel { nt2.wrapping_sub(new_r) } else { nt2 };
                                if (nr1, nr2) != (r1, r2) {
                                    write_u16le(tok, 1, nr1);
                                    write_u16le(tok, 3, nr2);
                                    changed = true;
                                }
                            }
                            None => {
                                // Convert to PtgAreaErr (same 9 bytes)
                                tok[0] = class_bits | 0x0B;
                                tok[1..9].fill(0);
                                changed = true;
                            }
                        }
                    } else {
                        match shift.map_row_range_pin_bottom(r1, r2)? {
                            Some((nr1, nr2)) => {
                                if (nr1, nr2) != (r1, r2) {
                                    write_u16le(tok, 1, nr1);
                                    write_u16le(tok, 3, nr2);
                                    changed = true;
                                }
                            }
                            None => {
                                // Convert to PtgAreaErr (same 9 bytes)
                                tok[0] = class_bits | 0x0B;
                                tok[1..9].fill(0);
                                changed = true;
                            }
                        }
                    }
                }
                0x2C if own_sheet_is_target => {
                    // PtgRefN: op(1), rw(2), col_word(2)
                    let rw = u16le(tok, 1)?;
                    let cw = u16le(tok, 3)?;
                    let row_rel = (cw & 0x8000) != 0;
                    if !row_rel {
                        match shift.map_row(rw)? {
                            Some(nrw) => {
                                if nrw != rw {
                                    write_u16le(tok, 1, nrw);
                                    changed = true;
                                }
                            }
                            None => {
                                tok[0] = class_bits | 0x0A;
                                tok[1..5].fill(0);
                                changed = true;
                            }
                        }
                    } else if let RelAnchorMode::RefNOnly { old_r, new_r }
                    | RelAnchorMode::Cf12Relative { old_r, new_r } = rel_anchor
                    {
                        let old_t = old_r.wrapping_add(rw);
                        match shift.map_row(old_t)? {
                            Some(new_t) => {
                                let new_dr = new_t.wrapping_sub(new_r);
                                if new_dr != rw {
                                    write_u16le(tok, 1, new_dr);
                                    changed = true;
                                }
                            }
                            None => {
                                tok[0] = class_bits | 0x0A;
                                tok[1..5].fill(0);
                                changed = true;
                            }
                        }
                    }
                }
                0x2D if own_sheet_is_target => {
                    // PtgAreaN: op(1), r1(2), r2(2), c1_w(2), c2_w(2)
                    let r1 = u16le(tok, 1)?;
                    let r2 = u16le(tok, 3)?;
                    let c1_w = u16le(tok, 5)?;
                    let c2_w = u16le(tok, 7)?;
                    let r1_rel = (c1_w & 0x8000) != 0;
                    let r2_rel = (c2_w & 0x8000) != 0;
                    if !r1_rel && !r2_rel {
                        match shift.map_row_range_pin_bottom(r1, r2)? {
                            Some((nr1, nr2)) => {
                                if (nr1, nr2) != (r1, r2) {
                                    write_u16le(tok, 1, nr1);
                                    write_u16le(tok, 3, nr2);
                                    changed = true;
                                }
                            }
                            None => {
                                tok[0] = class_bits | 0x0B;
                                tok[1..9].fill(0);
                                changed = true;
                            }
                        }
                    } else if let RelAnchorMode::RefNOnly { old_r, new_r }
                    | RelAnchorMode::Cf12Relative { old_r, new_r } = rel_anchor
                    {
                        let old_t1 = if r1_rel { old_r.wrapping_add(r1) } else { r1 };
                        let old_t2 = if r2_rel { old_r.wrapping_add(r2) } else { r2 };
                        match shift.map_row_range_pin_bottom(old_t1, old_t2)? {
                            Some((nt1, nt2)) => {
                                let nr1 = if r1_rel { nt1.wrapping_sub(new_r) } else { nt1 };
                                let nr2 = if r2_rel { nt2.wrapping_sub(new_r) } else { nt2 };
                                if (nr1, nr2) != (r1, r2) {
                                    write_u16le(tok, 1, nr1);
                                    write_u16le(tok, 3, nr2);
                                    changed = true;
                                }
                            }
                            None => {
                                tok[0] = class_bits | 0x0B;
                                tok[1..9].fill(0);
                                changed = true;
                            }
                        }
                    }
                }
                0x3A => {
                    // PtgRef3d: op(1), ixti(2), rw(2), col_word(2)
                    let ixti = u16le(tok, 1)?;
                    match globals.classify_ixti(ixti, target_bof_idx) {
                        ExternTargetKind::TargetSingleSheet => {
                            let rw = u16le(tok, 3)?;
                            match shift.map_row(rw)? {
                                Some(nrw) => {
                                    if nrw != rw {
                                        write_u16le(tok, 3, nrw);
                                        changed = true;
                                    }
                                }
                                None => {
                                    // Convert to PtgRefErr3d (same 7 bytes; keep ixti)
                                    tok[0] = class_bits | 0x1C;
                                    tok[3..7].fill(0);
                                    changed = true;
                                }
                            }
                        }
                        ExternTargetKind::Other => {}
                    }
                }
                0x3B => {
                    // PtgArea3d: op(1), ixti(2), r1(2), r2(2), c1_w(2), c2_w(2)
                    let ixti = u16le(tok, 1)?;
                    match globals.classify_ixti(ixti, target_bof_idx) {
                        ExternTargetKind::TargetSingleSheet => {
                            let r1 = u16le(tok, 3)?;
                            let r2 = u16le(tok, 5)?;
                            match shift.map_row_range_pin_bottom(r1, r2)? {
                                Some((nr1, nr2)) => {
                                    if (nr1, nr2) != (r1, r2) {
                                        write_u16le(tok, 3, nr1);
                                        write_u16le(tok, 5, nr2);
                                        changed = true;
                                    }
                                }
                                None => {
                                    // Convert to PtgAreaErr3d (same 11 bytes; keep ixti)
                                    tok[0] = class_bits | 0x1D;
                                    tok[3..11].fill(0);
                                    changed = true;
                                }
                            }
                        }
                        ExternTargetKind::Other => {}
                    }
                }
                _ => {}
            }
        }
        i += len;
    }
    Ok(changed)
}

/// Single-pass RPN token shifter applying a coalesced `CompiledRowMap` across all ops targeting
/// `target_bof_idx` (for `RelAnchorMode::None` formulas: standalone `FORMULA`, `ARRAY`, `NAME`,
/// `BRAI`, and non-target `SHRFMLA`/`CF`/`CF12`/`DV`).
fn shift_rgce_in_place_seq(
    rgce: &mut [u8],
    mut rgcb: Option<&mut [u8]>,
    globals: &GlobalsContext,
    target_bof_idx: usize,
    row_map: &CompiledRowMap,
    own_sheet_is_target: bool,
) -> Result<bool> {
    if row_map.shifts.len() == 1 {
        return shift_rgce_in_place(
            rgce,
            rgcb,
            globals,
            target_bof_idx,
            row_map.shifts[0],
            own_sheet_is_target,
            None,
        );
    }
    let mut i = 0usize;
    let mut rgcb_pos = 0usize;
    let mut changed = false;

    while i < rgce.len() {
        let len = ptg_token_len(&rgce[i..])?;
        let tok = &mut rgce[i..i + len];
        let ptg = tok[0];
        if ptg == 0x18 {
            if own_sheet_is_target {
                bail!("目标工作表公式含 PtgExtend（结构化引用或透视名称），不支持二进制行位移");
            }
            i += len;
            continue;
        }
        if (0x20..=0x7F).contains(&ptg) {
            let class_bits = ptg & 0x60;
            let base = (ptg & 0x1F) | 0x20;
            match base {
                0x20 => {
                    if let Some(ref mut cb) = rgcb {
                        skip_ptg_extra_array(cb, &mut rgcb_pos)?;
                    }
                }
                0x26 => {
                    if let Some(ref mut cb) = rgcb {
                        let cref = usize::from(u16le(cb, rgcb_pos)?);
                        let end = rgcb_pos + 2 + cref * 8;
                        ensure!(end <= cb.len(), "PtgExtraMem 截断");
                        if own_sheet_is_target {
                            for k in 0..cref {
                                let at = rgcb_pos + 2 + k * 8;
                                let r1 = u16le(cb, at)?;
                                let r2 = u16le(cb, at + 2)?;
                                match row_map.map_row_range(r1, r2)? {
                                    Some((nr1, nr2)) => {
                                        if (nr1, nr2) != (r1, r2) {
                                            write_u16le(cb, at, nr1);
                                            write_u16le(cb, at + 2, nr2);
                                            changed = true;
                                        }
                                    }
                                    None => {
                                        bail!("PtgMemArea 缓存区域在删行后被清空");
                                    }
                                }
                            }
                        }
                        rgcb_pos = end;
                    }
                }
                0x24 if own_sheet_is_target => {
                    let rw = u16le(tok, 1)?;
                    match row_map.map_row(rw)? {
                        Some(nrw) => {
                            if nrw != rw {
                                write_u16le(tok, 1, nrw);
                                changed = true;
                            }
                        }
                        None => {
                            tok[0] = class_bits | 0x0A;
                            tok[1..5].fill(0);
                            changed = true;
                        }
                    }
                }
                0x25 if own_sheet_is_target => {
                    let r1 = u16le(tok, 1)?;
                    let r2 = u16le(tok, 3)?;
                    match row_map.map_row_range_pin_bottom(r1, r2)? {
                        Some((nr1, nr2)) => {
                            if (nr1, nr2) != (r1, r2) {
                                write_u16le(tok, 1, nr1);
                                write_u16le(tok, 3, nr2);
                                changed = true;
                            }
                        }
                        None => {
                            tok[0] = class_bits | 0x0B;
                            tok[1..9].fill(0);
                            changed = true;
                        }
                    }
                }
                0x2C if own_sheet_is_target => {
                    let rw = u16le(tok, 1)?;
                    let cw = u16le(tok, 3)?;
                    let row_rel = (cw & 0x8000) != 0;
                    if !row_rel {
                        match row_map.map_row(rw)? {
                            Some(nrw) => {
                                if nrw != rw {
                                    write_u16le(tok, 1, nrw);
                                    changed = true;
                                }
                            }
                            None => {
                                tok[0] = class_bits | 0x0A;
                                tok[1..5].fill(0);
                                changed = true;
                            }
                        }
                    }
                }
                0x2D if own_sheet_is_target => {
                    let r1 = u16le(tok, 1)?;
                    let r2 = u16le(tok, 3)?;
                    let c1_w = u16le(tok, 5)?;
                    let c2_w = u16le(tok, 7)?;
                    let r1_rel = (c1_w & 0x8000) != 0;
                    let r2_rel = (c2_w & 0x8000) != 0;
                    if !r1_rel && !r2_rel {
                        match row_map.map_row_range_pin_bottom(r1, r2)? {
                            Some((nr1, nr2)) => {
                                if (nr1, nr2) != (r1, r2) {
                                    write_u16le(tok, 1, nr1);
                                    write_u16le(tok, 3, nr2);
                                    changed = true;
                                }
                            }
                            None => {
                                tok[0] = class_bits | 0x0B;
                                tok[1..9].fill(0);
                                changed = true;
                            }
                        }
                    }
                }
                0x3A => {
                    let ixti = u16le(tok, 1)?;
                    match globals.classify_ixti(ixti, target_bof_idx) {
                        ExternTargetKind::TargetSingleSheet => {
                            let rw = u16le(tok, 3)?;
                            match row_map.map_row(rw)? {
                                Some(nrw) => {
                                    if nrw != rw {
                                        write_u16le(tok, 3, nrw);
                                        changed = true;
                                    }
                                }
                                None => {
                                    tok[0] = class_bits | 0x1C;
                                    tok[3..7].fill(0);
                                    changed = true;
                                }
                            }
                        }
                        ExternTargetKind::Other => {}
                    }
                }
                0x3B => {
                    let ixti = u16le(tok, 1)?;
                    match globals.classify_ixti(ixti, target_bof_idx) {
                        ExternTargetKind::TargetSingleSheet => {
                            let r1 = u16le(tok, 3)?;
                            let r2 = u16le(tok, 5)?;
                            match row_map.map_row_range_pin_bottom(r1, r2)? {
                                Some((nr1, nr2)) => {
                                    if (nr1, nr2) != (r1, r2) {
                                        write_u16le(tok, 3, nr1);
                                        write_u16le(tok, 5, nr2);
                                        changed = true;
                                    }
                                }
                                None => {
                                    tok[0] = class_bits | 0x1D;
                                    tok[3..11].fill(0);
                                    changed = true;
                                }
                            }
                        }
                        ExternTargetKind::Other => {}
                    }
                }
                _ => {}
            }
        }
        i += len;
    }
    Ok(changed)
}

/// Attempt to shift a `SHRFMLA` `rgce` uniformly across all surviving cells
/// `group_cells: &[(old_r, new_r, col)]`.
///
/// Returns `Ok(Some((new_rgce, new_rgcb)))` if every cell in `group_cells` shares the exact same
/// shifted `rgce` (and no `#REF!` or origin mismatch occurs); returns `Ok(None)` when the
/// caller should materialize each surviving cell into a standalone `FORMULA` record instead.
fn try_shift_shrfmla_uniform(
    orig_rgce: &[u8],
    orig_rgcb: &[u8],
    orig_origin: (u16, u16),
    new_origin_old_coords: (u16, u16),
    group_cells: &[(u16, u16, u16)],
    globals: &GlobalsContext,
    target_bof_idx: usize,
    shift: RowShift,
) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
    if group_cells.len() < 2 {
        return Ok(None);
    }
    let mut rgce = orig_rgce.to_vec();
    let rgcb = orig_rgcb.to_vec();
    let origin_moved = orig_origin != new_origin_old_coords;

    let mut i = 0usize;
    let mut rgcb_pos = 0usize;
    while i < rgce.len() {
        let len = ptg_token_len(&rgce[i..])?;
        let tok = &mut rgce[i..i + len];
        let ptg = tok[0];
        if ptg == 0x18 {
            bail!("目标工作表共享公式含 PtgExtend，不支持二进制插删行");
        }
        if (0x20..=0x7F).contains(&ptg) {
            let base = (ptg & 0x1F) | 0x20;
            match base {
                0x20 => {
                    skip_ptg_extra_array(&rgcb, &mut rgcb_pos)?;
                }
                0x26 => {
                    // PtgMemArea inside SHRFMLA: unshare so each cell gets clean standalone evaluation.
                    return Ok(None);
                }
                0x24 => {
                    let rw = u16le(tok, 1)?;
                    let cw = u16le(tok, 3)?;
                    if (cw & 0xC000) != 0 && origin_moved {
                        return Ok(None);
                    }
                    if (cw & 0x8000) != 0 {
                        // Relative non-N PtgRef inside SHRFMLA: check uniformity across all cells.
                        let mut common_base: Option<u16> = None;
                        for &(old_r, new_r, _c) in group_cells {
                            let old_t = rw.wrapping_add(old_r.wrapping_sub(orig_origin.0));
                            let Some(new_t) = shift.map_row(old_t)? else {
                                return Ok(None);
                            };
                            let base_val = new_t.wrapping_sub(new_r.wrapping_sub(group_cells[0].1));
                            if let Some(prev) = common_base {
                                if prev != base_val {
                                    return Ok(None);
                                }
                            } else {
                                common_base = Some(base_val);
                            }
                        }
                        if let Some(v) = common_base {
                            write_u16le(tok, 1, v);
                        }
                    } else {
                        let Some(nrw) = shift.map_row(rw)? else {
                            return Ok(None);
                        };
                        write_u16le(tok, 1, nrw);
                    }
                }
                0x25 => {
                    let r1 = u16le(tok, 1)?;
                    let r2 = u16le(tok, 3)?;
                    let c1_w = u16le(tok, 5)?;
                    let c2_w = u16le(tok, 7)?;
                    if ((c1_w | c2_w) & 0xC000) != 0 {
                        return Ok(None);
                    }
                    let Some((nr1, nr2)) = shift.map_row_range(r1, r2)? else {
                        return Ok(None);
                    };
                    write_u16le(tok, 1, nr1);
                    write_u16le(tok, 3, nr2);
                }
                0x2C => {
                    // PtgRefN
                    let rw = u16le(tok, 1)?;
                    let cw = u16le(tok, 3)?;
                    let row_rel = (cw & 0x8000) != 0;
                    if !row_rel {
                        let Some(nrw) = shift.map_row(rw)? else {
                            return Ok(None);
                        };
                        write_u16le(tok, 1, nrw);
                    } else {
                        let mut common_dr: Option<u16> = None;
                        for &(old_r, new_r, _c) in group_cells {
                            let old_t = old_r.wrapping_add(rw);
                            let Some(new_t) = shift.map_row(old_t)? else {
                                return Ok(None);
                            };
                            let new_dr = new_t.wrapping_sub(new_r);
                            if let Some(prev) = common_dr {
                                if prev != new_dr {
                                    return Ok(None);
                                }
                            } else {
                                common_dr = Some(new_dr);
                            }
                        }
                        if let Some(dr) = common_dr {
                            write_u16le(tok, 1, dr);
                        }
                    }
                }
                0x2D => {
                    // PtgAreaN
                    let r1 = u16le(tok, 1)?;
                    let r2 = u16le(tok, 3)?;
                    let c1_w = u16le(tok, 5)?;
                    let c2_w = u16le(tok, 7)?;
                    let r1_rel = (c1_w & 0x8000) != 0;
                    let r2_rel = (c2_w & 0x8000) != 0;
                    if !r1_rel && !r2_rel {
                        let Some((nr1, nr2)) = shift.map_row_range(r1, r2)? else {
                            return Ok(None);
                        };
                        write_u16le(tok, 1, nr1);
                        write_u16le(tok, 3, nr2);
                    } else {
                        let mut common_pair: Option<(u16, u16)> = None;
                        for &(old_r, new_r, _c) in group_cells {
                            let ot1 = if r1_rel { old_r.wrapping_add(r1) } else { r1 };
                            let ot2 = if r2_rel { old_r.wrapping_add(r2) } else { r2 };
                            let Some((nt1, nt2)) = shift.map_row_range(ot1, ot2)? else {
                                return Ok(None);
                            };
                            let nr1 = if r1_rel { nt1.wrapping_sub(new_r) } else { nt1 };
                            let nr2 = if r2_rel { nt2.wrapping_sub(new_r) } else { nt2 };
                            if let Some(prev) = common_pair {
                                if prev != (nr1, nr2) {
                                    return Ok(None);
                                }
                            } else {
                                common_pair = Some((nr1, nr2));
                            }
                        }
                        if let Some((nr1, nr2)) = common_pair {
                            write_u16le(tok, 1, nr1);
                            write_u16le(tok, 3, nr2);
                        }
                    }
                }
                0x3A => {
                    let ixti = u16le(tok, 1)?;
                    let cw = u16le(tok, 5)?;
                    if (cw & 0xC000) != 0 && origin_moved {
                        return Ok(None);
                    }
                    match globals.classify_ixti(ixti, target_bof_idx) {
                        ExternTargetKind::TargetSingleSheet => {
                            if (cw & 0x8000) != 0 {
                                return Ok(None);
                            }
                            let rw = u16le(tok, 3)?;
                            let Some(nrw) = shift.map_row(rw)? else {
                                return Ok(None);
                            };
                            write_u16le(tok, 3, nrw);
                        }
                        ExternTargetKind::Other => {}
                    }
                }
                0x3B => {
                    let ixti = u16le(tok, 1)?;
                    let c1_w = u16le(tok, 7)?;
                    let c2_w = u16le(tok, 9)?;
                    if ((c1_w | c2_w) & 0xC000) != 0 && origin_moved {
                        return Ok(None);
                    }
                    match globals.classify_ixti(ixti, target_bof_idx) {
                        ExternTargetKind::TargetSingleSheet => {
                            if ((c1_w | c2_w) & 0x8000) != 0 {
                                return Ok(None);
                            }
                            let r1 = u16le(tok, 3)?;
                            let r2 = u16le(tok, 5)?;
                            let Some((nr1, nr2)) = shift.map_row_range(r1, r2)? else {
                                return Ok(None);
                            };
                            write_u16le(tok, 3, nr1);
                            write_u16le(tok, 5, nr2);
                        }
                        ExternTargetKind::Other => {}
                    }
                }
                _ => {}
            }
        }
        i += len;
    }

    Ok(Some((rgce, rgcb)))
}

/// Materialize a `SHRFMLA` `rgce` into a concrete standalone `FORMULA` `rgce` for cell
/// `(cell_r, cell_c)` (in pre-shift coordinates), then optionally apply `shift`.
fn materialize_shrfmla_for_cell(
    orig_rgce: &[u8],
    orig_rgcb: &[u8],
    orig_origin: (u16, u16),
    cell_old: (u16, u16),
    globals: &GlobalsContext,
    target_bof_idx: usize,
    shift: Option<RowShift>,
) -> Result<(Vec<u8>, Vec<u8>)> {
    let mut rgce = orig_rgce.to_vec();
    let mut rgcb = orig_rgcb.to_vec();
    let dr_origin = cell_old.0.wrapping_sub(orig_origin.0);
    let dc_origin = (cell_old.1 as u8).wrapping_sub(orig_origin.1 as u8);

    let mut i = 0usize;
    while i < rgce.len() {
        let len = ptg_token_len(&rgce[i..])?;
        let tok = &mut rgce[i..i + len];
        let ptg = tok[0];
        if (0x20..=0x7F).contains(&ptg) {
            let class_bits = ptg & 0x60;
            let base = (ptg & 0x1F) | 0x20;
            match base {
                0x2C => {
                    // PtgRefN -> PtgRef (exact same 5 bytes!)
                    let rw = u16le(tok, 1)?;
                    let cw = u16le(tok, 3)?;
                    let col_rel = (cw & 0x4000) != 0;
                    let row_rel = (cw & 0x8000) != 0;
                    let abs_r = if row_rel { cell_old.0.wrapping_add(rw) } else { rw };
                    let abs_c = if col_rel {
                        u16::from((cell_old.1 as u8).wrapping_add(cw as u8))
                    } else {
                        cw & 0x00FF
                    };
                    tok[0] = class_bits | 0x04; // PtgRef
                    write_u16le(tok, 1, abs_r);
                    write_u16le(tok, 3, (cw & 0xC000) | abs_c);
                }
                0x2D => {
                    // PtgAreaN -> PtgArea (exact same 9 bytes!)
                    let r1 = u16le(tok, 1)?;
                    let r2 = u16le(tok, 3)?;
                    let c1_w = u16le(tok, 5)?;
                    let c2_w = u16le(tok, 7)?;
                    let ar1 = if (c1_w & 0x8000) != 0 { cell_old.0.wrapping_add(r1) } else { r1 };
                    let ar2 = if (c2_w & 0x8000) != 0 { cell_old.0.wrapping_add(r2) } else { r2 };
                    let ac1 = if (c1_w & 0x4000) != 0 {
                        u16::from((cell_old.1 as u8).wrapping_add(c1_w as u8))
                    } else {
                        c1_w & 0x00FF
                    };
                    let ac2 = if (c2_w & 0x4000) != 0 {
                        u16::from((cell_old.1 as u8).wrapping_add(c2_w as u8))
                    } else {
                        c2_w & 0x00FF
                    };
                    tok[0] = class_bits | 0x05; // PtgArea
                    write_u16le(tok, 1, ar1);
                    write_u16le(tok, 3, ar2);
                    write_u16le(tok, 5, (c1_w & 0xC000) | ac1);
                    write_u16le(tok, 7, (c2_w & 0xC000) | ac2);
                }
                0x24 => {
                    let rw = u16le(tok, 1)?;
                    let cw = u16le(tok, 3)?;
                    let abs_r = if (cw & 0x8000) != 0 { rw.wrapping_add(dr_origin) } else { rw };
                    let abs_c = if (cw & 0x4000) != 0 {
                        u16::from((cw as u8).wrapping_add(dc_origin))
                    } else {
                        cw & 0x00FF
                    };
                    write_u16le(tok, 1, abs_r);
                    write_u16le(tok, 3, (cw & 0xC000) | abs_c);
                }
                0x25 => {
                    let r1 = u16le(tok, 1)?;
                    let r2 = u16le(tok, 3)?;
                    let c1_w = u16le(tok, 5)?;
                    let c2_w = u16le(tok, 7)?;
                    let ar1 = if (c1_w & 0x8000) != 0 { r1.wrapping_add(dr_origin) } else { r1 };
                    let ar2 = if (c2_w & 0x8000) != 0 { r2.wrapping_add(dr_origin) } else { r2 };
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
                    write_u16le(tok, 1, ar1);
                    write_u16le(tok, 3, ar2);
                    write_u16le(tok, 5, (c1_w & 0xC000) | ac1);
                    write_u16le(tok, 7, (c2_w & 0xC000) | ac2);
                }
                0x3A => {
                    let rw = u16le(tok, 3)?;
                    let cw = u16le(tok, 5)?;
                    let abs_r = if (cw & 0x8000) != 0 { rw.wrapping_add(dr_origin) } else { rw };
                    let abs_c = if (cw & 0x4000) != 0 {
                        u16::from((cw as u8).wrapping_add(dc_origin))
                    } else {
                        cw & 0x00FF
                    };
                    write_u16le(tok, 3, abs_r);
                    write_u16le(tok, 5, (cw & 0xC000) | abs_c);
                }
                0x3B => {
                    let r1 = u16le(tok, 3)?;
                    let r2 = u16le(tok, 5)?;
                    let c1_w = u16le(tok, 7)?;
                    let c2_w = u16le(tok, 9)?;
                    let ar1 = if (c1_w & 0x8000) != 0 { r1.wrapping_add(dr_origin) } else { r1 };
                    let ar2 = if (c2_w & 0x8000) != 0 { r2.wrapping_add(dr_origin) } else { r2 };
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
                    write_u16le(tok, 3, ar1);
                    write_u16le(tok, 5, ar2);
                    write_u16le(tok, 7, (c1_w & 0xC000) | ac1);
                    write_u16le(tok, 9, (c2_w & 0xC000) | ac2);
                }
                _ => {}
            }
        }
        i += len;
    }

    if let Some(sh) = shift {
        shift_rgce_in_place(
            &mut rgce,
            Some(&mut rgcb),
            globals,
            target_bof_idx,
            sh,
            true,
            None,
        )?;
    }
    Ok((rgce, rgcb))
}

// ============================================================================
// Globals In-Place Patching (NAME 0x0018 + DCONREF 0x0051)
// ============================================================================

#[cfg(test)]
fn patch_globals_for_row_op(
    patched: &mut [u8],
    layout: &WorkbookLayout,
    globals: &GlobalsContext,
    target_bof_idx: usize,
    target_sheet_name: &str,
    shift: RowShift,
    target_has_autofilter: bool,
) -> Result<()> {
    let row_map = CompiledRowMap::compile(&[shift]);
    patch_globals_for_row_ops(
        patched,
        layout,
        globals,
        target_bof_idx,
        target_sheet_name,
        &row_map,
        target_has_autofilter,
    )
}

fn patch_globals_for_row_ops(
    patched: &mut [u8],
    layout: &WorkbookLayout,
    globals: &GlobalsContext,
    target_bof_idx: usize,
    target_sheet_name: &str,
    row_map: &CompiledRowMap,
    target_has_autofilter: bool,
) -> Result<()> {
    let mut p = 0usize;
    while p < layout.globals_end {
        let (_rec_start, id, body_range) = next_rec(patched, &mut p)?;
        match id {
            EOF => break,
            NAME_REC => {
                // Reject if NAME uses CONTINUE (cannot patch in-place across CONTINUE boundaries).
                if p + 4 <= layout.globals_end && u16le(patched, p)? == CONTINUE {
                    bail!("全局 NAME 记录跨 CONTINUE，不支持二进制插删行");
                }
                let body = &mut patched[body_range.clone()];
                if body.len() < 15 {
                    continue;
                }
                let flags = u16le(body, 0)?;
                let cch = usize::from(body[3]);
                let cce = usize::from(u16le(body, 4)?);
                let itab = u16le(body, 8)?;
                if cce == 0 {
                    continue;
                }
                let str_flags = body[14];
                let wide = (str_flags & 1) != 0;
                let name_bytes = cch * if wide { 2 } else { 1 };
                let rgce_start = 15 + name_bytes;
                let rgce_end = rgce_start + cce;
                ensure!(rgce_end <= body.len(), "全局 NAME 公式区截断");

                let is_target_filter_db = target_has_autofilter
                    && itab == (target_bof_idx + 1) as u16
                    && ((flags & 0x0020 != 0 && cch == 1 && body.get(15) == Some(&0x0D))
                        || decode_biff_chars(&body[15..rgce_start], wide)
                            .ok()
                            .is_some_and(|n| {
                                n.eq_ignore_ascii_case("_FilterDatabase")
                                    || n.eq_ignore_ascii_case("_xlnm._FilterDatabase")
                            }));

                if is_target_filter_db {
                    // Guard against deleting the AutoFilter header row or wiping _FilterDatabase
                    // at any intermediate step in the coalesced sequence.
                    let rgce_ro = &body[rgce_start..rgce_end];
                    if rgce_ro.len() == 11 && (rgce_ro[0] & 0x1F) == 0x1B {
                        let mut cur_r1 = u16le(rgce_ro, 3)?;
                        let mut cur_r2 = u16le(rgce_ro, 5)?;
                        for &sh in &row_map.shifts {
                            if sh.delete
                                && (sh.contains_deleted(cur_r1)
                                    || sh.map_row_range(cur_r1, cur_r2)?.is_none())
                            {
                                bail!("不能通过 BIFF8 原包删行删除自动筛选表头行或清空筛选区");
                            }
                            if let Some((nr1, nr2)) =
                                sh.map_row_range_pin_bottom(cur_r1, cur_r2)?
                            {
                                cur_r1 = nr1;
                                cur_r2 = nr2;
                            } else {
                                break;
                            }
                        }
                    }
                }

                let own_is_target = itab != 0 && usize::from(itab - 1) == target_bof_idx;
                let (rgce_slice, rgcb_tail) = body[rgce_start..].split_at_mut(cce);
                let _ = shift_rgce_in_place_seq(
                    rgce_slice,
                    Some(rgcb_tail),
                    globals,
                    target_bof_idx,
                    row_map,
                    own_is_target,
                )?;
            }
            DCONREF => {
                // MS-XLS §2.4.78 DConRef: rwFirst(2), rwLast(2), colFirst(1), colLast(1),
                // cchFile(2), fHighByte(1), chars...
                let body = &mut patched[body_range.clone()];
                if body.len() < 9 {
                    continue;
                }
                let mut r1 = u16le(body, 0)?;
                let mut r2 = u16le(body, 2)?;
                let cch = usize::from(u16le(body, 6)?);
                let wide = (body[8] & 1) != 0;
                let char_bytes = cch * if wide { 2 } else { 1 };
                let Some(raw) = body.get(9..9 + char_bytes) else {
                    continue;
                };
                let st_file = decode_biff_chars(raw, wide)?;
                // MS-XLS §2.5.102 DConFile: leading 0x02 indicates a worksheet in this workbook.
                if let Some(sheet_part) = st_file.strip_prefix('\u{0002}')
                    && sheet_part.eq_ignore_ascii_case(target_sheet_name)
                {
                    for &sh in &row_map.shifts {
                        if sh.delete && sh.contains_deleted(r1) {
                            bail!("不能通过 BIFF8 原包删行删除数据透视表数据源表头行");
                        }
                        let Some((nr1, nr2)) = sh.map_row_range(r1, r2)? else {
                            bail!("不能通过 BIFF8 原包删行清空数据透视表数据源");
                        };
                        r1 = nr1;
                        r2 = nr2;
                    }
                    write_u16le(body, 0, r1);
                    write_u16le(body, 2, r2);
                }
            }
            _ => {}
        }
    }
    Ok(())
}

// ============================================================================
// CF / DV / HLINK Helpers
// ============================================================================

/// Compute `DXFN` byte length starting at `dxf_start` (MS-XLS §2.5.134).
fn dxfn_byte_len(data: &[u8]) -> Result<usize> {
    ensure!(data.len() >= 6, "CF DXFN 头截断");
    let flags1 = u32le(data, 0)?;
    let flags2 = u16le(data, 4)?;
    let mut off = 6usize;
    if flags1 & FLAG_NFMT != 0 {
        if flags2 & 0x0001 != 0 {
            // DXFNumUsr: cb(u16) gives total byte count including cb itself.
            let cb = usize::from(u16le(data, off)?);
            ensure!(cb >= 2 && off + cb <= data.len(), "CF DXFNumUsr 截断");
            off += cb;
        } else {
            // DXFNumIFmt: unused(1) + ifmt(1)
            ensure!(off + 2 <= data.len(), "CF DXFNumIFmt 截断");
            off += 2;
        }
    }
    if flags1 & FLAG_FONT != 0 {
        off += 118;
    }
    if flags1 & FLAG_ALIGN != 0 {
        off += 8;
    }
    if flags1 & FLAG_BORD != 0 {
        off += 8;
    }
    if flags1 & FLAG_PATT != 0 {
        off += 4;
    }
    if flags1 & FLAG_PROT != 0 {
        off += 2;
    }
    ensure!(off <= data.len(), "CF DXFN 越界");
    Ok(off)
}

/// Locate `(f1_range, f2_range)` inside a `CF (0x01B1)` record body.
fn cf_formula_ranges(body: &[u8]) -> Result<(Range<usize>, Range<usize>)> {
    ensure!(body.len() >= 12, "CF 记录截断");
    let cbf1 = usize::from(u16le(body, 2)?);
    let cbf2 = usize::from(u16le(body, 4)?);
    let dxf_len = dxfn_byte_len(&body[6..])?;
    let f1_start = 6 + dxf_len;
    let f2_start = f1_start + cbf1;
    let end = f2_start + cbf2;
    ensure!(end == body.len(), "CF 公式区边界与记录长度不匹配");
    Ok((f1_start..f2_start, f2_start..end))
}

/// Validate the optional `XFExtNoFRT` (`XFProps`) tail inside `DXFN12` (MS-XLS §2.5.94 / §2.5.169).
fn validate_dxfn12_xfext(tail: &[u8]) -> Result<()> {
    if tail.is_empty() {
        return Ok(());
    }
    ensure!(tail.len() >= 8, "CF12 DXFN12 XFProps 头截断");
    let cprops = usize::from(u16le(tail, 6)?);
    let mut at = 8usize;
    for _ in 0..cprops {
        ensure!(at + 4 <= tail.len(), "CF12 DXFN12 XFProp 头截断");
        let cb = usize::from(u16le(tail, at + 2)?);
        ensure!(
            cb >= 4 && at.checked_add(cb).is_some_and(|e| e <= tail.len()),
            "CF12 DXFN12 XFProp 长度越界"
        );
        at += cb;
    }
    ensure!(at == tail.len(), "CF12 DXFN12 XFProps 尾长度不匹配");
    Ok(())
}

/// Validate that a `CF12` RPN token slice (`CFParsedFormulaNoCCE` / `CFParsedFormula` /
/// `CFVOParsedFormula`) decodes cleanly and contains no `rgcb`-dependent tokens.
fn validate_cf12_rgce(rgce: &[u8]) -> Result<()> {
    let mut i = 0usize;
    while i < rgce.len() {
        let len = ptg_token_len(&rgce[i..])?;
        let ptg = rgce[i];
        ensure!(
            !matches!(ptg, 0x01 | 0x02),
            "CF12 公式含不支持的 PtgExp/PtgTbl 记号 0x{ptg:02X}"
        );
        if (0x20..=0x7F).contains(&ptg) {
            let base = (ptg & 0x1F) | 0x20;
            ensure!(
                !matches!(base, 0x20 | 0x26),
                "CF12 公式含不支持的 PtgArray/PtgMemArea 记号 0x{ptg:02X}"
            );
        }
        i += len;
    }
    Ok(())
}

/// Parse one `CFVO` (MS-XLS §2.5.41) starting at `*pos` inside a `CF12` body, advancing `*pos`
/// and returning `Some(rgce_range)` when its embedded `CFVOParsedFormula` is non-empty.
fn parse_cfvo_formula_range(data: &[u8], pos: &mut usize) -> Result<Option<Range<usize>>> {
    let cfvo_type = *data.get(*pos).context("CF12 CFVO 类型截断")?;
    *pos += 1;
    ensure!(
        matches!(cfvo_type, 0x01 | 0x02 | 0x03 | 0x04 | 0x05 | 0x07),
        "CF12 CFVO 未知类型 0x{cfvo_type:02X}"
    );
    let cce = usize::from(u16le(data, *pos)?);
    *pos += 2;
    let rgce_start = *pos;
    let rgce_end = rgce_start
        .checked_add(cce)
        .filter(|&e| e <= data.len())
        .context("CF12 CFVO 公式截断")?;
    *pos = rgce_end;
    if cfvo_type == 0x07 {
        ensure!(cce > 0, "CF12 Formula CFVO 缺少公式");
    }
    if matches!(cfvo_type, 0x02 | 0x03) {
        ensure!(cce == 0, "CF12 Min/Max CFVO 不应含公式");
    }
    // MS-XLS §2.5.41: `numValue` (8-byte Xnum) is omitted when `fmla.cce > 0` or `cfvoType` is
    // `0x02` (Min), `0x03` (Max), or `0x07` (Formula).
    let has_num_value = cce == 0 && !matches!(cfvo_type, 0x02 | 0x03 | 0x07);
    if has_num_value {
        *pos = pos
            .checked_add(8)
            .filter(|&e| e <= data.len())
            .context("CF12 CFVO numValue 截断")?;
    }
    Ok((cce > 0).then_some(rgce_start..rgce_end))
}

struct Cf12FormulaRanges {
    /// `rgce1`, `rgce2`, `rgce3` (`CFParsedFormulaNoCCE` / `CFParsedFormula`).
    cf_formulas: Vec<Range<usize>>,
    /// Embedded `CFVO` formulas (`CFVOParsedFormula`, no relative cell refs).
    cfvo_formulas: Vec<Range<usize>>,
}

/// Strictly validate a `CF12 (0x087A)` logical body per MS-XLS §2.4.43 and locate all
/// relocatable RPN formula byte ranges (`rgce1`, `rgce2`, `rgce3`, and `CFVO` formulas).
fn parse_cf12_formula_ranges(body: &[u8]) -> Result<Cf12FormulaRanges> {
    ensure!(body.len() >= 24, "CF12 记录截断");
    ensure!(u16le(body, 0)? == CF12, "CF12 FRT 记录号不匹配");
    let ct = body[12];
    let cce1 = usize::from(u16le(body, 14)?);
    let cce2 = usize::from(u16le(body, 16)?);
    let cb_dxf = usize::try_from(u32le(body, 18)?).context("CF12 cbDxf 溢出")?;

    // MS-XLS §2.5.94 DXFN12:
    // - cbDxf == 0 -> cbDxf(4) + reserved(2) = 6 bytes.
    // - cbDxf > 0  -> cbDxf(4) + dxfn + optional xfext = 4 + cbDxf bytes.
    let mut pos = if cb_dxf == 0 {
        24usize
    } else {
        let dxf_end = 22usize
            .checked_add(cb_dxf)
            .filter(|&e| e <= body.len())
            .context("CF12 DXFN12 越界")?;
        let dxf_slice = &body[22..dxf_end];
        let dxfn_len = dxfn_byte_len(dxf_slice)?;
        validate_dxfn12_xfext(&dxf_slice[dxfn_len..])?;
        dxf_end
    };

    let f1_start = pos;
    let f1_end = f1_start
        .checked_add(cce1)
        .filter(|&e| e <= body.len())
        .context("CF12 rgce1 截断")?;
    let f2_start = f1_end;
    let f2_end = f2_start
        .checked_add(cce2)
        .filter(|&e| e <= body.len())
        .context("CF12 rgce2 截断")?;
    pos = f2_end;

    // fmlaActive (`CFParsedFormula`): cce3(2) + rgce3(cce3)
    let cce3 = usize::from(u16le(body, pos)?);
    pos += 2;
    let f3_start = pos;
    let f3_end = f3_start
        .checked_add(cce3)
        .filter(|&e| e <= body.len())
        .context("CF12 rgce3 截断")?;
    pos = f3_end;

    // flags(1) + ipriority(2) + icfTemplate(2) + cbTemplateParm(1) + rgbTemplateParms(16)
    ensure!(
        pos.checked_add(6).is_some_and(|e| e <= body.len()),
        "CF12 规则属性头截断"
    );
    let cb_tp = usize::from(body[pos + 5]);
    ensure!(cb_tp == 16, "CF12 cbTemplateParm 非标准长度 ({cb_tp})");
    pos = pos
        .checked_add(6 + cb_tp)
        .filter(|&e| e <= body.len())
        .context("CF12 rgbTemplateParms 截断")?;

    let mut cf_formulas = Vec::new();
    if cce1 > 0 {
        validate_cf12_rgce(&body[f1_start..f1_end])?;
        cf_formulas.push(f1_start..f1_end);
    }
    if cce2 > 0 {
        validate_cf12_rgce(&body[f2_start..f2_end])?;
        cf_formulas.push(f2_start..f2_end);
    }
    if cce3 > 0 {
        validate_cf12_rgce(&body[f3_start..f3_end])?;
        cf_formulas.push(f3_start..f3_end);
    }

    let mut cfvo_formulas = Vec::new();
    match ct {
        1 | 2 => {
            ensure!(pos == body.len(), "CF12(ct={ct}) 含未预期尾字节");
        }
        3 => {
            // MS-XLS §2.5.30 CFGradient (ColorScale)
            ensure!(cce1 == 0 && cce2 == 0, "CF12 ColorScale 不应含 rgce1/rgce2");
            ensure!(
                pos.checked_add(6).is_some_and(|e| e <= body.len()),
                "CF12 CFGradient 头截断"
            );
            let c_interp = usize::from(body[pos + 3]);
            let c_grad = usize::from(body[pos + 4]);
            ensure!(
                (2..=3).contains(&c_interp) && (2..=3).contains(&c_grad),
                "CF12 CFGradient 控制点数量无效 ({c_interp}, {c_grad})"
            );
            pos += 6;
            for _ in 0..c_interp {
                if let Some(r) = parse_cfvo_formula_range(body, &mut pos)? {
                    validate_cf12_rgce(&body[r.clone()])?;
                    cfvo_formulas.push(r);
                }
                // numDomain (8-byte Xnum)
                pos = pos
                    .checked_add(8)
                    .filter(|&e| e <= body.len())
                    .context("CF12 CFGradientInterpItem numDomain 截断")?;
            }
            // rgCurve: c_grad * CFGradientItem (numGrange(8) + CFColor(16) = 24 bytes each)
            let curve_bytes = c_grad
                .checked_mul(24)
                .context("CF12 CFGradientItem 长度溢出")?;
            pos = pos
                .checked_add(curve_bytes)
                .filter(|&e| e <= body.len())
                .context("CF12 CFGradientItem 截断")?;
            ensure!(pos == body.len(), "CF12 CFGradient 尾长度不匹配");
        }
        4 => {
            // MS-XLS §2.5.27 CFDatabar: unused(2)+reserved(1)+flags(1)+min(1)+max(1)+color(16)=22B
            ensure!(cce1 == 0 && cce2 == 0, "CF12 DataBar 不应含 rgce1/rgce2");
            pos = pos
                .checked_add(22)
                .filter(|&e| e <= body.len())
                .context("CF12 CFDatabar 头截断")?;
            for _ in 0..2 {
                if let Some(r) = parse_cfvo_formula_range(body, &mut pos)? {
                    validate_cf12_rgce(&body[r.clone()])?;
                    cfvo_formulas.push(r);
                }
            }
            ensure!(pos == body.len(), "CF12 CFDatabar 尾长度不匹配");
        }
        5 => {
            // MS-XLS §2.5.29 CFFilter (Top/Bottom N): unused(2)+reserved(1)+flags(1)+iParam(2)=6B
            ensure!(cce1 == 0 && cce2 == 0, "CF12 CFFilter 不应含 rgce1/rgce2");
            pos = pos
                .checked_add(6)
                .filter(|&e| e <= body.len())
                .context("CF12 CFFilter 截断")?;
            ensure!(pos == body.len(), "CF12 CFFilter 尾长度不匹配");
        }
        6 => {
            // MS-XLS §2.5.33 CFMultistate (IconSet): unused(2)+reserved(1)+cStates(1)+iIconSet(1)+flags(1)=6B
            ensure!(cce1 == 0 && cce2 == 0, "CF12 IconSet 不应含 rgce1/rgce2");
            ensure!(
                pos.checked_add(6).is_some_and(|e| e <= body.len()),
                "CF12 CFMultistate 头截断"
            );
            let c_states = usize::from(body[pos + 3]);
            ensure!(
                (3..=5).contains(&c_states),
                "CF12 CFMultistate 状态数无效 ({c_states})"
            );
            pos += 6;
            for _ in 0..c_states {
                if let Some(r) = parse_cfvo_formula_range(body, &mut pos)? {
                    validate_cf12_rgce(&body[r.clone()])?;
                    cfvo_formulas.push(r);
                }
                // CFMStateItem tail: fEqual(1) + unused(4) = 5B
                pos = pos
                    .checked_add(5)
                    .filter(|&e| e <= body.len())
                    .context("CF12 CFMStateItem 尾截断")?;
            }
            ensure!(pos == body.len(), "CF12 CFMultistate 尾长度不匹配");
        }
        other => bail!("CF12 未知条件类型 ct={other}"),
    }

    Ok(Cf12FormulaRanges {
        cf_formulas,
        cfvo_formulas,
    })
}

/// Relocate every formula token stream inside a `CF12 (0x087A)` body in-place.
fn shift_cf12_body_in_place(
    body: &mut [u8],
    globals: &GlobalsContext,
    target_bof_idx: usize,
    shift: RowShift,
    own_sheet_is_target: bool,
    rel_anchor: RelAnchorMode,
) -> Result<bool> {
    let ranges = parse_cf12_formula_ranges(body)?;
    let mut changed = false;
    for r in ranges.cf_formulas {
        changed |= shift_rgce_in_place_with_mode(
            &mut body[r],
            None,
            globals,
            target_bof_idx,
            shift,
            own_sheet_is_target,
            rel_anchor,
        )?;
    }
    for r in ranges.cfvo_formulas {
        changed |= shift_rgce_in_place_with_mode(
            &mut body[r],
            None,
            globals,
            target_bof_idx,
            shift,
            own_sheet_is_target,
            RelAnchorMode::None,
        )?;
    }
    Ok(changed)
}

fn shift_cf12_body_with(body: &mut [u8], shift: RgceEdit) -> Result<bool> {
    let ranges = parse_cf12_formula_ranges(body)?;
    let mut changed = false;
    for r in ranges.cf_formulas.into_iter().chain(ranges.cfvo_formulas) {
        changed |= shift(&mut body[r], None)?;
    }
    Ok(changed)
}

/// Given the pre-shift start row `r1` of a range that survived `shift.map_row_range(r1, r2)`,
/// return the pre-shift row index of the first surviving row.
#[inline]
fn first_surviving_old_row(r1: u16, shift: RowShift) -> u16 {
    if shift.delete && shift.contains_deleted(r1) && shift.del_end() <= MAX_BIFF8_ROW {
        shift.del_end() as u16
    } else {
        r1
    }
}

/// Use the structural decoder`s exact boundaries when checking name slots.
/// A trailing NAME can be referenced from either validation, or a CF/CF12
/// expression (including a conditional formatting threshold).
pub(crate) fn any_rule_formula(
    id: u16,
    body: &[u8],
    matches: impl Fn(&[u8]) -> Result<bool>,
) -> Result<bool> {
    let (first, second) = match id {
        CF => cf_formula_ranges(body)?,
        DV => {
            let (a, b, _) = dv_section_offsets(body)?;
            (a, b)
        }
        CF12 => {
            let ranges = parse_cf12_formula_ranges(body)?;
            for r in ranges.cf_formulas.into_iter().chain(ranges.cfvo_formulas) {
                if matches(&body[r])? {
                    return Ok(true);
                }
            }
            return Ok(false);
        }
        _ => bail!("未知的条件格式或数据验证记录"),
    };
    Ok(matches(&body[first])? || matches(&body[second])?)
}

/// Locate `(f1_range, f2_range, sqref_count_off)` inside a `DV (0x01BE)` record body.
fn dv_section_offsets(body: &[u8]) -> Result<(Range<usize>, Range<usize>, usize)> {
    ensure!(body.len() >= 4, "DV 记录截断");
    let mut pos = 4usize;
    // Skip 4 XLUnicodeString fields: promptTitle, errorTitle, prompt, error.
    for _ in 0..4 {
        let cch = usize::from(u16le(body, pos)?);
        let flags = *body.get(pos + 2).context("DV 字符串标志截断")?;
        let wide = (flags & 1) != 0;
        pos += 3 + cch * if wide { 2 } else { 1 };
        ensure!(pos <= body.len(), "DV 字符串越界");
    }
    let cb1 = usize::from(u16le(body, pos)?);
    pos += 4; // cb1(2) + unused(2)
    let f1_start = pos;
    let f1_end = f1_start + cb1;
    ensure!(f1_end + 4 <= body.len(), "DV 公式 1 越界");
    pos = f1_end;

    let cb2 = usize::from(u16le(body, pos)?);
    pos += 4; // cb2(2) + unused(2)
    let f2_start = pos;
    let f2_end = f2_start + cb2;
    ensure!(f2_end + 2 <= body.len(), "DV 公式 2 越界");
    let sqref_off = f2_end;
    let cref = usize::from(u16le(body, sqref_off)?);
    ensure!(
        sqref_off + 2 + cref * 8 == body.len(),
        "DV sqref 长度与记录不匹配"
    );
    Ok((f1_start..f1_end, f2_start..f2_end, sqref_off))
}

/// Rewrite an internal A1/range hyperlink location string (e.g. `发票明细!A15` or `#A15:C20`).
fn shift_hyperlink_location_str(
    loc: &str,
    target_sheet_name: &str,
    own_sheet_is_target: bool,
    shift: RowShift,
) -> Result<Option<String>> {
    let trimmed = loc.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let (hash_prefix, rest) = match trimmed.strip_prefix('#') {
        Some(r) => ("#", r),
        None => ("", trimmed),
    };
    let (sheet_prefix, range_part) = if let Some((sh, rg)) = rest.rsplit_once('!') {
        let trimmed_sh = sh.trim();
        let unquoted = match trimmed_sh
            .strip_prefix('\'')
            .and_then(|s| s.strip_suffix('\''))
        {
            Some(inner) => inner.replace("''", "'"),
            None => trimmed_sh.to_owned(),
        };
        if !unquoted.eq_ignore_ascii_case(target_sheet_name) {
            return Ok(None);
        }
        (Some(sh), rg.trim())
    } else if own_sheet_is_target {
        (None, rest.trim())
    } else {
        return Ok(None);
    };

    let parse_tok = |tok: &str| -> Option<(bool, String, bool, u16)> {
        let mut s = tok.trim();
        let col_abs = s.starts_with('$');
        if col_abs {
            s = &s[1..];
        }
        let col_end = s.bytes().take_while(|b| b.is_ascii_alphabetic()).count();
        if !(1..=3).contains(&col_end) {
            return None;
        }
        // Match the model's col_label() normalization, including lowercase user input.
        let col_str = s[..col_end].to_ascii_uppercase();
        let mut r_part = &s[col_end..];
        let row_abs = r_part.starts_with('$');
        if row_abs {
            r_part = &r_part[1..];
        }
        if r_part.is_empty() || !r_part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let row_1based: u32 = r_part.parse().ok()?;
        if row_1based == 0 || row_1based - 1 > MAX_BIFF8_ROW {
            return None;
        }
        Some((col_abs, col_str, row_abs, (row_1based - 1) as u16))
    };

    let fmt_tok = |col_abs: bool, col_str: &str, row_abs: bool, r0: u16| -> String {
        let mut out = String::new();
        if col_abs {
            out.push('$');
        }
        out.push_str(col_str);
        if row_abs {
            out.push('$');
        }
        out.push_str(&(u32::from(r0) + 1).to_string());
        out
    };

    let mapped = if let Some((a, b)) = range_part.split_once(':') {
        let (Some((ca1, cs1, ra1, r1)), Some((ca2, cs2, ra2, r2))) = (parse_tok(a), parse_tok(b))
        else {
            return Ok(None);
        };
        let Some((nr1, nr2)) = shift.map_row_range(r1, r2)? else {
            return Ok(None);
        };
        format!(
            "{}:{}",
            fmt_tok(ca1, &cs1, ra1, nr1),
            fmt_tok(ca2, &cs2, ra2, nr2)
        )
    } else {
        let Some((ca, cs, ra, r)) = parse_tok(range_part) else {
            return Ok(None);
        };
        let Some(nr) = shift.map_row(r)? else {
            return Ok(None);
        };
        fmt_tok(ca, &cs, ra, nr)
    };

    let rebuilt = match sheet_prefix {
        Some(sh) => format!("{hash_prefix}{sh}!{mapped}"),
        None => format!("{hash_prefix}{mapped}"),
    };
    if rebuilt == loc {
        Ok(None)
    } else {
        Ok(Some(rebuilt))
    }
}

/// Rewrite the internal `textMark` inside an `HLINK (0x01B8)` body if it references the shifted sheet.
fn rewrite_hlink_text_mark(
    body: &[u8],
    target_sheet_name: &str,
    own_sheet_is_target: bool,
    shift: RowShift,
) -> Result<Option<Vec<u8>>> {
    rewrite_hlink_text_mark_with(body, |loc| {
        shift_hyperlink_location_str(loc, target_sheet_name, own_sheet_is_target, shift)
    })
}

fn rewrite_hlink_text_mark_with(
    body: &[u8],
    edit: impl FnOnce(&str) -> Result<Option<String>>,
) -> Result<Option<Vec<u8>>> {
    if body.len() < 32 || body.get(8..24) != Some(&HLINK_GUID[..]) {
        return Ok(None);
    }
    let flags = u32le(body, 28)?;
    if flags & 0x08 == 0 {
        return Ok(None);
    }
    // External hyperlink (bit 0: hlstmfHasMoniker = 0x01 for URL/File/Item moniker,
    // or bit 8: hlstmfMonikerSavedAsStr = 0x0100 for UNC path): `textMark` points into
    // an external workbook/resource and must NEVER be shifted for local row edits.
    if flags & 0x0101 != 0 {
        return Ok(None);
    }
    let mut at = 32usize;
    // 1. displayName (bit 4: 0x10)
    if flags & 0x10 != 0 {
        let cch = u32le(body, at)? as usize;
        at = at.checked_add(4 + cch.checked_mul(2).context("HLINK displayName 溢出")?).context("HLINK 越界")?;
        if at > body.len() {
            return Ok(None);
        }
    }
    // 2. targetFrameName (bit 7: 0x80)
    if flags & 0x80 != 0 {
        let cch = u32le(body, at)? as usize;
        at = at.checked_add(4 + cch.checked_mul(2).context("HLINK frameName 溢出")?).context("HLINK 越界")?;
        if at > body.len() {
            return Ok(None);
        }
    }
    // 3. textMark (bit 3: 0x08): cch(u32) + UTF-16LE[cch] (including NUL terminator)
    let cch = u32le(body, at)? as usize;
    let byte_len = cch.checked_mul(2).context("HLINK textMark 溢出")?;
    let tm_start = at + 4;
    let tm_end = tm_start.checked_add(byte_len).filter(|&e| e <= body.len()).context("HLINK textMark 越界")?;
    let units: Vec<u16> = body[tm_start..tm_end]
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .take_while(|&u| u != 0)
        .collect();
    let loc = String::from_utf16(&units)?;
    let Some(new_loc) = edit(&loc)? else {
        return Ok(None);
    };
    let new_units: Vec<u16> = new_loc.encode_utf16().chain(std::iter::once(0)).collect();
    let new_cch = u32::try_from(new_units.len())?;
    let mut out = Vec::with_capacity(body.len() + 16);
    out.extend_from_slice(&body[..at]);
    out.extend_from_slice(&new_cch.to_le_bytes());
    for u in new_units {
        out.extend_from_slice(&u.to_le_bytes());
    }
    out.extend_from_slice(&body[tm_end..]);
    ensure!(out.len() <= MAX_BIFF_BODY, "改写后的 HLINK 超出 8224 字节上限");
    Ok(Some(out))
}

// ============================================================================
// Escher MSODRAWING ClientAnchor (0xF010) Walker & Patcher
// ============================================================================

/// Walk an Escher container buffer, visiting every `ClientAnchor (0xF010)` 18-byte payload slice.
fn walk_escher_client_anchors(
    buf: &mut [u8],
    visit: &mut impl FnMut(&mut [u8]) -> Result<()>,
) -> Result<()> {
    walk_escher_client_anchors_depth(buf, 0, visit)
}

fn walk_escher_client_anchors_depth(
    buf: &mut [u8],
    depth: usize,
    visit: &mut impl FnMut(&mut [u8]) -> Result<()>,
) -> Result<()> {
    ensure!(depth <= MAX_ESCHER_DEPTH, "Escher 容器嵌套超过安全深度上限");
    let mut pos = 0usize;
    while pos < buf.len() {
        ensure!(pos + 8 <= buf.len(), "Escher 记录头截断");
        let ver_inst = u16le(buf, pos)?;
        let fbt = u16le(buf, pos + 2)?;
        let rlen = u32le(buf, pos + 4)? as usize;
        let end = pos
            .checked_add(8)
            .and_then(|v| v.checked_add(rlen))
            .filter(|&e| e <= buf.len())
            .context("Escher 记录越界")?;
        let ver = ver_inst & 0x0F;
        if ver == 0x0F {
            walk_escher_client_anchors_depth(&mut buf[pos + 8..end], depth + 1, visit)?;
        } else if fbt == 0xF010 {
            ensure!(rlen >= 18, "Escher ClientAnchor (0xF010) 长度不足 18 字节");
            visit(&mut buf[pos + 8..pos + 8 + 18])?;
        }
        pos = end;
    }
    Ok(())
}

/// Validate and shift a single 18-byte BIFF8 `ClientAnchor (0xF010)` payload in-place.
fn shift_client_anchor(body: &mut [u8], shift: RowShift) -> Result<()> {
    let flag = u16le(body, 0)?;
    let rw1 = u16le(body, 6)?;
    let rw2 = u16le(body, 14)?;
    let dy2 = u16le(body, 16)?;
    let mode = flag & 0x0003;

    // Effective occupied row span for deletion intersection check:
    // if dy2 == 0 and rw2 > rw1, bottom edge sits at the top of row rw2 (i.e. ends on row rw2 - 1).
    let eff_rw2 = if dy2 == 0 && rw2 > rw1 { rw2 - 1 } else { rw2 };

    match mode {
        3 => {
            // Absolute ("don't move or size", e.g. comment popup box): keep rw1/rw2 unchanged.
            // (Comment cell ownership is checked via NOTE 0x001C.)
        }
        0 => {
            // TwoCell ("move and size with cells"): TextBox, Chart, Shape.
            if shift.delete {
                ensure!(
                    !shift.intersects_deleted(rw1, eff_rw2),
                    "不能通过 BIFF8 原包删行删除包含图形/文本框/图表锚点的行"
                );
                let nr1 = shift.map_row(rw1)?.context("ClientAnchor rw1 被删除")?;
                let nr2 = if u32::from(rw2) >= shift.del_end() {
                    (u32::from(rw2) - shift.count) as u16
                } else {
                    rw2
                };
                write_u16le(body, 6, nr1);
                write_u16le(body, 14, nr2);
            } else {
                let nr1 = shift.map_row(rw1)?.unwrap();
                // The far edge is half-open: ending on the border of the new row does not stretch.
                let nr2 = shift.map_row(eff_rw2)?.unwrap() + (rw2 - eff_rw2);
                write_u16le(body, 6, nr1);
                write_u16le(body, 14, nr2);
            }
        }
        1 | 2 => {
            // OneCell ("move but don't size": PNG Picture flag=2, AutoFilter dropdown flag=1).
            if shift.delete {
                ensure!(
                    !shift.intersects_deleted(rw1, eff_rw2),
                    "不能通过 BIFF8 原包删行删除包含图片/筛选下拉锚点的行"
                );
                let nr1 = shift.map_row(rw1)?.context("ClientAnchor rw1 被删除")?;
                let delta = rw1.saturating_sub(nr1);
                let nr2 = rw2.saturating_sub(delta);
                write_u16le(body, 6, nr1);
                write_u16le(body, 14, nr2);
            } else if u32::from(rw1) >= shift.at {
                let nr1 = shift.map_row(rw1)?.unwrap();
                let nr2 = u32::from(rw2)
                    .checked_add(shift.count)
                    .filter(|&v| v <= MAX_BIFF8_ROW)
                    .context("插行导致绘图锚点结束行超出 65536 上限")? as u16;
                write_u16le(body, 6, nr1);
                write_u16le(body, 14, nr2);
            }
        }
        _ => unreachable!(),
    }
    Ok(())
}

// ============================================================================
// Non-Target Substream Patching (Cross-Sheet 3D Refs & Chart BRAI)
// ============================================================================

/// Collect sheet-relative in-place patches (or full replacement if a cross-sheet `HLINK`
/// internal `textMark` changes byte length) for a non-target worksheet or standalone chart sheet.
#[cfg(test)]
fn rewrite_non_target_substream(
    sheet_bytes: &[u8],
    dt: u8,
    globals: &GlobalsContext,
    target_bof_idx: usize,
    target_sheet_name: &str,
    shift: RowShift,
) -> Result<SheetRewrite> {
    let row_map = CompiledRowMap::compile(&[shift]);
    rewrite_non_target_substream_seq(
        sheet_bytes,
        dt,
        globals,
        target_bof_idx,
        target_sheet_name,
        &row_map,
    )
}

fn rewrite_non_target_substream_seq(
    sheet_bytes: &[u8],
    dt: u8,
    globals: &GlobalsContext,
    target_bof_idx: usize,
    target_sheet_name: &str,
    row_map: &CompiledRowMap,
) -> Result<SheetRewrite> {
    rewrite_foreign_refs(
        sheet_bytes,
        dt,
        &mut |rgce, rgcb| {
            shift_rgce_in_place_seq(rgce, rgcb, globals, target_bof_idx, row_map, false)
        },
        &mut |body| {
            let mut cur: Option<Vec<u8>> = None;
            for &sh in &row_map.shifts {
                let src = cur.as_deref().unwrap_or(body);
                if let Some(next) = rewrite_hlink_text_mark(src, target_sheet_name, false, sh)? {
                    cur = Some(next);
                }
            }
            Ok(cur)
        },
    )
}

/// Changes the RPN tokens (and their trailing data) of one formula in place.
type RgceEdit<'a> = &'a mut dyn FnMut(&mut [u8], Option<&mut [u8]>) -> Result<bool>;

/// Apply one coordinate change to everything in another substream that can refer to the
/// changed worksheet. `mark` rewrites the body of an `HLINK` with an internal location.
fn rewrite_foreign_refs(
    sheet_bytes: &[u8],
    dt: u8,
    shift: RgceEdit,
    mark: &mut dyn FnMut(&[u8]) -> Result<Option<Vec<u8>>>,
) -> Result<SheetRewrite> {
    let mut patches: Vec<(usize, Vec<u8>)> = Vec::new();
    let mut hlink_replacements: HashMap<usize, Vec<u8>> = HashMap::new();

    let mut p = 0usize;
    let mut depth = 0usize;
    while p < sheet_bytes.len() {
        let (rec_start, id, body_range) = next_rec(sheet_bytes, &mut p)?;
        if id == BOF {
            depth += 1;
            continue;
        }
        if id == EOF {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                break;
            }
            continue;
        }

        // Chart BRAI (0x1051): appears in standalone chart sheets (dt == 2, depth == 1)
        // AND nested chart substreams inside worksheets (depth > 1).
        if id == BRAI && (dt == 2 || depth > 1) {
            let body = &sheet_bytes[body_range.clone()];
            if body.len() >= 8 && body[1] == 2 {
                let cce = usize::from(u16le(body, 6)?);
                ensure!(8 + cce <= body.len(), "图表 BRAI 公式区截断");
                if cce > 0 {
                    let mut rgce = body[8..8 + cce].to_vec();
                    let mut rgcb = body[8 + cce..].to_vec();
                    let changed = shift(&mut rgce, Some(&mut rgcb))?;
                    if changed {
                        let mut patched = rgce;
                        patched.extend_from_slice(&rgcb);
                        patches.push((body_range.start + 8, patched));
                    }
                }
            }
            continue;
        }

        if dt != 0 || depth != 1 {
            continue;
        }

        match id {
            FORMULA => {
                // Check for CONTINUE right after FORMULA (only bail if rgce actually spans CONTINUE).
                let body = &sheet_bytes[body_range.clone()];
                if body.len() >= 22 {
                    let cce = usize::from(u16le(body, 20)?);
                    if 22 + cce <= body.len() {
                        let mut rgce = body[22..22 + cce].to_vec();
                        let mut rgcb = body[22 + cce..].to_vec();
                        let has_cont = p + 4 <= sheet_bytes.len() && u16le(sheet_bytes, p)? == CONTINUE;
                        if rgce.len() == 5 && rgce[0] == 0x01 {
                            // PtgExp: handled at SHRFMLA/ARRAY definition
                        } else if !rgce.is_empty() {
                            if has_cont {
                                // Only need rgcb if PtgMemArea is present; pass None if no PtgMemArea
                                let changed = shift(&mut rgce, None)?;
                                if changed {
                                    patches.push((body_range.start + 22, rgce));
                                }
                            } else {
                                let changed = shift(&mut rgce, Some(&mut rgcb))?;
                                if changed {
                                    let mut patched = rgce;
                                    patched.extend_from_slice(&rgcb);
                                    patches.push((body_range.start + 22, patched));
                                }
                            }
                        }
                    } else {
                        bail!("跨表 FORMULA 记录跨 CONTINUE，不支持原位改写");
                    }
                }
            }
            SHRFMLA => {
                let body = &sheet_bytes[body_range.clone()];
                if body.len() >= 10 {
                    let cce = usize::from(u16le(body, 8)?);
                    ensure!(10 + cce <= body.len(), "跨表 SHRFMLA 截断");
                    let mut rgce = body[10..10 + cce].to_vec();
                    let mut rgcb = body[10 + cce..].to_vec();
                    let changed = shift(&mut rgce, Some(&mut rgcb))?;
                    if changed {
                        let mut patched = rgce;
                        patched.extend_from_slice(&rgcb);
                        patches.push((body_range.start + 10, patched));
                    }
                }
            }
            ARRAY_REC => {
                let body = &sheet_bytes[body_range.clone()];
                if body.len() >= 14 {
                    let cce = usize::from(u16le(body, 12)?);
                    ensure!(14 + cce <= body.len(), "跨表 ARRAY 截断");
                    let mut rgce = body[14..14 + cce].to_vec();
                    let mut rgcb = body[14 + cce..].to_vec();
                    let changed = shift(&mut rgce, Some(&mut rgcb))?;
                    if changed {
                        let mut patched = rgce;
                        patched.extend_from_slice(&rgcb);
                        patches.push((body_range.start + 14, patched));
                    }
                }
            }
            CF => {
                let body = &sheet_bytes[body_range.clone()];
                if let Ok((f1_r, f2_r)) = cf_formula_ranges(body) {
                    if !f1_r.is_empty() {
                        let mut f1 = body[f1_r.clone()].to_vec();
                        if shift(&mut f1, None)? {
                            patches.push((body_range.start + f1_r.start, f1));
                        }
                    }
                    if !f2_r.is_empty() {
                        let mut f2 = body[f2_r.clone()].to_vec();
                        if shift(&mut f2, None)? {
                            patches.push((body_range.start + f2_r.start, f2));
                        }
                    }
                }
            }
            CF12 => {
                let mut full_body = sheet_bytes[body_range.clone()].to_vec();
                let mut chunks: Vec<(usize, usize)> = vec![(body_range.start, body_range.len())];
                while p + 4 <= sheet_bytes.len() {
                    let next_id = u16le(sheet_bytes, p)?;
                    if next_id == CONTINUE {
                        let (_, _, cr) = next_rec(sheet_bytes, &mut p)?;
                        full_body.extend_from_slice(&sheet_bytes[cr.clone()]);
                        chunks.push((cr.start, cr.len()));
                    } else if matches!(next_id, CONTINUE_FRT | CONTINUE_FRT12) {
                        bail!("跨表 CF12 记录含 ContinueFrt/ContinueFrt12，不支持原位改写");
                    } else {
                        break;
                    }
                }
                let changed = shift_cf12_body_with(&mut full_body, shift)?;
                if changed {
                    let mut off = 0usize;
                    for (chunk_start, chunk_len) in chunks {
                        let new_slice = &full_body[off..off + chunk_len];
                        if new_slice != &sheet_bytes[chunk_start..chunk_start + chunk_len] {
                            patches.push((chunk_start, new_slice.to_vec()));
                        }
                        off += chunk_len;
                    }
                }
            }
            DV => {
                let body = &sheet_bytes[body_range.clone()];
                if let Ok((f1_r, f2_r, _)) = dv_section_offsets(body) {
                    if !f1_r.is_empty() {
                        let mut f1 = body[f1_r.clone()].to_vec();
                        if shift(&mut f1, None)? {
                            patches.push((body_range.start + f1_r.start, f1));
                        }
                    }
                    if !f2_r.is_empty() {
                        let mut f2 = body[f2_r.clone()].to_vec();
                        if shift(&mut f2, None)? {
                            patches.push((body_range.start + f2_r.start, f2));
                        }
                    }
                }
            }
            HLINK => {
                let body = &sheet_bytes[body_range.clone()];
                if let Some(new_body) = mark(body)?
                    && new_body.as_slice() != body
                {
                    if new_body.len() == body.len() {
                        patches.push((body_range.start, new_body));
                    } else {
                        hlink_replacements.insert(rec_start, new_body);
                    }
                }
            }
            _ => {}
        }
    }

    if !hlink_replacements.is_empty() {
        // Rare case: a cross-sheet HLINK's textMark changed byte length (e.g. A9 -> A10).
        // Rebuild the non-target worksheet bytes cleanly with the patches + resized HLINK(s).
        let mut base = sheet_bytes.to_vec();
        for (off, bytes) in patches {
            base[off..off + bytes.len()].copy_from_slice(&bytes);
        }
        let mut out = Vec::with_capacity(base.len() + 64);
        let mut q = 0usize;
        while q < base.len() {
            let (rs, _id, br) = next_rec(&base, &mut q)?;
            if let Some(rep) = hlink_replacements.get(&rs) {
                push_rec(&mut out, HLINK, rep)?;
            } else {
                out.extend_from_slice(&base[rs..br.end]);
            }
        }
        return Ok(SheetRewrite::Replaced(out));
    }

    if patches.is_empty() {
        Ok(SheetRewrite::Unchanged)
    } else {
        Ok(SheetRewrite::InPlacePatches(patches))
    }
}

// ============================================================================
// Cell Table Parsing, Row-Block Emission, & Formula Compilation
// ============================================================================

#[derive(Clone)]
enum TopItem {
    Record { id: u16, body: Vec<u8> },
    NestedSubstream { bytes: Vec<u8> },
}

fn parse_top_items(sheet_bytes: &[u8]) -> Result<Vec<TopItem>> {
    let mut items = Vec::new();
    let mut p = 0usize;
    let (_, bof_id, bof_body) = next_rec(sheet_bytes, &mut p)?;
    ensure!(
        bof_id == BOF
            && bof_body.len() >= 4
            && u16le(&sheet_bytes[bof_body.clone()], 0)? == 0x0600
            && u16le(&sheet_bytes[bof_body.clone()], 2)? == 0x0010,
        "目标工作表 BOF 无效"
    );
    items.push(TopItem::Record {
        id: bof_id,
        body: sheet_bytes[bof_body].to_vec(),
    });

    let mut saw_eof = false;
    while p < sheet_bytes.len() {
        let (rec_start, id, body_range) = next_rec(sheet_bytes, &mut p)?;
        if id == BOF {
            let mut depth = 1usize;
            while depth > 0 {
                let (_, nid, _) = next_rec(sheet_bytes, &mut p)?;
                if nid == BOF {
                    depth += 1;
                } else if nid == EOF {
                    depth -= 1;
                }
            }
            items.push(TopItem::NestedSubstream {
                bytes: sheet_bytes[rec_start..p].to_vec(),
            });
            continue;
        }
        if id == EOF {
            ensure!(body_range.is_empty(), "工作表 EOF 记录长度无效");
            items.push(TopItem::Record {
                id,
                body: Vec::new(),
            });
            saw_eof = true;
            break;
        }
        items.push(TopItem::Record {
            id,
            body: sheet_bytes[body_range].to_vec(),
        });
    }
    ensure!(saw_eof && p == sheet_bytes.len(), "工作表子流未精确结束于 EOF");
    Ok(items)
}

fn is_cell_table_record(id: u16) -> bool {
    matches!(
        id,
        ROW | DBCELL
            | BLANK
            | MULBLANK
            | RK
            | MULRK
            | NUMBER
            | LABELSST
            | LABEL
            | RSTRING
            | BOOLERR
            | FORMULA
            | STRING
            | SHRFMLA
            | ARRAY_REC
            | TABLE_REC
    )
}

fn default_row_body(rw: u16, height_twips: u16, hidden: bool) -> [u8; 16] {
    let mut b = [0u8; 16];
    write_u16le(&mut b, 0, rw);
    write_u16le(&mut b, 6, height_twips);
    write_u16le(&mut b, 12, DEFAULT_ROW_GRBIT | (u16::from(hidden) << 5));
    write_u16le(&mut b, 14, DEFAULT_CELL_XF);
    b
}

fn row_default_xf(body: &[u8; 16]) -> Option<u16> {
    let grbit = u16::from_le_bytes([body[12], body[13]]);
    if grbit & 0x0080 != 0 {
        let ixfe = u16::from_le_bytes([body[14], body[15]]) & 0x0FFF;
        Some(ixfe)
    } else {
        None
    }
}

#[inline]
fn should_keep_blank_on_clear(ixfe: u16, row_xf: Option<u16>, col_xf: Option<u16>) -> bool {
    let inherited = row_xf.or(col_xf);
    match inherited {
        Some(inh) => ixfe != inh || (ixfe != 0 && ixfe != DEFAULT_CELL_XF),
        None => ixfe != 0 && ixfe != DEFAULT_CELL_XF,
    }
}

#[derive(Clone)]
struct FormulaCell {
    col: u16,
    ixfe: u16,
    cached_8: [u8; 8],
    grbit: u16,
    chn: u32,
    rgce: Vec<u8>,
    rgcb: Vec<u8>,
    /// Optional trailing `STRING (0x0207)` (+ `CONTINUE`) raw bytes.
    string_recs: Vec<u8>,
    /// Optional trailing `ARRAY` / `TABLE` raw record bytes (only when strictly outside shift).
    extra_aux_recs: Vec<u8>,
    /// Resolved `SHRFMLA` group id if this cell uses `PtgExp` pointing to a `SHRFMLA`.
    shr_id: Option<usize>,
    /// Original `ARRAY` anchor if this cell uses `PtgExp` pointing to an `ARRAY`.
    array_anchor: Option<(u16, u16)>,
    /// If this cell originally hosted an `ARRAY` record, its parsed `(r1, r2, c1, c2, rgce, rgcb, hdr_mid)`.
    hosted_array: Option<ArrayDef>,
    /// Original pre-shift row (tracked during structural row op).
    old_row: u16,
}

#[derive(Clone)]
struct ArrayDef {
    rw_first: u16,
    rw_last: u16,
    col_first: u8,
    col_last: u8,
    grbit_chn: [u8; 6], // bytes [6..12] of ARRAY record
    rgce: Vec<u8>,
    rgcb: Vec<u8>,
}

#[derive(Clone)]
struct ShrFmlaDef {
    rw_first: u16,
    rw_last: u16,
    col_first: u8,
    col_last: u8,
    reserved: u16,
    rgce: Vec<u8>,
    rgcb: Vec<u8>,
}

#[derive(Clone)]
enum OwnedCellItem {
    Single {
        col: u16,
        id: u16,
        ixfe: u16,
        /// Full record bytes (header + body, plus any trailing CONTINUE for LABEL/RSTRING).
        raw: Vec<u8>,
    },
    MulBlank {
        col_first: u16,
        col_last: u16,
        xfs: Vec<u16>,
    },
    MulRk {
        col_first: u16,
        col_last: u16,
        entries: Vec<(u16, u32)>,
    },
    Formula(FormulaCell),
}

impl OwnedCellItem {
    fn col_first(&self) -> u16 {
        match self {
            Self::Single { col, .. } => *col,
            Self::MulBlank { col_first, .. } | Self::MulRk { col_first, .. } => *col_first,
            Self::Formula(f) => f.col,
        }
    }
    fn col_last(&self) -> u16 {
        match self {
            Self::Single { col, .. } => *col,
            Self::MulBlank { col_last, .. } | Self::MulRk { col_last, .. } => *col_last,
            Self::Formula(f) => f.col,
        }
    }
}

struct OwnedRowData {
    body: [u8; 16],
    had_explicit_row_rec: bool,
    items: Vec<OwnedCellItem>,
}

struct ParsedCellTable {
    ct_start: usize,
    ct_end: usize,
    index_item_idx: Option<usize>,
    dims_item_idx: Option<usize>,
    default_row_height: u16,
    default_hidden: bool,
    col_default_xfs: [Option<u16>; 256],
    orig_dbcell_count: usize,
    rows: BTreeMap<u16, OwnedRowData>,
    shrfmlas: Vec<ShrFmlaDef>,
    has_autofilter: bool,
}

fn parse_cell_table(items: &[TopItem]) -> Result<ParsedCellTable> {
    let mut index_item_idx = None;
    let mut dims_item_idx = None;
    let mut default_row_height = FALLBACK_ROW_HEIGHT_TWIPS;
    let mut default_hidden = false;
    let mut col_default_xfs = [None; 256];
    let mut has_autofilter = false;

    let mut ct_start: Option<usize> = None;
    let mut ct_end: usize = 0;

    for (idx, item) in items.iter().enumerate() {
        let TopItem::Record { id, body } = item else {
            continue;
        };
        match *id {
            INDEX => {
                ensure!(
                    index_item_idx.is_none() && body.len() >= 16 && body.len() % 4 == 0,
                    "工作表 INDEX 记录无效"
                );
                index_item_idx = Some(idx);
            }
            DIMENSIONS => {
                ensure!(dims_item_idx.is_none() && body.len() == 14, "DIMENSIONS 无效");
                dims_item_idx = Some(idx);
            }
            DEFAULTROWHEIGHT if body.len() >= 4 => {
                default_hidden = body[0] & 2 != 0;
                let h = u16le(body, 2)?;
                if h != 0 && h != 0x00FF {
                    default_row_height = h;
                }
            }
            COLINFO if body.len() >= 8 => {
                let c1 = usize::from(u16le(body, 0)?);
                let c2 = usize::from(u16le(body, 2)?).min(MAX_BIFF8_COL as usize);
                let ixfe = u16le(body, 6)?;
                if c1 <= c2 {
                    for slot in &mut col_default_xfs[c1..=c2] {
                        *slot = Some(ixfe);
                    }
                }
            }
            AUTOFILTERINFO => {
                has_autofilter = true;
            }
            _ => {}
        }

        if is_cell_table_record(*id) {
            if ct_start.is_none() {
                ct_start = Some(idx);
            }
            ct_end = idx + 1;
        } else if *id == CONTINUE && ct_start.is_some() && ct_end == idx {
            ct_end = idx + 1;
        }
    }

    let (ct_start, ct_end) = match ct_start {
        Some(s) => (s, ct_end),
        None => {
            let pos = dims_item_idx
                .map(|d| d + 1)
                .unwrap_or_else(|| items.len().saturating_sub(1));
            (pos, pos)
        }
    };

    // Ensure cell table region is contiguous.
    for (idx, item) in items[ct_start..ct_end].iter().enumerate() {
        match item {
            TopItem::Record { id, .. } if is_cell_table_record(*id) || *id == CONTINUE => {}
            _ => bail!("工作表单元格区块第 {} 项出现非单元格记录", ct_start + idx),
        }
    }

    let mut rows: BTreeMap<u16, OwnedRowData> = BTreeMap::new();
    let mut shrfmlas: Vec<ShrFmlaDef> = Vec::new();
    let mut shrfmla_by_anchor: HashMap<(u16, u16), usize> = HashMap::new();
    let mut array_anchors: HashSet<(u16, u16)> = HashSet::new();
    let mut orig_dbcell_count = 0usize;

    let mut i = ct_start;
    while i < ct_end {
        let TopItem::Record { id, body } = &items[i] else {
            unreachable!();
        };
        match *id {
            ROW => {
                ensure!(body.len() == 16, "ROW 记录长度无效");
                let rw = u16le(body, 0)?;
                let mut arr = [0u8; 16];
                arr.copy_from_slice(body);
                match rows.entry(rw) {
                    std::collections::btree_map::Entry::Vacant(v) => {
                        v.insert(OwnedRowData {
                            body: arr,
                            had_explicit_row_rec: true,
                            items: Vec::new(),
                        });
                    }
                    std::collections::btree_map::Entry::Occupied(mut o) => {
                        ensure!(!o.get().had_explicit_row_rec, "工作表存在重复 ROW 记录");
                        o.get_mut().body = arr;
                        o.get_mut().had_explicit_row_rec = true;
                    }
                }
                i += 1;
            }
            DBCELL => {
                orig_dbcell_count += 1;
                i += 1;
            }
            BLANK | RK | NUMBER | LABELSST | BOOLERR => {
                let rw = u16le(body, 0)?;
                let col = u16le(body, 2)?;
                let ixfe = u16le(body, 4)?;
                let mut raw = Vec::with_capacity(4 + body.len());
                push_rec(&mut raw, *id, body)?;
                rows.entry(rw)
                    .or_insert_with(|| OwnedRowData {
                        body: default_row_body(rw, default_row_height, default_hidden),
                        had_explicit_row_rec: false,
                        items: Vec::new(),
                    })
                    .items
                    .push(OwnedCellItem::Single {
                        col,
                        id: *id,
                        ixfe,
                        raw,
                    });
                i += 1;
            }
            LABEL | RSTRING => {
                ensure!(body.len() >= 8, "文本单元格记录截断");
                let rw = u16le(body, 0)?;
                let col = u16le(body, 2)?;
                let ixfe = u16le(body, 4)?;
                let mut raw = Vec::with_capacity(4 + body.len());
                push_rec(&mut raw, *id, body)?;
                i += 1;
                while i < ct_end {
                    if let TopItem::Record {
                        id: CONTINUE,
                        body: cbody,
                    } = &items[i]
                    {
                        push_rec(&mut raw, CONTINUE, cbody)?;
                        i += 1;
                    } else {
                        break;
                    }
                }
                rows.entry(rw)
                    .or_insert_with(|| OwnedRowData {
                        body: default_row_body(rw, default_row_height, default_hidden),
                        had_explicit_row_rec: false,
                        items: Vec::new(),
                    })
                    .items
                    .push(OwnedCellItem::Single {
                        col,
                        id: *id,
                        ixfe,
                        raw,
                    });
            }
            MULBLANK => {
                ensure!(body.len() >= 8 && (body.len() - 6) % 2 == 0, "MULBLANK 长度无效");
                let rw = u16le(body, 0)?;
                let col_first = u16le(body, 2)?;
                let col_last = u16le(body, body.len() - 2)?;
                let count = (body.len() - 6) / 2;
                let mut xfs = Vec::with_capacity(count);
                for k in 0..count {
                    xfs.push(u16le(body, 4 + k * 2)?);
                }
                rows.entry(rw)
                    .or_insert_with(|| OwnedRowData {
                        body: default_row_body(rw, default_row_height, default_hidden),
                        had_explicit_row_rec: false,
                        items: Vec::new(),
                    })
                    .items
                    .push(OwnedCellItem::MulBlank {
                        col_first,
                        col_last,
                        xfs,
                    });
                i += 1;
            }
            MULRK => {
                ensure!(body.len() >= 12 && (body.len() - 6) % 6 == 0, "MULRK 长度无效");
                let rw = u16le(body, 0)?;
                let col_first = u16le(body, 2)?;
                let col_last = u16le(body, body.len() - 2)?;
                let count = (body.len() - 6) / 6;
                let mut entries = Vec::with_capacity(count);
                for k in 0..count {
                    entries.push((u16le(body, 4 + k * 6)?, u32le(body, 6 + k * 6)?));
                }
                rows.entry(rw)
                    .or_insert_with(|| OwnedRowData {
                        body: default_row_body(rw, default_row_height, default_hidden),
                        had_explicit_row_rec: false,
                        items: Vec::new(),
                    })
                    .items
                    .push(OwnedCellItem::MulRk {
                        col_first,
                        col_last,
                        entries,
                    });
                i += 1;
            }
            FORMULA => {
                ensure!(body.len() >= 22, "FORMULA 记录截断");
                let mut payload = body.clone();
                i += 1;
                while i < ct_end {
                    if let TopItem::Record {
                        id: CONTINUE,
                        body: cbody,
                    } = &items[i]
                    {
                        payload.extend_from_slice(cbody);
                        i += 1;
                    } else {
                        break;
                    }
                }
                let rw = u16le(&payload, 0)?;
                let col = u16le(&payload, 2)?;
                let ixfe = u16le(&payload, 4)?;
                let mut cached_8 = [0u8; 8];
                cached_8.copy_from_slice(&payload[6..14]);
                let grbit = u16le(&payload, 14)?;
                let chn = u32le(&payload, 16)?;
                let cce = usize::from(u16le(&payload, 20)?);
                ensure!(22 + cce <= payload.len(), "FORMULA rgce 截断");
                let rgce = payload[22..22 + cce].to_vec();
                let rgcb = payload[22 + cce..].to_vec();

                let mut string_recs = Vec::new();
                let mut extra_aux_recs = Vec::new();
                let mut hosted_array: Option<ArrayDef> = None;

                while i < ct_end {
                    let TopItem::Record {
                        id: aux_id,
                        body: aux_body,
                    } = &items[i]
                    else {
                        break;
                    };
                    match *aux_id {
                        SHRFMLA => {
                            let mut spay = aux_body.clone();
                            i += 1;
                            while i < ct_end {
                                if let TopItem::Record {
                                    id: CONTINUE,
                                    body: cb,
                                } = &items[i]
                                {
                                    spay.extend_from_slice(cb);
                                    i += 1;
                                } else {
                                    break;
                                }
                            }
                            ensure!(spay.len() >= 10, "SHRFMLA 截断");
                            let rw_first = u16le(&spay, 0)?;
                            let rw_last = u16le(&spay, 2)?;
                            let col_first = spay[4];
                            let col_last = spay[5];
                            let reserved = u16le(&spay, 6)?;
                            let scce = usize::from(u16le(&spay, 8)?);
                            ensure!(10 + scce <= spay.len(), "SHRFMLA rgce 截断");
                            let shr_idx = shrfmlas.len();
                            shrfmlas.push(ShrFmlaDef {
                                rw_first,
                                rw_last,
                                col_first,
                                col_last,
                                reserved,
                                rgce: spay[10..10 + scce].to_vec(),
                                rgcb: spay[10 + scce..].to_vec(),
                            });
                            shrfmla_by_anchor.entry((rw_first, u16::from(col_first))).or_insert(shr_idx);
                            shrfmla_by_anchor.insert((rw, col), shr_idx);
                        }
                        ARRAY_REC => {
                            let mut apay = aux_body.clone();
                            i += 1;
                            while i < ct_end {
                                if let TopItem::Record {
                                    id: CONTINUE,
                                    body: cb,
                                } = &items[i]
                                {
                                    apay.extend_from_slice(cb);
                                    i += 1;
                                } else {
                                    break;
                                }
                            }
                            ensure!(apay.len() >= 14, "ARRAY 截断");
                            let rw_first = u16le(&apay, 0)?;
                            let rw_last = u16le(&apay, 2)?;
                            let col_first = apay[4];
                            let col_last = apay[5];
                            let mut grbit_chn = [0u8; 6];
                            grbit_chn.copy_from_slice(&apay[6..12]);
                            let acce = usize::from(u16le(&apay, 12)?);
                            ensure!(14 + acce <= apay.len(), "ARRAY rgce 截断");
                            array_anchors.insert((rw_first, u16::from(col_first)));
                            hosted_array = Some(ArrayDef {
                                rw_first,
                                rw_last,
                                col_first,
                                col_last,
                                grbit_chn,
                                rgce: apay[14..14 + acce].to_vec(),
                                rgcb: apay[14 + acce..].to_vec(),
                            });
                        }
                        TABLE_REC => {
                            push_rec(&mut extra_aux_recs, TABLE_REC, aux_body)?;
                            i += 1;
                        }
                        STRING => {
                            push_rec(&mut string_recs, STRING, aux_body)?;
                            i += 1;
                            while i < ct_end {
                                if let TopItem::Record {
                                    id: CONTINUE,
                                    body: cb,
                                } = &items[i]
                                {
                                    push_rec(&mut string_recs, CONTINUE, cb)?;
                                    i += 1;
                                } else {
                                    break;
                                }
                            }
                        }
                        _ => break,
                    }
                }

                rows.entry(rw)
                    .or_insert_with(|| OwnedRowData {
                        body: default_row_body(rw, default_row_height, default_hidden),
                        had_explicit_row_rec: false,
                        items: Vec::new(),
                    })
                    .items
                    .push(OwnedCellItem::Formula(FormulaCell {
                        col,
                        ixfe,
                        cached_8,
                        grbit,
                        chn,
                        rgce,
                        rgcb,
                        string_recs,
                        extra_aux_recs,
                        shr_id: None,
                        array_anchor: None,
                        hosted_array,
                        old_row: rw,
                    }));
            }
            other => bail!("单元格区块存在未关联到主单元格的辅助记录 0x{other:04X}"),
        }
    }

    // Second pass: resolve every PtgExp cell to its SHRFMLA or ARRAY anchor.
    for row_data in rows.values_mut() {
        for item in &mut row_data.items {
            if let OwnedCellItem::Formula(fc) = item
                && fc.rgce.len() == 5
                && fc.rgce[0] == 0x01
            {
                let ar = u16le(&fc.rgce, 1)?;
                let ac = u16le(&fc.rgce, 3)?;
                if let Some(&sid) = shrfmla_by_anchor.get(&(ar, ac)) {
                    fc.shr_id = Some(sid);
                } else if array_anchors.contains(&(ar, ac)) {
                    fc.array_anchor = Some((ar, ac));
                } else {
                    bail!("工作表公式单元格 ({}, {}) 的 PtgExp 锚点 ({}, {}) 无对应 SHRFMLA/ARRAY",
                        fc.old_row + 1, fc.col + 1, ar + 1, ac + 1);
                }
            }
        }
    }

    Ok(ParsedCellTable {
        ct_start,
        ct_end,
        index_item_idx,
        dims_item_idx,
        default_row_height,
        default_hidden,
        col_default_xfs,
        orig_dbcell_count,
        rows,
        shrfmlas,
        has_autofilter,
    })
}

/// Emit `STRING (0x0207)` (+ `CONTINUE` if > 8224 bytes) for a formula cached string value.
fn emit_formula_string_rec(out: &mut Vec<u8>, s: &str) -> Result<()> {
    let units: Vec<u16> = s.encode_utf16().collect();
    ensure!(units.len() <= 32767, "公式缓存字符串超出 32767 字符上限");
    let wide = !s.is_ascii();
    let raw: Vec<u8> = if wide {
        let mut v = Vec::with_capacity(units.len() * 2);
        for u in &units {
            v.extend_from_slice(&u.to_le_bytes());
        }
        v
    } else {
        s.as_bytes().to_vec()
    };

    if 3 + raw.len() <= MAX_BIFF_BODY {
        let mut body = Vec::with_capacity(3 + raw.len());
        body.extend_from_slice(&(units.len() as u16).to_le_bytes());
        body.push(u8::from(wide));
        body.extend_from_slice(&raw);
        push_rec(out, STRING, &body)?;
        return Ok(());
    }

    // Split across STRING + CONTINUE with leading 1-byte fHighByte on each CONTINUE.
    let mut rem = raw.as_slice();
    let mut first = true;
    while !rem.is_empty() {
        let hdr_len = if first { 3 } else { 1 };
        let mut take = rem.len().min(MAX_BIFF_BODY - hdr_len);
        if wide {
            take -= take % 2;
            if take >= 2 && take < rem.len() && (0xD8..=0xDB).contains(&rem[take - 1]) {
                take -= 2;
            }
        }
        ensure!(take > 0, "公式 STRING CONTINUE 切分失败");
        let mut body = Vec::with_capacity(hdr_len + take);
        if first {
            body.extend_from_slice(&(units.len() as u16).to_le_bytes());
            body.push(u8::from(wide));
            body.extend_from_slice(&rem[..take]);
            push_rec(out, STRING, &body)?;
            first = false;
        } else {
            body.push(u8::from(wide));
            body.extend_from_slice(&rem[..take]);
            push_rec(out, CONTINUE, &body)?;
        }
        rem = &rem[take..];
    }
    Ok(())
}

/// Emit a single `FORMULA (0x0006)` record (+ optional `SHRFMLA`/`ARRAY`/`TABLE`/`STRING`).
fn emit_formula_bundle(
    out: &mut Vec<u8>,
    rw: u16,
    fc: &FormulaCell,
    hosted_shrfmla: Option<&ShrFmlaDef>,
) -> Result<()> {
    let total_len = 22 + fc.rgce.len() + fc.rgcb.len();
    ensure!(
        total_len <= MAX_BIFF_BODY,
        "FORMULA 记录体 ({total_len} B) 超过 BIFF8 8224 字节上限"
    );
    let mut body = Vec::with_capacity(total_len);
    body.extend_from_slice(&rw.to_le_bytes());
    body.extend_from_slice(&fc.col.to_le_bytes());
    body.extend_from_slice(&fc.ixfe.to_le_bytes());
    body.extend_from_slice(&fc.cached_8);
    body.extend_from_slice(&fc.grbit.to_le_bytes());
    body.extend_from_slice(&fc.chn.to_le_bytes());
    body.extend_from_slice(&(fc.rgce.len() as u16).to_le_bytes());
    body.extend_from_slice(&fc.rgce);
    body.extend_from_slice(&fc.rgcb);
    push_rec(out, FORMULA, &body)?;

    if let Some(sf) = hosted_shrfmla {
        let slen = 10 + sf.rgce.len() + sf.rgcb.len();
        ensure!(slen <= MAX_BIFF_BODY, "SHRFMLA 记录体超过 8224 字节上限");
        let mut sbody = Vec::with_capacity(slen);
        sbody.extend_from_slice(&sf.rw_first.to_le_bytes());
        sbody.extend_from_slice(&sf.rw_last.to_le_bytes());
        sbody.push(sf.col_first);
        sbody.push(sf.col_last);
        sbody.extend_from_slice(&sf.reserved.to_le_bytes());
        sbody.extend_from_slice(&(sf.rgce.len() as u16).to_le_bytes());
        sbody.extend_from_slice(&sf.rgce);
        sbody.extend_from_slice(&sf.rgcb);
        push_rec(out, SHRFMLA, &sbody)?;
    }

    if let Some(arr) = &fc.hosted_array {
        let alen = 14 + arr.rgce.len() + arr.rgcb.len();
        ensure!(alen <= MAX_BIFF_BODY, "ARRAY 记录体超过 8224 字节上限");
        let mut abody = Vec::with_capacity(alen);
        abody.extend_from_slice(&arr.rw_first.to_le_bytes());
        abody.extend_from_slice(&arr.rw_last.to_le_bytes());
        abody.push(arr.col_first);
        abody.push(arr.col_last);
        abody.extend_from_slice(&arr.grbit_chn);
        abody.extend_from_slice(&(arr.rgce.len() as u16).to_le_bytes());
        abody.extend_from_slice(&arr.rgce);
        abody.extend_from_slice(&arr.rgcb);
        push_rec(out, ARRAY_REC, &abody)?;
    }

    if !fc.extra_aux_recs.is_empty() {
        out.extend_from_slice(&fc.extra_aux_recs);
    }
    if !fc.string_recs.is_empty() {
        out.extend_from_slice(&fc.string_recs);
    }
    Ok(())
}

/// Emit a constant cell record (`RK`, `NUMBER`, `LABELSST`, `BOOLERR`). Returns `true` iff `LABELSST`.
fn emit_constant_cell(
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
                let mut b = [0u8; 10];
                write_u16le(&mut b, 0, rw);
                write_u16le(&mut b, 2, col);
                write_u16le(&mut b, 4, ixfe);
                write_u32le(&mut b, 6, rk);
                push_rec(out, RK, &b)?;
            } else {
                let mut b = [0u8; 14];
                write_u16le(&mut b, 0, rw);
                write_u16le(&mut b, 2, col);
                write_u16le(&mut b, 4, ixfe);
                b[6..14].copy_from_slice(&n.to_le_bytes());
                push_rec(out, NUMBER, &b)?;
            }
            Ok(false)
        }
        Value::Text(s) => {
            ensure!(!s.is_empty(), "BIFF8 原包写回不支持空字符串常量单元格");
            ensure!(
                s.encode_utf16().count() <= 32767,
                "文本超出 BIFF8 32767 字符上限"
            );
            let isst = intern_sst(s.as_ref())?;
            let mut b = [0u8; 10];
            write_u16le(&mut b, 0, rw);
            write_u16le(&mut b, 2, col);
            write_u16le(&mut b, 4, ixfe);
            write_u32le(&mut b, 6, isst);
            push_rec(out, LABELSST, &b)?;
            Ok(true)
        }
        Value::Bool(v) => {
            let mut b = [0u8; 8];
            write_u16le(&mut b, 0, rw);
            write_u16le(&mut b, 2, col);
            write_u16le(&mut b, 4, ixfe);
            b[6] = u8::from(*v);
            b[7] = 0;
            push_rec(out, BOOLERR, &b)?;
            Ok(false)
        }
        Value::Error(e) => {
            let code = biff_error_code(*e).context("BIFF8 不支持该错误类型")?;
            let mut b = [0u8; 8];
            write_u16le(&mut b, 0, rw);
            write_u16le(&mut b, 2, col);
            write_u16le(&mut b, 4, ixfe);
            b[6] = code;
            b[7] = 1;
            push_rec(out, BOOLERR, &b)?;
            Ok(false)
        }
        Value::Empty => bail!("内部错误：Value::Empty 不应进入 emit_constant_cell"),
    }
}

fn emit_blank_rec(out: &mut Vec<u8>, rw: u16, col: u16, ixfe: u16) -> Result<()> {
    let mut b = [0u8; 6];
    write_u16le(&mut b, 0, rw);
    write_u16le(&mut b, 2, col);
    write_u16le(&mut b, 4, ixfe);
    push_rec(out, BLANK, &b)
}

fn emit_mulblank_rec(out: &mut Vec<u8>, rw: u16, col_first: u16, xfs: &[u16]) -> Result<()> {
    if xfs.is_empty() {
        return Ok(());
    }
    if xfs.len() == 1 {
        return emit_blank_rec(out, rw, col_first, xfs[0]);
    }
    let col_last = col_first + (xfs.len() as u16) - 1;
    let mut b = Vec::with_capacity(6 + xfs.len() * 2);
    b.extend_from_slice(&rw.to_le_bytes());
    b.extend_from_slice(&col_first.to_le_bytes());
    for &xf in xfs {
        b.extend_from_slice(&xf.to_le_bytes());
    }
    b.extend_from_slice(&col_last.to_le_bytes());
    push_rec(out, MULBLANK, &b)
}

fn emit_mulrk_rec(out: &mut Vec<u8>, rw: u16, col_first: u16, entries: &[(u16, u32)]) -> Result<()> {
    if entries.is_empty() {
        return Ok(());
    }
    if entries.len() == 1 {
        let mut b = [0u8; 10];
        write_u16le(&mut b, 0, rw);
        write_u16le(&mut b, 2, col_first);
        write_u16le(&mut b, 4, entries[0].0);
        write_u32le(&mut b, 6, entries[0].1);
        return push_rec(out, RK, &b);
    }
    let col_last = col_first + (entries.len() as u16) - 1;
    let mut b = Vec::with_capacity(6 + entries.len() * 6);
    b.extend_from_slice(&rw.to_le_bytes());
    b.extend_from_slice(&col_first.to_le_bytes());
    for &(xf, rk) in entries {
        b.extend_from_slice(&xf.to_le_bytes());
        b.extend_from_slice(&rk.to_le_bytes());
    }
    b.extend_from_slice(&col_last.to_le_bytes());
    push_rec(out, MULRK, &b)
}

/// Compile a `StructuralCellEdit::Formula` into a standalone `FormulaCell` without mutating
/// Globals `SUPBOOK`/`EXTERNSHEET`/`NAME`.
#[allow(clippy::too_many_arguments)]
fn compile_standalone_formula_cell(
    rw: u16,
    col: u16,
    ixfe: u16,
    formula: &str,
    array: bool,
    cached: &Value,
    globals: &GlobalsContext,
    cur_bof_idx: usize,
) -> Result<FormulaCell> {
    let trimmed = formula.trim().trim_start_matches('=');
    let node = crate::formula::parse(trimmed)
        .map_err(|e| anyhow!("BIFF8 公式 `{formula}` 解析失败: {e:?}"))?;
    let (mut externs, mut names, books, orig_externs_len) = globals.build_compile_seed(cur_bof_idx);
    let mut compiler = Compiler {
        sheets: &globals.bof_sheet_names,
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
    let mut rgcb = compiler.extra;

    ensure!(
        externs.entries.len() == orig_externs_len && !externs.addin && names.future.is_empty(),
        "公式 `{formula}` 需要新增全局 EXTERNSHEET 或 _xlfn 未来函数名称，无法在不改写全局表索引的情况下原包写入"
    );

    let mut string_recs = Vec::new();
    let cached_8: [u8; 8] = match cached {
        Value::Number(n) => {
            ensure!(n.is_finite(), "公式缓存值不能为 NaN 或无穷大");
            n.to_le_bytes()
        }
        Value::Bool(b) => [1, 0, u8::from(*b), 0, 0, 0, 0xFF, 0xFF],
        Value::Error(e) => {
            let code = biff_error_code(*e).context("公式缓存错误类型不受 BIFF8 支持")?;
            [2, 0, code, 0, 0, 0, 0xFF, 0xFF]
        }
        Value::Empty => [3, 0, 0, 0, 0, 0, 0xFF, 0xFF],
        Value::Text(t) => {
            emit_formula_string_rec(&mut string_recs, t.as_ref())?;
            [0, 0, 0, 0, 0, 0, 0xFF, 0xFF]
        }
    };

    let hosted_array = if array {
        let col = u8::try_from(col).context("数组公式超出 .xls 的 256 列")?;
        Some(ArrayDef {
            rw_first: rw,
            rw_last: rw,
            col_first: col,
            col_last: col,
            grbit_chn: [0; 6],
            rgce: std::mem::replace(
                &mut rgce,
                crate::xls_array::exp_token(rw, u16::from(col)).to_vec(),
            ),
            rgcb: std::mem::take(&mut rgcb),
        })
    } else {
        None
    };
    Ok(FormulaCell {
        col,
        ixfe,
        cached_8,
        grbit: 0,
        chn: 0,
        rgce,
        rgcb,
        string_recs,
        extra_aux_recs: Vec::new(),
        shr_id: None,
        array_anchor: hosted_array.is_some().then_some((rw, col)),
        hosted_array,
        old_row: rw,
    })
}

/// Emit finalized rows into 32-row blocks with exact `ROW`, `DBCELL`, `DIMENSIONS`, and resized `INDEX`.
struct BuiltRow {
    rw: u16,
    body: [u8; 16],
    emit_row_rec: bool,
    cell_bytes: Vec<u8>,
}

fn assemble_worksheet_bytes(
    pre_items: &[TopItem],
    post_items: &[TopItem],
    index_item_idx: Option<usize>,
    dims_item_idx: Option<usize>,
    emit_blocks: bool,
    built_rows: &[BuiltRow],
    sheet_min_col: Option<u16>,
    sheet_max_col: Option<u16>,
) -> Result<Vec<u8>> {
    let (rw_mic, rw_mac): (u32, u32) = match (built_rows.first(), built_rows.last()) {
        (Some(f), Some(l)) => (u32::from(f.rw), u32::from(l.rw) + 1),
        _ => (0, 0),
    };
    let (dim_col_mic, dim_col_mac): (u16, u16) = match (sheet_min_col, sheet_max_col) {
        (Some(lo), Some(hi)) => (lo, hi + 1),
        _ => (0, 0),
    };

    // MS-XLS §2.4.144 / Excel 16.0 / WPS 12.0: 32-row blocks are anchored at `rwMic`
    // (`block_idx(rw) = (rw - rwMic) / 32`, total slots = `(rwMac - rwMic).div_ceil(32)`).
    // Empty intermediate 32-row blocks emit an empty 4-byte DBCELL (`dbRtrw = 0, rgwOff = []`).
    let mut blocks: Vec<&[BuiltRow]> = Vec::new();
    if emit_blocks && !built_rows.is_empty() {
        let first_rw = built_rows[0].rw;
        let num_blocks = (rw_mac - rw_mic).div_ceil(32) as usize;
        blocks.reserve(num_blocks);
        let mut cursor = 0usize;
        for blk in 0..num_blocks {
            let start_idx = cursor;
            while cursor < built_rows.len()
                && usize::from(built_rows[cursor].rw - first_rw) / 32 == blk
            {
                cursor += 1;
            }
            blocks.push(&built_rows[start_idx..cursor]);
        }
        debug_assert_eq!(cursor, built_rows.len());
    }

    let mut out = Vec::with_capacity(4096);

    for (idx, item) in pre_items.iter().enumerate() {
        match item {
            TopItem::NestedSubstream { bytes } => out.extend_from_slice(bytes),
            TopItem::Record { id, body } => {
                if Some(idx) == index_item_idx {
                    let new_body_len = 16 + blocks.len() * 4;
                    ensure!(new_body_len <= MAX_BIFF_BODY, "INDEX 记录超出 BIFF8 8224 字节上限");
                    let mut idx_body = vec![0u8; new_body_len];
                    idx_body[0..4].copy_from_slice(&body[0..4]);
                    write_u32le(&mut idx_body, 4, rw_mic);
                    write_u32le(&mut idx_body, 8, rw_mac);
                    // Preserve WPS 1829 / Excel DefColWidth slot verbatim; biff8_reloc updates if DefColWidth.
                    idx_body[12..16].copy_from_slice(&body[12..16]);
                    push_rec(&mut out, INDEX, &idx_body)?;
                } else if Some(idx) == dims_item_idx {
                    let mut d = [0u8; 14];
                    write_u32le(&mut d, 0, rw_mic);
                    write_u32le(&mut d, 4, rw_mac);
                    write_u16le(&mut d, 8, dim_col_mic);
                    write_u16le(&mut d, 10, dim_col_mac);
                    push_rec(&mut out, DIMENSIONS, &d)?;
                } else {
                    push_rec(&mut out, *id, body)?;
                }
            }
        }
    }

    if emit_blocks {
        for block in &blocks {
            if block.is_empty() {
                push_rec(&mut out, DBCELL, &[0u8; 4])?;
                continue;
            }
            let first_row_pos = out.len();
            for row in *block {
                push_rec(&mut out, ROW, &row.body)?;
            }
            let first_row_end = first_row_pos + 20;
            let mut row_cell_starts: Vec<usize> = Vec::with_capacity(block.len());
            for row in *block {
                row_cell_starts.push(out.len());
                out.extend_from_slice(&row.cell_bytes);
            }
            let dbcell_pos = out.len();
            let db_rtrw = u32::try_from(dbcell_pos - first_row_pos).context("DBCELL dbRtrw 溢出")?;
            let mut db_body = Vec::with_capacity(4 + block.len() * 2);
            db_body.extend_from_slice(&db_rtrw.to_le_bytes());
            for (k, &start) in row_cell_starts.iter().enumerate() {
                let delta = if k == 0 {
                    start.checked_sub(first_row_end).context("DBCELL rgwOff[0] 下溢")?
                } else {
                    start
                        .checked_sub(row_cell_starts[k - 1])
                        .context("DBCELL rgwOff 下溢")?
                };
                let off = u16::try_from(delta).context("DBCELL 行单元格字节跨度超出 u16 (65535)")?;
                db_body.extend_from_slice(&off.to_le_bytes());
            }
            push_rec(&mut out, DBCELL, &db_body)?;
        }
    } else {
        for row in built_rows {
            if row.emit_row_rec {
                push_rec(&mut out, ROW, &row.body)?;
            }
            out.extend_from_slice(&row.cell_bytes);
        }
    }

    for item in post_items {
        match item {
            TopItem::NestedSubstream { bytes } => out.extend_from_slice(bytes),
            TopItem::Record { id, body } => push_rec(&mut out, *id, body)?,
        }
    }

    Ok(out)
}

// ============================================================================
// Target Worksheet Structural Row-Op Rewriter
// ============================================================================

/// Reject unsafe sheet-level features before mutating the target worksheet.
fn preflight_target_sheet_for_row_ops(items: &[TopItem], row_map: &CompiledRowMap) -> Result<()> {
    for item in items {
        let TopItem::Record { id, body } = item else {
            continue;
        };
        match *id {
            PROTECT | PASSWORD if body.len() >= 2 && u16le(body, 0)? != 0 => {
                bail!("目标工作表已受保护，不支持 BIFF8 原包插删行");
            }
            FEAT if body.len() >= 14 && u16le(body, 12)? == 2 => {
                bail!("目标工作表含增强保护（FEAT isf=2），不支持 BIFF8 原包插删行");
            }
            AUTOFILTER12 if !crate::xls_autofilter::is_modeled_filter_record(*id, body) => {
                bail!("目标工作表含颜色、动态或表格筛选（AUTOFILTER12），不支持 BIFF8 原包插删行");
            }
            SCENARIO => {
                bail!("目标工作表含方案（SCENARIO），不支持 BIFF8 原包插删行");
            }
            SCENMAN if body.len() >= 2 && u16le(body, 0)? > 0 => {
                bail!("目标工作表含方案管理器（SCENMAN），不支持 BIFF8 原包插删行");
            }
            SXVIEW if body.len() >= 8 => {
                let rw_last = u16le(body, 2)?;
                for &sh in &row_map.shifts {
                    if u32::from(rw_last) >= sh.at {
                        bail!("目标工作表包含受影响的数据透视表区域（SXVIEW），不支持 BIFF8 原包插删行");
                    }
                }
            }
            ARRAY_REC if body.len() >= 6 => {
                let mut r1 = u16le(body, 0)?;
                let mut r2 = u16le(body, 2)?;
                let one_cell = r1 == r2 && body[4] == body[5];
                for &sh in &row_map.shifts {
                    if sh.delete {
                        if sh.intersects_deleted(r1, r2) {
                            if one_cell {
                                break; // The whole array leaves with its row.
                            }
                            bail!("不能通过 BIFF8 原包删行删除与数组公式（ARRAY）重叠的行");
                        }
                    } else if u32::from(r1) < sh.at && sh.at <= u32::from(r2) {
                        bail!("不能通过 BIFF8 原包插行插入到数组公式（ARRAY）内部");
                    }
                    let (nr1, nr2) = sh
                        .map_row_range(r1, r2)?
                        .context("ARRAY 区域被删除")?;
                    r1 = nr1;
                    r2 = nr2;
                }
            }
            TABLE_REC if body.len() >= 4 => {
                let r2 = u16le(body, 2)?;
                for &sh in &row_map.shifts {
                    if u32::from(r2) >= sh.at {
                        bail!("目标工作表含模拟运算表（TABLE），不支持受影响区域的 BIFF8 原包插删行");
                    }
                }
            }
            NOTE if body.len() >= 4 => {
                let rw = u16le(body, 0)?;
                ensure!(
                    row_map.map_row(rw)?.is_some(),
                    "不能通过 BIFF8 原包删行删除包含批注（NOTE）的行"
                );
            }
            MERGEDCELLS if body.len() >= 2 => {
                let n = usize::from(u16le(body, 0)?);
                for k in 0..n {
                    let at = 2 + k * 8;
                    if at + 8 > body.len() {
                        break;
                    }
                    let mut r1 = u16le(body, at)?;
                    let mut r2 = u16le(body, at + 2)?;
                    for &sh in &row_map.shifts {
                        if sh.delete {
                            ensure!(
                                !sh.intersects_deleted(r1, r2),
                                "不能通过 BIFF8 原包删行删除与合并单元格相交的行"
                            );
                        }
                        if let Some((nr1, nr2)) = sh.map_row_range(r1, r2)? {
                            r1 = nr1;
                            r2 = nr2;
                        }
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Rewrite Escher `MSODRAWING` (+ immediate `CONTINUE`) `ClientAnchor (0xF010)` records in-place
/// across `items` (both pre-cell and post-cell top-level records) for a sequence of `RowShift`s.
fn patch_sheet_msodrawings_seq(items: &mut [TopItem], shifts: &[RowShift]) -> Result<()> {
    edit_sheet_drawings(items, &mut |anchor| {
        for &sh in shifts {
            shift_client_anchor(anchor, sh)?;
        }
        Ok(())
    })
}

/// Visit the 18-byte `ClientAnchor` of every drawing object of a worksheet.
fn edit_sheet_drawings(
    items: &mut [TopItem],
    visit: &mut impl FnMut(&mut [u8]) -> Result<()>,
) -> Result<()> {
    let mut segs: Vec<(usize, Range<usize>)> = Vec::new();
    let mut escher_buf: Vec<u8> = Vec::new();
    let mut in_mso = false;

    for (idx, item) in items.iter().enumerate() {
        match item {
            TopItem::Record { id, body } if *id == MSODRAWING => {
                in_mso = true;
                let s = escher_buf.len();
                escher_buf.extend_from_slice(body);
                segs.push((idx, s..escher_buf.len()));
            }
            TopItem::Record { id, body } if *id == CONTINUE && in_mso => {
                let s = escher_buf.len();
                escher_buf.extend_from_slice(body);
                segs.push((idx, s..escher_buf.len()));
            }
            _ => {
                in_mso = false;
            }
        }
    }

    if escher_buf.is_empty() {
        return Ok(());
    }

    walk_escher_client_anchors(&mut escher_buf, visit)?;

    for (idx, range) in segs {
        if let TopItem::Record { body, .. } = &mut items[idx] {
            body.copy_from_slice(&escher_buf[range]);
        }
    }
    Ok(())
}

/// Collect pre-shift table bottom-insert spans `(data_end, c1, c2, new_r2)` from
/// worksheet `Feature11`/`Feature12` records matching `structural.rs::extend_table_dv_for_row_insert`.
fn collect_table_dv_insert_spans<'a>(
    items: impl IntoIterator<Item = &'a TopItem>,
    shift: RowShift,
) -> Result<Vec<(u32, u32, u32, u32)>> {
    if shift.delete || shift.count == 0 {
        return Ok(Vec::new());
    }
    let mut spans = Vec::new();
    for item in items {
        let TopItem::Record { id, body } = item else {
            continue;
        };
        if *id != FEATURE11 && *id != FEATURE12 {
            continue;
        }
        ensure!(body.len() >= 35 + 64, "Feature11/Feature12 记录过短");
        let isf = u16le(body, 12)?;
        ensure!(
            isf == 5,
            "Feature11/Feature12 非超级表类型 (isf={isf})，不支持二进制插删行"
        );
        let cref2 = usize::from(u16le(body, 19)?);
        let feat_start = 27 + cref2 * 8;
        ensure!(
            cref2 >= 1 && feat_start + 64 <= body.len(),
            "Feature11/Feature12 refs 或固定头截断"
        );
        let crw_header = u32le(body, feat_start + 8)?;
        let crw_totals = u32le(body, feat_start + 12)?;
        let has_header = crw_header >= 1;
        let has_totals = crw_totals >= 1;

        for k in 0..cref2 {
            let at = 27 + k * 8;
            let r1 = u32::from(u16le(body, at)?);
            let r2 = u32::from(u16le(body, at + 2)?);
            let c1 = u32::from(u16le(body, at + 4)?);
            let c2 = u32::from(u16le(body, at + 6)?);
            if r1 > r2 || c1 > c2 || c2 > MAX_BIFF8_COL {
                continue;
            }
            let data_start = if has_header { r1 + 1 } else { r1 };
            let data_end = if has_totals { r2.saturating_sub(1) } else { r2 };
            let Some(bottom_insert) = data_end.checked_add(1) else {
                continue;
            };
            if shift.at <= r1 || shift.at != bottom_insert || data_start > data_end {
                continue;
            }
            let Some(_) = r2.checked_add(shift.count).filter(|&v| v <= MAX_BIFF8_ROW) else {
                continue;
            };
            let new_r2 = shift.at + shift.count - 1;
            if new_r2 <= MAX_BIFF8_ROW {
                spans.push((data_end, c1, c2, new_r2));
            }
        }
    }
    Ok(spans)
}

fn dv_covers_row_span(ranges: &[(u32, u32, u32, u32)], r1: u32, r2: u32, col: u32) -> bool {
    if ranges
        .iter()
        .any(|&(a, c1, b, c2)| col >= c1 && col <= c2 && a <= r1 && b >= r2)
    {
        return true;
    }
    let mut cur = r1;
    loop {
        let Some(next_end) = ranges
            .iter()
            .filter(|&&(a, c1, b, c2)| col >= c1 && col <= c2 && a <= cur && b >= cur)
            .map(|&(_, _, b, _)| b)
            .max()
        else {
            return false;
        };
        if next_end >= r2 {
            return true;
        }
        cur = next_end + 1;
    }
}

struct PendingDv {
    out_idx: usize,
    prefix: Vec<u8>,
    /// Model-order ranges `(r1, c1, r2, c2)` matching `DataValidation::ranges`.
    ranges: Vec<(u32, u32, u32, u32)>,
}

/// Mirror `structural.rs::extend_table_dv_for_row_insert` across all shifted BIFF8 `DV`
/// records in worksheet order.
fn extend_biff8_dv_for_table_row_insert(
    dvs: &mut [PendingDv],
    table_spans: &[(u32, u32, u32, u32)],
    at: u32,
) {
    if dvs.is_empty() || table_spans.is_empty() {
        return;
    }
    for &(source_row, c1, c2, new_r2) in table_spans {
        let mut col = c1;
        while col <= c2 {
            let Some(idx) = dvs
                .iter()
                .position(|d| crate::dv::in_ranges(&d.ranges, source_row, col))
            else {
                col += 1;
                continue;
            };
            if dv_covers_row_span(&dvs[idx].ranges, at, new_r2, col) {
                col += 1;
                continue;
            }
            let run_start = col;
            col += 1;
            while col <= c2 {
                let next_idx = dvs
                    .iter()
                    .position(|d| crate::dv::in_ranges(&d.ranges, source_row, col));
                if next_idx == Some(idx)
                    && !dv_covers_row_span(&dvs[idx].ranges, at, new_r2, col)
                {
                    col += 1;
                } else {
                    break;
                }
            }
            let run_end = col - 1;
            let ranges = &mut dvs[idx].ranges;
            for rect in ranges.iter_mut() {
                if rect.2 == source_row && rect.1 >= run_start && rect.3 <= run_end {
                    rect.2 = new_r2;
                }
            }
            let mut sub = run_start;
            while sub <= run_end {
                if dv_covers_row_span(ranges, at, new_r2, sub) {
                    sub += 1;
                    continue;
                }
                let sub_start = sub;
                sub += 1;
                while sub <= run_end && !dv_covers_row_span(ranges, at, new_r2, sub) {
                    sub += 1;
                }
                ranges.push((at, sub_start, new_r2, sub - 1));
            }
        }
    }
}

/// Transform non-cell-table coordinate records (`HPageBreaks`, `NOTE`, `PANE`, `SELECTION`,
/// `MERGEDCELLS`, `CONDFMT`/`CF`/`CONDFMT12`/`CF12`/`CFEx`, `DVAL`/`DV`,
/// `HLINK`/`HLinkTooltip`, `Feature11`/`Feature12`, and nested Chart `BRAI`).
fn transform_target_non_cell_items(
    items: Vec<TopItem>,
    globals: &GlobalsContext,
    target_bof_idx: usize,
    target_sheet_name: &str,
    shift: RowShift,
    table_dv_spans: &[(u32, u32, u32, u32)],
) -> Result<Vec<TopItem>> {
    enum ActiveCf {
        Keep {
            remaining: usize,
            old_anchor_r: u16,
            new_anchor_r: u16,
        },
        Drop {
            remaining: usize,
        },
    }

    #[derive(Clone, Copy)]
    struct CondFmtRelocInfo {
        br1: u16,
        br2: u16,
        bc1: u16,
        bc2: u16,
        old_anchor_r: u16,
        new_anchor_r: u16,
    }

    fn drain_cf12_continuations(
        iter: &mut std::iter::Peekable<std::vec::IntoIter<TopItem>>,
        first_body: Vec<u8>,
    ) -> Result<(Vec<u8>, Vec<usize>)> {
        let mut full = first_body;
        let mut lens = vec![full.len()];
        while let Some(next) = iter.peek() {
            match next {
                TopItem::Record { id, .. } if *id == CONTINUE => {
                    if let Some(TopItem::Record { body: cb, .. }) = iter.next() {
                        lens.push(cb.len());
                        full.extend_from_slice(&cb);
                    }
                }
                TopItem::Record { id, .. } if matches!(*id, CONTINUE_FRT | CONTINUE_FRT12) => {
                    bail!("CONDFMT12/CF12 含 ContinueFrt/ContinueFrt12，暂不支持 BIFF8 原包插删行");
                }
                _ => break,
            }
        }
        Ok((full, lens))
    }

    let mut out = Vec::with_capacity(items.len());
    let mut window_frozen = false;
    let mut in_filter12 = false;
    let mut active_cf: Option<ActiveCf> = None;
    let mut active_cf12: Option<ActiveCf> = None;
    let mut condfmt_info_by_nid: HashMap<u16, Option<CondFmtRelocInfo>> = HashMap::new();
    let mut dropped_hlinks: HashSet<(u16, u16, u16, u16)> = HashSet::new();
    // Pending DVAL buffer: (dval_body, surviving_dv_(prefix, ranges))
    let mut pending_dval: Option<(Vec<u8>, Vec<(Vec<u8>, Vec<(u32, u32, u32, u32)>)>)> = None;
    let mut emitted_dvs: Vec<PendingDv> = Vec::new();

    let flush_dval = |pending: &mut Option<(Vec<u8>, Vec<(Vec<u8>, Vec<(u32, u32, u32, u32)>)>)>,
                      out: &mut Vec<TopItem>,
                      emitted_dvs: &mut Vec<PendingDv>| {
        if let Some((mut dval_body, dvs)) = pending.take()
            && !dvs.is_empty()
        {
            write_u32le(&mut dval_body, 14, dvs.len() as u32);
            out.push(TopItem::Record {
                id: DVAL,
                body: dval_body,
            });
            for (prefix, ranges) in dvs {
                let out_idx = out.len();
                out.push(TopItem::Record {
                    id: DV,
                    body: Vec::new(),
                });
                emitted_dvs.push(PendingDv {
                    out_idx,
                    prefix,
                    ranges,
                });
            }
        }
    };

    let mut iter = items.into_iter().peekable();
    while let Some(item) = iter.next() {
        let is_dv = matches!(&item, TopItem::Record { id, .. } if *id == DV);
        if !is_dv && pending_dval.is_some() {
            flush_dval(&mut pending_dval, &mut out, &mut emitted_dvs);
        }
        if active_cf12.is_some() && !matches!(&item, TopItem::Record { id, .. } if *id == CF12) {
            bail!("CONDFMT12/CFEx(fIsCF12!=0) 缺少对应的 CF12 记录");
        }

        let continues_filter = std::mem::take(&mut in_filter12)
            && matches!(&item, TopItem::Record { id, .. } if *id == CONTINUE_FRT12);
        match item {
            // The filtered range is repeated in the header of every record.
            TopItem::Record { id, mut body } if id == AUTOFILTER12 || continues_filter => {
                ensure!(body.len() >= 12, "AUTOFILTER12 记录过短");
                let (r1, r2) = (u16le(&body, 4)?, u16le(&body, 6)?);
                let (r1, r2) = shift
                    .map_row_range_pin_bottom(r1, r2)?
                    .context("不能通过 BIFF8 原包删行清空筛选区")?;
                write_u16le(&mut body, 4, r1);
                write_u16le(&mut body, 6, r2);
                in_filter12 = true;
                out.push(TopItem::Record { id, body });
            }
            TopItem::NestedSubstream { mut bytes } => {
                // Shift any BRAI (0x1051) inside nested charts referencing target_bof_idx.
                let mut q = 0usize;
                while q < bytes.len() {
                    let (_rs, nid, br) = next_rec(&bytes, &mut q)?;
                    if nid == BRAI && br.len() >= 8 && bytes[br.start + 1] == 2 {
                        let cce = usize::from(u16le(&bytes, br.start + 6)?);
                        ensure!(br.start + 8 + cce <= br.end, "嵌套图表 BRAI 截断");
                        if cce > 0 {
                            let (rgce, rgcb) =
                                bytes[br.start + 8..br.end].split_at_mut(cce);
                            let _ = shift_rgce_in_place(
                                rgce,
                                Some(rgcb),
                                globals,
                                target_bof_idx,
                                shift,
                                false,
                                None,
                            )?;
                        }
                    }
                }
                out.push(TopItem::NestedSubstream { bytes });
            }
            TopItem::Record { id, mut body } => match id {
                WINDOW2 => {
                    if body.len() >= 2 {
                        window_frozen = (u16le(&body, 0)? & 0x0008) != 0;
                    }
                    out.push(TopItem::Record { id, body });
                }
                PANE => {
                    if window_frozen && body.len() >= 10 {
                        let y = u16le(&body, 2)?;
                        let rw_top = u16le(&body, 4)?;
                        let (ny, nrw_top) = if !shift.delete {
                            let ny = if u32::from(y) > shift.at {
                                u32::from(y)
                                    .checked_add(shift.count)
                                    .filter(|&v| v <= MAX_BIFF8_ROW)
                                    .context("插行导致冻结窗格行超出 65536 上限")? as u16
                            } else {
                                y
                            };
                            let nt = if u32::from(rw_top) > shift.at {
                                u32::from(rw_top)
                                    .checked_add(shift.count)
                                    .filter(|&v| v <= MAX_BIFF8_ROW)
                                    .context("插行导致窗格顶行超出 65536 上限")? as u16
                            } else {
                                rw_top
                            };
                            (ny, nt)
                        } else {
                            let de = shift.del_end();
                            let ny = if u32::from(y) >= de {
                                (u32::from(y) - shift.count) as u16
                            } else {
                                (shift.at.min(u32::from(y))) as u16
                            };
                            let nt = if u32::from(rw_top) >= de {
                                (u32::from(rw_top) - shift.count) as u16
                            } else {
                                (shift.at.min(u32::from(rw_top))) as u16
                            };
                            (ny, nt)
                        };
                        write_u16le(&mut body, 2, ny);
                        write_u16le(&mut body, 4, nrw_top);
                    }
                    out.push(TopItem::Record { id, body });
                }
                SELECTION => {
                    if body.len() >= 9 {
                        let rw_act = u16le(&body, 1)?;
                        let nrw_act = shift
                            .map_row(rw_act)?
                            .unwrap_or_else(|| shift.at.min(MAX_BIFF8_ROW) as u16);
                        write_u16le(&mut body, 1, nrw_act);
                        let cref = usize::from(u16le(&body, 7)?);
                        for k in 0..cref {
                            let at = 9 + k * 6;
                            if at + 6 > body.len() {
                                break;
                            }
                            let r1 = u16le(&body, at)?;
                            let r2 = u16le(&body, at + 2)?;
                            let (nr1, nr2) = match shift.map_row_range(r1, r2)? {
                                Some(pair) => pair,
                                None => {
                                    let c = shift.at.min(MAX_BIFF8_ROW) as u16;
                                    (c, c)
                                }
                            };
                            write_u16le(&mut body, at, nr1);
                            write_u16le(&mut body, at + 2, nr2);
                        }
                    }
                    out.push(TopItem::Record { id, body });
                }
                HPAGEBREAKS => {
                    ensure!(body.len() >= 2, "HPageBreaks 截断");
                    let cbrk = usize::from(u16le(&body, 0)?);
                    ensure!(body.len() == 2 + cbrk * 6, "HPageBreaks 长度无效");
                    let mut kept: Vec<(u16, u16, u16)> = Vec::with_capacity(cbrk);
                    for k in 0..cbrk {
                        let at = 2 + k * 6;
                        let rw = u16le(&body, at)?;
                        let c1 = u16le(&body, at + 2)?;
                        let c2 = u16le(&body, at + 4)?;
                        if let Some(nrw) = shift.map_row(rw)?
                            && nrw > 0
                        {
                            kept.push((nrw, c1, c2));
                        }
                    }
                    if !kept.is_empty() {
                        kept.sort_unstable_by_key(|&(r, _, _)| r);
                        kept.dedup_by_key(|x| x.0);
                        let mut nb = Vec::with_capacity(2 + kept.len() * 6);
                        nb.extend_from_slice(&(kept.len() as u16).to_le_bytes());
                        for (r, c1, c2) in kept {
                            nb.extend_from_slice(&r.to_le_bytes());
                            nb.extend_from_slice(&c1.to_le_bytes());
                            nb.extend_from_slice(&c2.to_le_bytes());
                        }
                        out.push(TopItem::Record { id, body: nb });
                    }
                }
                NOTE => {
                    ensure!(body.len() >= 4, "NOTE 记录截断");
                    let rw = u16le(&body, 0)?;
                    let nrw = shift.map_row(rw)?.context("NOTE 所在行被删除")?;
                    write_u16le(&mut body, 0, nrw);
                    out.push(TopItem::Record { id, body });
                }
                MERGEDCELLS => {
                    ensure!(body.len() >= 2, "MERGEDCELLS 截断");
                    let n = usize::from(u16le(&body, 0)?);
                    ensure!(body.len() == 2 + n * 8, "MERGEDCELLS 长度无效");
                    for k in 0..n {
                        let at = 2 + k * 8;
                        let r1 = u16le(&body, at)?;
                        let r2 = u16le(&body, at + 2)?;
                        let (nr1, nr2) = shift
                            .map_row_range(r1, r2)?
                            .context("合并单元格被删除")?;
                        write_u16le(&mut body, at, nr1);
                        write_u16le(&mut body, at + 2, nr2);
                    }
                    out.push(TopItem::Record { id, body });
                }
                CONDFMT => {
                    let mut full_body = body;
                    while let Some(TopItem::Record { id: next_id, .. }) = iter.peek() {
                        if *next_id != CONTINUE {
                            break;
                        }
                        if let Some(TopItem::Record { body: cb, .. }) = iter.next() {
                            full_body.extend_from_slice(&cb);
                        }
                    }
                    ensure!(full_body.len() >= 14, "CONDFMT 截断");
                    let ccf = usize::from(u16le(&full_body, 0)?);
                    let flags = u16le(&full_body, 2)?;
                    let nid = flags >> 1;
                    let cref = usize::from(u16le(&full_body, 12)?);
                    ensure!(
                        cref >= 1
                            && cref
                                .checked_mul(8)
                                .and_then(|n| n.checked_add(14))
                                == Some(full_body.len()),
                        "CONDFMT sqref 长度无效"
                    );
                    let mut kept: Vec<(u16, u16, u16, u16)> = Vec::with_capacity(cref);
                    let mut first_kept_old_r: Option<u16> = None;
                    for k in 0..cref {
                        let at = 14 + k * 8;
                        let r1 = u16le(&full_body, at)?;
                        let r2 = u16le(&full_body, at + 2)?;
                        let c1 = u16le(&full_body, at + 4)?;
                        let c2 = u16le(&full_body, at + 6)?;
                        if let Some((nr1, nr2)) = shift.map_row_range_pin_bottom(r1, r2)? {
                            if first_kept_old_r.is_none() {
                                first_kept_old_r = Some(first_surviving_old_row(r1.min(r2), shift));
                            }
                            kept.push((nr1, nr2, c1, c2));
                        }
                    }
                    if kept.is_empty() {
                        condfmt_info_by_nid.insert(nid, None);
                        active_cf = Some(ActiveCf::Drop { remaining: ccf });
                    } else {
                        let old_anchor_r = first_kept_old_r.unwrap();
                        let new_anchor_r = kept[0].0;
                        let mut br1 = u16::MAX;
                        let mut br2 = 0u16;
                        let mut bc1 = u16::MAX;
                        let mut bc2 = 0u16;
                        for &(r1, r2, c1, c2) in &kept {
                            br1 = br1.min(r1);
                            br2 = br2.max(r2);
                            bc1 = bc1.min(c1);
                            bc2 = bc2.max(c2);
                        }
                        let mut nb = Vec::with_capacity(14 + kept.len() * 8);
                        nb.extend_from_slice(&full_body[0..4]);
                        nb.extend_from_slice(&br1.to_le_bytes());
                        nb.extend_from_slice(&br2.to_le_bytes());
                        nb.extend_from_slice(&bc1.to_le_bytes());
                        nb.extend_from_slice(&bc2.to_le_bytes());
                        nb.extend_from_slice(&(kept.len() as u16).to_le_bytes());
                        for &(r1, r2, c1, c2) in &kept {
                            nb.extend_from_slice(&r1.to_le_bytes());
                            nb.extend_from_slice(&r2.to_le_bytes());
                            nb.extend_from_slice(&c1.to_le_bytes());
                            nb.extend_from_slice(&c2.to_le_bytes());
                        }
                        condfmt_info_by_nid.insert(
                            nid,
                            Some(CondFmtRelocInfo {
                                br1,
                                br2,
                                bc1,
                                bc2,
                                old_anchor_r,
                                new_anchor_r,
                            }),
                        );
                        active_cf = Some(ActiveCf::Keep {
                            remaining: ccf,
                            old_anchor_r,
                            new_anchor_r,
                        });
                        if nb.len() <= MAX_BIFF_BODY {
                            out.push(TopItem::Record { id, body: nb });
                        } else {
                            // Keep every 8-byte Ref8U intact across CONTINUE chunks:
                            // first chunk holds header(14) + 1026 * 8 = 8222 <= 8224,
                            // each CONTINUE chunk holds up to 1028 * 8 = 8224.
                            let first_end = 14 + 1026 * 8;
                            out.push(TopItem::Record {
                                id,
                                body: nb[..first_end].to_vec(),
                            });
                            let mut off = first_end;
                            while off < nb.len() {
                                let end = (off + MAX_BIFF_BODY).min(nb.len());
                                out.push(TopItem::Record {
                                    id: CONTINUE,
                                    body: nb[off..end].to_vec(),
                                });
                                off = end;
                            }
                        }
                    }
                }
                CF => match active_cf.as_mut() {
                    Some(ActiveCf::Drop { remaining }) => {
                        *remaining = remaining.saturating_sub(1);
                        if *remaining == 0 {
                            active_cf = None;
                        }
                    }
                    Some(ActiveCf::Keep {
                        remaining,
                        old_anchor_r,
                        new_anchor_r,
                    }) => {
                        let (f1_r, f2_r) = cf_formula_ranges(&body)?;
                        let rel = Some((*old_anchor_r, *new_anchor_r));
                        if !f1_r.is_empty() {
                            let _ = shift_rgce_in_place(
                                &mut body[f1_r],
                                None,
                                globals,
                                target_bof_idx,
                                shift,
                                true,
                                rel,
                            )?;
                        }
                        if !f2_r.is_empty() {
                            let _ = shift_rgce_in_place(
                                &mut body[f2_r],
                                None,
                                globals,
                                target_bof_idx,
                                shift,
                                true,
                                rel,
                            )?;
                        }
                        *remaining = remaining.saturating_sub(1);
                        if *remaining == 0 {
                            active_cf = None;
                        }
                        out.push(TopItem::Record { id, body });
                    }
                    None => {
                        bail!("遇到未归属 CONDFMT 的孤立 CF 记录");
                    }
                },
                CONDFMT12 => {
                    let (full_body, _) = drain_cf12_continuations(&mut iter, body)?;
                    ensure!(full_body.len() >= 26, "CONDFMT12 截断");
                    ensure!(u16le(&full_body, 0)? == CONDFMT12, "CONDFMT12 FRT 记录号不匹配");
                    let ccf = usize::from(u16le(&full_body, 12)?);
                    ensure!(ccf >= 1, "CONDFMT12 ccf 为 0");
                    let grbit = u16le(&full_body, 14)?;
                    let nid = grbit >> 1;
                    let cref = usize::from(u16le(&full_body, 24)?);
                    ensure!(
                        cref >= 1
                            && cref
                                .checked_mul(8)
                                .and_then(|n| n.checked_add(26))
                                == Some(full_body.len()),
                        "CONDFMT12 sqref 长度无效"
                    );
                    let mut kept: Vec<(u16, u16, u16, u16)> = Vec::with_capacity(cref);
                    let mut first_kept_old_r: Option<u16> = None;
                    for k in 0..cref {
                        let at = 26 + k * 8;
                        let r1 = u16le(&full_body, at)?;
                        let r2 = u16le(&full_body, at + 2)?;
                        let c1 = u16le(&full_body, at + 4)?;
                        let c2 = u16le(&full_body, at + 6)?;
                        ensure!(
                            r1 <= r2 && c1 <= c2 && u32::from(c2) <= MAX_BIFF8_COL,
                            "CONDFMT12 sqref 范围无效"
                        );
                        if let Some((nr1, nr2)) = shift.map_row_range_pin_bottom(r1, r2)? {
                            if first_kept_old_r.is_none() {
                                first_kept_old_r = Some(first_surviving_old_row(r1, shift));
                            }
                            kept.push((nr1, nr2, c1, c2));
                        }
                    }
                    if kept.is_empty() {
                        condfmt_info_by_nid.insert(nid, None);
                        active_cf12 = Some(ActiveCf::Drop { remaining: ccf });
                    } else {
                        let old_anchor_r = first_kept_old_r.unwrap();
                        let new_anchor_r = kept[0].0;
                        let mut br1 = u16::MAX;
                        let mut br2 = 0u16;
                        let mut bc1 = u16::MAX;
                        let mut bc2 = 0u16;
                        for &(r1, r2, c1, c2) in &kept {
                            br1 = br1.min(r1);
                            br2 = br2.max(r2);
                            bc1 = bc1.min(c1);
                            bc2 = bc2.max(c2);
                        }
                        let mut nb = Vec::with_capacity(26 + kept.len() * 8);
                        nb.extend_from_slice(&full_body[0..4]);
                        nb.extend_from_slice(&br1.to_le_bytes());
                        nb.extend_from_slice(&br2.to_le_bytes());
                        nb.extend_from_slice(&bc1.to_le_bytes());
                        nb.extend_from_slice(&bc2.to_le_bytes());
                        nb.extend_from_slice(&full_body[12..16]);
                        nb.extend_from_slice(&br1.to_le_bytes());
                        nb.extend_from_slice(&br2.to_le_bytes());
                        nb.extend_from_slice(&bc1.to_le_bytes());
                        nb.extend_from_slice(&bc2.to_le_bytes());
                        nb.extend_from_slice(&(kept.len() as u16).to_le_bytes());
                        for &(r1, r2, c1, c2) in &kept {
                            nb.extend_from_slice(&r1.to_le_bytes());
                            nb.extend_from_slice(&r2.to_le_bytes());
                            nb.extend_from_slice(&c1.to_le_bytes());
                            nb.extend_from_slice(&c2.to_le_bytes());
                        }
                        condfmt_info_by_nid.insert(
                            nid,
                            Some(CondFmtRelocInfo {
                                br1,
                                br2,
                                bc1,
                                bc2,
                                old_anchor_r,
                                new_anchor_r,
                            }),
                        );
                        active_cf12 = Some(ActiveCf::Keep {
                            remaining: ccf,
                            old_anchor_r,
                            new_anchor_r,
                        });
                        if nb.len() <= MAX_BIFF_BODY {
                            out.push(TopItem::Record { id, body: nb });
                        } else {
                            // Keep every 8-byte Ref8U intact across CONTINUE chunks:
                            // first chunk holds header(26) + 1024 * 8 = 8218 <= 8224,
                            // each CONTINUE chunk holds up to 1028 * 8 = 8224.
                            let first_end = 26 + 1024 * 8;
                            out.push(TopItem::Record {
                                id,
                                body: nb[..first_end].to_vec(),
                            });
                            let mut off = first_end;
                            while off < nb.len() {
                                let end = (off + MAX_BIFF_BODY).min(nb.len());
                                out.push(TopItem::Record {
                                    id: CONTINUE,
                                    body: nb[off..end].to_vec(),
                                });
                                off = end;
                            }
                        }
                    }
                }
                CF12 => {
                    let (mut full_body, chunk_lens) = drain_cf12_continuations(&mut iter, body)?;
                    match active_cf12.as_mut() {
                        Some(ActiveCf::Drop { remaining }) => {
                            // Validate strictly even when dropping so malformed CF12 fails closed.
                            let _ = parse_cf12_formula_ranges(&full_body)?;
                            *remaining = remaining.saturating_sub(1);
                            if *remaining == 0 {
                                active_cf12 = None;
                            }
                        }
                        Some(ActiveCf::Keep {
                            remaining,
                            old_anchor_r,
                            new_anchor_r,
                        }) => {
                            let _ = shift_cf12_body_in_place(
                                &mut full_body,
                                globals,
                                target_bof_idx,
                                shift,
                                true,
                                RelAnchorMode::Cf12Relative {
                                    old_r: *old_anchor_r,
                                    new_r: *new_anchor_r,
                                },
                            )?;
                            *remaining = remaining.saturating_sub(1);
                            if *remaining == 0 {
                                active_cf12 = None;
                            }
                            let mut off = 0usize;
                            for (k, clen) in chunk_lens.into_iter().enumerate() {
                                out.push(TopItem::Record {
                                    id: if k == 0 { CF12 } else { CONTINUE },
                                    body: full_body[off..off + clen].to_vec(),
                                });
                                off += clen;
                            }
                            debug_assert_eq!(off, full_body.len());
                        }
                        None => {
                            bail!("遇到未归属 CONDFMT12/CFEx 的孤立 CF12 记录");
                        }
                    }
                }
                CFEX => {
                    ensure!(body.len() >= 18, "CFEx 记录截断");
                    let f_is_cf12 = u32le(&body, 12)?;
                    let nid = u16le(&body, 16)?;
                    if f_is_cf12 != 0 {
                        ensure!(u16le(&body, 0)? == CFEX, "CFEx FRT 记录号不匹配");
                        ensure!(
                            body.len() == 18,
                            "CFEx(fIsCF12!=0) 记录长度无效: {}",
                            body.len()
                        );
                        if matches!(
                            iter.peek(),
                            Some(TopItem::Record {
                                id: CONTINUE | CONTINUE_FRT | CONTINUE_FRT12,
                                ..
                            })
                        ) {
                            bail!("CFEx(fIsCF12!=0) 含非预期 CONTINUE 记录");
                        }
                        match condfmt_info_by_nid.get(&nid) {
                            Some(Some(info)) => {
                                write_u16le(&mut body, 4, info.br1);
                                write_u16le(&mut body, 6, info.br2);
                                write_u16le(&mut body, 8, info.bc1);
                                write_u16le(&mut body, 10, info.bc2);
                                out.push(TopItem::Record { id, body });
                                active_cf12 = Some(ActiveCf::Keep {
                                    remaining: 1,
                                    old_anchor_r: info.old_anchor_r,
                                    new_anchor_r: info.new_anchor_r,
                                });
                            }
                            Some(None) => {
                                // Companion CONDFMT was completely deleted; drop CFEx and its CF12.
                                active_cf12 = Some(ActiveCf::Drop { remaining: 1 });
                            }
                            None => {
                                let r1 = u16le(&body, 4)?;
                                let r2 = u16le(&body, 6)?;
                                let c1 = u16le(&body, 8)?;
                                let c2 = u16le(&body, 10)?;
                                ensure!(
                                    r1 <= r2 && c1 <= c2 && u32::from(c2) <= MAX_BIFF8_COL,
                                    "CFEx(fIsCF12!=0) ref8 范围无效"
                                );
                                if let Some((nr1, nr2)) = shift.map_row_range_pin_bottom(r1, r2)? {
                                    write_u16le(&mut body, 4, nr1);
                                    write_u16le(&mut body, 6, nr2);
                                    out.push(TopItem::Record { id, body });
                                    active_cf12 = Some(ActiveCf::Keep {
                                        remaining: 1,
                                        old_anchor_r: first_surviving_old_row(r1, shift),
                                        new_anchor_r: nr1,
                                    });
                                } else {
                                    active_cf12 = Some(ActiveCf::Drop { remaining: 1 });
                                }
                            }
                        }
                    } else {
                        match condfmt_info_by_nid.get(&nid) {
                            Some(Some(info)) => {
                                write_u16le(&mut body, 4, info.br1);
                                write_u16le(&mut body, 6, info.br2);
                                write_u16le(&mut body, 8, info.bc1);
                                write_u16le(&mut body, 10, info.bc2);
                                out.push(TopItem::Record { id, body });
                            }
                            Some(None) => {
                                // Companion CONDFMT was completely deleted; drop CFEx too.
                            }
                            None => {
                                let r1 = u16le(&body, 4)?;
                                let r2 = u16le(&body, 6)?;
                                if let Some((nr1, nr2)) = shift.map_row_range_pin_bottom(r1, r2)? {
                                    write_u16le(&mut body, 4, nr1);
                                    write_u16le(&mut body, 6, nr2);
                                    out.push(TopItem::Record { id, body });
                                }
                            }
                        }
                    }
                }
                DVAL => {
                    ensure!(body.len() == 18, "DVAL 记录长度无效");
                    pending_dval = Some((body, Vec::new()));
                }
                DV => {
                    let (f1_r, f2_r, sqref_off) = dv_section_offsets(&body)?;
                    let cref = usize::from(u16le(&body, sqref_off)?);
                    ensure!(cref >= 1, "DV sqref 为空");
                    let mut kept: Vec<(u32, u32, u32, u32)> = Vec::with_capacity(cref);
                    let mut first_kept_old_r: Option<u16> = None;
                    for k in 0..cref {
                        let at = sqref_off + 2 + k * 8;
                        let r1 = u16le(&body, at)?;
                        let r2 = u16le(&body, at + 2)?;
                        let c1 = u16le(&body, at + 4)?;
                        let c2 = u16le(&body, at + 6)?;
                        let (nc1, nc2) = if c1 <= c2 { (c1, c2) } else { (c2, c1) };
                        if let Some((nr1, nr2)) = shift.map_row_range_pin_bottom(r1, r2)? {
                            if first_kept_old_r.is_none() {
                                first_kept_old_r = Some(first_surviving_old_row(r1.min(r2), shift));
                            }
                            kept.push((u32::from(nr1), u32::from(nc1), u32::from(nr2), u32::from(nc2)));
                        }
                    }
                    if !kept.is_empty() {
                        let rel = Some((first_kept_old_r.unwrap(), kept[0].0 as u16));
                        if !f1_r.is_empty() {
                            let _ = shift_rgce_in_place(
                                &mut body[f1_r],
                                None,
                                globals,
                                target_bof_idx,
                                shift,
                                true,
                                rel,
                            )?;
                        }
                        if !f2_r.is_empty() {
                            let _ = shift_rgce_in_place(
                                &mut body[f2_r],
                                None,
                                globals,
                                target_bof_idx,
                                shift,
                                true,
                                rel,
                            )?;
                        }
                        let prefix = body[..sqref_off].to_vec();
                        if let Some((_, ref mut list)) = pending_dval {
                            list.push((prefix, kept));
                        } else {
                            let out_idx = out.len();
                            out.push(TopItem::Record {
                                id,
                                body: Vec::new(),
                            });
                            emitted_dvs.push(PendingDv {
                                out_idx,
                                prefix,
                                ranges: kept,
                            });
                        }
                    }
                }
                HLINK => {
                    ensure!(body.len() >= 8, "HLINK 截断");
                    let r1 = u16le(&body, 0)?;
                    let r2 = u16le(&body, 2)?;
                    let c1 = u16le(&body, 4)?;
                    let c2 = u16le(&body, 6)?;
                    if let Some((nr1, nr2)) = shift.map_row_range(r1, r2)? {
                        write_u16le(&mut body, 0, nr1);
                        write_u16le(&mut body, 2, nr2);
                        if let Some(updated) =
                            rewrite_hlink_text_mark(&body, target_sheet_name, true, shift)?
                        {
                            body = updated;
                        }
                        out.push(TopItem::Record { id, body });
                    } else {
                        dropped_hlinks.insert((r1, r2, c1, c2));
                    }
                }
                HLINKTOOLTIP => {
                    ensure!(body.len() >= 10, "HLinkTooltip 截断");
                    let r1 = u16le(&body, 2)?;
                    let r2 = u16le(&body, 4)?;
                    let c1 = u16le(&body, 6)?;
                    let c2 = u16le(&body, 8)?;
                    if !dropped_hlinks.contains(&(r1, r2, c1, c2))
                        && let Some((nr1, nr2)) = shift.map_row_range(r1, r2)?
                    {
                        write_u16le(&mut body, 2, nr1);
                        write_u16le(&mut body, 4, nr2);
                        out.push(TopItem::Record { id, body });
                    }
                }
                FEATURE11 | FEATURE12 => {
                    ensure!(body.len() >= 35 + 64, "Feature11/Feature12 记录过短");
                    let isf = u16le(&body, 12)?;
                    ensure!(
                        isf == 5,
                        "Feature11/Feature12 非超级表类型 (isf={isf})，不支持二进制插删行"
                    );
                    let cref2 = usize::from(u16le(&body, 19)?);
                    let feat_start = 27 + cref2 * 8;
                    ensure!(
                        cref2 >= 1 && feat_start + 64 <= body.len(),
                        "Feature11/Feature12 refs 或固定头截断"
                    );
                    let crw_header = u32le(&body, feat_start + 8)?;
                    let crw_totals = u32le(&body, feat_start + 12)?;
                    let has_header = crw_header >= 1;
                    let has_totals = crw_totals >= 1;

                    let hdr_r1 = u16le(&body, 4)?;
                    let hdr_r2 = u16le(&body, 6)?;
                    let (nh_r1, nh_r2) =
                        shift.map_table_range(hdr_r1, hdr_r2, has_header, has_totals)?;
                    write_u16le(&mut body, 4, nh_r1);
                    write_u16le(&mut body, 6, nh_r2);

                    for k in 0..cref2 {
                        let at = 27 + k * 8;
                        let r1 = u16le(&body, at)?;
                        let r2 = u16le(&body, at + 2)?;
                        let (nr1, nr2) = shift.map_table_range(r1, r2, has_header, has_totals)?;
                        write_u16le(&mut body, at, nr1);
                        write_u16le(&mut body, at + 2, nr2);
                    }
                    out.push(TopItem::Record { id, body });
                }
                _ => out.push(TopItem::Record { id, body }),
            },
        }
    }

    ensure!(
        active_cf12.is_none(),
        "工作表结尾处存在未闭合的 CONDFMT12/CFEx(fIsCF12!=0) 记录"
    );
    flush_dval(&mut pending_dval, &mut out, &mut emitted_dvs);

    if !shift.delete && !table_dv_spans.is_empty() && !emitted_dvs.is_empty() {
        extend_biff8_dv_for_table_row_insert(&mut emitted_dvs, table_dv_spans, shift.at);
    }

    for dv in emitted_dvs {
        let cref =
            u16::try_from(dv.ranges.len()).context("改写后的 DV sqref 数量超出 BIFF8 u16 上限")?;
        let body_len = dv
            .prefix
            .len()
            .checked_add(2)
            .and_then(|v| v.checked_add(dv.ranges.len().checked_mul(8)?))
            .context("改写后的 DV 记录长度溢出")?;
        ensure!(
            body_len <= MAX_BIFF_BODY,
            "改写后的 DV 记录超出 BIFF8 8224 字节上限"
        );
        let mut nb = Vec::with_capacity(body_len);
        nb.extend_from_slice(&dv.prefix);
        nb.extend_from_slice(&cref.to_le_bytes());
        for &(r1, c1, r2, c2) in &dv.ranges {
            ensure!(
                r1 <= r2 && r2 <= MAX_BIFF8_ROW && c1 <= c2 && c2 <= MAX_BIFF8_COL,
                "改写后的 DV 区域超出 BIFF8 坐标上限"
            );
            nb.extend_from_slice(&(r1 as u16).to_le_bytes());
            nb.extend_from_slice(&(r2 as u16).to_le_bytes());
            nb.extend_from_slice(&(c1 as u16).to_le_bytes());
            nb.extend_from_slice(&(c2 as u16).to_le_bytes());
        }
        if let TopItem::Record { body, .. } = &mut out[dv.out_idx] {
            *body = nb;
        }
    }

    Ok(out)
}

/// Apply a sequence of whole-row `RowShift`s to the target worksheet substream in a single
/// parse + single cell-table rewrite + single assembly pass, returning
/// `(rewritten_sheet_bytes, sst_ref_delta, target_has_autofilter)`.
#[cfg(test)]
fn rewrite_target_sheet_for_row_op(
    sheet_bytes: &[u8],
    globals: &GlobalsContext,
    target_bof_idx: usize,
    target_sheet_name: &str,
    shift: RowShift,
) -> Result<(Vec<u8>, i64, bool)> {
    let row_map = CompiledRowMap::compile(&[shift]);
    rewrite_target_sheet_for_row_ops(
        sheet_bytes,
        globals,
        target_bof_idx,
        target_sheet_name,
        &row_map,
    )
}

fn rewrite_target_sheet_for_row_ops(
    sheet_bytes: &[u8],
    globals: &GlobalsContext,
    target_bof_idx: usize,
    target_sheet_name: &str,
    row_map: &CompiledRowMap,
) -> Result<(Vec<u8>, i64, bool)> {
    let shifts = &row_map.shifts;
    let mut top_items = parse_top_items(sheet_bytes)?;
    preflight_target_sheet_for_row_ops(&top_items, row_map)?;

    // Patch MSODRAWING ClientAnchor (0xF010) records across the entire worksheet
    // (this also enforces the DeleteRows guard on non-Absolute ClientAnchors!).
    patch_sheet_msodrawings_seq(&mut top_items, shifts)?;

    let parsed = parse_cell_table(&top_items)?;
    let has_autofilter = parsed.has_autofilter;
    let emit_blocks = parsed.index_item_idx.is_some() || parsed.orig_dbcell_count > 0;

    // 1. Shift rows in one pass via CompiledRowMap & track SST ref delta for deleted LABELSST cells.
    let mut shifted_rows: BTreeMap<u16, OwnedRowData> = BTreeMap::new();
    let mut sst_ref_delta: i64 = 0;

    // Track initial SHRFMLA member coordinates per shr_id: (orig_r, col)
    // (including members that may be deleted at step > 0 so multi-step SHRFMLA evolution matches
    // sequential replay bit-for-bit).
    let mut shr_init_members: Vec<Vec<(u16, u16)>> = vec![Vec::new(); parsed.shrfmlas.len()];

    for (old_rw, mut row_data) in parsed.rows {
        for item in &row_data.items {
            if let OwnedCellItem::Formula(fc) = item
                && let Some(sid) = fc.shr_id
            {
                shr_init_members[sid].push((old_rw, fc.col));
            }
        }

        let Some(new_rw) = row_map.map_row(old_rw)? else {
            // Row deleted at some step: verify any formula that lived through an earlier step
            // (preserving exact sequential error/overflow semantics) and decrement SST.cstTotal.
            let del_step = row_map.deleted_step(old_rw).unwrap_or(0);
            let pre_shifts = &shifts[..del_step];
            let has_pre_insert = pre_shifts.iter().any(|s| !s.delete);
            for item in &mut row_data.items {
                match item {
                    OwnedCellItem::Single { id, .. } if *id == LABELSST => {
                        sst_ref_delta -= 1;
                    }
                    OwnedCellItem::Formula(fc)
                        if del_step > 0 && fc.shr_id.is_none() && fc.array_anchor.is_none() =>
                    {
                        if has_pre_insert || fc.rgce.contains(&0x18) {
                            let pre_map = CompiledRowMap::compile(pre_shifts);
                            let _ = shift_rgce_in_place_seq(
                                &mut fc.rgce,
                                Some(&mut fc.rgcb),
                                globals,
                                target_bof_idx,
                                &pre_map,
                                true,
                            )?;
                        }
                    }
                    _ => {}
                }
            }
            continue;
        };

        // Update ROW.rw in header body.
        write_u16le(&mut row_data.body, 0, new_rw);

        // Update embedded rw field in Single raw records.
        for item in &mut row_data.items {
            if let OwnedCellItem::Single { raw, .. } = item {
                // Record header is 4 bytes; rw is always at body[0..2] == raw[4..6].
                write_u16le(raw, 4, new_rw);
            }
        }
        shifted_rows.insert(new_rw, row_data);
    }

    // 2. Plan SHRFMLA survival / splitting / materialization across all steps in `shifts`.
    //    - `hosted_shrfmlas[(new_r, col)] = ShrFmlaDef` to emit immediately after that FORMULA cell
    //    - `ptg_exp_override[(new_r, col)] = (anchor_new_r, anchor_col)` for shared members
    //    - `materialized_rgce[(new_r, col)] = (rgce, rgcb)` for unshared cells
    let mut hosted_shrfmlas: HashMap<(u16, u16), ShrFmlaDef> = HashMap::new();
    let mut ptg_exp_override: HashMap<(u16, u16), (u16, u16)> = HashMap::new();
    let mut materialized_rgce: HashMap<(u16, u16), (Vec<u8>, Vec<u8>)> = HashMap::new();
    let mut suffix_maps: Vec<Option<CompiledRowMap>> = vec![None; shifts.len()];

    for (sid, init_def) in parsed.shrfmlas.iter().enumerate() {
        if shr_init_members[sid].is_empty() {
            continue;
        }
        let mut active_groups: Vec<(ShrFmlaDef, Vec<(u16, u16)>)> =
            vec![(init_def.clone(), std::mem::take(&mut shr_init_members[sid]))];

        for (step_idx, &sh) in shifts.iter().enumerate() {
            let mut next_groups: Vec<(ShrFmlaDef, Vec<(u16, u16)>)> = Vec::new();
            for (def, cur_members) in active_groups {
                let mut surviving: Vec<(u16, u16, u16)> = Vec::with_capacity(cur_members.len());
                for (cur_r, col) in cur_members {
                    if let Some(nr) = sh.map_row(cur_r)? {
                        surviving.push((cur_r, nr, col));
                    }
                }
                if surviving.is_empty() {
                    continue;
                }
                let orig_origin = (def.rw_first, u16::from(def.col_first));

                // Split strictly inside SHRFMLA on InsertRows so inserted blank/edited rows never create a gap.
                let mut groups: Vec<Vec<(u16, u16, u16)>> = Vec::new();
                if !sh.delete
                    && u32::from(def.rw_first) < sh.at
                    && sh.at <= u32::from(def.rw_last)
                {
                    let mut top = Vec::new();
                    let mut bot = Vec::new();
                    for &m in &surviving {
                        if u32::from(m.0) < sh.at {
                            top.push(m);
                        } else {
                            bot.push(m);
                        }
                    }
                    if !top.is_empty() {
                        groups.push(top);
                    }
                    if !bot.is_empty() {
                        groups.push(bot);
                    }
                } else {
                    groups.push(surviving);
                }

                for mut grp in groups {
                    grp.sort_unstable_by_key(|&(_, nr, c)| (nr, c));
                    let min_new_r = grp.iter().map(|&(_, nr, _)| nr).min().unwrap();
                    let max_new_r = grp.iter().map(|&(_, nr, _)| nr).max().unwrap();
                    let min_c = grp.iter().map(|&(_, _, c)| c).min().unwrap();
                    let max_c = grp.iter().map(|&(_, _, c)| c).max().unwrap();
                    let top_left = grp
                        .iter()
                        .find(|&&(_, nr, c)| nr == min_new_r && c == min_c)
                        .copied();

                    let uniform = if let Some((tl_old_r, _, tl_c)) = top_left {
                        try_shift_shrfmla_uniform(
                            &def.rgce,
                            &def.rgcb,
                            orig_origin,
                            (tl_old_r, tl_c),
                            &grp,
                            globals,
                            target_bof_idx,
                            sh,
                        )?
                    } else {
                        None
                    };

                    if let Some((new_rgce, new_rgcb)) = uniform {
                        let new_def = ShrFmlaDef {
                            rw_first: min_new_r,
                            rw_last: max_new_r,
                            col_first: min_c as u8,
                            col_last: max_c as u8,
                            reserved: def.reserved,
                            rgce: new_rgce,
                            rgcb: new_rgcb,
                        };
                        let next_members = grp.into_iter().map(|(_, nr, c)| (nr, c)).collect();
                        next_groups.push((new_def, next_members));
                    } else {
                        // Materialize every surviving member of this group into a standalone FORMULA cell,
                        // then advance each surviving member through any remaining shifts.
                        let rem_idx = step_idx + 1;
                        let rem_map = if rem_idx < shifts.len() {
                            Some(
                                suffix_maps[rem_idx]
                                    .get_or_insert_with(|| CompiledRowMap::compile(&shifts[rem_idx..]))
                                    .clone(),
                            )
                        } else {
                            None
                        };
                        for &(old_r, nr, c) in &grp {
                            let (mut m_rgce, mut m_rgcb) = materialize_shrfmla_for_cell(
                                &def.rgce,
                                &def.rgcb,
                                orig_origin,
                                (old_r, c),
                                globals,
                                target_bof_idx,
                                Some(sh),
                            )?;
                            if let Some(ref rmap) = rem_map {
                                if let Some(final_r) = rmap.map_row(nr)? {
                                    let _ = shift_rgce_in_place_seq(
                                        &mut m_rgce,
                                        Some(&mut m_rgcb),
                                        globals,
                                        target_bof_idx,
                                        rmap,
                                        true,
                                    )?;
                                    materialized_rgce.insert((final_r, c), (m_rgce, m_rgcb));
                                } else if let Some(rel_del) = rmap.deleted_step(nr)
                                    && rel_del > 0
                                    && rmap.shifts[..rel_del].iter().any(|s| !s.delete)
                                {
                                    let pre_map = CompiledRowMap::compile(&rmap.shifts[..rel_del]);
                                    let _ = shift_rgce_in_place_seq(
                                        &mut m_rgce,
                                        Some(&mut m_rgcb),
                                        globals,
                                        target_bof_idx,
                                        &pre_map,
                                        true,
                                    )?;
                                }
                            } else {
                                materialized_rgce.insert((nr, c), (m_rgce, m_rgcb));
                            }
                        }
                    }
                }
            }
            active_groups = next_groups;
            if active_groups.is_empty() {
                break;
            }
        }

        for (final_def, final_members) in active_groups {
            let anchor = (final_def.rw_first, u16::from(final_def.col_first));
            hosted_shrfmlas.insert(anchor, final_def);
            for (nr, c) in final_members {
                ptg_exp_override.insert((nr, c), anchor);
            }
        }
    }

    // 3. Shift standalone FORMULA, surviving ARRAY, and serialize each row's cell bytes.
    let mut built_rows: Vec<BuiltRow> = Vec::with_capacity(shifted_rows.len());
    let mut sheet_min_col: Option<u16> = None;
    let mut sheet_max_col: Option<u16> = None;

    for (rw, mut row_data) in shifted_rows {
        row_data.items.sort_by_key(OwnedCellItem::col_first);
        let mut cell_bytes = Vec::new();
        let mut row_min_col: Option<u16> = None;
        let mut row_max_col: Option<u16> = None;

        for item in &mut row_data.items {
            let cf = item.col_first();
            let cl = item.col_last();
            row_min_col = Some(row_min_col.map_or(cf, |m| m.min(cf)));
            row_max_col = Some(row_max_col.map_or(cl, |m| m.max(cl)));

            match item {
                OwnedCellItem::Single { raw, .. } => {
                    cell_bytes.extend_from_slice(raw);
                }
                OwnedCellItem::MulBlank { col_first, xfs, .. } => {
                    emit_mulblank_rec(&mut cell_bytes, rw, *col_first, xfs)?;
                }
                OwnedCellItem::MulRk { col_first, entries, .. } => {
                    emit_mulrk_rec(&mut cell_bytes, rw, *col_first, entries)?;
                }
                OwnedCellItem::Formula(fc) => {
                    let key = (rw, fc.col);
                    let host_sf = hosted_shrfmlas.get(&key);
                    if let Some(&(ar, ac)) = ptg_exp_override.get(&key) {
                        fc.rgce = vec![0x01, ar as u8, (ar >> 8) as u8, ac as u8, (ac >> 8) as u8];
                        fc.rgcb.clear();
                    } else if let Some((m_rgce, m_rgcb)) = materialized_rgce.remove(&key) {
                        fc.rgce = m_rgce;
                        fc.rgcb = m_rgcb;
                        // Clear fShrFmla (0x0008) bit in FORMULA.grbit when unsharing.
                        fc.grbit &= !0x0008;
                    } else if let Some((ar, ac)) = fc.array_anchor {
                        let nar = row_map.map_row(ar)?.context("ARRAY 锚点行被删除")?;
                        fc.rgce = vec![0x01, nar as u8, (nar >> 8) as u8, ac as u8, (ac >> 8) as u8];
                        if let Some(arr) = fc.hosted_array.as_mut() {
                            let (nr1, nr2) = row_map
                                .map_row_range(arr.rw_first, arr.rw_last)?
                                .context("ARRAY 区域被删除")?;
                            arr.rw_first = nr1;
                            arr.rw_last = nr2;
                            let _ = shift_rgce_in_place_seq(
                                &mut arr.rgce,
                                Some(&mut arr.rgcb),
                                globals,
                                target_bof_idx,
                                row_map,
                                true,
                            )?;
                        }
                    } else if !fc.rgce.is_empty() {
                        let _ = shift_rgce_in_place_seq(
                            &mut fc.rgce,
                            Some(&mut fc.rgcb),
                            globals,
                            target_bof_idx,
                            row_map,
                            true,
                        )?;
                    }
                    emit_formula_bundle(&mut cell_bytes, rw, fc, host_sf)?;
                }
            }
        }

        if let (Some(lo), Some(hi)) = (row_min_col, row_max_col) {
            write_u16le(&mut row_data.body, 2, lo);
            write_u16le(&mut row_data.body, 4, hi + 1);
            sheet_min_col = Some(sheet_min_col.map_or(lo, |m| m.min(lo)));
            sheet_max_col = Some(sheet_max_col.map_or(hi, |m| m.max(hi)));
        } else {
            write_u16le(&mut row_data.body, 2, 0);
            write_u16le(&mut row_data.body, 4, 0);
        }

        if row_data.had_explicit_row_rec || !cell_bytes.is_empty() {
            built_rows.push(BuiltRow {
                rw,
                body: row_data.body,
                emit_row_rec: emit_blocks || row_data.had_explicit_row_rec,
                cell_bytes,
            });
        }
    }

    // 4. Transform pre-cell and post-cell coordinate records across each shift in exact order
    //    (non-cell records are tiny, so running exact step order guarantees 100% parity for
    //    CONDFMT/CF/CONDFMT12/CF12/CFEx, DVAL/DV + Feature11/12 table extension, HLINK, PANE, etc.).
    let mut pre_items: Vec<TopItem> = top_items[..parsed.ct_start].to_vec();
    let mut post_items: Vec<TopItem> = top_items[parsed.ct_end..].to_vec();
    for &sh in shifts {
        let table_dv_spans =
            collect_table_dv_insert_spans(pre_items.iter().chain(post_items.iter()), sh)?;
        pre_items = transform_target_non_cell_items(
            pre_items,
            globals,
            target_bof_idx,
            target_sheet_name,
            sh,
            &table_dv_spans,
        )?;
        post_items = transform_target_non_cell_items(
            post_items,
            globals,
            target_bof_idx,
            target_sheet_name,
            sh,
            &table_dv_spans,
        )?;
    }

    // Re-locate INDEX and DIMENSIONS indices inside `pre_items` (in case HPageBreaks was dropped).
    let new_index_idx = pre_items
        .iter()
        .position(|it| matches!(it, TopItem::Record { id, .. } if *id == INDEX));
    let new_dims_idx = pre_items
        .iter()
        .position(|it| matches!(it, TopItem::Record { id, .. } if *id == DIMENSIONS));

    let out_bytes = assemble_worksheet_bytes(
        &pre_items,
        &post_items,
        new_index_idx,
        new_dims_idx,
        emit_blocks,
        &built_rows,
        sheet_min_col,
        sheet_max_col,
    )?;

    Ok((out_bytes, sst_ref_delta, has_autofilter))
}

// ============================================================================
// Post-Structural Cell Edit Pass (Constants + Standalone Formulas)
// ============================================================================

enum RowWriteOp<'a> {
    Edit(&'a StructuralCellEdit, Option<u16>),
    StyledBlank(u16),
}

fn lookup_cell_ixfe(parsed: &ParsedCellTable, orig_row: u16, col: u16) -> u16 {
    let mut row_xf = None;
    if let Some(row_data) = parsed.rows.get(&orig_row) {
        row_xf = row_default_xf(&row_data.body);
        for item in &row_data.items {
            match item {
                OwnedCellItem::Single { col: c, ixfe, .. } if *c == col => return *ixfe,
                OwnedCellItem::MulBlank {
                    col_first,
                    col_last,
                    xfs,
                } if (*col_first..=*col_last).contains(&col) => {
                    return xfs[usize::from(col - *col_first)];
                }
                OwnedCellItem::MulRk {
                    col_first,
                    col_last,
                    entries,
                } if (*col_first..=*col_last).contains(&col) => {
                    return entries[usize::from(col - *col_first)].0;
                }
                OwnedCellItem::Formula(fc) if fc.col == col => return fc.ixfe,
                _ => {}
            }
        }
    }
    row_xf
        .or(parsed.col_default_xfs[usize::from(col)])
        .unwrap_or(DEFAULT_CELL_XF)
}

fn resolve_sheet_style_origins_with_layout(
    wb_stream: &[u8],
    layout: &WorkbookLayout,
    globals: &GlobalsContext,
    sheet_names: &[String],
    sheet_style_origins: &[HashMap<(u32, u32), u16>],
) -> Result<Vec<HashMap<(u16, u16), u16>>> {
    let mut resolved = vec![HashMap::new(); sheet_names.len()];
    if sheet_style_origins.iter().all(|m| m.is_empty()) {
        return Ok(resolved);
    }
    ensure!(
        globals.ws_to_bof.len() == sheet_names.len(),
        "工作表数量不匹配（BIFF8={}，请求={}）",
        globals.ws_to_bof.len(),
        sheet_names.len()
    );
    for (ws_idx, origins) in sheet_style_origins.iter().enumerate() {
        if origins.is_empty() {
            continue;
        }
        let stream_order = globals.ws_to_stream[ws_idx];
        let sub = &layout.substreams[stream_order];
        let top_items = parse_top_items(&wb_stream[sub.range.clone()])?;
        let parsed = parse_cell_table(&top_items)?;
        for (&(dst_r, dst_c), &orig_row) in origins {
            ensure!(
                dst_r <= MAX_BIFF8_ROW && dst_c <= MAX_BIFF8_COL,
                "样式继承目标坐标 ({}, {}) 超出 BIFF8 65536×256 上限",
                dst_r + 1,
                dst_c + 1
            );
            let ixfe = lookup_cell_ixfe(&parsed, orig_row, dst_c as u16);
            resolved[ws_idx].insert((dst_r as u16, dst_c as u16), ixfe);
        }
    }
    Ok(resolved)
}

#[cfg(test)]
fn resolve_sheet_style_origins(
    wb_stream: &[u8],
    sheet_names: &[String],
    sheet_style_origins: &[HashMap<(u32, u32), u16>],
) -> Result<Vec<HashMap<(u16, u16), u16>>> {
    if sheet_style_origins.iter().all(|m| m.is_empty()) {
        return Ok(vec![HashMap::new(); sheet_names.len()]);
    }
    let layout = WorkbookLayout::parse(wb_stream)?;
    let globals = GlobalsContext::parse(wb_stream, &layout)?;
    resolve_sheet_style_origins_with_layout(wb_stream, &layout, &globals, sheet_names, sheet_style_origins)
}

/// Apply post-structural `StructuralCellEdit`s (`Constant` and `Formula`) to a single worksheet
/// substream, preserving styles (`ixfe`), inheriting pre-op template `ixfe` for requested cells,
/// splitting `MULRK`/`MULBLANK`, cleanly detaching any edited `SHRFMLA` member, and recompiling
/// new/modified standalone `FORMULA` records.
fn rewrite_sheet_with_edits(
    sheet_bytes: &[u8],
    edits: &HashMap<(u32, u32), StructuralCellEdit>,
    style_xfs: &HashMap<(u16, u16), u16>,
    globals: &GlobalsContext,
    cur_bof_idx: usize,
    xf_locked: &[bool],
    intern_sst: &mut dyn FnMut(&str) -> Result<u32>,
) -> Result<(Vec<u8>, i64)> {
    let top_items = parse_top_items(sheet_bytes)?;

    // Check sheet protection for edits on locked cells.
    let mut sheet_protected = false;
    for item in &top_items {
        if let TopItem::Record { id, body } = item {
            if matches!(*id, PROTECT | PASSWORD) && body.len() >= 2 && u16le(body, 0)? != 0 {
                sheet_protected = true;
            }
            if *id == FEAT && body.len() >= 14 && u16le(body, 12)? == 2 {
                bail!("工作表含增强保护（FEAT isf=2），不支持原包编辑");
            }
        }
    }

    let check_unlocked = |ixfe: u16| -> Result<()> {
        if sheet_protected && xf_locked.get(usize::from(ixfe)).copied().unwrap_or(true) {
            bail!("工作表已受保护，无法修改锁定单元格");
        }
        Ok(())
    };

    let mut edits_by_row: BTreeMap<u16, BTreeMap<u16, RowWriteOp<'_>>> = BTreeMap::new();
    for (&(r, c), edit) in edits {
        ensure!(
            r <= MAX_BIFF8_ROW && c <= MAX_BIFF8_COL,
            "单元格 ({}, {}) 超出 BIFF8 65536×256 上限",
            r + 1,
            c + 1
        );
        let rw = r as u16;
        let col = c as u16;
        let xf_override = style_xfs.get(&(rw, col)).copied();
        edits_by_row
            .entry(rw)
            .or_default()
            .insert(col, RowWriteOp::Edit(edit, xf_override));
    }
    for (&(rw, col), &ixfe) in style_xfs {
        ensure!(
            u32::from(col) <= MAX_BIFF8_COL,
            "样式单元格 ({}, {}) 超出 BIFF8 列上限",
            u32::from(rw) + 1,
            u32::from(col) + 1
        );
        edits_by_row
            .entry(rw)
            .or_default()
            .entry(col)
            .or_insert(RowWriteOp::StyledBlank(ixfe));
    }

    let mut parsed = parse_cell_table(&top_items)?;
    let emit_blocks = parsed.index_item_idx.is_some() || parsed.orig_dbcell_count > 0;

    // Identify any SHRFMLA group touched by an edit: materialize all its untouched members into
    // standalone FORMULA cells so detaching/overwriting a member never leaves a dangling PtgExp.
    let mut touched_shrs: HashSet<usize> = HashSet::new();
    for (&rw, row_data) in &parsed.rows {
        let Some(row_edits) = edits_by_row.get(&rw) else {
            continue;
        };
        for item in &row_data.items {
            if let OwnedCellItem::Formula(fc) = item
                && matches!(row_edits.get(&fc.col), Some(RowWriteOp::Edit(..)))
            {
                if fc.array_anchor.is_some() || fc.hosted_array.is_some() || !fc.extra_aux_recs.is_empty() {
                    bail!("不支持通过原包编辑改写数组公式或模拟运算表单元格 ({}, {})", rw + 1, fc.col + 1);
                }
                if let Some(sid) = fc.shr_id {
                    touched_shrs.insert(sid);
                }
            }
        }
    }

    // Ensure every row's items are sorted by column before picking SHRFMLA host positions.
    for row_data in parsed.rows.values_mut() {
        row_data.items.sort_by_key(OwnedCellItem::col_first);
    }

    // Track untouched SHRFMLA hosts: (rw_first, col_first) or host cell -> ShrFmlaDef
    let mut untouched_shr_hosts: HashMap<(u16, u16), ShrFmlaDef> = HashMap::new();
    if !parsed.shrfmlas.is_empty() {
        let mut shr_first_cell: Vec<Option<(u16, u16)>> = vec![None; parsed.shrfmlas.len()];
        for (&rw, row_data) in &parsed.rows {
            for item in &row_data.items {
                if let OwnedCellItem::Formula(fc) = item
                    && let Some(sid) = fc.shr_id
                    && !touched_shrs.contains(&sid)
                    && shr_first_cell[sid].is_none()
                {
                    shr_first_cell[sid] = Some((rw, fc.col));
                }
            }
        }
        for (sid, host) in shr_first_cell.into_iter().enumerate() {
            if let Some(pos) = host {
                untouched_shr_hosts.insert(pos, parsed.shrfmlas[sid].clone());
            }
        }
    }

    // Materialize untouched members of any touched SHRFMLA.
    if !touched_shrs.is_empty() {
        for (&rw, row_data) in &mut parsed.rows {
            for item in &mut row_data.items {
                if let OwnedCellItem::Formula(fc) = item
                    && let Some(sid) = fc.shr_id
                    && touched_shrs.contains(&sid)
                {
                    let def = &parsed.shrfmlas[sid];
                    let (m_rgce, m_rgcb) = materialize_shrfmla_for_cell(
                        &def.rgce,
                        &def.rgcb,
                        (def.rw_first, u16::from(def.col_first)),
                        (rw, fc.col),
                        globals,
                        cur_bof_idx,
                        None,
                    )?;
                    fc.rgce = m_rgce;
                    fc.rgcb = m_rgcb;
                    fc.grbit &= !0x0008;
                    fc.shr_id = None;
                }
            }
        }
    }

    // Ensure brand-new rows exist for any non-Empty edits or styled blanks targeting rows not yet in `parsed.rows`.
    for (&rw, row_edits) in &edits_by_row {
        if parsed.rows.contains_key(&rw) {
            continue;
        }
        let has_material = row_edits.values().any(|op| match op {
            RowWriteOp::StyledBlank(_) => true,
            RowWriteOp::Edit(e, xf_override) => {
                !matches!(e, StructuralCellEdit::Constant(Value::Empty)) || xf_override.is_some()
            }
        });
        if !has_material {
            continue;
        }
        parsed.rows.insert(
            rw,
            OwnedRowData {
                body: default_row_body(rw, parsed.default_row_height, parsed.default_hidden),
                had_explicit_row_rec: emit_blocks,
                items: Vec::new(),
            },
        );
    }

    let mut built_rows: Vec<BuiltRow> = Vec::with_capacity(parsed.rows.len());
    let mut sst_ref_delta: i64 = 0;
    let mut sheet_min_col: Option<u16> = None;
    let mut sheet_max_col: Option<u16> = None;

    for (rw, mut row_data) in parsed.rows {
        row_data.items.sort_by_key(OwnedCellItem::col_first);
        let row_xf = row_default_xf(&row_data.body);
        let mut cell_bytes = Vec::new();
        let mut row_min_col: Option<u16> = None;
        let mut row_max_col: Option<u16> = None;

        let mut mark_cols = |c1: u16, c2: u16| {
            row_min_col = Some(row_min_col.map_or(c1, |m| m.min(c1)));
            row_max_col = Some(row_max_col.map_or(c2, |m| m.max(c2)));
        };

        let emit_edit = |out: &mut Vec<u8>,
                         col: u16,
                         ixfe: u16,
                         edit: &StructuralCellEdit,
                         was_labelsst: bool,
                         sst_delta: &mut i64,
                         intern: &mut dyn FnMut(&str) -> Result<u32>|
         -> Result<bool> {
            check_unlocked(ixfe)?;
            match edit {
                StructuralCellEdit::Constant(Value::Empty) => {
                    if was_labelsst {
                        *sst_delta -= 1;
                    }
                    let col_xf = parsed.col_default_xfs[usize::from(col)];
                    if should_keep_blank_on_clear(ixfe, row_xf, col_xf) {
                        emit_blank_rec(out, rw, col, ixfe)?;
                        Ok(true)
                    } else {
                        Ok(false)
                    }
                }
                StructuralCellEdit::Constant(val) => {
                    let is_sst = emit_constant_cell(out, rw, col, ixfe, val, intern)?;
                    match (was_labelsst, is_sst) {
                        (false, true) => *sst_delta += 1,
                        (true, false) => *sst_delta -= 1,
                        _ => {}
                    }
                    Ok(true)
                }
                StructuralCellEdit::Formula { formula, array, cached } => {
                    if was_labelsst {
                        *sst_delta -= 1;
                    }
                    let fc = compile_standalone_formula_cell(
                        rw,
                        col,
                        ixfe,
                        formula,
                        *array,
                        cached,
                        globals,
                        cur_bof_idx,
                    )?;
                    emit_formula_bundle(out, rw, &fc, None)?;
                    Ok(true)
                }
            }
        };

        if let Some(mut row_edits) = edits_by_row.remove(&rw) {
            let drain_before = |limit: Option<u16>,
                                row_edits: &mut BTreeMap<u16, RowWriteOp<'_>>,
                                out: &mut Vec<u8>,
                                sst_delta: &mut i64,
                                intern: &mut dyn FnMut(&str) -> Result<u32>,
                                mark: &mut dyn FnMut(u16, u16)|
             -> Result<()> {
                let keys: Vec<u16> = match limit {
                    Some(l) => row_edits.range(..l).map(|(&c, _)| c).collect(),
                    None => row_edits.keys().copied().collect(),
                };
                for col in keys {
                    let op = row_edits.remove(&col).unwrap();
                    match op {
                        RowWriteOp::StyledBlank(xf) => {
                            let col_xf = parsed.col_default_xfs[usize::from(col)];
                            if should_keep_blank_on_clear(xf, row_xf, col_xf) {
                                check_unlocked(xf)?;
                                emit_blank_rec(out, rw, col, xf)?;
                                mark(col, col);
                            }
                        }
                        RowWriteOp::Edit(edit, xf_override) => {
                            if matches!(edit, StructuralCellEdit::Constant(Value::Empty)) {
                                if let Some(xf) = xf_override
                                    && should_keep_blank_on_clear(
                                        xf,
                                        row_xf,
                                        parsed.col_default_xfs[usize::from(col)],
                                    )
                                {
                                    check_unlocked(xf)?;
                                    emit_blank_rec(out, rw, col, xf)?;
                                    mark(col, col);
                                }
                                continue;
                            }
                            let ixfe = xf_override
                                .or(row_xf)
                                .or(parsed.col_default_xfs[usize::from(col)])
                                .unwrap_or(DEFAULT_CELL_XF);
                            if emit_edit(out, col, ixfe, edit, false, sst_delta, intern)? {
                                mark(col, col);
                            }
                        }
                    }
                }
                Ok(())
            };

            for item in &row_data.items {
                drain_before(
                    Some(item.col_first()),
                    &mut row_edits,
                    &mut cell_bytes,
                    &mut sst_ref_delta,
                    intern_sst,
                    &mut mark_cols,
                )?;

                match item {
                    OwnedCellItem::Single { col, id, ixfe, raw } => {
                        if let Some(RowWriteOp::Edit(edit, xf_override)) = row_edits.remove(col) {
                            ensure!(*id != RSTRING, "原包写回不改写富文本内联单元格");
                            let target_ixfe = xf_override.unwrap_or(*ixfe);
                            if emit_edit(
                                &mut cell_bytes,
                                *col,
                                target_ixfe,
                                edit,
                                *id == LABELSST,
                                &mut sst_ref_delta,
                                intern_sst,
                            )? {
                                mark_cols(*col, *col);
                            }
                        } else {
                            cell_bytes.extend_from_slice(raw);
                            mark_cols(*col, *col);
                        }
                    }
                    OwnedCellItem::MulBlank {
                        col_first,
                        col_last,
                        xfs,
                    } => {
                        let any_hit = row_edits
                            .range(*col_first..=*col_last)
                            .any(|(_, op)| matches!(op, RowWriteOp::Edit(..)));
                        if !any_hit {
                            let stale_keys: Vec<u16> =
                                row_edits.range(*col_first..=*col_last).map(|(&c, _)| c).collect();
                            for c in stale_keys {
                                row_edits.remove(&c);
                            }
                            emit_mulblank_rec(&mut cell_bytes, rw, *col_first, xfs)?;
                            mark_cols(*col_first, *col_last);
                        } else {
                            let mut run_start: Option<u16> = None;
                            let mut run_xfs: Vec<u16> = Vec::new();
                            for (k, &xf) in xfs.iter().enumerate() {
                                let col = *col_first + k as u16;
                                if let Some(RowWriteOp::Edit(edit, xf_override)) =
                                    row_edits.remove(&col)
                                {
                                    let target_xf = xf_override.unwrap_or(xf);
                                    if let Some(rs) = run_start.take() {
                                        emit_mulblank_rec(&mut cell_bytes, rw, rs, &run_xfs)?;
                                        mark_cols(rs, rs + (run_xfs.len() as u16) - 1);
                                        run_xfs.clear();
                                    }
                                    if matches!(edit, StructuralCellEdit::Constant(Value::Empty)) {
                                        // Clearing an existing BLANK preserves it as BLANK.
                                        emit_blank_rec(&mut cell_bytes, rw, col, target_xf)?;
                                        mark_cols(col, col);
                                    } else if emit_edit(
                                        &mut cell_bytes,
                                        col,
                                        target_xf,
                                        edit,
                                        false,
                                        &mut sst_ref_delta,
                                        intern_sst,
                                    )? {
                                        mark_cols(col, col);
                                    }
                                } else {
                                    if run_start.is_none() {
                                        run_start = Some(col);
                                    }
                                    run_xfs.push(xf);
                                }
                            }
                            if let Some(rs) = run_start {
                                emit_mulblank_rec(&mut cell_bytes, rw, rs, &run_xfs)?;
                                mark_cols(rs, rs + (run_xfs.len() as u16) - 1);
                            }
                        }
                    }
                    OwnedCellItem::MulRk {
                        col_first,
                        col_last,
                        entries,
                    } => {
                        let any_hit = row_edits
                            .range(*col_first..=*col_last)
                            .any(|(_, op)| matches!(op, RowWriteOp::Edit(..)));
                        if !any_hit {
                            let stale_keys: Vec<u16> =
                                row_edits.range(*col_first..=*col_last).map(|(&c, _)| c).collect();
                            for c in stale_keys {
                                row_edits.remove(&c);
                            }
                            emit_mulrk_rec(&mut cell_bytes, rw, *col_first, entries)?;
                            mark_cols(*col_first, *col_last);
                        } else {
                            let mut run_start: Option<u16> = None;
                            let mut run_entries: Vec<(u16, u32)> = Vec::new();
                            for (k, &(xf, rk)) in entries.iter().enumerate() {
                                let col = *col_first + k as u16;
                                if let Some(RowWriteOp::Edit(edit, xf_override)) =
                                    row_edits.remove(&col)
                                {
                                    let target_xf = xf_override.unwrap_or(xf);
                                    if let Some(rs) = run_start.take() {
                                        emit_mulrk_rec(&mut cell_bytes, rw, rs, &run_entries)?;
                                        mark_cols(rs, rs + (run_entries.len() as u16) - 1);
                                        run_entries.clear();
                                    }
                                    if emit_edit(
                                        &mut cell_bytes,
                                        col,
                                        target_xf,
                                        edit,
                                        false,
                                        &mut sst_ref_delta,
                                        intern_sst,
                                    )? {
                                        mark_cols(col, col);
                                    }
                                } else {
                                    if run_start.is_none() {
                                        run_start = Some(col);
                                    }
                                    run_entries.push((xf, rk));
                                }
                            }
                            if let Some(rs) = run_start {
                                emit_mulrk_rec(&mut cell_bytes, rw, rs, &run_entries)?;
                                mark_cols(rs, rs + (run_entries.len() as u16) - 1);
                            }
                        }
                    }
                    OwnedCellItem::Formula(fc) => {
                        if let Some(RowWriteOp::Edit(edit, xf_override)) = row_edits.remove(&fc.col)
                        {
                            let target_xf = xf_override.unwrap_or(fc.ixfe);
                            if emit_edit(
                                &mut cell_bytes,
                                fc.col,
                                target_xf,
                                edit,
                                false,
                                &mut sst_ref_delta,
                                intern_sst,
                            )? {
                                mark_cols(fc.col, fc.col);
                            }
                        } else {
                            let host_sf = untouched_shr_hosts.get(&(rw, fc.col));
                            emit_formula_bundle(&mut cell_bytes, rw, fc, host_sf)?;
                            mark_cols(fc.col, fc.col);
                        }
                    }
                }
            }

            drain_before(
                None,
                &mut row_edits,
                &mut cell_bytes,
                &mut sst_ref_delta,
                intern_sst,
                &mut mark_cols,
            )?;
        } else {
            // Unedited row: emit existing items verbatim.
            for item in &row_data.items {
                mark_cols(item.col_first(), item.col_last());
                match item {
                    OwnedCellItem::Single { raw, .. } => cell_bytes.extend_from_slice(raw),
                    OwnedCellItem::MulBlank { col_first, xfs, .. } => {
                        emit_mulblank_rec(&mut cell_bytes, rw, *col_first, xfs)?;
                    }
                    OwnedCellItem::MulRk { col_first, entries, .. } => {
                        emit_mulrk_rec(&mut cell_bytes, rw, *col_first, entries)?;
                    }
                    OwnedCellItem::Formula(fc) => {
                        let host_sf = untouched_shr_hosts.get(&(rw, fc.col));
                        emit_formula_bundle(&mut cell_bytes, rw, fc, host_sf)?;
                    }
                }
            }
        }

        if let (Some(lo), Some(hi)) = (row_min_col, row_max_col) {
            write_u16le(&mut row_data.body, 2, lo);
            write_u16le(&mut row_data.body, 4, hi + 1);
            sheet_min_col = Some(sheet_min_col.map_or(lo, |m| m.min(lo)));
            sheet_max_col = Some(sheet_max_col.map_or(hi, |m| m.max(hi)));
        } else {
            write_u16le(&mut row_data.body, 2, 0);
            write_u16le(&mut row_data.body, 4, 0);
        }

        if row_data.had_explicit_row_rec || !cell_bytes.is_empty() {
            built_rows.push(BuiltRow {
                rw,
                body: row_data.body,
                emit_row_rec: emit_blocks || row_data.had_explicit_row_rec,
                cell_bytes,
            });
        }
    }

    let out_bytes = assemble_worksheet_bytes(
        &top_items[..parsed.ct_start],
        &top_items[parsed.ct_end..],
        parsed.index_item_idx,
        parsed.dims_item_idx,
        emit_blocks,
        &built_rows,
        sheet_min_col,
        sheet_max_col,
    )?;

    Ok((out_bytes, sst_ref_delta))
}

// ============================================================================
// Public Entry Point
// ============================================================================

/// Apply a single `BiffRowOp` across Globals + target worksheet + all other substreams,
/// relocating via `WorkbookLayout::relocate` (retained under `#[cfg(test)]` as sequential oracle).
#[cfg(test)]
fn apply_single_row_op(
    stream: &[u8],
    op: BiffRowOp,
    sheet_names: &[String],
    reset_recalc_id: bool,
    pin_bottom_on_delete: bool,
) -> Result<Vec<u8>> {
    let (sheet_idx, shift) = match op {
        BiffRowOp::InsertRows {
            sheet_idx,
            at,
            count,
        } => (
            sheet_idx,
            RowShift {
                at,
                count,
                delete: false,
                pin_bottom_on_delete: false,
            },
        ),
        BiffRowOp::DeleteRows {
            sheet_idx,
            at,
            count,
        } => (
            sheet_idx,
            RowShift {
                at,
                count,
                delete: true,
                pin_bottom_on_delete,
            },
        ),
        BiffRowOp::InsertCols { .. } | BiffRowOp::DeleteCols { .. } => unreachable!(),
    };
    if shift.count == 0 {
        return Ok(stream.to_vec());
    }
    ensure!(
        shift.at <= MAX_BIFF8_ROW && shift.count <= MAX_BIFF8_ROW + 1,
        "行操作坐标超出 BIFF8 65536 行限制"
    );

    let layout = WorkbookLayout::parse(stream)?;
    layout.ensure_relocatable()?;
    let globals = GlobalsContext::parse(stream, &layout)?;

    ensure!(
        globals.ws_to_bof.len() == sheet_names.len(),
        "工作表数量不匹配（BIFF8={}，请求={}）",
        globals.ws_to_bof.len(),
        sheet_names.len()
    );
    for (wi, req_name) in sheet_names.iter().enumerate() {
        let bname = &globals.bound_sheets[globals.ws_to_bof[wi]].name;
        ensure!(
            bname == req_name,
            "工作表顺序或名称不匹配（位置 {wi}: BIFF8=`{bname}`, 请求=`{req_name}`）"
        );
    }
    ensure!(sheet_idx < sheet_names.len(), "目标工作表索引 {sheet_idx} 越界");

    let target_bof_idx = globals.ws_to_bof[sheet_idx];
    let target_stream_order = globals.ws_to_stream[sheet_idx];
    let target_sheet_name = &sheet_names[sheet_idx];

    // 1. Rewrite target worksheet.
    let target_sub = &layout.substreams[target_stream_order];
    ensure!(target_sub.dt == 0, "只能对普通工作表执行二进制插删行");
    let (target_new_bytes, sst_ref_delta, target_has_autofilter) =
        rewrite_target_sheet_for_row_op(
            &stream[target_sub.range.clone()],
            &globals,
            target_bof_idx,
            target_sheet_name,
            shift,
        )?;

    // 2. Patch Globals (NAME 0x0018 + DCONREF 0x0051) in-place on a mutable copy of `stream`.
    let mut patched_stream = stream.to_vec();
    patch_globals_for_row_op(
        &mut patched_stream,
        &layout,
        &globals,
        target_bof_idx,
        target_sheet_name,
        shift,
        target_has_autofilter,
    )?;

    // 3. Rewrite all other substreams (3D refs in FORMULA/SHRFMLA/ARRAY/CF/DV, HLINK, Chart BRAI).
    let mut rewrites: Vec<SheetRewrite> = Vec::with_capacity(layout.substreams.len());
    for sub in &layout.substreams {
        if sub.stream_order == target_stream_order {
            rewrites.push(SheetRewrite::Replaced(target_new_bytes.clone()));
        } else {
            let rw = rewrite_non_target_substream(
                &patched_stream[sub.range.clone()],
                sub.dt,
                &globals,
                target_bof_idx,
                target_sheet_name,
                shift,
            )?;
            rewrites.push(rw);
        }
    }

    // 4. Relocate SST (with any deleted LABELSST ref-count delta), BOUNDSHEET, INDEX, EXTSST, RECALCID.
    let mut sst = SstAppender::from_stream(&patched_stream, &layout)?;
    if sst_ref_delta != 0 {
        sst.adjust_total_refs(sst_ref_delta);
    }
    layout.relocate(
        &patched_stream,
        &sst,
        &rewrites,
        RelocOptions { reset_recalc_id },
    )
}

/// Apply post-structural constant and standalone formula edits (plus any resolved template XFs)
/// across all worksheets (retained under `#[cfg(test)]` for the sequential reference oracle).
#[cfg(test)]
fn apply_edits_pass(
    stream: &[u8],
    sheet_names: &[String],
    sheet_edits: &[HashMap<(u32, u32), StructuralCellEdit>],
    sheet_style_xfs: &[HashMap<(u16, u16), u16>],
    reset_recalc_id: bool,
) -> Result<Vec<u8>> {
    let layout = WorkbookLayout::parse(stream)?;
    layout.ensure_relocatable()?;
    let globals = GlobalsContext::parse(stream, &layout)?;
    ensure!(
        globals.ws_to_bof.len() == sheet_names.len(),
        "工作表数量不匹配"
    );

    let mut sst = SstAppender::from_stream(stream, &layout)?;
    let mut rewrites = vec![SheetRewrite::Unchanged; layout.substreams.len()];
    let mut total_sst_delta: i64 = 0;

    for (ws_idx, edits) in sheet_edits.iter().enumerate() {
        let style_xfs = &sheet_style_xfs[ws_idx];
        if edits.is_empty() && style_xfs.is_empty() {
            continue;
        }
        let stream_order = globals.ws_to_stream[ws_idx];
        let bof_idx = globals.ws_to_bof[ws_idx];
        let sub = &layout.substreams[stream_order];
        let mut intern = |s: &str| sst.intern(s);
        let (new_bytes, delta) = rewrite_sheet_with_edits(
            &stream[sub.range.clone()],
            edits,
            style_xfs,
            &globals,
            bof_idx,
            &layout.xf_locked,
            &mut intern,
        )?;
        total_sst_delta += delta;
        rewrites[stream_order] = SheetRewrite::Replaced(new_bytes);
    }
    if total_sst_delta != 0 {
        sst.adjust_total_refs(total_sst_delta);
    }

    layout.relocate(stream, &sst, &rewrites, RelocOptions { reset_recalc_id })
}

fn materialize_substream_bytes<'a>(
    wb_stream: &'a [u8],
    sub_range: &Range<usize>,
    rw: &'a SheetRewrite,
) -> std::borrow::Cow<'a, [u8]> {
    match rw {
        SheetRewrite::Unchanged => std::borrow::Cow::Borrowed(&wb_stream[sub_range.clone()]),
        SheetRewrite::Replaced(bytes) => std::borrow::Cow::Borrowed(bytes.as_slice()),
        SheetRewrite::InPlacePatches(patches) => {
            let mut buf = wb_stream[sub_range.clone()].to_vec();
            for (off, bytes) in patches {
                buf[*off..*off + bytes.len()].copy_from_slice(bytes);
            }
            std::borrow::Cow::Owned(buf)
        }
    }
}

/// Apply whole-row structural operations (`ops`) followed by post-structural cell edits
/// (`sheet_edits`, keyed by final post-op `(row, col)`) to a BIFF8 `/Workbook` stream,
/// resolving any requested pre-op style-origin rows (`sheet_style_origins[si][(final_row, col)] = orig_row`)
/// into exact raw BIFF8 `ixfe` indices before shifting.
///
/// Coalesces consecutive/multiple row operations on each sheet into a single combined `CompiledRowMap`
/// + single-pass Globals/substream rewrite + single `SstAppender` + single `WorkbookLayout::relocate`,
/// eliminating O(K×M) full `/Workbook` clones, SST re-parses, and redundant global relocations.
pub(crate) fn apply_row_ops_to_stream_with_style_origins(
    wb_stream: &[u8],
    ops: &[BiffRowOp],
    sheet_names: &[String],
    sheet_edits: &[HashMap<(u32, u32), StructuralCellEdit>],
    sheet_style_origins: &[HashMap<(u32, u32), u16>],
    reset_recalc_id: bool,
    pin_bottom_on_delete: bool,
) -> Result<Vec<u8>> {
    ensure!(
        sheet_edits.len() == sheet_names.len(),
        "sheet_edits 长度 ({}) 与 sheet_names 长度 ({}) 不匹配",
        sheet_edits.len(),
        sheet_names.len()
    );
    ensure!(
        sheet_style_origins.len() == sheet_names.len(),
        "sheet_style_origins 长度 ({}) 与 sheet_names 长度 ({}) 不匹配",
        sheet_style_origins.len(),
        sheet_names.len()
    );

    let active_ops: Vec<BiffRowOp> = ops
        .iter()
        .copied()
        .filter(|op| op.span().2 > 0)
        .collect();
    let has_any_edits = sheet_edits.iter().any(|m| !m.is_empty());
    let has_any_style_origins = sheet_style_origins.iter().any(|m| !m.is_empty());

    // Always validate baseline stream once (single WorkbookLayout::parse).
    let layout = WorkbookLayout::parse(wb_stream)?;
    layout.ensure_relocatable()?;

    if active_ops.is_empty() && !has_any_edits && !has_any_style_origins {
        if reset_recalc_id {
            let sst = SstAppender::from_stream(wb_stream, &layout)?;
            let rewrites = vec![SheetRewrite::Unchanged; layout.substreams.len()];
            return layout.relocate(wb_stream, &sst, &rewrites, RelocOptions { reset_recalc_id: true });
        }
        return Ok(wb_stream.to_vec());
    }

    let globals = GlobalsContext::parse(wb_stream, &layout)?;
    ensure!(
        globals.ws_to_bof.len() == sheet_names.len(),
        "工作表数量不匹配（BIFF8={}，请求={}）",
        globals.ws_to_bof.len(),
        sheet_names.len()
    );

    // Resolve exact pre-op raw BIFF8 `ixfe` indices BEFORE any row shift/delete mutates substreams.
    let resolved_style_xfs = resolve_sheet_style_origins_with_layout(
        wb_stream,
        &layout,
        &globals,
        sheet_names,
        sheet_style_origins,
    )?;

    // Only clone the Globals slice (`0..layout.globals_end`) if row ops exist; never clone full `/Workbook`.
    let mut patched_globals: Option<Vec<u8>> = if active_ops.is_empty() {
        None
    } else {
        for (wi, req_name) in sheet_names.iter().enumerate() {
            let bname = &globals.bound_sheets[globals.ws_to_bof[wi]].name;
            ensure!(
                bname == req_name,
                "工作表顺序或名称不匹配（位置 {wi}: BIFF8=`{bname}`, 请求=`{req_name}`）"
            );
        }
        Some(wb_stream[..layout.globals_end].to_vec())
    };

    let mut rewrites: Vec<SheetRewrite> = vec![SheetRewrite::Unchanged; layout.substreams.len()];
    let mut total_sst_delta: i64 = 0;

    // Group consecutive ops targeting the same sheet into coalesced runs.
    let mut sheet_runs: Vec<(usize, Vec<RowShift>)> = Vec::new();
    for op in active_ops {
        ensure!(!op.is_column(), "整列操作应先于整行操作写回");
        let (sheet_idx, at, count) = op.span();
        let delete = op.is_delete();
        let shift = RowShift {
            at,
            count,
            delete,
            pin_bottom_on_delete: delete && pin_bottom_on_delete,
        };
        ensure!(
            shift.at <= MAX_BIFF8_ROW && shift.count <= MAX_BIFF8_ROW + 1,
            "行操作坐标超出 BIFF8 65536 行限制"
        );
        ensure!(sheet_idx < sheet_names.len(), "目标工作表索引 {sheet_idx} 越界");
        if let Some((last_si, list)) = sheet_runs.last_mut()
            && *last_si == sheet_idx
        {
            list.push(shift);
        } else {
            sheet_runs.push((sheet_idx, vec![shift]));
        }
    }

    for (sheet_idx, shifts) in sheet_runs {
        let target_bof_idx = globals.ws_to_bof[sheet_idx];
        let target_stream_order = globals.ws_to_stream[sheet_idx];
        let target_sheet_name = &sheet_names[sheet_idx];
        let target_sub = &layout.substreams[target_stream_order];
        ensure!(target_sub.dt == 0, "只能对普通工作表执行二进制插删行");

        let row_map = CompiledRowMap::compile(&shifts);

        // 1. Rewrite target worksheet in a single pass.
        let target_new_bytes = {
            let cur_target =
                materialize_substream_bytes(wb_stream, &target_sub.range, &rewrites[target_stream_order]);
            let (new_bytes, sst_ref_delta, target_has_autofilter) =
                rewrite_target_sheet_for_row_ops(
                    &cur_target,
                    &globals,
                    target_bof_idx,
                    target_sheet_name,
                    &row_map,
                )?;
            total_sst_delta += sst_ref_delta;

            // 2. Patch Globals (NAME + DCONREF) in-place on `patched_globals` (never clones substreams).
            if let Some(ref mut pg) = patched_globals {
                patch_globals_for_row_ops(
                    pg,
                    &layout,
                    &globals,
                    target_bof_idx,
                    target_sheet_name,
                    &row_map,
                    target_has_autofilter,
                )?;
            }
            new_bytes
        };
        rewrites[target_stream_order] = SheetRewrite::Replaced(target_new_bytes);

        // 3. Rewrite all other substreams in a single scan per substream for this coalesced run.
        for sub in &layout.substreams {
            let so = sub.stream_order;
            if so == target_stream_order {
                continue;
            }
            match &rewrites[so] {
                SheetRewrite::Unchanged => {
                    let rw = rewrite_non_target_substream_seq(
                        &wb_stream[sub.range.clone()],
                        sub.dt,
                        &globals,
                        target_bof_idx,
                        target_sheet_name,
                        &row_map,
                    )?;
                    rewrites[so] = rw;
                }
                SheetRewrite::InPlacePatches(_) | SheetRewrite::Replaced(_) => {
                    let mut cur_bytes =
                        materialize_substream_bytes(wb_stream, &sub.range, &rewrites[so])
                            .into_owned();
                    let rw = rewrite_non_target_substream_seq(
                        &cur_bytes,
                        sub.dt,
                        &globals,
                        target_bof_idx,
                        target_sheet_name,
                        &row_map,
                    )?;
                    match rw {
                        SheetRewrite::Unchanged => {}
                        SheetRewrite::InPlacePatches(patches) => {
                            for (off, bytes) in patches {
                                cur_bytes[off..off + bytes.len()].copy_from_slice(&bytes);
                            }
                            rewrites[so] = SheetRewrite::Replaced(cur_bytes);
                        }
                        SheetRewrite::Replaced(new_bytes) => {
                            rewrites[so] = SheetRewrite::Replaced(new_bytes);
                        }
                    }
                }
            }
        }
    }

    // 4. Parse SST ONCE, apply any post-structural edits onto the in-memory substreams,
    //    and execute ONE single global relocation.
    let mut sst = SstAppender::from_stream(wb_stream, &layout)?;

    if has_any_edits || has_any_style_origins {
        for (ws_idx, edits) in sheet_edits.iter().enumerate() {
            let style_xfs = &resolved_style_xfs[ws_idx];
            if edits.is_empty() && style_xfs.is_empty() {
                continue;
            }
            let stream_order = globals.ws_to_stream[ws_idx];
            let bof_idx = globals.ws_to_bof[ws_idx];
            let sub = &layout.substreams[stream_order];
            let cur_bytes =
                materialize_substream_bytes(wb_stream, &sub.range, &rewrites[stream_order]);
            let mut intern = |s: &str| sst.intern(s);
            let (new_bytes, delta) = rewrite_sheet_with_edits(
                &cur_bytes,
                edits,
                style_xfs,
                &globals,
                bof_idx,
                &layout.xf_locked,
                &mut intern,
            )?;
            total_sst_delta += delta;
            rewrites[stream_order] = SheetRewrite::Replaced(new_bytes);
        }
    }

    if total_sst_delta != 0 {
        sst.adjust_total_refs(total_sst_delta);
    }

    layout.relocate_with_patched_globals(
        wb_stream,
        patched_globals.as_deref(),
        &sst,
        &rewrites,
        RelocOptions { reset_recalc_id },
    )
}

/// Apply whole-row structural operations (`ops`) followed by post-structural cell edits
/// (`sheet_edits`, keyed by final post-op `(row, col)`) to a BIFF8 `/Workbook` stream.
#[cfg(test)]
pub(crate) fn apply_row_ops_to_stream(
    wb_stream: &[u8],
    ops: &[BiffRowOp],
    sheet_names: &[String],
    sheet_edits: &[HashMap<(u32, u32), StructuralCellEdit>],
    reset_recalc_id: bool,
) -> Result<Vec<u8>> {
    let empty_origins = vec![HashMap::new(); sheet_names.len()];
    apply_row_ops_to_stream_with_style_origins(
        wb_stream,
        ops,
        sheet_names,
        sheet_edits,
        &empty_origins,
        reset_recalc_id,
        false,
    )
}

#[path = "biff8_columns.rs"]
pub(crate) mod columns;

#[cfg(test)]
#[path = "../tests/support/cf12_fixture.rs"]
mod cf12_fixture;

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::path::Path;

    fn read_fixture_stream(rel: &str) -> Vec<u8> {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
        let mut cf = cfb::open(&path).unwrap_or_else(|e| panic!("open {rel}: {e}"));
        let part = if cf.is_stream("/Workbook") {
            "/Workbook"
        } else {
            "/Book"
        };
        let mut buf = Vec::new();
        cf.open_stream(part).unwrap().read_to_end(&mut buf).unwrap();
        buf
    }

    fn load_stream(stream: &[u8]) -> crate::xls_read::BiffLoadResult {
        crate::xls_read::load_biff_fast_stream(Path::new("test.xls"), stream, false, None)
            .expect("load_biff_fast_stream must succeed")
    }

    fn find_dconref_ranges(stream: &[u8]) -> Vec<(u16, u16, u8, u8, String)> {
        let layout = WorkbookLayout::parse(stream).unwrap();
        let mut out = Vec::new();
        let mut p = 0usize;
        while p < layout.globals_end {
            let (_, id, br) = next_rec(stream, &mut p).unwrap();
            if id == EOF {
                break;
            }
            if id == DCONREF {
                let b = &stream[br];
                let r1 = u16le(b, 0).unwrap();
                let r2 = u16le(b, 2).unwrap();
                let c1 = b[4];
                let c2 = b[5];
                let cch = usize::from(u16le(b, 6).unwrap());
                let wide = (b[8] & 1) != 0;
                let s = decode_biff_chars(&b[9..9 + cch * if wide { 2 } else { 1 }], wide).unwrap();
                out.push((r1, r2, c1, c2, s));
            }
        }
        out
    }

    fn find_sheet_client_anchors(stream: &[u8], ws_idx: usize) -> Vec<(u16, u16, u16, u16, u16)> {
        let layout = WorkbookLayout::parse(stream).unwrap();
        let globals = GlobalsContext::parse(stream, &layout).unwrap();
        let sub = &layout.substreams[globals.ws_to_stream[ws_idx]];
        let items = parse_top_items(&stream[sub.range.clone()]).unwrap();
        let mut buf = Vec::new();
        let mut in_mso = false;
        for it in &items {
            match it {
                TopItem::Record { id, body } if *id == MSODRAWING => {
                    in_mso = true;
                    buf.extend_from_slice(body);
                }
                TopItem::Record { id, body } if *id == CONTINUE && in_mso => {
                    buf.extend_from_slice(body);
                }
                _ => in_mso = false,
            }
        }
        let mut out = Vec::new();
        if !buf.is_empty() {
            walk_escher_client_anchors(&mut buf, &mut |a| {
                out.push((
                    u16le(a, 0)?,
                    u16le(a, 6)?,
                    u16le(a, 14)?,
                    u16le(a, 2)?,
                    u16le(a, 10)?,
                ));
                Ok(())
            })
            .unwrap();
        }
        out
    }

    fn find_sheet_hlinks(stream: &[u8], ws_idx: usize) -> Vec<(u16, u16, u16, u16)> {
        let layout = WorkbookLayout::parse(stream).unwrap();
        let globals = GlobalsContext::parse(stream, &layout).unwrap();
        let sub = &layout.substreams[globals.ws_to_stream[ws_idx]];
        let items = parse_top_items(&stream[sub.range.clone()]).unwrap();
        let mut out = Vec::new();
        for it in &items {
            if let TopItem::Record { id, body } = it
                && *id == HLINK
            {
                out.push((
                    u16le(body, 0).unwrap(),
                    u16le(body, 2).unwrap(),
                    u16le(body, 4).unwrap(),
                    u16le(body, 6).unwrap(),
                ));
            }
        }
        out
    }

    fn find_sheet_hlink_tooltips(stream: &[u8], ws_idx: usize) -> Vec<(u16, u16, u16, u16)> {
        let layout = WorkbookLayout::parse(stream).unwrap();
        let globals = GlobalsContext::parse(stream, &layout).unwrap();
        let sub = &layout.substreams[globals.ws_to_stream[ws_idx]];
        let items = parse_top_items(&stream[sub.range.clone()]).unwrap();
        let mut out = Vec::new();
        for it in &items {
            if let TopItem::Record { id, body } = it
                && *id == HLINKTOOLTIP
            {
                out.push((
                    u16le(body, 2).unwrap(),
                    u16le(body, 4).unwrap(),
                    u16le(body, 6).unwrap(),
                    u16le(body, 8).unwrap(),
                ));
            }
        }
        out
    }

    #[test]
    fn wps_invoice_ledger_insert_row_fills_constants_and_formulas_and_relocates_all_coords() {
        let raw = read_fixture_stream("tests/fixtures/xls-m0/wps_invoice_ledger.xls");
        let base = load_stream(&raw);
        let sheet_names: Vec<String> = base.workbook.sheets.iter().map(|s| s.name.clone()).collect();
        assert_eq!(sheet_names, vec!["发票明细", "汇总分析", "辅助参数", "内部留档"]);
        assert_eq!(
            find_dconref_ranges(&raw),
            vec![(3, 41, 0, 7, "\u{0002}发票明细".to_string())]
        );

        let mut edits = vec![HashMap::new(); sheet_names.len()];
        // Fill newly inserted row 10 (Excel row 11) with constants + standalone formulas
        edits[0].insert((10, 0), StructuralCellEdit::Constant(Value::Text("INV-M3-001".into())));
        edits[0].insert((10, 1), StructuralCellEdit::Constant(Value::Number(45700.0)));
        edits[0].insert((10, 2), StructuralCellEdit::Constant(Value::Text("华东".into())));
        edits[0].insert((10, 3), StructuralCellEdit::Constant(Value::Number(12.0)));
        edits[0].insert((10, 4), StructuralCellEdit::Constant(Value::Number(1234.56)));
        edits[0].insert(
            (10, 5),
            StructuralCellEdit::Formula {
                array: false,
                formula: "=D11*E11".to_string(),
                cached: Value::Number(14814.72),
            },
        );
        edits[0].insert(
            (10, 6),
            StructuralCellEdit::Formula {
                array: false,
                formula: "=VLOOKUP(C11,辅助参数!$A$2:$C$5,3,FALSE)".to_string(),
                cached: Value::Number(0.13),
            },
        );
        edits[0].insert(
            (10, 7),
            StructuralCellEdit::Formula {
                array: false,
                formula: "=ROUND(F11*(1+G11),2)".to_string(),
                cached: Value::Number(16740.63),
            },
        );
        edits[0].insert((10, 8), StructuralCellEdit::Constant(Value::Text("M3新增发票明细".into())));

        let patched = apply_row_ops_to_stream(
            &raw,
            &[BiffRowOp::InsertRows {
                sheet_idx: 0,
                at: 10,
                count: 1,
            }],
            &sheet_names,
            &edits,
            true,
        )
        .expect("InsertRows + edits on wps_invoice_ledger must succeed");

        // Self-check layout & pointers
        let layout = WorkbookLayout::parse(&patched).unwrap();
        layout.ensure_relocatable().unwrap();

        // Reload via native BIFF8 fast loader
        let loaded = load_stream(&patched);
        assert!(loaded.formulas_complete, "formula issues: {:?}", loaded.formula_issues);
        assert!(loaded.formula_issues.is_empty());
        assert!(!loaded.cache_declared_current, "RECALCID must be reset to 0");

        let s0 = &loaded.workbook.sheets[0];
        let s1 = &loaded.workbook.sheets[1];

        // Inserted row 10 constants & compiled formulas
        assert_eq!(s0.get(10, 0).unwrap().value, Value::Text("INV-M3-001".into()));
        assert_eq!(s0.get(10, 3).unwrap().value, Value::Number(12.0));
        assert_eq!(s0.get(10, 4).unwrap().value, Value::Number(1234.56));
        assert_eq!(s0.get(10, 5).unwrap().formula.as_deref(), Some("=D11*E11"));
        assert_eq!(
            s0.get(10, 6).unwrap().formula.as_deref(),
            Some("=VLOOKUP(C11,辅助参数!$A$2:$C$5,3,FALSE)")
        );
        assert_eq!(
            s0.get(10, 7).unwrap().formula.as_deref(),
            Some("=ROUND(F11*(1+G11),2)")
        );
        assert_eq!(s0.get(10, 8).unwrap().value, Value::Text("M3新增发票明细".into()));

        // Split SHRFMLA halves (rows 4..=9 stay intact, old rows 10..=41 shifted to 11..=42)
        assert_eq!(s0.get(4, 5).unwrap().formula.as_deref(), Some("=D5*E5"));
        assert_eq!(s0.get(9, 5).unwrap().formula.as_deref(), Some("=D10*E10"));
        assert_eq!(s0.get(11, 5).unwrap().formula.as_deref(), Some("=D12*E12"));
        assert_eq!(s0.get(42, 5).unwrap().formula.as_deref(), Some("=D43*E43"));
        assert_eq!(
            s0.get(11, 7).unwrap().formula.as_deref(),
            Some("=ROUND(F12*(1+G12),2)")
        );
        assert_eq!(
            s0.get(42, 7).unwrap().formula.as_deref(),
            Some("=ROUND(F43*(1+G43),2)")
        );

        // Total row shifted 42 -> 43 (Excel row 44) & SUM expanded to row 43
        assert_eq!(s0.get(43, 3).unwrap().formula.as_deref(), Some("=SUM(D5:D43)"));
        assert_eq!(s0.get(43, 5).unwrap().formula.as_deref(), Some("=SUM(发票金额区)"));
        assert_eq!(s0.get(43, 7).unwrap().formula.as_deref(), Some("=SUM(H5:H43)"));
        // Alert formula on total row col I shifted (42, 8) -> (43, 8)
        let alert_f = s0.get(43, 8).and_then(|c| c.formula.clone()).unwrap();
        assert!(alert_f.contains("H44"), "expected H44 in alert formula, got {alert_f}");

        // MERGEDCELLS, HLINK, HLinkTooltip, HPageBreaks, NOTE, Print_Area, Print_Titles
        assert_eq!(s0.merges.as_slice(), &[(0, 0, 0, 8), (43, 0, 43, 2)]);
        assert_eq!(
            find_sheet_hlinks(&patched, 0),
            vec![(44, 44, 0, 0), (44, 44, 1, 1)]
        );
        assert_eq!(
            find_sheet_hlink_tooltips(&patched, 0),
            vec![(44, 44, 0, 0), (44, 44, 1, 1)]
        );
        assert_eq!(s0.page.row_breaks, vec![25]);
        assert_eq!(s0.page.print_area, Some((0, 0, 45, 8)));
        assert_eq!(s0.page.title_rows, Some((0, 3)));
        assert!(s0.notes.contains_key(&crate::model::CellRef::new(4, 4)));
        assert!(s0.notes.contains_key(&crate::model::CellRef::new(4, 8)));

        // Globals NAMEs (InvoiceTotal & 发票金额区)
        let find_name = |nm: &str| {
            loaded
                .workbook
                .names
                .iter()
                .find(|(n, _, _)| n == nm)
                .map(|(_, _, f)| f.clone())
        };
        assert_eq!(find_name("InvoiceTotal").as_deref(), Some("发票明细!$H$44"));
        assert_eq!(find_name("发票金额区").as_deref(), Some("发票明细!$F$5:$F$43"));

        // Globals DCONREF (Pivot source range!) expanded 3..41 -> 3..42
        assert_eq!(
            find_dconref_ranges(&patched),
            vec![(3, 42, 0, 7, "\u{0002}发票明细".to_string())]
        );

        // Cross-sheet 3D formulas on Sheet 1 (汇总分析) shifted $C$5:$C$42 -> $C$5:$C$43
        let mut s1_ref_43_count = 0usize;
        for (_, cell) in s1.iter() {
            if let Some(f) = cell.formula.as_deref() {
                if f.contains("发票明细!") {
                    assert!(
                        !f.contains("$42"),
                        "Sheet 1 formula still references old row 42: {f}"
                    );
                    if f.contains("$43") {
                        s1_ref_43_count += 1;
                    }
                }
            }
        }
        assert!(s1_ref_43_count >= 12, "expected >= 12 shifted cross-sheet formulas on Sheet 1, got {s1_ref_43_count}");

        // Consecutive 2nd structural save: DeleteRows(0, 10, 1) restores original coordinates!
        let empty_edits = vec![HashMap::new(); sheet_names.len()];
        let deleted_back = apply_row_ops_to_stream(
            &patched,
            &[BiffRowOp::DeleteRows {
                sheet_idx: 0,
                at: 10,
                count: 1,
            }],
            &sheet_names,
            &empty_edits,
            true,
        )
        .expect("consecutive DeleteRows on inserted row must succeed");

        let reloaded2 = load_stream(&deleted_back);
        assert!(reloaded2.formulas_complete, "formula issues: {:?}", reloaded2.formula_issues);
        assert_eq!(
            reloaded2.workbook.sheets[0].get(42, 7).unwrap().formula.as_deref(),
            Some("=SUM(H5:H42)")
        );
        assert_eq!(
            reloaded2.workbook.sheets[0].merges.as_slice(),
            &[(0, 0, 0, 8), (42, 0, 42, 2)]
        );
        assert_eq!(reloaded2.workbook.sheets[0].page.row_breaks, vec![24]);
        assert_eq!(
            find_dconref_ranges(&deleted_back),
            vec![(3, 41, 0, 7, "\u{0002}发票明细".to_string())]
        );
    }

    #[test]
    fn wps_invoice_ledger_insert_above_shapes_and_notes_shifts_anchors_accurately() {
        let raw = read_fixture_stream("tests/fixtures/xls-m0/wps_invoice_ledger.xls");
        let base = load_stream(&raw);
        let sheet_names: Vec<String> = base.workbook.sheets.iter().map(|s| s.name.clone()).collect();
        let before_anchors = find_sheet_client_anchors(&raw, 0);
        // Comment1(flag=3, rw=3..7), Comment2(flag=3, rw=3..7), TextBox(flag=0, rw=1..5), Picture(flag=2, rw=4..8)
        assert_eq!(before_anchors.len(), 4);
        assert_eq!(before_anchors[0].0, 3);
        assert_eq!(before_anchors[1].0, 3);
        assert_eq!((before_anchors[2].0, before_anchors[2].1, before_anchors[2].2), (0, 1, 5));
        assert_eq!((before_anchors[3].0, before_anchors[3].1, before_anchors[3].2), (2, 4, 8));

        // Insert 2 rows at row 3:
        // - Comments (flag=3): ClientAnchor unchanged (3..7), NOTE.rw shifts 4 -> 6!
        // - TextBox (flag=0, TwoCell, rw=1..5): rw1=1 (<3 -> 1), rw2=5 (>=3 -> 7) -> stretches!
        // - Picture (flag=2, OneCell, rw=4..8): rw1=4 (>=3 -> 6), rw2=8 -> 10 (keeps height 4!)
        let empty = vec![HashMap::new(); sheet_names.len()];
        let patched = apply_row_ops_to_stream(
            &raw,
            &[BiffRowOp::InsertRows {
                sheet_idx: 0,
                at: 3,
                count: 2,
            }],
            &sheet_names,
            &empty,
            true,
        )
        .unwrap();

        let after_anchors = find_sheet_client_anchors(&patched, 0);
        assert_eq!((after_anchors[0].1, after_anchors[0].2), (3, 7));
        assert_eq!((after_anchors[1].1, after_anchors[1].2), (3, 7));
        assert_eq!((after_anchors[2].1, after_anchors[2].2), (1, 7));
        assert_eq!((after_anchors[3].1, after_anchors[3].2), (6, 10));

        let loaded = load_stream(&patched);
        assert!(loaded.formulas_complete);
        let s0 = &loaded.workbook.sheets[0];
        assert!(s0.notes.contains_key(&crate::model::CellRef::new(6, 4)));
        assert!(s0.notes.contains_key(&crate::model::CellRef::new(6, 8)));
        assert_eq!(find_dconref_ranges(&patched)[0].0, 5);
        assert_eq!(find_dconref_ranges(&patched)[0].1, 43);
    }

    #[test]
    fn wps_recon_attendance_shifts_cf_dv_filter_table_and_autofilter_anchors() {
        let raw = read_fixture_stream("tests/fixtures/xls-m0/wps_recon_attendance.xls");
        let base = load_stream(&raw);
        let sheet_names: Vec<String> = base.workbook.sheets.iter().map(|s| s.name.clone()).collect();
        assert_eq!(sheet_names, vec!["对账单", "考勤表", "字典", "合同超级表"]);

        let mut edits = vec![HashMap::new(); sheet_names.len()];
        // Fill row 10 on Sheet 0 (对账单) and row 4 on Sheet 3 (合同超级表)
        edits[0].insert((10, 0), StructuralCellEdit::Constant(Value::Text("DZ-NEW".into())));
        edits[0].insert((10, 4), StructuralCellEdit::Constant(Value::Number(8888.88)));
        edits[3].insert((4, 0), StructuralCellEdit::Constant(Value::Text("HT-NEW".into())));
        edits[3].insert((4, 2), StructuralCellEdit::Constant(Value::Number(500.0)));
        edits[3].insert((4, 3), StructuralCellEdit::Constant(Value::Number(120.0)));
        edits[3].insert(
            (4, 4),
            StructuralCellEdit::Formula {
                array: false,
                formula: "=C5-D5".to_string(),
                cached: Value::Number(380.0),
            },
        );

        let patched = apply_row_ops_to_stream(
            &raw,
            &[
                BiffRowOp::InsertRows {
                    sheet_idx: 0,
                    at: 10,
                    count: 2,
                },
                BiffRowOp::InsertRows {
                    sheet_idx: 3,
                    at: 4,
                    count: 1,
                },
            ],
            &sheet_names,
            &edits,
            true,
        )
        .expect("multi-sheet InsertRows on wps_recon_attendance must succeed");

        let loaded = load_stream(&patched);
        assert!(loaded.formulas_complete, "issues: {:?}", loaded.formula_issues);

        // Sheet 0 (对账单)
        let s0 = &loaded.workbook.sheets[0];
        assert_eq!(s0.get(10, 0).unwrap().value, Value::Text("DZ-NEW".into()));
        assert_eq!(s0.get(10, 4).unwrap().value, Value::Number(8888.88));
        assert_eq!(s0.get(24, 4).unwrap().formula.as_deref(), Some("=SUBTOTAL(9,E5:E24)"));
        assert_eq!(s0.get(24, 5).unwrap().formula.as_deref(), Some("=SUBTOTAL(9,F5:F24)"));
        assert_eq!(s0.filter.as_ref().unwrap().range, (3, 0, 23, 7));
        assert_eq!(s0.cf.blocks.len(), 3);
        assert_eq!(s0.cf.blocks[0].ranges, vec![(4, 4, 23, 4)]);
        assert_eq!(s0.cf.blocks[1].ranges, vec![(4, 5, 23, 5)]);
        assert_eq!(s0.cf.blocks[2].ranges, vec![(4, 0, 23, 7)]);
        assert_eq!(s0.dv.len(), 4);
        assert_eq!(s0.dv[0].ranges, vec![(4, 2, 23, 2)]);
        assert_eq!(s0.dv[3].ranges, vec![(4, 7, 23, 7)]);
        assert_eq!(find_sheet_hlinks(&patched, 0), vec![(25, 25, 0, 0)]);
        assert_eq!(find_sheet_hlink_tooltips(&patched, 0), vec![(25, 25, 0, 0)]);

        // AutoFilter dropdown anchors (flag=1, rw1=3..4) stayed 3..4 (unmodified)
        let anchors = find_sheet_client_anchors(&patched, 0);
        assert_eq!(anchors.len(), 9);
        for &(flag, rw1, rw2, _, _) in &anchors[..8] {
            assert_eq!((flag, rw1, rw2), (1, 3, 4));
        }

        // Sheet 3 (合同超级表): Feature11 expanded A1:E9 (0..8) -> A1:E10 (0..9)
        let s3 = &loaded.workbook.sheets[3];
        assert_eq!(s3.tables.len(), 1);
        assert_eq!(s3.tables[0].range, (0, 0, 9, 4));
        assert_eq!(s3.get(4, 4).unwrap().formula.as_deref(), Some("=C5-D5"));
        assert_eq!(s3.get(5, 4).unwrap().formula.as_deref(), Some("=C6-D6"));
        assert_eq!(s3.get(9, 4).unwrap().formula.as_deref(), Some("=C10-D10"));

        // Insert above AutoFilter header (at = 1) -> all 8 dropdown buttons move 3..4 -> 4..5
        let empty = vec![HashMap::new(); sheet_names.len()];
        let shifted_hdr = apply_row_ops_to_stream(
            &raw,
            &[BiffRowOp::InsertRows {
                sheet_idx: 0,
                at: 1,
                count: 1,
            }],
            &sheet_names,
            &empty,
            true,
        )
        .unwrap();
        let hdr_anchors = find_sheet_client_anchors(&shifted_hdr, 0);
        for &(flag, rw1, rw2, _, _) in &hdr_anchors[..8] {
            assert_eq!((flag, rw1, rw2), (1, 4, 5));
        }
        let hdr_loaded = load_stream(&shifted_hdr);
        assert_eq!(hdr_loaded.workbook.sheets[0].filter.as_ref().unwrap().range, (4, 0, 22, 7));
        assert!(hdr_loaded.workbook.sheets[0].notes.contains_key(&crate::model::CellRef::new(5, 4)));

        // Delete row 4 on Sheet 3 -> Feature11 shrinks back 0..9 -> 0..8
        let shrunk = apply_row_ops_to_stream(
            &patched,
            &[BiffRowOp::DeleteRows {
                sheet_idx: 3,
                at: 4,
                count: 1,
            }],
            &sheet_names,
            &empty,
            true,
        )
        .unwrap();
        let shrunk_loaded = load_stream(&shrunk);
        assert_eq!(shrunk_loaded.workbook.sheets[3].tables[0].range, (0, 0, 8, 4));
    }

    #[test]
    fn nested_chart_brai_shifts_when_referenced_sheet_rows_insert() {
        let raw = read_fixture_stream("tests/fixtures/xls-m0/wps_invoice_ledger.xls");
        let base = load_stream(&raw);
        let sheet_names: Vec<String> = base.workbook.sheets.iter().map(|s| s.name.clone()).collect();

        // Retarget Sheet 1's nested chart BRAI tokens from ixti=1 (Sheet 1) to ixti=0 (Sheet 0)
        // to prove cross-sheet nested Chart BRAI relocation works accurately.
        let mut modified = raw.clone();
        let layout = WorkbookLayout::parse(&modified).unwrap();
        let globals = GlobalsContext::parse(&modified, &layout).unwrap();
        let s1_range = layout.substreams[globals.ws_to_stream[1]].range.clone();
        let mut p = s1_range.start;
        let mut depth = 0usize;
        let mut patched_brai_offsets = Vec::new();
        while p < s1_range.end {
            let (_rs, id, br) = next_rec(&modified, &mut p).unwrap();
            if id == BOF {
                depth += 1;
            } else if id == EOF {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    break;
                }
            } else if id == BRAI && depth > 1 && br.len() >= 15 && modified[br.start + 1] == 2 {
                // Rewrite ixti (at br.start + 9..11) from 1 -> 0 (Sheet 0)
                write_u16le(&mut modified, br.start + 9, 0);
                patched_brai_offsets.push(br.start);
            }
        }
        assert_eq!(patched_brai_offsets.len(), 6);

        let empty = vec![HashMap::new(); sheet_names.len()];
        let out = apply_row_ops_to_stream(
            &modified,
            &[BiffRowOp::InsertRows {
                sheet_idx: 0,
                at: 2,
                count: 3,
            }],
            &sheet_names,
            &empty,
            true,
        )
        .unwrap();

        // Inspect Sheet 1 nested chart BRAI row coordinates:
        // original ref rw=3 -> 6, area r1=4..r2=7 -> 7..10
        let out_layout = WorkbookLayout::parse(&out).unwrap();
        let out_globals = GlobalsContext::parse(&out, &out_layout).unwrap();
        let out_s1 = out_layout.substreams[out_globals.ws_to_stream[1]].range.clone();
        let mut q = out_s1.start;
        let mut d = 0usize;
        let mut ref_rows = Vec::new();
        let mut area_rows = Vec::new();
        while q < out_s1.end {
            let (_rs, id, br) = next_rec(&out, &mut q).unwrap();
            if id == BOF {
                d += 1;
            } else if id == EOF {
                d = d.saturating_sub(1);
                if d == 0 {
                    break;
                }
            } else if id == BRAI && d > 1 && br.len() >= 15 && out[br.start + 1] == 2 {
                let ptg = out[br.start + 8];
                if ptg == 0x3A {
                    ref_rows.push(u16le(&out, br.start + 11).unwrap());
                } else if ptg == 0x3B {
                    area_rows.push((
                        u16le(&out, br.start + 11).unwrap(),
                        u16le(&out, br.start + 13).unwrap(),
                    ));
                }
            }
        }
        assert_eq!(ref_rows, vec![6, 6]);
        assert_eq!(area_rows, vec![(7, 10), (7, 10), (7, 10), (7, 10)]);
    }

    #[test]
    fn safety_guards_reject_protected_pivot_cf12_anchored_delete_and_overflow() {
        let invoice_raw = read_fixture_stream("tests/fixtures/xls-m0/wps_invoice_ledger.xls");
        let invoice_names: Vec<String> = load_stream(&invoice_raw)
            .workbook
            .sheets
            .iter()
            .map(|s| s.name.clone())
            .collect();
        let inv_empty = vec![HashMap::new(); invoice_names.len()];

        // 1. SXVIEW Pivot destination on Sheet 1 (R14..20)
        assert!(
            apply_row_ops_to_stream(
                &invoice_raw,
                &[BiffRowOp::InsertRows { sheet_idx: 1, at: 10, count: 1 }],
                &invoice_names,
                &inv_empty,
                true,
            )
            .is_err(),
            "SXVIEW pivot sheet must reject InsertRows above/inside pivot"
        );

        // 2. DeleteRows intersecting NOTE (row 4)
        assert!(
            apply_row_ops_to_stream(
                &invoice_raw,
                &[BiffRowOp::DeleteRows { sheet_idx: 0, at: 4, count: 1 }],
                &invoice_names,
                &inv_empty,
                true,
            )
            .is_err(),
            "DeleteRows hitting NOTE must be rejected"
        );

        // 3. DeleteRows intersecting Picture ClientAnchor (rw=4..8 -> row 6 has no NOTE!)
        assert!(
            apply_row_ops_to_stream(
                &invoice_raw,
                &[BiffRowOp::DeleteRows { sheet_idx: 0, at: 6, count: 1 }],
                &invoice_names,
                &inv_empty,
                true,
            )
            .is_err(),
            "DeleteRows hitting Picture ClientAnchor must be rejected"
        );

        // 4. DeleteRows intersecting MERGEDCELLS (row 42 A43:C43)
        assert!(
            apply_row_ops_to_stream(
                &invoice_raw,
                &[BiffRowOp::DeleteRows { sheet_idx: 0, at: 42, count: 1 }],
                &invoice_names,
                &inv_empty,
                true,
            )
            .is_err(),
            "DeleteRows hitting MERGEDCELLS must be rejected"
        );

        // 5. DeleteRows hitting DCONREF header row (row 3)
        assert!(
            apply_row_ops_to_stream(
                &invoice_raw,
                &[BiffRowOp::DeleteRows { sheet_idx: 0, at: 3, count: 1 }],
                &invoice_names,
                &inv_empty,
                true,
            )
            .is_err(),
            "DeleteRows hitting DCONREF header must be rejected"
        );

        // 6. Row overflow > 65535
        assert!(
            apply_row_ops_to_stream(
                &invoice_raw,
                &[BiffRowOp::InsertRows { sheet_idx: 0, at: 10, count: 65520 }],
                &invoice_names,
                &inv_empty,
                true,
            )
            .is_err(),
            "BIFF8 row overflow > 65535 must be rejected"
        );

        // 7. New formula requiring brand-new _xlfn.* function not in Globals
        let mut bad_edits = vec![HashMap::new(); invoice_names.len()];
        bad_edits[0].insert(
            (10, 5),
            StructuralCellEdit::Formula {
                array: false,
                formula: "=XLOOKUP(A11,A5:A10,F5:F10)".to_string(),
                cached: Value::Number(0.0),
            },
        );
        assert!(
            apply_row_ops_to_stream(
                &invoice_raw,
                &[BiffRowOp::InsertRows { sheet_idx: 0, at: 10, count: 1 }],
                &invoice_names,
                &bad_edits,
                true,
            )
            .is_err(),
            "new _xlfn.* formula requiring Globals NAME growth must be rejected"
        );

        // 8. Protected sheet (wps_recon_attendance.xls Sheet 1 考勤表)
        let recon_raw = read_fixture_stream("tests/fixtures/xls-m0/wps_recon_attendance.xls");
        let recon_names: Vec<String> = load_stream(&recon_raw)
            .workbook
            .sheets
            .iter()
            .map(|s| s.name.clone())
            .collect();
        let recon_empty = vec![HashMap::new(); recon_names.len()];
        assert!(
            apply_row_ops_to_stream(
                &recon_raw,
                &[BiffRowOp::InsertRows { sheet_idx: 1, at: 5, count: 1 }],
                &recon_names,
                &recon_empty,
                true,
            )
            .is_err(),
            "protected sheet must reject InsertRows"
        );

        // 9. DeleteRows deleting Feature11 table header row (Sheet 3 row 0)
        assert!(
            apply_row_ops_to_stream(
                &recon_raw,
                &[BiffRowOp::DeleteRows { sheet_idx: 3, at: 0, count: 1 }],
                &recon_names,
                &recon_empty,
                true,
            )
            .is_err(),
            "DeleteRows hitting Feature11 table header must be rejected"
        );

        // 10. CF12 sheet (features.xls Sheet 0): valid ColorScale CF12 now relocates cleanly,
        //     while a malformed/unrecognized CF12 payload MUST still fail closed!
        let feat_raw = read_fixture_stream("tests/fixtures/qa01/formats/features.xls");
        let feat_names: Vec<String> = load_stream(&feat_raw)
            .workbook
            .sheets
            .iter()
            .map(|s| s.name.clone())
            .collect();
        let feat_empty = vec![HashMap::new(); feat_names.len()];
        let feat_out = apply_row_ops_to_stream(
            &feat_raw,
            &[BiffRowOp::InsertRows { sheet_idx: 0, at: 2, count: 1 }],
            &feat_names,
            &feat_empty,
            true,
        )
        .expect("valid CF12 ColorScale worksheet (features.xls) must relocate cleanly");
        let feat_layout = WorkbookLayout::parse(&feat_out).unwrap();
        let feat_items = parse_top_items(&feat_out[feat_layout.substreams[0].range.clone()]).unwrap();
        let cfex_cf12_refs: Vec<(u16, u16, u16, u16)> = feat_items
            .iter()
            .filter_map(|it| match it {
                TopItem::Record { id, body }
                    if *id == CFEX && body.len() == 18 && u32le(body, 12).ok() == Some(1) =>
                {
                    Some((
                        u16le(body, 4).unwrap(),
                        u16le(body, 6).unwrap(),
                        u16le(body, 8).unwrap(),
                        u16le(body, 10).unwrap(),
                    ))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            cfex_cf12_refs,
            vec![(1, 5, 1, 1)],
            "features.xls CFEx(fIsCF12=1) ref8 must shift from (1..4,1..1) to (1..5,1..1)"
        );
        assert!(
            feat_items.iter().any(|it| matches!(it, TopItem::Record { id, .. } if *id == CF12)),
            "features.xls CF12 ColorScale record must be preserved"
        );

        // Corrupt CF12 (unknown ct = 0x7F) on features.xls must still fail closed!
        let mut bad_feat = feat_raw.clone();
        let bad_layout = WorkbookLayout::parse(&bad_feat).unwrap();
        let s0_range = bad_layout.substreams[0].range.clone();
        let mut q = s0_range.start;
        let mut corrupted = false;
        while q < s0_range.end {
            let (_, rid, br) = next_rec(&bad_feat, &mut q).unwrap();
            if rid == CF12 {
                bad_feat[br.start + 12] = 0x7F;
                corrupted = true;
                break;
            }
        }
        assert!(corrupted);
        assert!(
            apply_row_ops_to_stream(
                &bad_feat,
                &[BiffRowOp::InsertRows { sheet_idx: 0, at: 2, count: 1 }],
                &feat_names,
                &feat_empty,
                true,
            )
            .is_err(),
            "malformed CF12 (unknown ct=0x7F) must still fail closed on InsertRows"
        );
    }

    #[test]
    fn delete_row_converts_deleted_cell_refs_to_ref_err_cleanly() {
        // Test PtgRef -> PtgRefErr and PtgRef3d -> PtgRefErr3d on DeleteRows using Sheet 2 (辅助参数)
        // of wps_invoice_ledger.xls, where row 1 col 2 is referenced by Globals NAME `基准税率`
        // (`PtgRef3d(ixti=2, rw=1, col=2)`)!
        let raw = read_fixture_stream("tests/fixtures/xls-m0/wps_invoice_ledger.xls");
        let base = load_stream(&raw);
        let sheet_names: Vec<String> = base.workbook.sheets.iter().map(|s| s.name.clone()).collect();
        let empty = vec![HashMap::new(); sheet_names.len()];

        // Delete row 1 on Sheet 2 (辅助参数): `基准税率` (`辅助参数!$C$2`) must become `辅助参数!#REF!`,
        // and Sheet 0's `VLOOKUP(..., 辅助参数!$A$2:$C$5, ...)` shrinks to `辅助参数!$A$2:$C$4`!
        let out = apply_row_ops_to_stream(
            &raw,
            &[BiffRowOp::DeleteRows {
                sheet_idx: 2,
                at: 1,
                count: 1,
            }],
            &sheet_names,
            &empty,
            true,
        )
        .expect("DeleteRows on Sheet 2 must succeed");

        let loaded = load_stream(&out);
        assert!(loaded.formulas_complete, "issues: {:?}", loaded.formula_issues);
        let tax_name = loaded
            .workbook
            .names
            .iter()
            .find(|(n, _, _)| n == "基准税率")
            .map(|(_, _, f)| f.clone());
        assert_eq!(tax_name.as_deref(), Some("辅助参数!#REF!"));
        assert_eq!(
            loaded.workbook.sheets[0].get(4, 6).unwrap().formula.as_deref(),
            Some("=VLOOKUP(C5,辅助参数!$A$2:$C$4,3,FALSE)")
        );
    }

    #[test]
    fn post_structural_edits_handle_mulrk_split_widening_clear_and_shrfmla_detach() {
        let raw = read_fixture_stream("tests/fixtures/xls-m0/wps_invoice_ledger.xls");
        let base = load_stream(&raw);
        let sheet_names: Vec<String> = base.workbook.sheets.iter().map(|s| s.name.clone()).collect();

        let mut edits = vec![HashMap::new(); sheet_names.len()];
        // Edit an existing shifted row (old row 10 -> new row 11):
        // - widen numeric cell at (11, 4) to high-precision f64 (NUMBER)
        // - overwrite a SHRFMLA member at (11, 5) with a custom standalone formula (cleanly detaching!)
        // - clear remark cell at (11, 8)
        // - insert a cached-text formula on inserted row 10 col 8
        edits[0].insert((11, 4), StructuralCellEdit::Constant(Value::Number(1234.56789123)));
        edits[0].insert(
            (11, 5),
            StructuralCellEdit::Formula {
                array: false,
                formula: "=ROUND(D12*E12*0.95,2)".to_string(),
                cached: Value::Number(1000.0),
            },
        );
        edits[0].insert((11, 8), StructuralCellEdit::Constant(Value::Empty));
        edits[0].insert(
            (10, 8),
            StructuralCellEdit::Formula {
                array: false,
                formula: "=IF(D11>0,\"已核对\",\"待核对\")".to_string(),
                cached: Value::Text("已核对".into()),
            },
        );
        edits[0].insert((10, 3), StructuralCellEdit::Constant(Value::Number(5.0)));

        let out = apply_row_ops_to_stream(
            &raw,
            &[BiffRowOp::InsertRows {
                sheet_idx: 0,
                at: 10,
                count: 1,
            }],
            &sheet_names,
            &edits,
            true,
        )
        .expect("post-structural widening + SHRFMLA detach + cached string formula must succeed");

        let loaded = load_stream(&out);
        assert!(loaded.formulas_complete, "issues: {:?}", loaded.formula_issues);
        let s0 = &loaded.workbook.sheets[0];
        assert_eq!(s0.get(11, 4).unwrap().value, Value::Number(1234.56789123));
        assert_eq!(
            s0.get(11, 5).unwrap().formula.as_deref(),
            Some("=ROUND(D12*E12*0.95,2)")
        );
        // Neighboring member of the detached SHRFMLA at row 12 col 5 remains intact!
        assert_eq!(s0.get(12, 5).unwrap().formula.as_deref(), Some("=D13*E13"));
        assert_eq!(s0.get(42, 5).unwrap().formula.as_deref(), Some("=D43*E43"));
        // Cached string formula on row 10 col 8 decoded cleanly!
        assert_eq!(
            s0.get(10, 8).unwrap().formula.as_deref(),
            Some("=IF(D11>0,\"已核对\",\"待核对\")")
        );
        assert_eq!(s0.get(10, 8).unwrap().value, Value::Text("已核对".into()));
    }

    #[test]
    fn scenario_guard_rejects_insert_delete_rows_and_preserves_original_bytes() {
        let raw = read_fixture_stream("tests/fixtures/xls-m0/wps_invoice_ledger.xls");
        let layout = WorkbookLayout::parse(&raw).unwrap();
        layout.ensure_relocatable().unwrap();
        let base = load_stream(&raw);
        let sheet_names: Vec<String> = base.workbook.sheets.iter().map(|s| s.name.clone()).collect();
        let empty = vec![HashMap::new(); sheet_names.len()];

        // Helper to inject arbitrary records right before Sheet 0's EOF and relocate cleanly.
        let inject_sheet0 = |extra: &[(u16, &[u8])]| -> Vec<u8> {
            let sub0 = &layout.substreams[0];
            let orig_s0 = &raw[sub0.range.clone()];
            let eof_pos = orig_s0.len() - 4;
            let mut new_s0 = Vec::with_capacity(orig_s0.len() + 64);
            new_s0.extend_from_slice(&orig_s0[..eof_pos]);
            for &(id, body) in extra {
                push_rec(&mut new_s0, id, body).unwrap();
            }
            new_s0.extend_from_slice(&orig_s0[eof_pos..]);
            let sst = SstAppender::from_stream(&raw, &layout).unwrap();
            let mut rewrites = vec![SheetRewrite::Unchanged; layout.substreams.len()];
            rewrites[0] = SheetRewrite::Replaced(new_s0);
            layout
                .relocate(&raw, &sst, &rewrites, RelocOptions::default())
                .unwrap()
        };

        // 1. SCENMAN (cScen=1) + SCENARIO (0x00AF) -> MUST reject both InsertRows and DeleteRows.
        let scenman_one = [1u8, 0, 0, 0, 0, 0, 0, 0];
        let scenario_min = [1u8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let with_scenario = inject_sheet0(&[(SCENMAN, &scenman_one), (SCENARIO, &scenario_min)]);
        for op in [
            BiffRowOp::InsertRows { sheet_idx: 0, at: 10, count: 1 },
            BiffRowOp::DeleteRows { sheet_idx: 0, at: 10, count: 1 },
        ] {
            let err = apply_row_ops_to_stream(&with_scenario, &[op], &sheet_names, &empty, true)
                .expect_err("SCENARIO sheet must reject row ops");
            let msg = format!("{err:#}");
            assert!(
                msg.contains("SCENARIO") || msg.contains("SCENMAN") || msg.contains("方案"),
                "unexpected SCENARIO guard message: {msg}"
            );
        }

        // 2. Standalone SCENARIO (0x00AF) without SCENMAN -> MUST reject.
        let scenario_only = inject_sheet0(&[(SCENARIO, &scenario_min)]);
        let err = apply_row_ops_to_stream(
            &scenario_only,
            &[BiffRowOp::InsertRows { sheet_idx: 0, at: 10, count: 1 }],
            &sheet_names,
            &empty,
            true,
        )
        .expect_err("standalone SCENARIO must reject row ops");
        assert!(format!("{err:#}").contains("SCENARIO"));

        // 3. Full on-disk save_atomic refusal guard keeps original .xls bytes 100% untouched.
        let dir = tempfile::tempdir().unwrap();
        let xls_path = dir.path().join("with_scenario.xls");
        std::fs::copy(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/xls-m0/wps_invoice_ledger.xls"),
            &xls_path,
        )
        .unwrap();
        {
            use std::io::Write;
            let mut cf = cfb::open_rw(&xls_path).unwrap();
            let mut s = cf.create_stream("/Workbook").unwrap();
            s.write_all(&with_scenario).unwrap();
            s.flush().unwrap();
            cf.flush().unwrap();
        }
        let orig_disk = std::fs::read(&xls_path).unwrap();
        let (mut wb, _) = crate::xlsx::load_diag(&xls_path).unwrap();
        crate::structural::apply_structural_wb(
            &mut wb,
            0,
            &crate::structural::Structural::InsertRows { at: 10, n: 1 },
        );
        assert!(crate::xlsx::save_atomic(&xls_path, &wb).is_err());
        assert_eq!(std::fs::read(&xls_path).unwrap(), orig_disk);
    }

    #[test]
    fn insert_row_with_style_origins_preserves_contract_table_e5_currency_xf64() {
        let raw = read_fixture_stream("tests/fixtures/xls-m0/wps_recon_attendance.xls");
        let base = load_stream(&raw);
        let sheet_names: Vec<String> = base.workbook.sheets.iter().map(|s| s.name.clone()).collect();
        let e4_fmt = base
            .workbook
            .styles
            .get(base.workbook.sheets[3].style_of(3, 4))
            .format
            .clone();
        assert!(
            e4_fmt.contains("#,##0.00"),
            "expected E4 currency format, got {e4_fmt:?}"
        );

        let mut edits = vec![HashMap::new(); sheet_names.len()];
        edits[3].insert((4, 0), StructuralCellEdit::Constant(Value::Text("HT-XF64".into())));
        edits[3].insert((4, 2), StructuralCellEdit::Constant(Value::Number(600.0)));
        edits[3].insert((4, 3), StructuralCellEdit::Constant(Value::Number(120.0)));
        edits[3].insert(
            (4, 4),
            StructuralCellEdit::Formula {
                array: false,
                formula: "=C5-D5".into(),
                cached: Value::Number(480.0),
            },
        );
        let mut style_origins = vec![HashMap::new(); sheet_names.len()];
        // E5 (4, 4) inherits pre-op E4 (orig_row = 3 -> XF 64)
        style_origins[3].insert((4, 4), 3u16);

        let out = apply_row_ops_to_stream_with_style_origins(
            &raw,
            &[BiffRowOp::InsertRows {
                sheet_idx: 3,
                at: 4,
                count: 1,
            }],
            &sheet_names,
            &edits,
            &style_origins,
            true,
            false,
        )
        .expect("structural InsertRows with style_origins must succeed");

        // Verify raw BIFF8 FORMULA record at (4, 4) on Sheet 3 has exact ixfe == 64!
        let layout = WorkbookLayout::parse(&out).unwrap();
        layout.ensure_relocatable().unwrap();
        let s3_bytes = &out[layout.substreams[3].range.clone()];
        let s3_items = parse_top_items(s3_bytes).unwrap();
        let mut e5_ixfe = None;
        let mut a5_ixfe = None;
        for it in &s3_items {
            if let TopItem::Record { id, body } = it
                && body.len() >= 6
            {
                let rw = u16::from_le_bytes([body[0], body[1]]);
                let col = u16::from_le_bytes([body[2], body[3]]);
                let ixfe = u16::from_le_bytes([body[4], body[5]]);
                if *id == FORMULA && rw == 4 && col == 4 {
                    e5_ixfe = Some(ixfe);
                } else if matches!(*id, LABELSST | LABEL) && rw == 4 && col == 0 {
                    a5_ixfe = Some(ixfe);
                }
            }
        }
        assert_eq!(e5_ixfe, Some(64), "E5 must inherit exact XF 64 from E4");
        assert_eq!(a5_ixfe, Some(15), "A5 must remain default XF 15");

        // Reload and verify decoded CellStyle format matches E4 currency format!
        let loaded = load_stream(&out);
        let reloaded_fmt = &loaded
            .workbook
            .styles
            .get(loaded.workbook.sheets[3].style_of(4, 4))
            .format;
        assert_eq!(reloaded_fmt, &e4_fmt);
        assert_eq!(
            loaded.workbook.sheets[3].get(4, 4).unwrap().formula.as_deref(),
            Some("=C5-D5")
        );
    }

    #[test]
    fn sparse_a100_structural_edit_emits_dense_index_and_empty_dbcells() {
        let raw = read_fixture_stream("tests/fixtures/xls-m0/wps_invoice_ledger.xls");
        let base = load_stream(&raw);
        let sheet_names: Vec<String> = base.workbook.sheets.iter().map(|s| s.name.clone()).collect();

        let mut edits = vec![HashMap::new(); sheet_names.len()];
        edits[2].insert((99, 0), StructuralCellEdit::Constant(Value::Text("稀疏结构A100".into())));

        let out = apply_row_ops_to_stream(
            &raw,
            &[BiffRowOp::InsertRows {
                sheet_idx: 2,
                at: 2,
                count: 1,
            }],
            &sheet_names,
            &edits,
            true,
        )
        .expect("structural InsertRows + sparse A100 must succeed");

        let layout = WorkbookLayout::parse(&out).unwrap();
        layout.ensure_relocatable().unwrap();
        let aux_idx = *layout.sheet_by_name.get("辅助参数").unwrap();
        let aux_bytes = &out[layout.substreams[aux_idx].range.clone()];
        let items = parse_top_items(aux_bytes).unwrap();
        let idx_body = items
            .iter()
            .find_map(|it| match it {
                TopItem::Record { id, body } if *id == INDEX => Some(body),
                _ => None,
            })
            .unwrap();
        assert_eq!(u32::from_le_bytes(idx_body[4..8].try_into().unwrap()), 0);
        assert_eq!(u32::from_le_bytes(idx_body[8..12].try_into().unwrap()), 100);
        assert_eq!(idx_body.len(), 16 + 4 * 4);
        let dbcells: Vec<&Vec<u8>> = items
            .iter()
            .filter_map(|it| match it {
                TopItem::Record { id, body } if *id == DBCELL => Some(body),
                _ => None,
            })
            .collect();
        assert_eq!(dbcells.len(), 4);
        assert!(dbcells[0].len() > 4);
        assert_eq!(dbcells[1].as_slice(), &[0, 0, 0, 0]);
        assert_eq!(dbcells[2].as_slice(), &[0, 0, 0, 0]);
        assert_eq!(dbcells[3].len(), 6);

        let loaded = load_stream(&out);
        assert_eq!(
            loaded.workbook.sheets[2].value(99, 0),
            Value::Text("稀疏结构A100".into())
        );
    }

    #[test]
    fn walk_escher_client_anchors_enforces_max_depth_64() {
        let build_nested = |depth: usize| -> Vec<u8> {
            let mut cur = vec![0u8; 8 + 18];
            cur[2..4].copy_from_slice(&0xF010u16.to_le_bytes());
            cur[4..8].copy_from_slice(&18u32.to_le_bytes());
            for _ in 0..depth {
                let mut parent = Vec::with_capacity(8 + cur.len());
                parent.extend_from_slice(&0x000Fu16.to_le_bytes());
                parent.extend_from_slice(&0xF002u16.to_le_bytes());
                parent.extend_from_slice(&(cur.len() as u32).to_le_bytes());
                parent.extend_from_slice(&cur);
                cur = parent;
            }
            cur
        };

        // Depth 64 must succeed and visit the leaf ClientAnchor
        let mut ok_buf = build_nested(MAX_ESCHER_DEPTH);
        let mut visited = 0usize;
        walk_escher_client_anchors(&mut ok_buf, &mut |_| {
            visited += 1;
            Ok(())
        })
        .expect("depth 64 must be accepted");
        assert_eq!(visited, 1);

        // Depth 65 must cleanly fail with explicit depth error
        let mut bad_buf = build_nested(MAX_ESCHER_DEPTH + 1);
        let err = walk_escher_client_anchors(&mut bad_buf, &mut |_| Ok(()))
            .expect_err("depth 65 must fail");
        assert!(
            format!("{err:#}").contains("Escher 容器嵌套超过安全深度上限"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn rewrite_hlink_text_mark_skips_external_moniker_and_unc_but_shifts_internal() {
        let shift = RowShift {
            at: 2,
            count: 1,
            delete: false,
            pin_bottom_on_delete: false,
        };
        let encode_tm = |s: &str| -> Vec<u8> {
            let units: Vec<u16> = s.encode_utf16().chain(std::iter::once(0)).collect();
            let mut v = Vec::with_capacity(4 + units.len() * 2);
            v.extend_from_slice(&(units.len() as u32).to_le_bytes());
            for u in units {
                v.extend_from_slice(&u.to_le_bytes());
            }
            v
        };
        let header = |flags: u32| -> Vec<u8> {
            let mut b = Vec::new();
            for n in [0u16, 0, 0, 0] {
                b.extend_from_slice(&n.to_le_bytes());
            }
            b.extend_from_slice(&HLINK_GUID);
            b.extend_from_slice(&2u32.to_le_bytes());
            b.extend_from_slice(&flags.to_le_bytes());
            b
        };

        // 1. Pure internal HLINK (`flags = 0x08`) -> rewrites `Data!A9` -> `Data!A10`
        let mut internal = header(0x08);
        internal.extend_from_slice(&encode_tm("Data!A9"));
        let updated = rewrite_hlink_text_mark(&internal, "Data", false, shift)
            .unwrap()
            .expect("internal cross-sheet HLINK should rewrite");
        let mut expected_internal = header(0x08);
        expected_internal.extend_from_slice(&encode_tm("Data!A10"));
        assert_eq!(updated, expected_internal);

        // 2. External URL moniker (`flags = 0x0B`) -> MUST return Ok(None)
        let mut url_ext = header(0x03 | 0x08);
        url_ext.extend_from_slice(&[
            0xe0, 0xc9, 0xea, 0x79, 0xf9, 0xba, 0xce, 0x11, 0x8c, 0x82, 0, 0xaa, 0, 0x4b, 0xa9,
            0x0b,
        ]);
        let url_bytes: Vec<u8> = "other.xls"
            .encode_utf16()
            .chain(std::iter::once(0))
            .flat_map(u16::to_le_bytes)
            .collect();
        url_ext.extend_from_slice(&(url_bytes.len() as u32).to_le_bytes());
        url_ext.extend_from_slice(&url_bytes);
        url_ext.extend_from_slice(&encode_tm("Data!A9"));
        assert!(
            rewrite_hlink_text_mark(&url_ext, "Data", false, shift)
                .unwrap()
                .is_none()
        );
        assert!(
            rewrite_hlink_text_mark(&url_ext, "Data", true, shift)
                .unwrap()
                .is_none()
        );

        // 3. External UNC (`flags = 0x0109`) -> MUST return Ok(None)
        let mut unc_ext = header(0x01 | 0x0100 | 0x08);
        unc_ext.extend_from_slice(&encode_tm(r"\\server\share\other.xls"));
        unc_ext.extend_from_slice(&encode_tm("Data!A9"));
        assert!(
            rewrite_hlink_text_mark(&unc_ext, "Data", false, shift)
                .unwrap()
                .is_none()
        );
        assert!(
            rewrite_hlink_text_mark(&unc_ext, "Data", true, shift)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn dv_extension_rejects_record_overflowing_max_biff_body() {
        // Build a DV record whose serialized length is 8222 bytes (2 bytes short of 8224),
        // with a wider rect covering cols 0..=3 on rows 1..=4, and a table spanning cols 1..=2.
        // Appending one 8-byte sqref rect pushes length to 8230 > 8224 -> must return clean Err!
        let mut dv_body = Vec::new();
        dv_body.extend_from_slice(&0u32.to_le_bytes()); // flags
        // 4 empty XLUnicodeStrings (cch=0, flags=0 -> 3 bytes each = 12 bytes)
        for _ in 0..4 {
            dv_body.extend_from_slice(&[0, 0, 0]);
        }
        // f1 (cb1=0, unused=0) + f2 (cb2=0, unused=0) -> 8 bytes
        dv_body.extend_from_slice(&[0; 8]);
        // prefix len is 4 + 12 + 8 = 24 bytes; + 2 (cref) = 26 bytes.
        // (8224 - 26) / 8 = 1024 rects => 26 + 1024 * 8 = 8218 bytes (<= 8224).
        // Wait: 8218 + 8 = 8226 > 8224!
        let n_rects = 1024u16;
        dv_body.extend_from_slice(&n_rects.to_le_bytes());
        // First rect covers wider A2:D5 (r1=1, r2=4, c1=0, c2=3)
        for v in [1u16, 4, 0, 3] {
            dv_body.extend_from_slice(&v.to_le_bytes());
        }
        // Remaining 1023 rects sit on unrelated rows 10..=10
        for _ in 1..n_rects {
            for v in [10u16, 10, 5, 5] {
                dv_body.extend_from_slice(&v.to_le_bytes());
            }
        }
        assert_eq!(dv_body.len(), 8218);

        let globals = GlobalsContext {
            bound_sheets: Vec::new(),
            ws_to_bof: Vec::new(),
            ws_to_stream: Vec::new(),
            bof_sheet_names: Vec::new(),
            supbooks: Vec::new(),
            extern_sheets: Vec::new(),
            names: Vec::new(),
            self_supbook_idx: None,
        };
        let shift = RowShift {
            at: 5,
            count: 1,
            delete: false,
            pin_bottom_on_delete: false,
        };
        let items = vec![TopItem::Record {
            id: DV,
            body: dv_body,
        }];
        let err = transform_target_non_cell_items(
            items,
            &globals,
            0,
            "Sheet1",
            shift,
            &[(4, 1, 2, 5)],
        )
        .err()
        .expect("DV overflowing 8224 bytes must error");
        assert!(
            format!("{err:#}").contains("8224"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn cf12_bottom_pinned_65535_ranges_and_full_condfmt_wipe() {
        let globals = GlobalsContext {
            bound_sheets: Vec::new(),
            ws_to_bof: Vec::new(),
            ws_to_stream: Vec::new(),
            bof_sheet_names: Vec::new(),
            supbooks: Vec::new(),
            extern_sheets: Vec::new(),
            names: Vec::new(),
            self_supbook_idx: None,
        };

        let make_condfmt = |nid: u16, r1: u16, r2: u16, c: u16| -> Vec<u8> {
            let mut b = Vec::new();
            b.extend_from_slice(&1u16.to_le_bytes()); // ccf = 1
            b.extend_from_slice(&((nid << 1) | 1).to_le_bytes());
            for v in [r1, r2, c, c, 1u16, r1, r2, c, c] {
                b.extend_from_slice(&v.to_le_bytes());
            }
            b
        };
        let make_cf = || -> Vec<u8> {
            let mut b = Vec::new();
            b.push(1); // CellIs
            b.push(5); // >
            b.extend_from_slice(&3u16.to_le_bytes()); // cbf1
            b.extend_from_slice(&0u16.to_le_bytes()); // cbf2
            b.extend_from_slice(&0x803F_FFFFu32.to_le_bytes());
            b.extend_from_slice(&0x8002u16.to_le_bytes());
            b.extend_from_slice(&[0x1E, 0x00, 0x00]); // PtgInt(0)
            b
        };
        let make_condfmt12 = |nid: u16, r1: u16, r2: u16, c: u16| -> Vec<u8> {
            let mut b = Vec::new();
            b.extend_from_slice(&CONDFMT12.to_le_bytes());
            b.extend_from_slice(&0u16.to_le_bytes());
            for v in [r1, r2, c, c, 1u16, (nid << 1) | 1, r1, r2, c, c, 1u16, r1, r2, c, c] {
                b.extend_from_slice(&v.to_le_bytes());
            }
            b
        };
        let make_cfex12 = |nid: u16, r1: u16, r2: u16, c: u16| -> Vec<u8> {
            let mut b = Vec::new();
            b.extend_from_slice(&CFEX.to_le_bytes());
            b.extend_from_slice(&0u16.to_le_bytes());
            for v in [r1, r2, c, c] {
                b.extend_from_slice(&v.to_le_bytes());
            }
            b.extend_from_slice(&1u32.to_le_bytes());
            b.extend_from_slice(&nid.to_le_bytes());
            b
        };
        let make_cf12_expr = || -> Vec<u8> {
            let mut b = Vec::new();
            b.extend_from_slice(&CF12.to_le_bytes());
            b.extend_from_slice(&[0u8; 10]); // FrtHeader rest
            b.push(2); // ct = Expression
            b.push(0); // cp
            b.extend_from_slice(&5u16.to_le_bytes()); // cce1
            b.extend_from_slice(&0u16.to_le_bytes()); // cce2
            b.extend_from_slice(&0u32.to_le_bytes()); // cbDxf = 0
            b.extend_from_slice(&0u16.to_le_bytes()); // reserved (6B empty DXFN12)
            b.extend_from_slice(&[0x44, 0x00, 0x00, 0x00, 0xC0]); // WPS PtgRef relative (0,0)
            b.extend_from_slice(&0u16.to_le_bytes()); // cce3 = 0
            b.push(0); // flags
            b.extend_from_slice(&1u16.to_le_bytes()); // priority
            b.extend_from_slice(&1u16.to_le_bytes()); // iTemplate
            b.push(16); // cbTemplateParm
            b.extend_from_slice(&[0u8; 16]);
            b
        };

        // 1. Bottom-pinned A20:A65536 (19..=65535) in CONDFMT + CFEx(fIsCF12=1) + CONDFMT12
        //    shifts cleanly on InsertRows { at: 5, count: 2 } -> (21, 65535), matching Excel 16.0.
        let ins_shift = RowShift {
            at: 5,
            count: 2,
            delete: false,
            pin_bottom_on_delete: false,
        };
        let items = vec![
            TopItem::Record {
                id: CONDFMT,
                body: make_condfmt(52, 19, 65535, 13),
            },
            TopItem::Record {
                id: CF,
                body: make_cf(),
            },
            TopItem::Record {
                id: CONDFMT12,
                body: make_condfmt12(60, 19, 65535, 14),
            },
            TopItem::Record {
                id: CF12,
                body: make_cf12_expr(),
            },
            TopItem::Record {
                id: CFEX,
                body: make_cfex12(52, 0, 0, 0),
            },
            TopItem::Record {
                id: CF12,
                body: make_cf12_expr(),
            },
        ];
        let out = transform_target_non_cell_items(items, &globals, 0, "S1", ins_shift, &[])
            .expect("bottom-pinned 19..=65535 InsertRows must succeed");
        let check_rec = |rid: u16, r1_off: usize, r2_off: usize| -> (u16, u16) {
            out.iter()
                .find_map(|it| match it {
                    TopItem::Record { id, body } if *id == rid => {
                        Some((u16le(body, r1_off).unwrap(), u16le(body, r2_off).unwrap()))
                    }
                    _ => None,
                })
                .unwrap()
        };
        assert_eq!(check_rec(CONDFMT, 4, 6), (21, 65535));
        assert_eq!(check_rec(CONDFMT, 14, 16), (21, 65535));
        assert_eq!(check_rec(CONDFMT12, 4, 6), (21, 65535));
        assert_eq!(check_rec(CONDFMT12, 26, 28), (21, 65535));
        assert_eq!(check_rec(CFEX, 4, 6), (21, 65535));

        // 2. Genuine overflow STILL fails closed:
        //    (a) r1 itself overflows 65535 on bottom-pinned range
        let err_r1 = transform_target_non_cell_items(
            vec![
                TopItem::Record {
                    id: CONDFMT12,
                    body: make_condfmt12(61, 65530, 65535, 0),
                },
                TopItem::Record {
                    id: CF12,
                    body: make_cf12_expr(),
                },
            ],
            &globals,
            0,
            "S1",
            RowShift {
                at: 0,
                count: 10,
                delete: false,
                pin_bottom_on_delete: false,
            },
            &[],
        )
        .err()
        .expect("r1 overflow on bottom-pinned CONDFMT12 must fail closed");
        assert!(format!("{err_r1:#}").contains("65536"));

        //    (b) finite r2 < 65535 overflowing 65535
        let err_r2 = transform_target_non_cell_items(
            vec![
                TopItem::Record {
                    id: CONDFMT12,
                    body: make_condfmt12(62, 65530, 65534, 0),
                },
                TopItem::Record {
                    id: CF12,
                    body: make_cf12_expr(),
                },
            ],
            &globals,
            0,
            "S1",
            RowShift {
                at: 0,
                count: 2,
                delete: false,
                pin_bottom_on_delete: false,
            },
            &[],
        )
        .err()
        .expect("finite r2 overflow on CONDFMT12 must fail closed");
        assert!(format!("{err_r2:#}").contains("65536"));

        // 3. Full DeleteRows wipe of classic CONDFMT(nid=15) + CF + CFEx(0) + CFEx(fIsCF12=1) + CF12
        //    drops ALL five records cleanly while keeping unrelated surviving CONDFMT12 + CF12 intact.
        let mut cfex0 = vec![0u8; 27];
        write_u16le(&mut cfex0, 0, CFEX);
        write_u16le(&mut cfex0, 4, 5);
        write_u16le(&mut cfex0, 6, 9);
        write_u16le(&mut cfex0, 16, 15); // nid = 15
        let wipe_items = vec![
            TopItem::Record {
                id: CONDFMT,
                body: make_condfmt(15, 5, 9, 1),
            },
            TopItem::Record {
                id: CF,
                body: make_cf(),
            },
            TopItem::Record {
                id: CONDFMT12,
                body: make_condfmt12(20, 12, 14, 0),
            },
            TopItem::Record {
                id: CF12,
                body: make_cf12_expr(),
            },
            TopItem::Record {
                id: CFEX,
                body: cfex0,
            },
            TopItem::Record {
                id: CFEX,
                body: make_cfex12(15, 0, 0, 0),
            },
            TopItem::Record {
                id: CF12,
                body: make_cf12_expr(),
            },
        ];
        let wiped = transform_target_non_cell_items(
            wipe_items,
            &globals,
            0,
            "S1",
            RowShift {
                at: 5,
                count: 5,
                delete: true,
                pin_bottom_on_delete: false,
            },
            &[],
        )
        .expect("full CONDFMT+CFEx(fIsCF12=1)+CF12 wipe must succeed");
        assert_eq!(wiped.len(), 2, "only surviving CONDFMT12 + CF12 must remain");
        match &wiped[0] {
            TopItem::Record { id, body } => {
                assert_eq!(*id, CONDFMT12);
                assert_eq!((u16le(body, 4).unwrap(), u16le(body, 6).unwrap()), (7, 9));
            }
            _ => panic!("expected CONDFMT12"),
        }
        assert!(matches!(&wiped[1], TopItem::Record { id, .. } if *id == CF12));
    }

    #[test]
    fn real_huogui_cf12_and_bottom_pinned_condfmt_stream_insert_delete() {
        let input = cf12_fixture::supplied_path().map(|real_path| {
            let mut cf = cfb::open(real_path).expect("open real workbook read-only");
            let part = if cf.is_stream("/Workbook") {
                "/Workbook"
            } else {
                "/Book"
            };
            let mut real_stream = Vec::new();
            cf.open_stream(part)
                .unwrap()
                .read_to_end(&mut real_stream)
                .unwrap();
            let layout = WorkbookLayout::parse(&real_stream).expect("parse real layout");
            let globals = GlobalsContext::parse(&real_stream, &layout).expect("parse real globals");
            (real_stream, layout, globals)
        });
        let synthetic = GlobalsContext {
            bound_sheets: Vec::new(),
            ws_to_bof: Vec::new(),
            ws_to_stream: Vec::new(),
            bof_sheet_names: Vec::new(),
            supbooks: Vec::new(),
            extern_sheets: Vec::new(),
            names: Vec::new(),
            self_supbook_idx: None,
        };

        for (ws_idx, exp_cm12, exp_cf12, pinned_nid, orig_r1) in [
            (0usize, 1usize, 9usize, 52u16, 19u16),
            (5usize, 0usize, 866usize, 5197u16, 6825u16),
        ] {
            let (globals, sheet, name, cf_items) = if let Some((real_stream, layout, globals)) = &input {
                let sub = &layout.substreams[globals.ws_to_stream[ws_idx]];
                let orig_items = parse_top_items(&real_stream[sub.range.clone()]).unwrap();
                let cf_items: Vec<TopItem> = orig_items
                    .into_iter()
                    .filter(|it| match it {
                        TopItem::Record { id, .. } => {
                            matches!(*id, CONDFMT | CF | CONDFMT12 | CF12 | CFEX)
                        }
                        _ => false,
                    })
                    .collect();
                let sheet = globals.ws_to_bof[ws_idx];
                (globals, sheet, globals.bound_sheets[sheet].name.as_str(), cf_items)
            } else {
                let items = cf12_fixture::rules(ws_idx).into_iter()
                    .map(|(id, body)| TopItem::Record { id, body }).collect();
                (&synthetic, 0, "S1", items)
            };
            let ins_out = transform_target_non_cell_items(
                cf_items.clone(),
                globals,
                sheet,
                name,
                RowShift {
                    at: 5,
                    count: 2,
                    delete: false,
                    pin_bottom_on_delete: false,
                },
                &[],
            )
            .unwrap_or_else(|e| panic!("Sheet {ws_idx} InsertRows failed: {e:#}"));

            let cm12_cnt = ins_out
                .iter()
                .filter(|it| matches!(it, TopItem::Record { id, .. } if *id == CONDFMT12))
                .count();
            let cf12_cnt = ins_out
                .iter()
                .filter(|it| matches!(it, TopItem::Record { id, .. } if *id == CF12))
                .count();
            assert_eq!(cm12_cnt, exp_cm12);
            assert_eq!(cf12_cnt, exp_cf12);

            // Verify bottom-pinned CONDFMT last sqref range shifted (orig_r1, 65535) -> (orig_r1+2, 65535)
            // and its paired CFEX(fIsCF12=1) updated from WPS (0,0,0,0) to bbox (0, 65535, 13, 13)!
            let pinned_last_sqref: (u16, u16) = ins_out
                .iter()
                .find_map(|it| match it {
                    TopItem::Record { id, body }
                        if *id == CONDFMT && (u16le(body, 2).ok()? >> 1) == pinned_nid =>
                    {
                        let cref = usize::from(u16le(body, 12).ok()?);
                        let off = 14 + (cref - 1) * 8;
                        Some((u16le(body, off).ok()?, u16le(body, off + 2).ok()?))
                    }
                    _ => None,
                })
                .expect("pinned CONDFMT must survive");
            assert_eq!(pinned_last_sqref, (orig_r1 + 2, 65535));

            let pinned_cfex_hits: Vec<(u16, u16, u16, u16)> = ins_out
                .iter()
                .filter_map(|it| match it {
                    TopItem::Record { id, body }
                        if *id == CFEX
                            && body.len() == 18
                            && u32le(body, 12).ok() == Some(1)
                            && u16le(body, 16).ok() == Some(pinned_nid) =>
                    {
                        Some((
                            u16le(body, 4).unwrap(),
                            u16le(body, 6).unwrap(),
                            u16le(body, 8).unwrap(),
                            u16le(body, 10).unwrap(),
                        ))
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(
                pinned_cfex_hits,
                vec![(0, 65535, 13, 13), (0, 65535, 13, 13)],
                "Sheet {ws_idx} bottom-pinned nid={pinned_nid} CFEX(fIsCF12=1) bbox must match CONDFMT"
            );

            // Also test DeleteRows { at: 5, count: 2 } on all verbatim CF records!
            let del_out = transform_target_non_cell_items(
                cf_items,
                globals,
                sheet,
                name,
                RowShift {
                    at: 5,
                    count: 2,
                    delete: true,
                    pin_bottom_on_delete: false,
                },
                &[],
            )
            .unwrap_or_else(|e| panic!("Sheet {ws_idx} DeleteRows failed: {e:#}"));
            assert_eq!(
                del_out
                    .iter()
                    .filter(|it| matches!(it, TopItem::Record { id, .. } if *id == CF12))
                    .count(),
                exp_cf12
            );
        }
    }

    #[test]
    fn compiled_row_map_matches_sequential_row_shifts_exhaustively() {
        let scenarios: Vec<Vec<RowShift>> = vec![
            // Interleaved inserts and deletes, including deleting newly inserted rows and original rows
            vec![
                RowShift { at: 5, count: 3, delete: false, pin_bottom_on_delete: false },
                RowShift { at: 6, count: 2, delete: true, pin_bottom_on_delete: false },
                RowShift { at: 4, count: 4, delete: true, pin_bottom_on_delete: false },
                RowShift { at: 10, count: 5, delete: false, pin_bottom_on_delete: false },
                RowShift { at: 0, count: 2, delete: true, pin_bottom_on_delete: false },
            ],
            // Boundary + overflow near 65535
            vec![
                RowShift { at: 100, count: 10, delete: false, pin_bottom_on_delete: false },
                RowShift { at: 65500, count: 20, delete: true, pin_bottom_on_delete: true },
                RowShift { at: 50, count: 25, delete: false, pin_bottom_on_delete: false },
            ],
            // Empty / no-op
            vec![],
        ];

        for shifts in &scenarios {
            let compiled = CompiledRowMap::compile(shifts);
            for r in 0..=u16::MAX {
                let mut cur = Some(r);
                let mut overflow = false;
                for &sh in shifts {
                    if let Some(cr) = cur {
                        match sh.map_row(cr) {
                            Ok(Some(nr)) => cur = Some(nr),
                            Ok(None) => cur = None,
                            Err(_) => {
                                overflow = true;
                                break;
                            }
                        }
                    }
                }
                let got = compiled.map_row(r);
                if overflow {
                    assert!(got.is_err(), "row {r}: expected overflow error, got {got:?}");
                } else {
                    assert_eq!(got.unwrap(), cur, "row {r} mismatch for shifts={shifts:?}");
                }
            }

            // Spot-check range mapping & bottom-pinned range mapping vs sequential replay
            for &(r1, r2) in &[
                (0u16, 0u16),
                (3, 12),
                (4, 9),
                (5, 8),
                (6, 7),
                (0, u16::MAX),
                (20, u16::MAX),
            ] {
                let mut seq = Some((r1, r2));
                let mut seq_err = false;
                for &sh in shifts {
                    if let Some((a, b)) = seq {
                        match sh.map_row_range(a, b) {
                            Ok(next) => seq = next,
                            Err(_) => {
                                seq_err = true;
                                break;
                            }
                        }
                    }
                }
                let got = compiled.map_row_range(r1, r2);
                if seq_err {
                    assert!(got.is_err());
                } else {
                    assert_eq!(got.unwrap(), seq, "range ({r1}..={r2}) mismatch");
                }

                let mut seq_pin = Some((r1, r2));
                let mut seq_pin_err = false;
                for &sh in shifts {
                    if let Some((a, b)) = seq_pin {
                        match sh.map_row_range_pin_bottom(a, b) {
                            Ok(next) => seq_pin = next,
                            Err(_) => {
                                seq_pin_err = true;
                                break;
                            }
                        }
                    }
                }
                let got_pin = compiled.map_row_range_pin_bottom(r1, r2);
                if seq_pin_err {
                    assert!(got_pin.is_err());
                } else {
                    assert_eq!(got_pin.unwrap(), seq_pin, "pinned range ({r1}..={r2}) mismatch");
                }
            }
        }
    }

    fn sequential_oracle_apply_row_ops(
        wb_stream: &[u8],
        ops: &[BiffRowOp],
        sheet_names: &[String],
        sheet_edits: &[HashMap<(u32, u32), StructuralCellEdit>],
        sheet_style_origins: &[HashMap<(u32, u32), u16>],
        reset_recalc_id: bool,
        pin_bottom_on_delete: bool,
    ) -> Result<Vec<u8>> {
        let resolved_style_xfs =
            resolve_sheet_style_origins(wb_stream, sheet_names, sheet_style_origins)?;
        let mut cur = wb_stream.to_vec();
        for &op in ops {
            cur = apply_single_row_op(&cur, op, sheet_names, reset_recalc_id, pin_bottom_on_delete)?;
        }
        let has_edits = sheet_edits.iter().any(|m| !m.is_empty())
            || resolved_style_xfs.iter().any(|m| !m.is_empty());
        if has_edits {
            cur = apply_edits_pass(
                &cur,
                sheet_names,
                sheet_edits,
                &resolved_style_xfs,
                reset_recalc_id,
            )?;
        }
        Ok(cur)
    }

    fn assert_biff_streams_equal(label: &str, coal: &[u8], seq: &[u8]) {
        if coal == seq {
            return;
        }
        let first_diff = coal
            .iter()
            .zip(seq.iter())
            .position(|(a, b)| a != b)
            .unwrap_or_else(|| coal.len().min(seq.len()));
        // Find containing BIFF8 record in `seq`
        let mut p = 0usize;
        let mut rec_info = String::new();
        while p + 4 <= seq.len() {
            let id = u16::from_le_bytes([seq[p], seq[p + 1]]);
            let len = usize::from(u16::from_le_bytes([seq[p + 2], seq[p + 3]]));
            let end = (p + 4 + len).min(seq.len());
            if first_diff >= p && first_diff < end {
                rec_info = format!("in seq rec 0x{id:04X} at {p}..{end} (rel +{})", first_diff - p);
                break;
            }
            p = end;
        }
        panic!(
            "{label}: len coal={} seq={}, first diff at byte {first_diff} ({rec_info}): coal={:02X?} seq={:02X?}",
            coal.len(),
            seq.len(),
            &coal[first_diff..(first_diff + 16).min(coal.len())],
            &seq[first_diff..(first_diff + 16).min(seq.len())],
        );
    }

    #[test]
    fn coalesced_multi_op_row_ops_match_sequential_oracle_bit_for_bit() {
        // Case 1a: wps_invoice_ledger.xls — pure interleaved inserts & deletes + numeric/formula
        // edits + style origins (no deleted-row SST slot reclaim vs new string divergence).
        let inv_raw = read_fixture_stream("tests/fixtures/xls-m0/wps_invoice_ledger.xls");
        let inv_base = load_stream(&inv_raw);
        let inv_names: Vec<String> = inv_base.workbook.sheets.iter().map(|s| s.name.clone()).collect();
        let inv_ops = vec![
            BiffRowOp::InsertRows { sheet_idx: 0, at: 10, count: 3 },
            BiffRowOp::DeleteRows { sheet_idx: 0, at: 11, count: 1 },
            BiffRowOp::InsertRows { sheet_idx: 0, at: 20, count: 2 },
            BiffRowOp::DeleteRows { sheet_idx: 0, at: 15, count: 1 },
        ];
        let mut inv_edits = vec![HashMap::new(); inv_names.len()];
        inv_edits[0].insert((10, 2), StructuralCellEdit::Constant(Value::Text("华东".into())));
        inv_edits[0].insert((10, 3), StructuralCellEdit::Constant(Value::Number(7.0)));
        inv_edits[0].insert((10, 4), StructuralCellEdit::Constant(Value::Number(500.0)));
        inv_edits[0].insert(
            (10, 5),
            StructuralCellEdit::Formula {
                array: false,
                formula: "=D11*E11".into(),
                cached: Value::Number(3500.0),
            },
        );
        let mut inv_origins = vec![HashMap::new(); inv_names.len()];
        for c in 0u32..8 {
            inv_origins[0].insert((10, c), 9u16);
        }

        let seq_inv = sequential_oracle_apply_row_ops(
            &inv_raw,
            &inv_ops,
            &inv_names,
            &inv_edits,
            &inv_origins,
            true,
            false,
        )
        .expect("sequential oracle on invoice ledger must succeed");
        let coal_inv = apply_row_ops_to_stream_with_style_origins(
            &inv_raw,
            &inv_ops,
            &inv_names,
            &inv_edits,
            &inv_origins,
            true,
            false,
        )
        .expect("coalesced row ops on invoice ledger must succeed");

        assert_biff_streams_equal("wps_invoice_ledger", &coal_inv, &seq_inv);
        let loaded_inv = load_stream(&coal_inv);
        assert!(loaded_inv.formulas_complete, "issues: {:?}", loaded_inv.formula_issues);
        assert_eq!(loaded_inv.workbook.sheets[0].get(10, 5).unwrap().formula.as_deref(), Some("=D11*E11"));
        assert_eq!(loaded_inv.workbook.sheets[0].get(45, 7).unwrap().formula.as_deref(), Some("=SUM(H5:H45)"));
        assert_eq!(loaded_inv.workbook.sheets[0].merges.as_slice(), &[(0, 0, 0, 8), (45, 0, 45, 2)]);

        // Case 1b: same interleaved ops WITH a brand-new string edit while deleting a row that
        // orphans a unique SST string — verify full semantic workbook parity + scrubbed deleted string.
        inv_edits[0].insert((10, 0), StructuralCellEdit::Constant(Value::Text("COALESCED-NEW-STR".into())));
        let seq_inv_s = sequential_oracle_apply_row_ops(
            &inv_raw,
            &inv_ops,
            &inv_names,
            &inv_edits,
            &inv_origins,
            true,
            false,
        )
        .unwrap();
        let coal_inv_s = apply_row_ops_to_stream_with_style_origins(
            &inv_raw,
            &inv_ops,
            &inv_names,
            &inv_edits,
            &inv_origins,
            true,
            false,
        )
        .unwrap();
        let load_seq_s = load_stream(&seq_inv_s);
        let load_coal_s = load_stream(&coal_inv_s);
        assert!(load_coal_s.formulas_complete);
        for (sh_c, sh_s) in load_coal_s.workbook.sheets.iter().zip(&load_seq_s.workbook.sheets) {
            assert_eq!(sh_c.len(), sh_s.len(), "sheet {} cell count mismatch", sh_c.name);
            assert_eq!(sh_c.merges, sh_s.merges, "sheet {} merges mismatch", sh_c.name);
            for (pos, cell_s) in sh_s.iter() {
                let cell_c = sh_c.get(pos.row, pos.col).expect("cell missing");
                assert_eq!(cell_c.value, cell_s.value, "value mismatch at {}!{:?}", sh_c.name, pos);
                assert_eq!(cell_c.formula, cell_s.formula, "formula mismatch at {}!{:?}", sh_c.name, pos);
                assert_eq!(sh_c.style_of(pos.row, pos.col), sh_s.style_of(pos.row, pos.col), "style mismatch at {}!{:?}", sh_c.name, pos);
            }
        }

        // Case 2: wps_recon_attendance.xls — interleaved ops across Sheet 0 (CF, DV, AutoFilter, HLINK)
        // and Sheet 3 (Feature11 table), with repeated runs on Sheet 0.
        let recon_raw = read_fixture_stream("tests/fixtures/xls-m0/wps_recon_attendance.xls");
        let recon_base = load_stream(&recon_raw);
        let recon_names: Vec<String> = recon_base.workbook.sheets.iter().map(|s| s.name.clone()).collect();
        let recon_ops = vec![
            BiffRowOp::InsertRows { sheet_idx: 0, at: 8, count: 2 },
            BiffRowOp::DeleteRows { sheet_idx: 0, at: 9, count: 1 },
            BiffRowOp::InsertRows { sheet_idx: 3, at: 3, count: 2 },
            BiffRowOp::DeleteRows { sheet_idx: 3, at: 4, count: 1 },
            BiffRowOp::InsertRows { sheet_idx: 0, at: 12, count: 2 },
        ];
        let recon_empty_edits = vec![HashMap::new(); recon_names.len()];
        let recon_empty_origins = vec![HashMap::new(); recon_names.len()];

        let seq_recon = sequential_oracle_apply_row_ops(
            &recon_raw,
            &recon_ops,
            &recon_names,
            &recon_empty_edits,
            &recon_empty_origins,
            true,
            false,
        )
        .expect("sequential oracle on recon attendance must succeed");
        let coal_recon = apply_row_ops_to_stream_with_style_origins(
            &recon_raw,
            &recon_ops,
            &recon_names,
            &recon_empty_edits,
            &recon_empty_origins,
            true,
            false,
        )
        .expect("coalesced row ops on recon attendance must succeed");

        assert_biff_streams_equal("wps_recon_attendance", &coal_recon, &seq_recon);
        let loaded_recon = load_stream(&coal_recon);
        assert!(loaded_recon.formulas_complete, "issues: {:?}", loaded_recon.formula_issues);
        assert_eq!(loaded_recon.workbook.sheets[0].filter.as_ref().unwrap().range, (3, 0, 24, 7));
        assert_eq!(loaded_recon.workbook.sheets[3].tables[0].range, (0, 0, 9, 4));
    }
}
