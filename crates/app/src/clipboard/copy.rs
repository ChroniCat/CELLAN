//! Copy and cut from a sheet, including Office HTML and delayed exports.

use super::{Clip, current_os_clipboard_seq};
use crate::{SheetApp, column_clip, office_clipboard};
use eframe::egui;
use sheetcore::Workbook;

fn html_escape_into(out: &mut String, s: &str) {
    let bytes = s.as_bytes();
    let mut start = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        let esc = match b {
            b'&' => "&amp;",
            b'<' => "&lt;",
            b'>' => "&gt;",
            b'"' => "&quot;",
            b'\'' => "&#39;",
            b'\n' => "<br style=\"mso-data-placement:same-cell;\">",
            _ => continue,
        };
        if start < i {
            out.push_str(&s[start..i]);
        }
        out.push_str(esc);
        start = i + 1;
    }
    if start < s.len() {
        out.push_str(&s[start..]);
    }
}

/// Escape text inside a CSS single-quoted string literal (`'...'`).
fn push_css_single_quoted(out: &mut String, s: &str) {
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '\n' => out.push_str("\\a "),
            '\r' => out.push_str("\\d "),
            _ => out.push(ch),
        }
    }
}

/// Escape an HTML double-quoted attribute value (`style="..."`), keeping CSS single quotes intact.
fn html_attr_escape_into(out: &mut String, s: &str) {
    let bytes = s.as_bytes();
    let mut start = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        let esc = match b {
            b'&' => "&amp;",
            b'<' => "&lt;",
            b'>' => "&gt;",
            b'"' => "&quot;",
            _ => continue,
        };
        if start < i {
            out.push_str(&s[start..i]);
        }
        out.push_str(esc);
        start = i + 1;
    }
    if start < s.len() {
        out.push_str(&s[start..]);
    }
}

/// Compute sorted disjoint visible row intervals within `r1..=r2` in `O(intervals)` using
/// `HiddenIndices::complement_in` (avoiding per-row scans across 1M rows).
fn visible_row_intervals(sh: &sheetcore::Sheet, r1: u32, r2: u32) -> Vec<(u32, u32)> {
    if r1 > r2 {
        return Vec::new();
    }
    let after_filter = sh.hidden_rows.complement_in(r1, r2);
    if sh.hidden_rows_user.is_empty() {
        return after_filter;
    }
    let mut out = Vec::with_capacity(after_filter.len());
    for (a, b) in after_filter {
        out.extend(sh.hidden_rows_user.complement_in(a, b));
    }
    out
}

/// Highest used row intersecting columns `c1..=c2` (cells, explicit/row styles, merges, notes,
/// threads, rich text, hyperlinks) for bounding oversized filtered selections without scanning
/// 1,048,576 empty rows.
fn sheet_used_max_row_in_cols(sh: &sheetcore::Sheet, c1: u32, c2: u32) -> Option<u32> {
    let mut max_r: Option<u32> = None;
    let mut include = |r: u32| {
        max_r = Some(max_r.map_or(r, |m| m.max(r)));
    };
    if let Some((_, _, ur2, uc2)) = sh.used_bounds()
        && uc2 >= c1
    {
        include(ur2);
    }
    if let Some((sr2, sc2)) = sh.styles.max_coords()
        && sc2 >= c1
    {
        include(sr2);
    }
    if let Some(rr) = sh.row_styles.max_index() {
        include(rr);
    }
    for &(_, b, mr2, d) in &sh.merges {
        if b <= c2 && d >= c1 {
            include(mr2);
        }
    }
    for k in sh.notes.keys() {
        if k.col >= c1 && k.col <= c2 {
            include(k.row);
        }
    }
    for k in sh.threads.keys() {
        if k.col >= c1 && k.col <= c2 {
            include(k.row);
        }
    }
    for &(r, c) in sh.rich.keys() {
        if c >= c1 && c <= c2 {
            include(r);
        }
    }
    for (&pos, link) in &sh.hyperlinks {
        let (_, b, hr2, d) = link.rect(pos);
        if b <= c2 && d >= c1 {
            include(hr2);
        }
    }
    max_r
}

/// Compute `(effective_r2, visible_rows)` for a filtered selection using `HiddenIndices::complement_in`.
/// Oversized selections (full columns or >65,536 rows) are bounded to the sheet's used row extent
/// so copying filtered columns never iterates 1,048,576 rows.
pub(super) fn filtered_visible_rows_in_rect(
    sh: &sheetcore::Sheet,
    (r1, c1, r2, c2): (u32, u32, u32, u32),
) -> (u32, Vec<u32>) {
    let eff_r2 = if r2 >= 1_000_000 || r2.saturating_sub(r1) >= 65_536 {
        let Some(used_max_r) = sheet_used_max_row_in_cols(sh, c1, c2) else {
            return (r1, Vec::new());
        };
        if used_max_r < r1 {
            return (r1, Vec::new());
        }
        r2.min(used_max_r)
    } else {
        r2
    };
    let intervals = visible_row_intervals(sh, r1, eff_r2);
    let total: usize = intervals
        .iter()
        .map(|&(a, b)| (b - a) as usize + 1)
        .sum();
    let mut rows = Vec::with_capacity(total);
    for (a, b) in intervals {
        rows.extend(a..=b);
    }
    (eff_r2, rows)
}

