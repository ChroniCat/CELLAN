//! Pure M6-clean engine planners & builders for AI worksheet layout, merges,
//! advanced data operations, and workbook objects (hyperlinks, Excel tables,
//! 52 vector shapes, sparklines, defined names, floating pictures, sheet protection).
//!
//! All functions in this module are strictly read-only with respect to live
//! workbook state (`&Workbook` / `&Sheet`) and return declarative `sheetcore`
//! transaction intents or metadata payloads ready for unified commit/undo/collab
//! execution.

use crate::ai_runtime::patch::spec_action;
use serde_json::Value as JsonValue;
use sheetcore::a1::parse_cell_ignoring_dollar;
use sheetcore::arr::parse_a1_range;
use sheetcore::canvas_sync::{CanvasObjectsPatch, next_stable_textbox_id};
use sheetcore::cf::shift_formula;
use sheetcore::data_tools::{
    ColMode, MAX_SPLIT_OUTPUT_CELLS, SortKey, SortMode, SplitOpts, SplitPastePlan,
    plan_text_to_columns as core_plan_text_to_columns,
};
use sheetcore::display::normalize_cell_line_breaks;
use sheetcore::flashfill::{FlashFillPlan, plan_auto_flash_fill_in_workbook};
use sheetcore::hyperlinks::{
    Hyperlink, lookup as lookup_hyperlink, sync_kind as hyperlink_sync_kind,
};
use sheetcore::input_parse::{
    applies_external_format, parse_cell_input, parse_external_text, value_without_format,
};
use sheetcore::model::{Cell, CellRef, Sheet, Value, Workbook, cell_name, col_label};
use sheetcore::page::{PageSetup, WatermarkConfig};
use sheetcore::protection::SheetProtection;
use sheetcore::row_col_clean::{
    FillRequest, FillStrategy, plan_fill_blanks as core_plan_fill_blanks,
};
use sheetcore::search::{
    CompiledReplace, ReplaceScratch, SearchOpts, SearchOrder, cell_text_at, hits_in_rect,
    hits_in_sheet,
};
use sheetcore::sparkline::{EmptyAs, SparkKind, Sparkline, parse_ref as parse_sparkline_ref};
use sheetcore::style::{CellStyle, format_cell_display, format_value_in};
use sheetcore::subtotal::{SubFn, SubtotalOpts};
use sheetcore::sync::{
    MAX_COLS, MAX_ROWS, MAX_SHORT_TEXT, MAX_THREAD_ENTRY_TEXT_BYTES, SheetMetaKind,
};
use sheetcore::table::totals_fn_code;
use sheetcore::textbox::{ShapeArrowEnd, ShapeKind, ShapeLineDash, TextBox, px_to_emu};
use sheetcore::tx::{
    CellBatchIntent, CellWrite, DefinedNameIntent, PasteCellWrite, PasteRichWrite, PasteStyleWrite,
    SheetPasteIntent, SubtotalIntent, TableIntent,
};
use std::collections::{BTreeMap, BTreeSet};

const MAX_AI_CELL_OP_AREA: u64 = 200_000;
const MAX_CELL_UTF16_UNITS: usize = 32_767;
const MAX_HYPERLINK_TARGET_BYTES: usize = 4_096;
const MAX_HYPERLINK_TOOLTIP_BYTES: usize = 1_024;
const MAX_SPARKLINE_LOCATIONS: u64 = 4_096;
const MAX_HYPERLINK_BATCH: usize = 500;
const AUTOFIT_MIN_COL_PX: f32 = 24.0;
const AUTOFIT_MAX_COL_PX: f32 = 600.0;
const AUTOFIT_MIN_ROW_PX: f32 = 18.0;
const AUTOFIT_MAX_ROW_PX: f32 = 409.0;

// ============================================================================
// Shared pure parsing & formatting helpers
// ============================================================================

fn sheet_at(wb: &Workbook, si: usize) -> Result<&Sheet, String> {
    wb.sheets
        .get(si)
        .ok_or_else(|| format!("目标工作表索引 {si} 不存在"))
}

fn normalize_rect(rect: (u32, u32, u32, u32)) -> Result<(u32, u32, u32, u32), String> {
    let (r1, c1, r2, c2) = (
        rect.0.min(rect.2),
        rect.1.min(rect.3),
        rect.0.max(rect.2),
        rect.1.max(rect.3),
    );
    if r2 >= MAX_ROWS || c2 >= MAX_COLS {
        return Err("单元格区域超出工作表最大边界".into());
    }
    Ok((r1, c1, r2, c2))
}

/// Refuse a write that would leave a table column under its old name, and say
/// which operation renames it.
pub(crate) fn ensure_table_headers_kept<'a>(
    sh: &Sheet,
    writes: impl IntoIterator<Item = (u32, u32, &'a Cell)>,
) -> Result<(), String> {
    let Some((r, c)) = crate::table_growth::changed_header(sh, writes) else {
        return Ok(());
    };
    let table = sh
        .tables
        .iter()
        .find(|t| t.header_row && t.range.0 == r && (t.range.1..=t.range.3).contains(&c))
        .map_or("", |t| t.name.as_str());
    Err(format!(
        "{} 是超级表「{table}」的列标题，直接改写会让列名和公式引用对不上，未写入。\
         请用 table 操作（action=update，rename_column={{col,new_name}}）重命名该列，其余单元格另行写入",
        cell_name(r, c)
    ))
}

/// The same rule for a formula range, which writes every cell it covers.
pub(super) fn ensure_range_avoids_table_headers(
    sh: &Sheet,
    (r1, c1, r2, c2): (u32, u32, u32, u32),
) -> Result<(), String> {
    let formula = Cell { value: Value::Empty, formula: Some("=0".into()) };
    let headers = sh.tables.iter().filter_map(|t| {
        let left = t.range.1.max(c1);
        (t.header_row && (r1..=r2).contains(&t.range.0) && left <= t.range.3.min(c2))
            .then_some((t.range.0, left, &formula))
    });
    ensure_table_headers_kept(sh, headers)
}

fn ensure_paste_headers_kept(sh: &Sheet, intent: &SheetPasteIntent) -> Result<(), String> {
    ensure_table_headers_kept(
        sh,
        intent.writes.iter().filter_map(|w| Some((w.row, w.col, w.cell.as_ref()?))),
    )
}

fn ensure_batch_headers_kept(sh: &Sheet, writes: &[CellWrite]) -> Result<(), String> {
    ensure_table_headers_kept(
        sh,
        writes.iter().filter_map(|w| Some((w.row, w.col, w.cell.as_ref()?))),
    )
}

fn rect_area(rect: (u32, u32, u32, u32)) -> u64 {
    u64::from(rect.2 - rect.0 + 1).saturating_mul(u64::from(rect.3 - rect.1 + 1))
}

fn rect_a1(rect: (u32, u32, u32, u32)) -> String {
    if rect.0 == rect.2 && rect.1 == rect.3 {
        cell_name(rect.0, rect.1)
    } else {
        format!("{}:{}", cell_name(rect.0, rect.1), cell_name(rect.2, rect.3))
    }
}

