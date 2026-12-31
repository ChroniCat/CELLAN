//! Multi-level cascading dropdown (二级 / 三级联动下拉) engine, Excel/WPS-compatible
//! defined-name escaping, atomic workbook transaction intent/delta, and upstream
//! parent-change stale-child detection.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use crate::dv::{DataValidation, DvKind};
use crate::model::{Cell, Sheet, SheetVisibility, Value, Workbook, cell_name, col_label};
use crate::sync::{MAX_COLS, MAX_ROWS};
use crate::tx::{CellBatchIntent, CellWrite, RecalcScope, TxEffects, TxError};
use crate::undo::CellDelta;

/// Hard safety caps to avoid accidental multi-million-row hangs in wizard preview/apply.
pub const MAX_CASCADE_SCAN_ROWS: u32 = 100_000;
pub const MAX_CASCADE_LEVEL1_ITEMS: usize = 2_000;
pub const MAX_CASCADE_LEVEL2_GROUPS: usize = 4_000;
pub const MAX_CASCADE_TOTAL_NAMES: usize = 8_000;
const EXCEL_DV_FORMULA_SAFE_LIMIT: usize = 220;
const EXCEL_NAME_MAX_LEN: usize = 200;

/// Supported input table shapes for building a 2-level or 3-level cascade hierarchy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CascadeDataLayout {
    /// Detail hierarchy columns (e.g. Province | City | District in 2–3 adjacent/picked columns).
    DetailColumns,
    /// Grouped columns (each column header is a parent key; non-blank rows below are children).
    GroupedColumns,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CascadeLevel2Node {
    pub label: String,
    pub children: std::sync::Arc<Vec<String>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CascadeLevel1Node {
    pub label: String,
    pub children: Vec<CascadeLevel2Node>,
}

/// Deduplicated 2-level or 3-level hierarchy preserving first-seen display order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CascadeTree {
    pub levels: u8,
    pub nodes: Vec<CascadeLevel1Node>,
    pub total_rows_scanned: usize,
    pub skipped_blank_rows: usize,
}

impl CascadeTree {
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    pub fn level1_count(&self) -> usize {
        self.nodes.len()
    }

    pub fn level2_count(&self) -> usize {
        self.nodes.iter().map(|n| n.children.len()).sum()
    }

    pub fn level3_count(&self) -> usize {
        self.nodes
            .iter()
            .flat_map(|n| n.children.iter())
            .map(|c| c.children.len())
            .sum()
    }

    pub fn level2_for(&self, l1_idx: usize) -> &[CascadeLevel2Node] {
        self.nodes
            .get(l1_idx)
            .map(|n| n.children.as_slice())
            .unwrap_or(&[])
    }

    pub fn level3_for(&self, l1_idx: usize, l2_idx: usize) -> &[String] {
        self.nodes
            .get(l1_idx)
            .and_then(|n| n.children.get(l2_idx))
            .map(|c| c.children.as_slice())
            .unwrap_or(&[])
    }
}

/// Specification for reading a 2–3 column detail table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetailSourceSpec {
    pub sheet: usize,
    pub rect: (u32, u32, u32, u32),
    pub has_header: bool,
    pub col_l1: u32,
    pub col_l2: u32,
    pub col_l3: Option<u32>,
}

/// Specification for reading grouped columns (parent header + children underneath).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GroupedSourceSpec {
    pub sheet: usize,
    pub rect_l12: (u32, u32, u32, u32),
    /// Optional second grouped block where headers are Level-2 names and cells below are Level-3 items.
    pub rect_l23: Option<(usize, (u32, u32, u32, u32))>,
}

/// Smart initial defaults inferred from the current worksheet and selection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetectedCascadeDefaults {
    pub layout: CascadeDataLayout,
    pub source_rect: (u32, u32, u32, u32),
    pub has_header: bool,
    pub levels: u8,
    pub target_l1: (u32, u32, u32, u32),
    pub target_l2: (u32, u32, u32, u32),
    pub target_l3: Option<(u32, u32, u32, u32)>,
    pub helper_sheet_name: String,
    pub helper_area_start: (u32, u32),
}

/// Where the wizard stores generated lookup option columns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CascadeHelperPlacement {
    NewHiddenSheet {
        name: String,
    },
    NewVisibleSheet {
        name: String,
    },
    ExistingArea {
        sheet: usize,
        start_row: u32,
        start_col: u32,
        allow_overwrite: bool,
    },
}

/// Complete wizard apply configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CascadeApplyOptions {
    pub target_sheet: usize,
    pub range_l1: (u32, u32, u32, u32),
    pub range_l2: (u32, u32, u32, u32),
    pub range_l3: Option<(u32, u32, u32, u32)>,
    pub helper: CascadeHelperPlacement,
    pub cascade_clear: bool,
    pub pill_style: bool,
    pub allow_blank: bool,
    pub show_dropdown: bool,
}

/// Human-readable summary of generated formulas & lookup layout for wizard preview.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CascadeFormulaPreview {
    pub prefix: String,
    pub level1_formula: String,
    pub level2_formula: String,
    pub level3_formula: Option<String>,
    pub uses_index_match_l2: bool,
    pub uses_index_match_l3: bool,
    pub defined_name_count: usize,
    pub helper_cols_needed: u32,
    pub helper_rows_needed: u32,
}

/// Helper storage mutation carried inside [`CascadeValidationIntent`].
#[derive(Clone, Debug)]
pub enum CascadeHelperWrite {
    AppendSheet(Box<Sheet>),
    WriteArea(CellBatchIntent),
}

/// Atomic single-step workbook transaction payload for applying a cascading dropdown configuration.
#[derive(Clone, Debug)]
pub struct CascadeValidationIntent {
    pub target_sheet: usize,
    pub helper: CascadeHelperWrite,
    pub names_to_add: Vec<(String, Option<usize>, String)>,
    pub dv_rects_to_clear: Vec<(u32, u32, u32, u32)>,
    pub dv_rules_to_add: Vec<DataValidation>,
}

/// Reversible helper undo payload stored inside [`CascadeValidationDelta`].
#[derive(Clone, Debug)]
pub enum CascadeHelperUndo {
    AppendedSheet {
        index: usize,
        identity: u64,
        sheet: Box<Sheet>,
    },
    AreaCells {
        sheet: usize,
        sheet_id: u64,
        deltas: Arc<Vec<CellDelta>>,
        before_rich: Vec<((u32, u32), Vec<crate::richtext::RichRun>)>,
    },
}

/// Lightweight reversible delta for single-step Undo/Redo of a cascade wizard application.
#[derive(Clone, Debug)]
pub struct CascadeValidationDelta {
    pub target_sheet: usize,
    pub target_sheet_id: u64,
    pub helper: CascadeHelperUndo,
    pub names_before: Vec<(String, Option<usize>, String)>,
    pub names_after: Vec<(String, Option<usize>, String)>,
    pub dv_before: Vec<DataValidation>,
    pub dv_after: Vec<DataValidation>,
}

// ============================================================================
// A1 Address Helpers
// ============================================================================

/// Parse a single A1 cell address (ignoring `$` and surrounding whitespace) into 0-based `(row, col)`.
pub fn parse_a1_cell(text: &str) -> Option<(u32, u32)> {
    crate::a1::parse_cell_ignoring_dollar(text.trim())
}

/// Parse an A1 range such as `A1:C50`, `$E$2:$E$100`, or single cell `B2` into normalized 0-based `(r1, c1, r2, c2)`.
pub fn parse_a1_range(text: &str) -> Option<(u32, u32, u32, u32)> {
    let s = text.trim();
    if s.is_empty() {
        return None;
    }
    if let Some((a, b)) = s.split_once(':') {
        let (r1, c1) = parse_a1_cell(a)?;
        let (r2, c2) = parse_a1_cell(b)?;
        Some((r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2)))
    } else {
        let (r, c) = parse_a1_cell(s)?;
        Some((r, c, r, c))
    }
}

/// Format a 0-based `(r1, c1, r2, c2)` rectangle as `A1:C50` (or `B2` for a single cell).
pub fn format_a1_range(rect: (u32, u32, u32, u32)) -> String {
    let (r1, c1, r2, c2) = normalize_rect(rect);
    if r1 == r2 && c1 == c2 {
        cell_name(r1, c1)
    } else {
        format!("{}:{}", cell_name(r1, c1), cell_name(r2, c2))
    }
}

#[inline]
fn normalize_rect((r1, c1, r2, c2): (u32, u32, u32, u32)) -> (u32, u32, u32, u32) {
    (r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2))
}

#[inline]
fn rects_overlap(a: (u32, u32, u32, u32), b: (u32, u32, u32, u32)) -> bool {
    a.0 <= b.2 && b.0 <= a.2 && a.1 <= b.3 && b.1 <= a.3
}

fn quote_sheet_name(name: &str) -> String {
    format!("'{}'", name.replace('\'', "''"))
}

fn quote_excel_str(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

// ============================================================================
// Excel / WPS Defined-Name Validation & Sanitization
// ============================================================================

/// Returns `true` if `name` is a valid Excel/WPS defined name (handles Unicode/CJK,
/// rejects leading digits, A1/R1C1 cell-ref collisions, illegal punctuation, and >255 UTF-16).
pub fn is_valid_excel_defined_name(name: &str) -> bool {
    if name.is_empty() || name.encode_utf16().count() > 255 {
        return false;
    }
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_alphabetic() || first == '_' || first == '\\') {
        return false;
    }
    for ch in chars {
        if !(ch.is_alphanumeric() || matches!(ch, '_' | '.' | '?')) {
            return false;
        }
    }
    // Disallow R, C, A1-style refs, and R1C1-style refs.
    if name.eq_ignore_ascii_case("R") || name.eq_ignore_ascii_case("C") {
        return false;
    }
    if parse_a1_cell(name).is_some() {
        return false;
    }
    if is_r1c1_like(name) {
        return false;
    }
    true
}

fn is_r1c1_like(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() < 2 || !matches!(b[0], b'R' | b'r') {
        return false;
    }
    let mut i = 1;
    let r_start = i;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    if i == b.len() {
        return i > r_start;
    }
    if !matches!(b[i], b'C' | b'c') {
        return false;
    }
    i += 1;
    let c_start = i;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    i == b.len() && (i > c_start || r_start < i)
}

/// Returns `true` if `ch` is safe inside a defined name body (after the leading `_LD<n>_` prefix).
#[inline]
fn is_safe_name_body_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_' || ch == '.'
}

/// Allocate a short workbook-unique prefix (`_LD1_`, `_LD2_`, ...) guaranteed not to collide
/// with any existing defined name in `wb.names`.
pub fn allocate_cascade_prefix(wb: &Workbook) -> String {
    let existing: Vec<String> = wb
        .names
        .iter()
        .map(|(n, _, _)| n.to_ascii_uppercase())
        .collect();
    for idx in 1u32..=99_999 {
        let candidate = format!("_LD{idx}_");
        let upper = candidate.to_ascii_uppercase();
        if !existing.iter().any(|n| n.starts_with(&upper)) {
            return candidate;
        }
    }
    "_LDX_".into()
}

/// Allocate a valid unique helper worksheet name (e.g. `联动数据`, `联动数据_2`, ...).
pub fn allocate_helper_sheet_name(wb: &Workbook, preferred: &str) -> String {
    let base = preferred.trim();
    let base = if base.is_empty() { "联动数据" } else { base };
    if crate::sheet_ops::valid_name(wb, None, base) {
        return base.to_string();
    }
    for idx in 2u32..=9_999 {
        let suffix = format!("_{idx}");
        let max_base_chars = 31usize.saturating_sub(suffix.chars().count());
        let prefix: String = base.chars().take(max_base_chars).collect();
        let candidate = format!("{prefix}{suffix}");
        if crate::sheet_ops::valid_name(wb, None, &candidate) {
            return candidate;
        }
    }
    "联动数据_9999".into()
}

fn sanitize_with_illegal_chars(raw: &str, illegal: &[char]) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if illegal.contains(&ch) {
            out.push('_');
        } else {
            out.push(ch);
        }
    }
    out
}

fn build_substitute_expr(cell_ref: &str, illegal: &[char]) -> String {
    let mut expr = cell_ref.to_string();
    for &ch in illegal {
        let needle = quote_excel_str(&ch.to_string());
        expr = format!("SUBSTITUTE({expr},{needle},\"_\")");
    }
    expr
}

fn pick_absent_delimiter<'a>(keys: impl Iterator<Item = &'a str>) -> char {
    // Never include `'~'`, `'*'`, or `'?'` because `MATCH(..., ..., 0)` treats them as wildcards/escapes.
    const CANDIDATES: &[char] = &['|', '§', '¶', '^', '¦', '\u{241F}', '\u{00B7}'];
    let all: Vec<&str> = keys.collect();
    for &ch in CANDIDATES {
        if !all.iter().any(|k| k.contains(ch)) {
            return ch;
        }
    }
    '\u{241F}'
}

/// Escape Excel `MATCH(..., ..., 0)` wildcard characters (`~`, `*`, `?`) via nested `SUBSTITUTE`
/// so literal parent labels (e.g. `"1~3月"`, `"A*B"`, `"X?Y"`) match exact lookup keys instead
/// of acting as wildcard patterns.
fn build_match_literal_expr(expr: &str) -> String {
    format!(
        "SUBSTITUTE(SUBSTITUTE(SUBSTITUTE({expr},\"~\",\"~~\"),\"*\",\"~*\"),\"?\",\"~?\")"
    )
}