/// 多选区已验证为行列的笛卡尔积。按实际复制的行列压紧合并坐标，
/// 保留原剪贴板原点，供普通粘贴、平铺和筛选目标共用同一套平移逻辑。
fn compact_selection_merges(
    sheet: &sheetcore::Sheet,
    origin: (u32, u32),
    rows: &[u32],
    cols: &[u32],
) -> Option<Vec<crate::grid::CellRect>> {
    let mut out = Vec::new();
    if sheet.merges.is_empty() {
        return Some(out);
    }
    let bounds = (*rows.first()?, *cols.first()?, *rows.last()?, *cols.last()?);
    for (top, left, bottom, right) in sheet.merges.overlapping_rect(
        bounds.0, bounds.1, bounds.2, bounds.3,
    ) {
        let r = rows.partition_point(|&row| row < top);
        let c = cols.partition_point(|&col| col < left);
        if rows.get(r).is_none_or(|&row| row > bottom)
            || cols.get(c).is_none_or(|&col| col > right)
        {
            continue;
        }
        // 端点都入选也可能缺少中间行列，不能把被筛掉或未选中的数据合入新块。
        let dr = bottom - top;
        let dc = right - left;
        if rows[r] != top || cols[c] != left
            || rows.get(r + dr as usize) != Some(&bottom)
            || cols.get(c + dc as usize) != Some(&right)
        {
            return None;
        }
        let (a, b) = (origin.0 + r as u32, origin.1 + c as u32);
        out.push((a, b, a + dr, b + dc));
    }
    Some(out)
}

pub(crate) fn utf8_preview_prefix(text: &str, max_bytes: usize) -> &str {
    let end = text.floor_char_boundary(text.len().min(max_bytes));
    &text[..end]
}

impl SheetApp {
    /// 选区 → Excel/WPS 可粘贴的 HTML 表格（含合并、字体、填充、边框、对齐、公式）。
    pub(crate) fn selection_html(&self, si: usize, rect: (u32, u32, u32, u32)) -> String {
        Self::clipboard_html(&self.wb, si, rect)
    }

    fn clipboard_html(wb: &Workbook, si: usize, rect: (u32, u32, u32, u32)) -> String {
        Self::clipboard_html_filtered(wb, si, rect, None)
    }

