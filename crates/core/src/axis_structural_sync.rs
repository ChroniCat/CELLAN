//! Reversible, wire-valid, CAS-checked collaborative room transaction patches for:
//! - Whole-row / whole-column insert & delete (`AxisStructuralPatch`, `RoomTxPatch::AxisStructural`)
//! - Atomic Data Subtotal create / replace / nested / remove (`SubtotalIntent`, `SubtotalPatch`, `RoomTxPatch::Subtotal`)
//!
//! Both patches are gated on Protocol Gen 6 (`PROTOCOL_GEN_PEER_EQ_META`) and share a single
//! compact `PortableStructuralUndoDelta` capturing ONLY the exact sparse difference between
//! inverse-shifting the post-op workbook and the pre-op workbook across all 16 `CoordParticipant`s
//! plus `biff8_row_ops`. On million-row sheets, untouched shifted rows cost O(1) wire bytes.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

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
use crate::refs::Axis;
use crate::richtext::RichRun;
use crate::sparkline::Sparkline;
use crate::structural::{RowDeleteMap, Structural};
use crate::style::CellStyle;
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

#[inline]
fn rects_overlap(a: Rect, b: Rect) -> bool {
    a.0 <= b.2 && b.0 <= a.2 && a.1 <= b.3 && b.1 <= a.3
}

#[inline]
fn valid_sheet_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= MAX_SHORT_TEXT
}

