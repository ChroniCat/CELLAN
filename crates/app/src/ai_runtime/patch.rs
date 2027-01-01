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

/// Horizontal text alignment setting matching `sheetcore::style::CellStyle::halign`
/// (`0` General, `1` Left, `2` Center, `3` Right, `4` CenterAcross, `5` Distributed).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HorizontalAlign {
    General,
    Left,
    Center,
    Right,
    #[serde(alias = "centerContinuous")]
    CenterAcross,
    #[serde(alias = "justify")]
    Distributed,
}

/// Vertical text alignment setting matching `sheetcore::style::CellStyle::valign`
/// (`0` General, `1` Top, `2` Middle, `3` Bottom).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerticalAlign {
    General,
    Top,
    #[serde(alias = "center")]
    Middle,
    Bottom,
}

/// High-level border preset supported by workbook style patches.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BorderPreset {
    All,
    Outer,
    None,
}

/// Single-side cell border specification (`style` matches OOXML `BORDER_NAMES` index `0..=13`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BorderSidePatch {
    pub style: u8,
    pub color: [u8; 3],
}

/// Diagonal cell border specification.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagonalBorderPatch {
    pub style: String,
    pub color: [u8; 3],
    #[serde(default)]
    pub up: bool,
    #[serde(default)]
    pub down: bool,
}

/// Simple pattern fill specification (`kind` `1..=17` matching `PATTERN_STYLES`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FillPatternPatch {
    pub kind: u8,
    pub fg: [u8; 3],
}

/// Single formatted character run for multi-style / multi-color cell rich text.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RichRunPatch {
    pub text: String,
    #[serde(default)]
    pub bold: bool,
    #[serde(default)]
    pub italic: bool,
    #[serde(default)]
    pub underline: bool,
    #[serde(default)]
    pub strikethrough: bool,
    /// `0` = normal, `1` = superscript, `2` = subscript.
    #[serde(default)]
    pub vert_align: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<[u8; 3]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub font: Option<String>,
}

impl RichRunPatch {
    #[must_use]
    pub fn to_core(&self) -> sheetcore::richtext::RichRun {
        sheetcore::richtext::RichRun {
            text: self.text.clone(),
            bold: self.bold,
            italic: self.italic,
            underline: self.underline,
            strikethrough: self.strikethrough,
            vert_align: self.vert_align,
            color: self.color,
            size: self.size,
            font: self.font.clone(),
        }
    }

    #[must_use]
    pub fn from_core(r: &sheetcore::richtext::RichRun) -> Self {
        Self {
            text: r.text.clone(),
            bold: r.bold,
            italic: r.italic,
            underline: r.underline,
            strikethrough: r.strikethrough,
            vert_align: r.vert_align,
            color: r.color,
            size: r.size,
            font: r.font.clone(),
        }
    }
}

/// Partial cell style delta (`None` fields remain unchanged).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StylePatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub font: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bold: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub italic: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub underline: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub double_underline: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accounting_underline: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strikethrough: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vert_align: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rotation: Option<i16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vertical_text: Option<bool>,
    /// `None` = unchanged, `Some(None)` = clear fill, `Some(Some(rgb))` = set RGB fill.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fill_rgb: Option<Option<[u8; 3]>>,
    /// `None` = unchanged, `Some(None)` = clear fill pattern, `Some(Some(p))` = set pattern.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fill_pattern: Option<Option<FillPatternPatch>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub font_rgb: Option<[u8; 3]>,
    /// When true, resets font color to automatic default `[0, 0, 0]`.
    #[serde(default)]
    pub clear_font_rgb: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub halign: Option<HorizontalAlign>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valign: Option<VerticalAlign>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wrap: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shrink_to_fit: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub indent: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub borders: Option<BorderPreset>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub border_style: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub border_color: Option<[u8; 3]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub border_left: Option<BorderSidePatch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub border_right: Option<BorderSidePatch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub border_top: Option<BorderSidePatch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub border_bottom: Option<BorderSidePatch>,
    /// `None` = unchanged, `Some(None)` = clear diagonal border, `Some(Some(d))` = set diagonal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagonal: Option<Option<DiagonalBorderPatch>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locked: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden: Option<bool>,
}