#[inline]
fn pivot_contains_cell(
    p: &crate::pivot_engine::PivotTableModel,
    sheet: usize,
    r: u32,
    c: u32,
) -> bool {
    if p.target_sheet != sheet {
        return false;
    }
    if p.contains_cell(sheet, r, c) || p.anchor == (r, c) {
        return true;
    }
    if p.last_meta.rect != (0, 0, 0, 0) && p.last_meta.contains(r, c) {
        return true;
    }
    p.last_meta
        .filter_buttons
        .iter()
        .any(|b| b.row == r && b.col == c)
}

// ============================================================================
// Hierarchy Detection & Tree Builders
// ============================================================================

/// Infer layout, source range, header flag, level count, and non-overlapping default target ranges.
pub fn detect_source_defaults(
    wb: &Workbook,
    sheet_idx: usize,
    sel: (u32, u32, u32, u32),
) -> DetectedCascadeDefaults {
    let norm_sel = normalize_rect(sel);
    let helper_sheet_name = allocate_helper_sheet_name(wb, "联动数据");
    let Some(sh) = wb.sheets.get(sheet_idx) else {
        return DetectedCascadeDefaults {
            layout: CascadeDataLayout::DetailColumns,
            source_rect: (0, 0, 19, 1),
            has_header: true,
            levels: 2,
            target_l1: (1, 3, 99, 3),
            target_l2: (1, 4, 99, 4),
            target_l3: None,
            helper_sheet_name,
            helper_area_start: (0, 26),
        };
    };

    // Expand single-cell selection to its contiguous current region when non-empty.
    let mut source_rect = if norm_sel.0 == norm_sel.2 && norm_sel.1 == norm_sel.3 {
        let reg = crate::sort_filter::current_region(sh, norm_sel.0, norm_sel.1);
        if reg.2 > reg.0 || reg.3 > reg.1 {
            reg
        } else if let Some(used) = sh.used_bounds() {
            used
        } else {
            (0, 0, 19, 1)
        }
    } else {
        norm_sel
    };

    // Clamp whole-column/huge selection to used_bounds so preview stays fast.
    if let Some(used) = sh.used_bounds() {
        if source_rect.2 > used.2 && source_rect.2 - source_rect.0 > 1_000 {
            source_rect.2 = used.2.max(source_rect.0);
        }
        if source_rect.3 > used.3 && source_rect.3 - source_rect.1 > 64 {
            source_rect.3 = used.3.max(source_rect.1);
        }
    }

    let col_count = source_rect.3.saturating_sub(source_rect.1) + 1;
    let row_count = source_rect.2.saturating_sub(source_rect.0) + 1;

    // Heuristic: if 2–3 cols and col 0 has repeating parent labels across rows -> DetailColumns;
    // otherwise if >=2 cols with distinct headers and unique/independent column lists -> GroupedColumns.
    let mut col0_vals = Vec::new();
    let sample_end = source_rect.0.saturating_add(row_count.min(200) - 1);
    for r in source_rect.0..=sample_end {
        let v = wb.display_cell(sheet_idx, r, source_rect.1);
        let t = v.trim();
        if !t.is_empty() {
            col0_vals.push(t.to_string());
        }
    }
    let col0_unique: HashSet<&str> = col0_vals.iter().map(String::as_str).collect();
    let col0_has_repeats = col0_vals.len() > col0_unique.len();

    let (layout, levels, has_header) = if col_count >= 2 && col_count <= 3 && col0_has_repeats {
        // Check if row 0 looks like a header: row 0 value in col 0 never repeats in rows 1..
        let first_val = wb.display_cell(sheet_idx, source_rect.0, source_rect.1);
        let first_trimmed = first_val.trim();
        let header_repeats_below = !first_trimmed.is_empty()
            && col0_vals
                .iter()
                .skip(1)
                .any(|v| v == first_trimmed);
        let has_hdr = !first_trimmed.is_empty() && !header_repeats_below && row_count >= 3;
        (
            CascadeDataLayout::DetailColumns,
            if col_count >= 3 { 3 } else { 2 },
            has_hdr,
        )
    } else if col_count >= 2 && row_count >= 2 {
        // If 2–3 columns and col 0 is completely empty in row 0, prefer Detail; else Grouped.
        let top_non_empty = (source_rect.1..=source_rect.3.min(source_rect.1 + 16))
            .filter(|&c| !wb.display_cell(sheet_idx, source_rect.0, c).trim().is_empty())
            .count();
        if top_non_empty >= 2 && (!col0_has_repeats || col_count > 3) {
            (CascadeDataLayout::GroupedColumns, 2, true)
        } else {
            (
                CascadeDataLayout::DetailColumns,
                if col_count >= 3 { 3 } else { 2 },
                row_count >= 3,
            )
        }
    } else {
        (CascadeDataLayout::DetailColumns, 2, true)
    };

    // Smart non-overlapping target column suggestions (right of used/source table).
    let right_col = sh
        .used_bounds()
        .map(|u| u.3.max(source_rect.3))
        .unwrap_or(source_rect.3);
    let base_target_col = if sh.used_bounds().is_none() {
        norm_sel.1.min(MAX_COLS.saturating_sub(4))
    } else {
        right_col
            .saturating_add(2)
            .min(MAX_COLS.saturating_sub(4))
    };
    let target_r1 = 1u32; // Row 2 (leaving Row 1 for headers)
    let target_r2 = 99u32; // Row 100
    let target_l1 = (target_r1, base_target_col, target_r2, base_target_col);
    let target_l2 = (
        target_r1,
        base_target_col + 1,
        target_r2,
        base_target_col + 1,
    );
    let target_l3 = (levels >= 3).then_some((
        target_r1,
        base_target_col + 2,
        target_r2,
        base_target_col + 2,
    ));
    let helper_area_col = base_target_col
        .saturating_add(5)
        .min(MAX_COLS.saturating_sub(16));

    DetectedCascadeDefaults {
        layout,
        source_rect,
        has_header,
        levels,
        target_l1,
        target_l2,
        target_l3,
        helper_sheet_name,
        helper_area_start: (0, helper_area_col),
    }
}

/// Build a deduplicated 2- or 3-level hierarchy tree from detail hierarchy columns (Layout A).
pub fn build_tree_from_detail(
    wb: &Workbook,
    spec: &DetailSourceSpec,
) -> Result<CascadeTree, String> {
    let Some(sh) = wb.sheets.get(spec.sheet) else {
        return Err("数据源工作表不存在".into());
    };
    let (r1, c1, r2, c2) = normalize_rect(spec.rect);
    if spec.col_l1 < c1 || spec.col_l1 > c2 || spec.col_l2 < c1 || spec.col_l2 > c2 {
        return Err("一级或二级列超出数据源区域".into());
    }
    if spec.col_l1 == spec.col_l2 {
        return Err("一级列与二级列不能相同".into());
    }
    if let Some(c3) = spec.col_l3 {
        if c3 < c1 || c3 > c2 {
            return Err("三级列超出数据源区域".into());
        }
        if c3 == spec.col_l1 || c3 == spec.col_l2 {
            return Err("三级列不能与一级或二级列重复".into());
        }
    }
    let data_r1 = if spec.has_header {
        r1.saturating_add(1)
    } else {
        r1
    };
    if data_r1 > r2 {
        return Err("数据源区域没有可用的明细数据行".into());
    }
    let effective_r2 = sh
        .used_bounds()
        .map(|u| r2.min(u.2))
        .unwrap_or(r2);
    if effective_r2 < data_r1 {
        return Err("数据源区域为空".into());
    }
    if effective_r2 - data_r1 >= MAX_CASCADE_SCAN_ROWS {
        return Err(format!(
            "数据源超过 {} 行上限，请缩小明细区域",
            MAX_CASCADE_SCAN_ROWS
        ));
    }

    let levels = if spec.col_l3.is_some() { 3 } else { 2 };
    let mut nodes: Vec<CascadeLevel1Node> = Vec::new();
    let mut l1_index: HashMap<String, usize> = HashMap::new();
    let mut l2_indices: Vec<HashMap<String, usize>> = Vec::new();
    let mut l3_sets: Vec<Vec<HashSet<String>>> = Vec::new();
    let mut total_rows_scanned = 0usize;
    let mut skipped_blank_rows = 0usize;
    let mut total_l2 = 0usize;

    for r in data_r1..=effective_r2 {
        total_rows_scanned += 1;
        let v1 = wb.display_cell(spec.sheet, r, spec.col_l1);
        let t1 = v1.trim();
        let v2 = wb.display_cell(spec.sheet, r, spec.col_l2);
        let t2 = v2.trim();
        let v3 = spec
            .col_l3
            .map(|c3| wb.display_cell(spec.sheet, r, c3))
            .unwrap_or_default();
        let t3 = v3.trim();

        if t1.is_empty() && t2.is_empty() && t3.is_empty() {
            skipped_blank_rows += 1;
            continue;
        }
        if t1.is_empty() || t2.is_empty() {
            skipped_blank_rows += 1;
            continue;
        }

        let i1 = if let Some(&idx) = l1_index.get(t1) {
            idx
        } else {
            if nodes.len() >= MAX_CASCADE_LEVEL1_ITEMS {
                return Err(format!(
                    "一级选项超过 {} 项上限",
                    MAX_CASCADE_LEVEL1_ITEMS
                ));
            }
            let idx = nodes.len();
            l1_index.insert(t1.to_string(), idx);
            nodes.push(CascadeLevel1Node {
                label: t1.to_string(),
                children: Vec::new(),
            });
            l2_indices.push(HashMap::new());
            l3_sets.push(Vec::new());
            idx
        };

        let i2 = if let Some(&idx) = l2_indices[i1].get(t2) {
            idx
        } else {
            if total_l2 >= MAX_CASCADE_LEVEL2_GROUPS {
                return Err(format!(
                    "二级分组超过 {} 组上限",
                    MAX_CASCADE_LEVEL2_GROUPS
                ));
            }
            total_l2 += 1;
            let idx = nodes[i1].children.len();
            l2_indices[i1].insert(t2.to_string(), idx);
            nodes[i1].children.push(CascadeLevel2Node {
                label: t2.to_string(),
                children: Default::default(),
            });
            l3_sets[i1].push(HashSet::new());
            idx
        };

        if levels == 3 && !t3.is_empty() && l3_sets[i1][i2].insert(t3.to_string()) {
            std::sync::Arc::make_mut(&mut nodes[i1].children[i2].children).push(t3.to_string());
        }
    }

    if nodes.is_empty() {
        return Err("未在数据源中解析出有效的联动层级（请检查一级/二级列是否为空）".into());
    }
    if levels == 3 && nodes.iter().all(|n| n.children.iter().all(|c| c.children.is_empty())) {
        return Err("三级列未找到非空数据，请检查三级列或切换为二级联动".into());
    }

    Ok(CascadeTree {
        levels,
        nodes,
        total_rows_scanned,
        skipped_blank_rows,
    })
}

/// Build a deduplicated 2- or 3-level hierarchy tree from grouped columns (Layout B:
/// each column header is a parent, cells below are its children).
pub fn build_tree_from_grouped(
    wb: &Workbook,
    spec: &GroupedSourceSpec,
) -> Result<CascadeTree, String> {
    let Some(sh) = wb.sheets.get(spec.sheet) else {
        return Err("数据源工作表不存在".into());
    };
    let (r1, c1, r2, c2) = normalize_rect(spec.rect_l12);
    if r1 >= r2 {
        return Err("分组列区域至少需要 2 行（首行为父项标题，下方为子项）".into());
    }
    let effective_r2 = sh.used_bounds().map(|u| r2.min(u.2)).unwrap_or(r2);
    if effective_r2 <= r1 {
        return Err("分组列区域没有子项数据".into());
    }
    if effective_r2 - r1 >= MAX_CASCADE_SCAN_ROWS {
        return Err(format!(
            "分组列区域超过 {} 行上限",
            MAX_CASCADE_SCAN_ROWS
        ));
    }

    // Optional Level-2 -> Level-3 grouped block.
    let mut l3_map: HashMap<String, std::sync::Arc<Vec<String>>> = HashMap::new();
    let levels = if let Some((s23, rect23)) = spec.rect_l23 {
        let Some(sh23) = wb.sheets.get(s23) else {
            return Err("三级分组数据源工作表不存在".into());
        };
        let (a1, b1, a2, b2) = normalize_rect(rect23);
        if a1 >= a2 {
            return Err("三级分组区域至少需要 2 行（首行为二级父项，下方为三级子项）".into());
        }
        let eff_a2 = sh23.used_bounds().map(|u| a2.min(u.2)).unwrap_or(a2);
        if eff_a2 <= a1 {
            return Err("三级分组区域没有子项数据".into());
        }
        if eff_a2 - a1 >= MAX_CASCADE_SCAN_ROWS {
            return Err(format!(
                "三级分组区域超过 {} 行上限",
                MAX_CASCADE_SCAN_ROWS
            ));
        }
        let mut seen_values = HashMap::<String, HashSet<String>>::new();
        let mut bytes = 0;
        for c in b1..=b2 {
            let hdr_raw = wb.display_cell(s23, a1, c);
            let hdr = hdr_raw.trim();
            if hdr.is_empty() {
                continue;
            }
            let entry = l3_map.entry(hdr.to_string()).or_default();
            let seen = seen_values.entry(hdr.to_string()).or_default();
            for r in (a1 + 1)..=eff_a2 {
                let raw = wb.display_cell(s23, r, c);
                let t = raw.trim();
                if !t.is_empty() && seen.insert(t.to_string()) {
                    bytes = cascade_option_bytes(bytes, 1, size_of::<String>(), t.len())?;
                    std::sync::Arc::make_mut(entry).push(t.to_string());
                }
            }
        }
        3
    } else {
        2
    };

    let mut nodes: Vec<CascadeLevel1Node> = Vec::new();
    let mut l1_index: HashMap<String, usize> = HashMap::new();
    let mut l2_seen: Vec<HashSet<String>> = Vec::new();
    let mut total_rows_scanned = 0usize;
    let mut skipped_blank_rows = 0usize;

    let mut total_l2 = 0;
    for c in c1..=c2 {
        let hdr_raw = wb.display_cell(spec.sheet, r1, c);
        let hdr = hdr_raw.trim();
        if hdr.is_empty() {
            continue;
        }
        let i1 = if let Some(&idx) = l1_index.get(hdr) {
            idx
        } else {
            if nodes.len() >= MAX_CASCADE_LEVEL1_ITEMS {
                return Err(format!(
                    "一级选项超过 {} 项上限",
                    MAX_CASCADE_LEVEL1_ITEMS
                ));
            }
            let idx = nodes.len();
            l1_index.insert(hdr.to_string(), idx);
            nodes.push(CascadeLevel1Node {
                label: hdr.to_string(),
                children: Vec::new(),
            });
            l2_seen.push(HashSet::new());
            idx
        };

        for r in (r1 + 1)..=effective_r2 {
            total_rows_scanned += 1;
            let raw = wb.display_cell(spec.sheet, r, c);
            let t = raw.trim();
            if t.is_empty() {
                skipped_blank_rows += 1;
                continue;
            }
            if l2_seen[i1].insert(t.to_string()) {
                total_l2 += 1;
                if total_l2 > MAX_CASCADE_LEVEL2_GROUPS {
                    return Err(format!("二级分组超过 {} 组上限", MAX_CASCADE_LEVEL2_GROUPS));
                }
                let l3_children = l3_map.get(t).cloned().unwrap_or_default();
                nodes[i1].children.push(CascadeLevel2Node {
                    label: t.to_string(),
                    children: l3_children,
                });
            }
        }
    }

    // Drop any Level-1 headers that had zero children underneath.
    nodes.retain(|n| !n.children.is_empty());
    if nodes.is_empty() {
        return Err("分组列中未找到带子项的有效父项列".into());
    }
    if levels == 3 && nodes.iter().all(|n| n.children.iter().all(|c| c.children.is_empty())) {
        return Err("三级分组区域未匹配到任何二级选项名称，请检查三级分组表头".into());
    }

    Ok(CascadeTree {
        levels,
        nodes,
        total_rows_scanned,
        skipped_blank_rows,
    })
}