pub(super) fn parse_col_letters(raw: &str) -> Option<u32> {
    let s = raw.trim().strip_prefix('$').unwrap_or(raw.trim());
    if !(1..=3).contains(&s.len()) || !s.bytes().all(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    let mut col = 0u32;
    for b in s.bytes() {
        col = col * 26 + u32::from(b.to_ascii_uppercase() - b'A') + 1;
    }
    let idx = col.checked_sub(1)?;
    (idx < MAX_COLS).then_some(idx)
}

fn parse_col_json(v: &JsonValue) -> Option<u32> {
    if let Some(s) = v.as_str() {
        if let Some(c) = parse_col_letters(s) {
            return Some(c);
        }
        if let Some((_, c)) = parse_cell_ignoring_dollar(s.trim()) {
            return Some(c);
        }
        return None;
    }
    v.as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .filter(|&c| c < MAX_COLS)
}

fn parse_hex_rgb(raw: &str) -> Option<[u8; 3]> {
    let hex = raw.trim().trim_start_matches('#');
    if hex.len() != 6 || !hex.is_ascii() {
        return None;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
    Some([r, g, b])
}

fn parse_input_to_cell(raw: &str, existing_fmt: &str, sys: sheetcore::model::DateSystem) -> Cell {
    if existing_fmt.trim() != "@"
        && let Some(body) = raw.strip_prefix('=')
        && !body.trim().is_empty()
    {
        return Cell {
            value: Value::Empty,
            formula: Some(raw.into()),
        };
    }
    let parsed = parse_cell_input(raw, existing_fmt, sys);
    Cell {
        value: parsed.value,
        formula: None,
    }
}

fn style_write_preserving_prot(
    wb: &Workbook,
    orig_sid: u16,
    target_sid: u16,
    preserve_prot: bool,
) -> Option<PasteStyleWrite> {
    if !preserve_prot {
        return (orig_sid != target_sid).then_some(PasteStyleWrite::Id(target_sid));
    }
    if orig_sid == target_sid {
        return None;
    }
    let orig = wb.styles.get(orig_sid);
    let target = wb.styles.get(target_sid);
    let mut next = target.clone();
    next.locked = orig.locked;
    next.hidden = orig.hidden;
    let target_quote = wb.styles.quote_of(target_sid);
    let orig_quote = wb.styles.quote_of(orig_sid);
    if *orig == next
        && orig_quote == target_quote
        && wb.styles.theme_of(orig_sid) == wb.styles.theme_of(target_sid)
    {
        return None;
    }
    Some(PasteStyleWrite::Style {
        style: next,
        quote_prefix: target_quote,
    })
}

fn has_filter_button_at(
    sh: &Sheet,
    merge: Option<(u32, u32, u32, u32)>,
    r: u32,
    c: u32,
) -> bool {
    if sh.filter.is_none() && sh.tables.is_empty() {
        return false;
    }
    let merge_bottom = merge.map_or(r, |(_, _, mr2, _)| mr2);
    sh.filters().any(|f| {
        (f.range.0 == r || (r < f.range.0 && f.range.0 <= merge_bottom))
            && c >= f.range.1
            && c <= f.range.3
    })
}

// ============================================================================
// A. Headless AutoFit Calculator (no egui::Context required)
// ============================================================================

#[inline]
fn char_width_units(ch: char) -> f32 {
    match ch {
        ' ' | '\t' => 0.55,
        'i' | 'l' | 'I' | '1' | '.' | ',' | ':' | ';' | '!' | '|' | '\'' | '`' | '(' | ')'
        | '[' | ']' | 't' | 'f' | 'r' | 'j' => 0.72,
        'W' | 'M' | 'm' | 'w' | '@' | '%' | '&' => 1.35,
        c if c.is_ascii() => 1.0,
        c if (c as u32) >= 0x2E80 => 2.0,
        _ => 1.15,
    }
}

#[inline]
fn style_eff_px(font_pt: f32, vert_align: u8) -> f32 {
    let pt = if font_pt.is_finite() && font_pt > 0.0 {
        font_pt
    } else {
        11.0
    };
    let base = (pt * 4.0 / 3.0).max(5.0);
    if vert_align != 0 {
        (base * 0.70).max(5.0)
    } else {
        base
    }
}

#[inline]
fn char_px(ch: char, eff_px: f32, bold: bool) -> f32 {
    let bold_scale = if bold { 1.08 } else { 1.0 };
    char_width_units(ch) * 0.52 * eff_px * bold_scale
}

fn measure_text_max_line_px(text: &str, eff_px: f32, bold: bool) -> f32 {
    let mut best = 0.0f32;
    for line in text.split('\n') {
        let mut w = 0.0f32;
        for ch in line.chars() {
            if ch != '\r' {
                w += char_px(ch, eff_px, bold);
            }
        }
        best = best.max(w);
    }
    best
}

fn count_wrapped_lines(text: &str, max_w: f32, eff_px: f32, bold: bool) -> usize {
    let limit = max_w.max(8.0);
    let mut total = 0usize;
    for para in text.split('\n') {
        let para = para.trim_end_matches('\r');
        if para.is_empty() {
            total += 1;
            continue;
        }
        let mut lines = 1usize;
        let mut cur_w = 0.0f32;
        let mut chars = para.chars().peekable();
        while let Some(&ch) = chars.peek() {
            if ch == ' ' || ch == '\t' {
                chars.next();
                let sp = char_px(ch, eff_px, bold);
                if cur_w > 0.0 && cur_w + sp > limit {
                    lines += 1;
                    cur_w = 0.0;
                } else {
                    cur_w += sp;
                }
                continue;
            }
            if (ch as u32) >= 0x2E80 {
                chars.next();
                let cw = char_px(ch, eff_px, bold);
                if cur_w > 0.0 && cur_w + cw > limit {
                    lines += 1;
                    cur_w = cw;
                } else {
                    cur_w += cw;
                }
                continue;
            }
            let mut word_w = 0.0f32;
            let mut word_chars = Vec::new();
            while let Some(&wc) = chars.peek() {
                if wc == ' ' || wc == '\t' || (wc as u32) >= 0x2E80 {
                    break;
                }
                chars.next();
                let cw = char_px(wc, eff_px, bold);
                word_w += cw;
                word_chars.push(cw);
            }
            if cur_w > 0.0 && cur_w + word_w > limit {
                lines += 1;
                cur_w = 0.0;
            }
            if cur_w + word_w <= limit {
                cur_w += word_w;
            } else {
                for cw in word_chars {
                    if cur_w > 0.0 && cur_w + cw > limit {
                        lines += 1;
                        cur_w = cw;
                    } else {
                        cur_w += cw;
                    }
                }
            }
        }
        total += lines;
    }
    total.max(1)
}

fn measure_cell_width_px(wb: &Workbook, sh: &Sheet, r: u32, c: u32, st: &CellStyle) -> Option<f32> {
    let base_pt = if st.size > 0.0 { st.size } else { 11.0 };
    let eff_px = style_eff_px(base_pt, st.vert_align);
    let line_h = (eff_px * 1.32).max(16.0);
    let mut text_w = 0.0f32;
    let mut max_char_w = 0.0f32;

    if !sh.rich.is_empty()
        && let Some(runs) = sh.rich.get(&(r, c))
        && !runs.is_empty()
    {
        let mut cur_line_w = 0.0f32;
        let mut any_char = false;
        for run in runs {
            let plain = run.is_plain();
            let va = if plain { st.vert_align } else { run.vert_align };
            let r_eff = style_eff_px(run.size.unwrap_or(base_pt), va);
            let rb = if plain { st.bold } else { run.bold };
            for ch in run.text.chars() {
                if ch == '\r' {
                    continue;
                }
                if ch == '\n' {
                    text_w = text_w.max(cur_line_w);
                    cur_line_w = 0.0;
                } else {
                    any_char = true;
                    let cw = char_px(ch, r_eff, rb);
                    cur_line_w += cw;
                    max_char_w = max_char_w.max(cw);
                }
            }
        }
        if !any_char {
            return None;
        }
        text_w = text_w.max(cur_line_w);
    } else {
        let mut disp = format_cell_display(sh, &wb.styles, wb.date_system, r, c);
        if disp.is_empty() {
            return None;
        }
        normalize_cell_line_breaks(&mut disp, st.wrap);
        if st.vertical_text {
            for ch in disp.chars() {
                if ch != '\r' && ch != '\n' {
                    max_char_w = max_char_w.max(char_px(ch, eff_px, st.bold));
                }
            }
            text_w = max_char_w;
        } else {
            text_w = measure_text_max_line_px(&disp, eff_px, st.bold);
        }
    }

    let content_w = if st.vertical_text {
        max_char_w.max(eff_px)
    } else if st.rotation != 0 {
        let rad = (f32::from(st.rotation)).to_radians();
        text_w * rad.cos().abs() + line_h * rad.sin().abs()
    } else {
        text_w
    };
    let indent_px = f32::from(st.indent) * 12.0;
    let filter_px = if has_filter_button_at(sh, None, r, c) {
        18.0
    } else {
        0.0
    };
    Some(content_w + indent_px + filter_px + 14.0)
}

fn measure_cell_height_px(
    wb: &Workbook,
    sh: &Sheet,
    r: u32,
    c: u32,
    st: &CellStyle,
    merge: Option<(u32, u32, u32, u32)>,
    widths: &BTreeMap<u32, f32>,
) -> Option<f32> {
    let width = |col: u32| widths.get(&col).copied().unwrap_or_else(|| sh.cols.size(col)).max(0.0);
    let raw_w = match merge {
        Some((_, mc1, _, mc2)) if mc2 > mc1 => (mc1..=mc2)
            .filter(|mc| !sh.hidden_cols.contains(mc))
            .map(width)
            .sum::<f32>(),
        _ => {
            if sh.hidden_cols.contains(&c) {
                0.0
            } else {
                width(c)
            }
        }
    };
    if raw_w <= 0.0 {
        return None;
    }

    let base_pt = if st.size > 0.0 { st.size } else { 11.0 };
    let eff_px = style_eff_px(base_pt, st.vert_align);
    let indent_px = f32::from(st.indent) * 12.0;
    let filter_px = if has_filter_button_at(sh, merge, r, c) {
        18.0
    } else {
        0.0
    };
    let wrap_max_w = (raw_w - 10.0 - indent_px - filter_px).max(12.0);

    if !st.vertical_text
        && st.rotation == 0
        && !sh.rich.is_empty()
        && let Some(runs) = sh.rich.get(&(r, c))
        && !runs.is_empty()
    {
        let mut max_run_px = eff_px;
        let mut any_bold = st.bold;
        let mut combined = String::new();
        for run in runs {
            let plain = run.is_plain();
            let va = if plain { st.vert_align } else { run.vert_align };
            let r_eff = style_eff_px(run.size.unwrap_or(base_pt), va);
            max_run_px = max_run_px.max(r_eff);
            if if plain { st.bold } else { run.bold } {
                any_bold = true;
            }
            combined.push_str(&run.text);
        }
        if combined.is_empty() {
            return None;
        }
        normalize_cell_line_breaks(&mut combined, st.wrap);
        let lines = if st.wrap {
            count_wrapped_lines(&combined, wrap_max_w, max_run_px, any_bold)
        } else {
            combined.split('\n').count().max(1)
        };
        let line_h = (max_run_px * 1.32).max(16.0);
        return Some(lines as f32 * line_h + 6.0);
    }

    let mut disp = format_cell_display(sh, &wb.styles, wb.date_system, r, c);
    if disp.is_empty() {
        return None;
    }
    normalize_cell_line_breaks(&mut disp, st.wrap);
    let line_h = (eff_px * 1.32).max(16.0);
    if st.vertical_text {
        let count = disp.chars().filter(|&ch| ch != '\r' && ch != '\n').count().max(1);
        return Some(count as f32 * line_h + 6.0);
    }
    if st.rotation != 0 {
        let rad = (f32::from(st.rotation)).to_radians();
        let text_w = measure_text_max_line_px(&disp, eff_px, st.bold);
        return Some(text_w * rad.sin().abs() + line_h * rad.cos().abs() + 6.0);
    }
    let lines = if st.wrap {
        count_wrapped_lines(&disp, wrap_max_w, eff_px, st.bold)
    } else {
        disp.split('\n').count().max(1)
    };
    Some(lines as f32 * line_h + 6.0)
}

/// Headless AutoFit column width calculator (no `egui::Context` required).
/// Skips filter-hidden rows and multi-column horizontal merges.
pub(super) fn plan_autofit_cols(wb: &Workbook, si: usize, cols: &[u32]) -> Vec<(u32, f32)> {
    let Some(sh) = wb.sheets.get(si) else {
        return Vec::new();
    };
    let Some((ur1, _, ur2, _)) = sh.used_bounds() else {
        return Vec::new();
    };
    let mut target_cols: Vec<u32> = cols.iter().copied().filter(|&c| c < MAX_COLS).collect();
    target_cols.sort_unstable();
    target_cols.dedup();
    let has_hidden_filter = !sh.hidden_rows.is_empty();
    let has_hidden_user = !sh.hidden_rows_user.is_empty();
    let has_merges = !sh.merges.is_empty();
    let mut out = Vec::with_capacity(target_cols.len());

    for c in target_cols {
        let mut best = 0.0f32;
        for (pos, view) in sh.iter_rect_views((ur1, c, ur2, c)) {
            if view.is_blank() {
                continue;
            }
            if (has_hidden_filter && sh.hidden_rows.contains(&pos.row))
                || (has_hidden_user && sh.hidden_rows_user.contains(&pos.row))
            {
                continue;
            }
            if has_merges
                && let Some((_, mc1, _, mc2)) = sh.merge_at(pos.row, c)
                && mc2 > mc1
            {
                continue;
            }
            let st = wb.styles.get(sh.style_of(pos.row, c));
            if let Some(w) = measure_cell_width_px(wb, sh, pos.row, c, st) {
                best = best.max(w);
            }
        }
        if best > 0.0 {
            out.push((c, best.ceil().clamp(AUTOFIT_MIN_COL_PX, AUTOFIT_MAX_COL_PX)));
        }
    }
    out
}

/// Headless AutoFit row height calculator (no `egui::Context` required).
/// Accounts for `CellStyle::size`, bold, indent, rich-text runs, and wrap-text line breaks.
/// `widths` are columns the same step resizes, so text wraps at the width it will have.
pub(super) fn plan_autofit_rows(
    wb: &Workbook,
    si: usize,
    rows: &[u32],
    widths: &BTreeMap<u32, f32>,
) -> Vec<(u32, f32)> {
    let Some(sh) = wb.sheets.get(si) else {
        return Vec::new();
    };
    let Some((_, uc1, _, uc2)) = sh.used_bounds() else {
        return Vec::new();
    };
    let mut target_rows: Vec<u32> = rows.iter().copied().filter(|&r| r < MAX_ROWS).collect();
    target_rows.sort_unstable();
    target_rows.dedup();
    let has_hidden_filter = !sh.hidden_rows.is_empty();
    let has_hidden_user = !sh.hidden_rows_user.is_empty();
    let has_merges = !sh.merges.is_empty();
    let mut out = Vec::with_capacity(target_rows.len());

    for r in target_rows {
        if (has_hidden_filter && sh.hidden_rows.contains(&r))
            || (has_hidden_user && sh.hidden_rows_user.contains(&r))
        {
            continue;
        }
        let mut best = 0.0f32;
        for (pos, view) in sh.iter_rect_views((r, uc1, r, uc2)) {
            if view.is_blank() {
                continue;
            }
            let merge = has_merges.then(|| sh.merge_at(r, pos.col)).flatten();
            if let Some((mr1, mc1, mr2, _)) = merge
                && (mr2 > mr1 || (r, pos.col) != (mr1, mc1))
            {
                continue;
            }
            let st = wb.styles.get(sh.style_of(r, pos.col));
            if let Some(h) = measure_cell_height_px(wb, sh, r, pos.col, st, merge, widths) {
                best = best.max(h);
            }
        }
        if best > 0.0 {
            out.push((r, best.ceil().clamp(AUTOFIT_MIN_ROW_PX, AUTOFIT_MAX_ROW_PX)));
        }
    }
    out
}

// ============================================================================
// B. PageSetup & View Meta Builder
// ============================================================================

fn parse_paper_size(v: &JsonValue) -> Result<u16, String> {
    if let Some(n) = v.as_u64() {
        let code = u16::try_from(n).map_err(|_| "paper 纸张编号超出范围".to_string())?;
        if code == 0 {
            return Err("paper 纸张编号必须大于 0".into());
        }
        return Ok(code);
    }
    if let Some(s) = v.as_str() {
        let norm = s.trim().to_ascii_lowercase();
        let code = match norm.as_str() {
            "a4" => 9,
            "a3" => 8,
            "a5" => 11,
            "a6" => 70,
            "b4" | "b4 jis" => 12,
            "b5" | "b5 jis" => 13,
            "letter" => 1,
            "tabloid" => 3,
            "ledger" => 4,
            "legal" => 5,
            "statement" => 6,
            "executive" => 7,
            _ => return Err(format!("不支持的纸张类型 '{s}'")),
        };
        return Ok(code);
    }
    Err("paper 必须为纸张编号或名称（如 A4 / A3 / Letter）".into())
}

fn parse_title_rows(v: &JsonValue) -> Result<Option<(u32, u32)>, String> {
    if v.is_null() {
        return Ok(None);
    }
    if let Some(arr) = v.as_array() {
        if arr.len() != 2 {
            return Err("title_rows 数组必须包含 2 个 1-based 行号 [r1, r2]".into());
        }
        let r1 = arr[0]
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .filter(|&n| n >= 1 && n <= MAX_ROWS)
            .ok_or_else(|| "title_rows 起始行号无效（应为 1..=1048576）".to_string())?;
        let r2 = arr[1]
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .filter(|&n| n >= 1 && n <= MAX_ROWS)
            .ok_or_else(|| "title_rows 结束行号无效（应为 1..=1048576）".to_string())?;
        let (lo, hi) = (r1.min(r2) - 1, r1.max(r2) - 1);
        return Ok(Some((lo, hi)));
    }
    if let Some(s) = v.as_str() {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        let (a, b) = trimmed.split_once(':').unwrap_or((trimmed, trimmed));
        let parse_r = |tok: &str| -> Option<u32> {
            let t = tok.trim().strip_prefix('$').unwrap_or(tok.trim());
            let r = t.parse::<u32>().ok()?;
            (1..=MAX_ROWS).contains(&r).then_some(r - 1)
        };
        let r1 = parse_r(a).ok_or_else(|| format!("title_rows 格式无效: {s}"))?;
        let r2 = parse_r(b).ok_or_else(|| format!("title_rows 格式无效: {s}"))?;
        return Ok(Some((r1.min(r2), r1.max(r2))));
    }
    Err("title_rows 必须为 [r1, r2]、\"1:2\" 或 null".into())
}

fn parse_title_cols(v: &JsonValue) -> Result<Option<(u32, u32)>, String> {
    if v.is_null() {
        return Ok(None);
    }
    if let Some(s) = v.as_str() {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        let (a, b) = trimmed.split_once(':').unwrap_or((trimmed, trimmed));
        let c1 = parse_col_letters(a).ok_or_else(|| format!("title_cols 列标无效: {s}"))?;
        let c2 = parse_col_letters(b).ok_or_else(|| format!("title_cols 列标无效: {s}"))?;
        return Ok(Some((c1.min(c2), c1.max(c2))));
    }
    if let Some(arr) = v.as_array() {
        if arr.len() != 2 {
            return Err("title_cols 数组必须包含 2 项 [c1, c2]".into());
        }
        let parse_item = |item: &JsonValue| -> Result<u32, String> {
            if let Some(s) = item.as_str() {
                return parse_col_letters(s)
                    .ok_or_else(|| format!("title_cols 列标无效: {s}"));
            }
            item.as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .filter(|&n| n >= 1 && n <= MAX_COLS)
                .map(|n| n - 1)
                .ok_or_else(|| "title_cols 数字列号应为 1..=16384".to_string())
        };
        let c1 = parse_item(&arr[0])?;
        let c2 = parse_item(&arr[1])?;
        return Ok(Some((c1.min(c2), c1.max(c2))));
    }
    Err("title_cols 必须为 [c1, c2]、\"A:B\" 或 null".into())
}

fn parse_print_comments(v: &JsonValue) -> Result<u8, String> {
    if let Some(n) = v.as_u64() {
        return match n {
            0..=2 => Ok(n as u8),
            _ => Err("print_comments 必须为 0/1/2".into()),
        };
    }
    if let Some(s) = v.as_str() {
        return match s.trim().to_ascii_lowercase().as_str() {
            "none" | "off" => Ok(0),
            "at_end" | "atend" | "end" => Ok(1),
            "as_displayed" | "asdisplayed" | "inplace" => Ok(2),
            _ => Err(format!("不支持的 print_comments 值 '{s}'")),
        };
    }
    Err("print_comments 格式无效".into())
}

fn parse_print_errors(v: &JsonValue) -> Result<u8, String> {
    if let Some(n) = v.as_u64() {
        return match n {
            0..=3 => Ok(n as u8),
            _ => Err("print_errors 必须为 0/1/2/3".into()),
        };
    }
    if let Some(s) = v.as_str() {
        return match s.trim().to_ascii_lowercase().as_str() {
            "displayed" | "value" => Ok(0),
            "blank" | "empty" => Ok(1),
            "dash" | "--" => Ok(2),
            "na" | "#n/a" => Ok(3),
            _ => Err(format!("不支持的 print_errors 值 '{s}'")),
        };
    }
    Err("print_errors 格式无效".into())
}

fn apply_margins(margins: &mut [f32; 6], v: &JsonValue) -> Result<(), String> {
    let check_margin = |x: f64, name: &str| -> Result<f32, String> {
        let f = x as f32;
        if !f.is_finite() || !(0.0..=20.0).contains(&f) {
            return Err(format!("页边距 {name} 超出合法范围 (0..=20 英寸)"));
        }
        Ok(f)
    };
    if let Some(arr) = v.as_array() {
        if arr.len() != 4 && arr.len() != 6 {
            return Err("margins 数组长度须为 4 或 6 [left, right, top, bottom, (header, footer)]".into());
        }
        for (i, item) in arr.iter().enumerate() {
            let val = item
                .as_f64()
                .ok_or_else(|| format!("margins[{i}] 必须为数字"))?;
            margins[i] = check_margin(val, &format!("margins[{i}]"))?;
        }
        return Ok(());
    }
    if let Some(obj) = v.as_object() {
        for (key, idx) in [
            ("left", 0),
            ("right", 1),
            ("top", 2),
            ("bottom", 3),
            ("header", 4),
            ("footer", 5),
        ] {
            if let Some(val) = obj.get(key) {
                let n = val
                    .as_f64()
                    .ok_or_else(|| format!("margins.{key} 必须为数字"))?;
                margins[idx] = check_margin(n, key)?;
            }
        }
        return Ok(());
    }
    Err("margins 必须为数字数组或对象".into())
}

fn apply_watermark(wm: &mut WatermarkConfig, v: &JsonValue) -> Result<(), String> {
    if v.is_null() {
        *wm = WatermarkConfig::default();
        return Ok(());
    }
    let Some(obj) = v.as_object() else {
        return Err("watermark 必须为对象或 null".into());
    };
    if let Some(text) = obj.get("text") {
        let Some(s) = text.as_str() else {
            return Err("watermark.text 必须为字符串".into());
        };
        if s.len() > 256 {
            return Err("watermark.text 长度不能超过 256 字节".into());
        }
        wm.text = s.to_owned();
    }
    if let Some(sz) = obj.get("font_size") {
        let n = sz
            .as_f64()
            .ok_or_else(|| "watermark.font_size 必须为数字".to_string())? as f32;
        if !n.is_finite() {
            return Err("watermark.font_size 无效".into());
        }
        wm.font_size = n.clamp(8.0, 200.0);
    }
    if let Some(ang) = obj.get("angle_deg") {
        let n = ang
            .as_f64()
            .ok_or_else(|| "watermark.angle_deg 必须为数字".to_string())? as f32;
        if !n.is_finite() {
            return Err("watermark.angle_deg 无效".into());
        }
        wm.angle_deg = n.clamp(-180.0, 180.0);
    }
    if let Some(c) = obj.get("color_hex") {
        let Some(s) = c.as_str() else {
            return Err("watermark.color_hex 必须为十六进制颜色字符串".into());
        };
        wm.color = parse_hex_rgb(s).ok_or_else(|| format!("无效的水印颜色: {s}"))?;
    }
    if let Some(op) = obj.get("opacity") {
        let n = op
            .as_f64()
            .ok_or_else(|| "watermark.opacity 必须为数字".to_string())? as f32;
        if !n.is_finite() {
            return Err("watermark.opacity 无效".into());
        }
        wm.opacity = n.clamp(0.0, 1.0);
    }
    if let Some(tiled) = obj.get("tiled") {
        wm.tiled = tiled
            .as_bool()
            .ok_or_else(|| "watermark.tiled 必须为布尔值".to_string())?;
    }
    Ok(())
}

/// Build a Gen-6 CAS `SheetMetaKind::PageSetup` by applying partial fields from `spec`
/// onto a clone of `sh.page`.
pub(super) fn build_page_setup_meta(sh: &Sheet, spec: &JsonValue) -> Result<SheetMetaKind, String> {
    let Some(obj) = spec.as_object() else {
        return Err("页面设置参数必须为 JSON 对象".into());
    };
    let before: PageSetup = sh.page.clone();
    let mut after: PageSetup = sh.page.clone();

    if let Some(v) = obj.get("landscape") {
        after.landscape = v
            .as_bool()
            .ok_or_else(|| "landscape 必须为布尔值".to_string())?;
    } else if let Some(v) = obj.get("orientation") {
        let s = v
            .as_str()
            .ok_or_else(|| "orientation 必须为 \"landscape\" 或 \"portrait\"".to_string())?;
        after.landscape = match s.trim().to_ascii_lowercase().as_str() {
            "landscape" | "横向" => true,
            "portrait" | "纵向" => false,
            _ => return Err(format!("不支持的页面方向 orientation '{s}'")),
        };
    }
    if let Some(v) = obj.get("paper").or_else(|| obj.get("paper_size")) {
        after.paper = parse_paper_size(v)?;
    }
    if let Some(v) = obj.get("scale") {
        let sc = v
            .as_u64()
            .and_then(|n| u16::try_from(n).ok())
            .ok_or_else(|| "scale 必须为 10..=400 整数".to_string())?;
        after.scale = sc.clamp(10, 400);
        // A page fits or scales, never both. Asking for a scale alone picks the scale.
        if ["fit_to_page", "fit_width", "fit_to_wide", "fit_height", "fit_to_tall"]
            .iter()
            .all(|key| obj.get(*key).is_none_or(JsonValue::is_null))
        {
            after.fit_to_page = false;
        }
    }
    if let Some(v) = obj.get("fit_to_page") {
        after.fit_to_page = v
            .as_bool()
            .ok_or_else(|| "fit_to_page 必须为布尔值".to_string())?;
    }
    if let Some(v) = obj.get("fit_width").or_else(|| obj.get("fit_to_wide")) {
        after.fit_width = v
            .as_u64()
            .and_then(|n| u16::try_from(n).ok())
            .ok_or_else(|| "fit_width 必须为非负整数".to_string())?;
        if after.fit_width > 0 && !obj.contains_key("fit_to_page") {
            after.fit_to_page = true;
        }
    }
    if let Some(v) = obj.get("fit_height").or_else(|| obj.get("fit_to_tall")) {
        after.fit_height = v
            .as_u64()
            .and_then(|n| u16::try_from(n).ok())
            .ok_or_else(|| "fit_height 必须为非负整数".to_string())?;
        if after.fit_height > 0 && !obj.contains_key("fit_to_page") {
            after.fit_to_page = true;
        }
    }
    if let Some(v) = obj.get("margins") {
        apply_margins(&mut after.margins, v)?;
    }
    if let Some(v) = obj.get("gridlines") {
        after.gridlines = v
            .as_bool()
            .ok_or_else(|| "gridlines 必须为布尔值".to_string())?;
    }
    if let Some(v) = obj.get("headings") {
        after.headings = v
            .as_bool()
            .ok_or_else(|| "headings 必须为布尔值".to_string())?;
    }
    if let Some(v) = obj.get("center_h") {
        after.center_h = v
            .as_bool()
            .ok_or_else(|| "center_h 必须为布尔值".to_string())?;
    }
    if let Some(v) = obj.get("center_v") {
        after.center_v = v
            .as_bool()
            .ok_or_else(|| "center_v 必须为布尔值".to_string())?;
    }
    if let Some(v) = obj.get("header") {
        after.header = v
            .as_str()
            .ok_or_else(|| "header 必须为字符串".to_string())?
            .to_owned();
    }
    if let Some(v) = obj.get("footer") {
        after.footer = v
            .as_str()
            .ok_or_else(|| "footer 必须为字符串".to_string())?
            .to_owned();
    }
    let mut touched_first_hf = false;
    if let Some(v) = obj.get("first_header") {
        after.first_header = v
            .as_str()
            .ok_or_else(|| "first_header 必须为字符串".to_string())?
            .to_owned();
        if !after.first_header.is_empty() {
            touched_first_hf = true;
        }
    }
    if let Some(v) = obj.get("first_footer") {
        after.first_footer = v
            .as_str()
            .ok_or_else(|| "first_footer 必须为字符串".to_string())?
            .to_owned();
        if !after.first_footer.is_empty() {
            touched_first_hf = true;
        }
    }
    if let Some(v) = obj.get("different_first_page") {
        after.different_first_page = v
            .as_bool()
            .ok_or_else(|| "different_first_page 必须为布尔值".to_string())?;
    } else if touched_first_hf {
        after.different_first_page = true;
    }

    let mut touched_even_hf = false;
    if let Some(v) = obj.get("even_header") {
        after.even_header = v
            .as_str()
            .ok_or_else(|| "even_header 必须为字符串".to_string())?
            .to_owned();
        if !after.even_header.is_empty() {
            touched_even_hf = true;
        }
    }
    if let Some(v) = obj.get("even_footer") {
        after.even_footer = v
            .as_str()
            .ok_or_else(|| "even_footer 必须为字符串".to_string())?
            .to_owned();
        if !after.even_footer.is_empty() {
            touched_even_hf = true;
        }
    }
    if let Some(v) = obj.get("different_odd_even") {
        after.different_odd_even = v
            .as_bool()
            .ok_or_else(|| "different_odd_even 必须为布尔值".to_string())?;
    } else if touched_even_hf {
        after.different_odd_even = true;
    }

    if let Some(v) = obj.get("print_area") {
        if v.is_null() {
            after.print_area = None;
            after.print_area_union.clear();
        } else if let Some(s) = v.as_str() {
            let t = s.trim();
            if t.is_empty() {
                after.print_area = None;
            } else {
                let rect = parse_a1_range(t)
                    .ok_or_else(|| format!("print_area 区域格式无效: {s}"))?;
                after.print_area = Some(rect);
            }
            after.print_area_union.clear();
        } else {
            return Err("print_area 必须为 A1 区域字符串或 null".into());
        }
    }
    if let Some(v) = obj.get("title_rows") {
        after.title_rows = parse_title_rows(v)?;
    }
    if let Some(v) = obj.get("title_cols") {
        after.title_cols = parse_title_cols(v)?;
    }
    if let Some(v) = obj.get("page_order_over_then_down") {
        after.page_order_over_then_down = v
            .as_bool()
            .ok_or_else(|| "page_order_over_then_down 必须为布尔值".to_string())?;
    }
    if let Some(v) = obj.get("first_page_number") {
        after.first_page_number = if v.is_null() {
            None
        } else {
            let n = v
                .as_u64()
                .and_then(|x| u32::try_from(x).ok())
                .filter(|&x| x >= 1)
                .ok_or_else(|| "first_page_number 必须为正整数或 null".to_string())?;
            Some(n)
        };
    }
    if let Some(v) = obj.get("black_and_white") {
        after.black_and_white = v
            .as_bool()
            .ok_or_else(|| "black_and_white 必须为布尔值".to_string())?;
    }
    if let Some(v) = obj.get("draft") {
        after.draft = v
            .as_bool()
            .ok_or_else(|| "draft 必须为布尔值".to_string())?;
    }
    if let Some(v) = obj.get("print_comments") {
        after.print_comments = parse_print_comments(v)?;
    }
    if let Some(v) = obj.get("print_errors") {
        after.print_errors = parse_print_errors(v)?;
    }
    if let Some(v) = obj.get("watermark") {
        apply_watermark(&mut after.watermark, v)?;
    }

    Ok(SheetMetaKind::PageSetup {
        before: Box::new(before),
        after: Box::new(after),
    })
}

/// Build a Gen-6 `SheetMetaKind::SheetView` if gridlines or headings visibility changes.
pub(super) fn build_sheet_view_meta(
    sh: &Sheet,
    show_gridlines: Option<bool>,
    show_headings: Option<bool>,
) -> Option<SheetMetaKind> {
    let next_gridlines = show_gridlines.unwrap_or(sh.show_gridlines);
    let next_headings = show_headings.unwrap_or(sh.show_headings);
    if next_gridlines == sh.show_gridlines && next_headings == sh.show_headings {
        return None;
    }
    Some(SheetMetaKind::SheetView {
        show_gridlines: next_gridlines,
        show_headings: next_headings,
    })
}

// ============================================================================
// C. Merge / Unmerge / Clear Formats Planners
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MergeMode {
    MergeCells,
    MergeAcross,
    MergeContents,
    UnmergeCells,
    UnmergeAndFill,
}

impl MergeMode {
    pub(super) fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "merge" | "merge_cells" => Ok(Self::MergeCells),
            "merge_across" => Ok(Self::MergeAcross),
            "merge_contents" | "merge_content" => Ok(Self::MergeContents),
            "unmerge" | "unmerge_cells" => Ok(Self::UnmergeCells),
            "unmerge_and_fill" | "unmerge_fill" => Ok(Self::UnmergeAndFill),
            other => Err(format!("不支持的合并模式 '{other}'")),
        }
    }
}

