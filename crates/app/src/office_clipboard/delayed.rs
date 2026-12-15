//! A message-only window owns the delayed formats independently of the grid's event loop.
use super::{alloc_global, cf_html, wide};
use std::cell::RefCell;
use std::ptr::null_mut;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU8, Ordering},
};
use std::thread::JoinHandle;
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, WPARAM},
    System::{DataExchange::*, LibraryLoader::GetModuleHandleW},
    UI::WindowsAndMessaging::*,
};

type Matrix = Vec<Vec<(sheetcore::Cell, u16)>>;

pub fn is_full_columns((first_row, _, last_row, _): (u32, u32, u32, u32)) -> bool {
    first_row == 0 && last_row == sheetcore::sync::MAX_ROWS - 1
}

pub struct Range {
    book: sheetcore::Workbook,
    rect: (u32, u32, u32, u32),
    visible_rows: Option<Vec<u32>>,
    source_used_bounds: Option<(u32, u32, u32, u32)>,
    cells: std::sync::OnceLock<Matrix>,
}

/// Returns `true` when `rect` already covers every occupied cell, style and metadata item in
/// `source`, so a zero-copy CoW `clipboard_snapshot()` retains zero uncopied cells.
fn rect_covers_sheet(source: &sheetcore::Sheet, (r1, c1, r2, c2): (u32, u32, u32, u32)) -> bool {
    let cells_inside = source
        .used_bounds()
        .is_none_or(|(ur1, uc1, ur2, uc2)| ur1 >= r1 && uc1 >= c1 && ur2 <= r2 && uc2 <= c2);
    if !cells_inside {
        return false;
    }
    let styles_inside = source
        .styles
        .max_coords()
        .is_none_or(|(sr2, sc2)| r1 == 0 && c1 == 0 && sr2 <= r2 && sc2 <= c2);
    if !styles_inside {
        return false;
    }
    source
        .row_styles
        .min_index()
        .is_none_or(|lo| lo >= r1 && source.row_styles.max_index().unwrap() <= r2)
        && source
            .col_styles
            .min_index()
            .is_none_or(|lo| lo >= c1 && source.col_styles.max_index().unwrap() <= c2)
        && source
            .merges
            .iter()
            .all(|&(a, b, c, d)| a >= r1 && b >= c1 && c <= r2 && d <= c2)
        && source
            .rich
            .keys()
            .all(|&(r, c)| r >= r1 && r <= r2 && c >= c1 && c <= c2)
        && source.hyperlinks.iter().all(|(&pos, link)| {
            let (a, b, c, d) = link.rect(pos);
            a >= r1 && b >= c1 && c <= r2 && d <= c2
        })
}

/// Build a minimal cropped sheet snapshot containing only the copied rectangle (and visible rows
/// when filtered) so closing a large workbook does not pin uncopied rows/columns in Win32 TLS.
/// Keeps CoW page sharing inside the copied rectangle while dropping exterior slabs & metadata.
fn cropped_clipboard_sheet(
    source: &sheetcore::Sheet,
    rect: (u32, u32, u32, u32),
    visible_rows: Option<&[u32]>,
) -> sheetcore::Sheet {
    let mut snap = source.clipboard_snapshot();
    if visible_rows.is_none() && rect_covers_sheet(source, rect) {
        return snap;
    }
    let (r1, c1, r2, c2) = rect;
    let max_r = sheetcore::sync::MAX_ROWS - 1;
    let max_c = sheetcore::sync::MAX_COLS - 1;
    let mut drop_rects: Vec<(u32, u32, u32, u32)> = Vec::new();
    if r1 > 0 {
        drop_rects.push((0, 0, r1 - 1, max_c));
    }
    if r2 < max_r {
        drop_rects.push((r2 + 1, 0, max_r, max_c));
    }
    if c1 > 0 {
        drop_rects.push((r1, 0, r2, c1 - 1));
    }
    if c2 < max_c {
        drop_rects.push((r1, c2 + 1, r2, max_c));
    }
    if let Some(rows) = visible_rows {
        let mut next_r = r1;
        for &vr in rows {
            if vr < r1 {
                continue;
            }
            if vr > r2 {
                break;
            }
            if vr > next_r {
                drop_rects.push((next_r, c1, vr - 1, c2));
            }
            next_r = vr.saturating_add(1);
        }
        if next_r <= r2 {
            drop_rects.push((next_r, c1, r2, c2));
        }
    }
    snap.loading = true;
    for (dr1, dc1, dr2, dc2) in drop_rects {
        let _ = snap.clear_cells_rect(dr1, dc1, dr2, dc2);
        let _ = snap.styles.remove_rect(dr1, dc1, dr2, dc2);
    }
    snap.cleared.clear();
    snap.loading = false;

    let vis_set: Option<std::collections::HashSet<u32>> =
        visible_rows.map(|rows| rows.iter().copied().collect());
    let row_in_scope = |r: u32| -> bool {
        r >= r1 && r <= r2 && vis_set.as_ref().is_none_or(|s| s.contains(&r))
    };
    snap.col_styles = source
        .col_styles
        .iter()
        .filter(|&(&col, _)| col >= c1 && col <= c2)
        .map(|(&col, &sid)| (col, sid))
        .collect();
    snap.row_styles = source
        .row_styles
        .iter()
        .filter(|&(&row, _)| row_in_scope(row))
        .map(|(&row, &sid)| (row, sid))
        .collect();
    let mut merges = sheetcore::merges::Merges::default();
    for &m @ (a, b, c, d) in &source.merges {
        if a <= r2 && b <= c2 && c >= r1 && d >= c1 {
            merges.push(m);
        }
    }
    snap.merges = merges;
    snap.rich = if source.rich.is_empty() {
        Default::default()
    } else {
        source
            .rich
            .iter()
            .filter(|&(&(r, c), _)| row_in_scope(r) && c >= c1 && c <= c2)
            .map(|(&pos, runs)| (pos, runs.clone()))
            .collect()
    };
    snap.hyperlinks = if source.hyperlinks.is_empty() {
        Default::default()
    } else {
        source
            .hyperlinks
            .iter()
            .filter(|&(&pos, link)| {
                let (a, b, c, d) = link.rect(pos);
                a <= r2 && b <= c2 && c >= r1 && d >= c1
            })
            .map(|(&pos, link)| (pos, link.clone()))
            .collect()
    };
    snap
}

impl Range {
    pub fn new(wb: &sheetcore::Workbook, si: usize, rect: (u32, u32, u32, u32)) -> Self {
        Self::new_with_rows(wb, si, rect, None)
    }

    pub fn new_filtered(
        wb: &sheetcore::Workbook,
        si: usize,
        rect: (u32, u32, u32, u32),
        visible_rows: Vec<u32>,
    ) -> Self {
        Self::new_with_rows(wb, si, rect, Some(visible_rows))
    }

    fn new_with_rows(
        wb: &sheetcore::Workbook,
        si: usize,
        rect: (u32, u32, u32, u32),
        visible_rows: Option<Vec<u32>>,
    ) -> Self {
        let mut book = sheetcore::Workbook::new_blank();
        let source = wb.sheet(si);
        let source_used_bounds = source.used_bounds();
        book.sheets[0] = cropped_clipboard_sheet(source, rect, visible_rows.as_deref());
        book.styles = wb.styles.clone();
        book.date_system = wb.date_system;
        Self {
            book,
            rect,
            visible_rows,
            source_used_bounds,
            cells: Default::default(),
        }
    }

    pub fn is_filtered(&self) -> bool {
        self.visible_rows.is_some()
    }

    pub fn visible_rows(&self) -> Option<&[u32]> {
        self.visible_rows.as_deref()
    }

    pub fn book(&self) -> &sheetcore::Workbook {
        &self.book
    }

