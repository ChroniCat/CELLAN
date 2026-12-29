//! Declarative spreadsheet patch model (`WorkbookPatch`), unified diff previews
//! (`PatchPreview`), and transactional/collaboration commit receipts
//! (`PatchCommitReceipt`).
//!
//! All workbook mutations—whether issued by the unified `apply_workbook_patch`
//! tool or by legacy compatibility aliases—lower into [`WorkbookPatch`] and pass
//! through [`super::traits::WorkbookHostPort`] so every edit shares a single
//! preflight, preview, undo-checkpoint, and collaboration-receipt boundary.

use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;

use super::protocol::{RiskLevel, WorkbookRevision};

/// Zero-based `(row, col)` cell coordinate.
pub type CellCoord = (u32, u32);

/// Zero-based inclusive `(r1, c1, r2, c2)` cell rectangle.
pub type CellRect = (u32, u32, u32, u32);

/// Typed literal cell value in a declarative patch.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum CellInputValue {
    Empty,
    Bool(bool),
    Number(f64),
    Text(String),
}

/// Horizontal text alignment setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HorizontalAlign {
    General,
    Left,
    Center,
    Right,
    Justify,
}

/// High-level border preset supported by workbook style patches.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BorderPreset {
    All,
    Outer,
    None,
}

/// Partial cell style delta (`None` fields remain unchanged).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StylePatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bold: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub italic: Option<bool>,
    /// `None` = unchanged, `Some(None)` = clear fill, `Some(Some(rgb))` = set RGB fill.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fill_rgb: Option<Option<[u8; 3]>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub font_rgb: Option<[u8; 3]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub halign: Option<HorizontalAlign>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub borders: Option<BorderPreset>,
}

impl StylePatch {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.bold.is_none()
            && self.italic.is_none()
            && self.fill_rgb.is_none()
            && self.font_rgb.is_none()
            && self.format.is_none()
            && self.halign.is_none()
            && self.borders.is_none()
    }
}

/// Single cell value/formula/style mutation within [`PatchOp::SetCells`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CellPatch {
    /// A1 address (e.g. `"B2"`).
    pub cell: String,
    /// Optional pre-resolved 0-based coordinate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coord: Option<CellCoord>,
    /// Literal value write (mutually exclusive with `formula`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<CellInputValue>,
    /// Formula write (leading `=` optional).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub formula: Option<String>,
    /// Optional style delta applied to this cell.
    #[serde(default)]
    pub style: StylePatch,
    /// Optional `DISPIMG` embedded image asset identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embed_image_id: Option<String>,
}

/// Sheet tab management operation kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SheetOpKind {
    Create,
    Switch,
    Rename,
}

/// Range-scoped data transformation operation kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataOpKind {
    SortAsc,
    SortDesc,
    HighlightDuplicates,
    Deduplicate,
    MergeSame,
    ClearContents,
}

/// Comment/thread mutation kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommentActionKind {
    Set,
    Reply,
    Resolve,
    Reopen,
    Delete,
}

/// Single comment or threaded comment operation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommentPatchOp {
    pub action: CommentActionKind,
    pub cell: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(default)]
    pub threaded: bool,
}

/// Row/column structural shift operation kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StructureOpKind {
    InsertRows,
    DeleteRows,
    InsertColumns,
    DeleteColumns,
}

/// Comparison operator for [`FilterOpSpec::Compare`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilterCompareOp {
    Equal,
    NotEqual,
    Greater,
    GreaterEqual,
    Less,
    LessEqual,
    Contains,
    Begins,
    Ends,
    Between,
}

/// Declarative AutoFilter operation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub enum FilterOpSpec {
    Values {
        column: String,
        values: Vec<String>,
    },
    Compare {
        column: String,
        operator: FilterCompareOp,
        value: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        second: Option<String>,
    },
    ClearColumn {
        column: String,
    },
    Remove,
}

/// Declarative conditional formatting operation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub enum ConditionalFormatSpec {
    ColorScale {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        low_color: Option<[u8; 3]>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mid_color: Option<[u8; 3]>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        high_color: Option<[u8; 3]>,
    },
    DataBar {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        high_color: Option<[u8; 3]>,
    },
    Clear,
}

/// Declarative data validation specification.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidationSpec {
    /// `"list" | "whole" | "decimal" | "date" | "time" | "textLength" | "custom" | "clear"`.
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operator: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub formula1: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub formula2: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub items: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_blank: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub multi_select: Option<bool>,
}

/// Declarative chart operation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub enum ChartOpSpec {
    Create {
        kind: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
    },
    Update {
        target: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
    },
    Delete {
        target: String,
    },
}

/// Declarative pivot table operation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub enum PivotOpSpec {
    Create {
        group_column: usize,
        value_column: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        aggregation: Option<String>,
        destination: String,
    },
    Refresh,
    Delete,
}

/// Image placement mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageFitMode {
    #[default]
    Contain,
    Embed,
    Stretch,
}