    pub(crate) fn clipboard_html_filtered(
        wb: &Workbook,
        si: usize,
        rect: (u32, u32, u32, u32),
        visible_rows: Option<&[u32]>,
    ) -> String {
        use std::fmt::Write as _;
        let (r1, c1, r2, c2) = rect;
        let sh = wb.sheet(si);
        let area = match visible_rows {
            Some(rows) => (rows.len() as u64).saturating_mul(u64::from(c2 - c1 + 1)),
            None => u64::from(r2 - r1 + 1).saturating_mul(u64::from(c2 - c1 + 1)),
        };
        let trim_empty = r2 >= 1_000_000 || c2 >= 16_000 || area > 4_096;
        let merges: Vec<(u32, u32, u32, u32)> = if visible_rows.is_some() {
            Vec::new()
        } else {
            sh.merges
                .iter()
                .filter(|(a, b, c, d)| *a >= r1 && *b >= c1 && *c <= r2 && *d <= c2)
                .copied()
                .collect()
        };
        let (eff_r2, eff_c2) = if trim_empty {
            let mut max_r: Option<u32> = None;
            let mut max_c: Option<u32> = None;
            let mut include = |rr: u32, cc: u32| {
                max_r = Some(max_r.map_or(rr, |m| m.max(rr)));
                max_c = Some(max_c.map_or(cc, |m| m.max(cc)));
            };
            if let Some((_, _, ur2, uc2)) = sh.used_bounds() {
                let cr = r2.min(ur2);
                let cc = c2.min(uc2);
                if cr >= r1 && cc >= c1 {
                    if visible_rows.is_none() && (cr - r1) >= 256 && (cc - c1) <= 64 {
                        for col in c1..=cc {
                            let hit = if sh.get(cr, col).is_some() {
                                Some(cr)
                            } else {
                                sh.next_occupied_in_col(col, cr, false).filter(|&r| r >= r1)
                            };
                            if let Some(hr) = hit {
                                include(hr, col);
                            }
                        }
                    } else {
                        include(cr, cc);
                    }
                }
            }
            if let Some((sr2, sc2)) = sh.styles.max_coords() {
                let cr = r2.min(sr2);
                let cc = c2.min(sc2);
                if cr >= r1 && cc >= c1 {
                    if visible_rows.is_none() && (cr - r1) >= 256 && (cc - c1) <= 64 {
                        sh.styles
                            .visit_rect_style_runs((r1, c1, cr, cc), |col, _r_lo, r_hi, _sid| {
                                include(r_hi, col);
                                std::ops::ControlFlow::Continue(())
                            });
                    } else {
                        include(cr, cc);
                    }
                }
            }
            for &(_, _, mr2, mc2) in &merges {
                include(mr2, mc2);
            }
            let (Some(er), Some(ec)) = (max_r, max_c) else {
                return "<table border=\"0\" cellspacing=\"0\" cellpadding=\"2\" style=\"border-collapse:collapse\"></table>".into();
            };
            (er, ec)
        } else {
            (r2, c2)
        };
        let eff_cols = u64::from(eff_c2 - c1 + 1);
        let eff_filtered_end = visible_rows.and_then(|rows| {
            if trim_empty {
                rows.iter().rposition(|&r| r <= eff_r2)
            } else {
                rows.len().checked_sub(1)
            }
        });
        let eff_rows = match visible_rows {
            Some(_) => eff_filtered_end.map_or(0u64, |end| (end + 1) as u64),
            None => u64::from(eff_r2 - r1 + 1),
        };
        if eff_rows.saturating_mul(eff_cols) > office_clipboard::MAX_CLIPBOARD_HTML_EXPORT_CELLS as u64
        {
            return String::new();
        }
        let mut merge_index = sheetcore::merges::MergeIndex::default();
        merge_index.refresh(&merges);

        let mut css_cache: std::collections::HashMap<(u16, bool), String> =
            std::collections::HashMap::new();
        let build_css = |sid: u16, has_nl: bool| -> String {
            let st = wb.styles.get(sid);
            let mut css = String::with_capacity(96);
            if !st.font.is_empty() {
                css.push_str("font-family:");
                for ch in st.font.chars() {
                    if ch != '"' {
                        css.push(ch);
                    }
                }
                css.push(';');
            }
            if st.size > 0.0 {
                let _ = write!(css, "font-size:{}pt;", st.size);
            }
            if st.bold {
                css.push_str("font-weight:bold;");
            }
            if st.italic {
                css.push_str("font-style:italic;");
            }
            match (st.underline, st.strikethrough) {
                (true, true) => css.push_str("text-decoration:underline line-through;"),
                (true, false) => css.push_str("text-decoration:underline;"),
                (false, true) => css.push_str("text-decoration:line-through;"),
                (false, false) => {}
            }
            let _ = write!(
                css,
                "color:#{:02X}{:02X}{:02X};",
                st.color[0], st.color[1], st.color[2]
            );
            if let Some(fill) = st.fill {
                let _ = write!(
                    css,
                    "background:#{:02X}{:02X}{:02X};",
                    fill[0], fill[1], fill[2]
                );
            }
            if !st.format.is_empty() {
                css.push_str("mso-number-format:'");
                push_css_single_quoted(&mut css, &st.format);
                css.push_str("';");
            }
            match st.halign {
                1 => css.push_str("text-align:left;"),
                2 => css.push_str("text-align:center;"),
                3 => css.push_str("text-align:right;"),
                _ => {}
            }
            match st.valign {
                1 => css.push_str("vertical-align:top;"),
                2 => css.push_str("vertical-align:middle;"),
                3 => css.push_str("vertical-align:bottom;"),
                _ => {}
            }
            if st.wrap || has_nl {
                css.push_str("white-space:pre-wrap;");
            }
            for (i, b) in st.border.iter().enumerate() {
                if b.style > 0 {
                    let width = match b.style {
                        2 => "2px",
                        3 | 4 => "3px",
                        _ => "1px",
                    };
                    let side = ["left", "right", "top", "bottom"][i];
                    let _ = write!(
                        css,
                        "border-{side}:{width} solid #{:02X}{:02X}{:02X};",
                        b.color[0], b.color[1], b.color[2]
                    );
                }
            }
            css
        };

        let row_count_est = (eff_rows as usize).min(office_clipboard::MAX_CLIPBOARD_HTML_EXPORT_CELLS);
        let area_est = row_count_est
            .saturating_mul((eff_c2 - c1 + 1) as usize)
            .min(office_clipboard::MAX_CLIPBOARD_HTML_EXPORT_CELLS);
        let mut out = String::with_capacity(128 + area_est * 32);
        out.push_str(
            "<table border=\"0\" cellspacing=\"0\" cellpadding=\"2\" style=\"border-collapse:collapse\">",
        );
        let blank_cell = sheetcore::model::Cell::default();
        let mut overflowed = false;
        let mut emit_tr = |r: u32| -> bool {
            out.push_str("<tr>");
            for c in c1..=eff_c2 {
                let merge = merge_index.at(r, c);
                if merge.is_some_and(|(a, b, _, _)| (r, c) != (a, b)) {
                    continue;
                }
                let (cs, rs) = match merge {
                    Some((_, _, er, ec)) => (ec - c + 1, er - r + 1),
                    None => (1, 1),
                };
                let cell_opt = sh.get(r, c);
                let cell = cell_opt.as_deref().unwrap_or(&blank_cell);
                let sid = sh.style_of(r, c);
                let st = wb.styles.get(sid);
                let formatted = if matches!(cell.value, sheetcore::model::Value::Empty) {
                    String::new()
                } else {
                    sheetcore::style::format_value_in(wb.date_system, &cell.value, &st.format)
                };
                let has_nl = formatted.contains('\n');
                let css = css_cache
                    .entry((sid, has_nl))
                    .or_insert_with(|| build_css(sid, has_nl));

                out.push_str("<td");
                if cs > 1 {
                    let _ = write!(out, " colspan=\"{cs}\"");
                }
                if rs > 1 {
                    let _ = write!(out, " rowspan=\"{rs}\"");
                }
                if !css.is_empty() {
                    out.push_str(" style=\"");
                    html_attr_escape_into(&mut out, css);
                    out.push('"');
                }
                if !wb.is_formula_hidden(si, r, c)
                    && let Some(f) = &cell.formula
                {
                    out.push_str(" x:fmla=\"");
                    html_escape_into(&mut out, f);
                    out.push('"');
                }
                if let sheetcore::model::Value::Number(n) = &cell.value {
                    let _ = write!(out, " x:num=\"{n}\"");
                }
                out.push('>');
                if !formatted.is_empty() {
                    html_escape_into(&mut out, &formatted);
                }
                out.push_str("</td>");
                if out.len() > office_clipboard::MAX_CLIPBOARD_HTML_EXPORT_BYTES {
                    return false;
                }
            }
            out.push_str("</tr>");
            out.len() <= office_clipboard::MAX_CLIPBOARD_HTML_EXPORT_BYTES
        };
        match visible_rows {
            Some(rows) => {
                if let Some(end) = eff_filtered_end {
                    for &r in &rows[..=end] {
                        if !emit_tr(r) {
                            overflowed = true;
                            break;
                        }
                    }
                }
            }
            None => {
                for r in r1..=eff_r2 {
                    if !emit_tr(r) {
                        overflowed = true;
                        break;
                    }
                }
            }
        }
        if overflowed {
            return String::new();
        }
        out.push_str("</table>");
        out
    }

