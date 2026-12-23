//! Pure-Rust structured vision-table engine for CELLAN's Multimodal AI Image-to-Table tool.
//!
//! Responsibilities:
//! 1. Strict system/user prompt builders instructing vision-capable LLMs to emit structured
//!    table JSON (`title`, `headers`, `rows`, `merges`, `notes`).
//! 2. Resilient multi-stage response parser (`parse_vision_table`): strips `<think>...</think>`
//!    blocks and markdown code fences, parses structured JSON as primary, and falls back to
//!    Markdown pipe tables and TSV/CSV delimited grids.
//! 3. Editable preview model (`VisionTable`) supporting cell editing, row/column deletion with
//!    merge adjustment, and header row toggling.
//! 4. Smart value typing (numbers, grouped amounts, currency, percentages, ISO/CN dates) while
//!    strictly preserving leading-zero codes (`00123`), `>=16`-digit IDs/cards, and `=` strings
//!    as `Value::Text`.
//! 5. `Sheet`, detached `Workbook`, and `SheetPasteIntent` builders for atomic single-undo commits.

use crate::formula::functions::date_to_serial_in;
use crate::input_parse::parse_cell_input;
use crate::merges::{MergeRect, Merges};
use crate::model::{Cell, DateSystem, Sheet, Value, Workbook};
use crate::style::{CellStyle, StyleTable};
use crate::tx::{PasteCellWrite, PasteRichWrite, PasteStyleWrite, SheetPasteIntent};
use anyhow::{Result, bail, ensure};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;

/// Encodes raw image bytes to standard Base64 without line breaks.
#[must_use]
pub fn encode_base64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// Maximum rows accepted from a single multimodal table extraction response.
pub const MAX_VISION_ROWS: usize = 10_000;
/// Maximum columns accepted from a single multimodal table extraction response.
pub const MAX_VISION_COLS: usize = 256;
/// Maximum merged cell regions accepted per extracted table.
pub const MAX_VISION_MERGES: usize = 2_000;
/// Maximum characters per extracted cell (aligned with Excel's 32,767-char cell limit).
pub const MAX_VISION_CELL_CHARS: usize = 32_767;

const HEADER_FILL_RGB: [u8; 3] = [238, 244, 252];
const HEADER_BORDER_RGB: [u8; 3] = [196, 206, 220];
const BODY_BORDER_RGB: [u8; 3] = [220, 225, 232];

// ============================================================================
// Prompts
// ============================================================================

/// Builds the strict system prompt guiding a multimodal vision model to output
/// structured JSON matching [`parse_vision_table`].
#[must_use]
pub fn system_prompt(keep_merges: bool) -> String {
    let merge_rule = if keep_merges {
        "- 若图片表格存在跨行或跨列合并单元格，请在 \"merges\" 中用 0 基闭区间 {\"r1\":起始行,\"c1\":起始列,\"r2\":结束行,\"c2\":结束列} 描述；合并区域内除左上角 (r1,c1) 保留文字外，其余被合并格在 \"rows\" 中填空字符串 \"\"。"
    } else {
        "- 将 \"merges\" 设为 []，不要返回合并单元格；若原表存在跨列/跨行合并，请在 \"rows\" 中按平整网格输出对应文字。"
    };
    format!(
        "你是专业电子表格视觉识别引擎。请完整、精确地识别图片中的表格数据，并且**仅输出一个合法的 JSON 对象**（不要输出解释文字、不要省略行、不要用 \"...\" 代替内容）。\n\
         输出 JSON 结构严格如下：\n\
         {{\n\
           \"title\": \"表格标题（无则为空字符串）\",\n\
           \"headers\": 1,\n\
           \"rows\": [\n\
             [\"列1\", \"列2\", \"列3\"],\n\
             [\"示例\", \"1,234.56\", \"00123\"]\n\
           ],\n\
           \"merges\": [\n\
             {{\"r1\": 0, \"c1\": 0, \"r2\": 0, \"c2\": 2}}\n\
           ],\n\
           \"notes\": \"可选：识别不确定处说明（无则为空字符串）\"\n\
         }}\n\
         关键规则：\n\
         - \"rows\" 为二维字符串数组，每行列数保持一致，严格保留原表行列顺序与全部数据行。\n\
         - \"headers\" 为顶部表头行数（整数，无表头为 0，单行表头为 1，多级表头可为 2 等）。\n\
         {merge_rule}\n\
         - 原样保留前导零编号（如 \"00123\"）、长卡号/身份证号、货币符号（¥/$）、百分号和日期格式，全部作为 JSON 字符串输出。\n\
         - 若单元格为空，请输出空字符串 \"\"；单元格内多行文字用 \"\\n\" 连接。"
    )
}

/// Builds the user prompt sent alongside the attached image.
#[must_use]
pub fn user_prompt(user_hint: &str, keep_merges: bool) -> String {
    let mut prompt = String::from("请识别图片中的表格，并严格按照要求的 JSON 结构输出完整数据。");
    if !keep_merges {
        prompt.push_str("\n无需输出合并单元格信息（merges 置空）。");
    }
    let hint = user_hint.trim();
    if !hint.is_empty() {
        prompt.push_str("\n用户补充要求：");
        prompt.push_str(hint);
    }
    prompt
}

// ============================================================================
// Editable Structured Table Model
// ============================================================================

/// 0-indexed inclusive merged cell rectangle within a [`VisionTable`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct VisionMerge {
    pub r1: usize,
    pub c1: usize,
    pub r2: usize,
    pub c2: usize,
}

impl VisionMerge {
    #[must_use]
    pub const fn new(r1: usize, c1: usize, r2: usize, c2: usize) -> Self {
        Self { r1, c1, r2, c2 }
    }

    #[must_use]
    pub const fn contains(self, r: usize, c: usize) -> bool {
        r >= self.r1 && r <= self.r2 && c >= self.c1 && c <= self.c2
    }

    #[must_use]
    pub const fn overlaps(self, other: Self) -> bool {
        !(self.r2 < other.r1 || other.r2 < self.r1 || self.c2 < other.c1 || other.c2 < self.c1)
    }

    #[must_use]
    pub const fn is_multi_cell(self) -> bool {
        self.r2 > self.r1 || self.c2 > self.c1
    }
}

/// Strategy that produced a parsed [`VisionTable`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParseSource {
    Json,
    MarkdownTable,
    DelimitedText,
}

/// Editable, normalized rectangular table extracted from an image by a vision LLM.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VisionTable {
    pub title: String,
    /// Number of header rows at the top (`0..=rows.len()`).
    pub headers: usize,
    /// Normalized rectangular grid (`rows[r].len() == col_count()` for every row).
    pub rows: Vec<Vec<String>>,
    /// Validated, non-overlapping, in-bounds merged cell regions.
    pub merges: Vec<VisionMerge>,
    pub notes: String,
    pub source: ParseSource,
    /// Number of out-of-bounds or overlapping merges dropped during validation.
    pub dropped_merges: usize,
}

