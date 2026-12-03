//! Host-side I/O helpers for CELLAN's subprocess-isolated Python sandbox.
//!
//! All reads from user-authorized input directories go strictly through
//! `fs_guard::ReadOnlyMounts` (`monty_fs::MountTable` capability handles), and
//! all exports go strictly through `fs_guard::CreateOnlyOutputDir`
//! (`create_new(true)` + extension/quota enforcement). No raw host paths are
//! ever accepted from or leaked back to Python scripts.

use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use image::ImageFormat;
use serde_json::{Value as JsonValue, json};
use sheetcore::model::{Cell, Sheet, Value, Workbook};

use super::fs_guard::{CreateOnlyOutputDir, CreatedOutputFile, GuardError, ReadOnlyMounts};
use super::protocol::HostExcType;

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

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Decoded and optionally downscaled/transcoded image ready for OOXML insertion.
#[derive(Clone, Debug)]
pub struct PreparedImage {
    pub bytes: Vec<u8>,
    /// Normalized OOXML drawing extension: `"png"`, `"jpeg"`, `"gif"`, or `"bmp"`.
    pub ext: String,
    pub orig_width: u32,
    pub orig_height: u32,
    pub stored_width: u32,
    pub stored_height: u32,
}

/// RAII temporary file inside `std::env::temp_dir()` (automatically isolated
/// under `TestEnv` in tests and always removed on drop).
struct TempFileGuard {
    path: PathBuf,
}