/// Plan a merge or unmerge operation with an explicit separator for `MergeMode::MergeContents`.
pub(super) fn plan_merge_rect_with_sep(
    wb: &Workbook,
    si: usize,
    rect: (u32, u32, u32, u32),
    mode: MergeMode,
    separator: &str,
) -> Result<(SheetPasteIntent, usize, String), String> {
    let plan = plan_merge_rect(wb, si, rect, mode, separator)?;
    let sh = sheet_at(wb, si)?;
    ensure_paste_headers_kept(sh, &plan.0)?;
    if let Some((removed, added)) = &plan.0.merges {
        for &rect in added {
            ensure_range_avoids_table_headers(sh, rect)?;
        }
        // Part of an array formula cannot be emptied or overwritten on its own.
        if sh.arrays.iter().any(|&(_, (a, b, c, d))| {
            removed.iter().chain(added).any(|&(r1, c1, r2, c2)| {
                a.min(c) <= r2 && r1 <= a.max(c) && b.min(d) <= c2 && c1 <= b.max(d)
            })
        }) {
            return Err("不能对包含数组公式的区域执行合并或取消合并".into());
        }
    }
    Ok(plan)
}

fn plan_merge_rect(
    wb: &Workbook,
    si: usize,
    rect: (u32, u32, u32, u32),
    mode: MergeMode,
    sep: &str,
) -> Result<(SheetPasteIntent, usize, String), String> {
    let sh = sheet_at(wb, si)?;
    let rect = normalize_rect(rect)?;
    let (r1, c1, r2, c2) = rect;
    let span = rect_a1(rect);
    let overlaps = sh.merges.overlapping_rect(r1, c1, r2, c2);
    let has_hidden_filter = !sh.hidden_rows.is_empty();
    let preserve_prot = sh.protection.as_ref().is_some_and(|p| p.sheet);
    let mut intent = SheetPasteIntent::new(si);

    match mode {
        MergeMode::MergeCells => {
            if r1 == r2 && c1 == c2 {
                return Err("合并单元格至少需要选择 2 个单元格".into());
            }
            if rect_area(rect) > MAX_AI_CELL_OP_AREA {
                return Err("合并单元格区域超过 20 万格上限".into());
            }
            if has_hidden_filter
                && (sh.hidden_rows.intersects_range(r1, r2)
                    || overlaps
                        .iter()
                        .any(|&(mr1, _, mr2, _)| sh.hidden_rows.intersects_range(mr1, mr2)))
            {
                return Err("所选区域包含筛选隐藏行或跨越筛选隐藏行的合并单元格，请先清除筛选后再合并".into());
            }
            if overlaps.as_slice() == [rect] {
                return Err(format!("{span} 已经是合并单元格"));
            }
            let mut cleared = 0usize;
            for (pos, view) in sh.iter_rect_views(rect) {
                if (pos.row, pos.col) != (r1, c1) && !view.is_blank() {
                    cleared += 1;
                }
            }
            for &(rr, cc) in sh.rich.keys() {
                if (r1..=r2).contains(&rr) && (c1..=c2).contains(&cc) && (rr, cc) != (r1, c1) {
                    intent.writes.push(PasteCellWrite {
                        row: rr,
                        col: cc,
                        cell: None,
                        dynamic: None,
                        style: None,
                        rich: PasteRichWrite::Clear,
                    });
                }
            }
            intent.merges = Some((overlaps, vec![rect]));
            intent.clear_added_merge_interiors = true;
            let preview = if cleared > 0 {
                format!("合并单元格 {span}（保留左上角，清空其余 {cleared} 个非空单元格）")
            } else {
                format!("合并单元格 {span}")
            };
            Ok((intent, cleared, preview))
        }
        MergeMode::MergeAcross => {
            if c1 == c2 {
                return Err("跨列合并至少需要选择 2 列".into());
            }
            if rect_area(rect) > MAX_AI_CELL_OP_AREA {
                return Err("跨列合并区域超过 20 万格上限".into());
            }
            let visible_rows: Vec<u32> = if has_hidden_filter {
                (r1..=r2)
                    .filter(|r| !sh.hidden_rows.contains(r))
                    .collect()
            } else {
                (r1..=r2).collect()
            };
            if visible_rows.is_empty() {
                return Err("所选区域内没有可见行（筛选隐藏行已保留）".into());
            }
            let added: Vec<(u32, u32, u32, u32)> =
                visible_rows.iter().map(|&r| (r, c1, r, c2)).collect();
            let mut vis_overlaps: Vec<(u32, u32, u32, u32)> = Vec::new();
            if !sh.merges.is_empty() {
                for &(vr, vc1, _, vc2) in &added {
                    vis_overlaps.extend(sh.merges.overlapping_rect(vr, vc1, vr, vc2));
                }
                vis_overlaps.sort_unstable();
                vis_overlaps.dedup();
            }
            if has_hidden_filter
                && vis_overlaps
                    .iter()
                    .any(|&(mr1, _, mr2, _)| sh.hidden_rows.intersects_range(mr1, mr2))
            {
                return Err("所选区域包含跨越筛选隐藏行的合并单元格，请先清除筛选后再跨列合并".into());
            }
            if vis_overlaps == added {
                return Err(format!("{span} 各可见行已处于跨列合并状态"));
            }
            let mut cleared = 0usize;
            for (pos, view) in sh.iter_rect_views(rect) {
                if has_hidden_filter && sh.hidden_rows.contains(&pos.row) {
                    continue;
                }
                if pos.col != c1 && !view.is_blank() {
                    cleared += 1;
                }
            }
            for &(rr, cc) in sh.rich.keys() {
                if (r1..=r2).contains(&rr)
                    && (c1 + 1..=c2).contains(&cc)
                    && !(has_hidden_filter && sh.hidden_rows.contains(&rr))
                {
                    intent.writes.push(PasteCellWrite {
                        row: rr,
                        col: cc,
                        cell: None,
                        dynamic: None,
                        style: None,
                        rich: PasteRichWrite::Clear,
                    });
                }
            }
            let row_count = added.len();
            intent.merges = Some((vis_overlaps, added));
            intent.clear_added_merge_interiors = true;
            let preview = if cleared > 0 {
                format!("跨列合并 {span}（共 {row_count} 行，清空 {cleared} 个非首列单元格）")
            } else {
                format!("跨列合并 {span}（共 {row_count} 行）")
            };
            Ok((intent, cleared, preview))
        }
        MergeMode::MergeContents => {
            if r1 == r2 && c1 == c2 {
                return Err("合并内容至少需要选择 2 个单元格".into());
            }
            if rect_area(rect) > MAX_AI_CELL_OP_AREA {
                return Err("合并内容区域超过 20 万格上限".into());
            }
            if has_hidden_filter
                && (sh.hidden_rows.intersects_range(r1, r2)
                    || overlaps
                        .iter()
                        .any(|&(mr1, _, mr2, _)| sh.hidden_rows.intersects_range(mr1, mr2)))
            {
                return Err("所选区域包含筛选隐藏行或跨越筛选隐藏行的合并单元格，请先清除筛选后再合并内容".into());
            }
            let mut parts: Vec<String> = Vec::new();
            let mut cleared = 0usize;
            let mut converted = 0usize;
            for (pos, view) in sh.iter_rect_views(rect) {
                if view.is_blank() || sh.spilled.contains(&pos) {
                    continue;
                }
                let Some(authored) = sh.authored_input(pos.row, pos.col) else {
                    continue;
                };
                if authored.is_blank() {
                    continue;
                }
                if (pos.row, pos.col) != (r1, c1) {
                    cleared += 1;
                }
                if let Some((mr1, mc1, _, _)) = sh.merge_at(pos.row, pos.col)
                    && (mr1, mc1) != (pos.row, pos.col)
                {
                    continue;
                }
                let text = format_cell_display(sh, &wb.styles, wb.date_system, pos.row, pos.col);
                if text.is_empty() {
                    return Err(format!(
                        "{} 有内容但显示为空，合并会丢失它，已取消",
                        cell_name(pos.row, pos.col)
                    ));
                }
                converted += usize::from(
                    authored.formula.is_some() || authored.value.as_str() != Some(text.as_str()),
                );
                parts.push(text);
            }
            let joined = parts.join(sep);
            if joined.encode_utf16().count() > MAX_CELL_UTF16_UNITS {
                return Err(format!(
                    "合并后文本超过 Excel 单格 {MAX_CELL_UTF16_UNITS} UTF-16 字符上限"
                ));
            }
            let next_anchor = if joined.is_empty() {
                Cell::default()
            } else {
                Cell {
                    value: Value::Text(joined.into()),
                    formula: None,
                }
            };
            intent.merges = Some((overlaps, vec![rect]));
            intent.clear_added_merge_interiors = true;
            intent.writes.push(PasteCellWrite {
                row: r1,
                col: c1,
                cell: Some(next_anchor),
                dynamic: sh.is_declared_dynamic_formula(r1, c1).then_some(false),
                style: None,
                rich: PasteRichWrite::Clear,
            });
            for &(rr, cc) in sh.rich.keys() {
                if (r1..=r2).contains(&rr) && (c1..=c2).contains(&cc) && (rr, cc) != (r1, c1) {
                    intent.writes.push(PasteCellWrite {
                        row: rr,
                        col: cc,
                        cell: None,
                        dynamic: None,
                        style: None,
                        rich: PasteRichWrite::Clear,
                    });
                }
            }
            let preview = format!(
                "合并内容并合并单元格 {span}（拼接 {} 项非空文本{}）",
                parts.len(),
                if converted > 0 {
                    format!("，其中 {converted} 项公式、数字或日期转为固定文本")
                } else {
                    String::new()
                }
            );
            Ok((intent, cleared, preview))
        }
        MergeMode::UnmergeCells => {
            let mut matching = Vec::new();
            let mut had_cross_hidden = false;
            for &m in &overlaps {
                if has_hidden_filter && sh.hidden_rows.intersects_range(m.0, m.2) {
                    had_cross_hidden = true;
                } else {
                    matching.push(m);
                }
            }
            if matching.is_empty() {
                return Err(if had_cross_hidden {
                    "所选合并区域跨越筛选隐藏行，请先清除筛选后再取消合并".into()
                } else {
                    format!("{span} 内没有可取消的合并单元格")
                });
            }
            let count = matching.len();
            intent.merges = Some((matching, Vec::new()));
            let preview = format!("取消合并 {span} 内的 {count} 个合并区域");
            Ok((intent, count, preview))
        }
        MergeMode::UnmergeAndFill => {
            let mut matching = Vec::new();
            let mut had_cross_hidden = false;
            for &m in &overlaps {
                if has_hidden_filter && sh.hidden_rows.intersects_range(m.0, m.2) {
                    had_cross_hidden = true;
                } else {
                    matching.push(m);
                }
            }
            if matching.is_empty() {
                return Err(if had_cross_hidden {
                    "所选合并区域跨越筛选隐藏行，请先清除筛选后再拆分并填充".into()
                } else {
                    format!("{span} 内没有可拆分填充的合并单元格")
                });
            }
            let total_fill_cells: u64 = matching
                .iter()
                .map(|&m| rect_area(m).saturating_sub(1))
                .sum();
            if total_fill_cells > MAX_AI_CELL_OP_AREA {
                return Err("取消合并并填充超过 20 万格上限".into());
            }
            let merge_count = matching.len();
            let mut filled = 0usize;
            for &(mr1, mc1, mr2, mc2) in &matching {
                let anchor_cell = sh
                    .authored_input(mr1, mc1)
                    .map(|c| c.into_owned())
                    .unwrap_or_default();
                let anchor_style = sh.style_of(mr1, mc1);
                let anchor_rich = sh.rich.get(&(mr1, mc1)).cloned();
                let anchor_dyn = sh.is_declared_dynamic_formula(mr1, mc1);
                for rr in mr1..=mr2 {
                    for cc in mc1..=mc2 {
                        if (rr, cc) == (mr1, mc1) {
                            continue;
                        }
                        let next_cell = if let Some(f) = anchor_cell.formula.as_deref() {
                            Cell {
                                value: anchor_cell.value.clone(),
                                formula: Some(shift_formula(f, rr - mr1, cc - mc1).into()),
                            }
                        } else {
                            anchor_cell.clone()
                        };
                        let rich = match &anchor_rich {
                            Some(runs) => PasteRichWrite::Set(runs.clone()),
                            None => PasteRichWrite::Clear,
                        };
                        let style = style_write_preserving_prot(
                            wb,
                            sh.style_of(rr, cc),
                            anchor_style,
                            preserve_prot,
                        );
                        intent.writes.push(PasteCellWrite {
                            row: rr,
                            col: cc,
                            cell: Some(next_cell),
                            dynamic: anchor_dyn.then_some(true),
                            style,
                            rich,
                        });
                        filled += 1;
                    }
                }
            }
            intent.merges = Some((matching, Vec::new()));
            let preview = format!(
                "取消合并并填充 {span}（拆分 {merge_count} 个合并区域，回填 {filled} 个单元格）"
            );
            Ok((intent, filled, preview))
        }
    }
}

/// Plan clearing formats (`clear_contents == false`) or clearing all contents, formats,
/// rich runs, hyperlinks, notes, and threaded comments (`clear_contents == true`) in `rect`.
pub(super) fn plan_clear_formats_or_all(
    wb: &Workbook,
    si: usize,
    rect: (u32, u32, u32, u32),
    clear_contents: bool,
) -> Result<(SheetPasteIntent, usize), String> {
    let sh = sheet_at(wb, si)?;
    let rect = normalize_rect(rect)?;
    let (r1, c1, r2, c2) = rect;
    let has_hidden_filter = !sh.hidden_rows.is_empty();
    let preserve_prot = sh.protection.as_ref().is_some_and(|p| p.sheet);
    let mut coords: BTreeSet<(u32, u32)> = BTreeSet::new();

    let push_coord = |coords: &mut BTreeSet<(u32, u32)>, r: u32, c: u32| -> Result<(), String> {
        coords.insert((r, c));
        if coords.len() as u64 > MAX_AI_CELL_OP_AREA {
            return Err("待清除单元格数量超过单次 20 万格上限，请缩小区域".into());
        }
        Ok(())
    };

    for (pos, sid) in sh.styles.iter_rect(rect) {
        if has_hidden_filter && sh.hidden_rows.contains(&pos.row) {
            continue;
        }
        if sid != 0 {
            push_coord(&mut coords, pos.row, pos.col)?;
        }
    }
    if !sh.row_styles.is_empty() || !sh.col_styles.is_empty() {
        if rect_area(rect) > MAX_AI_CELL_OP_AREA {
            let has_row_axis = sh
                .row_styles
                .spans()
                .iter()
                .any(|s| s.style_id != 0 && s.start <= r2 && s.end >= r1);
            let has_col_axis = sh
                .col_styles
                .spans()
                .iter()
                .any(|s| s.style_id != 0 && s.start <= c2 && s.end >= c1);
            if has_row_axis || has_col_axis {
                return Err(
                    "待清除区域过大且包含整行/整列继承样式，超出单次 20 万格上限，请缩小区域"
                        .into(),
                );
            }
        } else {
            let styled_cols: Vec<u32> = if sh.col_styles.is_empty() {
                Vec::new()
            } else {
                (c1..=c2)
                    .filter(|c| sh.col_styles.get(c).is_some_and(|&sid| sid != 0))
                    .collect()
            };
            for r in r1..=r2 {
                if has_hidden_filter && sh.hidden_rows.contains(&r) {
                    continue;
                }
                let row_st = sh.row_styles.get(&r).copied().unwrap_or(0);
                if row_st != 0 {
                    for c in c1..=c2 {
                        if sh.style_of(r, c) != 0 {
                            push_coord(&mut coords, r, c)?;
                        }
                    }
                } else {
                    for &c in &styled_cols {
                        if sh.style_of(r, c) != 0 {
                            push_coord(&mut coords, r, c)?;
                        }
                    }
                }
            }
        }
    }
    for &(rr, cc) in sh.rich.keys() {
        if (r1..=r2).contains(&rr)
            && (c1..=c2).contains(&cc)
            && !(has_hidden_filter && sh.hidden_rows.contains(&rr))
        {
            push_coord(&mut coords, rr, cc)?;
        }
    }

    let mut intent = SheetPasteIntent::new(si);
    let mut touched: BTreeSet<(u32, u32)> = BTreeSet::new();

    if clear_contents {
        for (pos, _) in sh.iter_rect_views(rect) {
            if has_hidden_filter && sh.hidden_rows.contains(&pos.row) {
                continue;
            }
            if sh.authored_input(pos.row, pos.col).is_some()
                || sh.is_declared_dynamic_formula(pos.row, pos.col)
            {
                push_coord(&mut coords, pos.row, pos.col)?;
            }
        }
        for &k in sh.notes.keys() {
            if (r1..=r2).contains(&k.row)
                && (c1..=c2).contains(&k.col)
                && !(has_hidden_filter && sh.hidden_rows.contains(&k.row))
            {
                intent.notes.push(((k.row, k.col), None));
                touched.insert((k.row, k.col));
            }
        }
        for &k in sh.threads.keys() {
            if (r1..=r2).contains(&k.row)
                && (c1..=c2).contains(&k.col)
                && !(has_hidden_filter && sh.hidden_rows.contains(&k.row))
            {
                intent.threads.push(((k.row, k.col), None));
                touched.insert((k.row, k.col));
            }
        }
        for &(hr, hc) in sh.hyperlinks.keys() {
            if (r1..=r2).contains(&hr)
                && (c1..=c2).contains(&hc)
                && !(has_hidden_filter && sh.hidden_rows.contains(&hr))
            {
                intent.hyperlinks.push(((hr, hc), None));
                touched.insert((hr, hc));
            }
        }
    }

    if clear_contents && !sh.dv.is_empty() {
        let cuts: Vec<_> = crate::visible_row_intervals_in_range(&sh.hidden_rows, r1, r2)
            .into_iter()
            .map(|(lo, hi)| (lo, c1, hi, c2))
            .collect();
        let kept = crate::clipboard::CopiedValidations::outside_selection(sh, &cuts);
        if kept != sh.dv {
            if preserve_prot {
                return Err("工作表受保护，无法更改数据验证".into());
            }
            intent.dv = Some(kept);
        }
    }

    for (r, c) in coords {
        let clear_cell = clear_contents && sh.authored_input(r, c).is_some();
        let clear_dyn = clear_contents && sh.is_declared_dynamic_formula(r, c);
        let style = style_write_preserving_prot(wb, sh.style_of(r, c), 0, preserve_prot);
        let clear_rich = sh.rich.contains_key(&(r, c));
        if clear_cell || clear_dyn || style.is_some() || clear_rich {
            intent.writes.push(PasteCellWrite {
                row: r,
                col: c,
                cell: clear_cell.then(Cell::default),
                dynamic: clear_dyn.then_some(false),
                style,
                rich: if clear_rich {
                    PasteRichWrite::Clear
                } else {
                    PasteRichWrite::Preserve
                },
            });
            touched.insert((r, c));
        }
    }

    ensure_paste_headers_kept(sh, &intent)?;
    let count = touched.len();
    Ok((intent, count))
}