impl VisionTable {
    #[must_use]
    pub fn row_count(&self) -> usize {
        self.rows.len()
    }

    #[must_use]
    pub fn col_count(&self) -> usize {
        self.rows.first().map_or(0, Vec::len)
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty() || self.col_count() == 0
    }

    #[must_use]
    pub fn cell(&self, row: usize, col: usize) -> &str {
        self.rows
            .get(row)
            .and_then(|r| r.get(col))
            .map(String::as_str)
            .unwrap_or("")
    }

    /// Updates a single cell in the editable preview grid, clamping cell text to
    /// [`MAX_VISION_CELL_CHARS`]. Returns `true` if the coordinate was valid.
    pub fn set_cell(&mut self, row: usize, col: usize, text: impl Into<String>) -> bool {
        let Some(slot) = self.rows.get_mut(row).and_then(|r| r.get_mut(col)) else {
            return false;
        };
        *slot = truncate_cell_text(text.into());
        true
    }

    /// Sets the number of header rows, clamped to `0..=row_count()`.
    pub fn set_headers(&mut self, headers: usize) {
        self.headers = headers.min(self.rows.len());
    }

    /// Returns `true` when `(r, c)` lies inside a merge span and is NOT its top-left anchor.
    #[must_use]
    pub fn is_merged_non_anchor(&self, r: usize, c: usize) -> bool {
        self.merges
            .iter()
            .any(|m| m.contains(r, c) && !(r == m.r1 && c == m.c1))
    }

    /// Deletes row `row`, updates `headers`, and shifts/shrinks/drops affected merges safely.
    pub fn delete_row(&mut self, row: usize) -> bool {
        if row >= self.rows.len() {
            return false;
        }
        // Preserve text if the anchor row of a vertical merge is removed while rows below remain.
        for m in &self.merges {
            if m.r1 == row && m.r2 > row {
                let anchor_text = self.cell(m.r1, m.c1).to_owned();
                if !anchor_text.is_empty()
                    && self.cell(m.r1 + 1, m.c1).is_empty()
                    && let Some(below) = self.rows.get_mut(m.r1 + 1).and_then(|r| r.get_mut(m.c1))
                {
                    *below = anchor_text;
                }
            }
        }
        self.rows.remove(row);
        if row < self.headers {
            self.headers = self.headers.saturating_sub(1);
        }
        self.headers = self.headers.min(self.rows.len());

        let mut next_merges = Vec::with_capacity(self.merges.len());
        for m in &self.merges {
            let shifted = if row < m.r1 {
                Some(VisionMerge::new(m.r1 - 1, m.c1, m.r2 - 1, m.c2))
            } else if row > m.r2 {
                Some(*m)
            } else if m.r1 == m.r2 {
                None
            } else {
                Some(VisionMerge::new(m.r1, m.c1, m.r2 - 1, m.c2))
            };
            if let Some(nm) = shifted
                && nm.is_multi_cell()
            {
                next_merges.push(nm);
            }
        }
        self.merges = next_merges;
        self.normalize_merges();
        true
    }

    /// Deletes column `col`, shifting/shrinking/dropping affected merges safely.
    pub fn delete_col(&mut self, col: usize) -> bool {
        let cols = self.col_count();
        if col >= cols {
            return false;
        }
        for m in &self.merges {
            if m.c1 == col && m.c2 > col {
                let anchor_text = self.cell(m.r1, m.c1).to_owned();
                if !anchor_text.is_empty()
                    && self.cell(m.r1, m.c1 + 1).is_empty()
                    && let Some(right) = self.rows.get_mut(m.r1).and_then(|r| r.get_mut(m.c1 + 1))
                {
                    *right = anchor_text;
                }
            }
        }
        for r in &mut self.rows {
            if col < r.len() {
                r.remove(col);
            }
        }
        if self.col_count() == 0 {
            self.rows.clear();
            self.headers = 0;
            self.merges.clear();
            return true;
        }

        let mut next_merges = Vec::with_capacity(self.merges.len());
        for m in &self.merges {
            let shifted = if col < m.c1 {
                Some(VisionMerge::new(m.r1, m.c1 - 1, m.r2, m.c2 - 1))
            } else if col > m.c2 {
                Some(*m)
            } else if m.c1 == m.c2 {
                None
            } else {
                Some(VisionMerge::new(m.r1, m.c1, m.r2, m.c2 - 1))
            };
            if let Some(nm) = shifted
                && nm.is_multi_cell()
            {
                next_merges.push(nm);
            }
        }
        self.merges = next_merges;
        self.normalize_merges();
        true
    }

    /// Ensures rectangular row widths, bounded dimensions, clamped `headers`, and
    /// valid non-overlapping merges.
    pub fn normalize(&mut self) {
        if self.rows.len() > MAX_VISION_ROWS {
            self.rows.truncate(MAX_VISION_ROWS);
        }
        let mut max_cols = self
            .rows
            .iter()
            .map(Vec::len)
            .max()
            .unwrap_or(0)
            .min(MAX_VISION_COLS);

        for row in &mut self.rows {
            if row.len() > max_cols {
                row.truncate(max_cols);
            }
            for cell in row.iter_mut() {
                if cell.len() > MAX_VISION_CELL_CHARS {
                    *cell = truncate_cell_text(std::mem::take(cell));
                }
            }
            if row.len() < max_cols {
                row.resize_with(max_cols, String::new);
            }
        }

        // Trim completely blank trailing columns unless referenced by an in-bounds merge.
        while max_cols > 1 {
            let last = max_cols - 1;
            let all_empty = self.rows.iter().all(|r| r[last].trim().is_empty());
            let used_by_merge = self
                .merges
                .iter()
                .any(|m| m.c1.max(m.c2) >= last && m.r1.min(m.r2) < self.rows.len());
            if all_empty && !used_by_merge {
                for r in &mut self.rows {
                    r.pop();
                }
                max_cols -= 1;
            } else {
                break;
            }
        }

        self.headers = self.headers.min(self.rows.len());
        self.normalize_merges();
    }

    fn normalize_merges(&mut self) {
        let nrows = self.rows.len();
        let ncols = self.col_count();
        if nrows == 0 || ncols == 0 {
            self.dropped_merges = self.dropped_merges.saturating_add(self.merges.len());
            self.merges.clear();
            return;
        }

        let raw = std::mem::take(&mut self.merges);
        let mut accepted: Vec<VisionMerge> = Vec::with_capacity(raw.len().min(MAX_VISION_MERGES));
        for m in raw {
            let (r1, r2) = (m.r1.min(m.r2), m.r1.max(m.r2));
            let (c1, c2) = (m.c1.min(m.c2), m.c1.max(m.c2));
            if r1 >= nrows || c1 >= ncols {
                self.dropped_merges += 1;
                continue;
            }
            let r2 = r2.min(nrows - 1);
            let c2 = c2.min(ncols - 1);
            let candidate = VisionMerge::new(r1, c1, r2, c2);
            if !candidate.is_multi_cell() {
                self.dropped_merges += 1;
                continue;
            }
            if accepted.len() >= MAX_VISION_MERGES
                || accepted.iter().any(|existing| existing.overlaps(candidate))
            {
                self.dropped_merges += 1;
                continue;
            }
            // If anchor cell is blank, hoist first non-empty interior cell text so no content is lost.
            if self.rows[r1][c1].trim().is_empty() {
                'hoist: for r in r1..=r2 {
                    for c in c1..=c2 {
                        if (r, c) != (r1, c1) && !self.rows[r][c].trim().is_empty() {
                            self.rows[r1][c1] = std::mem::take(&mut self.rows[r][c]);
                            break 'hoist;
                        }
                    }
                }
            }
            accepted.push(candidate);
        }
        self.merges = accepted;
    }
}

