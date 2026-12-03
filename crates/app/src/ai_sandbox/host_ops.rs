//! Spreadsheet host bridge for CELLAN's subprocess-isolated Python sandbox.
//!
//! Architecture:
//! - [`WorkbookBridge`] implements [`SandboxHost`] and is `Send`, so it can run on
//!   a background thread without blocking the UI.
//! - Before running a script, [`WorkbookBridge::from_workbook`] / [`WorkbookBridge::from_app`]
//!   captures an isolated CoW workbook snapshot (`working_wb`).
//! - During script execution, all reads observe staged writes live on `working_wb`,
//!   while every workbook mutation is recorded into [`StagedWorkbookPatch`].
//! - If the script errors, times out, hits a memory limit, or is cancelled, the
//!   patch is discarded and the live [`SheetApp`] remains 100% untouched.
//! - On script success, the UI thread calls [`StagedWorkbookPatch::commit_to_app`],
//!   which preflights all workbook/sheet protections and collab locks before mutating
//!   anything, then commits all edits under a single `undo.checkpoint()` so one-click
//!   AI undo reverts the entire script cleanly.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Value as JsonValue, json};
use sheetcore::model::{Cell, Sheet, Value, Workbook};
use sheetcore::pic::Picture;
use sheetcore::protection::ProtOp;
use sheetcore::sync::SheetMetaKind;
use sheetcore::tx::{CellBatchIntent, CellWrite, RecalcScope, SheetTabIntent, TxIntent, WorkbookTx};
use sheetcore::undo::{Action, MetaEdit, PictureEdit};

use crate::SheetApp;

use super::fs_guard::{
    CreateOnlyOutputDir, CreatedOutputFile, GuardError, OutputDirSpec, ReadOnlyMounts,
};
use super::io_helpers::{
    self, DEFAULT_MAX_DIM_PX, DEFAULT_READ_TEXT_MAX_BYTES, DEFAULT_TABLE_MAX_COLS,
    DEFAULT_TABLE_MAX_ROWS, cell_value_to_json, json_to_cell_value, parse_a1_checked,
    parse_col_0based, parse_hex_rgb, valid_sheet_name,
};
use super::protocol::{HostExcType, HostRequest, HostResponse, MountSpec};
use super::SandboxHost;

pub const MAX_TOTAL_CELL_WRITES: usize = 20_000;
pub const MAX_IMAGES_PER_SCRIPT: usize = 500;
pub const MAX_TOTAL_IMAGE_BYTES: usize = 128 * 1024 * 1024;
pub const MAX_SHEETS_CREATED_PER_SCRIPT: usize = 50;
pub const MAX_LAYOUT_EDITS_PER_SCRIPT: usize = 20_000;
pub const MAX_READ_RANGE_CELLS: u64 = 50_000;
pub const MAX_ROW_1BASED: i64 = 1_048_576;
#[allow(dead_code)]
pub const MAX_COL_1BASED: i64 = 16_384;

/// Counters summarizing all host bridge operations executed during a script run.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostBridgeStats {
    pub cells_written: usize,
    pub images_inserted: usize,
    pub row_heights_set: usize,
    pub col_widths_set: usize,
    pub sheets_created: usize,
    pub sheets_renamed: usize,
    pub files_exported: usize,
    pub host_calls: usize,
}

/// Receipt returned after atomically committing a [`StagedWorkbookPatch`] to [`SheetApp`].
#[derive(Clone, Debug)]
pub struct CommitReceipt {
    pub undo_ids: Vec<u64>,
    pub stats: HostBridgeStats,
    pub active_sheet: String,
    pub created_sheets: Vec<String>,
    pub renamed_sheets: Vec<(String, String)>,
    pub exported_files: Vec<CreatedOutputFile>,
    pub mutated_workbook: bool,
}

#[derive(Clone, Debug)]
enum StagedSheetOp {
    Create { name: String },
    Rename {
        sheet_idx: usize,
        old_name: String,
        new_name: String,
    },
}

#[derive(Clone, Debug, Default)]
struct StagedCellEdit {
    cell: Option<Cell>,
    format: Option<String>,
    bold: Option<bool>,
    /// `None` = leave unchanged, `Some(None)` = clear fill, `Some(Some(rgb))` = set fill.
    fill: Option<Option<[u8; 3]>>,
    font: Option<[u8; 3]>,
}

impl StagedCellEdit {
    fn has_style(&self) -> bool {
        self.format.is_some()
            || self.bold.is_some()
            || self.fill.is_some()
            || self.font.is_some()
    }

    fn merge_from(&mut self, next: StagedCellEdit) {
        if let Some(cell) = next.cell {
            self.cell = Some(cell);
        }
        if let Some(format) = next.format {
            self.format = Some(format);
        }
        if let Some(bold) = next.bold {
            self.bold = Some(bold);
        }
        if let Some(fill) = next.fill {
            self.fill = Some(fill);
        }
        if let Some(font) = next.font {
            self.font = Some(font);
        }
    }

    fn apply_style(&self, st: &mut sheetcore::style::CellStyle) {
        if let Some(fmt) = &self.format {
            st.format.clone_from(fmt);
        }
        if let Some(bold) = self.bold {
            st.bold = bold;
        }
        if let Some(fill) = self.fill {
            st.fill = fill;
        }
        if let Some(font) = self.font {
            st.color = font;
        }
    }
}

/// Buffered workbook mutations produced during a background sandbox run.
///
/// Apply on the UI thread via [`StagedWorkbookPatch::commit_to_app`] only when
/// the sandbox script completes successfully.
#[derive(Debug)]
pub struct StagedWorkbookPatch {
    orig_sheet_ids: Vec<u64>,
    sheet_ops: Vec<StagedSheetOp>,
    cell_edits: BTreeMap<usize, BTreeMap<(u32, u32), StagedCellEdit>>,
    row_heights: BTreeMap<usize, BTreeMap<u32, f32>>,
    col_widths: BTreeMap<usize, BTreeMap<u32, f32>>,
    pictures: BTreeMap<usize, Vec<Picture>>,
    final_active_sheet: Option<usize>,
    stats: HostBridgeStats,
    exported_files: Vec<CreatedOutputFile>,
}

impl StagedWorkbookPatch {
    /// True when the script staged no workbook mutations (exports may still exist).
    pub fn is_empty(&self) -> bool {
        self.sheet_ops.is_empty()
            && self.cell_edits.values().all(BTreeMap::is_empty)
            && self.row_heights.values().all(BTreeMap::is_empty)
            && self.col_widths.values().all(BTreeMap::is_empty)
            && self.pictures.values().all(Vec::is_empty)
            && self.final_active_sheet.is_none()
    }

    #[allow(dead_code)]
    pub fn stats(&self) -> &HostBridgeStats {
        &self.stats
    }

    #[allow(dead_code)]
    pub fn exported_files(&self) -> &[CreatedOutputFile] {
        &self.exported_files
    }

