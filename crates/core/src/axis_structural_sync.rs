//! Reversible, wire-valid, CAS-checked collaborative room transaction patches for:
//! - Whole-row / whole-column insert & delete (`AxisStructuralPatch`, `RoomTxPatch::AxisStructural`)
//! - Atomic Data Subtotal create / replace / nested / remove (`SubtotalIntent`, `SubtotalPatch`, `RoomTxPatch::Subtotal`)
//!
//! Both patches are gated on Protocol Gen 6 (`PROTOCOL_GEN_PEER_EQ_META`) and share a single
//! compact `PortableStructuralUndoDelta` capturing ONLY the exact sparse difference between
//! inverse-shifting the post-op workbook and the pre-op workbook across all 16 `CoordParticipant`s
//! plus `biff8_row_ops`. On million-row sheets, untouched shifted rows cost O(1) wire bytes.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use serde::{Deserialize, Serialize};

use crate::cell_shift_patch::{
    ChartRefsSnapshot, OverlayFilter, ShiftValue, SourceGeometry, StyleExtras, valid_link,
    valid_note, valid_page_setup, valid_point, valid_protected_range, valid_rect,
    valid_row_intervals, valid_sparkline, valid_table, valid_thread,
};
use crate::cf::CfSheet;
use crate::dv::DataValidation;
use crate::hyperlinks::Hyperlink;
use crate::layout::{Axis as LayoutAxis, HiddenIndices};
use crate::model::{BiffRowOp, CellJournal, CellRef, Sheet, Workbook};
use crate::notes::{Note, ThreadedComment};
use crate::page::PageSetup;
use crate::pivot_sync::{MAX_PIVOT_MODELS_PER_BOOK, PortablePivotModel};
use crate::protection::{ProtOp, ProtectedRange};
use crate::refs::{Axis, MappedShift};
use crate::richtext::RichRun;
use crate::sparkline::Sparkline;
use crate::store::{CellView, ColSlab, PAGE_ROWS, StyleColumn};
use crate::structural::{RowDeleteMap, Structural};
use crate::style::{CellStyle, StyleTable};
use crate::subtotal::{
    SubFn, SubtotalOpts, SubtotalReport, find_subtotal_summary_rows,
    try_remove_subtotal_workbook_plan, try_subtotal_workbook_opts_plan,
};
use crate::sync::{
    AxisStylePatch, CellShiftPhase, MAX_BATCH_ITEMS, MAX_COLS, MAX_COMPACT_TEXT_BYTES,
    MAX_ROOM_TX_WIRE_JSON_BYTES, MAX_ROWS, MAX_SHEET_INDEX, MAX_SHORT_TEXT,
    MAX_THREAD_ENTRY_TEXT_BYTES, Op, ScenarioState, ValueWire,
};
use crate::table::Table;
use crate::transform::CoordTransform;

type Rect = (u32, u32, u32, u32);
type AnchorPoint = (u32, i64, u32, i64);

pub const MAX_STRUCTURAL_UNDO_CELLS: usize = 200_000;
pub const MAX_SUBTOTAL_INSERTIONS: usize = 100_000;
const MAX_AXIS_SIZE: f32 = 100_000.0;

pub const AXIS_STRUCTURAL_PAYLOAD_TOO_LARGE_ERR: &str =
    "该行列增删涉及过多数据，超过单条协作事务上限";
pub const SUBTOTAL_PAYLOAD_TOO_LARGE_ERR: &str = "分类汇总结果超过单条协作事务上限";

#[inline]
fn default_true() -> bool {
    true
}

#[inline]
fn is_true(v: &bool) -> bool {
    *v
}

fn is_false(v: &bool) -> bool {
    !*v
}

#[inline]
fn rects_overlap(a: Rect, b: Rect) -> bool {
    a.0 <= b.2 && b.0 <= a.2 && a.1 <= b.3 && b.1 <= a.3
}

#[inline]
fn valid_sheet_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= MAX_SHORT_TEXT
}

pub(crate) fn valid_sheet_name_table(sheet_names: &[(usize, String)]) -> bool {
    if sheet_names.is_empty() || sheet_names.len() > MAX_SHEET_INDEX {
        return false;
    }
    let mut seen = HashSet::with_capacity(sheet_names.len());
    sheet_names.iter().all(|(idx, name)| {
        *idx < MAX_SHEET_INDEX && valid_sheet_name(name) && seen.insert(*idx)
    })
}

fn valid_structural_op(op: &Structural) -> bool {
    let (at, n, limit) = match *op {
        Structural::InsertRows { at, n } | Structural::DeleteRows { at, n } => (at, n, MAX_ROWS),
        Structural::InsertCols { at, n } | Structural::DeleteCols { at, n } => (at, n, MAX_COLS),
    };
    n >= 1 && at < limit && u64::from(at) + u64::from(n) <= u64::from(limit)
}

pub(crate) fn invert_structural(op: &Structural) -> Structural {
    match *op {
        Structural::InsertRows { at, n } => Structural::DeleteRows { at, n },
        Structural::DeleteRows { at, n } => Structural::InsertRows { at, n },
        Structural::InsertCols { at, n } => Structural::DeleteCols { at, n },
        Structural::DeleteCols { at, n } => Structural::InsertCols { at, n },
    }
}

fn valid_shift_value(v: &ShiftValue) -> bool {
    let val_ok = match &v.value {
        ValueWire::Number(n) => n.is_finite(),
        ValueWire::Text(s) => s.len() <= MAX_COMPACT_TEXT_BYTES,
        ValueWire::Error(s) => s.len() <= MAX_SHORT_TEXT,
        ValueWire::Empty | ValueWire::Bool(_) => true,
    };
    val_ok
        && v.formula
            .as_ref()
            .is_none_or(|f| f.len() <= MAX_COMPACT_TEXT_BYTES)
}

fn valid_anchor_point(pt: &AnchorPoint) -> bool {
    valid_point(pt.2, pt.0)
}

fn valid_axis_intervals(intervals: &[(u32, u32)], limit: u32) -> bool {
    let mut prev_hi: Option<u32> = None;
    for &(lo, hi) in intervals {
        if lo > hi || hi >= limit {
            return false;
        }
        if let Some(p) = prev_hi
            && lo <= p
        {
            return false;
        }
        prev_hi = Some(hi);
    }
    true
}

fn valid_delete_intervals_non_empty(intervals: &[(u32, u32)]) -> bool {
    if intervals.is_empty() || intervals.len() > MAX_SUBTOTAL_INSERTIONS {
        return false;
    }
    let mut total = 0u64;
    let mut prev_hi: Option<u32> = None;
    for &(lo, hi) in intervals {
        if lo > hi || hi >= MAX_ROWS {
            return false;
        }
        if let Some(p) = prev_hi
            && lo <= p
        {
            return false;
        }
        total = total.saturating_add(u64::from(hi - lo) + 1);
        prev_hi = Some(hi);
    }
    total >= 1 && total < u64::from(MAX_ROWS)
}

fn coalesce_sorted_rows(rows: &[u32]) -> Vec<(u32, u32)> {
    let mut out: Vec<(u32, u32)> = Vec::new();
    for &r in rows {
        if let Some(last) = out.last_mut()
            && r == last.1.saturating_add(1)
        {
            last.1 = r;
        } else {
            out.push((r, r));
        }
    }
    out
}

fn expand_intervals_count(intervals: &[(u32, u32)]) -> usize {
    intervals
        .iter()
        .fold(0usize, |acc, &(lo, hi)| acc.saturating_add((hi - lo) as usize + 1))
}

fn coalesce_reverse_insert_positions(positions: &[u32]) -> Vec<Structural> {
    let mut steps: Vec<Structural> = Vec::new();
    for &pos in positions.iter().rev() {
        if let Some(Structural::InsertRows { at, n }) = steps.last_mut()
            && *at == pos
        {
            *n = n.saturating_add(1);
        } else {
            steps.push(Structural::InsertRows { at: pos, n: 1 });
        }
    }
    steps
}

fn cell_is_locked(wb: &Workbook, sh: &Sheet, r: u32, c: u32) -> bool {
    if sh.protection.as_ref().is_none_or(|p| !p.sheet) {
        return false;
    }
    if !wb.styles.get(sh.style_of(r, c)).locked {
        return false;
    }
    !sh.protected_ranges
        .iter()
        .any(|pr| !pr.has_password() && pr.contains(r, c))
}

pub(crate) fn rect_has_any_locked_cell(wb: &Workbook, sh: &Sheet, rect: Rect) -> bool {
    if sh.protection.as_ref().is_none_or(|p| !p.sheet) {
        return false;
    }
    let (r1, c1, r2, c2) = rect;
    let area = u64::from(r2 - r1 + 1).saturating_mul(u64::from(c2 - c1 + 1));
    if area <= 4_096 {
        for r in r1..=r2 {
            for c in c1..=c2 {
                if cell_is_locked(wb, sh, r, c) {
                    return true;
                }
            }
        }
        return false;
    }
    crate::style::regions::rect_has_any_locked_with_ranges(wb, sh, rect, |pr| !pr.has_password())
}

/// Portable cell entry inside `AxisStructuralPatch` / `SubtotalPatch`, referencing the
/// patch-local `style_palette` for compact wire serialization.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PortableAxisCell {
    pub sheet: usize,
    pub row: u32,
    pub col: u32,
    pub value: ShiftValue,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub style_idx: Option<u16>,
    /// True when the cell's authored input (value or formula) differs from the
    /// inverse-shifted grid and must emit a fresh LWW `Op` timestamp on commit.
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub changes_input: bool,
    /// The operation never touched this cell's style, so whatever the cell wears by the time
    /// the input is written back stays. `style_idx` is then empty and does not mean "clear".
    #[serde(default, skip_serializing_if = "is_false")]
    pub keeps_style: bool,
}

/// Rows or columns whose membership an inverse operation gets wrong.
///
/// Carrying the difference rather than the original set keeps whatever others hid or showed
/// in the meantime.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexRestore {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub add: Vec<(u32, u32)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remove: Vec<(u32, u32)>,
}

impl IndexRestore {
    fn between(rebuilt: &HiddenIndices, before: &HiddenIndices) -> Option<Self> {
        let only_in = |a: &HiddenIndices, b: &HiddenIndices| -> Vec<(u32, u32)> {
            a.intervals()
                .iter()
                .flat_map(|&(lo, hi)| b.complement_in(lo, hi))
                .collect()
        };
        (rebuilt != before).then(|| Self {
            add: only_in(before, rebuilt),
            remove: only_in(rebuilt, before),
        })
    }

    fn apply(&self, live: &mut HiddenIndices) {
        for &(lo, hi) in &self.remove {
            live.remove_range(lo, hi);
        }
        for &(lo, hi) in &self.add {
            live.insert_range(lo, hi);
        }
    }

    fn valid(&self, max_items: usize, limit: u32) -> bool {
        self.add.len() <= max_items
            && self.remove.len() <= max_items
            && valid_axis_intervals(&self.add, limit)
            && valid_axis_intervals(&self.remove, limit)
    }

    pub(crate) fn estimated_bytes(&self) -> usize {
        (self.add.capacity() + self.remove.capacity()) * std::mem::size_of::<(u32, u32)>()
    }
}

/// CAS guard for surviving formulas whose rewritten text differs across forward/undo
/// (e.g., `=A3` -> `=#REF!` on `DeleteRows`), preventing Undo/Redo from clobbering a
/// collaborator's later edit to that formula.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FormulaGuard {
    pub sheet: usize,
    pub before_row: u32,
    pub before_col: u32,
    pub after_row: u32,
    pub after_col: u32,
    pub before: ShiftValue,
    pub after: ShiftValue,
}

impl FormulaGuard {
    fn valid(&self, sheet_count: usize) -> bool {
        self.sheet < sheet_count
            && valid_point(self.before_row, self.before_col)
            && valid_point(self.after_row, self.after_col)
            && valid_shift_value(&self.before)
            && valid_shift_value(&self.after)
    }

    pub(crate) fn matches(&self, wb: &Workbook, forward: bool) -> bool {
        let Some(sh) = wb.sheets.get(self.sheet) else {
            return false;
        };
        let (r, c, expected) = if forward {
            (self.before_row, self.before_col, &self.before)
        } else {
            (self.after_row, self.after_col, &self.after)
        };
        let actual = ShiftValue::read_authored(sh, r, c);
        actual.formula == expected.formula
            && (actual.formula.is_some() || actual.value == expected.value)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PortablePivotsUndo {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<PortablePivotModel>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed_parts: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shifts: Vec<(String, u8, u32, u32, bool)>,
    /// `pivots_removed_parts` right after the operation. When present, undo merges the package
    /// state with whatever a save did in between instead of rolling it back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removed_after: Option<Vec<String>>,
}

impl PortablePivotsUndo {
    fn restore(&self, wb: &mut Workbook) {
        let mut models: Vec<_> = self.models.iter().map(|m| m.to_model(wb)).collect();
        let Some(removed_after) = &self.removed_after else {
            wb.pivots = models;
            wb.pivots_removed_parts.clone_from(&self.removed_parts);
            wb.pivot_shifts.clone_from(&self.shifts);
            return;
        };
        for (model, recorded) in models.iter_mut().zip(&self.models) {
            let Some(live) = wb.pivots.iter().find(|p| p.id == model.id) else { continue };
            let definition = |mut portable: PortablePivotModel| {
                portable.clear_save_bookkeeping();
                portable
            };
            let saved = live.imported_part != model.imported_part
                || (!live.modified
                    && definition(PortablePivotModel::from_model(live, wb))
                        != definition(recorded.clone()));
            if saved {
                // The file now holds the shifted report, in the part the save assigned.
                model.imported_part.clone_from(&live.imported_part);
                model.imported_cache.clone_from(&live.imported_cache);
                model.modified = true;
            }
        }
        wb.pivots = models;
        crate::undo::restore_removed_pivot_parts(wb, removed_after, &self.removed_parts);
    }

    fn valid(&self, sheet_count: usize) -> bool {
        self.models.len() <= MAX_PIVOT_MODELS_PER_BOOK
            && self.models.iter().all(|m| m.valid(sheet_count))
            && self.removed_parts.len() <= MAX_PIVOT_MODELS_PER_BOOK
            && self.removed_parts.iter().all(|p| p.len() <= MAX_SHORT_TEXT)
            && self.removed_after.as_ref().is_none_or(|parts| {
                parts.len() <= MAX_PIVOT_MODELS_PER_BOOK
                    && parts.iter().all(|p| p.len() <= MAX_SHORT_TEXT)
            })
            && self.shifts.len() <= MAX_BATCH_ITEMS
            && self.shifts.iter().all(|(name, axis, at, n, _)| {
                name.len() <= MAX_SHORT_TEXT
                    && *axis <= 1
                    && {
                        let lim = if *axis == 0 { MAX_ROWS } else { MAX_COLS };
                        *at < lim && *n <= lim
                    }
            })
    }
}

/// Zero-allocation streaming JSON byte counter that aborts immediately once
/// `limit` bytes are exceeded (avoids transient 6–48 MiB `Vec<u8>` allocations).
struct BoundedLenWriter {
    len: usize,
    limit: usize,
}

impl BoundedLenWriter {
    #[inline]
    fn new(limit: usize) -> Self {
        Self { len: 0, limit }
    }
}

impl std::io::Write for BoundedLenWriter {
    #[inline]
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let next = self.len.saturating_add(buf.len());
        if next > self.limit {
            self.len = next;
            return Err(std::io::Error::other("wire limit exceeded"));
        }
        self.len = next;
        Ok(buf.len())
    }

    #[inline]
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[inline]
pub(crate) fn json_fits_limit<T: Serialize>(value: &T, limit: usize) -> bool {
    let mut writer = BoundedLenWriter::new(limit);
    serde_json::to_writer(&mut writer, value).is_ok() && writer.len <= limit
}

pub(crate) struct StylePaletteBuilder {
    palette: Vec<(CellStyle, StyleExtras)>,
    index: HashMap<(u64, bool), Vec<u16>>,
    sid_cache_table: Option<*const StyleTable>,
    sid_cache: HashMap<u16, u16>,
}

impl StylePaletteBuilder {
    pub(crate) fn new() -> Self {
        Self {
            palette: Vec::new(),
            index: HashMap::new(),
            sid_cache_table: None,
            sid_cache: HashMap::new(),
        }
    }

    fn intern(&mut self, wb: &Workbook, sid: u16) -> Option<u16> {
        let table_ptr = &wb.styles as *const StyleTable;
        if self.sid_cache_table == Some(table_ptr) {
            if let Some(&cached) = self.sid_cache.get(&sid) {
                return Some(cached);
            }
        } else {
            self.sid_cache.clear();
            self.sid_cache_table = Some(table_ptr);
        }
        let st = wb.styles.get(sid).clone();
        let ex = StyleExtras::read(wb, sid);
        let key = (crate::sync::cell_style_hash(&st), ex.quote);
        if let Some(bucket) = self.index.get(&key) {
            for &id in bucket {
                let (pst, pex) = &self.palette[id as usize];
                if *pst == st && *pex == ex {
                    self.sid_cache.insert(sid, id);
                    return Some(id);
                }
            }
        }
        let id = u16::try_from(self.palette.len()).ok()?;
        self.palette.push((st, ex));
        self.index.entry(key).or_default().push(id);
        self.sid_cache.insert(sid, id);
        Some(id)
    }

    pub(crate) fn finish(self) -> Vec<(CellStyle, StyleExtras)> {
        self.palette
    }
}

fn diff_axis_spans(reconstructed: &LayoutAxis, desired: &LayoutAxis) -> Vec<(u32, u32, Option<f32>)> {
    if reconstructed == desired {
        return Vec::new();
    }
    let mut bounds: Vec<u32> = Vec::new();
    for sp in reconstructed.spans().iter().chain(desired.spans().iter()) {
        bounds.push(sp.start);
        if let Some(after) = sp.end.checked_add(1) {
            bounds.push(after);
        }
    }
    bounds.sort_unstable();
    bounds.dedup();
    let def_desired = desired.default_size();
    let mut out: Vec<(u32, u32, Option<f32>)> = Vec::new();
    for i in 0..bounds.len() {
        let lo = bounds[i];
        let hi = if i + 1 < bounds.len() {
            bounds[i + 1] - 1
        } else {
            let max_end = reconstructed
                .spans()
                .last()
                .map(|s| s.end)
                .into_iter()
                .chain(desired.spans().last().map(|s| s.end))
                .max()
                .unwrap_or(lo);
            if lo > max_end {
                break;
            }
            max_end
        };
        if lo > hi {
            continue;
        }
        let r_sz = reconstructed.size(lo);
        let d_sz = desired.size(lo);
        if r_sz.to_bits() != d_sz.to_bits() {
            let val = ((d_sz - def_desired).abs() >= 0.01).then_some(d_sz);
            if let Some(last) = out.last_mut()
                && last.1.saturating_add(1) == lo
                && last.2.map(f32::to_bits) == val.map(f32::to_bits)
            {
                last.1 = hi;
            } else {
                out.push((lo, hi, val));
            }
        }
    }
    out
}

fn apply_axis_span_diffs(axis: &mut LayoutAxis, diffs: &[(u32, u32, Option<f32>)]) -> bool {
    if diffs.is_empty() {
        return false;
    }
    // Validated axis deltas are already sorted and disjoint. Restore the
    // default by removing overrides, and recompute visibility/revisions once.
    let def = axis.default_size();
    let runs: Vec<_> = diffs
        .iter()
        .map(|&(lo, hi, size)| (lo, hi, size.filter(|v| (*v - def).abs() >= 0.01)))
        .collect();
    #[cfg(test)]
    m5p2b_history::SPANS.with(|v| v.set(v.get() + axis.spans().len() + runs.len()));
    axis.set_runs(&runs);
    true
}

fn diff_level_runs(
    reconstructed: &HashMap<u32, u8>,
    desired: &HashMap<u32, u8>,
) -> Vec<(u32, u32, Option<u8>)> {
    if reconstructed == desired {
        return Vec::new();
    }
    let mut keys: Vec<u32> = reconstructed
        .keys()
        .chain(desired.keys())
        .copied()
        .collect();
    keys.sort_unstable();
    keys.dedup();
    let mut out: Vec<(u32, u32, Option<u8>)> = Vec::new();
    for k in keys {
        let r = reconstructed.get(&k).copied().filter(|&lv| lv > 0);
        let d = desired.get(&k).copied().filter(|&lv| lv > 0);
        if r != d {
            if let Some(last) = out.last_mut()
                && last.1.saturating_add(1) == k
                && last.2 == d
            {
                last.1 = k;
            } else {
                out.push((k, k, d));
            }
        }
    }
    out
}

fn apply_level_runs(map: &mut HashMap<u32, u8>, runs: &[(u32, u32, Option<u8>)]) -> bool {
    if runs.is_empty() {
        return false;
    }
    let mut changed = false;
    for &(lo, hi, val) in runs {
        for idx in lo..=hi {
            match val {
                Some(lv) if lv > 0 => {
                    if map.insert(idx, lv) != Some(lv) {
                        changed = true;
                    }
                }
                _ => {
                    if map.remove(&idx).is_some() {
                        changed = true;
                    }
                }
            }
        }
    }
    changed
}

fn valid_level_runs(runs: &[(u32, u32, Option<u8>)], limit: u32) -> bool {
    if runs.len() > MAX_SUBTOTAL_INSERTIONS {
        return false;
    }
    let mut total_rows = 0u64;
    let mut prev_hi: Option<u32> = None;
    for &(lo, hi, lv) in runs {
        if lo > hi || hi >= limit || lv.is_some_and(|v| v == 0 || v > 7) {
            return false;
        }
        if let Some(p) = prev_hi
            && lo <= p
        {
            return false;
        }
        total_rows = total_rows.saturating_add(u64::from(hi - lo) + 1);
        prev_hi = Some(hi);
    }
    total_rows <= u64::from(MAX_ROWS)
}

fn valid_axis_size_diffs(diffs: &[(u32, u32, Option<f32>)], limit: u32) -> bool {
    if diffs.len() > MAX_SUBTOTAL_INSERTIONS {
        return false;
    }
    let mut prev_hi: Option<u32> = None;
    for &(lo, hi, sz) in diffs {
        if lo > hi || hi >= limit {
            return false;
        }
        if let Some(p) = prev_hi
            && lo <= p
        {
            return false;
        }
        if sz.is_some_and(|v| !v.is_finite() || !(0.0..=MAX_AXIS_SIZE).contains(&v)) {
            return false;
        }
        prev_hi = Some(hi);
    }
    true
}

/// Digests of the metadata an undo writes back as whole lists, taken right after the operation.
/// Undo refuses if a peer changed one of them since. Metadata the undo leaves to the inverse
/// shift is absent, so unrelated edits do not block it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PostOpMetaDigests {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merges: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden_rows: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pivots: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cf: Vec<(usize, u64)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dv: Vec<(usize, u64)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sparklines: Vec<(usize, u64)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub threads: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hyperlinks: Vec<(usize, u64)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub charts: Vec<(usize, u64)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub textboxes: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub foreign_textboxes: Vec<(usize, u64)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pictures: Option<u64>,
    /// Tables a whole row or column move writes back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tables: Option<u64>,
    /// Text of the defined names the undo writes back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub names: Option<u64>,
}

struct MetaDigestWriter(u64);

impl MetaDigestWriter {
    fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }

    fn write_bytes(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0 ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
        }
    }

    fn finish(self) -> u64 {
        self.0 ^ (self.0 >> 32)
    }
}

impl std::io::Write for MetaDigestWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.write_bytes(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn digest_json<T: Serialize + ?Sized>(value: &T) -> u64 {
    let mut w = MetaDigestWriter::new();
    let _ = serde_json::to_writer(&mut w, value);
    w.finish()
}

fn digest_sheet_notes(sh: &Sheet) -> u64 {
    let mut items: Vec<(u32, u32, &str, &str)> = sh
        .notes
        .iter()
        .map(|(k, n)| (k.row, k.col, n.author.as_str(), n.text.as_str()))
        .collect();
    items.sort_unstable();
    digest_json(&items)
}

fn digest_sheet_threads(sh: &Sheet) -> u64 {
    let mut items: Vec<(u32, u32, bool, &Vec<crate::notes::ThreadEntry>)> = sh
        .threads
        .iter()
        .map(|(k, t)| (k.row, k.col, t.resolved, &t.entries))
        .collect();
    items.sort_unstable_by_key(|&(r, c, ..)| (r, c));
    digest_json(&items)
}

fn digest_sheet_hyperlinks(sh: &Sheet) -> u64 {
    let mut items: Vec<((u32, u32), &Hyperlink)> =
        sh.hyperlinks.iter().map(|(&pos, l)| (pos, l)).collect();
    items.sort_unstable_by_key(|&(pos, _)| pos);
    digest_json(&items)
}

fn digest_sheet_charts(sh: &Sheet) -> u64 {
    let charts: Vec<crate::canvas_sync::PortableChart> = sh
        .charts
        .iter()
        .map(|ch| {
            let mut p = crate::canvas_sync::PortableChart::from_chart(ch);
            // Strip save-assigned package paths and ref-backed cached display values so
            // delegated saves or recalculations do not block structural undo.
            p.part.clear();
            p.drawing.clear();
            if !p.title_ref.is_empty() {
                p.title.clear();
            }
            if !p.x_axis.title_ref.is_empty() {
                p.axis_x.clear();
                p.x_axis.title.clear();
            }
            if !p.y_axis.title_ref.is_empty() {
                p.axis_y.clear();
                p.y_axis.title.clear();
            }
            if !p.y2_axis.title_ref.is_empty() {
                p.y2_axis.title.clear();
            }
            for s in &mut p.series {
                if !s.name_ref.is_empty() {
                    s.name.clear();
                }
                if !s.cat_ref.is_empty() {
                    s.cats.clear();
                    s.xv.clear();
                }
                if !s.val_ref.is_empty() {
                    s.vals.clear();
                }
                if !s.size_ref.is_empty() {
                    s.sizes.clear();
                }
            }
            p
        })
        .collect();
    digest_json(&charts)
}

fn digest_sheet_textboxes(sh: &Sheet) -> u64 {
    let tbs: Vec<crate::canvas_sync::PortableTextBox> = sh
        .textboxes
        .iter()
        .map(crate::canvas_sync::PortableTextBox::from_textbox)
        .collect();
    digest_json(&tbs)
}

fn digest_sheet_pictures(sh: &Sheet) -> u64 {
    let pics: Vec<crate::canvas_sync::PortablePictureMeta> = sh
        .pictures
        .iter()
        .map(|pic| {
            let mut meta = crate::canvas_sync::PortablePictureMeta::from_picture(pic);
            // Strip save-assigned package part so saving does not block structural undo.
            meta.part.clear();
            meta
        })
        .collect();
    digest_json(&pics)
}

fn name_slot(
    names: &[(String, Option<usize>, String)],
    name: &str,
    scope: Option<usize>,
) -> Option<usize> {
    names
        .iter()
        .position(|(n, s, _)| *s == scope && n.to_lowercase() == name.to_lowercase())
}

impl PostOpMetaDigests {
    fn is_empty(&self) -> bool {
        self.merges.is_none()
            && self.filter.is_none()
            && self.hidden_rows.is_none()
            && self.pivots.is_none()
            && self.cf.is_empty()
            && self.dv.is_empty()
            && self.sparklines.is_empty()
            && self.notes.is_none()
            && self.threads.is_none()
            && self.hyperlinks.is_empty()
            && self.charts.is_empty()
            && self.textboxes.is_none()
            && self.foreign_textboxes.is_empty()
            && self.pictures.is_none()
            && self.tables.is_none()
            && self.names.is_none()
    }

    pub(crate) fn capture(
        wb: &Workbook,
        sheet: usize,
        undo: &PortableStructuralUndoDelta,
    ) -> Option<Self> {
        let sh = wb.sheets.get(sheet)?;
        let per_sheet = |sheets: BTreeSet<usize>, digest: &dyn Fn(&Sheet) -> u64| {
            sheets
                .into_iter()
                .map(|si| Some((si, digest(wb.sheets.get(si)?))))
                .collect::<Option<Vec<_>>>()
        };
        Some(Self {
            merges: undo.merges.is_some().then(|| digest_json(&sh.merges[..])),
            filter: undo
                .filter
                .is_some()
                .then(|| digest_json(&sh.filter.as_ref().map(OverlayFilter::capture))),
            hidden_rows: undo
                .hidden_rows
                .is_some()
                .then(|| digest_json(&sh.hidden_rows.intervals())),
            // A save reassigns package parts and drains the removal list; neither is a peer's edit.
            pivots: undo.pivots.is_some().then(|| {
                let models: Vec<_> = wb
                    .pivots
                    .iter()
                    .map(|p| {
                        let mut model = PortablePivotModel::from_model(p, wb);
                        model.clear_save_bookkeeping();
                        model
                    })
                    .collect();
                digest_json(&models)
            }),
            cf: per_sheet(undo.cf.iter().map(|c| c.0).collect(), &|s| digest_json(&s.cf))?,
            dv: per_sheet(undo.dv.iter().map(|d| d.0).collect(), &|s| digest_json(&s.dv))?,
            sparklines: per_sheet(undo.sparklines.iter().map(|s| s.0).collect(), &|s| {
                digest_json(&crate::peer_meta::canonical_sparklines(&s.sparklines))
            })?,
            notes: (!undo.notes.is_empty()).then(|| digest_sheet_notes(sh)),
            threads: (!undo.threads.is_empty()).then(|| digest_sheet_threads(sh)),
            hyperlinks: per_sheet(
                undo.hyperlinks.iter().map(|h| h.0).collect(),
                &digest_sheet_hyperlinks,
            )?,
            charts: per_sheet(
                undo.charts.iter().map(|c| c.0).collect(),
                &digest_sheet_charts,
            )?,
            textboxes: (!undo.textboxes.is_empty()
                || undo.textbox_links.iter().any(|t| t.0 == sheet))
            .then(|| digest_sheet_textboxes(sh)),
            foreign_textboxes: per_sheet(
                undo.textbox_links
                    .iter()
                    .filter(|t| t.0 != sheet)
                    .map(|t| t.0)
                    .collect(),
                &digest_sheet_textboxes,
            )?,
            pictures: (!undo.pictures.is_empty() || !undo.picture_placements.is_empty())
                .then(|| digest_sheet_pictures(sh)),
            tables: None,
            names: undo.names.as_ref().map(|names| {
                let live: Vec<Option<&str>> = names
                    .iter()
                    .map(|(name, scope, _)| {
                        name_slot(&wb.names, name, *scope).map(|i| wb.names[i].2.as_str())
                    })
                    .collect();
                digest_json(&live)
            }),
        })
    }

    pub(crate) fn valid(&self, sheet_count: usize) -> bool {
        let ok = |v: &[(usize, u64)]| {
            v.len() <= sheet_count
                && v.iter().all(|&(si, _)| si < sheet_count)
                && v.windows(2).all(|w| w[0].0 < w[1].0)
        };
        ok(&self.cf)
            && ok(&self.dv)
            && ok(&self.sparklines)
            && ok(&self.hyperlinks)
            && ok(&self.charts)
            && ok(&self.foreign_textboxes)
    }

    pub(crate) fn matches(
        &self,
        wb: &Workbook,
        sheet: usize,
        undo: &PortableStructuralUndoDelta,
    ) -> bool {
        let live = Self::capture(wb, sheet, undo).map(|mut live| {
            live.tables = self.tables.map(|_| digest_json(&wb.sheets[sheet].tables));
            live
        });
        live.as_ref() == Some(self)
    }
}

/// Sparse portable delta that turns `inverse_shift(after_wb)` into bit-for-bit semantic
/// equality with `before_wb` across all 16 `CoordParticipant`s + `biff8_row_ops`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PortableStructuralUndoDelta {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub restored_cells: Vec<PortableAxisCell>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub formula_guards: Vec<FormulaGuard>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<((u32, u32), Option<Note>)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub threads: Vec<((u32, u32), Option<ThreadedComment>)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rich: Vec<((u32, u32), Option<Vec<RichRun>>)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hyperlinks: Vec<(usize, (u32, u32), Option<Hyperlink>)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignored_errors: Vec<((u32, u32), bool)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub declared_dynamic: Vec<((u32, u32), bool)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub row_sizes: Vec<(u32, u32, Option<f32>)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub col_sizes: Vec<(u32, u32, Option<f32>)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub row_styles: Vec<(u32, Option<u16>)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub col_styles: Vec<(u32, Option<u16>)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub row_style_spans: Vec<(u32, u32, Option<u16>)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub col_style_spans: Vec<(u32, u32, Option<u16>)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden_rows: Option<Vec<(u32, u32)>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_row_heights: Option<IndexRestore>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden_rows_user: Option<IndexRestore>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden_cols: Option<IndexRestore>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub row_levels: Vec<(u32, u32, Option<u8>)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub col_levels: Vec<(u32, u32, Option<u8>)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outline_summary_below: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merges: Option<Vec<Rect>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub merge_deltas: Vec<(Rect, bool)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cf: Vec<(usize, CfSheet)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dv: Vec<(usize, Vec<DataValidation>)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tables: Option<Vec<Table>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<Option<OverlayFilter>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub freeze: Option<Option<(u32, u32)>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<Box<PageSetup>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arrays: Option<Vec<((u32, u32), Rect)>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scenarios: Option<Box<ScenarioState>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protected_ranges: Option<Vec<ProtectedRange>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sparklines: Vec<(usize, Vec<Sparkline>)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub charts: Vec<(usize, usize, ChartRefsSnapshot, Rect)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pictures: Vec<(usize, Rect, [i64; 4])>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub picture_placements: Vec<(usize, crate::pic::PicturePlacement)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub textboxes: Vec<(usize, AnchorPoint, AnchorPoint)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub textbox_links: Vec<(usize, usize, String)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub foreign_anchors: Vec<(usize, AnchorPoint, Option<AnchorPoint>)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub display_shapes: Vec<(usize, AnchorPoint, AnchorPoint)>,
    /// Only the names the inverse operation gets wrong, with their original text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub names: Option<Vec<(String, Option<usize>, String)>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) sources: Vec<(String, SourceGeometry)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pivots: Option<Box<PortablePivotsUndo>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub biff8_row_ops: Option<Vec<BiffRowOp>>,
    /// Column operations of the same journal with their place in it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub biff8_col_ops: Vec<(u32, BiffRowOp)>,
    /// Post-operation digests of the metadata above, checked before a `DeleteBandRowsPatch` undo.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post_op_meta_digests: Option<Box<PostOpMetaDigests>>,
}