    pub fn dimensions(&self) -> (u32, u32) {
        let (r1, c1, r2, c2) = self.rect;
        let rows = match &self.visible_rows {
            Some(v) => v.len() as u32,
            None => r2 - r1 + 1,
        };
        (rows, c2 - c1 + 1)
    }

    pub fn xmlss(&self) -> Option<String> {
        if let Some(rows) = &self.visible_rows {
            Some(super::selection_xmlss_filtered(&self.book, 0, self.rect, rows))
        } else if is_full_columns(self.rect) {
            super::sparse_column_xmlss(&self.book, 0, self.rect)
        } else {
            Some(super::selection_xmlss(&self.book, 0, self.rect))
        }
    }

    pub fn html(&self) -> String {
        crate::SheetApp::clipboard_html_filtered(&self.book, 0, self.rect, self.visible_rows.as_deref())
    }

    pub fn matches_cut_source(&self, live: &sheetcore::model::Sheet) -> bool {
        use std::collections::HashSet;
        let source = self.book.sheet(0);
        if source.identity != live.identity {
            return false;
        }
        let (r1, c1, r2, c2) = self.rect;
        let visible_mask_changed = |before: &sheetcore::layout::HiddenIndices,
                                    after: &sheetcore::layout::HiddenIndices| {
            let clipped = |&(a,b): &(u32,u32)| (a<=r2 && b>=r1).then_some((a.max(r1),b.min(r2)));
            before.intervals().iter().filter_map(clipped).ne(after.intervals().iter().filter_map(clipped))
        };
        if visible_mask_changed(&source.hidden_rows,&live.hidden_rows)
            || (self.is_filtered() && visible_mask_changed(&source.hidden_rows_user,&live.hidden_rows_user)) {
            return false;
        }
        let overlaps = |&&(a,b,c,d): &&(u32,u32,u32,u32)| {
            a <= r2 && b <= c2 && c >= r1 && d >= c1 && self.visible_rows.as_ref().is_none_or(|rows| {
                let i = rows.partition_point(|&r| r < a.max(r1));
                rows.get(i).is_some_and(|&r| r <= c.min(r2))
            })
        };
        if !source
                .merges
                .iter()
                .filter(overlaps)
                .eq(live.merges.iter().filter(overlaps))
        {
            return false;
        }
        if source.hyperlinks != live.hyperlinks && source.hyperlinks.iter().chain(live.hyperlinks.iter())
            .any(|(&pos, link)| overlaps(&&link.rect(pos)) && source.hyperlinks.get(&pos) != live.hyperlinks.get(&pos)) {
            return false;
        }
        if !source.col_styles.equal_in_range(&live.col_styles, c1, c2) {
            return false;
        }
        let vis_set: Option<HashSet<u32>> = self
            .visible_rows
            .as_ref()
            .map(|rows| rows.iter().copied().collect());
        let row_in_scope = |r: u32| -> bool {
            r >= r1 && r <= r2 && vis_set.as_ref().is_none_or(|s| s.contains(&r))
        };
        let mut row_style_diff = false;
        source.row_styles.visit_diff_spans(&live.row_styles, |lo, hi, _, _| {
            if hi < r1 || lo > r2 {
                return std::ops::ControlFlow::Continue(());
            }
            let clo = lo.max(r1);
            let chi = hi.min(r2);
            if vis_set.is_none() || (clo..=chi).any(|r| vis_set.as_ref().unwrap().contains(&r)) {
                row_style_diff = true;
                std::ops::ControlFlow::Break(())
            } else {
                std::ops::ControlFlow::Continue(())
            }
        });
        if row_style_diff {
            return false;
        }
        // Rich runs can change while the displayed string and cell style remain identical.
        if source.rich.keys().chain(live.rich.keys()).any(|&(r,c)|
            row_in_scope(r) && (c1..=c2).contains(&c) && source.rich.get(&(r,c)) != live.rich.get(&(r,c))) {
            return false;
        }
        let same_cell = |r: u32, c: u32| {
            let same_input = match (source.get_view(r, c), live.get_view(r, c)) {
                (Some(a), Some(b)) => match (a.formula(), b.formula()) {
                    (Some(fa), Some(fb)) => fa == fb,
                    (None, None) => a.value().as_ref() == b.value().as_ref(),
                    _ => false,
                },
                (None, None) => true,
                _ => false,
            };
            same_input
                && source.is_declared_dynamic_formula(r, c)
                    == live.is_declared_dynamic_formula(r, c)
                && source.style_of(r, c) == live.style_of(r, c)
                && source.explicit_style_of(r, c) == live.explicit_style_of(r, c)
        };
        if source.cell_version() != live.cell_version()
            || source.dynamic_formula_declarations() != live.dynamic_formula_declarations()
        {
            for (k, _) in source
                .iter_rect_views(self.rect)
                .chain(live.iter_rect_views(self.rect))
            {
                if row_in_scope(k.row) && !same_cell(k.row, k.col) {
                    return false;
                }
            }
        }
        if source.display_style_revision() != live.display_style_revision()
            || source.styles.len() != live.styles.len()
        {
            for (k, _) in source
                .styles
                .iter_rect(self.rect)
                .chain(live.styles.iter_rect(self.rect))
            {
                if row_in_scope(k.row) && !same_cell(k.row, k.col) {
                    return false;
                }
            }
        }
        true
    }

    /// Non-zero column-level styles `(rel_col, style_id)` in this range without expanding
    /// full columns into 1,048,576 per-cell entries.
    pub fn col_styles(&self) -> Vec<(u32, u16)> {
        let (_, c1, _, c2) = self.rect;
        let sh = self.book.sheet(0);
        let mut out: Vec<(u32, u16)> = sh
            .col_styles
            .iter()
            .filter_map(|(&col, &sid)| {
                (sid != 0 && col >= c1 && col <= c2).then_some((col - c1, sid))
            })
            .collect();
        out.sort_unstable_by_key(|&(rel_c, _)| rel_c);
        out
    }

