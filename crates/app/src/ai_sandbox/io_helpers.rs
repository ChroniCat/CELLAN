//! Host-side I/O helpers for CELLAN's subprocess-isolated Python sandbox.
//!
//! All reads from user-authorized input directories go strictly through
//! `fs_guard::ReadOnlyMounts` (`monty_fs::MountTable` capability handles), and
//! all exports go strictly through `fs_guard::CreateOnlyOutputDir`
//! (`create_new(true)` + extension/quota enforcement). No raw host paths are
//! ever accepted from or leaked back to Python scripts.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{BufReader, Cursor};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use sha2::{Digest, Sha256};

use image::ImageFormat;
use serde_json::{Value as JsonValue, json};
use sheetcore::capacity::checked_total;
use sheetcore::model::{Cell, Sheet, Value, Workbook};
use crate::ai_runtime::sheet_ref;
use crate::clipboard::cross_book::{CrossBookPasteSession, CrossBookTargetView};

use super::SandboxCancel;
use super::fs_guard::{CreateOnlyOutputDir, CreatedOutputFile, GuardError, ReadOnlyMounts};
use super::protocol::{HostExcType, MAX_IPC_LINE_BYTES, SandboxProgress};

pub const DEFAULT_READ_TEXT_MAX_BYTES: usize = 1_048_576;
pub const MAX_READ_TEXT_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_TABLE_FILE_BYTES: usize = 32 * 1024 * 1024;
pub const DEFAULT_TABLE_MAX_ROWS: usize = 5_000;
pub const HARD_TABLE_MAX_ROWS: usize = 50_000;
pub const DEFAULT_TABLE_MAX_COLS: usize = 100;
pub const HARD_TABLE_MAX_COLS: usize = 500;
pub const MAX_LIST_FILES_ENTRIES: usize = 5_000;
pub const MAX_IMAGE_FILE_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_IMAGE_DIM: u32 = 16_384;
pub const MAX_IMAGE_PIXELS: u64 = 64_000_000;
pub const DEFAULT_MAX_DIM_PX: u32 = 1200;
pub const MIN_MAX_DIM_PX: u32 = 16;
pub const HARD_MAX_DIM_PX: u32 = 4096;
pub const MAX_XLSX_EXPORT_SHEETS: usize = 100;
pub const MAX_XLSX_EXPORT_CELLS: usize = 200_000;
pub const MAX_FILTERED_EXPORT_ROWS: usize = 100_000;
pub const MAX_FILTERED_HEADER_ROWS: u32 = 10_000;
pub(crate) const EMU_PER_PX: f64 = 9525.0;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Computes OOXML-compliant non-negative EMU offsets `[dx1, dy1, dx2, dy2]` for
/// a single-cell `twoCellAnchor` (`rect = (r, c, r, c)`) so an image of size
/// `(img_w, img_h)` is proportionally scaled to fit inside a cell of size
/// `(cell_w_px, cell_h_px)` with subtle padding and centered H/V without distortion.
pub(crate) fn compute_contain_picture_off(
    cell_w_px: f32,
    cell_h_px: f32,
    img_w: u32,
    img_h: u32,
) -> [i64; 4] {
    let cw = if cell_w_px.is_finite() && cell_w_px > 0.0 {
        f64::from(cell_w_px)
    } else {
        f64::from(sheetcore::layout::DEFAULT_COL_W)
    };
    let ch = if cell_h_px.is_finite() && cell_h_px > 0.0 {
        f64::from(cell_h_px)
    } else {
        f64::from(sheetcore::layout::DEFAULT_ROW_H)
    };
    let pad_x = if cw >= 12.0 {
        2.0
    } else if cw >= 4.0 {
        1.0
    } else {
        0.0
    };
    let pad_y = if ch >= 12.0 {
        2.0
    } else if ch >= 4.0 {
        1.0
    } else {
        0.0
    };
    let avail_w = (cw - 2.0 * pad_x).max(1.0);
    let avail_h = (ch - 2.0 * pad_y).max(1.0);
    let iw = f64::from(img_w.max(1));
    let ih = f64::from(img_h.max(1));
    let scale = (avail_w / iw).min(avail_h / ih);
    let draw_w = (iw * scale).min(avail_w).max(1.0);
    let draw_h = (ih * scale).min(avail_h).max(1.0);
    let left_px = ((cw - draw_w) * 0.5).max(0.0);
    let top_px = ((ch - draw_h) * 0.5).max(0.0);
    let right_px = (left_px + draw_w).min(cw);
    let bottom_px = (top_px + draw_h).min(ch);

    let cell_w_emu = (cw * EMU_PER_PX).round().max(2.0) as i64;
    let cell_h_emu = (ch * EMU_PER_PX).round().max(2.0) as i64;
    let dx1 = (left_px * EMU_PER_PX)
        .round()
        .clamp(0.0, (cell_w_emu - 1) as f64) as i64;
    let dy1 = (top_px * EMU_PER_PX)
        .round()
        .clamp(0.0, (cell_h_emu - 1) as f64) as i64;
    let dx2 = (right_px * EMU_PER_PX)
        .round()
        .clamp((dx1 + 1) as f64, cell_w_emu as f64) as i64;
    let dy2 = (bottom_px * EMU_PER_PX)
        .round()
        .clamp((dy1 + 1) as f64, cell_h_emu as f64) as i64;
    [dx1, dy1, dx2, dy2]
}

/// Decoded and optionally downscaled/transcoded image ready for OOXML insertion.
#[derive(Clone, Debug)]
pub struct PreparedImage {
    pub bytes: Arc<Vec<u8>>,
    /// Normalized OOXML drawing extension: `"png"`, `"jpeg"`, `"gif"`, or `"bmp"`.
    pub ext: String,
    pub orig_width: u32,
    pub orig_height: u32,
    pub stored_width: u32,
    pub stored_height: u32,
}

/// RAII temporary file inside a private owner-only `sheetcore::xlsx::private_workbook_dir()`
/// (automatically isolated under `TestEnv` in tests, protected with owner-only ACLs, removed on
/// drop, and swept by `cleanup_stale_workbook_temp_dirs()` after abnormal exit).
struct TempFileGuard {
    path: PathBuf,
    _dir: sheetcore::xlsx::PrivateWorkbookDir,
}