impl PortableStructuralUndoDelta {
    /// Capture the exact sparse diff needed to reconstruct `before` from `reconstructed`
    /// (where `reconstructed` is obtained by running the inverse structural op(s) on `after`).
    /// `map_before_to_after` maps a `(sheet, before_row, before_col)` coordinate to its
    /// post-forward `(after_row, after_col)` coordinate (returning `None` if deleted).
    pub(crate) fn capture(
        sheet: usize,
        before: &Workbook,
        after: &Workbook,
        reconstructed: &Workbook,
        palette: &mut StylePaletteBuilder,
        deleted_rect: Option<Rect>,
        map_before_to_after: impl Fn(usize, u32, u32) -> Option<(u32, u32)>,
        too_large_err: &'static str,
    ) -> Result<Self, String> {
        let mut out = Self::default();

        // 1. Cells & explicit styles across all sheets.
        for (si, (b_sh, r_sh)) in before.sheets.iter().zip(&reconstructed.sheets).enumerate() {
            let mut touched = CellJournal::default();
            b_sh.cells().diff_into_journal(r_sh.cells(), &mut touched);
            b_sh.styles.diff_into_journal(&r_sh.styles, &mut touched);
            if si == sheet
                && let Some(drect) = deleted_rect
            {
                for (k, _) in b_sh.iter_rect_views(drect) {
                    touched.insert(k);
                }
                for (k, _) in b_sh.styles.iter_rect(drect) {
                    touched.insert(k);
                }
            }
            if out.restored_cells.len().saturating_add(touched.len()) > MAX_STRUCTURAL_UNDO_CELLS {
                return Err(too_large_err.into());
            }
            let mut coords: Vec<CellRef> = touched.iter().collect();
            coords.sort_unstable();
            for key in coords {
                let (row, col) = (key.row, key.col);
                let b_val = ShiftValue::read_authored(b_sh, row, col);
                let r_val = ShiftValue::read_authored(r_sh, row, col);
                let b_sid = b_sh.explicit_style_of(row, col);
                let r_sid = r_sh.explicit_style_of(row, col);
                let same_style = match (b_sid, r_sid) {
                    (None, None) => true,
                    (Some(a), Some(b)) => {
                        before.styles.get(a) == reconstructed.styles.get(b)
                            && StyleExtras::read(before, a) == StyleExtras::read(reconstructed, b)
                    }
                    _ => false,
                };
                let in_deleted = si == sheet
                    && deleted_rect.is_some_and(|r| {
                        row >= r.0 && row <= r.2 && col >= r.1 && col <= r.3
                    });
                let has_input = !matches!(b_val.value, ValueWire::Empty) || b_val.formula.is_some();
                let changes_input = if in_deleted {
                    has_input || b_val != r_val
                } else {
                    b_val != r_val
                };
                if !changes_input && same_style && !(in_deleted && b_sid.is_some()) {
                    continue;
                }
                let after_pos = map_before_to_after(si, row, col);
                let keeps_style = same_style && after_pos.is_some();
                let style_idx = match b_sid.filter(|_| !keeps_style) {
                    Some(sid) => Some(palette.intern(before, sid).ok_or_else(|| too_large_err.to_string())?),
                    None => None,
                };
                if changes_input
                    && let Some((ar, ac)) = after_pos
                    && let Some(a_sh) = after.sheets.get(si)
                {
                    let a_val = ShiftValue::read_authored(a_sh, ar, ac);
                    out.formula_guards.push(FormulaGuard {
                        sheet: si,
                        before_row: row,
                        before_col: col,
                        after_row: ar,
                        after_col: ac,
                        before: b_val.clone(),
                        after: a_val,
                    });
                }
                out.restored_cells.push(PortableAxisCell {
                    sheet: si,
                    row,
                    col,
                    value: b_val,
                    style_idx,
                    changes_input,
                    keeps_style,
                });
                if out.restored_cells.len() > MAX_STRUCTURAL_UNDO_CELLS {
                    return Err(too_large_err.into());
                }
            }
        }

        Self::capture_metadata(sheet, before, reconstructed, palette, too_large_err, &mut out)?;
        Ok(out)
    }

    fn capture_merge_diff(b_sh: &Sheet, r_sh: &Sheet, out: &mut Self) {
        if b_sh.merges != r_sh.merges {
            let b_set: BTreeSet<Rect> = b_sh.merges.iter().copied().collect();
            let r_set: BTreeSet<Rect> = r_sh.merges.iter().copied().collect();
            for &m in r_set.difference(&b_set) {
                out.merge_deltas.push((m, false));
            }
            for &m in b_set.difference(&r_set) {
                out.merge_deltas.push((m, true));
            }
            out.merges = Some(b_sh.merges.to_vec());
        }
    }

    fn capture_pivot_diff(before: &Workbook, reconstructed: &Workbook, out: &mut Self) {
        let pivots_differ = before.pivots_removed_parts != reconstructed.pivots_removed_parts
            || before.pivot_shifts != reconstructed.pivot_shifts
            || before.pivots.len() != reconstructed.pivots.len()
            || crate::pivot_sync::pivots_digest(before)
                != crate::pivot_sync::pivots_digest(reconstructed);
        if pivots_differ {
            out.pivots = Some(Box::new(PortablePivotsUndo {
                models: before
                    .pivots
                    .iter()
                    .map(|p| PortablePivotModel::from_model(p, before))
                    .collect(),
                removed_parts: before.pivots_removed_parts.clone(),
                shifts: before.pivot_shifts.clone(),
                removed_after: None,
            }));
        }
    }

    fn capture_metadata(
        sheet: usize,
        before: &Workbook,
        reconstructed: &Workbook,
        palette: &mut StylePaletteBuilder,
        too_large_err: &'static str,
        out: &mut Self,
    ) -> Result<(), String> {
        let b_sh = &before.sheets[sheet];
        let r_sh = &reconstructed.sheets[sheet];

        // 2. Target-sheet notes, threads, rich text, ignored errors, declared dynamic formulas.
        if b_sh.notes != r_sh.notes {
            let keys: BTreeSet<CellRef> = b_sh.notes.keys().chain(r_sh.notes.keys()).copied().collect();
            for k in keys {
                let bv = b_sh.notes.get(&k);
                let rv = r_sh.notes.get(&k);
                if bv != rv {
                    out.notes.push(((k.row, k.col), bv.cloned()));
                }
            }
        }
        if b_sh.threads != r_sh.threads {
            let keys: BTreeSet<CellRef> =
                b_sh.threads.keys().chain(r_sh.threads.keys()).copied().collect();
            for k in keys {
                let bv = b_sh.threads.get(&k);
                let rv = r_sh.threads.get(&k);
                if bv != rv {
                    out.threads.push(((k.row, k.col), bv.cloned()));
                }
            }
        }
        if b_sh.rich != r_sh.rich {
            let keys: BTreeSet<(u32, u32)> =
                b_sh.rich.keys().chain(r_sh.rich.keys()).copied().collect();
            for k in keys {
                let bv = b_sh.rich.get(&k);
                let rv = r_sh.rich.get(&k);
                if bv != rv {
                    out.rich.push((k, bv.cloned()));
                }
            }
        }
        for (si, (bs, rs)) in before.sheets.iter().zip(&reconstructed.sheets).enumerate() {
            if bs.hyperlinks != rs.hyperlinks {
                let keys: BTreeSet<(u32, u32)> = bs
                    .hyperlinks
                    .keys()
                    .chain(rs.hyperlinks.keys())
                    .copied()
                    .collect();
                for k in keys {
                    let bv = bs.hyperlinks.get(&k);
                    let rv = rs.hyperlinks.get(&k);
                    if bv != rv {
                        out.hyperlinks.push((si, k, bv.cloned()));
                    }
                }
            }
        }
        if b_sh.ignored_errors != r_sh.ignored_errors {
            let keys: BTreeSet<(u32, u32)> = b_sh
                .ignored_errors
                .iter()
                .chain(r_sh.ignored_errors.iter())
                .copied()
                .collect();
            for k in keys {
                let bv = b_sh.ignored_errors.contains(&k);
                let rv = r_sh.ignored_errors.contains(&k);
                if bv != rv {
                    out.ignored_errors.push((k, bv));
                }
            }
        }
        if b_sh.declared_dynamic_formulas != r_sh.declared_dynamic_formulas {
            let keys: BTreeSet<CellRef> = b_sh
                .declared_dynamic_formulas
                .iter()
                .chain(r_sh.declared_dynamic_formulas.iter())
                .copied()
                .collect();
            for k in keys {
                let bv = b_sh.declared_dynamic_formulas.contains(&k);
                let rv = r_sh.declared_dynamic_formulas.contains(&k);
                if bv != rv {
                    out.declared_dynamic.push(((k.row, k.col), bv));
                }
            }
        }

        // 3. Target-sheet axis sizes, axis styles, hidden intervals, outline levels.
        out.row_sizes = diff_axis_spans(&r_sh.rows, &b_sh.rows);
        out.col_sizes = diff_axis_spans(&r_sh.cols, &b_sh.cols);
        if b_sh.row_styles != r_sh.row_styles {
            let mut err: Option<String> = None;
            b_sh.row_styles
                .visit_diff_spans(&r_sh.row_styles, |lo, hi, bv, _rv| {
                    let idx = match bv {
                        Some(sid) => match palette.intern(before, sid) {
                            Some(i) => Some(i),
                            None => {
                                err = Some(too_large_err.to_string());
                                return std::ops::ControlFlow::Break(());
                            }
                        },
                        None => None,
                    };
                    if lo == hi {
                        out.row_styles.push((lo, idx));
                    } else {
                        out.row_style_spans.push((lo, hi, idx));
                    }
                    std::ops::ControlFlow::Continue(())
                });
            if let Some(e) = err {
                return Err(e);
            }
        }
        if b_sh.col_styles != r_sh.col_styles {
            let mut err: Option<String> = None;
            b_sh.col_styles
                .visit_diff_spans(&r_sh.col_styles, |lo, hi, bv, _rv| {
                    let idx = match bv {
                        Some(sid) => match palette.intern(before, sid) {
                            Some(i) => Some(i),
                            None => {
                                err = Some(too_large_err.to_string());
                                return std::ops::ControlFlow::Break(());
                            }
                        },
                        None => None,
                    };
                    if lo == hi {
                        out.col_styles.push((lo, idx));
                    } else {
                        out.col_style_spans.push((lo, hi, idx));
                    }
                    std::ops::ControlFlow::Continue(())
                });
            if let Some(e) = err {
                return Err(e);
            }
        }
        if b_sh.hidden_rows != r_sh.hidden_rows {
            out.hidden_rows = Some(b_sh.hidden_rows.intervals().to_vec());
        }
        out.auto_row_heights =
            IndexRestore::between(&r_sh.auto_row_heights, &b_sh.auto_row_heights);
        out.hidden_rows_user =
            IndexRestore::between(&r_sh.hidden_rows_user, &b_sh.hidden_rows_user);
        out.hidden_cols = IndexRestore::between(&r_sh.hidden_cols, &b_sh.hidden_cols);
        out.row_levels = diff_level_runs(&r_sh.row_levels, &b_sh.row_levels);
        out.col_levels = diff_level_runs(&r_sh.col_levels, &b_sh.col_levels);
        if b_sh.outline_summary_below != r_sh.outline_summary_below {
            out.outline_summary_below = Some(b_sh.outline_summary_below);
        }

        // 4. Merges, CF, DV, Tables, AutoFilter, Freeze, Page, Arrays, Scenarios, ProtectedRanges.
        Self::capture_merge_diff(b_sh, r_sh, out);
        for (si, (bs, rs)) in before.sheets.iter().zip(&reconstructed.sheets).enumerate() {
            if bs.cf != rs.cf {
                out.cf.push((si, bs.cf.clone()));
            }
            if bs.dv != rs.dv {
                out.dv.push((si, bs.dv.clone()));
            }
            if bs.sparklines != rs.sparklines {
                out.sparklines.push((si, bs.sparklines.clone()));
            }
            for (ci, (bc, rc)) in bs.charts.iter().zip(rs.charts.iter()).enumerate() {
                let b_refs = ChartRefsSnapshot::read(bc);
                let r_refs = ChartRefsSnapshot::read(rc);
                if b_refs != r_refs || bc.anchor != rc.anchor {
                    out.charts.push((si, ci, b_refs, bc.anchor));
                }
            }
        }
        if b_sh.tables != r_sh.tables {
            out.tables = Some(b_sh.tables.clone());
        }
        if b_sh.filter != r_sh.filter {
            out.filter = Some(b_sh.filter.as_ref().map(OverlayFilter::capture));
        }
        if b_sh.freeze != r_sh.freeze {
            out.freeze = Some(b_sh.freeze);
        }
        if b_sh.page != r_sh.page {
            out.page = Some(Box::new(b_sh.page.clone()));
        }
        if b_sh.arrays != r_sh.arrays {
            out.arrays = Some(
                b_sh.arrays
                    .iter()
                    .map(|&(a, rect)| ((a.row, a.col), rect))
                    .collect(),
            );
        }
        if b_sh.scenarios != r_sh.scenarios || b_sh.scenario_settings != r_sh.scenario_settings {
            out.scenarios = Some(Box::new(ScenarioState::capture(b_sh)));
        }
        if b_sh.protected_ranges != r_sh.protected_ranges {
            out.protected_ranges = Some(b_sh.protected_ranges.clone());
        }

        // 5. Drawing anchors (pictures, textboxes, foreign_anchors, display_shapes).
        for (pi, (bp, rp)) in b_sh.pictures.iter().zip(r_sh.pictures.iter()).enumerate() {
            if bp.rect != rp.rect || bp.off != rp.off {
                out.pictures.push((pi, bp.rect, bp.off));
            }
            if bp.placement != rp.placement {
                out.picture_placements.push((pi, bp.placement));
            }
        }
        for (ti, (bt, rt)) in b_sh.textboxes.iter().zip(r_sh.textboxes.iter()).enumerate() {
            if bt.from != rt.from || bt.to != rt.to {
                out.textboxes.push((ti, bt.from, bt.to));
            }
        }
        for (si, (bs, rs)) in before.sheets.iter().zip(&reconstructed.sheets).enumerate() {
            for (ti, (bt, rt)) in bs.textboxes.iter().zip(rs.textboxes.iter()).enumerate() {
                if bt.textlink != rt.textlink {
                    out.textbox_links.push((si, ti, bt.textlink.clone()));
                }
            }
        }
        for (fi, (bf, rf)) in b_sh
            .foreign_anchors
            .iter()
            .zip(r_sh.foreign_anchors.iter())
            .enumerate()
        {
            if bf.from != rf.from || bf.to != rf.to {
                out.foreign_anchors.push((fi, bf.from, bf.to));
            }
        }
        for (di, (bd, rd)) in b_sh
            .display_shapes
            .iter()
            .zip(r_sh.display_shapes.iter())
            .enumerate()
        {
            if bd.from != rd.from || bd.to != rd.to {
                out.display_shapes.push((di, bd.from, bd.to));
            }
        }

        // 6. Workbook-level defined names, sources, pivots, biff8_row_ops.
        let lost_names: Vec<_> = before
            .names
            .iter()
            .enumerate()
            .filter(|(i, name)| {
                // Both lists normally line up; look the name up only when they do not.
                crate::room_tx::is_shared_defined_name(&name.0)
                    && reconstructed.names.get(*i) != Some(*name)
                    && name_slot(&reconstructed.names, &name.0, name.1)
                        .is_none_or(|r| reconstructed.names[r].2 != name.2)
            })
            .map(|(_, name)| name.clone())
            .collect();
        if !lost_names.is_empty() {
            out.names = Some(lost_names);
        }
        for (bs, rs) in before.sources.iter().zip(&reconstructed.sources) {
            if bs != rs {
                out.sources.push((bs.name.clone(), SourceGeometry::read(bs)));
            }
        }
        Self::capture_pivot_diff(before, reconstructed, out);
        if before.biff8_source.is_some() && before.biff8_row_ops != reconstructed.biff8_row_ops {
            let (rows, cols) = crate::model::split_axis_ops(&before.biff8_row_ops);
            out.biff8_row_ops = Some(rows);
            out.biff8_col_ops = cols;
        }

        Ok(())
    }

    pub(crate) fn wire_valid(&self, sheet_count: usize, palette_len: usize) -> bool {
        if self.restored_cells.len() > MAX_STRUCTURAL_UNDO_CELLS
            || self.formula_guards.len() > MAX_STRUCTURAL_UNDO_CELLS
            || self.notes.len() > MAX_STRUCTURAL_UNDO_CELLS
            || self.threads.len() > MAX_STRUCTURAL_UNDO_CELLS
            || self.rich.len() > MAX_STRUCTURAL_UNDO_CELLS
            || self.hyperlinks.len() > MAX_STRUCTURAL_UNDO_CELLS
            || self.ignored_errors.len() > MAX_STRUCTURAL_UNDO_CELLS
            || self.declared_dynamic.len() > MAX_STRUCTURAL_UNDO_CELLS
            || self.row_styles.len() > MAX_STRUCTURAL_UNDO_CELLS
            || self.col_styles.len() > MAX_COLS as usize
            || self.row_style_spans.len() > MAX_STRUCTURAL_UNDO_CELLS
            || self.col_style_spans.len() > MAX_COLS as usize
            || self.merge_deltas.len() > 65_536
            || self.cf.len() > sheet_count
            || self.dv.len() > sheet_count
            || self.sparklines.len() > sheet_count
            || self.charts.len() > 4_096
            || self.pictures.len() > 4_096
            || self.picture_placements.len() > 4_096
            || self.textboxes.len() > 4_096
            || self.textbox_links.len() > 4_096
            || self.foreign_anchors.len() > 16_384
            || self.display_shapes.len() > 16_384
            || self.sources.len() > 1_024
        {
            return false;
        }
        let mut prev_key: Option<(usize, u32, u32)> = None;
        let mut seen_cells: Option<HashSet<(usize, u32, u32)>> = None;
        for (idx, c) in self.restored_cells.iter().enumerate() {
            if !(c.sheet < sheet_count
                && valid_point(c.row, c.col)
                && valid_shift_value(&c.value)
                && c.style_idx.is_none_or(|i| (i as usize) < palette_len)
                && (!c.keeps_style || (c.style_idx.is_none() && c.changes_input)))
            {
                return false;
            }
            let key = (c.sheet, c.row, c.col);
            if let Some(seen) = &mut seen_cells {
                if !seen.insert(key) {
                    return false;
                }
            } else if let Some(prev) = prev_key {
                if key == prev {
                    return false;
                } else if key < prev {
                    let mut set = HashSet::with_capacity(self.restored_cells.len());
                    for prev_c in &self.restored_cells[..idx] {
                        set.insert((prev_c.sheet, prev_c.row, prev_c.col));
                    }
                    if !set.insert(key) {
                        return false;
                    }
                    seen_cells = Some(set);
                } else {
                    prev_key = Some(key);
                }
            } else {
                prev_key = Some(key);
            }
        }
        if !self.formula_guards.iter().all(|g| g.valid(sheet_count)) {
            return false;
        }
        if !self
            .notes
            .iter()
            .all(|&((r, c), ref n)| valid_point(r, c) && n.as_ref().is_none_or(|v| valid_note(r, c, v)))
        {
            return false;
        }
        if !self
            .threads
            .iter()
            .all(|&((r, c), ref t)| valid_point(r, c) && t.as_ref().is_none_or(|v| valid_thread(r, c, v)))
        {
            return false;
        }
        if !self.rich.iter().all(|&((r, c), _)| valid_point(r, c)) {
            return false;
        }
        if !self.hyperlinks.iter().all(|&(si, (r, c), ref l)| {
            si < sheet_count && valid_point(r, c) && l.as_ref().is_none_or(|v| valid_link(r, c, v))
        }) {
            return false;
        }
        if !self
            .ignored_errors
            .iter()
            .all(|&((r, c), _)| valid_point(r, c))
            || !self
                .declared_dynamic
                .iter()
                .all(|&((r, c), _)| valid_point(r, c))
        {
            return false;
        }
        if !valid_axis_size_diffs(&self.row_sizes, MAX_ROWS)
            || !valid_axis_size_diffs(&self.col_sizes, MAX_COLS)
            || !self
                .row_styles
                .iter()
                .all(|&(r, idx)| r < MAX_ROWS && idx.is_none_or(|i| (i as usize) < palette_len))
            || !self
                .col_styles
                .iter()
                .all(|&(c, idx)| c < MAX_COLS && idx.is_none_or(|i| (i as usize) < palette_len))
            || !self.row_style_spans.iter().all(|&(lo, hi, idx)| {
                lo <= hi && hi < MAX_ROWS && idx.is_none_or(|i| (i as usize) < palette_len)
            })
            || !self.col_style_spans.iter().all(|&(lo, hi, idx)| {
                lo <= hi && hi < MAX_COLS && idx.is_none_or(|i| (i as usize) < palette_len)
            })
        {
            return false;
        }
        if self
            .hidden_rows
            .as_deref()
            .is_some_and(|v| v.len() > MAX_SUBTOTAL_INSERTIONS || !valid_row_intervals(v))
            || [&self.auto_row_heights, &self.hidden_rows_user]
                .into_iter()
                .flatten()
                .any(|v| !v.valid(MAX_SUBTOTAL_INSERTIONS, MAX_ROWS))
            || self
                .hidden_cols
                .as_ref()
                .is_some_and(|v| !v.valid(MAX_COLS as usize, MAX_COLS))
            || !valid_level_runs(&self.row_levels, MAX_ROWS)
            || !valid_level_runs(&self.col_levels, MAX_COLS)
        {
            return false;
        }
        if self
            .merges
            .as_ref()
            .is_some_and(|m| m.len() > 65_536 || !m.iter().all(valid_rect))
            || !self.merge_deltas.iter().all(|(r, _)| valid_rect(r))
        {
            return false;
        }
        if !self
            .cf
            .iter()
            .all(|(si, cf)| *si < sheet_count && cf.blocks.iter().flat_map(|b| &b.ranges).all(valid_rect))
            || !self
                .dv
                .iter()
                .all(|(si, dvs)| *si < sheet_count && dvs.iter().flat_map(|d| &d.ranges).all(valid_rect))
            || self
                .tables
                .as_ref()
                .is_some_and(|ts| ts.len() > 1_024 || !ts.iter().all(valid_table))
            || self
                .filter
                .as_ref()
                .and_then(|o| o.as_ref())
                .is_some_and(|f| !f.valid())
            || self
                .freeze
                .and_then(|o| o)
                .is_some_and(|(r, c)| !valid_point(r, c))
            || self.page.as_deref().is_some_and(|p| !valid_page_setup(p))
            || self.arrays.as_ref().is_some_and(|a| {
                a.len() > 10_000
                    || !a
                        .iter()
                        .all(|&((r, c), rect)| valid_point(r, c) && valid_rect(&rect))
            })
            || self.scenarios.as_deref().is_some_and(|s| !s.valid())
            || self.protected_ranges.as_ref().is_some_and(|prs| {
                prs.len() > 1_024 || !prs.iter().all(valid_protected_range)
            })
            || !self.sparklines.iter().all(|(si, sps)| {
                *si < sheet_count && sps.len() <= 10_000 && sps.iter().all(valid_sparkline)
            })
            || !self
                .charts
                .iter()
                .all(|(si, _, snap, anchor)| *si < sheet_count && snap.valid() && valid_rect(anchor))
            || !self.pictures.iter().all(|(_, r, _)| valid_rect(r))
            || !self
                .picture_placements
                .iter()
                .all(|(_, p)| p.is_valid_wire())
            || !self
                .textboxes
                .iter()
                .all(|(_, f, t)| valid_anchor_point(f) && valid_anchor_point(t))
            || !self
                .textbox_links
                .iter()
                .all(|(si, _, link)| *si < sheet_count && link.len() <= MAX_THREAD_ENTRY_TEXT_BYTES)
            || !self
                .foreign_anchors
                .iter()
                .all(|(_, f, t)| valid_anchor_point(f) && t.as_ref().is_none_or(valid_anchor_point))
            || !self
                .display_shapes
                .iter()
                .all(|(_, f, t)| valid_anchor_point(f) && valid_anchor_point(t))
        {
            return false;
        }
        if let Some(names) = &self.names
            && (names.len() > 16_384
                || !names.iter().all(|(n, sc, f)| {
                    !n.is_empty()
                        && n.chars().count() <= 255
                        && crate::room_tx::is_shared_defined_name(n)
                        && sc.is_none_or(|i| i < sheet_count)
                        && f.len() <= MAX_THREAD_ENTRY_TEXT_BYTES
                }))
        {
            return false;
        }
        if !self
            .sources
            .iter()
            .all(|(n, g)| !n.is_empty() && n.len() <= MAX_SHORT_TEXT && g.valid())
        {
            return false;
        }
        if let Some(pivots) = &self.pivots
            && !pivots.valid(sheet_count)
        {
            return false;
        }
        if let Some(ops) = &self.biff8_row_ops
            && (ops.len() > MAX_BATCH_ITEMS
                || !ops.iter().all(|op| op.is_valid_for_sheets(sheet_count) && !op.is_column()))
        {
            return false;
        }
        if self.biff8_col_ops.len() > MAX_BATCH_ITEMS
            || !crate::model::valid_col_ops(&self.biff8_col_ops)
            || !self.biff8_col_ops.iter().all(|(_, op)| op.is_valid_for_sheets(sheet_count))
        {
            return false;
        }
        if let Some(digests) = &self.post_op_meta_digests
            && !digests.valid(sheet_count)
        {
            return false;
        }
        true
    }

    pub(crate) fn capture_post_op_meta_digests(&mut self, sheet: usize, after: &Workbook) {
        self.post_op_meta_digests = PostOpMetaDigests::capture(after, sheet, self)
            .filter(|d| !d.is_empty())
            .map(Box::new);
        if let Some(pivots) = &mut self.pivots {
            pivots.removed_after = Some(after.pivots_removed_parts.clone());
        }
    }

    pub(crate) fn post_op_meta_matches(&self, wb: &Workbook, sheet: usize) -> bool {
        self.post_op_meta_digests
            .as_deref()
            .is_none_or(|digests| digests.matches(wb, sheet, self))
    }

    pub(crate) fn apply(
        &self,
        wb: &mut Workbook,
        sheet: usize,
        palette: &[(CellStyle, StyleExtras)],
    ) {
        let palette_ids: Vec<u16> = palette
            .iter()
            .map(|(s, e)| {
                wb.styles
                    .intern_with_ext(s.clone(), e.theme, e.pattern.clone(), e.quote)
            })
            .collect();

        // 1. Cells & explicit styles.
        // Batch columnar page installation when restoring > 256 strictly sorted unique cells
        // on a sheet; fall back to exact cell-by-cell replay for small slices or unsorted/duplicate inputs.
        const BATCH_RESTORE_THRESHOLD: usize = 256;
        let apply_cell_seq = |wb: &mut Workbook, c: &PortableAxisCell| {
            let Some(sh) = wb.sheets.get_mut(c.sheet) else {
                return;
            };
            if c.changes_input {
                let cell = c.value.to_cell();
                if cell.is_blank() {
                    sh.remove(c.row, c.col);
                } else {
                    sh.set(c.row, c.col, cell);
                }
            }
            if c.keeps_style {
                return;
            }
            let desired_sid = c
                .style_idx
                .and_then(|idx| palette_ids.get(idx as usize).copied());
            if sh.explicit_style_of(c.row, c.col) != desired_sid {
                let key = CellRef::new(c.row, c.col);
                match desired_sid {
                    Some(sid) => {
                        sh.styles.insert(key, sid);
                    }
                    None => {
                        sh.styles.remove(&key);
                    }
                }
                sh.style_edits.insert(key);
                sh.styles_dirty = true;
                sh.bump_display_style_revision();
            }
        };

        let strictly_sorted_unique = self.restored_cells.len() > BATCH_RESTORE_THRESHOLD
            && self
                .restored_cells
                .windows(2)
                .all(|w| (w[0].sheet, w[0].row, w[0].col) < (w[1].sheet, w[1].row, w[1].col));

        if !strictly_sorted_unique {
            for c in &self.restored_cells {
                apply_cell_seq(wb, c);
            }
        } else {
            let mut idx = 0usize;
            let total = self.restored_cells.len();
            while idx < total {
                let si = self.restored_cells[idx].sheet;
                let mut end = idx + 1;
                while end < total && self.restored_cells[end].sheet == si {
                    end += 1;
                }
                let slice = &self.restored_cells[idx..end];
                idx = end;
                if slice.len() <= BATCH_RESTORE_THRESHOLD {
                    for c in slice {
                        apply_cell_seq(wb, c);
                    }
                    continue;
                }
                let Some(sh) = wb.sheets.get_mut(si) else {
                    continue;
                };
                let mut cell_builder = crate::store::LoadedPagesBuilder::new(PAGE_ROWS as usize);
                let mut style_builder = crate::store::LoadedStylesBuilder::new(PAGE_ROWS as usize);
                let mut any_cell_input = false;
                let mut has_cells_in_builder = false;
                let mut any_style_change = false;
                let mut has_styles_in_builder = false;
                let has_declared = !sh.declared_dynamic_formulas.is_empty();
                let has_spilled = !sh.spilled.is_empty();
                let has_rich = !sh.rich.is_empty();
                let has_cleared = !sh.cleared.is_empty();
                let styles_empty = sh.styles.is_empty();

                for c in slice {
                    let in_bounds =
                        c.row < crate::sync::MAX_ROWS && c.col < crate::sync::MAX_COLS;
                    let key = CellRef::new(c.row, c.col);
                    if c.changes_input {
                        let cell = c.value.to_cell();
                        let is_special = !in_bounds
                            || cell.is_blank()
                            || cell.biff_text().is_some()
                            || (has_declared && sh.declared_dynamic_formulas.contains(&key))
                            || (has_spilled && sh.spilled.contains(&key))
                            || (has_rich && sh.rich.contains_key(&(c.row, c.col)));
                        if is_special {
                            if cell.is_blank() {
                                sh.remove(c.row, c.col);
                            } else {
                                sh.set(c.row, c.col, cell);
                            }
                        } else {
                            any_cell_input = true;
                            cell_builder.set(c.row, c.col, cell);
                            has_cells_in_builder = true;
                        }
                    }
                    if c.keeps_style {
                        continue;
                    }
                    let desired_sid = c
                        .style_idx
                        .and_then(|pidx| palette_ids.get(pidx as usize).copied());
                    let cur_sid = if styles_empty {
                        None
                    } else {
                        sh.explicit_style_of(c.row, c.col)
                    };
                    if cur_sid != desired_sid {
                        any_style_change = true;
                        match desired_sid {
                            Some(sid) => {
                                style_builder.set(key, sid);
                                has_styles_in_builder = true;
                            }
                            None => {
                                sh.styles.remove(&key);
                                sh.style_edits.insert(key);
                            }
                        }
                    }
                }

                if any_cell_input && !sh.loading {
                    sh.edited = true;
                }
                if has_cells_in_builder {
                    let loaded_pages = cell_builder.finish();
                    if has_cleared {
                        for lp in &loaded_pages {
                            for (col, slab) in lp.page.cols.iter_entries() {
                                sh.cleared
                                    .clear_page_mask(lp.page_idx, col, slab.row_mask());
                            }
                        }
                    }
                    let any_formula = sh.cells_mut().install_loaded_pages(loaded_pages);
                    if any_formula {
                        sh.bump_formula_revision();
                    }
                }
                if has_styles_in_builder {
                    let style_pages = style_builder.finish();
                    for lp in &style_pages {
                        for (col, sc) in lp.page.cols.iter_entries() {
                            sh.style_edits
                                .or_page_mask(lp.page_idx, col, sc.row_mask());
                        }
                    }
                    sh.styles.install_loaded_pages(style_pages);
                }
                if any_style_change {
                    sh.styles_dirty = true;
                    sh.bump_display_style_revision();
                }
            }
        }

        // 2. Target-sheet notes, threads, rich, ignored errors, declared dynamic, layout, metadata.
        if let Some(sh) = wb.sheets.get_mut(sheet) {
            if !self.notes.is_empty() {
                for &((r, c), ref n) in &self.notes {
                    let k = CellRef::new(r, c);
                    match n {
                        Some(v) => {
                            sh.notes.insert(k, v.clone());
                        }
                        None => {
                            sh.notes.remove(&k);
                        }
                    }
                }
                sh.notes_dirty = true;
            }
            if !self.threads.is_empty() {
                for &((r, c), ref t) in &self.threads {
                    let k = CellRef::new(r, c);
                    match t {
                        Some(v) => {
                            sh.threads.insert(k, v.clone());
                        }
                        None => {
                            sh.threads.remove(&k);
                        }
                    }
                }
                sh.threads_dirty = true;
            }
            if !self.rich.is_empty() {
                for &((r, c), ref runs) in &self.rich {
                    match runs {
                        Some(v) => {
                            sh.rich.insert((r, c), v.clone());
                        }
                        None => {
                            sh.rich.remove(&(r, c));
                        }
                    }
                }
                sh.rich_dirty = true;
            }
            if !self.ignored_errors.is_empty() {
                for &((r, c), on) in &self.ignored_errors {
                    if on {
                        sh.ignored_errors.insert((r, c));
                    } else {
                        sh.ignored_errors.remove(&(r, c));
                    }
                }
                sh.ignored_errors_dirty = true;
            }
            if !self.declared_dynamic.is_empty() {
                for &((r, c), on) in &self.declared_dynamic {
                    let k = CellRef::new(r, c);
                    if on {
                        sh.declared_dynamic_formulas.insert(k);
                    } else {
                        sh.declared_dynamic_formulas.remove(&k);
                    }
                }
            }
            if apply_axis_span_diffs(&mut sh.rows, &self.row_sizes) {
                sh.layout_dirty = true;
            }
            if apply_axis_span_diffs(&mut sh.cols, &self.col_sizes) {
                sh.layout_dirty = true;
            }
            if !self.row_styles.is_empty() || !self.row_style_spans.is_empty() {
                for &(r, idx) in &self.row_styles {
                    match idx.and_then(|i| palette_ids.get(i as usize).copied()) {
                        Some(sid) => {
                            sh.row_styles.insert(r, sid);
                        }
                        None => {
                            sh.row_styles.remove(&r);
                        }
                    }
                }
                for &(lo, hi, idx) in &self.row_style_spans {
                    match idx.and_then(|i| palette_ids.get(i as usize).copied()) {
                        Some(sid) => {
                            sh.row_styles.set_range(lo, hi, sid);
                        }
                        None => {
                            sh.row_styles.clear_range(lo, hi);
                        }
                    }
                }
                sh.row_styles_dirty = true;
                sh.styles_dirty = true;
            }
            if !self.col_styles.is_empty() || !self.col_style_spans.is_empty() {
                for &(c, idx) in &self.col_styles {
                    match idx.and_then(|i| palette_ids.get(i as usize).copied()) {
                        Some(sid) => {
                            sh.col_styles.insert(c, sid);
                        }
                        None => {
                            sh.col_styles.remove(&c);
                        }
                    }
                }
                for &(lo, hi, idx) in &self.col_style_spans {
                    match idx.and_then(|i| palette_ids.get(i as usize).copied()) {
                        Some(sid) => {
                            sh.col_styles.set_range(lo, hi, sid);
                        }
                        None => {
                            sh.col_styles.clear_range(lo, hi);
                        }
                    }
                }
                sh.col_styles_dirty = true;
                sh.styles_dirty = true;
            }
            if let Some(hr) = &self.hidden_rows {
                sh.hidden_rows = HiddenIndices::from_intervals(hr.iter().copied());
                sh.filter_dirty = true;
                sh.layout_dirty = true;
            }
            if let Some(arh) = &self.auto_row_heights {
                arh.apply(&mut sh.auto_row_heights);
                sh.layout_dirty = true;
            }
            if let Some(hru) = &self.hidden_rows_user {
                hru.apply(&mut sh.hidden_rows_user);
                sh.layout_dirty = true;
            }
            if let Some(hc) = &self.hidden_cols {
                hc.apply(&mut sh.hidden_cols);
                sh.layout_dirty = true;
            }
            if apply_level_runs(&mut sh.row_levels, &self.row_levels) {
                sh.layout_dirty = true;
            }
            if apply_level_runs(&mut sh.col_levels, &self.col_levels) {
                sh.layout_dirty = true;
            }
            if let Some(below) = self.outline_summary_below {
                sh.outline_summary_below = below;
                sh.outline_pr_dirty = true;
            }
            if let Some(merges) = &self.merges {
                sh.merges = merges.clone().into();
                sh.merges_dirty = true;
            }
            if let Some(tables) = &self.tables {
                sh.tables.clone_from(tables);
                sh.tables_dirty = true;
            }
            if let Some(filter) = &self.filter {
                sh.filter = filter.as_ref().map(OverlayFilter::to_filter);
                sh.filter_dirty = true;
            }
            if let Some(freeze) = self.freeze {
                sh.freeze = freeze;
                sh.freeze_dirty = true;
            }
            if let Some(page) = &self.page {
                sh.page = (**page).clone();
                sh.page_dirty = true;
            }
            if let Some(arrays) = &self.arrays {
                sh.arrays = arrays
                    .iter()
                    .map(|&((r, c), rect)| (CellRef::new(r, c), rect))
                    .collect();
            }
            if let Some(sc) = &self.scenarios {
                sh.scenarios = sc.scenarios.iter().map(|s| s.to_scenario()).collect();
                sh.scenario_settings.current = sc.current;
                sh.scenario_settings.show = sc.show;
                sh.scenario_settings.sqref.clone_from(&sc.sqref);
                sh.scenarios_dirty = true;
            }
            if let Some(prs) = &self.protected_ranges {
                sh.protected_ranges.clone_from(prs);
                sh.protected_ranges_dirty = true;
            }
            for &(pi, rect, off) in &self.pictures {
                if let Some(pic) = sh.pictures.get_mut(pi) {
                    pic.rect = rect;
                    pic.off = off;
                    sh.pictures_dirty = true;
                }
            }
            for &(pi, placement) in &self.picture_placements {
                if let Some(pic) = sh.pictures.get_mut(pi) {
                    pic.placement = placement;
                    sh.pictures_dirty = true;
                }
            }
            for &(ti, from, to) in &self.textboxes {
                if let Some(tb) = sh.textboxes.get_mut(ti) {
                    tb.from = from;
                    tb.to = to;
                    sh.textboxes_dirty = true;
                }
            }
            for &(fi, from, to) in &self.foreign_anchors {
                if let Some(fa) = sh.foreign_anchors.get_mut(fi) {
                    fa.from = from;
                    fa.to = to;
                    sh.foreign_anchors_dirty = true;
                }
            }
            for &(di, from, to) in &self.display_shapes {
                if let Some(ds) = sh.display_shapes.get_mut(di) {
                    ds.from = from;
                    ds.to = to;
                }
            }
            sh.edited = true;
            sh.bump_display_style_revision();
        }

        // 3. Cross-sheet hyperlinks, CF, DV, sparklines, chart refs/anchors.
        for &(si, pos, ref link) in &self.hyperlinks {
            if let Some(sh) = wb.sheets.get_mut(si) {
                match link {
                    Some(v) => {
                        sh.hyperlinks.insert(pos, v.clone());
                    }
                    None => {
                        sh.hyperlinks.remove(&pos);
                    }
                }
                sh.hyperlinks_dirty = true;
            }
        }
        for (si, cf) in &self.cf {
            if let Some(sh) = wb.sheets.get_mut(*si) {
                sh.cf.clone_from(cf);
                sh.cf_dirty = true;
            }
        }
        for (si, dvs) in &self.dv {
            if let Some(sh) = wb.sheets.get_mut(*si) {
                sh.dv.clone_from(dvs);
                sh.dv_dirty = true;
            }
        }
        for (si, sps) in &self.sparklines {
            if let Some(sh) = wb.sheets.get_mut(*si) {
                sh.sparklines.clone_from(sps);
                sh.sparklines_dirty = true;
                sh.bump_display_style_revision();
            }
        }
        for (si, ci, snap, anchor) in &self.charts {
            if let Some(sh) = wb.sheets.get_mut(*si)
                && let Some(ch) = sh.charts.get_mut(*ci)
                && (ch.part.is_empty() || snap.part.is_empty() || ch.part == snap.part)
            {
                let mut changed = snap.apply_to_chart(ch);
                if ch.anchor != *anchor {
                    ch.anchor = *anchor;
                    changed = true;
                }
                sh.charts_dirty |= changed;
            }
        }
        for (si, ti, link) in &self.textbox_links {
            if let Some(sh) = wb.sheets.get_mut(*si)
                && let Some(tb) = sh.textboxes.get_mut(*ti)
                && tb.textlink != *link
            {
                tb.textlink.clone_from(link);
                sh.textboxes_dirty = true;
            }
        }

        // 4. Workbook-level defined names, sources, pivots, biff8_row_ops.
        if let Some(names) = &self.names {
            for name in names {
                match name_slot(&wb.names, &name.0, name.1) {
                    Some(i) => wb.names[i].2.clone_from(&name.2),
                    None => wb.names.push(name.clone()),
                }
            }
            wb.names_dirty = true;
        }
        for (name, geo) in &self.sources {
            if let Some(src) = wb.sources.iter_mut().find(|s| s.name == *name) {
                geo.write(src);
            }
        }
        if let Some(pivots) = &self.pivots {
            pivots.restore(wb);
        }
        if let Some(ops) = &self.biff8_row_ops
            && wb.biff8_source.is_some()
        {
            wb.biff8_row_ops = crate::model::join_axis_ops(ops, &self.biff8_col_ops);
        }
        wb.dirty = true;
    }