    /// 稀疏提取选区内的非空或带非零有效样式的单元格 `(rel_row, rel_col, src_row, Option<Cell>, style_id)`，
    /// 避免大选区内部粘贴时将百万空格稠密物化进内存与 `last_paste`。
    pub fn sparse_entries(
        &self,
    ) -> Result<Vec<(u32, u32, u32, Option<sheetcore::Cell>, u16)>, &'static str> {
        self.sparse_entries_with_limit(Some(sheetcore::undo::MAX_DENSE_RECT_KEYS))
    }

    /// 稀疏提取选区内的非空或带非零有效样式的单元格；`max_keys == None` 表示单人 CoW 路径不受 50 万格限制。
    /// 整列选区绝不把 `col_styles` 展开为 1,048,576 个逐格条目，列级默认样式由 [`Range::col_styles`]
    /// 或 `book().sheet(0).col_styles` 直接按列传播。
    pub fn sparse_entries_with_limit(
        &self,
        max_keys: Option<usize>,
    ) -> Result<Vec<(u32, u32, u32, Option<sheetcore::Cell>, u16)>, &'static str> {
        use std::collections::HashMap;
        const OVER_LIMIT_ERR: &str = "粘贴内容过大（实际非空或带格式单元格超过 50 万个）";
        let (r1, c1, r2, c2) = self.rect;
        let sh = self.book.sheet(0);
        let vis_map: Option<HashMap<u32, u32>> = self.visible_rows.as_ref().map(|rows| {
            rows.iter()
                .enumerate()
                .map(|(idx, &r)| (r, idx as u32))
                .collect()
        });
        let map_row = |r: u32| -> Option<u32> {
            if r < r1 || r > r2 {
                return None;
            }
            match &vis_map {
                Some(m) => m.get(&r).copied(),
                None => Some(r - r1),
            }
        };

        // Collect sparse coordinates `(rel_row, rel_col, src_row)` in a flat Vec + sort/dedup
        // instead of per-cell `BTreeSet` tree nodes.
        let mut coords: Vec<(u32, u32, u32)> = Vec::new();
        let over_limit = |len: usize| max_keys.is_some_and(|limit| len > limit);
        let soft_cap = max_keys.map(|limit| limit.saturating_mul(2).max(limit));
        let compact_and_check = |coords: &mut Vec<(u32, u32, u32)>| -> Result<(), &'static str> {
            coords.sort_unstable();
            coords.dedup();
            if over_limit(coords.len()) {
                return Err(OVER_LIMIT_ERR);
            }
            Ok(())
        };

        for (k, _) in sh.iter_rect(self.rect) {
            if let Some(rr) = map_row(k.row) {
                coords.push((rr, k.col - c1, k.row));
                if soft_cap.is_some_and(|cap| coords.len() > cap) {
                    compact_and_check(&mut coords)?;
                }
            }
        }
        for (k, _) in sh.styles.iter_rect(self.rect) {
            if let Some(rr) = map_row(k.row) {
                coords.push((rr, k.col - c1, k.row));
                if soft_cap.is_some_and(|cap| coords.len() > cap) {
                    compact_and_check(&mut coords)?;
                }
            }
        }
        let width = u64::from(c2 - c1 + 1);
        for (&r, &sid) in &sh.row_styles {
            if sid != 0 {
                if let Some(rr) = map_row(r) {
                    if max_keys.is_some_and(|limit| width > limit as u64) {
                        return Err(OVER_LIMIT_ERR);
                    }
                    coords.reserve(width as usize);
                    for col in c1..=c2 {
                        coords.push((rr, col - c1, r));
                    }
                    if soft_cap.is_some_and(|cap| coords.len() > cap) {
                        compact_and_check(&mut coords)?;
                    }
                }
            }
        }
        // Full-column selections propagate column-level styles directly as metadata rather than
        // materializing 1,048,576 blank rows per styled column.
        let full_cols = self.visible_rows.is_none() && is_full_columns(self.rect);
        if !full_cols && !sh.col_styles.is_empty() {
            let styled_cols: Vec<u32> = sh
                .col_styles
                .iter()
                .filter_map(|(&col, &sid)| (sid != 0 && col >= c1 && col <= c2).then_some(col))
                .collect();
            if !styled_cols.is_empty() {
                let row_count = match &self.visible_rows {
                    Some(rows) => rows.len() as u64,
                    None => u64::from(r2 - r1 + 1),
                };
                if let Some(limit) = max_keys
                    && (styled_cols.len() as u64).saturating_mul(row_count) > limit as u64
                {
                    return Err(OVER_LIMIT_ERR);
                }
                for col in styled_cols {
                    match &self.visible_rows {
                        Some(rows) => {
                            coords.reserve(rows.len());
                            for (idx, &r) in rows.iter().enumerate() {
                                coords.push((idx as u32, col - c1, r));
                            }
                        }
                        None => {
                            coords.reserve((r2 - r1 + 1) as usize);
                            for r in r1..=r2 {
                                coords.push((r - r1, col - c1, r));
                            }
                        }
                    }
                    if soft_cap.is_some_and(|cap| coords.len() > cap) {
                        compact_and_check(&mut coords)?;
                    }
                }
            }
        }

        compact_and_check(&mut coords)?;

        let mut out = Vec::with_capacity(coords.len());
        for (rel_r, rel_c, src_r) in coords {
            let src_c = c1 + rel_c;
            let cell = sh.get(src_r, src_c).map(|c| c.into_owned());
            let style = sh.style_of(src_r, src_c);
            if cell.as_ref().is_some_and(|c| !c.is_blank()) || style != 0 {
                out.push((rel_r, rel_c, src_r, cell, style));
            }
        }
        Ok(out)
    }

    /// 稀疏提取剪切源需要清空的非空或显式样式坐标 `(src_row, src_col)`。
    pub fn sparse_cut_source_keys(&self) -> Result<Vec<(u32, u32)>, &'static str> {
        use std::collections::{BTreeSet, HashSet};
        let (r1, _, r2, _) = self.rect;
        let sh = self.book.sheet(0);
        let vis_set: Option<HashSet<u32>> = self
            .visible_rows
            .as_ref()
            .map(|rows| rows.iter().copied().collect());
        let row_ok = |r: u32| r >= r1 && r <= r2 && vis_set.as_ref().is_none_or(|s| s.contains(&r));

        let mut keys = BTreeSet::new();
        let max_keys = sheetcore::undo::MAX_DENSE_RECT_KEYS;
        for (k, _) in sh.iter_rect(self.rect) {
            if row_ok(k.row) {
                keys.insert((k.row, k.col));
                if keys.len() > max_keys {
                    return Err("剪切源非空单元格超过 50 万个，请分批操作");
                }
            }
        }
        for (k, _) in sh.styles.iter_rect(self.rect) {
            if row_ok(k.row) {
                keys.insert((k.row, k.col));
                if keys.len() > max_keys {
                    return Err("剪切源带格式单元格超过 50 万个，请分批操作");
                }
            }
        }
        Ok(keys.into_iter().collect())
    }

    pub fn cells(&self) -> &Matrix {
        self.cells.get_or_init(|| {
            let (r1, c1, r2, c2) = self.rect;
            let sh = self.book.sheet(0);
            let build_row = |r: u32| -> Vec<(sheetcore::Cell, u16)> {
                (c1..=c2)
                    .map(|c| (sh.get(r, c).map(|cell| cell.into_owned()).unwrap_or_default(), sh.style_of(r, c)))
                    .collect()
            };
            match &self.visible_rows {
                Some(rows) => rows.iter().map(|&r| build_row(r)).collect(),
                None => (r1..=r2).map(build_row).collect(),
            }
        })
    }

    pub fn text(&self) -> String {
        let mut text = String::new();
        let (r1, c1, r2, c2) = self.rect;
        let sh = self.book.sheet(0);
        let area = match &self.visible_rows {
            Some(rows) => (rows.len() as u64).saturating_mul(u64::from(c2 - c1 + 1)),
            None => u64::from(r2 - r1 + 1).saturating_mul(u64::from(c2 - c1 + 1)),
        };
        let trim_empty = r2 >= 1_000_000 || c2 >= 16_000 || area > 4_096;
        let (eff_r2, eff_c2) = if trim_empty {
            let Some((_, _, ur2, uc2)) = self.source_used_bounds.or_else(|| sh.used_bounds()) else {
                return String::new();
            };
            let er = r2.min(ur2);
            let ec = c2.min(uc2);
            if er < r1 || ec < c1 {
                return String::new();
            }
            if self.visible_rows.is_none() && (er - r1) >= 256 && (ec - c1) <= 64 {
                // Tighten trailing empty rows for copied full columns using O(pages) reverse scan.
                let mut tight_r: Option<u32> = None;
                for col in c1..=ec {
                    let hit = if sh.get(er, col).is_some() {
                        Some(er)
                    } else {
                        sh.next_occupied_in_col(col, er, false).filter(|&r| r >= r1)
                    };
                    if let Some(r) = hit {
                        tight_r = Some(tight_r.map_or(r, |m| m.max(r)));
                    }
                }
                let Some(tr) = tight_r else {
                    return String::new();
                };
                (tr, ec)
            } else {
                (er, ec)
            }
        } else {
            (r2, c2)
        };
        let mut append_row = |r: u32| {
            for c in c1..=eff_c2 {
                if c != c1 {
                    text.push('\t');
                }
                if let Some(cell) = sh.get_view(r, c) {
                    let style = self.book.styles.get(sh.style_of(r, c));
                    let val = cell.value();
                    text.push_str(&sheetcore::style::format_value_in(
                        self.book.date_system,
                        val.as_ref(),
                        &style.format,
                    ));
                }
            }
            text.push('\n');
        };
        match &self.visible_rows {
            Some(rows) => {
                let last_idx = if trim_empty {
                    rows.iter().rposition(|&r| r <= eff_r2)
                } else {
                    rows.len().checked_sub(1)
                };
                if let Some(end) = last_idx {
                    for &r in &rows[..=end] {
                        append_row(r);
                    }
                }
            }
            None => {
                for r in r1..=eff_r2 {
                    append_row(r);
                }
            }
        }
        text
    }

    /// Render `CF_UNICODETEXT` for Win32 clipboard: always returns at least `"\n"`
    /// so `egui-winit` never silently drops `Ctrl+V` on blank DV or full-column copies,
    /// while avoiding huge TSV renders when a full column has sparse data at distant rows.
    fn clipboard_text(&self) -> String {
        if !self.is_filtered() && is_full_columns(self.rect) {
            let (r1, c1, r2, c2) = self.rect;
            let sh = self.book.sheet(0);
            let Some((_, _, ur2, uc2)) = sh.used_bounds() else {
                return "\n".into();
            };
            let er = r2.min(ur2);
            let ec = c2.min(uc2);
            if er < r1 || ec < c1 {
                return "\n".into();
            }
            let tight_r = if (ec - c1) <= 64 {
                let mut max_r: Option<u32> = None;
                for col in c1..=ec {
                    let hit = if sh.get(er, col).is_some() {
                        Some(er)
                    } else {
                        sh.next_occupied_in_col(col, er, false).filter(|&r| r >= r1)
                    };
                    if let Some(r) = hit {
                        max_r = Some(max_r.map_or(r, |m| m.max(r)));
                    }
                }
                let Some(tr) = max_r else {
                    return "\n".into();
                };
                tr
            } else {
                er
            };
            let cols = u64::from(ec - c1 + 1);
            let rows = u64::from(tight_r - r1 + 1);
            if rows.saturating_mul(cols) > 200_000 {
                return "\n".into();
            }
        }
        let text = self.text();
        if text.is_empty() {
            "\n".into()
        } else {
            text
        }
    }
}