fn valid_sheet_name_table(sheet_names: &[(usize, String)]) -> bool {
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
    for (r, c) in [(r1, c1), (r1, c2), (r2, c1), (r2, c2)] {
        if cell_is_locked(wb, sh, r, c) {
            return true;
        }
    }
    if sh
        .styles
        .iter_rect(rect)
        .any(|(k, sid)| wb.styles.get(sid).locked && cell_is_locked(wb, sh, k.row, k.col))
    {
        return true;
    }
    if wb.styles.get(0).locked {
        let fully_open = sh.protected_ranges.iter().any(|pr| {
            !pr.has_password()
                && pr
                    .sqref
                    .iter()
                    .any(|&(a, b, d, e)| a <= r1 && b <= c1 && d >= r2 && e >= c2)
        });
        if !fully_open {
            return true;
        }
    }
    false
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

    fn matches(&self, wb: &Workbook, forward: bool) -> bool {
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
}

impl PortablePivotsUndo {
    fn valid(&self, sheet_count: usize) -> bool {
        self.models.len() <= MAX_PIVOT_MODELS_PER_BOOK
            && self.models.iter().all(|m| m.valid(sheet_count))
            && self.removed_parts.len() <= MAX_PIVOT_MODELS_PER_BOOK
            && self.removed_parts.iter().all(|p| p.len() <= MAX_SHORT_TEXT)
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

struct StylePaletteBuilder {
    palette: Vec<(CellStyle, StyleExtras)>,
    index: HashMap<(u64, bool), Vec<u16>>,
}

impl StylePaletteBuilder {
    fn new() -> Self {
        Self {
            palette: Vec::new(),
            index: HashMap::new(),
        }
    }

    fn intern(&mut self, wb: &Workbook, sid: u16) -> Option<u16> {
        let st = wb.styles.get(sid).clone();
        let ex = StyleExtras::read(wb, sid);
        let key = (crate::sync::cell_style_hash(&st), ex.quote);
        if let Some(bucket) = self.index.get(&key) {
            for &id in bucket {
                let (pst, pex) = &self.palette[id as usize];
                if *pst == st && *pex == ex {
                    return Some(id);
                }
            }
        }
        let id = u16::try_from(self.palette.len()).ok()?;
        self.palette.push((st, ex));
        self.index.entry(key).or_default().push(id);
        Some(id)
    }

    fn finish(self) -> Vec<(CellStyle, StyleExtras)> {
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
    let def = axis.default_size();
    let small = diffs.iter().all(|&(lo, hi, _)| hi - lo <= 64);
    if small {
        for &(lo, hi, val) in diffs {
            let sz = val.unwrap_or(def);
            for idx in lo..=hi {
                axis.set(idx, sz);
            }
        }
        return true;
    }
    // Large custom span rebuild via interval splitting in O(spans + diffs).
    let mut cur: Vec<(u32, u32, f32)> = axis
        .spans()
        .iter()
        .map(|s| (s.start, s.end, s.size))
        .collect();
    for &(dlo, dhi, val) in diffs {
        let mut next: Vec<(u32, u32, f32)> = Vec::with_capacity(cur.len() + 2);
        for (slo, shi, ssz) in cur {
            if shi < dlo || slo > dhi {
                next.push((slo, shi, ssz));
            } else {
                if slo < dlo {
                    next.push((slo, dlo - 1, ssz));
                }
                if shi > dhi {
                    next.push((dhi + 1, shi, ssz));
                }
            }
        }
        if let Some(sz) = val {
            next.push((dlo, dhi, sz));
        }
        next.sort_unstable_by_key(|&(a, _, _)| a);
        cur = next;
    }
    *axis = LayoutAxis::from_default_and_spans(def, cur);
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden_rows: Option<Vec<(u32, u32)>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden_rows_user: Option<Vec<(u32, u32)>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden_cols: Option<Vec<(u32, u32)>>,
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
    pub textboxes: Vec<(usize, AnchorPoint, AnchorPoint)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub foreign_anchors: Vec<(usize, AnchorPoint, Option<AnchorPoint>)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub display_shapes: Vec<(usize, AnchorPoint, AnchorPoint)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub names: Option<Vec<(String, Option<usize>, String)>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) sources: Vec<(String, SourceGeometry)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pivots: Option<Box<PortablePivotsUndo>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub biff8_row_ops: Option<Vec<BiffRowOp>>,
}

impl PortableStructuralUndoDelta {
    /// Capture the exact sparse diff needed to reconstruct `before` from `reconstructed`
    /// (where `reconstructed` is obtained by running the inverse structural op(s) on `after`).
    /// `map_before_to_after` maps a `(sheet, before_row, before_col)` coordinate to its
    /// post-forward `(after_row, after_col)` coordinate (returning `None` if deleted).
    fn capture(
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
                let style_idx = match b_sid {
                    Some(sid) => Some(palette.intern(before, sid).ok_or_else(|| too_large_err.to_string())?),
                    None => None,
                };
                if changes_input
                    && let Some((ar, ac)) = map_before_to_after(si, row, col)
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
                });
                if out.restored_cells.len() > MAX_STRUCTURAL_UNDO_CELLS {
                    return Err(too_large_err.into());
                }
            }
        }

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
            let keys: BTreeSet<u32> = b_sh
                .row_styles
                .keys()
                .chain(r_sh.row_styles.keys())
                .copied()
                .collect();
            for k in keys {
                let bv = b_sh.row_styles.get(&k).copied();
                let rv = r_sh.row_styles.get(&k).copied();
                if bv != rv {
                    let idx = match bv {
                        Some(sid) => Some(palette.intern(before, sid).ok_or_else(|| too_large_err.to_string())?),
                        None => None,
                    };
                    out.row_styles.push((k, idx));
                }
            }
        }
        if b_sh.col_styles != r_sh.col_styles {
            let keys: BTreeSet<u32> = b_sh
                .col_styles
                .keys()
                .chain(r_sh.col_styles.keys())
                .copied()
                .collect();
            for k in keys {
                let bv = b_sh.col_styles.get(&k).copied();
                let rv = r_sh.col_styles.get(&k).copied();
                if bv != rv {
                    let idx = match bv {
                        Some(sid) => Some(palette.intern(before, sid).ok_or_else(|| too_large_err.to_string())?),
                        None => None,
                    };
                    out.col_styles.push((k, idx));
                }
            }
        }
        if b_sh.hidden_rows != r_sh.hidden_rows {
            out.hidden_rows = Some(b_sh.hidden_rows.intervals().to_vec());
        }
        if b_sh.hidden_rows_user != r_sh.hidden_rows_user {
            out.hidden_rows_user = Some(b_sh.hidden_rows_user.intervals().to_vec());
        }
        if b_sh.hidden_cols != r_sh.hidden_cols {
            out.hidden_cols = Some(b_sh.hidden_cols.intervals().to_vec());
        }
        out.row_levels = diff_level_runs(&r_sh.row_levels, &b_sh.row_levels);
        out.col_levels = diff_level_runs(&r_sh.col_levels, &b_sh.col_levels);
        if b_sh.outline_summary_below != r_sh.outline_summary_below {
            out.outline_summary_below = Some(b_sh.outline_summary_below);
        }

        // 4. Merges, CF, DV, Tables, AutoFilter, Freeze, Page, Arrays, Scenarios, ProtectedRanges.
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
        }
        for (ti, (bt, rt)) in b_sh.textboxes.iter().zip(r_sh.textboxes.iter()).enumerate() {
            if bt.from != rt.from || bt.to != rt.to {
                out.textboxes.push((ti, bt.from, bt.to));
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
        let before_names: Vec<_> = before
            .names
            .iter()
            .filter(|(n, _, _)| crate::room_tx::is_shared_defined_name(n))
            .cloned()
            .collect();
        let recon_names: Vec<_> = reconstructed
            .names
            .iter()
            .filter(|(n, _, _)| crate::room_tx::is_shared_defined_name(n))
            .cloned()
            .collect();
        if before_names != recon_names {
            out.names = Some(before_names);
        }
        for (bs, rs) in before.sources.iter().zip(&reconstructed.sources) {
            if bs != rs {
                out.sources.push((bs.name.clone(), SourceGeometry::read(bs)));
            }
        }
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
            }));
        }
        if before.biff8_source.is_some() && before.biff8_row_ops != reconstructed.biff8_row_ops {
            out.biff8_row_ops = Some(before.biff8_row_ops.clone());
        }

        Ok(out)
    }

    fn wire_valid(&self, sheet_count: usize, palette_len: usize) -> bool {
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
            || self.merge_deltas.len() > 65_536
            || self.cf.len() > sheet_count
            || self.dv.len() > sheet_count
            || self.sparklines.len() > sheet_count
            || self.charts.len() > 4_096
            || self.pictures.len() > 4_096
            || self.textboxes.len() > 4_096
            || self.foreign_anchors.len() > 16_384
            || self.display_shapes.len() > 16_384
            || self.sources.len() > 1_024
        {
            return false;
        }
        let mut seen_cells = HashSet::with_capacity(self.restored_cells.len());
        if !self.restored_cells.iter().all(|c| {
            c.sheet < sheet_count
                && valid_point(c.row, c.col)
                && valid_shift_value(&c.value)
                && c.style_idx.is_none_or(|i| (i as usize) < palette_len)
                && seen_cells.insert((c.sheet, c.row, c.col))
        }) {
            return false;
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
        {
            return false;
        }
        if self
            .hidden_rows
            .as_deref()
            .is_some_and(|v| v.len() > MAX_SUBTOTAL_INSERTIONS || !valid_row_intervals(v))
            || self
                .hidden_rows_user
                .as_deref()
                .is_some_and(|v| v.len() > MAX_SUBTOTAL_INSERTIONS || !valid_row_intervals(v))
            || self
                .hidden_cols
                .as_deref()
                .is_some_and(|v| v.len() > MAX_COLS as usize || !valid_axis_intervals(v, MAX_COLS))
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
                .textboxes
                .iter()
                .all(|(_, f, t)| valid_anchor_point(f) && valid_anchor_point(t))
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
                || !ops.iter().all(|op| op.is_valid_for_sheets(sheet_count)))
        {
            return false;
        }
        true
    }

    fn apply(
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
        for c in &self.restored_cells {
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
            if !self.row_styles.is_empty() {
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
                sh.row_styles_dirty = true;
                sh.styles_dirty = true;
            }
            if !self.col_styles.is_empty() {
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
                sh.col_styles_dirty = true;
                sh.styles_dirty = true;
            }
            if let Some(hr) = &self.hidden_rows {
                sh.hidden_rows = HiddenIndices::from_intervals(hr.iter().copied());
                sh.filter_dirty = true;
                sh.layout_dirty = true;
            }
            if let Some(hru) = &self.hidden_rows_user {
                sh.hidden_rows_user = HiddenIndices::from_intervals(hru.iter().copied());
                sh.layout_dirty = true;
            }
            if let Some(hc) = &self.hidden_cols {
                sh.hidden_cols = HiddenIndices::from_intervals(hc.iter().copied());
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
                && ch.part == snap.part
            {
                let mut changed = snap.apply_to_chart(ch);
                if ch.anchor != *anchor {
                    ch.anchor = *anchor;
                    changed = true;
                }
                sh.charts_dirty |= changed;
            }
        }

        // 4. Workbook-level defined names, sources, pivots, biff8_row_ops.
        if let Some(names) = &self.names {
            wb.names
                .retain(|(n, _, _)| !crate::room_tx::is_shared_defined_name(n));
            wb.names.extend_from_slice(names);
            wb.names_dirty = true;
        }
        for (name, geo) in &self.sources {
            if let Some(src) = wb.sources.iter_mut().find(|s| s.name == *name) {
                geo.write(src);
            }
        }
        if let Some(pivots) = &self.pivots {
            wb.pivots = pivots.models.iter().map(|m| m.to_model(wb)).collect();
            wb.pivots_removed_parts.clone_from(&pivots.removed_parts);
            wb.pivot_shifts.clone_from(&pivots.shifts);
        }
        if let Some(ops) = &self.biff8_row_ops
            && wb.biff8_source.is_some()
        {
            wb.biff8_row_ops.clone_from(ops);
        }
        wb.dirty = true;
    }

    fn undo_cell_op_count(&self) -> usize {
        self.restored_cells.iter().filter(|c| c.changes_input).count()
    }

    fn undo_cell_ops(&self, site: u32, first_ts: u64) -> Vec<Op> {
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
        if self.row_styles.is_empty() && self.col_styles.is_empty() {
            return None;
        }
        let rows = self
            .row_styles
            .iter()
            .map(|&(r, idx)| {
                (
                    r,
                    idx.and_then(|i| palette.get(i as usize).map(|(s, _)| s.clone())),
                )
            })
            .collect();
        let cols = self
            .col_styles
            .iter()
            .map(|&(c, idx)| {
                (
                    c,
                    idx.and_then(|i| palette.get(i as usize).map(|(s, _)| s.clone())),
                )
            })
            .collect();
        Some(AxisStylePatch { rows, cols })
    }
}