// ============================================================================
// D. Advanced Data Ops Planners
// ============================================================================

/// Fields a sort key may carry. Anything else is refused, because a skipped
/// field such as a misspelled direction sorts the wrong way and looks successful.
const SORT_KEY_FIELDS: &[&str] = &[
    "col", "column", "key_column", "asc", "ascending", "desc", "descending", "order", "direction",
    "ignore_case", "match_case", "mode", "custom_order", "color_hex",
];

fn sort_direction(obj: &serde_json::Map<String, JsonValue>, idx: usize) -> Result<bool, String> {
    let mut asc: Option<bool> = None;
    let mut settle = |value: bool| match asc.replace(value) {
        Some(before) if before != value => Err(format!("第 {} 个排序键的升降序互相矛盾", idx + 1)),
        _ => Ok(()),
    };
    for (field, ascending) in [("asc", true), ("ascending", true), ("desc", false), ("descending", false)] {
        match obj.get(field) {
            None | Some(JsonValue::Null) => {}
            Some(JsonValue::Bool(on)) => settle(*on == ascending)?,
            Some(_) => return Err(format!("第 {} 个排序键的 {field} 需为 true 或 false", idx + 1)),
        }
    }
    for field in ["order", "direction"] {
        let Some(value) = obj.get(field).filter(|v| !v.is_null()) else { continue };
        match value.as_str().map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("asc" | "ascending" | "up") => settle(true)?,
            Some("desc" | "descending" | "down") => settle(false)?,
            _ => return Err(format!("第 {} 个排序键不支持的方向 {value}", idx + 1)),
        }
    }
    Ok(asc.unwrap_or(true))
}

pub(super) fn parse_sort_key(
    item: &JsonValue,
    idx: usize,
    c1: u32,
    c2: u32,
) -> Result<(SortKey, String), String> {
    let Some(obj) = item.as_object() else {
        return Err(format!("第 {} 个排序键必须为对象", idx + 1));
    };
    if let Some(unknown) = obj.keys().find(|k| !SORT_KEY_FIELDS.contains(&k.as_str())) {
        return Err(format!(
            "第 {} 个排序键不支持字段 '{unknown}'，请使用 col、asc、mode、custom_order、color_hex、match_case",
            idx + 1
        ));
    }
    let col = obj
        .get("col")
        .or_else(|| obj.get("column"))
        .or_else(|| obj.get("key_column"))
        .ok_or_else(|| format!("第 {} 个排序键缺少 col", idx + 1))?
        .as_str()
        .and_then(parse_col_letters)
        .ok_or_else(|| format!("第 {} 个排序键的 col 需为工作表列字母，如 \"B\"", idx + 1))?;
    if !(c1..=c2).contains(&col) {
        return Err(format!("第 {} 个排序键列不在排序范围内", idx + 1));
    }
    let asc = sort_direction(obj, idx)?;
    let ignore_case = if let Some(ic) = obj.get("ignore_case").and_then(JsonValue::as_bool) {
        ic
    } else if let Some(mc) = obj.get("match_case").and_then(JsonValue::as_bool) {
        !mc
    } else {
        true
    };
    let mode_raw = obj
        .get("mode")
        .and_then(JsonValue::as_str)
        .unwrap_or("default")
        .trim()
        .to_ascii_lowercase();
    let mode = match mode_raw.as_str() {
        "" | "default" | "value" | "values" => SortMode::Default,
        "pinyin" => SortMode::Pinyin,
        "stroke" => SortMode::Stroke,
        "custom" => {
            let list = obj
                .get("custom_order")
                .and_then(JsonValue::as_array)
                .ok_or_else(|| format!("第 {} 个排序键 mode=custom 时缺少 custom_order 数组", idx + 1))?;
            let entries: Vec<String> = list
                .iter()
                .filter_map(JsonValue::as_str)
                .map(str::to_owned)
                .collect();
            if entries.is_empty() {
                return Err(format!("第 {} 个排序键 custom_order 不能为空", idx + 1));
            }
            SortMode::Custom(entries)
        }
        "fill_color" => {
            let color = match obj.get("color_hex") {
                None | Some(JsonValue::Null) => None,
                Some(v) => {
                    let s = v
                        .as_str()
                        .ok_or_else(|| "fill_color 的 color_hex 必须为字符串或 null".to_string())?;
                    Some(parse_hex_rgb(s).ok_or_else(|| format!("无效的颜色值: {s}"))?)
                }
            };
            SortMode::FillColor(color)
        }
        "font_color" => {
            let s = obj
                .get("color_hex")
                .and_then(JsonValue::as_str)
                .ok_or_else(|| "font_color 排序必须提供 color_hex".to_string())?;
            let rgb = parse_hex_rgb(s).ok_or_else(|| format!("无效的颜色值: {s}"))?;
            SortMode::FontColor(rgb)
        }
        other => return Err(format!("不支持的排序模式 '{other}'")),
    };
    let desc = format!("{}列{}", col_label(col), if asc { "升序" } else { "降序" });
    Ok((
        SortKey {
            col,
            asc,
            ignore_case,
            mode,
        },
        desc,
    ))
}

fn parse_delimiter_char(raw: &str) -> Result<char, String> {
    match raw {
        "tab" | "TAB" | "\\t" => Ok('\t'),
        "space" | "SPACE" => Ok(' '),
        "comma" | "COMMA" => Ok(','),
        "semicolon" | "SEMICOLON" => Ok(';'),
        s => {
            let mut chars = s.chars();
            match (chars.next(), chars.next()) {
                (Some(ch), None) => Ok(ch),
                _ => Err(format!("分隔符必须为单个字符或 tab/space/comma/semicolon，收到 '{raw}'")),
            }
        }
    }
}

fn parse_split_opts(wb: &Workbook, opts: &JsonValue) -> Result<SplitOpts, String> {
    let mut split = SplitOpts {
        date_system: wb.date_system,
        ..SplitOpts::default()
    };
    if let Some(obj) = opts.as_object() {
        if let Some(d) = obj
            .get("delimiter")
            .or_else(|| obj.get("delim"))
            .and_then(JsonValue::as_str)
        {
            split.delim = parse_delimiter_char(d)?;
        }
        if let Some(arr) = obj
            .get("extra_delimiters")
            .or_else(|| obj.get("extra_delims"))
            .and_then(JsonValue::as_array)
        {
            for item in arr {
                let s = item
                    .as_str()
                    .ok_or_else(|| "extra_delimiters 成员必须为字符串".to_string())?;
                split.extra_delims.push(parse_delimiter_char(s)?);
            }
        }
        if let Some(b) = obj.get("merge_consecutive").and_then(JsonValue::as_bool) {
            split.merge_consecutive = b;
        }
        if let Some(b) = obj.get("quote").and_then(JsonValue::as_bool) {
            split.quote = b;
        }
        if let Some(b) = obj.get("detect_types").and_then(JsonValue::as_bool) {
            split.detect_types = b;
        }
        if let Some(arr) = obj.get("fixed_widths").and_then(JsonValue::as_array) {
            let mut widths = Vec::with_capacity(arr.len());
            for item in arr {
                let w = item
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    .filter(|&n| n > 0)
                    .ok_or_else(|| "fixed_widths 必须为正整数数组".to_string())?;
                widths.push(w);
            }
            if !widths.is_empty() {
                split.fixed_widths = Some(widths);
            }
        }
        if let Some(arr) = obj.get("col_modes").and_then(JsonValue::as_array) {
            let mut modes = Vec::with_capacity(arr.len());
            for item in arr {
                let s = item
                    .as_str()
                    .ok_or_else(|| "col_modes 成员必须为字符串".to_string())?;
                let m = match s.trim().to_ascii_lowercase().as_str() {
                    "general" => ColMode::General,
                    "text" => ColMode::Text,
                    "date" => ColMode::Date,
                    "skip" => ColMode::Skip,
                    other => return Err(format!("不支持的列格式模式 '{other}'")),
                };
                modes.push(m);
            }
            if !modes.is_empty() {
                split.col_modes = Some(modes);
            }
        }
        if let Some(dest) = obj.get("destination").and_then(JsonValue::as_str) {
            let t = dest.trim();
            if !t.is_empty() {
                let pos = parse_cell_ignoring_dollar(t)
                    .ok_or_else(|| format!("destination 单元格地址无效: {dest}"))?;
                split.destination = Some(pos);
            }
        }
    }
    Ok(split)
}

/// Plan Text-to-Columns as a full `SheetPasteIntent` (preserving auto-derived formats,
/// rich runs, and right-shifted metadata).
pub(super) fn plan_text_to_columns_paste(
    wb: &Workbook,
    si: usize,
    rect: (u32, u32, u32, u32),
    opts: &JsonValue,
) -> Result<(SplitPastePlan, String), String> {
    let sh = sheet_at(wb, si)?;
    let rect = normalize_rect(rect)?;
    if rect.1 != rect.3 {
        return Err("分列只能针对单列区域执行（例如 A1:A50）".into());
    }
    if sh.hidden_rows.intersects_range(rect.0, rect.2) {
        return Err("目标区域包含筛选隐藏行，请先取消筛选后再执行分列".into());
    }
    let split_opts = parse_split_opts(wb, opts)?;
    let plan = core_plan_text_to_columns(sh, rect, &split_opts, Some(MAX_SPLIT_OUTPUT_CELLS))
        .map_err(|e| e.message())?;
    let Some(written) = plan.expanded_rect() else {
        return Err("选区内没有可分列的数据".into());
    };
    if sh.hidden_rows.intersects_range(written.0, written.2) {
        return Err("分列目标区域包含筛选隐藏行，请先取消筛选或更换目标位置".into());
    }
    if rect_area(written) > MAX_SPLIT_OUTPUT_CELLS {
        return Err("分列展开后超过 20 万格，请分批处理".into());
    }
    let paste_plan = plan.into_sheet_paste_intent(sh, &wb.styles, si);
    let preview = format!(
        "分列 {}（拆分为最多 {} 列，写入 {} 格，覆盖右侧 {} 格）",
        rect_a1(rect),
        paste_plan.report.width,
        paste_plan.intent.writes.len(),
        paste_plan.report.overwritten
    );
    ensure_paste_headers_kept(sh, &paste_plan.intent)?;
    Ok((paste_plan, preview))
}

/// Plan Flash Fill over `rect` via `sheetcore::flashfill::plan_auto_flash_fill_in_workbook`,
/// returning a `SheetPasteIntent` so inferred `auto_format` (e.g. dates/percentages) is
/// preserved cleanly without touching cell protection flags.
///
/// `validate` checks the results against data validation and returns a note for rules
/// that only warn.
pub(super) fn plan_flash_fill(
    wb: &Workbook,
    si: usize,
    rect: (u32, u32, u32, u32),
    validate: impl FnOnce(&FlashFillPlan) -> Result<Option<String>, String>,
) -> Result<(SheetPasteIntent, String), String> {
    let sh = sheet_at(wb, si)?;
    let rect = normalize_rect(rect)?;
    let plan = plan_auto_flash_fill_in_workbook(wb, si, rect, (rect.0, rect.3), None, None)?;
    if plan.writes.is_empty() {
        return Err("智能填充未找到可填充的空白目标单元格".into());
    }
    let warning = validate(&plan)?.unwrap_or_default();
    let rule_label = plan.rule.label();
    let dst_col = plan.dst_col;
    let mut intent = SheetPasteIntent::new(si);
    intent.writes.reserve(plan.writes.len());
    for w in plan.writes {
        if let Some(t) = w.cell.value.as_str()
            && t.encode_utf16().count() > MAX_CELL_UTF16_UNITS
        {
            return Err(format!(
                "智能填充结果在 {} 超过 Excel 单格 {MAX_CELL_UTF16_UNITS} UTF-16 字符上限",
                cell_name(w.row, w.col)
            ));
        }
        let style = if let Some(fmt) = w.auto_format {
            let orig_sid = sh.style_of(w.row, w.col);
            let orig_st = wb.styles.get(orig_sid);
            if orig_st.format.trim().is_empty()
                || orig_st.format.trim().eq_ignore_ascii_case("general")
            {
                let mut next = orig_st.clone();
                next.format = fmt;
                Some(PasteStyleWrite::Style {
                    style: next,
                    quote_prefix: false,
                })
            } else {
                None
            }
        } else {
            None
        };
        intent.writes.push(PasteCellWrite {
            row: w.row,
            col: w.col,
            cell: Some(w.cell),
            dynamic: None,
            style,
            rich: PasteRichWrite::Clear,
        });
    }
    ensure_paste_headers_kept(sh, &intent)?;
    let preview = format!(
        "智能填充 {} 列（规则：{rule_label}，填充 {} 个单元格）{warning}",
        col_label(dst_col),
        intent.writes.len()
    );
    Ok((intent, preview))
}

/// Plan Find & Replace in literal text or formulas across `rect` (or whole sheet when `None`).
pub(super) fn plan_find_replace(
    wb: &Workbook,
    si: usize,
    rect: Option<(u32, u32, u32, u32)>,
    opts: &JsonValue,
) -> Result<(CellBatchIntent, usize, String), String> {
    let sh = sheet_at(wb, si)?;
    let norm_rect = rect.map(normalize_rect).transpose()?;
    let Some(obj) = opts.as_object() else {
        return Err("查找替换参数必须为对象".into());
    };
    let find = obj
        .get("find")
        .or_else(|| obj.get("query"))
        .or_else(|| obj.get("needle"))
        .and_then(JsonValue::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "查找替换缺少非空 find 文本".to_string())?;
    let replace = obj
        .get("replace")
        .or_else(|| obj.get("with"))
        .or_else(|| obj.get("replacement"))
        .and_then(JsonValue::as_str)
        .ok_or_else(|| "查找替换缺少 replace 字符串".to_string())?;
    let match_case = obj
        .get("match_case")
        .and_then(JsonValue::as_bool)
        .unwrap_or(false);
    let whole_cell = obj
        .get("whole_cell")
        .and_then(JsonValue::as_bool)
        .unwrap_or(false);
    let in_formulas = obj
        .get("in_formulas")
        .or_else(|| obj.get("in_formula"))
        .and_then(JsonValue::as_bool)
        .unwrap_or(false);
    let use_wildcards = obj
        .get("use_wildcards")
        .and_then(JsonValue::as_bool)
        .unwrap_or(false);
    let skip_hidden = obj
        .get("skip_hidden")
        .and_then(JsonValue::as_bool)
        .unwrap_or(false);

    let search_opts = SearchOpts {
        match_case,
        whole_cell,
        in_formula: in_formulas,
        use_wildcards,
        in_comments: false,
        skip_hidden,
        ..Default::default()
    };

    let hits = match norm_rect {
        Some(r) => hits_in_rect(wb, si, r, find, &search_opts, SearchOrder::RowMajor),
        None => hits_in_sheet(wb, si, find, &search_opts, SearchOrder::RowMajor),
    };

    let replacer = CompiledReplace::new(find, replace, &search_opts);
    let mut scratch = ReplaceScratch::default();
    let mut writes = Vec::new();
    for hit in hits {
        if writes.len() as u64 >= MAX_AI_CELL_OP_AREA {
            return Err("查找替换命中超过单次 20 万格上限，请缩小查找范围".into());
        }
        let Some(authored) = sh.authored_input(hit.row, hit.col) else {
            continue;
        };
        if in_formulas {
            let Some(formula) = authored.formula.as_deref() else {
                continue;
            };
            let Some(next_f) = replacer.replace_if_changed(formula, &mut scratch) else {
                continue;
            };
            let next_cell = if next_f.trim().is_empty() {
                Cell::default()
            } else {
                let normalized = if next_f.starts_with('=') {
                    next_f
                } else {
                    format!("={next_f}")
                };
                if normalized == formula {
                    continue;
                }
                if normalized
                    .strip_prefix('=')
                    .is_some_and(|b| b.trim().is_empty())
                {
                    return Err(format!(
                        "替换后的公式在 {} 为空公式 '='，请提供有效公式或置空",
                        cell_name(hit.row, hit.col)
                    ));
                }
                if normalized.encode_utf16().count() > MAX_CELL_UTF16_UNITS {
                    return Err(format!(
                        "替换后的公式在 {} 超过 Excel 单格 {MAX_CELL_UTF16_UNITS} UTF-16 字符上限",
                        cell_name(hit.row, hit.col)
                    ));
                }
                Cell {
                    value: Value::Empty,
                    formula: Some(normalized.into()),
                }
            };
            writes.push(CellWrite::cell(hit.row, hit.col, next_cell));
        } else {
            if authored.formula.is_some() {
                continue;
            }
            let Some(disp_text) = cell_text_at(wb, si, hit.row, hit.col, authored.as_ref(), false)
            else {
                continue;
            };
            let Some(next_disp) = replacer.replace_if_changed(&disp_text, &mut scratch) else {
                continue;
            };
            let existing_format = wb.styles.get(sh.style_of(hit.row, hit.col)).format.as_str();
            let trimmed_fmt = existing_format.trim();
            let is_text_fmt = trimmed_fmt == "@";
            let is_custom_fmt = !trimmed_fmt.is_empty()
                && !is_text_fmt
                && !trimmed_fmt.eq_ignore_ascii_case("general");

            let next_cell = match &authored.value {
                Value::Empty => continue,
                Value::Text(raw) => {
                    let raw_str: &str = raw.as_ref();
                    let next_body = if is_custom_fmt {
                        let Some(body) = replacer.replace_if_changed(raw_str, &mut scratch)
                        else {
                            continue;
                        };
                        let preview = Value::text(body.as_str());
                        if format_value_in(wb.date_system, &preview, existing_format) != next_disp {
                            continue;
                        }
                        body
                    } else {
                        match replacer.replace_if_changed(raw_str, &mut scratch) {
                            Some(body) => body,
                            None => continue,
                        }
                    };
                    if next_body.encode_utf16().count() > MAX_CELL_UTF16_UNITS {
                        return Err(format!(
                            "替换后的文本在 {} 超过 Excel 单格 {MAX_CELL_UTF16_UNITS} UTF-16 字符上限",
                            cell_name(hit.row, hit.col)
                        ));
                    }
                    Cell {
                        value: Value::Text(next_body.into()),
                        formula: None,
                    }
                }
                Value::Number(_) => {
                    if next_disp.is_empty() {
                        Cell::default()
                    } else {
                        if next_disp.encode_utf16().count() > MAX_CELL_UTF16_UNITS {
                            return Err(format!(
                                "替换后的文本在 {} 超过 Excel 单格 {MAX_CELL_UTF16_UNITS} UTF-16 字符上限",
                                cell_name(hit.row, hit.col)
                            ));
                        }
                        if next_disp.starts_with('=') {
                            if is_custom_fmt {
                                continue;
                            }
                            Cell {
                                value: Value::Text(next_disp.into()),
                                formula: None,
                            }
                        } else {
                            let parsed =
                                parse_cell_input(&next_disp, existing_format, wb.date_system);
                            if is_custom_fmt && !matches!(parsed.value, Value::Number(_)) {
                                continue;
                            }
                            let val = match &parsed.auto_format {
                                Some(fmt) if applies_external_format(existing_format, fmt) => {
                                    value_without_format(parsed.value, fmt, &next_disp)
                                }
                                _ => parsed.value,
                            };
                            Cell {
                                value: val,
                                formula: None,
                            }
                        }
                    }
                }
                Value::Bool(_) | Value::Error(_) => {
                    if next_disp.encode_utf16().count() > MAX_CELL_UTF16_UNITS {
                        return Err(format!(
                            "替换后的文本在 {} 超过 Excel 单格 {MAX_CELL_UTF16_UNITS} UTF-16 字符上限",
                            cell_name(hit.row, hit.col)
                        ));
                    }
                    let parsed = parse_external_text(&next_disp, existing_format, wb.date_system);
                    let val = match &parsed.auto_format {
                        Some(fmt) if applies_external_format(existing_format, fmt) => {
                            value_without_format(parsed.value, fmt, &next_disp)
                        }
                        _ => parsed.value,
                    };
                    Cell {
                        value: val,
                        formula: None,
                    }
                }
            };
            writes.push(CellWrite::cell(hit.row, hit.col, next_cell));
        }
    }

    ensure_batch_headers_kept(sh, &writes)?;
    let count = writes.len();
    let scope = norm_rect
        .map(rect_a1)
        .unwrap_or_else(|| format!("整表 {}", sh.name));
    let preview = format!("在 {scope} 查找「{find}」并替换为「{replace}」（共替换 {count} 处）");
    Ok((CellBatchIntent::new(si, writes), count, preview))
}