fn truncate_cell_text(mut s: String) -> String {
    if s.chars().count() <= MAX_VISION_CELL_CHARS {
        return s;
    }
    if let Some((idx, _)) = s.char_indices().nth(MAX_VISION_CELL_CHARS) {
        s.truncate(idx);
    }
    s
}

// ============================================================================
// Multi-Stage Resilient Response Parser
// ============================================================================

/// Strips `<think>...</think>` blocks (case-insensitive) from raw model output.
#[must_use]
pub fn strip_think_blocks(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    loop {
        let lower = rest.to_ascii_lowercase();
        let Some(start) = lower.find("<think") else {
            out.push_str(rest);
            break;
        };
        // Ensure `<think>` or `<think ...>` tag boundary.
        let after_kw = &lower[start + "<think".len()..];
        let Some(open_end_rel) = after_kw.find('>') else {
            out.push_str(rest);
            break;
        };
        let attrs = &after_kw[..open_end_rel];
        if !attrs.is_empty() && !attrs.starts_with(char::is_whitespace) {
            out.push_str(&rest[..start + "<think".len()]);
            rest = &rest[start + "<think".len()..];
            continue;
        }
        out.push_str(&rest[..start]);
        let body_start = start + "<think".len() + open_end_rel + 1;
        let body_lower = &lower[body_start..];
        if let Some(close_rel) = body_lower.find("</think>") {
            rest = &rest[body_start + close_rel + "</think>".len()..];
        } else {
            // Unclosed `<think>`: drop the trailing thinking tail only if something precedes it.
            if out.trim().is_empty() {
                out.push_str(&rest[body_start..]);
            }
            break;
        }
    }
    out
}

/// Extracts payloads from markdown fenced code blocks (`` ```...``` ``).
fn extract_code_fences(text: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut in_fence = false;
    let mut current = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            if in_fence {
                blocks.push(current.join("\n"));
                current.clear();
                in_fence = false;
            } else {
                in_fence = true;
            }
        } else if in_fence {
            current.push(line);
        }
    }
    if in_fence && !current.is_empty() {
        blocks.push(current.join("\n"));
    }
    blocks
}

