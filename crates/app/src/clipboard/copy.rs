//! Copy and cut from a sheet, including Office HTML and delayed exports.

use super::{Clip, current_os_clipboard_seq};
use crate::{SheetApp, column_clip, office_clipboard};
use eframe::egui;
use sheetcore::Workbook;

fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            '\n' => out.push_str("<br style=\"mso-data-placement:same-cell;\">"),
            _ => out.push(ch),
        }
    }
    out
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
                        for (k, _) in sh.styles.iter_rect((r1, c1, cr, cc)) {
                            include(k.row, k.col);
                        }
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
                for ch in st.format.chars() {
                    if ch != '\\' && ch != '\'' {
                        css.push(ch);
                    }
                }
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

        let row_count_est = visible_rows.map_or((eff_r2 - r1 + 1) as usize, <[u32]>::len);
        let area_est = row_count_est
            .saturating_mul((eff_c2 - c1 + 1) as usize)
            .min(65_536);
        let mut out = String::with_capacity(128 + area_est * 32);
        out.push_str(
            "<table border=\"0\" cellspacing=\"0\" cellpadding=\"2\" style=\"border-collapse:collapse\">",
        );
        let blank_cell = sheetcore::model::Cell::default();
        let mut emit_tr = |r: u32| {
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
                    out.push_str(css);
                    out.push('"');
                }
                if let Some(f) = &cell.formula {
                    out.push_str(" x:fmla=\"");
                    out.push_str(&html_escape(f));
                    out.push('"');
                }
                if let sheetcore::model::Value::Number(n) = &cell.value {
                    let _ = write!(out, " x:num=\"{n}\"");
                }
                out.push('>');
                if !formatted.is_empty() {
                    out.push_str(&html_escape(&formatted));
                }
                out.push_str("</td>");
            }
            out.push_str("</tr>");
        };
        match visible_rows {
            Some(rows) => {
                let last_idx = if trim_empty {
                    rows.iter().rposition(|&r| r <= eff_r2)
                } else {
                    rows.len().checked_sub(1)
                };
                if let Some(end) = last_idx {
                    for &r in &rows[..=end] {
                        emit_tr(r);
                    }
                }
            }
            None => {
                for r in r1..=eff_r2 {
                    emit_tr(r);
                }
            }
        }
        out.push_str("</table>");
        out
    }

    pub(crate) fn clip_copy(&mut self, cut: bool, ctx: &egui::Context) {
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
                        let cell = self
                            .wb
                            .sheet(si)
                            .get(r, col)
                            .map(|x| x.into_owned())
                            .unwrap_or_default();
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
            self.clipboard.clip_outline = super::CopyOutline::from_areas(&rects, same_cols);
            self.clipboard.clip_outline.source = Some((self.doc_uid, self.wb.sheet(si).identity));
            self.clipboard.clip_copied_at = Some(std::time::Instant::now());
            self.clipboard.clip_pic = None;
            self.capture_clip_metadata(
                si,
                (r_min, c_min, r_min + h - 1, c_min + w - 1),
                Some(&source_rows),
                source_cols.as_deref(),
            );
            self.clipboard.clip = Some(Clip {
                deferred: None,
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
        if !full_columns && !cut && self.net.is_some() && area > sheetcore::undo::MAX_DENSE_RECT_KEYS as u64 {
            let non_empty = self.wb.sheet(si).iter_rect(rect).count();
            if non_empty > sheetcore::undo::MAX_DENSE_RECT_KEYS {
                self.status = "选区实际非空单元格超过 50 万个，请分批复制".into();
                return;
            }
        }
        // Excel 的筛选复制只带走可见行；hidden_rows 是被筛选/分级折叠掉的行，
        // 单独手动隐藏时使用普通复制；有筛选隐藏行时只取实际可见的行。
        let filter_hidden = &self.wb.sheet(si).hidden_rows;
        let filtered = filter_hidden.intersects_range(r1,r2);
        if full_columns && column_clip::intersects_array(self.wb.sheet(si), c1, c2) {
            self.status = "整列包含数组公式或溢出区域，请选中具体数据区域后复制".into();
            return;
        }
        if full_columns && self.wb.sheet(si).merges.iter().any(|&(top, left, bottom, right)| {
            left <= c2 && right >= c1 && (top > bottom || bottom >= sheetcore::sync::MAX_ROWS)
        }) {
            self.status = "整列选区包含无效合并单元格范围".into();
            return;
        }
        if full_columns && filtered {
            self.status = "整列包含筛选隐藏行，请选中要复制的数据区域".into();
            return;
        }
        let precomputed_visible: Option<Vec<u32>> =
            filtered.then(|| (r1..=r2).filter(|r| !filter_hidden.contains(r) && !self.wb.sheet(si).hidden_rows_user.contains(r)).collect());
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
        if full_columns || (effective_area > 1_024 && !eager_debug) {
            let (range, source_rows, merges, status_msg) = if let Some(visible_rows) = precomputed_visible {
                let visible_count = visible_rows.len();
                let range = std::sync::Arc::new(office_clipboard::delayed::Range::new_filtered(
                    &self.wb,
                    si,
                    rect,
                    visible_rows.clone(),
                ));
                let status = format!(
                    "已{}可见行（{} 行 × {} 列；筛选隐藏 {} 行）",
                    if cut { "剪切" } else { "复制" },
                    visible_count,
                    c2 - c1 + 1,
                    (r2 - r1 + 1) as usize - visible_count
                );
                (range, Some(visible_rows), compact_merges, status)
            } else {
                let range = std::sync::Arc::new(office_clipboard::delayed::Range::new(&self.wb, si, rect));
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
                self.clipboard.clip_seq = current_os_clipboard_seq();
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
                let cell = self.wb.sheet(si).get(r, c).map(|c| c.into_owned()).unwrap_or(sheetcore::model::Cell {
                    value: sheetcore::model::Value::Empty,
                    formula: None,
                });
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
            // XMLSS/HTML 不能表达非连续行；筛选复制先按 Excel 的可见单元格语义
            // 压紧成纯文本，保证粘贴不把隐藏行带回来，也不让 Excel 误用带隐藏行的块。
            ctx.copy_text(tsv.clone());
            self.retire_previous_clipboard();
            self.clipboard.clip_stamp = Some(tsv);
            self.clipboard.clip_seq = None;
            self.clipboard.clip_seq_pending_sync = true;
            self.clipboard.clip_outline.source = Some((self.doc_uid, self.wb.sheet(si).identity));
            self.clipboard.clip_copied_at = Some(std::time::Instant::now());
            let visible_count = visible_rows.len();
            self.clipboard.clip_pic = None;
            self.clipboard.eager_cut_source = cut.then(|| Box::new(office_clipboard::delayed::Range::new_filtered(
                &self.wb, si, rect, visible_rows.clone(),
            )));
            self.capture_clip_metadata(si, (r1, c1, r2, c2), Some(&visible_rows), None);
            self.clipboard.clip = Some(Clip { deferred: None,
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
            eprintln!("[clip-xmlss] {}", &xmlss[..xmlss.len().min(400)]);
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
        self.clipboard.clip = Some(Clip { deferred: None, sheet: si, rect: (r1, c1, r2, c2), source_rows: None, source_cols: None, cells, merges, cut });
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