impl StylePatch {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.font.is_none()
            && self.size.is_none()
            && self.bold.is_none()
            && self.italic.is_none()
            && self.underline.is_none()
            && self.double_underline.is_none()
            && self.accounting_underline.is_none()
            && self.strikethrough.is_none()
            && self.vert_align.is_none()
            && self.rotation.is_none()
            && self.vertical_text.is_none()
            && self.fill_rgb.is_none()
            && self.fill_pattern.is_none()
            && self.font_rgb.is_none()
            && !self.clear_font_rgb
            && self.format.is_none()
            && self.halign.is_none()
            && self.valign.is_none()
            && self.wrap.is_none()
            && self.shrink_to_fit.is_none()
            && self.indent.is_none()
            && self.borders.is_none()
            && self.border_left.is_none()
            && self.border_right.is_none()
            && self.border_top.is_none()
            && self.border_bottom.is_none()
            && self.diagonal.is_none()
            && self.locked.is_none()
            && self.hidden.is_none()
    }
}

/// Single cell value/formula/rich-text/style mutation within [`PatchOp::SetCells`].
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
    /// Character-level multi-style / multi-color rich text runs (mutually exclusive with `formula`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rich_runs: Option<Vec<RichRunPatch>>,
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
    Delete,
    Duplicate,
    Move,
    Hide,
    Unhide,
    VeryHidden,
    TabColor,
}

/// Range-scoped data transformation operation kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataOpKind {
    SortAsc,
    SortDesc,
    MultiSort,
    HighlightDuplicates,
    Deduplicate,
    MergeSame,
    MergeCells,
    MergeAcross,
    MergeContents,
    UnmergeCells,
    UnmergeAndFill,
    ClearContents,
    ClearFormats,
    ClearAll,
    TextToColumns,
    FlashFill,
    FindReplace,
    FillBlanks,
    Subtotal,
}

/// Comment/thread mutation kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommentActionKind {
    Set,
    Reply,
    EditReply,
    DeleteReply,
    Resolve,
    Reopen,
    Delete,
    Pin,
    Unpin,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_index: Option<usize>,
}

/// Row/column structural shift and outline grouping operation kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StructureOpKind {
    InsertRows,
    DeleteRows,
    InsertColumns,
    DeleteColumns,
    GroupRows,
    UngroupRows,
    GroupColumns,
    UngroupColumns,
    ShiftCellsRight,
    ShiftCellsDown,
    ShiftCellsLeft,
    ShiftCellsUp,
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
    NotContains,
    Begins,
    Ends,
    Between,
}

/// Declarative AutoFilter operation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub enum FilterOpSpec {
    Enable,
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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        operator2: Option<FilterCompareOp>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value2: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        and_op: Option<bool>,
    },
    Color {
        column: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fill_rgb: Option<Option<[u8; 3]>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        font_rgb: Option<[u8; 3]>,
    },
    Top {
        column: String,
        #[serde(default = "default_true_bool")]
        top: bool,
        count: usize,
        #[serde(default)]
        percent: bool,
    },
    Dynamic {
        column: String,
        dynamic: String,
    },
    ClearColumn {
        column: String,
    },
    Remove,
}

const fn default_true_bool() -> bool {
    true
}

/// Declarative conditional formatting operation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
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
    ClearSheet,
    /// Full rule specification covering all 12 `sheetcore::cf::CfKind` variants, custom DXF,
    /// thresholds, 2-color scale, icon sets, formula rules, and `stop_if_true`.
    Rule(JsonValue),
}