/// Finds balanced top-level JSON object/array slices inside arbitrary text.
fn extract_json_candidates(text: &str) -> Vec<&str> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        let open = bytes[i];
        if open != b'{' && open != b'[' {
            i += 1;
            continue;
        }
        let close = if open == b'{' { b'}' } else { b']' };
        let mut depth = 0usize;
        let mut in_str = false;
        let mut escaped = false;
        let mut j = i;
        let mut matched_end = None;
        while j < bytes.len() {
            let b = bytes[j];
            if in_str {
                if escaped {
                    escaped = false;
                } else if b == b'\\' {
                    escaped = true;
                } else if b == b'"' {
                    in_str = false;
                }
            } else {
                match b {
                    b'"' => in_str = true,
                    c if c == open => depth += 1,
                    c if c == close => {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            matched_end = Some(j + 1);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            j += 1;
        }
        if let Some(end) = matched_end {
            out.push(&text[i..end]);
            i = end;
        } else {
            i += 1;
        }
    }
    out
}

fn json_cell_to_string(v: &JsonValue) -> String {
    match v {
        JsonValue::Null => String::new(),
        JsonValue::String(s) => s.clone(),
        JsonValue::Bool(b) => if *b { "TRUE" } else { "FALSE" }.to_owned(),
        JsonValue::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

fn parse_merge_entry(v: &JsonValue) -> Option<VisionMerge> {
    if let Some(arr) = v.as_array()
        && arr.len() == 4
    {
        let r1 = arr[0].as_u64()? as usize;
        let c1 = arr[1].as_u64()? as usize;
        let r2 = arr[2].as_u64()? as usize;
        let c2 = arr[3].as_u64()? as usize;
        return Some(VisionMerge::new(r1, c1, r2, c2));
    }
    let obj = v.as_object()?;
    let u = |keys: &[&str]| -> Option<usize> {
        keys.iter()
            .find_map(|k| obj.get(*k).and_then(JsonValue::as_u64))
            .map(|n| n as usize)
    };
    if let (Some(r1), Some(c1), Some(r2), Some(c2)) = (
        u(&["r1", "start_row", "top", "row1"]),
        u(&["c1", "start_col", "left", "col1"]),
        u(&["r2", "end_row", "bottom", "row2"]),
        u(&["c2", "end_col", "right", "col2"]),
    ) {
        return Some(VisionMerge::new(r1, c1, r2, c2));
    }
    if let (Some(r1), Some(c1)) = (u(&["row", "r", "r1"]), u(&["col", "c", "c1"])) {
        let rspan = u(&["rowspan", "row_span"]).unwrap_or(1).max(1);
        let cspan = u(&["colspan", "col_span"]).unwrap_or(1).max(1);
        return Some(VisionMerge::new(
            r1,
            c1,
            r1.saturating_add(rspan - 1),
            c1.saturating_add(cspan - 1),
        ));
    }
    None
}

fn parse_rows_array(arr: &[JsonValue]) -> Option<Vec<Vec<String>>> {
    if arr.is_empty() {
        return None;
    }
    let mut rows: Vec<Vec<String>> = Vec::with_capacity(arr.len().min(MAX_VISION_ROWS));
    let mut saw_array_row = false;
    for row_val in arr.iter().take(MAX_VISION_ROWS) {
        if let Some(cells) = row_val.as_array() {
            saw_array_row = true;
            rows.push(
                cells
                    .iter()
                    .take(MAX_VISION_COLS)
                    .map(json_cell_to_string)
                    .collect(),
            );
        }
    }
    if !saw_array_row || rows.iter().all(|r| r.is_empty()) {
        return None;
    }
    Some(rows)
}

fn parse_table_from_json_value(val: &JsonValue) -> Option<VisionTable> {
    if let Some(obj) = val.as_object() {
        let rows_val = obj
            .get("rows")
            .or_else(|| obj.get("data"))
            .or_else(|| obj.get("table"))
            .and_then(JsonValue::as_array)?;
        let rows = parse_rows_array(rows_val)?;
        let title = obj
            .get("title")
            .and_then(JsonValue::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned();
        let notes = obj
            .get("notes")
            .or_else(|| obj.get("note"))
            .and_then(JsonValue::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned();
        let headers = obj
            .get("headers")
            .or_else(|| obj.get("header_rows"))
            .or_else(|| obj.get("header_count"))
            .and_then(JsonValue::as_u64)
            .map_or(usize::from(rows.len() > 1), |n| n as usize);
        let mut merges = Vec::new();
        if let Some(merge_arr) = obj
            .get("merges")
            .or_else(|| obj.get("merged_cells"))
            .and_then(JsonValue::as_array)
        {
            for entry in merge_arr {
                if let Some(m) = parse_merge_entry(entry) {
                    merges.push(m);
                }
            }
        }
        let mut table = VisionTable {
            title,
            headers,
            rows,
            merges,
            notes,
            source: ParseSource::Json,
            dropped_merges: 0,
        };
        table.normalize();
        return (!table.is_empty()).then_some(table);
    }

    if let Some(arr) = val.as_array() {
        let rows = parse_rows_array(arr)?;
        let headers = usize::from(rows.len() > 1);
        let mut table = VisionTable {
            title: String::new(),
            headers,
            rows,
            merges: Vec::new(),
            notes: String::new(),
            source: ParseSource::Json,
            dropped_merges: 0,
        };
        table.normalize();
        return (!table.is_empty()).then_some(table);
    }
    None
}

fn try_parse_json_str(candidate: &str) -> Option<VisionTable> {
    let trimmed = candidate.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(val) = serde_json::from_str::<JsonValue>(trimmed)
        && let Some(table) = parse_table_from_json_value(&val)
    {
        return Some(table);
    }
    // Scan for embedded JSON objects/arrays in surrounding prose.
    for slice in extract_json_candidates(trimmed) {
        if let Ok(val) = serde_json::from_str::<JsonValue>(slice)
            && let Some(table) = parse_table_from_json_value(&val)
        {
            return Some(table);
        }
    }
    None
}

fn split_markdown_row(line: &str) -> Vec<String> {
    let mut trimmed = line.trim();
    if let Some(rest) = trimmed.strip_prefix('|') {
        trimmed = rest;
    }
    if let Some(rest) = trimmed.strip_suffix('|')
        && !rest.ends_with('\\')
    {
        trimmed = rest;
    }
    let mut cells = Vec::new();
    let mut cur = String::new();
    let mut chars = trimmed.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' && chars.peek() == Some(&'|') {
            cur.push('|');
            let _ = chars.next();
        } else if ch == '|' {
            cells.push(cur.trim().to_owned());
            cur.clear();
        } else {
            cur.push(ch);
        }
    }
    cells.push(cur.trim().to_owned());
    cells
}

fn is_markdown_separator_row(cells: &[String]) -> bool {
    !cells.is_empty()
        && cells.iter().all(|c| {
            let t = c.trim();
            !t.is_empty()
                && t.bytes().all(|b| matches!(b, b'-' | b':' | b' '))
                && t.bytes().any(|b| b == b'-')
        })
}

fn try_parse_markdown_table(text: &str) -> Option<VisionTable> {
    // Collect contiguous blocks of pipe-delimited lines and pick the largest valid table.
    let mut best: Option<(Vec<Vec<String>>, usize)> = None;
    let mut cur_rows: Vec<Vec<String>> = Vec::new();
    let mut cur_headers = 0usize;
    let mut flush = |rows: &mut Vec<Vec<String>>, headers: &mut usize| {
        if !rows.is_empty() {
            let max_c = rows.iter().map(Vec::len).max().unwrap_or(0);
            let has_text = rows.iter().any(|r| r.iter().any(|c| !c.trim().is_empty()));
            if max_c >= 2 && has_text {
                let score = rows.len() * max_c;
                let better = best
                    .as_ref()
                    .is_none_or(|(b, _)| score > b.len() * b.first().map_or(0, Vec::len));
                if better {
                    let h = if *headers > 0 {
                        *headers
                    } else {
                        usize::from(rows.len() > 1)
                    };
                    best = Some((std::mem::take(rows), h));
                }
            }
            rows.clear();
            *headers = 0;
        }
    };

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.contains('|') {
            let cells = split_markdown_row(trimmed);
            if is_markdown_separator_row(&cells) {
                if !cur_rows.is_empty() && cur_headers == 0 {
                    cur_headers = cur_rows.len();
                }
                continue;
            }
            if cells.len() >= 2 {
                cur_rows.push(cells);
            } else {
                flush(&mut cur_rows, &mut cur_headers);
            }
        } else {
            flush(&mut cur_rows, &mut cur_headers);
        }
    }
    flush(&mut cur_rows, &mut cur_headers);

    let (rows, headers) = best?;
    let mut table = VisionTable {
        title: String::new(),
        headers,
        rows,
        merges: Vec::new(),
        notes: String::new(),
        source: ParseSource::MarkdownTable,
        dropped_merges: 0,
    };
    table.normalize();
    (!table.is_empty()).then_some(table)
}

fn parse_delimited_line(line: &str, delim: char) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    cur.push('"');
                    let _ = chars.next();
                } else {
                    in_quotes = false;
                }
            } else {
                cur.push(ch);
            }
        } else if ch == '"' && cur.trim().is_empty() {
            cur.clear();
            in_quotes = true;
        } else if ch == delim {
            out.push(cur.trim().to_owned());
            cur.clear();
        } else {
            cur.push(ch);
        }
    }
    out.push(cur.trim().to_owned());
    out
}

fn try_parse_delimited_grid(text: &str) -> Option<VisionTable> {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
        .collect();
    if lines.is_empty() {
        return None;
    }

    for delim in ['\t', ','] {
        let parsed: Vec<Vec<String>> = lines
            .iter()
            .take(MAX_VISION_ROWS)
            .map(|l| parse_delimited_line(l, delim))
            .collect();
        let multi_col_lines = parsed.iter().filter(|r| r.len() >= 2).count();
        // Require at least 2 multi-column lines (or 1 multi-column TSV line) so plain prose isn't misparsed.
        let acceptable = if delim == '\t' {
            multi_col_lines >= 1 && multi_col_lines * 2 >= parsed.len()
        } else {
            multi_col_lines >= 2 && multi_col_lines * 2 >= parsed.len()
        };
        if acceptable {
            let headers = usize::from(parsed.len() > 1);
            let mut table = VisionTable {
                title: String::new(),
                headers,
                rows: parsed,
                merges: Vec::new(),
                notes: String::new(),
                source: ParseSource::DelimitedText,
                dropped_merges: 0,
            };
            table.normalize();
            if !table.is_empty() {
                return Some(table);
            }
        }
    }
    None
}

