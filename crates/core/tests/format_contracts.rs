//! M4-1: BIFF8 (`.xls`) & OOXML (`.xlsx`) three-category format contracts and
//! anti-silent-data-loss automated acceptance suite.
//!
//! Structure:
//! - Semantic normalizer & comparator (`assert_workbook_semantic_eq`) that resolves
//!   real `CellStyle` attributes, numeric precision & `-0.0`, date systems, formulas
//!   and cached values, dynamic/legacy array declarations & spills, rich text & BIFF
//!   character resources, conditional formatting (with resolved DXFs), data validation,
//!   merges, hidden rows/cols, AutoFilter & multi-table independent filters, classic
//!   notes & threaded comments, defined names, Excel tables, modern pivot models,
//!   pictures, cell images, charts, sparklines, and Office passthrough parts.
//! - Category 1: Features supported across XLS & XLSX (`S0 -> S1 -> S2(undo ≡ S0) -> S3(redo ≡ S1)`
//!   saved & reopened at every node in both formats).
//! - Category 2: Format-exclusive preservation contracts (XLSX-exclusive & BIFF8-exclusive
//!   across `S0 -> S1 -> S2 -> S3`).
//! - Category 3: Target-format unrepresentable features & anti-silent-data-loss hard gates
//!   (explicit rejection / documented warning, and byte-for-byte + SHA-256 preservation of
//!   existing target files on every refused save).

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::Arc;

use sha2::{Digest, Sha256};

use sheetcore::cell_images::CellImage;
use sheetcore::cf::{CfBlock, CfKind, CfOp, CfRule, CfSheet, Cfvo, CfvoKind, Dxf};
use sheetcore::charts::{Chart, ChartKind};
use sheetcore::dv::{DataValidation, DvKind, DvOp, DvStyle};
use sheetcore::formula::recalc_all_force;
use sheetcore::hyperlinks::Hyperlink;
use sheetcore::model::{Cell, CellRef, DateSystem, Sheet, SheetVisibility, Value, Workbook};
use sheetcore::notes::{Note, ThreadEntry, ThreadedComment};
use sheetcore::pic::Picture;
use sheetcore::pivot::Agg;
use sheetcore::pivot_engine::{PivotTableModel, compute_table, write_table_styled};
use sheetcore::pivot_multi::{AxisField, FilterField, PivotLayout, PivotSpec2, ShowAs, ValueField};
use sheetcore::richtext::{RichRun, runs_text};
use sheetcore::scenarios::Scenario;
use sheetcore::sort_filter::{CmpOp, ColorFilter, Criterion, Filter};
use sheetcore::sparkline::{EmptyAs, SparkKind, Sparkline};
use sheetcore::structural::Structural;
use sheetcore::style::{Border, CellStyle};
use sheetcore::style_ext::{DiagBorder, FillPattern};
use sheetcore::style_theme::XfTheme;
use sheetcore::table::Table;
use sheetcore::tx::{CellRichDelta, CellWrite, DefinedNameIntent, TxCommit, TxIntent, WorkbookTx};
use sheetcore::undo::{MetaEdit, UndoStack};
use sheetcore::{xls_read, xls_write, xlsx};

// ============================================================================
// Shared Helpers & Semantic Workbook Comparator
// ============================================================================

fn allow_all(_: usize, _: u32, _: u32, _: &Cell) -> bool {
    true
}

fn num_cell(v: f64) -> Cell {
    Cell {
        value: Value::Number(v),
        formula: None,
    }
}

fn txt_cell(s: &str) -> Cell {
    Cell {
        value: Value::Text(s.into()),
        formula: None,
    }
}

fn bool_cell(b: bool) -> Cell {
    Cell {
        value: Value::Bool(b),
        formula: None,
    }
}

fn err_cell(e: sheetcore::formula::ErrKind) -> Cell {
    Cell {
        value: Value::Error(e),
        formula: None,
    }
}

fn fml_cell(f: &str) -> Cell {
    Cell {
        value: Value::Empty,
        formula: Some(f.into()),
    }
}

fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn sha256_file(path: &Path) -> [u8; 32] {
    sha256_bytes(&std::fs::read(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display())))
}

fn assert_no_saving_leftovers(dir: &Path, context: &str) {
    let leftovers: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n.contains(".saving-") || n.ends_with(".rezipped"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "{context}: leftover temp files found: {leftovers:?}"
    );
}

fn zip_parts(path: &Path) -> BTreeMap<String, Vec<u8>> {
    let file = std::fs::File::open(path).unwrap();
    let mut zip = zip::ZipArchive::new(file).unwrap();
    let mut out = BTreeMap::new();
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).unwrap();
        let name = entry.name().unwrap().into_owned();
        let mut buf = Vec::new();
        entry.read_to_end(&mut buf).unwrap();
        out.insert(name, buf);
    }
    out
}

fn tiny_png() -> Vec<u8> {
    // 1x1 transparent PNG (67 bytes)
    const B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::new();
    let mut buf = 0u32;
    let mut bits = 0u32;
    for ch in B64.bytes() {
        if ch == b'=' {
            break;
        }
        if let Some(pos) = TABLE.iter().position(|c| *c == ch) {
            buf = (buf << 6) | pos as u32;
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                out.push((buf >> bits) as u8);
            }
        }
    }
    out
}

fn tiny_png_red() -> Vec<u8> {
    vec![
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
        0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
        0x89, 0x00, 0x00, 0x00, 0x01, 0x73, 0x52, 0x47, 0x42, 0x00, 0xAE, 0xCE, 0x1C, 0xE9, 0x00, 0x00,
        0x00, 0x04, 0x67, 0x41, 0x4D, 0x41, 0x00, 0x00, 0xB1, 0x8F, 0x0B, 0xFC, 0x61, 0x05, 0x00, 0x00,
        0x00, 0x09, 0x70, 0x48, 0x59, 0x73, 0x00, 0x00, 0x0E, 0xC3, 0x00, 0x00, 0x0E, 0xC3, 0x01, 0xC7,
        0x6F, 0xA8, 0x64, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x18, 0x57, 0x63, 0xF8, 0xCF,
        0xC0, 0xF0, 0x1F, 0x00, 0x05, 0x00, 0x01, 0xFF, 0xA6, 0x5C, 0x9B, 0x5D, 0x00, 0x00, 0x00, 0x00,
        0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ]
}