// ============================================================================
// Wizard Planner -> Excel/WPS-Compatible Names, INDIRECT Formulas & Helper Sheet
// ============================================================================

struct Level2NamingPlan {
    uses_index_match: bool,
    formula: String,
    /// `(parent_l1_label, defined_name)` in tree order.
    group_names: Vec<(String, String)>,
    /// Lookup index names when `uses_index_match` is true: `(key_range_name, val_range_name)`.
    map_names: Option<(String, String)>,
}

struct Level3NamingPlan {
    uses_index_match: bool,
    formula: String,
    /// `(p1, p2, defined_name)` for each L2 group that has non-empty L3 children.
    group_names: Vec<(String, String, String)>,
    /// Lookup index names & join delimiter when `uses_index_match` is true.
    map_names: Option<(String, String, char)>,
}

fn plan_level2_names(
    prefix: &str,
    tree: &CascadeTree,
    anchor_l1_ref: &str,
) -> Level2NamingPlan {
    let l1_labels: Vec<&str> = tree.nodes.iter().map(|n| n.label.as_str()).collect();
    let mut illegal: Vec<char> = Vec::new();
    let mut has_unsupported_for_sub = false;
    for &label in &l1_labels {
        for ch in label.chars() {
            if !is_safe_name_body_char(ch) {
                if matches!(ch, '"' | '\\' | '\n' | '\r' | '\t') {
                    has_unsupported_for_sub = true;
                } else if !illegal.contains(&ch) {
                    illegal.push(ch);
                }
            }
        }
    }

    let can_try_clean = !has_unsupported_for_sub && illegal.len() <= 5;
    if can_try_clean {
        let mut seen_upper = HashSet::new();
        let mut names = Vec::with_capacity(tree.nodes.len());
        let mut all_valid = true;
        for &label in &l1_labels {
            let body = sanitize_with_illegal_chars(label, &illegal);
            let nm = format!("{prefix}2_{body}");
            if nm.encode_utf16().count() > EXCEL_NAME_MAX_LEN
                || !is_valid_excel_defined_name(&nm)
                || !seen_upper.insert(nm.to_ascii_uppercase())
            {
                all_valid = false;
                break;
            }
            names.push((label.to_string(), nm));
        }
        if all_valid {
            let arg = build_substitute_expr(anchor_l1_ref, &illegal);
            let formula = format!("=INDIRECT(\"{prefix}2_\"&{arg})");
            if formula.len() <= EXCEL_DV_FORMULA_SAFE_LIMIT {
                return Level2NamingPlan {
                    uses_index_match: false,
                    formula,
                    group_names: names,
                    map_names: None,
                };
            }
        }
    }

    // Lossless fallback: numbered names + 2-column lookup table + scalar INDEX/MATCH inside INDIRECT.
    let group_names: Vec<(String, String)> = l1_labels
        .iter()
        .enumerate()
        .map(|(i, &label)| (label.to_string(), format!("{prefix}2_{}", i + 1)))
        .collect();
    let key_name = format!("{prefix}M2K");
    let val_name = format!("{prefix}M2V");
    let lookup_expr = build_match_literal_expr(&format!("{anchor_l1_ref}&\"\""));
    let formula = format!("=INDIRECT(INDEX({val_name},MATCH({lookup_expr},{key_name},0)))");
    Level2NamingPlan {
        uses_index_match: true,
        formula,
        group_names,
        map_names: Some((key_name, val_name)),
    }
}

fn plan_level3_names(
    prefix: &str,
    tree: &CascadeTree,
    anchor_l1_ref: &str,
    anchor_l2_ref: &str,
) -> Level3NamingPlan {
    let mut pairs: Vec<(&str, &str)> = Vec::new();
    for n1 in &tree.nodes {
        for n2 in &n1.children {
            // Empty branches participate in collision detection too. They must never
            // resolve to a nonempty sibling's name through a shared separator.
            pairs.push((n1.label.as_str(), n2.label.as_str()));
        }
    }

    let mut illegal: Vec<char> = Vec::new();
    let mut has_unsupported_for_sub = false;
    for &(p1, p2) in &pairs {
        for ch in p1.chars().chain(p2.chars()) {
            if !is_safe_name_body_char(ch) {
                if matches!(ch, '"' | '\\' | '\n' | '\r' | '\t') {
                    has_unsupported_for_sub = true;
                } else if !illegal.contains(&ch) {
                    illegal.push(ch);
                }
            }
        }
    }

    let can_try_clean = !has_unsupported_for_sub && illegal.len() <= 3;
    if can_try_clean {
        let mut seen_upper = HashSet::new();
        let mut names = Vec::with_capacity(pairs.len());
        let mut all_valid = true;
        for &(p1, p2) in &pairs {
            let b1 = sanitize_with_illegal_chars(p1, &illegal);
            let b2 = sanitize_with_illegal_chars(p2, &illegal);
            let nm = format!("{prefix}3_{b1}_{b2}");
            if nm.encode_utf16().count() > EXCEL_NAME_MAX_LEN
                || !is_valid_excel_defined_name(&nm)
                || !seen_upper.insert(nm.to_ascii_uppercase())
            {
                all_valid = false;
                break;
            }
            names.push((p1.to_string(), p2.to_string(), nm));
        }
        if all_valid {
            let e1 = build_substitute_expr(anchor_l1_ref, &illegal);
            let e2 = build_substitute_expr(anchor_l2_ref, &illegal);
            let formula = format!("=INDIRECT(\"{prefix}3_\"&{e1}&\"_\"&{e2})");
            if formula.len() <= EXCEL_DV_FORMULA_SAFE_LIMIT {
                return Level3NamingPlan {
                    uses_index_match: false,
                    formula,
                    group_names: names,
                    map_names: None,
                };
            }
        }
    }

    let delim = pick_absent_delimiter(pairs.iter().flat_map(|&(a, b)| [a, b]));
    let group_names: Vec<(String, String, String)> = pairs
        .iter()
        .enumerate()
        .map(|(i, &(p1, p2))| (p1.to_string(), p2.to_string(), format!("{prefix}3_{}", i + 1)))
        .collect();
    let key_name = format!("{prefix}M3K");
    let val_name = format!("{prefix}M3V");
    let delim_lit = quote_excel_str(&delim.to_string());
    let lookup_expr =
        build_match_literal_expr(&format!("{anchor_l1_ref}&{delim_lit}&{anchor_l2_ref}"));
    let formula = format!("=INDIRECT(INDEX({val_name},MATCH({lookup_expr},{key_name},0)))");
    Level3NamingPlan {
        uses_index_match: true,
        formula,
        group_names,
        map_names: Some((key_name, val_name, delim)),
    }
}

/// MATCH treats wildcard escapes as part of its 255 UTF-16 unit lookup limit.
fn validate_lookup_keys<'a>(keys: impl Iterator<Item = &'a str>, mapped: bool) -> Result<(), String> {
    let mut seen = HashSet::new();
    for key in keys {
        if !seen.insert(key.to_uppercase()) {
            return Err(format!("联动标签「{key}」与其他项仅大小写不同，请改为可区分的名称"));
        }
        if mapped && key.encode_utf16().count() + key.matches(['*', '?', '~']).count() > 255 {
            let label = key.chars().take(40).collect::<String>();
            return Err(format!("联动标签「{label}…」转义或组合后的查找值超过 255 个字符，请缩短标签"));
        }
    }
    Ok(())
}