/// Parses a raw vision model response into a normalized [`VisionTable`].
///
/// Strategy order:
/// 1. Strip `<think>...</think>` blocks and inspect fenced code blocks first, then full text for JSON.
/// 2. Fall back to Markdown pipe table (`| a | b |`).
/// 3. Fall back to TSV / CSV delimited grid.
pub fn parse_vision_table(raw: &str) -> Result<VisionTable> {
    let cleaned = strip_think_blocks(raw);
    let trimmed = cleaned.trim().trim_start_matches('\u{feff}');
    ensure!(!trimmed.is_empty(), "模型未返回可识别的表格内容");

    let fences = extract_code_fences(trimmed);
    for block in &fences {
        if let Some(table) = try_parse_json_str(block) {
            return Ok(table);
        }
    }
    if let Some(table) = try_parse_json_str(trimmed) {
        return Ok(table);
    }
    for block in &fences {
        if let Some(table) = try_parse_markdown_table(block) {
            return Ok(table);
        }
    }
    if let Some(table) = try_parse_markdown_table(trimmed) {
        return Ok(table);
    }
    for block in &fences {
        if let Some(table) = try_parse_delimited_grid(block) {
            return Ok(table);
        }
    }
    if let Some(table) = try_parse_delimited_grid(trimmed) {
        return Ok(table);
    }

    bail!("未能从模型回复中解析出结构化表格，请尝试更换视觉模型或在提示中说明表格区域")
}

// ============================================================================
// Smart Value Typing
// ============================================================================

fn looks_like_leading_zero_code(t: &str) -> bool {
    let body = t
        .strip_prefix('-')
        .or_else(|| t.strip_prefix('+'))
        .unwrap_or(t);
    body.len() >= 2 && body.starts_with('0') && body.bytes().all(|b| b.is_ascii_digit())
}

fn looks_like_long_digit_id(t: &str) -> bool {
    let body = t
        .strip_prefix('-')
        .or_else(|| t.strip_prefix('+'))
        .unwrap_or(t);
    // Pure integer string with >= 16 digits (e.g. bank card, 18-digit ID, long order code)
    // or plain decimal with >= 16 integer digits that would lose precision in IEEE-754 f64.
    if body.len() >= 16 && body.bytes().all(|b| b.is_ascii_digit()) {
        return true;
    }
    if let Some((int_part, frac_part)) = body.split_once('.')
        && int_part.len() >= 16
        && int_part.bytes().all(|b| b.is_ascii_digit())
        && frac_part.bytes().all(|b| b.is_ascii_digit())
    {
        return true;
    }
    false
}

/// Detects short `m/d` or `m-d` tokens (like `1/2`, `3-4`) that should stay text in
/// OCR'd tables rather than being silently rewritten as current-year dates.
fn looks_like_ambiguous_short_md(t: &str) -> bool {
    for sep in ['/', '-'] {
        if let Some((a, b)) = t.split_once(sep)
            && !b.contains(sep)
            && (1..=2).contains(&a.len())
            && (1..=2).contains(&b.len())
            && a.bytes().all(|c| c.is_ascii_digit())
            && b.bytes().all(|c| c.is_ascii_digit())
        {
            return true;
        }
    }
    false
}

/// Parses dot-separated full dates like `2026.12.23` or `2026.5.1`.
fn parse_dot_ymd(t: &str, date_system: DateSystem) -> Option<(Value, String)> {
    let mut parts = t.split('.');
    let ys = parts.next()?;
    let ms = parts.next()?;
    let ds = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    if ys.len() != 4
        || !(1..=2).contains(&ms.len())
        || !(1..=2).contains(&ds.len())
        || !ys.bytes().all(|b| b.is_ascii_digit())
        || !ms.bytes().all(|b| b.is_ascii_digit())
        || !ds.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let y: i32 = ys.parse().ok()?;
    let m: u32 = ms.parse().ok()?;
    let d: u32 = ds.parse().ok()?;
    if !(1900..=9999).contains(&y) || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let serial = date_to_serial_in(date_system, y, m, d)?;
    Some((Value::Number(serial), "yyyy-mm-dd".to_owned()))
}

/// Converts raw extracted cell text into a typed [`Cell`] and optional Excel number format.
///
/// Guarantees:
/// - Never creates live formulas (`formula` is always `None`).
/// - When `smart_typing` is `true`, preserves leading-zero codes (`00123`), `>=16`-digit
///   numeric IDs/card numbers, `=`-prefixed strings, and short ratios (`1/2`, `3-4`) as `Value::Text`.
#[must_use]
pub fn parse_smart_cell_value(
    raw: &str,
    smart_typing: bool,
    date_system: DateSystem,
) -> (Cell, Option<String>) {
    if raw.is_empty() {
        return (
            Cell {
                value: Value::Empty,
                formula: None,
            },
            None,
        );
    }
    if !smart_typing {
        return (
            Cell {
                value: Value::Text(raw.into()),
                formula: None,
            },
            None,
        );
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (
            Cell {
                value: Value::Empty,
                formula: None,
            },
            None,
        );
    }
    // Security & fidelity guards: never turn OCR text into executable formulas,
    // never strip leading zeros from codes, never truncate >=16-digit IDs/cards,
    // and never misinterpret ratios like "1/2" or "3-4" as dates.
    if trimmed.starts_with('=')
        || looks_like_leading_zero_code(trimmed)
        || looks_like_long_digit_id(trimmed)
        || looks_like_ambiguous_short_md(trimmed)
    {
        return (
            Cell {
                value: Value::Text(trimmed.into()),
                formula: None,
            },
            None,
        );
    }
    if let Some((val, fmt)) = parse_dot_ymd(trimmed, date_system) {
        return (
            Cell {
                value: val,
                formula: None,
            },
            Some(fmt),
        );
    }
    let parsed = parse_cell_input(trimmed, "", date_system);
    (
        Cell {
            value: parsed.value,
            formula: None,
        },
        parsed.auto_format,
    )
}

// ============================================================================
// Sheet / Workbook / Paste Builders
// ============================================================================

/// Options controlling how a [`VisionTable`] is materialized into a worksheet or paste batch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VisionBuildOptions {
    pub sheet_name: String,
    pub smart_typing: bool,
    pub keep_merges: bool,
    pub style_table: bool,
    pub autofit_columns: bool,
    pub freeze_headers: bool,
    pub date_system: DateSystem,
}

impl Default for VisionBuildOptions {
    fn default() -> Self {
        Self {
            sheet_name: "图片识别表格".to_owned(),
            smart_typing: true,
            keep_merges: true,
            style_table: true,
            autofit_columns: true,
            freeze_headers: true,
            date_system: DateSystem::D1900,
        }
    }
}

/// Prepared single-sheet paste plan ready for `execute_sheet_paste_edit`.
#[derive(Clone, Debug)]
pub struct VisionPastePlan {
    pub intent: SheetPasteIntent,
    pub written_cells: usize,
    pub rows: usize,
    pub cols: usize,
    pub merges_added: usize,
}

fn display_width_units(text: &str) -> f32 {
    text.lines()
        .map(|line| {
            line.chars()
                .map(|c| {
                    if c.is_ascii() {
                        1.0_f32
                    } else {
                        1.95_f32
                    }
                })
                .sum::<f32>()
        })
        .fold(0.0_f32, f32::max)
}

