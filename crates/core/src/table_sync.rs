//! Portable, wire-valid, CAS-checked collaborative room transaction patches for
//! Excel Tables (`ListObject`):
//! - `MakeTable` (create table with auto-generated headers, default column names,
//!   unique `Table{n}` allocation, initial `Filter`, and optional theme styling)
//! - `ApplyTheme` (atomic create-if-absent + `style_name` + header/stripe/border
//!   cell formatting in one transaction)
//! - `ToggleTotalsRow` (toggle `totals_row`, `range.2`, `totals_fns`, aligned
//!   filter range, and `"总计"` / `=SUBTOTAL(...)` cells)
//! - `SetTotalsFn` (atomically enable totals row if off AND set column aggregate
//!   function + `=SUBTOTAL(...)` cell)
//! - `ConvertToRange` (`TableToRange`: expand structured refs across all sheets,
//!   remove `Table` + filter, fully undoable/redoable)
//! - `RenameColumn` (guarded by `header_row`, atomically update header cell +
//!   rich-text clear + `columns`/`calculated_columns` + cross-sheet structured-ref
//!   formula rewrites, fully undoable/redoable)
//!
//! Carried over `Msg::RoomTx*` frames as [`crate::room_tx::RoomTxPatch::Table`]
//! (gated on Protocol Gen 6 / `PROTOCOL_GEN_PEER_EQ_META`) and stored in unified
//! undo history as [`crate::tx::TxDelta::Table`] (offline) /
//! [`crate::tx::TxPatch::Table`] (online).

use std::collections::{BTreeSet, HashSet};
use std::fmt;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::cell_shift_patch::{
    ChartRefChange, ChartRefsSnapshot, NameChange, OverlayFilter, RuleChange, ShiftCell,
    ShiftStylePaletteBuilder, ShiftStylePaletteEntry, ShiftValue, runs_match_value, shared_name,
    valid_cell_with_palette, valid_defined_name, valid_excel_label, valid_name_formula,
    valid_point, valid_rect, valid_style, valid_style_palette, valid_table,
};
use crate::model::{Cell, CellJournal, CellRef, Sheet, Value, Workbook, cell_name};
use crate::protection::ProtOp;
use crate::richtext::RichRun;
use crate::sort_filter::Filter;
use crate::style::{Border, BorderSide, CellStyle};
use crate::style_theme::XfTheme;
use crate::sync::{MAX_ROWS, MAX_SHEET_INDEX, MAX_SHORT_TEXT};
use crate::table::{TOTALS_FN_OPTIONS, Table, table_style_palette, totals_fn_code};
use crate::tx::TxError;
use crate::undo::CellDelta;

/// Maximum worksheets touched in a single `TablePatch`.
pub const MAX_TABLE_PATCH_SHEETS: usize = 64;
/// Maximum tables per sheet allowed in a `TablePatch` snapshot.
pub const MAX_TABLES_PER_SHEET: usize = 1_024;
/// Maximum cell edits (headers, totals, theme styles, cross-sheet formula rewrites)
/// carried in a single `TablePatch`.
pub const MAX_TABLE_PATCH_CELLS: usize = 200_000;
/// Maximum columns allowed when creating a new Excel Table via `MakeTable`.
pub const MAX_NEW_TABLE_COLS: u32 = 512;

#[inline]
fn is_false(v: &bool) -> bool {
    !*v
}

#[inline]
fn rects_overlap(a: (u32, u32, u32, u32), b: (u32, u32, u32, u32)) -> bool {
    a.0 <= b.2 && b.0 <= a.2 && a.1 <= b.3 && b.1 <= a.3
}

#[inline]
fn rect_union(a: (u32, u32, u32, u32), b: (u32, u32, u32, u32)) -> (u32, u32, u32, u32) {
    (a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3))
}

#[inline]
fn point_in_rect(r: u32, c: u32, rect: (u32, u32, u32, u32)) -> bool {
    r >= rect.0 && r <= rect.2 && c >= rect.1 && c <= rect.3
}

#[inline]
fn valid_sheet_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= MAX_SHORT_TEXT
}

fn valid_sheet_name_table(sheet_names: &[(usize, String)]) -> bool {
    if sheet_names.is_empty() || sheet_names.len() > MAX_TABLE_PATCH_SHEETS {
        return false;
    }
    let mut seen = HashSet::with_capacity(sheet_names.len());
    sheet_names.iter().all(|(idx, name)| {
        *idx < MAX_SHEET_INDEX && valid_sheet_name(name) && seen.insert(*idx)
    })
}

fn same_col_name(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

fn table_eq_ignoring_filter(a: &Table, b: &Table) -> bool {
    a.name == b.name
        && a.display == b.display
        && a.range == b.range
        && a.header_row == b.header_row
        && a.totals_row == b.totals_row
        && a.style_name == b.style_name
        && a.columns == b.columns
        && a.column_ids == b.column_ids
        && a.totals_fns == b.totals_fns
        && a.calculated_columns == b.calculated_columns
}

fn ordinary_filter_of(
    tables: &[Table],
    sheet_filter: Option<&OverlayFilter>,
) -> Option<OverlayFilter> {
    let f = sheet_filter?;
    if tables.iter().any(|t| t.filter_range() == Some(f.range())) {
        None
    } else {
        Some(f.clone())
    }
}

fn effective_table_filter(
    tables: &[Table],
    sheet_filter: Option<&OverlayFilter>,
    table: &Table,
) -> Option<OverlayFilter> {
    if let Some(f) = &table.filter {
        return Some(OverlayFilter::capture(f));
    }
    let range = table.filter_range()?;
    let sf = sheet_filter?;
    (sf.range() == range
        && tables
            .iter()
            .filter(|t| t.filter_range() == Some(range))
            .count()
            == 1)
        .then(|| sf.clone())
}

fn cell_is_locked(wb: &Workbook, sh: &Sheet, r: u32, c: u32) -> bool {
    if sh.protection.as_ref().is_none_or(|p| !p.sheet) {
        return false;
    }
    let locked = wb.styles.get(sh.style_of(r, c)).locked;
    if !locked {
        return false;
    }
    let open_range = sh
        .protected_ranges
        .iter()
        .any(|pr| !pr.has_password() && pr.contains(r, c));
    !open_range
}

fn next_unique_table_name(wb: &Workbook) -> String {
    let existing: HashSet<String> = wb
        .sheets
        .iter()
        .flat_map(|sh| sh.tables.iter())
        .flat_map(|t| [t.name.to_lowercase(), t.display.to_lowercase()])
        .collect();
    let mut n = 1usize;
    while existing.contains(&format!("table{n}")) {
        n += 1;
    }
    format!("Table{n}")
}

fn workbook_has_table_name(wb: &Workbook, name: &str, ignore: Option<(usize, &str)>) -> bool {
    wb.sheets.iter().enumerate().any(|(si, sh)| {
        sh.tables.iter().any(|t| {
            if let Some((ign_si, ign_name)) = ignore
                && si == ign_si
                && t.name.eq_ignore_ascii_case(ign_name)
            {
                return false;
            }
            t.name.eq_ignore_ascii_case(name) || t.display.eq_ignore_ascii_case(name)
        })
    })
}

/// 自动扩表和显式调整大小使用相同的区域冲突检查。
pub fn permits_automatic_growth(
    wb: &Workbook,
    sheet: usize,
    table: &str,
    rect: (u32, u32, u32, u32),
) -> bool {
    check_rect_conflicts(wb, sheet, rect, Some(table), false).is_ok()
}

fn check_rect_conflicts(
    wb: &Workbook,
    sheet: usize,
    rect: (u32, u32, u32, u32),
    ignore_table_name: Option<&str>,
    allow_exact_sheet_filter: bool,
) -> Result<(), TablePatchError> {
    let sh = wb.sheets.get(sheet).ok_or(TablePatchError::InvalidSheet)?;
    if sh.tables.iter().any(|t| {
        ignore_table_name.is_none_or(|ign| !t.name.eq_ignore_ascii_case(ign))
            && rects_overlap(t.range, rect)
    }) {
        return Err(TablePatchError::Overlap(
            "目标区域与现有表格重叠，无法执行表格操作",
        ));
    }
    let filter_conflict = if allow_exact_sheet_filter {
        sh.filter
            .as_ref()
            .is_some_and(|f| rects_overlap(f.range, rect) && f.range != rect)
    } else {
        sh.ordinary_filter()
            .is_some_and(|f| rects_overlap(f.range, rect))
    };
    if filter_conflict {
        return Err(TablePatchError::Overlap(
            "目标区域与其他筛选区域重叠，无法执行表格操作",
        ));
    }
    if sh.merges.iter().any(|&m| rects_overlap(m, rect)) {
        return Err(TablePatchError::Overlap(
            "目标区域包含合并单元格，无法创建或扩展表格",
        ));
    }
    let pivot_hit = wb
        .pivots
        .iter()
        .any(|p| p.target_sheet == sheet && rects_overlap(p.rect, rect))
        || wb
            .external_pivots
            .iter()
            .any(|p| p.sheet_id == sh.identity && rects_overlap(p.rect, rect));
    if pivot_hit {
        return Err(TablePatchError::Overlap(
            "目标区域与数据透视表重叠，无法创建或扩展表格",
        ));
    }
    let array_or_spill_hit = sh
        .arrays
        .iter()
        .any(|&(anchor, arect)| point_in_rect(anchor.row, anchor.col, rect) || rects_overlap(arect, rect))
        || sh.spill_shapes.iter().any(|(&anchor, &(h, w))| {
            h > 0
                && w > 0
                && rects_overlap(
                    (
                        anchor.row,
                        anchor.col,
                        anchor.row.saturating_add(h - 1),
                        anchor.col.saturating_add(w - 1),
                    ),
                    rect,
                )
        })
        || sh
            .spilled
            .iter()
            .any(|k| point_in_rect(k.row, k.col, rect));
    if array_or_spill_hit {
        return Err(TablePatchError::Overlap(
            "目标区域包含数组公式或动态数组溢出，无法创建或扩展表格",
        ));
    }
    Ok(())
}

/// Structured error returned while preparing or validating a [`TablePatch`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TablePatchError {
    NoChange,
    InvalidSheet,
    InvalidRange(&'static str),
    InvalidTable(&'static str),
    InvalidTotalsFn,
    DuplicateColumn,
    Overlap(&'static str),
    ProtectedSheet(&'static str),
    LockedCell,
    TooManyCells,
}

impl TablePatchError {
    pub fn message(&self) -> String {
        match *self {
            Self::NoChange => "表格未发生变化".into(),
            Self::InvalidSheet => "目标工作表不存在".into(),
            Self::InvalidRange(msg) | Self::InvalidTable(msg) | Self::Overlap(msg) => msg.into(),
            Self::InvalidTotalsFn => "不支持的表格汇总函数".into(),
            Self::DuplicateColumn => "表格列名无效或与现有列名重复".into(),
            Self::ProtectedSheet(msg) => msg.into(),
            Self::LockedCell => "工作表已受保护，无法修改锁定单元格".into(),
            Self::TooManyCells => "表格影响单元格数量超过协作单次事务上限".into(),
        }
    }
}

impl fmt::Display for TablePatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for TablePatchError {}

impl From<TablePatchError> for TxError {
    fn from(err: TablePatchError) -> Self {
        match err {
            TablePatchError::NoChange => Self::NoOp,
            TablePatchError::InvalidSheet => Self::InvalidSheet,
            TablePatchError::InvalidRange(_) | TablePatchError::TooManyCells => {
                Self::InvalidCellCoord
            }
            TablePatchError::ProtectedSheet(_) | TablePatchError::LockedCell => Self::WriteBlocked,
            TablePatchError::InvalidTable(_)
            | TablePatchError::InvalidTotalsFn
            | TablePatchError::DuplicateColumn
            | TablePatchError::Overlap(_) => Self::CollabRejected,
        }
    }
}

/// High-level Excel Table (`ListObject`) lifecycle/design intent executed through
/// [`crate::tx::WorkbookTx`] (offline) or [`crate::room_tx::RoomTxPatch::Table`] (collab).
#[derive(Clone, Debug, PartialEq)]
pub enum TableIntent {
    /// Create a new table at `range` with auto-deduplicated headers, unique `Table{n}` name,
    /// initial `Filter`, and optional `style_name` + cell styling.
    MakeTable {
        sheet: usize,
        range: (u32, u32, u32, u32),
        style_name: Option<String>,
        paint_cells: bool,
    },
    /// Apply a table theme to an existing table (`table_name: Some(...)`), OR atomically
    /// create + theme a new table at `range` (`table_name: None`) in one transaction.
    ApplyTheme {
        sheet: usize,
        table_name: Option<String>,
        range: (u32, u32, u32, u32),
        style_name: String,
    },
    /// Toggle a table's totals row ON/OFF, atomically updating metadata, filter range,
    /// and writing/clearing `"总计"` + `=SUBTOTAL(...)` cells.
    ToggleTotalsRow {
        sheet: usize,
        table_name: String,
    },
    /// Set column aggregate function (`"sum"`, `"average"`, `"count"`, `"countNums"`,
    /// `"max"`, `"min"`, `"stdDev"`, `"var"`, `"none"`) at sheet column `col`.
    /// If the table currently has `totals_row == false`, atomically enables the totals
    /// row AND sets `col`'s function in ONE transaction.
    SetTotalsFn {
        sheet: usize,
        table_name: String,
        col: u32,
        fn_name: String,
    },
    /// Convert a table to a normal range: expand structured references targeting this
    /// table across ALL sheets into A1 refs, remove the `Table` definition and its filter,
    /// and keep all values/styles intact (fully undoable/redoable).
    ConvertToRange {
        sheet: usize,
        table_name: String,
    },
    /// Rename a table column via header cell edit: guarded by `t.header_row`, atomically
    /// writes the header cell (plus optional explicit style & rich-text clear), updates
    /// `t.columns` + `calculated_columns`, and rewrites structured-ref formulas across
    /// ALL sheets (fully undoable/redoable).
    RenameColumn {
        sheet: usize,
        table_name: String,
        col_index: usize,
        new_name: String,
        header_style: Option<CellStyle>,
    },
    /// Apply a host-committed collaborative [`TablePatch`] inside `WorkbookTx`.
    ApplyRoomPatch {
        patch: Arc<TablePatch>,
        forward: bool,
    },
}

impl TableIntent {
    pub fn default_label(&self) -> String {
        match self {
            Self::MakeTable { .. } => "创建表格".into(),
            Self::ApplyTheme { .. } => "套用表格样式".into(),
            Self::ToggleTotalsRow { .. } => "表格汇总行".into(),
            Self::SetTotalsFn { .. } => "更改表格汇总函数".into(),
            Self::ConvertToRange { .. } => "转换为区域".into(),
            Self::RenameColumn { .. } => "重命名表格列".into(),
            Self::ApplyRoomPatch { patch, .. } => patch.label().into(),
        }
    }
}

/// Discriminator tag identifying which table design/lifecycle operation a [`TablePatch`] represents.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TablePatchOp {
    MakeTable,
    ApplyTheme,
    ToggleTotalsRow,
    SetTotalsFn,
    ConvertToRange,
    RenameColumn,
}

impl TablePatchOp {
    pub const fn default_label(self) -> &'static str {
        match self {
            Self::MakeTable => "创建表格",
            Self::ApplyTheme => "套用表格样式",
            Self::ToggleTotalsRow => "表格汇总行",
            Self::SetTotalsFn => "更改表格汇总函数",
            Self::ConvertToRange => "转换为区域",
            Self::RenameColumn => "重命名表格列",
        }
    }
}

/// Reversible rich-text delta attached to a cell modified by a [`TablePatch`]
/// (e.g., clearing rich runs on a renamed table header cell and restoring them on Undo).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TableRichDelta {
    pub sheet: usize,
    pub row: u32,
    pub col: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<Vec<RichRun>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<Vec<RichRun>>,
}

/// Per-worksheet table list before/after snapshot inside [`TablePatch`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TableSheetState {
    pub sheet: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub before_tables: Vec<Table>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub after_tables: Vec<Table>,
}