    /// Human-readable Chinese summary items for AI tool logs and receipts.
    #[allow(dead_code)]
    pub fn summary_lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        if self.stats.sheets_created > 0 {
            lines.push(format!("新建工作表 {} 个", self.stats.sheets_created));
        }
        if self.stats.sheets_renamed > 0 {
            lines.push(format!("重命名工作表 {} 个", self.stats.sheets_renamed));
        }
        if self.stats.cells_written > 0 {
            lines.push(format!("写入单元格 {} 格", self.stats.cells_written));
        }
        if self.stats.images_inserted > 0 {
            lines.push(format!("插入图片 {} 张", self.stats.images_inserted));
        }
        if self.stats.row_heights_set > 0 || self.stats.col_widths_set > 0 {
            lines.push(format!(
                "调整行高 {} 处、列宽 {} 处",
                self.stats.row_heights_set, self.stats.col_widths_set
            ));
        }
        if self.stats.files_exported > 0 {
            lines.push(format!("导出新建文件 {} 个", self.stats.files_exported));
        }
        lines
    }

    fn preflight_on_app(&self, app: &mut SheetApp) -> Result<(), String> {
        // 1. Verify live workbook sheet layout hasn't drifted since snapshot.
        let live_ids: Vec<u64> = app.wb.sheets.iter().map(|s| s.identity).collect();
        if live_ids != self.orig_sheet_ids {
            return Err("工作簿工作表结构在脚本运行期间已变化，已取消提交以保护数据".into());
        }
        let orig_count = self.orig_sheet_ids.len();

        // 2. Preflight sheet tab creations/renames against a lightweight name simulation.
        if !self.sheet_ops.is_empty() {
            if !app.can_change_sheets() {
                return Err(app.status.clone());
            }
            let mut sim_wb = Workbook::new_blank();
            sim_wb.sheets = app
                .wb
                .sheets
                .iter()
                .map(|s| Sheet::new(s.name.clone()))
                .collect();
            for op in &self.sheet_ops {
                match op {
                    StagedSheetOp::Create { name } => {
                        if !valid_sheet_name(&sim_wb, None, name) {
                            return Err(format!("新建工作表名称无效或已存在：{name}"));
                        }
                        sim_wb.sheets.push(Sheet::new(name.clone()));
                    }
                    StagedSheetOp::Rename {
                        sheet_idx,
                        new_name,
                        ..
                    } => {
                        if *sheet_idx >= sim_wb.sheets.len() {
                            return Err("重命名目标工作表不存在".into());
                        }
                        if sim_wb.sheets[*sheet_idx].name != new_name.trim()
                            && !valid_sheet_name(&sim_wb, Some(*sheet_idx), new_name.trim())
                        {
                            return Err(format!("重命名目标名称无效或重名：{new_name}"));
                        }
                        sim_wb.sheets[*sheet_idx].name = new_name.trim().to_owned();
                    }
                }
            }
        }

        // 3. Preflight cell writes (sheet protection, locked cells, collab locks).
        for (&si, map) in &self.cell_edits {
            if map.is_empty() {
                continue;
            }
            if si < orig_count {
                let keys: Vec<(u32, u32)> = map.keys().copied().collect();
                if !app.write_preflight_on(si, &keys, "AI Python 写入单元格") {
                    return Err(app.status.clone());
                }
            }
        }

        // 4. Preflight row height & col width edits.
        for (&si, rows) in &self.row_heights {
            if rows.is_empty() {
                continue;
            }
            if app.net.is_some() && rows.len() > 100_000 {
                return Err("协作模式下单次最多调整 100,000 行行高".into());
            }
            if si < orig_count
                && !app.write_preflight_on_op(
                    si,
                    &[],
                    "AI Python 调整行高",
                    Some(ProtOp::FormatRows),
                )
            {
                return Err(app.status.clone());
            }
        }
        for (&si, cols) in &self.col_widths {
            if cols.is_empty() {
                continue;
            }
            if si < orig_count
                && !app.write_preflight_on_op(
                    si,
                    &[],
                    "AI Python 调整列宽",
                    Some(ProtOp::FormatColumns),
                )
            {
                return Err(app.status.clone());
            }
        }

        // 5. Preflight picture insertions.
        let has_pics = self.pictures.values().any(|v| !v.is_empty());
        if has_pics && app.block_unsynced_guest_edit("AI Python 插入图片") {
            return Err(app.status.clone());
        }
        for (&si, pics) in &self.pictures {
            if pics.is_empty() {
                continue;
            }
            if si < orig_count
                && !app.write_preflight_on_op(
                    si,
                    &[],
                    "AI Python 插入图片",
                    Some(ProtOp::EditObjects),
                )
            {
                return Err(app.status.clone());
            }
        }

        Ok(())
    }

    /// Atomically validate and commit all staged mutations onto `app` on the UI thread.
    ///
    /// Returns [`CommitReceipt`] with all `undo_ids` created under a single
    /// `app.undo.checkpoint()` so「撤销本轮 AI 修改」reverts the entire script in one click.
    pub fn commit_to_app(self, app: &mut SheetApp) -> Result<CommitReceipt, String> {
        if self.is_empty() {
            let active_sheet = app
                .wb
                .sheets
                .get(app.sheet_idx)
                .map(|s| s.name.clone())
                .unwrap_or_default();
            return Ok(CommitReceipt {
                undo_ids: Vec::new(),
                stats: self.stats,
                active_sheet,
                created_sheets: Vec::new(),
                renamed_sheets: Vec::new(),
                exported_files: self.exported_files,
                mutated_workbook: false,
            });
        }

        // All protection, lock, and sheet-name checks happen before ANY live mutation.
        self.preflight_on_app(app)?;

        let checkpoint = app.undo.checkpoint();
        let mut created_sheets = Vec::new();
        let mut renamed_sheets = Vec::new();
        let mut mutated = false;

        // A. Sheet tab ops (create / rename) in exact staged order.
        for op in self.sheet_ops {
            match op {
                StagedSheetOp::Create { name } => {
                    let focus = (app.sheet_idx, app.sel.0, app.sel.1);
                    let intent = TxIntent::from_sheet_tab(SheetTabIntent::Append {
                        sheet: Sheet::new(name.clone()),
                    });
                    app.execute_local_tx(intent, Some(format!("AI Python 新建工作表「{name}」")), focus)
                        .map_err(|e| e.message().to_owned())?;
                    created_sheets.push(name);
                    mutated = true;
                }
                StagedSheetOp::Rename {
                    sheet_idx,
                    old_name,
                    new_name,
                } => {
                    if app
                        .wb
                        .sheets
                        .get(sheet_idx)
                        .is_some_and(|s| s.name == new_name)
                    {
                        continue;
                    }
                    let focus = (app.sheet_idx, app.sel.0, app.sel.1);
                    let intent = TxIntent::from_sheet_tab(SheetTabIntent::Rename {
                        index: sheet_idx,
                        name: new_name.clone(),
                    });
                    app.execute_local_tx(
                        intent,
                        Some(format!("AI Python 重命名工作表「{new_name}」")),
                        focus,
                    )
                    .map_err(|e| e.message().to_owned())?;
                    renamed_sheets.push((old_name, new_name));
                    mutated = true;
                }
            }
        }

        // B. Cell value / formula / style batches (one CellBatch per touched sheet).
        for (si, edits) in self.cell_edits {
            if edits.is_empty() || si >= app.wb.sheets.len() {
                continue;
            }
            let mut writes = Vec::with_capacity(edits.len());
            let mut keys = Vec::with_capacity(edits.len());
            let mut wire_styles = Vec::new();
            let need_wire_styles = app.net.is_some();

            for ((r, c), edit) in edits {
                let style = if edit.has_style() {
                    let sid = app.wb.sheet(si).style_of(r, c);
                    let mut st = app.wb.styles.get(sid).clone();
                    edit.apply_style(&mut st);
                    let nsid = app.wb.styles.intern(st.clone());
                    if need_wire_styles {
                        wire_styles.push((r, c, st));
                    }
                    Some(nsid)
                } else {
                    None
                };
                if edit.cell.is_some() || style.is_some() {
                    keys.push((r, c));
                    writes.push(CellWrite {
                        row: r,
                        col: c,
                        cell: edit.cell,
                        style,
                    });
                }
            }
            if writes.is_empty() {
                continue;
            }
            let focus = (si, keys[0].0, keys[0].1);
            let intent = CellBatchIntent { sheet: si, writes };
            app.execute_cell_batch_tx_opts(
                intent,
                Some("AI Python 脚本写入".into()),
                focus,
                false,
                false,
            )
            .map_err(|e| e.message().to_owned())?;
            if !wire_styles.is_empty()
                && let Some(net) = app.net.as_ref()
            {
                for chunk in wire_styles.chunks(sheetcore::sync::STYLE_PALETTE_CHUNK_ITEMS) {
                    net.broadcast_style(si, chunk.to_vec());
                }
            }
            let touched: Vec<_> = keys.iter().map(|&(r, c)| (si, r, c)).collect();
            app.broadcast_cells(&touched);
            mutated = true;
        }

        // C. Row heights and column widths (one combined MetaEdit per touched sheet).
        let layout_sheets: BTreeSet<usize> = self
            .row_heights
            .keys()
            .chain(self.col_widths.keys())
            .copied()
            .collect();
        for si in layout_sheets {
            if si >= app.wb.sheets.len() {
                continue;
            }
            let mut row_updates: Vec<(u32, f32)> = Vec::new();
            let mut row_diffs: Vec<(u32, Option<f32>, Option<f32>)> = Vec::new();
            let mut col_updates: Vec<(u32, f32)> = Vec::new();
            let mut col_diffs: Vec<(u32, Option<f32>, Option<f32>)> = Vec::new();
            {
                let sh = app.wb.sheet(si);
                if let Some(rows) = self.row_heights.get(&si) {
                    for (&r, &h) in rows {
                        let before = sh.rows.size(r);
                        if (before - h).abs() > 0.01 {
                            row_updates.push((r, h));
                            row_diffs.push((r, Some(before), Some(h)));
                        }
                    }
                }
                if let Some(cols) = self.col_widths.get(&si) {
                    for (&c, &w) in cols {
                        let before = sh.cols.size(c);
                        if (before - w).abs() > 0.01 {
                            col_updates.push((c, w));
                            col_diffs.push((c, Some(before), Some(w)));
                        }
                    }
                }
            }
            if row_updates.is_empty() && col_updates.is_empty() {
                continue;
            }
            {
                let sh = app.wb.sheet_mut(si);
                if !row_updates.is_empty() {
                    sh.rows.set_many(row_updates.iter().copied());
                }
                if !col_updates.is_empty() {
                    sh.cols.set_many(col_updates.iter().copied());
                }
                sh.layout_dirty = true;
                sh.bump_display_style_revision();
            }
            let mut sync_kinds = Vec::new();
            if !row_updates.is_empty() {
                sync_kinds.push((si, SheetMetaKind::RowHeights(row_updates)));
            }
            if !col_updates.is_empty() {
                sync_kinds.push((si, SheetMetaKind::ColWidths(col_updates)));
            }
            let edit = MetaEdit {
                sheet: si,
                row_heights: row_diffs,
                col_widths: col_diffs,
                ..Default::default()
            };
            app.commit_meta_tx(
                "AI Python 调整行高列宽",
                (si, app.sel.0, app.sel.1),
                edit,
                RecalcScope::None,
                true,
                sync_kinds,
            );
            mutated = true;
        }

        // D. Floating OOXML picture insertions (one PictureEdit per touched sheet).
        for (si, pics) in self.pictures {
            if pics.is_empty() || si >= app.wb.sheets.len() {
                continue;
            }
            let before = app.wb.sheet(si).pictures.clone();
            {
                let sh = app.wb.sheet_mut(si);
                sh.pictures.extend(pics);
                sh.pictures_dirty = true;
            }
            let after = app.wb.sheet(si).pictures.clone();
            app.commit_cell_action_tx(
                Action {
                    label: "AI Python 插入图片".into(),
                    merges: None,
                    deltas: Vec::new(),
                    focus: (si, app.sel.0, app.sel.1),
                    snap_before: None,
                    snap_after: None,
                    by_site: 0,
                    pictures: Some(PictureEdit {
                        sheet: si,
                        before,
                        after,
                        chart_depths: Vec::new(),
                    }),
                    shapes: None,
                    refresh_sizes: None,
                },
                false,
                RecalcScope::None,
                true,
            );
            mutated = true;
        }

        // E. Switch active sheet view if script created/switched sheets.
        if let Some(target_si) = self.final_active_sheet
            && target_si < app.wb.sheets.len()
            && app.sheet_idx != target_si
        {
            app.switch_sheet_view(target_si);
        }

        let undo_ids = app.undo.ids_since(checkpoint);
        let active_sheet = app
            .wb
            .sheets
            .get(app.sheet_idx)
            .map(|s| s.name.clone())
            .unwrap_or_default();

        Ok(CommitReceipt {
            undo_ids,
            stats: self.stats,
            active_sheet,
            created_sheets,
            renamed_sheets,
            exported_files: self.exported_files,
            mutated_workbook: mutated,
        })
    }
}