/// Plan filling blank cells inside `rect` (`down | up | left | right | value`). Directional
/// fills use the same rules as the ribbon command: filter-hidden rows, merge interiors and
/// locked cells are skipped, and the source's number format comes along.
pub(super) fn plan_fill_blanks(
    wb: &Workbook,
    si: usize,
    rect: (u32, u32, u32, u32),
    mode: &str,
    value: Option<&str>,
) -> Result<(SheetPasteIntent, usize, String), String> {
    let sh = sheet_at(wb, si)?;
    let rect = normalize_rect(rect)?;
    let (r1, c1, r2, c2) = rect;
    if rect_area(rect) > MAX_AI_CELL_OP_AREA {
        return Err("填充空白区域超过 20 万格上限，请缩小范围".into());
    }
    let norm_mode = mode.trim().to_ascii_lowercase();
    let strategy = match norm_mode.as_str() {
        "down" => Some(FillStrategy::Down),
        "up" => Some(FillStrategy::Up),
        "left" => Some(FillStrategy::Left),
        "right" => Some(FillStrategy::Right),
        "value" => None,
        _ => {
            return Err(format!(
                "不支持的 fill_blanks 模式 '{mode}'（支持 down/up/left/right/value）"
            ));
        }
    };
    let with_format = |sid: u16, format: &str| PasteStyleWrite::Style {
        style: CellStyle { format: format.to_owned(), ..wb.styles.get(sid).clone() },
        quote_prefix: false,
    };
    let mut intent = SheetPasteIntent::new(si);
    let mut push = |row: u32, col: u32, cell: Cell, style: Option<PasteStyleWrite>| {
        intent.writes.push(PasteCellWrite {
            row,
            col,
            cell: Some(cell),
            dynamic: None,
            style,
            rich: PasteRichWrite::Clear,
        });
    };
    if let Some(strategy) = strategy {
        let request = FillRequest { strategy, ..Default::default() };
        let plan = core_plan_fill_blanks(sh, &wb.styles, wb.date_system, &[rect], &request, &|| false)
            .map_err(|e| e.to_string())?;
        for w in plan.writes {
            let style =
                w.style_pair.map(|(dst, src)| with_format(dst, &wb.styles.get(src).format));
            push(w.row, w.col, Cell { value: w.value, formula: None }, style);
        }
    } else {
        let raw = value.ok_or_else(|| "fill_blanks 模式为 value 时必须提供 value".to_string())?;
        // What is written depends only on the cell's current style.
        let mut by_style: BTreeMap<u16, (Cell, Option<PasteStyleWrite>)> = BTreeMap::new();
        for r in r1..=r2 {
            if sh.hidden_rows.contains(&r) {
                continue;
            }
            for c in c1..=c2 {
                if sh.merge_at(r, c).is_some_and(|(mr1, mc1, _, _)| (mr1, mc1) != (r, c))
                    || sh.spilled.contains(&CellRef::new(r, c))
                    || sh.authored_input(r, c).is_some_and(|cell| !cell.is_blank())
                {
                    continue;
                }
                let sid = sh.style_of(r, c);
                let (cell, style) = by_style.entry(sid).or_insert_with(|| {
                    let fmt = &wb.styles.get(sid).format;
                    let mut cell = parse_input_to_cell(raw, fmt, wb.date_system);
                    if cell.formula.is_some() {
                        return (cell, None);
                    }
                    // A typed date or percentage shows as one, like typing it into the cell.
                    match parse_cell_input(raw, fmt, wb.date_system).auto_format {
                        Some(auto) if applies_external_format(fmt, &auto) => {
                            (cell, Some(with_format(sid, &auto)))
                        }
                        Some(auto) => {
                            cell.value = value_without_format(cell.value, &auto, raw);
                            (cell, None)
                        }
                        None => (cell, None),
                    }
                });
                if let Some(f) = cell.formula.as_deref()
                    && shift_formula(f, 1, 1) != f
                {
                    return Err("含相对引用的公式不能逐格照抄，请改用 fill_formula_range".into());
                }
                if !cell.is_blank() {
                    push(r, c, cell.clone(), style.clone());
                }
            }
        }
    }

    ensure_paste_headers_kept(sh, &intent)?;
    let count = intent.writes.len();
    let preview = format!(
        "填充空白单元格 {}（模式：{norm_mode}，填充 {count} 个空白格）",
        rect_a1(rect)
    );
    Ok((intent, count, preview))
}

/// Plan a `SubtotalIntent` (apply or remove) over `rect`.
pub(super) fn plan_subtotal_intent(
    wb: &Workbook,
    si: usize,
    rect: (u32, u32, u32, u32),
    opts: &JsonValue,
) -> Result<(SubtotalIntent, String), String> {
    let sh = sheet_at(wb, si)?;
    let mut rect = normalize_rect(rect)?;
    // Whole columns end at the last used row, so totals land below the data.
    if let Some((_, _, last, _)) = sh.used_bounds()
        && rect.0 <= last
    {
        rect.2 = rect.2.min(last);
    }
    let (_, c1, _, c2) = rect;
    let obj = opts
        .as_object()
        .ok_or_else(|| "分类汇总参数必须为对象".to_string())?;
    let action = obj
        .get("subtotal_action")
        .or_else(|| obj.get("action"))
        .or_else(|| obj.get("op"))
        .and_then(JsonValue::as_str)
        .unwrap_or("apply")
        .trim()
        .to_ascii_lowercase();
    if action == "remove" || obj.get("remove").and_then(JsonValue::as_bool) == Some(true) {
        let preview = format!("移除 {} 区域的分类汇总", rect_a1(rect));
        return Ok((SubtotalIntent::Remove { sheet: si, region: rect }, preview));
    }
    if !matches!(action.as_str(), "" | "apply" | "create" | "subtotal") {
        return Err(format!("不支持的分类汇总动作 '{action}'（支持 apply/remove）"));
    }

    let key_val = obj
        .get("key_col")
        .or_else(|| obj.get("group_by"))
        .or_else(|| obj.get("key_column"))
        .ok_or_else(|| "分类汇总缺少分组列 key_col".to_string())?;
    // A number could be counted from 0 or 1, from the sheet or from the range.
    let column = |v: &JsonValue| {
        v.as_str().and_then(|_| parse_col_json(v)).filter(|c| (c1..=c2).contains(c))
    };
    let key_col = column(key_val)
        .ok_or_else(|| "分类汇总分组列 key_col 需为目标区域内的列字母，例如 \"B\"".to_string())?;

    let val_arr = obj
        .get("value_cols")
        .or_else(|| obj.get("summary_cols"))
        .and_then(JsonValue::as_array)
        .ok_or_else(|| "分类汇总缺少汇总列数组 value_cols".to_string())?;
    let mut value_cols = Vec::with_capacity(val_arr.len());
    for item in val_arr {
        let c = column(item)
            .ok_or_else(|| "分类汇总 value_cols 需为目标区域内的列字母，例如 [\"C\"]".to_string())?;
        if !value_cols.contains(&c) {
            value_cols.push(c);
        }
    }
    if value_cols.is_empty() {
        return Err("分类汇总至少需要 1 个汇总列 value_cols".into());
    }

    let func = match obj
        .get("func")
        .or_else(|| obj.get("function"))
        .and_then(JsonValue::as_str)
        .unwrap_or("sum")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "sum" => SubFn::Sum,
        "average" | "avg" => SubFn::Average,
        "count" => SubFn::Count,
        "max" => SubFn::Max,
        "min" => SubFn::Min,
        other => return Err(format!("不支持的分类汇总函数 '{other}'（支持 sum/average/count/max/min）")),
    };

    let sub_opts = SubtotalOpts {
        replace_existing: obj
            .get("replace_existing")
            .and_then(JsonValue::as_bool)
            .unwrap_or(true),
        page_break_between_groups: obj
            .get("page_break_between_groups")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false),
        summary_below: obj
            .get("summary_below")
            .and_then(JsonValue::as_bool)
            .unwrap_or(true),
    };

    let val_labels: Vec<String> = value_cols.iter().map(|&c| col_label(c)).collect();
    let preview = format!(
        "分类汇总 {}（按 {} 列分组，对 {} 列{}）",
        rect_a1(rect),
        col_label(key_col),
        val_labels.join("/"),
        func.label()
    );
    Ok((
        SubtotalIntent::Apply {
            sheet: si,
            region: rect,
            key_col,
            value_cols,
            func,
            opts: sub_opts,
        },
        preview,
    ))
}

// ============================================================================
// E. Workbook Objects Builders
// ============================================================================

fn validate_hyperlink_address(address: &str, idx: usize) -> Result<(), String> {
    if address.is_empty() {
        return Err(format!("第 {} 项超链接地址不能为空", idx + 1));
    }
    if address.len() > MAX_HYPERLINK_TARGET_BYTES {
        return Err(format!(
            "第 {} 项超链接地址长度超过 {MAX_HYPERLINK_TARGET_BYTES} 字节上限",
            idx + 1
        ));
    }
    if address.chars().any(char::is_control) {
        return Err(format!("第 {} 项超链接地址包含非法控制字符", idx + 1));
    }
    if address.starts_with("\\\\") || address.starts_with("//") {
        return Err(format!("第 {} 项超链接禁止使用 UNC / 网络共享路径", idx + 1));
    }
    if let Some(internal) = address.strip_prefix('#') {
        if internal.trim().is_empty() {
            return Err(format!("第 {} 项内部超链接位置不能为空", idx + 1));
        }
        return Ok(());
    }
    let lower = address.to_ascii_lowercase();
    let allowed = (lower.starts_with("http://") && address.len() > "http://".len())
        || (lower.starts_with("https://") && address.len() > "https://".len())
        || (lower.starts_with("mailto:") && !address["mailto:".len()..].trim().is_empty());
    if !allowed {
        return Err(format!(
            "第 {} 项超链接目标协议不被允许（仅支持 http://、https://、mailto: 或 #内部位置引用）",
            idx + 1
        ));
    }
    Ok(())
}

/// Plan hyperlink set/delete operations as both a declarative `SheetPasteIntent` and
/// matching `SheetMetaKind::Hyperlink` sync payloads.
pub(super) fn plan_hyperlinks_paste(
    wb: &Workbook,
    si: usize,
    ops: &[JsonValue],
) -> Result<(SheetPasteIntent, Vec<SheetMetaKind>, String), String> {
    let sh = sheet_at(wb, si)?;
    if ops.is_empty() || ops.len() > MAX_HYPERLINK_BATCH {
        return Err(format!("单次超链接操作数需在 1..={MAX_HYPERLINK_BATCH} 之间"));
    }

    let mut final_links: BTreeMap<(u32, u32), Option<Hyperlink>> = BTreeMap::new();
    let mut final_texts: BTreeMap<(u32, u32), String> = BTreeMap::new();
    let mut set_count = 0usize;
    let mut del_count = 0usize;

    for (idx, op) in ops.iter().enumerate() {
        let Some(obj) = op.as_object() else {
            return Err(format!("第 {} 项超链接操作必须为对象", idx + 1));
        };
        let action = obj
            .get("action")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| format!("第 {} 项超链接操作缺少 action", idx + 1))?
            .trim()
            .to_ascii_lowercase();
        let addr = obj
            .get("cell")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| format!("第 {} 项超链接操作缺少 cell", idx + 1))?;
        let (raw_r, raw_c) = parse_cell_ignoring_dollar(addr.trim())
            .ok_or_else(|| format!("第 {} 项超链接单元格地址无效: {addr}", idx + 1))?;
        let (r, c) = sh
            .merge_at(raw_r, raw_c)
            .map(|(mr1, mc1, _, _)| (mr1, mc1))
            .unwrap_or((raw_r, raw_c));

        match action.as_str() {
            "set" => {
                let target = obj
                    .get("target")
                    .and_then(JsonValue::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                let location = obj
                    .get("location")
                    .and_then(JsonValue::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                let tooltip = obj
                    .get("tooltip")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("")
                    .to_owned();
                if tooltip.len() > MAX_HYPERLINK_TOOLTIP_BYTES {
                    return Err(format!(
                        "第 {} 项超链接提示文本长度超过 {MAX_HYPERLINK_TOOLTIP_BYTES} 字节上限",
                        idx + 1
                    ));
                }
                if tooltip.chars().any(char::is_control) {
                    return Err(format!("第 {} 项超链接提示文本包含非法控制字符", idx + 1));
                }
                let address = if !location.is_empty() {
                    if location.starts_with('#') {
                        location.to_owned()
                    } else {
                        format!("#{location}")
                    }
                } else if !target.is_empty() {
                    target.to_owned()
                } else {
                    return Err(format!(
                        "第 {} 项 ({}) 设置超链接需要提供 target 或 location",
                        idx + 1,
                        cell_name(r, c)
                    ));
                };
                validate_hyperlink_address(&address, idx)?;
                let anchor = lookup_hyperlink(&sh.hyperlinks, r, c)
                    .map(|(a, _)| a)
                    .unwrap_or((r, c));
                let existing = final_links
                    .get(&anchor)
                    .and_then(Option::as_ref)
                    .or_else(|| sh.hyperlinks.get(&anchor));
                let is_new = existing.is_none();
                let link = Hyperlink::retarget(existing, &address, tooltip);
                final_links.insert(anchor, Some(link));
                // As in the dialog: a new link on an empty cell shows its address, otherwise
                // no text leaves the cell as it is. The text belongs to the named cell, which
                // need not be the corner of an existing link's area.
                let shown = location.trim_start_matches('#');
                let address_text = (is_new
                    && sh.authored_input(r, c).is_none_or(|cell| cell.is_blank())
                    && !sh.spilled.contains(&CellRef::new(r, c)))
                .then_some(if shown.is_empty() { target } else { shown });
                if let Some(txt) = obj
                    .get("text")
                    .and_then(JsonValue::as_str)
                    .filter(|s| !s.is_empty())
                    .or(address_text)
                {
                    if txt.encode_utf16().count() > MAX_CELL_UTF16_UNITS {
                        return Err(format!(
                            "第 {} 项超链接显示文本超过 Excel 单格 {MAX_CELL_UTF16_UNITS} UTF-16 字符上限",
                            idx + 1
                        ));
                    }
                    final_texts.insert((r, c), txt.to_owned());
                }
                set_count += 1;
            }
            "delete" | "remove" => {
                let anchor = lookup_hyperlink(&sh.hyperlinks, r, c)
                    .map(|(a, _)| a)
                    .unwrap_or((r, c));
                final_texts.remove(&anchor);
                final_texts.remove(&(r, c));
                if final_links.contains_key(&anchor) || sh.hyperlinks.contains_key(&anchor) {
                    final_links.insert(anchor, None);
                    del_count += 1;
                }
            }
            other => {
                return Err(format!(
                    "第 {} 项超链接操作不支持 action '{other}'（支持 set/delete）",
                    idx + 1
                ));
            }
        }
    }

    let mut intent = SheetPasteIntent::new(si);
    let mut metas = Vec::new();
    for (pos, link_opt) in final_links {
        if sh.hyperlinks.get(&pos) != link_opt.as_ref() {
            metas.push(hyperlink_sync_kind(pos, link_opt.as_ref()));
            intent.hyperlinks.push((pos, link_opt));
        }
    }
    for ((r, c), text) in final_texts {
        // The cell already reads this way: keep its number, date or formula.
        if wb.display_cell(si, r, c) == text {
            continue;
        }
        intent.writes.push(PasteCellWrite {
            row: r,
            col: c,
            cell: Some(Cell {
                value: Value::Text(text.into()),
                formula: None,
            }),
            dynamic: None,
            style: None,
            rich: PasteRichWrite::Preserve,
        });
    }
    if intent.hyperlinks.is_empty() && intent.writes.is_empty() {
        return Err("超链接未发生变化".into());
    }
    ensure_paste_headers_kept(sh, &intent)?;
    let preview = format!("更新超链接（设置 {set_count} 条，删除 {del_count} 条）");
    Ok((intent, metas, preview))
}