/// Declarative data validation specification.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ValidationSpec {
    /// `"list" | "whole" | "decimal" | "date" | "time" | "textLength" | "custom" | "any" | "cascade" | "clear"`.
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
    /// Extended DV options (`show_prompt`, `prompt_title`, `prompt_msg`, `show_error`,
    /// `error_style`, `error_title`, `error_msg`, `show_dropdown`, `pill_style`,
    /// `option_colors`, `cascade_clear`, and `cascade` wizard parameters).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra: Option<JsonValue>,
}

/// Declarative chart operation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub enum ChartOpSpec {
    Create {
        kind: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        options: Option<JsonValue>,
    },
    Update {
        target: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        options: Option<JsonValue>,
    },
    Delete {
        target: String,
    },
}

/// Declarative pivot table operation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub enum PivotOpSpec {
    Create {
        group_column: usize,
        value_column: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        aggregation: Option<String>,
        destination: String,
    },
    /// Multi-dimensional pivot creation (`row_columns`, `col_columns`, `filter_columns`,
    /// multi `values` + `show_as`, `group_by`, `destination_sheet`/`new_sheet`, `layout`, etc.).
    CreateRich(JsonValue),
    /// Partial update of an existing pivot table.
    Update(JsonValue),
    /// Add a slicer or date timeline connected to an existing pivot table.
    AddSlicer(JsonValue),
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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to_index: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tab_color: Option<Option<[u8; 3]>>,
    },
    DataOperation {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sheet: Option<String>,
        range: String,
        action: DataOpKind,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key_column: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        options: Option<JsonValue>,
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
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        autofit_cols: Vec<u32>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        autofit_rows: Vec<u32>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        hide_rows: Vec<u32>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        unhide_rows: Vec<u32>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        hide_cols: Vec<u32>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        unhide_cols: Vec<u32>,
        /// `None` = unchanged, `Some(None)` = unfreeze, `Some(Some((row, col)))` = freeze at 0-based cell.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        freeze: Option<Option<(u32, u32)>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        view: Option<JsonValue>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        page_setup: Option<JsonValue>,
    },
    InsertImages {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sheet: Option<String>,
        items: Vec<ImageInsertSpec>,
    },
    Hyperlinks {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sheet: Option<String>,
        ops: Vec<JsonValue>,
    },
    Table {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sheet: Option<String>,
        range: String,
        spec: JsonValue,
    },
    Shape {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sheet: Option<String>,
        spec: JsonValue,
    },
    Sparkline {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sheet: Option<String>,
        spec: JsonValue,
    },
    DefinedNames {
        ops: Vec<JsonValue>,
    },
    ManageImages {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sheet: Option<String>,
        spec: JsonValue,
    },
    SheetProtection {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sheet: Option<String>,
        spec: JsonValue,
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
            Self::Hyperlinks { .. } => "hyperlinks",
            Self::Table { .. } => "table",
            Self::Shape { .. } => "shape",
            Self::Sparkline { .. } => "sparkline",
            Self::DefinedNames { .. } => "defined_names",
            Self::ManageImages { .. } => "manage_images",
            Self::SheetProtection { .. } => "sheet_protection",
        }
    }

    /// Static minimum risk classification before inspecting live cell overwrite counts.
    #[must_use]
    pub fn static_risk_hint(&self) -> RiskLevel {
        match self {
            Self::ManageSheet {
                action: SheetOpKind::Delete,
                ..
            } => RiskLevel::DestructiveOrExternal,
            Self::ManageSheet {
                action:
                    SheetOpKind::Hide
                    | SheetOpKind::VeryHidden
                    | SheetOpKind::Move
                    | SheetOpKind::Duplicate,
                ..
            } => RiskLevel::BulkOrStructural,
            Self::ManageSheet { .. } => RiskLevel::ReversibleWrite,
            Self::DataOperation {
                action:
                    DataOpKind::ClearContents
                    | DataOpKind::ClearFormats
                    | DataOpKind::ClearAll
                    | DataOpKind::Deduplicate
                    | DataOpKind::FindReplace,
                ..
            } => RiskLevel::DestructiveOrExternal,
            Self::DataOperation {
                action:
                    DataOpKind::TextToColumns
                    | DataOpKind::Subtotal
                    | DataOpKind::MergeCells
                    | DataOpKind::MergeAcross
                    | DataOpKind::MergeContents,
                ..
            } => RiskLevel::BulkOrStructural,
            Self::ConditionalFormat {
                spec: ConditionalFormatSpec::ClearSheet,
                ..
            } => RiskLevel::DestructiveOrExternal,
            Self::Comments { ops, .. }
                if ops.iter().any(|o| {
                    matches!(
                        o.action,
                        CommentActionKind::Delete | CommentActionKind::DeleteReply
                    )
                }) =>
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
                action:
                    StructureOpKind::DeleteRows
                    | StructureOpKind::DeleteColumns
                    | StructureOpKind::ShiftCellsLeft
                    | StructureOpKind::ShiftCellsUp,
                ..
            } => RiskLevel::DestructiveOrExternal,
            Self::Structure {
                action:
                    StructureOpKind::InsertRows
                    | StructureOpKind::InsertColumns
                    | StructureOpKind::GroupRows
                    | StructureOpKind::UngroupRows
                    | StructureOpKind::GroupColumns
                    | StructureOpKind::UngroupColumns
                    | StructureOpKind::ShiftCellsRight
                    | StructureOpKind::ShiftCellsDown,
                ..
            } => RiskLevel::BulkOrStructural,
            Self::Table { spec, .. } if spec_names_any(spec, &["delete", "convert_to_range"]) => {
                RiskLevel::DestructiveOrExternal
            }
            Self::Shape { spec, .. } if spec_names_any(spec, &["delete", "remove"]) => {
                RiskLevel::DestructiveOrExternal
            }
            Self::Sparkline { spec, .. }
                if spec_names_any(spec, &["clear", "delete", "remove"]) =>
            {
                RiskLevel::DestructiveOrExternal
            }
            Self::DefinedNames { ops }
                if ops.iter().any(|op| spec_names_any(op, &["remove", "delete"])) =>
            {
                RiskLevel::DestructiveOrExternal
            }
            Self::ManageImages { .. } | Self::SheetProtection { .. } => {
                RiskLevel::DestructiveOrExternal
            }
            _ => RiskLevel::ReversibleWrite,
        }
    }
}