    pub(crate) fn clip_copy(&mut self, cut: bool, ctx: &egui::Context) {
        // A canvas command never falls through to the inactive cell selection, even
        // when copying the selected object fails. The ribbon uses this same entry.
        use crate::app_state::CanvasFocus;
        match self.interaction.canvas_focus() {
            CanvasFocus::Grid => {}
            CanvasFocus::Chart(i) => {
                self.copy_chart_at(*i, cut);
                return;
            }
            CanvasFocus::Shape { .. } => {
                self.tb_copy_selected(cut);
                return;
            }
            CanvasFocus::Picture(i) => {
                if cut {
                    self.set_status_warn(crate::i18n::pick(
                        "图片暂不支持剪切，可用 Ctrl+C 复制",
                        "Pictures cannot be cut. Use Ctrl+C to copy.",
                    ));
                } else {
                    self.copy_picture_at(*i);
                }
                return;
            }
            CanvasFocus::Objects { .. } => {
                self.set_status_warn(crate::i18n::pick(
                    "已选中多类对象，暂不支持一起复制或剪切；可按 Delete 删除，或单击某个对象单独操作",
                    "Copying or cutting several kinds of objects together is not supported; press Delete to remove them, or click one object",
                ));
                return;
            }
        }
        if !self.finish_edit_for_selection_command() {
            return;
        }
        let inputs_only = !self.copy_results_ready();
        if inputs_only {
            // Cuts, hidden formulas, arrays and disjoint ranges may be flattened
            // to displayed values. Do not make such a copy until results are ready.
            let sh = self.wb.sheet(self.sheet_idx);
            if cut || self.wb.precision_as_displayed || !self.doc.view.extra_sel.is_empty()
                || sh.protection.is_some() || !sh.arrays.is_empty() || !sh.spilled.is_empty()
            {
                return;
            }
        }
        self.clipboard.pic_clip_obj = None;
        self.clipboard.tb_clip_objs.clear();
        self.clipboard.chart_clip_obj = None;
        let si = self.sheet_idx;
        if cut
            && self
                .sel_rects()
                .into_iter()
                .any(|rect| self.rect_overlaps_any_pivot(si, rect))
        {
            self.status = "不能剪切数据透视表区域（可复制数值，或右键「删除透视表」）".into();
            return;
        }
        // 多区域复制（Excel / WPS 语义：同行、同列或行列同时隐藏形成的笛卡尔网格可见块，均自动压紧为连续矩形复制）
        if !self.doc.view.extra_sel.is_empty() {
            if cut {
                self.status = "不支持对多个不连续区域同时剪切".into();
                return;
            }
            let mut rects = self.sel_rects();
            rects.sort_unstable();
            rects.dedup();
            let mut row_bands: Vec<(u32, u32)> = rects.iter().map(|r| (r.0, r.2)).collect();
            row_bands.sort_unstable();
            row_bands.dedup();
            let mut col_bands: Vec<(u32, u32)> = rects.iter().map(|r| (r.1, r.3)).collect();
            col_bands.sort_unstable();
            col_bands.dedup();
            let rows_disjoint = row_bands.windows(2).all(|w| w[0].1 < w[1].0);
            let cols_disjoint = col_bands.windows(2).all(|w| w[0].1 < w[1].0);
            let is_cartesian = rows_disjoint
                && cols_disjoint
                && rects.len() == row_bands.len().saturating_mul(col_bands.len())
                && row_bands.iter().all(|&(ra, rb)| {
                    col_bands
                        .iter()
                        .all(|&(ca, cb)| rects.binary_search(&(ra, ca, rb, cb)).is_ok())
                });
            let same_cols = col_bands.len() == 1 && rows_disjoint;
            let same_rows = row_bands.len() == 1 && cols_disjoint;
            if !same_cols && !same_rows && !is_cartesian {
                self.status = "多重选区仅支持同行、同列或规则网格对齐的区域复制".into();
                return;
            }
            let total_rows: u64 = row_bands.iter().map(|&(a, b)| u64::from(b - a + 1)).sum();
            let total_cols: u64 = col_bands.iter().map(|&(a, b)| u64::from(b - a + 1)).sum();
            if total_rows.saturating_mul(total_cols) > 200_000 {
                self.status = "多重选区复制范围过大（上限 20 万格）".into();
                return;
            }
            let mut cols_list: Vec<u32> = Vec::with_capacity(total_cols as usize);
            for &(ca, cb) in &col_bands {
                for col in ca..=cb {
                    cols_list.push(col);
                }
            }
            let mut cells: Vec<Vec<(sheetcore::model::Cell, u16)>> = Vec::new();
            let mut source_rows: Vec<u32> = Vec::new();
            let mut tsv = String::new();
            let filter_hidden = &self.wb.sheet(si).hidden_rows;
            for &(ra, rb) in &row_bands {
                for r in ra..=rb {
                    if filter_hidden.contains(&r) {
                        continue;
                    }
                    let mut row = Vec::with_capacity(cols_list.len());
                    for (ci, &col) in cols_list.iter().enumerate() {
                        let mut cell = self
                            .wb
                            .sheet(si)
                            .get(r, col)
                            .map(|x| x.into_owned())
                            .unwrap_or_default();
                        if self.wb.is_formula_hidden(si, r, col) {
                            cell.formula = None;
                        }
                        let st = self.wb.sheet(si).style_of(r, col);
                        let style = self.wb.styles.get(st);
                        if ci > 0 {
                            tsv.push('\t');
                        }
                        tsv.push_str(&sheetcore::style::format_value_in(
                            self.wb.date_system,
                            &cell.value,
                            &style.format,
                        ));
                        row.push((cell, st));
                    }
                    tsv.push('\n');
                    source_rows.push(r);
                    cells.push(row);
                }
            }
            if cells.is_empty() {
                self.status = "多重选区内没有可复制的可见单元格".into();
                return;
            }
            let h = cells.len() as u32;
            let w = cells[0].len() as u32;
            let (r_min, c_min) = (row_bands[0].0, col_bands[0].0);
            let Some(merges) = compact_selection_merges(
                self.wb.sheet(si), (r_min, c_min), &source_rows, &cols_list,
            ) else {
                self.status = "多重选区只包含部分合并单元格，请选中完整合并区域后复制".into();
                return;
            };
            let source_cols = (col_bands.len() > 1).then_some(cols_list);
            self.clipboard.clip_generation = self.clipboard.clip_generation.wrapping_add(1);
            ctx.copy_text(tsv.clone());
            self.retire_previous_clipboard();
            self.clipboard.clip_stamp = Some(tsv);
            self.clipboard.clip_seq = None;
            self.clipboard.clip_seq_pending_sync = true;
            self.clipboard.clip_outline = super::CopyOutline::from_grid_bands(&row_bands, &col_bands);
            self.clipboard.clip_outline.source = Some((self.doc_uid, self.wb.sheet(si).identity));
            self.clipboard.clip_copied_at = Some(std::time::Instant::now());
            self.clipboard.clip_pic = None;
            self.capture_clip_metadata(
                si,
                (r_min, c_min, r_min + h - 1, c_min + w - 1),
                Some(&source_rows),
                source_cols.as_deref(),
            );
            let r_max = row_bands.last().map_or(r_min, |b| b.1);
            let c_max = col_bands.last().map_or(c_min, |b| b.1);
            self.clipboard.clip_outline.picture = Some(super::PictureLayout::capture(
                &self.wb, si, (r_min, c_min, r_max, c_max), Some(&source_rows), source_cols.as_deref(),
            ));
            let multi_deferred = (!self.wb.cell_images.is_empty()).then(|| {
                let (link_tab_uids, link_resolved) = super::cross_book::capture_source_link_bindings(
                    self.doc_uid,
                    &self.wb.links,
                    &self.app.xlink_tab_uids,
                    &self.app.xlink_resolved,
                );
                let range = office_clipboard::delayed::Range::new_filtered_with_cols(
                    &self.wb,
                    si,
                    (r_min, c_min, r_max, c_max),
                    source_rows.clone(),
                    source_cols.as_deref(),
                )
                .with_link_bindings(link_tab_uids, link_resolved);
                (!range.cell_images().is_empty()).then(|| std::sync::Arc::new(range))
            }).flatten();
            self.clipboard.clip = Some(Clip {
                deferred: multi_deferred,
                sheet: si,
                rect: (r_min, c_min, r_min + h - 1, c_min + w - 1),
                source_rows: Some(source_rows),
                source_cols,
                cells,
                merges,
                cut: false,
            });
            self.status = format!("已合并复制 {} 个区域（{h} 行 × {w} 列）", rects.len());
            return;
        }
        self.clipboard.clip_generation = self.clipboard.clip_generation.wrapping_add(1);
        let (r1, c1, r2, c2) = self.expand_single_merge_rect(self.sel_rect());
        let rect = (r1, c1, r2, c2);
        let full_columns = !cut && office_clipboard::delayed::is_full_columns(rect);
        let area = u64::from(r2 - r1 + 1) * u64::from(c2 - c1 + 1);
        let eager_debug =
            std::env::var_os("SC_CLIP_LOG").is_some() || std::env::var_os("SC_CLIP_DUMP").is_some();
        if !full_columns && (cut || eager_debug) && area > sheetcore::undo::MAX_DENSE_RECT_KEYS as u64 {
            self.status = "选区太大（超过 50 万格），请缩小区域或使用整列复制".into();
            return;
        }
        if cut && self.wb.sheet(si).has_hidden_formula_in(&self.wb.styles, rect) {
            self.status = "工作表受保护：选区含已隐藏的公式，不能剪切。请先撤销工作表保护".into();
            return;
        }
        if !full_columns && !cut && self.net.is_some() && area > sheetcore::undo::MAX_DENSE_RECT_KEYS as u64 {
            let non_empty = self
                .wb
                .sheet(si)
                .iter_rect_views(rect)
                .take(sheetcore::undo::MAX_DENSE_RECT_KEYS + 1)
                .count();
            if non_empty > sheetcore::undo::MAX_DENSE_RECT_KEYS {
                self.status = "选区实际非空单元格超过 50 万个，请分批复制".into();
                return;
            }
        }
        // Excel 的筛选复制只带走可见行；hidden_rows 是被筛选/分级折叠掉的行，
        // 单独手动隐藏时使用普通复制；有筛选隐藏行时只取实际可见的行。
        let filtered = self.wb.sheet(si).hidden_rows.intersects_range(r1, r2);
        let (full_columns, r2, rect, precomputed_visible) = if filtered {
            let (eff_r2, visible_rows) = filtered_visible_rows_in_rect(self.wb.sheet(si), rect);
            if full_columns && visible_rows.is_empty() {
                self.status = "所选区域内没有可复制的可见单元格".into();
                return;
            }
            (false, eff_r2, (r1, c1, eff_r2, c2), Some(visible_rows))
        } else {
            if full_columns && column_clip::intersects_array(self.wb.sheet(si), c1, c2) {
                self.status = "整列包含数组公式或溢出区域，请选中具体数据区域后复制".into();
                return;
            }
            if full_columns
                && self
                    .wb
                    .sheet(si)
                    .merges
                    .iter()
                    .any(|&(top, left, bottom, right)| {
                        left <= c2 && right >= c1 && (top > bottom || bottom >= sheetcore::sync::MAX_ROWS)
                    })
            {
                self.status = "整列选区包含无效合并单元格范围".into();
                return;
            }
            (full_columns, r2, rect, None)
        };
        let area = u64::from(r2 - r1 + 1) * u64::from(c2 - c1 + 1);
        let filtered_merges = |visible: &[u32]| {
            self.wb.sheet(si).merges.iter().filter_map(|&(top,left,bottom,right)| {
                if top < r1 || left < c1 || bottom > r2 || right > c2 { return None; }
                let first = visible.partition_point(|&row| row < top);
                let end = visible.partition_point(|&row| row <= bottom);
                (end > first && (end - first > 1 || left < right))
                    .then(|| (r1 + first as u32,left,r1 + end as u32 - 1,right))
            }).collect::<Vec<_>>()
        };
        let compact_merges = precomputed_visible.as_deref().map(filtered_merges).unwrap_or_default();
        let effective_area = match &precomputed_visible {
            Some(vr) => (vr.len() as u64) * u64::from(c2 - c1 + 1),
            None => area,
        };
        if inputs_only || full_columns || (effective_area > 1_024 && !eager_debug) {
            let (link_tab_uids, link_resolved) = super::cross_book::capture_source_link_bindings(
                self.doc_uid,
                &self.wb.links,
                &self.app.xlink_tab_uids,
                &self.app.xlink_resolved,
            );
            let (range, source_rows, merges, status_msg) = if let Some(visible_rows) = precomputed_visible {
                let visible_count = visible_rows.len();
                let range = std::sync::Arc::new(
                    office_clipboard::delayed::Range::new_filtered(
                        &self.wb,
                        si,
                        rect,
                        visible_rows.clone(),
                    )
                    .with_link_bindings(link_tab_uids, link_resolved),
                );
                let status = format!(
                    "已{}可见行（{} 行 × {} 列；筛选隐藏 {} 行）",
                    if cut { "剪切" } else { "复制" },
                    visible_count,
                    c2 - c1 + 1,
                    (r2 - r1 + 1) as usize - visible_count
                );
                (range, Some(visible_rows), compact_merges, status)
            } else {
                let range = std::sync::Arc::new(
                    office_clipboard::delayed::Range::new(&self.wb, si, rect)
                        .with_link_bindings(link_tab_uids, link_resolved),
                );
                let merges = self
                    .wb
                    .sheet(si)
                    .merges
                    .iter()
                    .copied()
                    .filter(|&(a, b, c, d)| a >= r1 && b >= c1 && c <= r2 && d <= c2)
                    .collect();
                let status = format!(
                    "已{} {} 行 × {} 列",
                    if cut { "剪切" } else { "复制" },
                    r2 - r1 + 1,
                    c2 - c1 + 1
                );
                (range, None, merges, status)
            };
            if inputs_only {
                // Keep just the internal range. Publishing even delayed formats would
                // let another application request cached values for these inputs.
                self.retire_previous_clipboard();
                self.clipboard.clip_stamp = None;
                self.clipboard.clip_seq = current_os_clipboard_seq();
                self.clipboard.clip_seq_pending_sync = false;
                self.clipboard.clip_outline.inputs_only = true;
                self.clipboard.clip_outline.source = Some((self.doc_uid, self.wb.sheet(si).identity));
                self.clipboard.clip_copied_at = Some(std::time::Instant::now());
                self.clipboard.clip_pic = None;
                self.capture_clip_metadata(si, rect, source_rows.as_deref(), None);
                self.clipboard.clip = Some(Clip {
                    sheet: si, rect, deferred: Some(range), cells: Vec::new(),
                    merges, source_rows, source_cols: None, cut: false,
                });
                self.status.push_str(crate::i18n::pick(
                    " 仅可在 CELLAN 内复制原始输入。粘贴数值前请重新复制。",
                    " Only inputs were copied inside CELLAN. Copy again before pasting values.",
                ));
                return;
            }
            let owner = office_clipboard::delayed::Owner::publish(range.clone());
            if full_columns && owner.is_none() {
                self.status = "系统剪贴板正忙，请重新复制整列".into();
                return;
            }
            self.clipboard.clip_stamp = if owner.is_none() {
                let plain = range.text();
                ctx.copy_text(plain.clone());
                Some(plain)
            } else { None };
            self.retire_previous_clipboard();
            if owner.is_some() {
                // Delayed clipboard rendering increments Win32 `GetClipboardSequenceNumber()`
                // on `WM_RENDERFORMAT` while CELLAN remains the clipboard owner; rely on
                // `deferred_clip_current()` (`GetClipboardOwner()`) instead of a pre-render seq.
                self.clipboard.clip_seq = None;
                self.clipboard.clip_seq_pending_sync = false;
            } else {
                self.clipboard.clip_seq = None;
                self.clipboard.clip_seq_pending_sync = true;
            }
            self.clipboard.clip_outline.source = Some((self.doc_uid, self.wb.sheet(si).identity));
            self.clipboard.clip_copied_at = Some(std::time::Instant::now());
            self.clipboard.clipboard_owner = owner;
            self.clipboard.clip_pic = None;
            self.capture_clip_metadata(si, rect, source_rows.as_deref(), None);
            self.clipboard.clip = Some(Clip { sheet: si, rect, deferred: Some(range), cells: Vec::new(), merges, source_rows, source_cols: None, cut });
            self.status = status_msg;
            return;
        }
        let visible_rows: Vec<u32> = precomputed_visible.unwrap_or_else(|| (r1..=r2).collect());
        let filtered_copy = visible_rows.len() != (r2 - r1 + 1) as usize;
        let mut cells = Vec::with_capacity(visible_rows.len());
        let mut tsv = String::new();
        for &r in &visible_rows {
            let mut row = Vec::with_capacity((c2 - c1 + 1) as usize);
            for c in c1..=c2 {
                let mut cell = self.wb.sheet(si).get(r, c).map(|c| c.into_owned()).unwrap_or(sheetcore::model::Cell {
                    value: sheetcore::model::Value::Empty,
                    formula: None,
                });
                if self.wb.is_formula_hidden(si, r, c) {
                    cell.formula = None;
                }
                let st = self.wb.sheet(si).style_of(r, c);
                let style = self.wb.styles.get(st);
                if c != c1 { tsv.push('\t'); }
                tsv.push_str(&sheetcore::style::format_value_in(self.wb.date_system, &cell.value, &style.format));
                row.push((cell, st));
            }
            tsv.push('\n');
            cells.push(row);
        }
        if filtered_copy {
            // 筛选复制按 Excel 的可见单元格语义压紧输出 XMLSS / HTML / TSV，
            // 既不带回隐藏行，也在跨工作簿/跨程序粘贴时保留样式与跨簿外部公式引用。
            let xmlss = office_clipboard::selection_xmlss_filtered(
                &self.wb,
                si,
                (r1, c1, r2, c2),
                &visible_rows,
            );
            let html = Self::clipboard_html_filtered(
                &self.wb,
                si,
                (r1, c1, r2, c2),
                Some(&visible_rows),
            );
            let rich_ok = office_clipboard::write_office_clipboard(&xmlss, &html, &tsv);
            if !rich_ok {
                ctx.copy_text(tsv.clone());
            }
            self.retire_previous_clipboard();
            self.clipboard.clip_stamp = Some(tsv);
            if rich_ok {
                self.clipboard.clip_seq = current_os_clipboard_seq();
                self.clipboard.clip_seq_pending_sync = false;
            } else {
                self.clipboard.clip_seq = None;
                self.clipboard.clip_seq_pending_sync = true;
            }
            self.clipboard.clip_outline.source = Some((self.doc_uid, self.wb.sheet(si).identity));
            self.clipboard.clip_copied_at = Some(std::time::Instant::now());
            let visible_count = visible_rows.len();
            self.clipboard.clip_pic = None;
            self.clipboard.eager_cut_source = cut.then(|| Box::new(office_clipboard::delayed::Range::new_filtered(
                &self.wb, si, rect, visible_rows.clone(),
            )));
            self.capture_clip_metadata(si, (r1, c1, r2, c2), Some(&visible_rows), None);
            self.clipboard.clip_outline.picture = Some(super::PictureLayout::capture(
                &self.wb, si, rect, Some(&visible_rows), None,
            ));
            let small_filtered_deferred = (!self.wb.cell_images.is_empty())
                .then(|| {
                    let (link_tab_uids, link_resolved) =
                        super::cross_book::capture_source_link_bindings(
                            self.doc_uid,
                            &self.wb.links,
                            &self.app.xlink_tab_uids,
                            &self.app.xlink_resolved,
                        );
                    let range = office_clipboard::delayed::Range::new_filtered(
                        &self.wb,
                        si,
                        rect,
                        visible_rows.clone(),
                    )
                    .with_link_bindings(link_tab_uids, link_resolved);
                    (!range.cell_images().is_empty()).then(|| std::sync::Arc::new(range))
                })
                .flatten();
            self.clipboard.clip = Some(Clip { deferred: small_filtered_deferred,
                sheet: si,
                rect: (r1, c1, r2, c2),
                source_rows: Some(visible_rows),
                source_cols: None,
                cells,
                merges: compact_merges,
                cut,
            });
            self.status = format!(
                "已{}可见行（{} 行 × {} 列；筛选隐藏 {} 行）",
                if cut { "剪切" } else { "复制" },
                visible_count,
                c2 - c1 + 1,
                (r2 - r1 + 1) as usize - visible_count
            );
            return;
        }
        let html = self.selection_html(si, (r1, c1, r2, c2));
        if std::env::var("SC_CLIP_LOG").is_ok() {
            eprintln!("[clip-html] {html}");
        }
        let xmlss = office_clipboard::selection_xmlss(&self.wb, si, (r1, c1, r2, c2));
        if let Ok(path) = std::env::var("SC_CLIP_DUMP") {
            if let Err(e) = std::fs::write(&path, &xmlss) {
                eprintln!("[clip] dump failed: {e}");
            }
        }
        if std::env::var("SC_CLIP_LOG").is_ok() {
            eprintln!("[clip-xmlss] {}", utf8_preview_prefix(&xmlss, 400));
        }
        let html_ok = office_clipboard::write_office_clipboard(&xmlss, &html, &tsv);
        if !html_ok {
            ctx.copy_text(tsv.clone());
        }
        self.retire_previous_clipboard();
        self.clipboard.clip_stamp = Some(tsv);
        if html_ok {
            self.clipboard.clip_seq = current_os_clipboard_seq();
            self.clipboard.clip_seq_pending_sync = false;
        } else {
            self.clipboard.clip_seq = None;
            self.clipboard.clip_seq_pending_sync = true;
        }
        self.clipboard.clip_outline.source = Some((self.doc_uid, self.wb.sheet(si).identity));
        self.clipboard.clip_copied_at = Some(std::time::Instant::now());
        let merges = self.wb.sheet(si).merges.iter()
            .filter(|(a, b, c, d)| *a >= r1 && *b >= c1 && *c <= r2 && *d <= c2)
            .copied()
            .collect();
        self.clipboard.clip_pic = None;
        self.clipboard.eager_cut_source = cut.then(|| Box::new(office_clipboard::delayed::Range::new(&self.wb, si, rect)));
        self.capture_clip_metadata(si, (r1, c1, r2, c2), None, None);
        self.clipboard.clip_outline.picture = Some(super::PictureLayout::capture(&self.wb, si, rect, None, None));
        let small_deferred = (!self.wb.cell_images.is_empty())
            .then(|| {
                let (link_tab_uids, link_resolved) =
                    super::cross_book::capture_source_link_bindings(
                        self.doc_uid,
                        &self.wb.links,
                        &self.app.xlink_tab_uids,
                        &self.app.xlink_resolved,
                    );
                let range = office_clipboard::delayed::Range::new(&self.wb, si, rect)
                    .with_link_bindings(link_tab_uids, link_resolved);
                (!range.cell_images().is_empty()).then(|| std::sync::Arc::new(range))
            })
            .flatten();
        self.clipboard.clip = Some(Clip { deferred: small_deferred, sheet: si, rect: (r1, c1, r2, c2), source_rows: None, source_cols: None, cells, merges, cut });
        self.status = format_copy_status(cut, (r1, c1, r2, c2));
    }
}