/// Thread-safe (`Send`) host bridge that handles all 14 Python sandbox host calls
/// against a private CoW workbook snapshot and stages every mutation cleanly.
pub struct WorkbookBridge {
    working_wb: Workbook,
    active_sheet_idx: usize,
    orig_sheet_ids: Vec<u64>,
    mounts: ReadOnlyMounts,
    output_dir: Option<CreateOnlyOutputDir>,
    sheet_ops: Vec<StagedSheetOp>,
    cell_edits: BTreeMap<usize, BTreeMap<(u32, u32), StagedCellEdit>>,
    row_heights: BTreeMap<usize, BTreeMap<u32, f32>>,
    col_widths: BTreeMap<usize, BTreeMap<u32, f32>>,
    pictures: BTreeMap<usize, Vec<Picture>>,
    final_active_sheet: Option<usize>,
    total_image_bytes: usize,
    layout_edit_count: usize,
    stats: HostBridgeStats,
}

impl WorkbookBridge {
    /// Build a thread-safe host bridge from an immutable workbook reference and mount config.
    pub fn from_workbook(
        wb: &Workbook,
        active_sheet_idx: usize,
        input_mounts: &[MountSpec],
        output_dir: Option<OutputDirSpec>,
    ) -> Result<Self, GuardError> {
        let mounts = ReadOnlyMounts::from_specs(input_mounts)?;
        let output_guard = match output_dir {
            Some(spec) => Some(CreateOnlyOutputDir::new(spec)?),
            None => None,
        };
        let mut working_wb = sheetcore::sync::calc_snapshot_workbook(wb);
        // `calc_snapshot_workbook` omits drawing pictures; clone Arc-backed Picture headers so
        // `export_sheet_image` can inspect and export existing anchored pictures too.
        for (dst, src) in working_wb.sheets.iter_mut().zip(&wb.sheets) {
            dst.pictures = src.pictures.clone();
            dst.pictures_dirty = src.pictures_dirty;
        }
        let orig_sheet_ids: Vec<u64> = wb.sheets.iter().map(|s| s.identity).collect();
        let active_sheet_idx = if working_wb.sheets.is_empty() {
            0
        } else {
            active_sheet_idx.min(working_wb.sheets.len() - 1)
        };
        Ok(Self {
            working_wb,
            active_sheet_idx,
            orig_sheet_ids,
            mounts,
            output_dir: output_guard,
            sheet_ops: Vec::new(),
            cell_edits: BTreeMap::new(),
            row_heights: BTreeMap::new(),
            col_widths: BTreeMap::new(),
            pictures: BTreeMap::new(),
            final_active_sheet: None,
            total_image_bytes: 0,
            layout_edit_count: 0,
            stats: HostBridgeStats::default(),
        })
    }

    /// Convenience constructor capturing `&app.wb` and `app.sheet_idx`.
    #[allow(dead_code)]
    pub fn from_app(
        app: &SheetApp,
        input_mounts: &[MountSpec],
        output_dir: Option<OutputDirSpec>,
    ) -> Result<Self, GuardError> {
        Self::from_workbook(&app.wb, app.sheet_idx, input_mounts, output_dir)
    }

    #[allow(dead_code)]
    pub fn stats(&self) -> &HostBridgeStats {
        &self.stats
    }

    #[allow(dead_code)]
    pub fn exported_files(&self) -> &[CreatedOutputFile] {
        self.output_dir
            .as_ref()
            .map(CreateOnlyOutputDir::created_files)
            .unwrap_or(&[])
    }

    /// Consume the bridge and extract the [`StagedWorkbookPatch`].
    /// Call ONLY after the sandbox script succeeds.
    pub fn into_patch(self) -> StagedWorkbookPatch {
        let exported_files = self
            .output_dir
            .as_ref()
            .map(|o| o.created_files().to_vec())
            .unwrap_or_default();
        StagedWorkbookPatch {
            orig_sheet_ids: self.orig_sheet_ids,
            sheet_ops: self.sheet_ops,
            cell_edits: self.cell_edits,
            row_heights: self.row_heights,
            col_widths: self.col_widths,
            pictures: self.pictures,
            final_active_sheet: self.final_active_sheet,
            stats: self.stats,
            exported_files,
        }
    }

    fn resolve_sheet_idx(&self, name: Option<&str>) -> Result<usize, HostResponse> {
        match name.map(str::trim).filter(|s| !s.is_empty()) {
            None => {
                if self.active_sheet_idx < self.working_wb.sheets.len() {
                    Ok(self.active_sheet_idx)
                } else {
                    Err(HostResponse::runtime_error("workbook has no active sheet"))
                }
            }
            Some(wanted) => self
                .working_wb
                .sheets
                .iter()
                .position(|s| s.name == wanted)
                .or_else(|| {
                    self.working_wb
                        .sheets
                        .iter()
                        .position(|s| s.name.eq_ignore_ascii_case(wanted))
                })
                .ok_or_else(|| {
                    let avail: Vec<&str> =
                        self.working_wb.sheets.iter().map(|s| s.name.as_str()).collect();
                    HostResponse::value_error(format!(
                        "sheet '{wanted}' not found; available: {}",
                        avail.join(", ")
                    ))
                }),
        }
    }

    fn parse_row_0based(v: &JsonValue) -> Result<u32, HostResponse> {
        let Some(r) = v.as_i64() else {
            return Err(HostResponse::type_error("row must be an integer >= 1"));
        };
        if !(1..=MAX_ROW_1BASED).contains(&r) {
            return Err(HostResponse::value_error(format!(
                "row must be in 1..={MAX_ROW_1BASED}, got {r}"
            )));
        }
        Ok((r - 1) as u32)
    }

    fn parse_px(v: &JsonValue, what: &str) -> Result<f32, HostResponse> {
        let Some(px) = v.as_f64() else {
            return Err(HostResponse::type_error(format!("{what} px must be a number")));
        };
        if !px.is_finite() || px < 1.0 || px > 2000.0 {
            return Err(HostResponse::value_error(format!(
                "{what} px must be between 1 and 2000, got {px}"
            )));
        }
        Ok(px as f32)
    }

    fn parse_optional_str_param(
        req: &HostRequest,
        pos: usize,
        kw: &str,
    ) -> Result<Option<String>, HostResponse> {
        match req.param(pos, kw) {
            None | Some(JsonValue::Null) => Ok(None),
            Some(JsonValue::String(s)) => Ok(Some(s.clone())),
            Some(_) => Err(HostResponse::type_error(format!(
                "parameter '{kw}' must be a string or None"
            ))),
        }
    }

    fn parse_optional_bool_param(
        req: &HostRequest,
        pos: usize,
        kw: &str,
    ) -> Result<Option<bool>, HostResponse> {
        match req.param(pos, kw) {
            None | Some(JsonValue::Null) => Ok(None),
            Some(JsonValue::Bool(b)) => Ok(Some(*b)),
            Some(_) => Err(HostResponse::type_error(format!(
                "parameter '{kw}' must be a bool or None"
            ))),
        }
    }

    fn parse_optional_hex_rgb(
        val: Option<&JsonValue>,
        field: &str,
        allow_clear: bool,
    ) -> Result<Option<Option<[u8; 3]>>, HostResponse> {
        match val {
            None | Some(JsonValue::Null) => Ok(None),
            Some(JsonValue::String(s)) => {
                if allow_clear && s.trim().is_empty() {
                    return Ok(Some(None));
                }
                parse_hex_rgb(s)
                    .map(|rgb| Some(Some(rgb)))
                    .ok_or_else(|| {
                        HostResponse::value_error(format!(
                            "{field} must be a #RRGGBB hex color string"
                        ))
                    })
            }
            Some(_) => Err(HostResponse::type_error(format!(
                "{field} must be a #RRGGBB string or None"
            ))),
        }
    }

    fn apply_staged_cell(&mut self, si: usize, r: u32, c: u32, edit: StagedCellEdit) {
        if let Some(ref cell) = edit.cell {
            self.working_wb.sheet_mut(si).set(r, c, cell.clone());
        }
        if edit.has_style() {
            let sid = self.working_wb.sheet(si).style_of(r, c);
            let mut st = self.working_wb.styles.get(sid).clone();
            edit.apply_style(&mut st);
            let nsid = self.working_wb.styles.intern(st);
            self.working_wb.sheet_mut(si).set_style(r, c, nsid);
        }
        self.cell_edits
            .entry(si)
            .or_default()
            .entry((r, c))
            .and_modify(|existing| existing.merge_from(edit.clone()))
            .or_insert(edit);
    }

    // ---------------------------------------------------------------------
    // Host Call Handlers
    // ---------------------------------------------------------------------

    fn op_list_files(&mut self, req: &HostRequest) -> HostResponse {
        let virtual_dir = match Self::parse_optional_str_param(req, 0, "virtual_dir") {
            Ok(Some(s)) if !s.trim().is_empty() => s,
            Ok(_) => "/input".to_owned(),
            Err(e) => return e,
        };
        let recursive = match Self::parse_optional_bool_param(req, 1, "recursive") {
            Ok(v) => v.unwrap_or(false),
            Err(e) => return e,
        };
        let exts: Option<Vec<String>> = match req.param(2, "exts") {
            None | Some(JsonValue::Null) => None,
            Some(JsonValue::String(s)) => Some(vec![s.clone()]),
            Some(JsonValue::Array(arr)) => {
                let mut list = Vec::with_capacity(arr.len());
                for item in arr {
                    let Some(s) = item.as_str() else {
                        return HostResponse::type_error(
                            "exts must be a list of extension strings",
                        );
                    };
                    list.push(s.to_owned());
                }
                Some(list)
            }
            Some(_) => {
                return HostResponse::type_error(
                    "exts must be a list of strings, a single string, or None",
                );
            }
        };
        match io_helpers::list_files_json(&mut self.mounts, &virtual_dir, recursive, exts.as_deref())
        {
            Ok(v) => HostResponse::ok(v),
            Err(e) => e.into(),
        }
    }