/// Reversible pivot table `source_name` delta recorded when converting a table
/// referenced by a pivot cache (`<worksheetSource name="Table1"/>`) into a range.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TablePivotSourceChange {
    pub index: usize,
    pub pivot_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
    /// Source range before and after, when the table had grown past the last refresh.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ranges: Option<[(u32, u32, u32, u32); 2]>,
}

/// Portable, wire-valid, CAS-checked collaborative transaction patch covering all
/// Excel Table (`ListObject`) lifecycle & design operations.
///
/// Top-level required field `table_op` + `table_sheet` is strictly disjoint from all
/// other [`crate::tx::TxPatch`] variants so untagged serde roundtrips unambiguously.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(from = "TablePatchWire")]
pub struct TablePatch {
    pub table_op: TablePatchOp,
    pub table_sheet: usize,
    pub sheet_names: Vec<(usize, String)>,
    pub sheet_tables: Vec<TableSheetState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_filter: Option<OverlayFilter>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_filter: Option<OverlayFilter>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub filter_changed: bool,
    #[serde(skip_serializing)]
    pub style_palette: Arc<[ShiftStylePaletteEntry]>,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        serialize_with = "crate::cell_shift_patch::serialize_inline_cells"
    )]
    pub cells: Vec<ShiftCell>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rich: Vec<TableRichDelta>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub names: Vec<NameChange>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cf: Vec<RuleChange<crate::cf::CfBlock>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dv: Vec<RuleChange<crate::dv::DataValidation>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub charts: Vec<ChartRefChange>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pivot_sources: Vec<TablePivotSourceChange>,
    pub table_name: String,
    pub affected_range: (u32, u32, u32, u32),
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
}

#[derive(Deserialize)]
struct TablePatchWire {
    table_op: TablePatchOp,
    table_sheet: usize,
    sheet_names: Vec<(usize, String)>,
    sheet_tables: Vec<TableSheetState>,
    #[serde(default)]
    before_filter: Option<OverlayFilter>,
    #[serde(default)]
    after_filter: Option<OverlayFilter>,
    #[serde(default)]
    filter_changed: bool,
    #[serde(default)]
    style_palette: Vec<ShiftStylePaletteEntry>,
    #[serde(default)]
    cells: Vec<ShiftCell>,
    #[serde(default)]
    rich: Vec<TableRichDelta>,
    #[serde(default)]
    names: Vec<NameChange>,
    #[serde(default)]
    cf: Vec<RuleChange<crate::cf::CfBlock>>,
    #[serde(default)]
    dv: Vec<RuleChange<crate::dv::DataValidation>>,
    #[serde(default)]
    charts: Vec<ChartRefChange>,
    #[serde(default)]
    pivot_sources: Vec<TablePivotSourceChange>,
    table_name: String,
    affected_range: (u32, u32, u32, u32),
    #[serde(default)]
    label: String,
}

impl From<TablePatchWire> for TablePatch {
    fn from(mut w: TablePatchWire) -> Self {
        let style_palette =
            crate::cell_shift_patch::decode_cells_palette(&mut w.cells, w.style_palette);
        Self {
            table_op: w.table_op,
            table_sheet: w.table_sheet,
            sheet_names: w.sheet_names,
            sheet_tables: w.sheet_tables,
            before_filter: w.before_filter,
            after_filter: w.after_filter,
            filter_changed: w.filter_changed,
            style_palette,
            cells: w.cells,
            rich: w.rich,
            names: w.names,
            cf: w.cf,
            dv: w.dv,
            charts: w.charts,
            pivot_sources: w.pivot_sources,
            table_name: w.table_name,
            affected_range: w.affected_range,
            label: w.label,
        }
    }
}

fn apply_make_table_on_draft(
    draft: &mut Workbook,
    sheet: usize,
    raw_range: (u32, u32, u32, u32),
    style_name: Option<&str>,
    paint_cells: bool,
) -> Result<(String, (u32, u32, u32, u32)), TablePatchError> {
    let sh_check = draft
        .sheets
        .get(sheet)
        .ok_or(TablePatchError::InvalidSheet)?;
    let (r1, c1, r2, c2) = (
        raw_range.0.min(raw_range.2),
        raw_range.1.min(raw_range.3),
        raw_range.0.max(raw_range.2),
        raw_range.1.max(raw_range.3),
    );
    if !valid_rect(&(r1, c1, r2, c2)) {
        return Err(TablePatchError::InvalidRange("表格区域超出工作表边界"));
    }
    if r2 - r1 < 1 || c2 == c1 {
        return Err(TablePatchError::InvalidRange(
            "表格至少要两行两列（首行是列名）",
        ));
    }
    if c2 - c1 + 1 > MAX_NEW_TABLE_COLS {
        return Err(TablePatchError::InvalidRange(
            "表格列数过多（最多支持 512 列），请缩小选区",
        ));
    }
    if let Some(p) = sh_check.protection.as_ref().filter(|p| p.sheet)
        && !p.can(ProtOp::FormatCells)
    {
        return Err(TablePatchError::ProtectedSheet(
            "工作表已受保护，不允许创建表格",
        ));
    }
    check_rect_conflicts(draft, sheet, (r1, c1, r2, c2), None, true)?;

    let effective_style = style_name
        .filter(|s| !s.is_empty())
        .unwrap_or("TableStyleMedium2");
    if effective_style.len() > MAX_SHORT_TEXT {
        return Err(TablePatchError::InvalidTable("表格样式名过长"));
    }

    let (names, write_headers) = new_table_headers(draft, sheet, (r1, c1, r2, c2))?;

    // Check cell lock protection on any header cell we will auto-populate.
    for &(col, _) in &write_headers {
        if cell_is_locked(draft, &draft.sheets[sheet], r1, col) {
            return Err(TablePatchError::LockedCell);
        }
    }

    let name = next_unique_table_name(draft);
    let table = Table {
        column_ids: (1..=names.len() as u32).collect(),
        name: name.clone(),
        display: name.clone(),
        range: (r1, c1, r2, c2),
        columns: names,
        header_row: true,
        totals_row: false,
        style_name: effective_style.to_string(),
        totals_fns: Vec::new(),
        calculated_columns: Default::default(),
        filter: None,
    };

    {
        let sh = &mut draft.sheets[sheet];
        for (col, text) in write_headers {
            sh.set(
                r1,
                col,
                Cell {
                    value: Value::Text(text.into()),
                    formula: None,
                },
            );
        }
        sh.separate_table_filter();
        sh.tables.push(table);
        sh.tables_dirty = true;
        let range = (r1, c1, r2, c2);
        if sh.filter_for_range(range).is_none() {
            sh.set_table_filter(&name, range, Some(Filter::new(r1, c1, r2, c2)));
        }
        sh.filter_dirty = true;
        sh.bump_display_style_revision();
    }
    if paint_cells {
        paint_table_theme_cells(draft, sheet, (r1, c1, r2, c2), effective_style, true, false)?;
    }
    Ok((name, (r1, c1, r2, c2)))
}

/// Column names a new table at `range` would get, and the header cells that creating it
/// rewrites (empty and repeated headers), as `(column, new text)`.
pub fn new_table_headers(
    wb: &Workbook,
    sheet: usize,
    (r1, c1, _, c2): (u32, u32, u32, u32),
) -> Result<(Vec<String>, Vec<(u32, String)>), TablePatchError> {
    let mut raw_displays: Vec<(String, bool)> = Vec::with_capacity((c2 - c1 + 1) as usize);
    for c in c1..=c2 {
        let v = wb.display_cell(sheet, r1, c);
        let was_empty = v.trim().is_empty();
        let col_name = if was_empty {
            format!("列{}", c - c1 + 1)
        } else {
            v
        };
        raw_displays.push((col_name, was_empty));
    }
    let mut names: Vec<String> = Vec::with_capacity(raw_displays.len());
    let mut write_headers: Vec<(u32, String)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::with_capacity(raw_displays.len());
    for (idx, (orig, was_empty)) in raw_displays.into_iter().enumerate() {
        let mut base = orig.clone();
        let mut k = 2usize;
        while seen.contains(&base.to_lowercase()) {
            base = format!("{orig}_{k}");
            k += 1;
        }
        if !valid_excel_label(&base) {
            return Err(TablePatchError::DuplicateColumn);
        }
        seen.insert(base.to_lowercase());
        if was_empty || base != orig {
            write_headers.push((c1 + idx as u32, base.clone()));
        }
        names.push(base);
    }
    Ok((names, write_headers))
}

fn paint_table_theme_cells(
    draft: &mut Workbook,
    sheet: usize,
    range: (u32, u32, u32, u32),
    style_name: &str,
    header_row: bool,
    totals_row: bool,
) -> Result<(), TablePatchError> {
    let (r1, c1, r2, c2) = range;
    let total_cells = u64::from(r2 - r1 + 1).saturating_mul(u64::from(c2 - c1 + 1));
    if total_cells > MAX_TABLE_PATCH_CELLS as u64 {
        return Err(TablePatchError::TooManyCells);
    }
    let sh_check = draft
        .sheets
        .get(sheet)
        .ok_or(TablePatchError::InvalidSheet)?;
    if let Some(p) = sh_check.protection.as_ref().filter(|p| p.sheet)
        && !p.can(ProtOp::FormatCells)
    {
        return Err(TablePatchError::ProtectedSheet(
            "工作表已受保护，不允许套用表格样式",
        ));
    }
    let (hdr_fill, hdr_fg, stripe_even, stripe_odd, border_col) = table_style_palette(style_name);
    let b = Border {
        style: 1,
        color: border_col,
    };
    let total_top = Border {
        style: 1,
        color: hdr_fill,
    };
    let total_bottom = Border {
        style: 4,
        color: hdr_fill,
    };
    for r in r1..=r2 {
        let is_header = header_row && r == r1;
        let is_total = totals_row && r == r2 && !is_header;
        for c in c1..=c2 {
            let cur_sid = draft.sheets[sheet].style_of(r, c);
            let quote = draft.styles.quote_of(cur_sid);
            let mut s = draft.styles.get(cur_sid).clone();
            if is_header {
                s.border[BorderSide::Top.idx()] = b;
                s.border[BorderSide::Bottom.idx()] = b;
                s.bold = true;
                s.fill = Some(hdr_fill);
                s.color = hdr_fg;
            } else if is_total {
                s.border[BorderSide::Top.idx()] = total_top;
                s.border[BorderSide::Bottom.idx()] = total_bottom;
                s.bold = true;
                s.fill = None;
                s.color = [0, 0, 0];
            } else {
                s.border[BorderSide::Top.idx()] = b;
                s.border[BorderSide::Bottom.idx()] = b;
                s.bold = false;
                s.color = [0, 0, 0];
                s.fill = if header_row {
                    if (r - r1) % 2 == 1 {
                        stripe_odd
                    } else {
                        stripe_even
                    }
                } else if (r - r1) % 2 == 0 {
                    stripe_odd
                } else {
                    stripe_even
                };
            }
            let next_sid = draft
                .styles
                .intern_with_ext(s, XfTheme::default(), None, quote);
            if next_sid != cur_sid || draft.sheets[sheet].explicit_style_of(r, c) != Some(next_sid)
            {
                draft.sheets[sheet].set_style(r, c, next_sid);
            }
        }
    }
    Ok(())
}