    fn undo_cell_op_count(&self) -> usize {
        self.restored_cells.iter().filter(|c| c.changes_input).count()
    }

    pub(crate) fn undo_cell_ops(&self, site: u32, first_ts: u64) -> Vec<Op> {
        let mut ops = Vec::with_capacity(self.undo_cell_op_count());
        let mut ts = first_ts;
        for c in &self.restored_cells {
            if !c.changes_input {
                continue;
            }
            ops.push(Op {
                site,
                sheet: c.sheet,
                row: c.row,
                col: c.col,
                ts,
                value: c.value.value.clone(),
                formula: c.value.formula.as_deref().map(Arc::from),
            });
            ts = ts.saturating_add(1);
        }
        ops
    }

    fn undo_style_changes(
        &self,
        palette: &[(CellStyle, StyleExtras)],
    ) -> Vec<(usize, u32, u32, Option<CellStyle>)> {
        self.restored_cells
            .iter()
            .filter(|c| !c.keeps_style)
            .map(|c| {
                let st = c
                    .style_idx
                    .and_then(|idx| palette.get(idx as usize).map(|(s, _)| s.clone()));
                (c.sheet, c.row, c.col, st)
            })
            .collect()
    }

    fn undo_axis_style_changes(
        &self,
        palette: &[(CellStyle, StyleExtras)],
    ) -> Option<AxisStylePatch> {
        if self.row_styles.is_empty()
            && self.col_styles.is_empty()
            && self.row_style_spans.is_empty()
            && self.col_style_spans.is_empty()
        {
            return None;
        }
        let mut rows: Vec<(u32, Option<CellStyle>)> = self
            .row_styles
            .iter()
            .map(|&(r, idx)| {
                (
                    r,
                    idx.and_then(|i| palette.get(i as usize).map(|(s, _)| s.clone())),
                )
            })
            .collect();
        for &(lo, hi, idx) in &self.row_style_spans {
            let st = idx.and_then(|i| palette.get(i as usize).map(|(s, _)| s.clone()));
            for r in lo..=hi {
                rows.push((r, st.clone()));
            }
        }
        let mut cols: Vec<(u32, Option<CellStyle>)> = self
            .col_styles
            .iter()
            .map(|&(c, idx)| {
                (
                    c,
                    idx.and_then(|i| palette.get(i as usize).map(|(s, _)| s.clone())),
                )
            })
            .collect();
        for &(lo, hi, idx) in &self.col_style_spans {
            let st = idx.and_then(|i| palette.get(i as usize).map(|(s, _)| s.clone()));
            for c in lo..=hi {
                cols.push((c, st.clone()));
            }
        }
        Some(AxisStylePatch { rows, cols })
    }

