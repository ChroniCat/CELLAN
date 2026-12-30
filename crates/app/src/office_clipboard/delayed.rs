//! A message-only window owns the delayed formats independently of the grid's event loop.
#[cfg(any(windows, test))]
use super::cf_html;
#[cfg(windows)]
use super::{alloc_global, wide};
#[cfg(windows)]
use std::cell::RefCell;
#[cfg(windows)]
use std::ptr::null_mut;
use std::sync::{Arc, Mutex, OnceLock};
#[cfg(windows)]
use std::sync::atomic::{AtomicU8, Ordering};
#[cfg(windows)]
use std::thread::JoinHandle;
use std::time::Duration;
#[cfg(any(windows, test))]
use std::time::Instant;
#[cfg(windows)]
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, WPARAM},
    System::{DataExchange::*, LibraryLoader::GetModuleHandleW},
    UI::WindowsAndMessaging::*,
};

type Matrix = Vec<Vec<(sheetcore::Cell, u16)>>;

pub fn is_full_columns((first_row, _, last_row, _): (u32, u32, u32, u32)) -> bool {
    first_row == 0 && last_row == sheetcore::sync::MAX_ROWS - 1
}

/// Total wall-clock budget for persisting delayed clipboard formats after GUI exit
/// (well below `update.rs`'s 5,000 ms `WaitForSingleObject` restart timeout).
pub(crate) const EXIT_PERSIST_BUDGET: Duration = Duration::from_millis(1_200);
/// Maximum time to retry `OpenClipboard` on GUI exit when another process holds the clipboard lock.
#[cfg(any(windows, test))]
const EXIT_OPEN_RETRY_BUDGET: Duration = Duration::from_millis(450);
#[cfg(windows)]
const EXIT_RETRY_INTERVAL_MS: u32 = 30;
/// Skip heavy XMLSS/TSV serialization on GUI exit when the copied range exceeds these bounds.
pub(crate) const MAX_EXIT_PERSIST_OCCUPIED_CELLS: usize = 50_000;
const MAX_EXIT_PERSIST_TEXT_AREA: u64 = 100_000;

/// Lightweight source-workbook metadata captured at copy time so cross-workbook pastes
/// and delayed XMLSS exports can qualify local sheet references and remap existing external
/// workbook links without pinning uncopied sheets or slabs.
#[derive(Clone, Debug, Default)]
pub struct CrossBookSourceMeta {
    pub path: Option<std::path::PathBuf>,
    pub draft_title: Option<String>,
    pub title: String,
    pub sheets: Vec<String>,
    pub defined_names: Vec<(String, Option<usize>, String)>,
    pub links: Vec<sheetcore::xlinks::ExternalBook>,
    pub link_tab_uids: Vec<(usize, u64)>,
    pub link_resolved: Vec<(usize, std::path::PathBuf)>,
}

struct RawSnapshot {
    source: sheetcore::Sheet,
    styles: sheetcore::style::StyleTable,
    date_system: sheetcore::model::DateSystem,
}