fn apply_toggle_totals_on_draft(
    draft: &mut Workbook,
    sheet: usize,
    table_name: &str,
) -> Result<(String, (u32, u32, u32, u32)), TablePatchError> {
    let t = draft
        .sheets
        .get(sheet)
        .ok_or(TablePatchError::InvalidSheet)?
        .tables
        .iter()
        .find(|t| t.name.eq_ignore_ascii_case(table_name))
        .cloned()
        .ok_or(TablePatchError::InvalidTable("未找到目标表格"))?;
    let actual_name = t.name.clone();
    let (r1, c1, r2, c2) = t.range;
    if !t.totals_row && r2 >= MAX_ROWS - 1 {
        return Err(TablePatchError::InvalidRange(
            "表格已触及工作表最后一行，无法追加汇总行",
        ));
    }
    if t.totals_row && r2 <= r1 {
        return Err(TablePatchError::InvalidRange("表格区域无效，无法移除汇总行"));
    }
    let target_row = if t.totals_row { r2 } else { r2 + 1 };
    if !t.totals_row {
        check_rect_conflicts(draft, sheet, (target_row, c1, target_row, c2), Some(&actual_name), false)?;
    }
    for c in c1..=c2 {
        if cell_is_locked(draft, &draft.sheets[sheet], target_row, c) {
            return Err(TablePatchError::LockedCell);
        }
        if !t.totals_row && draft.sheet(sheet).occupied_for_summary(target_row, c) {
            return Err(TablePatchError::InvalidRange(
                "表格下方已有数据，无法追加汇总行，请先移开数据或插入空行",
            ));
        }
    }

    let sh = &mut draft.sheets[sheet];
    let affected = if t.totals_row {
        for c in c1..=c2 {
            sh.remove(r2, c);
        }
        let new_r2 = r2.saturating_sub(1);
        if let Some(tb) = sh.tables.iter_mut().find(|x| x.name == actual_name) {
            tb.totals_row = false;
            tb.range.2 = new_r2;
            tb.sync_filter_bounds();
        }
        if let Some(f) = sh.filter.as_mut()
            && f.range.0 == r1
            && f.range.1 == c1
            && f.range.3 == c2
            && f.range.2 == r2
        {
            f.range.2 = new_r2;
            sh.filter_dirty = true;
        }
        sh.tables_dirty = true;
        sh.bump_display_style_revision();
        (r1, c1, r2, c2)
    } else {
        let row = r2 + 1;
        let data_r1 = if t.header_row { r1 + 1 } else { r1 };
        sh.set(
            row,
            c1,
            Cell {
                value: Value::Text("总计".into()),
                formula: None,
            },
        );
        let width = (c2 - c1 + 1) as usize;
        let mut fns = vec!["none".to_string(); width];
        for c in (c1 + 1)..=c2 {
            let col_i = (c - c1) as usize;
            let fn_name = t
                .totals_fns
                .get(col_i)
                .filter(|s| !s.is_empty() && s.as_str() != "none")
                .map(|s| s.as_str())
                .unwrap_or("sum");
            fns[col_i] = fn_name.to_string();
            if let Some(code) = totals_fn_code(fn_name) {
                let a = cell_name(data_r1, c);
                let b = cell_name(r2, c);
                sh.set(
                    row,
                    c,
                    Cell {
                        value: Value::Empty,
                        formula: Some(format!("=SUBTOTAL({code},{a}:{b})").into()),
                    },
                );
            }
        }
        if let Some(tb) = sh.tables.iter_mut().find(|x| x.name == actual_name) {
            tb.totals_row = true;
            tb.range.2 = row;
            tb.totals_fns = fns;
            tb.sync_filter_bounds();
        }
        if let Some(f) = sh.filter.as_mut()
            && f.range.0 == r1
            && f.range.1 == c1
            && f.range.3 == c2
            && f.range.2 == row
        {
            f.range.2 = r2;
            sh.filter_dirty = true;
        }
        sh.tables_dirty = true;
        sh.bump_display_style_revision();
        (r1, c1, row, c2)
    };
    Ok((actual_name, affected))
}

fn apply_set_totals_fn_on_draft(
    draft: &mut Workbook,
    sheet: usize,
    table_name: &str,
    col: u32,
    fn_name: &str,
) -> Result<(String, (u32, u32, u32, u32)), TablePatchError> {
    if !TOTALS_FN_OPTIONS.iter().any(|(id, _)| *id == fn_name) {
        return Err(TablePatchError::InvalidTotalsFn);
    }
    let initial = draft
        .sheets
        .get(sheet)
        .ok_or(TablePatchError::InvalidSheet)?
        .tables
        .iter()
        .find(|t| t.name.eq_ignore_ascii_case(table_name))
        .cloned()
        .ok_or(TablePatchError::InvalidTable("未找到目标表格"))?;
    let actual_name = initial.name.clone();
    if !initial.totals_row {
        apply_toggle_totals_on_draft(draft, sheet, &actual_name)?;
    }
    let t = draft.sheets[sheet]
        .tables
        .iter()
        .find(|t| t.name == actual_name)
        .cloned()
        .ok_or(TablePatchError::InvalidTable("未找到目标表格"))?;
    let (r1, c1, r2, c2) = t.range;
    let clamped_col = col.clamp(c1, c2);
    let col_i = (clamped_col - c1) as usize;
    let data_r1 = if t.header_row { r1 + 1 } else { r1 };
    let data_r2 = r2.saturating_sub(1);
    if data_r2 < data_r1 {
        return Err(TablePatchError::InvalidRange("表格没有可汇总的数据行"));
    }
    if cell_is_locked(draft, &draft.sheets[sheet], r2, clamped_col) {
        return Err(TablePatchError::LockedCell);
    }
    let sh = &mut draft.sheets[sheet];
    if fn_name == "none" {
        sh.remove(r2, clamped_col);
    } else if let Some(code) = totals_fn_code(fn_name) {
        let a = cell_name(data_r1, clamped_col);
        let b = cell_name(data_r2, clamped_col);
        sh.set(
            r2,
            clamped_col,
            Cell {
                value: Value::Empty,
                formula: Some(format!("=SUBTOTAL({code},{a}:{b})").into()),
            },
        );
    }
    if let Some(tb) = sh.tables.iter_mut().find(|x| x.name == actual_name) {
        let width = (c2 - c1 + 1) as usize;
        if tb.totals_fns.len() < width {
            tb.totals_fns.resize(width, "none".into());
        }
        tb.totals_fns[col_i] = fn_name.to_string();
    }
    sh.tables_dirty = true;
    sh.bump_display_style_revision();
    Ok((actual_name, rect_union(initial.range, t.range)))
}

fn apply_convert_to_range_on_draft(
    draft: &mut Workbook,
    sheet: usize,
    table_name: &str,
) -> Result<(String, (u32, u32, u32, u32)), TablePatchError> {
    let sh_check = draft
        .sheets
        .get(sheet)
        .ok_or(TablePatchError::InvalidSheet)?;
    if let Some(p) = sh_check.protection.as_ref().filter(|p| p.sheet)
        && !p.can(ProtOp::FormatCells)
    {
        return Err(TablePatchError::ProtectedSheet(
            "工作表已受保护，不允许将表格转换为普通区域",
        ));
    }
    let t = sh_check
        .tables
        .iter()
        .find(|t| t.name.eq_ignore_ascii_case(table_name) || t.display.eq_ignore_ascii_case(table_name))
        .cloned()
        .ok_or(TablePatchError::InvalidTable("没有可转换的表格"))?;
    let actual_name = t.name.clone();
    let range = t.range;
    if !crate::table::convert_table_to_range(draft, &actual_name) {
        return Err(TablePatchError::InvalidTable("没有可转换的表格"));
    }
    Ok((actual_name, range))
}

fn apply_rename_column_on_draft(
    draft: &mut Workbook,
    sheet: usize,
    table_name: &str,
    col_index: usize,
    new_name: &str,
    header_style: Option<&CellStyle>,
) -> Result<(String, (u32, u32, u32, u32)), TablePatchError> {
    if new_name.trim().is_empty() || !valid_excel_label(new_name) {
        return Err(TablePatchError::DuplicateColumn);
    }
    if let Some(st) = header_style
        && !valid_style(st)
    {
        return Err(TablePatchError::InvalidTable("标题单元格样式无效"));
    }
    let t = draft
        .sheets
        .get(sheet)
        .ok_or(TablePatchError::InvalidSheet)?
        .tables
        .iter()
        .find(|t| t.name.eq_ignore_ascii_case(table_name) || t.display.eq_ignore_ascii_case(table_name))
        .cloned()
        .ok_or(TablePatchError::InvalidTable("未找到目标表格"))?;
    if !t.header_row {
        return Err(TablePatchError::InvalidTable("当前表格未启用标题行"));
    }
    let Some(old_col) = t.columns.get(col_index).cloned() else {
        return Err(TablePatchError::InvalidRange("表格列索引越界"));
    };
    let header_row = t.range.0;
    let header_col = t.range.1.saturating_add(col_index as u32);
    if header_col > t.range.3 {
        return Err(TablePatchError::InvalidRange("表格列索引越界"));
    }
    if t.columns
        .iter()
        .enumerate()
        .any(|(j, c)| j != col_index && same_col_name(c, new_name))
    {
        return Err(TablePatchError::DuplicateColumn);
    }
    if cell_is_locked(draft, &draft.sheets[sheet], header_row, header_col) {
        return Err(TablePatchError::LockedCell);
    }
    if let Some(st) = header_style {
        if let Some(p) = draft.sheets[sheet].protection.as_ref().filter(|p| p.sheet)
            && !p.can(ProtOp::FormatCells)
        {
            return Err(TablePatchError::ProtectedSheet(
                "工作表已受保护，不允许设置单元格格式",
            ));
        }
        let sid = draft.styles.intern(st.clone());
        draft.sheets[sheet].set_style(header_row, header_col, sid);
    }
    if old_col == new_name {
        let cur = draft.sheets[sheet]
            .get(header_row, header_col)
            .map(|c| c.into_owned())
            .unwrap_or_default();
        let target = Cell {
            value: Value::Text(new_name.into()),
            formula: None,
        };
        if !cur.same_input(&target) || draft.sheets[sheet].rich.contains_key(&(header_row, header_col)) {
            draft.sheets[sheet].set(header_row, header_col, target);
        }
    } else if !crate::table::rename_table_column(draft, &t.name, &old_col, new_name) {
        return Err(TablePatchError::DuplicateColumn);
    }
    Ok((t.name, t.range))
}

impl TablePatch {
    /// Prepare a portable, CAS-checked [`TablePatch`] from a [`TableIntent`] without
    /// mutating `wb`.
    pub fn prepare(wb: &Workbook, intent: &TableIntent) -> Result<Self, TablePatchError> {
        if let TableIntent::ApplyRoomPatch { patch, .. } = intent {
            return Ok((**patch).clone());
        }
        let mut draft = wb.clone();
        let (table_op, table_sheet, table_name, affected_range) = match intent {
            TableIntent::MakeTable {
                sheet,
                range,
                style_name,
                paint_cells,
            } => {
                let (name, rect) = apply_make_table_on_draft(
                    &mut draft,
                    *sheet,
                    *range,
                    style_name.as_deref(),
                    *paint_cells,
                )?;
                (TablePatchOp::MakeTable, *sheet, name, rect)
            }
            TableIntent::ApplyTheme {
                sheet,
                table_name,
                range,
                style_name,
            } => {
                if style_name.is_empty() || style_name.len() > MAX_SHORT_TEXT {
                    return Err(TablePatchError::InvalidTable("表格样式名无效"));
                }
                if let Some(existing_name) = table_name.as_deref() {
                    let sh_check = draft
                        .sheets
                        .get(*sheet)
                        .ok_or(TablePatchError::InvalidSheet)?;
                    if let Some(p) = sh_check.protection.as_ref().filter(|p| p.sheet)
                        && !p.can(ProtOp::FormatCells)
                    {
                        return Err(TablePatchError::ProtectedSheet(
                            "工作表已受保护，不允许套用表格样式",
                        ));
                    }
                    let t = sh_check
                        .tables
                        .iter()
                        .find(|t| t.name.eq_ignore_ascii_case(existing_name))
                        .cloned()
                        .ok_or(TablePatchError::InvalidTable("未找到目标表格"))?;
                    let actual_name = t.name.clone();
                    if let Some(tb) = draft.sheets[*sheet]
                        .tables
                        .iter_mut()
                        .find(|x| x.name == actual_name)
                    {
                        tb.style_name = style_name.clone();
                    }
                    draft.sheets[*sheet].tables_dirty = true;
                    draft.sheets[*sheet].bump_display_style_revision();
                    paint_table_theme_cells(
                        &mut draft,
                        *sheet,
                        t.range,
                        style_name,
                        t.header_row,
                        t.totals_row,
                    )?;
                    (TablePatchOp::ApplyTheme, *sheet, actual_name, t.range)
                } else {
                    let (name, rect) = apply_make_table_on_draft(
                        &mut draft,
                        *sheet,
                        *range,
                        Some(style_name.as_str()),
                        true,
                    )?;
                    (TablePatchOp::ApplyTheme, *sheet, name, rect)
                }
            }
            TableIntent::ToggleTotalsRow { sheet, table_name } => {
                let (name, rect) = apply_toggle_totals_on_draft(&mut draft, *sheet, table_name)?;
                (TablePatchOp::ToggleTotalsRow, *sheet, name, rect)
            }
            TableIntent::SetTotalsFn {
                sheet,
                table_name,
                col,
                fn_name,
            } => {
                let (name, rect) =
                    apply_set_totals_fn_on_draft(&mut draft, *sheet, table_name, *col, fn_name)?;
                (TablePatchOp::SetTotalsFn, *sheet, name, rect)
            }
            TableIntent::ConvertToRange { sheet, table_name } => {
                let (name, rect) = apply_convert_to_range_on_draft(&mut draft, *sheet, table_name)?;
                (TablePatchOp::ConvertToRange, *sheet, name, rect)
            }
            TableIntent::RenameColumn {
                sheet,
                table_name,
                col_index,
                new_name,
                header_style,
            } => {
                let (name, rect) = apply_rename_column_on_draft(
                    &mut draft,
                    *sheet,
                    table_name,
                    *col_index,
                    new_name,
                    header_style.as_ref(),
                )?;
                (TablePatchOp::RenameColumn, *sheet, name, rect)
            }
            TableIntent::ApplyRoomPatch { .. } => unreachable!(),
        };

        if draft.styles.allocation_failures() != wb.styles.allocation_failures() {
            return Err(TablePatchError::InvalidTable("样式数量已达上限，表格未更改"));
        }
        let patch = Self::between(
            wb,
            &draft,
            table_op,
            table_sheet,
            table_name,
            affected_range,
            intent.default_label(),
        )?;
        patch.check_protection_and_conflicts_err(wb, true)?;
        Ok(patch)
    }