    pub(crate) fn undo_axis_style_span_changes(
        &self,
        palette: &[(CellStyle, StyleExtras)],
    ) -> Option<crate::sync::AxisStyleSpanPatch> {
        if self.row_styles.is_empty()
            && self.col_styles.is_empty()
            && self.row_style_spans.is_empty()
            && self.col_style_spans.is_empty()
        {
            return None;
        }
        let mut out_palette: Vec<CellStyle> = Vec::new();
        let mut idx_map: Vec<Option<u16>> = vec![None; palette.len()];
        let mut map_idx = |raw: Option<u16>| -> Option<u16> {
            let i = raw? as usize;
            let (st, _) = palette.get(i)?;
            if let Some(mapped) = idx_map[i] {
                return Some(mapped);
            }
            let next = u16::try_from(out_palette.len()).ok()?;
            out_palette.push(st.clone());
            idx_map[i] = Some(next);
            Some(next)
        };
        let mut rows = Vec::with_capacity(self.row_styles.len() + self.row_style_spans.len());
        for &(r, idx) in &self.row_styles {
            rows.push((r, r, map_idx(idx)));
        }
        for &(lo, hi, idx) in &self.row_style_spans {
            rows.push((lo, hi, map_idx(idx)));
        }
        let mut cols = Vec::with_capacity(self.col_styles.len() + self.col_style_spans.len());
        for &(c, idx) in &self.col_styles {
            cols.push((c, c, map_idx(idx)));
        }
        for &(lo, hi, idx) in &self.col_style_spans {
            cols.push((lo, hi, map_idx(idx)));
        }
        Some(crate::sync::AxisStyleSpanPatch {
            palette: out_palette,
            rows,
            cols,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct InsertedAxisStyle {
    axis_style: Option<u16>,
}

/// Reversible Gen 6 collaborative transaction patch for whole-row / whole-column
/// insert and delete (`Structural::{InsertRows, DeleteRows, InsertCols, DeleteCols}`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AxisStructuralPatch {
    /// Presence opts into explicit replay of inserted borders. The optional palette index
    /// describes a span-compressed row/column default; individual overrides are in forward_cells.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    inserted_borders: Option<InsertedAxisStyle>,
    pub sheet: usize,
    pub sheet_names: Vec<(usize, String)>,
    pub op: Structural,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub style_palette: Vec<(CellStyle, StyleExtras)>,
    /// Cells populated inside the newly inserted slice `[at, at + n)` on forward insert
    /// (e.g., Excel Table calculated-column auto-fill formulas/styles), used for both
    /// forward LWW cell-op emission and Undo CAS verification that no peer edited the slice.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub forward_cells: Vec<PortableAxisCell>,
    #[serde(default)]
    pub undo: PortableStructuralUndoDelta,
}

#[inline]
fn page_row_range_mask(lo: u32, hi: u32) -> [u64; 4] {
    debug_assert!(lo <= hi && hi < PAGE_ROWS);
    let mut m = [0u64; 4];
    let sw = (lo / 64) as usize;
    let ew = (hi / 64) as usize;
    let lo_mask = !0u64 << (lo % 64);
    let hb = hi % 64;
    let hi_mask = if hb == 63 { !0u64 } else { (1u64 << (hb + 1)) - 1 };
    if sw == ew {
        m[sw] = lo_mask & hi_mask;
    } else {
        m[sw] = lo_mask;
        for word in &mut m[(sw + 1)..ew] {
            *word = !0u64;
        }
        m[ew] = hi_mask;
    }
    m
}

/// Zero-allocation O(deleted_pages) exact union count of occupied cells and explicit styles
/// in `drect`, aborting as soon as `cap` is exceeded (eliminates wasted double-remaps on
/// oversized `DeleteRows`/`DeleteCols` operations).
fn deleted_slice_union_exceeds_cap(sh: &Sheet, drect: Rect, cap: usize) -> bool {
    let (r1, c1, r2, c2) = drect;
    if r1 > r2 || c1 > c2 {
        return false;
    }
    let p1 = r1 / PAGE_ROWS;
    let p2 = r2 / PAGE_ROWS;
    let mut c_pages = sh.cells().iter_pages_in(p1, p2).peekable();
    let mut s_pages = sh.styles.iter_pages_in(p1, p2).peekable();
    let mut total = 0usize;
    loop {
        let (pi, cpage, spage) = match (c_pages.peek().copied(), s_pages.peek().copied()) {
            (Some((cp, cpg)), Some((sp, spg))) => match cp.cmp(&sp) {
                std::cmp::Ordering::Less => {
                    c_pages.next();
                    (cp, Some(cpg), None)
                }
                std::cmp::Ordering::Greater => {
                    s_pages.next();
                    (sp, None, Some(spg))
                }
                std::cmp::Ordering::Equal => {
                    c_pages.next();
                    s_pages.next();
                    (cp, Some(cpg), Some(spg))
                }
            },
            (Some((cp, cpg)), None) => {
                c_pages.next();
                (cp, Some(cpg), None)
            }
            (None, Some((sp, spg))) => {
                s_pages.next();
                (sp, None, Some(spg))
            }
            (None, None) => break,
        };
        let base = pi * PAGE_ROWS;
        let lo = r1.saturating_sub(base);
        let hi = (r2 - base).min(PAGE_ROWS - 1);
        let m = page_row_range_mask(lo, hi);
        let mut c_cols = cpage
            .map(|p| p.cols.iter_entries_in(c1, c2))
            .into_iter()
            .flatten()
            .peekable();
        let mut s_cols = spage
            .map(|p| p.cols.iter_entries_in(c1, c2))
            .into_iter()
            .flatten()
            .peekable();
        loop {
            let (cm, sm) = match (c_cols.peek().copied(), s_cols.peek().copied()) {
                (Some((cc, cs)), Some((sc, ss))) => match cc.cmp(&sc) {
                    std::cmp::Ordering::Less => {
                        c_cols.next();
                        (cs.row_mask(), [0; 4])
                    }
                    std::cmp::Ordering::Greater => {
                        s_cols.next();
                        ([0; 4], ss.row_mask())
                    }
                    std::cmp::Ordering::Equal => {
                        c_cols.next();
                        s_cols.next();
                        (cs.row_mask(), ss.row_mask())
                    }
                },
                (Some((_, cs)), None) => {
                    c_cols.next();
                    (cs.row_mask(), [0; 4])
                }
                (None, Some((_, ss))) => {
                    s_cols.next();
                    ([0; 4], ss.row_mask())
                }
                (None, None) => break,
            };
            let cnt = (((cm[0] | sm[0]) & m[0]).count_ones()
                + ((cm[1] | sm[1]) & m[1]).count_ones()
                + ((cm[2] | sm[2]) & m[2]).count_ones()
                + ((cm[3] | sm[3]) & m[3]).count_ones()) as usize;
            total = total.saturating_add(cnt);
            if total > cap {
                return true;
            }
        }
    }
    false
}

/// True only when `apply_structural_wb` (forward or inverse) may invoke cell-reading
/// filter re-evaluation (`filtered_rows` via `refresh_table_filter_rows` or
/// `reapply_sheet_filters`), requiring the 2-pass reference fallback for exact `hidden_rows`.
fn needs_cell_eval_for_filters(sh: &Sheet, op: &Structural) -> bool {
    if !sh.filters().any(|f| f.has_any_active()) {
        return false;
    }
    if !sh.tables.is_empty() || sh.tables_dirty {
        return true;
    }
    matches!(
        *op,
        Structural::DeleteCols { at, n }
            if sh.ordinary_filter().is_some_and(|f| {
                (at..at.saturating_add(n).min(MAX_COLS)).any(|col| f.has_col(col))
            })
    )
}

impl PortableStructuralUndoDelta {
    // Axis v2. Only inherent inverse losses are transmitted. In particular we
    // never serialize an entire shifted grid, styles, or formula cache values.
    pub(crate) fn capture_axis_inverse(
        wb: &Workbook,
        si: usize,
        mv: crate::refs::AxisMove,
    ) -> Result<Option<Arc<Self>>, String> {
        const CAP: &str = "关联引用或对象的还原记录超过协作上限，未移动行列";
        let target = &wb.sheets[si];
        let mut out = Self::default();
        let mut bytes = 0usize;
        let tx = CoordTransform::from_raw_axis_move(si, mv);
        for (index, sh) in wb.sheets.iter().enumerate() {
            if !sh.has_formulas() {
                continue;
            }
            let mut one = |(k, view): (CellRef, CellView<'_>)| -> Result<(), String> {
                let Some(fr) = view.formula_ref() else {
                    return Ok(());
                };
                let text = fr.as_cow();
                let after = mv.rewrite(&text, &target.name, &sh.name);
                // Even when forward left an enclosing range unchanged, the
                // shorter inverse may split that range. Check both directions.
                let reconstructed = mv.inverse().rewrite(&after, &target.name, &sh.name);
                if reconstructed == text.as_ref() {
                    return Ok(());
                }
                bytes = bytes.saturating_add(text.len()).saturating_add(after.len());
                if bytes > MAX_ROOM_TX_WIRE_JSON_BYTES
                    || out.formula_guards.len() >= MAX_STRUCTURAL_UNDO_CELLS
                {
                    return Err(CAP.into());
                }
                let (after_row, after_col) = if index == si {
                    tx.map_cell(k.row, k.col).ok_or_else(|| CAP.to_owned())?
                } else {
                    (k.row, k.col)
                };
                out.formula_guards.push(FormulaGuard {
                    sheet: index,
                    before_row: k.row,
                    before_col: k.col,
                    after_row,
                    after_col,
                    before: ShiftValue { value: ValueWire::Empty, formula: Some(text.into_owned()) },
                    after: ShiftValue { value: ValueWire::Empty, formula: Some(after) },
                });
                Ok(())
            };
            if index == si {
                sh.formula_cells().try_for_each(&mut one)?;
            } else {
                sh.foreign_formula_cells(&target.name).try_for_each(&mut one)?;
            }
        }
        out.formula_guards.sort_unstable_by_key(|g| (g.sheet, g.before_row, g.before_col));
        // The original book is only read by capture_metadata. Never fork its cell store.
        let mut after = build_metadata_shell_workbook(wb, si);
        let project = |shell: &mut Workbook, shift: crate::refs::AxisMove| {
            let tx = CoordTransform::from_raw_axis_move(si, shift);
            shell.sheets[si].move_axis_inner(shift, false);
            crate::participant::CoordParticipant::apply_all_workbook_refs(shell, &tx);
        };
        project(&mut after, mv);
        let mut back = after.clone();
        project(&mut back, mv.inverse());
        // Other objects keep their geometric inverse. A chart or a picture beside the data
        // spans many rows, so refusing whatever splits one would refuse ordinary moves.
        Self::capture_merge_diff(target, &back.sheets[si], &mut out);
        Self::capture_pivot_diff(wb, &back, &mut out);
        // A criterion whose column leaves its filter is gone, and so are the rows it hid.
        if target.filter != back.sheets[si].filter {
            out.filter = Some(target.filter.as_ref().map(OverlayFilter::capture));
        }
        if target.tables != back.sheets[si].tables {
            out.tables = Some(target.tables.clone());
        }
        drop(back);
        if out.merge_deltas.is_empty() {
            out.merges = None;
        }
        if out.filter.is_some() || out.tables.is_some() {
            let mut moved = wb.clone();
            crate::structural::move_axis_wb(&mut moved, si, mv);
            let mut returned = moved.sheets[si].clone();
            returned.move_axis_inner(mv.inverse(), false);
            if returned.hidden_rows != target.hidden_rows {
                out.hidden_rows = Some(target.hidden_rows.intervals().to_vec());
            }
            after.sheets[si].hidden_rows = moved.sheets[si].hidden_rows.clone();
        }
        if out == Self::default() {
            return Ok(None);
        }
        out.capture_post_op_meta_digests(si, &after);
        if out.tables.is_some() {
            out.post_op_meta_digests.get_or_insert_default().tables = Some(digest_json(&after.sheets[si].tables));
        }
        if !out.wire_valid(wb.sheets.len(), 0) || !json_fits_limit(&out, MAX_ROOM_TX_WIRE_JSON_BYTES) {
            return Err(CAP.into());
        }
        Ok(Some(Arc::new(out)))
    }

    /// Sheet or workbook state a row or column move writes back when it is undone.
    pub(crate) fn restores_axis_meta(&self) -> bool {
        self.merges.is_some() || self.pivots.is_some() || self.filter.is_some() || self.tables.is_some()
    }

    /// A permutation cannot introduce restored grid cells, styles, or out-of-band metadata.
    pub(crate) fn only_axis_repairs(&self) -> bool {
        self.merges.is_some() == !self.merge_deltas.is_empty()
            && self.pivots.as_ref().is_none_or(|p| p.removed_after.is_some())
            && self.post_op_meta_digests.is_some() == self.restores_axis_meta()
            && self.post_op_meta_digests.as_ref().is_some_and(|d| d.tables.is_some()) == self.tables.is_some()
            && (self.hidden_rows.is_none() || self.filter.is_some() || self.tables.is_some())
            && self.restored_cells.is_empty()
            && self.notes.is_empty()
            && self.threads.is_empty()
            && self.rich.is_empty()
            && self.hyperlinks.is_empty()
            && self.ignored_errors.is_empty()
            && self.declared_dynamic.is_empty()
            && self.row_sizes.is_empty()
            && self.col_sizes.is_empty()
            && self.row_styles.is_empty()
            && self.col_styles.is_empty()
            && self.row_style_spans.is_empty()
            && self.col_style_spans.is_empty()
            && self.auto_row_heights.is_none()
            && self.hidden_rows_user.is_none()
            && self.hidden_cols.is_none()
            && self.row_levels.is_empty()
            && self.col_levels.is_empty()
            && self.outline_summary_below.is_none()
            && self.cf.is_empty()
            && self.dv.is_empty()
            && self.freeze.is_none()
            && self.page.is_none()
            && self.arrays.is_none()
            && self.scenarios.is_none()
            && self.protected_ranges.is_none()
            && self.sparklines.is_empty()
            && self.charts.is_empty()
            && self.pictures.is_empty()
            && self.picture_placements.is_empty()
            && self.textboxes.is_empty()
            && self.textbox_links.is_empty()
            && self.foreign_anchors.is_empty()
            && self.display_shapes.is_empty()
            && self.names.is_none()
            && self.sources.is_empty()
            && self.biff8_row_ops.is_none()
            && self.biff8_col_ops.is_empty()
    }

    /// Only after validating that both payloads have the axis shape below.
    pub(crate) fn same_axis_repair(&self, live: &Self) -> bool {
        if self.formula_guards != live.formula_guards
            || self.merge_deltas != live.merge_deltas
            || self.merges != live.merges
            || self.filter != live.filter
            || self.tables != live.tables
            || self.hidden_rows != live.hidden_rows
            || self.post_op_meta_digests != live.post_op_meta_digests
        {
            return false;
        }
        let definition = |model: &PortablePivotModel| {
            let mut def = model.clone();
            def.clear_save_bookkeeping();
            def
        };
        match (&self.pivots, &live.pivots) {
            (Some(a), Some(b)) => {
                a.models.len() == b.models.len()
                    && a.models.iter().zip(&b.models).all(|(a, b)| a == b || definition(a) == definition(b))
            }
            (None, None) => true,
            _ => false,
        }
    }

    pub(crate) fn axis_restore(&self, wb: &mut Workbook, sheet: usize) {
        // Narrow dispatch only. Never apply other structural slots of a
        // portable deletion delta to a permutation.
        if let Some(intervals) = self.merges.as_ref() {
            let sh = &mut wb.sheets[sheet];
            sh.merges = intervals.clone().into();
            sh.merges_dirty = true;
        }
        if let Some(pivots) = &self.pivots {
            pivots.restore(wb);
        }
        let sh = &mut wb.sheets[sheet];
        if let Some(tables) = &self.tables {
            sh.tables.clone_from(tables);
            sh.tables_dirty = true;
        }
        if let Some(filter) = &self.filter {
            sh.filter = filter.as_ref().map(OverlayFilter::to_filter);
            sh.filter_dirty = true;
        }
        if let Some(hidden) = &self.hidden_rows {
            sh.hidden_rows = HiddenIndices::from_intervals(hidden.iter().copied());
            sh.filter_dirty = true;
            sh.layout_dirty = true;
        }
        for g in &self.formula_guards {
            let text = g.before.formula.as_deref().expect("validated axis guard");
            wb.sheets[g.sheet].set_formula_in_place(g.before_row, g.before_col, text.into());
        }
    }
}

/// Build a tiny cell-less, style-less metadata shell carrying all 15 non-cell
/// `CoordParticipant` subsystems (plus `biff8_source`/`biff8_row_ops` and `pivot_shifts`)
/// so forward + inverse structural dry-runs complete in sub-millisecond time with exact parity.
fn build_metadata_shell_workbook(wb: &Workbook, sheet: usize) -> Workbook {
    let mut shell = Workbook {
        names: wb.names.clone(),
        sources: wb.sources.clone(),
        pivots: wb.pivots.clone(),
        external_pivots: wb.external_pivots.clone(),
        pivots_removed_parts: wb.pivots_removed_parts.clone(),
        pivot_shifts: wb.pivot_shifts.clone(),
        pivot_calc_fields: wb.pivot_calc_fields.clone(),
        biff8_source: wb.biff8_source,
        biff8_row_ops: wb.biff8_row_ops.clone(),
        date_system: wb.date_system,
        sheets: Vec::with_capacity(wb.sheets.len()),
        ..Default::default()
    };
    for (si, src) in wb.sheets.iter().enumerate() {
        let mut dst = Sheet::new(src.name.clone());
        dst.identity = src.identity;
        dst.hyperlinks = src.hyperlinks.clone();
        dst.cf = src.cf.clone();
        dst.dv = src.dv.clone();
        dst.sparklines = src.sparklines.clone();
        dst.charts = src.charts.clone();
        dst.tables = src.tables.clone();
        // A shape on any sheet may link to a cell that this operation moves or deletes.
        dst.textboxes = src.textboxes.clone();
        if si == sheet {
            dst.notes = src.notes.clone();
            dst.threads = src.threads.clone();
            dst.rich = src.rich.clone();
            dst.ignored_errors = src.ignored_errors.clone();
            dst.declared_dynamic_formulas = src.declared_dynamic_formulas.clone();
            dst.spilled = src.spilled.clone();
            dst.spill_shapes = src.spill_shapes.clone();
            dst.rows = src.rows.clone();
            dst.auto_row_heights = src.auto_row_heights.clone();
            dst.cols = src.cols.clone();
            dst.row_styles = src.row_styles.clone();
            dst.col_styles = src.col_styles.clone();
            dst.hidden_rows = src.hidden_rows.clone();
            dst.hidden_rows_user = src.hidden_rows_user.clone();
            dst.hidden_cols = src.hidden_cols.clone();
            dst.row_levels = src.row_levels.clone();
            dst.col_levels = src.col_levels.clone();
            dst.outline_summary_below = src.outline_summary_below;
            dst.merges = src.merges.clone();
            dst.filter = src.filter.clone();
            dst.tables_dirty = src.tables_dirty;
            dst.filter_dirty = src.filter_dirty;
            dst.freeze = src.freeze;
            dst.page = src.page.clone();
            dst.arrays = src.arrays.clone();
            dst.scenarios = src.scenarios.clone();
            dst.scenario_settings = src.scenario_settings.clone();
            dst.protected_ranges = src.protected_ranges.clone();
            dst.pictures = src.pictures.clone();
            dst.foreign_anchors = src.foreign_anchors.clone();
            dst.display_shapes = src.display_shapes.clone();
        }
        shell.sheets.push(dst);
    }
    shell
}

#[inline]
fn shift_value_from_view(view: Option<CellView<'_>>, is_spilled: bool) -> ShiftValue {
    if is_spilled {
        return ShiftValue {
            value: ValueWire::Empty,
            formula: None,
        };
    }
    match view {
        None => ShiftValue {
            value: ValueWire::Empty,
            formula: None,
        },
        Some(CellView::Number(n)) => ShiftValue {
            value: ValueWire::Number(n),
            formula: None,
        },
        Some(CellView::Value(v)) => ShiftValue {
            value: v.into(),
            formula: None,
        },
        Some(CellView::Cell(c)) => {
            let formula = c.formula.as_deref().map(str::to_owned);
            let value = if formula.is_some() {
                ValueWire::Empty
            } else {
                (&c.value).into()
            };
            ShiftValue { value, formula }
        }
        Some(CellView::Shared { formula, .. }) => ShiftValue {
            value: ValueWire::Empty,
            formula: Some(formula.formula_cow().into_owned()),
        },
    }
}

#[inline]
fn is_ref_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'.' || b >= 0x80
}

/// Conservative zero-alloc O(|formula|) pre-filter: returns `false` ONLY when it is
/// mathematically guaranteed that `rewrite_inv(rewrite_fwd(formula)) == formula` under
/// `op` and `biff8`. Any non-canonical spelling (lowercase ref, leading-zero digits,
/// reversed range across `:`), grid overflow/clamp boundary, BIFF8 65536 pin boundary,
/// deleted-band coordinate, or unclosed quote/bracket returns `true` to run exact `fwd`+`inv`.
fn formula_may_fail_roundtrip(formula: &str, op: &Structural, biff8: bool) -> bool {
    let b = formula.as_bytes();
    let len = b.len();
    match *op {
        Structural::InsertRows { .. } | Structural::DeleteRows { .. } => {
            let (lo_1based, hi_1based, biff8_pin) = match *op {
                Structural::InsertRows { n, .. } => (
                    u64::from(MAX_ROWS - n) + 1,
                    u64::MAX,
                    biff8.then_some((65_536u64, 65_536u64)),
                ),
                Structural::DeleteRows { at, n } => (
                    u64::from(at) + 1,
                    u64::from(at) + u64::from(n),
                    biff8.then_some((65_536u64, 65_536u64 + u64::from(n))),
                ),
                _ => unreachable!(),
            };
            let mut i = 0usize;
            let mut saw_colon = false;
            let mut prev_num: Option<u64> = None;
            while i < len {
                let ch = b[i];
                if ch == b'"' {
                    i += 1;
                    let mut closed = false;
                    while i < len {
                        if b[i] == b'"' {
                            if b.get(i + 1) == Some(&b'"') {
                                i += 2;
                                continue;
                            }
                            i += 1;
                            closed = true;
                            break;
                        }
                        i += 1;
                    }
                    if !closed {
                        return true;
                    }
                    continue;
                }
                if ch == b'\'' {
                    i += 1;
                    let mut closed = false;
                    while i < len {
                        if b[i] == b'\'' {
                            if b.get(i + 1) == Some(&b'\'') {
                                i += 2;
                                continue;
                            }
                            i += 1;
                            closed = true;
                            break;
                        }
                        i += 1;
                    }
                    if !closed {
                        return true;
                    }
                    if b.get(i) == Some(&b'!') {
                        i += 1;
                    }
                    continue;
                }
                if ch == b'[' {
                    let (next, closed) = crate::refs::skip_bracket_group_checked(b, formula, i);
                    if !closed {
                        return true;
                    }
                    i = next;
                    continue;
                }
                if !saw_colon
                    && (ch.is_ascii_alphabetic() || ch >= 0x80)
                    && (i == 0 || (b[i - 1] != b'$' && !is_ref_ident_byte(b[i - 1])))
                {
                    let mut j = i;
                    while j < len && is_ref_ident_byte(b[j]) {
                        j += 1;
                    }
                    if b.get(j) == Some(&b'!') {
                        i = j + 1;
                        continue;
                    }
                }
                if ch.is_ascii_lowercase() {
                    return true;
                }
                if ch == b':' {
                    saw_colon = true;
                    i += 1;
                    continue;
                }
                if ch.is_ascii_digit() {
                    let start = i;
                    let mut val = 0u64;
                    while i < len && b[i].is_ascii_digit() {
                        val = val.saturating_mul(10).saturating_add((b[i] - b'0') as u64);
                        i += 1;
                    }
                    if i - start > 1 && b[start] == b'0' {
                        return true;
                    }
                    if val >= lo_1based && val <= hi_1based {
                        return true;
                    }
                    if let Some((plo, phi)) = biff8_pin
                        && val >= plo
                        && val <= phi
                    {
                        return true;
                    }
                    if saw_colon {
                        if prev_num.is_some_and(|p| p > val) {
                            return true;
                        }
                        saw_colon = false;
                    }
                    prev_num = Some(val);
                    continue;
                }
                if ch != b'$' && !ch.is_ascii_uppercase() {
                    saw_colon = false;
                }
                i += 1;
            }
            false
        }
        Structural::InsertCols { .. } | Structural::DeleteCols { .. } => {
            let (lo_0based, hi_0based) = match *op {
                Structural::InsertCols { n, .. } => (MAX_COLS - n, u32::MAX),
                Structural::DeleteCols { at, n } => (at, at.saturating_add(n).saturating_sub(1)),
                _ => unreachable!(),
            };
            let mut i = 0usize;
            let mut saw_colon = false;
            let mut prev_col: Option<u32> = None;
            while i < len {
                let ch = b[i];
                if ch == b'"' {
                    i += 1;
                    let mut closed = false;
                    while i < len {
                        if b[i] == b'"' {
                            if b.get(i + 1) == Some(&b'"') {
                                i += 2;
                                continue;
                            }
                            i += 1;
                            closed = true;
                            break;
                        }
                        i += 1;
                    }
                    if !closed {
                        return true;
                    }
                    continue;
                }
                if ch == b'\'' {
                    i += 1;
                    let mut closed = false;
                    while i < len {
                        if b[i] == b'\'' {
                            if b.get(i + 1) == Some(&b'\'') {
                                i += 2;
                                continue;
                            }
                            i += 1;
                            closed = true;
                            break;
                        }
                        i += 1;
                    }
                    if !closed {
                        return true;
                    }
                    if b.get(i) == Some(&b'!') {
                        i += 1;
                    }
                    continue;
                }
                if ch == b'[' {
                    let (next, closed) = crate::refs::skip_bracket_group_checked(b, formula, i);
                    if !closed {
                        return true;
                    }
                    i = next;
                    continue;
                }
                if !saw_colon
                    && (ch.is_ascii_alphabetic() || ch >= 0x80)
                    && (i == 0 || (b[i - 1] != b'$' && !is_ref_ident_byte(b[i - 1])))
                {
                    let mut j = i;
                    while j < len && is_ref_ident_byte(b[j]) {
                        j += 1;
                    }
                    if b.get(j) == Some(&b'!') {
                        i = j + 1;
                        continue;
                    }
                }
                if ch.is_ascii_lowercase() {
                    return true;
                }
                if ch == b':' {
                    saw_colon = true;
                    i += 1;
                    continue;
                }
                if ch.is_ascii_digit() {
                    let start = i;
                    while i < len && b[i].is_ascii_digit() {
                        i += 1;
                    }
                    if i - start > 1 && b[start] == b'0' {
                        return true;
                    }
                    continue;
                }
                if ch.is_ascii_uppercase() {
                    let start = i;
                    let mut col = 0u32;
                    while i < len && b[i].is_ascii_uppercase() {
                        col = col
                            .saturating_mul(26)
                            .saturating_add((b[i] - b'A') as u32 + 1);
                        i += 1;
                    }
                    let span = i - start;
                    if span <= 3 && col > 0 && col <= MAX_COLS && b.get(i) != Some(&b'(') {
                        let c0 = col - 1;
                        if c0 >= lo_0based && c0 <= hi_0based {
                            return true;
                        }
                        if saw_colon {
                            if prev_col.is_some_and(|p| p > c0) {
                                return true;
                            }
                            saw_colon = false;
                        }
                        prev_col = Some(c0);
                    }
                    continue;
                }
                if ch != b'$' {
                    saw_colon = false;
                }
                i += 1;
            }
            false
        }
    }
}

/// Read-only parallel scan over ONLY `may_have_formula` pages of `sh` returning every
/// surviving formula cell `(CellRef, before_formula, after_formula)` where
/// `rewrite_inv(rewrite_fwd(before_formula)) != before_formula`, sorted by `CellRef`.
fn scan_sheet_non_roundtripping_formulas(
    sh: &Sheet,
    is_target_sheet: bool,
    target_name: &str,
    op: &Structural,
    inv_op: &Structural,
    biff8: bool,
    hit_cap: usize,
) -> Result<Vec<(CellRef, String, String)>, String> {
    let foreign_sheet =
        (!sh.name.eq_ignore_ascii_case(target_name)).then_some(target_name);
    let candidate_pages: Vec<(u32, &Arc<crate::store::Page>)> = sh
        .cells()
        .iter_pages()
        .filter(|(_, p)| {
            p.may_have_formula && (foreign_sheet.is_none() || p.may_have_qualified_formula)
        })
        .filter(|&(pi, _)| {
            if let (true, Structural::DeleteRows { at, n }) = (is_target_sheet, op) {
                let base = pi * PAGE_ROWS;
                let end_excl = base + PAGE_ROWS;
                !(base >= *at && end_excl <= at.saturating_add(*n))
            } else {
                true
            }
        })
        .collect();
    if candidate_pages.is_empty() {
        return Ok(Vec::new());
    }

    let quoted_foreign = foreign_sheet.map(|name| format!("'{}'", name.replace('\'', "''")));
    let matches_foreign = |formula: &str| -> bool {
        let Some(sheet_name) = foreign_sheet else {
            return true;
        };
        let quoted = quoted_foreign.as_deref().unwrap();
        formula.match_indices('!').any(|(end, _)| {
            [sheet_name.as_bytes(), quoted.as_bytes()]
                .iter()
                .any(|name| {
                    end >= name.len()
                        && formula.as_bytes()[end - name.len()..end].eq_ignore_ascii_case(name)
                })
        })
    };

    let mut fwd_shift = op.reference_shift();
    fwd_shift.target_sheet = target_name.to_owned();
    fwd_shift.own_sheet = sh.name.clone();
    let mut inv_shift = inv_op.reference_shift();
    inv_shift.target_sheet = target_name.to_owned();
    inv_shift.own_sheet = sh.name.clone();
    let fwd_ms = MappedShift {
        shift: &fwd_shift,
        insertions: &[],
    };
    let inv_ms = MappedShift {
        shift: &inv_shift,
        insertions: &[],
    };
    let axis = fwd_shift.axis;
    let at = fwd_shift.at;
    let has_spilled = !sh.spilled.is_empty();

    let scan_page = |pi: u32,
                     page: &crate::store::Page,
                     out: &mut Vec<(CellRef, String, String)>,
                     hit_counter: &AtomicUsize,
                     overflowed: &AtomicBool| {
        if overflowed.load(Ordering::Relaxed) {
            return;
        }
        for (key, cell) in page.formula_cells(pi) {
            if is_target_sheet {
                match *op {
                    Structural::DeleteRows { at, n }
                        if key.row >= at && key.row < at.saturating_add(n) =>
                    {
                        continue;
                    }
                    Structural::DeleteCols { at, n }
                        if key.col >= at && key.col < at.saturating_add(n) =>
                    {
                        continue;
                    }
                    _ => {}
                }
            }
            let Some(fr) = cell.formula_ref() else {
                continue;
            };
            if foreign_sheet.is_some() && !fr.contains_bang() {
                continue;
            }
            let old_cow = fr.as_cow();
            let old = old_cow.as_ref();
            if foreign_sheet.is_some() && !matches_foreign(old) {
                continue;
            }
            if !formula_may_fail_roundtrip(old, op, biff8) {
                continue;
            }
            if !crate::transform::formula_may_be_affected_from(old, axis, at) {
                continue;
            }
            let new = crate::refs::rewrite_mapped_cell_for_source(old, &fwd_ms, biff8);
            let recon = if foreign_sheet.is_some()
                && (!new.contains('!') || !matches_foreign(&new))
            {
                new.clone()
            } else if !crate::transform::formula_may_be_affected_from(&new, axis, at) {
                new.clone()
            } else {
                crate::refs::rewrite_mapped_cell_for_source(&new, &inv_ms, biff8)
            };
            if recon != old {
                if has_spilled && sh.spilled.contains(&key) {
                    continue;
                }
                if hit_counter.fetch_add(1, Ordering::Relaxed) >= hit_cap {
                    overflowed.store(true, Ordering::Relaxed);
                    return;
                }
                out.push((key, old.to_owned(), new));
            }
        }
    };

    let hit_counter = AtomicUsize::new(0);
    let overflowed = AtomicBool::new(false);
    let mut hits: Vec<(CellRef, String, String)>;
    if candidate_pages.len() < 32 {
        hits = Vec::new();
        for &(pi, page) in &candidate_pages {
            scan_page(pi, page, &mut hits, &hit_counter, &overflowed);
            if overflowed.load(Ordering::Relaxed) {
                return Err(AXIS_STRUCTURAL_PAYLOAD_TOO_LARGE_ERR.into());
            }
        }
    } else {
        const CHUNK: usize = 16;
        let workers = crate::formula::pool::max_workers()
            .min(candidate_pages.len().div_ceil(CHUNK))
            .max(1);
        let next_idx = AtomicUsize::new(0);
        let per_worker: Vec<std::sync::Mutex<Vec<(CellRef, String, String)>>> =
            (0..workers).map(|_| Default::default()).collect();
        crate::formula::pool::run_parallel(workers, |tid| {
            let mut local = Vec::new();
            loop {
                if overflowed.load(Ordering::Relaxed) {
                    break;
                }
                let start = next_idx.fetch_add(CHUNK, Ordering::Relaxed);
                if start >= candidate_pages.len() {
                    break;
                }
                let end = (start + CHUNK).min(candidate_pages.len());
                for &(pi, page) in &candidate_pages[start..end] {
                    scan_page(pi, page, &mut local, &hit_counter, &overflowed);
                    if overflowed.load(Ordering::Relaxed) {
                        break;
                    }
                }
            }
            if !local.is_empty() {
                let mut guard = per_worker[tid].lock().unwrap_or_else(|e| e.into_inner());
                *guard = local;
            }
        });
        if overflowed.load(Ordering::Relaxed) {
            return Err(AXIS_STRUCTURAL_PAYLOAD_TOO_LARGE_ERR.into());
        }
        let total: usize = per_worker
            .iter()
            .map(|m| m.lock().unwrap_or_else(|e| e.into_inner()).len())
            .sum();
        hits = Vec::with_capacity(total);
        for m in per_worker {
            let mut guard = m.lock().unwrap_or_else(|e| e.into_inner());
            hits.append(&mut *guard);
        }
    }
    hits.sort_unstable_by_key(|(k, _, _)| *k);
    Ok(hits)
}

/// For `DeleteRows { at, n }`, compute the exact cells & explicit styles that inverse
/// `InsertRows { at, n }` will auto-fill into `[at, at + n)` from post-delete tables.
fn compute_recon_table_fills_for_delete_rows(
    before_sh: &Sheet,
    after_shell_sh: &Sheet,
    at: u32,
    n: u32,
    biff8: bool,
) -> BTreeMap<(u32, u32), (String, Option<u16>)> {
    if after_shell_sh.tables.is_empty() {
        return BTreeMap::new();
    }
    let mut fwd_shift = (Structural::DeleteRows { at, n }).reference_shift();
    fwd_shift.own_sheet = before_sh.name.clone();
    fwd_shift.target_sheet = before_sh.name.clone();
    let fwd_ms = MappedShift {
        shift: &fwd_shift,
        insertions: &[],
    };
    let fills = after_shell_sh.capture_table_row_fills_with_templates(at, n, &[], |src_after, col| {
        let orig_source = if src_after < at {
            src_after
        } else {
            src_after.saturating_add(n)
        };
        let formula = before_sh.formula_of(orig_source, col).map(|f| {
            if crate::transform::formula_may_be_affected_from(f, Axis::Row, at) {
                Cow::Owned(crate::refs::rewrite_mapped_cell_for_source(f, &fwd_ms, biff8))
            } else {
                Cow::Borrowed(f)
            }
        });
        let style = before_sh.explicit_style_of(orig_source, col);
        (formula, style)
    });
    let mut out: BTreeMap<(u32, u32), (String, Option<u16>)> = BTreeMap::new();
    for f in fills {
        let entry = out
            .entry((f.row, f.col))
            .or_insert_with(|| (String::new(), None));
        entry.0 = f.formula.to_string();
        if let Some(sid) = f.style {
            entry.1 = (sid != 0 || after_shell_sh.col_styles.contains_key(&f.col)).then_some(sid);
        }
    }
    out
}

/// Apply `delete_intervals` then `insert_positions` directly to `row_levels` and
/// `page.row_breaks` metadata (eliminates cloning & double-remapping a 3rd full `Workbook`
/// in `SubtotalPatch::prepare`).
fn shift_subtotal_levels_and_breaks_metadata(
    sh: &Sheet,
    delete_intervals: &[(u32, u32)],
    insert_positions: &[u32],
) -> (crate::model::CellMetadata<u32, u8>, Vec<u32>) {
    let mut row_levels = sh.row_levels.clone();
    let mut row_breaks = sh.page.row_breaks.clone();

    if let Some(del_map) = RowDeleteMap::from_intervals(delete_intervals) {
        let min_at = del_map.min_at();
        if !row_levels.is_empty() && row_levels.keys().any(|&r| r >= min_at) {
            row_levels = std::mem::take(&mut row_levels)
                .into_iter()
                .filter_map(|(r, lv)| (r < MAX_ROWS).then(|| del_map.map(r).map(|nr| (nr, lv)))?)
                .collect();
        }
        if !row_breaks.is_empty() {
            let next: Vec<u32> = row_breaks
                .iter()
                .filter_map(|&b| (b < MAX_ROWS).then(|| del_map.map(b))?)
                .filter(|&b| b > 0)
                .collect();
            if next != row_breaks {
                row_breaks = next;
                row_breaks.sort_unstable();
                row_breaks.dedup();
            }
        }
    }

    if let Some(&min_at) = insert_positions.first() {
        if !row_levels.is_empty() && row_levels.keys().any(|&pos| pos >= min_at) {
            row_levels = std::mem::take(&mut row_levels)
                .into_iter()
                .filter_map(|(pos, lv)| {
                    if pos >= MAX_ROWS {
                        return None;
                    }
                    let delta = insert_positions.partition_point(|&p| p <= pos) as u32;
                    let np = pos.checked_add(delta).filter(|&v| v < MAX_ROWS)?;
                    Some((np, lv))
                })
                .collect();
        }
        if !row_breaks.is_empty() {
            let next: Vec<u32> = row_breaks
                .iter()
                .filter_map(|&b| {
                    if b >= MAX_ROWS {
                        return None;
                    }
                    let delta = insert_positions.partition_point(|&p| p <= b) as u32;
                    b.checked_add(delta).filter(|&v| v < MAX_ROWS)
                })
                .filter(|&b| b > 0)
                .collect();
            if next != row_breaks {
                row_breaks = next;
                row_breaks.sort_unstable();
                row_breaks.dedup();
            }
        }
    }

    (row_levels, row_breaks)
}

impl AxisStructuralPatch {
    pub fn has_inserted_borders(&self) -> bool {
        self.inserted_borders.is_some()
    }

    pub fn prepare_with_inserted_borders(
        wb: &Workbook,
        sheet: usize,
        op: Structural,
    ) -> Result<Self, String> {
        let mut patch = Self::prepare(wb, sheet, op)?;
        let source = &wb.sheets[sheet];
        let plan = crate::structural::InsertedBorders::plan(source, &wb.styles, &patch.op);
        let (rows, at) = match patch.op {
            Structural::InsertRows { at, .. } => (true, at),
            Structural::InsertCols { at, .. } => (false, at),
            _ => return Ok(patch),
        };
        let mut fills = if let Structural::InsertRows { at, n } = patch.op {
            source.capture_table_row_fills_direct(at, n)
        } else {
            Vec::new()
        };
        if plan.is_none() && fills.is_empty() {
            return Ok(patch);
        }
        if plan
            .as_ref()
            .is_some_and(|p| p.explicit_count() > MAX_STRUCTURAL_UNDO_CELLS as u64)
        {
            return Err(AXIS_STRUCTURAL_PAYLOAD_TOO_LARGE_ERR.into());
        }
        // Materialize only the new style band, using the same row/column precedence as the
        // actual insertion. Formula templates may override the border style after synthesis.
        let mut band = Workbook::new_blank();
        band.styles = wb.styles.clone();
        if rows {
            band.sheets[0].col_styles = source.col_styles.clone();
        } else {
            band.sheets[0].row_styles = source.row_styles.clone();
        }
        let has_plan = plan.is_some();
        if let Some(plan) = plan {
            plan.apply(&mut band.sheets[0], &mut band.styles);
        }
        let template_changed = band.sheets[0].fit_table_fill_borders(&mut band.styles, &mut fills);
        if !has_plan && !template_changed {
            return Ok(patch);
        }
        for fill in fills {
            if let Some(sid) = fill.style {
                band.sheets[0].set_style(fill.row, fill.col, sid);
            }
        }
        for cell in &mut patch.forward_cells {
            cell.style_idx = None;
        }
        let mut palette = StylePaletteBuilder::new();
        palette.palette = std::mem::take(&mut patch.style_palette);
        for (i, (style, extras)) in palette.palette.iter().enumerate() {
            palette
                .index
                .entry((crate::sync::cell_style_hash(style), extras.quote))
                .or_default()
                .push(i as u16);
        }
        let sh = &band.sheets[0];
        let axis_sid = (if rows { &sh.row_styles } else { &sh.col_styles })
            .get(&at)
            .copied();
        let too_large = || AXIS_STRUCTURAL_PAYLOAD_TOO_LARGE_ERR.to_string();
        let axis_style = axis_sid
            .map(|id| palette.intern(&band, id).ok_or_else(too_large))
            .transpose()?;
        patch.inserted_borders = Some(InsertedAxisStyle { axis_style });
        let mut cells: BTreeMap<_, _> = patch
            .forward_cells
            .into_iter()
            .map(|c| ((c.row, c.col), c))
            .collect();
        for (key, &sid) in sh.styles.iter() {
            let cell = cells
                .entry((key.row, key.col))
                .or_insert_with(|| PortableAxisCell {
                    sheet,
                    row: key.row,
                    col: key.col,
                    value: ShiftValue {
                        value: ValueWire::Empty,
                        formula: None,
                    },
                    style_idx: None,
                    changes_input: false,
                    keeps_style: false,
                });
            cell.style_idx = Some(palette.intern(&band, sid).ok_or_else(too_large)?);
        }
        patch.forward_cells = cells.into_values().collect();
        patch.style_palette = palette.finish();
        if patch.forward_cells.len() > MAX_STRUCTURAL_UNDO_CELLS || !patch.fits_wire_limit() {
            return Err(too_large());
        }
        Ok(patch)
    }

    pub fn is_payload_too_large_error(err: &str) -> bool {
        err == AXIS_STRUCTURAL_PAYLOAD_TOO_LARGE_ERR
    }

    /// O(pages) bitmask-popcount check for whether the union of stored cells and explicit
    /// styles inside `drect` exceeds `MAX_STRUCTURAL_UNDO_CELLS`.
    pub fn deleted_slice_exceeds_cap(sh: &Sheet, drect: Rect) -> bool {
        deleted_slice_union_exceeds_cap(sh, drect, MAX_STRUCTURAL_UNDO_CELLS)
    }

    /// Prepare a validated, reversible `AxisStructuralPatch` for `op` on `wb.sheets[sheet]`.
    ///
    /// Uses direct O(touched) preparation:
    /// 1. Early zero-alloc `O(deleted_pages)` cap check BEFORE any clone or remap;
    /// 2. Direct `capture_table_row_fills` for `InsertRows` `forward_cells` (empty for `InsertCols`);
    /// 3. Direct `deleted_rect` cell/style harvest + single read-only parallel formula scan over
    ///    `may_have_formula` pages testing `inv(fwd(f)) != f`;
    /// 4. Sub-ms cell-less/style-less metadata-shell dry-run for all other 15 `CoordParticipant`s;
    /// 5. Clean 2-pass fallback ONLY when active filter re-evaluation reads cell values.
    pub fn prepare(wb: &Workbook, sheet: usize, op: Structural) -> Result<Self, String> {
        if !valid_structural_op(&op) {
            return Err("无效的行列增删参数".into());
        }
        let sh = wb
            .sheets
            .get(sheet)
            .ok_or_else(|| "目标工作表不存在".to_string())?;
        check_structural_protection(sh, &op)?;
        check_structural_pivot_and_array_conflicts(wb, sheet, &op)?;
        let tx = CoordTransform::from_structural(sheet, &op);
        if let Err(err) = tx.preflight(wb) {
            return Err(err.message().to_string());
        }

        let deleted_rect = match op {
            Structural::DeleteRows { at, n } => Some((at, 0, at + n - 1, MAX_COLS - 1)),
            Structural::DeleteCols { at, n } => Some((0, at, MAX_ROWS - 1, at + n - 1)),
            Structural::InsertRows { .. } | Structural::InsertCols { .. } => None,
        };
        let harvest_rect = match op {
            Structural::DeleteRows { at, n } => Some((at, 0, at + n - 1, MAX_COLS - 1)),
            Structural::DeleteCols { at, n } => Some((0, at, MAX_ROWS - 1, at + n - 1)),
            Structural::InsertRows { n, .. } if !sh.styles.is_empty() => {
                Some((MAX_ROWS - n, 0, MAX_ROWS - 1, MAX_COLS - 1))
            }
            Structural::InsertCols { n, .. } if !sh.styles.is_empty() => {
                Some((0, MAX_COLS - n, MAX_ROWS - 1, MAX_COLS - 1))
            }
            Structural::InsertRows { .. } | Structural::InsertCols { .. } => None,
        };
        if let Some(hrect) = harvest_rect
            && deleted_slice_union_exceeds_cap(sh, hrect, MAX_STRUCTURAL_UNDO_CELLS)
        {
            return Err(AXIS_STRUCTURAL_PAYLOAD_TOO_LARGE_ERR.into());
        }

        // Do this before either dry run, including the filter-dependent fallback.
        if let Structural::InsertRows { at, n } = op && !sh.tables.is_empty() {
            let limit = MAX_STRUCTURAL_UNDO_CELLS;
            #[cfg(test)]
            let limit = crate::capacity::expansion_cost::limit("axis.fills", limit);
            if !sh.table_row_fills_fit(at, n, limit) {
                return Err(AXIS_STRUCTURAL_PAYLOAD_TOO_LARGE_ERR.into());
            }
        }
        if needs_cell_eval_for_filters(sh, &op) {
            return Self::prepare_two_pass_after_preflight(wb, sheet, op, deleted_rect);
        }

        let inv_op = invert_structural(&op);
        // Sub-ms forward+inverse dry-run on a cell-less, style-less metadata shell for all 15
        // non-cell CoordParticipants + pivot_shifts + biff8_row_ops.
        let mut shell_after = build_metadata_shell_workbook(wb, sheet);
        crate::structural::apply_structural_wb_metadata_only(&mut shell_after, sheet, &op);
        let mut shell_recon = shell_after.clone();
        crate::structural::apply_structural_wb_metadata_only(&mut shell_recon, sheet, &inv_op);

        let mut palette = StylePaletteBuilder::new();
        let mut forward_cells = Vec::new();
        if let Structural::InsertRows { at, n } = op
            && !sh.tables.is_empty()
        {
            let mut fills = sh.capture_table_row_fills_direct(at, n);
            if fills.len() > MAX_STRUCTURAL_UNDO_CELLS {
                return Err(AXIS_STRUCTURAL_PAYLOAD_TOO_LARGE_ERR.into());
            }
            // Template selection has already merged overlapping columns. Keep wire order.
            fills.sort_unstable_by_key(|fill| (fill.row, fill.col));
            forward_cells.reserve(fills.len());
            for fill in fills {
                #[cfg(test)]
                crate::capacity::expansion_cost::add("axis.merged", 1);
                let style_idx = fill.style
                    .filter(|&id| id != 0 || sh.col_styles.contains_key(&fill.col))
                    .map(|id| palette.intern(wb, id).ok_or_else(|| AXIS_STRUCTURAL_PAYLOAD_TOO_LARGE_ERR.to_string()))
                    .transpose()?;
                forward_cells.push(PortableAxisCell {
                    sheet,
                    row: fill.row,
                    col: fill.col,
                    value: ShiftValue {
                        value: ValueWire::Empty,
                        formula: Some(fill.formula.to_string()),
                    },
                    style_idx,
                    changes_input: true,
                    keeps_style: false,
                });
            }
        }

        let mut undo = PortableStructuralUndoDelta::default();
        let target_name = sh.name.as_str();
        let biff8 = wb.biff8_source.is_some();

        for (si, b_sh) in wb.sheets.iter().enumerate() {
            let prior_restored = undo.restored_cells.len();
            let remaining_cap = MAX_STRUCTURAL_UNDO_CELLS.saturating_sub(prior_restored);
            let formula_hits = scan_sheet_non_roundtripping_formulas(
                b_sh,
                si == sheet,
                target_name,
                &op,
                &inv_op,
                biff8,
                remaining_cap,
            )?;

            let emit_formula_hit = |key: CellRef,
                                        old_f: String,
                                        after_f: String,
                                        palette: &mut StylePaletteBuilder,
                                        undo: &mut PortableStructuralUndoDelta|
             -> Result<(), String> {
                let b_val = ShiftValue {
                    value: ValueWire::Empty,
                    formula: Some(old_f),
                };
                let after_pos = if si == sheet {
                    crate::sync::shift_structural_coord(key.row, key.col, &op)
                } else {
                    Some((key.row, key.col))
                };
                // Moving a cell never restyles it: only a deleted one needs its style back.
                let keeps_style = after_pos.is_some();
                let old_sid = b_sh.explicit_style_of(key.row, key.col);
                let style_idx = match old_sid.filter(|_| !keeps_style) {
                    Some(sid) => Some(
                        palette
                            .intern(wb, sid)
                            .ok_or_else(|| AXIS_STRUCTURAL_PAYLOAD_TOO_LARGE_ERR.to_string())?,
                    ),
                    None => None,
                };
                if let Some((ar, ac)) = after_pos {
                    undo.formula_guards.push(FormulaGuard {
                        sheet: si,
                        before_row: key.row,
                        before_col: key.col,
                        after_row: ar,
                        after_col: ac,
                        before: b_val.clone(),
                        after: ShiftValue {
                            value: ValueWire::Empty,
                            formula: Some(after_f),
                        },
                    });
                }
                undo.restored_cells.push(PortableAxisCell {
                    sheet: si,
                    row: key.row,
                    col: key.col,
                    value: b_val,
                    style_idx,
                    changes_input: true,
                    keeps_style,
                });
                if undo.restored_cells.len() > MAX_STRUCTURAL_UNDO_CELLS {
                    return Err(AXIS_STRUCTURAL_PAYLOAD_TOO_LARGE_ERR.into());
                }
                Ok(())
            };

            if si == sheet
                && let Some(drect) = harvest_rect
            {
                let recon_table_fills = match op {
                    Structural::DeleteRows { at, n } => compute_recon_table_fills_for_delete_rows(
                        b_sh,
                        &shell_after.sheets[sheet],
                        at,
                        n,
                        biff8,
                    ),
                    _ => BTreeMap::new(),
                };
                let mut f_iter = formula_hits.into_iter().peekable();
                let mut fill_iter = recon_table_fills.into_iter().peekable();
                let mut sheet_touched = 0usize;
                let has_spilled = !b_sh.spilled.is_empty();

                let mut emit_deleted = |key: CellRef,
                                        b_val: ShiftValue,
                                        b_sid: Option<u16>,
                                        recon_fill: Option<(String, Option<u16>)>,
                                        f_iter: &mut std::iter::Peekable<
                                            std::vec::IntoIter<(CellRef, String, String)>,
                                        >,
                                        palette: &mut StylePaletteBuilder,
                                        undo: &mut PortableStructuralUndoDelta|
                 -> Result<(), String> {
                    while let Some(&(fk, _, _)) = f_iter.peek() {
                        if fk < key {
                            let (k, old_f, after_f) = f_iter.next().unwrap();
                            sheet_touched += 1;
                            if prior_restored.saturating_add(sheet_touched)
                                > MAX_STRUCTURAL_UNDO_CELLS
                            {
                                return Err(AXIS_STRUCTURAL_PAYLOAD_TOO_LARGE_ERR.into());
                            }
                            emit_formula_hit(k, old_f, after_f, palette, undo)?;
                        } else {
                            break;
                        }
                    }
                    sheet_touched += 1;
                    if prior_restored.saturating_add(sheet_touched) > MAX_STRUCTURAL_UNDO_CELLS {
                        return Err(AXIS_STRUCTURAL_PAYLOAD_TOO_LARGE_ERR.into());
                    }
                    let (r_val, r_sid) = match recon_fill {
                        Some((r_formula, r_sid)) => (
                            ShiftValue {
                                value: ValueWire::Empty,
                                formula: Some(r_formula),
                            },
                            r_sid,
                        ),
                        None => (
                            ShiftValue {
                                value: ValueWire::Empty,
                                formula: None,
                            },
                            None,
                        ),
                    };
                    let same_style = match (b_sid, r_sid) {
                        (None, None) => true,
                        (Some(a), Some(b)) => {
                            a == b
                                || (wb.styles.get(a) == wb.styles.get(b)
                                    && StyleExtras::read(wb, a) == StyleExtras::read(wb, b))
                        }
                        _ => false,
                    };
                    let has_input =
                        !matches!(b_val.value, ValueWire::Empty) || b_val.formula.is_some();
                    let changes_input = has_input || b_val != r_val;
                    if !changes_input && same_style && b_sid.is_none() {
                        return Ok(());
                    }
                    let style_idx = match b_sid {
                        Some(sid) => Some(
                            palette
                                .intern(wb, sid)
                                .ok_or_else(|| AXIS_STRUCTURAL_PAYLOAD_TOO_LARGE_ERR.to_string())?,
                        ),
                        None => None,
                    };
                    undo.restored_cells.push(PortableAxisCell {
                        sheet: si,
                        row: key.row,
                        col: key.col,
                        value: b_val,
                        style_idx,
                        changes_input,
                        keeps_style: false,
                    });
                    if undo.restored_cells.len() > MAX_STRUCTURAL_UNDO_CELLS {
                        return Err(AXIS_STRUCTURAL_PAYLOAD_TOO_LARGE_ERR.into());
                    }
                    Ok(())
                };

                let (r1, c1, r2, c2) = drect;
                let p1 = r1 / PAGE_ROWS;
                let p2 = r2 / PAGE_ROWS;
                let mut c_pages = b_sh.cells().iter_pages_in(p1, p2).peekable();
                let mut s_pages = b_sh.styles.iter_pages_in(p1, p2).peekable();
                let mut col_entries: Vec<(u32, Option<&ColSlab>, Option<&StyleColumn>)> =
                    Vec::new();

                loop {
                    let (pi, cpage, spage) =
                        match (c_pages.peek().copied(), s_pages.peek().copied()) {
                            (Some((cp, cpg)), Some((sp, spg))) => match cp.cmp(&sp) {
                                std::cmp::Ordering::Less => {
                                    c_pages.next();
                                    (cp, Some(cpg), None)
                                }
                                std::cmp::Ordering::Greater => {
                                    s_pages.next();
                                    (sp, None, Some(spg))
                                }
                                std::cmp::Ordering::Equal => {
                                    c_pages.next();
                                    s_pages.next();
                                    (cp, Some(cpg), Some(spg))
                                }
                            },
                            (Some((cp, cpg)), None) => {
                                c_pages.next();
                                (cp, Some(cpg), None)
                            }
                            (None, Some((sp, spg))) => {
                                s_pages.next();
                                (sp, None, Some(spg))
                            }
                            (None, None) => break,
                        };
                    let base = pi * PAGE_ROWS;
                    let lo = r1.saturating_sub(base);
                    let hi = (r2 - base).min(PAGE_ROWS - 1);
                    let m = page_row_range_mask(lo, hi);
                    col_entries.clear();
                    let mut c_cols = cpage
                        .map(|p| p.cols.iter_entries_in(c1, c2))
                        .into_iter()
                        .flatten()
                        .peekable();
                    let mut s_cols = spage
                        .map(|p| p.cols.iter_entries_in(c1, c2))
                        .into_iter()
                        .flatten()
                        .peekable();
                    let mut page_row_mask = [0u64; 4];
                    loop {
                        let entry = match (c_cols.peek().copied(), s_cols.peek().copied()) {
                            (Some((cc, cs)), Some((sc, ss))) => match cc.cmp(&sc) {
                                std::cmp::Ordering::Less => {
                                    c_cols.next();
                                    (cc, Some(cs.as_ref()), None)
                                }
                                std::cmp::Ordering::Greater => {
                                    s_cols.next();
                                    (sc, None, Some(ss.as_ref()))
                                }
                                std::cmp::Ordering::Equal => {
                                    c_cols.next();
                                    s_cols.next();
                                    (cc, Some(cs.as_ref()), Some(ss.as_ref()))
                                }
                            },
                            (Some((cc, cs)), None) => {
                                c_cols.next();
                                (cc, Some(cs.as_ref()), None)
                            }
                            (None, Some((sc, ss))) => {
                                s_cols.next();
                                (sc, None, Some(ss.as_ref()))
                            }
                            (None, None) => break,
                        };
                        let cm = entry.1.map_or([0; 4], |s| s.row_mask());
                        let sm = entry.2.map_or([0; 4], |s| s.row_mask());
                        let mut any = false;
                        for w in 0..4 {
                            let u = (cm[w] | sm[w]) & m[w];
                            if u != 0 {
                                page_row_mask[w] |= u;
                                any = true;
                            }
                        }
                        if any {
                            col_entries.push(entry);
                        }
                    }
                    if col_entries.is_empty() {
                        continue;
                    }
                    for (w, &word_bits) in page_row_mask.iter().enumerate() {
                        let mut bits = word_bits;
                        while bits != 0 {
                            let tz = bits.trailing_zeros();
                            bits &= bits - 1;
                            let ro = w as u32 * 64 + tz;
                            let row = base + ro;
                            for &(col, cslab, scol) in &col_entries {
                                let cview = cslab.and_then(|s| s.get_view(ro));
                                let b_sid = scol.and_then(|s| s.get(ro).copied());
                                if cview.is_none() && b_sid.is_none() {
                                    continue;
                                }
                                let key = CellRef::new(row, col);
                                while let Some(&((fr, fc), _)) = fill_iter.peek() {
                                    if (fr, fc) < (row, col) {
                                        let ((fr, fc), rfill) = fill_iter.next().unwrap();
                                        emit_deleted(
                                            CellRef::new(fr, fc),
                                            ShiftValue {
                                                value: ValueWire::Empty,
                                                formula: None,
                                            },
                                            None,
                                            Some(rfill),
                                            &mut f_iter,
                                            &mut palette,
                                            &mut undo,
                                        )?;
                                    } else {
                                        break;
                                    }
                                }
                                let recon_fill = if fill_iter.peek().is_some_and(|&(k, _)| k == (row, col))
                                {
                                    Some(fill_iter.next().unwrap().1)
                                } else {
                                    None
                                };
                                let is_spilled = has_spilled && b_sh.spilled.contains(&key);
                                let b_val = shift_value_from_view(cview, is_spilled);
                                emit_deleted(
                                    key,
                                    b_val,
                                    b_sid,
                                    recon_fill,
                                    &mut f_iter,
                                    &mut palette,
                                    &mut undo,
                                )?;
                            }
                        }
                    }
                }
                for ((fr, fc), rfill) in fill_iter {
                    emit_deleted(
                        CellRef::new(fr, fc),
                        ShiftValue {
                            value: ValueWire::Empty,
                            formula: None,
                        },
                        None,
                        Some(rfill),
                        &mut f_iter,
                        &mut palette,
                        &mut undo,
                    )?;
                }
                for (k, old_f, after_f) in f_iter {
                    sheet_touched += 1;
                    if prior_restored.saturating_add(sheet_touched) > MAX_STRUCTURAL_UNDO_CELLS {
                        return Err(AXIS_STRUCTURAL_PAYLOAD_TOO_LARGE_ERR.into());
                    }
                    emit_formula_hit(k, old_f, after_f, &mut palette, &mut undo)?;
                }
            } else {
                if prior_restored.saturating_add(formula_hits.len()) > MAX_STRUCTURAL_UNDO_CELLS {
                    return Err(AXIS_STRUCTURAL_PAYLOAD_TOO_LARGE_ERR.into());
                }
                for (k, old_f, after_f) in formula_hits {
                    emit_formula_hit(k, old_f, after_f, &mut palette, &mut undo)?;
                }
            }
        }

        PortableStructuralUndoDelta::capture_metadata(
            sheet,
            wb,
            &shell_recon,
            &mut palette,
            AXIS_STRUCTURAL_PAYLOAD_TOO_LARGE_ERR,
            &mut undo,
        )?;
        undo.capture_post_op_meta_digests(sheet, &shell_after);

        let sheet_names = wb
            .sheets
            .iter()
            .enumerate()
            .map(|(i, s)| (i, s.name.clone()))
            .collect();
        let patch = Self {
            sheet,
            sheet_names,
            label: op.label(),
            op,
            style_palette: palette.finish(),
            forward_cells,
            inserted_borders: None,
            undo,
        };
        if !patch.fits_wire_limit() {
            return Err(AXIS_STRUCTURAL_PAYLOAD_TOO_LARGE_ERR.into());
        }
        if !patch.can_install(wb) {
            return Err("目标工作表结构无效，无法执行行列增删".into());
        }
        Ok(patch)
    }

    /// Reference 2-pass `Workbook` clone dry-run (used ONLY as a fallback when an active
    /// filter re-evaluates cell values on this op, and as the differential test oracle).
    fn prepare_two_pass_after_preflight(
        wb: &Workbook,
        sheet: usize,
        op: Structural,
        deleted_rect: Option<Rect>,
    ) -> Result<Self, String> {
        let mut after = wb.clone();
        crate::structural::apply_structural_wb(&mut after, sheet, &op);
        let inv_op = invert_structural(&op);
        let mut reconstructed = after.clone();
        crate::structural::apply_structural_wb(&mut reconstructed, sheet, &inv_op);

        let mut palette = StylePaletteBuilder::new();
        let mut forward_cells = Vec::new();
        if matches!(op, Structural::InsertRows { .. } | Structural::InsertCols { .. }) {
            let (is_row, at, n) = match op {
                Structural::InsertRows { at, n } => (true, at, n),
                Structural::InsertCols { at, n } => (false, at, n),
                _ => unreachable!(),
            };
            let rect = if is_row {
                (at, 0, at + n - 1, MAX_COLS - 1)
            } else {
                (0, at, MAX_ROWS - 1, at + n - 1)
            };
            let a_sh = &after.sheets[sheet];
            let mut coords: BTreeSet<(u32, u32)> = BTreeSet::new();
            for (k, _) in a_sh.iter_rect_views(rect) {
                coords.insert((k.row, k.col));
            }
            for (k, _) in a_sh.styles.iter_rect(rect) {
                coords.insert((k.row, k.col));
            }
            for (r, c) in coords {
                let val = ShiftValue::read_authored(a_sh, r, c);
                let sid = a_sh.explicit_style_of(r, c);
                let changes_input = !matches!(val.value, ValueWire::Empty) || val.formula.is_some();
                if !changes_input && sid.is_none() {
                    continue;
                }
                let style_idx = match sid {
                    Some(id) => Some(
                        palette
                            .intern(&after, id)
                            .ok_or_else(|| AXIS_STRUCTURAL_PAYLOAD_TOO_LARGE_ERR.to_string())?,
                    ),
                    None => None,
                };
                forward_cells.push(PortableAxisCell {
                    sheet,
                    row: r,
                    col: c,
                    value: val,
                    style_idx,
                    changes_input,
                    keeps_style: false,
                });
                if forward_cells.len() > MAX_STRUCTURAL_UNDO_CELLS {
                    return Err(AXIS_STRUCTURAL_PAYLOAD_TOO_LARGE_ERR.into());
                }
            }
        }

        let mut undo = PortableStructuralUndoDelta::capture(
            sheet,
            wb,
            &after,
            &reconstructed,
            &mut palette,
            deleted_rect,
            |si, r, c| {
                if si == sheet {
                    crate::sync::shift_structural_coord(r, c, &op)
                } else {
                    Some((r, c))
                }
            },
            AXIS_STRUCTURAL_PAYLOAD_TOO_LARGE_ERR,
        )?;
        undo.capture_post_op_meta_digests(sheet, &after);

        let sheet_names = wb
            .sheets
            .iter()
            .enumerate()
            .map(|(i, s)| (i, s.name.clone()))
            .collect();
        let patch = Self {
            sheet,
            sheet_names,
            label: op.label(),
            op,
            style_palette: palette.finish(),
            forward_cells,
            inserted_borders: None,
            undo,
        };
        if !patch.fits_wire_limit() {
            return Err(AXIS_STRUCTURAL_PAYLOAD_TOO_LARGE_ERR.into());
        }
        if !patch.can_install(wb) {
            return Err("目标工作表结构无效，无法执行行列增删".into());
        }
        Ok(patch)
    }

    #[cfg(test)]
    fn prepare_reference_for_test(wb: &Workbook, sheet: usize, op: Structural) -> Result<Self, String> {
        if !valid_structural_op(&op) {
            return Err("无效的行列增删参数".into());
        }
        let sh = wb
            .sheets
            .get(sheet)
            .ok_or_else(|| "目标工作表不存在".to_string())?;
        check_structural_protection(sh, &op)?;
        check_structural_pivot_and_array_conflicts(wb, sheet, &op)?;
        let tx = CoordTransform::from_structural(sheet, &op);
        if let Err(err) = tx.preflight(wb) {
            return Err(err.message().to_string());
        }
        let deleted_rect = match op {
            Structural::DeleteRows { at, n } => Some((at, 0, at + n - 1, MAX_COLS - 1)),
            Structural::DeleteCols { at, n } => Some((0, at, MAX_ROWS - 1, at + n - 1)),
            Structural::InsertRows { .. } | Structural::InsertCols { .. } => None,
        };
        Self::prepare_two_pass_after_preflight(wb, sheet, op, deleted_rect)
    }

    pub fn fits_wire_limit(&self) -> bool {
        json_fits_limit(self, MAX_ROOM_TX_WIRE_JSON_BYTES)
    }

    #[inline]
    pub fn sheet(&self) -> usize {
        self.sheet
    }

    #[inline]
    pub fn op(&self) -> &Structural {
        &self.op
    }

    #[inline]
    pub fn effective_structural(&self, forward: bool) -> Structural {
        if forward {
            self.op.clone()
        } else {
            invert_structural(&self.op)
        }
    }

    pub fn target_sheet(&self) -> usize {
        self.sheet
    }

    pub fn referenced_sheets(&self) -> Vec<usize> {
        let mut sheets: Vec<usize> = self.sheet_names.iter().map(|(i, _)| *i).collect();
        if !sheets.contains(&self.sheet) {
            sheets.push(self.sheet);
        }
        sheets.sort_unstable();
        sheets.dedup();
        sheets
    }

    pub fn is_empty(&self) -> bool {
        false
    }

    pub fn label(&self) -> &str {
        if !self.label.is_empty() {
            return &self.label;
        }
        match self.op {
            Structural::InsertRows { .. } => "插入行",
            Structural::DeleteRows { .. } => "删除行",
            Structural::InsertCols { .. } => "插入列",
            Structural::DeleteCols { .. } => "删除列",
        }
    }

    pub fn wire_valid(&self) -> bool {
        let sheet_count = self.sheet_names.len();
        self.sheet < sheet_count
            && self.label.len() <= MAX_SHORT_TEXT
            && valid_structural_op(&self.op)
            && valid_sheet_name_table(&self.sheet_names)
            && self.sheet_names.iter().any(|(i, _)| *i == self.sheet)
            && self.style_palette.len() <= u16::MAX as usize + 1
            && self.inserted_borders.as_ref().is_none_or(|b| {
                matches!(
                    self.op,
                    Structural::InsertRows { .. } | Structural::InsertCols { .. }
                ) && b
                    .axis_style
                    .is_none_or(|i| (i as usize) < self.style_palette.len())
                    && self
                        .forward_cells
                        .iter()
                        .all(|c| self.in_inserted_slice(c.sheet, c.row, c.col))
            })
            && self.forward_cells.len() <= MAX_STRUCTURAL_UNDO_CELLS
            && self.forward_cells.iter().all(|c| {
                c.sheet == self.sheet
                    && valid_point(c.row, c.col)
                    && valid_shift_value(&c.value)
                    && c.style_idx
                        .is_none_or(|i| (i as usize) < self.style_palette.len())
            })
            && self.undo.wire_valid(sheet_count, self.style_palette.len())
    }

    pub fn can_install(&self, wb: &Workbook) -> bool {
        self.wire_valid()
            && wb.sheets.get(self.sheet).is_some()
            && self.sheet_names.len() == wb.sheets.len()
            && self
                .sheet_names
                .iter()
                .all(|(i, name)| wb.sheets.get(*i).is_some_and(|s| s.name == *name))
    }

    pub fn check_protection_and_conflicts(
        &self,
        wb: &Workbook,
        forward: bool,
    ) -> Result<(), String> {
        if !self.can_install(wb) {
            return Err("目标工作表结构已变更，无法执行行列增删".into());
        }
        let eff = self.effective_structural(forward);
        let sh = &wb.sheets[self.sheet];
        check_structural_protection(sh, &eff)?;
        check_structural_pivot_and_array_conflicts(wb, self.sheet, &eff)?;
        let tx = CoordTransform::from_structural(self.sheet, &eff);
        if let Err(err) = tx.preflight(wb) {
            return Err(err.message().to_string());
        }
        Ok(())
    }

    /// True if `(sheet, row, col)` falls inside the inserted slice `[at, at + n)` of an
    /// `InsertRows` / `InsertCols` operation (for host-side Undo LWW conflict checks).
    pub fn in_inserted_slice(&self, sheet: usize, row: u32, col: u32) -> bool {
        if sheet != self.sheet {
            return false;
        }
        match self.op {
            Structural::InsertRows { at, n } => row >= at && row < at.saturating_add(n),
            Structural::InsertCols { at, n } => col >= at && col < at.saturating_add(n),
            Structural::DeleteRows { .. } | Structural::DeleteCols { .. } => false,
        }
    }

    /// Coordinates stamped with the author's LWW site during forward commit (table autofill
    /// cells on `InsertRows`) for host-side Undo LWW ownership verification.
    pub fn affected_band_cells_for_undo_lww(&self) -> Vec<(usize, u32, u32)> {
        self.forward_cells
            .iter()
            .filter(|c| c.changes_input)
            .map(|c| (c.sheet, c.row, c.col))
            .collect()
    }

    /// Coordinates of surviving formulas guarded against concurrent edits for lease checks.
    pub fn formula_guard_coords(&self, forward: bool) -> Vec<(usize, u32, u32)> {
        self.undo
            .formula_guards
            .iter()
            .map(|g| {
                if forward {
                    (g.sheet, g.before_row, g.before_col)
                } else {
                    (g.sheet, g.after_row, g.after_col)
                }
            })
            .collect()
    }

    /// Revalidate only sparse attachments when the host already checked the
    /// grid on the same version. A replacement can leave the key count constant.
    pub fn deletion_attributes_match(&self, wb: &Workbook, forward: bool) -> bool {
        let Some(sh) = wb.sheets.get(self.sheet) else { return false };
        let (row, at, count) = match self.effective_structural(forward) {
            Structural::DeleteRows { at, n } => (true, at, n),
            Structural::DeleteCols { at, n } => (false, at, n),
            _ => return true,
        };
        let prior = forward.then_some(&self.undo);
        deletion_attributes_match(sh, self.sheet, prior, |r, c| {
            let pos = if row { r } else { c };
            pos >= at && pos - at < count
        })
    }

    /// Check CAS preconditions on `wb` for Forward/Redo (`forward == true`) or Undo (`forward == false`).
    pub fn matches(&self, wb: &Workbook, forward: bool) -> bool {
        if self.check_protection_and_conflicts(wb, forward).is_err() {
            return false;
        }
        if !self
            .undo
            .formula_guards
            .iter()
            .all(|g| g.matches(wb, forward))
        {
            return false;
        }
        if !forward && !self.undo.post_op_meta_matches(wb, self.sheet) {
            return false;
        }
        let sh = &wb.sheets[self.sheet];
        if forward {
            // For DeleteRows / DeleteCols (Forward or Redo): verify deleted slice cells still match
            // what this patch expects to delete, so a stale delete never wipes newly written peer data.
            if matches!(
                self.op,
                Structural::DeleteRows { .. } | Structural::DeleteCols { .. }
            ) {
                let (is_row, at, n) = match self.op {
                    Structural::DeleteRows { at, n } => (true, at, n),
                    Structural::DeleteCols { at, n } => (false, at, n),
                    _ => unreachable!(),
                };
                let rect = if is_row {
                    (at, 0, at + n - 1, MAX_COLS - 1)
                } else {
                    (0, at, MAX_ROWS - 1, at + n - 1)
                };
                if !slice_cells_match_expected(
                    wb,
                    sh,
                    self.sheet,
                    rect,
                    self.undo.restored_cells.iter(),
                    &self.style_palette,
                ) {
                    return false;
                }
            }
        } else {
            // For Undo of InsertRows / InsertCols: deleting `[at, at + n)` MUST NOT discard any
            // cells, notes, threads, rich text, or hyperlinks written inside the inserted slice!
            if matches!(
                self.op,
                Structural::InsertRows { .. } | Structural::InsertCols { .. }
            ) {
                let (is_row, at, n) = match self.op {
                    Structural::InsertRows { at, n } => (true, at, n),
                    Structural::InsertCols { at, n } => (false, at, n),
                    _ => unreachable!(),
                };
                if let Some(borders) = &self.inserted_borders {
                    let axis = if is_row {
                        &sh.row_styles
                    } else {
                        &sh.col_styles
                    };
                    let mut same = true;
                    axis.visit_range_segments(at, at + n - 1, |_, _, live| {
                        same &= match (live, borders.axis_style) {
                            (None, None) => true,
                            (Some(id), Some(idx)) => {
                                let (st, ex) = &self.style_palette[idx as usize];
                                wb.styles.get(id) == st && StyleExtras::read(wb, id) == *ex
                            }
                            _ => false,
                        };
                    });
                    if !same {
                        return false;
                    }
                }
                let rect = if is_row {
                    (at, 0, at + n - 1, MAX_COLS - 1)
                } else {
                    (0, at, MAX_ROWS - 1, at + n - 1)
                };
                if !slice_cells_match_expected(
                    wb,
                    sh,
                    self.sheet,
                    rect,
                    self.forward_cells.iter(),
                    &self.style_palette,
                ) {
                    return false;
                }
            }
        }
        self.deletion_attributes_match(wb, forward)
    }

    pub fn matches_replica(&self, wb: &Workbook, forward: bool) -> bool {
        self.matches(wb, forward)
    }

    /// A redone insertion fills the new rows from the table as it is now, while later joiners and
    /// the next undo go by this record. Both have to describe the same cells.
    pub fn check_redo(&self, wb: &Workbook) -> Result<(), String> {
        if !matches!(self.op, Structural::InsertRows { .. }) {
            return Ok(());
        }
        // With explicit borders the record itself carries every style of the new rows.
        let styles = self.inserted_borders.is_none();
        fn fills(p: &AxisStructuralPatch, styles: bool) -> impl Iterator<Item = (u32, u32, &ShiftValue, Option<&(CellStyle, StyleExtras)>)> {
            p.forward_cells.iter().filter(move |c| styles || c.changes_input).map(move |c| {
                let style = c.style_idx.filter(|_| styles);
                (c.row, c.col, &c.value, style.and_then(|i| p.style_palette.get(i as usize)))
            })
        }
        let now = Self::prepare(wb, self.sheet, self.op.clone())?;
        if fills(self, styles).eq(fills(&now, styles)) {
            Ok(())
        } else {
            Err("表格中供新行填充的公式或格式已更改，未重做插入行。可以重新插入，或改回后再重做".into())
        }
    }

    pub fn canonical_forward(&self, wb: &Workbook) -> Option<Self> {
        if !self.matches(wb, true) {
            return None;
        }
        if self.has_inserted_borders() {
            Self::prepare_with_inserted_borders(wb, self.sheet, self.op.clone()).ok()
        } else {
            Self::prepare(wb, self.sheet, self.op.clone()).ok()
        }
    }

    pub fn apply(&self, wb: &mut Workbook, forward: bool) -> bool {
        self.matches(wb, forward) && self.apply_committed(wb, forward)
    }

    pub fn apply_committed(&self, wb: &mut Workbook, forward: bool) -> bool {
        if !self.can_install(wb) {
            return false;
        }
        let eff = self.effective_structural(forward);
        // Rows that come back pick up today's table formulas on the way in. The record lists every
        // deleted cell that had content, so none of those may remain.
        let refilled = match eff {
            Structural::InsertRows { at, n } if !forward => {
                wb.sheets[self.sheet].capture_table_row_fills_direct(at, n)
            }
            _ => Vec::new(),
        };
        crate::structural::apply_structural_wb(wb, self.sheet, &eff);
        for fill in refilled {
            let sh = &mut wb.sheets[self.sheet];
            sh.remove(fill.row, fill.col);
            sh.set_explicit_style(fill.row, fill.col, None);
        }
        if forward && let Some(borders) = &self.inserted_borders {
            let ids: Vec<_> = self
                .style_palette
                .iter()
                .map(|(s, e)| {
                    wb.styles
                        .intern_with_ext(s.clone(), e.theme, e.pattern.clone(), e.quote)
                })
                .collect();
            let sh = &mut wb.sheets[self.sheet];
            if let Some(i) = borders.axis_style {
                match self.op {
                    Structural::InsertRows { at, n } => {
                        sh.set_row_style_range(at, at + n - 1, ids[i as usize]);
                    }
                    Structural::InsertCols { at, n } => {
                        sh.set_col_style_range(at, at + n - 1, ids[i as usize]);
                    }
                    _ => unreachable!(),
                }
            }
            for cell in &self.forward_cells {
                sh.set_explicit_style(cell.row, cell.col, cell.style_idx.map(|i| ids[i as usize]));
            }
        }
        if !forward {
            self.undo.apply(wb, self.sheet, &self.style_palette);
        }
        wb.dirty = true;
        true
    }

    pub fn cell_op_count_for_phase(&self, forward: bool) -> usize {
        if forward {
            self.forward_cells.iter().filter(|c| c.changes_input).count()
        } else {
            self.undo.undo_cell_op_count()
        }
    }

    pub fn cell_ops(&self, site: u32, first_ts: u64, phase: CellShiftPhase) -> Vec<Op> {
        if phase == CellShiftPhase::Undo {
            self.undo.undo_cell_ops(site, first_ts)
        } else {
            let mut ops = Vec::with_capacity(self.cell_op_count_for_phase(true));
            let mut ts = first_ts;
            for c in &self.forward_cells {
                if !c.changes_input {
                    continue;
                }
                ops.push(Op {
                    site,
                    sheet: c.sheet,
                    row: c.row,
                    col: c.col,
                    ts,
                    value: c.value.value.clone(),
                    formula: c.value.formula.as_deref().map(Arc::from),
                });
                ts = ts.saturating_add(1);
            }
            ops
        }
    }

    pub fn style_palette(&self) -> &[(CellStyle, StyleExtras)] {
        &self.style_palette
    }

    pub fn phase_cells(&self, forward: bool) -> &[PortableAxisCell] {
        if forward {
            &self.forward_cells
        } else {
            &self.undo.restored_cells
        }
    }

    pub fn style_changes(&self, forward: bool) -> Vec<(usize, u32, u32, Option<CellStyle>)> {
        if forward {
            self.forward_cells
                .iter()
                .map(|c| {
                    let st = c
                        .style_idx
                        .and_then(|idx| self.style_palette.get(idx as usize).map(|(s, _)| s.clone()));
                    (c.sheet, c.row, c.col, st)
                })
                .collect()
        } else {
            self.undo.undo_style_changes(&self.style_palette)
        }
    }

    pub fn axis_style_changes(&self, forward: bool) -> Option<AxisStylePatch> {
        if forward {
            None
        } else {
            self.undo.undo_axis_style_changes(&self.style_palette)
        }
    }

    pub fn axis_style_span_changes(
        &self,
        forward: bool,
    ) -> Option<crate::sync::AxisStyleSpanPatch> {
        if !forward {
            return self.undo.undo_axis_style_span_changes(&self.style_palette);
        }
        let idx = self.inserted_borders.as_ref()?.axis_style?;
        let (style, _) = self.style_palette.get(usize::from(idx))?;
        let mut patch = crate::sync::AxisStyleSpanPatch {
            palette: vec![style.clone()],
            rows: Vec::new(),
            cols: Vec::new(),
        };
        match self.op {
            Structural::InsertRows { at, n } => patch.rows.push((at, at + n - 1, Some(0))),
            Structural::InsertCols { at, n } => patch.cols.push((at, at + n - 1, Some(0))),
            _ => return None,
        }
        Some(patch)
    }

    pub fn merge_changes(&self, forward: bool) -> Vec<(usize, u32, u32, u32, u32, bool)> {
        if forward {
            Vec::new()
        } else {
            self.undo
                .merge_deltas
                .iter()
                .map(|&((r1, c1, r2, c2), on)| (self.sheet, r1, c1, r2, c2, on))
                .collect()
        }
    }

    pub fn comment_changes(
        &self,
        forward: bool,
    ) -> (
        Vec<(usize, u32, u32, Option<Note>)>,
        Vec<(usize, u32, u32, Option<ThreadedComment>)>,
    ) {
        if forward {
            (Vec::new(), Vec::new())
        } else {
            let notes = self
                .undo
                .notes
                .iter()
                .map(|&((r, c), ref n)| (self.sheet, r, c, n.clone()))
                .collect();
            let threads = self
                .undo
                .threads
                .iter()
                .map(|&((r, c), ref t)| (self.sheet, r, c, t.clone()))
                .collect();
            (notes, threads)
        }
    }
}

fn check_structural_protection(sh: &Sheet, op: &Structural) -> Result<(), String> {
    if let Some(prot) = sh.protection.as_ref().filter(|p| p.sheet) {
        let (perm, msg) = match op {
            Structural::InsertRows { .. } => (ProtOp::InsertRows, "工作表已受保护，不允许插入行"),
            Structural::DeleteRows { .. } => (ProtOp::DeleteRows, "工作表已受保护，不允许删除行"),
            Structural::InsertCols { .. } => {
                (ProtOp::InsertColumns, "工作表已受保护，不允许插入列")
            }
            Structural::DeleteCols { .. } => {
                (ProtOp::DeleteColumns, "工作表已受保护，不允许删除列")
            }
        };
        if !prot.can(perm) {
            return Err(msg.into());
        }
    }
    Ok(())
}

fn check_structural_pivot_and_array_conflicts(
    wb: &Workbook,
    sheet: usize,
    op: &Structural,
) -> Result<(), String> {
    let sh = wb
        .sheets
        .get(sheet)
        .ok_or_else(|| "目标工作表不存在".to_string())?;
    let slices_span = |lo: u32, hi: u32, at: u32, n: u32, is_delete: bool| -> bool {
        if is_delete {
            let del_end = at.saturating_add(n.saturating_sub(1));
            let overlaps = at <= hi && del_end >= lo;
            let covers_all = at <= lo && del_end >= hi;
            overlaps && !covers_all
        } else {
            at > lo && at <= hi
        }
    };
    let rect_sliced = |rect: Rect| -> bool {
        match *op {
            Structural::InsertRows { at, n } => slices_span(rect.0, rect.2, at, n, false),
            Structural::DeleteRows { at, n } => slices_span(rect.0, rect.2, at, n, true),
            Structural::InsertCols { at, n } => slices_span(rect.1, rect.3, at, n, false),
            Structural::DeleteCols { at, n } => slices_span(rect.1, rect.3, at, n, true),
        }
    };
    let pivot_partial = wb
        .pivots
        .iter()
        .any(|p| p.target_sheet == sheet && rect_sliced(p.rect))
        || wb
            .external_pivots
            .iter()
            .any(|p| p.sheet_id == sh.identity && rect_sliced(p.rect));
    if pivot_partial {
        return Err("不能更改数据透视表的该部分（请整体移动或删除透视表）".into());
    }
    // Its cache, connection and controls live only in the file each replica opened, so a shared
    // undo would bring back the numbers without the report.
    let loses_external = wb.external_pivots.iter().any(|p| {
        p.sheet_id == sh.identity
            && match *op {
                Structural::DeleteRows { at, n } => at <= p.rect.0 && p.rect.2 < at + n,
                Structural::DeleteCols { at, n } => at <= p.rect.1 && p.rect.3 < at + n,
                _ => false,
            }
    });
    if loses_external {
        return Err("删除范围包含外部数据透视表，协作中撤销无法还原它，未执行删除".into());
    }
    let shift = op.reference_shift();
    let partial = if shift.delete {
        crate::structural::RowDeleteMap::single_delete_slices_array(sh, shift.axis, shift.at, shift.n)
    } else {
        sh.arrays.iter().any(|&(_, rect)| rect_sliced(rect))
    };
    if partial {
        return Err("不能更改数组公式的一部分".into());
    }
    Ok(())
}

/// A delete discards the anchor records in these coordinates. Inverse
/// insertion reconstructs no records on blank rows; the positive entries
/// of the portable delta are therefore exactly those expected at those anchors.
/// Count the live keys too: checking only a changed or missing original record
/// cannot detect an entirely new note.
fn deletion_attributes_match(
    sh: &Sheet,
    si: usize,
    expected: Option<&PortableStructuralUndoDelta>,
    inside: impl Fn(u32, u32) -> bool,
) -> bool {
    let mut notes = 0;
    let mut threads = 0;
    let mut rich = 0;
    let mut links = 0;
    if let Some(delta) = expected {
        for &((r, c), ref old) in &delta.notes {
            if inside(r, c) {
                if sh.notes.get(&CellRef::new(r, c)) != old.as_ref() {
                    return false;
                }
                notes += usize::from(old.is_some());
            }
        }
        for &((r, c), ref old) in &delta.threads {
            if inside(r, c) {
                if sh.threads.get(&CellRef::new(r, c)) != old.as_ref() {
                    return false;
                }
                threads += usize::from(old.is_some());
            }
        }
        for &((r, c), ref old) in &delta.rich {
            if inside(r, c) {
                if sh.rich.get(&(r, c)) != old.as_ref() {
                    return false;
                }
                rich += usize::from(old.is_some());
            }
        }
        for &(s, (r, c), ref old) in &delta.hyperlinks {
            if si == s && inside(r, c) {
                if sh.hyperlinks.get(&(r, c)) != old.as_ref() {
                    return false;
                }
                links += usize::from(old.is_some());
            }
        }
    }
    sh.notes.keys().filter(|k| inside(k.row, k.col)).count() == notes
        && sh.threads.keys().filter(|k| inside(k.row, k.col)).count() == threads
        && sh.rich.keys().filter(|&&(r, c)| inside(r, c)).count() == rich
        && sh.hyperlinks.keys().filter(|&&(r, c)| inside(r, c)).count() == links
}

fn slice_cells_match_expected<'a>(
    wb: &Workbook,
    sh: &Sheet,
    sheet_idx: usize,
    rect: Rect,
    expected_cells: impl ExactSizeIterator<Item = &'a PortableAxisCell>,
    palette: &[(CellStyle, StyleExtras)],
) -> bool {
    #[cfg(test)]
    m5p2b_history::EXPECTED.with(|v| v.set(v.get() + expected_cells.len()));
    let expected_map: HashMap<(u32, u32), &PortableAxisCell> = expected_cells
        .filter(|c| {
            c.sheet == sheet_idx
                && c.row >= rect.0
                && c.row <= rect.2
                && c.col >= rect.1
                && c.col <= rect.3
        })
        .map(|c| ((c.row, c.col), c))
        .collect();

    // Check every live occupied authored cell in `rect` matches `expected_map`.
    for (k, _) in sh.iter_rect_views(rect) {
        let live = ShiftValue::read_authored(sh, k.row, k.col);
        if matches!(live.value, ValueWire::Empty) && live.formula.is_none() {
            continue;
        }
        let Some(exp) = expected_map.get(&(k.row, k.col)) else {
            return false;
        };
        if live.formula != exp.value.formula
            || (live.formula.is_none() && live.value != exp.value.value)
        {
            return false;
        }
    }
    // Check every live explicit style in `rect` matches `expected_map`.
    for (k, sid) in sh.styles.iter_rect(rect) {
        let Some(exp) = expected_map.get(&(k.row, k.col)) else {
            return false;
        };
        let Some(pidx) = exp.style_idx else {
            return false;
        };
        let Some((exp_st, exp_ex)) = palette.get(pidx as usize) else {
            return false;
        };
        if wb.styles.get(sid) != exp_st || StyleExtras::read(wb, sid) != *exp_ex {
            return false;
        }
    }
    // Check every expected entry in `rect` is still present with matching value/style.
    for (&(r, c), exp) in &expected_map {
        let live = ShiftValue::read_authored(sh, r, c);
        if live.formula != exp.value.formula
            || (live.formula.is_none() && live.value != exp.value.value)
        {
            return false;
        }
        let live_sid = sh.explicit_style_of(r, c);
        match (live_sid, exp.style_idx) {
            (None, None) => {}
            (Some(sid), Some(pidx)) => {
                let Some((exp_st, exp_ex)) = palette.get(pidx as usize) else {
                    return false;
                };
                if wb.styles.get(sid) != exp_st || StyleExtras::read(wb, sid) != *exp_ex {
                    return false;
                }
            }
            _ => return false,
        }
    }
    true
}

/// High-level Data Subtotal transaction intent (supports both Apply/Replace/Nested AND Remove).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SubtotalIntent {
    Apply {
        sheet: usize,
        region: Rect,
        key_col: u32,
        value_cols: Vec<u32>,
        func: SubFn,
        opts: SubtotalOpts,
    },
    Remove {
        sheet: usize,
        region: Rect,
    },
}

