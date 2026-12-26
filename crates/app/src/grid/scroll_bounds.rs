//! Effective visual scroll bounds, whole-axis selection filtering, mouse-wheel
//! soft-boundary stop, O(log spans) filtered row counting, and live scrollbar
//! drag tooltip formatting/rendering.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};

use eframe::egui::{self, Color32, FontId, Pos2, Rect, Stroke, Vec2};
use sheetcore::layout::{Axis, HiddenIndices};
use sheetcore::model::{col_label, Sheet, Workbook};
use sheetcore::store::CellVersion;
use sheetcore::sync::{MAX_COLS, MAX_ROWS};

use crate::theme::{self, AppTheme};
use crate::ui_kit;

/// Breathing margin (columns) appended after the last horizontal content column,
/// further capped at 25% of scrollable viewport width.
const PAD_EXTRA_COLS: u32 = 2;
/// Breathing margin (rows) appended after the last vertical content row,
/// further capped at 25% of scrollable viewport height.
const PAD_EXTRA_ROWS: u32 = 6;
/// Max fraction of scrollable viewport size allowed for trailing breathing margin.
const MAX_PAD_VIEW_FRAC: f32 = 0.25;
/// Modest scrollable extent multiplier for a completely empty sheet (80% thumb,
/// allowing gentle wheel/drag exploration without a giant 32-col / 80-row void).
const EMPTY_SHEET_EXTENT_FACTOR: f32 = 1.25;

/// Pause threshold (seconds) required at the content edge before a deliberate
/// follow-up wheel gesture breaks through into trailing blank space.
pub(crate) const WHEEL_SOFT_STOP_PAUSE_SECS: f64 = 0.40;
/// Pixel tolerance used to decide whether scroll is at/past the soft boundary.
const WHEEL_SOFT_STOP_EPS: f32 = 1.0;

/// Maximum entries retained in the egui temp cache for visual bounds.
const BOUNDS_CACHE_CAP: usize = 24;
/// Maximum entries retained in the egui temp cache for hidden-row prefix sums.
const HIDDEN_PREFIX_CACHE_CAP: usize = 16;

/// Visual content extremes of a worksheet (cells excluding trailing whitespace-only
/// ghost cells, unioned with merges, pivots, tables, charts, pictures, and shapes).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SheetVisualBounds {
    pub(crate) has_content: bool,
    pub(crate) max_row: u32,
    pub(crate) max_col: u32,
}

/// Tight, zero-ratchet scroll metrics along one axis (horizontal or vertical).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct AxisScrollBounds {
    /// Scrollable pane viewport extent (`(view - frozen).max(1.0)`).
    pub(crate) body_view: f32,
    /// Tight scrollable content extent (frozen prefix removed, breathing margin included).
    pub(crate) content_total: f32,
    /// Soft boundary scroll offset (`(content_total - body_view).max(0.0)`).
    pub(crate) content_max_scroll: f32,
    /// Effective scrollbar total (`content_total.max(cur_scroll + body_view)`): zero outward ratchet.
    pub(crate) scrollbar_total: f32,
    /// Hard sheet limit scroll offset (`(axis.pos(axis_limit) - frozen - body_view).max(0.0)`).
    pub(crate) hard_max_scroll: f32,
    /// Whether the worksheet has any visual content (used for soft-boundary stop).
    pub(crate) has_content: bool,
}

/// Per-axis transient state for mouse wheel soft-boundary stop.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct WheelSoftStopAxis {
    /// Soft-stop latch is currently holding scroll at `content_max_scroll`.
    pub(crate) latched: bool,
    /// `egui::InputState::time` (seconds) of the last positive wheel event while latched.
    pub(crate) last_edge_wheel_time: f64,
    /// User deliberately passed the soft boundary into trailing blank space;
    /// automatically clears as soon as scroll returns inside content or jumps externally.
    pub(crate) breached: bool,
    /// Last scroll offset emitted/observed along this axis (detects external clamps/jumps).
    pub(crate) last_scroll_px: Option<f32>,
    /// Last soft boundary observed along this axis (detects shrink via delete/filter).
    pub(crate) last_content_max: Option<f32>,
}

/// Transient soft-boundary state stored inside `GridInteractionState`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct WheelSoftStopState {
    pub(crate) sheet_id: u64,
    pub(crate) x: WheelSoftStopAxis,
    pub(crate) y: WheelSoftStopAxis,
}

impl WheelSoftStopState {
    #[inline]
    pub(crate) fn sync_sheet(&mut self, sheet_id: u64) {
        if self.sheet_id != sheet_id {
            *self = Self {
                sheet_id,
                x: WheelSoftStopAxis::default(),
                y: WheelSoftStopAxis::default(),
            };
        }
    }

    #[inline]
    pub(crate) fn on_external_scroll(&mut self, horizontal: bool, pos: f32, content_max: f32) {
        let axis = if horizontal { &mut self.x } else { &mut self.y };
        axis.latched = false;
        axis.breached = pos > content_max + WHEEL_SOFT_STOP_EPS;
        axis.last_scroll_px = Some(pos);
        axis.last_content_max = Some(content_max);
    }
}

/// Compute a fast fingerprint of all non-cell visual objects on `sheet_idx`
/// (tables, charts, pictures, shapes, internal & external pivots) so visual bounds
/// cache invalidates immediately when any object is added, moved, resized, or removed.
fn objects_bounds_fingerprint(wb: &Workbook, sheet_idx: usize) -> u64 {
    let Some(sh) = wb.sheets.get(sheet_idx) else {
        return 0;
    };
    let mut h = std::collections::hash_map::DefaultHasher::new();
    sh.tables.len().hash(&mut h);
    for t in &sh.tables {
        t.range.hash(&mut h);
    }
    sh.charts.len().hash(&mut h);
    for ch in sh.charts.iter() {
        ch.anchor.hash(&mut h);
    }
    sh.pictures.len().hash(&mut h);
    for pic in &sh.pictures {
        pic.rect.hash(&mut h);
        pic.lies_across().hash(&mut h);
    }
    sh.textboxes.len().hash(&mut h);
    for tb in &sh.textboxes {
        tb.from.0.hash(&mut h);
        tb.from.2.hash(&mut h);
        tb.to.0.hash(&mut h);
        tb.to.2.hash(&mut h);
    }
    sh.display_shapes.len().hash(&mut h);
    for ds in &sh.display_shapes {
        ds.from.0.hash(&mut h);
        ds.from.2.hash(&mut h);
        ds.to.0.hash(&mut h);
        ds.to.2.hash(&mut h);
    }
    sh.foreign_anchors.len().hash(&mut h);
    for fa in &sh.foreign_anchors {
        fa.from.0.hash(&mut h);
        fa.from.2.hash(&mut h);
        if let Some(to) = fa.to {
            to.0.hash(&mut h);
            to.2.hash(&mut h);
        }
    }
    let sid = sh.identity;
    let mut pivot_n = 0usize;
    for p in &wb.pivots {
        if p.target_sheet == sheet_idx {
            pivot_n += 1;
            p.anchor.hash(&mut h);
            p.rect.hash(&mut h);
        }
    }
    pivot_n.hash(&mut h);
    let mut ext_pivot_n = 0usize;
    for ep in &wb.external_pivots {
        if ep.sheet_id == sid {
            ext_pivot_n += 1;
            ep.rect.hash(&mut h);
        }
    }
    ext_pivot_n.hash(&mut h);
    h.finish()
}

/// Compute visual content bounds on `sheet_idx` by unioning `Sheet::visual_used_bounds()`
/// with merges, tables, charts, pictures, shapes, internal pivots, and external pivots.
///
/// If `merges_max` is `Some((mr, mc))` (e.g. from the pre-warmed `cf_inputs.merges` cache),
/// it is used directly instead of scanning `sh.merges`.
pub(crate) fn compute_sheet_visual_bounds(
    wb: &Workbook,
    sheet_idx: usize,
    merges_max: Option<(u32, u32)>,
) -> SheetVisualBounds {
    let Some(sh) = wb.sheets.get(sheet_idx) else {
        return SheetVisualBounds::default();
    };
    let mut has_content = false;
    let mut max_r = 0u32;
    let mut max_c = 0u32;
    let mut include = |r: u32, c: u32| {
        has_content = true;
        max_r = max_r.max(r);
        max_c = max_c.max(c);
    };

    if let Some((_, _, r2, c2)) = sh.visual_used_bounds() {
        include(r2, c2);
    }

    if !sh.merges.is_empty() {
        if let Some((mr, mc)) = merges_max {
            include(mr, mc);
        } else {
            for &(r1, c1, r2, c2) in sh.merges.iter() {
                include(r1.max(r2), c1.max(c2));
            }
        }
    }

    for t in &sh.tables {
        include(t.range.0.max(t.range.2), t.range.1.max(t.range.3));
    }

    for ch in sh.charts.iter() {
        include(ch.anchor.0.max(ch.anchor.2), ch.anchor.1.max(ch.anchor.3));
    }

    for pic in &sh.pictures {
        let (_, _, r2, c2) = pic.shown_cells(sh);
        include(pic.rect.0.max(pic.rect.2).max(r2), pic.rect.1.max(pic.rect.3).max(c2));
    }

    for tb in &sh.textboxes {
        include(tb.from.2.max(tb.to.2), tb.from.0.max(tb.to.0));
    }

    for ds in &sh.display_shapes {
        include(ds.from.2.max(ds.to.2), ds.from.0.max(ds.to.0));
    }

    for fa in &sh.foreign_anchors {
        let r = fa.to.map_or(fa.from.2, |to| fa.from.2.max(to.2));
        let c = fa.to.map_or(fa.from.0, |to| fa.from.0.max(to.0));
        include(r, c);
    }

    for p in &wb.pivots {
        if p.target_sheet == sheet_idx {
            let r = p.rect.0.max(p.rect.2).max(p.anchor.0);
            let c = p.rect.1.max(p.rect.3).max(p.anchor.1);
            include(r, c);
        }
    }

    let sid = sh.identity;
    for ep in &wb.external_pivots {
        if ep.sheet_id == sid {
            include(ep.rect.0.max(ep.rect.2), ep.rect.1.max(ep.rect.3));
        }
    }

    if has_content {
        SheetVisualBounds {
            has_content: true,
            max_row: max_r.min(MAX_ROWS - 1),
            max_col: max_c.min(MAX_COLS - 1),
        }
    } else {
        SheetVisualBounds::default()
    }
}