/// Plan helper sheet/area cells, workbook defined names, and Level 1/2(/3) data validations.
pub fn plan_cascade_validation(
    wb: &Workbook,
    tree: &CascadeTree,
    opts: &CascadeApplyOptions,
) -> Result<(CascadeValidationIntent, CascadeFormulaPreview), String> {
    if tree.is_empty() || tree.level2_count() == 0 {
        return Err("联动数据源为空，无法生成下拉规则".into());
    }
    let Some(target_sh) = wb.sheets.get(opts.target_sheet) else {
        return Err("目标工作表不存在".into());
    };
    if target_sh.protection.as_ref().is_some_and(|p| p.sheet) {
        return Err(format!("工作表「{}」已受保护，无法修改数据验证", target_sh.name));
    }

    let r_l1 = normalize_rect(opts.range_l1);
    let r_l2 = normalize_rect(opts.range_l2);
    let r_l3 = opts.range_l3.map(normalize_rect);

    if r_l1.1 != r_l1.3 || r_l2.1 != r_l2.3 || r_l3.is_some_and(|r| r.1 != r.3) {
        return Err("每个联动级别的目标区域必须为单列区域（例如 E2:E100）".into());
    }
    if r_l1.2 >= MAX_ROWS || r_l2.2 >= MAX_ROWS || r_l3.is_some_and(|r| r.2 >= MAX_ROWS) {
        return Err("目标区域超出工作表行数上限".into());
    }
    if r_l1.2 - r_l1.0 != r_l2.2 - r_l2.0
        || r_l3.is_some_and(|r| r.2 - r.0 != r_l1.2 - r_l1.0)
    {
        return Err("各级目标区域的行数必须一致（例如 E2:E100、F2:F100、G2:G100）".into());
    }
    if rects_overlap(r_l1, r_l2)
        || r_l3.is_some_and(|r| rects_overlap(r_l1, r) || rects_overlap(r_l2, r))
    {
        return Err("一级、二级、三级目标区域不能重叠".into());
    }
    if r_l3.is_some() && (tree.levels < 3 || tree.level3_count() == 0) {
        return Err("当前数据源仅包含二级数据，无法配置三级目标区域".into());
    }

    if r_l3.is_some() {
        let mut sizes = HashMap::new();
        let mut used = 0;
        for list in tree.nodes.iter().flat_map(|node| node.children.iter().map(|child| &child.children)) {
            let &mut text = sizes.entry(std::sync::Arc::as_ptr(list))
                .or_insert_with(|| list.iter().map(String::len).sum());
            used = cascade_option_bytes(used, list.len().max(1), size_of::<CellWrite>(), text)?;
        }
    }
    let prefix = allocate_cascade_prefix(wb);
    let anchor_l1 = cell_name(r_l1.0, r_l1.1);
    let anchor_l2 = cell_name(r_l2.0, r_l2.1);

    let l1_name = format!("{prefix}L1");
    let l1_formula = format!("={l1_name}");
    let l2_plan = plan_level2_names(&prefix, tree, &anchor_l1);
    let l3_plan = r_l3
        .is_some()
        .then(|| plan_level3_names(&prefix, tree, &anchor_l1, &anchor_l2));

    validate_lookup_keys(tree.nodes.iter().map(|node| node.label.as_str()), l2_plan.uses_index_match)?;
    if let Some(plan) = &l3_plan {
        for node in &tree.nodes {
            validate_lookup_keys(node.children.iter().map(|child| child.label.as_str()), false)?;
        }
        if let Some((_, _, sep)) = plan.map_names.as_ref() {
            let keys = plan.group_names.iter().map(|(a, b, _)| format!("{a}{sep}{b}")).collect::<Vec<_>>();
            validate_lookup_keys(keys.iter().map(String::as_str), true)?;
        }
    }

    // Build lookup columns: Vec<(header, Vec<values>, Option<defined_name>)>
    struct HelperColumn<'a> {
        header: String,
        values: std::borrow::Cow<'a, [String]>,
        defined_name: Option<String>,
    }

    let mut columns: Vec<HelperColumn> = Vec::new();
    // Col 0: Level 1 list
    columns.push(HelperColumn {
        header: "一级列表".into(),
        values: tree.nodes.iter().map(|n| n.label.clone()).collect::<Vec<_>>().into(),
        defined_name: Some(l1_name),
    });

    // Optional L2 key -> name lookup map
    if let Some((ref map_k, ref map_v)) = l2_plan.map_names {
        columns.push(HelperColumn {
            header: "二级索引键".into(),
            values: l2_plan
                .group_names
                .iter()
                .map(|(label, _)| label.clone())
                .collect::<Vec<_>>().into(),
            defined_name: Some(map_k.clone()),
        });
        columns.push(HelperColumn {
            header: "二级索引名".into(),
            values: l2_plan
                .group_names
                .iter()
                .map(|(_, nm)| nm.clone())
                .collect::<Vec<_>>().into(),
            defined_name: Some(map_v.clone()),
        });
    }

    // Level 2 option columns
    for (node, (_, nm)) in tree.nodes.iter().zip(l2_plan.group_names.iter()) {
        columns.push(HelperColumn {
            header: format!("二级: {}", node.label),
            values: node.children.iter().map(|c| c.label.clone()).collect::<Vec<_>>().into(),
            defined_name: Some(nm.clone()),
        });
    }

    // Optional Level 3 lookup map & option columns
    if let Some(ref l3) = l3_plan {
        if let Some((ref map_k, ref map_v, delim)) = l3.map_names {
            columns.push(HelperColumn {
                header: "三级索引键".into(),
                values: l3
                    .group_names
                    .iter()
                    .map(|(p1, p2, _)| format!("{p1}{delim}{p2}"))
                    .collect::<Vec<_>>().into(),
                defined_name: Some(map_k.clone()),
            });
            columns.push(HelperColumn {
                header: "三级索引名".into(),
                values: l3
                    .group_names
                    .iter()
                    .map(|(_, _, nm)| nm.clone())
                    .collect::<Vec<_>>().into(),
                defined_name: Some(map_v.clone()),
            });
        }

        let mut group_iter = l3.group_names.iter();
        for n1 in &tree.nodes {
            for n2 in &n1.children {
                if let Some((_, _, nm)) = group_iter.next()
                {
                    columns.push(HelperColumn {
                        header: format!("三级: {} / {}", n1.label, n2.label),
                        values: if n2.children.is_empty() {
                            vec![String::new()].into()
                        } else {
                            n2.children.as_slice().into()
                        },
                        defined_name: Some(nm.clone()),
                    });
                }
            }
        }
    }

    let helper_cols_needed = columns.len() as u32;
    let helper_rows_needed = columns
        .iter()
        .map(|c| c.values.len() as u32 + 1)
        .max()
        .unwrap_or(1);

    let (helper_sheet_name, base_row, base_col, helper_write) = match &opts.helper {
        CascadeHelperPlacement::NewHiddenSheet { name }
        | CascadeHelperPlacement::NewVisibleSheet { name } => {
            if wb.protection.as_ref().is_some_and(|p| p.lock_structure) {
                return Err("工作簿结构已受保护，无法新建辅助工作表".into());
            }
            let trimmed = name.trim();
            if !crate::sheet_ops::valid_name(wb, None, trimmed) {
                return Err(format!("辅助工作表名称「{trimmed}」无效或与已有工作表重名"));
            }
            if helper_cols_needed > MAX_COLS || helper_rows_needed > MAX_ROWS {
                return Err("生成的联动辅助数据超过工作表行列上限".into());
            }
            let mut sh = Sheet::new_blank(trimmed.to_string());
            if matches!(opts.helper, CascadeHelperPlacement::NewHiddenSheet { .. }) {
                sh.set_visibility(SheetVisibility::Hidden);
            }
            for (ci, col) in columns.iter().enumerate() {
                let c = ci as u32;
                sh.set(
                    0,
                    c,
                    Cell {
                        value: Value::Text(col.header.clone().into()),
                        formula: None,
                    },
                );
                for (ri, val) in col.values.iter().enumerate() {
                    sh.set(
                        (ri + 1) as u32,
                        c,
                        Cell {
                            value: Value::Text(val.clone().into()),
                            formula: None,
                        },
                    );
                }
            }
            (
                trimmed.to_string(),
                0u32,
                0u32,
                CascadeHelperWrite::AppendSheet(Box::new(sh)),
            )
        }
        CascadeHelperPlacement::ExistingArea {
            sheet,
            start_row,
            start_col,
            allow_overwrite,
        } => {
            let Some(hsh) = wb.sheets.get(*sheet) else {
                return Err("指定的辅助数据工作表不存在".into());
            };
            if hsh.protection.as_ref().is_some_and(|p| p.sheet) {
                return Err(format!("辅助区域所在工作表「{}」已受保护", hsh.name));
            }
            let Some(end_col) = start_col.checked_add(helper_cols_needed.saturating_sub(1)) else {
                return Err("辅助区域超出工作表最大列数".into());
            };
            let Some(end_row) = start_row.checked_add(helper_rows_needed.saturating_sub(1)) else {
                return Err("辅助区域超出工作表最大行数".into());
            };
            if end_col >= MAX_COLS || end_row >= MAX_ROWS {
                return Err("辅助区域超出工作表最大行列限制".into());
            }
            let area_rect = (*start_row, *start_col, end_row, end_col);
            if *sheet == opts.target_sheet
                && (rects_overlap(area_rect, r_l1)
                    || rects_overlap(area_rect, r_l2)
                    || r_l3.is_some_and(|r| rects_overlap(area_rect, r)))
            {
                return Err("辅助数据区域与目标下拉区域重叠，请更换辅助区域位置".into());
            }
            if !*allow_overwrite {
                let occupied = hsh
                    .iter_rect_views(area_rect)
                    .any(|(_, cell)| cell.has_formula() || !cell.value().is_empty());
                if occupied {
                    return Err(format!(
                        "辅助区域 {} 已有数据，请更换空白区域或勾选允许覆盖",
                        format_a1_range(area_rect)
                    ));
                }
            }
            // Reject overlap with dynamic spills, CSE arrays, merge interiors, or pivot tables.
            for ci in 0..columns.len() {
                let c = start_col + ci as u32;
                let col_rows = columns[ci].values.len() as u32 + 1;
                for r_off in 0..col_rows {
                    let r = start_row + r_off;
                    if hsh.spilled.contains(&crate::model::CellRef::new(r, c))
                        || hsh.arrays.iter().any(|&(_, (r1, c1, r2, c2))| {
                            r >= r1 && r <= r2 && c >= c1 && c <= c2
                        })
                    {
                        return Err(format!(
                            "辅助区域 {} 与数组或动态溢出区域冲突，请更换辅助区域",
                            cell_name(r, c)
                        ));
                    }
                    if hsh.merges.iter().any(|&(r1, c1, r2, c2)| {
                        r >= r1 && r <= r2 && c >= c1 && c <= c2 && (r, c) != (r1, c1)
                    }) {
                        return Err(format!(
                            "辅助区域 {} 与合并单元格内部冲突，请更换辅助区域",
                            cell_name(r, c)
                        ));
                    }
                    if wb
                        .pivots
                        .iter()
                        .any(|p| pivot_contains_cell(p, *sheet, r, c))
                        || wb
                            .external_pivots
                            .iter()
                            .any(|p| p.contains(hsh.identity, (r, c)))
                    {
                        return Err(format!(
                            "辅助区域 {} 与数据透视表重叠，请更换辅助区域",
                            cell_name(r, c)
                        ));
                    }
                }
            }
            let mut writes = Vec::new();
            for (ci, col) in columns.iter().enumerate() {
                let c = start_col + ci as u32;
                writes.push(CellWrite::cell(
                    *start_row,
                    c,
                    Cell {
                        value: Value::Text(col.header.clone().into()),
                        formula: None,
                    },
                ));
                for (ri, val) in col.values.iter().enumerate() {
                    writes.push(CellWrite::cell(
                        start_row + 1 + ri as u32,
                        c,
                        Cell {
                            value: Value::Text(val.clone().into()),
                            formula: None,
                        },
                    ));
                }
            }
            (
                hsh.name.clone(),
                *start_row,
                *start_col,
                CascadeHelperWrite::WriteArea(CellBatchIntent::new(*sheet, writes)),
            )
        }
    };

    let quoted_helper = quote_sheet_name(&helper_sheet_name);
    let mut names_to_add = Vec::with_capacity(columns.len());
    for (ci, col) in columns.iter().enumerate() {
        if let Some(ref nm) = col.defined_name
            && !col.values.is_empty()
        {
            let col_lbl = col_label(base_col + ci as u32);
            let r_start = base_row + 2; // 1-based row after header
            let r_end = base_row + 1 + col.values.len() as u32;
            let refers = format!("{quoted_helper}!${col_lbl}${r_start}:${col_lbl}${r_end}");
            names_to_add.push((nm.clone(), None, refers));
        }
    }
    if names_to_add.len() > MAX_CASCADE_TOTAL_NAMES {
        return Err(format!(
            "生成的定义名称数量 ({}) 超过上限 {}",
            names_to_add.len(),
            MAX_CASCADE_TOTAL_NAMES
        ));
    }

    let make_rule = |rect: (u32, u32, u32, u32), formula: String, is_child: bool| DataValidation {
        ranges: vec![rect],
        kind: DvKind::List,
        f1: formula,
        allow_blank: opts.allow_blank,
        show_dropdown: opts.show_dropdown,
        pill_style: opts.pill_style,
        cascade_clear: is_child && opts.cascade_clear,
        ..Default::default()
    };

    let mut dv_rects_to_clear = vec![r_l1, r_l2];
    let mut dv_rules_to_add = vec![
        make_rule(r_l1, l1_formula.clone(), false),
        make_rule(r_l2, l2_plan.formula.clone(), true),
    ];
    let l3_formula_opt = if let (Some(r3), Some(l3)) = (r_l3, l3_plan.as_ref()) {
        dv_rects_to_clear.push(r3);
        dv_rules_to_add.push(make_rule(r3, l3.formula.clone(), true));
        Some(l3.formula.clone())
    } else {
        None
    };

    let preview = CascadeFormulaPreview {
        prefix,
        level1_formula: l1_formula,
        level2_formula: l2_plan.formula,
        level3_formula: l3_formula_opt,
        uses_index_match_l2: l2_plan.uses_index_match,
        uses_index_match_l3: l3_plan.as_ref().is_some_and(|p| p.uses_index_match),
        defined_name_count: names_to_add.len(),
        helper_cols_needed,
        helper_rows_needed,
    };

    let intent = CascadeValidationIntent {
        target_sheet: opts.target_sheet,
        helper: helper_write,
        names_to_add,
        dv_rects_to_clear,
        dv_rules_to_add,
    };
    Ok((intent, preview))
}

// ============================================================================
// Atomic WorkbookTx Execution & Undo/Redo Replay
// ============================================================================

/// Subtract `cut` from `rect`, pushing up to 4 non-overlapping remainder strips into `out`.
fn subtract_rect(
    rect: (u32, u32, u32, u32),
    cut: (u32, u32, u32, u32),
    out: &mut Vec<(u32, u32, u32, u32)>,
) {
    let (r1, c1, r2, c2) = rect;
    let (cr1, cc1, cr2, cc2) = cut;
    if r2 < cr1 || r1 > cr2 || c2 < cc1 || c1 > cc2 {
        out.push(rect);
        return;
    }
    let ir1 = r1.max(cr1);
    let ir2 = r2.min(cr2);
    if r1 < ir1 {
        out.push((r1, c1, ir1 - 1, c2));
    }
    if r2 > ir2 {
        out.push((ir2 + 1, c1, r2, c2));
    }
    if c1 < cc1 {
        out.push((ir1, c1, ir2, cc1 - 1));
    }
    if c2 > cc2 {
        out.push((ir1, cc2 + 1, ir2, c2));
    }
}

/// Carve `clear_rects` out of existing DV rules on a sheet, removing empty rules.
pub fn carve_dv_rects(dv_list: &mut Vec<DataValidation>, clear_rects: &[(u32, u32, u32, u32)]) {
    if clear_rects.is_empty() {
        return;
    }
    for mut rule in std::mem::take(dv_list) {
        let mut kept = Vec::new();
        for rect in std::mem::take(&mut rule.ranges) {
            let rect = normalize_rect(rect);
            let mut remaining = vec![rect];
            for &cut in clear_rects {
                let mut next = Vec::with_capacity(remaining.len());
                for part in remaining {
                    subtract_rect(part, normalize_rect(cut), &mut next);
                }
                remaining = next;
                if remaining.is_empty() { break; }
            }
            kept.extend(remaining.into_iter().map(|part| ((rect.0, rect.1), part)));
        }
        dv_list.extend(crate::dv::reanchored_validations(&rule, &rule, kept));
    }
}