fn tiny_png_blue() -> Vec<u8> {
    vec![
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
        0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
        0x89, 0x00, 0x00, 0x00, 0x01, 0x73, 0x52, 0x47, 0x42, 0x00, 0xAE, 0xCE, 0x1C, 0xE9, 0x00, 0x00,
        0x00, 0x04, 0x67, 0x41, 0x4D, 0x41, 0x00, 0x00, 0xB1, 0x8F, 0x0B, 0xFC, 0x61, 0x05, 0x00, 0x00,
        0x00, 0x09, 0x70, 0x48, 0x59, 0x73, 0x00, 0x00, 0x0E, 0xC3, 0x00, 0x00, 0x0E, 0xC3, 0x01, 0xC7,
        0x6F, 0xA8, 0x64, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x18, 0x57, 0x63, 0x60, 0x60,
        0xF8, 0xFF, 0x1F, 0x00, 0x03, 0x02, 0x01, 0xFF, 0xC9, 0xB2, 0xAD, 0xEE, 0x00, 0x00, 0x00, 0x00,
        0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ]
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SemanticCompareMode {
    /// Full in-memory semantic equivalence (strict `-0.0` bits, all OOXML + BIFF metadata).
    StrictMemory,
    /// Full OOXML (`.xlsx`) roundtrip equivalence (XML normalizes `-0.0` to `0`, all OOXML features).
    StrictOoxml,
    /// BIFF8 (`.xls`) roundtrip equivalence (strict `-0.0` bits, all BIFF8-modeled features).
    Biff8Common,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SemanticValue {
    Empty,
    NumberBits(u64),
    Text(String),
    Bool(bool),
    Error(String),
}

impl SemanticValue {
    fn from_value(v: &Value, normalize_neg_zero: bool) -> Self {
        match v {
            Value::Empty => Self::Empty,
            Value::Number(n) => {
                let norm = if normalize_neg_zero && *n == 0.0 {
                    0.0
                } else {
                    *n
                };
                Self::NumberBits(norm.to_bits())
            }
            Value::Text(s) => Self::Text(s.to_string()),
            Value::Bool(b) => Self::Bool(*b),
            Value::Error(e) => Self::Error(e.text().to_string()),
        }
    }
}

fn normalize_formula_text(f: &str) -> String {
    let trimmed = f.trim();
    let body = trimmed.strip_prefix('=').unwrap_or(trimmed).trim();
    // Normalize unnecessary quotes around simple identifier sheet names (e.g. 'Ledger'! -> Ledger!)
    // while keeping genuine quotes around names with spaces/symbols.
    let mut out = String::with_capacity(body.len() + 1);
    out.push('=');
    let bytes = body.as_bytes();
    let mut i = 0;
    let mut in_string = false;
    while i < bytes.len() {
        let ch = body[i..].chars().next().unwrap();
        if ch == '"' {
            in_string = !in_string;
            out.push(ch);
            i += 1;
            continue;
        }
        if !in_string && ch == '\'' {
            if let Some(rel_end) = body[i + 1..].find('\'') {
                let end = i + 1 + rel_end;
                let inner = &body[i + 1..end];
                if body.as_bytes().get(end + 1) == Some(&b'!')
                    && !inner.is_empty()
                    && !inner.contains('\'')
                    && inner
                        .chars()
                        .all(|c| c.is_alphanumeric() || c == '_' || !c.is_ascii())
                {
                    out.push_str(inner);
                    i = end + 1;
                    continue;
                }
            }
        }
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SemanticCell {
    formula: Option<String>,
    value: SemanticValue,
    has_biff_source: bool,
}

#[derive(Clone, Debug, PartialEq)]
struct SemanticStyle {
    bold: bool,
    italic: bool,
    underline: bool,
    double_underline: bool,
    accounting_underline: bool,
    vertical_text: bool,
    strikethrough: bool,
    vert_align: u8,
    rotation: i16,
    font: String,
    size_hundredths: i32,
    color: [u8; 3],
    fill: Option<[u8; 3]>,
    halign: u8,
    valign: u8,
    wrap: bool,
    shrink_to_fit: bool,
    indent: u8,
    hidden: bool,
    locked: bool,
    format: String,
    border: [Border; 4],
    diagonal: Option<DiagBorder>,
    // OOXML-only style extensions (cleared in Biff8Common mode)
    theme: Option<XfTheme>,
    pattern: Option<FillPattern>,
    quote: bool,
}

fn normalize_num_format(fmt: &str) -> String {
    let t = fmt.trim();
    if t.is_empty() || t.eq_ignore_ascii_case("General") {
        String::new()
    } else {
        t.to_string()
    }
}

fn normalize_font_against_default(
    font: &str,
    default_font: &str,
    mode: SemanticCompareMode,
    base_font_empty: bool,
) -> String {
    let f = sheetcore::style::normalize_font(font);
    let d = sheetcore::style::normalize_font(default_font);
    if f.is_empty() || (!d.is_empty() && f == d) {
        String::new()
    } else if mode == SemanticCompareMode::Biff8Common
        && base_font_empty
        && (f == "宋体" || f.eq_ignore_ascii_case("Calibri"))
    {
        // `xls_write::font` serializes an unspecified font name as BIFF8 default "宋体".
        String::new()
    } else {
        f
    }
}

fn normalize_size_against_default(size: f32, default_size: f32) -> i32 {
    let eff = if size <= 0.0 {
        if default_size > 0.0 {
            default_size
        } else {
            11.0
        }
    } else {
        size
    };
    (eff * 100.0).round() as i32
}

impl SemanticStyle {
    /// Capture workbook default style (style 0 + implicit OOXML xf[0] display font/size)
    /// explicitly without erasing its own font/size via self-normalization.
    fn from_default(wb: &Workbook, mode: SemanticCompareMode) -> Self {
        let raw = wb.styles.get(0);
        let disp = wb.styles.for_display(0);
        let eff_font_raw = if !raw.font.is_empty() {
            raw.font.as_str()
        } else {
            disp.font.as_str()
        };
        let norm_font = sheetcore::style::normalize_font(eff_font_raw);
        let font = match mode {
            SemanticCompareMode::StrictMemory => norm_font,
            SemanticCompareMode::StrictOoxml => {
                if norm_font.is_empty() {
                    "Calibri".to_string()
                } else {
                    norm_font
                }
            }
            SemanticCompareMode::Biff8Common => {
                if norm_font.is_empty()
                    || norm_font == "宋体"
                    || norm_font.eq_ignore_ascii_case("Calibri")
                {
                    String::new()
                } else {
                    norm_font
                }
            }
        };
        let eff_size = if raw.size > 0.0 && (raw.size - 11.0).abs() > 1e-4 {
            raw.size
        } else if disp.size > 0.0 {
            disp.size
        } else if raw.size > 0.0 {
            raw.size
        } else {
            11.0
        };
        let include_ooxml_ext = mode != SemanticCompareMode::Biff8Common;
        let valign = if raw.valign == 3 { 0 } else { raw.valign };
        let pattern = if include_ooxml_ext {
            wb.styles.pattern_of(0).cloned().filter(|p| {
                !(p.kind == "solid"
                    && p.fg == raw.fill
                    && p.bg.is_none()
                    && p.fg_theme.is_none()
                    && p.bg_theme.is_none()
                    && p.fg_indexed.is_none()
                    && p.bg_indexed.is_none())
            })
        } else {
            None
        };
        Self {
            bold: raw.bold,
            italic: raw.italic,
            underline: raw.underline,
            double_underline: raw.double_underline,
            accounting_underline: raw.accounting_underline,
            vertical_text: raw.vertical_text,
            strikethrough: raw.strikethrough,
            vert_align: raw.vert_align,
            rotation: if raw.vertical_text { 0 } else { raw.rotation },
            font,
            size_hundredths: (eff_size * 100.0).round() as i32,
            color: raw.color,
            fill: raw.fill,
            halign: raw.halign,
            valign,
            wrap: raw.wrap,
            shrink_to_fit: raw.shrink_to_fit,
            indent: raw.indent,
            hidden: raw.hidden,
            locked: raw.locked,
            format: normalize_num_format(&raw.format),
            border: raw.border,
            diagonal: raw.diagonal.clone(),
            theme: include_ooxml_ext.then(|| wb.styles.theme_of(0)),
            pattern,
            quote: include_ooxml_ext && wb.styles.quote_of(0),
        }
    }

    fn from_id(wb: &Workbook, id: u16, mode: SemanticCompareMode) -> Self {
        let base = wb.styles.get(0);
        let base_font_empty = base.font.is_empty();
        let default_font = if base_font_empty {
            if mode == SemanticCompareMode::Biff8Common {
                "宋体"
            } else {
                "Calibri"
            }
        } else {
            base.font.as_str()
        };
        let default_size = if base.size > 0.0 { base.size } else { 11.0 };
        let st = wb.styles.get(id);
        let include_ooxml_ext = mode != SemanticCompareMode::Biff8Common;
        // In OOXML (`CT_CellAlignment`) and CELLAN display (`display.rs`), omitted
        // `vertical` (`0`) and explicit `vertical="bottom"` (`3`) are semantically identical.
        let valign = if st.valign == 3 { 0 } else { st.valign };
        // OOXML loader populates a plain solid `FillPattern` mirroring `st.fill`; collapse
        // that redundant representation while preserving any non-solid/themed/indexed pattern.
        let pattern = if include_ooxml_ext {
            wb.styles.pattern_of(id).cloned().filter(|p| {
                !(p.kind == "solid"
                    && p.fg == st.fill
                    && p.bg.is_none()
                    && p.fg_theme.is_none()
                    && p.bg_theme.is_none()
                    && p.fg_indexed.is_none()
                    && p.bg_indexed.is_none())
            })
        } else {
            None
        };
        Self {
            bold: st.bold,
            italic: st.italic,
            underline: st.underline,
            double_underline: st.double_underline,
            accounting_underline: st.accounting_underline,
            vertical_text: st.vertical_text,
            strikethrough: st.strikethrough,
            vert_align: st.vert_align,
            rotation: if st.vertical_text { 0 } else { st.rotation },
            font: normalize_font_against_default(&st.font, default_font, mode, base_font_empty),
            size_hundredths: normalize_size_against_default(st.size, default_size),
            color: st.color,
            fill: st.fill,
            halign: st.halign,
            valign,
            wrap: st.wrap,
            shrink_to_fit: st.shrink_to_fit,
            indent: st.indent,
            hidden: st.hidden,
            locked: st.locked,
            format: normalize_num_format(&st.format),
            border: st.border,
            diagonal: st.diagonal.clone(),
            theme: include_ooxml_ext.then(|| wb.styles.theme_of(id)),
            pattern,
            quote: include_ooxml_ext && wb.styles.quote_of(id),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SemanticRichRun {
    text: String,
    bold: bool,
    italic: bool,
    underline: bool,
    strikethrough: bool,
    vert_align: u8,
    color: [u8; 3],
    size_hundredths: i32,
    font: String,
}

fn normalize_rich_runs(
    wb: &Workbook,
    cell_style_id: u16,
    runs: &[RichRun],
    mode: SemanticCompareMode,
) -> Vec<SemanticRichRun> {
    let normal = wb.styles.get(0);
    let cell_st = wb.styles.get(cell_style_id);
    let fallback_font = if !normal.font.is_empty() {
        normal.font.as_str()
    } else if !cell_st.font.is_empty() {
        cell_st.font.as_str()
    } else {
        "Calibri"
    };
    let fallback_size = if normal.size > 0.0 {
        normal.size
    } else if cell_st.size > 0.0 {
        cell_st.size
    } else {
        11.0
    };
    let fallback_color = normal.color;
    let mut out: Vec<SemanticRichRun> = Vec::with_capacity(runs.len());
    for r in runs.iter().filter(|r| !r.text.is_empty()) {
        let font = match &r.font {
            Some(f) => normalize_font_against_default(f, fallback_font, mode, normal.font.is_empty()),
            None => String::new(),
        };
        let size_hundredths = match r.size {
            Some(s) => normalize_size_against_default(s, fallback_size),
            None => normalize_size_against_default(fallback_size, fallback_size),
        };
        let color = r.color.unwrap_or(fallback_color);
        let item = SemanticRichRun {
            text: r.text.clone(),
            bold: r.bold,
            italic: r.italic,
            underline: r.underline,
            strikethrough: r.strikethrough,
            vert_align: r.vert_align,
            color: if mode == SemanticCompareMode::Biff8Common && color == fallback_color {
                [0, 0, 0]
            } else {
                color
            },
            size_hundredths,
            font,
        };
        if let Some(last) = out.last_mut()
            && last.bold == item.bold
            && last.italic == item.italic
            && last.underline == item.underline
            && last.strikethrough == item.strikethrough
            && last.vert_align == item.vert_align
            && last.color == item.color
            && last.size_hundredths == item.size_hundredths
            && last.font == item.font
        {
            last.text.push_str(&item.text);
        } else {
            out.push(item);
        }
    }
    out
}

#[derive(Clone, Debug, PartialEq)]
struct SemanticCfRule {
    kind_desc: String,
    dxf: Option<Dxf>,
    stop: bool,
    priority: u32,
}

#[derive(Clone, Debug, PartialEq)]
struct SemanticCfBlock {
    ranges: Vec<(u32, u32, u32, u32)>,
    rules: Vec<SemanticCfRule>,
}

fn normalize_cf(cf: &CfSheet) -> Vec<SemanticCfBlock> {
    let mut blocks: Vec<SemanticCfBlock> = cf
        .blocks
        .iter()
        .map(|b| {
            let mut ranges = b.ranges.clone();
            ranges.sort_unstable();
            let rules = b
                .rules
                .iter()
                .map(|r| {
                    let dxf = r.kind.dxf_id().and_then(|id| cf.dxfs.get(id)).cloned();
                    // Strip fragile dxf index from kind_desc while keeping all rule semantics.
                    let kind_desc = match &r.kind {
                        CfKind::CellIs { op, a, b, .. } => {
                            format!("CellIs({op:?},{a},{b})")
                        }
                        CfKind::Text { contains, .. } => format!("Text({contains})"),
                        CfKind::TextMatch { op, text, .. } => format!("TextMatch({op:?},{text})"),
                        CfKind::TimePeriod { period, .. } => format!("TimePeriod({period:?})"),
                        CfKind::Blanks { blank, .. } => format!("Blanks({blank})"),
                        CfKind::Errors { error, .. } => format!("Errors({error})"),
                        CfKind::Dup { unique, .. } => format!("Dup({unique})"),
                        CfKind::Top {
                            top, n, percent, ..
                        } => format!("Top({top},{n},{percent})"),
                        CfKind::Avg { above, .. } => format!("Avg({above})"),
                        CfKind::Expr { formula, .. } => {
                            format!("Expr({})", normalize_formula_text(formula))
                        }
                        CfKind::Scale { points } => format!("Scale({points:?})"),
                        CfKind::Bar {
                            color,
                            neg_color,
                            min,
                            max,
                            show_value,
                        } => format!("Bar({color:?},{neg_color:?},{min:?},{max:?},{show_value})"),
                        CfKind::IconSet {
                            set,
                            reverse,
                            thresholds,
                            show_value,
                        } => format!("IconSet({set},{reverse},{thresholds:?},{show_value})"),
                    };
                    SemanticCfRule {
                        kind_desc,
                        dxf,
                        stop: r.stop,
                        priority: r.priority,
                    }
                })
                .collect();
            SemanticCfBlock { ranges, rules }
        })
        .collect();
    blocks.sort_by(|a, b| a.ranges.cmp(&b.ranges));
    blocks
}

#[derive(Clone, Debug, PartialEq)]
struct SemanticChart {
    kind: ChartKind,
    title: String,
    anchor: (u32, u32, u32, u32),
    series_refs: Vec<(String, String, String, String)>,
}

impl SemanticChart {
    fn from_chart(ch: &Chart) -> Self {
        Self {
            kind: ch.kind,
            title: ch.title.clone(),
            anchor: ch.anchor,
            series_refs: ch
                .series
                .iter()
                .map(|s| {
                    (
                        s.name_ref.clone(),
                        s.cat_ref.clone(),
                        s.val_ref.clone(),
                        s.size_ref.clone(),
                    )
                })
                .collect(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SemanticPicture {
    rect: (u32, u32, u32, u32),
    off: [i64; 4],
    placement: sheetcore::pic::PicturePlacement,
    part: String,
    media_sha256: Option<[u8; 32]>,
    media_len: Option<usize>,
    ext: String,
    name: String,
    rot_deg_millideg: i32,
    flip_h: bool,
    flip_v: bool,
    crop_permyriad: [i32; 4],
}

impl SemanticPicture {
    fn from_pic(wb: &Workbook, p: &Picture) -> Self {
        let media = wb.read_picture_bytes(p);
        Self {
            rect: p.rect,
            off: p.off,
            placement: p.placement,
            part: p.part.clone(),
            media_sha256: media.as_deref().map(sha256_bytes),
            media_len: media.as_ref().map(Vec::len),
            ext: p.ext.to_ascii_lowercase(),
            name: p.name.clone(),
            rot_deg_millideg: (p.rot_deg * 1000.0).round() as i32,
            flip_h: p.flip_h,
            flip_v: p.flip_v,
            crop_permyriad: p.crop.map(|v| (v * 10000.0).round() as i32),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
struct SemanticPivot {
    name: String,
    source_sheet: String,
    target_sheet: usize,
    anchor: (u32, u32),
    rect: (u32, u32, u32, u32),
    spec: PivotSpec2,
}

impl SemanticPivot {
    fn from_model(p: &PivotTableModel) -> Self {
        Self {
            name: p.name.clone(),
            source_sheet: p.source_sheet.clone(),
            target_sheet: p.target_sheet,
            anchor: p.anchor,
            rect: p.rect,
            spec: p.spec.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
struct SemanticTable {
    name: String,
    display: String,
    range: (u32, u32, u32, u32),
    columns: Vec<String>,
    column_ids: Vec<u32>,
    header_row: bool,
    totals_row: bool,
    style_name: String,
    filter: Option<Filter>,
}

impl SemanticTable {
    fn from_table(t: &Table) -> Self {
        Self {
            name: t.name.clone(),
            display: t.display.clone(),
            range: t.range,
            columns: t.columns.clone(),
            column_ids: t.column_ids.clone(),
            header_row: t.header_row,
            totals_row: t.totals_row,
            style_name: t.style_name.clone(),
            filter: t.filter.as_deref().cloned(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
struct SemanticSheet {
    name: String,
    visibility: SheetVisibility,
    cells: BTreeMap<(u32, u32), SemanticCell>,
    row_styles: BTreeMap<u32, SemanticStyle>,
    col_styles: BTreeMap<u32, SemanticStyle>,
    explicit_styles: BTreeMap<(u32, u32), SemanticStyle>,
    rich: BTreeMap<(u32, u32), Vec<SemanticRichRun>>,
    dv: Vec<DataValidation>,
    merges: Vec<(u32, u32, u32, u32)>,
    hidden_cols: Vec<(u32, u32)>,
    hidden_rows: Vec<(u32, u32)>,
    hidden_rows_user: Vec<(u32, u32)>,
    effective_hidden_rows: BTreeSet<u32>,
    default_row_height: f32,
    default_col_width: f32,
    custom_row_heights: BTreeMap<u32, f32>,
    custom_col_widths: BTreeMap<u32, f32>,
    notes: BTreeMap<(u32, u32), Note>,
    hyperlinks: BTreeMap<(u32, u32), Hyperlink>,
    freeze: Option<(u32, u32)>,
    zoom_scale: u16,
    // OOXML-exclusive fields (empty/default in Biff8Common mode)
    filter: Option<Filter>,
    tables: Vec<SemanticTable>,
    threads: BTreeMap<(u32, u32), ThreadedComment>,
    cf: Vec<SemanticCfBlock>,
    arrays: Vec<(CellRef, (u32, u32, u32, u32))>,
    spilled: BTreeSet<CellRef>,
    spill_shapes: BTreeMap<CellRef, (u32, u32)>,
    declared_dynamic_formulas: BTreeSet<CellRef>,
    sparklines: Vec<Sparkline>,
    charts: Vec<SemanticChart>,
    pictures: Vec<SemanticPicture>,
}

#[derive(Clone, Debug, PartialEq)]
struct SemanticWorkbook {
    default_style: SemanticStyle,
    date_system: DateSystem,
    calc_manual: bool,
    precision_as_displayed: bool,
    names: Vec<(String, Option<usize>, String)>,
    sheets: Vec<SemanticSheet>,
    // OOXML-exclusive workbook fields
    calc_iterate: bool,
    calc_max_iterations: u32,
    calc_max_change_bits: u64,
    pivots: Vec<SemanticPivot>,
    cell_images: BTreeMap<String, CellImage>,
}

impl SemanticWorkbook {
    fn capture(wb: &Workbook, mode: SemanticCompareMode) -> Self {
        let normalize_neg_zero = mode == SemanticCompareMode::StrictOoxml;
        let is_ooxml_or_mem = mode != SemanticCompareMode::Biff8Common;
        let default_style_explicit = SemanticStyle::from_default(wb, mode);
        let default_style = SemanticStyle::from_id(wb, 0, mode);

        let sheets = wb
            .sheets
            .iter()
            .map(|sh| {
                let mut cells = BTreeMap::new();
                for (k, view) in sh.iter_views() {
                    let formula = view.formula().map(normalize_formula_text);
                    let value = SemanticValue::from_value(view.value().as_ref(), normalize_neg_zero);
                    if formula.is_some() || value != SemanticValue::Empty {
                        cells.insert(
                            (k.row, k.col),
                            SemanticCell {
                                formula,
                                value,
                                has_biff_source: mode == SemanticCompareMode::StrictMemory
                                    && sh.has_source_character_data(k.row, k.col),
                            },
                        );
                    }
                }

                let row_styles: BTreeMap<u32, SemanticStyle> = sh
                    .row_styles
                    .iter()
                    .map(|(&r, &id)| (r, SemanticStyle::from_id(wb, id, mode)))
                    .filter(|(_, st)| st != &default_style)
                    .collect();
                let col_styles: BTreeMap<u32, SemanticStyle> = sh
                    .col_styles
                    .iter()
                    .map(|(&c, &id)| (c, SemanticStyle::from_id(wb, id, mode)))
                    .filter(|(_, st)| st != &default_style)
                    .collect();
                let mut explicit_styles = BTreeMap::new();
                for (k, &id) in sh.styles.iter() {
                    let rs = SemanticStyle::from_id(wb, id, mode);
                    let inherited = row_styles
                        .get(&k.row)
                        .or_else(|| col_styles.get(&k.col))
                        .unwrap_or(&default_style);
                    if &rs != inherited {
                        explicit_styles.insert((k.row, k.col), rs);
                    }
                }

                let rich: BTreeMap<(u32, u32), Vec<SemanticRichRun>> = sh
                    .rich
                    .iter()
                    .map(|(&(r, c), runs)| {
                        let sid = sh.style_of(r, c);
                        ((r, c), normalize_rich_runs(wb, sid, runs, mode))
                    })
                    .filter(|(_, runs)| !runs.is_empty())
                    .collect();

                let mut merges: Vec<(u32, u32, u32, u32)> = sh
                    .merges
                    .iter()
                    .map(|&(r1, c1, r2, c2)| (r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2)))
                    .collect();
                merges.sort_unstable();

                let mut effective_hidden_rows = BTreeSet::new();
                for &(a, b) in sh.hidden_rows.intervals() {
                    effective_hidden_rows.extend(a..=b);
                }
                for &(a, b) in sh.hidden_rows_user.intervals() {
                    effective_hidden_rows.extend(a..=b);
                }

                let notes: BTreeMap<(u32, u32), Note> = sh
                    .notes
                    .iter()
                    .map(|(k, v)| ((k.row, k.col), v.clone()))
                    .collect();

                let hyperlinks: BTreeMap<(u32, u32), Hyperlink> = sh
                    .hyperlinks
                    .iter()
                    .map(|(&k, v)| (k, v.clone()))
                    .collect();

                let custom_row_heights: BTreeMap<u32, f32> = sh
                    .rows
                    .custom_pairs()
                    .into_iter()
                    .filter(|(_, h)| (*h - sh.rows.default_size()).abs() > 0.5)
                    .collect();
                let custom_col_widths: BTreeMap<u32, f32> = sh
                    .cols
                    .custom_pairs()
                    .into_iter()
                    .filter(|(_, w)| (*w - sh.cols.default_size()).abs() > 0.5)
                    .collect();

                let mut tables: Vec<SemanticTable> = if is_ooxml_or_mem {
                    sh.tables.iter().map(SemanticTable::from_table).collect()
                } else {
                    Vec::new()
                };
                tables.sort_by(|a, b| a.name.cmp(&b.name));

                let threads: BTreeMap<(u32, u32), ThreadedComment> = if is_ooxml_or_mem {
                    sh.threads
                        .iter()
                        .map(|(k, v)| ((k.row, k.col), v.clone()))
                        .collect()
                } else {
                    BTreeMap::new()
                };

                let mut arrays = if is_ooxml_or_mem {
                    sh.arrays.clone()
                } else {
                    Vec::new()
                };
                arrays.sort_unstable();

                let mut sparklines = if is_ooxml_or_mem {
                    sh.sparklines.clone()
                } else {
                    Vec::new()
                };
                sparklines.sort_by(|a, b| {
                    (a.r, a.c, a.rect, &a.source_sheet).cmp(&(b.r, b.c, b.rect, &b.source_sheet))
                });

                let mut charts: Vec<SemanticChart> = if is_ooxml_or_mem {
                    sh.charts.iter().map(SemanticChart::from_chart).collect()
                } else {
                    Vec::new()
                };
                charts.sort_by(|a, b| (a.anchor, &a.title).cmp(&(b.anchor, &b.title)));

                let mut pictures: Vec<SemanticPicture> = if is_ooxml_or_mem {
                    sh.pictures
                        .iter()
                        .map(|p| SemanticPicture::from_pic(wb, p))
                        .collect()
                } else {
                    Vec::new()
                };
                pictures.sort_by(|a, b| {
                    (a.rect, a.off, &a.name, &a.part, a.media_sha256)
                        .cmp(&(b.rect, b.off, &b.name, &b.part, b.media_sha256))
                });

                let mut dv = sh.dv.clone();
                // MS-XLSX stores cross-sheet data validations in `<extLst><x14:dataValidations>`
                // after standard `<dataValidations>`, so OOXML roundtrip partitions cross-sheet
                // rules after same-sheet rules while preserving exact per-rule semantics.
                // The first matching rule wins, so the order inside each group still counts.
                if is_ooxml_or_mem {
                    dv.sort_by_key(|d| d.f1.contains('!') || d.f2.contains('!'));
                }

                SemanticSheet {
                    name: sh.name.clone(),
                    visibility: sh.visibility(),
                    cells,
                    row_styles,
                    col_styles,
                    explicit_styles,
                    rich,
                    dv,
                    merges,
                    hidden_cols: sh.hidden_cols.intervals().to_vec(),
                    hidden_rows: if is_ooxml_or_mem {
                        sh.hidden_rows.intervals().to_vec()
                    } else {
                        Vec::new()
                    },
                    hidden_rows_user: if is_ooxml_or_mem {
                        sh.hidden_rows_user.intervals().to_vec()
                    } else {
                        Vec::new()
                    },
                    effective_hidden_rows,
                    default_row_height: sh.rows.default_size(),
                    default_col_width: sh.cols.default_size(),
                    custom_row_heights,
                    custom_col_widths,
                    notes,
                    hyperlinks,
                    freeze: sh.freeze.filter(|&(r, c)| r != 0 || c != 0),
                    zoom_scale: sh.zoom_scale,
                    filter: if is_ooxml_or_mem {
                        sh.filter.clone()
                    } else {
                        None
                    },
                    tables,
                    threads,
                    cf: if is_ooxml_or_mem {
                        normalize_cf(&sh.cf)
                    } else {
                        Vec::new()
                    },
                    arrays: {
                        // Compute CSE coverage below via `sh.arrays`.
                        arrays
                    },
                    spilled: if mode == SemanticCompareMode::StrictMemory {
                        sh.spilled.iter().copied().collect()
                    } else if mode == SemanticCompareMode::StrictOoxml {
                        // Legacy CSE array sub-cells are tracked authoritatively in `sh.arrays`
                        // (+ cached cell values); OOXML reload does not populate `sh.spilled`
                        // for fixed CSE ranges until recalculation.
                        let mut cse_tails = BTreeSet::new();
                        for &(anchor, (r1, c1, r2, c2)) in &sh.arrays {
                            for r in r1..=r2 {
                                for c in c1..=c2 {
                                    let cr = CellRef::new(r, c);
                                    if cr != anchor {
                                        cse_tails.insert(cr);
                                    }
                                }
                            }
                        }
                        sh.spilled
                            .iter()
                            .copied()
                            .filter(|cr| !cse_tails.contains(cr))
                            .collect()
                    } else {
                        BTreeSet::new()
                    },
                    spill_shapes: if mode == SemanticCompareMode::StrictMemory {
                        sh.spill_shapes
                            .iter()
                            .filter(|&(_, &(h, w))| h > 0 && w > 0)
                            .map(|(&k, &v)| (k, v))
                            .collect()
                    } else if mode == SemanticCompareMode::StrictOoxml {
                        let cse_anchors: BTreeSet<CellRef> =
                            sh.arrays.iter().map(|&(a, _)| a).collect();
                        // Multi-cell dynamic spill shapes strictly match; 1x1 `cm="1"` dynamic
                        // declarations are checked via `declared_dynamic_formulas`.
                        sh.spill_shapes
                            .iter()
                            .filter(|&(k, &(h, w))| {
                                !cse_anchors.contains(k) && (h > 1 || w > 1)
                            })
                            .map(|(&k, &v)| (k, v))
                            .collect()
                    } else {
                        BTreeMap::new()
                    },
                    declared_dynamic_formulas: if mode == SemanticCompareMode::StrictMemory {
                        sh.dynamic_formula_declarations().iter().copied().collect()
                    } else if mode == SemanticCompareMode::StrictOoxml {
                        let mut decls: BTreeSet<CellRef> =
                            sh.dynamic_formula_declarations().iter().copied().collect();
                        // OOXML writer emits `cm="1"` on formulas containing the `#` spill
                        // operator (e.g. `=SUM(A1#)`) so Excel does not inject legacy `@`.
                        for (cr, view) in sh.formula_cells() {
                            if view
                                .formula_ref()
                                .is_some_and(|f| f.as_cow().contains('#'))
                            {
                                decls.insert(cr);
                            }
                        }
                        decls
                    } else {
                        BTreeSet::new()
                    },
                    sparklines,
                    charts,
                    pictures,
                }
            })
            .collect();

        let mut names: Vec<(String, Option<usize>, String)> = wb
            .names
            .iter()
            .filter(|(n, _, _)| !n.starts_with("_sc_") && !n.starts_with("_xlnm."))
            .map(|(n, s, f)| (n.clone(), *s, normalize_formula_text(f)))
            .collect();
        names.sort();

        let mut pivots: Vec<SemanticPivot> = if is_ooxml_or_mem {
            wb.pivots.iter().map(SemanticPivot::from_model).collect()
        } else {
            Vec::new()
        };
        pivots.sort_by(|a, b| (a.target_sheet, a.anchor, &a.name).cmp(&(b.target_sheet, b.anchor, &b.name)));

        Self {
            default_style: default_style_explicit,
            date_system: wb.date_system,
            calc_manual: wb.calc_manual,
            precision_as_displayed: wb.precision_as_displayed,
            names,
            sheets,
            calc_iterate: is_ooxml_or_mem && wb.calc_iterate,
            calc_max_iterations: if is_ooxml_or_mem {
                wb.calc_max_iterations
            } else {
                100
            },
            calc_max_change_bits: if is_ooxml_or_mem {
                wb.calc_max_change.to_bits()
            } else {
                0.001_f64.to_bits()
            },
            pivots,
            cell_images: if is_ooxml_or_mem {
                wb.cell_images.clone()
            } else {
                BTreeMap::new()
            },
        }
    }

    fn diff(&self, actual: &Self, mode: SemanticCompareMode) -> Vec<String> {
        let mut diffs = Vec::new();
        macro_rules! cmp_wb {
            ($field:ident) => {
                if self.$field != actual.$field {
                    diffs.push(format!(
                        "wb.{}: expected {:?}\n  actual   {:?}",
                        stringify!($field),
                        self.$field,
                        actual.$field
                    ));
                }
            };
        }
        cmp_wb!(default_style);
        cmp_wb!(date_system);
        cmp_wb!(calc_manual);
        cmp_wb!(precision_as_displayed);
        cmp_wb!(names);
        cmp_wb!(calc_iterate);
        cmp_wb!(calc_max_iterations);
        cmp_wb!(calc_max_change_bits);
        cmp_wb!(pivots);
        cmp_wb!(cell_images);

        if self.sheets.len() != actual.sheets.len() {
            diffs.push(format!(
                "wb.sheets.len: expected {}, actual {}",
                self.sheets.len(),
                actual.sheets.len()
            ));
        }

        // Tolerance for quantized row heights / col widths (BIFF8 uses twips & 1/256 char).
        let axis_tol = match mode {
            SemanticCompareMode::Biff8Common => 2.0_f32,
            SemanticCompareMode::StrictOoxml => 1.0_f32,
            SemanticCompareMode::StrictMemory => 0.01_f32,
        };

        for (i, (a, b)) in self.sheets.iter().zip(&actual.sheets).enumerate() {
            let pfx = format!("sheet[{i}:{}]", a.name);
            macro_rules! cmp_sh {
                ($field:ident) => {
                    if a.$field != b.$field {
                        diffs.push(format!(
                            "{pfx}.{}: expected {:?}\n  actual   {:?}",
                            stringify!($field),
                            a.$field,
                            b.$field
                        ));
                    }
                };
            }
            cmp_sh!(name);
            cmp_sh!(visibility);
            cmp_sh!(cells);
            cmp_sh!(row_styles);
            cmp_sh!(col_styles);
            cmp_sh!(explicit_styles);
            cmp_sh!(rich);
            cmp_sh!(dv);
            cmp_sh!(merges);
            cmp_sh!(hidden_cols);
            cmp_sh!(hidden_rows);
            cmp_sh!(hidden_rows_user);
            cmp_sh!(effective_hidden_rows);
            cmp_sh!(notes);
            cmp_sh!(hyperlinks);
            cmp_sh!(freeze);
            cmp_sh!(zoom_scale);
            cmp_sh!(filter);
            cmp_sh!(tables);
            cmp_sh!(threads);
            cmp_sh!(cf);
            cmp_sh!(arrays);
            cmp_sh!(spilled);
            cmp_sh!(spill_shapes);
            cmp_sh!(declared_dynamic_formulas);
            cmp_sh!(sparklines);
            cmp_sh!(charts);
            cmp_sh!(pictures);

            if (a.default_row_height - b.default_row_height).abs() > axis_tol {
                diffs.push(format!(
                    "{pfx}.default_row_height: expected {}, actual {} (tol={axis_tol})",
                    a.default_row_height, b.default_row_height
                ));
            }
            if (a.default_col_width - b.default_col_width).abs() > axis_tol {
                diffs.push(format!(
                    "{pfx}.default_col_width: expected {}, actual {} (tol={axis_tol})",
                    a.default_col_width, b.default_col_width
                ));
            }

            for (label, ma, mb) in [
                ("custom_row_heights", &a.custom_row_heights, &b.custom_row_heights),
                ("custom_col_widths", &a.custom_col_widths, &b.custom_col_widths),
            ] {
                let keys: BTreeSet<u32> = ma.keys().chain(mb.keys()).copied().collect();
                for k in keys {
                    match (ma.get(&k), mb.get(&k)) {
                        (Some(&va), Some(&vb)) if (va - vb).abs() <= axis_tol => {}
                        (va, vb) => diffs.push(format!(
                            "{pfx}.{label}[{k}]: expected {va:?}, actual {vb:?} (tol={axis_tol})"
                        )),
                    }
                }
            }
        }
        diffs
    }
}

fn assert_workbook_semantic_eq(
    expected: &Workbook,
    actual: &Workbook,
    mode: SemanticCompareMode,
    context: &str,
) {
    let e = SemanticWorkbook::capture(expected, mode);
    let a = SemanticWorkbook::capture(actual, mode);
    let diffs = e.diff(&a, mode);
    assert!(
        diffs.is_empty(),
        "[{context}] semantic mismatch ({mode:?}, {} diff(s)):\n{}",
        diffs.len(),
        diffs.join("\n")
    );
}

fn assert_passthrough_parts_eq(
    before: &BTreeMap<String, Vec<u8>>,
    after: &BTreeMap<String, Vec<u8>>,
    required_parts: &[&str],
    context: &str,
) {
    for &part in required_parts {
        let want = before
            .get(part)
            .unwrap_or_else(|| panic!("[{context}] baseline missing part {part}"));
        let got = after
            .get(part)
            .unwrap_or_else(|| panic!("[{context}] saved output lost passthrough part {part}"));
        assert_eq!(
            got, want,
            "[{context}] passthrough part {part} bytes modified"
        );
    }
}

/// Helper: save to both `.xlsx` and `.xls`, reopen both, and validate semantic equivalence.
fn roundtrip_dual_format(wb: &Workbook, dir: &Path, tag: &str) -> (Workbook, Workbook) {
    let xlsx_path = dir.join(format!("{tag}.xlsx"));
    xlsx::save_atomic(&xlsx_path, wb)
        .unwrap_or_else(|e| panic!("[{tag}] save xlsx failed: {e:#}"));
    let (reopened_xlsx, diag_xlsx) = xlsx::load_diag(&xlsx_path)
        .unwrap_or_else(|e| panic!("[{tag}] load xlsx failed: {e:#}"));
    assert!(
        !diag_xlsx.has_fatal(),
        "[{tag}] xlsx load_diag fatal: {}",
        diag_xlsx.summary()
    );
    assert_workbook_semantic_eq(
        wb,
        &reopened_xlsx,
        SemanticCompareMode::StrictOoxml,
        &format!("{tag} -> xlsx roundtrip"),
    );

    let xls_path = dir.join(format!("{tag}.xls"));
    xlsx::save_atomic(&xls_path, wb)
        .unwrap_or_else(|e| panic!("[{tag}] save xls failed: {e:#}"));
    let reopened_xls =
        xlsx::load(&xls_path).unwrap_or_else(|e| panic!("[{tag}] load xls failed: {e:#}"));
    assert_workbook_semantic_eq(
        wb,
        &reopened_xls,
        SemanticCompareMode::Biff8Common,
        &format!("{tag} -> xls (xlsx::load) roundtrip"),
    );
    let reopened_xls_native = xls_read::load(&xls_path)
        .unwrap_or_else(|e| panic!("[{tag}] xls_read::load failed: {e:#}"));
    assert_workbook_semantic_eq(
        wb,
        &reopened_xls_native,
        SemanticCompareMode::Biff8Common,
        &format!("{tag} -> xls (xls_read::load) roundtrip"),
    );

    (reopened_xlsx, reopened_xls)
}

fn roundtrip_xlsx(wb: &Workbook, dir: &Path, tag: &str) -> Workbook {
    let path = dir.join(format!("{tag}.xlsx"));
    xlsx::save_atomic(&path, wb).unwrap_or_else(|e| panic!("[{tag}] save xlsx failed: {e:#}"));
    let (reopened, diag) =
        xlsx::load_diag(&path).unwrap_or_else(|e| panic!("[{tag}] load xlsx failed: {e:#}"));
    assert!(
        !diag.has_fatal(),
        "[{tag}] xlsx load_diag fatal: {}",
        diag.summary()
    );
    assert_workbook_semantic_eq(
        wb,
        &reopened,
        SemanticCompareMode::StrictOoxml,
        &format!("{tag} -> xlsx roundtrip"),
    );
    reopened
}

fn roundtrip_xls(wb: &Workbook, dir: &Path, tag: &str) -> (Workbook, std::path::PathBuf) {
    let path = dir.join(format!("{tag}.xls"));
    xlsx::save_atomic(&path, wb).unwrap_or_else(|e| panic!("[{tag}] save xls failed: {e:#}"));
    let reopened =
        xlsx::load(&path).unwrap_or_else(|e| panic!("[{tag}] load xls failed: {e:#}"));
    assert_workbook_semantic_eq(
        wb,
        &reopened,
        SemanticCompareMode::Biff8Common,
        &format!("{tag} -> xls roundtrip"),
    );
    (reopened, path)
}

// ============================================================================
// Category 1: XLS & XLSX Common Features — Full S0 → S1 → S2 → S3 Roundtrip
// ============================================================================

fn build_common_financial_workbook() -> Workbook {
    let mut wb = Workbook::new_blank();
    wb.date_system = DateSystem::D1900;
    wb.calc_manual = false;
    wb.precision_as_displayed = false;

    // Styles: rich financial header, currency, percentage, date, rotated/bordered, row & col styles
    let mut header_st = CellStyle {
        font: "Arial".into(),
        size: 12.0,
        bold: true,
        color: [255, 255, 255],
        fill: Some([28, 69, 135]),
        halign: 2,
        valign: 2,
        wrap: true,
        locked: true,
        ..Default::default()
    };
    header_st.set_all_borders(1, [12, 34, 68]);
    let header_sid = wb.styles.intern(header_st);

    let currency_sid = wb.styles.intern(CellStyle {
        font: "Arial".into(),
        size: 11.0,
        halign: 3,
        format: "#,##0.000".into(),
        border: [
            Border { style: 1, color: [40, 50, 60] },
            Border { style: 2, color: [10, 80, 120] },
            Border { style: 4, color: [120, 30, 40] },
            Border { style: 6, color: [80, 90, 20] },
        ],
        diagonal: Some(DiagBorder {
            style: "dashed".into(),
            color: [46, 109, 85],
            color_theme: None,
            up: true,
            down: false,
        }),
        ..Default::default()
    });

    let fancy_sid = wb.styles.intern(CellStyle {
        font: "Arial".into(),
        size: 11.0,
        bold: true,
        italic: true,
        underline: true,
        double_underline: true,
        accounting_underline: true,
        strikethrough: true,
        vert_align: 1,
        rotation: 45,
        shrink_to_fit: true,
        indent: 2,
        hidden: true,
        locked: false,
        fill: Some([245, 238, 210]),
        format: "0.00%".into(),
        ..Default::default()
    });

    let col_sid = wb.styles.intern(CellStyle {
        font: "Arial".into(),
        size: 10.5,
        fill: Some([235, 245, 255]),
        ..Default::default()
    });
    let row_sid = wb.styles.intern(CellStyle {
        font: "Arial".into(),
        size: 11.0,
        italic: true,
        fill: Some([248, 248, 230]),
        ..Default::default()
    });

    // Sheet 0: 主账簿
    {
        let sh = &mut wb.sheets[0];
        sh.name = "Ledger".into();
        sh.freeze = Some((2, 1));
        sh.zoom_scale = 115;
        sh.cols.set(0, 145.0);
        sh.cols.set(1, 128.0);
        sh.rows.set(0, 30.0);
        sh.rows.set(1, 24.0);
        sh.set_col_style(4, col_sid);
        sh.set_row_style(9, row_sid);

        // Title merge
        sh.set(0, 0, txt_cell("2026 年度财务对账总表 🧾"));
        sh.set_style(0, 0, header_sid);
        sh.merge_range(0, 0, 0, 3);

        // Headers
        for (c, label) in ["科目", "含税金额", "税额", "摘要备注"].iter().enumerate() {
            sh.set(1, c as u32, txt_cell(label));
            sh.set_style(1, c as u32, header_sid);
        }

        // Numeric precision, negative zero, exact RK/NUMBER boundaries, bool, errors
        sh.set(2, 0, txt_cell("华东营业收入"));
        sh.set(2, 1, num_cell(123_456.789));
        sh.set_style(2, 1, currency_sid);
        sh.set(2, 2, fml_cell("=B3*TaxRate"));
        sh.set_style(2, 2, currency_sid);
        sh.set(2, 3, fml_cell("=A3&\"-已核🌿\""));

        sh.set(3, 0, txt_cell("华南营业收入"));
        sh.set(3, 1, num_cell(-0.0)); // IEEE-754 negative zero!
        sh.set(3, 2, fml_cell("=B4*LocalFactor"));
        sh.set(3, 3, num_cell(std::f64::consts::PI));

        sh.set(4, 0, txt_cell("极小精度尾差"));
        sh.set(4, 1, num_cell(1e-12));
        sh.set(4, 2, num_cell(536_870_911.0));
        sh.set(4, 3, bool_cell(true));

        sh.set(5, 0, txt_cell("异常校验项"));
        sh.set(5, 1, num_cell(-9876.54));
        sh.set_style(5, 1, fancy_sid);
        sh.set(5, 2, fml_cell("=IF(D5,SUM(RevenueBand),0)"));
        sh.set(5, 3, bool_cell(false));

        sh.set(6, 0, txt_cell("错误值与零除"));
        sh.set(6, 1, err_cell(sheetcore::formula::ErrKind::Na));
        sh.set(6, 2, fml_cell("=1/0"));
        sh.set(6, 3, num_cell(0.1 + 0.2));

        // Long shared string crossing BIFF8 8224-byte SST CONTINUE boundary + surrogate pair
        let long_memo = format!("{}🧾凭证尾", "账".repeat(4200));
        sh.set(7, 0, txt_cell(&long_memo));
        sh.set(7, 1, txt_cell(&long_memo));

        // Rich text cell with multi-run CJK + emoji + explicit typography
        let runs = vec![
            RichRun {
                bold: true,
                font: Some("Arial".into()),
                size: Some(12.0),
                color: Some([200, 20, 30]),
                ..RichRun::plain("凭证🧾")
            },
            RichRun {
                italic: true,
                underline: true,
                strikethrough: true,
                vert_align: 2,
                font: Some("Arial".into()),
                size: Some(10.5),
                color: Some([15, 70, 180]),
                ..RichRun::plain("复核通过")
            },
        ];
        sh.set(8, 0, txt_cell(&runs_text(&runs)));
        sh.rich.insert((8, 0), runs);
        sh.rich_dirty = true;

        // Second merge
        sh.set(10, 1, txt_cell("审批签字区"));
        sh.merge_range(10, 1, 11, 2);

        // Hidden rows & cols
        sh.hidden_rows_user.insert(12);
        sh.hidden_rows_user.insert(13);
        sh.hidden_cols.insert(6);
        sh.layout_dirty = true;

        // Classic notes (multi-line CJK + emoji)
        sh.notes.insert(
            CellRef::new(2, 1),
            Note {
                r: 2,
                c: 1,
                author: "审计员🌿".into(),
                text: "已核对银行回单\n金额无误".into(),
            },
        );
        sh.notes.insert(
            CellRef::new(3, 1),
            Note {
                r: 3,
                c: 1,
                author: "Reviewer".into(),
                text: "Negative zero sentinel".into(),
            },
        );
        sh.notes_dirty = true;

        // Hyperlinks (external HTTPS + mailto + internal sheet location)
        sh.hyperlinks.insert(
            (2, 0),
            Hyperlink {
                target: "https://finance.example.com/ledger/2026".into(),
                external: true,
                ..Default::default()
            },
        );
        sh.hyperlinks.insert(
            (3, 0),
            Hyperlink {
                location: "Summary!A1".into(),
                external: false,
                ..Default::default()
            },
        );
        sh.hyperlinks_dirty = true;

        // Data Validation: Whole Between, Inline List, Cross-sheet List, Custom formula
        sh.dv = vec![
            DataValidation {
                ranges: vec![(2, 1, 5, 1)],
                kind: DvKind::Decimal,
                op: DvOp::Between,
                f1: "-1000000".into(),
                f2: "1000000".into(),
                error_style: DvStyle::Stop,
                allow_blank: true,
                show_dropdown: true,
                show_prompt: true,
                show_error: true,
                prompt_title: "金额输入".into(),
                prompt_msg: "请输入有效金额".into(),
                error_title: "金额越界".into(),
                error_msg: "超出单笔限额".into(),
                multi_select: false,
                pill_style: false,
                option_colors: Vec::new(),
                cascade_clear: false,
            },
            DataValidation {
                ranges: vec![(8, 2, 8, 3)],
                kind: DvKind::List,
                op: DvOp::Between,
                f1: "\"已审核,待复核,退回🌿\"".into(),
                f2: String::new(),
                error_style: DvStyle::Warning,
                allow_blank: false,
                show_dropdown: true,
                show_prompt: true,
                show_error: true,
                prompt_title: "状态".into(),
                prompt_msg: "选择审批状态".into(),
                error_title: "提醒".into(),
                error_msg: "非预设状态".into(),
                multi_select: false,
                pill_style: false,
                option_colors: Vec::new(),
                cascade_clear: false,
            },
            DataValidation {
                ranges: vec![(9, 2, 9, 2)],
                kind: DvKind::List,
                op: DvOp::Between,
                f1: "Summary!$A$1:$A$3".into(),
                f2: String::new(),
                error_style: DvStyle::Information,
                allow_blank: true,
                show_dropdown: true,
                show_prompt: false,
                show_error: true,
                prompt_title: String::new(),
                prompt_msg: String::new(),
                error_title: "部门".into(),
                error_msg: "请选择有效部门".into(),
                multi_select: false,
                pill_style: false,
                option_colors: Vec::new(),
                cascade_clear: false,
            },
            DataValidation {
                ranges: vec![(4, 2, 4, 2)],
                kind: DvKind::Custom,
                op: DvOp::Between,
                f1: "MOD(C5,1)=0".into(),
                f2: String::new(),
                error_style: DvStyle::Stop,
                allow_blank: true,
                show_dropdown: true,
                show_prompt: false,
                show_error: true,
                prompt_title: String::new(),
                prompt_msg: String::new(),
                error_title: "整数".into(),
                error_msg: "须为整数".into(),
                multi_select: false,
                pill_style: false,
                option_colors: Vec::new(),
                cascade_clear: false,
            },
        ];
        sh.dv_dirty = true;
    }

    // Sheet 1: 汇总 Summary
    let mut summary = Sheet::new("Summary");
    summary.zoom_scale = 90;
    summary.set(0, 0, txt_cell("华东"));
    summary.set(1, 0, txt_cell("华南"));
    summary.set(2, 0, txt_cell("华北"));
    summary.set(0, 1, fml_cell("=SUM(Ledger!B3:B6)"));
    summary.set(1, 1, fml_cell("=Ledger!C3+Ledger!C6"));
    summary.notes.insert(
        CellRef::new(0, 1),
        Note {
            r: 0,
            c: 1,
            author: "CFO".into(),
            text: "跨表合计核验".into(),
        },
    );
    summary.notes_dirty = true;
    wb.sheets.push(summary);

    // Sheet 2: Hidden audit scratchpad
    let mut hidden_sheet = Sheet::new("AuditHidden");
    hidden_sheet.set(0, 0, num_cell(2026.0));
    hidden_sheet.set_visibility(SheetVisibility::Hidden);
    wb.sheets.push(hidden_sheet);

    // Defined names: workbook-scoped + sheet-scoped
    wb.names = vec![
        ("TaxRate".into(), None, "0.13".into()),
        ("RevenueBand".into(), None, "Ledger!$B$3:$B$6".into()),
        ("LocalFactor".into(), Some(0), "1.05".into()),
    ];
    wb.names_dirty = true;

    recalc_all_force(&mut wb);
    wb
}

#[test]
fn cat1_common_financial_workbook_dual_format_s0_s1_s2_s3_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let mut wb = build_common_financial_workbook();

    // S0: Initial state
    let s0 = wb.clone();
    let (s0_xlsx, s0_xls) = roundtrip_dual_format(&s0, dir.path(), "cat1_s0");
    // Hard check: -0.0 bit preserved in BIFF8
    let Value::Number(neg_zero_xls) = s0_xls.sheets[0].value(3, 1) else {
        panic!("expected -0.0 number at B4 in S0 xls");
    };
    assert_eq!(neg_zero_xls.to_bits(), (-0.0_f64).to_bits());

    // S1: Real edits via WorkbookTx + UndoStack (cell edit, defined name update, structural row insert)
    let mut undo = UndoStack::new();

    let c1 = WorkbookTx::execute(
        &mut wb,
        TxIntent::from_cell_batch(
            0,
            vec![
                CellWrite::cell(2, 1, num_cell(200_000.5)),
                CellWrite::cell(3, 1, num_cell(-0.0)),
                CellWrite::cell(4, 1, num_cell(3.14159265358979)),
            ],
        ),
        (0, 2, 1),
    )
    .unwrap();
    assert!(undo.push_tx(c1) > 0);

    let c2 = WorkbookTx::execute(
        &mut wb,
        TxIntent::from_defined_names(DefinedNameIntent::Update {
            index: 0,
            name: "TaxRate".into(),
            scope: None,
            formula: "0.09".into(),
        }),
        (0, 2, 2),
    )
    .unwrap();
    assert!(undo.push_tx(c2) > 0);

    // Structural row insert at row 2 shifts formulas, merges, DV, notes, hyperlinks, hidden rows, names!
    let c3 = WorkbookTx::execute(
        &mut wb,
        TxIntent::from_structural(0, &Structural::InsertRows { at: 2, n: 1 }),
        (0, 2, 0),
    )
    .unwrap();
    assert!(undo.push_tx(c3) > 0);

    recalc_all_force(&mut wb);
    let s1 = wb.clone();
    // Verify edits actually shifted and recalculated
    assert_eq!(s1.sheets[0].value(3, 1), Value::Number(200_000.5));
    assert_eq!(s1.sheets[0].value(3, 2), Value::Number(200_000.5 * 0.09));
    assert_eq!(s1.names[1].2, "Ledger!$B$4:$B$7");

    let (mut s1_xlsx, mut s1_xls) = roundtrip_dual_format(&s1, dir.path(), "cat1_s1");
    // Reopened workbooks recalculate identically to S1!
    recalc_all_force(&mut s1_xlsx);
    recalc_all_force(&mut s1_xls);
    assert_workbook_semantic_eq(&s1, &s1_xlsx, SemanticCompareMode::StrictOoxml, "S1 xlsx post-recalc");
    assert_workbook_semantic_eq(&s1, &s1_xls, SemanticCompareMode::Biff8Common, "S1 xls post-recalc");

    // S2: Undo all 3 transactions back to S0
    for _ in 0..3 {
        let res = undo.undo_workbook(&mut wb, allow_all).unwrap();
        assert_eq!(res.skipped, 0);
    }
    recalc_all_force(&mut wb);
    let s2 = wb.clone();
    assert_workbook_semantic_eq(&s0, &s2, SemanticCompareMode::StrictMemory, "S2 ≡ S0 in-memory");
    let (s2_xlsx, s2_xls) = roundtrip_dual_format(&s2, dir.path(), "cat1_s2");
    assert_workbook_semantic_eq(&s0_xlsx, &s2_xlsx, SemanticCompareMode::StrictOoxml, "S2_xlsx ≡ S0_xlsx");
    assert_workbook_semantic_eq(&s0_xls, &s2_xls, SemanticCompareMode::Biff8Common, "S2_xls ≡ S0_xls");

    // S3: Redo all 3 transactions back to S1
    for _ in 0..3 {
        let res = undo.redo_workbook(&mut wb, allow_all).unwrap();
        assert_eq!(res.skipped, 0);
    }
    recalc_all_force(&mut wb);
    let s3 = wb.clone();
    assert_workbook_semantic_eq(&s1, &s3, SemanticCompareMode::StrictMemory, "S3 ≡ S1 in-memory");
    let (s3_xlsx, s3_xls) = roundtrip_dual_format(&s3, dir.path(), "cat1_s3");
    assert_workbook_semantic_eq(&s1_xlsx, &s3_xlsx, SemanticCompareMode::StrictOoxml, "S3_xlsx ≡ S1_xlsx");
    assert_workbook_semantic_eq(&s1_xls, &s3_xls, SemanticCompareMode::Biff8Common, "S3_xls ≡ S1_xls");
}

#[test]
fn cat1_date_systems_1900_and_1904_dual_format_s0_s1_s2_s3_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    for (sys, expected_serial, expected_leap_serial, tag) in [
        (DateSystem::D1900, 45_352.0, 60.0, "d1900"),
        (DateSystem::D1904, 43_890.0, 59.0, "d1904"),
    ] {
        let mut wb = Workbook::new_blank();
        wb.date_system = sys;
        let date_iso = wb.styles.intern(CellStyle {
            format: "yyyy-mm-dd".into(),
            ..Default::default()
        });
        let date_short = wb.styles.intern(CellStyle {
            format: "mm-dd-yy".into(),
            ..Default::default()
        });
        {
            let sh = &mut wb.sheets[0];
            sh.name = "Dates".into();
            sh.set(0, 0, fml_cell("=DATE(2024,3,1)"));
            sh.set_style(0, 0, date_iso);
            sh.set(
                1,
                0,
                fml_cell(if sys.is_1904() {
                    "=DATE(1904,2,29)"
                } else {
                    "=DATE(1900,2,29)"
                }),
            );
            sh.set_style(1, 0, date_short);
            sh.set(2, 0, fml_cell("=YEAR(A1)*10000+MONTH(A1)*100+DAY(A1)"));
            sh.set(3, 0, fml_cell("=TEXT(A1,\"yyyy-mm-dd\")"));
            sh.set(4, 0, num_cell(expected_serial + 10.0));
            sh.set_style(4, 0, date_iso);
            sh.set(5, 0, fml_cell("=A5-A1"));
        }
        recalc_all_force(&mut wb);
        assert_eq!(wb.sheets[0].value(0, 0), Value::Number(expected_serial));
        assert_eq!(wb.sheets[0].value(1, 0), Value::Number(expected_leap_serial));
        assert_eq!(wb.sheets[0].value(2, 0), Value::Number(20240301.0));
        assert_eq!(wb.sheets[0].value(3, 0), Value::Text("2024-03-01".into()));
        assert_eq!(wb.display_cell(0, 0, 0), "2024-03-01");
        assert_eq!(wb.display_cell(0, 4, 0), "2024-03-11");

        // S0
        let s0 = wb.clone();
        let (s0_xlsx, s0_xls) = roundtrip_dual_format(&s0, dir.path(), &format!("{tag}_s0"));
        assert_eq!(s0_xlsx.display_cell(0, 0, 0), "2024-03-01");
        assert_eq!(s0_xls.display_cell(0, 0, 0), "2024-03-01");
        assert_eq!(s0_xlsx.display_cell(0, 4, 0), "2024-03-11");
        assert_eq!(s0_xls.display_cell(0, 4, 0), "2024-03-11");

        // S1: Edit date formula + serial via WorkbookTx
        let mut undo = UndoStack::new();
        let commit = WorkbookTx::execute(
            &mut wb,
            TxIntent::from_cell_batch(
                0,
                vec![
                    CellWrite::cell(0, 0, fml_cell("=DATE(2026,11,16)")),
                    CellWrite::cell(4, 0, num_cell(expected_serial + 30.0)),
                ],
            ),
            (0, 0, 0),
        )
        .unwrap();
        undo.push_tx(commit);
        recalc_all_force(&mut wb);
        let s1 = wb.clone();
        let (s1_xlsx, s1_xls) = roundtrip_dual_format(&s1, dir.path(), &format!("{tag}_s1"));
        assert_eq!(s1_xlsx.display_cell(0, 0, 0), "2026-11-16");
        assert_eq!(s1_xls.display_cell(0, 0, 0), "2026-11-16");

        // S2: Undo ≡ S0
        undo.undo_workbook(&mut wb, allow_all).unwrap();
        recalc_all_force(&mut wb);
        let s2 = wb.clone();
        assert_workbook_semantic_eq(&s0, &s2, SemanticCompareMode::StrictMemory, &format!("{tag} S2≡S0"));
        let (s2_xlsx, s2_xls) = roundtrip_dual_format(&s2, dir.path(), &format!("{tag}_s2"));
        assert_workbook_semantic_eq(&s0_xlsx, &s2_xlsx, SemanticCompareMode::StrictOoxml, &format!("{tag} S2≡S0 xlsx"));
        assert_workbook_semantic_eq(&s0_xls, &s2_xls, SemanticCompareMode::Biff8Common, &format!("{tag} S2≡S0 xls"));

        // S3: Redo ≡ S1
        undo.redo_workbook(&mut wb, allow_all).unwrap();
        recalc_all_force(&mut wb);
        let s3 = wb.clone();
        assert_workbook_semantic_eq(&s1, &s3, SemanticCompareMode::StrictMemory, &format!("{tag} S3≡S1"));
        let (s3_xlsx, s3_xls) = roundtrip_dual_format(&s3, dir.path(), &format!("{tag}_s3"));
        assert_workbook_semantic_eq(&s1_xlsx, &s3_xlsx, SemanticCompareMode::StrictOoxml, &format!("{tag} S3≡S1 xlsx"));
        assert_workbook_semantic_eq(&s1_xls, &s3_xls, SemanticCompareMode::Biff8Common, &format!("{tag} S3≡S1 xls"));
    }
}

#[test]
fn cat1_autofilter_xlsx_full_roundtrip_and_biff8_explicit_contract_s0_s1_s2_s3() {
    let dir = tempfile::tempdir().unwrap();
    let mut wb = Workbook::new_blank();
    {
        let sh = &mut wb.sheets[0];
        sh.name = "Orders".into();
        sh.set(0, 0, txt_cell("区域"));
        sh.set(0, 1, txt_cell("金额"));
        for (r, (region, amt)) in [
            (1u32, ("华东", 120.0)),
            (2, ("华南", 80.0)),
            (3, ("华东", 260.0)),
            (4, ("华北", 50.0)),
        ] {
            sh.set(r, 0, txt_cell(region));
            sh.set(r, 1, num_cell(amt));
        }
        sh.set(6, 0, txt_cell("手动隐藏说明行"));
        sh.hidden_rows_user.insert(6);

        let mut f = Filter::new(0, 0, 4, 1);
        f.allows
            .insert(0, ["华东".to_owned()].into_iter().collect());
        f.criteria.insert(1, Criterion::new(CmpOp::Ge, "100"));
        sh.filter = Some(f);
        sh.hidden_rows = sh.filtered_rows(&wb.styles, wb.date_system);
        sh.filter_dirty = true;
        sh.layout_dirty = true;
    }

    // Verify S0 filter hid rows 2 & 4 (and manual hidden row 6 is separate)
    assert!(wb.sheets[0].hidden_rows.contains(&2));
    assert!(wb.sheets[0].hidden_rows.contains(&4));
    assert!(!wb.sheets[0].hidden_rows.contains(&1));
    assert!(wb.sheets[0].hidden_rows_user.contains(&6));

    // M2: BIFF8 natively supports 1-value `allows` + numeric `Ge` AutoFilter with zero warnings,
    // while advanced OOXML-only filters (cell colours) MUST still emit explicit compatibility warnings.
    let warns = xls_write::compatibility_warnings(&wb);
    assert!(
        warns.is_empty(),
        "modeled BIFF8 AutoFilter must not emit false warnings: {warns:?}"
    );
    {
        let mut ooxml_only = wb.clone();
        ooxml_only.sheets[0].filter.as_mut().unwrap().color_filters
            .insert(0, ColorFilter::Fill(Some([255, 0, 0])));
        let warns_ooxml = xls_write::compatibility_warnings(&ooxml_only);
        assert!(
            warns_ooxml.iter().any(|w| w.contains("筛选")),
            "XLS compatibility warnings must explicitly mention unmodeled AutoFilter: {warns_ooxml:?}"
        );
    }

    // S0: XLSX + XLS native AutoFilter roundtrip (preserves filter + filtered vs manual hidden rows)
    let s0 = wb.clone();
    let (s0_xlsx, s0_xls) = roundtrip_dual_format(&s0, dir.path(), "cat1_af_s0");
    assert!(s0_xlsx.sheets[0].filter.is_some());
    assert!(s0_xls.sheets[0].filter.is_some());
    assert!(s0_xls.sheets[0].hidden_rows.contains(&2));
    assert!(s0_xls.sheets[0].hidden_rows.contains(&4));
    assert!(s0_xls.sheets[0].hidden_rows_user.contains(&6));

    // S1: Structural insert row inside AutoFilter + cell edit via WorkbookTx
    let mut undo = UndoStack::new();
    let c1 = WorkbookTx::execute(
        &mut wb,
        TxIntent::from_structural(0, &Structural::InsertRows { at: 2, n: 1 }),
        (0, 2, 0),
    )
    .unwrap();
    undo.push_tx(c1);
    let c2 = WorkbookTx::execute(
        &mut wb,
        TxIntent::from_cell_batch(
            0,
            vec![
                CellWrite::cell(2, 0, txt_cell("华西")),
                CellWrite::cell(2, 1, num_cell(300.0)),
            ],
        ),
        (0, 2, 0),
    )
    .unwrap();
    undo.push_tx(c2);
    let filter_before = wb.sheets[0].filter.clone();
    let hidden_before = wb.sheets[0].hidden_rows.clone();
    let hidden_after = wb.sheets[0].filtered_rows(&wb.styles, wb.date_system);
    wb.sheets[0].hidden_rows = hidden_after.clone();
    wb.sheets[0].filter_dirty = true;
    undo.push_meta(
        "重新应用筛选",
        (0, 2, 0),
        MetaEdit {
            sheet: 0,
            filter: Some((
                filter_before.clone(),
                filter_before,
                hidden_before,
                hidden_after,
            )),
            ..Default::default()
        },
    );

    let s1 = wb.clone();
    let (s1_xlsx, s1_xls) = roundtrip_dual_format(&s1, dir.path(), "cat1_af_s1");
    assert_eq!(s1_xlsx.sheets[0].filter.as_ref().unwrap().range, (0, 0, 5, 1));
    assert_eq!(s1_xls.sheets[0].filter.as_ref().unwrap().range, (0, 0, 5, 1));
    assert!(s1_xls.sheets[0].hidden_rows.contains(&2)); // newly inserted "华西" hidden by filter

    // S2: Undo ≡ S0 (pure UndoStack replay, zero manual patching)
    undo.undo_workbook(&mut wb, allow_all).unwrap();
    undo.undo_workbook(&mut wb, allow_all).unwrap();
    undo.undo_workbook(&mut wb, allow_all).unwrap();
    let s2 = wb.clone();
    assert_workbook_semantic_eq(&s0, &s2, SemanticCompareMode::StrictMemory, "AF S2≡S0");
    let (s2_xlsx, s2_xls) = roundtrip_dual_format(&s2, dir.path(), "cat1_af_s2");
    assert_workbook_semantic_eq(&s0_xlsx, &s2_xlsx, SemanticCompareMode::StrictOoxml, "AF S2≡S0 xlsx");
    assert_workbook_semantic_eq(&s0_xls, &s2_xls, SemanticCompareMode::Biff8Common, "AF S2≡S0 xls");

    // S3: Redo ≡ S1 (pure UndoStack replay, zero manual patching)
    undo.redo_workbook(&mut wb, allow_all).unwrap();
    undo.redo_workbook(&mut wb, allow_all).unwrap();
    undo.redo_workbook(&mut wb, allow_all).unwrap();
    let s3 = wb.clone();
    assert_workbook_semantic_eq(&s1, &s3, SemanticCompareMode::StrictMemory, "AF S3≡S1");
    let (s3_xlsx, s3_xls) = roundtrip_dual_format(&s3, dir.path(), "cat1_af_s3");
    assert_workbook_semantic_eq(&s1_xlsx, &s3_xlsx, SemanticCompareMode::StrictOoxml, "AF S3≡S1 xlsx");
    assert_workbook_semantic_eq(&s1_xls, &s3_xls, SemanticCompareMode::Biff8Common, "AF S3≡S1 xls");
}

// ============================================================================
// Category 2A: XLSX-Exclusive Preservation Contracts (S0 → S1 → S2 → S3)
// ============================================================================

#[test]
fn cat2_xlsx_dynamic_array_same_value_tail_overwrite_without_recalc_s0_s1_s2_s3() {
    let dir = tempfile::tempdir().unwrap();

    for calc_manual in [false, true] {
        let mode_tag = if calc_manual { "manual" } else { "auto" };
        let mut wb = Workbook::new_blank();
        wb.calc_manual = calc_manual;
        {
            let sh = &mut wb.sheets[0];
            sh.name = "DynArr".into();
            // Dynamic array 3x2: A1:B3 -> [[11,12],[13,14],[15,16]]
            sh.set_with_dynamic_declaration(0, 0, fml_cell("=SEQUENCE(3,2)+10"), true);
            // Downstream spill ref A1# -> 81
            sh.set(0, 3, fml_cell("=SUM(A1#)"));
            // Scalar dynamic formula declaration (1x1)
            sh.set_with_dynamic_declaration(5, 0, fml_cell("=SEQUENCE(1,1)+99"), true);
            // Legacy CSE array formula on D5:E5
            sh.set(4, 3, fml_cell("={10,20}*2"));
            sh.arrays.push((CellRef::new(4, 3), (4, 3, 4, 4)));
        }
        recalc_all_force(&mut wb);
        assert_eq!(wb.sheets[0].value(0, 0), Value::Number(11.0));
        assert_eq!(wb.sheets[0].value(1, 1), Value::Number(14.0)); // B2 is spilled tail!
        assert!(wb.sheets[0].spilled.contains(&CellRef::new(1, 1)));
        assert_eq!(wb.sheets[0].value(0, 3), Value::Number(81.0));
        assert!(wb.sheets[0].is_declared_dynamic_formula(0, 0));
        assert!(wb.sheets[0].is_declared_dynamic_formula(5, 0));

        // S0: Save & reopen .xlsx
        let s0 = wb.clone();
        let s0_reopened = roundtrip_xlsx(&s0, dir.path(), &format!("dyn_{mode_tag}_s0"));
        assert!(s0_reopened.sheets[0].spilled.contains(&CellRef::new(1, 1)));
        assert_eq!(
            s0_reopened.sheets[0].spill_shapes.get(&CellRef::new(0, 0)),
            Some(&(3, 2))
        );
        assert_eq!(
            s0_reopened.sheets[0].arrays,
            vec![(CellRef::new(4, 3), (4, 3, 4, 4))]
        );

        // S1: Same-value overwrite of spill tail B2 (14.0 -> 14.0) WITHOUT recalculation!
        let mut undo = UndoStack::new();
        let commit = WorkbookTx::execute(
            &mut wb,
            TxIntent::from_cell_batch(0, vec![CellWrite::cell(1, 1, num_cell(14.0))]),
            (0, 1, 1),
        )
        .unwrap();
        assert!(
            !commit.delta.is_empty(),
            "[{mode_tag}] same-value spill-tail overwrite MUST produce a reversible tx delta"
        );
        assert!(undo.push_tx(commit) > 0);
        assert!(
            !wb.sheets[0].spilled.contains(&CellRef::new(1, 1)),
            "[{mode_tag}] B2 must immediately leave `spilled` upon same-value user overwrite"
        );

        // Immediately save WITHOUT calling recalc!
        let s1_path = dir.path().join(format!("dyn_{mode_tag}_s1.xlsx"));
        xlsx::save_atomic(&s1_path, &wb).unwrap();
        let (mut s1_reopened, diag) = xlsx::load_diag(&s1_path).unwrap();
        assert!(!diag.has_fatal(), "{}", diag.summary());

        // User input B2=14.0 MUST survive and MUST NOT be re-claimed as spilled!
        assert_eq!(s1_reopened.sheets[0].value(1, 1), Value::Number(14.0));
        assert!(
            !s1_reopened.sheets[0].spilled.contains(&CellRef::new(1, 1)),
            "[{mode_tag}] reopened B2 must remain owned user input, NOT spilled tail"
        );
        assert!(s1_reopened.sheets[0].is_declared_dynamic_formula(0, 0));
        if calc_manual {
            // Manual mode preserves cached anchor value 11.0 while retiring obsolete tails
            assert_eq!(s1_reopened.sheets[0].value(0, 0), Value::Number(11.0));
            assert_eq!(s1_reopened.sheets[0].value(2, 1), Value::Empty);
            // Recalculating after reopen detects the blocker B2 -> #SPILL! while keeping B2=14.0
            recalc_all_force(&mut s1_reopened);
            assert_eq!(
                s1_reopened.sheets[0].value(0, 0),
                Value::Error(sheetcore::formula::ErrKind::Spill)
            );
            assert_eq!(s1_reopened.sheets[0].value(1, 1), Value::Number(14.0));
        } else {
            // Auto mode recalculates snapshot on save -> #SPILL! at A1, B2=14.0 preserved
            assert_eq!(
                s1_reopened.sheets[0].value(0, 0),
                Value::Error(sheetcore::formula::ErrKind::Spill)
            );
            assert_eq!(s1_reopened.sheets[0].value(2, 1), Value::Empty);
        }

        // S2: Undo restores B2 back into `spilled`!
        let undone = undo.undo_workbook(&mut wb, allow_all).unwrap();
        assert_eq!(undone.skipped, 0);
        assert!(wb.sheets[0].spilled.contains(&CellRef::new(1, 1)));
        assert_workbook_semantic_eq(
            &s0,
            &wb,
            SemanticCompareMode::StrictMemory,
            &format!("dyn_{mode_tag} S2≡S0"),
        );
        let s2_reopened = roundtrip_xlsx(&wb, dir.path(), &format!("dyn_{mode_tag}_s2"));
        assert_workbook_semantic_eq(
            &s0_reopened,
            &s2_reopened,
            SemanticCompareMode::StrictOoxml,
            &format!("dyn_{mode_tag} S2_xlsx≡S0_xlsx"),
        );

        // S3: Redo restores same-value user ownership on B2 WITHOUT recalc -> save & reopen!
        let redone = undo.redo_workbook(&mut wb, allow_all).unwrap();
        assert_eq!(redone.skipped, 0);
        assert!(!wb.sheets[0].spilled.contains(&CellRef::new(1, 1)));
        let s3_path = dir.path().join(format!("dyn_{mode_tag}_s3.xlsx"));
        xlsx::save_atomic(&s3_path, &wb).unwrap();
        let s3_reopened = xlsx::load(&s3_path).unwrap();
        assert_eq!(s3_reopened.sheets[0].value(1, 1), Value::Number(14.0));
        assert!(!s3_reopened.sheets[0].spilled.contains(&CellRef::new(1, 1)));
        // Compare against fresh load of s1_path (before we ran recalc on s1_reopened in manual mode)
        let s1_fresh = xlsx::load(&s1_path).unwrap();
        assert_workbook_semantic_eq(
            &s1_fresh,
            &s3_reopened,
            SemanticCompareMode::StrictOoxml,
            &format!("dyn_{mode_tag} S3_xlsx≡S1_xlsx"),
        );
    }
}

#[test]
fn cat2_xlsx_multi_tables_independent_filters_and_calculated_columns_s0_s1_s2_s3() {
    let dir = tempfile::tempdir().unwrap();
    let mut wb = Workbook::new_blank();
    let fill_east = wb.styles.intern(CellStyle {
        fill: Some([210, 235, 255]),
        ..Default::default()
    });
    let fill_west = wb.styles.intern(CellStyle {
        fill: Some([255, 225, 210]),
        ..Default::default()
    });
    {
        let sh = &mut wb.sheets[0];
        sh.name = "Tables".into();

        // Table 1 (left side-by-side): EastSales A1:D5 with calculated column & text filter
        for (c, h) in ["区域", "数量", "单价", "总额"].iter().enumerate() {
            sh.set(0, c as u32, txt_cell(h));
        }
        for (i, (reg, qty, price)) in [
            ("上海", 10.0, 25.0),
            ("杭州", 20.0, 15.0),
            ("上海", 5.0, 40.0),
            ("南京", 8.0, 30.0),
        ]
        .iter()
        .enumerate()
        {
            let r = (i + 1) as u32;
            sh.set(r, 0, txt_cell(reg));
            sh.set(r, 1, num_cell(*qty));
            sh.set(r, 2, num_cell(*price));
            sh.set(r, 3, fml_cell("=[@数量]*[@单价]"));
            if *reg == "上海" {
                sh.set_style(r, 0, fill_east);
            }
        }
        let mut f_east = Filter::new(0, 0, 4, 3);
        f_east
            .allows
            .insert(0, ["上海".to_owned()].into_iter().collect());
        sh.tables.push(Table {
            name: "EastSales".into(),
            display: "EastSales".into(),
            range: (0, 0, 4, 3),
            columns: vec!["区域".into(), "数量".into(), "单价".into(), "总额".into()],
            column_ids: vec![11, 12, 13, 14],
            header_row: true,
            totals_row: false,
            style_name: "TableStyleMedium2".into(),
            filter: Some(Box::new(f_east)),
            ..Default::default()
        });

        // Table 2 (right side-by-side): WestSales F1:H6 with totals row & color filter
        for (offset, h) in ["分支", "收入", "净额"].iter().enumerate() {
            sh.set(0, 5 + offset as u32, txt_cell(h));
        }
        for (i, (branch, rev)) in [("成都", 100.0), ("重庆", 200.0), ("成都", 150.0), ("西安", 80.0)]
            .iter()
            .enumerate()
        {
            let r = (i + 1) as u32;
            sh.set(r, 5, txt_cell(branch));
            sh.set(r, 6, num_cell(*rev));
            sh.set(r, 7, fml_cell("=[@收入]*0.9"));
            if *branch == "成都" {
                sh.set_style(r, 5, fill_west);
            }
        }
        sh.set(5, 5, txt_cell("总计"));
        sh.set(5, 6, fml_cell("=SUBTOTAL(109,WestSales[收入])"));
        sh.set(5, 7, fml_cell("=SUM(WestSales[净额])"));
        let mut f_west = Filter::new(0, 5, 4, 7);
        f_west.set_col_colors(5, vec![ColorFilter::Fill(Some([255, 225, 210]))]);
        sh.tables.push(Table {
            name: "WestSales".into(),
            display: "WestSales".into(),
            range: (0, 5, 5, 7),
            columns: vec!["分支".into(), "收入".into(), "净额".into()],
            column_ids: vec![21, 22, 23],
            header_row: true,
            totals_row: true,
            style_name: "TableStyleMedium7".into(),
            filter: Some(Box::new(f_west)),
            ..Default::default()
        });

        // Table 3 (stacked below EastSales): TaxTable A9:C12 with independent filter
        sh.set(8, 0, txt_cell("税种"));
        sh.set(8, 1, txt_cell("基数"));
        sh.set(8, 2, txt_cell("应缴"));
        for (i, (kind, base)) in [("增值税", 1000.0), ("印花税", 500.0), ("增值税", 2000.0)]
            .iter()
            .enumerate()
        {
            let r = 9 + i as u32;
            sh.set(r, 0, txt_cell(kind));
            sh.set(r, 1, num_cell(*base));
            sh.set(r, 2, fml_cell("=[@基数]*0.06"));
        }
        let mut f_tax = Filter::new(8, 0, 11, 2);
        f_tax
            .allows
            .insert(0, ["增值税".to_owned()].into_iter().collect());
        sh.tables.push(Table {
            name: "TaxTable".into(),
            display: "TaxTable".into(),
            range: (8, 0, 11, 2),
            columns: vec!["税种".into(), "基数".into(), "应缴".into()],
            column_ids: vec![31, 32, 33],
            header_row: true,
            totals_row: false,
            style_name: "TableStyleLight9".into(),
            filter: Some(Box::new(f_tax)),
            ..Default::default()
        });

        // Summary formula referencing structured table columns
        sh.set(14, 0, fml_cell("=SUM(EastSales[总额])+SUM(TaxTable[应缴])"));
        sh.hidden_rows_user.insert(16);
        sh.set(16, 0, txt_cell("手动隐藏行"));
        sh.hidden_rows = sh.filtered_rows(&wb.styles, wb.date_system);
        sh.tables_dirty = true;
        sh.filter_dirty = true;
    }
    recalc_all_force(&mut wb);

    // S0
    let s0 = wb.clone();
    let s0_reopened = roundtrip_xlsx(&s0, dir.path(), "cat2_tables_s0");
    assert_eq!(s0_reopened.sheets[0].tables.len(), 3);
    assert_eq!(s0_reopened.sheets[0].filters().count(), 3);

    // S1: Insert row inside EastSales (shifts stacked TaxTable down and expands EastSales + WestSales!)
    let mut undo = UndoStack::new();
    let c1 = WorkbookTx::execute(
        &mut wb,
        TxIntent::from_structural(0, &Structural::InsertRows { at: 2, n: 1 }),
        (0, 2, 0),
    )
    .unwrap();
    undo.push_tx(c1);
    let c2 = WorkbookTx::execute(
        &mut wb,
        TxIntent::from_cell_batch(
            0,
            vec![
                CellWrite::cell(2, 0, txt_cell("上海")),
                CellWrite::cell(2, 1, num_cell(12.0)),
                CellWrite::cell(2, 2, num_cell(50.0)),
            ],
        ),
        (0, 2, 0),
    )
    .unwrap();
    undo.push_tx(c2);
    wb.sheets[0].hidden_rows = wb.sheets[0].filtered_rows(&wb.styles, wb.date_system);
    wb.sheets[0].filter_dirty = true;
    wb.sheets[0].tables_dirty = true;
    recalc_all_force(&mut wb);

    let s1 = wb.clone();
    assert_eq!(s1.sheets[0].tables[0].range, (0, 0, 5, 3));
    assert_eq!(s1.sheets[0].tables[2].range, (9, 0, 12, 2)); // stacked table shifted down!
    assert_eq!(s1.sheets[0].formula_of(2, 3), Some("=[@数量]*[@单价]"));
    assert_eq!(s1.sheets[0].value(2, 3), Value::Number(600.0));
    let s1_reopened = roundtrip_xlsx(&s1, dir.path(), "cat2_tables_s1");

    // S2: Undo ≡ S0
    undo.undo_workbook(&mut wb, allow_all).unwrap();
    undo.undo_workbook(&mut wb, allow_all).unwrap();
    wb.sheets[0].hidden_rows = wb.sheets[0].filtered_rows(&wb.styles, wb.date_system);
    wb.sheets[0].filter_dirty = true;
    recalc_all_force(&mut wb);
    let s2 = wb.clone();
    assert_workbook_semantic_eq(&s0, &s2, SemanticCompareMode::StrictMemory, "tables S2≡S0");
    let s2_reopened = roundtrip_xlsx(&s2, dir.path(), "cat2_tables_s2");
    assert_workbook_semantic_eq(&s0_reopened, &s2_reopened, SemanticCompareMode::StrictOoxml, "tables S2≡S0 xlsx");

    // S3: Redo ≡ S1
    undo.redo_workbook(&mut wb, allow_all).unwrap();
    undo.redo_workbook(&mut wb, allow_all).unwrap();
    wb.sheets[0].hidden_rows = wb.sheets[0].filtered_rows(&wb.styles, wb.date_system);
    wb.sheets[0].filter_dirty = true;
    recalc_all_force(&mut wb);
    let s3 = wb.clone();
    assert_workbook_semantic_eq(&s1, &s3, SemanticCompareMode::StrictMemory, "tables S3≡S1");
    let s3_reopened = roundtrip_xlsx(&s3, dir.path(), "cat2_tables_s3");
    assert_workbook_semantic_eq(&s1_reopened, &s3_reopened, SemanticCompareMode::StrictOoxml, "tables S3≡S1 xlsx");
}

#[test]
fn cat2_xlsx_pivot_threads_sparklines_charts_pictures_cell_images_cf_s0_s1_s2_s3() {
    let dir = tempfile::tempdir().unwrap();
    let seed_path = dir.path().join("seed_with_chart.xlsx");

    // Build source workbook with data for Pivot, Chart, Sparklines, CF, Picture, CellImage, Threads
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Dashboard".into();
    {
        let sh = &mut wb.sheets[0];
        sh.set(0, 0, txt_cell("部门"));
        sh.set(0, 1, txt_cell("Q1"));
        sh.set(0, 2, txt_cell("Q2"));
        sh.set(0, 3, txt_cell("Q3"));
        for (r, (dept, q1, q2, q3)) in [
            (1u32, ("财务", 120.0, 150.0, 180.0)),
            (2, ("研发", 200.0, 170.0, 240.0)),
            (3, ("财务", 80.0, 90.0, 110.0)),
            (4, ("销售", 300.0, 260.0, 350.0)),
        ] {
            sh.set(r, 0, txt_cell(dept));
            sh.set(r, 1, num_cell(q1));
            sh.set(r, 2, num_cell(q2));
            sh.set(r, 3, num_cell(q3));
        }

        // Sparklines (Line, Column, WinLoss)
        sh.sparklines = vec![
            Sparkline {
                r: 1,
                c: 4,
                source_sheet: Some("Dashboard".into()),
                rect: (1, 1, 1, 3),
                kind: SparkKind::Line,
                color: [30, 100, 200],
                high: true,
                low: true,
                empty: EmptyAs::Zero,
                ..Default::default()
            },
            Sparkline {
                r: 2,
                c: 4,
                source_sheet: Some("Dashboard".into()),
                rect: (2, 1, 2, 3),
                kind: SparkKind::Column,
                color: [0, 176, 80],
                high: true,
                low: false,
                empty: EmptyAs::Gap,
                ..Default::default()
            },
            Sparkline {
                r: 3,
                c: 4,
                source_sheet: Some("Dashboard".into()),
                rect: (3, 1, 3, 3),
                kind: SparkKind::WinLoss,
                color: [220, 80, 40],
                ..Default::default()
            },
        ];
        sh.sparklines_dirty = true;

        // Threaded comment + classic note side-by-side
        sh.threads.insert(
            CellRef::new(1, 0),
            ThreadedComment {
                r: 1,
                c: 0,
                resolved: true,
                entries: vec![
                    ThreadEntry {
                        id: sheetcore::notes::new_ooxml_guid(),
                        author: "张三".into(),
                        timestamp: "2026-11-26T09:00:00Z".into(),
                        text: "请确认 Q1 财务预算".into(),
                    },
                    ThreadEntry {
                        id: sheetcore::notes::new_ooxml_guid(),
                        author: "李四".into(),
                        timestamp: "2026-11-26T09:15:00Z".into(),
                        text: "已核对一致".into(),
                    },
                ],
            },
        );
        sh.threads_dirty = true;
        sh.notes.insert(
            CellRef::new(2, 0),
            Note {
                r: 2,
                c: 0,
                author: "王五".into(),
                text: "研发预算说明".into(),
            },
        );
        sh.notes_dirty = true;

        // All 4 CF families: Color Scale, Data Bar, Icon Set, Formula (+ CellIs)
        let dxf_formula = sh.cf.dxfs.len();
        sh.cf.dxfs.push(Dxf {
            bold: true,
            fill: Some([255, 235, 156]),
            color: Some([156, 101, 0]),
            ..Default::default()
        });
        let dxf_cellis = sh.cf.dxfs.len();
        sh.cf.dxfs.push(Dxf {
            italic: true,
            fill: Some([198, 239, 206]),
            ..Default::default()
        });
        sh.cf.blocks.push(CfBlock {
            ranges: vec![(1, 1, 4, 1)],
            rules: vec![CfRule {
                kind: CfKind::Scale {
                    points: vec![
                        (Cfvo::min(), [248, 105, 107]),
                        (Cfvo::new(CfvoKind::Percentile, 50.0), [255, 235, 132]),
                        (Cfvo::max(), [99, 190, 123]),
                    ],
                },
                stop: false,
                priority: 1,
            }],
            pivot: false,
        });
        sh.cf.blocks.push(CfBlock {
            ranges: vec![(1, 2, 4, 2)],
            rules: vec![CfRule {
                kind: CfKind::Bar {
                    color: [99, 142, 198],
                    neg_color: Some([220, 53, 69]),
                    min: Cfvo::min(),
                    max: Cfvo::max(),
                    show_value: true,
                },
                stop: false,
                priority: 2,
            }],
            pivot: false,
        });
        sh.cf.blocks.push(CfBlock {
            ranges: vec![(1, 3, 4, 3)],
            rules: vec![CfRule {
                kind: CfKind::IconSet {
                    set: "3TrafficLights1".into(),
                    reverse: false,
                    thresholds: vec![
                        Cfvo::new(CfvoKind::Percent, 0.0),
                        Cfvo::new(CfvoKind::Percent, 33.0),
                        Cfvo::new(CfvoKind::Percent, 67.0),
                    ],
                    show_value: true,
                },
                stop: false,
                priority: 3,
            }],
            pivot: false,
        });
        sh.cf.blocks.push(CfBlock {
            ranges: vec![(1, 1, 4, 3)],
            rules: vec![
                CfRule {
                    kind: CfKind::Expr {
                        formula: "=B2>200".into(),
                        dxf: dxf_formula,
                    },
                    stop: false,
                    priority: 4,
                },
                CfRule {
                    kind: CfKind::CellIs {
                        op: CfOp::GreaterEq,
                        a: "150".into(),
                        b: String::new(),
                        dxf: dxf_cellis,
                    },
                    stop: false,
                    priority: 5,
                },
            ],
            pivot: false,
        });
        sh.cf_dirty = true;

        // Floating Pictures: two distinct same-size same-format PNGs with non-zero EMU offsets
        let png_a = tiny_png_red();
        let png_b = tiny_png_blue();
        assert_eq!(png_a.len(), png_b.len());
        assert_ne!(png_a, png_b);
        sh.pictures.push(Picture {
            rect: (1, 6, 5, 9),
            off: [19_050, 9_525, 28_575, 19_050],
            part: sheetcore::pic_write::memory_part(&png_a, "png"),
            data: Some(Arc::new(png_a.clone())),
            ext: "png".into(),
            name: "财务徽标".into(),
            ..Default::default()
        });
        sh.pictures.push(Picture {
            rect: (1, 10, 5, 13),
            off: [9_525, 19_050, 38_100, 9_525],
            part: sheetcore::pic_write::memory_part(&png_b, "png"),
            data: Some(Arc::new(png_b.clone())),
            ext: "png".into(),
            name: "审计印章".into(),
            ..Default::default()
        });
        sh.pictures_dirty = true;

        // Embedded Cell Image (DISPIMG)
        sh.set(
            6,
            0,
            Cell {
                value: Value::Text("发票样图".into()),
                formula: Some("=_xlfn.DISPIMG(\"ID_INV_01\",1)".into()),
            },
        );
    }

    wb.cell_images.insert(
        "ID_INV_01".into(),
        CellImage {
            data: Arc::new(tiny_png()),
            ext: "png".into(),
            alt: "发票样图".into(),
            width: 96,
            height: 48,
        },
    );

    // Modern PivotTableModel (placed at row 10, col 0)
    {
        let spec = PivotSpec2 {
            source: (0, 0, 4, 3),
            rows: vec![AxisField::plain(0)],
            cols: Vec::new(),
            values: vec![ValueField {
                col: 1,
                agg: Agg::Sum,
                label: Some("Q1合计".into()),
                show_as: ShowAs::Normal,
                base: None,
            }],
            filters: Vec::new(),
            layout: PivotLayout::default(),
        };
        let mut model = PivotTableModel::new(
            "DeptPivot".into(),
            wb.sheets[0].name.clone(),
            Some(wb.sheets[0].identity),
            0,
            (10, 0),
            spec,
        );
        let computed = compute_table(&wb.sheets[0], &model);
        let rect = write_table_styled(
            &mut wb.sheets[0],
            &mut wb.styles,
            (10, 0),
            &computed,
            &model,
        );
        model.rect = rect;
        model.last_meta = computed.meta;
        wb.pivots.push(model);
    }

    recalc_all_force(&mut wb);
    // Persist once and attach a genuine OOXML Chart part so chart anchor + refs live in the package!
    xlsx::save_atomic(&seed_path, &wb).unwrap();
    let chart = sheetcore::chart_write::chart_from_selection(
        &wb.sheets[0],
        "Dashboard",
        (0, 0, 4, 3),
        "季度趋势图",
        ChartKind::Column,
    );
    sheetcore::chart_write::insert_chart(&seed_path, "Dashboard", &chart).unwrap();

    // S0: Load complete OOXML workbook containing ALL modern features
    let (mut wb, diag) = xlsx::load_diag(&seed_path).unwrap();
    assert!(!diag.has_fatal(), "seed load fatal: {}", diag.summary());
    assert_eq!(wb.pivots.len(), 1);
    assert_eq!(wb.sheets[0].charts.len(), 1);
    assert_eq!(wb.sheets[0].pictures.len(), 2);
    assert_eq!(wb.cell_images.len(), 1);
    assert_eq!(wb.sheets[0].sparklines.len(), 3);
    assert_eq!(wb.sheets[0].threads.len(), 1);
    assert_eq!(wb.sheets[0].cf.blocks.len(), 4);

    let s0 = wb.clone();
    let s0_reopened = roundtrip_xlsx(&s0, dir.path(), "cat2_rich_s0");
    assert_eq!(
        s0_reopened.sheets[0].pictures[0].off,
        [19_050, 9_525, 28_575, 19_050]
    );
    assert_eq!(
        s0_reopened.sheets[0].pictures[1].off,
        [9_525, 19_050, 38_100, 9_525]
    );
    assert_ne!(
        s0_reopened.sheets[0].pictures[0].part,
        s0_reopened.sheets[0].pictures[1].part
    );
    assert_eq!(
        s0_reopened.read_picture_bytes(&s0_reopened.sheets[0].pictures[0]).as_deref(),
        Some(tiny_png_red().as_slice())
    );
    assert_eq!(
        s0_reopened.read_picture_bytes(&s0_reopened.sheets[0].pictures[1]).as_deref(),
        Some(tiny_png_blue().as_slice())
    );
    // Verify XML parts exist for pivot, chart, drawing, media, cellimages, threadedComments
    let s0_parts = zip_parts(&dir.path().join("cat2_rich_s0.xlsx"));
    assert!(s0_parts.keys().any(|k| k.starts_with("xl/pivotTables/")));
    assert!(s0_parts.keys().any(|k| k.starts_with("xl/pivotCache/")));
    assert!(s0_parts.keys().any(|k| k.starts_with("xl/charts/chart")));
    assert!(s0_parts.keys().any(|k| k.starts_with("xl/threadedComments/")));
    assert!(s0_parts.contains_key("xl/cellimages.xml"));

    // S1: Structural row insert at row 1 (shifts data, pivot source & anchor, chart refs & anchor,
    // sparklines, threads, notes, CF blocks & formula, pictures, DISPIMG cell!) + cell edit via WorkbookTx
    let mut undo = UndoStack::new();
    let c1 = WorkbookTx::execute(
        &mut wb,
        TxIntent::from_structural(0, &Structural::InsertRows { at: 1, n: 1 }),
        (0, 1, 0),
    )
    .unwrap();
    undo.push_tx(c1);
    let c2 = WorkbookTx::execute(
        &mut wb,
        TxIntent::from_cell_batch(
            0,
            vec![
                CellWrite::cell(1, 0, txt_cell("新增部门")),
                CellWrite::cell(1, 1, num_cell(160.0)),
                CellWrite::cell(1, 2, num_cell(190.0)),
                CellWrite::cell(1, 3, num_cell(210.0)),
            ],
        ),
        (0, 1, 0),
    )
    .unwrap();
    undo.push_tx(c2);
    recalc_all_force(&mut wb);

    let s1 = wb.clone();
    // Spot-check that coordinates actually shifted in S1
    assert_eq!(s1.pivots[0].anchor, (11, 0));
    assert_eq!(s1.pivots[0].spec.source, (0, 0, 5, 3));
    assert!(s1.sheets[0].threads.contains_key(&CellRef::new(2, 0)));
    assert_eq!(s1.sheets[0].pictures[0].rect.0, 2);
    assert_eq!(s1.sheets[0].pictures[1].rect.0, 2);
    assert_eq!(s1.sheets[0].pictures[0].off, [19_050, 9_525, 28_575, 19_050]);
    assert_eq!(s1.sheets[0].pictures[1].off, [9_525, 19_050, 38_100, 9_525]);
    let s1_reopened = roundtrip_xlsx(&s1, dir.path(), "cat2_rich_s1");

    // S2: Undo ≡ S0
    undo.undo_workbook(&mut wb, allow_all).unwrap();
    undo.undo_workbook(&mut wb, allow_all).unwrap();
    recalc_all_force(&mut wb);
    let s2 = wb.clone();
    assert_workbook_semantic_eq(&s0, &s2, SemanticCompareMode::StrictMemory, "cat2_rich S2≡S0");
    let s2_reopened = roundtrip_xlsx(&s2, dir.path(), "cat2_rich_s2");
    assert_workbook_semantic_eq(
        &s0_reopened,
        &s2_reopened,
        SemanticCompareMode::StrictOoxml,
        "cat2_rich S2≡S0 xlsx",
    );

    // S3: Redo ≡ S1
    undo.redo_workbook(&mut wb, allow_all).unwrap();
    undo.redo_workbook(&mut wb, allow_all).unwrap();
    recalc_all_force(&mut wb);
    let s3 = wb.clone();
    assert_workbook_semantic_eq(&s1, &s3, SemanticCompareMode::StrictMemory, "cat2_rich S3≡S1");
    let s3_reopened = roundtrip_xlsx(&s3, dir.path(), "cat2_rich_s3");
    assert_workbook_semantic_eq(
        &s1_reopened,
        &s3_reopened,
        SemanticCompareMode::StrictOoxml,
        "cat2_rich S3≡S1 xlsx",
    );
}

#[test]
fn cat2_xlsx_office_passthrough_unknown_parts_s0_s1_s2_s3() {
    let dir = tempfile::tempdir().unwrap();

    // Subcase A: customXml + queryTable + connections + real threadedComments + persons
    {
        let src_fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/c21/threaded_real.xlsx");
        let work_path = dir.path().join("passthrough_bundle.xlsx");
        std::fs::copy(&src_fixture, &work_path).unwrap();
        let csv_path = dir.path().join("feed.csv");
        std::fs::write(&csv_path, "月份,金额\n1月,10\n2月,20\n").unwrap();
        sheetcore::qtable::attach_csv(&work_path, "Sheet1", (5, 0), 3, 2, &csv_path, true, ',')
            .unwrap();

        // Inject customXml/item1.xml with valid OPC Content-Type & _rels/.rels entry
        {
            let existing = zip_parts(&work_path);
            let mut out = std::fs::File::create(&work_path).unwrap();
            let mut zw = zip::ZipWriter::new(&mut out);
            let opts = zip::write::SimpleFileOptions::default();
            for (name, buf) in existing {
                zw.start_file(name.clone(), opts).unwrap();
                if name == "[Content_Types].xml" {
                    let text = String::from_utf8(buf).unwrap().replace(
                        "</Types>",
                        "<Override PartName=\"/customXml/item1.xml\" ContentType=\"application/xml\"/></Types>",
                    );
                    zw.write_all(text.as_bytes()).unwrap();
                } else if name == "_rels/.rels" {
                    let text = String::from_utf8(buf).unwrap().replace(
                        "</Relationships>",
                        "<Relationship Id=\"rIdCX1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/customXml\" Target=\"customXml/item1.xml\"/></Relationships>",
                    );
                    zw.write_all(text.as_bytes()).unwrap();
                } else {
                    zw.write_all(&buf).unwrap();
                }
            }
            zw.start_file("customXml/item1.xml", opts).unwrap();
            zw.write_all(b"<?xml version=\"1.0\"?><audit xmlns=\"urn:cellan:m4\"><id>42</id></audit>")
                .unwrap();
            zw.finish().unwrap();
        }

        let baseline_parts = zip_parts(&work_path);
        let required = [
            "customXml/item1.xml",
            "xl/queryTables/queryTable1.xml",
            "xl/connections.xml",
            "xl/threadedComments/threadedComment1.xml",
            "xl/persons/person.xml",
            "xl/comments1.xml",
        ];
        for &part in &required {
            assert!(baseline_parts.contains_key(part), "fixture missing {part}");
        }

        let mut wb = xlsx::load(&work_path).unwrap();
        let s0 = wb.clone();
        let s0_out = dir.path().join("pt_s0.xlsx");
        xlsx::save_atomic(&s0_out, &wb).unwrap();
        assert_passthrough_parts_eq(&baseline_parts, &zip_parts(&s0_out), &required, "pt S0");
        assert_workbook_semantic_eq(&s0, &xlsx::load(&s0_out).unwrap(), SemanticCompareMode::StrictOoxml, "pt S0");

        // S1: Edit cell & style via WorkbookTx
        let mut undo = UndoStack::new();
        let new_sid = wb.styles.intern(CellStyle {
            bold: true,
            format: "0.000".into(),
            ..Default::default()
        });
        let commit = WorkbookTx::execute(
            &mut wb,
            TxIntent::from_cell_batch(
                0,
                vec![
                    CellWrite::cell_and_style(0, 1, num_cell(88.125), new_sid),
                    CellWrite::cell(1, 1, txt_cell("透传测试")),
                ],
            ),
            (0, 0, 1),
        )
        .unwrap();
        undo.push_tx(commit);
        let s1 = wb.clone();
        let s1_out = dir.path().join("pt_s1.xlsx");
        xlsx::save_atomic(&s1_out, &wb).unwrap();
        assert_passthrough_parts_eq(&baseline_parts, &zip_parts(&s1_out), &required, "pt S1");
        assert_workbook_semantic_eq(&s1, &xlsx::load(&s1_out).unwrap(), SemanticCompareMode::StrictOoxml, "pt S1");

        // S2: Undo ≡ S0
        undo.undo_workbook(&mut wb, allow_all).unwrap();
        let s2 = wb.clone();
        assert_workbook_semantic_eq(&s0, &s2, SemanticCompareMode::StrictMemory, "pt S2≡S0");
        let s2_out = dir.path().join("pt_s2.xlsx");
        xlsx::save_atomic(&s2_out, &wb).unwrap();
        assert_passthrough_parts_eq(&baseline_parts, &zip_parts(&s2_out), &required, "pt S2");
        assert_workbook_semantic_eq(&s0, &xlsx::load(&s2_out).unwrap(), SemanticCompareMode::StrictOoxml, "pt S2 xlsx");

        // S3: Redo ≡ S1
        undo.redo_workbook(&mut wb, allow_all).unwrap();
        let s3 = wb.clone();
        assert_workbook_semantic_eq(&s1, &s3, SemanticCompareMode::StrictMemory, "pt S3≡S1");
        let s3_out = dir.path().join("pt_s3.xlsx");
        xlsx::save_atomic(&s3_out, &wb).unwrap();
        assert_passthrough_parts_eq(&baseline_parts, &zip_parts(&s3_out), &required, "pt S3");
        assert_workbook_semantic_eq(&s1, &xlsx::load(&s3_out).unwrap(), SemanticCompareMode::StrictOoxml, "pt S3 xlsx");
    }

    // Subcase B: VBA macro (.xlsm) & quotePrefix unknown XF attribute across S0 → S1 → S2 → S3
    {
        let macro_src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/real_macro.xlsm");
        let macro_work = dir.path().join("macro_work.xlsm");
        std::fs::copy(&macro_src, &macro_work).unwrap();
        let macro_parts = zip_parts(&macro_work);
        let mut wb = xlsx::load(&macro_work).unwrap();
        let s0 = wb.clone();
        let mut undo = UndoStack::new();
        let c = WorkbookTx::execute(
            &mut wb,
            TxIntent::from_cell_batch(0, vec![CellWrite::cell(2, 1, num_cell(777.0))]),
            (0, 2, 1),
        )
        .unwrap();
        undo.push_tx(c);
        let s1 = wb.clone();
        for (tag, snap) in [("macro_s0", &s0), ("macro_s1", &s1)] {
            let p = dir.path().join(format!("{tag}.xlsm"));
            xlsx::save_atomic(&p, snap).unwrap();
            assert_passthrough_parts_eq(&macro_parts, &zip_parts(&p), &["xl/vbaProject.bin"], tag);
            assert_workbook_semantic_eq(snap, &xlsx::load(&p).unwrap(), SemanticCompareMode::StrictOoxml, tag);
        }
        undo.undo_workbook(&mut wb, allow_all).unwrap();
        let p_s2 = dir.path().join("macro_s2.xlsm");
        xlsx::save_atomic(&p_s2, &wb).unwrap();
        assert_passthrough_parts_eq(&macro_parts, &zip_parts(&p_s2), &["xl/vbaProject.bin"], "macro S2");
        assert_workbook_semantic_eq(&s0, &xlsx::load(&p_s2).unwrap(), SemanticCompareMode::StrictOoxml, "macro S2");

        undo.redo_workbook(&mut wb, allow_all).unwrap();
        let p_s3 = dir.path().join("macro_s3.xlsm");
        xlsx::save_atomic(&p_s3, &wb).unwrap();
        assert_passthrough_parts_eq(&macro_parts, &zip_parts(&p_s3), &["xl/vbaProject.bin"], "macro S3");
        assert_workbook_semantic_eq(&s1, &xlsx::load(&p_s3).unwrap(), SemanticCompareMode::StrictOoxml, "macro S3");

        // quotePrefix XF passthrough
        let qp_src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/c18/unknown.xlsx");
        let qp_work = dir.path().join("qp.xlsx");
        std::fs::copy(&qp_src, &qp_work).unwrap();
        let mut wb = xlsx::load(&qp_work).unwrap();
        assert!(wb.styles.quote_of(wb.sheets[0].style_of(0, 0)));
        let s0 = wb.clone();
        let mut undo = UndoStack::new();
        let sid = wb.styles.intern(CellStyle {
            format: "0.000".into(),
            ..wb.styles.get(wb.sheets[0].style_of(0, 1)).clone()
        });
        let c = WorkbookTx::execute(
            &mut wb,
            TxIntent::from_cell_batch(0, vec![CellWrite::style(0, 1, sid)]),
            (0, 0, 1),
        )
        .unwrap();
        undo.push_tx(c);
        let s1 = wb.clone();
        let mut states = vec![("qp_s0", s0.clone()), ("qp_s1", s1.clone())];
        undo.undo_workbook(&mut wb, allow_all).unwrap();
        states.push(("qp_s2", wb.clone()));
        undo.redo_workbook(&mut wb, allow_all).unwrap();
        states.push(("qp_s3", wb.clone()));
        for (tag, st) in &states {
            let p = dir.path().join(format!("{tag}.xlsx"));
            xlsx::save_atomic(&p, st).unwrap();
            let styles_xml = String::from_utf8(zip_parts(&p)["xl/styles.xml"].clone()).unwrap();
            assert!(styles_xml.contains("quotePrefix=\"1\""), "[{tag}] lost quotePrefix");
            let back = xlsx::load(&p).unwrap();
            assert_workbook_semantic_eq(st, &back, SemanticCompareMode::StrictOoxml, tag);
        }
    }
}

// ============================================================================
// Category 2B: BIFF8 (`.xls`)-Exclusive Preservation Contracts (S0 → S1 → S2 → S3)
// ============================================================================

fn biff_word(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(bytes[at..at + 2].try_into().unwrap())
}

fn biff_records(bytes: &[u8]) -> impl Iterator<Item = (usize, u16, &[u8])> {
    let mut at = 0;
    std::iter::from_fn(move || {
        if at + 4 > bytes.len() {
            return None;
        }
        let tag = biff_word(bytes, at);
        let len = usize::from(biff_word(bytes, at + 2));
        if tag == 0 && len == 0 {
            return None;
        }
        let start = at;
        at += 4 + len;
        Some((start, tag, &bytes[start + 4..at]))
    })
}

/// Extract resolved `(char_offset, raw_FONT_payload)` for the first SST rich entry in a `.xls`.
fn biff_first_sst_format_fonts(path: &Path) -> Vec<(u16, Vec<u8>)> {
    let stream = sheetcore::cfb::read_workbook_stream_file(path).unwrap();
    let fonts: Vec<&[u8]> = biff_records(&stream)
        .take_while(|r| r.1 != 0x000A)
        .filter(|r| r.1 == 0x0031)
        .map(|r| r.2)
        .collect();
    let sst = biff_records(&stream)
        .find(|r| r.1 == 0x00FC)
        .expect("missing SST")
        .2;
    let flags = sst[10];
    assert_eq!(flags & 0x08, 0x08, "expected rich SST entry");
    let count = usize::from(biff_word(sst, 8));
    let nr = usize::from(biff_word(sst, 11));
    let ext_len = if flags & 0x04 != 0 { 4 } else { 0 };
    let offset = 13 + ext_len + count * (1 + usize::from(flags & 1));
    sst[offset..offset + 4 * nr]
        .chunks_exact(4)
        .map(|run| {
            let idx = usize::from(biff_word(run, 2));
            (biff_word(run, 0), fonts[idx - usize::from(idx > 4)].to_vec())
        })
        .collect()
}

fn cfb_all_streams(path: &Path) -> BTreeMap<std::path::PathBuf, Vec<u8>> {
    let mut cf = cfb::open(path).unwrap();
    let paths: Vec<_> = cf
        .walk()
        .filter(|e| e.is_stream())
        .map(|e| e.path().to_owned())
        .collect();
    paths
        .into_iter()
        .map(|p| {
            let mut bytes = Vec::new();
            cf.open_stream(&p).unwrap().read_to_end(&mut bytes).unwrap();
            (p, bytes)
        })
        .collect()
}

#[test]
fn cat2_biff8_character_resources_gb2312_unicode_continue_and_calc_s0_s1_s2_s3() {
    let dir = tempfile::tempdir().unwrap();

    // 1) GB2312 double-underline + validation fixture: verify raw FONT charset=134 & underline=2 survive
    //    alongside classic notes, long Unicode SST CONTINUE, and calc settings across S0 -> S1 -> S2 -> S3!
    let src = dir.path().join("gb2312_source.xls");
    std::fs::write(
        &src,
        include_bytes!("fixtures/office-compat/gb2312-double-underline-validation.xls"),
    )
    .unwrap();
    let orig_char_fonts = biff_first_sst_format_fonts(&src);
    assert_eq!(orig_char_fonts.len(), 1);
    assert_eq!(orig_char_fonts[0].1[10], 2, "double underline (ulsDouble)");
    assert_eq!(orig_char_fonts[0].1[12], 134, "GB2312 charset");

    let (mut wb, diag) = xlsx::load_diag(&src).unwrap();
    assert!(!diag.has_fatal(), "{}", diag.summary());
    assert!(wb.sheets[0].has_source_character_data(0, 0));

    // Attach BIFF8-native features: classic note with surrogate pair across TxO CONTINUE,
    // long Unicode string across SST CONTINUE, and BIFF8 calculation settings!
    wb.calc_manual = true;
    wb.precision_as_displayed = true;
    let long_unicode = format!("{}🧾续接末尾", "账".repeat(4200));
    wb.sheets[0].set(4, 0, txt_cell(&long_unicode));
    wb.sheets[0].set(5, 0, txt_cell(&long_unicode));
    wb.sheets[0].notes.insert(
        CellRef::new(0, 1),
        Note {
            r: 0,
            c: 1,
            author: "财务🌿".into(),
            text: format!("{}🌿换行\n续接批注", "核".repeat(4120)),
        },
    );
    wb.sheets[0].notes_dirty = true;

    // S0
    let s0 = wb.clone();
    let (s0_reopened, s0_path) = roundtrip_xls(&s0, dir.path(), "biff_s0");
    assert!(s0_reopened.calc_manual && s0_reopened.precision_as_displayed);
    assert!(s0_reopened.sheets[0].has_source_character_data(0, 0));
    assert_eq!(biff_first_sst_format_fonts(&s0_path), orig_char_fonts);
    // Verify SST CONTINUE record was actually emitted
    let s0_stream = sheetcore::cfb::read_workbook_stream_file(&s0_path).unwrap();
    assert!(biff_records(&s0_stream).any(|(_, tag, _)| tag == 0x003C));

    // S1: Toggle bold on the first run of A1 (preserving hidden GB2312 charset + double underline on run 2)
    //     + structural InsertRows shifting A1, DV, notes, and long Unicode CONTINUE strings!
    let mut undo = UndoStack::new();
    {
        let before_runs = wb.sheets[0].rich.get(&(0, 0)).cloned();
        let before_cell = wb.sheets[0].get(0, 0).unwrap().into_owned();
        let sh = &mut wb.sheets[0];
        sh.rich.get_mut(&(0, 0)).unwrap()[0].bold = true;
        let after_runs = sh.rich.get(&(0, 0)).cloned();
        sh.rich_dirty = true;
        let commit = TxCommit::from_cell_batch(
            "富文本加粗",
            (0, 0, 0),
            Vec::new(),
            vec![(0, sh.identity)],
            vec![CellRichDelta {
                sheet: 0,
                row: 0,
                col: 0,
                before_cell: before_cell.clone(),
                after_cell: before_cell,
                before_runs,
                after_runs,
            }],
            Vec::new(),
            false,
        )
        .with_effects(Default::default());
        assert!(undo.push_tx(commit) > 0);
    }
    let c2 = WorkbookTx::execute(
        &mut wb,
        TxIntent::from_structural(0, &Structural::InsertRows { at: 0, n: 2 }),
        (0, 0, 0),
    )
    .unwrap();
    assert!(undo.push_tx(c2) > 0);

    let s1 = wb.clone();
    let (s1_reopened, s1_path) = roundtrip_xls(&s1, dir.path(), "biff_s1");
    assert!(s1_reopened.sheets[0].has_source_character_data(2, 0));
    let s1_fonts = biff_first_sst_format_fonts(&s1_path);
    // Run 0 gained bold (weight 700), Run 1 retained exact GB2312 charset=134 & double underline=2!
    assert_eq!(s1_fonts.len(), 2);
    assert_eq!(biff_word(&s1_fonts[0].1, 6), 700);
    assert_eq!(s1_fonts[1].1, orig_char_fonts[0].1);

    // S2: Undo ≡ S0 (both semantic model AND raw BIFF FONT bytes!)
    undo.undo_workbook(&mut wb, allow_all).unwrap();
    undo.undo_workbook(&mut wb, allow_all).unwrap();
    let s2 = wb.clone();
    assert_workbook_semantic_eq(&s0, &s2, SemanticCompareMode::StrictMemory, "biff S2≡S0");
    let (s2_reopened, s2_path) = roundtrip_xls(&s2, dir.path(), "biff_s2");
    assert_workbook_semantic_eq(&s0_reopened, &s2_reopened, SemanticCompareMode::Biff8Common, "biff S2≡S0 xls");
    assert_eq!(biff_first_sst_format_fonts(&s2_path), orig_char_fonts);

    // S3: Redo ≡ S1 (both semantic model AND raw BIFF FONT bytes!)
    undo.redo_workbook(&mut wb, allow_all).unwrap();
    undo.redo_workbook(&mut wb, allow_all).unwrap();
    let s3 = wb.clone();
    assert_workbook_semantic_eq(&s1, &s3, SemanticCompareMode::StrictMemory, "biff S3≡S1");
    let (s3_reopened, s3_path) = roundtrip_xls(&s3, dir.path(), "biff_s3");
    assert_workbook_semantic_eq(&s1_reopened, &s3_reopened, SemanticCompareMode::Biff8Common, "biff S3≡S1 xls");
    assert_eq!(biff_first_sst_format_fonts(&s3_path), s1_fonts);
}

#[test]
fn cat2_biff8_native_inplace_patch_s0_s1_s2_s3() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("inplace_opaque.xls");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/office-compat/metadata.xls");
    std::fs::copy(&fixture, &path).unwrap();
    // Attach an opaque vendor CFB stream to engage guarded native BIFF8 in-place patching
    {
        let mut cf = cfb::open_rw(&path).unwrap();
        cf.create_storage("/VendorObjects").unwrap();
        cf.create_stream("/VendorObjects/attachment")
            .unwrap()
            .write_all(b"opaque-biff8-payload-v1")
            .unwrap();
    }
    let orig_len = std::fs::metadata(&path).unwrap().len();
    let mut baseline_non_wb = cfb_all_streams(&path);
    let baseline_wb_stream = baseline_non_wb
        .remove(Path::new("/Workbook"))
        .expect("missing /Workbook");

    let (mut wb, diag) = xlsx::load_diag(&path).unwrap();
    assert!(
        wb.biff8_source.is_some() && xlsx::can_save_compat_diagnostics(&wb, &diag),
        "expected guarded BIFF8 in-place source: {diag:?}"
    );
    assert_eq!(wb.sheets[0].value(1, 0), Value::Number(2.0));

    // S0 baseline
    let s0 = wb.clone();
    let mut undo = UndoStack::new();

    // S1: In-place patch existing numeric cell (1,0): 2.0 -> 56.0 via WorkbookTx
    let c1 = WorkbookTx::execute(
        &mut wb,
        TxIntent::from_cell_batch(0, vec![CellWrite::cell(1, 0, num_cell(56.0))]),
        (0, 1, 0),
    )
    .unwrap();
    undo.push_tx(c1);
    let s1 = wb.clone();
    let r1 = xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
    r1.adopt_document(&mut wb, &path, true);
    {
        let mut after = cfb_all_streams(&path);
        let after_wb = after.remove(Path::new("/Workbook")).unwrap();
        assert_eq!(after, baseline_non_wb, "S1: opaque streams must stay untouched");
        assert_eq!(after_wb.len(), baseline_wb_stream.len(), "S1: /Workbook length must stay fixed");
        assert_eq!(std::fs::metadata(&path).unwrap().len(), orig_len);
        let reopened = xlsx::load(&path).unwrap();
        assert_eq!(reopened.sheets[0].value(1, 0), Value::Number(56.0));
        assert_workbook_semantic_eq(&s1, &reopened, SemanticCompareMode::Biff8Common, "inplace S1");
    }

    // S2: Undo back to 2.0 and in-place patch again -> must equal S0!
    undo.undo_workbook(&mut wb, allow_all).unwrap();
    let r2 = xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
    r2.adopt_document(&mut wb, &path, true);
    {
        let mut after = cfb_all_streams(&path);
        let after_wb = after.remove(Path::new("/Workbook")).unwrap();
        assert_eq!(after, baseline_non_wb, "S2: opaque streams must stay untouched");
        assert_eq!(after_wb.len(), baseline_wb_stream.len());
        let reopened = xlsx::load(&path).unwrap();
        assert_eq!(reopened.sheets[0].value(1, 0), Value::Number(2.0));
        assert_workbook_semantic_eq(&s0, &reopened, SemanticCompareMode::Biff8Common, "inplace S2≡S0");
    }

    // S3: Redo back to 56.0 and in-place patch again -> must equal S1!
    undo.redo_workbook(&mut wb, allow_all).unwrap();
    let r3 = xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
    r3.adopt_document(&mut wb, &path, true);
    {
        let mut after = cfb_all_streams(&path);
        let after_wb = after.remove(Path::new("/Workbook")).unwrap();
        assert_eq!(after, baseline_non_wb, "S3: opaque streams must stay untouched");
        assert_eq!(after_wb.len(), baseline_wb_stream.len());
        let reopened = xlsx::load(&path).unwrap();
        assert_eq!(reopened.sheets[0].value(1, 0), Value::Number(56.0));
        assert_workbook_semantic_eq(&s1, &reopened, SemanticCompareMode::Biff8Common, "inplace S3≡S1");
    }
}

// ============================================================================
// Category 3: Unrepresentable Target-Format Boundaries & Anti-Silent-Data-Loss
// ============================================================================

#[test]
fn cat3_biff8_grid_text_note_formula_and_protection_limits_preserve_original_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("protected_target.xls");

    // Seed a real valid .xls file on disk and capture exact bytes + SHA-256
    let mut baseline = Workbook::new_blank();
    baseline.sheets[0].name = "KeepMe".into();
    baseline.sheets[0].set(0, 0, num_cell(42.0));
    baseline.sheets[0].set(1, 0, txt_cell("原始合法数据"));
    xlsx::save_atomic(&target, &baseline).unwrap();
    let orig_bytes = std::fs::read(&target).unwrap();
    let orig_sha = sha256_bytes(&orig_bytes);

    let assert_rejected_and_intact = |wb: &Workbook, label: &str, expect_substr: &str| {
        let err = xlsx::save_atomic(&target, wb)
            .expect_err(&format!("[{label}] must be rejected by BIFF8 save"));
        let msg = format!("{err:#}");
        assert!(
            msg.contains(expect_substr),
            "[{label}] error message must mention `{expect_substr}`, got: {msg}"
        );
        assert_eq!(
            std::fs::read(&target).unwrap(),
            orig_bytes,
            "[{label}] HARD GATE VIOLATION: target file bytes mutated on rejected save!"
        );
        assert_eq!(
            sha256_file(&target),
            orig_sha,
            "[{label}] HARD GATE VIOLATION: target file SHA-256 changed on rejected save!"
        );
        assert_no_saving_leftovers(dir.path(), label);
    };

    // 1. Row > 65,536 (cell value, style, merge, note, hidden row)
    {
        let mut wb = baseline.clone();
        wb.sheets[0].set(65_536, 0, num_cell(1.0));
        assert_rejected_and_intact(&wb, "row_65536_cell", "超出");
        // Verify the SAME workbook succeeds in XLSX!
        let ok_xlsx = roundtrip_xlsx(&wb, dir.path(), "cat3_row_65536_ok");
        assert_eq!(ok_xlsx.sheets[0].value(65_536, 0), Value::Number(1.0));

        let mut wb = baseline.clone();
        let sid = wb.styles.intern(CellStyle { bold: true, ..Default::default() });
        wb.sheets[0].set_style(65_536, 0, sid);
        assert_rejected_and_intact(&wb, "row_65536_style", "超出");

        let mut wb = baseline.clone();
        wb.sheets[0].hidden_rows_user.insert(65_536);
        assert_rejected_and_intact(&wb, "row_65536_hidden", "超出");

        let mut wb = baseline.clone();
        wb.sheets[0].merges.push((65_535, 0, 65_536, 0));
        assert_rejected_and_intact(&wb, "row_65536_merge", "超出");
    }

    // 2. Col > 256 (cell value, style, hidden col, note)
    {
        let mut wb = baseline.clone();
        wb.sheets[0].set(0, 256, num_cell(9.0));
        assert_rejected_and_intact(&wb, "col_256_cell", "超出");
        let ok_xlsx = roundtrip_xlsx(&wb, dir.path(), "cat3_col_256_ok");
        assert_eq!(ok_xlsx.sheets[0].value(0, 256), Value::Number(9.0));

        let mut wb = baseline.clone();
        wb.sheets[0].hidden_cols.insert(256);
        assert_rejected_and_intact(&wb, "col_256_hidden", "超出");

        let mut wb = baseline.clone();
        wb.sheets[0].notes.insert(
            CellRef::new(0, 256),
            Note { r: 0, c: 256, author: "A".into(), text: "x".into() },
        );
        assert_rejected_and_intact(&wb, "col_256_note", "超出");
    }

    // 3. Sheets > 255
    {
        let mut wb = baseline.clone();
        for i in 1..256 {
            wb.sheets.push(Sheet::new(format!("S{i}")));
        }
        assert_rejected_and_intact(&wb, "sheets_256", "255");
    }

    // 4. Text > 32,767 UTF-16 code units (plain cell text + formula cached string + surrogate pairs)
    {
        let over_surrogate = format!("{}🧾x", "账".repeat(32_765)); // 32765 + 2 + 1 = 32768 UTF-16 units
        let mut wb = baseline.clone();
        wb.sheets[0].set(0, 1, txt_cell(&over_surrogate));
        assert_rejected_and_intact(&wb, "text_32768_plain", "32767");

        let mut wb = baseline.clone();
        wb.sheets[0].set(
            0,
            1,
            Cell {
                value: Value::Text(over_surrogate.into()),
                formula: Some("=A2".into()),
            },
        );
        assert_rejected_and_intact(&wb, "text_32768_formula_cache", "32767");
    }

    // 5. Unrepresentable BIFF8 formula syntax (`#` dynamic spill ref)
    {
        for (label, formula) in [
            ("formula_implicit_spill", "=@A1#"),
            ("formula_spill_hash", "=SUM(A1#)"),
        ] {
            let mut wb = baseline.clone();
            wb.sheets[0].set(
                2,
                0,
                Cell {
                    value: Value::Number(42.0),
                    formula: Some(formula.into()),
                },
            );
            assert_rejected_and_intact(&wb, label, "兼容提示");
            // In-memory model formula and cached value remain uncorrupted
            assert_eq!(wb.sheets[0].formula_of(2, 0), Some(formula));
            assert_eq!(wb.sheets[0].value(2, 0), Value::Number(42.0));
            // Same workbook saves cleanly to XLSX
            let ok_xlsx = roundtrip_xlsx(&wb, dir.path(), &format!("cat3_{label}_ok"));
            assert_eq!(ok_xlsx.sheets[0].formula_of(2, 0), Some(formula));
        }
    }

    // 6. Unrepresentable BIFF8 rich text (bad 1/20 pt size, font name > 31 chars, palette overflow)
    {
        let mut wb = baseline.clone();
        wb.sheets[0].set(2, 0, txt_cell("富文本"));
        wb.sheets[0].rich.insert(
            (2, 0),
            vec![RichRun {
                size: Some(13.123),
                ..RichRun::plain("富文本")
            }],
        );
        assert_rejected_and_intact(&wb, "rich_bad_twips", "1/20");

        let mut wb = baseline.clone();
        wb.sheets[0].set(2, 0, txt_cell("富文本"));
        wb.sheets[0].rich.insert(
            (2, 0),
            vec![RichRun {
                font: Some("字".repeat(32)),
                ..RichRun::plain("富文本")
            }],
        );
        assert_rejected_and_intact(&wb, "rich_long_font_name", "31");

        let mut wb = baseline.clone();
        let runs: Vec<RichRun> = (0..60u8)
            .map(|i| RichRun {
                color: Some([i.wrapping_mul(4), 17, 93]),
                ..RichRun::plain("x")
            })
            .collect();
        wb.sheets[0].set(2, 0, txt_cell(&runs_text(&runs)));
        wb.sheets[0].rich.insert((2, 0), runs);
        assert_rejected_and_intact(&wb, "rich_palette_overflow", "调色板");
    }

    // 7. Unrepresentable BIFF8 classic notes (empty author, author > 54 UTF-16 units, text > 32767)
    {
        for (label, author, text) in [
            ("note_empty_author", String::new(), "正文".to_string()),
            ("note_long_author", "🌿".repeat(28), "正文".to_string()),
            ("note_long_text", "A".to_string(), "界".repeat(32_768)),
        ] {
            let mut wb = baseline.clone();
            wb.sheets[0].notes.insert(
                CellRef::new(0, 0),
                Note { r: 0, c: 0, author, text },
            );
            let err = xlsx::save_atomic(&target, &wb)
                .expect_err(&format!("[{label}] unrepresentable note must be rejected"));
            assert!(!format!("{err:#}").is_empty());
            assert_eq!(std::fs::read(&target).unwrap(), orig_bytes, "[{label}] bytes changed");
            assert_eq!(sha256_file(&target), orig_sha, "[{label}] SHA-256 changed");
        }
    }

    // 8. VBA project & modern SHA-256 protection / protectedRanges rejected in .xls
    {
        let mut wb = baseline.clone();
        wb.has_vba = true;
        assert_rejected_and_intact(&wb, "vba_in_xls", "VBA");

        let mut wb = baseline.clone();
        wb.sheets[0]
            .protected_ranges
            .push(sheetcore::protection::ProtectedRange::new(
                "Editable",
                vec![(0, 0, 2, 2)],
                "pw",
            ));
        assert_rejected_and_intact(&wb, "protected_ranges_in_xls", "XLSX");
    }

    // Final check: original .xls still opens cleanly with original contents intact!
    let reopened = xlsx::load(&target).unwrap();
    assert_workbook_semantic_eq(&baseline, &reopened, SemanticCompareMode::Biff8Common, "target still intact");
}

#[test]
fn cat3_biff8_lossy_overwrite_incomplete_stream_and_inplace_guard_preserve_original_bytes() {
    let dir = tempfile::tempdir().unwrap();

    // 1. Overwriting an existing .xls after adding OOXML-only features MUST be refused
    //    (zero silent drop of CF / Table / Pivot / Thread / Sparkline / Chart / Picture / CellImage / AutoFilter / Spill / CSE / Scenario)!
    {
        let xls_path = dir.path().join("existing_clean.xls");
        let mut seed = Workbook::new_blank();
        seed.sheets[0].name = "Finance".into();
        seed.sheets[0].set(0, 0, num_cell(100.0));
        xlsx::save_atomic(&xls_path, &seed).unwrap();
        let orig_bytes = std::fs::read(&xls_path).unwrap();
        let orig_sha = sha256_bytes(&orig_bytes);

        let loaded_base = xlsx::load(&xls_path).unwrap();
        let cases: Vec<(&str, Box<dyn Fn(&mut Workbook)>)> = vec![
            (
                "autofilter",
                Box::new(|w| {
                    let mut f = Filter::new(0, 0, 2, 0);
                    f.color_filters.insert(0, ColorFilter::Fill(Some([255, 0, 0])));
                    w.sheets[0].filter = Some(f);
                }),
            ),
            (
                "conditional_format",
                Box::new(|w| {
                    w.sheets[0].cf.blocks.push(CfBlock {
                        ranges: vec![(0, 0, 2, 0)],
                        rules: vec![CfRule {
                            kind: CfKind::Scale {
                                points: vec![
                                    (Cfvo::min(), [255, 0, 0]),
                                    (Cfvo::max(), [0, 255, 0]),
                                ],
                            },
                            stop: false,
                            priority: 1,
                        }],
                        pivot: false,
                    });
                }),
            ),
            (
                "table",
                Box::new(|w| {
                    let mut calc = std::collections::BTreeMap::new();
                    calc.insert("Col1".to_owned(), "=[@Col1]*2".to_owned());
                    w.sheets[0].tables.push(Table {
                        name: "T1".into(),
                        display: "T1".into(),
                        range: (0, 0, 1, 0),
                        columns: vec!["Col1".into()],
                        calculated_columns: calc,
                        ..Default::default()
                    });
                }),
            ),
            (
                "pivot",
                Box::new(|w| {
                    w.pivots.push(PivotTableModel::new(
                        "P1".into(),
                        "Finance".into(),
                        None,
                        0,
                        (5, 0),
                        PivotSpec2 {
                            source: (0, 0, 1, 0),
                            rows: vec![],
                            cols: vec![],
                            values: vec![],
                            filters: vec![],
                            layout: PivotLayout::default(),
                        },
                    ));
                }),
            ),
            (
                "threaded_comment_conflicting_with_independent_note",
                Box::new(|w| {
                    // A thread alone now round-trips. Projecting one over a distinct
                    // native note in the same cell would lose the original text.
                    w.sheets[0].notes.insert(
                        CellRef::new(0, 0),
                        sheetcore::notes::Note {
                            r: 0,
                            c: 0,
                            author: "B".into(),
                            text: "independent".into(),
                        },
                    );
                    w.sheets[0].threads.insert(
                        CellRef::new(0, 0),
                        ThreadedComment {
                            r: 0,
                            c: 0,
                            resolved: false,
                            entries: vec![ThreadEntry {
                                id: "t1".into(),
                                author: "A".into(),
                                timestamp: "2026-12-01T00:00:00Z".into(),
                                text: "hi".into(),
                            }],
                        },
                    );
                }),
            ),
            (
                "sparkline",
                Box::new(|w| {
                    w.sheets[0].sparklines.push(Sparkline {
                        r: 0,
                        c: 1,
                        rect: (0, 0, 0, 0),
                        ..Default::default()
                    });
                }),
            ),
            (
                "chart",
                Box::new(|w| {
                    w.sheets[0].charts.push(Chart {
                        kind: ChartKind::Column,
                        title: "C1".into(),
                        ..Default::default()
                    });
                }),
            ),
            (
                "picture",
                Box::new(|w| {
                    let png = tiny_png();
                    w.sheets[0].pictures.push(Picture {
                        rect: (0, 1, 2, 2),
                        off: [0; 4],
                        part: sheetcore::pic_write::memory_part(&png, "png"),
                        data: Some(Arc::new(png)),
                        ext: "png".into(),
                        name: "Pic".into(),
                        ..Default::default()
                    });
                }),
            ),
            (
                "cell_image",
                Box::new(|w| {
                    w.cell_images.insert(
                        "IMG1".into(),
                        CellImage {
                            data: Arc::new(tiny_png()),
                            ext: "png".into(),
                            alt: "alt".into(),
                            width: 10,
                            height: 10,
                        },
                    );
                }),
            ),
            (
                "dynamic_spill",
                Box::new(|w| {
                    w.sheets[0].spilled.insert(CellRef::new(1, 0));
                }),
            ),
            (
                "cse_array",
                Box::new(|w| {
                    w.sheets[0].arrays.push((CellRef::new(0, 0), (0, 0, 1, 0)));
                }),
            ),
            (
                "scenario",
                Box::new(|w| {
                    w.sheets[0].scenarios.push(Scenario::new("基准"));
                }),
            ),
        ];

        for (label, mutate) in cases {
            let mut wb = loaded_base.clone();
            mutate(&mut wb);
            assert!(
                !xls_write::compatibility_warnings(&wb).is_empty(),
                "[{label}] must emit compatibility warning"
            );
            let err = xlsx::save_atomic(&xls_path, &wb)
                .expect_err(&format!("[{label}] overwriting original .xls must be refused"));
            assert!(
                format!("{err:#}").contains("无损写回"),
                "[{label}] expected lossless-refusal error, got: {err:#}"
            );
            assert_eq!(std::fs::read(&xls_path).unwrap(), orig_bytes, "[{label}] bytes mutated");
            assert_eq!(sha256_file(&xls_path), orig_sha, "[{label}] SHA-256 mutated");
            assert_no_saving_leftovers(dir.path(), label);
        }
    }

    // 2. Incomplete / truncated BIFF8 stream must be rejected on load & package verification
    {
        let valid_xls = dir.path().join("trunc_src.xls");
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, num_cell(123.0));
        xlsx::save_atomic(&valid_xls, &wb).unwrap();
        let mut stream = sheetcore::cfb::read_workbook_stream_file(&valid_xls).unwrap();
        // Strip trailing zero padding and final EOF record (0x000A, 0x0000)
        while stream.len() >= 4 && stream[stream.len() - 4..] == [0, 0, 0, 0] {
            stream.truncate(stream.len() - 4);
        }
        assert!(stream.ends_with(&[0x0A, 0x00, 0x00, 0x00]));
        stream.truncate(stream.len() - 4);
        let broken_xls = dir.path().join("truncated_eof.xls");
        {
            let mut cf = cfb::create(&broken_xls).unwrap();
            cf.create_stream("/Workbook")
                .unwrap()
                .write_all(&stream)
                .unwrap();
        }
        assert!(xlsx::load(&broken_xls).is_err(), "truncated BIFF8 stream must fail xlsx::load");
        assert!(xls_read::load(&broken_xls).is_err(), "truncated BIFF8 stream must fail xls_read::load");
        assert!(
            xlsx::verify_saved_package(&broken_xls).is_err(),
            "truncated BIFF8 stream must fail verify_saved_package"
        );
    }

    // 3. Guarded BIFF8 source (`biff8_source`) with opaque stream rejects structural / out-of-layout / formula edits
    //    AND preserves original file bytes + SHA-256 100%!
    {
        let guarded_path = dir.path().join("guarded_reject.xls");
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/office-compat/metadata.xls");
        std::fs::copy(&fixture, &guarded_path).unwrap();
        {
            let mut cf = cfb::open_rw(&guarded_path).unwrap();
            cf.create_stream("/PrivateAttachment")
                .unwrap()
                .write_all(b"keep-me-intact")
                .unwrap();
        }
        let orig_bytes = std::fs::read(&guarded_path).unwrap();
        let orig_sha = sha256_bytes(&orig_bytes);

        let (base_wb, _diag) = xlsx::load_diag(&guarded_path).unwrap();
        assert!(base_wb.biff8_source.is_some());

        // 3a: Adding a new cell not in original BIFF8 layout
        let mut w_new = base_wb.clone();
        w_new.sheets[0].set(50, 10, num_cell(9.0));
        assert!(xlsx::save_atomic(&guarded_path, &w_new).is_err());
        assert_eq!(std::fs::read(&guarded_path).unwrap(), orig_bytes);
        assert_eq!(sha256_file(&guarded_path), orig_sha);

        // 3b: Structural row insert on guarded opaque BIFF8
        let mut w_struct = base_wb.clone();
        sheetcore::structural::apply_structural_wb(
            &mut w_struct,
            0,
            &Structural::InsertRows { at: 0, n: 1 },
        );
        assert!(xlsx::save_atomic(&guarded_path, &w_struct).is_err());
        assert_eq!(std::fs::read(&guarded_path).unwrap(), orig_bytes);
        assert_eq!(sha256_file(&guarded_path), orig_sha);

        // 3c: Formula edit on existing numeric cell
        let mut w_fml = base_wb.clone();
        w_fml.sheets[0].set(1, 0, fml_cell("=1+1"));
        assert!(xlsx::save_atomic(&guarded_path, &w_fml).is_err());
        assert_eq!(std::fs::read(&guarded_path).unwrap(), orig_bytes);
        assert_eq!(sha256_file(&guarded_path), orig_sha);
    }

    // 4. Signed BIFF8 & externally modified target (both .xls and .xlsx) refuse overwrite without mutating target!
    {
        let signed_xls = dir.path().join("signed_biff.xls");
        std::fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/office-compat/metadata.xls"),
            &signed_xls,
        )
        .unwrap();
        cfb::open_rw(&signed_xls)
            .unwrap()
            .create_storage("/_signatures")
            .unwrap();
        let orig_bytes = std::fs::read(&signed_xls).unwrap();
        let orig_sha = sha256_bytes(&orig_bytes);
        let mut wb = xlsx::load(&signed_xls).unwrap();
        wb.sheets[0].set(1, 0, num_cell(99.0));
        assert!(xlsx::save_atomic(&signed_xls, &wb).is_err());
        assert_eq!(std::fs::read(&signed_xls).unwrap(), orig_bytes);
        assert_eq!(sha256_file(&signed_xls), orig_sha);
    }

    for ext in ["xlsx", "xls"] {
        let p = dir.path().join(format!("conflict.{ext}"));
        let mut init = Workbook::new_blank();
        init.sheets[0].set(0, 0, num_cell(1.0));
        xlsx::save_atomic(&p, &init).unwrap();

        let mut stale = xlsx::load(&p).unwrap();
        let mut writer = xlsx::load(&p).unwrap();
        writer.sheets[0].set(0, 0, num_cell(2.0));
        xlsx::save_atomic(&p, &writer).unwrap();
        let committed_bytes = std::fs::read(&p).unwrap();
        let committed_sha = sha256_bytes(&committed_bytes);

        stale.sheets[0].set(0, 0, num_cell(999.0));
        assert!(xlsx::save_atomic(&p, &stale).is_err());
        assert_eq!(std::fs::read(&p).unwrap(), committed_bytes);
        assert_eq!(sha256_file(&p), committed_sha);
    }
}

#[test]
fn cat2_xlsx_imported_pivot_structural_location_sync_and_page_fields_s0_s1_s2_s3() {
    let dir = tempfile::tempdir().unwrap();

    // Helper: extract `<location .../>` ref attribute from a pivotTable XML part.
    let read_pivot_xml = |path: &Path, part: &str| -> String {
        let bytes = zip_parts(path)
            .remove(part)
            .unwrap_or_else(|| panic!("missing {part} in {}", path.display()));
        String::from_utf8(bytes).unwrap()
    };
    let extract_location_ref = |xml: &str| -> String {
        let doc = roxmltree::Document::parse(xml).unwrap();
        doc.root_element()
            .children()
            .find(|n| n.has_tag_name("location"))
            .and_then(|n| n.attribute("ref"))
            .expect("pivotTable XML must contain <location ref=...>")
            .to_string()
    };

    // ------------------------------------------------------------------------
    // Part A: Imported PivotTable with vertical `pageFields` + custom Excel XML
    // extension, subjected to InsertRows / InsertCols / DeleteRows / DeleteCols
    // + source-sheet InsertRows across S0 -> S1 -> repeated in-place saves ->
    // S2 (undo ≡ S0, including in-place overwrite over S1!) -> S3 (redo ≡ S1).
    // ------------------------------------------------------------------------
    let seed_path = dir.path().join("imported_pivot_page_seed.xlsx");
    {
        let mut seed = Workbook::new_blank();
        seed.sheets[0].name = "Data".into();
        let headers = ["部门", "区域", "金额", "成本"];
        for (c, h) in headers.iter().enumerate() {
            seed.sheets[0].set(0, c as u32, txt_cell(h));
        }
        let rows = [
            ("研发", "华东", 1200.0, 400.0),
            ("研发", "华北", 900.0, 300.0),
            ("财务", "华东", 800.0, 200.0),
            ("销售", "华南", 1500.0, 600.0),
            ("销售", "华东", 700.0, 250.0),
        ];
        for (i, (dept, region, amt, cost)) in rows.iter().enumerate() {
            let r = (i + 1) as u32;
            seed.sheets[0].set(r, 0, txt_cell(dept));
            seed.sheets[0].set(r, 1, txt_cell(region));
            seed.sheets[0].set(r, 2, num_cell(*amt));
            seed.sheets[0].set(r, 3, num_cell(*cost));
        }
        let report_sheet = Sheet::new("Report");
        sheetcore::sheet_ops::insert_sheet(&mut seed, 1, report_sheet);

        let spec = PivotSpec2 {
            source: (0, 0, 5, 3),
            rows: vec![AxisField::plain(0)],
            cols: Vec::new(),
            values: vec![ValueField {
                col: 2,
                agg: Agg::Sum,
                label: Some("金额合计".into()),
                show_as: ShowAs::Normal,
                base: None,
            }],
            filters: vec![FilterField {
                col: 1,
                keep: Vec::new(),
            }],
            layout: PivotLayout::default(),
        };
        let mut model = PivotTableModel::new(
            "RegionalPivot".into(),
            "Data".into(),
            Some(seed.sheets[0].identity),
            1,
            (1, 0),
            spec,
        );
        let comp = compute_table(&seed.sheets[0], &model);
        let rect = write_table_styled(&mut seed.sheets[1], &mut seed.styles, (1, 0), &comp, &model);
        model.rect = rect;
        model.last_meta = comp.meta;
        model.last_meta.anchor = model.anchor;
        model.last_meta.rect = rect;
        seed.pivots.push(model);
        xlsx::save_atomic(&seed_path, &seed).unwrap();

        // Inject an Excel-only custom `<ext>` marker into xl/pivotTables/pivotTable1.xml
        // to prove untouched imported XML attributes & extensions are preserved verbatim.
        let xml = read_pivot_xml(&seed_path, "xl/pivotTables/pivotTable1.xml");
        let sentinel = r#"<ext uri="{77777777-8888-9999-AAAA-BBBBBBBBBBBB}"><x:customMarker xmlns:x="urn:test:pivot" tag="keep-imported-xml"/></ext>"#;
        let injected = if xml.contains("</extLst>") {
            xml.replacen("</extLst>", &format!("{sentinel}</extLst>"), 1)
        } else {
            xml.replacen(
                "</pivotTableDefinition>",
                &format!("<extLst>{sentinel}</extLst></pivotTableDefinition>"),
                1,
            )
        };
        sheetcore::patch::append_entry(
            &seed_path,
            "xl/pivotTables/pivotTable1.xml",
            injected.as_bytes(),
        )
        .unwrap();
    }

    let mut wb = xlsx::load(&seed_path).unwrap();
    assert_eq!(wb.pivots.len(), 1);
    assert_eq!(
        wb.pivots[0].imported_part.as_deref(),
        Some("xl/pivotTables/pivotTable1.xml")
    );
    assert!(!wb.pivots[0].modified);
    assert_eq!(wb.pivots[0].anchor, (1, 0));
    let orig_rect = wb.pivots[0].rect;
    let orig_page_rows = wb.pivots[0].last_meta.page_filter_rows;
    assert_eq!(orig_page_rows, 2, "1 page filter + 1 blank separator row");
    let orig_loc_ref = extract_location_ref(&read_pivot_xml(&seed_path, "xl/pivotTables/pivotTable1.xml"));
    let expected_s0_body = format!(
        "{}:{}",
        sheetcore::model::cell_name(orig_rect.0 + orig_page_rows, orig_rect.1),
        sheetcore::model::cell_name(orig_rect.2, orig_rect.3)
    );
    assert_eq!(orig_loc_ref, expected_s0_body);

    // S0 roundtrip
    let s0 = wb.clone();
    let s0_path = dir.path().join("piv_page_s0.xlsx");
    xlsx::save_atomic(&s0_path, &s0).unwrap();
    let s0_re = xlsx::load(&s0_path).unwrap();
    assert_workbook_semantic_eq(&s0, &s0_re, SemanticCompareMode::StrictOoxml, "piv_page S0");
    let s0_xml = read_pivot_xml(&s0_path, "xl/pivotTables/pivotTable1.xml");
    assert_eq!(extract_location_ref(&s0_xml), expected_s0_body);
    assert!(s0_xml.contains("keep-imported-xml"));
    assert!(s0_xml.contains("rowPageCount=\"1\""));

    // S1: 5 consecutive structural edits (InsertRows, InsertCols, DeleteRows, DeleteCols on Report + InsertRows on Data)
    let mut undo = UndoStack::new();
    let ops = [
        (1usize, Structural::InsertRows { at: 0, n: 3 }),
        (1usize, Structural::InsertCols { at: 0, n: 2 }),
        (1usize, Structural::DeleteRows { at: 0, n: 1 }),
        (1usize, Structural::DeleteCols { at: 0, n: 1 }),
        (0usize, Structural::InsertRows { at: 1, n: 1 }),
    ];
    for (si, op) in &ops {
        let c = WorkbookTx::execute(&mut wb, TxIntent::from_structural(*si, op), (*si, 0, 0)).unwrap();
        undo.push_tx(c);
    }
    // Net displacement on Report: +2 rows, +1 col; Data source expanded by +1 row.
    assert!(!wb.pivots[0].modified, "imported pivot stays non-rebuilt on axis shifts");
    assert_eq!(wb.pivots[0].anchor, (orig_rect.0 + 2, orig_rect.1 + 1));
    assert_eq!(
        wb.pivots[0].rect,
        (orig_rect.0 + 2, orig_rect.1 + 1, orig_rect.2 + 2, orig_rect.3 + 1)
    );
    assert_eq!(wb.pivots[0].spec.source, (0, 0, 6, 3));

    let expected_s1_body = format!(
        "{}:{}",
        sheetcore::model::cell_name(orig_rect.0 + 2 + orig_page_rows, orig_rect.1 + 1),
        sheetcore::model::cell_name(orig_rect.2 + 2, orig_rect.3 + 1)
    );
    let s1 = wb.clone();
    let s1_path = dir.path().join("piv_page_s1.xlsx");
    xlsx::save_atomic(&s1_path, &s1).unwrap();
    let s1_re = xlsx::load(&s1_path).unwrap();
    assert_workbook_semantic_eq(&s1, &s1_re, SemanticCompareMode::StrictOoxml, "piv_page S1");
    assert_eq!(s1_re.pivots[0].last_meta.page_filter_rows, orig_page_rows);
    let s1_xml = read_pivot_xml(&s1_path, "xl/pivotTables/pivotTable1.xml");
    assert_eq!(extract_location_ref(&s1_xml), expected_s1_body);
    assert!(s1_xml.contains("rowPageCount=\"1\""), "pageFields rowPageCount preserved");
    assert!(s1_xml.contains("keep-imported-xml"), "custom imported XML preserved verbatim");

    // Repeated in-place saves MUST be 100% idempotent (zero double-shifting!).
    let inplace_path = dir.path().join("piv_page_inplace.xlsx");
    let mut wb_inplace = wb.clone();
    for round in 0..3 {
        let receipt = xlsx::save_atomic_with_receipt(&inplace_path, &wb_inplace).unwrap();
        receipt.adopt_document(&mut wb_inplace, &inplace_path, true);
        let xml_now = read_pivot_xml(&inplace_path, "xl/pivotTables/pivotTable1.xml");
        assert_eq!(
            extract_location_ref(&xml_now),
            expected_s1_body,
            "repeated in-place save #{round} must never double-shift <location ref>"
        );
        assert!(xml_now.contains("keep-imported-xml"));
        let reopened = xlsx::load(&inplace_path).unwrap();
        assert_workbook_semantic_eq(
            &s1,
            &reopened,
            SemanticCompareMode::StrictOoxml,
            &format!("piv_page inplace save #{round}"),
        );
    }

    // S2: Undo all 5 ops -> S2 ≡ S0, BOTH on Save As AND when overwriting the S1 in-place file!
    for _ in 0..ops.len() {
        undo.undo_workbook(&mut wb, allow_all).unwrap();
    }
    let s2 = wb.clone();
    assert_workbook_semantic_eq(&s0, &s2, SemanticCompareMode::StrictMemory, "piv_page S2≡S0");
    let s2_path = dir.path().join("piv_page_s2.xlsx");
    xlsx::save_atomic(&s2_path, &s2).unwrap();
    let s2_re = xlsx::load(&s2_path).unwrap();
    assert_workbook_semantic_eq(&s0_re, &s2_re, SemanticCompareMode::StrictOoxml, "piv_page S2≡S0 xlsx");
    assert_eq!(
        extract_location_ref(&read_pivot_xml(&s2_path, "xl/pivotTables/pivotTable1.xml")),
        expected_s0_body
    );

    // Also test Undo saved in-place over `inplace_undo_path` (which currently has S1's `<location ref>` on disk
    // while `wb_roundtrip_undo.pivot_shifts` is empty after Undo!): `<location ref>` MUST revert back to S0!
    let mut undo2 = UndoStack::new();
    let mut wb_roundtrip_undo = xlsx::load(&seed_path).unwrap();
    let inplace_undo_path = dir.path().join("piv_page_inplace_undo.xlsx");
    for (si, op) in &ops {
        let c = WorkbookTx::execute(&mut wb_roundtrip_undo, TxIntent::from_structural(*si, op), (*si, 0, 0)).unwrap();
        undo2.push_tx(c);
    }
    let r_s1 = xlsx::save_atomic_with_receipt(&inplace_undo_path, &wb_roundtrip_undo).unwrap();
    r_s1.adopt_document(&mut wb_roundtrip_undo, &inplace_undo_path, true);
    assert_eq!(
        extract_location_ref(&read_pivot_xml(&inplace_undo_path, "xl/pivotTables/pivotTable1.xml")),
        expected_s1_body
    );
    for _ in 0..ops.len() {
        undo2.undo_workbook(&mut wb_roundtrip_undo, allow_all).unwrap();
    }
    assert!(wb_roundtrip_undo.pivot_shifts.is_empty());
    let r_s2 = xlsx::save_atomic_with_receipt(&inplace_undo_path, &wb_roundtrip_undo).unwrap();
    r_s2.adopt_document(&mut wb_roundtrip_undo, &inplace_undo_path, true);
    assert_eq!(
        extract_location_ref(&read_pivot_xml(&inplace_undo_path, "xl/pivotTables/pivotTable1.xml")),
        expected_s0_body,
        "in-place save after Undo with empty pivot_shifts must restore <location ref> to S0"
    );
    let reopened_inplace_s2 = xlsx::load(&inplace_undo_path).unwrap();
    assert_workbook_semantic_eq(
        &s0_re,
        &reopened_inplace_s2,
        SemanticCompareMode::StrictOoxml,
        "piv_page inplace S2≡S0",
    );

    // S3: Redo all 5 ops -> S3 ≡ S1
    for _ in 0..ops.len() {
        undo.redo_workbook(&mut wb, allow_all).unwrap();
    }
    let s3 = wb.clone();
    assert_workbook_semantic_eq(&s1, &s3, SemanticCompareMode::StrictMemory, "piv_page S3≡S1");
    let s3_path = dir.path().join("piv_page_s3.xlsx");
    xlsx::save_atomic(&s3_path, &s3).unwrap();
    let s3_re = xlsx::load(&s3_path).unwrap();
    assert_workbook_semantic_eq(&s1_re, &s3_re, SemanticCompareMode::StrictOoxml, "piv_page S3≡S1 xlsx");
    let s3_xml = read_pivot_xml(&s3_path, "xl/pivotTables/pivotTable1.xml");
    assert_eq!(extract_location_ref(&s3_xml), expected_s1_body);
    assert!(s3_xml.contains("keep-imported-xml"));

    // ------------------------------------------------------------------------
    // Part B: Horizontal `pageFields` (`rowPageCount="1" colPageCount="2"`,
    // where page-filter header is wider than the 2-column pivot body).
    // ------------------------------------------------------------------------
    let horiz_seed = dir.path().join("horiz_page_pivot_seed.xlsx");
    {
        let mut seed = Workbook::new_blank();
        seed.sheets[0].name = "Src".into();
        for (c, h) in ["部门", "区域", "渠道", "金额"].iter().enumerate() {
            seed.sheets[0].set(0, c as u32, txt_cell(h));
        }
        for (i, (d, r, ch, v)) in [
            ("研发", "华东", "线上", 100.0),
            ("财务", "华北", "线下", 200.0),
        ]
        .iter()
        .enumerate()
        {
            let row = (i + 1) as u32;
            seed.sheets[0].set(row, 0, txt_cell(d));
            seed.sheets[0].set(row, 1, txt_cell(r));
            seed.sheets[0].set(row, 2, txt_cell(ch));
            seed.sheets[0].set(row, 3, num_cell(*v));
        }
        sheetcore::sheet_ops::insert_sheet(&mut seed, 1, Sheet::new("Out"));
        let spec = PivotSpec2 {
            source: (0, 0, 2, 3),
            rows: vec![AxisField::plain(0)],
            cols: Vec::new(),
            values: vec![ValueField {
                col: 3,
                agg: Agg::Sum,
                label: Some("合计".into()),
                show_as: ShowAs::Normal,
                base: None,
            }],
            filters: vec![
                FilterField { col: 1, keep: Vec::new() },
                FilterField { col: 2, keep: Vec::new() },
            ],
            layout: PivotLayout::default(),
        };
        let mut model = PivotTableModel::new(
            "HorizPivot".into(),
            "Src".into(),
            Some(seed.sheets[0].identity),
            1,
            (1, 0),
            spec,
        );
        model.options.page_over_then_down = true;
        model.options.page_wrap = 2;
        let comp = compute_table(&seed.sheets[0], &model);
        let rect = write_table_styled(&mut seed.sheets[1], &mut seed.styles, (1, 0), &comp, &model);
        model.rect = rect;
        model.last_meta = comp.meta;
        model.last_meta.anchor = model.anchor;
        model.last_meta.rect = rect;
        seed.pivots.push(model);
        xlsx::save_atomic(&horiz_seed, &seed).unwrap();
    }
    let mut hwb = xlsx::load(&horiz_seed).unwrap();
    assert_eq!(hwb.pivots.len(), 1);
    let h_orig_rect = hwb.pivots[0].rect;
    let h_body_cols = hwb.pivots[0].last_meta.body_cols;
    let h_page_rows = hwb.pivots[0].last_meta.page_filter_rows;
    assert!(
        h_orig_rect.3 - h_orig_rect.1 + 1 > h_body_cols,
        "horizontal page filters must extend wider than pivot body ({h_orig_rect:?} vs body_cols={h_body_cols})"
    );
    WorkbookTx::execute(
        &mut hwb,
        TxIntent::from_structural(1, &Structural::InsertRows { at: 0, n: 2 }),
        (1, 0, 0),
    )
    .unwrap();
    WorkbookTx::execute(
        &mut hwb,
        TxIntent::from_structural(1, &Structural::InsertCols { at: 0, n: 1 }),
        (1, 0, 0),
    )
    .unwrap();
    let horiz_out = dir.path().join("horiz_page_pivot_shifted.xlsx");
    xlsx::save_atomic(&horiz_out, &hwb).unwrap();
    let h_xml = read_pivot_xml(&horiz_out, "xl/pivotTables/pivotTable1.xml");
    let expected_h_body = format!(
        "{}:{}",
        sheetcore::model::cell_name(h_orig_rect.0 + 2 + h_page_rows, h_orig_rect.1 + 1),
        sheetcore::model::cell_name(h_orig_rect.2 + 2, h_orig_rect.1 + 1 + h_body_cols - 1)
    );
    assert_eq!(
        extract_location_ref(&h_xml),
        expected_h_body,
        "horizontal page-filter body width must stay exact after InsertRows+InsertCols"
    );
    let hwb_re = xlsx::load(&horiz_out).unwrap();
    assert_workbook_semantic_eq(&hwb, &hwb_re, SemanticCompareMode::StrictOoxml, "horiz_page shifted");

    // ------------------------------------------------------------------------
    // Part C: Coexistence & part-path deduplication with `wb.external_pivots`
    // (must NOT double-shift or clobber external_pivots' part).
    // ------------------------------------------------------------------------
    let mut dedup_wb = xlsx::load(&seed_path).unwrap();
    let target_sid = dedup_wb.sheets[1].identity;
    let ext_expected_rect = (orig_rect.0 + 5, orig_rect.1 + 2, orig_rect.2 + 5, orig_rect.3 + 2);
    dedup_wb.external_pivots.push(
        sheetcore::pivot_parse::external::ExternalPivot::stub_for_test(
            target_sid,
            "ExtShadow".into(),
            "xl/pivotTables/pivotTable1.xml".into(),
            ext_expected_rect,
        ),
    );
    // Move imported model rect to a different place; because `external_pivots` owns
    // `xl/pivotTables/pivotTable1.xml`, `sync_imported_pivot_locations` MUST skip it
    // so `external::write_locations` is the sole writer for that part.
    dedup_wb.pivots[0].rect = (orig_rect.0 + 9, orig_rect.1 + 4, orig_rect.2 + 9, orig_rect.3 + 4);
    let dedup_out = dir.path().join("dedup_ext_pivot.xlsx");
    xlsx::save_atomic(&dedup_out, &dedup_wb).unwrap();
    let expected_ext_ref = format!(
        "{}:{}",
        sheetcore::model::cell_name(ext_expected_rect.0, ext_expected_rect.1),
        sheetcore::model::cell_name(ext_expected_rect.2, ext_expected_rect.3)
    );
    assert_eq!(
        extract_location_ref(&read_pivot_xml(&dedup_out, "xl/pivotTables/pivotTable1.xml")),
        expected_ext_ref,
        "external_pivots part must be deduplicated against sync_imported_pivot_locations"
    );
    assert_no_saving_leftovers(dir.path(), "cat2 imported pivot location sync");
}

#[test]
fn m5p3d2_176_floating_picture_snapshot_detects_zeroed_offsets_and_swapped_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("two_pics.xlsx");

    let png_a = tiny_png_red();
    let png_b = tiny_png_blue();
    assert_eq!(png_a.len(), png_b.len(), "two test PNGs must share identical byte length");
    assert_ne!(png_a, png_b, "two test PNGs must have distinct bytes");

    let mut wb = Workbook::new_blank();
    wb.sheets[0].pictures.push(Picture {
        rect: (1, 1, 4, 4),
        off: [19_050, 9_525, 28_575, 19_050],
        part: sheetcore::pic_write::memory_part(&png_a, "png"),
        data: Some(Arc::new(png_a.clone())),
        ext: "png".into(),
        name: "LogoA".into(),
        ..Default::default()
    });
    wb.sheets[0].pictures.push(Picture {
        rect: (1, 5, 4, 8),
        off: [9_525, 19_050, 38_100, 9_525],
        part: sheetcore::pic_write::memory_part(&png_b, "png"),
        data: Some(Arc::new(png_b.clone())),
        ext: "png".into(),
        name: "LogoB".into(),
        ..Default::default()
    });
    wb.sheets[0].pictures_dirty = true;
    xlsx::save_atomic(&path, &wb).unwrap();

    let reopened = xlsx::load(&path).unwrap();
    assert_workbook_semantic_eq(
        &wb,
        &reopened,
        SemanticCompareMode::StrictOoxml,
        "m5p3d2_176 clean two-pic roundtrip",
    );

    // Negative check 1: zeroing EMU anchor offsets must be reported as a semantic diff.
    let mut zero_off = reopened.clone();
    zero_off.sheets[0].pictures[0].off = [0; 4];
    for mode in [SemanticCompareMode::StrictMemory, SemanticCompareMode::StrictOoxml] {
        let diffs = SemanticWorkbook::capture(&reopened, mode)
            .diff(&SemanticWorkbook::capture(&zero_off, mode), mode);
        assert!(
            !diffs.is_empty() && diffs.iter().any(|d| d.contains(".pictures")),
            "zeroed picture offsets must produce a diff in {mode:?}: {diffs:?}"
        );
    }

    // Negative check 2: swapping media bytes between two same-size same-format pictures on disk
    // (keeping identical rect/ext/name/off/part names!) must be reported as a semantic diff!
    let swapped_path = dir.path().join("two_pics_swapped.xlsx");
    std::fs::copy(&path, &swapped_path).unwrap();
    let part0 = reopened.sheets[0].pictures[0].part.clone();
    let part1 = reopened.sheets[0].pictures[1].part.clone();
    assert_ne!(part0, part1);
    sheetcore::fixups::write_parts(
        &swapped_path,
        &[
            (part0.clone(), png_b.clone()),
            (part1.clone(), png_a.clone()),
        ],
    )
    .unwrap();
    let swapped_reopened = xlsx::load(&swapped_path).unwrap();
    for mode in [SemanticCompareMode::StrictMemory, SemanticCompareMode::StrictOoxml] {
        let diffs = SemanticWorkbook::capture(&reopened, mode)
            .diff(&SemanticWorkbook::capture(&swapped_reopened, mode), mode);
        assert!(
            !diffs.is_empty() && diffs.iter().any(|d| d.contains(".pictures")),
            "swapped media bytes between same-size PNGs must produce a diff in {mode:?}: {diffs:?}"
        );
    }

    // Negative check 3: changing placement mode must be detected.
    let mut changed_place = reopened.clone();
    changed_place.sheets[0].pictures[0].placement = sheetcore::pic::PicturePlacement::OneCell {
        width_emu: 952_500,
        height_emu: 952_500,
    };
    let diffs = SemanticWorkbook::capture(&reopened, SemanticCompareMode::StrictOoxml)
        .diff(&SemanticWorkbook::capture(&changed_place, SemanticCompareMode::StrictOoxml), SemanticCompareMode::StrictOoxml);
    assert!(
        !diffs.is_empty() && diffs.iter().any(|d| d.contains(".pictures")),
        "picture placement mutation must produce a diff: {diffs:?}"
    );
}

#[test]
fn m5p3d2_178_implicit_default_style_and_sheet_defaults_mutations_detected() {
    let dir = tempfile::tempdir().unwrap();
    let base_path = dir.path().join("defaults_base.xlsx");

    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(0, 0, txt_cell("Normal"));
    xlsx::save_atomic(&base_path, &wb).unwrap();
    let wb_base = xlsx::load(&base_path).unwrap();
    assert_workbook_semantic_eq(
        &wb,
        &wb_base,
        SemanticCompareMode::StrictOoxml,
        "m5p3d2_178 clean default roundtrip",
    );

    // 1. Mutating workbook default font in xl/styles.xml (Calibri -> Arial) must be detected!
    let font_path = dir.path().join("defaults_font_mut.xlsx");
    std::fs::copy(&base_path, &font_path).unwrap();
    let styles_xml = String::from_utf8(
        sheetcore::fixups::read_part_file(&font_path, "xl/styles.xml").unwrap(),
    )
    .unwrap();
    assert!(styles_xml.contains(r#"name val="Calibri""#), "{styles_xml}");
    let styles_arial = styles_xml.replace(r#"name val="Calibri""#, r#"name val="Arial""#);
    sheetcore::fixups::write_parts(&font_path, &[("xl/styles.xml".into(), styles_arial.into_bytes())])
        .unwrap();
    let wb_font = xlsx::load(&font_path).unwrap();
    for mode in [SemanticCompareMode::StrictMemory, SemanticCompareMode::StrictOoxml] {
        let diffs = SemanticWorkbook::capture(&wb_base, mode)
            .diff(&SemanticWorkbook::capture(&wb_font, mode), mode);
        assert!(
            diffs.iter().any(|d| d.contains("wb.default_style")),
            "mutating workbook default font must trigger wb.default_style diff in {mode:?}: {diffs:?}"
        );
    }

    // 2. Mutating workbook default font size in xl/styles.xml (11 -> 14) must be detected!
    let size_path = dir.path().join("defaults_size_mut.xlsx");
    std::fs::copy(&base_path, &size_path).unwrap();
    let styles_14 = styles_xml.replace(r#"sz val="11""#, r#"sz val="14""#);
    sheetcore::fixups::write_parts(&size_path, &[("xl/styles.xml".into(), styles_14.into_bytes())])
        .unwrap();
    let wb_size = xlsx::load(&size_path).unwrap();
    for mode in [
        SemanticCompareMode::StrictMemory,
        SemanticCompareMode::StrictOoxml,
        SemanticCompareMode::Biff8Common,
    ] {
        let diffs = SemanticWorkbook::capture(&wb_base, mode)
            .diff(&SemanticWorkbook::capture(&wb_size, mode), mode);
        assert!(
            diffs.iter().any(|d| d.contains("wb.default_style")),
            "mutating workbook default font size must trigger wb.default_style diff in {mode:?}: {diffs:?}"
        );
    }

    // 3. Mutating style 0 attributes (font/size/bold/color) in memory must be detected!
    let mut wb_st0 = wb.clone();
    let mut custom_styles = sheetcore::style::StyleTable::default();
    custom_styles.intern(CellStyle {
        font: "Georgia".into(),
        size: 13.0,
        bold: true,
        color: [10, 20, 30],
        ..CellStyle::default_dark()
    });
    wb_st0.styles = custom_styles;
    for mode in [
        SemanticCompareMode::StrictMemory,
        SemanticCompareMode::StrictOoxml,
        SemanticCompareMode::Biff8Common,
    ] {
        let diffs = SemanticWorkbook::capture(&wb, mode)
            .diff(&SemanticWorkbook::capture(&wb_st0, mode), mode);
        assert!(
            diffs.iter().any(|d| d.contains("wb.default_style")),
            "mutating style 0 attrs must trigger wb.default_style diff in {mode:?}: {diffs:?}"
        );
    }

    // 4. Mutating per-sheet default row height must be detected (and valid custom default roundtrips cleanly)!
    let mut wb_rh = wb.clone();
    wb_rh.sheets[0].rows.set_default(28.0);
    for mode in [
        SemanticCompareMode::StrictMemory,
        SemanticCompareMode::StrictOoxml,
        SemanticCompareMode::Biff8Common,
    ] {
        let diffs = SemanticWorkbook::capture(&wb, mode)
            .diff(&SemanticWorkbook::capture(&wb_rh, mode), mode);
        assert!(
            diffs.iter().any(|d| d.contains(".default_row_height")),
            "mutating sheet default_row_height must produce diff in {mode:?}: {diffs:?}"
        );
    }
    let _ = roundtrip_dual_format(&wb_rh, dir.path(), "m5p3d2_178_custom_def_rh");

    // 5. Mutating per-sheet default col width must be detected (and valid custom default roundtrips cleanly)!
    let mut wb_cw = wb.clone();
    wb_cw.sheets[0].cols.set_default(104.0);
    for mode in [
        SemanticCompareMode::StrictMemory,
        SemanticCompareMode::StrictOoxml,
        SemanticCompareMode::Biff8Common,
    ] {
        let diffs = SemanticWorkbook::capture(&wb, mode)
            .diff(&SemanticWorkbook::capture(&wb_cw, mode), mode);
        assert!(
            diffs.iter().any(|d| d.contains(".default_col_width")),
            "mutating sheet default_col_width must produce diff in {mode:?}: {diffs:?}"
        );
    }
    let _ = roundtrip_dual_format(&wb_cw, dir.path(), "m5p3d2_178_custom_def_cw");
}