#[derive(Clone)]
struct CachedVisualBoundsEntry {
    doc_gen: u64,
    wb_epoch: u64,
    cell_version: CellVersion,
    merges_rev: u64,
    objects_fp: u64,
    bounds: SheetVisualBounds,
}

#[derive(Clone, Default)]
struct VisualBoundsCache {
    entries: HashMap<(u64, u64), CachedVisualBoundsEntry>,
}

/// Cached per-frame lookup for [`compute_sheet_visual_bounds`], keyed on
/// `(doc_uid, sheet.identity, doc_gen, wb_epoch, cell_version, merges_rev, objects_fp)`.
pub(crate) fn cached_sheet_visual_bounds(
    ctx: &egui::Context,
    doc_uid: u64,
    doc_gen: u64,
    wb_epoch: u64,
    wb: &Workbook,
    sheet_idx: usize,
    merges_max: Option<(u32, u32)>,
) -> SheetVisualBounds {
    let Some(sh) = wb.sheets.get(sheet_idx) else {
        return SheetVisualBounds::default();
    };
    let cell_ver = sh.cell_version();
    let merges_rev = sh.merges.revision();
    let objects_fp = objects_bounds_fingerprint(wb, sheet_idx);
    let cache_id = egui::Id::new("grid_visual_scroll_bounds_cache");
    let map_key = (doc_uid, sh.identity);

    let hit = ctx.data(|d| {
        d.get_temp::<VisualBoundsCache>(cache_id).and_then(|c| {
            let e = c.entries.get(&map_key)?;
            (e.doc_gen == doc_gen
                && e.wb_epoch == wb_epoch
                && e.cell_version == *cell_ver
                && e.merges_rev == merges_rev
                && e.objects_fp == objects_fp)
                .then_some(e.bounds)
        })
    });
    if let Some(bounds) = hit {
        return bounds;
    }

    let bounds = compute_sheet_visual_bounds(wb, sheet_idx, merges_max);
    ctx.data_mut(|d| {
        let cache = d.get_temp_mut_or_default::<VisualBoundsCache>(cache_id);
        if cache.entries.len() >= BOUNDS_CACHE_CAP && !cache.entries.contains_key(&map_key) {
            cache.entries.clear();
        }
        cache.entries.insert(
            map_key,
            CachedVisualBoundsEntry {
                doc_gen,
                wb_epoch,
                cell_version: cell_ver.clone(),
                merges_rev,
                objects_fp,
                bounds,
            },
        );
    });
    bounds
}

/// Filter selection contribution along one axis (row or col) so whole-axis and
/// to-sheet-edge selections (`>= axis_max`, e.g. clicking a col/row header, `K:XFD`,
/// `500:1048576`, `Ctrl+A`) never explode scroll bounds, and trailing empty drag
/// extensions (`sel_end` beyond real content) do not inflate scroll extent.
#[inline]
pub(crate) fn effective_selection_axis(
    anchor: u32,
    end: u32,
    content_end: u32,
    axis_max: u32,
) -> u32 {
    if anchor >= axis_max {
        return 0;
    }
    if end >= axis_max {
        return anchor.min(content_end);
    }
    if anchor == end {
        anchor
    } else {
        anchor.max(end.min(content_end))
    }
}

fn compute_axis_scroll_bounds(
    axis: &Axis,
    axis_limit: u32,
    has_content: bool,
    visual_end: u32,
    sel_anchor: u32,
    sel_end: u32,
    view: f32,
    frozen: f32,
    cur_scroll: f32,
    pad_extra_units: u32,
) -> AxisScrollBounds {
    let view = view.max(1.0);
    let frozen = frozen.max(0.0);
    let body_view = (view - frozen).max(1.0);
    let cur_scroll = cur_scroll.max(0.0);
    let sheet_end_px = axis.pos(axis_limit);
    let hard_max_scroll = (sheet_end_px - frozen - body_view).max(0.0);

    let base_end = if has_content { visual_end } else { 0 };
    let sel_axis = effective_selection_axis(sel_anchor, sel_end, base_end, axis_limit - 1);

    if !has_content && sel_axis == 0 {
        let content_total = (body_view * EMPTY_SHEET_EXTENT_FACTOR)
            .min((sheet_end_px - frozen).max(body_view));
        let content_max_scroll = (content_total - body_view).max(0.0).min(hard_max_scroll);
        let scrollbar_total = content_total.max(cur_scroll + body_view);
        return AxisScrollBounds {
            body_view,
            content_total,
            content_max_scroll,
            scrollbar_total,
            hard_max_scroll,
            has_content: false,
        };
    }

    let eff_end = base_end.max(sel_axis).min(axis_limit - 1);
    let next_idx = eff_end.saturating_add(1).min(axis_limit);
    let data_end_px = axis.pos(next_idx);
    let pad_idx = next_idx.saturating_add(pad_extra_units).min(axis_limit);
    let mut raw_pad = (axis.pos(pad_idx) - data_end_px).max(0.0);
    if raw_pad < 1.0 && next_idx < axis_limit {
        raw_pad = axis.default_size() * (pad_extra_units as f32);
    }
    let pad = raw_pad.min(body_view * MAX_PAD_VIEW_FRAC);
    let content_end_px = (data_end_px + pad).min(sheet_end_px);

    let content_total = (content_end_px - frozen).max(body_view);
    let content_max_scroll = (content_total - body_view).max(0.0).min(hard_max_scroll);
    // Zero outward ratchet: never add a fixed tail on top of `cur_scroll + body_view`.
    let scrollbar_total = content_total.max(cur_scroll + body_view);

    AxisScrollBounds {
        body_view,
        content_total,
        content_max_scroll,
        scrollbar_total,
        hard_max_scroll,
        has_content,
    }
}

/// Compute tight horizontal scroll metrics (zero 32-col floor, zero `+16` ratchet).
pub(crate) fn compute_horizontal_scroll_bounds(
    cols: &Axis,
    bounds: SheetVisualBounds,
    sel: (u32, u32),
    sel_end: (u32, u32),
    view_w: f32,
    frozen_w: f32,
    cur_sx: f32,
) -> AxisScrollBounds {
    compute_axis_scroll_bounds(
        cols,
        MAX_COLS,
        bounds.has_content,
        bounds.max_col,
        sel.1,
        sel_end.1,
        view_w,
        frozen_w,
        cur_sx,
        PAD_EXTRA_COLS,
    )
}

/// Compute tight vertical scroll metrics (zero 80-row floor, zero `+32` ratchet).
pub(crate) fn compute_vertical_scroll_bounds(
    rows: &Axis,
    bounds: SheetVisualBounds,
    sel: (u32, u32),
    sel_end: (u32, u32),
    view_h: f32,
    frozen_h: f32,
    cur_sy: f32,
) -> AxisScrollBounds {
    compute_axis_scroll_bounds(
        rows,
        MAX_ROWS,
        bounds.has_content,
        bounds.max_row,
        sel.0,
        sel_end.0,
        view_h,
        frozen_h,
        cur_sy,
        PAD_EXTRA_ROWS,
    )
}

/// Apply mouse wheel soft-boundary stop along one axis:
/// - Fast wheel bursts / momentum flings approaching or crossing `content_max` stop cleanly
///   at `content_max` instead of overshooting into thousands of blank rows/columns.
/// - After pausing at least `WHEEL_SOFT_STOP_PAUSE_SECS` (~400ms), a deliberate follow-up
///   wheel gesture breaks through into blank space beyond `content_max`.
/// - Scrolling back toward 0 is never blocked and automatically re-arms the soft boundary.
pub(crate) fn apply_wheel_soft_boundary(
    cur: f32,
    delta: f32,
    content_max: f32,
    hard_max: f32,
    has_content: bool,
    now_secs: f64,
    state: &mut WheelSoftStopAxis,
) -> f32 {
    let hard_max = hard_max.max(0.0);
    let content_max = content_max.clamp(0.0, hard_max);
    let finish = |next: f32, state: &mut WheelSoftStopAxis| -> f32 {
        state.last_scroll_px = Some(next);
        state.last_content_max = Some(content_max);
        next
    };

    // Detect external scroll clamps/jumps (e.g. post-delete reclaim or filter re-anchor)
    // or a content boundary change that brought `cur` back to/inside `content_max`:
    // always re-arm soft-stop so a stale `breached = true` cannot bypass the new edge.
    if cur <= content_max + WHEEL_SOFT_STOP_EPS {
        let externally_moved = state
            .last_scroll_px
            .is_some_and(|prev| (cur - prev).abs() > WHEEL_SOFT_STOP_EPS);
        let boundary_changed = state
            .last_content_max
            .is_some_and(|prev_max| (content_max - prev_max).abs() > WHEEL_SOFT_STOP_EPS);
        if externally_moved || boundary_changed {
            state.breached = false;
            state.latched = false;
        }
    }

    if !has_content || delta == 0.0 {
        let next = (cur + delta).clamp(0.0, hard_max);
        state.latched = false;
        state.breached = next > content_max + WHEEL_SOFT_STOP_EPS;
        return finish(next, state);
    }
    if delta < 0.0 {
        let next = (cur + delta).clamp(0.0, hard_max);
        state.latched = false;
        if next <= content_max + WHEEL_SOFT_STOP_EPS {
            state.breached = false;
        }
        return finish(next, state);
    }
    // Positive delta (scrolling down / right).
    if cur > content_max + WHEEL_SOFT_STOP_EPS {
        state.latched = false;
        state.breached = true;
        return finish((cur + delta).clamp(0.0, hard_max), state);
    }
    if cur < content_max - WHEEL_SOFT_STOP_EPS {
        state.breached = false;
        if cur + delta <= content_max {
            state.latched = false;
            return finish((cur + delta).clamp(0.0, hard_max), state);
        }
        state.latched = true;
        state.last_edge_wheel_time = now_secs;
        return finish(content_max, state);
    }
    // Sitting right at the soft boundary.
    if state.breached {
        state.latched = false;
        return finish((cur + delta).clamp(0.0, hard_max), state);
    }
    if !state.latched {
        state.latched = true;
        state.last_edge_wheel_time = now_secs;
        return finish(content_max, state);
    }
    let elapsed = (now_secs - state.last_edge_wheel_time).max(0.0);
    if elapsed < WHEEL_SOFT_STOP_PAUSE_SECS {
        state.last_edge_wheel_time = now_secs;
        return finish(content_max, state);
    }
    state.latched = false;
    state.breached = true;
    finish((cur + delta).clamp(0.0, hard_max), state)
}