    fn op_read_text(&mut self, req: &HostRequest) -> HostResponse {
        let Some(vpath) = req.arg_str(0, "virtual_path") else {
            return HostResponse::type_error("read_text requires virtual_path string");
        };
        let max_bytes = match req.param(1, "max_bytes") {
            None | Some(JsonValue::Null) => DEFAULT_READ_TEXT_MAX_BYTES,
            Some(v) => match v.as_i64() {
                Some(n) if n > 0 => n as usize,
                Some(_) => return HostResponse::value_error("max_bytes must be > 0"),
                None => return HostResponse::type_error("max_bytes must be an integer"),
            },
        };
        match io_helpers::read_text_str(&mut self.mounts, vpath, max_bytes) {
            Ok(text) => HostResponse::ok(JsonValue::String(text)),
            Err(e) => e.into(),
        }
    }

    fn op_read_table(&mut self, req: &HostRequest) -> HostResponse {
        let Some(vpath) = req.arg_str(0, "virtual_path") else {
            return HostResponse::type_error("read_table requires virtual_path string");
        };
        let sheet = match Self::parse_optional_str_param(req, 1, "sheet") {
            Ok(s) => s,
            Err(e) => return e,
        };
        let max_rows = match req.param(2, "max_rows") {
            None | Some(JsonValue::Null) => DEFAULT_TABLE_MAX_ROWS,
            Some(v) => match v.as_i64() {
                Some(n) if n > 0 => n as usize,
                Some(_) => return HostResponse::value_error("max_rows must be > 0"),
                None => return HostResponse::type_error("max_rows must be an integer"),
            },
        };
        let max_cols = match req.param(3, "max_cols") {
            None | Some(JsonValue::Null) => DEFAULT_TABLE_MAX_COLS,
            Some(v) => match v.as_i64() {
                Some(n) if n > 0 => n as usize,
                Some(_) => return HostResponse::value_error("max_cols must be > 0"),
                None => return HostResponse::type_error("max_cols must be an integer"),
            },
        };
        match io_helpers::read_table_json(
            &mut self.mounts,
            vpath,
            sheet.as_deref(),
            max_rows,
            max_cols,
        ) {
            Ok(val) => HostResponse::ok(val),
            Err(e) => e.into(),
        }
    }

    fn op_image_info(&mut self, req: &HostRequest) -> HostResponse {
        let Some(vpath) = req.arg_str(0, "virtual_path") else {
            return HostResponse::type_error("image_info requires virtual_path string");
        };
        match io_helpers::image_info_json(&mut self.mounts, vpath) {
            Ok(v) => HostResponse::ok(v),
            Err(e) => e.into(),
        }
    }

    fn op_wb_sheets(&self) -> HostResponse {
        let names: Vec<&str> = self
            .working_wb
            .sheets
            .iter()
            .map(|s| s.name.as_str())
            .collect();
        let active = names
            .get(self.active_sheet_idx)
            .copied()
            .unwrap_or_default();
        HostResponse::ok(json!({
            "sheets": names,
            "active": active,
            "active_index": self.active_sheet_idx,
        }))
    }

    fn op_wb_read_range(&self, req: &HostRequest) -> HostResponse {
        let mut sheet_param = match Self::parse_optional_str_param(req, 0, "sheet") {
            Ok(s) => s,
            Err(e) => return e,
        };
        let mut range_param = match Self::parse_optional_str_param(req, 1, "range") {
            Ok(s) => s,
            Err(e) => return e,
        };
        // Ergonomic shortcut: `:` is illegal in Excel sheet names, so if the caller passed
        // a single positional arg like `wb_read_range("A1:D10")`, treat it as the range on
        // the active sheet.
        if req.args.len() == 1
            && !req.kwargs.contains_key("sheet")
            && !req.kwargs.contains_key("range")
            && let Some(ref only) = sheet_param
            && only.contains(':')
            && parse_a1_range(only).is_some()
        {
            range_param = sheet_param.take();
        }
        let si = match self.resolve_sheet_idx(sheet_param.as_deref()) {
            Ok(si) => si,
            Err(e) => return e,
        };
        let sh = self.working_wb.sheet(si);
        let range_str = range_param
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("A1:Z50");

        let (r1, c1, r2, c2) = if range_str.eq_ignore_ascii_case("used") {
            match sh.used_bounds() {
                Some(bounds) => bounds,
                None => {
                    return HostResponse::ok(json!({
                        "sheet": sh.name,
                        "range": "",
                        "start_row": 1,
                        "start_col": 1,
                        "rows": 0,
                        "cols": 0,
                        "values": [],
                        "formulas": [],
                    }));
                }
            }
        } else {
            let Some(rect) = parse_a1_range(range_str) else {
                return HostResponse::value_error(format!(
                    "invalid A1 range '{range_str}' (expected e.g. 'A1:Z50')"
                ));
            };
            rect
        };

        let row_count = u64::from(r2 - r1) + 1;
        let col_count = u64::from(c2 - c1) + 1;
        if row_count.saturating_mul(col_count) > MAX_READ_RANGE_CELLS {
            return HostResponse::value_error(format!(
                "range too large ({row_count}x{col_count}); maximum is {MAX_READ_RANGE_CELLS} cells"
            ));
        }

        let mut values = Vec::with_capacity(row_count as usize);
        let mut formulas = Vec::with_capacity(row_count as usize);
        for r in r1..=r2 {
            let mut vrow = Vec::with_capacity(col_count as usize);
            let mut frow = Vec::with_capacity(col_count as usize);
            for c in c1..=c2 {
                if let Some(cell) = sh.get(r, c) {
                    vrow.push(cell_value_to_json(&cell.value));
                    frow.push(match cell.formula.as_deref() {
                        Some(f) if !f.is_empty() => {
                            JsonValue::String(format!("={}", f.trim_start_matches('=')))
                        }
                        _ => JsonValue::Null,
                    });
                } else {
                    vrow.push(JsonValue::Null);
                    frow.push(JsonValue::Null);
                }
            }
            values.push(JsonValue::Array(vrow));
            formulas.push(JsonValue::Array(frow));
        }

        HostResponse::ok(json!({
            "sheet": sh.name,
            "range": crate::range_label((r1, c1), (r2, c2)),
            "start_row": r1 + 1,
            "start_col": c1 + 1,
            "rows": row_count,
            "cols": col_count,
            "values": values,
            "formulas": formulas,
        }))
    }

    fn op_wb_set_cell(&mut self, req: &HostRequest) -> HostResponse {
        if self.stats.cells_written >= MAX_TOTAL_CELL_WRITES {
            return HostResponse::value_error(format!(
                "cell write limit exceeded ({MAX_TOTAL_CELL_WRITES} cells per script)"
            ));
        }
        let Some(row_v) = req.param(0, "row") else {
            return HostResponse::type_error("wb_set_cell requires 'row' (1-based int)");
        };
        let Some(col_v) = req.param(1, "col") else {
            return HostResponse::type_error("wb_set_cell requires 'col' (1-based int or letter)");
        };
        let r = match Self::parse_row_0based(row_v) {
            Ok(r) => r,
            Err(e) => return e,
        };
        let c = match parse_col_0based(col_v) {
            Ok(c) => c,
            Err(m) => return HostResponse::value_error(m),
        };
        let sheet = match Self::parse_optional_str_param(req, 3, "sheet") {
            Ok(s) => s,
            Err(e) => return e,
        };
        let si = match self.resolve_sheet_idx(sheet.as_deref()) {
            Ok(si) => si,
            Err(e) => return e,
        };
        let formula = match Self::parse_optional_str_param(req, 4, "formula") {
            Ok(s) => s
                .map(|f| f.trim().strip_prefix('=').unwrap_or(f.trim()).to_owned())
                .filter(|f| !f.is_empty()),
            Err(e) => return e,
        };
        let format = match Self::parse_optional_str_param(req, 5, "format") {
            Ok(s) => s,
            Err(e) => return e,
        };
        let bold = match Self::parse_optional_bool_param(req, 6, "bold") {
            Ok(b) => b,
            Err(e) => return e,
        };
        let fill = match Self::parse_optional_hex_rgb(req.param(7, "fill_hex"), "fill_hex", true) {
            Ok(f) => f,
            Err(e) => return e,
        };
        let font = match Self::parse_optional_hex_rgb(req.param(8, "font_hex"), "font_hex", false) {
            Ok(f) => f.flatten(),
            Err(e) => return e,
        };

        let val_param = req.param(2, "value");
        let has_style = format.is_some() || bold.is_some() || fill.is_some() || font.is_some();
        let cell = match formula {
            Some(f) => Some(Cell {
                value: Value::Empty,
                formula: Some(f.into()),
            }),
            None => match val_param {
                Some(JsonValue::Null) if has_style => None,
                Some(v) => Some(Cell {
                    value: json_to_cell_value(v),
                    formula: None,
                }),
                None => None,
            },
        };

        let edit = StagedCellEdit {
            cell,
            format,
            bold,
            fill,
            font,
        };
        if edit.cell.is_none() && !edit.has_style() {
            return HostResponse::ok_none();
        }
        self.apply_staged_cell(si, r, c, edit);
        self.stats.cells_written += 1;
        HostResponse::ok_none()
    }

