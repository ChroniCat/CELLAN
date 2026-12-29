//! Declarative cell-attribute transfer policy, compact interval transfer plans,
//! and execution-strategy selection shared across paste, sparse paste, paste
//! special, cut/move, whole-column paste, fill/drag, and table auto-expansion.
//!
//! ## Three-Layer Architecture (M3a)
//! 1. [`CellTransferPolicy`]: compile-time exhaustive contract matrix mapping
//!    every `(TransferOpKind, CellAttribute)` pair to an [`AttributeTransferMode`].
//!    Adding a new [`CellAttribute`] variant fails compilation until every
//!    [`TransferOpKind`] explicitly declares its rule.
//! 2. [`CellTransferPlan`]: pure, compact geometry descriptor covering source
//!    and destination ranges, tiling periods, transpose, skip-blanks / gap-fill
//!    masks, and filtered visible-row intervals (`O(hidden_intervals)` memory,
//!    never materializing million-cell edit vectors).
//! 3. Executors (in `app` and `sheetcore`): keep sparse storage, interval
//!    coalescing, and CoW sheet-snapshot batching while reading all attribute
//!    decisions and range mappings from Layers 1 & 2.

use crate::layout::HiddenIndices;
use crate::model::{Cell, Sheet};
use crate::sync::{MAX_COLS, MAX_ROWS};

mod axis;
pub use axis::{AxisCopy, AxisInputs};
mod coverage;
pub use coverage::{RegionCoverage, region_coverage};
mod native;
pub(crate) use native::NativeAssets;
pub use native::{CopiedNative, NativePlacement};

/// Inclusive 0-based rectangle `(top_row, left_col, bottom_row, right_col)`.
pub type Rect = (u32, u32, u32, u32);

/// True only for a complete dimension of a normalized, in-bounds selection.
/// Row and column work budgets are independent from whole-axis semantics.
#[inline]
pub const fn covers_all_rows(top: u32, bottom: u32) -> bool {
    top == 0 && bottom == MAX_ROWS - 1
}

#[inline]
pub const fn covers_all_columns(left: u32, right: u32) -> bool {
    left == 0 && right == MAX_COLS - 1
}

/// Copy-time character runs keyed by compact clipboard offsets (after filtering).
pub type CopiedRuns = crate::model::CellMetadata<(u32, u32), Vec<crate::richtext::RichRun>>;

/// Physical shape retained with the internal clipboard. Cached numbers
/// remain in the original cell stream, including for a later Paste Values.
#[derive(Clone, Debug, Default)]
pub struct CopiedSpills(pub(crate) Vec<CopiedGroup>);

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct CopiedGroup {
    pub(crate) rect: Rect,
    pub(crate) fixed: bool,
    // An uncalculated fixed formula (or a one-cell CSE) still owns its
    // rectangle, but has no derived cells to bind or restore.
    pub(crate) cached: bool,
}

impl CopiedGroup {
    pub(crate) fn anchor(self) -> crate::model::CellRef {
        crate::model::CellRef::new(self.rect.0, self.rect.1)
    }

    pub(crate) fn shape(self) -> (u32, u32) {
        (self.rect.2 - self.rect.0 + 1, self.rect.3 - self.rect.1 + 1)
    }

    pub(crate) fn tails(self) -> impl Iterator<Item = crate::model::CellRef> {
        let (r, c, b, d) = self.rect;
        (r..=b)
            .flat_map(move |y| (c..=d).map(move |x| crate::model::CellRef::new(y, x)))
            .skip(1)
            .take(if self.cached { usize::MAX } else { 0 })
    }
}

impl CopiedSpills {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The caller supplies the actual formula-export decision. An unowned
    /// literal of the same amount must never become a generated result.
    pub fn capture(
        sheet: &Sheet,
        (r1, c1, r2, c2): Rect,
        mut copied_formula: impl FnMut(u32, u32) -> bool,
    ) -> Self {
        use crate::model::CellRef;
        if r1 > r2
            || c1 > c2
            || r2 >= MAX_ROWS
            || c2 >= MAX_COLS
            || sheet.spill_shapes.is_empty()
            || sheet.spilled.is_empty()
        {
            return Self::default();
        }
        let mut groups = Vec::new();
        let mut inspect = |anchor: CellRef, (h, w): (u32, u32)| {
            let (r, c) = (anchor.row, anchor.col);
            if !(r1..=r2).contains(&r)
                || !(c1..=c2).contains(&c)
                || h == 0
                || w == 0
                || (h == 1 && w == 1)
                || h - 1 > r2 - r
                || w - 1 > c2 - c
                || u64::from(h) * u64::from(w) > sheet.spilled.len() as u64 + 1
                || sheet
                    .formula_of(r, c)
                    .is_none_or(crate::formula::is_table_formula)
                || !copied_formula(r, c)
            {
                return;
            }
            let group = CopiedGroup {
                rect: (r, c, r + h - 1, c + w - 1),
                fixed: false,
                cached: true,
            };
            if group.tails().all(|key| sheet.spilled.contains(&key)) {
                groups.push(group);
            }
        };
        let area = u64::from(r2 - r1 + 1) * u64::from(c2 - c1 + 1);
        if area < sheet.spill_shapes.len() as u64 {
            for r in r1..=r2 {
                for c in c1..=c2 {
                    let k = CellRef::new(r, c);
                    if let Some(&shape) = sheet.spill_shapes.get(&k) {
                        inspect(k, shape);
                    }
                }
            }
        } else {
            for (&anchor, &shape) in sheet.spill_shapes.iter() {
                inspect(anchor, shape);
            }
        }
        if !groups.is_empty() && !sheet.arrays.is_empty() {
            // Match only the copied anchors, without a workbook-wide map.
            let index: std::collections::HashMap<_, _> = groups
                .iter()
                .enumerate()
                .map(|(i, group)| (group.anchor(), i))
                .collect();
            for &(anchor, rect) in &sheet.arrays {
                if let Some(&i) = index.get(&anchor) {
                    groups[i].fixed = groups[i].rect == rect;
                }
            }
        }
        Self(groups)
    }

    /// Include fixed declarations even before the first F9. Cached values
    /// and the fixed bounds are independent parts of the source.
    pub fn capture_for_copy(
        sheet: &Sheet,
        rect: Rect,
        mut copied: impl FnMut(u32, u32, u32, u32) -> bool,
    ) -> Self {
        let mut clips = Self::capture(sheet, rect, |r, c| {
            let (h, w) = sheet.spill_shapes[&crate::CellRef::new(r, c)];
            copied(r, c, h, w)
        });
        if sheet.arrays.is_empty() {
            return clips;
        }
        let (r1, c1, r2, c2) = rect;
        let mut included: std::collections::HashSet<_> =
            clips.0.iter().map(|g| g.anchor()).collect();
        for &(a, area @ (r, c, b, d)) in &sheet.arrays {
            if (a.row, a.col) != (r, c)
                || r > b
                || c > d
                || b >= MAX_ROWS
                || d >= MAX_COLS
                || r < r1
                || c < c1
                || b > r2
                || d > c2
                || included.contains(&a)
                || sheet
                    .formula_of(r, c)
                    .is_none_or(crate::formula::is_table_formula)
                || !copied(r, c, b - r + 1, d - c + 1)
            {
                continue;
            }
            if (r, c) != (b, d)
                && sheet.iter_rect_views(area).any(|(p, _)| {
                    (p.row, p.col) != (r, c)
                        && sheet
                            .authored_input(p.row, p.col)
                            .is_some_and(|v| !v.is_blank())
                })
            {
                continue;
            }
            included.insert(a);
            clips.0.push(CopiedGroup {
                rect: area,
                fixed: true,
                cached: false,
            });
        }
        clips
    }

    /// Only intact source rectangles with the same physical shape at the
    /// destination can carry a cached footprint. No dense transfer matrix.
    pub fn aligned(&self, plan: &CellTransferPlan) -> Option<PasteSpills> {
        if !plan.policy.carries_dynamic_declaration() {
            return Some(PasteSpills::default());
        }
        self.aligned_for_paste_option(plan)
    }

    /// Preserve source proof for a later switch from Values to Formulas.
    pub fn aligned_for_paste_option(&self, plan: &CellTransferPlan) -> Option<PasteSpills> {
        let mut result = PasteSpills::default();
        if self.0.is_empty() {
            return Some(result);
        }
        if plan.transpose
            || plan.skip_blanks
            || plan.write_mask.is_some()
            || plan.repeat_rows == 0
            || plan.repeat_cols == 0
            || plan.tile_height != plan.src_rows.len()
            || plan.tile_width != plan.src_cols.len()
            || plan.tile_height.checked_mul(plan.repeat_rows)? != plan.dest_height()
            || plan.tile_width.checked_mul(plan.repeat_cols)? != plan.dest_width()
            || ((plan.repeat_rows > 1 || plan.repeat_cols > 1)
                && plan.dest_area() > crate::undo::MAX_DENSE_RECT_KEYS as u64)
            || plan.dst_col.checked_add(plan.dest_width())? > MAX_COLS
        {
            return None;
        }
        for axis in [&plan.src_rows, &plan.src_cols] {
            if let SourceAxis::Explicit(items) = axis
                && !items.windows(2).all(|w| w[0] < w[1])
            {
                return None;
            }
        }
        for &group in &self.0 {
            let (r, c, b, d) = group.rect;
            let (i, j) = (plan.src_rows.index_of(r)?, plan.src_cols.index_of(c)?);
            let (k, l) = (plan.src_rows.index_of(b)?, plan.src_cols.index_of(d)?);
            if k.checked_sub(i)? != b - r || l.checked_sub(j)? != d - c {
                return None;
            }
            for row in 0..plan.repeat_rows {
                let base = row * plan.tile_height;
                let (top, bottom) = (plan.dest_row_at(base + i), plan.dest_row_at(base + k));
                if bottom.checked_sub(top)? != b - r {
                    return None;
                }
                for col in 0..plan.repeat_cols {
                    let start = col * plan.tile_width;
                    let left = plan.dest_col_at(start + j);
                    let right = plan.dest_col_at(start + l);
                    result.0.push(CopiedGroup {
                        rect: (top, left, bottom, right),
                        ..group
                    });
                }
            }
        }
        Some(result)
    }

    /// Project the *same* complete source groups through the already-resolved
    /// multi-selection. Never bridge a filter gap or merge adjacent replicas.
    pub fn aligned_multi(
        &self,
        target: &MultiPasteTarget,
        coords: &[Vec<(u32, u32)>],
    ) -> Option<PasteSpills> {
        let mut result = PasteSpills::default();
        if self.is_empty() {
            return Some(result);
        }
        let first = coords.first()?;
        let (h, w) = (coords.len() as u32, first.len() as u32);
        if w == 0
            || target.cell_count() > crate::undo::MAX_DENSE_RECT_KEYS as u64
            || coords.iter().any(|row| row.len() != first.len())
            || !coords.windows(2).all(|pair| pair[0][0].0 < pair[1][0].0)
            || !first.windows(2).all(|pair| pair[0].1 < pair[1].1)
        {
            return None;
        }
        let copies = target.cell_count() / (u64::from(h) * u64::from(w));
        if copies == 0 || self.0.len() as u64 * copies > target.cell_count() {
            return None;
        }
        for &group in &self.0 {
            let (r, c, b, d) = group.rect;
            let i = coords.binary_search_by_key(&r, |row| row[0].0).ok()?;
            let j = first.binary_search_by_key(&c, |p| p.1).ok()?;
            let (dh, dw) = group.shape();
            let k = i + (dh - 1) as usize;
            let l = j + (dw - 1) as usize;
            if coords.get(k)?.get(l)? != &(b, d) {
                return None;
            }
            let compact = (i as u32, j as u32, k as u32, l as u32);
            let start = result.0.len();
            for (y, x, end_y, end_x) in target.map_source_rects(&[compact], (h, w), false, None) {
                // map_source_rects may coalesce a full-height or full-width
                // tile. Split only on exact multiples of the original shape.
                if (end_y - y + 1) % dh != 0 || (end_x - x + 1) % dw != 0 {
                    return None;
                }
                for top in (y..=end_y).step_by(dh as usize) {
                    for left in (x..=end_x).step_by(dw as usize) {
                        result.0.push(CopiedGroup {
                            rect: (top, left, top + dh - 1, left + dw - 1),
                            ..group
                        });
                    }
                }
            }
            if (result.0.len() - start) as u64 != copies {
                return None;
            }
        }
        Some(result)
    }

    pub fn aligned_tail_clears(
        &self,
        plan: &CellTransferPlan,
    ) -> Option<crate::model::CellJournal> {
        let mut result = crate::model::CellJournal::default();
        for group in self.aligned(plan)?.0 {
            if !group.cached {
                continue;
            }
            let (top, left, bottom, right) = group.rect;
            if left < right {
                result.insert_rect(top, left + 1, top, right);
            }
            if top < bottom {
                result.insert_rect(top + 1, left, bottom, right);
            }
        }
        Some(result)
    }
}

/// Bound to one accepted internal transfer. A caller must retain every
/// target coordinate in the write, protection, style and clear sets.
#[derive(Clone, Debug, Default)]
pub struct PasteSpills(pub(crate) Vec<CopiedGroup>);

impl PasteSpills {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Complete the existing overwrite plan. Never called for a cut: its
    /// source and destination declarations are owned by ArrayEdit::plan_move.
    pub fn add_copied_arrays(
        &self,
        sheet: usize,
        target: &Sheet,
        overwrite: &mut Option<crate::undo::ArrayEdit>,
        shared: bool,
    ) -> Result<(), &'static str> {
        if !self.0.iter().any(|g| g.fixed) {
            return Ok(());
        }
        let edit = overwrite.get_or_insert_with(|| crate::undo::ArrayEdit {
            sheet,
            before: target.arrays.clone(),
            after: target.arrays.clone(),
        });
        edit.after.extend(
            self.0
                .iter()
                .filter(|g| g.fixed)
                .map(|g| (g.anchor(), g.rect)),
        );
        edit.after = crate::peer_meta::canonical_legacy_arrays(&edit.after);
        if crate::peer_meta::canonical_legacy_arrays(&edit.before) == edit.after {
            *overwrite = None;
        } else if shared && !crate::peer_meta::valid_legacy_arrays_list(&edit.after, true) {
            return Err("共享工作表中的数组公式过多，请缩小复制范围");
        }
        Ok(())
    }

    /// The existing writers have already landed all cells (including the
    /// cached numbers) and removed any prior blockers. Bind those results to
    /// the new owner before history capture, save or room diff reads inputs.
    pub fn bind_written_results(&self, sheet: &mut Sheet) {
        for &group in &self.0 {
            if !group.cached {
                continue;
            }
            let anchor = group.anchor();
            if sheet.formula_of(anchor.row, anchor.col).is_none() {
                continue;
            }
            sheet.spill_shapes.insert(anchor, group.shape());
            for key in group.tails() {
                sheet.restore_cell_from_history(key.row, key.col, None, Some(true));
            }
        }
    }
}

// ============================================================================
// Layer 1: Exhaustive Attribute Contract Matrix
// ============================================================================

/// All cell-bound and range-bound attribute classes that participate in
/// clipboard, fill, drag, clear, and table-expansion transfers.
///
/// Adding any new variant here is intentionally a compile-time breaking change
/// for [`transfer_mode`] and [`CellTransferPolicy::mode_for`] so no transfer
/// entry point can silently drift.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CellAttribute {
    /// Cached / literal cell value (`Value`).
    Value,
    /// Cell formula text (`Cell::formula`) and reference semantics.
    Formula,
    /// Cell style (`StyleId` / `CellStyle`, borders, number format).
    Style,
    /// Data validation rules (`Sheet::dv`).
    DataValidation,
    /// Conditional formatting rules (`Sheet::cf`).
    ConditionalFormat,
    /// Character-level rich text runs (`Value::RichText` & `Sheet::rich`).
    RichText,
    /// Legacy notes and threaded comments (`Sheet::notes`, `Sheet::threads`).
    Comment,
    /// Cell hyperlinks (`Sheet::hyperlinks`).
    Hyperlink,
    /// Merged cell rectangles (`Sheet::merges`).
    Merge,
    /// Dynamic array declarations and spill ownership (`declared_dynamic_formulas` / `spilled`).
    DynamicArray,
}

impl CellAttribute {
    /// Complete ordered list of all 10 cell attribute classes.
    pub const ALL: [Self; 10] = [
        Self::Value,
        Self::Formula,
        Self::Style,
        Self::DataValidation,
        Self::ConditionalFormat,
        Self::RichText,
        Self::Comment,
        Self::Hyperlink,
        Self::Merge,
        Self::DynamicArray,
    ];

    /// Exhaustive zero-based index matching [`Self::ALL`].
    pub const fn index(self) -> usize {
        match self {
            Self::Value => 0,
            Self::Formula => 1,
            Self::Style => 2,
            Self::DataValidation => 3,
            Self::ConditionalFormat => 4,
            Self::RichText => 5,
            Self::Comment => 6,
            Self::Hyperlink => 7,
            Self::Merge => 8,
            Self::DynamicArray => 9,
        }
    }

    /// Human-readable name for diagnostics and tests.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Value => "Value",
            Self::Formula => "Formula",
            Self::Style => "Style",
            Self::DataValidation => "DataValidation",
            Self::ConditionalFormat => "ConditionalFormat",
            Self::RichText => "RichText",
            Self::Comment => "Comment",
            Self::Hyperlink => "Hyperlink",
            Self::Merge => "Merge",
            Self::DynamicArray => "DynamicArray",
        }
    }
}

/// How a single [`CellAttribute`] participates in a transfer operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AttributeTransferMode {
    /// Copy from source to destination, overwriting destination.
    Copy,
    /// Leave destination attribute untouched.
    Preserve,
    /// Relocate from source to destination, clearing source.
    Move,
    /// Explicitly clear destination attribute without copying from source.
    Clear,
    /// Copy from source only where destination currently lacks this attribute
    /// (e.g. `TableAutoExpand` preserving independently configured validations).
    FillMissingOnly,
    /// Flatten source formula / rich text into plain cached value.
    EvaluateToValue,
    /// Copy while translating relative references / coordinates from source to destination.
    Remap,
    /// Copy only the number format sub-property of `Style`, preserving other style fields.
    CopyNumberFormatOnly,
    /// Copy `Style` while clearing all cell borders ("All except borders").
    CopyWithoutBorders,
    /// Check for structural conflict (merges / dynamic array spills) without copying.
    CheckConflict,
}

impl AttributeTransferMode {
    /// Whether this mode may mutate the destination sheet for this attribute.
    #[inline]
    pub const fn writes_destination(self) -> bool {
        match self {
            Self::Preserve | Self::CheckConflict => false,
            Self::Copy
            | Self::Move
            | Self::Clear
            | Self::FillMissingOnly
            | Self::EvaluateToValue
            | Self::Remap
            | Self::CopyNumberFormatOnly
            | Self::CopyWithoutBorders => true,
        }
    }

    /// Whether this mode reads attribute data from the source range.
    #[inline]
    pub const fn copies_from_source(self) -> bool {
        match self {
            Self::Preserve | Self::Clear | Self::CheckConflict => false,
            Self::Copy
            | Self::Move
            | Self::FillMissingOnly
            | Self::EvaluateToValue
            | Self::Remap
            | Self::CopyNumberFormatOnly
            | Self::CopyWithoutBorders => true,
        }
    }

    /// Whether this mode clears/moves the attribute out of the source range.
    #[inline]
    pub const fn clears_source(self) -> bool {
        match self {
            Self::Move => true,
            Self::Copy
            | Self::Preserve
            | Self::Clear
            | Self::FillMissingOnly
            | Self::EvaluateToValue
            | Self::Remap
            | Self::CopyNumberFormatOnly
            | Self::CopyWithoutBorders
            | Self::CheckConflict => false,
        }
    }

    /// Whether destination keeps its existing attribute unchanged.
    #[inline]
    pub const fn preserves_destination(self) -> bool {
        match self {
            Self::Preserve | Self::CheckConflict => true,
            Self::Copy
            | Self::Move
            | Self::Clear
            | Self::FillMissingOnly
            | Self::EvaluateToValue
            | Self::Remap
            | Self::CopyNumberFormatOnly
            | Self::CopyWithoutBorders => false,
        }
    }

    /// Whether destination only fills gaps and never overwrites existing entries.
    #[inline]
    pub const fn fills_missing_only(self) -> bool {
        matches!(self, Self::FillMissingOnly)
    }

    /// Whether this mode enforces structural conflict checks (merges / array spills).
    #[inline]
    pub const fn checks_conflict(self) -> bool {
        matches!(self, Self::Remap | Self::Move | Self::CheckConflict | Self::Copy)
    }
}

/// Canonical cell-transfer operation kinds across all CELLAN editing entry points.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TransferOpKind {
    /// Ordinary Ctrl+V, Paste Special -> All (`ps_kind = 0`), whole-column full paste.
    PasteAll,
    /// Paste Values (Ctrl+Shift+V, `ps_kind = 1`, whole-column values paste).
    PasteValues,
    /// Paste Special -> Formulas (`ps_kind = 2`).
    PasteFormulas,
    /// Paste Special -> Formats (`ps_kind = 3`).
    PasteFormats,
    /// Paste Special -> All except borders (`ps_kind = 4`).
    PasteAllExceptBorders,
    /// Paste Special -> Values and number formats (`ps_kind = 6`).
    PasteValuesAndNumberFormats,
    /// Paste Special -> Formulas and number formats (`ps_kind = 7`).
    PasteFormulasAndNumberFormats,
    /// Paste Special -> Comments / Notes only (`ps_kind = 8`).
    PasteComments,
    /// Paste Special -> Data Validation only (`ps_kind = 9`).
    PasteValidation,
    /// External plain-text / TSV paste (writes parsed values/verbatim formulas, preserves styles/rules).
    PastePlainText,
    /// Ctrl+D / Ctrl+R / Fill handle default fill.
    Fill,
    /// Fill handle -> Formats only.
    FillFormatsOnly,
    /// Fill handle -> Values without formatting.
    FillValuesOnly,
    /// Cut + Paste (All) or selection border drag-move.
    CutMove,
    /// Cut + Paste Values (`clip.cut && values_only`).
    CutPasteValues,
    /// Ctrl+Drag selection copy.
    DragCopy,
    /// Structured table auto-expansion (`TableGrowth`).
    TableAutoExpand,
    /// Clear Contents (Delete).
    ClearContents,
    /// Clear Formats.
    ClearFormats,
    /// Clear All (contents, formats, comments, validations).
    ClearAll,
}

impl TransferOpKind {
    /// Complete ordered list of all transfer operation kinds.
    pub const ALL: [Self; 20] = [
        Self::PasteAll,
        Self::PasteValues,
        Self::PasteFormulas,
        Self::PasteFormats,
        Self::PasteAllExceptBorders,
        Self::PasteValuesAndNumberFormats,
        Self::PasteFormulasAndNumberFormats,
        Self::PasteComments,
        Self::PasteValidation,
        Self::PastePlainText,
        Self::Fill,
        Self::FillFormatsOnly,
        Self::FillValuesOnly,
        Self::CutMove,
        Self::CutPasteValues,
        Self::DragCopy,
        Self::TableAutoExpand,
        Self::ClearContents,
        Self::ClearFormats,
        Self::ClearAll,
    ];

    /// Resolve the Paste Special dialog `ps_kind` code (`0..=4, 6..=9`).
    /// Returns `None` for `ps_kind == 5` (column widths, which is sheet layout metadata).
    pub const fn from_paste_special_kind(ps_kind: u8) -> Option<Self> {
        match ps_kind {
            0 => Some(Self::PasteAll),
            1 => Some(Self::PasteValues),
            2 => Some(Self::PasteFormulas),
            3 => Some(Self::PasteFormats),
            4 => Some(Self::PasteAllExceptBorders),
            5 => None,
            6 => Some(Self::PasteValuesAndNumberFormats),
            7 => Some(Self::PasteFormulasAndNumberFormats),
            8 => Some(Self::PasteComments),
            9 => Some(Self::PasteValidation),
            _ => Some(Self::PasteAll),
        }
    }

    /// Resolve an ordinary or sparse paste from `(cut, values_only, plain_text)`.
    pub const fn for_paste(cut: bool, values_only: bool, plain_text: bool) -> Self {
        match (cut, values_only, plain_text) {
            (true, true, _) => Self::CutPasteValues,
            (true, false, _) => Self::CutMove,
            (false, _, true) => Self::PastePlainText,
            (false, true, false) => Self::PasteValues,
            (false, false, false) => Self::PasteAll,
        }
    }