impl TempFileGuard {
    fn reserve(ext: &str) -> Result<Self, GuardError> {
        let dir = std::env::temp_dir();
        let pid = std::process::id();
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
            let path = dir.join(format!("cellan-sbx-{pid}-{seq}.{ext}"));
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(_) => return Ok(Self { path }),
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

/// Convert a JSON value into a spreadsheet `Value` (preserving strings literally).
pub(crate) fn json_to_cell_value(v: &JsonValue) -> Value {
    match v {
        JsonValue::Null => Value::Empty,
        JsonValue::Bool(b) => Value::Bool(*b),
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

/// List files under a mounted virtual directory (`list_files`).
pub fn list_files_json(
    mounts: &mut ReadOnlyMounts,
    virtual_dir: &str,
    recursive: bool,
    exts: Option<&[String]>,
) -> Result<JsonValue, GuardError> {
    let normalized_exts: Option<Vec<String>> = exts.map(|list| {
        list.iter()
            .map(|e| e.trim().trim_start_matches('.').to_ascii_lowercase())
            .filter(|e| !e.is_empty())
            .collect()
    });
    let entries = mounts.list_files(
        virtual_dir,
        recursive,
        normalized_exts.as_deref(),
        MAX_LIST_FILES_ENTRIES,
    )?;
    let mut files: Vec<_> = entries.into_iter().filter(|e| e.is_file).collect();
    files.sort_by(|a, b| a.path.cmp(&b.path));
    let out: Vec<JsonValue> = files
        .into_iter()
        .map(|e| {
            json!({
                "path": e.path,
                "name": e.name,
                "stem": e.stem,
                "ext": e.ext,
                "size": e.size,
            })
        })
        .collect();
    Ok(JsonValue::Array(out))
}

/// Read text from a read-only mounted file with automatic UTF-8 / UTF-16 / GB18030(GBK) decoding.
pub fn read_text_str(
    mounts: &mut ReadOnlyMounts,
    virtual_path: &str,
    max_bytes: usize,
) -> Result<String, GuardError> {
    if max_bytes == 0 || max_bytes > MAX_READ_TEXT_BYTES {
        return Err(guard_err(
            HostExcType::ValueError,
            format!("max_bytes must be between 1 and {MAX_READ_TEXT_BYTES}"),
        ));
    }
    let bytes = mounts.read_bytes(virtual_path, max_bytes)?;
    let (cow, _enc, _had_errors) = sheetcore::csv::decode_cow(&bytes, None);
    Ok(cow.into_owned())
}

/// Read an `.xlsx`, `.xls`, `.xlsm`, `.xlsb`, `.ods`, `.csv`, or `.tsv` file from a read-only mount.
pub fn read_table_json(
    mounts: &mut ReadOnlyMounts,
    virtual_path: &str,
    sheet: Option<&str>,
    max_rows: usize,
    max_cols: usize,
) -> Result<JsonValue, GuardError> {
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
    match ext.as_str() {
        "csv" | "tsv" | "txt" => {
            let bytes = mounts.read_bytes(virtual_path, MAX_TABLE_FILE_BYTES)?;
            let (text, _enc, _bad) = sheetcore::csv::decode_cow(&bytes, None);
            let delim = if ext == "tsv" {
                '\t'
            } else {
                sheetcore::csv::sniff(&text)
            };
            let parsed = sheetcore::csv::records_strict(&text, delim)
                .unwrap_or_else(|_| sheetcore::csv::parse(&text, delim));
            let total_rows = parsed.len();
            let total_cols = parsed.iter().map(Vec::len).max().unwrap_or(0);
            let truncated = total_rows > max_rows || total_cols > max_cols;
            let rows: Vec<JsonValue> = parsed
                .into_iter()
                .take(max_rows)
                .map(|r| {
                    JsonValue::Array(
                        r.into_iter()
                            .take(max_cols)
                            .map(JsonValue::String)
                            .collect(),
                    )
                })
                .collect();
            let stem = virtual_stem(virtual_path);
            Ok(json!({
                "sheet": stem,
                "sheets": [stem],
                "rows": rows,
                "total_rows": total_rows,
                "total_cols": total_cols,
                "truncated": truncated,
            }))
        }
        "xlsx" | "xls" | "xlsm" | "xlsb" | "ods" => {
            let bytes = mounts.read_bytes(virtual_path, MAX_TABLE_FILE_BYTES)?;
            let tmp = TempFileGuard::create_with_bytes(&ext, &bytes)?;
            let wb = sheetcore::xlsx::load(tmp.path()).map_err(|e| {
                let clean = tmp.sanitize(&mounts.sanitize_error(&e.to_string()), virtual_path);
                guard_err(
                    HostExcType::ValueError,
                    format!("failed to read workbook '{virtual_path}': {clean}"),
                )
            })?;
            let sheet_names: Vec<String> = wb.sheets.iter().map(|s| s.name.clone()).collect();
            if wb.sheets.is_empty() {
                return Err(guard_err(
                    HostExcType::ValueError,
                    format!("workbook '{virtual_path}' contains no sheets"),
                ));
            }
            let target_idx = match sheet.map(str::trim).filter(|s| !s.is_empty()) {
                None => 0,
                Some(wanted) => wb
                    .sheets
                    .iter()
                    .position(|s| s.name == wanted)
                    .or_else(|| {
                        wb.sheets
                            .iter()
                            .position(|s| s.name.eq_ignore_ascii_case(wanted))
                    })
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
            let (rows, total_rows, total_cols, truncated) = match sh.used_bounds() {
                None => (Vec::new(), 0usize, 0usize, false),
                Some((r1, c1, r2, c2)) => {
                    let start_r = if (r1 as usize) < max_rows { 0 } else { r1 };
                    let start_c = if (c1 as usize) < max_cols { 0 } else { c1 };
                    let total_rows = (r2 - start_r + 1) as usize;
                    let total_cols = (c2 - start_c + 1) as usize;
                    let out_rows = total_rows.min(max_rows);
                    let out_cols = total_cols.min(max_cols);
                    let truncated = total_rows > max_rows || total_cols > max_cols;
                    let mut rows = Vec::with_capacity(out_rows);
                    for dr in 0..out_rows {
                        let r = start_r + dr as u32;
                        let mut row = Vec::with_capacity(out_cols);
                        for dc in 0..out_cols {
                            let c = start_c + dc as u32;
                            let val = sh
                                .get(r, c)
                                .map(|cell| cell_value_to_json(&cell.value))
                                .unwrap_or(JsonValue::Null);
                            row.push(val);
                        }
                        rows.push(JsonValue::Array(row));
                    }
                    (rows, total_rows, total_cols, truncated)
                }
            };
            Ok(json!({
                "sheet": sh.name,
                "sheets": sheet_names,
                "rows": rows,
                "total_rows": total_rows,
                "total_cols": total_cols,
                "truncated": truncated,
            }))
        }
        other => Err(guard_err(
            HostExcType::ValueError,
            format!(
                "unsupported table format '.{other}' for '{virtual_path}'; expected xlsx/xls/xlsm/xlsb/ods/csv/tsv"
            ),
        )),
    }
}

/// Inspect image header metadata (`width`, `height`, `format`, `size`) without full pixel decode.
pub fn image_info_json(
    mounts: &mut ReadOnlyMounts,
    virtual_path: &str,
) -> Result<JsonValue, GuardError> {
    let bytes = mounts.read_bytes(virtual_path, MAX_IMAGE_FILE_BYTES)?;
    let reader = image::ImageReader::new(Cursor::new(&bytes))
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
    Ok(json!({
        "width": w,
        "height": h,
        "format": fmt_str,
        "size": bytes.len(),
    }))
}

/// Decode, validate, and optionally downscale/transcode an image from a read-only mount
/// into an OOXML-safe format (`png`, `jpeg`, `gif`, or `bmp`) suitable for Excel/WPS/CELLAN.
pub fn prepare_image_for_workbook(
    mounts: &mut ReadOnlyMounts,
    virtual_path: &str,
    max_dim_px: u32,
) -> Result<PreparedImage, GuardError> {
    if !(MIN_MAX_DIM_PX..=HARD_MAX_DIM_PX).contains(&max_dim_px) {
        return Err(guard_err(
            HostExcType::ValueError,
            format!("max_dim_px must be between {MIN_MAX_DIM_PX} and {HARD_MAX_DIM_PX}"),
        ));
    }
    let bytes = mounts.read_bytes(virtual_path, MAX_IMAGE_FILE_BYTES)?;
    let reader = image::ImageReader::new(Cursor::new(&bytes))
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
    let (orig_width, orig_height) = reader.into_dimensions().map_err(|_| {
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

    // Always decode to ensure the image payload is valid and non-corrupt.
    let decoded = image::ImageReader::new(Cursor::new(&bytes))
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

    let needs_resize = orig_width > max_dim_px || orig_height > max_dim_px;
    let is_ooxml_native = matches!(
        fmt,
        ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::Gif | ImageFormat::Bmp
    );

    if !needs_resize && is_ooxml_native {
        return Ok(PreparedImage {
            bytes,
            ext: fmt_str.to_owned(),
            orig_width,
            orig_height,
            stored_width: orig_width,
            stored_height: orig_height,
        });
    }

    let resized = if needs_resize {
        decoded.resize(max_dim_px, max_dim_px, image::imageops::FilterType::CatmullRom)
    } else {
        decoded
    };
    let stored_width = resized.width().max(1);
    let stored_height = resized.height().max(1);

    let (encoded_bytes, out_ext) = if fmt == ImageFormat::Jpeg {
        let mut buf = Vec::new();
        let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, 85);
        resized
            .to_rgb8()
            .write_with_encoder(encoder)
            .map_err(|_| {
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

    Ok(PreparedImage {
        bytes: encoded_bytes,
        ext: out_ext,
        orig_width,
        orig_height,
        stored_width,
        stored_height,
    })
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
    wb.sheets.push(Sheet::new(trimmed));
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
pub fn export_new_xlsx_file(
    output_dir: &mut CreateOnlyOutputDir,
    rel_path: &str,
    sheets_data: &JsonValue,
) -> Result<(CreatedOutputFile, Vec<String>), GuardError> {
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
                wb.sheets.push(Sheet::new("Sheet1"));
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
    let bytes = std::fs::read(tmp.path()).map_err(|e| {
        guard_err(
            HostExcType::OSError,
            format!("failed to read generated xlsx: {}", e.kind()),
        )
    })?;
    let created = output_dir.write_new_file(rel_path, &bytes)?;
    Ok((created, sheet_names))
}

fn load_picture_bytes(wb: &Workbook, pic: &sheetcore::pic::Picture) -> Option<Vec<u8>> {
    if let Some(data) = pic.data.as_ref() {
        return Some(data.as_ref().clone());
    }
    if let Some(path) = wb.path.as_deref()
        && !pic.part.is_empty()
    {
        return sheetcore::pic::read_part(path, &pic.part);
    }
    None
}

fn find_sheet_image_bytes(
    wb: &Workbook,
    sheet_idx: usize,
    index_or_cell: &JsonValue,
) -> Result<Vec<u8>, GuardError> {
    let sh = wb.sheet(sheet_idx);
    if let Some(idx) = index_or_cell.as_i64() {
        if idx < 0 {
            return Err(guard_err(
                HostExcType::IndexError,
                "image index must be >= 0",
            ));
        }
        let pic = sh.pictures.get(idx as usize).ok_or_else(|| {
            guard_err(
                HostExcType::FileNotFoundError,
                format!(
                    "no image at index {idx} on sheet '{}' (count: {})",
                    sh.name,
                    sh.pictures.len()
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
        .find(|p| r >= p.rect.0 && r < p.rect.2 && c >= p.rect.1 && c < p.rect.3)
    {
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
        return Ok(asset.data.as_ref().clone());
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
pub fn export_sheet_image_file(
    output_dir: &mut CreateOnlyOutputDir,
    wb: &Workbook,
    sheet_idx: usize,
    rel_path: &str,
    index_or_cell: &JsonValue,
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

    let raw_bytes = find_sheet_image_bytes(wb, sheet_idx, index_or_cell)?;
    let reader = image::ImageReader::new(Cursor::new(&raw_bytes))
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
        let decoded = reader.decode().map_err(|_| {
            guard_err(
                HostExcType::RuntimeError,
                "failed to decode workbook image for conversion",
            )
        })?;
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
            buf
        } else {
            let mut cursor = Cursor::new(Vec::new());
            decoded.write_to(&mut cursor, target_fmt).map_err(|_| {
                guard_err(
                    HostExcType::RuntimeError,
                    format!("failed to encode exported {norm_ext} image"),
                )
            })?;
            cursor.into_inner()
        }
    };

    let created = output_dir.write_new_file(rel_path, &out_bytes)?;
    Ok((created, norm_ext.to_owned()))
}