    fn op_wb_set_cells(&mut self, req: &HostRequest) -> HostResponse {
        let Some(edits_val) = req.param(0, "edits") else {
            return HostResponse::type_error("wb_set_cells requires 'edits' list");
        };
        let Some(items) = edits_val.as_array() else {
            return HostResponse::type_error("edits must be a list of cell edit dicts");
        };
        if items.is_empty() {
            return HostResponse::ok(json!({"written": 0}));
        }
        if self.stats.cells_written.saturating_add(items.len()) > MAX_TOTAL_CELL_WRITES {
            return HostResponse::value_error(format!(
                "cell write limit exceeded (max {MAX_TOTAL_CELL_WRITES} cells per script)"
            ));
        }
        let default_sheet = match Self::parse_optional_str_param(req, 1, "sheet") {
            Ok(s) => s,
            Err(e) => return e,
        };
        let default_si = match self.resolve_sheet_idx(default_sheet.as_deref()) {
            Ok(si) => si,
            Err(e) => return e,
        };

        // Parse & validate entire batch before applying any edit (all-or-nothing).
        let mut parsed: Vec<(usize, u32, u32, StagedCellEdit)> = Vec::with_capacity(items.len());
        for (idx, item) in items.iter().enumerate() {
            let Some(obj) = item.as_object() else {
                return HostResponse::type_error(format!("edits[{idx}] must be a dict"));
            };
            let si = match obj.get("sheet") {
                None | Some(JsonValue::Null) => default_si,
                Some(JsonValue::String(s)) => match self.resolve_sheet_idx(Some(s)) {
                    Ok(si) => si,
                    Err(e) => return e,
                },
                Some(_) => {
                    return HostResponse::type_error(format!(
                        "edits[{idx}].sheet must be a string"
                    ));
                }
            };
            let (r, c) = if let Some(cell_addr) = obj.get("cell").and_then(JsonValue::as_str) {
                match parse_a1_checked(cell_addr) {
                    Some(rc) => rc,
                    None => {
                        return HostResponse::value_error(format!(
                            "edits[{idx}].cell invalid A1 address '{cell_addr}'"
                        ));
                    }
                }
            } else if let (Some(rv), Some(cv)) = (obj.get("row"), obj.get("col")) {
                let r = match Self::parse_row_0based(rv) {
                    Ok(r) => r,
                    Err(e) => return e,
                };
                let c = match parse_col_0based(cv) {
                    Ok(c) => c,
                    Err(m) => return HostResponse::value_error(format!("edits[{idx}].col: {m}")),
                };
                (r, c)
            } else {
                return HostResponse::value_error(format!(
                    "edits[{idx}] must specify either 'cell' (e.g. 'A1') or both 'row' and 'col'"
                ));
            };

            let formula = match obj.get("formula") {
                None | Some(JsonValue::Null) => None,
                Some(JsonValue::String(s)) => {
                    let f = s.trim().strip_prefix('=').unwrap_or(s.trim());
                    (!f.is_empty()).then(|| f.to_owned())
                }
                Some(_) => {
                    return HostResponse::type_error(format!(
                        "edits[{idx}].formula must be a string"
                    ));
                }
            };
            let format = match obj.get("format") {
                None | Some(JsonValue::Null) => None,
                Some(JsonValue::String(s)) => Some(s.clone()),
                Some(_) => {
                    return HostResponse::type_error(format!(
                        "edits[{idx}].format must be a string"
                    ));
                }
            };
            let bold = match obj.get("bold") {
                None | Some(JsonValue::Null) => None,
                Some(JsonValue::Bool(b)) => Some(*b),
                Some(_) => {
                    return HostResponse::type_error(format!(
                        "edits[{idx}].bold must be a bool"
                    ));
                }
            };
            let fill = match Self::parse_optional_hex_rgb(obj.get("fill_hex"), "fill_hex", true) {
                Ok(f) => f,
                Err(e) => return e,
            };
            let font = match Self::parse_optional_hex_rgb(obj.get("font_hex"), "font_hex", false) {
                Ok(f) => f.flatten(),
                Err(e) => return e,
            };
            let cell = match formula {
                Some(f) => Some(Cell {
                    value: Value::Empty,
                    formula: Some(f.into()),
                }),
                None => obj.get("value").map(|v| Cell {
                    value: json_to_cell_value(v),
                    formula: None,
                }),
            };
            let edit = StagedCellEdit {
                cell,
                format,
                bold,
                fill,
                font,
            };
            if edit.cell.is_some() || edit.has_style() {
                parsed.push((si, r, c, edit));
            }
        }

        let written = parsed.len();
        for (si, r, c, edit) in parsed {
            self.apply_staged_cell(si, r, c, edit);
        }
        self.stats.cells_written += written;
        HostResponse::ok(json!({ "written": written }))
    }

    fn op_wb_set_row_height(&mut self, req: &HostRequest) -> HostResponse {
        if self.layout_edit_count >= MAX_LAYOUT_EDITS_PER_SCRIPT {
            return HostResponse::value_error(format!(
                "layout edit limit exceeded ({MAX_LAYOUT_EDITS_PER_SCRIPT} per script)"
            ));
        }
        let Some(row_v) = req.param(0, "row") else {
            return HostResponse::type_error("wb_set_row_height requires 'row' (1-based int)");
        };
        let Some(px_v) = req.param(1, "px") else {
            return HostResponse::type_error("wb_set_row_height requires 'px' (number)");
        };
        let r = match Self::parse_row_0based(row_v) {
            Ok(r) => r,
            Err(e) => return e,
        };
        let px = match Self::parse_px(px_v, "row height") {
            Ok(px) => px,
            Err(e) => return e,
        };
        let sheet = match Self::parse_optional_str_param(req, 2, "sheet") {
            Ok(s) => s,
            Err(e) => return e,
        };
        let si = match self.resolve_sheet_idx(sheet.as_deref()) {
            Ok(si) => si,
            Err(e) => return e,
        };
        self.working_wb.sheet_mut(si).rows.set(r, px);
        self.working_wb.sheet_mut(si).layout_dirty = true;
        self.row_heights.entry(si).or_default().insert(r, px);
        self.layout_edit_count += 1;
        self.stats.row_heights_set += 1;
        HostResponse::ok_none()
    }

    fn op_wb_set_col_width(&mut self, req: &HostRequest) -> HostResponse {
        if self.layout_edit_count >= MAX_LAYOUT_EDITS_PER_SCRIPT {
            return HostResponse::value_error(format!(
                "layout edit limit exceeded ({MAX_LAYOUT_EDITS_PER_SCRIPT} per script)"
            ));
        }
        let Some(col_v) = req.param(0, "col") else {
            return HostResponse::type_error("wb_set_col_width requires 'col' (1-based int or letter)");
        };
        let Some(px_v) = req.param(1, "px") else {
            return HostResponse::type_error("wb_set_col_width requires 'px' (number)");
        };
        let c = match parse_col_0based(col_v) {
            Ok(c) => c,
            Err(m) => return HostResponse::value_error(m),
        };
        let px = match Self::parse_px(px_v, "column width") {
            Ok(px) => px,
            Err(e) => return e,
        };
        let sheet = match Self::parse_optional_str_param(req, 2, "sheet") {
            Ok(s) => s,
            Err(e) => return e,
        };
        let si = match self.resolve_sheet_idx(sheet.as_deref()) {
            Ok(si) => si,
            Err(e) => return e,
        };
        self.working_wb.sheet_mut(si).cols.set(c, px);
        self.working_wb.sheet_mut(si).layout_dirty = true;
        self.col_widths.entry(si).or_default().insert(c, px);
        self.layout_edit_count += 1;
        self.stats.col_widths_set += 1;
        HostResponse::ok_none()
    }

    fn op_wb_manage_sheet(&mut self, req: &HostRequest) -> HostResponse {
        let Some(op) = req.arg_str(0, "op") else {
            return HostResponse::type_error("wb_manage_sheet requires 'op' ('create'|'switch'|'rename')");
        };
        let Some(name_raw) = req.arg_str(1, "name") else {
            return HostResponse::type_error("wb_manage_sheet requires 'name' string");
        };
        let name = name_raw.trim();
        if name.is_empty() {
            return HostResponse::value_error("sheet name cannot be empty");
        }
        match op.trim().to_ascii_lowercase().as_str() {
            "create" => {
                if self.stats.sheets_created >= MAX_SHEETS_CREATED_PER_SCRIPT {
                    return HostResponse::value_error(format!(
                        "sheet creation limit exceeded ({MAX_SHEETS_CREATED_PER_SCRIPT} per script)"
                    ));
                }
                if !valid_sheet_name(&self.working_wb, None, name) {
                    return HostResponse::value_error(format!(
                        "invalid or duplicate sheet name: '{name}'"
                    ));
                }
                let intent = TxIntent::from_sheet_tab(SheetTabIntent::Append {
                    sheet: Sheet::new(name),
                });
                if let Err(e) = WorkbookTx::execute_with_label(
                    &mut self.working_wb,
                    intent,
                    None,
                    (self.active_sheet_idx, 0, 0),
                ) {
                    return HostResponse::value_error(e.message());
                }
                let new_idx = self.working_wb.sheets.len() - 1;
                self.active_sheet_idx = new_idx;
                self.final_active_sheet = Some(new_idx);
                self.sheet_ops.push(StagedSheetOp::Create {
                    name: name.to_owned(),
                });
                self.stats.sheets_created += 1;
                HostResponse::ok(json!({ "sheet": name, "index": new_idx }))
            }
            "switch" => {
                let si = match self.resolve_sheet_idx(Some(name)) {
                    Ok(si) => si,
                    Err(e) => return e,
                };
                self.active_sheet_idx = si;
                self.final_active_sheet = Some(si);
                let actual = self.working_wb.sheets[si].name.clone();
                HostResponse::ok(json!({ "sheet": actual, "index": si }))
            }
            "rename" => {
                let new_name = match Self::parse_optional_str_param(req, 2, "new_name") {
                    Ok(Some(s)) if !s.trim().is_empty() => s.trim().to_owned(),
                    Ok(_) => {
                        return HostResponse::value_error(
                            "wb_manage_sheet('rename', ...) requires non-empty 'new_name'",
                        );
                    }
                    Err(e) => return e,
                };
                let si = match self.resolve_sheet_idx(Some(name)) {
                    Ok(si) => si,
                    Err(e) => return e,
                };
                let old_name = self.working_wb.sheets[si].name.clone();
                if old_name == new_name {
                    return HostResponse::ok(json!({ "sheet": old_name, "index": si }));
                }
                if !valid_sheet_name(&self.working_wb, Some(si), &new_name) {
                    return HostResponse::value_error(format!(
                        "invalid or duplicate target sheet name: '{new_name}'"
                    ));
                }
                let intent = TxIntent::from_sheet_tab(SheetTabIntent::Rename {
                    index: si,
                    name: new_name.clone(),
                });
                if let Err(e) = WorkbookTx::execute_with_label(
                    &mut self.working_wb,
                    intent,
                    None,
                    (self.active_sheet_idx, 0, 0),
                ) {
                    return HostResponse::value_error(e.message());
                }
                self.sheet_ops.push(StagedSheetOp::Rename {
                    sheet_idx: si,
                    old_name,
                    new_name: new_name.clone(),
                });
                self.stats.sheets_renamed += 1;
                HostResponse::ok(json!({ "sheet": new_name, "index": si }))
            }
            other => HostResponse::value_error(format!(
                "unknown wb_manage_sheet op '{other}'; expected 'create', 'switch', or 'rename'"
            )),
        }
    }