    /// Human-readable operation label.
    pub const fn label(self) -> &'static str {
        match self {
            Self::PasteAll => "PasteAll",
            Self::PasteValues => "PasteValues",
            Self::PasteFormulas => "PasteFormulas",
            Self::PasteFormats => "PasteFormats",
            Self::PasteAllExceptBorders => "PasteAllExceptBorders",
            Self::PasteValuesAndNumberFormats => "PasteValuesAndNumberFormats",
            Self::PasteFormulasAndNumberFormats => "PasteFormulasAndNumberFormats",
            Self::PasteComments => "PasteComments",
            Self::PasteValidation => "PasteValidation",
            Self::PastePlainText => "PastePlainText",
            Self::Fill => "Fill",
            Self::FillFormatsOnly => "FillFormatsOnly",
            Self::FillValuesOnly => "FillValuesOnly",
            Self::CutMove => "CutMove",
            Self::CutPasteValues => "CutPasteValues",
            Self::DragCopy => "DragCopy",
            Self::TableAutoExpand => "TableAutoExpand",
            Self::ClearContents => "ClearContents",
            Self::ClearFormats => "ClearFormats",
            Self::ClearAll => "ClearAll",
        }
    }
}

/// Compile-time exhaustive transfer contract lookup.
///
/// Every `(TransferOpKind, CellAttribute)` cell is explicitly enumerated with
/// **zero** wildcard `_` arms so adding any new [`CellAttribute`] or
/// [`TransferOpKind`] triggers an immediate compiler error everywhere a rule
/// must be decided.
pub const fn transfer_mode(op: TransferOpKind, attr: CellAttribute) -> AttributeTransferMode {
    use AttributeTransferMode as M;
    use CellAttribute as A;
    use TransferOpKind as Op;

    match op {
        Op::PasteAll => match attr {
            A::Value => M::Copy,
            A::Formula => M::Remap,
            A::Style => M::Copy,
            A::DataValidation => M::Copy,
            A::ConditionalFormat => M::Copy,
            A::RichText => M::Copy,
            A::Comment => M::Copy,
            A::Hyperlink => M::Preserve,
            A::Merge => M::Remap,
            A::DynamicArray => M::Copy,
        },
        Op::PasteValues => match attr {
            A::Value => M::EvaluateToValue,
            A::Formula => M::EvaluateToValue,
            A::Style => M::Preserve,
            A::DataValidation => M::Preserve,
            A::ConditionalFormat => M::Preserve,
            A::RichText => M::Clear,
            A::Comment => M::Preserve,
            A::Hyperlink => M::Preserve,
            A::Merge => M::Preserve,
            A::DynamicArray => M::Clear,
        },
        Op::PasteFormulas => match attr {
            A::Value => M::Copy,
            A::Formula => M::Remap,
            A::Style => M::Preserve,
            A::DataValidation => M::Preserve,
            A::ConditionalFormat => M::Preserve,
            A::RichText => M::Clear,
            A::Comment => M::Preserve,
            A::Hyperlink => M::Preserve,
            A::Merge => M::Preserve,
            A::DynamicArray => M::Copy,
        },
        Op::PasteFormats => match attr {
            A::Value => M::Preserve,
            A::Formula => M::Preserve,
            A::Style => M::Copy,
            A::DataValidation => M::Preserve,
            A::ConditionalFormat => M::Copy,
            A::RichText => M::Preserve,
            A::Comment => M::Preserve,
            A::Hyperlink => M::Preserve,
            A::Merge => M::Preserve,
            A::DynamicArray => M::Preserve,
        },
        Op::PasteAllExceptBorders => match attr {
            A::Value => M::Copy,
            A::Formula => M::Remap,
            A::Style => M::CopyWithoutBorders,
            A::DataValidation => M::Copy,
            A::ConditionalFormat => M::Copy,
            A::RichText => M::Copy,
            A::Comment => M::Copy,
            A::Hyperlink => M::Preserve,
            A::Merge => M::Preserve,
            A::DynamicArray => M::Copy,
        },
        Op::PasteValuesAndNumberFormats => match attr {
            A::Value => M::EvaluateToValue,
            A::Formula => M::EvaluateToValue,
            A::Style => M::CopyNumberFormatOnly,
            A::DataValidation => M::Preserve,
            A::ConditionalFormat => M::Preserve,
            A::RichText => M::Clear,
            A::Comment => M::Preserve,
            A::Hyperlink => M::Preserve,
            A::Merge => M::Preserve,
            A::DynamicArray => M::Clear,
        },
        Op::PasteFormulasAndNumberFormats => match attr {
            A::Value => M::Copy,
            A::Formula => M::Remap,
            A::Style => M::CopyNumberFormatOnly,
            A::DataValidation => M::Preserve,
            A::ConditionalFormat => M::Preserve,
            A::RichText => M::Clear,
            A::Comment => M::Preserve,
            A::Hyperlink => M::Preserve,
            A::Merge => M::Preserve,
            A::DynamicArray => M::Copy,
        },
        Op::PasteComments => match attr {
            A::Value => M::Preserve,
            A::Formula => M::Preserve,
            A::Style => M::Preserve,
            A::DataValidation => M::Preserve,
            A::ConditionalFormat => M::Preserve,
            A::RichText => M::Preserve,
            A::Comment => M::Copy,
            A::Hyperlink => M::Preserve,
            A::Merge => M::Preserve,
            A::DynamicArray => M::Preserve,
        },
        Op::PasteValidation => match attr {
            A::Value => M::Preserve,
            A::Formula => M::Preserve,
            A::Style => M::Preserve,
            A::DataValidation => M::Copy,
            A::ConditionalFormat => M::Preserve,
            A::RichText => M::Preserve,
            A::Comment => M::Preserve,
            A::Hyperlink => M::Preserve,
            A::Merge => M::Preserve,
            A::DynamicArray => M::Preserve,
        },
        Op::PastePlainText => match attr {
            A::Value => M::Copy,
            A::Formula => M::Copy,
            A::Style => M::Preserve,
            A::DataValidation => M::Preserve,
            A::ConditionalFormat => M::Preserve,
            A::RichText => M::Clear,
            A::Comment => M::Preserve,
            A::Hyperlink => M::Preserve,
            A::Merge => M::Preserve,
            A::DynamicArray => M::Clear,
        },
        Op::Fill => match attr {
            A::Value => M::Copy,
            A::Formula => M::Remap,
            A::Style => M::Copy,
            A::DataValidation => M::Copy,
            A::ConditionalFormat => M::Preserve,
            A::RichText => M::Copy,
            A::Comment => M::Preserve,
            A::Hyperlink => M::Preserve,
            A::Merge => M::CheckConflict,
            A::DynamicArray => M::CheckConflict,
        },
        Op::FillFormatsOnly => match attr {
            A::Value => M::Preserve,
            A::Formula => M::Preserve,
            A::Style => M::Copy,
            A::DataValidation => M::Copy,
            A::ConditionalFormat => M::Preserve,
            A::RichText => M::Preserve,
            A::Comment => M::Preserve,
            A::Hyperlink => M::Preserve,
            A::Merge => M::Preserve,
            A::DynamicArray => M::Preserve,
        },
        Op::FillValuesOnly => match attr {
            A::Value => M::Copy,
            A::Formula => M::Remap,
            A::Style => M::Preserve,
            A::DataValidation => M::Preserve,
            A::ConditionalFormat => M::Preserve,
            A::RichText => M::Copy,
            A::Comment => M::Preserve,
            A::Hyperlink => M::Preserve,
            A::Merge => M::CheckConflict,
            A::DynamicArray => M::CheckConflict,
        },
        Op::CutMove => match attr {
            A::Value => M::Move,
            A::Formula => M::Move,
            A::Style => M::Move,
            A::DataValidation => M::Move,
            A::ConditionalFormat => M::Move,
            A::RichText => M::Move,
            A::Comment => M::Move,
            A::Hyperlink => M::Move,
            A::Merge => M::Move,
            A::DynamicArray => M::Move,
        },
        Op::CutPasteValues => match attr {
            A::Value => M::EvaluateToValue,
            A::Formula => M::EvaluateToValue,
            A::Style => M::Preserve,
            A::DataValidation => M::Preserve,
            A::ConditionalFormat => M::Preserve,
            A::RichText => M::Clear,
            A::Comment => M::Preserve,
            A::Hyperlink => M::Clear,
            A::Merge => M::Preserve,
            A::DynamicArray => M::Clear,
        },
        Op::DragCopy => match attr {
            A::Value => M::Copy,
            A::Formula => M::Remap,
            A::Style => M::Copy,
            A::DataValidation => M::Copy,
            A::ConditionalFormat => M::Copy,
            A::RichText => M::Copy,
            A::Comment => M::Copy,
            A::Hyperlink => M::Copy,
            A::Merge => M::CheckConflict,
            A::DynamicArray => M::Copy,
        },
        Op::TableAutoExpand => match attr {
            A::Value => M::Preserve,
            A::Formula => M::FillMissingOnly,
            A::Style => M::FillMissingOnly,
            A::DataValidation => M::FillMissingOnly,
            A::ConditionalFormat => M::Preserve,
            A::RichText => M::Preserve,
            A::Comment => M::Preserve,
            A::Hyperlink => M::Preserve,
            A::Merge => M::CheckConflict,
            A::DynamicArray => M::Preserve,
        },
        Op::ClearContents => match attr {
            A::Value => M::Clear,
            A::Formula => M::Clear,
            A::Style => M::Preserve,
            A::DataValidation => M::Preserve,
            A::ConditionalFormat => M::Preserve,
            A::RichText => M::Clear,
            A::Comment => M::Preserve,
            A::Hyperlink => M::Preserve,
            A::Merge => M::Preserve,
            A::DynamicArray => M::Clear,
        },
        Op::ClearFormats => match attr {
            A::Value => M::Preserve,
            A::Formula => M::Preserve,
            A::Style => M::Clear,
            A::DataValidation => M::Preserve,
            A::ConditionalFormat => M::Preserve,
            A::RichText => M::Preserve,
            A::Comment => M::Preserve,
            A::Hyperlink => M::Preserve,
            A::Merge => M::Preserve,
            A::DynamicArray => M::Preserve,
        },
        Op::ClearAll => match attr {
            A::Value => M::Clear,
            A::Formula => M::Clear,
            A::Style => M::Clear,
            A::DataValidation => M::Clear,
            A::ConditionalFormat => M::Preserve,
            A::RichText => M::Clear,
            A::Comment => M::Clear,
            A::Hyperlink => M::Preserve,
            A::Merge => M::Preserve,
            A::DynamicArray => M::Clear,
        },
    }
}

/// Complete declarative policy for one [`TransferOpKind`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CellTransferPolicy {
    pub op: TransferOpKind,
    pub value: AttributeTransferMode,
    pub formula: AttributeTransferMode,
    pub style: AttributeTransferMode,
    pub data_validation: AttributeTransferMode,
    pub conditional_format: AttributeTransferMode,
    pub rich_text: AttributeTransferMode,
    pub comment: AttributeTransferMode,
    pub hyperlink: AttributeTransferMode,
    pub merge: AttributeTransferMode,
    pub dynamic_array: AttributeTransferMode,
}

impl CellTransferPolicy {
    /// Materialize the declarative policy for `op` from [`transfer_mode`].
    pub const fn for_op(op: TransferOpKind) -> Self {
        Self {
            op,
            value: transfer_mode(op, CellAttribute::Value),
            formula: transfer_mode(op, CellAttribute::Formula),
            style: transfer_mode(op, CellAttribute::Style),
            data_validation: transfer_mode(op, CellAttribute::DataValidation),
            conditional_format: transfer_mode(op, CellAttribute::ConditionalFormat),
            rich_text: transfer_mode(op, CellAttribute::RichText),
            comment: transfer_mode(op, CellAttribute::Comment),
            hyperlink: transfer_mode(op, CellAttribute::Hyperlink),
            merge: transfer_mode(op, CellAttribute::Merge),
            dynamic_array: transfer_mode(op, CellAttribute::DynamicArray),
        }
    }

    /// Exhaustive lookup of the transfer mode for `attr`.
    pub const fn mode_for(&self, attr: CellAttribute) -> AttributeTransferMode {
        match attr {
            CellAttribute::Value => self.value,
            CellAttribute::Formula => self.formula,
            CellAttribute::Style => self.style,
            CellAttribute::DataValidation => self.data_validation,
            CellAttribute::ConditionalFormat => self.conditional_format,
            CellAttribute::RichText => self.rich_text,
            CellAttribute::Comment => self.comment,
            CellAttribute::Hyperlink => self.hyperlink,
            CellAttribute::Merge => self.merge,
            CellAttribute::DynamicArray => self.dynamic_array,
        }
    }

    /// Whether cell contents (value and/or formula) are written to the destination.
    #[inline]
    pub const fn writes_cells(&self) -> bool {
        self.value.writes_destination() || self.formula.writes_destination()
    }

    /// Whether destination cell styles are written or cleared.
    #[inline]
    pub const fn writes_styles(&self) -> bool {
        self.style.writes_destination()
    }

    /// Whether destination data validation rules are modified.
    #[inline]
    pub const fn writes_data_validation(&self) -> bool {
        self.data_validation.writes_destination()
    }

    /// Whether destination conditional formatting rules are modified.
    #[inline]
    pub const fn writes_conditional_format(&self) -> bool {
        self.conditional_format.writes_destination()
    }

    /// Whether destination notes and threaded comments are modified.
    #[inline]
    pub const fn writes_comments(&self) -> bool {
        self.comment.writes_destination()
    }

    /// Whether destination hyperlinks are modified.
    #[inline]
    pub const fn writes_hyperlinks(&self) -> bool {
        self.hyperlink.writes_destination()
    }

    /// Whether destination merged regions are written/remapped.
    #[inline]
    pub const fn writes_merges(&self) -> bool {
        self.merge.writes_destination()
    }

    /// Whether declared dynamic array formula flags should be carried from source.
    #[inline]
    pub const fn carries_dynamic_declaration(&self) -> bool {
        matches!(
            self.dynamic_array,
            AttributeTransferMode::Copy | AttributeTransferMode::Move
        )
    }

    /// Whether source formulas are flattened to plain cached values.
    #[inline]
    pub const fn evaluates_formulas_to_values(&self) -> bool {
        matches!(self.formula, AttributeTransferMode::EvaluateToValue)
    }

    /// Whether source formulas undergo relative coordinate translation.
    #[inline]
    pub const fn translates_formulas_relatively(&self) -> bool {
        matches!(
            self.formula,
            AttributeTransferMode::Remap | AttributeTransferMode::FillMissingOnly
        )
    }

    /// Whether formulas & workbook references are relocated as a cut/move.
    #[inline]
    pub const fn relocates_cut_references(&self) -> bool {
        matches!(self.formula, AttributeTransferMode::Move)
    }

    /// Whether the operation clears its source range (cut-paste or drag-move).
    #[inline]
    pub const fn clears_source(&self) -> bool {
        matches!(self.op, TransferOpKind::CutMove | TransferOpKind::CutPasteValues)
    }

    /// Whether source character-level rich text runs are stripped on transfer.
    #[inline]
    pub const fn strips_rich_text(&self) -> bool {
        matches!(
            self.rich_text,
            AttributeTransferMode::Clear | AttributeTransferMode::EvaluateToValue
        )
    }

    /// Whether style transfer clears borders ("All except borders").
    #[inline]
    pub const fn strips_style_borders(&self) -> bool {
        matches!(self.style, AttributeTransferMode::CopyWithoutBorders)
    }

    /// Whether style transfer copies only `CellStyle::format` (number format).
    #[inline]
    pub const fn copies_number_format_only(&self) -> bool {
        matches!(self.style, AttributeTransferMode::CopyNumberFormatOnly)
    }

    /// Whether this policy modifies only metadata/rules without touching cells or styles.
    #[inline]
    pub const fn is_metadata_only(&self) -> bool {
        !self.writes_cells() && !self.writes_styles()
    }

    /// Whether data validation writes must fill gaps only without overwriting existing rules.
    #[inline]
    pub const fn fills_missing_dv_only(&self) -> bool {
        self.data_validation.fills_missing_only()
    }

    /// Whether style writes must fill gaps only without overwriting explicit destination styles.
    #[inline]
    pub const fn fills_missing_style_only(&self) -> bool {
        self.style.fills_missing_only()
    }

    /// Whether formula writes must fill blank destination cells only.
    #[inline]
    pub const fn fills_missing_formula_only(&self) -> bool {
        self.formula.fills_missing_only()
    }

    /// Transform one source cell for destination writing according to `self.value`,
    /// `self.formula`, and `self.rich_text`.
    ///
    /// Returns `None` when the policy preserves destination cell content untouched
    /// (e.g. `PasteFormats`, `PasteComments`, `PasteValidation`, `ClearFormats`).
    pub fn transform_cell(
        &self,
        src: &Cell,
        rewrite_formula: impl FnOnce(&str) -> String,
    ) -> Option<Cell> {
        if !self.writes_cells() {
            return None;
        }
        match (self.value, self.formula) {
            (AttributeTransferMode::Clear, AttributeTransferMode::Clear) => Some(Cell::default()),
            (AttributeTransferMode::EvaluateToValue, AttributeTransferMode::EvaluateToValue) => {
                Some(Cell {
                    value: src.value.without_character_formatting(),
                    formula: None,
                })
            }
            (_, AttributeTransferMode::Remap | AttributeTransferMode::Move) => {
                if let Some(f) = src.formula.as_deref() {
                    let value = if self.strips_rich_text() {
                        src.value.without_character_formatting()
                    } else {
                        src.value.clone()
                    };
                    Some(Cell {
                        value,
                        formula: Some(rewrite_formula(f).into()),
                    })
                } else {
                    let value = if self.strips_rich_text() {
                        src.value.without_character_formatting()
                    } else {
                        src.value.clone()
                    };
                    Some(Cell {
                        value,
                        formula: None,
                    })
                }
            }
            (_, AttributeTransferMode::Copy) => Some(Cell {
                value: if self.strips_rich_text() {
                    src.value.without_character_formatting()
                } else {
                    src.value.clone()
                },
                formula: src.formula.clone(),
            }),
            (AttributeTransferMode::Preserve, AttributeTransferMode::FillMissingOnly) => {
                src.formula.as_deref().map(|f| Cell {
                    value: crate::model::Value::Empty,
                    formula: Some(rewrite_formula(f).into()),
                })
            }
            _ => Some(src.clone()),
        }
    }
}

// ============================================================================
// Layer 2: Compact Interval Geometry & CellTransferPlan
// ============================================================================

/// How filtered / manually hidden rows are excluded when building [`MappedRows`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowFilterMode {
    /// Do not filter any rows (contiguous range).
    None,
    /// Exclude filter/outline hidden rows (`Sheet::hidden_rows`) only.
    FilterHiddenOnly,
    /// When `Sheet::hidden_rows` intersects the range, exclude both
    /// `Sheet::hidden_rows` and `Sheet::hidden_rows_user` (Excel/CELLAN paste semantics).
    FilterAndUserWhenFiltered,
    /// Always exclude both `Sheet::hidden_rows` and `Sheet::hidden_rows_user`,
    /// and zero-height rows, even without an active filter ("Paste Values to Visible Cells").
    AllHidden,
}

/// One contiguous run mapping logical offsets
/// `[logical_start, logical_start + (phys_end - phys_start)]` to physical rows
/// `[phys_start, phys_end]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RowRun {
    pub logical_start: u32,
    pub phys_start: u32,
    pub phys_end: u32,
}

impl RowRun {
    #[inline]
    pub const fn len(self) -> u32 {
        self.phys_end - self.phys_start + 1
    }

    #[inline]
    pub const fn logical_end(self) -> u32 {
        self.logical_start + (self.phys_end - self.phys_start)
    }
}

/// Compact `O(hidden_intervals)` mapping between logical rows `0..len` and
/// physical sheet rows. Handles full 1,048,576-row columns in O(1) memory.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MappedRows {
    runs: Vec<RowRun>,
    total_rows: u32,
    filtered: bool,
}

impl MappedRows {
    /// Contiguous range `[start, start + height - 1]`.
    pub fn contiguous(start: u32, height: u32) -> Option<Self> {
        let end = start.checked_add(height.checked_sub(1)?)?;
        if end >= MAX_ROWS {
            return None;
        }
        Some(Self {
            runs: vec![RowRun {
                logical_start: 0,
                phys_start: start,
                phys_end: end,
            }],
            total_rows: height,
            filtered: false,
        })
    }

    /// Map `height` destination rows starting at `start`, skipping hidden rows
    /// whenever `sh.hidden_rows` intersects `[start, start + height - 1]`.
    pub fn from_sheet_anchor(sh: &Sheet, start: u32, height: u32) -> Option<Self> {
        let end = start.checked_add(height.checked_sub(1)?)?;
        if end >= MAX_ROWS {
            return None;
        }
        if !sh.hidden_rows.intersects_range(start, end) {
            return Some(Self {
                runs: vec![RowRun {
                    logical_start: 0,
                    phys_start: start,
                    phys_end: end,
                }],
                total_rows: height,
                filtered: false,
            });
        }
        let hidden = HiddenIndices::from_intervals(
            sh.hidden_rows
                .intervals()
                .iter()
                .chain(sh.hidden_rows_user.intervals())
                .copied(),
        );
        let mut runs = Vec::new();
        let mut used = 0u32;
        for (first, last) in hidden.complement_in(start, MAX_ROWS - 1) {
            let take = (last - first + 1).min(height - used);
            runs.push(RowRun {
                logical_start: used,
                phys_start: first,
                phys_end: first + take - 1,
            });
            used += take;
            if used == height {
                return Some(Self {
                    runs,
                    total_rows: height,
                    filtered: true,
                });
            }
        }
        None
    }

    /// Map the requested number of visible rows, including explicit and
    /// default zero-height gaps. A finite selection never expands by itself.
    pub fn from_sheet_anchor_visible(sh: &Sheet, start: u32, height: u32) -> Option<Self> {
        let end = start.checked_add(height.checked_sub(1)?)?;
        if end >= MAX_ROWS {
            return None;
        }
        let initial = Self::visible_in_range(sh, start, end, RowFilterMode::AllHidden);
        if initial.len() == height {
            return Some(initial);
        }
        let mut rows = Self::visible_in_range(sh, start, MAX_ROWS - 1, RowFilterMode::AllHidden);
        if rows.len() < height {
            return None;
        }
        let used = rows.runs.partition_point(|run| run.logical_start < height);
        rows.runs.truncate(used);
        let last = rows.runs.last_mut()?;
        last.phys_end = last.phys_start + (height - last.logical_start - 1);
        rows.total_rows = height;
        Some(rows)
    }

    /// Keep positive-height ranges in order. Adjacent positive custom sizes
    /// describe a single contiguous run even when the physical heights differ.
    fn sized_rows(sh: &Sheet, first: u32, last: u32) -> Self {
        if sh.rows.default_size() > 0.0
            && sh.rows.spans().is_empty()
            && !sh.hidden_rows.intersects_range(first, last)
            && !sh.hidden_rows_user.intersects_range(first, last)
        {
            return Self::visible_in_range(sh, first, last, RowFilterMode::None);
        }
        let mut kept: Vec<(u32, u32)> = Vec::new();
        let mut add = |lo: u32, hi: u32| {
            if let Some(prev) = kept.last_mut()
                && prev.1 + 1 == lo
            {
                prev.1 = hi;
            } else {
                kept.push((lo, hi));
            }
        };
        let spans = sh.rows.spans();
        let normal = sh.rows.default_size() > 0.0;
        let mut collect = |lo: u32, hi: u32| {
            let mut pos = lo;
            let i = spans.partition_point(|s| s.end < lo);
            for span in &spans[i..] {
                if span.start > hi {
                    break;
                }
                if normal && pos < span.start {
                    add(pos, span.start - 1);
                }
                let end = hi.min(span.end);
                if span.size > 0.0 {
                    add(span.start.max(lo), end);
                }
                pos = end + 1;
            }
            if normal && pos <= hi {
                add(pos, hi);
            }
        };
        for (a, b) in sh.hidden_rows.complement_in(first, last) {
            if !sh.hidden_rows_user.intersects_range(a, b) {
                collect(a, b);
            } else {
                for (lo, hi) in sh.hidden_rows_user.complement_in(a, b) {
                    collect(lo, hi);
                }
            }
        }
        let filtered = kept.as_slice() != [(first, last)];
        Self::from_intervals_marked(&kept, filtered)
    }

