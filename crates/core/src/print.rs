//! 统一出版级渲染、分页与 PDF/硬件打印显示列表引擎（预览、PDF 与原生 GDI 打印 100% 同源）。
//!
//! 坐标口径：列宽/行高为 96 DPI 像素，页面矢量指令统一使用 PDF 点（72 DPI，原点在左下，y 向上），
//! 100% 缩放时 `1 px = 0.75 pt`。
//!
//! 本模块覆盖：
//! - 精确 O(spans) 百万行分页、先行后列/先列后行顺序、重复标题行×重复标题列交叉角、居中与行列号表头；
//! - 13 种 OOXML 边框线型（含双线/虚线/点线/点划线/斜线）+ 条件格式差异边框/图标集/数据条 + 迷你图；
//! - 富文本逐段样式、下划线/双下划线/删除线、缩小字体填充、竖排文字、文本旋转与单元格精准裁剪；
//! - 跨页精准定位的图片/图表/文本框、原位或表尾批注汇总页、错误值替换、黑白/草稿模式与原生矢量水印；
//! - 完整 Excel 页眉页脚语法（`&L/&C/&R/&P/&N/&D/&T/&F/&A/&Z/&&`，含首页与奇偶页差异及页眉页脚边距）；
//! - 单表 / 多表工作簿 PDF 导出（含侧边栏书签目录 `/Outlines`、多字体回退链与智能页码解析 `"1,3-5,8"`）。

use crate::cf::{IconMark, IconStyle};
use crate::display::{self, CellView};
use crate::model::{col_label, Sheet, Workbook};
use crate::page::PageSetup;
use crate::pdf::{Doc, Font};
use crate::sparkline::{EmptyAs, SparkKind};
use crate::style::Border;
use anyhow::Result;
use std::path::Path;

/// 纸张尺寸（pt）：直接复用权威 ISO/IEC 29500 `page::paper_pt`
fn paper_size(paper: u16) -> (f32, f32) {
    crate::page::paper_pt(paper)
}

/// 一页包含哪些行列
#[derive(Clone, Debug, PartialEq)]
pub struct PageSpan {
    pub rows: (u32, u32),
    pub cols: (u32, u32),
}

pub type PrintRect = (u32, u32, u32, u32);

#[derive(Clone, Debug)]
struct RegionScale {
    first_page: usize,
    scale: f32,
}

/// Grid previews store only the two axes. first is the logical page offset,
/// skipped is the cumulative number of compact pages through this run.
#[derive(Clone, Debug)]
struct PageGrid {
    first: usize,
    skipped: usize,
    rows: Vec<(u32, u32)>,
    cols: Vec<(u32, u32)>,
    over: bool,
}

impl PageGrid {
    fn len(&self) -> usize {
        self.rows.len() * self.cols.len()
    }

    fn at(&self, i: usize) -> PageSpan {
        let (r, c) = if self.over {
            (i / self.cols.len(), i % self.cols.len())
        } else {
            (i % self.rows.len(), i / self.rows.len())
        };
        PageSpan { rows: self.rows[r], cols: self.cols[c] }
    }
}

/// 分页结果
#[derive(Clone, Debug)]
pub struct Layout {
    setup: PageSetup,
    // Only explicit selections may change scale between areas.
    region_scales: Vec<RegionScale>,
    summary: summary::Summary,
    grids: Vec<PageGrid>,
    /// Materialized spans. Use body_page() for a lazy preview.
    pub pages: Vec<PageSpan>,
    /// 首区实际缩放（1.0 = 100%）。指定页面请使用 page_scale。
    pub scale: f32,
    pub printable: (f32, f32),
    pub page_size: (f32, f32),
}

mod summary;

impl Layout {
    /// Body spans stay addressable separately for grid and page-break consumers.
    /// This is the final page range for preview, print and PDF.
    pub fn total_pages(&self) -> usize {
        self.body_count() + self.summary.len()
    }

    fn skipped(&self) -> usize {
        self.grids.last().map_or(0, |grid| grid.skipped)
    }

    fn body_count(&self) -> usize {
        self.pages.len() + self.skipped()
    }

    pub fn body_page(&self, page: usize) -> Option<PageSpan> {
        let n = self.grids.partition_point(|g| g.first <= page);
        if n == 0 {
            return self.pages.get(page).cloned();
        }
        let grid = &self.grids[n - 1];
        let offset = page - grid.first;
        if offset < grid.len() {
            Some(grid.at(offset))
        } else {
            self.pages.get(page - grid.skipped).cloned()
        }
    }

    /// Capacity of body spans and compact axes, excluding unrelated render caches.
    pub fn span_storage_bytes(&self) -> usize {
        self.pages.capacity() * size_of::<PageSpan>() + self.grids.capacity() * size_of::<PageGrid>()
            + self.grids.iter().map(|g| (g.rows.capacity() + g.cols.capacity()) * size_of::<(u32, u32)>()).sum::<usize>()
    }

    fn with_summary(mut self, sheet: &Sheet) -> Self {
        self.summary = summary::Summary::plan(sheet, &self);
        self
    }

    pub fn setup(&self) -> &PageSetup {
        &self.setup
    }

    pub fn page_scale(&self, page: usize) -> f32 {
        let n = self.region_scales.partition_point(|r| r.first_page <= page);
        if n == 0 {
            self.scale
        } else {
            self.region_scales[n - 1].scale
        }
    }
}

/// 解析自定义页码范围串（如 `"1, 3-5, 8"`），返回去重保序的 0 基页码列表；
/// 空串表示全部页；非空串中若没有任何有效页码落在 `1..=total_pages` 内，则返回空列表而非静默回退全部页。
pub fn parse_page_ranges(spec: &str, total_pages: usize) -> Vec<usize> {
    if total_pages == 0 {
        return Vec::new();
    }
    let s = spec.trim();
    if s.is_empty() {
        return (0..total_pages).collect();
    }
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for part in s.split([',', '，', ';', '；']) {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        if let Some((a, b)) = p.split_once('-').or_else(|| p.split_once('–')) {
            let Ok(lo) = a.trim().parse::<usize>() else { continue };
            let Ok(hi) = b.trim().parse::<usize>() else { continue };
            let (raw_start, raw_end) = if lo <= hi { (lo, hi) } else { (hi, lo) };
            if raw_end < 1 || raw_start > total_pages {
                continue;
            }
            let start = raw_start.max(1);
            let end = raw_end.min(total_pages);
            for one in start..=end {
                let idx = one - 1;
                if seen.insert(idx) {
                    out.push(idx);
                }
            }
        } else if let Ok(one) = p.parse::<usize>()
            && one >= 1
            && one <= total_pages
        {
            let idx = one - 1;
            if seen.insert(idx) {
                out.push(idx);
            }
        }
    }
    out
}

fn margins_pt(setup: &PageSetup) -> (f32, f32, f32, f32) {
    let m = setup.margins;
    (m[0] * 72.0, m[1] * 72.0, m[2] * 72.0, m[3] * 72.0)
}

fn headings_reserve(setup: &PageSetup, scale: f32) -> (f32, f32) {
    if setup.headings {
        let k = scale.clamp(0.5, 1.5);
        (24.0 * k, 14.0 * k)
    } else {
        (0.0, 0.0)
    }
}

/// 行高：隐藏行（手动隐藏或筛选隐藏）不占打印高度
fn row_h(sheet: &Sheet, r: u32) -> f32 {
    if sheet.hidden_rows.contains(&r) || sheet.hidden_rows_user.contains(&r) {
        0.0
    } else {
        sheet.rows.size(r)
    }
}

/// 列宽：隐藏列不占打印宽度
fn col_w(sheet: &Sheet, c: u32) -> f32 {
    if sheet.hidden_cols.contains(&c) {
        0.0
    } else {
        sheet.cols.size(c)
    }
}

use crate::page::{axis_segment_at, sum_axis_px};

/// 仅遍历区间 `[lo..=hi]` 内可见（尺寸 > 0 且未隐藏）的行列下标及未缩放像素尺寸，
/// 自动跳过大段隐藏区间，避免 100 万行筛选表逐行空转。
fn for_each_visible_index(
    axis: &crate::layout::Axis,
    h1: &[(u32, u32)],
    h2: &[(u32, u32)],
    lo: u32,
    hi: u32,
    mut f: impl FnMut(u32, f32),
) {
    if lo > hi {
        return;
    }
    let mut pos = lo;
    while pos <= hi {
        let (seg_end, sz) = axis_segment_at(axis, h1, h2, pos, hi);
        if sz > 0.0 {
            for idx in pos..=seg_end {
                f(idx, sz);
            }
        }
        match seg_end.checked_add(1) {
            Some(next) => pos = next,
            None => break,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn paginate_axis(
    axis: &crate::layout::Axis,
    h1: &[(u32, u32)],
    h2: &[(u32, u32)],
    sorted_breaks: &[u32],
    start_idx: u32,
    end_idx: u32,
    px: f32,
    available: f32,
    title: Option<(u32, u32)>,
) -> Vec<(u32, u32)> {
    if start_idx > end_idx {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut page_start = start_idx;
    let mut break_cursor = sorted_breaks.partition_point(|&b| b <= start_idx);
    let title_extent = title.map_or(0.0, |(a, b)| sum_axis_px(axis, h1, h2, a, b) * px);
    while page_start <= end_idx {
        // A title embedded in this page already consumes space in the body.
        let reserve = if repeated_band(title, page_start).is_some() { title_extent } else { 0.0 };
        let body_limit = (available - reserve).max(24.0);
        while break_cursor < sorted_breaks.len() && sorted_breaks[break_cursor] <= page_start {
            break_cursor += 1;
        }
        let mut used = 0.0f32;
        let mut cur = page_start;
        while cur <= end_idx {
            if cur > page_start && sorted_breaks.get(break_cursor) == Some(&cur) {
                break;
            }
            let next_brk_limit = sorted_breaks
                .get(break_cursor)
                .map_or(end_idx, |&b| (b - 1).min(end_idx));
            let (seg_end, sz) = axis_segment_at(axis, h1, h2, cur, next_brk_limit);
            let item_pt = sz * px;
            if item_pt <= 0.0 {
                match seg_end.checked_add(1) {
                    Some(next) => cur = next,
                    None => {
                        cur = end_idx.saturating_add(1);
                        break;
                    }
                }
                continue;
            }
            if cur == page_start && used + item_pt > body_limit {
                cur += 1;
                break;
            }
            if cur > page_start && used + item_pt > body_limit {
                break;
            }
            let seg_len = seg_end - cur + 1;
            if seg_len >= 4 {
                let avail = (body_limit - used).max(0.0);
                let jump = ((avail / item_pt).floor() as u32)
                    .min(seg_len)
                    .saturating_sub(1);
                if jump > 0 {
                    used += jump as f32 * item_pt;
                    cur += jump;
                }
            }
            let mut stopped = false;
            while cur <= seg_end {
                if cur > page_start && used + item_pt > body_limit {
                    stopped = true;
                    break;
                }
                used += item_pt;
                cur += 1;
            }
            if stopped {
                break;
            }
        }
        let page_end = cur.saturating_sub(1).min(end_idx).max(page_start);
        out.push((page_start, page_end));
        match page_end.checked_add(1) {
            Some(next) => page_start = next,
            None => break,
        }
    }
    out
}

/// 结合工作表上开启了「打印标题（field_print_titles）」的数据透视表，返回有效打印页面配置。
pub fn effective_page_setup(wb: &Workbook, sheet_idx: usize) -> PageSetup {
    let mut setup = wb.sheet(sheet_idx).page.clone();
    if setup.title_rows.is_none()
        && let Some(p) = wb
            .pivots
            .iter()
            .find(|p| p.target_sheet == sheet_idx && p.options.field_print_titles)
    {
        let start = p.anchor.0.saturating_add(p.last_meta.page_filter_rows);
        let h_rows = p.last_meta.header_rows.max(1);
        let end = start.saturating_add(h_rows - 1).min(p.rect.2);
        if start <= end {
            setup.title_rows = Some((start, end));
        }
    }
    setup
}

#[inline]
fn rects_overlap(a: (u32, u32, u32, u32), b: (u32, u32, u32, u32)) -> bool {
    a.0 <= b.2 && a.2 >= b.0 && a.1 <= b.3 && a.3 >= b.1
}

#[inline]
fn row_mask_in_range(mask: &[u64; 4], lo_ro: u32, hi_ro: u32) -> [u64; 4] {
    let mut out = [0u64; 4];
    for (w, slot) in out.iter_mut().enumerate() {
        let w_lo = (w as u32) * 64;
        let w_hi = w_lo + 63;
        if hi_ro < w_lo || lo_ro > w_hi {
            continue;
        }
        let a = lo_ro.saturating_sub(w_lo);
        let b = hi_ro.min(w_hi) - w_lo;
        let bits = if a == 0 && b == 63 {
            u64::MAX
        } else {
            ((1u64 << (b - a + 1)) - 1) << a
        };
        *slot = mask[w] & bits;
    }
    out
}

#[inline]
fn style_col_has_row(sc: &crate::store::StyleColumn, ro: u32) -> bool {
    match sc {
        crate::store::StyleColumn::Uniform(_) => true,
        crate::store::StyleColumn::Sparse { rows, .. } => {
            (rows[(ro / 64) as usize] & (1u64 << (ro % 64))) != 0
        }
    }
}

#[inline]
fn locate_span(spans: &[(u32, u32)], coord: u32) -> Option<usize> {
    let idx = spans.partition_point(|&(_, end)| end < coord);
    spans
        .get(idx)
        .filter(|&&(start, end)| coord >= start && coord <= end)
        .map(|_| idx)
}

/// 轻量的二维矩形重叠索引：用于 `paginate()` 空页裁剪时一次性预索引条件格式、图表、图片、文本框，
/// 避免每个候选空页都线性扫描全表对象集合。
struct RectOverlapIndex {
    min_r1: u32,
    min_c1: u32,
    max_r2: u32,
    max_c2: u32,
    by_row: Vec<(u32, u32, u32, u32)>,
    prefix_max_r2: Vec<u32>,
    by_col: Vec<(u32, u32, u32, u32)>,
    prefix_max_c2: Vec<u32>,
}

impl RectOverlapIndex {
    fn from_rects(mut rects: Vec<(u32, u32, u32, u32)>) -> Self {
        if rects.is_empty() {
            return Self {
                min_r1: u32::MAX,
                min_c1: u32::MAX,
                max_r2: 0,
                max_c2: 0,
                by_row: Vec::new(),
                prefix_max_r2: Vec::new(),
                by_col: Vec::new(),
                prefix_max_c2: Vec::new(),
            };
        }
        let mut min_r1 = u32::MAX;
        let mut min_c1 = u32::MAX;
        let mut max_r2 = 0u32;
        let mut max_c2 = 0u32;
        for &(r1, c1, r2, c2) in &rects {
            min_r1 = min_r1.min(r1);
            min_c1 = min_c1.min(c1);
            max_r2 = max_r2.max(r2);
            max_c2 = max_c2.max(c2);
        }
        if rects.len() <= 16 {
            return Self {
                min_r1,
                min_c1,
                max_r2,
                max_c2,
                by_row: rects,
                prefix_max_r2: Vec::new(),
                by_col: Vec::new(),
                prefix_max_c2: Vec::new(),
            };
        }
        let mut by_col = rects.clone();
        rects.sort_unstable_by_key(|a| a.0);
        let mut prefix_max_r2 = Vec::with_capacity(rects.len());
        let mut cur_r2 = 0u32;
        for &a in &rects {
            cur_r2 = cur_r2.max(a.2);
            prefix_max_r2.push(cur_r2);
        }
        by_col.sort_unstable_by_key(|a| a.1);
        let mut prefix_max_c2 = Vec::with_capacity(by_col.len());
        let mut cur_c2 = 0u32;
        for &a in &by_col {
            cur_c2 = cur_c2.max(a.3);
            prefix_max_c2.push(cur_c2);
        }
        Self {
            min_r1,
            min_c1,
            max_r2,
            max_c2,
            by_row: rects,
            prefix_max_r2,
            by_col,
            prefix_max_c2,
        }
    }

    #[inline]
    fn overlaps(&self, rect: (u32, u32, u32, u32)) -> bool {
        if self.by_row.is_empty() {
            return false;
        }
        let (r1, c1, r2, c2) = rect;
        if r2 < self.min_r1 || r1 > self.max_r2 || c2 < self.min_c1 || c1 > self.max_c2 {
            return false;
        }
        if self.prefix_max_r2.is_empty() {
            return self.by_row.iter().any(|&a| rects_overlap(a, rect));
        }
        let r_start = self.prefix_max_r2.partition_point(|&mr2| mr2 < r1);
        let r_end = self.by_row.partition_point(|a| a.0 <= r2);
        if r_start >= r_end {
            return false;
        }
        let c_start = self.prefix_max_c2.partition_point(|&mc2| mc2 < c1);
        let c_end = self.by_col.partition_point(|a| a.1 <= c2);
        if c_start >= c_end {
            return false;
        }
        if (r_end - r_start) <= (c_end - c_start) {
            self.by_row[r_start..r_end]
                .iter()
                .any(|&a| rects_overlap(a, rect))
        } else {
            self.by_col[c_start..c_end]
                .iter()
                .any(|&a| rects_overlap(a, rect))
        }
    }
}

fn page_span_has_cells_or_styles_bitmap(
    sheet: &Sheet,
    r1: u32,
    r2: u32,
    c1: u32,
    c2: u32,
) -> bool {
    if r1 > r2 || c1 > c2 {
        return false;
    }
    let p_start = r1 / crate::store::PAGE_ROWS;
    let p_end = r2 / crate::store::PAGE_ROWS;
    for (pi, page) in sheet.cells().iter_pages_in(p_start, p_end) {
        let base = pi * crate::store::PAGE_ROWS;
        let lo_ro = r1.saturating_sub(base);
        let hi_ro = (r2 - base).min(crate::store::PAGE_ROWS - 1);
        let rm = row_mask_in_range(&page.row_mask, lo_ro, hi_ro);
        if rm != [0; 4] {
            let lo = lo_ro as usize;
            let hi_excl = hi_ro as usize + 1;
            for (_, slab) in page.cols.iter_entries_in(c1, c2) {
                if slab.has_any_in(lo, hi_excl) {
                    return true;
                }
            }
        }
    }
    for (pi, sp) in sheet.styles.iter_pages_in(p_start, p_end) {
        let base = pi * crate::store::PAGE_ROWS;
        let lo_ro = r1.saturating_sub(base);
        let hi_ro = (r2 - base).min(crate::store::PAGE_ROWS - 1);
        for c in sp.iter_nonempty_cols(c1, c2) {
            if let Some(sc) = sp.get_col(c) {
                match sc.as_ref() {
                    crate::store::StyleColumn::Uniform(_) => return true,
                    crate::store::StyleColumn::Sparse { rows, .. } => {
                        if row_mask_in_range(rows, lo_ro, hi_ro) != [0; 4] {
                            return true;
                        }
                    }
                }
            }
        }
    }
    false
}

/// `paginate()` 空页裁剪一次性预构建的轻量存在性索引：
/// - `row_styles` / `col_styles` 直接复用区间压缩 `AxisStyles::intersects_range` 做 `O(log spans)` 查询（零逐行展开）；
/// - `sparklines` / `notes` / `threads` 点集一次性映射到 `(row_span_idx, col_span_idx)` 做 `O(1)` 命中；
/// - `cf` / `charts` / `pictures` / `textboxes` 预提取矩形构建双向排序+前缀最大端点索引；
/// - `merges` 直接复用 `Merges::any_overlapping_rect` 内置空间页桶索引。
struct PageContentIndex {
    point_pages: std::collections::HashSet<(usize, usize)>,
    rects: RectOverlapIndex,
}

impl PageContentIndex {
    fn build(
        sheet: &Sheet,
        row_spans: &[(u32, u32)],
        col_spans: &[(u32, u32)],
        br1: u32,
        r2: u32,
        bc1: u32,
        c2: u32,
    ) -> Self {
        let mut point_pages = std::collections::HashSet::new();
        let mut add_point = |r: u32, c: u32| {
            if r >= br1
                && r <= r2
                && c >= bc1
                && c <= c2
                && let (Some(ri), Some(ci)) = (locate_span(row_spans, r), locate_span(col_spans, c))
            {
                point_pages.insert((ri, ci));
            }
        };
        for sp in &sheet.sparklines {
            add_point(sp.r, sp.c);
        }
        for p in sheet.notes.keys() {
            add_point(p.row, p.col);
        }
        for p in sheet.threads.keys() {
            add_point(p.row, p.col);
        }

        let body_bounds = (br1, bc1, r2, c2);
        let mut rects = Vec::new();
        for b in &sheet.cf.blocks {
            for &r in &b.ranges {
                if rects_overlap(r, body_bounds) {
                    rects.push(r);
                }
            }
        }
        rects.extend(printable_objects(sheet).filter(|&r| rects_overlap(r, body_bounds)));

        Self {
            point_pages,
            rects: RectOverlapIndex::from_rects(rects),
        }
    }

    /// Expand rectangles only while the page hits are sparse. Locating the
    /// first and last intersecting spans also handles gaps between hidden axes.
    fn add_sparse_ranges(
        &mut self,
        sheet: &Sheet,
        rows: &[(u32, u32)],
        cols: &[(u32, u32)],
        mut budget: usize,
    ) -> bool {
        let hits = |axis: &[(u32, u32)], lo, hi| {
            axis.partition_point(|&(_, end)| end < lo)..axis.partition_point(|&(start, _)| start <= hi)
        };
        let row_styles = sheet.row_styles.spans().iter().map(|s| (s.start, 0, s.end, u32::MAX));
        let col_styles = sheet.col_styles.spans().iter().map(|s| (0, s.start, u32::MAX, s.end));
        let rects = self.rects.by_row.iter().chain(sheet.merges.iter()).copied()
            .chain(row_styles).chain(col_styles);
        for (r1, c1, r2, c2) in rects {
            let rr = hits(rows, r1, r2);
            let cc = hits(cols, c1, c2);
            let cost = rr.len().saturating_mul(cc.len()).max(1);
            if cost > budget {
                return false;
            }
            budget -= cost;
            if !cc.is_empty() {
                for ri in rr {
                    self.point_pages.extend(cc.clone().map(|ci| (ri, ci)));
                }
            }
        }
        true
    }

    fn span_has_any_content(
        &self,
        sheet: &Sheet,
        ri: usize,
        ci: usize,
        span: &PageSpan,
    ) -> bool {
        #[cfg(test)]
        crate::m5p2b_s_work::add(1);
        let (r1, r2) = span.rows;
        let (c1, c2) = span.cols;
        if sheet.row_styles.intersects_range(r1, r2) || sheet.col_styles.intersects_range(c1, c2) {
            return true;
        }
        if page_span_has_cells_or_styles_bitmap(sheet, r1, r2, c1, c2) {
            return true;
        }
        if !sheet.merges.is_empty() && sheet.merges.any_overlapping_rect(r1, c1, r2, c2) {
            return true;
        }
        if !self.point_pages.is_empty() && self.point_pages.contains(&(ri, ci)) {
            return true;
        }
        self.rects.overlaps((r1, c1, r2, c2))
    }
}

/// Region order comes from the selection. Do not form a bounding rectangle:
/// intervening data is outside the request. An empty slice keeps regular printing.
pub fn paginate_regions(sheet: &Sheet, setup: &PageSetup, regions: &[PrintRect]) -> Layout {
    paginate_regions_impl(sheet, setup, regions, false)
}

/// Preview consumers address individual pages by index, never the entire page list.
pub fn paginate_preview_regions(sheet: &Sheet, setup: &PageSetup, regions: &[PrintRect]) -> Layout {
    paginate_regions_impl(sheet, setup, regions, true)
}

fn paginate_regions_impl(sheet: &Sheet, setup: &PageSetup, regions: &[PrintRect], preview: bool) -> Layout {
    let Some((first, rest)) = regions.split_first() else {
        return paginate_body(sheet, setup, preview).with_summary(sheet);
    };
    let mut scoped = setup.clone();
    // A selection supersedes the complete saved area, even when its
    // first member is identical to the workbook's primary print area.
    scoped.replace_print_area(Some(*first));
    let mut layout = paginate_body(sheet, &scoped, preview);
    if rest.is_empty() {
        return layout.with_summary(sheet);
    }
    // Keep one effective list for page consumers and comment summaries.
    // Each transient selection is fitted independently. The workbook is unchanged.
    layout.setup.print_area_union.extend_from_slice(regions);
    layout.region_scales.reserve(rest.len());
    for &area in rest {
        scoped.replace_print_area(Some(area));
        let mut next = paginate_body(sheet, &scoped, preview);
        let first_page = layout.body_count();
        let skipped = layout.skipped();
        layout.grids.extend(next.grids.into_iter().map(|mut g| {
            g.first += first_page;
            g.skipped += skipped;
            g
        }));
        layout.region_scales.push(RegionScale {
            first_page,
            scale: next.scale,
        });
        layout.pages.append(&mut next.pages);
    }
    layout.with_summary(sheet)
}

/// 分页：按列宽/行高累加，超出可打印区就换页。
///
/// 完整支持：fitToWidth=0(自动)/fitToHeight=0(自动)、行列号表头占位、
/// 重复标题行与标题列扣减、手动分页符，以及先行后列 / 先列后行分页顺序。
pub fn paginate(sheet: &Sheet, setup: &PageSetup) -> Layout {
    paginate_body(sheet, setup, false).with_summary(sheet)
}

fn paginate_body(sheet: &Sheet, setup: &PageSetup, preview: bool) -> Layout {
    let (pw, ph) = paper_size(setup.paper);
    let (pw, ph) = if setup.landscape { (ph, pw) } else { (pw, ph) };
    let (left, right, top, bottom) = margins_pt(setup);
    let printable = ((pw - left - right).max(72.0), (ph - top - bottom).max(72.0));

    // A bounding box would include unrelated cells. Keep one scale across all
    // sections, using the same used-range clipping as single-region pagination.
    let first = print_bounds(sheet, setup.print_area);
    let remaining = setup
        .print_areas()
        .iter()
        .skip(1)
        .map(|&area| print_bounds(sheet, Some(area)));

    let hr1 = sheet.hidden_rows.intervals();
    let hr2 = sheet.hidden_rows_user.intervals();
    let hc1 = sheet.hidden_cols.intervals();

    let (hdr_w_est, hdr_h_est) = headings_reserve(setup, 1.0);
    let avail_w0 = (printable.0 - hdr_w_est).max(36.0);
    let avail_h0 = (printable.1 - hdr_h_est).max(36.0);

    let scale = if setup.fit_to_page {
        let mut best = f32::INFINITY;
        for (r1, c1, r2, c2) in std::iter::once(first).chain(remaining.clone()) {
            if setup.fit_width > 0 {
                let target_w = avail_w0 * setup.fit_width as f32;
                let total_w = sum_axis_px(&sheet.cols, hc1, &[], c1, c2);
                if total_w > 0.0 {
                    best = best.min(target_w / (total_w * 0.75));
                }
            }
            if setup.fit_height > 0 {
                let target_h = avail_h0 * setup.fit_height as f32;
                let total_h = sum_axis_px(&sheet.rows, hr1, hr2, r1, r2);
                if total_h > 0.0 {
                    best = best.min(target_h / (total_h * 0.75));
                }
            }
        }
        if best.is_finite() {
            best.clamp(0.1, 1.0)
        } else {
            1.0
        }
    } else {
        (setup.scale.clamp(10, 400) as f32) / 100.0
    };
    let mut pages = Vec::new();
    let mut grids = Vec::new();
    for bounds in std::iter::once(first).chain(remaining) {
        pages.extend(paginate_region(sheet, setup, bounds, printable, scale, preview, pages.len(), &mut grids));
    }
    Layout {
        grids,
        region_scales: Vec::new(),
        summary: summary::Summary::default(),
        setup: setup.clone(),
        pages,
        scale,
        printable,
        page_size: (pw, ph),
    }
}

/// The same object extents drive area trimming, empty-page pruning and visual exports.
fn printable_objects(sheet: &Sheet) -> impl Iterator<Item = PrintRect> + '_ {
    let anchor = |from: (u32, i64, u32, i64), to: (u32, i64, u32, i64)| {
        (
            from.2.min(to.2),
            from.0.min(to.0),
            from.2.max(to.2),
            from.0.max(to.0),
        )
    };
    sheet
        .charts
        .iter()
        .map(|ch| ch.bounding_cells_on_sheet(sheet))
        .chain(
            sheet
                .pictures
                .iter()
                .map(|p| p.bounding_cells_on_sheet(sheet)),
        )
        .chain(sheet.textboxes.iter().map(move |t| anchor(t.from, t.to)))
        .chain(
            sheet
                .display_shapes
                .iter()
                .map(move |t| anchor(t.from, t.to)),
        )
}

fn print_bounds(sheet: &Sheet, area: Option<PrintRect>) -> PrintRect {
    let (r1, c1, end_r, end_c) = area.unwrap_or((0, 0, u32::MAX, u32::MAX));
    if area.is_some()
        && (end_r.saturating_sub(r1) as u64 + 1).saturating_mul(end_c.saturating_sub(c1) as u64 + 1)
            <= 500_000
    {
        return (r1, c1, end_r.max(r1), end_c.max(c1));
    }
    let (mut r2, mut c2) = sheet
        .used_bounds()
        .map_or((r1, c1), |(_, _, r, c)| (r.max(r1), c.max(c1)));
    let scope = (r1, c1, end_r, end_c);
    let sparks = sheet.sparklines.iter().map(|s| (s.r, s.c, s.r, s.c));
    for rect in printable_objects(sheet).chain(sparks) {
        if rects_overlap(rect, scope) {
            r2 = r2.max(rect.2);
            c2 = c2.max(rect.3);
        }
    }
    (r1, c1, r2.min(end_r).max(r1), c2.min(end_c).max(c1))
}

// A leading band is rendered separately only if some body follows. In all other
// cases the first page contains the original cells in their natural order.
fn body_start(title: Option<(u32, u32)>, first: u32, last: u32) -> u32 {
    match title {
        Some((a, b)) if a <= first && first <= b && b < last => b + 1,
        _ => first,
    }
}

fn repeated_band(title: Option<(u32, u32)>, start: u32) -> Option<(u32, u32)> {
    title.filter(|&(a, b)| a <= b && b < start)
}

fn paginate_region(
    sheet: &Sheet,
    setup: &PageSetup,
    (r1, c1, r2, c2): (u32, u32, u32, u32),
    printable: (f32, f32),
    scale: f32,
    preview: bool,
    materialized: usize,
    grids: &mut Vec<PageGrid>,
) -> Vec<PageSpan> {
    let hr1 = sheet.hidden_rows.intervals();
    let hr2 = sheet.hidden_rows_user.intervals();
    let hc1 = sheet.hidden_cols.intervals();
    let px = scale * 0.75;
    let (hdr_w, hdr_h) = headings_reserve(setup, scale);

    let title_rows = setup.title_rows.filter(|&(a, b)| a <= b && b < r2);
    let title_cols = setup.title_cols.filter(|&(a, b)| a <= b && b < c2);
    let br1 = body_start(title_rows, r1, r2);
    let bc1 = body_start(title_cols, c1, c2);

    let mut row_breaks: Vec<u32> = setup
        .row_breaks
        .iter()
        .copied()
        .filter(|&b| b > br1 && b <= r2)
        .collect();
    row_breaks.sort_unstable();
    row_breaks.dedup();

    let mut col_breaks: Vec<u32> = setup
        .col_breaks
        .iter()
        .copied()
        .filter(|&b| b > bc1 && b <= c2)
        .collect();
    col_breaks.sort_unstable();
    col_breaks.dedup();

    let row_spans = paginate_axis(&sheet.rows, hr1, hr2, &row_breaks, br1, r2, px, printable.1 - hdr_h, title_rows);
    let col_spans = paginate_axis(&sheet.cols, hc1, &[], &col_breaks, bc1, c2, px, printable.0 - hdr_w, title_cols);

    let count = row_spans.len().checked_mul(col_spans.len()).expect("sheet page count fits usize");
    let prune_empty = setup.print_area.is_none()
        && !setup.gridlines
        && !setup.headings
        && count > 1;
    if preview && !prune_empty && count > 4096 {
        let skipped = grids.last().map_or(0, |g| g.skipped);
        grids.push(PageGrid {
            first: materialized + skipped,
            skipped: skipped + count,
            rows: row_spans,
            cols: col_spans,
            over: setup.page_order_over_then_down,
        });
        return Vec::new();
    }
    let mut pages = if prune_empty {
        let mut index = PageContentIndex::build(sheet, &row_spans, &col_spans, br1, r2, bc1, c2);
        let mut kept = Vec::new();
        // Sparse pages use the same lookup as notes and sparklines. Limit the
        // auxiliary hash table for dense sheets and wide formatting ranges.
        let budget = count.min(65_536);
        let points = sheet.len().saturating_add(sheet.styles.len());
        if points < budget && index.add_sparse_ranges(sheet, &row_spans, &col_spans, budget - points) {
            let bounds = (br1, bc1, r2, c2);
            let cells = sheet.iter_rect_views(bounds).map(|(p, _)| p);
            let styles = sheet.styles.iter_rect(bounds).map(|(p, _)| p);
            for p in cells.chain(styles) {
                if let (Some(ri), Some(ci)) = (locate_span(&row_spans, p.row), locate_span(&col_spans, p.col)) {
                    index.point_pages.insert((ri, ci));
                }
            }
            #[cfg(test)]
            crate::m5p2b_s_work::add(index.point_pages.len());
            kept.extend(index.point_pages.into_iter().map(|(ri, ci)| PageSpan {
                rows: row_spans[ri],
                cols: col_spans[ci],
            }));
            kept.sort_unstable_by_key(|p| {
                if setup.page_order_over_then_down { (p.rows.0, p.cols.0) } else { (p.cols.0, p.rows.0) }
            });
        } else if setup.page_order_over_then_down {
            // 先行后列（overThenDown）
            for (ri, &rows) in row_spans.iter().enumerate() {
                for (ci, &cols) in col_spans.iter().enumerate() {
                    let span = PageSpan { rows, cols };
                    if index.span_has_any_content(sheet, ri, ci, &span) {
                        kept.push(span);
                    }
                }
            }
        } else {
            // 先列后行（downThenOver，Excel 默认）
            for (ci, &cols) in col_spans.iter().enumerate() {
                for (ri, &rows) in row_spans.iter().enumerate() {
                    let span = PageSpan { rows, cols };
                    if index.span_has_any_content(sheet, ri, ci, &span) {
                        kept.push(span);
                    }
                }
            }
        }
        kept
    } else {
        let mut all = Vec::with_capacity(count);
        if setup.page_order_over_then_down {
            // 先行后列（overThenDown）
            for &rows in &row_spans {
                for &cols in &col_spans {
                    all.push(PageSpan { rows, cols });
                }
            }
        } else {
            // 先列后行（downThenOver，Excel 默认）
            for &cols in &col_spans {
                for &rows in &row_spans {
                    all.push(PageSpan { rows, cols });
                }
            }
        }
        all
    };
    if pages.is_empty() {
        pages.push(PageSpan {
            rows: (r1, r2),
            cols: (c1, c2),
        });
    }
    pages
}

/// 统计区间 `[r1..=r2]` 内被筛选隐藏（`hidden_rows`）或手动隐藏（`hidden_rows_user`）的去重总行数（O(intervals)）。
pub fn count_hidden_rows_in_range(sheet: &Sheet, r1: u32, r2: u32) -> u32 {
    if r1 > r2 {
        return 0;
    }
    let mut clipped: Vec<(u32, u32)> = Vec::new();
    for intervals in [sheet.hidden_rows.intervals(), sheet.hidden_rows_user.intervals()] {
        for &(lo, hi) in intervals {
            if hi < r1 {
                continue;
            }
            if lo > r2 {
                break;
            }
            clipped.push((lo.max(r1), hi.min(r2)));
        }
    }
    if clipped.is_empty() {
        return 0;
    }
    clipped.sort_unstable();
    let mut total = 0u32;
    let (mut cur_lo, mut cur_hi) = clipped[0];
    for &(lo, hi) in &clipped[1..] {
        if lo <= cur_hi.saturating_add(1) {
            cur_hi = cur_hi.max(hi);
        } else {
            total = total.saturating_add(cur_hi - cur_lo + 1);
            cur_lo = lo;
            cur_hi = hi;
        }
    }
    total.saturating_add(cur_hi - cur_lo + 1)
}

/// 将矩形边界 `(r1, c1, r2, c2)` 扩展至完整包裹与其相交的合并单元格，避免图片导出在边界处半切合并格。
pub fn expand_bounds_for_merges(
    sheet: &Sheet,
    bounds: (u32, u32, u32, u32),
) -> (u32, u32, u32, u32) {
    let mut cur = (
        bounds.0.min(bounds.2),
        bounds.1.min(bounds.3),
        bounds.0.max(bounds.2),
        bounds.1.max(bounds.3),
    );
    if sheet.merges.is_empty() {
        return cur;
    }
    // Every pass that changes something takes in at least one more merge, so this ends.
    loop {
        let mut expanded = cur;
        for &(mr1, mc1, mr2, mc2) in &sheet.merges {
            if rects_overlap(expanded, (mr1, mc1, mr2, mc2)) {
                expanded.0 = expanded.0.min(mr1);
                expanded.1 = expanded.1.min(mc1);
                expanded.2 = expanded.2.max(mr2);
                expanded.3 = expanded.3.max(mc2);
            }
        }
        if expanded == cur {
            break;
        }
        cur = expanded;
    }
    cur
}

/// 计算工作表用于无缝长图导出的真实内容边界（`visual_used_bounds()` ∪ 图片/图表/文本框/迷你图，并扩展包裹跨界合并格）。
pub fn sheet_visual_export_bounds(sheet: &Sheet) -> Option<(u32, u32, u32, u32)> {
    let mut acc = sheet.visual_used_bounds();
    let mut include_rect = |r1: u32, c1: u32, r2: u32, c2: u32| {
        let (ra, rb) = if r1 <= r2 { (r1, r2) } else { (r2, r1) };
        let (ca, cb) = if c1 <= c2 { (c1, c2) } else { (c2, c1) };
        acc = Some(match acc {
            Some((a, b, c, d)) => (a.min(ra), b.min(ca), c.max(rb), d.max(cb)),
            None => (ra, ca, rb, cb),
        });
    };
    for (r1, c1, r2, c2) in printable_objects(sheet) {
        include_rect(r1, c1, r2, c2);
    }
    for sp in &sheet.sparklines {
        include_rect(sp.r, sp.c, sp.r, sp.c);
    }
    acc.map(|b| expand_bounds_for_merges(sheet, b))
}

/// 构造无缝单画布导出布局（整表高清长图 / 选区高清图共用）：
/// 100% 复用 `SheetPageRenderer` / `render_page` 管线（边框、条件格式、迷你图、单元格内嵌图、
/// 浮动图片/图表/形状、网格线、行号列标、矢量水印及自动跳过隐藏/筛选行列），不按纸型强行分页截断。
pub fn continuous_layout(
    sheet: &Sheet,
    setup: &PageSetup,
    bounds: (u32, u32, u32, u32),
    padding_pt: f32,
) -> Layout {
    let r1 = bounds.0.min(bounds.2);
    let c1 = bounds.1.min(bounds.3);
    let r2 = bounds.0.max(bounds.2);
    let c2 = bounds.1.max(bounds.3);
    let pad = padding_pt.max(0.0);
    let pad_in = pad / 72.0;

    let mut eff = setup.clone();
    eff.fit_to_page = false;
    eff.scale = 100;
    eff.center_h = false;
    eff.center_v = false;
    eff.title_rows = None;
    eff.title_cols = None;
    eff.row_breaks.clear();
    eff.col_breaks.clear();
    eff.header.clear();
    eff.footer.clear();
    eff.first_header.clear();
    eff.first_footer.clear();
    eff.even_header.clear();
    eff.even_footer.clear();
    eff.margins = [pad_in, pad_in, pad_in, pad_in, 0.0, 0.0];
    eff.replace_print_area(Some((r1, c1, r2, c2)));

    let hr1 = sheet.hidden_rows.intervals();
    let hr2 = sheet.hidden_rows_user.intervals();
    let hc = sheet.hidden_cols.intervals();
    let scale = 1.0_f32;
    let px = scale * 0.75;
    let (hdr_w, hdr_h) = headings_reserve(&eff, scale);
    let body_w = sum_axis_px(&sheet.cols, hc, &[], c1, c2) * px;
    let body_h = sum_axis_px(&sheet.rows, hr1, hr2, r1, r2) * px;
    let content_w = (hdr_w + body_w).max(1.0);
    let content_h = (hdr_h + body_h).max(1.0);
    let page_w = (content_w + pad * 2.0).max(16.0);
    let page_h = (content_h + pad * 2.0).max(16.0);

    Layout {
        grids: Vec::new(),
        region_scales: Vec::new(),
        summary: summary::Summary::default(),
        setup: eff,
        pages: vec![PageSpan {
            rows: (r1, r2),
            cols: (c1, c2),
        }],
        scale,
        printable: (content_w, content_h),
        page_size: (page_w, page_h),
    }
}

/// 后台图片/文档导出快照预热：若存在待算公式且非手动计算模式，在独立克隆快照上补齐公式结果。
pub fn prepare_export_snapshot(mut wb: Workbook, refresh_formulas: bool) -> Workbook {
    if refresh_formulas && !wb.calc_manual {
        crate::formula::recalc_all(&mut wb);
    }
    wb
}

/// 页眉页脚展开上下文（供 `&D / &T / &F / &A / &Z` 动态字段替换）
#[derive(Clone, Debug, Default)]
pub struct HeaderContext {
    pub sheet_name: String,
    pub file_name: String,
    pub folder_path: String,
    pub date_str: String,
    pub time_str: String,
}

/// 按给定的 Unix 秒数与相对 UTC 偏移秒数格式化打印页眉日期 (`YYYY-MM-DD`) 与时间 (`HH:MM`)。
pub(crate) fn format_date_time_with_offset(unix_secs: i64, offset_secs: i64) -> (String, String) {
    let local = unix_secs.saturating_add(offset_secs);
    let days = local.div_euclid(86_400);
    let rem = local.rem_euclid(86_400);
    let hh = rem / 3600;
    let mm = (rem % 3600) / 60;
    // Howard Hinnant civil_from_days
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (format!("{y:04}-{m:02}-{d:02}"), format!("{hh:02}:{mm:02}"))
}

#[cfg(windows)]
fn current_date_time_strings() -> (String, String) {
    #[repr(C)]
    struct SystemTime {
        year: u16,
        month: u16,
        dow: u16,
        day: u16,
        hour: u16,
        minute: u16,
        second: u16,
        ms: u16,
    }
    unsafe extern "system" {
        fn GetLocalTime(st: *mut SystemTime);
    }
    let mut st = SystemTime {
        year: 0,
        month: 0,
        dow: 0,
        day: 0,
        hour: 0,
        minute: 0,
        second: 0,
        ms: 0,
    };
    unsafe { GetLocalTime(&mut st) };
    if st.year >= 1970 && (1..=12).contains(&st.month) && (1..=31).contains(&st.day) {
        return (
            format!("{:04}-{:02}-{:02}", st.year, st.month, st.day),
            format!("{:02}:{:02}", st.hour, st.minute),
        );
    }
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    format_date_time_with_offset(secs, 0)
}

#[cfg(not(windows))]
fn current_date_time_strings() -> (String, String) {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    format_date_time_with_offset(secs, 0)
}

impl HeaderContext {
    pub fn for_workbook(wb: &Workbook, sheet_idx: usize) -> Self {
        let sheet_name = wb
            .sheets
            .get(sheet_idx)
            .map(|s| s.name.clone())
            .unwrap_or_default();
        let (file_name, folder_path) = match &wb.path {
            Some(p) => (
                p.file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default(),
                p.parent()
                    .map(|d| d.to_string_lossy().to_string())
                    .unwrap_or_default(),
            ),
            None => (wb.title(), String::new()),
        };
        let (date_str, time_str) = current_date_time_strings();
        Self {
            sheet_name,
            file_name,
            folder_path,
            date_str,
            time_str,
        }
    }
}

/// 页眉/页脚解析：`&L &C &R` 分左中右，`&P` 页码（支持 `&P+N`/`&P-N`）、`&N` 总页数、
/// `&D` 日期、`&T` 时间、`&F` 文件名、`&A` 工作表名、`&Z` 路径、`&&` 字面 `&`。
/// 自动忽略 Excel 内联字体格式标记（如 `&"宋体,常规"&10`、`&B`、`&I`、`&U`、`&K000000`）。
/// 没有分段标记时整段居中（修复旧版吞空 bug！）。
pub fn header_parts_with_ctx(
    text: &str,
    page: usize,
    total: usize,
    ctx: Option<&HeaderContext>,
) -> (String, String, String) {
    let (mut l, mut c, mut r) = (String::new(), String::new(), String::new());
    let mut seg = 1usize; // 默认居中
    let mut chars = text.chars().peekable();
    let push_seg = |seg: usize, s: &str, l: &mut String, c: &mut String, r: &mut String| match seg {
        0 => l.push_str(s),
        1 => c.push_str(s),
        _ => r.push_str(s),
    };
    while let Some(ch) = chars.next() {
        if ch == '&' {
            match chars.next() {
                Some('L' | 'l') => {
                    seg = 0;
                    continue;
                }
                Some('C' | 'c') => {
                    seg = 1;
                    continue;
                }
                Some('R' | 'r') => {
                    seg = 2;
                    continue;
                }
                Some('P' | 'p') => {
                    // 支持 Excel 的 &P+2 / &P-1 偏移语法
                    let mut num = page as isize;
                    if let Some(&sign @ ('+' | '-')) = chars.peek() {
                        chars.next();
                        let mut d = String::new();
                        while let Some(&dig) = chars.peek() {
                            if dig.is_ascii_digit() {
                                d.push(dig);
                                chars.next();
                            } else {
                                break;
                            }
                        }
                        if let Ok(delta) = d.parse::<isize>() {
                            num = if sign == '+' {
                                num + delta
                            } else {
                                (num - delta).max(1)
                            };
                        }
                    }
                    push_seg(seg, &num.to_string(), &mut l, &mut c, &mut r);
                    continue;
                }
                Some('N' | 'n') => {
                    push_seg(seg, &total.to_string(), &mut l, &mut c, &mut r);
                    continue;
                }
                Some('D' | 'd') => {
                    let s = ctx
                        .map(|x| x.date_str.clone())
                        .unwrap_or_else(|| current_date_time_strings().0);
                    push_seg(seg, &s, &mut l, &mut c, &mut r);
                    continue;
                }
                Some('T' | 't') => {
                    let s = ctx
                        .map(|x| x.time_str.clone())
                        .unwrap_or_else(|| current_date_time_strings().1);
                    push_seg(seg, &s, &mut l, &mut c, &mut r);
                    continue;
                }
                Some('F' | 'f') => {
                    if let Some(x) = ctx {
                        push_seg(seg, &x.file_name, &mut l, &mut c, &mut r);
                    }
                    continue;
                }
                Some('A' | 'a') => {
                    if let Some(x) = ctx {
                        push_seg(seg, &x.sheet_name, &mut l, &mut c, &mut r);
                    }
                    continue;
                }
                Some('Z' | 'z') => {
                    if let Some(x) = ctx {
                        push_seg(seg, &x.folder_path, &mut l, &mut c, &mut r);
                    }
                    continue;
                }
                Some('&') => {
                    push_seg(seg, "&", &mut l, &mut c, &mut r);
                    continue;
                }
                Some('"') => {
                    // 跳过 Excel 内联字体声明 &"微软雅黑,常规"
                    for q in chars.by_ref() {
                        if q == '"' {
                            break;
                        }
                    }
                    continue;
                }
                Some('K' | 'k') => {
                    // 跳过 6 位十六进制颜色 &KRRGGBB
                    for _ in 0..6 {
                        if chars.peek().is_some_and(|c| c.is_ascii_hexdigit()) {
                            chars.next();
                        } else {
                            break;
                        }
                    }
                    continue;
                }
                Some('B' | 'b' | 'I' | 'i' | 'U' | 'u' | 'E' | 'e' | 'S' | 's' | 'X' | 'x' | 'Y' | 'y') => {
                    // 跳过 Excel 内联样式切换码
                    continue;
                }
                Some(d) if d.is_ascii_digit() => {
                    // 跳过 Excel 字号设置 &12
                    while chars.peek().is_some_and(|c| c.is_ascii_digit()) {
                        chars.next();
                    }
                    continue;
                }
                Some(other) => {
                    let mut s = String::new();
                    s.push(other);
                    push_seg(seg, &s, &mut l, &mut c, &mut r);
                    continue;
                }
                None => break,
            }
        }
        let mut s = String::new();
        s.push(ch);
        push_seg(seg, &s, &mut l, &mut c, &mut r);
    }
    (l, c, r)
}

pub fn header_parts(text: &str, page: usize, total: usize) -> (String, String, String) {
    header_parts_with_ctx(text, page, total, None)
}

/// 带虚实线型的矢量直线指令（13 种 Excel 边框 + 趋势线 + 迷你图零线）
#[derive(Clone, Debug, PartialEq)]
pub struct StyledLine {
    pub x1: f32,
    pub y1: f32,
    pub x2: f32,
    pub y2: f32,
    pub width: f32,
    pub color: [u8; 3],
    pub dash: Vec<f32>,
}

/// 描边折线指令（折线图、散点连线、迷你图折线——绝不画成闭合实心色块）
#[derive(Clone, Debug, PartialEq)]
pub struct StrokePoly {
    pub pts: Vec<(f32, f32)>,
    pub width: f32,
    pub color: [u8; 3],
    pub dash: Vec<f32>,
}

/// 矢量水印绘制指令
#[derive(Clone, Debug, PartialEq)]
pub struct WatermarkOp {
    pub x: f32,
    pub y: f32,
    pub size: f32,
    pub text: String,
    pub color: [u8; 3],
    pub angle_deg: f32,
    pub opacity: f32,
}

/// 共享只读图片字节（零拷贝 `Arc<Vec<u8>>` 包装，支持与 `Vec<u8>` / `[u8]` 零摩擦对比和切片解引用）
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SharedImageBytes(pub std::sync::Arc<Vec<u8>>);

impl SharedImageBytes {
    #[inline]
    pub fn from_arc(arc: std::sync::Arc<Vec<u8>>) -> Self {
        Self(arc)
    }

    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        self.0.as_slice()
    }
}

impl std::ops::Deref for SharedImageBytes {
    type Target = [u8];
    #[inline]
    fn deref(&self) -> &[u8] {
        self.0.as_slice()
    }
}

impl AsRef<[u8]> for SharedImageBytes {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.0.as_slice()
    }
}

impl PartialEq<Vec<u8>> for SharedImageBytes {
    #[inline]
    fn eq(&self, other: &Vec<u8>) -> bool {
        self.0.as_slice() == other.as_slice()
    }
}

impl PartialEq<[u8]> for SharedImageBytes {
    #[inline]
    fn eq(&self, other: &[u8]) -> bool {
        self.0.as_slice() == other
    }
}

/// 与 `Out::images` 一一对应的图片裁剪、旋转与翻转参数。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PrintImageTransform {
    /// Destination page clip, independent of the source crop and rotation.
    pub clip: Option<[f32; 4]>,
    pub crop: [f32; 4],
    pub rot_deg: f32,
    pub flip_h: bool,
    pub flip_v: bool,
}