fn estimate_column_widths(table: &VisionTable, keep_merges: bool) -> Vec<f32> {
    let ncols = table.col_count();
    let mut widths = vec![72.0_f32; ncols];
    for (r, row) in table.rows.iter().enumerate() {
        let is_header = r < table.headers;
        for (c, text) in row.iter().enumerate() {
            if text.trim().is_empty() {
                continue;
            }
            // Skip cells spanning multiple columns so wide merged titles do not bloat column A.
            if keep_merges
                && table
                    .merges
                    .iter()
                    .any(|m| m.contains(r, c) && m.c2 > m.c1)
            {
                continue;
            }
            let units = display_width_units(text);
            let px = (units * if is_header { 8.4_f32 } else { 7.8_f32 } + 22.0_f32)
                .clamp(72.0_f32, 340.0_f32);
            if px > widths[c] {
                widths[c] = px;
            }
        }
    }
    widths
}

fn build_cell_style(is_header: bool, num_format: Option<&str>, has_multiline: bool, style_table: bool) -> Option<CellStyle> {
    if !style_table && num_format.is_none() && !has_multiline {
        return None;
    }
    let mut style = CellStyle::default();
    if let Some(fmt) = num_format {
        style.format = fmt.to_owned();
    }
    if has_multiline {
        style.wrap = true;
    }
    if style_table {
        if is_header {
            style.bold = true;
            style.fill = Some(HEADER_FILL_RGB);
            style.halign = 2; // center
            style.valign = 2; // middle
            style.wrap = true;
            style.set_all_borders(1, HEADER_BORDER_RGB);
        } else {
            style.valign = 2;
            style.set_all_borders(1, BODY_BORDER_RGB);
        }
    }
    Some(style)
}