    /// Collect all visible physical row intervals within `[r1, r2]` according to `mode`.
    pub fn visible_in_range(sh: &Sheet, r1: u32, r2: u32, mode: RowFilterMode) -> Self {
        if r1 > r2 || r1 >= MAX_ROWS {
            return Self::default();
        }
        let r2 = r2.min(MAX_ROWS - 1);
        match mode {
            RowFilterMode::None => Self {
                runs: vec![RowRun {
                    logical_start: 0,
                    phys_start: r1,
                    phys_end: r2,
                }],
                total_rows: r2 - r1 + 1,
                filtered: false,
            },
            RowFilterMode::FilterHiddenOnly => {
                if !sh.hidden_rows.intersects_range(r1, r2) {
                    return Self {
                        runs: vec![RowRun {
                            logical_start: 0,
                            phys_start: r1,
                            phys_end: r2,
                        }],
                        total_rows: r2 - r1 + 1,
                        filtered: false,
                    };
                }
                let intervals = sh.hidden_rows.complement_in(r1, r2);
                Self::from_intervals_marked(&intervals, true)
            }
            RowFilterMode::FilterAndUserWhenFiltered => {
                if !sh.hidden_rows.intersects_range(r1, r2) {
                    return Self {
                        runs: vec![RowRun {
                            logical_start: 0,
                            phys_start: r1,
                            phys_end: r2,
                        }],
                        total_rows: r2 - r1 + 1,
                        filtered: false,
                    };
                }
                let filter_vis = sh.hidden_rows.complement_in(r1, r2);
                if sh.hidden_rows_user.is_empty() {
                    return Self::from_intervals_marked(&filter_vis, true);
                }
                let mut combined = Vec::with_capacity(filter_vis.len());
                for (a, b) in filter_vis {
                    combined.extend(sh.hidden_rows_user.complement_in(a, b));
                }
                Self::from_intervals_marked(&combined, true)
            }
            RowFilterMode::AllHidden => Self::sized_rows(sh, r1, r2),
        }
    }

    /// Build from ordered disjoint inclusive physical row intervals `[(top, bottom)]`.
    pub fn from_intervals(intervals: &[(u32, u32)]) -> Self {
        Self::from_intervals_marked(intervals, intervals.len() > 1)
    }

    fn from_intervals_marked(intervals: &[(u32, u32)], filtered: bool) -> Self {
        let mut offset = 0u32;
        let mut runs = Vec::with_capacity(intervals.len());
        for &(top, bottom) in intervals {
            if top > bottom {
                continue;
            }
            runs.push(RowRun {
                logical_start: offset,
                phys_start: top,
                phys_end: bottom,
            });
            offset = offset.saturating_add(bottom - top + 1);
        }
        Self {
            runs,
            total_rows: offset,
            filtered,
        }
    }

    /// Build from an ascending slice of explicit physical rows, coalescing adjacent rows.
    pub fn from_explicit_rows(rows: &[u32]) -> Self {
        let mut runs: Vec<RowRun> = Vec::new();
        for (offset, &row) in rows.iter().enumerate() {
            if let Some(last) = runs.last_mut()
                && last.phys_end.checked_add(1) == Some(row)
            {
                last.phys_end = row;
            } else {
                runs.push(RowRun {
                    logical_start: offset as u32,
                    phys_start: row,
                    phys_end: row,
                });
            }
        }
        Self {
            runs,
            total_rows: rows.len() as u32,
            filtered: true,
        }
    }

    #[inline]
    pub const fn len(&self) -> u32 {
        self.total_rows
    }

    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.total_rows == 0
    }

    #[inline]
    pub const fn is_filtered(&self) -> bool {
        self.filtered
    }

    #[inline]
    pub fn runs(&self) -> &[RowRun] {
        &self.runs
    }

    /// Physical closed intervals `[(phys_start, phys_end)]`.
    pub fn intervals(&self) -> Vec<(u32, u32)> {
        self.runs
            .iter()
            .map(|r| (r.phys_start, r.phys_end))
            .collect()
    }

    #[inline]
    pub fn first_row(&self) -> Option<u32> {
        self.runs.first().map(|r| r.phys_start)
    }

    #[inline]
    pub fn last_row(&self) -> Option<u32> {
        self.runs.last().map(|r| r.phys_end)
    }

    /// Map a logical row offset `0..self.len()` to its physical sheet row in `O(log runs)`.
    #[inline]
    pub fn at(&self, offset: u32) -> u32 {
        let i = self
            .runs
            .partition_point(|r| r.logical_start <= offset)
            .saturating_sub(1);
        let run = self.runs[i];
        run.phys_start + (offset - run.logical_start)
    }

    /// Reverse-lookup a physical sheet row to its logical offset in `O(log runs)`.
    #[inline]
    pub fn logical_of(&self, phys_row: u32) -> Option<u32> {
        let i = self.runs.partition_point(|r| r.phys_start <= phys_row);
        if i == 0 {
            return None;
        }
        let run = self.runs[i - 1];
        (phys_row <= run.phys_end).then(|| run.logical_start + (phys_row - run.phys_start))
    }

    /// Whether `phys_row` is covered by any run in `self` (`O(log runs)`).
    #[inline]
    pub fn contains(&self, phys_row: u32) -> bool {
        let i = self.runs.partition_point(|r| r.phys_start <= phys_row);
        i > 0 && self.runs[i - 1].phys_end >= phys_row
    }

    /// Physical sub-bands intersecting `[top, bottom]`.
    pub fn visible_bands(&self, top: u32, bottom: u32) -> impl Iterator<Item = (u32, u32)> + '_ {
        let i = self.runs.partition_point(|r| r.phys_end < top);
        self.runs[i..]
            .iter()
            .take_while(move |r| r.phys_start <= bottom)
            .map(move |r| (r.phys_start.max(top), r.phys_end.min(bottom)))
    }

    /// Map logical inclusive interval `[logical_first, logical_last]` to physical runs
    /// in `O(log runs + emitted_runs)` without walking individual rows.
    pub fn physical_runs(&self, logical_first: u32, logical_last: u32) -> Vec<(u32, u32)> {
        if logical_first > logical_last || self.runs.is_empty() {
            return Vec::new();
        }
        let i = self
            .runs
            .partition_point(|r| r.logical_start <= logical_first)
            .saturating_sub(1);
        let mut out: Vec<(u32, u32)> = Vec::new();
        for run in &self.runs[i..] {
            if run.logical_start > logical_last {
                break;
            }
            let lo = logical_first.max(run.logical_start);
            let hi = logical_last.min(run.logical_end());
            if lo <= hi {
                let p_lo = run.phys_start + (lo - run.logical_start);
                let p_hi = run.phys_start + (hi - run.logical_start);
                if let Some(prev) = out.last_mut()
                    && prev.1.checked_add(1) == Some(p_lo)
                {
                    prev.1 = p_hi;
                } else {
                    out.push((p_lo, p_hi));
                }
            }
        }
        out
    }

    /// Physical rectangles covering columns `[left, right]` across all runs.
    pub fn rects(&self, left: u32, right: u32) -> impl Iterator<Item = Rect> + '_ {
        self.runs
            .iter()
            .map(move |r| (r.phys_start, left, r.phys_end, right))
    }

    /// Expand physical coordinates `(row, col)` across columns `[left, right]`.
    /// Callers must enforce dense-size caps before invoking on large selections.
    pub fn keys(&self, left: u32, right: u32) -> Vec<(u32, u32)> {
        self.runs
            .iter()
            .flat_map(|r| {
                (r.phys_start..=r.phys_end)
                    .flat_map(move |row| (left..=right).map(move |col| (row, col)))
            })
            .collect()
    }

    /// Materialize physical row indices only when `self.len() <= max_len`.
    pub fn to_dense_rows(&self, max_len: usize) -> Option<Vec<u32>> {
        if self.total_rows as usize > max_len {
            return None;
        }
        let mut rows = Vec::with_capacity(self.total_rows as usize);
        for run in &self.runs {
            rows.extend(run.phys_start..=run.phys_end);
        }
        Some(rows)
    }
}

/// Compact `O(hidden_intervals)` mapping between logical columns `0..len` and
/// physical sheet columns, symmetric to [`MappedRows`] for `Sheet::hidden_cols`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MappedCols {
    runs: Vec<RowRun>,
    total_cols: u32,
    filtered: bool,
}

impl MappedCols {
    /// Collect all visible physical column intervals within `[c1, c2]`, excluding `sh.hidden_cols`.
    pub fn visible_in_range(sh: &Sheet, c1: u32, c2: u32) -> Self {
        if c1 > c2 || c1 >= MAX_COLS {
            return Self::default();
        }
        let c2 = c2.min(MAX_COLS - 1);
        if !sh.hidden_cols.intersects_range(c1, c2) {
            return Self {
                runs: vec![RowRun {
                    logical_start: 0,
                    phys_start: c1,
                    phys_end: c2,
                }],
                total_cols: c2 - c1 + 1,
                filtered: false,
            };
        }
        let intervals = sh.hidden_cols.complement_in(c1, c2);
        Self::from_intervals_marked(&intervals, true)
    }

    /// Map `width` visible destination columns starting at `start`, skipping `sh.hidden_cols`.
    pub fn from_sheet_anchor_visible(sh: &Sheet, start: u32, width: u32) -> Option<Self> {
        let end = start.checked_add(width.checked_sub(1)?)?;
        if end >= MAX_COLS {
            return None;
        }
        if !sh.hidden_cols.intersects_range(start, end) {
            return Some(Self {
                runs: vec![RowRun {
                    logical_start: 0,
                    phys_start: start,
                    phys_end: end,
                }],
                total_cols: width,
                filtered: false,
            });
        }
        let mut runs = Vec::new();
        let mut used = 0u32;
        for (first, last) in sh.hidden_cols.complement_in(start, MAX_COLS - 1) {
            let take = (last - first + 1).min(width - used);
            runs.push(RowRun {
                logical_start: used,
                phys_start: first,
                phys_end: first + take - 1,
            });
            used += take;
            if used == width {
                return Some(Self {
                    runs,
                    total_cols: width,
                    filtered: true,
                });
            }
        }
        None
    }

    /// Build from ordered disjoint inclusive physical column intervals `[(left, right)]`.
    pub fn from_intervals(intervals: &[(u32, u32)]) -> Self {
        Self::from_intervals_marked(intervals, intervals.len() > 1)
    }

    fn from_intervals_marked(intervals: &[(u32, u32)], filtered: bool) -> Self {
        let mut offset = 0u32;
        let mut runs = Vec::with_capacity(intervals.len());
        for &(left, right) in intervals {
            if left > right {
                continue;
            }
            runs.push(RowRun {
                logical_start: offset,
                phys_start: left,
                phys_end: right,
            });
            offset = offset.saturating_add(right - left + 1);
        }
        Self {
            runs,
            total_cols: offset,
            filtered,
        }
    }

    #[inline]
    pub const fn len(&self) -> u32 {
        self.total_cols
    }

    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.total_cols == 0
    }

    #[inline]
    pub const fn is_filtered(&self) -> bool {
        self.filtered
    }

    #[inline]
    pub fn runs(&self) -> &[RowRun] {
        &self.runs
    }

    pub fn intervals(&self) -> Vec<(u32, u32)> {
        self.runs
            .iter()
            .map(|r| (r.phys_start, r.phys_end))
            .collect()
    }

    #[inline]
    pub fn first_col(&self) -> Option<u32> {
        self.runs.first().map(|r| r.phys_start)
    }

    #[inline]
    pub fn last_col(&self) -> Option<u32> {
        self.runs.last().map(|r| r.phys_end)
    }

    /// Map a logical column offset `0..self.len()` to its physical sheet column in `O(log runs)`.
    #[inline]
    pub fn at(&self, offset: u32) -> u32 {
        let i = self
            .runs
            .partition_point(|r| r.logical_start <= offset)
            .saturating_sub(1);
        let run = self.runs[i];
        run.phys_start + (offset - run.logical_start)
    }

    /// Map logical inclusive interval `[logical_first, logical_last]` to physical column runs
    /// in `O(log runs + emitted_runs)` without walking individual columns.
    pub fn physical_runs(&self, logical_first: u32, logical_last: u32) -> Vec<(u32, u32)> {
        if logical_first > logical_last || self.runs.is_empty() {
            return Vec::new();
        }
        let i = self
            .runs
            .partition_point(|r| r.logical_start <= logical_first)
            .saturating_sub(1);
        let mut out: Vec<(u32, u32)> = Vec::new();
        for run in &self.runs[i..] {
            if run.logical_start > logical_last {
                break;
            }
            let lo = logical_first.max(run.logical_start);
            let hi = logical_last.min(run.logical_end());
            if lo <= hi {
                let p_lo = run.phys_start + (lo - run.logical_start);
                let p_hi = run.phys_start + (hi - run.logical_start);
                if let Some(prev) = out.last_mut()
                    && prev.1.checked_add(1) == Some(p_lo)
                {
                    prev.1 = p_hi;
                } else {
                    out.push((p_lo, p_hi));
                }
            }
        }
        out
    }

    /// Materialize physical column indices only when `self.len() <= max_len`.
    pub fn to_dense_cols(&self, max_len: usize) -> Option<Vec<u32>> {
        if self.total_cols as usize > max_len {
            return None;
        }
        let mut cols = Vec::with_capacity(self.total_cols as usize);
        for run in &self.runs {
            cols.extend(run.phys_start..=run.phys_end);
        }
        Some(cols)
    }
}

/// Resolved destination geometry for "Paste Values to Visible Cells" (`粘贴值到可见单元格`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VisiblePasteTarget {
    /// Cartesian grid of visible rows × visible columns (single-rect exact, single-rect
    /// tiled, single-rect anchor expansion, or Cartesian multi-area such as `Alt+;`).
    Grid {
        rows: MappedRows,
        cols: MappedCols,
        repeat_rows: u32,
        repeat_cols: u32,
        tiled: bool,
    },
    /// Arbitrary non-Cartesian multi-selection when clipboard is 1×1: visible rectangles
    /// clipped against all hidden rows and hidden columns (may overlap; callers deduplicate).
    ScatteredScalar {
        rects: Vec<Rect>,
        cell_count: u64,
    },
}

impl VisiblePasteTarget {
    /// Total number of unique visible destination cells written by this target.
    pub fn cell_count(&self) -> u64 {
        match self {
            Self::Grid { rows, cols, .. } => u64::from(rows.len()).saturating_mul(u64::from(cols.len())),
            Self::ScatteredScalar { cell_count, .. } => *cell_count,
        }
    }

    /// Compact physical rectangles covering every destination cell without hidden rows/cols.
    pub fn physical_rects(&self) -> Vec<Rect> {
        match self {
            Self::Grid { rows, cols, .. } => {
                let mut out = Vec::with_capacity(rows.runs().len().saturating_mul(cols.runs().len()));
                for r in rows.runs() {
                    for c in cols.runs() {
                        out.push((r.phys_start, c.phys_start, r.phys_end, c.phys_end));
                    }
                }
                out
            }
            Self::ScatteredScalar { rects, .. } => rects.clone(),
        }
    }

    /// Top-left and bottom-right visible physical coordinates of this target.
    pub fn bounds(&self) -> Option<((u32, u32), (u32, u32))> {
        match self {
            Self::Grid { rows, cols, .. } => {
                let r1 = rows.first_row()?;
                let r2 = rows.last_row()?;
                let c1 = cols.first_col()?;
                let c2 = cols.last_col()?;
                Some(((r1, c1), (r2, c2)))
            }
            Self::ScatteredScalar { rects, .. } => {
                let &(r1, c1, r2, c2) = rects.first()?;
                let mut min_r = r1;
                let mut min_c = c1;
                let mut max_r = r2;
                let mut max_c = c2;
                for &(a, b, c, d) in &rects[1..] {
                    min_r = min_r.min(a);
                    min_c = min_c.min(b);
                    max_r = max_r.max(c);
                    max_c = max_c.max(d);
                }
                Some(((min_r, min_c), (max_r, max_c)))
            }
        }
    }
}

/// Pure resolution outcome for "Paste Values to Visible Cells".
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VisiblePasteOutcome {
    Target(VisiblePasteTarget),
    NoVisibleCells,
    OutOfBounds,
    Oversized { cell_count: u64 },
    IncompatibleMultiSelection,
}

/// Resolve destination visible cells for "Paste Values to Visible Cells".
///
/// Strictly skips ALL hidden rows (`Sheet::hidden_rows` and `Sheet::hidden_rows_user`)
/// and hidden columns (`Sheet::hidden_cols`), supporting:
/// - Single-rectangle exact match, integer-multiple tiling, and anchor expansion
///   starting from the top-left visible cell of the selection.
/// - Multi-area selections (`sel_rects()`, e.g. `Alt+;` "Select Visible Cells"):
///   Cartesian visible grids support exact match and tiling; arbitrary multi-selections
///   are supported for 1×1 scalar clipboards (deduplicating overlapping cells).
pub fn resolve_visible_paste_target(
    sh: &Sheet,
    base_h: u32,
    base_w: u32,
    selection_rects: &[Rect],
    max_cells: usize,
) -> VisiblePasteOutcome {
    if base_h == 0 || base_w == 0 || selection_rects.is_empty() {
        return VisiblePasteOutcome::NoVisibleCells;
    }
    let max_u64 = max_cells as u64;
    let mut norm = Vec::with_capacity(selection_rects.len());
    for &(a, b, c, d) in selection_rects {
        let (r1, r2) = (a.min(c), a.max(c));
        let (c1, c2) = (b.min(d), b.max(d));
        if r2 >= MAX_ROWS || c2 >= MAX_COLS {
            return VisiblePasteOutcome::OutOfBounds;
        }
        norm.push((r1, c1, r2, c2));
    }

    if norm.len() == 1 {
        let (r1, c1, r2, c2) = norm[0];
        let vis_rows = MappedRows::visible_in_range(sh, r1, r2, RowFilterMode::AllHidden);
        let vis_cols = MappedCols::visible_in_range(sh, c1, c2);
        if vis_rows.is_empty() || vis_cols.is_empty() {
            return VisiblePasteOutcome::NoVisibleCells;
        }
        let vh = vis_rows.len();
        let vw = vis_cols.len();
        if vh == base_h && vw == base_w {
            let area = u64::from(vh).saturating_mul(u64::from(vw));
            if area > max_u64 {
                return VisiblePasteOutcome::Oversized { cell_count: area };
            }
            return VisiblePasteOutcome::Target(VisiblePasteTarget::Grid {
                rows: vis_rows,
                cols: vis_cols,
                repeat_rows: 1,
                repeat_cols: 1,
                tiled: false,
            });
        }
        if (vh > base_h || vw > base_w) && vh % base_h == 0 && vw % base_w == 0 {
            let area = u64::from(vh).saturating_mul(u64::from(vw));
            if area > max_u64 {
                return VisiblePasteOutcome::Oversized { cell_count: area };
            }
            return VisiblePasteOutcome::Target(VisiblePasteTarget::Grid {
                rows: vis_rows,
                cols: vis_cols,
                repeat_rows: vh / base_h,
                repeat_cols: vw / base_w,
                tiled: true,
            });
        }
        let area = u64::from(base_h).saturating_mul(u64::from(base_w));
        if area > max_u64 {
            return VisiblePasteOutcome::Oversized { cell_count: area };
        }
        let start_r = vis_rows.first_row().unwrap();
        let start_c = vis_cols.first_col().unwrap();
        let Some(dst_rows) = MappedRows::from_sheet_anchor_visible(sh, start_r, base_h) else {
            return VisiblePasteOutcome::OutOfBounds;
        };
        let Some(dst_cols) = MappedCols::from_sheet_anchor_visible(sh, start_c, base_w) else {
            return VisiblePasteOutcome::OutOfBounds;
        };
        return VisiblePasteOutcome::Target(VisiblePasteTarget::Grid {
            rows: dst_rows,
            cols: dst_cols,
            repeat_rows: 1,
            repeat_cols: 1,
            tiled: false,
        });
    }

    // A single area gives a lower bound on the union while its axes
    // are still separate, even if they contain thousands of runs.
    use crate::capacity::checked_total;
    use std::collections::BTreeSet;

    norm.sort_unstable();
    norm.dedup();
    let mut row_bands = BTreeSet::new();
    let mut col_bands = BTreeSet::new();
    let mut bounds = Vec::with_capacity(norm.len());
    let mut trimmed = false;
    for (r1, c1, r2, c2) in norm {
        let rows = MappedRows::visible_in_range(sh, r1, r2, RowFilterMode::AllHidden);
        let (Some(top), Some(bottom)) = (rows.first_row(), rows.last_row()) else {
            continue;
        };
        let cols = MappedCols::visible_in_range(sh, c1, c2);
        let (Some(left), Some(right)) = (cols.first_col(), cols.last_col()) else {
            continue;
        };
        if checked_total(0, rows.len() as usize, cols.len() as usize, max_cells).is_none() {
            return VisiblePasteOutcome::Oversized {
                cell_count: u64::from(rows.len()) * u64::from(cols.len()),
            };
        }
        row_bands.extend(rows.runs().iter().map(|r| (r.phys_start, r.phys_end)));
        col_bands.extend(cols.runs().iter().map(|r| (r.phys_start, r.phys_end)));
        // Trimming hidden edges gives equal visible projections the same
        // sweep events. Interior holes still use the sheet's visibility map.
        let visible = (top, left, bottom, right);
        trimmed |= visible != (r1, c1, r2, c2);
        bounds.push(visible);
    }
    if bounds.is_empty() {
        return VisiblePasteOutcome::NoVisibleCells;
    }
    if trimmed {
        bounds.sort_unstable();
        bounds.dedup();
    }

    // Visibility is independent on the two axes. Merge the physical columns
    // in each row band before counting its visible cells. Each retained strip
    // costs at least one cell. Defer any product of runs until the total fits.
    let scalar = base_h == 1 && base_w == 1;
    let mut total = 0usize;
    let mut strips = Vec::new();
    let count = visit_union_bands(&bounds, |top, bottom, spans| {
        let rows = MappedRows::visible_in_range(sh, top, bottom, RowFilterMode::AllHidden);
        if rows.is_empty() {
            return Ok(());
        }
        for &(left, right) in spans {
            let cols = MappedCols::visible_in_range(sh, left, right);
            if cols.is_empty() {
                continue;
            }
            total = checked_total(total, rows.len() as usize, cols.len() as usize, max_cells)
                .ok_or_else(|| total as u64 + u64::from(rows.len()) * u64::from(cols.len()))?;
            if scalar {
                strips.push((top, left, bottom, right));
            }
        }
        Ok(())
    });
    if let Err(cell_count) = count {
        return VisiblePasteOutcome::Oversized { cell_count };
    }

    // Keep the original Cartesian compatibility rule. With disjoint
    // projections their product equals the union iff every pair occurs.
    let row_bands: Vec<_> = row_bands.into_iter().collect();
    let col_bands: Vec<_> = col_bands.into_iter().collect();
    if row_bands.windows(2).all(|w| w[0].1 < w[1].0)
        && col_bands.windows(2).all(|w| w[0].1 < w[1].0)
    {
        let rows = MappedRows::from_intervals(&row_bands);
        let cols = MappedCols::from_intervals(&col_bands);
        let (h, w) = (rows.len(), cols.len());
        if u64::from(h) * u64::from(w) == total as u64
            && h % base_h == 0 && w % base_w == 0
        {
            return VisiblePasteOutcome::Target(VisiblePasteTarget::Grid {
                rows,
                cols,
                repeat_rows: h / base_h,
                repeat_cols: w / base_w,
                tiled: h > base_h || w > base_w,
            });
        }
    }
    if !scalar {
        return VisiblePasteOutcome::IncompatibleMultiSelection;
    }

    let mut rects = Vec::new();
    for (top, left, bottom, right) in strips {
        let rows = MappedRows::visible_in_range(sh, top, bottom, RowFilterMode::AllHidden);
        let cols = MappedCols::visible_in_range(sh, left, right);
        for r in rows.runs() {
            for c in cols.runs() {
                rects.push((r.phys_start, c.phys_start, r.phys_end, c.phys_end));
            }
        }
    }
    rects.sort_unstable();
    VisiblePasteOutcome::Target(VisiblePasteTarget::ScatteredScalar {
        rects,
        cell_count: total as u64,
    })
}

