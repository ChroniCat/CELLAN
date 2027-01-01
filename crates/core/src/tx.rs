//! Unified workbook transaction layer (`WorkbookTx`), reversible delta payloads
//! (`TxDelta`, `TxCommit`), post-commit side-effect descriptors (`TxEffects`),
//! and wire-compatible collaborative transaction patches (`TxPatch`, `TxOverlay`).
//!
//! All structural, partial-band cell shift, axis permutation, multi-insert, and
//! sheet-tab operations execute through a single atomic preflight -> snapshot ->
//! mutate -> effects pipeline, converging undo storage into `UndoStack`'s single
//! `Entry::Tx` variant.

use std::fmt;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::cell_shift_patch::CellShiftPatch;
use crate::model::{Cell, CellJournal, CellRef, Sheet, Workbook};
use crate::refs::{Axis, AxisMove};
use crate::sheet_ops::{DeletedSheetPivots, RenameReferences};
use crate::structural::{CellShift, CellShiftConflict, Structural};
use crate::transform::CoordTransform;
use crate::undo::{
    CanvasUndoEdit, CellDelta, ChartUndoEdit, MetaEdit, PictureEdit, PivotUndoEdit, ShapeEdit,
    StructureSnapshot,
};

pub use crate::canvas_sync::CanvasObjectsPatch;
pub use crate::cell_shift_patch::{CURRENT_OVERLAY_FORMAT_VERSION, CellShiftOverlay as TxOverlay};
pub use crate::room_tx::{
    AxisPermutePatch, AxisStructuralPatch, DefinedNamesPatch, DeleteBandRowsPatch,
    DeleteRowIntervalsPatch, FormulaGuard, PortableAxisCell, PortableNewSheet, PortableSheetCell,
    PortableStructuralUndoDelta, RoomTxPatch, SheetTabOp, SheetTabPatch, SubtotalIntent,
    SubtotalPatch, TableIntent, TablePatch, TablePatchError, TablePatchOp, TableRichDelta,
    TableSheetState, validate_delete_row_intervals_on_workbook,
};

/// Sheet-tab structural mutation intent.
#[derive(Clone, Debug)]
pub enum SheetTabIntent {
    Append { sheet: Box<Sheet> },
    /// Append prepared worksheets after the last tab as one atomic, single-undo change.
    AppendMany { sheets: Vec<Sheet> },
    Insert { index: usize, sheet: Box<Sheet> },
    /// Replace an existing worksheet in place at `index` as one reversible step (e.g. Directory refresh).
    Replace { index: usize, sheet: Box<Sheet> },
    Delete { index: usize },
    /// Delete multiple worksheets atomically as one single-undo change (must leave >= 1 visible sheet).
    DeleteMany { indices: Vec<usize> },
    Move { from: usize, to: usize },
    Rename { index: usize, name: String },
    Duplicate { from: usize, to: usize, name: String },
    /// Duplicate multiple worksheets (appending at the end) as one single-undo change.
    DuplicateMany { items: Vec<(usize, String)> },
    Visibility {
        index: usize,
        visibility: crate::model::SheetVisibility,
    },
    /// Apply a host-committed collaborative [`SheetTabPatch`] atomically inside `WorkbookTx`.
    ApplyRoomPatch {
        patch: Arc<SheetTabPatch>,
        forward: bool,
        /// Source versions at the room's ordering point, before later optimistic writes.
        copy_sources: Vec<Sheet>,
    },
}

/// Workbook defined-name mutation intent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DefinedNameIntent {
    Define {
        name: String,
        scope: Option<usize>,
        formula: String,
    },
    Update {
        index: usize,
        name: String,
        scope: Option<usize>,
        formula: String,
    },
    Remove {
        index: usize,
    },
    ReplaceAll {
        names: Vec<(String, Option<usize>, String)>,
    },
}

/// Single cell value/formula and/or style write inside [`CellBatchIntent`].
#[derive(Clone, Debug, PartialEq)]
pub struct CellWrite {
    pub row: u32,
    pub col: u32,
    pub cell: Option<Cell>,
    pub style: Option<u16>,
}

impl CellWrite {
    pub fn cell(row: u32, col: u32, cell: Cell) -> Self {
        Self {
            row,
            col,
            cell: Some(cell),
            style: None,
        }
    }

    pub fn style(row: u32, col: u32, style: u16) -> Self {
        Self {
            row,
            col,
            cell: None,
            style: Some(style),
        }
    }

    pub fn cell_and_style(row: u32, col: u32, cell: Cell, style: u16) -> Self {
        Self {
            row,
            col,
            cell: Some(cell),
            style: Some(style),
        }
    }
}

/// Atomic batch of cell value/formula/style writes on a single sheet.
#[derive(Clone, Debug, PartialEq)]
pub struct CellBatchIntent {
    pub sheet: usize,
    pub writes: Vec<CellWrite>,
}

impl CellBatchIntent {
    pub fn new(sheet: usize, writes: Vec<CellWrite>) -> Self {
        Self { sheet, writes }
    }

    pub fn is_empty(&self) -> bool {
        self.writes.is_empty()
    }

    /// Build a sparse batch by transforming authored cell inputs inside an inclusive
    /// rectangle `(r1, c1, r2, c2)`.
    ///
    /// Always reads cells via [`Sheet::authored_input`] so derived dynamic-array spill
    /// tail outputs are skipped rather than mistakenly converted into blocking literals.
    /// Only cells whose transformed input actually differs from their current authored
    /// input are emitted into `writes`.
    pub fn transform_authored_in_rect<F>(
        wb: &Workbook,
        sheet: usize,
        rect: (u32, u32, u32, u32),
        mut transform: F,
    ) -> Result<Self, TxError>
    where
        F: FnMut(u32, u32, &Cell) -> Option<Cell>,
    {
        let Some(sh) = wb.sheets.get(sheet) else {
            return Err(TxError::InvalidSheet);
        };
        let norm = (
            rect.0.min(rect.2),
            rect.1.min(rect.3),
            rect.0.max(rect.2),
            rect.1.max(rect.3),
        );
        if norm.2 >= crate::sync::MAX_ROWS || norm.3 >= crate::sync::MAX_COLS {
            return Err(TxError::InvalidCellCoord);
        }
        let mut writes = Vec::new();
        for (pos, _) in sh.iter_rect(norm) {
            let Some(authored) = sh.authored_input(pos.row, pos.col) else {
                continue;
            };
            if let Some(next) = transform(pos.row, pos.col, authored.as_ref())
                && cell_input_changed(authored.as_ref(), &next)
            {
                writes.push(CellWrite::cell(pos.row, pos.col, next));
            }
        }
        Ok(Self { sheet, writes })
    }

    /// Build a sparse batch by transforming authored plain-text cells inside an inclusive
    /// rectangle `(r1, c1, r2, c2)`.
    ///
    /// Formulas, numbers, booleans, errors, blanks, and derived dynamic-array spill tail
    /// cells are never modified.
    pub fn transform_text_in_rect<F>(
        wb: &Workbook,
        sheet: usize,
        rect: (u32, u32, u32, u32),
        mut transform: F,
    ) -> Result<Self, TxError>
    where
        F: FnMut(&str) -> Option<String>,
    {
        Self::transform_authored_in_rect(wb, sheet, rect, |_, _, cell| {
            if cell.formula.is_some() {
                return None;
            }
            let crate::model::Value::Text(text) = &cell.value else {
                return None;
            };
            let next = transform(text.as_ref())?;
            if next == text.as_ref() {
                return None;
            }
            Some(Cell {
                value: crate::model::Value::Text(next.into()),
                formula: None,
            })
        })
    }
}

/// Single styled cell payload used by atomic offline structural+cell transactions
/// (`TxIntent::StructuralWithCells` and `TxIntent::InsertCopiedAxis`).
///
/// Storing [`crate::style::CellStyle`] directly ensures style interning only runs inside
/// `WorkbookTx::execute` after preflight passes, preserving strict zero-mutation rejection.
#[derive(Clone, Debug)]
pub struct StyledCellWrite {
    pub row: u32,
    pub col: u32,
    pub cell: Option<Cell>,
    pub style: Option<crate::style::CellStyle>,
}

/// Atomic offline payload for inserting copied or cross-sheet-cut whole rows/columns,
/// including cell values/formulas, styles, merges, row heights / col widths, axis default
/// styles, and optional cross-sheet source clearing.
#[derive(Clone, Debug)]
pub struct InsertCopiedAxisIntent {
    pub sheet: usize,
    pub is_col: bool,
    pub target: u32,
    pub count: u32,
    pub cells: Vec<StyledCellWrite>,
    pub inputs: crate::transfer::AxisInputs,
    /// Style IDs are relative to this immutable source table. Missing runs are
    /// inherited; a present run with ID 0 is an explicit General exception.
    pub source_styles: crate::style::StyleTable,
    pub style_runs: Vec<(u32, u32, u32, u32, u16)>,
    pub merges: Vec<(u32, u32, u32, u32)>,
    pub axis_sizes: Vec<(u32, f32)>,
    pub axis_styles: Vec<(u32, u16)>,
    pub clear_source: Option<(usize, Vec<u32>)>,
}

impl InsertCopiedAxisIntent {
    /// The source and destination have separate full-axis preflights. Other sheets
    /// retain their coordinates after insertion. Check those owners before any edit.
    pub fn observer_cells(&self, wb: &Workbook) -> Vec<(usize, u32, u32)> {
        let Some((src, indices)) = self.clear_source.as_ref() else {
            return Vec::new();
        };
        if *src == self.sheet || indices.is_empty() || indices.windows(2).any(|w| w[0] >= w[1]) {
            return Vec::new();
        }
        let (Some(source), Some(destination)) = (wb.sheets.get(*src), wb.sheets.get(self.sheet)) else {
            return Vec::new();
        };
        if indices.last().copied().unwrap_or_default()
            >= if self.is_col { crate::sync::MAX_COLS } else { crate::sync::MAX_ROWS }
        {
            return Vec::new();
        }
        Workbook::moved_observers(&wb.sheets, *src, |i, _, text, name| {
            (i != self.sheet && i != *src).then(|| {
                crate::refs::relocate_inserted_axis(
                    text,
                    name,
                    &source.name,
                    &destination.name,
                    indices,
                    self.target,
                    self.is_col,
                    false,
                )
            })
        })
        .into_iter()
        .map(|(si, r, c, _)| (si, r, c))
        .collect()
    }
}

/// How a single pasted cell specifies its destination style without mutating
/// the live `Workbook::styles` table during preflight.
#[derive(Clone, Debug, PartialEq)]
pub enum PasteStyleWrite {
    /// Existing style ID already interned in the target workbook.
    Id(u16),
    /// Style value to intern into `Workbook::styles` only after preflight succeeds.
    Style {
        style: crate::style::CellStyle,
        quote_prefix: bool,
    },
}

/// How a single pasted cell updates character-level rich text runs (`Sheet::rich`).
#[derive(Clone, Debug, PartialEq)]
pub enum PasteRichWrite {
    /// Preserve existing target rich text runs untouched (e.g. Paste Formats / Comments).
    Preserve,
    /// Clear any existing target rich text runs (e.g. Paste Values / Plain Text / plain source).
    Clear,
    /// Install copied character-level rich text runs (only if literal cell text matches).
    Set(Vec<crate::richtext::RichRun>),
}

/// Single destination cell write inside [`SheetPasteIntent`].
#[derive(Clone, Debug, PartialEq)]
pub struct PasteCellWrite {
    pub row: u32,
    pub col: u32,
    pub cell: Option<Cell>,
    /// `Some(true)` marks a declared dynamic array formula; `Some(false)` clears it;
    /// `None` leaves the existing declaration flag unchanged (except normal `Sheet::set` clearing).
    pub dynamic: Option<bool>,
    pub style: Option<PasteStyleWrite>,
    pub rich: PasteRichWrite,
}

#[derive(Clone, Debug)]
struct MultiCopyOwners {
    spills: crate::transfer::PasteSpills,
    arrays: Option<crate::undo::ArrayEdit>,
    native: crate::transfer::NativePlacement,
    // Only populated in precision-as-displayed mode, where derived results
    // must not be settled as if they were user-authored numbers.
    tails: crate::model::CellJournal,
}

/// Unified declarative single-sheet compound paste intent executed atomically through
/// [`WorkbookTx`] (supporting cells, formulas, dynamic declarations, deferred style interning,
/// character-level rich runs, merges, conditional formatting, data validations, notes,
/// threaded comments, and column widths in one reversible step).
#[derive(Clone, Debug)]
pub struct SheetPasteIntent {
    pub(crate) split_right: Option<Box<crate::data_tools::SplitRight>>,
    owners: Option<Box<MultiCopyOwners>>,
    pub sheet: usize,
    pub writes: Vec<PasteCellWrite>,
    /// Optional merge changes `(removed, added)` applied atomically before cell writes.
    pub merges: Option<(Vec<(u32, u32, u32, u32)>, Vec<(u32, u32, u32, u32)>)>,
    /// When true, clears non-anchor cells covered by newly added merges.
    pub clear_added_merge_interiors: bool,
    /// Optional replacement conditional formatting sheet.
    pub cf: Option<crate::cf::CfSheet>,
    /// Optional replacement data validations.
    pub dv: Option<Vec<crate::dv::DataValidation>>,
    /// Per-cell legacy note updates `(coord, after_note)`.
    pub notes: Vec<((u32, u32), Option<crate::notes::Note>)>,
    /// Per-cell threaded comment updates `(coord, after_thread)`.
    pub threads: Vec<((u32, u32), Option<crate::notes::ThreadedComment>)>,
    /// Per-cell hyperlink updates `(coord, after_link)`.
    pub hyperlinks: Vec<((u32, u32), Option<crate::hyperlinks::Hyperlink>)>,
    /// Target column width updates `(col, new_width)`.
    pub col_widths: Vec<(u32, f32)>,
}

impl SheetPasteIntent {
    pub fn new(sheet: usize) -> Self {
        Self {
            split_right: None,
            owners: None,
            sheet,
            writes: Vec::new(),
            merges: None,
            clear_added_merge_interiors: false,
            cf: None,
            dv: None,
            notes: Vec::new(),
            threads: Vec::new(),
            hyperlinks: Vec::new(),
            col_widths: Vec::new(),
        }
    }

    /// Ownership is frozen before the same access/preflight and CoW path as
    /// other compound pastes. In particular, no metadata is applied after
    /// the history snapshot or after submitting the room draft.
    pub fn bind_multi_owners(
        &mut self,
        wb: &Workbook,
        spills: crate::transfer::PasteSpills,
        native: crate::transfer::NativePlacement,
        shared: bool,
    ) -> Result<(), &'static str> {
        if spills.is_empty() && native.is_empty() {
            return Ok(());
        }
        let sh = wb.sheet(self.sheet);
        let mut tails = crate::model::CellJournal::default();
        if !spills.is_empty() {
            let mut writes: Vec<_> = self.writes.iter().filter_map(|w| {
                Some((w.row, w.col, w.cell.as_ref()?.formula.is_some()))
            }).collect();
            writes.sort_unstable();
            for &group in &spills.0 {
                let (r, c, b, d) = group.rect;
                for row in r..=b {
                    for col in c..=d {
                        let anchor = (row, col) == (r, c);
                        if writes.binary_search(&(row, col, anchor)).is_err() {
                            return Err("必须完整粘贴数组区域，请取消跳过空单元格或只粘贴数值");
                        }
                        if wb.precision_as_displayed && group.cached && !anchor {
                            tails.insert(CellRef::new(row, col));
                        }
                    }
                }
            }
        }
        let mut arrays = if sh.arrays.is_empty() {
            None
        } else {
            let points: Vec<_> = self.writes.iter()
                .filter(|w| w.cell.is_some())
                .map(|w| (w.row, w.col))
                .collect();
            crate::undo::ArrayEdit::plan_overwrite(self.sheet, sh, &points, &[])?
        };
        spills.add_copied_arrays(self.sheet, sh, &mut arrays, shared)?;
        self.owners = Some(Box::new(MultiCopyOwners { spills, arrays, native, tails }));
        Ok(())
    }

    /// Returns `true` when this paste touches only plain cell contents, already-interned styles,
    /// and optionally uniform target rich-text stripping (no merges, CF, DV, notes, threads,
    /// hyperlinks, copied rich runs, dynamic declarations, deferred style values, or column widths).
    pub fn is_simple_cell_batch(&self) -> bool {
        if self.owners.is_some()
            || self.merges.is_some()
            || self.split_right.is_some()
            || self.cf.is_some()
            || self.dv.is_some()
            || !self.notes.is_empty()
            || !self.threads.is_empty()
            || !self.hyperlinks.is_empty()
            || !self.col_widths.is_empty()
        {
            return false;
        }
        let mut any_preserve = false;
        let mut any_clear = false;
        for w in &self.writes {
            if w.dynamic == Some(true) {
                return false;
            }
            if matches!(w.style, Some(PasteStyleWrite::Style { .. })) {
                return false;
            }
            match w.rich {
                PasteRichWrite::Preserve => any_preserve = true,
                PasteRichWrite::Clear => {
                    if w.cell.is_none() {
                        return false;
                    }
                    any_clear = true;
                }
                PasteRichWrite::Set(_) => return false,
            }
        }
        !(any_preserve && any_clear)
    }

    /// True if all rich instructions are `Clear` (only meaningful when `is_simple_cell_batch()`).
    pub fn strips_rich_uniformly(&self) -> bool {
        self.writes
            .iter()
            .any(|w| matches!(w.rich, PasteRichWrite::Clear))
    }

    /// Convert a simple cell paste into a [`CellBatchIntent`] (caller must check
    /// `is_simple_cell_batch()`).
    pub fn into_cell_batch(self) -> CellBatchIntent {
        let writes = self
            .writes
            .into_iter()
            .map(|w| CellWrite {
                row: w.row,
                col: w.col,
                cell: w.cell,
                style: match w.style {
                    Some(PasteStyleWrite::Id(id)) => Some(id),
                    _ => None,
                },
            })
            .collect();
        CellBatchIntent::new(self.sheet, writes)
    }
}

/// Unified high-level workbook transaction intent covering coordinate
/// transformations, sheet-tab operations, defined names, and cell batches.
#[derive(Clone, Debug)]
pub enum TxIntent {
    Transform(CoordTransform),
    InsertWithBorders(CoordTransform),
    SheetTab(SheetTabIntent),
    DefinedNames(DefinedNameIntent),
    CellBatch(CellBatchIntent),
    /// One batch per sheet, committed as a single undo step and sync receipt.
    CellBatches(Vec<CellBatchIntent>),
    /// Single-sheet value batch that explicitly strips target character-level rich text runs
    /// (`Sheet::rich`) even when plain text is unchanged (e.g. Paste Values to Visible Cells).
    CellBatchStripRich(CellBatchIntent),
    /// Single-sheet cell batch paired with explicit per-cell character-level rich text run
    /// updates (`Sheet::rich`) in one atomic transaction / undo step.
    CellBatchRich {
        batch: CellBatchIntent,
        rich: Vec<(u32, u32, Option<Vec<crate::richtext::RichRun>>)>,
    },
    /// A cell batch already carried out on a copy. The caller has made sure that the sheet
    /// and the styles are still what the copy was made from. Can be executed once.
    Prepared(std::sync::Arc<PreparedBatch>),
    /// Single-sheet compound paste (cells, formulas, dynamic declarations, deferred styles,
    /// rich runs, merges, CF, DV, notes/threads, column widths) executed in one atomic step.
    SheetPaste(Box<SheetPasteIntent>),
    /// Atomic offline structural insert paired with styled cell writes in a single
    /// `StructureHistory` step (e.g. WPS header right-click "Insert Summary Row/Col").
    StructuralWithCells {
        sheet: usize,
        op: Structural,
        writes: Vec<StyledCellWrite>,
    },
    /// Atomic offline insertion of copied or cross-sheet-cut whole rows/columns
    /// (single `StructureHistory` undo/redo step).
    InsertCopiedAxis(Box<InsertCopiedAxisIntent>),
    /// Atomic data table write: updates the `{=TABLE(...)}` output cells and registers
    /// `(CellRef::new(r1, c1), out_rect)` in `Sheet::arrays` within one single undoable transaction.
    DataTable {
        sheet: usize,
        out_rect: (u32, u32, u32, u32),
        cells: Vec<((u32, u32), Cell)>,
    },
    /// Apply a host-committed or locally prepared collaborative canvas objects patch
    /// through `WorkbookTx` (shapes/textboxes, charts, pictures, picture-to-cell embed).
    CanvasObjects {
        patch: Arc<CanvasObjectsPatch>,
        forward: bool,
    },
    /// Offline atomic deletion of a mixed set of canvas objects on one worksheet
    /// (charts, floating pictures and shapes/text boxes; 1-step undoable). Indices refer
    /// to `sheet.charts`, `sheet.pictures` and `sheet.textboxes` respectively.
    DeleteCanvasObjects {
        sheet: usize,
        charts: Vec<usize>,
        pictures: Vec<usize>,
        shapes: Vec<usize>,
    },
    /// Collaborative or offline Excel Table (`ListObject`) design/lifecycle transaction.
    Table(Box<TableIntent>),
    /// Pre-prepared offline [`TablePatch`] (avoids duplicate `TablePatch::prepare` + `Workbook::clone`).
    TablePrepared(Arc<TablePatch>),
    /// Offline batched discontiguous row deletion (closed `(lo, hi)` intervals, 1-step undoable).
    DeleteRowIntervals {
        sheet: usize,
        intervals: Vec<(u32, u32)>,
    },
    /// Offline deletion of many cell blocks with the cells below moving up, one entry per
    /// column band (1-step undoable). Used for filtered "visible cells" selections.
    DeleteBandRowIntervals {
        sheet: usize,
        bands: Vec<crate::band_delete::BandRowIntervals>,
    },
    /// Offline batched discontiguous column deletion (closed `(lo, hi)` intervals, 1-step undoable).
    DeleteColIntervals {
        sheet: usize,
        intervals: Vec<(u32, u32)>,
    },
    /// Apply a host-committed [`DeleteRowIntervalsPatch`] atomically through `WorkbookTx`.
    ApplyDeleteRowIntervalsPatch {
        patch: Arc<DeleteRowIntervalsPatch>,
    },
    /// Apply a host-committed collaborative [`AxisStructuralPatch`] atomically through `WorkbookTx`.
    AxisStructuralPatch {
        patch: Arc<AxisStructuralPatch>,
        forward: bool,
    },
    /// Apply a host-committed collaborative [`RoomTxPatch::AxisStructural`] atomically through
    /// `WorkbookTx` without cloning the underlying patch or repeating `can_install`.
    CommittedRoomAxisStructural {
        patch: Arc<RoomTxPatch>,
        forward: bool,
    },
    /// Offline Data Subtotal create / replace / nested / remove transaction (1-step undoable).
    Subtotal(SubtotalIntent),
    /// Apply a host-committed collaborative [`SubtotalPatch`] atomically through `WorkbookTx`.
    ApplySubtotalPatch {
        patch: Arc<SubtotalPatch>,
        forward: bool,
    },
    /// Apply a host-committed [`DeleteBandRowsPatch`] atomically through `WorkbookTx`.
    ApplyDeleteBandRowsPatch {
        patch: Arc<DeleteBandRowsPatch>,
        forward: bool,
    },
    /// Commit a locally prepared multi-sheet [`SheetTabPatch`] atomically in a single
    /// transaction and 1-step Undo/Redo entry (offline batch sheet insert / duplicate / rename).
    SheetTabPatchLocal(Arc<SheetTabPatch>),
    /// Atomic single-sheet batch cell/floating image insert or Floating<->Embedded conversion.
    ImageBatch(Box<crate::image_batch::ImageBatchIntent>),
    /// Atomic workbook slimming (ghost styles/rows/cols, redundant names/styles, image compression/dedup).
    WorkbookSlim(Box<crate::workbook_slim::WorkbookSlimIntent>),
    /// Atomic cascading dropdown wizard apply (helper sheet/area + defined names + data validations).
    CascadeValidation(Box<crate::cascade_dv::CascadeValidationIntent>),
    /// Atomic single/double diagonal header apply or clear (cell text + border style + optional axis resize + lines).
    DiagonalHeader {
        sheet: usize,
        plan: Box<crate::diagonal_header::DiagonalHeaderPlan>,
        /// The caller already checked that this user may edit the anchor, for example through an
        /// edit range unlocked with its password. The core cannot see those grants.
        anchor_granted: bool,
    },
    /// Atomic, fully reversible external link break (freezes referencing formulas + detaches
    /// spilled tails + shifts higher `[k]` indices + rewrites names/CF/DV + removes link entry).
    BreakLink {
        link_idx: usize,
    },
    /// Atomic, reversible workbook `<fileSharing>` (modify password / read-only recommended) edit.
    FileSharing {
        after: Option<Box<crate::file_sharing::FileSharing>>,
    },
}

impl From<SubtotalIntent> for TxIntent {
    fn from(subtotal: SubtotalIntent) -> Self {
        Self::Subtotal(subtotal)
    }
}

impl From<TableIntent> for TxIntent {
    fn from(table: TableIntent) -> Self {
        Self::Table(Box::new(table))
    }
}

impl From<CoordTransform> for TxIntent {
    fn from(tx: CoordTransform) -> Self {
        Self::Transform(tx)
    }
}

impl From<SheetTabIntent> for TxIntent {
    fn from(tab: SheetTabIntent) -> Self {
        Self::SheetTab(tab)
    }
}

impl From<DefinedNameIntent> for TxIntent {
    fn from(names: DefinedNameIntent) -> Self {
        Self::DefinedNames(names)
    }
}

impl From<CellBatchIntent> for TxIntent {
    fn from(batch: CellBatchIntent) -> Self {
        Self::CellBatch(batch)
    }
}

impl TxIntent {
    pub fn from_structural(sheet_idx: usize, op: &Structural) -> Self {
        Self::Transform(CoordTransform::from_structural(sheet_idx, op))
    }

    pub fn from_structural_with_inserted_borders(sheet_idx: usize, op: &Structural) -> Self {
        if matches!(op, Structural::InsertRows { .. } | Structural::InsertCols { .. }) {
            Self::InsertWithBorders(CoordTransform::from_structural(sheet_idx, op))
        } else { Self::from_structural(sheet_idx, op) }
    }

    pub fn from_cell_shift(sheet_idx: usize, op: &CellShift) -> Self {
        Self::Transform(CoordTransform::from_cell_shift(sheet_idx, op))
    }

    pub fn from_axis_move(
        sheet_idx: usize,
        axis: Axis,
        from: u32,
        n: u32,
        drop: u32,
    ) -> Option<Self> {
        CoordTransform::from_axis_move(sheet_idx, axis, from, n, drop).map(Self::Transform)
    }

    pub fn from_axis_permute(
        sheet_idx: usize,
        axis: Axis,
        from: u32,
        n: u32,
        at: u32,
    ) -> Option<Self> {
        CoordTransform::from_axis_permute(sheet_idx, axis, from, n, at).map(Self::Transform)
    }

    pub fn from_multi_insert(sheet_idx: usize, axis: Axis, positions: Vec<u32>) -> Self {
        Self::Transform(CoordTransform::from_multi_insert(sheet_idx, axis, positions))
    }

    pub fn from_multi_insert_with_inserted_borders(sheet_idx: usize, axis: Axis, positions: Vec<u32>) -> Self {
        Self::InsertWithBorders(CoordTransform::from_multi_insert(sheet_idx, axis, positions))
    }

    pub fn from_sheet_tab(tab: SheetTabIntent) -> Self {
        Self::SheetTab(tab)
    }

    pub fn from_defined_names(names: DefinedNameIntent) -> Self {
        Self::DefinedNames(names)
    }

    pub fn from_cell_batch(sheet: usize, writes: Vec<CellWrite>) -> Self {
        Self::CellBatch(CellBatchIntent { sheet, writes })
    }

    pub fn from_canvas_objects(patch: Arc<CanvasObjectsPatch>, forward: bool) -> Self {
        Self::CanvasObjects { patch, forward }
    }

    pub fn from_table(table: TableIntent) -> Self {
        Self::Table(Box::new(table))
    }

    pub fn from_table_patch(patch: Arc<TablePatch>, forward: bool) -> Self {
        Self::Table(Box::new(TableIntent::ApplyRoomPatch { patch, forward }))
    }

    pub fn from_prepared_table_patch(patch: TablePatch) -> Self {
        Self::TablePrepared(Arc::new(patch))
    }

    pub fn from_delete_row_intervals(sheet: usize, intervals: Vec<(u32, u32)>) -> Self {
        Self::DeleteRowIntervals { sheet, intervals }
    }

    pub fn from_delete_band_row_intervals(
        sheet: usize,
        bands: Vec<crate::band_delete::BandRowIntervals>,
    ) -> Self {
        Self::DeleteBandRowIntervals { sheet, bands }
    }

    pub fn from_delete_col_intervals(sheet: usize, intervals: Vec<(u32, u32)>) -> Self {
        Self::DeleteColIntervals { sheet, intervals }
    }

    pub fn from_delete_row_intervals_patch(patch: Arc<DeleteRowIntervalsPatch>) -> Self {
        Self::ApplyDeleteRowIntervalsPatch { patch }
    }

    pub fn from_axis_structural_patch(patch: Arc<AxisStructuralPatch>, forward: bool) -> Self {
        Self::AxisStructuralPatch { patch, forward }
    }

    pub fn from_committed_room_axis_structural(patch: Arc<RoomTxPatch>, forward: bool) -> Self {
        Self::CommittedRoomAxisStructural { patch, forward }
    }

    pub fn from_subtotal(intent: SubtotalIntent) -> Self {
        Self::Subtotal(intent)
    }

    pub fn from_subtotal_patch(patch: Arc<SubtotalPatch>, forward: bool) -> Self {
        Self::ApplySubtotalPatch { patch, forward }
    }

    pub fn from_delete_band_rows_patch(patch: Arc<DeleteBandRowsPatch>, forward: bool) -> Self {
        Self::ApplyDeleteBandRowsPatch { patch, forward }
    }

    pub fn from_local_sheet_tab_patch(patch: Arc<SheetTabPatch>) -> Self {
        Self::SheetTabPatchLocal(patch)
    }

    /// Default Chinese user-facing undo/revision label for this transaction.
    pub fn default_label(&self) -> String {
        match self {
            Self::Transform(tx) | Self::InsertWithBorders(tx) => match tx {
                CoordTransform::AxisShift {
                    band: Some(_),
                    delete,
                    ..
                } => {
                    if *delete {
                        "删除单元格".into()
                    } else {
                        "插入单元格".into()
                    }
                }
                CoordTransform::AxisShift {
                    axis,
                    at,
                    n,
                    delete,
                    band: None,
                    ..
                } => {
                    let op = match (*axis, *delete) {
                        (Axis::Row, false) => Structural::InsertRows { at: *at, n: *n },
                        (Axis::Row, true) => Structural::DeleteRows { at: *at, n: *n },
                        (Axis::Col, false) => Structural::InsertCols { at: *at, n: *n },
                        (Axis::Col, true) => Structural::DeleteCols { at: *at, n: *n },
                    };
                    op.label()
                }
                CoordTransform::AxisPermute { axis, .. } => match axis {
                    Axis::Row => "移动行".into(),
                    Axis::Col => "移动列".into(),
                },
                CoordTransform::MultiInsert { axis, .. } => match axis {
                    Axis::Row => "批量插入行".into(),
                    Axis::Col => "批量插入列".into(),
                },
            },
            Self::SheetTab(tab) => match tab {
                SheetTabIntent::Append { .. } | SheetTabIntent::AppendMany { .. } => {
                    "新建工作表".into()
                }
                SheetTabIntent::Insert { .. } => "插入工作表".into(),
                SheetTabIntent::Replace { .. } => "更新工作表".into(),
                SheetTabIntent::Delete { .. } | SheetTabIntent::DeleteMany { .. } => {
                    "删除工作表".into()
                }
                SheetTabIntent::Move { .. } => "移动工作表".into(),
                SheetTabIntent::Rename { .. } => "重命名工作表".into(),
                SheetTabIntent::Duplicate { .. } | SheetTabIntent::DuplicateMany { .. } => {
                    "复制工作表".into()
                }
                SheetTabIntent::Visibility { visibility, .. } => match visibility {
                    crate::model::SheetVisibility::Visible => "取消隐藏工作表".into(),
                    crate::model::SheetVisibility::Hidden
                    | crate::model::SheetVisibility::VeryHidden => "隐藏工作表".into(),
                },
                SheetTabIntent::ApplyRoomPatch { patch, .. } => patch.label().into(),
            },
            Self::DefinedNames(names) => match names {
                DefinedNameIntent::Define { name, .. } => format!("定义名称 {}", name.trim()),
                DefinedNameIntent::Update { .. } => "编辑名称".into(),
                DefinedNameIntent::Remove { .. } => "删除名称".into(),
                DefinedNameIntent::ReplaceAll { .. } => "更新名称".into(),
            },
            Self::Prepared(prepared) => prepared.commit.label.clone(),
            Self::CellBatch(_)
            | Self::CellBatches(_)
            | Self::CellBatchStripRich(_)
            | Self::CellBatchRich { .. } => "批量写入".into(),
            Self::SheetPaste(_) => "粘贴".into(),
            Self::StructuralWithCells { op, .. } => op.label().into(),
            Self::InsertCopiedAxis(intent) => {
                if intent.is_col {
                    format!("插入已复制的 {} 列", intent.count)
                } else {
                    format!("插入已复制的 {} 行", intent.count)
                }
            }
            Self::DataTable { .. } => "模拟运算表".into(),
            Self::CanvasObjects { patch, .. } => patch.label().into(),
            Self::DeleteCanvasObjects { .. } => "删除对象".into(),
            Self::Table(table) => table.default_label(),
            Self::TablePrepared(patch) => patch.label().into(),
            Self::DeleteRowIntervals { .. } => "批量删除行".into(),
            Self::DeleteBandRowIntervals { .. } => "删除单元格".into(),
            Self::DeleteColIntervals { .. } => "批量删除列".into(),
            Self::ApplyDeleteRowIntervalsPatch { patch } => patch.label().into(),
            Self::AxisStructuralPatch { patch, .. } => patch.label().into(),
            Self::CommittedRoomAxisStructural { patch, .. } => patch.label().into(),
            Self::Subtotal(intent) => intent.default_label().into(),
            Self::ApplySubtotalPatch { patch, .. } => patch.label().into(),
            Self::ApplyDeleteBandRowsPatch { patch, .. } => patch.label().into(),
            Self::SheetTabPatchLocal(patch) => patch.label().into(),
            Self::ImageBatch(intent) => {
                if intent.label.is_empty() {
                    "单元格图片批处理".into()
                } else {
                    intent.label.clone()
                }
            }
            Self::WorkbookSlim(_) => "工作簿瘦身".into(),
            Self::CascadeValidation(_) => "设置多级联动下拉".into(),
            Self::DiagonalHeader { plan, .. } => {
                if plan.is_clear {
                    "清除斜线表头".into()
                } else {
                    "设置斜线表头".into()
                }
            }
            Self::BreakLink { .. } => "断开外部链接".into(),
            Self::FileSharing { .. } => "修改文件共享权限".into(),
        }
    }
}

/// Reason a workbook transaction was rejected before mutating any state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxError {
    Conflict(CellShiftConflict),
    InvalidSheet,
    InvalidSheetName,
    CannotDeleteLastSheet,
    InvalidDefinedName,
    DuplicateDefinedName,
    InvalidCellCoord,
    CollabRejected,
    WriteBlocked,
    NoOp,
}

impl TxError {
    pub fn message(&self) -> &'static str {
        match self {
            Self::Conflict(c) => c.message(),
            Self::InvalidSheet => "目标工作表无效，未执行操作",
            Self::InvalidSheetName => "工作表名称无效或已存在",
            Self::CannotDeleteLastSheet => "至少保留一张工作表",
            Self::InvalidDefinedName => "定义名称无效或索引越界",
            Self::DuplicateDefinedName => "名称已存在",
            Self::InvalidCellCoord => "目标单元格坐标超出工作表范围",
            Self::CollabRejected => "协作冲突或目标单元格已被他人锁定，未执行操作",
            Self::WriteBlocked => "工作表受保护或当前状态禁止写入，未执行操作",
            Self::NoOp => "操作未产生任何变更",
        }
    }
}

impl fmt::Display for TxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for TxError {}

impl From<CellShiftConflict> for TxError {
    fn from(c: CellShiftConflict) -> Self {
        Self::Conflict(c)
    }
}

/// Delivery lifecycle boundary of a workbook transaction commit.
///
/// Clearly separates three non-interchangeable commit stages:
/// - [`Self::LocalCommitted`]: Applied to the local workbook (solo session, optimistic guest
///   write awaiting host confirmation, or offline draft while disconnected).
/// - [`Self::HostConfirmed`]: Confirmed by the collaborative room authority (host-authored or
///   acknowledged by the host), safe to retain as confirmed local undo history.
/// - [`Self::RemoteApplied`]: Applied from a remote peer's confirmed broadcast / snapshot /
///   idempotent replay; must never be pushed to local undo history or re-broadcast.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum TxDeliveryState {
    #[default]
    LocalCommitted,
    HostConfirmed,
    RemoteApplied,
}

impl TxDeliveryState {
    pub fn is_local_committed(self) -> bool {
        matches!(self, Self::LocalCommitted)
    }

    pub fn is_host_confirmed(self) -> bool {
        matches!(self, Self::HostConfirmed)
    }

    pub fn is_remote_applied(self) -> bool {
        matches!(self, Self::RemoteApplied)
    }

    /// Whether a commit in this stage may be recorded on the local user's undo stack.
    pub fn allows_local_undo(self) -> bool {
        !matches!(self, Self::RemoteApplied)
    }

    /// Whether a commit in this stage may emit outbound collaborative sync messages.
    pub fn allows_outbound_sync(self) -> bool {
        !matches!(self, Self::RemoteApplied)
    }
}

/// Single cell whose value, formula, declared-dynamic-formula flag, or dynamic-array spill
/// ownership actually changed during a transaction. Pure style-only edits are excluded.
#[derive(Clone, Debug)]
pub struct TxDataChange {
    pub sheet: usize,
    pub row: u32,
    pub col: u32,
    pub delta: CellDelta,
    pub overwrote_spill: bool,
}

/// Single cell whose effective style ID actually changed during a transaction,
/// including pure style-only edits where value and formula remained unchanged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TxStyleChange {
    pub sheet: usize,
    pub row: u32,
    pub col: u32,
    pub before_style: u16,
    pub after_style: u16,
}

/// A formula and all of its materialized tails were replaced together.
/// Only the cell-batch producer, which has access to the original sheet,
/// can prove ownership. CellDelta::before already carries the cached values.
/// Never infer a rectangle from neighboring numbers or transmit this metadata.
#[derive(Clone, Copy, Debug)]
pub struct RetiredSpill {
    pub(crate) sheet: usize,
    pub(crate) anchor: CellRef,
    pub(crate) shape: (u32, u32),
}

impl RetiredSpill {
    fn capture(
        sheet: usize,
        sh: &Sheet,
        keys: &[(u32, u32)],
        overwritten: &[(u32, u32)],
    ) -> Vec<Self> {
        if overwritten.is_empty() || sh.spill_shapes.is_empty() {
            return Vec::new();
        }
        use crate::transfer::{RegionCoverage, region_coverage};
        let mut groups = Vec::new();
        let mut tails = Vec::new();
        for &(r, c) in keys {
            let anchor = CellRef::new(r, c);
            let Some(&(h, w)) = sh.spill_shapes.get(&anchor) else { continue };
            let area = u64::from(h) * u64::from(w);
            // A partial selection of an entire axis must not expand the footprint.
            if area <= 1
                || area - 1 > overwritten.len() as u64
                || h > crate::sync::MAX_ROWS.saturating_sub(r)
                || w > crate::sync::MAX_COLS.saturating_sub(c)
                || sh.formula_of(r, c).is_none()
            {
                continue;
            }
            // Verify the row to the right and the rows below independently.
            // Neither a bounding box nor a count can establish ownership.
            if w > 1 {
                tails.push((r, c + 1, r, c + w - 1));
            }
            if h > 1 {
                tails.push((r + 1, c, r + h - 1, c + w - 1));
            }
            groups.push(Self {
                sheet,
                anchor,
                shape: (h, w),
            });
        }
        let mut covered = region_coverage(&tails, overwritten, &[]).into_iter();
        groups.retain(|group| {
            let (h, w) = group.shape;
            let right = w == 1 || covered.next() == Some(RegionCoverage::Full);
            let below = h == 1 || covered.next() == Some(RegionCoverage::Full);
            right && below
        });
        groups
    }
}

/// Metadata changes produced by a transaction (sheet metadata items, rich-text runs,
/// overwritten dynamic-array spill ownership records, and defined-name changes).
#[derive(Clone, Debug, Default)]
pub struct TxMetaChanges {
    pub sheet_meta: Vec<(usize, crate::sync::SheetMetaKind)>,
    pub rich: Vec<CellRichDelta>,
    pub overwritten_spills: Vec<(usize, u32, u32)>,
    /// Local-only, moved into history before the commit is dropped.
    pub retired_spills: Vec<RetiredSpill>,
    pub defined_names_changed: bool,
}

impl TxMetaChanges {
    pub fn is_empty(&self) -> bool {
        self.sheet_meta.is_empty()
            && self.rich.is_empty()
            && self.overwritten_spills.is_empty()
            && self.retired_spills.is_empty()
            && !self.defined_names_changed
    }
}

/// Authoritative separated change sets committed by a transaction.
///
/// Explicitly separates actual data changes (value/formula/spill-ownership), actual style
/// changes (effective style ID), and metadata changes so recalculation, undo history,
/// revision logs, and collaboration sync never conflate them.
#[derive(Clone, Debug, Default)]
pub struct TxChangeSet {
    pub data: Vec<TxDataChange>,
    pub styles: Vec<TxStyleChange>,
    pub meta: TxMetaChanges,
}

impl TxChangeSet {
    pub fn is_empty(&self) -> bool {
        self.data.is_empty() && self.styles.is_empty() && self.meta.is_empty()
    }

    pub fn data_coords(&self) -> Vec<(usize, u32, u32)> {
        self.data.iter().map(|d| (d.sheet, d.row, d.col)).collect()
    }

    pub fn style_coords(&self) -> Vec<(usize, u32, u32)> {
        self.styles.iter().map(|s| (s.sheet, s.row, s.col)).collect()
    }

    pub fn has_data_changes(&self) -> bool {
        !self.data.is_empty()
    }

    pub fn has_style_changes(&self) -> bool {
        !self.styles.is_empty()
    }

    pub fn has_meta_changes(&self) -> bool {
        !self.meta.is_empty()
    }
}

/// Single effective cell style update carried inside [`TxCollabSync`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TxStyleSyncItem {
    pub sheet: usize,
    pub row: u32,
    pub col: u32,
    pub style_id: u16,
}

/// Authoritative collaborative synchronization descriptor built directly from committed
/// data, style, and metadata change sets — NEVER inferred from `RecalcScope`.
///
/// Explicitly separates wire-transmitted payloads from history/recalc ownership metadata:
/// - **Wire-transmitted payloads**:
///   - `cells`: coordinates whose authored inputs (including overwritten spill tails and
///     stripped rich-text markers) must be sent on the cell-op channel (`Msg::Ops`).
///   - `styles`: effective style IDs (`Msg::Style`).
///   - `meta`: sheet-level metadata updates (`Msg::SheetMeta`).
///   - `rich`: rich-text run deltas (stripped runs with `after_runs.is_none()` are also
///     covered by `cells`; styled run additions require room-tx or `TxCollabPayload::rich`).
/// - **Diagnostic / ownership metadata**:
///   - `overwritten_spills`: coordinates where an authored write replaced a derived
///     dynamic-array spill tail. Every entry must be covered by `cells`.
///
/// Decoupling this payload from `RecalcScope` guarantees that deferred recalculation
/// (`defer_recalc = true`), pure style edits (`RecalcScope::None`), and same-value
/// overwrites of dynamic-array spill tail cells never drop collaborative broadcasts.
#[derive(Clone, Debug, Default)]
pub struct TxCollabSync {
    pub cells: Vec<(usize, u32, u32)>,
    pub styles: Vec<TxStyleSyncItem>,
    pub meta: Vec<(usize, crate::sync::SheetMetaKind)>,
    pub rich: Vec<CellRichDelta>,
    pub overwritten_spills: Vec<(usize, u32, u32)>,
}

impl TxCollabSync {
    pub fn is_empty(&self) -> bool {
        self.cells.is_empty()
            && self.styles.is_empty()
            && self.meta.is_empty()
            && self.rich.is_empty()
            && self.overwritten_spills.is_empty()
    }

    /// Returns `true` when at least one wire-transmitted payload field is non-empty.
    pub fn has_wire_payload(&self) -> bool {
        !self.cells.is_empty()
            || !self.styles.is_empty()
            || !self.meta.is_empty()
            || !self.rich.is_empty()
    }

    /// Returns `true` when `rich` carries added/updated styled runs (as opposed to pure stripping).
    pub fn has_rich_additions(&self) -> bool {
        self.rich.iter().any(|rd| rd.after_runs.is_some())
    }

    /// Invariant: every overwritten spill tail recorded in diagnostic metadata must also
    /// appear in `cells` so peers receive the authored overwrite on wire.
    pub fn overwritten_spills_covered_by_cells(&self) -> bool {
        self.overwritten_spills
            .iter()
            .all(|coord| self.cells.contains(coord))
    }

    /// Invariant: every stripped rich-text cell (`after_runs.is_none()`) must appear in
    /// `cells` so plain `Msg::Ops` delivery clears stale rich runs on peers.
    pub fn stripped_rich_covered_by_cells(&self) -> bool {
        self.rich
            .iter()
            .filter(|rd| rd.after_runs.is_none())
            .all(|rd| self.cells.contains(&(rd.sheet, rd.row, rd.col)))
    }

    /// Checks all wire-sync invariants between diagnostic metadata and wire payloads.
    pub fn wire_invariants_hold(&self) -> bool {
        self.overwritten_spills_covered_by_cells() && self.stripped_rich_covered_by_cells()
    }
}

/// Portable, workbook-independent collaborative sync payload materialized from a
/// committed [`TxCommit`] and its source [`Workbook`]. Can be replayed idempotently
/// onto any replica [`Workbook`] via [`WorkbookTx::apply_remote_sync`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TxCollabPayload {
    pub cells: Vec<(usize, u32, u32, Cell)>,
    pub styles: Vec<(usize, u32, u32, crate::style::CellStyle)>,
    pub meta: Vec<(usize, crate::sync::SheetMetaKind)>,
    pub rich: Vec<(usize, u32, u32, Option<Vec<crate::richtext::RichRun>>)>,
}

impl TxCollabPayload {
    pub fn is_empty(&self) -> bool {
        self.cells.is_empty()
            && self.styles.is_empty()
            && self.meta.is_empty()
            && self.rich.is_empty()
    }
}

/// Scope of formula recalculation required after committing a transaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecalcScope {
    None,
    Cells(Vec<(usize, u32, u32)>),
    Full,
}

/// Post-commit side effects required from the host/UI layer (recalc, dependency
/// and render cache invalidation, revision logging, detached-source warning,
/// and active sheet/cell focus update).
#[derive(Clone, Debug)]
pub struct TxEffects {
    pub recalc: RecalcScope,
    pub invalidate_deps: bool,
    pub invalidate_render_caches: bool,
    pub coord_changed: bool,
    pub structural: bool,
    pub detached_sources: bool,
    /// The audit view keeps first-touch order even when replay needs a different order.
    pub revision_deltas: Arc<Vec<CellDelta>>,
    pub touched_sheets: Vec<usize>,
    pub new_focus: Option<(usize, u32, u32)>,
    pub external_ref_changes: Vec<crate::xlinks::ExternalRefChange>,
}

impl Default for TxEffects {
    fn default() -> Self {
        Self {
            recalc: RecalcScope::None,
            invalidate_deps: false,
            invalidate_render_caches: false,
            coord_changed: false,
            structural: false,
            detached_sources: false,
            revision_deltas: Default::default(),
            touched_sheets: Vec::new(),
            new_focus: None,
            external_ref_changes: Vec::new(),
        }
    }
}

/// Opaque wrapper around compressed / background-compacting structural undo
/// snapshots, preserving 100% of CoW sharing and worker-thread compaction.
pub struct StructureHistory {
    pub(crate) inner: crate::undo::structural_history::History,
    pub(crate) initial_bytes: usize,
}

impl StructureHistory {
    pub(crate) fn record(before: StructureSnapshot, after: StructureSnapshot) -> Self {
        let (inner, initial_bytes) = crate::undo::structural_history::History::record(before, after);
        Self {
            inner,
            initial_bytes,
        }
    }

    pub fn is_pending(&self) -> bool {
        self.inner.pending()
    }

    pub(crate) fn settle(&mut self, wait: bool) -> Option<usize> {
        self.inner.settle(wait)
    }

    pub(crate) fn snapshots(&self) -> Option<(&StructureSnapshot, &StructureSnapshot)> {
        self.inner.snapshots()
    }

    #[cfg(test)]
    pub(crate) fn wait_worker_done(&self) {
        self.inner.wait_worker_done();
    }
}

impl fmt::Debug for StructureHistory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StructureHistory")
            .field("pending", &self.is_pending())
            .field("initial_bytes", &self.initial_bytes)
            .finish()
    }
}

/// Reversible sheet-tab mutation payload stored inside `TxDelta::SheetTab`.
#[derive(Debug)]
pub struct DeletedTabStep {
    pub index: usize,
    pub identity: u64,
    pub sheet: Option<Box<Sheet>>,
    pub local_names: Vec<(String, Option<usize>, String)>,
    pub references: RenameReferences,
    pub pivots: DeletedSheetPivots,
}

#[derive(Debug)]
pub struct InsertedTabStep {
    pub index: usize,
    pub identity: u64,
    pub removed: Option<Box<Sheet>>,
    pub pivots: DeletedSheetPivots,
}

#[derive(Debug)]
pub enum SheetTabChange {
    Append {
        removed: Option<Box<Sheet>>,
    },
    /// `identities` lists the appended tail in order; `removed` holds it while undone.
    AppendMany {
        identities: Vec<u64>,
        removed: Vec<Sheet>,
    },
    Insert {
        removed: Option<Box<Sheet>>,
        /// Pivot tables that left with the sheet when a duplicated sheet was undone.
        pivots: DeletedSheetPivots,
    },
    Replace {
        other: Box<Sheet>,
        other_identity: u64,
    },
    Delete {
        sheet: Option<Box<Sheet>>,
        local_names: Vec<(String, Option<usize>, String)>,
        references: RenameReferences,
        pivots: DeletedSheetPivots,
    },
    /// Batch deletion steps recorded in execution order (strictly descending index).
    DeleteMany {
        steps: Vec<DeletedTabStep>,
    },
    /// Batch duplication steps appended at the end in execution order (ascending index).
    DuplicateMany {
        steps: Vec<InsertedTabStep>,
    },
    Move {
        from: usize,
        to: usize,
    },
    Rename {
        before: String,
        after: String,
        references: RenameReferences,
    },
    Visibility {
        before: crate::model::SheetVisibility,
        after: crate::model::SheetVisibility,
    },
}

/// Wire-compatible generalized collaborative transaction patch.
///
/// Uses `#[serde(untagged)]` so `TxPatch::CellShift(p)` serializes and
/// deserializes byte-for-byte identically to `CellShiftPatch` on the wire,
/// while `DefinedNames`, `AxisPermute`, `SheetTab`, and `CanvasObjects` carry
/// mutually disjoint JSON fields.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum TxPatch {
    ConditionalPaste(Box<crate::cell_shift_patch::ConditionalPastePatch>),
    CellShift(Box<CellShiftPatch>),
    AxisPermute(AxisPermutePatch),
    DefinedNames(DefinedNamesPatch),
    SheetTab(SheetTabPatch),
    CanvasObjects(Box<CanvasObjectsPatch>),
    Table(Box<TablePatch>),
    DeleteRowIntervals(DeleteRowIntervalsPatch),
    AxisStructural(Box<AxisStructuralPatch>),
    Subtotal(Box<SubtotalPatch>),
    DeleteBandRows(DeleteBandRowsPatch),
}

impl From<CellShiftPatch> for TxPatch {
    fn from(patch: CellShiftPatch) -> Self {
        Self::CellShift(Box::new(patch))
    }
}

impl From<DefinedNamesPatch> for TxPatch {
    fn from(patch: DefinedNamesPatch) -> Self {
        Self::DefinedNames(patch)
    }
}

impl From<AxisPermutePatch> for TxPatch {
    fn from(patch: AxisPermutePatch) -> Self {
        Self::AxisPermute(patch)
    }
}

impl From<SheetTabPatch> for TxPatch {
    fn from(patch: SheetTabPatch) -> Self {
        Self::SheetTab(patch)
    }
}

impl From<CanvasObjectsPatch> for TxPatch {
    fn from(patch: CanvasObjectsPatch) -> Self {
        Self::CanvasObjects(Box::new(patch))
    }
}

impl From<TablePatch> for TxPatch {
    fn from(patch: TablePatch) -> Self {
        Self::Table(Box::new(patch))
    }
}

impl From<DeleteRowIntervalsPatch> for TxPatch {
    fn from(patch: DeleteRowIntervalsPatch) -> Self {
        Self::DeleteRowIntervals(patch)
    }
}

impl From<AxisStructuralPatch> for TxPatch {
    fn from(patch: AxisStructuralPatch) -> Self {
        Self::AxisStructural(Box::new(patch))
    }
}

impl From<SubtotalPatch> for TxPatch {
    fn from(patch: SubtotalPatch) -> Self {
        Self::Subtotal(Box::new(patch))
    }
}

impl From<DeleteBandRowsPatch> for TxPatch {
    fn from(patch: DeleteBandRowsPatch) -> Self {
        Self::DeleteBandRows(patch)
    }
}

impl TxPatch {
    /// Prepare a portable collaborative patch for a supported `TxIntent`.
    pub fn prepare(wb: &Workbook, intent: &TxIntent) -> Option<Self> {
        match intent {
            TxIntent::Transform(tx) | TxIntent::InsertWithBorders(tx) => match tx {
                CoordTransform::AxisShift { band: Some(_), .. } => {
                    let cs = tx.as_cell_shift()?;
                    CellShiftPatch::prepare(wb, tx.target_sheet(), cs)
                        .map(Box::new)
                        .map(Self::CellShift)
                }
                CoordTransform::AxisShift {
                    sheet_idx,
                    axis,
                    at,
                    n,
                    delete,
                    band: None,
                } => {
                    let op = match (*axis, *delete) {
                        (Axis::Row, false) => Structural::InsertRows { at: *at, n: *n },
                        (Axis::Row, true) => Structural::DeleteRows { at: *at, n: *n },
                        (Axis::Col, false) => Structural::InsertCols { at: *at, n: *n },
                        (Axis::Col, true) => Structural::DeleteCols { at: *at, n: *n },
                    };
                    (if matches!(intent, TxIntent::InsertWithBorders(_)) {
                        AxisStructuralPatch::prepare_with_inserted_borders(wb, *sheet_idx, op)
                    } else {
                        AxisStructuralPatch::prepare(wb, *sheet_idx, op)
                    })
                        .ok()
                        .map(Box::new)
                        .map(Self::AxisStructural)
                }
                CoordTransform::AxisPermute {
                    sheet_idx,
                    axis,
                    from,
                    n,
                    at,
                } => AxisPermutePatch::prepare(wb, *sheet_idx, *axis, *from, *n, *at)
                    .map(Self::AxisPermute),
                CoordTransform::MultiInsert { .. } => None,
            },
            TxIntent::DefinedNames(names) => {
                DefinedNamesPatch::prepare(wb, names).map(Self::DefinedNames)
            }
            TxIntent::SheetTab(tab) => SheetTabPatch::prepare_intent(wb, tab).map(Self::SheetTab),
            TxIntent::CanvasObjects { patch, .. } => {
                Some(Self::CanvasObjects(Box::new((**patch).clone())))
            }
            TxIntent::DeleteCanvasObjects {
                sheet,
                charts,
                pictures,
                shapes,
            } => CanvasObjectsPatch::prepare_delete_objects(wb, *sheet, charts, pictures, shapes, "删除对象")
                .ok()
                .map(Box::new)
                .map(Self::CanvasObjects),
            TxIntent::Table(table) => TablePatch::prepare(wb, table)
                .ok()
                .map(Box::new)
                .map(Self::Table),
            TxIntent::TablePrepared(patch) => Some(Self::Table(Box::new((**patch).clone()))),
            TxIntent::DeleteRowIntervals { sheet, intervals } => {
                DeleteRowIntervalsPatch::prepare(wb, *sheet, intervals.clone(), None)
                    .ok()
                    .map(Self::DeleteRowIntervals)
            }
            TxIntent::ApplyDeleteRowIntervalsPatch { patch } => {
                Some(Self::DeleteRowIntervals((**patch).clone()))
            }
            TxIntent::DeleteBandRowIntervals { sheet, bands } => {
                DeleteBandRowsPatch::prepare(wb, *sheet, bands.clone(), "")
                    .ok()
                    .map(Self::DeleteBandRows)
            }
            TxIntent::ApplyDeleteBandRowsPatch { patch, .. } => {
                Some(Self::DeleteBandRows((**patch).clone()))
            }
            TxIntent::AxisStructuralPatch { patch, .. } => {
                Some(Self::AxisStructural(Box::new((**patch).clone())))
            }
            TxIntent::CommittedRoomAxisStructural { patch, .. } => Some(patch.to_tx_patch()),
            TxIntent::Subtotal(intent) => SubtotalPatch::prepare(wb, intent)
                .ok()
                .map(Box::new)
                .map(Self::Subtotal),
            TxIntent::ApplySubtotalPatch { patch, .. } => {
                Some(Self::Subtotal(Box::new((**patch).clone())))
            }
            TxIntent::SheetTabPatchLocal(patch) => Some(Self::SheetTab((**patch).clone())),
            TxIntent::CellBatch(_)
            | TxIntent::CellBatches(_)
            | TxIntent::CellBatchStripRich(_)
            | TxIntent::CellBatchRich { .. }
            | TxIntent::Prepared(_)
            | TxIntent::SheetPaste(_)
            | TxIntent::StructuralWithCells { .. }
            | TxIntent::InsertCopiedAxis(_)
            | TxIntent::DataTable { .. }
            | TxIntent::DeleteColIntervals { .. }
            | TxIntent::ImageBatch(_)
            | TxIntent::WorkbookSlim(_)
            | TxIntent::CascadeValidation(_)
            | TxIntent::DiagonalHeader { .. }
            | TxIntent::BreakLink { .. }
            | TxIntent::FileSharing { .. } => None,
        }
    }

    pub fn from_cell_shift(patch: CellShiftPatch) -> Self {
        Self::CellShift(Box::new(patch))
    }

    pub fn from_defined_names(patch: DefinedNamesPatch) -> Self {
        Self::DefinedNames(patch)
    }

    pub fn from_axis_permute(patch: AxisPermutePatch) -> Self {
        Self::AxisPermute(patch)
    }

    pub fn from_sheet_tab(patch: SheetTabPatch) -> Self {
        Self::SheetTab(patch)
    }

    pub fn from_canvas_objects(patch: CanvasObjectsPatch) -> Self {
        Self::CanvasObjects(Box::new(patch))
    }

    pub fn from_table(patch: TablePatch) -> Self {
        Self::Table(Box::new(patch))
    }

    pub fn from_delete_row_intervals(patch: DeleteRowIntervalsPatch) -> Self {
        Self::DeleteRowIntervals(patch)
    }

    pub fn from_axis_structural(patch: AxisStructuralPatch) -> Self {
        Self::AxisStructural(Box::new(patch))
    }

    pub fn from_subtotal(patch: SubtotalPatch) -> Self {
        Self::Subtotal(Box::new(patch))
    }

    pub fn into_cell_shift(self) -> Option<CellShiftPatch> {
        match self {
            Self::CellShift(p) => Some(*p),
            _ => None,
        }
    }

    pub fn as_cell_shift(&self) -> Option<&CellShiftPatch> {
        match self {
            Self::CellShift(p) => Some(p),
            _ => None,
        }
    }

    pub fn into_defined_names(self) -> Option<DefinedNamesPatch> {
        match self {
            Self::DefinedNames(p) => Some(p),
            _ => None,
        }
    }

    pub fn as_defined_names(&self) -> Option<&DefinedNamesPatch> {
        match self {
            Self::DefinedNames(p) => Some(p),
            _ => None,
        }
    }

    pub fn into_axis_permute(self) -> Option<AxisPermutePatch> {
        match self {
            Self::AxisPermute(p) => Some(p),
            _ => None,
        }
    }

    pub fn as_axis_permute(&self) -> Option<&AxisPermutePatch> {
        match self {
            Self::AxisPermute(p) => Some(p),
            _ => None,
        }
    }

    pub fn as_sheet_tab(&self) -> Option<&SheetTabPatch> {
        match self {
            Self::SheetTab(p) => Some(p),
            _ => None,
        }
    }

    pub fn as_canvas_objects(&self) -> Option<&CanvasObjectsPatch> {
        match self {
            Self::CanvasObjects(p) => Some(p),
            _ => None,
        }
    }

    pub fn as_table(&self) -> Option<&TablePatch> {
        match self {
            Self::Table(p) => Some(p),
            _ => None,
        }
    }

    pub fn into_table(self) -> Option<TablePatch> {
        match self {
            Self::Table(p) => Some(*p),
            _ => None,
        }
    }

    pub fn as_delete_row_intervals(&self) -> Option<&DeleteRowIntervalsPatch> {
        match self {
            Self::DeleteRowIntervals(p) => Some(p),
            _ => None,
        }
    }

    pub fn into_delete_row_intervals(self) -> Option<DeleteRowIntervalsPatch> {
        match self {
            Self::DeleteRowIntervals(p) => Some(p),
            _ => None,
        }
    }

    pub fn as_axis_structural(&self) -> Option<&AxisStructuralPatch> {
        match self {
            Self::AxisStructural(p) => Some(p),
            _ => None,
        }
    }

    pub fn into_axis_structural(self) -> Option<AxisStructuralPatch> {
        match self {
            Self::AxisStructural(p) => Some(*p),
            _ => None,
        }
    }

    pub fn as_subtotal(&self) -> Option<&SubtotalPatch> {
        match self {
            Self::Subtotal(p) => Some(p),
            _ => None,
        }
    }

    pub fn as_delete_band_rows(&self) -> Option<&DeleteBandRowsPatch> {
        match self {
            Self::DeleteBandRows(p) => Some(p),
            _ => None,
        }
    }

    pub fn into_subtotal(self) -> Option<SubtotalPatch> {
        match self {
            Self::Subtotal(p) => Some(*p),
            _ => None,
        }
    }

    pub fn target_sheet(&self) -> usize {
        match self {
            Self::CellShift(p) => p.target_sheet(),
            Self::DefinedNames(p) => p.target_sheet(),
            Self::AxisPermute(p) => p.target_sheet(),
            Self::ConditionalPaste(p) => p.target_sheet(),
            Self::SheetTab(p) => p.target_sheet(),
            Self::CanvasObjects(p) => p.target_sheet(),
            Self::Table(p) => p.target_sheet(),
            Self::DeleteRowIntervals(p) => p.target_sheet(),
            Self::AxisStructural(p) => p.target_sheet(),
            Self::Subtotal(p) => p.target_sheet(),
            Self::DeleteBandRows(p) => p.target_sheet(),
        }
    }

    pub fn referenced_sheets(&self) -> Vec<usize> {
        match self {
            Self::CellShift(p) => p.referenced_sheets(),
            Self::DefinedNames(p) => p.referenced_sheets(),
            Self::AxisPermute(p) => p.referenced_sheets(),
            Self::ConditionalPaste(p) => p.referenced_sheets(),
            Self::SheetTab(p) => p.referenced_sheets(),
            Self::CanvasObjects(p) => p.referenced_sheets(),
            Self::Table(p) => p.referenced_sheets(),
            Self::DeleteRowIntervals(p) => p.referenced_sheets(),
            Self::AxisStructural(p) => p.referenced_sheets(),
            Self::Subtotal(p) => p.referenced_sheets(),
            Self::DeleteBandRows(p) => p.referenced_sheets(),
        }
    }

    pub fn wire_valid(&self) -> bool {
        match self {
            Self::CellShift(p) => p.wire_valid(),
            Self::DefinedNames(p) => p.wire_valid(),
            Self::AxisPermute(p) => p.wire_valid(),
            Self::ConditionalPaste(p) => p.wire_valid(),
            Self::SheetTab(p) => p.wire_valid(),
            Self::CanvasObjects(p) => p.wire_valid(),
            Self::Table(p) => p.wire_valid(),
            Self::DeleteRowIntervals(p) => p.wire_valid(),
            Self::AxisStructural(p) => p.wire_valid(),
            Self::Subtotal(p) => p.wire_valid(),
            Self::DeleteBandRows(p) => p.wire_valid(),
        }
    }

    pub fn can_install(&self, wb: &Workbook) -> bool {
        match self {
            Self::CellShift(p) => p.can_install(wb),
            Self::DefinedNames(p) => p.can_install(wb),
            Self::AxisPermute(p) => p.can_install(wb),
            Self::ConditionalPaste(p) => p.can_install(wb),
            Self::SheetTab(p) => p.can_install(wb),
            Self::CanvasObjects(p) => p.can_install(wb),
            Self::Table(p) => p.can_install(wb),
            Self::DeleteRowIntervals(p) => p.can_install(wb),
            Self::AxisStructural(p) => p.can_install(wb),
            Self::Subtotal(p) => p.can_install(wb),
            Self::DeleteBandRows(p) => p.can_install(wb),
        }
    }

    pub fn canonical_forward(&self, wb: &Workbook) -> Option<Self> {
        match self {
            Self::CellShift(p) => p.canonical_forward(wb).map(Box::new).map(Self::CellShift),
            Self::DefinedNames(p) => p.canonical_forward(wb).map(Self::DefinedNames),
            Self::AxisPermute(p) => p.canonical_forward(wb).map(Self::AxisPermute),
            Self::ConditionalPaste(p) => p.canonical_forward(wb).map(Box::new).map(Self::ConditionalPaste),
            Self::SheetTab(p) => p.canonical_forward(wb).map(Self::SheetTab),
            Self::CanvasObjects(p) => p.canonical_forward(wb).map(Box::new).map(Self::CanvasObjects),
            Self::Table(p) => p.canonical_forward(wb).map(Box::new).map(Self::Table),
            Self::DeleteRowIntervals(p) => p.canonical_forward(wb).map(Self::DeleteRowIntervals),
            Self::AxisStructural(p) => p.canonical_forward(wb).map(Box::new).map(Self::AxisStructural),
            Self::Subtotal(p) => p.canonical_forward(wb).map(Box::new).map(Self::Subtotal),
            Self::DeleteBandRows(p) => p.canonical_forward(wb).map(Self::DeleteBandRows),
        }
    }

    pub fn matches(&self, wb: &Workbook, forward: bool) -> bool {
        match self {
            Self::CellShift(p) => p.matches(wb, forward),
            Self::DefinedNames(p) => p.matches(wb, forward),
            Self::AxisPermute(p) => p.matches(wb, forward),
            Self::ConditionalPaste(p) => p.matches(wb, forward),
            Self::SheetTab(p) => p.matches(wb, forward),
            Self::CanvasObjects(p) => p.matches(wb, forward),
            Self::Table(p) => p.matches(wb, forward),
            Self::DeleteRowIntervals(p) => p.matches(wb, forward),
            Self::AxisStructural(p) => p.matches(wb, forward),
            Self::Subtotal(p) => p.matches(wb, forward),
            Self::DeleteBandRows(p) => p.matches(wb, forward),
        }
    }

    pub fn matches_replica(&self, wb: &Workbook, forward: bool) -> bool {
        match self {
            Self::CellShift(p) => p.matches_replica(wb, forward),
            Self::DefinedNames(p) => p.matches_replica(wb, forward),
            Self::AxisPermute(p) => p.matches_replica(wb, forward),
            Self::ConditionalPaste(p) => p.matches_replica(wb, forward),
            Self::SheetTab(p) => p.matches_replica(wb, forward),
            Self::CanvasObjects(p) => p.matches_replica(wb, forward),
            Self::Table(p) => p.matches_replica(wb, forward),
            Self::DeleteRowIntervals(p) => p.matches_replica(wb, forward),
            Self::AxisStructural(p) => p.matches_replica(wb, forward),
            Self::Subtotal(p) => p.matches_replica(wb, forward),
            Self::DeleteBandRows(p) => p.matches_replica(wb, forward),
        }
    }

    pub fn apply(&self, wb: &mut Workbook, forward: bool) -> bool {
        match self {
            Self::CellShift(p) => p.apply(wb, forward),
            Self::DefinedNames(p) => p.apply(wb, forward),
            Self::AxisPermute(p) => p.apply(wb, forward),
            Self::ConditionalPaste(p) => p.apply(wb, forward),
            Self::SheetTab(p) => p.apply(wb, forward),
            Self::CanvasObjects(p) => p.apply(wb, forward),
            Self::Table(p) => p.apply(wb, forward),
            Self::DeleteRowIntervals(p) => p.apply(wb, forward),
            Self::AxisStructural(p) => p.apply(wb, forward),
            Self::Subtotal(p) => p.apply(wb, forward),
            Self::DeleteBandRows(p) => p.apply(wb, forward),
        }
    }

    pub fn apply_committed(&self, wb: &mut Workbook, forward: bool) -> bool {
        match self {
            Self::CellShift(p) => p.apply_committed(wb, forward),
            Self::DefinedNames(p) => p.apply_committed(wb, forward),
            Self::AxisPermute(p) => p.apply_committed(wb, forward),
            Self::ConditionalPaste(p) => p.apply_committed(wb, forward),
            Self::SheetTab(p) => p.apply_committed(wb, forward),
            Self::CanvasObjects(p) => p.apply_committed(wb, forward),
            Self::Table(p) => p.apply_committed(wb, forward),
            Self::DeleteRowIntervals(p) => p.apply_committed(wb, forward),
            Self::AxisStructural(p) => p.apply_committed(wb, forward),
            Self::Subtotal(p) => p.apply_committed(wb, forward),
            Self::DeleteBandRows(p) => p.apply_committed(wb, forward),
        }
    }

    pub fn label(&self) -> &str {
        match self {
            Self::CellShift(p) => {
                if p.insert {
                    "插入单元格"
                } else {
                    "删除单元格"
                }
            }
            Self::DefinedNames(p) => p.label(),
            Self::AxisPermute(p) => p.label(),
            Self::ConditionalPaste(p) => p.label(),
            Self::SheetTab(p) => p.label(),
            Self::CanvasObjects(p) => p.label(),
            Self::Table(p) => p.label(),
            Self::DeleteRowIntervals(p) => p.label(),
            Self::AxisStructural(p) => p.label(),
            Self::Subtotal(p) => p.label(),
            Self::DeleteBandRows(p) => p.label(),
        }
    }

    pub fn is_empty(&self) -> bool {
        match self {
            Self::CellShift(p) => p.is_empty(),
            Self::DefinedNames(p) => p.is_empty(),
            Self::AxisPermute(p) => p.is_empty(),
            Self::ConditionalPaste(p) => p.is_empty(),
            Self::SheetTab(p) => p.is_empty(),
            Self::CanvasObjects(p) => p.is_empty(),
            Self::Table(p) => p.is_empty(),
            Self::DeleteRowIntervals(p) => p.is_empty(),
            Self::AxisStructural(p) => p.is_empty(),
            Self::Subtotal(p) => p.is_empty(),
            Self::DeleteBandRows(p) => p.is_empty(),
        }
    }
}

/// Reversible rich-text (`RichRun`) delta for a single cell inside [`TxDelta::CellBatch`],
/// carrying expected before/after [`Cell`] inputs so even rich-only edits enforce input CAS
/// in both undo and redo directions.
#[derive(Clone, Debug)]
pub struct CellRichDelta {
    pub sheet: usize,
    pub row: u32,
    pub col: u32,
    pub before_cell: Cell,
    pub after_cell: Cell,
    pub before_runs: Option<Vec<crate::richtext::RichRun>>,
    pub after_runs: Option<Vec<crate::richtext::RichRun>>,
}

/// Unified reversible CAS payload stored inside `UndoStack`'s `Entry::Tx`.
#[derive(Debug)]
pub enum TxDelta {
    SparseShift {
        deltas: Arc<Vec<CellDelta>>,
        sheet_ids: Vec<(usize, u64)>,
        focus_sheet: usize,
        manual_ray: Option<(u32, u32, u32, u32)>,
    },
    Structure(StructureHistory),
    RoomPatch {
        transaction: u64,
        patch: Arc<TxPatch>,
        sheet_ids: Vec<(usize, u64)>,
        ownership_conflict: bool,
    },
    SheetTab {
        index: usize,
        identity: u64,
        previous_focus: (usize, u32, u32),
        change: SheetTabChange,
    },
    Meta(Box<MetaEdit>),
    Chart(Box<ChartUndoEdit>),
    /// Atomic mixed chart / floating picture / shape edit on one sheet (one undo step).
    Canvas(Box<CanvasUndoEdit>),
    Pivot(Box<PivotUndoEdit>),
    DefinedNames {
        before: Vec<(String, Option<usize>, String)>,
        after: Vec<(String, Option<usize>, String)>,
    },
    Table {
        patch: Arc<TablePatch>,
        sheet_ids: Vec<(usize, u64)>,
    },
    CellBatch {
        deltas: Arc<Vec<CellDelta>>,
        sheet_ids: Vec<(usize, u64)>,
        rich: Vec<CellRichDelta>,
        /// Native rich-value bindings are local to the source workbook.
        vm: Vec<crate::undo::VmChange>,
        /// Sorted coordinates whose cached spill output was replaced by a user input.
        overwritten_spills: Vec<(usize, u32, u32)>,
        /// Only changed styles inherited from an axis default need an ownership mask.
        /// A compound batch may target more than one sheet.
        inherited_before: Vec<(usize, crate::model::CellJournal)>,
        /// Fully-covered legacy CSE arrays removed atomically when overwritten by this batch.
        arrays: Vec<crate::undo::ArrayEdit>,
    },
    /// Atomic cell + legacy CSE array registry edit (used by background Data Table commits).
    DataTable {
        sheet: usize,
        sheet_id: u64,
        deltas: Arc<Vec<CellDelta>>,
        rich: Vec<CellRichDelta>,
        arrays: crate::undo::ArrayEdit,
    },
    /// Page-level CoW snapshot diff produced by compound single-sheet paste transactions;
    /// `UndoStack::push_tx` installs it directly as `Entry::CowBatch`.
    CowBatch(Box<crate::undo::PreparedCowBatch>),
    /// Reversible single-sheet batch image insert / Floating<->Embedded conversion delta.
    ImageBatch(Box<crate::image_batch::ImageBatchUndoDelta>),
    /// Reversible single-step workbook slimming delta.
    WorkbookSlim(Box<crate::workbook_slim::WorkbookSlimUndo>),
    /// Reversible single-step cascading dropdown wizard delta.
    CascadeValidation(Box<crate::cascade_dv::CascadeValidationDelta>),
    /// Reversible single-step diagonal header apply/clear delta.
    DiagonalHeader(Box<DiagonalHeaderUndoDelta>),
    /// Reversible single-step external link break delta (`wb.links`, `wb.names`, cells, spills, CF/DV).
    BreakLink(Box<crate::xlinks::BreakLinkUndoDelta>),
    /// Reversible single-step workbook `file_sharing` delta (`file_sharing_dirty` is always marked true on apply/undo/redo).
    FileSharing(Box<FileSharingUndoDelta>),
}

/// Atomic undo/redo delta for [`TxIntent::FileSharing`].
#[derive(Clone, Debug)]
pub struct FileSharingUndoDelta {
    pub before: Option<crate::file_sharing::FileSharing>,
    pub after: Option<crate::file_sharing::FileSharing>,
}

impl FileSharingUndoDelta {
    pub fn is_empty(&self) -> bool {
        crate::file_sharing::FileSharing::same_option_policy(&self.before, &self.after)
    }

    pub fn payload_bytes(&self) -> usize {
        std::mem::size_of::<Self>() + 128
    }

    pub fn replay(&self, wb: &mut Workbook, redo: bool) {
        wb.file_sharing = if redo {
            self.after.clone()
        } else {
            self.before.clone()
        };
        // Always mark `file_sharing_dirty = true` on apply, undo, and redo so Save -> Undo -> Save
        // always persists the reverted `<fileSharing>` state without touching `wb.protection_dirty`.
        wb.file_sharing_dirty = true;
    }
}

/// Atomic undo/redo delta for [`TxIntent::DiagonalHeader`].
#[derive(Clone, Debug)]
pub struct DiagonalHeaderUndoDelta {
    pub sheet: usize,
    pub sheet_id: u64,
    pub anchor: (u32, u32),
    pub cell_change: Option<(Cell, Cell)>,
    pub dynamic_change: Option<(bool, bool)>,
    pub style_before: Option<u16>,
    pub style_after: u16,
    pub rich_before: Option<Vec<crate::richtext::RichRun>>,
    pub rich_after: Option<Vec<crate::richtext::RichRun>>,
    pub col_width: Option<(u32, f32, f32)>,
    pub row_height: Option<(u32, f32, bool, f32)>,
    pub textboxes: Option<(Vec<crate::textbox::TextBox>, Vec<crate::textbox::TextBox>)>,
}

impl DiagonalHeaderUndoDelta {
    pub fn is_empty(&self) -> bool {
        self.cell_change.is_none()
            && self.dynamic_change.is_none()
            && self.style_before == Some(self.style_after)
            && self.rich_before == self.rich_after
            && self.col_width.is_none()
            && self.row_height.is_none()
            && self.textboxes.is_none()
    }

    pub fn payload_bytes(&self) -> usize {
        let mut bytes = std::mem::size_of::<Self>() + 128;
        if let Some((a, b)) = &self.textboxes {
            bytes += (a.len() + b.len()) * std::mem::size_of::<crate::textbox::TextBox>();
        }
        bytes
    }

    pub fn replay(&self, wb: &mut Workbook, redo: bool) -> Result<(usize, bool), TxError> {
        let si = wb
            .sheets
            .iter()
            .position(|s| s.identity == self.sheet_id)
            .ok_or(TxError::InvalidSheet)?;
        let (r, c) = self.anchor;
        let sh = wb.sheet_mut(si);
        let mut cell_changed = false;
        if let Some((before, after)) = &self.cell_change {
            let target = if redo { after } else { before };
            sh.restore_cell_from_history(r, c, Some(target.clone()), None);
            cell_changed = true;
        }
        if let Some((before_dyn, after_dyn)) = self.dynamic_change {
            sh.set_dynamic_formula_declaration(r, c, if redo { after_dyn } else { before_dyn });
            cell_changed = true;
        }
        if redo {
            sh.set_style(r, c, self.style_after);
        } else {
            sh.set_explicit_style(r, c, self.style_before);
        }
        let target_rich = if redo { &self.rich_after } else { &self.rich_before };
        match target_rich {
            Some(runs) => {
                sh.rich.insert((r, c), runs.clone());
                sh.rich_dirty = true;
            }
            None => {
                if sh.rich.remove(&(r, c)).is_some() {
                    sh.rich_dirty = true;
                }
            }
        }
        if let Some((col_idx, before_w, after_w)) = self.col_width {
            sh.cols.set(col_idx, if redo { after_w } else { before_w });
            sh.layout_dirty = true;
        }
        if let Some((row_idx, before_h, before_auto, after_h)) = self.row_height {
            if redo {
                sh.rows.set(row_idx, after_h);
                sh.auto_row_heights.remove(&row_idx);
            } else {
                sh.rows.set(row_idx, before_h);
                if before_auto {
                    sh.auto_row_heights.insert(row_idx);
                } else {
                    sh.auto_row_heights.remove(&row_idx);
                }
            }
            sh.layout_dirty = true;
        }
        if let Some((before_tbs, after_tbs)) = &self.textboxes {
            sh.textboxes = if redo {
                after_tbs.clone()
            } else {
                before_tbs.clone()
            };
            sh.textboxes_dirty = true;
        }
        sh.bump_display_style_revision();
        wb.dirty = true;
        Ok((si, cell_changed))
    }
}

impl TxDelta {
    /// Returns `true` when this delta carries no undoable change (e.g. an empty
    /// sparse shift, empty cell batch, empty metadata edit, or unchanged names).
    pub fn is_empty(&self) -> bool {
        match self {
            Self::SparseShift { deltas, .. } => deltas.is_empty(),
            Self::CellBatch {
                deltas,
                rich,
                arrays,
                ..
            } => deltas.is_empty() && rich.is_empty() && arrays.is_empty(),
            Self::DataTable {
                deltas,
                rich,
                arrays,
                ..
            } => deltas.is_empty() && rich.is_empty() && arrays.before == arrays.after,
            Self::CowBatch(_) => false,
            Self::Meta(edit) => edit.is_empty(),
            Self::DefinedNames { before, after } => before == after,
            Self::Table { patch, .. } => patch.is_empty(),
            Self::Structure(_)
            | Self::RoomPatch { .. }
            | Self::SheetTab { .. }
            | Self::Chart(_)
            | Self::Pivot(_) => false,
            Self::Canvas(edit) => edit.is_empty(),
            Self::ImageBatch(edit) => edit.is_empty(),
            Self::WorkbookSlim(edit) => edit.is_empty(),
            Self::CascadeValidation(edit) => edit.is_empty(),
            Self::DiagonalHeader(edit) => edit.is_empty(),
            Self::BreakLink(edit) => edit.is_empty(),
            Self::FileSharing(edit) => edit.is_empty(),
        }
    }

    /// Whether replaying this delta takes the workbook-structural undo path
    /// (matching `UndoStack::undo_is_structure` and collaboration guard rules).
    pub fn is_structural(&self) -> bool {
        matches!(
            self,
            Self::Structure(_)
                | Self::SheetTab { .. }
                | Self::Chart(_)
                | Self::Canvas(_)
                | Self::Pivot(_)
                | Self::ImageBatch(_)
                | Self::WorkbookSlim(_)
                | Self::CascadeValidation(_)
                | Self::DiagonalHeader(_)
                | Self::FileSharing(_)
        )
    }
}

/// Result of executing a workbook transaction, separating committed data changes,
/// style changes, metadata changes, reversible undo history, recalculation/UI side
/// effects, collaborative synchronization payload, and delivery lifecycle stage.
#[derive(Debug)]
pub struct TxCommit {
    pub label: String,
    pub focus: (usize, u32, u32),
    pub delta: TxDelta,
    pub changes: TxChangeSet,
    pub collab_sync: TxCollabSync,
    pub effects: TxEffects,
    pub delivery: TxDeliveryState,
    pub by_site: u32,
}

/// A cell batch carried out on a copy by [`WorkbookTx::prepare_batch_on_copy`].
#[derive(Debug)]
pub struct PreparedBatch {
    sheet: usize,
    after: crate::model::Sheet,
    commit: TxCommit,
}

impl TxCommit {
    /// Wrap an existing [`TxDelta`] and [`TxEffects`] as a local [`TxCommit`].
    pub fn from_delta(
        label: impl Into<String>,
        focus: (usize, u32, u32),
        mut delta: TxDelta,
        effects: TxEffects,
        by_site: u32,
    ) -> Self {
        if let TxDelta::CellBatch { overwritten_spills, .. } = &mut delta {
            canonicalize_spill_keys(overwritten_spills);
        }
        let (changes, collab_sync) = match &delta {
            TxDelta::SparseShift { deltas, .. } => {
                let (data, styles, sync_cells, sync_styles) = classify_cell_deltas(deltas, &[]);
                (
                    TxChangeSet {
                        data,
                        styles,
                        meta: TxMetaChanges::default(),
                    },
                    TxCollabSync {
                        cells: sync_cells,
                        styles: sync_styles,
                        ..TxCollabSync::default()
                    },
                )
            }
            TxDelta::CellBatch {
                deltas,
                rich,
                overwritten_spills,
                arrays,
                ..
            } => {
                let (data, styles, mut sync_cells, sync_styles) =
                    classify_cell_deltas(deltas, overwritten_spills);
                append_stripped_rich_sync_coords(rich, &mut sync_cells);
                let array_meta = legacy_arrays_meta_from_edits(arrays);
                (
                    TxChangeSet {
                        data,
                        styles,
                        meta: TxMetaChanges {
                            sheet_meta: array_meta.clone(),
                            rich: rich.clone(),
                            overwritten_spills: overwritten_spills.clone(),
                            defined_names_changed: false,
                            retired_spills: Vec::new(),
                        },
                    },
                    TxCollabSync {
                        cells: sync_cells,
                        styles: sync_styles,
                        meta: array_meta,
                        rich: rich.clone(),
                        overwritten_spills: overwritten_spills.clone(),
                    },
                )
            }
            TxDelta::DataTable { deltas, rich, .. } => {
                let (data, styles, mut sync_cells, sync_styles) = classify_cell_deltas(deltas, &[]);
                append_stripped_rich_sync_coords(rich, &mut sync_cells);
                (
                    TxChangeSet {
                        data,
                        styles,
                        meta: TxMetaChanges {
                            sheet_meta: Vec::new(),
                            rich: rich.clone(),
                            overwritten_spills: Vec::new(),
                            defined_names_changed: false,
                            retired_spills: Vec::new(),
                        },
                    },
                    TxCollabSync {
                        cells: sync_cells,
                        styles: sync_styles,
                        meta: Vec::new(),
                        rich: rich.clone(),
                        overwritten_spills: Vec::new(),
                    },
                )
            }
            TxDelta::DefinedNames { before, after } => {
                let changed = before != after;
                (
                    TxChangeSet {
                        meta: TxMetaChanges {
                            defined_names_changed: changed,
                            ..TxMetaChanges::default()
                        },
                        ..TxChangeSet::default()
                    },
                    TxCollabSync::default(),
                )
            }
            _ => (TxChangeSet::default(), TxCollabSync::default()),
        };
        Self {
            label: label.into(),
            focus,
            delta,
            changes,
            collab_sync,
            effects,
            delivery: TxDeliveryState::LocalCommitted,
            by_site,
        }
    }

    /// Wrap a pre-computed cell/rich batch into a unified [`TxCommit`] with separated
    /// data, style, metadata, recalculation, and collaboration sync sets.
    pub fn from_cell_batch(
        label: impl Into<String>,
        focus: (usize, u32, u32),
        deltas: Vec<CellDelta>,
        sheet_ids: Vec<(usize, u64)>,
        rich: Vec<CellRichDelta>,
        mut overwritten_spills: Vec<(usize, u32, u32)>,
        precision_as_displayed: bool,
    ) -> Self {
        canonicalize_spill_keys(&mut overwritten_spills);
        let (data, styles, mut sync_cells, sync_styles) =
            classify_cell_deltas(&deltas, &overwritten_spills);
        // At this point sync_cells is exactly the changed inputs in data order.
        // Rich-only sync coordinates must not schedule a recalculation.
        let recalc = if precision_as_displayed && !styles.is_empty() {
            RecalcScope::Full
        } else if !sync_cells.is_empty() {
            RecalcScope::Cells(sync_cells.clone())
        } else {
            RecalcScope::None
        };
        append_stripped_rich_sync_coords(&rich, &mut sync_cells);

        let mut touched_sheets = Vec::new();
        for sheet in deltas.iter().map(|d| d.sheet).chain(rich.iter().map(|r| r.sheet)) {
            if touched_sheets.last() != Some(&sheet) {
                touched_sheets.push(sheet);
            }
        }
        touched_sheets.sort_unstable();
        touched_sheets.dedup();
        let has_changes = !deltas.is_empty() || !rich.is_empty();

        let changes = TxChangeSet {
            data,
            styles,
            meta: TxMetaChanges {
                sheet_meta: Vec::new(),
                rich: rich.clone(),
                overwritten_spills: overwritten_spills.clone(),
                defined_names_changed: false,
                retired_spills: Vec::new(),
            },
        };
        let collab_sync = TxCollabSync {
            cells: sync_cells,
            styles: sync_styles,
            meta: Vec::new(),
            rich: rich.clone(),
            overwritten_spills: overwritten_spills.clone(),
        };

        // Most edits have identical revision and replay order. Keep one buffer,
        // copying only for reordered spill replay or a later partial undo.
        // The capture buffer can hold an entire selection even when all but a
        // few edits are no-ops. Do not charge unused slots to the undo budget.
        let mut deltas = deltas;
        deltas.shrink_to_fit();
        let deltas = Arc::new(deltas);
        let mut history_deltas = Arc::clone(&deltas);
        if !overwritten_spills.is_empty() && deltas.iter().any(|d| d.dynamic == Some((true, false))) {
            // Replay real tail writes before retiring their anchor. Retiring it first
            // would erase the cache against which redo checks spill ownership.
            // Undo visits this order in reverse. Keep audit and wire order unchanged.
            Arc::make_mut(&mut history_deltas).sort_by_key(|d| d.dynamic == Some((true, false)));
        }
        Self {
            label: label.into(),
            focus,
            delta: TxDelta::CellBatch {
                deltas: history_deltas,
                sheet_ids,
                rich,
                overwritten_spills,
                inherited_before: Vec::new(),
                vm: Vec::new(),
                arrays: Vec::new(),
            },
            changes,
            collab_sync,
            effects: TxEffects {
                recalc,
                invalidate_deps: false,
                invalidate_render_caches: has_changes,
                coord_changed: false,
                structural: false,
                detached_sources: false,
                revision_deltas: deltas,
                touched_sheets,
                new_focus: None,
                external_ref_changes: Vec::new(),
            },
            delivery: TxDeliveryState::LocalCommitted,
            by_site: 0,
        }
    }

    /// Wrap a pre-built sheet/workbook [`MetaEdit`] as a unified [`TxCommit`].
    pub fn from_meta(
        label: impl Into<String>,
        focus: (usize, u32, u32),
        edit: MetaEdit,
    ) -> Self {
        let recalc = if edit.names.is_some() || edit.filter.is_some() {
            RecalcScope::Full
        } else if !edit.rich.is_empty() {
            RecalcScope::Cells(
                edit.rich
                    .iter()
                    .map(|(pos, ..)| (edit.sheet, pos.0, pos.1))
                    .collect(),
            )
        } else {
            RecalcScope::None
        };
        let invalidate_deps = edit.names.is_some();
        let invalidate_render_caches = !edit.is_empty();
        let touched_sheets = if edit.is_empty() {
            Vec::new()
        } else {
            vec![edit.sheet]
        };
        let rich_changes: Vec<CellRichDelta> = edit
            .rich
            .iter()
            .map(|((r, c), before_cell, after_cell, before_runs, after_runs)| CellRichDelta {
                sheet: edit.sheet,
                row: *r,
                col: *c,
                before_cell: before_cell.clone(),
                after_cell: after_cell.clone(),
                before_runs: before_runs.clone(),
                after_runs: after_runs.clone(),
            })
            .collect();
        let defined_names_changed = edit.names.is_some();
        let changes = TxChangeSet {
            data: Vec::new(),
            styles: Vec::new(),
            meta: TxMetaChanges {
                sheet_meta: Vec::new(),
                rich: rich_changes.clone(),
                overwritten_spills: Vec::new(),
                defined_names_changed,
                retired_spills: Vec::new(),
            },
        };
        let mut sync_cells = Vec::new();
        append_stripped_rich_sync_coords(&rich_changes, &mut sync_cells);
        let collab_sync = TxCollabSync {
            cells: sync_cells,
            rich: rich_changes,
            ..TxCollabSync::default()
        };
        Self {
            label: label.into(),
            focus,
            delta: TxDelta::Meta(Box::new(edit)),
            changes,
            collab_sync,
            effects: TxEffects {
                recalc,
                invalidate_deps,
                invalidate_render_caches,
                coord_changed: false,
                structural: false,
                detached_sources: false,
                revision_deltas: Default::default(),
                touched_sheets,
                new_focus: None,
                external_ref_changes: Vec::new(),
            },
            delivery: TxDeliveryState::LocalCommitted,
            by_site: 0,
        }
    }

    /// Wrap a pre-built [`ChartUndoEdit`] as a unified [`TxCommit`].
    pub fn from_chart(
        label: impl Into<String>,
        focus: (usize, u32, u32),
        edit: ChartUndoEdit,
    ) -> Self {
        let sheet = edit.sheet;
        Self {
            label: label.into(),
            focus,
            delta: TxDelta::Chart(Box::new(edit)),
            changes: TxChangeSet::default(),
            collab_sync: TxCollabSync::default(),
            effects: TxEffects {
                recalc: RecalcScope::None,
                invalidate_deps: false,
                invalidate_render_caches: true,
                coord_changed: false,
                structural: false,
                detached_sources: false,
                revision_deltas: Default::default(),
                touched_sheets: vec![sheet],
                new_focus: None,
                external_ref_changes: Vec::new(),
            },
            delivery: TxDeliveryState::LocalCommitted,
            by_site: 0,
        }
    }

    /// Wrap a pre-applied [`CanvasUndoEdit`] as a unified [`TxCommit`].
    pub fn from_canvas(
        label: impl Into<String>,
        focus: (usize, u32, u32),
        edit: CanvasUndoEdit,
    ) -> Self {
        let sheet = edit.sheet;
        Self {
            label: label.into(),
            focus,
            delta: TxDelta::Canvas(Box::new(edit)),
            changes: TxChangeSet::default(),
            collab_sync: TxCollabSync::default(),
            effects: TxEffects {
                recalc: RecalcScope::None,
                invalidate_deps: false,
                invalidate_render_caches: true,
                coord_changed: false,
                structural: false,
                detached_sources: false,
                revision_deltas: Default::default(),
                touched_sheets: vec![sheet],
                new_focus: None,
                external_ref_changes: Vec::new(),
            },
            delivery: TxDeliveryState::LocalCommitted,
            by_site: 0,
        }
    }

    /// Wrap a pre-built [`PivotUndoEdit`] as a unified [`TxCommit`].
    pub fn from_pivot(
        label: impl Into<String>,
        focus: (usize, u32, u32),
        edit: PivotUndoEdit,
    ) -> Self {
        let has_inserted_sheet = !edit.inserted_sheets.is_empty();
        let (data, styles, sync_cells, sync_styles) = classify_cell_deltas(&edit.deltas, &[]);
        let mut touched_cells: Vec<(usize, u32, u32)> = edit
            .deltas
            .iter()
            .map(|d| (d.sheet, d.row, d.col))
            .collect();
        if !has_inserted_sheet {
            // GETPIVOTDATA watches the previous output. New items may add cells
            // exclusively outside that footprint, or leave every displayed value unchanged.
            // Include changed/added/removed pivots across ALL target sheets so cross-sheet
            // moves also refresh formulas watching either the old or new pivot footprint.
            let mut push_anchor = |p: &crate::pivot_engine::PivotTableModel| {
                touched_cells.push((p.target_sheet, p.anchor.0, p.anchor.1));
                if (p.rect.0, p.rect.1) != p.anchor {
                    touched_cells.push((p.target_sheet, p.rect.0, p.rect.1));
                }
            };
            for p in &edit.pivots_before {
                if p.target_sheet == edit.target_sheet
                    || !edit.pivots_after.iter().any(|q| q == p)
                {
                    push_anchor(p);
                }
            }
            for p in &edit.pivots_after {
                if p.target_sheet == edit.target_sheet
                    || !edit.pivots_before.iter().any(|q| q == p)
                {
                    push_anchor(p);
                }
            }
            touched_cells.sort_unstable();
            touched_cells.dedup();
        }
        let changed_names = edit.relocation.as_ref().is_some_and(|m| m.references.names_changed());
        let recalc = if has_inserted_sheet || changed_names {
            RecalcScope::Full
        } else if !touched_cells.is_empty() {
            RecalcScope::Cells(touched_cells)
        } else {
            RecalcScope::None
        };
        let mut touched_sheets: Vec<_> = edit.deltas.iter().map(|d| d.sheet).collect();
        touched_sheets.push(edit.target_sheet);
        touched_sheets.extend(edit.inserted_sheets.iter().map(|(index, _)| *index));
        touched_sheets.sort_unstable();
        touched_sheets.dedup();
        let changes = TxChangeSet {
            data,
            styles,
            meta: TxMetaChanges {
                defined_names_changed: changed_names,
                ..TxMetaChanges::default()
            },
        };
        let collab_sync = TxCollabSync {
            cells: sync_cells,
            styles: sync_styles,
            ..TxCollabSync::default()
        };
        Self {
            label: label.into(),
            focus,
            delta: TxDelta::Pivot(Box::new(edit)),
            changes,
            collab_sync,
            effects: TxEffects {
                recalc,
                invalidate_deps: has_inserted_sheet || changed_names,
                invalidate_render_caches: true,
                coord_changed: has_inserted_sheet,
                structural: has_inserted_sheet,
                detached_sources: false,
                revision_deltas: Default::default(),
                touched_sheets,
                new_focus: None,
                external_ref_changes: Vec::new(),
            },
            delivery: TxDeliveryState::LocalCommitted,
            by_site: 0,
        }
    }

    /// Wrap pre-captured structural before/after snapshots as a unified [`TxCommit`].
    pub fn from_structure(
        label: impl Into<String>,
        focus: (usize, u32, u32),
        before: StructureSnapshot,
        after: StructureSnapshot,
        effects: TxEffects,
    ) -> Self {
        let history = StructureHistory::record(before, after);
        Self {
            label: label.into(),
            focus,
            delta: TxDelta::Structure(history),
            changes: TxChangeSet::default(),
            collab_sync: TxCollabSync::default(),
            effects,
            delivery: TxDeliveryState::LocalCommitted,
            by_site: 0,
        }
    }

    /// Override post-commit [`TxEffects`] on a [`TxCommit`].
    pub fn with_effects(mut self, effects: TxEffects) -> Self {
        self.effects = effects;
        self
    }

    /// Attach authoritative collaborative sheet metadata sync items to both
    /// `changes.meta.sheet_meta` and `collab_sync.meta` (respecting `delivery` so
    /// [`TxDeliveryState::RemoteApplied`] never queues outbound sync payloads).
    pub fn with_meta_sync(mut self, sync_kinds: Vec<(usize, crate::sync::SheetMetaKind)>) -> Self {
        self.changes.meta.sheet_meta = sync_kinds.clone();
        if self.delivery.allows_outbound_sync() {
            self.collab_sync.meta = sync_kinds;
        }
        self
    }

    /// Set the explicit delivery lifecycle state of this commit.
    pub fn with_delivery(mut self, delivery: TxDeliveryState) -> Self {
        self.delivery = delivery;
        if delivery.is_remote_applied() {
            self.collab_sync = TxCollabSync::default();
        }
        self
    }

    /// Promote a [`TxDeliveryState::LocalCommitted`] commit to [`TxDeliveryState::HostConfirmed`].
    pub fn mark_host_confirmed(&mut self) {
        if self.delivery == TxDeliveryState::LocalCommitted {
            self.delivery = TxDeliveryState::HostConfirmed;
        }
    }

    /// Builder form of [`Self::mark_host_confirmed`].
    pub fn into_host_confirmed(mut self) -> Self {
        self.mark_host_confirmed();
        self
    }

    /// Returns `true` when this commit produced no actual data, style, metadata, or undoable change.
    pub fn is_noop(&self) -> bool {
        self.delta.is_empty()
            && self.changes.is_empty()
            && self.collab_sync.is_empty()
            && !self.effects.structural
    }

    /// Returns `true` when this commit should be pushed onto the local user's [`UndoStack`].
    ///
    /// No-op commits and [`TxDeliveryState::RemoteApplied`] commits must never create local undo entries.
    pub fn should_record_undo(&self) -> bool {
        !self.delta.is_empty() && self.delivery.allows_local_undo()
    }

    /// Returns `true` when this commit carries non-empty outbound collaborative sync payloads.
    pub fn should_broadcast(&self) -> bool {
        !self.collab_sync.is_empty() && self.delivery.allows_outbound_sync()
    }

    /// Returns `true` when this commit carries wire-transmitted collaboration payloads
    /// and is in a delivery state that permits outbound synchronization.
    pub fn has_wire_sync(&self) -> bool {
        self.should_broadcast() && self.collab_sync.has_wire_payload()
    }

    /// Returns the cell coordinates scheduled for incremental recalculation (if any).
    pub fn recalc_cells(&self) -> Vec<(usize, u32, u32)> {
        match &self.effects.recalc {
            RecalcScope::Cells(keys) => keys.clone(),
            RecalcScope::None | RecalcScope::Full => Vec::new(),
        }
    }

    /// Materialize a portable [`TxCollabPayload`] directly from `self.collab_sync` and `wb`
    /// without consulting `self.effects.recalc`.
    pub fn build_collab_payload(&self, wb: &Workbook) -> TxCollabPayload {
        if !self.should_broadcast() {
            return TxCollabPayload::default();
        }
        let cells = self
            .collab_sync
            .cells
            .iter()
            .filter_map(|&(si, r, c)| {
                let sh = wb.sheets.get(si)?;
                let cell = if sh.spilled.contains(&CellRef::new(r, c)) {
                    Cell::default()
                } else {
                    sh.get(r, c).map(|v| v.into_owned()).unwrap_or_default()
                };
                Some((si, r, c, cell))
            })
            .collect();
        let styles = self
            .collab_sync
            .styles
            .iter()
            .map(|item| {
                let st = wb.styles.get(item.style_id).clone();
                (item.sheet, item.row, item.col, st)
            })
            .collect();
        let rich = self
            .collab_sync
            .rich
            .iter()
            .map(|rd| (rd.sheet, rd.row, rd.col, rd.after_runs.clone()))
            .collect();
        TxCollabPayload {
            cells,
            styles,
            meta: self.collab_sync.meta.clone(),
            rich,
        }
    }

    /// Roll back an unconfirmed [`TxDeliveryState::LocalCommitted`] transaction against `wb`
    /// (for example when rejected by collaborative lock/conflict before host confirmation)
    /// without ever recording an entry in the caller's confirmed [`UndoStack`].
    ///
    /// Returns `true` if rollback succeeded cleanly (or if the commit was a no-op).
    /// Returns `false` if this commit is already [`TxDeliveryState::HostConfirmed`] or
    /// [`TxDeliveryState::RemoteApplied`], or if any delta could not be reverted cleanly.
    pub fn rollback_unconfirmed(self, wb: &mut Workbook) -> bool {
        if self.delivery != TxDeliveryState::LocalCommitted {
            return false;
        }
        if self.delta.is_empty() {
            return true;
        }
        let mut scratch = crate::undo::UndoStack::new();
        if scratch.push_tx(self) == 0 {
            return true;
        }
        scratch
            .undo_workbook_unchecked(wb)
            .is_some_and(|applied| applied.skipped == 0)
    }
}

fn replace_sheet_rules(
    sh: &mut Sheet,
    cf: Option<crate::cf::CfSheet>,
    dv: Option<Vec<crate::dv::DataValidation>>,
) -> (
    Option<crate::cf::CfSheet>,
    Option<Vec<crate::dv::DataValidation>>,
) {
    let old_cf = cf.filter(|after| sh.cf != *after).map(|after| {
        sh.cf_dirty = true;
        sh.bump_display_style_revision();
        std::mem::replace(&mut sh.cf, after)
    });
    let old_dv = dv.filter(|after| sh.dv != *after).map(|after| {
        sh.dv_dirty = true;
        std::mem::replace(&mut sh.dv, after)
    });
    (old_cf, old_dv)
}

pub(crate) fn install_comments(
    sh: &mut Sheet,
    notes: impl IntoIterator<Item = ((u32, u32), Option<crate::notes::Note>)>,
    threads: impl IntoIterator<Item = ((u32, u32), Option<crate::notes::ThreadedComment>)>,
) {
    let mut notes_changed = false;
    for ((r, c), note_opt) in notes {
        let cref = CellRef::new(r, c);
        if sh.notes.get(&cref) != note_opt.as_ref() {
            match note_opt {
                Some(mut n) => {
                    n.r = r;
                    n.c = c;
                    sh.notes.insert(cref, n);
                }
                None => {
                    sh.notes.remove(&cref);
                }
            }
            notes_changed = true;
        }
    }
    if notes_changed {
        sh.notes_dirty = true;
        sh.bump_display_style_revision();
    }
    let mut threads_changed = false;
    for ((r, c), thread_opt) in threads {
        let cref = CellRef::new(r, c);
        if sh.threads.get(&cref) != thread_opt.as_ref() {
            match thread_opt {
                Some(mut t) => {
                    t.r = r;
                    t.c = c;
                    sh.threads.insert(cref, t);
                }
                None => {
                    sh.threads.remove(&cref);
                }
            }
            threads_changed = true;
        }
    }
    if threads_changed {
        sh.threads_dirty = true;
        sh.bump_display_style_revision();
    }
}

impl Workbook {
    /// Display precision can change a literal when only its format was edited.
    /// Settle it before history, audit and collaboration take their after-state.
    pub fn normalize_displayed_delta_inputs(&mut self, deltas: &mut [CellDelta]) -> bool {
        if !self.precision_as_displayed {
            return false;
        }
        let mut changed = false;
        for d in deltas {
            if d.before_style == d.after_style
                || self.styles.get(d.before_style).format == self.styles.get(d.after_style).format
            {
                continue;
            }
            changed = true;
            if d.after.formula.is_none()
                && matches!(d.after.value, crate::Value::Number(_))
                && let Some(n) = crate::formula::normalize_displayed_input_at(
                    self, d.sheet, d.row, d.col,
                )
            {
                d.after.value = crate::Value::Number(n);
            }
        }
        changed
    }

    /// Settle actual arithmetic-paste destinations before creating an undo
    /// entry or a conditional room patch. Omit skipped operands and preserve
    /// the distinction between numbers and projections of an array.
    pub fn normalize_displayed_paste_inputs(&mut self, si: usize, keys: &[(u32, u32)]) {
        if !self.precision_as_displayed { return; }
        let sheet = &mut self.sheets[si];
        for &(r, c) in keys {
            crate::formula::normalize_displayed_literal(sheet, &self.styles, r, c);
        }
    }

    /// Settle a bounded style-only projection against the original sheet.
    /// The old and new style IDs use this workbook's shared style table.
    /// Never walk unrelated cells or turn a cached formula result into input.
    pub fn normalize_displayed_format_targets(
        &mut self,
        si: usize,
        before: &Sheet,
        targets: impl IntoIterator<Item = (u32, u32)>,
    ) {
        if !self.precision_as_displayed
            || before.display_style_revision() == self.sheet(si).display_style_revision()
        {
            return;
        }
        let sh = &mut self.sheets[si];
        for (r, c) in targets {
            let previous = before.style_of(r, c);
            let next = sh.style_of(r, c);
            if previous != next && self.styles.get(previous).format != self.styles.get(next).format {
                crate::formula::normalize_displayed_literal(sh, &self.styles, r, c);
            }
        }
    }

    /// Settle inherited formats for a sheet snapshot before recording its diff.
    pub fn normalize_displayed_sheet_formats(&mut self, si: usize, before: &crate::Sheet) -> bool {
        if !self.precision_as_displayed
            || before.display_style_revision() == self.sheet(si).display_style_revision()
        {
            return false;
        }
        crate::formula::normalize_displayed_style_changes(self, si, before);
        true
    }

    /// Install only the note/thread pairs accepted by the ordered metadata
    /// channel. The caller commits this exact delta to history.
    pub fn apply_accepted_comments(&mut self, edit: &MetaEdit) {
        install_comments(
            &mut self.sheets[edit.sheet],
            edit.notes.iter().map(|(pos, _, new)| (*pos, new.clone())),
            edit.threads.iter().map(|(pos, _, new)| (*pos, new.clone())),
        );
    }

    /// Apply the projected ordered rule lists together. None leaves a rule
    /// family untouched. Do not dirty an unchanged replacement.
    pub fn replace_rule_sets(
        &mut self,
        sheet: usize,
        cf: Option<crate::cf::CfSheet>,
        dv: Option<Vec<crate::dv::DataValidation>>,
    ) -> MetaEdit {
        let sh = &mut self.sheets[sheet];
        let (cf, dv) = replace_sheet_rules(sh, cf, dv);
        MetaEdit {
            sheet,
            cf: cf.map(|before| (before, sh.cf.clone())),
            dv: dv.map(|before| (before, sh.dv.clone())),
            ..Default::default()
        }
    }

    /// Apply an approved array registration to its exact sheet. A validation
    /// preview can include the staged format here. The normal transaction
    /// records and applies its styles together with the other style updates.
    pub fn apply_cse_entry(
        &mut self,
        plan: &crate::undo::ArrayEdit,
        area: crate::transfer::Rect,
        cell: Cell,
        style: Option<((u32, u32), u16)>,
    ) {
        let sheet = &mut self.sheets[plan.sheet];
        plan.write_cse(sheet, area, cell);
        if let Some(((r, c), id)) = style {
            sheet.set_style(r, c, id);
        }
    }

    /// Install a preflighted array plan after the cell writes and before the
    /// transaction takes its final history and collaboration snapshots.
    pub fn apply_array_edits(&mut self, edits: &[crate::undo::ArrayEdit]) {
        for edit in edits {
            edit.install(self.sheet_mut(edit.sheet));
        }
    }

    /// Apply attributes stored outside Cell only after the destination inputs are in place.
    pub fn apply_copy_bindings(
        &mut self,
        plan: &crate::transfer::CellTransferPlan,
        runs: Option<&crate::transfer::CopiedRuns>,
        images: &crate::transfer::NativePlacement,
    ) {
        if let Some(runs) = runs {
            plan.apply_copied_runs(self, runs);
        }
        images.install(self.sheet_mut(plan.dst_sheet));
    }

    pub fn apply_copied_results(&mut self, sheet: usize, groups: &crate::transfer::PasteSpills) {
        if !groups.is_empty() {
            groups.bind_written_results(self.sheet_mut(sheet));
        }
    }

    pub fn restore_paste_results(&mut self, sheet: usize, original: &crate::undo::PasteResults) {
        original.restore_option_results(sheet, self.sheet_mut(sheet));
    }

    pub fn apply_array_move(
        &mut self,
        destination: usize,
        before: &Sheet,
        source: crate::transfer::Rect,
        origin: (u32, u32),
    ) {
        crate::undo::ArrayEdit::move_cached_results(
            before, self.sheet_mut(destination), source, origin,
        );
    }

    /// Apply final DISPIMG writes through the ordinary multi-sheet transaction,
    /// retaining only newly introduced assets for the corresponding undo entry.
    pub fn apply_cell_image_batches(
        &mut self,
        batches: Vec<CellBatchIntent>,
        images: crate::cell_images::Assets,
        focus: (usize, u32, u32),
    ) -> Result<(TxCommit, crate::cell_images::Assets), TxError> {
        self.apply_cell_image_batches_with_label(
            batches,
            images,
            "AI Python 插入单元格图片",
            focus,
        )
    }

    /// Apply final DISPIMG writes through the ordinary multi-sheet transaction with an
    /// explicit user-facing undo label, retaining only newly introduced assets.
    pub fn apply_cell_image_batches_with_label(
        &mut self,
        batches: Vec<CellBatchIntent>,
        images: crate::cell_images::Assets,
        label: impl Into<String>,
        focus: (usize, u32, u32),
    ) -> Result<(TxCommit, crate::cell_images::Assets), TxError> {
        if images.iter().any(|(id, asset)| self.cell_images.get(id).is_some_and(|live| live.data != asset.data)) {
            return Err(TxError::WriteBlocked);
        }
        let commit = WorkbookTx::execute_cell_batches(
            self, batches, label.into(), focus,
        )?;
        let mut added = crate::cell_images::Assets::new();
        if !commit.is_noop() {
            for (id, asset) in images {
                if self.cell_image_catalog.contains(&id) && self.cell_images.contains_key(&id) {
                    continue;
                }
                self.retired_cell_images.remove(&id);
                self.cell_images.insert(id.clone(), asset.clone());
                if self.cell_image_catalog.insert(id.clone()) {
                    added.insert(id, asset);
                }
            }
        }
        Ok((commit, added))
    }

    /// Build the same edit on a private draft. Widths belong to the conditional
    /// paste receipt and the live workbook remains untouched until acceptance.
    pub fn prepare_cell_image_paste(
        &self,
        batches: Vec<CellBatchIntent>,
        images: crate::cell_images::Assets,
        destination: usize,
        styles: crate::style::StyleTable,
        widths: &std::collections::BTreeMap<usize, std::collections::BTreeMap<u32, f32>>,
    ) -> Result<crate::cell_shift_patch::ConditionalPastePatch, TxError> {
        if destination >= self.sheets.len() { return Err(TxError::InvalidSheet); }
        let mut draft = self.clone();
        draft.styles = styles;
        let (_, added) = draft.apply_cell_image_batches(batches, images, (destination, 0, 0))?;
        for (&si, cols) in widths {
            let sheet = draft.sheets.get_mut(si).ok_or(TxError::InvalidSheet)?;
            if cols.iter().any(|(&c, &w)| c >= crate::sync::MAX_COLS || !w.is_finite() || w <= 0.) {
                return Err(TxError::InvalidCellCoord);
            }
            sheet.cols.set_many(cols.iter().map(|(&c, &w)| (c, w)));
        }
        let patch = crate::cell_shift_patch::ConditionalPastePatch::between(
            self, &draft, destination, false, false,
        ).ok_or(TxError::CollabRejected)?;
        let keys: std::collections::BTreeSet<_> = patch.image_assets().map(|(key, _)| key).collect();
        if added.keys().any(|id| !keys.contains(id)) {
            return Err(TxError::CollabRejected);
        }
        Ok(patch)
    }

    /// Apply pre-accepted remote sort operations and palette-deduplicated styles onto
    /// `self.sheets[sheet]` using parallel columnar slab installation (`Store::install_gathered_columns`)
    /// and batch style page installation (`CellStyles::install_col_pages`).
    ///
    /// Produces bit-for-bit identical cell values, formulas, styles, `cleared`, `style_edits`,
    /// revision sample, and dirty flags as cell-by-cell `Sheet::set` + `Sheet::set_style` replay.
    pub fn apply_remote_sort_batch(
        &mut self,
        sheet: usize,
        ops: &[Arc<crate::sync::Op>],
        style_palette: &[Arc<crate::style::CellStyle>],
        style_entries: &[(u32, u32, u32)],
        max_sample: usize,
        max_seeds: usize,
    ) -> (usize, Vec<crate::revision::Change>, Vec<(usize, u32, u32)>) {
        use crate::sort_filter::data_pool;
        use crate::store::{
            ColSlab, GatheredColumn, GatheredSlab, MixedSlab, NumberSlab, PAGE_ROWS, StyleColumn,
            ValueSlab,
        };
        use crate::sync::{MAX_COLS, MAX_ROWS, ValueWire};
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

        if sheet >= self.sheets.len() {
            return (0, Vec::new(), Vec::new());
        }

        let sh = &mut self.sheets[sheet];
        let mut changes = 0usize;
        let mut sample = Vec::with_capacity(max_sample.min(ops.len()));
        let mut seeds = Vec::with_capacity(max_seeds.min(ops.len()));

        let use_columnar_cells = ops.len() > 256
            && sh.declared_dynamic_formulas.is_empty()
            && sh.spilled.is_empty()
            && sh.rich.is_empty();

        if !use_columnar_cells {
            for op in ops {
                let cell = Cell {
                    value: (&op.value).into(),
                    formula: op.formula.clone(),
                };
                if sh.is_redundant_spill_clear(op.row, op.col, &cell) {
                    continue;
                }
                if sample.len() < max_sample {
                    let old = sh
                        .get(op.row, op.col)
                        .map(|c| c.into_owned())
                        .unwrap_or_default();
                    sample.push(crate::revision::Change {
                        r: op.row,
                        c: op.col,
                        before: crate::revision::Snap::from_cell(&old),
                        after: crate::revision::Snap::from_cell(&cell),
                        before_style: None,
                        after_style: None,
                    });
                }
                sh.set(op.row, op.col, cell);
                if changes < max_seeds {
                    seeds.push((sheet, op.row, op.col));
                }
                changes += 1;
            }
        } else {
            // Single pass over `ops`: gather revision sample, recalc seeds, row bounds, and
            // per-column buckets with inline monotonic-row tracking (avoids 2 extra full scans
            // over `ops` and avoids scanning sorted columns with `windows(2)`).
            let mut sample_seen: std::collections::HashMap<(u32, u32), usize> =
                std::collections::HashMap::new();
            let mut min_row = u32::MAX;
            let mut max_row = 0u32;
            let mut valid_count = 0usize;
            const DIRECT_COLS: usize = 1_024;
            let mut direct_slot = [u16::MAX; DIRECT_COLS];
            let mut col_buckets: Vec<(u32, Vec<(u32, usize)>, u32, bool)> = Vec::new();
            let mut high_cols: std::collections::BTreeMap<u32, usize> =
                std::collections::BTreeMap::new();
            let init_cap = if ops.len() >= 8_192 { 256 } else { 0 };

            for (idx, op) in ops.iter().enumerate() {
                if sample.len() < max_sample {
                    let cell = Cell {
                        value: (&op.value).into(),
                        formula: op.formula.clone(),
                    };
                    let before = if let Some(&prev_idx) = sample_seen.get(&(op.row, op.col)) {
                        sample[prev_idx].after.clone()
                    } else {
                        let old = sh
                            .get(op.row, op.col)
                            .map(|c| c.into_owned())
                            .unwrap_or_default();
                        crate::revision::Snap::from_cell(&old)
                    };
                    let after = crate::revision::Snap::from_cell(&cell);
                    let sidx = sample.len();
                    sample.push(crate::revision::Change {
                        r: op.row,
                        c: op.col,
                        before,
                        after,
                        before_style: None,
                        after_style: None,
                    });
                    if op.row < MAX_ROWS && op.col < MAX_COLS {
                        sample_seen.insert((op.row, op.col), sidx);
                    }
                }
                if changes < max_seeds {
                    seeds.push((sheet, op.row, op.col));
                }
                changes += 1;

                if op.row < MAX_ROWS && op.col < MAX_COLS {
                    min_row = min_row.min(op.row);
                    max_row = max_row.max(op.row);
                    valid_count += 1;
                    let c = op.col as usize;
                    let slot = if c < DIRECT_COLS {
                        let existing = direct_slot[c];
                        if existing != u16::MAX {
                            existing as usize
                        } else {
                            let s = col_buckets.len();
                            direct_slot[c] = s as u16;
                            col_buckets.push((op.col, Vec::with_capacity(init_cap), 0, true));
                            s
                        }
                    } else {
                        *high_cols.entry(op.col).or_insert_with(|| {
                            let s = col_buckets.len();
                            col_buckets.push((op.col, Vec::with_capacity(init_cap), 0, true));
                            s
                        })
                    };
                    let bucket = &mut col_buckets[slot];
                    if op.row < bucket.2 {
                        bucket.3 = false;
                    }
                    bucket.2 = op.row;
                    bucket.1.push((op.row, idx));
                }
            }

            if valid_count > 0 {
                col_buckets.sort_unstable_by_key(|b| b.0);
                for (_, entries, _, is_sorted) in &mut col_buckets {
                    if !*is_sorted {
                        entries.sort_by_key(|&(r, _)| r);
                    }
                }

                let p_lo = min_row / PAGE_ROWS;
                let p_hi = max_row / PAGE_ROWS;
                let n_pages = (p_hi - p_lo + 1) as usize;
                let had_cleared = !sh.cleared.is_empty();
                let store_ref = sh.cells();

                let build_col = |col: u32, entries: &[(u32, usize)]| -> (GatheredColumn, bool) {
                    let mut slabs: Vec<Option<GatheredSlab>> = Vec::with_capacity(n_pages);
                    let mut vacated_masks: Vec<(u32, [u64; 4])> = Vec::new();
                    let mut occupied_masks: Vec<(u32, [u64; 4])> = Vec::new();
                    let mut len_delta: isize = 0;
                    let mut has_formula = false;
                    let mut has_qual_formula = false;
                    let mut formula_changed = false;
                    let mut cur = 0usize;

                    for page_idx in 0..n_pages {
                        let pi = p_lo + page_idx as u32;
                        let start = cur;
                        while cur < entries.len() && entries[cur].0 / PAGE_ROWS == pi {
                            cur += 1;
                        }
                        let page_ops = &entries[start..cur];
                        let old_arc = store_ref.page(pi).and_then(|p| p.get_col(col));

                        if page_ops.is_empty() {
                            if let Some(arc) = old_arc {
                                if let ColSlab::Mixed(m) = arc.as_ref()
                                    && m.has_formulas()
                                {
                                    has_formula = true;
                                    if !has_qual_formula {
                                        m.for_each_view(|_, v| {
                                            if v.formula_ref().is_some_and(|fr| fr.contains_bang()) {
                                                has_qual_formula = true;
                                            }
                                        });
                                    }
                                }
                                slabs.push(Some(GatheredSlab {
                                    cells: arc.clone(),
                                    row_mask: arc.row_mask(),
                                }));
                            } else {
                                slabs.push(None);
                            }
                            continue;
                        }

                        let old_slab = old_arc.map(Arc::as_ref);
                        let old_mask = old_slab.map_or([0u64; 4], ColSlab::row_mask);
                        let old_count = old_slab.map_or(0, ColSlab::occupied_count) as isize;
                        let old_has_formulas =
                            matches!(old_slab, Some(ColSlab::Mixed(m)) if m.has_formulas());

                        let mut touched_mask = [0u64; 4];
                        let mut present_now = old_mask;
                        let mut vac_mask = [0u64; 4];
                        let mut occ_mask = [0u64; 4];
                        let mut incoming_has_formula = false;
                        let mut incoming_all_num_or_blank = true;

                        for &(row, op_idx) in page_ops {
                            let r_off = (row % PAGE_ROWS) as usize;
                            let w = r_off / 64;
                            let bit = 1u64 << (r_off % 64);
                            let duplicate_in_page = (touched_mask[w] & bit) != 0;
                            touched_mask[w] |= bit;
                            let op = &ops[op_idx];
                            let is_blank =
                                matches!(op.value, ValueWire::Empty) && op.formula.is_none();
                            if is_blank {
                                if (present_now[w] & bit) != 0 {
                                    present_now[w] &= !bit;
                                    vac_mask[w] |= bit;
                                    occ_mask[w] &= !bit;
                                }
                                if !formula_changed
                                    && ((duplicate_in_page && (incoming_has_formula || old_has_formulas))
                                        || (old_has_formulas
                                            && old_slab
                                                .and_then(|s| s.formula_of(r_off as u32))
                                                .is_some()))
                                {
                                    formula_changed = true;
                                }
                            } else {
                                present_now[w] |= bit;
                                occ_mask[w] |= bit;
                                vac_mask[w] &= !bit;
                                if let Some(ref f) = op.formula {
                                    incoming_has_formula = true;
                                    incoming_all_num_or_blank = false;
                                    if !formula_changed
                                        && (duplicate_in_page
                                            || old_slab.and_then(|s| s.formula_of(r_off as u32))
                                                != Some(f.as_ref()))
                                    {
                                        formula_changed = true;
                                    }
                                } else {
                                    if !matches!(op.value, ValueWire::Number(_)) {
                                        incoming_all_num_or_blank = false;
                                    }
                                    if !formula_changed
                                        && ((duplicate_in_page
                                            && (incoming_has_formula || old_has_formulas))
                                            || (old_has_formulas
                                                && old_slab
                                                    .and_then(|s| s.formula_of(r_off as u32))
                                                    .is_some()))
                                    {
                                        formula_changed = true;
                                    }
                                }
                            }
                        }

                        if vac_mask != [0; 4] {
                            vacated_masks.push((pi, vac_mask));
                        }
                        if had_cleared && occ_mask != [0; 4] {
                            occupied_masks.push((pi, occ_mask));
                        }

                        if present_now == [0; 4] {
                            len_delta -= old_count;
                            slabs.push(None);
                            continue;
                        }

                        let mut last_len = 0usize;
                        for w in (0..4).rev() {
                            if present_now[w] != 0 {
                                last_len = w * 64 + (64 - present_now[w].leading_zeros() as usize);
                                break;
                            }
                        }
                        let new_count: isize =
                            present_now.iter().map(|w| w.count_ones() as isize).sum();
                        len_delta += new_count - old_count;

                        let surviving_mask = [
                            old_mask[0] & !touched_mask[0],
                            old_mask[1] & !touched_mask[1],
                            old_mask[2] & !touched_mask[2],
                            old_mask[3] & !touched_mask[3],
                        ];
                        let has_surviving = surviving_mask != [0; 4];

                        let surviving_has_formula = has_surviving
                            && old_has_formulas
                            && old_slab.is_some_and(|os| {
                                for w in 0..4 {
                                    let mut bits = surviving_mask[w];
                                    while bits != 0 {
                                        let tz = bits.trailing_zeros() as usize;
                                        bits &= bits - 1;
                                        if os.formula_of((w * 64 + tz) as u32).is_some() {
                                            return true;
                                        }
                                    }
                                }
                                false
                            });

                        let built_slab = if incoming_has_formula || surviving_has_formula {
                            let mut cells = vec![Cell::default(); last_len];
                            if has_surviving
                                && let Some(os) = old_slab
                            {
                                for w in 0..4 {
                                    let mut bits = surviving_mask[w];
                                    while bits != 0 {
                                        let tz = bits.trailing_zeros() as usize;
                                        bits &= bits - 1;
                                        let r = w * 64 + tz;
                                        if r < last_len
                                            && let Some(v) = os.get_view(r as u32)
                                        {
                                            if let Some(f) = v.formula() {
                                                has_formula = true;
                                                if f.contains('!') {
                                                    has_qual_formula = true;
                                                }
                                            }
                                            cells[r] = v.to_cell();
                                        }
                                    }
                                }
                            }
                            for &(row, op_idx) in page_ops {
                                let r = (row % PAGE_ROWS) as usize;
                                let op = &ops[op_idx];
                                if r < last_len {
                                    if let Some(ref f) = op.formula {
                                        has_formula = true;
                                        if f.contains('!') {
                                            has_qual_formula = true;
                                        }
                                    }
                                    cells[r] = Cell {
                                        value: (&op.value).into(),
                                        formula: op.formula.clone(),
                                    };
                                }
                            }
                            ColSlab::Mixed(MixedSlab::from_vec(cells))
                        } else {
                            let surviving_all_num = !has_surviving
                                || old_slab.is_some_and(|os| {
                                    if os.is_numbers() {
                                        return true;
                                    }
                                    for w in 0..4 {
                                        let mut bits = surviving_mask[w];
                                        while bits != 0 {
                                            let tz = bits.trailing_zeros() as usize;
                                            bits &= bits - 1;
                                            if os.get_f64((w * 64 + tz) as u32).is_none() {
                                                return false;
                                            }
                                        }
                                    }
                                    true
                                });

                            if incoming_all_num_or_blank && surviving_all_num {
                                let mut vals = vec![0.0f64; last_len];
                                if has_surviving
                                    && let Some(os) = old_slab
                                {
                                    for w in 0..4 {
                                        let mut bits = surviving_mask[w];
                                        while bits != 0 {
                                            let tz = bits.trailing_zeros() as usize;
                                            bits &= bits - 1;
                                            let r = w * 64 + tz;
                                            if r < last_len
                                                && let Some(n) = os.get_f64(r as u32)
                                            {
                                                vals[r] = n;
                                            }
                                        }
                                    }
                                }
                                for &(row, op_idx) in page_ops {
                                    let r = (row % PAGE_ROWS) as usize;
                                    if r < last_len {
                                        vals[r] = match ops[op_idx].value {
                                            ValueWire::Number(n) => n,
                                            _ => 0.0,
                                        };
                                    }
                                }
                                ColSlab::Numbers(NumberSlab::from_parts(present_now, vals))
                            } else {
                                let mut vals = vec![crate::model::Value::Empty; last_len];
                                if has_surviving
                                    && let Some(os) = old_slab
                                {
                                    for w in 0..4 {
                                        let mut bits = surviving_mask[w];
                                        while bits != 0 {
                                            let tz = bits.trailing_zeros() as usize;
                                            bits &= bits - 1;
                                            let r = w * 64 + tz;
                                            if r < last_len
                                                && let Some(v) = os.value_ref(r as u32)
                                            {
                                                vals[r] = v.into_owned();
                                            }
                                        }
                                    }
                                }
                                for &(row, op_idx) in page_ops {
                                    let r = (row % PAGE_ROWS) as usize;
                                    if r < last_len {
                                        vals[r] = (&ops[op_idx].value).into();
                                    }
                                }
                                ColSlab::Values(ValueSlab::from_vec(vals))
                            }
                        };

                        slabs.push(Some(GatheredSlab {
                            cells: Arc::new(built_slab),
                            row_mask: present_now,
                        }));
                    }

                    (
                        GatheredColumn {
                            col,
                            slabs,
                            len_delta,
                            has_formula,
                            has_qual_formula,
                            vacated_masks,
                            occupied_masks,
                        },
                        formula_changed,
                    )
                };

                let built: Vec<(GatheredColumn, bool)> =
                    if valid_count >= 8_192 && col_buckets.len() >= 2 {
                        let n_threads = data_pool::max_workers().min(col_buckets.len());
                        let slots: Vec<Mutex<Option<(GatheredColumn, bool)>>> =
                            (0..col_buckets.len()).map(|_| Mutex::new(None)).collect();
                        let next_i = AtomicUsize::new(0);
                        data_pool::run_parallel(n_threads, |_| loop {
                            let i = next_i.fetch_add(1, AtomicOrdering::Relaxed);
                            if i >= col_buckets.len() {
                                break;
                            }
                            let (col, ref entries, _, _) = col_buckets[i];
                            let res = build_col(col, entries);
                            *slots[i].lock().unwrap_or_else(|e| e.into_inner()) = Some(res);
                        });
                        slots
                            .into_iter()
                            .map(|m| m.into_inner().unwrap_or_else(|e| e.into_inner()).unwrap())
                            .collect()
                    } else {
                        col_buckets
                            .iter()
                            .map(|(col, entries, _, _)| build_col(*col, entries))
                            .collect()
                    };

                let mut any_formula_changed = false;
                let mut gathered = Vec::with_capacity(built.len());
                for (col_res, f_changed) in built {
                    any_formula_changed |= f_changed;
                    gathered.push(col_res);
                }

                let (cells, cleared) = sh.cells_and_cleared_mut();
                cells.install_gathered_columns(p_lo, p_hi, gathered, cleared);
                if any_formula_changed {
                    sh.bump_formula_revision();
                }
                if !sh.loading {
                    sh.edited = true;
                }
            }
        }

        // Apply styles: resolve palette -> style_id lazily in a single pass directly into
        // `set_style` (small batches) or per-column buckets (large batches, avoiding an
        // intermediate `resolved_styles` Vec and 3 extra scans).
        if !style_entries.is_empty() {
            let mut palette_sids: Vec<Option<u16>> = vec![None; style_palette.len()];
            let styles_table = &mut self.styles;
            let sh = &mut self.sheets[sheet];
            if style_entries.len() <= 256 {
                for &(r, c, pidx) in style_entries {
                    let Some(slot) = palette_sids.get_mut(pidx as usize) else {
                        continue;
                    };
                    let sid = match *slot {
                        Some(id) => id,
                        None => {
                            let id = styles_table.intern((*style_palette[pidx as usize]).clone());
                            *slot = Some(id);
                            id
                        }
                    };
                    sh.set_style(r, c, sid);
                }
            } else {
                const DIRECT_COLS: usize = 1_024;
                let mut direct_slot = [u16::MAX; DIRECT_COLS];
                let mut style_buckets: Vec<(u32, Vec<(u32, u16)>, u32, bool)> = Vec::new();
                let mut high_cols: std::collections::BTreeMap<u32, usize> =
                    std::collections::BTreeMap::new();
                let mut valid_styles = 0usize;
                let init_cap = if style_entries.len() >= 8_192 { 256 } else { 0 };

                for &(r, c, pidx) in style_entries {
                    if r >= MAX_ROWS || c >= MAX_COLS {
                        continue;
                    }
                    let Some(slot) = palette_sids.get_mut(pidx as usize) else {
                        continue;
                    };
                    let sid = match *slot {
                        Some(id) => id,
                        None => {
                            let id = styles_table.intern((*style_palette[pidx as usize]).clone());
                            *slot = Some(id);
                            id
                        }
                    };
                    valid_styles += 1;
                    let cu = c as usize;
                    let bslot = if cu < DIRECT_COLS {
                        let existing = direct_slot[cu];
                        if existing != u16::MAX {
                            existing as usize
                        } else {
                            let s = style_buckets.len();
                            direct_slot[cu] = s as u16;
                            style_buckets.push((c, Vec::with_capacity(init_cap), 0, true));
                            s
                        }
                    } else {
                        *high_cols.entry(c).or_insert_with(|| {
                            let s = style_buckets.len();
                            style_buckets.push((c, Vec::with_capacity(init_cap), 0, true));
                            s
                        })
                    };
                    let bucket = &mut style_buckets[bslot];
                    if r < bucket.2 {
                        bucket.3 = false;
                    }
                    bucket.2 = r;
                    bucket.1.push((r, sid));
                }

                if valid_styles > 0 {
                    style_buckets.sort_unstable_by_key(|b| b.0);
                    for (_, entries, _, is_sorted) in &mut style_buckets {
                        if !*is_sorted {
                            entries.sort_by_key(|&(r, _)| r);
                        }
                    }

                    let styles_ref = &sh.styles;
                    let row_styles_ref = &sh.row_styles;
                    let col_styles_ref = &sh.col_styles;
                    let has_row_styles = !row_styles_ref.is_empty();

                    type StyleColBuild = (
                        u32,
                        u32,
                        Vec<Option<Arc<StyleColumn>>>,
                        Vec<(u32, [u64; 4])>,
                        bool,
                    );

                    let build_style_col = |col: u32, entries: &[(u32, u16)]| -> StyleColBuild {
                        let p_lo = entries[0].0 / PAGE_ROWS;
                        let p_hi = entries[entries.len() - 1].0 / PAGE_ROWS;
                        let n_pages = (p_hi - p_lo + 1) as usize;
                        let has_col_style = col_styles_ref.contains_key(&col);
                        let mut slabs = Vec::with_capacity(n_pages);
                        let mut edits = Vec::new();
                        let mut col_changed = false;
                        let mut cur = 0usize;

                        for page_idx in 0..n_pages {
                            let pi = p_lo + page_idx as u32;
                            let start = cur;
                            while cur < entries.len() && entries[cur].0 / PAGE_ROWS == pi {
                                cur += 1;
                            }
                            let page_entries = &entries[start..cur];
                            let old_sc = styles_ref.page_col(pi, col);
                            if page_entries.is_empty() {
                                slabs.push(old_sc.cloned());
                                continue;
                            }

                            let mut dense = [None::<u16>; PAGE_ROWS as usize];
                            if let Some(osc) = old_sc {
                                if osc.is_uniform() {
                                    dense.fill(osc.get(0).copied());
                                } else {
                                    let mask = osc.row_mask();
                                    for w in 0..4 {
                                        let mut bits = mask[w];
                                        while bits != 0 {
                                            let tz = bits.trailing_zeros() as usize;
                                            bits &= bits - 1;
                                            let r = w * 64 + tz;
                                            dense[r] = osc.get(r as u32).copied();
                                        }
                                    }
                                }
                            }

                            let mut edit_mask = [0u64; 4];
                            let mut page_changed = false;
                            for &(row, sid) in page_entries {
                                let r_off = (row % PAGE_ROWS) as usize;
                                let explicit = (sid != 0
                                    || has_col_style
                                    || (has_row_styles && row_styles_ref.contains_key(&row)))
                                .then_some(sid);
                                if dense[r_off] != explicit {
                                    dense[r_off] = explicit;
                                    edit_mask[r_off / 64] |= 1u64 << (r_off % 64);
                                    page_changed = true;
                                }
                            }

                            if page_changed {
                                col_changed = true;
                                slabs.push(StyleColumn::from_dense(&dense));
                                edits.push((pi, edit_mask));
                            } else {
                                slabs.push(old_sc.cloned());
                            }
                        }

                        (col, p_lo, slabs, edits, col_changed)
                    };

                    let style_results: Vec<StyleColBuild> =
                        if valid_styles >= 4_096 && style_buckets.len() >= 2 {
                            let n_threads = data_pool::max_workers().min(style_buckets.len());
                            let slots: Vec<Mutex<Option<StyleColBuild>>> =
                                (0..style_buckets.len()).map(|_| Mutex::new(None)).collect();
                            let next_i = AtomicUsize::new(0);
                            data_pool::run_parallel(n_threads, |_| loop {
                                let i = next_i.fetch_add(1, AtomicOrdering::Relaxed);
                                if i >= style_buckets.len() {
                                    break;
                                }
                                let (col, ref entries, _, _) = style_buckets[i];
                                let res = build_style_col(col, entries);
                                *slots[i].lock().unwrap_or_else(|e| e.into_inner()) = Some(res);
                            });
                            slots
                                .into_iter()
                                .map(|m| m.into_inner().unwrap_or_else(|e| e.into_inner()).unwrap())
                                .collect()
                        } else {
                            style_buckets
                                .iter()
                                .map(|(col, entries, _, _)| build_style_col(*col, entries))
                                .collect()
                        };

                    let mut any_style_changed = false;
                    for (col, p_lo, slabs, edits, changed) in style_results {
                        if changed {
                            sh.styles.install_col_pages(col, p_lo, slabs);
                            for (pi, mask) in edits {
                                sh.style_edits.or_page_mask(pi, col, mask);
                            }
                            any_style_changed = true;
                        }
                    }
                    if any_style_changed {
                        sh.bump_display_style_revision();
                        if !sh.loading {
                            sh.edited = true;
                            sh.styles_dirty = true;
                        }
                    }
                }
            }
        }

        (changes, sample, seeds)
    }
}

/// Single authoritative entry point for atomic workbook-level structural,
/// cell-shift, axis-permutation, multi-insert, and sheet-tab transactions.
pub struct WorkbookTx;

impl WorkbookTx {
    /// Validate `intent` against `wb` without mutating any state.
    pub fn preflight(wb: &Workbook, intent: &TxIntent) -> Result<(), TxError> {
        match intent {
            TxIntent::Transform(tx) | TxIntent::InsertWithBorders(tx) => {
                let sheet_idx = tx.target_sheet();
                if wb.sheets.get(sheet_idx).is_none() {
                    return Err(TxError::InvalidSheet);
                }
                if tx.is_noop() {
                    return Err(TxError::NoOp);
                }
                tx.preflight(wb)?;
                if let CoordTransform::AxisShift {
                    axis, at, n, delete: true, band: None, ..
                } = *tx
                    && crate::structural::RowDeleteMap::single_delete_slices_array(
                        wb.sheet(sheet_idx), axis, at, n,
                    )
                {
                    return Err(TxError::Conflict(CellShiftConflict::ArrayOrSpill));
                }
                Ok(())
            }
            TxIntent::SheetTab(tab) => match tab {
                SheetTabIntent::Append { sheet } => {
                    if !crate::sheet_ops::valid_name(wb, None, &sheet.name) {
                        return Err(TxError::InvalidSheetName);
                    }
                    Ok(())
                }
                SheetTabIntent::AppendMany { sheets } => {
                    if sheets.is_empty() {
                        return Err(TxError::NoOp);
                    }
                    if !crate::sheet_ops::can_append_sheets(wb, sheets) {
                        return Err(TxError::InvalidSheetName);
                    }
                    Ok(())
                }
                SheetTabIntent::Insert { index, sheet } => {
                    if *index > wb.sheets.len() {
                        return Err(TxError::InvalidSheet);
                    }
                    if !crate::sheet_ops::valid_name(wb, None, &sheet.name) {
                        return Err(TxError::InvalidSheetName);
                    }
                    Ok(())
                }
                SheetTabIntent::Replace { index, sheet } => {
                    if *index >= wb.sheets.len() {
                        return Err(TxError::InvalidSheet);
                    }
                    if !crate::sheet_ops::valid_name(wb, Some(*index), &sheet.name)
                        || !wb.sheets[*index].name.eq_ignore_ascii_case(&sheet.name)
                    {
                        return Err(TxError::InvalidSheetName);
                    }
                    let target_id = wb.sheets[*index].identity;
                    if wb.sheets[*index]
                        .protection
                        .as_ref()
                        .is_some_and(|p| p.sheet)
                    {
                        return Err(TxError::WriteBlocked);
                    }
                    if wb.pivots.iter().any(|p| p.target_sheet == *index)
                        || wb.external_pivots.iter().any(|p| p.sheet_id == target_id)
                    {
                        return Err(TxError::Conflict(CellShiftConflict::Pivot));
                    }
                    if sheet.is_hidden()
                        && !wb
                            .sheets
                            .iter()
                            .enumerate()
                            .any(|(i, s)| i != *index && !s.is_hidden())
                    {
                        return Err(TxError::CannotDeleteLastSheet);
                    }
                    Ok(())
                }
                SheetTabIntent::Delete { index } => {
                    if *index >= wb.sheets.len() {
                        return Err(TxError::InvalidSheet);
                    }
                    if !wb.sheets.iter().enumerate().any(|(si, s)| si != *index && !s.is_hidden()) {
                        return Err(TxError::CannotDeleteLastSheet);
                    }
                    Ok(())
                }
                SheetTabIntent::DeleteMany { indices } => {
                    if indices.is_empty() {
                        return Err(TxError::NoOp);
                    }
                    let mut seen = std::collections::HashSet::with_capacity(indices.len());
                    for &idx in indices {
                        if idx >= wb.sheets.len() || !seen.insert(idx) {
                            return Err(TxError::InvalidSheet);
                        }
                    }
                    if wb.sheets.len() <= seen.len()
                        || !wb
                            .sheets
                            .iter()
                            .enumerate()
                            .any(|(i, s)| !seen.contains(&i) && !s.is_hidden())
                    {
                        return Err(TxError::CannotDeleteLastSheet);
                    }
                    Ok(())
                }
                SheetTabIntent::Move { from, to } => {
                    if *from >= wb.sheets.len() || *to >= wb.sheets.len() {
                        return Err(TxError::InvalidSheet);
                    }
                    if *from == *to {
                        return Err(TxError::NoOp);
                    }
                    Ok(())
                }
                SheetTabIntent::Rename { index, name } => {
                    let Some(sheet) = wb.sheets.get(*index) else {
                        return Err(TxError::InvalidSheet);
                    };
                    let trimmed = name.trim();
                    if sheet.name == trimmed {
                        return Err(TxError::NoOp);
                    }
                    if !crate::sheet_ops::valid_name(wb, Some(*index), trimmed) {
                        return Err(TxError::InvalidSheetName);
                    }
                    Ok(())
                }
                SheetTabIntent::Duplicate { from, to, name } => {
                    if *from >= wb.sheets.len() || *to > wb.sheets.len() {
                        return Err(TxError::InvalidSheet);
                    }
                    let trimmed = name.trim();
                    if !crate::sheet_ops::valid_name(wb, None, trimmed) {
                        return Err(TxError::InvalidSheetName);
                    }
                    Ok(())
                }
                SheetTabIntent::DuplicateMany { items } => {
                    if items.is_empty() {
                        return Err(TxError::NoOp);
                    }
                    if wb.sheets.len().saturating_add(items.len()) > crate::sync::MAX_SHEET_INDEX {
                        return Err(TxError::InvalidSheetName);
                    }
                    let mut planned = std::collections::HashSet::with_capacity(items.len());
                    for (from, name) in items {
                        if *from >= wb.sheets.len() {
                            return Err(TxError::InvalidSheet);
                        }
                        let trimmed = name.trim();
                        if !crate::sheet_ops::valid_name(wb, None, trimmed)
                            || !planned.insert(trimmed.to_ascii_lowercase())
                        {
                            return Err(TxError::InvalidSheetName);
                        }
                    }
                    Ok(())
                }
                SheetTabIntent::Visibility { index, visibility } => {
                    let Some(sheet) = wb.sheets.get(*index) else {
                        return Err(TxError::InvalidSheet);
                    };
                    if sheet.visibility() == *visibility {
                        return Err(TxError::NoOp);
                    }
                    if *visibility != crate::model::SheetVisibility::Visible
                        && !wb
                            .sheets
                            .iter()
                            .enumerate()
                            .any(|(i, s)| i != *index && !s.is_hidden())
                    {
                        return Err(TxError::CannotDeleteLastSheet);
                    }
                    Ok(())
                }
                SheetTabIntent::ApplyRoomPatch { patch, forward, .. } => {
                    if !patch.matches(wb, *forward) {
                        return Err(TxError::CollabRejected);
                    }
                    Ok(())
                }
            },
            TxIntent::DefinedNames(names) => match names {
                DefinedNameIntent::Define { name, scope, .. } => {
                    let trimmed = name.trim();
                    if trimmed.is_empty() {
                        return Err(TxError::InvalidDefinedName);
                    }
                    if scope.is_some_and(|i| i >= wb.sheets.len()) {
                        return Err(TxError::InvalidSheet);
                    }
                    if wb
                        .names
                        .iter()
                        .any(|(n, sc, _)| *sc == *scope && n.eq_ignore_ascii_case(trimmed))
                    {
                        return Err(TxError::DuplicateDefinedName);
                    }
                    Ok(())
                }
                DefinedNameIntent::Update {
                    index,
                    name,
                    scope,
                    formula,
                } => {
                    let Some(existing) = wb.names.get(*index) else {
                        return Err(TxError::InvalidDefinedName);
                    };
                    let trimmed = name.trim();
                    if trimmed.is_empty() {
                        return Err(TxError::InvalidDefinedName);
                    }
                    if scope.is_some_and(|i| i >= wb.sheets.len()) {
                        return Err(TxError::InvalidSheet);
                    }
                    if wb.names.iter().enumerate().any(|(k, (n, sc, _))| {
                        k != *index && *sc == *scope && n.eq_ignore_ascii_case(trimmed)
                    }) {
                        return Err(TxError::DuplicateDefinedName);
                    }
                    if existing.0 == trimmed
                        && existing.1 == *scope
                        && existing.2 == formula.trim()
                    {
                        return Err(TxError::NoOp);
                    }
                    Ok(())
                }
                DefinedNameIntent::Remove { index } => {
                    if *index >= wb.names.len() {
                        return Err(TxError::InvalidDefinedName);
                    }
                    Ok(())
                }
                DefinedNameIntent::ReplaceAll { names } => {
                    let mut seen = std::collections::HashSet::with_capacity(names.len());
                    for (name, scope, _) in names {
                        let trimmed = name.trim();
                        if trimmed.is_empty() {
                            return Err(TxError::InvalidDefinedName);
                        }
                        if scope.is_some_and(|i| i >= wb.sheets.len()) {
                            return Err(TxError::InvalidSheet);
                        }
                        if !seen.insert((*scope, trimmed.to_ascii_lowercase())) {
                            return Err(TxError::DuplicateDefinedName);
                        }
                    }
                    if names.len() == wb.names.len()
                        && names
                            .iter()
                            .zip(&wb.names)
                            .all(|((n, sc, f), (en, esc, ef))| {
                                n.trim() == en && sc == esc && f == ef
                            })
                    {
                        return Err(TxError::NoOp);
                    }
                    Ok(())
                }
            },
            // `execute_cell_batches` checks every sheet before the first write.
            TxIntent::CellBatches(_) => Ok(()),
            // Everything else was checked when it was carried out on the copy.
            TxIntent::Prepared(prepared) => {
                if prepared.sheet < wb.sheets.len() { Ok(()) } else { Err(TxError::InvalidSheet) }
            }
            TxIntent::CellBatch(batch) | TxIntent::CellBatchStripRich(batch) => {
                let Some(sh) = wb.sheets.get(batch.sheet) else {
                    return Err(TxError::InvalidSheet);
                };
                if batch
                    .writes
                    .iter()
                    .any(|w| w.row >= crate::sync::MAX_ROWS || w.col >= crate::sync::MAX_COLS)
                {
                    return Err(TxError::InvalidCellCoord);
                }
                if !sh.arrays.is_empty() {
                    let mut coords: Vec<(u32, u32)> = batch
                        .writes
                        .iter()
                        .filter(|w| w.cell.is_some())
                        .map(|w| (w.row, w.col))
                        .collect();
                    if !coords.is_empty() {
                        coords.sort_unstable();
                        coords.dedup();
                        if has_partial_array_coverage(&sh.arrays, &coords) {
                            return Err(TxError::Conflict(CellShiftConflict::ArrayOrSpill));
                        }
                    }
                }
                Ok(())
            }
            TxIntent::CellBatchRich { batch, rich } => {
                let Some(sh) = wb.sheets.get(batch.sheet) else {
                    return Err(TxError::InvalidSheet);
                };
                if batch
                    .writes
                    .iter()
                    .any(|w| w.row >= crate::sync::MAX_ROWS || w.col >= crate::sync::MAX_COLS)
                    || rich
                        .iter()
                        .any(|&(r, c, _)| r >= crate::sync::MAX_ROWS || c >= crate::sync::MAX_COLS)
                {
                    return Err(TxError::InvalidCellCoord);
                }
                if !sh.arrays.is_empty() {
                    let mut coords: Vec<(u32, u32)> = batch
                        .writes
                        .iter()
                        .filter(|w| w.cell.is_some())
                        .map(|w| (w.row, w.col))
                        .collect();
                    if !coords.is_empty() {
                        coords.sort_unstable();
                        coords.dedup();
                        if has_partial_array_coverage(&sh.arrays, &coords) {
                            return Err(TxError::Conflict(CellShiftConflict::ArrayOrSpill));
                        }
                    }
                }
                Ok(())
            }
            TxIntent::SheetPaste(paste) => {
                let Some(sh) = wb.sheets.get(paste.sheet) else {
                    return Err(TxError::InvalidSheet);
                };
                if paste.split_right.as_ref().is_some_and(|right| !right.fits(sh)) {
                    return Err(TxError::WriteBlocked);
                }
                if paste
                    .writes
                    .iter()
                    .any(|w| w.row >= crate::sync::MAX_ROWS || w.col >= crate::sync::MAX_COLS)
                    || paste
                        .notes
                        .iter()
                        .any(|&((r, c), _)| r >= crate::sync::MAX_ROWS || c >= crate::sync::MAX_COLS)
                    || paste
                        .threads
                        .iter()
                        .any(|&((r, c), _)| r >= crate::sync::MAX_ROWS || c >= crate::sync::MAX_COLS)
                    || paste
                        .hyperlinks
                        .iter()
                        .any(|&((r, c), _)| r >= crate::sync::MAX_ROWS || c >= crate::sync::MAX_COLS)
                    || paste
                        .col_widths
                        .iter()
                        .any(|&(col, w)| col >= crate::sync::MAX_COLS || !w.is_finite() || w < 0.0)
                {
                    return Err(TxError::InvalidCellCoord);
                }
                if !sh.arrays.is_empty() {
                    let mut coords: Vec<(u32, u32)> = paste
                        .writes
                        .iter()
                        .filter(|w| w.cell.is_some())
                        .map(|w| (w.row, w.col))
                        .collect();
                    if !coords.is_empty() {
                        coords.sort_unstable();
                        coords.dedup();
                        if has_partial_array_coverage(&sh.arrays, &coords) {
                            return Err(TxError::Conflict(CellShiftConflict::ArrayOrSpill));
                        }
                    }
                }
                if let Some((removed, added)) = &paste.merges {
                    for &(r1, c1, r2, c2) in added {
                        if r1 > r2 || c1 > c2 || r2 >= crate::sync::MAX_ROWS || c2 >= crate::sync::MAX_COLS {
                            return Err(TxError::InvalidCellCoord);
                        }
                    }
                    let mut final_merges: Vec<(u32, u32, u32, u32)> = sh
                        .merges
                        .iter()
                        .copied()
                        .filter(|m| !removed.contains(m))
                        .collect();
                    final_merges.extend_from_slice(added);
                    final_merges.sort_unstable();
                    if !crate::transfer::rects_are_pairwise_disjoint(&final_merges) {
                        return Err(TxError::Conflict(CellShiftConflict::PartialMerge));
                    }
                }
                Ok(())
            }
            TxIntent::DataTable {
                sheet,
                out_rect: (r1, c1, r2, c2),
                cells,
            } => {
                let Some(sh) = wb.sheets.get(*sheet) else {
                    return Err(TxError::InvalidSheet);
                };
                if r1 > r2
                    || c1 > c2
                    || *r2 >= crate::sync::MAX_ROWS
                    || *c2 >= crate::sync::MAX_COLS
                    || cells.iter().any(|&((r, c), _)| {
                        r >= crate::sync::MAX_ROWS || c >= crate::sync::MAX_COLS
                    })
                {
                    return Err(TxError::InvalidCellCoord);
                }
                let out_rect = (*r1, *c1, *r2, *c2);
                if rect_overlaps_any_workbook_pivot(wb, *sheet, out_rect)
                    || cells
                        .iter()
                        .any(|&((r, c), _)| rect_overlaps_any_workbook_pivot(wb, *sheet, (r, c, r, c)))
                {
                    return Err(TxError::Conflict(CellShiftConflict::Pivot));
                }
                if !sh.merges.overlapping_rect(*r1, *c1, *r2, *c2).is_empty()
                    || cells
                        .iter()
                        .any(|&((r, c), _)| sh.merges.at(r, c).is_some())
                {
                    return Err(TxError::Conflict(CellShiftConflict::PartialMerge));
                }
                if sh.hidden_rows.intersects_range(*r1, *r2)
                    || cells.iter().any(|&((r, _), _)| sh.hidden_rows.contains(&r))
                {
                    return Err(TxError::WriteBlocked);
                }
                if !sh.arrays.is_empty() {
                    let mut extra_cells: Vec<(u32, u32)> = cells
                        .iter()
                        .map(|&(pos, _)| pos)
                        .filter(|&(r, c)| r < *r1 || r > *r2 || c < *c1 || c > *c2)
                        .collect();
                    extra_cells.sort_unstable();
                    extra_cells.dedup();
                    if partially_covers_legacy_array(sh, out_rect)
                        || (!extra_cells.is_empty()
                            && has_partial_array_coverage(&sh.arrays, &extra_cells))
                    {
                        return Err(TxError::Conflict(CellShiftConflict::ArrayOrSpill));
                    }
                }
                Ok(())
            }
            TxIntent::CanvasObjects { patch, .. } => {
                if !patch.can_install(wb) {
                    return Err(TxError::CollabRejected);
                }
                Ok(())
            }
            TxIntent::DeleteCanvasObjects {
                sheet,
                charts,
                pictures,
                shapes,
            } => validate_delete_canvas_objects(wb, *sheet, charts, pictures, shapes),
            TxIntent::Table(intent) => match intent.as_ref() {
                TableIntent::ApplyRoomPatch { patch, .. } => {
                    if !patch.can_install(wb) {
                        return Err(TxError::CollabRejected);
                    }
                    Ok(())
                }
                intent => TablePatch::prepare(wb, intent)
                    .map(|_| ())
                    .map_err(TxError::from),
            },
            TxIntent::TablePrepared(patch) => {
                if !patch.can_install(wb) {
                    return Err(TxError::CollabRejected);
                }
                Ok(())
            }
            TxIntent::DeleteBandRowIntervals { sheet, bands } => {
                if wb.sheets.get(*sheet).is_none() {
                    return Err(TxError::InvalidSheet);
                }
                if bands.is_empty() {
                    return Err(TxError::NoOp);
                }
                crate::band_delete::preflight(wb, *sheet, bands)?;
                Ok(())
            }
            TxIntent::DeleteRowIntervals { sheet, intervals } => {
                let Some(sh) = wb.sheets.get(*sheet) else {
                    return Err(TxError::InvalidSheet);
                };
                if intervals.is_empty() {
                    return Err(TxError::NoOp);
                }
                if let Some(prot) = sh.protection.as_ref().filter(|p| p.sheet)
                    && !prot.can(crate::protection::ProtOp::DeleteRows)
                {
                    return Err(TxError::WriteBlocked);
                }
                match DeleteRowIntervalsPatch::prepare(wb, *sheet, intervals.clone(), None) {
                    Ok(_) => Ok(()),
                    Err(msg) if msg.contains("透视表") => {
                        Err(TxError::Conflict(CellShiftConflict::Pivot))
                    }
                    Err(msg) if msg.contains("数组公式") => {
                        Err(TxError::Conflict(CellShiftConflict::ArrayOrSpill))
                    }
                    Err(msg) if msg.contains("受保护") => Err(TxError::WriteBlocked),
                    Err(_) => Err(TxError::InvalidCellCoord),
                }
            }
            TxIntent::StructuralWithCells { sheet, op, writes } => {
                let Some(sh) = wb.sheets.get(*sheet) else {
                    return Err(TxError::InvalidSheet);
                };
                if sh.protection.as_ref().is_some_and(|p| p.sheet) {
                    return Err(TxError::WriteBlocked);
                }
                let tx = CoordTransform::from_structural(*sheet, op);
                if tx.is_noop() {
                    return Err(TxError::NoOp);
                }
                tx.preflight(wb)?;
                match *op {
                    Structural::InsertRows { at, n } if n > 0 => {
                        axis_insert_splits_merge_or_array(sh, false, at)?;
                    }
                    Structural::InsertCols { at, n } if n > 0 => {
                        axis_insert_splits_merge_or_array(sh, true, at)?;
                    }
                    _ => {}
                }
                for w in writes {
                    if w.row >= crate::sync::MAX_ROWS || w.col >= crate::sync::MAX_COLS {
                        return Err(TxError::InvalidCellCoord);
                    }
                }
                Ok(())
            }
            TxIntent::InsertCopiedAxis(intent) => {
                let Some(sh) = wb.sheets.get(intent.sheet) else {
                    return Err(TxError::InvalidSheet);
                };
                if intent.count == 0 {
                    return Err(TxError::NoOp);
                }
                if sh.protection.as_ref().is_some_and(|p| p.sheet) {
                    return Err(TxError::WriteBlocked);
                }
                let op = if intent.is_col {
                    Structural::InsertCols {
                        at: intent.target,
                        n: intent.count,
                    }
                } else {
                    Structural::InsertRows {
                        at: intent.target,
                        n: intent.count,
                    }
                };
                CoordTransform::from_structural(intent.sheet, &op).preflight(wb)?;
                axis_insert_splits_merge_or_array(sh, intent.is_col, intent.target)?;
                if !intent.inputs.fits(intent.is_col, intent.target, intent.count) {
                    return Err(TxError::InvalidCellCoord);
                }
                for w in &intent.cells {
                    if w.row >= crate::sync::MAX_ROWS || w.col >= crate::sync::MAX_COLS {
                        return Err(TxError::InvalidCellCoord);
                    }
                }
                if let Some((src_si, src_indices)) = &intent.clear_source {
                    let Some(src_sh) = wb.sheets.get(*src_si) else {
                        return Err(TxError::InvalidSheet);
                    };
                    if src_sh.protection.as_ref().is_some_and(|p| p.sheet) {
                        return Err(TxError::WriteBlocked);
                    }
                    let axis_limit = if intent.is_col {
                        crate::sync::MAX_COLS
                    } else {
                        crate::sync::MAX_ROWS
                    };
                    if src_indices.len() != intent.count as usize
                        || src_indices.windows(2).any(|w| w[0] >= w[1])
                        || src_indices.iter().any(|&idx| idx >= axis_limit)
                        || intent.cells.iter().any(|w| {
                            let axis = if intent.is_col { w.col } else { w.row };
                            axis < intent.target || axis - intent.target >= intent.count
                        })
                    {
                        return Err(TxError::InvalidCellCoord);
                    }
                    let idx_set: std::collections::HashSet<u32> =
                        src_indices.iter().copied().collect();
                    if !idx_set.is_empty() {
                        // Reject if clear_source hits any pivot table on src_si.
                        for p in wb.pivots.iter().filter(|p| p.target_sheet == *src_si) {
                            let (mut lo, mut hi) = if intent.is_col {
                                (
                                    p.rect.1.min(p.rect.3).min(p.anchor.1),
                                    p.rect.1.max(p.rect.3).max(p.anchor.1),
                                )
                            } else {
                                (
                                    p.rect.0.min(p.rect.2).min(p.anchor.0),
                                    p.rect.0.max(p.rect.2).max(p.anchor.0),
                                )
                            };
                            for b in &p.last_meta.filter_buttons {
                                let pos = if intent.is_col { b.col } else { b.row };
                                lo = lo.min(pos);
                                hi = hi.max(pos);
                            }
                            if idx_set.iter().any(|&x| x >= lo && x <= hi) {
                                return Err(TxError::Conflict(CellShiftConflict::Pivot));
                            }
                        }
                        for p in wb
                            .external_pivots
                            .iter()
                            .filter(|p| p.sheet_id == src_sh.identity)
                        {
                            let (lo, hi) = if intent.is_col {
                                (p.rect.1.min(p.rect.3), p.rect.1.max(p.rect.3))
                            } else {
                                (p.rect.0.min(p.rect.2), p.rect.0.max(p.rect.2))
                            };
                            if idx_set.iter().any(|&x| x >= lo && x <= hi) {
                                return Err(TxError::Conflict(CellShiftConflict::Pivot));
                            }
                        }
                        // Reject if clear_source splits or overlaps any CSE array on src_si.
                        for &(_, (ar1, ac1, ar2, ac2)) in &src_sh.arrays {
                            let (lo, hi) = if intent.is_col {
                                (ac1.min(ac2), ac1.max(ac2))
                            } else {
                                (ar1.min(ar2), ar1.max(ar2))
                            };
                            if idx_set.iter().any(|&x| x >= lo && x <= hi) {
                                return Err(TxError::Conflict(CellShiftConflict::ArrayOrSpill));
                            }
                        }
                        if !intent.inputs.cut_still_owned(
                            src_sh,
                            intent.is_col,
                            intent.target,
                            src_indices,
                            &idx_set,
                        ) {
                            return Err(TxError::Conflict(CellShiftConflict::ArrayOrSpill));
                        }
                        // Reject if clear_source partially slices a merge extending outside src_indices.
                        for &(mr1, mc1, mr2, mc2) in src_sh.merges.iter() {
                            let (lo, hi) = if intent.is_col {
                                (mc1.min(mc2), mc1.max(mc2))
                            } else {
                                (mr1.min(mr2), mr1.max(mr2))
                            };
                            let hits = idx_set.iter().filter(|&&x| x >= lo && x <= hi).count() as u64;
                            let span = u64::from(hi - lo) + 1;
                            if hits > 0 && hits < span {
                                return Err(TxError::Conflict(CellShiftConflict::PartialMerge));
                            }
                        }
                    }
                }
                Ok(())
            }
            TxIntent::DeleteColIntervals { sheet, intervals } => {
                let Some(sh) = wb.sheets.get(*sheet) else {
                    return Err(TxError::InvalidSheet);
                };
                if intervals.is_empty() {
                    return Err(TxError::NoOp);
                }
                if let Some(prot) = sh.protection.as_ref().filter(|p| p.sheet)
                    && !prot.can(crate::protection::ProtOp::DeleteColumns)
                {
                    return Err(TxError::WriteBlocked);
                }
                match crate::structural::validate_delete_col_intervals_on_workbook(
                    wb, *sheet, intervals,
                ) {
                    Ok(_) => Ok(()),
                    Err(msg) if msg.contains("透视表") => {
                        Err(TxError::Conflict(CellShiftConflict::Pivot))
                    }
                    Err(msg) if msg.contains("数组公式") => {
                        Err(TxError::Conflict(CellShiftConflict::ArrayOrSpill))
                    }
                    Err(msg) if msg.contains("受保护") => Err(TxError::WriteBlocked),
                    Err(_) => Err(TxError::InvalidCellCoord),
                }
            }
            TxIntent::ApplyDeleteRowIntervalsPatch { patch } => {
                if !patch.can_install(wb) {
                    return Err(TxError::CollabRejected);
                }
                Ok(())
            }
            TxIntent::AxisStructuralPatch { patch, .. } => {
                if !patch.can_install(wb) {
                    return Err(TxError::CollabRejected);
                }
                Ok(())
            }
            TxIntent::CommittedRoomAxisStructural { patch, .. } => {
                if !matches!(&**patch, RoomTxPatch::AxisStructural(_)) {
                    return Err(TxError::CollabRejected);
                }
                Ok(())
            }
            TxIntent::Subtotal(intent) => Self::preflight_subtotal_intent(wb, intent),
            TxIntent::ApplySubtotalPatch { patch, .. } => {
                if !patch.can_install(wb) {
                    return Err(TxError::CollabRejected);
                }
                Ok(())
            }
            TxIntent::ApplyDeleteBandRowsPatch { patch, .. } => {
                if !patch.can_install(wb) {
                    return Err(TxError::CollabRejected);
                }
                Ok(())
            }
            TxIntent::SheetTabPatchLocal(patch) => {
                if !patch.matches(wb, true) {
                    return Err(TxError::CollabRejected);
                }
                Ok(())
            }
            TxIntent::ImageBatch(intent) => intent.preflight(wb),
            TxIntent::WorkbookSlim(intent) => crate::workbook_slim::preflight_slim(wb, intent),
            TxIntent::CascadeValidation(intent) => intent.preflight(wb),
            TxIntent::DiagonalHeader { sheet, plan, anchor_granted } => {
                Self::preflight_diagonal_header(wb, *sheet, plan, *anchor_granted)
            }
            TxIntent::BreakLink { link_idx } => {
                if *link_idx >= wb.links.len() {
                    return Err(TxError::NoOp);
                }
                Ok(())
            }
            TxIntent::FileSharing { after } => {
                if let Some(fs) = after.as_deref()
                    && !fs.is_valid()
                {
                    return Err(TxError::WriteBlocked);
                }
                let same = match (&wb.file_sharing, after.as_deref()) {
                    (None, None) => true,
                    (Some(x), Some(y)) => x.same_policy(y),
                    _ => false,
                };
                if same {
                    return Err(TxError::NoOp);
                }
                Ok(())
            }
        }
    }

    fn preflight_subtotal_intent(wb: &Workbook, intent: &SubtotalIntent) -> Result<(), TxError> {
        if !intent.wire_valid() {
            return Err(TxError::InvalidCellCoord);
        }
        let sheet = intent.sheet();
        let region = intent.region();
        let Some(sh) = wb.sheets.get(sheet) else {
            return Err(TxError::InvalidSheet);
        };
        if let Err(msg) =
            crate::axis_structural_sync::check_subtotal_region_conflicts(wb, sheet, region)
        {
            if msg.contains("透视表") {
                return Err(TxError::Conflict(CellShiftConflict::Pivot));
            }
            if msg.contains("超级表") {
                return Err(TxError::Conflict(CellShiftConflict::Table));
            }
            if msg.contains("数组公式") {
                return Err(TxError::Conflict(CellShiftConflict::ArrayOrSpill));
            }
            if msg.contains("合并单元格") {
                return Err(TxError::Conflict(CellShiftConflict::PartialMerge));
            }
            return Err(TxError::WriteBlocked);
        }
        if matches!(intent, SubtotalIntent::Apply { .. })
            && crate::subtotal::region_intersects_active_filter(sh, region)
        {
            return Err(TxError::WriteBlocked);
        }
        let old_rows = crate::subtotal::find_subtotal_summary_rows(
            sh,
            region.0 + 1,
            region.2,
            region.1,
            region.3,
        );
        let will_delete_old = match intent {
            SubtotalIntent::Remove { .. } => !old_rows.is_empty(),
            SubtotalIntent::Apply { opts, .. } => opts.replace_existing && !old_rows.is_empty(),
        };
        let old_intervals: Vec<(u32, u32)> = if will_delete_old {
            let mut intervals: Vec<(u32, u32)> = Vec::with_capacity(old_rows.len());
            for &rr in &old_rows {
                if let Some(last) = intervals.last_mut()
                    && rr == last.1 + 1
                {
                    last.1 = rr;
                } else {
                    intervals.push((rr, rr));
                }
            }
            intervals
        } else {
            Vec::new()
        };
        if let Some(prot) = sh.protection.as_ref().filter(|p| p.sheet) {
            if matches!(intent, SubtotalIntent::Apply { .. })
                && !prot.can(crate::protection::ProtOp::InsertRows)
            {
                return Err(TxError::WriteBlocked);
            }
            if will_delete_old && !prot.can(crate::protection::ProtOp::DeleteRows) {
                return Err(TxError::WriteBlocked);
            }
            if crate::axis_structural_sync::rect_has_any_locked_cell(wb, sh, region) {
                return Err(TxError::WriteBlocked);
            }
            if will_delete_old
                && crate::subtotal::row_intervals_have_any_locked_cell(wb, sh, &old_intervals)
            {
                return Err(TxError::WriteBlocked);
            }
        }
        if will_delete_old {
            match crate::room_tx::validate_delete_row_intervals_on_workbook(
                wb,
                sheet,
                &old_intervals,
            ) {
                Ok(()) => {}
                Err(msg) if msg.contains("透视表") => {
                    return Err(TxError::Conflict(CellShiftConflict::Pivot));
                }
                Err(msg) if msg.contains("数组公式") => {
                    return Err(TxError::Conflict(CellShiftConflict::ArrayOrSpill));
                }
                Err(msg) if msg.contains("受保护") => return Err(TxError::WriteBlocked),
                Err(_) => return Err(TxError::InvalidCellCoord),
            }
        }
        if let SubtotalIntent::Apply {
            region,
            key_col,
            opts,
            ..
        } = intent
        {
            if let Err(err) = crate::subtotal::preflight_subtotal_apply_insertions(
                wb, sheet, *region, *key_col, *opts,
            ) {
                return Err(map_subtotal_error(err));
            }
        }
        Ok(())
    }

    /// Execute an offline [`SubtotalIntent`] atomically through `WorkbookTx` (1-step undoable
    /// via `StructureHistory`, zero wire cap for large workbooks), returning
    /// `(commit, report, removed_rows)`.
    pub fn execute_subtotal(
        wb: &mut Workbook,
        intent: SubtotalIntent,
        label: Option<String>,
        focus: (usize, u32, u32),
    ) -> Result<(TxCommit, crate::subtotal::SubtotalReport, usize), TxError> {
        Self::preflight_subtotal_intent(wb, &intent)?;
        let label = label.unwrap_or_else(|| intent.default_label().into());
        let sheet_idx = intent.sheet();
        let region = intent.region();
        let earliest = Structural::InsertRows {
            at: region.0 + 1,
            n: 1,
        };
        let before = crate::undo::snapshot_structure(wb, sheet_idx, &earliest);
        let target_sheet = wb.sheets[sheet_idx].name.clone();
        let mut external_ref_changes = Vec::new();
        let (report, removed_rows) = match &intent {
            SubtotalIntent::Apply {
                region,
                key_col,
                value_cols,
                func,
                opts,
                ..
            } => {
                let plan = crate::subtotal::try_subtotal_workbook_opts_plan(
                    wb, sheet_idx, *region, *key_col, value_cols, *func, *opts,
                )
                .map_err(map_subtotal_error)?;
                if plan.report.groups == 0 {
                    return Err(TxError::NoOp);
                }
                let removed = plan
                    .delete_intervals
                    .iter()
                    .map(|&(lo, hi)| (hi - lo + 1) as usize)
                    .sum();
                if !plan.delete_intervals.is_empty() {
                    external_ref_changes.push(crate::xlinks::ExternalRefChange::DeleteRowIntervals {
                        target_sheet: target_sheet.clone(),
                        intervals: plan.delete_intervals,
                        col_band: None,
                    });
                }
                if !plan.insert_positions.is_empty() {
                    external_ref_changes.push(crate::xlinks::ExternalRefChange::Transform {
                        target_sheet,
                        transform: CoordTransform::from_multi_insert(
                            sheet_idx,
                            Axis::Row,
                            plan.insert_positions,
                        ),
                    });
                }
                (plan.report, removed)
            }
            SubtotalIntent::Remove { region, .. } => {
                let before_levels = wb.sheets[sheet_idx].row_levels.clone();
                let (removed, delete_intervals) =
                    crate::subtotal::try_remove_subtotal_workbook_plan(wb, sheet_idx, *region)
                        .map_err(|_| TxError::Conflict(CellShiftConflict::Overflow))?;
                if removed == 0 && wb.sheets[sheet_idx].row_levels == before_levels {
                    return Err(TxError::NoOp);
                }
                if !delete_intervals.is_empty() {
                    external_ref_changes.push(crate::xlinks::ExternalRefChange::DeleteRowIntervals {
                        target_sheet,
                        intervals: delete_intervals,
                        col_band: None,
                    });
                }
                (crate::subtotal::SubtotalReport::default(), removed)
            }
        };
        wb.dirty = true;
        let detached_sources = before.detached_source(wb);
        let touched_sheets = structure_touched_sheets(&before, wb, sheet_idx);
        let after = before.capture_after(wb);
        let history = StructureHistory::record(before, after);
        let commit = TxCommit {
            label,
            focus,
            delta: TxDelta::Structure(history),
            changes: TxChangeSet::default(),
            collab_sync: TxCollabSync::default(),
            effects: TxEffects {
                recalc: RecalcScope::Full,
                invalidate_deps: true,
                invalidate_render_caches: true,
                coord_changed: true,
                structural: true,
                detached_sources,
                revision_deltas: Default::default(),
                touched_sheets,
                new_focus: None,
                external_ref_changes,
            },
            delivery: TxDeliveryState::LocalCommitted,
            by_site: 0,
        };
        Ok((commit, report, removed_rows))
    }

    /// Execute `intent` with its default Chinese undo/revision label.
    pub fn execute(
        wb: &mut Workbook,
        intent: TxIntent,
        focus: (usize, u32, u32),
    ) -> Result<TxCommit, TxError> {
        Self::execute_with_label(wb, intent, None, focus)
    }

    /// Atomically preflight, snapshot, execute, and produce a `TxCommit` with
    /// exact reversible `TxDelta` and `TxEffects`. On `Err`, `wb` is untouched.
    pub fn execute_with_label(
        wb: &mut Workbook,
        intent: TxIntent,
        label: Option<String>,
        focus: (usize, u32, u32),
    ) -> Result<TxCommit, TxError> {
        Self::preflight(wb, &intent)?;
        let label = label.unwrap_or_else(|| intent.default_label());
        match intent {
            TxIntent::Transform(tx) => Self::execute_transform(wb, tx, label, focus, false),
            TxIntent::InsertWithBorders(tx) => Self::execute_transform(wb, tx, label, focus, true),
            TxIntent::SheetTab(tab) => Self::execute_sheet_tab(wb, tab, label, focus),
            TxIntent::DefinedNames(names) => Self::execute_defined_names(wb, names, label, focus),
            TxIntent::CellBatch(batch) => Self::execute_cell_batch(wb, batch, label, focus),
            TxIntent::CellBatches(batches) => {
                Self::execute_cell_batches(wb, batches, label, focus)
            }
            TxIntent::CellBatchStripRich(batch) => {
                Self::execute_cell_batch_impl(wb, batch, label, focus, true, &[])
            }
            TxIntent::Prepared(prepared) => {
                let prepared = std::sync::Arc::try_unwrap(prepared).map_err(|_| TxError::WriteBlocked)?;
                Ok(Self::install_prepared_batch(wb, prepared))
            }
            TxIntent::CellBatchRich { batch, rich } => {
                Self::execute_cell_batch_impl(wb, batch, label, focus, false, &rich)
            }
            TxIntent::SheetPaste(paste) => Self::execute_sheet_paste(wb, *paste, label, focus),
            TxIntent::DataTable {
                sheet,
                out_rect,
                cells,
            } => Self::execute_data_table(wb, sheet, out_rect, cells, label, focus),
            TxIntent::CanvasObjects { patch, forward } => {
                Self::execute_canvas_objects(wb, patch, forward, label, focus)
            }
            TxIntent::DeleteCanvasObjects {
                sheet,
                charts,
                pictures,
                shapes,
            } => Self::execute_delete_canvas_objects(wb, sheet, charts, pictures, shapes, label, focus),
            TxIntent::Table(table) => Self::execute_table(wb, *table, label, focus),
            TxIntent::TablePrepared(patch) => {
                Self::execute_prepared_table_patch(wb, patch, label, focus)
            }
            TxIntent::DeleteRowIntervals { sheet, intervals } => {
                Self::execute_delete_row_intervals(wb, sheet, intervals, label, focus)
            }
            TxIntent::DeleteBandRowIntervals { sheet, bands } => {
                Self::execute_delete_band_row_intervals(wb, sheet, bands, label, focus)
            }
            TxIntent::StructuralWithCells { sheet, op, writes } => {
                Self::execute_structural_with_cells(wb, sheet, op, writes, label, focus)
            }
            TxIntent::InsertCopiedAxis(intent) => {
                Self::execute_insert_copied_axis(wb, *intent, label, focus)
            }
            TxIntent::DeleteColIntervals { sheet, intervals } => {
                Self::execute_delete_col_intervals(wb, sheet, intervals, label, focus)
            }
            TxIntent::ApplyDeleteRowIntervalsPatch { patch } => {
                Self::execute_delete_row_intervals_patch(wb, patch, label, focus)
            }
            TxIntent::AxisStructuralPatch { patch, forward } => {
                Self::execute_axis_structural_patch(wb, patch, forward, label, focus)
            }
            TxIntent::CommittedRoomAxisStructural { patch, forward } => {
                Self::execute_committed_room_axis_structural_patch(wb, patch, forward, label, focus)
            }
            TxIntent::Subtotal(intent) => {
                Self::execute_subtotal(wb, intent, Some(label), focus).map(|(c, _, _)| c)
            }
            TxIntent::ApplySubtotalPatch { patch, forward } => {
                Self::execute_subtotal_patch(wb, patch, forward, label, focus)
            }
            TxIntent::ApplyDeleteBandRowsPatch { patch, forward } => {
                Self::execute_delete_band_rows_patch(wb, &patch, forward, label, focus)
            }
            TxIntent::SheetTabPatchLocal(patch) => {
                Self::execute_local_sheet_tab_patch(wb, patch, label, focus)
            }
            TxIntent::ImageBatch(intent) => {
                let sheet = intent.sheet;
                let sheet_id = wb.sheets.get(sheet).map_or(0, |s| s.identity);
                let Some((delta, effects)) = intent.execute(wb)? else {
                    return Ok(TxCommit {
                        label,
                        focus,
                        delta: TxDelta::ImageBatch(Box::new(
                            crate::image_batch::ImageBatchUndoDelta {
                                sheet,
                                sheet_id,
                                cell_deltas: Vec::new(),
                                rich_deltas: Vec::new(),
                                added_images: Default::default(),
                                retired_images: Default::default(),
                                pictures: None,
                                row_heights: Vec::new(),
                            },
                        )),
                        changes: TxChangeSet::default(),
                        collab_sync: TxCollabSync::default(),
                        effects: TxEffects::default(),
                        delivery: TxDeliveryState::LocalCommitted,
                        by_site: 0,
                    });
                };
                Ok(TxCommit {
                    label,
                    focus,
                    delta: TxDelta::ImageBatch(Box::new(delta)),
                    changes: TxChangeSet::default(),
                    collab_sync: TxCollabSync::default(),
                    effects,
                    delivery: TxDeliveryState::LocalCommitted,
                    by_site: 0,
                })
            }
            TxIntent::WorkbookSlim(intent) => {
                crate::workbook_slim::execute_slim(wb, *intent, label, focus)
            }
            TxIntent::CascadeValidation(intent) => {
                let (delta, effects) = intent.apply(wb)?;
                let defined_names_changed = delta.names_before != delta.names_after;
                Ok(TxCommit {
                    label,
                    focus,
                    delta: TxDelta::CascadeValidation(Box::new(delta)),
                    changes: TxChangeSet {
                        meta: TxMetaChanges {
                            defined_names_changed,
                            ..TxMetaChanges::default()
                        },
                        ..TxChangeSet::default()
                    },
                    collab_sync: TxCollabSync::default(),
                    effects,
                    delivery: TxDeliveryState::LocalCommitted,
                    by_site: 0,
                })
            }
            // `execute_with_label` has already run the preflight.
            TxIntent::DiagonalHeader { sheet, plan, .. } => {
                Self::execute_diagonal_header(wb, sheet, *plan, label, focus)
            }
            TxIntent::BreakLink { link_idx } => {
                let Some(delta) = crate::xlinks::break_link_with_undo(wb, link_idx) else {
                    return Err(TxError::NoOp);
                };
                let touched = delta.touched_coords();
                let revision_deltas = delta.all_cell_deltas();
                let mut detached_spills: Vec<(usize, u32, u32)> = delta
                    .sheets
                    .iter()
                    .flat_map(|s| {
                        let si = s.sheet;
                        s.detached_spills.iter().map(move |k| (si, k.row, k.col))
                    })
                    .collect();
                detached_spills.sort_unstable();
                let mut touched_sheets: Vec<usize> =
                    delta.sheets.iter().map(|s| s.sheet).collect();
                touched_sheets.sort_unstable();
                touched_sheets.dedup();
                let defined_names_changed = delta.names_before != delta.names_after;
                let (data, styles, sync_cells, sync_styles) =
                    classify_cell_deltas(&revision_deltas, &detached_spills);
                let changes = TxChangeSet {
                    data,
                    styles,
                    meta: TxMetaChanges {
                        defined_names_changed,
                        overwritten_spills: detached_spills,
                        ..TxMetaChanges::default()
                    },
                };
                let collab_sync = TxCollabSync {
                    cells: if sync_cells.is_empty() { touched } else { sync_cells },
                    styles: sync_styles,
                    ..TxCollabSync::default()
                };
                Ok(TxCommit {
                    label,
                    focus,
                    delta: TxDelta::BreakLink(Box::new(delta)),
                    changes,
                    collab_sync,
                    effects: TxEffects {
                        recalc: RecalcScope::None,
                        invalidate_deps: true,
                        invalidate_render_caches: true,
                        coord_changed: false,
                        structural: false,
                        detached_sources: false,
                        revision_deltas: Arc::new(revision_deltas),
                        touched_sheets,
                        new_focus: None,
                        external_ref_changes: Vec::new(),
                    },
                    delivery: TxDeliveryState::LocalCommitted,
                    by_site: 0,
                })
            }
            TxIntent::FileSharing { after } => {
                let after = after.map(|b| *b);
                if let Some(fs) = &after
                    && !fs.is_valid()
                {
                    return Err(TxError::WriteBlocked);
                }
                if crate::file_sharing::FileSharing::same_option_policy(&wb.file_sharing, &after) {
                    return Err(TxError::NoOp);
                }
                let before = wb.file_sharing.clone();
                let delta = FileSharingUndoDelta { before, after };
                delta.replay(wb, true);
                Ok(TxCommit {
                    label,
                    focus,
                    delta: TxDelta::FileSharing(Box::new(delta)),
                    changes: TxChangeSet::default(),
                    collab_sync: TxCollabSync::default(),
                    effects: TxEffects {
                        recalc: RecalcScope::None,
                        invalidate_deps: false,
                        invalidate_render_caches: false,
                        coord_changed: false,
                        structural: false,
                        detached_sources: false,
                        revision_deltas: Arc::new(Vec::new()),
                        touched_sheets: Vec::new(),
                        new_focus: None,
                        external_ref_changes: Vec::new(),
                        ..TxEffects::default()
                    },
                    delivery: TxDeliveryState::LocalCommitted,
                    by_site: 0,
                })
            }
        }
    }

    fn preflight_diagonal_header(
        wb: &Workbook,
        sheet: usize,
        plan: &crate::diagonal_header::DiagonalHeaderPlan,
        anchor_granted: bool,
    ) -> Result<(), TxError> {
        let Some(sh) = wb.sheets.get(sheet) else {
            return Err(TxError::InvalidSheet);
        };
        let (r, c) = plan.anchor;
        if r >= crate::sync::MAX_ROWS || c >= crate::sync::MAX_COLS {
            return Err(TxError::InvalidCellCoord);
        }
        if rect_overlaps_any_workbook_pivot(wb, sheet, plan.rect) {
            return Err(TxError::Conflict(CellShiftConflict::Pivot));
        }
        if plan.cell_text.is_some() {
            if sh.input_state(r, c).is_spill_tail() {
                return Err(TxError::WriteBlocked);
            }
            if sh.arrays.iter().any(|&(_, (ar1, ac1, ar2, ac2))| {
                let (r1, r2) = (ar1.min(ar2), ar1.max(ar2));
                let (c1, c2) = (ac1.min(ac2), ac1.max(ac2));
                r >= r1 && r <= r2 && c >= c1 && c <= c2
            }) {
                return Err(TxError::Conflict(CellShiftConflict::ArrayOrSpill));
            }
        }
        if let Some(prot) = sh.protection.as_ref().filter(|p| p.sheet) {
            if !prot.perms.format_cells {
                return Err(TxError::WriteBlocked);
            }
            let in_allow_edit_range = anchor_granted
                || sh
                    .protected_ranges
                    .iter()
                    .any(|pr| !pr.has_password() && pr.contains(r, c));
            if plan.cell_text.is_some()
                && wb.styles.get(sh.style_of(r, c)).locked
                && !in_allow_edit_range
            {
                return Err(TxError::WriteBlocked);
            }
            if plan.col_width.is_some() && !prot.perms.format_columns {
                return Err(TxError::WriteBlocked);
            }
            if plan.row_height.is_some() && !prot.perms.format_rows {
                return Err(TxError::WriteBlocked);
            }
            if plan.next_textboxes.is_some() && !prot.perms.edit_objects {
                return Err(TxError::WriteBlocked);
            }
        }
        Ok(())
    }

    fn execute_diagonal_header(
        wb: &mut Workbook,
        sheet: usize,
        plan: crate::diagonal_header::DiagonalHeaderPlan,
        label: String,
        focus: (usize, u32, u32),
    ) -> Result<TxCommit, TxError> {
        let (r, c) = plan.anchor;
        let sheet_id = wb.sheets[sheet].identity;
        let base_sid = wb.sheets[sheet].style_of(r, c);
        let style_before = wb.sheets[sheet].explicit_style_of(r, c);
        let style_after = wb.styles.intern_derived(base_sid, plan.anchor_style.clone());
        let cell_before = wb.sheets[sheet]
            .authored_input(r, c)
            .map(std::borrow::Cow::into_owned)
            .unwrap_or_default();
        let dynamic_before = wb.sheets[sheet].is_declared_dynamic_formula(r, c);
        let dynamic_after = if plan.cell_text.is_some() {
            false
        } else {
            dynamic_before
        };
        let dynamic_change =
            (dynamic_before != dynamic_after).then_some((dynamic_before, dynamic_after));
        let rich_before = wb.sheets[sheet].rich.get(&(r, c)).cloned();
        let col_width = plan.col_width.map(|(col_idx, after_w)| {
            let before_w = wb.sheets[sheet].cols.size(col_idx);
            (col_idx, before_w, after_w)
        });
        let row_height = plan.row_height.map(|(row_idx, after_h)| {
            let before_h = wb.sheets[sheet].rows.size(row_idx);
            let before_auto = wb.sheets[sheet].auto_row_heights.contains(&row_idx);
            (row_idx, before_h, before_auto, after_h)
        });
        let textboxes = plan
            .next_textboxes
            .map(|after_tbs| (wb.sheets[sheet].textboxes.clone(), after_tbs));

        let cell_change = plan.cell_text.and_then(|text| {
            let after = if text.is_empty() {
                Cell::default()
            } else {
                Cell {
                    value: crate::model::Value::text(text.as_str()),
                    formula: None,
                }
            };
            (!cell_before.same_input(&after)).then_some((cell_before, after))
        });
        let rich_after = if cell_change.is_some() {
            None
        } else {
            rich_before.clone()
        };

        let delta = DiagonalHeaderUndoDelta {
            sheet,
            sheet_id,
            anchor: (r, c),
            cell_change,
            dynamic_change,
            style_before,
            style_after,
            rich_before,
            rich_after,
            col_width,
            row_height,
            textboxes,
        };
        if delta.is_empty() {
            return Err(TxError::NoOp);
        }
        let (_, cell_changed) = delta.replay(wb, true)?;
        let recalc = if cell_changed {
            RecalcScope::Full
        } else {
            RecalcScope::None
        };
        Ok(TxCommit {
            label,
            focus,
            delta: TxDelta::DiagonalHeader(Box::new(delta)),
            changes: TxChangeSet::default(),
            collab_sync: TxCollabSync::default(),
            effects: TxEffects {
                recalc,
                invalidate_deps: cell_changed,
                invalidate_render_caches: true,
                coord_changed: false,
                structural: false,
                detached_sources: false,
                revision_deltas: Default::default(),
                touched_sheets: vec![sheet],
                new_focus: None,
                external_ref_changes: Vec::new(),
            },
            delivery: TxDeliveryState::LocalCommitted,
            by_site: 0,
        })
    }

    fn execute_data_table(
        wb: &mut Workbook,
        sheet: usize,
        out_rect: (u32, u32, u32, u32),
        cells: Vec<((u32, u32), Cell)>,
        label: String,
        focus: (usize, u32, u32),
    ) -> Result<TxCommit, TxError> {
        let Some(sh_ro) = wb.sheets.get(sheet) else {
            return Err(TxError::InvalidSheet);
        };
        let before_sheet = sh_ro.clone();
        let sheet_id = sh_ro.identity;
        let keys: Vec<(u32, u32)> = cells.iter().map(|&(pos, _)| pos).collect();
        let before_cells = crate::undo::capture(sh_ro, sheet, &keys);
        let arrays = crate::undo::ArrayEdit::plan_registration(sheet, sh_ro, out_rect)
            .map_err(|_| TxError::Conflict(CellShiftConflict::ArrayOrSpill))?;
        let mut before_rich: Vec<((u32, u32), Cell, Option<Vec<crate::richtext::RichRun>>)> =
            Vec::new();
        if !sh_ro.rich.is_empty() {
            let mut seen = std::collections::HashSet::with_capacity(keys.len().min(sh_ro.rich.len()));
            for &pos in &keys {
                if seen.insert(pos)
                    && let Some(runs) = sh_ro.rich.get(&pos)
                {
                    let before_cell = sh_ro
                        .get(pos.0, pos.1)
                        .map(|c| c.into_owned())
                        .unwrap_or_default();
                    before_rich.push((pos, before_cell, Some(runs.clone())));
                }
            }
        }
        {
            let sh = wb.sheet_mut(sheet);
            for ((r, c), cell) in cells {
                sh.set(r, c, cell);
                if !sh.rich.is_empty() && sh.rich.remove(&(r, c)).is_some() {
                    sh.rich_dirty = true;
                    sh.bump_display_style_revision();
                }
            }
            arrays.install(sh);
        }
        let sh_after = wb.sheet(sheet);
        let deltas = crate::undo::finish(before_cells, sh_after);
        let mut rich = Vec::new();
        for (pos, before_cell, prev) in before_rich {
            let after = sh_after.rich.get(&pos).cloned();
            if prev != after {
                let after_cell = sh_after
                    .get(pos.0, pos.1)
                    .map(|c| c.into_owned())
                    .unwrap_or_default();
                rich.push(CellRichDelta {
                    sheet,
                    row: pos.0,
                    col: pos.1,
                    before_cell,
                    after_cell,
                    before_runs: prev,
                    after_runs: after,
                });
            }
        }
        if deltas.is_empty() && rich.is_empty() && arrays.before == arrays.after {
            wb.sheets[sheet] = before_sheet;
            return Err(TxError::NoOp);
        }
        wb.dirty = true;
        let deltas_arc = Arc::new(deltas);
        let effects = TxEffects {
            recalc: RecalcScope::Full,
            invalidate_deps: true,
            invalidate_render_caches: !rich.is_empty(),
            coord_changed: false,
            structural: false,
            detached_sources: false,
            revision_deltas: Arc::clone(&deltas_arc),
            touched_sheets: vec![sheet],
            new_focus: None,
            external_ref_changes: Vec::new(),
        };
        let delta = TxDelta::DataTable {
            sheet,
            sheet_id,
            deltas: deltas_arc,
            rich,
            arrays,
        };
        Ok(TxCommit::from_delta(label, focus, delta, effects, 0))
    }

    fn execute_axis_structural_patch(
        wb: &mut Workbook,
        patch: Arc<AxisStructuralPatch>,
        forward: bool,
        label: String,
        focus: (usize, u32, u32),
    ) -> Result<TxCommit, TxError> {
        let touched_sheets = patch.referenced_sheets();
        let sheet_ids: Vec<(usize, u64)> = touched_sheets
            .iter()
            .filter_map(|&i| wb.sheets.get(i).map(|s| (i, s.identity)))
            .collect();
        let has_calc_before = !wb.pivots.is_empty()
            || wb.sheets.iter().any(|s| {
                s.has_formulas()
                    || !s.arrays.is_empty()
                    || !s.spilled.is_empty()
                    || !s.spill_shapes.is_empty()
            });
        if !patch.apply_committed(wb, forward) {
            return Err(TxError::CollabRejected);
        }
        let has_calc_after = !wb.pivots.is_empty()
            || wb.sheets.iter().any(|s| {
                s.has_formulas()
                    || !s.arrays.is_empty()
                    || !s.spilled.is_empty()
                    || !s.spill_shapes.is_empty()
            });
        let needs_recalc = has_calc_before || has_calc_after;
        let external_ref_changes =
            crate::xlinks::ExternalRefChange::from_axis_structural_patch(&patch, forward)
                .into_iter()
                .collect();
        Ok(TxCommit {
            label,
            focus,
            delta: TxDelta::RoomPatch {
                transaction: 0,
                patch: Arc::new(TxPatch::AxisStructural(Box::new((*patch).clone()))),
                sheet_ids,
                ownership_conflict: false,
            },
            changes: TxChangeSet::default(),
            collab_sync: TxCollabSync::default(),
            effects: TxEffects {
                recalc: if needs_recalc {
                    RecalcScope::Full
                } else {
                    RecalcScope::None
                },
                invalidate_deps: needs_recalc,
                invalidate_render_caches: true,
                coord_changed: true,
                structural: true,
                detached_sources: false,
                revision_deltas: Default::default(),
                touched_sheets,
                new_focus: None,
                external_ref_changes,
            },
            delivery: TxDeliveryState::RemoteApplied,
            by_site: 0,
        })
    }

    fn execute_committed_room_axis_structural_patch(
        wb: &mut Workbook,
        patch: Arc<RoomTxPatch>,
        forward: bool,
        label: String,
        focus: (usize, u32, u32),
    ) -> Result<TxCommit, TxError> {
        let RoomTxPatch::AxisStructural(ap) = &*patch else {
            return Err(TxError::CollabRejected);
        };
        let touched_sheets = ap.referenced_sheets();
        let has_calc_before = !wb.pivots.is_empty()
            || wb.sheets.iter().any(|s| {
                s.has_formulas()
                    || !s.arrays.is_empty()
                    || !s.spilled.is_empty()
                    || !s.spill_shapes.is_empty()
            });
        // `apply_committed` checks `can_install(wb)` before mutating any state, so a
        // rejected commit leaves `wb` untouched without duplicating the `can_install` scan.
        if !ap.apply_committed(wb, forward) {
            return Err(TxError::CollabRejected);
        }
        let has_calc_after = !wb.pivots.is_empty()
            || wb.sheets.iter().any(|s| {
                s.has_formulas()
                    || !s.arrays.is_empty()
                    || !s.spilled.is_empty()
                    || !s.spill_shapes.is_empty()
            });
        let needs_recalc = has_calc_before || has_calc_after;
        let external_ref_changes =
            crate::xlinks::ExternalRefChange::from_axis_structural_patch(ap, forward)
                .into_iter()
                .collect();
        Ok(TxCommit {
            label,
            focus,
            // RemoteApplied commits never push local undo history (history is recorded once
            // by the room transaction commit handler), avoiding a full `AxisStructuralPatch` clone.
            delta: TxDelta::DefinedNames {
                before: Vec::new(),
                after: Vec::new(),
            },
            changes: TxChangeSet::default(),
            collab_sync: TxCollabSync::default(),
            effects: TxEffects {
                recalc: if needs_recalc {
                    RecalcScope::Full
                } else {
                    RecalcScope::None
                },
                invalidate_deps: needs_recalc,
                invalidate_render_caches: true,
                coord_changed: true,
                structural: true,
                detached_sources: false,
                revision_deltas: Default::default(),
                touched_sheets,
                new_focus: None,
                external_ref_changes,
            },
            delivery: TxDeliveryState::RemoteApplied,
            by_site: 0,
        })
    }

    fn execute_local_sheet_tab_patch(
        wb: &mut Workbook,
        patch: Arc<SheetTabPatch>,
        label: String,
        focus: (usize, u32, u32),
    ) -> Result<TxCommit, TxError> {
        let active_id = wb.sheets.get(focus.0).map(|s| s.identity);
        if !patch.apply_committed(wb, true) {
            return Err(TxError::CollabRejected);
        }
        wb.dirty = true;
        let new_focus = if let Some(id) = active_id
            && let Some(pos) = wb.sheets.iter().position(|s| s.identity == id)
        {
            if wb.sheets[pos].is_hidden() {
                wb.sheets
                    .iter()
                    .enumerate()
                    .position(|(_, s)| !s.is_hidden())
                    .map(|next| (next, 0, 0))
            } else if pos != focus.0 {
                Some((pos, focus.1, focus.2))
            } else {
                None
            }
        } else {
            let fallback = focus.0.min(wb.sheets.len().saturating_sub(1));
            Some((fallback, 0, 0))
        };
        let topology = patch.changes_sheet_topology();
        let touched_sheets: Vec<usize> = (0..wb.sheets.len()).collect();
        let sheet_ids: Vec<(usize, u64)> = wb
            .sheets
            .iter()
            .enumerate()
            .map(|(i, s)| (i, s.identity))
            .collect();
        let external_ref_changes =
            crate::xlinks::ExternalRefChange::from_sheet_tab_patch(&patch, true);
        Ok(TxCommit {
            label,
            focus,
            delta: TxDelta::RoomPatch {
                transaction: 0,
                patch: Arc::new(TxPatch::SheetTab((*patch).clone())),
                sheet_ids,
                ownership_conflict: false,
            },
            changes: TxChangeSet::default(),
            collab_sync: TxCollabSync::default(),
            effects: TxEffects {
                recalc: if topology {
                    RecalcScope::Full
                } else {
                    RecalcScope::None
                },
                invalidate_deps: topology,
                invalidate_render_caches: true,
                coord_changed: topology,
                structural: true,
                detached_sources: false,
                revision_deltas: Default::default(),
                touched_sheets,
                new_focus,
                external_ref_changes,
            },
            delivery: TxDeliveryState::LocalCommitted,
            by_site: 0,
        })
    }

    fn execute_subtotal_patch(
        wb: &mut Workbook,
        patch: Arc<SubtotalPatch>,
        forward: bool,
        label: String,
        focus: (usize, u32, u32),
    ) -> Result<TxCommit, TxError> {
        let touched_sheets = patch.referenced_sheets();
        let sheet_ids: Vec<(usize, u64)> = touched_sheets
            .iter()
            .filter_map(|&i| wb.sheets.get(i).map(|s| (i, s.identity)))
            .collect();
        if !patch.apply_committed(wb, forward) {
            return Err(TxError::CollabRejected);
        }
        let external_ref_changes =
            crate::xlinks::ExternalRefChange::from_subtotal_patch(&patch, forward);
        Ok(TxCommit {
            label,
            focus,
            delta: TxDelta::RoomPatch {
                transaction: 0,
                patch: Arc::new(TxPatch::Subtotal(Box::new((*patch).clone()))),
                sheet_ids,
                ownership_conflict: false,
            },
            changes: TxChangeSet::default(),
            collab_sync: TxCollabSync::default(),
            effects: TxEffects {
                recalc: RecalcScope::Full,
                invalidate_deps: true,
                invalidate_render_caches: true,
                coord_changed: true,
                structural: true,
                detached_sources: false,
                revision_deltas: Default::default(),
                touched_sheets,
                new_focus: None,
                external_ref_changes,
            },
            delivery: TxDeliveryState::RemoteApplied,
            by_site: 0,
        })
    }

    fn execute_delete_band_rows_patch(
        wb: &mut Workbook,
        patch: &DeleteBandRowsPatch,
        forward: bool,
        label: String,
        focus: (usize, u32, u32),
    ) -> Result<TxCommit, TxError> {
        let unbound = |wb: &Workbook| {
            let is_unbound = |s: &&crate::external::Source| matches!(s.kind, crate::external::Kind::Unbound(_));
            wb.sources.iter().filter(is_unbound).count()
        };
        let unbound_before = unbound(wb);
        if !patch.apply_committed(wb, forward) {
            return Err(TxError::CollabRejected);
        }
        let external_ref_changes =
            crate::xlinks::ExternalRefChange::from_delete_band_rows_patch(patch, forward);
        Ok(TxCommit {
            label,
            focus,
            // The room commit handler records history once, so no patch clone is kept here.
            delta: TxDelta::DefinedNames { before: Vec::new(), after: Vec::new() },
            changes: TxChangeSet::default(),
            collab_sync: TxCollabSync::default(),
            effects: TxEffects {
                recalc: RecalcScope::Full,
                invalidate_deps: true,
                invalidate_render_caches: true,
                coord_changed: true,
                structural: true,
                detached_sources: unbound(wb) > unbound_before,
                revision_deltas: Default::default(),
                touched_sheets: patch.referenced_sheets(),
                new_focus: None,
                external_ref_changes,
            },
            delivery: TxDeliveryState::RemoteApplied,
            by_site: 0,
        })
    }

    fn execute_table(
        wb: &mut Workbook,
        intent: TableIntent,
        label: String,
        focus: (usize, u32, u32),
    ) -> Result<TxCommit, TxError> {
        match intent {
            TableIntent::ApplyRoomPatch { patch, forward } => {
                let touched_sheets = patch.referenced_sheets();
                let sheet_ids: Vec<(usize, u64)> = touched_sheets
                    .iter()
                    .filter_map(|&i| wb.sheets.get(i).map(|s| (i, s.identity)))
                    .collect();
                let deltas = patch
                    .apply_committed_with_deltas(wb, forward, true)
                    .ok_or(TxError::CollabRejected)?;
                let needs_recalc = patch.needs_recalc();
                Ok(TxCommit {
                    label,
                    focus,
                    delta: TxDelta::RoomPatch {
                        transaction: 0,
                        patch: Arc::new(TxPatch::Table(Box::new((*patch).clone()))),
                        sheet_ids,
                        ownership_conflict: false,
                    },
                    changes: TxChangeSet::default(),
                    collab_sync: TxCollabSync::default(),
                    effects: TxEffects {
                        recalc: if needs_recalc {
                            RecalcScope::Full
                        } else {
                            RecalcScope::None
                        },
                        invalidate_deps: needs_recalc,
                        invalidate_render_caches: true,
                        coord_changed: false,
                        structural: false,
                        detached_sources: false,
                        revision_deltas: Arc::new(deltas),
                        touched_sheets,
                        new_focus: None,
                        external_ref_changes: Vec::new(),
                    },
                    delivery: TxDeliveryState::RemoteApplied,
                    by_site: 0,
                })
            }
            local_intent => {
                let patch = TablePatch::prepare(wb, &local_intent).map_err(TxError::from)?;
                Self::execute_prepared_table_patch(wb, Arc::new(patch), label, focus)
            }
        }
    }

    fn execute_prepared_table_patch(
        wb: &mut Workbook,
        patch: Arc<TablePatch>,
        label: String,
        focus: (usize, u32, u32),
    ) -> Result<TxCommit, TxError> {
        let touched_sheets = patch.referenced_sheets();
        let sheet_ids: Vec<(usize, u64)> = touched_sheets
            .iter()
            .filter_map(|&i| wb.sheets.get(i).map(|s| (i, s.identity)))
            .collect();
        let deltas = patch
            .apply_committed_with_deltas(wb, true, true)
            .ok_or(TxError::CollabRejected)?;
        let needs_recalc = patch.needs_recalc();
        let (data, styles, ..) = classify_cell_deltas(&deltas, &[]);
        Ok(TxCommit {
            label,
            focus,
            delta: TxDelta::Table { patch, sheet_ids },
            changes: TxChangeSet {
                data,
                styles,
                meta: TxMetaChanges::default(),
            },
            collab_sync: TxCollabSync::default(),
            effects: TxEffects {
                recalc: if needs_recalc {
                    RecalcScope::Full
                } else {
                    RecalcScope::None
                },
                invalidate_deps: needs_recalc,
                invalidate_render_caches: true,
                coord_changed: false,
                structural: false,
                detached_sources: false,
                revision_deltas: Arc::new(deltas),
                touched_sheets,
                new_focus: None,
                external_ref_changes: Vec::new(),
            },
            delivery: TxDeliveryState::LocalCommitted,
            by_site: 0,
        })
    }

    fn execute_delete_row_intervals(
        wb: &mut Workbook,
        sheet_idx: usize,
        intervals: Vec<(u32, u32)>,
        label: String,
        focus: (usize, u32, u32),
    ) -> Result<TxCommit, TxError> {
        let patch = DeleteRowIntervalsPatch::prepare(wb, sheet_idx, intervals, Some(label.clone()))
            .map_err(|_| TxError::InvalidCellCoord)?;
        let summary_op = Structural::DeleteRows {
            at: patch.min_start_row(),
            n: patch.total_rows(),
        };
        let target_sheet = wb.sheets[sheet_idx].name.clone();
        let before = crate::undo::snapshot_structure(wb, sheet_idx, &summary_op);
        crate::structural::delete_row_intervals_wb(wb, sheet_idx, patch.intervals());
        wb.dirty = true;
        let detached_sources = before.detached_source(wb);
        let touched_sheets = structure_touched_sheets(&before, wb, sheet_idx);
        let after = before.capture_after(wb);
        let history = StructureHistory::record(before, after);
        Ok(TxCommit {
            label,
            focus,
            delta: TxDelta::Structure(history),
            changes: TxChangeSet::default(),
            collab_sync: TxCollabSync::default(),
            effects: TxEffects {
                recalc: RecalcScope::Full,
                invalidate_deps: true,
                invalidate_render_caches: true,
                coord_changed: true,
                structural: true,
                detached_sources,
                revision_deltas: Default::default(),
                touched_sheets,
                new_focus: None,
                external_ref_changes: vec![crate::xlinks::ExternalRefChange::DeleteRowIntervals {
                    target_sheet,
                    intervals: patch.intervals().to_vec(),
                    col_band: None,
                }],
            },
            delivery: TxDeliveryState::LocalCommitted,
            by_site: 0,
        })
    }

    fn execute_delete_band_row_intervals(
        wb: &mut Workbook,
        sheet_idx: usize,
        bands: Vec<crate::band_delete::BandRowIntervals>,
        label: String,
        focus: (usize, u32, u32),
    ) -> Result<TxCommit, TxError> {
        let summary = crate::band_delete::summary_shift(&bands).ok_or(TxError::NoOp)?;
        let target_sheet = wb.sheets[sheet_idx].name.clone();
        // Page-level snapshots keep undo independent of how many cells move.
        let mut before = crate::undo::snapshot_cell_shift(wb, sheet_idx, &summary);
        before.set_band_cols(bands.iter().map(|b| b.cols).collect());
        crate::band_delete::apply(wb, sheet_idx, &bands);
        wb.dirty = true;
        let detached_sources = before.detached_source(wb);
        let touched_sheets = structure_touched_sheets(&before, wb, sheet_idx);
        let after = before.capture_after(wb);
        let history = StructureHistory::record(before, after);
        let external_ref_changes = bands
            .into_iter()
            .filter(|b| !b.rows.is_empty())
            .map(|b| crate::xlinks::ExternalRefChange::DeleteRowIntervals {
                target_sheet: target_sheet.clone(),
                intervals: b.rows,
                col_band: Some(b.cols),
            })
            .collect();
        Ok(TxCommit {
            label,
            focus,
            delta: TxDelta::Structure(history),
            changes: TxChangeSet::default(),
            collab_sync: TxCollabSync::default(),
            effects: TxEffects {
                recalc: RecalcScope::Full,
                invalidate_deps: true,
                invalidate_render_caches: true,
                coord_changed: true,
                structural: true,
                detached_sources,
                revision_deltas: Default::default(),
                touched_sheets,
                new_focus: None,
                external_ref_changes,
            },
            delivery: TxDeliveryState::LocalCommitted,
            by_site: 0,
        })
    }

    fn execute_structural_with_cells(
        wb: &mut Workbook,
        sheet_idx: usize,
        op: Structural,
        writes: Vec<StyledCellWrite>,
        label: String,
        focus: (usize, u32, u32),
    ) -> Result<TxCommit, TxError> {
        let target_sheet = wb.sheets[sheet_idx].name.clone();
        let before = crate::undo::snapshot_structure(wb, sheet_idx, &op);
        crate::structural::apply_structural_wb(wb, sheet_idx, &op);
        let interned: Vec<(u32, u32, Option<Cell>, Option<u16>)> = writes
            .into_iter()
            .map(|w| {
                let sid = w.style.map(|st| wb.styles.intern(st));
                (w.row, w.col, w.cell, sid)
            })
            .collect();
        {
            let sh = wb.sheet_mut(sheet_idx);
            for (r, c, cell_opt, sid_opt) in interned {
                if let Some(cell) = cell_opt {
                    sh.set(r, c, cell);
                }
                if let Some(sid) = sid_opt {
                    sh.set_style(r, c, sid);
                }
            }
        }
        wb.dirty = true;
        let detached_sources = before.detached_source(wb);
        let touched_sheets = structure_touched_sheets(&before, wb, sheet_idx);
        let after = before.capture_after(wb);
        let history = StructureHistory::record(before, after);
        Ok(TxCommit {
            label,
            focus,
            delta: TxDelta::Structure(history),
            changes: TxChangeSet::default(),
            collab_sync: TxCollabSync::default(),
            effects: TxEffects {
                recalc: RecalcScope::Full,
                invalidate_deps: true,
                invalidate_render_caches: true,
                coord_changed: true,
                structural: true,
                detached_sources,
                revision_deltas: Default::default(),
                touched_sheets,
                new_focus: None,
                external_ref_changes: vec![crate::xlinks::ExternalRefChange::from_structural(
                    target_sheet,
                    sheet_idx,
                    &op,
                )],
            },
            delivery: TxDeliveryState::LocalCommitted,
            by_site: 0,
        })
    }

    fn execute_insert_copied_axis(
        wb: &mut Workbook,
        intent: InsertCopiedAxisIntent,
        label: String,
        focus: (usize, u32, u32),
    ) -> Result<TxCommit, TxError> {
        let InsertCopiedAxisIntent {
            sheet: sheet_idx,
            is_col,
            target,
            count,
            mut cells,
            inputs,
            source_styles,
            style_runs,
            merges,
            axis_sizes,
            axis_styles,
            clear_source,
        } = intent;
        let op = if is_col {
            Structural::InsertCols {
                at: target,
                n: count,
            }
        } else {
            Structural::InsertRows {
                at: target,
                n: count,
            }
        };
        let mut before = crate::undo::snapshot_structure(wb, sheet_idx, &op);
        if let Some((src_si, _)) = &clear_source
            && *src_si != sheet_idx
        {
            before.include_extra_sheet(wb, *src_si);
        }
        crate::structural::apply_structural_wb(wb, sheet_idx, &op);
        if let Some((source, indices)) = &clear_source
            && *source != sheet_idx
        {
            crate::transfer::AxisInputs::retarget_cut(
                wb, &mut before, *source, sheet_idx, indices, target, is_col, &mut cells,
            );
        }
        let interned_axis_styles: Vec<(u32, u16)> = axis_styles
            .into_iter()
            .map(|(idx, sid)| (idx, wb.styles.import_sparse_style(&source_styles, sid)))
            .collect();
        let interned_style_runs: Vec<(u32, u32, u32, u32, u16)> = style_runs
            .into_iter()
            .map(|(r1, c1, r2, c2, sid)| (r1, c1, r2, c2, wb.styles.import_sparse_style(&source_styles, sid)))
            .collect();
        let interned_cells: Vec<(u32, u32, Option<Cell>, Option<u16>)> = cells
            .into_iter()
            .map(|w| {
                let sid = w.style.map(|st| wb.styles.intern(st));
                (w.row, w.col, w.cell, sid)
            })
            .collect();
        {
            let sh = wb.sheet_mut(sheet_idx);
            for (idx, sid) in interned_axis_styles {
                if is_col { sh.set_col_style(idx, sid); } else { sh.set_row_style(idx, sid); }
            }
            for (r1, c1, r2, c2, sid) in interned_style_runs {
                sh.set_explicit_style_rect(r1, c1, r2, c2, sid);
            }
            for (r, c, cell_opt, sid_opt) in interned_cells {
                if let Some(cell) = cell_opt {
                    sh.set(r, c, cell);
                }
                if let Some(sid) = sid_opt {
                    sh.set_style(r, c, sid);
                }
            }
            for (r1, c1, r2, c2) in merges {
                if r1 <= r2
                    && c1 <= c2
                    && r2 < crate::sync::MAX_ROWS
                    && c2 < crate::sync::MAX_COLS
                    && (r1 < r2 || c1 < c2)
                {
                    sh.merge_range(r1, c1, r2, c2);
                }
            }
            // After the structural shift and all cell writes, before the undo
            // snapshot and any recalculation can see cached results as inputs.
            inputs.install(sh);
        }
        crate::structural::apply_axis_sizes(wb, sheet_idx, is_col, &axis_sizes);

        if let Some((src_si, src_indices)) = clear_source
            && src_si != sheet_idx
            && let Some(src_sh) = wb.sheets.get_mut(src_si)
        {
            let idx_set: std::collections::HashSet<u32> = src_indices.iter().copied().collect();
            if let Some((ur1, uc1, ur2, uc2)) = src_sh.used_bounds() {
                let mut to_clear = Vec::new();
                if is_col {
                    for &sc in &src_indices {
                        if sc < uc1 || sc > uc2 {
                            continue;
                        }
                        for (cr, _) in src_sh.iter_rect_views((ur1, sc, ur2, sc)) {
                            to_clear.push((cr.row, cr.col));
                        }
                    }
                } else {
                    for &sr in &src_indices {
                        if sr < ur1 || sr > ur2 {
                            continue;
                        }
                        for (cr, _) in src_sh.iter_rect_views((sr, uc1, sr, uc2)) {
                            to_clear.push((cr.row, cr.col));
                        }
                    }
                }
                for (r, c) in to_clear {
                    src_sh.remove(r, c);
                }
            }
            // Clear the exact selected axis runs, including styled empty cells
            // outside used_bounds. A clear is inheritance, never a new zero.
            for run in src_indices.chunk_by(|a, b| a.checked_add(1) == Some(*b)) {
                let (first, last) = (run[0], run[run.len() - 1]);
                if is_col {
                    src_sh.clear_explicit_styles_in_rect(0, first, crate::sync::MAX_ROWS-1, last);
                } else {
                    src_sh.clear_explicit_styles_in_rect(first, 0, last, crate::sync::MAX_COLS - 1);
                }
            }
            for &idx in &src_indices {
                if is_col && src_sh.col_styles.contains_key(&idx) {
                    src_sh.set_col_style(idx, 0);
                } else if !is_col && src_sh.row_styles.contains_key(&idx) {
                    src_sh.set_row_style(idx, 0);
                }
            }
            let prev_merges = src_sh.merges.len();
            src_sh.merges.retain(|&(a, b, c, d)| {
                if is_col {
                    !(b..=d).any(|col| idx_set.contains(&col))
                } else {
                    !(a..=c).any(|row| idx_set.contains(&row))
                }
            });
            if src_sh.merges.len() != prev_merges {
                src_sh.merges_dirty = true;
            }
            src_sh.styles_dirty = true;
        }

        let target_sheet = wb.sheets[sheet_idx].name.clone();
        wb.dirty = true;
        let detached_sources = before.detached_source(wb);
        let touched_sheets = structure_touched_sheets(&before, wb, sheet_idx);
        let after = before.capture_after(wb);
        let history = StructureHistory::record(before, after);
        Ok(TxCommit {
            label,
            focus,
            delta: TxDelta::Structure(history),
            changes: TxChangeSet::default(),
            collab_sync: TxCollabSync::default(),
            effects: TxEffects {
                recalc: RecalcScope::Full,
                invalidate_deps: true,
                invalidate_render_caches: true,
                coord_changed: true,
                structural: true,
                detached_sources,
                revision_deltas: Default::default(),
                touched_sheets,
                new_focus: None,
                external_ref_changes: vec![crate::xlinks::ExternalRefChange::from_structural(
                    target_sheet,
                    sheet_idx,
                    &op,
                )],
            },
            delivery: TxDeliveryState::LocalCommitted,
            by_site: 0,
        })
    }

    fn execute_delete_col_intervals(
        wb: &mut Workbook,
        sheet_idx: usize,
        intervals: Vec<(u32, u32)>,
        label: String,
        focus: (usize, u32, u32),
    ) -> Result<TxCommit, TxError> {
        let coalesced =
            crate::structural::validate_delete_col_intervals_on_workbook(wb, sheet_idx, &intervals)
                .map_err(|_| TxError::InvalidCellCoord)?;
        let target_sheet = wb.sheets[sheet_idx].name.clone();
        let min_col = coalesced.first().map_or(0, |&(lo, _)| lo);
        let total_cols: u32 = coalesced
            .iter()
            .fold(0u32, |acc, &(lo, hi)| acc.saturating_add(hi - lo + 1));
        let summary_op = Structural::DeleteCols {
            at: min_col,
            n: total_cols,
        };
        let before = crate::undo::snapshot_structure(wb, sheet_idx, &summary_op);
        crate::structural::delete_col_intervals_wb(wb, sheet_idx, &coalesced);
        wb.dirty = true;
        let detached_sources = before.detached_source(wb);
        let touched_sheets = structure_touched_sheets(&before, wb, sheet_idx);
        let after = before.capture_after(wb);
        let history = StructureHistory::record(before, after);
        Ok(TxCommit {
            label,
            focus,
            delta: TxDelta::Structure(history),
            changes: TxChangeSet::default(),
            collab_sync: TxCollabSync::default(),
            effects: TxEffects {
                recalc: RecalcScope::Full,
                invalidate_deps: true,
                invalidate_render_caches: true,
                coord_changed: true,
                structural: true,
                detached_sources,
                revision_deltas: Default::default(),
                touched_sheets,
                new_focus: None,
                external_ref_changes: vec![crate::xlinks::ExternalRefChange::DeleteColIntervals {
                    target_sheet,
                    intervals: coalesced,
                }],
            },
            delivery: TxDeliveryState::LocalCommitted,
            by_site: 0,
        })
    }

    fn execute_delete_row_intervals_patch(
        wb: &mut Workbook,
        patch: Arc<DeleteRowIntervalsPatch>,
        label: String,
        focus: (usize, u32, u32),
    ) -> Result<TxCommit, TxError> {
        let touched_sheets = patch.referenced_sheets();
        let sheet_ids: Vec<(usize, u64)> = touched_sheets
            .iter()
            .filter_map(|&i| wb.sheets.get(i).map(|s| (i, s.identity)))
            .collect();
        if !patch.apply_committed(wb, true) {
            return Err(TxError::CollabRejected);
        }
        let external_ref_changes =
            crate::xlinks::ExternalRefChange::from_delete_row_intervals_patch(&patch)
                .into_iter()
                .collect();
        Ok(TxCommit {
            label,
            focus,
            delta: TxDelta::RoomPatch {
                transaction: 0,
                patch: Arc::new(TxPatch::DeleteRowIntervals((*patch).clone())),
                sheet_ids,
                ownership_conflict: false,
            },
            changes: TxChangeSet::default(),
            collab_sync: TxCollabSync::default(),
            effects: TxEffects {
                recalc: RecalcScope::Full,
                invalidate_deps: true,
                invalidate_render_caches: true,
                coord_changed: true,
                structural: true,
                detached_sources: false,
                revision_deltas: Default::default(),
                touched_sheets,
                new_focus: None,
                external_ref_changes,
            },
            delivery: TxDeliveryState::RemoteApplied,
            by_site: 0,
        })
    }

    fn execute_delete_canvas_objects(
        wb: &mut Workbook,
        sheet: usize,
        charts: Vec<usize>,
        pictures: Vec<usize>,
        shapes: Vec<usize>,
        label: String,
        focus: (usize, u32, u32),
    ) -> Result<TxCommit, TxError> {
        validate_delete_canvas_objects(wb, sheet, &charts, &pictures, &shapes)?;
        let plan = crate::canvas_sync::CanvasDeletePlan::new(&wb.sheets[sheet], &charts, &pictures, &shapes)
            .ok_or(TxError::CollabRejected)?;
        // Hydrate lazy disk-backed pictures being deleted before removing them so
        // `Delete -> Slim & Save -> Undo -> Save` never loses their bytes.
        let mut hydrated_deleted_pics: std::collections::HashMap<String, std::sync::Arc<Vec<u8>>> =
            std::collections::HashMap::new();
        if !pictures.is_empty() {
            let need_parts: Vec<String> = pictures
                .iter()
                .filter_map(|&pi| wb.sheets[sheet].pictures.get(pi))
                .filter(|p| p.data.is_none() && !p.part.is_empty())
                .map(|p| p.part.clone())
                .collect();
            if !need_parts.is_empty()
                && let Some(mut zip_src) = wb.open_media_zip_source()
            {
                let max_bytes = crate::sync::MAX_MEDIA_ASSET_BYTES as usize;
                for part in need_parts {
                    if !hydrated_deleted_pics.contains_key(&part)
                        && let Some(bytes) = zip_src.read_part(&part, max_bytes)
                    {
                        hydrated_deleted_pics.insert(part, std::sync::Arc::new(bytes));
                    }
                }
            }
        }
        let sh = &mut wb.sheets[sheet];
        let chart_edit = plan.charts_changed.then(|| {
            let charts_after: crate::model::SharedList<crate::charts::Chart> = plan.charts_after.into();
            let edit = ChartUndoEdit {
                sheet,
                charts_before: std::mem::replace(&mut sh.charts, charts_after.clone()),
                charts_after,
                deleted_before: std::mem::replace(&mut sh.deleted_charts, plan.deleted_charts_after.clone()),
                deleted_after: plan.deleted_charts_after,
            };
            sh.charts_dirty = true;
            edit
        });
        let picture_edit = (!pictures.is_empty()).then(|| {
            let mut before = std::mem::replace(&mut sh.pictures, plan.pictures_after.clone());
            if !hydrated_deleted_pics.is_empty() {
                for &pi in &pictures {
                    if let Some(pic) = before.get_mut(pi)
                        && pic.data.is_none()
                        && let Some(bytes) = hydrated_deleted_pics.get(&pic.part)
                    {
                        pic.data = Some(std::sync::Arc::clone(bytes));
                    }
                }
            }
            let edit = PictureEdit {
                sheet,
                before,
                after: plan.pictures_after,
                chart_depths: Vec::new(),
            };
            sh.pictures_dirty = true;
            edit
        });
        let shape_edit = (!shapes.is_empty()).then(|| {
            let edit = ShapeEdit {
                sheet,
                before: std::mem::replace(&mut sh.textboxes, plan.shapes_after.clone()),
                after: plan.shapes_after,
            };
            sh.textboxes_dirty = true;
            edit
        });
        wb.dirty = true;
        Ok(TxCommit::from_canvas(
            label,
            focus,
            CanvasUndoEdit {
                sheet,
                charts: chart_edit,
                pictures: picture_edit,
                shapes: shape_edit,
            },
        ))
    }

    fn execute_canvas_objects(
        wb: &mut Workbook,
        patch: Arc<CanvasObjectsPatch>,
        forward: bool,
        label: String,
        focus: (usize, u32, u32),
    ) -> Result<TxCommit, TxError> {
        let touched_sheets = patch.referenced_sheets();
        let sheet_ids: Vec<(usize, u64)> = touched_sheets
            .iter()
            .filter_map(|&i| wb.sheets.get(i).map(|s| (i, s.identity)))
            .collect();
        if !patch.apply_committed(wb, forward) {
            return Err(TxError::CollabRejected);
        }
        let cells = patch.cell_coords();
        let invalidate_deps = !cells.is_empty();
        Ok(TxCommit {
            label,
            focus,
            delta: TxDelta::RoomPatch {
                transaction: 0,
                patch: Arc::new(TxPatch::CanvasObjects(Box::new((*patch).clone()))),
                sheet_ids,
                ownership_conflict: false,
            },
            changes: TxChangeSet::default(),
            collab_sync: TxCollabSync::default(),
            effects: TxEffects {
                recalc: if invalidate_deps { RecalcScope::Cells(cells) } else { RecalcScope::None },
                invalidate_deps,
                invalidate_render_caches: true,
                coord_changed: false,
                structural: false,
                detached_sources: false,
                revision_deltas: Default::default(),
                touched_sheets,
                new_focus: None,
                external_ref_changes: Vec::new(),
            },
            delivery: TxDeliveryState::RemoteApplied,
            by_site: 0,
        })
    }

    fn execute_transform(
        wb: &mut Workbook,
        tx: CoordTransform,
        label: String,
        focus: (usize, u32, u32),
        inherit_borders: bool,
    ) -> Result<TxCommit, TxError> {
        match tx {
            CoordTransform::AxisShift {
                sheet_idx,
                band: Some(_),
                ..
            } => {
                let Some(op) = tx.as_cell_shift() else {
                    return Err(TxError::Conflict(CellShiftConflict::InvalidTarget));
                };
                Self::execute_cell_shift(wb, sheet_idx, op, label, focus)
            }
            CoordTransform::AxisShift {
                sheet_idx,
                axis,
                at,
                n,
                delete,
                band: None,
            } => {
                let target_sheet = wb.sheets[sheet_idx].name.clone();
                let op = match (axis, delete) {
                    (Axis::Row, false) => Structural::InsertRows { at, n },
                    (Axis::Row, true) => Structural::DeleteRows { at, n },
                    (Axis::Col, false) => Structural::InsertCols { at, n },
                    (Axis::Col, true) => Structural::DeleteCols { at, n },
                };
                let before = crate::undo::snapshot_structure(wb, sheet_idx, &op);
                crate::structural::apply_axis_edit(wb, sheet_idx, &op, inherit_borders);
                wb.dirty = true;
                let detached_sources = before.detached_source(wb);
                let touched_sheets = structure_touched_sheets(&before, wb, sheet_idx);
                let after = before.capture_after(wb);
                let history = StructureHistory::record(before, after);
                Ok(TxCommit {
                    label,
                    focus,
                    delta: TxDelta::Structure(history),
                    changes: TxChangeSet::default(),
                    collab_sync: TxCollabSync::default(),
                    effects: TxEffects {
                        recalc: RecalcScope::Full,
                        invalidate_deps: true,
                        invalidate_render_caches: true,
                        coord_changed: true,
                        structural: true,
                        detached_sources,
                        revision_deltas: Default::default(),
                        touched_sheets,
                        new_focus: None,
                        external_ref_changes: vec![crate::xlinks::ExternalRefChange::Transform {
                            target_sheet,
                            transform: CoordTransform::AxisShift {
                                sheet_idx,
                                axis,
                                at,
                                n,
                                delete,
                                band: None,
                            },
                        }],
                    },
                    delivery: TxDeliveryState::LocalCommitted,
                    by_site: 0,
                })
            }
            CoordTransform::AxisPermute {
                sheet_idx,
                axis,
                from,
                n,
                at,
            } => {
                let target_sheet = wb.sheets[sheet_idx].name.clone();
                let mv = AxisMove { axis, from, n, at };
                let before = crate::undo::snapshot_axis_permute(wb, sheet_idx, mv);
                crate::structural::move_axis_wb(wb, sheet_idx, mv);
                wb.dirty = true;
                let detached_sources = before.detached_source(wb);
                let touched_sheets = structure_touched_sheets(&before, wb, sheet_idx);
                let after = before.capture_after(wb);
                let history = StructureHistory::record(before, after);
                Ok(TxCommit {
                    label,
                    focus,
                    delta: TxDelta::Structure(history),
                    changes: TxChangeSet::default(),
                    collab_sync: TxCollabSync::default(),
                    effects: TxEffects {
                        recalc: RecalcScope::Full,
                        invalidate_deps: true,
                        invalidate_render_caches: true,
                        coord_changed: true,
                        structural: true,
                        detached_sources,
                        revision_deltas: Default::default(),
                        touched_sheets,
                        new_focus: None,
                        external_ref_changes: vec![crate::xlinks::ExternalRefChange::Transform {
                            target_sheet,
                            transform: CoordTransform::AxisPermute {
                                sheet_idx,
                                axis,
                                from,
                                n,
                                at,
                            },
                        }],
                    },
                    delivery: TxDeliveryState::LocalCommitted,
                    by_site: 0,
                })
            }
            CoordTransform::MultiInsert {
                sheet_idx,
                axis,
                mut positions,
            } => {
                let target_sheet = wb.sheets[sheet_idx].name.clone();
                positions.sort_unstable();
                let first = positions[0];
                let earliest = match axis {
                    Axis::Row => Structural::InsertRows { at: first, n: 1 },
                    Axis::Col => Structural::InsertCols { at: first, n: 1 },
                };
                let before = crate::undo::snapshot_structure(wb, sheet_idx, &earliest);
                match axis {
                    Axis::Row => {
                        crate::structural::insert_rows_at_positions(wb, sheet_idx, &positions, inherit_borders);
                    }
                    Axis::Col => {
                        crate::structural::insert_cols_at_positions(wb, sheet_idx, &positions, inherit_borders);
                    }
                }
                wb.dirty = true;
                let detached_sources = before.detached_source(wb);
                let touched_sheets = structure_touched_sheets(&before, wb, sheet_idx);
                let after = before.capture_after(wb);
                let history = StructureHistory::record(before, after);
                Ok(TxCommit {
                    label,
                    focus,
                    delta: TxDelta::Structure(history),
                    changes: TxChangeSet::default(),
                    collab_sync: TxCollabSync::default(),
                    effects: TxEffects {
                        recalc: RecalcScope::Full,
                        invalidate_deps: true,
                        invalidate_render_caches: true,
                        coord_changed: true,
                        structural: true,
                        detached_sources,
                        revision_deltas: Default::default(),
                        touched_sheets,
                        new_focus: None,
                        external_ref_changes: vec![crate::xlinks::ExternalRefChange::Transform {
                            target_sheet,
                            transform: CoordTransform::MultiInsert {
                                sheet_idx,
                                axis,
                                positions,
                            },
                        }],
                    },
                    delivery: TxDeliveryState::LocalCommitted,
                    by_site: 0,
                })
            }
        }
    }

    fn execute_cell_shift(
        wb: &mut Workbook,
        sheet_idx: usize,
        op: CellShift,
        label: String,
        focus: (usize, u32, u32),
    ) -> Result<TxCommit, TxError> {
        // 1. Snapshot metadata only when metadata exists on the workbook.
        let before_meta = crate::undo::snapshot_cell_shift_if_metadata(wb, sheet_idx, &op);

        // 2. Capture O(pages) CoW references only for stores `op.apply` can actually
        //    mutate: the target sheet's cells + styles, and foreign sheets whose pages
        //    may hold cross-sheet formulas. Foreign `CellStyles` are never mutated by
        //    `CellShift::apply`.
        let target_name = wb.sheets[sheet_idx].name.as_str();
        let before_dynamic = wb.sheets[sheet_idx].dynamic_formula_declarations().clone();
        let manual_ray = if wb.calc_manual { op.moving_ray() } else { None };
        let before_stores: Vec<_> = wb
            .sheets
            .iter()
            .enumerate()
            .map(|(idx, sh)| {
                let cell_ver = sh.cells().version.clone();
                let style_ver = sh.styles.version.clone();
                if idx == sheet_idx {
                    (Some(sh.cells().clone()), Some(sh.styles.clone()), cell_ver, style_ver)
                } else {
                    let same_name = sh.name.eq_ignore_ascii_case(target_name);
                    let may_rewrite = sh.cells().iter_pages().any(|(_, p)| {
                        p.may_have_formula && (same_name || p.may_have_qualified_formula)
                    });
                    (may_rewrite.then(|| sh.cells().clone()), None, cell_ver, style_ver)
                }
            })
            .collect();

        // 3. Apply the partial-band cell shift + unified workbook reference rewrite.
        if !op.apply(wb, sheet_idx) {
            return Err(TxError::Conflict(CellShiftConflict::InvalidTarget));
        }
        wb.dirty = true;

        // 4. Derive exact sorted CellDeltas across every sheet whose cells/styles changed.
        let mut deltas: Vec<CellDelta> = Vec::new();
        let mut touched_sheets: Vec<usize> = vec![sheet_idx];
        for (idx, (before_cells, before_styles, before_cell_ver, before_style_ver)) in
            before_stores.iter().enumerate()
        {
            let after_sheet = &wb.sheets[idx];
            let Some(before_cells) = before_cells else {
                debug_assert_eq!(after_sheet.cells().version, *before_cell_ver);
                debug_assert_eq!(after_sheet.styles.version, *before_style_ver);
                continue;
            };
            let styles_changed = match before_styles {
                Some(bs) => bs.version != after_sheet.styles.version,
                None => {
                    debug_assert_eq!(after_sheet.styles.version, *before_style_ver);
                    false
                }
            };
            let dynamic_changed =
                idx == sheet_idx && before_dynamic != *after_sheet.dynamic_formula_declarations();
            if before_cells.version == after_sheet.cells().version
                && !styles_changed
                && !dynamic_changed
            {
                continue;
            }
            let mut touched = CellJournal::default();
            if before_cells.version != after_sheet.cells().version {
                before_cells.diff_into_journal(after_sheet.cells(), &mut touched);
                if let Some(ray) = manual_ray.filter(|_| idx == sheet_idx) {
                    for key in CellShift::shifted_manual_results(before_cells, after_sheet, ray) {
                        touched.insert(key);
                    }
                }
            }
            if let Some(bs) = before_styles.as_ref().filter(|_| styles_changed) {
                bs.diff_into_journal(&after_sheet.styles, &mut touched);
            }
            if dynamic_changed {
                let after_dynamic = after_sheet.dynamic_formula_declarations();
                for &k in before_dynamic.symmetric_difference(after_dynamic) {
                    touched.insert(k);
                }
            }
            if touched.is_empty() {
                continue;
            }
            let mut coords: Vec<CellRef> = touched.iter().collect();
            coords.sort_unstable();
            let mut sheet_had_delta = false;
            for key in coords {
                let (r, c) = (key.row, key.col);
                let before = before_cells
                    .get(r, c)
                    .map(|cell| cell.into_owned())
                    .unwrap_or_default();
                let after = after_sheet
                    .get(r, c)
                    .map(|cell| cell.into_owned())
                    .unwrap_or_default();
                // Partial cell shifts never mutate row_styles/col_styles or foreign styles.
                let after_style = after_sheet.style_of(r, c);
                let before_style = match before_styles {
                    Some(bs) => crate::undo::effective_snapshot_style(
                        bs,
                        &after_sheet.row_styles,
                        &after_sheet.col_styles,
                        r,
                        c,
                    ),
                    None => after_style,
                };
                let now_dyn = after_sheet.is_declared_dynamic_formula(r, c);
                // On other sheets references are rewritten in place. Replacing
                // the input during replay would otherwise drop that declaration.
                let was_dyn = if idx == sheet_idx {
                    before_dynamic.contains(&key)
                } else {
                    now_dyn
                };
                if crate::undo::undo_values_eq(&before.value, &after.value)
                    && before.formula == after.formula
                    && before_style == after_style
                    && was_dyn == now_dyn
                {
                    continue;
                }
                sheet_had_delta = true;
                deltas.push(CellDelta {
                    dynamic: (was_dyn || now_dyn || before.formula.is_some() || after.formula.is_some())
                        .then_some((was_dyn, now_dyn)),
                    sheet: idx,
                    row: r,
                    col: c,
                    before,
                    after,
                    before_style,
                    after_style,
                });
            }
            if sheet_had_delta && idx != sheet_idx {
                touched_sheets.push(idx);
            }
        }

        let detached_sources = before_meta
            .as_ref()
            .is_some_and(|snapshot| snapshot.detached_source(wb));
        let (data, styles, sync_cells, sync_styles) = classify_cell_deltas(&deltas, &[]);
        let changes = TxChangeSet {
            data,
            styles,
            meta: TxMetaChanges::default(),
        };
        let collab_sync = TxCollabSync {
            cells: sync_cells,
            styles: sync_styles,
            ..TxCollabSync::default()
        };

        const MAX_INCREMENTAL_SHIFT_RECALC_KEYS: usize = 500_000;
        let cell_shift_recalc_scope =
            |deltas: &[CellDelta], force_full: bool| -> (RecalcScope, bool) {
                if force_full || deltas.len() > MAX_INCREMENTAL_SHIFT_RECALC_KEYS {
                    return (RecalcScope::Full, true);
                }
                if deltas.is_empty() {
                    return (RecalcScope::None, false);
                }
                let mut keys: Vec<(usize, u32, u32)> =
                    deltas.iter().map(|d| (d.sheet, d.row, d.col)).collect();
                keys.sort_unstable();
                keys.dedup();
                (RecalcScope::Cells(keys), false)
            };

        let external_ref_changes = vec![crate::xlinks::ExternalRefChange::Transform {
            target_sheet: wb.sheets[sheet_idx].name.clone(),
            transform: CoordTransform::from_cell_shift(sheet_idx, &op),
        }];
        if let Some(before) = before_meta.filter(|s| s.cell_shift_changed_metadata(wb)) {
            let (recalc, invalidate_deps) = cell_shift_recalc_scope(
                &deltas,
                wb.precision_as_displayed || before.names_changed(wb),
            );
            touched_sheets.extend(before.foreign_sheets());
            touched_sheets.sort_unstable();
            touched_sheets.dedup();
            let after = before.capture_after(wb);
            let history = StructureHistory::record(before, after);
            deltas.shrink_to_fit();
            Ok(TxCommit {
                label,
                focus,
                delta: TxDelta::Structure(history),
                changes,
                collab_sync,
                effects: TxEffects {
                    recalc,
                    invalidate_deps,
                    invalidate_render_caches: true,
                    coord_changed: true,
                    structural: true,
                    detached_sources,
                    revision_deltas: Arc::new(deltas),
                    touched_sheets,
                    new_focus: None,
                    external_ref_changes,
                },
                delivery: TxDeliveryState::LocalCommitted,
                by_site: 0,
            })
        } else {
            let (recalc, invalidate_deps) =
                cell_shift_recalc_scope(&deltas, wb.precision_as_displayed);
            touched_sheets.sort_unstable();
            touched_sheets.dedup();
            let mut id_indices: Vec<usize> = deltas
                .chunk_by(|a, b| a.sheet == b.sheet)
                .map(|group| group[0].sheet)
                .collect();
            id_indices.push(sheet_idx);
            id_indices.sort_unstable();
            id_indices.dedup();
            let sheet_ids = id_indices
                .into_iter()
                .map(|idx| (idx, wb.sheets[idx].identity))
                .collect();
            deltas.shrink_to_fit();
            let deltas = Arc::new(deltas);
            Ok(TxCommit {
                label,
                focus,
                delta: TxDelta::SparseShift {
                    deltas: Arc::clone(&deltas),
                    sheet_ids,
                    focus_sheet: sheet_idx,
                    manual_ray,
                },
                changes,
                collab_sync,
                effects: TxEffects {
                    recalc,
                    invalidate_deps,
                    invalidate_render_caches: true,
                    coord_changed: true,
                    structural: false,
                    detached_sources,
                    revision_deltas: deltas,
                    touched_sheets,
                    new_focus: None,
                    external_ref_changes,
                },
                delivery: TxDeliveryState::LocalCommitted,
                by_site: 0,
            })
        }
    }

    fn execute_sheet_tab(
        wb: &mut Workbook,
        tab: SheetTabIntent,
        label: String,
        focus: (usize, u32, u32),
    ) -> Result<TxCommit, TxError> {
        use crate::sync::{SheetMetaKind, SheetTabSync};
        match tab {
            SheetTabIntent::Append { sheet } => {
                let index = wb.sheets.len();
                let tab_name = sheet.name.clone();
                if !crate::sheet_ops::insert_sheet(wb, index, *sheet) {
                    return Err(TxError::InvalidSheetName);
                }
                let identity = wb.sheets[index].identity;
                let meta = vec![(index, SheetMetaKind::SheetTab(SheetTabSync::Add { name: tab_name }))];
                Ok(TxCommit {
                    label,
                    focus,
                    delta: TxDelta::SheetTab {
                        index,
                        identity,
                        previous_focus: focus,
                        change: SheetTabChange::Append { removed: None },
                    },
                    changes: TxChangeSet {
                        meta: TxMetaChanges {
                            sheet_meta: meta.clone(),
                            ..TxMetaChanges::default()
                        },
                        ..TxChangeSet::default()
                    },
                    collab_sync: TxCollabSync {
                        meta,
                        ..TxCollabSync::default()
                    },
                    effects: TxEffects {
                        recalc: RecalcScope::Full,
                        invalidate_deps: true,
                        invalidate_render_caches: true,
                        coord_changed: true,
                        structural: true,
                        detached_sources: false,
                        revision_deltas: Default::default(),
                        touched_sheets: vec![index],
                        new_focus: Some((index, 0, 0)),
                        external_ref_changes: Vec::new(),
                    },
                    delivery: TxDeliveryState::LocalCommitted,
                    by_site: 0,
                })
            }
            SheetTabIntent::AppendMany { sheets } => {
                let index = wb.sheets.len();
                let count = sheets.len();
                if count == 0 || !crate::sheet_ops::insert_sheets(wb, index, sheets) {
                    return Err(TxError::InvalidSheetName);
                }
                let identities: Vec<u64> = wb.sheets[index..].iter().map(|s| s.identity).collect();
                let meta: Vec<_> = wb.sheets[index..]
                    .iter()
                    .enumerate()
                    .map(|(i, s)| {
                        let add = SheetTabSync::Add { name: s.name.clone() };
                        (index + i, SheetMetaKind::SheetTab(add))
                    })
                    .collect();
                Ok(TxCommit {
                    label,
                    focus,
                    delta: TxDelta::SheetTab {
                        index,
                        identity: identities[0],
                        previous_focus: focus,
                        change: SheetTabChange::AppendMany { identities, removed: Vec::new() },
                    },
                    changes: TxChangeSet {
                        meta: TxMetaChanges {
                            sheet_meta: meta.clone(),
                            ..TxMetaChanges::default()
                        },
                        ..TxChangeSet::default()
                    },
                    collab_sync: TxCollabSync {
                        meta,
                        ..TxCollabSync::default()
                    },
                    effects: TxEffects {
                        recalc: RecalcScope::Full,
                        invalidate_deps: true,
                        invalidate_render_caches: true,
                        coord_changed: true,
                        structural: true,
                        detached_sources: false,
                        revision_deltas: Default::default(),
                        touched_sheets: (index..index + count).collect(),
                        new_focus: Some((index, 0, 0)),
                        external_ref_changes: Vec::new(),
                    },
                    delivery: TxDeliveryState::LocalCommitted,
                    by_site: 0,
                })
            }
            SheetTabIntent::Insert { index, sheet } => {
                let tab_name = sheet.name.clone();
                if !crate::sheet_ops::insert_sheet(wb, index, *sheet) {
                    return Err(TxError::InvalidSheetName);
                }
                let identity = wb.sheets[index].identity;
                let meta = vec![(index, SheetMetaKind::SheetTab(SheetTabSync::Add { name: tab_name }))];
                Ok(TxCommit {
                    label,
                    focus,
                    delta: TxDelta::SheetTab {
                        index,
                        identity,
                        previous_focus: focus,
                        change: SheetTabChange::Insert { removed: None, pivots: DeletedSheetPivots::default() },
                    },
                    changes: TxChangeSet {
                        meta: TxMetaChanges {
                            sheet_meta: meta.clone(),
                            ..TxMetaChanges::default()
                        },
                        ..TxChangeSet::default()
                    },
                    collab_sync: TxCollabSync {
                        meta,
                        ..TxCollabSync::default()
                    },
                    effects: TxEffects {
                        recalc: RecalcScope::Full,
                        invalidate_deps: true,
                        invalidate_render_caches: true,
                        coord_changed: true,
                        structural: true,
                        detached_sources: false,
                        revision_deltas: Default::default(),
                        touched_sheets: vec![index],
                        new_focus: Some((index, 0, 0)),
                        external_ref_changes: Vec::new(),
                    },
                    delivery: TxDeliveryState::LocalCommitted,
                    by_site: 0,
                })
            }
            SheetTabIntent::Replace { index, mut sheet } => {
                if index >= wb.sheets.len() {
                    return Err(TxError::InvalidSheet);
                }
                if !crate::sheet_ops::valid_name(wb, Some(index), &sheet.name)
                    || !wb.sheets[index].name.eq_ignore_ascii_case(&sheet.name)
                {
                    return Err(TxError::InvalidSheetName);
                }
                let target_id = wb.sheets[index].identity;
                if wb.sheets[index]
                    .protection
                    .as_ref()
                    .is_some_and(|p| p.sheet)
                {
                    return Err(TxError::WriteBlocked);
                }
                if wb.pivots.iter().any(|p| p.target_sheet == index)
                    || wb.external_pivots.iter().any(|p| p.sheet_id == target_id)
                {
                    return Err(TxError::Conflict(CellShiftConflict::Pivot));
                }
                if sheet.is_hidden()
                    && !wb
                        .sheets
                        .iter()
                        .enumerate()
                        .any(|(i, s)| i != index && !s.is_hidden())
                {
                    return Err(TxError::CannotDeleteLastSheet);
                }
                // 原位保留工作表身份、BIFF8 原槽位与精确名称，防止破坏跨表公式/透视表源引用/切片器/视图与 .xls 原包保存。
                sheet.identity = target_id;
                sheet.name = wb.sheets[index].name.clone();
                let old = &wb.sheets[index];
                if old.biff8_origin.is_some() {
                    // .xls 原位保存不能改默认行高列宽，沿用原表的值。
                    sheet.rows.set_default(old.rows.default_size());
                    sheet.cols.set_default(old.cols.default_size());
                    // 其余元数据也相同才能继续占用原槽位，否则按删旧建新保存。
                    sheet.biff8_origin = old
                        .biff8_origin
                        .filter(|_| crate::xlsx::same_biff8_unchanged_metadata(old, &sheet));
                } else {
                    // 新表的“未改动”标记与原文件部件无关，保存时必须整表重写。
                    crate::xlsx::rewrite_shared_sheet(&mut sheet);
                }
                let old_sheet = std::mem::replace(&mut wb.sheets[index], *sheet);
                wb.calc_pending_sheets.remove(&index);
                wb.dirty = true;
                wb.bump_coord_epoch();
                Ok(TxCommit {
                    label,
                    focus,
                    delta: TxDelta::SheetTab {
                        index,
                        identity: target_id,
                        previous_focus: focus,
                        change: SheetTabChange::Replace {
                            other: Box::new(old_sheet),
                            other_identity: target_id,
                        },
                    },
                    changes: TxChangeSet::default(),
                    collab_sync: TxCollabSync::default(),
                    effects: TxEffects {
                        recalc: RecalcScope::Full,
                        invalidate_deps: true,
                        invalidate_render_caches: true,
                        coord_changed: true,
                        structural: true,
                        detached_sources: false,
                        revision_deltas: Default::default(),
                        touched_sheets: vec![index],
                        new_focus: Some((index, 0, 0)),
                        external_ref_changes: Vec::new(),
                    },
                    delivery: TxDeliveryState::LocalCommitted,
                    by_site: 0,
                })
            }
            SheetTabIntent::Delete { index } => {
                let three_d_order: Vec<String> = wb.sheets.iter().map(|s| s.name.clone()).collect();
                let Some(rec) = crate::sheet_ops::delete_with_history(wb, index) else {
                    return Err(if wb.sheets.len() <= 1 {
                        TxError::CannotDeleteLastSheet
                    } else {
                        TxError::InvalidSheet
                    });
                };
                let old_name = rec.sheet.name.clone();
                let identity = rec.sheet.identity;
                let new_focus = if focus.0 == index {
                    // Index now points to the right neighbour. Search by
                    // original tab distance, preferring the right on ties.
                    let visible = (0..wb.sheets.len()).find_map(|distance| {
                        let right = index + distance;
                        let left = index.checked_sub(distance + 1);
                        std::iter::once(right).chain(left)
                            .find(|&si| wb.sheets.get(si).is_some_and(|s| !s.is_hidden()))
                    }).unwrap_or_else(|| wb.effective_active_sheet());
                    Some((visible, 0, 0))
                } else if focus.0 > index {
                    Some((focus.0 - 1, focus.1, focus.2))
                } else {
                    None
                };
                let touched_sheets = (0..wb.sheets.len()).collect();
                let meta = vec![(index, SheetMetaKind::SheetTab(SheetTabSync::Delete { index }))];
                Ok(TxCommit {
                    label,
                    focus,
                    delta: TxDelta::SheetTab {
                        index,
                        identity,
                        previous_focus: focus,
                        change: SheetTabChange::Delete {
                            sheet: Some(Box::new(rec.sheet)),
                            local_names: rec.local_names,
                            references: rec.references,
                            pivots: rec.pivots,
                        },
                    },
                    changes: TxChangeSet {
                        meta: TxMetaChanges {
                            sheet_meta: meta.clone(),
                            ..TxMetaChanges::default()
                        },
                        ..TxChangeSet::default()
                    },
                    collab_sync: TxCollabSync {
                        meta,
                        ..TxCollabSync::default()
                    },
                    effects: TxEffects {
                        recalc: RecalcScope::Full,
                        invalidate_deps: true,
                        invalidate_render_caches: true,
                        coord_changed: true,
                        structural: true,
                        detached_sources: false,
                        revision_deltas: Default::default(),
                        touched_sheets,
                        new_focus,
                        external_ref_changes: vec![crate::xlinks::ExternalRefChange::DeleteSheet {
                            old_name,
                            three_d_order,
                        }],
                    },
                    delivery: TxDeliveryState::LocalCommitted,
                    by_site: 0,
                })
            }
            SheetTabIntent::DeleteMany { mut indices } => {
                indices.sort_unstable();
                indices.reverse();
                let active_id = wb.sheets.get(focus.0).map(|s| s.identity);
                let mut steps = Vec::with_capacity(indices.len());
                let mut meta = Vec::with_capacity(indices.len());
                let mut external_ref_changes = Vec::with_capacity(indices.len());
                for idx in indices {
                    let three_d_order: Vec<String> = wb.sheets.iter().map(|s| s.name.clone()).collect();
                    let Some(rec) = crate::sheet_ops::delete_with_history(wb, idx) else {
                        return Err(TxError::InvalidSheet);
                    };
                    let old_name = rec.sheet.name.clone();
                    let identity = rec.sheet.identity;
                    meta.push((idx, SheetMetaKind::SheetTab(SheetTabSync::Delete { index: idx })));
                    external_ref_changes.push(crate::xlinks::ExternalRefChange::DeleteSheet {
                        old_name,
                        three_d_order,
                    });
                    steps.push(DeletedTabStep {
                        index: idx,
                        identity,
                        sheet: Some(Box::new(rec.sheet)),
                        local_names: rec.local_names,
                        references: rec.references,
                        pivots: rec.pivots,
                    });
                }
                let first_index = steps[0].index;
                let first_identity = steps[0].identity;
                let new_focus = if let Some(id) = active_id
                    && let Some(pos) = wb.sheets.iter().position(|s| s.identity == id && !s.is_hidden())
                {
                    (pos != focus.0).then_some((pos, focus.1, focus.2))
                } else {
                    let fallback = wb
                        .sheets
                        .iter()
                        .position(|s| !s.is_hidden())
                        .unwrap_or(0);
                    Some((fallback, 0, 0))
                };
                let touched_sheets = (0..wb.sheets.len()).collect();
                Ok(TxCommit {
                    label,
                    focus,
                    delta: TxDelta::SheetTab {
                        index: first_index,
                        identity: first_identity,
                        previous_focus: focus,
                        change: SheetTabChange::DeleteMany { steps },
                    },
                    changes: TxChangeSet {
                        meta: TxMetaChanges {
                            sheet_meta: meta.clone(),
                            ..TxMetaChanges::default()
                        },
                        ..TxChangeSet::default()
                    },
                    collab_sync: TxCollabSync {
                        meta,
                        ..TxCollabSync::default()
                    },
                    effects: TxEffects {
                        recalc: RecalcScope::Full,
                        invalidate_deps: true,
                        invalidate_render_caches: true,
                        coord_changed: true,
                        structural: true,
                        detached_sources: false,
                        revision_deltas: Default::default(),
                        touched_sheets,
                        new_focus,
                        external_ref_changes,
                    },
                    delivery: TxDeliveryState::LocalCommitted,
                    by_site: 0,
                })
            }
            SheetTabIntent::Move { from, to } => {
                let Some(identity) = wb.sheets.get(from).map(|s| s.identity) else {
                    return Err(TxError::InvalidSheet);
                };
                let active_id = wb.sheets.get(focus.0).map(|s| s.identity);
                if !crate::sheet_ops::reorder_sheet(wb, from, to) {
                    return Err(TxError::InvalidSheet);
                }
                let new_focus = active_id
                    .and_then(|id| wb.sheets.iter().position(|s| s.identity == id))
                    .filter(|&new_idx| new_idx != focus.0)
                    .map(|new_idx| (new_idx, focus.1, focus.2));
                let lo = from.min(to);
                let hi = from.max(to);
                let touched_sheets = (lo..=hi).collect();
                let meta = vec![(to, SheetMetaKind::SheetTab(SheetTabSync::Move { from, to }))];
                Ok(TxCommit {
                    label,
                    focus,
                    delta: TxDelta::SheetTab {
                        index: to,
                        identity,
                        previous_focus: focus,
                        change: SheetTabChange::Move { from, to },
                    },
                    changes: TxChangeSet {
                        meta: TxMetaChanges {
                            sheet_meta: meta.clone(),
                            ..TxMetaChanges::default()
                        },
                        ..TxChangeSet::default()
                    },
                    collab_sync: TxCollabSync {
                        meta,
                        ..TxCollabSync::default()
                    },
                    effects: TxEffects {
                        recalc: RecalcScope::Full,
                        invalidate_deps: true,
                        invalidate_render_caches: true,
                        coord_changed: true,
                        structural: true,
                        detached_sources: false,
                        revision_deltas: Default::default(),
                        touched_sheets,
                        new_focus,
                        external_ref_changes: Vec::new(),
                    },
                    delivery: TxDeliveryState::LocalCommitted,
                    by_site: 0,
                })
            }
            SheetTabIntent::Rename { index, name } => {
                let Some(sheet) = wb.sheets.get(index) else {
                    return Err(TxError::InvalidSheet);
                };
                let before = sheet.name.clone();
                let identity = sheet.identity;
                let Some(references) = crate::sheet_ops::rename_with_history(wb, index, &name)
                else {
                    return Err(TxError::InvalidSheetName);
                };
                let after = wb.sheets[index].name.clone();
                let touched_sheets = (0..wb.sheets.len()).collect();
                let meta = vec![(
                    index,
                    SheetMetaKind::SheetTab(SheetTabSync::Rename {
                        index,
                        name: after.clone(),
                    }),
                )];
                let external_ref_changes = if !before.eq_ignore_ascii_case(&after) || before != after {
                    vec![crate::xlinks::ExternalRefChange::RenameSheet {
                        old_name: before.clone(),
                        new_name: after.clone(),
                    }]
                } else {
                    Vec::new()
                };
                Ok(TxCommit {
                    label,
                    focus,
                    delta: TxDelta::SheetTab {
                        index,
                        identity,
                        previous_focus: focus,
                        change: SheetTabChange::Rename {
                            before,
                            after,
                            references,
                        },
                    },
                    changes: TxChangeSet {
                        meta: TxMetaChanges {
                            sheet_meta: meta.clone(),
                            ..TxMetaChanges::default()
                        },
                        ..TxChangeSet::default()
                    },
                    collab_sync: TxCollabSync {
                        meta,
                        ..TxCollabSync::default()
                    },
                    effects: TxEffects {
                        recalc: RecalcScope::Full,
                        invalidate_deps: true,
                        invalidate_render_caches: true,
                        coord_changed: true,
                        structural: true,
                        detached_sources: false,
                        revision_deltas: Default::default(),
                        touched_sheets,
                        new_focus: None,
                        external_ref_changes,
                    },
                    delivery: TxDeliveryState::LocalCommitted,
                    by_site: 0,
                })
            }
            SheetTabIntent::Duplicate { from, to, name } => {
                let trimmed = name.trim();
                if !crate::sheet_ops::duplicate_sheet_in_workbook(wb, from, to, trimmed) {
                    return Err(TxError::InvalidSheetName);
                }
                let identity = wb.sheets[to].identity;
                let touched_sheets = (to..wb.sheets.len()).collect();
                let meta = vec![(
                    to,
                    SheetMetaKind::SheetTab(SheetTabSync::Add {
                        name: trimmed.to_owned(),
                    }),
                )];
                Ok(TxCommit {
                    label,
                    focus,
                    delta: TxDelta::SheetTab {
                        index: to,
                        identity,
                        previous_focus: focus,
                        change: SheetTabChange::Insert { removed: None, pivots: DeletedSheetPivots::default() },
                    },
                    changes: TxChangeSet {
                        meta: TxMetaChanges {
                            sheet_meta: meta.clone(),
                            ..TxMetaChanges::default()
                        },
                        ..TxChangeSet::default()
                    },
                    collab_sync: TxCollabSync {
                        meta,
                        ..TxCollabSync::default()
                    },
                    effects: TxEffects {
                        recalc: RecalcScope::Full,
                        invalidate_deps: true,
                        invalidate_render_caches: true,
                        coord_changed: true,
                        structural: true,
                        detached_sources: false,
                        revision_deltas: Default::default(),
                        touched_sheets,
                        new_focus: Some((to, 0, 0)),
                        external_ref_changes: Vec::new(),
                    },
                    delivery: TxDeliveryState::LocalCommitted,
                    by_site: 0,
                })
            }
            SheetTabIntent::DuplicateMany { items } => {
                let first_to = wb.sheets.len();
                let mut steps = Vec::with_capacity(items.len());
                let mut meta = Vec::with_capacity(items.len());
                for (from, name) in items {
                    let trimmed = name.trim();
                    let to = wb.sheets.len();
                    if !crate::sheet_ops::duplicate_sheet_in_workbook(wb, from, to, trimmed) {
                        return Err(TxError::InvalidSheetName);
                    }
                    let identity = wb.sheets[to].identity;
                    meta.push((
                        to,
                        SheetMetaKind::SheetTab(SheetTabSync::Add {
                            name: trimmed.to_owned(),
                        }),
                    ));
                    steps.push(InsertedTabStep {
                        index: to,
                        identity,
                        removed: None,
                        pivots: DeletedSheetPivots::default(),
                    });
                }
                let first_identity = steps[0].identity;
                let touched_sheets = (first_to..wb.sheets.len()).collect();
                Ok(TxCommit {
                    label,
                    focus,
                    delta: TxDelta::SheetTab {
                        index: first_to,
                        identity: first_identity,
                        previous_focus: focus,
                        change: SheetTabChange::DuplicateMany { steps },
                    },
                    changes: TxChangeSet {
                        meta: TxMetaChanges {
                            sheet_meta: meta.clone(),
                            ..TxMetaChanges::default()
                        },
                        ..TxChangeSet::default()
                    },
                    collab_sync: TxCollabSync {
                        meta,
                        ..TxCollabSync::default()
                    },
                    effects: TxEffects {
                        recalc: RecalcScope::Full,
                        invalidate_deps: true,
                        invalidate_render_caches: true,
                        coord_changed: true,
                        structural: true,
                        detached_sources: false,
                        revision_deltas: Default::default(),
                        touched_sheets,
                        new_focus: Some((first_to, 0, 0)),
                        external_ref_changes: Vec::new(),
                    },
                    delivery: TxDeliveryState::LocalCommitted,
                    by_site: 0,
                })
            }
            SheetTabIntent::Visibility { index, visibility } => {
                let Some(sheet) = wb.sheets.get(index) else {
                    return Err(TxError::InvalidSheet);
                };
                let before = sheet.visibility();
                let identity = sheet.identity;
                let sheet_name = sheet.name.clone();
                if before == visibility {
                    return Err(TxError::NoOp);
                }
                if !crate::sheet_ops::set_sheet_visibility(wb, index, visibility) {
                    return Err(TxError::CannotDeleteLastSheet);
                }
                let (hidden, very_hidden) = match visibility {
                    crate::model::SheetVisibility::Visible => (false, false),
                    crate::model::SheetVisibility::Hidden => (true, false),
                    crate::model::SheetVisibility::VeryHidden => (true, true),
                };
                let new_focus = if focus.0 == index && (hidden || very_hidden) {
                    wb.sheets
                        .iter()
                        .enumerate()
                        .position(|(k, s)| k != index && !s.is_hidden())
                        .map(|next| (next, 0, 0))
                } else {
                    None
                };
                let meta = vec![(
                    index,
                    SheetMetaKind::SheetTab(SheetTabSync::Visibility {
                        name: sheet_name,
                        hidden,
                        very_hidden,
                    }),
                )];
                Ok(TxCommit {
                    label,
                    focus,
                    delta: TxDelta::SheetTab {
                        index,
                        identity,
                        previous_focus: focus,
                        change: SheetTabChange::Visibility {
                            before,
                            after: visibility,
                        },
                    },
                    changes: TxChangeSet {
                        meta: TxMetaChanges {
                            sheet_meta: meta.clone(),
                            ..TxMetaChanges::default()
                        },
                        ..TxChangeSet::default()
                    },
                    collab_sync: TxCollabSync {
                        meta,
                        ..TxCollabSync::default()
                    },
                    effects: TxEffects {
                        recalc: RecalcScope::None,
                        invalidate_deps: false,
                        invalidate_render_caches: true,
                        coord_changed: false,
                        structural: true,
                        detached_sources: false,
                        revision_deltas: Default::default(),
                        touched_sheets: vec![index],
                        new_focus,
                        external_ref_changes: Vec::new(),
                    },
                    delivery: TxDeliveryState::LocalCommitted,
                    by_site: 0,
                })
            }
            SheetTabIntent::ApplyRoomPatch { patch, forward, copy_sources } => {
                let active_id = wb.sheets.get(focus.0).map(|s| s.identity);
                if !patch.apply_committed_with_sources(wb, forward, &copy_sources) {
                    return Err(TxError::CollabRejected);
                }
                let new_focus = if let Some(id) = active_id
                    && let Some(pos) = wb.sheets.iter().position(|s| s.identity == id)
                {
                    if wb.sheets[pos].is_hidden() {
                        wb.sheets
                            .iter()
                            .enumerate()
                            .position(|(_, s)| !s.is_hidden())
                            .map(|next| (next, 0, 0))
                    } else if pos != focus.0 {
                        Some((pos, focus.1, focus.2))
                    } else {
                        None
                    }
                } else {
                    let fallback = focus.0.min(wb.sheets.len().saturating_sub(1));
                    let vis = wb
                        .sheets
                        .get(fallback)
                        .filter(|s| !s.is_hidden())
                        .map(|_| fallback)
                        .or_else(|| wb.sheets.iter().position(|s| !s.is_hidden()))
                        .unwrap_or(fallback);
                    Some((vis, 0, 0))
                };
                let topology = patch.changes_sheet_topology();
                let touched_sheets: Vec<usize> = (0..wb.sheets.len()).collect();
                let identity = wb
                    .sheets
                    .get(patch.target_sheet().min(wb.sheets.len().saturating_sub(1)))
                    .map_or(0, |s| s.identity);
                let external_ref_changes =
                    crate::xlinks::ExternalRefChange::from_sheet_tab_patch(&patch, forward);
                Ok(TxCommit {
                    label,
                    focus,
                    delta: TxDelta::SheetTab {
                        index: patch.target_sheet().min(wb.sheets.len().saturating_sub(1)),
                        identity,
                        previous_focus: focus,
                        change: SheetTabChange::Move { from: 0, to: 0 },
                    },
                    changes: TxChangeSet::default(),
                    collab_sync: TxCollabSync::default(),
                    effects: TxEffects {
                        recalc: if topology {
                            RecalcScope::Full
                        } else {
                            RecalcScope::None
                        },
                        invalidate_deps: topology,
                        invalidate_render_caches: true,
                        coord_changed: topology,
                        structural: true,
                        detached_sources: false,
                        revision_deltas: Default::default(),
                        touched_sheets,
                        new_focus,
                        external_ref_changes,
                    },
                    delivery: TxDeliveryState::RemoteApplied,
                    by_site: 0,
                })
            }
        }
    }

    fn execute_defined_names(
        wb: &mut Workbook,
        names: DefinedNameIntent,
        label: String,
        focus: (usize, u32, u32),
    ) -> Result<TxCommit, TxError> {
        let before = wb.names.clone();
        match names {
            DefinedNameIntent::Define {
                name,
                scope,
                formula,
            } => {
                wb.names
                    .push((name.trim().to_string(), scope, formula.trim().to_string()));
            }
            DefinedNameIntent::Update {
                index,
                name,
                scope,
                formula,
            } => {
                wb.names[index] = (name.trim().to_string(), scope, formula.trim().to_string());
            }
            DefinedNameIntent::Remove { index } => {
                wb.names.remove(index);
            }
            DefinedNameIntent::ReplaceAll { names } => {
                wb.names = names
                    .into_iter()
                    .map(|(n, sc, f)| (n.trim().to_string(), sc, f))
                    .collect();
            }
        }
        let after = wb.names.clone();
        wb.names_dirty = true;
        wb.dirty = true;
        let touched_sheets = (0..wb.sheets.len()).collect();
        Ok(TxCommit {
            label,
            focus,
            delta: TxDelta::DefinedNames { before, after },
            changes: TxChangeSet {
                meta: TxMetaChanges {
                    defined_names_changed: true,
                    ..TxMetaChanges::default()
                },
                ..TxChangeSet::default()
            },
            collab_sync: TxCollabSync::default(),
            effects: TxEffects {
                recalc: RecalcScope::Full,
                invalidate_deps: true,
                invalidate_render_caches: true,
                coord_changed: false,
                structural: false,
                detached_sources: false,
                revision_deltas: Default::default(),
                touched_sheets,
                new_focus: None,
                external_ref_changes: Vec::new(),
            },
            delivery: TxDeliveryState::LocalCommitted,
            by_site: 0,
        })
    }

    /// Apply every proposed input to one private snapshot before validation.
    /// Taking ownership keeps both the proposed formats and the calculation
    /// effects (including a manual workbook's pending caches) off the live book.
    pub fn preview_cell_batches(
        snapshot: Workbook,
        batches: Vec<CellBatchIntent>,
        focus: (usize, u32, u32),
        refresh_list_sources: bool,
    ) -> Result<Workbook, TxError> {
        Self::preview_cell_batches_bounded(snapshot, batches, focus, refresh_list_sources, None)?
            .ok_or(TxError::NoOp)
    }

    /// None means the private calculation did not finish within its allowance.
    /// Discard it without validating any partially populated cells.
    pub fn preview_cell_batches_bounded(
        mut snapshot: Workbook,
        batches: Vec<CellBatchIntent>,
        focus: (usize, u32, u32),
        refresh_list_sources: bool,
        budget: Option<std::time::Duration>,
    ) -> Result<Option<Workbook>, TxError> {
        let seeds: Vec<_> = batches.iter().flat_map(|batch| {
            batch.writes.iter().filter_map(move |write| {
                write.cell.as_ref()?.formula.as_ref()?;
                Some((batch.sheet, write.row, write.col))
            })
        }).collect();
        Self::execute_cell_batches(&mut snapshot, batches, "数据验证".into(), focus)?;
        // Custom bounds use fresh formula evaluation. Computed list sources
        // can also depend on previously cached cells outside the input batch.
        let deadline = budget.and_then(|limit| std::time::Instant::now().checked_add(limit));
        let complete = crate::formula::evaluate_proposed_formulas(
            &mut snapshot,
            &seeds,
            refresh_list_sources,
            deadline,
        );
        Ok(complete.then_some(snapshot))
    }

    /// Combine disjoint sheet batches into a single history, revision and sync receipt.
    /// Validate every coordinate before the first write. The same sheet cannot appear
    /// twice because the replay journal must capture each input exactly once.
    pub fn execute_cell_batches(
        wb: &mut Workbook,
        batches: Vec<CellBatchIntent>,
        label: String,
        focus: (usize, u32, u32),
    ) -> Result<TxCommit, TxError> {
        let mut seen = std::collections::BTreeSet::new();
        let intents: Vec<_> = batches.into_iter().map(TxIntent::CellBatch).collect();
        for intent in &intents {
            Self::preflight(wb, intent)?;
            let TxIntent::CellBatch(batch) = intent else { unreachable!() };
            if !seen.insert(batch.sheet) {
                return Err(TxError::InvalidSheet);
            }
        }
        let mut deltas = Vec::new();
        let mut sheet_ids = Vec::new();
        let mut rich = Vec::new();
        let mut spills = Vec::new();
        let mut retired_spills = Vec::new();
        let mut inherited = Vec::new();
        let mut arrays = Vec::new();
        let mut vm = Vec::new();
        for intent in intents {
            let TxIntent::CellBatch(batch) = intent else { unreachable!() };
            let commit = Self::execute_cell_batch(wb, batch, label.clone(), focus)?;
            if seen.len() == 1 {
                return Ok(commit);
            }
            let TxDelta::CellBatch {
                deltas: part,
                sheet_ids: ids,
                rich: runs,
                vm: bindings,
                overwritten_spills,
                inherited_before,
                arrays: arr_edits,
            } = commit.delta else { unreachable!() };
            retired_spills.extend(commit.changes.meta.retired_spills);
            drop(commit.effects);
            deltas.extend(Arc::unwrap_or_clone(part));
            sheet_ids.extend(ids);
            rich.extend(runs);
            vm.extend(bindings);
            spills.extend(overwritten_spills);
            inherited.extend(inherited_before);
            arrays.extend(arr_edits);
        }
        let mut commit = TxCommit::from_cell_batch(
            label, focus, deltas, sheet_ids, rich, spills, wb.precision_as_displayed,
        );
        if let TxDelta::CellBatch { inherited_before, vm: bindings, .. } = &mut commit.delta {
            *inherited_before = inherited;
            *bindings = vm;
        }
        retired_spills.shrink_to_fit();
        commit.changes.meta.retired_spills = retired_spills;
        attach_cell_batch_arrays(&mut commit, arrays);
        Ok(commit)
    }

    /// Carry out a cell batch on a copy of the workbook, so that a worker can do it. The
    /// result is what [`Self::execute_with_label`] would have produced on the original.
    /// `None` when the sheet holds something that [`TxIntent::Prepared`] does not carry over,
    /// or when nothing changes.
    pub fn prepare_batch_on_copy(
        mut copy: Workbook,
        intent: TxIntent,
        label: impl Into<String>,
        focus: (usize, u32, u32),
    ) -> Option<PreparedBatch> {
        let sheet = match &intent {
            TxIntent::CellBatch(batch) | TxIntent::CellBatchRich { batch, .. } => batch.sheet,
            _ => return None,
        };
        let sh = copy.sheets.get_mut(sheet)?;
        if !sh.arrays.is_empty() || !sh.rich_vm.is_empty() {
            return None;
        }
        // Start with empty save journals: the live ones may be acknowledged meanwhile.
        *sh = sh.reorder_snapshot();
        let commit = Self::execute_with_label(&mut copy, intent, Some(label.into()), focus).ok()?;
        (!commit.is_noop()).then(|| PreparedBatch { sheet, after: copy.sheets.swap_remove(sheet), commit })
    }

    fn install_prepared_batch(wb: &mut Workbook, mut prepared: PreparedBatch) -> TxCommit {
        wb.take_reorder_changes(prepared.sheet, &mut prepared.after);
        wb.dirty = true;
        prepared.commit
    }

    /// Execute a single-sheet value batch while explicitly stripping character-level
    /// rich text runs (`Sheet::rich`) on written cells even when the plain text string
    /// is unchanged (matching `TransferOpKind::PasteValues` semantics).
    pub fn execute_cell_batch_strip_rich(
        wb: &mut Workbook,
        batch: CellBatchIntent,
        label: impl Into<String>,
        focus: (usize, u32, u32),
    ) -> Result<TxCommit, TxError> {
        let tx = TxIntent::CellBatch(batch);
        Self::preflight(wb, &tx)?;
        let TxIntent::CellBatch(batch) = tx else { unreachable!() };
        Self::execute_cell_batch_impl(wb, batch, label.into(), focus, true, &[])
    }

    /// Execute a single-sheet cell batch while atomically updating or clearing per-cell
    /// character-level rich text runs (`Sheet::rich`) in the same `TxCommit` / undo step.
    pub fn execute_cell_batch_with_rich(
        wb: &mut Workbook,
        batch: CellBatchIntent,
        rich_updates: &[(u32, u32, Option<Vec<crate::richtext::RichRun>>)],
        label: impl Into<String>,
        focus: (usize, u32, u32),
    ) -> Result<TxCommit, TxError> {
        if rich_updates
            .iter()
            .any(|&(r, c, _)| r >= crate::sync::MAX_ROWS || c >= crate::sync::MAX_COLS)
        {
            return Err(TxError::InvalidCellCoord);
        }
        let tx = TxIntent::CellBatch(batch);
        Self::preflight(wb, &tx)?;
        let TxIntent::CellBatch(batch) = tx else { unreachable!() };
        Self::execute_cell_batch_impl(wb, batch, label.into(), focus, false, rich_updates)
    }

    fn execute_sheet_paste(
        wb: &mut Workbook,
        intent: SheetPasteIntent,
        label: String,
        focus: (usize, u32, u32),
    ) -> Result<TxCommit, TxError> {
        let si = intent.sheet;
        let has_dynamic_clear_change = {
            let sh = &wb.sheets[si];
            !sh.dynamic_formula_declarations().is_empty()
                && intent.writes.iter().any(|w| {
                    w.dynamic == Some(false) && sh.is_declared_dynamic_formula(w.row, w.col)
                })
        };
        if intent.is_simple_cell_batch() && !has_dynamic_clear_change {
            let strip_rich = intent.strips_rich_uniformly();
            let batch = intent.into_cell_batch();
            return Self::execute_cell_batch_impl(wb, batch, label, focus, strip_rich, &[]);
        }

        let before_sheet = wb.sheets[si].clone();
        let content_coords_for_arrays: Vec<(u32, u32)> = if intent.owners.is_none() && !before_sheet.arrays.is_empty() {
            let mut coords: Vec<(u32, u32)> = intent
                .writes
                .iter()
                .filter(|w| w.cell.is_some())
                .map(|w| (w.row, w.col))
                .collect();
            coords.sort_unstable();
            coords.dedup();
            coords
        } else {
            Vec::new()
        };

        if let Some((removed, added)) = intent.merges {
            if let Some(edit) = crate::undo::MergeEdit::between(si, &removed, &added) {
                let Some(changes) = edit.apply(&mut wb.sheets, true) else {
                    wb.sheets[si] = before_sheet;
                    return Err(TxError::Conflict(CellShiftConflict::PartialMerge));
                };
                if intent.clear_added_merge_interiors {
                    let sh = &mut wb.sheets[si];
                    for (sheet, (mr1, mc1, mr2, mc2), on) in changes {
                        if sheet != si || !on || (mr1 == mr2 && mc1 == mc2) {
                            continue;
                        }
                        for rr in mr1..=mr2 {
                            for cc in mc1..=mc2 {
                                if (rr, cc) == (mr1, mc1) {
                                    continue;
                                }
                                if sh.get(rr, cc).is_some_and(|c| !c.is_blank()) {
                                    sh.remove(rr, cc);
                                }
                            }
                        }
                    }
                }
            }
        }

        let mut resolved_styles: Vec<Option<u16>> = Vec::with_capacity(intent.writes.len());
        for w in &intent.writes {
            let sid = match &w.style {
                None => None,
                Some(PasteStyleWrite::Id(id)) => Some(*id),
                Some(PasteStyleWrite::Style { style, quote_prefix }) => {
                    Some(wb.styles.intern_with_quote(style.clone(), *quote_prefix))
                }
            };
            resolved_styles.push(sid);
        }

        {
            let sh = &mut wb.sheets[si];
            for (w, sid_opt) in intent.writes.into_iter().zip(resolved_styles) {
                let mut settle = w.cell.is_some();
                if let Some(cell) = w.cell {
                    let key = CellRef::new(w.row, w.col);
                    let is_spilled = sh.spilled.contains(&key);
                    let skip_redundant_spill_clear = is_spilled
                        && cell.is_blank()
                        && !sh.rich.contains_key(&(w.row, w.col))
                        && !matches!(w.rich, PasteRichWrite::Set(_));
                    if !skip_redundant_spill_clear {
                        if let Some(declared) = w.dynamic {
                            sh.set_with_dynamic_declaration(w.row, w.col, cell, declared);
                        } else {
                            let changed = match sh.get(w.row, w.col) {
                                Some(cur) => cell_input_changed(cur.as_ref(), &cell),
                                None => !cell.is_blank(),
                            };
                            if changed || is_spilled {
                                sh.set(w.row, w.col, cell);
                            }
                        }
                    }
                }
                if let Some(sid) = sid_opt
                    && sh.style_of(w.row, w.col) != sid
                {
                    sh.set_style(w.row, w.col, sid);
                    settle = true;
                }
                if wb.precision_as_displayed && settle
                    && !intent.owners.as_ref().is_some_and(|o| {
                        o.tails.contains(&CellRef::new(w.row, w.col))
                    })
                {
                    crate::formula::normalize_displayed_literal(sh, &wb.styles, w.row, w.col);
                }
                match w.rich {
                    PasteRichWrite::Preserve => {}
                    PasteRichWrite::Clear => {
                        if !sh.rich.is_empty() && sh.rich.remove(&(w.row, w.col)).is_some() {
                            sh.rich_dirty = true;
                            sh.bump_display_style_revision();
                        }
                    }
                    PasteRichWrite::Set(runs) => {
                        let text = crate::richtext::runs_text(&runs);
                        if sh
                            .get_view(w.row, w.col)
                            .and_then(|v| v.literal_text())
                            .is_some_and(|v| v.as_ref() == text)
                        {
                            if sh.rich.get(&(w.row, w.col)) != Some(&runs) {
                                sh.rich.insert((w.row, w.col), runs);
                                sh.rich_dirty = true;
                                sh.bump_display_style_revision();
                            }
                        } else if !sh.rich.is_empty() && sh.rich.remove(&(w.row, w.col)).is_some() {
                            sh.rich_dirty = true;
                            sh.bump_display_style_revision();
                        }
                    }
                }
            }

            replace_sheet_rules(sh, intent.cf, intent.dv);
            install_comments(sh, intent.notes, intent.threads);
            let mut links_changed = false;
            for ((r, c), link_opt) in intent.hyperlinks {
                if sh.hyperlinks.get(&(r, c)) != link_opt.as_ref() {
                    match link_opt {
                        Some(link) => {
                            sh.hyperlinks.insert((r, c), link);
                        }
                        None => {
                            sh.hyperlinks.remove(&(r, c));
                        }
                    }
                    links_changed = true;
                }
            }
            if links_changed {
                sh.hyperlinks_dirty = true;
                sh.bump_display_style_revision();
            }
            if let Some(owners) = intent.owners {
                if let Some(edit) = owners.arrays {
                    edit.install(sh);
                }
                owners.spills.bind_written_results(sh);
                owners.native.install(sh);
            } else if !content_coords_for_arrays.is_empty() && !sh.arrays.is_empty() {
                let mut desired = sh.arrays.clone();
                if remove_fully_covered_arrays(&mut desired, &content_coords_for_arrays) {
                    crate::peer_meta::install_legacy_arrays_on_sheet(sh, &desired);
                }
            }
        }

        let mut width_deltas: Vec<(u32, Option<f32>, Option<f32>)> = Vec::new();
        if !intent.col_widths.is_empty() {
            let mut dedup_widths = std::collections::BTreeMap::new();
            for (col, w) in intent.col_widths {
                dedup_widths.insert(col, w);
            }
            let sh = &mut wb.sheets[si];
            let default_w = sh.cols.default_size();
            let mut to_apply = Vec::new();
            for (col, raw_w) in dedup_widths {
                let new_w = if (raw_w - default_w).abs() < 0.01 {
                    default_w
                } else {
                    raw_w
                };
                let old_w = sh.cols.size(col);
                if (old_w - new_w).abs() >= 0.001 {
                    width_deltas.push((col, Some(old_w), Some(new_w)));
                    to_apply.push((col, new_w));
                }
            }
            if !to_apply.is_empty() {
                sh.cols.set_many(to_apply);
                sh.layout_dirty = true;
            }
        }

        // One bounded relocation, after the split values and original shifted
        // formulas are in their final positions. Reference owners outside the
        // band are included. Unrelated blanks to the right do not move.
        let rewrites = if let Some(right) = intent.split_right {
            right.install_images(&mut wb.sheets[si]);
            let all = right.rewrites(&wb.sheets, si);
            for batch in all.chunk_by(|a, b| a.0 == b.0) {
                if batch[0].0 == si { wb.apply_move_formula_rewrites(batch); }
            }
            all
        } else {
            Vec::new()
        };
        let after_sheet = &wb.sheets[si];
        if let Some(mut prepared) = crate::undo::PreparedCowBatch::from_sheets_with_col_widths(
            label.clone(),
            si,
            &before_sheet,
            after_sheet,
            focus,
            0,
            width_deltas.clone(),
        ) {
            let safe_incremental = !wb.precision_as_displayed
                && !after_sheet.has_pending_spill_invalidation()
                && before_sheet.spilled == after_sheet.spilled
                && before_sheet.spill_shapes == after_sheet.spill_shapes
                && before_sheet.arrays == after_sheet.arrays
                && before_sheet.dynamic_formula_declarations()
                    == after_sheet.dynamic_formula_declarations()
                && before_sheet.tables == after_sheet.tables;
            let arrays_changed = before_sheet.arrays != after_sheet.arrays;
            let mut touched_sheets = vec![si];
            let mut observers = Vec::new();
            for batch in rewrites.chunk_by(|a, b| a.0 == b.0) {
                let idx = batch[0].0;
                if idx == si { continue; }
                let before = wb.sheets[idx].clone();
                wb.apply_move_formula_rewrites(batch);
                if let Some(changes) = crate::undo::PreparedCowBatch::from_sheets(
                    label.clone(), idx, &before, &wb.sheets[idx], focus, 0,
                ) {
                    touched_sheets.push(idx);
                    observers.push(changes);
                }
            }
            prepared.append_observers(observers);
            let cell_changes = prepared.cell_change_count();
            let recalc = if !rewrites.is_empty() || arrays_changed
                || (wb.precision_as_displayed && prepared.changed_count() > 0)
            {
                RecalcScope::Full
            } else if cell_changes > 0 {
                if safe_incremental && cell_changes <= 4_096 {
                    RecalcScope::Cells(prepared.cell_change_keys())
                } else {
                    RecalcScope::Full
                }
            } else {
                RecalcScope::None
            };
            let invalidate_deps = matches!(recalc, RecalcScope::Full);
            wb.dirty = true;
            return Ok(TxCommit {
                label,
                focus,
                delta: TxDelta::CowBatch(Box::new(prepared)),
                changes: TxChangeSet::default(),
                collab_sync: TxCollabSync::default(),
                effects: TxEffects {
                    recalc,
                    invalidate_deps,
                    invalidate_render_caches: true,
                    coord_changed: false,
                    structural: false,
                    detached_sources: false,
                    revision_deltas: Default::default(),
                    touched_sheets,
                    new_focus: None,
                    external_ref_changes: Vec::new(),
                },
                delivery: TxDeliveryState::LocalCommitted,
                by_site: 0,
            });
        }

        if !width_deltas.is_empty() {
            wb.dirty = true;
            return Ok(TxCommit::from_meta(
                label,
                focus,
                MetaEdit {
                    sheet: si,
                    col_widths: width_deltas,
                    ..Default::default()
                },
            ));
        }

        wb.sheets[si] = before_sheet;
        Ok(TxCommit {
            label,
            focus,
            delta: TxDelta::CellBatch {
                deltas: Arc::new(Vec::new()),
                sheet_ids: Vec::new(),
                rich: Vec::new(),
                overwritten_spills: Vec::new(),
                inherited_before: Vec::new(),
                vm: Vec::new(),
                arrays: Vec::new(),
            },
            changes: TxChangeSet::default(),
            collab_sync: TxCollabSync::default(),
            effects: TxEffects::default(),
            delivery: TxDeliveryState::LocalCommitted,
            by_site: 0,
        })
    }

    fn execute_cell_batch(
        wb: &mut Workbook,
        batch: CellBatchIntent,
        label: String,
        focus: (usize, u32, u32),
    ) -> Result<TxCommit, TxError> {
        Self::execute_cell_batch_impl(wb, batch, label, focus, false, &[])
    }

    fn execute_cell_batch_impl(
        wb: &mut Workbook,
        batch: CellBatchIntent,
        label: String,
        focus: (usize, u32, u32),
        strip_rich: bool,
        rich_updates: &[(u32, u32, Option<Vec<crate::richtext::RichRun>>)],
    ) -> Result<TxCommit, TxError> {
        let sheet_idx = batch.sheet;
        // Flash fill produces one strictly increasing run per column. A
        // strictly ordered batch is already unique, so avoid a hash table
        // proportional to the sheet size. Preserve first-touch order for
        // mixed or repeated writes, including content + style on one cell.
        let ordered = batch.writes.is_sorted_by(|a, b| (a.col, a.row) < (b.col, b.row))
            || batch.writes.is_sorted_by(|a, b| (a.row, a.col) < (b.row, b.col));
        // A dense fill into unoccupied cells has no prior input to snapshot.
        // Prove this for the entire batch before the first write. Repeated
        // coordinates, metadata and style edits keep the general capture path.
        let sh = &wb.sheets[sheet_idx];
        if ordered && batch.writes.len() >= 256
            && rich_updates.is_empty()
            && sh.spilled.is_empty() && sh.rich.is_empty()
            && sh.arrays.is_empty()
            && sh.dynamic_formula_declarations().is_empty()
            && batch.writes.iter().all(|w| {
                w.style.is_none()
                    && w.cell.as_ref().is_some_and(|cell| {
                        cell.formula.is_none() && !cell.is_blank() && cell.biff_text().is_none()
                    })
                    && sh.get_view(w.row, w.col).is_none()
            })
        {
            let sh = &mut wb.sheets[sheet_idx];
            let mut deltas = Vec::with_capacity(batch.writes.len());
            for w in batch.writes {
                let mut after = w.cell.expect("verified nonempty literal");
                let style = sh.style_of(w.row, w.col);
                sh.set(w.row, w.col, after.clone());
                if wb.precision_as_displayed
                    && let Some(n) = crate::formula::normalize_displayed_literal(
                        sh, &wb.styles, w.row, w.col,
                    )
                {
                    after.value = crate::Value::Number(n);
                }
                deltas.push(CellDelta {
                    sheet: sheet_idx,
                    row: w.row,
                    col: w.col,
                    dynamic: None,
                    before: Cell::default(),
                    after,
                    before_style: style,
                    after_style: style,
                });
            }
            return Ok(Self::finish_cell_batch(
                wb, sheet_idx, label, focus, deltas, Vec::new(), Vec::new(), None, None,
            ));
        }
        let mut keys: Vec<_> = batch.writes.iter().map(|w| (w.row, w.col)).collect();
        if !ordered {
            let mut seen = std::collections::HashSet::with_capacity(keys.len());
            keys.retain(|&key| seen.insert(key));
        }
        let mut was_spilled = Vec::new();
        if !sh.spilled.is_empty() {
            for w in &batch.writes {
                if let Some(cell) = &w.cell
                    && sh.spilled.contains(&CellRef::new(w.row, w.col))
                    && (!cell.is_blank() || sh.rich.contains_key(&(w.row, w.col)))
                {
                    was_spilled.push((w.row, w.col));
                }
            }
            was_spilled.sort_unstable();
            was_spilled.dedup();
        }
        let mut retired_spills = RetiredSpill::capture(sheet_idx, sh, &keys, &was_spilled);
        // Blank and style-only writes have no input at a spill tail, even when
        // an ordinary formula keeps the cache alive until the next recalc.
        // Only a real overwrite needs its old cached value for ownership replay.
        let before = crate::undo::capture_with(sh, sheet_idx, &keys, |sh, r, c| {
            if was_spilled.binary_search(&(r, c)).is_ok() {
                sh.get(r, c)
            } else {
                sh.authored_input(r, c)
            }
        });
        let mut before_rich: Vec<((u32, u32), Cell, Option<Vec<crate::richtext::RichRun>>)> =
            Vec::new();
        if !wb.sheets[sheet_idx].rich.is_empty() || !rich_updates.is_empty() {
            let sh = &wb.sheets[sheet_idx];
            if rich_updates.is_empty() {
                for &pos in &keys {
                    if let Some(runs) = sh.rich.get(&pos) {
                        let before_cell = sh
                            .get(pos.0, pos.1)
                            .map(|c| c.into_owned())
                            .unwrap_or_default();
                        before_rich.push((pos, before_cell, Some(runs.clone())));
                    }
                }
            } else {
                let mut captured = std::collections::HashSet::with_capacity(
                    keys.len().min(sh.rich.len()) + rich_updates.len(),
                );
                if !sh.rich.is_empty() {
                    for &pos in &keys {
                        if let Some(runs) = sh.rich.get(&pos)
                            && captured.insert(pos)
                        {
                            let before_cell = sh
                                .get(pos.0, pos.1)
                                .map(|c| c.into_owned())
                                .unwrap_or_default();
                            before_rich.push((pos, before_cell, Some(runs.clone())));
                        }
                    }
                }
                for &(r, c, _) in rich_updates {
                    let pos = (r, c);
                    if captured.insert(pos) {
                        let before_cell = sh
                            .get(r, c)
                            .map(|v| v.into_owned())
                            .unwrap_or_default();
                        before_rich.push((pos, before_cell, sh.rich.get(&pos).cloned()));
                    }
                }
            }
        }
        let mut inherited_before = None;
        let before_vm = crate::undo::NoteUndoEdit::capture_vm(sh, sheet_idx, &keys);
        let before_arrays = (!wb.sheets[sheet_idx].arrays.is_empty())
            .then(|| wb.sheets[sheet_idx].arrays.clone());
        let mut content_coords_for_arrays: Vec<(u32, u32)> = if before_arrays.is_some() {
            let mut coords: Vec<(u32, u32)> = batch
                .writes
                .iter()
                .filter(|w| w.cell.is_some())
                .map(|w| (w.row, w.col))
                .collect();
            coords.sort_unstable();
            coords.dedup();
            coords
        } else {
            Vec::new()
        };
        {
            let sh = &mut wb.sheets[sheet_idx];
            for w in batch.writes {
                let mut settle = false;
                if let Some(cell) = w.cell {
                    let key = CellRef::new(w.row, w.col);
                    let is_spilled = sh.spilled.contains(&key);
                    // A spilled cell holds derived spill output rather than authored cell input.
                    // Writing blank `Cell::default()` onto an already-spilled cell with no rich
                    // text is a strict no-op for cell content (matching `apply_remote_sync`),
                    // while any explicit `w.style` write below (e.g. ClearAll) still executes.
                    if is_spilled && cell.is_blank() && !sh.rich.contains_key(&(w.row, w.col)) {
                        // No authored cell content to clear.
                    } else {
                        let changed = match sh.get(w.row, w.col) {
                            Some(cur) => cell_input_changed(cur.as_ref(), &cell),
                            None => !cell.is_blank(),
                        };
                        if changed || is_spilled {
                            sh.set(w.row, w.col, cell);
                            settle = true;
                        }
                        if strip_rich
                            && !sh.rich.is_empty()
                            && sh.rich.remove(&(w.row, w.col)).is_some()
                        {
                            sh.rich_dirty = true;
                            sh.bump_display_style_revision();
                        }
                    }
                }
                if let Some(style) = w.style
                    && sh.style_of(w.row, w.col) != style
                {
                    if (sh.row_styles.contains_key(&w.row) || sh.col_styles.contains_key(&w.col))
                        && sh.explicit_style_of(w.row, w.col).is_none()
                    {
                        inherited_before.get_or_insert_with(crate::model::CellJournal::default)
                            .insert(CellRef::new(w.row, w.col));
                    }
                    sh.set_style(w.row, w.col, style);
                    settle = true;
                }
                if wb.precision_as_displayed && settle {
                    crate::formula::normalize_displayed_literal(sh, &wb.styles, w.row, w.col);
                }
            }
            for (r, c, runs_opt) in rich_updates {
                let pos = (*r, *c);
                match runs_opt {
                    Some(runs) if !runs.is_empty() => {
                        if sh.rich.get(&pos) != Some(runs) {
                            sh.rich.insert(pos, runs.clone());
                            sh.rich_dirty = true;
                            sh.bump_display_style_revision();
                        }
                    }
                    _ => {
                        if !sh.rich.is_empty() && sh.rich.remove(&pos).is_some() {
                            sh.rich_dirty = true;
                            sh.bump_display_style_revision();
                        }
                    }
                }
            }
            if !content_coords_for_arrays.is_empty() && !sh.arrays.is_empty() {
                let mut desired = sh.arrays.clone();
                if remove_fully_covered_arrays(&mut desired, &content_coords_for_arrays) {
                    crate::peer_meta::install_legacy_arrays_on_sheet(sh, &desired);
                }
            }
        }
        content_coords_for_arrays.clear();
        let sh = &wb.sheets[sheet_idx];
        let array_edit = before_arrays.and_then(|before_arr| {
            (before_arr != sh.arrays).then(|| crate::undo::ArrayEdit {
                sheet: sheet_idx,
                before: before_arr,
                after: sh.arrays.clone(),
            })
        });
        let overwritten_spills: Vec<(usize, u32, u32)> = was_spilled
            .into_iter()
            .filter(|&(r, c)| !sh.spilled.contains(&CellRef::new(r, c)))
            .map(|(r, c)| (sheet_idx, r, c))
            .collect();
        let deltas = crate::undo::finish_with_metadata(before, sh, Sheet::authored_input, |d| {
            overwritten_spills
                .binary_search(&(d.sheet, d.row, d.col))
                .is_ok()
        });
        let mut rich = Vec::new();
        if !before_rich.is_empty() {
            let sh = &wb.sheets[sheet_idx];
            for (pos, before_cell, prev) in before_rich {
                let after = sh.rich.get(&pos).cloned();
                if prev != after {
                    let after_cell = sh
                        .get(pos.0, pos.1)
                        .map(|c| c.into_owned())
                        .unwrap_or_default();
                    rich.push(CellRichDelta {
                        sheet: sheet_idx,
                        row: pos.0,
                        col: pos.1,
                        before_cell,
                        after_cell,
                        before_runs: prev,
                        after_runs: after,
                    });
                }
            }
        }
        // Keep only retirements. A style change, a tail-only edit or a new
        // formula at the same anchor must not adopt a stale cached rectangle.
        retired_spills.retain(|group| {
            !sh.spill_shapes.contains_key(&group.anchor)
                && sh.formula_of(group.anchor.row, group.anchor.col).is_none()
        });
        let vm = crate::undo::NoteUndoEdit::finish_vm(before_vm, sh);
        let mut commit = Self::finish_cell_batch(
            wb,
            sheet_idx,
            label,
            focus,
            deltas,
            rich,
            overwritten_spills,
            inherited_before,
            array_edit,
        );
        retired_spills.shrink_to_fit();
        commit.changes.meta.retired_spills = retired_spills;
        if let TxDelta::CellBatch { vm: bindings, .. } = &mut commit.delta {
            *bindings = vm;
        }
        Ok(commit)
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_cell_batch(
        wb: &mut Workbook,
        sheet_idx: usize,
        label: String,
        focus: (usize, u32, u32),
        deltas: Vec<CellDelta>,
        rich: Vec<CellRichDelta>,
        overwritten_spills: Vec<(usize, u32, u32)>,
        inherited_before: Option<CellJournal>,
        array_edit: Option<crate::undo::ArrayEdit>,
    ) -> TxCommit {
        let has_changes = !deltas.is_empty() || !rich.is_empty() || array_edit.is_some();
        if has_changes {
            wb.dirty = true;
        }
        let sheet_ids = if has_changes {
            vec![(sheet_idx, wb.sheets[sheet_idx].identity)]
        } else {
            Vec::new()
        };
        let mut commit = TxCommit::from_cell_batch(
            label,
            focus,
            deltas,
            sheet_ids,
            rich,
            overwritten_spills,
            wb.precision_as_displayed,
        );
        if let TxDelta::CellBatch { inherited_before: target, .. } = &mut commit.delta {
            target.extend(inherited_before.map(|mask| (sheet_idx, mask)));
        }
        if let Some(arr) = array_edit {
            attach_cell_batch_arrays(&mut commit, vec![arr]);
        }
        commit
    }

    /// Idempotently apply a portable collaborative [`TxCollabPayload`] onto a replica
    /// [`Workbook`], returning a [`TxCommit`] marked [`TxDeliveryState::RemoteApplied`].
    ///
    /// - Replaying the same payload multiple times produces zero changes on subsequent calls
    ///   (`commit.is_noop() == true`) and does not mark `wb.dirty`.
    /// - The returned commit has `delivery == TxDeliveryState::RemoteApplied`, so
    ///   `UndoStack::push_tx` refuses it and `should_broadcast()` is `false`.
    pub fn apply_remote_sync(
        wb: &mut Workbook,
        payload: &TxCollabPayload,
    ) -> Result<TxCommit, TxError> {
        use crate::sync::SheetMetaKind;

        for &(si, r, c, _) in &payload.cells {
            if si >= wb.sheets.len() {
                return Err(TxError::InvalidSheet);
            }
            if r >= crate::sync::MAX_ROWS || c >= crate::sync::MAX_COLS {
                return Err(TxError::InvalidCellCoord);
            }
        }
        for &(si, r, c, _) in &payload.styles {
            if si >= wb.sheets.len() {
                return Err(TxError::InvalidSheet);
            }
            if r >= crate::sync::MAX_ROWS || c >= crate::sync::MAX_COLS {
                return Err(TxError::InvalidCellCoord);
            }
        }
        for &(si, r, c, _) in &payload.rich {
            if si >= wb.sheets.len() {
                return Err(TxError::InvalidSheet);
            }
            if r >= crate::sync::MAX_ROWS || c >= crate::sync::MAX_COLS {
                return Err(TxError::InvalidCellCoord);
            }
        }
        for (si, kind) in &payload.meta {
            let allow_new = matches!(
                kind,
                SheetMetaKind::SheetTab(crate::sync::SheetTabSync::Add { .. })
            );
            if !allow_new && *si >= wb.sheets.len() {
                return Err(TxError::InvalidSheet);
            }
        }

        let mut data_changes: Vec<TxDataChange> = Vec::new();
        let mut style_changes: Vec<TxStyleChange> = Vec::new();
        let mut rich_changes: Vec<CellRichDelta> = Vec::new();
        let mut overwritten_spills: Vec<(usize, u32, u32)> = Vec::new();
        let mut applied_meta: Vec<(usize, SheetMetaKind)> = Vec::new();
        let mut deltas: Vec<CellDelta> = Vec::new();
        let mut recalc_cells: Vec<(usize, u32, u32)> = Vec::new();
        let mut touched_sheets: Vec<usize> = Vec::new();
        let mut filter_changed = false;

        for (si, r, c, cell) in &payload.cells {
            let sh = &mut wb.sheets[*si];
            let key = CellRef::new(*r, *c);
            let was_spilled = sh.spilled.contains(&key);
            // A spilled cell has no authored user input (only derived spill cache).
            // Replaying a remote blank cell onto an already-spilled cell is a strict no-op
            // (e.g. duplicate delivery of clearing a dynamic-array blocker after recalc).
            if sh.is_redundant_spill_clear(*r, *c, cell) {
                continue;
            }
            let before_cell = sh.get(*r, *c).map(|v| v.into_owned()).unwrap_or_default();
            let changed = cell_input_changed(&before_cell, cell);
            if changed || was_spilled {
                let before_style = sh.style_of(*r, *c);
                let before_dyn = sh.is_declared_dynamic_formula(*r, *c);
                sh.set(*r, *c, cell.clone());
                let after_cell = sh.get(*r, *c).map(|v| v.into_owned()).unwrap_or_default();
                let after_style = sh.style_of(*r, *c);
                let after_dyn = sh.is_declared_dynamic_formula(*r, *c);
                let overwrote_spill = was_spilled && !sh.spilled.contains(&key);
                if overwrote_spill {
                    overwritten_spills.push((*si, *r, *c));
                }
                let delta = CellDelta {
                    dynamic: (before_dyn || after_dyn).then_some((before_dyn, after_dyn)),
                    sheet: *si,
                    row: *r,
                    col: *c,
                    before: before_cell,
                    after: after_cell,
                    before_style,
                    after_style,
                };
                data_changes.push(TxDataChange {
                    sheet: *si,
                    row: *r,
                    col: *c,
                    delta: delta.clone(),
                    overwrote_spill,
                });
                deltas.push(delta);
                recalc_cells.push((*si, *r, *c));
                touched_sheets.push(*si);
            }
        }

        for (si, r, c, style) in &payload.styles {
            let before_sid = wb.sheets[*si].style_of(*r, *c);
            if wb.styles.get(before_sid) != style {
                let after_sid = wb.styles.intern(style.clone());
                if after_sid != before_sid {
                    let sh = &mut wb.sheets[*si];
                    let cur_cell = sh.get(*r, *c).map(|v| v.into_owned()).unwrap_or_default();
                    sh.set_style(*r, *c, after_sid);
                    style_changes.push(TxStyleChange {
                        sheet: *si,
                        row: *r,
                        col: *c,
                        before_style: before_sid,
                        after_style: after_sid,
                    });
                    if let Some(existing) = deltas
                        .iter_mut()
                        .find(|d| d.sheet == *si && d.row == *r && d.col == *c)
                    {
                        existing.after_style = after_sid;
                    } else {
                        deltas.push(CellDelta {
                            dynamic: None,
                            sheet: *si,
                            row: *r,
                            col: *c,
                            before: cur_cell.clone(),
                            after: cur_cell,
                            before_style: before_sid,
                            after_style: after_sid,
                        });
                    }
                    touched_sheets.push(*si);
                }
            }
        }

        for (si, r, c, runs_opt) in &payload.rich {
            let sh = &mut wb.sheets[*si];
            let prev = sh.rich.get(&(*r, *c)).cloned();
            if prev != *runs_opt {
                let cur_cell = sh.get(*r, *c).map(|v| v.into_owned()).unwrap_or_default();
                match runs_opt {
                    Some(runs) if !runs.is_empty() => {
                        sh.rich.insert((*r, *c), runs.clone());
                    }
                    _ => {
                        sh.rich.remove(&(*r, *c));
                    }
                }
                sh.rich_dirty = true;
                sh.bump_display_style_revision();
                rich_changes.push(CellRichDelta {
                    sheet: *si,
                    row: *r,
                    col: *c,
                    before_cell: cur_cell.clone(),
                    after_cell: cur_cell,
                    before_runs: prev,
                    after_runs: runs_opt.clone(),
                });
                touched_sheets.push(*si);
            }
        }

        for (si, kind) in &payload.meta {
            let mut changed = false;
            match kind {
                SheetMetaKind::ColWidths(updates) => {
                    let sh = &mut wb.sheets[*si];
                    for &(c, w) in updates {
                        if (sh.cols.size(c) - w).abs() > 0.01 {
                            sh.cols.set(c, w);
                            sh.layout_dirty = true;
                            changed = true;
                        }
                    }
                    if changed {
                        sh.bump_display_style_revision();
                    }
                }
                SheetMetaKind::RowHeights(updates) => {
                    let sh = &mut wb.sheets[*si];
                    for &(r, h) in updates {
                        let height_diff = (sh.rows.size(r) - h).abs() > 0.01;
                        if height_diff {
                            sh.rows.set(r, h);
                        }
                        let auto_diff = sh.auto_row_heights.remove(&r);
                        if height_diff || auto_diff {
                            sh.layout_dirty = true;
                            changed = true;
                        }
                    }
                    if changed {
                        sh.bump_display_style_revision();
                    }
                }
                SheetMetaKind::RowHeightsAuto(updates) => {
                    let sh = &mut wb.sheets[*si];
                    for &(r, h, is_auto) in updates {
                        let height_diff = (sh.rows.size(r) - h).abs() > 0.01;
                        if height_diff {
                            sh.rows.set(r, h);
                        }
                        let target_auto = is_auto && sh.rows.custom_size_at(r).is_some();
                        let auto_diff = if target_auto {
                            sh.auto_row_heights.insert(r)
                        } else {
                            sh.auto_row_heights.remove(&r)
                        };
                        if height_diff || auto_diff {
                            sh.layout_dirty = true;
                            changed = true;
                        }
                    }
                    if changed {
                        sh.bump_display_style_revision();
                    }
                }
                SheetMetaKind::HiddenRows(updates) => {
                    let sh = &mut wb.sheets[*si];
                    for &(r, hide) in updates {
                        let cur = sh.hidden_rows_user.contains(&r);
                        if cur != hide {
                            if hide {
                                sh.hidden_rows_user.insert(r);
                            } else {
                                sh.hidden_rows_user.remove(&r);
                            }
                            sh.layout_dirty = true;
                            changed = true;
                            filter_changed = true;
                        }
                    }
                }
                SheetMetaKind::HiddenCols(updates) => {
                    let sh = &mut wb.sheets[*si];
                    for &(c, hide) in updates {
                        let cur = sh.hidden_cols.contains(&c);
                        if cur != hide {
                            if hide {
                                sh.hidden_cols.insert(c);
                            } else {
                                sh.hidden_cols.remove(&c);
                            }
                            sh.layout_dirty = true;
                            changed = true;
                        }
                    }
                }
                SheetMetaKind::Freeze(freeze) => {
                    let sh = &mut wb.sheets[*si];
                    if sh.freeze != *freeze {
                        sh.freeze = *freeze;
                        sh.freeze_dirty = true;
                        changed = true;
                    }
                }
                SheetMetaKind::Note {
                    row,
                    col,
                    text,
                    author,
                } => {
                    let sh = &mut wb.sheets[*si];
                    let key = CellRef::new(*row, *col);
                    let target = text.as_ref().map(|t| crate::notes::Note {
                        r: *row,
                        c: *col,
                        text: t.clone(),
                        author: author.clone(),
                    });
                    if sh.notes.get(&key) != target.as_ref() {
                        match target {
                            Some(n) => {
                                sh.notes.insert(key, n);
                            }
                            None => {
                                sh.notes.remove(&key);
                            }
                        }
                        sh.notes_dirty = true;
                        sh.bump_display_style_revision();
                        changed = true;
                    }
                }
                SheetMetaKind::Thread { row, col, thread } => {
                    let sh = &mut wb.sheets[*si];
                    let key = CellRef::new(*row, *col);
                    if sh.threads.get(&key) != thread.as_ref() {
                        match thread {
                            Some(t) => {
                                sh.threads.insert(key, t.clone());
                            }
                            None => {
                                sh.threads.remove(&key);
                            }
                        }
                        sh.threads_dirty = true;
                        sh.bump_display_style_revision();
                        changed = true;
                    }
                }
                SheetMetaKind::Hyperlink {
                    row,
                    col,
                    target,
                    tooltip,
                } => {
                    let sh = &mut wb.sheets[*si];
                    let next = target.as_ref().map(|t| crate::hyperlinks::Hyperlink::retarget(
                        sh.hyperlinks.get(&(*row, *col)), t, tooltip.clone(),
                    ));
                    if sh.hyperlinks.get(&(*row, *col)) != next.as_ref() {
                        match next {
                            Some(h) => {
                                sh.hyperlinks.insert((*row, *col), h);
                            }
                            None => {
                                sh.hyperlinks.remove(&(*row, *col));
                            }
                        }
                        sh.hyperlinks_dirty = true;
                        changed = true;
                    }
                }
                SheetMetaKind::AutoFilter { range } => {
                    let sh = &mut wb.sheets[*si];
                    let cur_range = sh.filter.as_ref().map(|f| f.range);
                    if cur_range != *range {
                        sh.filter = range.map(|(r1, c1, r2, c2)| {
                            crate::sort_filter::Filter::new(r1, c1, r2, c2)
                        });
                        sh.filter_dirty = true;
                        filter_changed = true;
                        changed = true;
                    }
                }
                SheetMetaKind::SheetFilter {
                    after,
                    after_hidden,
                    after_adv,
                    ..
                } => {
                    if let Some(vis_changed) = wb.apply_sheet_filter_wire(
                        *si,
                        after.as_deref(),
                        after_hidden.as_deref(),
                        *after_adv,
                    ) {
                        filter_changed |= vis_changed;
                        changed = true;
                    }
                }
                kind if kind.is_peer_eq_meta() => {
                    let (meta_changed, needs_recalc) = wb.apply_remote_peer_eq_meta(*si, kind);
                    changed |= meta_changed;
                    filter_changed |= needs_recalc;
                }
                _ => {}
            }
            if changed {
                applied_meta.push((*si, kind.clone()));
                touched_sheets.push(*si);
            }
        }

        overwritten_spills.sort_unstable();
        overwritten_spills.dedup();
        recalc_cells.sort_unstable();
        recalc_cells.dedup();
        touched_sheets.sort_unstable();
        touched_sheets.dedup();

        let changes = TxChangeSet {
            data: data_changes,
            styles: style_changes,
            meta: TxMetaChanges {
                sheet_meta: applied_meta,
                rich: rich_changes.clone(),
                overwritten_spills: overwritten_spills.clone(),
                defined_names_changed: false,
                retired_spills: Vec::new(),
            },
        };
        let has_changes = !changes.is_empty();
        if has_changes {
            wb.dirty = true;
        }
        let recalc = if filter_changed || (wb.precision_as_displayed && !changes.styles.is_empty())
        {
            RecalcScope::Full
        } else if !recalc_cells.is_empty() {
            RecalcScope::Cells(recalc_cells)
        } else {
            RecalcScope::None
        };
        let sheet_ids = touched_sheets
            .iter()
            .filter_map(|&idx| wb.sheets.get(idx).map(|s| (idx, s.identity)))
            .collect();
        let focus = touched_sheets
            .first()
            .copied()
            .map(|si| {
                deltas
                    .first()
                    .map(|d| (d.sheet, d.row, d.col))
                    .unwrap_or((si, 0, 0))
            })
            .unwrap_or((0, 0, 0));

        let deltas = Arc::new(deltas);
        Ok(TxCommit {
            label: "远端同步".into(),
            focus,
            delta: TxDelta::CellBatch {
                deltas: deltas.clone(),
                sheet_ids,
                rich: rich_changes,
                overwritten_spills,
                inherited_before: Vec::new(),
                vm: Vec::new(),
                arrays: Vec::new(),
            },
            changes,
            collab_sync: TxCollabSync::default(),
            effects: TxEffects {
                recalc,
                invalidate_deps: false,
                invalidate_render_caches: has_changes,
                coord_changed: false,
                structural: false,
                detached_sources: false,
                revision_deltas: deltas,
                touched_sheets,
                new_focus: None,
                external_ref_changes: Vec::new(),
            },
            delivery: TxDeliveryState::RemoteApplied,
            by_site: 0,
        })
    }
}

#[inline]
fn map_subtotal_error(err: &str) -> TxError {
    if err == crate::subtotal::FILTER_CONFLICT {
        TxError::WriteBlocked
    } else if err == crate::subtotal::PIVOT_CONFLICT {
        TxError::Conflict(CellShiftConflict::Pivot)
    } else if err == crate::subtotal::ARRAY_CONFLICT {
        TxError::Conflict(CellShiftConflict::ArrayOrSpill)
    } else {
        TxError::Conflict(CellShiftConflict::Overflow)
    }
}

fn rect_overlaps_any_workbook_pivot(wb: &Workbook, sheet: usize, rect: (u32, u32, u32, u32)) -> bool {
    let Some(sh) = wb.sheets.get(sheet) else {
        return false;
    };
    let (r1, c1, r2, c2) = (
        rect.0.min(rect.2),
        rect.1.min(rect.3),
        rect.0.max(rect.2),
        rect.1.max(rect.3),
    );
    let overlaps = |a: (u32, u32, u32, u32)| {
        let (ar1, ac1, ar2, ac2) = (a.0.min(a.2), a.1.min(a.3), a.0.max(a.2), a.1.max(a.3));
        ar1 <= r2 && r1 <= ar2 && ac1 <= c2 && c1 <= ac2
    };
    for p in wb.pivots.iter().filter(|p| p.target_sheet == sheet) {
        if overlaps(p.rect) || overlaps((p.anchor.0, p.anchor.1, p.anchor.0, p.anchor.1)) {
            return true;
        }
        if p.last_meta
            .filter_buttons
            .iter()
            .any(|b| overlaps((b.row, b.col, b.row, b.col)))
        {
            return true;
        }
    }
    wb.external_pivots
        .iter()
        .any(|p| p.sheet_id == sh.identity && overlaps(p.rect))
}

fn axis_insert_splits_merge_or_array(sh: &Sheet, is_col: bool, target: u32) -> Result<(), TxError> {
    for &(mr1, mc1, mr2, mc2) in sh.merges.iter() {
        let (lo, hi) = if is_col {
            (mc1.min(mc2), mc1.max(mc2))
        } else {
            (mr1.min(mr2), mr1.max(mr2))
        };
        if lo < target && target <= hi {
            return Err(TxError::Conflict(CellShiftConflict::PartialMerge));
        }
    }
    for &(_, (ar1, ac1, ar2, ac2)) in &sh.arrays {
        let (lo, hi) = if is_col {
            (ac1.min(ac2), ac1.max(ac2))
        } else {
            (ar1.min(ar2), ar1.max(ar2))
        };
        if lo < target && target <= hi {
            return Err(TxError::Conflict(CellShiftConflict::ArrayOrSpill));
        }
    }
    Ok(())
}

/// Check just the output rectangle. Extra writes outside a simulated table
/// cannot make a partially covered output area valid.
pub fn partially_covers_legacy_array(sheet: &Sheet, rect: crate::transfer::Rect) -> bool {
    use crate::transfer::RegionCoverage;
    let classify = RegionCoverage::by_rectangle(rect);
    sheet.arrays.iter().any(|&(_, area)| classify(area) == RegionCoverage::Partial)
}

fn legacy_array_coverage(
    arrays: &[(CellRef, crate::transfer::Rect)],
    coords: &[(u32, u32)],
) -> Vec<crate::transfer::RegionCoverage> {
    let targets: Vec<_> = arrays.iter().map(|&(_, rect)| rect).collect();
    crate::transfer::region_coverage(&targets, coords, &[])
}

fn has_partial_array_coverage(
    arrays: &[(CellRef, crate::transfer::Rect)],
    coords: &[(u32, u32)],
) -> bool {
    legacy_array_coverage(arrays, coords).contains(&crate::transfer::RegionCoverage::Partial)
}

/// Canonicalize legacy CSE array entries (`(anchor, rect)`) into deterministic sorted order.
pub fn canonical_legacy_arrays(
    arrays: &[(CellRef, (u32, u32, u32, u32))],
) -> Vec<(CellRef, (u32, u32, u32, u32))> {
    crate::peer_meta::canonical_legacy_arrays(arrays)
}

/// Remove every legacy CSE array entry in `arrays` whose full normalized rectangle is
/// completely covered by `sorted_dedup_coords`, returning `true` if any entry was removed.
pub fn remove_fully_covered_arrays(
    arrays: &mut Vec<(CellRef, (u32, u32, u32, u32))>,
    sorted_dedup_coords: &[(u32, u32)],
) -> bool {
    use crate::transfer::RegionCoverage;
    if arrays.is_empty() || sorted_dedup_coords.is_empty() {
        return false;
    }
    let coverage = legacy_array_coverage(arrays, sorted_dedup_coords);
    let prev = arrays.len();
    let mut hits = coverage.into_iter();
    arrays.retain(|_| hits.next() != Some(RegionCoverage::Full));
    arrays.len() != prev
}

fn legacy_arrays_meta_from_edits(
    edits: &[crate::undo::ArrayEdit],
) -> Vec<(usize, crate::sync::SheetMetaKind)> {
    let mut out = Vec::new();
    for edit in edits {
        let before = crate::peer_meta::canonical_legacy_arrays(&edit.before);
        let after = crate::peer_meta::canonical_legacy_arrays(&edit.after);
        if before != after {
            out.push((
                edit.sheet,
                crate::sync::SheetMetaKind::LegacyArrays { before, after },
            ));
        }
    }
    out
}

fn attach_cell_batch_arrays(commit: &mut TxCommit, arrays: Vec<crate::undo::ArrayEdit>) {
    if arrays.is_empty() {
        return;
    }
    let meta = legacy_arrays_meta_from_edits(&arrays);
    for edit in &arrays {
        if !commit.effects.touched_sheets.contains(&edit.sheet) {
            commit.effects.touched_sheets.push(edit.sheet);
        }
    }
    commit.effects.touched_sheets.sort_unstable();
    commit.effects.touched_sheets.dedup();
    commit.effects.recalc = RecalcScope::Full;
    commit.effects.invalidate_deps = true;
    commit.effects.invalidate_render_caches = true;
    commit.changes.meta.sheet_meta.extend(meta.clone());
    commit.collab_sync.meta.extend(meta);
    if let TxDelta::CellBatch { arrays: target, .. } = &mut commit.delta {
        *target = arrays;
    }
}

#[inline]
/// Shared precheck for [`TxIntent::DeleteCanvasObjects`]: the sheet must exist and allow
/// object edits, at least one object must be named, and every index must be in range.
fn validate_delete_canvas_objects(
    wb: &Workbook,
    sheet: usize,
    charts: &[usize],
    pictures: &[usize],
    shapes: &[usize],
) -> Result<(), TxError> {
    let sh = wb.sheets.get(sheet).ok_or(TxError::InvalidSheet)?;
    if sh
        .protection
        .as_ref()
        .is_some_and(|p| !p.can(crate::protection::ProtOp::EditObjects))
    {
        return Err(TxError::WriteBlocked);
    }
    if charts.is_empty() && pictures.is_empty() && shapes.is_empty() {
        return Err(TxError::NoOp);
    }
    if charts.iter().any(|&i| i >= sh.charts.len())
        || pictures.iter().any(|&i| i >= sh.pictures.len())
        || shapes.iter().any(|&i| i >= sh.textboxes.len())
    {
        return Err(TxError::CollabRejected);
    }
    Ok(())
}

fn cell_input_changed(before: &Cell, after: &Cell) -> bool {
    if before.formula.is_some() || after.formula.is_some() {
        before.formula != after.formula
    } else {
        !crate::undo::undo_values_eq(&before.value, &after.value)
    }
}

/// Keep forward and history delivery in agreement about authored input changes.
#[inline]
pub(crate) fn delta_changes_input(d: &CellDelta, overwrote_spill: bool) -> bool {
    overwrote_spill
        || d.dynamic.is_some_and(|(before, after)| before != after)
        || cell_input_changed(&d.before, &d.after)
}

// Both history replay and delta classification use binary search. Public
// constructors also accept batches assembled in selection or traversal order.
fn canonicalize_spill_keys(keys: &mut Vec<(usize, u32, u32)>) {
    if !keys.is_sorted() {
        keys.sort_unstable();
    }
    keys.dedup();
}

fn classify_cell_deltas(
    deltas: &[CellDelta],
    overwritten_spills: &[(usize, u32, u32)],
) -> (
    Vec<TxDataChange>,
    Vec<TxStyleChange>,
    Vec<(usize, u32, u32)>,
    Vec<TxStyleSyncItem>,
) {
    let mut data_changes = Vec::new();
    let mut style_changes = Vec::new();
    let mut sync_cells = Vec::new();
    let mut sync_styles = Vec::new();
    for d in deltas {
        let overwrote_spill = overwritten_spills
            .binary_search(&(d.sheet, d.row, d.col))
            .is_ok();
        let style_changed = d.before_style != d.after_style;
        if delta_changes_input(d, overwrote_spill) {
            data_changes.push(TxDataChange {
                sheet: d.sheet,
                row: d.row,
                col: d.col,
                delta: d.clone(),
                overwrote_spill,
            });
            sync_cells.push((d.sheet, d.row, d.col));
        }
        if style_changed {
            style_changes.push(TxStyleChange {
                sheet: d.sheet,
                row: d.row,
                col: d.col,
                before_style: d.before_style,
                after_style: d.after_style,
            });
            sync_styles.push(TxStyleSyncItem {
                sheet: d.sheet,
                row: d.row,
                col: d.col,
                style_id: d.after_style,
            });
        }
    }
    (data_changes, style_changes, sync_cells, sync_styles)
}

fn append_stripped_rich_sync_coords(
    rich: &[CellRichDelta],
    sync_cells: &mut Vec<(usize, u32, u32)>,
) {
    if rich.is_empty() { return; }
    let mut missing: std::collections::HashSet<_> = rich.iter()
        .filter(|rd| rd.after_runs.is_none())
        .map(|rd| (rd.sheet, rd.row, rd.col)).collect();
    if missing.is_empty() { return; }
    for coord in sync_cells.iter() {
        missing.remove(coord);
    }
    for rd in rich {
        let coord = (rd.sheet, rd.row, rd.col);
        if rd.after_runs.is_none() && missing.remove(&coord) {
            sync_cells.push(coord);
        }
    }
}

fn structure_touched_sheets(
    before: &StructureSnapshot,
    _wb: &Workbook,
    sheet_idx: usize,
) -> Vec<usize> {
    let mut sheets = vec![sheet_idx];
    sheets.extend(before.foreign_sheets());
    sheets.sort_unstable();
    sheets.dedup();
    sheets
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Value, formula::recalc_all_force, undo::UndoStack};

    #[test]
    fn m308_offline_shift_restores_foreign_link_with_its_target() {
        let tmp = tempfile::tempdir().unwrap();
        let mut w = Workbook::new_blank();
        w.sheets[0].name = "Data".into();
        w.sheets[0].set(2, 1, Cell { value: Value::Number(100.), formula: None });
        w.sheets.push(crate::Sheet::new("Index"));
        for (r, s) in [(0, "#Data!B3"), (1, "#Data!D3")] {
            let page = &mut w.sheets[1];
            page.set(r, 0, Cell { value: Value::text("go"), formula: None });
            page.hyperlinks
                .insert((r, 0), crate::hyperlinks::Hyperlink { location: s.into(), ..Default::default() });
            page.hyperlinks_dirty = true;
        }
        let check = |w: &Workbook, moved: bool| {
            let old = if moved { 3 } else { 2 };
            assert_eq!(w.sheet(0).value(old, 1), Value::Number(100.));
            assert_eq!(w.sheet(0).value(5 - old, 1), Value::Empty);
            let links = &w.sheet(1).hyperlinks;
            assert_eq!(links[&(0, 0)].location, if moved { "#Data!B4" } else { "#Data!B3" });
            assert_eq!(links[&(1, 0)].location, "#Data!D3");
        };
        let mut stack = UndoStack::new();
        let shift = CellShift::new((1, 1, 1, 1), crate::cells::Shift::Vertical, true);
        stack.push_tx(WorkbookTx::execute(&mut w, TxIntent::from_cell_shift(0, &shift), (0, 1, 1)).unwrap());
        check(&w, true);
        for redo in [false, true] {
            let result = if redo {
                stack.redo_workbook(&mut w, |_, _, _, _| true)
            } else {
                stack.undo_workbook(&mut w, |_, _, _, _| true)
            }
            .unwrap();
            assert_eq!(result.skipped, 0);
            check(&w, redo);
            let file = tmp.path().join(format!("index-{redo}.xlsx"));
            crate::xlsx::save_atomic(&file, &w).unwrap();
            check(&crate::xlsx::load(&file).unwrap(), redo);
        }
    }

    #[test]
    fn delete_canvas_objects_is_one_undo_step_and_matches_room_patch() {
        use crate::charts::Chart;
        use crate::pic::Picture;
        use crate::textbox::TextBox;

        let pic = |name: &str| Picture {
            part: format!("xl/media/{name}.png"),
            name: name.into(),
            rect: (0, 0, 2, 2),
            data: Some(std::sync::Arc::new(vec![1, 2, 3])),
            ..Default::default()
        };
        let mut wb = Workbook::new_blank();
        {
            let sh = &mut wb.sheets[0];
            sh.pictures = vec![pic("p0"), pic("p1"), pic("p2")];
            let saved = Chart {
                title: "saved".into(),
                part: "xl/charts/chart1.xml".into(),
                drawing: "xl/drawings/drawing1.xml".into(),
                picture_depth: 3,
                ..Default::default()
            };
            let kept = Chart {
                title: "kept".into(),
                picture_depth: 2,
                ..Default::default()
            };
            sh.charts = vec![saved, kept].into();
            sh.textboxes = vec![
                TextBox { id: 1, name: "a".into(), ..Default::default() },
                TextBox { id: 2, name: "b".into(), ..Default::default() },
            ];
        }
        wb.dirty = false;
        type Snap = (Vec<String>, Vec<(String, usize)>, Vec<(String, String)>, Vec<u32>);
        let snap = |wb: &Workbook| -> Snap {
            let sh = &wb.sheets[0];
            (
                sh.pictures.iter().map(|p| p.name.clone()).collect(),
                sh.charts.iter().map(|c| (c.title.clone(), c.picture_depth)).collect(),
                sh.deleted_charts.clone(),
                sh.textboxes.iter().map(|t| t.id).collect(),
            )
        };
        let before = snap(&wb);
        let expected: Snap = (
            vec!["p1".into()],
            // "kept" sat above pictures 0 and 1; only picture 0 is deleted beneath it.
            vec![("kept".into(), 1)],
            vec![("xl/drawings/drawing1.xml".into(), "xl/charts/chart1.xml".into())],
            vec![1],
        );

        // Rejections leave the workbook untouched.
        let reject = |wb: &mut Workbook, charts: Vec<usize>, pictures: Vec<usize>, shapes: Vec<usize>| {
            WorkbookTx::execute(wb, TxIntent::DeleteCanvasObjects { sheet: 0, charts, pictures, shapes }, (0, 0, 0))
                .map(|_| ())
                .unwrap_err()
        };
        assert_eq!(reject(&mut wb, vec![], vec![], vec![]), TxError::NoOp);
        assert_eq!(reject(&mut wb, vec![2], vec![], vec![]), TxError::CollabRejected);
        let mut prot = crate::protection::SheetProtection::default();
        prot.sheet = true;
        prot.objects = true;
        prot.perms.edit_objects = false;
        wb.sheets[0].protection = Some(prot);
        assert_eq!(reject(&mut wb, vec![0], vec![0], vec![0]), TxError::WriteBlocked);
        assert!(matches!(
            crate::canvas_sync::CanvasObjectsPatch::prepare_delete_objects(&wb, 0, &[0], &[0], &[0], "x"),
            Err(crate::canvas_sync::CanvasPatchError::ProtectedSheet)
        ));
        wb.sheets[0].protection = None;
        assert_eq!(snap(&wb), before);
        assert!(!wb.dirty);

        // The room patch built from the same state lands on the same result and reverses cleanly.
        let patch = crate::canvas_sync::CanvasObjectsPatch::prepare_delete_objects(
            &wb, 0, &[0], &[0, 2], &[1], "删除对象",
        )
        .unwrap();
        let mut via_room = wb.clone();
        assert!(patch.apply(&mut via_room, true));
        assert_eq!(snap(&via_room), expected);
        assert!(patch.apply(&mut via_room, false));
        assert_eq!(snap(&via_room), before);

        let commit = WorkbookTx::execute(
            &mut wb,
            TxIntent::DeleteCanvasObjects {
                sheet: 0,
                charts: vec![0],
                pictures: vec![2, 0, 2],
                shapes: vec![1],
            },
            (0, 0, 0),
        )
        .unwrap();
        assert_eq!(commit.label, "删除对象");
        assert!(commit.delta.is_structural() && !commit.delta.is_empty());
        assert!(wb.dirty);
        assert_eq!(snap(&wb), expected);

        let mut undo = UndoStack::new();
        undo.push_tx(commit);
        undo.undo_workbook(&mut wb, |_, _, _, _| true).unwrap();
        assert_eq!(snap(&wb), before);
        assert!(!undo.can_undo(), "the mixed delete must be exactly one undo step");
        undo.redo_workbook(&mut wb, |_, _, _, _| true).unwrap();
        assert_eq!(snap(&wb), expected);
        assert!(!undo.can_redo());
    }

    #[test]
    fn compound_batches_validate_before_writing_and_sort_spill_ownership() {
        let mut wb = Workbook::new_blank();
        wb.sheets.push(Sheet::new("Second"));
        for sh in &mut wb.sheets {
            sh.set_with_dynamic_declaration(0, 0, Cell {
                formula: Some("=SEQUENCE(3)".into()), value: Value::Empty,
            }, true);
        }
        recalc_all_force(&mut wb);
        let batch = |si| CellBatchIntent::new(si, vec![CellWrite::cell(1, 0, Cell {
            formula: None, value: Value::Number(2.),
        })]);
        for second in [1, 2] {
            let result = WorkbookTx::execute_cell_batches(
                &mut wb, vec![batch(1), batch(second)], "invalid".into(), (1, 1, 0),
            );
            assert!(matches!(result, Err(TxError::InvalidSheet)));
            assert!(wb.sheet(1).input_state(1, 0).is_spill_tail());
        }
        let commit = WorkbookTx::execute_cell_batches(
            &mut wb, vec![batch(1), batch(0)], "compound".into(), (1, 1, 0),
        ).unwrap();
        assert_eq!(commit.collab_sync.overwritten_spills, [(0, 1, 0), (1, 1, 0)]);
        assert_eq!(commit.collab_sync.cells, [(1, 1, 0), (0, 1, 0)]);
        assert!(commit.collab_sync.wire_invariants_hold());
        assert!(commit.changes.data.iter().all(|d| d.overwrote_spill));
        assert!(wb.sheets.iter().all(|sh| !sh.input_state(1, 0).is_spill_tail()));
        let mut history = UndoStack::new();
        history.push_tx(commit);
        assert_eq!(history.undo_workbook(&mut wb, |_,_,_,_| true).unwrap().skipped, 0);
        assert!(wb.sheets.iter().all(|sh| sh.input_state(1, 0).is_spill_tail()));
        assert_eq!(history.redo_workbook(&mut wb, |_,_,_,_| true).unwrap().skipped, 0);
        assert!(wb.sheets.iter().all(|sh| !sh.input_state(1, 0).is_spill_tail()));
    }

    #[test]
    fn dense_batch_threshold_and_sparse_changes_keep_history_compact() {
        for n in [255, 256, 257, 4096] {
            let mut wb = Workbook::new_blank();
            let mut history = UndoStack::new();
            let fill = |last| {
                TxIntent::from_cell_batch(
                    0,
                    (0..n)
                        .map(|r| {
                            let value = Value::Number(if r == n - 1 { last } else { r as f64 });
                            CellWrite::cell(
                                r,
                                1,
                                Cell {
                                    value,
                                    formula: None,
                                },
                            )
                        })
                        .collect(),
                )
            };
            let first = WorkbookTx::execute(&mut wb, fill(123.), (0, 1, 1)).unwrap();
            assert_eq!(first.changes.data.len(), n as usize);
            history.push_tx(first);
            let edit = WorkbookTx::execute(&mut wb, fill(456.), (0, 1, 1)).unwrap();
            let TxDelta::CellBatch { deltas, .. } = &edit.delta else {
                panic!()
            };
            assert_eq!(deltas.len(), 1);
            assert!(deltas.capacity() < 16);
            assert_eq!(edit.collab_sync.cells, [(0, n - 1, 1)]);
            history.push_tx(edit);
            assert_eq!(
                history
                    .undo_workbook(&mut wb, |_, _, _, _| true)
                    .unwrap()
                    .skipped,
                0
            );
            assert_eq!(wb.sheet(0).value(n - 1, 1), Value::Number(123.));
            assert_eq!(
                history
                    .undo_workbook(&mut wb, |_, _, _, _| true)
                    .unwrap()
                    .skipped,
                0
            );
            assert!(wb.sheet(0).input_state(n - 1, 1).is_empty());
            let formula = Cell {
                value: Value::Number(456.),
                formula: Some("=456".into()),
            };
            wb.sheets[0].set(n - 1, 1, formula.clone());
            let replace = WorkbookTx::execute(&mut wb, fill(456.), (0, 1, 1)).unwrap();
            assert_eq!(
                replace.effects.revision_deltas.last().unwrap().before,
                formula
            );
            history.push_tx(replace);
            assert_eq!(
                history
                    .undo_workbook(&mut wb, |_, _, _, _| true)
                    .unwrap()
                    .skipped,
                0
            );
            assert_eq!(wb.sheet(0).formula_of(n - 1, 1), Some("=456"));
        }
    }

    #[test]
    fn dense_literal_batch_shares_audit_until_partial_undo() {
        let mut wb = Workbook::new_blank();
        let mut bold = wb.styles.get(0).clone();
        bold.bold = true;
        let sid = wb.styles.intern(bold);
        wb.sheets[0].set_row_style(5, sid);
        let values = |r| Cell {
            value: if r % 2 == 0 {
                Value::Number(r as f64)
            } else {
                Value::text(format!("部门{r}"))
            },
            formula: None,
        };
        let fill = || {
            TxIntent::from_cell_batch(
                0,
                (0..2048)
                    .map(|r| CellWrite::cell(r, 1, values(r)))
                    .collect(),
            )
        };
        let commit = WorkbookTx::execute(&mut wb, fill(), (0, 1, 1)).unwrap();
        let TxDelta::CellBatch { deltas, .. } = &commit.delta else {
            panic!()
        };
        let audit = Arc::clone(&commit.effects.revision_deltas);
        assert!(Arc::ptr_eq(deltas, &audit));
        assert_eq!(audit.len(), 2048);
        assert_eq!(commit.changes.data.len(), audit.len());
        assert!(commit.changes.styles.is_empty());
        assert_eq!(commit.effects.touched_sheets, [0]);
        assert_eq!(commit.collab_sync.cells, commit.recalc_cells());
        assert_eq!(commit.collab_sync.cells[2047], (0, 2047, 1));
        assert_eq!((audit[5].before_style, audit[5].after_style), (sid, sid));
        assert!(wb.dirty);
        assert!(
            WorkbookTx::execute(&mut wb, fill(), (0, 1, 1))
                .unwrap()
                .is_noop()
        );

        let mut history = UndoStack::new();
        history.push_tx(commit);
        wb.sheets[0].set(7, 1, values(99));
        let undone = history.undo_workbook(&mut wb, |_, _, _, _| true).unwrap();
        assert_eq!((undone.skipped, undone.touched.len()), (1, 2047));
        assert_eq!(audit.len(), 2048);
        assert_eq!(audit[7].after, values(7));
        assert!(wb.sheets[0].input_state(5, 1).is_empty());
        assert_eq!(wb.sheets[0].explicit_style_of(5, 1), None);
        let redone = history.redo_workbook(&mut wb, |_, _, _, _| true).unwrap();
        assert_eq!((redone.skipped, redone.touched.len()), (0, 2047));
        for r in 0..2048 {
            assert_eq!(
                wb.sheets[0].value(r, 1),
                values(if r == 7 { 99 } else { r }).value
            );
        }
        assert_eq!(wb.sheets[0].style_of(5, 1), sid);
    }

    #[test]
    fn ordered_and_repeated_cell_batches_preserve_first_touch_and_history() {
        for coords in [
            vec![(0, 0), (1, 0), (0, 1), (1, 1)],
            vec![(0, 0), (0, 1), (1, 0), (1, 1)],
            vec![(0, 0), (0, 0), (1, 0), (1, 0)],
            vec![(2, 1), (0, 1), (2, 1), (1, 0)],
        ] {
            let mut wb = Workbook::new_blank();
            let mut expected = Vec::new();
            let mut writes = Vec::new();
            for (i, &(r, c)) in coords.iter().enumerate() {
                if !expected.contains(&(0, r, c)) {
                    expected.push((0, r, c));
                }
                let cell = Cell { value: Value::Number(i as f64), formula: None };
                writes.push(CellWrite::cell(r, c, cell));
            }
            let commit = WorkbookTx::execute(
                &mut wb, TxIntent::from_cell_batch(0, writes), (0, 0, 0),
            ).unwrap();
            assert_eq!(commit.collab_sync.cells, expected);
            assert_eq!(commit.changes.data.len(), expected.len());
            let mut history = UndoStack::new();
            history.push_tx(commit);
            assert_eq!(history.undo_workbook(&mut wb, |_, _, _, _| true).unwrap().skipped, 0);
            assert!(coords.iter().all(|&(r, c)| wb.sheet(0).input_state(r, c).is_empty()));
            assert_eq!(history.redo_workbook(&mut wb, |_, _, _, _| true).unwrap().skipped, 0);
            for (_, r, c) in expected {
                let last = coords.iter().rposition(|&pos| pos == (r, c)).unwrap();
                assert_eq!(wb.sheet(0).value(r, c), Value::Number(last as f64));
            }
        }
    }

    #[test]
    fn retiring_anchor_with_literal_and_style_tail_writes_replays_in_either_order() {
        for reverse in [false, true] {
            let mut wb = Workbook::new_blank();
            wb.sheets[0].set_with_dynamic_declaration(
                0, 0, Cell { formula: Some("=SEQUENCE(3)".into()), ..Cell::default() }, true,
            );
            recalc_all_force(&mut wb);
            let mut style = wb.styles.get(0).clone();
            style.bold = !style.bold;
            let bold = wb.styles.intern(style);
            let mut writes = vec![
                CellWrite::cell(0, 0, Cell::default()),
                // Same displayed value, but this one becomes an authored literal.
                CellWrite::cell(1, 0, Cell { value: Value::Number(2.0), formula: None }),
                CellWrite::cell_and_style(2, 0, Cell::default(), bold),
            ];
            if reverse {
                writes.reverse();
            }
            let commit = WorkbookTx::execute(
                &mut wb, TxIntent::from_cell_batch(0, writes), (0, 0, 0),
            ).unwrap();
            assert_eq!(commit.collab_sync.overwritten_spills, vec![(0, 1, 0)]);
            assert!(!commit.collab_sync.cells.contains(&(0, 2, 0)));
            let mut history = UndoStack::new();
            history.push_tx(commit);
            for _ in 0..2 {
                assert_eq!(history.undo_workbook(&mut wb, |_, _, _, _| true).unwrap().skipped, 0);
                recalc_all_force(&mut wb);
                let sh = &wb.sheets[0];
                assert_eq!(sh.value(0, 0), Value::Number(1.0));
                assert!(sh.spilled.contains(&CellRef::new(1, 0)));
                assert!(sh.spilled.contains(&CellRef::new(2, 0)));
                assert_eq!(sh.style_of(2, 0), 0);

                assert_eq!(history.redo_workbook(&mut wb, |_, _, _, _| true).unwrap().skipped, 0);
                recalc_all_force(&mut wb);
                let sh = &wb.sheets[0];
                assert_eq!(sh.value(0, 0), Value::Empty);
                assert_eq!(sh.value(1, 0), Value::Number(2.0));
                assert_eq!(sh.value(2, 0), Value::Empty);
                assert_eq!(sh.style_of(2, 0), bold);
                assert!(sh.spilled.is_empty());
            }
        }
    }

    #[test]
    fn transform_text_in_rect_uses_authored_input_and_skips_spills_and_non_text() {
        let mut wb = Workbook::new_blank();
        {
            let sh = &mut wb.sheets[0];
            sh.set(0, 0, Cell { value: Value::Text("  hello  ".into()), formula: None });
            sh.set(1, 0, Cell { value: Value::Text("clean".into()), formula: None });
            sh.set(2, 0, Cell { value: Value::Number(42.0), formula: None });
            sh.set(3, 0, Cell { value: Value::Empty, formula: Some("=IF(SEQUENCE(2)>0,\"  spill  \",\"\")".into()) });
            // Outside target rect (row 6): must remain untouched.
            sh.set(6, 0, Cell { value: Value::Text("  outside  ".into()), formula: None });
        }
        recalc_all_force(&mut wb);
        assert_eq!(wb.sheets[0].value(3, 0), Value::Text("  spill  ".into()));
        assert_eq!(wb.sheets[0].value(4, 0), Value::Text("  spill  ".into()));
        assert!(wb.sheets[0].spilled.contains(&CellRef::new(4, 0)));

        // Reversed rect coordinates must normalize cleanly and skip derived spill tail (4, 0).
        let intent = CellBatchIntent::transform_text_in_rect(&wb, 0, (5, 2, 0, 0), |s| {
            let trimmed = s.trim();
            (trimmed != s).then(|| trimmed.to_owned())
        })
        .unwrap();
        assert_eq!(intent.writes.len(), 1);
        assert_eq!(intent.writes[0].row, 0);
        assert_eq!(intent.writes[0].col, 0);
        assert_eq!(
            intent.writes[0].cell,
            Some(Cell { value: Value::Text("hello".into()), formula: None })
        );

        wb.dirty = false;
        let commit = WorkbookTx::execute(&mut wb, intent.into(), (0, 0, 0)).unwrap();
        assert!(!commit.is_noop());
        assert!(commit.should_record_undo());
        assert!(commit.should_broadcast());
        assert!(commit.collab_sync.wire_invariants_hold());
        assert!(wb.dirty);
        assert_eq!(wb.sheets[0].value(0, 0), Value::Text("hello".into()));
        assert_eq!(wb.sheets[0].value(6, 0), Value::Text("  outside  ".into()));
        assert!(wb.sheets[0].spilled.contains(&CellRef::new(4, 0)));

        // Re-running the same transform yields an empty batch -> strict no-op.
        wb.dirty = false;
        let noop_intent = CellBatchIntent::transform_text_in_rect(&wb, 0, (0, 0, 5, 2), |s| {
            let trimmed = s.trim();
            (trimmed != s).then(|| trimmed.to_owned())
        })
        .unwrap();
        assert!(noop_intent.is_empty());
        let noop_commit = WorkbookTx::execute(&mut wb, noop_intent.into(), (0, 0, 0)).unwrap();
        assert!(noop_commit.is_noop());
        assert!(!noop_commit.should_record_undo());
        assert!(!noop_commit.should_broadcast());
        assert!(!wb.dirty);

        // Bounds & sheet validation errors.
        assert_eq!(
            CellBatchIntent::transform_text_in_rect(&wb, 99, (0, 0, 1, 1), |_| None).unwrap_err(),
            TxError::InvalidSheet
        );
        assert_eq!(
            CellBatchIntent::transform_text_in_rect(
                &wb,
                0,
                (0, 0, crate::sync::MAX_ROWS, 0),
                |_| None
            )
            .unwrap_err(),
            TxError::InvalidCellCoord
        );
    }

    #[test]
    fn tx_commit_contract_is_exact_across_noop_style_value_mixed_rich_and_remote() {
        use crate::richtext::RichRun;
        use crate::sync::SheetMetaKind;

        let mut wb = Workbook::new_blank();
        let mut st = wb.styles.get(0).clone();
        st.bold = true;
        let bold_sid = wb.styles.intern(st);

        // 1. No-op empty batch
        let noop = WorkbookTx::execute(&mut wb, TxIntent::from_cell_batch(0, Vec::new()), (0, 0, 0)).unwrap();
        assert!(noop.is_noop());
        assert!(!noop.should_record_undo());
        assert!(!noop.should_broadcast());
        assert!(!noop.has_wire_sync());
        assert!(noop.recalc_cells().is_empty());

        // 2. Pure style batch
        let pure_style = WorkbookTx::execute(
            &mut wb,
            TxIntent::from_cell_batch(0, vec![CellWrite::style(0, 0, bold_sid)]),
            (0, 0, 0),
        )
        .unwrap();
        assert!(!pure_style.is_noop());
        assert!(pure_style.should_record_undo());
        assert!(pure_style.should_broadcast());
        assert!(pure_style.has_wire_sync());
        assert!(pure_style.changes.data.is_empty());
        assert_eq!(pure_style.changes.styles.len(), 1);
        assert!(pure_style.collab_sync.cells.is_empty());
        assert_eq!(pure_style.collab_sync.styles.len(), 1);
        assert_eq!(pure_style.effects.recalc, RecalcScope::None);
        assert!(pure_style.collab_sync.wire_invariants_hold());

        // 3. Pure value batch
        let pure_val = WorkbookTx::execute(
            &mut wb,
            TxIntent::from_cell_batch(
                0,
                vec![CellWrite::cell(
                    0,
                    1,
                    Cell { value: Value::Number(7.0), formula: None },
                )],
            ),
            (0, 0, 1),
        )
        .unwrap();
        assert!(!pure_val.is_noop());
        assert!(pure_val.should_record_undo());
        assert!(pure_val.should_broadcast());
        assert_eq!(pure_val.changes.data.len(), 1);
        assert!(pure_val.changes.styles.is_empty());
        assert_eq!(pure_val.collab_sync.cells, vec![(0, 0, 1)]);
        assert!(pure_val.collab_sync.styles.is_empty());
        assert_eq!(pure_val.recalc_cells(), vec![(0, 0, 1)]);

        // 4. Mixed value + style batch
        let mixed = WorkbookTx::execute(
            &mut wb,
            TxIntent::from_cell_batch(
                0,
                vec![CellWrite::cell_and_style(
                    1,
                    0,
                    Cell { value: Value::Text("mixed".into()), formula: None },
                    bold_sid,
                )],
            ),
            (0, 1, 0),
        )
        .unwrap();
        assert!(!mixed.is_noop());
        assert!(mixed.should_record_undo());
        assert!(mixed.should_broadcast());
        assert_eq!(mixed.changes.data.len(), 1);
        assert_eq!(mixed.changes.styles.len(), 1);
        assert_eq!(mixed.collab_sync.cells, vec![(0, 1, 0)]);
        assert_eq!(mixed.collab_sync.styles.len(), 1);

        // 5a. Rich-only edit (same plain text, added bold RichRun)
        let mut run = RichRun::plain("mixed");
        run.bold = true;
        let rich_only = TxCommit::from_cell_batch(
            "富文本格式",
            (0, 1, 0),
            Vec::new(),
            vec![(0, wb.sheets[0].identity)],
            vec![CellRichDelta {
                sheet: 0,
                row: 1,
                col: 0,
                before_cell: Cell { value: Value::Text("mixed".into()), formula: None },
                after_cell: Cell { value: Value::Text("mixed".into()), formula: None },
                before_runs: None,
                after_runs: Some(vec![run.clone()]),
            }],
            Vec::new(),
            false,
        );
        assert!(!rich_only.is_noop());
        assert!(rich_only.should_record_undo());
        assert!(rich_only.should_broadcast());
        assert!(rich_only.collab_sync.has_rich_additions());
        assert!(rich_only.collab_sync.wire_invariants_hold());

        // 5b. Stripping rich text via plain CellBatch covers coord in collab_sync.cells
        wb.sheets[0].rich.insert((1, 0), vec![run.clone()]);
        let strip_rich = WorkbookTx::execute(
            &mut wb,
            TxIntent::from_cell_batch(
                0,
                vec![CellWrite::cell(
                    1,
                    0,
                    Cell { value: Value::Text("plain".into()), formula: None },
                )],
            ),
            (0, 1, 0),
        )
        .unwrap();
        assert!(!strip_rich.is_noop());
        assert_eq!(strip_rich.collab_sync.rich.len(), 1);
        assert!(strip_rich.collab_sync.rich[0].after_runs.is_none());
        assert!(strip_rich.collab_sync.stripped_rich_covered_by_cells());
        assert!(strip_rich.collab_sync.wire_invariants_hold());

        // 5c. Stripped rich text inside MetaEdit also populates collab_sync.cells
        let mut meta_edit = MetaEdit::default();
        meta_edit.rich.push((
            (2, 0),
            Cell { value: Value::Text("rich".into()), formula: None },
            Cell { value: Value::Text("rich".into()), formula: None },
            Some(vec![run]),
            None,
        ));
        let meta_strip = TxCommit::from_meta("清除富文本", (0, 2, 0), meta_edit);
        assert!(!meta_strip.is_noop());
        assert!(meta_strip.collab_sync.stripped_rich_covered_by_cells());
        assert_eq!(meta_strip.collab_sync.cells, vec![(0, 2, 0)]);

        // 6. RemoteApplied: never records local undo, never broadcasts (even with builder chaining)
        let payload = mixed.build_collab_payload(&wb);
        let mut replica = Workbook::new_blank();
        let remote1 = WorkbookTx::apply_remote_sync(&mut replica, &payload).unwrap();
        assert_eq!(remote1.delivery, TxDeliveryState::RemoteApplied);
        assert!(!remote1.is_noop());
        assert!(!remote1.should_record_undo());
        assert!(!remote1.should_broadcast());
        assert!(!remote1.has_wire_sync());
        assert!(remote1.collab_sync.is_empty());

        let remote2 = WorkbookTx::apply_remote_sync(&mut replica, &payload).unwrap();
        assert!(remote2.is_noop());
        assert!(!remote2.should_record_undo());
        assert!(!remote2.should_broadcast());

        let remote_meta = TxCommit::from_meta("远端列宽", (0, 0, 0), MetaEdit::default())
            .with_delivery(TxDeliveryState::RemoteApplied)
            .with_meta_sync(vec![(0, SheetMetaKind::ColWidths(vec![(0, 120.0)]))]);
        assert!(!remote_meta.is_noop());
        assert!(!remote_meta.should_record_undo());
        assert!(!remote_meta.should_broadcast());
        assert!(remote_meta.collab_sync.is_empty());
    }

    #[test]
    fn execute_cell_batch_strip_rich_clears_same_text_runs_with_undo_and_redo() {
        let mut wb = Workbook::new_blank();
        let runs = vec![
            crate::richtext::RichRun {
                bold: true,
                ..crate::richtext::RichRun::plain("Hel")
            },
            crate::richtext::RichRun::plain("lo"),
        ];
        wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Text("Hello".into()),
                formula: None,
            },
        );
        wb.sheets[0].rich.insert((0, 0), runs.clone());
        wb.dirty = false;

        let commit = WorkbookTx::execute_cell_batch_strip_rich(
            &mut wb,
            CellBatchIntent::new(
                0,
                vec![CellWrite::cell(
                    0,
                    0,
                    Cell {
                        value: Value::Text("Hello".into()),
                        formula: None,
                    },
                )],
            ),
            "粘贴值到可见单元格",
            (0, 0, 0),
        )
        .unwrap();
        assert!(!commit.is_noop());
        assert!(wb.dirty);
        assert!(!wb.sheets[0].rich.contains_key(&(0, 0)));
        assert_eq!(wb.sheets[0].value(0, 0), Value::Text("Hello".into()));
        assert_eq!(commit.collab_sync.rich.len(), 1);
        assert!(commit.collab_sync.stripped_rich_covered_by_cells());

        let mut undo = crate::undo::UndoStack::new();
        undo.push_tx(commit);
        assert_eq!(undo.undo_workbook(&mut wb, |_, _, _, _| true).unwrap().skipped, 0);
        assert_eq!(wb.sheets[0].rich.get(&(0, 0)), Some(&runs));
        assert_eq!(undo.redo_workbook(&mut wb, |_, _, _, _| true).unwrap().skipped, 0);
        assert!(!wb.sheets[0].rich.contains_key(&(0, 0)));
    }

    #[test]
    fn apply_remote_sort_batch_matches_cell_by_cell_replay_bit_for_bit() {
        use crate::style::CellStyle;
        use crate::sync::{Op, ValueWire};

        let mut wb_ref = Workbook::new_blank();
        wb_ref.sheets.push(Sheet::new("RefSheet"));

        let s_bold = CellStyle {
            bold: true,
            ..Default::default()
        };
        let s_fill = CellStyle {
            fill: Some([0xEE, 0xF5, 0xFF]),
            format: "#,##0.00".into(),
            ..Default::default()
        };
        let s_col = CellStyle {
            italic: true,
            ..Default::default()
        };
        let s_row = CellStyle {
            underline: true,
            ..Default::default()
        };
        let sid_bold = wb_ref.styles.intern(s_bold.clone());
        let sid_fill = wb_ref.styles.intern(s_fill.clone());
        let sid_col = wb_ref.styles.intern(s_col.clone());
        let sid_row = wb_ref.styles.intern(s_row.clone());

        // Set up axis styles (so explicit sid=0 overrides row/col inheritance) and surviving cells
        // outside the sorted region on partially-covered pages.
        {
            let sh = &mut wb_ref.sheets[0];
            sh.set_col_style(1, sid_col);
            sh.set_row_style(5, sid_row);
            // Surviving rows above and below the sorted range [2..=620] + untouched column 7.
            sh.set(0, 0, Cell { value: Value::Number(999.0), formula: None });
            sh.set(0, 2, Cell { value: Value::Text("keep-top".into()), formula: None });
            sh.set(0, 3, Cell { value: Value::Number(1.0), formula: Some("=RefSheet!A1".into()) });
            sh.set(630, 0, Cell { value: Value::Number(777.0), formula: None });
            sh.set(10, 7, Cell { value: Value::Text("untouched-col".into()), formula: None });
            sh.set_style(0, 0, sid_bold);
            sh.set_style(630, 0, sid_fill);

            // Seed initial cells inside [2..=620, 0..=4] plus pre-existing cleared slots.
            for r in 2..=620u32 {
                sh.set(r, 0, Cell { value: Value::Number(r as f64), formula: None });
                sh.set(r, 1, Cell { value: Value::Text(format!("row-{r}").into()), formula: None });
                if r % 5 == 0 {
                    sh.set(
                        r,
                        2,
                        Cell {
                            value: Value::Number(r as f64 * 2.0),
                            formula: Some(format!("=A{}*2", r + 1).into()),
                        },
                    );
                } else {
                    sh.set(r, 2, Cell { value: Value::Bool(r % 2 == 0), formula: None });
                }
                if r % 10 == 0 {
                    sh.set(
                        r,
                        3,
                        Cell {
                            value: Value::Number(1.0),
                            formula: Some(format!("=RefSheet!A{}", r + 1).into()),
                        },
                    );
                }
                if r % 3 == 0 {
                    sh.set_style(r, 0, sid_bold);
                }
                if r % 4 == 0 {
                    sh.set_style(r, 1, sid_fill);
                }
            }
            // Create pre-existing cleared marks that incoming non-blank ops will overwrite.
            sh.remove(10, 4);
            sh.set(11, 4, Cell { value: Value::Number(5.0), formula: None });
            sh.remove(11, 4);
            sh.edited = false;
            sh.styles_dirty = false;
        }

        let mut wb_batch = wb_ref.clone();

        // Build > 2,400 ops across 5 columns and 3 pages (numbers, values, formulas, clears, duplicates).
        let mut ops: Vec<Arc<Op>> = Vec::new();
        let palette: Vec<Arc<CellStyle>> = vec![
            Arc::new(CellStyle::default()),
            Arc::new(s_bold.clone()),
            Arc::new(s_fill.clone()),
        ];
        let mut style_entries: Vec<(u32, u32, u32)> = Vec::new();
        let mut ts = 100u64;
        for r in 2..=620u32 {
            let src = 622 - r;
            // Col 0: pure numbers with periodic clears
            let v0 = if r % 17 == 0 {
                ValueWire::Empty
            } else {
                ValueWire::Number((src as f64) * 1.5)
            };
            ops.push(Arc::new(Op {
                sheet: 0,
                row: r,
                col: 0,
                value: v0,
                formula: None,
                ts,
                site: 2,
            }));
            ts += 1;
            // Col 1: text & bool values
            let v1 = if r % 19 == 0 {
                ValueWire::Bool(src % 2 == 0)
            } else {
                ValueWire::Text(format!("sorted-{src}").into())
            };
            ops.push(Arc::new(Op {
                sheet: 0,
                row: r,
                col: 1,
                value: v1,
                formula: None,
                ts,
                site: 2,
            }));
            ts += 1;
            // Col 2: mixed formulas & values
            let (v2, f2) = if r % 7 == 0 {
                (
                    ValueWire::Number(src as f64 * 3.0),
                    Some(Arc::<str>::from(format!("=A{}*3", r + 1))),
                )
            } else {
                (ValueWire::Number(src as f64), None)
            };
            ops.push(Arc::new(Op {
                sheet: 0,
                row: r,
                col: 2,
                value: v2,
                formula: f2,
                ts,
                site: 2,
            }));
            ts += 1;
            // Col 3: cross-sheet formula + clears
            let (v3, f3) = if r % 11 == 0 {
                (
                    ValueWire::Number(0.0),
                    Some(Arc::<str>::from(format!("=RefSheet!B{}", r + 1))),
                )
            } else {
                (ValueWire::Empty, None)
            };
            ops.push(Arc::new(Op {
                sheet: 0,
                row: r,
                col: 3,
                value: v3,
                formula: f3,
                ts,
                site: 2,
            }));
            ts += 1;
            // Col 4: write into previously cleared slot
            if r == 11 {
                ops.push(Arc::new(Op {
                    sheet: 0,
                    row: r,
                    col: 4,
                    value: ValueWire::Number(42.0),
                    formula: None,
                    ts,
                    site: 2,
                }));
                ts += 1;
            }
            // Styles across 3 palette entries including explicit default (0) over col/row axis styles
            style_entries.push((r, 0, (src % 3) as u32));
            style_entries.push((r, 1, ((src + 1) % 3) as u32));
        }

        // Reference cell-by-cell replay
        let mut ref_changes = 0usize;
        let mut ref_sample = Vec::new();
        let mut ref_seeds = Vec::new();
        {
            let sh = &mut wb_ref.sheets[0];
            for op in &ops {
                let cell = Cell {
                    value: (&op.value).into(),
                    formula: op.formula.clone(),
                };
                if ref_sample.len() < crate::revision::MAX_CELLS {
                    let old = sh.get(op.row, op.col).map(|c| c.into_owned()).unwrap_or_default();
                    ref_sample.push(crate::revision::Change {
                        r: op.row,
                        c: op.col,
                        before: crate::revision::Snap::from_cell(&old),
                        after: crate::revision::Snap::from_cell(&cell),
                        before_style: None,
                        after_style: None,
                    });
                }
                sh.set(op.row, op.col, cell);
                if ref_changes < 2_000 {
                    ref_seeds.push((0, op.row, op.col));
                }
                ref_changes += 1;
            }
            for &(r, c, pidx) in &style_entries {
                let sid = wb_ref.styles.intern((*palette[pidx as usize]).clone());
                wb_ref.sheets[0].set_style(r, c, sid);
            }
        }

        let f_rev_before = wb_batch.sheets[0].formula_revision();
        let st_rev_before = wb_batch.sheets[0].display_style_revision();
        let (batch_changes, batch_sample, batch_seeds) = wb_batch.apply_remote_sort_batch(
            0,
            &ops,
            &palette,
            &style_entries,
            crate::revision::MAX_CELLS,
            2_000,
        );

        assert_eq!(batch_changes, ref_changes);
        assert_eq!(batch_sample.len(), ref_sample.len());
        for (b, r) in batch_sample.iter().zip(&ref_sample) {
            assert_eq!(b.r, r.r);
            assert_eq!(b.c, r.c);
            assert_eq!(b.before, r.before);
            assert_eq!(b.after, r.after);
            assert_eq!(b.before_style, r.before_style);
            assert_eq!(b.after_style, r.after_style);
        }
        assert_eq!(batch_seeds, ref_seeds);
        assert_ne!(wb_batch.sheets[0].formula_revision(), f_rev_before);
        assert_ne!(wb_batch.sheets[0].display_style_revision(), st_rev_before);

        let sh_b = &wb_batch.sheets[0];
        let sh_r = &wb_ref.sheets[0];
        assert_eq!(sh_b.len(), sh_r.len());
        assert_eq!(sh_b.edited, sh_r.edited);
        assert_eq!(sh_b.styles_dirty, sh_r.styles_dirty);
        assert_eq!(sh_b.cleared, sh_r.cleared);
        assert_eq!(sh_b.style_edits, sh_r.style_edits);

        for r in 0..=635u32 {
            for c in 0..=7u32 {
                assert_eq!(
                    sh_b.get(r, c).map(|v| v.into_owned()),
                    sh_r.get(r, c).map(|v| v.into_owned()),
                    "cell mismatch at ({r}, {c})"
                );
                let eb = sh_b.explicit_style_of(r, c).map(|id| wb_batch.styles.get(id));
                let er = sh_r.explicit_style_of(r, c).map(|id| wb_ref.styles.get(id));
                assert_eq!(eb, er, "explicit style mismatch at ({r}, {c})");
                assert_eq!(
                    wb_batch.styles.get(sh_b.style_of(r, c)),
                    wb_ref.styles.get(sh_r.style_of(r, c)),
                    "effective style mismatch at ({r}, {c})"
                );
            }
        }
    }

    #[test]
    fn tx_delete_col_intervals_and_structural_with_cells_atomic_undo_redo_and_guards() {
        // 1) DeleteColIntervals: disjoint columns [1..=1, 3..=4], cross-sheet formula rewrite, 1-step undo/redo
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Data".into();
        wb.sheets.push(Sheet::new("Ref"));
        for c in 0..6u32 {
            wb.sheets[0].set(
                0,
                c,
                Cell {
                    value: Value::Number((c + 1) as f64 * 10.0),
                    formula: None,
                },
            );
        }
        wb.sheets[1].set(
            0,
            0,
            Cell {
                value: Value::Empty,
                formula: Some("=Data!C1+Data!F1".into()),
            },
        );
        crate::formula::recalc_all_force(&mut wb);
        assert_eq!(wb.sheets[1].value(0, 0), Value::Number(90.0)); // 30 + 60

        let mut undo = crate::undo::UndoStack::default();
        let intent = TxIntent::from_delete_col_intervals(0, vec![(1, 1), (3, 4)]);
        let commit = WorkbookTx::execute(&mut wb, intent, (0, 0, 1)).expect("delete col intervals");
        undo.push_tx(commit);
        crate::formula::recalc_all_force(&mut wb);

        // Surviving original cols: A(0)->0(10), C(2)->1(30), F(5)->2(60)
        assert_eq!(wb.sheets[0].value(0, 0), Value::Number(10.0));
        assert_eq!(wb.sheets[0].value(0, 1), Value::Number(30.0));
        assert_eq!(wb.sheets[0].value(0, 2), Value::Number(60.0));
        assert_eq!(wb.sheets[0].value(0, 3), Value::Empty);
        assert_eq!(wb.sheets[1].formula_of(0, 0), Some("=Data!B1+Data!C1"));
        assert_eq!(wb.sheets[1].value(0, 0), Value::Number(90.0));

        assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
        crate::formula::recalc_all_force(&mut wb);
        assert_eq!(wb.sheets[0].value(0, 5), Value::Number(60.0));
        assert_eq!(wb.sheets[1].formula_of(0, 0), Some("=Data!C1+Data!F1"));

        assert!(undo.redo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert_eq!(wb.sheets[0].value(0, 2), Value::Number(60.0));
        assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());

        // Guards: full-sheet delete, protected sheet, CSE array partial-slice
        assert!(WorkbookTx::preflight(
            &wb,
            &TxIntent::from_delete_col_intervals(0, vec![(0, crate::sync::MAX_COLS - 1)])
        )
        .is_err());

        wb.sheets[0].arrays.push((crate::model::CellRef::new(2, 1), (2, 1, 2, 3)));
        assert_eq!(
            WorkbookTx::preflight(&wb, &TxIntent::from_delete_col_intervals(0, vec![(2, 2)])),
            Err(TxError::Conflict(CellShiftConflict::ArrayOrSpill))
        );
        wb.sheets[0].arrays.clear();

        let mut prot = crate::protection::SheetProtection::default();
        prot.sheet = true;
        wb.sheets[0].protection = Some(prot);
        assert_eq!(
            WorkbookTx::preflight(&wb, &TxIntent::from_delete_col_intervals(0, vec![(1, 1)])),
            Err(TxError::WriteBlocked)
        );

        // 2) StructuralWithCells: protected sheet rejects with zero style/cell mutation
        let styles_before = wb.styles.len();
        let mut bold = crate::style::CellStyle::default();
        bold.bold = true;
        let swc = TxIntent::StructuralWithCells {
            sheet: 0,
            op: Structural::InsertRows { at: 1, n: 1 },
            writes: vec![StyledCellWrite {
                row: 1,
                col: 0,
                cell: Some(Cell {
                    value: Value::Empty,
                    formula: Some("=SUM(A1:F1)".into()),
                }),
                style: Some(bold.clone()),
            }],
        };
        assert_eq!(WorkbookTx::preflight(&wb, &swc), Err(TxError::WriteBlocked));
        assert_eq!(wb.styles.len(), styles_before);

        wb.sheets[0].protection = None;
        let commit = WorkbookTx::execute(&mut wb, swc, (0, 1, 0)).expect("structural with cells");
        undo.push_tx(commit);
        crate::formula::recalc_all_force(&mut wb);
        assert_eq!(wb.sheets[0].formula_of(1, 0), Some("=SUM(A1:F1)"));
        assert_eq!(wb.sheets[0].value(1, 0), Value::Number(210.0));
        assert!(wb.styles.get(wb.sheets[0].style_of(1, 0)).bold);
        assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert_eq!(wb.sheets[0].value(1, 0), Value::Empty);

        // 3) InsertCopiedAxis: cross-sheet cut + custom height + merge + 1-step undo restores both sheets
        wb.sheets[0].rows.set(0, 36.0);
        let copy_intent = TxIntent::InsertCopiedAxis(Box::new(InsertCopiedAxisIntent {
            sheet: 1,
            is_col: false,
            target: 0,
            count: 1,
            cells: vec![StyledCellWrite {
                row: 0,
                col: 0,
                cell: Some(Cell {
                    value: Value::Number(10.0),
                    formula: None,
                }),
                style: Some(bold),
            }],
            merges: vec![(0, 1, 0, 2)],
            axis_sizes: vec![(0, 36.0)],
            axis_styles: Vec::new(),
            inputs: Default::default(),
            source_styles: Default::default(),
            style_runs: Vec::new(),
            clear_source: Some((0, vec![0])),
        }));
        let commit = WorkbookTx::execute(&mut wb, copy_intent, (1, 0, 0)).expect("insert copied axis");
        undo.push_tx(commit);
        assert_eq!(wb.sheets[1].value(0, 0), Value::Number(10.0));
        assert!((wb.sheets[1].rows.size(0) - 36.0).abs() < 0.01);
        assert!(wb.sheets[1].merges.contains(&(0, 1, 0, 2)));
        assert_eq!(wb.sheets[0].value(0, 0), Value::Empty, "cross-sheet cut should clear source row");
        assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert_eq!(wb.sheets[0].value(0, 0), Value::Number(10.0), "1-step undo must restore source sheet");
        assert!(!wb.sheets[1].merges.contains(&(0, 1, 0, 2)));
    }

    #[test]
    fn sheet_paste_intent_commits_compound_payload_atomically_with_undo_redo_and_noop() {
        let mut wb = Workbook::new_blank();
        let mut undo = crate::undo::UndoStack::default();
        let bold = crate::style::CellStyle {
            bold: true,
            format: "#,##0.00".into(),
            ..Default::default()
        };
        let runs = vec![
            crate::richtext::RichRun {
                bold: true,
                ..crate::richtext::RichRun::plain("Hi")
            },
            crate::richtext::RichRun::plain(" there"),
        ];
        let mut intent = SheetPasteIntent::new(0);
        intent.writes.push(PasteCellWrite {
            row: 0,
            col: 1,
            cell: Some(Cell {
                value: Value::Text("Hi there".into()),
                formula: None,
            }),
            dynamic: None,
            style: Some(PasteStyleWrite::Style {
                style: bold.clone(),
                quote_prefix: false,
            }),
            rich: PasteRichWrite::Set(runs.clone()),
        });
        intent.writes.push(PasteCellWrite {
            row: 2,
            col: 3,
            cell: Some(Cell {
                value: Value::Number(42.0),
                formula: None,
            }),
            dynamic: None,
            style: Some(PasteStyleWrite::Style {
                style: bold,
                quote_prefix: false,
            }),
            rich: PasteRichWrite::Clear,
        });
        intent.merges = Some((Vec::new(), vec![(5, 0, 5, 1)]));
        intent.notes.push(((2, 3), Some(crate::notes::Note {
            r: 2,
            c: 3,
            author: "A".into(),
            text: "memo".into(),
        })));
        intent.col_widths.push((3, 140.0));

        let commit = WorkbookTx::execute_with_label(
            &mut wb,
            TxIntent::SheetPaste(Box::new(intent.clone())),
            Some("粘贴".into()),
            (0, 0, 1),
        )
        .expect("compound paste");
        assert!(!commit.is_noop());
        let id = undo.push_tx(commit);
        assert!(id > 0);
        assert_eq!(wb.sheets[0].value(0, 1), Value::Text("Hi there".into()));
        assert_eq!(wb.sheets[0].rich.get(&(0, 1)), Some(&runs));
        assert_eq!(wb.sheets[0].value(2, 3), Value::Number(42.0));
        assert!(wb.styles.get(wb.sheets[0].style_of(2, 3)).bold);
        assert!(wb.sheets[0].merges.contains(&(5, 0, 5, 1)));
        assert_eq!(wb.sheets[0].notes.get(&CellRef::new(2, 3)).unwrap().text, "memo");
        assert!((wb.sheets[0].cols.size(3) - 140.0).abs() < 0.01);

        // Re-running identical cell/style/rich/note/width payload (with merges already matching) is a strict NoOp.
        intent.merges = None;
        let noop = WorkbookTx::execute_with_label(
            &mut wb,
            TxIntent::SheetPaste(Box::new(intent)),
            Some("粘贴".into()),
            (0, 0, 1),
        )
        .expect("noop paste");
        assert!(noop.is_noop());
        assert_eq!(undo.depth(), (1, 0));

        // 1-step Undo restores every field including rich runs, merges, notes, and column widths.
        assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert_eq!(wb.sheets[0].value(0, 1), Value::Empty);
        assert!(wb.sheets[0].rich.is_empty());
        assert_eq!(wb.sheets[0].value(2, 3), Value::Empty);
        assert!(!wb.styles.get(wb.sheets[0].style_of(2, 3)).bold);
        assert!(wb.sheets[0].merges.is_empty());
        assert!(wb.sheets[0].notes.is_empty());
        assert!((wb.sheets[0].cols.size(3) - wb.sheets[0].cols.default_size()).abs() < 0.01);

        // 1-step Redo replays every field.
        assert!(undo.redo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert_eq!(wb.sheets[0].value(0, 1), Value::Text("Hi there".into()));
        assert_eq!(wb.sheets[0].rich.get(&(0, 1)), Some(&runs));
        assert_eq!(wb.sheets[0].value(2, 3), Value::Number(42.0));
        assert!(wb.sheets[0].merges.contains(&(5, 0, 5, 1)));
        assert_eq!(wb.sheets[0].notes.get(&CellRef::new(2, 3)).unwrap().text, "memo");
        assert!((wb.sheets[0].cols.size(3) - 140.0).abs() < 0.01);
    }

    #[test]
    fn sheet_paste_noop_restores_edited_flag_and_cells_version() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(10.0), formula: None });
        wb.sheets[0].edited = false;
        let ver_before = wb.sheets[0].cells().version.clone();

        // Compound paste (with unchanged col width so it takes the CoW path, not simple CellBatch).
        let mut intent = SheetPasteIntent::new(0);
        intent.writes.push(PasteCellWrite {
            row: 0,
            col: 0,
            cell: Some(Cell { value: Value::Number(10.0), formula: None }),
            dynamic: None,
            style: None,
            rich: PasteRichWrite::Preserve,
        });
        let default_w = wb.sheets[0].cols.default_size();
        intent.col_widths.push((0, default_w));

        let commit = WorkbookTx::execute_with_label(
            &mut wb,
            TxIntent::SheetPaste(Box::new(intent)),
            Some("粘贴".into()),
            (0, 0, 0),
        )
        .expect("noop paste");
        assert!(commit.is_noop());
        assert!(!wb.sheets[0].edited, "NoOp SheetPaste must not set sh.edited");
        assert_eq!(
            wb.sheets[0].cells().version,
            ver_before,
            "NoOp SheetPaste must preserve cells().version"
        );
    }

    #[test]
    fn data_table_preflight_noop_and_rich_undo_redo() {
        let mut wb = Workbook::new_blank();
        let runs = vec![crate::richtext::RichRun {
            bold: true,
            ..crate::richtext::RichRun::plain("old")
        }];
        wb.sheets[0].set(1, 1, Cell { value: Value::Text("old".into()), formula: None });
        wb.sheets[0].rich.insert((1, 1), runs.clone());
        wb.sheets[0].edited = false;

        // 1) Merge overlap -> rejected cleanly.
        wb.sheets[0].merges.push((1, 1, 1, 2));
        let dt = TxIntent::DataTable {
            sheet: 0,
            out_rect: (1, 1, 2, 2),
            cells: vec![((1, 1), Cell { value: Value::Number(1.0), formula: Some("=TABLE(,A1)".into()) })],
        };
        assert_eq!(
            WorkbookTx::execute(&mut wb, dt.clone(), (0, 1, 1)).unwrap_err(),
            TxError::Conflict(CellShiftConflict::PartialMerge)
        );
        wb.sheets[0].merges.clear();

        // 2) Filter-hidden row overlap -> rejected cleanly.
        wb.sheets[0].hidden_rows.insert(2);
        assert_eq!(
            WorkbookTx::execute(&mut wb, dt.clone(), (0, 1, 1)).unwrap_err(),
            TxError::WriteBlocked
        );
        wb.sheets[0].hidden_rows.clear();

        // 3) Commit captures rich text and clears it; Undo restores rich text; Redo clears it again.
        let dt_cells = vec![
            ((1, 1), Cell { value: Value::Number(10.0), formula: Some("=TABLE(,A1)".into()) }),
            ((2, 1), Cell { value: Value::Number(20.0), formula: Some("=TABLE(,A1)".into()) }),
        ];
        let commit = WorkbookTx::execute(
            &mut wb,
            TxIntent::DataTable {
                sheet: 0,
                out_rect: (1, 1, 2, 1),
                cells: dt_cells.clone(),
            },
            (0, 1, 1),
        )
        .expect("data table commit");
        let mut undo = UndoStack::new();
        undo.push_tx(commit);
        assert!(wb.sheets[0].rich.is_empty());
        assert_eq!(wb.sheets[0].arrays.len(), 1);

        // 4) Re-executing identical DataTable is Err(NoOp) and keeps sh.edited == false!
        wb.sheets[0].edited = false;
        let noop_err = WorkbookTx::execute(
            &mut wb,
            TxIntent::DataTable {
                sheet: 0,
                out_rect: (1, 1, 2, 1),
                cells: dt_cells,
            },
            (0, 1, 1),
        )
        .unwrap_err();
        assert_eq!(noop_err, TxError::NoOp);
        assert!(!wb.sheets[0].edited, "NoOp DataTable must leave sh.edited == false");

        // 5) Undo restores rich text + removes arrays; Redo reapplies.
        assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert_eq!(wb.sheets[0].rich.get(&(1, 1)), Some(&runs));
        assert!(wb.sheets[0].arrays.is_empty());
        assert!(undo.redo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert!(wb.sheets[0].rich.is_empty());
        assert_eq!(wb.sheets[0].arrays.len(), 1);
    }

    #[test]
    fn diagonal_header_preserves_dynamic_formula_and_requires_exact_sheet_id() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set_with_dynamic_declaration(
            0,
            0,
            Cell {
                value: Value::Number(1.0),
                formula: Some("=SEQUENCE(2)".into()),
            },
            true,
        );
        assert!(wb.sheets[0].is_declared_dynamic_formula(0, 0));

        let plan = crate::diagonal_header::DiagonalHeaderPlan {
            rect: (0, 0, 0, 0),
            anchor: (0, 0),
            is_clear: false,
            cell_text: Some("项目 / 金额".into()),
            anchor_style: crate::style::CellStyle::default(),
            col_width: None,
            row_height: None,
            next_textboxes: None,
            effective_size_px: (120.0, 44.0),
        };
        let commit = WorkbookTx::execute(
            &mut wb,
            TxIntent::DiagonalHeader {
                sheet: 0,
                plan: Box::new(plan),
                anchor_granted: false,
            },
            (0, 0, 0),
        )
        .expect("diagonal header commit");
        assert!(!wb.sheets[0].is_declared_dynamic_formula(0, 0));
        let TxDelta::DiagonalHeader(delta) = commit.delta else {
            panic!("expected DiagonalHeader delta");
        };

        // Undo must restore declared_dynamic_formulas.
        delta.replay(&mut wb, false).expect("undo diagonal header");
        assert!(wb.sheets[0].is_declared_dynamic_formula(0, 0));
        assert_eq!(wb.sheets[0].formula_of(0, 0), Some("=SEQUENCE(2)"));

        // Redo clears it again.
        delta.replay(&mut wb, true).expect("redo diagonal header");
        assert!(!wb.sheets[0].is_declared_dynamic_formula(0, 0));

        // Replacing sheet 0 with a different identity must fail with InvalidSheet (no index fallback!).
        wb.sheets[0] = Sheet::new("Replaced");
        assert_eq!(delta.replay(&mut wb, false), Err(TxError::InvalidSheet));
    }

    #[test]
    fn structural_with_cells_and_insert_copied_axis_reject_split_merge_array_and_bad_clear_source() {
        let mut wb = Workbook::new_blank();
        wb.sheets.push(Sheet::new("Dst"));

        // 1) StructuralWithCells inserting row inside vertical merge (0..=2) must fail.
        wb.sheets[0].merges.push((0, 0, 2, 0));
        let swc = TxIntent::StructuralWithCells {
            sheet: 0,
            op: Structural::InsertRows { at: 1, n: 1 },
            writes: Vec::new(),
        };
        assert_eq!(
            WorkbookTx::preflight(&wb, &swc),
            Err(TxError::Conflict(CellShiftConflict::PartialMerge))
        );
        wb.sheets[0].merges.clear();

        // 2) InsertCopiedAxis inserting col inside horizontal CSE array (0..=2) must fail.
        wb.sheets[1]
            .arrays
            .push((CellRef::new(0, 0), (0, 0, 0, 2)));
        let ica_split_arr = TxIntent::InsertCopiedAxis(Box::new(InsertCopiedAxisIntent {
            sheet: 1,
            is_col: true,
            target: 2,
            count: 1,
            cells: Vec::new(),
            style_runs: Vec::new(),
            merges: Vec::new(),
            axis_sizes: Vec::new(),
            axis_styles: Vec::new(),
            inputs: Default::default(),
            source_styles: Default::default(),
            clear_source: None,
        }));
        assert_eq!(
            WorkbookTx::preflight(&wb, &ica_split_arr),
            Err(TxError::Conflict(CellShiftConflict::ArrayOrSpill))
        );
        wb.sheets[1].arrays.clear();

        // 3) InsertCopiedAxis clear_source hitting pivot, CSE array, or partial merge must fail.
        let src_id = wb.sheets[0].identity;
        let base_ica = || InsertCopiedAxisIntent {
            sheet: 1,
            is_col: false,
            target: 0,
            count: 1,
            cells: Vec::new(),
            style_runs: Vec::new(),
            merges: Vec::new(),
            axis_sizes: Vec::new(),
            axis_styles: Vec::new(),
            inputs: Default::default(),
            source_styles: Default::default(),
            clear_source: Some((0, vec![1])),
        };
        wb.external_pivots.push(
            crate::pivot_parse::external::ExternalPivot::stub_for_test(
                src_id,
                "SrcPivot".into(),
                "xl/pivotTables/p1.xml".into(),
                (0, 0, 2, 2),
            ),
        );
        assert_eq!(
            WorkbookTx::preflight(&wb, &TxIntent::InsertCopiedAxis(Box::new(base_ica()))),
            Err(TxError::Conflict(CellShiftConflict::Pivot))
        );
        wb.external_pivots.clear();

        wb.sheets[0]
            .arrays
            .push((CellRef::new(1, 0), (1, 0, 1, 2)));
        assert_eq!(
            WorkbookTx::preflight(&wb, &TxIntent::InsertCopiedAxis(Box::new(base_ica()))),
            Err(TxError::Conflict(CellShiftConflict::ArrayOrSpill))
        );
        wb.sheets[0].arrays.clear();

        wb.sheets[0].merges.push((0, 0, 2, 0));
        assert_eq!(
            WorkbookTx::preflight(&wb, &TxIntent::InsertCopiedAxis(Box::new(base_ica()))),
            Err(TxError::Conflict(CellShiftConflict::PartialMerge))
        );
    }

    #[test]
    fn cell_batch_and_sheet_paste_clear_fully_covered_cse_array_with_undo_redo() {
        let mut wb = Workbook::new_blank();
        let mut undo = UndoStack::new();
        // Setup 2x1 CSE array at A1:A2.
        for r in 0..=1 {
            wb.sheets[0].set(
                r,
                0,
                Cell {
                    value: Value::Number((r + 1) as f64),
                    formula: Some("=B1:B2".into()),
                },
            );
        }
        wb.sheets[0]
            .arrays
            .push((CellRef::new(0, 0), (0, 0, 1, 0)));

        // Partial CellBatch overwrite rejected cleanly.
        assert_eq!(
            WorkbookTx::execute(
                &mut wb,
                TxIntent::from_cell_batch(
                    0,
                    vec![CellWrite::cell(
                        0,
                        0,
                        Cell {
                            value: Value::Number(99.0),
                            formula: None,
                        },
                    )],
                ),
                (0, 0, 0),
            )
            .unwrap_err(),
            TxError::Conflict(CellShiftConflict::ArrayOrSpill)
        );
        assert_eq!(wb.sheets[0].arrays.len(), 1);

        // Full-coverage CellBatch removes sh.arrays entry, Undo restores it, Redo clears it again.
        let commit = WorkbookTx::execute(
            &mut wb,
            TxIntent::from_cell_batch(
                0,
                vec![
                    CellWrite::cell(0, 0, Cell { value: Value::Number(10.0), formula: None }),
                    CellWrite::cell(1, 0, Cell { value: Value::Number(20.0), formula: None }),
                ],
            ),
            (0, 0, 0),
        )
        .expect("full-coverage CSE cell batch");
        assert!(wb.sheets[0].arrays.is_empty(), "covered CSE array must be cleared");
        assert!(commit.collab_sync.meta.iter().any(|(si, k)| {
            *si == 0 && matches!(k, crate::sync::SheetMetaKind::LegacyArrays { .. })
        }));
        undo.push_tx(commit);

        assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert_eq!(wb.sheets[0].arrays, vec![(CellRef::new(0, 0), (0, 0, 1, 0))]);
        assert!(undo.redo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert!(wb.sheets[0].arrays.is_empty());

        // Also test compound SheetPaste full coverage on a fresh CSE array at C1:C2.
        for r in 0..=1 {
            wb.sheets[0].set(
                r,
                2,
                Cell {
                    value: Value::Number(1.0),
                    formula: Some("=D1:D2".into()),
                },
            );
        }
        wb.sheets[0]
            .arrays
            .push((CellRef::new(0, 2), (0, 2, 1, 2)));
        let mut paste = SheetPasteIntent::new(0);
        paste.writes.push(PasteCellWrite {
            row: 0,
            col: 2,
            cell: Some(Cell { value: Value::Text("x".into()), formula: None }),
            dynamic: None,
            style: None,
            rich: PasteRichWrite::Clear,
        });
        paste.writes.push(PasteCellWrite {
            row: 1,
            col: 2,
            cell: Some(Cell { value: Value::Text("y".into()), formula: None }),
            dynamic: None,
            style: None,
            rich: PasteRichWrite::Clear,
        });
        paste.col_widths.push((2, 120.0)); // force compound CowBatch path
        let commit2 = WorkbookTx::execute(&mut wb, TxIntent::SheetPaste(Box::new(paste)), (0, 0, 2))
            .expect("full-coverage compound SheetPaste");
        assert!(wb.sheets[0].arrays.is_empty());
        undo.push_tx(commit2);
        assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert_eq!(wb.sheets[0].arrays, vec![(CellRef::new(0, 2), (0, 2, 1, 2))]);
        assert!(undo.redo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert!(wb.sheets[0].arrays.is_empty());
    }

    #[test]
    fn remote_sync_hidden_rows_mutates_only_hidden_rows_user() {
        let mut wb = Workbook::new_blank();
        // Row 2 is hidden by active AutoFilter (`hidden_rows`); row 3 is visible.
        wb.sheets[0].hidden_rows.insert(2);
        let payload = TxCollabPayload {
            meta: vec![(
                0,
                crate::sync::SheetMetaKind::HiddenRows(vec![(3, true), (2, false)]),
            )],
            ..TxCollabPayload::default()
        };
        let commit = WorkbookTx::apply_remote_sync(&mut wb, &payload).expect("remote sync");
        assert!(!commit.is_noop());
        assert!(wb.sheets[0].hidden_rows_user.contains(&3));
        assert!(!wb.sheets[0].hidden_rows_user.contains(&2));
        // Filter bitmap `hidden_rows` must be completely untouched!
        assert!(
            wb.sheets[0].hidden_rows.contains(&2),
            "unhiding manual row must not clear filter-hidden bitmap"
        );
        assert!(
            !wb.sheets[0].hidden_rows.contains(&3),
            "manual hide must not pollute filter-hidden bitmap"
        );
    }

    #[test]
    fn offline_cell_shift_preserves_declared_dynamic_formulas_on_undo_redo() {
        let mut wb = Workbook::new_blank();
        let mut undo = UndoStack::new();
        wb.sheets[0].set_with_dynamic_declaration(
            1,
            0,
            Cell {
                value: Value::Number(1.0),
                formula: Some("=SEQUENCE(2)".into()),
            },
            true,
        );
        let op = CellShift::new((0, 0, 0, 0), crate::cells::Shift::Vertical, true);
        let commit =
            WorkbookTx::execute(&mut wb, TxIntent::from_cell_shift(0, &op), (0, 0, 0))
                .expect("offline cell shift");
        assert!(!wb.sheets[0].is_declared_dynamic_formula(1, 0));
        assert!(wb.sheets[0].is_declared_dynamic_formula(2, 0));
        undo.push_tx(commit);

        assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert!(wb.sheets[0].is_declared_dynamic_formula(1, 0));
        assert!(!wb.sheets[0].is_declared_dynamic_formula(2, 0));

        assert!(undo.redo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert!(!wb.sheets[0].is_declared_dynamic_formula(1, 0));
        assert!(wb.sheets[0].is_declared_dynamic_formula(2, 0));
    }

    #[test]
    fn h8_offline_sheet_tab_replace_preserves_identity_and_biff8_origin_and_guards_protection() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "工作表目录".into();
        wb.sheets[0].set(0, 0, Cell { value: Value::text("旧"), formula: None });
        wb.sheets[0].biff8_origin = Some(([9u8; 32], 0));
        // .xls sheets have their own default row height, which an in-place save cannot change.
        wb.sheets[0].rows.set_default(19.0);
        let orig_id = wb.sheets[0].identity;
        wb.sheets.push(Sheet::new("明细"));

        // Protected sheet cannot be replaced.
        wb.sheets[0].protection = Some(crate::protection::SheetProtection::default());
        assert_eq!(
            WorkbookTx::preflight(
                &wb,
                &TxIntent::from_sheet_tab(SheetTabIntent::Replace {
                    index: 0,
                    sheet: Box::new(Sheet::new("工作表目录")),
                }),
            ),
            Err(TxError::WriteBlocked)
        );
        wb.sheets[0].protection = None;

        // Different sheet name is rejected so cross-sheet formulas are never orphaned.
        assert_eq!(
            WorkbookTx::preflight(
                &wb,
                &TxIntent::from_sheet_tab(SheetTabIntent::Replace {
                    index: 0,
                    sheet: Box::new(Sheet::new("改名目录")),
                }),
            ),
            Err(TxError::InvalidSheetName)
        );

        // Replacing preserves identity and biff8_origin across execute, undo, and redo!
        let mut repl = Sheet::new("工作表目录");
        repl.set(0, 0, Cell { value: Value::text("新"), formula: None });
        let mut undo = crate::undo::UndoStack::new();
        let commit = WorkbookTx::execute(
            &mut wb,
            TxIntent::from_sheet_tab(SheetTabIntent::Replace {
                index: 0,
                sheet: Box::new(repl),
            }),
            (0, 0, 0),
        )
        .expect("replace succeeds");
        undo.push_tx(commit);

        assert_eq!(wb.sheets[0].identity, orig_id);
        assert_eq!(wb.sheets[0].biff8_origin, Some(([9u8; 32], 0)));
        assert_eq!(wb.sheets[0].rows.default_size(), 19.0);
        assert_eq!(wb.sheets[0].value(0, 0), Value::text("新"));

        // Protecting the replaced sheet afterwards MUST block Undo so Ctrl+Z cannot unprotect/overwrite it!
        wb.sheets[0].protection = Some(crate::protection::SheetProtection::default());
        assert!(
            undo.undo_workbook(&mut wb, |_, _, _, _| true).is_none(),
            "undo of SheetTabChange::Replace must reject worksheet-protected target sheet"
        );
        assert_eq!(wb.sheets[0].value(0, 0), Value::text("新"));
        wb.sheets[0].protection = None;

        assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert_eq!(wb.sheets[0].identity, orig_id);
        assert_eq!(wb.sheets[0].biff8_origin, Some(([9u8; 32], 0)));
        assert_eq!(wb.sheets[0].value(0, 0), Value::text("旧"));

        // Protecting the restored sheet afterwards MUST likewise block Redo!
        wb.sheets[0].protection = Some(crate::protection::SheetProtection::default());
        assert!(
            undo.redo_workbook(&mut wb, |_, _, _, _| true).is_none(),
            "redo of SheetTabChange::Replace must reject worksheet-protected target sheet"
        );
        assert_eq!(wb.sheets[0].value(0, 0), Value::text("旧"));
        wb.sheets[0].protection = None;

        assert!(undo.redo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert_eq!(wb.sheets[0].identity, orig_id);
        assert_eq!(wb.sheets[0].biff8_origin, Some(([9u8; 32], 0)));
        assert_eq!(wb.sheets[0].value(0, 0), Value::text("新"));
    }

    /// The replacement is a new sheet: neither format may write it as if it still matched the
    /// original part. Covers replace, save, undo and saving again.
    #[test]
    fn h8_replaced_sheet_survives_native_xls_and_xlsx_saves() {
        let dir = tempfile::tempdir().unwrap();
        let fixtures = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let xls = dir.path().join("book.xls");
        std::fs::copy(fixtures.join("xls-m0/wps_invoice_ledger.xls"), &xls).unwrap();
        let xlsx = dir.path().join("book.xlsx");
        let mut seed = Workbook::new_blank();
        seed.sheets[0].set(0, 0, Cell { value: Value::text("旧"), formula: None });
        seed.sheets[0].rows.set(3, 55.0);
        seed.sheets[0].merges.merge_range(4, 0, 5, 1);
        seed.sheets[0].merges_dirty = true;
        crate::xlsx::save_atomic(&xlsx, &seed).unwrap();

        // The real case: a sheet directory that was added earlier and is now rebuilt.
        let mut ledger = crate::xlsx::load(&xls).unwrap();
        let mut directory = Sheet::new("目录");
        directory.set(0, 0, Cell { value: Value::text("旧"), formula: None });
        directory.set(1, 0, Cell { value: Value::Number(2.0), formula: None });
        ledger.sheets.push(directory);
        crate::xlsx::save_atomic(&xls, &ledger).unwrap();

        for path in [xls, xlsx] {
            let mut wb = crate::xlsx::load(&path).unwrap();
            let native = wb.biff8_source.is_some();
            let at = wb.sheets.len() - 1;
            assert_eq!(wb.sheets[at].biff8_origin.is_some(), native);
            let original = wb.sheets[at].value(0, 0);
            let mut repl = Sheet::new(&wb.sheets[at].name);
            repl.set(0, 0, Cell { value: Value::text("新"), formula: None });
            repl.rows.set(2, 40.0);
            let mut undo = crate::undo::UndoStack::new();
            undo.push_tx(
                WorkbookTx::execute(
                    &mut wb,
                    TxIntent::from_sheet_tab(SheetTabIntent::Replace {
                        index: at,
                        sheet: Box::new(repl),
                    }),
                    (0, 0, 0),
                )
                .unwrap(),
            );
            let receipt = crate::xlsx::save_atomic_with_receipt(&path, &wb)
                .unwrap_or_else(|e| panic!("{}: {e:#}", path.display()));
            receipt.adopt_document(&mut wb, &path, true);
            let saved = crate::xlsx::load(&path).unwrap();
            assert_eq!(saved.biff8_source.is_some(), native, "{}", path.display());
            assert_eq!(saved.sheets[at].value(0, 0), Value::text("新"));
            assert_eq!(saved.sheets[at].iter().count(), 1, "old cells must be gone");
            assert!(saved.sheets[at].merges.is_empty());
            assert_eq!(saved.sheets[at].rows.custom_size_at(3), None);

            assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
            let receipt = crate::xlsx::save_atomic_with_receipt(&path, &wb)
                .unwrap_or_else(|e| panic!("undo {}: {e:#}", path.display()));
            receipt.adopt_document(&mut wb, &path, true);
            let restored = crate::xlsx::load(&path).unwrap();
            assert_eq!(restored.sheets[at].value(0, 0), original, "{}", path.display());
            if !native {
                assert_eq!(restored.sheets[at].merges.iter().count(), 1);
                assert_eq!(restored.sheets[at].rows.custom_size_at(3), Some(55.0));
            }

            // The other direction: undo was saved, now redo.
            assert!(undo.redo_workbook(&mut wb, |_, _, _, _| true).is_some());
            crate::xlsx::save_atomic(&path, &wb)
                .unwrap_or_else(|e| panic!("redo {}: {e:#}", path.display()));
            let redone = crate::xlsx::load(&path).unwrap();
            assert_eq!(redone.sheets[at].value(0, 0), Value::text("新"));
            assert_eq!(redone.sheets[at].iter().count(), 1);
        }
    }

    #[test]
    fn m9_diagonal_header_preflight_honors_protected_ranges() {
        let mut wb = Workbook::new_blank();
        let mut prot = crate::protection::SheetProtection::default();
        prot.perms.format_cells = true;
        wb.sheets[0].protection = Some(prot);
        let plan = crate::diagonal_header::DiagonalHeaderPlan {
            anchor: (0, 0),
            rect: (0, 0, 0, 0),
            anchor_style: crate::style::CellStyle::default(),
            cell_text: Some("A\nB".into()),
            col_width: None,
            row_height: None,
            next_textboxes: None,
            effective_size_px: (80.0, 40.0),
            is_clear: false,
        };
        let intent = TxIntent::DiagonalHeader {
            sheet: 0,
            plan: Box::new(plan.clone()),
            anchor_granted: false,
        };

        // Without protected_ranges, locked cell (0,0) is rejected.
        assert_eq!(WorkbookTx::preflight(&wb, &intent), Err(TxError::WriteBlocked));

        // Passwordless ProtectedRange covering (0,0) allows DiagonalHeader commit.
        wb.sheets[0]
            .protected_ranges
            .push(crate::protection::ProtectedRange::new(
                "AllowA1",
                vec![(0, 0, 0, 0)],
                "",
            ));
        assert!(WorkbookTx::preflight(&wb, &intent).is_ok());
        let commit = WorkbookTx::execute(&mut wb, intent, (0, 0, 0)).expect("allow-edit succeeds");
        assert_eq!(wb.sheets[0].value(0, 0), Value::text("A\nB"));
        let TxDelta::DiagonalHeader(delta) = commit.delta else {
            panic!("expected DiagonalHeader delta");
        };
        assert_eq!(delta.replay(&mut wb, false).unwrap(), (0, true));
    }
}