impl SubtotalIntent {
    pub fn sheet(&self) -> usize {
        match self {
            Self::Apply { sheet, .. } | Self::Remove { sheet, .. } => *sheet,
        }
    }

    pub fn region(&self) -> Rect {
        match self {
            Self::Apply { region, .. } | Self::Remove { region, .. } => *region,
        }
    }

    pub fn default_label(&self) -> &'static str {
        match self {
            Self::Apply { .. } => "分类汇总",
            Self::Remove { .. } => "移除分类汇总",
        }
    }

    pub fn wire_valid(&self) -> bool {
        match self {
            Self::Apply {
                sheet,
                region,
                key_col,
                value_cols,
                ..
            } => {
                *sheet < MAX_SHEET_INDEX
                    && valid_rect(region)
                    && region.2 > region.0
                    && *key_col >= region.1
                    && *key_col <= region.3
                    && !value_cols.is_empty()
                    && value_cols.len() <= MAX_COLS as usize
                    && value_cols.iter().all(|&c| c >= region.1 && c <= region.3)
            }
            Self::Remove { sheet, region } => {
                *sheet < MAX_SHEET_INDEX && valid_rect(region) && region.2 > region.0
            }
        }
    }
}

/// Atomic, reversible Gen 6 collaborative transaction patch for Data Subtotal
/// (`Apply`, `Apply` with `replace_existing`, nested subtotal, and `Remove`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SubtotalPatch {
    pub sheet: usize,
    pub sheet_names: Vec<(usize, String)>,
    pub intent: SubtotalIntent,
    #[serde(default)]
    pub report: SubtotalReport,
    #[serde(default)]
    pub removed_rows: usize,
    /// Phase A: ascending closed row intervals deleted before inserting new subtotal rows
    /// (non-empty for `Remove` or `Apply` with `replace_existing` when old subtotals exist).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub delete_intervals: Vec<(u32, u32)>,
    /// Phase B: sorted non-decreasing row positions inserted in post-Phase-A coordinates.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub insert_positions: Vec<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub style_palette: Vec<(CellStyle, StyleExtras)>,
    /// Phase C: authored subtotal label & `=SUBTOTAL(...)` cells written on newly inserted rows.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub written_cells: Vec<PortableAxisCell>,
    /// Phase C: sparse run-length diff of `row_levels` applied after Phase A/B structural shifts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub after_row_levels: Vec<(u32, u32, Option<u8>)>,
    /// Phase C: authoritative `page.row_breaks` when subtotal adds or removes group page breaks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_row_breaks: Option<Vec<u32>>,
    #[serde(default)]
    pub undo: PortableStructuralUndoDelta,
}

impl SubtotalPatch {
    pub fn is_payload_too_large_error(err: &str) -> bool {
        err == SUBTOTAL_PAYLOAD_TOO_LARGE_ERR
    }

    /// Prepare a validated, atomic, reversible `SubtotalPatch` for `intent` on `wb`.
    pub fn prepare(wb: &Workbook, intent: &SubtotalIntent) -> Result<Self, String> {
        if !intent.wire_valid() {
            return Err("无效的分类汇总参数".into());
        }
        let sheet = intent.sheet();
        let region = intent.region();
        let sh = wb
            .sheets
            .get(sheet)
            .ok_or_else(|| "目标工作表不存在".to_string())?;
        check_subtotal_region_conflicts(wb, sheet, region)?;
        if matches!(intent, SubtotalIntent::Apply { .. })
            && crate::subtotal::region_intersects_active_filter(sh, region)
        {
            return Err(crate::subtotal::FILTER_CONFLICT.into());
        }

        let old_rows = find_subtotal_summary_rows(sh, region.0 + 1, region.2, region.1, region.3);
        let will_delete_old = match intent {
            SubtotalIntent::Remove { .. } => !old_rows.is_empty(),
            SubtotalIntent::Apply { opts, .. } => opts.replace_existing && !old_rows.is_empty(),
        };
        let old_intervals = will_delete_old
            .then(|| coalesce_sorted_rows(&old_rows))
            .unwrap_or_default();
        if let Some(prot) = sh.protection.as_ref().filter(|p| p.sheet) {
            if matches!(intent, SubtotalIntent::Apply { .. }) && !prot.can(ProtOp::InsertRows) {
                return Err("工作表已受保护，不允许插入行以执行分类汇总".into());
            }
            if will_delete_old && !prot.can(ProtOp::DeleteRows) {
                return Err("工作表已受保护，不允许删除原有分类汇总行".into());
            }
            if rect_has_any_locked_cell(wb, sh, region) {
                return Err("分类汇总区域包含锁定单元格，无法执行".into());
            }
            if will_delete_old
                && crate::subtotal::row_intervals_have_any_locked_cell(wb, sh, &old_intervals)
            {
                return Err("待删除的原有分类汇总行包含锁定单元格，无法执行".into());
            }
        }
        if will_delete_old {
            crate::room_tx::validate_delete_row_intervals_on_workbook(wb, sheet, &old_intervals)?;
        }

        // Dry-run forward (`after`) using the authoritative `subtotal.rs` engine.
        let mut after = wb.clone();
        let (report, removed_rows, delete_intervals, insert_positions, written_coords) = match intent
        {
            SubtotalIntent::Apply {
                region,
                key_col,
                value_cols,
                func,
                opts,
                ..
            } => {
                let plan = try_subtotal_workbook_opts_plan(
                    &mut after,
                    sheet,
                    *region,
                    *key_col,
                    value_cols,
                    *func,
                    *opts,
                )
                .map_err(|e| e.to_string())?;
                if plan.report.groups == 0 {
                    return Err("选区内没有可分组的行".into());
                }
                let removed = expand_intervals_count(&plan.delete_intervals);
                (
                    plan.report,
                    removed,
                    plan.delete_intervals,
                    plan.insert_positions,
                    plan.written_coords,
                )
            }
            SubtotalIntent::Remove { region, .. } => {
                let (removed, intervals) =
                    try_remove_subtotal_workbook_plan(&mut after, sheet, *region)
                        .map_err(|e| e.to_string())?;
                let levels_changed =
                    wb.sheets[sheet].row_levels != after.sheets[sheet].row_levels;
                if removed == 0 && !levels_changed {
                    return Err("选区内没有可移除的分类汇总行".into());
                }
                (
                    SubtotalReport::default(),
                    removed,
                    intervals,
                    Vec::new(),
                    Vec::new(),
                )
            }
        };

        // Compute structural-only post-Phase-A/B `row_levels` & `page.row_breaks` directly on
        // metadata (eliminates cloning & remapping a 3rd full `Workbook`).
        let (struct_row_levels, struct_row_breaks) = shift_subtotal_levels_and_breaks_metadata(
            &wb.sheets[sheet],
            &delete_intervals,
            &insert_positions,
        );
        let after_row_levels = diff_level_runs(&struct_row_levels, &after.sheets[sheet].row_levels);
        let after_row_breaks = (struct_row_breaks != after.sheets[sheet].page.row_breaks)
            .then(|| after.sheets[sheet].page.row_breaks.clone());

        let undo_delete_intervals = Self::undo_delete_intervals_for(&insert_positions);
        let mut palette = StylePaletteBuilder::new();
        let mut all_inserted_coords: BTreeSet<(u32, u32)> = written_coords.into_iter().collect();
        let a_sh = &after.sheets[sheet];
        for &(lo, hi) in &undo_delete_intervals {
            let rect = (lo, 0, hi, MAX_COLS - 1);
            for (k, _) in a_sh.iter_rect_views(rect) {
                all_inserted_coords.insert((k.row, k.col));
            }
            for (k, _) in a_sh.styles.iter_rect(rect) {
                all_inserted_coords.insert((k.row, k.col));
            }
        }
        let mut written_cells = Vec::with_capacity(all_inserted_coords.len());
        for (r, c) in all_inserted_coords {
            let val = ShiftValue::read_authored(a_sh, r, c);
            let sid = a_sh.explicit_style_of(r, c);
            let changes_input = !matches!(val.value, ValueWire::Empty) || val.formula.is_some();
            if !changes_input && sid.is_none() {
                continue;
            }
            let style_idx = match sid {
                Some(id) => Some(
                    palette
                        .intern(&after, id)
                        .ok_or_else(|| SUBTOTAL_PAYLOAD_TOO_LARGE_ERR.to_string())?,
                ),
                None => None,
            };
            written_cells.push(PortableAxisCell {
                sheet,
                row: r,
                col: c,
                value: val,
                style_idx,
                changes_input,
                keeps_style: false,
            });
            if written_cells.len() > MAX_STRUCTURAL_UNDO_CELLS {
                return Err(SUBTOTAL_PAYLOAD_TOO_LARGE_ERR.into());
            }
        }

        // Dry-run inverse structural steps on `after` to produce `reconstructed`.
        let mut reconstructed = after.clone();
        let reinsert_positions = Self::undo_reinsert_positions_for(&delete_intervals);
        if !undo_delete_intervals.is_empty() {
            crate::structural::delete_row_intervals_wb(
                &mut reconstructed,
                sheet,
                &undo_delete_intervals,
            );
        }
        if !reinsert_positions.is_empty() {
            crate::structural::insert_subtotal_rows(
                &mut reconstructed,
                sheet,
                &reinsert_positions,
            );
        }

        let del_map = (!delete_intervals.is_empty())
            .then(|| RowDeleteMap::from_intervals(&delete_intervals))
            .flatten();
        let mut undo = PortableStructuralUndoDelta::capture(
            sheet,
            wb,
            &after,
            &reconstructed,
            &mut palette,
            None,
            |si, r, c| {
                if si != sheet {
                    return Some((r, c));
                }
                let mid_r = match &del_map {
                    Some(dm) => dm.map(r)?,
                    None => r,
                };
                // MultiInsert shifts row `mid_r` down by number of `insert_positions <= mid_r`.
                let shift = insert_positions.partition_point(|&p| p <= mid_r) as u32;
                mid_r
                    .checked_add(shift)
                    .filter(|&nr| nr < MAX_ROWS)
                    .map(|nr| (nr, c))
            },
            SUBTOTAL_PAYLOAD_TOO_LARGE_ERR,
        )?;
        undo.capture_post_op_meta_digests(sheet, &after);

        let sheet_names = wb
            .sheets
            .iter()
            .enumerate()
            .map(|(i, s)| (i, s.name.clone()))
            .collect();
        let patch = Self {
            sheet,
            sheet_names,
            intent: intent.clone(),
            report,
            removed_rows,
            delete_intervals,
            insert_positions,
            style_palette: palette.finish(),
            written_cells,
            after_row_levels,
            after_row_breaks,
            undo,
        };
        if !patch.fits_wire_limit() {
            return Err(SUBTOTAL_PAYLOAD_TOO_LARGE_ERR.into());
        }
        if !patch.can_install(wb) {
            return Err("目标工作表结构无效，无法执行分类汇总".into());
        }
        Ok(patch)
    }