#[cfg(test)]
thread_local! {
    static UNION_SPANS_VISITED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Visit the union in increasing row order. Intervals are inclusive. The
/// callback may stop the sweep before further output is materialized.
fn visit_union_bands<E>(
    rects: &[Rect],
    mut visit: impl FnMut(u32, u32, &[(u32, u32)]) -> Result<(), E>,
) -> Result<(), E> {
    use std::collections::BTreeSet;
    let mut events = Vec::with_capacity(rects.len() * 2);
    for (idx, &(top, _, bottom, _)) in rects.iter().enumerate() {
        events.push((u64::from(top), true, idx));
        events.push((u64::from(bottom) + 1, false, idx));
    }
    events.sort_unstable();
    let mut active = BTreeSet::<(u32, u32, usize)>::new();
    let mut cols: Vec<(u32, u32)> = Vec::new();
    let mut prev = 0;
    for (y, start, idx) in events {
        if prev < y && !active.is_empty() {
            cols.clear();
            #[cfg(test)]
            UNION_SPANS_VISITED.set(UNION_SPANS_VISITED.get() + active.len());
            for &(left, right, _) in &active {
                if let Some(last) = cols.last_mut()
                    && left <= last.1.saturating_add(1)
                {
                    last.1 = last.1.max(right);
                } else {
                    cols.push((left, right));
                }
            }
            visit(prev as u32, (y - 1) as u32, &cols)?;
        }
        let (_, left, _, right) = rects[idx];
        if start {
            active.insert((left, right, idx));
        } else {
            active.remove(&(left, right, idx));
        }
        prev = y;
    }
    Ok(())
}

/// Exact `O(N log N)` sweep-line check determining whether a set of normalized rectangles
/// `(r1, c1, r2, c2)` are pairwise disjoint.
pub fn rects_are_pairwise_disjoint(rects: &[Rect]) -> bool {
    let n = rects.len();
    if n <= 1 {
        return true;
    }
    if n <= 64 {
        for i in 0..n {
            let (a1, b1, a2, b2) = rects[i];
            for &(x1, y1, x2, y2) in &rects[i + 1..] {
                if a1 <= x2 && x1 <= a2 && b1 <= y2 && y1 <= b2 {
                    return false;
                }
            }
        }
        return true;
    }
    let mut events: Vec<(u32, u8, usize)> = Vec::with_capacity(n * 2);
    for (idx, &(r1, _, r2, _)) in rects.iter().enumerate() {
        events.push((r1, 0, idx));
        events.push((r2, 1, idx));
    }
    events.sort_unstable();
    let mut active: std::collections::BTreeSet<(u32, u32, usize)> = std::collections::BTreeSet::new();
    for (_, kind, idx) in events {
        let (_, c1, _, c2) = rects[idx];
        if kind == 0 {
            if let Some(&(_, prev_c2, _)) = active.range(..(c1, u32::MAX, usize::MAX)).next_back()
                && prev_c2 >= c1
            {
                return false;
            }
            if let Some(&(next_c1, _, _)) = active.range((c1, 0, 0)..).next()
                && next_c1 <= c2
            {
                return false;
            }
            active.insert((c1, c2, idx));
        } else {
            active.remove(&(c1, c2, idx));
        }
    }
    true
}

/// Decompose possibly overlapping rectangles into a compact, sorted list of pairwise-disjoint
/// rectangles covering the exact same set of cells (`O(E log E)` row sweep when overlaps exist;
/// zero-decomposition fast path when already disjoint).
pub fn disjoint_union_rects(raw: &[Rect]) -> Vec<Rect> {
    if raw.is_empty() {
        return Vec::new();
    }
    let mut rects: Vec<Rect> = raw
        .iter()
        .map(|&(a, b, c, d)| (a.min(c), b.min(d), a.max(c), b.max(d)))
        .collect();
    rects.sort_unstable();
    rects.dedup();
    if rects_are_pairwise_disjoint(&rects) {
        return rects;
    }
    let mut out: Vec<Rect> = Vec::new();
    let mut prev_band: Vec<(u32, u32, usize)> = Vec::new();
    let Ok(()) = visit_union_bands(&rects, |y_lo, y_hi, merged_cols| {
        let mut next_band: Vec<(u32, u32, usize)> = Vec::with_capacity(merged_cols.len());
        let mut pi = 0usize;
        for &(c1, c2) in merged_cols {
            while pi < prev_band.len() && (prev_band[pi].0, prev_band[pi].1) < (c1, c2) {
                pi += 1;
            }
            if pi < prev_band.len()
                && prev_band[pi].0 == c1
                && prev_band[pi].1 == c2
                && out[prev_band[pi].2].2.checked_add(1) == Some(y_lo)
            {
                let idx = prev_band[pi].2;
                out[idx].2 = y_hi;
                next_band.push((c1, c2, idx));
            } else {
                let idx = out.len();
                out.push((y_lo, c1, y_hi, c2));
                next_band.push((c1, c2, idx));
            }
        }
        prev_band = next_band;
        Ok::<(), std::convert::Infallible>(())
    });
    out.sort_unstable();
    out
}

fn coalesce_adjacent_bands(bands: &[(u32, u32)]) -> Vec<(u32, u32)> {
    let mut out: Vec<(u32, u32)> = Vec::with_capacity(bands.len());
    for &(a, b) in bands {
        if let Some(last) = out.last_mut()
            && last.1.checked_add(1) == Some(a)
        {
            last.1 = b;
        } else {
            out.push((a, b));
        }
    }
    out
}

fn coalesce_axis_aligned_rects(mut rects: Vec<Rect>) -> Vec<Rect> {
    if rects.len() <= 1 {
        return rects;
    }
    // Pass 1: merge vertically adjacent rects with identical column spans.
    rects.sort_unstable_by_key(|&(r1, c1, r2, c2)| (c1, c2, r1, r2));
    let mut vert: Vec<Rect> = Vec::with_capacity(rects.len());
    for r in rects {
        if let Some(last) = vert.last_mut()
            && last.1 == r.1
            && last.3 == r.3
            && last.2.checked_add(1) == Some(r.0)
        {
            last.2 = r.2;
        } else {
            vert.push(r);
        }
    }
    // Pass 2: merge horizontally adjacent rects with identical row spans.
    vert.sort_unstable_by_key(|&(r1, c1, r2, c2)| (r1, r2, c1, c2));
    let mut out: Vec<Rect> = Vec::with_capacity(vert.len());
    for r in vert {
        if let Some(last) = out.last_mut()
            && last.0 == r.0
            && last.2 == r.2
            && last.3.checked_add(1) == Some(r.1)
        {
            last.3 = r.3;
        } else {
            out.push(r);
        }
    }
    out.sort_unstable();
    out
}

/// One independently tiled/matched target block inside [`MultiPasteTarget::Blocks`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MultiPasteBlock {
    pub dst_rows: MappedRows,
    pub dst_col: u32,
    pub dst_width: u32,
    pub repeat_rows: u32,
    pub repeat_cols: u32,
}

impl MultiPasteBlock {
    #[inline]
    pub fn cell_count(&self) -> u64 {
        u64::from(self.dst_rows.len()).saturating_mul(u64::from(self.dst_width))
    }

    pub fn physical_rects(&self) -> Vec<Rect> {
        if self.dst_width == 0 || self.dst_rows.is_empty() {
            return Vec::new();
        }
        let right = self.dst_col + self.dst_width - 1;
        self.dst_rows.rects(self.dst_col, right).collect()
    }
}

/// Resolved destination geometry for multi-selection paste across ordinary paste,
/// Paste Special, WPS paste variants, external Office/TSV paste, and Paste Link.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MultiPasteTarget {
    /// Cartesian grid of rows × columns (e.g. `Ctrl+G` Visible Cells, same-col or same-row
    /// multi-select). Supports exact match and integer-multiple tiling along both axes.
    Grid {
        rows: MappedRows,
        cols: MappedCols,
        repeat_rows: u32,
        repeat_cols: u32,
    },
    /// Arbitrary (possibly non-Cartesian or overlapping) multi-selection when clipboard is 1×1.
    /// `rects` are sorted, deduplicated, visible-row-filtered physical rects.
    ScatteredScalar {
        rects: Vec<Rect>,
        cell_count: u64,
    },
    /// Non-Cartesian pairwise-disjoint multi-selection where each selected block independently
    /// matches or tiles `(base_h, base_w)` (e.g. copying 2×2 and Ctrl-selecting D1:E2 and G5:H6).
    Blocks {
        blocks: Vec<MultiPasteBlock>,
        cell_count: u64,
    },
}

impl MultiPasteTarget {
    /// Total number of unique destination cells written by this target.
    pub fn cell_count(&self) -> u64 {
        match self {
            Self::Grid { rows, cols, .. } => {
                u64::from(rows.len()).saturating_mul(u64::from(cols.len()))
            }
            Self::ScatteredScalar { cell_count, .. } => *cell_count,
            Self::Blocks { cell_count, .. } => *cell_count,
        }
    }

    /// Compact physical rectangles covering every destination cell.
    pub fn physical_rects(&self) -> Vec<Rect> {
        match self {
            Self::Grid { rows, cols, .. } => {
                let mut out = Vec::with_capacity(rows.runs().len().saturating_mul(cols.runs().len()));
                for r in rows.runs() {
                    for c in cols.runs() {
                        out.push((r.phys_start, c.phys_start, r.phys_end, c.phys_end));
                    }
                }
                out
            }
            Self::ScatteredScalar { rects, .. } => rects.clone(),
            Self::Blocks { blocks, .. } => {
                let mut out = Vec::new();
                for block in blocks {
                    out.extend(block.physical_rects());
                }
                out.sort_unstable();
                out
            }
        }
    }

    /// Pairwise-disjoint physical rectangles covering the exact destination cell set.
    pub fn disjoint_physical_rects(&self) -> Vec<Rect> {
        match self {
            Self::ScatteredScalar { rects, .. } => disjoint_union_rects(rects),
            _ => self.physical_rects(),
        }
    }

    /// Top-left and bottom-right physical coordinates of this target.
    pub fn bounds(&self) -> Option<((u32, u32), (u32, u32))> {
        match self {
            Self::Grid { rows, cols, .. } => {
                Some(((rows.first_row()?, cols.first_col()?), (rows.last_row()?, cols.last_col()?)))
            }
            Self::ScatteredScalar { rects, .. } => {
                let &(r1, c1, r2, c2) = rects.first()?;
                let (mut min_r, mut min_c, mut max_r, mut max_c) = (r1, c1, r2, c2);
                for &(a, b, c, d) in &rects[1..] {
                    min_r = min_r.min(a);
                    min_c = min_c.min(b);
                    max_r = max_r.max(c);
                    max_c = max_c.max(d);
                }
                Some(((min_r, min_c), (max_r, max_c)))
            }
            Self::Blocks { blocks, .. } => {
                let first = blocks.first()?;
                let mut min_r = first.dst_rows.first_row()?;
                let mut max_r = first.dst_rows.last_row()?;
                let mut min_c = first.dst_col;
                let mut max_c = first.dst_col + first.dst_width.saturating_sub(1);
                for b in &blocks[1..] {
                    if let (Some(r1), Some(r2)) = (b.dst_rows.first_row(), b.dst_rows.last_row()) {
                        min_r = min_r.min(r1);
                        max_r = max_r.max(r2);
                    }
                    min_c = min_c.min(b.dst_col);
                    max_c = max_c.max(b.dst_col + b.dst_width.saturating_sub(1));
                }
                Some(((min_r, min_c), (max_r, max_c)))
            }
        }
    }

    /// Sorted unique physical column indices touched by this target paired with their
    /// source-column offset `src_j = lj % base_w` (for Paste Column Widths).
    pub fn col_source_offsets(&self, base_w: u32) -> Vec<(u32, u32)> {
        if base_w == 0 {
            return Vec::new();
        }
        let mut out: Vec<(u32, u32)> = Vec::new();
        match self {
            Self::Grid { cols, .. } => {
                for c_run in cols.runs() {
                    for cc in c_run.phys_start..=c_run.phys_end {
                        let lj = c_run.logical_start + (cc - c_run.phys_start);
                        out.push((cc, lj % base_w));
                    }
                }
            }
            Self::ScatteredScalar { rects, .. } => {
                let mut seen = std::collections::BTreeSet::new();
                for &(_, c1, _, c2) in rects {
                    for cc in c1..=c2 {
                        seen.insert(cc);
                    }
                }
                out.extend(seen.into_iter().map(|cc| (cc, 0)));
            }
            Self::Blocks { blocks, .. } => {
                let mut seen = std::collections::BTreeMap::new();
                for block in blocks {
                    for j in 0..block.dst_width {
                        seen.entry(block.dst_col + j).or_insert(j % base_w);
                    }
                }
                out.extend(seen);
            }
        }
        out
    }

    /// Visit every unique destination cell `(dst_row, dst_col, src_i, src_j)` exactly once,
    /// where `(src_i, src_j)` are compact indices into the `base_h × base_w` source matrix.
    pub fn for_each_cell(
        &self,
        base_h: u32,
        base_w: u32,
        mut visit: impl FnMut(u32, u32, u32, u32),
    ) {
        if base_h == 0 || base_w == 0 {
            return;
        }
        match self {
            Self::Grid { rows, cols, .. } => {
                for r_run in rows.runs() {
                    for rr in r_run.phys_start..=r_run.phys_end {
                        let li = r_run.logical_start + (rr - r_run.phys_start);
                        let src_i = li % base_h;
                        for c_run in cols.runs() {
                            for cc in c_run.phys_start..=c_run.phys_end {
                                let lj = c_run.logical_start + (cc - c_run.phys_start);
                                visit(rr, cc, src_i, lj % base_w);
                            }
                        }
                    }
                }
            }
            Self::ScatteredScalar { rects, .. } => {
                let disjoint = disjoint_union_rects(rects);
                for (r1, c1, r2, c2) in disjoint {
                    for rr in r1..=r2 {
                        for cc in c1..=c2 {
                            visit(rr, cc, 0, 0);
                        }
                    }
                }
            }
            Self::Blocks { blocks, .. } => {
                for block in blocks {
                    for r_run in block.dst_rows.runs() {
                        for rr in r_run.phys_start..=r_run.phys_end {
                            let li = r_run.logical_start + (rr - r_run.phys_start);
                            let src_i = li % base_h;
                            for j in 0..block.dst_width {
                                visit(rr, block.dst_col + j, src_i, j % base_w);
                            }
                        }
                    }
                }
            }
        }
    }

    /// Map compact source-space rectangles (e.g. CF or DV ranges in `0..tile_h × 0..tile_w`)
    /// into physical destination rectangles respecting grid gaps, hidden rows/cols, tiling,
    /// transpose, and optional `write_mask`.
    pub fn map_source_rects(
        &self,
        compact_src_rects: &[Rect],
        tile: (u32, u32),
        transpose: bool,
        write_mask: Option<&[Rect]>,
    ) -> Vec<Rect> {
        let (tile_h, tile_w) = tile;
        if compact_src_rects.is_empty() || tile_h == 0 || tile_w == 0 {
            return Vec::new();
        }
        let mut out = Vec::new();
        match self {
            Self::Grid { rows, cols, .. } => {
                let total_h = rows.len();
                let total_w = cols.len();
                for &(mut a, mut b, mut c, mut d) in compact_src_rects {
                    if transpose {
                        (a, b, c, d) = (b, a, d, c);
                    }
                    let row_reps = repeated_intervals(a, c, tile_h, total_h);
                    let col_reps = repeated_intervals(b, d, tile_w, total_w);
                    for &(r_lo, r_hi) in &row_reps {
                        let p_rows = rows.physical_runs(r_lo, r_hi);
                        for &(c_lo, c_hi) in &col_reps {
                            let p_cols = cols.physical_runs(c_lo, c_hi);
                            for &(pr1, pr2) in &p_rows {
                                for &(pc1, pc2) in &p_cols {
                                    out.push((pr1, pc1, pr2, pc2));
                                }
                            }
                        }
                    }
                }
            }
            Self::ScatteredScalar { .. } => {
                let covers_origin = compact_src_rects.iter().any(|&(a, b, _, _)| a == 0 && b == 0);
                if covers_origin {
                    out = self.disjoint_physical_rects();
                }
            }
            Self::Blocks { blocks, .. } => {
                for block in blocks {
                    let mapped = mapped_ranges_with_rows(
                        compact_src_rects,
                        block.dst_col,
                        tile,
                        (block.dst_rows.len(), block.dst_width),
                        &block.dst_rows,
                        transpose,
                        None,
                    );
                    out.extend(mapped);
                }
            }
        }
        if let Some(mask) = write_mask {
            out = intersect_rect_lists(&out, mask);
        }
        out.sort_unstable();
        out.dedup();
        out
    }

