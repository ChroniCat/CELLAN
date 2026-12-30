//! Core engine for Batch Cell Image Companion Tools:
//! 1. Folder scan & column-key auto-match planning (exact stem / prefix / contains,
//!    strict ambiguity reporting, leading-zero preservation, header/hidden/total skipping).
//! 2. Atomic Floating <-> Embedded cell image conversion planning (TopLeft / pixel-Center
//!    anchor, non-empty skip/overwrite, same-cell collision detection, sparse scanning).
//! 3. Batch image export planning & column-based naming (`Workbook::display_cell`,
//!    Windows filename sanitization, case-insensitive `_1`/`_2` collision deduplication).
//! 4. Unified single-sheet atomic transaction payload (`ImageBatchIntent` / `ImageBatchUndoDelta`)
//!    supporting cells, `wb.cell_images`, retired asset cleanup, floating pictures + chart z-order,
//!    and optional auto-fit row heights in a single reversible undo/redo step.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Result, ensure};
use sha2::{Digest, Sha256};

use crate::cell_images::{Assets, CellImage};
use crate::layout::Axis;
use crate::model::{CellRef, Sheet, Value, Workbook, cell_name};
use crate::pic::Picture;
use crate::protection::ProtOp;
use crate::richtext::RichRun;
use crate::sheet_split::{self, SplitColumn, SplitLayout};
use crate::sync::{MAX_COLS, MAX_ROWS, SheetMetaKind};
use crate::tx::{CellWrite, RecalcScope, TxEffects, TxError};
use crate::undo::{CellDelta, PictureEdit, RowHeightChange};

/// Supported image file extensions for folder batch matching (lowercase, without dot).
pub const SUPPORTED_IMAGE_EXTS: &[&str] = &["png", "jpg", "jpeg", "webp", "bmp", "gif"];
/// Upper cap on scanned files per folder scan to bound memory and scan time (M7/M9).
pub const MAX_SCAN_FILES: usize = 50_000;
/// Upper cap on matched rows per single batch insert transaction.
pub const MAX_MATCH_ROWS: usize = 10_000;
/// Upper cap on auto-fit row height in logical pixels (~409 pt ≈ 545 px).
pub const MAX_ROW_HEIGHT_PX: f32 = 540.0;
pub const MIN_ROW_HEIGHT_PX: f32 = 18.0;
pub const DEFAULT_AUTO_ROW_HEIGHT_PX: f32 = 72.0;

const EMU_PER_PX_F64: f64 = 9525.0;
const PHOTO_SLOT_MIN_W_PX: f32 = 72.0;
const PHOTO_SLOT_MIN_H_PX: f32 = 48.0;
const MAX_FLOATING_DISPLAY_W_PX: f32 = 320.0;
const MAX_FLOATING_DISPLAY_H_PX: f32 = 240.0;

/// Clone a read-only snapshot of `wb` for background image planning/export,
/// optionally finishing pending recalculations strictly inside core (M6 clean).
pub fn prepare_read_snapshot(wb: &Workbook, finish_recalc: bool) -> Workbook {
    prepare_owned_snapshot(wb.clone(), finish_recalc)
}

/// Finish a pending calculation on an isolated workbook in the preview worker.
pub fn prepare_owned_snapshot(mut snap: Workbook, finish_recalc: bool) -> Workbook {
    if finish_recalc && snap.calc_pending && !snap.calc_manual {
        crate::formula::recalc_all(&mut snap);
    }
    snap
}

/// Allocate a deterministic `ID_<32-HEX>` identifier matching `app::cell_images::allocate_cell_image_id`,
/// deduplicating identical bytes+alt and suffixing on hash collision.
pub fn allocate_cell_image_id(wb: &Workbook, asset: &CellImage) -> String {
    let mut hash = Sha256::new();
    hash.update(asset.data.as_slice());
    hash.update(asset.alt.as_bytes());
    let digest = hash.finalize();
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut base_id = String::with_capacity(3 + 32);
    base_id.push_str("ID_");
    for &b in &digest[..16] {
        base_id.push(HEX[(b >> 4) as usize] as char);
        base_id.push(HEX[(b & 0x0f) as usize] as char);
    }
    let mut id = base_id.clone();
    let mut suffix = 1u32;
    while wb
        .cell_images
        .get(&id)
        .is_some_and(|existing| existing.data.as_slice() != asset.data.as_slice())
    {
        id = format!("{base_id}_{suffix}");
        suffix = suffix.saturating_add(1);
    }
    id
}

/// Fast extraction of a local embedded `DISPIMG` asset ID from a formula,
/// falling back to full `cell_images::resolve` for computed `DISPIMG(...)` formulas.
/// Returns `Ok(Some(id))` for local embedded images, `Ok(None)` for non-image formulas,
/// and `Err(())` for remote `IMAGE("https://...")` formulas.
pub fn resolve_local_dispimg_id(
    wb: &Workbook,
    sheet: usize,
    row: u32,
    col: u32,
    formula: &str,
) -> std::result::Result<Option<String>, ()> {
    // A reference such as `=B1` shows another cell's picture and has none of its own.
    if !crate::cell_images::calls_image_function(formula) {
        return Ok(None);
    }
    if !crate::cell_images::is_direct_image_formula(formula) {
        return match crate::cell_images::resolve(wb, sheet, row, col, formula) {
            Some(spec) if !spec.remote => Ok(Some(spec.source)),
            Some(_) => Err(()),
            None => Ok(None),
        };
    }
    let trimmed = formula.trim().trim_start_matches('=').trim_start_matches('@');
    let Some((head, rest)) = trimmed.split_once('(') else {
        return Ok(None);
    };
    let tail = head.trim().rsplit('.').next().unwrap_or("");
    if tail.eq_ignore_ascii_case("IMAGE") {
        return Err(());
    }
    if !tail.eq_ignore_ascii_case("DISPIMG") {
        return Ok(None);
    }
    // Fast path for literal `_xlfn.DISPIMG("ID_...", 1)` without compiling AST.
    let arg_area = rest.trim_start();
    if let Some(after_quote) = arg_area.strip_prefix('"')
        && let Some(end_quote) = after_quote.find('"')
    {
        let lit = &after_quote[..end_quote];
        let after_lit = after_quote[end_quote + 1..].trim_start();
        if !lit.is_empty()
            && !lit.contains('"')
            && (after_lit.starts_with(',') || after_lit.starts_with(')'))
        {
            return Ok(Some(lit.to_owned()));
        }
    }
    match crate::cell_images::resolve(wb, sheet, row, col, formula) {
        Some(spec) if !spec.remote => Ok(Some(spec.source)),
        Some(_) => Err(()),
        None => Ok(None),
    }
}

/// Check whether writing to `(row, col)` on `sheet` is blocked by protection,
/// merge interior, dynamic spill tail, legacy CSE array, or pivot table overlap.
pub fn cell_write_blocked_reason(
    wb: &Workbook,
    sheet: usize,
    row: u32,
    col: u32,
) -> Option<&'static str> {
    let sh = wb.sheets.get(sheet)?;
    if row >= MAX_ROWS || col >= MAX_COLS {
        return Some("单元格坐标超出工作表范围");
    }
    if let Some(prot) = sh.protection.as_ref()
        && prot.sheet
    {
        let unlocked_by_range = sh
            .protected_ranges
            .iter()
            .any(|pr| pr.contains(row, col) && !pr.has_password());
        if !unlocked_by_range && wb.styles.get(sh.style_of(row, col)).locked {
            return Some("工作表已受保护，目标单元格已锁定");
        }
    }
    if sh
        .merges
        .at(row, col)
        .is_some_and(|(r1, c1, _, _)| (r1, c1) != (row, col))
    {
        return Some("不能直接写入合并单元格非左上角位置");
    }
    if sh.spilled.contains(&CellRef::new(row, col)) {
        return Some("目标单元格位于动态数组溢出区域");
    }
    if sh.arrays.iter().any(|(_, (r1, c1, r2, c2))| {
        row >= *r1 && row <= *r2 && col >= *c1 && col <= *c2
    }) {
        return Some("目标单元格位于数组公式区域");
    }
    if wb.pivots.iter().any(|p| {
        p.target_sheet == sheet
            && row >= p.rect.0
            && row <= p.rect.2
            && col >= p.rect.1
            && col <= p.rect.3
    }) {
        return Some("目标单元格位于数据透视表区域");
    }
    if wb
        .external_pivots
        .iter()
        .any(|p| p.contains(sh.identity, (row, col)))
    {
        return Some("目标单元格位于数据透视表区域");
    }
    None
}

// ============================================================================
// Geometry Helpers (shared by Convert & Floating Insert)
// ============================================================================

/// Compute unzoomed worksheet pixel bounds `(x0, y0, x1, y1)` of a floating picture.
pub fn picture_rect_px(cols: &Axis, rows: &Axis, pic: &Picture) -> (f32, f32, f32, f32) {
    let (r1, c1, r2, c2) = pic.rect;
    let [dx1, dy1, dx2, dy2] = pic.off;
    let x0 = cols.pos(c1) + (dx1 as f64 / EMU_PER_PX_F64) as f32;
    let y0 = rows.pos(r1) + (dy1 as f64 / EMU_PER_PX_F64) as f32;
    let x1 = cols.pos(c2) + (dx2 as f64 / EMU_PER_PX_F64) as f32;
    let y1 = rows.pos(r2) + (dy2 as f64 / EMU_PER_PX_F64) as f32;
    let x1 = if x1 <= x0 + 0.5 {
        cols.pos(c2) + cols.size(c2).max(1.0)
    } else {
        x1
    };
    let y1 = if y1 <= y0 + 0.5 {
        rows.pos(r2) + rows.size(r2).max(1.0)
    } else {
        y1
    };
    (x0.max(0.0), y0.max(0.0), x1.max(x0 + 1.0), y1.max(y0 + 1.0))
}

/// Convert an unzoomed worksheet pixel box `(x0, y0, x1, y1)` into an OOXML `twoCellAnchor`.
pub fn picture_anchor_for_px(
    cols: &Axis,
    rows: &Axis,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
) -> ((u32, u32, u32, u32), [i64; 4]) {
    let max_row = MAX_ROWS - 1;
    let max_col = MAX_COLS - 1;
    let max_x = (cols.pos(max_col) + cols.size(max_col).max(1.0)).max(2.0);
    let max_y = (rows.pos(max_row) + rows.size(max_row).max(1.0)).max(2.0);
    let x0 = x0.clamp(0.0, (max_x - 1.0).max(0.0));
    let y0 = y0.clamp(0.0, (max_y - 1.0).max(0.0));
    let x1 = x1.max(x0 + 1.0).min(max_x);
    let y1 = y1.max(y0 + 1.0).min(max_y);

    let c1 = cols.index_at(x0).min(max_col);
    let r1 = rows.index_at(y0).min(max_row);
    let dx1 = ((f64::from(x0) - f64::from(cols.pos(c1))).max(0.0) * EMU_PER_PX_F64).round() as i64;
    let dy1 = ((f64::from(y0) - f64::from(rows.pos(r1))).max(0.0) * EMU_PER_PX_F64).round() as i64;

    let c2 = cols.index_at(x1).min(max_col);
    let r2 = rows.index_at(y1).min(max_row);
    let dx2 = ((f64::from(x1) - f64::from(cols.pos(c2))).max(0.0) * EMU_PER_PX_F64).round() as i64;
    let dy2 = ((f64::from(y1) - f64::from(rows.pos(r2))).max(0.0) * EMU_PER_PX_F64).round() as i64;

    ((r1, c1, r2, c2), [dx1, dy1, dx2, dy2])
}