fn sanitize_sheet_name(raw: &str, fallback: &str) -> String {
    let cleaned: String = raw
        .trim()
        .trim_matches('\'')
        .chars()
        .map(|c| {
            if c.is_control() || "[]:*?/\\".contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    let base = cleaned.trim_end_matches('\'');
    let picked = if base.is_empty() { fallback } else { base };
    picked.chars().take(31).collect()
}

/// Builds a styled standalone [`Sheet`] from a [`VisionTable`], interning styles into `styles`.
pub fn build_sheet(
    table: &VisionTable,
    opts: &VisionBuildOptions,
    styles: &mut StyleTable,
) -> Result<Sheet> {
    ensure!(!table.is_empty(), "识别结果为空，无法生成工作表");
    let raw_name = if !opts.sheet_name.trim().is_empty() {
        opts.sheet_name.as_str()
    } else if !table.title.trim().is_empty() {
        table.title.as_str()
    } else {
        "图片识别表格"
    };
    let name = sanitize_sheet_name(raw_name, "图片识别表格");
    let mut sheet = Sheet::new(&name);

    let keep_merges = opts.keep_merges && !table.merges.is_empty();
    let nrows = table.row_count();
    let ncols = table.col_count();

    for r in 0..nrows {
        let is_header = r < table.headers;
        if opts.style_table && is_header {
            sheet.rows.set(r as u32, 26.0_f32);
        }
        for c in 0..ncols {
            let non_anchor = keep_merges && table.is_merged_non_anchor(r, c);
            let raw_text = if non_anchor { "" } else { table.cell(r, c) };
            let (cell, num_fmt) = if non_anchor {
                (
                    Cell {
                        value: Value::Empty,
                        formula: None,
                    },
                    None,
                )
            } else {
                parse_smart_cell_value(raw_text, opts.smart_typing, opts.date_system)
            };
            if !matches!(cell.value, Value::Empty) {
                sheet.set(r as u32, c as u32, cell);
            }
            if let Some(style) = build_cell_style(
                is_header,
                num_fmt.as_deref(),
                raw_text.contains('\n'),
                opts.style_table,
            ) {
                let sid = styles.intern(style);
                if sid != 0 {
                    sheet.set_style(r as u32, c as u32, sid);
                }
            }
        }
    }

    if keep_merges {
        let rects: Vec<MergeRect> = table
            .merges
            .iter()
            .map(|m| (m.r1 as u32, m.c1 as u32, m.r2 as u32, m.c2 as u32))
            .collect();
        sheet.merges = Merges::from(rects);
    }

    if opts.freeze_headers && table.headers > 0 && table.headers < nrows {
        sheet.freeze = Some((table.headers as u32, 0));
    }

    if opts.autofit_columns {
        for (c, width) in estimate_column_widths(table, keep_merges)
            .into_iter()
            .enumerate()
        {
            sheet.cols.set(c as u32, width);
        }
    }

    Ok(sheet)
}

/// Builds a complete detached [`Workbook`] containing the extracted [`VisionTable`].
pub fn build_workbook(table: &VisionTable, opts: &VisionBuildOptions) -> Result<Workbook> {
    let mut wb = Workbook::new_blank();
    wb.date_system = opts.date_system;
    let sheet = build_sheet(table, opts, &mut wb.styles)?;
    wb.sheets[0] = sheet;
    wb.dirty = true;
    Ok(wb)
}

/// Builds a declarative [`SheetPasteIntent`] inserting `table` at `anchor = (row, col)`
/// on `existing_sheet` in a single atomic, single-undo transaction.
///
/// Uses deferred [`PasteStyleWrite::Style`] so `Workbook::styles` is never mutated before
/// preflight/protection checks pass.
pub fn build_paste_writes(
    table: &VisionTable,
    target_sheet_idx: usize,
    existing_sheet: &Sheet,
    anchor: (u32, u32),
    opts: &VisionBuildOptions,
) -> Result<VisionPastePlan> {
    ensure!(!table.is_empty(), "识别结果为空，无法插入单元格");
    let nrows = table.row_count();
    let ncols = table.col_count();
    let end_row = anchor
        .0
        .checked_add(nrows.saturating_sub(1) as u32)
        .ok_or_else(|| anyhow::anyhow!("插入区域超出工作表最大行号"))?;
    let end_col = anchor
        .1
        .checked_add(ncols.saturating_sub(1) as u32)
        .ok_or_else(|| anyhow::anyhow!("插入区域超出工作表最大列号"))?;
    ensure!(
        end_row < crate::sync::MAX_ROWS && end_col < crate::sync::MAX_COLS,
        "插入区域超出工作表行列上限"
    );

    let keep_merges = opts.keep_merges && !table.merges.is_empty();
    let mut intent = SheetPasteIntent::new(target_sheet_idx);
    intent.writes.reserve(nrows * ncols);

    let removed_merges = existing_sheet
        .merges
        .overlapping_rect(anchor.0, anchor.1, end_row, end_col);
    let added_merges: Vec<MergeRect> = if keep_merges {
        table
            .merges
            .iter()
            .map(|m| {
                (
                    anchor.0 + m.r1 as u32,
                    anchor.1 + m.c1 as u32,
                    anchor.0 + m.r2 as u32,
                    anchor.1 + m.c2 as u32,
                )
            })
            .collect()
    } else {
        Vec::new()
    };
    let merges_added = added_merges.len();
    if !removed_merges.is_empty() || !added_merges.is_empty() {
        intent.merges = Some((removed_merges, added_merges));
        intent.clear_added_merge_interiors = true;
    }

    for r in 0..nrows {
        let is_header = r < table.headers;
        for c in 0..ncols {
            let dst_r = anchor.0 + r as u32;
            let dst_c = anchor.1 + c as u32;
            let non_anchor = keep_merges && table.is_merged_non_anchor(r, c);
            let raw_text = if non_anchor { "" } else { table.cell(r, c) };
            let (cell, num_fmt) = if non_anchor {
                (
                    Cell {
                        value: Value::Empty,
                        formula: None,
                    },
                    None,
                )
            } else {
                parse_smart_cell_value(raw_text, opts.smart_typing, opts.date_system)
            };
            let style = build_cell_style(
                is_header,
                num_fmt.as_deref(),
                raw_text.contains('\n'),
                opts.style_table,
            )
            .map(|style| PasteStyleWrite::Style {
                style,
                quote_prefix: false,
            });
            intent.writes.push(PasteCellWrite {
                row: dst_r,
                col: dst_c,
                cell: Some(cell),
                dynamic: None,
                style,
                rich: PasteRichWrite::Clear,
            });
        }
    }

    if opts.autofit_columns {
        for (c, width) in estimate_column_widths(table, keep_merges)
            .into_iter()
            .enumerate()
        {
            let dst_c = anchor.1 + c as u32;
            if existing_sheet.cols.size(dst_c) + 0.5_f32 < width {
                intent.col_widths.push((dst_c, width));
            }
        }
    }

    let written_cells = intent.writes.len();
    Ok(VisionPastePlan {
        intent,
        written_cells,
        rows: nrows,
        cols: ncols,
        merges_added,
    })
}

// ============================================================================
// Unit Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::style::format_cell_display;

    #[test]
    fn parse_json_strips_think_and_code_fences_and_handles_types() {
        let raw = r#"<think>
Let me inspect the image carefully. There is a 2-column header and 3 rows.
</think>
Here is the extracted table:
```json
{
  "title": "月度费用表",
  "headers": 1,
  "rows": [
    ["工号", "姓名", "金额", "比例", "日期"],
    ["00123", "张三", "¥1,234.56", "12.5%", "2026-12-23"],
    ["6222021234567890123", "李四", 880, "(5%)", "2026年12月24日"]
  ],
  "merges": [
    {"r1": 0, "c1": 0, "r2": 0, "c2": 1}
  ],
  "notes": "已核对"
}
```"#;
        let tbl = parse_vision_table(raw).unwrap();
        assert_eq!(tbl.source, ParseSource::Json);
        assert_eq!(tbl.title, "月度费用表");
        assert_eq!(tbl.headers, 1);
        assert_eq!(tbl.row_count(), 3);
        assert_eq!(tbl.col_count(), 5);
        assert_eq!(tbl.merges, vec![VisionMerge::new(0, 0, 0, 1)]);
        assert_eq!(tbl.cell(2, 2), "880");
        assert_eq!(tbl.notes, "已核对");
    }

    #[test]
    fn parse_markdown_pipe_table_fallback_with_escaped_pipes_and_ragged_rows() {
        let raw = r#"<THINK>reasoning...</THINK>
识别结果如下：

| 编码 | 名称 | 备注 |
| :--- | :---: | ---: |
| 001 | A\|B 方案 | 正常 |
| 002 | C 方案 |
"#;
        let tbl = parse_vision_table(raw).unwrap();
        assert_eq!(tbl.source, ParseSource::MarkdownTable);
        assert_eq!(tbl.headers, 1);
        assert_eq!(tbl.row_count(), 3);
        assert_eq!(tbl.col_count(), 3);
        assert_eq!(tbl.cell(1, 1), "A|B 方案");
        assert_eq!(tbl.cell(2, 2), "");
    }

    #[test]
    fn parse_tsv_and_csv_fallback_and_reject_plain_prose() {
        let tsv = "编号\t品名\t数量\n001\t钢笔\t10\n002\t本子\t25\n";
        let t = parse_vision_table(tsv).unwrap();
        assert_eq!(t.source, ParseSource::DelimitedText);
        assert_eq!((t.row_count(), t.col_count()), (3, 3));
        assert_eq!(t.cell(1, 1), "钢笔");

        let csv = "\"编码\",\"名称\",\"说明\"\n\"001\",\"A, B\",\"含 \"\"引号\"\"\"\n\"002\",\"C\",\"无\"\n";
        let c = parse_vision_table(csv).unwrap();
        assert_eq!(c.source, ParseSource::DelimitedText);
        assert_eq!(c.cell(1, 1), "A, B");
        assert_eq!(c.cell(1, 2), "含 \"引号\"");

        assert!(parse_vision_table("抱歉，图片模糊无法识别出任何表格。").is_err());
    }

    #[test]
    fn ragged_rows_and_merge_overlap_clamping_and_interior_hoist() {
        let raw = r#"{
            "headers": 2,
            "rows": [
                ["", "汇总标题"],
                ["部门", "Q1", "Q2"],
                ["市场", "100"]
            ],
            "merges": [
                {"r1": 0, "c1": 0, "r2": 0, "c2": 99},
                {"r1": 0, "c1": 1, "r2": 1, "c2": 2},
                {"r1": 5, "c1": 0, "r2": 6, "c2": 1},
                {"r1": 1, "c1": 0, "r2": 1, "c2": 0}
            ]
        }"#;
        let tbl = parse_vision_table(raw).unwrap();
        assert_eq!((tbl.row_count(), tbl.col_count()), (3, 3));
        assert_eq!(tbl.cell(2, 2), "");
        // First merge clamped to c2=2 and hoisted "汇总标题" into (0, 0).
        assert_eq!(tbl.merges, vec![VisionMerge::new(0, 0, 0, 2)]);
        assert_eq!(tbl.cell(0, 0), "汇总标题");
        // Overlapping (0,1..1,2), out-of-bounds (5,0..6,1), and 1x1 (1,0..1,0) were dropped.
        assert_eq!(tbl.dropped_merges, 3);
    }

    #[test]
    fn smart_value_typing_preserves_leading_zeros_long_ids_formulas_and_parses_numbers_dates() {
        let sys = DateSystem::D1900;

        // Leading-zero codes MUST stay Value::Text
        let (c, fmt) = parse_smart_cell_value("00123", true, sys);
        assert_eq!(c.value, Value::text("00123"));
        assert!(fmt.is_none());

        // >=16-digit card/ID numbers MUST stay Value::Text
        let (c, fmt) = parse_smart_cell_value("6222021234567890123", true, sys);
        assert_eq!(c.value, Value::text("6222021234567890123"));
        assert!(fmt.is_none());
        let (c, _) = parse_smart_cell_value("110105199001011234", true, sys);
        assert_eq!(c.value, Value::text("110105199001011234"));

        // Formula-like OCR text MUST stay Value::Text (never formula injection)
        let (c, _) = parse_smart_cell_value("=SUM(A1:A5)", true, sys);
        assert_eq!(c.value, Value::text("=SUM(A1:A5)"));
        assert!(c.formula.is_none());

        // Short ratios stay text (not misparsed as dates)
        let (c, _) = parse_smart_cell_value("1/2", true, sys);
        assert_eq!(c.value, Value::text("1/2"));
        let (c, _) = parse_smart_cell_value("3-4", true, sys);
        assert_eq!(c.value, Value::text("3-4"));

        // Plain zero & decimals parse as numbers
        let (c, _) = parse_smart_cell_value("0", true, sys);
        assert_eq!(c.value, Value::Number(0.0));
        let (c, _) = parse_smart_cell_value("0.75", true, sys);
        assert_eq!(c.value, Value::Number(0.75));

        // Grouped amounts, currency, percentage, ISO / CN / dot dates
        let (c, fmt) = parse_smart_cell_value("1,234.56", true, sys);
        assert_eq!(c.value, Value::Number(1234.56));
        assert_eq!(fmt.as_deref(), Some("#,##0.00"));

        let (c, fmt) = parse_smart_cell_value("¥2,500.00", true, sys);
        assert_eq!(c.value, Value::Number(2500.0));
        assert!(fmt.as_deref().unwrap_or("").contains("#,##0.00"));

        let (c, fmt) = parse_smart_cell_value("$99.5", true, sys);
        assert_eq!(c.value, Value::Number(99.5));
        assert!(fmt.as_deref().unwrap_or("").contains('$'));

        let (c, fmt) = parse_smart_cell_value("12.5%", true, sys);
        assert!(matches!(c.value, Value::Number(n) if (n - 0.125).abs() < 1e-12));
        assert_eq!(fmt.as_deref(), Some("0.0%"));

        let (c, fmt) = parse_smart_cell_value("2026-12-23", true, sys);
        assert_eq!(
            c.value,
            Value::Number(date_to_serial_in(sys, 2026, 12, 23).unwrap())
        );
        assert_eq!(fmt.as_deref(), Some("yyyy-mm-dd"));

        let (c, fmt) = parse_smart_cell_value("2026年12月23日", true, sys);
        assert_eq!(
            c.value,
            Value::Number(date_to_serial_in(sys, 2026, 12, 23).unwrap())
        );
        assert!(fmt.as_deref().unwrap_or("").contains("年"));

        let (c, fmt) = parse_smart_cell_value("2026.12.23", true, sys);
        assert_eq!(
            c.value,
            Value::Number(date_to_serial_in(sys, 2026, 12, 23).unwrap())
        );
        assert_eq!(fmt.as_deref(), Some("yyyy-mm-dd"));

        // Smart typing OFF preserves everything as text
        let (c, fmt) = parse_smart_cell_value("1,234.56", false, sys);
        assert_eq!(c.value, Value::text("1,234.56"));
        assert!(fmt.is_none());
    }

    #[test]
    fn editable_preview_delete_row_and_col_updates_headers_and_merges() {
        let mut tbl = parse_vision_table(
            r#"{
                "headers": 2,
                "rows": [
                    ["总表", "", ""],
                    ["编码", "名称", "金额"],
                    ["001", "甲", "100"],
                    ["002", "乙", "200"]
                ],
                "merges": [
                    {"r1": 0, "c1": 0, "r2": 0, "c2": 2},
                    {"r1": 2, "c1": 0, "r2": 3, "c2": 0}
                ]
            }"#,
        )
        .unwrap();

        assert!(tbl.set_cell(2, 2, "150"));
        assert_eq!(tbl.cell(2, 2), "150");

        // Deleting row 0 decrements headers and shifts the row-2..3 merge up to row-1..2.
        assert!(tbl.delete_row(0));
        assert_eq!(tbl.headers, 1);
        assert_eq!(tbl.row_count(), 3);
        assert_eq!(tbl.merges, vec![VisionMerge::new(1, 0, 2, 0)]);

        // Deleting col 1 shrinks cols to 2 while keeping the col-0 vertical merge intact.
        assert!(tbl.delete_col(1));
        assert_eq!(tbl.col_count(), 2);
        assert_eq!(tbl.merges, vec![VisionMerge::new(1, 0, 2, 0)]);
        assert_eq!(tbl.cell(1, 1), "150");
    }

    #[test]
    fn build_sheet_and_paste_writes_preserve_styles_merges_and_formats() {
        let tbl = parse_vision_table(
            r#"{
                "title": "销售明细",
                "headers": 1,
                "rows": [
                    ["单号", "产品名称", "金额", "日期"],
                    ["00123", "旗舰笔记本", "¥12,345.67", "2026-12-23"],
                    ["6222021234567890123", "配件", "50%", "2026年12月24日"]
                ],
                "merges": []
            }"#,
        )
        .unwrap();
        let opts = VisionBuildOptions {
            sheet_name: "销售明细".to_owned(),
            ..VisionBuildOptions::default()
        };
        let wb = build_workbook(&tbl, &opts).unwrap();
        let sh = &wb.sheets[0];
        assert_eq!(sh.name, "销售明细");
        assert_eq!(sh.freeze, Some((1, 0)));
        assert_eq!(sh.value(1, 0), Value::text("00123"));
        assert_eq!(sh.value(2, 0), Value::text("6222021234567890123"));
        assert_eq!(sh.value(1, 2), Value::Number(12345.67));
        assert_eq!(
            format_cell_display(sh, &wb.styles, wb.date_system, 1, 3),
            "2026-12-23"
        );
        assert!(wb.styles.get(sh.style_of(0, 0)).bold);
        assert_eq!(wb.styles.get(sh.style_of(0, 0)).fill, Some(HEADER_FILL_RGB));
        assert!(sh.cols.size(0) >= 120.0);

        // Paste writes anchored at C4 (row=3, col=2) with pre-existing overlapping merge.
        let mut target = Sheet::new("目标");
        target.merges.merge_range(3, 2, 3, 3);
        let mut tbl_with_merge = tbl.clone();
        tbl_with_merge.merges.push(VisionMerge::new(0, 0, 0, 1));
        let plan = build_paste_writes(&tbl_with_merge, 0, &target, (3, 2), &opts).unwrap();
        assert_eq!(plan.written_cells, 12);
        assert_eq!(plan.merges_added, 1);
        let (removed, added) = plan.intent.merges.as_ref().unwrap();
        assert_eq!(removed, &vec![(3, 2, 3, 3)]);
        assert_eq!(added, &vec![(3, 2, 3, 3)]);
        assert!(plan.intent.clear_added_merge_interiors);
    }
}