    /// Map compact source-space merges `(rel_r1, rel_c1, rel_r2, rel_c2)` into destination
    /// merges. Merges crossing a hidden row or column gap split into visible rectangular
    /// sub-bands (dropping 1×1 singletons), matching single-rect filtered paste semantics.
    pub fn map_source_merges(
        &self,
        compact_merges: &[Rect],
        tile: (u32, u32),
    ) -> Vec<Rect> {
        let (tile_h, tile_w) = tile;
        if compact_merges.is_empty() || tile_h == 0 || tile_w == 0 {
            return Vec::new();
        }
        let mut out = Vec::new();
        match self {
            Self::Grid { rows, cols, repeat_rows, repeat_cols } => {
                for tr in 0..*repeat_rows {
                    for tc in 0..*repeat_cols {
                        for &(a, b, c, d) in compact_merges {
                            let p_rows = rows.physical_runs(tr * tile_h + a, tr * tile_h + c);
                            let p_cols = cols.physical_runs(tc * tile_w + b, tc * tile_w + d);
                            for &(pr1, pr2) in &p_rows {
                                for &(pc1, pc2) in &p_cols {
                                    if pr1 < pr2 || pc1 < pc2 {
                                        out.push((pr1, pc1, pr2, pc2));
                                    }
                                }
                            }
                        }
                    }
                }
            }
            Self::ScatteredScalar { .. } => {}
            Self::Blocks { blocks, .. } => {
                for block in blocks {
                    for tr in 0..block.repeat_rows {
                        for tc in 0..block.repeat_cols {
                            for &(a, b, c, d) in compact_merges {
                                let left = block.dst_col + tc * tile_w + b;
                                let right = block.dst_col + tc * tile_w + d;
                                let p_rows = block.dst_rows.physical_runs(tr * tile_h + a, tr * tile_h + c);
                                for &(pr1, pr2) in &p_rows {
                                    if pr1 < pr2 || left < right {
                                        out.push((pr1, left, pr2, right));
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        out
    }
}

fn intersect_rect_lists(rects: &[Rect], mask: &[Rect]) -> Vec<Rect> {
    if rects.is_empty() || mask.is_empty() {
        return Vec::new();
    }
    let mut sorted_mask = mask.to_vec();
    sorted_mask.sort_unstable();
    let mut out = Vec::new();
    for &(r1, c1, r2, c2) in rects {
        // Only inspect mask entries whose `r1 <= rect.r2`.
        let end = sorted_mask.partition_point(|m| m.0 <= r2);
        for &(mr1, mc1, mr2, mc2) in &sorted_mask[..end] {
            if mr2 < r1 || mc2 < c1 || mc1 > c2 {
                continue;
            }
            let ir1 = r1.max(mr1);
            let ic1 = c1.max(mc1);
            let ir2 = r2.min(mr2);
            let ic2 = c2.min(mc2);
            if ir1 <= ir2 && ic1 <= ic2 {
                out.push((ir1, ic1, ir2, ic2));
            }
        }
    }
    out
}

/// Pure resolution outcome for multi-selection paste (`extra_sel` non-empty).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MultiPasteOutcome {
    Target(MultiPasteTarget),
    NoVisibleCells,
    OutOfBounds,
    Oversized { cell_count: u64 },
    IncompatibleMultiSelection,
}

/// Resolve destination geometry for pasting a `base_h × base_w` source block into a
/// multi-area selection (`sel_rects()`, e.g. Ctrl+Click multi-select or `Ctrl+G` Go To
/// Special -> Visible Cells / Blanks / Formulas / Constants).
///
/// Resolution priority:
/// 1. **Cartesian grid (`Grid`)**: when visible rects form a disjoint row-bands × col-bands
///    product whose total height/width are integer multiples of `(base_h, base_w)` (covers
///    `Ctrl+G` Visible Cells, same-col / same-row multi-select, and 1×1 on grids).
/// 2. **Arbitrary 1×1 scalar (`ScatteredScalar`)**: when `base_h == 1 && base_w == 1`, any
///    multi-selection (even non-Cartesian or overlapping) writes every unique selected cell.
/// 3. **Independent blocks (`Blocks`)**: when `base_h > 1 || base_w > 1` on a non-Cartesian
///    multi-selection whose selected areas are pairwise disjoint and each area's visible
///    dimensions are integer multiples of `(base_h, base_w)`.
/// 4. Otherwise returns [`MultiPasteOutcome::IncompatibleMultiSelection`].
pub fn resolve_multi_selection_paste(
    sh: &Sheet,
    base_h: u32,
    base_w: u32,
    selection_rects: &[Rect],
    row_filter: RowFilterMode,
    max_cells: usize,
) -> MultiPasteOutcome {
    if base_h == 0 || base_w == 0 || selection_rects.is_empty() {
        return MultiPasteOutcome::NoVisibleCells;
    }
    let max_u64 = max_cells as u64;
    let mut norm = Vec::with_capacity(selection_rects.len());
    for &(a, b, c, d) in selection_rects {
        let (r1, r2) = (a.min(c), a.max(c));
        let (c1, c2) = (b.min(d), b.max(d));
        if r2 >= MAX_ROWS || c2 >= MAX_COLS {
            return MultiPasteOutcome::OutOfBounds;
        }
        norm.push((r1, c1, r2, c2));
    }
    norm.sort_unstable();
    norm.dedup();

    // Filter each normalized rect according to `row_filter`.
    let mut vis_rects: Vec<Rect> = Vec::with_capacity(norm.len());
    let mut block_candidates: Vec<(MappedRows, u32, u32)> = Vec::with_capacity(norm.len());
    for &(r1, c1, r2, c2) in &norm {
        let vr = MappedRows::visible_in_range(sh, r1, r2, row_filter);
        if vr.is_empty() {
            continue;
        }
        for run in vr.runs() {
            vis_rects.push((run.phys_start, c1, run.phys_end, c2));
        }
        block_candidates.push((vr, c1, c2 - c1 + 1));
    }
    if vis_rects.is_empty() {
        return MultiPasteOutcome::NoVisibleCells;
    }
    vis_rects.sort_unstable();
    vis_rects.dedup();

    // Coalesce axis-aligned touching rectangles (e.g. Ctrl-clicking A1 then A2) for Cartesian check.
    let grid_rects = coalesce_axis_aligned_rects(vis_rects.clone());
    let mut row_bands: Vec<(u32, u32)> = grid_rects.iter().map(|r| (r.0, r.2)).collect();
    row_bands.sort_unstable();
    row_bands.dedup();
    let mut col_bands: Vec<(u32, u32)> = grid_rects.iter().map(|r| (r.1, r.3)).collect();
    col_bands.sort_unstable();
    col_bands.dedup();
    let rows_disjoint = row_bands.windows(2).all(|w| w[0].1 < w[1].0);
    let cols_disjoint = col_bands.windows(2).all(|w| w[0].1 < w[1].0);
    let is_cartesian = rows_disjoint
        && cols_disjoint
        && grid_rects.len() == row_bands.len().saturating_mul(col_bands.len())
        && row_bands.iter().all(|&(ra, rb)| {
            col_bands
                .iter()
                .all(|&(ca, cb)| grid_rects.binary_search(&(ra, ca, rb, cb)).is_ok())
        });

    if is_cartesian {
        let merged_rows = coalesce_adjacent_bands(&row_bands);
        let merged_cols = coalesce_adjacent_bands(&col_bands);
        let vis_rows = MappedRows::from_intervals(&merged_rows);
        let vis_cols = MappedCols::from_intervals(&merged_cols);
        let vh = vis_rows.len();
        let vw = vis_cols.len();
        if vh % base_h == 0 && vw % base_w == 0 {
            let area = u64::from(vh).saturating_mul(u64::from(vw));
            if area > max_u64 {
                return MultiPasteOutcome::Oversized { cell_count: area };
            }
            return MultiPasteOutcome::Target(MultiPasteTarget::Grid {
                rows: vis_rows,
                cols: vis_cols,
                repeat_rows: vh / base_h,
                repeat_cols: vw / base_w,
            });
        }
    }

    if base_h == 1 && base_w == 1 {
        let cell_count = if rects_are_pairwise_disjoint(&vis_rects) {
            let mut sum = 0u64;
            for &(r1, c1, r2, c2) in &vis_rects {
                let area = u64::from(r2 - r1 + 1).saturating_mul(u64::from(c2 - c1 + 1));
                sum = sum.saturating_add(area);
                if sum > max_u64 {
                    return MultiPasteOutcome::Oversized { cell_count: sum };
                }
            }
            sum
        } else {
            let disjoint = disjoint_union_rects(&vis_rects);
            let mut sum = 0u64;
            for &(r1, c1, r2, c2) in &disjoint {
                let area = u64::from(r2 - r1 + 1).saturating_mul(u64::from(c2 - c1 + 1));
                sum = sum.saturating_add(area);
                if sum > max_u64 {
                    return MultiPasteOutcome::Oversized { cell_count: sum };
                }
            }
            sum
        };
        return MultiPasteOutcome::Target(MultiPasteTarget::ScatteredScalar {
            rects: vis_rects,
            cell_count,
        });
    }

    // Non-Cartesian multi-cell source: allow pasting when every selected area is pairwise
    // disjoint and independently matches or tiles `(base_h, base_w)`.
    if !block_candidates.is_empty()
        && rects_are_pairwise_disjoint(&vis_rects)
        && block_candidates
            .iter()
            .all(|(vr, _, w)| vr.len() % base_h == 0 && w % base_w == 0)
    {
        let mut total = 0u64;
        let mut blocks = Vec::with_capacity(block_candidates.len());
        for (dst_rows, dst_col, dst_width) in block_candidates {
            let h = dst_rows.len();
            let area = u64::from(h).saturating_mul(u64::from(dst_width));
            total = total.saturating_add(area);
            if total > max_u64 {
                return MultiPasteOutcome::Oversized { cell_count: total };
            }
            blocks.push(MultiPasteBlock {
                dst_rows,
                dst_col,
                dst_width,
                repeat_rows: h / base_h,
                repeat_cols: dst_width / base_w,
            });
        }
        return MultiPasteOutcome::Target(MultiPasteTarget::Blocks {
            blocks,
            cell_count: total,
        });
    }

    MultiPasteOutcome::IncompatibleMultiSelection
}

/// Source coordinate axis: contiguous `[start, start + len - 1]` or compact explicit indices.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SourceAxis {
    Contiguous { start: u32, len: u32 },
    Explicit(Vec<u32>),
}

impl SourceAxis {
    pub fn from_bounds_and_explicit(first: u32, last: u32, explicit: Option<&[u32]>) -> Self {
        match explicit {
            Some(items) => Self::Explicit(items.to_vec()),
            None => Self::Contiguous {
                start: first,
                len: if first <= last { last - first + 1 } else { 0 },
            },
        }
    }

    #[inline]
    pub fn len(&self) -> u32 {
        match self {
            Self::Contiguous { len, .. } => *len,
            Self::Explicit(v) => v.len() as u32,
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub fn at(&self, idx: u32) -> u32 {
        match self {
            Self::Contiguous { start, .. } => start + idx,
            Self::Explicit(v) => v[idx as usize],
        }
    }

    pub fn index_of(&self, phys: u32) -> Option<u32> {
        match self {
            Self::Contiguous { start, len } => {
                (phys >= *start && phys - *start < *len).then(|| phys - *start)
            }
            Self::Explicit(v) => v.binary_search(&phys).ok().map(|i| i as u32),
        }
    }

    pub fn bounds(&self) -> Option<(u32, u32)> {
        match self {
            Self::Contiguous { start, len } if *len > 0 => Some((*start, *start + *len - 1)),
            Self::Explicit(v) if !v.is_empty() => Some((v[0], *v.last().unwrap())),
            _ => None,
        }
    }

    /// Physical runs covering this axis (coalescing adjacent explicit coordinates).
    pub fn physical_runs(&self) -> Vec<(u32, u32)> {
        match self {
            Self::Contiguous { start, len } if *len > 0 => vec![(*start, *start + *len - 1)],
            Self::Explicit(v) if !v.is_empty() => {
                MappedRows::from_explicit_rows(v).intervals()
            }
            _ => Vec::new(),
        }
    }
}

/// Execution backend selected from a [`CellTransferPlan`] and session constraints.
///
/// Prevents million-cell transfers from ever expanding into million-element
/// dense undo/edit vectors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferExecutionStrategy {
    /// Dense per-cell delta transaction (small/medium edits, collab-safe, supports LastPasteState).
    DenseDelta,
    /// Sparse key-set delta transaction (large sparse selections in collab or cut mode).
    SparseDelta,
    /// Streaming CoW sheet-snapshot batch (non-collab large edits > COW threshold).
    CowBatch,
    /// Metadata-only interval update (e.g., whole-column PasteValidation without cell materialization).
    MetadataIntervalOnly,
}

/// Unified outcome of resolving source tile dimensions against the active selection
/// and filtered visible rows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TilingOutcome {
    /// Selection contains zero visible cells under the active filter.
    NoVisibleCells,
    /// Destination would exceed `MAX_ROWS` or `MAX_COLS`.
    OutOfBounds,
    /// Selection is a clean integer multiple of `(base_h, base_w)` whose visible
    /// cell count exceeds `max_dense_cells` (eligible for 1-row sparse / interval fast paths).
    OversizedTiled {
        dst_rows: MappedRows,
        dst_col: u32,
        dst_width: u32,
        repeat_rows: u32,
        repeat_cols: u32,
    },
    /// Selection tiles cleanly within `max_dense_cells`.
    Tiled {
        dst_rows: MappedRows,
        dst_col: u32,
        dst_width: u32,
        repeat_rows: u32,
        repeat_cols: u32,
    },
    /// Selection visible dimensions exactly equal `(base_h, base_w)`.
    ExactSelection {
        dst_rows: MappedRows,
        dst_col: u32,
    },
    /// Selection does not tile cleanly; paste anchors at `anchor` for `(base_h, base_w)` visible rows.
    AnchorOnly {
        dst_rows: MappedRows,
        dst_col: u32,
    },
}

/// Unified tiling + filtered-row resolver shared by ordinary paste (`paste.rs`)
/// and Paste Special (`special.rs`).
pub fn resolve_tiling(
    sh: &Sheet,
    base_h: u32,
    base_w: u32,
    selection: Rect,
    anchor: (u32, u32),
    allow_tiling: bool,
    max_dense_cells: usize,
) -> TilingOutcome {
    if base_h == 0 || base_w == 0 {
        return TilingOutcome::NoVisibleCells;
    }
    let (sel_r1, sel_c1, sel_r2, sel_c2) = selection;
    let sel_w = sel_c2 - sel_c1 + 1;
    if !allow_tiling
        && (sel_r1 != sel_r2 || sel_c1 != sel_c2)
        && sh.hidden_rows.intersects_range(sel_r1, sel_r2)
        && MappedRows::visible_in_range(
            sh,
            sel_r1,
            sel_r2,
            RowFilterMode::FilterAndUserWhenFiltered,
        )
        .is_empty()
    {
        return TilingOutcome::NoVisibleCells;
    }

    if allow_tiling {
        let vis_sel = MappedRows::visible_in_range(
            sh,
            sel_r1,
            sel_r2,
            RowFilterMode::FilterAndUserWhenFiltered,
        );
        if vis_sel.is_empty() {
            return TilingOutcome::NoVisibleCells;
        }
        let eff_h = vis_sel.len();
        let is_tiled =
            (eff_h > base_h || sel_w > base_w) && eff_h % base_h == 0 && sel_w % base_w == 0;
        if is_tiled {
            let area = u64::from(eff_h).saturating_mul(u64::from(sel_w));
            let repeat_rows = eff_h / base_h;
            let repeat_cols = sel_w / base_w;
            if area > max_dense_cells as u64 {
                return TilingOutcome::OversizedTiled {
                    dst_rows: vis_sel,
                    dst_col: sel_c1,
                    dst_width: sel_w,
                    repeat_rows,
                    repeat_cols,
                };
            }
            return TilingOutcome::Tiled {
                dst_rows: vis_sel,
                dst_col: sel_c1,
                dst_width: sel_w,
                repeat_rows,
                repeat_cols,
            };
        }
        if eff_h == base_h && sel_w == base_w {
            return TilingOutcome::ExactSelection {
                dst_rows: vis_sel,
                dst_col: sel_c1,
            };
        }
    }

    if anchor.1.saturating_add(base_w - 1) >= MAX_COLS {
        return TilingOutcome::OutOfBounds;
    }
    let Some(dst_rows) = MappedRows::from_sheet_anchor(sh, anchor.0, base_h) else {
        return TilingOutcome::OutOfBounds;
    };
    TilingOutcome::AnchorOnly {
        dst_rows,
        dst_col: anchor.1,
    }
}

/// Pure, compact plan describing one cell-transfer operation from source to destination.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CellTransferPlan {
    pub policy: CellTransferPolicy,
    pub src_sheet: Option<usize>,
    pub dst_sheet: usize,
    pub src_rows: SourceAxis,
    pub src_cols: SourceAxis,
    /// Post-transpose single-tile height in destination space.
    pub tile_height: u32,
    /// Post-transpose single-tile width in destination space.
    pub tile_width: u32,
    /// Vertical tile repetitions (`dest_height = tile_height * repeat_rows`).
    pub repeat_rows: u32,
    /// Horizontal tile repetitions (`dest_width = tile_width * repeat_cols`).
    pub repeat_cols: u32,
    /// Destination mapped physical rows (`O(hidden_intervals)`).
    pub dst_rows: MappedRows,
    /// Destination starting column.
    pub dst_col: u32,
    /// Whether source `(r, c)` is transposed into destination `(c, r)`.
    pub transpose: bool,
    /// Whether blank source cells skip overwriting destination cells.
    pub skip_blanks: bool,
    /// Optional ordered non-overlapping row-band mask restricting which destination
    /// rectangles are written (used by `skip_blanks` and `TableAutoExpand` gap-fill).
    pub write_mask: Option<Vec<Rect>>,
}

impl CellTransferPlan {
    /// Construct a general transfer plan.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        policy: CellTransferPolicy,
        src_sheet: Option<usize>,
        dst_sheet: usize,
        src_rows: SourceAxis,
        src_cols: SourceAxis,
        tile_height: u32,
        tile_width: u32,
        repeat_rows: u32,
        repeat_cols: u32,
        dst_rows: MappedRows,
        dst_col: u32,
        transpose: bool,
        skip_blanks: bool,
        write_mask: Option<Vec<Rect>>,
    ) -> Self {
        Self {
            policy,
            src_sheet,
            dst_sheet,
            src_rows,
            src_cols,
            tile_height,
            tile_width,
            repeat_rows,
            repeat_cols,
            dst_rows,
            dst_col,
            transpose,
            skip_blanks,
            write_mask,
        }
    }

    /// Plan a contiguous 1:1 rectangle move or drag-copy on the same sheet.
    pub fn for_rect_transfer(
        policy: CellTransferPolicy,
        sheet: usize,
        src_rect: Rect,
        dst_origin: (u32, u32),
    ) -> Option<Self> {
        let h = src_rect.2.checked_sub(src_rect.0)?.checked_add(1)?;
        let w = src_rect.3.checked_sub(src_rect.1)?.checked_add(1)?;
        if dst_origin.1.checked_add(w - 1)? >= MAX_COLS {
            return None;
        }
        let dst_rows = MappedRows::contiguous(dst_origin.0, h)?;
        Some(Self {
            policy,
            src_sheet: Some(sheet),
            dst_sheet: sheet,
            src_rows: SourceAxis::Contiguous {
                start: src_rect.0,
                len: h,
            },
            src_cols: SourceAxis::Contiguous {
                start: src_rect.1,
                len: w,
            },
            tile_height: h,
            tile_width: w,
            repeat_rows: 1,
            repeat_cols: 1,
            dst_rows,
            dst_col: dst_origin.1,
            transpose: false,
            skip_blanks: false,
            write_mask: None,
        })
    }

    /// Plan a whole-column paste `(0..MAX_ROWS, first..=last) -> (0..MAX_ROWS, dest..=dest+w-1)`.
    pub fn for_whole_columns(
        values_only: bool,
        src_sheet: Option<usize>,
        dst_sheet: usize,
        first_col: u32,
        last_col: u32,
        dest_col: u32,
    ) -> Option<Self> {
        if first_col > last_col || last_col >= MAX_COLS || dest_col >= MAX_COLS {
            return None;
        }
        let w = last_col - first_col + 1;
        if dest_col.checked_add(w - 1)? >= MAX_COLS {
            return None;
        }
        let policy = CellTransferPolicy::for_op(if values_only {
            TransferOpKind::PasteValues
        } else {
            TransferOpKind::PasteAll
        });
        let dst_rows = MappedRows::contiguous(0, MAX_ROWS)?;
        Some(Self {
            policy,
            src_sheet,
            dst_sheet,
            src_rows: SourceAxis::Contiguous {
                start: 0,
                len: MAX_ROWS,
            },
            src_cols: SourceAxis::Contiguous {
                start: first_col,
                len: w,
            },
            tile_height: MAX_ROWS,
            tile_width: w,
            repeat_rows: 1,
            repeat_cols: 1,
            dst_rows,
            dst_col: dest_col,
            transpose: false,
            skip_blanks: false,
            write_mask: None,
        })
    }

    /// Plan a vertical or horizontal fill (`Ctrl+D` / `Ctrl+R` / fill down) using compact
    /// visible-row intervals.
    pub fn for_fill(
        policy: CellTransferPolicy,
        sheet: usize,
        src_rows: SourceAxis,
        src_cols: SourceAxis,
        dst_rows: MappedRows,
        dst_col: u32,
        dst_width: u32,
    ) -> Option<Self> {
        let tile_h = src_rows.len();
        let tile_w = src_cols.len();
        if tile_h == 0 || tile_w == 0 || dst_rows.is_empty() || dst_width == 0 {
            return None;
        }
        let repeat_rows = (dst_rows.len() / tile_h).max(1);
        let repeat_cols = (dst_width / tile_w).max(1);
        Some(Self {
            policy,
            src_sheet: Some(sheet),
            dst_sheet: sheet,
            src_rows,
            src_cols,
            tile_height: tile_h,
            tile_width: tile_w,
            repeat_rows,
            repeat_cols,
            dst_rows,
            dst_col,
            transpose: false,
            skip_blanks: false,
            write_mask: None,
        })
    }

    /// Plan a single-row structured table auto-expansion (`TableAutoExpand`) from `src_row`
    /// to `dst_row` across columns `[c1, c2]`, computing the `FillMissingOnly` DV gap mask
    /// so independently validated destination cells are never overwritten.
    pub fn for_table_auto_expand(
        sh: &Sheet,
        sheet: usize,
        src_row: u32,
        dst_row: u32,
        c1: u32,
        c2: u32,
    ) -> Option<Self> {
        if c1 > c2 || dst_row >= MAX_ROWS || c2 >= MAX_COLS {
            return None;
        }
        let w = c2 - c1 + 1;
        let policy = CellTransferPolicy::for_op(TransferOpKind::TableAutoExpand);
        let write_mask = if policy.fills_missing_dv_only() {
            Some(fill_missing_dv_row_mask(sh, dst_row, c1, c2))
        } else {
            None
        };
        Some(Self {
            policy,
            src_sheet: Some(sheet),
            dst_sheet: sheet,
            src_rows: SourceAxis::Contiguous {
                start: src_row,
                len: 1,
            },
            src_cols: SourceAxis::Contiguous { start: c1, len: w },
            tile_height: 1,
            tile_width: w,
            repeat_rows: 1,
            repeat_cols: 1,
            dst_rows: MappedRows::contiguous(dst_row, 1)?,
            dst_col: c1,
            transpose: false,
            skip_blanks: false,
            write_mask,
        })
    }

    /// Whole-column streaming paste replaces column defaults and explicit
    /// overrides together. Permission checks and the writer must agree on this.
    pub fn replaces_full_column_styles(&self) -> bool {
        self.policy.writes_styles()
            && !self.skip_blanks
            && self.write_mask.is_none()
            && !self.dst_rows.is_filtered()
            && self.dst_rows.first_row() == Some(0)
            && self.dest_height() == MAX_ROWS
    }

    #[inline]
    pub fn dest_height(&self) -> u32 {
        self.dst_rows.len()
    }

    #[inline]
    pub fn dest_width(&self) -> u32 {
        self.tile_width.saturating_mul(self.repeat_cols)
    }

    #[inline]
    pub fn dest_area(&self) -> u64 {
        u64::from(self.dest_height()).saturating_mul(u64::from(self.dest_width()))
    }

    #[inline]
    pub fn dest_row_at(&self, dst_r_off: u32) -> u32 {
        self.dst_rows.at(dst_r_off)
    }

    #[inline]
    pub fn dest_col_at(&self, dst_c_off: u32) -> u32 {
        self.dst_col + dst_c_off
    }

    fn runs_mask(&self) -> impl Fn(u32, u32) -> bool + '_ {
        // Skip-blank paste uses sorted, disjoint spans per row. Avoid scanning
        // the entire mask for each rich cell on a fragmented selection.
        let row_spans = self.write_mask.as_ref().is_some_and(|ranges| {
            ranges.iter().all(|rect| rect.0 == rect.2)
                && ranges.is_sorted_by_key(|rect| (rect.0, rect.3))
        });
        move |r, c| self.write_mask.as_ref().is_none_or(|ranges| {
            if row_spans {
                let i = ranges.partition_point(|rect| (rect.0, rect.3) < (r, c));
                ranges.get(i).is_some_and(|rect| rect.0 == r && rect.1 <= c)
            } else {
                ranges.iter().any(|&(a,b,z,d)| (a..=z).contains(&r) && (b..=d).contains(&c))
            }
        })
    }

    fn transfers_runs(&self, sheet: &Sheet, source: &CopiedRuns) -> bool {
        use AttributeTransferMode::{Clear, Copy};
        matches!(self.policy.rich_text, Copy | Clear)
            && self.tile_height > 0 && self.tile_width > 0
            && (!sheet.rich.is_empty() || !source.is_empty())
    }

    fn stale_runs<'a>(
        &'a self, sheet: &'a Sheet, source: &'a CopiedRuns, writable: &'a impl Fn(u32, u32) -> bool,
    ) -> impl Iterator<Item = (u32, u32)> + 'a {
        let copy = self.policy.rich_text == AttributeTransferMode::Copy;
        sheet.rich.keys().copied().filter(move |&(r, c)| {
            let Some(i) = self.dst_rows.logical_of(r) else { return false };
            let Some(j) = c.checked_sub(self.dst_col).filter(|&j| j < self.dest_width()) else { return false };
            let (i, j) = (i % self.tile_height, j % self.tile_width);
            let key = if self.transpose { (j, i) } else { (i, j) };
            writable(r, c) && (!copy || !source.contains_key(&key))
        })
    }

    /// A true return from the visitor stops a preflight at its first change.
    fn visit_incoming_runs(
        &self, source: &CopiedRuns, writable: &impl Fn(u32, u32) -> bool,
        mut visit: impl FnMut(u32, u32, &Vec<crate::richtext::RichRun>, &str) -> bool,
    ) -> bool {
        if self.policy.rich_text != AttributeTransferMode::Copy { return false; }
        for (&(i, j), runs) in source.iter() {
            let (i, j) = if self.transpose { (j, i) } else { (i, j) };
            if i >= self.tile_height || j >= self.tile_width { continue; }
            let text = crate::richtext::runs_text(runs);
            for row in (i..self.dest_height()).step_by(self.tile_height as usize) {
                let r = self.dest_row_at(row);
                for col in (j..self.dest_width()).step_by(self.tile_width as usize) {
                    let c = self.dest_col_at(col);
                    if writable(r, c) && visit(r, c, runs, &text) { return true; }
                }
            }
        }
        false
    }

    /// The target text will be written later. Compare the projected runs
    /// against the current ones, including removals on values-only paste.
    pub fn changes_copied_runs(&self, sheet: &Sheet, source: &CopiedRuns) -> bool {
        if !self.transfers_runs(sheet, source) { return false; }
        let writable = self.runs_mask();
        self.stale_runs(sheet, source, &writable).next().is_some()
            || self.visit_incoming_runs(source, &writable, |r, c, runs, _| {
                sheet.rich.get(&(r, c)) != Some(runs)
            })
    }

    /// Apply character formatting after writing cells. Ordinary OOXML runs live
    /// outside Cell, so equal text can still be a formatting change.
    pub fn apply_copied_runs(&self, wb: &mut crate::Workbook, source: &CopiedRuns) {
        let sheet = wb.sheet_mut(self.dst_sheet);
        if !self.transfers_runs(sheet, source) { return; }
        let writable = self.runs_mask();
        let stale: Vec<_> = self.stale_runs(sheet, source, &writable).collect();
        let mut changed = !stale.is_empty();
        for key in stale {
            sheet.rich.remove(&key);
        }
        self.visit_incoming_runs(source, &writable, |r, c, runs, text| {
            if sheet.rich.get(&(r, c)) != Some(runs)
                && sheet.get_view(r, c).and_then(|cell| cell.literal_text()).is_some_and(|v| v.as_ref() == text)
            {
                sheet.rich.insert((r, c), runs.clone());
                changed = true;
            }
            false
        });
        if changed {
            sheet.rich_dirty = true;
            sheet.bump_display_style_revision();
        }
    }

    /// Physical bounding rectangle of the destination, or `None` if empty.
    pub fn dest_bounding_rect(&self) -> Option<Rect> {
        let w = self.dest_width();
        if w == 0 || self.dst_rows.is_empty() {
            return None;
        }
        Some((
            self.dst_rows.first_row()?,
            self.dst_col,
            self.dst_rows.last_row()?,
            self.dst_col + w - 1,
        ))
    }

    /// Physical bounding rectangle of the source, or `None` if empty.
    pub fn source_bounding_rect(&self) -> Option<Rect> {
        let (r1, r2) = self.src_rows.bounds()?;
        let (c1, c2) = self.src_cols.bounds()?;
        Some((r1, c1, r2, c2))
    }

    /// Physical `(src_row, src_col)` corresponding to logical destination offset `(dst_r_off, dst_c_off)`.
    pub fn source_coord_for_dest(&self, dst_r_off: u32, dst_c_off: u32) -> (u32, u32) {
        let tr = dst_r_off % self.tile_height;
        let tc = dst_c_off % self.tile_width;
        let (sr_idx, sc_idx) = if self.transpose { (tc, tr) } else { (tr, tc) };
        (self.src_rows.at(sr_idx), self.src_cols.at(sc_idx))
    }

    /// Signed `(dr, dc)` formula translation shift for destination offset `(dst_r_off, dst_c_off)`.
    pub fn formula_shift_for_dest(&self, dst_r_off: u32, dst_c_off: u32) -> (i64, i64) {
        let (sr, sc) = self.source_coord_for_dest(dst_r_off, dst_c_off);
        let dr = i64::from(self.dst_rows.at(dst_r_off)) - i64::from(sr);
        let dc = i64::from(self.dst_col + dst_c_off) - i64::from(sc);
        (dr, dc)
    }

    /// Compact destination rectangles participating in the transfer (respecting `write_mask`
    /// and filtered visible row intervals).
    pub fn target_rects(&self) -> Vec<Rect> {
        if let Some(mask) = &self.write_mask {
            return mask.clone();
        }
        let w = self.dest_width();
        if w == 0 || self.dst_rows.is_empty() {
            return Vec::new();
        }
        self.dst_rows.rects(self.dst_col, self.dst_col + w - 1).collect()
    }

    /// Map compact source-space rectangles (e.g. captured DV or CF rules) into physical
    /// destination rectangles respecting transpose, tiling, visible row runs, and `write_mask`.
    pub fn map_source_rects(&self, compact_src_rects: &[Rect]) -> Vec<Rect> {
        mapped_ranges_with_rows(
            compact_src_rects,
            self.dst_col,
            (self.tile_height, self.tile_width),
            (self.dest_height(), self.dest_width()),
            &self.dst_rows,
            self.transpose,
            self.write_mask.as_deref(),
        )
    }

    /// Choose the optimal execution backend without ever forcing million-cell dense expansion.
    pub fn select_strategy(
        &self,
        in_collab_room: bool,
        dense_cap: usize,
        cow_threshold: usize,
        sparse_source: bool,
    ) -> TransferExecutionStrategy {
        let area = self.dest_area();
        if self.policy.is_metadata_only() && area > dense_cap as u64 {
            return TransferExecutionStrategy::MetadataIntervalOnly;
        }
        if !in_collab_room
            && !self.policy.clears_source()
            && area > cow_threshold as u64
        {
            return TransferExecutionStrategy::CowBatch;
        }
        if sparse_source {
            return TransferExecutionStrategy::SparseDelta;
        }
        TransferExecutionStrategy::DenseDelta
    }
}

// ============================================================================
// Pure Interval Geometry Helpers (Shared by CF, DV, TableGrowth, Paste, Fill)
// ============================================================================

/// Compress an absolute interval `[first, last]` into compact clipboard coordinates
/// within `limit = (min, max)` or an explicit sorted `items` list.
pub fn compact_axis_range(
    first: u32,
    last: u32,
    limit: (u32, u32),
    items: Option<&[u32]>,
) -> Option<(u32, u32)> {
    if let Some(items) = items {
        let start = items.partition_point(|v| *v < first);
        let end = items.partition_point(|v| *v <= last);
        return (start < end).then(|| (start as u32, end as u32 - 1));
    }
    let lo = first.max(limit.0);
    let hi = last.min(limit.1);
    (lo <= hi).then(|| (lo - limit.0, hi - limit.0))
}

/// Tile a compact interval `[first, last]` of period `tile` across `[0, size)`.
pub fn repeated_intervals(first: u32, last: u32, tile: u32, size: u32) -> Vec<(u32, u32)> {
    if tile == 0 || size == 0 || first > last {
        return Vec::new();
    }
    if first == 0 && last + 1 == tile {
        return vec![(0, size - 1)];
    }
    (0..size)
        .step_by(tile as usize)
        .take_while(|base| base + first < size)
        .map(|base| (base + first, (base + last).min(size - 1)))
        .collect()
}

/// Find contiguous physical row runs for logical `[first, last]` via binary splitting,
/// avoiding O(height) loops for million-row columns.
pub fn physical_runs_with(first: u32, last: u32, at: &impl Fn(u32) -> u32) -> Vec<(u32, u32)> {
    if first > last {
        return Vec::new();
    }
    let start = at(first);
    let end = at(last);
    if end - start == last - first {
        return vec![(start, end)];
    }
    let mut runs = Vec::new();
    let mut lo = first;
    while lo <= last {
        let run_start = at(lo);
        let mut hi = last;
        let mut run_end = lo;
        while run_end < hi {
            let mid = run_end + (hi - run_end).div_ceil(2);
            if at(mid) - run_start == mid - lo {
                run_end = mid;
            } else {
                hi = mid - 1;
            }
        }
        runs.push((run_start, at(run_end)));
        lo = run_end + 1;
    }
    runs
}

/// Return true when `cuts` are strictly ordered, pairwise-disjoint horizontal row bands
/// where every rectangle in the same row band shares `(r1, r2)` with strictly increasing columns,
/// and successive bands have strictly non-overlapping `r2 < next.r1`.
fn cuts_are_ordered_row_bands(cuts: &[Rect]) -> bool {
    if cuts.iter().any(|&(r1, c1, r2, c2)| r1 > r2 || c1 > c2) {
        return false;
    }
    cuts.windows(2).all(|w| {
        let (a, b) = (w[0], w[1]);
        if a.0 == b.0 && a.2 == b.2 {
            a.3 < b.1
        } else {
            a.2 < b.0
        }
    })
}

/// Map compact source rectangles into destination physical rectangles using a callback row mapper.
pub fn mapped_ranges_with(
    source: &[Rect],
    col: u32,
    tile: (u32, u32),
    size: (u32, u32),
    at: &impl Fn(u32) -> u32,
    transpose: bool,
    mask: Option<&[Rect]>,
) -> Vec<Rect> {
    let mask_ordered = mask.is_some_and(cuts_are_ordered_row_bands);
    let mut ranges = Vec::new();
    for &(mut a, mut b, mut c, mut d) in source {
        if transpose {
            std::mem::swap(&mut a, &mut b);
            std::mem::swap(&mut c, &mut d);
        }
        let columns = repeated_intervals(b, d, tile.1, size.1);
        for (top, bottom) in repeated_intervals(a, c, tile.0, size.0) {
            for (r1, r2) in physical_runs_with(top, bottom, at) {
                for &(left, right) in &columns {
                    let rect = (r1, col + left, r2, col + right);
                    if let Some(mask) = mask {
                        let slice = if mask_ordered {
                            let lo = mask.partition_point(|p| p.2 < r1);
                            let hi = mask.partition_point(|p| p.0 <= r2);
                            &mask[lo..hi]
                        } else {
                            mask
                        };
                        for &(mr, mc, ms, md) in slice {
                            let part = (r1.max(mr), rect.1.max(mc), r2.min(ms), rect.3.min(md));
                            if part.0 <= part.2 && part.1 <= part.3 {
                                ranges.push(part);
                            }
                        }
                    } else {
                        ranges.push(rect);
                    }
                }
            }
        }
    }
    ranges.sort_unstable();
    ranges.dedup();
    ranges
}

/// Map compact source rectangles into destination physical rectangles using [`MappedRows`].
pub fn mapped_ranges_with_rows(
    source: &[Rect],
    col: u32,
    tile: (u32, u32),
    size: (u32, u32),
    rows: &MappedRows,
    transpose: bool,
    mask: Option<&[Rect]>,
) -> Vec<Rect> {
    let mask_ordered = mask.is_some_and(cuts_are_ordered_row_bands);
    let mut ranges = Vec::new();
    for &(mut a, mut b, mut c, mut d) in source {
        if transpose {
            std::mem::swap(&mut a, &mut b);
            std::mem::swap(&mut c, &mut d);
        }
        let columns = repeated_intervals(b, d, tile.1, size.1);
        for (top, bottom) in repeated_intervals(a, c, tile.0, size.0) {
            for (r1, r2) in rows.physical_runs(top, bottom) {
                for &(left, right) in &columns {
                    let rect = (r1, col + left, r2, col + right);
                    if let Some(mask) = mask {
                        let slice = if mask_ordered {
                            let lo = mask.partition_point(|p| p.2 < r1);
                            let hi = mask.partition_point(|p| p.0 <= r2);
                            &mask[lo..hi]
                        } else {
                            mask
                        };
                        for &(mr, mc, ms, md) in slice {
                            let part = (r1.max(mr), rect.1.max(mc), r2.min(ms), rect.3.min(md));
                            if part.0 <= part.2 && part.1 <= part.3 {
                                ranges.push(part);
                            }
                        }
                    } else {
                        ranges.push(rect);
                    }
                }
            }
        }
    }
    ranges.sort_unstable();
    ranges.dedup();
    ranges
}

/// Compute contiguous target rectangles covering `(0..size.0, col..col+size.1)`.
pub fn target_ranges_with(col: u32, size: (u32, u32), at: &impl Fn(u32) -> u32) -> Vec<Rect> {
    if size.0 == 0 || size.1 == 0 {
        return Vec::new();
    }
    physical_runs_with(0, size.0 - 1, at)
        .into_iter()
        .map(|(a, b)| (a, col, b, col + size.1 - 1))
        .collect()
}

/// Test whether `rect` intersects any rectangle in `cuts`.
///
/// Works for arbitrary (including non-row-band, non-monotonic-`r2`, or unsorted) cut slices.
pub fn touches_cuts((r, c, s, d): Rect, cuts: &[Rect]) -> bool {
    cuts.iter()
        .any(|&(cr1, cc1, cr2, cc2)| cr1 <= s && cr2 >= r && cc1 <= d && cc2 >= c)
}

/// Subtract `cuts` from each rectangle in `ranges`, preserving exact 2D set difference.
///
/// Uses an `O(log N + K)` band-sweep fast path when `cuts` are strictly ordered disjoint
/// horizontal row bands, and falls back to exact 2D rectangle subtraction (`subtract_rects_as_bands`)
/// for arbitrary non-band / non-monotonic-`r2` cut sets (such as `MultiPasteTarget::disjoint_physical_rects()`).
pub fn remaining_ranges(ranges: &[Rect], cuts: &[Rect]) -> Vec<Rect> {
    if cuts.is_empty() {
        return ranges.to_vec();
    }
    if !cuts_are_ordered_row_bands(cuts) {
        let mut out = Vec::new();
        for &rect in ranges {
            if !touches_cuts(rect, cuts) {
                out.push(rect);
            } else {
                out.extend(subtract_rects_as_bands(&[rect], cuts));
            }
        }
        return out;
    }
    let mut out = Vec::new();
    for &(top, left, bottom, right) in ranges {
        let first = cuts.partition_point(|cut| cut.2 < top);
        let last = cuts.partition_point(|cut| cut.0 <= bottom);
        let mut row = top;
        for band in cuts[first..last].chunk_by(|a, b| a.0 == b.0 && a.2 == b.2) {
            let y1 = band[0].0.max(top);
            let y2 = band[0].2.min(bottom);
            let start = band.partition_point(|cut| cut.3 < left);
            let end = band.partition_point(|cut| cut.1 <= right);
            if start == end {
                continue;
            }
            if row < y1 {
                out.push((row, left, y1 - 1, right));
            }
            let mut x = left;
            for &(_, a, _, b) in &band[start..end] {
                if x < a {
                    out.push((y1, x, y2, a - 1));
                }
                x = b + 1;
            }
            if x <= right {
                out.push((y1, x, y2, right));
            }
            row = y2 + 1;
        }
        if row <= bottom {
            out.push((row, left, bottom, right));
        }
    }
    out
}

/// Coalesce vertically adjacent identical row bands into taller rectangles.
pub fn compact_row_bands(cuts: &[Rect]) -> Vec<Rect> {
    let mut out = Vec::<Rect>::new();
    let mut previous = 0;
    for band in cuts.chunk_by(|a, b| a.0 == b.0 && a.2 == b.2) {
        let last = &mut out[previous..];
        if last.len() == band.len()
            && last[0].2 + 1 == band[0].0
            && last.iter().zip(band).all(|(a, b)| a.1 == b.1 && a.3 == b.3)
        {
            for rect in last {
                rect.2 = band[0].2;
            }
        } else {
            previous = out.len();
            out.extend_from_slice(band);
        }
    }
    out
}

/// Subtract arbitrary (potentially unsorted or overlapping) `cuts` from `targets`,
/// returning strictly ordered, pairwise-disjoint horizontal row bands `(r1, c1, r2, c2)`
/// where every rectangle intersecting any row `y` shares the exact same `(r1, r2)` band.
pub fn subtract_rects_as_bands(targets: &[Rect], cuts: &[Rect]) -> Vec<Rect> {
    let valid_targets: Vec<Rect> = targets
        .iter()
        .copied()
        .filter(|&(r1, c1, r2, c2)| r1 <= r2 && c1 <= c2)
        .collect();
    if valid_targets.is_empty() {
        return Vec::new();
    }
    let mut min_r = u32::MAX;
    let mut min_c = u32::MAX;
    let mut max_r = 0u32;
    let mut max_c = 0u32;
    for &(r1, c1, r2, c2) in &valid_targets {
        min_r = min_r.min(r1);
        min_c = min_c.min(c1);
        max_r = max_r.max(r2);
        max_c = max_c.max(c2);
    }
    let clamped_cuts: Vec<Rect> = cuts
        .iter()
        .copied()
        .filter(|&(r1, c1, r2, c2)| {
            r1 <= r2 && c1 <= c2 && r1 <= max_r && r2 >= min_r && c1 <= max_c && c2 >= min_c
        })
        .map(|(r1, c1, r2, c2)| (r1.max(min_r), c1.max(min_c), r2.min(max_r), c2.min(max_c)))
        .collect();

    let mut ys: Vec<u64> = Vec::with_capacity((valid_targets.len() + clamped_cuts.len()) * 2);
    for &(r1, _, r2, _) in valid_targets.iter().chain(clamped_cuts.iter()) {
        ys.push(u64::from(r1));
        ys.push(u64::from(r2) + 1);
    }
    ys.sort_unstable();
    ys.dedup();

    let merge_spans = |spans: &mut Vec<(u32, u32)>| {
        if spans.len() <= 1 {
            return;
        }
        spans.sort_unstable();
        let mut write = 0usize;
        for i in 1..spans.len() {
            let (s, e) = spans[i];
            if s <= spans[write].1.saturating_add(1) {
                spans[write].1 = spans[write].1.max(e);
            } else {
                write += 1;
                spans[write] = (s, e);
            }
        }
        spans.truncate(write + 1);
    };

    let mut out = Vec::new();
    let mut t_cols = Vec::new();
    let mut c_cols = Vec::new();
    for win in ys.windows(2) {
        let y_lo = win[0] as u32;
        let y_hi = (win[1] - 1) as u32;
        t_cols.clear();
        for &(r1, c1, r2, c2) in &valid_targets {
            if r1 <= y_lo && r2 >= y_hi {
                t_cols.push((c1, c2));
            }
        }
        if t_cols.is_empty() {
            continue;
        }
        merge_spans(&mut t_cols);

        c_cols.clear();
        for &(r1, c1, r2, c2) in &clamped_cuts {
            if r1 <= y_lo && r2 >= y_hi {
                c_cols.push((c1, c2));
            }
        }
        merge_spans(&mut c_cols);

        let mut ci = 0usize;
        for &(t_left, t_right) in &t_cols {
            while ci < c_cols.len() && c_cols[ci].1 < t_left {
                ci += 1;
            }
            let mut left = t_left;
            let mut exhausted = false;
            let mut scan = ci;
            while scan < c_cols.len() && c_cols[scan].0 <= t_right {
                let (cl, cr) = c_cols[scan];
                if left < cl {
                    out.push((y_lo, left, y_hi, cl - 1));
                }
                if cr >= t_right {
                    exhausted = true;
                    break;
                }
                left = cr + 1;
                scan += 1;
            }
            if !exhausted && left <= t_right {
                out.push((y_lo, left, y_hi, t_right));
            }
        }
    }
    compact_row_bands(&out)
}

/// Compute the `FillMissingOnly` write mask for data validation across arbitrary
/// `targets`, excluding every cell already covered by any existing validation rule on
/// `sh` (even when `sh.dv` rules are unsorted or overlap across single/multi-row ranges).
///
/// The returned rectangles are strictly ordered, pairwise-disjoint horizontal row bands
/// suitable for `compact_row_bands`, `remaining_ranges`, and `mapped_ranges_with_rows`.
pub fn fill_missing_dv_mask(sh: &Sheet, targets: &[Rect]) -> Vec<Rect> {
    let existing: Vec<Rect> = sh
        .dv
        .iter()
        .flat_map(|rule| rule.ranges.iter().copied())
        .collect();
    subtract_rects_as_bands(targets, &existing)
}

/// Compute the `FillMissingOnly` write mask for data validation on `row` across
/// columns `[left, right]`, excluding any column spans already covered by an
/// existing validation rule on `sh`.
pub fn fill_missing_dv_row_mask(sh: &Sheet, row: u32, left: u32, right: u32) -> Vec<Rect> {
    if left > right {
        return Vec::new();
    }
    fill_missing_dv_mask(sh, &[(row, left, row, right)])
}

/// Intern `imported_source` while preserving the destination cell's original `(locked, hidden)`
/// protection flags (used by `PasteFormats` on protected sheets).
pub(crate) fn intern_protected_format_id(
    styles: &mut crate::style::StyleTable,
    dst_locked: bool,
    dst_hidden: bool,
    imported_source: u16,
    cache: &mut std::collections::HashMap<(bool, bool, u16), u16>,
) -> u16 {
    *cache
        .entry((dst_locked, dst_hidden, imported_source))
        .or_insert_with(|| {
            let src_st = styles.get(imported_source);
            if src_st.locked == dst_locked && src_st.hidden == dst_hidden {
                return imported_source;
            }
            let mut derived = src_st.clone();
            derived.locked = dst_locked;
            derived.hidden = dst_hidden;
            styles.intern_derived(imported_source, derived)
        })
}

/// Plan `(cc, seg_lo, seg_hi, final_sid)` style runs for applying `imported_source` over
/// `(r_lo..=r_hi, cc)` on a protected sheet while preserving every destination cell's
/// original `(locked, hidden)` flags from `before_sheet`. Runs in O(1) when the column
/// span has no row/explicit overrides.
#[allow(clippy::too_many_arguments)]
fn plan_protected_paste_format_runs(
    styles: &mut crate::style::StyleTable,
    before_sheet: &Sheet,
    r_lo: u32,
    r_hi: u32,
    cc: u32,
    imported_source: u16,
    cache: &mut std::collections::HashMap<(bool, bool, u16), u16>,
    out: &mut Vec<(u32, u32, u32, u16)>,
) {
    if r_lo > r_hi {
        return;
    }
    let col_sid = before_sheet.col_styles.get(&cc).copied().unwrap_or(0);
    let mut overrides: Vec<(u32, u32)> = Vec::new();
    before_sheet
        .styles
        .visit_rect_style_runs((r_lo, cc, r_hi, cc), |_, a, b, _| {
            overrides.push((a, b));
            std::ops::ControlFlow::Continue(())
        });
    let row_spans: Vec<_> = before_sheet
        .row_styles
        .spans_in_range(r_lo, r_hi)
        .collect();
    if overrides.is_empty() && row_spans.is_empty() {
        let (locked, hidden) = {
            let st = styles.get(col_sid);
            (st.locked, st.hidden)
        };
        let sid = intern_protected_format_id(styles, locked, hidden, imported_source, cache);
        out.push((cc, r_lo, r_hi, sid));
        return;
    }
    let mut pts: Vec<u32> = Vec::with_capacity(2 + (overrides.len() + row_spans.len()) * 2);
    pts.push(r_lo);
    for &(a, b) in &overrides {
        pts.push(a);
        if b < r_hi {
            pts.push(b + 1);
        }
    }
    for sp in &row_spans {
        let a = sp.start.max(r_lo);
        let b = sp.end.min(r_hi);
        pts.push(a);
        if b < r_hi {
            pts.push(b + 1);
        }
    }
    pts.sort_unstable();
    pts.dedup();
    for idx in 0..pts.len() {
        let seg_lo = pts[idx];
        let seg_hi = if idx + 1 < pts.len() {
            pts[idx + 1] - 1
        } else {
            r_hi
        };
        if seg_lo > seg_hi {
            continue;
        }
        let old_sid = before_sheet.style_of(seg_lo, cc);
        let (locked, hidden) = {
            let old_st = styles.get(old_sid);
            (old_st.locked, old_st.hidden)
        };
        let final_sid = intern_protected_format_id(styles, locked, hidden, imported_source, cache);
        out.push((cc, seg_lo, seg_hi, final_sid));
    }
}

impl crate::style::StyleTable {
    /// Intern `imported_source` while preserving `(old_locked, old_hidden)` from `old_sid`.
    pub fn protected_format_id(
        &mut self,
        old_sid: u16,
        imported_source: u16,
        cache: &mut std::collections::HashMap<(bool, bool, u16), u16>,
    ) -> u16 {
        let (locked, hidden) = {
            let old_st = self.get(old_sid);
            (old_st.locked, old_st.hidden)
        };
        intern_protected_format_id(self, locked, hidden, imported_source, cache)
    }
}

impl crate::Workbook {
    /// Intern `imported_source` while preserving `(old_locked, old_hidden)` from `old_sid`.
    pub fn protected_format_id(
        &mut self,
        old_sid: u16,
        imported_source: u16,
        cache: &mut std::collections::HashMap<(bool, bool, u16), u16>,
    ) -> u16 {
        self.styles
            .protected_format_id(old_sid, imported_source, cache)
    }