impl CascadeValidationIntent {
    /// Strict zero-mutation preflight before executing the atomic transaction.
    pub fn preflight(&self, wb: &Workbook) -> Result<(), TxError> {
        let Some(target_sh) = wb.sheets.get(self.target_sheet) else {
            return Err(TxError::InvalidSheet);
        };
        if target_sh.protection.as_ref().is_some_and(|p| p.sheet) {
            return Err(TxError::WriteBlocked);
        }
        if self.dv_rules_to_add.is_empty() {
            return Err(TxError::NoOp);
        }
        for rule in &self.dv_rules_to_add {
            if rule.ranges.is_empty() {
                return Err(TxError::InvalidCellCoord);
            }
            for &(r1, c1, r2, c2) in &rule.ranges {
                if r1 > r2 || c1 > c2 || r2 >= MAX_ROWS || c2 >= MAX_COLS {
                    return Err(TxError::InvalidCellCoord);
                }
            }
        }
        match &self.helper {
            CascadeHelperWrite::AppendSheet(sheet) => {
                if wb.protection.as_ref().is_some_and(|p| p.lock_structure) {
                    return Err(TxError::WriteBlocked);
                }
                if !crate::sheet_ops::valid_name(wb, None, &sheet.name) {
                    return Err(TxError::InvalidSheetName);
                }
            }
            CascadeHelperWrite::WriteArea(batch) => {
                let Some(hsh) = wb.sheets.get(batch.sheet) else {
                    return Err(TxError::InvalidSheet);
                };
                if hsh.protection.as_ref().is_some_and(|p| p.sheet) {
                    return Err(TxError::WriteBlocked);
                }
                for w in &batch.writes {
                    if w.row >= MAX_ROWS || w.col >= MAX_COLS {
                        return Err(TxError::InvalidCellCoord);
                    }
                    if hsh.spilled.contains(&crate::model::CellRef::new(w.row, w.col)) {
                        return Err(TxError::WriteBlocked);
                    }
                    if hsh.arrays.iter().any(|&(_, (r1, c1, r2, c2))| {
                        w.row >= r1 && w.row <= r2 && w.col >= c1 && w.col <= c2
                    }) {
                        return Err(TxError::WriteBlocked);
                    }
                    if hsh.merges.iter().any(|&(r1, c1, r2, c2)| {
                        w.row >= r1
                            && w.row <= r2
                            && w.col >= c1
                            && w.col <= c2
                            && (w.row, w.col) != (r1, c1)
                    }) {
                        return Err(TxError::WriteBlocked);
                    }
                    if wb
                        .external_pivots
                        .iter()
                        .any(|p| p.contains(hsh.identity, (w.row, w.col)))
                    {
                        return Err(TxError::WriteBlocked);
                    }
                }
                if wb.pivots.iter().any(|p| {
                    batch
                        .writes
                        .iter()
                        .any(|w| pivot_contains_cell(p, batch.sheet, w.row, w.col))
                }) {
                    return Err(TxError::WriteBlocked);
                }
            }
        }
        let mut seen = HashSet::new();
        for (name, scope, _) in &self.names_to_add {
            let trimmed = name.trim();
            if trimmed.is_empty() || !is_valid_excel_defined_name(trimmed) {
                return Err(TxError::InvalidDefinedName);
            }
            if !seen.insert((trimmed.to_ascii_uppercase(), *scope)) {
                return Err(TxError::DuplicateDefinedName);
            }
            if wb
                .names
                .iter()
                .any(|(n, sc, _)| *sc == *scope && n.eq_ignore_ascii_case(trimmed))
            {
                return Err(TxError::DuplicateDefinedName);
            }
        }
        Ok(())
    }

    /// Execute atomically on `wb`, returning the reversible delta and post-commit effects.
    pub fn apply(self, wb: &mut Workbook) -> Result<(CascadeValidationDelta, TxEffects), TxError> {
        self.preflight(wb)?;

        let target_sheet = self.target_sheet;
        let target_sheet_id = wb.sheets[target_sheet].identity;
        let names_before = wb.names.clone();
        let dv_before = wb.sheets[target_sheet].dv.clone();

        let mut touched_sheets = vec![target_sheet];
        let mut structural = false;
        let mut coord_changed = false;

        let helper_undo = match self.helper {
            CascadeHelperWrite::AppendSheet(sheet) => {
                let index = wb.sheets.len();
                if !crate::sheet_ops::insert_sheet(wb, index, *sheet) {
                    return Err(TxError::InvalidSheetName);
                }
                let identity = wb.sheets[index].identity;
                let saved = Box::new(wb.sheets[index].clone());
                touched_sheets.push(index);
                structural = true;
                coord_changed = true;
                CascadeHelperUndo::AppendedSheet {
                    index,
                    identity,
                    sheet: saved,
                }
            }
            CascadeHelperWrite::WriteArea(batch) => {
                let h_si = batch.sheet;
                let sheet_id = wb.sheets[h_si].identity;
                let coords: Vec<(u32, u32)> =
                    batch.writes.iter().map(|w| (w.row, w.col)).collect();
                let mut deltas = crate::undo::capture(&wb.sheets[h_si], h_si, &coords);
                let mut before_rich = Vec::new();
                let hsh = &mut wb.sheets[h_si];
                for w in &batch.writes {
                    if let Some(cell) = &w.cell {
                        if let Some(old_runs) = hsh.rich.remove(&(w.row, w.col)) {
                            before_rich.push(((w.row, w.col), old_runs));
                        }
                        hsh.set(w.row, w.col, cell.clone());
                    }
                    if let Some(sid) = w.style {
                        hsh.set_style(w.row, w.col, sid);
                    }
                }
                if !before_rich.is_empty() {
                    hsh.rich_dirty = true;
                    hsh.bump_display_style_revision();
                }
                for d in &mut deltas {
                    d.after = wb.sheets[h_si]
                        .authored_input(d.row, d.col)
                        .map(|c| c.into_owned())
                        .unwrap_or_default();
                    d.after_style = wb.sheets[h_si].style_of(d.row, d.col);
                }
                if h_si != target_sheet {
                    touched_sheets.push(h_si);
                }
                CascadeHelperUndo::AreaCells {
                    sheet: h_si,
                    sheet_id,
                    deltas: Arc::new(deltas),
                    before_rich,
                }
            }
        };

        // Install defined names.
        for (name, scope, formula) in self.names_to_add {
            wb.names.push((name, scope, formula));
        }
        wb.names_dirty = true;
        let names_after = wb.names.clone();

        // Install target data validations.
        let tsh = &mut wb.sheets[target_sheet];
        carve_dv_rects(&mut tsh.dv, &self.dv_rects_to_clear);
        tsh.dv.extend(self.dv_rules_to_add);
        tsh.dv_dirty = true;
        tsh.bump_display_style_revision();
        let dv_after = tsh.dv.clone();

        wb.dirty = true;

        let delta = CascadeValidationDelta {
            target_sheet,
            target_sheet_id,
            helper: helper_undo,
            names_before,
            names_after,
            dv_before,
            dv_after,
        };
        let effects = TxEffects {
            recalc: RecalcScope::Full,
            invalidate_deps: true,
            invalidate_render_caches: true,
            coord_changed,
            structural,
            detached_sources: false,
            revision_deltas: match &delta.helper {
                CascadeHelperUndo::AreaCells { deltas, .. } => Arc::clone(deltas),
                CascadeHelperUndo::AppendedSheet { .. } => Arc::default(),
            },
            touched_sheets,
            new_focus: None,
            external_ref_changes: Vec::new(),
        };
        Ok((delta, effects))
    }
}

impl CascadeValidationDelta {
    pub fn is_empty(&self) -> bool {
        false
    }

    pub fn payload_bytes(&self) -> usize {
        let names_bytes: usize = self
            .names_before
            .iter()
            .chain(self.names_after.iter())
            .map(|(n, _, f)| n.len() + f.len() + 32)
            .sum();
        let dv_bytes = (self.dv_before.len() + self.dv_after.len()) * 160;
        let helper_bytes = match &self.helper {
            CascadeHelperUndo::AppendedSheet { sheet, .. } => sheet.len() * 64 + 512,
            CascadeHelperUndo::AreaCells {
                deltas,
                before_rich,
                ..
            } => deltas.len() * 96 + before_rich.len() * 128,
        };
        names_bytes + dv_bytes + helper_bytes
    }

    /// Replay Undo (`redo = false`) or Redo (`redo = true`) atomically in a single history step.
    pub fn replay(&self, wb: &mut Workbook, redo: bool) -> Result<TxEffects, TxError> {
        let target_idx = wb
            .sheets
            .iter()
            .position(|s| s.identity == self.target_sheet_id)
            .or_else(|| {
                (self.target_sheet_id == 0 && self.target_sheet < wb.sheets.len())
                    .then_some(self.target_sheet)
            })
            .ok_or(TxError::InvalidSheet)?;

        // Defensive protection & workbook structure checks BEFORE any mutation so direct replay
        // callers or reordered sheets can never bypass protection.
        if wb.sheets[target_idx]
            .protection
            .as_ref()
            .is_some_and(|p| p.sheet)
        {
            return Err(TxError::WriteBlocked);
        }
        let resolved_helper_si = match &self.helper {
            CascadeHelperUndo::AppendedSheet { .. } => {
                if wb.protection.as_ref().is_some_and(|p| p.lock_structure) {
                    return Err(TxError::WriteBlocked);
                }
                None
            }
            CascadeHelperUndo::AreaCells {
                sheet, sheet_id, ..
            } => {
                let h_si = wb
                    .sheets
                    .iter()
                    .position(|s| s.identity == *sheet_id)
                    .or_else(|| (*sheet_id == 0 && *sheet < wb.sheets.len()).then_some(*sheet))
                    .ok_or(TxError::InvalidSheet)?;
                if wb.sheets[h_si]
                    .protection
                    .as_ref()
                    .is_some_and(|p| p.sheet)
                {
                    return Err(TxError::WriteBlocked);
                }
                Some(h_si)
            }
        };

        let mut touched_sheets = vec![target_idx];
        let mut structural = false;
        let mut coord_changed = false;

        if redo {
            match &self.helper {
                CascadeHelperUndo::AppendedSheet { index, sheet, .. } => {
                    let insert_at = (*index).min(wb.sheets.len());
                    if !crate::sheet_ops::insert_sheet(wb, insert_at, (**sheet).clone()) {
                        return Err(TxError::InvalidSheetName);
                    }
                    touched_sheets.push(insert_at);
                    structural = true;
                    coord_changed = true;
                }
                CascadeHelperUndo::AreaCells {
                    deltas,
                    before_rich,
                    ..
                } => {
                    let h_si = resolved_helper_si.ok_or(TxError::InvalidSheet)?;
                    let hsh = &mut wb.sheets[h_si];
                    for d in deltas.iter() {
                        hsh.restore_cell_from_history(d.row, d.col, Some(d.after.clone()), None);
                        if d.before_style != d.after_style {
                            hsh.set_style(d.row, d.col, d.after_style);
                        }
                    }
                    if !before_rich.is_empty() {
                        for &(coord, _) in before_rich {
                            hsh.rich.remove(&coord);
                        }
                        hsh.rich_dirty = true;
                        hsh.bump_display_style_revision();
                    }
                    if h_si != target_idx {
                        touched_sheets.push(h_si);
                    }
                }
            }
            wb.names = self.names_after.clone();
            wb.names_dirty = true;
            let live_target = wb
                .sheets
                .iter()
                .position(|s| s.identity == self.target_sheet_id)
                .unwrap_or(target_idx);
            wb.sheets[live_target].dv = self.dv_after.clone();
            wb.sheets[live_target].dv_dirty = true;
            wb.sheets[live_target].bump_display_style_revision();
        } else {
            // Undo: restore DVs and defined names BEFORE deleting helper sheet via `sheet_ops::delete_sheet`.
            wb.sheets[target_idx].dv = self.dv_before.clone();
            wb.sheets[target_idx].dv_dirty = true;
            wb.sheets[target_idx].bump_display_style_revision();
            wb.names = self.names_before.clone();
            wb.names_dirty = true;

            match &self.helper {
                CascadeHelperUndo::AppendedSheet { identity, .. } => {
                    if let Some(pos) = wb.sheets.iter().position(|s| s.identity == *identity)
                        && wb.sheets.len() > 1
                        && crate::sheet_ops::delete_sheet(wb, pos)
                    {
                        structural = true;
                        coord_changed = true;
                    }
                }
                CascadeHelperUndo::AreaCells {
                    deltas,
                    before_rich,
                    ..
                } => {
                    let h_si = resolved_helper_si.ok_or(TxError::InvalidSheet)?;
                    let hsh = &mut wb.sheets[h_si];
                    for d in deltas.iter().rev() {
                        hsh.restore_cell_from_history(d.row, d.col, Some(d.before.clone()), None);
                        if d.before_style != d.after_style {
                            hsh.set_style(d.row, d.col, d.before_style);
                        }
                    }
                    if !before_rich.is_empty() {
                        for (coord, runs) in before_rich {
                            hsh.rich.insert(*coord, runs.clone());
                        }
                        hsh.rich_dirty = true;
                        hsh.bump_display_style_revision();
                    }
                    if h_si != target_idx {
                        touched_sheets.push(h_si);
                    }
                }
            }
        }

        let new_focus = if !redo && matches!(self.helper, CascadeHelperUndo::AppendedSheet { .. }) {
            let live_target = wb
                .sheets
                .iter()
                .position(|s| s.identity == self.target_sheet_id)
                .unwrap_or(0)
                .min(wb.sheets.len().saturating_sub(1));
            // 停在规则所在位置，不要跳到 A1。
            let (row, col) = self
                .dv_after
                .iter()
                .find(|d| !self.dv_before.contains(d))
                .and_then(|d| d.ranges.first())
                .map_or((0, 0), |&(r1, c1, _, _)| (r1, c1));
            Some((live_target, row, col))
        } else {
            None
        };

        let revision_deltas = match (&self.helper, resolved_helper_si) {
            (CascadeHelperUndo::AreaCells { sheet, deltas, .. }, Some(h_si)) if h_si != *sheet => {
                let remapped: Vec<CellDelta> = deltas
                    .iter()
                    .map(|d| {
                        let mut c = d.clone();
                        c.sheet = h_si;
                        c
                    })
                    .collect();
                Arc::new(remapped)
            }
            (CascadeHelperUndo::AreaCells { deltas, .. }, _) => Arc::clone(deltas),
            (CascadeHelperUndo::AppendedSheet { .. }, _) => Arc::default(),
        };

        wb.dirty = true;
        Ok(TxEffects {
            recalc: RecalcScope::Full,
            invalidate_deps: true,
            invalidate_render_caches: true,
            coord_changed,
            structural,
            detached_sources: false,
            revision_deltas,
            touched_sheets,
            new_focus,
            external_ref_changes: Vec::new(),
        })
    }
}