    fn between(
        before: &Workbook,
        after: &Workbook,
        table_op: TablePatchOp,
        table_sheet: usize,
        table_name: String,
        affected_range: (u32, u32, u32, u32),
        label: String,
    ) -> Result<Self, TablePatchError> {
        let mut ref_sheets: BTreeSet<usize> = BTreeSet::new();
        ref_sheets.insert(table_sheet);

        let mut sheet_tables: Vec<TableSheetState> = Vec::new();
        let mut style_palette = ShiftStylePaletteBuilder::new();
        let mut cells: Vec<ShiftCell> = Vec::new();
        let mut rich: Vec<TableRichDelta> = Vec::new();
        let mut names: Vec<NameChange> = Vec::new();
        let mut cf: Vec<RuleChange<crate::cf::CfBlock>> = Vec::new();
        let mut dv: Vec<RuleChange<crate::dv::DataValidation>> = Vec::new();
        let mut charts: Vec<ChartRefChange> = Vec::new();
        let mut pivot_sources: Vec<TablePivotSourceChange> = Vec::new();
        for (index, (old, new)) in before.pivots.iter().zip(&after.pivots).enumerate() {
            if old.source_name != new.source_name {
                pivot_sources.push(TablePivotSourceChange {
                    index,
                    pivot_name: old.name.clone(),
                    before: old.source_name.clone(),
                    after: new.source_name.clone(),
                    ranges: (old.spec.source != new.spec.source)
                        .then_some([old.spec.source, new.spec.source]),
                });
            }
        }

        {
            let mut name_counts: std::collections::HashMap<(Option<usize>, &str), usize> =
                std::collections::HashMap::with_capacity(before.names.len());
            for (name, scope, _) in &before.names {
                *name_counts.entry((*scope, name.as_str())).or_insert(0) += 1;
            }
            for ((name, scope, old), (_, _, new)) in before.names.iter().zip(&after.names) {
                if shared_name(name) && old != new {
                    if name_counts.get(&(*scope, name.as_str())).copied().unwrap_or(0) != 1 {
                        return Err(TablePatchError::InvalidTable("重复定义名称无法安全协作重写"));
                    }
                    if let Some(si) = *scope {
                        ref_sheets.insert(si);
                    }
                    names.push(NameChange {
                        name: name.clone(),
                        scope: *scope,
                        before: old.clone(),
                        after: new.clone(),
                    });
                }
            }
        }

        for (si, (a, b)) in before.sheets.iter().zip(&after.sheets).enumerate() {
            if a.tables != b.tables || si == table_sheet {
                if a.tables != b.tables {
                    ref_sheets.insert(si);
                    sheet_tables.push(TableSheetState {
                        sheet: si,
                        before_tables: a.tables.clone(),
                        after_tables: b.tables.clone(),
                    });
                }
            }
            for (index, (old, new)) in a.cf.blocks.iter().zip(&b.cf.blocks).enumerate() {
                if old != new {
                    ref_sheets.insert(si);
                    cf.push(RuleChange {
                        sheet: si,
                        index,
                        before: old.clone(),
                        after: new.clone(),
                    });
                }
            }
            for (index, (old, new)) in a.dv.iter().zip(&b.dv).enumerate() {
                if old != new {
                    ref_sheets.insert(si);
                    dv.push(RuleChange {
                        sheet: si,
                        index,
                        before: old.clone(),
                        after: new.clone(),
                    });
                }
            }
            for (index, (old, new)) in a.charts.iter().zip(b.charts.iter()).enumerate() {
                let before_snap = ChartRefsSnapshot::read(old);
                let after_snap = ChartRefsSnapshot::read(new);
                if before_snap != after_snap {
                    ref_sheets.insert(si);
                    charts.push(ChartRefChange {
                        sheet: si,
                        index,
                        before: before_snap,
                        after: after_snap,
                    });
                }
            }
            let mut touched = CellJournal::default();
            if a.cells().version != b.cells().version {
                a.cells().diff_into_journal(b.cells(), &mut touched);
            }
            if a.styles.version != b.styles.version {
                a.styles.diff_into_journal(&b.styles, &mut touched);
            }
            let mut rich_keys: BTreeSet<(u32, u32)> = BTreeSet::new();
            if a.rich != b.rich {
                for &(r, c) in a.rich.keys().chain(b.rich.keys()) {
                    if a.rich.get(&(r, c)) != b.rich.get(&(r, c)) {
                        touched.insert(CellRef::new(r, c));
                        rich_keys.insert((r, c));
                    }
                }
            }
            if !touched.is_empty() {
                let mut coords: Vec<CellRef> = touched.iter().collect();
                coords.sort_unstable();
                for key in coords {
                    if let Some(sc) = ShiftCell::capture_authored_between_paletted(
                        before,
                        after,
                        si,
                        key.row,
                        key.col,
                        &mut style_palette,
                    ) {
                        ref_sheets.insert(si);
                        cells.push(sc);
                        if cells.len() > MAX_TABLE_PATCH_CELLS {
                            return Err(TablePatchError::TooManyCells);
                        }
                    } else if rich_keys.contains(&(key.row, key.col))
                        && let Some(anchor) = ShiftCell::anchor_authored_paletted(
                            before,
                            si,
                            key.row,
                            key.col,
                            &mut style_palette,
                        )
                    {
                        // Rich-only change still needs an anchor ShiftCell so wire validation
                        // binds runs to exact authored input and CAS checks the cell.
                        ref_sheets.insert(si);
                        cells.push(anchor);
                        if cells.len() > MAX_TABLE_PATCH_CELLS {
                            return Err(TablePatchError::TooManyCells);
                        }
                    }
                }
                for (r, c) in rich_keys {
                    if cells
                        .binary_search_by_key(&(si, r, c), |x| (x.sheet, x.row, x.col))
                        .is_ok()
                    {
                        rich.push(TableRichDelta {
                            sheet: si,
                            row: r,
                            col: c,
                            before: a.rich.get(&(r, c)).cloned(),
                            after: b.rich.get(&(r, c)).cloned(),
                        });
                    }
                }
            }
        }

        // Always keep `table_sheet` first in `sheet_tables` when present; include an anchor entry
        // even for style-only `ApplyTheme` where `tb.style_name` happened to stay identical so
        // `matches` still CAS-checks the target table's existence/range.
        if !sheet_tables.iter().any(|s| s.sheet == table_sheet) {
            let a = &before.sheets[table_sheet];
            let b = &after.sheets[table_sheet];
            sheet_tables.insert(
                0,
                TableSheetState {
                    sheet: table_sheet,
                    before_tables: a.tables.clone(),
                    after_tables: b.tables.clone(),
                },
            );
        } else if sheet_tables[0].sheet != table_sheet
            && let Some(pos) = sheet_tables.iter().position(|s| s.sheet == table_sheet)
        {
            sheet_tables.swap(0, pos);
        }

        let before_filter = before.sheets[table_sheet]
            .filter
            .as_ref()
            .map(OverlayFilter::capture);
        let after_filter = after.sheets[table_sheet]
            .filter
            .as_ref()
            .map(OverlayFilter::capture);
        let table_filter_changed = before.sheets[table_sheet].tables.len()
            != after.sheets[table_sheet].tables.len()
            || before.sheets[table_sheet]
                .tables
                .iter()
                .zip(&after.sheets[table_sheet].tables)
                .any(|(x, y)| x.filter != y.filter || x.filter_range() != y.filter_range());
        let filter_changed = before_filter != after_filter || table_filter_changed;

        let sheet_names: Vec<(usize, String)> = ref_sheets
            .into_iter()
            .map(|si| (si, before.sheets[si].name.clone()))
            .collect();

        let palette = style_palette.finish(&mut cells);
        let patch = Self {
            table_op,
            table_sheet,
            sheet_names,
            sheet_tables,
            before_filter,
            after_filter,
            filter_changed,
            style_palette: palette,
            cells,
            rich,
            names,
            cf,
            dv,
            charts,
            pivot_sources,
            table_name,
            affected_range,
            label,
        };
        if patch.is_empty() {
            return Err(TablePatchError::NoChange);
        }
        if !patch.wire_valid() {
            return Err(TablePatchError::InvalidTable("表格协同事务载荷校验失败"));
        }
        Ok(patch)
    }

    /// True if this patch appends a brand-new table to `table_sheet` (`MakeTable` or
    /// `ApplyTheme` creating a table on a non-table selection).
    pub fn is_table_creation(&self) -> bool {
        matches!(self.table_op, TablePatchOp::MakeTable | TablePatchOp::ApplyTheme)
            && self.sheet_tables.len() == 1
            && self.sheet_tables[0].sheet == self.table_sheet
            && self.sheet_tables[0].before_tables.len() + 1
                == self.sheet_tables[0].after_tables.len()
    }

    pub fn cells(&self) -> &[ShiftCell] {
        &self.cells
    }

    pub fn cell_op_count_for_phase(&self, _forward: bool) -> usize {
        self.cells.len()
    }

    pub fn target_sheet(&self) -> usize {
        self.table_sheet
    }

    pub fn referenced_sheets(&self) -> Vec<usize> {
        let mut sheets: Vec<usize> = self.sheet_names.iter().map(|(i, _)| *i).collect();
        if !sheets.contains(&self.table_sheet) {
            sheets.push(self.table_sheet);
        }
        sheets.sort_unstable();
        sheets.dedup();
        sheets
    }

    /// Sheets whose `Sheet::tables` vector is mutated by this patch (used for `synced_tables`).
    pub fn table_sheets(&self) -> Vec<usize> {
        let mut out: Vec<usize> = self.sheet_tables.iter().map(|s| s.sheet).collect();
        out.sort_unstable();
        out.dedup();
        out
    }

    pub fn label(&self) -> &str {
        if self.label.is_empty() {
            self.table_op.default_label()
        } else {
            &self.label
        }
    }

    pub fn is_empty(&self) -> bool {
        self.cells.is_empty()
            && self.rich.is_empty()
            && self.names.is_empty()
            && self.cf.is_empty()
            && self.dv.is_empty()
            && self.charts.is_empty()
            && self.pivot_sources.is_empty()
            && !self.filter_changed
            && self
                .sheet_tables
                .iter()
                .all(|s| s.before_tables == s.after_tables)
    }

    /// Whether applying this patch requires full formula recalculation.
    pub fn needs_recalc(&self) -> bool {
        match self.table_op {
            TablePatchOp::ApplyTheme => {
                self.is_table_creation()
                    || self.filter_changed
                    || self.cells.iter().any(ShiftCell::changes_input)
            }
            TablePatchOp::MakeTable
            | TablePatchOp::ToggleTotalsRow
            | TablePatchOp::SetTotalsFn
            | TablePatchOp::ConvertToRange
            | TablePatchOp::RenameColumn => true,
        }
    }