    /// Apply a streaming deferred `PasteFormats` transfer onto a protected sheet while
    /// preserving every destination cell's original `(locked, hidden)` flags from `before_sheet`.
    #[allow(clippy::too_many_arguments)]
    pub fn paste_protected_deferred_format_runs<F>(
        &mut self,
        dst_si: usize,
        before_sheet: &Sheet,
        src_sh: &Sheet,
        src_styles: &crate::style::StyleTable,
        src_rect: Rect,
        dst_r: u32,
        dst_c: u32,
        dst_rows: &MappedRows,
        unfiltered_contiguous: bool,
        vis_rows: Option<&[u32]>,
        mut map_rel_row: F,
    ) where
        F: FnMut(u32) -> Option<u32>,
    {
        if dst_si >= self.sheets.len() {
            return;
        }
        let (sr1, sc1, _, sc2) = src_rect;
        let w = sc2.saturating_sub(sc1).saturating_add(1);
        let mut style_map: Vec<u16> = vec![u16::MAX; src_styles.len()];
        let mut map_sid = |wb_styles: &mut crate::style::StyleTable, src_sid: u16| -> u16 {
            let idx = src_sid as usize;
            if idx < style_map.len() {
                let cached = style_map[idx];
                if cached != u16::MAX {
                    return cached;
                }
                let mapped = wb_styles.import_sparse_style(src_styles, src_sid);
                style_map[idx] = mapped;
                mapped
            } else {
                wb_styles.import_sparse_style(src_styles, src_sid)
            }
        };
        let mut prot_cache: std::collections::HashMap<(bool, bool, u16), u16> =
            std::collections::HashMap::new();
        let mut planned: Vec<(u32, u32, u32, u16)> = Vec::new();
        // Precedence order: col_styles (including default 0) -> row_styles -> explicit runs.
        for src_c in sc1..=sc2 {
            let csid = src_sh.col_styles.get(&src_c).copied().unwrap_or(0);
            let imported = map_sid(&mut self.styles, csid);
            let cc = dst_c + (src_c - sc1);
            for run in dst_rows.runs() {
                plan_protected_paste_format_runs(
                    &mut self.styles,
                    before_sheet,
                    run.phys_start,
                    run.phys_end,
                    cc,
                    imported,
                    &mut prot_cache,
                    &mut planned,
                );
            }
        }
        for (&src_r, &rsid) in &src_sh.row_styles {
            if rsid == 0 {
                continue;
            }
            let Some(rel_r) = map_rel_row(src_r) else {
                continue;
            };
            let imported = map_sid(&mut self.styles, rsid);
            let rr = dst_rows.at(rel_r);
            for rel_c in 0..w {
                plan_protected_paste_format_runs(
                    &mut self.styles,
                    before_sheet,
                    rr,
                    rr,
                    dst_c + rel_c,
                    imported,
                    &mut prot_cache,
                    &mut planned,
                );
            }
        }
        let mut explicit_src: Vec<(u32, u32, u32, u16)> = Vec::new();
        src_sh
            .styles
            .visit_rect_style_runs(src_rect, |src_c, sr_lo, sr_hi, src_sid| {
                explicit_src.push((src_c, sr_lo, sr_hi, src_sid));
                std::ops::ControlFlow::Continue(())
            });
        for (src_c, sr_lo, sr_hi, src_sid) in explicit_src {
            let imported = map_sid(&mut self.styles, src_sid);
            let cc = dst_c + (src_c - sc1);
            if unfiltered_contiguous {
                plan_protected_paste_format_runs(
                    &mut self.styles,
                    before_sheet,
                    dst_r + (sr_lo - sr1),
                    dst_r + (sr_hi - sr1),
                    cc,
                    imported,
                    &mut prot_cache,
                    &mut planned,
                );
            } else if let Some(vis) = vis_rows {
                let start = vis.partition_point(|&vr| vr < sr_lo);
                let end = vis.partition_point(|&vr| vr <= sr_hi);
                for rel_idx in start..end {
                    let rr = dst_rows.at(rel_idx as u32);
                    plan_protected_paste_format_runs(
                        &mut self.styles,
                        before_sheet,
                        rr,
                        rr,
                        cc,
                        imported,
                        &mut prot_cache,
                        &mut planned,
                    );
                }
            } else {
                for src_r in sr_lo..=sr_hi {
                    if let Some(rel_r) = map_rel_row(src_r) {
                        let rr = dst_rows.at(rel_r);
                        plan_protected_paste_format_runs(
                            &mut self.styles,
                            before_sheet,
                            rr,
                            rr,
                            cc,
                            imported,
                            &mut prot_cache,
                            &mut planned,
                        );
                    }
                }
            }
        }
        let dst_sh = &mut self.sheets[dst_si];
        for (cc, seg_lo, seg_hi, final_sid) in planned {
            dst_sh.set_style_rect(seg_lo, cc, seg_hi, cc, final_sid);
        }
    }

    /// Reset `(dst_rows, c1..=c2)` to source default style `0` on a protected sheet while
    /// preserving every destination cell's original `(locked, hidden)` flags from `before_sheet`.
    pub fn apply_protected_format_reset_rows(
        &mut self,
        dst_si: usize,
        before_sheet: &Sheet,
        c1: u32,
        c2: u32,
        dst_rows: &MappedRows,
    ) {
        if dst_si >= self.sheets.len() || c1 > c2 {
            return;
        }
        let mut prot_cache: std::collections::HashMap<(bool, bool, u16), u16> =
            std::collections::HashMap::new();
        let mut reset_runs: Vec<(u32, u32, u32, u16)> = Vec::new();
        for cc in c1..=c2 {
            for run in dst_rows.runs() {
                plan_protected_paste_format_runs(
                    &mut self.styles,
                    before_sheet,
                    run.phys_start,
                    run.phys_end,
                    cc,
                    0,
                    &mut prot_cache,
                    &mut reset_runs,
                );
            }
        }
        let dst_sh = &mut self.sheets[dst_si];
        for (cc, seg_lo, seg_hi, final_sid) in reset_runs {
            dst_sh.set_style_rect(seg_lo, cc, seg_hi, cc, final_sid);
        }
    }