    fn op_wb_insert_image(&mut self, req: &HostRequest) -> HostResponse {
        if self.stats.images_inserted >= MAX_IMAGES_PER_SCRIPT {
            return HostResponse::value_error(format!(
                "image insertion limit exceeded ({MAX_IMAGES_PER_SCRIPT} images per script)"
            ));
        }
        let Some(row_v) = req.param(0, "row") else {
            return HostResponse::type_error("wb_insert_image requires 'row' (1-based int)");
        };
        let Some(col_v) = req.param(1, "col") else {
            return HostResponse::type_error("wb_insert_image requires 'col' (1-based int or letter)");
        };
        let Some(vpath) = req.arg_str(2, "virtual_path") else {
            return HostResponse::type_error("wb_insert_image requires 'virtual_path' string");
        };
        let r = match Self::parse_row_0based(row_v) {
            Ok(r) => r,
            Err(e) => return e,
        };
        let c = match parse_col_0based(col_v) {
            Ok(c) => c,
            Err(m) => return HostResponse::value_error(m),
        };
        let sheet = match Self::parse_optional_str_param(req, 3, "sheet") {
            Ok(s) => s,
            Err(e) => return e,
        };
        let si = match self.resolve_sheet_idx(sheet.as_deref()) {
            Ok(si) => si,
            Err(e) => return e,
        };
        let fit = match Self::parse_optional_str_param(req, 4, "fit") {
            Ok(Some(s)) if !s.trim().is_empty() => s.trim().to_ascii_lowercase(),
            Ok(_) => "cell".to_owned(),
            Err(e) => return e,
        };
        if !matches!(fit.as_str(), "cell" | "original" | "native") {
            return HostResponse::value_error(format!(
                "unsupported fit mode '{fit}'; expected 'cell' or 'original'"
            ));
        }
        let max_dim_px = match req.param(5, "max_dim_px") {
            None | Some(JsonValue::Null) => DEFAULT_MAX_DIM_PX,
            Some(v) => match v.as_i64() {
                Some(n) if n > 0 && n <= i64::from(u32::MAX) => n as u32,
                Some(_) => return HostResponse::value_error("max_dim_px must be a positive integer"),
                None => return HostResponse::type_error("max_dim_px must be an integer"),
            },
        };

        let prepared = match io_helpers::prepare_image_for_workbook(
            &mut self.mounts,
            vpath,
            max_dim_px,
        ) {
            Ok(p) => p,
            Err(e) => return e.into(),
        };

        if self
            .total_image_bytes
            .saturating_add(prepared.bytes.len())
            > MAX_TOTAL_IMAGE_BYTES
        {
            return HostResponse::value_error(format!(
                "total inserted image payload exceeds {} MiB limit",
                MAX_TOTAL_IMAGE_BYTES / (1024 * 1024)
            ));
        }

        let rect = if fit == "cell" {
            (
                r,
                c,
                r.saturating_add(1).min(1_048_575),
                c.saturating_add(1).min(16_383),
            )
        } else {
            let cols = (prepared.stored_width.saturating_add(63) / 64).max(1);
            let rows = (prepared.stored_height.saturating_add(19) / 20).max(1);
            (
                r,
                c,
                r.saturating_add(rows).min(1_048_575),
                c.saturating_add(cols).min(16_383),
            )
        };

        let byte_len = prepared.bytes.len();
        let part = sheetcore::pic_write::memory_part(&prepared.bytes, &prepared.ext);
        let pic_num = self.working_wb.sheet(si).pictures.len() + 1;
        let pic_name = vpath
            .rsplit(['/', '\\'])
            .next()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("图片 {pic_num}"));

        let picture = Picture {
            rect,
            off: [0; 4],
            part,
            data: Some(Arc::new(prepared.bytes)),
            ext: prepared.ext.clone(),
            name: pic_name,
            rot_deg: 0.0,
            crop: [0.0; 4],
        };

        self.working_wb.sheet_mut(si).pictures.push(picture.clone());
        self.working_wb.sheet_mut(si).pictures_dirty = true;
        self.pictures.entry(si).or_default().push(picture);
        self.total_image_bytes += byte_len;
        self.stats.images_inserted += 1;

        HostResponse::ok(json!({
            "width": prepared.orig_width,
            "height": prepared.orig_height,
            "stored_width": prepared.stored_width,
            "stored_height": prepared.stored_height,
            "format": prepared.ext,
            "bytes": byte_len,
        }))
    }

    fn op_export_new_xlsx(&mut self, req: &HostRequest) -> HostResponse {
        let Some(output_dir) = self.output_dir.as_mut() else {
            return HostResponse::permission_error(
                "create-only output directory is not authorized for this session",
            );
        };
        let Some(rel_path) = req.arg_str(0, "rel_path") else {
            return HostResponse::type_error("export_new_xlsx requires 'rel_path' string");
        };
        let Some(sheets_data) = req.param(1, "sheets_data") else {
            return HostResponse::type_error("export_new_xlsx requires 'sheets_data'");
        };
        match io_helpers::export_new_xlsx_file(output_dir, rel_path, sheets_data) {
            Ok((created, sheet_names)) => {
                self.stats.files_exported += 1;
                HostResponse::ok(json!({
                    "path": created.virtual_path,
                    "relative_path": created.relative_path,
                    "bytes": created.bytes_written,
                    "sheets": sheet_names,
                }))
            }
            Err(e) => e.into(),
        }
    }

    fn op_export_sheet_image(&mut self, req: &HostRequest) -> HostResponse {
        let Some(rel_path) = req.arg_str(0, "rel_path") else {
            return HostResponse::type_error("export_sheet_image requires 'rel_path' string");
        };
        let Some(index_or_cell) = req.param(1, "index_or_cell") else {
            return HostResponse::type_error("export_sheet_image requires 'index_or_cell'");
        };
        let sheet = match Self::parse_optional_str_param(req, 2, "sheet") {
            Ok(s) => s,
            Err(e) => return e,
        };
        let si = match self.resolve_sheet_idx(sheet.as_deref()) {
            Ok(si) => si,
            Err(e) => return e,
        };
        let Some(output_dir) = self.output_dir.as_mut() else {
            return HostResponse::permission_error(
                "create-only output directory is not authorized for this session",
            );
        };
        match io_helpers::export_sheet_image_file(
            output_dir,
            &self.working_wb,
            si,
            rel_path,
            index_or_cell,
        ) {
            Ok((created, fmt)) => {
                self.stats.files_exported += 1;
                HostResponse::ok(json!({
                    "path": created.virtual_path,
                    "relative_path": created.relative_path,
                    "bytes": created.bytes_written,
                    "format": fmt,
                }))
            }
            Err(e) => e.into(),
        }
    }
}

impl SandboxHost for WorkbookBridge {
    fn handle_call(&mut self, req: HostRequest) -> HostResponse {
        self.stats.host_calls += 1;
        match req.name.as_str() {
            "list_files" => self.op_list_files(&req),
            "read_text" => self.op_read_text(&req),
            "read_table" => self.op_read_table(&req),
            "image_info" => self.op_image_info(&req),
            "wb_sheets" => self.op_wb_sheets(),
            "wb_read_range" => self.op_wb_read_range(&req),
            "wb_set_cell" => self.op_wb_set_cell(&req),
            "wb_set_cells" => self.op_wb_set_cells(&req),
            "wb_set_row_height" => self.op_wb_set_row_height(&req),
            "wb_set_col_width" => self.op_wb_set_col_width(&req),
            "wb_manage_sheet" => self.op_wb_manage_sheet(&req),
            "wb_insert_image" => self.op_wb_insert_image(&req),
            "export_new_xlsx" => self.op_export_new_xlsx(&req),
            "export_sheet_image" => self.op_export_sheet_image(&req),
            other => HostResponse::err(
                HostExcType::NameError,
                format!("unknown sandbox host function: '{other}'"),
            ),
        }
    }
}

fn parse_a1_range(range: &str) -> Option<(u32, u32, u32, u32)> {
    let (a, b) = range.split_once(':').unwrap_or((range, range));
    let (ra, ca) = parse_a1_checked(a)?;
    let (rb, cb) = parse_a1_checked(b)?;
    Some((ra.min(rb), ca.min(cb), ra.max(rb), ca.max(cb)))
}

#[cfg(test)]
mod unit_tests {
    use super::*;
    use crate::ai_sandbox::fs_guard::mount_specs_from_paths;
    use eframe::egui;
    use std::collections::BTreeMap;
    use std::io::Cursor;