    pub fn wire_valid(&self) -> bool {
        if self.is_empty()
            || self.table_sheet >= MAX_SHEET_INDEX
            || !valid_sheet_name_table(&self.sheet_names)
            || !self.sheet_names.iter().any(|(i, _)| *i == self.table_sheet)
            || !valid_rect(&self.affected_range)
            || self.table_name.is_empty()
            || !valid_excel_label(&self.table_name)
            || self.label.len() > MAX_SHORT_TEXT
            || self.sheet_tables.is_empty()
            || self.sheet_tables.len() > MAX_TABLE_PATCH_SHEETS
            || self.cells.len() > MAX_TABLE_PATCH_CELLS
            || self.rich.len() > 1_024
        {
            return false;
        }
        let known_sheets: HashSet<usize> = self.sheet_names.iter().map(|(i, _)| *i).collect();
        let mut seen_table_sheets = HashSet::with_capacity(self.sheet_tables.len());
        for st in &self.sheet_tables {
            if !known_sheets.contains(&st.sheet)
                || !seen_table_sheets.insert(st.sheet)
                || st.before_tables.len() > MAX_TABLES_PER_SHEET
                || st.after_tables.len() > MAX_TABLES_PER_SHEET
            {
                return false;
            }
            if !st
                .before_tables
                .iter()
                .chain(&st.after_tables)
                .all(valid_table)
            {
                return false;
            }
        }
        if !seen_table_sheets.contains(&self.table_sheet) {
            return false;
        }
        if !self
            .before_filter
            .as_ref()
            .is_none_or(OverlayFilter::valid_for_sheet)
            || !self
                .after_filter
                .as_ref()
                .is_none_or(OverlayFilter::valid_for_sheet)
        {
            return false;
        }
        if !self
            .cells
            .windows(2)
            .all(|w| (w[0].sheet, w[0].row, w[0].col) < (w[1].sheet, w[1].row, w[1].col))
        {
            return false;
        }
        if !valid_style_palette(&self.style_palette) {
            return false;
        }
        if !self.cells.iter().all(|c| {
            known_sheets.contains(&c.sheet)
                && valid_cell_with_palette(c, &self.style_palette, false)
        }) {
            return false;
        }
        if !self
            .rich
            .windows(2)
            .all(|w| (w[0].sheet, w[0].row, w[0].col) < (w[1].sheet, w[1].row, w[1].col))
        {
            return false;
        }
        for rd in &self.rich {
            if !known_sheets.contains(&rd.sheet) || !valid_point(rd.row, rd.col) {
                return false;
            }
            let Ok(idx) = self
                .cells
                .binary_search_by_key(&(rd.sheet, rd.row, rd.col), |c| (c.sheet, c.row, c.col))
            else {
                return false;
            };
            let cell = &self.cells[idx];
            if !runs_match_value(rd.before.as_ref(), &cell.before)
                || !runs_match_value(rd.after.as_ref(), &cell.after)
            {
                return false;
            }
        }
        if self.names.len() > 4_096
            || self.cf.len() > 4_096
            || self.dv.len() > 4_096
            || self.charts.len() > 4_096
            || self.pivot_sources.len() > 4_096
        {
            return false;
        }
        let mut seen_names = HashSet::with_capacity(self.names.len());
        for n in &self.names {
            if !valid_defined_name(&n.name, n.scope)
                || n.scope.is_some_and(|si| !known_sheets.contains(&si))
                || n.before == n.after
                || !valid_name_formula(&n.before)
                || !valid_name_formula(&n.after)
                || !seen_names.insert((n.scope, n.name.to_lowercase()))
            {
                return false;
            }
        }
        let mut seen_cf = HashSet::with_capacity(self.cf.len());
        for c in &self.cf {
            if !known_sheets.contains(&c.sheet)
                || c.before == c.after
                || !c
                    .before
                    .ranges
                    .iter()
                    .chain(&c.after.ranges)
                    .all(valid_rect)
                || !seen_cf.insert((c.sheet, c.index))
            {
                return false;
            }
        }
        let mut seen_dv = HashSet::with_capacity(self.dv.len());
        for d in &self.dv {
            if !known_sheets.contains(&d.sheet)
                || d.before == d.after
                || !d
                    .before
                    .ranges
                    .iter()
                    .chain(&d.after.ranges)
                    .all(valid_rect)
                || !seen_dv.insert((d.sheet, d.index))
            {
                return false;
            }
        }
        let mut seen_charts = HashSet::with_capacity(self.charts.len());
        for c in &self.charts {
            if !known_sheets.contains(&c.sheet)
                || c.before == c.after
                || c.before.part != c.after.part
                || c.before.series.len() != c.after.series.len()
                || !c.before.valid()
                || !c.after.valid()
                || !seen_charts.insert((c.sheet, c.index))
            {
                return false;
            }
        }
        let mut seen_pivots = HashSet::with_capacity(self.pivot_sources.len());
        for p in &self.pivot_sources {
            if p.pivot_name.is_empty()
                || p.pivot_name.len() > MAX_SHORT_TEXT
                || p.before == p.after
                || p.before
                    .as_deref()
                    .is_some_and(|s| s.is_empty() || s.len() > MAX_SHORT_TEXT)
                || p.after
                    .as_deref()
                    .is_some_and(|s| s.is_empty() || s.len() > MAX_SHORT_TEXT)
                || !seen_pivots.insert(p.index)
            {
                return false;
            }
        }
        true
    }

    pub fn can_install(&self, wb: &Workbook) -> bool {
        self.wire_valid()
            && self
                .sheet_names
                .iter()
                .all(|(i, name)| wb.sheets.get(*i).is_some_and(|s| s.name == *name))
            && self.cf.iter().all(|c| {
                wb.sheets
                    .get(c.sheet)
                    .and_then(|s| s.cf.blocks.get(c.index))
                    .is_some()
            })
            && self.dv.iter().all(|d| {
                wb.sheets
                    .get(d.sheet)
                    .and_then(|s| s.dv.get(d.index))
                    .is_some()
            })
            && self.charts.iter().all(|c| {
                wb.sheets
                    .get(c.sheet)
                    .and_then(|s| s.charts.get(c.index))
                    .is_some_and(|ch| {
                        ch.part == c.before.part && ch.series.len() == c.before.series.len()
                    })
            })
            && self.pivot_sources.iter().all(|p| {
                wb.pivots
                    .get(p.index)
                    .is_some_and(|pv| pv.name == p.pivot_name)
                    && p.ranges.iter().flatten().all(|r| {
                        r.0 <= r.2 && r.1 <= r.3
                            && r.2 < crate::sync::MAX_ROWS && r.3 < crate::sync::MAX_COLS
                    })
            })
    }

    /// Host/client lock conflict predicate covering both the affected table footprint
    /// on `table_sheet` and every modified cell across all sheets.
    pub fn conflicts_cell_lock(&self, sheet: usize, row: u32, col: u32, _forward: bool) -> bool {
        if sheet == self.table_sheet && point_in_rect(row, col, self.affected_range) {
            return true;
        }
        self.cells
            .iter()
            .any(|c| c.sheet == sheet && c.row == row && c.col == col)
    }

    /// Host/client protection, overlap, and workbook-wide table-name uniqueness checks.
    pub fn check_protection_and_conflicts(
        &self,
        wb: &Workbook,
        forward: bool,
    ) -> Result<(), String> {
        self.check_protection_and_conflicts_err(wb, forward)
            .map_err(|e| e.message())
    }

    fn check_protection_and_conflicts_err(
        &self,
        wb: &Workbook,
        forward: bool,
    ) -> Result<(), TablePatchError> {
        if !self.can_install(wb) {
            return Err(TablePatchError::InvalidTable("目标工作表已变更，请重新操作"));
        }
        // 1. Cell-level protection across ALL sheets (including cross-sheet formula rewrites!).
        for c in &self.cells {
            let sh = &wb.sheets[c.sheet];
            if let Some(prot) = sh.protection.as_ref().filter(|p| p.sheet) {
                if c.changes_input() && cell_is_locked(wb, sh, c.row, c.col) {
                    return Err(TablePatchError::LockedCell);
                }
                if c.changes_style() && !prot.can(ProtOp::FormatCells) {
                    return Err(TablePatchError::ProtectedSheet(
                        "工作表已受保护，不允许设置单元格格式",
                    ));
                }
            }
        }
        // 2. Sheet-level table-structure protection on `table_sheet`.
        let primary_sh = &wb.sheets[self.table_sheet];
        if let Some(prot) = primary_sh.protection.as_ref().filter(|p| p.sheet) {
            match self.table_op {
                TablePatchOp::MakeTable
                | TablePatchOp::ApplyTheme
                | TablePatchOp::ConvertToRange => {
                    if !prot.can(ProtOp::FormatCells) {
                        return Err(TablePatchError::ProtectedSheet(
                            "工作表已受保护，不允许修改表格或套用表格样式",
                        ));
                    }
                }
                TablePatchOp::ToggleTotalsRow
                | TablePatchOp::SetTotalsFn
                | TablePatchOp::RenameColumn => {
                    if self.cells.is_empty() && !prot.can(ProtOp::FormatCells) {
                        return Err(TablePatchError::ProtectedSheet(
                            "工作表已受保护，不允许修改表格",
                        ));
                    }
                }
            }
        }
        // 3. Structural overlap & workbook-wide table-name uniqueness for added/expanded tables.
        let primary_state = self
            .sheet_tables
            .iter()
            .find(|s| s.sheet == self.table_sheet)
            .ok_or(TablePatchError::InvalidTable("表格协同载荷缺少目标表状态"))?;
        let (expected_tables, target_tables) = if forward {
            (&primary_state.before_tables, &primary_state.after_tables)
        } else {
            (&primary_state.after_tables, &primary_state.before_tables)
        };
        let expected_names: HashSet<String> = expected_tables
            .iter()
            .map(|t| t.name.to_ascii_lowercase())
            .collect();
        for tb in target_tables {
            if !expected_names.contains(&tb.name.to_ascii_lowercase()) {
                // Newly added table (MakeTable forward, ApplyTheme-create forward, or ConvertToRange undo).
                if workbook_has_table_name(wb, &tb.name, None) {
                    return Err(TablePatchError::Overlap("工作簿中已存在同名表格"));
                }
                check_rect_conflicts(wb, self.table_sheet, tb.range, None, true)?;
            } else if let Some(prev) = expected_tables
                .iter()
                .find(|p| p.name.eq_ignore_ascii_case(&tb.name))
                && tb.range.2 > prev.range.2
            {
                // Table grew downward (e.g., totals row added or undo of removing totals row).
                let added_rect = (prev.range.2 + 1, tb.range.1, tb.range.2, tb.range.3);
                check_rect_conflicts(wb, self.table_sheet, added_rect, Some(&tb.name), false)?;
            }
        }
        Ok(())
    }

    fn creation_headers_match(&self, wb: &Workbook) -> bool {
        if !self.is_table_creation() {
            return true;
        }
        let Some(tb) = self
            .sheet_tables
            .first()
            .and_then(|st| st.after_tables.last())
        else {
            return false;
        };
        if !tb.header_row {
            return true;
        }
        let (r1, c1, _, c2) = tb.range;
        let width = (c2 - c1 + 1) as usize;
        if tb.columns.len() != width {
            return false;
        }
        for (i, expected_col) in tb.columns.iter().enumerate() {
            let col = c1 + i as u32;
            // Header cells rewritten/styled by this patch are already CAS-checked in `self.cells`.
            if self
                .cells
                .binary_search_by_key(&(self.table_sheet, r1, col), |c| (c.sheet, c.row, c.col))
                .is_ok()
            {
                continue;
            }
            if wb.display_cell(self.table_sheet, r1, col) != *expected_col {
                return false;
            }
        }
        true
    }

    /// Strict CAS match against `wb` for forward (`true`) or undo (`false`).
    ///
    /// Ignores live filter criteria differences on surviving tables whose `filter_range()`
    /// is unchanged across the transition (matching `MetaEdit::tables` replay so editing a
    /// sibling table's filter never blocks Undo/Redo of another table's creation or style).
    pub fn matches(&self, wb: &Workbook, forward: bool) -> bool {
        if !self.can_install(wb) {
            return false;
        }
        let expected_filter = if forward {
            self.before_filter.as_ref()
        } else {
            self.after_filter.as_ref()
        };
        let live_filter = wb.sheets[self.table_sheet]
            .filter
            .as_ref()
            .map(OverlayFilter::capture);
        for st in &self.sheet_tables {
            let (expected, target) = if forward {
                (&st.before_tables, &st.after_tables)
            } else {
                (&st.after_tables, &st.before_tables)
            };
            let live_tables = &wb.sheets[st.sheet].tables;
            if live_tables.len() != expected.len() {
                return false;
            }
            for (live_tb, exp_tb) in live_tables.iter().zip(expected) {
                if !table_eq_ignoring_filter(live_tb, exp_tb) {
                    return false;
                }
                let surviving = exp_tb.filter_range().is_some()
                    && target
                        .iter()
                        .any(|t| t.name == exp_tb.name && t.filter_range() == exp_tb.filter_range());
                if !surviving {
                    let filter_matches = if st.sheet == self.table_sheet {
                        effective_table_filter(live_tables, live_filter.as_ref(), live_tb)
                            == effective_table_filter(expected, expected_filter, exp_tb)
                    } else {
                        live_tb.filter == exp_tb.filter
                    };
                    if !filter_matches {
                        return false;
                    }
                }
            }
            if st.sheet == self.table_sheet
                && ordinary_filter_of(live_tables, live_filter.as_ref())
                    != ordinary_filter_of(expected, expected_filter)
            {
                return false;
            }
        }
        if !self
            .cells
            .iter()
            .all(|c| c.matches_workbook_with_palette(wb, forward, &self.style_palette))
        {
            return false;
        }
        if forward && !self.creation_headers_match(wb) {
            return false;
        }
        for rd in &self.rich {
            let expected = if forward {
                rd.before.as_ref()
            } else {
                rd.after.as_ref()
            };
            if wb.sheets[rd.sheet].rich.get(&(rd.row, rd.col)) != expected {
                return false;
            }
        }
        for n in &self.names {
            let expected = if forward { &n.before } else { &n.after };
            let mut found = wb
                .names
                .iter()
                .filter(|(name, scope, _)| *name == n.name && *scope == n.scope);
            let Some((_, _, text)) = found.next() else {
                return false;
            };
            if found.next().is_some() || text != expected {
                return false;
            }
        }
        for c in &self.cf {
            let expected = if forward { &c.before } else { &c.after };
            if wb.sheets[c.sheet].cf.blocks.get(c.index) != Some(expected) {
                return false;
            }
        }
        for d in &self.dv {
            let expected = if forward { &d.before } else { &d.after };
            if wb.sheets[d.sheet].dv.get(d.index) != Some(expected) {
                return false;
            }
        }
        for c in &self.charts {
            let expected = if forward { &c.before } else { &c.after };
            if !wb.sheets[c.sheet]
                .charts
                .get(c.index)
                .is_some_and(|ch| expected.matches_chart(ch))
            {
                return false;
            }
        }
        for p in &self.pivot_sources {
            let expected = if forward { &p.before } else { &p.after };
            if wb.pivots.get(p.index).map(|pv| &pv.source_name) != Some(expected) {
                return false;
            }
        }
        !self.has_late_column_reference(wb, forward)
    }