    /// Reset explicit sparse target coordinates to source default style `0` on a protected
    /// sheet while preserving each cell's original `(locked, hidden)` flags from `old_styles`.
    pub fn apply_protected_format_reset_cells(
        &mut self,
        dst_si: usize,
        old_styles: &std::collections::HashMap<(u32, u32), u16>,
    ) {
        if dst_si >= self.sheets.len() || old_styles.is_empty() {
            return;
        }
        let mut prot_cache: std::collections::HashMap<(bool, bool, u16), u16> =
            std::collections::HashMap::new();
        let mut updates: Vec<(u32, u32, u16)> = Vec::with_capacity(old_styles.len());
        for (&(rr, cc), &old_sid) in old_styles {
            let (locked, hidden) = {
                let st = self.styles.get(old_sid);
                (st.locked, st.hidden)
            };
            // The sparse reset has already removed explicit formatting. Only overlay
            // protection when the destination's inherited style differs in those bits.
            let inherited = self.sheets[dst_si].style_of(rr, cc);
            let final_sid = intern_protected_format_id(
                &mut self.styles,
                locked,
                hidden,
                inherited,
                &mut prot_cache,
            );
            if inherited != final_sid {
                updates.push((rr, cc, final_sid));
            }
        }
        let dst_sh = &mut self.sheets[dst_si];
        for (rr, cc, final_sid) in updates {
            dst_sh.set_style(rr, cc, final_sid);
        }
    }
}

// ============================================================================
// Unit Tests: Matrix Completeness, Invariants, Plan & Interval Geometry
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    use super::coverage::COVERAGE_UPDATES;

    fn array_coverage(target: Rect, points: &[(u32, u32)], rects: &[Rect]) -> RegionCoverage {
        region_coverage(&[target], points, rects)[0]
    }

    #[test]
    fn legacy_array_coverage_matches_point_and_rectangle_unions_even_with_holes() {
        use RegionCoverage::{Disjoint, Full, Partial};
        // A small independent oracle. Include touching edges, reverse gestures, repeated
        // ranges, and cells outside the array in the same source.
        let mut random = 9_u32;
        let mut next = || {
            random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (random >> 16) % 9
        };
        for round in 0..4096_u32 {
            let (r, c, b, d) = (next(), next(), next(), next());
            let mut points = Vec::new();
            let mut rects = Vec::new();
            let mut oracle = [[false; 9]; 9];
            for _ in 0..((round / 3) % 13) {
                let (y, x) = (next(), next());
                points.extend([(y, x); 2]);
                oracle[y as usize][x as usize] = true;
            }
            points.sort_unstable();
            points.dedup();
            for _ in 0..(round % 7) {
                let (a, l, z, t) = (next(), next(), next(), next());
                rects.extend([(a, l, z, t); 2]);
                for i in a.min(z)..=a.max(z) {
                    for j in l.min(t)..=l.max(t) {
                        oracle[i as usize][j as usize] = true;
                    }
                }
            }
            let mut present = false;
            let mut missing = false;
            for y in r.min(b)..=r.max(b) {
                for x in c.min(d)..=c.max(d) {
                    let hit = oracle[y as usize][x as usize];
                    present |= hit;
                    missing |= !hit;
                }
            }
            let expect = if !present {
                Disjoint
            } else if missing {
                Partial
            } else {
                Full
            };
            let found = array_coverage((r, c, b, d), &points, &rects);
            assert_eq!(found, expect, "{round} {points:?} {rects:?}");
        }
    }

    #[test]
    fn array_coverage_tracks_bands_and_points_without_expanding_whole_axes() {
        use RegionCoverage::{Disjoint, Full, Partial};
        const LAST: u32 = 1_048_575;
        let full = (0, 0, LAST, 16_383);
        let left = (0, 0, LAST, 16_380);
        let right = (0, 16_380, LAST - 1, 16_383);
        let tail = [(LAST, 16_381), (LAST, 16_382), (LAST, 16_383)];
        let overlap = [left, right, left, right];
        assert_eq!(array_coverage(full, &tail, &overlap), Full);
        assert_eq!(array_coverage(full, &tail[1..], &overlap), Partial);
        assert_eq!(array_coverage((0, 2, LAST, 2), &tail, &[right]), Disjoint);
        assert_eq!(array_coverage((LAST, 2, 0, 2), &[], &[left]), Full);
        for height in [16_384_u32, 16_385, LAST + 1] {
            let target = (0, 5, height - 1, 5);
            let last_row = (height - 1, 5);
            let top = (0, 5, height - 2, 5);
            let end = (height - 1, 5, height - 1, 5);
            assert_eq!(array_coverage(target, &[], &[end, top]), Full);
            assert_eq!(array_coverage(target, &[], &[top, top]), Partial);
            assert_eq!(array_coverage(target, &[last_row], &[top]), Full);
            assert_eq!(array_coverage(target, &[(0, 5)], &[top]), Partial);
        }
        let bands = (0..16_385_u32).map(|r| (r, 1, r, 20)).collect::<Vec<_>>();
        COVERAGE_UPDATES.set(0);
        assert_eq!(array_coverage((0, 1, 16_384, 20), &[], &bands), Full);
        assert!((bands.len()..=bands.len() * 2).contains(&COVERAGE_UPDATES.get()));
        assert_eq!(
            array_coverage((0, 1, 16_384, 20), &[], &bands[1..]),
            Partial
        );
    }

    #[test]
    fn intersecting_whole_columns_and_reordered_bands_never_hide_a_missing_corner() {
        use RegionCoverage::{Full, Partial};
        let n = 8192u32;
        let array = (0, 0, n - 1, n - 1);
        let stripes = (0..n).step_by(2).map(|col| (0, col, n - 1, col));
        let rows = (0..n - 1).step_by(2).chain((1..n - 1).step_by(2));
        let mut rects = stripes
            .chain(rows.map(|r| (r, 0, r, n - 1)))
            .collect::<Vec<_>>();
        rects.extend([(n - 1, 0, n - 1, n - 2); 3]);
        // 67,108,863 out of 67,108,864. Duplicate rectangles and points fill no holes.
        let repeated = [(n - 1, n - 2), (n - 1, n - 2)];
        assert_eq!(array_coverage(array, &repeated, &rects), Partial);
        COVERAGE_UPDATES.set(0);
        assert_eq!(array_coverage(array, &[(n - 1, n - 1)], &rects), Full);
        assert!(COVERAGE_UPDATES.get() > 0);
        assert!(COVERAGE_UPDATES.get() <= rects.len() * 2 * 60);
        rects.push((n - 1, n - 1, n - 1, n - 1));
        assert_eq!(array_coverage(array, &[], &rects), Full);
    }

