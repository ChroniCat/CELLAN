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
use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Value as JsonValue, json};
use sha2::{Digest, Sha256};
use sheetcore::cell_images::CellImage;
use sheetcore::model::{Cell, Sheet, Value, Workbook};
use sheetcore::pic::Picture;
use sheetcore::protection::ProtOp;
use sheetcore::sync::SheetMetaKind;
use sheetcore::tx::{CellBatchIntent, CellWrite, RecalcScope, SheetTabIntent, TxIntent, WorkbookTx};
use sheetcore::undo::{Action, MetaEdit, PictureEdit};

use crate::SheetApp;
use crate::ai_runtime::sheet_ref;
use crate::tx_exec::PreparedCellBatch;

use super::fs_guard::{
    CreateOnlyOutputDir, CreatedOutputFile, GuardError, OutputDirSpec, ReadOnlyMounts,
};
use super::io_helpers::{
    self, DEFAULT_MAX_DIM_PX, DEFAULT_READ_TEXT_MAX_BYTES, DEFAULT_TABLE_MAX_COLS,
    DEFAULT_TABLE_MAX_ROWS, HARD_MAX_DIM_PX, MIN_MAX_DIM_PX, PreparedImage,
    compute_contain_picture_off, json_to_cell_value, parse_a1_checked, parse_col_0based,
    parse_hex_rgb, valid_sheet_name,
};
use super::protocol::{
    HostExcType, HostRequest, HostResponse, MountSpec, RangeCellValue, RangeData, SandboxProgress,
};
use super::{SandboxCancel, SandboxHost};

/// Formatting a script may pass next to `format`, `bold`, `fill_hex` and `font_hex`.
const EXT_STYLE_KEYS: &[&str] = &[
    "font",
    "font_family",
    "font_name",
    "size",
    "font_size",
    "italic",
    "underline",
    "double_underline",
    "accounting_underline",
    "strikethrough",
    "vert_align",
    "rotation",
    "text_rotation",
    "vertical_text",
    "fill_rgb",
    "fill_pattern",
    "font_rgb",
    "color_hex",
    "halign",
    "valign",
    "wrap",
    "wrap_text",
    "shrink_to_fit",
    "indent",
    "borders",
    "border_style",
    "border_color",
    "border_color_hex",
    "border_hex",
    "border_left",
    "border_right",
    "border_top",
    "border_bottom",
    "diagonal",
    "locked",
    "hidden",
];
/// The other keys of one `wb_set_cells` entry.
const CELL_EDIT_KEYS: &[&str] = &[
    "cell", "row", "col", "sheet", "value", "formula", "format", "bold", "fill_hex", "font_hex",
    "style", "rich_runs", "runs",
];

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
    /// Shared image and sheet edits are authoritative only after the matching room receipt.
    pub pending_room_tx: Option<u64>,
    pub pending_room_sheet: Option<u64>,
    pub pending_canvas_objects: bool,
    pub pending_conditional_paste: bool,
    pub stats: HostBridgeStats,
    pub active_sheet: String,
    pub created_sheets: Vec<String>,
    pub renamed_sheets: Vec<(String, String)>,
    pub exported_files: Vec<CreatedOutputFile>,
    pub output_root: Option<PathBuf>,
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
    /// When `Some(id)`, this cell write references a staged `fit="embed"` `DISPIMG` asset.
    embed_image_id: Option<String>,
    /// Optional character-level rich text runs matching `cell`'s literal text.
    rich_runs: Option<Vec<sheetcore::richtext::RichRun>>,
    format: Option<String>,
    bold: Option<bool>,
    /// `None` = leave unchanged, `Some(None)` = clear fill, `Some(Some(rgb))` = set fill.
    fill: Option<Option<[u8; 3]>>,
    font: Option<[u8; 3]>,
    /// Extended 24-field cell style delta (italic, underline, font family/size, alignment, borders, etc.).
    style_ext: crate::ai_agent::style::AiStyleSpec,
}

impl StagedCellEdit {
    fn has_style(&self) -> bool {
        self.format.is_some()
            || self.bold.is_some()
            || self.fill.is_some()
            || self.font.is_some()
            || !self.style_ext.is_empty()
    }

    fn clear_shadowed_ext(&mut self) {
        if self.format.is_some() {
            self.style_ext.format = None;
        }
        if self.bold.is_some() {
            self.style_ext.bold = None;
        }
        if self.fill.is_some() {
            self.style_ext.clear_fill = false;
            self.style_ext.fill_rgb = None;
        }
        if self.font.is_some() {
            self.style_ext.clear_font_color = false;
            self.style_ext.font_rgb = None;
        }
    }

    fn merge_from(&mut self, mut next: StagedCellEdit) {
        self.clear_shadowed_ext();
        next.clear_shadowed_ext();
        if let Some(cell) = next.cell {
            self.cell = Some(cell);
            self.embed_image_id = next.embed_image_id;
            self.rich_runs = next.rich_runs;
        }
        let next_ext_format = next.style_ext.format.is_some();
        let next_ext_bold = next.style_ext.bold.is_some();
        let next_ext_fill = next.style_ext.clear_fill || next.style_ext.fill_rgb.is_some();
        let next_ext_font = next.style_ext.clear_font_color || next.style_ext.font_rgb.is_some();

        self.style_ext.merge_from(next.style_ext);

        if let Some(format) = next.format {
            self.format = Some(format);
            self.style_ext.format = None;
        } else if next_ext_format {
            self.format = None;
        }
        if let Some(bold) = next.bold {
            self.bold = Some(bold);
            self.style_ext.bold = None;
        } else if next_ext_bold {
            self.bold = None;
        }
        if let Some(fill) = next.fill {
            self.fill = Some(fill);
            self.style_ext.clear_fill = false;
            self.style_ext.fill_rgb = None;
        } else if next_ext_fill {
            self.fill = None;
        }
        if let Some(font) = next.font {
            self.font = Some(font);
            self.style_ext.clear_font_color = false;
            self.style_ext.font_rgb = None;
        } else if next_ext_font {
            self.font = None;
        }
    }