    /// A renamed column takes only the recorded formulas with it. One written later that uses the
    /// current name would lose its column.
    fn has_late_column_reference(&self, wb: &Workbook, forward: bool) -> bool {
        if self.table_op != TablePatchOp::RenameColumn {
            return false;
        }
        let Some(state) = self.sheet_tables.iter().find(|s| s.sheet == self.table_sheet) else {
            return false;
        };
        let (from, to) = if forward {
            (&state.before_tables, &state.after_tables)
        } else {
            (&state.after_tables, &state.before_tables)
        };
        let renamed = from.iter().find(|t| t.name == self.table_name).and_then(|t| {
            let target = to.iter().find(|n| n.name == t.name)?;
            t.columns.iter().zip(&target.columns).find(|(a, b)| a != b)
        });
        let Some((old, new)) = renamed else {
            return false; // only the header cell was restyled
        };
        let mut draft = wb.clone();
        if !crate::table::rename_table_column(&mut draft, &self.table_name, old, new) {
            return true;
        }
        let listed: HashSet<(usize, u32, u32)> =
            self.cells.iter().map(|c| (c.sheet, c.row, c.col)).collect();
        if wb.names.iter().zip(&draft.names).any(|(a, b)| {
            a != b && !self.names.iter().any(|n| n.name == a.0 && n.scope == a.1)
        }) {
            return true;
        }
        wb.sheets.iter().zip(&draft.sheets).enumerate().any(|(si, (now, next))| {
            now.cf.blocks.iter().zip(&next.cf.blocks).enumerate().any(|(i, (a, b))| {
                a != b && !self.cf.iter().any(|c| (c.sheet, c.index) == (si, i))
            }) || now.dv.iter().zip(&next.dv).enumerate().any(|(i, (a, b))| {
                a != b && !self.dv.iter().any(|c| (c.sheet, c.index) == (si, i))
            }) || now.charts.iter().zip(&next.charts).enumerate().any(|(i, (a, b))| {
                !self.charts.iter().any(|c| (c.sheet, c.index) == (si, i))
                    && crate::charts::ChartFormula::fields(a)
                        .into_iter()
                        .any(|field| field.get(a) != field.get(b))
            }) || (now.tables.iter().zip(&next.tables).any(|(a, b)| !table_eq_ignoring_filter(a, b))
                && !self.sheet_tables.iter().any(|s| s.sheet == si))
                || now.formula_cells().any(|(at, view)| {
                    view.formula_ref().is_some_and(|formula| {
                        let text = formula.as_cow();
                        text.contains('[')
                            && !listed.contains(&(si, at.row, at.col))
                            && next
                                .formula_ref_of(at.row, at.col)
                                .is_none_or(|f| f.as_cow() != text)
                    })
                })
        })
    }

    pub fn matches_replica(&self, wb: &Workbook, forward: bool) -> bool {
        self.matches(wb, forward)
    }

    /// Host-side canonicalization for forward requests.
    ///
    /// For concurrent non-overlapping table creations (`MakeTable` or `ApplyTheme` creating
    /// a new table), rebases cleanly onto the host's live `tables` / `filter` and allocates
    /// the next workbook-unique `Table{n}` name so simultaneous host + guest creates never collide.
    pub fn canonical_forward(&self, wb: &Workbook) -> Option<Self> {
        if !self.can_install(wb) {
            return None;
        }
        if self.matches(wb, true) && self.check_protection_and_conflicts(wb, true).is_ok() {
            return Some(self.clone());
        }
        if !self.is_table_creation() {
            return None;
        }
        // Rebase table creation onto live host state (unique Table{n} + separated table filters).
        if !self.cells.iter().all(|c| c.matches_workbook(wb, true))
            || !self.creation_headers_match(wb)
        {
            return None;
        }
        for rd in &self.rich {
            if wb.sheets[rd.sheet].rich.get(&(rd.row, rd.col)) != rd.before.as_ref() {
                return None;
            }
        }
        let proposed = self.sheet_tables[0].after_tables.last()?.clone();
        check_rect_conflicts(wb, self.table_sheet, proposed.range, None, true).ok()?;

        let chosen_name = if workbook_has_table_name(wb, &proposed.name, None) {
            next_unique_table_name(wb)
        } else {
            proposed.name.clone()
        };
        let mut rebased_tb = proposed;
        rebased_tb.name = chosen_name.clone();
        rebased_tb.display = chosen_name.clone();
        rebased_tb.filter = None;

        let live_sh = &wb.sheets[self.table_sheet];
        let before_tables = live_sh.tables.clone();
        let before_filter = live_sh.filter.as_ref().map(OverlayFilter::capture);

        let mut sim_sh = live_sh.clone();
        sim_sh.separate_table_filter();
        let range = rebased_tb.range;
        sim_sh.tables.push(rebased_tb);
        if sim_sh.filter_for_range(range).is_none() {
            sim_sh.set_table_filter(&chosen_name, range, Some(Filter::new(range.0, range.1, range.2, range.3)));
        }
        let after_tables = sim_sh.tables;
        let after_filter = sim_sh.filter.as_ref().map(OverlayFilter::capture);
        let filter_changed = before_filter != after_filter
            || before_tables.len() != after_tables.len()
            || before_tables
                .iter()
                .zip(&after_tables)
                .any(|(x, y)| x.filter != y.filter || x.filter_range() != y.filter_range());

        let rebased = Self {
            table_op: self.table_op,
            table_sheet: self.table_sheet,
            sheet_names: self.sheet_names.clone(),
            sheet_tables: vec![TableSheetState {
                sheet: self.table_sheet,
                before_tables,
                after_tables,
            }],
            before_filter,
            after_filter,
            filter_changed,
            style_palette: self.style_palette.clone(),
            cells: self.cells.clone(),
            rich: self.rich.clone(),
            names: self.names.clone(),
            cf: self.cf.clone(),
            dv: self.dv.clone(),
            charts: self.charts.clone(),
            pivot_sources: self.pivot_sources.clone(),
            table_name: chosen_name,
            affected_range: self.affected_range,
            label: self.label.clone(),
        };
        (rebased.wire_valid()
            && rebased.matches(wb, true)
            && rebased.check_protection_and_conflicts(wb, true).is_ok())
            .then_some(rebased)
    }

    pub fn apply(&self, wb: &mut Workbook, forward: bool) -> bool {
        self.matches(wb, forward)
            && self.check_protection_and_conflicts(wb, forward).is_ok()
            && self.apply_committed(wb, forward)
    }

    /// Unconditionally apply a validated / host-committed `TablePatch` to `wb`.
    pub fn apply_committed(&self, wb: &mut Workbook, forward: bool) -> bool {
        if !self.can_install(wb) {
            return false;
        }
        self.apply_committed_with_deltas(wb, forward, false).is_some()
    }

    /// Apply a validated / host-committed `TablePatch` and optionally collect exact
    /// [`CellDelta`] records for revision/audit logs.
    pub(crate) fn apply_committed_with_deltas(
        &self,
        wb: &mut Workbook,
        forward: bool,
        collect_deltas: bool,
    ) -> Option<Vec<CellDelta>> {
        if !self.can_install(wb) {
            return None;
        }
        // At most one allocation per affected cell. For a near-full table
        // replay on a draft first, including reverse and inline-style patches.
        let remaining = (u16::MAX as usize).saturating_sub(wb.styles.len());
        if self.cells.len() > remaining
            && self.cells.iter().filter(|c| c.changes_style_with_palette(&self.style_palette))
                .nth(remaining).is_some()
        {
            let mut draft = wb.clone();
            let deltas = self.apply_validated_table(&mut draft, forward, collect_deltas)?;
            if draft.styles.allocation_failures() != wb.styles.allocation_failures() {
                return None;
            }
            *wb = draft;
            return Some(deltas);
        }
        self.apply_validated_table(wb, forward, collect_deltas)
    }

    fn apply_validated_table(
        &self,
        wb: &mut Workbook,
        forward: bool,
        collect_deltas: bool,
    ) -> Option<Vec<CellDelta>> {
        let mut deltas = if collect_deltas {
            Vec::with_capacity(self.cells.len())
        } else {
            Vec::new()
        };
        let mut interned_palette = vec![None; self.style_palette.len()];
        for c in &self.cells {
            let prev_cell = if collect_deltas {
                wb.sheets[c.sheet]
                    .get(c.row, c.col)
                    .map(|v| v.into_owned())
                    .unwrap_or_default()
            } else {
                Cell::default()
            };
            let prev_sid = if collect_deltas {
                wb.sheets[c.sheet].style_of(c.row, c.col)
            } else {
                0
            };
            let target_val = if forward { &c.after } else { &c.before };
            let target_cell = target_val.to_cell();
            if c.changes_input() {
                let sh = &mut wb.sheets[c.sheet];
                if ShiftValue::read_authored(sh, c.row, c.col) != *target_val {
                    sh.apply_collab_cell(c.row, c.col, target_cell.clone());
                }
            }
            if c.changes_style_with_palette(&self.style_palette) {
                c.apply_style_with_palette(wb, forward, &self.style_palette, Some(&mut interned_palette));
            }
            if collect_deltas {
                let after_sid = wb.sheets[c.sheet].style_of(c.row, c.col);
                let after_cell = wb.sheets[c.sheet]
                    .get(c.row, c.col)
                    .map(|v| v.into_owned())
                    .unwrap_or_default();
                if !prev_cell.same_input(&after_cell) || prev_sid != after_sid {
                    deltas.push(CellDelta {
                        dynamic: None,
                        sheet: c.sheet,
                        row: c.row,
                        col: c.col,
                        before: prev_cell,
                        after: after_cell,
                        before_style: prev_sid,
                        after_style: after_sid,
                    });
                }
            }
        }
        // Apply rich-text deltas AFTER `Sheet::set` (which strips rich runs).
        for rd in &self.rich {
            let sh = &mut wb.sheets[rd.sheet];
            let target = if forward { &rd.after } else { &rd.before };
            match target {
                Some(runs) if !runs.is_empty() => {
                    sh.rich.insert((rd.row, rd.col), runs.clone());
                }
                _ => {
                    sh.rich.remove(&(rd.row, rd.col));
                }
            }
            sh.rich_dirty = true;
            sh.bump_display_style_revision();
        }
        // Capture live filter criteria for surviving tables (present in both before and after
        // with unchanged `filter_range()`) before replacing `sh.tables` / `sh.filter`, so a
        // sibling table's live filter is preserved across create/theme/totals undo & redo.
        let mut surviving_by_sheet: Vec<(usize, Vec<(String, (u32, u32, u32, u32), Option<Filter>)>)> =
            Vec::new();
        for st in &self.sheet_tables {
            let (expected_tables, target_tables) = if forward {
                (&st.before_tables, &st.after_tables)
            } else {
                (&st.after_tables, &st.before_tables)
            };
            let sh = &wb.sheets[st.sheet];
            let surviving: Vec<_> = target_tables
                .iter()
                .filter_map(|t| {
                    let range = t.filter_range()?;
                    if !expected_tables
                        .iter()
                        .any(|e| e.name == t.name && e.filter_range() == Some(range))
                    {
                        return None;
                    }
                    let old = sh
                        .tables
                        .iter()
                        .find(|old| old.name == t.name && old.filter_range() == Some(range))?;
                    Some((old.name.clone(), range, sh.filter_for_range(range).cloned()))
                })
                .collect();
            if !surviving.is_empty() {
                surviving_by_sheet.push((st.sheet, surviving));
            }
        }
        let adv_sheets: BTreeSet<usize> = self
            .sheet_tables
            .iter()
            .map(|st| st.sheet)
            .chain(std::iter::once(self.table_sheet))
            .filter(|&si| wb.has_in_place_advanced_filter(si))
            .collect();
        for st in &self.sheet_tables {
            let target_tables = if forward {
                &st.after_tables
            } else {
                &st.before_tables
            };
            let sh = &mut wb.sheets[st.sheet];
            if sh.tables != *target_tables {
                sh.tables.clone_from(target_tables);
                sh.tables_dirty = true;
                sh.bump_display_style_revision();
            }
        }
        let mut filter_sheets_to_refresh: BTreeSet<usize> = BTreeSet::new();
        if self.filter_changed {
            let target_filter = if forward {
                self.after_filter.as_ref()
            } else {
                self.before_filter.as_ref()
            };
            let sh = &mut wb.sheets[self.table_sheet];
            sh.filter = target_filter.map(OverlayFilter::to_filter);
            sh.filter_dirty = true;
            sh.bump_display_style_revision();
            filter_sheets_to_refresh.insert(self.table_sheet);
        }
        for (si, surviving) in surviving_by_sheet {
            let sh = &mut wb.sheets[si];
            let mut reattached = false;
            for (name, range, filter) in surviving {
                if sh.filter_for_range(range) != filter.as_ref() {
                    sh.set_table_filter(&name, range, filter);
                    sh.filter_dirty = true;
                    reattached = true;
                }
            }
            if reattached {
                sh.tables_dirty = true;
                sh.bump_display_style_revision();
                filter_sheets_to_refresh.insert(si);
            }
        }
        for si in filter_sheets_to_refresh {
            if !adv_sheets.contains(&si) {
                wb.refresh_table_filter_rows_unchecked(si);
            }
        }
        if !self.names.is_empty() {
            for n in &self.names {
                let target = if forward { &n.after } else { &n.before };
                if let Some((_, _, text)) = wb
                    .names
                    .iter_mut()
                    .find(|(name, scope, _)| *name == n.name && *scope == n.scope)
                {
                    text.clone_from(target);
                }
            }
            wb.names_dirty = true;
        }
        for c in &self.cf {
            let sh = &mut wb.sheets[c.sheet];
            if let Some(slot) = sh.cf.blocks.get_mut(c.index) {
                slot.clone_from(if forward { &c.after } else { &c.before });
                sh.cf_dirty = true;
                sh.bump_display_style_revision();
            }
        }
        for d in &self.dv {
            let sh = &mut wb.sheets[d.sheet];
            if let Some(slot) = sh.dv.get_mut(d.index) {
                slot.clone_from(if forward { &d.after } else { &d.before });
                sh.dv_dirty = true;
            }
        }
        for c in &self.charts {
            let sh = &mut wb.sheets[c.sheet];
            if let Some(ch) = sh.charts.get_mut(c.index) {
                let target = if forward { &c.after } else { &c.before };
                if target.apply_to_chart(ch) {
                    sh.charts_dirty = true;
                }
            }
        }
        for p in &self.pivot_sources {
            if let Some(pv) = wb.pivots.get_mut(p.index) {
                let target = if forward { &p.after } else { &p.before };
                if pv.source_name != *target {
                    pv.source_name.clone_from(target);
                    if let Some([before, after]) = p.ranges {
                        let (from, to) = if forward { (before, after) } else { (after, before) };
                        // A refresh in between has already moved the range on.
                        if pv.spec.source == from {
                            pv.spec.source = to;
                        }
                    }
                    pv.modified = true;
                }
            }
        }
        wb.dirty = true;
        Some(deltas)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Cell, Sheet, Value, Workbook};
    use crate::protection::SheetProtection;
    use crate::room_tx::RoomTxPatch;
    use crate::tx::{TxIntent, TxPatch, WorkbookTx};
    use crate::undo::UndoStack;