    #[test]
    fn partial_and_full_coverage_follow_overlapping_targets_at_both_sweep_edges() {
        use RegionCoverage::{Disjoint, Full, Partial};
        // Independent cell-by-cell reference covering both array and pivot observations.
        let mut seed = 17u32;
        let mut random = |n: u32| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 16) % n
        };
        let mut checked = 0;
        for _ in 0..4096 {
            let width = 1 + random(15);
            let targets: Vec<_> = (0..1 + random(23))
                .map(|_| (random(width), random(width), random(width), random(width)))
                .collect();
            let rects: Vec<_> = (0..random(18))
                .map(|_| (random(width), random(width), random(width), random(width)))
                .collect();
            let points: Vec<_> = (0..random(35))
                .map(|_| (random(width), random(width)))
                .collect();
            let mut ref_grid = [[false; 15]; 15];
            for &(a, b, y, x) in &rects {
                for r in a.min(y)..=a.max(y) {
                    for c in b.min(x)..=b.max(x) {
                        ref_grid[r as usize][c as usize] = true;
                    }
                }
            }
            for &(r, c) in &points {
                ref_grid[r as usize][c as usize] = true;
            }
            let observed = region_coverage(&targets, &points, &rects);
            assert_eq!(observed.len(), targets.len());
            for (&rect, &found) in targets.iter().zip(&observed) {
                let (a, b, y, x) = rect;
                let (mut seen, mut missed) = (false, false);
                for r in a.min(y)..=a.max(y) {
                    for c in b.min(x)..=b.max(x) {
                        let occupied = ref_grid[r as usize][c as usize];
                        seen |= occupied;
                        missed |= !occupied;
                    }
                }
                let expected = if !seen {
                    Disjoint
                } else if missed {
                    Partial
                } else {
                    Full
                };
                assert_eq!(
                    found, expected,
                    "{rect:?}, targets {targets:?}, points {points:?}, ranges {rects:?}"
                );
                checked += 1;
            }
        }
        assert_eq!(checked, 49_181);
        // End + 1 is outside u32. A point covered by both stripes must not hide a hole.
        let m = u32::MAX;
        let whole = (0, 0, m, m);
        let corner = (m, m, m, m);
        let targets = [whole, (m, m - 1, m, m - 1), corner];
        let rects = [(0, 0, m, m - 1), (0, 0, m - 1, m)];
        assert_eq!(
            region_coverage(&targets, &[(m - 1, m - 1)], &rects),
            [Partial, Full, Disjoint]
        );
        assert_eq!(region_coverage(&targets, &[(m, m); 2], &rects), [Full; 3]);
    }

    #[test]
    fn coverage_of_many_disjoint_array_strips_is_not_a_cartesian_product() {
        use RegionCoverage::{Disjoint, Full, Partial};
        // Force the index to distinguish arrays that all occupy the same rows.
        let n = 16_384;
        let last = 1_048_575;
        let targets = (0..n).map(|c| (0, c, last, c)).collect::<Vec<_>>();
        let rects = (0..n)
            .rev()
            .filter(|c| c % 3 != 0)
            .map(|c| (last - 1, c, 0, c))
            .collect::<Vec<_>>();
        let points = (0..n)
            .filter(|c| c % 3 == 2)
            .map(|c| (last, c))
            .collect::<Vec<_>>();
        COVERAGE_UPDATES.set(0);
        let observed = region_coverage(&targets, &points, &rects);
        assert_eq!(observed.len(), targets.len());
        for (i, x) in observed.iter().enumerate() {
            assert_eq!(*x, [Disjoint, Partial, Full][i % 3]);
        }
        let work = COVERAGE_UPDATES.get();
        assert!(
            work >= rects.len() && work <= 2 * rects.len() * 60,
            "{work} rectangle nodes"
        );
    }

    #[test]
    fn nested_writes_keep_child_intervals_that_exceed_parents_and_do_not_double_count_points() {
        use RegionCoverage::{Disjoint, Full, Partial};
        let targets = [
            (0, 0, 8, 3),
            (0, 1, 8, 1),
            (1, 0, 5, 3),
            (6, 1, 7, 2),
            (8, 2, 8, 2),
        ];
        let points = [
            (0, 0),
            (0, 0),
            (1, 1),
            (5, 2),
            (6, 1),
            (6, 0),
            (7, 3),
            (8, 1),
        ];
        let writes = [(1, 0, 4, 3), (2, 0, 5, 3), (3, 1, 7, 2), (2, 2, 3, 2)];
        assert_eq!(
            region_coverage(&targets, &points, &writes),
            [Partial, Partial, Full, Full, Disjoint]
        );
        // Ordered by row, but not ordered within that row.
        let duplicates = [(0, 1), (0, 0), (0, 1)];
        assert_eq!(array_coverage((0, 0, 0, 2), &duplicates, &[]), Partial);
        assert_eq!(
            array_coverage((0, 0, 0, 2), &duplicates, &[(0, 2, 0, 2)]),
            Full
        );
        // Complete the one missing top cell on column 1 over the same active edges.
        assert_eq!(
            region_coverage(
                &targets,
                &points,
                &[writes[0], writes[1], writes[2], writes[3], (0, 1, 0, 1)]
            )[1],
            Full
        );
    }

    use crate::dv::{DataValidation, DvKind};
    use crate::model::Value;

    #[test]
    fn policy_matrix_is_complete_consistent_and_exhaustive() {
        // Verify CellAttribute::ALL is a strict bijection with CellAttribute::index().
        assert_eq!(CellAttribute::ALL.len(), 10);
        for (expected_idx, &attr) in CellAttribute::ALL.iter().enumerate() {
            assert_eq!(attr.index(), expected_idx);
            assert!(!attr.label().is_empty());
        }

        // Verify TransferOpKind::ALL has unique variants and matches policy.mode_for().
        let mut seen_labels = std::collections::HashSet::new();
        for &op in &TransferOpKind::ALL {
            assert!(
                seen_labels.insert(op.label()),
                "duplicate TransferOpKind label: {}",
                op.label()
            );
            let policy = CellTransferPolicy::for_op(op);
            assert_eq!(policy.op, op);
            for &attr in &CellAttribute::ALL {
                assert_eq!(
                    policy.mode_for(attr),
                    transfer_mode(op, attr),
                    "policy.mode_for diverged from transfer_mode for ({op:?}, {attr:?})"
                );
            }
        }
    }

    #[test]
    fn policy_invariants_hold_for_core_excel_wps_semantics() {
        // 1) TableAutoExpand MUST fill missing DataValidation/Style/Formula only, never overwrite.
        let expand = CellTransferPolicy::for_op(TransferOpKind::TableAutoExpand);
        assert_eq!(
            expand.mode_for(CellAttribute::DataValidation),
            AttributeTransferMode::FillMissingOnly
        );
        assert_eq!(
            expand.mode_for(CellAttribute::Style),
            AttributeTransferMode::FillMissingOnly
        );
        assert_eq!(
            expand.mode_for(CellAttribute::Formula),
            AttributeTransferMode::FillMissingOnly
        );
        assert_eq!(
            expand.mode_for(CellAttribute::Value),
            AttributeTransferMode::Preserve
        );
        assert!(expand.fills_missing_dv_only());
        assert!(expand.fills_missing_style_only());
        assert!(expand.fills_missing_formula_only());

        // 2) PasteValues MUST preserve Style, DV, CF, Comment, Hyperlink, Merge and flatten Value/Formula.
        let pv = CellTransferPolicy::for_op(TransferOpKind::PasteValues);
        assert_eq!(
            pv.mode_for(CellAttribute::Value),
            AttributeTransferMode::EvaluateToValue
        );
        assert_eq!(
            pv.mode_for(CellAttribute::Formula),
            AttributeTransferMode::EvaluateToValue
        );
        for preserved in [
            CellAttribute::Style,
            CellAttribute::DataValidation,
            CellAttribute::ConditionalFormat,
            CellAttribute::Comment,
            CellAttribute::Hyperlink,
            CellAttribute::Merge,
        ] {
            assert_eq!(
                pv.mode_for(preserved),
                AttributeTransferMode::Preserve,
                "PasteValues must preserve {preserved:?}"
            );
        }
        assert_eq!(
            pv.mode_for(CellAttribute::RichText),
            AttributeTransferMode::Clear
        );
        assert_eq!(
            pv.mode_for(CellAttribute::DynamicArray),
            AttributeTransferMode::Clear
        );

        // 3) PasteFormats copies only Style + ConditionalFormat and preserves all cell contents & DV/Comment.
        let pf = CellTransferPolicy::for_op(TransferOpKind::PasteFormats);
        assert_eq!(pf.mode_for(CellAttribute::Style), AttributeTransferMode::Copy);
        assert_eq!(
            pf.mode_for(CellAttribute::ConditionalFormat),
            AttributeTransferMode::Copy
        );
        for preserved in [
            CellAttribute::Value,
            CellAttribute::Formula,
            CellAttribute::DataValidation,
            CellAttribute::RichText,
            CellAttribute::Comment,
            CellAttribute::Hyperlink,
            CellAttribute::Merge,
            CellAttribute::DynamicArray,
        ] {
            assert_eq!(
                pf.mode_for(preserved),
                AttributeTransferMode::Preserve,
                "PasteFormats must preserve {preserved:?}"
            );
        }

        // 4) PasteFormulas remaps Formula, preserves Style/DV/CF/Comment, carries DynamicArray.
        let pform = CellTransferPolicy::for_op(TransferOpKind::PasteFormulas);
        assert_eq!(
            pform.mode_for(CellAttribute::Formula),
            AttributeTransferMode::Remap
        );
        assert_eq!(
            pform.mode_for(CellAttribute::DynamicArray),
            AttributeTransferMode::Copy
        );
        assert_eq!(
            pform.mode_for(CellAttribute::Style),
            AttributeTransferMode::Preserve
        );
        assert_eq!(
            pform.mode_for(CellAttribute::DataValidation),
            AttributeTransferMode::Preserve
        );
        assert_eq!(
            pform.mode_for(CellAttribute::ConditionalFormat),
            AttributeTransferMode::Preserve
        );
        assert_eq!(
            pform.mode_for(CellAttribute::Comment),
            AttributeTransferMode::Preserve
        );

        // 5) CutMove moves all 10 attributes cleanly.
        let cut = CellTransferPolicy::for_op(TransferOpKind::CutMove);
        for &attr in &CellAttribute::ALL {
            assert_eq!(
                cut.mode_for(attr),
                AttributeTransferMode::Move,
                "CutMove must Move {attr:?}"
            );
        }
        assert!(cut.clears_source());

        // 6) Metadata-only ops write ONLY their single attribute.
        let pval = CellTransferPolicy::for_op(TransferOpKind::PasteValidation);
        assert!(pval.is_metadata_only());
        for &attr in &CellAttribute::ALL {
            let expected = if attr == CellAttribute::DataValidation {
                AttributeTransferMode::Copy
            } else {
                AttributeTransferMode::Preserve
            };
            assert_eq!(pval.mode_for(attr), expected);
        }
        let pcom = CellTransferPolicy::for_op(TransferOpKind::PasteComments);
        assert!(pcom.is_metadata_only());
        for &attr in &CellAttribute::ALL {
            let expected = if attr == CellAttribute::Comment {
                AttributeTransferMode::Copy
            } else {
                AttributeTransferMode::Preserve
            };
            assert_eq!(pcom.mode_for(attr), expected);
        }

        // 7) PasteSpecial code mapping.
        assert_eq!(
            TransferOpKind::from_paste_special_kind(0),
            Some(TransferOpKind::PasteAll)
        );
        assert_eq!(
            TransferOpKind::from_paste_special_kind(1),
            Some(TransferOpKind::PasteValues)
        );
        assert_eq!(
            TransferOpKind::from_paste_special_kind(2),
            Some(TransferOpKind::PasteFormulas)
        );
        assert_eq!(
            TransferOpKind::from_paste_special_kind(3),
            Some(TransferOpKind::PasteFormats)
        );
        assert_eq!(
            TransferOpKind::from_paste_special_kind(4),
            Some(TransferOpKind::PasteAllExceptBorders)
        );
        assert_eq!(TransferOpKind::from_paste_special_kind(5), None);
        assert_eq!(
            TransferOpKind::from_paste_special_kind(6),
            Some(TransferOpKind::PasteValuesAndNumberFormats)
        );
        assert_eq!(
            TransferOpKind::from_paste_special_kind(7),
            Some(TransferOpKind::PasteFormulasAndNumberFormats)
        );
        assert_eq!(
            TransferOpKind::from_paste_special_kind(8),
            Some(TransferOpKind::PasteComments)
        );
        assert_eq!(
            TransferOpKind::from_paste_special_kind(9),
            Some(TransferOpKind::PasteValidation)
        );
    }

    #[test]
    fn mapped_rows_handles_full_million_row_columns_and_hidden_intervals_in_o_runs() {
        let mut sh = Sheet::new("Big");
        sh.hidden_rows.insert_range(2, MAX_ROWS - 3);
        sh.hidden_rows_user.insert(1);

        let vis = MappedRows::visible_in_range(
            &sh,
            0,
            MAX_ROWS - 1,
            RowFilterMode::FilterAndUserWhenFiltered,
        );
        assert!(vis.is_filtered());
        assert_eq!(vis.runs().len(), 2);
        assert_eq!(vis.len(), 3); // row 0, MAX_ROWS-2, MAX_ROWS-1
        assert_eq!(vis.at(0), 0);
        assert_eq!(vis.at(1), MAX_ROWS - 2);
        assert_eq!(vis.at(2), MAX_ROWS - 1);
        assert_eq!(vis.logical_of(0), Some(0));
        assert_eq!(vis.logical_of(1), None);
        assert_eq!(vis.logical_of(MAX_ROWS - 2), Some(1));
        assert!(vis.contains(MAX_ROWS - 1));
        assert!(!vis.contains(500_000));
        assert_eq!(vis.physical_runs(0, 2), vec![(0, 0), (MAX_ROWS - 2, MAX_ROWS - 1)]);

        // Unfiltered full column takes exactly 1 run and refuses oversized dense materialization.
        let full = MappedRows::contiguous(0, MAX_ROWS).unwrap();
        assert_eq!(full.runs().len(), 1);
        assert_eq!(full.len(), MAX_ROWS);
        assert_eq!(full.at(900_000), 900_000);
        assert!(full.to_dense_rows(500_000).is_none());
    }

    #[test]
    fn resolve_tiling_and_plan_unify_transpose_filter_and_strategy() {
        let mut sh = Sheet::new("Data");
        sh.hidden_rows.insert(2);
        sh.hidden_rows.insert(4);
        // Visible rows in 1..=6 are [1, 3, 5, 6] => 4 rows.
        // Tile 2x2 source into 4x4 visible selection => repeat_rows=2, repeat_cols=2.
        let outcome = resolve_tiling(&sh, 2, 2, (1, 1, 6, 4), (1, 1), true, 500_000);
        let TilingOutcome::Tiled {
            dst_rows,
            dst_col,
            dst_width,
            repeat_rows,
            repeat_cols,
        } = outcome
        else {
            panic!("expected Tiled, got {outcome:?}");
        };
        assert_eq!(dst_col, 1);
        assert_eq!(dst_width, 4);
        assert_eq!((repeat_rows, repeat_cols), (2, 2));
        assert_eq!(dst_rows.to_dense_rows(16).unwrap(), vec![1, 3, 5, 6]);

        let plan = CellTransferPlan::new(
            CellTransferPolicy::for_op(TransferOpKind::PasteAll),
            Some(0),
            0,
            SourceAxis::Contiguous { start: 10, len: 2 },
            SourceAxis::Contiguous { start: 20, len: 2 },
            2,
            2,
            repeat_rows,
            repeat_cols,
            dst_rows,
            dst_col,
            true, // transposed!
            false,
            None,
        );
        // Transposed: dest offset (0, 1) reads source (col_off=1 -> row 11, row_off=0 -> col 20).
        assert_eq!(plan.source_coord_for_dest(0, 1), (11, 20));
        // Dest offset (2, 3) wraps tile to (0, 1) -> source (11, 20); dest phys is (5, 4).
        assert_eq!(plan.source_coord_for_dest(2, 3), (11, 20));
        assert_eq!(plan.formula_shift_for_dest(2, 3), (5 - 11, 4 - 20));
        assert_eq!(plan.dest_bounding_rect(), Some((1, 1, 6, 4)));

        // Strategy guard: 1M-cell paste chooses CowBatch (non-collab) or MetadataIntervalOnly (DV-only).
        let huge_all = CellTransferPlan::for_whole_columns(false, Some(0), 1, 0, 0, 2).unwrap();
        assert_eq!(
            huge_all.select_strategy(false, 500_000, 16_384, false),
            TransferExecutionStrategy::CowBatch
        );
        assert_eq!(
            huge_all.select_strategy(true, 500_000, 16_384, true),
            TransferExecutionStrategy::SparseDelta
        );
        let huge_dv = CellTransferPlan::new(
            CellTransferPolicy::for_op(TransferOpKind::PasteValidation),
            Some(0),
            0,
            SourceAxis::Contiguous { start: 0, len: 1 },
            SourceAxis::Contiguous { start: 0, len: 1 },
            1,
            1,
            MAX_ROWS,
            1,
            MappedRows::contiguous(0, MAX_ROWS).unwrap(),
            14,
            false,
            false,
            None,
        );
        assert_eq!(
            huge_dv.select_strategy(false, 500_000, 16_384, false),
            TransferExecutionStrategy::MetadataIntervalOnly
        );
    }

    #[test]
    fn table_auto_expand_plan_preserves_independent_destination_validations() {
        let mut sh = Sheet::new("Orders");
        sh.dv.push(DataValidation {
            ranges: vec![(3, 2, 5, 3)], // C4:D6 already independently validated
            kind: DvKind::Whole,
            f1: "0".into(),
            f2: "999".into(),
            ..Default::default()
        });
        let plan = CellTransferPlan::for_table_auto_expand(&sh, 0, 2, 3, 0, 4).unwrap();
        assert_eq!(
            plan.policy.mode_for(CellAttribute::DataValidation),
            AttributeTransferMode::FillMissingOnly
        );
        // Only columns 0..=1 and 4 are missing DV on row 3; columns 2..=3 are preserved!
        assert_eq!(
            plan.write_mask.as_deref(),
            Some([(3, 0, 3, 1), (3, 4, 3, 4)].as_slice())
        );
        // Mapping a source DV covering columns 1..=3 (compact 1..=3) hits ONLY col 1 (col 2..=3 masked out).
        let mapped = plan.map_source_rects(&[(0, 1, 0, 3)]);
        assert_eq!(mapped, vec![(3, 1, 3, 1)]);
    }

    #[test]
    fn fill_missing_dv_mask_handles_unsorted_and_overlapping_multi_row_rules() {
        // Scenario A: unsorted sh.dv (row 5 before row 1) must still protect (1,0,1,0).
        let mut sh_unsorted = Sheet::new("Unsorted");
        sh_unsorted.dv.push(DataValidation {
            ranges: vec![(5, 0, 5, 1)],
            kind: DvKind::Whole,
            f1: "1".into(),
            f2: "9".into(),
            ..Default::default()
        });
        sh_unsorted.dv.push(DataValidation {
            ranges: vec![(1, 0, 1, 0)],
            kind: DvKind::List,
            f1: r#""Keep""#.into(),
            ..Default::default()
        });
        assert_eq!(
            fill_missing_dv_mask(&sh_unsorted, &[(1, 0, 1, 1)]),
            vec![(1, 1, 1, 1)]
        );

        // Scenario B: multi-row (0,0,5,0) overlapping single-row (1,2,1,2) on row 1.
        let mut sh_overlap = Sheet::new("Overlap");
        sh_overlap.dv.push(DataValidation {
            ranges: vec![(0, 0, 5, 0)],
            kind: DvKind::Whole,
            f1: "1".into(),
            f2: "9".into(),
            ..Default::default()
        });
        sh_overlap.dv.push(DataValidation {
            ranges: vec![(1, 2, 1, 2)],
            kind: DvKind::List,
            f1: r#""Keep2""#.into(),
            ..Default::default()
        });
        assert_eq!(
            fill_missing_dv_mask(&sh_overlap, &[(1, 0, 1, 3)]),
            vec![(1, 1, 1, 1), (1, 3, 1, 3)]
        );

        // Scenario C: multi-row target with unsorted, overlapping & adjacent cuts produces
        // strictly ordered disjoint row bands compatible with `remaining_ranges`.
        let mut sh_multi = Sheet::new("Multi");
        sh_multi.dv.push(DataValidation {
            ranges: vec![(2, 1, 5, 2), (0, 0, 2, 0), (1, 3, 1, 3)],
            kind: DvKind::Whole,
            f1: "0".into(),
            f2: "10".into(),
            ..Default::default()
        });
        let mask = fill_missing_dv_mask(&sh_multi, &[(0, 0, 3, 3)]);
        assert_eq!(
            mask,
            vec![
                (0, 1, 0, 3),
                (1, 1, 1, 2),
                (2, 3, 2, 3),
                (3, 0, 3, 0),
                (3, 3, 3, 3),
            ]
        );
        // Verify row-band invariant: bands have non-overlapping strictly increasing row spans.
        let bands: Vec<&[Rect]> = mask.chunk_by(|a, b| a.0 == b.0 && a.2 == b.2).collect();
        for pair in bands.windows(2) {
            assert!(pair[0][0].2 < pair[1][0].0);
        }
        // Existing rules must remain untouched when `remaining_ranges` cuts by `mask`.
        assert_eq!(remaining_ranges(&[(0, 0, 2, 0)], &mask), vec![(0, 0, 2, 0)]);
        assert_eq!(remaining_ranges(&[(1, 3, 1, 3)], &mask), vec![(1, 3, 1, 3)]);
        assert_eq!(remaining_ranges(&[(2, 1, 5, 2)], &mask), vec![(2, 1, 5, 2)]);
    }

    #[test]
    fn transform_cell_matches_policy_across_operations() {
        let src = Cell {
            value: Value::Number(42.0),
            formula: Some("=A1+1".into()),
        };
        let pv = CellTransferPolicy::for_op(TransferOpKind::PasteValues);
        let c_val = pv.transform_cell(&src, |_| unreachable!()).unwrap();
        assert_eq!(c_val.value, Value::Number(42.0));
        assert!(c_val.formula.is_none());

        let pa = CellTransferPolicy::for_op(TransferOpKind::PasteAll);
        let c_all = pa.transform_cell(&src, |f| format!("{f}_shifted")).unwrap();
        assert_eq!(c_all.formula.as_deref(), Some("=A1+1_shifted"));

        let pf = CellTransferPolicy::for_op(TransferOpKind::PasteFormats);
        assert!(pf.transform_cell(&src, |_| unreachable!()).is_none());

        let clear = CellTransferPolicy::for_op(TransferOpKind::ClearContents);
        let c_clr = clear.transform_cell(&src, |_| unreachable!()).unwrap();
        assert!(c_clr.is_blank());
    }

    #[test]
    fn visible_paste_checks_fragmented_axes_before_expanding_their_product() {
        let mut sh = Sheet::new("Fragmented");
        sh.hidden_rows.extend((1..2000).step_by(4));
        sh.hidden_rows_user.extend((3..2000).step_by(4));
        sh.hidden_cols.extend((1..2000).step_by(2));
        for side in [710, 1000] {
            let end = side * 2 - 1;
            let expected = u64::from(side) * u64::from(side);
            for extra in [(0, 0, 0, 0), (1, 1, 1, 1), (end, end, 0, 0)] {
                assert_eq!(
                    resolve_visible_paste_target(&sh, 1, 1, &[(0, 0, end, end), extra], 500_000),
                    VisiblePasteOutcome::Oversized { cell_count: expected },
                );
            }
        }
        // Both areas fit separately. Their visible union has 1000 rows
        // and 500 columns. The split at row 1000 lies on a visible row.
        let spans = [(0, 0, 1000, 999), (1000, 0, 1999, 999)];
        assert_eq!(
            resolve_visible_paste_target(&sh, 1, 1, &spans, 499_999),
            VisiblePasteOutcome::Oversized { cell_count: 500_000 },
        );
        let VisiblePasteOutcome::Target(VisiblePasteTarget::Grid { rows, cols, .. }) =
            resolve_visible_paste_target(&sh, 1, 1, &spans, 500_000)
        else {
            panic!("the same visible row in both selections must count only once");
        };
        assert_eq!((rows.len(), cols.len()), (1000, 500));
        assert_eq!((rows.runs().len(), cols.runs().len()), (1000, 500));
    }

    #[test]
    fn visible_paste_sweeps_duplicate_projections_once_and_keeps_multi_area_shape() {
        let mut sh = Sheet::new("Hidden borders");
        let n = 512u32;
        let next = 2 * n + 3;
        sh.hidden_rows.extend(0..n);
        sh.hidden_rows_user.insert(n + 1);
        sh.hidden_rows_user.extend(n + 3..next);
        sh.hidden_cols.extend(0..n);
        sh.hidden_cols.insert(n + 1);
        sh.hidden_cols.extend(n + 3..next);
        // All four physical edges differ. Only two rows and two columns
        // survive, each separated by a hidden line. Sweeping the original
        // edges would examine 1 + ... + n + ... + 1 = n² active spans.
        let mut spans: Vec<_> = (0..n)
            .map(|i| (i, n - 1 - i, n + 3 + i, n + 3 + i))
            .collect();
        UNION_SPANS_VISITED.set(0);
        assert_eq!(
            resolve_visible_paste_target(&sh, 1, 1, &spans, 3),
            VisiblePasteOutcome::Oversized { cell_count: 4 },
        );
        assert_eq!(UNION_SPANS_VISITED.get(), 0, "one area already exceeds the budget");
        let VisiblePasteOutcome::Target(VisiblePasteTarget::Grid { rows, cols, tiled, .. }) =
            resolve_visible_paste_target(&sh, 2, 2, &spans, 4)
        else {
            panic!("exact fit");
        };
        assert_eq!(UNION_SPANS_VISITED.get(), 1);
        assert!(!tiled);
        assert_eq!(rows.to_dense_rows(2).unwrap(), [n, n + 2]);
        assert_eq!(cols.to_dense_cols(2).unwrap(), [n, n + 2]);

        // Equal projections do not turn a multi-selection into a single anchor.
        assert_eq!(
            resolve_visible_paste_target(&sh, 3, 2, &spans, 6),
            VisiblePasteOutcome::IncompatibleMultiSelection,
        );
        let VisiblePasteOutcome::Target(VisiblePasteTarget::Grid { rows, .. }) =
            resolve_visible_paste_target(&sh, 3, 2, &spans[..1], 6)
        else {
            panic!("a single area may extend below its last visible row");
        };
        assert_eq!(rows.to_dense_rows(3).unwrap(), [n, n + 2, next]);

        // A second projection interleaves the first one's events before trimming.
        spans.push((n / 2, next, n + 3, next));
        UNION_SPANS_VISITED.set(0);
        assert_eq!(
            resolve_visible_paste_target(&sh, 1, 1, &spans, 5),
            VisiblePasteOutcome::Oversized { cell_count: 6 },
        );
        assert_eq!(UNION_SPANS_VISITED.get(), 2);
    }

    #[test]
    fn union_sweep_stops_at_the_budget_and_handles_last_index() {
        let spans = [(0, 1, 2, 3), (1, 2, 4, 5), (5, 9, u32::MAX, u32::MAX)];
        let mut calls = 0;
        let result = visit_union_bands(&spans, |top, bottom, cols| {
            calls += 1;
            match calls {
                1 => {
                    assert_eq!((top, bottom, cols), (0, 0, &[(1, 3)][..]));
                    Ok(())
                }
                2 => {
                    assert_eq!((top, bottom, cols), (1, 2, &[(1, 5)][..]));
                    Err("full")
                }
                _ => panic!("must stop at the first refused strip"),
            }
        });
        assert_eq!(result, Err("full"));
        assert_eq!(calls, 2);
        assert_eq!(
            disjoint_union_rects(&spans),
            [(0, 1, 0, 3), (1, 1, 2, 5), (3, 2, 4, 5), spans[2]],
        );
    }

    #[test]
    fn visible_paste_intersecting_strips_match_a_small_cell_oracle() {
        use std::collections::BTreeSet;
        let mut sh = Sheet::new("Visible union");
        sh.hidden_rows.extend([1, 5]);
        sh.hidden_rows_user.extend([5, 7]);
        sh.hidden_cols.extend([0, 3, 6]);
        let mut seed = 1907_u32;
        let mut next = || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (seed >> 16) % 10
        };
        for count in 2..=22 {
            for _ in 0..12 {
                let mut regions = Vec::new();
                let mut expected = BTreeSet::new();
                for _ in 0..count {
                    let (a, b, c, d) = (next(), next(), next(), next());
                    regions.push((a, b, c, d));
                    for row in a.min(c)..=a.max(c) {
                        for col in b.min(d)..=b.max(d) {
                            if ![1, 5, 7].contains(&row) && ![0, 3, 6].contains(&col) {
                                expected.insert((row, col));
                            }
                        }
                    }
                }
                regions.push(regions[0]);
                let accepted = resolve_visible_paste_target(&sh, 1, 1, &regions, expected.len());
                if expected.is_empty() {
                    assert_eq!(accepted, VisiblePasteOutcome::NoVisibleCells);
                    continue;
                }
                let VisiblePasteOutcome::Target(target) = accepted else {
                    panic!("union within budget with {regions:?}");
                };
                assert_eq!(target.cell_count(), expected.len() as u64);
                let mut actual = BTreeSet::new();
                for (top, left, bottom, right) in target.physical_rects() {
                    for row in top..=bottom {
                        for col in left..=right {
                            assert!(actual.insert((row, col)), "duplicate target");
                        }
                    }
                }
                assert_eq!(actual, expected);
                assert!(matches!(
                    resolve_visible_paste_target(&sh, 1, 1, &regions, expected.len() - 1),
                    VisiblePasteOutcome::Oversized { cell_count } if cell_count == expected.len() as u64
                ));
            }
        }
    }

    #[test]
    fn resolve_visible_paste_target_skips_filter_user_rows_and_hidden_cols() {
        let mut sh = Sheet::new("VisPaste");
        // Filter-hidden row 1, manually hidden row 3 (no filter needed), hidden col 2.
        sh.hidden_rows.insert(1);
        sh.hidden_rows_user.insert(3);
        sh.hidden_cols.insert(2);

        // 1) Exact match on single rect with both hidden rows and hidden cols:
        // Rows 0..=4 -> visible [0, 2, 4] (3 rows); Cols 1..=3 -> visible [1, 3] (2 cols).
        let exact = resolve_visible_paste_target(&sh, 3, 2, &[(0, 1, 4, 3)], 1000);
        let VisiblePasteOutcome::Target(VisiblePasteTarget::Grid {
            rows,
            cols,
            repeat_rows,
            repeat_cols,
            tiled,
        }) = exact
        else {
            panic!("expected exact grid, got {exact:?}");
        };
        assert_eq!((repeat_rows, repeat_cols, tiled), (1, 1, false));
        assert_eq!(rows.to_dense_rows(16).unwrap(), vec![0, 2, 4]);
        assert_eq!(cols.to_dense_cols(16).unwrap(), vec![1, 3]);

        // 2) Tiled 1x1 into 3x2 visible range (even when ONLY manual hidden rows/cols exist):
        let mut manual = Sheet::new("ManualOnly");
        manual.hidden_rows_user.insert(1);
        manual.hidden_cols.insert(2);
        let tiled_out = resolve_visible_paste_target(&manual, 1, 1, &[(0, 1, 3, 3)], 1000);
        let VisiblePasteOutcome::Target(VisiblePasteTarget::Grid {
            rows: m_rows,
            cols: m_cols,
            repeat_rows: mr,
            repeat_cols: mc,
            tiled: mt,
        }) = tiled_out
        else {
            panic!("expected tiled grid, got {tiled_out:?}");
        };
        assert_eq!((mr, mc, mt), (3, 2, true));
        assert_eq!(m_rows.to_dense_rows(16).unwrap(), vec![0, 2, 3]);
        assert_eq!(m_cols.to_dense_cols(16).unwrap(), vec![1, 3]);

        // 3) Anchor-only expansion from single visible cell skips manual hidden rows & hidden cols:
        let anchor = resolve_visible_paste_target(&manual, 3, 2, &[(0, 1, 0, 1)], 1000);
        let VisiblePasteOutcome::Target(VisiblePasteTarget::Grid { rows: a_rows, cols: a_cols, .. }) = anchor else {
            panic!("expected anchor grid, got {anchor:?}");
        };
        assert_eq!(a_rows.to_dense_rows(16).unwrap(), vec![0, 2, 3]);
        assert_eq!(a_cols.to_dense_cols(16).unwrap(), vec![1, 3]);

        // 4) Cartesian multi-selection (as produced by Alt+; Select Visible Cells):
        let alt_semi = resolve_visible_paste_target(
            &sh,
            3,
            2,
            &[(0, 1, 0, 1), (0, 3, 0, 3), (2, 1, 2, 1), (2, 3, 2, 3), (4, 1, 4, 1), (4, 3, 4, 3)],
            1000,
        );
        let VisiblePasteOutcome::Target(VisiblePasteTarget::Grid { rows: c_rows, cols: c_cols, .. }) = alt_semi else {
            panic!("expected cartesian grid, got {alt_semi:?}");
        };
        assert_eq!(c_rows.to_dense_rows(16).unwrap(), vec![0, 2, 4]);
        assert_eq!(c_cols.to_dense_cols(16).unwrap(), vec![1, 3]);

        // 5) Arbitrary non-Cartesian multi-selection: 1x1 succeeds (clipping hidden cells), 2x1 rejects.
        let scattered = resolve_visible_paste_target(
            &sh,
            1,
            1,
            &[(0, 0, 2, 0), (4, 2, 4, 3)],
            1000,
        );
        let VisiblePasteOutcome::Target(VisiblePasteTarget::ScatteredScalar { rects, cell_count }) = scattered else {
            panic!("expected scattered scalar, got {scattered:?}");
        };
        assert_eq!(rects, vec![(0, 0, 0, 0), (2, 0, 2, 0), (4, 3, 4, 3)]);
        assert_eq!(cell_count, 3);
        assert_eq!(
            resolve_visible_paste_target(&sh, 2, 1, &[(0, 0, 2, 0), (4, 2, 4, 3)], 1000),
            VisiblePasteOutcome::IncompatibleMultiSelection
        );

        // 6) Completely hidden selection -> NoVisibleCells; oversized -> Oversized; OOB -> OutOfBounds.
        assert_eq!(
            resolve_visible_paste_target(&sh, 1, 1, &[(1, 1, 1, 3)], 1000),
            VisiblePasteOutcome::NoVisibleCells
        );
        assert_eq!(
            resolve_visible_paste_target(&sh, 1, 1, &[(0, 2, 4, 2)], 1000),
            VisiblePasteOutcome::NoVisibleCells
        );
        assert_eq!(
            resolve_visible_paste_target(&sh, 1, 1, &[(0, 0, MAX_ROWS - 1, 0)], 500_000),
            VisiblePasteOutcome::Oversized {
                cell_count: (MAX_ROWS - 2) as u64,
            }
        );
        assert_eq!(
            resolve_visible_paste_target(&sh, 3, 1, &[(MAX_ROWS - 2, 0, MAX_ROWS - 2, 0)], 1000),
            VisiblePasteOutcome::OutOfBounds
        );
    }

    #[test]
    fn resolve_multi_selection_paste_covers_ctrl_select_visible_cells_blocks_and_limits() {
        let mut sh = Sheet::new("Multi");
        sh.hidden_rows.insert(1);
        sh.hidden_rows_user.insert(3);

        // 1) Ctrl+Click scattered 1x1 cells (non-Cartesian, with overlap deduplication):
        let scattered = resolve_multi_selection_paste(
            &sh,
            1,
            1,
            &[(0, 0, 0, 0), (2, 3, 4, 4), (4, 4, 5, 5)],
            RowFilterMode::FilterAndUserWhenFiltered,
            1000,
        );
        let MultiPasteOutcome::Target(ref target) = scattered else {
            panic!("expected ScatteredScalar, got {scattered:?}");
        };
        assert_eq!(target.cell_count(), 1 + 6 + 4 - 1); // (4,4) deduplicated!
        let mut visited = Vec::new();
        target.for_each_cell(1, 1, |r, c, si, sj| visited.push((r, c, si, sj)));
        assert_eq!(visited.len(), 10);
        assert_eq!(visited.iter().filter(|&&(r, c, _, _)| (r, c) == (4, 4)).count(), 1);

        // 2) Ctrl+G Visible Cells produces Cartesian extra_sel (with hidden row & hidden col):
        //    Rows {0, 2, 4} × Cols {1, 3} -> exact 3×2 match, skipping hidden rows 1,3 and col 2!
        let goto_vis = resolve_multi_selection_paste(
            &sh,
            3,
            2,
            &[(0, 1, 0, 1), (0, 3, 0, 3), (2, 1, 2, 1), (2, 3, 2, 3), (4, 1, 4, 1), (4, 3, 4, 3)],
            RowFilterMode::FilterAndUserWhenFiltered,
            1000,
        );
        let MultiPasteOutcome::Target(MultiPasteTarget::Grid {
            rows,
            cols,
            repeat_rows,
            repeat_cols,
        }) = goto_vis
        else {
            panic!("expected Grid, got {goto_vis:?}");
        };
        assert_eq!((repeat_rows, repeat_cols), (1, 1));
        assert_eq!(rows.to_dense_rows(16).unwrap(), vec![0, 2, 4]);
        assert_eq!(cols.to_dense_cols(16).unwrap(), vec![1, 3]);

        // 3) Non-Cartesian matching blocks (2×2 pasted into D1:E2 and G5:H8 tiled):
        let mut plain = Sheet::new("Plain");
        plain.hidden_rows_user.insert(10); // manual hide without filter: ignored by FilterAndUserWhenFiltered
        let blocks_out = resolve_multi_selection_paste(
            &plain,
            2,
            2,
            &[(0, 3, 1, 4), (4, 6, 7, 7)],
            RowFilterMode::FilterAndUserWhenFiltered,
            1000,
        );
        let MultiPasteOutcome::Target(MultiPasteTarget::Blocks { blocks, cell_count }) = blocks_out else {
            panic!("expected Blocks, got {blocks_out:?}");
        };
        assert_eq!(blocks.len(), 2);
        assert_eq!(cell_count, 4 + 8);
        assert_eq!((blocks[0].repeat_rows, blocks[0].repeat_cols), (1, 1));
        assert_eq!((blocks[1].repeat_rows, blocks[1].repeat_cols), (2, 1));

        // 4) Overlapping multi-cell blocks reject cleanly to prevent ambiguous offsets:
        assert_eq!(
            resolve_multi_selection_paste(
                &plain,
                2,
                2,
                &[(0, 0, 1, 1), (1, 1, 2, 2)],
                RowFilterMode::FilterAndUserWhenFiltered,
                1000,
            ),
            MultiPasteOutcome::IncompatibleMultiSelection
        );

        // 5) Mismatched multi-cell source on Cartesian 3×1 visible cells rejects (never overwrites hidden rows!):
        assert_eq!(
            resolve_multi_selection_paste(
                &sh,
                2,
                1,
                &[(0, 0, 0, 0), (2, 0, 2, 0), (4, 0, 4, 0)],
                RowFilterMode::FilterAndUserWhenFiltered,
                1000,
            ),
            MultiPasteOutcome::IncompatibleMultiSelection
        );

        // 6) Large 65,538-row fragmented visible selection resolves in O(N log N) without OOM:
        let mut big = Sheet::new("Big");
        let last = 131_074u32;
        big.hidden_rows = HiddenIndices::from_intervals((1..last).step_by(2).map(|r| (r, r)));
        let rects: Vec<Rect> = (0..=last).step_by(2).map(|r| (r, 0, r, 0)).collect();
        let big_out = resolve_multi_selection_paste(
            &big,
            1,
            1,
            &rects,
            RowFilterMode::FilterAndUserWhenFiltered,
            500_000,
        );
        let MultiPasteOutcome::Target(MultiPasteTarget::Grid { rows, cols, repeat_rows, .. }) = big_out else {
            panic!("expected large Grid, got {big_out:?}");
        };
        assert_eq!(rows.len(), 65_538);
        assert_eq!(cols.len(), 1);
        assert_eq!(repeat_rows, 65_538);

        // 7) Oversized multi-selection rejects immediately without allocating cells:
        assert!(matches!(
            resolve_multi_selection_paste(
                &plain,
                1,
                1,
                &[(0, 0, MAX_ROWS - 1, 0), (0, 2, MAX_ROWS - 1, 2)],
                RowFilterMode::FilterAndUserWhenFiltered,
                500_000,
            ),
            MultiPasteOutcome::Oversized { .. }
        ));
    }

    #[test]
    fn h1_touches_cuts_and_remaining_ranges_handle_non_monotonic_non_band_rects() {
        use std::collections::BTreeSet;

        // 1) Non-monotonic r2: tall rect first, short rect second (valid disjoint_physical_rects output).
        let non_mono = vec![(0, 0, 10, 0), (1, 5, 2, 5)];
        assert!(
            touches_cuts((5, 0, 5, 0), &non_mono),
            "touches_cuts must detect overlap with tall earlier rect when later rect has smaller r2"
        );
        assert!(touches_cuts((2, 5, 2, 5), &non_mono));
        assert!(!touches_cuts((5, 2, 5, 4), &non_mono));

        // 2) Exact 2D subtraction for non-band disjoint_physical_rects (MultiPasteTarget::Blocks).
        let plain = Sheet::new("Plain");
        let MultiPasteOutcome::Target(target) = resolve_multi_selection_paste(
            &plain,
            2,
            2,
            &[(0, 0, 5, 1), (2, 3, 3, 4)],
            RowFilterMode::FilterAndUserWhenFiltered,
            1_000,
        ) else {
            panic!("expected multi-paste target");
        };
        let cuts = target.disjoint_physical_rects();
        assert_eq!(cuts, vec![(0, 0, 5, 1), (2, 3, 3, 4)]);
        let base = (0, 0, 5, 5);
        assert!(touches_cuts((4, 1, 4, 1), &cuts));
        let rem = remaining_ranges(&[base], &cuts);
        assert!(
            rects_are_pairwise_disjoint(&rem),
            "remaining_ranges must return pairwise-disjoint rects: {rem:?}"
        );
        let mut actual_cells: BTreeSet<(u32, u32)> = BTreeSet::new();
        for &(r1, c1, r2, c2) in &rem {
            for r in r1..=r2 {
                for c in c1..=c2 {
                    assert!(
                        actual_cells.insert((r, c)),
                        "duplicate cell ({r},{c}) in {rem:?}"
                    );
                }
            }
        }
        let mut expected_cells: BTreeSet<(u32, u32)> = BTreeSet::new();
        for r in 0..=5 {
            for c in 0..=5 {
                let in_cut = (c <= 1) || ((2..=3).contains(&r) && (3..=4).contains(&c));
                if !in_cut {
                    expected_cells.insert((r, c));
                }
            }
        }
        assert_eq!(actual_cells, expected_cells);

        // 3) mapped_ranges_with_rows handles non-monotonic masks without dropping overlaps.
        let rows = MappedRows::contiguous(0, 11).unwrap();
        let mapped = mapped_ranges_with_rows(
            &[(5, 0, 5, 0)],
            0,
            (11, 1),
            (11, 1),
            &rows,
            false,
            Some(&non_mono),
        );
        assert_eq!(mapped, vec![(5, 0, 5, 0)]);
    }
}