pub struct Range {
    raw: Mutex<Option<RawSnapshot>>,
    book: OnceLock<sheetcore::Workbook>,
    rect: (u32, u32, u32, u32),
    visible_rows: Option<Vec<u32>>,
    source_has_formulas: bool,
    source_meta: CrossBookSourceMeta,
    cell_images: sheetcore::cell_images::Assets,
    cells: OnceLock<Matrix>,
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
    mut snap: sheetcore::Sheet,
    rect: (u32, u32, u32, u32),
    visible_rows: Option<&[u32]>,
) -> sheetcore::Sheet {
    if visible_rows.is_none() && rect_covers_sheet(&snap, rect) {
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
    if !snap.col_styles.is_empty() {
        snap.col_styles = snap
            .col_styles
            .iter()
            .filter(|&(&col, _)| col >= c1 && col <= c2)
            .map(|(&col, &sid)| (col, sid))
            .collect();
    }
    if !snap.row_styles.is_empty() {
        snap.row_styles = snap
            .row_styles
            .iter()
            .filter(|&(&row, _)| row_in_scope(row))
            .map(|(&row, &sid)| (row, sid))
            .collect();
    }
    if !snap.merges.is_empty() {
        let mut merges = sheetcore::merges::Merges::default();
        for &m @ (a, b, c, d) in &snap.merges {
            if a <= r2 && b <= c2 && c >= r1 && d >= c1 {
                merges.push(m);
            }
        }
        snap.merges = merges;
    }
    if !snap.rich.is_empty() {
        snap.rich = snap
            .rich
            .iter()
            .filter(|&(&(r, c), _)| row_in_scope(r) && c >= c1 && c <= c2)
            .map(|(&pos, runs)| (pos, runs.clone()))
            .collect();
    }
    if !snap.hyperlinks.is_empty() {
        snap.hyperlinks = snap
            .hyperlinks
            .iter()
            .filter(|&(&pos, link)| {
                let (a, b, c, d) = link.rect(pos);
                a <= r2 && b <= c2 && c >= r1 && d >= c1
            })
            .map(|(&pos, link)| (pos, link.clone()))
            .collect();
    }
    snap
}

impl Range {
    pub fn new(wb: &sheetcore::Workbook, si: usize, rect: (u32, u32, u32, u32)) -> Self {
        Self::new_with_rows_and_cols(wb, si, rect, None, None)
    }

    pub fn new_filtered(
        wb: &sheetcore::Workbook,
        si: usize,
        rect: (u32, u32, u32, u32),
        visible_rows: Vec<u32>,
    ) -> Self {
        Self::new_with_rows_and_cols(wb, si, rect, Some(visible_rows), None)
    }

    pub fn new_filtered_with_cols(
        wb: &sheetcore::Workbook,
        si: usize,
        rect: (u32, u32, u32, u32),
        visible_rows: Vec<u32>,
        visible_cols: Option<&[u32]>,
    ) -> Self {
        Self::new_with_rows_and_cols(wb, si, rect, Some(visible_rows), visible_cols)
    }

    fn new_with_rows_and_cols(
        wb: &sheetcore::Workbook,
        si: usize,
        rect: (u32, u32, u32, u32),
        visible_rows: Option<Vec<u32>>,
        visible_cols: Option<&[u32]>,
    ) -> Self {
        let source = wb.sheet(si);
        let source_has_formulas = source.has_formulas();
        let cell_images = sheetcore::cell_images::collect_range_assets(
            wb,
            si,
            rect,
            visible_rows.as_deref(),
            visible_cols,
        );
        let source_meta = CrossBookSourceMeta {
            path: wb.path.clone(),
            draft_title: wb.draft_title.clone(),
            title: wb.title(),
            sheets: wb.sheets.iter().map(|s| s.name.clone()).collect(),
            defined_names: wb.names.clone(),
            links: wb.links.clone(),
            link_tab_uids: Vec::new(),
            link_resolved: Vec::new(),
        };
        let raw = RawSnapshot {
            source: source.clipboard_snapshot(),
            styles: wb.styles.clone(),
            date_system: wb.date_system,
        };
        Self {
            raw: Mutex::new(Some(raw)),
            book: OnceLock::new(),
            rect,
            visible_rows,
            source_has_formulas,
            source_meta,
            cell_images,
            cells: Default::default(),
        }
    }

    pub fn cell_images(&self) -> &sheetcore::cell_images::Assets {
        &self.cell_images
    }

    /// Attach open-tab / resolved-path bindings for the source workbook's existing external links.
    pub fn with_link_bindings(
        mut self,
        tab_uids: Vec<(usize, u64)>,
        resolved: Vec<(usize, std::path::PathBuf)>,
    ) -> Self {
        self.source_meta.link_tab_uids = tab_uids;
        self.source_meta.link_resolved = resolved;
        self
    }

    pub fn source_meta(&self) -> &CrossBookSourceMeta {
        &self.source_meta
    }

    pub fn is_filtered(&self) -> bool {
        self.visible_rows.is_some()
    }

    pub fn visible_rows(&self) -> Option<&[u32]> {
        self.visible_rows.as_deref()
    }

    /// Returns whether the raw CoW snapshot has already been cropped to `self.rect`.
    pub fn is_cropped(&self) -> bool {
        self.book.get().is_some()
    }

    /// Crop the raw CoW snapshot to `self.rect` if not already cropped, dropping exterior pages.
    pub fn ensure_cropped(&self) {
        let _ = self.book();
    }

    pub fn book(&self) -> &sheetcore::Workbook {
        self.book.get_or_init(|| {
            let raw = self
                .raw
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
                .expect("clipboard snapshot must only be cropped once");
            let mut book = sheetcore::Workbook::new_blank();
            book.sheets[0] =
                cropped_clipboard_sheet(raw.source, self.rect, self.visible_rows.as_deref());
            book.styles = raw.styles;
            book.date_system = raw.date_system;
            book.path = self.source_meta.path.clone();
            book.draft_title = self.source_meta.draft_title.clone();
            book.links = self.source_meta.links.clone();
            book.cell_images = self.cell_images.clone();
            book.cell_image_catalog = self.cell_images.keys().cloned().collect();
            book
        })
    }

    pub fn dimensions(&self) -> (u32, u32) {
        let (r1, c1, r2, c2) = self.rect;
        let rows = match &self.visible_rows {
            Some(v) => v.len() as u32,
            None => r2 - r1 + 1,
        };
        (rows, c2 - c1 + 1)
    }

    /// O(1) eligibility check for offering `"HTML Format"` on the delayed clipboard.
    /// Oversized selections and unfiltered full columns omit HTML so Win+V / RDP / exit
    /// persistence never trigger a dense multi-hundred-MB HTML expansion or 500k formula scan.
    pub fn allows_html(&self) -> bool {
        if !self.is_filtered() && is_full_columns(self.rect) {
            return false;
        }
        let (rows, cols) = self.dimensions();
        u64::from(rows).saturating_mul(u64::from(cols))
            <= super::MAX_CLIPBOARD_HTML_EXPORT_CELLS as u64
    }

    /// Check whether any copied cell in scope carries a formula, short-circuiting in O(1)
    /// when the source sheet has no formulas, and scanning the uncropped CoW snapshot without
    /// forcing `cropped_clipboard_sheet` on the critical Ctrl+C handshake path.
    pub fn has_formula_in_scope(&self) -> bool {
        if !self.source_has_formulas {
            return false;
        }
        let scan = |sh: &sheetcore::Sheet, styles: &sheetcore::style::StyleTable| -> bool {
            match &self.visible_rows {
                Some(rows) => {
                    let vis: std::collections::HashSet<u32> = rows.iter().copied().collect();
                    sh.iter_rect_views(self.rect).any(|(k, view)| {
                        view.formula().is_some()
                            && vis.contains(&k.row)
                            && !sh.is_formula_hidden(styles, k.row, k.col)
                    })
                }
                None => sh.iter_rect_views(self.rect).any(|(k, view)| {
                    view.formula().is_some() && !sh.is_formula_hidden(styles, k.row, k.col)
                }),
            }
        };
        if let Some(book) = self.book.get() {
            return scan(book.sheet(0), &book.styles);
        }
        let guard = self.raw.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(raw) = guard.as_ref() {
            return scan(&raw.source, &raw.styles);
        }
        drop(guard);
        let book = self.book();
        scan(book.sheet(0), &book.styles)
    }

    fn exceeds_exit_persist_cap(&self) -> bool {
        if let Some(book) = self.book.get() {
            let sh = book.sheet(0);
            return sh.len() > MAX_EXIT_PERSIST_OCCUPIED_CELLS
                || sh.styles.len() > MAX_EXIT_PERSIST_OCCUPIED_CELLS;
        }
        let (rows, cols) = self.dimensions();
        let rect_area = u64::from(rows).saturating_mul(u64::from(cols));
        if rect_area <= MAX_EXIT_PERSIST_OCCUPIED_CELLS as u64 {
            return false;
        }
        let guard = self.raw.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(raw) = guard.as_ref() {
            if raw.source.len() <= MAX_EXIT_PERSIST_OCCUPIED_CELLS
                && raw.source.styles.len() <= MAX_EXIT_PERSIST_OCCUPIED_CELLS
            {
                return false;
            }
            let cells_over = raw
                .source
                .iter_rect_views(self.rect)
                .take(MAX_EXIT_PERSIST_OCCUPIED_CELLS + 1)
                .count()
                > MAX_EXIT_PERSIST_OCCUPIED_CELLS;
            if cells_over {
                return true;
            }
            let styles_over = raw
                .source
                .styles
                .iter_rect(self.rect)
                .take(MAX_EXIT_PERSIST_OCCUPIED_CELLS + 1)
                .count()
                > MAX_EXIT_PERSIST_OCCUPIED_CELLS;
            return styles_over;
        }
        drop(guard);
        let sh = self.book().sheet(0);
        sh.len() > MAX_EXIT_PERSIST_OCCUPIED_CELLS
            || sh.styles.len() > MAX_EXIT_PERSIST_OCCUPIED_CELLS
    }

    fn trimmed_text_area(&self) -> u64 {
        let (r1, c1, r2, c2) = self.rect;
        let area = match &self.visible_rows {
            Some(rows) => (rows.len() as u64).saturating_mul(u64::from(c2 - c1 + 1)),
            None => u64::from(r2 - r1 + 1).saturating_mul(u64::from(c2 - c1 + 1)),
        };
        if area <= 4_096 && r2 < 1_000_000 && c2 < 16_000 {
            return area;
        }
        let sh = self.book().sheet(0);
        let Some((_, _, ur2, uc2)) = sh.used_bounds() else {
            return 0;
        };
        let er = r2.min(ur2);
        let ec = c2.min(uc2);
        if er < r1 || ec < c1 {
            return 0;
        }
        let eff_r2 = if self.visible_rows.is_none() && (er - r1) >= 256 && (ec - c1) <= 64 {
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
            match tight_r {
                Some(tr) => tr,
                None => return 0,
            }
        } else {
            er
        };
        let eff_rows = match &self.visible_rows {
            Some(rows) => rows
                .iter()
                .rposition(|&r| r <= eff_r2)
                .map_or(0u64, |idx| (idx + 1) as u64),
            None => u64::from(eff_r2 - r1 + 1),
        };
        eff_rows.saturating_mul(u64::from(ec - c1 + 1))
    }

    pub(crate) fn should_persist_format_on_exit(&self, format: u32, xml: u32, html: u32) -> bool {
        if self.exceeds_exit_persist_cap() {
            return false;
        }
        if format == html {
            return self.allows_html();
        }
        if format == xml {
            return true;
        }
        // CF_UNICODETEXT
        self.trimmed_text_area() <= MAX_EXIT_PERSIST_TEXT_AREA
    }

    pub fn xmlss(&self) -> Option<String> {
        let book = self.book();
        if let Some(rows) = &self.visible_rows {
            Some(super::selection_xmlss_filtered(book, 0, self.rect, rows))
        } else if is_full_columns(self.rect) {
            super::sparse_column_xmlss(book, 0, self.rect)
        } else {
            Some(super::selection_xmlss(book, 0, self.rect))
        }
    }

    pub fn html(&self) -> String {
        crate::SheetApp::clipboard_html_filtered(
            self.book(),
            0,
            self.rect,
            self.visible_rows.as_deref(),
        )
    }

    pub fn matches_cut_source(&self, live: &sheetcore::model::Sheet) -> bool {
        use std::collections::HashSet;
        let source = self.book().sheet(0);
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
        let sh = self.book().sheet(0);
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
        let sh = self.book().sheet(0);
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

        let book = self.book();
        let sh = book.sheet(0);
        let mut out = Vec::with_capacity(coords.len());
        for (rel_r, rel_c, src_r) in coords {
            let src_c = c1 + rel_c;
            let mut cell = sh.get(src_r, src_c).map(|c| c.into_owned());
            if let Some(ref mut c) = cell
                && book.is_formula_hidden(0, src_r, src_c)
            {
                c.formula = None;
            }
            let style = sh.style_of(src_r, src_c);
            if cell.as_ref().is_some_and(|c| !c.is_blank())
                || style != 0
                || sh.explicit_style_of(src_r, src_c).is_some()
            {
                out.push((rel_r, rel_c, src_r, cell, style));
            }
        }
        Ok(out)
    }

    /// 稀疏提取剪切源需要清空的非空或显式样式坐标 `(src_row, src_col)`。
    pub fn sparse_cut_source_keys(&self) -> Result<Vec<(u32, u32)>, &'static str> {
        use std::collections::{BTreeSet, HashSet};
        let (r1, _, r2, _) = self.rect;
        let sh = self.book().sheet(0);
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
            let book = self.book();
            let sh = book.sheet(0);
            let build_row = |r: u32| -> Vec<(sheetcore::Cell, u16)> {
                (c1..=c2)
                    .map(|c| {
                        let mut cell = sh.get(r, c).map(|cell| cell.into_owned()).unwrap_or_default();
                        if book.is_formula_hidden(0, r, c) {
                            cell.formula = None;
                        }
                        (cell, sh.style_of(r, c))
                    })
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
        let book = self.book();
        let sh = book.sheet(0);
        let area = match &self.visible_rows {
            Some(rows) => (rows.len() as u64).saturating_mul(u64::from(c2 - c1 + 1)),
            None => u64::from(r2 - r1 + 1).saturating_mul(u64::from(c2 - c1 + 1)),
        };
        let trim_empty = r2 >= 1_000_000 || c2 >= 16_000 || area > 4_096;
        let (eff_r2, eff_c2) = if trim_empty {
            let Some((_, _, ur2, uc2)) = sh.used_bounds() else {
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
                    let style = book.styles.get(sh.style_of(r, c));
                    let val = cell.value();
                    text.push_str(&sheetcore::style::format_value_in(
                        book.date_system,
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
    /// while avoiding huge TSV renders. Whole columns keep their 200,000 cell limit. Any other
    /// selection is what the user marked, so its text is only given up when it is far too large
    /// to render: programs that read no XML Spreadsheet would otherwise paste a blank line.
    fn clipboard_text(&self) -> String {
        const MAX_FULL_COLUMN_TEXT_AREA: u64 = 200_000;
        const MAX_TEXT_AREA: u64 = 5_000_000;
        let limit = if !self.is_filtered() && is_full_columns(self.rect) {
            MAX_FULL_COLUMN_TEXT_AREA
        } else {
            MAX_TEXT_AREA
        };
        if self.trimmed_text_area() > limit {
            return "\n".into();
        }
        let text = self.text();
        if text.is_empty() {
            "\n".into()
        } else {
            text
        }
    }
}

#[cfg(any(windows, test))]
struct Selection {
    range: std::sync::Arc<Range>,
    xml: u32,
    html: u32,
    #[cfg_attr(not(windows), allow(dead_code))]
    pending: Vec<u32>,
}

#[cfg(any(windows, test))]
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
            let html = self.range.html();
            if html.is_empty() {
                Vec::new()
            } else {
                cf_html(&html)
            }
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

    #[cfg(windows)]
    fn render(&mut self, format: u32) {
        let Some(i) = self.pending.iter().position(|f| *f == format) else {
            return;
        };
        let bytes = self.bytes(format);
        if bytes.is_empty() {
            // Format was skipped/capped or unrenderable; drop it from pending so exit
            // persistence never retries it in an infinite timer loop.
            self.pending.swap_remove(i);
            return;
        }
        let mem = alloc_global(&bytes);
        if !mem.is_null() {
            unsafe {
                if SetClipboardData(format, mem).is_null() {
                    super::GlobalFree(mem);
                } else {
                    // Win32 increments GetClipboardSequenceNumber() on delayed SetClipboardData;
                    // refresh LAST_INTERNAL_CLIP_SEQ immediately so is_external_clipboard() stays false.
                    super::record_internal_clipboard_seq();
                    self.pending.swap_remove(i);
                }
            }
        }
    }

    #[cfg(windows)]
    fn render_for_exit(&mut self, format: u32, deadline: Instant) {
        let Some(i) = self.pending.iter().position(|f| *f == format) else {
            return;
        };
        if Instant::now() >= deadline
            || !self
                .range
                .should_persist_format_on_exit(format, self.xml, self.html)
        {
            self.pending.swap_remove(i);
            return;
        }
        self.render(format);
    }
}

#[cfg(windows)]
thread_local! { static SELECTION: RefCell<Option<Selection>> = const { RefCell::new(None) }; }

// The owner thread can be asked to retire after egui publishes a replacement,
// or to persist pending formats after the application window has gone away.
#[cfg(any(windows, test))]
#[cfg_attr(not(windows), allow(dead_code))]
const PUBLISHED: u8 = 0;
#[cfg(any(windows, test))]
const AFTER_REPLACEMENT: u8 = 1;
#[cfg(any(windows, test))]
const FINISH: u8 = 2;

#[cfg(any(windows, test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LoopExitAction {
    Continue,
    StartTimer,
    Destroy { kill_timer: bool },
}

#[cfg(any(windows, test))]
#[derive(Default)]
struct DelayedLoopState {
    finish_started: Option<Instant>,
    timer_active: bool,
    destroyed: bool,
}

#[cfg(any(windows, test))]
impl DelayedLoopState {
    #[allow(clippy::too_many_arguments)]
    fn step(
        &mut self,
        mode: u8,
        now: Instant,
        budget: Duration,
        open_retry_budget: Duration,
        owns_clipboard: impl FnOnce() -> bool,
        persist_with_deadline: impl FnOnce(Instant) -> bool,
        start_timer: impl FnOnce() -> bool,
        now_after_persist: impl FnOnce() -> Instant,
    ) -> LoopExitAction {
        if self.destroyed {
            return LoopExitAction::Continue;
        }
        match mode {
            AFTER_REPLACEMENT if !owns_clipboard() => {
                let kill_timer = std::mem::replace(&mut self.timer_active, false);
                self.destroyed = true;
                LoopExitAction::Destroy { kill_timer }
            }
            FINISH => {
                let start = *self.finish_started.get_or_insert(now);
                let total_deadline = start + budget;
                let open_deadline = start + budget.min(open_retry_budget);
                if now >= total_deadline
                    || persist_with_deadline(total_deadline)
                    || now_after_persist() >= open_deadline
                {
                    let kill_timer = std::mem::replace(&mut self.timer_active, false);
                    self.destroyed = true;
                    LoopExitAction::Destroy { kill_timer }
                } else if !self.timer_active {
                    if start_timer() {
                        self.timer_active = true;
                        LoopExitAction::StartTimer
                    } else {
                        // Without a retry timer `GetMessageW` would block forever and overrun
                        // self-update's restart wait window; tear down immediately.
                        self.destroyed = true;
                        LoopExitAction::Destroy { kill_timer: false }
                    }
                } else {
                    LoopExitAction::Continue
                }
            }
            _ => LoopExitAction::Continue,
        }
    }
}

#[cfg(windows)]
unsafe fn persist_formats_with_deadline(hwnd: HWND, deadline: Instant) -> bool {
    unsafe {
        if GetClipboardOwner() != hwnd {
            return true;
        }
        if OpenClipboard(hwnd) == 0 {
            return false;
        }
        let _close_guard = super::ClipboardOpenGuard;
        let _ = GetClipboardOwner() != hwnd
            || SELECTION.with_borrow_mut(|state| {
                state.as_mut().is_none_or(|s| {
                    for format in s.pending.clone() {
                        if Instant::now() >= deadline {
                            s.pending.clear();
                            break;
                        }
                        s.render_for_exit(format, deadline);
                    }
                    s.pending.clear();
                    true
                })
            });
        true
    }
}

#[cfg(windows)]
unsafe extern "system" fn messages(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_RENDERFORMAT | WM_RENDERALLFORMATS | WM_DESTROYCLIPBOARD => {
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
                match msg {
                    WM_RENDERFORMAT => SELECTION.with_borrow_mut(|data| {
                        if let Some(s) = data {
                            s.render(wp as u32);
                        }
                    }),
                    WM_RENDERALLFORMATS => {
                        let _ = persist_formats_with_deadline(
                            hwnd,
                            Instant::now() + EXIT_PERSIST_BUDGET,
                        );
                    }
                    WM_DESTROYCLIPBOARD => {
                        SELECTION.with_borrow_mut(|s| *s = None);
                        PostMessageW(hwnd, WM_NULL, 0, 0);
                    }
                    _ => unreachable!(),
                }
            }));
            if res.is_err() {
                // Never allow a panic to unwind across `extern "system"`. Clear SELECTION so
                // subsequent clipboard callbacks remain inert.
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    SELECTION.with_borrow_mut(|s| *s = None);
                }));
            }
            0
        }
        WM_DESTROY => {
            unsafe {
                PostQuitMessage(0);
            }
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

#[cfg(windows)]
struct Worker {
    window: usize,
    request: Arc<AtomicU8>,
    deadline: Arc<std::sync::OnceLock<Instant>>,
    thread: JoinHandle<()>,
}

#[cfg(windows)]
impl Worker {
    fn request(&self, mode: u8) {
        self.request.store(mode, Ordering::Release);
        // WM_NULL is harmless even if a completed worker's HWND has been reused.
        unsafe {
            PostMessageW(self.window as HWND, WM_NULL, 0, 0);
        }
    }
}

#[cfg(windows)]
static RETIRING: Mutex<Vec<Worker>> = Mutex::new(Vec::new());

/// Called after run_native returns and has destroyed the GUI and dropped its
/// document locks. Persist bounded formats within a strict exit budget so
/// process shutdown and self-update restarts never hang on giant selections
/// or locked clipboards.
pub fn finish_after_gui_exit() {
    finish_after_gui_exit_with_budget(EXIT_PERSIST_BUDGET);
}

#[cfg(windows)]
pub(crate) fn finish_after_gui_exit_with_budget(budget: Duration) {
    let retiring = std::mem::take(&mut *RETIRING.lock().unwrap_or_else(|e| e.into_inner()));
    finish_retiring_workers(retiring, budget);
}

#[cfg(windows)]
fn finish_retiring_workers(retiring: Vec<Worker>, budget: Duration) {
    let deadline = Instant::now() + budget.min(Duration::from_millis(u32::MAX.into()));
    for worker in &retiring {
        let _ = worker.deadline.set(deadline);
        worker.request(FINISH);
    }
    // The worker may still be cropping, rendering or dispatching a window
    // message and cannot process FINISH yet. Its resources remain thread-owned.
    for worker in retiring {
        while !worker.thread.is_finished() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            std::thread::sleep(left.min(Duration::from_millis(2)));
        }
        let _ = worker.thread.join();
    }
}