/// Aspect-preserving centered box inside a pixel slot `(slot_x0, slot_y0, slot_x1, slot_y1)`.
pub fn contain_box_in_slot(
    slot_x0: f32,
    slot_y0: f32,
    slot_x1: f32,
    slot_y1: f32,
    img_w: u32,
    img_h: u32,
) -> (f32, f32, f32, f32) {
    let slot_w = (slot_x1 - slot_x0).max(1.0);
    let slot_h = (slot_y1 - slot_y0).max(1.0);
    let pad_x = if slot_w >= 12.0 {
        2.0
    } else if slot_w >= 4.0 {
        1.0
    } else {
        0.0
    };
    let pad_y = if slot_h >= 12.0 {
        2.0
    } else if slot_h >= 4.0 {
        1.0
    } else {
        0.0
    };
    let avail_w = (slot_w - 2.0 * pad_x).max(1.0);
    let avail_h = (slot_h - 2.0 * pad_y).max(1.0);
    let iw = img_w.max(1) as f32;
    let ih = img_h.max(1) as f32;
    let scale = (avail_w / iw).min(avail_h / ih);
    let draw_w = (iw * scale).min(avail_w).max(1.0);
    let draw_h = (ih * scale).min(avail_h).max(1.0);
    let x0 = slot_x0 + ((slot_w - draw_w) * 0.5).max(0.0);
    let y0 = slot_y0 + ((slot_h - draw_h) * 0.5).max(0.0);
    (x0, y0, x0 + draw_w, y0 + draw_h)
}

/// Compute a floating picture anchor for a target cell (respecting merged cells).
/// - When `fit_in_cell == true`: aspect-preserving centered fit inside the cell/merge slot.
/// - When `fit_in_cell == false`: fits inside the slot if the cell is already sized as a photo slot
///   (>= 72x48 px), otherwise uses aspect-preserving natural size capped at 320x240 px from top-left.
pub fn fit_picture_to_cell_anchor(
    sh: &Sheet,
    row: u32,
    col: u32,
    img_w: u32,
    img_h: u32,
    fit_in_cell: bool,
) -> ((u32, u32, u32, u32), [i64; 4]) {
    let slot = sh.merges.at(row, col).unwrap_or((row, col, row, col));
    let slot_x0 = sh.cols.pos(slot.1);
    let slot_y0 = sh.rows.pos(slot.0);
    let slot_x1 = sh.cols.pos(slot.3) + sh.cols.size(slot.3).max(1.0);
    let slot_y1 = sh.rows.pos(slot.2) + sh.rows.size(slot.2).max(1.0);
    let slot_w = (slot_x1 - slot_x0).max(1.0);
    let slot_h = (slot_y1 - slot_y0).max(1.0);
    let (x0, y0, x1, y1) = if fit_in_cell
        || (slot_w >= PHOTO_SLOT_MIN_W_PX && slot_h >= PHOTO_SLOT_MIN_H_PX)
    {
        contain_box_in_slot(slot_x0, slot_y0, slot_x1, slot_y1, img_w, img_h)
    } else {
        let iw = img_w.max(1) as f32;
        let ih = img_h.max(1) as f32;
        let scale = (MAX_FLOATING_DISPLAY_W_PX / iw)
            .min(MAX_FLOATING_DISPLAY_H_PX / ih)
            .min(1.0);
        let draw_w = (iw * scale).max(1.0);
        let draw_h = (ih * scale).max(1.0);
        (slot_x0, slot_y0, slot_x0 + draw_w, slot_y0 + draw_h)
    };
    picture_anchor_for_px(&sh.cols, &sh.rows, x0, y0, x1, y1)
}

/// Resolve the anchor cell `(row, col)` (snapped to merge top-left) for a floating picture
/// under either `TopLeft` or pixel-`Center` policy.
pub fn resolve_picture_anchor_cell(
    sh: &Sheet,
    pic: &Picture,
    policy: AnchorPolicy,
) -> (u32, u32) {
    let (r, c) = match policy {
        AnchorPolicy::TopLeft => {
            let (r, c, _, _) = pic.shown_cells(sh);
            (r, c)
        }
        AnchorPolicy::Center => {
            let (x0, y0, x1, y1) = picture_rect_px(&sh.cols, &sh.rows, pic);
            let cx = (x0 + x1) * 0.5;
            let cy = (y0 + y1) * 0.5;
            (
                sh.rows.index_at(cy).min(MAX_ROWS - 1),
                sh.cols.index_at(cx).min(MAX_COLS - 1),
            )
        }
    };
    sh.merges.at(r, c).map_or((r, c), |m| (m.0, m.1))
}

/// Detect table layout and column headers for UI selectors without scanning the whole sheet.
pub fn detect_sheet_columns(
    wb: &Workbook,
    sheet: usize,
    active: (u32, u32),
    header_override: Option<Option<u32>>,
) -> Option<(SplitLayout, Vec<SplitColumn>)> {
    let sh = wb.sheets.get(sheet)?;
    let auto = sheet_split::detect_layout(sh, active)?;
    let layout = header_override.map_or(auto, |h| auto.with_header(h));
    let cols = sheet_split::columns(sh, &wb.styles, wb.date_system, &layout);
    Some((layout, cols))
}

fn is_total_row_label(text: &str) -> bool {
    let t = text.trim();
    if t.is_empty() {
        return false;
    }
    let lower = t.to_ascii_lowercase();
    matches!(
        t,
        "合计" | "总计" | "小计" | "汇总" | "共计" | "总汇" | "合 计" | "总 计"
    ) || t.starts_with("合计")
        || t.starts_with("总计")
        || t.starts_with("小计")
        || t.ends_with("合计")
        || t.ends_with("总计")
        || t.ends_with("小计")
        || lower == "total"
        || lower == "subtotal"
        || lower == "grand total"
        || lower.starts_with("total ")
        || lower.ends_with(" total")
}