// ============================================================================
// Smart Parent-Change Detection (O(1) per cascade rule, transitive L1->L2->L3)
// ============================================================================

fn collect_same_sheet_refs(
    node: &crate::formula::Node,
    sheet_name: &str,
    out: &mut Vec<crate::formula::RefExpr>,
) {
    use crate::formula::Node;
    match node {
        Node::Ref(re) => {
            if re.book.is_none()
                && re.sheet2.is_none()
                && re
                    .sheet
                    .as_deref()
                    .is_none_or(|s| s.eq_ignore_ascii_case(sheet_name))
            {
                out.push(re.clone());
            }
        }
        Node::Unary(_, inner) | Node::Percent(inner) | Node::Implicit(inner) => {
            collect_same_sheet_refs(inner, sheet_name, out);
        }
        Node::Binary(_, a, b) | Node::DynRange(a, b) | Node::Intersect(a, b) => {
            collect_same_sheet_refs(a, sheet_name, out);
            collect_same_sheet_refs(b, sheet_name, out);
        }
        Node::Func(_, args) | Node::Union(args) => {
            for arg in args {
                collect_same_sheet_refs(arg, sheet_name, out);
            }
        }
        _ => {}
    }
}

/// Extract same-sheet scalar cell references referenced by a DV formula evaluated at `(r, c)`.
pub fn dv_same_sheet_parent_cells(
    wb: &Workbook,
    si: usize,
    dv: &DataValidation,
    r: u32,
    c: u32,
) -> Vec<(u32, u32)> {
    let Some(sh) = wb.sheets.get(si) else {
        return Vec::new();
    };
    let expr = dv.f1.trim().trim_start_matches('=').trim();
    if expr.is_empty() || crate::dv::inline_list_literal(&dv.f1).is_some() {
        return Vec::new();
    }
    let (ar, ac) = crate::dv::range_anchor(dv, r, c);
    let shifted = crate::cf::shift_formula(expr, r.saturating_sub(ar), c.saturating_sub(ac));
    let Ok(ast) = crate::formula::parse(&shifted) else {
        return Vec::new();
    };
    let mut refs = Vec::new();
    collect_same_sheet_refs(&ast, &sh.name, &mut refs);
    let mut coords = Vec::new();
    for re in refs {
        if re.row >= 0 && re.col >= 0 {
            let p = (re.row as u32, re.col as u32);
            if p != (r, c) && !coords.contains(&p) {
                coords.push(p);
            }
        }
    }
    coords
}

/// Returns `true` when `(pr, pc)` is referenced as an upstream parent cell by any dynamic/cascade
/// list validation rule on sheet `si` (including rules where `cascade_clear` is unchecked).
pub fn is_cascade_parent_cell(wb: &Workbook, si: usize, pr: u32, pc: u32) -> bool {
    let Some(sh) = wb.sheets.get(si) else {
        return false;
    };
    for dv in &sh.dv {
        if dv.kind != DvKind::List || dv.ranges.is_empty() {
            continue;
        }
        let expr = dv.f1.trim().trim_start_matches('=').trim();
        if expr.is_empty()
            || crate::dv::inline_list_literal(&dv.f1).is_some()
            // 向导生成的来源公式都引用 `_LD<n>_` 名称；用户自己写的 INDIRECT 规则不改变录入方式。
            || (!dv.cascade_clear && !expr.contains("_LD"))
        {
            continue;
        }
        let Ok(ast) = crate::formula::parse(expr) else {
            continue;
        };
        let mut refs = Vec::new();
        collect_same_sheet_refs(&ast, &sh.name, &mut refs);
        if refs.is_empty() {
            continue;
        }
        for &(r1, c1, r2, c2) in &dv.ranges {
            let ar = r1 as i64;
            let ac = c1 as i64;
            for re in &refs {
                let row_hits = if re.row_abs {
                    re.row == pr as i64
                } else {
                    let cr = pr as i64 - (re.row - ar);
                    cr >= r1 as i64 && cr <= r2 as i64
                };
                if !row_hits {
                    continue;
                }
                let col_hits = if re.col_abs {
                    re.col == pc as i64
                } else {
                    let cc = pc as i64 - (re.col - ac);
                    cc >= c1 as i64 && cc <= c2 as i64
                };
                if col_hits {
                    return true;
                }
            }
        }
    }
    false
}

/// Returns `true` when `dv` is a dynamic/cascade list whose parent cell(s) on the same sheet
/// are currently blank, so the UI can show a helpful prompt ("请先选择上级下拉选项").
pub fn is_cascade_blank_parent(
    wb: &Workbook,
    si: usize,
    dv: &DataValidation,
    r: u32,
    c: u32,
) -> bool {
    if dv.kind != DvKind::List {
        return false;
    }
    let parents = dv_same_sheet_parent_cells(wb, si, dv, r, c);
    if parents.is_empty() {
        return false;
    }
    let sh = &wb.sheets[si];
    parents
        .iter()
        .any(|&(pr, pc)| sh.value(pr, pc).is_empty())
}

/// Compute the effective scalar value of `cell` before committing it so formula edits
/// (whose `cell.value` is still `Value::Empty` pre-recalc) never falsely wipe valid cascade children.
/// Returns `None` conservatively if a formula cannot be evaluated cleanly to a non-error scalar.
pub fn preview_cell_value_for_cascade(
    wb: &Workbook,
    si: usize,
    r: u32,
    c: u32,
    cell: &Cell,
) -> Option<Value> {
    let Some(ref raw_formula) = cell.formula else {
        return Some(cell.value.clone());
    };
    let expr = raw_formula.trim().trim_start_matches('=');
    let node = crate::formula::parse(expr).ok()?;
    let mut calc = if wb.calc_pending {
        crate::formula::Calc::new(wb)
    } else {
        crate::formula::Calc::new_cached(wb)
    };
    use crate::formula::FValue;
    match calc.eval_node_at(&node, si, (r, c)) {
        FValue::Empty => Some(Value::Empty),
        FValue::Number(n) => Some(Value::Number(n)),
        FValue::Text(t) => Some(Value::Text(t)),
        FValue::Bool(b) => Some(Value::Bool(b)),
        FValue::Array(a) => match a.data.first() {
            Some(FValue::Empty) => Some(Value::Empty),
            Some(FValue::Number(n)) => Some(Value::Number(*n)),
            Some(FValue::Text(t)) => Some(Value::Text(t.clone())),
            Some(FValue::Bool(b)) => Some(Value::Bool(*b)),
            _ => None,
        },
        FValue::Error(_) | FValue::Lambda(_) => None,
    }
}

/// Given proposed cell value changes `(r, c, new_value)` on sheet `si`, return all downstream
/// cells covered by `cascade_clear` rules whose existing non-empty values become invalid
/// (propagating transitively L1 -> L2 -> L3).
///
/// Runs in O(1) when sheet has no `cascade_clear` rules, and O(rules) per changed parent
/// without scanning large validation ranges.
pub fn find_stale_cascade_children(
    wb: &Workbook,
    si: usize,
    proposed_edits: &[(u32, u32, Value)],
) -> Vec<(u32, u32)> {
    if proposed_edits.is_empty() {
        return Vec::new();
    }
    CascadePreview::new(wb, si, ParentChanges::Values(proposed_edits))
        .map(|p| p.plan(|_, _| true).0)
        .unwrap_or_default()
}

// Count retained list text and slots during preview, then the logical
// helper-sheet expansion before allocating any writable copies.
fn cascade_option_bytes(used: usize, count: usize, size: usize, text: usize) -> Result<usize, String> {
    let limit = crate::capacity::REPORT_LAYOUT_BYTES;
    #[cfg(test)]
    let limit = crate::capacity::expansion_cost::limit("cascade.options", limit);
    crate::capacity::checked_total(used, count, size, limit)
        .and_then(|n| crate::capacity::checked_total(n, 1, text, limit))
        .ok_or_else(|| "三级选项超过 128 MiB 布局预算，请减少选项或父项数量".into())
}

#[derive(Clone, Copy)]
pub enum ParentChanges<'a> {
    Values(&'a [(u32, u32, Value)]),
    Clear(&'a [crate::transfer::Rect]),
}

/// Own the proposed state, so callers can check each indirect write with the
/// same live access checks used at commit. No snapshot without applicable rules.
pub struct CascadePreview<'a> {
    changes: ParentChanges<'a>,
    preview: Workbook,
    sheet: usize,
}

impl<'a> CascadePreview<'a> {
    pub fn new(wb: &Workbook, si: usize, changes: ParentChanges<'a>) -> Option<Self> {
        let sh = wb.sheets.get(si)?;
        if !sh
            .dv
            .iter()
            .any(|d| d.cascade_clear && d.kind == DvKind::List)
        {
            return None;
        }
        match changes {
            ParentChanges::Values([]) | ParentChanges::Clear([]) => return None,
            ParentChanges::Values([(r, c, _)]) if !is_cascade_parent_cell(wb, si, *r, *c) => {
                return None;
            }
            _ => {}
        }
        Some(Self {
            changes,
            preview: wb.clone_for_validation_with_pivots(si, true, true),
            sheet: si,
        })
    }

    pub fn plan(self, mut admit: impl FnMut(u32, u32) -> bool) -> (Vec<(u32, u32)>, usize) {
        let si = self.sheet;
        let changes = self.changes;
        let mut preview = self.preview;
        let original = preview.sheet(si).validation_snapshot(true);
        let sh = &original;

        // Pre-parse each `cascade_clear` rule's anchor AST once so parent -> child mapping is O(1).
        struct RuleRefPattern<'rule> {
            dv: &'rule DataValidation,
            refs: Vec<crate::formula::RefExpr>,
        }

        let mut patterns = Vec::new();
        for dv in &sh.dv {
            if !dv.cascade_clear || dv.kind != DvKind::List || dv.ranges.is_empty() {
                continue;
            }
            let expr = dv.f1.trim().trim_start_matches('=').trim();
            let Ok(ast) = crate::formula::parse(expr) else {
                continue;
            };
            let mut refs = Vec::new();
            collect_same_sheet_refs(&ast, &sh.name, &mut refs);
            if !refs.is_empty() {
                patterns.push(RuleRefPattern { dv, refs });
            }
        }
        if patterns.is_empty() {
            return (Vec::new(), 0);
        }