    pub fn fits_wire_limit(&self) -> bool {
        json_fits_limit(self, MAX_ROOM_TX_WIRE_JSON_BYTES)
    }

    fn undo_delete_intervals_for(insert_positions: &[u32]) -> Vec<(u32, u32)> {
        #[cfg(test)]
        m5p2b_history::BUILDS.with(|v| v.set(v.get() + 1));
        if insert_positions.is_empty() {
            return Vec::new();
        }
        let final_rows: Vec<u32> = insert_positions
            .iter()
            .enumerate()
            .filter_map(|(i, &pos)| pos.checked_add(i as u32))
            .collect();
        coalesce_sorted_rows(&final_rows)
    }

    fn undo_reinsert_positions_for(delete_intervals: &[(u32, u32)]) -> Vec<u32> {
        if delete_intervals.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(expand_intervals_count(delete_intervals));
        let mut k = 0u32;
        for &(lo, hi) in delete_intervals {
            for orig in lo..=hi {
                out.push(orig - k);
                k += 1;
            }
        }
        out
    }

    #[inline]
    pub fn sheet(&self) -> usize {
        self.sheet
    }

    #[inline]
    pub fn target_sheet(&self) -> usize {
        self.sheet
    }

    pub fn referenced_sheets(&self) -> Vec<usize> {
        let mut sheets: Vec<usize> = self.sheet_names.iter().map(|(i, _)| *i).collect();
        if !sheets.contains(&self.sheet) {
            sheets.push(self.sheet);
        }
        sheets.sort_unstable();
        sheets.dedup();
        sheets
    }

    #[inline]
    pub fn report(&self) -> SubtotalReport {
        self.report.clone()
    }

    #[inline]
    pub fn removed_rows(&self) -> usize {
        self.removed_rows
    }

    pub fn label(&self) -> &str {
        self.intent.default_label()
    }

    pub fn is_empty(&self) -> bool {
        self.delete_intervals.is_empty()
            && self.insert_positions.is_empty()
            && self.written_cells.is_empty()
            && self.after_row_levels.is_empty()
            && self.after_row_breaks.is_none()
    }

    /// Lowest row index shifted or modified in `forward` (or Undo when `!forward`) direction,
    /// used to detect conflicts with active peer cell leases (`row >= start`).
    pub fn affected_row_start(&self, forward: bool) -> u32 {
        let mut min_row = self.intent.region().0.saturating_add(1);
        if forward {
            if let Some(&(lo, _)) = self.delete_intervals.first() {
                min_row = min_row.min(lo);
            }
            if let Some(&pos) = self.insert_positions.first() {
                min_row = min_row.min(pos);
            }
        } else {
            let undo_dels = Self::undo_delete_intervals_for(&self.insert_positions);
            if let Some(&(lo, _)) = undo_dels.first() {
                min_row = min_row.min(lo);
            }
            let reinserts = Self::undo_reinsert_positions_for(&self.delete_intervals);
            if let Some(&pos) = reinserts.first() {
                min_row = min_row.min(pos);
            }
        }
        min_row
    }

    /// Exact ordered sequence of `Structural` steps equivalent to this subtotal transaction
    /// in forward (`true`) or undo (`false`) direction — drives `CellShiftHost` shadow maps,
    /// `Peer`, `CollabOutbox`, `LockTable`, cursors, and watermark logs!
    pub fn structural_steps_for_phase(&self, forward: bool) -> Vec<Structural> {
        let mut steps = Vec::new();
        if forward {
            for &(lo, hi) in self.delete_intervals.iter().rev() {
                steps.push(Structural::DeleteRows {
                    at: lo,
                    n: hi - lo + 1,
                });
            }
            steps.extend(coalesce_reverse_insert_positions(&self.insert_positions));
        } else {
            let undo_dels = Self::undo_delete_intervals_for(&self.insert_positions);
            for &(lo, hi) in undo_dels.iter().rev() {
                steps.push(Structural::DeleteRows {
                    at: lo,
                    n: hi - lo + 1,
                });
            }
            let reinserts = Self::undo_reinsert_positions_for(&self.delete_intervals);
            steps.extend(coalesce_reverse_insert_positions(&reinserts));
        }
        steps
    }

    /// True if `(sheet, row)` falls on one of the newly inserted subtotal rows in post-commit
    /// coordinates (for host-side Undo LWW ownership checks).
    pub fn in_inserted_rows(&self, sheet: usize, row: u32) -> bool {
        if sheet != self.sheet || self.insert_positions.is_empty() {
            return false;
        }
        // At index i the final row is position[i] + i. Sorted insertion
        // positions give strictly increasing final rows, including ties.
        let (mut lo, mut hi) = (0, self.insert_positions.len());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            match (u64::from(self.insert_positions[mid]) + mid as u64).cmp(&u64::from(row)) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => return true,
            }
        }
        false
    }

    pub fn formula_guard_coords(&self, forward: bool) -> Vec<(usize, u32, u32)> {
        self.undo
            .formula_guards
            .iter()
            .map(|g| {
                if forward {
                    (g.sheet, g.before_row, g.before_col)
                } else {
                    (g.sheet, g.after_row, g.after_col)
                }
            })
            .collect()
    }

    pub fn wire_valid(&self) -> bool {
        let sheet_count = self.sheet_names.len();
        if self.sheet >= sheet_count
            || self.intent.sheet() != self.sheet
            || !self.intent.wire_valid()
            || !valid_sheet_name_table(&self.sheet_names)
            || !self.sheet_names.iter().any(|(i, _)| *i == self.sheet)
            || self.style_palette.len() > u16::MAX as usize + 1
            || self.is_empty()
        {
            return false;
        }
        if !self.delete_intervals.is_empty()
            && !valid_delete_intervals_non_empty(&self.delete_intervals)
        {
            return false;
        }
        if self.removed_rows != expand_intervals_count(&self.delete_intervals) {
            return false;
        }
        if self.insert_positions.len() > MAX_SUBTOTAL_INSERTIONS {
            return false;
        }
        let mut prev_pos: Option<u32> = None;
        for (i, &pos) in self.insert_positions.iter().enumerate() {
            if prev_pos.is_some_and(|p| pos < p) {
                return false;
            }
            if pos.checked_add(i as u32).is_none_or(|end| end >= MAX_ROWS) {
                return false;
            }
            prev_pos = Some(pos);
        }
        if self.written_cells.len() > MAX_STRUCTURAL_UNDO_CELLS {
            return false;
        }
        let mut seen_written = HashSet::with_capacity(self.written_cells.len());
        if !self.written_cells.iter().all(|c| {
            c.sheet == self.sheet
                && valid_point(c.row, c.col)
                && valid_shift_value(&c.value)
                && c.style_idx
                    .is_none_or(|i| (i as usize) < self.style_palette.len())
                && seen_written.insert((c.row, c.col))
        }) {
            return false;
        }
        if !valid_level_runs(&self.after_row_levels, MAX_ROWS) {
            return false;
        }
        if self
            .after_row_breaks
            .as_ref()
            .is_some_and(|b| b.len() > 65_536 || !b.iter().all(|&r| r < MAX_ROWS))
        {
            return false;
        }
        self.undo.wire_valid(sheet_count, self.style_palette.len())
    }

    pub fn can_install(&self, wb: &Workbook) -> bool {
        self.wire_valid()
            && wb.sheets.get(self.sheet).is_some()
            && self.sheet_names.len() == wb.sheets.len()
            && self
                .sheet_names
                .iter()
                .all(|(i, name)| wb.sheets.get(*i).is_some_and(|s| s.name == *name))
    }

    pub fn check_protection_and_conflicts(
        &self,
        wb: &Workbook,
        forward: bool,
    ) -> Result<(), String> {
        if !self.can_install(wb) {
            return Err("目标工作表结构已变更，无法执行分类汇总".into());
        }
        let sh = &wb.sheets[self.sheet];
        let region = self.intent.region();
        if forward {
            check_subtotal_region_conflicts(wb, self.sheet, region)?;
            if let Some(prot) = sh.protection.as_ref().filter(|p| p.sheet) {
                if !self.insert_positions.is_empty() && !prot.can(ProtOp::InsertRows) {
                    return Err("工作表已受保护，不允许插入行以执行分类汇总".into());
                }
                if !self.delete_intervals.is_empty() && !prot.can(ProtOp::DeleteRows) {
                    return Err("工作表已受保护，不允许删除原有分类汇总行".into());
                }
                if rect_has_any_locked_cell(wb, sh, region) {
                    return Err("分类汇总区域包含锁定单元格，无法执行".into());
                }
                if !self.delete_intervals.is_empty()
                    && crate::subtotal::row_intervals_have_any_locked_cell(
                        wb,
                        sh,
                        &self.delete_intervals,
                    )
                {
                    return Err("待删除的原有分类汇总行包含锁定单元格，无法执行".into());
                }
            }
            if !self.delete_intervals.is_empty() {
                crate::room_tx::validate_delete_row_intervals_on_workbook(
                    wb,
                    self.sheet,
                    &self.delete_intervals,
                )?;
            }
            if !self.insert_positions.is_empty() {
                let tx = CoordTransform::from_multi_insert(
                    self.sheet,
                    Axis::Row,
                    self.insert_positions.clone(),
                );
                if self.delete_intervals.is_empty() {
                    crate::subtotal::validate_subtotal_insert_positions(
                        wb,
                        self.sheet,
                        &self.insert_positions,
                    )
                    .map_err(|e| e.to_string())?;
                    tx.preflight(wb).map_err(|e| e.message().to_string())?;
                } else {
                    let mut check_wb = wb.clone();
                    crate::structural::delete_row_intervals_wb(
                        &mut check_wb,
                        self.sheet,
                        &self.delete_intervals,
                    );
                    crate::subtotal::validate_subtotal_insert_positions(
                        &check_wb,
                        self.sheet,
                        &self.insert_positions,
                    )
                    .map_err(|e| e.to_string())?;
                    tx.preflight(&check_wb).map_err(|e| e.message().to_string())?;
                }
            }
        } else {
            let undo_dels = Self::undo_delete_intervals_for(&self.insert_positions);
            let reinserts = Self::undo_reinsert_positions_for(&self.delete_intervals);
            if let Some(prot) = sh.protection.as_ref().filter(|p| p.sheet) {
                // Undo only takes back this subtotal's own rows, so it needs the same
                // permissions as Apply rather than the opposite ones.
                if !undo_dels.is_empty() && !prot.can(ProtOp::InsertRows) {
                    return Err("工作表已受保护，不允许撤销分类汇总插入的行".into());
                }
                if !reinserts.is_empty() && !prot.can(ProtOp::DeleteRows) {
                    return Err("工作表已受保护，不允许恢复被删除的分类汇总行".into());
                }
                // `matches` proves the inserted rows hold nothing but this subtotal. The lock
                // check therefore covers the user's own rows, as it did on Apply.
                let (r1, c1, r2, c2) = region;
                let end = r2
                    .saturating_sub(self.removed_rows as u32)
                    .saturating_add(self.insert_positions.len() as u32)
                    .saturating_add(1)
                    .min(MAX_ROWS);
                let mut top = r1;
                for (lo, hi) in undo_dels.iter().copied().chain([(end, end)]) {
                    let stop = lo.min(end);
                    if stop > top && rect_has_any_locked_cell(wb, sh, (top, c1, stop - 1, c2)) {
                        return Err("分类汇总区域包含锁定单元格，无法撤销".into());
                    }
                    top = top.max(hi.saturating_add(1));
                }
            }
            if !undo_dels.is_empty() {
                crate::room_tx::validate_row_removal_splits_nothing(wb, self.sheet, &undo_dels)?;
            }
            if !reinserts.is_empty() {
                let tx = CoordTransform::from_multi_insert(self.sheet, Axis::Row, reinserts.clone());
                if undo_dels.is_empty() {
                    crate::subtotal::validate_subtotal_insert_positions(
                        wb,
                        self.sheet,
                        &reinserts,
                    )
                    .map_err(|e| e.to_string())?;
                    tx.preflight(wb).map_err(|e| e.message().to_string())?;
                } else {
                    let mut check_wb = wb.clone();
                    crate::structural::delete_row_intervals_wb(
                        &mut check_wb,
                        self.sheet,
                        &undo_dels,
                    );
                    crate::subtotal::validate_subtotal_insert_positions(
                        &check_wb,
                        self.sheet,
                        &reinserts,
                    )
                    .map_err(|e| e.to_string())?;
                    tx.preflight(&check_wb).map_err(|e| e.message().to_string())?;
                }
            }
        }
        Ok(())
    }

    /// Compare what the original transaction removed, not just what
    /// re-running the command today would insert. Deltas are sorted by
    /// sheet and cell when prepared. Palette indices are local to a patch.
    fn deleted_inputs_match(&self, fresh: &Self) -> bool {
        if self.delete_intervals.is_empty() { return true; }
        let discarded = |cell: &&PortableAxisCell| {
            cell.sheet == self.sheet && self.deletes_row(cell.row)
        };
        let mut expected = self.undo.restored_cells.iter().filter(discarded);
        let mut live = fresh.undo.restored_cells.iter().filter(discarded);
        loop {
            match (expected.next(), live.next()) {
                (None, None) => return true,
                (Some(a), Some(b)) if (a.row, a.col) == (b.row, b.col)
                    && a.value.formula == b.value.formula
                    && (a.value.formula.is_some() || a.value.value == b.value.value)
                    && a.style_idx.and_then(|i| self.style_palette.get(i as usize))
                        == b.style_idx.and_then(|i| fresh.style_palette.get(i as usize)) => {}
                _ => return false,
            }
        }
    }

    fn deletes_row(&self, r: u32) -> bool {
        let i = self.delete_intervals.partition_point(|&(_, hi)| hi < r);
        self.delete_intervals.get(i).is_some_and(|&(lo, _)| lo <= r)
    }

    fn forward_plan_matches(&self, fresh: &Self, wb: &Workbook) -> bool {
        if fresh.delete_intervals != self.delete_intervals
            || fresh.insert_positions != self.insert_positions
            || fresh.after_row_levels != self.after_row_levels
            || fresh.after_row_breaks != self.after_row_breaks
            || fresh.written_cells.len() != self.written_cells.len()
            || !self.deleted_inputs_match(fresh)
            || (!self.delete_intervals.is_empty()
                && !deletion_attributes_match(&wb.sheets[self.sheet], self.sheet, Some(&self.undo),
                                              |r, _| self.deletes_row(r)))
        {
            return false;
        }
        fresh.written_cells.iter().zip(&self.written_cells).all(|(a, b)| {
            a.sheet == b.sheet
                && a.row == b.row
                && a.col == b.col
                && a.changes_input == b.changes_input
                && a.value == b.value
                && a.style_idx.and_then(|i| fresh.style_palette.get(i as usize))
                    == b.style_idx.and_then(|i| self.style_palette.get(i as usize))
        })
    }

    pub fn matches(&self, wb: &Workbook, forward: bool) -> bool {
        if self.check_protection_and_conflicts(wb, forward).is_err() {
            return false;
        }
        if !self
            .undo
            .formula_guards
            .iter()
            .all(|g| g.matches(wb, forward))
        {
            return false;
        }
        if !forward && !self.undo.post_op_meta_matches(wb, self.sheet) {
            return false;
        }
        let sh = &wb.sheets[self.sheet];
        if forward {
            // Verify re-planning `self.intent` on live `wb` produces identical structural steps & written cells.
            let Ok(fresh) = Self::prepare(wb, &self.intent) else {
                return false;
            };
            self.forward_plan_matches(&fresh, wb)
        } else {
            // Undo CAS: verify every inserted subtotal row still contains ONLY our `written_cells`
            // (so deleting those rows never wipes a collaborator's edits inside a subtotal row!).
            let undo_dels = Self::undo_delete_intervals_for(&self.insert_positions);
            if undo_dels.is_empty() {
                return true;
            }
            // Wire order is independent of row order. Index references, never
            // clone the authored inputs or re-scan foreign groups for each band.
            let mut cells: Vec<_> = self.written_cells.iter().collect();
            #[cfg(test)]
            m5p2b_history::EXPECTED.with(|v| v.set(v.get() + cells.len()));
            cells.sort_by_key(|c| c.row);
            let mut rest = cells.as_slice();
            for &(lo, hi) in &undo_dels {
                let start = rest.partition_point(|c| c.row < lo);
                let end = rest.partition_point(|c| c.row <= hi);
                if !slice_cells_match_expected(
                    wb,
                    sh,
                    self.sheet,
                    (lo, 0, hi, MAX_COLS - 1),
                    rest[start..end].iter().copied(),
                    &self.style_palette,
                ) {
                    return false;
                }
                rest = &rest[end..];
            }
            let inserted = |r| self.in_inserted_rows(self.sheet, r);
            !sh.notes.keys().any(|k| inserted(k.row))
                && !sh.threads.keys().any(|k| inserted(k.row))
                && !sh.rich.keys().any(|&(r, _)| inserted(r))
                && !sh.hyperlinks.keys().any(|&(r, _)| inserted(r))
        }
    }

    pub fn matches_replica(&self, wb: &Workbook, forward: bool) -> bool {
        self.matches(wb, forward)
    }

    pub fn canonical_forward(&self, wb: &Workbook) -> Option<Self> {
        if self.check_protection_and_conflicts(wb, true).is_err() {
            return None;
        }
        if !self.undo.formula_guards.iter().all(|g| g.matches(wb, true)) {
            return None;
        }
        let fresh = Self::prepare(wb, &self.intent).ok()?;
        self.forward_plan_matches(&fresh, wb).then_some(fresh)
    }

    pub fn apply(&self, wb: &mut Workbook, forward: bool) -> bool {
        self.matches(wb, forward) && self.apply_committed(wb, forward)
    }

    pub fn apply_committed(&self, wb: &mut Workbook, forward: bool) -> bool {
        if !self.can_install(wb) {
            return false;
        }
        if forward {
            if !self.delete_intervals.is_empty() {
                crate::structural::delete_row_intervals_wb(wb, self.sheet, &self.delete_intervals);
            }
            if !self.insert_positions.is_empty() {
                crate::structural::insert_subtotal_rows(wb, self.sheet, &self.insert_positions);
            }
            let palette_ids: Vec<u16> = self
                .style_palette
                .iter()
                .map(|(s, e)| {
                    wb.styles
                        .intern_with_ext(s.clone(), e.theme, e.pattern.clone(), e.quote)
                })
                .collect();
            let sh = &mut wb.sheets[self.sheet];
            for c in &self.written_cells {
                if c.changes_input {
                    let cell = c.value.to_cell();
                    if cell.is_blank() {
                        sh.remove(c.row, c.col);
                    } else {
                        sh.set(c.row, c.col, cell);
                    }
                }
                if let Some(pidx) = c.style_idx
                    && let Some(&sid) = palette_ids.get(pidx as usize)
                {
                    sh.set_style(c.row, c.col, sid);
                }
            }
            if apply_level_runs(&mut sh.row_levels, &self.after_row_levels) {
                sh.layout_dirty = true;
            }
            if let Some(breaks) = &self.after_row_breaks {
                sh.page.row_breaks.clone_from(breaks);
                sh.page_dirty = true;
            }
            sh.edited = true;
            sh.layout_dirty = true;
            sh.bump_display_style_revision();
            wb.dirty = true;
            true
        } else {
            let undo_dels = Self::undo_delete_intervals_for(&self.insert_positions);
            let reinserts = Self::undo_reinsert_positions_for(&self.delete_intervals);
            if !undo_dels.is_empty() {
                crate::structural::delete_row_intervals_wb(wb, self.sheet, &undo_dels);
            }
            if !reinserts.is_empty() {
                crate::structural::insert_subtotal_rows(wb, self.sheet, &reinserts);
            }
            self.undo.apply(wb, self.sheet, &self.style_palette);
            wb.dirty = true;
            true
        }
    }

    pub fn cell_op_count_for_phase(&self, forward: bool) -> usize {
        if forward {
            self.written_cells.iter().filter(|c| c.changes_input).count()
        } else {
            self.undo.undo_cell_op_count()
        }
    }

    pub fn cell_ops(&self, site: u32, first_ts: u64, phase: CellShiftPhase) -> Vec<Op> {
        if phase == CellShiftPhase::Undo {
            self.undo.undo_cell_ops(site, first_ts)
        } else {
            let mut ops = Vec::with_capacity(self.cell_op_count_for_phase(true));
            let mut ts = first_ts;
            for c in &self.written_cells {
                if !c.changes_input {
                    continue;
                }
                ops.push(Op {
                    site,
                    sheet: c.sheet,
                    row: c.row,
                    col: c.col,
                    ts,
                    value: c.value.value.clone(),
                    formula: c.value.formula.as_deref().map(Arc::from),
                });
                ts = ts.saturating_add(1);
            }
            ops
        }
    }

    pub fn style_palette(&self) -> &[(CellStyle, StyleExtras)] {
        &self.style_palette
    }

    pub fn phase_cells(&self, forward: bool) -> &[PortableAxisCell] {
        if forward {
            &self.written_cells
        } else {
            &self.undo.restored_cells
        }
    }

    pub fn style_changes(&self, forward: bool) -> Vec<(usize, u32, u32, Option<CellStyle>)> {
        if forward {
            self.written_cells
                .iter()
                .filter_map(|c| {
                    let pidx = c.style_idx?;
                    let (st, _) = self.style_palette.get(pidx as usize)?;
                    Some((c.sheet, c.row, c.col, Some(st.clone())))
                })
                .collect()
        } else {
            self.undo.undo_style_changes(&self.style_palette)
        }
    }

    pub fn axis_style_changes(&self, forward: bool) -> Option<AxisStylePatch> {
        if forward {
            None
        } else {
            self.undo.undo_axis_style_changes(&self.style_palette)
        }
    }

    pub fn axis_style_span_changes(
        &self,
        forward: bool,
    ) -> Option<crate::sync::AxisStyleSpanPatch> {
        if forward {
            None
        } else {
            self.undo.undo_axis_style_span_changes(&self.style_palette)
        }
    }

    pub fn merge_changes(&self, forward: bool) -> Vec<(usize, u32, u32, u32, u32, bool)> {
        if forward {
            Vec::new()
        } else {
            self.undo
                .merge_deltas
                .iter()
                .map(|&((r1, c1, r2, c2), on)| (self.sheet, r1, c1, r2, c2, on))
                .collect()
        }
    }

    pub fn comment_changes(
        &self,
        forward: bool,
    ) -> (
        Vec<(usize, u32, u32, Option<Note>)>,
        Vec<(usize, u32, u32, Option<ThreadedComment>)>,
    ) {
        if forward {
            (Vec::new(), Vec::new())
        } else {
            let notes = self
                .undo
                .notes
                .iter()
                .map(|&((r, c), ref n)| (self.sheet, r, c, n.clone()))
                .collect();
            let threads = self
                .undo
                .threads
                .iter()
                .map(|&((r, c), ref t)| (self.sheet, r, c, t.clone()))
                .collect();
            (notes, threads)
        }
    }
}