    fn req(name: &str, args: Vec<JsonValue>, kwargs: Vec<(&str, JsonValue)>) -> HostRequest {
        let mut kw = BTreeMap::new();
        for (k, v) in kwargs {
            kw.insert(k.to_owned(), v);
        }
        HostRequest {
            name: name.to_owned(),
            args,
            kwargs: kw,
        }
    }

    fn unwrap_ok(resp: HostResponse) -> JsonValue {
        match resp {
            HostResponse::Ok { value } => value,
            HostResponse::Err { exc_type, message } => {
                panic!("expected Ok, got {exc_type:?}: {message}");
            }
        }
    }

    fn unwrap_err(resp: HostResponse) -> (HostExcType, String) {
        match resp {
            HostResponse::Err { exc_type, message } => (exc_type, message),
            HostResponse::Ok { value } => panic!("expected Err, got Ok({value})"),
        }
    }

    fn make_png(w: u32, h: u32) -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(w, h, image::Rgba([40, 120, 220, 255]));
        let mut cur = Cursor::new(Vec::new());
        img.write_to(&mut cur, image::ImageFormat::Png).unwrap();
        cur.into_inner()
    }

    fn make_webp(w: u32, h: u32) -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(w, h, image::Rgba([20, 180, 90, 255]));
        let mut cur = Cursor::new(Vec::new());
        img.write_to(&mut cur, image::ImageFormat::WebP).unwrap();
        cur.into_inner()
    }

    #[test]
    fn io_helpers_list_read_text_table_and_image_info() {
        let env = crate::test_env::TestEnv::new("sbx-bridge-io");
        let in_dir = env.path("input");
        let sub_dir = in_dir.join("sub");
        std::fs::create_dir_all(&sub_dir).unwrap();

        // UTF-8 & GBK text files
        std::fs::write(in_dir.join("utf8.txt"), "部门,金额\n研发,100.50\n").unwrap();
        // "中文测试" in GB18030/GBK bytes: D6 D0 CE C4 B2 E2 CA D4
        std::fs::write(in_dir.join("gbk.txt"), [0xD6u8, 0xD0, 0xCE, 0xC4, 0xB2, 0xE2, 0xCA, 0xD4])
            .unwrap();
        std::fs::write(in_dir.join("sales.csv"), "产品,销量,单价\n甲,10,12.50\n乙,20,8.25\n")
            .unwrap();
        std::fs::write(sub_dir.join("photo.png"), make_png(48, 24)).unwrap();

        // Write an input .xlsx workbook
        let mut src_wb = Workbook::new_blank();
        src_wb.sheets[0].name = "明细".into();
        src_wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Text("项目".into()),
                formula: None,
            },
        );
        src_wb.sheets[0].set(
            0,
            1,
            Cell {
                value: Value::Text("金额".into()),
                formula: None,
            },
        );
        src_wb.sheets[0].set(
            1,
            0,
            Cell {
                value: Value::Text("服务器".into()),
                formula: None,
            },
        );
        src_wb.sheets[0].set(
            1,
            1,
            Cell {
                value: Value::Number(3200.5),
                formula: None,
            },
        );
        sheetcore::xlsx::save_atomic(&in_dir.join("data.xlsx"), &src_wb).unwrap();

        let mounts = mount_specs_from_paths(&[in_dir.clone()]);
        let wb = Workbook::new_blank();
        let mut bridge = WorkbookBridge::from_workbook(&wb, 0, &mounts, None).unwrap();

        // list_files non-recursive vs recursive + ext filter
        let top = unwrap_ok(bridge.handle_call(req("list_files", vec![], vec![])));
        assert_eq!(top.as_array().unwrap().len(), 4);

        let imgs = unwrap_ok(bridge.handle_call(req(
            "list_files",
            vec![json!("/input")],
            vec![("recursive", json!(true)), ("exts", json!([".PNG"]))],
        )));
        let imgs_arr = imgs.as_array().unwrap();
        assert_eq!(imgs_arr.len(), 1);
        assert_eq!(imgs_arr[0]["path"], "/input/sub/photo.png");
        assert_eq!(imgs_arr[0]["stem"], "photo");
        assert_eq!(imgs_arr[0]["ext"], "png");

        // read_text UTF-8 + GBK
        let gbk = unwrap_ok(bridge.handle_call(req(
            "read_text",
            vec![json!("/input/gbk.txt")],
            vec![],
        )));
        assert_eq!(gbk.as_str().unwrap(), "中文测试");

        // read_table CSV
        let csv_tbl = unwrap_ok(bridge.handle_call(req(
            "read_table",
            vec![json!("/input/sales.csv")],
            vec![],
        )));
        assert_eq!(csv_tbl["sheet"], "sales");
        assert_eq!(csv_tbl["rows"][1][0], "甲");
        assert_eq!(csv_tbl["rows"][1][2], "12.50");

        // read_table XLSX
        let xlsx_tbl = unwrap_ok(bridge.handle_call(req(
            "read_table",
            vec![json!("/input/data.xlsx")],
            vec![("sheet", json!("明细"))],
        )));
        assert_eq!(xlsx_tbl["sheet"], "明细");
        assert_eq!(xlsx_tbl["rows"][1][0], "服务器");
        assert_eq!(xlsx_tbl["rows"][1][1], 3200.5);

        // image_info
        let info = unwrap_ok(bridge.handle_call(req(
            "image_info",
            vec![json!("/input/sub/photo.png")],
            vec![],
        )));
        assert_eq!(info["width"], 48);
        assert_eq!(info["height"], 24);
        assert_eq!(info["format"], "png");
    }

    #[test]
    fn staged_commit_images_downscale_save_reopen_and_one_click_undo() {
        let env = crate::test_env::TestEnv::new("sbx-bridge-commit-undo");
        let in_dir = env.path("photos");
        std::fs::create_dir_all(&in_dir).unwrap();
        std::fs::write(in_dir.join("大图.png"), make_png(200, 100)).unwrap();
        std::fs::write(in_dir.join("图二.webp"), make_webp(32, 32)).unwrap();

        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.ai.bound_doc_uid = Some(app.doc_uid);
        app.ai.messages.push(crate::ai_agent::AiMessage {
            role: crate::ai_agent::AiRole::Assistant,
            content: String::new(),
            reasoning: String::new(),
            reasoning_open: false,
            tool_logs: Vec::new(),
            error: None,
            undo_ids: Vec::new(),
        });

        let mounts = mount_specs_from_paths(&[in_dir.clone()]);
        let mut bridge = WorkbookBridge::from_app(&app, &mounts, None).unwrap();

        // Create sheet, write cells (batch + single), verify staged read sees them
        unwrap_ok(bridge.handle_call(req(
            "wb_manage_sheet",
            vec![json!("create"), json!("图片清单")],
            vec![],
        )));
        unwrap_ok(bridge.handle_call(req(
            "wb_set_cells",
            vec![json!([
                {"row": 1, "col": 1, "value": "文件名", "bold": true, "fill_hex": "#E8F0FE"},
                {"cell": "B1", "value": "图片", "bold": true},
                {"row": 2, "col": 1, "value": "大图.png"},
                {"row": 3, "col": 1, "value": "图二.webp"}
            ])],
            vec![],
        )));
        let read_back = unwrap_ok(bridge.handle_call(req(
            "wb_read_range",
            vec![json!("A1:B3")],
            vec![],
        )));
        assert_eq!(read_back["sheet"], "图片清单");
        assert_eq!(read_back["values"][0][0], "文件名");
        assert_eq!(read_back["values"][1][0], "大图.png");

        // Downscale 200x100 -> max_dim_px=100 => 100x50; transcode WebP -> PNG
        let img1 = unwrap_ok(bridge.handle_call(req(
            "wb_insert_image",
            vec![json!(2), json!(2), json!("/input/大图.png")],
            vec![("max_dim_px", json!(100))],
        )));
        assert_eq!(img1["width"], 200);
        assert_eq!(img1["height"], 100);
        assert_eq!(img1["stored_width"], 100);
        assert_eq!(img1["stored_height"], 50);

        let img2 = unwrap_ok(bridge.handle_call(req(
            "wb_insert_image",
            vec![json!(3), json!("B"), json!("/input/图二.webp")],
            vec![],
        )));
        assert_eq!(img2["format"], "png");

        unwrap_ok(bridge.handle_call(req(
            "wb_set_row_height",
            vec![json!(2), json!(90)],
            vec![],
        )));
        unwrap_ok(bridge.handle_call(req(
            "wb_set_col_width",
            vec![json!("B"), json!(160)],
            vec![],
        )));

        // Live workbook is still untouched before commit!
        assert_eq!(app.wb.sheets.len(), 1);
        assert!(app.wb.sheets[0].pictures.is_empty());

        let patch = bridge.into_patch();
        let receipt = patch.commit_to_app(&mut app).unwrap();
        assert!(receipt.mutated_workbook);
        assert!(!receipt.undo_ids.is_empty());
        assert_eq!(app.wb.sheets.len(), 2);
        assert_eq!(app.wb.sheets[1].name, "图片清单");
        assert_eq!(app.wb.sheets[1].pictures.len(), 2);
        assert_eq!(app.wb.sheets[1].pictures[0].rect, (1, 1, 2, 2));
        assert!((app.wb.sheets[1].rows.size(1) - 90.0).abs() < 0.5);
        assert!((app.wb.sheets[1].cols.size(1) - 160.0).abs() < 0.5);

        // Save to .xlsx and reload to confirm pictures + cells + layout survive cleanly
        let saved = env.path("out_with_pics.xlsx");
        sheetcore::xlsx::save_atomic(&saved, &app.wb).unwrap();
        let reloaded = sheetcore::xlsx::load(&saved).unwrap();
        assert_eq!(reloaded.sheets.len(), 2);
        assert_eq!(reloaded.sheets[1].name, "图片清单");
        assert_eq!(reloaded.sheets[1].pictures.len(), 2);
        assert_eq!(
            reloaded.sheets[1].get(1, 0).unwrap().value,
            Value::Text("大图.png".into())
        );

        // One-click AI undo reverts everything cleanly
        app.ai.messages.last_mut().unwrap().undo_ids = receipt.undo_ids;
        app.undo_last_ai_change();
        assert_eq!(app.wb.sheets.len(), 1);
        assert_eq!(app.wb.sheets[0].name, "Sheet1");
        assert!(app.wb.sheets[0].pictures.is_empty());
    }

    #[test]
    fn protected_sheet_preflight_blocks_commit_atomically() {
        let _env = crate::test_env::TestEnv::new("sbx-bridge-protected");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.sheets[0].protection = Some(sheetcore::protection::SheetProtection {
            sheet: true,
            ..Default::default()
        });

        let mut bridge = WorkbookBridge::from_app(&app, &[], None).unwrap();
        unwrap_ok(bridge.handle_call(req(
            "wb_manage_sheet",
            vec![json!("create"), json!("NewTab")],
            vec![],
        )));
        unwrap_ok(bridge.handle_call(req(
            "wb_set_cell",
            vec![json!(1), json!(1), json!("blocked")],
            vec![("sheet", json!("Sheet1"))],
        )));

        let err = bridge.into_patch().commit_to_app(&mut app).unwrap_err();
        assert!(err.contains("受保护"), "unexpected error: {err}");
        // Atomicity: NewTab must NOT have been created either!
        assert_eq!(app.wb.sheets.len(), 1);
        assert!(app.wb.sheets[0].get(0, 0).is_none());
    }

    #[test]
    fn create_only_export_xlsx_and_sheet_images_block_overwrite_and_traversal() {
        let env = crate::test_env::TestEnv::new("sbx-bridge-export");
        let out_dir = env.path("output");
        std::fs::create_dir_all(&out_dir).unwrap();
        std::fs::write(out_dir.join("existing.xlsx"), b"do-not-overwrite").unwrap();

        let mut wb = Workbook::new_blank();
        let png_bytes = make_png(24, 16);
        wb.sheets[0].pictures.push(Picture {
            rect: (1, 1, 2, 2),
            off: [0; 4],
            part: sheetcore::pic_write::memory_part(&png_bytes, "png"),
            data: Some(Arc::new(png_bytes.clone())),
            ext: "png".into(),
            name: "图1".into(),
            rot_deg: 0.0,
            crop: [0.0; 4],
        });
        // Also embed a WPS DISPIMG cell image at C3 (row 2, col 2)
        wb.cell_images.insert(
            "ID_TEST1".into(),
            sheetcore::cell_images::CellImage {
                data: Arc::new(png_bytes.clone()),
                ext: "png".into(),
                alt: "cell-img".into(),
                width: 24,
                height: 16,
            },
        );
        wb.sheets[0].set(
            2,
            2,
            Cell {
                value: Value::Text("cell-img".into()),
                formula: Some("_xlfn.DISPIMG(\"ID_TEST1\",1)".into()),
            },
        );

        // Unauthorized output dir rejects exports
        let mut unauth = WorkbookBridge::from_workbook(&wb, 0, &[], None).unwrap();
        let (exc, _) = unwrap_err(unauth.handle_call(req(
            "export_new_xlsx",
            vec![json!("a.xlsx"), json!({"S1": [["hi"]]})],
            vec![],
        )));
        assert_eq!(exc, HostExcType::PermissionError);

        // Authorized Create-Only output dir
        let mut bridge =
            WorkbookBridge::from_workbook(&wb, 0, &[], Some(OutputDirSpec::new(out_dir.clone())))
                .unwrap();

        // Export brand-new xlsx
        let exp = unwrap_ok(bridge.handle_call(req(
            "export_new_xlsx",
            vec![
                json!("dept/销售部.xlsx"),
                json!({"汇总": [["部门", "金额"], ["销售部", 500]]}),
            ],
            vec![],
        )));
        assert_eq!(exp["path"], "/output/dept/销售部.xlsx");
        let loaded = sheetcore::xlsx::load(&out_dir.join("dept").join("销售部.xlsx")).unwrap();
        assert_eq!(loaded.sheets[0].name, "汇总");
        assert_eq!(loaded.sheets[0].get(1, 1).unwrap().value, Value::Number(500.0));

        // Attempt overwrite -> FileExistsError, existing file intact!
        let (exc, _) = unwrap_err(bridge.handle_call(req(
            "export_new_xlsx",
            vec![json!("existing.xlsx"), json!({"S1": [["evil"]]})],
            vec![],
        )));
        assert_eq!(exc, HostExcType::FileExistsError);
        assert_eq!(
            std::fs::read(out_dir.join("existing.xlsx")).unwrap(),
            b"do-not-overwrite"
        );

        // Attempt traversal -> PermissionError
        let (exc, _) = unwrap_err(bridge.handle_call(req(
            "export_new_xlsx",
            vec![json!("../escape.xlsx"), json!({"S1": [["evil"]]})],
            vec![],
        )));
        assert_eq!(exc, HostExcType::PermissionError);

        // Export floating picture by cell "B2" as PNG and by index 0 as JPEG
        let img_a = unwrap_ok(bridge.handle_call(req(
            "export_sheet_image",
            vec![json!("pic_b2.png"), json!("B2")],
            vec![],
        )));
        assert_eq!(img_a["format"], "png");
        assert_eq!(std::fs::read(out_dir.join("pic_b2.png")).unwrap(), png_bytes);

        let img_b = unwrap_ok(bridge.handle_call(req(
            "export_sheet_image",
            vec![json!("pic_idx0.jpg"), json!(0)],
            vec![],
        )));
        assert_eq!(img_b["format"], "jpeg");
        assert!(out_dir.join("pic_idx0.jpg").exists());

        // Export WPS DISPIMG cell image at "C3"
        let img_c = unwrap_ok(bridge.handle_call(req(
            "export_sheet_image",
            vec![json!("dispimg_c3.png"), json!("C3")],
            vec![],
        )));
        assert_eq!(img_c["format"], "png");
        assert_eq!(
            std::fs::read(out_dir.join("dispimg_c3.png")).unwrap(),
            png_bytes
        );
    }

    #[test]
    fn real_subprocess_python_script_through_workbook_bridge_and_error_isolation() {
        use crate::ai_sandbox::{SandboxCancel, SandboxConfig, run_sandbox_subprocess};

        let env = crate::test_env::TestEnv::new("sbx-bridge-e2e-subproc");
        let in_dir = env.path("in_photos");
        let out_dir = env.path("out_files");
        std::fs::create_dir_all(&in_dir).unwrap();
        std::fs::create_dir_all(&out_dir).unwrap();
        std::fs::write(in_dir.join("员工A.png"), make_png(60, 40)).unwrap();
        std::fs::write(in_dir.join("notes.csv"), "部门,金额\n技术部,120.50\n技术部,79.50\n").unwrap();

        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let mounts = mount_specs_from_paths(&[in_dir.clone()]);

        // 1. Failing script must leave live SheetApp 100% untouched.
        let mut bad_bridge = WorkbookBridge::from_app(&app, &mounts, None).unwrap();
        let mut bad_cfg = SandboxConfig::new(
            r#"
wb_set_cell(1, 1, "should_not_commit")
raise RuntimeError("boom mid-script")
"#,
        );
        bad_cfg.input_mounts = mounts.clone();
        let bad_res = run_sandbox_subprocess(&bad_cfg, &mut bad_bridge, &SandboxCancel::new());
        assert!(bad_res.is_err());
        assert!(app.wb.sheets[0].get(0, 0).is_none());

        // 2. Successful script via real subprocess populates cells, images, layout, and exports.
        let mut bridge = WorkbookBridge::from_app(
            &app,
            &mounts,
            Some(OutputDirSpec::new(out_dir.clone())),
        )
        .unwrap();
        let mut cfg = SandboxConfig::new(
            r##"
from decimal import Decimal
files = list_files("/input", exts=["png"])
tbl = read_table("/input/notes.csv")
total = sum(Decimal(r[1]) for r in tbl["rows"][1:])
wb_manage_sheet("create", "汇总表")
wb_set_cell(1, 1, "名称", bold=True)
wb_set_cell(1, 2, "照片", bold=True)
wb_set_cell(1, 3, "合计", bold=True)
wb_set_cell(2, 1, files[0]["stem"])
img = wb_insert_image(2, 2, files[0]["path"], max_dim_px=30)
wb_set_cell(2, 3, float(total), format="#,##0.00")
wb_set_row_height(2, 64)
wb_set_col_width("B", 120)
export_new_xlsx("split/技术部.xlsx", {"技术部": [["部门", "合计"], ["技术部", float(total)]]})
export_sheet_image("exported_a.png", "B2")
{"img": img, "total": str(total), "sheets": wb_sheets()["sheets"]}
"##,
        );
        cfg.input_mounts = mounts;
        cfg.output_dir = Some(OutputDirSpec::new(out_dir.clone()));
        let res = run_sandbox_subprocess(&cfg, &mut bridge, &SandboxCancel::new()).unwrap();
        assert_ne!(res.stats.worker_pid, Some(std::process::id()));
        assert_eq!(res.value["total"], "200.00");
        assert_eq!(res.value["img"]["stored_width"], 30);
        assert_eq!(res.value["img"]["stored_height"], 20);

        let patch = bridge.into_patch();
        assert_eq!(patch.stats().images_inserted, 1);
        assert_eq!(patch.exported_files().len(), 2);
        let receipt = patch.commit_to_app(&mut app).unwrap();
        assert_eq!(receipt.active_sheet, "汇总表");
        assert_eq!(app.wb.sheets[1].pictures.len(), 1);
        assert_eq!(
            app.wb.sheets[1].get(1, 2).unwrap().value,
            Value::Number(200.0)
        );
        assert!(out_dir.join("split").join("技术部.xlsx").exists());
        assert!(out_dir.join("exported_a.png").exists());
    }
}