/// 页面绘制指令（预览、PDF 与原生 GDI 硬件打印 100% 共用）
#[derive(Default)]
pub struct Out {
    pub rects: Vec<(f32, f32, f32, f32, [u8; 3])>,
    pub alpha_rects: Vec<(f32, f32, f32, f32, [u8; 3], f32)>,
    pub lines: Vec<(f32, f32, f32, f32, f32, [u8; 3])>,
    pub styled_lines: Vec<StyledLine>,
    pub texts: Vec<TextOp>,
    /// Sheet text laid out before floating objects. Object labels stay above pictures.
    pub text_before_pictures: usize,
    /// 图片：(x, y, w, h, 名字, 原始字节共享引用, 扩展名)
    pub images: Vec<(f32, f32, f32, f32, String, SharedImageBytes, String)>,
    /// 与 `images` 一一对应的裁剪比例 `[l, t, r, b]`、顺时针旋转角度（度）与水平/垂直翻转
    pub image_transforms: Vec<PrintImageTransform>,
    /// 填充多边形（饼图扇区、面积图、填充雷达、条件格式图标形状）
    pub polys: Vec<(Vec<(f32, f32)>, [u8; 3])>,
    /// 描边折线（折线图、散点连线、迷你图折线）
    pub stroke_polys: Vec<StrokePoly>,
    /// 半透明水印层
    pub watermarks: Vec<WatermarkOp>,
    pub metric: Option<std::sync::Arc<dyn Fn(char, f32) -> f32 + Send + Sync>>,
    pub vmetric: Option<std::sync::Arc<dyn Fn(f32) -> (f32, f32) + Send + Sync>>,
}

impl Out {
    fn tw(&self, s: &str, size: f32) -> f32 {
        match &self.metric {
            Some(f) => s.chars().map(|c| f(c, size)).sum(),
            None => display::text_width(s, size),
        }
    }
}

#[derive(Clone, Debug)]
pub struct TextOp {
    pub x: f32,
    /// Horizontal advance reserved by cell layout (in points). A wider output
    /// font must fit this advance so the clip cannot remove trailing digits.
    pub layout_width: Option<f32>,
    pub baseline: f32,
    pub size: f32,
    pub text: String,
    pub color: [u8; 3],
    pub bold: bool,
    pub italic: bool,
    pub rotation: f32,
    pub underline: bool,
    pub double_underline: bool,
    pub strikethrough: bool,
    /// 可选裁剪框 `[x, y_bottom, w, h]`（PDF 坐标系）
    pub clip: Option<[f32; 4]>,
    pub alpha: f32,
}

impl TextOp {
    #[allow(clippy::too_many_arguments)]
    pub fn simple(
        x: f32,
        baseline: f32,
        size: f32,
        text: String,
        color: [u8; 3],
        bold: bool,
        italic: bool,
        rotation: f32,
    ) -> Self {
        Self {
            x,
            layout_width: None,
            baseline,
            size,
            text,
            color,
            bold,
            italic,
            rotation,
            underline: false,
            double_underline: false,
            strikethrough: false,
            clip: None,
            alpha: 1.0,
        }
    }
}

/// 跨帧/跨页复用的工作表打印渲染预计算缓存（拥有态 `'static`，可安全驻留在 UI 预览缓存中）：
/// 整表共享同一份条件格式统计 `CfStats`、合并索引、迷你图锚点表、条件格式公式 AST、页眉上下文与可见批注键，
/// 避免预览翻页、缩略图、对开页或缓存淘汰后逐页重复扫描全表条件格式统计。
const MEDIA_CACHE_MAX_BYTES: usize = 64 * 1024 * 1024;
const MEDIA_PART_MAX_BYTES: usize = 64 * 1024 * 1024;

fn empty_image_bytes() -> SharedImageBytes {
    static EMPTY: std::sync::OnceLock<std::sync::Arc<Vec<u8>>> = std::sync::OnceLock::new();
    SharedImageBytes::from_arc(EMPTY.get_or_init(|| std::sync::Arc::new(Vec::new())).clone())
}

pub struct SheetRenderCache {
    stats: Option<crate::cf::CfStats>,
    spark_anchors: std::collections::HashMap<(u32, u32), usize>,
    merges: crate::merges::MergeIndex,
    formulas: crate::formula::RuleFormulas,
    hdr_ctx: HeaderContext,
    /// 按 `(row, col)` 排好序且过滤掉隐藏行列的批注/线程键缓存（多页打印只构建一次）。
    comment_keys: Option<Vec<crate::model::CellRef>>,
    /// 复用打开的源包 ZIP 句柄与内存字节缓存，避免逐张图片重开 `File::open` + 解析整个中央目录。
    media_source: Option<std::path::PathBuf>,
    media_archive_opened: bool,
    /// Part names that stand for more than one picture; worked out when first needed.
    clashing_parts: Option<std::collections::HashSet<String>>,
    media_archive: Option<crate::pic::MediaZipSource>,
    media_cache: std::collections::HashMap<String, std::sync::Arc<Vec<u8>>>,
    media_cache_bytes: usize,
    /// (bounds, index, maximum end row up through this entry) sorted by first row.
    pics_by_row: Vec<(PrintRect, usize, u32)>,
    charts_by_row: Vec<(u32, usize)>,
    textboxes_by_row: Vec<(u32, usize)>,
    obj_counts: (usize, usize, usize, usize),
    #[cfg(test)]
    pub media_archive_opens: usize,
}

impl SheetRenderCache {
    pub fn new(wb: &Workbook, sheet_idx: usize) -> Self {
        let sheet = wb.sheet(sheet_idx);
        let stats = (!sheet.cf.blocks.is_empty()).then(|| {
            let mut stats = crate::cf::CfStats::default();
            crate::cf::compute_stats(&sheet.cf, sheet, &mut stats);
            stats
        });
        let mut merges = crate::merges::MergeIndex::default();
        merges.refresh(&sheet.merges);
        let mut cache = Self {
            stats,
            spark_anchors: sheet
                .sparklines
                .iter()
                .enumerate()
                .map(|(i, sp)| ((sp.r, sp.c), i))
                .collect(),
            merges,
            formulas: Default::default(),
            hdr_ctx: HeaderContext::for_workbook(wb, sheet_idx),
            comment_keys: None,
            media_source: None,
            media_archive_opened: false,
            media_archive: None,
            media_cache: std::collections::HashMap::new(),
            media_cache_bytes: 0,
            pics_by_row: Vec::new(),
            charts_by_row: Vec::new(),
            textboxes_by_row: Vec::new(),
            obj_counts: (usize::MAX, usize::MAX, usize::MAX, usize::MAX),
            clashing_parts: None,
            #[cfg(test)]
            media_archive_opens: 0,
        };
        cache.ensure_object_buckets(sheet);
        cache
    }

    fn ensure_object_buckets(&mut self, sheet: &Sheet) {
        let counts = (sheet.pictures.len(), sheet.charts.len(), sheet.textboxes.len(), sheet.display_shapes.len());
        if self.obj_counts == counts {
            return;
        }
        self.obj_counts = counts;
        self.clashing_parts = None;
        self.pics_by_row.clear();
        self.pics_by_row.extend(sheet.pictures.iter().enumerate()
            .map(|(i, p)| (p.bounding_cells_on_sheet(sheet), i, 0)));
        self.pics_by_row.sort_unstable_by_key(|&(bounds, i, _)| (bounds.0, i));
        let mut last_row = 0;
        for (bounds, _, through) in &mut self.pics_by_row {
            last_row = last_row.max(bounds.2);
            *through = last_row;
        }
        self.charts_by_row.clear();
        self.charts_by_row.extend(
            sheet
                .charts
                .iter()
                .enumerate()
                .map(|(i, ch)| (ch.anchor.0, i)),
        );
        self.charts_by_row.sort_unstable_by_key(|&(r, i)| (r, i));
        self.textboxes_by_row.clear();
        self.textboxes_by_row.extend(
            sheet
                .textboxes
                .iter()
                .enumerate()
                .map(|(i, tb)| (tb.from.2, i)),
        );
        self.textboxes_by_row.extend(sheet.display_shapes.iter().enumerate()
            .map(|(i, d)| (d.from.2, sheet.textboxes.len() + i)));
        self.textboxes_by_row.sort_unstable_by_key(|&(r, i)| (r, i));
    }

    /// The resource name of a picture in the exported document. Sheets merged from several books
    /// can each bring their own `xl/media/image1.png`, so when one part name stands for different
    /// pictures in this workbook, those held in memory are told apart by their content.
    fn picture_name(&mut self, wb: &Workbook, source: Option<&Path>, pic: &crate::pic::Picture) -> String {
        let mut name = pdf_picture_xobject_name(pic);
        let Some(data) = pic.data.as_ref().filter(|_| !pic.part.is_empty()) else {
            return name;
        };
        if self.clashing_parts.is_none() {
            self.clashing_parts = Some(self.find_clashing_parts(wb, source));
        }
        if self.clashing_parts.as_ref().is_some_and(|parts| parts.contains(&pic.part)) {
            use std::fmt::Write as _;
            name.push('m');
            for b in &crate::pic::MediaDigest::of_arc(data).sha256[..12] {
                let _ = write!(&mut name, "{b:02x}");
            }
        }
        name
    }

    fn find_clashing_parts(
        &mut self,
        wb: &Workbook,
        source: Option<&Path>,
    ) -> std::collections::HashSet<String> {
        use std::sync::Arc;
        // Per part: the first picture held in memory, whether another one differs from it, and
        // whether some picture still reads the part from the file.
        let mut seen: std::collections::HashMap<&str, (Option<&Arc<Vec<u8>>>, bool, bool)> =
            Default::default();
        for pic in wb.sheets.iter().flat_map(|sheet| sheet.pictures.iter()) {
            if pic.part.is_empty() {
                continue;
            }
            let entry = seen.entry(pic.part.as_str()).or_default();
            match (&pic.data, entry.0) {
                (None, _) => entry.2 = true,
                (Some(data), None) => entry.0 = Some(data),
                (Some(data), Some(first)) => {
                    entry.1 |= !Arc::ptr_eq(data, first)
                        && (data.len() != first.len()
                            || crate::pic::MediaDigest::of_arc(data)
                                != crate::pic::MediaDigest::of_arc(first));
                }
            }
        }
        let mut clashing = std::collections::HashSet::new();
        for (part, (first, differs, from_file)) in seen {
            let Some(first) = first else { continue };
            if differs
                || (from_file
                    && self
                        .load_media(wb, source, part)
                        .is_some_and(|stored| stored.as_slice() != first.as_slice()))
            {
                clashing.insert(part.to_owned());
            }
        }
        clashing
    }

    fn load_media(
        &mut self,
        wb: &Workbook,
        source: Option<&Path>,
        part: &str,
    ) -> Option<std::sync::Arc<Vec<u8>>> {
        if let Some(hit) = self.media_cache.get(part) {
            return Some(std::sync::Arc::clone(hit));
        }
        if !self.media_archive_opened || self.media_source.as_deref() != source {
            self.media_source = source.map(Path::to_path_buf);
            self.media_archive_opened = true;
            // 若显式传入不同于 `wb.path` 的明文包路径（且无 office_source/decrypted），优先读取传入路径；
            // 否则统一通过 `wb.open_media_zip_source()` 支持加密 `.xlsx`（解密缓存/OLE）与 `office_source` 归一化包。
            let prefer_explicit_source = source.is_some()
                && source != wb.path.as_deref()
                && wb.office_source.is_none()
                && wb.decrypted.is_none();
            self.media_archive = if prefer_explicit_source {
                source
                    .and_then(crate::pic::MediaZipSource::open_file)
                    .or_else(|| wb.open_media_zip_source())
            } else {
                wb.open_media_zip_source()
                    .or_else(|| source.and_then(crate::pic::MediaZipSource::open_file))
            };
            self.media_cache.clear();
            self.media_cache_bytes = 0;
            #[cfg(test)]
            {
                self.media_archive_opens += 1;
            }
        }
        let raw = self.media_archive.as_mut()?.read_part(part, MEDIA_PART_MAX_BYTES)?;
        let len = raw.len();
        let arc = std::sync::Arc::new(raw);
        if len <= MEDIA_CACHE_MAX_BYTES {
            if self.media_cache_bytes.saturating_add(len) > MEDIA_CACHE_MAX_BYTES {
                self.media_cache.clear();
                self.media_cache_bytes = 0;
            }
            self.media_cache.insert(part.to_owned(), std::sync::Arc::clone(&arc));
            self.media_cache_bytes = self.media_cache_bytes.saturating_add(len);
        }
        Some(arc)
    }