// ============================================================================
// O(log spans) Filtered Row Prefix Counter & Live Drag Tooltips
// ============================================================================

/// Precomputed prefix-sum index over `HiddenIndices::intervals()` supporting
/// `O(log spans)` hidden-row range counts during high-FPS scrollbar scrubbing.
#[derive(Clone, Debug, Default)]
pub(crate) struct HiddenPrefixIndex {
    intervals: Vec<(u32, u32)>,
    /// `prefix[i]` = total hidden indices in `intervals[0..i]`.
    prefix: Vec<u32>,
}

impl HiddenPrefixIndex {
    pub(crate) fn from_hidden(hidden: &HiddenIndices) -> Self {
        let src = hidden.intervals();
        let mut prefix = Vec::with_capacity(src.len() + 1);
        prefix.push(0);
        let mut acc = 0u32;
        for &(lo, hi) in src {
            acc = acc.saturating_add(hi.saturating_sub(lo).saturating_add(1));
            prefix.push(acc);
        }
        Self {
            intervals: src.to_vec(),
            prefix,
        }
    }

    /// Count hidden indices in `[0..=limit]` in `O(log spans)`.
    pub(crate) fn count_up_to(&self, limit: u32) -> u32 {
        if self.intervals.is_empty() {
            return 0;
        }
        let pos = self.intervals.partition_point(|&(lo, _)| lo <= limit);
        if pos == 0 {
            return 0;
        }
        let mut total = self.prefix[pos - 1];
        let (lo, hi) = self.intervals[pos - 1];
        let capped = hi.min(limit);
        total = total.saturating_add(capped.saturating_sub(lo).saturating_add(1));
        total
    }

    /// Count hidden indices in closed range `[lo..=hi]` in `O(log spans)`.
    pub(crate) fn count_in_range(&self, lo: u32, hi: u32) -> u32 {
        if lo > hi || self.intervals.is_empty() {
            return 0;
        }
        let upto_hi = self.count_up_to(hi);
        let before_lo = lo.checked_sub(1).map_or(0, |prev| self.count_up_to(prev));
        upto_hi.saturating_sub(before_lo)
    }
}

#[derive(Clone, Default)]
struct HiddenPrefixCache {
    entries: HashMap<(u64, u64), (u64, std::sync::Arc<HiddenPrefixIndex>)>,
}

/// Cached O(log spans) hidden-row prefix index keyed on `(doc_uid, sheet.identity, hidden_rows.revision())`.
pub(crate) fn cached_hidden_prefix(
    ctx: &egui::Context,
    doc_uid: u64,
    sh: &Sheet,
) -> std::sync::Arc<HiddenPrefixIndex> {
    let rev = sh.hidden_rows.revision();
    let map_key = (doc_uid, sh.identity);
    let cache_id = egui::Id::new("grid_hidden_row_prefix_cache");
    if let Some(hit) = ctx.data(|d| {
        d.get_temp::<HiddenPrefixCache>(cache_id).and_then(|c| {
            c.entries
                .get(&map_key)
                .filter(|(r, _)| *r == rev)
                .map(|(_, idx)| idx.clone())
        })
    }) {
        return hit;
    }
    let idx = std::sync::Arc::new(HiddenPrefixIndex::from_hidden(&sh.hidden_rows));
    ctx.data_mut(|d| {
        let cache = d.get_temp_mut_or_default::<HiddenPrefixCache>(cache_id);
        if cache.entries.len() >= HIDDEN_PREFIX_CACHE_CAP && !cache.entries.contains_key(&map_key) {
            cache.entries.clear();
        }
        cache.entries.insert(map_key, (rev, idx.clone()));
    });
    idx
}