pub(crate) fn check_subtotal_region_conflicts(
    wb: &Workbook,
    sheet: usize,
    region: Rect,
) -> Result<(), String> {
    let sh = wb
        .sheets
        .get(sheet)
        .ok_or_else(|| "目标工作表不存在".to_string())?;
    let pivot_overlap = wb
        .pivots
        .iter()
        .any(|p| p.target_sheet == sheet && rects_overlap(p.rect, region))
        || wb
            .external_pivots
            .iter()
            .any(|p| p.sheet_id == sh.identity && rects_overlap(p.rect, region));
    if pivot_overlap {
        return Err("不能在数据透视表区域内执行分类汇总".into());
    }
    if sh.tables.iter().any(|t| rects_overlap(t.range, region)) {
        return Err("不能在超级表（列表对象）区域内执行分类汇总，请先转换为普通区域".into());
    }
    if sh.arrays.iter().any(|&(_, ar)| rects_overlap(ar, region)) {
        return Err("分类汇总区域包含数组公式，无法执行".into());
    }
    if sh.merges.iter().any(|&m| rects_overlap(m, region)) {
        return Err("分类汇总区域包含合并单元格，请先取消合并后再执行".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Cell, Value};
    use crate::protection::{ProtectedRange, SheetProtection};
    use crate::room_tx::RoomTxPatch;
    use crate::sync::{
        BaselineBook, CellShiftPhase, Msg, Peer, decode_msg_compact, encode_msg_compact,
    };
    use crate::tx::{TxIntent, TxPatch, WorkbookTx};

    fn num(v: f64) -> Cell {
        Cell {
            value: Value::Number(v),
            formula: None,
        }
    }

    fn text(s: &str) -> Cell {
        Cell {
            value: Value::Text(s.into()),
            formula: None,
        }
    }

    fn formula(f: &str) -> Cell {
        Cell {
            value: Value::Empty,
            formula: Some(Arc::from(f)),
        }
    }

    fn make_rich_axis_wb() -> Workbook {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Data".into();
        let mut bold = CellStyle::default();
        bold.bold = true;
        let bold_sid = wb.styles.intern(bold);
        let mut yellow = CellStyle::default();
        yellow.fill = Some([255, 255, 0]);
        let yellow_sid = wb.styles.intern(yellow);

        {
            let sh = &mut wb.sheets[0];
            sh.set(0, 0, text("Item"));
            sh.set(0, 1, text("Val"));
            sh.set(0, 2, text("Calc"));
            sh.set(1, 0, text("R1"));
            sh.set(1, 1, num(10.0));
            sh.set(1, 2, formula("=B2*2"));
            sh.set(2, 0, text("R2"));
            sh.set(2, 1, num(20.0));
            sh.set(2, 2, formula("=B3*2"));
            sh.set(3, 0, text("R3"));
            sh.set(3, 1, num(30.0));
            sh.set(3, 2, formula("=B2+B3+B4")); // references deleted row 2 (B3) -> becomes #REF! on DeleteRows(2, 1)!
            sh.set(4, 0, text("Sum"));
            sh.set(4, 1, formula("=SUM(B2:B4)"));

            // Matching explicit style on row 1 and row 2 (tests inherited-style CAS on DeleteRows(2, 1)!).
            sh.set_style(1, 0, bold_sid);
            sh.set_style(2, 0, bold_sid);
            sh.set_style(2, 1, yellow_sid);
            // Blank cell on row 2 col 4 with same style as row 1 col 4 (pure style-only inherited match!).
            sh.set_style(1, 4, yellow_sid);
            sh.set_style(2, 4, yellow_sid);

            sh.merges.push((2, 5, 2, 6));
            sh.rows.set(2, 34.0);
            sh.cols.set(1, 110.0);
            sh.hidden_rows_user.insert(2);
            sh.row_levels.insert(2, 1);
            sh.notes.insert(
                CellRef::new(2, 0),
                Note {
                    r: 2,
                    c: 0,
                    author: "Alice".into(),
                    text: "Row2 note".into(),
                },
            );
            sh.hyperlinks.insert(
                (2, 1),
                Hyperlink {
                    target: "https://example.com/r2".into(),
                    location: String::new(),
                    tooltip: String::new(),
                    external: true,
                    span: (0, 0),
                    attributes: Vec::new(),
                },
            );
            let mut run = RichRun::plain("R2");
            run.bold = true;
            sh.rich.insert((2, 0), vec![run]);
        }

        let mut summary = Sheet::new("Summary");
        summary.set(0, 0, formula("=Data!B3+Data!B4"));
        summary.set(1, 0, formula("=SUM(Data!B2:Data!B4)"));
        wb.sheets.push(summary);
        crate::formula::recalc_all(&mut wb);
        wb
    }

    #[test]
    fn b3_axis_structural_insert_delete_row_col_roundtrip_undo_redo_and_cas() {
        for op in [
            Structural::InsertRows { at: 2, n: 2 },
            Structural::DeleteRows { at: 2, n: 1 },
            Structural::InsertCols { at: 1, n: 2 },
            Structural::DeleteCols { at: 1, n: 1 },
        ] {
            let before = make_rich_axis_wb();
            let patch = AxisStructuralPatch::prepare(&before, 0, op.clone())
                .unwrap_or_else(|e| panic!("prepare failed for {op:?}: {e}"));
            assert!(patch.wire_valid(), "wire_valid failed for {op:?}");
            assert!(patch.can_install(&before));
            assert!(patch.matches(&before, true));

            // RoomTxPatch + TxPatch JSON roundtrip + Msg compact v3 wire roundtrip.
            let room_patch = RoomTxPatch::AxisStructural(patch.clone());
            assert!(room_patch.needs_peer_eq_gen6());
            let room_json = serde_json::to_string(&room_patch).unwrap();
            let room_dec: RoomTxPatch = serde_json::from_str(&room_json).unwrap();
            assert_eq!(room_dec, room_patch);

            let tx_patch = TxPatch::from_axis_structural(patch.clone());
            let tx_json = serde_json::to_string(&tx_patch).unwrap();
            let tx_dec: TxPatch = serde_json::from_str(&tx_json).unwrap();
            assert_eq!(tx_dec, tx_patch);

            for phase in [CellShiftPhase::Forward, CellShiftPhase::Undo, CellShiftPhase::Redo] {
                let msg = Msg::RoomTxCommitted {
                    id: 7,
                    site: 2,
                    phase,
                    first_ts: 100,
                    seq: 10,
                    patch: Arc::new(room_patch.clone()),
                };
                assert!(msg.is_within_limits());
                let wire = encode_msg_compact(&msg);
                let decoded = decode_msg_compact(&wire).expect("decode_msg_compact");
                assert!(decoded.is_within_limits());
            }

            // Host and replica apply Forward via WorkbookTx and apply_committed.
            let mut host = before.clone();
            let mut replica = before.clone();
            let canon = patch.canonical_forward(&host).expect("canonical_forward");
            let commit = WorkbookTx::execute(
                &mut host,
                TxIntent::from_axis_structural_patch(Arc::new(canon.clone()), true),
                (0, 0, 0),
            )
            .expect("WorkbookTx forward");
            assert!(commit.effects.structural);
            assert!(commit.effects.coord_changed);
            assert_eq!(commit.effects.recalc, crate::tx::RecalcScope::Full);
            assert!(canon.apply_committed(&mut replica, true));
            assert_eq!(host.sheets[0].merges, replica.sheets[0].merges);
            assert_eq!(
                host.sheets[1].get(0, 0).and_then(|c| c.formula.clone()),
                replica.sheets[1].get(0, 0).and_then(|c| c.formula.clone())
            );

            // Verify DeleteRows turned Data!C4 (=B2+B3+B4) and Summary!A1 into #REF! before Undo!
            if matches!(op, Structural::DeleteRows { at: 2, n: 1 }) {
                let f_data = host.sheets[0].get(2, 2).and_then(|c| c.formula.clone());
                assert!(
                    f_data.as_deref().is_some_and(|s| s.contains("#REF!")),
                    "expected #REF! in surviving formula after DeleteRows, got {f_data:?}"
                );
                // CAS: if a peer overwrites the #REF! formula, Undo MUST be rejected!
                let mut tampered = host.clone();
                tampered.sheets[0].set(2, 2, formula("=999"));
                assert!(!canon.matches(&tampered, false));
                assert!(!canon.formula_guard_coords(false).is_empty());
                assert!(canon.cell_op_count_for_phase(false) >= 3);
                assert_eq!(
                    canon.cell_ops(2, 500, CellShiftPhase::Undo).len(),
                    canon.cell_op_count_for_phase(false)
                );
                assert!(!canon.merge_changes(false).is_empty());
                assert!(!canon.comment_changes(false).0.is_empty());
            }
            if matches!(op, Structural::InsertRows { at: 2, n: 2 }) {
                assert!(canon.in_inserted_slice(0, 2, 0));
                assert!(canon.in_inserted_slice(0, 3, 5));
                assert!(!canon.in_inserted_slice(0, 4, 0));
                // CAS: writing a cell or note inside the inserted row blocks Undo!
                let mut edited_cell = host.clone();
                edited_cell.sheets[0].set(2, 0, text("PeerEdit"));
                assert!(!canon.matches(&edited_cell, false));
                let mut edited_note = host.clone();
                edited_note.sheets[0].notes.insert(
                    CellRef::new(3, 1),
                    Note {
                        r: 3,
                        c: 1,
                        author: "Bob".into(),
                        text: "PeerNote".into(),
                    },
                );
                assert!(!canon.matches(&edited_note, false));
            }

            // Undo on host & replica -> exact restoration of all authored values, formulas, styles, metadata!
            assert!(canon.matches(&host, false), "Undo CAS failed for {op:?}");
            assert!(canon.apply(&mut host, false), "Host undo failed for {op:?}");
            assert!(canon.apply(&mut replica, false), "Replica undo failed for {op:?}");

            assert_eq!(host.sheets[0].get(2, 0), before.sheets[0].get(2, 0));
            assert_eq!(host.sheets[0].get(2, 1), before.sheets[0].get(2, 1));
            assert_eq!(
                host.sheets[0].get(3, 2).and_then(|c| c.formula.clone()),
                before.sheets[0].get(3, 2).and_then(|c| c.formula.clone())
            );
            assert_eq!(
                host.sheets[1].get(0, 0).and_then(|c| c.formula.clone()),
                before.sheets[1].get(0, 0).and_then(|c| c.formula.clone())
            );
            assert_eq!(
                host.styles.get(host.sheets[0].style_of(2, 1)),
                before.styles.get(before.sheets[0].style_of(2, 1))
            );
            assert_eq!(
                host.styles.get(host.sheets[0].style_of(2, 4)),
                before.styles.get(before.sheets[0].style_of(2, 4))
            );
            assert_eq!(host.sheets[0].merges, before.sheets[0].merges);
            assert_eq!(host.sheets[0].notes, before.sheets[0].notes);
            assert_eq!(host.sheets[0].hyperlinks, before.sheets[0].hyperlinks);
            assert_eq!(host.sheets[0].rich, before.sheets[0].rich);
            assert_eq!(host.sheets[0].hidden_rows_user, before.sheets[0].hidden_rows_user);
            assert_eq!(host.sheets[0].row_levels, before.sheets[0].row_levels);
            assert_eq!(host.sheets[0].rows.size(2), before.sheets[0].rows.size(2));
            assert_eq!(host.sheets[0].cols.size(1), before.sheets[0].cols.size(1));

            // Forward/Redo CAS check on DeleteRows: mutating deleted row blocks Redo!
            if matches!(op, Structural::DeleteRows { at: 2, n: 1 }) {
                let mut mutated = host.clone();
                mutated.sheets[0].set(2, 1, num(999.0));
                assert!(!canon.matches(&mutated, true));
            }

            // Redo succeeds and converges cleanly!
            assert!(canon.matches(&host, true), "Redo CAS failed for {op:?}");
            assert!(canon.apply(&mut host, true));
            assert!(canon.apply(&mut replica, true));
            assert_eq!(
                host.sheets[1].get(0, 0).and_then(|c| c.formula.clone()),
                replica.sheets[1].get(0, 0).and_then(|c| c.formula.clone())
            );
        }
    }

    #[test]
    fn b3_axis_structural_protection_conflicts_and_wire_limit() {
        let mut wb = make_rich_axis_wb();
        // Sheet protection blocks InsertRows / DeleteRows / InsertCols / DeleteCols unless permitted.
        let mut prot = SheetProtection::default();
        prot.sheet = true;
        wb.sheets[0].protection = Some(prot.clone());
        assert!(AxisStructuralPatch::prepare(&wb, 0, Structural::InsertRows { at: 1, n: 1 }).is_err());
        assert!(AxisStructuralPatch::prepare(&wb, 0, Structural::DeleteRows { at: 1, n: 1 }).is_err());
        assert!(AxisStructuralPatch::prepare(&wb, 0, Structural::InsertCols { at: 1, n: 1 }).is_err());
        assert!(AxisStructuralPatch::prepare(&wb, 0, Structural::DeleteCols { at: 1, n: 1 }).is_err());

        prot.perms.insert_rows = true;
        wb.sheets[0].protection = Some(prot);
        let ins = AxisStructuralPatch::prepare(&wb, 0, Structural::InsertRows { at: 1, n: 1 })
            .expect("InsertRows allowed by ProtOp::InsertRows");
        // Undo of InsertRows requires ProtOp::DeleteRows!
        assert!(ins.check_protection_and_conflicts(&wb, false).is_err());
        wb.sheets[0].protection = None;

        // CSE array partial slice blocks DeleteRows / DeleteCols.
        wb.sheets[0].arrays.push((CellRef::new(1, 0), (1, 0, 3, 1)));
        assert!(AxisStructuralPatch::prepare(&wb, 0, Structural::DeleteRows { at: 2, n: 1 }).is_err());
        assert!(AxisStructuralPatch::prepare(&wb, 0, Structural::DeleteCols { at: 1, n: 1 }).is_err());
        wb.sheets[0].arrays.clear();

        // Wire validation rejects malformed patches.
        let mut bad = AxisStructuralPatch::prepare(&wb, 0, Structural::InsertRows { at: 1, n: 1 }).unwrap();
        bad.op = Structural::InsertRows { at: 1, n: 0 };
        assert!(!bad.wire_valid());
        bad.op = Structural::InsertRows { at: MAX_ROWS, n: 1 };
        assert!(!bad.wire_valid());

        assert!(AxisStructuralPatch::is_payload_too_large_error(
            AXIS_STRUCTURAL_PAYLOAD_TOO_LARGE_ERR
        ));
        assert!(!AxisStructuralPatch::is_payload_too_large_error("other"));
    }

    fn make_subtotal_wb() -> Workbook {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Sales".into();
        let mut tint = CellStyle::default();
        tint.fill = Some([230, 240, 255]);
        let tint_sid = wb.styles.intern(tint);
        {
            let sh = &mut wb.sheets[0];
            sh.set(0, 0, text("Region"));
            sh.set(0, 1, text("Product"));
            sh.set(0, 2, text("Amount"));
            sh.set(0, 3, text("NoteCol"));
            let rows = [
                ("East", "A", 10.0),
                ("East", "B", 20.0),
                ("West", "A", 30.0),
                ("West", "C", 40.0),
            ];
            for (i, (reg, prod, amt)) in rows.into_iter().enumerate() {
                let r = (i + 1) as u32;
                sh.set(r, 0, text(reg));
                sh.set(r, 1, text(prod));
                sh.set(r, 2, num(amt));
                // Style on extra column outside key/value cols to verify Undo CAS handles inherited styles!
                sh.set_style(r, 3, tint_sid);
            }
            sh.set(6, 0, text("After"));
            sh.set(6, 2, formula("=SUM(C2:C5)"));
        }
        let mut ref_sh = Sheet::new("Ref");
        ref_sh.set(0, 0, formula("=Sales!C7"));
        wb.sheets.push(ref_sh);
        crate::formula::recalc_all(&mut wb);
        wb
    }

    #[test]
    fn b3_subtotal_apply_replace_nested_remove_roundtrip_and_undo_redo() {
        let before = make_subtotal_wb();
        let intent_apply = SubtotalIntent::Apply {
            sheet: 0,
            region: (0, 0, 4, 2),
            key_col: 0,
            value_cols: vec![2],
            func: SubFn::Sum,
            opts: SubtotalOpts {
                replace_existing: false,
                page_break_between_groups: true,
                summary_below: true,
            },
        };
        let patch = SubtotalPatch::prepare(&before, &intent_apply).expect("prepare Apply");
        assert!(patch.wire_valid());
        assert_eq!(patch.report().groups, 2);
        assert_eq!(patch.report().rows, 3); // East 汇总, West 汇总, 总计
        assert_eq!(patch.removed_rows(), 0);
        assert!(patch.after_row_breaks.as_ref().is_some_and(|b| !b.is_empty()));

        // Wire roundtrip (RoomTxPatch, TxPatch, Msg::RoomTxCommitted v3).
        let room_patch = RoomTxPatch::Subtotal(patch.clone());
        assert!(room_patch.needs_peer_eq_gen6());
        let tx_patch = TxPatch::from_subtotal(patch.clone());
        assert_eq!(
            serde_json::from_str::<RoomTxPatch>(&serde_json::to_string(&room_patch).unwrap()).unwrap(),
            room_patch
        );
        assert_eq!(
            serde_json::from_str::<TxPatch>(&serde_json::to_string(&tx_patch).unwrap()).unwrap(),
            tx_patch
        );
        let msg = Msg::RoomTxCommitted {
            id: 11,
            site: 1,
            phase: CellShiftPhase::Forward,
            first_ts: 50,
            seq: 2,
            patch: Arc::new(room_patch.clone()),
        };
        assert!(msg.is_within_limits());
        let wire = encode_msg_compact(&msg);
        assert!(decode_msg_compact(&wire).unwrap().is_within_limits());

        // Host + Replica + Peer + BaselineBook parity across Forward -> Undo -> Redo!
        let mut host = before.clone();
        let mut replica = before.clone();
        let mut peer = Peer::new(1);
        peer.seed_workbook(&host);
        let mut baseline = BaselineBook::from_workbook(1, &host);
        let names: Vec<String> = host.sheets.iter().map(|s| s.name.clone()).collect();

        let canon = patch.canonical_forward(&host).expect("canonical_forward");
        let commit = WorkbookTx::execute(
            &mut host,
            TxIntent::from_subtotal_patch(Arc::new(canon.clone()), true),
            (0, 0, 0),
        )
        .expect("WorkbookTx apply subtotal patch");
        assert!(commit.effects.structural && commit.effects.coord_changed);
        assert!(canon.apply_committed(&mut replica, true));
        crate::formula::recalc_all(&mut host);
        crate::formula::recalc_all(&mut replica);

        for step in canon.structural_steps_for_phase(true) {
            peer.shift_structural_with_formulas(&names, 0, &step);
            baseline.shift_structural(0, &step);
        }
        for op in canon.cell_ops(1, 50, CellShiftPhase::Forward) {
            peer.apply(op);
        }
        // Check subtotal values & shifted cross-sheet formula!
        assert_eq!(host.sheets[0].value(3, 2), Value::Number(30.0)); // East 汇总
        assert_eq!(host.sheets[0].value(6, 2), Value::Number(70.0)); // West 汇总
        assert_eq!(host.sheets[0].value(7, 2), Value::Number(100.0)); // 总计
        assert_eq!(
            host.sheets[1].get(0, 0).and_then(|c| c.formula.clone()),
            Some(Arc::from("=Sales!C10"))
        );
        // Peer LWW state matches host on every subtotal row & shifted footer!
        assert_eq!(
            peer.cells.get(&(0, 7, 2)).and_then(|o| o.formula.clone()),
            Some(Arc::from("=SUBTOTAL(9,C2:C7)"))
        );
        assert_eq!(
            peer.cells.get(&(1, 0, 0)).and_then(|o| o.formula.clone()),
            Some(Arc::from("=Sales!C10"))
        );

        // Undo CAS rejects if a peer edits a subtotal cell or adds a note on an inserted subtotal row!
        let mut tampered = host.clone();
        tampered.sheets[0].set(3, 0, text("EditedByPeer"));
        assert!(!canon.matches(&tampered, false));
        assert!(canon.in_inserted_rows(0, 3));
        assert!(canon.in_inserted_rows(0, 7));
        assert!(!canon.in_inserted_rows(0, 1));

        // Undo restores exact pre-subtotal state (cells, row_levels, row_breaks, Ref!A1)!
        assert!(canon.matches(&host, false));
        assert!(canon.apply(&mut host, false));
        assert!(canon.apply(&mut replica, false));
        assert_eq!(host.sheets[0].row_levels, before.sheets[0].row_levels);
        assert_eq!(host.sheets[0].page.row_breaks, before.sheets[0].page.row_breaks);
        assert_eq!(
            host.sheets[1].get(0, 0).and_then(|c| c.formula.clone()),
            before.sheets[1].get(0, 0).and_then(|c| c.formula.clone())
        );

        // Redo, then Replace Existing (Sum -> Count), then Remove, undoing each step cleanly!
        assert!(canon.apply(&mut host, true));
        let replace_intent = SubtotalIntent::Apply {
            sheet: 0,
            region: (0, 0, 7, 2),
            key_col: 0,
            value_cols: vec![2],
            func: SubFn::Count,
            opts: SubtotalOpts {
                replace_existing: true,
                page_break_between_groups: false,
                summary_below: true,
            },
        };
        let rep_patch = SubtotalPatch::prepare(&host, &replace_intent).expect("prepare replace");
        assert_eq!(rep_patch.removed_rows(), 3);
        assert_eq!(rep_patch.report().groups, 2);
        let pre_replace = host.clone();
        assert!(rep_patch.apply(&mut host, true));
        crate::formula::recalc_all(&mut host);
        assert_eq!(host.sheets[0].value(3, 2), Value::Number(2.0)); // Count of East rows
        assert!(rep_patch.matches(&host, false));
        assert!(rep_patch.apply(&mut host, false));
        assert_eq!(
            host.sheets[0].get(3, 2).and_then(|c| c.formula.clone()),
            pre_replace.sheets[0].get(3, 2).and_then(|c| c.formula.clone())
        );

        // Remove subtotal + Undo back to subtotaled state!
        let remove_intent = SubtotalIntent::Remove {
            sheet: 0,
            region: (0, 0, 7, 2),
        };
        let rm_patch = SubtotalPatch::prepare(&host, &remove_intent).expect("prepare Remove");
        assert_eq!(rm_patch.removed_rows(), 3);
        assert!(rm_patch.cell_op_count_for_phase(false) >= 6);
        // Verify Msg::RoomTxCommitted with Undo phase passes is_within_limits!
        let rm_undo_msg = Msg::RoomTxCommitted {
            id: 12,
            site: 1,
            phase: CellShiftPhase::Undo,
            first_ts: 200,
            seq: 3,
            patch: Arc::new(RoomTxPatch::Subtotal(rm_patch.clone())),
        };
        assert!(rm_undo_msg.is_within_limits());
        assert!(rm_patch.apply(&mut host, true));
        assert!(host.sheets[0].row_levels.is_empty());
        assert_eq!(host.sheets[0].value(6, 0), Value::Text("After".into()));
        assert!(rm_patch.matches(&host, false));
        assert!(rm_patch.apply(&mut host, false));
        assert_eq!(host.sheets[0].value(7, 0), Value::Text("总计".into()));

        // Offline WorkbookTx::execute_subtotal + 1-step Undo/Redo via UndoStack!
        let mut offline = before.clone();
        let mut undo = crate::undo::UndoStack::new();
        let (off_commit, off_rep, off_rm) =
            WorkbookTx::execute_subtotal(&mut offline, intent_apply, None, (0, 0, 0))
                .expect("offline execute_subtotal");
        assert_eq!(off_rep.groups, 2);
        assert_eq!(off_rm, 0);
        undo.push_tx(off_commit);
        assert!(undo.undo_workbook(&mut offline, |_, _, _, _| true).is_some());
        assert!(offline.sheets[0].row_levels.is_empty());
        assert_eq!(offline.sheets[0].value(6, 0), Value::Text("After".into()));
        assert!(undo.redo_workbook(&mut offline, |_, _, _, _| true).is_some());
        assert_eq!(offline.sheets[0].value(7, 0), Value::Text("总计".into()));
    }

    #[test]
    fn subtotal_on_protected_sheet_can_be_undone_with_the_permissions_that_applied_it() {
        use crate::protection::{ProtectedRange, SheetProtection};
        let mut wb = Workbook::new_blank();
        for (r, (k, v)) in [("K", 0.), ("a", 1.), ("a", 2.), ("b", 3.)].into_iter().enumerate() {
            let sh = &mut wb.sheets[0];
            sh.set(r as u32, 0, Cell { value: Value::Text(k.into()), formula: None });
            sh.set(r as u32, 1, Cell { value: Value::Number(v), formula: None });
        }
        // Only A1:B4 is open for editing. Columns C:XFD of every row stay locked.
        let mut prot = SheetProtection::default();
        prot.perms.insert_rows = true;
        wb.sheets[0].protection = Some(prot);
        wb.sheets[0]
            .protected_ranges
            .push(ProtectedRange::new("Data", vec![(0, 0, 3, 1)], ""));
        let intent = SubtotalIntent::Apply {
            sheet: 0,
            region: (0, 0, 3, 1),
            key_col: 0,
            value_cols: vec![1],
            func: crate::subtotal::SubFn::Sum,
            opts: Default::default(),
        };

        // In a room.
        let patch = SubtotalPatch::prepare(&wb, &intent).expect("prepare on protected sheet");
        let mut room = wb.clone();
        assert!(patch.apply(&mut room, true));
        patch.check_protection_and_conflicts(&room, false).expect("undo must be allowed");
        let applied = room.clone();
        assert!(patch.apply(&mut room, false));
        assert_eq!(room.sheets[0].value(3, 1), Value::Number(3.));
        assert_eq!(room.sheets[0].value(4, 1), Value::Empty);

        // Locking the user's own rows afterwards still blocks the undo.
        let mut relocked = applied.clone();
        relocked.sheets[0].protected_ranges.clear();
        assert!(patch.check_protection_and_conflicts(&relocked, false).is_err());
        // So does another member's text on a subtotal row, even outside the region.
        let mut annotated = applied;
        annotated.sheets[0].set(3, 5, Cell { value: Value::Text("note".into()), formula: None });
        assert!(!patch.matches(&annotated, false));

        // Offline.
        let mut undo = crate::undo::UndoStack::new();
        let commit = crate::tx::WorkbookTx::execute(
            &mut wb,
            crate::tx::TxIntent::from_subtotal(intent),
            (0, 0, 0),
        )
        .expect("offline subtotal");
        undo.push_tx(commit);
        assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert_eq!(wb.sheets[0].value(3, 1), Value::Number(3.));
        assert!(undo.redo_workbook(&mut wb, |_, _, _, _| true).is_some());
    }

    #[test]
    fn b3_subtotal_protection_and_region_conflict_guards() {
        let mut wb = make_subtotal_wb();
        let apply = SubtotalIntent::Apply {
            sheet: 0,
            region: (0, 0, 4, 2),
            key_col: 0,
            value_cols: vec![2],
            func: SubFn::Sum,
            opts: SubtotalOpts::default(),
        };

        // 1. Merge conflict.
        wb.sheets[0].merges.push((1, 0, 1, 1));
        assert!(SubtotalPatch::prepare(&wb, &apply).is_err());
        assert!(WorkbookTx::preflight(&wb, &TxIntent::from_subtotal(apply.clone())).is_err());
        wb.sheets[0].merges.clear();

        // 2. CSE array conflict.
        wb.sheets[0].arrays.push((CellRef::new(1, 2), (1, 2, 2, 2)));
        assert!(SubtotalPatch::prepare(&wb, &apply).is_err());
        wb.sheets[0].arrays.clear();

        // 3. Excel Table conflict.
        wb.sheets[0].tables.push(crate::table::Table {
            name: "Table1".into(),
            display: "Table1".into(),
            range: (0, 0, 4, 2),
            columns: vec!["Region".into(), "Product".into(), "Amount".into()],
            column_ids: vec![1, 2, 3],
            header_row: true,
            totals_row: false,
            style_name: "TableStyleMedium2".into(),
            totals_fns: Vec::new(),
            calculated_columns: Default::default(),
            filter: None,
        });
        assert!(SubtotalPatch::prepare(&wb, &apply).is_err());
        wb.sheets[0].tables.clear();

        // 4. Sheet protection: InsertRows required AND unlocked cells or open protected_range required!
        let mut prot = SheetProtection::default();
        prot.sheet = true;
        wb.sheets[0].protection = Some(prot.clone());
        assert!(SubtotalPatch::prepare(&wb, &apply).is_err());
        prot.perms.insert_rows = true;
        wb.sheets[0].protection = Some(prot.clone());
        // Still blocked because cells default to locked=true!
        assert!(SubtotalPatch::prepare(&wb, &apply).is_err());
        // Adding passwordless ProtectedRange covering region unlocks it!
        wb.sheets[0]
            .protected_ranges
            .push(ProtectedRange::new("OpenSales", vec![(0, 0, 4, 2)], ""));
        assert!(SubtotalPatch::prepare(&wb, &apply).is_ok());
        wb.sheets[0].protection = None;
        wb.sheets[0].protected_ranges.clear();

        // 5. Nothing-to-remove rejection & wire_valid rejection.
        let rm = SubtotalIntent::Remove {
            sheet: 0,
            region: (0, 0, 4, 2),
        };
        assert!(SubtotalPatch::prepare(&wb, &rm).is_err());
        let bad_intent = SubtotalIntent::Apply {
            sheet: 0,
            region: (0, 0, 0, 2), // header-only (no data rows)
            key_col: 0,
            value_cols: vec![2],
            func: SubFn::Sum,
            opts: SubtotalOpts::default(),
        };
        assert!(!bad_intent.wire_valid());
        assert!(SubtotalPatch::prepare(&wb, &bad_intent).is_err());
        assert!(SubtotalPatch::is_payload_too_large_error(
            SUBTOTAL_PAYLOAD_TOO_LARGE_ERR
        ));
    }

    fn assert_direct_matches_reference(wb: &Workbook, sheet: usize, op: Structural, ctx: &str) {
        let direct = AxisStructuralPatch::prepare(wb, sheet, op.clone());
        let reference = AxisStructuralPatch::prepare_reference_for_test(wb, sheet, op.clone());
        match (direct, reference) {
            (Ok(d), Ok(r)) => {
                let d_bytes = serde_json::to_vec(&d).expect("serialize direct");
                let r_bytes = serde_json::to_vec(&r).expect("serialize reference");
                if d_bytes != r_bytes {
                    assert_eq!(
                        d, r,
                        "[{ctx}] direct vs reference patch mismatch for {op:?}"
                    );
                    assert_eq!(
                        String::from_utf8_lossy(&d_bytes),
                        String::from_utf8_lossy(&r_bytes),
                        "[{ctx}] direct vs reference JSON bytes mismatch for {op:?}"
                    );
                }
                assert!(d.wire_valid(), "[{ctx}] direct patch not wire_valid for {op:?}");
            }
            (Err(de), Err(re)) => {
                assert_eq!(de, re, "[{ctx}] direct vs reference error mismatch for {op:?}");
            }
            (d, r) => {
                panic!("[{ctx}] direct vs reference outcome mismatch for {op:?}: direct={d:?}, ref={r:?}");
            }
        }
    }

    fn make_mega_parity_wb(with_pivot: bool) -> Workbook {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Data".into();
        let mut bold = CellStyle::default();
        bold.bold = true;
        let bold_sid = wb.styles.intern(bold);
        let mut yellow = CellStyle::default();
        yellow.fill = Some([255, 240, 128]);
        let yellow_sid = wb.styles.intern(yellow);
        let mut border = CellStyle::default();
        border.italic = true;
        let italic_sid = wb.styles.intern(border);

        {
            let sh = &mut wb.sheets[0];
            // Table spanning rows 1..=5, cols 0..=3 with calculated column (col 2) + template formula column (col 3)
            sh.set(1, 0, text("Key"));
            sh.set(1, 1, text("Amt"));
            sh.set(1, 2, text("Double"));
            sh.set(1, 3, text("Triple"));
            for r in 2..=5u32 {
                sh.set(r, 0, text(&format!("K{r}")));
                sh.set(r, 1, num((r * 10) as f64));
                sh.set(r, 2, formula("=[@Amt]*2"));
                sh.set(r, 3, formula(&format!("=B{}*3", r + 1)));
                sh.set_style(r, 2, yellow_sid);
                sh.set_style(r, 3, italic_sid);
            }
            // User-cleared blank inside calculated column on row 3 (tests DeleteRows inverse table-fill clearing!)
            sh.remove(3, 2);
            sh.set_style(3, 2, 0);

            let mut calc_cols = BTreeMap::new();
            calc_cols.insert("Double".to_string(), "[@Amt]*2".to_string());
            sh.tables.push(Table {
                name: "SalesTbl".into(),
                display: "SalesTbl".into(),
                range: (1, 0, 5, 3),
                columns: vec!["Key".into(), "Amt".into(), "Double".into(), "Triple".into()],
                column_ids: vec![1, 2, 3, 4],
                header_row: true,
                totals_row: false,
                style_name: "TableStyleMedium2".into(),
                totals_fns: Vec::new(),
                calculated_columns: calc_cols,
                filter: None,
            });

            // Explicit sid = 0 cell with col_styles and row_styles inheritance
            sh.col_styles.insert(4, bold_sid);
            sh.row_styles.insert(3, yellow_sid);
            sh.set_style(3, 4, 0);
            sh.set_style(4, 4, 0);

            // Uniform style page on col 7 across an entire 256-row page (rows 0..256)
            for r in 0..PAGE_ROWS {
                sh.set_style(r, 7, italic_sid);
            }

            // Formula edge cases on target sheet
            sh.set(8, 0, formula("=B4+1")); // #REF! on DeleteRows(3, 1)
            sh.set(8, 1, formula("=SUM(B3:B5)"));
            sh.set(8, 2, formula("=A1048576")); // #REF! overflow on InsertRows
            sh.set(8, 3, formula("=XFD1")); // #REF! overflow on InsertCols
            sh.set(8, 4, formula("=SUM(A1:A1048576)")); // bottom clamp on InsertRows
            sh.set(8, 5, formula("=SUM(A1:XFD1)")); // right clamp on InsertCols
            sh.set(8, 6, formula("=SUM(1:1048576)")); // whole-row clamp on InsertRows
            sh.set(9, 0, formula("=SUM(A:XFD)")); // whole-col clamp on InsertCols
            sh.set(9, 1, formula("=sum(a5)")); // lowercase non-canonical spelling
            sh.set(9, 2, formula("=A005+B004")); // leading-zero non-canonical spelling
            sh.set(9, 3, formula("=SUM(A10:A5)")); // reversed row range
            sh.set(9, 4, formula("=SUM(D1:B1)")); // reversed col range
            sh.set(9, 5, formula("=SUM(10:5)+SUM(D:B)")); // reversed whole-row & whole-col
            sh.set(9, 6, formula("=\"a1\"&\"A1048576\"&B5")); // string literals + ordinary ref
            sh.set(10, 0, formula("=B2*2")); // clean round-tripping formula
            // Trailing-`!` after `$`-prefixed refs and `:` range RHS (must not be skipped as bare sheet names!)
            sh.set(10, 1, formula("=$a5!B1"));
            sh.set(10, 2, formula("=$A1048576!B1"));
            sh.set(10, 3, formula("=$A3!B1"));
            sh.set(10, 4, formula("=$XFD1!B1"));
            sh.set(10, 5, formula("=$C1!B1"));
            sh.set(10, 6, formula("=A1:B1048576!C1"));
            sh.set(10, 8, formula("=A1:A3!C1"));
            sh.set(10, 9, formula("=A1:b2!C1"));
            sh.set(10, 10, formula("=A5:B2!C1"));
            sh.set(10, 11, formula("=A1:XFD1!C1"));
            sh.set(10, 12, formula("=A1:C1!D1"));
            sh.set(10, 13, formula("=A1:B002!C1"));
            sh.set(10, 14, formula("=SUM(A:C)+Data!B3+SUM(1:5)+Data!B5"));

            // Dynamic spill that will be split by InsertRows(12, 1)
            sh.set(11, 0, formula("=SEQUENCE(3)"));
            sh.set(12, 0, num(2.0));
            sh.set(13, 0, num(3.0));
            sh.declared_dynamic_formulas.insert(CellRef::new(11, 0));
            sh.spill_shapes.insert(CellRef::new(11, 0), (3, 1));
            sh.spilled.insert(CellRef::new(12, 0));
            sh.spilled.insert(CellRef::new(13, 0));

            // Merges, CF, DV, Notes, Threads, Rich, Hyperlinks, IgnoredErrors, Freeze, Page, Shapes, Anchors
            sh.merges.push((3, 5, 4, 6));
            sh.merges.push((15, 0, 16, 1));
            sh.cf.blocks.push(crate::cf::CfBlock {
                ranges: vec![(2, 1, 5, 1)],
                rules: vec![crate::cf::CfRule {
                    kind: crate::cf::CfKind::CellIs {
                        op: crate::cf::CfOp::Greater,
                        a: "B4".into(),
                        b: String::new(),
                        dxf: 0,
                    },
                    stop: false,
                    priority: 1,
                }],
                pivot: false,
            });
            let mut dv = DataValidation::default();
            dv.ranges = vec![(2, 1, 5, 1)];
            dv.kind = crate::dv::DvKind::Decimal;
            dv.f1 = "=B2".into();
            dv.f2 = "=B5".into();
            sh.dv.push(dv);
            sh.notes.insert(
                CellRef::new(3, 0),
                Note {
                    r: 3,
                    c: 0,
                    author: "Alice".into(),
                    text: "Delete note".into(),
                },
            );
            sh.threads.insert(
                CellRef::new(3, 1),
                ThreadedComment {
                    r: 3,
                    c: 1,
                    resolved: false,
                    entries: vec![crate::notes::ThreadEntry {
                        id: "t1".into(),
                        author: "Bob".into(),
                        timestamp: "2026-01-01T00:00:00Z".into(),
                        text: "Thread text".into(),
                    }],
                },
            );
            let mut rrun = RichRun::plain("Rich");
            rrun.bold = true;
            sh.rich.insert((3, 0), vec![rrun]);
            sh.hyperlinks.insert(
                (3, 1),
                Hyperlink {
                    target: String::new(),
                    location: "Data!B4".into(),
                    tooltip: "self".into(),
                    external: false,
                    span: (0, 0),
                    attributes: Vec::new(),
                },
            );
            sh.ignored_errors.insert((3, 2));
            sh.rows.set(3, 28.0);
            sh.cols.set(2, 120.0);
            sh.hidden_rows_user.insert(3);
            sh.row_levels.insert(3, 1);
            sh.col_levels.insert(2, 1);
            sh.freeze = Some((4, 2));
            sh.page.print_area = Some((1, 0, 10, 6));
            sh.page.row_breaks = vec![3, 7];
            sh.page.col_breaks = vec![2, 5];
            sh.protected_ranges.push(ProtectedRange::new("R1", vec![(2, 0, 5, 3)], ""));
            sh.sparklines.push(Sparkline {
                r: 3,
                c: 6,
                source_sheet: None,
                rect: (2, 1, 5, 1),
                ..Default::default()
            });
            let mut chart = crate::charts::Chart::default();
            chart.anchor = (2, 8, 10, 12);
            chart.series.push(crate::charts::Series {
                name: "S".into(),
                cat_ref: "Data!$A$2:$A$5".into(),
                val_ref: "Data!$B$2:$B$5".into(),
                ..Default::default()
            });
            sh.charts.push(chart);
            sh.textboxes.push(crate::textbox::TextBox {
                from: (1, 0, 2, 0),
                to: (3, 0, 4, 0),
                text: "box".into(),
                ..Default::default()
            });
            // ForeignAnchor and DisplayShape near MAX_ROWS - 1 (tests clamp parity!)
            sh.foreign_anchors.push(crate::textbox::ForeignAnchor {
                edit_as: crate::textbox::AnchorEditAs::TwoCell,
                is_one_cell: false,
                from: (1, 0, MAX_ROWS - 2, 0),
                to: Some((3, 0, MAX_ROWS - 1, 0)),
            });
            sh.display_shapes.push(crate::textbox::DisplayShape {
                name: "Line1".into(),
                kind: crate::textbox::ShapeKind::TextBox,
                edit_as: crate::textbox::AnchorEditAs::TwoCell,
                from: (1, 0, MAX_ROWS - 2, 0),
                to: (3, 0, MAX_ROWS - 1, 0),
                sub_rect: None,
                is_connector: true,
                flip_h: false,
                flip_v: false,
                head_arrow: false,
                tail_arrow: false,
                text: String::new(),
                size: 11.0,
                bold: false,
                italic: false,
                color: [0, 0, 0],
                fill: None,
                line: None,
                line_width_px: 1.0,
                align: 0,
            });
        }

        // Foreign sheet with spaces in name + cross-sheet formulas, links, chart, sparkline
        let mut s2 = Sheet::new("Sheet 1");
        s2.set(0, 0, formula("=Data!B4+Data!B5"));
        s2.set(1, 0, formula("='Data'!B4+SUM(Data!a1:a10)"));
        s2.set(2, 0, formula("=Data!A1048576"));
        s2.set(3, 0, formula("=Data!XFD1"));
        s2.set(4, 0, formula("=SUM(Data!A1:A1048576)"));
        s2.set(5, 0, formula("=Data!B2*2"));
        s2.hyperlinks.insert(
            (0, 1),
            Hyperlink {
                target: String::new(),
                location: "Data!B4".into(),
                tooltip: "cross".into(),
                external: false,
                span: (0, 0),
                attributes: Vec::new(),
            },
        );
        s2.sparklines.push(Sparkline {
            r: 0,
            c: 2,
            source_sheet: Some("Data".into()),
            rect: (2, 1, 5, 1),
            ..Default::default()
        });
        wb.sheets.push(s2);

        // Defined name & external source & pivot_shifts
        wb.names.push(("MyRange".into(), None, "Data!$A$2:$B$5".into()));
        wb.sources.push(crate::external::Source {
            name: "IntSrc".into(),
            kind: crate::external::Kind::Internal {
                sheet: "Data".into(),
                rect: (1, 0, 5, 1),
            },
            at: (20, 0),
            target_sheet: Some("Sheet 1".into()),
            rows: 5,
            cols: 2,
            csv_opts: None,
        });
        // Non-empty pivot_shifts even when wb.pivots is empty tests Gen 6/7 wire parity!
        wb.pivot_shifts.push(("Data".into(), 0, 10, 1, false));

        if with_pivot {
            let spec = crate::pivot_multi::PivotSpec2 {
                source: (1, 0, 5, 1),
                rows: Vec::new(),
                cols: Vec::new(),
                values: Vec::new(),
                filters: Vec::new(),
                layout: Default::default(),
            };
            let mut p = crate::pivot_engine::PivotTableModel::new(
                "Pivot1".into(),
                "Data".into(),
                Some(wb.sheets[0].identity),
                1,
                (10, 0),
                spec,
            );
            p.rect = (10, 0, 14, 2);
            wb.pivots.push(p);
        }

        wb
    }

    #[test]
    fn stage2_axis_structural_direct_prepare_bit_for_bit_parity_comprehensive() {
        let ops = [
            Structural::InsertRows { at: 3, n: 2 },
            Structural::InsertRows { at: 6, n: 1 }, // table bottom insert (r2 + 1)
            Structural::InsertRows { at: 12, n: 1 }, // splits dynamic spill
            Structural::DeleteRows { at: 3, n: 1 },
            Structural::DeleteRows { at: 2, n: 1 },
            Structural::DeleteRows { at: 2, n: 2 },
            Structural::InsertCols { at: 2, n: 2 },
            Structural::DeleteCols { at: 1, n: 1 },
            Structural::DeleteCols { at: 2, n: 1 },
            Structural::DeleteCols { at: 2, n: 2 },
        ];

        // 1. Rich workbook without PivotTableModel (tests pivot_shifts wire parity with empty wb.pivots)
        let wb_no_pivot = make_mega_parity_wb(false);
        for op in &ops {
            assert_direct_matches_reference(&wb_no_pivot, 0, op.clone(), "mega_no_pivot");
        }

        // 2. Rich workbook WITH PivotTableModel
        let wb_with_pivot = make_mega_parity_wb(true);
        for op in &ops {
            assert_direct_matches_reference(&wb_with_pivot, 0, op.clone(), "mega_with_pivot");
        }

        // 3. Active ordinary AutoFilter (direct path for InsertRows/DeleteRows/InsertCols; fallback for DeleteCols on filtered col)
        {
            let mut wb_af = make_mega_parity_wb(false);
            wb_af.sheets[0].tables.clear();
            let mut f = crate::sort_filter::Filter::new(1, 0, 5, 3);
            let mut allow = HashSet::new();
            allow.insert("K2".to_string());
            f.allows.insert(0, allow);
            wb_af.sheets[0].filter = Some(f);
            wb_af.reapply_sheet_filters(0);
            for op in [
                Structural::InsertRows { at: 3, n: 1 },
                Structural::DeleteRows { at: 3, n: 1 },
                Structural::InsertCols { at: 1, n: 1 },
                Structural::DeleteCols { at: 0, n: 1 }, // deletes filtered col -> fallback path
                Structural::DeleteCols { at: 2, n: 1 }, // deletes unfiltered col -> direct path
            ] {
                assert_direct_matches_reference(&wb_af, 0, op, "active_ordinary_filter");
            }
        }

        // 4. Active Table filter (fallback path)
        {
            let mut wb_tf = make_mega_parity_wb(false);
            let mut f = crate::sort_filter::Filter::new(1, 0, 5, 3);
            let mut allow = HashSet::new();
            allow.insert("K2".to_string());
            f.allows.insert(0, allow);
            wb_tf.sheets[0].tables[0].filter = Some(Box::new(f));
            wb_tf.refresh_table_filter_rows(0);
            for op in [
                Structural::InsertRows { at: 3, n: 1 },
                Structural::DeleteRows { at: 3, n: 1 },
                Structural::InsertCols { at: 1, n: 1 },
                Structural::DeleteCols { at: 1, n: 1 },
            ] {
                assert_direct_matches_reference(&wb_tf, 0, op, "active_table_filter");
            }
        }

        // 5. In-place Advanced Filter (ordinary_filter is None, hidden_rows non-empty)
        {
            let mut wb_adv = make_mega_parity_wb(false);
            wb_adv.sheets[0].tables.clear();
            wb_adv.sheets[0].hidden_rows.insert(3);
            for op in [
                Structural::InsertCols { at: 1, n: 1 },
                Structural::DeleteCols { at: 1, n: 1 },
                Structural::InsertRows { at: 2, n: 1 },
                Structural::DeleteRows { at: 3, n: 1 },
            ] {
                assert_direct_matches_reference(&wb_adv, 0, op, "in_place_advanced_filter");
            }
        }

        // 6. BIFF8 65536 pin + biff8_row_ops parity
        {
            let mut wb_biff = Workbook::new_blank();
            wb_biff.biff8_source = Some([7u8; 32]);
            wb_biff.sheets[0].name = "Biff".into();
            wb_biff.sheets[0].set(0, 0, num(1.0));
            wb_biff.sheets[0].set(1, 0, formula("=SUM(A1:A65536)"));
            wb_biff.sheets[0].set(2, 0, formula("=SUM(A2:A65537)"));
            wb_biff.sheets[0].set(3, 0, formula("=SUM(1:65536)"));
            wb_biff.sheets[0].set(4, 0, formula("=SUM(A5:A65536)"));
            let mut s2 = Sheet::new("Other");
            s2.set(0, 0, formula("=SUM(Biff!A1:A65536)"));
            s2.set(1, 0, formula("=SUM(Biff!A1:A65538)"));
            wb_biff.sheets.push(s2);
            for op in [
                Structural::InsertRows { at: 5, n: 2 },
                Structural::DeleteRows { at: 5, n: 2 },
                Structural::DeleteRows { at: 0, n: 1 },
                Structural::InsertCols { at: 1, n: 1 },
                Structural::DeleteCols { at: 1, n: 1 },
            ] {
                assert_direct_matches_reference(&wb_biff, 0, op, "biff8_65536");
            }
        }
    }

    #[test]
    fn stage2_axis_structural_parallel_formula_scan_parity() {
        // Populate 40 distinct formula pages (> 32 threshold) to exercise formula::pool::run_parallel!
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Big".into();
        let mut s2 = Sheet::new("RefBig");
        for p in 0..40u32 {
            let r = p * PAGE_ROWS + 5;
            wb.sheets[0].set(r, 0, num(p as f64));
            let f = match p % 6 {
                0 => format!("=A{}", r + 1),                 // clean round-trip
                1 => "=A6".to_string(),                     // #REF! when row 5 deleted
                2 => "=A1048576".to_string(),               // overflow on InsertRows
                3 => "=SUM(A1:A1048576)".to_string(),       // bottom-clamp on InsertRows
                4 => format!("=sum(a{})", r + 1),           // lowercase non-canonical
                _ => "=SUM(D1:B1)+XFD1".to_string(),        // reversed col + XFD overflow
            };
            wb.sheets[0].set(r, 1, formula(&f));
            s2.set(
                r,
                0,
                formula(if p % 5 == 0 {
                    "=Big!A6"
                } else {
                    "=Big!A10+1"
                }),
            );
        }
        wb.sheets.push(s2);
        for op in [
            Structural::InsertRows { at: 5, n: 2 },
            Structural::DeleteRows { at: 5, n: 1 },
            Structural::InsertCols { at: 1, n: 1 },
            Structural::DeleteCols { at: 0, n: 1 },
        ] {
            assert_direct_matches_reference(&wb, 0, op, "parallel_40_pages");
        }
    }

    #[test]
    fn stage2_axis_structural_early_cap_bailout_delete_rows_and_cols() {
        // 1. Pure cells overflow on DeleteCols(0, 1): 200_001 cells
        let mut wb = Workbook::new_blank();
        let sh = &mut wb.sheets[0];
        for r in 0..=(MAX_STRUCTURAL_UNDO_CELLS as u32) {
            sh.set(r, 0, num(1.0));
        }
        assert!(deleted_slice_union_exceeds_cap(
            &wb.sheets[0],
            (0, 0, MAX_ROWS - 1, 0),
            MAX_STRUCTURAL_UNDO_CELLS
        ));
        let err = AxisStructuralPatch::prepare(&wb, 0, Structural::DeleteCols { at: 0, n: 1 })
            .expect_err("DeleteCols > cap must bail out early");
        assert!(AxisStructuralPatch::is_payload_too_large_error(&err));

        // 2. Pure explicit styles overflow on DeleteCols(1, 1): 200_001 styled blanks (Uniform pages)
        let mut s = CellStyle::default();
        s.bold = true;
        let bold_sid = wb.styles.intern(s);
        let sh = &mut wb.sheets[0];
        for r in 0..=(MAX_STRUCTURAL_UNDO_CELLS as u32) {
            sh.set_style(r, 1, bold_sid);
        }
        assert!(deleted_slice_union_exceeds_cap(
            &wb.sheets[0],
            (0, 1, MAX_ROWS - 1, 1),
            MAX_STRUCTURAL_UNDO_CELLS
        ));
        let err = AxisStructuralPatch::prepare(&wb, 0, Structural::DeleteCols { at: 1, n: 1 })
            .expect_err("DeleteCols styled blanks > cap must bail out early");
        assert!(AxisStructuralPatch::is_payload_too_large_error(&err));

        // 3. Mixed union boundary: 150_000 cells + 150_000 overlapping styles -> union == 150_000 (NOT over cap);
        //    add 50_001 distinct styled blanks -> union == 200_001 (OVER cap).
        let mut wb_mix = Workbook::new_blank();
        let mut s2 = CellStyle::default();
        s2.italic = true;
        let italic_sid = wb_mix.styles.intern(s2);
        {
            let sh = &mut wb_mix.sheets[0];
            for r in 0..150_000u32 {
                sh.set(r, 0, num(2.0));
                sh.set_style(r, 0, italic_sid);
            }
            assert!(!deleted_slice_union_exceeds_cap(
                sh,
                (0, 0, MAX_ROWS - 1, 0),
                MAX_STRUCTURAL_UNDO_CELLS
            ));
            for r in 150_000..=200_000u32 {
                sh.set_style(r, 0, italic_sid);
            }
            assert!(deleted_slice_union_exceeds_cap(
                sh,
                (0, 0, MAX_ROWS - 1, 0),
                MAX_STRUCTURAL_UNDO_CELLS
            ));
        }
        let err_mix =
            AxisStructuralPatch::prepare(&wb_mix, 0, Structural::DeleteCols { at: 0, n: 1 })
                .expect_err("mixed union > cap must bail out");
        assert!(AxisStructuralPatch::is_payload_too_large_error(&err_mix));

        // 4. DeleteRows overflow: 200 rows x 1001 cols = 200_200 cells
        let mut wb_rows = Workbook::new_blank();
        {
            let sh = &mut wb_rows.sheets[0];
            for r in 0..200u32 {
                for c in 0..1_001u32 {
                    sh.set(r, c, num(1.0));
                }
            }
        }
        let err_rows =
            AxisStructuralPatch::prepare(&wb_rows, 0, Structural::DeleteRows { at: 0, n: 200 })
                .expect_err("DeleteRows > cap must bail out early");
        assert!(AxisStructuralPatch::is_payload_too_large_error(&err_rows));
    }

    #[test]
    fn stage2_bounded_len_writer_exact_byte_count_parity() {
        let wb = make_rich_axis_wb();
        let axis_patch =
            AxisStructuralPatch::prepare(&wb, 0, Structural::DeleteRows { at: 2, n: 1 }).unwrap();
        let axis_len = serde_json::to_vec(&axis_patch).unwrap().len();
        assert!(json_fits_limit(&axis_patch, axis_len));
        assert!(json_fits_limit(&axis_patch, axis_len + 1));
        assert!(!json_fits_limit(&axis_patch, axis_len - 1));
        assert!(!json_fits_limit(&axis_patch, 0));
        assert_eq!(
            axis_patch.fits_wire_limit(),
            axis_len <= MAX_ROOM_TX_WIRE_JSON_BYTES
        );

        let sub_wb = make_subtotal_wb();
        let sub_patch = SubtotalPatch::prepare(
            &sub_wb,
            &SubtotalIntent::Apply {
                sheet: 0,
                region: (0, 0, 4, 2),
                key_col: 0,
                value_cols: vec![2],
                func: SubFn::Sum,
                opts: SubtotalOpts {
                    replace_existing: false,
                    page_break_between_groups: true,
                    summary_below: true,
                },
            },
        )
        .unwrap();
        let sub_len = serde_json::to_vec(&sub_patch).unwrap().len();
        assert!(json_fits_limit(&sub_patch, sub_len));
        assert!(!json_fits_limit(&sub_patch, sub_len - 1));
        assert_eq!(
            sub_patch.fits_wire_limit(),
            sub_len <= MAX_ROOM_TX_WIRE_JSON_BYTES
        );
    }

    #[test]
    fn stage2_subtotal_prepare_metadata_diff_matches_reference_clone() {
        let mut wb = make_subtotal_wb();
        // Seed pre-existing row_levels and page.row_breaks before, inside, and after the region!
        wb.sheets[0].row_levels.insert(0, 1);
        wb.sheets[0].row_levels.insert(2, 1);
        wb.sheets[0].row_levels.insert(6, 2);
        wb.sheets[0].page.row_breaks = vec![1, 3, 6];

        let check_against_clone = |book: &Workbook, intent: &SubtotalIntent, ctx: &str| -> SubtotalPatch {
            let patch = SubtotalPatch::prepare(book, intent)
                .unwrap_or_else(|e| panic!("[{ctx}] SubtotalPatch::prepare failed: {e}"));
            let mut after_struct_only = book.clone();
            if !patch.delete_intervals.is_empty() {
                crate::structural::delete_row_intervals_wb(
                    &mut after_struct_only,
                    patch.sheet,
                    &patch.delete_intervals,
                );
            }
            if !patch.insert_positions.is_empty() {
                crate::structural::insert_subtotal_rows(
                    &mut after_struct_only,
                    patch.sheet,
                    &patch.insert_positions,
                );
            }
            let (direct_levels, direct_breaks) = shift_subtotal_levels_and_breaks_metadata(
                &book.sheets[patch.sheet],
                &patch.delete_intervals,
                &patch.insert_positions,
            );
            assert_eq!(
                direct_levels, after_struct_only.sheets[patch.sheet].row_levels,
                "[{ctx}] direct row_levels mismatch vs 3rd-clone reference"
            );
            assert_eq!(
                direct_breaks, after_struct_only.sheets[patch.sheet].page.row_breaks,
                "[{ctx}] direct page.row_breaks mismatch vs 3rd-clone reference"
            );
            patch
        };

        // 1. Apply with page_break_between_groups = true
        let apply = SubtotalIntent::Apply {
            sheet: 0,
            region: (0, 0, 4, 2),
            key_col: 0,
            value_cols: vec![2],
            func: SubFn::Sum,
            opts: SubtotalOpts {
                replace_existing: false,
                page_break_between_groups: true,
                summary_below: true,
            },
        };
        let p_apply = check_against_clone(&wb, &apply, "apply");
        assert!(p_apply.apply(&mut wb, true));

        // 2. Nested Apply (replace_existing = false)
        let nested = SubtotalIntent::Apply {
            sheet: 0,
            region: (0, 0, 7, 2),
            key_col: 1,
            value_cols: vec![2],
            func: SubFn::Count,
            opts: SubtotalOpts {
                replace_existing: false,
                page_break_between_groups: false,
                summary_below: true,
            },
        };
        let p_nested = check_against_clone(&wb, &nested, "nested");
        let mut wb_nested = wb.clone();
        assert!(p_nested.apply(&mut wb_nested, true));

        // 3. Replace existing (exercises BOTH delete_intervals AND insert_positions!)
        let replace = SubtotalIntent::Apply {
            sheet: 0,
            region: (0, 0, 7, 2),
            key_col: 0,
            value_cols: vec![2],
            func: SubFn::Average,
            opts: SubtotalOpts {
                replace_existing: true,
                page_break_between_groups: false,
                summary_below: true,
            },
        };
        let p_replace = check_against_clone(&wb, &replace, "replace");
        assert!(!p_replace.delete_intervals.is_empty());
        assert!(!p_replace.insert_positions.is_empty());

        // 4. Remove (exercises delete_intervals with empty insert_positions)
        let remove = SubtotalIntent::Remove {
            sheet: 0,
            region: (0, 0, 7, 2),
        };
        let p_remove = check_against_clone(&wb, &remove, "remove");
        assert!(!p_remove.delete_intervals.is_empty());
        assert!(p_remove.insert_positions.is_empty());
    }

    #[test]
    fn stage25_portable_undo_delta_batch_apply_bit_for_bit_parity() {
        use crate::cell_shift_patch::StyleExtras;
        use crate::model::{Cell, CellRef, Value, Workbook};
        use crate::richtext::RichRun;
        use crate::style::CellStyle;

        fn apply_cells_oracle(
            wb: &mut Workbook,
            delta: &PortableStructuralUndoDelta,
            palette: &[(CellStyle, StyleExtras)],
        ) {
            let palette_ids: Vec<u16> = palette
                .iter()
                .map(|(s, e)| {
                    wb.styles
                        .intern_with_ext(s.clone(), e.theme, e.pattern.clone(), e.quote)
                })
                .collect();
            for c in &delta.restored_cells {
                let Some(sh) = wb.sheets.get_mut(c.sheet) else {
                    continue;
                };
                if c.changes_input {
                    let cell = c.value.to_cell();
                    if cell.is_blank() {
                        sh.remove(c.row, c.col);
                    } else {
                        sh.set(c.row, c.col, cell);
                    }
                }
                let desired_sid = c
                    .style_idx
                    .and_then(|idx| palette_ids.get(idx as usize).copied());
                if sh.explicit_style_of(c.row, c.col) != desired_sid {
                    let key = CellRef::new(c.row, c.col);
                    match desired_sid {
                        Some(sid) => {
                            sh.styles.insert(key, sid);
                        }
                        None => {
                            sh.styles.remove(&key);
                        }
                    }
                    sh.style_edits.insert(key);
                    sh.styles_dirty = true;
                    sh.bump_display_style_revision();
                }
            }
        }

        fn assert_sheets_bit_equal(a: &Workbook, b: &Workbook, ctx: &str) {
            assert_eq!(a.sheets.len(), b.sheets.len(), "[{ctx}] sheet count");
            for si in 0..a.sheets.len() {
                let sa = &a.sheets[si];
                let sb = &b.sheets[si];
                assert_eq!(sa.len(), sb.len(), "[{ctx}] s{si} cell len");
                assert_eq!(sa.cells().used_bounds(), sb.cells().used_bounds(), "[{ctx}] s{si} bounds");
                assert_eq!(
                    sa.cells().formula_count(),
                    sb.cells().formula_count(),
                    "[{ctx}] s{si} formula_count"
                );
                assert_eq!(sa.styles.len(), sb.styles.len(), "[{ctx}] s{si} styles len");
                assert_eq!(sa.edited, sb.edited, "[{ctx}] s{si} edited");
                assert_eq!(sa.styles_dirty, sb.styles_dirty, "[{ctx}] s{si} styles_dirty");
                assert_eq!(
                    sa.spill_tail_overwritten, sb.spill_tail_overwritten,
                    "[{ctx}] s{si} spill_tail_overwritten"
                );
                assert_eq!(sa.spilled, sb.spilled, "[{ctx}] s{si} spilled");
                assert_eq!(
                    sa.declared_dynamic_formulas, sb.declared_dynamic_formulas,
                    "[{ctx}] s{si} declared_dynamic"
                );
                assert_eq!(sa.rich, sb.rich, "[{ctx}] s{si} rich");
                assert_eq!(sa.rich_dirty, sb.rich_dirty, "[{ctx}] s{si} rich_dirty");
                let cells_a: Vec<_> = sa
                    .iter()
                    .map(|(k, c)| (k, c.value.clone(), c.formula.clone()))
                    .collect();
                let cells_b: Vec<_> = sb
                    .iter()
                    .map(|(k, c)| (k, c.value.clone(), c.formula.clone()))
                    .collect();
                assert_eq!(cells_a, cells_b, "[{ctx}] s{si} cells");
                let styles_a: Vec<_> = sa.styles.iter().map(|(k, &id)| (k, id)).collect();
                let styles_b: Vec<_> = sb.styles.iter().map(|(k, &id)| (k, id)).collect();
                assert_eq!(styles_a, styles_b, "[{ctx}] s{si} explicit styles");
                let mut cleared_a: Vec<_> = sa.cleared.iter().collect();
                let mut cleared_b: Vec<_> = sb.cleared.iter().collect();
                cleared_a.sort_unstable();
                cleared_b.sort_unstable();
                assert_eq!(cleared_a, cleared_b, "[{ctx}] s{si} cleared journal");
                assert_eq!(sa.cleared, sb.cleared, "[{ctx}] s{si} cleared CellJournal eq");
                let mut sedits_a: Vec<_> = sa.style_edits.iter().collect();
                let mut sedits_b: Vec<_> = sb.style_edits.iter().collect();
                sedits_a.sort_unstable();
                sedits_b.sort_unstable();
                assert_eq!(sedits_a, sedits_b, "[{ctx}] s{si} style_edits journal");
                assert_eq!(
                    sa.style_edits, sb.style_edits,
                    "[{ctx}] s{si} style_edits CellJournal eq"
                );
            }
        }

        // Build palette with index 0 = default style (interns to sid = 0!), plus bold and italic.
        let default_st = CellStyle::default_dark();
        let mut bold = CellStyle::default_dark();
        bold.bold = true;
        let mut italic = CellStyle::default_dark();
        italic.italic = true;
        let palette = vec![
            (default_st.clone(), StyleExtras::default()),
            (bold.clone(), StyleExtras::default()),
            (italic.clone(), StyleExtras::default()),
        ];

        let mut base = Workbook::new_blank();
        base.sheets.push(crate::model::Sheet::new("Second"));
        let default_sid = base.styles.intern(default_st);
        assert_eq!(default_sid, 0, "default style must intern to sid=0");
        let bold_sid = base.styles.intern(bold);
        let italic_sid = base.styles.intern(italic);

        // Pre-populate sheet 0 with existing cells, formulas, styles, cleared bits, spill, rich, dynamic decl.
        {
            let sh = &mut base.sheets[0];
            sh.set(10, 0, Cell { value: Value::Number(999.0), formula: Some(Arc::from("=A1")) });
            sh.set(11, 0, Cell { value: Value::Number(888.0), formula: None });
            sh.set(12, 0, Cell { value: Value::Text("keep".into()), formula: None });
            sh.set(13, 0, Cell { value: Value::Number(5.0), formula: None });
            sh.spilled.insert(CellRef::new(13, 0));
            sh.declared_dynamic_formulas.insert(CellRef::new(14, 0));
            sh.set(14, 0, Cell { value: Value::Empty, formula: Some(Arc::from("=SEQUENCE(3)")) });
            sh.set(15, 0, Cell { value: Value::Text("rich".into()), formula: None });
            sh.rich.insert((15, 0), vec![RichRun::plain("rich")]);
            sh.cleared.insert(CellRef::new(20, 0));
            sh.cleared.insert(CellRef::new(21, 0));
            sh.styles.insert(CellRef::new(10, 0), bold_sid);
            sh.styles.insert(CellRef::new(11, 0), italic_sid);
            sh.styles.insert(CellRef::new(12, 0), bold_sid);
            sh.styles_dirty = false;
            sh.style_edits = crate::model::CellJournal::default();
            sh.edited = false;
        }

        // 1. Strictly sorted large batch (>256 cells across multiple 256-row pages + cross-sheet).
        let mut restored = Vec::new();
        for r in 0..600u32 {
            for c in 0..4u32 {
                let (value, style_idx, changes_input) = match (r, c) {
                    // Overwrite existing formula with number + keep same bold style (must not mark style_edits!)
                    (10, 0) => (ShiftValue { value: ValueWire::Number(42.0), formula: None }, Some(1), true),
                    // Clear existing cell to blank + clear existing italic style to None
                    (11, 0) => (ShiftValue { value: ValueWire::Empty, formula: None }, None, true),
                    // Style-only update on existing cell + explicit sid=0!
                    (12, 0) => (ShiftValue { value: ValueWire::Empty, formula: None }, Some(0), false),
                    // Overwrite spilled cell
                    (13, 0) => (ShiftValue { value: ValueWire::Number(13.0), formula: None }, Some(2), true),
                    // Overwrite declared dynamic formula
                    (14, 0) => (ShiftValue { value: ValueWire::Empty, formula: Some("=SUM(B1:B5)".into()) }, Some(1), true),
                    // Overwrite rich text cell with plain text
                    (15, 0) => (ShiftValue { value: ValueWire::Text("plain".into()), formula: None }, None, true),
                    // Restore cell where cleared bit was set (must clear `cleared` bit!)
                    (20, 0) => (ShiftValue { value: ValueWire::Number(20.0), formula: None }, Some(0), true),
                    // Style-only on cleared cell (must preserve `cleared` bit!)
                    (21, 0) => (ShiftValue { value: ValueWire::Empty, formula: None }, Some(1), false),
                    // Mix of numbers, text, formulas, explicit sid=0, bold, italic, and None
                    _ if c == 0 => (ShiftValue { value: ValueWire::Number((r * 10 + c) as f64), formula: None }, Some(0), true),
                    _ if c == 1 => (ShiftValue { value: ValueWire::Text(format!("row-{r}").into()), formula: None }, Some(1), true),
                    _ if c == 2 && r % 5 == 0 => (ShiftValue { value: ValueWire::Empty, formula: Some(format!("=A{}", r + 1)) }, Some(2), true),
                    _ if c == 2 => (ShiftValue { value: ValueWire::Bool(r % 2 == 0), formula: None }, None, true),
                    _ => (ShiftValue { value: ValueWire::Number(r as f64 * 0.5), formula: None }, if r % 3 == 0 { Some(2) } else { None }, true),
                };
                restored.push(PortableAxisCell {
                    sheet: 0,
                    row: r,
                    col: c,
                    value,
                    style_idx,
                    changes_input,
                    keeps_style: false,
                });
            }
        }
        // Cross-sheet formula restores on sheet 1 (<=256 slice mixed with >256 sheet 0 slice).
        for r in 0..8u32 {
            restored.push(PortableAxisCell {
                sheet: 1,
                row: r,
                col: 0,
                value: ShiftValue {
                    value: ValueWire::Empty,
                    formula: Some(format!("=Sheet1!A{}", r + 1)),
                },
                style_idx: Some(1),
                changes_input: true,
                keeps_style: false,
            });
        }

        let delta = PortableStructuralUndoDelta {
            restored_cells: restored.clone(),
            ..Default::default()
        };
        assert!(delta.wire_valid(2, palette.len()), "sorted unique delta must be wire_valid");

        let mut wb_fast = base.clone();
        let mut wb_ref = base.clone();
        delta.apply(&mut wb_fast, 0, &palette);
        apply_cells_oracle(&mut wb_ref, &delta, &palette);
        wb_ref.sheets[0].edited = true;
        wb_ref.sheets[0].bump_display_style_revision();
        wb_ref.dirty = true;
        assert_sheets_bit_equal(&wb_fast, &wb_ref, "sorted-batch-2408");
        // Verify explicit sid=0 was preserved (not dropped as None!)
        assert_eq!(wb_fast.sheets[0].explicit_style_of(12, 0), Some(0));
        assert_eq!(wb_fast.sheets[0].explicit_style_of(0, 0), Some(0));
        // Verify unchanged bold on (10, 0) did not enter style_edits
        assert!(!wb_fast.sheets[0].style_edits.contains(&CellRef::new(10, 0)));
        assert!(wb_fast.sheets[0].spill_tail_overwritten);

        // 2. Duplicate coordinates & unsorted order: wire_valid must reject, apply must still match oracle!
        let mut dup_cells = restored;
        dup_cells.push(PortableAxisCell {
            sheet: 0,
            row: 5,
            col: 0,
            value: ShiftValue { value: ValueWire::Empty, formula: None },
            style_idx: Some(2),
            changes_input: true,
            keeps_style: false,
        });
        dup_cells.push(PortableAxisCell {
            sheet: 0,
            row: 1,
            col: 1,
            value: ShiftValue { value: ValueWire::Number(777.0), formula: None },
            style_idx: None,
            changes_input: true,
            keeps_style: false,
        });
        let dup_delta = PortableStructuralUndoDelta {
            restored_cells: dup_cells,
            ..Default::default()
        };
        assert!(
            !dup_delta.wire_valid(2, palette.len()),
            "wire_valid must reject out-of-order duplicate coordinates"
        );
        let mut wb_dup_fast = base.clone();
        let mut wb_dup_ref = base;
        dup_delta.apply(&mut wb_dup_fast, 0, &palette);
        apply_cells_oracle(&mut wb_dup_ref, &dup_delta, &palette);
        wb_dup_ref.sheets[0].edited = true;
        wb_dup_ref.sheets[0].bump_display_style_revision();
        wb_dup_ref.dirty = true;
        assert_sheets_bit_equal(&wb_dup_fast, &wb_dup_ref, "duplicate-fallback");
        assert!(wb_dup_fast.sheets[0].get(5, 0).is_none());
        assert_eq!(wb_dup_fast.sheets[0].explicit_style_of(5, 0), Some(italic_sid));
    }

    #[test]
    fn ctrl_a_row_style_spans_stay_compressed_in_structural_undo_delta() {
        let mut wb = Workbook::new_blank();
        let mut bold = CellStyle::default();
        bold.bold = true;
        let bold_sid = wb.styles.intern(bold);
        wb.sheets[0].set_row_styles_ranges([(0, 120_000, bold_sid)]);
        let op = Structural::DeleteRows { at: 10, n: 50_000 };
        let patch = AxisStructuralPatch::prepare(&wb, 0, op).expect("prepare 50k delete over 120k span");
        assert!(patch.wire_valid());
        assert!(
            patch.undo.row_styles.is_empty(),
            "span-compressed row styles must NOT expand into per-row entries"
        );
        assert!(
            !patch.undo.row_style_spans.is_empty() && patch.undo.row_style_spans.len() <= 4,
            "expected compact row_style_spans, got {}",
            patch.undo.row_style_spans.len()
        );
        let mut replica = wb.clone();
        assert!(patch.apply(&mut replica, true));
        assert!(patch.apply(&mut replica, false));
        assert_eq!(replica.sheets[0].row_styles, wb.sheets[0].row_styles);
    }

    #[test]
    fn subtotal_patch_rejects_locked_cells_outside_region_on_deleted_summary_rows() {
        let mut wb = Workbook::new_blank();
        let unlocked = wb.styles.intern(CellStyle { locked: false, ..Default::default() });
        {
            let sh = &mut wb.sheets[0];
            sh.set(0, 0, Cell { value: Value::Text("组".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("额".into()), formula: None });
            sh.set(1, 0, Cell { value: Value::Text("A".into()), formula: None });
            sh.set(1, 1, Cell { value: Value::Number(10.0), formula: None });
            // Existing subtotal summary row at row 2 inside region A1:B3.
            sh.set(2, 0, Cell { value: Value::Text("A 汇总".into()), formula: None });
            sh.set(2, 1, Cell { value: Value::Number(10.0), formula: Some("=SUBTOTAL(9,B2:B2)".into()) });
            // Unlock every cell inside region A1:B3, while column D (outside region!) stays locked by default.
            for r in 0..=2u32 {
                for c in 0..=1u32 {
                    sh.set_style(r, c, unlocked);
                }
            }
            sh.set(2, 3, Cell { value: Value::Text("受保护侧栏".into()), formula: None });
            let mut perms = crate::protection::ProtPerms::select_only();
            perms.insert_rows = true;
            perms.delete_rows = true;
            sh.protection = Some(crate::protection::SheetProtection {
                perms,
                ..Default::default()
            });
        }
        let intent = SubtotalIntent::Remove {
            sheet: 0,
            region: (0, 0, 2, 1),
        };
        let err = SubtotalPatch::prepare(&wb, &intent).unwrap_err();
        assert!(err.contains("锁定"), "expected locked-row error, got: {err}");
    }
}

#[cfg(test)]
mod fill_budget_tests {
    use super::*;
    use crate::capacity::expansion_cost::observe;
    use crate::model::{Cell, Value};

    #[test]
    fn table_insert_preflights_computed_columns_before_generating_forward_fills() {
        let mut rejected = Vec::new();
        for (n, cols, computed, totals) in [
            (10, 20, 20, false),
            (100, 29, 2, true),
            (200, 1, 1, false),
            (201, 1, 1, false),
            (10, 21, 21, false),
            (10, 40, 40, true),
        ] {
            let mut w = Workbook::new_blank();
            let sh = w.sheet_mut(0);
            let columns: Vec<_> = (0..=cols).map(|i| format!("N_{i}")).collect();
            for (j, name) in columns.iter().enumerate() {
                sh.set(0, j as u32, Cell { value: Value::text(name.as_str()), formula: None });
            }
            for i in [1, 2] {
                sh.set(i, 0, Cell { value: Value::Number((i * 2) as f64), formula: None });
            }
            let calculated_columns = columns
                .iter()
                .skip(1)
                .take(computed)
                .enumerate()
                .map(|(j, name)| (name.clone(), (if j == 0 { "A2+1" } else { "[@N_0]+1" }).to_owned()))
                .collect();
            let end = 2 + u32::from(totals);
            sh.tables.push(crate::table::Table {
                column_ids: (1..=cols + 1).collect(),
                name: "T".into(),
                display: "T".into(),
                range: (0, 0, end, cols),
                columns,
                header_row: true,
                totals_row: totals,
                style_name: "TableStyleMedium2".into(),
                calculated_columns,
                ..Default::default()
            });
            // Probe production bounds before expanding any rows. Multiple tables can
            // claim a column, but only one effective formula reaches the wire.
            let normal = MAX_STRUCTURAL_UNDO_CELLS as u32 / computed as u32;
            assert!(sh.table_row_fills_fit(2, normal, MAX_STRUCTURAL_UNDO_CELLS));
            if n == 10 && computed == 20 {
                let mut peer = sh.tables[0].clone();
                peer.name = "Other".into();
                peer.display = "Other".into();
                peer.calculated_columns.insert("N_1".into(), "A2+3".into());
                sh.tables.push(peer);
                assert!(sh.table_row_fills_fit(2, n, 200));
                let direct = sh.capture_table_row_fills_direct(2, n);
                assert_eq!(direct.len(), 200);
                assert_eq!(&*direct[0].formula, "=A3+3");
                sh.tables.pop();
            }
            let too_many = if computed == 21 || computed == 40 { 10_000 } else { normal + 1 };
            let (limit, actual) = observe(None, || {
                AxisStructuralPatch::prepare(&w, 0, Structural::InsertRows { at: 2, n: too_many })
            });
            assert_eq!(limit.err().as_deref(), Some(AXIS_STRUCTURAL_PAYLOAD_TOO_LARGE_ERR));
            assert_eq!(actual.get("axis.fills"), 0);
            eprintln!("production_over={} fills=0", too_many as usize * computed);
            let (res, cost) = observe(Some(("axis.fills", 200)), || {
                AxisStructuralPatch::prepare(&w, 0, Structural::InsertRows { at: 2, n })
            });
            let generated = cost.get("axis.fills");
            let merged = cost.get("axis.merged");
            let count = n as usize * computed;
            eprintln!("n={n} cols={cols} computed={computed} fills={generated} merged={merged}");
            assert_eq!(w.sheet(0).tables[0].range, (0, 0, end, cols));
            assert_eq!(w.sheet(0).value(2, 0), Value::Number(4.0));
            if count > 200 {
                assert_eq!(res.err().as_deref(), Some(AXIS_STRUCTURAL_PAYLOAD_TOO_LARGE_ERR));
                rejected.push((generated, merged));
                continue;
            }
            let patch = res.unwrap();
            assert!(patch.wire_valid());
            assert_eq!(patch.forward_cells.len(), count);
            assert_eq!(generated, count);
            assert!(patch.apply(&mut w, true));
            assert_eq!(w.sheet(0).value(n + 2, 0), Value::Number(4.0));
            assert_eq!(w.sheet(0).formula_of(2, 1), Some("=A3+1"));
            if computed > 1 {
                assert_eq!(w.sheet(0).formula_of(n + 1, 2), Some("=[@N_0]+1"));
            }
            assert!(patch.apply(&mut w, false));
            assert_eq!(w.sheet(0).value(2, 0), Value::Number(4.0));
            assert_eq!(w.sheet(0).tables[0].range, (0, 0, end, cols));
            assert!(w.sheet(0).formula_of(2, 1).is_none());
        }
        // 单表无重叠，确定的计算列已经足以判越界，无须先物化上限内的前缀。
        assert_eq!(rejected, [(0, 0); 3]);
    }
}

#[cfg(test)]
mod m5p2b_history;