fn find_table<'a>(
    sh: &'a Sheet,
    rect: (u32, u32, u32, u32),
    spec: &serde_json::Map<String, JsonValue>,
) -> Result<&'a sheetcore::table::Table, String> {
    if let Some(name) = spec
        .get("table_name")
        .or_else(|| spec.get("name"))
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return sh
            .tables
            .iter()
            .find(|t| t.name.eq_ignore_ascii_case(name) || t.display.eq_ignore_ascii_case(name))
            .ok_or_else(|| format!("未找到名为「{name}」的超级表"));
    }
    let (r1, c1, r2, c2) = rect;
    sh.tables
        .iter()
        .find(|t| {
            t.range.0 <= r2 && t.range.2 >= r1 && t.range.1 <= c2 && t.range.3 >= c1
        })
        .ok_or_else(|| format!("区域 {} 内未找到超级表", rect_a1(rect)))
}

/// What a table edit does to cells beyond the table definition itself, for the preview.
pub(super) struct TableEffects {
    pub(super) rects: Vec<(u32, u32, u32, u32)>,
    /// `(row, column, text written)`; `None` when the cell is emptied.
    pub(super) replaced: Vec<(u32, u32, Option<String>)>,
}

/// Cells are listed only when they hold something the user would miss: the totals label
/// and formulas the table wrote itself come back when totals are turned on again.
pub(super) fn table_effects(wb: &Workbook, si: usize, intents: &[TableIntent]) -> TableEffects {
    let mut out = TableEffects { rects: Vec::new(), replaced: Vec::new() };
    let Some(sh) = wb.sheets.get(si) else {
        return out;
    };
    let named = |name: &str| sh.tables.iter().find(|t| t.name.eq_ignore_ascii_case(name));
    let own_total = |table: &sheetcore::table::Table, c: u32| {
        sh.authored_input(table.range.2, c).is_none_or(|cell| {
            cell.is_blank()
                || match &cell.formula {
                    Some(f) => f.trim_start_matches('=').to_ascii_uppercase().starts_with("SUBTOTAL("),
                    None => c == table.range.1 && cell.value.as_str() == Some("总计"),
                }
        })
    };
    for intent in intents {
        let rect = match intent {
            TableIntent::MakeTable { range, .. }
            | TableIntent::ApplyTheme { table_name: None, range, .. } => {
                let rect = (
                    range.0.min(range.2),
                    range.1.min(range.3),
                    range.0.max(range.2),
                    range.1.max(range.3),
                );
                if rect.3 - rect.1 < sheetcore::table_sync::MAX_NEW_TABLE_COLS
                    && let Ok((_, headers)) =
                        sheetcore::table_sync::new_table_headers(wb, si, rect)
                {
                    out.replaced.extend(headers.into_iter().map(|(c, name)| (rect.0, c, Some(name))));
                }
                Some(rect)
            }
            TableIntent::ToggleTotalsRow { table_name, .. } => named(table_name).map(|t| {
                if t.totals_row {
                    out.replaced.extend(
                        (t.range.1..=t.range.3)
                            .filter(|&c| !own_total(t, c))
                            .map(|c| (t.range.2, c, None)),
                    );
                }
                t.range
            }),
            TableIntent::SetTotalsFn { table_name, col, fn_name, .. } => named(table_name).map(|t| {
                if t.totals_row && !own_total(t, *col) {
                    let text = (fn_name != "none").then(|| format!("汇总：{fn_name}"));
                    out.replaced.push((t.range.2, *col, text));
                }
                t.range
            }),
            TableIntent::ApplyTheme { table_name: Some(name), .. }
            | TableIntent::ConvertToRange { table_name: name, .. }
            | TableIntent::RenameColumn { table_name: name, .. } => named(name).map(|t| t.range),
            TableIntent::ApplyRoomPatch { .. } => None,
        };
        if let Some(rect) = rect
            && !out.rects.contains(&rect)
        {
            out.rects.push(rect);
        }
    }
    out.replaced.sort_by_key(|&(r, c, _)| (r, c));
    out.replaced.dedup_by_key(|&mut (r, c, _)| (r, c));
    out
}

fn normalize_totals_fn_name(raw: &str) -> Result<String, String> {
    let norm = match raw.trim().to_ascii_lowercase().as_str() {
        "none" | "" => "none",
        "sum" => "sum",
        "average" | "avg" => "average",
        "count" => "count",
        "countnums" | "count_nums" => "countNums",
        "max" => "max",
        "min" => "min",
        "stddev" | "std_dev" => "stdDev",
        "var" => "var",
        other => {
            return Err(format!(
                "不支持的表格汇总函数 '{other}'（支持 none/sum/average/count/countNums/max/min/stdDev/var）"
            ));
        }
    };
    if norm != "none" && totals_fn_code(norm).is_none() {
        return Err(format!("无效的表格汇总函数 '{raw}'"));
    }
    Ok(norm.to_owned())
}

fn resolve_table_col(
    table: &sheetcore::table::Table,
    key: &str,
) -> Result<(usize, u32), String> {
    let trimmed = key.trim();
    if let Some(pos) = table
        .columns
        .iter()
        .position(|c| c.eq_ignore_ascii_case(trimmed))
    {
        return Ok((pos, table.range.1 + pos as u32));
    }
    if let Some(sheet_col) = parse_col_letters(trimmed)
        && sheet_col >= table.range.1
        && sheet_col <= table.range.3
    {
        return Ok(((sheet_col - table.range.1) as usize, sheet_col));
    }
    if let Ok(idx) = trimmed.parse::<usize>()
        && idx < table.columns.len()
    {
        return Ok((idx, table.range.1 + idx as u32));
    }
    Err(format!("超级表「{}」中不存在列 '{key}'", table.name))
}

/// Plan one or more `TableIntent`s for an Excel Table (`ListObject`) operation
/// (`"create"`, `"update"`, `"convert_to_range"`, `"delete"`).
pub(super) fn plan_table_intents(
    wb: &Workbook,
    si: usize,
    rect: (u32, u32, u32, u32),
    spec: &JsonValue,
) -> Result<(Vec<TableIntent>, String), String> {
    let sh = sheet_at(wb, si)?;
    let rect = normalize_rect(rect)?;
    let obj = spec
        .as_object()
        .ok_or_else(|| "超级表参数必须为对象".to_string())?;
    let op = spec_action(spec)?
        .ok_or_else(|| "超级表操作缺少 op/action".to_string())?;

    match op.as_str() {
        "create" => {
            if rect.0 >= rect.2 {
                return Err("创建超级表至少需要 2 行（标题行 + 数据行）".into());
            }
            let style_name = obj
                .get("style_name")
                .and_then(JsonValue::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let paint_cells = obj
                .get("paint_cells")
                .and_then(JsonValue::as_bool)
                .unwrap_or(true);
            let mut preview = format!("在 {} 创建超级表", rect_a1(rect));
            if let Some(name) = ["table_name", "name"]
                .iter()
                .find_map(|key| obj.get(*key).and_then(JsonValue::as_str))
                .map(str::trim)
                .filter(|name| !name.is_empty())
            {
                preview.push_str(&format!("（名称由系统自动分配，未采用「{name}」）"));
            }
            Ok((
                vec![TableIntent::MakeTable {
                    sheet: si,
                    range: rect,
                    style_name,
                    paint_cells,
                }],
                preview,
            ))
        }
        "convert_to_range" | "delete" => {
            let table = find_table(sh, rect, obj)?;
            let preview = format!("将超级表「{}」转换为普通区域", table.name);
            Ok((
                vec![TableIntent::ConvertToRange {
                    sheet: si,
                    table_name: table.name.clone(),
                }],
                preview,
            ))
        }
        "update" => {
            let table = find_table(sh, rect, obj)?;
            let table_name = table.name.clone();
            let mut intents = Vec::new();
            let mut descs = Vec::new();

            if let Some(style) = obj
                .get("style_name")
                .and_then(JsonValue::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                intents.push(TableIntent::ApplyTheme {
                    sheet: si,
                    table_name: Some(table_name.clone()),
                    range: table.range,
                    style_name: style.to_owned(),
                });
                descs.push(format!("样式={style}"));
            }

            if let Some(rename_obj) = obj.get("rename_column").and_then(JsonValue::as_object) {
                let col_key = rename_obj
                    .get("col")
                    .or_else(|| rename_obj.get("column"))
                    .or_else(|| rename_obj.get("old_name"))
                    .and_then(JsonValue::as_str)
                    .map(str::to_owned)
                    .or_else(|| {
                        rename_obj
                            .get("col_index")
                            .and_then(JsonValue::as_u64)
                            .map(|n| n.to_string())
                    })
                    .ok_or_else(|| "rename_column 缺少 col / col_index".to_string())?;
                let (col_index, _) = resolve_table_col(table, &col_key)?;
                let new_name = rename_obj
                    .get("new_name")
                    .and_then(JsonValue::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "rename_column 缺少非空 new_name".to_string())?;
                intents.push(TableIntent::RenameColumn {
                    sheet: si,
                    table_name: table_name.clone(),
                    col_index,
                    new_name: new_name.to_owned(),
                    header_style: None,
                });
                descs.push(format!("列重命名为「{new_name}」"));
            }

            let mut toggled_totals_on = false;
            if let Some(want_totals) = obj.get("totals_row").and_then(JsonValue::as_bool)
                && want_totals != table.totals_row
            {
                intents.push(TableIntent::ToggleTotalsRow {
                    sheet: si,
                    table_name: table_name.clone(),
                });
                toggled_totals_on = want_totals;
                descs.push(if want_totals {
                    "开启汇总行".into()
                } else {
                    "关闭汇总行".into()
                });
            }

            if let Some(fns_val) = obj.get("totals_fns").or_else(|| obj.get("totals_fn")) {
                if let Some(map) = fns_val.as_object() {
                    if let (Some(col_v), Some(fn_v)) = (
                        map.get("col").or_else(|| map.get("column")),
                        map.get("fn_name").or_else(|| map.get("func")),
                    ) {
                        let col_str = col_v
                            .as_str()
                            .map(str::to_owned)
                            .or_else(|| col_v.as_u64().map(|n| n.to_string()))
                            .ok_or_else(|| "totals_fn.col 格式无效".to_string())?;
                        let (_, sheet_col) = resolve_table_col(table, &col_str)?;
                        let fn_name = normalize_totals_fn_name(
                            fn_v.as_str()
                                .ok_or_else(|| "totals_fn.fn_name 必须为字符串".to_string())?,
                        )?;
                        intents.push(TableIntent::SetTotalsFn {
                            sheet: si,
                            table_name: table_name.clone(),
                            col: sheet_col,
                            fn_name: fn_name.clone(),
                        });
                        descs.push(format!("{}列汇总={fn_name}", col_label(sheet_col)));
                    } else {
                        for (k, v) in map {
                            let (_, sheet_col) = resolve_table_col(table, k)?;
                            let fn_name = normalize_totals_fn_name(
                                v.as_str()
                                    .ok_or_else(|| format!("totals_fns[{k}] 必须为字符串"))?,
                            )?;
                            intents.push(TableIntent::SetTotalsFn {
                                sheet: si,
                                table_name: table_name.clone(),
                                col: sheet_col,
                                fn_name: fn_name.clone(),
                            });
                            descs.push(format!("{k}={fn_name}"));
                        }
                    }
                } else if let Some(arr) = fns_val.as_array() {
                    if arr.len() > table.columns.len() {
                        return Err("totals_fns 数组长度超过表格列数".into());
                    }
                    for (i, item) in arr.iter().enumerate() {
                        let fn_name = normalize_totals_fn_name(
                            item.as_str()
                                .ok_or_else(|| format!("totals_fns[{i}] 必须为字符串"))?,
                        )?;
                        let existing = table
                            .totals_fns
                            .get(i)
                            .map(String::as_str)
                            .unwrap_or("none");
                        if fn_name != existing || (toggled_totals_on && fn_name != "none") {
                            let sheet_col = table.range.1 + i as u32;
                            intents.push(TableIntent::SetTotalsFn {
                                sheet: si,
                                table_name: table_name.clone(),
                                col: sheet_col,
                                fn_name: fn_name.clone(),
                            });
                            descs.push(format!("{}列汇总={fn_name}", col_label(sheet_col)));
                        }
                    }
                } else {
                    return Err("totals_fns 必须为对象或数组".into());
                }
            }

            if intents.is_empty() {
                return Err(format!("超级表「{table_name}」未指定任何有效变更"));
            }
            let preview = format!("更新超级表「{table_name}」（{}）", descs.join("，"));
            Ok((intents, preview))
        }
        other => Err(format!(
            "不支持的超级表操作 '{other}'（支持 create/update/convert_to_range/delete）"
        )),
    }
}

fn normalize_shape_key(s: &str) -> String {
    s.chars()
        .filter(|c| !matches!(c, '_' | '-' | ' ' | '\t'))
        .flat_map(char::to_lowercase)
        .collect()
}

/// Parse any of the 52 supported `ShapeKind` names (PascalCase, snake_case, kebab-case,
/// OOXML `prstGeom`, English label, Chinese label, or common aliases).
pub(super) fn parse_shape_kind(raw: &str) -> Option<ShapeKind> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(exact) = ShapeKind::from_tag(trimmed) {
        return Some(exact);
    }
    let norm = normalize_shape_key(trimmed);
    for kind in ShapeKind::ALL {
        if normalize_shape_key(kind.tag()) == norm
            || normalize_shape_key(kind.prst_geom()) == norm
            || normalize_shape_key(kind.label_en()) == norm
            || kind.label() == trimmed
        {
            return Some(kind);
        }
    }
    match norm.as_str() {
        "rectangle" | "box" => Some(ShapeKind::Rect),
        "oval" | "circle" => Some(ShapeKind::Ellipse),
        "arrow" | "arrowright" => Some(ShapeKind::RightArrow),
        "arrowleft" => Some(ShapeKind::LeftArrow),
        "arrowup" => Some(ShapeKind::UpArrow),
        "arrowdown" => Some(ShapeKind::DownArrow),
        "cross" => Some(ShapeKind::Plus),
        "star" => Some(ShapeKind::Star5),
        "textbox" | "text" => Some(ShapeKind::TextBox),
        "roundrect" | "roundedrectangle" => Some(ShapeKind::RoundedRect),
        _ => None,
    }
}

fn parse_line_dash(raw: &str) -> Result<ShapeLineDash, String> {
    match normalize_shape_key(raw).as_str() {
        "solid" => Ok(ShapeLineDash::Solid),
        "dash" | "sysdash" => Ok(ShapeLineDash::Dash),
        "dot" | "sysdot" => Ok(ShapeLineDash::Dot),
        "dashdot" | "sysdashdot" => Ok(ShapeLineDash::DashDot),
        "longdash" | "lgdash" => Ok(ShapeLineDash::LongDash),
        _ => Err(format!("不支持的线条虚线样式 '{raw}'（支持 solid/dash/dot/dash_dot/long_dash）")),
    }
}

fn parse_arrow_end(raw: &str) -> Result<ShapeArrowEnd, String> {
    match normalize_shape_key(raw).as_str() {
        "none" | "" => Ok(ShapeArrowEnd::None),
        "triangle" => Ok(ShapeArrowEnd::Triangle),
        "stealth" => Ok(ShapeArrowEnd::Stealth),
        "open" | "arrow" | "openarrow" => Ok(ShapeArrowEnd::Open),
        "oval" | "circle" => Ok(ShapeArrowEnd::Oval),
        "diamond" => Ok(ShapeArrowEnd::Diamond),
        _ => Err(format!(
            "不支持的箭头端点样式 '{raw}'（支持 none/triangle/stealth/open/oval/diamond）"
        )),
    }
}

fn parse_h_align(v: &JsonValue) -> Result<u8, String> {
    if let Some(n) = v.as_u64() {
        return match n {
            0..=2 => Ok(n as u8),
            _ => Err("align 必须为 0(左)/1(中)/2(右)".into()),
        };
    }
    if let Some(s) = v.as_str() {
        return match s.trim().to_ascii_lowercase().as_str() {
            "left" => Ok(0),
            "center" | "middle" => Ok(1),
            "right" => Ok(2),
            other => Err(format!("不支持的水平对齐 '{other}'")),
        };
    }
    Err("align 格式无效".into())
}

fn parse_v_align(v: &JsonValue) -> Result<u8, String> {
    if let Some(n) = v.as_u64() {
        return match n {
            0..=2 => Ok(n as u8),
            _ => Err("v_align 必须为 0(顶)/1(中)/2(底)".into()),
        };
    }
    if let Some(s) = v.as_str() {
        return match s.trim().to_ascii_lowercase().as_str() {
            "top" => Ok(0),
            "middle" | "center" => Ok(1),
            "bottom" => Ok(2),
            other => Err(format!("不支持的垂直对齐 '{other}'")),
        };
    }
    Err("v_align 格式无效".into())
}

/// The cells a shape covers, as `anchor` takes them. An end at offset 0 lies on
/// the edge before its cell.
pub(super) fn shape_cells(tb: &TextBox) -> (u32, u32, u32, u32) {
    let (c1, _, r1, _) = tb.from;
    let (c2, cx, r2, ry) = tb.to;
    let last = |first: u32, end: u32, offset: i64| {
        if offset <= 0 && end > first { end - 1 } else { end }
    };
    (r1, c1, last(r1, r2, ry), last(c1, c2, cx))
}

fn apply_shape_anchor(tb: &mut TextBox, sh: &Sheet, anchor_str: &str) -> Result<(), String> {
    let rect = parse_a1_range(anchor_str.trim())
        .ok_or_else(|| format!("形状锚点 anchor 格式无效: {anchor_str}"))?;
    let (r1, c1, r2, c2) = normalize_rect(rect)?;
    if r1 == r2 && c1 == c2 {
        let (w, h) = tb.kind.default_size_px();
        let x = sh.cols.pos(c1);
        let y = sh.rows.pos(r1);
        tb.set_rect_px(&sh.cols, &sh.rows, x, y, w, h);
    } else {
        tb.from = (c1, 0, r1, 0);
        let (to_c, to_cx) = if c2 + 1 < MAX_COLS {
            (c2 + 1, 0)
        } else {
            (c2, px_to_emu(sh.cols.size(c2).max(16.0)))
        };
        let (to_r, to_ry) = if r2 + 1 < MAX_ROWS {
            (r2 + 1, 0)
        } else {
            (r2, px_to_emu(sh.rows.size(r2).max(12.0)))
        };
        tb.to = (to_c, to_cx, to_r, to_ry);
    }
    Ok(())
}