    fn apply_style(&self, st: &mut sheetcore::style::CellStyle) {
        self.style_ext.apply_with_edges(st, [true, true, true, true]);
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

#[derive(Clone, Debug)]
struct StagedPicture {
    picture: Picture,
    /// When `Some((stored_w, stored_h))`, this picture uses `fit="contain"` and its
    /// single-cell EMU `off` is recomputed against the target cell's final pixel size
    /// whenever row heights / col widths change and again during `into_patch` / `commit_to_app`.
    contain_dims: Option<(u32, u32)>,
}

impl StagedPicture {
    fn resolve(self, sh: &sheetcore::Sheet) -> Picture {
        let mut picture = self.picture;
        let (r, c, r2, c2) = picture.rect;
        if let Some((img_w, img_h)) = self.contain_dims {
            picture.rect = (r, c, r, c);
            picture.off =
                compute_contain_picture_off(sh.cols.size(c), sh.rows.size(r), img_w, img_h);
        } else {
            // A clamped end marker at the grid boundary cannot reach the
            // next cell. Use the real final cell size, in EMU, on that axis.
            let extent=|px:f32| (f64::from(px)*super::io_helpers::EMU_PER_PX).round().max(1.) as i64;
            if c2==c && picture.off[2]<=picture.off[0] {
                picture.off[2]=picture.off[0].saturating_add(extent(sh.cols.size(c)));
            }
            if r2 == r && picture.off[3] <= picture.off[1] {
                picture.off[3] = picture.off[1].saturating_add(extent(sh.rows.size(r)));
            }
        }
        picture
    }
}

/// Input item for off-UI-thread [`StagedWorkbookPatch::prepare_insert_images_off_thread`].
#[derive(Clone, Debug)]
pub(crate) struct InsertImagePrepSpec {
    pub row: u32,
    pub col: u32,
    pub virtual_path: String,
    pub fit_mode: &'static str,
    pub max_dim_px: Option<u32>,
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
    cell_images: BTreeMap<String, CellImage>,
    row_heights: BTreeMap<usize, BTreeMap<u32, f32>>,
    col_widths: BTreeMap<usize, BTreeMap<u32, f32>>,
    pictures: BTreeMap<usize, Vec<StagedPicture>>,
    final_active_sheet: Option<usize>,
    stats: HostBridgeStats,
    exported_files: Vec<CreatedOutputFile>,
    output_root: Option<PathBuf>,
}

impl StagedWorkbookPatch {
    /// Build a layout-only patch directly on the UI thread without cloning a workbook
    /// or scanning sandbox mounts.
    pub(crate) fn from_layout(
        orig_sheet_ids: Vec<u64>,
        si: usize,
        row_heights: &[(u32, f32)],
        col_widths: &[(u32, f32)],
    ) -> Result<Self, String> {
        let total = row_heights.len().saturating_add(col_widths.len());
        if total > MAX_LAYOUT_EDITS_PER_SCRIPT {
            return Err(format!(
                "layout edit limit exceeded ({MAX_LAYOUT_EDITS_PER_SCRIPT} per script)"
            ));
        }
        let mut staged_rows: BTreeMap<u32, f32> = BTreeMap::new();
        for &(r, px) in row_heights {
            if i64::from(r) >= MAX_ROW_1BASED {
                return Err(format!("row index out of range: {}", r.saturating_add(1)));
            }
            if !px.is_finite() || !(1.0..=2000.0).contains(&px) {
                return Err(format!(
                    "row height px must be between 1 and 2000, got {px}"
                ));
            }
            staged_rows.insert(r, px);
        }
        let mut staged_cols: BTreeMap<u32, f32> = BTreeMap::new();
        for &(c, px) in col_widths {
            if i64::from(c) >= MAX_COL_1BASED {
                return Err(format!("column index out of range: {}", c.saturating_add(1)));
            }
            if !px.is_finite() || !(1.0..=2000.0).contains(&px) {
                return Err(format!(
                    "column width px must be between 1 and 2000, got {px}"
                ));
            }
            staged_cols.insert(c, px);
        }
        let mut row_map = BTreeMap::new();
        if !staged_rows.is_empty() {
            row_map.insert(si, staged_rows);
        }
        let mut col_map = BTreeMap::new();
        if !staged_cols.is_empty() {
            col_map.insert(si, staged_cols);
        }
        let mut stats = HostBridgeStats::default();
        stats.row_heights_set = row_heights.len();
        stats.col_widths_set = col_widths.len();
        Ok(Self {
            orig_sheet_ids,
            sheet_ops: Vec::new(),
            cell_edits: BTreeMap::new(),
            cell_images: BTreeMap::new(),
            row_heights: row_map,
            col_widths: col_map,
            pictures: BTreeMap::new(),
            final_active_sheet: None,
            stats,
            exported_files: Vec::new(),
            output_root: None,
        })
    }

    /// Prepare a `PatchOp::InsertImages` batch completely off the UI thread (file I/O,
    /// SHA-256 hashing, decoding, resampling & re-encoding) into a ready-to-commit
    /// [`StagedWorkbookPatch`].
    pub(crate) fn prepare_insert_images_off_thread(
        orig_sheet_ids: Vec<u64>,
        si: usize,
        items: Vec<InsertImagePrepSpec>,
        mount_specs: Vec<MountSpec>,
        existing_cell_images: BTreeMap<String, Arc<Vec<u8>>>,
        existing_picture_count: usize,
        cancel: Option<SandboxCancel>,
    ) -> Result<Self, String> {
        if items.is_empty() {
            return Ok(Self {
                orig_sheet_ids,
                sheet_ops: Vec::new(),
                cell_edits: BTreeMap::new(),
                cell_images: BTreeMap::new(),
                row_heights: BTreeMap::new(),
                col_widths: BTreeMap::new(),
                pictures: BTreeMap::new(),
                final_active_sheet: None,
                stats: HostBridgeStats::default(),
                exported_files: Vec::new(),
                output_root: None,
            });
        }
        if items.len() > MAX_IMAGES_PER_SCRIPT {
            return Err(format!(
                "IMAGE_COUNT_LIMIT: image insertion limit exceeded (max {MAX_IMAGES_PER_SCRIPT} images per script)."
            ));
        }
        let mut prep_inputs: Vec<(String, u32)> = Vec::with_capacity(items.len());
        for (idx, item) in items.iter().enumerate() {
            if item.virtual_path.trim().is_empty() {
                return Err(format!("items[{idx}].virtual_path cannot be empty"));
            }
            let max_dim = match item.max_dim_px {
                Some(px) if (MIN_MAX_DIM_PX..=HARD_MAX_DIM_PX).contains(&px) => px,
                Some(px) => {
                    return Err(format!(
                        "max_dim_px must be between {MIN_MAX_DIM_PX} and {HARD_MAX_DIM_PX}, got {px}"
                    ));
                }
                None => DEFAULT_MAX_DIM_PX,
            };
            prep_inputs.push((item.virtual_path.clone(), max_dim));
        }

        let mut mounts = ReadOnlyMounts::from_specs(&mount_specs).map_err(|e| e.to_string())?;
        let mut image_cache = io_helpers::ImageCache::new();
        let prepared_list = io_helpers::prepare_images_batch_parallel(
            &mut mounts,
            &prep_inputs,
            &mut image_cache,
            MAX_TOTAL_IMAGE_BYTES,
            None,
            cancel.as_ref(),
        )
        .map_err(|e| e.message)?;

        let mut cell_edits: BTreeMap<usize, BTreeMap<(u32, u32), StagedCellEdit>> =
            BTreeMap::new();
        let mut cell_images: BTreeMap<String, CellImage> = BTreeMap::new();
        let mut known_images = existing_cell_images;
        let mut pictures: Vec<StagedPicture> = Vec::new();
        let mut stats = HostBridgeStats::default();

        for (item, prepared) in items.into_iter().zip(prepared_list) {
            let file_label = item
                .virtual_path
                .rsplit(['/', '\\'])
                .next()
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            if item.fit_mode == "embed" {
                let alt = file_label.unwrap_or_else(|| "image".to_owned());
                let data_arc = prepared.bytes;
                let mut hash = Sha256::new();
                hash.update(data_arc.as_slice());
                hash.update(alt.as_bytes());
                let base_id = format!("ID_{}", hex::encode_upper(&hash.finalize()[..16]));
                let mut id = base_id.clone();
                let mut suffix = 1u32;
                while known_images
                    .get(&id)
                    .is_some_and(|existing| existing.as_slice() != data_arc.as_slice())
                {
                    id = format!("{base_id}_{suffix}");
                    suffix = suffix.saturating_add(1);
                }
                known_images.insert(id.clone(), Arc::clone(&data_arc));
                let asset = CellImage {
                    data: data_arc,
                    ext: prepared.ext.clone(),
                    alt: alt.clone(),
                    width: prepared.stored_width,
                    height: prepared.stored_height,
                };
                let formula = format!("_xlfn.DISPIMG(\"{id}\",1)");
                let cell = Cell {
                    value: Value::Text(alt.into()),
                    formula: Some(formula.into()),
                };
                cell_images.entry(id.clone()).or_insert(asset);
                let entry = cell_edits
                    .entry(si)
                    .or_default()
                    .entry((item.row, item.col))
                    .or_default();
                entry.merge_from(StagedCellEdit {
                    cell: Some(cell),
                    embed_image_id: Some(id),
                    ..Default::default()
                });
                stats.images_inserted += 1;
            } else {
                let (rect, off, contain_dims) = match item.fit_mode {
                    "contain" => (
                        (item.row, item.col, item.row, item.col),
                        [0; 4],
                        Some((prepared.stored_width, prepared.stored_height)),
                    ),
                    "stretch" => (
                        (
                            item.row,
                            item.col,
                            item.row.saturating_add(1).min(1_048_575),
                            item.col.saturating_add(1).min(16_383),
                        ),
                        [0; 4],
                        None,
                    ),
                    _ => {
                        let cols = (prepared.stored_width.saturating_add(63) / 64).max(1);
                        let rows = (prepared.stored_height.saturating_add(19) / 20).max(1);
                        (
                            (
                                item.row,
                                item.col,
                                item.row.saturating_add(rows).min(1_048_575),
                                item.col.saturating_add(cols).min(16_383),
                            ),
                            [0; 4],
                            None,
                        )
                    }
                };
                let part = sheetcore::pic_write::memory_part(&prepared.bytes, &prepared.ext);
                let pic_num = existing_picture_count + pictures.len() + 1;
                let pic_name = file_label.unwrap_or_else(|| format!("图片 {pic_num}"));
                let picture = Picture {
                    rect,
                    off,
                    part,
                    data: Some(prepared.bytes),
                    ext: prepared.ext.clone(),
                    name: pic_name,
                    rot_deg: 0.0,
                    crop: [0.0; 4],
                    ..Default::default()
                };
                pictures.push(StagedPicture {
                    picture,
                    contain_dims,
                });
                stats.images_inserted += 1;
            }
        }

        let mut pictures_map = BTreeMap::new();
        if !pictures.is_empty() {
            pictures_map.insert(si, pictures);
        }
        Ok(Self {
            orig_sheet_ids,
            sheet_ops: Vec::new(),
            cell_edits,
            cell_images,
            row_heights: BTreeMap::new(),
            col_widths: BTreeMap::new(),
            pictures: pictures_map,
            final_active_sheet: None,
            stats,
            exported_files: Vec::new(),
            output_root: None,
        })
    }

    /// True when the script staged no workbook mutations (exports may still exist).
    pub fn is_empty(&self) -> bool {
        self.sheet_ops.is_empty()
            && self.cell_edits.values().all(BTreeMap::is_empty)
            && self.cell_images.is_empty()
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

    /// Compare the final, deduplicated content edits with the immutable input
    /// snapshot. Style-only edits and cells in newly created sheets are excluded.
    pub(crate) fn overwritten_non_blank_cells(&self, snapshot: &Workbook) -> usize {
        self.cell_edits.iter().map(|(&si, edits)| {
            let Some(sheet) = snapshot.sheets.get(si) else {
                return 0;
            };
            edits.iter().filter(|&(&(r, c), edit)| {
                edit.cell.is_some() && sheet.get(r, c).is_some_and(|cell| !cell.is_blank())
            }).count()
        }).sum()
    }

    pub(crate) fn requires_room_receipt(&self) -> bool {
        !self.sheet_ops.is_empty()
            || self.pictures.values().any(|pics| !pics.is_empty())
            || self.cell_edits.values().any(|edits| {
                edits
                    .values()
                    .any(|e| e.embed_image_id.is_some() || e.rich_runs.is_some())
            })
    }

    pub(crate) fn requested_sheet_switch(&self) -> bool {
        self.final_active_sheet.is_some()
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

    fn preflight_on_app(&self, app: &mut SheetApp) -> Result<Option<Workbook>, String> {
        // 1. Verify live workbook sheet layout hasn't drifted since snapshot.
        let live_ids: Vec<u64> = app.wb.sheets.iter().map(|s| s.identity).collect();
        if live_ids != self.orig_sheet_ids {
            return Err("工作簿工作表结构在脚本运行期间已变化，已取消提交以保护数据".into());
        }
        let orig_count = self.orig_sheet_ids.len();

        // Both interactive tab changes and switch_sheet_view() can commit live input.
        // A pure switch has no sheet_ops. Check it before admitting any other writes.
        let switches_sheet = self.final_active_sheet.is_some_and(|si| si != app.sheet_idx);
        if self.final_active_sheet.and_then(|si| app.wb.sheets.get(si)).is_some_and(Sheet::is_hidden) {
            return Err("目标工作表已隐藏，已取消本次操作".into());
        }
        if (!self.sheet_ops.is_empty() || switches_sheet)
            && (app.editing.is_some() || app.editor.dv_alert.is_some())
        {
            return Err("正在编辑单元格，已保留当前输入并取消脚本的工作表修改".into());
        }

        // 2. Preflight sheet tab creations/renames against a lightweight name simulation.
        let planned_tabs = if !self.sheet_ops.is_empty() {
            if let Some(reason) = crate::structural_ops::sheet_structure_unavailable_reason(
                &app.wb,
                app.doc.collab.room_lost,
                app.net.as_ref().is_none_or(|n| n.supports_sheet_tab_tx()),
                app.tasks.open_rx.is_some(),
            ) {
                return Err(reason.into());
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
                        sim_wb.sheets.push(Sheet::new_blank(name.clone()));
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
            Some(sim_wb)
        } else {
            None
        };

        // Cell batches are checked below with their actual per-cell permissions,
        // before any live tab, style, content or undo changes.
        for (&si, edits) in &self.cell_edits {
            if si < orig_count
                && app
                    .wb
                    .sheet(si)
                    .protection
                    .as_ref()
                    .is_some_and(|p| p.sheet)
                && edits
                    .values()
                    .any(|e| e.style_ext.locked.is_some() || e.style_ext.hidden.is_some())
            {
                return Err("工作表已受保护，不能更改单元格锁定或隐藏公式属性".into());
            }
        }
        let has_row_heights = self.row_heights.values().any(|rows| !rows.is_empty());
        let has_col_widths = self.col_widths.values().any(|cols| !cols.is_empty());
        if (has_row_heights || has_col_widths) && app.doc.collab.room_lost {
            return Err(format!(
                "协作连接中断，重连后再{}",
                if has_row_heights && has_col_widths {
                    "调整行高列宽"
                } else if has_row_heights {
                    "调整行高"
                } else {
                    "调整列宽"
                }
            ));
        }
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

        // Preflight floating picture and embedded cell image insertions.
        let floating_pic_sheets: BTreeSet<usize> = self
            .pictures
            .iter()
            .filter(|(_, pics)| !pics.is_empty())
            .map(|(&si, _)| si)
            .collect();
        let mut embed_image_sheets: BTreeSet<usize> = BTreeSet::new();
        for (&si, edits) in &self.cell_edits {
            if edits.values().any(|e| e.embed_image_id.is_some()) {
                embed_image_sheets.insert(si);
            }
        }
        if !embed_image_sheets.is_empty()
            && app.is_collab_guest()
            && !app.net.as_ref().is_some_and(crate::net::Net::supports_peer_eq_meta)
        {
            return Err("协作主持人客户端版本较旧，暂不支持访客通过 AI 嵌入单元格图片，请升级主持人客户端后再试".into());
        }
        if !floating_pic_sheets.is_empty() {
            if app.doc.collab.room_lost {
                return Err("协作连接中断，重连后再插入图片".into());
            }
            if app
                .net
                .as_ref()
                .is_some_and(|n| !n.supports_canvas_object_tx())
            {
                return Err(
                    "当前协作房间存在旧版成员，暂不支持协同插入浮动图片，请升级客户端后再试".into(),
                );
            }
        }
        let object_sheets: BTreeSet<usize> = floating_pic_sheets
            .union(&embed_image_sheets)
            .copied()
            .collect();
        for si in object_sheets {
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

        Ok(planned_tabs)
    }

    fn prepare_cell_edits_batch(
        app: &mut SheetApp,
        planned_tabs: Option<&Workbook>,
        styles: &mut sheetcore::style::StyleTable,
        si: usize,
        edits: Vec<((u32, u32), StagedCellEdit)>,
        label: &str,
    ) -> Result<Option<PreparedCellBatch>, String> {
        let sheet = app.wb.sheets.get(si)
            .or_else(|| planned_tabs.and_then(|wb| wb.sheets.get(si)))
            .ok_or_else(|| "写入目标工作表不存在".to_owned())?;
        let mut writes = Vec::with_capacity(edits.len());

        for ((r, c), edit) in edits {
            let style = if edit.has_style() {
                let sid = sheet.style_of(r, c);
                let mut st = styles.get(sid).clone();
                edit.apply_style(&mut st);
                Some(
                    styles
                        .try_intern_derived(sid, st)
                        .ok_or_else(|| "工作簿格式数量已达上限，未写入本次修改".to_owned())?,
                )
            } else {
                None
            };
            if edit.cell.is_some() || style.is_some() {
                writes.push(CellWrite {
                    row: r,
                    col: c,
                    cell: edit.cell,
                    style,
                });
            }
        }
        if writes.is_empty() {
            return Ok(None);
        }
        crate::ai_agent::ensure_table_headers_kept(
            sheet,
            writes.iter().filter_map(|w| Some((w.row, w.col, w.cell.as_ref()?))),
        )?;
        app.prepare_cell_batch_tx(CellBatchIntent { sheet: si, writes }, label, planned_tabs)
            .map(Some)
            .map_err(|e| match e {
                sheetcore::tx::TxError::CollabRejected | sheetcore::tx::TxError::WriteBlocked
                    if !app.status.is_empty() =>
                {
                    app.status.clone()
                }
                other => other.message().to_owned(),
            })
    }

    fn build_rich_sheet_paste(
        sheet: &Sheet,
        base_styles: &sheetcore::style::StyleTable,
        styles: &mut sheetcore::style::StyleTable,
        si: usize,
        edits: Vec<((u32, u32), StagedCellEdit)>,
        defer_style_intern: bool,
    ) -> Result<
        Option<(
            sheetcore::tx::SheetPasteIntent,
            crate::tx_exec::AccessRequirements,
            (usize, u32, u32),
        )>,
        String,
    > {
        let base_style_count = base_styles.len();
        let mut room_sim_styles = defer_style_intern.then(|| base_styles.clone());
        let mut intent = sheetcore::tx::SheetPasteIntent::new(si);
        let mut req = crate::tx_exec::AccessRequirements::for_sheet(si);
        intent.writes.reserve(edits.len());
        for ((r, c), edit) in edits {
            let style = if edit.has_style() {
                let sid = sheet.style_of(r, c);
                let mut st = styles.get(sid).clone();
                edit.apply_style(&mut st);
                let nsid = styles
                    .try_intern_derived(sid, st)
                    .ok_or_else(|| "工作簿格式数量已达上限，未写入本次修改".to_owned())?;
                if nsid == sid {
                    None
                } else if !defer_style_intern || usize::from(nsid) < base_style_count {
                    Some(sheetcore::tx::PasteStyleWrite::Id(nsid))
                } else {
                    let resolved_st = styles.get(nsid).clone();
                    let quote_prefix = styles.quote_of(nsid);
                    if let Some(sim) = room_sim_styles.as_mut() {
                        sim.try_intern_with_ext(
                            resolved_st.clone(),
                            sheetcore::style_theme::XfTheme::default(),
                            None,
                            quote_prefix,
                        )
                        .ok_or_else(|| "工作簿格式数量已达上限，未写入本次修改".to_owned())?;
                    }
                    Some(sheetcore::tx::PasteStyleWrite::Style {
                        style: resolved_st,
                        quote_prefix,
                    })
                }
            } else {
                None
            };
            let rich = match edit.rich_runs {
                Some(runs) => sheetcore::tx::PasteRichWrite::Set(runs),
                None if edit.cell.is_some() => sheetcore::tx::PasteRichWrite::Clear,
                None => sheetcore::tx::PasteRichWrite::Preserve,
            };
            let writes_rich = matches!(rich, sheetcore::tx::PasteRichWrite::Set(_));
            if edit.cell.is_none() && style.is_none() && !writes_rich {
                continue;
            }
            if edit.cell.is_some() {
                req.content_cells.push((r, c));
            }
            if style.is_some() || writes_rich {
                req.format_cell_coords.push((r, c));
            }
            intent.writes.push(sheetcore::tx::PasteCellWrite {
                row: r,
                col: c,
                cell: edit.cell,
                dynamic: None,
                style,
                rich,
            });
        }
        let Some(first) = intent.writes.first() else {
            return Ok(None);
        };
        crate::ai_agent::ensure_table_headers_kept(
            sheet,
            intent.writes.iter().filter_map(|w| Some((w.row, w.col, w.cell.as_ref()?))),
        )?;
        let focus = (si, first.row, first.col);
        Ok(Some((intent, req, focus)))
    }

    fn resolve_paste_formula_sources(
        app: &SheetApp,
        intent: &mut sheetcore::tx::SheetPasteIntent,
        in_room: bool,
    ) -> Result<Option<crate::clipboard::cross_book::CrossBookPasteSession>, String> {
        let mut sources: Option<crate::clipboard::cross_book::CrossBookPasteSession> = None;
        for write in &mut intent.writes {
            if let Some(formula) = write
                .cell
                .as_mut()
                .and_then(|c| c.formula.as_mut())
                .filter(|f| f.contains('[') && f.contains('!'))
            {
                let session = sources.get_or_insert_with(|| app.cross_book_session_for_xmlss());
                *formula = session.normalize_input_formula(formula).into();
            }
        }
        let sources = sources.filter(|s| s.has_staged_links());
        if let Some(source) = &sources
            && in_room
            && source.adds_books(app.wb.links.len())
        {
            return Err(
                "共享工作簿中请先通过粘贴或直接输入登记外部链接，再让 AI 写入公式。".into(),
            );
        }
        Ok(sources)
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
                pending_room_tx: None,
                pending_room_sheet: None,
                pending_canvas_objects: false,
                pending_conditional_paste: false,
                stats: self.stats,
                active_sheet,
                created_sheets: Vec::new(),
                renamed_sheets: Vec::new(),
                exported_files: self.exported_files,
                output_root: self.output_root,
                mutated_workbook: false,
            });
        }

        // All protection, lock, and sheet-name checks happen before ANY live mutation.
        let planned_tabs = self.preflight_on_app(app)?;
        // Resolve only final cell owners. An image overwritten by a later script
        // write must neither enter the gallery nor be resurrected on redo.
        let mut images = BTreeMap::new();
        let mut image_sheets = BTreeSet::new();
        let mut styles = app.wb.styles.clone();
        let mut batches = Vec::new();
        let mut rich_pastes = Vec::new();
        let in_room = app.net.is_some() || app.doc.collab.room_lost;
        for (si, edits) in self.cell_edits {
            for id in edits.values().filter_map(|edit| edit.embed_image_id.as_ref()) {
                let asset = self.cell_images.get(id).ok_or("单元格图片数据缺失，已取消本次操作")?;
                if app.wb.cell_images.get(id).is_some_and(|live| live.data != asset.data) {
                    return Err("原工作簿中的图片已改变，请重新执行".into());
                }
                image_sheets.insert(si);
                images.entry(id.clone()).or_insert_with(|| asset.clone());
            }
            let has_rich = edits.values().any(|edit| edit.rich_runs.is_some());
            if !has_rich {
                if let Some(batch) = Self::prepare_cell_edits_batch(
                    app, planned_tabs.as_ref(), &mut styles, si, edits.into_iter().collect(), "AI Python 脚本写入",
                )? {
                    batches.push(batch);
                }
            } else {
                let (embed_edits, rich_edits): (Vec<_>, Vec<_>) = edits
                    .into_iter()
                    .partition(|(_, edit)| edit.embed_image_id.is_some());
                if !embed_edits.is_empty()
                    && let Some(batch) = Self::prepare_cell_edits_batch(
                        app,
                        planned_tabs.as_ref(),
                        &mut styles,
                        si,
                        embed_edits,
                        "AI Python 脚本写入",
                    )?
                {
                    batches.push(batch);
                }
                if !rich_edits.is_empty() {
                    let (paste_opt, sheet_protected) = {
                        let sheet = app
                            .wb
                            .sheets
                            .get(si)
                            .or_else(|| planned_tabs.as_ref().and_then(|wb| wb.sheets.get(si)))
                            .ok_or_else(|| "写入目标工作表不存在".to_owned())?;
                        (
                            Self::build_rich_sheet_paste(
                                sheet,
                                &app.wb.styles,
                                &mut styles,
                                si,
                                rich_edits,
                                in_room,
                            )?,
                            sheet.protection.is_some(),
                        )
                    };
                    if let Some((intent, req, focus)) = paste_opt {
                        if let Err(msg) = crate::doc_io::xls_bounds_guard::check_sheet_paste(
                            &app.wb,
                            &intent,
                            "AI Python 脚本写入",
                        ) {
                            return Err(msg);
                        }
                        if si < app.wb.sheets.len() {
                            app.preflight_access(&req, "AI Python 脚本写入").map_err(|e| match e {
                                sheetcore::tx::TxError::CollabRejected
                                | sheetcore::tx::TxError::WriteBlocked
                                    if !app.status.is_empty() =>
                                {
                                    app.status.clone()
                                }
                                other => other.message().to_owned(),
                            })?;
                        } else {
                            if in_room || sheet_protected {
                                return Err("写入目标工作表不存在".into());
                            }
                            if !app.write_preflight_on(app.sheet_idx, &[], "AI Python 脚本写入") {
                                return Err(if app.status.is_empty() {
                                    "当前状态不允许写入工作簿".into()
                                } else {
                                    app.status.clone()
                                });
                            }
                        }
                        rich_pastes.push((intent, req, focus));
                    }
                }
            }
        }
        if !rich_pastes.is_empty() && in_room {
            let has_other_writes = rich_pastes.len() != 1
                || !batches.is_empty()
                || !image_sheets.is_empty()
                || !self.sheet_ops.is_empty()
                || self.pictures.values().any(|pics| !pics.is_empty())
                || self.row_heights.values().any(|rows| !rows.is_empty())
                || self.col_widths.values().any(|cols| !cols.is_empty());
            if has_other_writes {
                return Err(
                    "协作模式下请按工作表单独写入富文本单元格，图片、行高列宽和工作表操作请分开执行。本次未写入。"
                        .into(),
                );
            }
            let (mut intent, req, focus) = rich_pastes.pop().unwrap();
            if intent.sheet != app.sheet_idx {
                return Err(
                    "协作模式下请先切换到目标工作表再写入富文本单元格，本次未写入。".into(),
                );
            }
            let sources = Self::resolve_paste_formula_sources(app, &mut intent, true)?;
            let queued_before = app.last_forward_paste_tx();
            match app.execute_sheet_paste_with_sources(
                intent,
                &req,
                "AI Python 脚本写入",
                focus,
                sources,
            ) {
                Ok(crate::tx_exec::ValuesBatchOutcome::QueuedInRoom) => {
                    let pending_room_tx = app
                        .last_forward_paste_tx()
                        .filter(|&id| Some(id) != queued_before);
                    let pending_room_sheet = pending_room_tx
                        .and_then(|_| self.final_active_sheet.map(|si| app.wb.sheet(si).identity));
                    if pending_room_tx.is_none()
                        && let Some(si) = self.final_active_sheet
                        && !app.switch_sheet_view(si)
                    {
                        return Err("无法切换目标工作表，已保留当前视图".into());
                    }
                    return Ok(CommitReceipt {
                        undo_ids: Vec::new(),
                        pending_room_tx,
                        pending_room_sheet,
                        pending_canvas_objects: false,
                        pending_conditional_paste: pending_room_tx.is_some(),
                        stats: self.stats,
                        active_sheet: app.wb.sheet(app.sheet_idx).name.clone(),
                        created_sheets: Vec::new(),
                        renamed_sheets: Vec::new(),
                        exported_files: self.exported_files,
                        output_root: self.output_root,
                        mutated_workbook: false,
                    });
                }
                Ok(crate::tx_exec::ValuesBatchOutcome::NoOp) => {
                    if let Some(si) = self.final_active_sheet
                        && !app.switch_sheet_view(si)
                    {
                        return Err("无法切换目标工作表，已保留当前视图".into());
                    }
                    return Ok(CommitReceipt {
                        undo_ids: Vec::new(),
                        pending_room_tx: None,
                        pending_room_sheet: None,
                        pending_canvas_objects: false,
                        pending_conditional_paste: false,
                        stats: self.stats,
                        active_sheet: app.wb.sheet(app.sheet_idx).name.clone(),
                        created_sheets: Vec::new(),
                        renamed_sheets: Vec::new(),
                        exported_files: self.exported_files,
                        output_root: self.output_root,
                        mutated_workbook: false,
                    });
                }
                Ok(crate::tx_exec::ValuesBatchOutcome::Committed(outcome)) => {
                    if let Some(si) = self.final_active_sheet
                        && !app.switch_sheet_view(si)
                    {
                        return Err("无法切换目标工作表，已保留当前视图".into());
                    }
                    return Ok(CommitReceipt {
                        undo_ids: (outcome.entry_id > 0)
                            .then_some(outcome.entry_id)
                            .into_iter()
                            .collect(),
                        pending_room_tx: None,
                        pending_room_sheet: None,
                        pending_canvas_objects: false,
                        pending_conditional_paste: false,
                        stats: self.stats,
                        active_sheet: app.wb.sheet(app.sheet_idx).name.clone(),
                        created_sheets: Vec::new(),
                        renamed_sheets: Vec::new(),
                        exported_files: self.exported_files,
                        output_root: self.output_root,
                        mutated_workbook: outcome.entry_id > 0,
                    });
                }
                Err(
                    sheetcore::tx::TxError::CollabRejected
                    | sheetcore::tx::TxError::WriteBlocked,
                ) if !app.status.is_empty() => {
                    return Err(app.status.clone());
                }
                Err(err) => {
                    return Err(err.message().to_owned());
                }
            }
        }
        if let Some(&destination) = image_sheets.first()
            && (app.net.is_some() || app.doc.collab.room_lost)
        {
            // ConditionalPaste carries one image destination and column widths.
            // It cannot atomically transport row heights or floating drawings.
            if image_sheets.len() != 1 || !self.sheet_ops.is_empty()
                || self.pictures.values().any(|pics| !pics.is_empty())
                || self.row_heights.iter().any(|(&si, rows)| rows.iter().any(|(&r, &h)| {
                    (app.wb.sheet(si).rows.size(r) - h).abs() > 0.01
                }))
            {
                return Err("协作模式请按工作表分别嵌入图片，行高、浮动图片和工作表操作请分开执行。本次未写入。".into());
            }
            let pending_room_tx = app.submit_sandbox_image_batches(
                batches, images, destination, styles, &self.col_widths,
            )?;
            let pending_room_sheet = self.final_active_sheet.map(|si| app.wb.sheet(si).identity);
            if pending_room_tx.is_none() && let Some(si) = self.final_active_sheet
                && !app.switch_sheet_view(si)
            {
                return Err("无法切换目标工作表，已保留当前视图".into());
            }
            return Ok(CommitReceipt {
                undo_ids: Vec::new(),
                pending_room_tx,
                pending_room_sheet,
                pending_canvas_objects: false,
                pending_conditional_paste: false,
                stats: self.stats,
                active_sheet: app.wb.sheet(app.sheet_idx).name.clone(),
                created_sheets: Vec::new(),
                renamed_sheets: Vec::new(),
                exported_files: self.exported_files,
                output_root: self.output_root,
                mutated_workbook: false,
            });
        }

        if app.net.is_some() && !self.sheet_ops.is_empty() {
            let has_other_writes = !batches.is_empty()
                || self.col_widths.values().any(|cols| !cols.is_empty())
                || self.row_heights.values().any(|rows| !rows.is_empty())
                || self.pictures.values().any(|pics| !pics.is_empty());
            if has_other_writes {
                return Err(
                    "协作模式下请将新建或重命名工作表与写入单元格、样式或图片分开执行。本次未写入。"
                        .into(),
                );
            }
            let mut next_idx = app.wb.sheets.len();
            let mut sim_names: Vec<String> = app.wb.sheets.iter().map(|s| s.name.clone()).collect();
            let mut ops = Vec::with_capacity(self.sheet_ops.len());
            let mut created_sheets = Vec::new();
            let mut renamed_sheets = Vec::new();
            for op in self.sheet_ops {
                match op {
                    StagedSheetOp::Create { name } => {
                        ops.push(sheetcore::tx::SheetTabOp::Insert {
                            index: next_idx,
                            sheet: Box::new(sheetcore::tx::PortableNewSheet::blank(name.clone())),
                        });
                        sim_names.push(name.clone());
                        created_sheets.push(name);
                        next_idx += 1;
                    }
                    StagedSheetOp::Rename {
                        sheet_idx,
                        old_name,
                        new_name,
                    } => {
                        let cur_old = sim_names
                            .get(sheet_idx)
                            .cloned()
                            .unwrap_or_else(|| old_name.clone());
                        if cur_old != new_name {
                            ops.push(sheetcore::tx::SheetTabOp::Rename {
                                index: sheet_idx,
                                old_name: cur_old,
                                new_name: new_name.clone(),
                            });
                            if let Some(slot) = sim_names.get_mut(sheet_idx) {
                                *slot = new_name.clone();
                            }
                            renamed_sheets.push((old_name, new_name));
                        }
                    }
                }
            }
            // An appended sheet has no local identity yet. Keep its final name (including
            // any subsequent rename) until the matching transaction is installed.
            let active_sheet = sim_names[self.final_active_sheet.unwrap_or(app.sheet_idx)].clone();
            let pending_room_tx = if ops.is_empty() {
                None
            } else {
                Some(app.submit_room_sheet_tab_ops_tracked(ops, Some("AI 工作表操作"))?)
            };
            return Ok(CommitReceipt {
                undo_ids: Vec::new(),
                pending_room_tx,
                pending_room_sheet: None,
                pending_canvas_objects: false,
                pending_conditional_paste: false,
                stats: self.stats,
                active_sheet,
                created_sheets,
                renamed_sheets,
                exported_files: self.exported_files,
                output_root: self.output_root,
                mutated_workbook: false,
            });
        }

        if app.net.is_some() && self.pictures.values().any(|pics| !pics.is_empty()) {
            let has_other_writes = !batches.is_empty()
                || !self.sheet_ops.is_empty()
                || self.col_widths.values().any(|cols| !cols.is_empty())
                || self.row_heights.values().any(|rows| !rows.is_empty());
            if has_other_writes {
                return Err(
                    "协作模式下请将浮动图片与单元格、行高列宽或工作表操作分开执行。本次未写入。"
                        .into(),
                );
            }
            let mut edits = Vec::new();
            for (si, staged_pics) in self.pictures {
                if staged_pics.is_empty() || si >= app.wb.sheets.len() {
                    continue;
                }
                let sh = app.wb.sheet(si);
                let mut after = sh.pictures.clone();
                for sp in staged_pics {
                    after.push(sp.resolve(sh));
                }
                edits.push((si, after, Vec::new()));
            }
            let patch = sheetcore::canvas_sync::CanvasObjectsPatch::prepare_multi_sheet_pictures(
                &app.wb,
                &edits,
                "AI Python 插入图片",
            )
            .map_err(|e| e.message())?;
            let tx_id = app.submit_canvas_objects_in_room(patch)?;
            let pending_room_sheet = self.final_active_sheet.map(|si| app.wb.sheet(si).identity);
            return Ok(CommitReceipt {
                undo_ids: Vec::new(),
                pending_room_tx: Some(tx_id),
                pending_room_sheet,
                pending_canvas_objects: true,
                pending_conditional_paste: false,
                stats: self.stats,
                active_sheet: app.wb.sheet(app.sheet_idx).name.clone(),
                created_sheets: Vec::new(),
                renamed_sheets: Vec::new(),
                exported_files: self.exported_files,
                output_root: self.output_root,
                mutated_workbook: false,
            });
        }

        let checkpoint = app.undo.checkpoint();
        let orig_styles = app.wb.styles.clone();
        let was_dirty = app.wb.dirty;
        let orig_sheet_idx = app.sheet_idx;
        let orig_sheet_id = app.wb.sheets.get(orig_sheet_idx).map_or(0, |s| s.identity);
        let orig_undo_top = app.undo.top_undo_id();

        let step_ab_result = (|| -> Result<(Vec<String>, Vec<(String, String)>, bool), String> {
            let mut created_sheets = Vec::new();
            let mut renamed_sheets = Vec::new();
            let mut mutated = false;

            // A. Sheet tab ops (create / rename) in exact staged order.
            for op in self.sheet_ops {
                match op {
                    StagedSheetOp::Create { name } => {
                        let focus = (app.sheet_idx, app.sel.0, app.sel.1);
                        let intent = TxIntent::from_sheet_tab(SheetTabIntent::Append {
                            sheet: Box::new(Sheet::new_blank(name.clone())),
                        });
                        app.execute_local_tx(
                            intent,
                            Some(format!("AI Python 新建工作表「{name}」")),
                            focus,
                        )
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

            // B. All batches have passed the same permission, lock and coordinate
            // checks as ordinary writes. Consume them synchronously on this UI turn.
            app.wb.styles = styles;
            if images.is_empty() {
                if app
                    .commit_sandbox_cell_batches(batches, "AI Python 脚本写入")?
                    .is_some()
                {
                    mutated = true;
                }
            } else {
                mutated |= app.commit_sandbox_image_batches(batches, images)?;
            }
            for (mut intent, req, focus) in rich_pastes {
                let sources = Self::resolve_paste_formula_sources(app, &mut intent, false)?;
                match app.execute_sheet_paste_with_sources(
                    intent,
                    &req,
                    "AI Python 脚本写入",
                    focus,
                    sources,
                ) {
                    Ok(crate::tx_exec::ValuesBatchOutcome::Committed(outcome)) => {
                        if outcome.entry_id > 0 {
                            mutated = true;
                        }
                    }
                    Ok(crate::tx_exec::ValuesBatchOutcome::NoOp) => {}
                    Ok(crate::tx_exec::ValuesBatchOutcome::QueuedInRoom) => {
                        return Err("协作模式下富文本写入需要单独提交".into());
                    }
                    Err(
                        sheetcore::tx::TxError::CollabRejected
                        | sheetcore::tx::TxError::WriteBlocked,
                    ) if !app.status.is_empty() => {
                        return Err(app.status.clone());
                    }
                    Err(err) => {
                        return Err(err.message().to_owned());
                    }
                }
            }

            Ok((created_sheets, renamed_sheets, mutated))
        })();

        let (created_sheets, renamed_sheets, mut mutated) = match step_ab_result {
            Ok(ok) => ok,
            Err(err) => {
                let committed = app.undo.ids_since(checkpoint);
                let _ = app.rollback_internal_ai_commits(
                    &committed,
                    orig_sheet_idx,
                    orig_sheet_id,
                    was_dirty,
                    orig_undo_top,
                    Some(orig_styles),
                );
                return Err(err);
            }
        };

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
        // Recompute `fit="contain"` EMU offsets against the FINAL live cell pixel dimensions
        // (after Step C applied row heights & col widths) so image aspect ratio is invariant
        // regardless of whether the script resized cells before or after `wb_insert_image`.
        for (si, staged_pics) in self.pictures {
            if staged_pics.is_empty() || si >= app.wb.sheets.len() {
                continue;
            }
            let before = app.wb.sheet(si).pictures.clone();
            {
                let sh = app.wb.sheet_mut(si);
                let mut resolved_pics = Vec::with_capacity(staged_pics.len());
                for sp in staged_pics {
                    resolved_pics.push(sp.resolve(sh));
                }
                sh.pictures.extend(resolved_pics);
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

        if app.net.is_none() && !app.doc.collab.room_lost {
            app.undo.tag_group_since(checkpoint);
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
            pending_room_tx: None,
            pending_room_sheet: None,
            pending_canvas_objects: false,
            pending_conditional_paste: false,
            stats: self.stats,
            active_sheet,
            created_sheets,
            renamed_sheets,
            exported_files: self.exported_files,
            output_root: self.output_root,
            mutated_workbook: mutated,
        })
    }
}

mod business;
mod ledgers;
mod job_rules;
mod reuse;
#[cfg(test)]
pub(crate) use job_rules::JobPolicy;
#[cfg(not(test))]
use job_rules::JobPolicy;
mod file_workflow;

#[cfg(test)]
mod image_batch_tests;
#[cfg(test)]
mod m5p1;

/// Thread-safe (`Send`) host bridge that handles Python sandbox host calls
/// against a private CoW workbook snapshot and stages every mutation cleanly.
pub struct WorkbookBridge {
    working_wb: Workbook,
    reads: sheetcore::formula::deps::SnapshotReads,
    range_reads: BTreeMap<(usize, (u32, u32, u32, u32)), u64>,
    active_sheet_idx: usize,
    orig_sheet_ids: Vec<u64>,
    mounts: ReadOnlyMounts,
    output_dir: Option<CreateOnlyOutputDir>,
    sheet_ops: Vec<StagedSheetOp>,
    cell_edits: BTreeMap<usize, BTreeMap<(u32, u32), StagedCellEdit>>,
    cell_images: BTreeMap<String, CellImage>,
    row_heights: BTreeMap<usize, BTreeMap<u32, f32>>,
    col_widths: BTreeMap<usize, BTreeMap<u32, f32>>,
    pictures: BTreeMap<usize, Vec<StagedPicture>>,
    final_active_sheet: Option<usize>,
    total_image_bytes: usize,
    image_cache: io_helpers::ImageCache,
    table_wb_cache: io_helpers::TableWorkbookCache,
    file_usage: file_workflow::FileUsage,
    business: crate::ai_agent::business::Receipt,
    analyzed_workbook: bool,
    jobs: ledgers::Jobs,
    job_policy: JobPolicy,
    list_files_warning: Option<&'static str>,
    layout_edit_count: usize,
    stats: HostBridgeStats,
    progress: Option<Arc<SandboxProgress>>,
    cancel: Option<SandboxCancel>,
}

impl WorkbookBridge {
    /// Build a thread-safe host bridge from an immutable workbook reference and mount config.
    pub fn from_workbook(
        wb: &Workbook,
        active_sheet_idx: usize,
        input_mounts: &[MountSpec],
        output_dir: Option<OutputDirSpec>,
    ) -> Result<Self, GuardError> {
        Self::from_calculated_workbook(wb, wb, active_sheet_idx, input_mounts, output_dir)
    }

    pub(crate) fn from_calculated_workbook(
        wb: &Workbook,
        live: &Workbook,
        active_sheet_idx: usize,
        input_mounts: &[MountSpec],
        output_dir: Option<OutputDirSpec>,
    ) -> Result<Self, GuardError> {
        let mounts = ReadOnlyMounts::from_specs(input_mounts)?;
        let output_guard = match output_dir {
            Some(spec) => Some(CreateOnlyOutputDir::new(spec)?),
            None => None,
        };
        Self::with_snapshot(Self::capture_workbook(wb, live), active_sheet_idx, mounts, output_guard)
    }

    /// Build a host bridge directly from a workbook already captured via [`Self::capture_workbook`],
    /// eliminating redundant second `capture_workbook` clones.
    pub(crate) fn from_captured_snapshot(
        captured: Arc<Workbook>,
        active_sheet_idx: usize,
        input_mounts: &[MountSpec],
        output_dir: Option<OutputDirSpec>,
    ) -> Result<Self, GuardError> {
        let mounts = ReadOnlyMounts::from_specs(input_mounts)?;
        let output_guard = match output_dir {
            Some(spec) => Some(CreateOnlyOutputDir::new(spec)?),
            None => None,
        };
        Self::with_snapshot(
            Arc::unwrap_or_clone(captured),
            active_sheet_idx,
            mounts,
            output_guard,
        )
    }

    pub(crate) fn capture_workbook(wb: &Workbook, live: &Workbook) -> Workbook {
        let mut working_wb = wb.calc_snapshot_for_export(live);
        working_wb.decrypted = live.decrypted.clone();
        working_wb.encryption = live.encryption.clone().or_else(|| wb.encryption.clone());
        working_wb.source_encryption = live
            .source_encryption
            .clone()
            .or_else(|| wb.source_encryption.clone());
        working_wb.host_has_open_password =
            live.host_has_open_password || wb.host_has_open_password;
        working_wb.load_incomplete |= live.load_incomplete;
        // `calc_snapshot_workbook` omits drawing pictures, rich text, and freeze panes;
        // clone these lightweight Arc-backed fields so `export_sheet_image` and
        // `export_filtered_xlsx` preserve them faithfully.
        for (idx, dst) in working_wb.sheets.iter_mut().enumerate() {
            let Some(src) = live.sheets.get(idx).filter(|src| src.identity == dst.identity)
                .or_else(|| live.sheets.iter().find(|src| src.identity == dst.identity))
            else { continue };
            dst.pictures = src.pictures.clone();
            dst.pictures_dirty = src.pictures_dirty;
            dst.rich = src.rich.clone();
            dst.freeze = src.freeze;
            if dst.rows.revision() != src.rows.revision() {
                dst.rows = src.rows.clone();
            }
            if dst.cols.revision() != src.cols.revision() {
                dst.cols = src.cols.clone();
            }
        }
        working_wb
    }

    fn with_snapshot(
        working_wb: Workbook,
        active_sheet_idx: usize,
        mounts: ReadOnlyMounts,
        output_guard: Option<CreateOnlyOutputDir>,
    ) -> Result<Self, GuardError> {
        let orig_sheet_ids: Vec<u64> = working_wb.sheets.iter().map(|s| s.identity).collect();
        let active_sheet_idx = if working_wb.sheets.is_empty() {
            0
        } else {
            active_sheet_idx.min(working_wb.sheets.len() - 1)
        };
        Ok(Self {
            working_wb,
            reads: Default::default(),
            range_reads: Default::default(),
            active_sheet_idx,
            orig_sheet_ids,
            mounts,
            output_dir: output_guard,
            sheet_ops: Vec::new(),
            cell_edits: BTreeMap::new(),
            cell_images: BTreeMap::new(),
            row_heights: BTreeMap::new(),
            col_widths: BTreeMap::new(),
            pictures: BTreeMap::new(),
            final_active_sheet: None,
            total_image_bytes: 0,
            image_cache: io_helpers::ImageCache::new(),
            table_wb_cache: io_helpers::TableWorkbookCache::default(),
            file_usage: Default::default(),
            business: Default::default(),
            analyzed_workbook: false,
            jobs: Default::default(),
            job_policy: Default::default(),
            list_files_warning: None,
            layout_edit_count: 0,
            stats: HostBridgeStats::default(),
            progress: None,
            cancel: None,
        })
    }

    #[cfg(test)]
    pub(crate) fn with_job_policy(mut self, policy: JobPolicy) -> Self {
        self.job_policy = policy;
        self
    }

    pub(crate) fn range_reads(&self) -> impl Iterator<Item = (usize, (u32, u32, u32, u32), u64)> + '_ {
        self.range_reads.iter().map(|(&(si, rect), &hash)| (si, rect, hash))
    }

    pub(crate) fn output_root(&self) -> Option<&std::path::Path> {
        self.output_dir.as_ref().map(|o| o.host_root_path())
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

    /// Attach a shared [`SandboxProgress`] tracker so host operations update live
    /// counters (`cells_written`, `images_inserted`, `files_exported`) and refresh
    /// the watchdog activity heartbeat during slow image/export operations.
    #[allow(dead_code)]
    #[must_use]
    pub fn with_progress(mut self, progress: Arc<SandboxProgress>) -> Self {
        self.progress = Some(progress);
        self
    }

    /// Replace or clear the live [`SandboxProgress`] tracker.
    #[allow(dead_code)]
    pub fn set_progress(&mut self, progress: Option<Arc<SandboxProgress>>) {
        self.progress = progress;
    }

    /// Attach a shared [`SandboxCancel`] token so long-running host operations
    /// (directory listing, table reading, parallel batch image prep) abort promptly.
    #[allow(dead_code)]
    #[must_use]
    pub fn with_cancel(mut self, cancel: SandboxCancel) -> Self {
        self.cancel = Some(cancel);
        self
    }

    /// Replace or clear the cooperative [`SandboxCancel`] token.
    #[allow(dead_code)]
    pub fn set_cancel(&mut self, cancel: Option<SandboxCancel>) {
        self.cancel = cancel;
    }

    #[allow(dead_code)]
    pub fn progress(&self) -> Option<&Arc<SandboxProgress>> {
        self.progress.as_ref()
    }

    #[inline]
    fn touch_progress(&self) {
        if let Some(p) = &self.progress {
            p.touch_activity();
        }
    }

    #[inline]
    fn is_cancelled(&self) -> bool {
        self.cancel.as_ref().is_some_and(SandboxCancel::is_cancelled)
    }

    #[allow(dead_code)]
    pub fn stats(&self) -> &HostBridgeStats {
        &self.stats
    }

    #[allow(dead_code)]
    pub(crate) fn image_payload_bytes(&self) -> usize {
        self.total_image_bytes
    }

    pub fn exported_files(&self) -> &[CreatedOutputFile] {
        self.output_dir
            .as_ref()
            .map(CreateOnlyOutputDir::created_files)
            .unwrap_or(&[])
    }

    pub fn unverified_exported_files(&self) -> &[CreatedOutputFile] {
        self.output_dir
            .as_ref()
            .map(CreateOnlyOutputDir::unverified_files)
            .unwrap_or(&[])
    }

    /// Recompute EMU `off` for all staged `fit="contain"` pictures on `si`
    /// (optionally filtered to a specific row or column) against `working_wb`.
    fn refresh_contain_pictures(&mut self, si: usize, row_filter: Option<u32>, col_filter: Option<u32>) {
        let Some(staged_list) = self.pictures.get_mut(&si) else {
            return;
        };
        if si >= self.working_wb.sheets.len() {
            return;
        }
        let sh = self.working_wb.sheet(si);
        for sp in staged_list.iter_mut() {
            let Some((img_w, img_h)) = sp.contain_dims else {
                continue;
            };
            let r = sp.picture.rect.0;
            let c = sp.picture.rect.1;
            if row_filter.is_some_and(|rf| rf != r) || col_filter.is_some_and(|cf| cf != c) {
                continue;
            }
            let off = compute_contain_picture_off(sh.cols.size(c), sh.rows.size(r), img_w, img_h);
            sp.picture.rect = (r, c, r, c);
            sp.picture.off = off;
        }
    }

    /// Consume the bridge and extract the [`StagedWorkbookPatch`].
    /// Call ONLY after the sandbox script succeeds.
    pub fn into_patch(mut self) -> StagedWorkbookPatch {
        let pic_sheets: Vec<usize> = self.pictures.keys().copied().collect();
        for si in pic_sheets {
            self.refresh_contain_pictures(si, None, None);
        }
        // 改名时工作副本里的公式已经跟着更新，暂存的仍是写入时的旧名。
        if self.sheet_ops.iter().any(|op| matches!(op, StagedSheetOp::Rename { .. })) {
            for (&si, edits) in &mut self.cell_edits {
                let Some(sheet) = self.working_wb.sheets.get(si) else {
                    continue;
                };
                for (&(r, c), edit) in edits {
                    if let Some(cell) = edit.cell.as_mut().filter(|cell| cell.formula.is_some())
                        && let Some(current) = sheet.formula_of(r, c)
                    {
                        cell.formula = Some(current.into());
                    }
                }
            }
        }
        let exported_files = self
            .output_dir
            .as_ref()
            .map(|o| o.created_files().to_vec())
            .unwrap_or_default();
        let output_root = self
            .output_dir
            .as_ref()
            .map(|o| o.host_root_path().to_path_buf());
        StagedWorkbookPatch {
            orig_sheet_ids: self.orig_sheet_ids,
            sheet_ops: self.sheet_ops,
            cell_edits: self.cell_edits,
            cell_images: self.cell_images,
            row_heights: self.row_heights,
            col_widths: self.col_widths,
            pictures: self.pictures,
            final_active_sheet: self.final_active_sheet,
            stats: self.stats,
            exported_files,
            output_root,
        }
    }

    fn resolve_sheet_idx(&self, name: Option<&str>) -> Result<usize, HostResponse> {
        match sheet_ref::given(name) {
            None => {
                if self.active_sheet_idx < self.working_wb.sheets.len() {
                    Ok(self.active_sheet_idx)
                } else {
                    Err(HostResponse::runtime_error("workbook has no active sheet"))
                }
            }
            Some(wanted) => {
                sheet_ref::find(self.working_wb.sheets.iter().map(|s| s.name.as_str()), wanted)
                    .ok_or_else(|| {
                        let avail: Vec<&str> =
                            self.working_wb.sheets.iter().map(|s| s.name.as_str()).collect();
                        HostResponse::value_error(format!(
                            "sheet '{wanted}' not found; available: {}",
                            avail.join(", ")
                        ))
                    })
            }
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
                let trimmed = s.trim();
                if allow_clear && (trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none")) {
                    return Ok(Some(None));
                }
                parse_hex_rgb(trimmed)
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

    fn parse_optional_font_hex(
        val: Option<&JsonValue>,
    ) -> Result<(bool, Option<[u8; 3]>), HostResponse> {
        match val {
            None | Some(JsonValue::Null) => Ok((false, None)),
            Some(JsonValue::String(s)) => {
                let trimmed = s.trim();
                if trimmed.is_empty()
                    || trimmed.eq_ignore_ascii_case("auto")
                    || trimmed.eq_ignore_ascii_case("default")
                {
                    return Ok((true, None));
                }
                parse_hex_rgb(trimmed)
                    .map(|rgb| (false, Some(rgb)))
                    .ok_or_else(|| {
                        HostResponse::value_error(
                            "font_hex must be a #RRGGBB hex color string or 'auto'",
                        )
                    })
            }
            Some(_) => Err(HostResponse::type_error(
                "font_hex must be a #RRGGBB string or None",
            )),
        }
    }

    fn normalize_host_format(raw: Option<String>) -> Option<String> {
        raw.map(|s| {
            if s.trim().is_empty() || s.trim().eq_ignore_ascii_case("general") {
                String::new()
            } else {
                s
            }
        })
    }

    pub(crate) fn parse_host_extended_style<'a>(
        entries: impl Iterator<Item = (&'a String, &'a JsonValue)>,
    ) -> Result<crate::ai_agent::style::AiStyleSpec, HostResponse> {
        let mut filtered = serde_json::Map::new();
        for (k, v) in entries {
            if k == "style" {
                match v {
                    JsonValue::Null => continue,
                    JsonValue::Object(nested) => {
                        let mut clean_nested = serde_json::Map::new();
                        for (nk, nv) in nested {
                            if nv.is_null()
                                && matches!(
                                    nk.as_str(),
                                    "fill_hex" | "fill_rgb" | "fill_pattern" | "diagonal"
                                )
                            {
                                continue;
                            }
                            clean_nested.insert(nk.clone(), nv.clone());
                        }
                        filtered.insert("style".to_owned(), JsonValue::Object(clean_nested));
                    }
                    _ => {
                        return Err(HostResponse::type_error("style must be a dict or None"));
                    }
                }
                continue;
            }
            if !EXT_STYLE_KEYS.contains(&k.as_str()) {
                continue;
            }
            // In Python host calls, `None` means "leave unchanged" rather than clearing.
            if v.is_null() {
                continue;
            }
            filtered.insert(k.clone(), v.clone());
        }
        if filtered.is_empty() {
            return Ok(crate::ai_agent::style::AiStyleSpec::default());
        }
        crate::ai_agent::style::AiStyleSpec::parse_fields(&JsonValue::Object(filtered))
            .map_err(HostResponse::value_error)
    }

    fn apply_staged_cell(&mut self, si: usize, r: u32, c: u32, edit: StagedCellEdit) {
        if edit.cell.is_some() || (self.working_wb.precision_as_displayed && edit.has_style()) {
            self.reads.record((si, r, c));
        }
        if let Some(ref cell) = edit.cell {
            self.working_wb.sheet_mut(si).set(r, c, cell.clone());
            self.file_usage.remove_embedded((si, r, c));
        }
        if edit.has_style() {
            let sid = self.working_wb.sheet(si).style_of(r, c);
            let mut st = self.working_wb.styles.get(sid).clone();
            edit.apply_style(&mut st);
            let nsid = self.working_wb.styles.intern_derived(sid, st);
            self.working_wb.sheet_mut(si).set_style(r, c, nsid);
        }
        if let Some(ref runs) = edit.rich_runs {
            self.working_wb.sheets[si].rich.insert((r, c), runs.clone());
        } else if edit.cell.is_some() {
            self.working_wb.sheets[si].rich.remove(&(r, c));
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

    /// A legacy array cannot carry truncation metadata. Surface it in the tool receipt.
    pub(crate) fn list_files_warning(&self) -> Option<&'static str> {
        self.list_files_warning
    }

    fn op_list_files(&mut self, req: &HostRequest) -> HostResponse {
        let dir_val = req
            .param(0, "virtual_dir")
            .or_else(|| req.kwargs.get("path"))
            .or_else(|| req.kwargs.get("dir"));
        let virtual_dir = match dir_val {
            None | Some(JsonValue::Null) => self.mounts.default_list_dir().to_owned(),
            Some(JsonValue::String(s)) if !s.trim().is_empty() => s.clone(),
            Some(JsonValue::String(_)) => self.mounts.default_list_dir().to_owned(),
            Some(_) => {
                return HostResponse::type_error(
                    "parameter 'virtual_dir' must be a string or None",
                );
            }
        };
        let recursive = match Self::parse_optional_bool_param(req, 1, "recursive") {
            Ok(v) => v.unwrap_or(false),
            Err(e) => return e,
        };
        let exts_val = req
            .param(2, "exts")
            .or_else(|| req.kwargs.get("extensions"))
            .or_else(|| req.kwargs.get("ext"));
        let exts: Option<Vec<String>> = match exts_val {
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
        let include_dirs = match Self::parse_optional_bool_param(req, 3, "include_dirs") {
            Ok(v) => v.unwrap_or(false),
            Err(e) => return e,
        };
        let paged = req.name == "list_files_page";
        let mut offset = 0;
        let mut limit = io_helpers::MAX_LIST_FILES_ENTRIES;
        if paged {
            if let Some(v) = req.param(4, "offset") {
                let Some(n) = v.as_u64().and_then(|n| usize::try_from(n).ok()) else {
                    return HostResponse::value_error("offset must be a non-negative integer");
                };
                offset = n;
            }
            if let Some(v) = req.param(5, "limit") {
                let Some(n) = v
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    .filter(|n| (1..=io_helpers::MAX_LIST_FILES_ENTRIES).contains(n))
                else {
                    return HostResponse::value_error(format!(
                        "limit must be an integer from 1 to {}",
                        io_helpers::MAX_LIST_FILES_ENTRIES
                    ));
                };
                limit = n;
            }
        }
        let mut page = match self.mounts.list_files_page(
            &virtual_dir,
            recursive,
            exts.as_deref(),
            limit,
            include_dirs,
            offset,
            self.progress.as_deref(),
            self.cancel.as_ref(),
        ) {
            Ok(page) => page,
            Err(e) => return e.into(),
        };
        let warning = if page.incomplete {
            Some(
                "目录扫描达到深度或目录数量上限，或部分条目无法读取。请缩小范围，分子目录检查，勿将结果视为完整清单。",
            )
        } else if page.has_more && !paged {
            Some(
                "list_files 仅返回前 5000 项。请用 list_files_page 从 offset=0 开始，按 next_offset 继续，勿将本次结果视为完整清单。",
            )
        } else {
            None
        };
        if warning.is_some() {
            self.list_files_warning = warning;
        }
        if !paged {
            page.entries.sort_by(|a, b| a.path.cmp(&b.path));
            return HostResponse::ok(io_helpers::file_entries_json(page.entries));
        }
        let next_offset = page
            .has_more
            .then(|| offset.saturating_add(page.entries.len()));
        let mut result = json!({
            "truncated": page.has_more || page.incomplete,
            "next_offset": next_offset,
            "warning": warning,
        });
        result["entries"] = io_helpers::file_entries_json(page.entries);
        HostResponse::ok(result)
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
        match io_helpers::read_text_str_with_progress(
            &mut self.mounts,
            vpath,
            max_bytes,
            self.progress.as_deref(),
            self.cancel.as_ref(),
        ) {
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
        let mut page = io_helpers::TablePage::default();
        for (pos, name, dst) in [
            (4, "offset", &mut page.offset),
            (5, "col_offset", &mut page.col_offset),
        ] {
            if let Some(value) = req.param(pos, name) {
                let Some(n) = value.as_u64().and_then(|v| usize::try_from(v).ok()) else {
                    return HostResponse::value_error(format!("{name} must be a non-negative integer"));
                };
                *dst = n;
            }
        }
        match self.read_attachment(vpath, sheet.as_deref(), max_rows, max_cols, page) {
            Ok(val) => HostResponse::ok(val),
            Err(e) => e.into(),
        }
    }

    fn op_image_info(&mut self, req: &HostRequest) -> HostResponse {
        let Some(vpath) = req.arg_str(0, "virtual_path") else {
            return HostResponse::type_error("image_info requires virtual_path string");
        };
        match io_helpers::image_info_json_with_progress(
            &mut self.mounts,
            vpath,
            self.progress.as_deref(),
            self.cancel.as_ref(),
        ) {
            Ok(v) => HostResponse::ok(v),
            Err(e) => e.into(),
        }
    }

    fn op_wb_sheets(&mut self) -> HostResponse {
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

    fn op_wb_read_range(&mut self, req: &HostRequest) -> HostResponse {
        let mut sheet_param = match Self::parse_optional_str_param(req, 0, "sheet") {
            Ok(s) => s,
            Err(e) => return e,
        };
        let mut range_param = match Self::parse_optional_str_param(req, 1, "range") {
            Ok(s) => s,
            Err(e) => return e,
        };
        let values_only = match Self::parse_optional_bool_param(req, 2, "values_only") {
            Ok(v) => v.unwrap_or(false),
            Err(e) => return e,
        };
        // Ergonomic shortcut: `:` is illegal in Excel sheet names, so if the caller passed
        // a single positional arg like `wb_read_range("A1:D10")` (with or without
        // `values_only=...`), treat it as the range on the active sheet.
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

        // A "used" read also depends on cells added beyond the previous bounds,
        // including the first insertion into an initially empty sheet.
        let used = range_str.eq_ignore_ascii_case("used");
        let whole_sheet = (0, 0, 1_048_575, 16_383);
        let include_formulas = !values_only;
        let (r1, c1, r2, c2) = if used {
            match sh.used_bounds() {
                Some(bounds) => bounds,
                None => {
                    self.range_reads.entry((si, whole_sheet)).or_insert_with(|| {
                        crate::ai_agent::python_range_hash(&self.working_wb, si, whole_sheet)
                    });
                    return HostResponse::range_data(RangeData {
                        sheet: sh.name.clone(),
                        range: String::new(),
                        start_row: 1,
                        start_col: 1,
                        rows: 0,
                        cols: 0,
                        values: Vec::new(),
                        sparse_formulas: Vec::new(),
                        include_formulas,
                    });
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

        let observed = if used { whole_sheet } else { (r1, c1, r2, c2) };
        self.range_reads.entry((si, observed)).or_insert_with(|| {
            crate::ai_agent::python_range_hash(&self.working_wb, si, observed)
        });
        let rows = row_count as usize;
        let cols = col_count as usize;
        let mut values = Vec::with_capacity(rows);
        let mut sparse_formulas = Vec::new();
        for (r_off, r) in (r1..=r2).enumerate() {
            let mut vrow = Vec::with_capacity(cols);
            for (c_off, c) in (c1..=c2).enumerate() {
                if let Some(cell) = sh.get(r, c) {
                    vrow.push(RangeCellValue::from_sheet_value(&cell.value));
                    if include_formulas
                        && !self.working_wb.is_formula_hidden(si, r, c)
                        && let Some(f) = cell.formula.as_deref()
                        && !f.is_empty()
                        && !crate::ai_quick_actions::formula_hidden(&self.working_wb.styles, sh, r, c)
                    {
                        sparse_formulas.push((
                            r_off,
                            c_off,
                            format!("={}", f.trim_start_matches('=')),
                        ));
                    }
                } else {
                    vrow.push(RangeCellValue::Null);
                }
            }
            values.push(vrow);
        }

        HostResponse::range_data(RangeData {
            sheet: sh.name.clone(),
            range: crate::range_label((r1, c1), (r2, c2)),
            start_row: r1 + 1,
            start_col: c1 + 1,
            rows,
            cols,
            values,
            sparse_formulas,
            include_formulas,
        })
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
            Ok(s) => Self::normalize_host_format(s),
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
        let (clear_font_color, font) =
            match Self::parse_optional_font_hex(req.param(8, "font_hex")) {
                Ok(f) => f,
                Err(e) => return e,
            };
        let mut style_ext = match Self::parse_host_extended_style(req.kwargs.iter()) {
            Ok(s) => s,
            Err(e) => return e,
        };
        if clear_font_color {
            style_ext.clear_font_color = true;
            style_ext.font_rgb = None;
        }

        let val_param = req.param(2, "value");
        let rich_val = req
            .kwargs
            .get("rich_runs")
            .filter(|v| !v.is_null())
            .or_else(|| req.kwargs.get("runs").filter(|v| !v.is_null()));
        let has_style = format.is_some()
            || bold.is_some()
            || fill.is_some()
            || font.is_some()
            || !style_ext.is_empty();
        let (cell, rich_runs) = if let Some(rv) = rich_val {
            if formula.is_some() {
                return HostResponse::value_error("rich_runs cannot be combined with formula");
            }
            let runs = match crate::ai_agent::style::parse_rich_runs_json(rv) {
                Ok(r) => r,
                Err(e) => return HostResponse::value_error(e),
            };
            let concat = sheetcore::richtext::runs_text(&runs);
            if let Some(v) = val_param
                && !v.is_null()
                && v.as_str() != Some(concat.as_str())
            {
                return HostResponse::value_error(
                    "rich_runs concatenated text does not match value",
                );
            }
            (
                Some(Cell {
                    value: Value::Text(concat.into()),
                    formula: None,
                }),
                Some(runs),
            )
        } else {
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
            (cell, None)
        };

        let mut edit = StagedCellEdit {
            cell,
            embed_image_id: None,
            rich_runs,
            format,
            bold,
            fill,
            font,
            style_ext,
        };
        edit.clear_shadowed_ext();
        if edit.cell.is_none() && !edit.has_style() {
            return HostResponse::ok_none();
        }
        self.apply_staged_cell(si, r, c, edit);
        self.stats.cells_written += 1;
        if let Some(p) = &self.progress {
            p.add_cells(1);
        }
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
            if let Some(key) = obj.keys().find(|k| {
                !CELL_EDIT_KEYS.contains(&k.as_str()) && !EXT_STYLE_KEYS.contains(&k.as_str())
            }) {
                return HostResponse::value_error(format!(
                    "edits[{idx}] has an unknown key '{key}'"
                ));
            }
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
                Some(JsonValue::String(s)) => Self::normalize_host_format(Some(s.clone())),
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
            let (clear_font_color, font) = match Self::parse_optional_font_hex(obj.get("font_hex"))
            {
                Ok(f) => f,
                Err(e) => return e,
            };
            let mut style_ext = match Self::parse_host_extended_style(obj.iter()) {
                Ok(s) => s,
                Err(e) => return e,
            };
            if clear_font_color {
                style_ext.clear_font_color = true;
                style_ext.font_rgb = None;
            }
            let rich_val = obj
                .get("rich_runs")
                .filter(|v| !v.is_null())
                .or_else(|| obj.get("runs").filter(|v| !v.is_null()));
            let (cell, rich_runs) = if let Some(rv) = rich_val {
                if formula.is_some() {
                    return HostResponse::value_error(format!(
                        "edits[{idx}]: rich_runs cannot be combined with formula"
                    ));
                }
                let runs = match crate::ai_agent::style::parse_rich_runs_json(rv) {
                    Ok(r) => r,
                    Err(e) => {
                        return HostResponse::value_error(format!("edits[{idx}].rich_runs: {e}"));
                    }
                };
                let concat = sheetcore::richtext::runs_text(&runs);
                if let Some(v) = obj.get("value")
                    && !v.is_null()
                    && v.as_str() != Some(concat.as_str())
                {
                    return HostResponse::value_error(format!(
                        "edits[{idx}]: rich_runs concatenated text does not match value"
                    ));
                }
                (
                    Some(Cell {
                        value: Value::Text(concat.into()),
                        formula: None,
                    }),
                    Some(runs),
                )
            } else {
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
                (cell, None)
            };
            let mut edit = StagedCellEdit {
                cell,
                embed_image_id: None,
                rich_runs,
                format,
                bold,
                fill,
                font,
                style_ext,
            };
            edit.clear_shadowed_ext();
            if edit.cell.is_some() || edit.has_style() {
                parsed.push((si, r, c, edit));
            }
        }

        let written = parsed.len();
        for (si, r, c, edit) in parsed {
            self.apply_staged_cell(si, r, c, edit);
        }
        self.stats.cells_written += written;
        if let Some(p) = &self.progress {
            p.add_cells(written);
        }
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
        self.refresh_contain_pictures(si, Some(r), None);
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
        self.refresh_contain_pictures(si, None, Some(c));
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
        let op = op.trim().to_ascii_lowercase();
        // 新表名去掉首尾空格，已有工作表按原文查找。
        let name = if op == "create" { name_raw.trim() } else { name_raw };
        if name.is_empty() {
            return HostResponse::value_error("sheet name cannot be empty");
        }
        match op.as_str() {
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
                    sheet: Box::new(Sheet::new_blank(name)),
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
                self.reads.invalidate();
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
                self.reads.invalidate();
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

    fn parse_fit_mode(raw: &str) -> Result<&'static str, HostResponse> {
        let norm = raw.trim().to_ascii_lowercase();
        match norm.as_str() {
            "" | "contain" | "cell" => Ok("contain"),
            "embed" => Ok("embed"),
            "stretch" => Ok("stretch"),
            "original" | "native" => Ok("original"),
            _ => Err(HostResponse::value_error(format!(
                "unsupported fit mode '{norm}'; expected 'contain', 'embed', or 'stretch'"
            ))),
        }
    }

    fn parse_max_dim_px_val(val: Option<&JsonValue>, default_val: u32) -> Result<u32, HostResponse> {
        match val {
            None | Some(JsonValue::Null) => Ok(default_val),
            Some(v) => match v.as_i64() {
                Some(n)
                    if n >= i64::from(MIN_MAX_DIM_PX) && n <= i64::from(HARD_MAX_DIM_PX) =>
                {
                    Ok(n as u32)
                }
                Some(_) => Err(HostResponse::value_error(format!(
                    "max_dim_px must be between {MIN_MAX_DIM_PX} and {HARD_MAX_DIM_PX}"
                ))),
                None => Err(HostResponse::type_error("max_dim_px must be an integer")),
            },
        }
    }

    fn stage_prepared_image(
        &mut self,
        si: usize,
        r: u32,
        c: u32,
        vpath: &str,
        fit_mode: &'static str,
        prepared: PreparedImage,
    ) -> JsonValue {
        let byte_len = prepared.bytes.len();
        let file_label = vpath
            .rsplit(['/', '\\'])
            .next()
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        if fit_mode == "embed" {
            let alt = file_label.unwrap_or_else(|| "image".to_owned());
            let data_arc = prepared.bytes;
            let mut hash = Sha256::new();
            hash.update(data_arc.as_slice());
            hash.update(alt.as_bytes());
            let base_id = format!("ID_{}", hex::encode_upper(&hash.finalize()[..16]));
            let mut id = base_id.clone();
            let mut suffix = 1u32;
            while self
                .working_wb
                .cell_images
                .get(&id)
                .is_some_and(|existing| existing.data.as_slice() != data_arc.as_slice())
            {
                id = format!("{base_id}_{suffix}");
                suffix = suffix.saturating_add(1);
            }
            let asset = CellImage {
                data: data_arc,
                ext: prepared.ext.clone(),
                alt: alt.clone(),
                width: prepared.stored_width,
                height: prepared.stored_height,
            };
            let formula = format!("_xlfn.DISPIMG(\"{id}\",1)");
            let cell = Cell {
                value: Value::Text(alt.into()),
                formula: Some(formula.into()),
            };
            self.working_wb.cell_images.insert(id.clone(), asset.clone());
            self.working_wb.cell_image_catalog.insert(id.clone());
            self.working_wb.retired_cell_images.remove(&id);
            self.cell_images.entry(id.clone()).or_insert(asset);
            self.apply_staged_cell(
                si,
                r,
                c,
                StagedCellEdit {
                    cell: Some(cell),
                    embed_image_id: Some(id.clone()),
                    ..Default::default()
                },
            );
            self.file_usage.record_image(vpath, Some((si, r, c)));
            self.total_image_bytes += byte_len;
            self.stats.images_inserted += 1;
            if let Some(p) = &self.progress {
                p.inc_images();
            }
            return json!({
                "width": prepared.orig_width,
                "height": prepared.orig_height,
                "stored_width": prepared.stored_width,
                "stored_height": prepared.stored_height,
                "format": prepared.ext,
                "bytes": byte_len,
                "fit": "embed",
                "image_id": id,
            });
        }

        let (rect, off, contain_dims) = match fit_mode {
            "contain" => {
                let sh = self.working_wb.sheet(si);
                let off = compute_contain_picture_off(
                    sh.cols.size(c),
                    sh.rows.size(r),
                    prepared.stored_width,
                    prepared.stored_height,
                );
                (
                    (r, c, r, c),
                    off,
                    Some((prepared.stored_width, prepared.stored_height)),
                )
            }
            "stretch" => (
                (
                    r,
                    c,
                    r.saturating_add(1).min(1_048_575),
                    c.saturating_add(1).min(16_383),
                ),
                [0; 4],
                None,
            ),
            _ => {
                let cols = (prepared.stored_width.saturating_add(63) / 64).max(1);
                let rows = (prepared.stored_height.saturating_add(19) / 20).max(1);
                (
                    (
                        r,
                        c,
                        r.saturating_add(rows).min(1_048_575),
                        c.saturating_add(cols).min(16_383),
                    ),
                    [0; 4],
                    None,
                )
            }
        };

        let part = sheetcore::pic_write::memory_part(&prepared.bytes, &prepared.ext);
        let pic_num = self.working_wb.sheet(si).pictures.len()
            + self.pictures.get(&si).map_or(0, Vec::len)
            + 1;
        let pic_name = file_label.unwrap_or_else(|| format!("图片 {pic_num}"));

        let picture = Picture {
            rect,
            off,
            part,
            data: Some(prepared.bytes),
            ext: prepared.ext.clone(),
            name: pic_name,
            rot_deg: 0.0,
            crop: [0.0; 4],
            ..Default::default()
        };

        self.pictures.entry(si).or_default().push(StagedPicture {
            picture,
            contain_dims,
        });
        self.file_usage.record_image(vpath, None);
        self.total_image_bytes += byte_len;
        self.stats.images_inserted += 1;
        if let Some(p) = &self.progress {
            p.inc_images();
        }

        json!({
            "width": prepared.orig_width,
            "height": prepared.orig_height,
            "stored_width": prepared.stored_width,
            "stored_height": prepared.stored_height,
            "format": prepared.ext,
            "bytes": byte_len,
            "fit": fit_mode,
        })
    }

    fn op_wb_insert_image(&mut self, req: &HostRequest) -> HostResponse {
        if self.stats.images_inserted >= MAX_IMAGES_PER_SCRIPT {
            return HostResponse::value_error(format!(
                "IMAGE_COUNT_LIMIT: image insertion limit exceeded ({MAX_IMAGES_PER_SCRIPT} images per script). Use plan_image_batches(paths) and a separate run_python call per batch."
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
        let fit_mode = match Self::parse_optional_str_param(req, 4, "fit") {
            Ok(Some(s)) => match Self::parse_fit_mode(&s) {
                Ok(mode) => mode,
                Err(e) => return e,
            },
            Ok(None) => "contain",
            Err(e) => return e,
        };
        let max_dim_px = match Self::parse_max_dim_px_val(req.param(5, "max_dim_px"), DEFAULT_MAX_DIM_PX)
        {
            Ok(px) => px,
            Err(e) => return e,
        };

        let prepared = match io_helpers::prepare_images_batch_parallel(
            &mut self.mounts,
            &[(vpath.to_owned(), max_dim_px)],
            &mut self.image_cache,
            MAX_TOTAL_IMAGE_BYTES.saturating_sub(self.total_image_bytes),
            self.progress.as_deref(),
            self.cancel.as_ref(),
        ) {
            Ok(mut items) => items.pop().expect("one requested image"),
            Err(e) => return e.into(),
        };

        let summary = self.stage_prepared_image(si, r, c, vpath, fit_mode, prepared);
        HostResponse::ok(summary)
    }

    fn op_wb_insert_images(&mut self, req: &HostRequest) -> HostResponse {
        struct ParsedImageItem {
            si: usize,
            row: u32,
            col: u32,
            vpath: String,
            fit_mode: &'static str,
        }

        let Some(items_val) = req.param(0, "items") else {
            return HostResponse::type_error("wb_insert_images requires 'items' list");
        };
        let Some(items) = items_val.as_array() else {
            return HostResponse::type_error("items must be a list of image insert dicts");
        };

        let default_sheet = match Self::parse_optional_str_param(req, 1, "sheet") {
            Ok(s) => s,
            Err(e) => return e,
        };
        let default_si = match self.resolve_sheet_idx(default_sheet.as_deref()) {
            Ok(si) => si,
            Err(e) => return e,
        };
        let default_fit = match Self::parse_optional_str_param(req, 2, "fit") {
            Ok(Some(s)) => match Self::parse_fit_mode(&s) {
                Ok(mode) => mode,
                Err(e) => return e,
            },
            Ok(None) => "contain",
            Err(e) => return e,
        };
        let default_max_dim_px =
            match Self::parse_max_dim_px_val(req.param(3, "max_dim_px"), DEFAULT_MAX_DIM_PX) {
                Ok(px) => px,
                Err(e) => return e,
            };

        if items.is_empty() {
            return HostResponse::ok(json!({ "inserted": 0, "images": [] }));
        }
        if self.stats.images_inserted.saturating_add(items.len()) > MAX_IMAGES_PER_SCRIPT {
            return HostResponse::value_error(format!(
                "IMAGE_COUNT_LIMIT: image insertion limit exceeded (max {MAX_IMAGES_PER_SCRIPT} images per script). Use plan_image_batches(paths) and a separate run_python call per batch."
            ));
        }

        // Parse & validate all items up front (all-or-nothing before reading/staging any image).
        let mut parsed: Vec<ParsedImageItem> = Vec::with_capacity(items.len());
        let mut prep_inputs: Vec<(String, u32)> = Vec::with_capacity(items.len());
        for (idx, item) in items.iter().enumerate() {
            let Some(obj) = item.as_object() else {
                return HostResponse::type_error(format!("items[{idx}] must be a dict"));
            };
            let si = match obj.get("sheet") {
                None | Some(JsonValue::Null) => default_si,
                Some(JsonValue::String(s)) => match self.resolve_sheet_idx(Some(s)) {
                    Ok(si) => si,
                    Err(e) => return e,
                },
                Some(_) => {
                    return HostResponse::type_error(format!(
                        "items[{idx}].sheet must be a string"
                    ));
                }
            };
            let (row, col) = match obj.get("cell") {
                Some(JsonValue::String(cell_addr)) => match parse_a1_checked(cell_addr) {
                    Some(rc) => rc,
                    None => {
                        return HostResponse::value_error(format!(
                            "items[{idx}].cell invalid A1 address '{cell_addr}'"
                        ));
                    }
                },
                Some(JsonValue::Null) | None => {
                    if let (Some(rv), Some(cv)) = (obj.get("row"), obj.get("col")) {
                        let r = match Self::parse_row_0based(rv) {
                            Ok(r) => r,
                            Err(e) => return e,
                        };
                        let c = match parse_col_0based(cv) {
                            Ok(c) => c,
                            Err(m) => {
                                return HostResponse::value_error(format!("items[{idx}].col: {m}"));
                            }
                        };
                        (r, c)
                    } else {
                        return HostResponse::value_error(format!(
                            "items[{idx}] must specify either 'cell' (e.g. 'B2') or both 'row' and 'col'"
                        ));
                    }
                }
                Some(_) => {
                    return HostResponse::type_error(format!(
                        "items[{idx}].cell must be an A1 address string"
                    ));
                }
            };
            let vpath = match obj.get("virtual_path").or_else(|| obj.get("path")) {
                Some(JsonValue::String(s)) if !s.trim().is_empty() => s.clone(),
                Some(JsonValue::String(_)) => {
                    return HostResponse::value_error(format!(
                        "items[{idx}].virtual_path cannot be empty"
                    ));
                }
                None | Some(JsonValue::Null) => {
                    return HostResponse::type_error(format!(
                        "items[{idx}] requires 'virtual_path' (or 'path') string"
                    ));
                }
                Some(_) => {
                    return HostResponse::type_error(format!(
                        "items[{idx}].virtual_path must be a string"
                    ));
                }
            };
            let fit_mode = match obj.get("fit") {
                None | Some(JsonValue::Null) => default_fit,
                Some(JsonValue::String(s)) if s.trim().is_empty() => default_fit,
                Some(JsonValue::String(s)) => match Self::parse_fit_mode(s) {
                    Ok(mode) => mode,
                    Err(e) => return e,
                },
                Some(_) => {
                    return HostResponse::type_error(format!("items[{idx}].fit must be a string"));
                }
            };
            let max_dim_px = match Self::parse_max_dim_px_val(obj.get("max_dim_px"), default_max_dim_px)
            {
                Ok(px) => px,
                Err(e) => return e,
            };

            prep_inputs.push((vpath.clone(), max_dim_px));
            parsed.push(ParsedImageItem {
                si,
                row,
                col,
                vpath,
                fit_mode,
            });
        }

        let prepared_list = match io_helpers::prepare_images_batch_parallel(
            &mut self.mounts,
            &prep_inputs,
            &mut self.image_cache,
            MAX_TOTAL_IMAGE_BYTES.saturating_sub(self.total_image_bytes),
            self.progress.as_deref(),
            self.cancel.as_ref(),
        ) {
            Ok(list) => list,
            Err(e) => return e.into(),
        };

        let mut summaries = Vec::with_capacity(parsed.len());
        for (item, prepared) in parsed.into_iter().zip(prepared_list) {
            let sheet_name = self.working_wb.sheet(item.si).name.clone();
            let mut summary = self.stage_prepared_image(
                item.si,
                item.row,
                item.col,
                &item.vpath,
                item.fit_mode,
                prepared,
            );
            if let Some(map) = summary.as_object_mut() {
                map.insert("sheet".into(), JsonValue::String(sheet_name));
                map.insert("row".into(), json!(item.row + 1));
                map.insert("col".into(), json!(item.col + 1));
                map.insert("cell".into(), JsonValue::String(crate::cell_name(item.row, item.col)));
            }
            summaries.push(summary);
        }

        HostResponse::ok(json!({
            "inserted": summaries.len(),
            "images": summaries,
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
        match io_helpers::export_new_xlsx_file_with_progress(
            output_dir,
            rel_path,
            sheets_data,
            self.progress.as_deref(),
        ) {
            Ok((created, sheet_names)) => {
                self.stats.files_exported += 1;
                if let Some(p) = &self.progress {
                    p.inc_exported();
                }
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

    fn op_export_filtered_xlsx(&mut self, req: &HostRequest) -> HostResponse {
        let Some(rel_path) = req.arg_str(0, "rel_path") else {
            return HostResponse::type_error("export_filtered_xlsx requires 'rel_path' string");
        };
        let Some(rows_val) = req.param(1, "row_indices") else {
            return HostResponse::type_error(
                "export_filtered_xlsx requires 'row_indices' list of 1-based row integers",
            );
        };
        let Some(rows_arr) = rows_val.as_array() else {
            return HostResponse::type_error(
                "row_indices must be a list of 1-based row integers",
            );
        };
        let mut row_indices = Vec::with_capacity(rows_arr.len());
        for (idx, item) in rows_arr.iter().enumerate() {
            let Some(r) = item.as_i64() else {
                return HostResponse::type_error(format!(
                    "row_indices[{idx}] must be an integer >= 1"
                ));
            };
            if !(1..=MAX_ROW_1BASED).contains(&r) {
                return HostResponse::value_error(format!(
                    "row_indices[{idx}] must be in 1..={MAX_ROW_1BASED}, got {r}"
                ));
            }
            row_indices.push(r as u32);
        }
        let sheet = match Self::parse_optional_str_param(req, 2, "sheet") {
            Ok(s) => s,
            Err(e) => return e,
        };
        let si = match self.resolve_sheet_idx(sheet.as_deref()) {
            Ok(si) => si,
            Err(e) => return e,
        };
        let header_rows = match req.param(3, "header_rows") {
            None | Some(JsonValue::Null) => 1u32,
            Some(v) => match v.as_i64() {
                Some(n) if (0..=i64::from(io_helpers::MAX_FILTERED_HEADER_ROWS)).contains(&n) => {
                    n as u32
                }
                Some(n) => {
                    return HostResponse::value_error(format!(
                        "header_rows must be in 0..={}, got {n}",
                        io_helpers::MAX_FILTERED_HEADER_ROWS
                    ));
                }
                None => return HostResponse::type_error("header_rows must be an integer >= 0"),
            },
        };
        let include_images = match Self::parse_optional_bool_param(req, 4, "include_images") {
            Ok(v) => v.unwrap_or(true),
            Err(e) => return e,
        };
        let values_only = match Self::parse_optional_bool_param(req, 5, "values_only") {
            Ok(v) => v.unwrap_or(false),
            Err(e) => return e,
        };
        let Some(output_dir) = self.output_dir.as_mut() else {
            return HostResponse::permission_error(
                "create-only output directory is not authorized for this session",
            );
        };
        let staged = self.pictures.get(&si).into_iter().flatten().map(|sp| &sp.picture);
        match io_helpers::export_filtered_xlsx_file_cancelable(
            output_dir,
            &self.working_wb,
            si,
            staged,
            rel_path,
            &row_indices,
            header_rows,
            include_images,
            values_only,
            self.progress.as_deref(),
            self.cancel.as_ref(),
        ) {
            Ok(receipt) => {
                self.stats.files_exported += 1;
                if let Some(p) = &self.progress {
                    p.inc_exported();
                }
                HostResponse::ok(json!({
                    "path": receipt.created.virtual_path,
                    "relative_path": receipt.created.relative_path,
                    "sheet": receipt.sheet_name,
                    "rows": receipt.rows_written,
                    "images": receipt.images_copied,
                    "formulas_as_values": receipt.formulas_as_values,
                    "bytes": receipt.created.bytes_written,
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
        self.touch_progress();
        let Some(output_dir) = self.output_dir.as_mut() else {
            return HostResponse::permission_error(
                "create-only output directory is not authorized for this session",
            );
        };
        let extra_pictures: Vec<&Picture> = self
            .pictures
            .get(&si)
            .map(|list| list.iter().map(|sp| &sp.picture).collect())
            .unwrap_or_default();
        let result = io_helpers::export_sheet_image_file_with_extra_pictures(
            output_dir,
            &self.working_wb,
            si,
            rel_path,
            index_or_cell,
            &extra_pictures,
        );
        self.touch_progress();
        match result {
            Ok((created, fmt)) => {
                self.stats.files_exported += 1;
                if let Some(p) = &self.progress {
                    p.inc_exported();
                }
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
        self.touch_progress();
        if self.is_cancelled() {
            return HostResponse::runtime_error("operation cancelled");
        }
        #[cfg(test)]
        if !self.job_policy.allows_evaluation_call(&req) {
            return HostResponse::permission_error("调用超出业务评测范围");
        }
        if matches!(req.name.as_str(), "export_new_xlsx" | "export_filtered_xlsx" | "export_sheet_image")
            && let Err(reason) = self.job_policy.requirements.allow_export()
        {
            return HostResponse::permission_error(reason);
        }
        // An image addressed by cell can depend on a formula. Looking up a
        // floating picture by its integer index never consumes a cell value.
        let reads_values = matches!(req.name.as_str(), "wb_read_range" | "export_filtered_xlsx")
            || (req.name == "export_sheet_image"
                && req.param(1, "index_or_cell").is_some_and(|v| v.as_i64().is_none()));
        if reads_values {
            let running = std::sync::atomic::AtomicBool::new(false);
            let cancel = self.cancel.as_ref().map_or(&running, |c| c.0.as_ref());
            if !self.reads.prepare(&mut self.working_wb, cancel) {
                return HostResponse::runtime_error("operation cancelled");
            }
        }
        let response = match req.name.as_str() {
            "list_files" | "list_files_page" => self.op_list_files(&req),
            "plan_image_batches" | "verify_files" => self.op_file_workflow(&req),
            "analyze_tables" => self.op_analyze_tables(&req),
            "reconcile_ledgers" | "combine_tables" => self.op_business_job(&req),
            "match_keys" => match (req.param(0, "keys"), req.param(1, "candidates")) {
                (Some(keys), Some(candidates)) if req.args.len() + req.kwargs.len() == 2 => {
                    match crate::ai_agent::native_plan::match_keys(keys, candidates) {
                        Ok(report) => HostResponse::ok(report),
                        Err(error) => HostResponse::value_error(error),
                    }
                }
                _ => HostResponse::type_error("match_keys(keys, candidates) 需要两个一维数组"),
            },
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
            "wb_insert_images" => self.op_wb_insert_images(&req),
            "export_new_xlsx" => self.op_export_new_xlsx(&req),
            "export_filtered_xlsx" => self.op_export_filtered_xlsx(&req),
            "export_sheet_image" => self.op_export_sheet_image(&req),
            other => HostResponse::err(
                HostExcType::NameError,
                format!("unknown sandbox host function: '{other}'"),
            ),
        };
        if self.analyzed_workbook && (!self.cell_edits.is_empty() || !self.sheet_ops.is_empty()) {
            self.business.invalidate();
            self.jobs.invalidate();
        }
        if req.name == "read_text"
            && matches!(&response, HostResponse::Ok { .. })
            && let Some(path) = req.arg_str(0, "virtual_path")
        {
            self.file_usage.record_read(path);
        }
        response
    }
}

pub(crate) fn parse_a1_range(range: &str) -> Option<(u32, u32, u32, u32)> {
    let (a, b) = range.split_once(':').unwrap_or((range, range));
    let (ra, ca) = parse_a1_checked(a)?;
    let (rb, cb) = parse_a1_checked(b)?;
    Some((ra.min(rb), ca.min(cb), ra.max(rb), ca.max(cb)))
}

#[cfg(test)]
mod unit_tests {
    mod external_formulas;
    mod staged_readiness;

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
            HostResponse::RangeData(data) => data.into_json(),
            HostResponse::Err { exc_type, message } => {
                panic!("expected Ok, got {exc_type:?}: {message}");
            }
        }
    }

    fn unwrap_err(resp: HostResponse) -> (HostExcType, String) {
        match resp {
            HostResponse::Err { exc_type, message } => (exc_type, message),
            HostResponse::Ok { value } => panic!("expected Err, got Ok({value})"),
            HostResponse::RangeData(data) => panic!("expected Err, got RangeData({data:?})"),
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
    fn list_files_page_resumes_filtered_scans_and_warns_legacy_callers() {
        let env = crate::test_env::TestEnv::new("sbx-page");
        let root = env.path("input");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        for path in ["a.png", "b.txt", "c.png", "sub/d.PNG", "sub/e.png"] {
            std::fs::write(root.join(path), []).unwrap();
        }
        let mounts = mount_specs_from_paths(std::slice::from_ref(&root));
        let mut bridge =
            WorkbookBridge::from_workbook(&Workbook::new_blank(), 0, &mounts, None).unwrap();
        // Run the new host function through the real Python worker as well.
        let mut cfg = crate::ai_sandbox::SandboxConfig::new(
            r#"
offset = 0
names = []
while offset is not None:
    page = list_files_page('/input', recursive=True, exts=['png'], offset=offset, limit=2)
    names.extend([x['name'] for x in page['entries']])
    offset = page['next_offset']
names
"#,
        );
        cfg.input_mounts = mounts.clone();
        let result =
            crate::ai_sandbox::run_sandbox_subprocess(&cfg, &mut bridge, &SandboxCancel::new())
                .unwrap();
        assert_eq!(result.value, json!(["a.png", "c.png", "d.PNG", "e.png"]));
        let scan = |offset, limit| {
            req(
                "list_files_page",
                vec![json!("/input"), json!(true), json!([".png"])],
                vec![("offset", json!(offset)), ("limit", json!(limit))],
            )
        };
        let first = unwrap_ok(bridge.handle_call(scan(0, 2)));
        assert_eq!(first["entries"][0]["name"], "a.png");
        assert_eq!(first["entries"][1]["name"], "c.png");
        assert_eq!(first["next_offset"], 2);
        assert_eq!(first["truncated"], true);
        let last = unwrap_ok(bridge.handle_call(scan(2, 2)));
        assert_eq!(last["entries"][0]["name"], "d.PNG");
        assert_eq!(last["entries"][1]["name"], "e.png");
        assert_eq!(last["truncated"], false, "exactly full last page");
        assert!(last["next_offset"].is_null());
        assert!(bridge.list_files_warning().is_none());
        for (offset, limit) in [(-1, 1), (0, 0), (0, 5001)] {
            assert_eq!(
                unwrap_err(bridge.handle_call(scan(offset, limit))).0,
                HostExcType::ValueError
            );
        }

        // Exercise the actual public limit, with a directory counting as one item.
        for i in 4..io_helpers::MAX_LIST_FILES_ENTRIES {
            std::fs::File::create(root.join(format!("z{i}.txt"))).unwrap();
        }
        let legacy = || {
            req(
                "list_files",
                vec![json!("/input")],
                vec![("include_dirs", json!(true))],
            )
        };
        let exact = unwrap_ok(bridge.handle_call(legacy()));
        assert_eq!(
            exact.as_array().unwrap().len(),
            io_helpers::MAX_LIST_FILES_ENTRIES
        );
        assert!(bridge.list_files_warning().is_none());
        std::fs::File::create(root.join("zz.txt")).unwrap();
        let capped = unwrap_ok(bridge.handle_call(legacy()));
        assert_eq!(capped, exact);
        assert!(
            bridge
                .list_files_warning()
                .unwrap()
                .contains("list_files_page")
        );
        let tail = unwrap_ok(bridge.handle_call(req(
            "list_files_page",
            vec![json!("/input")],
            vec![("include_dirs", json!(true)), ("offset", json!(5000))],
        )));
        assert_eq!(tail["entries"][0]["name"], "zz.txt");
        assert_eq!(tail["truncated"], false);
    }

    #[test]
    fn image_budget_rejects_early_and_cache_shares_bytes_without_stale_reuse() {
        let env = crate::test_env::TestEnv::new("sbx-image-cache");
        let root = env.path("input");
        std::fs::create_dir_all(&root).unwrap();
        let bytes = make_png(64, 32);
        std::fs::write(root.join("a.png"), &bytes).unwrap();
        std::fs::write(root.join("copy.png"), &bytes).unwrap();
        let mounts = mount_specs_from_paths(std::slice::from_ref(&root));
        let mut bridge =
            WorkbookBridge::from_workbook(&Workbook::new_blank(), 0, &mounts, None).unwrap();
        let single = |row| {
            req(
                "wb_insert_image",
                vec![json!(row), json!(1), json!("/input/a.png")],
                vec![],
            )
        };
        // Budget is per placement even on cache hits. Reject before attempting later missing paths.
        bridge.total_image_bytes = MAX_TOTAL_IMAGE_BYTES - 2 * bytes.len() + 1;
        let err = unwrap_err(bridge.handle_call(req(
            "wb_insert_images",
            vec![json!([
                {"cell":"A1","path":"/input/a.png"},
                {"cell":"A2","path":"/input/a.png"},
                {"cell":"A3","path":"/input/missing.png"}
            ])],
            vec![],
        )));
        assert_eq!(err.0, HostExcType::ValueError);
        assert!(err.1.contains("MiB"));
        assert!(bridge.image_cache.is_empty());
        assert_eq!(bridge.stats().images_inserted, 0);
        bridge.total_image_bytes = MAX_TOTAL_IMAGE_BYTES - 2 * bytes.len();
        unwrap_ok(bridge.handle_call(single(1)));
        unwrap_ok(bridge.handle_call(single(2)));
        assert_eq!(bridge.total_image_bytes, MAX_TOTAL_IMAGE_BYTES);
        assert_eq!(
            unwrap_err(bridge.handle_call(single(3))).0,
            HostExcType::ValueError
        );
        assert_eq!(bridge.stats().images_inserted, 2);
        bridge.total_image_bytes = 2 * bytes.len();

        unwrap_ok(bridge.handle_call(req(
            "wb_insert_images",
            vec![json!([
                {"cell":"A3","path":"/input/copy.png"},
                {"cell":"A4","path":"/input/a.png","max_dim_px":16},
                {"cell":"A5","path":"/input/copy.png","max_dim_px":16}
            ])],
            vec![],
        )));
        assert_eq!(bridge.image_cache.len(), 2);
        let pics = &bridge.pictures[&0];
        let data = |i: usize| pics[i].picture.data.as_ref().unwrap();
        assert!(Arc::ptr_eq(data(0), data(1)) && Arc::ptr_eq(data(0), data(2)));
        assert!(Arc::ptr_eq(data(3), data(4)));
        assert!(!Arc::ptr_eq(data(0), data(3)));
        std::fs::write(root.join("a.png"), make_png(128, 32)).unwrap();
        let changed = unwrap_ok(bridge.handle_call(single(6)));
        assert_eq!(changed["width"], 128);
        assert_eq!(bridge.image_cache.len(), 3);

        // Two full worker groups plus a final single job, all in request order.
        let jobs: Vec<_> = (0u32..9)
            .map(|i| json!({"row": i + 7, "col": 1, "path": "/input/a.png", "max_dim_px": 20 + i}))
            .collect();
        let result = unwrap_ok(bridge.handle_call(req(
            "wb_insert_images",
            vec![JsonValue::Array(jobs)],
            vec![],
        )));
        for (i, image) in result["images"].as_array().unwrap().iter().enumerate() {
            assert_eq!(image["stored_width"], 20 + i);
            assert_eq!(image["row"], 7 + i);
        }
        assert_eq!(bridge.stats().images_inserted, 15);
    }

    // Insert inside ai_sandbox/host_ops.rs mod unit_tests, beside the existing
    // filtered_export_borrows_staged_pictures_and_respects_image_switch test.
    #[test]
    fn filtered_export_projects_native_image_by_selected_row_and_image_switch() {
        use crate::data_reorder::vm05::{self, Seed};
        let env = crate::test_env::TestEnv::new("vm05-export");
        let src = env.path("records.xlsx");
        let book = vm05::source(&src, Seed::Band);
        let original = std::fs::read(&src).unwrap();
        let out = env.path("out");
        std::fs::create_dir_all(&out).unwrap();
        let mut bridge =
            WorkbookBridge::from_workbook(&book, 0, &[], Some(OutputDirSpec::new(out.clone())))
                .unwrap();
        assert_eq!(bridge.working_wb.sheet(0).rich_vm.len(), 3);
        for (name, row, include) in [
            ("plain.xlsx", 4, true),
            ("off.xlsx", 2, false),
            ("filtered.xlsx", 2, true),
            ("first.xlsx", 1, true),
        ] {
            let res = unwrap_ok(bridge.handle_call(req(
                "export_filtered_xlsx",
                vec![json!(name), json!([row])],
                vec![
                    ("header_rows", json!(0)),
                    ("values_only", json!(false)),
                    ("include_images", json!(include)),
                ],
            )));
            let file = out.join(name);
            let disk = sheetcore::xlsx::load(&file).unwrap();
            let s = disk.sheet(0);
            let keep = row != 4 && include;
            if row == 4 {
                assert_eq!(s.value(0, 0), sheetcore::Value::Number(88.));
            } else {
                assert_eq!(
                    s.value(0, 1),
                    sheetcore::Value::Number(if row == 2 { 10. } else { 20. })
                );
            }
            assert_eq!(s.rich_vm.len(), usize::from(keep), "{name}");
            if keep {
                assert_eq!(vm05::rgb(&file, &disk, 0, 0, 0), vm05::rgb_for(row - 1));
            }
            assert_eq!(res["images"], usize::from(keep), "{name}");
            env.retain_xlsx(&format!("vm-export-{row}-{include}"), &file);
            assert_eq!(res["rows"], 1);
            assert_eq!(std::fs::read(&src).unwrap(), original);
        }
    }

    #[test]
    fn filtered_export_rejects_only_selected_broken_native_links_without_publishing() {
        use crate::data_reorder::vm05::{self, Seed};
        use sheetcore::{fixups, xlsx};
        let env = crate::test_env::TestEnv::new("vm05-broken");
        for (case, part, old, new) in [
            (
                "absent",
                "xl/richData/_rels/richValueRel.xml.rels",
                "../media/image2.png",
                "../media/missing.png",
            ),
            (
                "foreign",
                "xl/richData/richValueRel.xml",
                r#"r:id="rId2""#,
                r#"xmlns:f="urn:example" f:id="rId2""#,
            ),
            (
                "unknown",
                "xl/richData/rdrichvaluestructure.xml",
                r#"t="_localImage""#,
                r#"t="_unknown""#,
            ),
            (
                "wrong-slot",
                "xl/richData/rdrichvalue.xml",
                "<v>1</v><v>5</v>",
                "<v>19</v><v>5</v>",
            ),
        ] {
            let src = env.path(&format!("{case}.xlsx"));
            drop(vm05::source(&src, Seed::Band));
            let xml = String::from_utf8(xlsx::read_part(&src, part).unwrap()).unwrap();
            assert_eq!(xml.matches(old).count(), 1);
            fixups::write_parts(&src, &[(part.into(), xml.replace(old, new).into_bytes())])
                .unwrap();
            let bytes = std::fs::read(&src).unwrap();
            let wb = xlsx::load(&src).unwrap();
            assert_eq!(wb.sheet(0).rich_vm.len(), 3);
            let out = env.path(case);
            std::fs::create_dir_all(&out).unwrap();
            let mut bridge =
                WorkbookBridge::from_workbook(&wb, 0, &[], Some(OutputDirSpec::new(out.clone())))
                    .unwrap();
            let mut export = |name: &str, row: usize, images: bool| {
                bridge.handle_call(req(
                    "export_filtered_xlsx",
                    vec![json!(name), json!([row])],
                    vec![
                        ("header_rows", json!(0)),
                        ("values_only", json!(true)),
                        ("include_images", json!(images)),
                    ],
                ))
            };
            let (_, why) = unwrap_err(export("fail.xlsx", 2, true));
            assert!(why.contains("图片"), "{case}: {why}");
            assert!(std::fs::read_dir(&out).unwrap().next().is_none());
            let masked = unwrap_ok(export("no-images.xlsx", 2, false));
            assert_eq!(masked["images"], 0);
            assert!(
                xlsx::load(&out.join("no-images.xlsx"))
                    .unwrap()
                    .sheet(0)
                    .rich_vm
                    .is_empty()
            );
            if case != "unknown" {
                let ok = unwrap_ok(export("first.xlsx", 1, true));
                let p = out.join("first.xlsx");
                assert_eq!(ok["images"], 1);
                assert_eq!(
                    vm05::rgb(&p, &xlsx::load(&p).unwrap(), 0, 0, 0),
                    vm05::rgb_for(0)
                );
                assert_eq!(
                    fixups::parts(&p)
                        .iter()
                        .filter(|n| n.starts_with("xl/media/"))
                        .count(),
                    1
                );
            }
            assert_eq!(std::fs::read(&src).unwrap(), bytes);
        }
    }

    #[test]
    fn filtered_native_image_uses_the_real_relationship_with_a_foreign_attribute_before_it() {
        use crate::data_reorder::vm05::{self, Seed};
        use sheetcore::{fixups, xlsx};
        let env = crate::test_env::TestEnv::new("vm05-owned");
        let src = env.path("owned.xlsx");
        drop(vm05::source(&src, Seed::Rows));
        let part = "xl/richData/richValueRel.xml";
        let raw = String::from_utf8(xlsx::read_part(&src, part).unwrap()).unwrap();
        let tag = r#"<rel r:id="rId2"/>"#;
        assert_eq!(raw.matches(tag).count(), 1);
        // 关系次序保留。别名指向蓝色图，名称相同的外来属性为红色，旧的数字索引对应绿色。
        let new=raw.replace(tag, r#"<rel xmlns:f="urn:other" xmlns:o="http://schemas.openxmlformats.org/officeDocument/2006/relationships" f:id="rId1" o:id="rId3"/>"#);
        fixups::write_parts(&src, &[(part.into(), new.into_bytes())]).unwrap();
        let wb = xlsx::load(&src).unwrap();
        let original = std::fs::read(&src).unwrap();
        let out = env.path("out");
        std::fs::create_dir_all(&out).unwrap();
        let mut bridge =
            WorkbookBridge::from_workbook(&wb, 0, &[], Some(OutputDirSpec::new(out.clone())))
                .unwrap();
        let response = unwrap_ok(bridge.handle_call(req(
            "export_filtered_xlsx",
            vec![json!("second.xlsx"), json!([2])],
            vec![("header_rows", json!(0)), ("include_images", json!(true))],
        )));
        assert_eq!(response["images"], 1);
        let p = out.join("second.xlsx");
        let disk = xlsx::load(&p).unwrap();
        assert_eq!(vm05::rgb(&p, &disk, 0, 0, 0), vm05::rgb_for(2));
        assert_eq!(disk.sheet(0).value(0, 1), sheetcore::Value::Number(10.));
        assert_eq!(std::fs::read(&src).unwrap(), original);
    }

    #[test]
    fn filtered_spill_selection_and_native_pictures_share_one_final_row_map() {
        use crate::test_env::FixtureSheets as _;
        use crate::data_reorder::vm05::{self, Seed};
        use sheetcore::{Cell, CellRef, Value, formula::recalc_all_force as recalc, xlsx};
        let env = crate::test_env::TestEnv::new("vm05-array-map");
        let source = env.path("input.xlsx");
        let mut w = vm05::source(&source, Seed::Rows);
        w.fixture_sheet_mut(0).set(
            1,
            2,
            Cell {
                value: Value::Empty,
                formula: Some("=SEQUENCE(2)".into()),
            },
        );
        recalc(&mut w);
        assert_eq!(w.sheet(0).value(2, 2), Value::Number(2.));
        assert!(w.sheet(0).spilled.contains(&CellRef::new(2, 2)));
        let out = env.path("out");
        std::fs::create_dir_all(&out).unwrap();
        let mut bridge =
            WorkbookBridge::from_workbook(&w, 0, &[], Some(OutputDirSpec::new(out.clone())))
                .unwrap();
        for (case, rows, values_only, images, conversions) in [
            ("full", vec![2usize, 3], false, true, 0),
            ("full-no-images", vec![2, 3], false, false, 0),
            ("head", vec![2], false, true, 1),
            ("tail", vec![3], false, true, 0),
            ("reverse", vec![3, 2], false, true, 1),
            ("values", vec![2, 3], true, true, 0),
            ("values-off", vec![2, 3], true, false, 0),
        ] {
            let name = format!("{case}.xlsx");
            let reply = unwrap_ok(bridge.handle_call(req(
                "export_filtered_xlsx",
                vec![json!(name), json!(rows)],
                vec![
                    ("header_rows", json!(1)),
                    ("include_images", json!(images)),
                    ("values_only", json!(values_only)),
                ],
            )));
            let expected = if images { rows.len() + 1 } else { 0 };
            assert_eq!(reply["images"], expected, "{case}");
            assert_eq!(reply["rows"], rows.len() + 1, "{case}");
            assert_eq!(reply["formulas_as_values"], conversions, "{case}");
            let p = out.join(name);
            let mut back = xlsx::load(&p).unwrap();
            let keep = !values_only && rows == [2, 3];
            env.retain_xlsx(&format!("vm-filter-{case}"), &p);
            for round in 0..2 {
                if round == 1 {
                    recalc(&mut back);
                }
                let sheet = back.sheet(0);
                assert_eq!(sheet.rich_vm.len(), expected, "{case}/{round}");
                assert_eq!(sheet.formula_of(1, 2).is_some(), keep, "{case}/{round}");
                assert_eq!(
                    sheet.spilled.contains(&CellRef::new(2, 2)),
                    keep,
                    "{case}/{round}"
                );
                assert_eq!(
                    sheet.value((rows.len() + 1) as u32, 2),
                    Value::Empty,
                    "{case}/{round}"
                );
                for (dst, &row) in rows.iter().enumerate() {
                    let r = dst as u32 + 1;
                    assert_eq!(
                        sheet.value(r, 2),
                        Value::Number((row - 1) as f64),
                        "{case}/{round}"
                    );
                    assert_eq!(
                        sheet.value(r, 1),
                        Value::Number(if row == 2 { 10. } else { 30. })
                    );
                    if images {
                        assert_eq!(
                            vm05::rgb(&p, &back, 0, r, 0),
                            vm05::rgb_for(row - 1),
                            "{case}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn filtered_export_borrows_staged_pictures_and_respects_image_switch() {
        let env = crate::test_env::TestEnv::new("sbx-staged-export");
        let root = env.path("input");
        let out = env.path("output");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&out).unwrap();
        let png = make_png(48, 24);
        std::fs::write(root.join("a.png"), &png).unwrap();
        let mounts = mount_specs_from_paths(&[root]);
        let mut bridge = WorkbookBridge::from_workbook(
            &Workbook::new_blank(),
            0,
            &mounts,
            Some(OutputDirSpec::new(out.clone())),
        )
        .unwrap();
        unwrap_ok(bridge.handle_call(req(
            "wb_set_cell",
            vec![json!(3), json!(1), json!("kept")],
            vec![],
        )));
        unwrap_ok(bridge.handle_call(req(
            "wb_insert_images",
            vec![json!([{"cell":"B3","path":"/input/a.png"},{"cell":"C4","path":"/input/a.png"}])],
            vec![],
        )));
        for (name, include) in [("with.xlsx", true), ("without.xlsx", false)] {
            let receipt = unwrap_ok(bridge.handle_call(req(
                "export_filtered_xlsx",
                vec![json!(name), json!([3])],
                vec![
                    ("include_images", json!(include)),
                    ("header_rows", json!(0)),
                ],
            )));
            assert_eq!(receipt["images"], usize::from(include));
            let loaded = sheetcore::xlsx::load(&out.join(name)).unwrap();
            assert_eq!(loaded.sheet(0).value(0, 0), Value::Text("kept".into()));
            assert_eq!(loaded.sheet(0).pictures.len(), usize::from(include));
            if include {
                let pic = &loaded.sheet(0).pictures[0];
                assert_eq!((pic.rect.0, pic.rect.1), (0, 1));
                assert_eq!(
                    sheetcore::pic::read_part(&out.join(name), &pic.part).unwrap(),
                    png
                );
            }
        }
        assert!(bridge.working_wb.sheet(0).pictures.is_empty());
        assert_eq!(bridge.pictures[&0].len(), 2);
        unwrap_ok(bridge.handle_call(req(
            "export_sheet_image",
            vec![json!("copy.png"), json!("B3")],
            vec![],
        )));
        assert_eq!(std::fs::read(out.join("copy.png")).unwrap(), png);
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
    fn staged_overwrite_count_uses_original_cells_and_deduplicated_content_edits() {
        let mut wb = Workbook::new_blank();
        for row in 0..51 {
            wb.sheet_mut(0).set(row, 0, Cell { value: Value::Number(9.0), formula: None });
        }
        let mut bridge = WorkbookBridge::from_workbook(&wb, 0, &[], None).unwrap();
        let edits: Vec<_> = (1..=50).map(|row| json!({
            "row": row, "col": 1, "value": 1
        })).collect();
        unwrap_ok(bridge.handle_call(req("wb_set_cells", vec![json!(edits)], vec![])));
        // Repeated content writes, newly populated blanks and styles don't add overwrites.
        for row in [1, 52, 52] {
            unwrap_ok(bridge.handle_call(req(
                "wb_set_cell", vec![json!(row), json!(1), json!(2)], vec![],
            )));
        }
        bridge.apply_staged_cell(0, 50, 0, StagedCellEdit {
            bold: Some(true), ..Default::default()
        });
        assert_eq!(bridge.into_patch().overwritten_non_blank_cells(&wb), 50);
        assert_eq!(wb.sheet(0).value(0, 0), Value::Number(9.0));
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
            timeline: Vec::new(),
            error: None,
            undo_ids: Vec::new(),
            exported_files: Vec::new(),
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
        assert_eq!(img1["fit"], "contain");

        let img2 = unwrap_ok(bridge.handle_call(req(
            "wb_insert_image",
            vec![json!(3), json!("B"), json!("/input/图二.webp")],
            vec![],
        )));
        assert_eq!(img2["format"], "png");
        assert_eq!(img2["fit"], "contain");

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
        // Default fit="contain" anchors inside single cell (1, 1, 1, 1) with non-negative EMU off
        // recomputed against final cell size 160x90 -> preserves 2:1 aspect ratio!
        let pic0 = &app.wb.sheets[1].pictures[0];
        assert_eq!(pic0.rect, (1, 1, 1, 1));
        assert!(pic0.off[0] >= 0 && pic0.off[2] > pic0.off[0]);
        assert!(pic0.off[1] >= 0 && pic0.off[3] > pic0.off[1]);
        let ratio0 = (pic0.off[2] - pic0.off[0]) as f64 / (pic0.off[3] - pic0.off[1]) as f64;
        assert!((ratio0 - 2.0).abs() < 0.01, "expected 2.0 aspect ratio, got {ratio0}");
        assert!((app.wb.sheets[1].rows.size(1) - 90.0).abs() < 0.5);
        assert!((app.wb.sheets[1].cols.size(1) - 160.0).abs() < 0.5);

        // Save to .xlsx and reload to confirm pictures + cells + layout survive cleanly
        let saved = env.path("out_with_pics.xlsx");
        sheetcore::xlsx::save_atomic(&saved, &app.wb).unwrap();
        let reloaded = sheetcore::xlsx::load(&saved).unwrap();
        assert_eq!(reloaded.sheets.len(), 2);
        assert_eq!(reloaded.sheets[1].name, "图片清单");
        assert_eq!(reloaded.sheets[1].pictures.len(), 2);
        assert_eq!(reloaded.sheets[1].pictures[0].rect, (1, 1, 1, 1));
        assert_eq!(reloaded.sheets[1].pictures[0].off, pic0.off);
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
    fn m41_ai_cross_sheet_denial_leaves_live_room_and_style_pool_untouched() {
        let env = crate::test_env::TestEnv::new("m41-ai-atomic-room");
        let (mut host, mut guest) = crate::data_reorder::sort_apps_with_baseline(&env, |wb| {
            wb.sheets[0].name = "First".into();
            let mut second = Sheet::new("Second");
            let mut unlocked = wb.styles.get(0).clone();
            unlocked.locked = false;
            second.set_style(0, 0, wb.styles.intern(unlocked));
            second.protection = Some(Default::default());
            wb.sheets.push(second);
        });
        let before = (host.undo.depth(), host.doc_gen, host.wb.dirty, host.wb.styles.len());
        let clock = host.doc.collab.peer.as_ref().unwrap().clock;
        let mut bridge = WorkbookBridge::from_app(&host, &[], None).unwrap();
        unwrap_ok(bridge.handle_call(req(
            "wb_set_cells",
            vec![json!([
                {"sheet":"First", "cell":"C3", "value":777, "format":"0.00000"},
                {"sheet":"Second", "cell":"A1", "bold":true}
            ])],
            vec![],
        )));
        let err = bridge.into_patch().commit_to_app(&mut host).unwrap_err();
        assert!(err.contains("受保护"), "{err}");
        assert_eq!(before, (host.undo.depth(), host.doc_gen, host.wb.dirty, host.wb.styles.len()));
        assert_eq!(host.doc.collab.peer.as_ref().unwrap().clock, clock);
        assert_eq!(host.wb.sheet(0).value(2, 2), Value::Empty);
        assert_eq!(host.wb.sheet(0).style_of(2, 2), 0);

        // Wait for a later value on the same connection so the guest assertion
        // cannot pass just because an earlier broadcast is still in flight.
        host.execute_cell_batch_tx_opts(
            CellBatchIntent {
                sheet: 0,
                writes: vec![CellWrite::cell(3, 2, Cell {
                    value: Value::Number(33.0),
                    formula: None,
                })],
            },
            None, (0, 3, 2), false, true,
        ).unwrap();
        crate::data_reorder::until(&mut host, &mut guest, |_, g| {
            g.wb.sheet(0).value(3, 2) == Value::Number(33.0)
        });
        assert_eq!(guest.wb.sheet(0).value(2, 2), Value::Empty);
        assert_eq!(guest.wb.sheet(0).style_of(2, 2), 0);
    }

    #[test]
    fn m41_ai_checks_value_and_format_permissions_per_target() {
        use crate::ai_agent::ToolCallSpec;
        let _env = crate::test_env::TestEnv::new("m41-ai-per-target");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        let mut unlocked = app.wb.styles.get(0).clone();
        unlocked.locked = false;
        let sid = app.wb.styles.intern(unlocked);
        app.wb.sheets[0].set_style(0, 0, sid);
        app.wb.sheets[0].protection = Some(Default::default());
        let before = (app.undo.depth(), app.doc_gen, app.wb.dirty, app.wb.styles.len());
        for (name, arguments) in [
            ("set_cells", json!({"edits":[{"cell":"A1","value":7,"bold":true}]})),
            ("set_cells", json!({"edits":[{"cell":"A1","value":7},{"cell":"A1","bold":true}]})),
            ("fill_formula_range", json!({"range":"A1:A1","top_left_formula":"=2+2","format":"0.00"})),
        ] {
            let call = ToolCallSpec { name: name.into(), arguments };
            let (_, result) = app.apply_ai_write_tool_for_test(&call, true).unwrap_err();
            assert!(result["error"].as_str().unwrap().contains("受保护"), "{result}");
            assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);
            assert_eq!(app.wb.sheet(0).style_of(0, 0), sid);
            assert_eq!(before, (app.undo.depth(), app.doc_gen, app.wb.dirty, app.wb.styles.len()));
        }

        // Formatting is independently allowed on locked B1. Only A1 needs
        // permission to write content, even when both edits share one batch.
        app.wb.sheets[0].protection.as_mut().unwrap().perms.format_cells = true;
        let mut bridge = WorkbookBridge::from_app(&app, &[], None).unwrap();
        unwrap_ok(bridge.handle_call(req(
            "wb_set_cells",
            vec![json!([{"cell":"A1","value":7}, {"cell":"B1","bold":true}])],
            vec![],
        )));
        let receipt = bridge.into_patch().commit_to_app(&mut app).unwrap();
        assert_eq!(receipt.undo_ids.len(), 1);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(7.0));
        let b1 = app.wb.styles.get(app.wb.sheet(0).style_of(0, 1));
        assert!(b1.bold && b1.locked);
        let call = ToolCallSpec {
            name: "set_cells".into(),
            arguments: json!({"edits":[{"cell":"B1","value":8,"bold":false}]}),
        };
        assert!(app.apply_ai_write_tool_for_test(&call, true).is_err());
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Empty);
        assert!(app.wb.styles.get(app.wb.sheet(0).style_of(0, 1)).bold);
    }

    #[test]
    fn python_cell_entries_take_the_color_key_reads_return_and_refuse_unknown_ones() {
        let _env = crate::test_env::TestEnv::new("python-cell-keys");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        let mut bridge = WorkbookBridge::from_app(&app, &[], None).unwrap();
        let cells = json!([{"cell": "A1", "value": 1, "color_hex": "#102030", "italic": true}]);
        unwrap_ok(bridge.handle_call(req("wb_set_cells", vec![cells], vec![])));
        let typo = json!([{"cell": "A2", "value": 2}, {"cell": "A3", "value": 3, "fil_hex": "#FFFFFF"}]);
        assert!(matches!(
            bridge.handle_call(req("wb_set_cells", vec![typo], vec![])),
            HostResponse::Err { .. }
        ));
        bridge.into_patch().commit_to_app(&mut app).unwrap();
        let sheet = app.wb.sheet(0);
        let style = app.wb.styles.get(sheet.style_of(0, 0));
        assert!(style.italic && style.color == [0x10, 0x20, 0x30], "{style:?}");
        assert_eq!(sheet.value(1, 0), Value::Empty, "nothing of a refused batch is written");
    }

    #[test]
    fn python_writes_cannot_rename_a_table_column_behind_its_back() {
        let _env = crate::test_env::TestEnv::new("python-table-header");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        let sheet = app.wb.sheet_mut(0);
        for (c, name) in ["部门", "金额"].into_iter().enumerate() {
            sheet.set(0, c as u32, Cell { value: Value::Text(name.into()), formula: None });
            sheet.set(1, c as u32, Cell { value: Value::Number(1.0), formula: None });
        }
        app.execute_table_intent_tracked(sheetcore::table_sync::TableIntent::MakeTable {
            sheet: 0,
            range: (0, 0, 1, 1),
            style_name: None,
            paint_cells: false,
        })
        .unwrap();
        let write = |app: &mut SheetApp, cells: serde_json::Value| {
            let mut bridge = WorkbookBridge::from_app(app, &[], None).unwrap();
            unwrap_ok(bridge.handle_call(req("wb_set_cells", vec![cells], vec![])));
            bridge.into_patch().commit_to_app(app)
        };
        for header in [
            json!({"cell": "B1", "value": "合计"}),
            json!({"cell": "B1", "rich_runs": [{"text": "合", "bold": true}, {"text": "计"}]}),
        ] {
            assert!(write(&mut app, json!([header, {"cell": "B2", "value": 9}])).is_err());
            assert_eq!(app.wb.display_cell(0, 0, 1), "金额");
            assert_eq!(app.wb.sheet(0).value(1, 1), Value::Number(1.0), "nothing is half written");
        }
        write(&mut app, json!([{"cell": "B2", "value": 9}])).unwrap();
        assert_eq!(app.wb.sheet(0).value(1, 1), Value::Number(9.0));
    }

    #[test]
    fn m41_ai_tab_preflight_preserves_pending_user_edit() {
        let _env = crate::test_env::TestEnv::new("m41-ai-preserve-draft");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.wb.sheets.push(Sheet::new("Two"));
        let before = (app.undo.depth(), app.doc_gen, app.wb.dirty);
        for (op, target, add_write, pending_alert) in [
            ("create", "NewTab", false, false),
            ("switch", "Two", false, false),
            ("switch", "Two", true, false),
            ("switch", "Two", true, true),
        ] {
            let mut bridge = WorkbookBridge::from_app(&app, &[], None).unwrap();
            if add_write {
                unwrap_ok(bridge.handle_call(req(
                    "wb_set_cells",
                    vec![json!([{"cell":"B1","value":7}])],
                    vec![],
                )));
            }
            unwrap_ok(bridge.handle_call(req(
                "wb_manage_sheet",
                vec![json!(op), json!(target)],
                vec![],
            )));
            let draft = crate::EditState::new("draft".into());
            if pending_alert {
                app.editor.dv_alert = Some(crate::DvAlert {
                    target: None,
                    draft: Some(draft),
                    r: 0,
                    c: 0,
                    buf: "draft".into(),
                    info_only: false,
                    fill_selection: false,
                    title: String::new(),
                    msg: String::new(),
                });
            } else {
                app.editing = Some(draft);
            }
            let err = bridge.into_patch().commit_to_app(&mut app).unwrap_err();
            assert!(err.contains("正在编辑"), "{err}");
            let preserved = if pending_alert {
                app.editor.dv_alert.take().unwrap().draft
            } else {
                app.editing.take()
            };
            assert_eq!(preserved.unwrap().buf, "draft");
            assert_eq!(before, (app.undo.depth(), app.doc_gen, app.wb.dirty));
            assert_eq!(app.wb.sheets.len(), 2);
            assert_eq!(app.sheet_idx, 0);
            assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);
            assert_eq!(app.wb.sheet(0).value(0, 1), Value::Empty);
        }

        // A no-op switch and an unrelated edit have no reason to finish the draft.
        let mut bridge = WorkbookBridge::from_app(&app, &[], None).unwrap();
        unwrap_ok(bridge.handle_call(req(
            "wb_manage_sheet",
            vec![json!("switch"), json!("Sheet1")],
            vec![],
        )));
        unwrap_ok(bridge.handle_call(req(
            "wb_set_cells",
            vec![json!([{"cell":"B1","value":7}])],
            vec![],
        )));
        app.editing = Some(crate::EditState::new("draft".into()));
        bridge.into_patch().commit_to_app(&mut app).unwrap();
        assert_eq!(app.editing.as_ref().unwrap().buf, "draft");
        assert_eq!(app.sheet_idx, 0);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(7.0));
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
            ..Default::default()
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

    #[test]
    fn wb_insert_image_contain_call_order_invariance_stretch_and_cell_alias() {
        let env = crate::test_env::TestEnv::new("sbx-bridge-contain-modes");
        let in_dir = env.path("imgs");
        std::fs::create_dir_all(&in_dir).unwrap();
        std::fs::write(in_dir.join("land.png"), make_png(160, 90)).unwrap();
        std::fs::write(in_dir.join("port.png"), make_png(90, 160)).unwrap();

        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let mounts = mount_specs_from_paths(&[in_dir.clone()]);
        let mut bridge = WorkbookBridge::from_app(&app, &mounts, None).unwrap();

        // Order A: resize FIRST, then insert (rows 2 & 3, col B = 180px, rows = 100px)
        unwrap_ok(bridge.handle_call(req("wb_set_col_width", vec![json!("B"), json!(180)], vec![])));
        unwrap_ok(bridge.handle_call(req("wb_set_row_height", vec![json!(2), json!(100)], vec![])));
        unwrap_ok(bridge.handle_call(req("wb_set_row_height", vec![json!(3), json!(100)], vec![])));
        let r_a1 = unwrap_ok(bridge.handle_call(req(
            "wb_insert_image",
            vec![json!(2), json!("B"), json!("/input/land.png")],
            vec![("fit", json!("contain"))],
        )));
        let r_a2 = unwrap_ok(bridge.handle_call(req(
            "wb_insert_image",
            vec![json!(3), json!("B"), json!("/input/port.png")],
            vec![("fit", json!("cell"))], // backward-compatible alias -> "contain"
        )));
        assert_eq!(r_a1["fit"], "contain");
        assert_eq!(r_a2["fit"], "contain");

        // Order B: insert FIRST, then resize (rows 4 & 5, col C = 180px, rows = 100px)
        unwrap_ok(bridge.handle_call(req(
            "wb_insert_image",
            vec![json!(4), json!("C"), json!("/input/land.png")],
            vec![], // default is "contain"
        )));
        unwrap_ok(bridge.handle_call(req(
            "wb_insert_image",
            vec![json!(5), json!("C"), json!("/input/port.png")],
            vec![("fit", json!("contain"))],
        )));
        unwrap_ok(bridge.handle_call(req("wb_set_col_width", vec![json!("C"), json!(180)], vec![])));
        unwrap_ok(bridge.handle_call(req("wb_set_row_height", vec![json!(4), json!(100)], vec![])));
        unwrap_ok(bridge.handle_call(req("wb_set_row_height", vec![json!(5), json!(100)], vec![])));

        // fit="stretch" fills full cell (r, c, r+1, c+1) with off = [0; 4]
        let r_st = unwrap_ok(bridge.handle_call(req(
            "wb_insert_image",
            vec![json!(6), json!("B"), json!("/input/land.png")],
            vec![("fit", json!("stretch"))],
        )));
        assert_eq!(r_st["fit"], "stretch");

        bridge.into_patch().commit_to_app(&mut app).unwrap();
        let pics = &app.wb.sheets[0].pictures;
        assert_eq!(pics.len(), 5);

        // Call-order invariance: A1 == B1 (landscape), A2 == B2 (portrait)
        assert_eq!(pics[0].rect, (1, 1, 1, 1));
        assert_eq!(pics[2].rect, (3, 2, 3, 2));
        assert_eq!(pics[0].off, pics[2].off);
        assert_eq!(pics[1].rect, (2, 1, 2, 1));
        assert_eq!(pics[3].rect, (4, 2, 4, 2));
        assert_eq!(pics[1].off, pics[3].off);

        // Aspect ratios & strict cell bounds (180x100 px = 1_714_500 x 952_500 EMU)
        let check_contain = |off: [i64; 4], expected_ratio: f64| {
            assert!(off[0] >= 0 && off[2] > off[0] && off[2] <= 180 * 9525);
            assert!(off[1] >= 0 && off[3] > off[1] && off[3] <= 100 * 9525);
            let actual = (off[2] - off[0]) as f64 / (off[3] - off[1]) as f64;
            assert!(
                (actual - expected_ratio).abs() < 0.005,
                "aspect ratio mismatch: actual={actual}, expected={expected_ratio}, off={off:?}"
            );
        };
        check_contain(pics[0].off, 160.0 / 90.0);
        check_contain(pics[1].off, 90.0 / 160.0);

        // Stretch mode fills full cell
        assert_eq!(pics[4].rect, (5, 1, 6, 2));
        assert_eq!(pics[4].off, [0, 0, 0, 0]);

        // Round-trip save + reload preserves exact rect and EMU offsets
        let saved = env.path("contain_roundtrip.xlsx");
        sheetcore::xlsx::save_atomic(&saved, &app.wb).unwrap();
        let reloaded = sheetcore::xlsx::load(&saved).unwrap();
        assert_eq!(reloaded.sheets[0].pictures.len(), 5);
        for (orig, back) in pics.iter().zip(&reloaded.sheets[0].pictures) {
            assert_eq!(back.rect, orig.rect);
            assert_eq!(back.off, orig.off);
        }
    }

    #[test]
    fn wb_insert_image_embed_dispimg_save_reload_and_multi_image_undo() {
        let env = crate::test_env::TestEnv::new("sbx-bridge-embed-undo");
        let in_dir = env.path("photos");
        std::fs::create_dir_all(&in_dir).unwrap();
        let bytes_a = make_png(40, 20);
        let bytes_b = {
            let img = image::RgbaImage::from_pixel(24, 36, image::Rgba([220, 60, 40, 255]));
            let mut cur = Cursor::new(Vec::new());
            img.write_to(&mut cur, image::ImageFormat::Png).unwrap();
            cur.into_inner()
        };
        let bytes_c = make_png(16, 16);
        std::fs::write(in_dir.join("alpha.png"), &bytes_a).unwrap();
        std::fs::write(in_dir.join("beta.png"), &bytes_b).unwrap();
        std::fs::write(in_dir.join("overwritten.png"), &bytes_c).unwrap();

        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.ai.bound_doc_uid = Some(app.doc_uid);
        app.ai.messages.push(crate::ai_agent::AiMessage {
            role: crate::ai_agent::AiRole::Assistant,
            content: String::new(),
            reasoning: String::new(),
            reasoning_open: false,
            tool_logs: Vec::new(),
            timeline: Vec::new(),
            error: None,
            undo_ids: Vec::new(),
            exported_files: Vec::new(),
        });

        let mounts = mount_specs_from_paths(&[in_dir.clone()]);
        let mut bridge = WorkbookBridge::from_app(&app, &mounts, None).unwrap();

        let resp_a1 = unwrap_ok(bridge.handle_call(req(
            "wb_insert_image",
            vec![json!(2), json!(2), json!("/input/alpha.png")],
            vec![("fit", json!("embed"))],
        )));
        let resp_b = unwrap_ok(bridge.handle_call(req(
            "wb_insert_image",
            vec![json!(3), json!(2), json!("/input/beta.png")],
            vec![("fit", json!("embed"))],
        )));
        // Duplicate reference to alpha.png on another cell + style-only edit on B2
        let resp_a2 = unwrap_ok(bridge.handle_call(req(
            "wb_insert_image",
            vec![json!(4), json!(2), json!("/input/alpha.png")],
            vec![("fit", json!("embed"))],
        )));
        unwrap_ok(bridge.handle_call(req(
            "wb_set_cell",
            vec![json!(2), json!(2), JsonValue::Null],
            vec![("fill_hex", json!("#FFF8E1"))],
        )));
        // Insert then overwrite cell B5 -> overwritten.png must NOT leak into live wb.cell_images
        let resp_c = unwrap_ok(bridge.handle_call(req(
            "wb_insert_image",
            vec![json!(5), json!(2), json!("/input/overwritten.png")],
            vec![("fit", json!("embed"))],
        )));
        unwrap_ok(bridge.handle_call(req(
            "wb_set_cell",
            vec![json!(5), json!(2), json!("replaced")],
            vec![],
        )));

        let id_a = resp_a1["image_id"].as_str().unwrap().to_owned();
        let id_b = resp_b["image_id"].as_str().unwrap().to_owned();
        let id_c = resp_c["image_id"].as_str().unwrap().to_owned();
        assert_eq!(resp_a1["fit"], "embed");
        assert_eq!(resp_a2["image_id"], id_a);
        assert!(id_a.starts_with("ID_") && id_b.starts_with("ID_") && id_a != id_b);

        let receipt = bridge.into_patch().commit_to_app(&mut app).unwrap();
        assert!(receipt.mutated_workbook);
        assert_eq!(app.wb.cell_images.len(), 2);
        assert!(app.wb.cell_images.contains_key(&id_a));
        assert!(app.wb.cell_images.contains_key(&id_b));
        assert!(!app.wb.cell_images.contains_key(&id_c));
        assert_eq!(
            app.wb.sheets[0].get(1, 1).unwrap().formula.as_deref(),
            Some(format!("_xlfn.DISPIMG(\"{id_a}\",1)").as_str())
        );
        assert_eq!(
            app.wb.sheets[0].get(2, 1).unwrap().formula.as_deref(),
            Some(format!("_xlfn.DISPIMG(\"{id_b}\",1)").as_str())
        );
        assert_eq!(
            app.wb.styles.get(app.wb.sheets[0].style_of(1, 1)).fill,
            Some([0xFF, 0xF8, 0xE1])
        );

        // Save to .xlsx & reload cleanly with both embedded images intact
        let saved = env.path("embed_saved.xlsx");
        sheetcore::xlsx::save_atomic(&saved, &app.wb).unwrap();
        let reloaded = sheetcore::xlsx::load(&saved).unwrap();
        assert_eq!(reloaded.cell_images.len(), 2);
        assert_eq!(reloaded.cell_images[&id_a].data.as_slice(), bytes_a.as_slice());
        assert_eq!(reloaded.cell_images[&id_b].data.as_slice(), bytes_b.as_slice());

        // One-click AI Undo reverts ALL formulas AND removes ALL newly added cell_images!
        app.wb.path = Some(saved.clone());
        app.ai.messages.last_mut().unwrap().undo_ids = receipt.undo_ids;
        app.undo_last_ai_change();
        assert!(app.wb.sheets[0].get(1, 1).is_none());
        assert!(app.wb.sheets[0].get(2, 1).is_none());
        assert!(app.wb.sheets[0].get(3, 1).is_none());
        assert!(app.wb.sheets[0].get(4, 1).is_none());
        assert!(app.wb.cell_images.is_empty(), "cell_images leaked after undo: {:?}", app.wb.cell_images.keys().collect::<Vec<_>>());
        assert!(app.wb.cell_image_catalog.is_empty());

        // Re-saving after undo prunes retired media from the .xlsx package cleanly
        sheetcore::xlsx::save_atomic(&saved, &app.wb).unwrap();
        let reopened_after_undo = sheetcore::xlsx::load(&saved).unwrap();
        assert!(reopened_after_undo.cell_images.is_empty());
    }

    #[test]
    fn export_filtered_xlsx_preserves_styles_merges_layout_images_values_only_and_create_only() {
        let env = crate::test_env::TestEnv::new("sbx-bridge-filtered-export");
        let out_dir = env.path("output");
        std::fs::create_dir_all(&out_dir).unwrap();
        std::fs::write(out_dir.join("locked.xlsx"), b"existing-do-not-touch").unwrap();

        // Build richly styled source workbook and save to disk so floating picture is lazy disk-backed
        let mut seed = Workbook::new_blank();
        seed.sheets[0].name = "费用明细".into();
        let title_sid = {
            let mut st = seed.styles.get(0).clone();
            st.bold = true;
            st.fill = Some([0x1F, 0x4E, 0x79]);
            st.color = [0xFF, 0xFF, 0xFF];
            seed.styles.intern(st)
        };
        let header_sid = {
            let mut st = seed.styles.get(0).clone();
            st.bold = true;
            st.fill = Some([0xD9, 0xE1, 0xF2]);
            seed.styles.intern(st)
        };
        let money_sid = {
            let mut st = seed.styles.get(0).clone();
            st.format = "#,##0.00".into();
            seed.styles.intern(st)
        };

        let sh = &mut seed.sheets[0];
        // Row 1 (0): merged title A1:E1
        sh.set(0, 0, Cell { value: Value::Text("2026年费用表".into()), formula: None });
        sh.set_style(0, 0, title_sid);
        // Row 2 (1): column headers
        for (c, h) in ["部门", "数量", "单价", "金额", "凭证"].iter().enumerate() {
            sh.set(1, c as u32, Cell { value: Value::Text((*h).into()), formula: None });
            sh.set_style(1, c as u32, header_sid);
        }
        // Data rows: Row 3 (2) 研发, Row 4 (3) 研发, Row 5 (4) 销售, Row 6 (5) 研发
        let data = [
            (2u32, "研发", 2.0, 100.5, "=B3*C3", 201.0),
            (3, "研发", 3.0, 50.0, "=B4*C4", 150.0),
            (4, "销售", 5.0, 20.0, "=B5*C5", 100.0),
            (5, "研发", 1.0, 88.25, "=B6*C6", 88.25),
        ];
        for (r, dept, qty, price, fml, val) in data {
            sh.set(r, 0, Cell { value: Value::Text(dept.into()), formula: None });
            sh.set(r, 1, Cell { value: Value::Number(qty), formula: None });
            sh.set(r, 2, Cell { value: Value::Number(price), formula: None });
            sh.set_style(r, 2, money_sid);
            sh.set(r, 3, Cell { value: Value::Number(val), formula: Some(fml.trim_start_matches('=').into()) });
            sh.set_style(r, 3, money_sid);
        }
        // A reference to a sales row would bind to a different department after compaction.
        sh.set(5, 5, Cell { value: Value::Empty, formula: Some("=C5*2".into()) });
        // Custom column widths & row heights
        sh.cols.set(0, 110.0);
        sh.cols.set(3, 140.0);
        sh.rows.set(0, 34.0);
        sh.rows.set(2, 66.0);
        sh.rows.set(5, 72.0);
        sh.layout_dirty = true;

        // Merges: A1:E1 (header), A3:A4 (contiguous in 研发 subset), A5:A6 (split/partial -> MUST drop!)
        sh.merges = vec![(0, 0, 0, 4), (2, 0, 3, 0), (4, 0, 5, 0)].into();
        sh.merges_dirty = true;

        // Floating picture on row 3 (0-based r=2, col E=4) with fit="contain" offset
        let float_png = make_png(64, 32);
        let float_off = compute_contain_picture_off(72.0, 66.0, 64, 32);
        sh.pictures.push(Picture {
            rect: (2, 4, 2, 4),
            off: float_off,
            part: sheetcore::pic_write::memory_part(&float_png, "png"),
            data: Some(Arc::new(float_png.clone())),
            ext: "png".into(),
            name: "研发票据".into(),
            rot_deg: 0.0,
            crop: [0.0; 4],
            ..Default::default()
        });
        // Floating picture on excluded 销售 row 5 (r=4) -> MUST NOT appear in 研发 split
        let excl_png = make_png(20, 20);
        sh.pictures.push(Picture {
            rect: (4, 4, 5, 5),
            off: [0; 4],
            part: sheetcore::pic_write::memory_part(&excl_png, "png"),
            data: Some(Arc::new(excl_png)),
            ext: "png".into(),
            name: "销售票据".into(),
            rot_deg: 0.0,
            crop: [0.0; 4],
            ..Default::default()
        });
        sh.pictures_dirty = true;

        // Embedded DISPIMG cell image on row 6 (0-based r=5, col E=4)
        let embed_png = make_png(32, 32);
        seed.cell_images.insert(
            "ID_RD_RECEIPT".into(),
            CellImage {
                data: Arc::new(embed_png.clone()),
                ext: "png".into(),
                alt: "rd.png".into(),
                width: 32,
                height: 32,
            },
        );
        seed.cell_image_catalog.insert("ID_RD_RECEIPT".into());
        seed.sheets[0].set(
            5,
            4,
            Cell {
                value: Value::Text("rd.png".into()),
                formula: Some("_xlfn.DISPIMG(\"ID_RD_RECEIPT\",1)".into()),
            },
        );

        // Save and reload so floating pictures are lazy (`data == None`, backed by disk zip)
        let src_path = env.path("source_rich.xlsx");
        sheetcore::xlsx::save_atomic(&src_path, &seed).unwrap();
        let loaded_src = sheetcore::xlsx::load(&src_path).unwrap();
        assert!(loaded_src.sheets[0].pictures[0].data.is_none());

        let mut bridge = WorkbookBridge::from_workbook(
            &loaded_src,
            0,
            &[],
            Some(OutputDirSpec::new(out_dir.clone())),
        )
        .unwrap();

        // 1. Export with formulas + images (include header overlap row 1 & duplicate row 3 to test dedup)
        let exp1 = unwrap_ok(bridge.handle_call(req(
            "export_filtered_xlsx",
            vec![json!("split/研发_公式.xlsx"), json!([1, 3, 4, 3, 6])],
            vec![
                ("header_rows", json!(2)),
                ("include_images", json!(true)),
                ("values_only", json!(false)),
            ],
        )));
        assert_eq!(exp1["path"], "/output/split/研发_公式.xlsx");
        assert_eq!(exp1["sheet"], "费用明细");
        assert_eq!(exp1["formulas_as_values"], 1);
        assert_eq!(exp1["rows"], 5); // 2 header rows + 3 unique data rows (3, 4, 6)
        assert_eq!(exp1["images"], 2); // 1 floating pic + 1 DISPIMG cell image

        let back1 = sheetcore::xlsx::load(&out_dir.join("split").join("研发_公式.xlsx")).unwrap();
        let sh1 = &back1.sheets[0];
        assert_eq!(sh1.name, "费用明细");
        // Styles preserved
        assert!(back1.styles.get(sh1.style_of(0, 0)).bold);
        assert_eq!(back1.styles.get(sh1.style_of(0, 0)).fill, Some([0x1F, 0x4E, 0x79]));
        assert_eq!(back1.styles.get(sh1.style_of(1, 0)).fill, Some([0xD9, 0xE1, 0xF2]));
        assert_eq!(back1.styles.get(sh1.style_of(2, 3)).format, "#,##0.00");
        // Col widths & remapped row heights preserved
        assert!((sh1.cols.size(0) - 110.0).abs() < 1.0);
        assert!((sh1.cols.size(3) - 140.0).abs() < 1.0);
        assert!((sh1.rows.size(0) - 34.0).abs() < 1.0);
        assert!((sh1.rows.size(2) - 66.0).abs() < 1.0);
        assert!((sh1.rows.size(4) - 72.0).abs() < 1.0); // src row 6 (idx 5) -> dst row 5 (idx 4)
        // Merges: A1:E1 + A3:A4 kept, broken A5:A6 dropped!
        assert_eq!(sh1.merges.len(), 2);
        assert!(sh1.merges.contains(&(0, 0, 0, 4)));
        assert!(sh1.merges.contains(&(2, 0, 3, 0)));
        // Formula preserved when values_only=False
        assert!(sh1.get(2, 3).unwrap().formula.is_some());
        assert_eq!(sh1.get(4, 3).unwrap().value, Value::Number(88.25));
        assert_eq!(sh1.formula_of(4, 3), Some("=B5*C5"));
        assert_eq!(sh1.formula_of(4, 5), None);
        assert_eq!(sh1.value(4, 5), Value::Number(40.0));
        // Floating picture copied from lazy disk source & remapped; excluded 销售 pic omitted
        assert_eq!(sh1.pictures.len(), 1);
        assert_eq!(sh1.pictures[0].rect, (2, 4, 2, 4));
        assert_eq!(sh1.pictures[0].off, float_off);
        // Embedded DISPIMG asset copied cleanly
        assert_eq!(back1.cell_images.len(), 1);
        assert_eq!(
            back1.cell_images["ID_RD_RECEIPT"].data.as_slice(),
            embed_png.as_slice()
        );
        assert!(
            sh1.get(4, 4)
                .unwrap()
                .formula
                .as_deref()
                .unwrap()
                .contains("ID_RD_RECEIPT")
        );

        // 2. Export with values_only=True & include_images=True: regular formulas become static values, DISPIMG stays!
        let exp2 = unwrap_ok(bridge.handle_call(req(
            "export_filtered_xlsx",
            vec![json!("split/研发_纯值.xlsx"), json!([3, 4, 6])],
            vec![
                ("header_rows", json!(2)),
                ("include_images", json!(true)),
                ("values_only", json!(true)),
            ],
        )));
        assert_eq!(exp2["rows"], 5);
        assert_eq!(exp2["images"], 2);
        let back2 = sheetcore::xlsx::load(&out_dir.join("split").join("研发_纯值.xlsx")).unwrap();
        let sh2 = &back2.sheets[0];
        assert!(sh2.get(2, 3).unwrap().formula.is_none());
        assert_eq!(sh2.get(2, 3).unwrap().value, Value::Number(201.0));
        assert!(sh2.get(4, 3).unwrap().formula.is_none());
        assert_eq!(sh2.get(4, 3).unwrap().value, Value::Number(88.25));
        assert_eq!(back2.cell_images.len(), 1);
        assert!(sh2.get(4, 4).unwrap().formula.as_deref().unwrap().contains("DISPIMG"));

        // 3. Export with include_images=False & values_only=False omits both floating & embedded images
        //    AND strips dangling DISPIMG formula while keeping regular formulas intact!
        let exp3 = unwrap_ok(bridge.handle_call(req(
            "export_filtered_xlsx",
            vec![json!("split/研发_无图.xlsx"), json!([3, 6])],
            vec![
                ("header_rows", json!(2)),
                ("include_images", json!(false)),
                ("values_only", json!(false)),
            ],
        )));
        assert_eq!(exp3["images"], 0);
        let back3 = sheetcore::xlsx::load(&out_dir.join("split").join("研发_无图.xlsx")).unwrap();
        assert!(back3.sheets[0].pictures.is_empty());
        assert!(back3.cell_images.is_empty());
        // Regular formula still preserved when values_only=False
        assert!(back3.sheets[0].get(2, 3).unwrap().formula.is_some());
        // Dangling DISPIMG formula MUST be stripped (keeping alt text display value)
        let stripped_cell = back3.sheets[0].get(3, 4).unwrap();
        assert!(
            stripped_cell.formula.is_none(),
            "dangling DISPIMG formula must be stripped when include_images=False: {:?}",
            stripped_cell.formula
        );
        assert_eq!(stripped_cell.value, Value::Text("rd.png".into()));

        // 4. Create-Only protection: overwrite existing file fails with FileExistsError & no path leak
        let (exc, msg) = unwrap_err(bridge.handle_call(req(
            "export_filtered_xlsx",
            vec![json!("locked.xlsx"), json!([3])],
            vec![],
        )));
        assert_eq!(exc, HostExcType::FileExistsError);
        assert!(!msg.contains(&out_dir.to_string_lossy().to_string()));
        assert_eq!(
            std::fs::read(out_dir.join("locked.xlsx")).unwrap(),
            b"existing-do-not-touch"
        );
    }

    #[test]
    fn live_progress_counters_update_without_double_counting_host_calls() {
        use crate::ai_sandbox::{
            SandboxCancel, SandboxConfig, SandboxProgress, run_sandbox_subprocess,
        };

        let env = crate::test_env::TestEnv::new("sbx-bridge-progress");
        let in_dir = env.path("in");
        let out_dir = env.path("out");
        std::fs::create_dir_all(&in_dir).unwrap();
        std::fs::create_dir_all(&out_dir).unwrap();
        std::fs::write(in_dir.join("p.png"), make_png(48, 32)).unwrap();

        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Text("名称".into()), formula: None });
        wb.sheets[0].set(1, 0, Cell { value: Value::Text("项目A".into()), formula: None });

        let mounts = mount_specs_from_paths(&[in_dir]);
        let progress = Arc::new(SandboxProgress::new());
        let mut bridge = WorkbookBridge::from_workbook(
            &wb,
            0,
            &mounts,
            Some(OutputDirSpec::new(out_dir.clone())),
        )
        .unwrap()
        .with_progress(Arc::clone(&progress));

        let mut cfg = SandboxConfig::new(
            r#"
wb_set_cell(2, 2, 100)
wb_set_cells([{"row": 3, "col": 1, "value": "项目B"}, {"row": 3, "col": 2, "value": 200}])
wb_insert_image(2, 3, "/input/p.png", fit="contain")
wb_insert_image(3, 3, "/input/p.png", fit="embed")
export_filtered_xlsx("part.xlsx", [2, 3], header_rows=1)
export_new_xlsx("extra.xlsx", {"S1": [["ok"]]})
"done"
"#,
        );
        cfg.input_mounts = mounts;
        cfg.output_dir = Some(OutputDirSpec::new(out_dir));
        cfg.progress = Some(Arc::clone(&progress));

        let res = run_sandbox_subprocess(&cfg, &mut bridge, &SandboxCancel::new()).unwrap();
        assert_eq!(res.value, "done");

        let snap = progress.snapshot();
        assert_eq!(snap.cells_written, 3);
        assert_eq!(snap.images_inserted, 2);
        assert_eq!(snap.files_exported, 2);
        // 6 host calls in script — must NOT be double-counted (6, not 12)
        assert_eq!(snap.host_calls, 6);
        assert_eq!(bridge.stats().host_calls, 6);
    }

    #[test]
    fn wb_insert_images_batch_parallel_order_modes_all_or_nothing_cancel_and_undo() {
        let env = crate::test_env::TestEnv::new("sbx-bridge-batch-images");
        let in_dir = env.path("batch_imgs");
        std::fs::create_dir_all(&in_dir).unwrap();
        std::fs::write(in_dir.join("a.png"), make_png(80, 40)).unwrap();
        std::fs::write(in_dir.join("b.webp"), make_webp(60, 60)).unwrap();
        std::fs::write(in_dir.join("c_big.png"), make_png(1800, 900)).unwrap();
        std::fs::write(in_dir.join("corrupt.png"), b"\x89PNG\r\n\x1a\nbad-payload").unwrap();

        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.ai.bound_doc_uid = Some(app.doc_uid);
        app.ai.messages.push(crate::ai_agent::AiMessage {
            role: crate::ai_agent::AiRole::Assistant,
            content: String::new(),
            reasoning: String::new(),
            reasoning_open: false,
            tool_logs: Vec::new(),
            timeline: Vec::new(),
            error: None,
            undo_ids: Vec::new(),
            exported_files: Vec::new(),
        });

        let mounts = mount_specs_from_paths(&[in_dir.clone()]);
        let progress = Arc::new(SandboxProgress::new());
        let cancel = SandboxCancel::new();
        let mut bridge = WorkbookBridge::from_app(&app, &mounts, None)
            .unwrap()
            .with_progress(Arc::clone(&progress))
            .with_cancel(cancel.clone());

        // 1. All-or-nothing rejection when one item has a corrupt image -> zero images staged.
        let (exc, _) = unwrap_err(bridge.handle_call(req(
            "wb_insert_images",
            vec![json!([
                {"cell": "B2", "virtual_path": "/input/a.png"},
                {"row": 3, "col": "B", "path": "/input/corrupt.png"}
            ])],
            vec![],
        )));
        assert_eq!(exc, HostExcType::ValueError);
        assert_eq!(bridge.stats().images_inserted, 0);
        assert_eq!(progress.snapshot().images_inserted, 0);

        // 2. Empty batch returns inserted=0 cleanly.
        let empty = unwrap_ok(bridge.handle_call(req("wb_insert_images", vec![json!([])], vec![])));
        assert_eq!(empty["inserted"], 0);
        assert_eq!(empty["images"], json!([]));

        // 3. Batch insert 5 images mixing cell/row+col, virtual_path/path, contain/embed/stretch,
        //    and large image (>1600px Triangle fast resize).
        let res = unwrap_ok(bridge.handle_call(req(
            "wb_insert_images",
            vec![json!([
                {"cell": "B2", "virtual_path": "/input/a.png"},
                {"row": 3, "col": 2, "path": "/input/b.webp"},
                {"cell": "B4", "virtual_path": "/input/c_big.png", "max_dim_px": 600},
                {"row": 5, "col": "B", "path": "/input/a.png", "fit": "embed"},
                {"cell": "B6", "virtual_path": "/input/b.webp", "fit": "stretch"}
            ])],
            vec![("fit", json!("contain")), ("max_dim_px", json!(1000))],
        )));
        assert_eq!(res["inserted"], 5);
        let imgs = res["images"].as_array().unwrap();
        assert_eq!(imgs.len(), 5);
        // Exact deterministic input order preserved
        assert_eq!(imgs[0]["cell"], "B2");
        assert_eq!(imgs[0]["fit"], "contain");
        assert_eq!(imgs[1]["cell"], "B3");
        assert_eq!(imgs[1]["format"], "png");
        assert_eq!(imgs[2]["cell"], "B4");
        assert_eq!(imgs[2]["width"], 1800);
        assert_eq!(imgs[2]["height"], 900);
        assert_eq!(imgs[2]["stored_width"], 600);
        assert_eq!(imgs[2]["stored_height"], 300);
        assert_eq!(imgs[3]["cell"], "B5");
        assert_eq!(imgs[3]["fit"], "embed");
        assert!(imgs[3]["image_id"].as_str().unwrap().starts_with("ID_"));
        assert_eq!(imgs[4]["cell"], "B6");
        assert_eq!(imgs[4]["fit"], "stretch");
        assert_eq!(bridge.stats().images_inserted, 5);
        assert_eq!(progress.snapshot().images_inserted, 5);

        // 4. Cancelled token aborts immediately before staging anything more.
        cancel.cancel();
        let (exc, msg) = unwrap_err(bridge.handle_call(req(
            "wb_insert_images",
            vec![json!([{"cell": "C2", "virtual_path": "/input/a.png"}])],
            vec![],
        )));
        assert_eq!(exc, HostExcType::RuntimeError);
        assert!(msg.contains("cancelled"), "{msg}");
        assert_eq!(bridge.stats().images_inserted, 5);

        // 5. Commit atomically -> 4 floating pics + 1 embedded DISPIMG -> one-click AI undo reverts all.
        let receipt = bridge.into_patch().commit_to_app(&mut app).unwrap();
        assert!(receipt.mutated_workbook);
        assert_eq!(app.wb.sheets[0].pictures.len(), 4);
        assert_eq!(app.wb.cell_images.len(), 1);
        assert_eq!(app.wb.sheets[0].pictures[0].rect, (1, 1, 1, 1));
        assert_eq!(app.wb.sheets[0].pictures[1].rect, (2, 1, 2, 1));
        assert_eq!(app.wb.sheets[0].pictures[2].rect, (3, 1, 3, 1));
        assert_eq!(app.wb.sheets[0].pictures[3].rect, (5, 1, 6, 2));

        app.ai.messages.last_mut().unwrap().undo_ids = receipt.undo_ids;
        app.undo_last_ai_change();
        assert!(app.wb.sheets[0].pictures.is_empty());
        assert!(app.wb.cell_images.is_empty());
        assert!(app.wb.sheets[0].get(4, 1).is_none());
    }

    #[test]
    fn fs_guard_unmounted_probes_empty_files_streaming_image_info_and_cancel() {
        use monty_fs::MountCallOutcome;
        use monty_types::{MontyObject, MontyPath, OsFunctionCall};

        let env = crate::test_env::TestEnv::new("sbx-fs-guard-probes");
        let root = env.path("root");
        let in_dir = root.join("input");
        let sub_dir = in_dir.join("sub");
        std::fs::create_dir_all(&sub_dir).unwrap();
        std::fs::write(root.join("outside.txt"), "secret").unwrap();
        std::fs::write(sub_dir.join("pic.png"), make_png(123, 77)).unwrap();

        #[cfg(windows)]
        let junction_ok = std::process::Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &in_dir.join("escape_junc").to_string_lossy(),
                &root.to_string_lossy(),
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        #[cfg(not(windows))]
        let junction_ok = false;

        let specs = mount_specs_from_paths(&[in_dir.clone()]);
        let mut mounts = ReadOnlyMounts::from_specs(&specs).unwrap();
        let progress = SandboxProgress::new();
        let cancel = SandboxCancel::new();

        // 1. Existence checks on unmounted well-formed virtual paths return False (not PermissionError).
        for vpath in ["/files", "/output", "/input_2", "/nonexistent"] {
            let call = OsFunctionCall::Exists(MontyPath::from(vpath).into());
            match mounts.handle_os_call_with_progress(call, Some(&progress), Some(&cancel)) {
                MountCallOutcome::Handled(Ok(obj)) => assert_eq!(obj, MontyObject::bool(false), "{vpath}"),
                other => panic!("expected Handled(Ok(false)) for {vpath}, got {other:?}"),
            }
        }
        // Traversal `..` escaping mount MUST still be blocked with PathEscape/PermissionError.
        match mounts.handle_os_call_with_progress(
            OsFunctionCall::Exists(MontyPath::from("/input/../outside.txt").into()),
            Some(&progress),
            Some(&cancel),
        ) {
            MountCallOutcome::Handled(Err(_)) => {}
            other => panic!("traversal exists probe must fail, got {other:?}"),
        }
        // Unmounted non-existence read MUST still be NotHandled (PermissionError).
        match mounts.handle_os_call_with_progress(
            OsFunctionCall::ReadText(MontyPath::from("/secret.txt").into()),
            Some(&progress),
            Some(&cancel),
        ) {
            MountCallOutcome::NotHandled(_) => {}
            other => panic!("unmounted read_text must stay NotHandled/PermissionError, got {other:?}"),
        }

        // 2. list_files("/files") returns [] when no single files attached; /secret still raises PermissionError.
        let files_empty = mounts
            .list_files_with_progress("/files", true, None, 100, false, Some(&progress), Some(&cancel))
            .unwrap();
        assert!(files_empty.is_empty());
        let err = mounts
            .list_files_with_progress("/secret", false, None, 100, false, Some(&progress), Some(&cancel))
            .unwrap_err();
        assert_eq!(err.exc_type, HostExcType::PermissionError);

        // 3. Recursive list_files skips escaping NTFS junction while finding regular nested files.
        let listed = mounts
            .list_files_with_progress("/input", true, None, 100, true, Some(&progress), Some(&cancel))
            .unwrap();
        assert!(listed.iter().any(|e| e.path == "/input/sub" && e.is_dir));
        assert!(listed.iter().any(|e| e.path == "/input/sub/pic.png" && e.is_file));
        if junction_ok {
            assert!(!listed.iter().any(|e| e.path.contains("outside.txt")));
            assert!(!listed.iter().any(|e| e.path.contains("escape_junc")));
        }

        // 4. open_confined_file + streaming image_info_json_with_progress.
        let (_f, sz) = mounts.open_confined_file("/input/sub/pic.png", 1024 * 1024).unwrap();
        assert!(sz > 0);
        let info = io_helpers::image_info_json_with_progress(
            &mut mounts,
            "/input/sub/pic.png",
            Some(&progress),
            Some(&cancel),
        )
        .unwrap();
        assert_eq!(info["width"], 123);
        assert_eq!(info["height"], 77);
        assert_eq!(info["format"], "png");
        assert_eq!(info["size"], sz);

        // 5. Cancelled list_files aborts cleanly.
        cancel.cancel();
        let err = mounts
            .list_files_with_progress("/input", true, None, 100, false, Some(&progress), Some(&cancel))
            .unwrap_err();
        assert_eq!(err.exc_type, HostExcType::RuntimeError);
    }

    #[test]
    fn wb_read_range_50k_pure_data_wire_has_zero_formula_nulls_and_full_python_compat() {
        use crate::ai_sandbox::protocol::{ParentMsg, read_frame, write_frame};
        use crate::ai_sandbox::{SandboxConfig, run_sandbox_in_process};

        let _env = crate::test_env::TestEnv::new("sbx-read-range-50k");
        let mut wb = Workbook::new_blank();
        let sh = wb.sheet_mut(0);
        let rows = 5_000u32;
        let cols = 10u32;
        for r in 0..rows {
            for c in 0..cols {
                let value = match c % 4 {
                    0 => Value::Number(f64::from(r * cols + c)),
                    1 => Value::Number(f64::from(r) + 0.5),
                    2 => Value::Bool(r % 2 == 0),
                    _ => Value::Text(format!("v{r}_{c}").into()),
                };
                sh.set(r, c, Cell { value, formula: None });
            }
        }

        let mut bridge = WorkbookBridge::from_workbook(&wb, 0, &[], None).unwrap();
        let resp = bridge.handle_call(req(
            "wb_read_range",
            vec![json!("Sheet1"), json!("A1:J5000")],
            vec![],
        ));
        let HostResponse::RangeData(ref data) = resp else {
            panic!("expected compact HostResponse::RangeData, got {resp:?}");
        };
        assert_eq!(data.rows, 5_000);
        assert_eq!(data.cols, 10);
        assert!(data.include_formulas);
        assert!(
            data.sparse_formulas.is_empty(),
            "pure-data sheet must carry 0 sparse_formulas"
        );

        // Serialize the exact IPC wire frame and prove 0 formula `null`s are sent.
        let mut wire = Vec::new();
        write_frame(
            &mut wire,
            &ParentMsg::HostReply {
                id: 1,
                result: resp.clone(),
            },
        )
        .unwrap();
        let wire_text = String::from_utf8(wire.clone()).unwrap();
        assert_eq!(
            wire_text.matches("null").count(),
            0,
            "50k pure-data RangeData IPC frame must contain 0 `null` entries"
        );
        assert!(
            !wire_text.contains("\"sparse_formulas\""),
            "empty sparse_formulas must be omitted on the wire"
        );
        assert!(
            !wire_text.contains("\"formulas\""),
            "dense formulas matrix must never appear on the wire"
        );
        // Compare against legacy dense JSON with 50,000 `"null,"` formula entries.
        let legacy_json = serde_json::to_string(&data.clone().into_json()).unwrap();
        assert!(
            wire.len() + 240_000 < legacy_json.len(),
            "compact wire frame ({} B) should be >240 KiB smaller than legacy dense JSON ({} B)",
            wire.len(),
            legacy_json.len()
        );

        // Wire round-trip must recover exact RangeData.
        let mut cursor = Cursor::new(wire);
        let decoded = read_frame::<_, ParentMsg>(&mut cursor, false)
            .unwrap()
            .unwrap();
        match decoded {
            ParentMsg::HostReply {
                id: 1,
                result: HostResponse::RangeData(roundtripped),
            } => assert_eq!(*roundtripped, **data),
            other => panic!("unexpected decoded frame: {other:?}"),
        }

        // End-to-end Python execution verifies backwards-compatible `values` + `formulas`
        // AND `values_only=True` omitting `formulas`.
        let script = r#"
d = wb_read_range("Sheet1", "A1:J5000")
assert d["rows"] == 5000 and d["cols"] == 10
assert len(d["values"]) == 5000 and len(d["values"][0]) == 10
assert len(d["formulas"]) == 5000 and len(d["formulas"][0]) == 10
assert d["formulas"][0][0] is None and d["formulas"][4999][9] is None
# Mutating one formula row must never alias another row.
d["formulas"][0][0] = "=MUTATED"
assert d["formulas"][1][0] is None

d_vo = wb_read_range("Sheet1", "A1:J5000", values_only=True)
assert "formulas" not in d_vo
assert d_vo["rows"] == 5000 and d_vo["cols"] == 10
assert d_vo["values"][0][0] == 0
assert d_vo["values"][4999][7] == "v4999_7"
assert d_vo["values"][4999][9] == 4999.5
{"last_str": d["values"][4999][7], "last_float": d["values"][4999][9], "vo_has_formulas": "formulas" in d_vo}
"#;
        let out = run_sandbox_in_process(&SandboxConfig::new(script), &mut bridge, &SandboxCancel::new())
            .expect("50k wb_read_range Python script should succeed");
        assert_eq!(
            out.value,
            json!({"last_str": "v4999_7", "last_float": 4999.5, "vo_has_formulas": false})
        );
    }

    #[test]
    fn wb_read_range_mixed_formulas_values_only_and_host_path_sanitization() {
        use crate::ai_sandbox::{SandboxConfig, run_sandbox_subprocess};

        let env = crate::test_env::TestEnv::new("sbx-read-range-mixed");
        let mounted = env.path("mounted_secret_dir");
        std::fs::create_dir_all(&mounted).unwrap();
        let mounts = mount_specs_from_paths(&[mounted.clone()]);
        let host_path_str = mounted.to_string_lossy().to_string();

        let mut wb = Workbook::new_blank();
        {
            let sh = wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Number(10.0), formula: None });
            sh.set(0, 1, Cell { value: Value::Number(20.0), formula: Some("A1*2".into()) });
            sh.set(1, 0, Cell { value: Value::Text(format!("src:{host_path_str}\\a.xlsx").into()), formula: None });
            sh.set(1, 2, Cell { value: Value::Number(30.0), formula: Some(format!("=SUM(A1:B1) /* {host_path_str} */").into()) });
        }
        wb.sheets.push(Sheet::new("EmptyTab"));

        let mut bridge = WorkbookBridge::from_workbook(&wb, 0, &mounts, None).unwrap();
        let script = r#"
# Default call preserves exact formulas[r][c] positions and scrubs host paths.
d = wb_read_range("A1:C2")
assert d["values"][0] == [10, 20, None]
assert d["formulas"][0] == [None, "=A1*2", None]
assert d["formulas"][1][0] is None
assert d["formulas"][1][1] is None
assert d["formulas"][1][2].startswith("=SUM(A1:B1)")
assert "<redacted>" in d["values"][1][0]
assert "<redacted>" in d["formulas"][1][2]

# Shortcut 1-arg + values_only kwarg, positional 3rd arg, and empty `used` sheet.
d_short = wb_read_range("A1:C2", values_only=True)
assert "formulas" not in d_short and d_short["values"][0] == [10, 20, None]

d_pos = wb_read_range("Sheet1", "A1:C2", True)
assert "formulas" not in d_pos and d_pos["values"][0] == [10, 20, None]

d_empty_def = wb_read_range("EmptyTab", "used")
assert d_empty_def["values"] == [] and d_empty_def["formulas"] == []

d_empty_vo = wb_read_range("EmptyTab", "used", values_only=True)
assert d_empty_vo["values"] == [] and "formulas" not in d_empty_vo

# Invalid values_only type raises TypeError.
bad_type = False
try:
    wb_read_range("Sheet1", "A1:B2", values_only="yes")
except TypeError:
    bad_type = True
assert bad_type
{"ok": True, "val": d["values"][1][0], "formula": d["formulas"][1][2]}
"#;
        let mut cfg = SandboxConfig::new(script);
        cfg.input_mounts = mounts;
        let out = run_sandbox_subprocess(&cfg, &mut bridge, &SandboxCancel::new())
            .expect("mixed formulas & values_only subprocess should succeed");
        assert_eq!(out.value["ok"], json!(true));
        let leaked_needle = host_path_str.to_lowercase();
        assert!(!out.value["val"].as_str().unwrap().to_lowercase().contains(&leaked_needle));
        assert!(!out.value["formula"].as_str().unwrap().to_lowercase().contains(&leaked_needle));
        assert_eq!(out.stats.checkpoint_dumps, 0);
    }

    #[test]
    fn tx_perm_h8_and_m6_staged_patch_room_lost_xls_bounds_rollback_and_single_ctrl_z() {
        let _env = crate::test_env::TestEnv::new("tx_perm_h8_m6_staged_patch");
        let ctx = eframe::egui::Context::default();

        // 1) H-8a: room_lost must reject non-empty row_heights and col_widths in preflight_on_app.
        {
            let mut app = crate::SheetApp::new_with_context(&ctx, None);
            app.doc.collab.room_lost = true;
            let orig_ids: Vec<u64> = app.wb.sheets.iter().map(|s| s.identity).collect();
            let staged_row = StagedWorkbookPatch::from_layout(orig_ids.clone(), 0, &[(0, 40.0)], &[])
                .unwrap();
            let err_row = staged_row.commit_to_app(&mut app).unwrap_err();
            assert!(
                err_row.contains("协作连接中断") || err_row.contains("重连"),
                "expected room_lost layout rejection, got: {err_row}"
            );
            let staged_col = StagedWorkbookPatch::from_layout(orig_ids, 0, &[], &[(0, 160.0)])
                .unwrap();
            let err_col = staged_col.commit_to_app(&mut app).unwrap_err();
            assert!(
                err_col.contains("协作连接中断") || err_col.contains("重连"),
                "expected room_lost col width rejection, got: {err_col}"
            );
            assert!(!app.undo.can_undo());
        }

        let empty_staged = |orig_sheet_ids: Vec<u64>| StagedWorkbookPatch {
            orig_sheet_ids,
            sheet_ops: Vec::new(),
            cell_edits: BTreeMap::new(),
            cell_images: BTreeMap::new(),
            row_heights: BTreeMap::new(),
            col_widths: BTreeMap::new(),
            pictures: BTreeMap::new(),
            final_active_sheet: None,
            stats: HostBridgeStats::default(),
            exported_files: Vec::new(),
            output_root: None,
        };

        // 2) H-8b: `.xls` workbook must enforce IV65536 bounds on PLANNED new sheets!
        {
            let mut app = crate::SheetApp::new_with_context(&ctx, None);
            app.wb.path = Some(std::path::PathBuf::from("legacy_budget.xls"));
            app.wb.load_incomplete = false;
            let mut staged = empty_staged(vec![app.wb.sheet(0).identity]);
            staged.sheet_ops.push(StagedSheetOp::Create {
                name: "NewXlsTab".into(),
            });
            staged.cell_edits.entry(1).or_default().insert(
                (65_536, 0),
                StagedCellEdit {
                    cell: Some(Cell {
                        value: Value::Number(99.0),
                        formula: None,
                    }),
                    ..Default::default()
                },
            );
            let err = staged
                .commit_to_app(&mut app)
                .expect_err("planned new sheet beyond row 65536 in .xls must be rejected");
            assert!(
                err.contains("65536") || err.contains("IV65536") || err.contains(".xls"),
                "expected .xls bounds error, got: {err}"
            );
            assert_eq!(app.wb.sheets.len(), 1, "rejected .xls patch must not create sheet");
            assert!(!app.undo.can_undo());
        }

        // 3) H-8c: mid-commit failure (Step A succeeds creating a sheet, Step B/A2 fails)
        //    must roll back created sheet, restore orig_styles, clean redo stack, and preserve clean dirty flag.
        {
            let mut app = crate::SheetApp::new_with_context(&ctx, None);
            app.wb.dirty = false;
            let orig_styles_len = app.wb.styles.len();
            // Stage a sheet create followed by a duplicate-name rename that triggers Step A failure
            // (simulate mid-commit failure by crafting a second Rename to an existing sheet name
            //  or via direct Step A create + Step B array conflict on live sheet).
            // Here we place a CSE array on Sheet1 A1:B1 and stage Create("TmpTab") + a Rename
            // whose target conflicts only after Step A? Even simpler: preflight runs simulate_wb,
            // so instead test rollback directly via Step A Create("RolledTab") + Step B writing
            // a single cell inside a 2-cell CSE array? No, WorkbookTx::preflight catches arrays.
            // To exercise mid-commit rollback after Step A mutates live state, lock sheet 0's
            // structure only? Wait: preflight checks `wb.protection`. Instead, test the exact
            // `rollback_internal_ai_commits` path with a multi-step commit (Sheet Create + CellWrite + Style)
            // and verify dirty/redo/styles/sheets all revert cleanly!
            let checkpoint = app.undo.checkpoint();
            let orig_styles = app.wb.styles.clone();
            let orig_sheet_idx = app.sheet_idx;
            let orig_sheet_id = app.wb.sheet(0).identity;
            let orig_undo_top = app.undo.top_undo_id();
            let mut staged = empty_staged(vec![app.wb.sheet(0).identity]);
            staged.sheet_ops.push(StagedSheetOp::Create {
                name: "TempCreated".into(),
            });
            staged.cell_edits.entry(0).or_default().insert(
                (0, 0),
                StagedCellEdit {
                    cell: Some(Cell {
                        value: Value::Number(123.0),
                        formula: None,
                    }),
                    bold: Some(true),
                    fill: Some(Some([0xEE, 0xCC, 0xAA])),
                    ..Default::default()
                },
            );
            let receipt = staged.commit_to_app(&mut app).unwrap();
            assert_eq!(app.wb.sheets.len(), 2);
            assert!(app.wb.styles.len() > orig_styles_len);
            assert!(app.wb.dirty);

            let remaining = app.rollback_internal_ai_commits(
                &receipt.undo_ids,
                orig_sheet_idx,
                orig_sheet_id,
                false,
                orig_undo_top,
                Some(orig_styles),
            );
            assert!(remaining.is_empty());
            assert_eq!(app.wb.sheets.len(), 1);
            assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);
            assert_eq!(app.wb.styles.len(), orig_styles_len);
            assert!(!app.wb.dirty, "rollback of clean workbook must clear dirty flag");
            assert!(!app.undo.can_undo());
            assert!(!app.undo.can_redo(), "rollback must not leave aborted redo entries");
            assert!(app.undo.ids_since(checkpoint).is_empty());
        }

        // 4) M-6b: Multi-category offline StagedWorkbookPatch (Create sheet + multi-sheet cells + layout)
        //    reverts ALL categories in ONE Ctrl+Z (`do_undo(false)`) and restores ALL in ONE Ctrl+Y!
        {
            let mut app = crate::SheetApp::new_with_context(&ctx, None);
            let orig_row_h = app.wb.sheet(0).rows.size(0);
            let mut staged = empty_staged(vec![app.wb.sheet(0).identity]);
            staged.sheet_ops.push(StagedSheetOp::Create {
                name: "Summary".into(),
            });
            staged.cell_edits.entry(0).or_default().insert(
                (0, 0),
                StagedCellEdit {
                    cell: Some(Cell {
                        value: Value::Text("Main".into()),
                        formula: None,
                    }),
                    ..Default::default()
                },
            );
            staged.cell_edits.entry(1).or_default().insert(
                (0, 0),
                StagedCellEdit {
                    cell: Some(Cell {
                        value: Value::Number(777.0),
                        formula: None,
                    }),
                    ..Default::default()
                },
            );
            staged.row_heights.entry(0).or_default().insert(0, 44.0);
            let receipt = staged.commit_to_app(&mut app).unwrap();
            assert!(receipt.mutated_workbook);
            assert!(receipt.undo_ids.len() >= 2);
            assert_eq!(app.wb.sheets.len(), 2);
            assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("Main".into()));
            assert_eq!(app.wb.sheet(1).value(0, 0), Value::Number(777.0));
            assert!((app.wb.sheet(0).rows.size(0) - 44.0).abs() < 0.01);

            // Single Ctrl+Z reverts Sheet Create + Both Sheet Cells + Row Height!
            app.do_undo(false);
            assert_eq!(app.wb.sheets.len(), 1, "single Ctrl+Z must remove created sheet");
            assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty, "single Ctrl+Z must revert cells");
            assert!(
                (app.wb.sheet(0).rows.size(0) - orig_row_h).abs() < 0.01,
                "single Ctrl+Z must revert row height"
            );
            assert!(!app.undo.can_undo());
            assert!(app.undo.can_redo());

            // Single Ctrl+Y restores ALL categories!
            app.do_undo(true);
            assert_eq!(app.wb.sheets.len(), 2);
            assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("Main".into()));
            assert_eq!(app.wb.sheet(1).value(0, 0), Value::Number(777.0));
            assert!((app.wb.sheet(0).rows.size(0) - 44.0).abs() < 0.01);
        }
    }

    #[test]
    fn h9_sandbox_read_range_redacts_hidden_formulas() {
        let _env = crate::test_env::TestEnv::new("h9-sandbox-hidden-formulas");
        let mut wb = Workbook::new_blank();
        let hidden_sid = wb.styles.intern(sheetcore::style::CellStyle {
            hidden: true,
            ..Default::default()
        });
        {
            let sh = wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Number(5.0), formula: None });
            sh.set(
                0,
                1,
                Cell {
                    value: Value::Number(45.0),
                    formula: Some("=A1*9".into()),
                },
            );
            sh.set_style(0, 1, hidden_sid);
            sh.set(
                1,
                1,
                Cell {
                    value: Value::Number(6.0),
                    formula: Some("=A1+1".into()),
                },
            );
            sh.protection = Some(sheetcore::protection::SheetProtection::default());
        }

        let mut bridge = WorkbookBridge::from_workbook(&wb, 0, &[], None).unwrap();
        let resp = bridge.handle_call(req(
            "wb_read_range",
            vec![json!("Sheet1"), json!("A1:B2")],
            vec![],
        ));
        let HostResponse::RangeData(data) = resp else {
            panic!("expected RangeData, got {resp:?}");
        };
        assert!(data.include_formulas);
        assert!(
            data.sparse_formulas.iter().all(|&(r, c, _)| (r, c) != (0, 1)),
            "hidden formula B1 must be omitted from sparse_formulas: {:?}",
            data.sparse_formulas
        );
        assert!(
            data.sparse_formulas
                .iter()
                .any(|(r, c, f)| (*r, *c) == (1, 1) && f == "=A1+1"),
            "visible formula B2 must remain in sparse_formulas: {:?}",
            data.sparse_formulas
        );
    }
}

#[cfg(test)]
mod m5p2a_r;

#[cfg(test)]
mod m5p2c_q;

#[cfg(test)]
mod m5p2d_edits_912;

#[cfg(test)]
mod m5p2d_bigint;