/// Reversible Gen 6 collaborative transaction patch for whole-row / whole-column
/// insert and delete (`Structural::{InsertRows, DeleteRows, InsertCols, DeleteCols}`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AxisStructuralPatch {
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

impl AxisStructuralPatch {
    pub fn is_payload_too_large_error(err: &str) -> bool {
        err == AXIS_STRUCTURAL_PAYLOAD_TOO_LARGE_ERR
    }

    /// Prepare a validated, reversible `AxisStructuralPatch` for `op` on `wb.sheets[sheet]`.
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

        // Dry-run forward (`after`) and inverse (`reconstructed`) on CoW clones.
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
                });
                if forward_cells.len() > MAX_STRUCTURAL_UNDO_CELLS {
                    return Err(AXIS_STRUCTURAL_PAYLOAD_TOO_LARGE_ERR.into());
                }
            }
        }

        let deleted_rect = match op {
            Structural::DeleteRows { at, n } => Some((at, 0, at + n - 1, MAX_COLS - 1)),
            Structural::DeleteCols { at, n } => Some((0, at, MAX_ROWS - 1, at + n - 1)),
            Structural::InsertRows { .. } | Structural::InsertCols { .. } => None,
        };
        let undo = PortableStructuralUndoDelta::capture(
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

    pub fn fits_wire_limit(&self) -> bool {
        serde_json::to_vec(self).is_ok_and(|b| b.len() <= MAX_ROOM_TX_WIRE_JSON_BYTES)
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
        let sh = &wb.sheets[self.sheet];
        if forward {
            // For DeleteRows / DeleteCols (Forward or Redo): verify deleted slice cells still match
            // what this patch expects to delete, so a stale delete never wipes newly written peer data.
            if matches!(self.op, Structural::DeleteRows { .. } | Structural::DeleteCols { .. }) {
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
                    &self.undo.restored_cells,
                    &self.style_palette,
                ) {
                    return false;
                }
            }
        } else {
            // For Undo of InsertRows / InsertCols: deleting `[at, at + n)` MUST NOT discard any
            // cells, notes, threads, rich text, or hyperlinks written inside the inserted slice!
            if matches!(self.op, Structural::InsertRows { .. } | Structural::InsertCols { .. }) {
                let (is_row, at, n) = match self.op {
                    Structural::InsertRows { at, n } => (true, at, n),
                    Structural::InsertCols { at, n } => (false, at, n),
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
                    &self.forward_cells,
                    &self.style_palette,
                ) {
                    return false;
                }
                let in_rect = |r: u32, c: u32| {
                    r >= rect.0 && r <= rect.2 && c >= rect.1 && c <= rect.3
                };
                if sh.notes.keys().any(|k| in_rect(k.row, k.col))
                    || sh.threads.keys().any(|k| in_rect(k.row, k.col))
                    || sh.rich.keys().any(|&(r, c)| in_rect(r, c))
                    || sh.hyperlinks.keys().any(|&(r, c)| in_rect(r, c))
                {
                    return false;
                }
            }
        }
        true
    }

    pub fn matches_replica(&self, wb: &Workbook, forward: bool) -> bool {
        self.matches(wb, forward)
    }

    pub fn canonical_forward(&self, wb: &Workbook) -> Option<Self> {
        if !self.matches(wb, true) {
            return None;
        }
        Self::prepare(wb, self.sheet, self.op.clone()).ok()
    }

    pub fn apply(&self, wb: &mut Workbook, forward: bool) -> bool {
        self.matches(wb, forward) && self.apply_committed(wb, forward)
    }

    pub fn apply_committed(&self, wb: &mut Workbook, forward: bool) -> bool {
        if !self.can_install(wb) {
            return false;
        }
        let eff = self.effective_structural(forward);
        crate::structural::apply_structural_wb(wb, self.sheet, &eff);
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
    if sh.arrays.iter().any(|&(_, ar)| rect_sliced(ar)) {
        return Err("不能更改数组公式的一部分".into());
    }
    Ok(())
}