fn apply_shape_properties(
    tb: &mut TextBox,
    sh: &Sheet,
    obj: &serde_json::Map<String, JsonValue>,
) -> Result<(), String> {
    if let Some(kind_v) = obj.get("kind").or_else(|| obj.get("shape_kind")) {
        let s = kind_v
            .as_str()
            .ok_or_else(|| "形状 kind 必须为字符串".to_string())?;
        let new_kind = parse_shape_kind(s).ok_or_else(|| format!("不支持的形状类型 '{s}'"))?;
        if new_kind != tb.kind {
            tb.kind = new_kind;
            tb.imported_guides = None;
            let (ha, ta) = new_kind.default_arrows();
            tb.head_arrow = ha;
            tb.tail_arrow = ta;
            let (a1, a2) = new_kind.default_adjs();
            tb.adj1 = a1;
            tb.adj2 = a2;
            let caps = new_kind.capabilities();
            if !caps.supports_fill {
                tb.fill = None;
            }
            if !caps.supports_no_outline && tb.line.is_none() {
                tb.line = Some([47, 82, 143]);
            }
            if !caps.supports_text {
                tb.text.clear();
            }
            if !caps.supports_rotation {
                tb.rot_deg = 0.0;
            }
        }
    }

    let caps = tb.kind.capabilities();

    if let Some(anchor_v) = obj
        .get("anchor")
        .or_else(|| obj.get("range"))
        .or_else(|| obj.get("cell"))
    {
        let s = anchor_v
            .as_str()
            .ok_or_else(|| "形状 anchor 必须为 A1 地址或区域字符串".to_string())?;
        apply_shape_anchor(tb, sh, s)?;
    }
    if let Some(name_v) = obj.get("name") {
        let s = name_v
            .as_str()
            .ok_or_else(|| "形状 name 必须为字符串".to_string())?
            .trim();
        if !s.is_empty() {
            tb.name = s.to_owned();
        }
    }
    if let Some(text_v) = obj.get("text") {
        let s = text_v
            .as_str()
            .ok_or_else(|| "形状 text 必须为字符串".to_string())?;
        if caps.supports_text {
            tb.text = s.to_owned();
        }
    }
    if let Some(sz_v) = obj.get("font_size") {
        let sz = sz_v
            .as_f64()
            .ok_or_else(|| "font_size 必须为数字".to_string())? as f32;
        if !sz.is_finite() || sz <= 0.0 {
            return Err("font_size 必须为正数".into());
        }
        tb.size = sz.clamp(6.0, 200.0);
    }
    if let Some(v) = obj.get("bold") {
        tb.bold = v.as_bool().ok_or_else(|| "bold 必须为布尔值".to_string())?;
    }
    if let Some(v) = obj.get("italic") {
        tb.italic = v
            .as_bool()
            .ok_or_else(|| "italic 必须为布尔值".to_string())?;
    }
    if let Some(v) = obj.get("underline") {
        tb.underline = v
            .as_bool()
            .ok_or_else(|| "underline 必须为布尔值".to_string())?;
    }
    if let Some(v) = obj.get("color_hex") {
        let s = v
            .as_str()
            .ok_or_else(|| "color_hex 必须为十六进制颜色字符串".to_string())?;
        tb.color = parse_hex_rgb(s).ok_or_else(|| format!("无效的文字颜色: {s}"))?;
    }
    if let Some(v) = obj.get("fill_hex") {
        if caps.supports_fill {
            if v.is_null() {
                tb.fill = None;
            } else if let Some(s) = v.as_str() {
                if s.trim().is_empty() || s.trim().eq_ignore_ascii_case("none") {
                    tb.fill = None;
                } else {
                    tb.fill =
                        Some(parse_hex_rgb(s).ok_or_else(|| format!("无效的填充色: {s}"))?);
                }
            } else {
                return Err("fill_hex 必须为十六进制颜色字符串或 null".into());
            }
        }
    }
    if let Some(v) = obj.get("fill_alpha") {
        if caps.supports_fill {
            let a = v
                .as_u64()
                .and_then(|n| u8::try_from(n).ok())
                .ok_or_else(|| "fill_alpha 必须为 0..=255 整数".to_string())?;
            tb.fill_alpha = a;
        }
    }
    if let Some(v) = obj.get("line_hex") {
        if v.is_null() {
            if caps.supports_no_outline {
                tb.line = None;
            }
        } else if let Some(s) = v.as_str() {
            if s.trim().is_empty() || s.trim().eq_ignore_ascii_case("none") {
                if caps.supports_no_outline {
                    tb.line = None;
                }
            } else {
                tb.line = Some(parse_hex_rgb(s).ok_or_else(|| format!("无效的边框色: {s}"))?);
            }
        } else {
            return Err("line_hex 必须为十六进制颜色字符串或 null".into());
        }
    }
    if let Some(v) = obj.get("line_width_pt") {
        let w = v
            .as_f64()
            .ok_or_else(|| "line_width_pt 必须为数字".to_string())? as f32;
        if !w.is_finite() || w < 0.0 {
            return Err("line_width_pt 必须为非负数".into());
        }
        tb.line_width_pt = w.clamp(0.25, 24.0);
    }
    if let Some(v) = obj.get("line_dash") {
        let s = v
            .as_str()
            .ok_or_else(|| "line_dash 必须为字符串".to_string())?;
        tb.line_dash = parse_line_dash(s)?;
    }
    if let Some(v) = obj.get("head_arrow") {
        let s = v
            .as_str()
            .ok_or_else(|| "head_arrow 必须为字符串".to_string())?;
        let end = parse_arrow_end(s)?;
        if caps.supports_arrows {
            tb.head_arrow = end;
        }
    }
    if let Some(v) = obj.get("tail_arrow") {
        let s = v
            .as_str()
            .ok_or_else(|| "tail_arrow 必须为字符串".to_string())?;
        let end = parse_arrow_end(s)?;
        if caps.supports_arrows {
            tb.tail_arrow = end;
        }
    }
    if let Some(v) = obj.get("rot_deg") {
        let deg = v
            .as_f64()
            .ok_or_else(|| "rot_deg 必须为数字".to_string())? as f32;
        if !deg.is_finite() {
            return Err("rot_deg 必须为有限数字".into());
        }
        if caps.supports_rotation {
            tb.rot_deg = deg.rem_euclid(360.0);
        }
    }
    if let Some(v) = obj.get("align") {
        tb.align = parse_h_align(v)?;
    }
    if let Some(v) = obj.get("v_align") {
        tb.v_align = parse_v_align(v)?;
    }
    if let Some(v) = obj.get("wrap") {
        tb.wrap = v.as_bool().ok_or_else(|| "wrap 必须为布尔值".to_string())?;
    }
    if let Some(v) = obj.get("shadow") {
        tb.shadow = v
            .as_bool()
            .ok_or_else(|| "shadow 必须为布尔值".to_string())?;
    }
    Ok(())
}

fn find_shape_index(sh: &Sheet, obj: &serde_json::Map<String, JsonValue>) -> Result<usize, String> {
    if let Some(idx_v) = obj.get("index") {
        let idx = idx_v
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(|| "形状 index 必须为非负整数".to_string())?;
        if idx >= sh.textboxes.len() {
            return Err(format!(
                "形状索引 {idx} 超出范围（当前工作表共有 {} 个形状）",
                sh.textboxes.len()
            ));
        }
        return Ok(idx);
    }
    if let Some(id_v) = obj.get("id").and_then(JsonValue::as_u64) {
        let id = u32::try_from(id_v).map_err(|_| "形状 id 超出范围".to_string())?;
        return sh
            .textboxes
            .iter()
            .position(|tb| tb.id == id)
            .ok_or_else(|| format!("未找到 id={id} 的形状"));
    }
    if let Some(name) = obj
        .get("target_name")
        .or_else(|| obj.get("name"))
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return sh
            .textboxes
            .iter()
            .position(|tb| tb.name.eq_ignore_ascii_case(name))
            .ok_or_else(|| format!("未找到名为「{name}」的形状"));
    }
    if let Some(cell) = obj
        .get("cell")
        .or_else(|| obj.get("anchor"))
        .and_then(JsonValue::as_str)
    {
        let (r, c) = parse_cell_ignoring_dollar(cell.trim())
            .ok_or_else(|| format!("无效的锚点单元格地址: {cell}"))?;
        return sh
            .textboxes
            .iter()
            .position(|tb| {
                let (r1, c1, r2, c2) = tb.covered_cells();
                (r1..=r2).contains(&r) && (c1..=c2).contains(&c)
            })
            .ok_or_else(|| format!("单元格 {cell} 处未找到形状"));
    }
    Err("请通过 index、id、name 或 cell 指定目标形状".into())
}

/// Plan creating, updating, or deleting a shape / textbox (all 52 `ShapeKind`s) as a
/// collaborative `CanvasObjectsPatch`.
pub(super) fn plan_shape_canvas_patch(
    wb: &Workbook,
    si: usize,
    spec: &JsonValue,
) -> Result<(CanvasObjectsPatch, String), String> {
    let sh = sheet_at(wb, si)?;
    let obj = spec
        .as_object()
        .ok_or_else(|| "形状参数必须为对象".to_string())?;
    let op = spec_action(spec)?
        .ok_or_else(|| "形状操作缺少 op/action（支持 create/update/delete）".to_string())?;

    match op.as_str() {
        "create" => {
            let kind = match obj.get("kind").or_else(|| obj.get("shape_kind")) {
                Some(v) => {
                    let s = v
                        .as_str()
                        .ok_or_else(|| "形状 kind 必须为字符串".to_string())?;
                    parse_shape_kind(s).ok_or_else(|| format!("不支持的形状类型 '{s}'"))?
                }
                None => ShapeKind::TextBox,
            };
            let caps = kind.capabilities();
            let (head_arrow, tail_arrow) = kind.default_arrows();
            let (adj1, adj2) = kind.default_adjs();
            let default_fill = if !caps.supports_fill {
                None
            } else if kind == ShapeKind::TextBox {
                Some([255, 255, 255])
            } else {
                Some([68, 114, 196])
            };
            let default_line = if kind == ShapeKind::TextBox {
                Some([0x7F, 0x7F, 0x7F])
            } else {
                Some([47, 82, 143])
            };
            let mut tb = TextBox {
                id: next_stable_textbox_id(&sh.textboxes),
                name: format!("{} {}", kind.label(), sh.textboxes.len() + 1),
                kind,
                fill: default_fill,
                line: default_line,
                head_arrow,
                tail_arrow,
                adj1,
                adj2,
                ..TextBox::default()
            };
            if !obj.contains_key("anchor")
                && !obj.contains_key("range")
                && !obj.contains_key("cell")
            {
                apply_shape_anchor(&mut tb, sh, "B2")?;
            }
            apply_shape_properties(&mut tb, sh, obj)?;
            let label = format!("插入{}", tb.kind.label());
            let preview = format!("创建形状「{}」（{}）", tb.name, tb.kind.label());
            let mut after = sh.textboxes.clone();
            after.push(tb);
            let patch = CanvasObjectsPatch::prepare_textboxes(wb, si, &after, label)
                .map_err(|e| e.message())?;
            Ok((patch, preview))
        }
        "update" => {
            let idx = find_shape_index(sh, obj)?;
            let mut after = sh.textboxes.clone();
            let orig_name = after[idx].name.clone();
            // Avoid interpreting lookup keys (`name`, `cell`, `anchor`) as mutations unless
            // explicitly supplied via `new_name` / `new_anchor` / `range` (or when located by id/index).
            let has_explicit_id = obj.get("index").is_some()
                || obj.get("id").is_some()
                || obj.get("target_name").is_some();
            let has_name_lookup = !has_explicit_id
                && obj
                    .get("name")
                    .and_then(JsonValue::as_str)
                    .is_some_and(|s| !s.trim().is_empty());
            let located_by_cell_or_anchor = !has_explicit_id && !has_name_lookup;
            let mut update_obj = obj.clone();
            if !has_explicit_id {
                update_obj.remove("name");
            }
            if located_by_cell_or_anchor {
                update_obj.remove("cell");
                update_obj.remove("anchor");
            }
            if let Some(new_name) = obj.get("new_name").cloned() {
                update_obj.insert("name".to_owned(), new_name);
            }
            if let Some(new_anchor) = obj.get("new_anchor").cloned() {
                update_obj.insert("anchor".to_owned(), new_anchor);
            }
            // An anchor copied from a read names the cells the shape already covers.
            // Snapping to them would resize a shape that ends partway into a cell.
            let covered = shape_cells(&after[idx]);
            update_obj.retain(|key, value| {
                !matches!(key.as_str(), "anchor" | "range" | "cell")
                    || value
                        .as_str()
                        .and_then(|s| parse_a1_range(s.trim()))
                        .and_then(|rect| normalize_rect(rect).ok())
                        != Some(covered)
            });
            apply_shape_properties(&mut after[idx], sh, &update_obj)?;
            let label = format!("修改形状 {orig_name}");
            let preview = format!("更新形状「{}」（{}）", after[idx].name, after[idx].kind.label());
            let patch = CanvasObjectsPatch::prepare_textboxes(wb, si, &after, label)
                .map_err(|e| e.message())?;
            Ok((patch, preview))
        }
        "delete" | "remove" => {
            let idx = find_shape_index(sh, obj)?;
            let name = sh.textboxes[idx].name.clone();
            let label = format!("删除形状 {name}");
            let preview = format!("删除形状「{name}」");
            let patch = CanvasObjectsPatch::prepare_delete_objects(wb, si, &[], &[], &[idx], label)
                .map_err(|e| e.message())?;
            Ok((patch, preview))
        }
        other => Err(format!("不支持的形状操作 '{other}'（支持 create/update/delete）")),
    }
}