        let mut direct_edited = HashSet::new();
        let mut frontier: Box<dyn Iterator<Item = (u32, u32)> + '_> = match changes {
            ParentChanges::Values(edits) => {
                for &(r, c, ref value) in edits {
                    direct_edited.insert((r, c));
                    preview.sheet_mut(si).set(
                        r,
                        c,
                        Cell {
                            value: value.clone(),
                            formula: None,
                        },
                    );
                }
                Box::new(edits.iter().map(|&(r, c, _)| (r, c)))
            }
            ParentChanges::Clear(rects) => {
                // Snapshot only. Clear the complete physical input set before any
                // list or dependent formula reads it. Do not cap the first layer.
                preview.sheet_mut(si).clear_inputs_in_rects(rects);
                Box::new(
                    rects
                        .iter()
                        .flat_map(|&rect| sh.iter_rect_views(rect))
                        .filter(|(p, _)| !sh.spilled.contains(p))
                        .map(|(p, _)| (p.row, p.col)),
                )
            }
        };
        let mut stale = BTreeSet::new();
        let mut denied = HashSet::new();
        for _depth in 0..8 {
            let mut next_frontier = BTreeSet::new();
            for (pr, pc) in frontier.by_ref() {
                for pat in &patterns {
                    for &(r1, c1, r2, c2) in &pat.dv.ranges {
                        let ar = r1 as i64;
                        let ac = c1 as i64;
                        for re in &pat.refs {
                            let cand_rows: Option<(u32, u32)> = if re.row_abs {
                                if re.row == pr as i64 {
                                    Some((r1, r2))
                                } else {
                                    None
                                }
                            } else {
                                let dr = re.row - ar;
                                let cr = pr as i64 - dr;
                                if cr >= r1 as i64 && cr <= r2 as i64 {
                                    Some((cr as u32, cr as u32))
                                } else {
                                    None
                                }
                            };
                            let Some((cr_lo, cr_hi)) = cand_rows else {
                                continue;
                            };
                            let cand_cols: Option<(u32, u32)> = if re.col_abs {
                                if re.col == pc as i64 {
                                    Some((c1, c2))
                                } else {
                                    None
                                }
                            } else {
                                let dc = re.col - ac;
                                let cc = pc as i64 - dc;
                                if cc >= c1 as i64 && cc <= c2 as i64 {
                                    Some((cc as u32, cc as u32))
                                } else {
                                    None
                                }
                            };
                            let Some((cc_lo, cc_hi)) = cand_cols else {
                                continue;
                            };

                            // Cap absolute broadcast fan-out safely, scanning only occupied cells sparsely.
                            let rect = (cr_lo, cc_lo, cr_hi, cc_hi);
                            for (pos, view) in sh.iter_rect_views(rect) {
                                let coord = (pos.row, pos.col);
                                if direct_edited.contains(&coord)
                                    || stale.contains(&coord)
                                    || denied.contains(&coord)
                                    || sh.spilled.contains(&pos)
                                    || preview.sheet(si).get_view(pos.row, pos.col).is_none()
                                {
                                    continue;
                                }
                                let pwb = &mut preview;
                                // A changed formula cache may itself drive a later list.
                                // Never clear a formula on the strength of an old cache.
                                let mut changed_result = false;
                                let cur_val = if view.has_formula() {
                                    let result =
                                        crate::formula::eval_cell(pwb, si, pos.row, pos.col);
                                    use crate::formula::FValue;
                                    let value = match result {
                                        FValue::Number(_) | FValue::Text(_) | FValue::Bool(_) => {
                                            crate::formula::from_fvalue(&result)
                                        }
                                        _ => continue, // defer non-scalar or uncertain projections
                                    };
                                    if pwb.sheet(si).value(pos.row, pos.col) != value {
                                        pwb.sheet_mut(si).set_formula_cache(
                                            pos.row,
                                            pos.col,
                                            value.clone(),
                                        );
                                        changed_result = true;
                                    }
                                    std::borrow::Cow::Owned(value)
                                } else {
                                    view.value()
                                };
                                if cur_val.is_empty() {
                                    continue;
                                }
                                let still_valid = crate::dv::validate_wb(
                                    pwb,
                                    si,
                                    pat.dv,
                                    cur_val.as_ref(),
                                    coord.0,
                                    coord.1,
                                    |_, _, _| crate::formula::FValue::Bool(false),
                                );
                                if !still_valid && admit(pos.row, pos.col) {
                                    stale.insert(coord);
                                    pwb.sheet_mut(si).set(pos.row, pos.col, Cell::default());
                                    next_frontier.insert(coord);
                                } else {
                                    if !still_valid {
                                        denied.insert(coord);
                                    }
                                    if changed_result {
                                        next_frontier.insert(coord);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if next_frontier.is_empty() {
                break;
            }
            frontier = Box::new(next_frontier.into_iter());
        }

        (stale.into_iter().collect(), denied.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put_text(sh: &mut Sheet, r: u32, c: u32, s: &str) {
        sh.set(
            r,
            c,
            Cell {
                value: Value::Text(s.into()),
                formula: None,
            },
        );
    }

    fn detail_workbook() -> Workbook {
        let mut wb = Workbook::new_blank();
        let sh = &mut wb.sheets[0];
        let rows = [
            ("省", "市", "区"),
            ("广东省", "广州市", "天河区"),
            ("广东省", "广州市", "越秀区"),
            ("广东省", "深圳市", "南山区"),
            ("北京市", "朝阳区", "望京"),
            ("辽宁省", "朝阳区", "双塔区"),
        ];
        for (r, (a, b, c)) in rows.iter().enumerate() {
            put_text(sh, r as u32, 0, a);
            put_text(sh, r as u32, 1, b);
            put_text(sh, r as u32, 2, c);
        }
        wb
    }

    #[test]
    fn detail_layout_3level_shared_child_name_disambiguates_and_evaluates_via_indirect() {
        let mut wb = detail_workbook();
        let tree = build_tree_from_detail(
            &wb,
            &DetailSourceSpec {
                sheet: 0,
                rect: (0, 0, 5, 2),
                has_header: true,
                col_l1: 0,
                col_l2: 1,
                col_l3: Some(2),
            },
        )
        .unwrap();
        assert_eq!(tree.levels, 3);
        assert_eq!(tree.level1_count(), 3);
        assert_eq!(tree.level2_count(), 4);
        assert_eq!(tree.level3_count(), 5);

        let opts = CascadeApplyOptions {
            target_sheet: 0,
            range_l1: (1, 4, 10, 4), // E2:E11
            range_l2: (1, 5, 10, 5), // F2:F11
            range_l3: Some((1, 6, 10, 6)), // G2:G11
            helper: CascadeHelperPlacement::NewHiddenSheet {
                name: "联动数据".into(),
            },
            cascade_clear: true,
            pill_style: true,
            allow_blank: true,
            show_dropdown: true,
        };
        let (intent, preview) = plan_cascade_validation(&wb, &tree, &opts).unwrap();
        assert!(!preview.uses_index_match_l2);
        assert!(!preview.uses_index_match_l3);
        assert_eq!(preview.level1_formula, "=_LD1_L1");
        assert_eq!(preview.level2_formula, "=INDIRECT(\"_LD1_2_\"&E2)");
        assert_eq!(
            preview.level3_formula.as_deref(),
            Some("=INDIRECT(\"_LD1_3_\"&E2&\"_\"&F2)")
        );

        let (delta, _) = intent.apply(&mut wb).unwrap();
        assert_eq!(wb.sheets.len(), 2);
        assert!(wb.sheets[1].hidden);

        // Verify Level 1 list
        let dv1 = crate::dv::find(&wb.sheets[0].dv, 1, 4).unwrap().clone();
        assert_eq!(
            crate::dv::list_items_wb(&wb, 0, &dv1, 1, 4).as_deref(),
            Some(&["广东省".to_string(), "北京市".to_string(), "辽宁省".to_string()][..])
        );

        // Select 北京市 + 朝阳区 on row 2 -> Level 3 must resolve to ["望京"] (NOT 双塔区!)
        put_text(&mut wb.sheets[0], 1, 4, "北京市");
        let dv2 = crate::dv::find(&wb.sheets[0].dv, 1, 5).unwrap().clone();
        assert_eq!(
            crate::dv::list_items_wb(&wb, 0, &dv2, 1, 5).as_deref(),
            Some(&["朝阳区".to_string()][..])
        );
        put_text(&mut wb.sheets[0], 1, 5, "朝阳区");
        let dv3 = crate::dv::find(&wb.sheets[0].dv, 1, 6).unwrap().clone();
        assert_eq!(
            crate::dv::list_items_wb(&wb, 0, &dv3, 1, 6).as_deref(),
            Some(&["望京".to_string()][..])
        );

        // Select 辽宁省 + 朝阳区 on row 3 -> Level 3 resolves to ["双塔区"]!
        put_text(&mut wb.sheets[0], 2, 4, "辽宁省");
        put_text(&mut wb.sheets[0], 2, 5, "朝阳区");
        assert_eq!(
            crate::dv::list_items_wb(&wb, 0, &dv3, 2, 6).as_deref(),
            Some(&["双塔区".to_string()][..])
        );

        // Parent change on row 2: 北京市 -> 广东省 must mark BOTH F2 ("朝阳区") and G2 ("望京") stale!
        put_text(&mut wb.sheets[0], 1, 6, "望京");
        let stale = find_stale_cascade_children(&wb, 0, &[(1, 4, Value::Text("广东省".into()))]);
        assert_eq!(stale, vec![(1, 5), (1, 6)]);

        // Single-step Undo restores original sheet count, names, and DVs!
        delta.replay(&mut wb, false).unwrap();
        assert_eq!(wb.sheets.len(), 1);
        assert!(wb.names.is_empty());
        assert!(wb.sheets[0].dv.is_empty());

        // Single-step Redo restores helper sheet, names, and DVs!
        delta.replay(&mut wb, true).unwrap();
        assert_eq!(wb.sheets.len(), 2);
        assert!(!wb.names.is_empty());
        assert_eq!(wb.sheets[0].dv.len(), 3);
    }

    #[test]
    fn digit_leading_symbols_and_collision_names_resolve_losslessly() {
        let mut wb = Workbook::new_blank();
        let sh = &mut wb.sheets[0];
        // Includes digit-leading ("2026年"), cell-ref-like ("A1"), spaces/hyphens ("A-B" vs "A B" collision!)
        let rows = [
            ("2026年", "Q1"),
            ("A1", "条目1"),
            ("A-B", "横杠子项"),
            ("A B", "空格子项"),
        ];
        for (r, (p, c)) in rows.iter().enumerate() {
            put_text(sh, r as u32, 0, p);
            put_text(sh, r as u32, 1, c);
        }
        let tree = build_tree_from_detail(
            &wb,
            &DetailSourceSpec {
                sheet: 0,
                rect: (0, 0, 3, 1),
                has_header: false,
                col_l1: 0,
                col_l2: 1,
                col_l3: None,
            },
        )
        .unwrap();
        let opts = CascadeApplyOptions {
            target_sheet: 0,
            range_l1: (0, 3, 5, 3),
            range_l2: (0, 4, 5, 4),
            range_l3: None,
            helper: CascadeHelperPlacement::NewVisibleSheet {
                name: "辅助列表".into(),
            },
            cascade_clear: true,
            pill_style: false,
            allow_blank: true,
            show_dropdown: true,
        };
        let (intent, preview) = plan_cascade_validation(&wb, &tree, &opts).unwrap();
        // Because "A-B" and "A B" would collide if both replaced with "_", fallback INDEX/MATCH activates!
        assert!(preview.uses_index_match_l2);
        assert!(intent.names_to_add.iter().all(|(n, _, _)| is_valid_excel_defined_name(n)));

        let (_delta, _) = intent.apply(&mut wb).unwrap();
        let dv2 = crate::dv::find(&wb.sheets[0].dv, 0, 4).unwrap().clone();

        for (parent, expected) in [
            ("2026年", "Q1"),
            ("A1", "条目1"),
            ("A-B", "横杠子项"),
            ("A B", "空格子项"),
        ] {
            put_text(&mut wb.sheets[0], 0, 3, parent);
            assert_eq!(
                crate::dv::list_items_wb(&wb, 0, &dv2, 0, 4).as_deref(),
                Some(&[expected.to_string()][..]),
                "failed for parent={parent}"
            );
        }
    }

    #[test]
    fn grouped_columns_layout_and_existing_area_helper_undo_cleanly() {
        let mut wb = Workbook::new_blank();
        let sh = &mut wb.sheets[0];
        // Row 0 headers: 华东 | 华北
        put_text(sh, 0, 0, "华东");
        put_text(sh, 1, 0, "上海");
        put_text(sh, 2, 0, "杭州");
        put_text(sh, 3, 0, "上海"); // duplicate should be deduped
        put_text(sh, 0, 1, "华北");
        put_text(sh, 1, 1, "北京");
        put_text(sh, 2, 1, "天津");

        let tree = build_tree_from_grouped(
            &wb,
            &GroupedSourceSpec {
                sheet: 0,
                rect_l12: (0, 0, 3, 1),
                rect_l23: None,
            },
        )
        .unwrap();
        assert_eq!(tree.level1_count(), 2);
        assert_eq!(tree.nodes[0].children.len(), 2);

        let opts = CascadeApplyOptions {
            target_sheet: 0,
            range_l1: (1, 3, 10, 3),
            range_l2: (1, 4, 10, 4),
            range_l3: None,
            helper: CascadeHelperPlacement::ExistingArea {
                sheet: 0,
                start_row: 0,
                start_col: 10,
                allow_overwrite: false,
            },
            cascade_clear: true,
            pill_style: false,
            allow_blank: true,
            show_dropdown: true,
        };

        // Guard checks: merge interior & dynamic spill tail inside helper area must be blocked!
        wb.sheets[0].merges.push((0, 9, 1, 10)); // (0, 10) is merge interior
        assert!(plan_cascade_validation(&wb, &tree, &opts).is_err());
        wb.sheets[0].merges.clear();
        wb.sheets[0].spilled.insert(crate::model::CellRef::new(1, 10));
        assert!(plan_cascade_validation(&wb, &tree, &opts).is_err());
        wb.sheets[0].spilled.clear();

        // Rich-text overwrite with allow_overwrite = true clears rich runs and restores them on Undo!
        put_text(&mut wb.sheets[0], 1, 10, "旧富文本");
        let mut run = crate::richtext::RichRun::plain("旧富文本");
        run.bold = true;
        let old_runs = vec![run];
        wb.sheets[0].rich.insert((1, 10), old_runs.clone());
        let opts_overwrite = CascadeApplyOptions {
            helper: CascadeHelperPlacement::ExistingArea {
                sheet: 0,
                start_row: 0,
                start_col: 10,
                allow_overwrite: true,
            },
            ..opts
        };
        let (intent, _) = plan_cascade_validation(&wb, &tree, &opts_overwrite).unwrap();
        let (delta, _) = intent.apply(&mut wb).unwrap();
        assert_eq!(wb.sheets.len(), 1);
        assert_eq!(wb.display_cell(0, 1, 10), "华东");
        assert!(
            !wb.sheets[0].rich.contains_key(&(1, 10)),
            "overwriting rich cell must clear stale rich runs"
        );

        delta.replay(&mut wb, false).unwrap();
        assert_eq!(wb.display_cell(0, 1, 10), "旧富文本");
        assert_eq!(
            wb.sheets[0].rich.get(&(1, 10)),
            Some(&old_runs),
            "Undo must restore overwritten rich runs"
        );
        assert!(wb.names.is_empty());
        assert!(wb.sheets[0].dv.is_empty());

        delta.replay(&mut wb, true).unwrap();
        assert!(!wb.sheets[0].rich.contains_key(&(1, 10)));
        assert_eq!(wb.display_cell(0, 1, 10), "华东");
    }

    #[test]
    fn cascade_wildcard_numeric_boolean_and_no_tilde_delimiter_work_in_index_match() {
        // 1) `pick_absent_delimiter` must never choose `'~'`, `'*'`, or `'?'` even when |, §, ¶ are present.
        let delim = pick_absent_delimiter(["a|b", "c§d", "e¶f"].into_iter());
        assert!(!matches!(delim, '~' | '*' | '?'), "got wildcard delimiter {delim:?}");

        // 2) Wildcard labels ("1~3月", "AXB", "A*B", "X?Y"), numeric ("2026"), and boolean ("TRUE")
        //    under the INDEX/MATCH fallback path (forced by "A-B" vs "A B" collision).
        let mut wb = Workbook::new_blank();
        let rows = [
            ("AXB", "普通AXB", "明细1"),
            ("A*B", "星号子项", "星号三级"),
            ("1~3月", "波浪子项", "波浪三级"),
            ("X?Y", "问号子项", "问号三级"),
            ("2026", "数字子项", "数字三级"),
            ("TRUE", "布尔子项", "布尔三级"),
            ("A-B", "横杠子项", "横杠三级"),
            ("A B", "空格子项", "空格三级"),
        ];
        for (r, (a, b, c)) in rows.iter().enumerate() {
            put_text(&mut wb.sheets[0], r as u32, 0, a);
            put_text(&mut wb.sheets[0], r as u32, 1, b);
            put_text(&mut wb.sheets[0], r as u32, 2, c);
        }
        let tree = build_tree_from_detail(
            &wb,
            &DetailSourceSpec {
                sheet: 0,
                rect: (0, 0, (rows.len() - 1) as u32, 2),
                has_header: false,
                col_l1: 0,
                col_l2: 1,
                col_l3: Some(2),
            },
        )
        .unwrap();
        let opts = CascadeApplyOptions {
            target_sheet: 0,
            range_l1: (0, 4, 5, 4),
            range_l2: (0, 5, 5, 5),
            range_l3: Some((0, 6, 5, 6)),
            helper: CascadeHelperPlacement::NewHiddenSheet {
                name: "通配符联动".into(),
            },
            cascade_clear: true,
            pill_style: false,
            allow_blank: true,
            show_dropdown: true,
        };
        let (intent, preview) = plan_cascade_validation(&wb, &tree, &opts).unwrap();
        assert!(preview.uses_index_match_l2);
        assert!(preview.uses_index_match_l3);
        intent.apply(&mut wb).unwrap();

        let dv2 = crate::dv::find(&wb.sheets[0].dv, 0, 5).unwrap().clone();
        let dv3 = crate::dv::find(&wb.sheets[0].dv, 0, 6).unwrap().clone();

        for (p1, p2, p3) in [
            ("A*B", "星号子项", "星号三级"),
            ("1~3月", "波浪子项", "波浪三级"),
            ("X?Y", "问号子项", "问号三级"),
        ] {
            put_text(&mut wb.sheets[0], 0, 4, p1);
            assert_eq!(
                crate::dv::list_items_wb(&wb, 0, &dv2, 0, 5).as_deref(),
                Some(&[p2.to_string()][..]),
                "L2 mismatch for wildcard parent {p1:?}"
            );
            put_text(&mut wb.sheets[0], 0, 5, p2);
            assert_eq!(
                crate::dv::list_items_wb(&wb, 0, &dv3, 0, 6).as_deref(),
                Some(&[p3.to_string()][..]),
                "L3 mismatch for wildcard parent {p1:?}/{p2:?}"
            );
        }

        // Literal "*" typed into L1 must NOT spuriously match "AXB" via wildcard expansion!
        put_text(&mut wb.sheets[0], 0, 4, "*");
        assert_eq!(
            crate::dv::list_items_wb(&wb, 0, &dv2, 0, 5).unwrap_or_default(),
            Vec::<String>::new(),
            "raw wildcard '*' must not match non-literal keys"
        );

        // Numeric scalar 2026 and Boolean scalar TRUE in L1 must coerce via `&""` and match!
        wb.sheets[0].set(
            0,
            4,
            Cell {
                value: Value::Number(2026.0),
                formula: None,
            },
        );
        assert_eq!(
            crate::dv::list_items_wb(&wb, 0, &dv2, 0, 5).as_deref(),
            Some(&["数字子项".to_string()][..])
        );
        wb.sheets[0].set(
            0,
            4,
            Cell {
                value: Value::Bool(true),
                formula: None,
            },
        );
        assert_eq!(
            crate::dv::list_items_wb(&wb, 0, &dv2, 0, 5).as_deref(),
            Some(&["布尔子项".to_string()][..])
        );
    }

    #[test]
    fn build_tree_from_grouped_empty_l3_below_used_bounds_returns_err_without_underflow() {
        let mut wb = Workbook::new_blank();
        put_text(&mut wb.sheets[0], 0, 0, "华东");
        put_text(&mut wb.sheets[0], 1, 0, "上海");
        // Sheet used_bounds ends at row 1; rect_l23 starts at row 10 (> used_bounds.2) -> eff_a2 < a1!
        let err = build_tree_from_grouped(
            &wb,
            &GroupedSourceSpec {
                sheet: 0,
                rect_l12: (0, 0, 1, 0),
                rect_l23: Some((0, (10, 4, 20, 6))),
            },
        )
        .expect_err("empty L3 region below used_bounds must return clean error without underflow");
        assert!(
            err.contains("三级分组区域没有子项数据"),
            "unexpected error message: {err}"
        );
    }

    #[test]
    fn plan_cascade_validation_rejects_empty_cached_formula_and_unrefreshed_pivot_rect() {
        let mut wb = detail_workbook();
        let tree = build_tree_from_detail(
            &wb,
            &DetailSourceSpec {
                sheet: 0,
                rect: (0, 0, 5, 1),
                has_header: true,
                col_l1: 0,
                col_l2: 1,
                col_l3: None,
            },
        )
        .unwrap();
        let opts = CascadeApplyOptions {
            target_sheet: 0,
            range_l1: (1, 4, 5, 4),
            range_l2: (1, 5, 5, 5),
            range_l3: None,
            helper: CascadeHelperPlacement::ExistingArea {
                sheet: 0,
                start_row: 2,
                start_col: 10,
                allow_overwrite: false,
            },
            cascade_clear: true,
            pill_style: false,
            allow_blank: true,
            show_dropdown: true,
        };

        // 1) Formula cell with Value::Empty cache (e.g. manual calc mode) must NOT be treated as empty!
        wb.sheets[0].set(
            2,
            10,
            Cell {
                value: Value::Empty,
                formula: Some("=1+1".into()),
            },
        );
        assert!(
            plan_cascade_validation(&wb, &tree, &opts).is_err(),
            "allow_overwrite=false must reject helper area containing formula with empty cache"
        );
        wb.sheets[0].set(2, 10, Cell::default());

        // 2) Unrefreshed PivotTableModel whose `rect` overlaps helper area while `last_meta` is default
        //    must be rejected by BOTH `plan_cascade_validation` AND `CascadeValidationIntent::preflight`.
        let (intent_before_pivot, _) = plan_cascade_validation(&wb, &tree, &opts).unwrap();
        let pivot = crate::pivot_engine::PivotTableModel {
            id: 1,
            name: "Pivot1".into(),
            source_sheet: "Sheet1".into(),
            source_sheet_id: Some(wb.sheets[0].identity),
            target_sheet: 0,
            anchor: (2, 10),
            rect: (2, 10, 6, 12),
            spec: crate::pivot_multi::PivotSpec2 {
                source: (0, 0, 5, 1),
                rows: Vec::new(),
                cols: Vec::new(),
                values: Vec::new(),
                filters: Vec::new(),
                layout: Default::default(),
            },
            options: Default::default(),
            last_source_rev: 0,
            imported_part: None,
            imported_cache: None,
            source_name: None,
            modified: false,
            preserved_formats_xml: None,
            preserved_cf_xml: None,
            preserved_chart_formats_xml: None,
            last_meta: Default::default(),
        };
        wb.pivots.push(pivot);
        assert!(
            plan_cascade_validation(&wb, &tree, &opts).is_err(),
            "plan_cascade_validation must block overlap with unrefreshed pivot rect"
        );
        assert_eq!(
            intent_before_pivot.preflight(&wb),
            Err(TxError::WriteBlocked),
            "preflight must block overlap with unrefreshed pivot rect"
        );

        // Meanwhile an area at (0, 20) outside pivot rect (2,10,6,12) must NOT be falsely blocked by
        // default `last_meta.rect == (0,0,0,0)`!
        let opts_far = CascadeApplyOptions {
            helper: CascadeHelperPlacement::ExistingArea {
                sheet: 0,
                start_row: 0,
                start_col: 0,
                allow_overwrite: true,
            },
            ..opts
        };
        assert!(
            plan_cascade_validation(&wb, &tree, &opts_far).is_ok(),
            "unrefreshed pivot at (2,10,6,12) must not falsely block unrelated (0,0)"
        );
    }

    #[test]
    fn cascade_validation_undo_after_sheet_reorder_enforces_protection_and_returns_new_focus() {
        let mut wb = detail_workbook();
        let target_id = wb.sheets[0].identity;
        let tree = build_tree_from_detail(
            &wb,
            &DetailSourceSpec {
                sheet: 0,
                rect: (0, 0, 5, 1),
                has_header: true,
                col_l1: 0,
                col_l2: 1,
                col_l3: None,
            },
        )
        .unwrap();
        let opts = CascadeApplyOptions {
            target_sheet: 0,
            range_l1: (1, 4, 5, 4),
            range_l2: (1, 5, 5, 5),
            range_l3: None,
            helper: CascadeHelperPlacement::NewVisibleSheet {
                name: "联动辅表".into(),
            },
            cascade_clear: true,
            pill_style: false,
            allow_blank: true,
            show_dropdown: true,
        };
        let (intent, _) = plan_cascade_validation(&wb, &tree, &opts).unwrap();
        let mut undo = crate::undo::UndoStack::new();
        let commit = crate::tx::WorkbookTx::execute(
            &mut wb,
            crate::tx::TxIntent::CascadeValidation(Box::new(intent)),
            (0, 1, 4),
        )
        .unwrap();
        let applied_delta = match &commit.delta {
            crate::tx::TxDelta::CascadeValidation(d) => (**d).clone(),
            other => panic!("expected CascadeValidation delta, got {other:?}"),
        };
        undo.push_tx(commit);
        assert_eq!(wb.sheets.len(), 2);

        // Reorder sheets by inserting a new sheet at index 0 -> original target sheet moves 0 -> 1!
        assert!(crate::sheet_ops::insert_sheet(
            &mut wb,
            0,
            Sheet::new("前置表")
        ));
        assert_eq!(wb.sheets[1].identity, target_id);

        // Protect moved target sheet (now at index 1): Undo MUST be blocked by both UndoStack and direct replay!
        wb.sheets[1].protection = Some(crate::protection::SheetProtection {
            sheet: true,
            ..Default::default()
        });
        assert!(
            undo.check_next_protection(&wb, false, |_, _| false).is_err(),
            "H18: check_protection must locate target sheet by identity after reorder"
        );
        assert!(
            undo.undo_workbook(&mut wb, |_, _, _, _| true).is_none(),
            "H18: undo_workbook must refuse to bypass moved protected sheet"
        );
        assert!(
            matches!(
                applied_delta.replay(&mut wb, false),
                Err(TxError::WriteBlocked)
            ),
            "H18: direct CascadeValidationDelta::replay must enforce target sheet protection"
        );
        assert_eq!(wb.sheets.len(), 3);
        assert!(!wb.sheets[1].dv.is_empty());

        // Unprotect sheet 1, lock workbook structure -> both UndoStack and direct replay must refuse!
        wb.sheets[1].protection = None;
        wb.protection = Some(crate::protection::WorkbookProtection {
            lock_structure: true,
            ..Default::default()
        });
        assert!(undo.check_next_protection(&wb, false, |_, _| false).is_err());
        assert!(
            matches!(
                applied_delta.replay(&mut wb, false),
                Err(TxError::WriteBlocked)
            ),
            "H18: direct CascadeValidationDelta::replay must enforce workbook lock_structure"
        );

        // Unlock workbook structure -> Undo succeeds and returns M9 `fx.new_focus` = (1, 1, 4)!
        wb.protection = None;
        let undone = undo
            .undo_workbook(&mut wb, |_, _, _, _| true)
            .expect("undo must succeed once unlocked");
        assert_eq!(
            undone.focus,
            (1, 1, 4),
            "M9: TxDelta::CascadeValidation undo must forward fx.new_focus for live target sheet"
        );
        assert_eq!(wb.sheets.len(), 2);
        assert!(wb.sheets[1].dv.is_empty());
        assert!(wb.names.is_empty());

        // Also verify AreaCells helper sheet protection after reordering helper sheet!
        let mut wb2 = detail_workbook();
        wb2.sheets.push(Sheet::new("辅助区表"));
        let helper_id = wb2.sheets[1].identity;
        let opts_area = CascadeApplyOptions {
            target_sheet: 0,
            range_l1: (1, 4, 5, 4),
            range_l2: (1, 5, 5, 5),
            range_l3: None,
            helper: CascadeHelperPlacement::ExistingArea {
                sheet: 1,
                start_row: 0,
                start_col: 0,
                allow_overwrite: true,
            },
            cascade_clear: true,
            pill_style: false,
            allow_blank: true,
            show_dropdown: true,
        };
        let (intent2, _) = plan_cascade_validation(&wb2, &tree, &opts_area).unwrap();
        let mut undo2 = crate::undo::UndoStack::new();
        let commit2 = crate::tx::WorkbookTx::execute(
            &mut wb2,
            crate::tx::TxIntent::CascadeValidation(Box::new(intent2)),
            (0, 1, 4),
        )
        .unwrap();
        let delta2_clone = match &commit2.delta {
            crate::tx::TxDelta::CascadeValidation(d) => (**d).clone(),
            other => panic!("expected CascadeValidation delta, got {other:?}"),
        };
        undo2.push_tx(commit2);
        // Move helper sheet from index 1 to index 2 by inserting a sheet at index 0.
        assert!(crate::sheet_ops::insert_sheet(&mut wb2, 0, Sheet::new("前置2")));
        assert_eq!(wb2.sheets[2].identity, helper_id);
        wb2.sheets[2].protection = Some(crate::protection::SheetProtection {
            sheet: true,
            ..Default::default()
        });
        assert!(
            undo2.check_next_protection(&wb2, false, |_, _| false).is_err(),
            "H18: moved protected helper sheet must block AreaCells undo"
        );
        assert!(
            matches!(
                delta2_clone.replay(&mut wb2, false),
                Err(TxError::WriteBlocked)
            ),
            "H18: direct replay must block moved protected helper sheet"
        );
    }
}
