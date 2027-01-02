use eframe::egui::{self, Color32, Mesh, Pos2, Rect, Shape, Vec2};
use sheetcore::{
    cf,
    merges::MergeIndex,
    model::DateSystem,
    page::PageSetup,
    store::{CellVersion, CellView},
    style::Border,
    Sheet, Workbook,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{
    Arc, Condvar, Mutex,
    atomic::{AtomicBool, Ordering},
    mpsc,
};

pub(crate) type MergeRect = (u32, u32, u32, u32);

/// 细粒度渲染与布局缓存失效位标志（F40）：
/// 区分条件格式、数据验证、合并单元格、布局轴/分页、图表与跨表 LRU，
/// 避免局部元信息改动误清无关表的 `sheet_lru`、`charts`、`cell_galleys` 或 `view_axes_cache`。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct RenderCacheInvalidation(u8);

impl RenderCacheInvalidation {
    pub(crate) const NONE: Self = Self(0);
    pub(crate) const CF: Self = Self(1 << 0);
    pub(crate) const DV: Self = Self(1 << 1);
    pub(crate) const MERGES: Self = Self(1 << 2);
    pub(crate) const LAYOUT: Self = Self(1 << 3);
    pub(crate) const CHARTS: Self = Self(1 << 4);
    pub(crate) const SHEET_LRU: Self = Self(1 << 5);
    pub(crate) const ALL: Self = Self(
        Self::CF.0
            | Self::DV.0
            | Self::MERGES.0
            | Self::LAYOUT.0
            | Self::CHARTS.0
            | Self::SHEET_LRU.0,
    );

    #[inline]
    pub(crate) const fn is_empty(self) -> bool {
        self.0 == 0
    }

    #[inline]
    pub(crate) const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    /// 粘贴路径按实际携带的元数据组合最小失效位集（不误伤 `sheet_lru`、`charts`、`cell_galleys`）。
    #[inline]
    pub(crate) const fn for_paste(carry_cf: bool, carry_dv: bool, has_merge: bool) -> Self {
        let mut bits = 0u8;
        if carry_cf {
            bits |= Self::CF.0;
        }
        if carry_dv {
            bits |= Self::DV.0;
        }
        if has_merge {
            bits |= Self::MERGES.0;
        }
        Self(bits)
    }
}

impl std::ops::BitOr for RenderCacheInvalidation {
    type Output = Self;
    #[inline]
    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

impl std::ops::BitOrAssign for RenderCacheInvalidation {
    #[inline]
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

impl From<bool> for RenderCacheInvalidation {
    #[inline]
    fn from(v: bool) -> Self {
        if v { Self::ALL } else { Self::NONE }
    }
}
pub(crate) type CfViewportCache = (
    (
        usize,
        u64,
        u64,
        u32,
        Option<u32>,
        u32,
        Option<u32>,
        u32,
        u32,
        (u64, Option<u32>),
        (u64, Option<u32>),
    ),
    Arc<HashMap<(u32, u32), cf::Overlay>>,
    HashSet<(u32, u32)>,
);

/// 缓存未乘 `zoom`（`z = 1.0`）但已合入隐藏行列的基础坐标轴：
/// - 隐藏行列直接通过区间段表 `Axis::hide_hidden` 在 `O(spans + intervals)` 内归并，零 `Vec<u32>` 展开；
/// - 连续滚轮缩放仅对已有 `Axis` 段表做 `O(spans)` 线性缩放；
/// - 拖拽单行行高（`hidden_rows` 版本未变）且该行非隐藏时，直接在缓存轴上增量更新该行。
pub(crate) struct BaseAxesCache {
    pub doc_uid: u64,
    pub sheet_id: u64,
    pub cols_rev: u64,
    pub rows_rev: u64,
    pub hidden_cols_rev: u64,
    pub hidden_rows_rev: (u64, u64),
    pub base_cols: Arc<sheetcore::layout::Axis>,
    pub base_rows: Arc<sheetcore::layout::Axis>,
    /// Cached scaled axes `(scale_key, cols, rows)` derived from `(base_cols, base_rows)` so
    /// switching tabs or sheets back to a zoomed/density-scaled sheet reuses the exact scaled `Arc<Axis>`
    /// (preserving `cols.revision()` / `rows.revision()` for Tier-2 viewport cache hits).
    pub scaled: Option<(u64, Arc<sheetcore::layout::Axis>, Arc<sheetcore::layout::Axis>)>,
}

#[derive(Clone, PartialEq)]
pub(crate) struct FormulaBarKey {
    pub sheet_id: u64,
    pub row: u32,
    pub col: u32,
    pub doc_gen: u64,
    pub wb_epoch: u64,
    pub cells: CellVersion,
    pub style_rev: u64,
    pub protected: bool,
}

pub(crate) const PRINT_PREVIEW_PAGE_OPS_CAP: usize = 64;

pub(crate) type PrintPreviewCacheKey = (
    u64,
    u64,
    CellVersion,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    (PageSetup, Vec<sheetcore::print::PrintRect>),
    Option<std::path::PathBuf>,
);

pub(crate) struct PrintPreviewCache {
    pub key: PrintPreviewCacheKey,
    pub layout: Arc<sheetcore::print::Layout>,
    /// 跨页/跨帧复用的工作表打印渲染预计算缓存（共享 `CfStats`/`MergeIndex`/`spark_anchors`/`RuleFormulas`）。
    pub renderer: sheetcore::print::SheetRenderCache,
    /// 按访问时钟做 LRU 淘汰的单页显示列表缓存，避免 65 页整表清空抖动。
    pub page_ops: HashMap<usize, (u64, Arc<sheetcore::print::Out>)>,
    pub access_clock: u64,
}

const BASE_AXES_LRU_CAP: usize = 16;
const FONT_SCAN_LRU_CAP: usize = 32;

pub(super) struct PageBreaks {
    source: Option<(u64, Option<(u32, u32, u32, u32)>, [u64; 5], PageSetup)>,
    lines: Arc<BreakLines>,
    /// Bounded cross-tab LRU of scanned `(doc_uid, styles_len)` pairs so switching back to an
    /// already-scanned tab skips re-iterating `wb.styles.font_names()` while still rescanning
    /// immediately whenever `styles.len()` grows or caches are explicitly invalidated.
    pub(crate) font_scan_lru: Vec<(u64, usize)>,
    /// 连续 `Ctrl+滚轮` 缩放防抖截止时刻：滚动中字号光栅化按 5% 档位量化，停顿 90ms 后精确定位，防止撑爆字形图集。
    pub(crate) wheel_zoom_until: Option<std::time::Instant>,
    /// 未缩放基础坐标轴缓存（供 `&self` 的 `view_axes()` 内部可变复用）。
    pub(crate) base_axes: std::cell::RefCell<Option<BaseAxesCache>>,
    /// 跨工作簿标签/工作表保留的未缩放基础坐标轴 LRU（按 `sheet_id` + 轴/隐藏修订号严格校验）。
    pub(crate) base_axes_lru: std::cell::RefCell<Vec<BaseAxesCache>>,
    /// 空闲态公式栏文本缓存（消除空闲/悬停帧重复 `display_formula` 与 `Value::display` 分配）。
    pub(crate) formula_bar: Option<(FormulaBarKey, Arc<str>)>,
    /// 打印预览分页与当前页绘制指令缓存（按表修订号与页面设置失效，避免每帧重算 `paginate` / `page_ops`）。
    pub(crate) print_preview: Option<Box<PrintPreviewCache>>,
    #[cfg(test)]
    pub(crate) print_preview_renderer_builds: u64,
    /// 并排比较副窗格持久复用的 `Rules`（防止每帧 `std::mem::take` 重建与销毁副窗格缓存和后台统计线程）。
    pub(crate) compare_cf_inputs: Option<Box<Rules>>,
    /// 并排比较副窗格持久复用的条件格式统计与视口缓存（消除每帧重置 `cf_stats_gen = u64::MAX`）。
    pub(crate) compare_cf_stats: cf::CfStats,
    pub(crate) compare_cf_gen: u64,
    pub(crate) compare_cf_cache: Option<CfViewportCache>,
}

type BreakLines = (Vec<sheetcore::page::PageBreak>, Vec<sheetcore::page::PageBreak>);

impl Default for PageBreaks {
    fn default() -> Self {
        Self {
            source: None,
            lines: Arc::new((Vec::new(), Vec::new())),
            font_scan_lru: Vec::new(),
            wheel_zoom_until: None,
            base_axes: std::cell::RefCell::new(None),
            base_axes_lru: std::cell::RefCell::new(Vec::new()),
            formula_bar: None,
            print_preview: None,
            #[cfg(test)]
            print_preview_renderer_builds: 0,
            compare_cf_inputs: None,
            compare_cf_stats: cf::CfStats::default(),
            compare_cf_gen: u64::MAX,
            compare_cf_cache: None,
        }
    }
}

impl PageBreaks {
    pub(crate) fn invalidate_layout_and_pivot_caches(&mut self) {
        self.source = None;
        self.lines = Arc::new((Vec::new(), Vec::new()));
        self.font_scan_lru.clear();
        *self.base_axes.borrow_mut() = None;
        self.base_axes_lru.borrow_mut().clear();
        self.print_preview = None;
        self.formula_bar = None;
    }

    #[inline]
    pub(crate) fn has_font_scan(&self, doc_uid: u64, styles_len: usize) -> bool {
        self.font_scan_lru.contains(&(doc_uid, styles_len))
    }

    pub(crate) fn record_font_scan(&mut self, doc_uid: u64, styles_len: usize) {
        if let Some(pos) = self
            .font_scan_lru
            .iter()
            .position(|(uid, _)| *uid == doc_uid)
        {
            self.font_scan_lru.remove(pos);
        }
        self.font_scan_lru.push((doc_uid, styles_len));
        while self.font_scan_lru.len() > FONT_SCAN_LRU_CAP {
            self.font_scan_lru.remove(0);
        }
    }

    /// On document/tab switch, stash the active `BaseAxesCache` into the bounded cross-tab LRU
    /// (every entry is strictly keyed by globally unique `sheet_id` + axis/hidden revisions)
    /// while resetting active single-doc layout caches.
    pub(crate) fn on_doc_switch(&mut self) {
        self.source = None;
        self.lines = Arc::new((Vec::new(), Vec::new()));
        if let Some(prev) = self.base_axes.borrow_mut().take() {
            let mut lru = self.base_axes_lru.borrow_mut();
            if let Some(pos) = lru.iter().position(|b| b.sheet_id == prev.sheet_id) {
                lru.remove(pos);
            }
            lru.push(prev);
            while lru.len() > BASE_AXES_LRU_CAP {
                lru.remove(0);
            }
        }
        self.print_preview = None;
        self.formula_bar = None;
        self.reset_compare_cache();
    }

    pub(crate) fn stash_and_take_base_axes(&self, sheet_id: u64) -> Option<BaseAxesCache> {
        let mut active = self.base_axes.borrow_mut();
        if active.as_ref().is_some_and(|b| b.sheet_id == sheet_id) {
            return active.take();
        }
        let mut lru = self.base_axes_lru.borrow_mut();
        if let Some(prev) = active.take() {
            if let Some(pos) = lru.iter().position(|b| b.sheet_id == prev.sheet_id) {
                lru.remove(pos);
            }
            lru.push(prev);
            while lru.len() > BASE_AXES_LRU_CAP {
                lru.remove(0);
            }
        }
        lru.iter()
            .position(|b| b.sheet_id == sheet_id)
            .map(|pos| lru.remove(pos))
    }

    pub(crate) fn forget_document(&mut self, doc_uid: u64) {
        self.font_scan_lru.retain(|(uid, _)| *uid != doc_uid);
        if self
            .base_axes
            .get_mut()
            .as_ref()
            .is_some_and(|entry| entry.doc_uid == doc_uid)
        {
            *self.base_axes.get_mut() = None;
        }
        self.base_axes_lru
            .get_mut()
            .retain(|entry| entry.doc_uid != doc_uid);
        if let Some(cmp_inputs) = self.compare_cf_inputs.as_mut() {
            cmp_inputs.forget_document(doc_uid);
        }
    }

    pub(crate) fn reset_compare_cache(&mut self) {
        if let Some(mut inputs) = self.compare_cf_inputs.take() {
            inputs.cancel_cf_worker_in_flight();
            crate::recalc_sched::dispose_large_value(inputs);
        }
        let old_stats = std::mem::take(&mut self.compare_cf_stats);
        if old_stats.is_heavy() {
            crate::recalc_sched::dispose_large_value(old_stats);
        }
        self.compare_cf_gen = u64::MAX;
        if let Some(old_cache) = self.compare_cf_cache.take()
            && (old_cache.1.len() > 256 || old_cache.2.len() > 256)
        {
            crate::recalc_sched::dispose_large_value(old_cache);
        }
    }
    pub fn get(&mut self, sheet: &Sheet) -> Arc<BreakLines> {
        // Large explicit print areas are clamped to used bounds by page_breaks.
        let area = sheet.used_bounds();
        let axes = [
            sheet.rows.revision(),
            sheet.cols.revision(),
            sheet.hidden_rows.revision(),
            sheet.hidden_rows_user.revision(),
            sheet.hidden_cols.revision(),
        ];
        if self.source.as_ref().is_none_or(|(id, old_area, old_axes, setup)| {
            *id != sheet.identity || *old_area != area || *old_axes != axes || setup != &sheet.page
        }) {
            self.lines = Arc::new(sheetcore::page::page_break_records(sheet));
            self.source = Some((sheet.identity, area, axes, sheet.page.clone()));
        }
        self.lines.clone()
    }

    /// 计算当前帧用于字体光栅化的有效缩放比 `(raster_zoom, is_debouncing)`。
    pub(crate) fn effective_font_zoom(&mut self, zoom: f32) -> (f32, bool) {
        let z = zoom.clamp(0.1, 4.0);
        if let Some(until) = self.wheel_zoom_until {
            if std::time::Instant::now() < until {
                let quantized = ((z * 20.0).round() / 20.0).clamp(0.1, 4.0);
                return (quantized, (quantized - z).abs() > 0.0005);
            }
            self.wheel_zoom_until = None;
        }
        (z, false)
    }
}

// ===== 合并单元格 O(1) 版本门控 + O(log M) 区间查询与缓存最大合并行 =====

type MergeKey = (u64, u64);

#[derive(Default)]
pub(crate) struct MergeCache {
    key: Option<MergeKey>,
    pub index: MergeIndex,
    sorted_by_top: Vec<MergeRect>,
    prefix_max_bottom: Vec<u32>,
    max_row: u32,
    max_col: u32,
}

impl MergeCache {
    pub fn ensure(&mut self, sheet: &Sheet, _doc_gen: u64, _wb_epoch: u64) {
        let merges = &sheet.merges;
        let k: MergeKey = (sheet.identity, sheet.merges_revision());
        if self.key == Some(k) {
            return;
        }
        self.index.refresh_merges(merges);
        self.sorted_by_top.clear();
        self.sorted_by_top.extend_from_slice(merges);
        self.sorted_by_top.sort_unstable_by_key(|m| m.0);
        self.prefix_max_bottom.clear();
        self.prefix_max_bottom.reserve(self.sorted_by_top.len());
        let mut max_r = 0u32;
        let mut max_c = 0u32;
        for &(_, _, r2, c2) in &self.sorted_by_top {
            max_r = max_r.max(r2);
            max_c = max_c.max(c2);
            self.prefix_max_bottom.push(max_r);
        }
        self.max_row = max_r;
        self.max_col = max_c;
        self.key = Some(k);
    }

    #[inline]
    pub fn matches(&self, sheet: &Sheet) -> bool {
        self.key == Some((sheet.identity, sheet.merges_revision()))
    }

    #[inline]
    pub fn at(&self, r: u32, c: u32) -> Option<MergeRect> {
        if self.sorted_by_top.is_empty() {
            return None;
        }
        self.index.at(r, c)
    }

    #[inline]
    pub fn max_row(&self) -> u32 {
        self.max_row
    }

    #[inline]
    pub fn max_col(&self) -> u32 {
        self.max_col
    }

    /// 分页桶判定矩形是否与任一合并块相交（`O(pages_hit · log M_page + |tall|)`），
    /// 供行跨度极大的探测（如整列合并的溢出判定）避免按 `sorted_by_top` 线性扫描。
    #[inline]
    pub fn any_overlap_paged(&self, r1: u32, c1: u32, r2: u32, c2: u32) -> bool {
        if self.sorted_by_top.is_empty() {
            return false;
        }
        self.index.any_overlapping_rect(r1, c1, r2, c2)
    }

    /// O(log M + k) 判定矩形 `[r1..=r2, c1..=c2]` 是否与任一合并块相交。
    pub fn has_overlap(&self, r1: u32, c1: u32, r2: u32, c2: u32) -> bool {
        if self.sorted_by_top.is_empty() {
            return false;
        }
        let start = self.prefix_max_bottom.partition_point(|&end| end < r1);
        let end = self.sorted_by_top.partition_point(|m| m.0 <= r2);
        for &(mr1, mc1, mr2, mc2) in &self.sorted_by_top[start..end] {
            if mr1 <= r2 && mr2 >= r1 && mc1 <= c2 && mc2 >= c1 {
                return true;
            }
        }
        false
    }

    /// 计算矩形选区的合并单元格最小闭包（整行/整列选区按 Excel/WPS 语义保持不外扩）。
    pub fn expand_rect_closure(&self, rect: MergeRect) -> MergeRect {
        if self.sorted_by_top.is_empty()
            || (rect.0 == 0 && rect.2 == sheetcore::sync::MAX_ROWS - 1)
            || (rect.1 == 0 && rect.3 == sheetcore::sync::MAX_COLS - 1)
        {
            return rect;
        }
        self.expand_candidates(rect, || {})
    }

    // 两个游标只向外移动，每个候选只从行索引取一次。未相交的块按挡住它的
    // 边界排队，只有边界越过它时才再处理。每块最多等一次行、一次列。
    fn expand_candidates(&self, rect: MergeRect, mut visit: impl FnMut()) -> MergeRect {
        use std::cmp::Reverse;
        use std::collections::BinaryHeap;

        let (mut top, mut left, mut bottom, mut right) = rect;
        let mut lo = self.prefix_max_bottom.partition_point(|&end| end < top);
        let mut hi = lo;
        let mut above = BinaryHeap::<(u32, usize)>::new();
        let mut before = BinaryHeap::<(u32, usize)>::new();
        let mut after = BinaryHeap::<(Reverse<u32>, usize)>::new();
        loop {
            let i = if hi < self.sorted_by_top.len() && self.sorted_by_top[hi].0 <= bottom {
                hi += 1;
                hi - 1
            } else if lo > 0 && self.prefix_max_bottom[lo - 1] >= top {
                lo -= 1;
                lo
            } else if above.peek().is_some_and(|&(end, _)| end >= top) {
                above.pop().unwrap().1
            } else if before.peek().is_some_and(|&(end, _)| end >= left) {
                before.pop().unwrap().1
            } else if after.peek().is_some_and(|&(Reverse(start), _)| start <= right) {
                after.pop().unwrap().1
            } else {
                break;
            };
            visit();
            let (r1, c1, r2, c2) = self.sorted_by_top[i];
            if r2 < top {
                // 前缀最大值可能来自更早的一块纵向长合并。
                above.push((r2, i));
            } else if c2 < left {
                before.push((c2, i));
            } else if c1 > right {
                after.push((Reverse(c1), i));
            } else {
                top = top.min(r1);
                left = left.min(c1);
                bottom = bottom.max(r2);
                right = right.max(c2);
            }
        }
        (top, left, bottom, right)
    }

    /// 用行区间二分替代全表 `sheet.merges.iter().filter(...)` 线性扫描，提取当前视口可见合并块。
    pub fn collect_visible(
        &self,
        body_rows: &[u32],
        frozen_rows: &[u32],
        body_cols: &[u32],
        frozen_cols: &[u32],
        out: &mut Vec<MergeRect>,
    ) {
        out.clear();
        if self.sorted_by_top.is_empty() {
            return;
        }
        let intersects = |indices: &[u32], start: u32, end: u32| {
            indices
                .get(indices.partition_point(|&i| i < start))
                .is_some_and(|&i| i <= end)
        };
        let mut bands: [(u32, u32); 2] = [(u32::MAX, 0); 2];
        let mut n_bands = 0usize;
        if let (Some(&f), Some(&l)) = (frozen_rows.first(), frozen_rows.last()) {
            bands[n_bands] = (f, l);
            n_bands += 1;
        }
        if let (Some(&f), Some(&l)) = (body_rows.first(), body_rows.last()) {
            bands[n_bands] = (f, l);
            n_bands += 1;
        }
        if n_bands == 2 {
            if bands[1].0 < bands[0].0 {
                bands.swap(0, 1);
            }
            if bands[1].0 <= bands[0].1.saturating_add(1) {
                bands[0].1 = bands[0].1.max(bands[1].1);
                n_bands = 1;
            }
        }
        let mut visited_end = 0usize;
        for &(r_min, r_max) in &bands[..n_bands] {
            let start = self
                .prefix_max_bottom
                .partition_point(|&end| end < r_min)
                .max(visited_end);
            let end = self.sorted_by_top.partition_point(|m| m.0 <= r_max);
            for idx in start..end {
                let m @ (r1, c1, r2, c2) = self.sorted_by_top[idx];
                if (intersects(body_rows, r1, r2) || intersects(frozen_rows, r1, r2))
                    && (intersects(body_cols, c1, c2) || intersects(frozen_cols, c1, c2))
                {
                    out.push(m);
                }
            }
            visited_end = visited_end.max(end);
        }
    }
}

// ===== 迷你图数据点缓存（按 `(sheet_id, doc_gen, wb_epoch, cell_version)` 失效） =====

#[derive(Clone, Copy, PartialEq, Eq)]
struct SparkShapeKey {
    rect_bits: [u32; 4],
    ppp_bits: u32,
    theme_tag: u8,
    grid_bg: [u8; 4],
    accent: [u8; 4],
    default_text: [u8; 4],
    kind: sheetcore::sparkline::SparkKind,
    color: [u8; 3],
    flags: u8,
}

impl SparkShapeKey {
    #[inline]
    fn new(
        rect: Rect,
        ppp: f32,
        sp: &sheetcore::sparkline::Sparkline,
        grid_pal: crate::theme::ThemePalette,
    ) -> Self {
        let flags = u8::from(sp.markers)
            | (u8::from(sp.high) << 1)
            | (u8::from(sp.low) << 2)
            | (u8::from(sp.first) << 3)
            | (u8::from(sp.last) << 4)
            | (u8::from(sp.negative) << 5)
            | (u8::from(sp.axis) << 6);
        Self {
            rect_bits: [
                rect.min.x.to_bits(),
                rect.min.y.to_bits(),
                rect.max.x.to_bits(),
                rect.max.y.to_bits(),
            ],
            ppp_bits: ppp.to_bits(),
            theme_tag: (grid_pal.theme as u8) | (u8::from(grid_pal.is_dark_canvas()) << 7),
            grid_bg: grid_pal.grid_bg.to_array(),
            accent: grid_pal.accent.to_array(),
            default_text: grid_pal.default_cell_text.to_array(),
            kind: sp.kind,
            color: sp.color,
            flags,
        }
    }
}

struct SparkCacheEntry {
    src_sheet_hint: Option<usize>,
    src_ver: Option<(u64, CellVersion)>,
    rect: (u32, u32, u32, u32),
    empty: sheetcore::sparkline::EmptyAs,
    series: Arc<crate::spark_view::CachedSparkSeries>,
    shapes: Option<(SparkShapeKey, Arc<[Shape]>)>,
}

#[derive(Default)]
pub(crate) struct SparkCache {
    sheet_id: Option<u64>,
    values: HashMap<(u32, u32), SparkCacheEntry>,
    #[cfg(test)]
    pub(crate) series_builds: u64,
    #[cfg(test)]
    pub(crate) shape_builds: u64,
}

impl SparkCache {
    #[inline]
    fn resolve_source<'a>(
        wb: &'a Workbook,
        sheet_idx: usize,
        sp: &sheetcore::sparkline::Sparkline,
        hint: Option<usize>,
    ) -> (Option<usize>, Option<&'a Sheet>, Option<(u64, CellVersion)>) {
        match sp.source_sheet.as_deref() {
            Some(name) => {
                if let Some(hi) = hint
                    && let Some(s) = wb.sheets.get(hi)
                    && s.name.eq_ignore_ascii_case(name)
                {
                    return (Some(hi), Some(s), Some((s.identity, s.cell_version().clone())));
                }
                if let Some((idx, s)) = wb
                    .sheets
                    .iter()
                    .enumerate()
                    .find(|(_, s)| s.name.eq_ignore_ascii_case(name))
                {
                    (Some(idx), Some(s), Some((s.identity, s.cell_version().clone())))
                } else {
                    (None, None, None)
                }
            }
            None => {
                let s = wb.sheet(sheet_idx);
                (Some(sheet_idx), Some(s), Some((s.identity, s.cell_version().clone())))
            }
        }
    }

    fn ensure_entry(
        &mut self,
        wb: &Workbook,
        sheet_idx: usize,
        sp: &sheetcore::sparkline::Sparkline,
    ) -> &mut SparkCacheEntry {
        let sh = wb.sheet(sheet_idx);
        if self.sheet_id != Some(sh.identity) {
            self.values.clear();
            self.sheet_id = Some(sh.identity);
        }
        let key = (sp.r, sp.c);
        let hint = self.values.get(&key).and_then(|e| e.src_sheet_hint);
        let (resolved_idx, src_sheet, src_ver) = Self::resolve_source(wb, sheet_idx, sp, hint);
        let hit = self.values.get(&key).is_some_and(|e| {
            e.src_ver == src_ver && e.rect == sp.rect && e.empty == sp.empty
        });
        if hit {
            let entry = self.values.get_mut(&key).unwrap();
            entry.src_sheet_hint = resolved_idx;
            return entry;
        }
        let raw: Arc<[Option<f64>]> = src_sheet
            .map(|s| crate::spark_view::values_from_sheet(s, sp.rect))
            .unwrap_or_default()
            .into();
        let series = Arc::new(crate::spark_view::build_series(raw, sp.empty));
        #[cfg(test)]
        {
            self.series_builds = self.series_builds.wrapping_add(1);
        }
        if self.values.len() > 4096 {
            self.values.clear();
        }
        self.values.insert(
            key,
            SparkCacheEntry {
                src_sheet_hint: resolved_idx,
                src_ver,
                rect: sp.rect,
                empty: sp.empty,
                series,
                shapes: None,
            },
        );
        self.values.get_mut(&key).unwrap()
    }

    pub fn get_or_load(
        &mut self,
        wb: &Workbook,
        sheet_idx: usize,
        _doc_gen: u64,
        _wb_epoch: u64,
        sp: &sheetcore::sparkline::Sparkline,
    ) -> Arc<[Option<f64>]> {
        self.ensure_entry(wb, sheet_idx, sp).series.raw.clone()
    }

    /// 返回按数据源 `CellVersion`（含跨表）+ 单元格矩形 + 样式/主题门控的缓存迷你图图元，
    /// 静止/悬停/光标闪烁帧直接 O(1) `Arc::clone`，滚动帧复用预处理点列零双 `Vec` 分配。
    pub fn get_or_build_shapes(
        &mut self,
        wb: &Workbook,
        sheet_idx: usize,
        sp: &sheetcore::sparkline::Sparkline,
        rect: Rect,
        ppp: f32,
        grid_pal: crate::theme::ThemePalette,
    ) -> Arc<[Shape]> {
        let shape_key = SparkShapeKey::new(rect, ppp, sp, grid_pal);
        let mut rebuilt = false;
        let result = {
            let entry = self.ensure_entry(wb, sheet_idx, sp);
            if let Some((cached_key, cached_shapes)) = &entry.shapes
                && *cached_key == shape_key
            {
                cached_shapes.clone()
            } else {
                let built: Arc<[Shape]> = crate::spark_view::build_shapes_from_series(
                    rect,
                    ppp,
                    sp,
                    &entry.series,
                    grid_pal,
                )
                .into();
                entry.shapes = Some((shape_key, built.clone()));
                rebuilt = true;
                built
            }
        };
        #[cfg(test)]
        if rebuilt {
            self.shape_builds = self.shape_builds.wrapping_add(1);
        }
        #[cfg(not(test))]
        let _ = rebuilt;
        result
    }
}

// ===== 保留式单元格排版与视口网格缓存（Tier 1: 单元级 Galley/格式；Tier 2: 整视口 Mesh/Shapes） =====

/// Galley 中的字形纹理坐标只对排版当帧的图集有效。DPI 变化、字体安装和
/// 图集装满都会使 egui 在新帧创建另一个图集，即使字体名称和工作表内容相同。
#[derive(Clone, Default)]
pub(crate) struct FontAtlasId(std::sync::Weak<egui::epaint::mutex::Mutex<egui::epaint::TextureAtlas>>);

impl FontAtlasId {
    pub fn current(ctx: &egui::Context) -> Self {
        ctx.fonts(|fonts| Self(Arc::downgrade(&fonts.texture_atlas())))
    }
}

impl PartialEq for FontAtlasId {
    fn eq(&self, other: &Self) -> bool {
        self.0.ptr_eq(&other.0)
    }
}

#[derive(Clone, PartialEq)]
pub(crate) struct CellCacheEpoch {
    pub sheet_id: u64,
    pub doc_uid: u64,
    pub coord_epoch: u64,
    pub doc_gen: u64,
    pub cells: CellVersion,
    pub style_rev: u64,
    pub styles_len: usize,
    pub cf_gen: u64,
    pub cols_rev: u64,
    pub rows_rev: u64,
    pub hidden_cols_rev: u64,
    pub font_zoom_bits: u32,
    pub layout_zoom_bits: u32,
    pub paint_scale_bits: u32,
    pub show_formulas: bool,
    pub protected: bool,
    pub date_system: sheetcore::model::DateSystem,
    pub text_spill: bool,
    pub fonts_gen: u64,
    pub font_atlas: FontAtlasId,
    pub tables_fp: u64,
    pub pivots_fp: u64,
    pub sparklines_len: usize,
    pub theme: u8,
    pub tabular_nums: bool,
    pub filter_fp: Option<((u32, u32, u32, u32), u64)>,
}

impl CellCacheEpoch {
    /// 结构/布局/缩放等全局前提是否一致（允许 `doc_gen` / `cells` / `style_rev` / `cf_gen` /
    /// `rows_rev` 变化走逐格增量校验：未受影响的单元格直接保留已有 `PreparedCell` 与 `Arc<Galley>`，
    /// 被调整行高的行及其跨越的合并块因 `(width_bits, height_bits)` 失配自动重建）。
    #[inline]
    pub fn same_layout(&self, other: &Self) -> bool {
        self.sheet_id == other.sheet_id
            && self.doc_uid == other.doc_uid
            && self.coord_epoch == other.coord_epoch
            && self.cols_rev == other.cols_rev
            && self.hidden_cols_rev == other.hidden_cols_rev
            && self.font_zoom_bits == other.font_zoom_bits
            && self.layout_zoom_bits == other.layout_zoom_bits
            && self.paint_scale_bits == other.paint_scale_bits
            && self.show_formulas == other.show_formulas
            && self.protected == other.protected
            && self.date_system == other.date_system
            && self.text_spill == other.text_spill
            && self.fonts_gen == other.fonts_gen
            && self.font_atlas == other.font_atlas
            && self.tables_fp == other.tables_fp
            && self.pivots_fp == other.pivots_fp
            && self.sparklines_len == other.sparklines_len
            && self.theme == other.theme
            && self.tabular_nums == other.tabular_nums
            && self.filter_fp == other.filter_fp
    }
}

#[inline]
pub(crate) fn cf_overlay_eq(a: &cf::Overlay, b: &cf::Overlay) -> bool {
    a.fill == b.fill
        && a.color == b.color
        && a.bold == b.bold
        && a.italic == b.italic
        && match (&a.font, &b.font) {
            (None, None) => true,
            (Some(x), Some(y)) => Arc::ptr_eq(x, y) || x == y,
            _ => false,
        }
        && match (a.bar, b.bar) {
            (None, None) => true,
            (Some((fa, ca)), Some((fb, cb))) => fa.to_bits() == fb.to_bits() && ca == cb,
            _ => false,
        }
        && a.bar_ext == b.bar_ext
        && a.icon == b.icon
        && a.border == b.border
}

#[inline]
pub(crate) fn cf_overlay_opt_eq(a: Option<&cf::Overlay>, b: Option<&cf::Overlay>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => cf_overlay_eq(x, y),
        _ => false,
    }
}

/// 同时校验公式和结果。借用存储视图，避免逐格克隆文本或为共享公式创建临时 Cell。
#[inline]
pub(crate) fn cell_snapshot_matches(
    snapshot: Option<&sheetcore::Cell>,
    live: Option<CellView<'_>>,
) -> bool {
    match (snapshot, live) {
        (None, None) => true,
        (Some(cell), Some(view)) => view.same_cell(&CellView::Cell(cell)),
        _ => false,
    }
}

#[inline]
pub(crate) fn rich_runs_fingerprint(
    runs: Option<&[sheetcore::richtext::RichRun]>,
) -> Option<u64> {
    let runs = runs?;
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    runs.len().hash(&mut h);
    for run in runs {
        run.text.hash(&mut h);
        run.bold.hash(&mut h);
        run.italic.hash(&mut h);
        run.underline.hash(&mut h);
        run.strikethrough.hash(&mut h);
        run.vert_align.hash(&mut h);
        run.color.hash(&mut h);
        run.size.map(f32::to_bits).hash(&mut h);
        run.font.hash(&mut h);
    }
    Some(h.finish())
}

#[derive(Clone)]
pub(crate) enum PreparedText {
    Empty,
    Single {
        galley: Arc<egui::Galley>,
        offset: Vec2,
        color: Color32,
        fits: bool,
        spill_lr: (f32, f32),
        halign: u8,
        span_extra_w: f32,
        underline: u8, // 0=none, 1=single, 2=double
        strikethrough: bool,
        link_underline: Option<(f32, f32, f32)>, // (dx0_from_rect_min, dy_from_rect_min, width)
        rotation: i16,
    },
    Multiline {
        galley: Arc<egui::Galley>,
        offset: Vec2,
        color: Color32,
        fits: bool,
        underline: u8,
        strikethrough: bool,
    },
    Rich {
        galley: Arc<egui::Galley>,
        offset: Vec2,
        color: Color32,
        fits: bool,
        spill_lr: (f32, f32),
        underline: u8,
        strikethrough: bool,
        multiline: bool,
    },
    Accounting {
        left: Option<Arc<egui::Galley>>,
        fill: Option<(f32, Arc<egui::Galley>)>,
        right: Option<Arc<egui::Galley>>,
        left_x: f32,
        right_x: f32,
        y: f32,
        color: Color32,
        fits: bool,
        underline: u8,
        strikethrough: bool,
    },
    Vertical {
        chars: Arc<[(f32, f32, Arc<egui::Galley>)]>,
        color: Color32,
        spill_lr: (f32, f32),
    },
    Distributed {
        chars: Arc<[(f32, f32, Arc<egui::Galley>)]>,
        color: Color32,
        spill_lr: (f32, f32),
        underline: u8,
        strikethrough: bool,
        text_x0: f32,
        text_y0: f32,
        text_w: f32,
        text_h: f32,
    },
    /// Option colored capsule pills for list DataValidation cells with `pill_style = true`.
    Pills(Arc<[crate::option_pills::PreparedPill]>),
}

#[derive(Clone)]
pub(crate) struct PreparedCell {
    pub width_bits: u32,
    pub height_bits: u32,
    pub verified_rev: u64,
    pub style_id: u16,
    pub cf_overlay: Option<cf::Overlay>,
    pub cell_snap: Option<sheetcore::Cell>,
    pub has_link: bool,
    pub has_rich: bool,
    pub depends_on_row_neighbors: bool,
    pub bg_fill: Option<Color32>,
    pub pattern: Option<sheetcore::style_ext::FillPattern>,
    pub cf_bar: Option<cf::BarOverlay>,
    pub diagonal: Option<(u8, Color32, bool, bool)>,
    pub borders: [Border; 4],
    pub cf_icon: Option<cf::IconMark>,
    pub accounting_line: Option<(Color32, bool)>,
    pub spark_idx: Option<usize>,
    pub has_cell_image: bool,
    pub text: PreparedText,
}

#[derive(Clone, PartialEq)]
pub(crate) struct ViewportCacheKey {
    pub cell_epoch: CellCacheEpoch,
    pub pixels_per_point_bits: u32,
    pub scroll_x_bits: u32,
    pub scroll_y_bits: u32,
    pub is_split: bool,
    pub split_scroll_x_bits: u32,
    pub split_scroll_y_bits: u32,
    pub origin_x_bits: u32,
    pub origin_y_bits: u32,
    pub avail_x_bits: u32,
    pub avail_y_bits: u32,
    pub head_w_bits: u32,
    pub hh_bits: u32,
    pub fx: u32,
    pub fy: u32,
    pub page_mode: bool,
    pub view_mode: u8,
    pub show_gridlines: bool,
    pub ec_background: bool,
    pub ec_color: [u8; 3],
    pub error_marks_fp: (usize, u64),
    pub locks_fp: (Option<u64>, usize, u64),
    pub notes_len: usize,
    pub filter_fp: Option<((u32, u32, u32, u32), u64)>,
    pub page_geo_fp: Option<(usize, usize, [u32; 7], usize, usize)>,
}

#[derive(Default, Clone)]
pub(crate) struct RetainedViewport {
    pub key: Option<ViewportCacheKey>,
    pub body_batches: Vec<(Rect, Vec<Shape>)>,
    pub frozen_batches: Vec<(Rect, Vec<Shape>)>,
    pub extra_sparks: Vec<(Rect, Rect, usize)>,
    pub extra_icons: Vec<(Rect, Rect, cf::IconMark)>,
    /// Cached visible in-cell `IMAGE`/`DISPIMG` resolutions for the current viewport so
    /// Tier-2 `viewport_hit` frames do zero grid scans and zero `cell_images::resolve` calls.
    pub cell_images: Vec<(sheetcore::cell_images::ImageSpec, Rect, Option<[u8; 3]>)>,
    /// Coordinates of visible anchor cells whose formula passed `may_show_image`,
    /// collected during `record_quadrant_cell` so `canvas.rs` never scans 800 cells per scroll frame.
    pub cell_image_candidates: Vec<(u32, u32)>,
}

/// 录制象限绘制输出：
/// - 象限主裁剪区（`primary`）全量合批为单个 `(quad_clip, Vec<Shape>)`，不会因中间出现少数溢出裁剪单元格而碎裂成上百个 Scissor 批次；
/// - 仅真正超出单格/溢出宽度的少量文本落入 `batches` 独立裁剪；顶层筛选漏斗等覆盖物落入 `overlays` 保持在文本之上。
#[derive(Default)]
pub(crate) struct BatchRecorder {
    pub primary: Option<(Rect, Vec<Shape>)>,
    pub batches: Vec<(Rect, Vec<Shape>)>,
    pub overlays: Vec<(Rect, Vec<Shape>)>,
}

impl BatchRecorder {
    #[inline]
    pub fn push(&mut self, clip: Rect, shape: Shape) {
        if clip.width() <= 0.0 || clip.height() <= 0.0 {
            return;
        }
        if let Some((last_clip, list)) = self.batches.last_mut() {
            if *last_clip == clip {
                list.push(shape);
                return;
            }
        }
        self.batches.push((clip, vec![shape]));
    }

    #[inline]
    pub fn push_drained(&mut self, clip: Rect, shapes: &mut Vec<Shape>) {
        if clip.width() <= 0.0 || clip.height() <= 0.0 || shapes.is_empty() {
            shapes.clear();
            return;
        }
        if let Some((last_clip, list)) = self.batches.last_mut() {
            if *last_clip == clip {
                list.extend(shapes.drain(..));
                return;
            }
        }
        let mut moved = Vec::with_capacity(shapes.len());
        moved.extend(shapes.drain(..));
        self.batches.push((clip, moved));
    }

    #[inline]
    pub fn push_vec(&mut self, clip: Rect, mut shapes: Vec<Shape>) {
        if clip.width() <= 0.0 || clip.height() <= 0.0 || shapes.is_empty() {
            return;
        }
        if let Some((last_clip, list)) = self.batches.last_mut() {
            if *last_clip == clip {
                list.append(&mut shapes);
                return;
            }
        }
        self.batches.push((clip, shapes));
    }

    /// 录制象限内单元格文本/装饰图元：凡裁剪矩形等于 `quad_clip` 的图元全部归入同一 `primary` 合批桶，
    /// 彻底消除穿插溢出格导致的 DX12 Scissor DrawCall 乒乓切换。
    #[inline]
    pub fn push_quadrant(&mut self, quad_clip: Rect, clip: Rect, shape: Shape) {
        if clip.width() <= 0.0 || clip.height() <= 0.0 {
            return;
        }
        if clip == quad_clip {
            match &mut self.primary {
                Some((p_clip, list)) if *p_clip == quad_clip => {
                    list.push(shape);
                    return;
                }
                Some((p_clip, list)) if list.is_empty() => {
                    *p_clip = quad_clip;
                    list.push(shape);
                    return;
                }
                None => {
                    self.primary = Some((quad_clip, vec![shape]));
                    return;
                }
                _ => {}
            }
        }
        self.push(clip, shape);
    }

    #[inline]
    pub fn push_overlay(&mut self, clip: Rect, shape: Shape) {
        if clip.width() <= 0.0 || clip.height() <= 0.0 {
            return;
        }
        if let Some((last_clip, list)) = self.overlays.last_mut() {
            if *last_clip == clip {
                list.push(shape);
                return;
            }
        }
        self.overlays.push((clip, vec![shape]));
    }

    /// 将当前象限录制的图元合批写入 `out`，同时保留 `self` 的底层 `Vec` 容量供后续象限与滚动帧复用。
    pub fn flush_preserving_capacity(&mut self, out: &mut BatchRecorder) {
        if let Some((clip, shapes)) = &mut self.primary {
            if !shapes.is_empty() {
                out.push_drained(*clip, shapes);
            }
            *clip = Rect::NOTHING;
        }
        for (clip, shapes) in self.batches.drain(..) {
            out.push_vec(clip, shapes);
        }
        for (clip, shapes) in self.overlays.drain(..) {
            out.push_vec(clip, shapes);
        }
    }

    pub fn flush_into(&mut self, out: &mut BatchRecorder) {
        self.flush_preserving_capacity(out);
    }

    pub fn replay_into(&self, painter: &egui::Painter) {
        if let Some((clip, shapes)) = &self.primary {
            if !shapes.is_empty() {
                painter.with_clip_rect(*clip).extend(shapes.iter().cloned());
            }
        }
        for (clip, shapes) in &self.batches {
            if !shapes.is_empty() {
                painter.with_clip_rect(*clip).extend(shapes.iter().cloned());
            }
        }
        for (clip, shapes) in &self.overlays {
            if !shapes.is_empty() {
                painter.with_clip_rect(*clip).extend(shapes.iter().cloned());
            }
        }
    }
}

/// 象限内自定义单元格边框的共享边去重与共线段合并累加器：
/// - 相邻格共享边按 Excel 线型权重去重，避免每条内边被画两次；
/// - 同一水平/垂直轴线上连续同 `(style, color)` 的线段合并为一条长段，统一写入单个 `egui::Mesh`。
#[derive(Default)]
pub(crate) struct QuadrantBorderBuilder {
    // key: y_q -> Vec<(x1_q, x2_q, Border)>
    horiz: HashMap<i32, Vec<(i32, i32, Border)>>,
    // key: x_q -> Vec<(y1_q, y2_q, Border)>
    vert: HashMap<i32, Vec<(i32, i32, Border)>>,
    /// Recycled empty axis segment `Vec` buffers reused across quadrants/scroll frames.
    vec_pool: Vec<Vec<(i32, i32, Border)>>,
    keys_scratch: Vec<i32>,
    deduped_scratch: Vec<(i32, i32, Border)>,
    pts_scratch: Vec<i32>,
}

impl QuadrantBorderBuilder {
    #[inline]
    fn q(v: f32) -> i32 {
        (v * 4.0).round() as i32
    }
    #[inline]
    fn uq(v: i32) -> f32 {
        v as f32 * 0.25
    }

    pub fn add_cell_borders(&mut self, rect: Rect, bd: &[Border; 4]) {
        let (l, t, r, b) = (
            Self::q(rect.left()),
            Self::q(rect.top()),
            Self::q(rect.right()),
            Self::q(rect.bottom()),
        );
        if bd[0].style != 0 && b > t {
            self.vert
                .entry(l)
                .or_insert_with(|| self.vec_pool.pop().unwrap_or_default())
                .push((t, b, bd[0]));
        }
        if bd[1].style != 0 && b > t {
            self.vert
                .entry(r)
                .or_insert_with(|| self.vec_pool.pop().unwrap_or_default())
                .push((t, b, bd[1]));
        }
        if bd[2].style != 0 && r > l {
            self.horiz
                .entry(t)
                .or_insert_with(|| self.vec_pool.pop().unwrap_or_default())
                .push((l, r, bd[2]));
        }
        if bd[3].style != 0 && r > l {
            self.horiz
                .entry(b)
                .or_insert_with(|| self.vec_pool.pop().unwrap_or_default())
                .push((l, r, bd[3]));
        }
    }

    fn emit_axis_runs(
        lines: &mut HashMap<i32, Vec<(i32, i32, Border)>>,
        keys: &mut Vec<i32>,
        deduped: &mut Vec<(i32, i32, Border)>,
        pts: &mut Vec<i32>,
        horizontal: bool,
        pal: crate::theme::ThemePalette,
        mesh: &mut Mesh,
    ) {
        keys.clear();
        keys.extend(lines.keys().copied());
        keys.sort_unstable();
        for &fixed in keys.iter() {
            let Some(segs) = lines.get_mut(&fixed) else { continue };
            if segs.is_empty() {
                continue;
            }
            // 按起点排序：对完全重合的共享边按 border_rank 去重；若存在部分重叠（如合并单元格跨多格相邻），
            // 切分为原子子区间并按 border_rank 裁决胜出样式，再对首尾相接且同样式的边延长合并。
            segs.sort_unstable_by_key(|s| (s.0, s.1));
            deduped.clear();
            let mut has_partial_overlap = false;
            for &(s0, s1, bd) in segs.iter() {
                if let Some(last) = deduped.last_mut() {
                    if last.0 == s0 && last.1 == s1 {
                        if crate::border_lines::border_rank(&bd)
                            >= crate::border_lines::border_rank(&last.2)
                        {
                            last.2 = bd;
                        }
                        continue;
                    }
                    if s0 < last.1 {
                        has_partial_overlap = true;
                    }
                }
                deduped.push((s0, s1, bd));
            }
            if !has_partial_overlap {
                let mut cur = deduped[0];
                for &(s0, s1, bd) in &deduped[1..] {
                    if s0 == cur.1 && bd.style == cur.2.style && bd.color == cur.2.color {
                        cur.1 = s1;
                    } else {
                        Self::append_seg(mesh, fixed, cur.0, cur.1, &cur.2, horizontal, pal);
                        cur = (s0, s1, bd);
                    }
                }
                Self::append_seg(mesh, fixed, cur.0, cur.1, &cur.2, horizontal, pal);
            } else {
                pts.clear();
                for &(s0, s1, _) in deduped.iter() {
                    pts.push(s0);
                    pts.push(s1);
                }
                pts.sort_unstable();
                pts.dedup();
                let mut cur: Option<(i32, i32, Border)> = None;
                for win in pts.windows(2) {
                    let (p0, p1) = (win[0], win[1]);
                    if p1 <= p0 {
                        continue;
                    }
                    let mut best: Option<Border> = None;
                    for &(s0, s1, bd) in deduped.iter() {
                        if s0 > p0 {
                            break;
                        }
                        if s1 >= p1 {
                            match best {
                                None => best = Some(bd),
                                Some(prev)
                                    if crate::border_lines::border_rank(&bd)
                                        >= crate::border_lines::border_rank(&prev) =>
                                {
                                    best = Some(bd);
                                }
                                _ => {}
                            }
                        }
                    }
                    if let Some(bd) = best {
                        if let Some(ref mut c) = cur {
                            if p0 == c.1 && bd.style == c.2.style && bd.color == c.2.color {
                                c.1 = p1;
                                continue;
                            }
                            Self::append_seg(mesh, fixed, c.0, c.1, &c.2, horizontal, pal);
                        }
                        cur = Some((p0, p1, bd));
                    } else if let Some(c) = cur.take() {
                        Self::append_seg(mesh, fixed, c.0, c.1, &c.2, horizontal, pal);
                    }
                }
                if let Some(c) = cur {
                    Self::append_seg(mesh, fixed, c.0, c.1, &c.2, horizontal, pal);
                }
            }
        }
    }

    #[inline]
    fn append_seg(
        mesh: &mut Mesh,
        fixed_q: i32,
        a_q: i32,
        b_q: i32,
        bd: &Border,
        horizontal: bool,
        pal: crate::theme::ThemePalette,
    ) {
        let f = Self::uq(fixed_q);
        let a = Self::uq(a_q);
        let b = Self::uq(b_q);
        let (p0, p1) = if horizontal {
            (egui::pos2(a, f), egui::pos2(b, f))
        } else {
            (egui::pos2(f, a), egui::pos2(f, b))
        };
        let col = crate::border_lines::resolve_border_color_for_theme(bd.color, pal);
        crate::border_lines::append_to_mesh(mesh, p0, p1, bd.style, col, 1.0);
    }

    #[allow(dead_code)]
    pub fn finish(self) -> Option<Arc<Mesh>> {
        self.finish_with_palette(crate::theme::palette())
    }

    pub fn finish_with_palette(mut self, pal: crate::theme::ThemePalette) -> Option<Arc<Mesh>> {
        self.finish_and_clear_with_palette(pal)
    }

    /// 构建边框网格并清空当前状态，同时把各轴段的 `Vec` 与哈希表容量留作下个象限/滚动帧复用。
    pub fn finish_and_clear_with_palette(
        &mut self,
        pal: crate::theme::ThemePalette,
    ) -> Option<Arc<Mesh>> {
        if self.horiz.is_empty() && self.vert.is_empty() {
            return None;
        }
        let mut mesh = Mesh::default();
        Self::emit_axis_runs(
            &mut self.horiz,
            &mut self.keys_scratch,
            &mut self.deduped_scratch,
            &mut self.pts_scratch,
            true,
            pal,
            &mut mesh,
        );
        Self::emit_axis_runs(
            &mut self.vert,
            &mut self.keys_scratch,
            &mut self.deduped_scratch,
            &mut self.pts_scratch,
            false,
            pal,
            &mut mesh,
        );
        const MAX_POOL_VECS: usize = 512;
        const MAX_POOL_VEC_CAP: usize = 256;
        for (_, mut v) in self.horiz.drain() {
            v.clear();
            if self.vec_pool.len() < MAX_POOL_VECS && v.capacity() <= MAX_POOL_VEC_CAP {
                self.vec_pool.push(v);
            }
        }
        for (_, mut v) in self.vert.drain() {
            v.clear();
            if self.vec_pool.len() < MAX_POOL_VECS && v.capacity() <= MAX_POOL_VEC_CAP {
                self.vec_pool.push(v);
            }
        }
        if self.horiz.capacity() > 4_096 {
            self.horiz.shrink_to(256);
        }
        if self.vert.capacity() > 4_096 {
            self.vert.shrink_to(256);
        }
        (!mesh.is_empty()).then(|| Arc::new(mesh))
    }
}

/// 跨象限与滚动帧复用的网格渲染临时构建器容量（F41）：
/// 只复用 scratch 缓冲，绝不修改 `BatchRecorder::replay_into` 的只读契约以保护 Tier-2 缓存命中。
#[derive(Default)]
pub(crate) struct RenderScratch {
    pub text_rec: BatchRecorder,
    pub border_builder: QuadrantBorderBuilder,
    pub last_fills_verts: usize,
    pub last_fills_indices: usize,
}

type AxisBand = (u32, u32, u32);
type VisibleBand = (AxisBand, AxisBand);

#[derive(Default)]
pub(crate) struct RetainedGridCache {
    pub epoch: Option<CellCacheEpoch>,
    /// 内容修订代数：仅单格/小批量值改动时递增而不整表 `cells.clear()`，由渲染命中时按 `cell_snap` 增量校验。
    pub content_rev: u64,
    pub cells: HashMap<(u32, u32), PreparedCell>,
    /// 富文本单元格运行段指纹缓存：允许未改动富文本格跨单格提交保留 `Arc<Galley>`，同时准确检测任意富文本段修改。
    pub(crate) rich_fps: HashMap<(u32, u32), u64>,
    /// 行内非空列有序缓存（加速 `spill_clip` 左右邻居探测，避免重复访问 `Store` 页哈希表）。
    pub row_occupied_cols: HashMap<u32, Vec<u32>>,
    /// 自上次 `ensure_epoch` 以来通过 `mark_cells_dirty` 精确标记的去重脏格及驱逐前旧快照。
    /// 仅当经旧快照比对确证发生真实值/公式变更的脏格数等于 `cell_revision` 增量时，
    /// 才保留未改动行的 `row_occupied_cols`（鸽巢原理消除多格空写+未标记行并发变动的误判）。
    pending_dirty_coords: Vec<(u32, u32, Option<Option<sheetcore::Cell>>)>,
    pending_dirty_rows: Vec<u32>,
    pending_dirty_overflow: bool,
    /// 上次 `ensure_epoch_with_sheet` 观测到的 `(sheet_id, cell_revision, merges_revision)`，
    /// 用于在精确局部编辑时保留未改动行的 `row_occupied_cols` 与溢出格 `Galley`。
    last_observed_sheet: Option<(u64, u64, u64)>,
    /// 全局邻居失效下界：当某帧发生非局部单元格变更或合并区变更时推进到 `content_rev`。
    pub(crate) row_neighbors_dirty_rev: u64,
    /// 全局邻格样式失效下界：仅跨列居中（`halign == 4`）依赖邻格样式。
    pub(crate) row_styles_dirty_rev: u64,
    /// 局部按行失效修订号：仅实际被编辑的行推进，未改动行的溢出格保持 O(1) 命中。
    pub(crate) row_dirty_rev: HashMap<u32, u64>,
    spark_anchors: Option<HashMap<(u32, u32), usize>>,
    pub viewport: RetainedViewport,
    pub(crate) scratch: RenderScratch,
    /// 拆分窗格 4 个象限各自的 Tier-2 整视口缓存槽位，避免同帧 4 象限互相覆盖导致 0% 命中率。
    split_viewports: [Option<RetainedViewport>; 4],
    /// 拆分窗格在所有可见象限绘制完成后，按各自的二维窗口统一淘汰。
    defer_prune: bool,
    deferred_prune_bands: Vec<VisibleBand>,
    /// 选项胶囊标签数据验证规则指纹（无 `pill_style` 规则时恒为 0，零额外开销）。
    pub(crate) dv_pill_fp: u64,
}

impl RetainedGridCache {
    #[inline]
    pub fn invalidate_active_viewport(&mut self) {
        self.viewport.key = None;
        self.viewport.body_batches.clear();
        self.viewport.frozen_batches.clear();
        self.viewport.extra_sparks.clear();
        self.viewport.extra_icons.clear();
        self.viewport.cell_images.clear();
        self.viewport.cell_image_candidates.clear();
    }

    #[inline]
    pub fn invalidate_viewport(&mut self) {
        self.invalidate_active_viewport();
        for slot in &mut self.split_viewports {
            *slot = None;
        }
    }

    #[inline]
    pub fn invalidate_row_neighbors(&mut self) {
        self.pending_dirty_overflow = true;
        self.pending_dirty_coords.clear();
        self.pending_dirty_rows.clear();
        self.invalidate_viewport();
    }

    #[inline]
    pub fn is_split_frame(&self) -> bool {
        self.defer_prune
    }

    #[inline]
    pub fn begin_split_frame(&mut self) {
        self.defer_prune = true;
        self.deferred_prune_bands.clear();
    }

    pub fn record_split_window(&mut self, rows: AxisBand, cols: AxisBand) {
        if self.defer_prune {
            self.deferred_prune_bands.push((rows, cols));
        }
    }

    pub fn prune_window(&mut self, rows: AxisBand, cols: AxisBand) {
        if self.defer_prune {
            if !self.deferred_prune_bands.contains(&(rows, cols)) {
                self.deferred_prune_bands.push((rows, cols));
            }
        } else {
            self.prune_windows(&[(rows, cols)]);
        }
    }

    pub fn record_split_visible_band(&mut self, r1: u32, r2: u32, fy: u32) {
        self.record_split_window((r1, r2, fy), (0, u32::MAX, 0));
    }

    pub fn prune_distant_rows_or_defer(&mut self, r1: u32, r2: u32, fy: u32) {
        self.prune_window((r1, r2, fy), (0, u32::MAX, 0));
    }

    pub fn finish_split_frame(&mut self) {
        self.defer_prune = false;
        let bands = std::mem::take(&mut self.deferred_prune_bands);
        if !bands.is_empty() {
            self.prune_windows(&bands);
        }
    }

    pub fn clear_split_viewports(&mut self) {
        for slot in &mut self.split_viewports {
            *slot = None;
        }
        self.defer_prune = false;
        self.deferred_prune_bands.clear();
    }

    #[inline]
    fn stash_viewport_to_slot(&mut self, slot: usize) {
        if slot < 4 {
            self.split_viewports[slot] = Some(std::mem::take(&mut self.viewport));
        }
    }

    #[inline]
    fn load_viewport_from_slot(&mut self, slot: usize) {
        if slot < 4 {
            self.viewport = self.split_viewports[slot].take().unwrap_or_default();
        }
    }

    /// 局部淘汰单格/小批量脏格及其同行依赖溢出的邻格，保留其余未改动单元格的 `Galley`。
    pub fn mark_cells_dirty(&mut self, cells: impl IntoIterator<Item = (u32, u32)>) {
        const GRANULAR_DIRTY_CAP: usize = 64;
        let mut dirty_rows: Vec<u32> = Vec::new();
        let mut bulk_overflow = false;
        let mut iter_steps = 0usize;
        for (r, c) in cells {
            iter_steps += 1;
            if iter_steps > GRANULAR_DIRTY_CAP * 4 {
                bulk_overflow = true;
                break;
            }
            let removed_snap = self.cells.remove(&(r, c)).map(|p| p.cell_snap);
            self.rich_fps.remove(&(r, c));
            if !dirty_rows.contains(&r) {
                if dirty_rows.len() >= GRANULAR_DIRTY_CAP {
                    bulk_overflow = true;
                    break;
                }
                dirty_rows.push(r);
            }
            if !self.pending_dirty_overflow {
                if !self
                    .pending_dirty_coords
                    .iter()
                    .any(|&(pr, pc, _)| pr == r && pc == c)
                {
                    if self.pending_dirty_coords.len() >= GRANULAR_DIRTY_CAP {
                        self.pending_dirty_overflow = true;
                        self.pending_dirty_coords.clear();
                        self.pending_dirty_rows.clear();
                        bulk_overflow = true;
                        break;
                    } else {
                        self.pending_dirty_coords.push((r, c, removed_snap));
                        if !self.pending_dirty_rows.contains(&r) {
                            self.pending_dirty_rows.push(r);
                        }
                    }
                }
            } else if iter_steps > GRANULAR_DIRTY_CAP {
                bulk_overflow = true;
                break;
            }
        }
        if iter_steps == 0 {
            return;
        }
        if bulk_overflow {
            // Bulk edit fast path: avoid O(N·R + |cells|·R) quadratic scans and
            // 500k-item off-screen invalidation loops when only a viewport-sized
            // subset of prepared cells is retained.
            self.pending_dirty_overflow = true;
            self.pending_dirty_coords.clear();
            self.pending_dirty_rows.clear();
            self.cells.clear();
            self.rich_fps.clear();
            self.row_occupied_cols.clear();
            self.shrink_row_occupied_cols();
            self.row_dirty_rev.clear();
            self.content_rev = self.content_rev.wrapping_add(1);
            self.row_neighbors_dirty_rev = self.content_rev;
            self.invalidate_viewport();
            return;
        }
        for &r in &dirty_rows {
            self.row_occupied_cols.remove(&r);
        }
        self.cells.retain(|&(r, _), cell| {
            !(cell.depends_on_row_neighbors && dirty_rows.contains(&r))
        });
        self.invalidate_viewport();
    }

    #[inline]
    pub(crate) fn is_row_neighbors_clean(
        row_neighbors_dirty_rev: u64,
        row_styles_dirty_rev: u64,
        row_dirty_rev: &HashMap<u32, u64>,
        verified_rev: u64,
        r1: u32,
        r2: u32,
        check_styles: bool,
    ) -> bool {
        if verified_rev < row_neighbors_dirty_rev {
            return false;
        }
        if check_styles && verified_rev < row_styles_dirty_rev {
            return false;
        }
        if row_dirty_rev.is_empty() {
            return true;
        }
        // `row_dirty_rev` 上限 256 项：行跨度更大（整列合并）时改为遍历脏行表，避免逐行哈希查找。
        let span = u64::from(r2.saturating_sub(r1)) + 1;
        if span > row_dirty_rev.len() as u64 {
            return !row_dirty_rev
                .iter()
                .any(|(&rr, &dirty_rev)| rr >= r1 && rr <= r2 && verified_rev < dirty_rev);
        }
        for rr in r1..=r2 {
            if row_dirty_rev.get(&rr).is_some_and(|&dirty_rev| verified_rev < dirty_rev) {
                return false;
            }
        }
        true
    }

    /// 行占用缓存在淘汰/清空后回收多余容量（hashbrown 不会自动缩容）。
    #[inline]
    fn shrink_row_occupied_cols(&mut self) {
        const ROW_OCC_KEEP: usize = 1_024;
        let len = self.row_occupied_cols.len();
        if self.row_occupied_cols.capacity() > ROW_OCC_KEEP.max(len.saturating_mul(4)) {
            self.row_occupied_cols
                .shrink_to(ROW_OCC_KEEP.max(len.saturating_mul(2)));
        }
    }

    pub fn spark_index(&mut self, sheet: &Sheet, row: u32, col: u32) -> Option<usize> {
        if sheet.sparklines.is_empty() {
            return None;
        }
        self.spark_anchors.get_or_insert_with(|| {
            sheet.sparklines.iter().enumerate().map(|(i, sp)| ((sp.r, sp.c), i)).collect()
        }).get(&(row, col)).copied()
    }

    pub fn ensure_epoch(&mut self, epoch: &CellCacheEpoch) {
        self.ensure_epoch_with_sheet(epoch, None);
    }

    pub fn ensure_epoch_with_sheet(&mut self, epoch: &CellCacheEpoch, sheet: Option<&Sheet>) {
        let cur_pill_fp = sheet.map_or(0, |s| crate::option_pills::dv_pill_fingerprint(&s.dv));
        if self.dv_pill_fp != cur_pill_fp {
            self.dv_pill_fp = cur_pill_fp;
            self.cells.clear();
            self.rich_fps.clear();
            self.invalidate_viewport();
        }
        if self.epoch.as_ref() == Some(epoch) {
            if !self.pending_dirty_rows.is_empty() || self.pending_dirty_overflow {
                let pending_rows = std::mem::take(&mut self.pending_dirty_rows);
                self.pending_dirty_coords.clear();
                let overflow = std::mem::replace(&mut self.pending_dirty_overflow, false);
                self.content_rev = self.content_rev.wrapping_add(1);
                let cur_rev = self.content_rev;
                if overflow {
                    self.row_occupied_cols.clear();
                    self.shrink_row_occupied_cols();
                    self.row_dirty_rev.clear();
                    self.row_neighbors_dirty_rev = cur_rev;
                } else {
                    for r in pending_rows {
                        self.row_dirty_rev.insert(r, cur_rev);
                    }
                    if self.row_dirty_rev.len() > 256 {
                        self.row_dirty_rev.clear();
                        self.row_neighbors_dirty_rev = cur_rev;
                    }
                }
                self.invalidate_viewport();
            }
            return;
        }
        self.spark_anchors = None;
        let pending_coords = std::mem::take(&mut self.pending_dirty_coords);
        let pending_rows = std::mem::take(&mut self.pending_dirty_rows);
        let pending_overflow = std::mem::replace(&mut self.pending_dirty_overflow, false);
        let cur_sheet_obs = sheet.map(|s| (s.identity, s.cell_revision(), s.merges_revision()));
        let same_layout = self.epoch.as_ref().is_some_and(|prev| prev.same_layout(epoch));
        if same_layout {
            // 仅值/公式/样式/行高变化：保留未改动单元的 `PreparedCell`，递增 `content_rev` 在命中时按单元增量校验。
            let (cells_changed, style_changed) = self
                .epoch
                .as_ref()
                .map_or((true, true), |prev| {
                    (prev.cells != epoch.cells, prev.style_rev != epoch.style_rev)
                });
            self.content_rev = self.content_rev.wrapping_add(1);
            let cur_rev = self.content_rev;
            if style_changed {
                self.row_styles_dirty_rev = cur_rev;
            }
            let merges_unchanged = match (self.last_observed_sheet, cur_sheet_obs) {
                (Some((id0, _, m0)), Some((id1, _, m1))) => id0 == id1 && m0 == m1,
                _ => false,
            };
            let keep_untouched_rows = if !cells_changed && merges_unchanged && !pending_overflow {
                true
            } else if cells_changed
                && merges_unchanged
                && !pending_overflow
                && !pending_coords.is_empty()
            {
                match (self.last_observed_sheet, cur_sheet_obs, sheet) {
                    (Some((id0, r0, _)), Some((id1, r1, _)), Some(sh)) if id0 == id1 => {
                        let delta = r1.wrapping_sub(r0) as usize;
                        if delta > 0 && delta <= pending_coords.len() {
                            let proven_mutations = pending_coords
                                .iter()
                                .filter(|&&(r, c, ref old_snap_opt)| {
                                    old_snap_opt.as_ref().is_some_and(|old_snap| {
                                        !cell_snapshot_matches(old_snap.as_ref(), sh.get_view(r, c))
                                    })
                                })
                                .count();
                            proven_mutations == delta
                        } else {
                            false
                        }
                    }
                    _ => false,
                }
            } else {
                false
            };
            if keep_untouched_rows {
                for r in pending_rows {
                    self.row_dirty_rev.insert(r, cur_rev);
                }
                if self.row_dirty_rev.len() > 256 {
                    self.row_dirty_rev.clear();
                    self.row_neighbors_dirty_rev = cur_rev;
                }
            } else {
                self.row_occupied_cols.clear();
                self.shrink_row_occupied_cols();
                self.row_dirty_rev.clear();
                self.row_neighbors_dirty_rev = cur_rev;
            }
            self.invalidate_viewport();
            self.epoch = Some(epoch.clone());
            self.last_observed_sheet = cur_sheet_obs;
        } else {
            self.content_rev = self.content_rev.wrapping_add(1);
            let cur_rev = self.content_rev;
            self.cells.clear();
            self.rich_fps.clear();
            self.row_occupied_cols.clear();
            self.shrink_row_occupied_cols();
            self.row_dirty_rev.clear();
            self.row_neighbors_dirty_rev = cur_rev;
            self.row_styles_dirty_rev = cur_rev;
            self.invalidate_viewport();
            self.epoch = Some(epoch.clone());
            self.last_observed_sheet = cur_sheet_obs;
        }
    }

    pub fn prune_distant_rows(&mut self, r1: u32, r2: u32, fy: u32) {
        self.prune_windows(&[((r1, r2, fy), (0, u32::MAX, 0))]);
    }

    // Keep each pane's two-dimensional window, including its frozen axes.
    // Combining independent row and column unions would retain invisible intersections.
    fn prune_windows(&mut self, bands: &[VisibleBand]) {
        const MAX_RETAINED_CELLS: usize = 24_576;
        if self.cells.len() <= MAX_RETAINED_CELLS || bands.is_empty() {
            return;
        }
        let inside = |n: u32, (lo, hi, frozen): AxisBand, pad: u32| {
            n < frozen || (n >= lo.saturating_sub(pad) && n <= hi.saturating_add(pad))
        };
        for (row_pad, col_pad) in [(128, 24), (0, 0)] {
            let keep = |r, c| bands.iter().any(|&(rows, cols)| {
                inside(r, rows, row_pad) && inside(c, cols, col_pad)
            });
            let keep_row = |r| bands.iter().any(|&(rows, _)| inside(r, rows, row_pad));
            self.cells.retain(|&(r, c), _| keep(r, c));
            self.rich_fps.retain(|&(r, c), _| keep(r, c));
            self.row_occupied_cols.retain(|&r, _| keep_row(r));
            self.row_dirty_rev.retain(|&r, _| keep_row(r));
            if self.cells.len() <= MAX_RETAINED_CELLS {
                break;
            }
        }
        if self.cells.capacity() > MAX_RETAINED_CELLS * 2 {
            self.cells.shrink_to(MAX_RETAINED_CELLS);
        }
        if self.rich_fps.capacity() > MAX_RETAINED_CELLS * 2 {
            self.rich_fps.shrink_to(MAX_RETAINED_CELLS);
        }
        self.shrink_row_occupied_cols();
    }

    #[inline]
    pub fn row_has_cell(&mut self, sheet: &Sheet, r: u32, c: u32) -> bool {
        let cols = self.row_occupied_cols.entry(r).or_insert_with(|| {
            let mut v: Vec<u32> = sheet
                .iter_rect_views((r, 0, r, 16_383))
                .map(|(k, _)| k.col)
                .collect();
            if !v.is_sorted() {
                v.sort_unstable();
            }
            v
        });
        cols.binary_search(&c).is_ok()
    }
}

// ===== 大范围条件格式统计后台异步 Worker（防止百万行色阶/数据条单格编辑卡死渲染帧） =====

const CF_EDIT_BURST_DEFER: std::time::Duration = std::time::Duration::from_millis(80);

struct CfStatsJob {
    doc_uid: u64,
    sheet_id: u64,
    sheet_idx: usize,
    cells: CellVersion,
    cf: cf::CfSheet,
    snapshot: Sheet,
    /// 仅当工作表存在 `CfvoKind::Formula` 阈值时才填充轻量计算快照，避免对普通 CF 产生克隆开销。
    calc_wb: Option<Workbook>,
    /// 跨表/命名区域或强制刷新时强制重算 `formula_cfvos`（即使本表 `cell_version()` 未变化）。
    force_formula_cfvos: bool,
    cancel: Arc<AtomicBool>,
    wake: egui::Context,
    reply: mpsc::Sender<CfStatsDone>,
}

struct CfStatsDone {
    sheet_id: u64,
    cells: CellVersion,
    cf: cf::CfSheet,
    stats: cf::CfStats,
}

#[derive(Default)]
struct CfStatsCache {
    // Most recent sheet last. Keep large aggregates on the worker, including their destruction.
    sheets: VecDeque<(u64, u64, Box<cf::CfStats>)>,
}

impl CfStatsCache {
    fn forget(&mut self, uid: u64) {
        self.sheets.retain(|(doc, _, _)| *doc != uid);
    }

    fn for_sheet(&mut self, doc_uid: u64, sheet_id: u64) -> &mut cf::CfStats {
        const MAX_SHEETS: usize = 16;
        let entry = if let Some(pos) = self.sheets.iter().position(|&(doc, id, _)| {
            doc == doc_uid && id == sheet_id
        }) {
            self.sheets.remove(pos).unwrap()
        } else {
            if self.sheets.len() == MAX_SHEETS {
                self.sheets.pop_front();
            }
            (doc_uid, sheet_id, Box::default())
        };
        self.sheets.push_back(entry);
        &mut self.sheets.back_mut().unwrap().2
    }
}

/// The scan the worker is running right now.
struct CfStatsActive {
    wake: egui::Context,
    doc_uid: u64,
    sheet_id: u64,
    cf: cf::CfSheet,
    cancel: Arc<AtomicBool>,
}

#[derive(Default)]
struct CfStatsQueue {
    /// Pending document evictions (always applied BEFORE popping `latest`).
    forgets: Vec<u64>,
    /// Bounded single-slot latest-wins pending refresh job.
    latest: Option<Box<CfStatsJob>>,
    active: Option<CfStatsActive>,
    shutdown: bool,
    #[cfg(test)]
    thread_name: Option<String>,
    #[cfg(test)]
    exited: bool,
    #[cfg(test)]
    submit_count: u64,
}

impl CfStatsQueue {
    /// Take the pending work. The caller applies the evictions first, outside the lock, because
    /// freeing a large cache here would block the UI thread's next submission.
    fn take_next(&mut self) -> (Vec<u64>, Option<Box<CfStatsJob>>) {
        let job = self.latest.take();
        self.active = job.as_ref().map(|j| CfStatsActive {
            wake: j.wake.clone(),
            doc_uid: j.doc_uid,
            sheet_id: j.sheet_id,
            cf: j.cf.clone(),
            cancel: j.cancel.clone(),
        });
        (std::mem::take(&mut self.forgets), job)
    }

    #[cfg(test)]
    fn drain_into(&mut self, cache: &mut CfStatsCache) -> Option<Box<CfStatsJob>> {
        let (forgets, job) = self.take_next();
        for uid in forgets {
            cache.forget(uid);
        }
        job
    }
}

/// Marks the queue closed however the worker ends. After a panic the next submission is then
/// refused, and the caller falls back to computing in place instead of waiting forever.
struct CfStatsExitGuard(Arc<(Mutex<CfStatsQueue>, Condvar)>);

impl Drop for CfStatsExitGuard {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.0;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.shutdown = true;
        // Also release the sender of a queued replacement if the worker exits
        // during the previous job. Do not drop a snapshot under the queue lock.
        let queued = guard.latest.take();
        let wake = guard.active.take().map(|a| a.wake)
            .or_else(|| queued.as_ref().map(|job| job.wake.clone()));
        #[cfg(test)]
        {
            guard.exited = true;
        }
        cvar.notify_all();
        drop(guard);
        drop(queued);
        if let Some(ctx) = wake {
            ctx.request_repaint();
        }
    }
}

struct CfStatsInFlight {
    doc_uid: u64,
    sheet_id: u64,
    cells: CellVersion,
    cf: cf::CfSheet,
}

struct CfStatsWorker {
    queue: Arc<(Mutex<CfStatsQueue>, Condvar)>,
    // Dropping this job's receiver also rejects results arriving after its document closed.
    reply: Option<(u64, mpsc::Receiver<CfStatsDone>)>,
    in_flight: Option<CfStatsInFlight>,
    retrying: bool,
}

impl CfStatsWorker {
    fn new() -> Self {
        let queue = Arc::new((Mutex::new(CfStatsQueue::default()), Condvar::new()));
        let q = queue.clone();
        crate::bg_gate::spawn_named("cellan-cf-stats", move || {
            let _heap_guard = crate::recalc_sched::CollectThreadHeapGuard;
            let _exit_guard = CfStatsExitGuard(q.clone());
            let (lock, cvar) = &*q;
            #[cfg(test)]
            {
                let name = std::thread::current().name().map(str::to_owned);
                lock.lock().unwrap_or_else(|e| e.into_inner()).thread_name = name;
            }
            let mut cache = CfStatsCache::default();
            loop {
                let (forgets, job) = {
                    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    guard.active = None;
                    while guard.forgets.is_empty() && guard.latest.is_none() && !guard.shutdown {
                        guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
                    }
                    if guard.shutdown {
                        break;
                    }
                    guard.take_next()
                };
                for uid in forgets {
                    cache.forget(uid);
                }
                let Some(mut job) = job else { continue };
                if job.cancel.load(Ordering::Relaxed) {
                    continue;
                }
                job.snapshot.cf = job.cf.clone();
                let stats = cache.for_sheet(job.doc_uid, job.sheet_id);
                let prev_render = stats.clone_for_render();
                let completed = if let Some(ref calc_wb) = job.calc_wb {
                    let mut formulas = sheetcore::formula::RuleFormulas::default();
                    let mut calc: Option<sheetcore::formula::Calc<'_>> = None;
                    let si = job.sheet_idx;
                    cf::refresh_stats_with_eval_opts_cancellable(
                        &job.snapshot,
                        stats,
                        |f, r0, c0| {
                            eval_cfvo_formula_with(calc_wb, si, &mut formulas, &mut calc, f, r0, c0)
                        },
                        job.force_formula_cfvos,
                        &job.cancel,
                    )
                } else {
                    cf::refresh_stats_cancellable(&job.snapshot, stats, &job.cancel)
                };
                let Some(changed) = completed else {
                    // Cancelled before commit: prior `cache.sheets` stats remain intact.
                    continue;
                };
                // Keep `visual_rev` consistent with committed `stats` even if cancelled right after commit.
                if stats.visual_rev() == 0 || (changed && !prev_render.visual_eq(stats)) {
                    stats.bump_visual_rev();
                }
                if job.cancel.load(Ordering::Relaxed) {
                    continue;
                }
                let done = CfStatsDone {
                    sheet_id: job.sheet_id,
                    cells: job.cells,
                    cf: job.cf,
                    stats: stats.clone_for_render(),
                };
                if job.reply.send(done).is_ok() {
                    job.wake.request_repaint();
                }
            }
        });
        Self { queue, reply: None, in_flight: None, retrying: false }
    }

    #[cfg(test)]
    fn new_detached() -> Self {
        Self {
            queue: Arc::new((Mutex::new(CfStatsQueue::default()), Condvar::new())),
            retrying: false,
            reply: None,
            in_flight: None,
        }
    }

    fn drain_reply_to_disposal(&mut self) {
        if let Some((_, rx)) = self.reply.take()
            && let Ok(done) = rx.try_recv()
        {
            crate::recalc_sched::dispose_large_value(done);
        }
    }

    fn submit_with_wb(
        &mut self,
        doc_uid: u64,
        wb: &Workbook,
        sheet_idx: usize,
        has_formula_cfvo: bool,
        force_formula_cfvos: bool,
        ctx: &egui::Context,
    ) -> bool {
        let sh = wb.sheet(sheet_idx);
        let (reply, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let job = Box::new(CfStatsJob {
            doc_uid,
            sheet_id: sh.identity,
            sheet_idx,
            cells: sh.cell_version().clone(),
            cf: sh.cf.clone(),
            snapshot: sh.search_snapshot(),
            calc_wb: has_formula_cfvo.then(|| wb.clone_for_calc()),
            force_formula_cfvos,
            cancel,
            wake: ctx.clone(),
            reply,
        });
        let (lock, cvar) = &*self.queue;
        let retired = {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            if guard.shutdown {
                return false;
            }
            // Let a scan of the same sheet and rules finish even though its result is already
            // stale: its slice cache makes this job incremental. Cancelling it would restart a
            // full scan on every edit, and steady edits could then starve a large sheet.
            if let Some(active) = &guard.active
                && !(active.doc_uid == doc_uid
                    && active.sheet_id == sh.identity
                    && active.cf == sh.cf)
            {
                active.cancel.store(true, Ordering::Relaxed);
            }
            let prev = guard.latest.replace(job);
            if let Some(ref old_job) = prev {
                old_job.cancel.store(true, Ordering::Relaxed);
            }
            #[cfg(test)]
            {
                guard.submit_count = guard.submit_count.saturating_add(1);
            }
            cvar.notify_one();
            prev
        };
        if let Some(old_job) = retired {
            crate::recalc_sched::dispose_large_value(old_job);
        }
        self.drain_reply_to_disposal();
        self.reply = Some((doc_uid, rx));
        self.in_flight = Some(CfStatsInFlight {
            doc_uid,
            sheet_id: sh.identity,
            cells: sh.cell_version().clone(),
            cf: sh.cf.clone(),
        });
        true
    }

    fn take_ready(&mut self) -> Result<(u64, CfStatsDone), mpsc::TryRecvError> {
        let (owner, rx) = self.reply.as_ref().ok_or(mpsc::TryRecvError::Empty)?;
        let ready = (*owner, rx.try_recv()?);
        self.reply = None;
        self.in_flight = None;
        Ok(ready)
    }

    fn cancel_in_flight(&mut self) {
        self.in_flight = None;
        self.drain_reply_to_disposal();
        let (lock, _cvar) = &*self.queue;
        let retired = {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(active) = &guard.active {
                active.cancel.store(true, Ordering::Relaxed);
            }
            guard.latest.take().map(|prev| {
                prev.cancel.store(true, Ordering::Relaxed);
                prev
            })
        };
        if let Some(old_job) = retired {
            crate::recalc_sched::dispose_large_value(old_job);
        }
    }

    fn forget_document(&mut self, doc_uid: u64) {
        if self.reply.as_ref().is_some_and(|(uid, _)| *uid == doc_uid) {
            self.in_flight = None;
            self.drain_reply_to_disposal();
        }
        let (lock, cvar) = &*self.queue;
        let retired = {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(active) = &guard.active
                && active.doc_uid == doc_uid
            {
                active.cancel.store(true, Ordering::Relaxed);
            }
            let prev = if guard.latest.as_ref().is_some_and(|j| j.doc_uid == doc_uid) {
                let p = guard.latest.take().unwrap();
                p.cancel.store(true, Ordering::Relaxed);
                Some(p)
            } else {
                None
            };
            if !guard.forgets.contains(&doc_uid) {
                guard.forgets.push(doc_uid);
            }
            cvar.notify_one();
            prev
        };
        if let Some(old_job) = retired {
            crate::recalc_sched::dispose_large_value(old_job);
        }
    }
}

impl Drop for CfStatsWorker {
    fn drop(&mut self) {
        self.in_flight = None;
        self.drain_reply_to_disposal();
        let (lock, cvar) = &*self.queue;
        let retired = {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(active) = &guard.active {
                active.cancel.store(true, Ordering::Relaxed);
            }
            let prev = guard.latest.take().map(|p| {
                p.cancel.store(true, Ordering::Relaxed);
                p
            });
            guard.shutdown = true;
            cvar.notify_all();
            prev
        };
        if let Some(old_job) = retired {
            crate::recalc_sched::dispose_large_value(old_job);
        }
    }
}

fn cf_stat_area(cf_sheet: &cf::CfSheet) -> u64 {
    let mut area = 0u64;
    for b in &cf_sheet.blocks {
        let needs_stats = b.rules.iter().any(|r| {
            matches!(
                r.kind,
                cf::CfKind::Top { .. }
                    | cf::CfKind::Avg { .. }
                    | cf::CfKind::Scale { .. }
                    | cf::CfKind::IconSet { .. }
                    | cf::CfKind::Bar { .. }
                    | cf::CfKind::Dup { .. }
            )
        });
        if needs_stats {
            for &(r1, c1, r2, c2) in &b.ranges {
                area = area.saturating_add(
                    u64::from(r2.saturating_sub(r1) + 1) * u64::from(c2.saturating_sub(c1) + 1),
                );
            }
        }
    }
    area
}

fn expr_may_cross_sheet(formula: &str) -> bool {
    formula.contains('!')
        || formula.contains('[')
        || formula
            .as_bytes()
            .windows(8)
            .any(|w| w.eq_ignore_ascii_case(b"indirect"))
}

fn cf_rule_formulas(rule: &cf::CfRule, mut f: impl FnMut(&str)) {
    match &rule.kind {
        cf::CfKind::Expr { formula, .. } => f(formula),
        cf::CfKind::CellIs { a, b, .. } => {
            if !a.is_empty() && a.trim().parse::<f64>().is_err() {
                f(a);
            }
            if !b.is_empty() && b.trim().parse::<f64>().is_err() {
                f(b);
            }
        }
        cf::CfKind::Scale { points } => {
            for (v, _) in points {
                if v.kind == cf::CfvoKind::Formula && !v.formula.is_empty() {
                    f(&v.formula);
                }
            }
        }
        cf::CfKind::Bar { min, max, .. } => {
            for v in [min, max] {
                if v.kind == cf::CfvoKind::Formula && !v.formula.is_empty() {
                    f(&v.formula);
                }
            }
        }
        cf::CfKind::IconSet { thresholds, .. } => {
            for v in thresholds {
                if v.kind == cf::CfvoKind::Formula && !v.formula.is_empty() {
                    f(&v.formula);
                }
            }
        }
        _ => {}
    }
}

fn cf_sheet_has_formula_cfvo(cf_sheet: &cf::CfSheet) -> bool {
    for rule in cf_sheet.blocks.iter().flat_map(|b| &b.rules) {
        match &rule.kind {
            cf::CfKind::Scale { points } => {
                if points.iter().any(|(v, _)| v.kind == cf::CfvoKind::Formula && !v.formula.is_empty()) {
                    return true;
                }
            }
            cf::CfKind::Bar { min, max, .. } => {
                if [min, max].iter().any(|v| v.kind == cf::CfvoKind::Formula && !v.formula.is_empty()) {
                    return true;
                }
            }
            cf::CfKind::IconSet { thresholds, .. } => {
                if thresholds.iter().skip(1).any(|v| v.kind == cf::CfvoKind::Formula && !v.formula.is_empty()) {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

fn eval_cfvo_formula_with<'a>(
    wb: &'a Workbook,
    sheet_idx: usize,
    formulas: &mut sheetcore::formula::RuleFormulas,
    calc: &mut Option<sheetcore::formula::Calc<'a>>,
    f: &str,
    r0: u32,
    c0: u32,
) -> Option<sheetcore::Value> {
    formulas.shifted(f, r0, c0).ok().map(|node| {
        let calc = calc.get_or_insert_with(|| sheetcore::formula::Calc::new_cached(wb));
        match calc.eval_node_at(&node, sheet_idx, (r0, c0)) {
            sheetcore::formula::FValue::Number(n) => sheetcore::Value::Number(n),
            sheetcore::formula::FValue::Text(t) => sheetcore::Value::Text(t.into()),
            sheetcore::formula::FValue::Bool(b) => sheetcore::Value::Bool(b),
            sheetcore::formula::FValue::Error(e) => sheetcore::Value::Error(e),
            sheetcore::formula::FValue::Empty => sheetcore::Value::Empty,
            sheetcore::formula::FValue::Array(a) => a
                .data
                .first()
                .cloned()
                .map(|v| match v {
                    sheetcore::formula::FValue::Number(n) => sheetcore::Value::Number(n),
                    sheetcore::formula::FValue::Text(t) => sheetcore::Value::Text(t.into()),
                    sheetcore::formula::FValue::Bool(b) => sheetcore::Value::Bool(b),
                    sheetcore::formula::FValue::Error(e) => sheetcore::Value::Error(e),
                    _ => sheetcore::Value::Empty,
                })
                .unwrap_or(sheetcore::Value::Empty),
            _ => sheetcore::Value::Empty,
        }
    })
}

fn cf_sheet_expression_flags(cf_sheet: &cf::CfSheet) -> (bool, bool) {
    let mut expressions = false;
    let mut cross_expressions = false;
    for rule in cf_sheet.blocks.iter().flat_map(|b| &b.rules) {
        cf_rule_formulas(rule, |formula| {
            expressions = true;
            if expr_may_cross_sheet(formula) {
                cross_expressions = true;
            }
        });
    }
    (expressions, cross_expressions)
}

const SHEET_RENDER_LRU_CAP: usize = 16;
const SHEET_STASH_MAX_CELLS: usize = 4_096;
const CELL_GALLEY_CACHE_CAP: usize = 2_048;

type ChartsEpochKey = (
    u64,
    u64,
    DateSystem,
    FontAtlasId,
    crate::theme::AppTheme,
    bool,
    u32,
    u32,
    bool,
);

#[derive(Clone)]
pub(crate) struct CachedChartShapes {
    pub(crate) fp: u64,
    pub(crate) verified_source_gen: u64,
    pub(crate) local: Arc<[Shape]>,
    pub(crate) screen: Option<([u32; 2], Arc<[Shape]>)>,
}

struct CellGalleyEntry {
    text: Box<str>,
    family: egui::FontFamily,
    size_bits: u32,
    color_bits: u32,
    italic: bool,
    vert_align: u8,
    galley: Arc<egui::Galley>,
}

#[inline]
pub(crate) fn layout_cell_galley_direct(
    painter: &egui::Painter,
    text: String,
    font: egui::FontId,
    color: Color32,
    italic: bool,
    vert_align: u8,
    max_w: Option<f32>,
    halign: egui::Align,
) -> Arc<egui::Galley> {
    layout_cell_galley_decorated(
        painter, text, font, color, italic, vert_align, max_w, halign, false, false,
    )
}

#[allow(clippy::too_many_arguments)]
#[inline]
pub(crate) fn layout_cell_galley_decorated(
    painter: &egui::Painter,
    text: String,
    mut font: egui::FontId,
    color: Color32,
    italic: bool,
    vert_align: u8,
    max_w: Option<f32>,
    halign: egui::Align,
    underline: bool,
    strikethrough: bool,
) -> Arc<egui::Galley> {
    if !italic && vert_align == 0 && max_w.is_none() && !underline && !strikethrough {
        return painter.layout_no_wrap(text, font, color);
    }
    if vert_align != 0 {
        font.size = (font.size * 0.70).max(5.0);
    }
    let mut job = egui::text::LayoutJob::default();
    job.halign = halign;
    job.wrap.max_width = max_w.unwrap_or(f32::INFINITY);
    job.append(
        &text,
        0.0,
        egui::TextFormat {
            font_id: font,
            color,
            italics: italic,
            underline: if underline {
                egui::Stroke::new(1.0_f32, color)
            } else {
                egui::Stroke::NONE
            },
            strikethrough: if strikethrough {
                egui::Stroke::new(1.0_f32, color)
            } else {
                egui::Stroke::NONE
            },
            valign: match vert_align {
                1 => egui::Align::TOP,
                2 => egui::Align::BOTTOM,
                _ => egui::Align::Center,
            },
            ..Default::default()
        },
    );
    painter.layout_job(job)
}

struct SheetRenderStash {
    sheet_id: u64,
    doc_uid: u64,
    coord_epoch: u64,
    doc_gen: u64,
    sheet: Option<(u64, CellVersion, DateSystem)>,
    observed: (u64, u64),
    generation: u64,
    definitions: cf::CfSheet,
    index: cf::RuleIndex,
    cf_rule_formulas: sheetcore::formula::RuleFormulas,
    expressions: bool,
    cross_expressions: bool,
    has_formula_cfvo: bool,
    stat_area: u64,
    cf_stats: cf::CfStats,
    cf_stats_valid: bool,
    cf_cache: Option<CfViewportCache>,
    merges: MergeCache,
    grid: RetainedGridCache,
    charts: HashMap<(usize, [u32; 2]), CachedChartShapes>,
    charts_epoch: Option<ChartsEpochKey>,
}

#[derive(Clone, PartialEq)]
pub(crate) struct CellA11yKey {
    pub sheet_id: u64,
    pub wb_epoch: u64,
    pub doc_gen: u64,
    pub cells: CellVersion,
    pub style_rev: u64,
    pub merges_rev: u64,
    pub row: u32,
    pub col: u32,
    pub selected: bool,
    pub protected: bool,
    pub date_system: DateSystem,
    pub freeze: Option<(u32, u32)>,
    pub hidden_rows_rev: u64,
    pub hidden_rows_user_rev: u64,
    pub hidden_cols_rev: u64,
}

pub(crate) struct CellA11yCache {
    pub key: CellA11yKey,
    pub label: String,
    pub desc: String,
    pub rspan: usize,
    pub cspan: usize,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct GridA11yKey {
    pub sheet_id: u64,
    pub wb_epoch: u64,
    pub doc_gen: u64,
    pub row: u32,
    pub col: u32,
    pub r0: u32,
    pub c0: u32,
    pub r1n: u32,
    pub c1n: u32,
}

pub(crate) struct GridA11yCache {
    pub key: GridA11yKey,
    pub sheet_name: String,
    pub summary: String,
}

/// 补充选区谓词与就地高级筛选结果的轻量缓存（与 `selection_preds` 同步在切文档时清空），
/// 避免右键菜单或功能区每帧重复扫描超链接、数据验证、图片/文本框或重算全表筛选。
#[derive(Default)]
pub(crate) struct ExtraSelectionPredsCache {
    pub(crate) has_dv: Option<(u64, bool)>,
    pub(crate) has_hyperlink: Option<(u64, bool)>,
    pub(crate) has_objects: Option<(u64, bool)>,
    pub(crate) has_adv_filter: Option<(u64, bool)>,
    pub(crate) spanned_hyperlinks: Option<(u64, usize, u64, bool)>,
}

#[derive(Default)]
pub(super) struct Rules {
    pub index: cf::RuleIndex,
    pub generation: u64,
    pub(crate) cf_rule_formulas: sheetcore::formula::RuleFormulas,
    sheet: Option<(u64, CellVersion, DateSystem)>,
    observed: (u64, u64),
    definitions: cf::CfSheet,
    expressions: bool,
    cross_expressions: bool,
    has_formula_cfvo: bool,
    stat_area: u64,
    cf_worker: Option<CfStatsWorker>,
    /// Deferred CF stats submission when rapid cell edits arrive while an earlier scan for the
    /// same `(doc_uid, sheet_id)` is actively in flight (prevents synchronous per-edit clones).
    cf_stats_deferred: Option<(u64, u64, std::time::Instant)>,
    pivots_fp_cache: Option<((u64, u64, usize, usize, u64), u64)>,
    // 挂接在 `self.cf_inputs` 下的保留式网格渲染缓存（`draw_compare_pane` 切换时自动隔离主/副窗格缓存）
    pub(crate) merges: MergeCache,
    pub(crate) sparks: SparkCache,
    pub(crate) grid: RetainedGridCache,
    /// 图表局部坐标系 `(0, 0, w, h)` 与最近一次屏幕原点 `rect.min` 形状缓存，键为 `(chart_idx, [w_bits, h_bits])`。
    pub(crate) charts: HashMap<(usize, [u32; 2]), CachedChartShapes>,
    pub(crate) charts_epoch: Option<ChartsEpochKey>,
    /// Strong CoW pin to the active sheet's `SharedList<Chart>` (`Arc<Vec<Chart>>`) so steady-state
    /// hover/blink/scroll/unrelated-edit frames verify immutability in O(1) via `ptr_eq` without
    /// recomputing `single_chart_fingerprint`. Unpinned during continuous `doc_gen`-bumping chart
    /// edits so `SharedList::deref_mut` stays in-place (`strong_count == 1`).
    charts_source: Option<sheetcore::model::SharedList<sheetcore::charts::Chart>>,
    charts_source_gen: u64,
    charts_last_doc_sig: Option<(u64, u64)>,
    charts_unpinned_pass: Option<u64>,
    #[cfg(test)]
    pub(crate) chart_fp_computations: u64,
    #[cfg(test)]
    pub(crate) chart_screen_translations: u64,
    #[cfg(test)]
    pub(crate) chart_screen_inplace_reuses: u64,
    /// Bounded per-sheet render LRU keyed by globally unique `sheet.identity` so switching sheets
    /// and workbook tabs reuses `RuleIndex`, `CfStats`, `cf_cache`, `MergeCache`, `RetainedGridCache`,
    /// and `charts` in O(1) while strictly rejecting any mutation via `(doc_uid, coord_epoch, doc_gen, CellVersion)`.
    active_sheet_id: Option<u64>,
    active_doc_uid: u64,
    active_coord_epoch: u64,
    active_doc_gen: u64,
    stash_restorable: bool,
    lru_wb_epoch: u64,
    sheet_lru: Vec<SheetRenderStash>,
    /// Per-context split row/column header text galley caches (2-generation eviction so
    /// vertical row scrolling never evicts column headers `A..Z` or causes whole-cache cliffs).
    header_galley_epoch: Option<(u32, u64, FontAtlasId)>,
    col_header_galleys: HashMap<(u32, u32, bool), Arc<egui::Galley>>,
    col_header_galleys_prev: HashMap<(u32, u32, bool), Arc<egui::Galley>>,
    row_header_galleys: HashMap<(u32, u32, bool), Arc<egui::Galley>>,
    row_header_galleys_prev: HashMap<(u32, u32, bool), Arc<egui::Galley>>,
    /// Per-atlas single-line cell text galley deduplication cache (2-generation eviction).
    cell_galley_epoch: Option<(u32, u64, FontAtlasId)>,
    cell_galleys: HashMap<u64, CellGalleyEntry>,
    cell_galleys_prev: HashMap<u64, CellGalleyEntry>,
    /// Split row/column header AccessKit label caches `(idx, selected) -> label` (2-generation eviction).
    col_header_a11y_labels: HashMap<(u32, bool), Box<str>>,
    col_header_a11y_labels_prev: HashMap<(u32, bool), Box<str>>,
    row_header_a11y_labels: HashMap<(u32, bool), Box<str>>,
    row_header_a11y_labels_prev: HashMap<(u32, bool), Box<str>>,
    /// Cached active-cell & grid-summary AccessKit strings (reused across typing/blink frames).
    pub(crate) cell_a11y_cache: Option<CellA11yCache>,
    pub(crate) grid_a11y_cache: Option<GridA11yCache>,
    /// Cached spatial index & merged-interval summary for multi-area selections (`Arc` allows `&self` reads).
    pub(crate) selection_index: std::cell::RefCell<Option<Arc<crate::selection_index::SelectionIndex>>>,
    /// Cached per-selection boolean predicates (`is_edit_blocked`, `selection_has_merge`, `selection_has_comment`).
    pub(crate) selection_preds: std::cell::RefCell<crate::selection_index::SelectionPredicatesCache>,
    /// Cached `selection_has_dv`, `selection_has_hyperlink`, `selection_has_pictures_or_textboxes`, and `has_in_place_advanced_filter`.
    pub(crate) extra_selection_preds: std::cell::RefCell<ExtraSelectionPredsCache>,
    /// Cached `DvIndex` per sheet avoiding per-frame O(N) linear `dv::find` + `.cloned()`.
    pub(crate) dv_index: std::cell::RefCell<Option<crate::selection_index::DvIndexCache>>,
    /// Last time `StatsWorker` was submitted while actively dragging a selection (for smooth drag debounce).
    pub(crate) stats_drag_last_submit: Option<std::time::Instant>,
    /// 拆分窗格 4 象限各自隔离的 `cf_cache` 槽位与局部变更追踪，避免象限间互相清空预算制 CF 进度。
    split_cf_caches: [Option<CfViewportCache>; 4],
    split_active_slot: Option<usize>,
    split_cf_active_cached: bool,
    split_vp_active_cached: bool,
    cf_cell_only_seq: u64,
    split_cf_cell_only_seq: [u64; 4],
    split_cf_changed_coords: Vec<(u32, u32)>,
    split_cf_changed_overflow: bool,
    current_split_slot: Option<usize>,
}

/// Result of `Rules::refresh_responsive`: distinguishes a full cache wipe (definitions,
/// statistical aggregates like ColorScale/DataBar, or formula CF rules changed) from a
/// localized cell-value edit where only the edited cell's per-cell CF rule needs refreshing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CfRefreshOutcome {
    Unchanged,
    /// Only cell values changed while CF definitions/stats/formulas stayed stable:
    /// do NOT bump `cf_gen` or wipe whole-screen `RetainedGridCache`!
    CellOnly,
    /// Definitions, stats (min/max/percentiles/duplicates), or expression rules changed:
    /// invalidate screen CF cache and bump `cf_gen`.
    Full,
}

impl Rules {
    pub(crate) fn forget_document(&mut self, doc_uid: u64) {
        if self
            .cf_stats_deferred
            .is_some_and(|(uid, _, _)| uid == doc_uid)
        {
            self.cf_stats_deferred = None;
        }
        if let Some(worker) = self.cf_worker.as_mut() {
            worker.forget_document(doc_uid);
        }
        let retired: Vec<_> = self.sheet_lru.extract_if(.., |stash| stash.doc_uid == doc_uid).collect();
        if !retired.is_empty() {
            crate::recalc_sched::dispose_large_value(retired);
        }
    }

    #[inline]
    pub(crate) fn clear_charts_cache(&mut self) {
        self.charts.clear();
        self.charts_epoch = None;
        self.charts_source = None;
        self.charts_last_doc_sig = None;
        self.charts_unpinned_pass = None;
    }

    #[inline]
    pub(crate) fn has_charts_cache(&self) -> bool {
        !self.charts.is_empty() || self.charts_source.is_some()
    }

    #[inline]
    pub(crate) fn cancel_cf_worker_in_flight(&mut self) {
        self.cf_stats_deferred = None;
        if let Some(w) = self.cf_worker.as_mut() {
            w.cancel_in_flight();
        }
    }

    #[inline]
    pub fn clear_sheet_lru(&mut self) {
        let retired = std::mem::take(&mut self.sheet_lru);
        if !retired.is_empty() {
            crate::recalc_sched::dispose_large_value(retired);
        }
        self.clear_charts_cache();
        self.cell_galleys.clear();
        self.cell_galleys_prev.clear();
        self.cell_galley_epoch = None;
        self.cancel_cf_worker_in_flight();
        self.stash_restorable = false;
    }

    fn stash_active_sheet(
        &mut self,
        cf_stats: &mut cf::CfStats,
        cf_cache: &mut Option<CfViewportCache>,
        cf_stats_gen: u64,
    ) {
        let Some(old_id) = self.active_sheet_id.take() else {
            return;
        };
        let mut old_grid = std::mem::take(&mut self.grid);
        // clear() retains the entire hash table, even after pruning a long scroll back
        // to a small viewport. Release oversized grids once, when switching sheets.
        if old_grid.cells.len() > SHEET_STASH_MAX_CELLS
            || old_grid.cells.capacity() > SHEET_STASH_MAX_CELLS * 2
            || old_grid.row_occupied_cols.capacity() > SHEET_STASH_MAX_CELLS * 2
        {
            crate::recalc_sched::dispose_large_value(std::mem::take(&mut old_grid));
        }
        let cf_in_flight = self
            .cf_worker
            .as_ref()
            .is_some_and(|w| {
                w.in_flight
                    .as_ref()
                    .is_some_and(|f| f.doc_uid == self.active_doc_uid && f.sheet_id == old_id)
            })
            || self
                .cf_stats_deferred
                .is_some_and(|(uid, sid, _)| uid == self.active_doc_uid && sid == old_id);
        let mut stashed_charts = std::mem::take(&mut self.charts);
        for entry in stashed_charts.values_mut() {
            entry.screen = None;
        }
        self.charts_source = None;
        self.charts_last_doc_sig = None;
        self.charts_unpinned_pass = None;
        let stash = SheetRenderStash {
            sheet_id: old_id,
            doc_uid: self.active_doc_uid,
            coord_epoch: self.active_coord_epoch,
            doc_gen: self.active_doc_gen,
            sheet: self.sheet.take(),
            observed: self.observed,
            generation: self.generation,
            definitions: std::mem::take(&mut self.definitions),
            index: std::mem::take(&mut self.index),
            cf_rule_formulas: std::mem::take(&mut self.cf_rule_formulas),
            expressions: self.expressions,
            cross_expressions: self.cross_expressions,
            has_formula_cfvo: self.has_formula_cfvo,
            stat_area: self.stat_area,
            cf_stats: std::mem::take(cf_stats),
            cf_stats_valid: cf_stats_gen == self.generation && !cf_in_flight,
            cf_cache: cf_cache.take(),
            merges: std::mem::take(&mut self.merges),
            grid: old_grid,
            charts: stashed_charts,
            charts_epoch: self.charts_epoch.take(),
        };
        if let Some(pos) = self.sheet_lru.iter().position(|s| s.sheet_id == old_id) {
            let replaced = self.sheet_lru.remove(pos);
            crate::recalc_sched::dispose_large_value(replaced);
        }
        self.sheet_lru.push(stash);
        if self.sheet_lru.len() > SHEET_RENDER_LRU_CAP {
            let excess = self.sheet_lru.len() - SHEET_RENDER_LRU_CAP;
            let evicted: Vec<_> = self.sheet_lru.drain(0..excess).collect();
            crate::recalc_sched::dispose_large_value(evicted);
        }
    }

    fn reset_active_slots(
        &mut self,
        cf_stats: &mut cf::CfStats,
        cf_cache: &mut Option<CfViewportCache>,
    ) {
        self.sheet = None;
        self.observed = (0, 0);
        self.generation = self.generation.wrapping_add(1);
        self.definitions = Default::default();
        self.index = Default::default();
        self.cf_rule_formulas = Default::default();
        self.expressions = false;
        self.cross_expressions = false;
        self.has_formula_cfvo = false;
        self.stat_area = 0;
        let old_stats = std::mem::take(cf_stats);
        if old_stats.is_heavy() {
            crate::recalc_sched::dispose_large_value(old_stats);
        }
        *cf_cache = None;
        self.clear_split_caches();
        self.merges = MergeCache::default();
        self.grid = RetainedGridCache::default();
        self.clear_charts_cache();
    }

    /// Stash outgoing sheet render state into the cross-tab bounded LRU while keeping the
    /// background CF stats worker, header/cell galley caches, and parked sheets' stashes alive.
    pub(crate) fn on_doc_switch(
        &mut self,
        cf_stats: &mut cf::CfStats,
        cf_cache: &mut Option<CfViewportCache>,
        cf_stats_gen: u64,
    ) {
        self.stash_active_sheet(cf_stats, cf_cache, cf_stats_gen);
        self.reset_active_slots(cf_stats, cf_cache);
        self.pivots_fp_cache = None;
        self.sparks = SparkCache::default();
        self.cell_a11y_cache = None;
        self.grid_a11y_cache = None;
        *self.selection_index.borrow_mut() = None;
        *self.selection_preds.borrow_mut() = Default::default();
        *self.extra_selection_preds.borrow_mut() = Default::default();
        *self.dv_index.borrow_mut() = None;
        self.stats_drag_last_submit = None;
        self.cancel_cf_worker_in_flight();
        self.stash_restorable = true;
    }

    /// Stash the outgoing sheet's CF/merge/retained-grid caches into the bounded per-sheet LRU
    /// and restore the incoming sheet's caches (legacy intra-doc entry point kept for tests).
    pub fn activate_sheet(
        &mut self,
        sheet_id: u64,
        wb_epoch: u64,
        cf_stats: &mut cf::CfStats,
        cf_cache: &mut Option<CfViewportCache>,
        cf_stats_gen: &mut u64,
    ) {
        if self.lru_wb_epoch != wb_epoch {
            let retired = std::mem::take(&mut self.sheet_lru);
            if !retired.is_empty() {
                crate::recalc_sched::dispose_large_value(retired);
            }
            self.lru_wb_epoch = wb_epoch;
        }
        self.activate_sheet_inner(sheet_id, wb_epoch, None, cf_stats, cf_cache, cf_stats_gen);
    }

    /// Stash the outgoing sheet and restore the incoming sheet across both sheet switches and
    /// multi-tab workbook switches, strictly validating `(doc_uid, coord_epoch, doc_gen, cells, date_system)`.
    #[allow(clippy::too_many_arguments)]
    pub fn activate_sheet_for_doc(
        &mut self,
        sheet_id: u64,
        wb_epoch: u64,
        doc_uid: u64,
        doc_gen: u64,
        coord_epoch: u64,
        cells: &CellVersion,
        date_system: DateSystem,
        cf_stats: &mut cf::CfStats,
        cf_cache: &mut Option<CfViewportCache>,
        cf_stats_gen: &mut u64,
    ) {
        self.activate_sheet_inner(
            sheet_id,
            wb_epoch,
            Some((doc_uid, doc_gen, coord_epoch, cells, date_system)),
            cf_stats,
            cf_cache,
            cf_stats_gen,
        );
    }

    fn activate_sheet_inner(
        &mut self,
        sheet_id: u64,
        wb_epoch: u64,
        doc_meta: Option<(u64, u64, u64, &CellVersion, DateSystem)>,
        cf_stats: &mut cf::CfStats,
        cf_cache: &mut Option<CfViewportCache>,
        cf_stats_gen: &mut u64,
    ) {
        self.lru_wb_epoch = wb_epoch;
        if self.active_sheet_id == Some(sheet_id) {
            if let Some((doc_uid, doc_gen, coord_epoch, _, _)) = doc_meta {
                self.active_doc_uid = doc_uid;
                self.active_doc_gen = doc_gen;
                self.active_coord_epoch = coord_epoch;
            }
            self.stash_restorable = false;
            return;
        }
        self.stash_active_sheet(cf_stats, cf_cache, *cf_stats_gen);
        let can_restore_forced = std::mem::replace(&mut self.stash_restorable, false);
        let restored_opt = match self
            .sheet_lru
            .iter()
            .position(|s| s.sheet_id == sheet_id)
            .map(|pos| self.sheet_lru.remove(pos))
        {
            Some(stash) => {
                let keep = match doc_meta {
                    Some((doc_uid, _, coord_epoch, _, _)) => {
                        stash.doc_uid == doc_uid && stash.coord_epoch == coord_epoch
                    }
                    None => true,
                };
                if keep {
                    Some(stash)
                } else {
                    crate::recalc_sched::dispose_large_value(stash);
                    None
                }
            }
            None => None,
        };
        if let Some(restored) = restored_opt {
            let doc_meta_exact = match doc_meta {
                Some((doc_uid, doc_gen, coord_epoch, cells, date_system)) => {
                    restored.doc_uid == doc_uid
                        && restored.coord_epoch == coord_epoch
                        && restored.doc_gen == doc_gen
                        && restored.sheet.as_ref().is_some_and(|(id, cv, ds)| {
                            *id == sheet_id && cv == cells && *ds == date_system
                        })
                }
                None => false,
            };
            self.sheet = restored.sheet;
            self.observed = restored.observed;
            self.generation = restored.generation;
            self.definitions = restored.definitions;
            self.index = restored.index;
            self.cf_rule_formulas = restored.cf_rule_formulas;
            self.expressions = restored.expressions;
            self.cross_expressions = restored.cross_expressions;
            self.has_formula_cfvo = restored.has_formula_cfvo;
            self.stat_area = restored.stat_area;
            let old_stats = std::mem::replace(cf_stats, restored.cf_stats);
            if old_stats.is_heavy() {
                crate::recalc_sched::dispose_large_value(old_stats);
            }
            *cf_cache = restored.cf_cache;
            self.clear_split_caches();
            self.merges = restored.merges;
            self.grid = restored.grid;
            self.charts = restored.charts;
            self.charts_epoch = restored.charts_epoch;
            self.charts_source = None;
            self.charts_last_doc_sig = None;
            self.charts_unpinned_pass = None;
            if restored.cf_stats_valid
                && (*cf_stats_gen != u64::MAX || (can_restore_forced && doc_meta_exact))
            {
                *cf_stats_gen = self.generation;
            } else if !restored.cf_stats_valid {
                *cf_stats_gen = u64::MAX;
            }
        } else {
            self.reset_active_slots(cf_stats, cf_cache);
        }
        self.active_sheet_id = Some(sheet_id);
        if let Some((doc_uid, doc_gen, coord_epoch, _, _)) = doc_meta {
            self.active_doc_uid = doc_uid;
            self.active_doc_gen = doc_gen;
            self.active_coord_epoch = coord_epoch;
        }
    }

    /// Return `(wb_epoch, doc_gen)` matching `SheetApp::dv_find_cached` so `retained.rs` and
    /// `main.rs` share the same `DvIndexCacheKey` without per-frame eviction thrashing.
    #[inline]
    pub(crate) fn dv_cache_epoch(&self) -> (u64, u64) {
        let doc_gen = self
            .grid
            .epoch
            .as_ref()
            .map_or(self.active_doc_gen, |e| e.doc_gen);
        (self.lru_wb_epoch, doc_gen)
    }

    /// Convenience wrapper reading `(fonts_gen, font_atlas)` from the active `grid.epoch`
    /// so hot cell loops never lock `ctx.fonts` per cell.
    #[allow(clippy::too_many_arguments)]
    #[inline]
    pub(crate) fn cell_galley(
        &mut self,
        painter: &egui::Painter,
        text: &str,
        font: &egui::FontId,
        color: Color32,
        italic: bool,
        vert_align: u8,
    ) -> Arc<egui::Galley> {
        let (fonts_gen, font_atlas) = match self.grid.epoch.as_ref() {
            Some(ep) => (ep.fonts_gen, ep.font_atlas.clone()),
            None => (crate::system_fonts::generation(), FontAtlasId::current(painter.ctx())),
        };
        self.cell_galley_with_atlas(painter, fonts_gen, &font_atlas, text, font, color, italic, vert_align)
    }

    /// Deduplicated single-line cell text galley lookup (`max_w = None`, `halign = Min`),
    /// strictly epoch-gated by `(pixels_per_point, fonts_gen, FontAtlasId)` so DPI or font-atlas
    /// changes never serve stale texture coordinates.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn cell_galley_with_atlas(
        &mut self,
        painter: &egui::Painter,
        fonts_gen: u64,
        font_atlas: &FontAtlasId,
        text: &str,
        font: &egui::FontId,
        color: Color32,
        italic: bool,
        vert_align: u8,
    ) -> Arc<egui::Galley> {
        let ppp_bits = painter.pixels_per_point().to_bits();
        let epoch_ok = self.cell_galley_epoch.as_ref().is_some_and(|e| {
            e.0 == ppp_bits && e.1 == fonts_gen && e.2 == *font_atlas
        });
        if !epoch_ok {
            self.cell_galleys.clear();
            self.cell_galleys_prev.clear();
            self.cell_galley_epoch = Some((ppp_bits, fonts_gen, font_atlas.clone()));
        }
        if text.len() > 96 {
            return layout_cell_galley_direct(
                painter,
                text.to_owned(),
                font.clone(),
                color,
                italic,
                vert_align,
                None,
                egui::Align::Min,
            );
        }
        use std::hash::{Hash, Hasher};
        let size_bits = font.size.to_bits();
        let color_bits = u32::from_le_bytes(color.to_array());
        let mut h = std::collections::hash_map::DefaultHasher::new();
        text.hash(&mut h);
        font.family.hash(&mut h);
        size_bits.hash(&mut h);
        color_bits.hash(&mut h);
        italic.hash(&mut h);
        vert_align.hash(&mut h);
        let key_hash = h.finish();
        let entry_matches = |entry: &CellGalleyEntry| -> bool {
            entry.size_bits == size_bits
                && entry.color_bits == color_bits
                && entry.italic == italic
                && entry.vert_align == vert_align
                && &*entry.text == text
                && entry.family == font.family
        };
        if let Some(entry) = self.cell_galleys.get(&key_hash)
            && entry_matches(entry)
        {
            return entry.galley.clone();
        }
        const CELL_GALLEY_GEN_CAP: usize = CELL_GALLEY_CACHE_CAP / 2;
        if let Some(entry) = self.cell_galleys_prev.get(&key_hash)
            && entry_matches(entry)
        {
            let promoted = self.cell_galleys_prev.remove(&key_hash).unwrap();
            let g = promoted.galley.clone();
            if self.cell_galleys.len() >= CELL_GALLEY_GEN_CAP {
                self.cell_galleys_prev.clear();
                std::mem::swap(&mut self.cell_galleys, &mut self.cell_galleys_prev);
            }
            self.cell_galleys.insert(key_hash, promoted);
            return g;
        }
        let g = layout_cell_galley_direct(
            painter,
            text.to_owned(),
            font.clone(),
            color,
            italic,
            vert_align,
            None,
            egui::Align::Min,
        );
        if self.cell_galleys.len() >= CELL_GALLEY_GEN_CAP {
            self.cell_galleys_prev.clear();
            std::mem::swap(&mut self.cell_galleys, &mut self.cell_galleys_prev);
        }
        self.cell_galleys.insert(
            key_hash,
            CellGalleyEntry {
                text: text.into(),
                family: font.family.clone(),
                size_bits,
                color_bits,
                italic,
                vert_align,
                galley: g.clone(),
            },
        );
        g
    }

    /// Cached header label galley (`A..XFD` / `1..1048576`) avoiding per-frame `String`
    /// allocation and `epaint::layout` across ~65 visible row/column headers.
    #[inline]
    pub fn header_galley(
        &mut self,
        painter: &egui::Painter,
        font: &egui::FontId,
        fonts_gen: u64,
        is_col: bool,
        idx: u32,
        color: Color32,
    ) -> Arc<egui::Galley> {
        let font_atlas = FontAtlasId::current(painter.ctx());
        self.header_galley_with_atlas(painter, font, fonts_gen, &font_atlas, is_col, idx, color)
    }

    /// Same as `header_galley` but accepts a hoisted `FontAtlasId` fetched once per frame,
    /// eliminating ~70–100 `Fonts` mutex locks per frame across row/column headers.
    #[inline]
    pub fn header_galley_with_atlas(
        &mut self,
        painter: &egui::Painter,
        font: &egui::FontId,
        fonts_gen: u64,
        font_atlas: &FontAtlasId,
        is_col: bool,
        idx: u32,
        color: Color32,
    ) -> Arc<egui::Galley> {
        self.header_galley_emphasized_with_atlas(
            painter, font, fonts_gen, font_atlas, is_col, idx, color, false,
        )
    }

    /// Cached header label galley keyed by `(idx, color_bits, emphasized)` so selected
    /// Medium/Semibold headers and idle Regular headers coexist cleanly without per-frame reshaping.
    #[inline]
    #[allow(clippy::too_many_arguments)]
    pub fn header_galley_emphasized_with_atlas(
        &mut self,
        painter: &egui::Painter,
        font: &egui::FontId,
        fonts_gen: u64,
        font_atlas: &FontAtlasId,
        is_col: bool,
        idx: u32,
        color: Color32,
        emphasized: bool,
    ) -> Arc<egui::Galley> {
        let ppp_bits = painter.pixels_per_point().to_bits();
        let epoch_ok = self.header_galley_epoch.as_ref().is_some_and(|e| {
            e.0 == ppp_bits && e.1 == fonts_gen && e.2 == *font_atlas
        });
        if !epoch_ok {
            self.col_header_galleys.clear();
            self.col_header_galleys_prev.clear();
            self.row_header_galleys.clear();
            self.row_header_galleys_prev.clear();
            self.header_galley_epoch = Some((ppp_bits, fonts_gen, font_atlas.clone()));
        }
        let color_bits = u32::from_le_bytes(color.to_array());
        let key = (idx, color_bits, emphasized);
        let (cur, prev, gen_cap) = if is_col {
            (&mut self.col_header_galleys, &mut self.col_header_galleys_prev, 256usize)
        } else {
            (&mut self.row_header_galleys, &mut self.row_header_galleys_prev, 512usize)
        };
        if let Some(g) = cur.get(&key) {
            return g.clone();
        }
        if let Some(g) = prev.remove(&key) {
            if cur.len() >= gen_cap {
                prev.clear();
                std::mem::swap(cur, prev);
            }
            cur.insert(key, g.clone());
            return g;
        }
        if cur.len() >= gen_cap {
            prev.clear();
            std::mem::swap(cur, prev);
        }
        let text = if is_col {
            crate::col_label(idx)
        } else {
            (idx + 1).to_string()
        };
        let g = painter.layout_no_wrap(text, font.clone(), color);
        cur.insert(key, g.clone());
        g
    }

    /// Cached header AccessKit label (`"列 A"` / `"第 1 行，已选中"`) to avoid per-frame
    /// `format!` / `col_label` allocations when Windows UIA / AccessKit is active.
    #[inline]
    pub fn header_a11y_label(&mut self, is_col: bool, idx: u32, selected: bool) -> &str {
        let key = (idx, selected);
        let (cur, prev, gen_cap) = if is_col {
            (&mut self.col_header_a11y_labels, &mut self.col_header_a11y_labels_prev, 256usize)
        } else {
            (&mut self.row_header_a11y_labels, &mut self.row_header_a11y_labels_prev, 512usize)
        };
        if !cur.contains_key(&key) {
            let entry = if let Some(promoted) = prev.remove(&key) {
                promoted
            } else {
                let s = if is_col {
                    if selected {
                        format!("列 {}，已选中", crate::col_label(idx))
                    } else {
                        format!("列 {}", crate::col_label(idx))
                    }
                } else if selected {
                    format!("第 {} 行，已选中", idx + 1)
                } else {
                    format!("第 {} 行", idx + 1)
                };
                s.into_boxed_str()
            };
            if cur.len() >= gen_cap {
                prev.clear();
                std::mem::swap(cur, prev);
            }
            cur.insert(key, entry);
        }
        &cur[&key]
    }

    #[inline]
    pub(crate) fn clear_split_cf_caches(&mut self) {
        for slot in &mut self.split_cf_caches {
            *slot = None;
        }
        self.split_cf_active_cached = false;
        self.split_cf_cell_only_seq = [self.cf_cell_only_seq; 4];
        self.split_cf_changed_coords.clear();
        self.split_cf_changed_overflow = false;
    }

    #[inline]
    pub(crate) fn clear_split_caches(&mut self) {
        self.clear_split_cf_caches();
        self.grid.clear_split_viewports();
        self.split_active_slot = None;
        self.split_vp_active_cached = false;
        self.current_split_slot = None;
    }

    /// 非拆分模式下若之前处于拆分态，释放残留的 4 槽副本避免内存常驻或过期复用。
    #[inline]
    pub(crate) fn ensure_single_pane_mode(&mut self) {
        if !self.grid.is_split_frame() && self.split_active_slot.is_some() {
            self.clear_split_caches();
        }
    }

    /// 拆分窗格帧开始前：检测帧间外部失效（如 `tx_exec` 置空 `cf_cache` 或协作置空 `viewport.key`），
    /// 并将上一帧活动象限归位到其专属槽位。
    pub(crate) fn prepare_split_frame(&mut self, cf_cache: &mut Option<CfViewportCache>) {
        if self.split_cf_active_cached && cf_cache.is_none() {
            self.clear_split_cf_caches();
        }
        if self.split_vp_active_cached && self.grid.viewport.key.is_none() {
            self.grid.clear_split_viewports();
            self.split_vp_active_cached = false;
        }
        if let Some(prev) = self.split_active_slot.take() {
            if prev < 4 {
                self.split_cf_caches[prev] = cf_cache.take();
                self.grid.stash_viewport_to_slot(prev);
            }
        } else {
            // 首次进入拆分态：清空旧单窗格状态，避免首象限误把旧单窗格视口当作本槽位。
            *cf_cache = None;
            self.grid.invalidate_viewport();
            self.clear_split_cf_caches();
        }
        self.split_cf_changed_coords.clear();
        self.split_cf_changed_overflow = false;
        self.grid.begin_split_frame();
    }

    /// 切换到拆分象限 `slot`（0..4）的独立 `cf_cache` 与 Tier-2 `viewport`。
    pub(crate) fn enter_split_slot(&mut self, slot: usize, cf_cache: &mut Option<CfViewportCache>) {
        self.current_split_slot = Some(slot);
        if slot < 4 {
            *cf_cache = self.split_cf_caches[slot].take();
            self.grid.load_viewport_from_slot(slot);
        }
    }

    /// 离开拆分象限 `slot`：非末位（非活动）象限归位到槽位；末位活动象限留在主字段供外部读/测。
    pub(crate) fn leave_split_slot(
        &mut self,
        slot: usize,
        is_last: bool,
        cf_cache: &mut Option<CfViewportCache>,
    ) {
        self.current_split_slot = None;
        if slot >= 4 {
            return;
        }
        if is_last {
            self.split_active_slot = Some(slot);
            self.split_cf_active_cached = cf_cache.is_some();
            self.split_vp_active_cached = self.grid.viewport.key.is_some();
        } else {
            self.split_cf_caches[slot] = cf_cache.take();
            self.grid.stash_viewport_to_slot(slot);
        }
    }

    pub(crate) fn finish_split_frame(&mut self) {
        self.current_split_slot = None;
        self.split_cf_changed_coords.clear();
        self.split_cf_changed_overflow = false;
        self.grid.finish_split_frame();
    }

    #[inline]
    pub(crate) fn mark_cf_cell_only_dirty(&mut self) {
        self.cf_cell_only_seq = self.cf_cell_only_seq.wrapping_add(1);
    }

    #[inline]
    pub(crate) fn take_slot_cf_cell_only_dirty(&mut self) -> bool {
        if let Some(slot) = self.current_split_slot
            && slot < 4
        {
            if self.split_cf_cell_only_seq[slot] != self.cf_cell_only_seq {
                self.split_cf_cell_only_seq[slot] = self.cf_cell_only_seq;
                return true;
            }
        }
        false
    }

    pub(crate) fn record_split_cf_changed(&mut self, coords: &[(u32, u32)]) {
        if !self.grid.is_split_frame() || self.split_cf_changed_overflow {
            return;
        }
        for &rc in coords {
            if !self.split_cf_changed_coords.contains(&rc) {
                if self.split_cf_changed_coords.len() >= 64 {
                    self.split_cf_changed_overflow = true;
                    self.split_cf_changed_coords.clear();
                    return;
                }
                self.split_cf_changed_coords.push(rc);
            }
        }
    }

    #[inline]
    pub(crate) fn split_cf_changed_state(&self) -> (bool, &[(u32, u32)]) {
        (self.split_cf_changed_overflow, &self.split_cf_changed_coords)
    }

    /// 后台 `CfStatsWorker` 计算中或大范围统计（`> 8_192` 格）时禁止进入 `CfKind::Dup` 同步全表暴力扫描回退。
    #[inline]
    pub(crate) fn allow_dup_fallback(&self, dumping: bool) -> bool {
        if dumping {
            return true;
        }
        let in_flight = self.cf_worker.as_ref().is_some_and(|w| w.in_flight.is_some())
            || self.cf_stats_deferred.is_some();
        !in_flight && self.stat_area <= 8_192
    }

    #[inline]
    pub fn has_definitions(&self) -> bool {
        !self.definitions.blocks.is_empty()
    }
    pub fn refresh(
        &mut self,
        sh: &Sheet,
        dates: DateSystem,
        observed: (u64, u64),
        forced: bool,
        stats: &mut cf::CfStats,
    ) -> bool {
        let local_changed = self.sheet.as_ref().is_none_or(|(id, cells, sys)| {
            *id != sh.identity || cells != sh.cell_version() || *sys != dates
        });
        if !local_changed && !forced && self.observed == observed {
            return false;
        }
        let definitions_changed = self.definitions != sh.cf;
        if definitions_changed {
            self.definitions = sh.cf.clone();
            self.index = cf::RuleIndex::new(&sh.cf);
            let (expressions, cross_expressions) = cf_sheet_expression_flags(&sh.cf);
            self.expressions = expressions;
            self.cross_expressions = cross_expressions;
            self.has_formula_cfvo = cf_sheet_has_formula_cfvo(&sh.cf);
            self.stat_area = cf_stat_area(&sh.cf);
        }
        let dirty = local_changed || definitions_changed || self.expressions;
        if dirty {
            if local_changed || definitions_changed || forced {
                if cf::refresh_stats(sh, stats) {
                    stats.bump_visual_rev();
                }
            }
            self.generation = self.generation.wrapping_add(1);
        }
        self.sheet = Some((sh.identity, sh.cell_version().clone(), dates));
        self.observed = observed;
        dirty
    }

    /// 面向 UI 渲染帧的响应式条件格式刷新：
    /// - 对纯本表引用表达式（无 `!` 且工作簿无自定义名称）在跨表编辑时不白白清空本表 `cf_cache`；
    /// - 当大表（`sh.len() > 16_384` 且统计区域 `> 16_384` 格）发生编辑时，将全表 `cf::refresh_stats`
    ///   移交后台线程计算并保留上一帧统计量过渡，彻底消除百万行色阶/数据条单格编辑卡死渲染帧。
    #[allow(clippy::too_many_arguments)]
    pub fn refresh_responsive(
        &mut self,
        wb: &Workbook,
        sheet_idx: usize,
        dates: DateSystem,
        observed: (u64, u64),
        forced: bool,
        has_wb_names: bool,
        dumping: bool,
        ctx: &egui::Context,
        stats: &mut cf::CfStats,
    ) -> CfRefreshOutcome {
        let sh = wb.sheet(sheet_idx);
        let mut async_applied = false;
        let mut retry_lost = false;
        let ready = match self.cf_worker.as_mut().map(CfStatsWorker::take_ready) {
            Some(Err(mpsc::TryRecvError::Disconnected)) => {
                // A closed result channel can otherwise leave an unchanged
                // generation marked in flight indefinitely. Retry it once.
                if let Some(worker) = self.cf_worker.take() {
                    retry_lost = !worker.retrying && worker.in_flight.as_ref().is_some_and(|f| {
                        f.doc_uid == self.active_doc_uid && f.sheet_id == sh.identity
                            && f.cells == *sh.cell_version() && f.cf == sh.cf
                    });
                }
                None
            }
            Some(Ok(done)) => Some(done),
            _ => None,
        };
        if let Some((doc_uid, done)) = ready {
            if doc_uid == self.active_doc_uid
                && done.sheet_id == sh.identity
                && done.cells == *sh.cell_version()
                && done.cf == sh.cf
            {
                // Worker 线程已做过视觉变更判定并递增 `visual_rev`：UI 线程 O(1) 比对版本号，
                // 避免每编辑一次都在 UI 线程遍历 50 万项 `visual_eq` 并同步析构旧哈希表。
                let differs = if stats.visual_rev() != 0 && done.stats.visual_rev() != 0 {
                    stats.visual_rev() != done.stats.visual_rev()
                } else {
                    !stats.visual_eq(&done.stats)
                };
                if differs {
                    let old = std::mem::replace(stats, done.stats);
                    if old.is_heavy() {
                        crate::recalc_sched::dispose_large_value(old);
                    }
                    self.generation = self.generation.wrapping_add(1);
                    async_applied = true;
                } else {
                    crate::recalc_sched::dispose_large_value(done);
                }
            } else {
                crate::recalc_sched::dispose_large_value(done);
            }
        }
        if self
            .cf_stats_deferred
            .is_some_and(|(uid, sid, _)| uid != self.active_doc_uid || sid != sh.identity)
        {
            self.cf_stats_deferred = None;
        }
        let deferred_due = retry_lost || self.cf_stats_deferred.is_some_and(|(_, _, since)| {
            self.cf_worker
                .as_ref()
                .is_none_or(|w| w.in_flight.is_none())
                || since.elapsed() >= CF_EDIT_BURST_DEFER
        });
        let local_changed = self.sheet.as_ref().is_none_or(|(id, cells, sys)| {
            *id != sh.identity || cells != sh.cell_version() || *sys != dates
        });
        if !local_changed && !forced && !deferred_due && self.observed == observed {
            if let Some((_, _, since)) = self.cf_stats_deferred {
                ctx.request_repaint_after(CF_EDIT_BURST_DEFER.saturating_sub(since.elapsed()));
            }
            return if async_applied {
                CfRefreshOutcome::Full
            } else {
                CfRefreshOutcome::Unchanged
            };
        }
        let definitions_changed =
            (!sh.cf.blocks.is_empty() || !self.definitions.blocks.is_empty())
                && self.definitions != sh.cf;
        if definitions_changed {
            self.definitions = sh.cf.clone();
            self.index = cf::RuleIndex::new(&sh.cf);
            self.cf_rule_formulas = Default::default();
            let (expressions, cross_expressions) = cf_sheet_expression_flags(&sh.cf);
            self.expressions = expressions;
            self.cross_expressions = cross_expressions;
            self.has_formula_cfvo = cf_sheet_has_formula_cfvo(&sh.cf);
            self.stat_area = cf_stat_area(&sh.cf);
        }
        let has_rules = !sh.cf.blocks.is_empty();
        if !has_rules && !definitions_changed {
            self.cf_stats_deferred = None;
            self.sheet = Some((sh.identity, sh.cell_version().clone(), dates));
            self.observed = observed;
            return CfRefreshOutcome::Unchanged;
        }
        if !has_rules {
            self.cancel_cf_worker_in_flight();
        }
        let ext_expr = self.cross_expressions || (self.expressions && has_wb_names);
        let mut stats_changed = false;
        let need_stats_refresh = local_changed
            || definitions_changed
            || forced
            || deferred_due
            || (self.has_formula_cfvo && ext_expr);
        if has_rules && need_stats_refresh && self.stat_area > 0 {
            let offload = !dumping && self.stat_area > 8_192;
            let force_formula_cfvos = self.has_formula_cfvo && (ext_expr || forced);
            let sync_refresh = |stats: &mut cf::CfStats,
                                formulas: &mut sheetcore::formula::RuleFormulas,
                                has_formula_cfvo: bool| {
                let changed = if has_formula_cfvo {
                    let mut calc: Option<sheetcore::formula::Calc<'_>> = None;
                    cf::refresh_stats_with_eval_opts(
                        sh,
                        stats,
                        |f, r0, c0| {
                            eval_cfvo_formula_with(wb, sheet_idx, formulas, &mut calc, f, r0, c0)
                        },
                        force_formula_cfvos,
                    )
                } else {
                    cf::refresh_stats(sh, stats)
                };
                if changed {
                    // 同步路径改写 UI `stats` 后必须推进 `visual_rev`，避免切回异步 Worker 路径时与旧 Worker 版本号误判相等。
                    stats.bump_visual_rev();
                }
                changed
            };
            if offload {
                let worker = self.cf_worker.get_or_insert_with(CfStatsWorker::new);
                let already_in_flight = worker.in_flight.as_ref().is_some_and(|f| {
                    f.doc_uid == self.active_doc_uid
                        && f.sheet_id == sh.identity
                        && f.cells == *sh.cell_version()
                        && f.cf == sh.cf
                });
                let same_sheet_busy = (!already_in_flight || force_formula_cfvos)
                    && !definitions_changed
                    && !forced
                    && !deferred_due
                    && worker.in_flight.as_ref().is_some_and(|f| {
                        f.doc_uid == self.active_doc_uid
                            && f.sheet_id == sh.identity
                            && f.cf == sh.cf
                    });
                if already_in_flight && !force_formula_cfvos {
                    self.cf_stats_deferred = None;
                } else if same_sheet_busy {
                    // Coalesce rapid edits (including cross-sheet/named-range `CfvoKind::Formula`
                    // refreshes that clone `wb.clone_for_calc()`) while an earlier scan for the
                    // same sheet is still running on the worker thread.
                    let (_, _, since) = self.cf_stats_deferred.get_or_insert((
                        self.active_doc_uid,
                        sh.identity,
                        std::time::Instant::now(),
                    ));
                    ctx.request_repaint_after(CF_EDIT_BURST_DEFER.saturating_sub(since.elapsed()));
                } else {
                    self.cf_stats_deferred = None;
                    worker.retrying = retry_lost;
                    if !worker.submit_with_wb(
                        self.active_doc_uid,
                        wb,
                        sheet_idx,
                        self.has_formula_cfvo,
                        force_formula_cfvos,
                        ctx,
                    ) {
                        self.cf_worker = None;
                        stats_changed =
                            sync_refresh(stats, &mut self.cf_rule_formulas, self.has_formula_cfvo);
                    }
                }
            } else {
                if definitions_changed {
                    self.cancel_cf_worker_in_flight();
                } else {
                    self.cf_stats_deferred = None;
                }
                stats_changed = sync_refresh(stats, &mut self.cf_rule_formulas, self.has_formula_cfvo);
            }
        }
        let full_dirty = definitions_changed
            || async_applied
            || (has_rules
                && (forced
                    || stats_changed
                    || (self.expressions && local_changed)
                    || ext_expr));
        if full_dirty {
            self.generation = self.generation.wrapping_add(1);
        }
        self.sheet = Some((sh.identity, sh.cell_version().clone(), dates));
        self.observed = observed;
        if full_dirty {
            CfRefreshOutcome::Full
        } else if has_rules && local_changed {
            CfRefreshOutcome::CellOnly
        } else {
            CfRefreshOutcome::Unchanged
        }
    }

    pub(crate) fn chart_shapes(
        &mut self,
        painter: &egui::Painter,
        sh: &Sheet,
        doc_gen: u64,
        wb_epoch: u64,
        fonts_gen: u64,
        ci: usize,
        rect: Rect,
        ch: &sheetcore::charts::Chart,
    ) -> Arc<[Shape]> {
        self.chart_shapes_in(
            painter,
            sh,
            doc_gen,
            wb_epoch,
            fonts_gen,
            ci,
            rect,
            ch,
            DateSystem::D1900,
        )
    }

    pub(crate) fn chart_shapes_in(
        &mut self,
        painter: &egui::Painter,
        sh: &Sheet,
        doc_gen: u64,
        wb_epoch: u64,
        fonts_gen: u64,
        ci: usize,
        rect: Rect,
        ch: &sheetcore::charts::Chart,
        date_system: DateSystem,
    ) -> Arc<[Shape]> {
        self.chart_shapes_for_surface(
            painter,
            sh,
            doc_gen,
            wb_epoch,
            fonts_gen,
            ci,
            rect,
            ch,
            date_system,
            crate::theme::palette().is_dark_canvas(),
        )
    }

    fn sync_charts_source(
        &mut self,
        sh: &Sheet,
        doc_gen: u64,
        wb_epoch: u64,
        pass_nr: u64,
    ) -> bool {
        let doc_sig = (doc_gen, wb_epoch);
        if self
            .charts_source
            .as_ref()
            .is_some_and(|src| src.ptr_eq(&sh.charts))
        {
            self.charts_last_doc_sig = Some(doc_sig);
            return true;
        }
        let doc_changed = self.charts_last_doc_sig.is_some_and(|prev| prev != doc_sig);
        self.charts_last_doc_sig = Some(doc_sig);
        if doc_changed || self.charts_unpinned_pass == Some(pass_nr) {
            self.charts_source = None;
            self.charts_unpinned_pass = Some(pass_nr);
            return false;
        }
        self.charts_unpinned_pass = None;
        self.charts_source = Some(sh.charts.clone());
        self.charts_source_gen = self.charts_source_gen.wrapping_add(1);
        if self.charts_source_gen == 0 {
            self.charts.clear();
            self.charts_source_gen = 1;
        }
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn ensure_chart_entry(
        &mut self,
        painter: &egui::Painter,
        sh: &Sheet,
        doc_gen: u64,
        wb_epoch: u64,
        fonts_gen: u64,
        ci: usize,
        rect: Rect,
        ch: &sheetcore::charts::Chart,
        date_system: DateSystem,
        dark_canvas: bool,
    ) -> &mut CachedChartShapes {
        let ctx = painter.ctx();
        let epoch = (
            sh.identity,
            fonts_gen,
            date_system,
            FontAtlasId::current(ctx),
            crate::theme::current_theme(),
            dark_canvas,
            ctx.pixels_per_point().to_bits(),
            chart_path_feathering_bits(ctx),
            crate::i18n::is_en(),
        );
        if self.charts_epoch.as_ref() != Some(&epoch) {
            self.charts.clear();
            self.charts_epoch = Some(epoch);
            self.charts_source = None;
            self.charts_last_doc_sig = None;
            self.charts_unpinned_pass = None;
        }

        let pass_nr = ctx.cumulative_pass_nr();
        let source_pinned = self.sync_charts_source(sh, doc_gen, wb_epoch, pass_nr);
        let ch_in_sheet =
            source_pinned && sh.charts.get(ci).is_some_and(|s_ch| std::ptr::eq(s_ch, ch));
        // Quantize to 0.25pt buckets (matching `chart_view::quantize_size`) so ±1 ULP float
        // jitter from `rect.max - rect.min` during smooth scrolling never thrashes the cache.
        let qdim = |v: f32| -> u32 {
            if !v.is_finite() || v <= 0.0 {
                0
            } else {
                (v * 4.0).round().clamp(0.0, u32::MAX as f32) as u32
            }
        };
        let rkey = [qdim(rect.width()), qdim(rect.height())];

        if ch_in_sheet
            && self
                .charts
                .get(&(ci, rkey))
                .is_some_and(|e| e.verified_source_gen == self.charts_source_gen)
        {
            return self.charts.get_mut(&(ci, rkey)).unwrap();
        }

        #[cfg(test)]
        {
            self.chart_fp_computations = self.chart_fp_computations.wrapping_add(1);
        }
        let ch_fp = single_chart_fingerprint(ch);
        let verified_gen = if ch_in_sheet { self.charts_source_gen } else { 0 };
        if self.charts.get(&(ci, rkey)).is_some_and(|e| e.fp == ch_fp) {
            let entry = self.charts.get_mut(&(ci, rkey)).unwrap();
            entry.verified_source_gen = verified_gen;
            return entry;
        }

        let local_rect = Rect::from_min_size(Pos2::ZERO, rect.size());
        let raw_shapes = crate::chart_view::build_chart_shapes_for_surface(
            painter,
            local_rect,
            ch,
            date_system,
            dark_canvas,
        );
        let built: Arc<[Shape]> = pre_tessellate_chart_paths(ctx, raw_shapes).into();
        if self.charts.len() > 256 {
            self.charts.clear();
        }
        self.charts.insert(
            (ci, rkey),
            CachedChartShapes {
                fp: ch_fp,
                verified_source_gen: verified_gen,
                local: built,
                screen: None,
            },
        );
        self.charts.get_mut(&(ci, rkey)).unwrap()
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn chart_shapes_for_surface(
        &mut self,
        painter: &egui::Painter,
        sh: &Sheet,
        doc_gen: u64,
        wb_epoch: u64,
        fonts_gen: u64,
        ci: usize,
        rect: Rect,
        ch: &sheetcore::charts::Chart,
        date_system: DateSystem,
        dark_canvas: bool,
    ) -> Arc<[Shape]> {
        self.ensure_chart_entry(
            painter,
            sh,
            doc_gen,
            wb_epoch,
            fonts_gen,
            ci,
            rect,
            ch,
            date_system,
            dark_canvas,
        )
        .local
        .clone()
    }

    /// 返回按最近一次屏幕原点 `rect.min` 缓存的已平移图表图元：
    /// 悬停、光标闪烁、选区变动等非滚动帧 `rect.min` 不变时直接 O(1) `Arc::clone` 复用，
    /// 零 `Mesh` 顶点/索引深拷贝、零 `Galley` 深拷贝、零 `Shape::Path` 重跑三角化、零指纹重算。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn chart_screen_shapes_for_surface(
        &mut self,
        painter: &egui::Painter,
        sh: &Sheet,
        doc_gen: u64,
        wb_epoch: u64,
        fonts_gen: u64,
        ci: usize,
        rect: Rect,
        ch: &sheetcore::charts::Chart,
        date_system: DateSystem,
        dark_canvas: bool,
    ) -> Arc<[Shape]> {
        let delta = rect.min.to_vec2();
        let origin = [rect.min.x.to_bits(), rect.min.y.to_bits()];
        let mut translated_now = false;
        let mut reused_in_place = false;
        let result = {
            let entry = self.ensure_chart_entry(
                painter,
                sh,
                doc_gen,
                wb_epoch,
                fonts_gen,
                ci,
                rect,
                ch,
                date_system,
                dark_canvas,
            );
            if entry.local.is_empty() || delta == Vec2::ZERO {
                entry.local.clone()
            } else if let Some((cached_origin, cached_screen)) = &mut entry.screen {
                if *cached_origin == origin {
                    cached_screen.clone()
                } else if let Some(dst_slice) = Arc::get_mut(cached_screen)
                    && dst_slice.len() == entry.local.len()
                {
                    // Previous frame released its screen handle (`strong_count == 1`):
                    // rewrite screen shapes in place directly from immutable `entry.local`
                    // so scrolling performs zero outer-slice and zero `Mesh` heap allocations
                    // with zero floating-point drift. Inner `Shape::Mesh` still checks
                    // `Arc::get_mut` per mesh so split panes drawing at two origins in the
                    // same frame never clobber each other's painted meshes.
                    for (dst, src) in dst_slice.iter_mut().zip(entry.local.iter()) {
                        translate_shape_in_place(dst, src, delta);
                    }
                    *cached_origin = origin;
                    reused_in_place = true;
                    translated_now = true;
                    cached_screen.clone()
                } else {
                    let translated: Arc<[Shape]> = entry
                        .local
                        .iter()
                        .map(|s| {
                            let mut s = s.clone();
                            s.translate(delta);
                            s
                        })
                        .collect();
                    *cached_origin = origin;
                    *cached_screen = translated.clone();
                    translated_now = true;
                    translated
                }
            } else {
                let translated: Arc<[Shape]> = entry
                    .local
                    .iter()
                    .map(|s| {
                        let mut s = s.clone();
                        s.translate(delta);
                        s
                    })
                    .collect();
                entry.screen = Some((origin, translated.clone()));
                translated_now = true;
                translated
            }
        };
        #[cfg(test)]
        if translated_now {
            self.chart_screen_translations = self.chart_screen_translations.wrapping_add(1);
            if reused_in_place {
                self.chart_screen_inplace_reuses = self.chart_screen_inplace_reuses.wrapping_add(1);
            }
        }
        #[cfg(not(test))]
        let _ = (translated_now, reused_in_place);
        result
    }

    /// O(number of pivots on sheet) fast fingerprint avoiding O(total pivot rows) hashing every frame.
    pub(crate) fn pivots_fp_cached(
        &mut self,
        pivots: &[sheetcore::pivot_engine::PivotTableModel],
        sheet_idx: usize,
        doc_gen: u64,
        wb_epoch: u64,
    ) -> u64 {
        if pivots.is_empty() {
            self.pivots_fp_cache = None;
            return 0;
        }
        use std::hash::{Hash, Hasher};
        let mut quick_h = std::collections::hash_map::DefaultHasher::new();
        let mut any = false;
        for p in pivots {
            if p.target_sheet != sheet_idx {
                continue;
            }
            any = true;
            p.id.hash(&mut quick_h);
            p.rect.hash(&mut quick_h);
            (p.last_meta.row_kinds.as_ptr() as usize).hash(&mut quick_h);
            p.last_meta.row_kinds.len().hash(&mut quick_h);
            (p.options.style_theme as u8).hash(&mut quick_h);
            p.options.style_name.hash(&mut quick_h);
            p.options.show_row_headers.hash(&mut quick_h);
            p.options.show_col_headers.hash(&mut quick_h);
            p.options.show_last_column.hash(&mut quick_h);
            p.options.banded_rows.hash(&mut quick_h);
            p.options.banded_cols.hash(&mut quick_h);
        }
        if !any {
            return 0;
        }
        let key = (doc_gen, wb_epoch, sheet_idx, pivots.len(), quick_h.finish());
        if let Some((cached_key, cached_fp)) = self.pivots_fp_cache {
            if cached_key == key {
                return cached_fp;
            }
        }
        let fp = pivots_fingerprint(pivots, sheet_idx);
        self.pivots_fp_cache = Some((key, fp));
        fp
    }
}

#[inline]
fn chart_path_feathering_bits(ctx: &egui::Context) -> u32 {
    let ppp = ctx.pixels_per_point();
    let feathering = ctx.tessellation_options(|o| {
        if o.feathering && ppp > 0.0 {
            o.feathering_size_in_pixels / ppp
        } else {
            0.0
        }
    });
    feathering.to_bits()
}

/// 将静态图表局部缓存中的 `Shape::Path`（`ColorMode::Solid`）按当前 DPI 与抗锯齿羽化参数预三角化为
/// `Shape::Mesh(Arc<Mesh>)`，按绘制顺序合并相邻路径并保持与非路径图元的精确 Z 序，避免帧末 `Tessellator`
/// 每帧重跑路径三角化。
fn pre_tessellate_chart_paths(ctx: &egui::Context, shapes: Vec<Shape>) -> Vec<Shape> {
    fn has_tessellatable_path(shape: &Shape) -> bool {
        match shape {
            Shape::Path(p) => matches!(p.stroke.color, egui::epaint::ColorMode::Solid(_)),
            Shape::Vec(v) => v.iter().any(has_tessellatable_path),
            _ => false,
        }
    }
    if !shapes.iter().any(has_tessellatable_path) {
        return shapes;
    }
    let ppp = ctx.pixels_per_point();
    let mut opts = ctx.tessellation_options(|o| *o);
    opts.coarse_tessellation_culling = false;
    let mut tess = egui::epaint::Tessellator::new(ppp, opts, [1, 1], Vec::new());

    let mut out: Vec<Shape> = Vec::with_capacity(shapes.len());
    let mut pending_mesh: Option<Mesh> = None;

    fn flush_mesh(pending: &mut Option<Mesh>, out: &mut Vec<Shape>) {
        if let Some(m) = pending.take()
            && !m.is_empty()
        {
            out.push(Shape::Mesh(Arc::new(m)));
        }
    }

    fn visit(
        shape: Shape,
        tess: &mut egui::epaint::Tessellator,
        pending: &mut Option<Mesh>,
        out: &mut Vec<Shape>,
    ) {
        match shape {
            Shape::Path(p) if matches!(p.stroke.color, egui::epaint::ColorMode::Solid(_)) => {
                let mesh = pending.get_or_insert_with(Mesh::default);
                tess.tessellate_path(&p, mesh);
            }
            Shape::Vec(children) => {
                for child in children {
                    visit(child, tess, pending, out);
                }
            }
            other => {
                flush_mesh(pending, out);
                out.push(other);
            }
        }
    }

    for s in shapes {
        visit(s, &mut tess, &mut pending_mesh, &mut out);
    }
    flush_mesh(&mut pending_mesh, &mut out);
    out
}

/// 就地将 `src`（局部坐标基准）平移 `delta` 并写回 `dst`，避免滚动帧重复分配 `Mesh` / `Path` 缓冲与浮点漂移。
/// 若某个 `Shape::Mesh` 仍被本帧其他绘制列表持有（如拆分窗格同帧绘制同一图表），`Arc::get_mut` 自动回退到独立克隆。
fn translate_shape_in_place(dst: &mut Shape, src: &Shape, delta: Vec2) {
    match (dst, src) {
        (Shape::Noop, Shape::Noop) => {}
        (Shape::Vec(dv), Shape::Vec(sv)) if dv.len() == sv.len() => {
            for (d, s) in dv.iter_mut().zip(sv.iter()) {
                translate_shape_in_place(d, s, delta);
            }
        }
        (Shape::Circle(dc), Shape::Circle(sc)) => {
            dc.center = sc.center + delta;
        }
        (Shape::Ellipse(de), Shape::Ellipse(se)) => {
            de.center = se.center + delta;
        }
        (
            Shape::LineSegment { points: dp, .. },
            Shape::LineSegment { points: sp, .. },
        ) => {
            dp[0] = sp[0] + delta;
            dp[1] = sp[1] + delta;
        }
        (Shape::Path(dp), Shape::Path(sp)) if dp.points.len() == sp.points.len() => {
            for (d, s) in dp.points.iter_mut().zip(sp.points.iter()) {
                *d = *s + delta;
            }
        }
        (Shape::Rect(dr), Shape::Rect(sr)) => {
            dr.rect = sr.rect.translate(delta);
        }
        (Shape::Text(dt), Shape::Text(st)) => {
            dt.pos = st.pos + delta;
        }
        (Shape::Mesh(dm), Shape::Mesh(sm)) => {
            if !Arc::ptr_eq(dm, sm)
                && let Some(m) = Arc::get_mut(dm)
                && m.vertices.len() == sm.vertices.len()
            {
                for (dv, sv) in m.vertices.iter_mut().zip(sm.vertices.iter()) {
                    dv.pos = sv.pos + delta;
                }
            } else {
                let mut cloned = (**sm).clone();
                cloned.translate(delta);
                *dm = Arc::new(cloned);
            }
        }
        (Shape::QuadraticBezier(db), Shape::QuadraticBezier(sb)) => {
            for (d, s) in db.points.iter_mut().zip(sb.points.iter()) {
                *d = *s + delta;
            }
        }
        (Shape::CubicBezier(db), Shape::CubicBezier(sb)) => {
            for (d, s) in db.points.iter_mut().zip(sb.points.iter()) {
                *d = *s + delta;
            }
        }
        (Shape::Callback(dc), Shape::Callback(sc)) => {
            dc.rect = sc.rect.translate(delta);
        }
        (dst_slot, src_ref) => {
            let mut s = src_ref.clone();
            s.translate(delta);
            *dst_slot = s;
        }
    }
}

/// 把局部坐标系 `(0, 0, w, h)` 缓存的图表 `Shape` 平移到屏幕位置 `delta = rect.min.to_vec2()` 绘制。
#[inline]
#[allow(dead_code)]
pub(crate) fn paint_translated_shapes(painter: &egui::Painter, shapes: &[Shape], delta: Vec2) {
    if shapes.is_empty() {
        return;
    }
    if delta == Vec2::ZERO {
        painter.extend(shapes.iter().cloned());
        return;
    }
    painter.extend(shapes.iter().map(|s| {
        let mut s = s.clone();
        s.translate(delta);
        s
    }));
}

pub(crate) fn tables_fingerprint(tables: &[sheetcore::table::Table]) -> u64 {
    use std::hash::{Hash, Hasher};
    if tables.is_empty() {
        return 0;
    }
    let mut h = std::collections::hash_map::DefaultHasher::new();
    tables.len().hash(&mut h);
    for t in tables {
        t.range.hash(&mut h);
        t.header_row.hash(&mut h);
        t.totals_row.hash(&mut h);
        t.style_name.hash(&mut h);
        t.totals_fns.hash(&mut h);
    }
    h.finish()
}

pub(crate) fn pivots_fingerprint(
    pivots: &[sheetcore::pivot_engine::PivotTableModel],
    sheet_idx: usize,
) -> u64 {
    use std::hash::{Hash, Hasher};
    if pivots.is_empty() {
        return 0;
    }
    let mut any = false;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for p in pivots {
        if p.target_sheet != sheet_idx {
            continue;
        }
        any = true;
        p.id.hash(&mut h);
        p.anchor.hash(&mut h);
        p.rect.hash(&mut h);
        p.last_meta.anchor.hash(&mut h);
        p.last_meta.rect.hash(&mut h);
        p.last_meta.body_cols.hash(&mut h);
        p.last_meta.page_filter_rows.hash(&mut h);
        p.last_meta.page_filter_offsets.hash(&mut h);
        p.last_meta.header_rows.hash(&mut h);
        p.last_meta.row_label_cols.hash(&mut h);
        p.last_meta.row_kinds.len().hash(&mut h);
        for rk in &p.last_meta.row_kinds {
            std::mem::discriminant(rk).hash(&mut h);
        }
        p.last_meta.col_is_grand_total.hash(&mut h);
        p.last_meta.theme_accent_palette.hash(&mut h);
        (p.options.style_theme as u8).hash(&mut h);
        p.options.style_name.hash(&mut h);
        p.options.show_row_headers.hash(&mut h);
        p.options.show_col_headers.hash(&mut h);
        p.options.show_last_column.hash(&mut h);
        p.options.banded_rows.hash(&mut h);
        p.options.banded_cols.hash(&mut h);
    }
    if !any {
        return 0;
    }
    h.finish()
}

pub(crate) fn filter_fingerprint(
    filter: Option<&sheetcore::sort_filter::Filter>,
) -> Option<((u32, u32, u32, u32), u64)> {
    let f = filter?;
    let mut acc = 0u64;
    for &c in f.allows.keys() {
        let mut x = (u64::from(c) << 1) | 1;
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        acc ^= x;
    }
    for &c in f.criteria.keys() {
        let mut x = (u64::from(c) << 1) | 2;
        x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        acc ^= x;
    }
    for &c in f.date_groups.keys() {
        let mut x = (u64::from(c) << 2) | 3;
        x = (x ^ (x >> 29)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        acc ^= x;
    }
    for &c in f.color_filters.keys() {
        let mut x = (u64::from(c) << 3) | 5;
        x = (x ^ (x >> 28)).wrapping_mul(0x517c_c1b7_2722_0a95);
        acc ^= x;
    }
    for &c in f.multi_color_filters.keys() {
        let mut x = (u64::from(c) << 6) | 13;
        x = (x ^ (x >> 24)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        acc ^= x;
    }
    for &c in f.top_filters.keys() {
        let mut x = (u64::from(c) << 4) | 7;
        x = (x ^ (x >> 26)).wrapping_mul(0x94d0_49bb_1331_11eb);
        acc ^= x;
    }
    for &c in f.dynamic_filters.keys() {
        let mut x = (u64::from(c) << 5) | 11;
        x = (x ^ (x >> 25)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        acc ^= x;
    }
    Some((f.range, acc))
}

pub(crate) fn single_chart_fingerprint(ch: &sheetcore::charts::Chart) -> u64 {
    charts_fingerprint(std::slice::from_ref(ch))
}

pub(crate) fn charts_fingerprint(charts: &[sheetcore::charts::Chart]) -> u64 {
    use std::hash::{Hash, Hasher};
    if charts.is_empty() {
        return 0;
    }
    let hash_axis = |ax: &sheetcore::charts::AxisConfig, h: &mut std::collections::hash_map::DefaultHasher| {
        ax.title.hash(h);
        ax.min.map(f64::to_bits).hash(h);
        ax.max.map(f64::to_bits).hash(h);
        ax.major_unit.map(f64::to_bits).hash(h);
        ax.log_base.map(f64::to_bits).hash(h);
        ax.reverse.hash(h);
        ax.num_fmt.hash(h);
        ax.show_major_grid.hash(h);
        ax.show_minor_grid.hash(h);
        ax.hidden.hash(h);
        ax.is_date_axis.hash(h);
        ax.base_time_unit.hash(h);
        ax.major_time_unit.hash(h);
        ax.minor_time_unit.hash(h);
    };
    let mut h = std::collections::hash_map::DefaultHasher::new();
    charts.len().hash(&mut h);
    for ch in charts {
        ch.rotation.hash(&mut h);
        ch.is_chartex.hash(&mut h);
        std::mem::discriminant(&ch.kind).hash(&mut h);
        ch.title.hash(&mut h);
        ch.subtitle.hash(&mut h);
        ch.legend.hash(&mut h);
        ch.legend_pos.hash(&mut h);
        ch.anchor.hash(&mut h);
        ch.placement.hash(&mut h);
        ch.lock_aspect.hash(&mut h);
        ch.show_labels.hash(&mut h);
        ch.label_opts.show_cat.hash(&mut h);
        ch.label_opts.show_ser.hash(&mut h);
        ch.label_opts.show_pct.hash(&mut h);
        ch.label_opts.show_legend_key.hash(&mut h);
        ch.label_opts.leader_lines.hash(&mut h);
        ch.label_opts.position.hash(&mut h);
        ch.label_opts.num_fmt.hash(&mut h);
        ch.radar_style.hash(&mut h);
        ch.axis_x.hash(&mut h);
        ch.axis_y.hash(&mut h);
        ch.y_fmt.hash(&mut h);
        ch.y_min.map(f64::to_bits).hash(&mut h);
        ch.y_max.map(f64::to_bits).hash(&mut h);
        ch.style.theme.hash(&mut h);
        ch.style.rounded_bars.hash(&mut h);
        ch.style.show_card_shadow.hash(&mut h);
        ch.style.transparent_bg.hash(&mut h);
        ch.style.gap_width.hash(&mut h);
        ch.style.hole_size.hash(&mut h);
        ch.style.first_slice_ang.hash(&mut h);
        ch.style.pie_explosion.hash(&mut h);
        ch.style.plot_vis_only.hash(&mut h);
        ch.style.blank_policy.hash(&mut h);
        ch.style.switch_row_col.hash(&mut h);
        ch.style.bg_color.hash(&mut h);
        ch.style.border_color.hash(&mut h);
        ch.style.no_border.hash(&mut h);
        ch.style.border_width_pt.to_bits().hash(&mut h);
        ch.style.font_scale_pct.hash(&mut h);
        hash_axis(&ch.x_axis, &mut h);
        hash_axis(&ch.y_axis, &mut h);
        hash_axis(&ch.y2_axis, &mut h);
        ch.analytics.highlight_extrema.hash(&mut h);
        ch.analytics.show_growth_badge.hash(&mut h);
        ch.analytics.show_summary_bar.hash(&mut h);
        ch.analytics.show_pareto_line.hash(&mut h);
        ch.analytics.hist_bins.hash(&mut h);
        ch.analytics.waterfall_totals.hash(&mut h);
        ch.analytics.center_kpi_title.hash(&mut h);
        ch.analytics.show_center_kpi.hash(&mut h);
        ch.series_name_mode.hash(&mut h);
        ch.cat_name_mode.hash(&mut h);
        ch.hidden_categories.len().hash(&mut h);
        ch.hidden_categories_hash().hash(&mut h);
        ch.ref_lines.len().hash(&mut h);
        for rl in &ch.ref_lines {
            rl.label.hash(&mut h);
            rl.axis.hash(&mut h);
            std::mem::discriminant(&rl.mode).hash(&mut h);
            match rl.mode {
                sheetcore::charts::RefLineMode::Fixed(v)
                | sheetcore::charts::RefLineMode::Percentile(v) => v.to_bits().hash(&mut h),
                sheetcore::charts::RefLineMode::Band { low, high } => {
                    low.to_bits().hash(&mut h);
                    high.to_bits().hash(&mut h);
                }
                _ => {}
            }
            rl.color.hash(&mut h);
            rl.dash.hash(&mut h);
        }
        ch.source_range.hash(&mut h);
        ch.series.len().hash(&mut h);
        for s in &ch.series {
            s.name.hash(&mut h);
            s.name_ref.hash(&mut h);
            s.cat_ref.hash(&mut h);
            s.val_ref.hash(&mut h);
            s.size_ref.hash(&mut h);
            s.color.hash(&mut h);
            s.point_colors.hash(&mut h);
            s.kind.hash(&mut h);
            s.secondary.hash(&mut h);
            s.smooth.hash(&mut h);
            s.stepped.hash(&mut h);
            s.marker.hash(&mut h);
            s.line_width.to_bits().hash(&mut h);
            s.dash.hash(&mut h);
            s.hidden.hash(&mut h);
            s.trendlines.len().hash(&mut h);
            for tl in &s.trendlines {
                tl.kind.hash(&mut h);
                tl.forward.to_bits().hash(&mut h);
                tl.backward.to_bits().hash(&mut h);
                tl.show_equation.hash(&mut h);
                tl.show_r2.hash(&mut h);
                tl.color.hash(&mut h);
                tl.dash.hash(&mut h);
            }
            s.error_bars.is_some().hash(&mut h);
            if let Some(eb) = &s.error_bars {
                std::mem::discriminant(&eb.kind).hash(&mut h);
                match eb.kind {
                    sheetcore::charts::ErrorBarKind::Fixed(v)
                    | sheetcore::charts::ErrorBarKind::Percent(v)
                    | sheetcore::charts::ErrorBarKind::StdDev(v) => v.to_bits().hash(&mut h),
                    sheetcore::charts::ErrorBarKind::StdErr => {}
                }
                eb.dir.hash(&mut h);
                eb.color.hash(&mut h);
            }
            (s.vals.as_ptr() as usize).hash(&mut h);
            s.vals.len().hash(&mut h);
            if let Some(first) = s.vals.first() {
                first.to_bits().hash(&mut h);
            }
            if let Some(mid) = s.vals.get(s.vals.len() / 2) {
                mid.to_bits().hash(&mut h);
            }
            if let Some(last) = s.vals.last() {
                last.to_bits().hash(&mut h);
            }
            (s.xv.as_ptr() as usize).hash(&mut h);
            s.xv.len().hash(&mut h);
            (s.sizes.as_ptr() as usize).hash(&mut h);
            s.sizes.len().hash(&mut h);
            (s.cats.as_ptr() as usize).hash(&mut h);
            s.cats.len().hash(&mut h);
        }
    }
    h.finish()
}

#[inline]
#[allow(dead_code)]
pub(crate) fn error_marks_fingerprint(marks: &std::collections::HashSet<(u32, u32)>) -> (usize, u64) {
    if marks.is_empty() {
        return (0, 0);
    }
    // 轻量无序多重集指纹（仅在 `marks.len() <= 4096` 时线性混合，大集合用容量与首素特征快速区分）
    let mut acc = 0u64;
    if marks.len() <= 4096 {
        for &(r, c) in marks {
            let mut x = (u64::from(r) << 32) | u64::from(c);
            x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            acc ^= x ^ (x >> 31);
        }
    } else {
        for &(r, c) in marks.iter().take(64) {
            acc = acc.wrapping_add((u64::from(r) << 32) | u64::from(c));
        }
    }
    (marks.len(), acc)
}

#[cfg(all(test, windows))]
mod workbook_cycle_tests;

#[cfg(test)]
thread_local! {
    /// 测试专用：`spill_column_blocked` 列探测次数（F03 工作量回归）。
    pub(crate) static SPILL_PROBES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{egui, office_clipboard, Clip, SheetApp};
    use sheetcore::{Cell, Value};
    use std::sync::Arc;

    #[test]
    fn page_lines_follow_clamped_used_bounds_and_axis_changes_without_refreshing_on_value_edits() {
        let mut sheet = Sheet::new("pages");
        sheet.page.print_area = Some((0, 0, 999_999, 2));
        let mut pages = PageBreaks::default();
        let number = |n| Cell {
            value: Value::Number(n),
            formula: None,
        };
        sheet.set(0, 0, number(1.0));
        let first = pages.get(&sheet);
        sheet.set(0, 0, number(2.0));
        assert!(Arc::ptr_eq(&first, &pages.get(&sheet)));
        sheet.set(999, 1, number(2.0));
        let extended = pages.get(&sheet);
        assert!(!Arc::ptr_eq(&first, &extended));
        assert_eq!(*extended, sheetcore::page::page_break_records(&sheet));
        assert_eq!(extended.1.iter().map(|b| b.offset).collect::<Vec<_>>(), sheetcore::page::page_breaks(&sheet).1);
        sheet.rows.set(8, 56.0);
        assert!(!Arc::ptr_eq(&extended, &pages.get(&sheet)));
    }

    #[test]
    fn conditional_rule_inputs_keep_unrelated_generations_and_honour_external_expressions() {
        let mut sh = Sheet::new("rules");
        sh.cf.blocks.push(cf::CfBlock {
            ranges: vec![(1, 2, 4, 2), (3, 5, 7, 5)],
            rules: vec![cf::CfRule {
                kind: cf::CfKind::Text {
                    contains: "X".into(),
                    dxf: 0,
                },
                stop: true,
                priority: 1,
            }],
            pivot: false,
        });
        sh.cf.dxfs.push(cf::Dxf {
            fill: Some([1, 2, 3]),
            ..Default::default()
        });
        sh.set(
            3,
            5,
            Cell {
                value: Value::Text("X".into()),
                formula: None,
            },
        );
        let mut rules = Rules::default();
        let mut stats = cf::CfStats::default();
        assert!(rules.refresh(&sh, DateSystem::default(), (1, 1), true, &mut stats));
        let gen0 = rules.generation;
        assert!(!rules.refresh(&sh, DateSystem::default(), (2, 3), true, &mut stats));
        assert_eq!(rules.generation, gen0);
        let row = rules.index.row(&sh.cf, 3);
        assert_eq!(row.overlay_at(&stats, &sh, 5, |_, _, _| false).fill, Some([1, 2, 3]));
        assert!(row.overlay_at(&stats, &sh, 4, |_, _, _| false).is_empty());
        sh.cf.blocks[0].rules[0].kind = cf::CfKind::Expr {
            formula: "Other!B3".into(),
            dxf: 0,
        };
        assert!(rules.refresh(&sh, DateSystem::default(), (4, 3), false, &mut stats));
        assert!(rules.refresh(&sh, DateSystem::default(), (5, 3), false, &mut stats));
    }

    #[test]
    fn full_column_width_paste_uses_copy_time_dimensions_and_late_column_locks() {
        let _env = crate::test_env::TestEnv::new("full-column-widths");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let rect = (0, 0, 1_048_575, 2);
        app.wb.sheets[0].cols.set_many([(0, 74.0), (1, 90.0), (2, 66.0)]);
        let range = Arc::new(office_clipboard::delayed::Range::new(&app.wb, 0, rect));
        app.clipboard.clip = Some(Clip {
            sheet: 0,
            rect,
            deferred: Some(range),
            cells: vec![],
            merges: vec![],
            source_rows: None,
            source_cols: None,
            cut: false,
        });
        app.wb.sheets[0].cols.set(1, 160.0);
        app.dialogs.cell_sheet.ps_kind = 5;
        app.sel = (80, 6);
        app.paste_special_apply_text(&ctx, None);
        assert_eq!(
            (6..=8)
                .map(|c| app.wb.sheets[0].cols.size(c))
                .collect::<Vec<_>>(),
            vec![74.0, 90.0, 66.0]
        );
        app.sel = (0, 9);
        app.doc.collab.locks.request(0, 999_999, 10, 2, "peer", app.lock_now());
        app.paste_special_apply_text(&ctx, None);
        assert!(app.status.contains("peer"), "{}", app.status);
        assert_eq!(app.wb.sheets[0].cols.size(9), app.wb.sheets[0].cols.size(12));
    }

    #[test]
    fn shared_cell_borders_deduplicate_and_merge_collinear_runs() {
        let mut builder = QuadrantBorderBuilder::default();
        let thin = Border {
            style: 1,
            color: [0, 0, 0],
        };
        let all_thin = [thin; 4];
        // 10 个水平相邻格：上下边应各自合并为 1 条连续实线（4 顶点），中间 9 条垂直共享边各自只画 1 次
        for c in 0..10 {
            let x = c as f32 * 72.0;
            let rect = Rect::from_min_size(Pos2::new(x, 0.0), Vec2::new(72.0, 20.0));
            builder.add_cell_borders(rect, &all_thin);
        }
        let mesh = builder.finish().expect("non-empty border mesh");
        // 2 merged horizontal spans + 11 unique vertical edges = 13 quads = 52 vertices (vs 40 edges = 160 before!)
        assert_eq!(mesh.vertices.len(), 13 * 4);
    }

    #[test]
    fn merged_span_partial_overlap_splits_intervals_by_rank() {
        let mut builder = QuadrantBorderBuilder::default();
        let none = Border::default();
        let thin = Border { style: 1, color: [0, 0, 0] };
        let thick_red = Border { style: 3, color: [200, 20, 20] };
        // Merged span on left covering y=0..60 with right border = thin
        builder.add_cell_borders(
            Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(72.0, 60.0)),
            &[none, thin, none, none],
        );
        // Neighbor on right covering only top third y=0..20 with left border = thick_red
        builder.add_cell_borders(
            Rect::from_min_max(Pos2::new(72.0, 0.0), Pos2::new(144.0, 20.0)),
            &[thick_red, none, none, none],
        );
        let mesh = builder.finish().expect("split border mesh");
        // Must emit exactly 2 non-overlapping quads: [0..20 thick_red] + [20..60 thin] = 8 vertices.
        assert_eq!(mesh.vertices.len(), 8);
        assert_eq!(mesh.vertices[0].color, Color32::from_rgb(200, 20, 20));
    }

    #[test]
    fn dense_grid_probe_reports_tessellated_meshes_and_triangles() {
        let _env = crate::test_env::TestEnv::new("grid-mesh-probe");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        crate::install_fonts(&ctx);
        let mut st = app.wb.styles.get(0).clone();
        st.fill = Some([215, 230, 245]);
        let style = app.wb.styles.intern(st);
        for r in 0..36 {
            for c in 0..14 {
                app.wb.sheets[0].set(
                    r,
                    c,
                    Cell {
                        value: Value::Text("abc".into()),
                        formula: None,
                    },
                );
                if (r + c) % 2 == 0 {
                    app.wb.sheets[0].set_style(r, c, style);
                }
            }
        }
        for frame in 0..5 {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1200.0, 800.0),
                )),
                ..Default::default()
            };
            let start = std::time::Instant::now();
            let output = ctx.run(raw, |ctx| {
                egui::CentralPanel::default()
                    .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
            });
            let build = start.elapsed();
            let now = std::time::Instant::now();
            let meshes = ctx.tessellate(output.shapes, output.pixels_per_point);
            let tess = now.elapsed();
            let triangles: usize = meshes
                .iter()
                .map(|m| match &m.primitive {
                    egui::epaint::Primitive::Mesh(m) => m.indices.len() / 3,
                    _ => 0,
                })
                .sum();
            if frame == 4 {
                eprintln!(
                    "grid 1200x800, 36x14 filled cells: build={build:?} tessellation={tess:?}, meshes={}, triangles={triangles}",
                    meshes.len()
                );
                assert!(
                    triangles > 100 && meshes.len() < 250,
                    "short fitting text should batch across cells"
                );
            }
        }
    }

    #[test]
    fn million_hidden_rows_navigation_and_jump_edge_stay_exact() {
        let _env = crate::test_env::TestEnv::new("million-hidden-nav");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.interaction.last_view = egui::vec2(1000.0, 720.0);
        {
            let sh = app.wb.sheet_mut(0);
            sh.rows.set_many((1..=600_000).map(|r| (r, 0.0)));
            sh.set(
                0,
                0,
                Cell {
                    value: Value::Text("hdr".into()),
                    formula: None,
                },
            );
            sh.set(
                600_001,
                0,
                Cell {
                    value: Value::Number(1.0),
                    formula: None,
                },
            );
            sh.set(
                600_002,
                0,
                Cell {
                    value: Value::Number(2.0),
                    formula: None,
                },
            );
            sh.set(
                950_000,
                0,
                Cell {
                    value: Value::Text("tail".into()),
                    formula: None,
                },
            );
        }
        assert_eq!(app.next_visible_row(0, true), 600_001);
        assert_eq!(app.next_visible_row(600_001, false), 0);
        assert!(
            app.visible_page_rows() > 10,
            "600k hidden rows must not starve visible_page_rows guard to 1"
        );

        app.sel = (0, 0);
        assert_eq!(app.jump_edge(1, 0), (600_002, 0));
        app.sel = (600_002, 0);
        assert_eq!(app.jump_edge(1, 0), (950_000, 0));
        app.sel = (950_000, 0);
        assert_eq!(app.jump_edge(1, 0), (1_048_575, 0));
        app.sel = (1_048_575, 0);
        assert_eq!(app.jump_edge(-1, 0), (950_000, 0));
    }

    #[test]
    fn sparse_protection_queries_full_sheet_without_200k_false_positive() {
        let _env = crate::test_env::TestEnv::new("sparse-prot-lock");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let mut unlocked_st = app.wb.styles.get(0).clone();
        unlocked_st.locked = false;
        let unlocked_sid = app.wb.styles.intern(unlocked_st);
        let locked_sid = 0u16;
        {
            let sh = app.wb.sheet_mut(0);
            sh.col_styles.insert(1, unlocked_sid);
            let mut prot = sheetcore::protection::SheetProtection::new_with_password("pw");
            prot.perms.select_locked = false;
            prot.perms.select_unlocked = true;
            sh.protection = Some(prot);
        }
        assert!(
            !app.rect_sel_blocked((0, 1), (1_048_575, 1)),
            "1M-row unlocked column B must be selectable without 200k false positive"
        );
        assert!(!app.rects_have_locked(&[(0, 1, 1_048_575, 1)]));

        app.wb.sheet_mut(0).set_style(500_000, 1, locked_sid);
        assert!(app.rect_sel_blocked((0, 1), (1_048_575, 1)));
        assert!(app.rects_have_locked(&[(0, 1, 1_048_575, 1)]));
    }

    #[test]
    fn autofit_col_scans_past_row_5000_and_skips_merges() {
        let _env = crate::test_env::TestEnv::new("autofit-million");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        crate::install_fonts(&ctx);
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(
                0,
                0,
                Cell {
                    value: Value::Text("A".into()),
                    formula: None,
                },
            );
            sh.set(
                25_000,
                0,
                Cell {
                    value: Value::Text("Order-2026-华东大区超长汇总行-超过五千行不截断".into()),
                    formula: None,
                },
            );
            sh.set(
                10,
                1,
                Cell {
                    value: Value::Text("超长合并横幅不应撑开B列宽度测试文本".into()),
                    formula: None,
                },
            );
            sh.merges.push((10, 1, 10, 3));
        }
        app.autofit_col(&ctx, 0);
        app.autofit_col(&ctx, 1);
        assert!(
            app.wb.sheet(0).cols.size(0) > 220.0,
            "row 25000 wide string must be measured by autofit_col"
        );
        assert_eq!(app.wb.sheet(0).cols.size(1), 72.0);
    }

    #[test]
    fn retained_viewport_cache_reuses_recording_on_selection_move_and_invalidates_on_edit() {
        let _env = crate::test_env::TestEnv::new("retained-viewport-hit");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        crate::install_fonts(&ctx);
        app.wb.sheet_mut(0).set(
            2,
            2,
            Cell {
                value: Value::Text("cached".into()),
                formula: None,
            },
        );
        let run_frame = |app: &mut SheetApp| {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1000.0, 700.0),
                )),
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| {
                egui::CentralPanel::default()
                    .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
            });
        };
        run_frame(&mut app);
        let key1 = app
            .caches.cf_inputs
            .grid
            .viewport
            .key
            .clone()
            .expect("viewport cached");
        app.sel = (5, 3);
        app.sel_end = (8, 5);
        run_frame(&mut app);
        let key2 = app
            .caches.cf_inputs
            .grid
            .viewport
            .key
            .clone()
            .expect("viewport cached");
        assert!(
            key1 == key2,
            "moving selection without scrolling or editing must reuse Tier-2 viewport cache"
        );

        app.wb.sheet_mut(0).set(
            2,
            2,
            Cell {
                value: Value::Text("updated".into()),
                formula: None,
            },
        );
        run_frame(&mut app);
        let key3 = app
            .caches.cf_inputs
            .grid
            .viewport
            .key
            .clone()
            .expect("viewport cached");
        assert!(key2 != key3, "cell mutation must invalidate viewport key");
    }

    #[test]
    fn filter_toggle_and_page_setup_invalidate_viewport_cache_immediately() {
        let _env = crate::test_env::TestEnv::new("filter-and-page-vp-key");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        crate::install_fonts(&ctx);
        for r in 0..=4u32 {
            app.wb.sheet_mut(0).set(
                r,
                0,
                Cell {
                    value: Value::Text(format!("R{r}").into()),
                    formula: None,
                },
            );
        }
        let run_frame = |app: &mut SheetApp| {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1000.0, 700.0),
                )),
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| {
                egui::CentralPanel::default()
                    .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
            });
        };

        run_frame(&mut app);
        let k_before_filter = app.caches.cf_inputs.grid.viewport.key.clone().unwrap();
        let shapes_before: usize = app
            .caches.cf_inputs
            .grid
            .viewport
            .body_batches
            .iter()
            .map(|(_, s)| s.len())
            .sum();

        app.sel = (0, 0);
        app.start_filter();
        run_frame(&mut app);
        let k_after_filter = app.caches.cf_inputs.grid.viewport.key.clone().unwrap();
        let shapes_after: usize = app
            .caches.cf_inputs
            .grid
            .viewport
            .body_batches
            .iter()
            .map(|(_, s)| s.len())
            .sum();
        assert!(
            k_before_filter != k_after_filter && shapes_after > shapes_before,
            "enabling AutoFilter must invalidate ViewportCacheKey and record funnel arrow"
        );

        // Page Layout mode (`view_mode = 2`): mutating `sh.page` without bumping `doc_gen` must invalidate viewport key
        app.doc.view.view_mode = 2;
        run_frame(&mut app);
        let k_portrait = app.caches.cf_inputs.grid.viewport.key.clone().unwrap();
        app.wb.sheet_mut(0).page.landscape = !app.wb.sheet(0).page.landscape;
        run_frame(&mut app);
        let k_landscape = app.caches.cf_inputs.grid.viewport.key.clone().unwrap();
        assert!(
            k_portrait != k_landscape,
            "page setup mutation in page_mode must invalidate ViewportCacheKey"
        );
    }

    #[test]
    fn table_attribute_flip_and_cross_sheet_sparkline_invalidate_caches() {
        let _env = crate::test_env::TestEnv::new("table-and-spark-key");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        crate::install_fonts(&ctx);
        app.wb.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Text("Col1".into()),
                formula: None,
            },
        );
        app.wb.sheet_mut(0).tables.push(sheetcore::table::Table {
            name: "T1".into(),
            display: "T1".into(),
            range: (0, 0, 3, 1),
            columns: vec!["Col1".into(), "Col2".into()],
            column_ids: vec![1, 2],
            header_row: true,
            totals_row: false,
            ..Default::default()
        });
        let run_frame = |app: &mut SheetApp| {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(900.0, 600.0),
                )),
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| {
                egui::CentralPanel::default()
                    .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
            });
        };
        run_frame(&mut app);
        let k1 = app.caches.cf_inputs.grid.viewport.key.clone().unwrap();
        // Flip header_row in-place without changing tables.len() or doc_gen
        app.wb.sheet_mut(0).tables[0].header_row = false;
        run_frame(&mut app);
        let k2 = app.caches.cf_inputs.grid.viewport.key.clone().unwrap();
        assert!(
            k1.cell_epoch != k2.cell_epoch,
            "in-place table header_row flip must invalidate CellCacheEpoch"
        );

        // Cross-sheet sparkline invalidation when source sheet cells change without touching anchor sheet
        let mut src = Sheet::new("SparkSrc");
        src.set(
            0,
            0,
            Cell {
                value: Value::Number(10.0),
                formula: None,
            },
        );
        src.set(
            0,
            1,
            Cell {
                value: Value::Number(20.0),
                formula: None,
            },
        );
        app.wb.sheets.push(src);
        let sp = sheetcore::sparkline::Sparkline {
            r: 1,
            c: 1,
            source_sheet: Some("SparkSrc".into()),
            rect: (0, 0, 0, 1),
            ..Default::default()
        };
        let v1 = app
            .caches.cf_inputs
            .sparks
            .get_or_load(&app.wb, 0, app.doc_gen, app.workspace.wb_epoch, &sp);
        assert_eq!(&*v1, &[Some(10.0), Some(20.0)]);

        app.wb.sheets[1].set(
            0,
            1,
            Cell {
                value: Value::Number(99.0),
                formula: None,
            },
        );
        let v2 = app
            .caches.cf_inputs
            .sparks
            .get_or_load(&app.wb, 0, app.doc_gen, app.workspace.wb_epoch, &sp);
        assert_eq!(
            &*v2,
            &[Some(10.0), Some(99.0)],
            "SparkCache must detect cell_version change on cross-sheet source_sheet"
        );
    }

    #[test]
    fn chart_shape_cache_reuses_arc_and_compare_pane_persists_rules() {
        let _env = crate::test_env::TestEnv::new("chart-and-compare-cache");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        crate::install_fonts(&ctx);
        app.wb.sheet_mut(0).charts.push(sheetcore::charts::Chart {
            kind: sheetcore::charts::ChartKind::Line,
            title: "PerfChart".into(),
            series: vec![sheetcore::charts::Series {
                name: "S1".into(),
                cats: vec!["A".into(), "B".into(), "C".into()],
                vals: vec![1.0, 5.0, 3.0],
                ..Default::default()
            }],
            legend: true,
            anchor: (1, 1, 12, 6),
            legend_pos: "r".into(),
            ..Default::default()
        });
        let run_frame = |app: &mut SheetApp| {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1000.0, 700.0),
                )),
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| {
                egui::CentralPanel::default()
                    .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
            });
        };
        run_frame(&mut app);
        let (ptr1, screen_ptr1) = app
            .caches.cf_inputs
            .charts
            .values()
            .next()
            .map(|entry| {
                (
                    Arc::as_ptr(&entry.local) as *const Shape as usize,
                    entry
                        .screen
                        .as_ref()
                        .map(|(_, s)| Arc::as_ptr(s) as *const Shape as usize),
                )
            })
            .expect("chart shapes cached");
        let fp_before = app.caches.cf_inputs.chart_fp_computations;
        let trans_before = app.caches.cf_inputs.chart_screen_translations;
        app.sel = (4, 4);
        run_frame(&mut app);
        let (ptr2, screen_ptr2) = app
            .caches.cf_inputs
            .charts
            .values()
            .next()
            .map(|entry| {
                (
                    Arc::as_ptr(&entry.local) as *const Shape as usize,
                    entry
                        .screen
                        .as_ref()
                        .map(|(_, s)| Arc::as_ptr(s) as *const Shape as usize),
                )
            })
            .expect("chart shapes still cached");
        assert_eq!(ptr1, ptr2, "chart shape Arc must be reused on hover/selection frames");
        assert_eq!(
            screen_ptr1, screen_ptr2,
            "screen-space chart shape Arc must be reused on hover/selection frames"
        );
        assert_eq!(
            app.caches.cf_inputs.chart_fp_computations, fp_before,
            "hover/selection frame must skip single_chart_fingerprint"
        );
        assert_eq!(
            app.caches.cf_inputs.chart_screen_translations, trans_before,
            "hover/selection frame must skip screen re-translation"
        );

        app.doc.compare.compare = Some((Box::new(Workbook::new_blank()), 0, egui::Vec2::ZERO));
        let run_compare = |app: &mut SheetApp| {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1000.0, 700.0),
                )),
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| {
                egui::CentralPanel::default()
                    .show(ctx, |ui| app.draw_compare_pane(ui, ctx));
            });
        };
        run_compare(&mut app);
        let cmp_ptr1 = app
            .caches.normal_page_breaks
            .compare_cf_inputs
            .as_ref()
            .map(|b| &**b as *const Rules as usize)
            .expect("compare Rules persisted");
        run_compare(&mut app);
        let cmp_ptr2 = app
            .caches.normal_page_breaks
            .compare_cf_inputs
            .as_ref()
            .map(|b| &**b as *const Rules as usize)
            .expect("compare Rules still persisted");
        assert_eq!(cmp_ptr1, cmp_ptr2, "draw_compare_pane must reuse persistent Rules");
    }

    #[test]
    fn current_region_fast_handles_sparse_anchor_column_over_200k_cells() {
        let mut sh = Sheet::new("LargeSparseAnchor");
        for r in 0..210_000u32 {
            sh.set(
                r,
                3,
                Cell {
                    value: Value::Number(r as f64),
                    formula: None,
                },
            );
        }
        sh.set(
            0,
            4,
            Cell {
                value: Value::Text("Mid".into()),
                formula: None,
            },
        );
        sh.set(
            0,
            5,
            Cell {
                value: Value::Text("SparseNote".into()),
                formula: None,
            },
        );
        assert!(sh.len() > 200_000);
        let start = std::time::Instant::now();
        let region = SheetApp::current_region_fast(&sh, 0, 5);
        let elapsed = start.elapsed();
        assert_eq!(region, (0, 3, 209_999, 5));
        assert!(
            elapsed.as_millis() < 1500,
            "current_region_fast took {elapsed:?} on >200k sheet with sparse anchor col"
        );
    }

    #[test]
    fn chart_shapes_reuses_arc_across_scroll_and_unrelated_doc_gen() {
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut sh = Sheet::new("ChartScroll");
        let ch = sheetcore::charts::Chart {
            kind: sheetcore::charts::ChartKind::Line,
            title: "Scroll Reuse".into(),
            series: vec![sheetcore::charts::Series {
                name: "S1".into(),
                cats: vec!["A".into(), "B".into(), "C".into()],
                vals: vec![10.0, 25.0, 18.0],
                ..Default::default()
            }],
            legend: true,
            anchor: (1, 1, 10, 6),
            legend_pos: "r".into(),
            part: "xl/charts/chart1.xml".into(),
            drawing: "xl/drawings/drawing1.xml".into(),
            axis_x: "X".into(),
            axis_y: "Y".into(),
            ..Default::default()
        };
        sh.charts.push(ch);

        let mut rules = Rules::default();
        let fonts_gen = crate::system_fonts::generation();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))),
            ..Default::default()
        };
        let mut keep_a2: Option<Arc<[Shape]>> = None;
        let mut a4_out: Option<Arc<[Shape]>> = None;
        let _ = ctx.run(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let painter = ui.painter();
                let r1 = egui::Rect::from_min_size(egui::pos2(40.0, 50.0), egui::vec2(320.0, 200.0));
                let r2 = egui::Rect::from_min_size(egui::pos2(120.0, 260.0), egui::vec2(320.0, 200.0));
                let r3 = egui::Rect::from_min_size(egui::pos2(120.0, 260.0), egui::vec2(360.0, 200.0));
                let a1 = rules.chart_shapes(painter, &sh, 1, 0, fonts_gen, 0, r1, &sh.charts[0]);
                // Scrolling position + unrelated doc_gen increment must still hit local-coords cache.
                let a2 = rules.chart_shapes(painter, &sh, 99, 0, fonts_gen, 0, r2, &sh.charts[0]);
                // Resizing width must miss and rebuild.
                let a3 = rules.chart_shapes(painter, &sh, 99, 0, fonts_gen, 0, r3, &sh.charts[0]);
                assert!(Arc::ptr_eq(&a1, &a2), "chart shapes must reuse Arc across scroll and unrelated doc_gen");
                assert!(!Arc::ptr_eq(&a2, &a3), "chart shapes must rebuild when chart dimensions change");
                keep_a2 = Some(a2);
            });
        });

        // Mutating chart title must invalidate charts_epoch even at the same size.
        sh.charts[0].title = "Updated Title".into();
        let raw2 = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))),
            ..Default::default()
        };
        let _ = ctx.run(raw2, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let r2 = egui::Rect::from_min_size(egui::pos2(120.0, 260.0), egui::vec2(320.0, 200.0));
                a4_out = Some(rules.chart_shapes(ui.painter(), &sh, 99, 0, fonts_gen, 0, r2, &sh.charts[0]));
            });
        });
        let a2 = keep_a2.unwrap();
        let a4 = a4_out.unwrap();
        assert!(!Arc::ptr_eq(&a2, &a4), "chart title change must invalidate cached chart shapes");
    }

    #[test]
    fn chart_shapes_quantizes_rkey_so_scroll_float_jitter_never_thrashes_cache() {
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut sh = Sheet::new("ChartJitter");
        sh.charts.push(sheetcore::charts::Chart {
            kind: sheetcore::charts::ChartKind::Line,
            title: "Jitter".into(),
            series: vec![sheetcore::charts::Series {
                name: "S1".into(),
                cats: vec!["A".into(), "B".into()],
                vals: vec![1.0, 2.0],
                ..Default::default()
            }],
            anchor: (1, 1, 8, 5),
            ..Default::default()
        });

        let mut rules = Rules::default();
        let fonts_gen = crate::system_fonts::generation();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            ..Default::default()
        };
        let _ = ctx.run(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let painter = ui.painter();
                let r_base =
                    egui::Rect::from_min_size(egui::pos2(40.0, 50.0), egui::vec2(320.0, 200.0));
                let a_base =
                    rules.chart_shapes(painter, &sh, 1, 0, fonts_gen, 0, r_base, &sh.charts[0]);

                // ±1 ULP and sub-quarter-point float jitter produced by `max - min` across scroll
                // offsets must hit the exact same quantized `rkey` without rebuilding.
                let w_ulp_plus = f32::from_bits(320.0_f32.to_bits() + 1);
                let h_ulp_minus = f32::from_bits(200.0_f32.to_bits() - 1);
                let r_ulp = egui::Rect::from_min_size(
                    egui::pos2(12_345.3, 67_890.7),
                    egui::vec2(w_ulp_plus, h_ulp_minus),
                );
                let r_scroll_subpx = egui::Rect::from_min_max(
                    egui::pos2(10_000.3, 20_000.7),
                    egui::pos2(10_320.305, 20_200.695),
                );
                let a_ulp =
                    rules.chart_shapes(painter, &sh, 1, 0, fonts_gen, 0, r_ulp, &sh.charts[0]);
                let a_subpx = rules.chart_shapes(
                    painter,
                    &sh,
                    1,
                    0,
                    fonts_gen,
                    0,
                    r_scroll_subpx,
                    &sh.charts[0],
                );
                assert!(
                    Arc::ptr_eq(&a_base, &a_ulp),
                    "±1 ULP width/height jitter must hit the cached chart Arc"
                );
                assert!(
                    Arc::ptr_eq(&a_base, &a_subpx),
                    "sub-0.25pt scroll jitter must hit the cached chart Arc"
                );
                assert_eq!(rules.charts.len(), 1, "scroll jitter must not thrash cache entries");

                // Real resize (>= 0.25pt) still gets a fresh cache key and rebuilds.
                let r_resized =
                    egui::Rect::from_min_size(egui::pos2(40.0, 50.0), egui::vec2(321.0, 200.0));
                let a_resized =
                    rules.chart_shapes(painter, &sh, 1, 0, fonts_gen, 0, r_resized, &sh.charts[0]);
                assert!(
                    !Arc::ptr_eq(&a_base, &a_resized),
                    "real chart resize must rebuild cached chart shapes"
                );
            });
        });
    }

    #[test]
    fn merge_closure_bounds_work_on_long_chains_in_both_directions() {
        let _env = crate::test_env::TestEnv::new("merge-closure-chain");
        for n in [2_000, 4_000, 8_000, 16_000] {
            let mut sh = Sheet::new("Chain");
            sh.merges = (0..n).map(|r| (r, r % 2, r + 1, r % 2)).collect();
            let mut cache = MergeCache::default();
            cache.ensure(&sh, 0, 0);
            let start = std::time::Instant::now();
            assert_eq!(cache.expand_rect_closure((0, 0, 0, 1)), (0, 0, n, 1));
            eprintln!("chain n={n} {:?}", start.elapsed());
            for row in [0, n / 2, n] {
                let mut visits = 0;
                assert_eq!(cache.expand_candidates((row, 0, row, 1), || visits += 1), (0, 0, n, 1));
                assert_eq!(visits, n, "each vertical link must be processed once");
            }
            sh.merges = (0..n).map(|c| (c % 2, c, c % 2, c + 1)).collect();
            cache.ensure(&sh, 0, 0);
            for col in [0, n / 2, n] {
                let mut visits = 0;
                assert_eq!(cache.expand_candidates((0, col, 1, col), || visits += 1), (0, 0, 1, n));
                assert!(visits <= 2 * n);
            }
        }
    }

    #[test]
    fn merge_closure_matches_fixed_point_for_cold_and_cached_selections() {
        let _env = crate::test_env::TestEnv::new("merge-closure-oracle");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        let mut cache = MergeCache::default();
        // Include a tall, unrelated merge which makes the prefix row bound conservative.
        let sh = app.wb.sheet_mut(0);
        sh.merges = vec![
            (0, 18, 20, 18), (0, 2, 1, 4), (3, 2, 5, 2), (1, 5, 6, 6),
            (6, 3, 8, 4), (9, 4, 11, 8), (5, 8, 8, 9), (0, 9, 4, 10),
            (4, 0, 4, 1), (2, 7, 2, 8), (10, 0, 10, 2),
        ].into();
        cache.ensure(sh, 0, 0);
        let oracle = |mut q: MergeRect| loop {
            let old = q;
            for &(a, b, c, d) in app.wb.sheet(0).merges.iter() {
                if a <= q.2 && c >= q.0 && b <= q.3 && d >= q.1 {
                    q = (q.0.min(a), q.1.min(b), q.2.max(c), q.3.max(d));
                }
            }
            if q == old {
                break q;
            }
        };
        for r in 0..13 {
            for c in 0..13 {
                for (h, w) in [(0, 0), (1, 3), (5, 0), (1, 1)] {
                    let q = (r, c, r + h, c + w);
                    let expected = oracle(q);
                    assert_eq!(cache.expand_rect_closure(q), expected, "{q:?}");
                    assert_eq!(app.expand_merge_closure_rect(q), expected, "cold {q:?}");
                }
            }
        }
        for axis in [(0, 3, sheetcore::sync::MAX_ROWS - 1, 3), (3, 0, 3, sheetcore::sync::MAX_COLS - 1)] {
            assert_eq!(cache.expand_rect_closure(axis), axis);
            assert_eq!(app.expand_merge_closure_rect(axis), axis);
        }
    }

    #[test]
    fn merge_cache_max_col_and_has_overlap_match_linear_scan() {
        let mut sh = Sheet::new("Merges");
        sh.merges.push((2, 3, 4, 6));
        sh.merges.push((10, 1, 12, 15));
        let mut cache = MergeCache::default();
        cache.ensure(&sh, 0, 0);
        assert_eq!(cache.max_col(), 15);
        assert!(cache.has_overlap(3, 5, 5, 7));
        assert!(!cache.has_overlap(0, 0, 1, 2));
        assert!(cache.has_overlap(11, 0, 11, 2));
        assert!(!cache.has_overlap(5, 0, 9, 20));
    }

    #[test]
    fn merged_title_line_breaks_follow_wrap_in_grid_and_print_view() {
        use sheetcore::richtext::RichRun;

        let _env = crate::test_env::TestEnv::new("merged-title-line-breaks");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let source = "Sample Textiles\r\nSales";
        for row in 0..4 {
            let mut style = app.wb.styles.get(0).clone();
            style.wrap = row % 2 == 1;
            style.halign = 2;
            let sid = app.wb.styles.intern(style);
            let sheet = &mut app.wb.sheets[0];
            sheet.merges.push((row, 0, row, 3));
            sheet.rows.set(row, 52.0);
            sheet.set(row, 0, Cell { value: Value::Text(source.into()), formula: None });
            sheet.set_style(row, 0, sid);
            if row >= 2 {
                let mut last = RichRun::plain("\nSales");
                last.italic = true;
                sheet.rich.insert((row, 0), vec![RichRun::plain("Sample Textiles\r"), last]);
            }
        }
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(760.0, 420.0))),
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
        });

        let sheet = &app.wb.sheets[0];
        for row in 0..4 {
            let expected = if row % 2 == 1 { "Sample Textiles \nSales" } else { "Sample Textiles  Sales" };
            let galley = match &app.caches.cf_inputs.grid.cells[&(row, 0)].text {
                PreparedText::Single { galley, .. } | PreparedText::Multiline { galley, .. }
                | PreparedText::Rich { galley, .. } => galley,
                _ => panic!("missing title at row {row}"),
            };
            assert_eq!(galley.text(), expected);
            assert_eq!(galley.rows.len(), 1 + (row % 2) as usize);
            let view = sheetcore::display::view_at(&app.wb, sheet, row, 0, None).unwrap();
            assert_eq!(view.text, expected);
            if row >= 2 {
                assert!(galley.job.sections.last().unwrap().format.italics);
                assert_eq!(view.rich_runs.unwrap()[1].text, &expected["Sample Textiles ".len()..]);
                assert_eq!(sheet.rich[&(row, 0)][1].text, "\nSales");
            }
            assert_eq!(sheet.value(row, 0), Value::Text(source.into()));
        }
    }

    #[test]
    fn narrow_financial_cells_hide_the_entire_amount_and_transformed_text_keeps_italics() {
        let _env = crate::test_env::TestEnv::new("grid-financial-overflow");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let wb = &mut app.wb;
        wb.sheets[0].cols.set(0, 25.0);
        wb.sheets[0].cols.set(1, 240.0);
        for (r, shrink, wrap, format) in [
            (0, false, false, "$* #,##0.00"),
            (1, true, false, "0.00"),
            (2, false, true, "0.00"),
        ] {
            let mut st = wb.styles.get(0).clone();
            st.format = format.into();
            st.shrink_to_fit = shrink;
            st.wrap = wrap;
            let sid = wb.styles.intern(st);
            for c in 0..2 {
                wb.sheets[0].set(r, c, Cell { value: Value::Number(987654321.25), formula: None });
                wb.sheets[0].set_style(r, c, sid);
            }
        }
        for (r, vertical) in [(3, true), (4, false)] {
            let mut st = wb.styles.get(0).clone();
            st.vertical_text = vertical;
            st.halign = if vertical { 0 } else { 5 };
            st.italic = true;
            let sid = wb.styles.intern(st);
            wb.sheets[0].set(r, 1, Cell { value: Value::Text("AB".into()), formula: None });
            wb.sheets[0].set_style(r, 1, sid);
        }
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(760.0, 420.0))),
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
        });
        let cells = &app.caches.cf_inputs.grid.cells;
        for r in 0..3 {
            let number = |col| match &cells[&(r, col)].text {
                PreparedText::Accounting { right: Some(g), .. } | PreparedText::Single { galley: g, .. } => g.text(),
                _ => panic!("unexpected numeric layout"),
            };
            assert!(!number(0).is_empty() && number(0).chars().all(|c| c == '#'));
            assert!(number(1).ends_with(".25"), "{}", number(1));
        }
        for r in [3, 4] {
            let chars = match &cells[&(r, 1)].text {
                PreparedText::Vertical { chars, .. } | PreparedText::Distributed { chars, .. } => chars,
                _ => panic!("expected per-character layout"),
            };
            assert_eq!(chars.len(), 2);
            assert!(chars.iter().all(|(_, _, g)| g.job.sections[0].format.italics));
        }
    }

    #[test]
    fn retained_grid_uses_the_current_font_atlas_after_dpi_or_font_changes() {
        let _env = crate::test_env::TestEnv::new("grid-font-atlas");
        let ctx = egui::Context::default();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        app.wb.sheets[0].set(1, 0, Cell { value: Value::Text("金额".into()), formula: None });

        let draw = |app: &mut crate::SheetApp, ppp: f32| {
            let mut input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(760.0, 420.0))),
                ..Default::default()
            };
            input.viewports.get_mut(&egui::ViewportId::ROOT).unwrap().native_pixels_per_point = Some(ppp);
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
            });
            let cell = &app.caches.cf_inputs.grid.cells[&(1, 0)];
            let PreparedText::Single { galley, .. } = &cell.text else { panic!("expected a single text run") };
            galley.clone()
        };
        let first = draw(&mut app, 1.0);
        let scaled = draw(&mut app, 1.5);
        assert!(!Arc::ptr_eq(&first, &scaled));
        assert_eq!(scaled.pixels_per_point, 1.5);
        assert!(Arc::ptr_eq(&scaled, &draw(&mut app, 1.5)));

        // A new definition set also creates a new atlas at an unchanged DPI.
        let mut definitions = ctx.fonts(|fonts| fonts.lock().fonts.definitions().clone());
        let family = definitions.families[&egui::FontFamily::Proportional].clone();
        definitions.families.insert(egui::FontFamily::Name("test-alias".into()), family);
        ctx.set_fonts(definitions);
        let reinstalled = draw(&mut app, 1.5);
        assert!(!Arc::ptr_eq(&scaled, &reinstalled));
        assert!(Arc::ptr_eq(&reinstalled, &draw(&mut app, 1.5)));
    }

    #[test]
    fn retained_snapshot_compares_formula_and_exact_result() {
        let _env = crate::test_env::TestEnv::new("retained-snapshot");
        let number = Cell { value: Value::Number(0.0), formula: None };
        let text = Cell { value: Value::Text("001".into()), formula: None };
        let formula = Cell { value: Value::Number(0.0), formula: Some("=A1-A1".into()) };
        let recalculated = Cell { value: Value::Number(1.0), ..formula.clone() };
        let rewritten = Cell { formula: Some("=B1-B1".into()), ..formula.clone() };

        assert!(cell_snapshot_matches(None, None));
        assert!(!cell_snapshot_matches(Some(&number), None));
        assert!(!cell_snapshot_matches(None, Some(CellView::Number(0.0))));
        assert!(cell_snapshot_matches(Some(&number), Some(CellView::Number(0.0))));
        assert!(!cell_snapshot_matches(Some(&number), Some(CellView::Number(-0.0))));
        assert!(cell_snapshot_matches(Some(&text), Some(CellView::Value(&text.value))));
        let edited = Value::Text("1".into());
        assert!(!cell_snapshot_matches(Some(&text), Some(CellView::Value(&edited))));
        assert!(cell_snapshot_matches(Some(&formula), Some(CellView::Cell(&formula))));
        assert!(!cell_snapshot_matches(Some(&formula), Some(CellView::Number(0.0))));
        assert!(!cell_snapshot_matches(Some(&formula), Some(CellView::Cell(&recalculated))));
        assert!(!cell_snapshot_matches(Some(&formula), Some(CellView::Cell(&rewritten))));

        let mut sh = Sheet::new("Shared");
        assert_eq!(sh.fill_formula_column(1, 0, 64, 0, 0, "=A1+1", false), 64);
        let view = sh.get_view(42, 1);
        assert!(matches!(view, Some(CellView::Shared { .. })));
        let snapshot = Cell { value: Value::Empty, formula: Some("=A43+1".into()) };
        assert!(cell_snapshot_matches(Some(&snapshot), view));
        assert!(!cell_snapshot_matches(Some(&snapshot), sh.get_view(43, 1)));
    }

    #[test]
    fn retained_grid_cache_preserves_unaffected_cells_across_single_cell_edit() {
        let mut sh = Sheet::new("Retained");
        sh.set(0, 0, Cell { value: Value::Number(1.0), formula: None });
        let v1 = sh.cell_version().clone();
        sh.set(2, 2, Cell { value: Value::Number(2.0), formula: None });
        let v2 = sh.cell_version().clone();

        let mut cache = RetainedGridCache::default();
        let epoch1 = CellCacheEpoch {
            sheet_id: sh.identity,
            doc_uid: 1,
            coord_epoch: 0,
            doc_gen: 1,
            cells: v1,
            style_rev: 0,
            styles_len: 1,
            cf_gen: 0,
            cols_rev: 0,
            rows_rev: 0,
            hidden_cols_rev: 0,
            font_zoom_bits: 1.0_f32.to_bits(),
            layout_zoom_bits: 1.0_f32.to_bits(),
            paint_scale_bits: 1.0_f32.to_bits(),
            show_formulas: false,
            text_spill: true,
            fonts_gen: 0,
            font_atlas: FontAtlasId::default(),
            tables_fp: 0,
            pivots_fp: 0,
            sparklines_len: 0,
            protected: false,
            date_system: sheetcore::model::DateSystem::D1900,
            theme: 0,
            tabular_nums: true,
            filter_fp: None,
        };
        cache.ensure_epoch(&epoch1);
        let mk = |rev: u64, dep: bool| PreparedCell {
            width_bits: 64.0_f32.to_bits(),
            height_bits: 20.0_f32.to_bits(),
            verified_rev: rev,
            style_id: 0,
            cf_overlay: None,
            cell_snap: Some(Cell { value: Value::Number(1.0), formula: None }),
            has_link: false,
            has_rich: false,
            depends_on_row_neighbors: dep,
            bg_fill: None,
            pattern: None,
            cf_bar: None,
            diagonal: None,
            borders: Default::default(),
            accounting_line: None,
            cf_icon: None,
            spark_idx: None,
            has_cell_image: false,
            text: PreparedText::Empty,
        };
        cache.cells.insert((0, 0), mk(cache.content_rev, false));
        cache.cells.insert((2, 2), mk(cache.content_rev, false));
        cache.cells.insert((2, 1), mk(cache.content_rev, true));
        cache.cells.insert((5, 5), mk(cache.content_rev, false));

        // Explicit dirty mark removes edited cell + row-dependent neighbor, keeps other rows.
        cache.mark_cells_dirty([(2, 2)]);
        assert!(!cache.cells.contains_key(&(2, 2)));
        assert!(!cache.cells.contains_key(&(2, 1)));
        assert!(cache.cells.contains_key(&(0, 0)));
        assert!(cache.cells.contains_key(&(5, 5)));

        // Content-only epoch bump preserves remaining entries and advances content_rev.
        let rev_before = cache.content_rev;
        let epoch2 = CellCacheEpoch { doc_gen: 2, cells: v2, ..epoch1.clone() };
        cache.ensure_epoch(&epoch2);
        assert!(cache.content_rev > rev_before);
        assert!(cache.cells.contains_key(&(0, 0)));
        assert!(cache.cells.contains_key(&(5, 5)));

        // Zoom/layout epoch change clears all prepared cells.
        let epoch3 = CellCacheEpoch { font_zoom_bits: 1.25_f32.to_bits(), ..epoch2 };
        cache.ensure_epoch(&epoch3);
        assert!(cache.cells.is_empty());
    }

    #[test]
    fn cf_worker_forget_respects_queue_order_and_rejects_late_results() {
        let _env = crate::test_env::TestEnv::new("cf-stats-retire");
        let ctx = egui::Context::default();
        let wb = Workbook::new_blank();
        let sh = wb.sheet(0);
        let mut worker = CfStatsWorker::new_detached();
        let drain = |w: &CfStatsWorker, cache: &mut CfStatsCache| {
            w.queue.0.lock().unwrap().drain_into(cache)
        };
        let mut cache = CfStatsCache::default();
        cache.for_sheet(10, sh.identity).counts.insert(0, 1);
        cache.for_sheet(10, sh.identity + 1).counts.insert(0, 2);
        cache.for_sheet(20, sh.identity).counts.insert(0, 3);

        // Closing another tab must not consume the pending result or its cached slices.
        assert!(worker.submit_with_wb(20, &wb, 0, false, false, &ctx));
        worker.forget_document(10);
        let job = drain(&worker, &mut cache).unwrap();
        assert_eq!(job.doc_uid, 20);
        assert!(!job.cancel.load(Ordering::Relaxed));
        assert_eq!(cache.sheets.len(), 1);
        assert_eq!(cache.for_sheet(20, sh.identity).counts[&0], 3);
        assert!(worker.in_flight.is_some());

        // The worker has already taken the job. Its cancel flag must flip and its reply channel
        // must close immediately, without relying on the next UI frame to dispose of a late result.
        worker.forget_document(20);
        assert!(
            job.cancel.load(Ordering::Relaxed),
            "forget_document on active doc must set cooperative cancel flag"
        );
        let late = CfStatsDone {
            sheet_id: job.sheet_id,
            cells: job.cells,
            cf: job.cf,
            stats: cf::CfStats::default(),
        };
        assert!(job.reply.send(late).is_err());
        assert!(worker.reply.is_none() && worker.in_flight.is_none());
        assert!(drain(&worker, &mut cache).is_none());
        assert!(cache.sheets.is_empty());

        assert!(worker.submit_with_wb(30, &wb, 0, false, false, &ctx));
        worker.forget_document(30);
        assert!(drain(&worker, &mut cache).is_none(), "queued job must be retired");
        assert!(worker.submit_with_wb(40, &wb, 0, false, false, &ctx));
        worker.forget_document(40);
        assert!(worker.submit_with_wb(50, &wb, 0, false, false, &ctx));
        assert_eq!(drain(&worker, &mut cache).unwrap().doc_uid, 50);
    }

    #[test]
    fn cf_stats_worker_reuses_slice_cache_across_refreshes() {
        let mut wb = Workbook::new_blank();
        let sh = wb.sheet_mut(0);
        for r in 0..20u32 {
            sh.set(r, 0, Cell { value: Value::Number((r + 1) as f64), formula: None });
        }
        sh.cf.blocks.push(sheetcore::cf::CfBlock {
            ranges: vec![(0, 0, 19, 0)],
            rules: vec![sheetcore::cf::CfRule {
                priority: 1,
                stop: false,
                kind: sheetcore::cf::CfKind::bar_default(
                    [99, 142, 198],
                    sheetcore::cf::Cfvo::min(),
                    sheetcore::cf::Cfvo::max(),
                ),
            }],
            pivot: false,
        });
        let mut worker = CfStatsWorker::new();
        let ctx = egui::Context::default();
        assert!(worker.submit_with_wb(1, &wb, 0, false, false, &ctx));
        let done1 = worker.reply.as_ref().unwrap().1
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("first cf stats job must finish");
        assert_eq!(done1.stats.ranges.get(&0), Some(&(1.0, 20.0)));

        // Second refresh on same sheet_id updates range incrementally while worker keeps per-sheet CfStats.
        wb.sheet_mut(0).set(19, 0, Cell { value: Value::Number(40.0), formula: None });
        assert!(worker.submit_with_wb(1, &wb, 0, false, false, &ctx));
        let done2 = worker.reply.as_ref().unwrap().1
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("second cf stats job must finish");
        assert_eq!(done2.stats.ranges.get(&0), Some(&(1.0, 40.0)));
    }

    #[test]
    fn galley_cache_retains_unaffected_cells_across_recalc_and_single_cell_style_edit() {
        let _env = crate::test_env::TestEnv::new("galley-retention-style-and-recalc");
        let ctx = egui::Context::default();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        for r in 0..10u32 {
            app.wb.sheet_mut(0).set(
                r,
                0,
                Cell {
                    value: Value::Number((r + 1) as f64),
                    formula: None,
                },
            );
        }
        let run_frame = |app: &mut crate::SheetApp| {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 500.0),
                )),
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| {
                egui::CentralPanel::default()
                    .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
            });
        };
        run_frame(&mut app);
        let before_count = app.caches.cf_inputs.grid.cells.len();
        assert!(before_count >= 10, "expected prepared cells cached");
        let a1_galley_ptr = match &app.caches.cf_inputs.grid.cells.get(&(0, 0)).unwrap().text {
            PreparedText::Single { galley: g, .. } => Arc::as_ptr(g) as usize,
            _ => panic!("expected single galley for A1"),
        };

        // 1. Simulate a background recalc tick (`cf_stats_gen = u64::MAX`) on a sheet with no CF rules.
        app.caches.cf_stats_gen = u64::MAX;
        app.doc_gen = app.doc_gen.wrapping_add(1);
        run_frame(&mut app);
        let after_recalc_ptr = match &app.caches.cf_inputs.grid.cells.get(&(0, 0)).unwrap().text {
            PreparedText::Single { galley: g, .. } => Arc::as_ptr(g) as usize,
            _ => panic!("expected A1 galley retained after no-CF recalc"),
        };
        assert_eq!(
            a1_galley_ptr, after_recalc_ptr,
            "recalc on no-CF sheet must not wipe unaffected PreparedCell galleys"
        );

        // 2. Apply a style change to cell B2 (1, 1) only: A1's galley must remain untouched while B2 updates!
        let mut bold_style = app.wb.styles.get(0).clone();
        bold_style.bold = true;
        let sid = app.wb.styles.intern(bold_style);
        app.wb.sheet_mut(0).set_style(1, 1, sid);
        app.doc_gen = app.doc_gen.wrapping_add(1);
        run_frame(&mut app);
        let after_style_ptr = match &app.caches.cf_inputs.grid.cells.get(&(0, 0)).unwrap().text {
            PreparedText::Single { galley: g, .. } => Arc::as_ptr(g) as usize,
            _ => panic!("expected A1 galley retained after B2 style edit"),
        };
        assert_eq!(
            a1_galley_ptr, after_style_ptr,
            "1-cell format edit must retain unaffected PreparedCell galleys"
        );
        assert_eq!(
            app.caches.cf_inputs.grid.cells.get(&(1, 1)).unwrap().style_id,
            sid,
            "re-styled cell must rebuild with new style_id"
        );
    }

    /// F03 旧实现（逐行 `merges.at` + `row_has_cell`）的参照版本，仅用于等价性回归。
    fn reference_spill_lr(
        sh: &Sheet,
        caches: &mut Rules,
        r: u32,
        c: u32,
        align: egui::Align2,
        zoom_scale: f32,
    ) -> (f32, f32) {
        let (mr1, mc1, mr2, mc2) = caches.merges.at(r, c).unwrap_or((r, c, r, c));
        let blocked = |caches: &mut Rules, cc: u32| {
            for rr in mr1..=mr2 {
                if let Some((_, a, _, b)) = caches.merges.at(rr, cc) {
                    if !(a == mc1 && b == mc2) {
                        return true;
                    }
                }
                if caches.grid.row_has_cell(sh, rr, cc) {
                    return true;
                }
            }
            false
        };
        let mut right = 0.0f32;
        if align != egui::Align2::RIGHT_CENTER {
            let max_col = mc2.saturating_add(64).min(16_383);
            let mut cc = mc2 + 1;
            while cc <= max_col && !sh.hidden_cols.contains(&cc) && !blocked(caches, cc) {
                right += sh.cols.size(cc) * zoom_scale;
                cc += 1;
            }
        }
        let mut left = 0.0f32;
        if align == egui::Align2::RIGHT_CENTER || align == egui::Align2::CENTER_CENTER {
            let min_col = mc1.saturating_sub(64);
            let mut cc = mc1;
            while cc > min_col {
                let prev = cc - 1;
                if sh.hidden_cols.contains(&prev) || blocked(caches, prev) {
                    break;
                }
                cc = prev;
                left += sh.cols.size(cc) * zoom_scale;
            }
        }
        (left, right)
    }

    #[test]
    fn spill_sparse_probe_matches_row_scan_reference_on_mixed_merges_and_cells() {
        let text = |s: &str| Cell { value: Value::Text(s.into()), formula: None };
        let mut seed = 0x9e37_79b9_u64;
        let mut next = |m: u32| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % u64::from(m)) as u32
        };
        for round in 0..24 {
            let mut sh = Sheet::new("spill");
            // 若干单行与多行合并（含整列级大跨度），以及稀疏非空单元格。
            let tall = 600 + next(3_000);
            sh.merges.merge_range(2, 4, 2 + tall, 5);
            for _ in 0..6 {
                let r = next(400);
                let c = 6 + next(40);
                let h = next(3);
                let w = next(2);
                sh.merges.merge_range(r, c, r + h, c + w);
            }
            for _ in 0..(10 + round) {
                let r = next(4_000);
                let c = next(80);
                if sh.merges.at(r, c).is_none() {
                    sh.set(r, c, text("x"));
                }
            }
            if round % 3 == 0 {
                sh.hidden_cols.insert(30);
            }
            sh.set(2, 4, text("merged anchor long text"));
            let mut fast = Rules::default();
            fast.merges.ensure(&sh, 0, 0);
            let mut slow = Rules::default();
            slow.merges.ensure(&sh, 0, 0);
            let anchors = [(2u32, 4u32), (0, 0), (5, 10), (100, 20), (300, 45)];
            for &(r, c) in &anchors {
                for align in [
                    egui::Align2::LEFT_CENTER,
                    egui::Align2::CENTER_CENTER,
                    egui::Align2::RIGHT_CENTER,
                ] {
                    let got = SheetApp::compute_spill_lr(&sh, &mut fast, r, c, align, 1.25);
                    let want = reference_spill_lr(&sh, &mut slow, r, c, align, 1.25);
                    assert_eq!(got, want, "round {round} anchor ({r},{c}) align {align:?}");
                }
            }
        }
    }

    #[test]
    fn whole_column_merge_spill_probes_scale_with_columns_not_merged_rows() {
        let _env = crate::test_env::TestEnv::new("f03-whole-column-merge-spill");
        let ctx = egui::Context::default();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        {
            let sh = app.wb.sheet_mut(0);
            sh.merges.merge_range(0, 0, 1_048_575, 0);
            sh.set(
                0,
                0,
                Cell {
                    value: Value::Text("整列合并单元格中的一段很长很长会向右溢出的财务说明文字".into()),
                    formula: None,
                },
            );
            sh.set(4, 6, Cell { value: Value::Number(1.0), formula: None });
        }
        let run_frame = |app: &mut crate::SheetApp| {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 500.0),
                )),
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| {
                egui::CentralPanel::default()
                    .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
            });
        };
        SPILL_PROBES.with(|n| n.set(0));
        run_frame(&mut app);
        let first_probes = SPILL_PROBES.with(|n| n.get());
        let a1 = app.caches.cf_inputs.grid.cells.get(&(0, 0)).expect("A1 prepared");
        let spill = match &a1.text {
            PreparedText::Single { spill_lr, .. } => *spill_lr,
            _ => panic!("expected Single galley for merged A1"),
        };
        // B..F 为空、G 列第 5 行有值：溢出恰好止于 F 列（与逐行扫描语义一致）。
        let sh = app.wb.sheet(0);
        let zoom_scale = app.doc.view.zoom.clamp(0.1, 4.0) * app.interaction.paint_scale;
        let expect_right: f32 = (1..=5).map(|c| sh.cols.size(c) * zoom_scale).sum::<f32>();
        assert!(
            (spill.1 - expect_right).abs() < 1.0,
            "merged A1 must spill into B..F only, got {:?}, expected {}",
            spill,
            expect_right
        );
        assert!(first_probes > 0 && first_probes <= 4_096, "probes {first_probes}");
        assert!(
            app.caches.cf_inputs.grid.row_occupied_cols.len() <= 4_096,
            "row occupancy must stay O(visible rows), got {}",
            app.caches.cf_inputs.grid.row_occupied_cols.len()
        );

        // 合并行范围内任一编辑都会让 A1 走 RefreshSpill：工作量仍须与合并行数无关。
        app.wb
            .sheet_mut(0)
            .set(700_000, 3, Cell { value: Value::Number(2.0), formula: None });
        app.caches.cf_inputs.grid.mark_cells_dirty([(700_000, 3)]);
        app.doc_gen = app.doc_gen.wrapping_add(1);
        SPILL_PROBES.with(|n| n.set(0));
        run_frame(&mut app);
        let edit_probes = SPILL_PROBES.with(|n| n.get());
        assert!(edit_probes <= 4_096, "edit probes {edit_probes}");
        assert!(app.caches.cf_inputs.grid.row_occupied_cols.len() <= 4_096);
        let spill_after = match &app.caches.cf_inputs.grid.cells.get(&(0, 0)).unwrap().text {
            PreparedText::Single { spill_lr, .. } => *spill_lr,
            _ => panic!("expected Single galley for merged A1"),
        };
        let expect_after: f32 = (1..=2)
            .map(|c| app.wb.sheet(0).cols.size(c) * zoom_scale)
            .sum::<f32>();
        assert!(
            (spill_after.1 - expect_after).abs() < 1.0,
            "D700001 now blocks A1 spill at column D: got {:?}, expected {}",
            spill_after,
            expect_after
        );
    }

    #[test]
    fn row_neighbors_clean_handles_huge_merged_row_band_via_dirty_rows() {
        let mut dirty = HashMap::new();
        dirty.insert(900_000u32, 5u64);
        assert!(!RetainedGridCache::is_row_neighbors_clean(0, 0, &dirty, 4, 0, 1_048_575, false));
        assert!(RetainedGridCache::is_row_neighbors_clean(0, 0, &dirty, 5, 0, 1_048_575, false));
        assert!(RetainedGridCache::is_row_neighbors_clean(0, 0, &dirty, 4, 0, 899_999, false));
        assert!(!RetainedGridCache::is_row_neighbors_clean(0, 0, &dirty, 4, 899_999, 900_001, false));
    }

    #[test]
    fn row_occupied_cols_shrinks_after_prune_and_stash_drops_oversized_grid() {
        let mut grid = RetainedGridCache::default();
        let dummy_cell = PreparedCell {
            width_bits: 72.0f32.to_bits(),
            height_bits: 18.0f32.to_bits(),
            verified_rev: 1,
            style_id: 0,
            cf_overlay: None,
            cell_snap: None,
            has_link: false,
            has_rich: false,
            depends_on_row_neighbors: false,
            bg_fill: None,
            pattern: None,
            cf_bar: None,
            diagonal: None,
            borders: [Border::default(); 4],
            cf_icon: None,
            accounting_line: None,
            spark_idx: None,
            has_cell_image: false,
            text: PreparedText::Empty,
        };
        for r in 0..40_000u32 {
            grid.row_occupied_cols.insert(r, Vec::new());
            grid.cells.insert((r, 0), dummy_cell.clone());
        }
        grid.prune_distant_rows(100, 160, 0);
        assert!(grid.row_occupied_cols.len() <= 400);
        assert!(
            grid.row_occupied_cols.capacity() <= 4_096,
            "capacity must be released after prune, got {}",
            grid.row_occupied_cols.capacity()
        );

        // Even when `cells` is empty, an oversized `row_occupied_cols` table must not enter `sheet_lru`.
        let mut rules = Rules::default();
        rules.active_sheet_id = Some(42);
        rules.grid.row_occupied_cols = HashMap::with_capacity(SHEET_STASH_MAX_CELLS * 4);
        assert!(rules.grid.row_occupied_cols.capacity() > SHEET_STASH_MAX_CELLS * 2);
        let mut cf_stats = cf::CfStats::default();
        let mut cf_cache = None;
        rules.stash_active_sheet(&mut cf_stats, &mut cf_cache, 0);
        let stashed = rules.sheet_lru.last().expect("sheet stashed");
        assert_eq!(stashed.sheet_id, 42);
        assert!(
            stashed.grid.row_occupied_cols.capacity() <= SHEET_STASH_MAX_CELLS * 2,
            "oversized row_occupied_cols must be disposed on stash, got {}",
            stashed.grid.row_occupied_cols.capacity()
        );
    }

    #[test]
    fn single_cell_commit_retains_untouched_spilling_and_rich_galleys_and_row_occupancy() {
        let _env = crate::test_env::TestEnv::new("galley-retention-spill-rich");
        let ctx = egui::Context::default();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        app.wb.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Text("这是一段非常长而且一定会向右溢出的中文财务摘要文本".into()),
                formula: None,
            },
        );
        app.wb.sheet_mut(0).set(
            1,
            0,
            Cell {
                value: Value::Text("富文本标题".into()),
                formula: None,
            },
        );
        let mut run_a = sheetcore::richtext::RichRun::plain("富文本");
        run_a.bold = true;
        let run_b = sheetcore::richtext::RichRun::plain("标题");
        app.wb.sheet_mut(0).rich.insert((1, 0), vec![run_a, run_b]);
        app.wb.sheet_mut(0).set(
            5,
            0,
            Cell {
                value: Value::Number(10.0),
                formula: None,
            },
        );

        let run_frame = |app: &mut crate::SheetApp| {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 500.0),
                )),
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| {
                egui::CentralPanel::default()
                    .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
            });
        };
        run_frame(&mut app);

        let a1 = app.caches.cf_inputs.grid.cells.get(&(0, 0)).unwrap();
        assert!(a1.depends_on_row_neighbors, "long text cell should spill");
        let (a1_ptr, a1_spill_before) = match &a1.text {
            PreparedText::Single {
                galley, spill_lr, ..
            } => (Arc::as_ptr(galley) as usize, *spill_lr),
            _ => panic!("expected Single galley for A1"),
        };
        assert!(a1_spill_before.1 > 0.0, "A1 should spill right into empty B1");
        let a2 = app.caches.cf_inputs.grid.cells.get(&(1, 0)).unwrap();
        assert!(a2.has_rich, "A2 should be marked rich");
        let a2_ptr = match &a2.text {
            PreparedText::Rich { galley, .. } => Arc::as_ptr(galley) as usize,
            _ => panic!("expected Rich galley for A2"),
        };
        assert!(
            app.caches.cf_inputs.grid.row_occupied_cols.contains_key(&0),
            "row 0 occupancy should be cached after spilling cell"
        );

        // 1. Granular single-cell commit on untouched row 5: row 0 occupancy, spilling A1 galley,
        //    and rich A2 galley must ALL be retained without rebuilding!
        app.wb.sheet_mut(0).set(
            5,
            0,
            Cell {
                value: Value::Number(20.0),
                formula: None,
            },
        );
        app.caches.cf_inputs.grid.mark_cells_dirty([(5, 0)]);
        app.doc_gen = app.doc_gen.wrapping_add(1);
        run_frame(&mut app);

        assert!(
            app.caches.cf_inputs.grid.row_occupied_cols.contains_key(&0),
            "single-cell commit on row 5 must NOT clear row 0 occupancy cache"
        );
        let a1_ptr_after_r5 = match &app.caches.cf_inputs.grid.cells.get(&(0, 0)).unwrap().text {
            PreparedText::Single { galley, .. } => Arc::as_ptr(galley) as usize,
            _ => panic!("expected Single galley for A1"),
        };
        assert_eq!(
            a1_ptr, a1_ptr_after_r5,
            "spilling cell on untouched row 0 must retain its Arc<Galley>"
        );
        let a2_ptr_after_r5 = match &app.caches.cf_inputs.grid.cells.get(&(1, 0)).unwrap().text {
            PreparedText::Rich { galley, .. } => Arc::as_ptr(galley) as usize,
            _ => panic!("expected Rich galley for A2"),
        };
        assert_eq!(
            a2_ptr, a2_ptr_after_r5,
            "rich-text cell on untouched row 1 must retain its Arc<Galley>"
        );

        // 2. Edit rich runs of A2 WITHOUT mark_cells_dirty: fingerprint must catch it & rebuild!
        let mut run_a2 = sheetcore::richtext::RichRun::plain("富文本");
        run_a2.bold = true;
        run_a2.color = Some([200, 30, 30]);
        let run_b2 = sheetcore::richtext::RichRun::plain("标题");
        app.wb.sheet_mut(0).rich.insert((1, 0), vec![run_a2, run_b2]);
        app.doc_gen = app.doc_gen.wrapping_add(1);
        run_frame(&mut app);
        let a2_ptr_after_rich_edit = match &app.caches.cf_inputs.grid.cells.get(&(1, 0)).unwrap().text {
            PreparedText::Rich { galley, .. } => Arc::as_ptr(galley) as usize,
            _ => panic!("expected Rich galley for A2"),
        };
        assert_ne!(
            a2_ptr, a2_ptr_after_rich_edit,
            "modifying rich run formatting must rebuild A2 galley"
        );

        // 3. Place blocker in B1 (0, 1) WITHOUT mark_cells_dirty (tests fallback in-place spill refresh):
        //    A1's spill_lr must shrink to 0.0 while STILL retaining its Arc<Galley>!
        app.wb.sheet_mut(0).set(
            0,
            1,
            Cell {
                value: Value::Number(99.0),
                formula: None,
            },
        );
        app.doc_gen = app.doc_gen.wrapping_add(1);
        run_frame(&mut app);
        let (a1_ptr_after_block, a1_spill_after_block) =
            match &app.caches.cf_inputs.grid.cells.get(&(0, 0)).unwrap().text {
                PreparedText::Single {
                    galley, spill_lr, ..
                } => (Arc::as_ptr(galley) as usize, *spill_lr),
                _ => panic!("expected Single galley for A1"),
            };
        assert_eq!(
            a1_spill_after_block.1, 0.0,
            "placing a neighbor in B1 must clip A1 right spill to 0"
        );
        assert_eq!(
            a1_ptr, a1_ptr_after_block,
            "in-place spill_lr refresh must preserve A1 Arc<Galley> without re-shaping"
        );

        // 4. Adversarial multi-cell dirty mark with a no-op coordinate (5, 1) + concurrent
        //    unmarked mutation clearing blocker B1 (0, 1): delta (2) == pending_coords.len() (2)
        //    but proven_mutations (1) != delta (2), so pigeonhole proof MUST reject shortcut,
        //    evict stale row 0 occupancy, and restore A1 right spill while keeping its Galley!
        app.wb.sheet_mut(0).set(
            5,
            0,
            Cell {
                value: Value::Number(30.0),
                formula: None,
            },
        );
        app.wb.sheet_mut(0).set(0, 1, Cell::default());
        app.caches.cf_inputs.grid.mark_cells_dirty([(5, 0), (5, 1)]);
        app.doc_gen = app.doc_gen.wrapping_add(1);
        run_frame(&mut app);
        let (a1_ptr_after_unblock, a1_spill_after_unblock) =
            match &app.caches.cf_inputs.grid.cells.get(&(0, 0)).unwrap().text {
                PreparedText::Single {
                    galley, spill_lr, ..
                } => (Arc::as_ptr(galley) as usize, *spill_lr),
                _ => panic!("expected Single galley for A1"),
            };
        assert!(
            a1_spill_after_unblock.1 > 0.0,
            "clearing unmarked blocker B1 concurrently with a no-op dirty mark must restore A1 spill"
        );
        assert_eq!(
            a1_ptr, a1_ptr_after_unblock,
            "in-place spill_lr refresh must still preserve A1 Arc<Galley>"
        );
    }

    #[test]
    fn row_height_change_retains_unaffected_row_galleys_and_rebuilds_resized_row() {
        let _env = crate::test_env::TestEnv::new("galley-retention-row-height");
        let ctx = egui::Context::default();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        app.wb.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Text("首行固定内容".into()),
                formula: None,
            },
        );
        app.wb.sheet_mut(0).set(
            2,
            0,
            Cell {
                value: Value::Text("第三行内容".into()),
                formula: None,
            },
        );
        let run_frame = |app: &mut crate::SheetApp| {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 500.0),
                )),
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| {
                egui::CentralPanel::default()
                    .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
            });
        };
        run_frame(&mut app);
        let a1_ptr = match &app.caches.cf_inputs.grid.cells.get(&(0, 0)).unwrap().text {
            PreparedText::Single { galley, .. } => Arc::as_ptr(galley) as usize,
            _ => panic!("expected Single galley for A1"),
        };
        let a3_h_before = app.caches.cf_inputs.grid.cells.get(&(2, 0)).unwrap().height_bits;

        // Grow row 2 height (like autofit_row_for_wrap): row 0 galley stays intact, row 2 updates height!
        app.wb.sheet_mut(0).rows.set(2, 48.0);
        app.doc_gen = app.doc_gen.wrapping_add(1);
        run_frame(&mut app);

        let a1_ptr_after = match &app.caches.cf_inputs.grid.cells.get(&(0, 0)).unwrap().text {
            PreparedText::Single { galley, .. } => Arc::as_ptr(galley) as usize,
            _ => panic!("expected Single galley for A1"),
        };
        assert_eq!(
            a1_ptr, a1_ptr_after,
            "row height change on row 2 must retain unaffected row 0 PreparedCell galley"
        );
        let a3_h_after = app.caches.cf_inputs.grid.cells.get(&(2, 0)).unwrap().height_bits;
        assert_ne!(
            a3_h_before, a3_h_after,
            "resized row 2 must rebuild PreparedCell with updated height"
        );
    }

    #[test]
    fn accounting_fitting_cells_coalesce_into_primary_quadrant_batch() {
        let _env = crate::test_env::TestEnv::new("accounting-batch-primary");
        let ctx = egui::Context::default();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        app.wb.sheet_mut(0).cols.set(0, 140.0);
        let mut acct_st = app.wb.styles.get(0).clone();
        acct_st.format = "¥* #,##0.00".into();
        let sid = app.wb.styles.intern(acct_st);
        for r in 0..5u32 {
            app.wb.sheet_mut(0).set(
                r,
                0,
                Cell {
                    value: Value::Number((r as f64 + 1.0) * 123.45),
                    formula: None,
                },
            );
            app.wb.sheet_mut(0).set_style(r, 0, sid);
        }
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 500.0),
            )),
            ..Default::default()
        };
        let _ = ctx.run(raw, |ctx| {
            egui::CentralPanel::default()
                .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
        });
        for r in 0..5u32 {
            match &app.caches.cf_inputs.grid.cells.get(&(r, 0)).unwrap().text {
                PreparedText::Accounting { fits, .. } => {
                    assert!(*fits, "wide accounting cell ({r}, 0) should fit without per-cell clip");
                }
                _ => panic!("expected PreparedText::Accounting for ({r}, 0)"),
            }
        }
        assert_eq!(
            app.caches.cf_inputs.grid.viewport.body_batches.len(),
            1,
            "all 5 fitting accounting cells must batch into a single quadrant clip instead of splitting per cell"
        );
    }

    pub(super) fn render_tab_frame(app: &mut SheetApp, ctx: &egui::Context) {
        app.refresh_diagnostics(ctx);
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 500.0))),
            ..Default::default()
        };
        let _ = ctx.run(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                app.grid_scrollbars(ui);
                app.draw_grid_pane(ui, ctx, false);
            });
        });
    }

    #[test]
    fn closed_workbook_releases_cached_sheets_without_evicting_other_tabs() {
        let _env = crate::test_env::TestEnv::new("close-render-caches");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        let mut uids = Vec::new();
        for i in 0..3 {
            if i != 0 {
                app.open_in_new_tab(std::path::PathBuf::new());
            }
            app.wb.sheets[0].set(0, 0, Cell { value: Value::Number(i as f64), formula: None });
            uids.push(app.doc_uid);
            render_tab_frame(&mut app, &ctx);
        }
        let assert_cached = |app: &SheetApp, uid, expected| {
            assert_eq!(app.caches.cf_inputs.sheet_lru.iter().any(|s| s.doc_uid == uid), expected);
            assert_eq!(app.caches.diagnostics.has_cached_document(uid), expected);
            let axes = app.caches.normal_page_breaks.base_axes_lru.borrow();
            assert_eq!(axes.iter().any(|entry| entry.doc_uid == uid), expected);
        };
        assert_cached(&app, uids[0], true);
        assert_cached(&app, uids[1], true);
        app.force_close_tab(1);
        assert_eq!(app.doc_uid, uids[2]);
        assert_cached(&app, uids[1], false);
        assert_cached(&app, uids[0], true);
        assert!(!app.caches.cf_inputs.grid.cells.is_empty());

        app.force_close_tab(1);
        assert_eq!(app.doc_uid, uids[0]);
        assert_cached(&app, uids[2], false);
        render_tab_frame(&mut app, &ctx);
        assert!(!app.caches.cf_inputs.grid.cells.is_empty());
        app.force_close_tab(0);
        assert_cached(&app, uids[0], false);
        assert!(app.caches.cf_inputs.sheet_lru.is_empty());
        assert!(app.caches.normal_page_breaks.base_axes_lru.borrow().is_empty());
    }

    #[test]
    fn oversized_grid_drops_capacity_when_parked_and_rebuilds_on_return() {
        let _env = crate::test_env::TestEnv::new("park-grid-capacity");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.wb.sheets[0].set(0, 0, Cell { value: Value::Number(17.0), formula: None });
        let uid = app.doc_uid;
        render_tab_frame(&mut app, &ctx);
        for pruned in [false, true] {
            let cells = &mut app.caches.cf_inputs.grid.cells;
            if pruned {
                // A long scroll can leave the table oversized even after row pruning.
                cells.reserve(24_576);
            } else {
                let cell = cells[&(0, 0)].clone();
                for r in 1..=SHEET_STASH_MAX_CELLS as u32 {
                    cells.insert((r, 0), cell.clone());
                }
            }
            if pruned {
                app.switch_tab(1);
            } else {
                app.open_in_new_tab(std::path::PathBuf::new());
            }
            let stash = app.caches.cf_inputs.sheet_lru.iter().find(|s| s.doc_uid == uid).unwrap();
            assert_eq!(stash.grid.cells.capacity(), 0);
            assert!(stash.grid.viewport.key.is_none());
            app.switch_tab(0);
            render_tab_frame(&mut app, &ctx);
            assert!(app.caches.cf_inputs.grid.cells.contains_key(&(0, 0)));
            assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(17.0));
        }
    }

    #[test]
    fn doc_switch_preserves_cross_tab_render_stash_and_rejects_stale_mutations() {
        use sheetcore::cf::{CfBlock, CfKind, CfRule, Cfvo};
        use sheetcore::structural::{Structural, apply_structural_wb};

        let _env = crate::test_env::TestEnv::new("doc-switch-render-stash");
        let ctx = egui::Context::default();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;

        // Tab 0: non-1.0 zoom (0.85), merged header, CF rule, and text cells.
        app.set_zoom(0.85);
        app.wb.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Text("跨标签缓存标题".into()),
                formula: None,
            },
        );
        app.wb.sheet_mut(0).set(
            1,
            0,
            Cell {
                value: Value::Number(120.0),
                formula: None,
            },
        );
        app.wb.sheet_mut(0).merges.push((0, 0, 0, 1));
        app.wb.sheet_mut(0).cf.blocks.push(CfBlock {
            ranges: vec![(1, 0, 5, 0)],
            rules: vec![CfRule {
                priority: 1,
                stop: false,
                kind: CfKind::bar_default([99, 142, 198], Cfvo::min(), Cfvo::max()),
            }],
            pivot: false,
        });

        let run_frame = |app: &mut crate::SheetApp| {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(900.0, 560.0),
                )),
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    app.grid_scrollbars(ui);
                    app.draw_grid_pane(ui, ctx, false);
                });
            });
        };

        run_frame(&mut app);
        let vp_key_0 = app
            .caches
            .cf_inputs
            .grid
            .viewport
            .key
            .clone()
            .expect("Tab 0 viewport key cached");
        let a1_ptr_0 = match &app.caches.cf_inputs.grid.cells.get(&(0, 0)).unwrap().text {
            PreparedText::Single { galley, .. } => Arc::as_ptr(galley) as usize,
            _ => panic!("expected Single galley for Tab 0 A1"),
        };
        let cf_gen_0 = app.caches.cf_inputs.generation;
        let scaled_revs_0 = app
            .caches
            .normal_page_breaks
            .base_axes
            .borrow()
            .as_ref()
            .and_then(|b| b.scaled.as_ref())
            .map(|(zb, c, r)| (*zb, c.revision(), r.revision()))
            .expect("zoomed Tab 0 must cache scaled axes");

        // Open Tab 1 (calls invalidate_on_doc_switch) and render a distinct workbook.
        app.create_from_template(0);
        assert!(app.caches.cf_cache.is_none());
        assert_eq!(app.caches.cf_stats_gen, u64::MAX);
        app.wb.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Text("第二个标签".into()),
                formula: None,
            },
        );
        run_frame(&mut app);

        // Switch back to Tab 0: immediate contract clears active slots while keeping cross-tab LRU.
        app.switch_tab(0);
        assert!(app.caches.cf_cache.is_none());
        assert_eq!(app.caches.cf_stats_gen, u64::MAX);
        assert!(app.caches.cf_inputs.grid.cells.is_empty());

        // First frame back on Tab 0 MUST restore stashed grid, CF stats, scaled zoomed axes,
        // and hit the exact Tier-2 `ViewportCacheKey` without re-shaping A1!
        run_frame(&mut app);
        assert!(
            app.caches.cf_inputs.grid.viewport.key.as_ref() == Some(&vp_key_0),
            "returning to unchanged zoomed Tab 0 must preserve exact ViewportCacheKey for Tier-2 hit"
        );
        assert_eq!(app.caches.cf_inputs.generation, cf_gen_0);
        let a1_ptr_after_return = match &app.caches.cf_inputs.grid.cells.get(&(0, 0)).unwrap().text {
            PreparedText::Single { galley, .. } => Arc::as_ptr(galley) as usize,
            _ => panic!("expected Single galley for Tab 0 A1 after tab return"),
        };
        assert_eq!(
            a1_ptr_0, a1_ptr_after_return,
            "returning to unchanged Tab 0 must reuse stashed Arc<Galley> without re-shaping"
        );
        let scaled_revs_after = app
            .caches
            .normal_page_breaks
            .base_axes
            .borrow()
            .as_ref()
            .and_then(|b| b.scaled.as_ref())
            .map(|(zb, c, r)| (*zb, c.revision(), r.revision()))
            .expect("zoomed Tab 0 scaled axes restored from base_axes_lru");
        assert_eq!(scaled_revs_0, scaled_revs_after);

        // Mutating Tab 0 while parked (cell edit + structural row insert bumping coord_epoch)
        // must immediately reject stale stash on return!
        app.switch_tab(1);
        if let crate::doc_session::TabSlot::Parked(doc) = &mut app.workspace.tabs[0] {
            doc.core.wb.sheets[0].set(
                0,
                0,
                Cell {
                    value: Value::Text("已修改标题".into()),
                    formula: None,
                },
            );
            apply_structural_wb(&mut doc.core.wb, 0, &Structural::InsertRows { at: 0, n: 1 });
            doc.core.doc_gen = doc.core.doc_gen.wrapping_add(1);
        } else {
            panic!("expected Tab 0 to be parked");
        }
        app.switch_tab(0);
        run_frame(&mut app);
        assert!(
            app.caches.cf_inputs.grid.viewport.key.as_ref() != Some(&vp_key_0),
            "mutated parked tab must reject stale ViewportCacheKey"
        );
        let shifted_a2_ptr = match &app.caches.cf_inputs.grid.cells.get(&(1, 0)).unwrap().text {
            PreparedText::Single { galley, .. } => Arc::as_ptr(galley) as usize,
            _ => panic!("expected Single galley at shifted (1, 0)"),
        };
        assert_ne!(shifted_a2_ptr, a1_ptr_0);

        // Unsettled/invalidated `cf_stats_gen == u64::MAX` when leaving a tab MUST stay
        // `u64::MAX` on return (never falsely promote an incomplete `cf_stats` stash).
        app.caches.cf_stats_gen = u64::MAX;
        app.switch_tab(1);
        app.switch_tab(0);
        {
            let sh = app.wb.sheet(app.sheet_idx);
            app.caches.cf_inputs.activate_sheet_for_doc(
                sh.identity,
                app.workspace.wb_epoch,
                app.doc_uid,
                app.doc_gen,
                app.wb.coord_epoch(),
                sh.cell_version(),
                app.wb.date_system,
                &mut app.caches.cf_stats,
                &mut app.caches.cf_cache,
                &mut app.caches.cf_stats_gen,
            );
        }
        assert_eq!(
            app.caches.cf_stats_gen,
            u64::MAX,
            "stashing an unsettled cf_stats_gen=u64::MAX sheet must NOT falsely mark cf_stats valid on return"
        );

        // Explicit full cache invalidation must clear all cross-tab LRUs and dedup caches.
        app.invalidate_render_and_layout_caches();
        assert!(app.caches.cf_inputs.sheet_lru.is_empty());
        assert!(app.caches.cf_inputs.cell_galleys.is_empty());
        assert!(app.caches.normal_page_breaks.base_axes.borrow().is_none());
        assert!(app.caches.normal_page_breaks.base_axes_lru.borrow().is_empty());
    }

    #[test]
    fn cell_galley_dedup_reuses_arc_for_identical_cells_and_invalidates_on_font_atlas_or_dpi() {
        let _env = crate::test_env::TestEnv::new("cell-galley-dedup-zoom");
        let ctx = egui::Context::default();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        app.set_zoom(0.75);

        let mut red_st = app.wb.styles.get(0).clone();
        red_st.color = [200, 20, 20];
        let red_sid = app.wb.styles.intern(red_st);

        let mut italic_st = app.wb.styles.get(0).clone();
        italic_st.italic = true;
        let italic_sid = app.wb.styles.intern(italic_st);

        // 12 identical cells + distinct color + italic + distinct text at 0.75x zoom.
        for r in 0..12u32 {
            app.wb.sheet_mut(0).set(
                r,
                0,
                Cell {
                    value: Value::Text("合计".into()),
                    formula: None,
                },
            );
        }
        app.wb.sheet_mut(0).set(
            0,
            1,
            Cell {
                value: Value::Text("合计".into()),
                formula: None,
            },
        );
        app.wb.sheet_mut(0).set_style(0, 1, red_sid);
        app.wb.sheet_mut(0).set(
            1,
            1,
            Cell {
                value: Value::Text("合计".into()),
                formula: None,
            },
        );
        app.wb.sheet_mut(0).set_style(1, 1, italic_sid);
        app.wb.sheet_mut(0).set(
            2,
            1,
            Cell {
                value: Value::Text("明细".into()),
                formula: None,
            },
        );

        let run_frame = |app: &mut crate::SheetApp, ppp: f32| {
            let mut raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(900.0, 560.0),
                )),
                ..Default::default()
            };
            raw.viewports
                .entry(egui::ViewportId::ROOT)
                .or_default()
                .native_pixels_per_point = Some(ppp);
            let _ = ctx.run(raw, |ctx| {
                egui::CentralPanel::default()
                    .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
            });
        };

        run_frame(&mut app, 1.0);
        let first_galley = match &app.caches.cf_inputs.grid.cells.get(&(0, 0)).unwrap().text {
            PreparedText::Single { galley, .. } => galley.clone(),
            _ => panic!("expected Single galley at (0, 0)"),
        };
        for r in 1..12u32 {
            let g = match &app.caches.cf_inputs.grid.cells.get(&(r, 0)).unwrap().text {
                PreparedText::Single { galley, .. } => galley.clone(),
                _ => panic!("expected Single galley at ({r}, 0)"),
            };
            assert!(
                Arc::ptr_eq(&first_galley, &g),
                "identical cell ({r}, 0) at 0.75x zoom must share Arc<Galley> with (0, 0)"
            );
        }
        let red_galley = match &app.caches.cf_inputs.grid.cells.get(&(0, 1)).unwrap().text {
            PreparedText::Single { galley, .. } => galley.clone(),
            _ => panic!("expected Single galley at (0, 1)"),
        };
        let italic_galley = match &app.caches.cf_inputs.grid.cells.get(&(1, 1)).unwrap().text {
            PreparedText::Single { galley, .. } => galley.clone(),
            _ => panic!("expected Single galley at (1, 1)"),
        };
        let other_galley = match &app.caches.cf_inputs.grid.cells.get(&(2, 1)).unwrap().text {
            PreparedText::Single { galley, .. } => galley.clone(),
            _ => panic!("expected Single galley at (2, 1)"),
        };
        assert!(!Arc::ptr_eq(&first_galley, &red_galley), "distinct text color must not alias");
        assert!(!Arc::ptr_eq(&first_galley, &italic_galley), "italic cell must not alias non-italic");
        assert!(!Arc::ptr_eq(&first_galley, &other_galley), "distinct text must not alias");

        // Changing DPI (`pixels_per_point`) must invalidate the dedup cache and produce a new Galley.
        run_frame(&mut app, 2.0);
        let dpi_galley = match &app.caches.cf_inputs.grid.cells.get(&(0, 0)).unwrap().text {
            PreparedText::Single { galley, .. } => galley.clone(),
            _ => panic!("expected Single galley at (0, 0) after DPI change"),
        };
        assert!(
            !Arc::ptr_eq(&first_galley, &dpi_galley),
            "DPI change must invalidate cell_galleys dedup cache"
        );

        // Replacing font definitions (new FontAtlasId) must also invalidate the dedup cache.
        let mut definitions = ctx.fonts(|fonts| fonts.lock().fonts.definitions().clone());
        let family = definitions.families[&egui::FontFamily::Proportional].clone();
        definitions
            .families
            .insert(egui::FontFamily::Name("dedup-test-alias".into()), family);
        ctx.set_fonts(definitions);
        run_frame(&mut app, 2.0);
        let atlas_galley = match &app.caches.cf_inputs.grid.cells.get(&(0, 0)).unwrap().text {
            PreparedText::Single { galley, .. } => galley.clone(),
            _ => panic!("expected Single galley at (0, 0) after set_fonts"),
        };
        assert!(
            !Arc::ptr_eq(&dpi_galley, &atlas_galley),
            "FontAtlasId change must invalidate cell_galleys dedup cache"
        );
    }

    #[test]
    fn cf_worker_in_flight_doc_and_sheet_switch_never_stashes_blank_stats_or_deadlocks() {
        use sheetcore::cf::{CfBlock, CfKind, CfRule, Cfvo};

        let _env = crate::test_env::TestEnv::new("cf-worker-in-flight-switch");
        let ctx = egui::Context::default();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.wb.sheets.push(Sheet::new("Sheet2"));
        // Give Sheet2 a small synchronous CF rule (stat_area <= 8_192) so rendering Sheet2
        // runs `refresh_responsive` and drains the pending CF reply without submitting a worker job.
        app.wb.sheet_mut(1).set(0, 0, Cell { value: Value::Number(5.0), formula: None });
        app.wb.sheet_mut(1).cf.blocks.push(CfBlock {
            ranges: vec![(0, 0, 2, 0)],
            rules: vec![CfRule {
                priority: 1,
                stop: false,
                kind: CfKind::bar_default([99, 142, 198], Cfvo::min(), Cfvo::max()),
            }],
            pivot: false,
        });

        // Tab 0 Sheet 0: stat_area = 10_001 (> 8_192 offload threshold).
        app.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(0.0), formula: None });
        app.wb.sheet_mut(0).set(1, 0, Cell { value: Value::Number(100.0), formula: None });
        app.wb.sheet_mut(0).set(10_000, 0, Cell { value: Value::Number(200.0), formula: None });
        app.wb.sheet_mut(0).cf.blocks.push(CfBlock {
            ranges: vec![(0, 0, 10_000, 0)],
            rules: vec![CfRule {
                priority: 1,
                stop: false,
                kind: CfKind::bar_default([99, 142, 198], Cfvo::min(), Cfvo::max()),
            }],
            pivot: false,
        });

        let run_frame = |app: &mut crate::SheetApp| {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 500.0),
                )),
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    app.grid_scrollbars(ui);
                    app.draw_grid_pane(ui, ctx, false);
                });
            });
        };

        // Frame 1 on Tab 0: offloads CfStatsJob; cf_stats is still default while in_flight is Some.
        let sh0_id = app.wb.sheet(0).identity;
        run_frame(&mut app);
        assert!(
            app.caches
                .cf_inputs
                .cf_worker
                .as_ref()
                .is_some_and(|w| w.in_flight.as_ref().is_some_and(|f| f.sheet_id == sh0_id)),
            "large CF sheet (>8192 stat_area) must offload to cf_worker"
        );
        assert!(
            app.caches.cf_stats.visual_eq(&cf::CfStats::default()),
            "first frame before worker reply has unsettled default cf_stats"
        );

        // Scenario A: switch to Tab 1 BEFORE Tab 0 settles; run a large CF job on Tab 1 so Tab 1
        // drains/supersedes Tab 0's worker output.
        app.create_from_template(0);
        assert!(
            app.caches
                .cf_inputs
                .cf_worker
                .as_ref()
                .is_some_and(|w| w.in_flight.is_none()),
            "on_doc_switch must clear cf_worker.in_flight"
        );
        app.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(1.0), formula: None });
        app.wb.sheet_mut(0).set(9_000, 0, Cell { value: Value::Number(50.0), formula: None });
        app.wb.sheet_mut(0).cf.blocks.push(CfBlock {
            ranges: vec![(0, 0, 9_000, 0)],
            rules: vec![CfRule {
                priority: 1,
                stop: false,
                kind: CfKind::bar_default([99, 142, 198], Cfvo::min(), Cfvo::max()),
            }],
            pivot: false,
        });
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            run_frame(&mut app);
            if app
                .caches
                .cf_inputs
                .cf_worker
                .as_ref()
                .is_none_or(|w| w.in_flight.is_none())
                && !app.caches.cf_stats.visual_eq(&cf::CfStats::default())
            {
                break;
            }
            assert!(std::time::Instant::now() < until, "Tab 1 CF stats did not settle");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        // Return to Tab 0: activating its stash MUST keep cf_stats_gen == u64::MAX (never promote
        // unsettled in-flight stats!) and subsequent frames must re-submit and settle exact stats.
        app.switch_tab(0);
        {
            let sh = app.wb.sheet(app.sheet_idx);
            app.caches.cf_inputs.activate_sheet_for_doc(
                sh.identity,
                app.workspace.wb_epoch,
                app.doc_uid,
                app.doc_gen,
                app.wb.coord_epoch(),
                sh.cell_version(),
                app.wb.date_system,
                &mut app.caches.cf_stats,
                &mut app.caches.cf_cache,
                &mut app.caches.cf_stats_gen,
            );
        }
        assert_eq!(
            app.caches.cf_stats_gen,
            u64::MAX,
            "returning to a tab stashed while cf_worker was in_flight must keep cf_stats_gen == u64::MAX"
        );
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            run_frame(&mut app);
            if app
                .caches
                .cf_inputs
                .cf_worker
                .as_ref()
                .is_none_or(|w| w.in_flight.is_none())
                && !app.caches.cf_stats.visual_eq(&cf::CfStats::default())
            {
                break;
            }
            assert!(std::time::Instant::now() < until, "Tab 0 CF stats did not re-submit & settle");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let ov_mid = app
            .caches
            .cf_cache
            .as_ref()
            .and_then(|c| c.1.get(&(1, 0)))
            .expect("settled Tab 0 cf_cache must contain visible cell (1, 0) overlay");
        let bar_end_1 = ov_mid
            .bar_ext
            .map(|b| b.end)
            .or_else(|| ov_mid.bar.map(|(t, _)| t))
            .expect("settled Tab 0 CF stats must produce bar overlay");
        assert!(
            (bar_end_1 - 0.5).abs() < 0.05,
            "expected ~0.5 bar ratio for 100 in [0..200], got {bar_end_1}"
        );

        // Scenario B: intra-doc sheet switch while cf_worker.in_flight is active, where Sheet 1
        // drains Sheet 0's CfStatsDone -> must clear w.in_flight (no deadlock) and settle new stats!
        app.wb.sheet_mut(0).set(10_000, 0, Cell { value: Value::Number(400.0), formula: None });
        app.doc_gen = app.doc_gen.wrapping_add(1);
        run_frame(&mut app);
        assert!(
            app.caches
                .cf_inputs
                .cf_worker
                .as_ref()
                .is_some_and(|w| w.in_flight.as_ref().is_some_and(|f| f.sheet_id == sh0_id)),
            "mutating large CF sheet must submit a new cf_worker job"
        );

        app.sheet_idx = 1;
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            run_frame(&mut app);
            if app
                .caches
                .cf_inputs
                .cf_worker
                .as_ref()
                .is_none_or(|w| w.in_flight.is_none())
            {
                break;
            }
            assert!(
                std::time::Instant::now() < until,
                "draining Sheet 0 CfStatsDone while on Sheet 1 must clear cf_worker.in_flight"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        // Return to Sheet 0: must keep cf_stats_gen == u64::MAX, re-submit without deadlock, and
        // reflect updated max = 400.0 (100 / 400 == 0.25).
        app.sheet_idx = 0;
        {
            let sh = app.wb.sheet(app.sheet_idx);
            app.caches.cf_inputs.activate_sheet_for_doc(
                sh.identity,
                app.workspace.wb_epoch,
                app.doc_uid,
                app.doc_gen,
                app.wb.coord_epoch(),
                sh.cell_version(),
                app.wb.date_system,
                &mut app.caches.cf_stats,
                &mut app.caches.cf_cache,
                &mut app.caches.cf_stats_gen,
            );
        }
        assert_eq!(
            app.caches.cf_stats_gen,
            u64::MAX,
            "returning to a sheet stashed while cf_worker was in_flight must keep cf_stats_gen == u64::MAX"
        );
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            run_frame(&mut app);
            let ratio = app
                .caches
                .cf_cache
                .as_ref()
                .and_then(|c| c.1.get(&(1, 0)))
                .and_then(|ov| ov.bar_ext.map(|b| b.end).or_else(|| ov.bar.map(|(t, _)| t)))
                .unwrap_or(-1.0);
            if app
                .caches
                .cf_inputs
                .cf_worker
                .as_ref()
                .is_none_or(|w| w.in_flight.is_none())
                && (ratio - 0.25).abs() < 0.05
            {
                break;
            }
            assert!(
                std::time::Instant::now() < until,
                "Sheet 0 CF stats did not re-submit & reflect new max=400 (last ratio={ratio})"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn font_scan_lru_skips_repeat_tab_scans_and_invalidates_on_style_growth() {
        let mut pb = PageBreaks::default();
        assert!(!pb.has_font_scan(101, 12));
        pb.record_font_scan(101, 12);
        pb.record_font_scan(202, 45);
        assert!(pb.has_font_scan(101, 12));
        assert!(pb.has_font_scan(202, 45));

        // Tab switch preserves bounded cross-tab font scan LRU.
        pb.on_doc_switch();
        assert!(pb.has_font_scan(101, 12));
        assert!(pb.has_font_scan(202, 45));

        // Style table growth must immediately miss and replace the old entry for that doc_uid.
        assert!(!pb.has_font_scan(101, 13));
        pb.record_font_scan(101, 13);
        assert!(pb.has_font_scan(101, 13));
        assert!(!pb.has_font_scan(101, 12));

        // LRU cap evicts oldest docs cleanly.
        for uid in 1_000..1_000 + (FONT_SCAN_LRU_CAP as u64) + 4 {
            pb.record_font_scan(uid, 5);
        }
        assert_eq!(pb.font_scan_lru.len(), FONT_SCAN_LRU_CAP);
        assert!(!pb.has_font_scan(202, 45));

        // Explicit full layout invalidation clears the scan LRU too.
        pb.invalidate_layout_and_pivot_caches();
        assert!(pb.font_scan_lru.is_empty());
    }

    #[test]
    fn chart_screen_cache_reuses_arc_skips_fingerprint_and_pretessellates_paths() {
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut sh = Sheet::new("ChartPerfCache");
        let ch = sheetcore::charts::Chart {
            kind: sheetcore::charts::ChartKind::Area,
            title: "Revenue Trend".into(),
            series: vec![sheetcore::charts::Series {
                name: "Rev".into(),
                cats: vec!["Q1".into(), "Q2".into(), "Q3".into(), "Q4".into()],
                vals: vec![12.0, 28.0, 22.0, 39.0],
                marker: sheetcore::charts::MarkerStyle::Diamond,
                ..Default::default()
            }],
            legend: true,
            anchor: (1, 1, 12, 7),
            legend_pos: "r".into(),
            axis_x: "Quarter".into(),
            axis_y: "USD".into(),
            ..Default::default()
        };
        sh.charts.push(ch);

        let mut rules = Rules::default();
        let fonts_gen = crate::system_fonts::generation();
        let r1 = egui::Rect::from_min_size(egui::pos2(80.0, 60.0), egui::vec2(360.0, 220.0));
        let r2 = egui::Rect::from_min_size(egui::pos2(140.0, 190.0), egui::vec2(360.0, 220.0));
        let r3 = egui::Rect::from_min_size(egui::pos2(140.0, 190.0), egui::vec2(420.0, 220.0));

        let run_pass = |ctx: &egui::Context, ppp: f32, f: &mut dyn FnMut(&egui::Painter)| {
            ctx.set_pixels_per_point(ppp);
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1000.0, 700.0),
                )),
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| f(ui.painter()));
            });
        };

        // 1) Cold build: raw chart has Shape::Path, cached shapes pre-tessellate all solid paths into Mesh.
        let mut screen1: Option<Arc<[Shape]>> = None;
        let mut local1: Option<Arc<[Shape]>> = None;
        run_pass(&ctx, 1.0, &mut |painter| {
            let raw_shapes = crate::chart_view::build_chart_shapes_for_surface(
                painter,
                egui::Rect::from_min_size(Pos2::ZERO, r1.size()),
                &sh.charts[0],
                DateSystem::D1900,
                false,
            );
            assert!(
                raw_shapes.iter().any(|s| matches!(s, Shape::Path(_))),
                "Area+Diamond chart must emit raw Shape::Path before cache pre-tessellation"
            );
            let s1 = rules.chart_screen_shapes_for_surface(
                painter,
                &sh,
                1,
                0,
                fonts_gen,
                0,
                r1,
                &sh.charts[0],
                DateSystem::D1900,
                false,
            );
            let l1 = rules.chart_shapes_for_surface(
                painter,
                &sh,
                1,
                0,
                fonts_gen,
                0,
                r1,
                &sh.charts[0],
                DateSystem::D1900,
                false,
            );
            assert!(
                !l1.iter().any(|s| matches!(s, Shape::Path(_))),
                "cached local chart shapes must pre-tessellate Shape::Path into Shape::Mesh"
            );
            assert!(
                !s1.iter().any(|s| matches!(s, Shape::Path(_))),
                "cached screen chart shapes must contain no Shape::Path"
            );
            assert!(l1.iter().any(|s| matches!(s, Shape::Text(_))));
            assert!(l1.iter().any(|s| matches!(s, Shape::Mesh(_))));
            // Validate pre-tessellated meshes and check tessellated triangle count matches direct path tessellation.
            let mut tess_raw = egui::epaint::Tessellator::new(
                1.0,
                ctx.tessellation_options(|o| *o),
                [1024, 1024],
                Vec::new(),
            );
            let mut raw_tris = 0usize;
            for shape in raw_shapes {
                if let Shape::Path(p) = shape {
                    let mut m = Mesh::default();
                    tess_raw.tessellate_path(&p, &mut m);
                    raw_tris += m.indices.len() / 3;
                }
            }
            let mut cached_mesh_tris = 0usize;
            for shape in l1.iter() {
                if let Shape::Mesh(m) = shape {
                    assert!(m.is_valid(), "pre-tessellated chart Mesh must be valid");
                    cached_mesh_tris += m.indices.len() / 3;
                }
            }
            assert!(
                cached_mesh_tris >= raw_tris && raw_tris > 0,
                "pre-tessellated Mesh must preserve all path triangles (raw={raw_tris}, cached={cached_mesh_tris})"
            );
            screen1 = Some(s1);
            local1 = Some(l1);
        });
        let screen1 = screen1.unwrap();
        let local1 = local1.unwrap();
        let fp_after_cold = rules.chart_fp_computations;
        let trans_after_cold = rules.chart_screen_translations;
        assert_eq!(fp_after_cold, 1, "cold build computes fingerprint once");
        assert_eq!(trans_after_cold, 1, "cold build translates screen shapes once");

        // 2) Steady-state hover/blink/unrelated-cell-edit frame (same rect.min):
        //    ZERO fingerprint, ZERO screen translation, ZERO Galley/Mesh deep copy!
        let mut screen2: Option<Arc<[Shape]>> = None;
        run_pass(&ctx, 1.0, &mut |painter| {
            screen2 = Some(rules.chart_screen_shapes_for_surface(
                painter,
                &sh,
                42, // unrelated cell edit bumped doc_gen without touching sh.charts
                0,
                fonts_gen,
                0,
                r1,
                &sh.charts[0],
                DateSystem::D1900,
                false,
            ));
        });
        let screen2 = screen2.unwrap();
        assert!(Arc::ptr_eq(&screen1, &screen2), "steady frame must reuse screen Arc<[Shape]>");
        assert_eq!(
            rules.chart_fp_computations, fp_after_cold,
            "steady frame (even after unrelated doc_gen bump) must not recompute single_chart_fingerprint"
        );
        assert_eq!(
            rules.chart_screen_translations, trans_after_cold,
            "steady frame must not re-translate shapes"
        );
        for (a, b) in screen1.iter().zip(screen2.iter()) {
            match (a, b) {
                (Shape::Text(ta), Shape::Text(tb)) => {
                    assert!(Arc::ptr_eq(&ta.galley, &tb.galley), "Text Galley Arc must stay shared");
                }
                (Shape::Mesh(ma), Shape::Mesh(mb)) => {
                    assert!(Arc::ptr_eq(ma, mb), "Mesh Arc must stay shared on steady frames");
                }
                _ => {}
            }
        }

        // 3) Scroll frame (rect.min changes, size unchanged):
        //    ZERO fingerprint, local Arc reused, Text Galley Arc STILL preserved (no deep copy!),
        //    only 1 screen translation, Mesh bounds shifted by exact delta.
        let mut screen3: Option<Arc<[Shape]>> = None;
        let mut local3: Option<Arc<[Shape]>> = None;
        run_pass(&ctx, 1.0, &mut |painter| {
            screen3 = Some(rules.chart_screen_shapes_for_surface(
                painter,
                &sh,
                42,
                0,
                fonts_gen,
                0,
                r2,
                &sh.charts[0],
                DateSystem::D1900,
                false,
            ));
            local3 = Some(rules.chart_shapes_for_surface(
                painter,
                &sh,
                42,
                0,
                fonts_gen,
                0,
                r2,
                &sh.charts[0],
                DateSystem::D1900,
                false,
            ));
        });
        let screen3 = screen3.unwrap();
        let local3 = local3.unwrap();
        assert!(Arc::ptr_eq(&local1, &local3), "scroll must reuse local Arc<[Shape]>");
        assert!(!Arc::ptr_eq(&screen1, &screen3), "scroll must produce shifted screen Arc<[Shape]>");
        assert_eq!(
            rules.chart_fp_computations, fp_after_cold,
            "scroll frame must skip single_chart_fingerprint"
        );
        assert_eq!(rules.chart_screen_translations, trans_after_cold + 1);
        let delta2 = r2.min.to_vec2();
        for (l, s) in local3.iter().zip(screen3.iter()) {
            match (l, s) {
                (Shape::Text(tl), Shape::Text(ts)) => {
                    assert!(
                        Arc::ptr_eq(&tl.galley, &ts.galley),
                        "scroll translation must preserve Arc<Galley> via epaint scaling==1.0 fast path"
                    );
                    assert_eq!(ts.pos, tl.pos + delta2);
                }
                (Shape::Mesh(ml), Shape::Mesh(ms)) => {
                    assert_eq!(ms.calc_bounds(), ml.calc_bounds().translate(delta2));
                }
                _ => {}
            }
        }

        // 4) In-place chart mutation WITHOUT doc_gen bump (e.g. title or rotation) MUST invalidate!
        sh.charts[0].rotation = 15 * 60_000;
        let mut screen4: Option<Arc<[Shape]>> = None;
        run_pass(&ctx, 1.0, &mut |painter| {
            screen4 = Some(rules.chart_screen_shapes_for_surface(
                painter,
                &sh,
                42,
                0,
                fonts_gen,
                0,
                r2,
                &sh.charts[0],
                DateSystem::D1900,
                false,
            ));
        });
        assert!(!Arc::ptr_eq(&screen3, screen4.as_ref().unwrap()), "rotation change must invalidate cache");

        // 5) Continuous live slider edit WITH doc_gen bump: must invalidate every tick AND unpin
        //    charts_source so sh.charts stays uniquely owned, then re-pin on next steady pass.
        sh.charts[0].rotation = 0;
        sh.charts[0].title = "Drag1".into();
        let mut screen_d1: Option<Arc<[Shape]>> = None;
        run_pass(&ctx, 1.0, &mut |painter| {
            screen_d1 = Some(rules.chart_screen_shapes_for_surface(
                painter,
                &sh,
                43,
                0,
                fonts_gen,
                0,
                r2,
                &sh.charts[0],
                DateSystem::D1900,
                false,
            ));
        });
        assert!(rules.charts_source.is_none(), "active doc_gen chart edit should unpin charts_source");
        sh.charts[0].title = "Drag2".into();
        let mut screen_d2: Option<Arc<[Shape]>> = None;
        run_pass(&ctx, 1.0, &mut |painter| {
            screen_d2 = Some(rules.chart_screen_shapes_for_surface(
                painter,
                &sh,
                44,
                0,
                fonts_gen,
                0,
                r2,
                &sh.charts[0],
                DateSystem::D1900,
                false,
            ));
        });
        assert!(!Arc::ptr_eq(screen_d1.as_ref().unwrap(), screen_d2.as_ref().unwrap()));
        // Next steady pass re-pins, and the following pass hits 0 fingerprints.
        let mut screen_settled: Option<Arc<[Shape]>> = None;
        run_pass(&ctx, 1.0, &mut |painter| {
            screen_settled = Some(rules.chart_screen_shapes_for_surface(
                painter,
                &sh,
                44,
                0,
                fonts_gen,
                0,
                r2,
                &sh.charts[0],
                DateSystem::D1900,
                false,
            ));
        });
        assert!(Arc::ptr_eq(screen_d2.as_ref().unwrap(), screen_settled.as_ref().unwrap()));
        assert!(rules.charts_source.is_some(), "settled pass must re-pin charts_source");
        let fp_settled = rules.chart_fp_computations;
        run_pass(&ctx, 1.0, &mut |painter| {
            let s = rules.chart_screen_shapes_for_surface(
                painter,
                &sh,
                44,
                0,
                fonts_gen,
                0,
                r2,
                &sh.charts[0],
                DateSystem::D1900,
                false,
            );
            assert!(Arc::ptr_eq(screen_settled.as_ref().unwrap(), &s));
        });
        assert_eq!(rules.chart_fp_computations, fp_settled);

        // 6) Resize / dark_canvas / DPI / fonts_gen changes must all invalidate!
        let mut screen_resized: Option<Arc<[Shape]>> = None;
        run_pass(&ctx, 1.0, &mut |painter| {
            screen_resized = Some(rules.chart_screen_shapes_for_surface(
                painter,
                &sh,
                44,
                0,
                fonts_gen,
                0,
                r3,
                &sh.charts[0],
                DateSystem::D1900,
                false,
            ));
        });
        assert!(!Arc::ptr_eq(screen_settled.as_ref().unwrap(), screen_resized.as_ref().unwrap()));

        let mut screen_dark: Option<Arc<[Shape]>> = None;
        run_pass(&ctx, 1.0, &mut |painter| {
            screen_dark = Some(rules.chart_screen_shapes_for_surface(
                painter,
                &sh,
                44,
                0,
                fonts_gen,
                0,
                r3,
                &sh.charts[0],
                DateSystem::D1900,
                true,
            ));
        });
        assert!(!Arc::ptr_eq(screen_resized.as_ref().unwrap(), screen_dark.as_ref().unwrap()));

        let mut screen_hidpi: Option<Arc<[Shape]>> = None;
        run_pass(&ctx, 2.0, &mut |painter| {
            screen_hidpi = Some(rules.chart_screen_shapes_for_surface(
                painter,
                &sh,
                44,
                0,
                fonts_gen,
                0,
                r3,
                &sh.charts[0],
                DateSystem::D1900,
                true,
            ));
        });
        assert!(!Arc::ptr_eq(screen_dark.as_ref().unwrap(), screen_hidpi.as_ref().unwrap()));

        let mut screen_fonts: Option<Arc<[Shape]>> = None;
        run_pass(&ctx, 2.0, &mut |painter| {
            screen_fonts = Some(rules.chart_screen_shapes_for_surface(
                painter,
                &sh,
                44,
                0,
                fonts_gen + 1,
                0,
                r3,
                &sh.charts[0],
                DateSystem::D1900,
                true,
            ));
        });
        assert!(!Arc::ptr_eq(screen_hidpi.as_ref().unwrap(), screen_fonts.as_ref().unwrap()));

        // 7) Clearing charts cache releases both map entries and SharedList source pin.
        rules.clear_charts_cache();
        assert!(!rules.has_charts_cache());
        assert!(rules.charts.is_empty());
    }

    #[test]
    fn chart_screen_cache_reuses_mesh_buffers_in_place_across_scroll_frames() {
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let fonts_gen = crate::system_fonts::generation();
        let mut sh = Sheet::new("ChartScroll");
        sh.charts.push(sheetcore::charts::Chart {
            kind: sheetcore::charts::ChartKind::Line,
            title: "Scroll Reuse".into(),
            series: vec![sheetcore::charts::Series {
                name: "S1".into(),
                cats: (0..64).map(|i| format!("P{i}")).collect(),
                vals: (0..64).map(|i| (i as f64 * 1.75).sin() * 100.0).collect(),
                marker: sheetcore::charts::MarkerStyle::Diamond,
                ..Default::default()
            }],
            legend: true,
            legend_pos: "r".into(),
            ..Default::default()
        });
        let mut rules = Rules::default();
        let size = Vec2::new(420.0, 260.0);
        let run_scroll = |rules: &mut Rules, origin: Pos2, keep_shapes: bool| -> (usize, Vec<usize>, Option<Arc<[Shape]>>) {
            let mut slice_ptr = 0usize;
            let mut mesh_ptrs = Vec::new();
            let mut kept = None;
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1400.0, 1000.0))),
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let painter = ui.painter();
                    let rect = Rect::from_min_size(origin, size);
                    let shapes = rules.chart_screen_shapes_for_surface(
                        painter,
                        &sh,
                        1,
                        0,
                        fonts_gen,
                        0,
                        rect,
                        &sh.charts[0],
                        DateSystem::D1900,
                        false,
                    );
                    slice_ptr = Arc::as_ptr(&shapes) as *const Shape as usize;
                    for s in shapes.iter() {
                        if let Shape::Mesh(m) = s {
                            mesh_ptrs.push(Arc::as_ptr(m) as usize);
                        }
                    }
                    painter.extend(shapes.iter().cloned());
                    if keep_shapes {
                        kept = Some(shapes);
                    }
                });
            });
            (slice_ptr, mesh_ptrs, kept)
        };

        // Frame 1: cold build + initial screen allocation.
        let (ptr1, meshes1, _) = run_scroll(&mut rules, Pos2::new(20.0, 30.0), false);
        assert!(!meshes1.is_empty(), "pre-tessellated chart must have Mesh shapes");
        assert_eq!(rules.chart_screen_inplace_reuses, 0);

        // Snapshot local vertices to verify zero mutation and zero drift.
        let local_snap: Vec<Vec<Pos2>> = rules
            .charts
            .values()
            .next()
            .expect("cached chart")
            .local
            .iter()
            .filter_map(|s| match s {
                Shape::Mesh(m) => Some(m.vertices.iter().map(|v| v.pos).collect()),
                _ => None,
            })
            .collect();

        // Frames 2..=20: consecutive scroll frames reuse the exact same Arc<[Shape]> and Arc<Mesh> buffers.
        let mut last_origin = Pos2::new(20.0, 30.0);
        for step in 1..20 {
            last_origin = Pos2::new(20.0 + step as f32 * 13.25, 30.0 + step as f32 * 7.5);
            let (ptr_n, meshes_n, _) = run_scroll(&mut rules, last_origin, false);
            assert_eq!(ptr_n, ptr1, "scroll step {step} must reuse outer Arc<[Shape]> in place");
            assert_eq!(meshes_n, meshes1, "scroll step {step} must reuse inner Arc<Mesh> buffers with zero allocation");
        }
        assert_eq!(rules.chart_screen_inplace_reuses, 19);

        // Verify exact vertex coordinates (zero floating-point drift) and immutable `entry.local`.
        let entry = rules.charts.values().next().expect("cached chart");
        let delta = last_origin.to_vec2();
        let mut mi = 0usize;
        for (l, s) in entry.local.iter().zip(entry.screen.as_ref().unwrap().1.iter()) {
            if let (Shape::Mesh(lm), Shape::Mesh(sm)) = (l, s) {
                assert_eq!(lm.vertices.len(), local_snap[mi].len());
                for (vi, (lv, sv)) in lm.vertices.iter().zip(sm.vertices.iter()).enumerate() {
                    assert_eq!(lv.pos, local_snap[mi][vi], "entry.local must remain untouched");
                    assert_eq!(sv.pos, lv.pos + delta, "zero float drift on vertex {vi}");
                }
                mi += 1;
            }
        }
        assert_eq!(mi, local_snap.len());

        // Split-pane safety: drawing the same chart at two different origins within ONE frame
        // must detach the second mesh instead of clobbering the first pane's already-submitted mesh.
        let local_first_mesh = rules
            .charts
            .values()
            .next()
            .unwrap()
            .local
            .iter()
            .find_map(|s| match s {
                Shape::Mesh(m) => Some(m.clone()),
                _ => None,
            })
            .unwrap();
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1400.0, 1000.0))),
            ..Default::default()
        };
        let o_a = Pos2::new(10.0, 10.0);
        let o_b = Pos2::new(310.0, 210.0);
        let _ = ctx.run(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let painter = ui.painter();
                let s_a = rules.chart_screen_shapes_for_surface(
                    painter,
                    &sh,
                    1,
                    0,
                    fonts_gen,
                    0,
                    Rect::from_min_size(o_a, size),
                    &sh.charts[0],
                    DateSystem::D1900,
                    false,
                );
                let first_mesh_a = s_a
                    .iter()
                    .find_map(|s| match s {
                        Shape::Mesh(m) => Some(m.clone()),
                        _ => None,
                    })
                    .unwrap();
                let bounds_a_before = first_mesh_a.calc_bounds();
                // Drop `s_a` (like `canvas.rs` does after `painter.extend`), keeping only the
                // painted `first_mesh_a` clone alive as egui's paint list does during the frame.
                drop(s_a);
                let s_b = rules.chart_screen_shapes_for_surface(
                    painter,
                    &sh,
                    1,
                    0,
                    fonts_gen,
                    0,
                    Rect::from_min_size(o_b, size),
                    &sh.charts[0],
                    DateSystem::D1900,
                    false,
                );
                let first_mesh_b = s_b
                    .iter()
                    .find_map(|s| match s {
                        Shape::Mesh(m) => Some(m.clone()),
                        _ => None,
                    })
                    .unwrap();
                assert!(!Arc::ptr_eq(&first_mesh_a, &first_mesh_b), "in-frame split pane must detach mesh");
                assert_eq!(first_mesh_a.calc_bounds(), bounds_a_before, "pane A mesh must not be clobbered");
                assert_eq!(first_mesh_b.vertices.len(), local_first_mesh.vertices.len());
                for (bv, lv) in first_mesh_b.vertices.iter().zip(local_first_mesh.vertices.iter()) {
                    assert_eq!(
                        bv.pos,
                        lv.pos + o_b.to_vec2(),
                        "pane B mesh must match its own origin with zero drift"
                    );
                }
            });
        });
    }

    #[test]
    fn chart_cache_stash_restore_drops_parked_screen_and_empty_sheet_clears_cache() {
        let _env = crate::test_env::TestEnv::new("chart-cache-stash-and-empty-cleanup");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        crate::install_fonts(&ctx);
        app.wb.sheets.push(Sheet::new("Sheet2"));
        app.wb.sheet_mut(0).charts.push(sheetcore::charts::Chart {
            kind: sheetcore::charts::ChartKind::Line,
            title: "Chart0".into(),
            series: vec![sheetcore::charts::Series {
                name: "S1".into(),
                cats: vec!["A".into(), "B".into(), "C".into()],
                vals: vec![3.0, 9.0, 6.0],
                ..Default::default()
            }],
            legend: true,
            anchor: (1, 1, 12, 6),
            legend_pos: "r".into(),
            ..Default::default()
        });
        let run_frame = |app: &mut SheetApp| {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1000.0, 700.0),
                )),
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| {
                egui::CentralPanel::default()
                    .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
            });
        };

        run_frame(&mut app);
        let local_ptr1 = app
            .caches
            .cf_inputs
            .charts
            .values()
            .next()
            .map(|e| {
                assert!(e.screen.is_some(), "active sheet must populate screen cache");
                Arc::as_ptr(&e.local) as *const Shape as usize
            })
            .expect("chart cached on Sheet 0");

        // Switch to Sheet 1: Sheet 0's stashed entry must drop screen shapes and SharedList pin.
        app.sheet_idx = 1;
        run_frame(&mut app);
        assert!(app.caches.cf_inputs.charts.is_empty());
        assert!(app.caches.cf_inputs.charts_source.is_none());
        let stashed = app
            .caches
            .cf_inputs
            .sheet_lru
            .iter()
            .find(|s| s.sheet_id == app.wb.sheets[0].identity)
            .expect("Sheet 0 stashed in sheet_lru");
        assert!(
            stashed.charts.values().all(|e| e.screen.is_none()),
            "parked sheet stash must release screen-space shapes to bound memory"
        );

        // Switch back to Sheet 0: local Arc<[Shape]> must be reused after one verification.
        app.sheet_idx = 0;
        run_frame(&mut app);
        let local_ptr2 = app
            .caches
            .cf_inputs
            .charts
            .values()
            .next()
            .map(|e| Arc::as_ptr(&e.local) as *const Shape as usize)
            .expect("chart restored on Sheet 0");
        assert_eq!(local_ptr1, local_ptr2, "restored sheet must reuse local Arc<[Shape]>");

        // Deleting all charts on active sheet must immediately clear chart cache + source pin (M9).
        app.wb.sheet_mut(0).charts.clear();
        run_frame(&mut app);
        assert!(
            !app.caches.cf_inputs.has_charts_cache(),
            "empty chart list must clear charts cache and release SharedList pin"
        );
    }

    #[test]
    fn cf_worker_resubmits_when_cf_definitions_change_with_same_cell_version() {
        let _env = crate::test_env::TestEnv::new("cf-worker-resubmit-cf-change");
        let ctx = egui::Context::default();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        app.workspace.has_open_workbook = true;

        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Text("Alpha".into()), formula: None });
            sh.set(500, 0, Cell { value: Value::Text("alpha".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("Beta".into()), formula: None });
            sh.set(600, 1, Cell { value: Value::Text("BETA".into()), formula: None });
            sh.cf.dxfs.push(cf::Dxf {
                fill: Some([255, 199, 206]),
                color: Some([156, 0, 6]),
                ..Default::default()
            });
            sh.cf.blocks.push(cf::CfBlock {
                ranges: vec![(0, 0, 1_048_575, 0)],
                rules: vec![cf::CfRule {
                    kind: cf::CfKind::Dup { unique: false, dxf: 0 },
                    stop: false,
                    priority: 1,
                }],
                pivot: false,
            });
        }

        let sh_id = app.wb.sheet(0).identity;
        let cell_ver = app.wb.sheet(0).cell_version().clone();
        let cf_v1 = app.wb.sheet(0).cf.clone();

        // Install a real CfStatsWorker whose `in_flight` holds `(doc_uid, sh_id, cell_ver, cf_v1)`
        // (simulating an in-flight job for cf_v1 when cf_v2 arrives without changing cell_version).
        let (stale_tx, stale_rx) = mpsc::channel::<CfStatsDone>();
        let mut worker = CfStatsWorker::new();
        worker.reply = Some((app.doc_uid, stale_rx));
        worker.in_flight = Some(CfStatsInFlight {
            doc_uid: app.doc_uid,
            sheet_id: sh_id,
            cells: cell_ver.clone(),
            cf: cf_v1,
        });
        app.caches.cf_inputs.cf_worker = Some(worker);
        app.caches.cf_inputs.active_doc_uid = app.doc_uid;

        // Add a second whole-column Dup rule on column B without modifying any cell values.
        app.wb.sheet_mut(0).cf.blocks.push(cf::CfBlock {
            ranges: vec![(0, 1, 1_048_575, 1)],
            rules: vec![cf::CfRule {
                kind: cf::CfKind::Dup { unique: false, dxf: 0 },
                stop: false,
                priority: 2,
            }],
            pivot: false,
        });
        app.doc_gen = app.doc_gen.wrapping_add(1);
        app.caches.cf_stats_gen = u64::MAX;
        assert_eq!(
            *app.wb.sheet(0).cell_version(),
            cell_ver,
            "adding CF rule must not change cell_version"
        );

        let outcome = app.caches.cf_inputs.refresh_responsive(
            &app.wb,
            0,
            app.wb.date_system,
            (app.doc_gen, app.wb.coord_epoch()),
            true,
            false,
            false,
            &ctx,
            &mut app.caches.cf_stats,
        );
        assert_eq!(outcome, CfRefreshOutcome::Full);
        assert!(
            stale_tx
                .send(CfStatsDone {
                    sheet_id: sh_id,
                    cells: cell_ver.clone(),
                    cf: cf::CfSheet::default(),
                    stats: cf::CfStats::default(),
                })
                .is_err(),
            "old cf_v1 reply receiver must have been replaced by a fresh cf_v2 submission"
        );
        assert_eq!(
            app.caches
                .cf_inputs
                .cf_worker
                .as_ref()
                .and_then(|w| w.in_flight.as_ref())
                .map(|f| f.cf.blocks.len()),
            Some(2),
            "in_flight must track the updated cf_v2 definitions"
        );

        // Wait for worker to settle cf_v2 and verify BOTH column A and column B case-insensitive counts.
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let _ = app.caches.cf_inputs.refresh_responsive(
                &app.wb,
                0,
                app.wb.date_system,
                (app.doc_gen, app.wb.coord_epoch()),
                false,
                false,
                false,
                &ctx,
                &mut app.caches.cf_stats,
            );
            if app
                .caches
                .cf_inputs
                .cf_worker
                .as_ref()
                .is_none_or(|w| w.in_flight.is_none())
                && app.caches.cf_stats.dup_text_count(1, "beta") == 2
            {
                break;
            }
            assert!(
                std::time::Instant::now() < until,
                "cf_v2 stats did not settle: {:?}",
                app.caches.cf_stats.dup_counts
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(app.caches.cf_stats.dup_text_count(0, "ALPHA"), 2);
        assert_eq!(app.caches.cf_stats.dup_text_count(1, "BETA"), 2);
    }

    #[test]
    fn split_pane_isolates_viewport_and_cf_cache_and_defers_union_prune() {
        let _env = crate::test_env::TestEnv::new("split-pane-cache-isolation");
        let ctx = egui::Context::default();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        {
            let sh = app.wb.sheet_mut(0);
            for r in 0..40u32 {
                sh.set(
                    r,
                    0,
                    sheetcore::Cell {
                        value: sheetcore::Value::Number(f64::from(r)),
                        formula: None,
                    },
                );
                for c in 1..16u32 {
                    sh.set(
                        r,
                        c,
                        sheetcore::Cell {
                            value: sheetcore::Value::Text(format!("r{r}c{c}").into()),
                            formula: None,
                        },
                    );
                }
            }
            sh.cf.dxfs.push(cf::Dxf {
                fill: Some([255, 220, 220]),
                ..Default::default()
            });
            let dxf = 0usize;
            sh.cf.blocks.push(cf::CfBlock {
                ranges: vec![(0, 0, 39, 0)],
                rules: vec![cf::CfRule {
                    priority: 1,
                    stop: false,
                    kind: cf::CfKind::CellIs {
                        op: cf::CfOp::Greater,
                        a: "10".into(),
                        b: String::new(),
                        dxf,
                    },
                }],
                pivot: false,
            });
        }
        app.doc.view.split_panes = Some((10, 4));
        let run_split_frame = |app: &mut crate::SheetApp, events: Vec<egui::Event>| {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 640.0))),
                events,
                ..Default::default()
            };
            ctx.run(input, |ctx| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ctx, |ui| app.draw_grid(ui, ctx));
            })
        };
        fn collect_unique_cell_texts(shapes: &[egui::epaint::ClippedShape]) -> std::collections::HashSet<String> {
            fn walk(s: &egui::Shape, out: &mut std::collections::HashSet<String>) {
                match s {
                    egui::Shape::Text(t) => {
                        let txt = t.galley.text();
                        if txt.starts_with('r') && txt.contains('c') {
                            out.insert(txt.to_owned());
                        }
                    }
                    egui::Shape::Vec(v) => {
                        for child in v {
                            walk(child, out);
                        }
                    }
                    _ => {}
                }
            }
            let mut out = std::collections::HashSet::new();
            for cs in shapes {
                walk(&cs.shape, &mut out);
            }
            out
        }

        // 第 1 帧通过真实 `draw_grid` 入口（自动 `.take()` / 恢复 `split_panes`）渲染全部 4 个拆分象限
        let out1 = run_split_frame(&mut app, Vec::new());
        assert_eq!(
            app.doc.view.split_panes,
            Some((10, 4)),
            "draw_grid must restore split_panes after dispatching draw_split_grid"
        );
        let active_key_f1 = app
            .caches
            .cf_inputs
            .grid
            .viewport
            .key
            .clone()
            .expect("active bottom-right quadrant must populate Tier-2 viewport key");
        assert!(
            !active_key_f1.is_split && active_key_f1.fx == 0 && active_key_f1.fy == 0,
            "inner active quadrant must NOT be double-split: is_split={}, fx={}, fy={}",
            active_key_f1.is_split,
            active_key_f1.fx,
            active_key_f1.fy
        );
        assert!(app.caches.cf_cache.is_some());
        for s in 0..3 {
            let key = app.caches.cf_inputs.grid.split_viewports[s]
                .as_ref()
                .and_then(|v| v.key.as_ref())
                .unwrap_or_else(|| panic!("split quadrant {s} must retain its own Tier-2 viewport key"));
            assert!(
                !key.is_split && key.fx == 0 && key.fy == 0,
                "split quadrant {s} must NOT be double-split: is_split={}, fx={}, fy={}",
                key.is_split,
                key.fx,
                key.fy
            );
            assert!(
                app.caches.cf_inputs.split_cf_caches[s].is_some(),
                "split quadrant {s} must retain its own cf_cache slot"
            );
        }

        // 校验 4 个象限的滚动锚点（按 (10, 4) 切分）与无二次拆分截断的完整覆盖
        let split_key = (app.doc_uid, app.wb.sheet(0).identity);
        let (cols, rows) = app.view_axes();
        let (active_pane, offsets_f1) = app
            .workspace
            .split_grids
            .get(&split_key)
            .expect("split grid state must be recorded")
            .active_and_offsets();
        assert_eq!(active_pane, 3, "initial active split quadrant must be bottom-right (3)");
        assert_eq!(offsets_f1[0], Vec2::ZERO, "top-left quadrant anchor must start at (0, 0)");
        assert!(
            (offsets_f1[1].x - cols.pos(4)).abs() < 1.0 && offsets_f1[1].y.abs() < 1.0,
            "top-right quadrant anchor must start at col 4: {:?}",
            offsets_f1[1]
        );
        assert!(
            offsets_f1[2].x.abs() < 1.0 && (offsets_f1[2].y - rows.pos(10)).abs() < 1.0,
            "bottom-left quadrant anchor must start at row 10: {:?}",
            offsets_f1[2]
        );
        assert!(
            (offsets_f1[3].x - cols.pos(4)).abs() < 1.0
                && (offsets_f1[3].y - rows.pos(10)).abs() < 1.0,
            "bottom-right quadrant anchor must start at (10, 4): {:?}",
            offsets_f1[3]
        );

        let unique_texts = collect_unique_cell_texts(&out1.shapes);
        for expected in ["r1c1", "r1c5", "r12c1", "r12c5"] {
            assert!(
                unique_texts.contains(expected),
                "all 4 quadrants must render distinct cells without double-split truncation (missing {expected}; count={})",
                unique_texts.len()
            );
        }
        assert!(
            unique_texts.len() >= 250,
            "real draw_grid split rendering must paint full 4-quadrant coverage, got only {} unique cell texts",
            unique_texts.len()
        );

        let vp_keys_frame1: Vec<_> = (0..3)
            .map(|s| app.caches.cf_inputs.grid.split_viewports[s].as_ref().unwrap().key.clone())
            .collect();
        // 第 2 帧静止重绘：每个象限都应命中各自的 Tier-2 viewport 与 cf_cache，不得互相覆盖
        let _ = run_split_frame(&mut app, Vec::new());
        let vp_keys_frame2: Vec<_> = (0..3)
            .map(|s| app.caches.cf_inputs.grid.split_viewports[s].as_ref().unwrap().key.clone())
            .collect();
        assert!(vp_keys_frame1 == vp_keys_frame2, "split pane Tier-2 viewport keys must stay stable across idle frames");
        assert!(
            app.caches.cf_inputs.grid.viewport.key.as_ref() == Some(&active_key_f1),
            "active quadrant Tier-2 viewport key must stay stable across idle frames"
        );

        // 验证两个象限独立滚动与跨象限命中测试（左上象限 0 vs 右下象限 3）
        let q0_rect = app
            .interaction
            .split_grid_hits
            .iter()
            .min_by(|a, b| {
                (a.rect.min.x + a.rect.min.y)
                    .partial_cmp(&(b.rect.min.x + b.rect.min.y))
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .expect("top-left quadrant hit snapshot must be recorded")
            .content_rect;
        let q3_rect = app
            .interaction
            .last_grid_hit
            .as_ref()
            .expect("bottom-right active quadrant hit snapshot must be recorded")
            .content_rect;
        let q0_pt = Pos2::new(q0_rect.left() + 80.0, q0_rect.top() + 30.0);
        let q3_pt = Pos2::new(q3_rect.left() + 80.0, q3_rect.top() + 30.0);

        // 1) 在左上象限悬停并滚轮向下滚动：仅左上象限垂直偏移增长，右下象限偏移保持不变
        let (_, offsets_before_wheel) = app.workspace.split_grids[&split_key].active_and_offsets();
        let _ = run_split_frame(&mut app, vec![egui::Event::PointerMoved(q0_pt)]);
        let _ = run_split_frame(
            &mut app,
            vec![
                egui::Event::PointerMoved(q0_pt),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: Vec2::new(0.0, -80.0),
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        let _ = run_split_frame(&mut app, vec![egui::Event::PointerMoved(q0_pt)]);
        let (_, offsets_after_wheel) = app.workspace.split_grids[&split_key].active_and_offsets();
        assert!(
            offsets_after_wheel[0].y > offsets_before_wheel[0].y + 1.0,
            "scrolling top-left pane must advance pane 0 scroll.y: before={:?}, after={:?}",
            offsets_before_wheel[0],
            offsets_after_wheel[0]
        );
        assert!(
            (offsets_after_wheel[3].y - offsets_before_wheel[3].y).abs() < 0.01,
            "scrolling top-left pane must not move bottom-right pane 3: before={:?}, after={:?}",
            offsets_before_wheel[3],
            offsets_after_wheel[3]
        );

        // 2) 跨象限坐标命中与点击切焦点
        let q0_hit = app
            .grid_cell_at_pos(q0_pt)
            .expect("top-left pane hit test must resolve a cell");
        let q3_hit = app
            .grid_cell_at_pos(q3_pt)
            .expect("bottom-right pane hit test must resolve a cell");
        assert!(
            q0_hit.1 < 4 && q0_hit.0 >= 1,
            "scrolled top-left pane hit must land in left columns (<4) at scrolled row: {q0_hit:?}"
        );
        assert!(
            q3_hit.0 >= 10 && q3_hit.1 >= 4,
            "bottom-right pane hit must land at row >= 10, col >= 4: {q3_hit:?}"
        );
        let mut click_at = |app: &mut SheetApp, pos: Pos2| {
            let _ = run_split_frame(app, vec![egui::Event::PointerMoved(pos)]);
            let _ = run_split_frame(
                app,
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
            let _ = run_split_frame(
                app,
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
        };
        click_at(&mut app, q0_pt);
        assert_eq!(app.workspace.split_grids[&split_key].active_and_offsets().0, 0);
        assert_eq!(app.sel, q0_hit, "clicking top-left pane must select its hit cell");
        click_at(&mut app, q3_pt);
        assert_eq!(app.workspace.split_grids[&split_key].active_and_offsets().0, 3);
        assert_eq!(app.sel, q3_hit, "clicking bottom-right pane must select its hit cell");

        // 验证联合延迟淘汰：两个相距 >128 行的象限在超过 24,576 格时均被保留，不会互相驱逐
        let mut grid = RetainedGridCache::default();
        let dummy_cell = PreparedCell {
            width_bits: 72.0f32.to_bits(),
            height_bits: 18.0f32.to_bits(),
            verified_rev: 1,
            style_id: 0,
            cf_overlay: None,
            cell_snap: None,
            has_link: false,
            has_rich: false,
            depends_on_row_neighbors: false,
            bg_fill: None,
            pattern: None,
            cf_bar: None,
            diagonal: None,
            borders: [Border::default(); 4],
            cf_icon: None,
            accounting_line: None,
            spark_idx: None,
            has_cell_image: false,
            text: PreparedText::Empty,
        };
        for r in 0..25_000u32 {
            grid.cells.insert((r, 0), dummy_cell.clone());
        }
        grid.begin_split_frame();
        grid.record_split_visible_band(5, 25, 0);
        grid.prune_distant_rows_or_defer(5, 25, 0);
        assert_eq!(grid.cells.len(), 25_000, "split frame must defer pruning until all quadrants finish");
        grid.record_split_visible_band(10_000, 10_020, 0);
        grid.prune_distant_rows_or_defer(10_000, 10_020, 0);
        grid.finish_split_frame();
        assert!(grid.cells.contains_key(&(10, 0)), "top split pane rows must be kept");
        assert!(grid.cells.contains_key(&(10_010, 0)), "bottom split pane rows (>128 apart) must be kept");
        assert!(!grid.cells.contains_key(&(5_000, 0)), "far unviewed rows must be pruned");
    }

    #[test]
    fn allow_dup_fallback_disabled_for_large_stat_area() {
        let mut rules = Rules::default();
        assert!(rules.allow_dup_fallback(false));
        rules.stat_area = 100_000;
        assert!(!rules.allow_dup_fallback(false), "large stat_area must never trigger sync Dup fallback");
        assert!(rules.allow_dup_fallback(true), "dumping mode may evaluate synchronously");
    }

    #[test]
    fn conditional_formats_read_formula_results_instead_of_calculating_them() {
        let _env = crate::test_env::TestEnv::new("cf-reads-formula-results");
        let ctx = egui::Context::default();
        let mut app = crate::shared_perf_tests::start(&ctx);
        let sh = app.wb.sheet_mut(0);
        for r in 0..40u32 {
            // The stored results differ from what the formulas would give, so the source shows.
            sh.set(r, 3, sheetcore::Cell { value: sheetcore::Value::Number(5.0), formula: Some("=ROW()".into()) });
        }
        sh.cf.dxfs.push(cf::Dxf { fill: Some([255, 0, 0]), ..Default::default() });
        sh.cf.blocks.push(cf::CfBlock {
            ranges: vec![(0, 3, 39, 3)],
            rules: vec![cf::CfRule {
                priority: 1,
                stop: false,
                kind: cf::CfKind::Expr { formula: "=COUNTIF($D$1:$D$40,$D1)=40".into(), dxf: 0 },
            }],
            pivot: false,
        });
        let mut frame = eframe::Frame::_new_kittest();
        for _ in 0..4 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1440.0, 900.0))),
                ..Default::default()
            };
            let _ = ctx.run(input, |ctx| eframe::App::update(&mut *app, ctx, &mut frame));
        }
        let shown = &app.caches.cf_cache.as_ref().expect("formats were evaluated").1;
        for r in 0..10 {
            assert_eq!(shown.get(&(r, 3)).and_then(|o| o.fill), Some([255, 0, 0]), "row {r}");
        }

        let mut formulas = sheetcore::formula::RuleFormulas::default();
        let limit = eval_cfvo_formula_with(&app.wb, 0, &mut formulas, &mut None, "=MAX($D$1:$D$40)", 0, 0);
        assert_eq!(limit, Some(sheetcore::Value::Number(5.0)));
    }

    #[test]
    fn cross_sheet_formula_cfvo_and_sync_to_async_visual_rev_stay_consistent() {
        let _env = crate::test_env::TestEnv::new("cf-cross-sheet-cfvo-sync-async");
        let ctx = egui::Context::default();
        let mut wb = Workbook::new_blank();
        wb.sheets.push(Sheet::new("Sheet2"));
        wb.sheet_mut(1).set(0, 0, sheetcore::Cell { value: sheetcore::Value::Number(100.0), formula: None });
        for r in 0..5u32 {
            wb.sheet_mut(0).set(r, 0, sheetcore::Cell { value: sheetcore::Value::Number((r + 1) as f64 * 10.0), formula: None });
        }
        wb.sheet_mut(0).cf.blocks.push(cf::CfBlock {
            ranges: vec![(0, 0, 4, 0)],
            rules: vec![cf::CfRule {
                priority: 1,
                stop: false,
                kind: cf::CfKind::Bar {
                    color: [80, 140, 220],
                    neg_color: None,
                    min: cf::Cfvo { exclusive: false, kind: cf::CfvoKind::Num, val: 0.0, formula: String::new() },
                    max: cf::Cfvo { exclusive: false, kind: cf::CfvoKind::Formula, val: 0.0, formula: "=Sheet2!$A$1".into() },
                    show_value: true,
                },
            }],
            pivot: false,
        });

        let bar_at_a5 = |wb: &Workbook, stats: &cf::CfStats| {
            let sh = wb.sheet(0);
            let mut formulas = sheetcore::formula::RuleFormulas::default();
            let mut calc = None;
            cf::overlay_at_with_eval(&sh.cf, stats, sh, 4, 0, |f, r, c| {
                eval_cfvo_formula_with(wb, 0, &mut formulas, &mut calc, f, r, c)
            }).bar.unwrap().0
        };
        let mut rules = Rules::default();
        let mut stats = cf::CfStats::default();
        let out1 = rules.refresh_responsive(&wb, 0, wb.date_system, (1, 0), false, false, false, &ctx, &mut stats);
        assert_eq!(out1, CfRefreshOutcome::Full);
        assert_eq!(bar_at_a5(&wb, &stats), 0.5);
        let rev_after_sync = stats.visual_rev();
        assert_ne!(rev_after_sync, 0, "sync refresh must bump visual_rev to prevent async desync");

        // 编辑 Sheet2!$A$1（Sheet1 本身 cell_version 不变）：refresh_responsive 必须返回 Full 以刷新跨表 CFVO
        wb.sheet_mut(1).set(0, 0, sheetcore::Cell { value: sheetcore::Value::Number(200.0), formula: None });
        let out2 = rules.refresh_responsive(&wb, 0, wb.date_system, (2, 0), false, false, false, &ctx, &mut stats);
        assert_eq!(out2, CfRefreshOutcome::Full);
        assert_eq!(bar_at_a5(&wb, &stats), 0.25);

        // 验证 sync -> async 转换：先大范围走后台算得 rev_w，再模拟同步路径改写 UI stats（新 rev_s != rev_w），
        // 下一次后台返回相同旧数据的 worker 结果时不得因 visual_rev 撞等而被丢弃。
        wb.sheet_mut(0).cf.blocks[0].ranges = vec![(0, 0, 9_999, 0)];
        let _ = rules.refresh_responsive(&wb, 0, wb.date_system, (3, 0), true, false, false, &ctx, &mut stats);
        // 等待 worker 完成
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let mut applied = false;
        while std::time::Instant::now() < deadline {
            if rules.refresh_responsive(&wb, 0, wb.date_system, (3, 0), false, false, false, &ctx, &mut stats)
                == CfRefreshOutcome::Full
            {
                applied = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(applied, "async worker stats must apply after sync->async transition");
        assert_ne!(stats.visual_rev(), rev_after_sync);
        assert_eq!(bar_at_a5(&wb, &stats), 0.25);
    }

    #[test]
    fn cf_viewport_cache_reuses_containers_and_arc_font_across_scroll() {
        let _env = crate::test_env::TestEnv::new("f36-cf-viewport-reuse");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        {
            let sh = app.wb.sheet_mut(0);
            for r in 0..80u32 {
                sh.set(r, 0, Cell { value: Value::Number((r + 1) as f64 * 10.0), formula: None });
            }
            sh.cf.dxfs.push(cf::Dxf {
                fill: Some([255, 220, 220]),
                font: Some("宋体".into()),
                bold: true,
                ..Default::default()
            });
            sh.cf.blocks.push(cf::CfBlock {
                ranges: vec![(0, 0, 80, 0)],
                rules: vec![cf::CfRule {
                    priority: 1,
                    stop: false,
                    kind: cf::CfKind::CellIs {
                        op: cf::CfOp::Greater,
                        a: "5".into(),
                        b: String::new(),
                        dxf: 0,
                    },
                }],
                pivot: false,
            });
        }
        let run_frame = |app: &mut SheetApp| {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 420.0))),
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
            });
        };

        run_frame(&mut app);
        // CF 求值有单帧时间预算，机器繁忙时首帧可能只算了一部分。
        while app.caches.cf_cache.as_ref().is_some_and(|(key, _, _)| key.6 == Some(u32::MAX)) {
            run_frame(&mut app);
        }
        // 新建的 HashSet 会换一套随机哈希种子，用它识别容器是否被复用。
        // 不比较容量下限：retain 之后的剩余容量随哈希分布而变。
        let probe = |seen: &std::collections::HashSet<(u32, u32)>| {
            std::hash::BuildHasher::hash_one(seen.hasher(), (0u32, 0u32))
        };
        let (arc_ptr_0, font_ptr_r5_0, cap_seen_0, seen_id_0) = {
            let (_, map_arc, seen) = app.caches.cf_cache.as_ref().expect("cf_cache populated");
            assert!(map_arc.contains_key(&(0, 0)));
            let f_ptr = map_arc
                .get(&(5, 0))
                .and_then(|ov| ov.font.as_ref())
                .map(|a| Arc::as_ptr(a) as *const u8 as usize)
                .expect("row 5 CF overlay carries Arc<str> font");
            (Arc::as_ptr(map_arc) as usize, f_ptr, seen.capacity(), probe(seen))
        };

        // Scroll down by 2 rows: cf_key changes, but containers and still-visible overlays are reused in place.
        app.doc.view.scroll.y += 45.0;
        run_frame(&mut app);
        let (arc_ptr_1, font_ptr_r5_1, cap_seen_1, seen_id_1) = {
            let (_, map_arc, seen) = app.caches.cf_cache.as_ref().expect("cf_cache populated");
            assert!(!map_arc.contains_key(&(0, 0)), "scrolled-out row 0 must be pruned");
            assert!(!seen.contains(&(0, 0)), "scrolled-out row 0 must be pruned from seen set");
            let f_ptr = map_arc
                .get(&(5, 0))
                .and_then(|ov| ov.font.as_ref())
                .map(|a| Arc::as_ptr(a) as *const u8 as usize)
                .expect("still-visible row 5 must keep overlay");
            (Arc::as_ptr(map_arc) as usize, f_ptr, seen.capacity(), probe(seen))
        };
        assert_eq!(arc_ptr_1, arc_ptr_0, "scroll must reuse cf_cache Arc<HashMap> in place");
        assert_eq!(font_ptr_r5_1, font_ptr_r5_0, "still-visible row must keep exact Arc<str> font without re-cloning");
        assert_eq!(seen_id_1, seen_id_0, "scroll must reuse the seen HashSet in place");
        assert!(cap_seen_1 <= cap_seen_0 * 2 + 64, "seen HashSet must not grow without bound");
    }

    #[test]
    fn spark_cache_reuses_series_and_shapes_and_refreshes_on_cross_sheet_edit() {
        let _env = crate::test_env::TestEnv::new("f38-spark-series-shapes-cache");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let mut src = Sheet::new("SparkData");
        src.set(0, 0, Cell { value: Value::Number(10.0), formula: None });
        src.set(0, 1, Cell { value: Value::Number(40.0), formula: None });
        src.set(0, 2, Cell { value: Value::Number(25.0), formula: None });
        app.wb.sheets.push(src);
        let sp = sheetcore::sparkline::Sparkline {
            r: 0,
            c: 0,
            source_sheet: Some("SparkData".into()),
            rect: (0, 0, 0, 2),
            markers: true,
            ..Default::default()
        };
        let r1 = Rect::from_min_size(Pos2::new(10.0, 10.0), Vec2::new(72.0, 20.0));
        let r2 = Rect::from_min_size(Pos2::new(10.0, 34.0), Vec2::new(72.0, 20.0));
        let pal = crate::theme::palette();

        // 1) Cold build builds series once and shapes once.
        let s1 = app
            .caches
            .cf_inputs
            .sparks
            .get_or_build_shapes(&app.wb, 0, &sp, r1, 1.0, pal);
        assert!(!s1.is_empty());
        assert_eq!(app.caches.cf_inputs.sparks.series_builds, 1);
        assert_eq!(app.caches.cf_inputs.sparks.shape_builds, 1);

        // 2) Steady frame (hover / blink / Tier-2 hit): zero series rebuild, zero shape rebuild, exact Arc reuse.
        let s2 = app
            .caches
            .cf_inputs
            .sparks
            .get_or_build_shapes(&app.wb, 0, &sp, r1, 1.0, pal);
        assert!(Arc::ptr_eq(&s1, &s2));
        assert_eq!(app.caches.cf_inputs.sparks.series_builds, 1);
        assert_eq!(app.caches.cf_inputs.sparks.shape_builds, 1);

        // 3) Scroll frame (rect changes, data unchanged): reuses cached series, rebuilds shapes once.
        let s3 = app
            .caches
            .cf_inputs
            .sparks
            .get_or_build_shapes(&app.wb, 0, &sp, r2, 1.0, pal);
        assert!(!Arc::ptr_eq(&s2, &s3));
        assert_eq!(app.caches.cf_inputs.sparks.series_builds, 1);
        assert_eq!(app.caches.cf_inputs.sparks.shape_builds, 2);

        // 4) Cross-sheet data edit on SparkData (sheet 0 untouched): MUST detect CellVersion change & refresh!
        app.wb.sheets[1].set(0, 1, Cell { value: Value::Number(100.0), formula: None });
        let s4 = app
            .caches
            .cf_inputs
            .sparks
            .get_or_build_shapes(&app.wb, 0, &sp, r2, 1.0, pal);
        assert!(!Arc::ptr_eq(&s3, &s4), "cross-sheet edit must invalidate cached sparkline shapes");
        assert_eq!(app.caches.cf_inputs.sparks.series_builds, 2);
        assert_eq!(app.caches.cf_inputs.sparks.shape_builds, 3);
    }

    #[test]
    fn header_and_cell_galley_caches_use_split_two_gen_eviction() {
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let fonts_gen = crate::system_fonts::generation();
        let mut rules = Rules::default();
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0))),
            ..Default::default()
        };
        let _ = ctx.run(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let painter = ui.painter();
                let atlas = FontAtlasId::current(ctx);
                let font = egui::FontId::proportional(12.0);
                let col = Color32::BLACK;

                // Populate column headers A..Z.
                let col_a = rules.header_galley_with_atlas(painter, &font, fonts_gen, &atlas, true, 0, col);
                let col_z = rules.header_galley_with_atlas(painter, &font, fonts_gen, &atlas, true, 25, col);

                // Scroll through 1,500 row headers (past 512 generation threshold multiple times).
                let mut row_510 = None;
                for r in 0..512u32 {
                    let g = rules.header_galley_with_atlas(painter, &font, fonts_gen, &atlas, false, r, col);
                    if r == 510 {
                        row_510 = Some(g);
                    }
                }
                // Trigger 1st generation rotation (insert row 512): row 510 is still warm in `prev` and promotes cleanly!
                let _ = rules.header_galley_with_atlas(painter, &font, fonts_gen, &atlas, false, 512, col);
                let row_510_after = rules.header_galley_with_atlas(painter, &font, fonts_gen, &atlas, false, 510, col);
                assert!(
                    Arc::ptr_eq(row_510.as_ref().unwrap(), &row_510_after),
                    "recent row header must promote from previous generation without re-layout"
                );
                for r in 513..1_500u32 {
                    let _ = rules.header_galley_with_atlas(painter, &font, fonts_gen, &atlas, false, r, col);
                }
                // Column headers MUST remain completely untouched by row scrolling!
                let col_a_after = rules.header_galley_with_atlas(painter, &font, fonts_gen, &atlas, true, 0, col);
                let col_z_after = rules.header_galley_with_atlas(painter, &font, fonts_gen, &atlas, true, 25, col);
                assert!(Arc::ptr_eq(&col_a, &col_a_after), "row scroll must not evict column header A");
                assert!(Arc::ptr_eq(&col_z, &col_z_after), "row scroll must not evict column header Z");

                // Cell galley 2-gen rotation preserves hot entry across the half-cap boundary.
                let mut g_hot = None;
                for i in 0..1_024u32 {
                    let s = format!("cell-{i}");
                    let g = rules.cell_galley_with_atlas(painter, fonts_gen, &atlas, &s, &font, col, false, 0);
                    if i == 1_023 {
                        g_hot = Some(g);
                    }
                }
                // Trigger rotation with entry 1024, then re-query 1023 -> promoted with exact Arc reuse!
                let _ = rules.cell_galley_with_atlas(painter, fonts_gen, &atlas, "cell-1024", &font, col, false, 0);
                let g_hot_after = rules.cell_galley_with_atlas(painter, fonts_gen, &atlas, "cell-1023", &font, col, false, 0);
                assert!(
                    Arc::ptr_eq(g_hot.as_ref().unwrap(), &g_hot_after),
                    "hot cell galley must survive generation rotation via warm prev map"
                );
            });
        });
    }

    #[test]
    fn f40_paste_with_cf_and_mutate_cf_preserve_unrelated_caches_and_refresh_grid() {
        let _env = crate::test_env::TestEnv::new("f40-fine-grained-render-invalidation");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        crate::install_fonts(&ctx);
        // Add Sheet2 so we can verify `sheet_lru` retains untouched Sheet2 across CF edits & CF pastes on Sheet1.
        let mut sh2 = Sheet::new("Sheet2");
        sh2.set(0, 0, Cell { value: Value::Text("保留的表2缓存".into()), formula: None });
        app.wb.sheets.push(sh2);

        // Add a chart and CF rule on Sheet1.
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Number(100.0), formula: None });
            sh.set(0, 1, Cell { value: Value::Number(5.0), formula: None });
            sh.charts.push(sheetcore::charts::Chart {
                kind: sheetcore::charts::ChartKind::Line,
                title: "KeepChart".into(),
                series: vec![sheetcore::charts::Series {
                    name: "S1".into(),
                    cats: vec!["A".into(), "B".into()],
                    vals: vec![1.0, 2.0],
                    ..Default::default()
                }],
                anchor: (4, 4, 14, 9),
                ..Default::default()
            });
            sh.cf.dxfs.push(cf::Dxf {
                fill: Some([255, 180, 180]),
                ..Default::default()
            });
            sh.cf.blocks.push(cf::CfBlock {
                ranges: vec![(0, 0, 0, 0)],
                rules: vec![cf::CfRule {
                    priority: 1,
                    stop: false,
                    kind: cf::CfKind::CellIs {
                        op: cf::CfOp::Greater,
                        a: "50".into(),
                        b: String::new(),
                        dxf: 0,
                    },
                }],
                pivot: false,
            });
        }
        let run_frame = |app: &mut SheetApp| {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1000.0, 600.0))),
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
            });
        };

        // Warm Sheet2 into `sheet_lru`, then switch back to Sheet1 and warm charts + cell_galleys + view_axes.
        app.sheet_idx = 1;
        run_frame(&mut app);
        app.sheet_idx = 0;
        run_frame(&mut app);

        assert!(!app.caches.cf_inputs.sheet_lru.is_empty(), "Sheet2 must be in sheet_lru");
        assert!(app.caches.cf_inputs.has_charts_cache(), "Sheet1 chart must be cached");
        assert!(!app.caches.cf_inputs.cell_galleys.is_empty(), "cell_galleys must be populated");
        assert!(app.caches.view_axes_cache.borrow().is_some(), "view_axes_cache must be populated");
        assert_eq!(
            app.caches.cf_inputs.grid.cells.get(&(0, 0)).and_then(|c| c.cf_overlay.as_ref()).and_then(|o| o.fill),
            Some([255, 180, 180])
        );
        app.caches.invalid_gen = 777;

        // 1) Normal paste carrying CF from A1 to B1: must invalidate CF only, preserving sheet_lru / charts / cell_galleys / view_axes / invalid_gen.
        app.sel = (0, 0);
        app.sel_end = (0, 0);
        app.clip_copy(false, &ctx);
        app.sel = (0, 1);
        app.sel_end = (0, 1);
        app.clip_paste(false, None);

        assert_eq!(app.caches.cf_stats_gen, u64::MAX, "CF paste must invalidate cf_stats_gen");
        assert!(app.caches.cf_cache.is_none(), "CF paste must invalidate cf_cache");
        assert_eq!(app.caches.invalid_gen, 777, "CF-only paste must NOT invalidate DV invalid_gen");
        assert!(!app.caches.cf_inputs.sheet_lru.is_empty(), "CF paste must NOT clear unrelated sheet_lru");
        assert!(app.caches.cf_inputs.has_charts_cache(), "CF paste must NOT clear charts cache");
        assert!(!app.caches.cf_inputs.cell_galleys.is_empty(), "CF paste must NOT clear cell_galleys");
        assert!(app.caches.view_axes_cache.borrow().is_some(), "CF paste must NOT clear view_axes_cache");

        // Next frame renders B1 with the pasted CF fill!
        run_frame(&mut app);
        assert_eq!(
            app.caches.cf_inputs.grid.cells.get(&(0, 1)).and_then(|c| c.cf_overlay.as_ref()).and_then(|o| o.fill),
            Some([255, 180, 180]),
            "pasted B1 must refresh and display CF fill on next frame"
        );

        // 2) Mutating a CF rule via `mutate_cf`: must invalidate CF & refresh grid on next frame,
        //    without clearing sheet_lru / charts / cell_galleys / view_axes / invalid_gen.
        app.caches.invalid_gen = 888;
        let ok = app.mutate_cf("修改条件格式颜色", |cf| {
            cf.dxfs[0].fill = Some([120, 220, 160]);
            true
        });
        assert!(ok);
        assert_eq!(app.caches.cf_stats_gen, u64::MAX, "mutate_cf must invalidate cf_stats_gen");
        assert!(app.caches.cf_cache.is_none(), "mutate_cf must invalidate cf_cache");
        assert_eq!(app.caches.invalid_gen, 888, "mutate_cf must NOT invalidate DV invalid_gen");
        assert!(!app.caches.cf_inputs.sheet_lru.is_empty(), "mutate_cf must NOT clear sheet_lru");
        assert!(app.caches.cf_inputs.has_charts_cache(), "mutate_cf must NOT clear charts cache");
        assert!(!app.caches.cf_inputs.cell_galleys.is_empty(), "mutate_cf must NOT clear cell_galleys");
        assert!(app.caches.view_axes_cache.borrow().is_some(), "mutate_cf must NOT clear view_axes_cache");

        run_frame(&mut app);
        assert_eq!(
            app.caches.cf_inputs.grid.cells.get(&(0, 0)).and_then(|c| c.cf_overlay.as_ref()).and_then(|o| o.fill),
            Some([120, 220, 160]),
            "grid must render updated CF rule color after mutate_cf"
        );

        // 3) DV-only edit via `replace_validation_rule`: invalidates DV only, preserving CF / sheet_lru / charts / cell_galleys / view_axes.
        let cf_gen_before_dv = app.caches.cf_stats_gen;
        assert_ne!(cf_gen_before_dv, u64::MAX);
        app.caches.invalid_gen = 999;
        assert!(app.replace_validation_rule(
            (2, 0, 2, 0),
            Some(sheetcore::dv::DataValidation {
                kind: sheetcore::dv::DvKind::List,
                f1: "\"A,B\"".into(),
                ..Default::default()
            }),
        ));
        assert_eq!(app.caches.invalid_gen, u64::MAX, "DV edit must invalidate invalid_gen");
        assert_eq!(app.caches.cf_stats_gen, cf_gen_before_dv, "DV edit must NOT invalidate cf_stats_gen");
        assert!(app.caches.cf_cache.is_some(), "DV edit must NOT clear cf_cache");
        assert!(!app.caches.cf_inputs.sheet_lru.is_empty(), "DV edit must NOT clear sheet_lru");
        assert!(app.caches.cf_inputs.has_charts_cache(), "DV edit must NOT clear charts cache");
        assert!(!app.caches.cf_inputs.cell_galleys.is_empty(), "DV edit must NOT clear cell_galleys");
        assert!(app.caches.view_axes_cache.borrow().is_some(), "DV edit must NOT clear view_axes_cache");
    }

    #[test]
    fn f41_scratch_builders_reuse_capacity_and_tier2_replay_stays_non_empty() {
        let _env = crate::test_env::TestEnv::new("f41-scratch-builders-and-tier2-replay");
        // 1) Unit test: BatchRecorder preserves primary capacity on flush AND replay_into never clears batches.
        let clip = Rect::from_min_size(Pos2::ZERO, Vec2::new(200.0, 200.0));
        let mut scratch_rec = BatchRecorder::default();
        let mut out_rec = BatchRecorder::default();
        for i in 0..64 {
            scratch_rec.push_quadrant(
                clip,
                clip,
                Shape::rect_filled(
                    Rect::from_min_size(Pos2::new(i as f32, 0.0), Vec2::splat(4.0)),
                    0.0,
                    Color32::RED,
                ),
            );
        }
        let cap_before = scratch_rec.primary.as_ref().unwrap().1.capacity();
        scratch_rec.flush_preserving_capacity(&mut out_rec);
        assert_eq!(out_rec.batches.len(), 1);
        assert_eq!(out_rec.batches[0].1.len(), 64);
        assert!(
            scratch_rec.primary.as_ref().unwrap().1.capacity() >= cap_before,
            "flush_preserving_capacity must retain primary Vec capacity"
        );
        // Push into a new clip on next quadrant -> reuses the exact same backing buffer without reallocating!
        let clip2 = Rect::from_min_size(Pos2::new(10.0, 10.0), Vec2::new(200.0, 200.0));
        let ptr_before = scratch_rec.primary.as_ref().unwrap().1.as_ptr();
        scratch_rec.push_quadrant(clip2, clip2, Shape::Noop);
        assert_eq!(scratch_rec.primary.as_ref().unwrap().1.as_ptr(), ptr_before);
        assert_eq!(scratch_rec.primary.as_ref().unwrap().0, clip2);

        // 2) Unit test: QuadrantBorderBuilder recycles vec_pool and keeps map capacity across flushes.
        let mut bb = QuadrantBorderBuilder::default();
        let thin = [Border { style: 1, color: [0, 0, 0] }; 4];
        let pal = crate::theme::palette();
        for r in 0..20 {
            bb.add_cell_borders(
                Rect::from_min_size(Pos2::new(0.0, r as f32 * 20.0), Vec2::new(60.0, 20.0)),
                &thin,
            );
        }
        let m1 = bb.finish_and_clear_with_palette(pal).expect("border mesh 1");
        assert!(!bb.vec_pool.is_empty(), "border builder must recycle segment vecs into pool");
        assert!(bb.horiz.is_empty() && bb.vert.is_empty(), "maps must be cleared after finish");
        let h_cap = bb.horiz.capacity();
        for r in 0..20 {
            bb.add_cell_borders(
                Rect::from_min_size(Pos2::new(0.0, r as f32 * 20.0), Vec2::new(60.0, 20.0)),
                &thin,
            );
        }
        let m2 = bb.finish_and_clear_with_palette(pal).expect("border mesh 2");
        assert_eq!(m1.vertices.len(), m2.vertices.len(), "reused border builder must emit identical mesh");
        assert_eq!(bb.horiz.capacity(), h_cap, "horiz map capacity reused across quadrants");

        // 3) Integration test: Tier-2 replay stays non-empty (no blank grid!) across body + frozen panes,
        //    and scrolling reuses `grid.scratch` capacities.
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let bd_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
            border: thin,
            fill: Some([240, 245, 255]),
            ..Default::default()
        });
        {
            let sh = app.wb.sheet_mut(0);
            sh.freeze = Some((1, 1));
            for r in 0..30u32 {
                for c in 0..6u32 {
                    sh.set(r, c, Cell { value: Value::Text(format!("R{r}C{c}").into()), formula: None });
                    sh.set_style(r, c, bd_sid);
                }
            }
        }
        let run_frame = |app: &mut SheetApp| -> usize {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 500.0))),
                ..Default::default()
            };
            let full = ctx.run(raw, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
            });
            full.shapes.len()
        };

        let shapes_cold = run_frame(&mut app);
        assert!(shapes_cold > 0);
        assert!(!app.caches.cf_inputs.grid.viewport.body_batches.is_empty(), "body_batches must survive replay_into");
        assert!(!app.caches.cf_inputs.grid.viewport.frozen_batches.is_empty(), "frozen_batches must survive replay_into");
        assert!(app.caches.cf_inputs.grid.viewport.key.is_some());
        let body_shapes_cached: usize = app
            .caches
            .cf_inputs
            .grid
            .viewport
            .body_batches
            .iter()
            .map(|(_, v)| v.len())
            .sum();
        assert!(body_shapes_cached > 0);

        // Steady frame -> Tier-2 viewport hit: MUST NOT be blank!
        let shapes_hit = run_frame(&mut app);
        assert!(
            shapes_hit >= shapes_cold / 2 && shapes_hit > 0,
            "Tier-2 hit frame must replay full shapes (cold={shapes_cold}, hit={shapes_hit})"
        );
        assert!(
            !app.caches.cf_inputs.grid.viewport.body_batches.is_empty(),
            "body_batches must stay intact across Tier-2 hits"
        );

        // Scroll frame -> rebuilds using warm scratch builders without dropping capacities.
        app.doc.view.scroll.y += 40.0;
        let shapes_scroll = run_frame(&mut app);
        assert!(shapes_scroll > 0);
        assert!(
            app.caches
                .cf_inputs
                .grid
                .scratch
                .text_rec
                .primary
                .as_ref()
                .is_some_and(|(_, v)| v.capacity() > 0),
            "grid.scratch.text_rec must retain warm primary capacity after scroll"
        );
        assert!(
            !app.caches.cf_inputs.grid.scratch.border_builder.vec_pool.is_empty(),
            "grid.scratch.border_builder must retain warm vec_pool after scroll"
        );
    }

    #[test]
    fn chart_render_cache_invalidates_on_middle_hidden_categories_swap_above_4096() {
        let mut sh = Sheet::new("HiddenCatCache");
        let mut ch = sheetcore::charts::Chart {
            kind: sheetcore::charts::ChartKind::Column,
            title: "LargeFilter".into(),
            series: vec![sheetcore::charts::Series {
                name: "S".into(),
                vals: (0..10_000).map(|i| (i % 97) as f64 + 1.0).collect(),
                ..Default::default()
            }],
            hidden_categories: (0..10_000).step_by(2).collect(),
            ..Default::default()
        };
        assert_eq!(ch.hidden_categories.len(), 5_000);

        // 1) Standalone in-place swap at unsampled middle slot 2001 (same len, first, last, as_ptr).
        let ptr_before = ch.hidden_categories.as_ptr();
        let fp_before = single_chart_fingerprint(&ch);
        let slice_fp_before = charts_fingerprint(std::slice::from_ref(&ch));
        ch.hidden_categories[2001] = 4003;
        assert_eq!(ch.hidden_categories.as_ptr(), ptr_before);
        assert_eq!(ch.hidden_categories.len(), 5_000);
        let fp_after = single_chart_fingerprint(&ch);
        let slice_fp_after = charts_fingerprint(std::slice::from_ref(&ch));
        assert_ne!(
            fp_before, fp_after,
            "single_chart_fingerprint must change when swapping middle hidden_categories above 4096"
        );
        assert_ne!(
            slice_fp_before, slice_fp_after,
            "charts_fingerprint must change when swapping middle hidden_categories above 4096"
        );
        ch.hidden_categories[2001] = 4002;
        assert_eq!(
            single_chart_fingerprint(&ch),
            fp_before,
            "restoring hidden_categories must restore exact single_chart_fingerprint"
        );

        // 2) Full Rules::chart_shapes_for_surface cache must miss and rebuild on middle swap.
        sh.charts.push(ch);
        let ctx = egui::Context::default();
        let rect = Rect::from_min_size(Pos2::new(24.0, 32.0), Vec2::new(420.0, 240.0));
        let mut rules = Rules::default();
        let run_chart = |rules: &mut Rules, sh: &Sheet, doc_gen: u64| -> Arc<[Shape]> {
            let mut out = None;
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1000.0, 700.0))),
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    out = Some(rules.chart_shapes_for_surface(
                        ui.painter(),
                        sh,
                        doc_gen,
                        0,
                        1,
                        0,
                        rect,
                        &sh.charts[0],
                        DateSystem::D1900,
                        false,
                    ));
                });
            });
            out.unwrap()
        };

        let shapes1 = run_chart(&mut rules, &sh, 1);
        let shapes1_hit = run_chart(&mut rules, &sh, 1);
        assert!(
            Arc::ptr_eq(&shapes1, &shapes1_hit),
            "unchanged chart must hit cached Arc<[Shape]>"
        );

        // Swap two unsampled middle indices (toggle 4002 off, 4003 on) keeping cardinality=5000.
        sh.charts[0].hidden_categories[2001] = 4003;
        let shapes2 = run_chart(&mut rules, &sh, 2);
        assert!(
            !Arc::ptr_eq(&shapes1, &shapes2),
            "chart render cache must invalidate and rebuild on unsampled middle hidden_categories swap"
        );
    }

    #[test]
    fn mark_cells_dirty_large_batch_completes_fast_and_invalidates_row_neighbors() {
        let mut cache = RetainedGridCache::default();
        let mk = |rev: u64, dep: bool| PreparedCell {
            width_bits: 72.0f32.to_bits(),
            height_bits: 22.0f32.to_bits(),
            verified_rev: rev,
            style_id: 0,
            cf_overlay: None,
            cell_snap: None,
            has_link: false,
            has_rich: false,
            depends_on_row_neighbors: dep,
            bg_fill: None,
            pattern: None,
            cf_bar: None,
            diagonal: None,
            borders: Default::default(),
            accounting_line: None,
            cf_icon: None,
            spark_idx: None,
            has_cell_image: false,
            text: PreparedText::Empty,
        };
        for r in 0..256u32 {
            cache.cells.insert((r, 0), mk(1, false));
            cache.cells.insert((r, 1), mk(1, true));
            cache.rich_fps.insert((r, 0), r as u64 + 1);
            cache.row_occupied_cols.insert(r, vec![0, 1]);
        }
        cache.cells.insert((150_000, 2), mk(1, true));
        cache.row_occupied_cols.insert(150_000, vec![2]);

        // Small edit (<= 64 cells) retains untouched rows and row occupancy.
        cache.mark_cells_dirty([(10, 0)]);
        assert!(!cache.cells.contains_key(&(10, 0)));
        assert!(!cache.cells.contains_key(&(10, 1)));
        assert!(cache.cells.contains_key(&(11, 0)));
        assert!(cache.row_occupied_cols.contains_key(&11));
        assert!(!cache.pending_dirty_overflow);

        // Large 120,000-row batch must take the O(1) bulk fast path (milliseconds, not quadratic freeze).
        let t0 = std::time::Instant::now();
        cache.mark_cells_dirty((0..120_000u32).map(|r| (r, 0)));
        let elapsed = t0.elapsed();
        assert!(
            elapsed < std::time::Duration::from_millis(200),
            "120k-row mark_cells_dirty took too long: {elapsed:?}"
        );
        assert!(cache.pending_dirty_overflow);
        assert!(cache.cells.is_empty());
        assert!(cache.rich_fps.is_empty());
        assert!(cache.row_occupied_cols.is_empty());
        assert!(cache.row_dirty_rev.is_empty());
        assert_eq!(cache.row_neighbors_dirty_rev, cache.content_rev);
    }

    #[test]
    fn cf_stats_worker_thread_is_named_and_exits_cleanly_on_drop() {
        let _env = crate::test_env::TestEnv::new("cf-worker-named-drop");
        let ctx = egui::Context::default();
        let mut wb = Workbook::new_blank();
        let sh = wb.sheet_mut(0);
        for r in 0..16u32 {
            sh.set(
                r,
                0,
                Cell {
                    value: Value::Number((r + 1) as f64),
                    formula: None,
                },
            );
        }
        sh.cf.blocks.push(cf::CfBlock {
            ranges: vec![(0, 0, 15, 0)],
            rules: vec![cf::CfRule {
                priority: 1,
                stop: false,
                kind: cf::CfKind::bar_default([99, 142, 198], cf::Cfvo::min(), cf::Cfvo::max()),
            }],
            pivot: false,
        });

        let mut worker = CfStatsWorker::new();
        let queue = worker.queue.clone();
        assert!(worker.submit_with_wb(7, &wb, 0, false, false, &ctx));
        let done = worker
            .reply
            .as_ref()
            .unwrap()
            .1
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("cf worker job should complete");
        assert_eq!(done.stats.ranges.get(&0), Some(&(1.0, 16.0)));
        assert_eq!(
            queue.0.lock().unwrap().thread_name.as_deref(),
            Some("cellan-cf-stats"),
            "CfStatsWorker thread must be named cellan-cf-stats"
        );

        // Dropping CfStatsWorker must signal shutdown and exit the background thread cleanly.
        drop(worker);
        let (lock, cvar) = &*queue;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut guard = lock.lock().unwrap();
        while !guard.exited {
            let rem = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(!rem.is_zero(), "CfStatsWorker thread did not exit on Drop");
            guard = cvar.wait_timeout(guard, rem).unwrap().0;
        }
    }

    #[test]
    fn cf_stats_worker_coalesces_rapid_edits_and_offloads_discarded_results() {
        let _env = crate::test_env::TestEnv::new("cf-worker-coalesce-offload");
        let ctx = egui::Context::default();
        let mut wb = Workbook::new_blank();
        {
            let sh = wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Number(0.0), formula: None });
            sh.set(9_500, 0, Cell { value: Value::Number(100.0), formula: None });
            sh.cf.blocks.push(cf::CfBlock {
                ranges: vec![(0, 0, 9_500, 0)],
                rules: vec![cf::CfRule {
                    priority: 1,
                    stop: false,
                    kind: cf::CfKind::bar_default([99, 142, 198], cf::Cfvo::min(), cf::Cfvo::max()),
                }],
                pivot: false,
            });
        }

        // 1. Single-slot latest-wins queue coalesces 32 rapid submissions without unbounded backlog.
        let mut detached = CfStatsWorker::new_detached();
        let mut cancels = Vec::new();
        for i in 1..=32u32 {
            wb.sheet_mut(0)
                .set(9_500, 0, Cell { value: Value::Number(i as f64), formula: None });
            assert!(detached.submit_with_wb(1, &wb, 0, false, false, &ctx));
            let c = detached
                .queue
                .0
                .lock()
                .unwrap()
                .latest
                .as_ref()
                .unwrap()
                .cancel
                .clone();
            cancels.push(c);
        }
        for c in &cancels[..31] {
            assert!(c.load(Ordering::Relaxed), "superseded queued job must be cancelled");
        }
        assert!(!cancels[31].load(Ordering::Relaxed), "latest job must stay active");
        let mut cache = CfStatsCache::default();
        let only_job = detached.queue.0.lock().unwrap().drain_into(&mut cache).unwrap();
        assert_eq!(only_job.cells, *wb.sheet(0).cell_version());
        assert!(
            detached.queue.0.lock().unwrap().latest.is_none(),
            "queue must hold at most one pending job"
        );

        // 2a. Deterministic burst deferral on regular edits via `CfStatsWorker::new_detached()`:
        //     zero extra clones/submissions while an earlier scan for the same sheet is in flight,
        //     then settles cleanly to the latest value (215.0) on the live worker.
        let mut rules = Rules::default();
        rules.active_doc_uid = 42;
        rules.cf_worker = Some(CfStatsWorker::new_detached());
        let mut stats = cf::CfStats::default();
        let mut doc_gen = 1u64;
        wb.sheet_mut(0)
            .set(9_500, 0, Cell { value: Value::Number(200.0), formula: None });
        let _ = rules.refresh_responsive(
            &wb,
            0,
            wb.date_system,
            (doc_gen, wb.coord_epoch()),
            true,
            false,
            false,
            &ctx,
            &mut stats,
        );
        assert_eq!(
            rules.cf_worker.as_ref().unwrap().queue.0.lock().unwrap().submit_count,
            1
        );
        assert!(rules.cf_stats_deferred.is_none());

        for i in 1..=15u32 {
            doc_gen += 1;
            wb.sheet_mut(0).set(
                9_500,
                0,
                Cell {
                    value: Value::Number(200.0 + i as f64),
                    formula: None,
                },
            );
            let _ = rules.refresh_responsive(
                &wb,
                0,
                wb.date_system,
                (doc_gen, wb.coord_epoch()),
                false,
                false,
                false,
                &ctx,
                &mut stats,
            );
        }
        assert_eq!(
            rules.cf_worker.as_ref().unwrap().queue.0.lock().unwrap().submit_count,
            1,
            "rapid 15-edit burst must defer instead of cloning on every edit"
        );
        assert!(
            rules.cf_stats_deferred.is_some(),
            "burst edits while in-flight must mark cf_stats_deferred"
        );

        // Swap to a live worker (idle `in_flight == None`): `deferred_due` fires immediately on
        // the next frame, submits one fresh job for 215.0, and settles cleanly.
        rules.cf_worker = Some(CfStatsWorker::new());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let _ = rules.refresh_responsive(
                &wb,
                0,
                wb.date_system,
                (doc_gen, wb.coord_epoch()),
                false,
                false,
                false,
                &ctx,
                &mut stats,
            );
            if rules.cf_worker.as_ref().is_none_or(|w| w.in_flight.is_none())
                && rules.cf_stats_deferred.is_none()
                && stats.ranges.get(&0) == Some(&(0.0, 215.0))
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "deferred CF burst did not settle to 215.0 (got {:?})",
                stats.ranges.get(&0)
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        // 2b. Cross-sheet `CfvoKind::Formula` (`has_formula_cfvo && ext_expr`, which triggers
        //     `wb.clone_for_calc()`) must ALSO defer during an in-flight burst and immediately
        //     resubmit once the earlier same-`cell_version` scan completes.
        let mut wb_x = Workbook::new_blank();
        wb_x.sheets.push(Sheet::new("Sheet2"));
        wb_x.sheet_mut(1)
            .set(0, 0, Cell { value: Value::Number(100.0), formula: None });
        wb_x.sheet_mut(0)
            .set(0, 0, Cell { value: Value::Number(0.0), formula: None });
        wb_x.sheet_mut(0)
            .set(9_500, 0, Cell { value: Value::Number(50.0), formula: None });
        wb_x.sheet_mut(0).cf.blocks.push(cf::CfBlock {
            ranges: vec![(0, 0, 9_500, 0)],
            rules: vec![cf::CfRule {
                priority: 1,
                stop: false,
                kind: cf::CfKind::Bar {
                    color: [99, 142, 198],
                    neg_color: None,
                    min: cf::Cfvo::min(),
                    max: cf::Cfvo {
                        exclusive: false,
                        kind: cf::CfvoKind::Formula,
                        val: 0.0,
                        formula: "=Sheet2!$A$1".into(),
                    },
                    show_value: true,
                },
            }],
            pivot: false,
        });
        let mut rules_x = Rules::default();
        rules_x.active_doc_uid = 43;
        rules_x.cf_worker = Some(CfStatsWorker::new_detached());
        let mut stats_x = cf::CfStats::default();
        let _ = rules_x.refresh_responsive(
            &wb_x,
            0,
            wb_x.date_system,
            (1, wb_x.coord_epoch()),
            false,
            false,
            false,
            &ctx,
            &mut stats_x,
        );
        assert!(rules_x.has_formula_cfvo && rules_x.cross_expressions);
        assert_eq!(
            rules_x.cf_worker.as_ref().unwrap().queue.0.lock().unwrap().submit_count,
            1
        );
        assert!(rules_x.cf_stats_deferred.is_none());

        for i in 1..=10u32 {
            wb_x.sheet_mut(1).set(
                0,
                0,
                Cell {
                    value: Value::Number(100.0 + i as f64),
                    formula: None,
                },
            );
            let _ = rules_x.refresh_responsive(
                &wb_x,
                0,
                wb_x.date_system,
                (1 + u64::from(i), wb_x.coord_epoch()),
                false,
                false,
                false,
                &ctx,
                &mut stats_x,
            );
        }
        assert_eq!(
            rules_x.cf_worker.as_ref().unwrap().queue.0.lock().unwrap().submit_count,
            1,
            "cross-sheet formula CFVO edits while in-flight must defer wb.clone_for_calc()"
        );
        assert!(
            rules_x.cf_stats_deferred.is_some(),
            "cross-sheet burst edits must keep cf_stats_deferred armed"
        );

        // Deliver the earlier scan's result (matching Sheet 0's unchanged `cell_version`):
        // `take_ready()` must NOT drop `cf_stats_deferred`, so `deferred_due` fires immediately
        // and submits one fresh `wb.clone_for_calc()` job reflecting Sheet2!$A$1 = 110.0.
        let mut cache_x = CfStatsCache::default();
        let first_job = rules_x
            .cf_worker
            .as_ref()
            .unwrap()
            .queue
            .0
            .lock()
            .unwrap()
            .drain_into(&mut cache_x)
            .expect("first cross-sheet job queued");
        let mut done_stats = cf::CfStats::default();
        done_stats.bump_visual_rev();
        first_job
            .reply
            .send(CfStatsDone {
                sheet_id: first_job.sheet_id,
                cells: first_job.cells,
                cf: first_job.cf,
                stats: done_stats,
            })
            .unwrap();
        let _ = rules_x.refresh_responsive(
            &wb_x,
            0,
            wb_x.date_system,
            (11, wb_x.coord_epoch()),
            false,
            false,
            false,
            &ctx,
            &mut stats_x,
        );
        assert_eq!(
            rules_x.cf_worker.as_ref().unwrap().queue.0.lock().unwrap().submit_count,
            2,
            "completing the earlier scan must immediately submit the deferred cross-sheet refresh"
        );
        assert!(rules_x.cf_stats_deferred.is_none());
        let second_job = rules_x
            .cf_worker
            .as_ref()
            .unwrap()
            .queue
            .0
            .lock()
            .unwrap()
            .drain_into(&mut cache_x)
            .expect("deferred cross-sheet job queued");
        assert_eq!(
            second_job
                .calc_wb
                .as_ref()
                .expect("calc_wb cloned for formula cfvo")
                .sheet(1)
                .value(0, 0),
            Value::Number(110.0)
        );

        // 3. Stale & unchanged `CfStatsDone`, `cancel_cf_worker_in_flight`, `clear_sheet_lru`,
        //    and `PageBreaks::reset_compare_cache` offload discarded values via `dispose_large_value`.
        let before_disposed = crate::recalc_sched::workload().disposed;
        let (tx_stale, rx_stale) = mpsc::channel();
        tx_stale
            .send(CfStatsDone {
                sheet_id: wb.sheet(0).identity + 999,
                cells: wb.sheet(0).cell_version().clone(),
                cf: wb.sheet(0).cf.clone(),
                stats: cf::CfStats::default(),
            })
            .unwrap();
        let w = rules.cf_worker.as_mut().unwrap();
        w.reply = Some((42, rx_stale));
        w.in_flight = Some(CfStatsInFlight {
            doc_uid: 42,
            sheet_id: wb.sheet(0).identity + 999,
            cells: wb.sheet(0).cell_version().clone(),
            cf: wb.sheet(0).cf.clone(),
        });
        let _ = rules.refresh_responsive(
            &wb,
            0,
            wb.date_system,
            (doc_gen, wb.coord_epoch()),
            false,
            false,
            false,
            &ctx,
            &mut stats,
        );
        assert!(rules.cf_worker.as_ref().unwrap().reply.is_none());

        // `cancel_cf_worker_in_flight` clears BOTH `in_flight` and `reply` and drains queued done.
        let (tx_cancel, rx_cancel) = mpsc::channel();
        tx_cancel
            .send(CfStatsDone {
                sheet_id: wb.sheet(0).identity,
                cells: wb.sheet(0).cell_version().clone(),
                cf: wb.sheet(0).cf.clone(),
                stats: cf::CfStats::default(),
            })
            .unwrap();
        let w = rules.cf_worker.as_mut().unwrap();
        w.reply = Some((42, rx_cancel));
        w.in_flight = Some(CfStatsInFlight {
            doc_uid: 42,
            sheet_id: wb.sheet(0).identity,
            cells: wb.sheet(0).cell_version().clone(),
            cf: wb.sheet(0).cf.clone(),
        });
        rules.cancel_cf_worker_in_flight();
        assert!(rules.cf_worker.as_ref().unwrap().reply.is_none());
        assert!(rules.cf_worker.as_ref().unwrap().in_flight.is_none());

        // `clear_sheet_lru` and `PageBreaks::reset_compare_cache` offload non-empty caches.
        rules.active_sheet_id = Some(wb.sheet(0).identity);
        let mut tmp_stats = cf::CfStats::default();
        let mut tmp_cache = None;
        rules.stash_active_sheet(&mut tmp_stats, &mut tmp_cache, 0);
        assert_eq!(rules.sheet_lru.len(), 1);
        rules.clear_sheet_lru();
        assert!(rules.sheet_lru.is_empty());

        let mut pb = PageBreaks::default();
        let mut cmp_rules = Box::<Rules>::default();
        cmp_rules.cf_worker = Some(CfStatsWorker::new_detached());
        assert!(
            cmp_rules
                .cf_worker
                .as_mut()
                .unwrap()
                .submit_with_wb(77, &wb, 0, false, false, &ctx)
        );
        let cmp_cancel = cmp_rules
            .cf_worker
            .as_ref()
            .unwrap()
            .queue
            .0
            .lock()
            .unwrap()
            .latest
            .as_ref()
            .unwrap()
            .cancel
            .clone();
        pb.compare_cf_inputs = Some(cmp_rules);
        pb.reset_compare_cache();
        assert!(pb.compare_cf_inputs.is_none());
        assert!(
            cmp_cancel.load(Ordering::Relaxed),
            "reset_compare_cache must cancel in-flight compare CF worker jobs"
        );

        let wait_dispose = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while crate::recalc_sched::workload().disposed < before_disposed + 4 {
            assert!(
                std::time::Instant::now() < wait_dispose,
                "expected at least 4 offloaded disposals, got {}",
                crate::recalc_sched::workload().disposed - before_disposed
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// A resubmission for the same sheet must let the running scan finish: its slice cache is
    /// what makes the follow-up incremental. Cancelling it would restart a full scan on every
    /// edit, so steady typing or room edits could keep a large sheet from ever settling.
    #[test]
    fn cf_stats_resubmit_keeps_same_sheet_scan_and_cancels_other_targets() {
        let ctx = egui::Context::default();
        let mut wb = Workbook::new_blank();
        wb.sheets.push(Sheet::new("Other"));
        let mut cache = CfStatsCache::default();
        let mut worker = CfStatsWorker::new_detached();
        let take = |w: &CfStatsWorker, cache: &mut CfStatsCache| {
            w.queue.0.lock().unwrap().drain_into(cache).expect("queued job")
        };

        assert!(worker.submit_with_wb(1, &wb, 0, false, false, &ctx));
        let running = take(&worker, &mut cache);
        for i in 0..5u32 {
            wb.sheet_mut(0)
                .set(i, 0, Cell { value: Value::Number(f64::from(i)), formula: None });
            assert!(worker.submit_with_wb(1, &wb, 0, false, false, &ctx));
        }
        assert!(
            !running.cancel.load(Ordering::Relaxed),
            "edits on the same sheet must not discard the running scan's progress"
        );
        // Still bounded: one running job plus the newest request only.
        let newest = take(&worker, &mut cache);
        assert_eq!(newest.cells, *wb.sheet(0).cell_version());
        assert!(worker.queue.0.lock().unwrap().latest.is_none());

        // Changed rules make the running result useless.
        wb.sheet_mut(0).cf.blocks.push(cf::CfBlock {
            ranges: vec![(0, 0, 9, 0)],
            rules: Vec::new(),
            pivot: false,
        });
        assert!(worker.submit_with_wb(1, &wb, 0, false, false, &ctx));
        assert!(newest.cancel.load(Ordering::Relaxed), "changed rules must cancel the old scan");

        // So does moving to another sheet, or to another document.
        let sheet0 = take(&worker, &mut cache);
        assert!(worker.submit_with_wb(1, &wb, 1, false, false, &ctx));
        assert!(sheet0.cancel.load(Ordering::Relaxed), "another sheet must cancel the old scan");
        let sheet1 = take(&worker, &mut cache);
        assert!(worker.submit_with_wb(2, &wb, 1, false, false, &ctx));
        assert!(sheet1.cancel.load(Ordering::Relaxed), "another document must cancel the old scan");
    }

    /// The worker thread can end early if a scan panics. Large rules must then still be
    /// evaluated in place rather than wait for a reply that never comes.
    #[test]
    fn cf_stats_fall_back_in_place_after_the_worker_dies() {
        let ctx = egui::Context::default();
        let mut wb = Workbook::new_blank();
        let sh = wb.sheet_mut(0);
        sh.set(0, 0, Cell { value: Value::Number(3.0), formula: None });
        sh.set(9_500, 0, Cell { value: Value::Number(7.0), formula: None });
        sh.cf.blocks.push(cf::CfBlock {
            ranges: vec![(0, 0, 9_500, 0)],
            rules: vec![cf::CfRule {
                priority: 1,
                stop: false,
                kind: cf::CfKind::bar_default([99, 142, 198], cf::Cfvo::min(), cf::Cfvo::max()),
            }],
            pivot: false,
        });
        let worker = CfStatsWorker::new_detached();
        let queue = worker.queue.clone();
        let died = std::thread::spawn(move || {
            let _guard = CfStatsExitGuard(queue);
            std::panic::resume_unwind(Box::new("scan failed"));
        });
        assert!(died.join().is_err());

        let mut rules = Rules::default();
        rules.active_doc_uid = 5;
        rules.cf_worker = Some(worker);
        let mut stats = cf::CfStats::default();
        let _ = rules.refresh_responsive(
            &wb, 0, wb.date_system, (1, 0), false, false, false, &ctx, &mut stats,
        );
        assert_eq!(stats.ranges.get(&0), Some(&(3.0, 7.0)));
        assert!(rules.cf_worker.is_none(), "the next change must start a fresh worker");
    }

    #[test]
    fn page_breaks_forget_document_clears_active_base_axes_compare_inputs_and_lines() {
        let mut pb = PageBreaks::default();
        let sh = Sheet::new("Axes");
        let axes = Arc::new(sheetcore::layout::Axis::new(10.0));
        *pb.base_axes.borrow_mut() = Some(BaseAxesCache {
            doc_uid: 99,
            sheet_id: sh.identity,
            cols_rev: 0,
            rows_rev: 0,
            hidden_cols_rev: 0,
            hidden_rows_rev: (0, 0),
            base_cols: axes.clone(),
            base_rows: axes.clone(),
            scaled: None,
        });
        pb.base_axes_lru.borrow_mut().push(BaseAxesCache {
            doc_uid: 100,
            sheet_id: sh.identity + 1,
            cols_rev: 0,
            rows_rev: 0,
            hidden_cols_rev: 0,
            hidden_rows_rev: (0, 0),
            base_cols: axes.clone(),
            base_rows: axes,
            scaled: None,
        });
        pb.record_font_scan(99, 12);
        pb.record_font_scan(100, 12);

        let mut cmp_rules = Box::<Rules>::default();
        cmp_rules.active_doc_uid = 99;
        cmp_rules.active_sheet_id = Some(sh.identity);
        let mut s = cf::CfStats::default();
        let mut c = None;
        cmp_rules.stash_active_sheet(&mut s, &mut c, 0);
        assert_eq!(cmp_rules.sheet_lru.len(), 1);
        pb.compare_cf_inputs = Some(cmp_rules);

        // Forgetting doc 99 clears active `base_axes`, `font_scan_lru`, and `compare_cf_inputs`
        // without touching doc 100.
        pb.forget_document(99);
        assert!(pb.base_axes.borrow().is_none());
        assert!(!pb.has_font_scan(99, 12));
        assert!(pb.has_font_scan(100, 12));
        assert_eq!(pb.base_axes_lru.borrow().len(), 1);
        assert_eq!(pb.base_axes_lru.borrow()[0].doc_uid, 100);
        assert!(
            pb.compare_cf_inputs.as_ref().unwrap().sheet_lru.is_empty(),
            "forget_document must forward eviction to compare_cf_inputs"
        );

        // `on_doc_switch` must reset cached page break `lines` to empty.
        let mut pb_sheet = Sheet::new("Breaks");
        pb_sheet.set(0, 0, Cell { value: Value::Number(1.0), formula: None });
        pb_sheet.set(100, 0, Cell { value: Value::Number(2.0), formula: None });
        let lines_before = pb.get(&pb_sheet);
        assert!(!lines_before.0.is_empty() || !lines_before.1.is_empty());
        pb.on_doc_switch();
        assert!(pb.lines.0.is_empty() && pb.lines.1.is_empty());
        assert!(pb.compare_cf_inputs.is_none());
    }

    #[test]
    fn reload_and_restored_replace_evict_old_workbook_caches() {
        let _env = crate::test_env::TestEnv::new("reload-replace-cache-evict");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.app.autosave = false;
        app.app.prefs.name_onboarded = true;
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;

        let xlsx_path = _env.path("reload-target.xlsx");
        let mut disk_wb = Workbook::new_blank();
        disk_wb.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Number(10.0),
                formula: None,
            },
        );
        disk_wb.sheet_mut(0).set(
            0,
            1,
            Cell {
                value: Value::Number(20.0),
                formula: Some("=A1*2".into()),
            },
        );
        sheetcore::xlsx::save(&xlsx_path, &disk_wb).unwrap();

        // Tab 0: parked sibling that must remain untouched when Tab 1 reloads/replaces.
        let tab0_uid = app.doc_uid;
        app.wb
            .sheet_mut(0)
            .set(0, 0, Cell { value: Value::Number(1.0), formula: None });
        render_tab_frame(&mut app, &ctx);

        // Tab 1: open `xlsx_path`, render, and wait for diagnostics to populate caches.
        app.open_in_new_tab(xlsx_path.clone());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            app.poll_open();
            if !app.tasks.busy && app.tasks.open_rx.is_none() && app.tasks.open_path.is_none() {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "initial open stalled");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let tab1_uid_v1 = app.doc_uid;
        render_tab_frame(&mut app, &ctx);
        while app.caches.diagnostics.is_busy() {
            assert!(std::time::Instant::now() < deadline, "diagnostics stalled");
            std::thread::sleep(std::time::Duration::from_millis(5));
            app.refresh_diagnostics(&ctx);
        }

        // 1. Reload Tab 1 in place via `open_path` -> `OpenMsg::Loaded` must evict `tab1_uid_v1`
        //    without evicting parked `tab0_uid`.
        app.open_path(xlsx_path.clone());
        loop {
            app.poll_open();
            if !app.tasks.busy && app.tasks.open_rx.is_none() && app.tasks.open_path.is_none() {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "reload open stalled");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_ne!(app.doc_uid, tab1_uid_v1);
        assert!(!app.caches.cf_inputs.sheet_lru.iter().any(|s| s.doc_uid == tab1_uid_v1));
        assert!(
            !app.caches
                .normal_page_breaks
                .base_axes_lru
                .borrow()
                .iter()
                .any(|a| a.doc_uid == tab1_uid_v1)
        );
        assert!(!app.caches.diagnostics.has_cached_document(tab1_uid_v1));
        assert!(
            app.caches.cf_inputs.sheet_lru.iter().any(|s| s.doc_uid == tab0_uid),
            "parked sibling tab0 must stay cached"
        );

        // 2. `replace_active_workbook_with_restored` preserves `doc_uid` lineage while evicting
        //    old caches for that `doc_uid` from `sheet_lru`, `base_axes_lru`, and `diagnostics`.
        let tab1_uid_v2 = app.doc_uid;
        render_tab_frame(&mut app, &ctx);
        while app.caches.diagnostics.is_busy() {
            assert!(std::time::Instant::now() < deadline, "diagnostics v2 stalled");
            std::thread::sleep(std::time::Duration::from_millis(5));
            app.refresh_diagnostics(&ctx);
        }
        let mut restored = Workbook::new_blank();
        restored.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Number(99.0),
                formula: None,
            },
        );
        crate::doc_io::tabs::replace_active_workbook_with_restored(
            &mut *app,
            restored,
            "restored".into(),
            None,
        );
        assert_eq!(
            app.doc_uid, tab1_uid_v2,
            "replace_active_workbook_with_restored must preserve doc_uid backup lineage"
        );
        assert!(!app.caches.cf_inputs.sheet_lru.iter().any(|s| s.doc_uid == tab1_uid_v2));
        assert!(
            !app.caches
                .normal_page_breaks
                .base_axes_lru
                .borrow()
                .iter()
                .any(|a| a.doc_uid == tab1_uid_v2)
        );
        assert!(!app.caches.diagnostics.has_cached_document(tab1_uid_v2));
        assert!(
            app.caches.cf_inputs.sheet_lru.iter().any(|s| s.doc_uid == tab0_uid),
            "restoring Tab 1 must not evict parked sibling tab0"
        );

        // 3. Delimited-text branch in `open_path_plain` evicts outgoing doc caches too.
        render_tab_frame(&mut app, &ctx);
        let csv_path = _env.path("import-me.csv");
        std::fs::write(&csv_path, "a,b\n1,2\n").unwrap();
        app.open_path_plain(csv_path);
        assert_ne!(app.doc_uid, tab1_uid_v2);
        assert!(!app.caches.cf_inputs.sheet_lru.iter().any(|s| s.doc_uid == tab1_uid_v2));
        assert!(
            !app.caches
                .normal_page_breaks
                .base_axes_lru
                .borrow()
                .iter()
                .any(|a| a.doc_uid == tab1_uid_v2)
        );
        assert!(!app.caches.diagnostics.has_cached_document(tab1_uid_v2));
        assert!(
            app.caches.cf_inputs.sheet_lru.iter().any(|s| s.doc_uid == tab0_uid),
            "CSV open on Tab 1 must not evict parked sibling tab0"
        );
    }
}

#[cfg(test)]
#[test]
fn statistics_worker_lost_after_dequeue_retries_the_identical_generation() {
    let env = crate::test_env::TestEnv::new("stats-lost-after-pop");
    env.sc("SC_AUTO_SHARE", "0");
    for case in ["live", "before", "after", "queued", "retried"] {
        let ctx = egui::Context::default();
        let mut wb = sheetcore::Workbook::new_blank();
        let sh = wb.sheet_mut(0);
        sh.set(0, 0, crate::audit_history_tests::num(10.));
        sh.set(9000, 0, crate::audit_history_tests::num(90.));
        sh.cf.blocks.push(cf::CfBlock {
            ranges: vec![(0, 0, 9000, 0)],
            rules: vec![cf::CfRule {
                priority: 1,
                stop: false,
                kind: cf::CfKind::bar_default([99, 142, 198], cf::Cfvo::min(), cf::Cfvo::max()),
            }],
            pivot: false,
        });
        let mut rules = Rules::default();
        rules.active_doc_uid = 4;
        let mut stats = cf::CfStats::default();
        let run = |a: &mut Rules, w: &Workbook, s: &mut cf::CfStats, g: u64| {
            let _ = a.refresh_responsive(w, 0, w.date_system, (g, 0), false, false, false, &ctx, s);
        };
        let worker = if case == "live" {
            CfStatsWorker::new()
        } else {
            CfStatsWorker::new_detached()
        };
        let q = worker.queue.clone();
        rules.cf_worker = Some(worker);
        if case == "before" {
            drop(CfStatsExitGuard(q.clone()));
        }
        run(&mut rules, &wb, &mut stats, 1);
        if case == "after" {
            let job =
                q.0.lock()
                    .unwrap()
                    .take_next()
                    .1
                    .expect("worker must have taken a real job");
            assert!(rules.cf_worker.as_ref().unwrap().in_flight.is_some());
            for _ in 0..4 {
                run(&mut rules, &wb, &mut stats, 1);
            }
            assert!(stats.ranges.get(&0).is_none());
            assert!(
                q.0.lock().unwrap().latest.is_none(),
                "no resubmit while the first sender lives"
            );
            // 未完成任务随工作线程退出，关闭结果发送端。无需引发 panic。
            drop(job);
            drop(CfStatsExitGuard(q.clone()));
        }
        if matches!(case, "queued" | "retried") {
            let worker = rules.cf_worker.as_mut().unwrap();
            assert!(q.0.lock().unwrap().latest.is_some());
            worker.retrying = case == "retried";
            drop(CfStatsExitGuard(q.clone()));
            assert!(q.0.lock().unwrap().latest.is_none());
            if case == "retried" {
                for _ in 0..4 {
                    run(&mut rules, &wb, &mut stats, 1);
                    assert!(rules.cf_worker.is_none(), "no spin on repeated loss");
                }
                wb.sheet_mut(0).set(1, 0, crate::audit_history_tests::num(60.));
            }
        }
        for (generation, last) in [(1, 90.), (2, 180.)] {
            if generation == 2 {
                wb.sheet_mut(0)
                    .set(9000, 0, crate::audit_history_tests::num(last));
            }
            let start = std::time::Instant::now();
            while stats.ranges.get(&0) != Some(&(10., last)) {
                assert!(
                    start.elapsed() < std::time::Duration::from_secs(5),
                    "{case} generation {generation}"
                );
                run(&mut rules, &wb, &mut stats, generation);
                std::thread::sleep(std::time::Duration::from_millis(4));
            }
            assert!(
                rules
                    .cf_worker
                    .as_ref()
                    .is_none_or(|w| w.in_flight.is_none())
            );
        }
    }
}

#[cfg(test)]
mod m3x_e_color {
    use super::*;

    use crate::{
        SheetApp,
        test_env::{FixtureSheets as _, TestEnv},
    };
    use sheetcore::{
        Cell, Value,
        cf::{CfBlock, CfKind, CfRule, Dxf},
    };
    fn overlay(wb: &sheetcore::Workbook, r: u32, c: u32) -> sheetcore::cf::Overlay {
        let sh = wb.sheet(0);
        let mut stats = sheetcore::cf::CfStats::default();
        sheetcore::cf::compute_stats(&sh.cf, sh, &mut stats);
        let mut formulas = sheetcore::formula::RuleFormulas::default();
        let mut calc = None;
        sheetcore::cf::overlay_at_with_eval(&sh.cf, &stats, sh, r, c, |f, r, c| {
            eval_cfvo_formula_with(wb, 0, &mut formulas, &mut calc, f, r, c)
        })
    }

    #[test]
    fn m3x1009_cf_clear_keeps_the_rule_result_at_unselected_cells() {
        let env = TestEnv::new("m3x1009");
        for (expr, cut) in [("=$A$2>0", 1u32), ("=$A2>0", 3), ("=$A2>0", 1)] {
            let mut a = SheetApp::new_with_context(&egui::Context::default(), None);
            let sh = a.wb.fixture_sheet_mut(0);
            let num = |n| Cell { value: Value::Number(n), formula: None };
            for i in 1..=3 {
                sh.set(i, 0, num(if i == 2 { -1. } else { 1. }));
                sh.set(i, 1, num(1.));
            }
            sh.cf.dxfs.push(Dxf { bold: true, ..Default::default() });
            sh.cf.blocks.push(CfBlock {
                ranges: vec![(1, 1, 3, 1)],
                rules: vec![CfRule {
                    priority: 1,
                    stop: false,
                    kind: CfKind::Expr { formula: expr.into(), dxf: 0 },
                }],
                pivot: false,
            });
            let show = |wb: &sheetcore::Workbook| [1u32, 2, 3].map(|r| overlay(wb, r, 1).bold);
            let before = show(&a.wb);
            assert_eq!(before, [true, expr.contains("$2"), true]);
            a.sel = (cut, 1);
            a.sel_end = a.sel;
            assert!(a.clear_cf());
            let mut expected = before;
            expected[cut as usize - 1] = false;
            assert_eq!(show(&a.wb), expected);
            let out = env.path(&format!("cf-{}-{cut}.xlsx", expr.len()));
            sheetcore::xlsx::save_atomic(&out, &a.wb).unwrap();
            assert_eq!(show(&sheetcore::xlsx::load(&out).unwrap()), expected);
            a.do_undo(false);
            assert_eq!(show(&a.wb), before);
        }
    }
}