/// Plan creating or clearing sparklines as a Gen-6 CAS `SheetMetaKind::Sparklines`.
pub(super) fn plan_sparklines_meta(
    wb: &Workbook,
    si: usize,
    spec: &JsonValue,
) -> Result<(SheetMetaKind, String), String> {
    let sh = sheet_at(wb, si)?;
    let obj = spec
        .as_object()
        .ok_or_else(|| "迷你图参数必须为对象".to_string())?;
    let op = spec_action(spec)?
        .ok_or_else(|| "迷你图操作缺少 op/action（支持 create/clear）".to_string())?;
    let before = wb
        .capture_sparklines_canonical(si)
        .ok_or_else(|| "目标工作表不存在".to_string())?;

    match op.as_str() {
        "clear" | "delete" => {
            let mut after = before.clone();
            let scope_desc = if let Some(loc_raw) = obj
                .get("location_range")
                .or_else(|| obj.get("location"))
                .or_else(|| obj.get("range"))
                .or_else(|| obj.get("cell"))
                .and_then(JsonValue::as_str)
            {
                let loc = parse_a1_range(loc_raw.trim())
                    .ok_or_else(|| format!("迷你图位置范围无效: {loc_raw}"))?;
                let (r1, c1, r2, c2) = normalize_rect(loc)?;
                after.retain(|s| !((r1..=r2).contains(&s.r) && (c1..=c2).contains(&s.c)));
                rect_a1((r1, c1, r2, c2))
            } else if obj.get("all").and_then(JsonValue::as_bool) == Some(true) {
                after.clear();
                format!("整表 {}", sh.name)
            } else {
                return Err("清除迷你图需要指定 location_range（或设置 all=true）".into());
            };
            if after == before {
                return Err(format!("{scope_desc} 内没有可清除的迷你图"));
            }
            let removed = before.len().saturating_sub(after.len());
            let preview = format!("清除 {scope_desc} 内的 {removed} 条迷你图");
            Ok((SheetMetaKind::Sparklines { before, after }, preview))
        }
        "create" | "set" | "update" => {
            let loc_raw = obj
                .get("location_range")
                .or_else(|| obj.get("location"))
                .or_else(|| obj.get("cell"))
                .and_then(JsonValue::as_str)
                .ok_or_else(|| "创建迷你图缺少 location_range".to_string())?;
            let loc = normalize_rect(
                parse_a1_range(loc_raw.trim())
                    .ok_or_else(|| format!("location_range 格式无效: {loc_raw}"))?,
            )?;
            let loc_area = rect_area(loc);
            if loc_area > MAX_SPARKLINE_LOCATIONS {
                return Err(format!("迷你图位置范围超出上限 ({MAX_SPARKLINE_LOCATIONS} 格)"));
            }

            let src_raw = obj
                .get("source_range")
                .or_else(|| obj.get("source"))
                .and_then(JsonValue::as_str)
                .ok_or_else(|| "创建迷你图缺少 source_range".to_string())?;
            let (parsed_sheet, raw_srect) = parse_sparkline_ref(src_raw)
                .ok_or_else(|| format!("source_range 格式无效: {src_raw}"))?;
            let srect = normalize_rect(raw_srect)?;

            let explicit_sheet = obj
                .get("source_sheet")
                .and_then(JsonValue::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let source_sheet = match explicit_sheet.or(parsed_sheet) {
                Some(name) if !name.eq_ignore_ascii_case(&sh.name) => {
                    let canonical = wb
                        .sheets
                        .iter()
                        .find(|s| s.name.eq_ignore_ascii_case(&name))
                        .map(|s| s.name.clone())
                        .ok_or_else(|| format!("迷你图数据源工作表「{name}」不存在"))?;
                    Some(canonical)
                }
                _ => None,
            };

            let kind = match obj
                .get("kind")
                .and_then(JsonValue::as_str)
                .unwrap_or("line")
                .trim()
                .to_ascii_lowercase()
                .as_str()
            {
                "line" => SparkKind::Line,
                "column" | "bar" => SparkKind::Column,
                "win_loss" | "winloss" | "stacked" => SparkKind::WinLoss,
                other => return Err(format!("不支持的迷你图类型 '{other}'（支持 line/column/win_loss）")),
            };

            let color = match obj.get("color_hex").and_then(JsonValue::as_str) {
                Some(s) if !s.trim().is_empty() => {
                    parse_hex_rgb(s).ok_or_else(|| format!("无效的迷你图颜色: {s}"))?
                }
                _ => [0x37, 0x60, 0x92],
            };
            let empty = match obj
                .get("empty")
                .and_then(JsonValue::as_str)
                .unwrap_or("gap")
                .trim()
                .to_ascii_lowercase()
                .as_str()
            {
                "gap" => EmptyAs::Gap,
                "zero" => EmptyAs::Zero,
                "connect" | "span" => EmptyAs::Connect,
                other => return Err(format!("不支持的空单元格处理方式 '{other}'（支持 gap/zero/connect）")),
            };
            let markers = obj.get("markers").and_then(JsonValue::as_bool).unwrap_or(false);
            let high = obj.get("high").and_then(JsonValue::as_bool).unwrap_or(false);
            let low = obj.get("low").and_then(JsonValue::as_bool).unwrap_or(false);
            let first = obj.get("first").and_then(JsonValue::as_bool).unwrap_or(false);
            let last = obj.get("last").and_then(JsonValue::as_bool).unwrap_or(false);
            let negative = obj
                .get("negative")
                .and_then(JsonValue::as_bool)
                .unwrap_or(kind == SparkKind::WinLoss);
            let axis = obj.get("axis").and_then(JsonValue::as_bool).unwrap_or(false);

            let loc_rows = loc.2 - loc.0 + 1;
            let loc_cols = loc.3 - loc.1 + 1;
            let src_rows = srect.2 - srect.0 + 1;
            let src_cols = srect.3 - srect.1 + 1;
            let mut pairs: Vec<((u32, u32), (u32, u32, u32, u32))> = Vec::new();
            if loc_area == 1 {
                pairs.push(((loc.0, loc.1), srect));
            } else if loc_cols == 1 && src_rows == loc_rows {
                for i in 0..loc_rows {
                    pairs.push(((loc.0 + i, loc.1), (srect.0 + i, srect.1, srect.0 + i, srect.3)));
                }
            } else if loc_rows == 1 && src_cols == loc_cols {
                for j in 0..loc_cols {
                    pairs.push(((loc.0, loc.1 + j), (srect.0, srect.1 + j, srect.2, srect.1 + j)));
                }
            } else {
                return Err(
                    "迷你图位置范围与数据范围维度不匹配（支持单格、单列逐行或单行逐列一一对应）"
                        .into(),
                );
            }

            let mut by_pos: BTreeMap<(u32, u32), Sparkline> = before
                .iter()
                .cloned()
                .map(|sp| ((sp.c, sp.r), sp))
                .collect();
            for ((r, c), rect) in &pairs {
                by_pos.insert(
                    (*c, *r),
                    Sparkline {
                        r: *r,
                        c: *c,
                        source_sheet: source_sheet.clone(),
                        rect: *rect,
                        kind,
                        color,
                        markers,
                        high,
                        low,
                        first,
                        last,
                        negative,
                        axis,
                        empty,
                    },
                );
            }
            let after: Vec<Sparkline> = by_pos.into_values().collect();
            if after == before {
                return Err("迷你图配置未发生变化".into());
            }
            let preview = format!(
                "在 {} 创建 {} 条{}迷你图（数据源 {}）",
                rect_a1(loc),
                pairs.len(),
                kind.label(),
                rect_a1(srect)
            );
            Ok((SheetMetaKind::Sparklines { before, after }, preview))
        }
        other => Err(format!("不支持的迷你图操作 '{other}'（支持 create/clear）")),
    }
}

fn parse_defined_name_scope(
    wb: &Workbook,
    v: Option<&JsonValue>,
) -> Result<Option<usize>, String> {
    let Some(val) = v else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    if let Some(s) = val.as_str() {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        let idx = wb
            .sheets
            .iter()
            .position(|sh| sh.name.eq_ignore_ascii_case(trimmed))
            .ok_or_else(|| format!("未找到作用域工作表「{trimmed}」"))?;
        return Ok(Some(idx));
    }
    if let Some(n) = val.as_u64() {
        let idx = usize::try_from(n).map_err(|_| "作用域工作表索引无效".to_string())?;
        if idx >= wb.sheets.len() {
            return Err(format!("作用域工作表索引 {idx} 超出范围"));
        }
        return Ok(Some(idx));
    }
    Err("scope_sheet 必须为工作表名称、索引或 null".into())
}

fn find_defined_name_index(
    wb: &Workbook,
    obj: &serde_json::Map<String, JsonValue>,
    name: &str,
    explicit_scope: bool,
    scope: Option<usize>,
) -> Result<usize, String> {
    if let Some(idx_v) = obj.get("index") {
        let idx = idx_v
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(|| "定义名称 index 必须为非负整数".to_string())?;
        if idx >= wb.defined_names().len() {
            return Err(format!("定义名称索引 {idx} 超出范围"));
        }
        return Ok(idx);
    }
    let names = wb.defined_names();
    if explicit_scope {
        return names
            .iter()
            .position(|(n, sc, _)| *sc == scope && n.eq_ignore_ascii_case(name))
            .ok_or_else(|| format!("未找到定义名称「{name}」"));
    }
    let matches: Vec<usize> = names
        .iter()
        .enumerate()
        .filter(|(_, (n, _, _))| n.eq_ignore_ascii_case(name))
        .map(|(i, _)| i)
        .collect();
    match matches.as_slice() {
        [] => Err(format!("未找到定义名称「{name}」")),
        [single] => Ok(*single),
        _ => {
            if let Some(global) = matches.iter().copied().find(|&i| names[i].1.is_none()) {
                Ok(global)
            } else {
                Err(format!(
                    "存在多个同名工作表级定义名称「{name}」，请指定 scope_sheet"
                ))
            }
        }
    }
}

fn is_internal_defined_name(name: &str) -> bool {
    name.trim().to_ascii_lowercase().starts_with("_sc_src_")
}

fn is_reserved_cell_ident(name: &str) -> bool {
    let n = name.trim();
    if n.is_empty() {
        return true;
    }
    let up = n.to_ascii_uppercase();
    if matches!(up.as_str(), "R" | "C" | "TRUE" | "FALSE") {
        return true;
    }
    if parse_cell_ignoring_dollar(n).is_some() {
        return true;
    }
    if let Some(rest) = up.strip_prefix('R')
        && let Some((row, col)) = rest.split_once('C')
        && !row.is_empty()
        && !col.is_empty()
        && row.bytes().all(|b| b.is_ascii_digit())
        && col.bytes().all(|b| b.is_ascii_digit())
    {
        return true;
    }
    false
}

fn validate_defined_name_ident(name: &str) -> Result<(), String> {
    let trimmed = name.trim();
    let len = trimmed.chars().count();
    if !(1..=255).contains(&len) {
        return Err("定义名称长度须在 1..=255 个字符之间".into());
    }
    if is_internal_defined_name(trimmed) {
        return Err("不允许使用系统内部数据源名称前缀 (_sc_src_*)".into());
    }
    let valid_start = trimmed
        .chars()
        .next()
        .is_some_and(|c| c.is_alphabetic() || c == '_' || c == '\\');
    let valid_chars = trimmed
        .chars()
        .all(|c| c.is_alphanumeric() || matches!(c, '_' | '.' | '\\'));
    if !valid_start || !valid_chars || is_reserved_cell_ident(trimmed) {
        return Err(format!(
            "定义名称「{trimmed}」不符合 Excel 标识符规范（须以字母/下划线开头，不能为单元格引用或 TRUE/FALSE）"
        ));
    }
    Ok(())
}

/// Plan a workbook defined-name mutation (`"define"`, `"update"`, `"remove"`).
pub(super) fn plan_defined_name_intent(
    wb: &Workbook,
    op: &JsonValue,
) -> Result<(DefinedNameIntent, String), String> {
    let obj = op
        .as_object()
        .ok_or_else(|| "定义名称参数必须为对象".to_string())?;
    let action = spec_action(op)?
        .ok_or_else(|| "定义名称操作缺少 action/op（支持 define/update/remove）".to_string())?;
    let explicit_scope = obj.contains_key("scope_sheet") || obj.contains_key("scope");
    let scope = parse_defined_name_scope(wb, obj.get("scope_sheet").or_else(|| obj.get("scope")))?;

    match action.as_str() {
        "define" | "add" | "create" => {
            let name = obj
                .get("name")
                .and_then(JsonValue::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "定义名称缺少非空 name".to_string())?;
            validate_defined_name_ident(name)?;
            let formula = obj
                .get("formula")
                .and_then(JsonValue::as_str)
                .map(|s| s.trim().trim_start_matches('=').trim())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "定义名称缺少非空 formula".to_string())?;
            super::formula_refs::check(wb, formula)
                .map_err(|e| format!("定义名称「{name}」未保存，{e}"))?;
            if formula.len() > MAX_THREAD_ENTRY_TEXT_BYTES {
                return Err("定义名称公式长度超出协议上限".into());
            }
            if wb
                .defined_names()
                .iter()
                .any(|(n, sc, _)| *sc == scope && n.eq_ignore_ascii_case(name))
            {
                return Err(format!("同作用域下已存在定义名称「{name}」"));
            }
            let scope_lbl = scope
                .and_then(|i| wb.sheets.get(i))
                .map(|s| format!("（工作表 {}）", s.name))
                .unwrap_or_else(|| "（工作簿级）".into());
            let preview = format!("定义名称 {name}{scope_lbl} = {formula}");
            Ok((
                DefinedNameIntent::Define {
                    name: name.to_owned(),
                    scope,
                    formula: formula.to_owned(),
                },
                preview,
            ))
        }
        "update" | "edit" => {
            let lookup_name = obj
                .get("old_name")
                .or_else(|| obj.get("name"))
                .and_then(JsonValue::as_str)
                .map(str::trim)
                .unwrap_or("");
            if lookup_name.is_empty() && obj.get("index").is_none() {
                return Err("更新定义名称需要提供 name 或 index".into());
            }
            let index = find_defined_name_index(wb, obj, lookup_name, explicit_scope, scope)?;
            let (cur_name, cur_scope, cur_formula) = &wb.defined_names()[index];
            if is_internal_defined_name(cur_name) {
                return Err(format!("不允许修改系统内部数据源名称「{cur_name}」"));
            }
            let next_name = obj
                .get("new_name")
                .or_else(|| obj.get("name"))
                .and_then(JsonValue::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(cur_name.as_str())
                .to_owned();
            validate_defined_name_ident(&next_name)?;
            let next_scope = if obj.contains_key("new_scope_sheet") {
                parse_defined_name_scope(wb, obj.get("new_scope_sheet"))?
            } else if explicit_scope {
                scope
            } else {
                *cur_scope
            };
            let next_formula = match obj.get("formula").and_then(JsonValue::as_str) {
                Some(raw) => {
                    let f = raw.trim().trim_start_matches('=').trim();
                    if f.is_empty() {
                        return Err("更新定义名称时 formula 不能为空".into());
                    }
                    if f.len() > MAX_THREAD_ENTRY_TEXT_BYTES {
                        return Err("定义名称公式长度超出协议上限".into());
                    }
                    super::formula_refs::check(wb, f)
                        .map_err(|e| format!("定义名称「{next_name}」未更新，{e}"))?;
                    f.to_owned()
                }
                None => cur_formula.clone(),
            };
            if wb
                .defined_names()
                .iter()
                .enumerate()
                .any(|(i, (n, sc, _))| {
                    i != index && *sc == next_scope && n.eq_ignore_ascii_case(&next_name)
                })
            {
                return Err(format!("同作用域下已存在定义名称「{next_name}」"));
            }
            let preview = format!("更新定义名称 {next_name} = {next_formula}");
            Ok((
                DefinedNameIntent::Update {
                    index,
                    name: next_name,
                    scope: next_scope,
                    formula: next_formula,
                },
                preview,
            ))
        }
        "remove" | "delete" => {
            let lookup_name = obj
                .get("name")
                .and_then(JsonValue::as_str)
                .map(str::trim)
                .unwrap_or("");
            if lookup_name.is_empty() && obj.get("index").is_none() {
                return Err("删除定义名称需要提供 name 或 index".into());
            }
            let index = find_defined_name_index(wb, obj, lookup_name, explicit_scope, scope)?;
            let target_name = &wb.defined_names()[index].0;
            if is_internal_defined_name(target_name) {
                return Err(format!("不允许删除系统内部数据源名称「{target_name}」"));
            }
            let preview = format!("删除定义名称「{target_name}」");
            Ok((DefinedNameIntent::Remove { index }, preview))
        }
        other => Err(format!(
            "不支持的定义名称操作 '{other}'（支持 define/update/remove）"
        )),
    }
}

/// Plan deleting a floating picture by `index`, `name`, or anchor `cell` as a
/// collaborative `CanvasObjectsPatch`.
pub(super) fn plan_delete_picture_canvas_patch(
    wb: &Workbook,
    si: usize,
    target: &JsonValue,
) -> Result<(CanvasObjectsPatch, String), String> {
    let sh = sheet_at(wb, si)?;
    let obj = target
        .as_object()
        .ok_or_else(|| "删除图片参数必须为对象".to_string())?;
    let idx = if let Some(idx_v) = obj.get("index") {
        let i = idx_v
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(|| "图片 index 必须为非负整数".to_string())?;
        if i >= sh.pictures.len() {
            return Err(format!(
                "图片索引 {i} 超出范围（当前工作表共有 {} 张浮动图片）",
                sh.pictures.len()
            ));
        }
        i
    } else if let Some(name) = obj
        .get("name")
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        sh.pictures
            .iter()
            .position(|p| p.name.eq_ignore_ascii_case(name) || p.part.eq_ignore_ascii_case(name))
            .ok_or_else(|| format!("未找到名为「{name}」的浮动图片"))?
    } else if let Some(cell) = obj
        .get("cell")
        .or_else(|| obj.get("anchor"))
        .and_then(JsonValue::as_str)
    {
        let (r, c) = parse_cell_ignoring_dollar(cell.trim())
            .ok_or_else(|| format!("无效的锚点单元格地址: {cell}"))?;
        sh.pictures
            .iter()
            .position(|p| {
                let (r1, c1, r2, c2) = p.covered_cells();
                (r1..=r2).contains(&r) && (c1..=c2).contains(&c)
            })
            .ok_or_else(|| format!("单元格 {cell} 处未找到浮动图片"))?
    } else {
        return Err("删除浮动图片请指定 index、name 或锚点 cell".into());
    };

    let pic = &sh.pictures[idx];
    let pic_name = if pic.name.trim().is_empty() {
        format!("图片 {}", idx + 1)
    } else {
        pic.name.clone()
    };
    let label = format!("删除图片 {pic_name}");
    let preview = format!("删除浮动图片「{pic_name}」（位于 {}）", rect_a1(pic.covered_cells()));
    let patch = CanvasObjectsPatch::prepare_delete_objects(wb, si, &[], &[idx], &[], label)
        .map_err(|e| e.message())?;
    Ok((patch, preview))
}

/// Whether a protection change lets through anything the sheet refuses today.
pub(super) fn lifts_sheet_protection(change: &SheetMetaKind) -> bool {
    use sheetcore::protection::ProtOp;
    const OPS: [ProtOp; 15] = [
        ProtOp::SelectLockedCells,
        ProtOp::SelectUnlockedCells,
        ProtOp::FormatCells,
        ProtOp::FormatColumns,
        ProtOp::FormatRows,
        ProtOp::InsertColumns,
        ProtOp::InsertRows,
        ProtOp::DeleteColumns,
        ProtOp::DeleteRows,
        ProtOp::InsertHyperlinks,
        ProtOp::Sort,
        ProtOp::AutoFilter,
        ProtOp::PivotTables,
        ProtOp::EditObjects,
        ProtOp::EditScenarios,
    ];
    let SheetMetaKind::SheetProtection { before: Some(before), after, .. } = change else {
        return false;
    };
    match after {
        None => true,
        Some(after) => OPS.iter().any(|&op| after.can(op) && !before.can(op)),
    }
}

pub(super) const IMAGE_ACTION_MISSING: &str = "缺少 action（图片管理当前支持 delete）";

/// Plan worksheet protection (`protect` / `unprotect`) as a Gen-6 host-arbitrated
/// `SheetMetaKind::SheetProtection`.
///
/// Safety invariant: never silently strips an existing protection password or
/// unprotects/modifies a password-locked sheet without verifying the supplied password.
pub(super) fn plan_sheet_protection_meta(
    wb: &Workbook,
    si: usize,
    spec: &JsonValue,
) -> Result<(SheetMetaKind, String), String> {
    let sh = sheet_at(wb, si)?;
    let obj = spec
        .as_object()
        .ok_or_else(|| "工作表保护参数必须为对象".to_string())?;
    let action = spec_action(spec)?.ok_or("缺少 action，请指定 protect 或 unprotect")?;

    let before = sh.protection.clone().map(Box::new);
    let before_ranges = sh.protected_ranges.clone();

    match action.as_str() {
        "unprotect" | "disable" => {
            let Some(prev) = sh.protection.as_ref() else {
                return Err(format!("工作表「{}」当前未开启保护", sh.name));
            };
            let verify_pw = if prev.has_password() {
                let pw = obj
                    .get("password")
                    .and_then(JsonValue::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "工作表已设置保护密码，取消保护必须提供正确密码".to_string())?;
                if !prev.verify(pw) {
                    return Err("工作表保护密码不正确，拒绝取消保护".into());
                }
                Some(pw.to_owned())
            } else {
                None
            };
            let preview = format!("取消工作表「{}」的保护", sh.name);
            Ok((
                SheetMetaKind::SheetProtection {
                    before,
                    after: None,
                    before_ranges: before_ranges.clone(),
                    after_ranges: before_ranges,
                    password: verify_pw,
                },
                preview,
            ))
        }
        "protect" | "enable" | "update" => {
            let verify_pw = if let Some(prev) = sh.protection.as_ref()
                && prev.has_password()
            {
                let pw = obj
                    .get("current_password")
                    .or_else(|| obj.get("password"))
                    .and_then(JsonValue::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        "工作表已设置保护密码，修改保护权限必须提供当前密码".to_string()
                    })?;
                if !prev.verify(pw) {
                    return Err("当前工作表保护密码不正确，拒绝修改保护配置".into());
                }
                Some(pw.to_owned())
            } else {
                None
            };

            let new_pw = if sh.protection.as_ref().is_none_or(|p| !p.has_password()) {
                obj.get("new_password")
                    .or_else(|| obj.get("password"))
                    .and_then(JsonValue::as_str)
                    .filter(|s| !s.is_empty())
            } else {
                obj.get("new_password")
                    .and_then(JsonValue::as_str)
                    .filter(|s| !s.is_empty())
            };
            if let Some(pw) = new_pw
                && pw.len() > MAX_SHORT_TEXT
            {
                return Err(format!("工作表保护密码长度不能超过 {MAX_SHORT_TEXT} 字节"));
            }

            let mut prot = if let Some(pw) = new_pw {
                let mut p = SheetProtection::new_with_password(pw);
                if let Some(prev) = sh.protection.as_ref() {
                    p.perms = prev.perms;
                    p.objects = prev.objects;
                    p.scenarios = prev.scenarios;
                }
                p
            } else if let Some(prev) = sh.protection.as_ref() {
                prev.clone()
            } else {
                SheetProtection::default()
            };
            prot.sheet = true;

            let apply_perm = |keys: &[&str], target: &mut bool| -> Result<(), String> {
                for &k in keys {
                    if let Some(v) = obj.get(k) {
                        if v.is_null() {
                            continue;
                        }
                        *target = v
                            .as_bool()
                            .ok_or_else(|| format!("{k} 必须为布尔值"))?;
                        break;
                    }
                }
                Ok(())
            };
            apply_perm(&["allow_select_locked", "select_locked"], &mut prot.perms.select_locked)?;
            apply_perm(&["allow_select_unlocked", "select_unlocked"], &mut prot.perms.select_unlocked)?;
            apply_perm(&["allow_format_cells", "format_cells"], &mut prot.perms.format_cells)?;
            apply_perm(&["allow_format_columns", "format_columns"], &mut prot.perms.format_columns)?;
            apply_perm(&["allow_format_rows", "format_rows"], &mut prot.perms.format_rows)?;
            apply_perm(&["allow_insert_columns", "insert_columns"], &mut prot.perms.insert_columns)?;
            apply_perm(&["allow_insert_rows", "insert_rows"], &mut prot.perms.insert_rows)?;
            apply_perm(&["allow_delete_columns", "delete_columns"], &mut prot.perms.delete_columns)?;
            apply_perm(&["allow_delete_rows", "delete_rows"], &mut prot.perms.delete_rows)?;
            apply_perm(
                &["allow_insert_hyperlinks", "allow_insert_links", "insert_hyperlinks", "insert_links"],
                &mut prot.perms.insert_links,
            )?;
            apply_perm(&["allow_sort", "sort"], &mut prot.perms.sort)?;
            apply_perm(
                &["allow_filter", "allow_auto_filter", "filter", "auto_filter"],
                &mut prot.perms.auto_filter,
            )?;
            apply_perm(&["allow_pivot_tables", "pivot_tables"], &mut prot.perms.pivot_tables)?;
            apply_perm(&["allow_edit_objects", "edit_objects"], &mut prot.perms.edit_objects)?;
            apply_perm(&["allow_edit_scenarios", "edit_scenarios"], &mut prot.perms.edit_scenarios)?;
            prot.objects = !prot.perms.edit_objects;
            prot.scenarios = !prot.perms.edit_scenarios;

            if sh.protection.as_ref() == Some(&prot) {
                return Err(format!("工作表「{}」保护配置未发生变化", sh.name));
            }
            let preview = format!(
                "保护工作表「{}」{}",
                sh.name,
                if prot.has_password() {
                    "（带密码保护）"
                } else {
                    "（无密码保护）"
                }
            );
            Ok((
                SheetMetaKind::SheetProtection {
                    before,
                    after: Some(Box::new(prot)),
                    before_ranges: before_ranges.clone(),
                    after_ranges: before_ranges,
                    password: verify_pw,
                },
                preview,
            ))
        }
        other => Err(format!(
            "不支持的工作表保护动作 '{other}'（支持 protect/unprotect）"
        )),
    }
}