struct Selection {
    range: std::sync::Arc<Range>,
    xml: u32,
    html: u32,
    pending: Vec<u32>,
}

impl Selection {
    fn bytes(&self, format: u32) -> Vec<u8> {
        if format == self.xml {
            let Some(xml) = self.range.xmlss() else {
                return Vec::new();
            };
            let mut bytes = xml.into_bytes();
            bytes.push(0);
            bytes
        } else if format == self.html {
            cf_html(&self.range.html())
        } else {
            let text = self.range.clipboard_text();
            let mut out = Vec::with_capacity(text.len().saturating_mul(2) + 2);
            for u in text.encode_utf16() {
                out.extend_from_slice(&u.to_le_bytes());
            }
            out.extend_from_slice(&[0, 0]);
            out
        }
    }

    fn render(&mut self, format: u32) {
        let Some(i) = self.pending.iter().position(|f| *f == format) else {
            return;
        };
        let bytes = self.bytes(format);
        if bytes.is_empty() {
            return;
        }
        let mem = alloc_global(&bytes);
        if !mem.is_null() {
            unsafe {
                if SetClipboardData(format, mem).is_null() {
                    super::GlobalFree(mem);
                } else {
                    self.pending.swap_remove(i);
                }
            }
        }
    }
}

thread_local! { static SELECTION: RefCell<Option<Selection>> = const { RefCell::new(None) }; }

// The owner thread can be asked to retire after egui publishes a replacement,
// or to persist pending formats after the application window has gone away.
const PUBLISHED: u8 = 0;
const AFTER_REPLACEMENT: u8 = 1;
const FINISH: u8 = 2;

unsafe fn persist_formats(hwnd: HWND) -> bool {
    unsafe {
        if GetClipboardOwner() != hwnd {
            return true;
        }
        if OpenClipboard(hwnd) == 0 {
            return false;
        }
        let done = GetClipboardOwner() != hwnd
            || SELECTION.with_borrow_mut(|state| {
                state.as_mut().is_none_or(|s| {
                    for format in s.pending.clone() {
                        s.render(format);
                    }
                    s.pending.is_empty()
                })
            });
        CloseClipboard();
        done
    }
}

unsafe extern "system" fn messages(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_RENDERFORMAT => SELECTION.with_borrow_mut(|data| {
                if let Some(s) = data {
                    s.render(wp as u32);
                }
            }),
            WM_RENDERALLFORMATS => {
                persist_formats(hwnd);
            }
            WM_DESTROYCLIPBOARD => {
                SELECTION.with_borrow_mut(|s| *s = None);
                PostMessageW(hwnd, WM_NULL, 0, 0);
            }
            WM_DESTROY => PostQuitMessage(0),
            _ => return DefWindowProcW(hwnd, msg, wp, lp),
        }
        0
    }
}

struct Worker {
    window: usize,
    request: Arc<AtomicU8>,
    thread: JoinHandle<()>,
}

impl Worker {
    fn request(&self, mode: u8) {
        self.request.store(mode, Ordering::Release);
        // WM_NULL is harmless even if a completed worker's HWND has been reused.
        unsafe {
            PostMessageW(self.window as HWND, WM_NULL, 0, 0);
        }
    }
}

static RETIRING: Mutex<Vec<Worker>> = Mutex::new(Vec::new());

/// Called after run_native returns and has destroyed the GUI and dropped its
/// document locks. Keep the owning process alive until Win32 owns the bytes.
pub fn finish_after_gui_exit() {
    let retiring = std::mem::take(&mut *RETIRING.lock().unwrap_or_else(|e| e.into_inner()));
    for worker in &retiring {
        worker.request(FINISH);
    }
    for worker in retiring {
        let _ = worker.thread.join();
    }
}

pub struct Owner {
    window: usize,
    worker: Option<Worker>,
}

impl Owner {
    pub fn is_current(&self) -> bool {
        #[cfg(test)]
        {
            crate::TEST_CLIP_GEN.with(|seq| seq.get() == self.window)
        }
        #[cfg(not(test))]
        unsafe {
            GetClipboardOwner() == self.window as HWND
        }
    }

    pub fn publish(range: std::sync::Arc<Range>) -> Option<Self> {
        #[cfg(test)]
        {
            let _ = range;
            crate::clear_test_clipboard();
            Some(Self {
                window: crate::TEST_CLIP_GEN.with(|seq| seq.get()),
                worker: None,
            })
        }
        #[cfg(not(test))]
        Self::publish_native(range)
    }