    fn sample_wb() -> Workbook {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Sales".into();
        let sh = &mut wb.sheets[0];
        sh.set(0, 0, Cell { value: Value::text("Item"), formula: None });
        sh.set(0, 1, Cell { value: Value::text("Price"), formula: None });
        sh.set(0, 2, Cell { value: Value::text("Qty"), formula: None });
        sh.set(1, 0, Cell { value: Value::text("Pen"), formula: None });
        sh.set(1, 1, Cell { value: Value::Number(10.0), formula: None });
        sh.set(1, 2, Cell { value: Value::Number(2.0), formula: None });
        sh.set(2, 0, Cell { value: Value::text("Book"), formula: None });
        sh.set(2, 1, Cell { value: Value::Number(25.0), formula: None });
        sh.set(2, 2, Cell { value: Value::Number(3.0), formula: None });
        let mut s2 = Sheet::new("Summary");
        s2.set(
            0,
            0,
            Cell {
                value: Value::Empty,
                formula: Some(Arc::from("=SUM(Table1[Price])")),
            },
        );
        wb.sheets.push(s2);
        wb.dirty = false;
        wb
    }

    #[test]
    fn table_palette_uses_inline_wire_and_rebases_only_against_matching_styles() {
        let mut host = sample_wb();
        let old_style = CellStyle { italic: true, ..Default::default() };
        let sid = host.styles.intern_with_ext(old_style.clone(), Default::default(), None, true);
        host.sheets[0].set_style(0, 0, sid);
        let make = |range, paint_cells| TableIntent::MakeTable {
            sheet: 0, range, style_name: None, paint_cells,
        };
        let request = TablePatch::prepare(&host, &make((0, 0, 2, 2), true)).unwrap();
        let wire = serde_json::to_string(&RoomTxPatch::Table(request)).unwrap();
        assert!(!wire.contains("style_palette") && !wire.contains("_style_idx"));
        let room: RoomTxPatch = serde_json::from_str(&wire).unwrap();
        assert_eq!(serde_json::to_string(&room).unwrap(), wire);
        let RoomTxPatch::Table(guest) = room else { panic!("expected a table patch") };
        assert!(guest.cells[0].before_style_idx.is_some());
        let other = TablePatch::prepare(&host, &make((0, 3, 1, 4), false)).unwrap();
        assert!(other.apply(&mut host, true));
        let rebased = guest.canonical_forward(&host).unwrap();
        assert_eq!(rebased.table_name, "Table2");
        assert!(rebased.apply(&mut host, true));
        assert!(rebased.apply(&mut host, false));
        assert_eq!(host.sheet(0).explicit_style_of(0, 0), Some(sid));
        let changed_quote = host.styles.intern(old_style);
        host.sheets[0].set_style(0, 0, changed_quote);
        assert!(guest.canonical_forward(&host).is_none());
    }

    #[test]
    fn table_make_concurrent_canonicalization_and_blank_header_autofill() {
        let mut host = sample_wb();
        // Blank headers on D1:E1 to verify auto-generated header cells & LWW cell accounting.
        host.sheets[0].set(1, 3, Cell { value: Value::Number(1.0), formula: None });
        host.sheets[0].set(1, 4, Cell { value: Value::Number(2.0), formula: None });
        let mut guest = host.clone();

        // Host creates Table1 at A1:C3.
        let host_patch = TablePatch::prepare(
            &host,
            &TableIntent::MakeTable {
                sheet: 0,
                range: (0, 0, 2, 2),
                style_name: None,
                paint_cells: false,
            },
        )
        .unwrap();
        assert_eq!(host_patch.table_name, "Table1");
        assert!(host_patch.cells().is_empty());
        assert!(host_patch.apply(&mut host, true));
        assert!(host_patch.apply_committed(&mut guest, true));
        assert_eq!(host.sheets[0].tables.len(), 1);
        assert_eq!(host.sheets[0].filter.as_ref().map(|f| f.range), Some((0, 0, 2, 2)));

        // Concurrently, a second guest who had NOT yet seen Host's Table1 proposes Table1 at D1:E2!
        let mut stale_guest = sample_wb();
        stale_guest.sheets[0].set(1, 3, Cell { value: Value::Number(1.0), formula: None });
        stale_guest.sheets[0].set(1, 4, Cell { value: Value::Number(2.0), formula: None });
        let guest_req = TablePatch::prepare(
            &stale_guest,
            &TableIntent::MakeTable {
                sheet: 0,
                range: (0, 3, 1, 4),
                style_name: None,
                paint_cells: false,
            },
        )
        .unwrap();
        assert_eq!(guest_req.table_name, "Table1");
        // Blank headers D1:E1 auto-populated as "列1", "列2" in `cells`!
        assert_eq!(guest_req.cells().len(), 2);
        assert_eq!(guest_req.cell_op_count_for_phase(true), 2);

        // Host canonicalizes concurrent non-overlapping create -> rebases onto live Table1 and assigns Table2!
        let canon = guest_req
            .canonical_forward(&host)
            .expect("non-overlapping concurrent MakeTable must rebase to Table2");
        assert_eq!(canon.table_name, "Table2");
        assert_eq!(canon.sheet_tables[0].after_tables.len(), 2);
        assert!(canon.apply(&mut host, true));
        assert!(canon.apply_committed(&mut guest, true));
        assert_eq!(host.sheets[0].tables[1].name, "Table2");
        assert_eq!(host.sheets[0].value(0, 3), Value::text("列1"));
        assert_eq!(host.sheets[0].value(0, 4), Value::text("列2"));
        assert_eq!(host.sheets[0].tables, guest.sheets[0].tables);

        // Undo Table2 removes Table2 & clears auto-generated headers without touching Table1!
        assert!(canon.apply(&mut host, false));
        assert_eq!(host.sheets[0].tables.len(), 1);
        assert_eq!(host.sheets[0].tables[0].name, "Table1");
        assert_eq!(host.sheets[0].value(0, 3), Value::Empty);
        assert_eq!(host.sheets[0].value(0, 4), Value::Empty);

        // Overlapping MakeTable is rejected!
        let overlap = TablePatch::prepare(
            &stale_guest,
            &TableIntent::MakeTable {
                sheet: 0,
                range: (0, 1, 2, 3),
                style_name: None,
                paint_cells: false,
            },
        )
        .unwrap();
        assert!(overlap.canonical_forward(&host).is_none());

        // Audit C1: Concurrent edit to a non-empty unique header cell (when `cells` is empty)
        // must fail BOTH `matches(wb, true)` and `canonical_forward(wb)` instead of desyncing
        // `Table.columns` from the live header cell!
        let mut drifted = sample_wb();
        let make_non_empty = TablePatch::prepare(
            &drifted,
            &TableIntent::MakeTable {
                sheet: 0,
                range: (0, 0, 2, 2),
                style_name: None,
                paint_cells: false,
            },
        )
        .unwrap();
        assert!(make_non_empty.cells().is_empty());
        drifted.sheets[0].set(0, 0, Cell { value: Value::text("RenamedItem"), formula: None });
        assert!(!make_non_empty.matches(&drifted, true));
        assert!(make_non_empty.canonical_forward(&drifted).is_none());
    }