/// Format an unsigned integer with ASCII comma thousands separators (`2340` -> `"2,340"`).
pub(crate) fn format_u32_grouped(n: u32) -> String {
    let raw = n.to_string();
    let len = raw.len();
    if len <= 3 {
        return raw;
    }
    let mut out = String::with_capacity(len + (len - 1) / 3);
    for (i, ch) in raw.chars().enumerate() {
        if i > 0 && (len - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Resolve active filter data range `(header_row, data_start, data_end)` covering `top_row`.
///
/// Prefers structured filters (`sh.filter` or `sh.tables[i].filter`) that actually have active
/// criteria (`has_any_active()`) and cover `top_row`, using each filter's own exact `data_end`
/// (avoiding inflation from unrelated tables). Falls back to `(0, 1, content_r2.max(last_hidden))`
/// only when `sh.hidden_rows` is non-empty with no active structured filter (in-place Advanced Filter).
fn active_filter_data_span(sh: &Sheet, top_row: u32, content_r2: u32) -> Option<(u32, u32, u32)> {
    if sh.hidden_rows.is_empty() {
        return None;
    }
    let mut has_structured_active = false;
    if let Some(f) = &sh.filter
        && f.has_any_active()
    {
        has_structured_active = true;
        let header = f.range.0;
        let data_start = header.saturating_add(1);
        let data_end = f.range.2;
        if data_end >= data_start && top_row >= data_start && top_row <= data_end {
            return Some((header, data_start, data_end));
        }
    }
    for t in &sh.tables {
        if let Some(f) = t.filter.as_deref()
            && f.has_any_active()
        {
            has_structured_active = true;
            let header = t.range.0;
            let data_start = header.saturating_add(1);
            let data_end = if t.totals_row {
                t.range.2.saturating_sub(1)
            } else {
                t.range.2
            };
            if data_end >= data_start && top_row >= data_start && top_row <= data_end {
                return Some((header, data_start, data_end));
            }
        }
    }
    if has_structured_active {
        return None;
    }
    let last_hidden = sh.hidden_rows.intervals().last().map(|&(_, hi)| hi).unwrap_or(0);
    let data_end = content_r2.max(last_hidden);
    (data_end >= 1).then_some((0, 1, data_end))
}

/// Build the live vertical scrollbar drag tooltip text.
pub(crate) fn format_vertical_drag_tooltip(
    sh: &Sheet,
    rows: &Axis,
    frozen_h: f32,
    fy: u32,
    scroll_y: f32,
    bounds: SheetVisualBounds,
    hidden_prefix: Option<&HiddenPrefixIndex>,
    fine_mode: bool,
) -> String {
    let top_row = rows
        .index_at((frozen_h + scroll_y).max(0.0))
        .max(fy)
        .min(MAX_ROWS - 1);
    let row_1 = format_u32_grouped(top_row.saturating_add(1));
    let en = crate::i18n::is_en();

    let mut text = if let Some((_, data_start, data_end)) =
        active_filter_data_span(sh, top_row, bounds.max_row)
        && let Some(prefix) = hidden_prefix
    {
        let total_span = data_end.saturating_sub(data_start).saturating_add(1);
        let hidden_total = prefix.count_in_range(data_start, data_end);
        let visible_total = total_span.saturating_sub(hidden_total);
        if visible_total > 0 && top_row >= data_start && top_row <= data_end {
            let hidden_up_to = prefix.count_in_range(data_start, top_row);
            let vis_pos = top_row
                .saturating_sub(data_start)
                .saturating_add(1)
                .saturating_sub(hidden_up_to)
                .clamp(1, visible_total);
            let pos_s = format_u32_grouped(vis_pos);
            let tot_s = format_u32_grouped(visible_total);
            if en {
                format!("{pos_s} / {tot_s} (Row {row_1})")
            } else {
                format!("第 {pos_s} / {tot_s} 条（行 {row_1}）")
            }
        } else if bounds.has_content && bounds.max_row > 0 {
            let tot_s = format_u32_grouped(bounds.max_row.saturating_add(1));
            if en {
                format!("Row {row_1} / {tot_s}")
            } else {
                format!("行 {row_1} / {tot_s}")
            }
        } else if en {
            format!("Row {row_1}")
        } else {
            format!("行 {row_1}")
        }
    } else if bounds.has_content && bounds.max_row > 0 {
        let tot_s = format_u32_grouped(bounds.max_row.saturating_add(1));
        if en {
            format!("Row {row_1} / {tot_s}")
        } else {
            format!("行 {row_1} / {tot_s}")
        }
    } else if en {
        format!("Row {row_1}")
    } else {
        format!("行 {row_1}")
    };

    if fine_mode {
        text.push_str(if en { " · Fine" } else { " · 精细" });
    }
    text
}

/// Truncate a single-line header preview safely at UTF-8 char boundaries.
fn compact_header_preview(raw: &str, max_chars: usize) -> Option<String> {
    let mut cleaned = String::new();
    let mut prev_space = true;
    for ch in raw.chars() {
        if ch.is_whitespace() {
            if !prev_space {
                cleaned.push(' ');
                prev_space = true;
            }
        } else {
            cleaned.push(ch);
            prev_space = false;
        }
    }
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut chars = trimmed.chars();
    let mut out = String::new();
    for _ in 0..max_chars {
        match chars.next() {
            Some(ch) => out.push(ch),
            None => return Some(out),
        }
    }
    if chars.next().is_some() {
        out.push('…');
    }
    Some(out)
}

/// Resolve the best header row for horizontal scrollbar column preview.
fn header_row_for_col(sh: &Sheet, col: u32) -> u32 {
    if let Some(f) = &sh.filter
        && col >= f.range.1
        && col <= f.range.3
    {
        return f.range.0;
    }
    for t in &sh.tables {
        if t.header_row && col >= t.range.1 && col <= t.range.3 {
            return t.range.0;
        }
    }
    0
}

/// Build the live horizontal scrollbar drag tooltip text (column letter + optional header preview).
pub(crate) fn format_horizontal_drag_tooltip(
    wb: &Workbook,
    sheet_idx: usize,
    cols: &Axis,
    frozen_w: f32,
    fx: u32,
    scroll_x: f32,
    fine_mode: bool,
) -> String {
    let left_col = cols
        .index_at((frozen_w + scroll_x).max(0.0))
        .max(fx)
        .min(MAX_COLS - 1);
    let col_str = col_label(left_col);
    let en = crate::i18n::is_en();

    let header = wb.sheets.get(sheet_idx).and_then(|sh| {
        let hr = header_row_for_col(sh, left_col);
        let disp = wb.display_cell(sheet_idx, hr, left_col);
        compact_header_preview(&disp, 16)
    });

    let mut text = match header {
        Some(hdr) if en => format!("Col {col_str} · {hdr}"),
        Some(hdr) => format!("列 {col_str} · {hdr}"),
        None if en => format!("Col {col_str}"),
        None => format!("列 {col_str}"),
    };
    if fine_mode {
        text.push_str(if en { " · Fine" } else { " · 精细" });
    }
    text
}

/// Compute clamped tooltip pill rect next to the active scrollbar thumb:
/// - Vertical scrollbar: to the left of `track_rect`, vertically centered on `thumb_rect`.
/// - Horizontal scrollbar: above `track_rect`, horizontally centered on `thumb_rect`.
pub(crate) fn compute_scrollbar_tooltip_rect(
    horizontal: bool,
    track_rect: Rect,
    thumb_rect: Rect,
    content_size: Vec2,
    viewport: Rect,
) -> Rect {
    const PAD: Vec2 = Vec2::new(18.0, 10.0);
    const GAP: f32 = 8.0;
    const MARGIN: f32 = 6.0;
    let safe = viewport.shrink(MARGIN);
    let size = Vec2::new(
        (content_size.x + PAD.x).max(PAD.x),
        (content_size.y + PAD.y).max(24.0),
    );
    let (mut x, mut y) = if horizontal {
        (
            thumb_rect.center().x - size.x * 0.5,
            track_rect.top() - GAP - size.y,
        )
    } else {
        (
            track_rect.left() - GAP - size.x,
            thumb_rect.center().y - size.y * 0.5,
        )
    };
    if horizontal && y < safe.top() {
        y = track_rect.bottom() + GAP;
    }
    if !horizontal && x < safe.left() {
        x = track_rect.right() + GAP;
    }
    x = x.clamp(safe.left(), (safe.right() - size.x).max(safe.left()));
    y = y.clamp(safe.top(), (safe.bottom() - size.y).max(safe.top()));
    Rect::from_min_size(Pos2::new(x, y), size)
}

/// Build a tabular-digit layout job so numbers do not jitter horizontally while scrubbing.
fn build_tooltip_layout_job(
    text: &str,
    primary_fg: Color32,
    secondary_fg: Color32,
) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    let append_mixed = |job: &mut egui::text::LayoutJob, seg: &str, color: Color32| {
        if seg.is_empty() {
            return;
        }
        let mut start = 0usize;
        let is_num = |ch: char| ch.is_ascii_digit() || ch == ',';
        let mut run_mono = seg.chars().next().is_some_and(is_num);
        for (idx, ch) in seg.char_indices() {
            let mono = is_num(ch);
            if mono != run_mono {
                job.append(
                    &seg[start..idx],
                    0.0,
                    egui::TextFormat {
                        font_id: if run_mono {
                            FontId::monospace(12.0)
                        } else {
                            FontId::proportional(12.0)
                        },
                        color,
                        ..Default::default()
                    },
                );
                start = idx;
                run_mono = mono;
            }
        }
        if start < seg.len() {
            job.append(
                &seg[start..],
                0.0,
                egui::TextFormat {
                    font_id: if run_mono {
                        FontId::monospace(12.0)
                    } else {
                        FontId::proportional(12.0)
                    },
                    color,
                    ..Default::default()
                },
            );
        }
    };

    if let Some((head, tail)) = text.split_once(" · ") {
        append_mixed(&mut job, head, primary_fg);
        append_mixed(&mut job, " · ", secondary_fg);
        append_mixed(&mut job, tail, secondary_fg);
    } else {
        append_mixed(&mut job, text, primary_fg);
    }
    job
}

/// Paint a non-interactive floating tooltip card pill next to the active scrollbar thumb
/// on `Order::Tooltip` using `theme::palette()` (with HighContrast support).
pub(crate) fn paint_scrollbar_drag_tooltip(
    ctx: &egui::Context,
    sb_id: egui::Id,
    horizontal: bool,
    track_rect: Rect,
    thumb_rect: Rect,
    text: &str,
) {
    if text.is_empty() {
        return;
    }
    let screen = ctx.screen_rect();
    if !screen.is_positive() {
        return;
    }
    let pal = theme::palette();
    let is_hc = pal.theme.resolve() == AppTheme::HighContrast;
    let (bg_fill, border_stroke, primary_fg, secondary_fg) = if is_hc {
        (
            pal.dialog_bg,
            Stroke::new(1.5_f32, pal.accent),
            pal.accent,
            pal.text,
        )
    } else {
        (
            pal.card_bg,
            Stroke::new(1.0_f32, pal.card_border),
            pal.text,
            pal.text_weak,
        )
    };
    let painter = ctx
        .layer_painter(egui::LayerId::new(
            egui::Order::Tooltip,
            sb_id.with("drag_tooltip"),
        ))
        .with_clip_rect(screen);
    let job = build_tooltip_layout_job(text, primary_fg, secondary_fg);
    let galley = painter.layout_job(job);
    let pill = compute_scrollbar_tooltip_rect(horizontal, track_rect, thumb_rect, galley.size(), screen);
    let corner = egui::CornerRadius::same(crate::tokens::surface::PILL_R);
    if !is_hc {
        let shadow = ui_kit::card_shadow(pal, 8, 2);
        if shadow != egui::epaint::Shadow::NONE {
            painter.add(shadow.as_shape(pill, corner));
        }
    }
    painter.rect(pill, corner, bg_fill, border_stroke, egui::StrokeKind::Inside);
    let text_pos = Pos2::new(
        pill.center().x - galley.size().x * 0.5,
        pill.center().y - galley.size().y * 0.5,
    );
    painter.galley(text_pos, galley, primary_fg);
}

#[cfg(test)]
mod tests {
    use super::*;
    use sheetcore::charts::Chart;
    use sheetcore::model::{Cell, Value};
    use sheetcore::pic::Picture;
    use sheetcore::pivot_engine::PivotTableModel;
    use sheetcore::pivot_multi::PivotSpec2;
    use sheetcore::sort_filter::Filter;
    use sheetcore::table::Table;
    use sheetcore::textbox::TextBox;

    #[test]
    fn whole_axis_and_to_edge_selections_never_explode_scroll_bounds() {
        let bounds = SheetVisualBounds {
            has_content: true,
            max_row: 19,
            max_col: 9,
        };
        let cols = Axis::new(72.0);
        let rows = Axis::new(20.0);

        // 1. Clicking col header C -> sel=(0,2), sel_end=(1_048_575, 2)
        let v_col = compute_vertical_scroll_bounds(
            &rows,
            bounds,
            (0, 2),
            (MAX_ROWS - 1, 2),
            600.0,
            0.0,
            0.0,
        );
        assert!(
            v_col.scrollbar_total < 1_000.0,
            "clicking col header must NOT explode vertical total: got {}",
            v_col.scrollbar_total
        );

        // 2. Clicking row header 5 -> sel=(4,0), sel_end=(4, 16_383)
        let h_row = compute_horizontal_scroll_bounds(
            &cols,
            bounds,
            (4, 0),
            (4, MAX_COLS - 1),
            500.0,
            0.0,
            0.0,
        );
        assert!(
            h_row.scrollbar_total < 1_000.0,
            "clicking row header must NOT explode horizontal total: got {}",
            h_row.scrollbar_total
        );

        // 3. Selecting K:XFD -> sel=(0,10), sel_end=(1_048_575, 16_383)
        let h_k_xfd = compute_horizontal_scroll_bounds(
            &cols,
            bounds,
            (0, 10),
            (MAX_ROWS - 1, MAX_COLS - 1),
            500.0,
            0.0,
            0.0,
        );
        let v_k_xfd = compute_vertical_scroll_bounds(
            &rows,
            bounds,
            (0, 10),
            (MAX_ROWS - 1, MAX_COLS - 1),
            600.0,
            0.0,
            0.0,
        );
        assert!(
            h_k_xfd.scrollbar_total < 1_000.0 && v_k_xfd.scrollbar_total < 1_000.0,
            "selecting K:XFD must not explode either axis: h={}, v={}",
            h_k_xfd.scrollbar_total,
            v_k_xfd.scrollbar_total
        );

        // 4. Selecting 500:1048576 -> sel=(499,0), sel_end=(1_048_575, 16_383)
        let v_tail = compute_vertical_scroll_bounds(
            &rows,
            bounds,
            (499, 0),
            (MAX_ROWS - 1, MAX_COLS - 1),
            600.0,
            0.0,
            0.0,
        );
        assert!(
            v_tail.scrollbar_total < 1_000.0,
            "selecting 500:1048576 must not explode vertical total: got {}",
            v_tail.scrollbar_total
        );
    }

    #[test]
    fn ten_column_sheet_has_tight_horizontal_extent_and_zero_outward_ratchet() {
        let bounds = SheetVisualBounds {
            has_content: true,
            max_row: 19,
            max_col: 9, // 10 columns A..J
        };
        let cols = Axis::new(100.0); // 10 cols = 1000px
        let view_w = 500.0;

        let b0 = compute_horizontal_scroll_bounds(&cols, bounds, (0, 0), (0, 0), view_w, 0.0, 0.0);
        // 1000px data + min(200px, 500*0.25=125px) = 1125px (old formula was 32*100=3200px!).
        assert!((b0.content_total - 1125.0).abs() < 0.01, "got {}", b0.content_total);
        assert!((b0.content_max_scroll - 625.0).abs() < 0.01);
        assert!((b0.scrollbar_total - 1125.0).abs() < 0.01);

        // Reaching right edge (cur_sx == content_max_scroll) must NOT expand total (zero ratchet!).
        let at_edge = compute_horizontal_scroll_bounds(
            &cols,
            bounds,
            (0, 0),
            (0, 0),
            view_w,
            0.0,
            b0.content_max_scroll,
        );
        assert!(
            (at_edge.scrollbar_total - b0.scrollbar_total).abs() < 0.01,
            "reaching edge must not ratchet outward: before={}, at_edge={}",
            b0.scrollbar_total,
            at_edge.scrollbar_total
        );

        // If user scrolls beyond content_max_scroll, scrolling back immediately shrinks total.
        let past = compute_horizontal_scroll_bounds(&cols, bounds, (0, 0), (0, 0), view_w, 0.0, 1500.0);
        assert!((past.scrollbar_total - 2000.0).abs() < 0.01);
        let back = compute_horizontal_scroll_bounds(&cols, bounds, (0, 0), (0, 0), view_w, 0.0, 200.0);
        assert!((back.scrollbar_total - 1125.0).abs() < 0.01);
    }

    #[test]
    fn filtered_10000_to_2000_rows_immediately_gives_5x_larger_thumb_proportion() {
        let mut rows_unfiltered = Axis::new(20.0);
        let bounds = SheetVisualBounds {
            has_content: true,
            max_row: 9_999,
            max_col: 4,
        };
        let view_h = 600.0;
        let b_all = compute_vertical_scroll_bounds(
            &rows_unfiltered,
            bounds,
            (0, 0),
            (0, 0),
            view_h,
            0.0,
            0.0,
        );
        let frac_all = b_all.body_view / b_all.scrollbar_total;

        // Hide 8,000 of the 10,000 rows (keep every 5th row).
        let mut hidden = HiddenIndices::new();
        for r in 0..10_000u32 {
            if r % 5 != 0 {
                hidden.insert(r);
            }
        }
        rows_unfiltered.hide_hidden(&hidden);

        let b_filt = compute_vertical_scroll_bounds(
            &rows_unfiltered,
            bounds,
            (0, 0),
            (0, 0),
            view_h,
            0.0,
            0.0,
        );
        let frac_filt = b_filt.body_view / b_filt.scrollbar_total;
        let ratio = frac_filt / frac_all;
        assert!(
            (4.8..=5.2).contains(&ratio),
            "filtered 10k->2k rows should yield ~5x thumb proportion, got ratio={ratio:.2} (all={frac_all:.5}, filt={frac_filt:.5})"
        );
    }

    #[test]
    fn visual_bounds_ignores_ghost_whitespace_but_includes_merges_pivots_tables_and_floating_objects() {
        let mut wb = Workbook::new_blank();
        {
            let sh = wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Text("Name".into()), formula: None });
            sh.set(4, 2, Cell { value: Value::Number(42.0), formula: None });
            // Trailing ghost whitespace far out -> must be ignored.
            sh.set(500, 50, Cell { value: Value::Text("   \t ".into()), formula: None });
            sh.set(600, 60, Cell { value: Value::Text("".into()), formula: None });
        }
        let b_cells = compute_sheet_visual_bounds(&wb, 0, None);
        assert_eq!(
            b_cells,
            SheetVisualBounds { has_content: true, max_row: 4, max_col: 2 }
        );

        // Merge extends bounds.
        wb.sheet_mut(0).merges.push((8, 1, 10, 6));
        let b_merge = compute_sheet_visual_bounds(&wb, 0, None);
        assert_eq!((b_merge.max_row, b_merge.max_col), (10, 6));

        // Table extends bounds.
        wb.sheet_mut(0).tables.push(Table {
            name: "T1".into(),
            display: "T1".into(),
            range: (0, 0, 15, 8),
            columns: vec![],
            column_ids: vec![],
            header_row: true,
            totals_row: false,
            style_name: String::new(),
            totals_fns: vec![],
            calculated_columns: Default::default(),
            filter: None,
        });
        assert_eq!(
            (
                compute_sheet_visual_bounds(&wb, 0, None).max_row,
                compute_sheet_visual_bounds(&wb, 0, None).max_col
            ),
            (15, 8)
        );

        // Chart extends bounds.
        let mut chart = Chart::default();
        chart.anchor = (2, 4, 25, 12);
        wb.sheet_mut(0).charts.push(chart);
        assert_eq!(
            (
                compute_sheet_visual_bounds(&wb, 0, None).max_row,
                compute_sheet_visual_bounds(&wb, 0, None).max_col
            ),
            (25, 12)
        );

        // Picture extends bounds.
        let mut pic = Picture::default();
        pic.rect = (5, 10, 30, 15);
        wb.sheet_mut(0).pictures.push(pic);
        assert_eq!(
            (
                compute_sheet_visual_bounds(&wb, 0, None).max_row,
                compute_sheet_visual_bounds(&wb, 0, None).max_col
            ),
            (30, 15)
        );

        // TextBox / Shape extends bounds (remember TextBox uses (col, dx, row, dy)!).
        let mut tb = TextBox::default();
        tb.from = (2, 0, 3, 0);
        tb.to = (18, 0, 40, 0);
        wb.sheet_mut(0).textboxes.push(tb);
        assert_eq!(
            (
                compute_sheet_visual_bounds(&wb, 0, None).max_row,
                compute_sheet_visual_bounds(&wb, 0, None).max_col
            ),
            (40, 18)
        );

        // PivotTableModel on target_sheet=0 extends bounds.
        let sid0 = wb.sheet(0).identity;
        wb.pivots.push(PivotTableModel::new(
            "Pivot1".into(),
            "Sheet1".into(),
            Some(sid0),
            0,
            (45, 20),
            PivotSpec2 {
                source: (0, 0, 4, 2),
                rows: Vec::new(),
                cols: Vec::new(),
                values: Vec::new(),
                filters: Vec::new(),
                layout: Default::default(),
            },
        ));
        wb.pivots[0].rect = (45, 20, 55, 24);
        assert_eq!(
            (
                compute_sheet_visual_bounds(&wb, 0, None).max_row,
                compute_sheet_visual_bounds(&wb, 0, None).max_col
            ),
            (55, 24)
        );
    }

    #[test]
    fn wheel_soft_boundary_stops_burst_at_edge_and_allows_passing_after_pause() {
        let mut axis = WheelSoftStopAxis::default();
        let content_max = 1000.0;
        let hard_max = 100_000.0;

        // Rapid wheel burst approaching & crossing content_max.
        let y1 = apply_wheel_soft_boundary(800.0, 150.0, content_max, hard_max, true, 1.00, &mut axis);
        assert_eq!(y1, 950.0);
        assert!(!axis.latched);

        let y2 = apply_wheel_soft_boundary(y1, 150.0, content_max, hard_max, true, 1.05, &mut axis);
        assert_eq!(y2, 1000.0, "first cross must stop cleanly at content_max");
        assert!(axis.latched);

        // Continued burst within pause window stays clamped at edge.
        let y3 = apply_wheel_soft_boundary(y2, 150.0, content_max, hard_max, true, 1.15, &mut axis);
        assert_eq!(y3, 1000.0);
        let y4 = apply_wheel_soft_boundary(y3, 150.0, content_max, hard_max, true, 1.25, &mut axis);
        assert_eq!(y4, 1000.0);

        // After >= 400ms pause, deliberate follow-up scroll passes into blank space.
        let y5 = apply_wheel_soft_boundary(y4, 150.0, content_max, hard_max, true, 1.70, &mut axis);
        assert_eq!(y5, 1150.0, "deliberate scroll after pause must pass boundary");
        assert!(axis.breached);

        // Scrolling back up into content never blocks and re-arms soft stop.
        let y6 = apply_wheel_soft_boundary(y5, -300.0, content_max, hard_max, true, 1.75, &mut axis);
        assert_eq!(y6, 850.0);
        assert!(!axis.breached && !axis.latched);

        // Approaching edge again stops cleanly again.
        let y7 = apply_wheel_soft_boundary(y6, 400.0, content_max, hard_max, true, 1.80, &mut axis);
        assert_eq!(y7, 1000.0);
    }

    #[test]
    fn drag_tooltip_formats_normal_filtered_header_and_fine_mode() {
        let _env = crate::test_env::TestEnv::new("scroll-drag-tooltip-format");
        let mut wb = Workbook::new_blank();
        {
            let sh = wb.sheet_mut(0);
            sh.set(0, 12, Cell { value: Value::Text("客户名称".into()), formula: None });
            for r in 1..=2000u32 {
                sh.set(r, 0, Cell { value: Value::Number(f64::from(r)), formula: None });
            }
            let mut f = Filter::new(0, 0, 2000, 12);
            f.allows.insert(0, ["2".to_owned()].into_iter().collect());
            sh.filter = Some(f);
            // Hide odd data rows 1, 3, 5, ..., 1999 -> 1,000 visible data rows (even rows 2..=2000).
            let mut hidden = HiddenIndices::new();
            for r in (1..=2000u32).step_by(2) {
                hidden.insert(r);
            }
            sh.hidden_rows = hidden;
        }
        let cols = Axis::new(72.0);
        let mut rows = Axis::new(20.0);
        rows.hide_hidden(&wb.sheet(0).hidden_rows);
        let bounds = compute_sheet_visual_bounds(&wb, 0, None);
        let prefix = HiddenPrefixIndex::from_hidden(&wb.sheet(0).hidden_rows);

        crate::i18n::set_current_lang(crate::i18n::AppLang::ZhCn);
        // Row index 200 is the 100th visible data row (even rows 2, 4, ..., 200).
        let sy = rows.pos(200);
        let v_txt = format_vertical_drag_tooltip(
            wb.sheet(0),
            &rows,
            0.0,
            0,
            sy,
            bounds,
            Some(&prefix),
            true,
        );
        assert_eq!(v_txt, "第 100 / 1,000 条（行 201） · 精细");

        let sx = cols.pos(12);
        let h_txt = format_horizontal_drag_tooltip(&wb, 0, &cols, 0.0, 0, sx, false);
        assert_eq!(h_txt, "列 M · 客户名称");

        crate::i18n::set_current_lang(crate::i18n::AppLang::EnUs);
        let h_en = format_horizontal_drag_tooltip(&wb, 0, &cols, 0.0, 0, sx, true);
        assert_eq!(h_en, "Col M · 客户名称 · Fine");
        crate::i18n::set_current_lang(crate::i18n::AppLang::ZhCn);
    }

    fn collect_shape_texts(shapes: &[egui::epaint::ClippedShape], out: &mut Vec<String>) {
        fn visit(shape: &egui::Shape, out: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(t) => out.push(t.galley.text().to_owned()),
                egui::Shape::Vec(v) => {
                    for s in v {
                        visit(s, out);
                    }
                }
                _ => {}
            }
        }
        for cs in shapes {
            visit(&cs.shape, out);
        }
    }

    #[test]
    fn empty_sheet_has_modest_scroll_and_arrow_edge_click_expands_on_demand() {
        let _env = crate::test_env::TestEnv::new("scroll-empty-arrow-expand");
        let cols = Axis::new(72.0);
        let empty = SheetVisualBounds::default();
        let b0 = compute_horizontal_scroll_bounds(&cols, empty, (0, 0), (0, 0), 500.0, 0.0, 0.0);
        assert!(!b0.has_content);
        // Modest 1.25x viewport extent (80% thumb, vs legacy 32-col = 2304px giant void).
        assert!((b0.content_total - 625.0).abs() < 0.01, "got {}", b0.content_total);
        assert!((b0.content_max_scroll - 125.0).abs() < 0.01);
        assert!((b0.scrollbar_total - 625.0).abs() < 0.01);

        // Clicking right arrow `a2` when already at the edge steps forward into blank columns up to hard_max.
        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(600.0, 120.0));
        let bar = Rect::from_min_size(Pos2::new(20.0, 40.0), Vec2::new(400.0, 14.0));
        let a2_center = Pos2::new(bar.right() - 7.0, bar.center().y);
        let mut sx = b0.content_max_scroll;
        let run = |time: f64, events: Vec<egui::Event>, scroll: &mut f32| {
            let b = compute_horizontal_scroll_bounds(&cols, empty, (0, 0), (0, 0), 500.0, 0.0, *scroll);
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    time: Some(time),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        crate::scrollbar_ex(
                            ui,
                            "empty_arrow_h",
                            bar,
                            true,
                            scroll,
                            b.scrollbar_total,
                            b.body_view,
                            crate::ScrollbarOptions {
                                hard_max: Some(b.hard_max_scroll),
                                drag_tooltip: None,
                            },
                        );
                    });
                },
            );
        };
        run(1.0, vec![], &mut sx);
        run(
            1.1,
            vec![
                egui::Event::PointerMoved(a2_center),
                egui::Event::PointerButton {
                    pos: a2_center,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            &mut sx,
        );
        run(
            1.2,
            vec![egui::Event::PointerButton {
                pos: a2_center,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
            &mut sx,
        );
        assert!(
            sx > b0.content_max_scroll + 100.0,
            "clicking right arrow at edge must expand into blank columns, got sx={sx}"
        );
        let b_expanded = compute_horizontal_scroll_bounds(&cols, empty, (0, 0), (0, 0), 500.0, 0.0, sx);
        assert!((b_expanded.scrollbar_total - (sx + 500.0)).abs() < 0.01);

        // Scrolling back to 0 shrinks total right back to the modest empty default.
        let b_back = compute_horizontal_scroll_bounds(&cols, empty, (0, 0), (0, 0), 500.0, 0.0, 0.0);
        assert!((b_back.scrollbar_total - 625.0).abs() < 0.01);
    }

    #[test]
    fn shift_fine_scrubbing_scales_drag_to_one_fifth_without_jump_on_toggle() {
        let _env = crate::test_env::TestEnv::new("scroll-shift-fine-scrub");
        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 400.0));
        let bar = Rect::from_min_size(Pos2::new(200.0, 20.0), Vec2::new(16.0, 300.0));
        let mut sy = 0.0_f32;
        let total = 20_000.0_f32;
        let view = 600.0_f32;

        let step = |time: f64, modifiers: egui::Modifiers, events: Vec<egui::Event>, scroll: &mut f32| {
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    time: Some(time),
                    modifiers,
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        crate::scrollbar_ex(
                            ui,
                            "fine_v",
                            bar,
                            false,
                            scroll,
                            total,
                            view,
                            crate::ScrollbarOptions::default(),
                        );
                    });
                },
            );
        };

        // Initial layout frame (thumb sits at top of inner track: y = 20 + 15 + 2 = 37, len = 24).
        step(1.0, egui::Modifiers::NONE, vec![], &mut sy);
        let grab_pt = Pos2::new(bar.center().x, bar.top() + 26.0);
        step(
            1.05,
            egui::Modifiers::NONE,
            vec![
                egui::Event::PointerMoved(grab_pt),
                egui::Event::PointerButton {
                    pos: grab_pt,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            &mut sy,
        );
        // Drag +50px normally (no Shift).
        let pt_norm = Pos2::new(bar.center().x, grab_pt.y + 50.0);
        step(1.10, egui::Modifiers::NONE, vec![egui::Event::PointerMoved(pt_norm)], &mut sy);
        let s_after_norm = sy;
        assert!(s_after_norm > 1_000.0, "normal +50px drag should move substantially, got {s_after_norm}");

        // Press Shift mid-drag at the EXACT same pointer position -> must have ZERO jump!
        let shift_mod = egui::Modifiers { shift: true, ..Default::default() };
        step(1.15, shift_mod, vec![egui::Event::PointerMoved(pt_norm)], &mut sy);
        assert!(
            (sy - s_after_norm).abs() < 1e-2,
            "engaging Shift mid-drag must not jump: before={s_after_norm}, after={sy}"
        );

        // Drag +50px WITH Shift held -> delta must be ~1/5 of normal +50px delta!
        let pt_shift = Pos2::new(bar.center().x, pt_norm.y + 50.0);
        step(1.20, shift_mod, vec![egui::Event::PointerMoved(pt_shift)], &mut sy);
        let delta_shift = sy - s_after_norm;
        let expected_shift = s_after_norm * 0.2;
        assert!(
            (delta_shift - expected_shift).abs() <= expected_shift * 0.03 + 1.0,
            "Shift drag delta must be 1/5 normal speed: got {delta_shift}, expected ~{expected_shift}"
        );
        let s_after_shift = sy;

        // Release Shift mid-drag at the same position -> ZERO jump!
        step(1.25, egui::Modifiers::NONE, vec![egui::Event::PointerMoved(pt_shift)], &mut sy);
        assert!(
            (sy - s_after_shift).abs() < 1e-2,
            "releasing Shift mid-drag must not jump: before={s_after_shift}, after={sy}"
        );

        // Drag +25px without Shift -> delta must return to exact 1:1 speed (~0.5 of +50px normal).
        let pt_after = Pos2::new(bar.center().x, pt_shift.y + 25.0);
        step(1.30, egui::Modifiers::NONE, vec![egui::Event::PointerMoved(pt_after)], &mut sy);
        let delta_resumed = sy - s_after_shift;
        let expected_resumed = s_after_norm * 0.5;
        assert!(
            (delta_resumed - expected_resumed).abs() <= expected_resumed * 0.03 + 1.0,
            "after releasing Shift speed must return to 1:1: got {delta_resumed}, expected ~{expected_resumed}"
        );
    }

    #[test]
    fn live_drag_tooltip_renders_in_tooltip_layer_and_respects_high_contrast() {
        let _env = crate::test_env::TestEnv::new("scroll-drag-tooltip-hc");
        crate::i18n::set_current_lang(crate::i18n::AppLang::ZhCn);
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(500.0, 400.0));
        let bar = Rect::from_min_size(Pos2::new(470.0, 20.0), Vec2::new(16.0, 300.0));
        let mut sy = 0.0_f32;

        // Idle frame: tooltip must NOT render.
        theme::apply_app_theme_and_accent(&ctx, AppTheme::Light, theme::AppAccent::Cobalt);
        let out_idle = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(1.0),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let mut tip = |_: f32, _: bool| "行 201 / 1,000".to_owned();
                    crate::scrollbar_ex(
                        ui,
                        "tip_v",
                        bar,
                        false,
                        &mut sy,
                        20_000.0,
                        600.0,
                        crate::ScrollbarOptions {
                            hard_max: Some(100_000.0),
                            drag_tooltip: Some(&mut tip),
                        },
                    );
                });
            },
        );
        let mut idle_texts = Vec::new();
        collect_shape_texts(&out_idle.shapes, &mut idle_texts);
        assert!(
            !idle_texts.iter().any(|t| t.contains("行 201")),
            "tooltip must stay hidden when not dragging"
        );

        // Dragging in HighContrast with Shift held -> renders crisp tooltip pill with accent stroke.
        theme::apply_app_theme_and_accent(&ctx, AppTheme::HighContrast, theme::AppAccent::Cobalt);
        let grab_pt = Pos2::new(bar.center().x, bar.top() + 26.0);
        let shift_mod = egui::Modifiers { shift: true, ..Default::default() };
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(1.1),
                modifiers: shift_mod,
                events: vec![
                    egui::Event::PointerMoved(grab_pt),
                    egui::Event::PointerButton {
                        pos: grab_pt,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: shift_mod,
                    },
                ],
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let mut tip = |_: f32, fine: bool| {
                        if fine { "行 201 / 1,000 · 精细".to_owned() } else { "行 201 / 1,000".to_owned() }
                    };
                    crate::scrollbar_ex(
                        ui,
                        "tip_v",
                        bar,
                        false,
                        &mut sy,
                        20_000.0,
                        600.0,
                        crate::ScrollbarOptions {
                            hard_max: Some(100_000.0),
                            drag_tooltip: Some(&mut tip),
                        },
                    );
                });
            },
        );
        let drag_pt = Pos2::new(bar.center().x, grab_pt.y + 40.0);
        let out_drag = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(1.2),
                modifiers: shift_mod,
                events: vec![egui::Event::PointerMoved(drag_pt)],
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let mut tip = |_: f32, fine: bool| {
                        if fine { "行 201 / 1,000 · 精细".to_owned() } else { "行 201 / 1,000".to_owned() }
                    };
                    crate::scrollbar_ex(
                        ui,
                        "tip_v",
                        bar,
                        false,
                        &mut sy,
                        20_000.0,
                        600.0,
                        crate::ScrollbarOptions {
                            hard_max: Some(100_000.0),
                            drag_tooltip: Some(&mut tip),
                        },
                    );
                });
            },
        );
        let mut drag_texts = Vec::new();
        collect_shape_texts(&out_drag.shapes, &mut drag_texts);
        assert!(
            drag_texts.iter().any(|t| t.contains("行 201 / 1,000 · 精细")),
            "drag tooltip text must render while dragging; got {drag_texts:?}"
        );
        let hc_pal = theme::palette_for(AppTheme::HighContrast);
        let has_hc_tooltip_border = out_drag.shapes.iter().any(|cs| {
            matches!(
                &cs.shape,
                egui::Shape::Rect(r) if r.fill == hc_pal.dialog_bg && r.stroke.color == hc_pal.accent
            )
        });
        assert!(
            has_hc_tooltip_border,
            "HighContrast drag tooltip must render opaque dialog_bg with accent border"
        );
        theme::apply_app_theme_and_accent(&ctx, AppTheme::Light, theme::AppAccent::Cobalt);
    }

    #[test]
    fn frozen_panes_scroll_bounds_and_tooltip_coordinate_math() {
        let _env = crate::test_env::TestEnv::new("scroll-frozen-bounds-tooltip");
        let rows = Axis::new(20.0);
        let bounds = SheetVisualBounds {
            has_content: true,
            max_row: 99, // 100 rows = 2000px
            max_col: 9,
        };
        let frozen_h = rows.pos(5); // 5 frozen rows = 100px
        let view_h = 500.0;
        let b = compute_vertical_scroll_bounds(&rows, bounds, (5, 0), (5, 0), view_h, frozen_h, 0.0);
        assert!((b.body_view - 400.0).abs() < 0.01);
        // Data end = 2000px, pad = min(120px, 400*0.25=100px) = 100px -> content_end = 2100px.
        // Scrollable total = 2100 - 100 = 2000px; max scroll = 2000 - 400 = 1600px.
        assert!((b.content_total - 2000.0).abs() < 0.01, "got {}", b.content_total);
        assert!((b.content_max_scroll - 1600.0).abs() < 0.01, "got {}", b.content_max_scroll);

        let wb = Workbook::new_blank();
        crate::i18n::set_current_lang(crate::i18n::AppLang::ZhCn);
        let tip0 = format_vertical_drag_tooltip(wb.sheet(0), &rows, frozen_h, 5, 0.0, bounds, None, false);
        assert_eq!(tip0, "行 6 / 100");
    }

    #[test]
    fn deleting_trailing_blank_cols_and_rows_immediately_reclaims_scroll_and_selection() {
        let _env = crate::test_env::TestEnv::new("scroll-post-delete-reclaim");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.interaction.last_view = Vec2::new(600.0, 400.0);

        // Populate 20 rows x 10 cols (A1:J20).
        {
            let sh = app.wb.sheet_mut(0);
            for r in 0..20u32 {
                for c in 0..10u32 {
                    sh.set(r, c, Cell { value: Value::Number((r * 10 + c + 1) as f64), formula: None });
                }
            }
        }

        // 1. Select K:XFD and scroll far right into blank void, then DeleteCols.
        app.sel = (0, 10);
        app.sel_end = (MAX_ROWS - 1, MAX_COLS - 1);
        app.doc.view.scroll.x = 2_400.0;
        app.interaction.scroll_target = Some(Vec2::new(2_600.0, 0.0));
        crate::structural_ops::structural(
            &mut *app,
            sheetcore::structural::Structural::DeleteCols {
                at: 10,
                n: MAX_COLS - 10,
            },
        );
        assert!(
            app.sel.1 <= 9 && app.sel_end.1 <= 9,
            "deleting K:XFD must collapse selection within data cols 0..=9, got sel={:?} end={:?}",
            app.sel,
            app.sel_end
        );
        assert_eq!(app.sel_end.0, 0, "whole-column tail selection should collapse cleanly");
        assert!(
            app.doc.view.scroll.x < 500.0,
            "stranded scroll.x must immediately shrink after deleting blank cols, got {}",
            app.doc.view.scroll.x
        );
        assert!(app.interaction.scroll_target.is_none());

        // 2. Select rows 500:1048576 and scroll far down, then DeleteRows.
        app.sel = (499, 0);
        app.sel_end = (MAX_ROWS - 1, MAX_COLS - 1);
        app.doc.view.scroll.y = 9_000.0;
        app.interaction.scroll_target = Some(Vec2::new(0.0, 9_500.0));
        crate::structural_ops::delete_rows_range(&mut *app, 499, MAX_ROWS - 1);
        assert!(
            app.sel.0 <= 19 && app.sel_end.0 <= 19,
            "deleting 500:1048576 must collapse selection within data rows 0..=19, got sel={:?} end={:?}",
            app.sel,
            app.sel_end
        );
        assert!(
            app.doc.view.scroll.y < 300.0,
            "stranded scroll.y must immediately shrink after deleting blank rows, got {}",
            app.doc.view.scroll.y
        );
        assert!(app.interaction.scroll_target.is_none());

        // 3. Multi-interval blank column deletion also reclaims.
        app.sel = (0, 12);
        app.sel_end = (MAX_ROWS - 1, 20);
        app.doc.view.scroll.x = 1_500.0;
        crate::structural_ops::delete_axis_intervals(&mut *app, true, vec![(12, 14), (17, 20)]);
        assert!(app.sel.1 <= 9 && app.sel_end.1 <= 9);
        assert!(app.doc.view.scroll.x < 500.0);

        // 4. Interior deletion (deleting col C while selecting C) keeps interior selection intact.
        app.sel = (0, 2);
        app.sel_end = (MAX_ROWS - 1, 2);
        crate::structural_ops::structural(
            &mut *app,
            sheetcore::structural::Structural::DeleteCols { at: 2, n: 1 },
        );
        assert_eq!(app.sel, (0, 2));
        assert_eq!(app.sel_end, (MAX_ROWS - 1, 2));
    }

    #[test]
    fn sheet_app_wheel_soft_boundary_stops_at_content_end_and_breaches_after_pause() {
        let _env = crate::test_env::TestEnv::new("scroll-wheel-soft-boundary-app");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        // 40 rows x 10 cols (row height 20px => 800px data height).
        {
            let sh = app.wb.sheet_mut(0);
            for r in 0..40u32 {
                sh.set(r, 0, Cell { value: Value::Number(f64::from(r + 1)), formula: None });
            }
        }
        let mut frame = eframe::Frame::_new_kittest();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 480.0));
        let mut run = |app: &mut crate::SheetApp, time: f64, events: Vec<egui::Event>| {
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    time: Some(time),
                    events,
                    ..Default::default()
                },
                |ctx| eframe::App::update(app, ctx, &mut frame),
            );
        };

        // Prime layout.
        run(&mut app, 1.0, vec![]);
        let grid_center = app.interaction.last_pane + app.interaction.last_view * 0.5;
        let (_, rows) = app.view_axes();
        let vb = compute_sheet_visual_bounds(&app.wb, 0, None);
        let view_h = (app.interaction.last_view.y - crate::HEAD_H).max(1.0);
        let expected_edge = compute_vertical_scroll_bounds(&rows, vb, app.sel, app.sel_end, view_h, 0.0, 0.0)
            .content_max_scroll;
        assert!(expected_edge > 100.0, "test sheet should be taller than viewport, edge={expected_edge}");

        // Rapid downward wheel burst (every 50ms) must stop right at content_max_scroll!
        for step_i in 0..10 {
            let t = 1.05 + (step_i as f64) * 0.05;
            run(
                &mut app,
                t,
                vec![
                    egui::Event::PointerMoved(grid_center),
                    egui::Event::MouseWheel {
                        unit: egui::MouseWheelUnit::Point,
                        delta: Vec2::new(0.0, -300.0),
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
        }
        assert!(
            (app.doc.view.scroll.y - expected_edge).abs() <= 2.0,
            "rapid wheel burst must stop at soft boundary {expected_edge}, got {}",
            app.doc.view.scroll.y
        );

        // After >= 450ms pause, a deliberate follow-up wheel passes beyond content_max_scroll.
        run(
            &mut app,
            2.10,
            vec![
                egui::Event::PointerMoved(grid_center),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: Vec2::new(0.0, -250.0),
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        assert!(
            app.doc.view.scroll.y > expected_edge + 50.0,
            "deliberate wheel after pause must break through soft boundary {expected_edge}, got {}",
            app.doc.view.scroll.y
        );
    }

    #[test]
    fn wheel_soft_boundary_rearms_after_external_clamp_to_content_max() {
        let mut axis = WheelSoftStopAxis::default();
        let hard_max = 100_000.0;

        // 1. Cross & breach content_max = 1000.0 into blank space (1300.0).
        let y1 = apply_wheel_soft_boundary(900.0, 200.0, 1000.0, hard_max, true, 1.00, &mut axis);
        assert_eq!(y1, 1000.0);
        let y2 = apply_wheel_soft_boundary(y1, 300.0, 1000.0, hard_max, true, 1.60, &mut axis);
        assert_eq!(y2, 1300.0);
        assert!(axis.breached);

        // 2. External reclaim clamps scroll right back to content_max (1000.0) without calling on_external_scroll.
        // Next positive wheel tick MUST re-arm and stop at 1000.0 instead of bypassing via stale `breached = true`.
        let y3 = apply_wheel_soft_boundary(1000.0, 150.0, 1000.0, hard_max, true, 1.70, &mut axis);
        assert_eq!(
            y3, 1000.0,
            "external clamp back to content_max must re-arm soft stop, got {y3}"
        );
        assert!(!axis.breached && axis.latched);

        // 3. Breach again, then shrink content_max (e.g. filter / delete shrinks 1000 -> 600 and clamps scroll to 600).
        let y4 = apply_wheel_soft_boundary(y3, 200.0, 1000.0, hard_max, true, 2.20, &mut axis);
        assert_eq!(y4, 1200.0);
        assert!(axis.breached);
        let y5 = apply_wheel_soft_boundary(600.0, 150.0, 600.0, hard_max, true, 2.25, &mut axis);
        assert_eq!(
            y5, 600.0,
            "shrunk content_max + clamped scroll must re-arm soft stop, got {y5}"
        );
        assert!(!axis.breached && axis.latched);
    }

    #[test]
    fn active_filter_tooltip_prefers_active_table_over_inactive_sheet_filter_and_supports_advanced_filter() {
        let _env = crate::test_env::TestEnv::new("scroll-multi-table-filter-tooltip");
        crate::i18n::set_current_lang(crate::i18n::AppLang::ZhCn);
        let mut wb = Workbook::new_blank();
        {
            let sh = wb.sheet_mut(0);
            for r in 0..=300u32 {
                sh.set(r, 0, Cell { value: Value::Number(f64::from(r)), formula: None });
            }
            // Inactive sheet-level filter (header dropdowns visible, no active criteria).
            sh.filter = Some(Filter::new(0, 0, 5, 2));

            // Table 1: rows 10..=110 (100 data rows: 11..=110), active filter hiding 11..=60 (50 visible).
            let mut f1 = Filter::new(10, 0, 110, 2);
            f1.allows.insert(0, ["ok".to_owned()].into_iter().collect());
            sh.tables.push(Table {
                name: "T1".into(),
                display: "T1".into(),
                range: (10, 0, 110, 2),
                columns: vec![],
                column_ids: vec![],
                header_row: true,
                totals_row: false,
                style_name: String::new(),
                totals_fns: vec![],
                calculated_columns: Default::default(),
                filter: Some(Box::new(f1)),
            });

            // Table 2: rows 200..=300 (99 data rows + totals row 300), active filter hiding 201..=250 (49 visible).
            let mut f2 = Filter::new(200, 0, 299, 2);
            f2.allows.insert(0, ["ok".to_owned()].into_iter().collect());
            sh.tables.push(Table {
                name: "T2".into(),
                display: "T2".into(),
                range: (200, 0, 300, 2),
                columns: vec![],
                column_ids: vec![],
                header_row: true,
                totals_row: true,
                style_name: String::new(),
                totals_fns: vec![],
                calculated_columns: Default::default(),
                filter: Some(Box::new(f2)),
            });

            let mut hidden = HiddenIndices::new();
            hidden.insert_range(11, 60);
            hidden.insert_range(201, 250);
            sh.hidden_rows = hidden;
        }

        let mut rows = Axis::new(20.0);
        rows.hide_hidden(&wb.sheet(0).hidden_rows);
        let bounds = compute_sheet_visual_bounds(&wb, 0, None);
        let prefix = HiddenPrefixIndex::from_hidden(&wb.sheet(0).hidden_rows);

        // Inside Table 1 at row 70 -> 10th visible row of Table 1's 50 visible rows (NOT inflated by Table 2!).
        let t1_tip = format_vertical_drag_tooltip(
            wb.sheet(0),
            &rows,
            0.0,
            0,
            rows.pos(70),
            bounds,
            Some(&prefix),
            false,
        );
        assert_eq!(t1_tip, "第 10 / 50 条（行 71）");

        // Inside Table 2 at row 260 -> 10th visible row of Table 2's 49 visible data rows.
        let t2_tip = format_vertical_drag_tooltip(
            wb.sheet(0),
            &rows,
            0.0,
            0,
            rows.pos(260),
            bounds,
            Some(&prefix),
            false,
        );
        assert_eq!(t2_tip, "第 10 / 49 条（行 261）");

        // Gap row 150 between tables falls back to normal row counter.
        let gap_tip = format_vertical_drag_tooltip(
            wb.sheet(0),
            &rows,
            0.0,
            0,
            rows.pos(150),
            bounds,
            Some(&prefix),
            false,
        );
        assert_eq!(gap_tip, "行 151 / 301");

        // In-place Advanced Filter (no active structured filters, only hidden_rows): falls back to 1..=content_r2.
        wb.sheet_mut(0).filter = None;
        wb.sheet_mut(0).tables.clear();
        let adv_tip = format_vertical_drag_tooltip(
            wb.sheet(0),
            &rows,
            0.0,
            0,
            rows.pos(70),
            bounds,
            Some(&prefix),
            false,
        );
        assert_eq!(adv_tip, "第 20 / 200 条（行 71）");
    }

    #[test]
    fn page_mode_suppresses_grid_scroll_clamp_on_delete_and_drag_tooltip() {
        let _env = crate::test_env::TestEnv::new("scroll-page-mode-guards");
        crate::i18n::set_current_lang(crate::i18n::AppLang::ZhCn);
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.interaction.last_view = Vec2::new(600.0, 400.0);
        {
            let sh = app.wb.sheet_mut(0);
            for r in 0..20u32 {
                for c in 0..5u32 {
                    sh.set(r, c, Cell { value: Value::Number(f64::from(r + c + 1)), formula: None });
                }
            }
        }
        // Page Layout mode (`view_mode = 1`): scroll is in PageGeo canvas pixels.
        app.doc.view.view_mode = 1;
        app.sel = (0, 6);
        app.sel_end = (MAX_ROWS - 1, 12);
        app.doc.view.scroll = Vec2::new(850.0, 1_250.0);
        crate::structural_ops::structural(
            &mut *app,
            sheetcore::structural::Structural::DeleteCols { at: 6, n: 7 },
        );
        // Selection collapses cleanly, while PageGeo scroll coordinates are NOT clamped against normal-grid bounds.
        assert!(app.sel.1 <= 4 && app.sel_end.1 <= 4);
        assert_eq!(app.doc.view.scroll.x, 850.0);
        assert_eq!(app.doc.view.scroll.y, 1_250.0);

        // Dragging vertical scrollbar in page mode must suppress normal-grid row drag tooltip.
        let mut frame = eframe::Frame::_new_kittest();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 500.0));
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(1.0),
                ..Default::default()
            },
            |ctx| eframe::App::update(&mut *app, ctx, &mut frame),
        );
        let vsb_x = screen.right() - crate::SB * 0.5;
        let grab_pt = Pos2::new(vsb_x, 200.0);
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(1.1),
                events: vec![
                    egui::Event::PointerMoved(grab_pt),
                    egui::Event::PointerButton {
                        pos: grab_pt,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
            |ctx| eframe::App::update(&mut *app, ctx, &mut frame),
        );
        let out_drag = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(1.2),
                events: vec![egui::Event::PointerMoved(Pos2::new(vsb_x, 260.0))],
                ..Default::default()
            },
            |ctx| eframe::App::update(&mut *app, ctx, &mut frame),
        );
        let mut texts = Vec::new();
        collect_shape_texts(&out_drag.shapes, &mut texts);
        assert!(
            !texts.iter().any(|t| t.starts_with("行 ") || t.starts_with("Row ")),
            "page mode must suppress grid row drag tooltip; got {texts:?}"
        );
    }
}