/// Keys that all name the action of an object spec.
const SPEC_ACTION_KEYS: [&str; 3] = ["action", "op", "operation"];

fn spec_actions(spec: &JsonValue) -> impl Iterator<Item = String> + '_ {
    SPEC_ACTION_KEYS
        .iter()
        .filter_map(|key| spec.get(key).and_then(JsonValue::as_str))
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
}

/// The action an object spec asks for. Two keys naming different actions are
/// refused, so what was shown for approval is always what runs.
pub(crate) fn spec_action(spec: &JsonValue) -> Result<Option<String>, String> {
    let mut actions = spec_actions(spec);
    let Some(first) = actions.next() else {
        return Ok(None);
    };
    match actions.find(|next| *next != first) {
        Some(other) => Err(format!(
            "操作类型自相矛盾：同时写了 '{first}' 和 '{other}'，请只保留一个"
        )),
        None => Ok(Some(first)),
    }
}

fn spec_names_any(spec: &JsonValue, names: &[&str]) -> bool {
    spec_actions(spec).any(|action| names.contains(&action.as_str()))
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
}

impl WorkbookPatch {
    #[must_use]
    pub fn new(summary: impl Into<String>, ops: Vec<PatchOp>) -> Self {
        Self {
            summary: summary.into(),
            ops,
            expected_revision: None,
            bound_sheets: Vec::new(),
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
    /// Lifts or loosens the protection of a sheet. Every mode asks first: no
    /// later check can stop what the protection was there to stop.
    #[serde(default)]
    pub lifts_sheet_protection: bool,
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