    pub fn page_ops(
        &mut self,
        wb: &Workbook,
        sheet_idx: usize,
        layout: &Layout,
        page_index: usize,
        source: Option<&Path>,
    ) -> Out {
        self.page_ops_metrics(wb, sheet_idx, layout, page_index, source, None, None)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn page_ops_metrics(
        &mut self,
        wb: &Workbook,
        sheet_idx: usize,
        layout: &Layout,
        page_index: usize,
        source: Option<&Path>,
        metric: Option<std::sync::Arc<dyn Fn(char, f32) -> f32 + Send + Sync>>,
        vmetric: Option<std::sync::Arc<dyn Fn(f32) -> (f32, f32) + Send + Sync>>,
    ) -> Out {
        let mut calc = None;
        let mut state = PageState {
            cache: self,
            calc: &mut calc,
            skip_image_bytes: None,
            last_col: 0,
            pattern_clip: [0.0; 4],
        };
        render_page(
            wb,
            sheet_idx,
            layout,
            page_index,
            source,
            metric,
            vmetric,
            &mut state,
        )
    }

    fn visible_comment_keys(&mut self, sheet: &Sheet) -> &[crate::model::CellRef] {
        self.comment_keys.get_or_insert_with(|| {
            let mut keys: Vec<crate::model::CellRef> =
                Vec::with_capacity(sheet.notes.len() + sheet.threads.len());
            keys.extend(sheet.notes.keys().copied());
            keys.extend(sheet.threads.keys().copied());
            keys.sort_unstable_by_key(|k| (k.row, k.col));
            keys.dedup();
            keys.retain(|k| {
                !sheet.hidden_rows.contains(&k.row)
                    && !sheet.hidden_rows_user.contains(&k.row)
                    && !sheet.hidden_cols.contains(&k.col)
            });
            keys
        })
    }
}

struct PageState<'c, 'a> {
    cache: &'c mut SheetRenderCache,
    calc: &'c mut Option<crate::formula::Calc<'a>>,
    /// PDF 导出时跳过已内嵌图片 XObject 的字节读取/克隆。
    skip_image_bytes: Option<&'c dyn Fn(&str) -> bool>,
    /// 跨列居中最多借用到哪一列，下一页的空格不算。
    last_col: u32,
    pattern_clip: [f32; 4],
}

impl<'c, 'a> PageState<'c, 'a> {
    #[inline]
    fn calc_mut(&mut self, wb: &'a Workbook) -> &mut crate::formula::Calc<'a> {
        self.calc
            .get_or_insert_with(|| crate::formula::Calc::new(wb))
    }

    fn visible_comment_keys(&mut self, sheet: &Sheet) -> &[crate::model::CellRef] {
        self.cache.visible_comment_keys(sheet)
    }
}

/// 单元格首行基线的位置（PDF 坐标，y 向上；`top` 是下边、`top + ch` 是上边）。
pub fn cell_baseline(
    valign: u8,
    top: f32,
    ch: f32,
    total_h: f32,
    line_h: f32,
    asc: f32,
    desc: f32,
) -> f32 {
    let bottom = top + ch;
    match valign {
        0 => bottom - asc,
        1 => bottom - (ch - total_h) / 2.0 - asc,
        _ => top + desc + (total_h - line_h),
    }
}

#[inline]
fn bw_color(rgb: [u8; 3], bw: bool) -> [u8; 3] {
    if !bw {
        return rgb;
    }
    let lum = (rgb[0] as u32 * 299 + rgb[1] as u32 * 587 + rgb[2] as u32 * 114) / 1000;
    if lum > 220 { [255, 255, 255] } else { [0, 0, 0] }
}

/// 文字落在白纸上的颜色。黑白打印的文字一律为黑；草稿省去底色后，原来衬在底色上的浅色字改黑，
/// 否则白字深底的金额会从纸面上消失。没有底色的浅色字是用户自己的选择，照原样输出。
fn ink_color(rgb: [u8; 3], bw: bool, fill_dropped: bool) -> [u8; 3] {
    let lum = (rgb[0] as u32 * 299 + rgb[1] as u32 * 587 + rgb[2] as u32 * 114) / 1000;
    if bw || (fill_dropped && lum > 150) { [0; 3] } else { rgb }
}

/// 旋转文字在单元格内最多能有多长。
fn rotated_room(degrees: f32, size: f32, cw: f32, ch: f32) -> f32 {
    let (sin, cos) = degrees.to_radians().sin_cos();
    let (sin, cos, height) = (sin.abs(), cos.abs(), size * 0.75);
    let along = |space: f32, unit: f32, across: f32| {
        if unit < 1e-3 { f32::INFINITY } else { (space - height * across) / unit }
    };
    along(cw, cos, sin).min(along(ch, sin, cos)).max(0.0)
}

/// 右侧到 `last_col` 为止，连续的空白跨列居中格一共有多宽（未缩放的像素）。
fn blank_span_right(wb: &Workbook, sheet: &Sheet, r: u32, c: u32, last_col: u32) -> f32 {
    (c + 1..=last_col.min(c.saturating_add(32)))
        .take_while(|&next| {
            sheet.get(r, next).is_none_or(|cell| cell.is_blank())
                && wb.styles.get(sheet.style_of(r, next)).halign == 4
        })
        .map(|next| col_w(sheet, next))
        .sum()
}

/// 数值在 `room` 内的写法：常规格式先少写几位小数或改用科学计数，仍放不下就填井号。
fn fitted_number(
    wb: &Workbook,
    value: &crate::model::Value,
    format: &str,
    text: &str,
    room: f32,
    width: impl Fn(&str) -> f32,
) -> String {
    if let crate::model::Value::Number(n) = value
        && n.is_finite()
        && crate::style::format_uses_general_for_number(format, *n)
    {
        for cap in (1..text.chars().count()).rev() {
            let short = crate::style::format_value_in_fit(wb.date_system, value, format, cap);
            if width(&short) <= room {
                return short;
            }
        }
    }
    "#".repeat(((room / width("#").max(0.1)).floor() as usize).clamp(1, 255))
}

/// 按全部 13 种 OOXML 边框样式发射矢量直线（实线/粗线/细发丝/双平行线/虚线/点线/点划线）
#[allow(clippy::too_many_arguments)]
fn emit_border_line(
    x1: f32,
    y1: f32,
    x2: f32,
    y2: f32,
    style: u8,
    color: [u8; 3],
    scale: f32,
    bw: bool,
    out: &mut Out,
) {
    if style == 0 {
        return;
    }
    let col = bw_color(color, bw);
    let sc = scale.clamp(0.4, 2.0);
    match style {
        1 => out.lines.push((x1, y1, x2, y2, 0.75 * sc, col)), // thin
        2 => out.lines.push((x1, y1, x2, y2, 1.45 * sc, col)), // medium
        3 => out.lines.push((x1, y1, x2, y2, 2.2 * sc, col)),  // thick
        4 => {
            // double：两条平行细线
            let dx = x2 - x1;
            let dy = y2 - y1;
            let len = (dx * dx + dy * dy).sqrt().max(1e-3);
            let nx = -dy / len * 0.85 * sc;
            let ny = dx / len * 0.85 * sc;
            out.lines
                .push((x1 + nx, y1 + ny, x2 + nx, y2 + ny, 0.55 * sc, col));
            out.lines
                .push((x1 - nx, y1 - ny, x2 - nx, y2 - ny, 0.55 * sc, col));
        }
        7 => out.lines.push((x1, y1, x2, y2, 0.4 * sc, col)), // hair
        5 => out.styled_lines.push(StyledLine {
            x1,
            y1,
            x2,
            y2,
            width: 0.75 * sc,
            color: col,
            dash: vec![3.6 * sc, 2.0 * sc],
        }),
        6 => out.styled_lines.push(StyledLine {
            x1,
            y1,
            x2,
            y2,
            width: 0.75 * sc,
            color: col,
            dash: vec![1.0 * sc, 1.5 * sc],
        }),
        8 => out.styled_lines.push(StyledLine {
            x1,
            y1,
            x2,
            y2,
            width: 0.75 * sc,
            color: col,
            dash: vec![4.0 * sc, 1.8 * sc, 1.0 * sc, 1.8 * sc],
        }),
        9 => out.styled_lines.push(StyledLine {
            x1,
            y1,
            x2,
            y2,
            width: 0.75 * sc,
            color: col,
            dash: vec![4.0 * sc, 1.5 * sc, 1.0 * sc, 1.5 * sc, 1.0 * sc, 1.5 * sc],
        }),
        10 => out.styled_lines.push(StyledLine {
            x1,
            y1,
            x2,
            y2,
            width: 1.45 * sc,
            color: col,
            dash: vec![4.5 * sc, 2.2 * sc],
        }),
        11 => out.styled_lines.push(StyledLine {
            x1,
            y1,
            x2,
            y2,
            width: 1.45 * sc,
            color: col,
            dash: vec![5.0 * sc, 2.0 * sc, 1.4 * sc, 2.0 * sc],
        }),
        12 => out.styled_lines.push(StyledLine {
            x1,
            y1,
            x2,
            y2,
            width: 1.45 * sc,
            color: col,
            dash: vec![5.0 * sc, 1.8 * sc, 1.4 * sc, 1.8 * sc, 1.4 * sc, 1.8 * sc],
        }),
        13 => out.styled_lines.push(StyledLine {
            x1,
            y1,
            x2,
            y2,
            width: 1.25 * sc,
            color: col,
            dash: vec![4.5 * sc, 1.8 * sc, 1.2 * sc, 1.8 * sc],
        }),
        _ => out.lines.push((x1, y1, x2, y2, 0.75 * sc, col)),
    }
}

/// 矢量绘制条件格式图标集（交通灯/方向箭头/旗帜/星标/符号，红绿方向严格符合 Excel：高档绿、低档红）
fn draw_cf_icon(
    icon: IconMark,
    cx: f32,
    cy: f32,
    rad: f32,
    bw: bool,
    out: &mut Out,
) {
    let levels = icon.levels.max(2);
    let ratio = icon.idx as f32 / (levels - 1) as f32;
    let col = if bw {
        if ratio >= 0.66 {
            [40, 40, 40]
        } else if ratio >= 0.33 {
            [120, 120, 120]
        } else {
            [185, 185, 185]
        }
    } else if ratio >= 0.66 {
        [34, 154, 78] // 高档绿
    } else if ratio >= 0.33 {
        [234, 170, 24] // 中档黄
    } else {
        [217, 63, 56] // 低档红
    };
    match icon.style {
        IconStyle::Arrows => {
            // 上/平/下矢量三角箭头
            let pts = if ratio >= 0.66 {
                vec![
                    (cx, cy + rad),
                    (cx + rad * 0.85, cy - rad * 0.65),
                    (cx - rad * 0.85, cy - rad * 0.65),
                ]
            } else if ratio >= 0.33 {
                vec![
                    (cx + rad, cy),
                    (cx - rad * 0.65, cy + rad * 0.8),
                    (cx - rad * 0.65, cy - rad * 0.8),
                ]
            } else {
                vec![
                    (cx, cy - rad),
                    (cx + rad * 0.85, cy + rad * 0.65),
                    (cx - rad * 0.85, cy + rad * 0.65),
                ]
            };
            out.polys.push((pts, col));
        }
        IconStyle::Flags => {
            out.lines
                .push((cx - rad * 0.5, cy - rad, cx - rad * 0.5, cy + rad, 0.8, [70, 70, 70]));
            out.polys.push((
                vec![
                    (cx - rad * 0.5, cy + rad),
                    (cx + rad * 0.85, cy + rad * 0.45),
                    (cx - rad * 0.5, cy - rad * 0.05),
                ],
                col,
            ));
        }
        IconStyle::Rating => {
            // 柱状信号格
            let bars = 4usize;
            let filled = ((ratio * bars as f32).round() as usize).clamp(1, bars);
            let bw_bar = (rad * 2.0) / (bars as f32 * 1.4);
            for i in 0..bars {
                let bx = cx - rad + i as f32 * bw_bar * 1.4;
                let bh = rad * 2.0 * (i as f32 + 1.0) / bars as f32;
                let c = if i < filled { col } else { [215, 220, 226] };
                out.rects.push((bx, cy - rad, bw_bar, bh, c));
            }
        }
        _ => {
            // TrafficLights / Signs / Symbols：12 边形矢量圆点
            let mut pts = Vec::with_capacity(12);
            for i in 0..12 {
                let a = i as f32 * std::f32::consts::TAU / 12.0;
                pts.push((cx + rad * a.cos(), cy + rad * a.sin()));
            }
            out.polys.push((pts, col));
        }
    }
}

/// 矢量绘制单元格迷你图（折线 / 柱形 / 盈亏，含零轴与高/低/首/末/负点高亮）
#[allow(clippy::too_many_arguments)]
fn draw_sparkline(
    wb: &Workbook,
    sheet_idx: usize,
    sp: &crate::sparkline::Sparkline,
    x: f32,
    y_bot: f32,
    w: f32,
    h: f32,
    bw: bool,
    out: &mut Out,
) {
    let vals = crate::sparkline::values(wb, sheet_idx, sp);
    let n = vals.len();
    if n == 0 || w < 8.0 || h < 6.0 {
        return;
    }
    let nums: Vec<f64> = vals.iter().flatten().copied().filter(|v| v.is_finite()).collect();
    if nums.is_empty() {
        return;
    }
    let mut vmin = nums.iter().copied().fold(f64::INFINITY, f64::min);
    let mut vmax = nums.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    if matches!(sp.kind, SparkKind::Column | SparkKind::WinLoss) || (sp.empty == EmptyAs::Zero && vals.iter().any(Option::is_none)) {
        vmin = vmin.min(0.0);
        vmax = vmax.max(0.0);
    }
    let span = (vmax - vmin).max(1e-9);
    let pad = 2.0f32;
    let ix = x + pad;
    let iy = y_bot + pad;
    let iw = (w - pad * 2.0).max(2.0);
    let ih = (h - pad * 2.0).max(2.0);
    let main_col = bw_color(sp.color, bw);
    let neg_col = if bw { [120, 120, 120] } else { [217, 63, 56] };
    let hi_col = if bw { [0, 0, 0] } else { [22, 163, 74] };
    let lo_col = if bw { [100, 100, 100] } else { [234, 88, 12] };

    let zero_y = iy + ih * ((0.0 - vmin) / span).clamp(0.0, 1.0) as f32;
    let mid_y = iy + ih * 0.5;
    if sp.axis {
        let axis_y = match sp.kind {
            SparkKind::WinLoss => Some(mid_y),
            SparkKind::Column => Some(zero_y),
            SparkKind::Line => (vmin <= 0.0 && vmax >= 0.0).then_some(zero_y),
        };
        if let Some(ay) = axis_y {
            out.lines.push((ix, ay, ix + iw, ay, 0.4, [150, 150, 150]));
        }
    }

    let (hi_idx, lo_idx) = {
        let mut hi = (0usize, f64::NEG_INFINITY);
        let mut lo = (0usize, f64::INFINITY);
        for (i, v) in vals.iter().enumerate() {
            if let Some(val) = v.filter(|x| x.is_finite()) {
                if val > hi.1 {
                    hi = (i, val);
                }
                if val < lo.1 {
                    lo = (i, val);
                }
            }
        }
        (hi.0, lo.0)
    };

    match sp.kind {
        SparkKind::Line => {
            let step = if n > 1 { iw / (n - 1) as f32 } else { 0.0 };
            let mut seg: Vec<(f32, f32)> = Vec::new();
            for (i, v_opt) in vals.iter().enumerate() {
                let eff = match v_opt {
                    Some(v) if v.is_finite() => Some(*v),
                    _ => match sp.empty {
                        EmptyAs::Zero => Some(0.0),
                        EmptyAs::Connect => None,
                        EmptyAs::Gap => {
                            if seg.len() >= 2 {
                                out.stroke_polys.push(StrokePoly {
                                    pts: std::mem::take(&mut seg),
                                    width: 0.9,
                                    color: main_col,
                                    dash: Vec::new(),
                                });
                            } else {
                                seg.clear();
                            }
                            None
                        }
                    },
                };
                if let Some(v) = eff {
                    let px = ix + step * i as f32;
                    let py = iy + ih * ((v - vmin) / span) as f32;
                    seg.push((px, py));
                    let marker_col = if sp.high && i == hi_idx {
                        Some(hi_col)
                    } else if sp.low && i == lo_idx {
                        Some(lo_col)
                    } else if sp.negative && v < 0.0 {
                        Some(neg_col)
                    } else if (sp.first && i == 0) || (sp.last && i + 1 == n) || sp.markers {
                        Some(main_col)
                    } else {
                        None
                    };
                    if let Some(mc) = marker_col {
                        out.rects.push((px - 1.2, py - 1.2, 2.4, 2.4, mc));
                    }
                }
            }
            if seg.len() >= 2 {
                out.stroke_polys.push(StrokePoly {
                    pts: seg,
                    width: 0.9,
                    color: main_col,
                    dash: Vec::new(),
                });
            }
        }
        SparkKind::Column | SparkKind::WinLoss => {
            let slot = iw / n as f32;
            let bw_bar = (slot * 0.72).max(1.0);
            for (i, v_opt) in vals.iter().enumerate() {
                let v = match v_opt {
                    Some(v) if v.is_finite() => *v,
                    _ if sp.empty == EmptyAs::Zero => 0.0,
                    _ => continue,
                };
                let bx = ix + i as f32 * slot + (slot - bw_bar) * 0.5;
                let col = if sp.high && i == hi_idx {
                    hi_col
                } else if sp.low && i == lo_idx {
                    lo_col
                } else if (sp.negative || sp.kind == SparkKind::WinLoss) && v < 0.0 {
                    neg_col
                } else {
                    main_col
                };
                if sp.kind == SparkKind::WinLoss {
                    let hh = ih * 0.42;
                    if v > 0.0 {
                        out.rects.push((bx, mid_y, bw_bar, hh, col));
                    } else if v < 0.0 {
                        out.rects.push((bx, mid_y - hh, bw_bar, hh, col));
                    }
                } else {
                    let py = iy + ih * ((v - vmin) / span) as f32;
                    let (y0, hh) = if py >= zero_y {
                        (zero_y, (py - zero_y).max(0.6))
                    } else {
                        (py, (zero_y - py).max(0.6))
                    };
                    out.rects.push((bx, y0, bw_bar, hh, col));
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_cell<'a>(
    wb: &'a Workbook,
    sheet: &Sheet,
    si: usize,
    setup: &PageSetup,
    state: &mut PageState<'_, 'a>,
    r: u32,
    c: u32,
    x: f32,
    y_bottom: f32,
    w: f32,
    h: f32,
    px: f32,
    scale: f32,
    out: &mut Out,
) {
    let merge = state.cache.merges.at(r, c);
    if merge.is_some_and(|(top, left, _, _)| (top, left) != (r, c)) {
        return;
    }
    let overlay = state.cache.stats.as_ref().map(|st| {
        let formulas = &mut state.cache.formulas;
        let calc = &mut *state.calc;
        crate::cf::overlay_at_with_eval_in(
            &sheet.cf,
            st,
            sheet,
            r,
            c,
            |f, r0, c0| {
                formulas
                    .shifted(f, r0, c0)
                    .ok()
                    .map(|node| {
                        let calc = calc.get_or_insert_with(|| crate::formula::Calc::new(wb));
                        fvalue_to_value(calc.eval_node_at(&node, si, (r, c)))
                    })
            },
            wb.date_system,
        )
    });
    let mut eff: Option<crate::model::Value> = None;
    if let Some(cell) = sheet.get(r, c)
        && cell.value.is_empty()
        && cell.formula.is_some()
    {
        eff = Some(fvalue_to_value(state.calc_mut(wb).cell_value(si, r, c)));
    }
    let cap = {
        let c2 = merge.map(|(_, _, _, c2)| c2).unwrap_or(c);
        let px_w: f32 = (c..=c2).map(|cc| col_w(sheet, cc)).sum();
        (((px_w - 5.0) / 8.0).floor().max(1.0)) as usize
    };
    let spark = state
        .cache
        .spark_anchors
        .get(&(r, c))
        .map(|&i| &sheet.sparklines[i]);
    let Some(mut view) = display::view_with_merge(
        wb,
        sheet,
        r,
        c,
        overlay.as_ref(),
        eff.as_ref(),
        Some(cap),
        merge,
        display::pivot_visual_at(wb, Some(si), r, c),
    ) else {
        // 空单元格也可能有迷你图
        if let Some(sp) = spark.filter(|_| !setup.draft) {
            draw_sparkline(wb, si, sp, x, y_bottom, w, h, setup.black_and_white, out);
        }
        return;
    };
    let (mut cw, mut ch) = (w, h);
    if let Some((r1, c1, r2, c2)) = view.merge
        && (r1, c1) == (r, c)
    {
        cw = (c1..=c2).map(|cc| col_w(sheet, cc) * px).sum();
        ch = (r1..=r2).map(|rr| row_h(sheet, rr) * px).sum();
    }
    // 修复 P0 合并格反向绘制 bug：PDF y 向上，y_bottom 是首行底边，首行顶边是 y_bottom + h，
    // 跨多行合并格必须向下延伸，底边 = (y_bottom + h) - ch = y_bottom + h - ch！
    let box_bottom = y_bottom + h - ch;
    if !setup.draft && !wb.cell_images.is_empty()
        && let Some(source) = sheet.formula_of(r, c)
        && let Some(spec) = crate::cell_images::resolve(wb, si, r, c, source)
        && !spec.remote
        && let Some(asset) = wb.cell_images.get(&spec.source)
    {
        let fit = (cw / asset.width.max(1) as f32).min(ch / asset.height.max(1) as f32);
        let (iw, ih) = (asset.width as f32 * fit, asset.height as f32 * fit);
        let id = spec.source.bytes().map(|b| format!("{b:02x}")).collect::<String>();
        let name = format!("ImCell{id}");
        let bytes = if state.skip_image_bytes.is_some_and(|f| f(&name)) {
            empty_image_bytes()
        } else {
            SharedImageBytes::from_arc(crate::picture_origin::strip_shared(&asset.data))
        };
        out.images.push((
            x + (cw - iw) / 2.,
            box_bottom + (ch - ih) / 2.,
            iw,
            ih,
            name,
            bytes,
            asset.ext.clone(),
        ));
        out.image_transforms.push(PrintImageTransform::default());
        view.text.clear();
    }

    let shown = eff.or_else(|| sheet.get_view(r, c).map(|cell| cell.value().into_owned()));
    let across = if view.merge.is_none() && wb.styles.get(sheet.style_of(r, c)).halign == 4 {
        blank_span_right(wb, sheet, r, c, state.last_col) * px
    } else {
        0.0
    };
    draw_view(
        wb, sheet, si, setup, r, c, x, box_bottom, cw, ch, scale, &view, shown.as_ref(), across,
        spark, state.pattern_clip, out,
    );
    if let Some(collapsed) = printed_drill_button(wb, si, r, c) {
        // The report leaves two indent levels in front of the label for this button.
        let level = 3.0 * display::char_width('0', (view.size * scale).max(3.0));
        let side = (ch * 0.55).clamp(4.0 * scale, 8.0 * scale).max(2.0);
        let left = x + 2.0 * scale + f32::from(view.indent.saturating_sub(2)) * level + (2.0 * level - side).max(0.0) * 0.5;
        let bottom = box_bottom + (ch - side) * 0.5;
        let (right, up) = (left + side, bottom + side);
        let ink = bw_color([90, 90, 90], setup.black_and_white);
        for (x1, y1, x2, y2) in [(left, bottom, right, bottom), (left, up, right, up), (left, bottom, left, up), (right, bottom, right, up)] {
            out.lines.push((x1, y1, x2, y2, 0.5, ink));
        }
        let (mx, my, arm) = (left + side * 0.5, bottom + side * 0.5, side * 0.27);
        out.lines.push((mx - arm, my, mx + arm, my, 0.7, ink));
        if collapsed {
            out.lines.push((mx, my - arm, mx, my + arm, 0.7, ink));
        }
    }
}

/// The expand/collapse button of a cell when its report prints them: `Some(true)` for "+".
fn printed_drill_button(wb: &Workbook, si: usize, r: u32, c: u32) -> Option<bool> {
    let model = wb.pivots.iter()
        .find(|p| p.options.print_drill && p.options.show_drill && p.contains_cell(si, r, c))?;
    let buttons = &model.last_meta.collapse_buttons;
    let first = buttons.partition_point(|b| b.row < r);
    buttons[first..].iter().take_while(|b| b.row == r).find(|b| b.col == c).map(|b| b.collapsed)
}

/// Labels of the groups that began on an earlier page, as `(label row, column)`. They are
/// printed again in the first row `r` of the page, where the report itself has blank cells.
fn repeated_row_labels(wb: &Workbook, si: usize, r: u32) -> Vec<(u32, u32)> {
    use crate::pivot_engine::{ReportLayout, ValuesAxis};
    let mut out = Vec::new();
    for model in wb.pivots.iter().filter(|p| {
        p.target_sheet == si && p.options.item_print_titles && p.options.report_layout != ReportLayout::Compact
    }) {
        let meta = &model.last_meta;
        let path_at = |row: u32| {
            meta.row_paths_by_grid_row.get(row.checked_sub(meta.anchor.0)? as usize)?.as_deref()
        };
        if r > model.rect.2 {
            continue;
        }
        let Some(path) = path_at(r) else { continue };
        let values = model.spec.values.len() + model.options.calc_fields.len();
        let values_col = (values >= 2 && model.options.values_axis == ValuesAxis::Row)
            .then(|| model.options.values_pos.unwrap_or(model.spec.rows.len()).min(model.spec.rows.len()));
        for rel in 0..meta.row_label_cols as usize {
            let level = match values_col {
                Some(at) if rel == at => continue,
                Some(at) if rel > at => rel - 1,
                _ => rel,
            };
            let col = meta.anchor.1 + rel as u32;
            let filled = |row: u32| !matches!(wb.sheets[si].value_ref(row, col).as_ref(), crate::model::Value::Empty);
            if level >= path.len() || filled(r) {
                continue;
            }
            let label = (meta.anchor.0..r).rev()
                .take_while(|&row| path_at(row).is_none_or(|p| p.len() <= level || p[..=level] == path[..=level]))
                .find(|&row| filled(row) && path_at(row).is_some_and(|p| p.len() > level));
            out.extend(label.map(|row| (row, col)));
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn draw_view(
    wb: &Workbook,
    sheet: &Sheet,
    si: usize,
    setup: &PageSetup,
    r: u32,
    c: u32,
    x: f32,
    top: f32,
    cw: f32,
    ch: f32,
    scale: f32,
    view: &CellView,
    value: Option<&crate::model::Value>,
    across: f32,
    spark: Option<&crate::sparkline::Sparkline>,
    pattern_clip: [f32; 4],
    out: &mut Out,
) {
    let bw = setup.black_and_white;
    let draft = setup.draft;
    let bare = draft && (view.fill.is_some() || view.pattern.is_some());
    let ink = |rgb| ink_color(rgb, bw, bare);

    // 1. 背景色与图案填充（黑白或草稿模式跳过浅色填充，保证激光打印极高可读性）
    if !bw && !draft {
        if let Some(fill) = view.fill {
            out.rects.push((x, top, cw, ch, fill));
        }
        if let Some(pat) = &view.pattern {
            draw_fill_pattern(pat, x, top, cw, ch, scale, pattern_clip, out);
        }
    }

    // 2. 条件格式数据条（支持正负双向与零轴线）
    if !draft {
        if let Some(bex) = view.bar_ext {
            let bx0 = x + cw * bex.start.clamp(0.0, 1.0);
            let bx1 = x + cw * bex.end.clamp(0.0, 1.0);
            let bar_w = (bx1 - bx0).max(0.0);
            if bar_w > 0.5 {
                let c_bar = if bw { [190, 190, 190] } else { bex.color };
                out.rects.push((bx0 + 0.5, top + 1.0, (bar_w - 1.0).max(0.5), (ch - 2.0).max(1.0), c_bar));
            }
            if let Some(ax) = bex.axis {
                let ax_x = x + cw * ax.clamp(0.0, 1.0);
                out.lines.push((ax_x, top + 0.5, ax_x, top + ch - 0.5, 0.5, [100, 100, 100]));
            }
        } else if let Some((t, col)) = view.bar {
            let bar_w = (cw * t.clamp(0.0, 1.0)).max(0.0);
            if bar_w > 0.5 {
                let c_bar = if bw { [190, 190, 190] } else { col };
                out.rects.push((x + 0.5, top + 1.0, (bar_w - 1.0).max(0.5), (ch - 2.0).max(1.0), c_bar));
            }
        }
    }

    // 3. 单元格迷你图
    if let Some(sp) = spark.filter(|_| !draft) {
        draw_sparkline(wb, si, sp, x, top, cw, ch, bw, out);
    }

    // 4. 全部 13 种边框线型 + 对角线边框 + 条件格式差异边框
    let st = wb.styles.get(sheet.style_of(r, c));
    let mut borders = st.border;
    for (edge, pb) in borders.iter_mut().zip(view.pivot_borders) {
        if edge.style == 0
            && let Some(b) = pb
        {
            *edge = b;
        }
    }
    if let Some(dxf_b) = &view.cf_border {
        for i in 0..4 {
            if let Some((ref name, col)) = dxf_b.sides[i] {
                borders[i] = Border {
                    style: Border::from_ooxml_name(name),
                    color: col,
                };
            }
        }
    }
    for (i, b) in borders.iter().enumerate() {
        if b.style == 0 {
            continue;
        }
        let (x1, y1, x2, y2) = match i {
            0 => (x, top, x, top + ch),
            1 => (x + cw, top, x + cw, top + ch),
            2 => (x, top + ch, x + cw, top + ch),
            _ => (x, top, x + cw, top),
        };
        emit_border_line(x1, y1, x2, y2, b.style, b.color, scale, bw, out);
    }
    if let Some(diag) = &st.diagonal {
        let dstyle = Border::from_ooxml_name(&diag.style);
        if diag.up {
            emit_border_line(x, top, x + cw, top + ch, dstyle, diag.color, scale, bw, out);
        }
        if diag.down {
            emit_border_line(x, top + ch, x + cw, top, dstyle, diag.color, scale, bw, out);
        }
    }

    // 5. 条件格式图标集（放在单元格左侧槽位）
    let mut icon_gutter = 0.0f32;
    if !draft
        && let Some(icon) = view.icon.clone()
    {
        let rad = (ch * 0.28).clamp(2.2, 4.5 * scale.clamp(0.5, 1.5));
        draw_cf_icon(icon, x + rad + 2.5 * scale, top + ch * 0.5, rad, bw, out);
        icon_gutter = rad * 2.0 + 4.5 * scale;
    }

    // 6. 批注角标（AsDisplayed 模式在单元格右上角画红/紫小三角，兼容传统批注与线程批注）
    let ckey = crate::model::CellRef { row: r, col: c };
    let has_thread = sheet.threads.contains_key(&ckey);
    let has_note = sheet.notes.contains_key(&ckey);
    if setup.print_comments == 2 && (has_note || has_thread) {
        let sz = (4.5 * scale).clamp(2.5, 6.0);
        let col = if bw {
            [0, 0, 0]
        } else if has_thread {
            [99, 102, 241]
        } else {
            [217, 45, 32]
        };
        out.polys.push((
            vec![
                (x + cw, top + ch),
                (x + cw - sz, top + ch),
                (x + cw, top + ch - sz),
            ],
            col,
        ));
    }

    // 错误值替换策略（setup.print_errors）
    let mut effective_text: String = if view.is_error {
        match setup.print_errors {
            1 => String::new(),
            2 => "--".to_string(),
            3 => "#N/A".to_string(),
            _ => view.text.clone(),
        }
    } else {
        view.text.clone()
    };

    if effective_text.is_empty() {
        return;
    }

    let mut size = (view.size * scale).max(3.0);
    let pad = 2.0 * scale;
    let indent = view.indent as f32 * 3.0 * display::char_width('0', size);
    let avail_w = (cw - pad * 2.0 - indent - icon_gutter).max(4.0);
    let text_color = ink(view.color);
    // 数值与屏幕一致：不折行，也不越出本格。放不下时整格显示井号，不裁掉负号、币种或小数。
    let number = value.filter(|v| {
        matches!(v, crate::model::Value::Number(_)) && !view.is_error && view.rich_runs.is_none()
    });
    let wrap = view.wrap && (number.is_none() || effective_text.contains('\n'));

    // 缩小字体填充（shrink_to_fit）
    if view.shrink_to_fit && !wrap && !view.vertical_text {
        let full_w = out.tw(&effective_text, size);
        if full_w > avail_w && full_w > 0.0 {
            size = (size * (avail_w / full_w)).max(if number.is_some() { 1.0 } else { 3.5 });
        }
    }

    let (asc, desc) = match &out.vmetric {
        Some(f) => f(size),
        None => (size * 0.92, size * 0.26),
    };
    let line_h = asc + desc;

    let ordinary_underline = view.underline && !view.accounting_underline;
    let ordinary_double = ordinary_underline && view.double_underline;
    if view.accounting_underline && cw > pad * 2.0 {
        let low = top + pad;
        let weight = (size * 0.06).clamp(0.45, 1.4);
        out.lines.push((x + pad, low, x + cw - pad, low, weight, text_color));
        if view.double_underline {
            let high = low + 2.0 * scale;
            out.lines.push((x + pad, high, x + cw - pad, high, weight, text_color));
        }
    }

    // 竖排文字（中文报表表头高频场景）
    if view.vertical_text {
        let fit = ((ch / line_h).floor() as usize).max(1);
        let runs = view.rich_runs.as_deref().filter(|_| !view.is_error);
        let chars: Vec<_> = if let Some(runs) = runs {
            runs.iter().flat_map(|run| run.text.chars().map(move |c| (c, Some(run))))
                .filter(|(c, _)| *c != '\n').take(fit).collect()
        } else {
            let whole = effective_text.chars().filter(|&c| c != '\n').count() <= fit;
            effective_text.chars().filter(|&c| c != '\n').take(fit)
                .map(|c| (if number.is_some() && !whole { '#' } else { c }, None)).collect()
        };
        let total_h = line_h * chars.len() as f32;
        let mut ty = cell_baseline(view.valign, top, ch, total_h, line_h, asc, desc);
        let clip = Some([x, top, cw, ch]);
        for (ch_c, run) in chars {
            let s = ch_c.to_string();
            let sz = run.and_then(|r| r.size).map_or(size, |v| (v * scale).max(3.0));
            let color = run.and_then(|r| r.color).map_or(text_color, ink);
            let tw = out.tw(&s, sz);
            let tx = x + (cw - tw) * 0.5;
            let plain = run.is_none_or(|r| r.is_plain());
            let run_bold = if plain { view.bold } else { run.is_some_and(|r| r.bold) };
            let run_italic = if plain { view.italic } else { run.is_some_and(|r| r.italic) };
            let run_underline = if plain { ordinary_underline } else { run.is_some_and(|r| r.underline) };
            let run_double = plain && ordinary_double;
            let run_strike = if plain { view.strikethrough } else { run.is_some_and(|r| r.strikethrough) };
            emit_text_with_decorations(
                tx, ty, sz, tw, s, color, run_bold,
                run_italic, 0.0,
                run_underline, run_double,
                run_strike, clip, out,
            );
            ty -= line_h;
        }
        return;
    }

    // 单元格水平裁剪：仅当右邻格有内容或自动换行或显式右/居中对齐超宽时裁剪，保持 Excel 溢出习惯
    let right_col = view.merge.map(|(_, _, _, c2)| c2).unwrap_or(c) + 1;
    let right_occupied = sheet.get(r, right_col).is_some_and(|cell| !cell.value.is_empty());
    let need_clip =
        wrap || right_occupied || view.halign != 0 || view.rotation != 0 || number.is_some();
    let rotation = f32::from(view.rotation);
    // 旋转后的文字块先在格内居中，再按垂直对齐沿纸面上下移动。
    let valign = if view.rotation == 0 { view.valign } else { 1 };
    let lift = |block_w: f32, block_h: f32| {
        let (sin, cos) = rotation.to_radians().sin_cos();
        let slack = ((ch - block_w * sin.abs() - block_h * cos.abs()) * 0.5).max(0.0);
        match view.valign {
            _ if view.rotation == 0 => 0.0,
            0 => slack,
            1 => 0.0,
            _ => -slack,
        }
    };
    let rotate = |tx: f32, baseline: f32| {
        if view.rotation == 0 { return (tx, baseline); }
        let (sin, cos) = rotation.to_radians().sin_cos();
        let (cx, cy) = (x + cw * 0.5, top + ch * 0.5);
        let (dx, dy) = (tx - cx, baseline - cy);
        (cx + dx * cos - dy * sin, cy + dx * sin + dy * cos)
    };
    let mut accounting = view.accounting.as_ref();
    // 跨列居中：右侧同为跨列居中的空格一起算作可用宽度，与屏幕相同。
    let cw = if view.rotation == 0 { cw + across } else { cw };
    if let Some(number) = number {
        let digits = if view.vert_align == 0 { size } else { (size * 0.68).max(2.5) };
        let room = if view.rotation == 0 {
            (cw - pad - indent - icon_gutter).max(0.0)
        } else {
            rotated_room(rotation, digits, cw, ch)
        };
        let width = |out: &Out, text: &str| {
            text.split('\n').map(|line| out.tw(line, digits)).fold(0.0f32, f32::max)
        };
        if width(out, &effective_text) > room {
            effective_text = fitted_number(wb, number, &st.format, &effective_text, room, |text| width(out, text));
            accounting = None;
        }
    }
    let clip_box = need_clip.then_some([x, top, cw, ch]);

    // 会计/重复填充拆分（`*<ch>`：左段靠左、右段靠右、中间用重复字符填满）
    if let Some((left, rep, right)) = accounting
        && !view.is_error
        && !wrap
        && view.rotation == 0
        && view.rich_runs.is_none()
    {
        let (eff_sz, dy_va) = match view.vert_align {
            1 => (size * 0.68, size * 0.34),
            2 => (size * 0.68, -size * 0.14),
            _ => (size, 0.0),
        };
        let ty = cell_baseline(view.valign, top, ch, line_h, line_h, asc, desc) + dy_va;
        let lx = x + pad + indent + icon_gutter;
        let lw = out.tw(left, eff_sz);
        let rw = out.tw(right, eff_sz);
        let rx = (x + cw - pad - rw).max(lx + lw);
        if !left.is_empty() {
            emit_text_with_decorations(
                lx,
                ty,
                eff_sz,
                lw,
                left.clone(),
                text_color,
                view.bold,
                view.italic,
                0.0,
                ordinary_underline,
                ordinary_double,
                view.strikethrough,
                clip_box,
                out,
            );
        }
        if *rep != ' ' {
            let gap = (rx - (lx + lw)).max(0.0);
            let rep_s = rep.to_string();
            let cw_rep = out.tw(&rep_s, eff_sz).max(2.0);
            let cnt = (gap / cw_rep).floor() as usize;
            if cnt > 0 {
                let fill_str: String = std::iter::repeat_n(*rep, cnt.min(256)).collect();
                let fw = out.tw(&fill_str, eff_sz);
                emit_text_with_decorations(
                    lx + lw,
                    ty,
                    eff_sz,
                    fw,
                    fill_str,
                    text_color,
                    view.bold,
                    view.italic,
                    0.0,
                    ordinary_underline,
                    ordinary_double,
                    view.strikethrough,
                    clip_box,
                    out,
                );
            }
        }
        if !right.is_empty() {
            emit_text_with_decorations(
                rx,
                ty,
                eff_sz,
                rw,
                right.clone(),
                text_color,
                view.bold,
                view.italic,
                0.0,
                ordinary_underline,
                ordinary_double,
                view.strikethrough,
                clip_box,
                out,
            );
        }
        return;
    }

    // 富文本逐段渲染（支持单行、显式 \n 多行及自动换行，保留每段独立粗/斜/下划线/删除线/上下标/色/字号）
    if let Some(runs) = &view.rich_runs
        && !view.is_error
    {
        // 按 \n 和（启用 wrap 时）按可用宽度切分为视觉行，每行含若干 (text, run_ref, eff_sz, width)
        type RichSeg<'a> = (String, &'a crate::richtext::RichRun, f32, f32);
        let mut rich_lines: Vec<Vec<RichSeg<'_>>> = vec![Vec::new()];
        let mut cur_w = 0.0f32;
        for rr in runs {
            let base_rsz = (rr.size.unwrap_or(view.size) * scale).max(3.0);
            let eff_va = if rr.is_plain() { view.vert_align } else { rr.vert_align };
            let eff_rsz = if eff_va != 0 {
                (base_rsz * 0.68).max(2.5)
            } else {
                base_rsz
            };
            for (pi, part) in rr.text.split('\n').enumerate() {
                if pi > 0 {
                    rich_lines.push(Vec::new());
                    cur_w = 0.0;
                }
                if part.is_empty() {
                    continue;
                }
                if !wrap {
                    let pw = out.tw(part, eff_rsz);
                    rich_lines.last_mut().unwrap().push((part.to_string(), rr, eff_rsz, pw));
                    cur_w += pw;
                } else {
                    let mut seg = String::new();
                    let mut seg_w = 0.0f32;
                    for ch_c in part.chars() {
                        let ch_s = ch_c.to_string();
                        let ch_w = out.tw(&ch_s, eff_rsz);
                        if cur_w + seg_w + ch_w > avail_w && (!seg.is_empty() || cur_w > 0.0) {
                            if !seg.is_empty() {
                                rich_lines
                                    .last_mut()
                                    .unwrap()
                                    .push((std::mem::take(&mut seg), rr, eff_rsz, seg_w));
                            }
                            rich_lines.push(Vec::new());
                            cur_w = 0.0;
                            seg_w = 0.0;
                        }
                        seg.push(ch_c);
                        seg_w += ch_w;
                    }
                    if !seg.is_empty() {
                        rich_lines.last_mut().unwrap().push((seg, rr, eff_rsz, seg_w));
                        cur_w += seg_w;
                    }
                }
            }
        }
        let fit = ((ch / line_h).floor() as usize).max(1);
        if rich_lines.len() > fit {
            rich_lines.truncate(fit);
        }
        let total_h = line_h * rich_lines.len() as f32;
        let mut ty = cell_baseline(valign, top, ch, total_h, line_h, asc, desc);
        let widest = rich_lines.iter().map(|l| l.iter().map(|s| s.3).sum::<f32>()).fold(0.0, f32::max);
        let shift = lift(widest, total_h);
        for line_segs in rich_lines {
            let line_w: f32 = line_segs.iter().map(|s| s.3).sum();
            let mut cur_x = match view.halign {
                _ if view.rotation != 0 => x + (cw - line_w) * 0.5,
                1 => x + icon_gutter + (cw - icon_gutter - line_w) * 0.5,
                2 => x + cw - pad - line_w,
                _ => x + pad + indent + icon_gutter,
            };
            for (seg_txt, rr, eff_rsz, rw) in line_segs {
                let plain = rr.is_plain();
                let rc = ink(rr.color.unwrap_or(view.color));
                let eff_va = if plain { view.vert_align } else { rr.vert_align };
                let dy_va = match eff_va {
                    1 => eff_rsz * 0.48,
                    2 => -eff_rsz * 0.20,
                    _ => 0.0,
                };
                let (tx, base_y) = rotate(cur_x, ty + dy_va);
                emit_text_with_decorations(
                    tx,
                    base_y + shift,
                    eff_rsz,
                    rw,
                    seg_txt,
                    rc,
                    if plain { view.bold } else { rr.bold },
                    if plain { view.italic } else { rr.italic },
                    rotation,
                    if plain { ordinary_underline } else { rr.underline },
                    plain && ordinary_double,
                    if plain { view.strikethrough } else { rr.strikethrough },
                    clip_box,
                    out,
                );
                cur_x += rw;
            }
            ty -= line_h;
        }
        return;
    }

    let (eff_size, dy_va) = match view.vert_align {
        1 => ((size * 0.68).max(2.5), size * 0.34),
        2 => ((size * 0.68).max(2.5), -size * 0.14),
        _ => (size, 0.0),
    };
    let mut lines_txt = if wrap {
        display::wrap_lines_excel(&effective_text, avail_w, eff_size, out.metric.as_deref())
    } else {
        effective_text.split('\n').map(|s| s.to_string()).collect()
    };
    let fit = ((ch / line_h).floor() as usize).max(1);
    if lines_txt.len() > fit {
        lines_txt.truncate(fit);
    }
    let total_h = line_h * lines_txt.len() as f32;
    let mut ty = cell_baseline(valign, top, ch, total_h, line_h, asc, desc);
    let shift = lift(lines_txt.iter().map(|l| out.tw(l, eff_size)).fold(0.0, f32::max), total_h);
    for line in &lines_txt {
        let tw = out.tw(line, eff_size);
        let lx = match view.halign {
            _ if view.rotation != 0 => x + (cw - tw) * 0.5,
            1 => x + icon_gutter + (cw - icon_gutter - tw) * 0.5,
            2 => x + cw - pad - tw,
            _ => x + pad + indent + icon_gutter,
        };
        let (tx, base_y) = rotate(lx, ty + dy_va);
        emit_text_with_decorations(
            tx,
            base_y + shift,
            eff_size,
            tw,
            line.to_string(),
            text_color,
            view.bold,
            view.italic,
            view.rotation as f32,
            ordinary_underline,
            ordinary_double,
            view.strikethrough,
            clip_box,
            out,
        );
        ty -= line_h;
    }
}

/// 矢量绘制单元格图案填充（点阵 / 横竖条纹 / 斜纹 / 网格 / 菱格）
fn draw_fill_pattern(
    pat: &crate::style_ext::FillPattern,
    x: f32,
    top: f32,
    cw: f32,
    ch: f32,
    scale: f32,
    clip: [f32; 4],
    out: &mut Out,
) {
    use crate::pattern::{diagonals, ticks};
    let (x0, y0) = (clip[0].max(x), clip[1].max(top));
    let (x1, y1) = (clip[2].min(x + cw), clip[3].min(top + ch));
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let kind = pat.kind.as_str();
    if kind == "solid" || kind == "none" || kind.is_empty() || cw < 2.0 || ch < 2.0 {
        return;
    }
    let col = pat.fg.unwrap_or([120, 128, 138]);
    let step = (4.0 * scale).clamp(2.5, 8.0);
    let lw = (0.45 * scale).clamp(0.3, 1.0);
    let horiz = kind.contains("Horizontal") || kind.contains("Grid");
    let vert = kind.contains("Vertical") || kind.contains("Grid");
    let diag_up = kind.contains("Up") || kind.contains("Trellis");
    let diag_dn = kind.contains("Down") || kind.contains("Trellis");
    if horiz {
        for (_, y) in ticks(top + step * 0.5, step, y0, y1) {
            out.lines.push((x0, y, x1, y, lw, col));
        }
    }
    if vert {
        for (_, xx) in ticks(x + step * 0.5, step, x0, x1) {
            out.lines.push((xx, y0, xx, y1, lw, col));
        }
    }
    for (enabled, mirror, base) in [(diag_up, true, top + ch), (diag_dn, false, top)] {
        if enabled {
            diagonals((x, base), [x0, y0, x1, y1], step * 1.35, mirror, |x, y, xx, yy| {
                if (x - xx).abs() > 0.2 || (y - yy).abs() > 0.2 {
                    out.lines.push((x, y, xx, yy, lw, col));
                }
            });
        }
    }
    if !horiz && !vert && !diag_up && !diag_dn {
        let dot_step = if kind.contains("0625") { step * 1.5 } else { step };
        let size = (lw * 1.4).max(0.55);
        for (row, y) in ticks(top + dot_step * 0.5, dot_step, y0 - size, y1.min(top + ch - size)) {
            let first = x + if row % 2 == 0 { dot_step * 0.25 } else { dot_step * 0.75 };
            for (_, xx) in ticks(first, dot_step, x0 - size, x1.min(x + cw - size)) {
                let (left, bottom) = (xx.max(x0), y.max(y0));
                let w = (xx + size).min(x1) - left;
                let h = (y + size).min(y1) - bottom;
                if w > 0. && h > 0. {
                    out.rects.push((left, bottom, w, h, col));
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_text_with_decorations(
    x: f32,
    baseline: f32,
    size: f32,
    tw: f32,
    text: String,
    color: [u8; 3],
    bold: bool,
    italic: bool,
    rotation: f32,
    underline: bool,
    double_underline: bool,
    strikethrough: bool,
    clip: Option<[f32; 4]>,
    out: &mut Out,
) {
    out.texts.push(TextOp {
        x,
        layout_width: clip.map(|_| tw).filter(|&w| w > 0.0 && w.is_finite()),
        baseline,
        size,
        text,
        color,
        bold,
        italic,
        rotation,
        underline,
        double_underline,
        strikethrough,
        clip,
        alpha: 1.0,
    });
    if tw <= 0.5 || !(underline || double_underline || strikethrough) {
        return;
    }
    let (sin, cos) = rotation.to_radians().sin_cos();
    let lw = (size * 0.06).clamp(0.45, 1.4);
    let mut line = |offset: f32| {
        let x0 = x - offset * sin;
        let y0 = baseline + offset * cos;
        let (mut from, mut to) = (0.0_f32, tw);
        if let Some([left, bottom, width, height]) = clip {
            // Intersect the decoration with the same cell clip as its text.
            for (origin, dir, lower, upper) in [
                (x0, cos, left, left + width),
                (y0, sin, bottom, bottom + height),
            ] {
                if dir.abs() < 1e-6 {
                    if origin < lower || origin > upper { return; }
                } else {
                    let a = (lower - origin) / dir;
                    let b = (upper - origin) / dir;
                    from = from.max(a.min(b));
                    to = to.min(a.max(b));
                }
            }
        }
        if from < to {
            out.lines.push((x0 + cos * from, y0 + sin * from, x0 + cos * to, y0 + sin * to, lw, color));
        }
    };
    if double_underline {
        line(-size * 0.14);
        line(-size * 0.28);
    } else if underline {
        line(-size * 0.16);
    }
    if strikethrough {
        line(size * 0.30);
    }
}

/// 跨页精准锚点换算：扣减当前页 `span.cols.0` / `span.rows.0` 起点偏移，
/// 使第 2 页、第 3 页的图片/图表/文本框精准落在对应单元格上（首页 `span=(0,0)` 与旧行为零差异）。
#[allow(clippy::too_many_arguments)]
fn grid_rect_in_page(
    sheet: &Sheet,
    span: &PageSpan,
    r1: u32,
    c1: u32,
    r2: u32,
    c2: u32,
    off: [i64; 4],
    sx: f32,
    sy: f32,
    px: f32,
) -> (f32, f32, f32, f32) {
    let e = |v: i64| v as f32 / 9525.0;
    let hc = sheet.hidden_cols.intervals();
    let hr1 = sheet.hidden_rows.intervals();
    let hr2 = sheet.hidden_rows_user.intervals();
    let page_x0 = if span.cols.0 > 0 {
        sum_axis_px(&sheet.cols, hc, &[], 0, span.cols.0 - 1)
    } else {
        0.0
    };
    let page_y0 = if span.rows.0 > 0 {
        sum_axis_px(&sheet.rows, hr1, hr2, 0, span.rows.0 - 1)
    } else {
        0.0
    };
    let x1 = if c1 > 0 {
        sum_axis_px(&sheet.cols, hc, &[], 0, c1 - 1)
    } else {
        0.0
    } + e(off[0])
        - page_x0;
    let x2 = if c2 > 0 {
        sum_axis_px(&sheet.cols, hc, &[], 0, c2 - 1)
    } else {
        0.0
    } + e(off[2])
        - page_x0;
    let t1 = if r1 > 0 {
        sum_axis_px(&sheet.rows, hr1, hr2, 0, r1 - 1)
    } else {
        0.0
    } + e(off[1])
        - page_y0;
    let t2 = if r2 > 0 {
        sum_axis_px(&sheet.rows, hr1, hr2, 0, r2 - 1)
    } else {
        0.0
    } + e(off[3])
        - page_y0;
    let (xa, xb) = (x1 * px + sx, x2 * px + sx);
    let (ta, tb) = (t1 * px, t2 * px);
    let w = (xb - xa).max(1.0);
    let h = (tb - ta).max(1.0);
    (xa, sy - tb, w, h)
}

/// 将超大折线/面积顶点序列按分桶最小/最大包络抽稀，视觉轮廓无损同时避免 PDF 写入十万级路径指令。
fn decimate_pdf_polyline(pts: Vec<(f32, f32)>, max_buckets: usize) -> Vec<(f32, f32)> {
    const THRESHOLD: usize = 2000;
    if pts.len() <= THRESHOLD || max_buckets < 2 {
        return pts;
    }
    let n = pts.len();
    let buckets = max_buckets.min(n / 2);
    let mut out = Vec::with_capacity(buckets * 2 + 2);
    for b in 0..buckets {
        let lo = b * n / buckets;
        let hi = ((b + 1) * n / buckets).min(n);
        if lo >= hi {
            continue;
        }
        let mut min_i = lo;
        let mut max_i = lo;
        for idx in (lo + 1)..hi {
            if pts[idx].1 < pts[min_i].1 {
                min_i = idx;
            }
            if pts[idx].1 > pts[max_i].1 {
                max_i = idx;
            }
        }
        if min_i == max_i {
            out.push(pts[min_i]);
        } else if min_i < max_i {
            out.push(pts[min_i]);
            out.push(pts[max_i]);
        } else {
            out.push(pts[max_i]);
            out.push(pts[min_i]);
        }
    }
    out
}

fn chart_text(out: &mut Out, x: f32, y: f32, size: f32, text: &str, color: [u8; 3]) {
    out.texts.push(TextOp::simple(
        x,
        y,
        size,
        text.to_string(),
        color,
        false,
        false,
        0.0,
    ));
}

#[allow(clippy::too_many_arguments)]
fn picture_rect_in_page(
    sheet: &Sheet,
    span: &PageSpan,
    pic: &crate::pic::Picture,
    sx: f32,
    sy: f32,
    px: f32,
) -> (f32, f32, f32, f32) {
    let vis_col = |c: u32| -> f32 {
        if sheet.hidden_cols.contains(&c) {
            0.0
        } else {
            sheet.cols.size(c).max(0.0)
        }
    };
    let vis_row = |r: u32| -> f32 {
        if sheet.hidden_rows.contains(&r) || sheet.hidden_rows_user.contains(&r) {
            0.0
        } else {
            sheet.rows.size(r).max(0.0)
        }
    };
    let hc = sheet.hidden_cols.intervals();
    let hr1 = sheet.hidden_rows.intervals();
    let hr2 = sheet.hidden_rows_user.intervals();
    let page_x0 = if span.cols.0 > 0 {
        sum_axis_px(&sheet.cols, hc, &[], 0, span.cols.0 - 1)
    } else {
        0.0
    };
    let page_y0 = if span.rows.0 > 0 {
        sum_axis_px(&sheet.rows, hr1, hr2, 0, span.rows.0 - 1)
    } else {
        0.0
    };
    match pic.placement {
        crate::pic::PicturePlacement::TwoCell { .. } => {
            let (r1, c1, r2, c2) = pic.rect;
            let x1 = if c1 > 0 {
                sum_axis_px(&sheet.cols, hc, &[], 0, c1 - 1)
            } else {
                0.0
            } + crate::pic::clamp_cell_offset_px(pic.off[0], vis_col(c1))
                - page_x0;
            let x2 = if c2 > 0 {
                sum_axis_px(&sheet.cols, hc, &[], 0, c2 - 1)
            } else {
                0.0
            } + crate::pic::clamp_cell_offset_px(pic.off[2], vis_col(c2))
                - page_x0;
            let t1 = if r1 > 0 {
                sum_axis_px(&sheet.rows, hr1, hr2, 0, r1 - 1)
            } else {
                0.0
            } + crate::pic::clamp_cell_offset_px(pic.off[1], vis_row(r1))
                - page_y0;
            let t2 = if r2 > 0 {
                sum_axis_px(&sheet.rows, hr1, hr2, 0, r2 - 1)
            } else {
                0.0
            } + crate::pic::clamp_cell_offset_px(pic.off[3], vis_row(r2))
                - page_y0;
            let (xa, xb) = (x1 * px + sx, x2 * px + sx);
            let (ta, tb) = (t1 * px, t2 * px);
            let w = (xb - xa).max(1.0);
            let h = (tb - ta).max(1.0);
            (xa, sy - tb, w, h)
        }
        crate::pic::PicturePlacement::OneCell {
            width_emu,
            height_emu,
        } => {
            let (r1, c1, _, _) = pic.rect;
            let x1 = if c1 > 0 {
                sum_axis_px(&sheet.cols, hc, &[], 0, c1 - 1)
            } else {
                0.0
            } + crate::pic::clamp_cell_offset_px(pic.off[0], vis_col(c1))
                - page_x0;
            let t1 = if r1 > 0 {
                sum_axis_px(&sheet.rows, hr1, hr2, 0, r1 - 1)
            } else {
                0.0
            } + crate::pic::clamp_cell_offset_px(pic.off[1], vis_row(r1))
                - page_y0;
            let w = (crate::pic::emu_to_px(width_emu.max(crate::pic::MIN_PICTURE_EMU)) * px)
                .max(1.0);
            let h = (crate::pic::emu_to_px(height_emu.max(crate::pic::MIN_PICTURE_EMU)) * px)
                .max(1.0);
            let xa = x1 * px + sx;
            let tb = t1 * px + h;
            (xa, sy - tb, w, h)
        }
        crate::pic::PicturePlacement::Absolute {
            x_emu,
            y_emu,
            width_emu,
            height_emu,
        } => {
            let x1 = crate::pic::emu_to_px(x_emu.max(0)) - page_x0;
            let t1 = crate::pic::emu_to_px(y_emu.max(0)) - page_y0;
            let w = (crate::pic::emu_to_px(width_emu.max(crate::pic::MIN_PICTURE_EMU)) * px)
                .max(1.0);
            let h = (crate::pic::emu_to_px(height_emu.max(crate::pic::MIN_PICTURE_EMU)) * px)
                .max(1.0);
            let xa = x1 * px + sx;
            let tb = t1 * px + h;
            (xa, sy - tb, w, h)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn grid_free_rect_in_page(
    sheet: &Sheet,
    span: &PageSpan,
    r1: u32,
    c1: u32,
    col_off: i64,
    row_off: i64,
    width_emu: i64,
    height_emu: i64,
    sx: f32,
    sy: f32,
    px: f32,
) -> (f32, f32, f32, f32) {
    let e = |v: i64| v as f32 / (crate::charts::EMU_PER_PX as f32);
    let hc = sheet.hidden_cols.intervals();
    let hr1 = sheet.hidden_rows.intervals();
    let hr2 = sheet.hidden_rows_user.intervals();
    let page_x0 = if span.cols.0 > 0 {
        sum_axis_px(&sheet.cols, hc, &[], 0, span.cols.0 - 1)
    } else {
        0.0
    };
    let page_y0 = if span.rows.0 > 0 {
        sum_axis_px(&sheet.rows, hr1, hr2, 0, span.rows.0 - 1)
    } else {
        0.0
    };
    let x1 = if c1 > 0 {
        sum_axis_px(&sheet.cols, hc, &[], 0, c1 - 1)
    } else {
        0.0
    } + e(col_off)
        - page_x0;
    let t1 = if r1 > 0 {
        sum_axis_px(&sheet.rows, hr1, hr2, 0, r1 - 1)
    } else {
        0.0
    } + e(row_off)
        - page_y0;
    let w = (e(width_emu) * px).max(1.0);
    let h = (e(height_emu) * px).max(1.0);
    let xa = x1 * px + sx;
    let tb = t1 * px + h;
    (xa, sy - tb, w, h)
}

#[allow(clippy::too_many_arguments)]
fn draw_chart(
    sheet: &Sheet,
    span: &PageSpan,
    ch: &crate::charts::Chart,
    sx: f32,
    sy: f32,
    px: f32,
    bw: bool,
    date_system: crate::model::DateSystem,
    out: &mut Out,
) {
    let (a, b, c, d) = ch.anchor;
    let bounds = match ch.placement {
        crate::charts::ChartPlacement::CellFit => {
            grid_rect_in_page(sheet, span, a, b, c, d, [0; 4], sx, sy, px)
        }
        crate::charts::ChartPlacement::FreeSize {
            col_off,
            row_off,
            width_emu,
            height_emu,
        } => grid_free_rect_in_page(
            sheet, span, a, b, col_off, row_off, width_emu, height_emu, sx, sy, px,
        ),
    };
    draw_chart_in_bounds_in(ch, bounds, bw, date_system, out);
}

/// Paint an entire chart into a vector display list, independent of the current viewport.
pub fn draw_chart_in_bounds(ch: &crate::charts::Chart, bounds: (f32, f32, f32, f32), bw: bool, out: &mut Out) {
    draw_chart_in_bounds_in(ch, bounds, bw, crate::model::DateSystem::D1900, out);
}

/// Paint an entire chart into a vector display list using the workbook's [`crate::model::DateSystem`].
pub fn draw_chart_in_bounds_in(
    ch: &crate::charts::Chart,
    bounds: (f32, f32, f32, f32),
    bw: bool,
    date_system: crate::model::DateSystem,
    out: &mut Out,
) {
    if ch.rotation.rem_euclid(360*60_000) == 0 {
        draw_chart_content(ch, bounds, bw, date_system, out);
        return;
    }
    let degrees = -(ch.rotation as f32 / 60_000.);
    let (sin,cos) = degrees.to_radians().sin_cos();
    let (x,y,w,h) = bounds;
    let (cx,cy) = (x+w/2.,y+h/2.);
    let (local_w,local_h) = (w*cos.abs()+h*sin.abs(),h*cos.abs()+w*sin.abs());
    let rotate = |(x,y): (f32,f32)| (cx+cos*(x-cx)-sin*(y-cy),cy+sin*(x-cx)+cos*(y-cy));
    let mut local = Out { metric: out.metric.clone(), vmetric: out.vmetric.clone(), ..Default::default() };
    draw_chart_content(ch,(cx-local_w/2.,cy-local_h/2.,local_w,local_h),bw,date_system,&mut local);
    for (x,y,w,h,color) in local.rects {
        let points = [(x,y),(x+w,y),(x+w,y+h),(x,y+h)].map(rotate);
        if ch.rotation % (90*60_000) == 0 {
            let x0 = points.iter().map(|p|p.0).fold(f32::INFINITY,f32::min);
            let y0 = points.iter().map(|p|p.1).fold(f32::INFINITY,f32::min);
            let x1 = points.iter().map(|p|p.0).fold(f32::NEG_INFINITY,f32::max);
            let y1 = points.iter().map(|p|p.1).fold(f32::NEG_INFINITY,f32::max);
            out.rects.push((x0,y0,x1-x0,y1-y0,color));
        } else { out.polys.push((points.to_vec(),color)); }
    }
    for (x0,y0,x1,y1,width,color) in local.lines {
        let (x0,y0) = rotate((x0,y0)); let (x1,y1) = rotate((x1,y1));
        out.lines.push((x0,y0,x1,y1,width,color));
    }
    for (points,color) in local.polys { out.polys.push((points.into_iter().map(rotate).collect(),color)); }
    for mut path in local.stroke_polys {
        for p in &mut path.pts { *p = rotate(*p); }
        out.stroke_polys.push(path);
    }
    for mut text in local.texts {
        (text.x,text.baseline) = rotate((text.x,text.baseline));
        text.rotation += degrees;
        out.texts.push(text);
    }
}

fn nice_axis_range(
    data_min: f64,
    data_max: f64,
    include_zero: bool,
    want_steps: f64,
    cfg_min: Option<f64>,
    cfg_max: Option<f64>,
    min_step: f64,
) -> (f64, f64, f64) {
    let mut dmin = if data_min.is_finite() { data_min } else { 0.0 };
    let mut dmax = if data_max.is_finite() { data_max } else { 1.0 };
    if include_zero {
        dmin = dmin.min(0.0);
        dmax = dmax.max(0.0);
    }
    if (dmax - dmin).abs() < 1e-12 {
        if dmax >= 0.0 {
            dmax = (dmax + 1.0).max(1.0);
            if include_zero {
                dmin = 0.0;
            }
        } else {
            dmin -= 1.0;
        }
    }
    let want = want_steps.max(1.0);
    // 非负且包含 0 的常见场景保持与 Excel 完全一致的 nice_max + nice_step 刻度口径
    if include_zero && dmin >= 0.0 && cfg_min.is_none() && cfg_max.is_none() {
        let hi = nice_max(dmax.max(1e-9));
        let step = nice_step(hi / want).max(min_step);
        return (0.0, hi, step);
    }
    let lo_in = cfg_min.unwrap_or(dmin);
    let mut hi_in = cfg_max.unwrap_or(dmax);
    if hi_in <= lo_in {
        hi_in = lo_in + 1.0;
    }
    let step = nice_step((hi_in - lo_in).max(1e-9) / want).max(min_step);
    let lo = cfg_min.unwrap_or_else(|| (lo_in / step).floor() * step);
    let mut hi = cfg_max.unwrap_or_else(|| (hi_in / step).ceil() * step);
    if hi <= lo {
        hi = lo + step;
    }
    (lo, hi, step)
}

fn axis_tick_values(lo: f64, hi: f64, step: f64) -> Vec<f64> {
    let step = step.max(1e-9);
    let n_steps = (((hi - lo) / step).round() as usize).clamp(1, 14);
    let mut ticks = Vec::with_capacity(n_steps + 1);
    for k in 0..=n_steps {
        let mut v = lo + step * k as f64;
        if v > hi + step * 1e-4 {
            break;
        }
        if v > hi {
            v = hi;
        }
        if v.abs() < step * 1e-9 {
            v = 0.0;
        }
        ticks.push(v);
    }
    if ticks.is_empty() {
        ticks.push(lo);
        ticks.push(hi);
    }
    ticks
}

fn circle_polygon(cx: f32, cy: f32, r: f32, segs: usize) -> Vec<(f32, f32)> {
    let segs = segs.max(8);
    let mut pts = Vec::with_capacity(segs);
    for k in 0..segs {
        let a = k as f32 * std::f32::consts::TAU / segs as f32;
        pts.push((cx + r * a.cos(), cy + r * a.sin()));
    }
    pts
}

fn draw_chart_content(
    ch: &crate::charts::Chart,
    bounds: (f32, f32, f32, f32),
    bw: bool,
    date_system: crate::model::DateSystem,
    out: &mut Out,
) {
    use crate::charts::ChartKind;
    let (x, y, w, h) = bounds;
    if w < 20.0 || h < 20.0 {
        return;
    }
    let mut th = crate::chart_engine::theme_spec(ch.style.theme);
    crate::chart_engine::apply_custom_style_to_theme(&mut th, &ch.style);
    let font_scale = ch.style.effective_font_scale();
    let bg_col = if bw { [255, 255, 255] } else { th.bg };
    if !ch.style.transparent_bg {
        out.rects.push((x, y, w, h, bg_col));
    }
    let show_border = !ch.style.no_border
        && (!ch.style.transparent_bg
            || ch.style.border_color.is_some()
            || ch.style.border_width_pt > 0.0);
    if show_border {
        let frame_c = if bw { [120, 120, 120] } else { th.border };
        let frame_w = if ch.style.border_width_pt > 0.0 {
            ch.style.effective_border_width_pt()
        } else {
            0.6
        };
        out.lines.push((x, y, x + w, y, frame_w, frame_c));
        out.lines.push((x, y + h, x + w, y + h, frame_w, frame_c));
        out.lines.push((x, y, x, y + h, frame_w, frame_c));
        out.lines.push((x + w, y, x + w, y + h, frame_w, frame_c));
    }

    let title_fg = if bw { [0, 0, 0] } else { th.title_fg };
    let subtitle_fg = if bw { [60, 60, 60] } else { th.subtitle_fg };
    let text_fg = if bw { [0, 0, 0] } else { th.text_fg };
    let muted_fg = if bw { [70, 70, 70] } else { th.muted_fg };
    let axis_col = if bw { [80, 80, 80] } else { th.axis_line };
    let grid_col = if bw { [210, 210, 210] } else { th.grid };
    let gray_shade = |i: usize, rgb: [u8; 3]| -> [u8; 3] {
        if !bw {
            return rgb;
        }
        let g = (40 + (i * 38) % 165) as u8;
        [g, g, g]
    };
    let contrast_on = |rgb: [u8; 3]| -> [u8; 3] {
        let lum = rgb[0] as u32 * 299 + rgb[1] as u32 * 587 + rgb[2] as u32 * 114;
        if lum < 145_000 {
            [255, 255, 255]
        } else {
            [24, 24, 24]
        }
    };

    if matches!(ch.kind, ChartKind::Unknown) {
        let label = if ch.title.is_empty() {
            "高级图表（保留原图，不能在此编辑）".to_string()
        } else {
            format!("{}（保留原图，不能在此编辑）", ch.title)
        };
        let tw = out.tw(&label, 9.0);
        chart_text(out, x + (w - tw) / 2.0, y + h / 2.0, 9.0, &label, if bw { [0, 0, 0] } else { [120, 90, 40] });
        return;
    }

    let mut top = y + h - 12.0 * font_scale.max(0.9);
    if !ch.title.is_empty() {
        let fs = (10.0 * font_scale).clamp(7.0, 18.0);
        let tw = out.tw(&ch.title, fs);
        chart_text(out, x + (w - tw) / 2.0, top, fs, &ch.title, title_fg);
        top -= fs * 1.3;
    }
    if !ch.subtitle.is_empty() {
        let fs = (7.5 * font_scale).clamp(6.0, 14.0);
        let tw = out.tw(&ch.subtitle, fs);
        chart_text(out, x + (w - tw) / 2.0, top, fs, &ch.subtitle, subtitle_fg);
        top -= fs * 1.4;
    }

    let vis_series: Vec<_> = ch.visible_plot_series().collect();
    let n = vis_series.iter().map(|(_, s)| s.vals.len()).max().unwrap_or(0);
    let is_horizontal = ch.kind.is_horizontal();
    let is_percent_stacked = ch.kind.is_percent_stacked();
    let is_stacked = ch.kind.is_stacked();
    let is_pie_like = matches!(ch.kind, ChartKind::Pie | ChartKind::Doughnut);
    let is_non_cartesian = matches!(
        ch.kind,
        ChartKind::Pie | ChartKind::Doughnut | ChartKind::Radar | ChartKind::Funnel | ChartKind::Treemap
    );
    let has_sub = !is_horizontal && !is_non_cartesian && vis_series.iter().any(|(_, s)| s.secondary);

    // 组装图例项（饼图/圆环图展示分类名称与扇区色；其余图种展示系列名称与主题系列色）
    let show_legend = ch.legend
        && !matches!(ch.kind, ChartKind::Waterfall | ChartKind::Funnel | ChartKind::Treemap)
        && !vis_series.is_empty();
    let legend_items: Vec<([u8; 3], String)> = if !show_legend {
        Vec::new()
    } else if is_pie_like {
        if let Some((_, s)) = vis_series.first() {
            s.vals
                .iter()
                .enumerate()
                .filter(|(_, v)| v.is_finite() && **v > 0.0)
                .take(8)
                .map(|(i, _)| {
                    let lbl = s
                        .cats
                        .get(i)
                        .filter(|c| !c.is_empty())
                        .cloned()
                        .unwrap_or_else(|| format!("项 {}", i + 1));
                    (gray_shade(i, th.palette[i % th.palette.len()]), lbl)
                })
                .collect()
        } else {
            Vec::new()
        }
    } else {
        vis_series
            .iter()
            .take(8)
            .map(|&(si, se)| {
                let col = gray_shade(si, crate::chart_engine::series_rgb(ch, si));
                let lbl = if se.name.is_empty() {
                    format!("系列 {}", si + 1)
                } else {
                    se.name.clone()
                };
                (col, lbl)
            })
            .collect()
    };
    let leg_pos = if legend_items.is_empty() {
        ""
    } else {
        match ch.legend_pos.as_str() {
            "t" | "b" | "l" | "r" => ch.legend_pos.as_str(),
            _ => "r",
        }
    };

    // 按图例方位与双轴预留绘图区边距
    let side_leg_w = 62.0f32.min(w * 0.30);
    let mut left_pad = if is_non_cartesian { 10.0f32 } else { 34.0f32 };
    let mut right_pad = if has_sub { 30.0f32 } else { 10.0f32 };
    let mut bot_pad = if is_non_cartesian { 10.0f32 } else { 18.0f32 };
    let mut plot_top = top - 2.0;
    if !is_non_cartesian && !ch.axis_x.is_empty() {
        bot_pad = bot_pad.max(24.0);
    }
    match leg_pos {
        "r" => right_pad += side_leg_w,
        "l" => left_pad += side_leg_w,
        "t" => plot_top -= 14.0,
        "b" => bot_pad += 14.0,
        _ => {}
    }

    let px0 = x + left_pad;
    let py0 = y + bot_pad;
    let pw = (w - left_pad - right_pad).max(20.0);
    let ph = (plot_top - py0).max(20.0);

    // 预计算瀑布图 / 直方图 / 箱线图统计几何，确保 Y 轴刻度与实际绘制完全对齐
    let wf_bars = if ch.kind == ChartKind::Waterfall {
        vis_series
            .first()
            .map(|(_, s)| crate::chart_engine::waterfall_bars(s, &ch.analytics.waterfall_totals, &ch.analytics.waterfall_deltas))
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let hist_bins = if ch.kind == ChartKind::Histogram {
        vis_series
            .first()
            .map(|(_, s)| {
                crate::chart_engine::compute_histogram(
                    s,
                    ch.analytics.hist_bins,
                    ch.analytics.show_pareto_line,
                )
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let bw_boxes = if ch.kind == ChartKind::BoxWhisker {
        crate::chart_engine::compute_box_whisker(ch)
    } else {
        Vec::new()
    };

    let y_ax = ch.effective_y_axis();
    let y_fmt = if y_ax.num_fmt.is_empty() && is_percent_stacked {
        "0%".to_string()
    } else {
        y_ax.num_fmt.clone()
    };
    let y2_fmt = ch.y2_axis.num_fmt.clone();
    let want_main = if y_fmt.contains('%') { 10.0 } else { 5.0 };
    let want_sub = if y2_fmt.contains('%') { 10.0 } else { 5.0 };

    // 计算主轴数值范围 (min_main, max_main, step_main)
    let data_bounds_of = |secondary: bool| -> (f64, f64) {
        if is_stacked {
            let mut lo = 0.0f64;
            let mut hi = 0.0f64;
            for i in 0..n {
                let mut pos_sum = 0.0f64;
                let mut neg_sum = 0.0f64;
                for &(_, s) in &vis_series {
                    if s.secondary != secondary {
                        continue;
                    }
                    let sk = s.effective_kind(ch.kind);
                    if sk.is_stacked()
                        && let Some(&v) = s.vals.get(i)
                        && v.is_finite()
                    {
                        if v >= 0.0 {
                            pos_sum += v;
                        } else {
                            neg_sum += v;
                        }
                    }
                }
                hi = hi.max(pos_sum);
                lo = lo.min(neg_sum);
            }
            if hi > 0.0 || lo < 0.0 {
                return (lo, hi);
            }
        }
        let mut lo = f64::INFINITY;
        let mut hi = f64::NEG_INFINITY;
        for &(_, s) in &vis_series {
            if s.secondary != secondary {
                continue;
            }
            for &v in &s.vals {
                if v.is_finite() {
                    lo = lo.min(v);
                    hi = hi.max(v);
                }
            }
        }
        if !lo.is_finite() || !hi.is_finite() {
            (0.0, 1.0)
        } else {
            (lo, hi)
        }
    };

    let (min_main, max_main, step_main) = if is_percent_stacked {
        let (lo, hi) = crate::chart_engine::percent_stack_bounds(&vis_series);
        (lo, hi, 0.2)
    } else if ch.kind == ChartKind::Waterfall {
        let mut dmin = 0.0f64;
        let mut dmax = 0.0f64;
        for b in &wf_bars {
            dmin = dmin.min(b.y_start).min(b.y_end);
            dmax = dmax.max(b.y_start).max(b.y_end);
        }
        nice_axis_range(dmin, dmax, true, want_main, y_ax.min, y_ax.max, 0.0)
    } else if ch.kind == ChartKind::Histogram {
        let max_c = hist_bins.iter().map(|b| b.count).max().unwrap_or(1) as f64;
        nice_axis_range(0.0, max_c, true, 5.0, y_ax.min, y_ax.max, 1.0)
    } else if ch.kind == ChartKind::BoxWhisker {
        let mut lo = f64::INFINITY;
        let mut hi = f64::NEG_INFINITY;
        for b in &bw_boxes {
            lo = lo.min(b.whisker_lo);
            hi = hi.max(b.whisker_hi);
            for &o in &b.outliers {
                lo = lo.min(o);
                hi = hi.max(o);
            }
        }
        nice_axis_range(lo, hi, false, want_main, y_ax.min, y_ax.max, 0.0)
    } else {
        let (dmin, dmax) = data_bounds_of(false);
        nice_axis_range(dmin, dmax, true, want_main, y_ax.min, y_ax.max, 0.0)
    };

    let (min_sub, max_sub, step_sub) = if has_sub {
        let (dmin, dmax) = data_bounds_of(true);
        nice_axis_range(dmin, dmax, true, want_sub, ch.y2_axis.min, ch.y2_axis.max, 0.0)
    } else {
        (0.0, 1.0, 0.2)
    };

    let span_main = (max_main - min_main).max(1e-9);
    let span_sub = (max_sub - min_sub).max(1e-9);
    let norm_main = |v: f64| -> f32 {
        let pos = ((v - min_main) / span_main).clamp(0.0, 1.0) as f32;
        if y_ax.reverse { 1.0 - pos } else { pos }
    };
    let norm_sub = |v: f64| -> f32 {
        let pos = ((v - min_sub) / span_sub).clamp(0.0, 1.0) as f32;
        if ch.y2_axis.reverse { 1.0 - pos } else { pos }
    };
    let zero_y_main = py0 + ph * norm_main(0.0);
    let zero_x_main = px0 + pw * norm_main(0.0);

    let fmt_axis_tick = |v: f64, fmt: &str| -> String {
        if fmt.is_empty() {
            crate::model::format_number(v)
        } else {
            crate::style::format_value_in(date_system, &crate::model::Value::Number(v), fmt)
        }
    };
    let lbl_caps = crate::chart_engine::chart_label_capabilities(ch);
    let has_data_labels = crate::chart_engine::chart_has_visible_data_labels(ch);
    let lbl_pos = crate::chart_engine::effective_label_position(ch.kind, &ch.label_opts.position);
    let raw_y_lbl_fmt = ch.effective_y_axis().num_fmt;
    let lbl_fmt = if !ch.label_opts.num_fmt.is_empty() {
        ch.label_opts.num_fmt.as_str()
    } else {
        raw_y_lbl_fmt.as_str()
    };
    let fmt_data_label = |v: f64| -> String {
        crate::chart_engine::format_chart_number(v, lbl_fmt, date_system)
    };
    let pdf_ser_name = |s: &crate::charts::Series, si: usize| -> String {
        if s.name.is_empty() {
            format!("系列 {}", si + 1)
        } else {
            s.name.clone()
        }
    };
    let pdf_cat_name = |s: &crate::charts::Series, i: usize| -> String {
        s.cats
            .get(i)
            .filter(|c| !c.is_empty())
            .cloned()
            .unwrap_or_else(|| format!("{}", i + 1))
    };

    // 散点图 / 气泡图全局共享横轴范围，避免多系列各自归一化导致 X 坐标错位
    let scatter_x_bounds: Option<(f64, f64)> = {
        let mut lo = f64::INFINITY;
        let mut hi = f64::NEG_INFINITY;
        for &(_, se) in &vis_series {
            if matches!(se.effective_kind(ch.kind), ChartKind::Scatter | ChartKind::Bubble) {
                // Implicit and explicit coordinates share this axis. Only
                // points with both coordinates can contribute to the bounds.
                for (i, &yv) in se.vals.iter().enumerate() {
                    let xv = se.scatter_x(i);
                    if xv.is_finite() && yv.is_finite() {
                        lo = lo.min(xv);
                        hi = hi.max(xv);
                    }
                }
            }
        }
        if lo.is_finite() && hi.is_finite() {
            let eff_lo = ch.x_axis.min.unwrap_or(lo);
            let eff_hi = ch.x_axis.max.unwrap_or(hi);
            let span = (eff_hi - eff_lo).max(1e-9);
            Some((eff_lo, span))
        } else {
            None
        }
    };

    // 绘制笛卡尔主网格线、坐标轴、零基准线与刻度标签
    if !is_non_cartesian {
        let main_ticks = axis_tick_values(min_main, max_main, step_main);
        if is_horizontal {
            // 条形图：垂直主网格线 + X 数值刻度 + Y 分类标签
            for &v in &main_ticks {
                let frac = norm_main(v);
                if y_ax.show_major_grid && frac > 0.001 {
                    out.lines.push((px0 + pw * frac, py0, px0 + pw * frac, py0 + ph, 0.4, grid_col));
                }
                let txt = fmt_axis_tick(v, &y_fmt);
                let tw = out.tw(&txt, 7.0);
                chart_text(out, px0 + pw * frac - tw / 2.0, py0 - 9.0, 7.0, &txt, muted_fg);
            }
            out.lines.push((px0, py0, px0 + pw, py0, 0.5, axis_col));
            out.lines.push((px0, py0, px0, py0 + ph, 0.5, axis_col));
            if min_main < 0.0 && max_main > 0.0 {
                out.lines.push((zero_x_main, py0, zero_x_main, py0 + ph, 0.65, axis_col));
            }
            if n > 0 && n <= 14 {
                let gh = ph / n as f32;
                if let Some(cats) = vis_series.iter().map(|(_, se)| &se.cats).find(|c| !c.is_empty()) {
                    for (i, c) in cats.iter().take(n).enumerate() {
                        let tw = out.tw(c, 7.0);
                        let cy = py0 + ph - gh * (i as f32 + 0.5) - 2.5;
                        chart_text(out, (px0 - tw - 3.0).max(x + 2.0), cy, 7.0, c, muted_fg);
                    }
                }
            }
        } else {
            // 纵向图：水平主网格线 + 左 Y 轴刻度 + 可选次 Y 轴刻度 + X 轴标签
            for &v in &main_ticks {
                let frac = norm_main(v);
                if y_ax.show_major_grid && frac > 0.001 {
                    out.lines.push((px0, py0 + ph * frac, px0 + pw, py0 + ph * frac, 0.4, grid_col));
                }
                let txt = fmt_axis_tick(v, &y_fmt);
                let tw = out.tw(&txt, 7.0);
                chart_text(out, px0 - tw - 3.0, py0 + ph * frac - 2.5, 7.0, &txt, muted_fg);
            }
            out.lines.push((px0, py0, px0 + pw, py0, 0.5, axis_col));
            out.lines.push((px0, py0, px0, py0 + ph, 0.5, axis_col));
            if min_main < 0.0 && max_main > 0.0 {
                out.lines.push((px0, zero_y_main, px0 + pw, zero_y_main, 0.65, axis_col));
            }
            if has_sub {
                let sub_ticks = axis_tick_values(min_sub, max_sub, step_sub);
                for &v in &sub_ticks {
                    let frac = norm_sub(v);
                    let txt = fmt_axis_tick(v, &y2_fmt);
                    chart_text(out, px0 + pw + 3.0, py0 + ph * frac - 2.5, 7.0, &txt, muted_fg);
                }
            }
            let scatter = !vis_series.is_empty()
                && vis_series
                    .iter()
                    .all(|(_, se)| matches!(se.effective_kind(ch.kind), ChartKind::Scatter | ChartKind::Bubble));
            if scatter {
                if let Some((xmin, xspan)) = scatter_x_bounds {
                    let x_steps = 4usize;
                    for k in 0..=x_steps {
                        let frac = k as f64 / x_steps as f64;
                        let xv = xmin + xspan * if ch.x_axis.reverse { 1.0 - frac } else { frac };
                        let txt = crate::model::format_number(xv);
                        let tw = out.tw(&txt, 7.0);
                        chart_text(out, px0 + pw * frac as f32 - tw / 2.0, py0 - 9.0, 7.0, &txt, muted_fg);
                    }
                }
            } else if !matches!(ch.kind, ChartKind::Histogram | ChartKind::BoxWhisker | ChartKind::Waterfall)
                && n > 0
                && n <= 14
            {
                let gw = pw / n as f32;
                if let Some(cats) = vis_series.iter().map(|(_, se)| &se.cats).find(|c| !c.is_empty()) {
                    for (i, c) in cats.iter().take(n).enumerate() {
                        let tw = out.tw(c, 7.0);
                        chart_text(out, px0 + gw * (i as f32 + 0.5) - tw / 2.0, py0 - 9.0, 7.0, c, muted_fg);
                    }
                }
            }
        }
    }

    if is_pie_like {
        let cx = px0 + pw / 2.0;
        let cy = py0 + ph / 2.0;
        let outer = (pw.min(ph) / 2.0 - 4.0).max(4.0);
        let hole = if ch.kind == ChartKind::Doughnut {
            outer * ch.style.hole_size.clamp(15, 86) as f32 / 100.0
        } else {
            0.0
        };
        let step = (outer - hole) / vis_series.len().max(1) as f32;
        let mut outer_total = 0.0;
        // Preview triangulates a fan from the first vertex. Draw the outer
        // disk first and cover its centre with each inner disk in turn.
        for (ri, &(si, s)) in vis_series.iter().enumerate().rev() {
            let vals = &s.vals;
            let cats = &s.cats;
            let total = s.slice_total();
            if ri + 1 == vis_series.len() {
                outer_total = total;
            }
            let inner_r = hole + ri as f32 * step;
            let rad = inner_r + step;
            if ri > 0 {
                // Equal proportions in successive years still need a visible boundary.
                let mut pts = circle_polygon(cx, cy, inner_r, 72);
                pts.push(pts[0]);
                out.stroke_polys.push(StrokePoly {
                    pts,
                    width: 0.9_f32.min(step * 0.25),
                    color: bg_col,
                    dash: Vec::new(),
                });
            }
            if total <= 0.0 {
                out.polys.push((circle_polygon(cx, cy, rad, 36), bg_col));
                continue;
            }
            let mut start_a = std::f32::consts::FRAC_PI_2 - (ch.style.first_slice_ang as f32).to_radians();
            let mut slice_labels: Vec<(usize, f32, f64, [u8; 3])> = Vec::new();
            for (i, v) in vals.iter().enumerate() {
                if !v.is_finite() || *v <= 0.0 {
                    continue;
                }
                let sweep = (*v / total) as f32 * std::f32::consts::TAU;
                let mid_a = start_a - sweep * 0.5;
                let steps = ((sweep / 0.15).ceil() as usize).max(2);
                let mut pts = vec![(cx, cy)];
                for k in 0..=steps {
                    let t = start_a - sweep * (k as f32 / steps as f32);
                    pts.push((cx + rad * t.cos(), cy + rad * t.sin()));
                }
                let scol = gray_shade(i, th.palette[i % th.palette.len()]);
                out.polys.push((pts, scol));
                slice_labels.push((i, mid_a, *v, scol));
                start_a -= sweep;
            }
            if has_data_labels && rad >= 14.0 {
                let ser_name = pdf_ser_name(s, si);
                let lr = if lbl_pos == "inEnd" {
                    inner_r + (rad - inner_r) * 0.78
                } else if ch.kind == ChartKind::Doughnut {
                    (rad + inner_r) * 0.5
                } else if lbl_pos == "ctr" {
                    rad * 0.58
                } else {
                    rad * 0.65
                };
                for (i, mid_a, v, scol) in slice_labels {
                    if v / total < 0.04 {
                        continue;
                    }
                    let cat_s = cats
                        .get(i)
                        .filter(|s| !s.is_empty())
                        .cloned()
                        .unwrap_or_else(|| format!("项 {}", i + 1));
                    let val_s = fmt_data_label(v);
                    let pct_s = crate::chart_engine::format_percent(v / total);
                    let txt = crate::chart_engine::compose_data_label(
                        ch,
                        lbl_caps,
                        Some(&ser_name),
                        Some(&cat_s),
                        Some(&val_s),
                        Some(&pct_s),
                        " ",
                    );
                    if txt.is_empty() {
                        continue;
                    }
                    let tw = out.tw(&txt, 6.5);
                    let lx = cx + lr * mid_a.cos() - tw * 0.5;
                    let ly = cy + lr * mid_a.sin() - 2.2;
                    chart_text(out, lx, ly, 6.5, &txt, contrast_on(scol));
                }
            }
        }
        if hole > 0.0 && !vis_series.is_empty() {
            let hole_col = if bw || ch.style.transparent_bg {
                [255, 255, 255]
            } else {
                th.bg
            };
            out.polys.push((circle_polygon(cx, cy, hole, 36), hole_col));
            if ch.analytics.show_center_kpi && hole >= 16.0 && outer_total > 0.0 {
                let kpi_val = fmt_data_label(outer_total);
                let vw = out.tw(&kpi_val, 8.0);
                chart_text(out, cx - vw * 0.5, cy + 1.0, 8.0, &kpi_val, title_fg);
                let kpi_lbl = if ch.analytics.center_kpi_title.is_empty() {
                    "总计"
                } else {
                    ch.analytics.center_kpi_title.as_str()
                };
                let lw = out.tw(kpi_lbl, 6.5);
                chart_text(out, cx - lw * 0.5, cy - 8.0, 6.5, kpi_lbl, muted_fg);
            }
        }
    } else if matches!(ch.kind, ChartKind::Radar) {
        let groups = n.max(2);
        let (lo, hi) = crate::chart_engine::radar_bounds(&vis_series);
        let cx = px0 + pw / 2.0;
        let cy = py0 + ph / 2.0;
        let rad = (pw.min(ph) / 2.0 - 12.0).max(6.0);
        // 蜘蛛网格（4 圈同心多边形 + 径向辐条 + 分类标签）
        if groups >= 3 {
            for ring in 1..=4 {
                let rr = rad * (ring as f32 / 4.0);
                for k in 0..groups {
                    let a0 = std::f32::consts::FRAC_PI_2 - k as f32 * std::f32::consts::TAU / groups as f32;
                    let a1 = std::f32::consts::FRAC_PI_2 - ((k + 1) % groups) as f32 * std::f32::consts::TAU / groups as f32;
                    out.lines.push((
                        cx + rr * a0.cos(),
                        cy + rr * a0.sin(),
                        cx + rr * a1.cos(),
                        cy + rr * a1.sin(),
                        0.4,
                        grid_col,
                    ));
                }
            }
            let cats = vis_series.first().map(|(_, s)| s.cats.as_slice()).unwrap_or(&[]);
            for k in 0..groups {
                let a = std::f32::consts::FRAC_PI_2 - k as f32 * std::f32::consts::TAU / groups as f32;
                out.lines.push((cx, cy, cx + rad * a.cos(), cy + rad * a.sin(), 0.4, grid_col));
                if let Some(c) = cats.get(k).filter(|s| !s.is_empty()) {
                    let tw = out.tw(c, 6.5);
                    let lx = cx + (rad + 7.0) * a.cos() - tw * 0.5;
                    let ly = cy + (rad + 7.0) * a.sin() - 2.0;
                    chart_text(out, lx, ly, 6.5, c, muted_fg);
                }
            }
        }
        for &(si, se) in &vis_series {
            let color = gray_shade(si, crate::chart_engine::series_rgb(ch, si));
            let outline =
                crate::chart_engine::RadarOutline::new(se.vals.iter().copied(), groups, ch);
            let pts: Vec<Option<(f32, f32)>> = outline
                .points
                .iter()
                .enumerate()
                .map(|(i, v)| {
                    let ang = std::f32::consts::FRAC_PI_2
                        - i as f32 * std::f32::consts::TAU / groups as f32;
                    let r = rad * (((*v)? - lo) / (hi - lo)).clamp(0., 1.) as f32;
                    Some((cx + r * ang.cos(), cy + r * ang.sin()))
                })
                .collect();
            let area: Vec<(f32, f32)> = pts.iter().flatten().copied().collect();
            if ch.radar_style == "filled" && area.len() >= 3 {
                let mix = |c: u8, bg_c: u8| ((c as u16 + bg_c as u16) / 2) as u8;
                let fill = [
                    mix(color[0], bg_col[0]),
                    mix(color[1], bg_col[1]),
                    mix(color[2], bg_col[2]),
                ];
                out.polys.push((area.clone(), fill));
            }
            for &(a, b) in &outline.edges {
                if let (Some(a), Some(b)) = (pts[a], pts[b]) {
                    out.lines.push((a.0, a.1, b.0, b.1, 1.2, color));
                }
            }
            if ch.radar_style != "filled" {
                for a in &area {
                    out.rects.push((a.0 - 1.5, a.1 - 1.5, 3.0, 3.0, color));
                }
            }
            if has_data_labels {
                let ser_name = pdf_ser_name(se, si);
                let cats = vis_series.first().map(|(_, s)| s.cats.as_slice()).unwrap_or(&[]);
                for (i, (&v, pt)) in se.vals.iter().zip(&pts).enumerate() {
                    let Some((px, py)) = pt.filter(|_| v.is_finite()) else {
                        continue;
                    };
                    let cat_s = cats
                        .get(i)
                        .filter(|c| !c.is_empty())
                        .cloned()
                        .unwrap_or_else(|| format!("维度 {}", i + 1));
                    let val_s = fmt_data_label(v);
                    let txt = crate::chart_engine::compose_data_label(
                        ch,
                        lbl_caps,
                        Some(&ser_name),
                        Some(&cat_s),
                        Some(&val_s),
                        None,
                        " · ",
                    );
                    if !txt.is_empty() {
                        let tw = out.tw(&txt, 6.0);
                        chart_text(out, px - tw * 0.5, py + 3.0, 6.0, &txt, text_fg);
                    }
                }
            }
        }
    } else if matches!(ch.kind, ChartKind::Waterfall) {
        let slot = pw / wf_bars.len().max(1) as f32;
        let b_w = (slot * 0.62).max(2.0);
        let wf_ser = vis_series
            .first()
            .map(|&(si, s)| pdf_ser_name(s, si))
            .unwrap_or_default();
        for (i, b) in wf_bars.iter().enumerate() {
            let bx = px0 + i as f32 * slot + (slot - b_w) * 0.5;
            let ya = py0 + ph * norm_main(b.y_start);
            let yb = py0 + ph * norm_main(b.y_end);
            let col = gray_shade(
                i,
                match b.kind {
                    crate::chart_engine::WaterfallBarKind::Increase => th.pos_color,
                    crate::chart_engine::WaterfallBarKind::Decrease => th.neg_color,
                    crate::chart_engine::WaterfallBarKind::Total => th.total_color,
                },
            );
            out.rects.push((bx, ya.min(yb), b_w, (ya - yb).abs().max(1.5), col));
            if i + 1 < wf_bars.len() {
                let nx = px0 + (i + 1) as f32 * slot + (slot - b_w) * 0.5;
                out.lines.push((bx + b_w, yb, nx, yb, 0.5, axis_col));
            }
            if wf_bars.len() <= 14 && !b.label.is_empty() {
                let tw = out.tw(&b.label, 6.5);
                chart_text(out, bx + b_w * 0.5 - tw * 0.5, py0 - 9.0, 6.5, &b.label, muted_fg);
            }
            if has_data_labels && wf_bars.len() <= 24 {
                let val_s = fmt_data_label(b.delta);
                let txt = crate::chart_engine::compose_data_label(
                    ch,
                    lbl_caps,
                    Some(&wf_ser),
                    Some(&b.label),
                    Some(&val_s),
                    None,
                    " · ",
                );
                if !txt.is_empty() {
                    let tw = out.tw(&txt, 6.5);
                    let (ly, fg) = match lbl_pos {
                        "ctr" => ((ya + yb) * 0.5 - 2.0, contrast_on(col)),
                        "inEnd" => (ya.max(yb) - 7.5, contrast_on(col)),
                        "inBase" => (ya.min(yb) + 2.0, contrast_on(col)),
                        _ => (
                            if b.y_end >= b.y_start {
                                ya.max(yb) + 2.0
                            } else {
                                ya.min(yb) - 7.5
                            },
                            text_fg,
                        ),
                    };
                    chart_text(out, bx + b_w * 0.5 - tw * 0.5, ly, 6.5, &txt, fg);
                }
            }
        }
    } else if matches!(ch.kind, ChartKind::Funnel) {
        if let Some(&(si, s)) = vis_series.first() {
            let stages = crate::chart_engine::compute_funnel(s);
            let cnt = stages.len().max(1);
            let rh = (ph / cnt as f32).min(24.0);
            let cx = px0 + pw * 0.5;
            let ser_name = pdf_ser_name(s, si);
            for (i, st) in stages.iter().enumerate() {
                let wt = pw * 0.72 * st.width_frac as f32;
                let wb_s = stages
                    .get(i + 1)
                    .map(|nx| pw * 0.72 * nx.width_frac as f32)
                    .unwrap_or(wt * 0.8);
                let y_top = py0 + ph - i as f32 * rh - 2.0;
                let y_bot = y_top - rh + 4.0;
                let col = gray_shade(i, th.palette[i % th.palette.len()]);
                out.polys.push((
                    vec![
                        (cx - wt * 0.5, y_top),
                        (cx + wt * 0.5, y_top),
                        (cx + wb_s * 0.5, y_bot),
                        (cx - wb_s * 0.5, y_bot),
                    ],
                    col,
                ));
                if has_data_labels && rh >= 10.0 {
                    let val_s = fmt_data_label(st.value);
                    let pct_s = st
                        .step_conv
                        .or(st.total_conv)
                        .map(crate::chart_engine::format_percent);
                    let lbl = crate::chart_engine::compose_data_label(
                        ch,
                        lbl_caps,
                        Some(&ser_name),
                        Some(&st.label),
                        Some(&val_s),
                        pct_s.as_deref(),
                        " · ",
                    );
                    if !lbl.is_empty() {
                        let tw = out.tw(&lbl, 6.5);
                        if lbl_pos == "outEnd" {
                            chart_text(out, cx + wt.max(wb_s) * 0.5 + 4.0, (y_top + y_bot) * 0.5 - 2.0, 6.5, &lbl, text_fg);
                        } else if tw <= wt.max(wb_s) + 12.0 {
                            chart_text(out, cx - tw * 0.5, (y_top + y_bot) * 0.5 - 2.0, 6.5, &lbl, contrast_on(col));
                        }
                    }
                }
            }
        }
    } else if matches!(ch.kind, ChartKind::Treemap) {
        if let Some(&(si, s)) = vis_series.first() {
            let ser_name = pdf_ser_name(s, si);
            for (i, t) in crate::chart_engine::compute_treemap(s, px0, py0, pw, ph)
                .into_iter()
                .enumerate()
            {
                let ry = py0 + ph - (t.y - py0) - t.h;
                let col = gray_shade(i, th.palette[i % th.palette.len()]);
                out.rects.push((t.x, ry, t.w.max(1.0), t.h.max(1.0), col));
                if has_data_labels && t.w > 24.0 && t.h > 12.0 {
                    let val_s = fmt_data_label(t.value);
                    let pct_s = crate::chart_engine::format_percent(t.share);
                    let txt = crate::chart_engine::compose_data_label(
                        ch,
                        lbl_caps,
                        Some(&ser_name),
                        Some(&t.label),
                        Some(&val_s),
                        Some(&pct_s),
                        " · ",
                    );
                    if !txt.is_empty() {
                        let tw = out.tw(&txt, 6.0);
                        if tw <= t.w - 2.0 {
                            let lc = contrast_on(col);
                            let ly = match lbl_pos {
                                "inEnd" => ry + t.h - 8.0,
                                "inBase" => ry + 2.5,
                                _ => ry + t.h * 0.5 - 2.2,
                            };
                            chart_text(out, t.x + (t.w - tw) * 0.5, ly, 6.0, &txt, lc);
                        }
                    }
                }
            }
        }
    } else if matches!(ch.kind, ChartKind::Histogram) {
        let slot = pw / hist_bins.len().max(1) as f32;
        let col = gray_shade(0, crate::chart_engine::series_rgb(ch, 0));
        let total_c = hist_bins.iter().map(|b| b.count).sum::<usize>().max(1) as f64;
        let hist_ser = vis_series
            .first()
            .map(|&(si, s)| pdf_ser_name(s, si))
            .unwrap_or_else(|| "频数".into());
        let mut ppts = Vec::new();
        let stride = (hist_bins.len() / 6).max(1);
        for (i, b) in hist_bins.iter().enumerate() {
            let bx = px0 + i as f32 * slot + 1.0;
            let b_w = (slot - 2.0).max(1.5);
            let vy = py0 + ph * norm_main(b.count as f64);
            let bh = (vy - zero_y_main).abs();
            out.rects.push((bx, zero_y_main.min(vy), b_w, bh, col));
            ppts.push((bx + b_w * 0.5, py0 + ph * b.cum_pct as f32));
            if i % stride == 0 && !b.label.is_empty() {
                let tw = out.tw(&b.label, 6.0);
                chart_text(out, bx + b_w * 0.5 - tw * 0.5, py0 - 9.0, 6.0, &b.label, muted_fg);
            }
            if has_data_labels && b.count > 0 && hist_bins.len() <= 24 {
                let cnt_s = b.count.to_string();
                let pct_s = crate::chart_engine::format_percent(b.count as f64 / total_c);
                let txt = crate::chart_engine::compose_data_label(
                    ch,
                    lbl_caps,
                    Some(&hist_ser),
                    Some(&b.label),
                    Some(&cnt_s),
                    Some(&pct_s),
                    " · ",
                );
                if !txt.is_empty() {
                    let tw = out.tw(&txt, 6.5);
                    let (ly, fg) = match lbl_pos {
                        "ctr" => (zero_y_main.min(vy) + bh * 0.5 - 2.0, contrast_on(col)),
                        "inEnd" => (vy - 7.5, contrast_on(col)),
                        "inBase" => (zero_y_main + 2.0, contrast_on(col)),
                        _ => (vy + 2.0, text_fg),
                    };
                    chart_text(out, bx + b_w * 0.5 - tw * 0.5, ly, 6.5, &txt, fg);
                }
            }
        }
        if ch.analytics.show_pareto_line && ppts.len() >= 2 {
            out.stroke_polys.push(StrokePoly {
                pts: ppts,
                width: 1.3,
                color: gray_shade(1, th.palette[1 % th.palette.len()]),
                dash: Vec::new(),
            });
        }
    } else if matches!(ch.kind, ChartKind::BoxWhisker) {
        let slot = pw / bw_boxes.len().max(1) as f32;
        let b_w = (slot * 0.42).max(4.0);
        let grouped = crate::chart_engine::box_whisker_is_category_grouped(ch);
        let single_ser = vis_series
            .first()
            .map(|&(si, s)| pdf_ser_name(s, si))
            .unwrap_or_default();
        for (i, b) in bw_boxes.iter().enumerate() {
            let cx = px0 + (i as f32 + 0.5) * slot;
            let y_of = |v: f64| py0 + ph * norm_main(v);
            let col = match b.series_index {
                Some(si) => gray_shade(si, crate::chart_engine::series_rgb(ch, si)),
                None => gray_shade(i, th.palette[i % th.palette.len()]),
            };
            let y_lo = y_of(b.whisker_lo);
            let y_hi = y_of(b.whisker_hi);
            out.lines.push((cx, y_lo, cx, y_hi, 1.0, col));
            out.lines.push((cx - b_w * 0.3, y_lo, cx + b_w * 0.3, y_lo, 1.0, col));
            out.lines.push((cx - b_w * 0.3, y_hi, cx + b_w * 0.3, y_hi, 1.0, col));
            let y1 = y_of(b.q1);
            let y3 = y_of(b.q3);
            out.rects.push((cx - b_w * 0.5, y1.min(y3), b_w, (y3 - y1).abs().max(2.0), col));
            let ym = y_of(b.median);
            out.lines.push((cx - b_w * 0.5, ym, cx + b_w * 0.5, ym, 1.6, contrast_on(col)));
            for &ov in &b.outliers {
                let yo = y_of(ov);
                out.rects.push((cx - 1.5, yo - 1.5, 3.0, 3.0, col));
            }
            if has_data_labels {
                let val_s = fmt_data_label(b.median);
                let ser_s = if grouped { single_ser.as_str() } else { b.label.as_str() };
                let cat_opt = grouped.then_some(b.label.as_str());
                let txt = crate::chart_engine::compose_data_label(
                    ch,
                    lbl_caps,
                    Some(ser_s),
                    cat_opt,
                    Some(&val_s),
                    None,
                    " · ",
                );
                if !txt.is_empty() {
                    let tw = out.tw(&txt, 6.0);
                    let (lx, ly) = match lbl_pos {
                        "b" => (cx - tw * 0.5, y_lo - 7.5),
                        "l" => (cx - b_w * 0.5 - tw - 2.5, ym - 2.0),
                        "r" => (cx + b_w * 0.5 + 2.5, ym - 2.0),
                        "ctr" => (cx - tw * 0.5, ym - 2.0),
                        _ => (cx - tw * 0.5, y_hi + 2.5),
                    };
                    chart_text(out, lx, ly, 6.0, &txt, text_fg);
                }
            }
            if bw_boxes.len() <= 14 && !b.label.is_empty() {
                let tw = out.tw(&b.label, 6.5);
                chart_text(out, cx - tw * 0.5, py0 - 9.0, 6.5, &b.label, muted_fg);
            }
        }
    } else {
        let clustered_col_slots: Vec<usize> = vis_series
            .iter()
            .filter(|(_, s)| s.effective_kind(ch.kind) == ChartKind::Column)
            .map(|(i, _)| *i)
            .collect();
        let clustered_bar_slots: Vec<usize> = vis_series
            .iter()
            .filter(|(_, s)| s.effective_kind(ch.kind) == ChartKind::Bar)
            .map(|(i, _)| *i)
            .collect();
        let max_bubble_sz: f64 = vis_series
            .iter()
            .filter(|(_, s)| s.effective_kind(ch.kind) == ChartKind::Bubble)
            .flat_map(|(_, s)| s.sizes.iter().copied())
            .filter(|v| v.is_finite() && *v > 0.0)
            .fold(0.0f64, f64::max)
            .max(1.0);
        let groups = n.max(1);
        let gw = pw / groups as f32;
        let gh = ph / groups as f32;
        let bw_col_clustered = (gw * 0.7 / clustered_col_slots.len().max(1) as f32).max(1.5);
        let bw_col_stacked = (gw * 0.62).max(2.0);
        let bh_bar_clustered = (gh * 0.7 / clustered_bar_slots.len().max(1) as f32).max(1.5);
        let bh_bar_stacked = (gh * 0.62).max(2.0);

        // 100% 堆积各分类绝对值总和（分别按柱/条/面积计算）
        let cat_abs_totals = |pred: fn(ChartKind) -> bool| -> Vec<f64> {
            let mut tot = vec![0.0f64; n];
            for &(_, s) in &vis_series {
                if !pred(s.effective_kind(ch.kind)) {
                    continue;
                }
                for (i, &v) in s.vals.iter().enumerate().take(n) {
                    if v.is_finite() {
                        tot[i] += v.abs();
                    }
                }
            }
            tot
        };
        let col_stack_tot = cat_abs_totals(|k| matches!(k, ChartKind::ColumnStacked | ChartKind::ColumnStacked100));
        let bar_stack_tot = cat_abs_totals(|k| matches!(k, ChartKind::BarStacked | ChartKind::BarStacked100));
        let area_stack_tot = cat_abs_totals(|k| matches!(k, ChartKind::AreaStacked | ChartKind::AreaStacked100));
        let line_stack_tot = cat_abs_totals(|k| k == ChartKind::LineStacked);

        let mut col_pos_acc = vec![0.0f64; n];
        let mut col_neg_acc = vec![0.0f64; n];
        let mut bar_pos_acc = vec![0.0f64; n];
        let mut bar_neg_acc = vec![0.0f64; n];
        let mut area_stack_acc = vec![0.0f64; n];
        let mut line_stack_acc = vec![0.0f64; n];

        for &(si, se) in &vis_series {
            let color = gray_shade(si, crate::chart_engine::series_rgb(ch, si));
            let norm_v = |v: f64| -> f32 {
                if se.secondary {
                    norm_sub(v)
                } else {
                    norm_main(v)
                }
            };
            let zero_y = py0 + ph * norm_v(0.0);
            let zero_x = px0 + pw * norm_v(0.0);
            let sk = se.effective_kind(ch.kind);
            let xy = matches!(sk, ChartKind::Scatter | ChartKind::Bubble);
            let (xmin, xspan) = scatter_x_bounds.unwrap_or((1.0, se.vals.len().saturating_sub(1).max(1) as f64));
            let project_x = |tx: f64| {
                let frac = if xy { (tx - xmin) / xspan } else { (tx - 0.5) / n.max(1) as f64 };
                if xy && ch.x_axis.reverse { 1.0 - frac } else { frac }
            };
            let in_bounds = |xv: f64, yv: f64| {
                let (lo, hi) = if se.secondary { (min_sub,max_sub) } else { (min_main,max_main) };
                xv.is_finite() && xv >= xmin && xv <= xmin + xspan && yv >= lo && yv <= hi
            };
            match sk {
                ChartKind::Line | ChartKind::LineStacked | ChartKind::Scatter | ChartKind::Bubble => {
                    let is_scatter = matches!(sk, ChartKind::Scatter | ChartKind::Bubble);
                    let is_bubble = sk == ChartKind::Bubble;
                    let mut pts_meta: Vec<(usize, f32, f32, f64)> = Vec::new();
                    for (i, &v) in se.vals.iter().enumerate() {
                        let v = if v.is_finite() { v }
                            else if !is_scatter && ch.style.blank_policy == crate::charts::BlankPolicy::Zero { 0.0 }
                            else { continue; };
                        let yv = if sk == ChartKind::LineStacked {
                            if let Some(acc) = line_stack_acc.get_mut(i) {
                                *acc += v;
                                *acc
                            } else {
                                v
                            }
                        } else {
                            v
                        };
                        let xv = if xy { se.scatter_x(i) } else { (i + 1) as f64 };
                        if is_scatter && !in_bounds(xv, yv) { continue; }
                        let fx = project_x(xv);
                        let px = px0 + pw * fx as f32;
                        let py = py0 + ph * norm_v(yv);
                        if px.is_finite() && py.is_finite() {
                            pts_meta.push((i, px, py, v));
                        }
                    }
                    let pts: Vec<(f32, f32)> = pts_meta.iter().map(|&(_, px, py, _)| (px, py)).collect();
                    if !is_scatter {
                        for run in crate::chart_engine::line_runs(&pts_meta, ch.style.blank_policy) {
                            if run.len() < 2 { continue; }
                            let sampled = decimate_pdf_polyline(run.iter().map(|p| (p.1,p.2)).collect(), 1000);
                            out.stroke_polys.push(StrokePoly {
                                pts: crate::chart_engine::step_vertices(sampled, se.stepped),
                                width: 1.5,
                                color,
                                dash: Vec::new(),
                            });
                        }
                    }
                    if is_bubble {
                        let max_r = (pw.min(ph) * 0.14).clamp(6.0, 18.0);
                        let step = if pts_meta.len() > 500 { pts_meta.len() / 500 } else { 1 };
                        for &(idx, px, py, _) in pts_meta.iter().step_by(step.max(1)) {
                            let sz = se
                                .sizes
                                .get(idx)
                                .copied()
                                .filter(|s| s.is_finite() && *s > 0.0)
                                .unwrap_or(max_bubble_sz * 0.25);
                            let r = (2.5 + (max_r - 2.5) * (sz / max_bubble_sz).sqrt() as f32)
                                .clamp(2.5, max_r);
                            let mut poly = circle_polygon(px, py, r, 20);
                            for (x, y) in &mut poly {
                                *x = x.clamp(px0, px0 + pw);
                                *y = y.clamp(py0, py0 + ph);
                            }
                            let mut ring = poly.clone();
                            if let Some(&first) = poly.first() {
                                ring.push(first);
                            }
                            out.polys.push((poly, color));
                            out.stroke_polys.push(StrokePoly {
                                pts: ring,
                                width: 0.7,
                                color: bg_col,
                                dash: Vec::new(),
                            });
                        }
                    } else if is_scatter || (se.marker != crate::charts::MarkerStyle::None && pts.len() <= 60) {
                        let r = if is_scatter { 2.0 } else { 1.5 };
                        let step = if pts.len() > 2000 { pts.len() / 2000 } else { 1 };
                        for p in pts.iter().step_by(step.max(1)) {
                            // The centre was checked against the data domain above.
                            // An endpoint on the axis still has a full, centred marker.
                            out.rects.push((p.0 - r, p.1 - r, r * 2.0, r * 2.0, color));
                        }
                    }
                    if has_data_labels && pts_meta.len() <= 32 {
                        let ser_name = pdf_ser_name(se, si);
                        for &(idx, px, py, raw_v) in &pts_meta {
                            let cat_s = if is_scatter {
                                se.cats
                                    .get(idx)
                                    .filter(|c| !c.is_empty())
                                    .cloned()
                                    .unwrap_or_else(|| {
                                        let xv = se.scatter_x(idx);
                                        crate::model::format_number(xv)
                                    })
                            } else {
                                pdf_cat_name(se, idx)
                            };
                            let val_s = fmt_data_label(raw_v);
                            let pct_s = (sk == ChartKind::LineStacked).then(|| {
                                let den = line_stack_tot.get(idx).copied().unwrap_or(1.0).max(1e-9);
                                crate::chart_engine::format_percent(raw_v.abs() / den)
                            });
                            let txt = crate::chart_engine::compose_data_label(
                                ch,
                                lbl_caps,
                                Some(&ser_name),
                                Some(&cat_s),
                                Some(&val_s),
                                pct_s.as_deref(),
                                " · ",
                            );
                            if !txt.is_empty() {
                                let tw = out.tw(&txt, 6.5);
                                let (lx, ly) = match lbl_pos {
                                    "b" | "inBase" => (px - tw * 0.5, py - 8.5),
                                    "l" => (px - tw - 4.0, py - 2.0),
                                    "r" => (px + 4.0, py - 2.0),
                                    "ctr" => (px - tw * 0.5, py - 2.0),
                                    _ => (px - tw * 0.5, py + 3.5),
                                };
                                if tw <= pw && ph >= 9.0 {
                                    chart_text(out, lx.clamp(px0, (px0 + pw - tw).max(px0)),
                                        ly.clamp(py0, py0 + ph - 8.0), 6.5, &txt, text_fg);
                                }
                            }
                        }
                    }
                }
                ChartKind::Area => {
                    let step = if se.vals.len() > 1 {
                        pw / (se.vals.len() as f32 - 1.0)
                    } else {
                        0.0
                    };
                    let mut inner = Vec::with_capacity(se.vals.len().min(2048));
                    let mut pts_meta: Vec<(usize, f32, f32, f64)> = Vec::new();
                    for (i, v) in se.vals.iter().enumerate() {
                        if v.is_finite() {
                            let px = px0 + step * i as f32;
                            let py = py0 + ph * norm_v(*v);
                            inner.push((px, py));
                            pts_meta.push((i, px, py, *v));
                        }
                    }
                    let inner = decimate_pdf_polyline(inner, 1000);
                    let mut pts = Vec::with_capacity(inner.len() + 2);
                    pts.push((px0, zero_y));
                    pts.extend(inner);
                    pts.push((px0 + step * (se.vals.len().saturating_sub(1)) as f32, zero_y));
                    out.polys.push((pts, color));
                    if has_data_labels && pts_meta.len() <= 32 {
                        let ser_name = pdf_ser_name(se, si);
                        for &(idx, px, py, raw_v) in &pts_meta {
                            let cat_s = pdf_cat_name(se, idx);
                            let val_s = fmt_data_label(raw_v);
                            let txt = crate::chart_engine::compose_data_label(
                                ch,
                                lbl_caps,
                                Some(&ser_name),
                                Some(&cat_s),
                                Some(&val_s),
                                None,
                                " · ",
                            );
                            if !txt.is_empty() {
                                let tw = out.tw(&txt, 6.5);
                                let (lx, ly) = match lbl_pos {
                                    "b" | "inBase" => (px - tw * 0.5, py - 8.5),
                                    "l" => (px - tw - 4.0, py - 2.0),
                                    "r" => (px + 4.0, py - 2.0),
                                    "ctr" => (px - tw * 0.5, py - 2.0),
                                    _ => (px - tw * 0.5, py + 3.5),
                                };
                                chart_text(out, lx, ly, 6.5, &txt, text_fg);
                            }
                        }
                    }
                }
                ChartKind::AreaStacked | ChartKind::AreaStacked100 => {
                    let count = se.vals.len().min(n);
                    let step = if count > 1 {
                        pw / (count as f32 - 1.0)
                    } else {
                        0.0
                    };
                    let mut top_pts = Vec::with_capacity(count);
                    let mut bot_pts = Vec::with_capacity(count);
                    let mut pts_meta: Vec<(usize, f32, f32, f64)> = Vec::new();
                    for i in 0..count {
                        let v = se.vals[i];
                        let dv = if v.is_finite() && v > 0.0 {
                            if sk == ChartKind::AreaStacked100 {
                                let den = area_stack_tot[i];
                                if den > 0.0 { v / den } else { 0.0 }
                            } else {
                                v
                            }
                        } else {
                            0.0
                        };
                        let y_bot = py0 + ph * norm_v(area_stack_acc[i]);
                        area_stack_acc[i] += dv;
                        let y_top = py0 + ph * norm_v(area_stack_acc[i]);
                        let px_i = px0 + step * i as f32;
                        top_pts.push((px_i, y_top));
                        bot_pts.push((px_i, y_bot));
                        if v.is_finite() {
                            pts_meta.push((i, px_i, y_top, v));
                        }
                    }
                    if top_pts.len() >= 2 {
                        let mut top_pts = decimate_pdf_polyline(top_pts, 1000);
                        let mut bot_pts = decimate_pdf_polyline(bot_pts, 1000);
                        bot_pts.reverse();
                        top_pts.extend(bot_pts);
                        out.polys.push((top_pts, color));
                    }
                    if has_data_labels && pts_meta.len() <= 32 {
                        let ser_name = pdf_ser_name(se, si);
                        for &(idx, px, py, raw_v) in &pts_meta {
                            let cat_s = pdf_cat_name(se, idx);
                            let val_s = fmt_data_label(raw_v);
                            let den = area_stack_tot.get(idx).copied().unwrap_or(1.0).max(1e-9);
                            let pct_s = crate::chart_engine::format_percent(raw_v.abs() / den);
                            let txt = crate::chart_engine::compose_data_label(
                                ch,
                                lbl_caps,
                                Some(&ser_name),
                                Some(&cat_s),
                                Some(&val_s),
                                Some(&pct_s),
                                " · ",
                            );
                            if !txt.is_empty() {
                                let tw = out.tw(&txt, 6.5);
                                let (lx, ly) = match lbl_pos {
                                    "b" | "inBase" => (px - tw * 0.5, py - 8.5),
                                    "l" => (px - tw - 4.0, py - 2.0),
                                    "r" => (px + 4.0, py - 2.0),
                                    "ctr" => (px - tw * 0.5, py - 2.0),
                                    _ => (px - tw * 0.5, py + 3.5),
                                };
                                chart_text(out, lx, ly, 6.5, &txt, text_fg);
                            }
                        }
                    }
                }
                ChartKind::ColumnStacked | ChartKind::ColumnStacked100 => {
                    let ser_name = pdf_ser_name(se, si);
                    for (i, &v) in se.vals.iter().enumerate().take(n) {
                        if !v.is_finite() {
                            continue;
                        }
                        let dv = if sk == ChartKind::ColumnStacked100 {
                            let den = col_stack_tot[i];
                            if den == 0.0 || v == 0.0 {
                                continue;
                            }
                            v / den
                        } else {
                            v
                        };
                        let acc = if dv >= 0.0 {
                            &mut col_pos_acc[i]
                        } else {
                            &mut col_neg_acc[i]
                        };
                        let v0 = *acc;
                        *acc += dv;
                        let v1 = *acc;
                        let bx = px0 + gw * (i as f32 + 0.19);
                        let y0 = py0 + ph * norm_v(v0);
                        let y1 = py0 + ph * norm_v(v1);
                        let by = y0.min(y1);
                        let bh = (y1 - y0).abs();
                        out.rects.push((bx, by, bw_col_stacked, bh, color));
                        if has_data_labels && n <= 24 && bh >= 9.0 {
                            let cat_s = pdf_cat_name(se, i);
                            let val_s = fmt_data_label(v);
                            let den = col_stack_tot[i].max(1e-9);
                            let pct_s = crate::chart_engine::format_percent(v.abs() / den);
                            let txt = crate::chart_engine::compose_data_label(
                                ch,
                                lbl_caps,
                                Some(&ser_name),
                                Some(&cat_s),
                                Some(&val_s),
                                Some(&pct_s),
                                " · ",
                            );
                            if !txt.is_empty() {
                                let tw = out.tw(&txt, 6.0);
                                if tw <= bw_col_stacked + 10.0 {
                                    let ly = match lbl_pos {
                                        "inEnd" => if v >= 0.0 { by + bh - 7.5 } else { by + 2.0 },
                                        "inBase" => if v >= 0.0 { by + 2.0 } else { by + bh - 7.5 },
                                        _ => by + bh * 0.5 - 2.0,
                                    };
                                    chart_text(
                                        out,
                                        bx + (bw_col_stacked - tw) * 0.5,
                                        ly,
                                        6.0,
                                        &txt,
                                        contrast_on(color),
                                    );
                                }
                            }
                        }
                    }
                }
                ChartKind::BarStacked | ChartKind::BarStacked100 => {
                    let ser_name = pdf_ser_name(se, si);
                    for (i, &v) in se.vals.iter().enumerate().take(n) {
                        if !v.is_finite() {
                            continue;
                        }
                        let dv = if sk == ChartKind::BarStacked100 {
                            let den = bar_stack_tot[i];
                            if den == 0.0 || v == 0.0 {
                                continue;
                            }
                            v / den
                        } else {
                            v
                        };
                        let acc = if dv >= 0.0 {
                            &mut bar_pos_acc[i]
                        } else {
                            &mut bar_neg_acc[i]
                        };
                        let v0 = *acc;
                        *acc += dv;
                        let v1 = *acc;
                        let x0 = px0 + pw * norm_v(v0);
                        let x1 = px0 + pw * norm_v(v1);
                        let bx = x0.min(x1);
                        let bw_bar = (x1 - x0).abs();
                        let by = py0 + ph - gh * (i as f32 + 0.81);
                        out.rects.push((bx, by, bw_bar, bh_bar_stacked, color));
                        if has_data_labels && n <= 24 && bw_bar >= 14.0 {
                            let cat_s = pdf_cat_name(se, i);
                            let val_s = fmt_data_label(v);
                            let den = bar_stack_tot[i].max(1e-9);
                            let pct_s = crate::chart_engine::format_percent(v.abs() / den);
                            let txt = crate::chart_engine::compose_data_label(
                                ch,
                                lbl_caps,
                                Some(&ser_name),
                                Some(&cat_s),
                                Some(&val_s),
                                Some(&pct_s),
                                " · ",
                            );
                            if !txt.is_empty() {
                                let tw = out.tw(&txt, 6.0);
                                if tw <= bw_bar - 2.0 {
                                    let lx = match lbl_pos {
                                        "inEnd" => if v >= 0.0 { bx + bw_bar - tw - 2.0 } else { bx + 2.0 },
                                        "inBase" => if v >= 0.0 { bx + 2.0 } else { bx + bw_bar - tw - 2.0 },
                                        _ => bx + (bw_bar - tw) * 0.5,
                                    };
                                    chart_text(
                                        out,
                                        lx,
                                        by + bh_bar_stacked * 0.5 - 2.0,
                                        6.0,
                                        &txt,
                                        contrast_on(color),
                                    );
                                }
                            }
                        }
                    }
                }
                ChartKind::Bar => {
                    let slot = clustered_bar_slots.iter().position(|i| *i == si).unwrap_or(0);
                    let cnt = se.vals.len().min(n);
                    let ser_name = pdf_ser_name(se, si);
                    if cnt > 2000 {
                        let buckets = 1000usize;
                        for b in 0..buckets {
                            let lo = b * cnt / buckets;
                            let hi = ((b + 1) * cnt / buckets).min(cnt);
                            let mut best: Option<(usize, f64)> = None;
                            for (i, &v) in se.vals[lo..hi].iter().enumerate() {
                                if v.is_finite()
                                    && best.is_none_or(|(_, bv)| v.abs() > bv.abs())
                                {
                                    best = Some((lo + i, v));
                                }
                            }
                            if let Some((i, v)) = best {
                                let vx = px0 + pw * norm_v(v);
                                let bx = zero_x.min(vx);
                                let bw_bar = (vx - zero_x).abs();
                                let by = py0 + ph - gh * (i as f32 + 0.15) - bh_bar_clustered * (slot as f32 + 1.0);
                                out.rects.push((bx, by, bw_bar, bh_bar_clustered.max(0.4), color));
                            }
                        }
                    } else {
                        for (i, &v) in se.vals.iter().enumerate().take(n) {
                            if !v.is_finite() {
                                continue;
                            }
                            let vx = px0 + pw * norm_v(v);
                            let bx = zero_x.min(vx);
                            let bw_bar = (vx - zero_x).abs();
                            let by = py0 + ph - gh * (i as f32 + 0.15) - bh_bar_clustered * (slot as f32 + 1.0);
                            out.rects.push((bx, by, bw_bar, bh_bar_clustered, color));
                            if has_data_labels && cnt <= 32 {
                                let cat_s = pdf_cat_name(se, i);
                                let val_s = fmt_data_label(v);
                                let txt = crate::chart_engine::compose_data_label(
                                    ch,
                                    lbl_caps,
                                    Some(&ser_name),
                                    Some(&cat_s),
                                    Some(&val_s),
                                    None,
                                    " · ",
                                );
                                if !txt.is_empty() {
                                    let tw = out.tw(&txt, 6.5);
                                    let (lx, fg) = match lbl_pos {
                                        "ctr" => (bx + (bw_bar - tw) * 0.5, contrast_on(color)),
                                        "inEnd" => (
                                            if v >= 0.0 { bx + bw_bar - tw - 2.0 } else { bx + 2.0 },
                                            contrast_on(color),
                                        ),
                                        "inBase" => (
                                            if v >= 0.0 { bx + 2.0 } else { bx + bw_bar - tw - 2.0 },
                                            contrast_on(color),
                                        ),
                                        _ => (
                                            if v >= 0.0 { bx + bw_bar + 2.5 } else { bx - tw - 2.5 },
                                            text_fg,
                                        ),
                                    };
                                    chart_text(out, lx, by + bh_bar_clustered * 0.5 - 2.2, 6.5, &txt, fg);
                                }
                            }
                        }
                    }
                }
                _ => {
                    let slot = clustered_col_slots.iter().position(|i| *i == si).unwrap_or(0);
                    let cnt = se.vals.len();
                    let ser_name = pdf_ser_name(se, si);
                    if cnt > 2000 {
                        let buckets = 1000usize;
                        for b in 0..buckets {
                            let lo = b * cnt / buckets;
                            let hi = ((b + 1) * cnt / buckets).min(cnt);
                            let mut best: Option<(usize, f64)> = None;
                            for (i, &v) in se.vals[lo..hi].iter().enumerate() {
                                if v.is_finite()
                                    && best.is_none_or(|(_, bv)| v.abs() > bv.abs())
                                {
                                    best = Some((lo + i, v));
                                }
                            }
                            if let Some((i, v)) = best {
                                let vy = py0 + ph * norm_v(v);
                                let by = zero_y.min(vy);
                                let bh = (vy - zero_y).abs();
                                let bx = px0 + gw * (i as f32 + 0.15) + bw_col_clustered * slot as f32;
                                out.rects.push((bx, by, bw_col_clustered.max(0.4), bh, color));
                            }
                        }
                    } else {
                        for (i, &v) in se.vals.iter().enumerate() {
                            if !v.is_finite() {
                                continue;
                            }
                            let vy = py0 + ph * norm_v(v);
                            let by = zero_y.min(vy);
                            let bh = (vy - zero_y).abs();
                            let bx = px0 + gw * (i as f32 + 0.15) + bw_col_clustered * slot as f32;
                            out.rects.push((bx, by, bw_col_clustered, bh, color));
                            if has_data_labels && cnt <= 32 {
                                let cat_s = pdf_cat_name(se, i);
                                let val_s = fmt_data_label(v);
                                let txt = crate::chart_engine::compose_data_label(
                                    ch,
                                    lbl_caps,
                                    Some(&ser_name),
                                    Some(&cat_s),
                                    Some(&val_s),
                                    None,
                                    " · ",
                                );
                                if !txt.is_empty() {
                                    let tw = out.tw(&txt, 6.5);
                                    let (ly, fg) = match lbl_pos {
                                        "ctr" => (by + bh * 0.5 - 2.0, contrast_on(color)),
                                        "inEnd" => (
                                            if v >= 0.0 { by + bh - 7.5 } else { by + 2.0 },
                                            contrast_on(color),
                                        ),
                                        "inBase" => (
                                            if v >= 0.0 { by + 2.0 } else { by + bh - 7.5 },
                                            contrast_on(color),
                                        ),
                                        _ => (
                                            if v >= 0.0 { by + bh + 2.0 } else { by - 7.5 },
                                            text_fg,
                                        ),
                                    };
                                    chart_text(out, bx + (bw_col_clustered - tw) * 0.5, ly, 6.5, &txt, fg);
                                }
                            }
                        }
                    }
                }
            }
            // 趋势线 PDF/打印矢量输出
            for tl in &se.trendlines {
                let raw: Vec<_> = se.vals.iter().enumerate().filter_map(|(i, &v)| {
                    let xv = if xy { se.scatter_x(i) } else { (i + 1) as f64 };
                    (!xy || in_bounds(xv, v)).then_some((xv, v))
                }).collect();
                if let Some(comp) = crate::chart_engine::compute_trendline(&raw, tl) {
                    let tcol = gray_shade(si, tl.color.unwrap_or(color));
                    let tpts: Vec<(f32, f32)> = comp
                        .points
                        .iter()
                        .map(|&(tx, ty)| {
                            (
                                px0 + pw * project_x(tx).clamp(0.0, 1.0) as f32,
                                py0 + ph * norm_v(ty),
                            )
                        })
                        .collect();
                    if tpts.len() >= 2 {
                        out.stroke_polys.push(StrokePoly {
                            pts: tpts,
                            width: 1.0,
                            color: tcol,
                            dash: vec![3.5, 2.0],
                        });
                    }
                }
            }
        }
    }
    if has_sub {
        out.lines.push((px0 + pw, py0, px0 + pw, py0 + ph, 0.5, axis_col));
    }

    // 绘制图例（支持右/左/顶/底四个方位，且与主题配色完全一致）
    match leg_pos {
        "r" => {
            let lx = x + w - side_leg_w + 4.0;
            let mut ly = plot_top - 10.0;
            for (col, lbl) in &legend_items {
                if ly < y + 4.0 {
                    break;
                }
                out.rects.push((lx, ly, 7.0, 7.0, *col));
                chart_text(out, lx + 10.5, ly + 1.2, 7.0, lbl, text_fg);
                ly -= 11.5;
            }
        }
        "l" => {
            let lx = x + 4.0;
            let mut ly = plot_top - 10.0;
            for (col, lbl) in &legend_items {
                if ly < y + 4.0 {
                    break;
                }
                out.rects.push((lx, ly, 7.0, 7.0, *col));
                chart_text(out, lx + 10.5, ly + 1.2, 7.0, lbl, text_fg);
                ly -= 11.5;
            }
        }
        "t" | "b" => {
            let ly = if leg_pos == "t" { plot_top + 3.0 } else { y + 3.5 };
            let mut lx = x + 8.0;
            for (col, lbl) in &legend_items {
                let tw = out.tw(lbl, 7.0).min(64.0);
                if lx + 14.0 + tw > x + w - 4.0 {
                    break;
                }
                out.rects.push((lx, ly, 7.0, 7.0, *col));
                chart_text(out, lx + 10.0, ly + 1.2, 7.0, lbl, text_fg);
                lx += 16.0 + tw;
            }
        }
        _ => {}
    }

    if !ch.axis_y.is_empty() {
        let ay_x = if leg_pos == "l" { px0 - 28.0 } else { x + 3.0 };
        chart_text(out, ay_x, plot_top + 1.0, 7.5, &ch.axis_y, muted_fg);
    }
    if !ch.axis_x.is_empty() {
        let tw = out.tw(&ch.axis_x, 7.5);
        let ax_y = if leg_pos == "b" { y + 15.0 } else { y + 3.0 };
        chart_text(out, px0 + (pw - tw) * 0.5, ax_y, 7.5, &ch.axis_x, muted_fg);
    }
}

/// 为浮动图片生成防碰撞的 PDF XObject 资源名：
/// 基于完整 `pic.part` 与小写扩展名（若 `pic.part` 为空则基于内存字节与扩展名）做 SHA-256 摘要，
/// 再附带裁剪参数后缀，既彻底避免纯中文文件名/同名不同扩展名/标点差异发生碰撞，
/// 又保证跨页引用同一媒体部件时仍命中同一 XObject 去重。
fn pdf_picture_xobject_name(pic: &crate::pic::Picture) -> String {
    use sha2::{Digest, Sha256};
    use std::fmt::Write as _;

    let mut hasher = Sha256::new();
    let ext_lower = pic.ext.to_ascii_lowercase();
    if !pic.part.is_empty() {
        hasher.update(b"part\0");
        hasher.update(pic.part.as_bytes());
        hasher.update([0]);
        hasher.update(ext_lower.as_bytes());
    } else if let Some(data) = &pic.data {
        hasher.update(b"mem\0");
        hasher.update(ext_lower.as_bytes());
        hasher.update([0]);
        hasher.update(data.as_slice());
    } else {
        hasher.update(b"empty\0");
        hasher.update(ext_lower.as_bytes());
    }
    let digest = hasher.finalize();
    let mut name = String::with_capacity(2 + 24 + 33);
    name.push_str("Im");
    for b in &digest[..12] {
        let _ = write!(&mut name, "{b:02x}");
    }
    // Even a sub-per-mille change can move the first visible pixel.
    if pic.crop.iter().any(|&v| v != 0.0) {
        name.push('c');
        for edge in pic.crop {
            let _ = write!(&mut name, "{:08x}", edge.to_bits());
        }
    }
    name
}

// Imported groups and connectors are read-only and have no editable TextBox.
fn display_textbox(d: &crate::textbox::DisplayShape) -> crate::textbox::TextBox {
    use crate::textbox::{ShapeArrowEnd, ShapeKind, TextBox};
    let arrow = |on| {
        if on {
            ShapeArrowEnd::Triangle
        } else {
            ShapeArrowEnd::None
        }
    };
    TextBox {
        from: d.from,
        to: d.to,
        kind: if d.is_connector && !d.kind.is_line_like() {
            ShapeKind::Line
        } else {
            d.kind
        },
        text: d.text.clone(),
        size: d.size,
        bold: d.bold,
        italic: d.italic,
        fill: d.fill,
        color: d.color,
        line: d.line,
        line_width_pt: d.line_width_px * 0.75,
        flip_h: d.flip_h,
        flip_v: d.flip_v,
        head_arrow: arrow(d.head_arrow),
        tail_arrow: arrow(d.tail_arrow),
        align: d.align,
        ..Default::default()
    }
}

/// 图片/图表/文本框：按行区间桶二分裁剪 + 复用 `MediaArchive` 缓存，草稿模式跳过图片与图表以极速出稿
#[allow(clippy::too_many_arguments)]
fn draw_objects(
    wb: &Workbook,
    sheet_idx: usize,
    sheet: &Sheet,
    setup: &PageSetup,
    state: &mut PageState<'_, '_>,
    span: &PageSpan,
    sx: f32,
    sy: f32,
    width: f32,
    height: f32,
    px: f32,
    source: Option<&Path>,
    date_system: crate::model::DateSystem,
    out: &mut Out,
) {
    state.cache.ensure_object_buckets(sheet);
    let col_ok = |c: u32| c >= span.cols.0 && c <= span.cols.1;
    if !setup.draft {
        // A picture may begin on an earlier page. Narrow the candidates by
        // both ends, then clip its transformed destination to this sheet band.
        let area = (span.rows.0, span.cols.0, span.rows.1, span.cols.1);
        let pics = &state.cache.pics_by_row;
        let first = pics.partition_point(|&(_, _, through)| through < area.0);
        let end = pics.partition_point(|&(r, _, _)| r.0 <= area.2);
        let page_pics: Vec<_> = pics[first..end].iter()
            .filter_map(|&(r, idx, _)| rects_overlap(r, area).then_some(idx))
            .collect();
        for idx in page_pics {
            let pic = &sheet.pictures[idx];
            let (x, y, w, h) = picture_rect_in_page(sheet, span, pic, sx, sy, px);
            let (sin, cos) = pic.rot_deg.to_radians().sin_cos();
            let dx = ((cos.abs() - 1.) * w + sin.abs() * h) * 0.5;
            let dy = ((cos.abs() - 1.) * h + sin.abs() * w) * 0.5;
            let x0 = (x - dx).max(sx);
            let x1 = (x + w + dx).min(sx + width);
            let y0 = (y - dy).max(sy - height);
            let y1 = (y + h + dy).min(sy);
            if x1 - x0 <= 0.001 || y1 - y0 <= 0.001 {
                continue;
            }
            let name = state.cache.picture_name(wb, source, pic);
            let bytes = if state.skip_image_bytes.is_some_and(|f| f(&name)) {
                Some(empty_image_bytes())
            } else {
                match &pic.data {
                    Some(d) => Some(SharedImageBytes::from_arc(std::sync::Arc::clone(d))),
                    None => state
                        .cache
                        .load_media(wb, source, &pic.part)
                        .map(SharedImageBytes::from_arc),
                }
            };
            let Some(bytes) = bytes else { continue };
            out.images.push((x, y, w, h, name, bytes, pic.ext.clone()));
            out.image_transforms.push(PrintImageTransform {
                clip: (x0 > x - dx || x1 < x + w + dx || y0 > y - dy || y1 < y + h + dy)
                    .then_some([x0, y0, x1 - x0, y1 - y0]),
                crop: pic.crop,
                rot_deg: pic.rot_deg,
                flip_h: pic.flip_h,
                flip_v: pic.flip_v,
            });
        }

        let ch_start = state
            .cache
            .charts_by_row
            .partition_point(|&(r1, _)| r1 < span.rows.0);
        for &(r1, idx) in &state.cache.charts_by_row[ch_start..] {
            if r1 > span.rows.1 {
                break;
            }
            let ch = &sheet.charts[idx];
            if col_ok(ch.anchor.1) {
                draw_chart(sheet, span, ch, sx, sy, px, setup.black_and_white, date_system, out);
            }
        }
    }
    let tb_start = state
        .cache
        .textboxes_by_row
        .partition_point(|&(r1, _)| r1 < span.rows.0);
    for &(r1, idx) in &state.cache.textboxes_by_row[tb_start..] {
        if r1 > span.rows.1 {
            break;
        }
        let imported;
        let (tb, sub_rect) = if let Some(t) = sheet.textboxes.get(idx) {
            (t, None)
        } else {
            let d = &sheet.display_shapes[idx - sheet.textboxes.len()];
            imported = display_textbox(d);
            (&imported, d.sub_rect)
        };
        let (c1, dx1, _, dy1) = tb.from;
        let (c2, dx2, r2, dy2) = tb.to;
        if !col_ok(c1) {
            continue;
        }
        let (x, yy, raw_w, raw_h) = grid_rect_in_page(
            sheet,
            span,
            r1,
            c1,
            r2,
            c2,
            [dx1, dy1, dx2, dy2],
            sx,
            sy,
            px,
        );
        let (x, yy, raw_w, raw_h) = match sub_rect {
            Some([l, t, r, b]) => (x + l * raw_w, yy + (1. - b) * raw_h,
                raw_w * (r - l).abs(), raw_h * (b - t).abs()),
            None => (x, yy, raw_w, raw_h),
        };
        let stroke_w = (tb.line_width_pt * (px / 0.75)).clamp(0.4, 8.0);
        if tb.kind.is_line_like() {
            let lc = bw_color(tb.line.unwrap_or([0x2F, 0x55, 0x97]), setup.black_and_white);
            use crate::shape_path::{ShapePrimitive, build_primitives};
            let bounds = emath::Rect::from_min_size(emath::Pos2::ZERO, emath::Vec2::new(raw_w, raw_h));
            let paths = build_primitives(
                tb.kind,
                bounds,
                tb.rot_deg,
                tb.flip_h,
                tb.flip_v,
                tb.eff_adj1(),
                tb.eff_adj2(),
            );
            let Some(ShapePrimitive::Polyline { pts, .. }) = paths.first() else {
                continue;
            };
            if pts.len() < 2 {
                continue;
            }
            let point = |p: emath::Pos2| (x + p.x, yy + raw_h - p.y);
            for pair in pts.windows(2) {
                let (x0, y0) = point(pair[0]);
                let (x1, y1) = point(pair[1]);
                // Straight connector segments are filled strips with square joins.
                if (y1 - y0).abs() < 1e-4 && (x1 - x0).abs() > 1e-4 {
                    out.rects
                        .push((x0.min(x1), y0 - stroke_w * 0.5, (x1 - x0).abs(), stroke_w, lc));
                } else if (x1 - x0).abs() < 1e-4 && (y1 - y0).abs() > 1e-4 {
                    out.rects
                        .push((x0 - stroke_w * 0.5, y0.min(y1), stroke_w, (y1 - y0).abs(), lc));
                } else {
                    out.lines.push((x0, y0, x1, y1, stroke_w, lc));
                }
            }
            let emit_tip = |out: &mut Out, tip_x: f32, tip_y: f32, from_x: f32, from_y: f32| {
                let dx = tip_x - from_x;
                let dy = tip_y - from_y;
                let len = dx.hypot(dy);
                if len > 2.0 {
                    let (ux, uy) = (dx / len, dy / len);
                    let (px_n, py_n) = (-uy, ux);
                    let sz = (5.0 + stroke_w * 2.0).min(len * 0.4);
                    let bx = tip_x - ux * sz;
                    let by = tip_y - uy * sz;
                    out.lines.push((
                        tip_x,
                        tip_y,
                        bx + px_n * (sz * 0.5),
                        by + py_n * (sz * 0.5),
                        stroke_w,
                        lc,
                    ));
                    out.lines.push((
                        tip_x,
                        tip_y,
                        bx - px_n * (sz * 0.5),
                        by - py_n * (sz * 0.5),
                        stroke_w,
                        lc,
                    ));
                }
            };
            if tb.head_arrow != crate::textbox::ShapeArrowEnd::None {
                let (x0, y0) = point(pts[0]);
                let (x1, y1) = point(pts[1]);
                emit_tip(out, x0, y0, x1, y1);
            }
            if tb.tail_arrow != crate::textbox::ShapeArrowEnd::None {
                let (x1, y1) = point(pts[pts.len() - 1]);
                let (x0, y0) = point(pts[pts.len() - 2]);
                emit_tip(out, x1, y1, x0, y0);
            }
            continue;
        }
        let w = raw_w.max(8.0);
        let h = raw_h.max(8.0);
        let (sn, cs) = tb.rot_deg.to_radians().sin_cos();
        let point = |p: emath::Pos2| (x + p.x, yy + h - p.y);
        let text_clip = if tb.rot_deg == 0.
            && matches!(
                tb.kind,
                crate::textbox::ShapeKind::TextBox
                    | crate::textbox::ShapeKind::Rect
                    | crate::textbox::ShapeKind::FlowProcess
            ) {
            if !setup.black_and_white
                && !setup.draft
                && !tb.kind.is_open_stroke()
                && let Some(fill) = tb.fill
            {
                out.rects.push((x, yy, w, h, fill));
            }
            if let Some(line_rgb) = tb.line {
                let lc = bw_color(line_rgb, setup.black_and_white);
                out.lines.push((x, yy, x + w, yy, stroke_w, lc));
                out.lines.push((x + w, yy, x + w, yy + h, stroke_w, lc));
                out.lines.push((x + w, yy + h, x, yy + h, stroke_w, lc));
                out.lines.push((x, yy + h, x, yy, stroke_w, lc));
            }
            [x, yy, w, h]
        } else {
            use crate::shape_path::{ShapePrimitive, build_primitives, triangulate_simple_polygon};
            let bounds = emath::Rect::from_min_size(emath::Pos2::ZERO, emath::Vec2::new(w, h));
            let paths = build_primitives(
                tb.kind,
                bounds,
                tb.rot_deg,
                tb.flip_h,
                tb.flip_v,
                tb.eff_adj1(),
                tb.eff_adj2(),
            );
            let color = tb
                .fill
                .filter(|_| !setup.black_and_white && !setup.draft && !tb.kind.is_open_stroke());
            let stroke = |out: &mut Out, pts: &[emath::Pos2], closed: bool| {
                if let Some(rgb) = tb.line
                    && pts.len() >= 2
                {
                    let line = bw_color(rgb, setup.black_and_white);
                    let edge = |a, b| {
                        let (x1, y1) = point(a);
                        let (x2, y2) = point(b);
                        (x1, y1, x2, y2, stroke_w, line)
                    };
                    out.lines.extend(pts.windows(2).map(|q| edge(q[0], q[1])));
                    if closed {
                        out.lines.push(edge(pts[pts.len() - 1], pts[0]));
                    }
                }
            };
            for path in paths {
                match path {
                    ShapePrimitive::Polygon(pts) => {
                        if let Some(fill) = color {
                            for tri in triangulate_simple_polygon(&pts) {
                                out.polys
                                    .push((tri.map(|i| point(pts[i as usize])).to_vec(), fill));
                            }
                        }
                        stroke(out, &pts, true);
                    }
                    ShapePrimitive::Ring { outer, inner } => {
                        if let Some(fill) = color {
                            let n = outer.len().min(inner.len());
                            for i in 0..n {
                                let j = (i + 1) % n;
                                out.polys
                                    .push(([outer[i], outer[j], inner[j], inner[i]].map(point).to_vec(), fill));
                            }
                        }
                        stroke(out, &outer, true);
                        stroke(out, &inner, true);
                    }
                    ShapePrimitive::Polyline { pts, .. } => stroke(out, &pts, false),
                }
            }
            let rw = w * cs.abs() + h * sn.abs();
            let rh = h * cs.abs() + w * sn.abs();
            [x + (w - rw) * 0.5, yy + (h - rh) * 0.5, rw, rh]
        };
        let size = tb.size.max(4.0);
        let (tb_asc, tb_desc) = match &out.vmetric {
            Some(f) => f(size),
            None => (size * 0.92, size * 0.26),
        };
        let text = tb.shown_text(wb, sheet_idx);
        let wrapped = display::wrap_lines_with(&text, (w - 4.0).max(4.0), size, out.metric.as_deref());
        let line_h = tb_asc + tb_desc;
        let total_h = wrapped.len() as f32 * line_h;
        let mut ty = match tb.v_align {
            1 => yy + h * 0.5 + total_h * 0.5 - tb_asc,
            2 => yy + total_h - tb_asc + 2.0,
            _ => yy + h - tb_asc - 2.0,
        };
        for line in wrapped {
            let lw = out.tw(&line, size);
            let tx = match tb.align {
                1 => x + (w - lw) * 0.5,
                2 => x + w - 2.0 - lw,
                _ => x + 2.0,
            };
            let (cx, cy) = (x + w * 0.5, yy + h * 0.5);
            let (dx, dy) = (tx - cx, ty - cy);
            out.texts.push(TextOp {
                x: cx + dx * cs + dy * sn,
                layout_width: None,
                baseline: cy + dy * cs - dx * sn,
                size,
                text: line,
                color: ink_color(
                    tb.color,
                    setup.black_and_white,
                    setup.draft && !tb.kind.is_open_stroke() && tb.fill.is_some(),
                ),
                bold: tb.bold,
                italic: tb.italic,
                rotation: -tb.rot_deg,
                underline: tb.underline,
                double_underline: false,
                strikethrough: false,
                clip: Some(text_clip),
                alpha: 1.0,
            });
            ty -= line_h;
        }
    }
}

fn emit_watermarks_with_tw(
    wm: &crate::page::WatermarkConfig,
    black_and_white: bool,
    pw: f32,
    ph: f32,
    size: f32,
    tw: f32,
    dst: &mut Vec<WatermarkOp>,
) {
    if !wm.is_active() {
        return;
    }
    let col = bw_color(wm.color, black_and_white);
    let rad = wm.angle_deg.to_radians();
    let (cos, sin) = (rad.cos(), rad.sin());
    if wm.tiled {
        let step_x = (tw + 90.0).max(180.0);
        let step_y = (size * 3.2).max(140.0);
        // A selection image may be smaller than half a tile. Center a lone
        // row or column rather than dropping every mark at the first boundary.
        let mut y = step_y.min(ph) * 0.5;
        let mut row_i = 0usize;
        while y < ph {
            let mut x = if pw < step_x { pw * 0.5 }
                else if row_i % 2 == 1 { step_x * 0.5 } else { 40.0 };
            while x < pw {
                dst.push(WatermarkOp {
                    x: x - tw * 0.5 * cos,
                    y: y - tw * 0.5 * sin,
                    size,
                    text: wm.text.clone(),
                    color: col,
                    angle_deg: wm.angle_deg,
                    opacity: wm.opacity,
                });
                x += step_x;
            }
            y += step_y;
            row_i += 1;
        }
    } else {
        dst.push(WatermarkOp {
            x: pw * 0.5 - tw * 0.5 * cos,
            y: ph * 0.5 - tw * 0.5 * sin,
            size,
            text: wm.text.clone(),
            color: col,
            angle_deg: wm.angle_deg,
            opacity: wm.opacity,
        });
    }
}

/// 供预览画布在拖拽水印滑杆时实时生成叠加水印矢量指令，无需重建整页 `Out` 或重分页。
pub fn watermark_ops(
    wm: &crate::page::WatermarkConfig,
    black_and_white: bool,
    pw: f32,
    ph: f32,
) -> Vec<WatermarkOp> {
    if !wm.is_active() {
        return Vec::new();
    }
    let size = wm.font_size.clamp(14.0, 120.0);
    let tw = display::text_width(&wm.text, size);
    let mut ops = Vec::new();
    emit_watermarks_with_tw(wm, black_and_white, pw, ph, size, tw, &mut ops);
    ops
}

/// 生成单页水印矢量层（居中大字或满页平铺）
fn emit_watermarks(setup: &PageSetup, pw: f32, ph: f32, out: &mut Out) {
    if !setup.watermark.is_active() {
        return;
    }
    let wm = &setup.watermark;
    let size = wm.font_size.clamp(14.0, 120.0);
    let tw = out.tw(&wm.text, size);
    emit_watermarks_with_tw(wm, setup.black_and_white, pw, ph, size, tw, &mut out.watermarks);
}

/// 当 `print_comments == 2 (AsDisplayed)` 时，在当前页绘制可见批注/线程的紧凑原位浮签框与引导线
#[allow(clippy::too_many_arguments)]
fn draw_page_comment_callouts(
    sheet: &Sheet,
    setup: &PageSetup,
    state: &mut PageState<'_, '_>,
    span: &PageSpan,
    sx: f32,
    sy: f32,
    px: f32,
    pw: f32,
    ph: f32,
    out: &mut Out,
) {
    if setup.print_comments != 2 || (sheet.notes.is_empty() && sheet.threads.is_empty()) {
        return;
    }
    let keys = state.visible_comment_keys(sheet);
    let start = keys.partition_point(|k| k.row < span.rows.0);
    if start >= keys.len() || keys[start].row > span.rows.1 {
        return;
    }

    let (ml, mr, mt, mb) = margins_pt(setup);
    let page_l = ml.max(8.0);
    let page_r = (pw - mr).max(page_l + 60.0);
    let page_b = mb.max(8.0);
    let page_t = (ph - mt).max(page_b + 60.0);
    let bw = setup.black_and_white;
    let mut occupied: Vec<(f32, f32, f32, f32)> = Vec::new(); // (x, y_bottom, w, h)

    for &key in keys[start..]
        .iter()
        .take_while(|k| k.row <= span.rows.1)
        .filter(|k| k.col >= span.cols.0 && k.col <= span.cols.1)
        .take(summary::INLINE_LIMIT)
    {
        let (hdr, body, resolved) = if let Some(tc) = sheet.threads.get(&key) {
            let author = tc.root_author().trim();
            let mut h = if author.is_empty() {
                crate::model::cell_name(key.row, key.col)
            } else {
                format!("{} · {}", crate::model::cell_name(key.row, key.col), author)
            };
            if tc.entries.len() > 1 {
                h.push_str(&format!(" ({})", tc.entries.len()));
            }
            if tc.resolved {
                h.push_str(" [已解决]");
            }
            (h, tc.summary_text(), tc.resolved)
        } else if let Some(n) = sheet.notes.get(&key) {
            let author = n.author.trim();
            let h = if author.is_empty() {
                crate::model::cell_name(key.row, key.col)
            } else {
                format!("{} · {}", crate::model::cell_name(key.row, key.col), author)
            };
            (h, n.text.clone(), false)
        } else {
            continue;
        };

        let (cx, cy_bot, cw, ch) = grid_rect_in_page(
            sheet,
            span,
            key.row,
            key.col,
            key.row.saturating_add(1),
            key.col.saturating_add(1),
            [0i64; 4],
            sx,
            sy,
            px,
        );
        let anchor_x = cx + cw;
        let anchor_y = cy_bot + ch;

        let font_sz = 7.5f32;
        let max_box_w = (page_r - page_l).min(175.0).max(88.0);
        let mut lines =
            display::wrap_lines_with(&body, (max_box_w - 10.0).max(40.0), font_sz, out.metric.as_deref());
        if lines.len() > 5 {
            lines.truncate(5);
            if let Some(last) = lines.last_mut() {
                last.push('…');
            }
        }
        let hdr_w = out.tw(&hdr, 7.5);
        let body_w = lines
            .iter()
            .map(|l| out.tw(l, font_sz))
            .fold(0.0f32, f32::max);
        let box_w = (hdr_w.max(body_w) + 12.0).clamp(84.0, max_box_w);
        let line_h = 9.5f32;
        let box_h = 13.0 + (lines.len().max(1) as f32) * line_h + 5.0;

        let mut bx = anchor_x + 8.0;
        if bx + box_w > page_r {
            bx = (cx - box_w - 8.0).max(page_l);
        }
        let mut by_bot = (anchor_y - box_h + 4.0).clamp(page_b, (page_t - box_h).max(page_b));

        // 简易防重叠：向下错位摆放，避免同一页多张批注框完全覆盖彼此
        for _ in 0..8 {
            let hit = occupied.iter().find(|&&(ox, oy, ow, oh)| {
                bx < ox + ow && bx + box_w > ox && by_bot < oy + oh && by_bot + box_h > oy
            });
            if let Some(&(_, oy, _, _)) = hit {
                let next_bot = oy - box_h - 4.0;
                if next_bot >= page_b {
                    by_bot = next_bot;
                    continue;
                }
            }
            break;
        }
        occupied.push((bx, by_bot, box_w, box_h));

        let (fill_col, hdr_col, border_col, txt_col) = if bw {
            ([255, 255, 255], [240, 240, 240], [40, 40, 40], [0, 0, 0])
        } else if resolved {
            ([240, 250, 244], [224, 244, 232], [120, 185, 145], [28, 44, 34])
        } else {
            ([255, 252, 235], [252, 243, 207], [198, 168, 102], [40, 34, 22])
        };

        // 卡片底色、顶栏与外框
        out.rects.push((bx, by_bot, box_w, box_h, fill_col));
        let hdr_h = 12.0f32;
        out.rects.push((bx, by_bot + box_h - hdr_h, box_w, hdr_h, hdr_col));
        out.lines.push((bx, by_bot, bx + box_w, by_bot, 0.5, border_col));
        out.lines.push((bx, by_bot + box_h, bx + box_w, by_bot + box_h, 0.5, border_col));
        out.lines.push((bx, by_bot, bx, by_bot + box_h, 0.5, border_col));
        out.lines.push((bx + box_w, by_bot, bx + box_w, by_bot + box_h, 0.5, border_col));

        // 1px 锚点引导线
        let target_x = if bx >= anchor_x {
            bx
        } else if bx + box_w <= anchor_x {
            bx + box_w
        } else {
            bx + box_w * 0.5
        };
        let target_y = by_bot + box_h - 6.0;
        out.lines.push((anchor_x, anchor_y, target_x, target_y, 0.5, border_col));

        // 标题与正文
        out.texts.push(TextOp {
            x: bx + 4.5,
            layout_width: None,
            baseline: by_bot + box_h - 9.0,
            size: 7.5,
            text: hdr,
            color: txt_col,
            bold: true,
            italic: false,
            rotation: 0.0,
            underline: false,
            double_underline: false,
            strikethrough: false,
            clip: Some([bx + 2.0, by_bot + box_h - hdr_h, box_w - 4.0, hdr_h]),
            alpha: 1.0,
        });
        let mut ty = by_bot + box_h - hdr_h - 8.5;
        for line in lines {
            out.texts.push(TextOp {
                x: bx + 5.0,
                layout_width: None,
                baseline: ty,
                size: font_sz,
                text: line,
                color: txt_col,
                bold: false,
                italic: false,
                rotation: 0.0,
                underline: false,
                double_underline: false,
                strikethrough: false,
                clip: Some([bx + 2.0, by_bot + 1.0, box_w - 4.0, box_h - hdr_h - 1.0]),
                alpha: 1.0,
            });
            ty -= line_h;
        }
    }
}

/// 当 `print_comments == 1 (AtEnd)` 时，生成工作表末尾的批注汇总页列表（同时涵盖传统批注与 Excel 365 线程批注）
pub fn comment_summary_pages(wb: &Workbook, sheet_idx: usize, layout: &Layout) -> Vec<Out> {
    // This standalone API also accepts an old layout after the sheet's notes
    // have changed. Reuse its geometry and scope, never its earlier note text.
    let summary = summary::Summary::plan(wb.sheet(sheet_idx), layout);
    (0..summary.len())
        .map(|i| summary.render(wb, sheet_idx, layout, i))
        .collect()
}

/// 按工作表复用的打印页面渲染器：整表共享同一份条件格式统计 `CfStats`、合并索引与公式求值上下文，
/// 避免原生多页打印 / 批量页面渲染逐页重复扫描整表条件格式统计。
pub struct SheetPageRenderer<'a> {
    wb: &'a Workbook,
    sheet_idx: usize,
    cache: SheetRenderCache,
    calc: Option<crate::formula::Calc<'a>>,
}

impl<'a> SheetPageRenderer<'a> {
    pub fn new(wb: &'a Workbook, sheet_idx: usize) -> Self {
        Self {
            wb,
            sheet_idx,
            cache: SheetRenderCache::new(wb, sheet_idx),
            calc: None,
        }
    }

    pub fn page_ops(&mut self, layout: &Layout, page_index: usize, source: Option<&Path>) -> Out {
        self.page_ops_metrics(layout, page_index, source, None, None)
    }

    pub fn page_ops_metrics(
        &mut self,
        layout: &Layout,
        page_index: usize,
        source: Option<&Path>,
        metric: Option<std::sync::Arc<dyn Fn(char, f32) -> f32 + Send + Sync>>,
        vmetric: Option<std::sync::Arc<dyn Fn(f32) -> (f32, f32) + Send + Sync>>,
    ) -> Out {
        let mut state = PageState {
            cache: &mut self.cache,
            calc: &mut self.calc,
            skip_image_bytes: None,
            last_col: 0,
            pattern_clip: [0.0; 4],
        };
        render_page(
            self.wb,
            self.sheet_idx,
            layout,
            page_index,
            source,
            metric,
            vmetric,
            &mut state,
        )
    }

    fn page_ops_for_pdf(
        &mut self,
        layout: &Layout,
        page_index: usize,
        source: Option<&Path>,
        metric: TextMetric,
        vmetric: Option<std::sync::Arc<dyn Fn(f32) -> (f32, f32) + Send + Sync>>,
        is_embedded: impl Fn(&str) -> bool,
    ) -> Out {
        let mut state = PageState {
            cache: &mut self.cache,
            calc: &mut self.calc,
            skip_image_bytes: Some(&is_embedded),
            last_col: 0,
            pattern_clip: [0.0; 4],
        };
        render_page(
            self.wb,
            self.sheet_idx,
            layout,
            page_index,
            source,
            Some(metric),
            vmetric,
            &mut state,
        )
    }
}

pub fn page_ops(wb: &Workbook, sheet_idx: usize, layout: &Layout, page_index: usize) -> Out {
    page_ops_with(wb, sheet_idx, layout, page_index, None)
}

pub fn page_ops_with(
    wb: &Workbook,
    sheet_idx: usize,
    layout: &Layout,
    page_index: usize,
    source: Option<&Path>,
) -> Out {
    page_ops_metric(wb, sheet_idx, layout, page_index, source, None)
}

pub fn page_ops_metric(
    wb: &Workbook,
    sheet_idx: usize,
    layout: &Layout,
    page_index: usize,
    source: Option<&Path>,
    metric: Option<std::sync::Arc<dyn Fn(char, f32) -> f32 + Send + Sync>>,
) -> Out {
    page_ops_metrics(wb, sheet_idx, layout, page_index, source, metric, None)
}

pub fn page_ops_metrics(
    wb: &Workbook,
    sheet_idx: usize,
    layout: &Layout,
    page_index: usize,
    source: Option<&Path>,
    metric: Option<std::sync::Arc<dyn Fn(char, f32) -> f32 + Send + Sync>>,
    vmetric: Option<std::sync::Arc<dyn Fn(f32) -> (f32, f32) + Send + Sync>>,
) -> Out {
    let mut renderer = SheetPageRenderer::new(wb, sheet_idx);
    renderer.page_ops_metrics(layout, page_index, source, metric, vmetric)
}

#[allow(clippy::too_many_arguments)]
fn render_page<'a>(
    wb: &'a Workbook,
    sheet_idx: usize,
    layout: &Layout,
    page_index: usize,
    source: Option<&Path>,
    metric: Option<std::sync::Arc<dyn Fn(char, f32) -> f32 + Send + Sync>>,
    vmetric: Option<std::sync::Arc<dyn Fn(f32) -> (f32, f32) + Send + Sync>>,
    state: &mut PageState<'_, 'a>,
) -> Out {
    if let Some(i) = page_index.checked_sub(layout.body_count()) {
        return layout.summary.render(wb, sheet_idx, layout, i);
    }
    let sheet = &wb.sheets[sheet_idx];
    let setup = &layout.setup;
    let (pw, ph) = layout.page_size;
    let (ml, mr, mt, mb) = margins_pt(setup);
    let page_scale = layout.page_scale(page_index);
    let px = page_scale * 0.75;
    let span = &layout.body_page(page_index).expect("invalid body page");
    // 末页右侧没有别的页，跨列居中可以用到打印内容以外的空格，除非打印区域已划定边界。
    let rightmost = layout.body_page(layout.body_count() - 1).is_none_or(|p| p.cols.1 <= span.cols.1);
    state.last_col = if rightmost && setup.print_area.is_none() { u32::MAX } else { span.cols.1 };
    let mut out = Out::default();
    out.metric = metric;
    out.vmetric = vmetric;

    let display_page_no = setup
        .first_page_number
        .map(|start| start as usize + page_index)
        .unwrap_or(page_index + 1);
    let total_pages = layout.total_pages();
    let (raw_header, raw_footer) = setup.header_footer_for_page(page_index + 1);

    // 页眉（遵守 margins[4] 页眉边距并支持全部 Excel 宏代码）
    if !raw_header.is_empty() {
        let (l, c, r) =
            header_parts_with_ctx(raw_header, display_page_no, total_pages, Some(&state.cache.hdr_ctx));
        let hdr_base = (ph - setup.margins[4] * 72.0 - 9.0)
            .clamp(ph - mt + 4.0, (ph - 10.0).max(ph - mt + 4.0));
        for (seg, align) in [(l, 0u8), (c, 1), (r, 2)] {
            if seg.is_empty() {
                continue;
            }
            let tw = out.tw(&seg, 9.0);
            let tx = match align {
                1 => (pw - tw) / 2.0,
                2 => pw - mr - tw,
                _ => ml,
            }
            .clamp(2.0, (pw - 2.0).max(2.0));
            out.texts.push(TextOp::simple(
                tx,
                hdr_base,
                9.0,
                seg,
                bw_color([90, 90, 90], setup.black_and_white),
                false,
                false,
                0.0,
            ));
        }
    }

    // 计算标题行/标题列/正文尺寸，用于精确水平/垂直居中与行列号绘制
    let title_rows = repeated_band(setup.title_rows, span.rows.0);
    let title_cols = repeated_band(setup.title_cols, span.cols.0);

    let hr1 = sheet.hidden_rows.intervals();
    let hr2 = sheet.hidden_rows_user.intervals();
    let hc = sheet.hidden_cols.intervals();
    let (hdr_w, hdr_h) = headings_reserve(setup, page_scale);
    let title_rows_h: f32 = match title_rows {
        Some((ta, tb)) => sum_axis_px(&sheet.rows, hr1, hr2, ta, tb) * px,
        None => 0.0,
    };
    let title_cols_w: f32 = match title_cols {
        Some((ca, cb)) => sum_axis_px(&sheet.cols, hc, &[], ca, cb) * px,
        None => 0.0,
    };
    let body_w: f32 = sum_axis_px(&sheet.cols, hc, &[], span.cols.0, span.cols.1) * px;
    let body_h: f32 = sum_axis_px(&sheet.rows, hr1, hr2, span.rows.0, span.rows.1) * px;

    let total_content_w = hdr_w + title_cols_w + body_w;
    let total_content_h = hdr_h + title_rows_h + body_h;
    let mut origin_x = ml;
    let mut origin_top = ph - mt;
    if setup.center_h && total_content_w < layout.printable.0 {
        origin_x += (layout.printable.0 - total_content_w) * 0.5;
    }
    if setup.center_v && total_content_h < layout.printable.1 {
        origin_top -= (layout.printable.1 - total_content_h) * 0.5;
    }

    // 1. 行号列标表头（setup.headings）
    let grid_x0 = origin_x + hdr_w;
    let grid_top = origin_top - hdr_h;
    state.pattern_clip = [
        grid_x0.max(0.0),
        (origin_top - total_content_h).max(0.0),
        (origin_x + total_content_w).min(pw),
        grid_top.min(ph),
    ];
    if setup.headings {
        let hbg = if setup.black_and_white {
            [240, 240, 240]
        } else {
            [241, 245, 249]
        };
        let hbd = [180, 188, 198];
        let hfg = [51, 65, 85];
        let fsz = (8.0 * page_scale.clamp(0.6, 1.3)).max(5.5);
        // 左上角方格
        out.rects.push((origin_x, grid_top, hdr_w, hdr_h, hbg));
        out.lines.push((origin_x, grid_top, origin_x + hdr_w, grid_top, 0.5, hbd));
        out.lines.push((origin_x, origin_top, origin_x + hdr_w, origin_top, 0.5, hbd));
        out.lines.push((origin_x, grid_top, origin_x, origin_top, 0.5, hbd));
        out.lines.push((grid_x0, grid_top, grid_x0, origin_top, 0.5, hbd));

        // 列标（标题列 + 正文列）
        let draw_col_hdr = |cx: f32, cw: f32, col_idx: u32, out: &mut Out| {
            out.rects.push((cx, grid_top, cw, hdr_h, hbg));
            out.lines.push((cx, grid_top, cx + cw, grid_top, 0.5, hbd));
            out.lines.push((cx, origin_top, cx + cw, origin_top, 0.5, hbd));
            out.lines.push((cx + cw, grid_top, cx + cw, origin_top, 0.5, hbd));
            let lbl = col_label(col_idx);
            let tw = out.tw(&lbl, fsz);
            out.texts.push(TextOp::simple(
                cx + (cw - tw) * 0.5,
                grid_top + (hdr_h - fsz) * 0.5 + 1.0,
                fsz,
                lbl,
                hfg,
                true,
                false,
                0.0,
            ));
        };
        let mut cx = grid_x0;
        if let Some((ca, cb)) = title_cols {
            for_each_visible_index(&sheet.cols, hc, &[], ca, cb, |c, sz| {
                let w = sz * px;
                draw_col_hdr(cx, w, c, &mut out);
                cx += w;
            });
        }
        for_each_visible_index(&sheet.cols, hc, &[], span.cols.0, span.cols.1, |c, sz| {
            let w = sz * px;
            draw_col_hdr(cx, w, c, &mut out);
            cx += w;
        });

        // 行号（标题行 + 正文行）
        let draw_row_hdr = |ry_top: f32, rh: f32, row_idx: u32, out: &mut Out| {
            let ry_bot = ry_top - rh;
            out.rects.push((origin_x, ry_bot, hdr_w, rh, hbg));
            out.lines.push((origin_x, ry_bot, grid_x0, ry_bot, 0.5, hbd));
            out.lines.push((origin_x, ry_bot, origin_x, ry_top, 0.5, hbd));
            out.lines.push((grid_x0, ry_bot, grid_x0, ry_top, 0.5, hbd));
            let lbl = (row_idx + 1).to_string();
            let tw = out.tw(&lbl, fsz);
            out.texts.push(TextOp::simple(
                origin_x + (hdr_w - tw) * 0.5,
                ry_bot + (rh - fsz) * 0.5 + 1.0,
                fsz,
                lbl,
                hfg,
                true,
                false,
                0.0,
            ));
        };
        let mut ry = grid_top;
        if let Some((ta, tb)) = title_rows {
            for_each_visible_index(&sheet.rows, hr1, hr2, ta, tb, |r, sz| {
                let h = sz * px;
                draw_row_hdr(ry, h, r, &mut out);
                ry -= h;
            });
        }
        for_each_visible_index(&sheet.rows, hr1, hr2, span.rows.0, span.rows.1, |r, sz| {
            let h = sz * px;
            draw_row_hdr(ry, h, r, &mut out);
            ry -= h;
        });
    }

    // 2. 标题行 × 标题列交叉角 + 顶端标题行
    let body_x0 = grid_x0 + title_cols_w;
    let mut y = grid_top;
    if let Some((ta, tb)) = title_rows {
        for_each_visible_index(&sheet.rows, hr1, hr2, ta, tb, |r, sz| {
            let h = sz * px;
            if let Some((ca, cb)) = title_cols {
                let mut x = grid_x0;
                for_each_visible_index(&sheet.cols, hc, &[], ca, cb, |c, csz| {
                    let w = csz * px;
                    draw_cell(
                        wb,
                        sheet,
                        sheet_idx,
                        setup,
                        state,
                        r,
                        c,
                        x,
                        y - h,
                        w,
                        h,
                        px,
                        page_scale,
                        &mut out,
                    );
                    x += w;
                });
            }
            let mut x = body_x0;
            for_each_visible_index(&sheet.cols, hc, &[], span.cols.0, span.cols.1, |c, csz| {
                let w = csz * px;
                draw_cell(
                    wb,
                    sheet,
                    sheet_idx,
                    setup,
                    state,
                    r,
                    c,
                    x,
                    y - h,
                    w,
                    h,
                    px,
                    page_scale,
                    &mut out,
                );
                x += w;
            });
            y -= h;
        });
    }

    // 3. 左侧标题列（正文行范围）
    if let Some((ca, cb)) = title_cols {
        let mut x = grid_x0;
        for_each_visible_index(&sheet.cols, hc, &[], ca, cb, |c, csz| {
            let w = csz * px;
            let mut yy = y;
            for_each_visible_index(&sheet.rows, hr1, hr2, span.rows.0, span.rows.1, |r, rsz| {
                let h = rsz * px;
                draw_cell(
                    wb,
                    sheet,
                    sheet_idx,
                    setup,
                    state,
                    r,
                    c,
                    x,
                    yy - h,
                    w,
                    h,
                    px,
                    page_scale,
                    &mut out,
                );
                yy -= h;
            });
            x += w;
        });
    }

    // 4. 正文区（预计算可见列位置，按页/按行/按格跳过完全空白区域，避免稀疏大表稠密 (r, c) 空转）
    let mut body_cols: Vec<(u32, f32, f32)> = Vec::new();
    {
        let mut cx = body_x0;
        for_each_visible_index(&sheet.cols, hc, &[], span.cols.0, span.cols.1, |c, csz| {
            let w = csz * px;
            body_cols.push((c, cx, w));
            cx += w;
        });
    }
    let body_rect = (span.rows.0, span.cols.0, span.rows.1, span.cols.1);
    let has_page_col_styles = !sheet.col_styles.is_empty()
        && body_cols.iter().any(|&(c, _, _)| sheet.col_styles.contains_key(&c));
    let has_page_cf = !sheet.cf.blocks.is_empty()
        && sheet
            .cf
            .blocks
            .iter()
            .any(|b| b.ranges.iter().any(|&r| rects_overlap(r, body_rect)));
    let has_page_merges = !sheet.merges.is_empty()
        && sheet
            .merges
            .any_overlapping_rect(body_rect.0, body_rect.1, body_rect.2, body_rect.3);
    let has_page_sparks = !state.cache.spark_anchors.is_empty()
        && sheet.sparklines.iter().any(|sp| {
            sp.r >= span.rows.0
                && sp.r <= span.rows.1
                && sp.c >= span.cols.0
                && sp.c <= span.cols.1
        });
    let has_page_pivots = !wb.pivots.is_empty()
        && wb
            .pivots
            .iter()
            .any(|p| p.target_sheet == sheet_idx && rects_overlap(p.rect, body_rect));
    let has_page_comment_marks = setup.print_comments == 2
        && (sheet.notes.keys().any(|p| {
            p.row >= span.rows.0
                && p.row <= span.rows.1
                && p.col >= span.cols.0
                && p.col <= span.cols.1
        }) || sheet.threads.keys().any(|p| {
            p.row >= span.rows.0
                && p.row <= span.rows.1
                && p.col >= span.cols.0
                && p.col <= span.cols.1
        }));
    let has_page_overlays =
        has_page_cf || has_page_merges || has_page_sparks || has_page_pivots || has_page_comment_marks;
    let page_has_body_work = !body_cols.is_empty()
        && (has_page_overlays
            || has_page_col_styles
            || sheet.row_styles.intersects_range(span.rows.0, span.rows.1)
            || page_span_has_cells_or_styles_bitmap(
                sheet,
                span.rows.0,
                span.rows.1,
                span.cols.0,
                span.cols.1,
            ));

    let mut first_row: Option<(u32, f32)> = None;
    if page_has_body_work {
        let mut cursor_y = y;
        let has_any_row_styles = !sheet.row_styles.is_empty();
        for_each_visible_index(&sheet.rows, hr1, hr2, span.rows.0, span.rows.1, |r, rsz| {
            let h = rsz * px;
            first_row.get_or_insert((r, h));
            let pi = r / crate::store::PAGE_ROWS;
            let ro = r % crate::store::PAGE_ROWS;
            let page = sheet.cells().page(pi);
            let style_page = sheet.styles.page(pi);
            let row_has_cell = page.is_some_and(|p| {
                (p.row_mask[(ro / 64) as usize] & (1u64 << (ro % 64))) != 0
            });
            let row_has_style = has_any_row_styles && sheet.row_styles.contains_key(&r);
            if !has_page_overlays
                && !has_page_col_styles
                && !row_has_style
                && !row_has_cell
                && style_page.is_none()
            {
                cursor_y -= h;
                return;
            }
            for &(c, x, w) in &body_cols {
                if !has_page_overlays && !row_has_style {
                    let cell_here = row_has_cell
                        && page.is_some_and(|p| {
                            p.cols.get(c).is_some_and(|s| s.get_view(ro).is_some())
                        });
                    if !cell_here {
                        let styled_here = (has_page_col_styles && sheet.col_styles.contains_key(&c))
                            || style_page
                                .and_then(|sp| sp.get_col(c))
                                .is_some_and(|sc| style_col_has_row(sc, ro));
                        if !styled_here {
                            continue;
                        }
                    }
                }
                draw_cell(
                    wb,
                    sheet,
                    sheet_idx,
                    setup,
                    state,
                    r,
                    c,
                    x,
                    cursor_y - h,
                    w,
                    h,
                    px,
                    page_scale,
                    &mut out,
                );
            }
            cursor_y -= h;
        });
    }

    if has_page_pivots && let Some((r, h)) = first_row {
        for (label_row, c) in repeated_row_labels(wb, sheet_idx, r) {
            let visual = display::pivot_visual_at(wb, Some(sheet_idx), label_row, c);
            if let Some(&(_, x, w)) = body_cols.iter().find(|col| col.0 == c)
                && let Some(view) = display::view_with_merge(wb, sheet, label_row, c, None, None, None, None, visual)
            {
                draw_view(
                    wb,
                    sheet,
                    sheet_idx,
                    setup,
                    label_row,
                    c,
                    x,
                    y - h,
                    w,
                    h,
                    page_scale,
                    &view,
                    None,
                    0.0,
                    None,
                    state.pattern_clip,
                    &mut out,
                );
            }
        }
    }

    // 5. 网格线（覆盖标题区 + 正文区；跳过隐藏行列，避免筛选百万行生成百万条重叠网格线）
    if setup.gridlines {
        let gl_c = if setup.black_and_white {
            [180, 180, 180]
        } else {
            [205, 205, 205]
        };
        let full_w = title_cols_w + body_w;
        let full_h = title_rows_h + body_h;
        if full_w > 0.0 && full_h > 0.0 {
            let mut x = grid_x0;
            if let Some((ca, cb)) = title_cols {
                for_each_visible_index(&sheet.cols, hc, &[], ca, cb, |_, csz| {
                    out.lines.push((x, grid_top - full_h, x, grid_top, 0.4, gl_c));
                    x += csz * px;
                });
            }
            for_each_visible_index(&sheet.cols, hc, &[], span.cols.0, span.cols.1, |_, csz| {
                out.lines.push((x, grid_top - full_h, x, grid_top, 0.4, gl_c));
                x += csz * px;
            });
            out.lines.push((x, grid_top - full_h, x, grid_top, 0.4, gl_c));

            let mut yy = grid_top;
            if let Some((ta, tb)) = title_rows {
                for_each_visible_index(&sheet.rows, hr1, hr2, ta, tb, |_, rsz| {
                    out.lines.push((grid_x0, yy, grid_x0 + full_w, yy, 0.4, gl_c));
                    yy -= rsz * px;
                });
            }
            for_each_visible_index(&sheet.rows, hr1, hr2, span.rows.0, span.rows.1, |_, rsz| {
                out.lines.push((grid_x0, yy, grid_x0 + full_w, yy, 0.4, gl_c));
                yy -= rsz * px;
            });
            out.lines.push((grid_x0, yy, grid_x0 + full_w, yy, 0.4, gl_c));
        }
    }

    // 6. 页脚（遵守 margins[5] 页脚边距）
    if !raw_footer.is_empty() {
        let (fl, fc, fr) =
            header_parts_with_ctx(raw_footer, display_page_no, total_pages, Some(&state.cache.hdr_ctx));
        let ftr_base = (setup.margins[5] * 72.0).clamp(8.0, (mb - 8.0).max(8.0));
        for (seg, align) in [(fl, 0u8), (fc, 1), (fr, 2)] {
            if seg.is_empty() {
                continue;
            }
            let tw = out.tw(&seg, 8.5);
            let tx = match align {
                1 => (pw - tw) / 2.0,
                2 => pw - mr - tw,
                _ => ml,
            }
            .clamp(2.0, (pw - 2.0).max(2.0));
            out.texts.push(TextOp::simple(
                tx,
                ftr_base,
                8.5,
                seg,
                bw_color([130, 130, 130], setup.black_and_white),
                false,
                false,
                0.0,
            ));
        }
    }

    let sheet_text_end = out.texts.len();
    let sheet_images = out.images.len();
    // 7. 浮动对象（跨页精准锚点）与原位批注浮签
    // Render the same four non-overlapping bands as the cells above.
    let row_bands = [(title_rows, grid_top, title_rows_h), (Some(span.rows), y, body_h)];
    let col_bands = [(title_cols, grid_x0, title_cols_w), (Some(span.cols), body_x0, body_w)];
    for (rows, top, height) in row_bands {
        for (cols, left, width) in col_bands {
            if let (Some(rows), Some(cols)) = (rows, cols) {
                draw_objects(wb, sheet_idx, sheet, setup, state, &PageSpan { rows, cols },
                    left, top, width, height, px, source, wb.date_system, &mut out);
            }
        }
    }
    if out.images.len() > sheet_images {
        out.text_before_pictures = sheet_text_end;
    }
    draw_page_comment_callouts(sheet, setup, state, span, body_x0, y, px, pw, ph, &mut out);

    // 8. 矢量水印层
    emit_watermarks(setup, pw, ph, &mut out);
    out
}

/// 将一份 `Out` 显示列表写入 PDF 的当前页（单表/多表/批注汇总页统一出口）
fn emit_out_to_pdf_page(doc: &mut Doc, out: Out) {
    for (x, y, w, h, color) in out.rects {
        doc.page_mut().rect_fill(x, y, w, h, color);
    }
    for (x, y, w, h, color, alpha) in out.alpha_rects {
        doc.page_mut().rect_fill_alpha(x, y, w, h, color, alpha);
    }
    for (x1, y1, x2, y2, lw, color) in out.lines {
        doc.page_mut().line(x1, y1, x2, y2, lw, color);
    }
    for sl in out.styled_lines {
        doc.page_mut()
            .line_styled(sl.x1, sl.y1, sl.x2, sl.y2, sl.width, sl.color, &sl.dash);
    }
    for (pts, color) in out.polys {
        doc.page_mut().poly(&pts, color, true);
    }
    for sp in out.stroke_polys {
        doc.page_mut()
            .poly_styled(&sp.pts, sp.width, sp.color, &sp.dash, false, 1.0);
    }
    let draw_text = |doc: &mut Doc, t: TextOp| {
        if let Some([cx, cy, cw, ch]) = t.clip {
            doc.page_mut().push_clip(cx, cy, cw, ch);
        }
        doc.draw_text_with_width(
            t.x,
            t.baseline,
            t.size,
            &t.text,
            t.color,
            t.bold,
            t.italic,
            t.rotation,
            t.alpha,
            t.layout_width,
        );
        if t.clip.is_some() {
            doc.page_mut().pop_clip();
        }
    };
    let mut texts = out.texts.into_iter();
    for t in texts.by_ref().take(out.text_before_pictures) {
        draw_text(doc, t);
    }
    for (idx, (x, y, w, h, name, bytes, ext)) in out.images.into_iter().enumerate() {
        // The bytes are left out when the document already has the image.
        let orientation = if doc.has_image(&name) {
            doc.image_orientation(&name)
        } else {
            crate::image_embed::exif_orientation(&bytes)
        };
        let PrintImageTransform {
            clip,
            crop,
            rot_deg,
            flip_h,
            flip_v,
        } = out
            .image_transforms
            .get(idx)
            .copied()
            .unwrap_or_default();
        let has_crop = crop.iter().any(|&v| v > 1e-4);
        if let Some([x, y, w, h]) = clip {
            doc.page_mut().push_clip(x, y, w, h);
        }
        if let Some(baked_crop) = doc.image_baked_crop(&name) {
            let pdf_crop = (has_crop && !baked_crop).then_some(crop);
            doc.page_mut().image_oriented(
                &name, x, y, w, h, pdf_crop, rot_deg, flip_h, flip_v, orientation,
            );
        } else if let Some((img, baked_crop, mask)) =
            crate::image_embed::pdf_picture(&name, &ext, &bytes, crop)
        {
            let pdf_crop = (has_crop && !baked_crop).then_some(crop);
            let effective_orientation = if baked_crop { 1 } else { orientation };
            let name = doc.add_image_with_baked_crop(img, baked_crop);
            if let Some(data) = mask {
                doc.set_image_mask(&name, data);
            }
            doc.set_image_orientation(&name, effective_orientation);
            doc.page_mut().image_oriented(
                &name,
                x,
                y,
                w,
                h,
                pdf_crop,
                rot_deg,
                flip_h,
                flip_v,
                effective_orientation,
            );
        } else if w > 0. && h > 0. {
            // A corrupt frame or decoder limit should be visible on the exported page.
            doc.page_mut().push_clip(x, y, w, h);
            let size = (w / 7.).min(h * 0.7).min(10.);
            doc.draw_text_auto(
                x, y + h * 0.5 - size * 0.3, size, "图片无法解码", [144, 46, 16], false, false, 0., 1.,
            );
            doc.page_mut().pop_clip();
        }
        if clip.is_some() {
            doc.page_mut().pop_clip();
        }
    }
    for t in texts {
        draw_text(doc, t);
    }
    for wm in out.watermarks {
        doc.draw_text_auto(
            wm.x,
            wm.y,
            wm.size,
            &wm.text,
            wm.color,
            true,
            false,
            wm.angle_deg,
            wm.opacity,
        );
    }
}

/// PDF 字体套装（主常规 + 可选真粗体 + 可选系统 CJK 回退常规/粗体）
pub struct PdfFontPack {
    pub regular: Font,
    pub bold: Option<Font>,
    pub fallback: Option<Font>,
    pub fallback_bold: Option<Font>,
}

type TextMetric = std::sync::Arc<dyn Fn(char, f32) -> f32 + Send + Sync>;

/// 按字体套装建立文档。排版度量与屏幕相同，只有画不出的货币符号按改写后的 ISO 代码计宽。
fn open_doc(pack: PdfFontPack) -> (Doc, TextMetric) {
    let mut doc = Doc::new(pack.regular);
    if let Some(b) = pack.bold {
        doc.set_bold_font(b);
    }
    if let Some(fb) = pack.fallback {
        doc.set_fallback_font(fb);
    }
    if let Some(fbb) = pack.fallback_bold {
        doc.set_fallback_bold_font(fbb);
    }
    let missing = doc.missing_currency_code();
    let metric = std::sync::Arc::new(move |ch: char, size: f32| {
        missing(ch).map_or_else(|| display::char_width(ch, size), |code| display::text_width(code, size))
    });
    (doc, metric)
}

/// 导出单表 PDF；返回导出页数
pub fn export_pdf(wb: &Workbook, sheet_idx: usize, path: &Path, font_path: &Path) -> Result<usize> {
    export_pdf_from(wb, sheet_idx, path, font_path, None)
}

pub fn export_pdf_from(
    wb: &Workbook,
    sheet_idx: usize,
    path: &Path,
    font_path: &Path,
    source: Option<&Path>,
) -> Result<usize> {
    export_pdf_pages_from(wb, sheet_idx, path, font_path, source, None)
}

pub fn export_pdf_pages_from(
    wb: &Workbook,
    sheet_idx: usize,
    path: &Path,
    font_path: &Path,
    source: Option<&Path>,
    pages: Option<(usize, usize)>,
) -> Result<usize> {
    let font = Font::load(font_path)?;
    export_pdf_pages_with_fonts(wb, sheet_idx, path, font, None, source, pages)
}

pub fn export_pdf_pages_with_fonts(
    wb: &Workbook,
    sheet_idx: usize,
    path: &Path,
    font: Font,
    bold: Option<Font>,
    source: Option<&Path>,
    pages: Option<(usize, usize)>,
) -> Result<usize> {
    let pack = PdfFontPack {
        regular: font,
        bold,
        fallback: None,
        fallback_bold: None,
    };
    let list = pages.map(|(a, b)| (a..=b).collect::<Vec<_>>());
    export_pdf_sheet_with_pack(wb, sheet_idx, path, pack, source, list.as_deref())
}

/// 导出单表 PDF（支持自定义非连续页码列表、系统 CJK 回退字体链与表尾批注汇总页）
pub fn export_pdf_sheet_with_pack(
    wb: &Workbook,
    sheet_idx: usize,
    path: &Path,
    pack: PdfFontPack,
    source: Option<&Path>,
    page_indices: Option<&[usize]>,
) -> Result<usize> {
    export_pdf_areas_with_pack(wb, sheet_idx, path, pack, source, page_indices, &[])
}

pub fn export_pdf_areas_with_pack(
    wb: &Workbook,
    sheet_idx: usize,
    path: &Path,
    pack: PdfFontPack,
    source: Option<&Path>,
    page_indices: Option<&[usize]>,
    regions: &[PrintRect],
) -> Result<usize> {
    let Some(sheet) = wb.sheets.get(sheet_idx) else {
        anyhow::bail!("没有第 {sheet_idx} 张表");
    };
    let eff_setup = effective_page_setup(wb, sheet_idx);
    let layout = paginate_regions(sheet, &eff_setup, regions);
    let total = layout.total_pages();
    let indices: Vec<usize> = match page_indices {
        Some(list) => list.iter().copied().filter(|&i| i < total).collect(),
        None => (0..total).collect(),
    };
    if indices.is_empty() {
        anyhow::bail!("没有可导出的有效页码（共 {total} 页）");
    }
    let (asc_em, desc_em) = pack.regular.em_metrics();
    let vmetric: Option<std::sync::Arc<dyn Fn(f32) -> (f32, f32) + Send + Sync>> = Some(
        std::sync::Arc::new(move |size: f32| (asc_em * size, desc_em * size)),
    );
    let (mut doc, metric) = open_doc(pack);
    doc.set_metadata(wb.title(), "", &sheet.name);

    let mut renderer = SheetPageRenderer::new(wb, sheet_idx);
    let mut exported = 0usize;
    for pi in indices {
        exported += 1;
        let (pw, ph) = layout.page_size;
        doc.add_page(pw, ph);
        let out = renderer.page_ops_for_pdf(&layout, pi, source, metric.clone(), vmetric.clone(), |name| {
            doc.image_baked_crop(name).is_some()
        });
        emit_out_to_pdf_page(&mut doc, out);
        doc.finish_page();
    }
    doc.write(path)?;
    Ok(exported)
}

/// 导出整本工作簿（全部可见工作表）为一份带 PDF 侧边栏书签目录（`/Outlines`）的出版级 PDF
pub fn export_workbook_pdf_with_pack(
    wb: &Workbook,
    path: &Path,
    pack: PdfFontPack,
    source: Option<&Path>,
) -> Result<usize> {
    let (asc_em, desc_em) = pack.regular.em_metrics();
    let vmetric: Option<std::sync::Arc<dyn Fn(f32) -> (f32, f32) + Send + Sync>> = Some(
        std::sync::Arc::new(move |size: f32| (asc_em * size, desc_em * size)),
    );
    let (mut doc, metric) = open_doc(pack);
    doc.set_metadata(wb.title(), "", "Workbook PDF Export");

    let mut exported = 0usize;
    for (si, sheet) in wb.sheets.iter().enumerate() {
        if sheet.hidden {
            continue;
        }
        let eff_setup = effective_page_setup(wb, si);
        let layout = paginate(sheet, &eff_setup);
        let first_pdf_page = exported;
        doc.add_bookmark(&sheet.name, first_pdf_page);
        let mut renderer = SheetPageRenderer::new(wb, si);
        for pi in 0..layout.total_pages() {
            exported += 1;
            let (pw, ph) = layout.page_size;
            doc.add_page(pw, ph);
            let out = renderer.page_ops_for_pdf(&layout, pi, source, metric.clone(), vmetric.clone(), |name| {
                doc.image_baked_crop(name).is_some()
            });
            emit_out_to_pdf_page(&mut doc, out);
            doc.finish_page();
        }
    }
    doc.write(path)?;
    Ok(exported)
}

fn fvalue_to_value(v: crate::formula::FValue) -> crate::model::Value {
    use crate::formula::FValue;
    use crate::model::Value;
    match v {
        FValue::Empty => Value::Empty,
        FValue::Number(n) => Value::Number(n),
        FValue::Text(t) => Value::Text(t),
        FValue::Bool(b) => Value::Bool(b),
        FValue::Error(e) => Value::Error(e),
        FValue::Array(a) => a
            .data
            .first()
            .cloned()
            .map(fvalue_to_value)
            .unwrap_or(Value::Empty),
        FValue::Lambda(_) => Value::Error(crate::formula::ErrKind::Value),
    }
}

fn nice_step(x: f64) -> f64 {
    if !(x > 0.0) || !x.is_finite() {
        return 1.0;
    }
    let base = 10f64.powf(x.log10().floor());
    for m in [1.0, 2.0, 2.5, 5.0, 10.0] {
        if x <= m * base * (1.0 + 1e-9) {
            return m * base;
        }
    }
    base * 10.0
}

fn nice_max(v: f64) -> f64 {
    if !(v > 0.0) || !v.is_finite() {
        return 1.0;
    }
    let base = 10f64.powf(v.log10().floor());
    for m in [1.0, 2.0, 2.5, 5.0, 10.0] {
        if v <= m * base * (1.0 + 1e-9) {
            return m * base;
        }
    }
    base * 10.0
}

#[cfg(test)]
#[path = "m5p2c_m_print.rs"]
mod m5p2c_m;

#[cfg(test)]
mod m4_19;

#[cfg(test)]
mod wave5_print_tests {
    use super::*;
    use crate::model::{Cell, Sheet, Value};

    #[test]
    fn saved_286_and_temporary_1478_areas_have_exact_scales_and_end_notes() {
        let mut wb = Workbook::new_blank();
        let sh = &mut wb.sheets[0];
        let primary = (0, 0, 1, 1);
        let wide = (3, 3, 3, 3);
        let other = (6, 5, 6, 5);
        sh.cols.set(3, 1600.0);
        sh.page.replace_print_area(Some(primary));
        sh.page.print_area_union = vec![primary, wide];
        sh.page.fit_to_page = true;
        sh.page.fit_width = 1;
        sh.page.fit_height = 0;
        sh.page.print_comments = 1;
        for (r, c, text) in [
            (0, 0, "North"),
            (1, 0, "Hidden"),
            (3, 3, "East"),
            (6, 5, "South"),
            (5, 4, "Gap"),
        ] {
            sh.notes.insert(
                crate::model::CellRef::new(r, c),
                crate::notes::Note { r, c, text: text.into(), author: String::new() },
            );
        }
        sh.hidden_rows_user.insert(1);
        let sh = wb.sheet(0);
        let saved = sh.page.clone();
        let isolated = |area| {
            let mut setup = saved.clone();
            setup.replace_print_area(Some(area));
            paginate(sh, &setup)
        };
        let normal_scale = isolated(primary).scale;
        let narrow_scale = isolated(wide).scale;
        assert!(narrow_scale < normal_scale);
        let check = |requested: &[PrintRect], expected: &[PrintRect], scales: &[f32]| {
            let layout = paginate_regions(sh, &saved, requested);
            assert_eq!(layout.pages.len(), expected.len(), "{requested:?}");
            assert_eq!(layout.setup().print_areas(), expected);
            for (page, &area) in expected.iter().enumerate() {
                assert_eq!(layout.pages[page], isolated(area).pages[0]);
                assert_eq!(layout.page_scale(page), scales[page]);
            }
            let summaries = comment_summary_pages(&wb, 0, &layout);
            assert_eq!(summaries.len(), 1);
            for (name, needed) in [
                ("North", expected.contains(&primary)),
                ("East", expected.contains(&wide)),
                ("South", expected.contains(&other)),
                ("Gap", false),
                ("Hidden", false),
            ] {
                let count = summaries[0].texts.iter().filter(|t| t.text.contains(name)).count();
                assert_eq!(count, usize::from(needed), "{requested:?}: {name}");
            }
            assert_eq!(sh.page, saved);
        };
        check(&[], &[primary, wide], &[narrow_scale, narrow_scale]);
        check(&[primary], &[primary], &[normal_scale]);
        check(&[primary, other], &[primary, other], &[normal_scale, normal_scale]);
        check(&[wide, primary], &[wide, primary], &[narrow_scale, normal_scale]);
        check(&[primary, wide], &[primary, wide], &[normal_scale, narrow_scale]);
        check(&[], &[primary, wide], &[narrow_scale, narrow_scale]);
    }

    #[test]
    fn pdf_amount_and_date_use_actual_glyph_advances_inside_cell_clips() {
        let mut wb = Workbook::new_blank();
        let fonts = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/fonts/subset");
        let regular = Font::load(&fonts.join("NotoSansSC-Regular.subset.ttf")).unwrap();
        let bold = Font::load(&fonts.join("NotoSansSC-Bold.subset.ttf")).unwrap();
        let mut doc = Doc::new(regular);
        doc.set_bold_font(bold);
        for (row, value, format) in [(0, 24326.33, "#,##0.00"), (1, 45658.0, "yyyy-mm-dd")] {
            let style = wb.styles.intern(crate::style::CellStyle {
                format: format.into(), font: "Calibri".into(), bold: row == 1,
                ..crate::style::CellStyle::default_dark()
            });
            wb.sheets[0].set(row, 0, Cell { value: Value::Number(value), formula: None });
            wb.sheets[0].set_style(row, 0, style);
        }
        wb.sheets[0].cols.set(0, 120.0);
        let sheet = wb.sheet(0);
        let layout = paginate(sheet, &sheet.page);
        let out = page_ops(&wb, 0, &layout, 0);
        doc.add_page(layout.page_size.0, layout.page_size.1);
        let runs = ["24,326.33", "2025-01-01"].map(|text| {
            let t = out.texts.iter().find(|t| t.text == text).unwrap();
            let [x, _, width, _] = t.clip.expect("right aligned cell");
            let font = doc.font_for(t.bold);
            let actual = font.text_width(text, t.size);
            assert!(t.x + actual > x + width, "fixture must overflow before fitting");
            (crate::pdf::Page::glyph_hex(font, text), actual, x, x + width)
        });
        emit_out_to_pdf_page(&mut doc, out);
        let ops = &doc.page_mut().ops;
        for (hex, actual, left, right) in runs {
            let op = ops.lines().find(|line| line.contains(&hex)).unwrap();
            let tm: Vec<f32> = op.split_once(" Tf ").unwrap().1.split_once(" Tm ").unwrap().0
                .split_whitespace().map(|n| n.parse().unwrap()).collect();
            assert!(tm[4] >= left && tm[4] + actual * tm[0] < right, "{op}");
        }
    }

    #[test]
    fn paginate_million_row_filtered_sheet_and_fit_to_page_runs_in_o_spans() {
        let mut sh = Sheet::new("MillionPrint");
        sh.set(0, 0, Cell { value: Value::Text("Title".into()), formula: None });
        sh.set(999_999, 3, Cell { value: Value::Number(42.0), formula: None });
        sh.hidden_rows = vec![(20, 999_989)].into();

        let mut setup = PageSetup::default();
        let t0 = std::time::Instant::now();
        let layout = paginate(&sh, &setup);
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert!(elapsed_ms < 20.0, "expected O(spans) < 20 ms, got {elapsed_ms:.2} ms");
        assert_eq!(layout.pages.len(), 1, "30 visible rows with 999,970 hidden rows must fit on 1 page");
        assert_eq!(layout.pages[0].rows, (0, 999_999));

        sh.hidden_rows = Default::default();
        setup.fit_to_page = true;
        setup.fit_width = 1;
        setup.fit_height = 1;
        let t1 = std::time::Instant::now();
        let fit_layout = paginate(&sh, &setup);
        assert!(t1.elapsed().as_secs_f64() * 1000.0 < 20.0);
        assert!(!fit_layout.pages.is_empty());
    }

    #[test]
    fn render_page_skips_million_hidden_rows_and_emits_only_visible_gridlines() {
        let mut wb = Workbook::new_blank();
        let sh = &mut wb.sheets[0];
        sh.set(0, 0, Cell { value: Value::Text("Header".into()), formula: None });
        sh.set(999_999, 2, Cell { value: Value::Number(99.0), formula: None });
        sh.hidden_rows = vec![(20, 999_989)].into();
        sh.page.gridlines = true;

        let layout = paginate(sh, &sh.page);
        assert_eq!(layout.pages.len(), 1);
        let t0 = std::time::Instant::now();
        let out = page_ops(&wb, 0, &layout, 0);
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert!(elapsed_ms < 30.0, "render_page took {elapsed_ms:.2} ms");
        // 30 visible rows -> 31 horizontal gridlines + 3 visible cols -> 4 vertical gridlines = 35 lines
        assert_eq!(out.lines.len(), 35, "must not emit hidden-row duplicate gridlines");
    }

    #[test]
    fn paginate_skips_empty_pages_by_default_and_preserves_with_gridlines_or_print_area() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Text("TopLeft".into()), formula: None });
        wb.sheets[0].set(300, 20, Cell { value: Value::Text("BottomRight".into()), formula: None });

        // Default setup (gridlines=false, headings=false, print_area=None): skip empty pages!
        let default_setup = PageSetup::default();
        let sparse_layout = paginate(&wb.sheets[0], &default_setup);
        assert_eq!(
            sparse_layout.pages.len(),
            2,
            "sparse sheet with only A1 and U301 should skip all intermediate empty pages"
        );
        let p0 = page_ops(&wb, 0, &sparse_layout, 0);
        let p1 = page_ops(&wb, 0, &sparse_layout, 1);
        assert!(p0.texts.iter().any(|t| t.text == "TopLeft"));
        assert!(p1.texts.iter().any(|t| t.text == "BottomRight"));

        // With gridlines enabled, empty intermediate pages must be preserved.
        let mut grid_setup = PageSetup::default();
        grid_setup.gridlines = true;
        let grid_layout = paginate(&wb.sheets[0], &grid_setup);
        assert!(
            grid_layout.pages.len() > 2,
            "gridlines=true must keep full page grid, got {}",
            grid_layout.pages.len()
        );

        // With explicit print_area, all pages inside print_area must be preserved.
        let mut area_setup = PageSetup::default();
        area_setup.print_area = Some((0, 0, 300, 20));
        let area_layout = paginate(&wb.sheets[0], &area_setup);
        assert!(
            area_layout.pages.len() > 2,
            "explicit print_area must keep all pages in range, got {}",
            area_layout.pages.len()
        );
    }

    fn span_has_any_content_naive(sheet: &Sheet, span: &PageSpan) -> bool {
        let (r1, r2) = span.rows;
        let (c1, c2) = span.cols;
        if sheet.row_styles.keys().any(|&r| r >= r1 && r <= r2)
            || sheet.col_styles.keys().any(|&c| c >= c1 && c <= c2)
        {
            return true;
        }
        for r in r1..=r2 {
            for c in c1..=c2 {
                if sheet.get(r, c).is_some()
                    || sheet.styles.get(&crate::model::CellRef { row: r, col: c }).is_some()
                {
                    return true;
                }
            }
        }
        let rect = (r1, c1, r2, c2);
        sheet.merges.iter().any(|&m| rects_overlap(m, rect))
            || sheet
                .cf
                .blocks
                .iter()
                .any(|b| b.ranges.iter().any(|&r| rects_overlap(r, rect)))
            || sheet
                .sparklines
                .iter()
                .any(|sp| sp.r >= r1 && sp.r <= r2 && sp.c >= c1 && sp.c <= c2)
            || sheet
                .notes
                .keys()
                .any(|p| p.row >= r1 && p.row <= r2 && p.col >= c1 && p.col <= c2)
            || sheet
                .threads
                .keys()
                .any(|p| p.row >= r1 && p.row <= r2 && p.col >= c1 && p.col <= c2)
            || sheet.charts.iter().any(|ch| rects_overlap(ch.anchor, rect))
            || sheet
                .pictures
                .iter()
                .any(|pic| rects_overlap(pic.bounding_cells_on_sheet(sheet), rect))
            || sheet
                .textboxes
                .iter()
                .any(|tb| rects_overlap((tb.from.2, tb.from.0, tb.to.2, tb.to.0), rect))
    }

    #[test]
    fn paginate_empty_page_pruning_index_matches_naive_across_all_content_types_and_modes() {
        let mut wb = Workbook::new_blank();
        let sh = &mut wb.sheets[0];
        // 1. 单元格值
        sh.set(0, 0, Cell { value: Value::Text("A1".into()), formula: None });
        // 2. 单元格稀疏样式（无格值）
        sh.styles.insert(crate::model::CellRef { row: 60, col: 1 }, 1);
        // 3. 整行样式与整列样式
        sh.row_styles.insert(120, 1);
        sh.col_styles.insert(20, 1);
        // 4. 合并单元格
        sh.merges.merge_range(180, 10, 182, 12);
        // 5. 条件格式（>20 个区域，同时覆盖 RectOverlapIndex 排序双向分支）
        let mut cf_ranges = Vec::new();
        for k in 0..24u32 {
            cf_ranges.push((240 + k, 1, 240 + k, 2));
        }
        sh.cf.dxfs.push(crate::cf::Dxf {
            fill: Some([254, 243, 199]),
            ..Default::default()
        });
        sh.cf.blocks.push(crate::cf::CfBlock {
            ranges: cf_ranges,
            rules: vec![crate::cf::CfRule {
                kind: crate::cf::CfKind::Avg {
                    above: true,
                    equal: false,
                    std_dev: 0,
                    dxf: 0,
                },
                stop: false,
                priority: 1,
            }],
            pivot: false,
        });
        // 6. 迷你图
        let mut sp = crate::sparkline::Sparkline::default();
        sp.r = 290;
        sp.c = 10;
        sp.rect = (0, 0, 0, 1);
        sh.sparklines.push(sp);
        // 7. 传统批注
        sh.notes.insert(
            crate::model::CellRef { row: 340, col: 1 },
            crate::notes::Note {
                r: 340,
                c: 1,
                text: "note".into(),
                author: "tester".into(),
            },
        );
        // 8. 线程批注
        sh.threads.insert(
            crate::model::CellRef { row: 390, col: 10 },
            crate::notes::ThreadedComment {
                r: 390,
                c: 10,
                resolved: false,
                entries: Vec::new(),
            },
        );
        // 9. 图表
        let mut ch = crate::charts::Chart::default();
        ch.anchor = (440, 1, 450, 4);
        sh.charts.push(ch);
        // 10. 图片
        let mut pic = crate::pic::Picture::default();
        pic.rect = (490, 10, 498, 12);
        sh.pictures.push(pic);
        // 11. 文本框
        let mut tb = crate::textbox::TextBox::default();
        tb.from = (1, 0, 540, 0);
        tb.to = (3, 0, 545, 0);
        sh.textboxes.push(tb);

        for over_then_down in [false, true] {
            for with_titles in [false, true] {
                let mut setup = PageSetup::default();
                setup.page_order_over_then_down = over_then_down;
                if with_titles {
                    setup.title_rows = Some((0, 1));
                    setup.title_cols = Some((0, 0));
                }
                let pruned = paginate(&wb.sheets[0], &setup);

                // 用 headings=true 取未裁剪全网格，再以朴素全表扫描对照验证每一页保留决策完全一致。
                let mut unpruned_setup = setup.clone();
                unpruned_setup.gridlines = true;
                let full_grid = paginate(&wb.sheets[0], &unpruned_setup);
                let expected: Vec<PageSpan> = full_grid
                    .pages
                    .iter()
                    .filter(|span| span_has_any_content_naive(&wb.sheets[0], span))
                    .cloned()
                    .collect();
                assert!(
                    pruned.pages.len() < full_grid.pages.len(),
                    "default setup should prune empty pages (over={over_then_down}, titles={with_titles})"
                );
                assert_eq!(
                    pruned.pages, expected,
                    "indexed pruning must match naive scan exactly (over={over_then_down}, titles={with_titles})"
                );
            }
        }

        // headings=true 与显式 print_area 必须完整保留网格页，不做空页裁剪。
        let mut heading_setup = PageSetup::default();
        heading_setup.headings = true;
        let heading_layout = paginate(&wb.sheets[0], &heading_setup);
        let mut grid_setup = PageSetup::default();
        grid_setup.gridlines = true;
        let grid_layout = paginate(&wb.sheets[0], &grid_setup);
        assert!(heading_layout.pages.len() >= grid_layout.pages.len());

        let mut area_setup = PageSetup::default();
        area_setup.print_area = Some((0, 0, 300, 18));
        let area_layout = paginate(&wb.sheets[0], &area_setup);
        let mut area_grid_setup = area_setup.clone();
        area_grid_setup.gridlines = true;
        assert_eq!(
            area_layout.pages,
            paginate(&wb.sheets[0], &area_grid_setup).pages
        );

        // 验证 SheetRenderCache 跨页复用与单次 page_ops_with 输出完全一致。
        let layout = paginate(&wb.sheets[0], &PageSetup::default());
        let mut cache = SheetRenderCache::new(&wb, 0);
        for pi in 0..layout.pages.len().min(6) {
            let cached = cache.page_ops(&wb, 0, &layout, pi, None);
            let direct = page_ops_with(&wb, 0, &layout, pi, None);
            assert_eq!(cached.rects, direct.rects);
            assert_eq!(cached.lines, direct.lines);
            assert_eq!(cached.texts.len(), direct.texts.len());
            assert_eq!(cached.watermarks.len(), direct.watermarks.len());
        }
    }

    #[test]
    fn paginate_many_row_styles_empty_page_pruning_avoids_quadratic_scan() {
        let mut sh = Sheet::new("ManyRowStyles");
        sh.set(0, 0, Cell { value: Value::Text("Start".into()), formula: None });
        sh.set(40_000, 18, Cell { value: Value::Text("End".into()), formula: None });
        // 20,000 条整行样式分布在首尾两段，中间 10,000..30,000 行完全空白（约 400+ 行页 × 3 列页 = 1200+ 空页）。
        for r in 0..10_000u32 {
            sh.row_styles.insert(r, 1);
        }
        for r in 30_000..40_000u32 {
            sh.row_styles.insert(r, 1);
        }
        // 叠加大量批注与合并单元格，确保空页裁剪不再逐页扫描全表集合。
        for i in 0..300u32 {
            sh.notes.insert(
                crate::model::CellRef { row: i * 10, col: 0 },
                crate::notes::Note {
                    r: i * 10,
                    c: 0,
                    text: "n".into(),
                    author: "a".into(),
                },
            );
            sh.merges.merge_range(30_000 + i * 10, 1, 30_000 + i * 10, 2);
        }

        let setup = PageSetup::default();
        let t0 = std::time::Instant::now();
        let layout = paginate(&sh, &setup);
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;

        assert!(
            elapsed_ms < 500.0,
            "paginate with 20k row_styles and >2000 candidate pages must avoid O(Pages * |row_styles|), took {elapsed_ms:.2} ms"
        );
        // 中间完全空白区 10,000..30,000 内的纯空页必须全部被裁剪。
        assert!(
            layout
                .pages
                .iter()
                .all(|p| !(p.rows.0 >= 10_000 && p.rows.1 < 30_000)),
            "all completely empty pages in rows 10,000..30,000 must be pruned"
        );
        // 首尾含 row_styles / 单元格的页必须保留。
        assert!(layout.pages.iter().any(|p| p.rows.0 == 0 && p.cols.0 == 0));
        assert!(
            layout
                .pages
                .iter()
                .any(|p| p.rows.0 <= 40_000 && p.rows.1 >= 40_000 && p.cols.1 >= 18)
        );
    }

    #[test]
    fn paginate_and_render_cache_million_axis_row_styles_avoid_key_expansion() {
        let mut wb = Workbook::new_blank();
        {
            let sh = wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Text("Top".into()), formula: None });
            sh.set(999_999, 15, Cell { value: Value::Text("Bottom".into()), formula: None });
            // 100 万行按区间压缩仅存 2 个 span（留出 400_000..=599_999 纯空白区用于验证裁剪）。
            sh.row_styles.set_range(0, 399_999, 1);
            sh.row_styles.set_range(600_000, 999_999, 2);
            assert_eq!(sh.row_styles.spans().len(), 2);
            assert_eq!(sh.row_styles.len(), 800_000);
        }

        // 1) PageContentIndex::build + span_has_any_content 直接查 AxisStyles::intersects_range，不展开百万行键。
        let row_spans = vec![(0, 49), (400_000, 400_049), (500_000, 500_049), (999_950, 999_999)];
        let col_spans = vec![(0, 8), (9, 15)];
        let t_idx = std::time::Instant::now();
        let idx = PageContentIndex::build(wb.sheet(0), &row_spans, &col_spans, 0, 999_999, 0, 15);
        assert!(
            t_idx.elapsed() < std::time::Duration::from_millis(50),
            "PageContentIndex::build must be O(1)/O(objects), not O(1M row styles), took {:?}",
            t_idx.elapsed()
        );
        assert!(idx.span_has_any_content(wb.sheet(0), 0, 0, &PageSpan { rows: (0, 49), cols: (0, 8) }));
        assert!(!idx.span_has_any_content(
            wb.sheet(0),
            2,
            1,
            &PageSpan { rows: (500_000, 500_049), cols: (9, 15) }
        ));
        assert!(idx.span_has_any_content(
            wb.sheet(0),
            3,
            1,
            &PageSpan { rows: (999_950, 999_999), cols: (9, 15) }
        ));

        // 2) paginate() 与 SheetRenderCache::new() 均不得展开百万行 row_styles。
        let setup = PageSetup::default();
        let t_pag = std::time::Instant::now();
        let layout = paginate(wb.sheet(0), &setup);
        assert!(
            t_pag.elapsed() < std::time::Duration::from_secs(2),
            "paginate on 1M compressed row styles must stay fast, took {:?}",
            t_pag.elapsed()
        );
        assert!(
            layout
                .pages
                .iter()
                .all(|p| !(p.rows.0 >= 400_000 && p.rows.1 <= 599_999)),
            "all empty pages in 400_000..=599_999 must be pruned"
        );
        assert!(layout.pages.iter().any(|p| p.rows.0 == 0 && p.cols.0 == 0));
        assert!(layout.pages.iter().any(|p| p.rows.0 <= 999_999 && p.rows.1 >= 999_999));

        let t_cache = std::time::Instant::now();
        let mut cache = SheetRenderCache::new(&wb, 0);
        assert!(
            t_cache.elapsed() < std::time::Duration::from_millis(100),
            "SheetRenderCache::new must not expand 1M AxisStyles keys, took {:?}",
            t_cache.elapsed()
        );
        let cached_first = cache.page_ops(&wb, 0, &layout, 0, None);
        let direct_first = page_ops_with(&wb, 0, &layout, 0, None);
        assert_eq!(cached_first.rects, direct_first.rects);
        assert_eq!(cached_first.texts.len(), direct_first.texts.len());
    }

    #[test]
    fn render_cache_reuses_media_archive_and_arc_image_bytes_across_pages() {
        // Minimal valid 1x1 RGB PNG (67 bytes).
        const PNG_1X1: &[u8] = &[
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A,
            0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
            0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01,
            0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53,
            0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41,
            0x54, 0x08, 0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00,
            0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D,
            0xB0, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E,
            0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        let dir = tempfile::tempdir().unwrap();
        let xlsx_path = dir.path().join("multi_pic_print.xlsx");
        let mut wb = Workbook::new_blank();
        {
            let sh = wb.sheet_mut(0);
            for r in 0..120u32 {
                sh.set(
                    r,
                    0,
                    Cell {
                        value: Value::Text(format!("Row {r}").into()),
                        formula: None,
                    },
                );
            }
        }
        crate::xlsx::save(&xlsx_path, &wb).unwrap();
        crate::fixups::write_parts(
            &xlsx_path,
            &[("xl/media/image1.png".to_owned(), PNG_1X1.to_vec())],
        )
        .unwrap();
        wb.path = Some(xlsx_path.clone());
        let mk_pic = |id: u32, r1: u32| crate::pic::Picture {
            rect: (r1, 1, r1 + 4, 3),
            off: [0; 4],
            part: "xl/media/image1.png".into(),
            data: None,
            ext: "png".into(),
            name: format!("Pic{id}"),
            rot_deg: 0.0,
            crop: [0.0; 4],
            ..Default::default()
        };
        wb.sheet_mut(0).pictures.push(mk_pic(1, 1));
        wb.sheet_mut(0).pictures.push(mk_pic(2, 80));

        let layout = paginate(wb.sheet(0), &wb.sheet(0).page);
        assert!(layout.pages.len() >= 2, "expected at least 2 pages");
        let p0_idx = layout
            .pages
            .iter()
            .position(|p| p.rows.0 <= 1 && p.rows.1 >= 1)
            .expect("page covering row 1");
        let p1_idx = layout
            .pages
            .iter()
            .position(|p| p.rows.0 <= 80 && p.rows.1 >= 80)
            .expect("page covering row 80");
        assert_ne!(p0_idx, p1_idx);

        let mut cache = SheetRenderCache::new(&wb, 0);
        let out0 = cache.page_ops(&wb, 0, &layout, p0_idx, Some(&xlsx_path));
        let out1 = cache.page_ops(&wb, 0, &layout, p1_idx, Some(&xlsx_path));
        assert_eq!(out0.images.len(), 1);
        assert_eq!(out1.images.len(), 1);
        assert_eq!(
            cache.media_archive_opens, 1,
            "SheetRenderCache must open the media ZIP archive at most once across all pictures/pages"
        );
        assert!(
            std::sync::Arc::ptr_eq(&out0.images[0].5.0, &out1.images[0].5.0),
            "repeated references to the same media part must share Arc<Vec<u8>> without cloning"
        );

        // Verify multi-page PDF export with image deduplication and per-page finish_page() succeeds cleanly.
        let font_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../assets/fonts/subset/NotoSansSC-Regular.subset.ttf");
        let pdf_path = dir.path().join("multi_pic_print.pdf");
        let exported = export_pdf_from(&wb, 0, &pdf_path, &font_path, Some(&xlsx_path)).unwrap();
        assert_eq!(exported, layout.pages.len());
        let pdf_bytes = std::fs::read(&pdf_path).unwrap();
        assert!(pdf_bytes.starts_with(b"%PDF-"));
        assert!(
            pdf_bytes.ends_with(b"%%EOF\n") || pdf_bytes.ends_with(b"%%EOF"),
            "PDF must terminate with %%EOF"
        );
    }

    #[test]
    fn render_cache_and_pdf_export_hydrate_lazy_pictures_from_encrypted_xlsx_and_office_source() {
        const PNG_1X1: &[u8] = &[
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A,
            0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
            0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01,
            0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53,
            0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41,
            0x54, 0x08, 0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00,
            0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D,
            0xB0, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E,
            0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        let dir = tempfile::tempdir().unwrap();
        let font_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../assets/fonts/subset/NotoSansSC-Regular.subset.ttf");

        // 1. 加密 .xlsx（无 decrypted 缓存、pic.data == None）
        let enc_path = dir.path().join("enc_print.xlsx");
        let mut enc_wb = Workbook::new_blank();
        enc_wb.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Text("Encrypted".into()),
                formula: None,
            },
        );
        enc_wb.sheet_mut(0).pictures.push(crate::pic::Picture {
            rect: (1, 1, 4, 3),
            off: [0; 4],
            part: "xl/media/image1.png".into(),
            data: Some(std::sync::Arc::new(PNG_1X1.to_vec())),
            ext: "png".into(),
            name: "EncPic".into(),
            rot_deg: 0.0,
            crop: [0.0; 4],
            ..Default::default()
        });
        enc_wb.sheet_mut(0).pictures_dirty = true;
        enc_wb.encryption = Some(crate::crypto::EncryptionSettings::new("printpass"));
        crate::xlsx::save_atomic(&enc_path, &enc_wb).unwrap();

        let mut loaded_enc =
            crate::xlsx::load_with_password(&enc_path, "printpass").unwrap();
        loaded_enc.decrypted = None;
        loaded_enc.base_package = None;
        loaded_enc.sheet_mut(0).pictures[0].data = None;

        let layout_enc = paginate(loaded_enc.sheet(0), &loaded_enc.sheet(0).page);
        let mut cache_enc = SheetRenderCache::new(&loaded_enc, 0);
        let out_enc = cache_enc.page_ops(&loaded_enc, 0, &layout_enc, 0, Some(&enc_path));
        assert_eq!(out_enc.images.len(), 1, "加密 .xlsx 延迟图片必须被渲染缓存加载");
        assert_eq!(out_enc.images[0].5.as_slice(), PNG_1X1);
        assert_eq!(cache_enc.media_archive_opens, 1);

        let pdf_enc = dir.path().join("enc_print.pdf");
        let pages = export_pdf_from(&loaded_enc, 0, &pdf_enc, &font_path, Some(&enc_path)).unwrap();
        assert_eq!(pages, 1);
        let pdf_enc_bytes = std::fs::read(&pdf_enc).unwrap();
        assert!(String::from_utf8_lossy(&pdf_enc_bytes).contains("/Subtype /Image"));

        // 2. office_source 归一化包：source 指向不含 xl/media/* 的普通 ZIP（模拟 .ods），
        //    必须优先经 wb.open_media_zip_source() 从 office_source.normalized 读取图片。
        let norm_path = dir.path().join("norm_print.xlsx");
        let mut norm_wb = Workbook::new_blank();
        norm_wb.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Text("OfficeSource".into()),
                formula: None,
            },
        );
        norm_wb.sheet_mut(0).pictures.push(crate::pic::Picture {
            rect: (1, 1, 4, 3),
            off: [0; 4],
            part: "xl/media/image1.png".into(),
            data: Some(std::sync::Arc::new(PNG_1X1.to_vec())),
            ext: "png".into(),
            name: "OfficePic".into(),
            rot_deg: 0.0,
            crop: [0.0; 4],
            ..Default::default()
        });
        norm_wb.sheet_mut(0).pictures_dirty = true;
        crate::xlsx::save_atomic(&norm_path, &norm_wb).unwrap();

        let fake_ods = dir.path().join("source.ods");
        {
            let f = std::fs::File::create(&fake_ods).unwrap();
            let mut z = zip::ZipWriter::new(f);
            z.start_file("mimetype", zip::write::SimpleFileOptions::default())
                .unwrap();
            std::io::Write::write_all(&mut z, b"application/vnd.oasis.opendocument.spreadsheet")
                .unwrap();
            z.finish().unwrap();
        }
        let mut office_wb = crate::xlsx::load(&norm_path).unwrap();
        office_wb.path = Some(fake_ods.clone());
        office_wb.decrypted = None;
        office_wb.base_package = None;
        office_wb.office_source = Some(std::sync::Arc::new(crate::office_compat::Source {
            original_digest: [0u8; 32],
            normalized: norm_path.clone(),
            has_normalized: true,
            attachments: None,
            native_properties: None,
            simple_biff_source: false,
            wps_origin: false,
            password_mode: None,
            delegated_full_rewrite: false,
            _directory: None,
        }));
        office_wb.sheet_mut(0).pictures[0].data = None;

        let layout_off = paginate(office_wb.sheet(0), &office_wb.sheet(0).page);
        let mut cache_off = SheetRenderCache::new(&office_wb, 0);
        let out_off = cache_off.page_ops(&office_wb, 0, &layout_off, 0, Some(&fake_ods));
        assert_eq!(out_off.images.len(), 1, "office_source 延迟图片必须被渲染缓存加载");
        assert_eq!(out_off.images[0].5.as_slice(), PNG_1X1);
    }

    #[test]
    fn continuous_layout_and_visual_bounds_skip_hidden_rows_and_expand_merges() {
        let mut wb = Workbook::new_blank();
        {
            let sh = wb.sheet_mut(0);
            sh.set(
                1,
                1,
                crate::model::Cell {
                    value: crate::model::Value::Text("标题".into()),
                    formula: None,
                },
            );
            sh.merges.push((1, 1, 1, 4));
            sh.set(
                20,
                2,
                crate::model::Cell {
                    value: crate::model::Value::Number(100.0),
                    formula: None,
                },
            );
            sh.hidden_rows.insert_range(5, 9);
            sh.hidden_rows_user.insert_range(8, 12);
        }
        let sh = wb.sheet(0);
        // 5..=9 (5 行) ∪ 8..=12 (5 行) = 5..=12 (共 8 行去重隐藏)
        assert_eq!(count_hidden_rows_in_range(sh, 1, 20), 8);
        assert_eq!(sheet_visual_export_bounds(sh), Some((1, 1, 20, 4)));
        assert_eq!(expand_bounds_for_merges(sh, (1, 1, 5, 2)), (1, 1, 5, 4));

        let mut setup = sh.page.clone();
        setup.gridlines = true;
        setup.headings = true;
        let layout = continuous_layout(sh, &setup, (1, 1, 20, 4), 18.0);
        assert_eq!(layout.pages.len(), 1);
        assert_eq!(layout.pages[0].rows, (1, 20));
        assert_eq!(layout.pages[0].cols, (1, 4));
        assert!(layout.page_size.0 > 100.0 && layout.page_size.1 > 100.0);
        let out = page_ops(&wb, 0, &layout, 0);
        assert!(!out.texts.is_empty());
        assert!(!out.lines.is_empty());
    }

    #[test]
    fn m10_print_draw_chart_uses_date1904_for_axis_ticks_and_data_labels() {
        let mut ch = crate::charts::Chart {
            kind: crate::charts::ChartKind::Column,
            title: "DateAxis".into(),
            show_labels: true,
            series: vec![crate::charts::Series {
                name: "S".into(),
                cats: vec!["A".into(), "B".into()],
                vals: vec![0.0, 366.0],
                ..Default::default()
            }],
            ..Default::default()
        };
        ch.y_axis.num_fmt = "yyyy-mm-dd".into();
        ch.y_axis.min = Some(0.0);
        ch.y_axis.max = Some(366.0);

        let mut out_1904 = Out::default();
        draw_chart_in_bounds_in(
            &ch,
            (0.0, 0.0, 400.0, 260.0),
            false,
            crate::model::DateSystem::D1904,
            &mut out_1904,
        );
        let texts_1904: Vec<&str> = out_1904.texts.iter().map(|t| t.text.as_str()).collect();
        assert!(
            texts_1904.iter().any(|t| *t == "1904-01-01"),
            "D1904 chart ticks/labels must format serial 0 as 1904-01-01, got {texts_1904:?}"
        );
        assert!(
            texts_1904.iter().any(|t| *t == "1905-01-01"),
            "D1904 chart ticks/labels must format serial 366 as 1905-01-01, got {texts_1904:?}"
        );

        let mut out_1900 = Out::default();
        draw_chart_in_bounds_in(
            &ch,
            (0.0, 0.0, 400.0, 260.0),
            false,
            crate::model::DateSystem::D1900,
            &mut out_1900,
        );
        let texts_1900: Vec<&str> = out_1900.texts.iter().map(|t| t.text.as_str()).collect();
        assert!(
            !texts_1900.iter().any(|t| *t == "1904-01-01" || *t == "1905-01-01"),
            "D1900 chart must not use 1904 epoch dates, got {texts_1900:?}"
        );
    }

    #[test]
    fn m13_pdf_picture_xobject_names_avoid_cjk_and_stem_collisions_and_deduplicate() {
        fn png_1x1_rgb(r: u8, g: u8, b: u8) -> Vec<u8> {
            use std::io::Write as _;
            fn crc32(bytes: &[u8]) -> u32 {
                let mut c = 0xFFFF_FFFFu32;
                for &byte in bytes {
                    c ^= u32::from(byte);
                    for _ in 0..8 {
                        c = if c & 1 != 0 { (c >> 1) ^ 0xEDB8_8320 } else { c >> 1 };
                    }
                }
                !c
            }
            fn push_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
                out.extend_from_slice(&(data.len() as u32).to_be_bytes());
                let start = out.len();
                out.extend_from_slice(kind);
                out.extend_from_slice(data);
                let crc = crc32(&out[start..]);
                out.extend_from_slice(&crc.to_be_bytes());
            }
            let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
            push_chunk(&mut png, b"IHDR", &[0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0]);
            let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
            enc.write_all(&[0, r, g, b]).unwrap();
            let idat = enc.finish().unwrap();
            push_chunk(&mut png, b"IDAT", &idat);
            push_chunk(&mut png, b"IEND", &[]);
            png
        }

        let png_red = png_1x1_rgb(240, 32, 32);
        let png_blue = png_1x1_rgb(24, 64, 240);

        let mk_pic = |part: &str, ext: &str, data: Option<&[u8]>, crop: [f32; 4], row: u32| {
            crate::pic::Picture {
                rect: (row, 0, row + 2, 2),
                off: [0; 4],
                part: part.into(),
                data: data.map(|b| std::sync::Arc::new(b.to_vec())),
                ext: ext.into(),
                name: String::new(),
                rot_deg: 0.0,
                crop,
                ..Default::default()
            }
        };

        // 1. Naming uniqueness across CJK stems, same-stem extensions, punctuation variants,
        // crop variants, and empty-part in-memory payloads.
        let n_cover = pdf_picture_xobject_name(&mk_pic("xl/media/封面.png", "png", Some(&png_red), [0.0; 4], 0));
        let n_seal = pdf_picture_xobject_name(&mk_pic("xl/media/公章.png", "png", Some(&png_blue), [0.0; 4], 0));
        let n_seal_dup = pdf_picture_xobject_name(&mk_pic("xl/media/公章.png", "png", None, [0.0; 4], 50));
        let n_seal_crop = pdf_picture_xobject_name(&mk_pic("xl/media/公章.png", "png", Some(&png_blue), [0.1, 0.0, 0.0, 0.0], 0));
        let n_ext_png = pdf_picture_xobject_name(&mk_pic("xl/media/logo.png", "png", None, [0.0; 4], 0));
        let n_ext_jpg = pdf_picture_xobject_name(&mk_pic("xl/media/logo.jpg", "jpg", None, [0.0; 4], 0));
        let n_punc_u = pdf_picture_xobject_name(&mk_pic("xl/media/pic_1.png", "png", None, [0.0; 4], 0));
        let n_punc_d = pdf_picture_xobject_name(&mk_pic("xl/media/pic-1.png", "png", None, [0.0; 4], 0));
        let n_mem_red = pdf_picture_xobject_name(&mk_pic("", "png", Some(&png_red), [0.0; 4], 0));
        let n_mem_blue = pdf_picture_xobject_name(&mk_pic("", "png", Some(&png_blue), [0.0; 4], 0));
        let n_mem_red_dup = pdf_picture_xobject_name(&mk_pic("", "PNG", Some(&png_red), [0.0; 4], 50));

        assert_ne!(n_cover, n_seal, "CJK filenames must not collide");
        assert_eq!(n_seal, n_seal_dup, "identical shared media part must deduplicate across pages");
        assert_ne!(n_seal, n_seal_crop, "cropped image must get distinct XObject name");
        assert_ne!(n_ext_png, n_ext_jpg, "same stem with different ext must not collide");
        assert_ne!(n_punc_u, n_punc_d, "punctuation variants must not collide");
        assert_ne!(n_mem_red, n_mem_blue, "empty-part pictures with distinct bytes must not collide");
        assert_eq!(n_mem_red, n_mem_red_dup, "empty-part pictures with identical bytes must deduplicate");
        for name in [&n_cover, &n_seal, &n_seal_crop, &n_ext_png, &n_mem_red] {
            assert!(name.starts_with("Im") && name.chars().all(|c| c.is_ascii_alphanumeric()));
        }

        // 2. End-to-end multi-page PDF export: 封面.png + 公章.png on page 1, shared 公章.png again
        // on page 2 -> must embed exactly 2 distinct /Subtype /Image XObjects (not 1 colliding, not 3 duplicated).
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, crate::model::Cell { value: crate::model::Value::Text("第一页".into()), formula: None });
        wb.sheets[0].set(60, 0, crate::model::Cell { value: crate::model::Value::Text("第二页".into()), formula: None });
        wb.sheets[0].page.row_breaks.push(55);
        wb.sheets[0].pictures.push(mk_pic("xl/media/封面.png", "png", Some(&png_red), [0.0; 4], 1));
        wb.sheets[0].pictures.push(mk_pic("xl/media/公章.png", "png", Some(&png_blue), [0.0; 4], 5));
        wb.sheets[0].pictures.push(mk_pic("xl/media/公章.png", "png", Some(&png_blue), [0.0; 4], 61));

        let dir = tempfile::tempdir().unwrap();
        let pdf_path = dir.path().join("cjk_pics.pdf");
        let font_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../assets/fonts/subset/NotoSansSC-Regular.subset.ttf");
        let pages = export_pdf(&wb, 0, &pdf_path, &font_path).unwrap();
        assert!(pages >= 2, "expected multi-page PDF, got {pages}");
        let pdf_bytes = std::fs::read(&pdf_path).unwrap();
        let pdf_text = String::from_utf8_lossy(&pdf_bytes);
        let xobj_count = pdf_text.matches("/Subtype /Image").count();
        assert_eq!(
            xobj_count, 2,
            "封面.png and 公章.png must embed as 2 distinct XObjects while shared 公章.png deduplicates across pages"
        );
        assert!(pdf_text.contains(&format!("/{n_cover}")));
        assert!(pdf_text.contains(&format!("/{n_seal}")));
    }
}

#[cfg(test)]
mod m4x18;
#[cfg(test)]
mod m5p1;

#[cfg(test)]
mod m5p2c_q;