fn slice_cells_match_expected(
    wb: &Workbook,
    sh: &Sheet,
    sheet_idx: usize,
    rect: Rect,
    expected_cells: &[PortableAxisCell],
    palette: &[(CellStyle, StyleExtras)],
) -> bool {
    let expected_map: HashMap<(u32, u32), &PortableAxisCell> = expected_cells
        .iter()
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

        let old_rows = find_subtotal_summary_rows(sh, region.0 + 1, region.2, region.1, region.3);
        let will_delete_old = match intent {
            SubtotalIntent::Remove { .. } => !old_rows.is_empty(),
            SubtotalIntent::Apply { opts, .. } => opts.replace_existing && !old_rows.is_empty(),
        };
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
        }
        if will_delete_old {
            let old_intervals = coalesce_sorted_rows(&old_rows);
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

        // Check structural-only post-Phase-A/B workbook to capture compact `after_row_levels` & `after_row_breaks`.
        let mut after_struct_only = wb.clone();
        if !delete_intervals.is_empty() {
            crate::structural::delete_row_intervals_wb(&mut after_struct_only, sheet, &delete_intervals);
        }
        if !insert_positions.is_empty() {
            crate::structural::insert_subtotal_rows(&mut after_struct_only, sheet, &insert_positions);
        }
        let after_row_levels = diff_level_runs(
            &after_struct_only.sheets[sheet].row_levels,
            &after.sheets[sheet].row_levels,
        );
        let after_row_breaks = (after_struct_only.sheets[sheet].page.row_breaks
            != after.sheets[sheet].page.row_breaks)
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
        let undo = PortableStructuralUndoDelta::capture(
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
        serde_json::to_vec(self).is_ok_and(|b| b.len() <= MAX_ROOM_TX_WIRE_JSON_BYTES)
    }

    fn undo_delete_intervals_for(insert_positions: &[u32]) -> Vec<(u32, u32)> {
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
        let undo_dels = Self::undo_delete_intervals_for(&self.insert_positions);
        undo_dels.iter().any(|&(lo, hi)| row >= lo && row <= hi)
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
            }
            if !self.delete_intervals.is_empty() {
                crate::room_tx::validate_delete_row_intervals_on_workbook(
                    wb,
                    self.sheet,
                    &self.delete_intervals,
                )?;
            }
            if !self.insert_positions.is_empty() {
                let mut check_wb = wb.clone();
                if !self.delete_intervals.is_empty() {
                    crate::structural::delete_row_intervals_wb(
                        &mut check_wb,
                        self.sheet,
                        &self.delete_intervals,
                    );
                }
                CoordTransform::from_multi_insert(
                    self.sheet,
                    Axis::Row,
                    self.insert_positions.clone(),
                )
                .preflight(&check_wb)
                .map_err(|e| e.message().to_string())?;
            }
        } else {
            let undo_dels = Self::undo_delete_intervals_for(&self.insert_positions);
            let reinserts = Self::undo_reinsert_positions_for(&self.delete_intervals);
            if let Some(prot) = sh.protection.as_ref().filter(|p| p.sheet) {
                if !undo_dels.is_empty() && !prot.can(ProtOp::DeleteRows) {
                    return Err("工作表已受保护，不允许撤销分类汇总插入的行".into());
                }
                if !reinserts.is_empty() && !prot.can(ProtOp::InsertRows) {
                    return Err("工作表已受保护，不允许恢复被删除的分类汇总行".into());
                }
            }
            if !undo_dels.is_empty() {
                crate::room_tx::validate_delete_row_intervals_on_workbook(
                    wb,
                    self.sheet,
                    &undo_dels,
                )?;
            }
            if !reinserts.is_empty() {
                let mut check_wb = wb.clone();
                if !undo_dels.is_empty() {
                    crate::structural::delete_row_intervals_wb(
                        &mut check_wb,
                        self.sheet,
                        &undo_dels,
                    );
                }
                CoordTransform::from_multi_insert(self.sheet, Axis::Row, reinserts)
                    .preflight(&check_wb)
                    .map_err(|e| e.message().to_string())?;
            }
        }
        Ok(())
    }

    fn forward_plan_matches(&self, fresh: &Self) -> bool {
        if fresh.delete_intervals != self.delete_intervals
            || fresh.insert_positions != self.insert_positions
            || fresh.after_row_levels != self.after_row_levels
            || fresh.after_row_breaks != self.after_row_breaks
            || fresh.written_cells.len() != self.written_cells.len()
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
        let sh = &wb.sheets[self.sheet];
        if forward {
            // Verify re-planning `self.intent` on live `wb` produces identical structural steps & written cells.
            let Ok(fresh) = Self::prepare(wb, &self.intent) else {
                return false;
            };
            self.forward_plan_matches(&fresh)
        } else {
            // Undo CAS: verify every inserted subtotal row still contains ONLY our `written_cells`
            // (so deleting those rows never wipes a collaborator's edits inside a subtotal row!).
            let undo_dels = Self::undo_delete_intervals_for(&self.insert_positions);
            for &(lo, hi) in &undo_dels {
                let rect = (lo, 0, hi, MAX_COLS - 1);
                if !slice_cells_match_expected(
                    wb,
                    sh,
                    self.sheet,
                    rect,
                    &self.written_cells,
                    &self.style_palette,
                ) {
                    return false;
                }
                let in_rect = |r: u32, _c: u32| r >= lo && r <= hi;
                if sh.notes.keys().any(|k| in_rect(k.row, k.col))
                    || sh.threads.keys().any(|k| in_rect(k.row, k.col))
                    || sh.rich.keys().any(|&(r, c)| in_rect(r, c))
                    || sh.hyperlinks.keys().any(|&(r, c)| in_rect(r, c))
                {
                    return false;
                }
            }
            true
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
        self.forward_plan_matches(&fresh).then_some(fresh)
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

            let tx_patch = TxPatch::AxisStructural(patch.clone());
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
        let tx_patch = TxPatch::Subtotal(patch.clone());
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
}