/// Declarative image insertion request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageInsertSpec {
    pub cell: String,
    pub virtual_path: String,
    #[serde(default)]
    pub fit: ImageFitMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_dim_px: Option<u32>,
}

/// Single atomic operation inside a [`WorkbookPatch`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum PatchOp {
    SetCells {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sheet: Option<String>,
        edits: Vec<CellPatch>,
    },
    FillFormulaRange {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sheet: Option<String>,
        range: String,
        top_left_formula: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        format: Option<String>,
    },
    StyleRange {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sheet: Option<String>,
        range: String,
        style: StylePatch,
    },
    ManageSheet {
        action: SheetOpKind,
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        new_name: Option<String>,
    },
    DataOperation {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sheet: Option<String>,
        range: String,
        action: DataOpKind,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key_column: Option<String>,
    },
    Comments {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sheet: Option<String>,
        ops: Vec<CommentPatchOp>,
    },
    Structure {
        sheet: String,
        range: String,
        action: StructureOpKind,
    },
    Filter {
        sheet: String,
        range: String,
        spec: FilterOpSpec,
    },
    ConditionalFormat {
        sheet: String,
        range: String,
        spec: ConditionalFormatSpec,
    },
    Validation {
        sheet: String,
        range: String,
        spec: ValidationSpec,
    },
    Chart {
        sheet: String,
        range: String,
        spec: ChartOpSpec,
    },
    Pivot {
        sheet: String,
        range: String,
        spec: PivotOpSpec,
    },
    Layout {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sheet: Option<String>,
        #[serde(default)]
        row_heights: Vec<(u32, f32)>,
        #[serde(default)]
        col_widths: Vec<(u32, f32)>,
    },
    InsertImages {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sheet: Option<String>,
        items: Vec<ImageInsertSpec>,
    },
}

impl PatchOp {
    /// Returns a stable category label used for session approval rules and telemetry.
    #[must_use]
    pub const fn category_name(&self) -> &'static str {
        match self {
            Self::SetCells { .. } => "set_cells",
            Self::FillFormulaRange { .. } => "fill_formula_range",
            Self::StyleRange { .. } => "style_range",
            Self::ManageSheet { .. } => "manage_sheet",
            Self::DataOperation { .. } => "data_operation",
            Self::Comments { .. } => "manage_comments",
            Self::Structure { .. } => "edit_structure",
            Self::Filter { .. } => "set_filter",
            Self::ConditionalFormat { .. } => "set_conditional_format",
            Self::Validation { .. } => "set_validation",
            Self::Chart { .. } => "manage_chart",
            Self::Pivot { .. } => "manage_pivot",
            Self::Layout { .. } => "layout",
            Self::InsertImages { .. } => "insert_images",
        }
    }

    /// Static minimum risk classification before inspecting live cell overwrite counts.
    #[must_use]
    pub fn static_risk_hint(&self) -> RiskLevel {
        match self {
            Self::ManageSheet {
                action: SheetOpKind::Switch,
                ..
            } => RiskLevel::ReversibleWrite,
            Self::DataOperation {
                action: DataOpKind::ClearContents | DataOpKind::Deduplicate,
                ..
            } => RiskLevel::DestructiveOrExternal,
            Self::Comments { ops, .. }
                if ops
                    .iter()
                    .any(|o| o.action == CommentActionKind::Delete) =>
            {
                RiskLevel::DestructiveOrExternal
            }
            Self::Chart {
                spec: ChartOpSpec::Delete { .. },
                ..
            }
            | Self::Pivot {
                spec: PivotOpSpec::Delete,
                ..
            } => RiskLevel::DestructiveOrExternal,
            Self::Structure {
                action: StructureOpKind::DeleteRows | StructureOpKind::DeleteColumns,
                ..
            } => RiskLevel::DestructiveOrExternal,
            Self::Structure {
                action: StructureOpKind::InsertRows | StructureOpKind::InsertColumns,
                ..
            } => RiskLevel::BulkOrStructural,
            _ => RiskLevel::ReversibleWrite,
        }
    }
}

/// Atomic, declarative batch of workbook mutations.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct WorkbookPatch {
    pub summary: String,
    pub ops: Vec<PatchOp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<WorkbookRevision>,
    /// Canonical names and stable identities from the same snapshot as the preview.
    /// This binding is runtime authority and must never be supplied by the model.
    #[serde(skip)]
    pub bound_sheets: Vec<(String, u64)>,
    #[serde(default)]
    pub allow_private_parts_consent: bool,
}

impl WorkbookPatch {
    #[must_use]
    pub fn new(summary: impl Into<String>, ops: Vec<PatchOp>) -> Self {
        Self {
            summary: summary.into(),
            ops,
            expected_revision: None,
            bound_sheets: Vec::new(),
            allow_private_parts_consent: false,
        }
    }