#[cfg(not(windows))]
pub(crate) fn finish_after_gui_exit_with_budget(_budget: Duration) {}

#[cfg(windows)]
pub struct Owner {
    window: usize,
    worker: Option<Worker>,
}

#[cfg(windows)]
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
        let deadline = Arc::new(std::sync::OnceLock::<Instant>::new());
        let worker_deadline = deadline.clone();
        let thread = crate::bg_gate::spawn_named("cellan-office-clipboard-delayed", move || unsafe {
            let allow_html = range.allows_html();
            // Skip scanning formulas entirely in O(1) when HTML will not be offered (full columns
            // or selections exceeding MAX_CLIPBOARD_HTML_EXPORT_CELLS) or when the sheet has no
            // formulas at all. Only bounded HTML-eligible ranges scan the raw CoW snapshot.
            let has_formula = allow_html && range.has_formula_in_scope();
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
            if xml == 0 || html == 0 {
                DestroyWindow(hwnd);
                return;
            }
            let ready = {
                let Some(_clip) = super::open_clipboard_with_retry(
                    hwnd,
                    super::CLIPBOARD_OPEN_ATTEMPTS,
                    super::CLIPBOARD_OPEN_DELAY,
                ) else {
                    DestroyWindow(hwnd);
                    return;
                };
                let pending = if !allow_html || has_formula {
                    // 整列、超大选区与含公式选区：省略 HTML（防 WPS 优先用 HTML 丢公式，且避免 50 万格
                    // 稠密 HTML 展开），保留 XMLSS 与 CF_UNICODETEXT
                    vec![xml, 13]
                } else {
                    vec![xml, html, 13]
                };
                let ok = EmptyClipboard() != 0
                    && pending.iter().all(|&f| {
                        SetClipboardData(f, null_mut());
                        IsClipboardFormatAvailable(f) != 0
                    });
                if ok {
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
                ok
            };
            if !ready || tx.send(hwnd as usize).is_err() {
                SELECTION.with_borrow_mut(|s| *s = None);
                DestroyWindow(hwnd);
                return;
            }
            // UI thread is already unblocked: drop exterior uncopied CoW pages off the UI thread
            // so closing a large workbook never pins uncopied cells in Win32 TLS.
            if mode.load(Ordering::Acquire) == PUBLISHED {
                SELECTION.with_borrow(|s| {
                    if let Some(sel) = s {
                        sel.range.ensure_cropped();
                    }
                });
            }
            let mut msg = MSG::default();
            let mut loop_state = DelayedLoopState::default();
            while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                DispatchMessageW(&msg);
                let mode_now = mode.load(Ordering::Acquire);
                let now = Instant::now();
                let budget = worker_deadline.get().map_or(EXIT_PERSIST_BUDGET, |end| {
                    end.saturating_duration_since(loop_state.finish_started.unwrap_or(now))
                });
                if let LoopExitAction::Destroy { kill_timer } = loop_state.step(
                    mode_now,
                    now,
                    budget,
                    EXIT_OPEN_RETRY_BUDGET,
                    || GetClipboardOwner() == hwnd,
                    |deadline| persist_formats_with_deadline(hwnd, deadline),
                    || SetTimer(hwnd, 1, EXIT_RETRY_INTERVAL_MS, None) != 0,
                    Instant::now,
                ) {
                    if kill_timer {
                        KillTimer(hwnd, 1);
                    }
                    SELECTION.with_borrow_mut(|s| *s = None);
                    DestroyWindow(hwnd);
                }
            }
            SELECTION.with_borrow_mut(|s| *s = None);
        });
        let window = rx.recv().ok()?;
        Some(Self {
            window,
            worker: Some(Worker {
                window,
                thread,
                request,
                deadline,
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

#[cfg(windows)]
impl Drop for Owner {
    fn drop(&mut self) {
        self.retire(FINISH);
    }
}

#[cfg(not(windows))]
pub struct Owner {
    seq: usize,
    #[cfg_attr(test, allow(dead_code))]
    stamp: Option<String>,
}

#[cfg(not(windows))]
impl Owner {
    pub fn is_current(&self) -> bool {
        #[cfg(test)]
        {
            crate::TEST_CLIP_GEN.with(|seq| seq.get() == self.seq)
        }
        #[cfg(not(test))]
        {
            if super::clipboard_sequence_number() as usize != self.seq {
                return false;
            }
            match &self.stamp {
                Some(expected) => super::read_non_win_clipboard_text()
                    .is_some_and(|actual| actual == *expected),
                None => true,
            }
        }
    }

    pub fn publish(range: std::sync::Arc<Range>) -> Option<Self> {
        #[cfg(test)]
        {
            let _ = range;
            crate::clear_test_clipboard();
            Some(Self {
                seq: crate::TEST_CLIP_GEN.with(|seq| seq.get()),
                stamp: None,
            })
        }
        #[cfg(not(test))]
        {
            Self::publish_non_win(range)
        }
    }

    #[cfg(not(test))]
    fn publish_non_win(range: std::sync::Arc<Range>) -> Option<Self> {
        let allow_html = range.allows_html();
        let persist_text = range.should_persist_format_on_exit(13, 100, 101);
        let (html, text) = if allow_html {
            (range.html(), range.clipboard_text())
        } else if persist_text {
            (String::new(), range.clipboard_text())
        } else {
            // 超大选区或百万行整列：不在 UI 线程同步展开文本，仅向系统剪贴板写入轻量占位符，
            // 同进程粘贴直接走 CoW `Range` 快照，外部程序改写剪贴板后占位符失配即可感知。
            (String::new(), "\n".to_string())
        };
        if !super::write_office_clipboard(&"", &html, &text) {
            return None;
        }
        let seq = super::clipboard_sequence_number() as usize;
        let crop_range = range.clone();
        crate::bg_gate::spawn_named("cellan-office-clipboard-delayed", move || {
            crop_range.ensure_cropped();
        });
        Some(Self {
            seq,
            stamp: Some(text),
        })
    }

    pub fn after_replacement(self) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use sheetcore::{Cell, Value, Workbook};

    /// A fresh process gets its own window station and therefore its own clipboard.
    /// Exercise the Win32 render messages without ever opening the desktop user's clipboard.
    #[cfg(windows)]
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
        // C2: WM_RENDERFORMAT increments GetClipboardSequenceNumber(); Selection::render must
        // refresh LAST_INTERNAL_CLIP_SEQ immediately so CELLAN does not classify itself as external.
        assert!(
            !super::super::is_external_clipboard(),
            "delayed WM_RENDERFORMAT must not make is_external_clipboard() report true"
        );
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
        assert!(html.ends_with('\0'), "CF_HTML bytes must end with trailing NUL");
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
    fn ribbon_variants_reject_oversized_copy_without_materializing_deferred_cells() {
        let _env = crate::test_env::TestEnv::new("variant-deferred-source-limit");
        crate::clear_test_clipboard();
        let ctx = eframe::egui::Context::default();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        app.wb.sheets[0].set(0, 0, Cell { value: Value::Number(7.0), formula: None });
        app.wb.sheets[0].set(1000, 199, Cell { value: Value::Number(21.0), formula: None });
        app.wb.sheets[0].set(0, 220, Cell { value: Value::Number(42.0), formula: None });
        app.sel = (0, 0);
        app.sel_end = (1000, 199);
        app.ribbon_action("Copy", &ctx);
        let range = app.clipboard.clip.as_ref().unwrap().deferred.clone().unwrap();
        assert_eq!(range.dimensions(), (1001, 200));
        assert!(range.cells.get().is_none());
        app.sel = (0, 220);
        app.sel_end = app.sel;
        let before = (app.doc_gen, app.wb.dirty, app.undo.depth(), app.sel, app.sel_end);
        for command in [
            "PasteValues", "PasteValuesNumFmt", "PasteValuesSourceFmt", "PasteFormulas",
            "PasteFormulasNumFmt", "PasteFormats", "PasteNoBorders", "PasteColWidths",
        ] {
            app.status.clear();
            let start = std::time::Instant::now();
            app.ribbon_action(command, &ctx);
            eprintln!(
                "{command} 1001x200 {:?} dense={} {}",
                start.elapsed(), range.cells.get().is_some(), app.status,
            );
            assert!(app.status.contains("20 万"), "{command}: {}", app.status);
            assert!(range.cells.get().is_none(), "{command} 不可展开超限源");
            let current = app.clipboard.clip.as_ref().unwrap().deferred.as_ref().unwrap();
            assert!(std::sync::Arc::ptr_eq(&range, current));
            assert_eq!((app.doc_gen, app.wb.dirty, app.undo.depth(), app.sel, app.sel_end), before);
            assert_eq!(app.wb.sheet(0).value(0, 220), Value::Number(42.0));
            assert_eq!(app.wb.sheet(0).value(1000, 199), Value::Number(21.0));
        }
    }

    #[test]
    fn paste_values_checks_destination_before_expanding_at_source_limit() {
        let _env = crate::test_env::TestEnv::new("variant-deferred-target-limit");
        crate::clear_test_clipboard();
        let ctx = eframe::egui::Context::default();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        app.wb.sheets[0].set(0, 0, Cell { value: Value::Number(7.0), formula: None });
        app.wb.sheets[0].set(1000, 199, Cell { value: Value::Number(21.0), formula: None });
        app.wb.sheets[0].hidden_rows.insert(1);
        app.sel = (0, 0);
        app.sel_end = (1000, 199);
        app.ribbon_action("Copy", &ctx);
        let range = app.clipboard.clip.as_ref().unwrap().deferred.clone().unwrap();
        assert_eq!(range.dimensions(), (1000, 200));
        let before = (app.doc_gen, app.wb.dirty, app.undo.depth());
        // 恰好 20 万格的可见源允许进入目标检查。分别由越界、平铺及多区总量拒绝。
        app.sel = (sheetcore::sync::MAX_ROWS - 1, 220);
        app.sel_end = app.sel;
        app.ribbon_action("PasteValues", &ctx);
        assert!(app.status.contains("行列上限"), "{}", app.status);
        assert!(range.cells.get().is_none());
        app.sel = (2000, 220);
        app.sel_end = (3999, 419);
        app.ribbon_action("PasteValues", &ctx);
        assert!(app.status.contains("20 万"), "{}", app.status);
        assert!(range.cells.get().is_none());
        app.doc.view.extra_sel = vec![(5000, 220, 5999, 419)];
        app.ribbon_action("PasteValues", &ctx);
        assert!(app.status.contains("50 万"), "{}", app.status);
        assert!(range.cells.get().is_none());
        assert_eq!((app.doc_gen, app.wb.dirty, app.undo.depth()), before);
        assert_eq!(app.wb.sheet(0).value(2000, 220), Value::Empty);
        assert_eq!(app.wb.sheet(0).value(5000, 220), Value::Empty);
    }

    #[test]
    fn paste_values_uses_filtered_source_shape_and_keeps_whole_columns_sparse() {
        let env = crate::test_env::TestEnv::new("variant-filtered-whole-column");
        crate::clear_test_clipboard();
        let ctx = eframe::egui::Context::default();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, Cell { value: Value::Number(7.0), formula: None });
        sh.set(1000, 199, Cell { value: Value::Number(21.0), formula: None });
        sh.hidden_rows.insert_range(1, 994);
        sh.set(2001, 220, Cell { value: Value::Number(42.0), formula: None });
        sh.hidden_rows.insert(2001);
        app.sel = (0, 0);
        app.sel_end = (1000, 199);
        app.ribbon_action("Copy", &ctx);
        let range = app.clipboard.clip.as_ref().unwrap().deferred.clone().unwrap();
        assert_eq!(range.dimensions(), (7, 200));
        assert!(range.cells.get().is_none());
        app.sel = (2000, 220);
        app.sel_end = app.sel;
        app.ribbon_action("PasteValues", &ctx);
        assert!(range.cells.get().is_some(), "{}", app.status);
        assert_eq!(app.wb.sheet(0).value(2000, 220), Value::Number(7.0));
        assert_eq!(app.wb.sheet(0).value(2001, 220), Value::Number(42.0));
        assert_eq!(app.wb.sheet(0).value(2007, 419), Value::Number(21.0));
        app.do_undo(false);
        assert_eq!(app.wb.sheet(0).value(2000, 220), Value::Empty);
        assert_eq!(app.wb.sheet(0).value(2001, 220), Value::Number(42.0));
        assert_eq!(app.wb.sheet(0).value(2007, 419), Value::Empty);
        app.do_undo(true);

        app.wb.sheets.push(sheetcore::Sheet::new("Column"));
        app.sheet_idx = 1;
        app.wb.sheets[1].set(5, 0, Cell { value: Value::Number(11.0), formula: None });
        app.sel = (0, 0);
        app.sel_end = (sheetcore::sync::MAX_ROWS - 1, 0);
        app.ribbon_action("Copy", &ctx);
        let column = app.clipboard.clip.as_ref().unwrap().deferred.clone().unwrap();
        app.sel = (0, 2);
        app.sel_end = app.sel;
        app.ribbon_action("PasteValues", &ctx);
        assert_eq!(app.wb.sheet(1).value(5, 2), Value::Number(11.0), "{}", app.status);
        assert!(column.cells.get().is_none());
        app.do_undo(false);
        assert_eq!(app.wb.sheet(1).value(5, 2), Value::Empty);
        app.do_undo(true);
        let file = env.path("values.xlsx");
        sheetcore::xlsx::save_atomic(&file, &app.wb).unwrap();
        let reopened = sheetcore::xlsx::load(&file).unwrap();
        assert_eq!(reopened.sheet(0).value(2001, 220), Value::Number(42.0));
        assert_eq!(reopened.sheet(0).value(2007, 419), Value::Number(21.0));
        assert_eq!(reopened.sheet(1).value(5, 2), Value::Number(11.0));
    }

    #[test]
    fn paste_values_prefers_compact_visible_columns_over_image_snapshot_bounds() {
        let _env = crate::test_env::TestEnv::new("variant-compact-columns");
        crate::clear_test_clipboard();
        let ctx = eframe::egui::Context::default();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        // 多区复制同时有两列紧凑矩阵和一份保留图片的快照。矩阵才是实际值来源。
        app.wb.cell_images.insert("ID_V".into(), sheetcore::cell_images::CellImage {
            data: std::sync::Arc::new(vec![0x89, b'P', b'N', b'G', 1, 1, 1, 1]),
            ext: "png".into(), alt: "source".into(), width: 8, height: 8,
        });
        app.wb.cell_image_catalog.insert("ID_V".into());
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, Cell { value: Value::Number(7.0), formula: None });
        sh.set(1, 0, Cell { value: Value::Empty, formula: Some(r#"=DISPIMG("ID_V",1)"#.into()) });
        sh.set(1000, 1, Cell { value: Value::Number(42.0), formula: None });
        sh.set(1000, 199, Cell { value: Value::Number(21.0), formula: None });
        sh.hidden_cols.insert_range(1, 198);
        app.sel = (0, 0);
        app.sel_end = (1000, 0);
        app.doc.view.extra_sel = vec![(0, 199, 1000, 199)];
        app.ribbon_action("Copy", &ctx);
        let clip = app.clipboard.clip.as_ref().unwrap();
        let range = clip.deferred.clone().unwrap();
        assert_eq!(range.dimensions(), (1001, 200));
        assert_eq!(clip.source_cols.as_deref(), Some(&[0, 199][..]));
        app.doc.view.extra_sel.clear();
        app.sel = (2000, 220);
        app.sel_end = app.sel;
        app.ribbon_action("PasteValues", &ctx);
        assert_eq!(app.wb.sheet(0).value(2000, 220), Value::Number(7.0), "{}", app.status);
        assert_eq!(app.wb.sheet(0).value(3000, 221), Value::Number(21.0));
        assert!(range.cells.get().is_none());
        app.do_undo(false);
        assert_eq!(app.wb.sheet(0).value(3000, 221), Value::Empty);
        assert_eq!(app.wb.sheet(0).value(1000, 1), Value::Number(42.0));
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
        assert_eq!(full_row_0.text(), "A1\n");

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

    #[test]
    fn perf_4a_large_delayed_range_skips_sync_crop_and_formula_scan_on_copy() {
        let mut wb = Workbook::new_blank();
        let sh = &mut wb.sheets[0];
        for r in 0..25_000u32 {
            sh.set(r, 0, Cell { value: Value::Number(r as f64), formula: None });
        }
        sh.set(
            10,
            0,
            Cell {
                value: Value::Number(20.0),
                formula: Some("=A1*2".into()),
            },
        );
        // Exterior cells outside the copied selection.
        sh.set(0, 5, Cell { value: Value::Text("outside-col".into()), formula: None });
        sh.set(50_000, 0, Cell { value: Value::Text("outside-row".into()), formula: None });

        let range = Range::new(&wb, 0, (0, 0, 24_999, 0));
        assert!(
            !range.is_cropped(),
            "Range::new must not synchronously crop the sheet on the UI thread"
        );
        assert!(
            !range.allows_html(),
            "25,000-cell selection exceeds HTML export cap so copy skips HTML registration & formula scan"
        );
        // Formula check inspects raw CoW snapshot without forcing eager crop.
        assert!(range.has_formula_in_scope());
        assert!(!range.is_cropped());

        // Background crop strips exterior cells while keeping all copied entries intact.
        range.ensure_cropped();
        assert!(range.is_cropped());
        let cropped = range.book().sheet(0);
        assert_eq!(cropped.value(0, 0), Value::Number(0.0));
        assert_eq!(cropped.value(24_999, 0), Value::Number(24_999.0));
        assert!(cropped.get(0, 5).is_none());
        assert!(cropped.get(50_000, 0).is_none());

        // Formula-free sheet short-circuits has_formula_in_scope in O(1) without cropping.
        let mut no_formula_wb = Workbook::new_blank();
        for r in 0..200u32 {
            no_formula_wb.sheets[0].set(r, 0, Cell { value: Value::Number(r as f64), formula: None });
        }
        let small = Range::new(&no_formula_wb, 0, (0, 0, 199, 0));
        assert!(small.allows_html());
        assert!(!small.has_formula_in_scope());
        assert!(!small.is_cropped());
    }

    #[test]
    fn perf_4b_oversized_html_export_is_capped_and_exit_persist_bounded_under_locked_clipboard() {
        const CHILD_FLAG: &str = "CELLAN_LOCKED_EXIT_CLIPBOARD_TEST";
        const TEST: &str = "office_clipboard::delayed::tests::perf_4b_oversized_html_export_is_capped_and_exit_persist_bounded_under_locked_clipboard";
        if std::env::var_os(CHILD_FLAG).is_none() || !std::env::args().any(|arg| arg == TEST) {
            // 1) HTML export cell cap (> MAX_CLIPBOARD_HTML_EXPORT_CELLS = 20,000) returns empty.
            let mut wb = Workbook::new_blank();
            for r in 0..700u32 {
                for c in 0..30u32 {
                    wb.sheets[0].set(r, c, Cell { value: Value::Number((r * 30 + c) as f64), formula: None });
                }
            }
            let over_cells = Range::new(&wb, 0, (0, 0, 699, 29));
            assert!(!over_cells.allows_html());
            assert!(
                over_cells.html().is_empty(),
                "21,000-cell range must not expand dense HTML"
            );
            let small = Range::new(&wb, 0, (0, 0, 4, 9));
            assert!(small.allows_html());
            assert!(small.html().contains("<table"));

            // 2) HTML export byte cap (> MAX_CLIPBOARD_HTML_EXPORT_BYTES = 4 MiB) aborts cleanly.
            let mut big_text_wb = Workbook::new_blank();
            let big_chunk = "X".repeat(10_000);
            for r in 0..500u32 {
                big_text_wb.sheets[0].set(
                    r,
                    0,
                    Cell { value: Value::Text(big_chunk.as_str().into()), formula: None },
                );
            }
            let over_bytes = Range::new(&big_text_wb, 0, (0, 0, 499, 0));
            assert!(
                over_bytes.html().is_empty(),
                "5 MB HTML payload must abort instead of truncating or allocating unboundedly"
            );

            // 3) Exit persistence caps skip huge occupied sets and huge sparse CF_UNICODETEXT grids.
            let mut huge_wb = Workbook::new_blank();
            for r in 0..55_000u32 {
                huge_wb.sheets[0].set(r, 0, Cell { value: Value::Number(r as f64), formula: None });
            }
            let huge = Range::new(&huge_wb, 0, (0, 0, 54_999, 0));
            assert!(huge.exceeds_exit_persist_cap());
            assert!(!huge.should_persist_format_on_exit(13, 999, 998));
            assert!(!huge.should_persist_format_on_exit(999, 999, 998));

            let mut sparse_wb = Workbook::new_blank();
            sparse_wb.sheets[0].set(0, 0, Cell { value: Value::Text("top".into()), formula: None });
            sparse_wb.sheets[0].set(250_000, 0, Cell { value: Value::Text("bottom".into()), formula: None });
            let sparse = Range::new(&sparse_wb, 0, (0, 0, 250_000, 0));
            assert!(!sparse.exceeds_exit_persist_cap());
            assert!(
                !sparse.should_persist_format_on_exit(13, 999, 998),
                "250k-row sparse text expansion must be skipped on exit"
            );
            assert!(
                sparse.should_persist_format_on_exit(999, 999, 998),
                "sparse XMLSS with only 2 populated cells remains cheap to persist on exit"
            );

            #[cfg(windows)]
            {
                // 4) Run native Win32 locked-clipboard bounded exit + oversized HTML skip in a private window station.
                let _env = crate::test_env::TestEnv::new("locked-exit-clipboard");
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
            }
            #[cfg(not(windows))]
            {
                let _ = (CHILD_FLAG, TEST);
                finish_after_gui_exit_with_budget(Duration::from_millis(50));
            }
            return;
        }

        #[cfg(windows)]
        {
            use std::ptr::null;
            use windows_sys::Win32::System::StationsAndDesktops::*;
            const MAXIMUM_ALLOWED: u32 = 0x0200_0000;
            let name = wide(&format!("CellanLockExit{}", std::process::id()));
            unsafe {
                let station = CreateWindowStationW(name.as_ptr(), 0, MAXIMUM_ALLOWED, null());
                assert!(!station.is_null(), "{}", std::io::Error::last_os_error());
                assert_ne!(SetProcessWindowStation(station), 0);
                let desktop = CreateDesktopW(
                    wide("Default").as_ptr(),
                    null(),
                    null(),
                    0,
                    MAXIMUM_ALLOWED,
                    null(),
                );
                assert!(!desktop.is_null(), "{}", std::io::Error::last_os_error());
                assert_ne!(SetThreadDesktop(desktop), 0);
            }

            let xml_format = unsafe { RegisterClipboardFormatW(wide("XML Spreadsheet").as_ptr()) };
            let html_format = unsafe { RegisterClipboardFormatW(wide("HTML Format").as_ptr()) };

            // Oversized >20k selection must NOT register HTML Format on the OS clipboard.
            let mut big_wb = Workbook::new_blank();
            big_wb.sheets[0].set(0, 0, Cell { value: Value::Number(1.0), formula: None });
            big_wb.sheets[0].set(25_000, 0, Cell { value: Value::Number(2.0), formula: None });
            let big_range = Arc::new(Range::new(&big_wb, 0, (0, 0, 25_000, 0)));
            let big_owner = Owner::publish_native(big_range).expect("publish oversized delayed range");
            assert_ne!(unsafe { IsClipboardFormatAvailable(xml_format) }, 0);
            assert_ne!(unsafe { IsClipboardFormatAvailable(13) }, 0);
            assert_eq!(
                unsafe { IsClipboardFormatAvailable(html_format) },
                0,
                "oversized selection must omit HTML Format registration"
            );
            drop(big_owner);
            finish_after_gui_exit();

            // Permanently locked clipboard must NEVER hang finish_after_gui_exit_with_budget.
            let mut small_wb = Workbook::new_blank();
            small_wb.sheets[0].set(0, 0, Cell { value: Value::Text("lock-test".into()), formula: None });
            let range = Arc::new(Range::new(&small_wb, 0, (0, 0, 20, 10)));
            let owner = Owner::publish_native(range).expect("publish normal delayed range");
            assert_ne!(unsafe { OpenClipboard(null_mut()) }, 0);
            let t0 = Instant::now();
            let exit_thread = std::thread::spawn(move || {
                drop(owner);
                finish_after_gui_exit_with_budget(Duration::from_millis(250));
            });
            exit_thread.join().unwrap();
            let elapsed = t0.elapsed();
            unsafe {
                CloseClipboard();
            }
            assert!(
                elapsed < Duration::from_millis(2_000),
                "locked-clipboard exit must return within budget, took {elapsed:?}"
            );
        }
    }

    #[test]
    fn m6_cropped_used_bounds_and_clipboard_text_cap_only_unrenderable_selections() {
        let mut wb = Workbook::new_blank();
        // Distant cell at row 10, col 5000 (outside row 0 and outside A1:B5)
        wb.sheets[0].set(0, 0, Cell { value: Value::Text("A1".into()), formula: None });
        wb.sheets[0].set(10, 5_000, Cell { value: Value::Number(7.0), formula: None });

        // 1) Full row 0 uses cropped sh.used_bounds() -> only (0, 0), NOT uncropped col 5000.
        let row0 = Range::new(&wb, 0, (0, 0, 0, sheetcore::sync::MAX_COLS - 1));
        assert_eq!(row0.trimmed_text_area(), 1);
        assert_eq!(row0.text(), "A1\n");
        assert_eq!(row0.clipboard_text(), "A1\n");
        assert!(row0.should_persist_format_on_exit(13, 100, 101));

        // 2) Whole rows and rectangles over 200,000 cells still carry their text.
        let mut wide_wb = Workbook::new_blank();
        wide_wb.sheets[0].set(0, 0, Cell { value: Value::Text("top".into()), formula: None });
        wide_wb.sheets[0].set(4_999, 100, Cell { value: Value::Text("far".into()), formula: None });
        let full_rows = Range::new(&wide_wb, 0, (0, 0, 4_999, sheetcore::sync::MAX_COLS - 1));
        assert_eq!(full_rows.trimmed_text_area(), 5_000 * 101);
        let rect_over = Range::new(&wide_wb, 0, (0, 0, 4_999, 100));
        assert_eq!(rect_over.trimmed_text_area(), 5_000 * 101);
        for range in [&full_rows, &rect_over] {
            let text = range.clipboard_text();
            assert!(text.starts_with("top\t") && text.ends_with("\tfar\n"));
            assert_eq!(text.lines().count(), 5_000);
        }

        // 3) Whole columns keep the 200,000 limit; anything past 5,000,000 cells is given up.
        let full_cols = Range::new(&wide_wb, 0, (0, 0, sheetcore::sync::MAX_ROWS - 1, 100));
        assert_eq!(full_cols.trimmed_text_area(), 5_000 * 101);
        assert_eq!(full_cols.clipboard_text(), "\n");
        let mut huge_wb = Workbook::new_blank();
        huge_wb.sheets[0].set(99_999, 100, Cell { value: Value::Number(1.0), formula: None });
        let huge = Range::new(&huge_wb, 0, (0, 0, 99_999, 100));
        assert_eq!(huge.trimmed_text_area(), 100_000 * 101);
        assert_eq!(huge.clipboard_text(), "\n");

        // 4) Bounded rectangle with distant uncopied cells outside rect stays small and renders text.
        wide_wb.sheets[0].set(400_000, 500, Cell { value: Value::Number(9.0), formula: None });
        let sub_rect = Range::new(&wide_wb, 0, (0, 0, 100, 50));
        assert_eq!(sub_rect.trimmed_text_area(), 1);
        assert_eq!(sub_rect.text(), "top\n");
        assert_eq!(sub_rect.clipboard_text(), "top\n");
    }

    #[test]
    fn l5_delayed_exit_loop_prevents_double_destroy_and_handles_set_timer_failure() {
        let base = Instant::now();
        let budget = Duration::from_millis(1_200);
        let open_budget = Duration::from_millis(450);

        // 1) Duplicate WM_NULL after AFTER_REPLACEMENT destroys once and ignores subsequent ticks.
        let mut st = DelayedLoopState::default();
        assert_eq!(
            st.step(AFTER_REPLACEMENT, base, budget, open_budget, || false, |_| true, || true, || base),
            LoopExitAction::Destroy { kill_timer: false }
        );
        let mut called_owner = false;
        assert_eq!(
            st.step(
                AFTER_REPLACEMENT,
                base,
                budget,
                open_budget,
                || {
                    called_owner = true;
                    false
                },
                |_| unreachable!(),
                || unreachable!(),
                || base,
            ),
            LoopExitAction::Continue
        );
        assert!(!called_owner, "destroyed loop must never re-enter AFTER_REPLACEMENT");

        // 2) SetTimer failure (returns false) tears down immediately instead of hanging forever.
        let mut st_timer_fail = DelayedLoopState::default();
        assert_eq!(
            st_timer_fail.step(FINISH, base, budget, open_budget, || true, |_| false, || false, || base),
            LoopExitAction::Destroy { kill_timer: false }
        );
        assert_eq!(
            st_timer_fail.step(FINISH, base, budget, open_budget, || true, |_| unreachable!(), || unreachable!(), || base),
            LoopExitAction::Continue
        );

        // 3) SetTimer success starts timer, retries while locked, then destroys with kill_timer on deadline.
        let mut st_retry = DelayedLoopState::default();
        assert_eq!(
            st_retry.step(FINISH, base, budget, open_budget, || true, |_| false, || true, || base),
            LoopExitAction::StartTimer
        );
        let mid = base + Duration::from_millis(100);
        assert_eq!(
            st_retry.step(FINISH, mid, budget, open_budget, || true, |_| false, || unreachable!(), || mid),
            LoopExitAction::Continue
        );
        let expired = base + open_budget;
        assert_eq!(
            st_retry.step(FINISH, expired, budget, open_budget, || true, |_| false, || unreachable!(), || expired),
            LoopExitAction::Destroy { kill_timer: true }
        );
        // Subsequent WM_NULL after destroy is ignored.
        assert_eq!(
            st_retry.step(FINISH, expired, budget, open_budget, || true, |_| unreachable!(), || unreachable!(), || expired),
            LoopExitAction::Continue
        );
    }
}

#[cfg(test)]
mod m5p2b_history;