    fn publish_native(range: std::sync::Arc<Range>) -> Option<Self> {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let request = Arc::new(AtomicU8::new(PUBLISHED));
        let mode = request.clone();
        let thread = std::thread::spawn(move || unsafe {
            let sh = range.book.sheet(0);
            let full_cols = !range.is_filtered() && is_full_columns(range.rect);
            // The XMLSS table preserves the complete dimensions and sparse row indices
            // of full columns and formulas without losing structure in HTML/TSV.
            // Full columns always emit XMLSS only, so skip scanning up to millions of cells for formulas.
            let has_formula = if full_cols {
                false
            } else {
                match &range.visible_rows {
                    Some(rows) => {
                        let vis: std::collections::HashSet<u32> = rows.iter().copied().collect();
                        sh.iter_rect_views(range.rect)
                            .any(|(k, view)| view.formula().is_some() && vis.contains(&k.row))
                    }
                    None => sh
                        .iter_rect_views(range.rect)
                        .any(|(_, view)| view.formula().is_some()),
                }
            };
            let class = wide("CellanDelayedClipboard");
            let instance = GetModuleHandleW(std::ptr::null());
            let wc = WNDCLASSW {
                lpfnWndProc: Some(messages),
                hInstance: instance,
                lpszClassName: class.as_ptr(),
                ..Default::default()
            };
            RegisterClassW(&wc);
            let hwnd = CreateWindowExW(
                0,
                class.as_ptr(),
                std::ptr::null(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                null_mut(),
                instance,
                std::ptr::null(),
            );
            if hwnd.is_null() {
                return;
            }
            let xml = RegisterClipboardFormatW(wide("XML Spreadsheet").as_ptr());
            let html = RegisterClipboardFormatW(wide("HTML Format").as_ptr());
            if xml == 0 || html == 0 || OpenClipboard(hwnd) == 0 {
                DestroyWindow(hwnd);
                return;
            }
            let pending = if full_cols {
                // 整列复制保留 XMLSS 与 CF_UNICODETEXT（延迟按需裁剪渲染），避免系统文本剪贴板缺失导致 Ctrl+V 被吞
                vec![xml, 13]
            } else if has_formula {
                // 含公式选区：省略 HTML 以防 WPS 优先用 HTML 丢公式，但保留 CF_UNICODETEXT 供纯文本应用粘贴显示值
                vec![xml, 13]
            } else {
                vec![xml, html, 13]
            };
            let ready = EmptyClipboard() != 0
                && pending.iter().all(|&f| {
                    SetClipboardData(f, null_mut());
                    IsClipboardFormatAvailable(f) != 0
                });
            if ready {
                super::record_internal_clipboard_seq();
                SELECTION.with_borrow_mut(|s| {
                    *s = Some(Selection {
                        range,
                        xml,
                        html,
                        pending,
                    })
                });
            }
            CloseClipboard();
            if !ready || tx.send(hwnd as usize).is_err() {
                DestroyWindow(hwnd);
                return;
            }
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                DispatchMessageW(&msg);
                match mode.load(Ordering::Acquire) {
                    AFTER_REPLACEMENT if GetClipboardOwner() != hwnd => {
                        DestroyWindow(hwnd);
                    }
                    FINISH => {
                        if persist_formats(hwnd) {
                            DestroyWindow(hwnd);
                        } else {
                            SetTimer(hwnd, 1, 100, None);
                        }
                    }
                    _ => {}
                }
            }
        });
        let window = rx.recv().ok()?;
        Some(Self {
            window,
            worker: Some(Worker {
                window,
                thread,
                request,
            }),
        })
    }

    fn retire(&mut self, mode: u8) {
        if let Some(worker) = self.worker.take() {
            worker.request(mode);
            let mut retiring = RETIRING.lock().unwrap_or_else(|e| e.into_inner());
            retiring.retain(|worker| !worker.thread.is_finished());
            retiring.push(worker);
        }
    }