    #[must_use]
    pub fn single(summary: impl Into<String>, op: PatchOp) -> Self {
        Self::new(summary, vec![op])
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    #[must_use]
    pub fn max_risk_hint(&self) -> RiskLevel {
        self.ops
            .iter()
            .map(PatchOp::static_risk_hint)
            .max()
            .unwrap_or(RiskLevel::ReadOnly)
    }

    #[must_use]
    pub fn touches_structure(&self) -> bool {
        self.ops
            .iter()
            .any(|op| matches!(op, PatchOp::Structure { .. }))
    }

    #[must_use]
    pub fn touches_destructive_data(&self) -> bool {
        self.max_risk_hint() >= RiskLevel::DestructiveOrExternal
    }

    /// Total `SetCells` edits across all ops.
    #[must_use]
    pub fn set_cells_edit_count(&self) -> usize {
        self.ops
            .iter()
            .map(|op| match op {
                PatchOp::SetCells { edits, .. } => edits.len(),
                _ => 0,
            })
            .fold(0usize, usize::saturating_add)
    }

    /// Hard size limits checked at parse, preview and commit. Preview and the
    /// atomic commit both run in one UI frame, so an oversized patch is
    /// rejected up front instead of being split across frames (which would
    /// break atomic rollback and let user edits interleave).
    pub fn check_size_limits(&self) -> Result<(), String> {
        if self.ops.len() > MAX_PATCH_OPS {
            return Err(format!(
                "单个补丁最多包含 {MAX_PATCH_OPS} 项操作（当前 {} 项），请拆分为多次提交",
                self.ops.len()
            ));
        }
        let cells = self.set_cells_edit_count();
        if cells > MAX_PATCH_SET_CELLS {
            return Err(format!(
                "单个补丁最多写入 {MAX_PATCH_SET_CELLS} 个单元格（当前 {cells} 个），请拆分为多次提交"
            ));
        }
        Ok(())
    }
}

/// Maximum number of ops in one [`WorkbookPatch`].
pub const MAX_PATCH_OPS: usize = 64;
/// Maximum `SetCells` edits allowed in a single `PatchOp::SetCells` op.
pub const MAX_PATCH_SET_CELLS_PER_OP: usize = 2_000;
/// Maximum total `SetCells` edits in one [`WorkbookPatch`] (each op is
/// separately limited to [`MAX_PATCH_SET_CELLS_PER_OP`] edits).
pub const MAX_PATCH_SET_CELLS: usize = 20_000;

/// Single before/after cell sample shown inside a confirmation diff preview.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PatchDiffEntry {
    pub row: u32,
    pub col: u32,
    pub before: String,
    pub after: String,
}

/// Per-sheet diff overlay rendered on CELLAN's spreadsheet canvas during approval.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SheetPatchPreview {
    pub sheet_idx: usize,
    pub sheet_name: String,
    pub rects: Vec<CellRect>,
    pub cells: Vec<PatchDiffEntry>,
}

/// Unified preflight & visual diff preview computed before committing a [`WorkbookPatch`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PatchPreview {
    pub summary: String,
    pub risk: RiskLevel,
    pub overwritten_non_blank_cells: usize,
    /// None for older preview implementations without typed content deltas.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clears_non_blank: Option<bool>,
    pub requires_private_parts_consent: bool,
    pub sheet_previews: Vec<SheetPatchPreview>,
    pub captured_revision: WorkbookRevision,
    /// `true` when `preview_patch` settled a pending auto-calc (`CalcKind::Live`)
    /// without any user mutation, advancing `doc_gen` cleanly before previewing ops.
    #[serde(default)]
    pub settled_pending_calc: bool,
    #[serde(default)]
    pub notes: Vec<String>,
}

impl PatchPreview {
    #[must_use]
    pub fn primary_sheet(&self) -> Option<&SheetPatchPreview> {
        self.sheet_previews.first()
    }
}

/// Kind of collaboration transaction awaiting host echo confirmation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PendingRoomTxKind {
    SheetTab,
    CanvasObjects,
    Image,
    Structure,
    Reorder,
    ConditionalFormat,
}

/// Collaboration delivery state returned after committing a patch.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum CollabDeliveryStatus {
    #[default]
    LocalCommitted,
    ConfirmedByHost {
        room_tx_id: u64,
    },
    PendingRoomEcho {
        room_tx_id: u64,
        kind: PendingRoomTxKind,
    },
    RejectedByRoom {
        reason: String,
    },
}

/// Quantitative counters returned in [`PatchCommitReceipt`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PatchCommitStats {
    pub cells_written: usize,
    pub styles_updated: usize,
    pub comments_changed: usize,
    pub images_inserted: usize,
    pub sheets_created: usize,
    pub sheets_renamed: usize,
    pub objects_changed: usize,
    pub rules_changed: usize,
}

/// Authoritative commit receipt produced by [`super::traits::WorkbookHostPort`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PatchCommitReceipt {
    pub summary: String,
    pub mutated_workbook: bool,
    pub undo_ids: Vec<u64>,
    pub collab: CollabDeliveryStatus,
    pub revision_after: WorkbookRevision,
    pub active_sheet: String,
    pub stats: PatchCommitStats,
    /// Structured JSON payload forwarded back to the model as the tool observation.
    pub details: JsonValue,
}