    #[test]
    fn table_theme_totals_rename_convert_undo_redo_and_xlsx_roundtrip() {
        let mut wb = sample_wb();
        let mut undo = UndoStack::new();

        // 1. Atomic ApplyTheme on non-table selection creates table + paints header/stripes in ONE tx!
        let commit1 = WorkbookTx::execute(
            &mut wb,
            TxIntent::from_table(TableIntent::ApplyTheme {
                sheet: 0,
                table_name: None,
                range: (0, 0, 2, 2),
                style_name: "TableStyleMedium7".into(),
            }),
            (0, 0, 0),
        )
        .unwrap();
        undo.push_tx(commit1);
        assert_eq!(wb.sheets[0].tables.len(), 1);
        assert_eq!(wb.sheets[0].tables[0].style_name, "TableStyleMedium7");
        assert_eq!(
            wb.styles.get(wb.sheets[0].style_of(0, 0)).fill,
            Some([33, 115, 70])
        );

        // 2. Atomic SetTotalsFn when totals_row == false enables totals row AND sets average in ONE tx!
        let commit2 = WorkbookTx::execute(
            &mut wb,
            TxIntent::from_table(TableIntent::SetTotalsFn {
                sheet: 0,
                table_name: "Table1".into(),
                col: 1,
                fn_name: "average".into(),
            }),
            (0, 1, 1),
        )
        .unwrap();
        undo.push_tx(commit2);
        assert!(wb.sheets[0].tables[0].totals_row);
        assert_eq!(wb.sheets[0].tables[0].range, (0, 0, 3, 2));
        assert_eq!(wb.sheets[0].value(3, 0), Value::text("总计"));
        assert_eq!(wb.sheets[0].formula_of(3, 1), Some("=SUBTOTAL(101,B2:B3)"));
        assert_eq!(wb.sheets[0].formula_of(3, 2), Some("=SUBTOTAL(109,C2:C3)"));

        // Single undo reverts BOTH totals_row AND the cells!
        assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert!(!wb.sheets[0].tables[0].totals_row);
        assert_eq!(wb.sheets[0].tables[0].range, (0, 0, 2, 2));
        assert_eq!(wb.sheets[0].value(3, 0), Value::Empty);
        assert_eq!(wb.sheets[0].formula_of(3, 1), None);
        // Redo restores!
        assert!(undo.redo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert!(wb.sheets[0].tables[0].totals_row);
        assert_eq!(wb.sheets[0].formula_of(3, 1), Some("=SUBTOTAL(101,B2:B3)"));

        // 3. RenameColumn updates header cell + columns + cross-sheet formula atomically, with Undo/Redo!
        let commit3 = WorkbookTx::execute(
            &mut wb,
            TxIntent::from_table(TableIntent::RenameColumn {
                sheet: 0,
                table_name: "Table1".into(),
                col_index: 1,
                new_name: "UnitPrice".into(),
                header_style: None,
            }),
            (0, 0, 1),
        )
        .unwrap();
        undo.push_tx(commit3);
        assert_eq!(wb.sheets[0].value(0, 1), Value::text("UnitPrice"));
        assert_eq!(wb.sheets[0].tables[0].columns[1], "UnitPrice");
        assert_eq!(
            wb.sheets[1].formula_of(0, 0),
            Some("=SUM(Table1[UnitPrice])")
        );

        // Save & reopen .xlsx roundtrip with Table + totals row + renamed column!
        let tmp = std::env::temp_dir().join(format!(
            "cellan_table_sync_rt_{}.xlsx",
            std::process::id()
        ));
        crate::xlsx::save_atomic(&tmp, &wb).unwrap();
        let reopened = crate::xlsx::load(&tmp).unwrap();
        let _ = std::fs::remove_file(&tmp);
        assert_eq!(reopened.sheets[0].tables.len(), 1);
        assert_eq!(reopened.sheets[0].tables[0].name, "Table1");
        assert_eq!(reopened.sheets[0].tables[0].style_name, "TableStyleMedium7");
        assert!(reopened.sheets[0].tables[0].totals_row);
        assert_eq!(reopened.sheets[0].tables[0].columns[1], "UnitPrice");
        assert_eq!(reopened.sheets[0].tables[0].totals_fns[1], "average");

        // Undo RenameColumn restores cross-sheet formula + header + column name!
        assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert_eq!(wb.sheets[0].value(0, 1), Value::text("Price"));
        assert_eq!(wb.sheets[0].tables[0].columns[1], "Price");
        assert_eq!(wb.sheets[1].formula_of(0, 0), Some("=SUM(Table1[Price])"));
        assert!(undo.redo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert_eq!(
            wb.sheets[1].formula_of(0, 0),
            Some("=SUM(Table1[UnitPrice])")
        );

        // 4. ConvertToRange expands cross-sheet structured ref to A1 & removes table, with Undo/Redo!
        let commit4 = WorkbookTx::execute(
            &mut wb,
            TxIntent::from_table(TableIntent::ConvertToRange {
                sheet: 0,
                table_name: "Table1".into(),
            }),
            (0, 1, 1),
        )
        .unwrap();
        undo.push_tx(commit4);
        assert!(wb.sheets[0].tables.is_empty());
        assert_eq!(wb.sheets[1].formula_of(0, 0), Some("=SUM('Sales'!B2:B3)"));
        // Undo ConvertToRange brings table & structured ref back!
        assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert_eq!(wb.sheets[0].tables.len(), 1);
        assert_eq!(
            wb.sheets[1].formula_of(0, 0),
            Some("=SUM(Table1[UnitPrice])")
        );
    }

    #[test]
    fn table_patch_wire_roundtrip_protection_header_guard_and_conflict_checks() {
        let mut wb = sample_wb();
        let make = TablePatch::prepare(
            &wb,
            &TableIntent::MakeTable {
                sheet: 0,
                range: (0, 0, 2, 2),
                style_name: None,
                paint_cells: false,
            },
        )
        .unwrap();

        // Untagged TxPatch and tagged RoomTxPatch roundtrip unambiguously!
        let tx_patch = TxPatch::from_table(make.clone());
        let tx_json = serde_json::to_string(&tx_patch).unwrap();
        let tx_back: TxPatch = serde_json::from_str(&tx_json).unwrap();
        assert_eq!(tx_back, tx_patch);

        let room_patch = RoomTxPatch::Table(make.clone());
        assert!(room_patch.needs_peer_eq_gen6());
        let room_json = serde_json::to_string(&room_patch).unwrap();
        let room_back: RoomTxPatch = serde_json::from_str(&room_json).unwrap();
        assert_eq!(room_back, room_patch);

        assert!(make.apply(&mut wb, true));

        // Cross-sheet protection blocks RenameColumn / ConvertToRange when Summary!A1 is locked!
        wb.sheets[1].protection = Some(SheetProtection {
            sheet: true,
            ..Default::default()
        });
        let err = TablePatch::prepare(
            &wb,
            &TableIntent::RenameColumn {
                sheet: 0,
                table_name: "Table1".into(),
                col_index: 1,
                new_name: "Cost".into(),
                header_style: None,
            },
        )
        .unwrap_err();
        assert_eq!(err, TablePatchError::LockedCell);
        let err2 = TablePatch::prepare(
            &wb,
            &TableIntent::ConvertToRange {
                sheet: 0,
                table_name: "Table1".into(),
            },
        )
        .unwrap_err();
        assert_eq!(err2, TablePatchError::LockedCell);
        wb.sheets[1].protection = None;

        // `header_row == false` blocks RenameColumn!
        wb.sheets[0].tables[0].header_row = false;
        assert!(matches!(
            TablePatch::prepare(
                &wb,
                &TableIntent::RenameColumn {
                    sheet: 0,
                    table_name: "Table1".into(),
                    col_index: 1,
                    new_name: "Cost".into(),
                    header_style: None,
                },
            ),
            Err(TablePatchError::InvalidTable(_))
        ));
        wb.sheets[0].tables[0].header_row = true;

        // Merge overlap blocks MakeTable!
        wb.sheets[0].merges.push((5, 0, 6, 1));
        assert!(matches!(
            TablePatch::prepare(
                &wb,
                &TableIntent::MakeTable {
                    sheet: 0,
                    range: (5, 0, 7, 2),
                    style_name: None,
                    paint_cells: false,
                },
            ),
            Err(TablePatchError::Overlap(_))
        ));
    }

    /// A preview built from `new_table_headers` must match what creating the table writes.
    #[test]
    fn predicted_headers_are_the_ones_a_new_table_writes() {
        let mut wb = sample_wb();
        wb.sheets[0].set(0, 1, Cell { value: Value::text("Item"), formula: None });
        wb.sheets[0].set(0, 2, Cell::default());
        let (names, writes) = new_table_headers(&wb, 0, (0, 0, 2, 2)).unwrap();
        assert_eq!(names, ["Item", "Item_2", "列3"]);
        assert_eq!(writes, [(1, "Item_2".to_owned()), (2, "列3".to_owned())]);
        WorkbookTx::execute(
            &mut wb,
            TxIntent::from_table(TableIntent::MakeTable {
                sheet: 0,
                range: (0, 0, 2, 2),
                style_name: None,
                paint_cells: false,
            }),
            (0, 0, 0),
        )
        .unwrap();
        assert_eq!(wb.sheets[0].tables[0].columns, names);
        for (c, name) in writes {
            assert_eq!(wb.display_cell(0, 0, c), name);
        }
    }

    #[test]
    fn table_replay_preserves_sibling_table_live_filter_criteria_across_undo_and_redo() {
        let mut wb = sample_wb();
        wb.sheets[0].set(0, 4, Cell { value: Value::text("K"), formula: None });
        wb.sheets[0].set(0, 5, Cell { value: Value::text("V"), formula: None });
        wb.sheets[0].set(1, 4, Cell { value: Value::text("a"), formula: None });
        wb.sheets[0].set(1, 5, Cell { value: Value::Number(1.0), formula: None });
        wb.sheets[0].set(2, 4, Cell { value: Value::text("b"), formula: None });
        wb.sheets[0].set(2, 5, Cell { value: Value::Number(2.0), formula: None });

        let mut undo = UndoStack::new();
        let c1 = WorkbookTx::execute(
            &mut wb,
            TxIntent::from_table(TableIntent::MakeTable {
                sheet: 0,
                range: (0, 0, 2, 2),
                style_name: None,
                paint_cells: false,
            }),
            (0, 0, 0),
        )
        .unwrap();
        undo.push_tx(c1);
        let c2 = WorkbookTx::execute(
            &mut wb,
            TxIntent::from_table(TableIntent::MakeTable {
                sheet: 0,
                range: (0, 4, 2, 5),
                style_name: None,
                paint_cells: false,
            }),
            (0, 0, 4),
        )
        .unwrap();
        undo.push_tx(c2);

        // Mutate sibling Table1's filter criteria after Table2 was created.
        let mut newer = Filter::new(0, 0, 2, 2);
        newer.allows.insert(0, ["Book".to_string()].into_iter().collect());
        assert!(wb.sheets[0].set_table_filter("Table1", newer.range, Some(newer.clone())));
        wb.refresh_table_filter_rows(0);

        // Undo & redo Table2 creation must preserve Table1's live criteria and hidden rows!
        for redo in [false, true] {
            let applied = if redo {
                undo.redo_workbook(&mut wb, |_, _, _, _| true)
            } else {
                undo.undo_workbook(&mut wb, |_, _, _, _| true)
            };
            assert!(applied.is_some(), "redo={redo} must succeed despite sibling filter edit");
            assert_eq!(wb.sheets[0].tables.len(), 1 + usize::from(redo));
            assert_eq!(wb.sheets[0].filter_at(0, 0), Some(&newer));
            assert!(wb.sheets[0].hidden_rows.contains(&1) && !wb.sheets[0].hidden_rows.contains(&2));
        }
    }

    #[test]
    fn ocr_h10_table_patch_captures_names_cf_dv_charts_and_undo_roundtrips() {
        use crate::cf::{CfBlock, CfKind, CfRule};
        use crate::charts::{Chart, Series};
        use crate::dv::{DataValidation, DvKind};

        let mut wb = sample_wb();
        let make = TablePatch::prepare(
            &wb,
            &TableIntent::MakeTable {
                sheet: 0,
                range: (0, 0, 2, 2),
                style_name: None,
                paint_cells: false,
            },
        )
        .unwrap();
        assert!(make.apply(&mut wb, true));

        wb.names.push(("PriceSum".into(), None, "=SUM(Table1[Price])".into()));
        wb.sheets[0].cf.blocks.push(CfBlock {
            ranges: vec![(1, 1, 2, 1)],
            rules: vec![CfRule {
                kind: CfKind::Expr { formula: "=[@Price]>15".into(), dxf: 0 },
                stop: false,
                priority: 1,
            }],
            pivot: false,
        });
        wb.sheets[1].dv.push(DataValidation {
            ranges: vec![(2, 0, 2, 0)],
            kind: DvKind::Custom,
            f1: "=SUM(Table1[Price])>0".into(),
            ..Default::default()
        });
        wb.sheets[1].charts.push(Chart {
            part: "xl/charts/chart1.xml".into(),
            source_range: "Table1[Price]".into(),
            series: vec![Series {
                val_ref: "Table1[Price]".into(),
                ..Default::default()
            }],
            ..Default::default()
        });

        let rename = TablePatch::prepare(
            &wb,
            &TableIntent::RenameColumn {
                sheet: 0,
                table_name: "Table1".into(),
                col_index: 1,
                new_name: "Unit Price".into(),
                header_style: None,
            },
        )
        .unwrap();
        assert_eq!(rename.names.len(), 1);
        assert_eq!(rename.cf.len(), 1);
        assert_eq!(rename.dv.len(), 1);
        assert_eq!(rename.charts.len(), 1);
        let wire = serde_json::to_string(&rename).unwrap();
        let decoded: TablePatch = serde_json::from_str(&wire).unwrap();
        assert_eq!(decoded, rename);
        assert!(decoded.apply(&mut wb, true));
        assert_eq!(wb.names[0].2, "=SUM(Table1[Unit Price])");
        assert_eq!(
            wb.sheets[0].cf.blocks[0].rules[0].kind,
            CfKind::Expr { formula: "=[@[Unit Price]]>15".into(), dxf: 0 }
        );
        assert_eq!(wb.sheets[1].dv[0].f1, "=SUM(Table1[Unit Price])>0");
        assert_eq!(wb.sheets[1].charts[0].series[0].val_ref, "Table1[Unit Price]");

        // ConvertToRange also captures & roundtrips names, CF, DV, and charts!
        let conv = TablePatch::prepare(
            &wb,
            &TableIntent::ConvertToRange {
                sheet: 0,
                table_name: "Table1".into(),
            },
        )
        .unwrap();
        assert!(conv.apply(&mut wb, true));
        assert_eq!(wb.names[0].2, "=SUM('Sales'!B2:B3)");
        assert_eq!(wb.sheets[1].dv[0].f1, "=SUM('Sales'!B2:B3)>0");
        assert_eq!(wb.sheets[1].charts[0].series[0].val_ref, "'Sales'!B2:B3");
        // Undo ConvertToRange then undo RenameColumn restores original state.
        assert!(conv.apply(&mut wb, false));
        assert_eq!(wb.names[0].2, "=SUM(Table1[Unit Price])");
        assert!(decoded.apply(&mut wb, false));
        assert_eq!(wb.names[0].2, "=SUM(Table1[Price])");
        assert_eq!(wb.sheets[1].charts[0].series[0].val_ref, "Table1[Price]");
    }

    #[test]
    fn h8_table_patch_convert_to_range_clears_and_restores_pivot_source_name() {
        use crate::pivot::Agg;
        use crate::pivot_engine::PivotTableModel;
        use crate::pivot_multi::{AxisField, PivotLayout, PivotSpec2, ShowAs, ValueField};

        let mut host = sample_wb();
        let make = TablePatch::prepare(
            &host,
            &TableIntent::MakeTable {
                sheet: 0,
                range: (0, 0, 2, 2),
                style_name: None,
                paint_cells: false,
            },
        )
        .unwrap();
        assert!(make.apply(&mut host, true));
        let spec = PivotSpec2 {
            source: (0, 0, 2, 2),
            rows: vec![AxisField::plain(0)],
            cols: Vec::new(),
            values: vec![ValueField {
                col: 1,
                agg: Agg::Sum,
                label: None,
                show_as: ShowAs::Normal,
                base: None,
            }],
            filters: Vec::new(),
            layout: PivotLayout::default(),
        };
        let mut pv = PivotTableModel::new(
            "PivotTable1".into(),
            "Sales".into(),
            Some(host.sheets[0].identity),
            1,
            (2, 0),
            spec,
        );
        pv.source_name = Some("Table1".into());
        pv.modified = false;
        // The table grew by a row since the pivot was refreshed.
        pv.spec.source = (0, 0, 1, 2);
        host.pivots.push(pv);

        let mut peer = host.clone();
        let mut undo = UndoStack::new();
        let intent = TableIntent::ConvertToRange {
            sheet: 0,
            table_name: "Table1".into(),
        };
        let patch = TablePatch::prepare(&host, &intent).unwrap();
        let commit = WorkbookTx::execute(&mut host, TxIntent::from_table(intent), (0, 0, 0)).unwrap();
        assert_eq!(patch.pivot_sources.len(), 1);
        assert_eq!(patch.pivot_sources[0].before.as_deref(), Some("Table1"));
        assert_eq!(patch.pivot_sources[0].after, None);
        assert_eq!(host.pivots[0].source_name, None);
        assert!(host.pivots[0].modified);
        undo.push_tx(commit);

        // Wire roundtrip & collaborative replica parity.
        let wire = serde_json::to_string(&RoomTxPatch::Table(patch.clone())).unwrap();
        let RoomTxPatch::Table(decoded) = serde_json::from_str(&wire).unwrap() else {
            panic!("expected Table patch");
        };
        assert_eq!(decoded, patch);
        assert!(decoded.matches(&peer, true));
        assert!(decoded.apply(&mut peer, true));
        assert_eq!(peer.pivots[0].source_name, None);
        assert!(peer.pivots[0].modified);
        assert_eq!(host.pivots[0].spec.source, (0, 0, 2, 2), "the new rows stay in the pivot");
        assert_eq!(peer.pivots[0].spec.source, (0, 0, 2, 2));

        // CAS rejects if live pivot source_name diverged.
        let mut drifted = peer.clone();
        drifted.pivots[0].source_name = Some("OtherTable".into());
        assert!(!decoded.matches(&drifted, false));

        // Undo restores pivot source_name and marks modified; redo clears it again.
        host.pivots[0].modified = false;
        assert!(undo.undo_workbook(&mut host, |_, _, _, _| true).is_some());
        assert_eq!(host.pivots[0].spec.source, (0, 0, 1, 2));
        assert_eq!(host.pivots[0].source_name.as_deref(), Some("Table1"));
        assert!(host.pivots[0].modified);

        host.pivots[0].modified = false;
        assert!(undo.redo_workbook(&mut host, |_, _, _, _| true).is_some());
        assert_eq!(host.pivots[0].source_name, None);
        assert!(host.pivots[0].modified);
    }
}