    pub fn after_replacement(mut self) {
        self.retire(AFTER_REPLACEMENT);
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        self.retire(FINISH);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sheetcore::{Cell, Value, Workbook};

    /// A fresh process gets its own window station and therefore its own clipboard.
    /// Exercise the Win32 render messages without ever opening the desktop user's clipboard.
    #[test]
    fn native_clipboard_renders_and_keeps_formats_after_owner_exit() {
        const CHILD_FLAG: &str = "CELLAN_PRIVATE_CLIPBOARD_TEST";
        const TEST: &str = "office_clipboard::delayed::tests::native_clipboard_renders_and_keeps_formats_after_owner_exit";
        if std::env::var_os(CHILD_FLAG).is_none() || !std::env::args().any(|arg| arg == TEST) {
            let _env = crate::test_env::TestEnv::new("native-clipboard");
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture"])
                .env(CHILD_FLAG, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        use std::ptr::null;
        use windows_sys::Win32::System::StationsAndDesktops::*;
        const MAXIMUM_ALLOWED: u32 = 0x0200_0000;
        let name = wide(&format!("CellanClipTest{}", std::process::id()));
        // This child owns the station handles for its entire lifetime.
        unsafe {
            let station = CreateWindowStationW(name.as_ptr(), 0, MAXIMUM_ALLOWED, null());
            assert!(!station.is_null(), "{}", std::io::Error::last_os_error());
            assert_ne!(
                SetProcessWindowStation(station),
                0,
                "{}",
                std::io::Error::last_os_error()
            );
            let desktop = CreateDesktopW(
                wide("Default").as_ptr(),
                null(),
                null(),
                0,
                MAXIMUM_ALLOWED,
                null(),
            );
            assert!(!desktop.is_null(), "{}", std::io::Error::last_os_error());
            assert_ne!(
                SetThreadDesktop(desktop),
                0,
                "{}",
                std::io::Error::last_os_error()
            );
        }
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Text("快照".into()),
                formula: None,
            },
        );
        let range = std::sync::Arc::new(Range::new(&wb, 0, (0, 0, 35, 30)));
        let owner = Owner::publish_native(range.clone())
            .expect("register delayed formats in private station");
        let xml_format = unsafe { RegisterClipboardFormatW(wide("XML Spreadsheet").as_ptr()) };
        let html_format = unsafe { RegisterClipboardFormatW(wide("HTML Format").as_ptr()) };
        let read = |format| {
            String::from_utf8(super::super::read_format(format).expect("clipboard data")).unwrap()
        };
        assert!(read(xml_format).contains(">快照</Data>"));
        // Hold the clipboard open as an external reader. Releasing the GUI's
        // owner must return before that reader releases its lock; process exit
        // still waits until every outstanding format has been persisted.
        assert_ne!(unsafe { OpenClipboard(null_mut()) }, 0);
        let (released, receipt) = std::sync::mpsc::channel();
        let exit = std::thread::spawn(move || {
            drop(owner);
            let _ = released.send(());
            finish_after_gui_exit();
        });
        let returned = receipt
            .recv_timeout(std::time::Duration::from_secs(2))
            .is_ok();
        unsafe {
            CloseClipboard();
        }
        assert!(returned, "dropping the GUI blocked on clipboard rendering");
        exit.join().unwrap();
        assert!(read(html_format).contains("快照"));
        let utf16 = super::super::read_format_raw(13).unwrap();
        let words: Vec<_> = utf16
            .chunks_exact(2)
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
            .take_while(|w| *w != 0)
            .collect();
        assert!(String::from_utf16(&words).unwrap().starts_with("快照"));
        assert!(range.cells.get().is_none());

        let old_range = Arc::new(Range::new(&wb, 0, (0, 0, 36, 30)));
        let old = Owner::publish_native(old_range.clone()).unwrap();
        old.after_replacement();
        let html = "<table><tr><td>替换</td></tr></table>";
        assert!(super::super::write_office_clipboard_native(
            "<Workbook>替换</Workbook>",
            html,
            "替换"
        ));
        // Synchronize the worker before checking the OS-owned replacement.
        finish_after_gui_exit();
        assert!(read(xml_format).contains("替换") && read(html_format).contains("替换"));
        assert_eq!(Arc::strong_count(&old_range), 1);

        let bottom = sheetcore::sync::MAX_ROWS - 1;
        wb.sheets[0].set(
            bottom,
            2,
            Cell {
                value: Value::Number(42.0),
                formula: None,
            },
        );
        let columns = std::sync::Arc::new(Range::new(&wb, 0, (0, 0, bottom, 2)));
        let owner = Owner::publish_native(columns.clone()).expect("register full columns");
        let xml = read(xml_format);
        assert!(xml.contains("ss:ExpandedColumnCount=\"3\""));
        assert!(xml.contains("ss:ExpandedRowCount=\"1048576\""));
        assert!(xml.contains("ss:Index=\"1048576\""));
        assert!(xml.contains(">42</Data>"));
        assert!(xml.len() < 16_384 && columns.cells.get().is_none());
        let col_utf16 = super::super::read_format_raw(13).expect("full-column copy must expose CF_UNICODETEXT");
        let col_words: Vec<_> = col_utf16
            .chunks_exact(2)
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
            .take_while(|w| *w != 0)
            .collect();
        assert!(!String::from_utf16(&col_words).unwrap().is_empty());
        drop(owner);
        finish_after_gui_exit();

        let filtered = std::sync::Arc::new(Range::new_filtered(&wb, 0, (0, 0, bottom, 2), vec![0, bottom]));
        let owner_filt = Owner::publish_native(filtered.clone()).expect("register filtered delayed rich formats");
        let filt_xml = read(xml_format);
        let filt_html = read(html_format);
        assert!(filt_xml.contains("ss:ExpandedRowCount=\"2\""));
        assert!(filt_xml.contains(">快照</Data>") && filt_xml.contains(">42</Data>"));
        assert!(filt_html.contains("快照") && filt_html.contains("42"));
        drop(owner_filt);
        finish_after_gui_exit();
    }

    #[test]
    fn deferred_clipboard_format_requests_render_only_the_snapshot() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Text("中文".into()),
                formula: None,
            },
        );
        wb.sheets[0].set(
            1,
            0,
            Cell {
                value: Value::Number(42.0),
                formula: Some("=B2+2".into()),
            },
        );
        wb.sheets[0].merges.push((0, 0, 0, 1));
        let range = std::sync::Arc::new(Range::new(&wb, 0, (0, 0, 1, 1)));
        let selection = Selection {
            range: range.clone(),
            xml: 100,
            html: 101,
            pending: vec![100],
        };
        wb.sheets[0].set(0, 0, Cell::default());
        let xml = String::from_utf8(selection.bytes(100)).unwrap();
        assert!(xml.contains("ss:MergeAcross=\"1\""));
        assert!(xml.contains("ss:Formula=\"=RC[1]+2\""));
        assert!(xml.contains(">中文</Data>"));
        assert!(xml.ends_with('\0'));
        let html = String::from_utf8(selection.bytes(101)).unwrap();
        assert!(html.contains("colspan=\"2\""));
        assert!(html.contains("中文"));
        let bytes = selection.bytes(13);
        let words: Vec<_> = bytes
            .chunks_exact(2)
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
            .collect();
        assert_eq!(String::from_utf16(&words).unwrap(), "中文\t\n42\t\n\0");
        assert!(range.cells.get().is_none());
    }

    #[test]
    fn filtered_delayed_selection_renders_compacted_rich_xmlss_and_html() {
        let mut wb = Workbook::new_blank();
        let bold = wb.styles.intern(sheetcore::style::CellStyle {
            bold: true,
            fill: Some([255, 235, 156]),
            ..Default::default()
        });
        let sh = &mut wb.sheets[0];
        sh.set(0, 0, Cell { value: Value::Text("保留首行".into()), formula: None });
        sh.set_style(0, 0, bold);
        sh.set(1, 0, Cell { value: Value::Text("隐藏行不应出现".into()), formula: None });
        sh.set(5, 0, Cell { value: Value::Number(10.0), formula: None });
        sh.set(5, 1, Cell { value: Value::Number(20.0), formula: Some("=A6*2".into()) });
        let range = Arc::new(Range::new_filtered(&wb, 0, (0, 0, 5, 1), vec![0, 5]));
        let xml = range.xmlss().unwrap();
        assert!(xml.contains("ss:ExpandedColumnCount=\"2\" ss:ExpandedRowCount=\"2\""));
        assert!(xml.contains("保留首行"));
        assert!(!xml.contains("隐藏行不应出现"));
        assert!(xml.contains("ss:Formula=\"=RC[-1]*2\""));
        assert!(xml.contains("ss:Bold=\"1\""));
        let html = range.html();
        assert_eq!(html.matches("<tr>").count(), 2);
        assert!(html.contains("保留首行") && !html.contains("隐藏行不应出现"));
        assert!(html.contains("font-weight:bold;"));
    }

    #[test]
    fn external_full_columns_and_million_cell_sparse_xmlss_paste_and_undo() {
        let _env = crate::test_env::TestEnv::new("sparse-xmlss-paste");
        let ctx = eframe::egui::Context::default();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);

        // 构造外部 Excel 整列稀疏 XMLSS（3 列 × 1048576 行，含样式、合并与相对/混合公式）
        let mut src_wb = Workbook::new_blank();
        let bold = src_wb.styles.intern(sheetcore::style::CellStyle {
            bold: true,
            fill: Some([200, 230, 255]),
            ..Default::default()
        });
        src_wb.sheets[0].set(0, 0, Cell { value: Value::Number(7.0), formula: None });
        src_wb.sheets[0].set_style(0, 0, bold);
        src_wb.sheets[0].set(
            900_000,
            1,
            Cell {
                value: Value::Number(14.0),
                formula: Some("=A$1*2".into()),
            },
        );
        src_wb.sheets[0].merge_range(10, 0, 11, 1);
        src_wb.sheets[0].set(10, 0, Cell { value: Value::Text("整列合并".into()), formula: None });
        let xml = super::super::sparse_column_xmlss(&src_wb, 0, (0, 0, 1_048_575, 2)).unwrap();
        let sparse = sheetcore::clipboard_xmlss::parse_sparse(&xml).expect("稀疏整列解析应成功");

        // 目标表 D:F 尾部预置旧数据，验证粘贴后会被稀疏清理且可完整 Undo
        app.wb.sheets[0].set(950_000, 4, Cell { value: Value::Number(999.0), formula: None });
        app.wb.sheets[0].set_style(950_000, 4, bold);
        app.sel = (0, 3); // D1
        app.sel_end = app.sel;
        assert!(app.paste_sparse_xmlss(&sparse), "status={}", app.status);
        assert!(app.editor.last_paste.is_none(), "大范围稀疏粘贴不应驻留稠密 last_paste");
        assert_eq!(app.wb.sheets[0].value(0, 3), Value::Number(7.0));
        assert!(app.wb.styles.get(app.wb.sheets[0].style_of(0, 3)).bold);
        assert_eq!(
            app.wb.sheets[0].formula_of(900_000, 4),
            Some("=D$1*2")
        );
        assert_eq!(app.wb.sheets[0].value(900_000, 4), Value::Number(14.0));
        assert!(app.wb.sheets[0].merges.contains(&(10, 3, 11, 4)));
        assert!(app.wb.sheets[0].get(950_000, 4).is_none(), "目标列旧尾部非空格应被清空");
        assert_eq!(app.wb.sheets[0].style_of(950_000, 4), 0);

        // Undo 必须完整还原尾部旧格与合并状态
        app.do_undo(false);
        assert_eq!(app.wb.sheets[0].value(950_000, 4), Value::Number(999.0));
        assert!(app.wb.styles.get(app.wb.sheets[0].style_of(950_000, 4)).bold);
        assert!(app.wb.sheets[0].get(0, 3).is_none());
        assert!(!app.wb.sheets[0].merges.contains(&(10, 3, 11, 4)));
    }

    #[test]
    fn internal_million_cell_sparse_deferred_copy_and_cut_paste_without_dense_matrix() {
        let _env = crate::test_env::TestEnv::new("internal-sparse-deferred-paste");
        let ctx = eframe::egui::Context::default();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        let bold = app.wb.styles.intern(sheetcore::style::CellStyle {
            bold: true,
            ..Default::default()
        });
        // A1:J100000 共 100 万格（超过 50 万稠密阈值），仅含少量非空/样式格
        app.wb.sheets[0].set(0, 0, Cell { value: Value::Number(5.0), formula: None });
        app.wb.sheets[0].set_style(0, 0, bold);
        app.wb.sheets[0].set(
            99_999,
            9,
            Cell {
                value: Value::Number(15.0),
                formula: Some("=A1*3".into()),
            },
        );
        app.wb.sheets.push(sheetcore::Sheet::new("Dest"));
        app.wb.sheets[1].set(80_000, 5, Cell { value: Value::Text("旧脏值".into()), formula: None });

        app.sheet_idx = 0;
        app.sel = (0, 0);
        app.sel_end = (99_999, 9);
        app.clip_copy(false, &ctx);
        let range = app
            .clipboard.clip
            .as_ref()
            .and_then(|c| c.deferred.clone())
            .expect("100 万格选区应走延迟快照");

        app.sheet_idx = 1;
        app.sel = (2, 1); // B3
        app.sel_end = app.sel;
        app.clip_paste(false, None);

        assert!(range.cells.get().is_none(), "严禁物化 100 万格稠密 Matrix");
        assert!(app.editor.last_paste.is_none(), "严禁把百万空格塞进 last_paste");
        assert_eq!(app.wb.sheets[1].value(2, 1), Value::Number(5.0), "status={}", app.status);
        assert!(app.wb.styles.get(app.wb.sheets[1].style_of(2, 1)).bold);
        assert_eq!(
            app.wb.sheets[1].formula_of(100_001, 10),
            Some("=B3*3")
        );
        assert_eq!(app.wb.sheets[1].value(100_001, 10), Value::Number(15.0));
        assert!(app.wb.sheets[1].get(80_000, 5).is_none(), "目标矩形内旧值应被稀疏清理");

        app.do_undo(false);
        assert_eq!(app.wb.sheets[1].value(80_000, 5), Value::Text("旧脏值".into()));
        assert!(app.wb.sheets[1].get(2, 1).is_none());

        // 5 万格稀疏延迟剪切（> 4,096 且 <= 50 万）同样走稀疏路径、清空剪切源并支持 Undo
        app.sheet_idx = 0;
        app.sel = (0, 0);
        app.sel_end = (4_999, 9);
        app.clip_copy(true, &ctx);
        let cut_range = app.clipboard.clip.as_ref().and_then(|c| c.deferred.clone()).unwrap();
        app.sheet_idx = 1;
        app.sel = (10, 0);
        app.sel_end = app.sel;
        app.clip_paste(false, None);
        assert!(cut_range.cells.get().is_none(), "稀疏剪切粘贴不得稠密展开");
        assert!(app.wb.sheets[0].get(0, 0).is_none(), "剪切源应被清空");
        assert_eq!(app.wb.sheets[1].value(10, 0), Value::Number(5.0));
        app.do_undo(false);
        assert_eq!(app.wb.sheets[0].value(0, 0), Value::Number(5.0));
    }

    #[test]
    fn full_column_text_and_html_trim_trailing_empty_rows_and_cols() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Text("A1".into()), formula: None });
        wb.sheets[0].set(2, 0, Cell { value: Value::Number(99.0), formula: None });
        // Distant column data must not bloat full-column A copy.
        wb.sheets[0].set(500_000, 5, Cell { value: Value::Number(1.0), formula: None });

        let full_col_a = Range::new(&wb, 0, (0, 0, sheetcore::sync::MAX_ROWS - 1, 0));
        assert_eq!(full_col_a.text(), "A1\n\n99\n");

        let empty_col_b = Range::new(&wb, 0, (0, 1, sheetcore::sync::MAX_ROWS - 1, 1));
        assert_eq!(empty_col_b.text(), "");

        let full_row_0 = Range::new(&wb, 0, (0, 0, 0, sheetcore::sync::MAX_COLS - 1));
        assert_eq!(full_row_0.text(), "A1\t\t\t\t\t\n");

        let html = full_col_a.html();
        assert!(html.contains("A1") && html.contains("99"));
        assert!(html.len() < 4096, "full-column HTML must be trimmed, got {} bytes", html.len());
    }

    #[test]
    fn over_500k_dense_copy_paste_uses_cow_batch_and_undoes_cleanly() {
        let _env = crate::test_env::TestEnv::new("over-500k-cow-paste");
        let ctx = eframe::egui::Context::default();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        // 55,000 rows x 10 cols = 550,000 non-empty cells (> 500,000 old cap)
        {
            let sh = &mut app.wb.sheets[0];
            for r in 0..55_000u32 {
                for c in 0..10u32 {
                    sh.set(r, c, Cell { value: Value::Number((r * 10 + c) as f64), formula: None });
                }
            }
        }
        app.wb.sheets.push(sheetcore::Sheet::new("Dest"));
        app.sheet_idx = 0;
        app.sel = (0, 0);
        app.sel_end = (54_999, 9);
        app.clip_copy(false, &ctx);
        assert!(
            app.clipboard.clip.as_ref().and_then(|c| c.deferred.as_ref()).is_some(),
            "55 万非空格复制不应被 50 万上限拒绝: {}",
            app.status
        );

        app.sheet_idx = 1;
        app.sel = (0, 0);
        app.sel_end = (0, 0);
        app.clip_paste(false, None);
        assert_eq!(app.wb.sheets[1].len(), 550_000, "status={}", app.status);
        assert_eq!(app.wb.sheets[1].value(54_999, 9), Value::Number(549_999.0));

        app.do_undo(false);
        assert_eq!(app.wb.sheets[1].len(), 0);
        app.do_undo(true);
        assert_eq!(app.wb.sheets[1].len(), 550_000);
        assert_eq!(app.wb.sheets[1].value(54_999, 9), Value::Number(549_999.0));
    }

    #[test]
    fn blank_large_and_full_column_delayed_clipboard_renders_non_empty_unicode_text() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].dv.push(sheetcore::dv::DataValidation {
            ranges: vec![(0, 14, sheetcore::sync::MAX_ROWS - 1, 14)],
            kind: sheetcore::dv::DvKind::List,
            f1: r#""普通常规,普通常规1""#.into(),
            ..Default::default()
        });
        let decode_utf16 = |bytes: Vec<u8>| {
            let words: Vec<_> = bytes
                .chunks_exact(2)
                .map(|b| u16::from_le_bytes([b[0], b[1]]))
                .collect();
            String::from_utf16(&words).unwrap()
        };

        let full_col = Arc::new(Range::new(&wb, 0, (0, 14, sheetcore::sync::MAX_ROWS - 1, 14)));
        assert_eq!(full_col.text(), "");
        let sel_col = Selection {
            range: full_col.clone(),
            xml: 100,
            html: 101,
            pending: vec![100, 13],
        };
        assert_eq!(decode_utf16(sel_col.bytes(13)), "\n\0");
        assert!(full_col.cells.get().is_none());

        let large_blank = Arc::new(Range::new(&wb, 0, (11, 14, 5_000, 14)));
        assert_eq!(large_blank.text(), "");
        let sel_blank = Selection {
            range: large_blank.clone(),
            xml: 100,
            html: 101,
            pending: vec![100, 101, 13],
        };
        assert_eq!(decode_utf16(sel_blank.bytes(13)), "\n\0");
        assert!(large_blank.cells.get().is_none());
    }

    #[test]
    fn full_column_with_col_styles_does_not_expand_million_rows_and_propagates_styles() {
        let _env = crate::test_env::TestEnv::new("full-col-style-no-expand");
        let ctx = eframe::egui::Context::default();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        let col_style = app.wb.styles.intern(sheetcore::style::CellStyle {
            bold: true,
            fill: Some([220, 240, 255]),
            ..Default::default()
        });
        app.wb.sheets[0].col_styles.insert(0, col_style);
        app.wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Text("Header".into()),
                formula: None,
            },
        );
        app.wb.sheets[0].set(
            5,
            0,
            Cell {
                value: Value::Number(42.0),
                formula: None,
            },
        );

        let full_col = Range::new(&app.wb, 0, (0, 0, sheetcore::sync::MAX_ROWS - 1, 0));
        let entries = full_col
            .sparse_entries_with_limit(None)
            .expect("full-column sparse entries must succeed without expanding 1M rows");
        assert_eq!(
            entries.len(),
            2,
            "col_styles must not expand full column into 1,048,576 cell entries"
        );
        assert_eq!(full_col.col_styles(), vec![(0, col_style)]);
        assert!(full_col.cells.get().is_none());

        // End-to-end full-column copy -> paste onto col C propagates col_styles + cells & Undo/Redo.
        app.sel = (0, 0);
        app.sel_end = (sheetcore::sync::MAX_ROWS - 1, 0);
        app.clip_copy(false, &ctx);
        let range = app
            .clipboard
            .clip
            .as_ref()
            .and_then(|c| c.deferred.clone())
            .expect("full-column copy should produce deferred Range");
        app.sel = (0, 2);
        app.sel_end = (0, 2);
        app.clip_paste(false, None);

        assert!(range.cells.get().is_none(), "full-column paste must not materialize 1M dense matrix");
        assert_eq!(app.wb.sheets[0].value(0, 2), Value::Text("Header".into()));
        assert_eq!(app.wb.sheets[0].value(5, 2), Value::Number(42.0));
        let dst_col_style = app.wb.sheets[0].col_styles.get(&2).copied().unwrap_or(0);
        assert_ne!(dst_col_style, 0, "target column must receive propagated column style");
        assert_eq!(app.wb.styles.get(dst_col_style), app.wb.styles.get(col_style));

        app.do_undo(false);
        assert_eq!(app.wb.sheets[0].col_styles.get(&2).copied().unwrap_or(0), 0);
        assert!(app.wb.sheets[0].get(0, 2).is_none());
        app.do_undo(true);
        assert_eq!(
            app.wb.styles.get(app.wb.sheets[0].col_styles.get(&2).copied().unwrap_or(0)),
            app.wb.styles.get(col_style)
        );
        assert_eq!(app.wb.sheets[0].value(5, 2), Value::Number(42.0));
    }

    #[test]
    fn full_column_with_col_styles_nonzero_source_col_pastes_without_underflow() {
        let _env = crate::test_env::TestEnv::new("full-col-style-col-b-to-d");
        let ctx = eframe::egui::Context::default();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        let col_style = app.wb.styles.intern(sheetcore::style::CellStyle {
            bold: true,
            fill: Some([255, 240, 200]),
            ..Default::default()
        });
        // Styled full column B (sc1 = 1 > 0) -> paste onto column D (dest = 3).
        app.wb.sheets[0].col_styles.insert(1, col_style);
        app.wb.sheets[0].set(
            0,
            1,
            Cell {
                value: Value::Text("ColB".into()),
                formula: None,
            },
        );
        app.wb.sheets[0].set(
            12,
            1,
            Cell {
                value: Value::Number(123.0),
                formula: None,
            },
        );

        app.sel = (0, 1);
        app.sel_end = (sheetcore::sync::MAX_ROWS - 1, 1);
        app.clip_copy(false, &ctx);
        let range = app
            .clipboard
            .clip
            .as_ref()
            .and_then(|c| c.deferred.clone())
            .expect("full-column B copy should produce deferred Range");
        assert_eq!(range.col_styles(), vec![(0, col_style)]);

        app.sel = (0, 3);
        app.sel_end = (0, 3);
        app.clip_paste(false, None);

        assert!(range.cells.get().is_none());
        assert_eq!(app.wb.sheets[0].value(0, 3), Value::Text("ColB".into()));
        assert_eq!(app.wb.sheets[0].value(12, 3), Value::Number(123.0));
        let dst_sid = app.wb.sheets[0].col_styles.get(&3).copied().unwrap_or(0);
        assert_ne!(dst_sid, 0, "Col D must receive Col B's column style");
        assert_eq!(app.wb.styles.get(dst_sid), app.wb.styles.get(col_style));

        app.do_undo(false);
        assert_eq!(app.wb.sheets[0].col_styles.get(&3).copied().unwrap_or(0), 0);
        assert!(app.wb.sheets[0].get(0, 3).is_none());
        app.do_undo(true);
        assert_eq!(
            app.wb.styles.get(app.wb.sheets[0].col_styles.get(&3).copied().unwrap_or(0)),
            app.wb.styles.get(col_style)
        );
        assert_eq!(app.wb.sheets[0].value(12, 3), Value::Number(123.0));
    }

    #[test]
    fn delayed_range_crops_snapshot_dropping_uncopied_cells_and_hidden_rows() {
        let mut wb = Workbook::new_blank();
        let accent = wb.styles.intern(sheetcore::style::CellStyle {
            bold: true,
            ..Default::default()
        });
        let sh = &mut wb.sheets[0];
        // Inside A1:B5 (copied rect)
        sh.set(0, 0, Cell { value: Value::Text("keep-r0".into()), formula: None });
        sh.set_style(0, 0, accent);
        sh.set(2, 0, Cell { value: Value::Text("hidden-r2".into()), formula: None });
        sh.set(4, 1, Cell { value: Value::Number(99.0), formula: None });
        sh.merges.push((0, 0, 0, 1));
        sh.hyperlinks.insert(
            (0, 0),
            sheetcore::hyperlinks::Hyperlink {
                target: "https://example.com".into(),
                external: true,
                ..Default::default()
            },
        );

        // Distant uncopied payload that must NOT be retained by the cropped clipboard snapshot.
        for r in 100_000..100_500u32 {
            sh.set(r, 20, Cell { value: Value::Number(r as f64), formula: None });
            sh.set_style(r, 20, accent);
        }
        sh.merges.push((100_000, 20, 100_001, 21));
        sh.hyperlinks.insert(
            (100_000, 20),
            sheetcore::hyperlinks::Hyperlink {
                target: "https://distant.example".into(),
                external: true,
                ..Default::default()
            },
        );

        let range = Range::new(&wb, 0, (0, 0, 4, 1));
        let snap = range.book().sheet(0);
        assert_eq!(snap.len(), 3, "cropped snapshot must retain only the 3 cells inside A1:B5");
        assert!(snap.get(100_000, 20).is_none(), "distant uncopied cells must be dropped");
        assert_eq!(snap.style_of(100_000, 20), 0, "distant styles must be dropped");
        assert_eq!(snap.merges, vec![(0, 0, 0, 1)], "distant merges must be dropped");
        assert!(snap.hyperlinks.contains_key(&(0, 0)));
        assert!(!snap.hyperlinks.contains_key(&(100_000, 20)));
        assert!(range.matches_cut_source(&wb.sheets[0]));

        // Mutating an uncopied distant cell must not invalidate cut-source match, while mutating inside rect does.
        wb.sheets[0].set(100_000, 20, Cell { value: Value::Number(1.0), formula: None });
        assert!(range.matches_cut_source(&wb.sheets[0]));
        wb.sheets[0].set(0, 0, Cell { value: Value::Text("changed".into()), formula: None });
        assert!(!range.matches_cut_source(&wb.sheets[0]));

        // Filtered Range must also drop hidden rows inside the rect.
        let filtered = Range::new_filtered(&wb, 0, (0, 0, 4, 1), vec![0, 4]);
        let fsnap = filtered.book().sheet(0);
        assert_eq!(fsnap.len(), 2, "filtered snapshot must retain only visible rows 0 and 4");
        assert!(fsnap.get(2, 0).is_none(), "hidden row 2 must not be retained in filtered snapshot");
        assert_eq!(fsnap.value(4, 1), Value::Number(99.0));
    }
}