pub(crate) fn format_copy_status(cut: bool, (r1, c1, r2, c2): (u32, u32, u32, u32)) -> String {
    let range = if r1 == r2 && c1 == c2 {
        sheetcore::model::cell_name(r1, c1)
    } else {
        format!(
            "{}:{}",
            sheetcore::model::cell_name(r1, c1),
            sheetcore::model::cell_name(r2, c2)
        )
    };
    format!(
        "已{} {range}（{} 行 × {} 列）",
        if cut { "剪切" } else { "复制" },
        r2 - r1 + 1,
        c2 - c1 + 1
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use sheetcore::{Cell, Value};

    #[test]
    fn filtered_full_column_copy_bounds_to_used_visible_intervals_and_pastes_cleanly() {
        let _env = crate::test_env::TestEnv::new("filtered-full-col-copy-bounds");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);

        {
            let sh = &mut app.wb.sheets[0];
            for r in 0..=50u32 {
                sh.set(
                    r,
                    0,
                    Cell {
                        value: Value::Number(f64::from(r + 1)),
                        formula: None,
                    },
                );
            }
            // Hide rows 10..=40 via filter and row 5 manually.
            sh.hidden_rows.insert_range(10, 40);
            sh.hidden_rows_user.insert(5);
        }

        let full_col = (0, 0, sheetcore::sync::MAX_ROWS - 1, 0);
        let (eff_r2, visible_rows) = filtered_visible_rows_in_rect(app.wb.sheet(0), full_col);
        let expected_rows: Vec<u32> = (0..=4).chain(6..=9).chain(41..=50).collect();
        assert_eq!(eff_r2, 50, "filtered full-column copy must tighten end row to used max row");
        assert_eq!(
            visible_rows, expected_rows,
            "filtered full-column copy must collect only used visible intervals"
        );

        // End-to-end clip_copy on filtered full column A -> paste onto unfiltered Dest sheet.
        app.wb.sheets.push(sheetcore::Sheet::new("Dest"));
        app.sheet_idx = 0;
        app.sel = (0, 0);
        app.sel_end = (sheetcore::sync::MAX_ROWS - 1, 0);
        app.clip_copy(false, &ctx);
        let clip = app.clipboard.clip.as_ref().expect("clip populated");
        assert_eq!(clip.rect, (0, 0, 50, 0));
        assert_eq!(clip.source_rows.as_deref(), Some(expected_rows.as_slice()));

        app.sheet_idx = 1;
        app.sel = (0, 2);
        app.sel_end = (0, 2);
        app.clip_paste(false, None);

        for (idx, &src_row) in expected_rows.iter().enumerate() {
            assert_eq!(
                app.wb.sheets[1].value(idx as u32, 2),
                Value::Number(f64::from(src_row + 1)),
                "mismatch at pasted row {idx} (source row {src_row})"
            );
        }
        assert!(
            app.wb.sheets[1].get(expected_rows.len() as u32, 2).is_none(),
            "no trailing empty rows beyond used visible rows should be pasted"
        );

        app.do_undo(false);
        assert!(app.wb.sheets[1].get(0, 2).is_none());
        app.do_undo(true);
        assert_eq!(app.wb.sheets[1].value(0, 2), Value::Number(1.0));
        assert_eq!(app.wb.sheets[1].value(18, 2), Value::Number(51.0));
    }

    #[test]
    fn xmlss_debug_preview_cjk_straddling_byte_400_does_not_panic() {
        // 398 ASCII bytes + 3-byte CJK char ('中') straddles byte 400 (bytes 398..401).
        let mut s = "a".repeat(398);
        s.push_str("中文表格数据");
        assert!(!s.is_char_boundary(400));
        let prefix = utf8_preview_prefix(&s, 400);
        assert_eq!(prefix.len(), 398);
        assert!(prefix.is_ascii());
        // Exact boundary at 401 includes '中'.
        assert_eq!(utf8_preview_prefix(&s, 401), format!("{}中", "a".repeat(398)));
    }

    #[test]
    fn h9_clipboard_copy_strips_hidden_formulas_on_protected_sheet() {
        let _env = crate::test_env::TestEnv::new("h9-clip-copy-hidden-formula");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let hidden_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
            hidden: true,
            ..Default::default()
        });
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Number(3.0), formula: Some("=1+2".into()) });
            sh.set_style(0, 0, hidden_sid);
            sh.set(1, 0, Cell { value: Value::Number(9.0), formula: Some("=4+5".into()) });
            sh.protection = Some(sheetcore::protection::SheetProtection::default());
        }
        app.sel = (0, 0);
        app.sel_end = (1, 0);
        app.clip_copy(false, &ctx);

        // 1) Internal Clip strips hidden A1 formula while keeping visible A2 formula.
        let clip = app.clipboard.clip.as_ref().expect("clip present");
        assert_eq!(clip.cells[0][0].0.formula, None, "hidden A1 formula must be stripped in Clip");
        assert_eq!(clip.cells[0][0].0.value, Value::Number(3.0));
        assert_eq!(clip.cells[1][0].0.formula.as_deref(), Some("=4+5"));

        // 2) HTML export strips x:fmla for hidden A1, retains for visible A2.
        let html = SheetApp::clipboard_html_filtered(&app.wb, 0, (0, 0, 1, 0), None);
        assert!(!html.contains("=1+2"), "HTML leaked hidden formula: {html}");
        assert!(html.contains("=4+5"), "HTML should retain visible formula: {html}");

        // 3) XMLSS export strips ss:Formula for hidden A1, retains for visible A2.
        let xmlss = crate::office_clipboard::build_xmlss_rows(&app.wb, 0, (0, 0, 1, 0), None, &|_| {
            "Default".into()
        });
        assert!(!xmlss.contains("=1+2"), "XMLSS leaked hidden formula: {xmlss}");
        assert!(xmlss.contains("=4+5"), "XMLSS should retain visible formula: {xmlss}");

        // 4) Delayed clipboard Range strips hidden A1 formula while keeping cached value.
        let delayed_hidden_only =
            crate::office_clipboard::delayed::Range::new(&app.wb, 0, (0, 0, 0, 0));
        assert!(!delayed_hidden_only.has_formula_in_scope());
        assert_eq!(delayed_hidden_only.cells()[0][0].0.formula, None);
        assert_eq!(delayed_hidden_only.cells()[0][0].0.value, Value::Number(3.0));
        let sparse = delayed_hidden_only.sparse_entries_with_limit(Some(10)).unwrap();
        assert_eq!(sparse[0].3.as_ref().unwrap().formula, None);
    }
}