impl TempFileGuard {
    fn reserve(ext: &str) -> Result<Self, GuardError> {
        let dir = sheetcore::xlsx::private_workbook_dir().map_err(|e| {
            guard_err(
                HostExcType::OSError,
                format!("failed to create private scratch dir: {e}"),
            )
        })?;
        let safe_ext: String = ext
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .take(12)
            .collect();
        let ext = if safe_ext.is_empty() {
            "tmp"
        } else {
            safe_ext.as_str()
        };
        for _ in 0..32 {
            let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = dir.path().join(format!("cellan-sbx-{seq}.{ext}"));
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(_) => return Ok(Self { path, _dir: dir }),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(guard_err(
                        HostExcType::OSError,
                        format!("failed to create scratch file: {}", e.kind()),
                    ));
                }
            }
        }
        Err(guard_err(
            HostExcType::OSError,
            "failed to allocate unique scratch file",
        ))
    }

    fn create_with_bytes(ext: &str, bytes: &[u8]) -> Result<Self, GuardError> {
        let guard = Self::reserve(ext)?;
        std::fs::write(&guard.path, bytes).map_err(|e| {
            guard_err(
                HostExcType::OSError,
                format!("failed to populate scratch file: {}", e.kind()),
            )
        })?;
        Ok(guard)
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn sanitize(&self, msg: &str, replacement: &str) -> String {
        let full = self.path.to_string_lossy();
        let mut out = msg.replace(full.as_ref(), replacement);
        if let Some(parent) = self.path.parent() {
            let p = parent.to_string_lossy();
            if !p.is_empty() {
                out = out.replace(p.as_ref(), "<scratch>");
            }
            if let Some(grandparent) = parent.parent() {
                let gp = grandparent.to_string_lossy();
                if !gp.is_empty() {
                    out = out.replace(gp.as_ref(), "<scratch>");
                }
            }
        }
        if let Some(fname) = self.path.file_name() {
            let f = fname.to_string_lossy();
            if !f.is_empty() {
                out = out.replace(f.as_ref(), replacement);
            }
        }
        out
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

pub(crate) fn guard_err(exc_type: HostExcType, message: impl Into<String>) -> GuardError {
    GuardError {
        exc_type,
        message: message.into(),
    }
}

#[inline]
fn touch_progress(progress: Option<&SandboxProgress>) {
    if let Some(p) = progress {
        p.touch_activity();
    }
}

#[inline]
fn is_cancelled(cancel: Option<&SandboxCancel>) -> bool {
    cancel.is_some_and(SandboxCancel::is_cancelled)
}

fn cancelled_guard_error() -> GuardError {
    guard_err(HostExcType::RuntimeError, "operation cancelled")
}

/// Convert a spreadsheet `Value` into an exact JSON representation.
pub(crate) fn cell_value_to_json(val: &Value) -> JsonValue {
    match val {
        Value::Empty => JsonValue::Null,
        Value::Bool(b) => JsonValue::Bool(*b),
        Value::Number(n) => {
            if !n.is_finite() {
                JsonValue::String("#NUM!".into())
            } else if n.fract() == 0.0
                && *n >= -(1i64 << 53) as f64
                && *n <= (1i64 << 53) as f64
            {
                json!(*n as i64)
            } else {
                json!(*n)
            }
        }
        Value::Text(s) => JsonValue::String(s.to_string()),
        Value::Error(e) => JsonValue::String(e.text().to_owned()),
    }
}

/// Preserve integer IDs before any lossy f64 conversion. Compare in i128
/// so a rounded positive maximum cannot pass via saturating casts.
pub(crate) fn integer_loses_precision(n: &serde_json::Number) -> bool {
    n.as_i64()
        .map(i128::from)
        .or_else(|| n.as_u64().map(i128::from))
        .is_some_and(|i| (i as f64) as i128 != i)
}

/// Convert a JSON value into a spreadsheet `Value` (preserving strings literally).
pub(crate) fn json_to_cell_value(v: &JsonValue) -> Value {
    match v {
        JsonValue::Null => Value::Empty,
        JsonValue::Bool(b) => Value::Bool(*b),
        JsonValue::Number(n) if integer_loses_precision(n) => Value::Text(n.to_string().into()),
        JsonValue::Number(n) => n
            .as_f64()
            .filter(|x| x.is_finite())
            .map(Value::Number)
            .unwrap_or_else(|| Value::Text(n.to_string().into())),
        JsonValue::String(s) => {
            if s.is_empty() {
                Value::Empty
            } else {
                Value::Text(s.as_str().into())
            }
        }
        other => Value::Text(other.to_string().into()),
    }
}

/// Parse `#RRGGBB` or `RRGGBB` hex color string.
pub(crate) fn parse_hex_rgb(s: &str) -> Option<[u8; 3]> {
    let hex = s.trim().trim_start_matches('#');
    if hex.len() != 6 || !hex.is_ascii() {
        return None;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
    Some([r, g, b])
}

/// Parse a 1-based column index or column letters (`"A"`, `"B"`, `"AA"`, ...) into 0-based col.
pub(crate) fn parse_col_0based(v: &JsonValue) -> Result<u32, String> {
    if let Some(n) = v.as_i64() {
        if (1..=16_384).contains(&n) {
            return Ok((n - 1) as u32);
        }
        return Err(format!("column index out of range 1..=16384: {n}"));
    }
    if let Some(s) = v.as_str() {
        let trimmed = s.trim();
        if let Ok(n) = trimmed.parse::<i64>() {
            if (1..=16_384).contains(&n) {
                return Ok((n - 1) as u32);
            }
            return Err(format!("column index out of range 1..=16384: {n}"));
        }
        if (1..=3).contains(&trimmed.len()) && trimmed.bytes().all(|b| b.is_ascii_alphabetic()) {
            let mut c = 0u32;
            for b in trimmed.bytes() {
                c = c * 26 + u32::from(b.to_ascii_uppercase() - b'A' + 1);
            }
            if (1..=16_384).contains(&c) {
                return Ok(c - 1);
            }
        }
        return Err(format!("invalid column reference: '{trimmed}'"));
    }
    Err("column must be a 1-based integer or column letters (e.g. 1 or 'A')".into())
}

/// Parse a single A1 cell address (e.g. `"B2"`, `"$C$10"`) into 0-based `(row, col)`.
pub(crate) fn parse_a1_checked(addr: &str) -> Option<(u32, u32)> {
    let trimmed = addr.trim();
    let no_col_abs = trimmed.strip_prefix('$').unwrap_or(trimmed);
    let letters = no_col_abs
        .bytes()
        .take_while(u8::is_ascii_alphabetic)
        .count();
    if !(1..=3).contains(&letters) {
        return None;
    }
    let digits = no_col_abs[letters..]
        .strip_prefix('$')
        .unwrap_or(&no_col_abs[letters..]);
    if digits.is_empty() || digits.len() > 7 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    crate::parse_a1_ref(trimmed).filter(|&(r, c)| r < 1_048_576 && c < 16_384)
}

fn virtual_ext_lower(virtual_path: &str) -> String {
    let fname = virtual_path
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(virtual_path);
    fname
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .unwrap_or_default()
}

fn virtual_stem(virtual_path: &str) -> String {
    let fname = virtual_path
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(virtual_path);
    match fname.rsplit_once('.') {
        Some((stem, _)) if !stem.is_empty() => stem.to_owned(),
        _ => {
            if fname.is_empty() {
                "Sheet1".to_owned()
            } else {
                fname.to_owned()
            }
        }
    }
}

fn format_name(fmt: ImageFormat) -> Option<&'static str> {
    match fmt {
        ImageFormat::Png => Some("png"),
        ImageFormat::Jpeg => Some("jpeg"),
        ImageFormat::Gif => Some("gif"),
        ImageFormat::Bmp => Some("bmp"),
        ImageFormat::WebP => Some("webp"),
        ImageFormat::Tiff => Some("tiff"),
        ImageFormat::Ico => Some("ico"),
        _ => None,
    }
}

fn parse_target_image_format(ext: &str) -> Option<(ImageFormat, &'static str)> {
    match ext.trim().trim_start_matches('.').to_ascii_lowercase().as_str() {
        "png" => Some((ImageFormat::Png, "png")),
        "jpg" | "jpeg" => Some((ImageFormat::Jpeg, "jpeg")),
        "gif" => Some((ImageFormat::Gif, "gif")),
        "bmp" => Some((ImageFormat::Bmp, "bmp")),
        "webp" => Some((ImageFormat::WebP, "webp")),
        _ => None,
    }
}

// =========================================================================
// Read-Only Mount Helpers
// =========================================================================

/// Preserve the original list_files entry schema for both APIs.
pub(super) fn file_entries_json(entries: Vec<super::fs_guard::VirtualFileEntry>) -> JsonValue {
    let out: Vec<JsonValue> = entries
        .into_iter()
        .map(|e| {
            json!({
                "path": e.path,
                "name": e.name,
                "stem": e.stem,
                "ext": e.ext,
                "size": e.size,
                "mtime": (e.mtime_ms as f64) / 1000.0,
                "is_dir": e.is_dir,
            })
        })
        .collect();
    JsonValue::Array(out)
}

/// Read text from a read-only mounted file with automatic UTF-8 / UTF-16 / GB18030(GBK) decoding.
#[allow(dead_code)]
pub fn read_text_str(
    mounts: &mut ReadOnlyMounts,
    virtual_path: &str,
    max_bytes: usize,
) -> Result<String, GuardError> {
    read_text_str_with_progress(mounts, virtual_path, max_bytes, None, None)
}

/// Same as [`read_text_str`], emitting activity heartbeats and checking cancellation.
pub fn read_text_str_with_progress(
    mounts: &mut ReadOnlyMounts,
    virtual_path: &str,
    max_bytes: usize,
    progress: Option<&SandboxProgress>,
    cancel: Option<&SandboxCancel>,
) -> Result<String, GuardError> {
    if is_cancelled(cancel) {
        return Err(cancelled_guard_error());
    }
    touch_progress(progress);
    if max_bytes == 0 || max_bytes > MAX_READ_TEXT_BYTES {
        return Err(guard_err(
            HostExcType::ValueError,
            format!("max_bytes must be between 1 and {MAX_READ_TEXT_BYTES}"),
        ));
    }
    let bytes = mounts.read_bytes(virtual_path, max_bytes)?;
    if is_cancelled(cancel) {
        return Err(cancelled_guard_error());
    }
    touch_progress(progress);
    let (cow, _enc, _had_errors) = sheetcore::csv::decode_cow(&bytes, None);
    touch_progress(progress);
    Ok(cow.into_owned())
}

/// Read an `.xlsx`, `.xls`, `.xlsm`, `.xlsb`, `.ods`, `.csv`, or `.tsv` file from a read-only mount.
#[allow(dead_code)]
pub fn read_table_json(
    mounts: &mut ReadOnlyMounts,
    virtual_path: &str,
    sheet: Option<&str>,
    max_rows: usize,
    max_cols: usize,
) -> Result<JsonValue, GuardError> {
    read_table_json_with_progress(mounts, virtual_path, sheet, max_rows, max_cols, None, None)
}

/// Same as [`read_table_json`], emitting activity heartbeats around file loading and
/// row extraction while respecting `cancel`.
#[allow(clippy::too_many_arguments)]
pub fn read_table_json_with_progress(
    mounts: &mut ReadOnlyMounts,
    virtual_path: &str,
    sheet: Option<&str>,
    max_rows: usize,
    max_cols: usize,
    progress: Option<&SandboxProgress>,
    cancel: Option<&SandboxCancel>,
) -> Result<JsonValue, GuardError> {
    read_table_impl(mounts, virtual_path, sheet, max_rows, max_cols, progress, cancel, false, None)
}

pub(super) const TABLE_WORKBOOK_CACHE_CAP: usize = 2;

/// Small LRU cache of parsed read-only attachment workbooks keyed by content
/// fingerprint (`[u8; 32]`), eliminating repeated temp-file writes and full
/// OOXML ZIP/XML parsing when scripts read multiple sheets from one workbook.
#[derive(Default)]
pub(super) struct TableWorkbookCache {
    entries: VecDeque<([u8; 32], Arc<Workbook>)>,
    #[cfg(test)]
    pub(super) hits: usize,
}

impl TableWorkbookCache {
    pub(super) fn get(&mut self, key: &[u8; 32]) -> Option<Arc<Workbook>> {
        let idx = self.entries.iter().position(|(k, _)| k == key)?;
        let entry = self.entries.remove(idx)?;
        let wb = Arc::clone(&entry.1);
        self.entries.push_back(entry);
        #[cfg(test)]
        {
            self.hits += 1;
        }
        Some(wb)
    }

    pub(super) fn insert(&mut self, key: [u8; 32], wb: Arc<Workbook>) {
        if let Some(idx) = self.entries.iter().position(|(k, _)| k == &key) {
            self.entries.remove(idx);
        }
        while self.entries.len() >= TABLE_WORKBOOK_CACHE_CAP {
            self.entries.pop_front();
        }
        self.entries.push_back((key, wb));
    }
}

/// Zero-based offsets from the original preview origin. Keep the same max_rows
/// and max_cols while paging (the historical preview may skip a large blank prefix).
#[derive(Clone, Copy, Default, serde::Serialize)]
pub(super) struct TablePage {
    pub(super) offset: usize,
    pub(super) col_offset: usize,
}

impl TablePage {
    #[allow(clippy::too_many_arguments)]
    fn workbook_rows(
        self,
        sh: &Sheet,
        start: (u32, u32),
        extent: (usize, usize),
        limits: (usize, usize),
        mut budget: PreviewBudget,
        progress: Option<&SandboxProgress>,
        cancel: Option<&SandboxCancel>,
    ) -> Result<Vec<JsonValue>, GuardError> {
        let height = extent.0.saturating_sub(self.offset).min(limits.0);
        let width = extent.1.saturating_sub(self.col_offset).min(limits.1);
        if height == 0 || width == 0 {
            return Ok(Vec::new());
        }
        let mut rows = Vec::new();
        'page: for dr in 0..height {
            if dr.is_multiple_of(256) {
                if is_cancelled(cancel) {
                    return Err(cancelled_guard_error());
                }
                touch_progress(progress);
            }
            if !budget.row(width, rows.is_empty()) {
                break;
            }
            let r = start.0 + (self.offset + dr) as u32;
            let mut row = Vec::with_capacity(width);
            for dc in 0..width {
                let c = start.1 + (self.col_offset + dc) as u32;
                let cell = sh.get(r, c);
                let value = cell.as_ref().map_or(&Value::Empty, |cell| &cell.value);
                let Some(item) = budget.cell(value) else { break 'page };
                row.push(item);
            }
            rows.push(JsonValue::Array(row));
        }
        if rows.is_empty() {
            return Err(PreviewBudget::row_error(self.offset));
        }
        Ok(rows)
    }

    fn finish(
        self,
        result: &mut JsonValue,
        origin: (u32, u32),
        total_rows: usize,
        total_cols: usize,
        width: usize,
        returned: usize,
    ) {
        let row = self.offset.min(total_rows);
        let col = self.col_offset.min(total_cols);
        let end = row + returned;
        let right = col + width.min(total_cols - col);
        result["offset"] = json!(self.offset);
        result["col_offset"] = json!(self.col_offset);
        result["start_row"] = json!(origin.0 as usize + row);
        result["start_col"] = json!(origin.1 as usize + col);
        result["next_offset"] = json!((returned > 0 && end < total_rows).then_some(end));
        result["next_col_offset"] = json!((returned > 0 && right < total_cols).then_some(right));
        // A later page on its own is also a partial preview.
        let partial = returned < total_rows || col > 0 || right < total_cols;
        result["truncated"] = json!(partial);
        if partial {
            result["warning"] = json!(concat!(
                "仅返回部分数据。保持 max_rows、max_cols 不变，按 next_offset 续读当前列段。",
                "当前列段读完后，用 offset=0、col_offset=next_col_offset 读下一段。空值表示该方向已读完。"
            ));
        }
    }
}

// Bound both the live array slots (not a peak RSS estimate) and the escaped
// wire bytes. The reserve covers the frame prefix, HostReply with a u64 ID,
// fixed warning/keys, numeric counters/cursors, outer brackets and newline. The
// unbounded sheet names and cell values are charged separately using serde.
const TABLE_FRAME_RESERVE: usize = 1024;

#[derive(Clone, Copy)]
struct PreviewBudget {
    wire: usize,
    slots: usize,
}

impl std::io::Write for PreviewBudget {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if !self.bytes(buf.len()) {
            return Err(std::io::ErrorKind::WriteZero.into());
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl PreviewBudget {
    fn new(sheet: &str, names: &[&str]) -> Result<Self, GuardError> {
        let mut out = Self {
            wire: MAX_IPC_LINE_BYTES - TABLE_FRAME_RESERVE,
            slots: MAX_IPC_LINE_BYTES / std::mem::size_of::<JsonValue>(),
        };
        if names.len() >= out.slots || !out.json(sheet) || !out.json(names) {
            return Err(guard_err(HostExcType::ValueError, "read_table 工作表目录超出单页大小，请拆分附件"));
        }
        out.slots -= names.len();
        Ok(out)
    }

    fn json<T: serde::Serialize + ?Sized>(&mut self, value: &T) -> bool {
        serde_json::to_writer(self, value).is_ok()
    }

    fn bytes(&mut self, n: usize) -> bool {
        let Some(left) = self.wire.checked_sub(n) else { return false };
        self.wire = left;
        true
    }

    fn row(&mut self, width: usize, first: bool) -> bool {
        // One slot for the row itself; brackets, field commas and inter-row comma.
        let Some(cost) = checked_total(1, width, 1, self.slots) else { return false };
        self.slots -= cost;
        self.bytes(2 + width.saturating_sub(1) + usize::from(!first))
    }

    fn cell(&mut self, value: &Value) -> Option<JsonValue> {
        match value {
            Value::Empty => self.bytes(4).then_some(JsonValue::Null),
            Value::Text(text) => self.json(text.as_ref()).then(|| cell_value_to_json(value)),
            _ => {
                let item = cell_value_to_json(value);
                self.json(&item).then_some(item)
            }
        }
    }

    fn row_error(offset: usize) -> GuardError {
        guard_err(HostExcType::ValueError, format!(
            "read_table 在 offset={offset} 处一整行超出单页大小。请减小 max_cols、按 col_offset 分列读取，单格过大请拆分附件"
        ))
    }
}

enum CsvBoundedErr {
    Syntax,
    Cancelled,
    TooWide,
}

// Count logical CSV records even after the page fills. Empty records take a
// row just as in sheetcore::csv::bounded_records, but quoted newlines do not.
struct CsvPage {
    budget: PreviewBudget,
    rows: Vec<JsonValue>,
    row: Vec<JsonValue>,
    field: String,
    full: bool,
}

impl CsvPage {
    fn stop(&mut self) {
        self.full = true;
        self.row = Vec::new();
        self.field = String::new();
    }

    fn push(&mut self, ch: char) {
        // Charge serde_json's compact UTF-8 string encoding as the parser
        // consumes characters. A single overlong field need not be retained.
        let bytes = match ch {
            '"' | '\\' | '\n' | '\r' | '\t' | '\x08' | '\x0c' => 2,
            '\0'..='\x1f' => 6,
            _ => ch.len_utf8(),
        };
        if self.row.len() + 1 < self.budget.slots && self.budget.bytes(bytes) {
            self.field.push(ch);
        } else {
            self.stop();
        }
    }

    fn finish_field(&mut self) {
        if self.row.len() + 1 < self.budget.slots && self.budget.bytes(2) {
            self.row.push(JsonValue::String(std::mem::take(&mut self.field)));
        } else {
            self.stop();
        }
    }

    fn finish_row(&mut self) {
        if !self.full && self.budget.row(self.row.len(), self.rows.is_empty()) {
            self.rows.push(JsonValue::Array(std::mem::take(&mut self.row)));
        } else {
            self.stop();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn scan_csv_bounded(
    text: &str,
    delim: char,
    max_rows: usize,
    max_cols: usize,
    page: TablePage,
    budget: PreviewBudget,
    strict: bool,
    progress: Option<&SandboxProgress>,
    cancel: Option<&SandboxCancel>,
) -> Result<(Vec<JsonValue>, usize, usize), CsvBoundedErr> {
    let mut out = CsvPage {
        budget,
        rows: Vec::new(),
        row: Vec::new(),
        field: String::new(),
        full: false,
    };
    let row_range = page.offset..page.offset.saturating_add(max_rows);
    let col_range = page.col_offset..page.col_offset.saturating_add(max_cols);
    let mut field_nonempty = false;
    let mut cur_cols = 0usize;
    let mut in_quotes = false;
    let mut quoted_field = false;
    let mut closed = false;
    let mut total_rows = 0usize;
    let mut total_cols = 0usize;
    let mut chars = text.chars().peekable();
    let mut ticks = 0usize;

    let finish_row = |out: &mut CsvPage, col: usize, total_rows: &mut usize, total_cols: &mut usize| {
        if !out.full && row_range.contains(total_rows) {
            if col_range.contains(&col) {
                out.finish_field();
            }
            out.finish_row();
        }
        *total_rows += 1;
        *total_cols = (*total_cols).max(col + 1);
    };

    while let Some(ch) = chars.next() {
        if ticks.is_multiple_of(8192) {
            if is_cancelled(cancel) {
                return Err(CsvBoundedErr::Cancelled);
            }
            touch_progress(progress);
        }
        ticks += 1;

        let capture = !out.full && row_range.contains(&total_rows) && col_range.contains(&cur_cols);
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    if capture {
                        out.push('"');
                    }
                    field_nonempty = true;
                    chars.next();
                } else {
                    in_quotes = false;
                    closed = true;
                }
            } else {
                if capture {
                    out.push(ch);
                }
                field_nonempty = true;
            }
            continue;
        }
        if strict && closed && ch != delim && ch != '\r' && ch != '\n' {
            return Err(CsvBoundedErr::Syntax);
        }
        match ch {
            '"' if !field_nonempty && (!strict || !quoted_field) => {
                in_quotes = true;
                quoted_field = true;
            }
            '"' if strict && quoted_field => {
                return Err(CsvBoundedErr::Syntax);
            }
            c if c == delim => {
                if capture {
                    out.finish_field();
                }
                cur_cols += 1;
                field_nonempty = false;
                quoted_field = false;
                closed = false;
            }
            '\r' => {}
            '\n' => {
                finish_row(&mut out, cur_cols, &mut total_rows, &mut total_cols);
                field_nonempty = false;
                cur_cols = 0;
                quoted_field = false;
                closed = false;
            }
            c => {
                if capture {
                    out.push(c);
                }
                field_nonempty = true;
            }
        }
    }
    if is_cancelled(cancel) {
        return Err(CsvBoundedErr::Cancelled);
    }
    if strict && in_quotes {
        return Err(CsvBoundedErr::Syntax);
    }
    if field_nonempty || quoted_field || cur_cols > 0 {
        finish_row(&mut out, cur_cols, &mut total_rows, &mut total_cols);
    }
    touch_progress(progress);
    if out.full && out.rows.is_empty() {
        return Err(CsvBoundedErr::TooWide);
    }
    if page.col_offset >= total_cols {
        out.rows.clear();
    }
    Ok((out.rows, total_rows, total_cols))
}

#[allow(clippy::too_many_arguments)]
fn parse_csv_bounded(
    text: &str,
    delim: char,
    max_rows: usize,
    max_cols: usize,
    page: TablePage,
    budget: PreviewBudget,
    progress: Option<&SandboxProgress>,
    cancel: Option<&SandboxCancel>,
) -> Result<(Vec<JsonValue>, usize, usize), GuardError> {
    let scan = |strict| scan_csv_bounded(text, delim, max_rows, max_cols, page, budget, strict, progress, cancel);
    let result = match scan(true) {
        Err(CsvBoundedErr::Syntax) => scan(false),
        other => other,
    };
    result.map_err(|err| match err {
        CsvBoundedErr::Cancelled => cancelled_guard_error(),
        CsvBoundedErr::TooWide => PreviewBudget::row_error(page.offset),
        CsvBoundedErr::Syntax => unreachable!("lenient CSV scan never returns syntax error"),
    })
}

// The optional snapshot was read from the current authorized mount. Always
// decode the very bytes that were fingerprinted, avoiding a second open and
// an identity/content race when a file is replaced between calls.
#[allow(clippy::too_many_arguments)]
pub(super) fn read_table_impl(
    mounts: &mut ReadOnlyMounts,
    virtual_path: &str,
    sheet: Option<&str>,
    max_rows: usize,
    max_cols: usize,
    progress: Option<&SandboxProgress>,
    cancel: Option<&SandboxCancel>,
    analysis: bool,
    snapshot: Option<&[u8]>,
) -> Result<JsonValue, GuardError> {
    read_table_impl_cached(
        mounts,
        virtual_path,
        sheet,
        max_rows,
        max_cols,
        progress,
        cancel,
        (!analysis).then(TablePage::default),
        snapshot,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn read_table_impl_cached(
    mounts: &mut ReadOnlyMounts,
    virtual_path: &str,
    sheet: Option<&str>,
    max_rows: usize,
    max_cols: usize,
    progress: Option<&SandboxProgress>,
    cancel: Option<&SandboxCancel>,
    page: Option<TablePage>,
    snapshot: Option<&[u8]>,
    mut wb_cache: Option<(&mut TableWorkbookCache, [u8; 32])>,
) -> Result<JsonValue, GuardError> {
    let analysis = page.is_none();
    let check_size = |rows: usize, cols: usize| {
        if analysis && (rows > max_rows || cols > max_cols || rows.saturating_mul(cols) > 500_000) {
            return Err(guard_err(HostExcType::ValueError,
                "附件超出分析范围（最多 50000 行、500 列、50 万格），请按业务分区，不能用截断样本对账"));
        }
        Ok(())
    };
    if is_cancelled(cancel) {
        return Err(cancelled_guard_error());
    }
    touch_progress(progress);
    if max_rows == 0 || max_rows > HARD_TABLE_MAX_ROWS {
        return Err(guard_err(
            HostExcType::ValueError,
            format!("max_rows must be between 1 and {HARD_TABLE_MAX_ROWS}"),
        ));
    }
    if max_cols == 0 || max_cols > HARD_TABLE_MAX_COLS {
        return Err(guard_err(
            HostExcType::ValueError,
            format!("max_cols must be between 1 and {HARD_TABLE_MAX_COLS}"),
        ));
    }

    let ext = virtual_ext_lower(virtual_path);
    let mut load = || match snapshot {
        Some(bytes) => Ok(std::borrow::Cow::Borrowed(bytes)),
        None => mounts.read_bytes(virtual_path, MAX_TABLE_FILE_BYTES).map(std::borrow::Cow::Owned),
    };
    match ext.as_str() {
        "csv" | "tsv" | "txt" => {
            let bytes = load()?;
            if is_cancelled(cancel) {
                return Err(cancelled_guard_error());
            }
            touch_progress(progress);
            let (text, _enc, _bad) = sheetcore::csv::decode_cow(&bytes, None);
            let delim = if ext == "tsv" {
                '\t'
            } else {
                sheetcore::csv::sniff(&text)
            };
            let stem = virtual_stem(virtual_path);
            let (rows, total_rows, total_cols) = if let Some(page) = page {
                let budget = PreviewBudget::new(&stem, &[&stem])?;
                parse_csv_bounded(&text, delim, max_rows, max_cols, page, budget, progress, cancel)?
            } else {
                if _bad {
                    return Err(guard_err(HostExcType::ValueError, "文本编码有误，请核对来源文件"));
                }
                let parsed = sheetcore::csv::bounded_records(&text, delim, max_rows, max_cols, 500_000, || {
                    touch_progress(progress);
                    !is_cancelled(cancel)
                }).map_err(|e| guard_err(HostExcType::ValueError, e))?;
                if is_cancelled(cancel) {
                    return Err(cancelled_guard_error());
                }
                touch_progress(progress);
                let total_rows = parsed.len();
                let total_cols = parsed.iter().map(Vec::len).max().unwrap_or(0);
                check_size(total_rows, total_cols)?;
                let mut rows = Vec::with_capacity(total_rows.min(max_rows));
                for (idx, r) in parsed.into_iter().take(max_rows).enumerate() {
                    if idx.is_multiple_of(256) {
                        if is_cancelled(cancel) {
                            return Err(cancelled_guard_error());
                        }
                        touch_progress(progress);
                    }
                    rows.push(JsonValue::Array(
                        r.into_iter()
                            .take(max_cols)
                            .map(JsonValue::String)
                            .collect(),
                    ));
                }
                (rows, total_rows, total_cols)
            };
            touch_progress(progress);
            let mut output = json!({
                "sheet": stem,
                "sheets": [stem],
                "total_rows": total_rows,
                "total_cols": total_cols,
                "truncated": false,
            });
            if let Some(page) = page {
                page.finish(&mut output, (1, 1), total_rows, total_cols, max_cols, rows.len());
            }
            output["rows"] = JsonValue::Array(rows);
            Ok(output)
        }
        "xlsx" | "xls" | "xlsm" | "xlsb" | "ods" => {
            let cached_wb = wb_cache
                .as_mut()
                .and_then(|(cache, key)| cache.get(key));
            let wb: Arc<Workbook> = if let Some(wb) = cached_wb {
                touch_progress(progress);
                wb
            } else {
                let bytes = load()?;
                if is_cancelled(cancel) {
                    return Err(cancelled_guard_error());
                }
                touch_progress(progress);
                let tmp = TempFileGuard::create_with_bytes(&ext, &bytes)?;
                touch_progress(progress);
                let loaded = sheetcore::xlsx::load(tmp.path()).map_err(|e| {
                    let clean = tmp.sanitize(&mounts.sanitize_error(&e.to_string()), virtual_path);
                    guard_err(
                        HostExcType::ValueError,
                        format!("failed to read workbook '{virtual_path}': {clean}"),
                    )
                })?;
                if is_cancelled(cancel) {
                    return Err(cancelled_guard_error());
                }
                touch_progress(progress);
                let arc = Arc::new(loaded);
                if let Some((cache, key)) = wb_cache.as_mut() {
                    cache.insert(*key, Arc::clone(&arc));
                }
                arc
            };
            if analysis && wb.load_incomplete {
                return Err(guard_err(HostExcType::ValueError, "附件工作簿未完整加载，不能核对"));
            }
            let sheet_names: Vec<&str> = wb.sheets.iter().map(|s| s.name.as_str()).collect();
            if wb.sheets.is_empty() {
                return Err(guard_err(
                    HostExcType::ValueError,
                    format!("workbook '{virtual_path}' contains no sheets"),
                ));
            }
            let target_idx = match sheet_ref::given(sheet) {
                None => 0,
                Some(wanted) => sheet_ref::find(sheet_names.iter().copied(), wanted)
                    .ok_or_else(|| {
                        guard_err(
                            HostExcType::ValueError,
                            format!(
                                "sheet '{wanted}' not found in '{virtual_path}'; available: {}",
                                sheet_names.join(", ")
                            ),
                        )
                    })?,
            };
            let sh = &wb.sheets[target_idx];
            let mut origin = (1, 1);
            let mut formulas = Vec::new();
            let budget = page.map(|_| PreviewBudget::new(&sh.name, &sheet_names)).transpose()?;
            let (rows, total_rows, total_cols) = match sh.used_bounds() {
                None => (Vec::new(), 0usize, 0usize),
                Some((r1, c1, r2, c2)) => {
                    let start_r = if !analysis && (r1 as usize) < max_rows { 0 } else { r1 };
                    let start_c = if !analysis && (c1 as usize) < max_cols { 0 } else { c1 };
                    let total_rows = (r2 - start_r + 1) as usize;
                    let total_cols = (c2 - start_c + 1) as usize;
                    check_size(total_rows, total_cols)?;
                    origin = (start_r + 1, start_c + 1);
                    let rows = if let (Some(page), Some(budget)) = (page, budget) {
                        page.workbook_rows(
                            sh, (start_r, start_c), (total_rows, total_cols),
                            (max_rows, max_cols), budget, progress, cancel,
                        )?
                    } else {
                        let mut rows = Vec::with_capacity(total_rows);
                        for dr in 0..total_rows {
                            if dr.is_multiple_of(256) {
                                if is_cancelled(cancel) {
                                    return Err(cancelled_guard_error());
                                }
                                touch_progress(progress);
                            }
                            let r = start_r + dr as u32;
                            let mut row = Vec::with_capacity(total_cols);
                            for dc in 0..total_cols {
                                let cell = sh.get(r, start_c + dc as u32);
                                if cell.as_ref().is_some_and(|c| c.formula.is_some()) {
                                    formulas.push((dr, dc));
                                }
                                let val = cell.map(|cell| cell_value_to_json(&cell.value))
                                    .unwrap_or(JsonValue::Null);
                                row.push(val);
                            }
                            rows.push(JsonValue::Array(row));
                        }
                        rows
                    };
                    (rows, total_rows, total_cols)
                }
            };
            touch_progress(progress);
            let mut output = json!({
                "sheet": sh.name,
                "sheets": sheet_names,
                "total_rows": total_rows,
                "total_cols": total_cols,
                "truncated": false,
            });
            if let Some(page) = page {
                page.finish(&mut output, origin, total_rows, total_cols, max_cols, rows.len());
            } else {
                output["start_row"] = json!(origin.0);
                output["start_col"] = json!(origin.1);
                output["cached_formulas"] = json!(formulas);
            }
            output["rows"] = JsonValue::Array(rows);
            Ok(output)
        }
        other => Err(guard_err(
            HostExcType::ValueError,
            format!(
                "unsupported table format '.{other}' for '{virtual_path}'; expected xlsx/xls/xlsm/xlsb/ods/csv/tsv"
            ),
        )),
    }
}

/// Inspect image header metadata (`width`, `height`, `format`, `size`) without full file read or pixel decode.
#[allow(dead_code)]
pub fn image_info_json(
    mounts: &mut ReadOnlyMounts,
    virtual_path: &str,
) -> Result<JsonValue, GuardError> {
    image_info_json_with_progress(mounts, virtual_path, None, None)
}

/// Same as [`image_info_json`], streaming only header bytes via `open_confined_file`
/// and emitting activity heartbeats while respecting `cancel`.
pub fn image_info_json_with_progress(
    mounts: &mut ReadOnlyMounts,
    virtual_path: &str,
    progress: Option<&SandboxProgress>,
    cancel: Option<&SandboxCancel>,
) -> Result<JsonValue, GuardError> {
    let (header, file_size) = mounted_image_header(mounts, virtual_path, progress, cancel)?;
    Ok(json!({
        "width": header.width,
        "height": header.height,
        "format": header.ext,
        "size": file_size,
    }))
}

fn mounted_image_header(
    mounts: &mut ReadOnlyMounts,
    virtual_path: &str,
    progress: Option<&SandboxProgress>,
    cancel: Option<&SandboxCancel>,
) -> Result<(ImageHeader, usize), GuardError> {
    if is_cancelled(cancel) {
        return Err(cancelled_guard_error());
    }
    touch_progress(progress);
    let (file, file_size) = mounts.open_confined_file(virtual_path, MAX_IMAGE_FILE_BYTES)?;
    let reader = image::ImageReader::new(BufReader::new(file))
        .with_guessed_format()
        .map_err(|_| {
            guard_err(
                HostExcType::ValueError,
                format!("unable to detect image format for '{virtual_path}'"),
            )
        })?;
    let Some(fmt) = reader.format() else {
        return Err(guard_err(
            HostExcType::ValueError,
            format!("unrecognized image format for '{virtual_path}'"),
        ));
    };
    let Some(fmt_str) = format_name(fmt) else {
        return Err(guard_err(
            HostExcType::ValueError,
            format!("unsupported image format for '{virtual_path}'"),
        ));
    };
    let (w, h) = reader.into_dimensions().map_err(|_| {
        guard_err(
            HostExcType::ValueError,
            format!("failed to read image dimensions for '{virtual_path}'"),
        )
    })?;
    if w == 0
        || h == 0
        || w > MAX_IMAGE_DIM
        || h > MAX_IMAGE_DIM
        || u64::from(w).saturating_mul(u64::from(h)) > MAX_IMAGE_PIXELS
    {
        return Err(guard_err(
            HostExcType::ValueError,
            format!("image dimensions {w}x{h} exceed safety limit"),
        ));
    }
    touch_progress(progress);
    Ok((
        ImageHeader {
            format: fmt,
            ext: fmt_str,
            width: w,
            height: h,
        },
        file_size as usize,
    ))
}

/// Plan from the mounted file header, never from model-supplied size metadata.
/// Native, unscaled images are stored byte-for-byte. For other inputs reserve
/// an estimated pixel payload plus encoding overhead; insertion always rechecks
/// the actual encoded size, including repeated placements.
pub(super) fn image_placement_estimate(
    mounts: &mut ReadOnlyMounts,
    virtual_path: &str,
    max_dim_px: u32,
    progress: Option<&SandboxProgress>,
    cancel: Option<&SandboxCancel>,
) -> Result<(usize, bool), GuardError> {
    let (header, file_size) = mounted_image_header(mounts, virtual_path, progress, cancel)?;
    if header.can_reuse_source(max_dim_px) {
        return Ok((file_size, false));
    }
    let scale = header.width.max(header.height).max(max_dim_px);
    let scaled = |n: u32| (n * max_dim_px).div_ceil(scale) as usize;
    let pixels = scaled(header.width) * scaled(header.height);
    // JPEG is converted to RGB8; PNG can carry up to four 16-bit channels.
    let bytes_per_pixel = if header.format == ImageFormat::Jpeg {
        3
    } else {
        8
    };
    Ok((pixels * bytes_per_pixel + 64 * 1024, true))
}

/// Decode, validate, and optionally downscale/transcode an image from a read-only mount
/// into an OOXML-safe format (`png`, `jpeg`, `gif`, or `bmp`) suitable for Excel/WPS/CELLAN.
#[allow(dead_code)]
pub fn prepare_image_for_workbook(
    mounts: &mut ReadOnlyMounts,
    virtual_path: &str,
    max_dim_px: u32,
) -> Result<PreparedImage, GuardError> {
    prepare_image_for_workbook_with_progress(mounts, virtual_path, max_dim_px, None, None)
}

#[derive(Clone, Copy)]
struct ImageHeader {
    format: ImageFormat,
    ext: &'static str,
    width: u32,
    height: u32,
}

impl ImageHeader {
    fn can_reuse_source(self, max_dim_px: u32) -> bool {
        self.width.max(self.height) <= max_dim_px
            && matches!(
                self.format,
                ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::Gif | ImageFormat::Bmp
            )
    }
}

fn inspect_image(
    virtual_path: &str,
    bytes: &[u8],
    max_dim_px: u32,
) -> Result<ImageHeader, GuardError> {
    if !(MIN_MAX_DIM_PX..=HARD_MAX_DIM_PX).contains(&max_dim_px) {
        return Err(guard_err(
            HostExcType::ValueError,
            format!("max_dim_px must be between {MIN_MAX_DIM_PX} and {HARD_MAX_DIM_PX}"),
        ));
    }
    let reader = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|_| {
            guard_err(
                HostExcType::ValueError,
                format!("unable to inspect image '{virtual_path}'"),
            )
        })?;
    let Some(fmt) = reader.format() else {
        return Err(guard_err(
            HostExcType::ValueError,
            format!("unrecognized image format for '{virtual_path}'"),
        ));
    };
    let Some(fmt_str) = format_name(fmt) else {
        return Err(guard_err(
            HostExcType::ValueError,
            format!("unsupported image format for '{virtual_path}'"),
        ));
    };
    let (orig_width, orig_height) = crate::image_cache::oriented_dimensions(bytes).ok_or_else(|| {
        guard_err(
            HostExcType::ValueError,
            format!("corrupt image header in '{virtual_path}'"),
        )
    })?;
    if orig_width == 0
        || orig_height == 0
        || orig_width > MAX_IMAGE_DIM
        || orig_height > MAX_IMAGE_DIM
        || u64::from(orig_width).saturating_mul(u64::from(orig_height)) > MAX_IMAGE_PIXELS
    {
        return Err(guard_err(
            HostExcType::ValueError,
            format!("image dimensions {orig_width}x{orig_height} exceed safety limit"),
        ));
    }

    Ok(ImageHeader {
        format: fmt,
        ext: fmt_str,
        width: orig_width,
        height: orig_height,
    })
}

fn prepare_image_bytes(
    virtual_path: &str,
    bytes: Vec<u8>,
    max_dim_px: u32,
    header: ImageHeader,
    progress: Option<&SandboxProgress>,
    cancel: Option<&SandboxCancel>,
) -> Result<PreparedImage, GuardError> {
    let ImageHeader {
        format: fmt,
        ext: fmt_str,
        width: orig_width,
        height: orig_height,
    } = header;
    if is_cancelled(cancel) {
        return Err(cancelled_guard_error());
    }
    touch_progress(progress);
    // Always decode to ensure the image payload is valid and non-corrupt.
    let mut decoded = image::ImageReader::new(Cursor::new(&bytes))
        .with_guessed_format()
        .map_err(|_| {
            guard_err(
                HostExcType::ValueError,
                format!("unable to decode image '{virtual_path}'"),
            )
        })?
        .decode()
        .map_err(|_| {
            guard_err(
                HostExcType::ValueError,
                format!("invalid or corrupt image data in '{virtual_path}'"),
            )
        })?;
    if is_cancelled(cancel) {
        return Err(cancelled_guard_error());
    }
    touch_progress(progress);

    let needs_resize = orig_width > max_dim_px || orig_height > max_dim_px;
    if header.can_reuse_source(max_dim_px) {
        return Ok(PreparedImage {
            bytes: Arc::new(bytes),
            ext: fmt_str.to_owned(),
            orig_width,
            orig_height,
            stored_width: orig_width,
            stored_height: orig_height,
        });
    }

    decoded.apply_orientation(crate::image_cache::image_orientation(&bytes));
    let resized = if needs_resize {
        let filter = if orig_width.max(orig_height) > 1600 {
            image::imageops::FilterType::Triangle
        } else {
            image::imageops::FilterType::CatmullRom
        };
        decoded.resize(max_dim_px, max_dim_px, filter)
    } else {
        decoded
    };
    if is_cancelled(cancel) {
        return Err(cancelled_guard_error());
    }
    touch_progress(progress);
    let stored_width = resized.width().max(1);
    let stored_height = resized.height().max(1);

    let (encoded_bytes, out_ext) = if fmt == ImageFormat::Jpeg {
        let mut buf = Vec::new();
        let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, 85);
        resized.to_rgb8().write_with_encoder(encoder).map_err(|_| {
            guard_err(
                HostExcType::RuntimeError,
                format!("failed to encode JPEG image for '{virtual_path}'"),
            )
        })?;
        (buf, "jpeg".to_owned())
    } else {
        let mut cursor = Cursor::new(Vec::new());
        resized
            .write_to(&mut cursor, ImageFormat::Png)
            .map_err(|_| {
                guard_err(
                    HostExcType::RuntimeError,
                    format!("failed to encode PNG image for '{virtual_path}'"),
                )
            })?;
        (cursor.into_inner(), "png".to_owned())
    };
    touch_progress(progress);

    Ok(PreparedImage {
        bytes: Arc::new(encoded_bytes),
        ext: out_ext,
        orig_width,
        orig_height,
        stored_width,
        stored_height,
    })
}

/// Same as [`prepare_image_for_workbook`], emitting activity heartbeats around slow
/// decode, resize, and encode stages when `progress` is supplied and respecting `cancel`.
pub(crate) fn prepare_image_for_workbook_with_progress(
    mounts: &mut ReadOnlyMounts,
    virtual_path: &str,
    max_dim_px: u32,
    progress: Option<&SandboxProgress>,
    cancel: Option<&SandboxCancel>,
) -> Result<PreparedImage, GuardError> {
    if is_cancelled(cancel) {
        return Err(cancelled_guard_error());
    }
    touch_progress(progress);
    if !(MIN_MAX_DIM_PX..=HARD_MAX_DIM_PX).contains(&max_dim_px) {
        return Err(guard_err(
            HostExcType::ValueError,
            format!("max_dim_px must be between {MIN_MAX_DIM_PX} and {HARD_MAX_DIM_PX}"),
        ));
    }
    let bytes = mounts.read_bytes(virtual_path, MAX_IMAGE_FILE_BYTES)?;
    let header = inspect_image(virtual_path, &bytes, max_dim_px)?;
    prepare_image_bytes(virtual_path, bytes, max_dim_px, header, progress, cancel)
}

/// Content-based across calls so replacing a mounted file (even with the same
/// size and timestamp) cannot return an old image. All cached payloads are Arcs
/// shared with successfully staged images, and live for this one script only.
type ImageKey = ([u8; 32], u32);
pub(super) type ImageCache = HashMap<ImageKey, PreparedImage>;

fn charge_image_budget(
    remaining: &mut usize,
    bytes: usize,
    copies: usize,
) -> Result<(), GuardError> {
    *remaining = remaining
        .checked_sub(bytes.saturating_mul(copies))
        .ok_or_else(|| {
            guard_err(
                HostExcType::ValueError,
                format!(
                    "IMAGE_BYTES_LIMIT: total inserted image payload exceeds {} MiB limit. Use plan_image_batches(paths), split across run_python calls or reduce max_dim_px.",
                    super::host_ops::MAX_TOTAL_IMAGE_BYTES / (1024 * 1024)
                ),
            )
        })?;
    Ok(())
}

/// Preserve input order and per-placement quotas while preparing each distinct
/// image once. Never retain a failed batch in the per-script cache.
pub(super) fn prepare_images_batch_parallel(
    mounts: &mut ReadOnlyMounts,
    items: &[(String, u32)],
    cache: &mut ImageCache,
    mut remaining: usize,
    progress: Option<&SandboxProgress>,
    cancel: Option<&SandboxCancel>,
) -> Result<Vec<PreparedImage>, GuardError> {
    // At most four bounded input files in flight (previously 32). Decode large
    // sources serially to avoid simultaneous full-resolution pixel buffers.
    const MAX_JOBS: usize = 4;
    const PARALLEL_PIXEL_BUDGET: u64 = 16_000_000;
    let mut positions = HashMap::new();
    let mut unique = Vec::<(&str, u32, usize)>::new();
    let mut order = Vec::with_capacity(items.len());
    for (path, dim) in items {
        let idx = *positions.entry((path.as_str(), *dim)).or_insert_with(|| {
            unique.push((path, *dim, 0));
            unique.len() - 1
        });
        unique[idx].2 += 1;
        order.push(idx);
    }

    let mut fresh = ImageCache::new();
    let mut keys = Vec::with_capacity(unique.len());
    // Reuse workers across all bounded chunks. Each ordered channel holds at
    // most one job or one result and is dropped on cancellation or failure.
    std::thread::scope(|scope| -> Result<(), GuardError> {
        let mut workers = Vec::new();
        let interrupted = || guard_err(HostExcType::RuntimeError, "image processing interrupted");
        for chunk in unique.chunks(MAX_JOBS) {
            let mut pending = Vec::new();
            let mut deferred = HashMap::new();
            let mut pixels = 0u64;
            for &(path, dim, count) in chunk {
                if is_cancelled(cancel) {
                    return Err(cancelled_guard_error());
                }
                touch_progress(progress);
                let bytes = mounts.read_bytes(path, MAX_IMAGE_FILE_BYTES)?;
                let key: ImageKey = (Sha256::digest(&bytes).into(), dim);
                keys.push(key);
                if let Some(img) = cache.get(&key).or_else(|| fresh.get(&key)) {
                    charge_image_budget(&mut remaining, img.bytes.len(), count)?;
                    continue;
                }
                let header = inspect_image(path, &bytes, dim)?;
                if header.can_reuse_source(dim) {
                    // Exact encoded size is known before any pixel allocation.
                    charge_image_budget(&mut remaining, bytes.len(), count)?;
                } else {
                    // Charge the actual encoded size after resize, never the
                    // original file size, which may be much larger.
                    *deferred.entry(key).or_insert(0usize) += count;
                }
                if !pending.iter().any(|(k, _, _, _)| *k == key) {
                    pixels += u64::from(header.width) * u64::from(header.height);
                    pending.push((key, path, bytes, header));
                }
            }
            // A high bit-depth output may need eight bytes/pixel. Near the
            // remaining quota charge each conversion before starting the next one.
            let serial = pending.len() < 2
                || pixels > PARALLEL_PIXEL_BUDGET
                || (!deferred.is_empty() && pixels * 8 > remaining as u64);
            let mut store = |key, img: PreparedImage| -> Result<(), GuardError> {
                if let Some(&count) = deferred.get(&key) {
                    charge_image_budget(&mut remaining, img.bytes.len(), count)?;
                }
                fresh.insert(key, img);
                Ok(())
            };
            if serial {
                for (key, path, bytes, header) in pending {
                    let img = prepare_image_bytes(path, bytes, key.1, header, progress, cancel)?;
                    store(key, img)?;
                }
            } else {
                let count = pending.len();
                while workers.len() < count {
                    let (send, jobs) =
                        std::sync::mpsc::sync_channel::<(ImageKey, &str, Vec<u8>, ImageHeader)>(1);
                    let (results, receive) = std::sync::mpsc::sync_channel(1);
                    std::thread::Builder::new()
                        .name("ai-image-prepare".into())
                        .spawn_scoped(scope, move || {
                            for (key, path, bytes, header) in jobs {
                                let image = prepare_image_bytes(
                                    path, bytes, key.1, header, progress, cancel,
                                );
                                if results.send((key, image)).is_err() {
                                    break;
                                }
                            }
                        })
                        .map_err(|_| interrupted())?;
                    workers.push((send, receive));
                }
                for ((send, _), job) in workers.iter().zip(pending) {
                    send.send(job).map_err(|_| interrupted())?;
                }
                for (_, receive) in workers.iter().take(count) {
                    let (key, image) = receive.recv().map_err(|_| interrupted())?;
                    store(key, image?)?;
                }
            }
        }
        Ok(())
    })?;
    if is_cancelled(cancel) {
        return Err(cancelled_guard_error());
    }
    touch_progress(progress);
    cache.extend(fresh);
    Ok(order
        .into_iter()
        .map(|idx| cache[&keys[idx]].clone())
        .collect())
}

// =========================================================================
// Create-Only Output Directory Export Helpers
// =========================================================================

fn apply_export_cell(
    wb: &mut Workbook,
    si: usize,
    row: u32,
    col: u32,
    item: &JsonValue,
) -> Result<(), GuardError> {
    if let JsonValue::Object(map) = item {
        let formula = map
            .get("formula")
            .and_then(JsonValue::as_str)
            .map(str::trim)
            .map(|s| s.strip_prefix('=').unwrap_or(s))
            .filter(|s| !s.is_empty());
        let cell = match formula {
            Some(f) => Cell {
                value: Value::Empty,
                formula: Some(f.into()),
            },
            None => Cell {
                value: map
                    .get("value")
                    .map(json_to_cell_value)
                    .unwrap_or(Value::Empty),
                formula: None,
            },
        };
        if !cell.is_blank() {
            wb.sheet_mut(si).set(row, col, cell);
        }
        let fmt = map.get("format").and_then(JsonValue::as_str);
        let bold = map.get("bold").and_then(JsonValue::as_bool);
        let fill = match map.get("fill_hex") {
            None | Some(JsonValue::Null) => None,
            Some(v) => {
                let s = v.as_str().ok_or_else(|| {
                    guard_err(HostExcType::ValueError, "fill_hex must be #RRGGBB string")
                })?;
                if s.trim().is_empty() {
                    Some(None)
                } else {
                    Some(Some(parse_hex_rgb(s).ok_or_else(|| {
                        guard_err(
                            HostExcType::ValueError,
                            "fill_hex must be #RRGGBB hexadecimal color",
                        )
                    })?))
                }
            }
        };
        let font = match map.get("font_hex") {
            None | Some(JsonValue::Null) => None,
            Some(v) => {
                let s = v.as_str().ok_or_else(|| {
                    guard_err(HostExcType::ValueError, "font_hex must be #RRGGBB string")
                })?;
                Some(parse_hex_rgb(s).ok_or_else(|| {
                    guard_err(
                        HostExcType::ValueError,
                        "font_hex must be #RRGGBB hexadecimal color",
                    )
                })?)
            }
        };
        if fmt.is_some() || bold.is_some() || fill.is_some() || font.is_some() {
            let sid = wb.sheet(si).style_of(row, col);
            let mut st = wb.styles.get(sid).clone();
            if let Some(f) = fmt {
                st.format = f.to_owned();
            }
            if let Some(b) = bold {
                st.bold = b;
            }
            if let Some(fl) = fill {
                st.fill = fl;
            }
            if let Some(fc) = font {
                st.color = fc;
            }
            let nsid = wb.styles.intern(st);
            wb.sheet_mut(si).set_style(row, col, nsid);
        }
    } else {
        let value = json_to_cell_value(item);
        if !value.is_empty() {
            wb.sheet_mut(si).set(
                row,
                col,
                Cell {
                    value,
                    formula: None,
                },
            );
        }
    }
    Ok(())
}

/// Validate an Excel/CELLAN worksheet name (1..=31 chars, no control or `[]:*?/\`,
/// cannot start or end with `'`, case-insensitive unique across `wb.sheets`).
pub(crate) fn valid_sheet_name(wb: &Workbook, except: Option<usize>, name: &str) -> bool {
    !name.is_empty()
        && name.chars().count() <= 31
        && !name.chars().any(|c| c.is_control() || "[]:*?/\\".contains(c))
        && !name.starts_with('\'')
        && !name.ends_with('\'')
        && !wb
            .sheets
            .iter()
            .enumerate()
            .any(|(i, s)| Some(i) != except && s.name.eq_ignore_ascii_case(name))
}

fn populate_export_sheet(
    wb: &mut Workbook,
    name: &str,
    rows: &[JsonValue],
    col_widths: Option<&serde_json::Map<String, JsonValue>>,
    row_heights: Option<&serde_json::Map<String, JsonValue>>,
    total_cells: &mut usize,
) -> Result<(), GuardError> {
    let trimmed = name.trim();
    if !valid_sheet_name(wb, None, trimmed) {
        return Err(guard_err(
            HostExcType::ValueError,
            format!("invalid or duplicate sheet name: '{trimmed}'"),
        ));
    }
    let si = wb.sheets.len();
    wb.sheets.push(Sheet::new_blank(trimmed));
    for (r_idx, row_val) in rows.iter().enumerate() {
        let row_arr = row_val.as_array().ok_or_else(|| {
            guard_err(
                HostExcType::TypeError,
                format!("sheet '{trimmed}' row {} must be a list", r_idx + 1),
            )
        })?;
        let r = u32::try_from(r_idx).map_err(|_| {
            guard_err(HostExcType::ValueError, "row index exceeds worksheet limit")
        })?;
        if r >= 1_048_576 {
            return Err(guard_err(
                HostExcType::ValueError,
                "row index exceeds worksheet limit",
            ));
        }
        for (c_idx, cell_val) in row_arr.iter().enumerate() {
            *total_cells += 1;
            if *total_cells > MAX_XLSX_EXPORT_CELLS {
                return Err(guard_err(
                    HostExcType::ValueError,
                    format!("export_new_xlsx exceeds maximum cell limit ({MAX_XLSX_EXPORT_CELLS})"),
                ));
            }
            let c = u32::try_from(c_idx).map_err(|_| {
                guard_err(
                    HostExcType::ValueError,
                    "column index exceeds worksheet limit",
                )
            })?;
            if c >= 16_384 {
                return Err(guard_err(
                    HostExcType::ValueError,
                    "column index exceeds worksheet limit",
                ));
            }
            apply_export_cell(wb, si, r, c, cell_val)?;
        }
    }
    if let Some(cw_map) = col_widths {
        let mut changed = false;
        for (k, v) in cw_map {
            let col = parse_col_0based(&JsonValue::String(k.clone()))
                .map_err(|m| guard_err(HostExcType::ValueError, m))?;
            let px = v.as_f64().filter(|x| x.is_finite() && *x > 0.0 && *x <= 2000.0).ok_or_else(
                || guard_err(HostExcType::ValueError, format!("invalid col_width for '{k}'")),
            )? as f32;
            wb.sheet_mut(si).cols.set(col, px);
            changed = true;
        }
        if changed {
            wb.sheet_mut(si).layout_dirty = true;
        }
    }
    if let Some(rh_map) = row_heights {
        let mut changed = false;
        for (k, v) in rh_map {
            let row_1: u32 = k
                .trim()
                .parse::<u32>()
                .ok()
                .filter(|&r| (1..=1_048_576).contains(&r))
                .ok_or_else(|| {
                    guard_err(HostExcType::ValueError, format!("invalid row_height key '{k}'"))
                })?;
            let px = v.as_f64().filter(|x| x.is_finite() && *x > 0.0 && *x <= 2000.0).ok_or_else(
                || guard_err(HostExcType::ValueError, format!("invalid row_height for '{k}'")),
            )? as f32;
            wb.sheet_mut(si).rows.set(row_1 - 1, px);
            changed = true;
        }
        if changed {
            wb.sheet_mut(si).layout_dirty = true;
        }
    }
    Ok(())
}

/// Create a brand-new `.xlsx` workbook inside the authorized Create-Only output directory.
///
/// `sheets_data` accepts:
/// - Dict `{ "SheetName": [[v1, v2], ...] }`
/// - List of sheet specs `[ { "name": "SheetName", "rows": [[...]], "col_widths"?: {...}, "row_heights"?: {...} } ]`
/// - 2D list of rows `[[v1, v2], ...]` (written to `"Sheet1"`).
#[allow(dead_code)]
pub fn export_new_xlsx_file(
    output_dir: &mut CreateOnlyOutputDir,
    rel_path: &str,
    sheets_data: &JsonValue,
) -> Result<(CreatedOutputFile, Vec<String>), GuardError> {
    export_new_xlsx_file_with_progress(output_dir, rel_path, sheets_data, None)
}

pub(super) fn export_business_report(
    output_dir: &mut CreateOnlyOutputDir,
    rel_path: &str,
    sheets_data: &JsonValue,
    progress: Option<&SandboxProgress>,
    cancel: Option<&SandboxCancel>,
) -> Result<(CreatedOutputFile, Vec<String>), GuardError> {
    output_dir.report_check = Some(cancel.cloned().unwrap_or_default());
    export_new_xlsx_file_with_progress(output_dir, rel_path, sheets_data, progress)
}

pub(crate) fn export_new_xlsx_file_with_progress(
    output_dir: &mut CreateOnlyOutputDir,
    rel_path: &str,
    sheets_data: &JsonValue,
    progress: Option<&SandboxProgress>,
) -> Result<(CreatedOutputFile, Vec<String>), GuardError> {
    let report_check = output_dir.report_check.take();
    touch_progress(progress);
    // Run full path security & create-only validation first before building the workbook.
    let norm_rel = output_dir.validate_new_path(rel_path)?;
    if virtual_ext_lower(&norm_rel) != "xlsx" {
        return Err(guard_err(
            HostExcType::ValueError,
            "export_new_xlsx requires a relative path ending with '.xlsx'",
        ));
    }

    let mut wb = Workbook::new_blank();
    wb.sheets.clear();
    let mut total_cells = 0usize;

    match sheets_data {
        JsonValue::Object(map) => {
            if map.is_empty() || map.len() > MAX_XLSX_EXPORT_SHEETS {
                return Err(guard_err(
                    HostExcType::ValueError,
                    format!("sheets_data must contain 1..={MAX_XLSX_EXPORT_SHEETS} sheets"),
                ));
            }
            for (name, val) in map {
                match val {
                    JsonValue::Array(rows) => {
                        populate_export_sheet(&mut wb, name, rows, None, None, &mut total_cells)?;
                    }
                    JsonValue::Object(spec) => {
                        let rows = spec
                            .get("rows")
                            .and_then(JsonValue::as_array)
                            .ok_or_else(|| {
                                guard_err(
                                    HostExcType::TypeError,
                                    format!("sheet '{name}' object must contain a 'rows' list"),
                                )
                            })?;
                        let cw = spec.get("col_widths").and_then(JsonValue::as_object);
                        let rh = spec.get("row_heights").and_then(JsonValue::as_object);
                        populate_export_sheet(&mut wb, name, rows, cw, rh, &mut total_cells)?;
                    }
                    _ => {
                        return Err(guard_err(
                            HostExcType::TypeError,
                            format!("sheet '{name}' value must be a 2D list of rows or a sheet spec dict"),
                        ));
                    }
                }
            }
        }
        JsonValue::Array(items) => {
            if items.is_empty() {
                wb.sheets.push(Sheet::new_blank("Sheet1"));
            } else if items.iter().all(JsonValue::is_object) {
                if items.len() > MAX_XLSX_EXPORT_SHEETS {
                    return Err(guard_err(
                        HostExcType::ValueError,
                        format!("sheets_data exceeds maximum sheet count ({MAX_XLSX_EXPORT_SHEETS})"),
                    ));
                }
                for (idx, item) in items.iter().enumerate() {
                    let obj = item.as_object().unwrap();
                    let name = obj
                        .get("name")
                        .and_then(JsonValue::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("Sheet{}", idx + 1));
                    let rows = obj
                        .get("rows")
                        .and_then(JsonValue::as_array)
                        .ok_or_else(|| {
                            guard_err(
                                HostExcType::TypeError,
                                format!("sheet '{name}' spec must include a 'rows' list"),
                            )
                        })?;
                    let cw = obj.get("col_widths").and_then(JsonValue::as_object);
                    let rh = obj.get("row_heights").and_then(JsonValue::as_object);
                    populate_export_sheet(&mut wb, &name, rows, cw, rh, &mut total_cells)?;
                }
            } else {
                populate_export_sheet(&mut wb, "Sheet1", items, None, None, &mut total_cells)?;
            }
        }
        _ => {
            return Err(guard_err(
                HostExcType::TypeError,
                "sheets_data must be a dict of {sheet_name: rows}, list of sheet dicts, or 2D list of rows",
            ));
        }
    }

    if let Some(p) = progress {
        p.touch_activity();
    }
    // Exports have no access to the active workbook or open tabs. Use the
    // virtual destination only. Relative book names must stay relative to
    // the final XLSX, never to the temporary ZIP or the process directory.
    let mut sources = CrossBookPasteSession::for_xmlss(CrossBookTargetView {
        doc_uid: 0,
        path: Some(Path::new(&norm_rel)),
        title: norm_rel.rsplit('/').next().unwrap_or_default().to_owned(),
        links: &[],
        tabs: &[],
        xlink_tab_uids: &HashMap::new(),
        xlink_resolved: &HashMap::new(),
        cell_images: &wb.cell_images,
        cell_image_catalog: &wb.cell_image_catalog,
        retired_cell_images: &wb.retired_cell_images,
    });
    let mut rewrites = Vec::new();
    for (si, sheet) in wb.sheets.iter().enumerate() {
        if !sheet.has_formulas() { continue; }
        for (at, cell) in sheet.formula_cells() {
            let Some(reference) = cell.formula_ref() else { continue };
            let raw = reference.as_cow();
            if raw.contains('[') && raw.contains('!') {
                let resolved = sources.normalize_input_formula(&raw);
                if resolved != raw.as_ref() {
                    rewrites.push((si, at.row, at.col, resolved));
                }
            }
        }
    }
    // Keep the original value cache, formula declarations and formatting.
    wb.apply_move_formula_rewrites(&rewrites);
    if let Some(commit) = sources.into_commit() {
        wb.links = commit.links;
    }
    let sheet_names: Vec<String> = wb.sheets.iter().map(|s| s.name.clone()).collect();
    let tmp = TempFileGuard::reserve("xlsx")?;
    // Remove the empty placeholder so save_atomic writes a brand-new zip cleanly.
    let _ = std::fs::remove_file(tmp.path());
    sheetcore::xlsx::save_atomic(tmp.path(), &wb).map_err(|e| {
        let clean = tmp.sanitize(&e.to_string(), rel_path);
        guard_err(
            HostExcType::RuntimeError,
            format!("failed to generate xlsx '{rel_path}': {clean}"),
        )
    })?;
    if let Some(p) = progress {
        p.touch_activity();
    }
    let bytes = std::fs::read(tmp.path()).map_err(|e| {
        guard_err(
            HostExcType::OSError,
            format!("failed to read generated xlsx: {}", e.kind()),
        )
    })?;
    let created = if let Some(cancel) = report_check {
        if cancel.is_cancelled() {
            return Err(cancelled_guard_error());
        }
        let reopened = sheetcore::xlsx::load(tmp.path())
            .map_err(|_| guard_err(HostExcType::RuntimeError, "报告重开失败，未导出"))?;
        if reopened.load_incomplete || reopened.sheets.len() != wb.sheets.len() {
            return Err(guard_err(
                HostExcType::RuntimeError,
                "报告工作表不完整，未导出",
            ));
        }
        for (expected, actual) in wb.sheets.iter().zip(&reopened.sheets) {
            touch_progress(progress);
            if expected.name != actual.name || expected.iter().count() != actual.iter().count() {
                return Err(guard_err(
                    HostExcType::RuntimeError,
                    "报告表名或记录数不一致，未导出",
                ));
            }
            for (pos, cell) in expected.iter() {
                if cell.formula.is_some()
                    || !actual
                        .get(pos.row, pos.col)
                        .is_some_and(|c| c.formula.is_none() && c.value == cell.value)
                {
                    return Err(guard_err(
                        HostExcType::RuntimeError,
                        "报告单元格回读不一致，未导出",
                    ));
                }
            }
        }
        if cancel.is_cancelled() {
            return Err(cancelled_guard_error());
        }
        output_dir.write_verified_file(rel_path, &bytes)?
    } else {
        output_dir.write_new_file(rel_path, &bytes)?
    };
    Ok((created, sheet_names))
}

/// Receipt returned by [`export_filtered_xlsx_file`].
#[derive(Clone, Debug)]
pub struct FilteredXlsxExportReceipt {
    pub created: CreatedOutputFile,
    pub sheet_name: String,
    pub rows_written: usize,
    pub images_copied: usize,
    pub formulas_as_values: usize,
}

fn fvalue_to_value(fv: sheetcore::formula::FValue) -> Value {
    match fv.scalar() {
        sheetcore::formula::FValue::Empty => Value::Empty,
        sheetcore::formula::FValue::Number(n) => Value::Number(n),
        sheetcore::formula::FValue::Text(s) => Value::Text(s),
        sheetcore::formula::FValue::Bool(b) => Value::Bool(b),
        sheetcore::formula::FValue::Error(e) => Value::Error(e),
        sheetcore::formula::FValue::Array(_) => Value::Empty,
        sheetcore::formula::FValue::Lambda(_) => Value::Error(sheetcore::formula::ErrKind::Calc),
    }
}

/// Export a filtered subset of rows from `src_wb.sheet(sheet_idx)` into a brand-new
/// `.xlsx` inside the Create-Only output directory, preserving full cell/row/column
/// formatting, column widths, remapped row heights, wholly-contained contiguous merged
/// cells, floating pictures (with lazy disk bytes loaded), and referenced `DISPIMG`
/// embedded cell images.
#[allow(dead_code)]
#[allow(clippy::too_many_arguments)]
pub fn export_filtered_xlsx_file<'a>(
    output_dir: &mut CreateOnlyOutputDir,
    src_wb: &'a Workbook,
    sheet_idx: usize,
    staged: impl Iterator<Item = &'a sheetcore::pic::Picture>,
    rel_path: &str,
    row_indices_1based: &[u32],
    header_rows: u32,
    include_images: bool,
    values_only: bool,
    progress: Option<&SandboxProgress>,
) -> Result<FilteredXlsxExportReceipt, GuardError> {
    export_filtered_xlsx_file_cancelable(
        output_dir,
        src_wb,
        sheet_idx,
        staged,
        rel_path,
        row_indices_1based,
        header_rows,
        include_images,
        values_only,
        progress,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn export_filtered_xlsx_file_cancelable<'a>(
    output_dir: &mut CreateOnlyOutputDir,
    src_wb: &'a Workbook,
    sheet_idx: usize,
    staged: impl Iterator<Item = &'a sheetcore::pic::Picture>,
    rel_path: &str,
    row_indices_1based: &[u32],
    header_rows: u32,
    include_images: bool,
    values_only: bool,
    progress: Option<&SandboxProgress>,
    cancel: Option<&SandboxCancel>,
) -> Result<FilteredXlsxExportReceipt, GuardError> {
    if is_cancelled(cancel) {
        return Err(cancelled_guard_error());
    }
    touch_progress(progress);
    let norm_rel = output_dir.validate_new_path(rel_path)?;
    if virtual_ext_lower(&norm_rel) != "xlsx" {
        return Err(guard_err(
            HostExcType::ValueError,
            "export_filtered_xlsx requires a relative path ending with '.xlsx'",
        ));
    }
    if sheet_idx >= src_wb.sheets.len() {
        return Err(guard_err(
            HostExcType::ValueError,
            "source worksheet index out of range",
        ));
    }
    if header_rows > MAX_FILTERED_HEADER_ROWS {
        return Err(guard_err(
            HostExcType::ValueError,
            format!("header_rows must be between 0 and {MAX_FILTERED_HEADER_ROWS}"),
        ));
    }
    if src_wb.lacks_local_open_password() {
        return Err(guard_err(
            HostExcType::PermissionError,
            "原协作工作簿设有打开密码且本机不持有该密码，已禁止明文导出；请先另存为带密码的本地副本后再导出",
        ));
    }

    // Build ordered, deduplicated list of 0-based source rows and src->dst lookup map.
    let est_cap = (header_rows as usize)
        .saturating_add(row_indices_1based.len())
        .min(MAX_FILTERED_EXPORT_ROWS);
    let mut kept_rows: Vec<u32> = Vec::with_capacity(est_cap);
    let mut src_to_dst: HashMap<u32, u32> = HashMap::with_capacity(est_cap);

    for r in 0..header_rows {
        if kept_rows.len() >= MAX_FILTERED_EXPORT_ROWS {
            return Err(guard_err(
                HostExcType::ValueError,
                format!(
                    "export_filtered_xlsx exceeds maximum row limit ({MAX_FILTERED_EXPORT_ROWS})"
                ),
            ));
        }
        let dst_r = kept_rows.len() as u32;
        src_to_dst.insert(r, dst_r);
        kept_rows.push(r);
    }
    for &r1 in row_indices_1based {
        if !(1..=1_048_576).contains(&r1) {
            return Err(guard_err(
                HostExcType::ValueError,
                format!("row index must be in 1..=1048576, got {r1}"),
            ));
        }
        let src_r = r1 - 1;
        if src_to_dst.contains_key(&src_r) {
            continue;
        }
        if kept_rows.len() >= MAX_FILTERED_EXPORT_ROWS {
            return Err(guard_err(
                HostExcType::ValueError,
                format!(
                    "export_filtered_xlsx exceeds maximum row limit ({MAX_FILTERED_EXPORT_ROWS})"
                ),
            ));
        }
        let dst_r = kept_rows.len() as u32;
        src_to_dst.insert(src_r, dst_r);
        kept_rows.push(src_r);
    }

    let src_sh = src_wb.sheet(sheet_idx);
    let sheet_name = src_sh.name.clone();

    let mut out_wb = if values_only {
        let mut out = Workbook::new_blank();
        out.date_system = src_wb.date_system;
        out.compatibility_version = src_wb.compatibility_version;
        out.precision_as_displayed = src_wb.precision_as_displayed;
        out
    } else {
        sheetcore::sheet_manage::blank_formula_projection(src_wb)
    };
    out_wb.styles = src_wb.styles.clone();
    out_wb.encryption = src_wb
        .encryption
        .as_ref()
        .filter(|e| !e.is_default())
        .or_else(|| src_wb.source_encryption.as_ref().filter(|e| !e.is_default()))
        .cloned();
    out_wb.sheets.clear();

    let mut projected = sheetcore::model::FilteredSheetBuilder::new(src_sh, &kept_rows, header_rows);

    // Precompute the ending source row of each contiguous ascending run in `kept_rows`
    // (indexed by `dst_r`) so merge and multi-row picture contiguity checks stay O(1)
    // instead of rescanning `O(cols * rows)`.
    let mut run_end = kept_rows.clone();
    for i in (1..kept_rows.len()).rev() {
        if kept_rows[i - 1].checked_add(1) == Some(kept_rows[i]) {
            run_end[i - 1] = run_end[i];
        }
    }

    // Group kept rows by 256-row page bands so we never scan irrelevant pages of a huge sheet.
    const PAGE_ROWS: u32 = 256;
    let mut kept_by_page: BTreeMap<u32, Vec<(u32, u32)>> = BTreeMap::new();
    for (dst_idx, &src_r) in kept_rows.iter().enumerate() {
        kept_by_page
            .entry(src_r / PAGE_ROWS)
            .or_default()
            .push((src_r, dst_idx as u32));
    }
    for rows in kept_by_page.values_mut() {
        rows.sort_unstable_by_key(|&(src_r, _)| src_r);
    }

    // Copy cells, styles, rich text, and referenced embedded DISPIMG cell images by page band.
    let mut calc: Option<sheetcore::formula::Calc<'_>> = None;
    let formula_rows = (!values_only).then(|| {
        super::filtered_formulas::ExportRows::new(&sheet_name, &kept_rows, &src_to_dst)
    });
    let mut formulas_as_values = 0usize;
    let mut retained_outputs = Vec::new();
    let mut fixed = std::collections::HashMap::new();
    if !values_only {
        for &(key, (top, left, bottom, right)) in &src_sh.arrays {
            let shape = if key.row == top
                && key.col == left
                && bottom >= top
                && right >= left
                && bottom < sheetcore::sync::MAX_ROWS
                && right < sheetcore::sync::MAX_COLS
            {
                (bottom - top + 1, right - left + 1)
            } else {
                (0, 0)
            };
            fixed
                .entry(key)
                .and_modify(|prior| {
                    if *prior != shape {
                        *prior = (0, 0);
                    }
                })
                .or_insert(shape);
        }
    }
    let shape = |key| fixed.get(&key).copied().or_else(|| src_sh.formula_output_shape(key));
    let limit_error = || guard_err(
        HostExcType::ValueError,
        format!("export_filtered_xlsx exceeds maximum cell limit ({MAX_XLSX_EXPORT_CELLS})"),
    );
    let mut copied_cells = 0usize;
    let mut scanned_cells = 0usize;
    let mut populated_by_col: HashMap<u32, Vec<u32>> = HashMap::new();

    for (&_page_idx, page_rows) in &kept_by_page {
        if is_cancelled(cancel) {
            return Err(cancelled_guard_error());
        }
        touch_progress(progress);
        let band_lo = page_rows[0].0;
        let band_hi = page_rows[page_rows.len() - 1].0;

        // 1. Cells in this 256-row band.
        for (pos, view) in src_sh.iter_rect_views((band_lo, 0, band_hi, 16_383)) {
            scanned_cells += 1;
            if scanned_cells & 2047 == 0 {
                if is_cancelled(cancel) {
                    return Err(cancelled_guard_error());
                }
                touch_progress(progress);
            }
            let Some(&dst_r) = src_to_dst.get(&pos.row) else {
                continue;
            };
            let c = pos.col;
            copied_cells += 1;
            if copied_cells > MAX_XLSX_EXPORT_CELLS {
                return Err(limit_error());
            }
            populated_by_col.entry(c).or_default().push(pos.row);
            let cell = view.to_cell();
            if let Some(rows) = &formula_rows
                && let Some(text) = cell.formula.as_deref()
                && !src_wb.is_formula_hidden(sheet_idx, pos.row, c)
                && let Some(reason) = rows.unsupported_dependency(src_sh, text)
            {
                return Err(guard_err(HostExcType::ValueError, format!(
                    "{}!{}：{}。请保留完整来源，或确认仅导出值（values_only=True）",
                    sheet_name, crate::cell_name(pos.row, c), reason,
                )));
            }
            let local_dispimg = cell
                .formula
                .as_deref()
                .and_then(|f| {
                    sheetcore::cell_images::resolve(src_wb, sheet_idx, pos.row, c, f)
                })
                .filter(|spec| !spec.remote);

            let out_cell = if let Some(spec) = local_dispimg {
                if include_images
                    && let Some(asset) = src_wb.cell_images.get(&spec.source)
                {
                    out_wb
                        .cell_images
                        .entry(spec.source.clone())
                        .or_insert_with(|| asset.clone());
                    out_wb.cell_image_catalog.insert(spec.source.clone());
                    let escaped = spec.source.replace('"', "\"\"");
                    Cell {
                        value: cell.value.clone(),
                        formula: Some(format!("_xlfn.DISPIMG(\"{escaped}\",1)").into()),
                    }
                } else {
                    // Strip excluded/dangling local DISPIMG formula, keeping any alt-text display value.
                    Cell {
                        value: cell.value.clone(),
                        formula: None,
                    }
                }
            } else if !src_wb.is_formula_hidden(sheet_idx, pos.row, c)
                && let Some(src) = cell.formula.as_deref()
                && !sheetcore::formula::is_table_formula(src)
                && let Some(rows) = formula_rows.as_ref()
                && shape(pos).is_none_or(|area| rows.keeps_output(src_sh, pos, area))
                && let Some(mapped) = rows.rewrite(src)
            {
                if let Some(shape) = shape(pos) {
                    retained_outputs.push((pos, dst_r, shape));
                }
                Cell { value: cell.value.clone(), formula: Some(mapped.into()) }
            } else if cell.formula.is_some() {
                // An omitted dependency must never silently bind to a different row in the export.
                formulas_as_values += usize::from(!values_only);
                let val = if cell.value.is_empty() {
                    let evaluator =
                        calc.get_or_insert_with(|| sheetcore::formula::Calc::new(src_wb));
                    fvalue_to_value(evaluator.cell_value(sheet_idx, pos.row, c))
                } else {
                    cell.value.clone()
                };
                Cell {
                    value: val,
                    formula: None,
                }
            } else {
                cell.clone()
            };

            let rich = (!values_only || cell.formula.is_none())
                .then(|| src_sh.rich.get(&(pos.row, c)))
                .flatten();
            projected.push_cell(dst_r, c, out_cell, rich);
        }
    }

    // 2a. Pre-check empty explicitly-formatted cell budget in O(style runs * log 256)
    //     BEFORE expanding or allocating any styles on the destination sheet.
    for rows in populated_by_col.values_mut() {
        rows.sort_unstable();
    }
    let mut style_precheck_steps = 0usize;
    let mut style_budget_exceeded = false;
    let mut style_cancelled = false;
    for (&_page_idx, page_rows) in &kept_by_page {
        if is_cancelled(cancel) {
            return Err(cancelled_guard_error());
        }
        touch_progress(progress);
        let band_lo = page_rows[0].0;
        let band_hi = page_rows[page_rows.len() - 1].0;
        src_sh
            .styles
            .visit_rect_style_runs((band_lo, 0, band_hi, 16_383), |c, run_lo, run_hi, _sid| {
                style_precheck_steps += 1;
                #[cfg(test)]
                filtered_export_test_hooks::record_style_precheck_step(cancel);
                if style_precheck_steps & 255 == 0 && is_cancelled(cancel) {
                    style_cancelled = true;
                    return std::ops::ControlFlow::Break(());
                }
                let start = page_rows.partition_point(|&(src_r, _)| src_r < run_lo);
                let end = start + page_rows[start..].partition_point(|&(src_r, _)| src_r <= run_hi);
                let kept_in_run = end - start;
                if kept_in_run == 0 {
                    return std::ops::ControlFlow::Continue(());
                }
                let populated_in_run = populated_by_col.get(&c).map_or(0, |pop_rows| {
                    let p_lo = pop_rows.partition_point(|&r| r < run_lo);
                    let p_hi = p_lo + pop_rows[p_lo..].partition_point(|&r| r <= run_hi);
                    p_hi - p_lo
                });
                // Empty, explicitly formatted cells are physical output cells,
                // including General over an inherited column/row format.
                let empty_styled = kept_in_run.saturating_sub(populated_in_run);
                copied_cells = copied_cells.saturating_add(empty_styled);
                if copied_cells > MAX_XLSX_EXPORT_CELLS {
                    style_budget_exceeded = true;
                    return std::ops::ControlFlow::Break(());
                }
                std::ops::ControlFlow::Continue(())
            });
        if style_cancelled || is_cancelled(cancel) {
            return Err(cancelled_guard_error());
        }
        if style_budget_exceeded {
            return Err(limit_error());
        }
    }

    for (src, dst_r, shape) in retained_outputs {
        if is_cancelled(cancel) {
            return Err(cancelled_guard_error());
        }
        projected.push_formula_output(src_sh, src, dst_r, shape, fixed.contains_key(&src));
    }
    let mut dst_sh = projected.finish();

    // 2b. Copy explicit cell styles as compressed destination column runs via `insert_rect`
    //     instead of expanding cell-by-cell.
    let mut style_write_steps = 0usize;
    let mut style_write_cancelled = false;
    for (&_page_idx, page_rows) in &kept_by_page {
        if is_cancelled(cancel) {
            return Err(cancelled_guard_error());
        }
        touch_progress(progress);
        let band_lo = page_rows[0].0;
        let band_hi = page_rows[page_rows.len() - 1].0;
        src_sh
            .styles
            .visit_rect_style_runs((band_lo, 0, band_hi, 16_383), |c, run_lo, run_hi, sid| {
                let start = page_rows.partition_point(|&(src_r, _)| src_r < run_lo);
                let end = start + page_rows[start..].partition_point(|&(src_r, _)| src_r <= run_hi);
                let slice = &page_rows[start..end];
                let mut idx = 0usize;
                while idx < slice.len() {
                    style_write_steps += 1;
                    #[cfg(test)]
                    filtered_export_test_hooks::record_style_write_run(cancel);
                    if style_write_steps & 255 == 0 && is_cancelled(cancel) {
                        style_write_cancelled = true;
                        return std::ops::ControlFlow::Break(());
                    }
                    let dst_lo = slice[idx].1;
                    let mut dst_hi = dst_lo;
                    idx += 1;
                    while idx < slice.len() && slice[idx].1 == dst_hi + 1 {
                        dst_hi = slice[idx].1;
                        idx += 1;
                    }
                    dst_sh.styles.insert_rect(dst_lo, c, dst_hi, c, sid);
                    dst_sh.styles_dirty = true;
                }
                std::ops::ControlFlow::Continue(())
            });
        if style_write_cancelled || is_cancelled(cancel) {
            return Err(cancelled_guard_error());
        }
    }
    let native_copied = if include_images {
        src_wb
            .project_native_images(
                sheet_idx,
                &mut dst_sh,
                |at| {
                    src_to_dst
                        .get(&at.row)
                        .map(|&r| sheetcore::CellRef::new(r, at.col))
                },
                || is_cancelled(cancel),
            )
            .map_err(|_| {
                if is_cancelled(cancel) {
                    cancelled_guard_error()
                } else {
                    guard_err(
                        HostExcType::RuntimeError,
                        "格内图片来源或格式无法核实，未导出。请重新打开源工作簿或明确排除图片",
                    )
                }
            })?
    } else {
        0
    };

    // Preserve merged cell ranges lying wholly within header or a contiguous block of kept rows.
    // Use precomputed `run_end` for O(1) contiguity checks per merge and sort+sweep for overlaps.
    if is_cancelled(cancel) {
        return Err(cancelled_guard_error());
    }
    touch_progress(progress);
    let contiguous_dst_span = |r_lo: u32, r_hi: u32| -> Option<(u32, u32)> {
        let &dst_r1 = src_to_dst.get(&r_lo)?;
        if r_hi < r_lo || run_end[dst_r1 as usize] < r_hi {
            return None;
        }
        Some((dst_r1, dst_r1 + (r_hi - r_lo)))
    };
    let mut cand_merges: Vec<(u32, u32, u32, u32)> = Vec::new();
    for (idx, &(r1, c1, r2, c2)) in src_sh.merges.iter().enumerate() {
        if idx & 255 == 0 && is_cancelled(cancel) {
            return Err(cancelled_guard_error());
        }
        #[cfg(test)]
        filtered_export_test_hooks::record_merge_probe(cancel);
        let (r_lo, r_hi) = (r1.min(r2), r1.max(r2));
        let (c_lo, c_hi) = (c1.min(c2), c1.max(c2));
        let Some((dst_r1, dst_r2)) = contiguous_dst_span(r_lo, r_hi) else {
            continue;
        };
        cand_merges.push((dst_r1, c_lo, dst_r2, c_hi));
    }
    if is_cancelled(cancel) {
        return Err(cancelled_guard_error());
    }
    cand_merges.sort_unstable_by_key(|&(r1, c1, r2, c2)| (r1, c1, r2, c2));
    let mut dst_merges: Vec<(u32, u32, u32, u32)> = Vec::with_capacity(cand_merges.len());
    let mut active_merges: Vec<(u32, u32, u32, u32)> = Vec::new();
    for (idx, cand) in cand_merges.into_iter().enumerate() {
        if idx & 255 == 0 && is_cancelled(cancel) {
            return Err(cancelled_guard_error());
        }
        active_merges.retain(|m| m.2 >= cand.0);
        if active_merges
            .iter()
            .any(|m| m.1 <= cand.3 && cand.1 <= m.3)
        {
            continue;
        }
        active_merges.push(cand);
        dst_merges.push(cand);
    }
    if !dst_merges.is_empty() {
        dst_sh.merges = dst_merges.into();
        dst_sh.merges_dirty = true;
    }

    // Copy floating pictures anchored within kept rows, opening the source ZIP archive AT MOST ONCE.
    let mut floating_copied = 0usize;
    if include_images {
        let mut media_archive: Option<Option<sheetcore::pic::MediaZipSource>> = None;
        let mut media_cache: HashMap<String, Arc<Vec<u8>>> = HashMap::new();
        for (pic_idx, pic) in src_sh.pictures.iter().chain(staged).enumerate() {
            if pic_idx & 63 == 0 {
                if is_cancelled(cancel) {
                    return Err(cancelled_guard_error());
                }
                touch_progress(progress);
            }
            let (r1, c1, r2, c2) = pic.rect;
            let new_rect = if r1 == r2 {
                // Single-row anchor (e.g. fit="contain" with positive dy2 > dy1)
                let Some(&dst_r) = src_to_dst.get(&r1) else {
                    continue;
                };
                (dst_r, c1, dst_r, c2)
            } else if r2 > r1 && pic.off[3] == 0 {
                // Half-open [r1, r2) spans visual rows r1..=(r2 - 1)
                let Some((dst_r1, _)) = contiguous_dst_span(r1, r2 - 1) else {
                    continue;
                };
                (dst_r1, c1, dst_r1 + (r2 - r1), c2)
            } else if r2 > r1 {
                // Inclusive multi-row range r1..=r2 (positive dy2 in row r2)
                let Some((dst_r1, dst_r2)) = contiguous_dst_span(r1, r2) else {
                    continue;
                };
                (dst_r1, c1, dst_r2, c2)
            } else {
                continue;
            };

            let Some(bytes) = load_picture_bytes_cached(
                src_wb,
                pic,
                &mut media_archive,
                &mut media_cache,
            ) else {
                return Err(guard_err(
                    HostExcType::RuntimeError,
                    format!("无法读取所选图片 {}，请恢复源文件或选择不含图片导出", crate::cell_name(r1, c1)),
                ));
            };
            let part = sheetcore::pic_write::memory_part(&bytes, &pic.ext);
            dst_sh.pictures.push(sheetcore::pic::Picture {
                rect: new_rect,
                off: pic.off,
                placement: pic.placement,
                part,
                data: Some(bytes),
                ext: pic.ext.clone(),
                name: pic.name.clone(),
                rot_deg: pic.rot_deg,
                flip_h: pic.flip_h,
                flip_v: pic.flip_v,
                crop: pic.crop,
            });
            floating_copied += 1;
        }
        if !dst_sh.pictures.is_empty() {
            dst_sh.pictures_dirty = true;
        }
    }

    dst_sh.edited = true;
    out_wb.sheets.push(dst_sh);

    if is_cancelled(cancel) {
        return Err(cancelled_guard_error());
    }
    touch_progress(progress);
    let tmp = TempFileGuard::reserve("xlsx")?;
    let _ = std::fs::remove_file(tmp.path());
    sheetcore::xlsx::save_atomic(tmp.path(), &out_wb).map_err(|e| {
        let clean = tmp.sanitize(&e.to_string(), rel_path);
        guard_err(
            HostExcType::RuntimeError,
            format!("failed to generate filtered xlsx '{rel_path}': {clean}"),
        )
    })?;
    if is_cancelled(cancel) {
        return Err(cancelled_guard_error());
    }
    touch_progress(progress);
    let created = output_dir.write_new_file_from_path(rel_path, tmp.path())?;
    let images_copied = floating_copied + out_wb.cell_images.len() + native_copied;

    Ok(FilteredXlsxExportReceipt {
        created,
        sheet_name,
        rows_written: kept_rows.len(),
        formulas_as_values,
        images_copied,
    })
}

fn load_picture_bytes_cached(
    wb: &Workbook,
    pic: &sheetcore::pic::Picture,
    archive_slot: &mut Option<Option<sheetcore::pic::MediaZipSource>>,
    cache: &mut HashMap<String, Arc<Vec<u8>>>,
) -> Option<Arc<Vec<u8>>> {
    if let Some(data) = pic.data.as_ref() {
        return Some(Arc::clone(data));
    }
    if pic.part.is_empty() {
        return None;
    }
    if let Some(cached) = cache.get(&pic.part) {
        return Some(Arc::clone(cached));
    }
    let archive = archive_slot
        .get_or_insert_with(|| wb.open_media_zip_source())
        .as_mut()?;
    let max_bytes = MAX_IMAGE_FILE_BYTES.max(64 * 1024 * 1024);
    let bytes = Arc::new(archive.read_part(&pic.part, max_bytes)?);
    cache.insert(pic.part.clone(), Arc::clone(&bytes));
    Some(bytes)
}

fn load_picture_bytes(wb: &Workbook, pic: &sheetcore::pic::Picture) -> Option<Arc<Vec<u8>>> {
    if let Some(data) = pic.data.as_ref() {
        return Some(Arc::clone(data));
    }
    if !pic.part.is_empty()
        && let Some(path) = wb.decrypted.as_deref().or(wb.path.as_deref())
    {
        return sheetcore::pic::read_part(path, &pic.part).map(Arc::new);
    }
    None
}

fn find_sheet_image_bytes(
    wb: &Workbook,
    sheet_idx: usize,
    index_or_cell: &JsonValue,
    extra_pictures: &[&sheetcore::pic::Picture],
) -> Result<Arc<Vec<u8>>, GuardError> {
    let sh = wb.sheet(sheet_idx);
    if let Some(idx) = index_or_cell.as_i64() {
        if idx < 0 {
            return Err(guard_err(
                HostExcType::IndexError,
                "image index must be >= 0",
            ));
        }
        let pic = sh
            .pictures
            .iter()
            .chain(extra_pictures.iter().copied())
            .nth(idx as usize)
            .ok_or_else(|| {
                guard_err(
                    HostExcType::FileNotFoundError,
                    format!(
                        "no image at index {idx} on sheet '{}' (count: {})",
                        sh.name,
                        sh.pictures.len() + extra_pictures.len()
                    ),
                )
            })?;
        return load_picture_bytes(wb, pic).ok_or_else(|| {
            guard_err(
                HostExcType::RuntimeError,
                format!("unable to read image payload at index {idx}"),
            )
        });
    }

    let coord = if let Some(s) = index_or_cell.as_str() {
        parse_a1_checked(s).ok_or_else(|| {
            guard_err(
                HostExcType::ValueError,
                format!("invalid cell address for export_sheet_image: '{s}'"),
            )
        })?
    } else if let Some(arr) = index_or_cell.as_array() {
        if arr.len() != 2 {
            return Err(guard_err(
                HostExcType::ValueError,
                "cell coordinate must be [row, col] (1-based)",
            ));
        }
        let r = arr[0]
            .as_i64()
            .filter(|&r| (1..=1_048_576).contains(&r))
            .ok_or_else(|| guard_err(HostExcType::ValueError, "row must be 1..=1048576"))?
            as u32
            - 1;
        let c = parse_col_0based(&arr[1]).map_err(|m| guard_err(HostExcType::ValueError, m))?;
        (r, c)
    } else {
        return Err(guard_err(
            HostExcType::TypeError,
            "index_or_cell must be a non-negative integer, A1 string (e.g. 'B2'), or [row, col]",
        ));
    };

    let (r, c) = coord;
    // 1. Exact top-left anchor match on floating pictures
    if let Some(pic) = sh
        .pictures
        .iter()
        .chain(extra_pictures.iter().copied())
        .find(|p| p.rect.0 == r && p.rect.1 == c)
    {
        return load_picture_bytes(wb, pic).ok_or_else(|| {
            guard_err(
                HostExcType::RuntimeError,
                format!("unable to read anchored image at {}", crate::cell_name(r, c)),
            )
        });
    }
    // 2. Containing anchor rect match on floating pictures
    if let Some(pic) = sh
        .pictures
        .iter()
        .chain(extra_pictures.iter().copied())
        .find(|p| {
        let r_in = if p.rect.2 == p.rect.0 || p.off[3] > 0 {
            r >= p.rect.0 && r <= p.rect.2
        } else {
            r >= p.rect.0 && r < p.rect.2
        };
        let c_in = if p.rect.3 == p.rect.1 || p.off[2] > 0 {
            c >= p.rect.1 && c <= p.rect.3
        } else {
            c >= p.rect.1 && c < p.rect.3
        };
        r_in && c_in
    }) {
        return load_picture_bytes(wb, pic).ok_or_else(|| {
            guard_err(
                HostExcType::RuntimeError,
                format!("unable to read image covering {}", crate::cell_name(r, c)),
            )
        });
    }
    // 3. Embedded WPS cell image (DISPIMG formula asset)
    if let Some(cell) = sh.get(r, c)
        && let Some(formula) = cell.formula.as_deref()
        && let Some(spec) = sheetcore::cell_images::resolve(wb, sheet_idx, r, c, formula)
        && !spec.remote
        && let Some(asset) = wb.cell_images.get(&spec.source)
    {
        return Ok(sheetcore::picture_origin::strip_shared(&asset.data));
    }

    Err(guard_err(
        HostExcType::FileNotFoundError,
        format!(
            "no image found at {} on sheet '{}'",
            crate::cell_name(r, c),
            sh.name
        ),
    ))
}

/// Export an anchored or embedded image from the current workbook into the Create-Only output dir.
#[allow(dead_code)]
pub fn export_sheet_image_file(
    output_dir: &mut CreateOnlyOutputDir,
    wb: &Workbook,
    sheet_idx: usize,
    rel_path: &str,
    index_or_cell: &JsonValue,
) -> Result<(CreatedOutputFile, String), GuardError> {
    export_sheet_image_file_with_extra_pictures(
        output_dir,
        wb,
        sheet_idx,
        rel_path,
        index_or_cell,
        &[],
    )
}

/// Same as [`export_sheet_image_file`], also searching staged pictures not yet committed to `wb`.
pub(crate) fn export_sheet_image_file_with_extra_pictures(
    output_dir: &mut CreateOnlyOutputDir,
    wb: &Workbook,
    sheet_idx: usize,
    rel_path: &str,
    index_or_cell: &JsonValue,
    extra_pictures: &[&sheetcore::pic::Picture],
) -> Result<(CreatedOutputFile, String), GuardError> {
    let norm_rel = output_dir.validate_new_path(rel_path)?;
    let ext = virtual_ext_lower(&norm_rel);
    let Some((target_fmt, norm_ext)) = parse_target_image_format(&ext) else {
        return Err(guard_err(
            HostExcType::ValueError,
            format!(
                "export_sheet_image requires an image extension (png/jpg/jpeg/gif/bmp/webp), got '.{ext}'"
            ),
        ));
    };

    let raw_bytes = find_sheet_image_bytes(wb, sheet_idx, index_or_cell, extra_pictures)?;
    let reader = image::ImageReader::new(Cursor::new(raw_bytes.as_slice()))
        .with_guessed_format()
        .map_err(|_| {
            guard_err(
                HostExcType::RuntimeError,
                "failed to inspect workbook image format",
            )
        })?;
    let src_fmt = reader.format();

    let out_bytes = if src_fmt == Some(target_fmt) {
        raw_bytes
    } else {
        let mut decoded = reader.decode().map_err(|_| {
            guard_err(
                HostExcType::RuntimeError,
                "failed to decode workbook image for conversion",
            )
        })?;
        decoded.apply_orientation(crate::image_cache::image_orientation(&raw_bytes));
        if target_fmt == ImageFormat::Jpeg {
            let mut buf = Vec::new();
            let enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, 90);
            decoded
                .to_rgb8()
                .write_with_encoder(enc)
                .map_err(|_| {
                    guard_err(
                        HostExcType::RuntimeError,
                        "failed to encode exported JPEG image",
                    )
                })?;
            Arc::new(buf)
        } else {
            let mut cursor = Cursor::new(Vec::new());
            decoded.write_to(&mut cursor, target_fmt).map_err(|_| {
                guard_err(
                    HostExcType::RuntimeError,
                    format!("failed to encode exported {norm_ext} image"),
                )
            })?;
            Arc::new(cursor.into_inner())
        }
    };

    let created = output_dir.write_new_file(rel_path, &out_bytes)?;
    Ok((created, norm_ext.to_owned()))
}

#[cfg(test)]
mod perf_tests {
    use super::*;
    use crate::ai_sandbox::fs_guard::OutputDirSpec;
    use crate::ai_sandbox::protocol::MountSpec;
    use crate::test_env::TestEnv;

    #[test]
    fn preview_table_sparse_slots_page_before_expansion_and_keep_analysis_whole() {
        use crate::ai_sandbox::protocol::{HostResponse, ParentMsg, write_frame};
        let env = TestEnv::new("preview-table-sparse");
        let input = env.path("input");
        std::fs::create_dir_all(&input).unwrap();
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(11.0), formula: None });
        wb.sheets[0].set(1199, 499, Cell { value: Value::Number(22.0), formula: None });
        sheetcore::xlsx::save_atomic(&input.join("sparse.xlsx"), &wb).unwrap();
        let mut mounts = ReadOnlyMounts::from_specs(&[MountSpec {
            virtual_path: "/input".into(),
            host_path: input,
        }]).unwrap();
        let path = "/input/sparse.xlsx";
        let value = read_table_json(&mut mounts, path, None, 1200, 500).unwrap();
        assert_eq!(value["total_rows"], 1200);
        assert_eq!(value["total_cols"], 500);
        assert_eq!(value["rows"][0][0], 11);
        let slots = PreviewBudget::new("S", &["S"]).unwrap().slots;
        let height = 1200.min(slots / 501);
        assert_eq!(value["rows"].as_array().unwrap().len(), height);
        if height == 1200 {
            assert_eq!(value["rows"][1199][499], 22);
            assert_eq!(value["truncated"], false);
            assert_eq!(value["next_offset"], JsonValue::Null);
        } else {
            assert_eq!(value["next_offset"], height);
        }
        let reply = ParentMsg::HostReply { id: u64::MAX, result: HostResponse::ok(value) };
        let mut frame = Vec::new();
        write_frame(&mut frame, &reply).unwrap();
        assert!(frame.len() <= MAX_IPC_LINE_BYTES);
        let err = read_table_impl(&mut mounts, path, None, 50_000, 500, None, None, true, None)
            .unwrap_err();
        assert!(err.message.contains("50 万格"));

        // Reduce the page budget, not the sparse rectangle. Only two row
        // arrays and their 1000 cells fit, even when 6.75M cells are requested.
        let sh = &mut wb.sheets[0];
        sh.set(13_499, 499, Cell { value: Value::Number(33.0), formula: None });
        let read = |offset, slots| TablePage { offset, col_offset: 0 }.workbook_rows(
            sh, (0, 0), (13_500, 500), (50_000, 500),
            PreviewBudget { wire: MAX_IPC_LINE_BYTES, slots }, None, None,
        ).unwrap();
        let head = read(0, 1002);
        assert_eq!(head.len(), 2);
        assert_eq!(read(0, 1001).len(), 1);
        assert_eq!(head[1].as_array().unwrap().len(), 500);
        let mut metadata = json!({});
        TablePage::default().finish(&mut metadata, (1, 1), 13_500, 500, 500, head.len());
        assert_eq!(metadata["truncated"], true);
        assert!(metadata["warning"].as_str().unwrap().contains("next_offset"));
        assert_eq!(metadata["next_offset"], 2);
        assert_eq!(metadata["next_col_offset"], JsonValue::Null);
        let tail = read(13_499, 501);
        assert_eq!(tail.len(), 1);
        assert_eq!(tail[0][499], 33);
    }

    #[test]
    fn preview_table_counts_escaped_reply_bytes_and_rejects_partial_first_row() {
        use crate::ai_sandbox::protocol::{HostResponse, ParentMsg, write_frame};
        let _env = TestEnv::new("preview-table-escaped");
        let mut text = (0u8..=31).map(char::from).collect::<String>();
        text.push_str("中文😀\"\\");
        let mut sh = Sheet::new("S");
        sh.set(0, 0, Cell { value: Value::Text(text.clone().into()), formula: None });
        sh.set(0, 1, Cell { value: Value::Bool(true), formula: None });
        sh.set(0, 2, Cell { value: Value::Number(-0.125), formula: None });
        sh.set(1, 3, Cell { value: Value::Number(7.0), formula: None });
        let row = json!([text, true, -0.125, null]);
        let wire = serde_json::to_vec(&row).unwrap().len();
        let read = |wire| TablePage::default().workbook_rows(
            &sh, (0, 0), (2, 4), (2, 4), PreviewBudget { wire, slots: 10 }, None, None,
        );
        let first = read(wire).unwrap();
        assert_eq!(first, [row]);
        assert!(read(wire - 1).unwrap_err().message.contains("offset=0"));
        let second = serde_json::to_vec(&json!([null, null, null, 7])).unwrap().len();
        assert_eq!(read(wire + second).unwrap().len(), 1, "inter-row comma");
        assert_eq!(read(wire + second + 1).unwrap().len(), 2);
        let names = ["S", text.as_str()];
        let remaining = PreviewBudget::new(&text, &names).unwrap().wire;
        let charged = MAX_IPC_LINE_BYTES - TABLE_FRAME_RESERVE - remaining;
        assert_eq!(charged, serde_json::to_vec(&text).unwrap().len() + serde_json::to_vec(&names).unwrap().len());
        let mut value = json!({
            "sheet": text, "sheets": names, "rows": first,
            "total_rows": usize::MAX, "total_cols": usize::MAX,
        });
        let page = TablePage { offset: usize::MAX - 2, col_offset: usize::MAX - 5 };
        page.finish(&mut value, (1, 1), usize::MAX, usize::MAX, 4, first.len());
        let mut frame = Vec::new();
        write_frame(&mut frame, &ParentMsg::HostReply {
            id: u64::MAX, result: HostResponse::ok(value),
        }).unwrap();
        assert!(frame.len() <= TABLE_FRAME_RESERVE + charged + wire);

        let csv = format!("\"{}\",b\n\nnext,c,d\n", text.replace('"', "\"\""));
        let csv_wire = serde_json::to_vec(&json!([text, "b"])).unwrap().len();
        let scan = |offset, wire| parse_csv_bounded(
            &csv, ',', 10, 2, TablePage { offset, col_offset: 0 },
            PreviewBudget { wire, slots: 6 }, None, None,
        );
        let (rows, height, width) = scan(0, csv_wire).unwrap();
        assert_eq!((height, width), (3, 3));
        assert_eq!(rows, [json!([text, "b"])]);
        assert!(scan(0, csv_wire - 1).unwrap_err().message.contains("max_cols"));
        assert_eq!(scan(1, 4).unwrap().0, [json!([""])]);
        assert_eq!(scan(1, csv_wire).unwrap().0, [json!([""]), json!(["next", "c"])]);
        assert_eq!(scan(2, csv_wire).unwrap().0, [json!(["next", "c"])]);
        let cancel = SandboxCancel::new();
        cancel.cancel();
        let err = parse_csv_bounded(&csv, ',', 10, 2, TablePage::default(),
            PreviewBudget::new("S", &["S"]).unwrap(), None, Some(&cancel)).unwrap_err();
        assert!(err.message.contains("cancelled"));
    }

    #[test]
    fn preview_csv_pages_keep_analysis_rows_across_blanks_and_quoted_newlines() {
        let env = TestEnv::new("preview-csv-row-positions");
        let input = env.path("input");
        std::fs::create_dir_all(&input).unwrap();
        let csv = "item,amount\r\n\r\n\"A,\r\nB\",19\r\n\"\"\r\nnext,23\r\n";
        std::fs::write(input.join("records.csv"), csv).unwrap();
        let mut mounts = ReadOnlyMounts::from_specs(&[MountSpec {
            virtual_path: "/input".into(),
            host_path: input,
        }]).unwrap();
        let path = "/input/records.csv";
        let all = read_table_impl(&mut mounts, path, None, 5, 2, None, None, true, None).unwrap();
        assert_eq!(all["rows"], json!([
            ["item", "amount"], [""], ["A,\r\nB", "19"], [""], ["next", "23"],
        ]));
        let mut joined = vec![Vec::new(); 5];
        for col_offset in [0, 1] {
            for offset in [0, 2, 4] {
                let page = read_table_impl_cached(
                    &mut mounts, path, None, 2, 1, None, None,
                    Some(TablePage { offset, col_offset }), None, None,
                ).unwrap();
                assert_eq!(page["total_rows"], 5);
                assert_eq!(page["total_cols"], 2);
                assert_eq!(page["start_row"], offset + 1);
                assert_eq!(page["start_col"], col_offset + 1);
                assert_eq!(page["next_offset"], json!((offset < 4).then_some(offset + 2)));
                assert_eq!(page["next_col_offset"], json!((col_offset == 0).then_some(1)));
                let rows = page["rows"].as_array().unwrap();
                assert_eq!(rows.len(), (5 - offset).min(2));
                for (dr, row) in rows.iter().enumerate() {
                    let cells = row.as_array().unwrap();
                    // A short record must still occupy its row on the right-hand page.
                    let empty_tail = col_offset == 1 && dr == 1;
                    assert_eq!(cells.len(), usize::from(!empty_tail));
                    joined[offset + dr].extend_from_slice(cells);
                }
            }
        }
        assert_eq!(json!(joined), all["rows"]);
    }

    fn filter_destination(env: &TestEnv) -> (std::path::PathBuf, CreateOnlyOutputDir) {
        let out=env.path("filtered");
        std::fs::create_dir_all(&out).unwrap();
        let guard=CreateOnlyOutputDir::new(OutputDirSpec::new_lazy(out.clone())).unwrap();
        (out,guard)
    }

    fn filtered_amount_source() -> Workbook {
        use crate::test_env::FixtureSheets as _;
        let mut w=Workbook::new_blank();
        let s=w.fixture_sheet_mut(0);
        s.name="Ledger".into();
        for (r,c,v) in [(0,0,"区域"),(0,1,"金额"),(1,0,"甲"),(2,0,"乙")] {
            s.set(r,c,Cell{value:Value::text(v),formula:None});
        }
        for (r,n) in [(1,10.),(2,20.)] {
            s.set(r,1,Cell{value:Value::Number(n),formula:None});
        }
        w
    }

    #[test]
    fn filtered_database_requires_the_implicit_condition_rows_or_explicit_values() {
        use crate::test_env::FixtureSheets as _;
        let env=TestEnv::new("filter-db-condition");
        let (out,mut guard)=filter_destination(&env);
        let mut w=filtered_amount_source();
        let sh=w.fixture_sheet_mut(0);
        sh.set(0,4,Cell{value:Value::text("Condition"),formula:None});
        for (r,n) in [(4,1.),(5,1.),(6,0.)] {
            sh.set(r,2,Cell{value:Value::Number(n),formula:None});
        }
        sh.set(1,4,Cell{value:Value::Empty,formula:Some("=C5>0".into())});
        sh.set(0,6,Cell{value:Value::Empty,formula:Some("=DSUM(A1:B3,2,E1:E2)".into())});
        sheetcore::formula::recalc_all_force(&mut w);
        assert_eq!(w.sheet(0).value(0,6),Value::Number(30.));
        for (file,rows,values) in [
            ("intact.xlsx",&[1,2,3,5,6,7][..],false),
            ("snapshot.xlsx",&[1,2,3,5,7][..],true),
            ("gap.xlsx",&[1,2,3,5,7][..],false),
        ] {
            let save=export_filtered_xlsx_file(&mut guard,&w,0,std::iter::empty(),file,rows,0,true,values,None);
            let path=out.join(file);
            if file=="gap.xlsx" {
                assert!(save.is_err());
                assert!(!path.exists());
                continue;
            }
            assert_eq!(save.unwrap().formulas_as_values,0);
            let mut b=sheetcore::xlsx::load(&path).unwrap();
            assert_eq!(b.sheet(0).formula_of(0,6).is_some(),!values);
            assert_eq!(b.sheet(0).value(0,6),Value::Number(30.));
            sheetcore::formula::recalc_all_force(&mut b);
            assert_eq!(b.sheet(0).value(0,6),Value::Number(30.));
        }
    }

    #[test]
    fn filtered_pivot_formula_requires_a_model_even_with_its_visible_anchor() {
        use sheetcore::pivot::{Agg,GroupBy};
        use sheetcore::pivot_engine::{PivotTableModel,compute_table_with_styles,write_table_styled};
        use sheetcore::pivot_multi::{AxisField,PivotLayout,PivotSpec2,ShowAs,ValueField};
        use crate::test_env::FixtureSheets as _;
        let env=TestEnv::new("filter-pivot-source");
        let (out,mut guard)=filter_destination(&env);
        let mut w=filtered_amount_source();
        let spec=PivotSpec2{
            source:(0,0,2,1),rows:vec![AxisField{col:0,group:GroupBy::None}],
            cols:vec![],values:vec![ValueField{col:1,agg:Agg::Sum,label:None,
                show_as:ShowAs::Normal,base:None}],filters:vec![],layout:PivotLayout::default()
        };
        let mut model=PivotTableModel::new("Pivot1".into(),"Ledger".into(),None,0,(0,6),spec);
        let comp=compute_table_with_styles(w.sheet(0),&w.styles,&model);
        let mut styles=w.styles.clone();
        model.rect=write_table_styled(w.fixture_sheet_mut(0),&mut styles,model.anchor,&comp,&model);
        w.styles=styles;
        model.last_meta=comp.meta;
        w.pivots.push(model);
        w.fixture_sheet_mut(0).set(0,3,Cell{value:Value::Empty,
            formula:Some(r#"=GETPIVOTDATA("金额",$G$1)"#.into())});
        sheetcore::formula::recalc_all_force(&mut w);
        assert_eq!(w.sheet(0).value(0,3),Value::Number(30.));
        let rows=&[1,2,3,4,5];
        let path="pivot.xlsx";
        let save=export_filtered_xlsx_file(&mut guard,&w,0,std::iter::empty(),path,rows,0,false,false,None);
        assert!(save.is_err() && !out.join(path).exists());
        export_filtered_xlsx_file(&mut guard,&w,0,std::iter::empty(),path,rows,0,false,true,None).unwrap();
        let mut disk=sheetcore::xlsx::load(&out.join(path)).unwrap();
        sheetcore::formula::recalc_all_force(&mut disk);
        assert!(disk.sheet(0).formula_of(0,3).is_none());
        assert_eq!(disk.sheet(0).value(0,3),Value::Number(30.));
    }

    #[test]
    fn filtered_selected_picture_needs_bytes_only_for_a_selected_anchor() {
        use crate::test_env::FixtureSheets as _;
        let env=TestEnv::new("filter-picture");
        let (out,mut guard)=filter_destination(&env);
        let mut w=filtered_amount_source();
        let sh=w.fixture_sheet_mut(0);
        sh.pictures.push(sheetcore::pic::Picture {
            rect:(0,2,1,3),part:"xl/media/image1.png".into(),data:None,
            ext:"png".into(),name:"Receipt".into(),..Default::default()
        });
        for (file,rows,images) in [
            ("off.xlsx", &[1],false), ("outside.xlsx",&[2],true), ("missing.xlsx",&[1],true)
        ] {
            let result=export_filtered_xlsx_file(&mut guard,&w,0,std::iter::empty(),file,rows,0,images,true,None);
            if file=="missing.xlsx" {
                assert!(result.is_err() && !out.join(file).exists());
            } else {
                assert_eq!(result.unwrap().images_copied,0);
            }
        }
        let rgb=image::RgbaImage::from_pixel(8,8,image::Rgba([19,50,90,255]));
        let mut buf=std::io::Cursor::new(Vec::new());
        rgb.write_to(&mut buf,image::ImageFormat::Png).unwrap();
        w.fixture_sheet_mut(0).pictures[0].data=Some(std::sync::Arc::new(buf.into_inner()));
        let ok=export_filtered_xlsx_file(&mut guard,&w,0,std::iter::empty(),"missing.xlsx",&[1],0,true,true,None);
        assert_eq!(ok.unwrap().images_copied,1);
        let disk=sheetcore::xlsx::load(&out.join("missing.xlsx")).unwrap();
        assert_eq!(disk.sheet(0).pictures.len(),1);
    }

    #[test]
    fn filtered_export_47_counts_style_only_cells_once_even_when_the_format_is_general() {
        use crate::test_env::FixtureSheets as _;
        let env = TestEnv::new("filter-sparse-limit");
        let out = env.path("out");
        std::fs::create_dir_all(&out).unwrap();
        let mut guard = CreateOnlyOutputDir::new(OutputDirSpec::new_lazy(out.clone())).unwrap();
        let mut w = Workbook::new_blank();
        let percent = w.styles.intern(sheetcore::style::CellStyle {
            format: "0%".into(),
            ..Default::default()
        });
        let sh = w.fixture_sheet_mut(0);
        const COLS: u32 = 200;
        let h = MAX_XLSX_EXPORT_CELLS as u32 / COLS;
        assert_eq!(h * COLS, MAX_XLSX_EXPORT_CELLS as u32);
        for r in 0..h {
            sh.row_styles.insert(r, percent);
            for c in 0..COLS {
                sh.set_style(r, c, 0);
            }
        }
        sh.row_styles_dirty = true;
        sh.set(
            0,
            0,
            Cell {
                value: Value::Number(0.5),
                formula: None,
            },
        );
        let rows = (2..=h).collect::<Vec<_>>();
        let accepted = "at-limit.xlsx";
        export_filtered_xlsx_file_cancelable(
            &mut guard,
            &w,
            0,
            std::iter::empty(),
            accepted,
            &rows,
            1,
            false,
            false,
            None,
            None,
        )
        .unwrap();
        let disk = sheetcore::xlsx::load(&out.join(accepted)).unwrap();
        for (row, col) in [(0, 0), (h - 1, COLS - 1)] {
            let id = disk.sheet(0).explicit_style_of(row, col).expect("General");
            assert!(
                disk.styles.get(id).format.is_empty()
                    || sheetcore::style::is_general_format_code(&disk.styles.get(id).format)
            );
        }
        assert_eq!(
            disk.styles
                .get(disk.sheet(0).style_of(h - 1, COLS + 1))
                .format,
            "0%"
        );
        assert_eq!(disk.display_cell(0, 0, 0), "0.5");
        assert_eq!(disk.sheet(0).value(0, 0), Value::Number(0.5));
        w.fixture_sheet_mut(0).set_style(h - 1, COLS, 0);
        let error = export_filtered_xlsx_file_cancelable(
            &mut guard,
            &w,
            0,
            std::iter::empty(),
            "too-many.xlsx",
            &rows,
            1,
            false,
            false,
            None,
            None,
        )
        .err()
        .expect("style-only cell must count");
        assert!(
            error.message.contains("maximum cell limit"),
            "{}",
            error.message
        );
        assert!(!out.join("too-many.xlsx").exists());
    }

    #[test]
    fn filtered_export_46_freezes_a_selected_table_tail_before_recalculation() {
        use crate::test_env::FixtureSheets as _;
        let env = TestEnv::new("table-tail-filter");
        let out = env.path("out");
        std::fs::create_dir_all(&out).unwrap();
        let mut guard = CreateOnlyOutputDir::new(OutputDirSpec::new_lazy(out.clone())).unwrap();
        let mut w = Workbook::new_blank();
        let sh = w.fixture_sheet_mut(0);
        sh.set(
            0,
            0,
            Cell {
                value: Value::Number(1.),
                formula: None,
            },
        );
        sh.set(
            0,
            3,
            Cell {
                value: Value::Number(10.),
                formula: Some("=A1*10".into()),
            },
        );
        for r in 1..=2 {
            sh.set(
                r,
                2,
                Cell {
                    value: Value::Number(3. * r as f64),
                    formula: None,
                },
            );
            sh.set(
                r,
                3,
                Cell {
                    value: Value::Number(30. * r as f64),
                    formula: Some("=TABLE(,A1)".into()),
                },
            );
        }
        sh.arrays
            .push((sheetcore::CellRef::new(1, 3), (1, 3, 2, 3)));
        for (name, rows) in [("tail", &[3][..]), ("both", &[2, 3][..])] {
            let file = format!("table46-{name}.xlsx");
            let receipt = export_filtered_xlsx_file_cancelable(
                &mut guard,
                &w,
                0,
                std::iter::empty(),
                &file,
                rows,
                1,
                false,
                false,
                None,
                None,
            )
            .unwrap();
            assert_eq!(receipt.formulas_as_values, rows.len());
            let path = out.join(file);
            let mut copy = sheetcore::xlsx::load(&path).unwrap();
            sheetcore::formula::recalc_all_force(&mut copy);
            let s = copy.sheet(0);
            assert!(s.arrays.is_empty());
            for (i, &r) in rows.iter().enumerate() {
                let at = i as u32 + 1;
                assert_eq!(s.value(at, 3), Value::Number(30. * (r - 1) as f64));
                assert!(s.formula_of(at, 3).is_none());
            }
            env.retain_xlsx(&format!("table46-{name}"), &path);
        }
    }

    #[test]
    fn filtered_export_46_47_keeps_full_outputs_and_explicit_general() {
        use crate::test_env::FixtureSheets as _;
        use sheetcore::{CellRef, formula::recalc_all_force, style::CellStyle};
        let env = TestEnv::new("filtered-46-47");
        let out = env.path("out");
        std::fs::create_dir_all(&out).unwrap();
        let mut guard = CreateOnlyOutputDir::new(OutputDirSpec::new_lazy(out.clone())).unwrap();
        for axis in ["row", "col"] {
            let mut w = Workbook::new_blank();
            let percent = w.styles.intern(CellStyle {
                format: "0%".into(),
                ..Default::default()
            });
            let sh = w.fixture_sheet_mut(0);
            sh.set(
                0,
                0,
                Cell {
                    value: Value::text("amount"),
                    formula: None,
                },
            );
            sh.set(
                1,
                0,
                Cell {
                    value: Value::Empty,
                    formula: Some("=SEQUENCE(2)".into()),
                },
            );
            if axis == "row" {
                sh.row_styles.insert(1, percent);
                sh.row_styles_dirty = true;
            } else {
                sh.col_styles.insert(1, percent);
                sh.col_styles_dirty = true;
            }
            sh.set(
                1,
                1,
                Cell {
                    value: Value::Number(2.0),
                    formula: None,
                },
            );
            sh.set_style(1, 1, 0);
            recalc_all_force(&mut w);
            assert!(w.sheet(0).input_state(2, 0).is_spill_tail());
            for (id, rows, keep, snapshot) in [
                ("both", &[2, 3][..], true, false),
                ("anchor", &[2][..], false, false),
                ("tail", &[3][..], false, false),
                ("reordered", &[3, 2][..], false, false),
                ("gap", &[2, 4, 3][..], false, false),
                ("values", &[2, 3][..], false, true),
            ] {
                let key = format!("filtered46-{axis}-{id}");
                let name = format!("{key}.xlsx");
                let receipt = export_filtered_xlsx_file_cancelable(
                    &mut guard,
                    &w,
                    0,
                    std::iter::empty(),
                    &name,
                    rows,
                    1,
                    false,
                    snapshot,
                    None,
                    None,
                )
                .unwrap();
                assert_eq!(receipt.rows_written, rows.len() + 1);
                assert_eq!(
                    receipt.formulas_as_values,
                    usize::from(!keep && !snapshot && rows.contains(&2))
                );
                let path = out.join(&name);
                let mut disk = sheetcore::xlsx::load(&path).unwrap();
                let check = |disk: &Workbook| {
                    let sh = disk.sheet(0);
                    for (index, &src) in rows.iter().enumerate() {
                        let r = index as u32 + 1;
                        let expected = if src == 4 {
                            Value::Empty
                        } else {
                            Value::Number((src - 1) as f64)
                        };
                        assert_eq!(sh.value(r, 0), expected, "{key} A{}", r + 1);
                        assert_eq!(sh.formula_of(r, 0).is_some(), keep && src == 2);
                        assert_eq!(sh.spilled.contains(&CellRef::new(r, 0)), keep && src == 3);
                        if src == 2 {
                            let id = sh
                                .explicit_style_of(r, 1)
                                .expect("B must override the axis");
                            assert!(
                                disk.styles.get(id).format.is_empty()
                                    || sheetcore::style::is_general_format_code(
                                        &disk.styles.get(id).format
                                    ),
                                "{key}"
                            );
                            assert_eq!(sh.value(r, 1), Value::Number(2.0));
                            assert_eq!(disk.display_cell(0, r, 1), "2");
                        }
                    }
                    assert!(sh.value(rows.len() as u32 + 1, 0).is_empty(), "{key}");
                };
                check(&disk);
                recalc_all_force(&mut disk);
                check(&disk);
                env.retain_xlsx(&key, &path);
            }
            assert_eq!(w.sheet(0).explicit_style_of(1, 1), Some(0));
            assert!(w.sheet(0).input_state(2, 0).is_spill_tail());
        }
    }

    #[test]
    fn filtered_export_46_preserves_the_written_extent_of_a_clipped_fixed_array() {
        use crate::test_env::FixtureSheets as _;
        use sheetcore::{CellRef, formula::recalc_all_force};
        let env = TestEnv::new("filtered-46-legacy");
        let out = env.path("out");
        std::fs::create_dir_all(&out).unwrap();
        let mut guard = CreateOnlyOutputDir::new(OutputDirSpec::new_lazy(out.clone())).unwrap();
        for height in [1u32, 2] {
            let mut w = Workbook::new_blank();
            let sh = w.fixture_sheet_mut(0);
            sh.set(
                0,
                0,
                Cell {
                    value: Value::text("amount"),
                    formula: None,
                },
            );
            sh.set(
                2,
                0,
                Cell {
                    value: Value::Empty,
                    formula: Some("=SEQUENCE(4)".into()),
                },
            );
            sh.arrays.push((CellRef::new(2, 0), (2, 0, 1 + height, 0)));
            recalc_all_force(&mut w);
            for rows in [&[3][..], &[3, 4][..]] {
                let name = format!("old{height}-{}.xlsx", rows.len());
                let retained = height as usize <= rows.len();
                let receipt = export_filtered_xlsx_file_cancelable(
                    &mut guard,
                    &w,
                    0,
                    std::iter::empty(),
                    &name,
                    rows,
                    1,
                    false,
                    false,
                    None,
                    None,
                )
                .unwrap();
                assert_eq!(receipt.formulas_as_values, usize::from(!retained));
                let mut disk = sheetcore::xlsx::load(&out.join(&name)).unwrap();
                env.retain_xlsx(
                    &format!("fixed46-{height}-{}", rows.len()),
                    &out.join(&name),
                );
                recalc_all_force(&mut disk);
                let s = disk.sheet(0);
                assert_eq!(s.value(1, 0), Value::Number(1.));
                assert_eq!(s.formula_of(1, 0).is_some(), retained);
                assert_eq!(
                    s.arrays.contains(&(CellRef::new(1, 0), (1, 0, height, 0))),
                    retained
                );
                assert!(s.value(height + 1, 0).is_empty());
                if !retained {
                    assert!(s.value(2, 0).is_empty());
                }
            }
        }
    }

    #[test]
    fn perf_bounded_csv_table_wb_cache_and_cancelable_filtered_export() {
        let env = TestEnv::new("ai-io-helpers-perf");
        let in_dir = env.path("in");
        let out_dir = env.path("out");
        std::fs::create_dir_all(&in_dir).unwrap();
        std::fs::create_dir_all(&out_dir).unwrap();

        // 1) Bounded CSV scan returns exact total_rows/total_cols without allocating all rows.
        let mut csv = String::from("a,b,c,d\n");
        for i in 0..500 {
            csv.push_str(&format!("{i},v{i},\"x,{i}\",z\n"));
        }
        let (rows, total_rows, total_cols) =
            parse_csv_bounded(&csv, ',', 5, 3, TablePage::default(),
                PreviewBudget::new("S", &["S"]).unwrap(), None, None).unwrap();
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[0].as_array().unwrap().len(), 3);
        assert_eq!(total_rows, 501);
        assert_eq!(total_cols, 4);

        // 2) TableWorkbookCache hits on second sheet read of same multi-sheet XLSX.
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "S1".into();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(11.0), formula: None });
        let mut s2 = Sheet::new("S2");
        s2.set(0, 0, Cell { value: Value::Number(22.0), formula: None });
        wb.sheets.push(s2);
        let xlsx_path = in_dir.join("multi.xlsx");
        sheetcore::xlsx::save_atomic(&xlsx_path, &wb).unwrap();

        let mut mounts = ReadOnlyMounts::from_specs(&[MountSpec {
            virtual_path: "/input".into(),
            host_path: in_dir.clone(),
        }])
        .unwrap();
        let mut cache = TableWorkbookCache::default();
        let key = [7u8; 32];
        let r1 = read_table_impl_cached(
            &mut mounts,
            "/input/multi.xlsx",
            Some("S1"),
            10,
            10,
            None,
            None,
            Some(TablePage::default()),
            None,
            Some((&mut cache, key)),
        )
        .unwrap();
        let r2 = read_table_impl_cached(
            &mut mounts,
            "/input/multi.xlsx",
            Some("S2"),
            10,
            10,
            None,
            None,
            Some(TablePage::default()),
            None,
            Some((&mut cache, key)),
        )
        .unwrap();
        assert_eq!(r1["rows"][0][0].as_f64(), Some(11.0));
        assert_eq!(r2["rows"][0][0].as_f64(), Some(22.0));
        assert_eq!(cache.hits, 1, "second sheet read must hit TableWorkbookCache");

        // 3) Cancelable filtered export honors cancellation and filters across page bands.
        let mut big = Workbook::new_blank();
        big.sheets[0].set(0, 0, Cell { value: Value::Text("Header".into()), formula: None });
        big.sheets[0].set(520, 0, Cell { value: Value::Text("Page2Row".into()), formula: None });
        big.sheets[0].merges = vec![(0, 0, 0, 2), (520, 0, 520, 1)].into();
        let mut out_guard = CreateOnlyOutputDir::new(OutputDirSpec::new_lazy(out_dir.clone())).unwrap();
        let cancel = SandboxCancel::new();
        cancel.cancel();
        let cancelled = export_filtered_xlsx_file_cancelable(
            &mut out_guard,
            &big,
            0,
            std::iter::empty(),
            "cancelled.xlsx",
            &[1, 521],
            0,
            false,
            false,
            None,
            Some(&cancel),
        );
        assert!(cancelled.is_err(), "pre-cancelled export must fail fast");

        let ok = export_filtered_xlsx_file_cancelable(
            &mut out_guard,
            &big,
            0,
            std::iter::empty(),
            "kept.xlsx",
            &[1, 521],
            0,
            false,
            false,
            None,
            None,
        )
        .unwrap();
        assert_eq!(ok.rows_written, 2);
        let reloaded = sheetcore::xlsx::load(&out_dir.join("kept.xlsx")).unwrap();
        assert_eq!(reloaded.sheet(0).value(0, 0), Value::Text("Header".into()));
        assert_eq!(reloaded.sheet(0).value(1, 0), Value::Text("Page2Row".into()));
        assert_eq!(reloaded.sheet(0).merges.len(), 2);
    }

    #[test]
    fn m1_temp_file_guard_uses_private_workbook_dir_and_cleans_up_on_drop() {
        let _env = crate::test_env::TestEnv::new("m1-sandbox-private-temp");
        let guard = TempFileGuard::create_with_bytes("xlsx", b"confidential-bytes").unwrap();
        let file_path = guard.path().to_path_buf();
        let parent = file_path.parent().expect("scratch file must have parent dir").to_path_buf();

        assert!(file_path.is_file());
        assert_ne!(
            parent.as_path(),
            std::env::temp_dir().as_path(),
            "TempFileGuard must not write directly into raw %TEMP%"
        );
        let dir_name = parent
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        assert!(
            dir_name.starts_with(&format!("cellan-workbook-{}-", std::process::id())),
            "TempFileGuard parent must be private_workbook_dir(), got {dir_name}"
        );

        let sanitized = guard.sanitize(
            &format!(
                "err at {} in {} under {}",
                file_path.display(),
                parent.display(),
                std::env::temp_dir().display()
            ),
            "<file>",
        );
        assert!(!sanitized.contains(&dir_name), "sanitized message leaked scratch dir: {sanitized}");
        assert!(sanitized.contains("<file>"), "{sanitized}");

        drop(guard);
        assert!(!file_path.exists(), "TempFileGuard must delete scratch file on drop");
        assert!(!parent.exists(), "TempFileGuard must delete private scratch dir on drop");
    }
}

#[cfg(test)]
mod save_ocr_h20_tests {
    use super::*;
    use crate::ai_sandbox::fs_guard::{CreateOnlyOutputDir, OutputDirSpec};
    use crate::ai_sandbox::host_ops::WorkbookBridge;
    use sheetcore::crypto::EncryptionSettings;
    use sheetcore::model::{Cell, Value, Workbook};

    #[test]
    fn h20_capture_and_filtered_export_preserve_encryption_and_refuse_missing_host_password() {
        let env = crate::test_env::TestEnv::new("save-ocr-h20-ai-export-crypto");
        let out_dir = env.path("ai_out");
        std::fs::create_dir_all(&out_dir).unwrap();
        let mut out_guard = CreateOnlyOutputDir::new(OutputDirSpec::new_lazy(out_dir.clone()))
            .unwrap();

        let mut live = Workbook::new_blank();
        live.sheets[0].set(0, 0, Cell { value: Value::Text("机密薪酬".into()), formula: None });
        live.sheets[0].set(1, 0, Cell { value: Value::Number(99_999.0), formula: None });

        // Case A: `encryption` set on live workbook -> captured and inherited onto exported `.xlsx`.
        live.encryption = Some(EncryptionSettings::new("fin-pw-2026"));
        let calc_snap = sheetcore::sync::calc_snapshot_workbook(&live);
        assert!(calc_snap.encryption.is_none(), "precondition: calc_snapshot drops encryption");
        let captured_a = WorkbookBridge::capture_workbook(&calc_snap, &live);
        assert!(captured_a.has_open_password());
        export_filtered_xlsx_file_cancelable(
            &mut out_guard,
            &captured_a,
            0,
            std::iter::empty(),
            "enc_a.xlsx",
            &[1, 2],
            1,
            false,
            false,
            None,
            None,
        )
        .unwrap();
        let out_a = out_dir.join("enc_a.xlsx");
        assert!(
            sheetcore::crypto::is_encrypted(&out_a),
            "H20: exported filtered xlsx must inherit open password encryption"
        );
        assert!(sheetcore::xlsx::load(&out_a).is_err(), "plaintext load must fail");
        let dec_a = sheetcore::xlsx::load_with_password(&out_a, "fin-pw-2026").unwrap();
        assert_eq!(dec_a.sheet(0).value(1, 0), Value::Number(99_999.0));

        // Case B: only `source_encryption` present -> inherited onto exported `.xlsx`.
        live.encryption = None;
        live.source_encryption = Some(EncryptionSettings::new("src-pw-2026"));
        let captured_b = WorkbookBridge::capture_workbook(&calc_snap, &live);
        assert!(captured_b.source_encryption.is_some());
        export_filtered_xlsx_file_cancelable(
            &mut out_guard,
            &captured_b,
            0,
            std::iter::empty(),
            "enc_b.xlsx",
            &[1, 2],
            1,
            false,
            false,
            None,
            None,
        )
        .unwrap();
        let out_b = out_dir.join("enc_b.xlsx");
        assert!(sheetcore::crypto::is_encrypted(&out_b));
        let dec_b = sheetcore::xlsx::load_with_password(&out_b, "src-pw-2026").unwrap();
        assert_eq!(dec_b.sheet(0).value(1, 0), Value::Number(99_999.0));

        // Case C: collab guest lacking local open password (`host_has_open_password = true, encryption = None`)
        // must refuse silent plaintext export with PermissionError and write nothing.
        live.encryption = None;
        live.source_encryption = None;
        live.host_has_open_password = true;
        let captured_c = WorkbookBridge::capture_workbook(&calc_snap, &live);
        assert!(captured_c.lacks_local_open_password());
        let err = export_filtered_xlsx_file_cancelable(
            &mut out_guard,
            &captured_c,
            0,
            std::iter::empty(),
            "must_not_leak.xlsx",
            &[1, 2],
            1,
            false,
            false,
            None,
            None,
        )
        .expect_err("H20: guest lacking host open password must be refused");
        assert_eq!(err.exc_type, HostExcType::PermissionError);
        assert!(!out_dir.join("must_not_leak.xlsx").exists());
    }
}

#[cfg(test)]
mod filtered_export_test_hooks {
    use super::SandboxCancel;
    use std::cell::Cell;

    thread_local! {
        static MERGE_PROBES: Cell<usize> = const { Cell::new(0) };
        static STYLE_PRECHECK_STEPS: Cell<usize> = const { Cell::new(0) };
        static STYLE_WRITE_RUNS: Cell<usize> = const { Cell::new(0) };
        static CANCEL_AT_MERGE_PROBE: Cell<usize> = const { Cell::new(0) };
        static CANCEL_AT_STYLE_PRECHECK: Cell<usize> = const { Cell::new(0) };
    }

    pub(super) struct Guard;

    impl Drop for Guard {
        fn drop(&mut self) {
            MERGE_PROBES.with(|c| c.set(0));
            STYLE_PRECHECK_STEPS.with(|c| c.set(0));
            STYLE_WRITE_RUNS.with(|c| c.set(0));
            CANCEL_AT_MERGE_PROBE.with(|c| c.set(0));
            CANCEL_AT_STYLE_PRECHECK.with(|c| c.set(0));
        }
    }

    pub(super) fn begin() -> Guard {
        let g = Guard;
        MERGE_PROBES.with(|c| c.set(0));
        STYLE_PRECHECK_STEPS.with(|c| c.set(0));
        STYLE_WRITE_RUNS.with(|c| c.set(0));
        CANCEL_AT_MERGE_PROBE.with(|c| c.set(0));
        CANCEL_AT_STYLE_PRECHECK.with(|c| c.set(0));
        g
    }

    pub(super) fn cancel_at_merge_probe(n: usize) {
        CANCEL_AT_MERGE_PROBE.with(|c| c.set(n));
    }

    pub(super) fn cancel_at_style_precheck(n: usize) {
        CANCEL_AT_STYLE_PRECHECK.with(|c| c.set(n));
    }

    pub(super) fn merge_probes() -> usize {
        MERGE_PROBES.with(Cell::get)
    }

    pub(super) fn style_precheck_steps() -> usize {
        STYLE_PRECHECK_STEPS.with(Cell::get)
    }

    pub(super) fn style_write_runs() -> usize {
        STYLE_WRITE_RUNS.with(Cell::get)
    }

    pub(super) fn record_merge_probe(cancel: Option<&SandboxCancel>) {
        let next = MERGE_PROBES.with(|c| {
            let v = c.get() + 1;
            c.set(v);
            v
        });
        let target = CANCEL_AT_MERGE_PROBE.with(Cell::get);
        if target > 0 && next == target {
            if let Some(token) = cancel {
                token.cancel();
            }
        }
    }

    pub(super) fn record_style_precheck_step(cancel: Option<&SandboxCancel>) {
        let next = STYLE_PRECHECK_STEPS.with(|c| {
            let v = c.get() + 1;
            c.set(v);
            v
        });
        let target = CANCEL_AT_STYLE_PRECHECK.with(Cell::get);
        if target > 0 && next == target {
            if let Some(token) = cancel {
                token.cancel();
            }
        }
    }

    pub(super) fn record_style_write_run(_cancel: Option<&SandboxCancel>) {
        STYLE_WRITE_RUNS.with(|c| c.set(c.get() + 1));
    }
}

#[cfg(test)]
mod m5p3b_tests {
    use super::*;
    use crate::ai_sandbox::fs_guard::OutputDirSpec;
    use crate::test_env::{FixtureSheets as _, TestEnv};

    #[test]
    fn m5p3b_881_merge_contiguity_is_o1_per_merge_and_cancelable() {
        let env = TestEnv::new("m5p3b-881-o1-merges");
        let out_dir = env.path("out");
        std::fs::create_dir_all(&out_dir).unwrap();
        let mut guard = CreateOnlyOutputDir::new(OutputDirSpec::new_lazy(out_dir.clone())).unwrap();

        const ROWS: u32 = 8_000;
        let kept: Vec<u32> = (1..=ROWS).collect();

        for cols in [1u32, 360u32] {
            let mut wb = Workbook::new_blank();
            {
                let sh = wb.fixture_sheet_mut(0);
                sh.set(0, 0, Cell { value: Value::text("One"), formula: None });
                sh.merges = (0..cols).map(|c| (0, c, ROWS - 1, c)).collect::<Vec<_>>().into();
                sh.merges_dirty = true;
            }
            let _h = filtered_export_test_hooks::begin();
            let file = format!("merges_{cols}.xlsx");
            export_filtered_xlsx_file_cancelable(
                &mut guard,
                &wb,
                0,
                std::iter::empty(),
                &file,
                &kept,
                0,
                false,
                false,
                None,
                None,
            )
            .unwrap();
            assert_eq!(
                filtered_export_test_hooks::merge_probes(),
                cols as usize,
                "cols={cols}: each merge must be verified in O(1), not O(rows)"
            );
            let loaded = sheetcore::xlsx::load(&out_dir.join(&file)).unwrap();
            assert_eq!(loaded.sheet(0).merges.len(), cols as usize);
        }

        // Mid-merge cancellation must abort cleanly on the next 256-merge poll.
        let mut wb_cancel = Workbook::new_blank();
        {
            let sh = wb_cancel.fixture_sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::text("One"), formula: None });
            sh.merges = (0..600u32).map(|c| (0, c, ROWS - 1, c)).collect::<Vec<_>>().into();
            sh.merges_dirty = true;
        }
        let cancel = SandboxCancel::new();
        let _h = filtered_export_test_hooks::begin();
        filtered_export_test_hooks::cancel_at_merge_probe(50);
        let err = export_filtered_xlsx_file_cancelable(
            &mut guard,
            &wb_cancel,
            0,
            std::iter::empty(),
            "mid_cancel_merges.xlsx",
            &kept,
            0,
            false,
            false,
            None,
            Some(&cancel),
        )
        .expect_err("mid-merge cancellation must abort export");
        assert_eq!(err.exc_type, HostExcType::RuntimeError);
        assert!(
            filtered_export_test_hooks::merge_probes() <= 257,
            "mid-merge cancel must stop by the next 256-step poll, got {} probes",
            filtered_export_test_hooks::merge_probes()
        );
        assert!(!out_dir.join("mid_cancel_merges.xlsx").exists());
    }

    #[test]
    fn m5p3b_884_prebudget_rejects_without_expanding_and_writes_compressed_style_runs() {
        let env = TestEnv::new("m5p3b-884-style-runs");
        let out_dir = env.path("out");
        std::fs::create_dir_all(&out_dir).unwrap();
        let mut guard = CreateOnlyOutputDir::new(OutputDirSpec::new_lazy(out_dir.clone())).unwrap();
        let kept_1024: Vec<u32> = (1..=1024).collect();

        // 1. Over-budget empty styled span (1024 x 256 = 262,144 > 200,000) is rejected during
        //    O(runs) pre-check with ZERO style writes to dst_sh.
        let mut over = Workbook::new_blank();
        let over_sid = over.styles.intern(sheetcore::style::CellStyle {
            bold: true,
            ..Default::default()
        });
        {
            let sh = over.fixture_sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::text("One"), formula: None });
            sh.set_style_rect(0, 0, 1023, 255, over_sid);
        }
        {
            let _h = filtered_export_test_hooks::begin();
            let err = export_filtered_xlsx_file_cancelable(
                &mut guard,
                &over,
                0,
                std::iter::empty(),
                "over_budget.xlsx",
                &kept_1024,
                0,
                false,
                false,
                None,
                None,
            )
            .expect_err("over-budget empty styled span must be rejected");
            assert_eq!(err.exc_type, HostExcType::ValueError);
            assert!(err.message.contains("maximum cell limit"));
            assert_eq!(
                filtered_export_test_hooks::style_write_runs(),
                0,
                "over-budget rejection must happen before writing any styles to dst_sh"
            );
            assert!(
                filtered_export_test_hooks::style_precheck_steps() <= 800,
                "pre-check must stop in O(runs), got {} steps",
                filtered_export_test_hooks::style_precheck_steps()
            );
        }
        assert!(!out_dir.join("over_budget.xlsx").exists());

        // 2. In-budget styled span (1024 x 64 = 65,536 cells, 4 pages * 64 cols = 256 runs)
        //    writes compressed column runs (256 insert_rect ops, NOT 65,536 cell-by-cell ops).
        let mut in_budget = Workbook::new_blank();
        let bold_sid = in_budget.styles.intern(sheetcore::style::CellStyle {
            bold: true,
            ..Default::default()
        });
        {
            let sh = in_budget.fixture_sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::text("One"), formula: None });
            sh.set_style_rect(0, 0, 1023, 63, bold_sid);
        }
        {
            let _h = filtered_export_test_hooks::begin();
            export_filtered_xlsx_file_cancelable(
                &mut guard,
                &in_budget,
                0,
                std::iter::empty(),
                "in_budget_64.xlsx",
                &kept_1024,
                0,
                false,
                false,
                None,
                None,
            )
            .expect("in-budget styled span must export");
            assert_eq!(
                filtered_export_test_hooks::style_write_runs(),
                256,
                "1024x64 uniform styles must write 4*64=256 compressed runs, not 65536 cells"
            );
        }
        let reloaded = sheetcore::xlsx::load(&out_dir.join("in_budget_64.xlsx")).unwrap();
        assert_eq!(reloaded.sheet(0).styles.len(), 65_536);
        let tail_sid = reloaded.sheet(0).explicit_style_of(1023, 63).unwrap();
        assert!(reloaded.styles.get(tail_sid).bold);

        // 3. Cancellation during style pass works even when ALL styled cells contain content
        //    and `copied_cells` is not a multiple of 2048.
        let mut content_styled = Workbook::new_blank();
        let cs_sid = content_styled.styles.intern(sheetcore::style::CellStyle {
            bold: true,
            ..Default::default()
        });
        {
            let sh = content_styled.fixture_sheet_mut(0);
            for c in 0..400u32 {
                sh.set(0, c, Cell { value: Value::Number(f64::from(c)), formula: None });
                sh.set_style(0, c, cs_sid);
            }
        }
        let cancel = SandboxCancel::new();
        {
            let _h = filtered_export_test_hooks::begin();
            filtered_export_test_hooks::cancel_at_style_precheck(10);
            let err = export_filtered_xlsx_file_cancelable(
                &mut guard,
                &content_styled,
                0,
                std::iter::empty(),
                "content_style_cancel.xlsx",
                &[1],
                0,
                false,
                false,
                None,
                Some(&cancel),
            )
            .expect_err("mid-style cancellation on content-bearing cells must abort");
            assert_eq!(err.exc_type, HostExcType::RuntimeError);
            assert!(
                filtered_export_test_hooks::style_precheck_steps() <= 257,
                "style pass cancel must fire by step 256, got {}",
                filtered_export_test_hooks::style_precheck_steps()
            );
            assert_eq!(filtered_export_test_hooks::style_write_runs(), 0);
        }
        assert!(!out_dir.join("content_style_cancel.xlsx").exists());
    }
}