// ============================================================================
// Tool 1: Batch Match & Insert Planning
// ============================================================================

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MatchMode {
    #[default]
    ExactStem,
    Prefix,
    Contains,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BatchInsertMode {
    #[default]
    Embedded,
    Floating,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MatchInsertOptions {
    pub folder: PathBuf,
    pub recursive: bool,
    pub key_col: u32,
    pub target_col: u32,
    pub header_row: Option<u32>,
    pub skip_header: bool,
    pub skip_hidden: bool,
    pub skip_totals: bool,
    pub overwrite: bool,
    pub match_mode: MatchMode,
    pub case_insensitive: bool,
    pub insert_mode: BatchInsertMode,
    pub auto_fit_row_height: bool,
    pub target_row_height_px: f32,
    pub max_dim_px: Option<u32>,
}

impl Default for MatchInsertOptions {
    fn default() -> Self {
        Self {
            folder: PathBuf::new(),
            recursive: false,
            key_col: 0,
            target_col: 1,
            header_row: Some(0),
            skip_header: true,
            skip_hidden: true,
            skip_totals: true,
            overwrite: false,
            match_mode: MatchMode::ExactStem,
            case_insensitive: true,
            insert_mode: BatchInsertMode::Embedded,
            auto_fit_row_height: true,
            target_row_height_px: DEFAULT_AUTO_ROW_HEIGHT_PX,
            max_dim_px: Some(1200),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexedImageFile {
    pub path: PathBuf,
    pub file_name: String,
    pub stem: String,
    pub ext: String,
    pub size_bytes: u64,
}

#[derive(Clone, Debug)]
pub struct FolderScanResult {
    pub files: Vec<IndexedImageFile>,
    pub truncated: bool,
}

/// Scan `folder` (optionally recursively) for supported image files without decoding pixels.
pub fn scan_image_folder(
    folder: &Path,
    recursive: bool,
    cancelled: &dyn Fn() -> bool,
) -> Result<FolderScanResult> {
    ensure!(folder.exists() && folder.is_dir(), "所选图片文件夹不存在或不可访问");
    let mut files = Vec::new();
    let mut truncated = false;
    let mut visited_dirs: HashSet<PathBuf> = HashSet::new();
    let mut stack = vec![folder.to_path_buf()];

    while let Some(dir) = stack.pop() {
        ensure!(!cancelled(), "已取消扫描");
        if let Ok(canon) = std::fs::canonicalize(&dir)
            && !visited_dirs.insert(canon)
        {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut subdirs = Vec::new();
        let mut local_files = Vec::new();
        for entry in entries.flatten() {
            if cancelled() {
                anyhow::bail!("已取消扫描");
            }
            let path = entry.path();
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_dir() {
                if recursive {
                    subdirs.push(path);
                }
                continue;
            }
            if !ft.is_file() && !ft.is_symlink() {
                continue;
            }
            if ft.is_symlink() && !path.is_file() {
                continue;
            }
            let Some(ext_os) = path.extension().and_then(|e| e.to_str()) else {
                continue;
            };
            let ext = ext_os.to_ascii_lowercase();
            if !SUPPORTED_IMAGE_EXTS.contains(&ext.as_str()) {
                continue;
            }
            let file_name = path
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            let stem = path
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            if stem.is_empty() {
                continue;
            }
            let size_bytes = entry.metadata().map(|m| m.len()).unwrap_or(0);
            local_files.push(IndexedImageFile {
                path,
                file_name,
                stem,
                ext,
                size_bytes,
            });
        }
        local_files.sort_by(|a, b| a.path.cmp(&b.path));
        for item in local_files {
            if files.len() >= MAX_SCAN_FILES {
                truncated = true;
                break;
            }
            files.push(item);
        }
        if truncated {
            break;
        }
        subdirs.sort();
        for sub in subdirs.into_iter().rev() {
            stack.push(sub);
        }
    }

    Ok(FolderScanResult { files, truncated })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MatchRowStatus {
    Matched { file_idx: usize },
    /// One candidate so far, but the folder was not read to the end, so another file may share the name.
    Unconfirmed { file_idx: usize },
    Missing,
    Ambiguous { candidate_names: Vec<String> },
    SkippedNonEmpty,
    SkippedBlankKey,
    SkippedBlocked { reason: &'static str },
    SkippedDuplicateTarget { first_row: u32 },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MatchPreviewRow {
    pub row: u32,
    pub target_coord: (u32, u32),
    pub key_text: String,
    pub status: MatchRowStatus,
}

#[derive(Clone, Debug)]
pub struct MatchPlan {
    pub sheet: usize,
    pub sheet_id: u64,
    pub files: Vec<IndexedImageFile>,
    pub rows: Vec<MatchPreviewRow>,
    pub matched_count: usize,
    pub unconfirmed_count: usize,
    pub missing_count: usize,
    pub ambiguous_count: usize,
    pub skipped_non_empty: usize,
    pub skipped_blank: usize,
    pub skipped_blocked: usize,
    pub skipped_hidden: usize,
    pub skipped_totals: usize,
    pub folder_truncated: bool,
    /// Where planning stopped at [`MAX_MATCH_ROWS`]: the first row left out, and how many are left.
    pub rows_left: Option<(u32, usize)>,
}

impl MatchPlan {
    pub fn matched_rows(&self) -> impl Iterator<Item = (&MatchPreviewRow, &IndexedImageFile)> {
        self.rows.iter().filter_map(|row| {
            let MatchRowStatus::Matched { file_idx } = row.status else {
                return None;
            };
            self.files.get(file_idx).map(|f| (row, f))
        })
    }
}

fn normalize_key(s: &str, case_insensitive: bool) -> String {
    let trimmed = s.trim();
    if case_insensitive {
        trimmed.to_lowercase()
    } else {
        trimmed.to_owned()
    }
}

/// Plan a column-key batch image insertion against a read-only `Workbook` snapshot.
///
/// Guarantees:
/// - Reads key cells strictly via `Workbook::display_cell` (never bare `Value::display()`),
///   preserving leading zeros such as `"001"` != `"1"`.
/// - Never silently guesses ambiguous matches (any key matching >= 2 files is flagged `Ambiguous`,
///   and nothing is `Matched` when `folder_truncated` leaves files unseen).
/// - Respects header skipping, filtered/manual hidden rows, trailing total rows, merge anchors,
///   blank-only vs overwrite policy, and sheet/cell write guards.
pub fn plan_match_insert(
    wb: &Workbook,
    sheet: usize,
    files: Vec<IndexedImageFile>,
    folder_truncated: bool,
    opts: &MatchInsertOptions,
    cancelled: &dyn Fn() -> bool,
) -> Result<MatchPlan> {
    let sh = wb
        .sheets
        .get(sheet)
        .ok_or_else(|| anyhow::anyhow!("目标工作表不存在"))?;
    ensure!(!sh.hidden, "无法对隐藏工作表执行批量插图");
    ensure!(
        opts.key_col < MAX_COLS && opts.target_col < MAX_COLS,
        "列号超出工作表范围"
    );

    let mut plan = MatchPlan {
        sheet,
        sheet_id: sh.identity,
        files,
        rows: Vec::new(),
        matched_count: 0,
        unconfirmed_count: 0,
        missing_count: 0,
        ambiguous_count: 0,
        skipped_non_empty: 0,
        skipped_blank: 0,
        skipped_blocked: 0,
        skipped_hidden: 0,
        skipped_totals: 0,
        folder_truncated,
        rows_left: None,
    };

    let Some((_, _, max_r, _)) = sh.used_bounds() else {
        return Ok(plan);
    };

    let first_row = match (opts.skip_header, opts.header_row) {
        (true, Some(h)) => h.saturating_add(1),
        _ => 0,
    };
    if first_row > max_r {
        return Ok(plan);
    }

    // Detect footer range for total/subtotal skipping.
    let footer_bounds = if opts.skip_totals {
        sheet_split::detect_layout(sh, (first_row, opts.key_col))
            .map(|l| opts.header_row.map_or(l, |h| l.with_header(Some(h))))
            .and_then(|layout| sheet_split::detect_footer(sh, &layout))
    } else {
        None
    };

    // Pre-index stems and full filenames for O(1) exact matching and fast prefix/contains search.
    let mut exact_stem_idx: HashMap<String, Vec<usize>> = HashMap::with_capacity(plan.files.len());
    let mut exact_name_idx: HashMap<String, Vec<usize>> = HashMap::with_capacity(plan.files.len());
    let norm_stems: Vec<String> = plan
        .files
        .iter()
        .enumerate()
        .map(|(i, f)| {
            let ns = normalize_key(&f.stem, opts.case_insensitive);
            let nn = normalize_key(&f.file_name, opts.case_insensitive);
            exact_stem_idx.entry(ns.clone()).or_default().push(i);
            exact_name_idx.entry(nn).or_default().push(i);
            ns
        })
        .collect();

    // Collect distinct rows present in the key column (sparse!).
    let mut candidate_rows: Vec<u32> = Vec::new();
    let mut last_row = u32::MAX;
    for (pos, _) in sh.iter_rect_views((first_row, opts.key_col, max_r, opts.key_col)) {
        if pos.row != last_row {
            last_row = pos.row;
            candidate_rows.push(pos.row);
        }
    }

    let mut claimed_targets: HashMap<(u32, u32), u32> = HashMap::new();
    let mut match_buf: Vec<usize> = Vec::new();

    let is_footer = |row| {
        footer_bounds.is_some_and(|(first, last)| (first..=last).contains(&row))
            || is_total_row_label(&wb.display_cell(sheet, row, opts.key_col))
            || (opts.key_col != 0 && is_total_row_label(&wb.display_cell(sheet, row, 0)))
    };
    let candidate_count = candidate_rows.len();
    for (idx, row) in candidate_rows.into_iter().enumerate() {
        if idx % 256 == 0 {
            ensure!(!cancelled(), "已取消匹配预览");
        }
        if opts.skip_hidden
            && (sh.hidden_rows.contains(&row) || sh.hidden_rows_user.contains(&row))
        {
            plan.skipped_hidden += 1;
            continue;
        }
        if opts.skip_totals && is_footer(row) {
            plan.skipped_totals += 1;
            continue;
        }

        // Skip error values cleanly.
        if let Some(cell) = sh.get(row, opts.key_col)
            && matches!(cell.value, Value::Error(_))
        {
            plan.skipped_blank += 1;
            continue;
        }

        let raw_key = wb.display_cell(sheet, row, opts.key_col);
        let key_trimmed = raw_key.trim().to_owned();
        if key_trimmed.is_empty() {
            plan.skipped_blank += 1;
            continue;
        }

        let target_coord = sh
            .merges
            .at(row, opts.target_col)
            .map_or((row, opts.target_col), |m| (m.0, m.1));

        if target_coord.0 != row {
            let actual = target_coord.0;
            if actual < first_row {
                plan.skipped_blocked += 1;
                continue;
            }
            if opts.skip_hidden
                && (sh.hidden_rows.contains(&actual) || sh.hidden_rows_user.contains(&actual))
            {
                plan.skipped_hidden += 1;
                continue;
            }
            if opts.skip_totals && is_footer(actual) {
                plan.skipped_totals += 1;
                continue;
            }
        }

        // Duplicate merge-anchor target check.
        if let Some(&first_r) = claimed_targets.get(&target_coord) {
            plan.skipped_blocked += 1;
            plan.rows.push(MatchPreviewRow {
                row,
                target_coord,
                key_text: key_trimmed,
                status: MatchRowStatus::SkippedDuplicateTarget { first_row: first_r },
            });
            continue;
        }

        // Target blank-only vs overwrite policy (only applies to embedded mode or if cell has content).
        if !opts.overwrite && opts.insert_mode == BatchInsertMode::Embedded {
            let occupied = sh.authored_input(target_coord.0, target_coord.1).is_some()
                || sh
                    .get(target_coord.0, target_coord.1)
                    .is_some_and(|c| !c.is_blank());
            if occupied {
                plan.skipped_non_empty += 1;
                plan.rows.push(MatchPreviewRow {
                    row,
                    target_coord,
                    key_text: key_trimmed,
                    status: MatchRowStatus::SkippedNonEmpty,
                });
                continue;
            }
        }

        // Protection / special range check for embedded mode.
        if opts.insert_mode == BatchInsertMode::Embedded
            && let Some(reason) = cell_write_blocked_reason(wb, sheet, target_coord.0, target_coord.1)
        {
            plan.skipped_blocked += 1;
            plan.rows.push(MatchPreviewRow {
                row,
                target_coord,
                key_text: key_trimmed,
                status: MatchRowStatus::SkippedBlocked { reason },
            });
            continue;
        }

        // Perform matching.
        let norm_key = normalize_key(&key_trimmed, opts.case_insensitive);
        match_buf.clear();
        match opts.match_mode {
            MatchMode::ExactStem => {
                if let Some(hits) = exact_stem_idx.get(&norm_key) {
                    match_buf.extend_from_slice(hits);
                } else if key_trimmed.contains('.')
                    && let Some(hits) = exact_name_idx.get(&norm_key)
                {
                    match_buf.extend_from_slice(hits);
                }
            }
            MatchMode::Prefix => {
                for (fi, stem) in norm_stems.iter().enumerate() {
                    if stem.starts_with(&norm_key) {
                        match_buf.push(fi);
                        if match_buf.len() >= 6 {
                            break;
                        }
                    }
                }
            }
            MatchMode::Contains => {
                for (fi, stem) in norm_stems.iter().enumerate() {
                    if stem.contains(&norm_key) {
                        match_buf.push(fi);
                        if match_buf.len() >= 6 {
                            break;
                        }
                    }
                }
            }
        }

        let status = match match_buf.len() {
            0 => {
                plan.missing_count += 1;
                MatchRowStatus::Missing
            }
            1 if folder_truncated => {
                plan.unconfirmed_count += 1;
                MatchRowStatus::Unconfirmed {
                    file_idx: match_buf[0],
                }
            }
            1 => {
                if plan.matched_count >= MAX_MATCH_ROWS {
                    plan.rows_left = Some((row, candidate_count - idx));
                    break;
                }
                claimed_targets.insert(target_coord, row);
                plan.matched_count += 1;
                MatchRowStatus::Matched {
                    file_idx: match_buf[0],
                }
            }
            _ => {
                plan.ambiguous_count += 1;
                let candidate_names = match_buf
                    .iter()
                    .take(5)
                    .map(|&fi| plan.files[fi].file_name.clone())
                    .collect();
                MatchRowStatus::Ambiguous { candidate_names }
            }
        };

        plan.rows.push(MatchPreviewRow {
            row,
            target_coord,
            key_text: key_trimmed,
            status,
        });
    }

    Ok(plan)
}

// ============================================================================
// Tool 2: Floating <-> Embedded Conversion Planning
// ============================================================================

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ConvertDirection {
    #[default]
    FloatingToEmbedded,
    EmbeddedToFloating,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FloatingConvertScope {
    SelectedPictures,
    SelectionRects,
    #[default]
    EntireSheet,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EmbeddedConvertScope {
    #[default]
    SelectionRects,
    EntireSheet,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AnchorPolicy {
    #[default]
    TopLeft,
    Center,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ConflictPolicy {
    #[default]
    SkipNonEmpty,
    Overwrite,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConvertOptions {
    pub direction: ConvertDirection,
    pub floating_scope: FloatingConvertScope,
    pub embedded_scope: EmbeddedConvertScope,
    pub anchor_policy: AnchorPolicy,
    pub conflict_policy: ConflictPolicy,
    pub bake_transform: bool,
    pub clear_source_cell: bool,
    pub fit_to_cell_bounds: bool,
}

impl Default for ConvertOptions {
    fn default() -> Self {
        Self {
            direction: ConvertDirection::FloatingToEmbedded,
            floating_scope: FloatingConvertScope::EntireSheet,
            embedded_scope: EmbeddedConvertScope::SelectionRects,
            anchor_policy: AnchorPolicy::TopLeft,
            conflict_policy: ConflictPolicy::SkipNonEmpty,
            bake_transform: true,
            clear_source_cell: true,
            // Off, because the picture would not get its size back.
            fit_to_cell_bounds: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConvertItemStatus {
    Ready,
    SkippedNonEmpty,
    SkippedSameCellCollision { first_source: String },
    SkippedBlocked { reason: &'static str },
    SkippedRemoteOrMissing,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConvertPreviewItem {
    pub pic_index: Option<usize>,
    pub cell_coord: (u32, u32),
    pub image_id: Option<String>,
    pub label: String,
    pub orig_span: String,
    pub status: ConvertItemStatus,
}

#[derive(Clone, Debug)]
pub struct ConvertPlan {
    pub direction: ConvertDirection,
    pub sheet: usize,
    pub sheet_id: u64,
    pub items: Vec<ConvertPreviewItem>,
    pub ready_count: usize,
    pub skipped_count: usize,
    pub blocked_count: usize,
}

fn coord_in_rects(coord: (u32, u32), rects: &[(u32, u32, u32, u32)]) -> bool {
    rects.iter().any(|&(r1, c1, r2, c2)| {
        let (r1, r2) = (r1.min(r2), r1.max(r2));
        let (c1, c2) = (c1.min(c2), c1.max(c2));
        coord.0 >= r1 && coord.0 <= r2 && coord.1 >= c1 && coord.1 <= c2
    })
}

fn picture_intersects_rects(sh: &Sheet, pic: &Picture, rects: &[(u32, u32, u32, u32)]) -> bool {
    let (pr1, pc1, pr2, pc2) = pic.shown_cells(sh);
    rects.iter().any(|&(r1, c1, r2, c2)| {
        let (r1, r2) = (r1.min(r2), r1.max(r2));
        let (c1, c2) = (c1.min(c2), c1.max(c2));
        pr1 <= r2 && pr2 >= r1 && pc1 <= c2 && pc2 >= c1
    })
}

/// Plan Floating -> Embedded conversion on `sheet`.
pub fn plan_floating_to_embedded(
    wb: &Workbook,
    sheet: usize,
    selected_pics: &[usize],
    sel_rects: &[(u32, u32, u32, u32)],
    opts: &ConvertOptions,
) -> ConvertPlan {
    let Some(sh) = wb.sheets.get(sheet) else {
        return ConvertPlan {
            direction: ConvertDirection::FloatingToEmbedded,
            sheet,
            sheet_id: 0,
            items: Vec::new(),
            ready_count: 0,
            skipped_count: 0,
            blocked_count: 0,
        };
    };

    let selected_set: HashSet<usize> = selected_pics.iter().copied().collect();
    let mut plan = ConvertPlan {
        direction: ConvertDirection::FloatingToEmbedded,
        sheet,
        sheet_id: sh.identity,
        items: Vec::new(),
        ready_count: 0,
        skipped_count: 0,
        blocked_count: 0,
    };

    let obj_denied = sh
        .protection
        .as_ref()
        .is_some_and(|p| p.sheet && !p.can(ProtOp::EditObjects));
    let mut claimed: HashMap<(u32, u32), String> = HashMap::new();

    for (pi, pic) in sh.pictures.iter().enumerate() {
        let included = match opts.floating_scope {
            FloatingConvertScope::SelectedPictures => selected_set.contains(&pi),
            FloatingConvertScope::SelectionRects => {
                let anchor = resolve_picture_anchor_cell(sh, pic, opts.anchor_policy);
                coord_in_rects(anchor, sel_rects) || picture_intersects_rects(sh, pic, sel_rects)
            }
            FloatingConvertScope::EntireSheet => true,
        };
        if !included {
            continue;
        }
        let target = resolve_picture_anchor_cell(sh, pic, opts.anchor_policy);
        let label = if pic.name.trim().is_empty() {
            format!("图片 {}", pi + 1)
        } else {
            pic.name.clone()
        };
        let (r1, c1, r2, c2) = pic.shown_cells(sh);
        let orig_span = if (r1, c1) == (r2, c2) {
            cell_name(r1, c1)
        } else {
            format!("{}:{}", cell_name(r1, c1), cell_name(r2, c2))
        };

        let status = if obj_denied {
            plan.blocked_count += 1;
            ConvertItemStatus::SkippedBlocked {
                reason: "工作表已受保护，不允许编辑对象",
            }
        } else if let Some(first_src) = claimed.get(&target) {
            plan.skipped_count += 1;
            ConvertItemStatus::SkippedSameCellCollision {
                first_source: first_src.clone(),
            }
        } else if let Some(reason) = cell_write_blocked_reason(wb, sheet, target.0, target.1) {
            plan.blocked_count += 1;
            ConvertItemStatus::SkippedBlocked { reason }
        } else if opts.conflict_policy == ConflictPolicy::SkipNonEmpty
            && (sh.authored_input(target.0, target.1).is_some()
                || sh.get(target.0, target.1).is_some_and(|c| !c.is_blank()))
        {
            plan.skipped_count += 1;
            ConvertItemStatus::SkippedNonEmpty
        } else {
            claimed.insert(target, label.clone());
            plan.ready_count += 1;
            ConvertItemStatus::Ready
        };

        plan.items.push(ConvertPreviewItem {
            pic_index: Some(pi),
            cell_coord: target,
            image_id: None,
            label,
            orig_span,
            status,
        });
    }

    plan
}

/// Plan Embedded -> Floating conversion on `sheet` using sparse cell iteration.
pub fn plan_embedded_to_floating(
    wb: &Workbook,
    sheet: usize,
    sel_rects: &[(u32, u32, u32, u32)],
    opts: &ConvertOptions,
) -> ConvertPlan {
    let Some(sh) = wb.sheets.get(sheet) else {
        return ConvertPlan {
            direction: ConvertDirection::EmbeddedToFloating,
            sheet,
            sheet_id: 0,
            items: Vec::new(),
            ready_count: 0,
            skipped_count: 0,
            blocked_count: 0,
        };
    };

    let mut plan = ConvertPlan {
        direction: ConvertDirection::EmbeddedToFloating,
        sheet,
        sheet_id: sh.identity,
        items: Vec::new(),
        ready_count: 0,
        skipped_count: 0,
        blocked_count: 0,
    };

    let obj_denied = sh
        .protection
        .as_ref()
        .is_some_and(|p| p.sheet && !p.can(ProtOp::EditObjects));

    let mut coords: Vec<(u32, u32, String)> = Vec::new();
    match opts.embedded_scope {
        EmbeddedConvertScope::SelectionRects => {
            let mut seen = HashSet::new();
            for &rect in sel_rects {
                let norm = (
                    rect.0.min(rect.2).min(MAX_ROWS - 1),
                    rect.1.min(rect.3).min(MAX_COLS - 1),
                    rect.0.max(rect.2).min(MAX_ROWS - 1),
                    rect.1.max(rect.3).min(MAX_COLS - 1),
                );
                for (pos, cell) in sh.iter_rect(norm) {
                    if !seen.insert((pos.row, pos.col)) {
                        continue;
                    }
                    if let Some(formula) = cell.formula.as_deref() {
                        coords.push((pos.row, pos.col, formula.to_owned()));
                    }
                }
            }
            coords.sort_unstable_by_key(|&(r, c, _)| (r, c));
        }
        EmbeddedConvertScope::EntireSheet => {
            for (loc, cell) in sh.formula_cells() {
                if let Some(fr) = cell.formula_ref() {
                    coords.push((loc.row, loc.col, fr.as_cow().into_owned()));
                }
            }
            coords.sort_unstable_by_key(|&(r, c, _)| (r, c));
        }
    }

    for (r, c, formula) in coords {
        // 图片套在 IF 等公式里时，转成浮动图片会清掉公式里的判断，不参与转换。
        if !crate::cell_images::is_direct_image_formula(&formula) {
            continue;
        }
        let resolved = resolve_local_dispimg_id(wb, sheet, r, c, &formula);
        match resolved {
            Ok(None) => continue,
            Err(()) => {
                plan.skipped_count += 1;
                plan.items.push(ConvertPreviewItem {
                    pic_index: None,
                    cell_coord: (r, c),
                    image_id: None,
                    label: "远程 IMAGE 链接".into(),
                    orig_span: cell_name(r, c),
                    status: ConvertItemStatus::SkippedRemoteOrMissing,
                });
                continue;
            }
            Ok(Some(id)) => {
                let Some(asset) = wb.cell_images.get(&id) else {
                    plan.skipped_count += 1;
                    plan.items.push(ConvertPreviewItem {
                        pic_index: None,
                        cell_coord: (r, c),
                        image_id: Some(id),
                        label: "缺失内嵌图片资源".into(),
                        orig_span: cell_name(r, c),
                        status: ConvertItemStatus::SkippedRemoteOrMissing,
                    });
                    continue;
                };
                let label = if asset.alt.trim().is_empty() {
                    id.clone()
                } else {
                    asset.alt.clone()
                };
                let status = if obj_denied {
                    plan.blocked_count += 1;
                    ConvertItemStatus::SkippedBlocked {
                        reason: "工作表已受保护，不允许编辑对象",
                    }
                } else if opts.clear_source_cell
                    && let Some(reason) = cell_write_blocked_reason(wb, sheet, r, c)
                {
                    plan.blocked_count += 1;
                    ConvertItemStatus::SkippedBlocked { reason }
                } else {
                    plan.ready_count += 1;
                    ConvertItemStatus::Ready
                };
                plan.items.push(ConvertPreviewItem {
                    pic_index: None,
                    cell_coord: (r, c),
                    image_id: Some(id),
                    label,
                    orig_span: cell_name(r, c),
                    status,
                });
            }
        }
    }

    plan
}

// ============================================================================
// Tool 3: Batch Image Export Planning & Naming
// ============================================================================

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ExportScope {
    Selection,
    #[default]
    CurrentSheet,
    EntireWorkbook,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ExportSourceFilter {
    EmbeddedOnly,
    FloatingOnly,
    #[default]
    Both,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ExportFormat {
    #[default]
    Original,
    Png,
    Jpeg,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportOptions {
    pub scope: ExportScope,
    pub source_filter: ExportSourceFilter,
    pub naming_cols: Vec<u32>,
    pub separator: String,
    pub floating_anchor: AnchorPolicy,
    pub format: ExportFormat,
    pub jpeg_quality: u8,
    pub output_dir: PathBuf,
    pub avoid_existing_overwrite: bool,
}

impl Default for ExportOptions {
    fn default() -> Self {
        Self {
            scope: ExportScope::CurrentSheet,
            source_filter: ExportSourceFilter::Both,
            naming_cols: Vec::new(),
            separator: "_".into(),
            floating_anchor: AnchorPolicy::TopLeft,
            format: ExportFormat::Original,
            jpeg_quality: 90,
            output_dir: PathBuf::new(),
            avoid_existing_overwrite: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExportImageSource {
    Embedded {
        image_id: String,
        coord: (u32, u32),
    },
    Floating {
        pic_index: usize,
        part: String,
        coord: (u32, u32),
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportItem {
    pub sheet: usize,
    pub sheet_name: String,
    pub source: ExportImageSource,
    pub coord: (u32, u32),
    pub orig_ext: String,
    pub final_ext: String,
    pub file_name: String,
    pub used_fallback_name: bool,
    pub deduplicated: bool,
    pub estimated_bytes: Option<usize>,
    pub media_missing: bool,
}

#[derive(Clone, Debug, Default)]
pub struct ExportPlan {
    pub items: Vec<ExportItem>,
    pub embedded_count: usize,
    pub floating_count: usize,
    pub missing_count: usize,
    pub fallback_count: usize,
    pub dedup_count: usize,
}

/// Sanitize a candidate filename stem so it is 100% legal on Windows NTFS/FAT32.
///
/// Replaces `\ / : * ? " < > |` and control characters with `_`, trims trailing dots/spaces,
/// prefixes `_` for Windows reserved device names (`CON`, `PRN`, `AUX`, `NUL`, `COM1..9`,
/// `LPT1..9`), and clamps length to 120 Unicode scalar values.
pub fn sanitize_windows_stem(raw: &str) -> String {
    let mut s: String = raw
        .trim()
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '_'
            } else {
                c
            }
        })
        .take(120)
        .collect();
    let trimmed_len = s.trim_end_matches(['.', ' ']).len();
    s.truncate(trimmed_len);
    let leading_trimmed = s.trim_start();
    if leading_trimmed.len() != s.len() {
        s = leading_trimmed.to_owned();
    }
    if s.is_empty() {
        return String::new();
    }
    let first_part = s.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    let is_numbered_dev = |prefix: &str| {
        first_part
            .strip_prefix(prefix)
            .is_some_and(|d| d.len() == 1 && matches!(d.as_bytes()[0], b'1'..=b'9'))
    };
    if matches!(first_part.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || is_numbered_dev("COM")
        || is_numbered_dev("LPT")
    {
        s.insert(0, '_');
    }
    s
}

/// Normalize an image extension for output filenames (`jpeg` -> `jpg`, fallback `png`).
pub fn normalize_export_ext(orig_ext: &str, format: ExportFormat) -> String {
    match format {
        ExportFormat::Png => "png".into(),
        ExportFormat::Jpeg => "jpg".into(),
        ExportFormat::Original => {
            let low = orig_ext.trim().trim_start_matches('.').to_ascii_lowercase();
            match low.as_str() {
                "jpeg" | "jpg" => "jpg".into(),
                "png" | "gif" | "bmp" | "webp" | "tif" | "tiff" | "ico" | "svg" | "emf" | "wmf" => low,
                _ => "bin".into(),
            }
        }
    }
}

/// Produce a case-insensitively unique filename (`stem.ext`, or `stem_1.ext`, `stem_2.ext`, ...).
pub fn deduplicate_filename(
    stem: &str,
    ext: &str,
    taken_lower: &mut HashSet<String>,
) -> (String, bool) {
    reserve_export_name(stem, ext, taken_lower, &mut HashMap::new(), &|| false)
        .expect("uninterrupted filename allocation")
}

fn reserve_export_name(
    stem: &str,
    ext: &str,
    taken_lower: &mut HashSet<String>,
    next_suffix: &mut HashMap<String, usize>,
    cancelled: &dyn Fn() -> bool,
) -> Option<(String, bool)> {
    let stem = if stem.is_empty() { "image" } else { stem };
    let first = format!("{stem}.{ext}");
    let key = first.to_lowercase();
    if !taken_lower.contains(&key) {
        taken_lower.insert(key);
        return Some((first, false));
    }
    // The reservation set only grows for the life of this preview.
    let next = next_suffix.entry(key).or_insert(1);
    loop {
        if cancelled() {
            return None;
        }
        let idx = *next;
        *next += 1;
        #[cfg(test)]
        crate::capacity::expansion_cost::add("export.suffixes", 1);
        let candidate = format!("{stem}_{idx}.{ext}");
        if taken_lower.insert(candidate.to_lowercase()) {
            return Some((candidate, true));
        }
    }
}

/// Collect lowercased existing filenames in a single folder.
pub fn scan_existing_filenames_lower(dir: &Path) -> HashSet<String> {
    scan_existing_filenames_cancellable(dir, &|| false).expect("uninterrupted directory scan")
}

pub fn scan_existing_filenames_cancellable(
    dir: &Path,
    cancelled: &dyn Fn() -> bool,
) -> Option<HashSet<String>> {
    if cancelled() {
        return None;
    }
    let mut out = HashSet::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Some(out);
    };
    for entry in entries.flatten() {
        if cancelled() {
            return None;
        }
        if let Some(name) = entry.file_name().to_str() {
            out.insert(name.to_lowercase());
        }
    }
    Some(out)
}

/// Plan a batch image export across selection, current sheet, or all visible sheets in workbook.
///
/// Naming reads chosen column(s) strictly via `Workbook::display_cell` (NEVER bare `Value::display()`),
/// falling back to `{sheet_name}_{coord}` when all selected columns are blank for that row.
pub fn plan_image_export(
    wb: &Workbook,
    active_sheet: usize,
    sel_rects: &[(u32, u32, u32, u32)],
    existing_files_lower: &HashSet<String>,
    opts: &ExportOptions,
) -> ExportPlan {
    plan_image_export_cancellable(
        wb,
        active_sheet,
        sel_rects,
        existing_files_lower,
        opts,
        &|| false,
    )
    .expect("uninterrupted image export planning")
}

/// No partial plan is returned when the preview is cancelled.
pub fn plan_image_export_cancellable(
    wb: &Workbook,
    active_sheet: usize,
    sel_rects: &[(u32, u32, u32, u32)],
    existing_files_lower: &HashSet<String>,
    opts: &ExportOptions,
    cancelled: &dyn Fn() -> bool,
) -> Option<ExportPlan> {
    if cancelled() {
        return None;
    }
    let mut plan = ExportPlan::default();
    let sheets: Vec<usize> = match opts.scope {
        ExportScope::Selection | ExportScope::CurrentSheet => {
            if active_sheet < wb.sheets.len() {
                vec![active_sheet]
            } else {
                Vec::new()
            }
        }
        ExportScope::EntireWorkbook => wb
            .sheets
            .iter()
            .enumerate()
            .filter(|(_, s)| !s.hidden)
            .map(|(i, _)| i)
            .collect(),
    };

    let mut taken_lower = HashSet::new();
    if opts.avoid_existing_overwrite {
        for name in existing_files_lower {
            if cancelled() {
                return None;
            }
            taken_lower.insert(name.clone());
        }
    }
    let mut next_suffix = HashMap::new();
    let sep = if opts.separator.is_empty() {
        "_"
    } else {
        opts.separator.as_str()
    };
    let has_disk_archive = wb.path.is_some();

    let include_embedded = matches!(
        opts.source_filter,
        ExportSourceFilter::EmbeddedOnly | ExportSourceFilter::Both
    );
    let include_floating = matches!(
        opts.source_filter,
        ExportSourceFilter::FloatingOnly | ExportSourceFilter::Both
    );

    let mut build_name = |si: usize,
                          sheet_name: &str,
                          coord: (u32, u32),
                          ext: &str|
     -> Option<(String, bool, bool)> {
        let mut parts = Vec::new();
        for &col in &opts.naming_cols {
            if cancelled() {
                return None;
            }
            if col < MAX_COLS {
                let display = wb.display_cell(si, coord.0, col);
                let trimmed = display.trim();
                if !trimmed.is_empty() {
                    parts.push(trimmed.to_owned());
                }
            }
        }
        let (raw_stem, used_fallback) = if parts.is_empty() {
            (format!("{sheet_name}_{}", cell_name(coord.0, coord.1)), true)
        } else {
            (parts.join(sep), false)
        };
        let mut sanitized = sanitize_windows_stem(&raw_stem);
        let fallback_final = if sanitized.is_empty() {
            sanitized = sanitize_windows_stem(&format!("{sheet_name}_{}", cell_name(coord.0, coord.1)));
            if sanitized.is_empty() {
                sanitized = format!("Sheet{}_{}", si + 1, cell_name(coord.0, coord.1));
            }
            true
        } else {
            used_fallback
        };
        let (file_name, deduplicated) = reserve_export_name(
            &sanitized,
            ext,
            &mut taken_lower,
            &mut next_suffix,
            cancelled,
        )?;
        Some((file_name, fallback_final, deduplicated))
    };

    for si in sheets {
        if cancelled() {
            return None;
        }
        let sh = &wb.sheets[si];
        let sheet_name = sh.name.clone();

        // 1. Embedded cell images (DISPIMG)
        if include_embedded {
            let mut embedded_coords: Vec<(u32, u32, String)> = Vec::new();
            if opts.scope == ExportScope::Selection && si == active_sheet {
                let mut seen = HashSet::new();
                for &rect in sel_rects {
                    if cancelled() {
                        return None;
                    }
                    let norm = (
                        rect.0.min(rect.2).min(MAX_ROWS - 1),
                        rect.1.min(rect.3).min(MAX_COLS - 1),
                        rect.0.max(rect.2).min(MAX_ROWS - 1),
                        rect.1.max(rect.3).min(MAX_COLS - 1),
                    );
                    for (pos, cell) in sh.iter_rect(norm) {
                        if cancelled() {
                            return None;
                        }
                        if !seen.insert((pos.row, pos.col)) {
                            continue;
                        }
                        if let Some(formula) = cell.formula.as_deref() {
                            embedded_coords.push((pos.row, pos.col, formula.to_owned()));
                        }
                    }
                }
                embedded_coords.sort_unstable_by_key(|&(r, c, _)| (r, c));
            } else {
                for (loc, cell) in sh.formula_cells() {
                    if cancelled() {
                        return None;
                    }
                    if let Some(fr) = cell.formula_ref() {
                        embedded_coords.push((loc.row, loc.col, fr.as_cow().into_owned()));
                    }
                }
                embedded_coords.sort_unstable_by_key(|&(r, c, _)| (r, c));
            }

            for (r, c, formula) in embedded_coords {
                if cancelled() {
                    return None;
                }
                let Ok(Some(id)) = resolve_local_dispimg_id(wb, si, r, c, &formula) else {
                    continue;
                };
                let asset = wb.cell_images.get(&id);
                let orig_ext = asset.map_or_else(|| "png".to_owned(), |a| a.ext.clone());
                let final_ext = normalize_export_ext(&orig_ext, opts.format);
                let (file_name, used_fallback_name, deduplicated) =
                    build_name(si, &sheet_name, (r, c), &final_ext)?;
                let media_missing = asset.is_none();
                plan.embedded_count += 1;
                if media_missing {
                    plan.missing_count += 1;
                }
                if used_fallback_name {
                    plan.fallback_count += 1;
                }
                if deduplicated {
                    plan.dedup_count += 1;
                }
                plan.items.push(ExportItem {
                    sheet: si,
                    sheet_name: sheet_name.clone(),
                    source: ExportImageSource::Embedded {
                        image_id: id,
                        coord: (r, c),
                    },
                    coord: (r, c),
                    orig_ext,
                    final_ext,
                    file_name,
                    used_fallback_name,
                    deduplicated,
                    estimated_bytes: asset.map(|a| a.data.len()),
                    media_missing,
                });
            }
        }

        // 2. Floating pictures
        if include_floating {
            for (pi, pic) in sh.pictures.iter().enumerate() {
                if cancelled() {
                    return None;
                }
                let anchor = resolve_picture_anchor_cell(sh, pic, opts.floating_anchor);
                if opts.scope == ExportScope::Selection
                    && si == active_sheet
                    && !coord_in_rects(anchor, sel_rects)
                    && !picture_intersects_rects(sh, pic, sel_rects)
                {
                    continue;
                }
                let orig_ext = if pic.ext.is_empty() {
                    pic.part
                        .rsplit_once('.')
                        .map(|(_, e)| e.to_ascii_lowercase())
                        .unwrap_or_default()
                } else {
                    pic.ext.clone()
                };
                let final_ext = normalize_export_ext(&orig_ext, opts.format);
                let (file_name, used_fallback_name, deduplicated) =
                    build_name(si, &sheet_name, anchor, &final_ext)?;
                let media_missing = pic.data.is_none() && !has_disk_archive;
                plan.floating_count += 1;
                if media_missing {
                    plan.missing_count += 1;
                }
                if used_fallback_name {
                    plan.fallback_count += 1;
                }
                if deduplicated {
                    plan.dedup_count += 1;
                }
                plan.items.push(ExportItem {
                    sheet: si,
                    sheet_name: sheet_name.clone(),
                    source: ExportImageSource::Floating {
                        pic_index: pi,
                        part: pic.part.clone(),
                        coord: anchor,
                    },
                    coord: anchor,
                    orig_ext,
                    final_ext,
                    file_name,
                    used_fallback_name,
                    deduplicated,
                    estimated_bytes: pic.data.as_ref().map(|d| d.len()),
                    media_missing,
                });
            }
        }
    }

    (!cancelled()).then_some(plan)
}

// ============================================================================
// Unified Atomic Core Transaction: ImageBatchIntent & ImageBatchUndoDelta
// ============================================================================

/// Atomic single-sheet image batch transaction intent covering:
/// - Batch embedded image inserts (`cell_writes` + `added_cell_images` + optional `row_heights`)
/// - Batch floating image inserts (`pictures_after`)
/// - Atomic Floating -> Embedded conversion (`pictures_after` removing source pics + `cell_writes` + `added_cell_images`)
/// - Atomic Embedded -> Floating conversion (`pictures_after` adding floating pics + optional `cell_writes` clearing source cells + `retire_cell_image_ids`)
#[derive(Clone, Debug)]
pub struct ImageBatchIntent {
    pub sheet: usize,
    pub label: String,
    pub cell_writes: Vec<CellWrite>,
    pub added_cell_images: Assets,
    /// Candidate image IDs from cleared `DISPIMG` cells to retire if no formula references them.
    pub retire_cell_image_ids: Vec<String>,
    /// Optional replacement floating pictures and coupled `(chart_uid, before_depth, after_depth)` updates.
    pub pictures_after: Option<(Vec<Picture>, Vec<(u64, usize, usize)>)>,
    /// Optional pre-hydrated `before` pictures (so deleted lazy disk-backed pictures keep their bytes
    /// in undo history and survive `Convert -> Save -> Undo -> Resave` cleanly!).
    pub hydrated_before_pictures: Option<Vec<Picture>>,
    /// Optional auto-fit row height changes committed in the same undo step.
    pub row_heights: Vec<RowHeightChange>,
}

/// Reversible single-step undo/redo payload stored inside `TxDelta::ImageBatch`.
#[derive(Clone, Debug)]
pub struct ImageBatchUndoDelta {
    pub sheet: usize,
    pub sheet_id: u64,
    pub cell_deltas: Vec<CellDelta>,
    /// Previous rich-text runs cleared by overwritten/cleared cells (restored on Undo).
    pub rich_deltas: Vec<(u32, u32, Option<Vec<RichRun>>)>,
    /// Newly added embedded assets (undone via `undo_image_additions`, redone by re-inserting).
    pub added_images: Assets,
    /// Previously existing embedded assets retired by clearing their last referencing `DISPIMG` cell
    /// (restored to `wb.cell_images` on Undo and re-retired on Redo).
    pub retired_images: Assets,
    pub pictures: Option<PictureEdit>,
    pub row_heights: Vec<RowHeightChange>,
}

/// Result returned by [`ImageBatchUndoDelta::apply`] for `UndoStack` to build `Applied`.
#[derive(Clone, Debug, Default)]
pub struct ImageBatchReplayResult {
    pub touched: Vec<(usize, u32, u32)>,
    pub style_changes: Vec<(usize, u32, u32)>,
    pub meta_sync: Vec<(usize, SheetMetaKind)>,
    pub needs_recalc: bool,
}

impl ImageBatchIntent {
    /// Strict zero-mutation preflight before executing any write on `wb`.
    pub fn preflight(&self, wb: &Workbook) -> std::result::Result<(), TxError> {
        let Some(sh) = wb.sheets.get(self.sheet) else {
            return Err(TxError::InvalidSheet);
        };
        if sh.hidden {
            return Err(TxError::WriteBlocked);
        }
        let touches_objects = !self.added_cell_images.is_empty()
            || !self.retire_cell_image_ids.is_empty()
            || self.pictures_after.is_some();
        if touches_objects
            && sh
                .protection
                .as_ref()
                .is_some_and(|p| p.sheet && !p.can(ProtOp::EditObjects))
        {
            return Err(TxError::WriteBlocked);
        }
        if !self.row_heights.is_empty()
            && sh
                .protection
                .as_ref()
                .is_some_and(|p| p.sheet && !p.can(ProtOp::FormatRows))
        {
            return Err(TxError::WriteBlocked);
        }
        for (id, asset) in &self.added_cell_images {
            if !crate::cell_images::valid_asset(id, asset) {
                return Err(TxError::WriteBlocked);
            }
            if wb
                .cell_images
                .get(id)
                .is_some_and(|live| live.data != asset.data)
            {
                return Err(TxError::WriteBlocked);
            }
        }
        let mut seen_coords = HashSet::with_capacity(self.cell_writes.len());
        for w in &self.cell_writes {
            if w.row >= MAX_ROWS || w.col >= MAX_COLS {
                return Err(TxError::InvalidCellCoord);
            }
            if !seen_coords.insert((w.row, w.col)) {
                return Err(TxError::InvalidCellCoord);
            }
            if w.cell.is_some()
                && cell_write_blocked_reason(wb, self.sheet, w.row, w.col).is_some()
            {
                return Err(TxError::WriteBlocked);
            }
            if let Some(sid) = w.style
                && usize::from(sid) >= wb.styles.len()
            {
                return Err(TxError::WriteBlocked);
            }
        }
        for rh in &self.row_heights {
            if rh.row >= MAX_ROWS {
                return Err(TxError::InvalidCellCoord);
            }
            if let Some(h) = rh.after
                && (!h.is_finite() || h <= 0.0 || h > 4096.0)
            {
                return Err(TxError::WriteBlocked);
            }
        }
        if let Some(hydrated) = &self.hydrated_before_pictures
            && hydrated.len() != sh.pictures.len()
        {
            return Err(TxError::CollabRejected);
        }
        Ok(())
    }

    /// Execute this intent atomically on `wb`, returning `Ok(None)` if it was a pure no-op.
    pub fn execute(
        self,
        wb: &mut Workbook,
    ) -> std::result::Result<Option<(ImageBatchUndoDelta, TxEffects)>, TxError> {
        self.preflight(wb)?;

        let sheet = self.sheet;
        let sheet_id = wb.sheets[sheet].identity;

        // 1. Determine actual cell deltas and rich-text clears.
        let mut cell_deltas = Vec::new();
        let mut rich_deltas = Vec::new();
        let mut touched_cells = Vec::new();
        {
            let sh = &wb.sheets[sheet];
            for w in &self.cell_writes {
                let before_cell = sh
                    .authored_input(w.row, w.col)
                    .map(|c| c.into_owned())
                    .unwrap_or_default();
                let before_style = sh.style_of(w.row, w.col);
                let before_dyn = sh.is_declared_dynamic_formula(w.row, w.col);
                let after_cell = w.cell.clone().unwrap_or_else(|| before_cell.clone());
                let after_style = w.style.unwrap_or(before_style);
                let cell_changed = w.cell.is_some()
                    && (before_cell.value != after_cell.value
                        || before_cell.formula != after_cell.formula
                        || before_dyn);
                let style_changed = after_style != before_style;
                let has_rich = w.cell.is_some() && sh.rich.contains_key(&(w.row, w.col));
                if !cell_changed && !style_changed && !has_rich {
                    continue;
                }
                if has_rich {
                    rich_deltas.push((w.row, w.col, sh.rich.get(&(w.row, w.col)).cloned()));
                }
                cell_deltas.push(CellDelta {
                    dynamic: before_dyn.then_some((true, false)),
                    sheet,
                    row: w.row,
                    col: w.col,
                    before: before_cell,
                    after: after_cell,
                    before_style,
                    after_style,
                });
                if cell_changed {
                    touched_cells.push((sheet, w.row, w.col));
                }
            }
        }

        // 2. Determine actual picture edit (hydrating deleted lazy disk-backed pictures for undo).
        let picture_edit = if let Some((after_pics, chart_depths)) = self.pictures_after {
            let live_before = &wb.sheets[sheet].pictures;
            if *live_before == after_pics && chart_depths.is_empty() {
                None
            } else {
                let mut before_pics = self
                    .hydrated_before_pictures
                    .unwrap_or_else(|| live_before.clone());
                // Ensure any lazy picture being removed has its raw bytes hydrated before deletion.
                let after_parts: HashSet<&str> =
                    after_pics.iter().map(|p| p.part.as_str()).collect();
                let need_hydrate = before_pics
                    .iter()
                    .any(|p| p.data.is_none() && !after_parts.contains(p.part.as_str()));
                if need_hydrate
                    && let Some(mut zip_src) = wb.open_media_zip_source()
                {
                    const HYDRATE_CAP: usize = 64 * 1024 * 1024;
                    for p in &mut before_pics {
                        if p.data.is_none()
                            && !after_parts.contains(p.part.as_str())
                            && let Some(bytes) = zip_src.read_part(&p.part, HYDRATE_CAP)
                        {
                            p.data = Some(Arc::new(bytes));
                        }
                    }
                }
                Some(PictureEdit {
                    sheet,
                    before: before_pics,
                    after: after_pics,
                    chart_depths,
                })
            }
        } else {
            None
        };

        // 3. Determine actual row height changes.
        let mut actual_row_heights = Vec::new();
        {
            let sh = &wb.sheets[sheet];
            let def = sh.rows.default_size();
            for rh in self.row_heights {
                let before_custom = sh.rows.custom_size_at(rh.row);
                let before_h = before_custom.unwrap_or(def);
                let after_h = rh.after.unwrap_or(def);
                let before_auto = sh.auto_row_heights.contains(&rh.row);
                if (before_h - after_h).abs() > 0.01 || before_auto != rh.after_auto {
                    actual_row_heights.push(RowHeightChange {
                        row: rh.row,
                        before: before_custom,
                        after: rh.after,
                        before_auto,
                        after_auto: rh.after_auto,
                    });
                }
            }
        }

        let images_to_add: Assets = self
            .added_cell_images
            .into_iter()
            .filter(|(id, _)| {
                !(wb.cell_image_catalog.contains(id) && wb.cell_images.contains_key(id))
            })
            .collect();

        // True no-op check before touching any workbook state.
        if cell_deltas.is_empty()
            && picture_edit.is_none()
            && actual_row_heights.is_empty()
            && images_to_add.is_empty()
        {
            let has_retirable = if self.retire_cell_image_ids.is_empty() {
                false
            } else {
                let live_ids = crate::cell_images::formula_image_ids(wb);
                self.retire_cell_image_ids
                    .iter()
                    .any(|id| wb.cell_images.contains_key(id) && !live_ids.contains(id))
            };
            if !has_retirable {
                return Ok(None);
            }
        }

        // 4. Apply cell deltas, rich clears, pictures, and row heights atomically.
        {
            let sh = &mut wb.sheets[sheet];
            for d in &cell_deltas {
                if d.after.is_blank() {
                    if sh.authored_input(d.row, d.col).is_some() {
                        sh.remove(d.row, d.col);
                    }
                } else {
                    sh.set_with_dynamic_declaration(d.row, d.col, d.after.clone(), false);
                }
                if d.after_style != d.before_style {
                    sh.set_style(d.row, d.col, d.after_style);
                }
            }
            for &(r, c, _) in &rich_deltas {
                if sh.rich.remove(&(r, c)).is_some() {
                    sh.rich_dirty = true;
                }
            }
            if let Some(pe) = &picture_edit {
                sh.pictures = pe.after.clone();
                sh.pictures_dirty = true;
                if !pe.chart_depths.is_empty() {
                    for &(uid, _, after_depth) in &pe.chart_depths {
                        if let Some(ch) = sh.charts.iter_mut().find(|c| c.uid.raw() == uid) {
                            ch.picture_depth = after_depth;
                        }
                    }
                    sh.charts_dirty = true;
                }
            }
            if !actual_row_heights.is_empty() {
                let def = sh.rows.default_size();
                sh.rows.set_many(
                    actual_row_heights
                        .iter()
                        .map(|ch| (ch.row, ch.after.unwrap_or(def))),
                );
                for ch in &actual_row_heights {
                    if ch.after_auto && sh.rows.custom_size_at(ch.row).is_some() {
                        sh.auto_row_heights.insert(ch.row);
                    } else {
                        sh.auto_row_heights.remove(&ch.row);
                    }
                }
                sh.layout_dirty = true;
                sh.bump_display_style_revision();
            }
        }

        // 5. Register newly added cell images.
        let mut actually_added: Assets = BTreeMap::new();
        for (id, asset) in images_to_add {
            wb.retired_cell_images.remove(&id);
            let inserted_img = wb.cell_images.insert(id.clone(), asset.clone()).is_none();
            let inserted_cat = wb.cell_image_catalog.insert(id.clone());
            if inserted_img || inserted_cat {
                actually_added.insert(id, asset);
            }
        }

        // 6. Retire orphaned cell images from cleared source cells (only if no surviving formula uses them).
        let mut actually_retired: Assets = BTreeMap::new();
        if !self.retire_cell_image_ids.is_empty() {
            let unique_ids: BTreeSet<String> = self.retire_cell_image_ids.into_iter().collect();
            let live_ids = crate::cell_images::formula_image_ids(wb);
            for id in unique_ids {
                if !live_ids.contains(&id)
                    && let Some(asset) = wb.cell_images.remove(&id)
                {
                    wb.cell_image_catalog.remove(&id);
                    wb.retired_cell_images.insert(id.clone());
                    actually_retired.insert(id, asset);
                }
            }
        }

        wb.dirty = true;

        let recalc = if touched_cells.is_empty() {
            RecalcScope::None
        } else {
            RecalcScope::Cells(touched_cells)
        };
        let effects = TxEffects {
            invalidate_deps: !cell_deltas.is_empty(),
            recalc,
            invalidate_render_caches: true,
            touched_sheets: vec![sheet],
            ..TxEffects::default()
        };

        let delta = ImageBatchUndoDelta {
            sheet,
            sheet_id,
            cell_deltas,
            rich_deltas,
            added_images: actually_added,
            retired_images: actually_retired,
            pictures: picture_edit,
            row_heights: actual_row_heights,
        };

        Ok(Some((delta, effects)))
    }
}

impl ImageBatchUndoDelta {
    pub fn is_empty(&self) -> bool {
        self.cell_deltas.is_empty()
            && self.rich_deltas.is_empty()
            && self.added_images.is_empty()
            && self.retired_images.is_empty()
            && self.pictures.is_none()
            && self.row_heights.is_empty()
    }

    pub fn payload_bytes(&self) -> usize {
        use std::mem::size_of;
        let mut seen_ptrs = HashSet::new();
        let mut blob_bytes = 0usize;
        let mut count_arc = |arc: &Arc<Vec<u8>>| {
            let ptr = Arc::as_ptr(arc) as usize;
            if seen_ptrs.insert(ptr) {
                blob_bytes = blob_bytes.saturating_add(arc.len());
            }
        };
        for asset in self.added_images.values().chain(self.retired_images.values()) {
            count_arc(&asset.data);
        }
        if let Some(pe) = &self.pictures {
            for p in pe.before.iter().chain(pe.after.iter()) {
                if let Some(d) = &p.data {
                    count_arc(d);
                }
            }
        }
        size_of::<Self>()
            + self.cell_deltas.capacity() * size_of::<CellDelta>()
            + self.row_heights.capacity() * size_of::<RowHeightChange>()
            + self.rich_deltas.len() * 64
            + self.pictures.as_ref().map_or(0, |pe| {
                (pe.before.len() + pe.after.len()) * size_of::<Picture>()
                    + pe.chart_depths.len() * size_of::<(u64, usize, usize)>()
            })
            + blob_bytes
    }

    /// Replay Undo (`redo == false`) or Redo (`redo == true`) atomically on `wb`.
    /// Returns `None` without mutating `wb` if sheet identity or protection blocks replay.
    pub fn apply(&self, wb: &mut Workbook, redo: bool) -> Option<ImageBatchReplayResult> {
        let sh = wb.sheets.get(self.sheet)?;
        if sh.identity != self.sheet_id {
            return None;
        }
        let touches_objects = self.pictures.is_some()
            || !self.added_images.is_empty()
            || !self.retired_images.is_empty();
        if touches_objects
            && sh
                .protection
                .as_ref()
                .is_some_and(|p| p.sheet && !p.can(ProtOp::EditObjects))
        {
            return None;
        }
        if !self.row_heights.is_empty()
            && sh
                .protection
                .as_ref()
                .is_some_and(|p| p.sheet && !p.can(ProtOp::FormatRows))
        {
            return None;
        }
        for d in &self.cell_deltas {
            if cell_write_blocked_reason(wb, self.sheet, d.row, d.col).is_some() {
                return None;
            }
        }

        let mut out = ImageBatchReplayResult::default();
        let sheet = self.sheet;

        // 1. Replay cells, rich runs, floating pictures, and row heights.
        {
            let sh = &mut wb.sheets[sheet];
            for d in &self.cell_deltas {
                let target_cell = if redo { &d.after } else { &d.before };
                let target_style = if redo { d.after_style } else { d.before_style };
                let target_dyn = match d.dynamic {
                    Some((before_d, after_d)) => if redo { after_d } else { before_d },
                    None => false,
                };
                if target_cell.is_blank() {
                    if sh.authored_input(d.row, d.col).is_some() {
                        sh.remove(d.row, d.col);
                    }
                } else {
                    sh.set_with_dynamic_declaration(d.row, d.col, target_cell.clone(), target_dyn);
                }
                if d.after_style != d.before_style {
                    sh.set_style(d.row, d.col, target_style);
                    out.style_changes.push((sheet, d.row, d.col));
                }
                if d.before.value != d.after.value
                    || d.before.formula != d.after.formula
                    || d.dynamic.is_some()
                {
                    out.touched.push((sheet, d.row, d.col));
                    out.needs_recalc = true;
                }
            }
            for (r, c, before_runs) in &self.rich_deltas {
                if redo {
                    if sh.rich.remove(&(*r, *c)).is_some() {
                        sh.rich_dirty = true;
                    }
                } else if let Some(runs) = before_runs {
                    sh.rich.insert((*r, *c), runs.clone());
                    sh.rich_dirty = true;
                }
            }
            if let Some(pe) = &self.pictures {
                sh.pictures = if redo {
                    pe.after.clone()
                } else {
                    pe.before.clone()
                };
                sh.pictures_dirty = true;
                if !pe.chart_depths.is_empty() {
                    for &(uid, before_depth, after_depth) in &pe.chart_depths {
                        if let Some(ch) = sh.charts.iter_mut().find(|c| c.uid.raw() == uid) {
                            ch.picture_depth = if redo { after_depth } else { before_depth };
                        }
                    }
                    sh.charts_dirty = true;
                }
            }
            if !self.row_heights.is_empty() {
                let def = sh.rows.default_size();
                let mut wire_items = Vec::with_capacity(self.row_heights.len());
                let items: Vec<(u32, f32)> = self
                    .row_heights
                    .iter()
                    .map(|ch| {
                        let target = if redo { ch.after } else { ch.before };
                        (ch.row, target.unwrap_or(def))
                    })
                    .collect();
                sh.rows.set_many(items.iter().copied());
                for (ch, &(row, h)) in self.row_heights.iter().zip(items.iter()) {
                    let target_auto = if redo { ch.after_auto } else { ch.before_auto };
                    let is_auto = target_auto && sh.rows.custom_size_at(row).is_some();
                    if is_auto {
                        sh.auto_row_heights.insert(row);
                    } else {
                        sh.auto_row_heights.remove(&row);
                    }
                    wire_items.push((row, h, is_auto));
                }
                sh.layout_dirty = true;
                sh.bump_display_style_revision();
                out.meta_sync
                    .push((sheet, SheetMetaKind::RowHeightsAuto(wire_items)));
            }
        }

        // 2. Replay added_images and retired_images symmetry.
        if redo {
            for (id, asset) in &self.added_images {
                wb.retired_cell_images.remove(id);
                wb.cell_images.insert(id.clone(), asset.clone());
                wb.cell_image_catalog.insert(id.clone());
            }
            if !self.retired_images.is_empty() {
                crate::cell_images::undo_image_additions(wb, self.retired_images.keys().cloned());
            }
        } else {
            if !self.added_images.is_empty() {
                crate::cell_images::undo_image_additions(wb, self.added_images.keys().cloned());
            }
            for (id, asset) in &self.retired_images {
                wb.retired_cell_images.remove(id);
                wb.cell_images.insert(id.clone(), asset.clone());
                wb.cell_image_catalog.insert(id.clone());
            }
        }

        wb.dirty = true;
        Some(out)
    }
}

#[cfg(test)]
mod m5p1;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Cell, Value, Workbook};
    use crate::protection::SheetProtection;

    fn sample_png() -> Vec<u8> {
        vec![
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00,
            0x00, 0x90, 0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08,
            0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D,
            0xB0, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ]
    }

    fn text_cell(s: &str) -> Cell {
        Cell {
            value: Value::text(s),
            formula: None,
        }
    }

    #[test]
    fn match_plan_preserves_leading_zeros_flags_ambiguity_and_skips_hidden_and_totals() {
        let mut wb = Workbook::new_blank();
        {
            let sh = &mut wb.sheets[0];
            sh.set(0, 0, text_cell("编号"));
            sh.set(0, 1, text_cell("图片"));
            sh.set(1, 0, text_cell(" 001 "));
            sh.set(2, 0, text_cell("1"));
            sh.set(3, 0, text_cell("002")); // ambiguous: 002.png + 002.jpg
            sh.set(4, 0, text_cell("003")); // missing
            sh.set(5, 0, text_cell("004")); // hidden row
            sh.set(6, 0, text_cell("005")); // target non-empty
            sh.set(6, 1, text_cell("已有内容"));
            sh.set(7, 0, text_cell("合计"));
            sh.hidden_rows.insert(5);
        }

        let files = vec![
            IndexedImageFile {
                path: PathBuf::from("001.png"),
                file_name: "001.png".into(),
                stem: "001".into(),
                ext: "png".into(),
                size_bytes: 68,
            },
            IndexedImageFile {
                path: PathBuf::from("002.png"),
                file_name: "002.png".into(),
                stem: "002".into(),
                ext: "png".into(),
                size_bytes: 68,
            },
            IndexedImageFile {
                path: PathBuf::from("002.jpg"),
                file_name: "002.jpg".into(),
                stem: "002".into(),
                ext: "jpg".into(),
                size_bytes: 68,
            },
            IndexedImageFile {
                path: PathBuf::from("004.png"),
                file_name: "004.png".into(),
                stem: "004".into(),
                ext: "png".into(),
                size_bytes: 68,
            },
            IndexedImageFile {
                path: PathBuf::from("005.png"),
                file_name: "005.png".into(),
                stem: "005".into(),
                ext: "png".into(),
                size_bytes: 68,
            },
        ];

        let opts = MatchInsertOptions {
            key_col: 0,
            target_col: 1,
            header_row: Some(0),
            skip_header: true,
            skip_hidden: true,
            skip_totals: true,
            overwrite: false,
            match_mode: MatchMode::ExactStem,
            case_insensitive: true,
            ..Default::default()
        };

        let plan = plan_match_insert(&wb, 0, files, false, &opts, &|| false).unwrap();
        assert_eq!(plan.matched_count, 1, "only trimmed '001' must match");
        assert_eq!(plan.missing_count, 2, "'1' (!= '001') and '003' must be missing");
        assert_eq!(plan.ambiguous_count, 1, "'002' must be flagged ambiguous");
        assert_eq!(plan.skipped_hidden, 1);
        assert_eq!(plan.skipped_non_empty, 1);
        assert_eq!(plan.skipped_totals, 1);

        let r1 = plan.rows.iter().find(|r| r.row == 1).unwrap();
        assert_eq!(r1.status, MatchRowStatus::Matched { file_idx: 0 });
        let r2 = plan.rows.iter().find(|r| r.row == 2).unwrap();
        assert_eq!(r2.status, MatchRowStatus::Missing);
        let r3 = plan.rows.iter().find(|r| r.row == 3).unwrap();
        assert!(matches!(r3.status, MatchRowStatus::Ambiguous { .. }));
    }

    #[test]
    fn match_plan_prefix_and_contains_detect_ambiguity_and_case_sensitivity() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, text_cell("SKU"));
        wb.sheets[0].set(1, 0, text_cell("AB"));
        wb.sheets[0].set(2, 0, text_cell("xyz"));

        let files = vec![
            IndexedImageFile {
                path: PathBuf::from("AB_1.png"),
                file_name: "AB_1.png".into(),
                stem: "AB_1".into(),
                ext: "png".into(),
                size_bytes: 10,
            },
            IndexedImageFile {
                path: PathBuf::from("AB_2.png"),
                file_name: "AB_2.png".into(),
                stem: "AB_2".into(),
                ext: "png".into(),
                size_bytes: 10,
            },
            IndexedImageFile {
                path: PathBuf::from("item_XYZ_main.png"),
                file_name: "item_XYZ_main.png".into(),
                stem: "item_XYZ_main".into(),
                ext: "png".into(),
                size_bytes: 10,
            },
        ];

        let opts = MatchInsertOptions {
            match_mode: MatchMode::Contains,
            case_insensitive: true,
            ..Default::default()
        };
        let plan = plan_match_insert(&wb, 0, files.clone(), false, &opts, &|| false).unwrap();
        assert_eq!(plan.ambiguous_count, 1);
        assert_eq!(plan.matched_count, 1);

        let opts_sensitive = MatchInsertOptions {
            match_mode: MatchMode::Contains,
            case_insensitive: false,
            ..Default::default()
        };
        let plan2 = plan_match_insert(&wb, 0, files, false, &opts_sensitive, &|| false).unwrap();
        assert_eq!(plan2.matched_count, 0);
        assert_eq!(plan2.missing_count, 1);
    }

    #[test]
    fn windows_filename_sanitization_and_case_insensitive_dedup() {
        assert_eq!(sanitize_windows_stem("A/B:C*D?\"<E>| "), "A_B_C_D___E__");
        assert_eq!(sanitize_windows_stem("CON"), "_CON");
        assert_eq!(sanitize_windows_stem("com1.test"), "_com1.test");
        assert_eq!(sanitize_windows_stem("lpt9"), "_lpt9");
        assert_eq!(sanitize_windows_stem("trailing...   "), "trailing");
        assert_eq!(sanitize_windows_stem("   "), "");

        let mut taken = HashSet::new();
        assert_eq!(deduplicate_filename("Item", "png", &mut taken), ("Item.png".into(), false));
        assert_eq!(deduplicate_filename("item", "png", &mut taken), ("item_1.png".into(), true));
        assert_eq!(deduplicate_filename("ITEM", "png", &mut taken), ("ITEM_2.png".into(), true));
    }

    #[test]
    fn export_plan_uses_display_cell_date_formatting_fallback_and_dedup() {
        let mut wb = Workbook::new_blank();
        let mut date_style = wb.styles.get(0).clone();
        date_style.format = "yyyy-mm-dd".into();
        let date_sid = wb.styles.intern(date_style);
        let asset = CellImage {
            data: Arc::new(sample_png()),
            ext: "png".into(),
            alt: "photo".into(),
            width: 1,
            height: 1,
        };
        wb.cell_images.insert("ID_01".into(), asset);
        {
            let sh = &mut wb.sheets[0];
            sh.name = "订单".into();
            // Serial 45323 = 2024-02-01 in 1900 date system.
            sh.set(1, 0, Cell { value: Value::Number(45323.0), formula: None });
            sh.set_style(1, 0, date_sid);
            sh.set(1, 1, Cell { value: Value::text("photo"), formula: Some("_xlfn.DISPIMG(\"ID_01\",1)".into()) });
            // Duplicate date row -> should deduplicate with _1
            sh.set(2, 0, Cell { value: Value::Number(45323.0), formula: None });
            sh.set_style(2, 0, date_sid);
            sh.set(2, 1, Cell { value: Value::text("photo"), formula: Some("_xlfn.DISPIMG(\"ID_01\",1)".into()) });
            // Blank naming column row -> fallback {表名}_{坐标}
            sh.set(3, 1, Cell { value: Value::text("photo"), formula: Some("_xlfn.DISPIMG(\"ID_01\",1)".into()) });
        }

        let opts = ExportOptions {
            scope: ExportScope::CurrentSheet,
            source_filter: ExportSourceFilter::EmbeddedOnly,
            naming_cols: vec![0],
            format: ExportFormat::Original,
            ..Default::default()
        };
        let plan = plan_image_export(&wb, 0, &[], &HashSet::new(), &opts);
        assert_eq!(plan.items.len(), 3);
        assert_eq!(plan.items[0].file_name, "2024-02-01.png");
        assert_eq!(plan.items[1].file_name, "2024-02-01_1.png");
        assert!(plan.items[1].deduplicated);
        assert_eq!(plan.items[2].file_name, "订单_B4.png");
        assert!(plan.items[2].used_fallback_name);
    }

    #[test]
    fn floating_to_embedded_plan_center_anchor_and_same_cell_collision() {
        let mut wb = Workbook::new_blank();
        {
            let sh = &mut wb.sheets[0];
            // Two floating pics: both centered inside B2 (r=1, c=1)
            sh.pictures.push(Picture {
                rect: (0, 0, 2, 2),
                part: "xl/media/p1.png".into(),
                data: Some(Arc::new(sample_png())),
                ext: "png".into(),
                name: "图1".into(),
                ..Default::default()
            });
            sh.pictures.push(Picture {
                rect: (0, 0, 2, 2),
                part: "xl/media/p2.png".into(),
                data: Some(Arc::new(sample_png())),
                ext: "png".into(),
                name: "图2".into(),
                ..Default::default()
            });
        }
        let opts = ConvertOptions {
            direction: ConvertDirection::FloatingToEmbedded,
            floating_scope: FloatingConvertScope::EntireSheet,
            anchor_policy: AnchorPolicy::Center,
            conflict_policy: ConflictPolicy::SkipNonEmpty,
            ..Default::default()
        };
        let plan = plan_floating_to_embedded(&wb, 0, &[], &[], &opts);
        assert_eq!(plan.ready_count, 1);
        assert_eq!(plan.skipped_count, 1);
        assert_eq!(plan.items[0].cell_coord, (1, 1));
        assert_eq!(plan.items[0].status, ConvertItemStatus::Ready);
        assert!(matches!(
            plan.items[1].status,
            ConvertItemStatus::SkippedSameCellCollision { .. }
        ));
    }

    #[test]
    fn image_batch_intent_atomic_convert_undo_redo_and_protection_reject() {
        let mut wb = Workbook::new_blank();
        let png = Arc::new(sample_png());
        let asset = CellImage {
            data: png.clone(),
            ext: "png".into(),
            alt: "pic1".into(),
            width: 1,
            height: 1,
        };
        let id = allocate_cell_image_id(&wb, &asset);
        let formula = format!("_xlfn.DISPIMG(\"{id}\",1)");

        // 1. Floating -> Embedded with auto-fit row height
        wb.sheets[0].pictures.push(Picture {
            rect: (1, 1, 3, 2),
            part: crate::pic_write::memory_part(&png, "png"),
            data: Some(png.clone()),
            ext: "png".into(),
            name: "pic1".into(),
            ..Default::default()
        });
        let intent = ImageBatchIntent {
            sheet: 0,
            label: "浮图转嵌图".into(),
            cell_writes: vec![CellWrite::cell(
                1,
                1,
                Cell {
                    value: Value::text("pic1"),
                    formula: Some(formula.clone().into()),
                },
            )],
            added_cell_images: [(id.clone(), asset.clone())].into_iter().collect(),
            retire_cell_image_ids: Vec::new(),
            pictures_after: Some((Vec::new(), Vec::new())),
            hydrated_before_pictures: None,
            row_heights: vec![RowHeightChange {
                row: 1,
                before: None,
                after: Some(80.0),
                before_auto: false,
                after_auto: true,
            }],
        };
        let (delta, _) = intent.execute(&mut wb).unwrap().unwrap();
        assert!(wb.sheets[0].pictures.is_empty());
        assert_eq!(wb.sheets[0].formula_of(1, 1), Some(formula.as_str()));
        assert!(wb.cell_images.contains_key(&id));
        assert!((wb.sheets[0].rows.size(1) - 80.0).abs() < 0.01);

        // Undo restores floating pic, clears cell, retires cell_image, restores row height!
        assert!(delta.apply(&mut wb, false).is_some());
        assert_eq!(wb.sheets[0].pictures.len(), 1);
        assert!(wb.sheets[0].get(1, 1).is_none());
        assert!(!wb.cell_images.contains_key(&id));
        assert!(wb.retired_cell_images.contains(&id));
        assert!((wb.sheets[0].rows.size(1) - wb.sheets[0].rows.default_size()).abs() < 0.01);

        // Redo reapplies atomically!
        assert!(delta.apply(&mut wb, true).is_some());
        assert!(wb.sheets[0].pictures.is_empty());
        assert_eq!(wb.sheets[0].formula_of(1, 1), Some(formula.as_str()));
        assert!(wb.cell_images.contains_key(&id));
        assert!(!wb.retired_cell_images.contains(&id));

        // 2. Embedded -> Floating with clear source + retire orphan
        let (rect, off) = fit_picture_to_cell_anchor(&wb.sheets[0], 1, 1, 1, 1, true);
        let pic_back = Picture {
            rect,
            off,
            part: crate::pic_write::memory_part(&png, "png"),
            data: Some(png.clone()),
            ext: "png".into(),
            name: "pic1".into(),
            ..Default::default()
        };
        let intent2 = ImageBatchIntent {
            sheet: 0,
            label: "嵌图转浮图".into(),
            cell_writes: vec![CellWrite::cell(1, 1, Cell::default())],
            added_cell_images: BTreeMap::new(),
            retire_cell_image_ids: vec![id.clone()],
            pictures_after: Some((vec![pic_back], Vec::new())),
            hydrated_before_pictures: None,
            row_heights: Vec::new(),
        };
        let (delta2, _) = intent2.execute(&mut wb).unwrap().unwrap();
        assert_eq!(wb.sheets[0].pictures.len(), 1);
        assert!(wb.sheets[0].get(1, 1).is_none());
        assert!(!wb.cell_images.contains_key(&id));
        assert!(wb.retired_cell_images.contains(&id));

        // Undo Embedded -> Floating restores DISPIMG & wb.cell_images & removes floating pic!
        assert!(delta2.apply(&mut wb, false).is_some());
        assert!(wb.sheets[0].pictures.is_empty());
        assert_eq!(wb.sheets[0].formula_of(1, 1), Some(formula.as_str()));
        assert!(wb.cell_images.contains_key(&id));
        assert!(!wb.retired_cell_images.contains(&id));

        // 2b. True no-op with already-cataloged `added_cell_images` & live `retire_cell_image_ids`
        // must return `Ok(None)` without setting `wb.dirty`.
        wb.dirty = false;
        let noop = ImageBatchIntent {
            sheet: 0,
            label: "无变化批次".into(),
            cell_writes: vec![CellWrite::cell(
                1,
                1,
                Cell {
                    value: Value::text("pic1"),
                    formula: Some(formula.clone().into()),
                },
            )],
            added_cell_images: [(id.clone(), asset.clone())].into_iter().collect(),
            retire_cell_image_ids: vec![id.clone()],
            pictures_after: Some((Vec::new(), Vec::new())),
            hydrated_before_pictures: None,
            row_heights: vec![RowHeightChange {
                row: 1,
                before: None,
                after: Some(80.0),
                before_auto: false,
                after_auto: true,
            }],
        };
        assert!(noop.execute(&mut wb).unwrap().is_none());
        assert!(!wb.dirty);

        // 2c. External pivot region blocks cell writes cleanly with zero mutation.
        let ext_pivot = crate::pivot_parse::external::ExternalPivot::stub_for_test(
            wb.sheets[0].identity,
            "ExtPivot1".into(),
            "xl/pivotTables/pivotTable1.xml".into(),
            (3, 1, 5, 2),
        );
        wb.external_pivots.push(ext_pivot);
        assert!(cell_write_blocked_reason(&wb, 0, 4, 1).is_some());
        assert!(cell_write_blocked_reason(&wb, 0, 6, 1).is_none());
        let blocked_ext = ImageBatchIntent {
            sheet: 0,
            label: "外部透视表拒绝".into(),
            cell_writes: vec![CellWrite::cell(
                4,
                1,
                Cell {
                    value: Value::text("pic1"),
                    formula: Some(formula.clone().into()),
                },
            )],
            added_cell_images: BTreeMap::new(),
            retire_cell_image_ids: Vec::new(),
            pictures_after: None,
            hydrated_before_pictures: None,
            row_heights: Vec::new(),
        };
        assert_eq!(
            blocked_ext.execute(&mut wb).unwrap_err(),
            TxError::WriteBlocked
        );
        assert!(!wb.dirty);
        assert!(wb.sheets[0].get(4, 1).is_none());

        // 3. Protection rejects cleanly with zero mutation
        let mut prot = SheetProtection::new_with_password("");
        prot.sheet = true;
        prot.perms.edit_objects = false;
        wb.sheets[0].protection = Some(prot);
        let blocked = ImageBatchIntent {
            sheet: 0,
            label: "受保护拒绝".into(),
            cell_writes: vec![CellWrite::cell(1, 1, Cell::default())],
            added_cell_images: BTreeMap::new(),
            retire_cell_image_ids: vec![id.clone()],
            pictures_after: Some((Vec::new(), Vec::new())),
            hydrated_before_pictures: None,
            row_heights: Vec::new(),
        };
        assert_eq!(blocked.execute(&mut wb).unwrap_err(), TxError::WriteBlocked);
        assert_eq!(wb.sheets[0].formula_of(1, 1), Some(formula.as_str()));
    }
}
