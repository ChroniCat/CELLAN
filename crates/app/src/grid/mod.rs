//! Grid panes, viewport layout, painting and input routing.

mod geometry;
mod frozen;
mod retained;
pub(crate) use retained::{CellRenderCtx, has_filter_button_at, resolve_cell_text_color};
mod text_layout;
pub(crate) use text_layout::{CellTextInsets, cell_display_font};
#[allow(unused_imports)]
pub(crate) use retained::{density_row_scale, effective_grid_palette};
use cells::effective_borders;
mod headers;
pub(crate) use headers::{OutlineMetrics, cached_axis_visible_count, format_name_box_drag_dim};
#[cfg(test)]
pub(crate) use headers::{build_resize_hud_layout_job, compute_resize_hud_rect};
pub(crate) mod page_view;
pub(crate) mod scroll_bounds;
pub(crate) mod watermark_overlay;
use headers::GridLines;
mod gestures;
mod cells;
mod accessibility;
mod comments;
mod editor;
pub(crate) use editor::dv_search_id;
mod overlays;
mod canvas;
pub(crate) use canvas::build_picture_mesh;
use geometry::{hit_ref_quad_border, GridViewport, SelectionHitZones, GRID_DRAG_SELECT_DEADZONE_PX};
pub(crate) use geometry::{
    CellMoveDrag, CellRect, normalize_cell_rect, rect_contains_cell, rect_fully_covered_by,
    subtract_rect_from_all,
};
use super::*;

/// The release may arrive in the same frame as the last pointer motion.
/// Use its own position and modifiers, not a later hover or a key-up.
pub(crate) fn primary_release(input: &egui::InputState) -> Option<(egui::Pos2, egui::Modifiers)> {
    primary_button(input, false)
}

fn primary_button(input: &egui::InputState, down: bool) -> Option<(egui::Pos2, egui::Modifiers)> {
    if !(if down { input.pointer.primary_pressed() } else { input.pointer.primary_released() }) {
        return None;
    }
    input.events.iter().find_map(|event| match event {
        egui::Event::PointerButton {
            button: egui::PointerButton::Primary, pressed, pos, modifiers,
        } if *pressed == down => Some((*pos, *modifiers)),
        _ => None,
    })
}

/// The target must remain reachable after paging, resizing or zooming. At large
/// offsets a sub-ULP interpolation step can round back to the current position.
fn advance_smooth_scroll(scroll: &mut Vec2, target: &mut Option<Vec2>, limit: Vec2, dt: f32) -> bool {
    let clamp = |p: Vec2| egui::vec2(p.x.clamp(0.0, limit.x), p.y.clamp(0.0, limit.y));
    *scroll = clamp(*scroll);
    let Some(dest) = target.map(clamp) else { return false };
    let alpha = 1.0 - (-18.0 * dt.clamp(0.001, 0.05)).exp();
    let step = |from: f32, to: f32| {
        let next = from + (to - from) * alpha;
        if (to - from).abs() <= 0.6 || next == from { to } else { next }
    };
    *scroll = egui::vec2(step(scroll.x, dest.x), step(scroll.y, dest.y));
    *target = (*scroll != dest).then_some(dest);
    target.is_some()
}

/// 分页符拖拽命中热区单侧外扩像素（与绘制交互的 `.expand(4.)` 严格一致）。
const PAGE_BREAK_HIT_PAD: f32 = 4.0;

/// 分页预览（`pg.is_some()`）下，分页线坐标为 `first_edge + i * stride`（严格单调线性递增），
/// 以 O(1) 算术计算可能落在 `[clip_lo - gap - hit_pad, clip_hi + hit_pad]` 内的半开索引区间。
#[inline]
fn visible_paged_break_range(
    len: usize,
    first_edge: f32,
    stride: f32,
    clip_lo: f32,
    clip_hi: f32,
    gap: f32,
    hit_pad: f32,
) -> std::ops::Range<usize> {
    if len == 0
        || !stride.is_finite()
        || stride <= 0.0
        || !first_edge.is_finite()
        || clip_hi < clip_lo
    {
        return 0..0;
    }
    let min_edge = clip_lo - gap - hit_pad;
    let max_edge = clip_hi + hit_pad;
    let lo_f = ((min_edge - first_edge) / stride).floor() - 1.0;
    let hi_f = ((max_edge - first_edge) / stride).ceil() + 2.0;
    if hi_f <= 0.0 {
        return 0..0;
    }
    let start = if lo_f <= 0.0 {
        0
    } else if lo_f >= len as f32 {
        return 0..0;
    } else {
        (lo_f as usize).min(len)
    };
    let end = if hi_f >= len as f32 {
        len
    } else {
        (hi_f as usize).min(len)
    };
    if start >= end { 0..0 } else { start..end }
}

/// 普通视图 `show_pages` 下，`positions` 按内容距离升序且 `edge_of(distance)` 单调非减；
/// 用 O(log N) `partition_point` 定位首个可能落在 `[clip_lo - hit_pad, clip_hi + hit_pad]` 内的索引。
#[inline]
fn visible_normal_break_start<T: Copy>(
    positions: &[T],
    clip_lo: f32,
    clip_hi: f32,
    hit_pad: f32,
    mut edge_of: impl FnMut(T) -> f32,
) -> usize {
    if positions.is_empty() || clip_hi < clip_lo {
        return positions.len();
    }
    let min_edge = clip_lo - hit_pad;
    positions.partition_point(|&distance| edge_of(distance) < min_edge)
}

/// 上一帧网格视口的轻量命中快照（O(1) 拷贝），供帧首 OS 文件拖放把落点坐标精确映射到目标单元格。
pub(crate) struct GridHitSnapshot {
    pub(crate) doc_uid: u64,
    pub(crate) sheet_idx: usize,
    pub(crate) rect: Rect,
    pub(crate) content_rect: Rect,
    pub(crate) header: egui::Vec2,
    pub(crate) body: egui::Pos2,
    pub(crate) frozen: (u32, u32),
    pub(crate) scroll: egui::Vec2,
    pub(crate) split_scroll: egui::Vec2,
    pub(crate) split: bool,
    pub(crate) page: Option<std::sync::Arc<PageGeo>>,
    pub(crate) zoom: f32,
}

pub(crate) const FILTER_POPUP_DISMISSED_CLICK_KEY: &str = "filter_popup_dismissed_click";

/// 表头按行、起始列排序，绘制可见单元格时无需逐个遍历工作表中的所有表格。
struct FilterHeaders {
    ranges: Vec<CellRect>,
    active_cols: Vec<(u32, u32)>,
    fingerprint: Option<(CellRect, u64)>,
}

impl FilterHeaders {
    fn new(sheet: &sheetcore::Sheet) -> Self {
        use std::hash::{Hash, Hasher};
        let mut ranges = Vec::new();
        let mut active_cols = Vec::new();
        let mut hash = std::collections::hash_map::DefaultHasher::new();
        for filter in sheet.filters() {
            ranges.push(filter.range);
            let hr = filter.range.0;
            for &col in filter
                .allows
                .keys()
                .chain(filter.criteria.keys())
                .chain(filter.date_groups.keys())
                .chain(filter.color_filters.keys())
                .chain(filter.multi_color_filters.keys())
                .chain(filter.top_filters.keys())
                .chain(filter.dynamic_filters.keys())
            {
                if col >= filter.range.1 && col <= filter.range.3 && filter.has_col(col) {
                    active_cols.push((hr, col));
                }
            }
            grid_render_cache::filter_fingerprint(Some(filter)).hash(&mut hash);
        }
        ranges.sort_unstable();
        active_cols.sort_unstable();
        active_cols.dedup();
        let fingerprint = ranges.first().map(|&range| (range, hash.finish()));
        Self { ranges, active_cols, fingerprint }
    }

    #[inline]
    fn is_active(&self, row: u32, col: u32) -> bool {
        !self.active_cols.is_empty() && self.active_cols.binary_search(&(row, col)).is_ok()
    }

    fn at(&self, row: u32, col: u32) -> Option<CellRect> {
        let end = self.ranges.partition_point(|r| (r.0, r.1) <= (row, col));
        let range = *self.ranges.get(end.checked_sub(1)?)?;
        (range.0 == row && col <= range.3).then_some(range)
    }

    fn in_merge(&self, r1: u32, col: u32, r2: u32) -> Option<CellRect> {
        if r1 == r2 { return self.at(r1, col); }
        self.ranges.iter().copied().find(|&(header, first, _, last)| {
            (r1..=r2).contains(&header) && (first..=last).contains(&col)
        })
    }
}

/// 按下表格单元格时的选择手势模式（与 `grid_press` 同步置位与清空）。
#[derive(Clone, Debug, Default)]
pub(crate) enum GridPressMode {
    #[default]
    None,
    /// 普通点选/框选：`anchor` 为按下锚点，拖动时按合并闭包更新选区。
    Replace { anchor: (u32, u32) },
    /// Ctrl 追加非连续选区：按下时已把上一选区存入 `extra_sel`，`anchor` 为新块锚点。
    CtrlAdd { anchor: (u32, u32) },
    /// Ctrl 反选/取消选中：以按下前选区快照为底，拖动时实时按 `anchor..=cur` 合并闭包扣除。
    CtrlDeselect {
        anchor: (u32, u32),
        before_sel: (u32, u32),
        before_sel_end: (u32, u32),
        before_nav_rect: Option<CellRect>,
        before_extra: Vec<(u32, u32, u32, u32)>,
        before_rects: Vec<(u32, u32, u32, u32)>,
        /// 上一次已应用的扣除矩形：鼠标静止时扣除区不变，跳过重算/重绘，避免 100% FPS 空转。
        last_cut: Option<CellRect>,
    },
    /// Shift+按下连续扩选：保留原锚点 `anchor`，拖动时按合并闭包扩展。
    ShiftExtend { anchor: (u32, u32) },
    /// Ctrl+Shift+按下连续扩选：保留 `extra_sel` 与原锚点 `anchor`，拖动时按合并闭包扩展。
    CtrlShiftExtend { anchor: (u32, u32) },
    /// 按下超链接单元格（普通单击或 Ctrl+单击）：短按松开直接打开链接；
    /// 非 Ctrl 模式下拖动超出死区或长按超过阈值时自动转为普通选区/拖选。
    Hyperlink {
        anchor: (u32, u32),
        ctrl: bool,
        press_time: f64,
        press_pos: egui::Pos2,
    },
    /// 按下自动筛选或表格表头漏斗按钮：松开弹出筛选面板，全程保留当前单元格选区且不触发拖选。
    FilterArrow,
}

/// 鼠标按住拖动拾取公式引用的激活态（仅在有效网格单元格或表头按下启动拾取时置位，
/// 松开按键/提交/取消/切表/点击输入框时立即清零，杜绝残留 `pick_anchor`/`pick_span`
/// 把后续点击或拖选输入框文字误判成网格拖选引用）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum FormulaPickDrag {
    #[default]
    None,
    /// 从网格单元格正文按下发起的区域引用拖拽
    Cells,
    /// 从行号/列标按下发起的整行/整列引用拖拽
    Header,
}

/// 行号/列标拖选进行态（支持普通/Ctrl 追加拖选与 Ctrl 反选拖选）。
#[derive(Clone, Debug)]
pub(crate) struct HeaderSelDrag {
    pub(crate) is_row: bool,
    pub(crate) anchor: u32,
    pub(crate) deselect: Option<HeaderDeselectSnapshot>,
    /// 上一次已应用的拖选终点行/列：鼠标静止时终点不变即跳过选区重算与 `request_repaint`。
    pub(crate) last_cur: Option<u32>,
}

#[derive(Clone, Debug)]
pub(crate) struct HeaderDeselectSnapshot {
    pub(crate) before_sel: (u32, u32),
    pub(crate) before_sel_end: (u32, u32),
    pub(crate) before_nav_rect: Option<CellRect>,
    pub(crate) before_extra: Vec<(u32, u32, u32, u32)>,
    pub(crate) before_rects: Vec<(u32, u32, u32, u32)>,
}

const PAGE_GAP: f32 = 26.0;
pub(crate) const PAGE_PAD: f32 = 18.0;

#[derive(Clone, Copy, PartialEq, Eq)]
enum GridLayer {
    Active,
    Passive, // split pane or detached workbook canvas
    Comparison,
}

/// Geometry and clipping shared by all layers of a single grid pane.
struct GridSurface<'a, 'axis> {
    view: &'a GridViewport<'axis>,
    response: &'a egui::Response,
    painter: &'a egui::Painter,
    readonly: bool,
}

/// 按冻结窗格 / 拆分窗格将选区矩形 `(r1, c1, r2, c2)` 切分到最多 4 个象限（左上/上/左/正文），
/// 返回 `(象限原始像素框, 象限裁剪框, [左/右/上/下是否为选区外边界])`。
pub(super) fn selection_quads(
    view: &GridViewport<'_>,
    root_clip: Rect,
    rect: (u32, u32, u32, u32),
) -> Vec<(Rect, Rect, [bool; 4])> {
    let (rr1, rc1, rr2, rc2) = (
        rect.0.min(rect.2),
        rect.1.min(rect.3),
        rect.0.max(rect.2),
        rect.1.max(rect.3),
    );
    let origin = view.rect.min;
    let max = view.rect.max;
    let head_w = view.header.x;
    let hh = view.header.y;
    let fx = view.x.frozen_index;
    let fy = view.y.frozen_index;
    let body_x = if fx > 0 { view.x.body_start } else { origin.x + head_w };
    let body_y = if fy > 0 { view.y.body_start } else { origin.y + hh };
    let rows = view.y.axis;
    let cols = view.x.axis;
    let mut out = Vec::with_capacity(4);

    let mut y_bands: [(u32, u32, bool, f32, f32); 2] = [(0, 0, false, 0.0, 0.0); 2];
    let mut ny = 0usize;
    if view.split {
        if fy > 0 {
            let split_top = (body_y - 2.5).round();
            let split_bot = split_top + 5.0;
            y_bands[ny] = (rr1, rr2, true, origin.y + hh, split_top.min(max.y));
            ny += 1;
            y_bands[ny] = (rr1, rr2, false, split_bot.max(origin.y + hh), max.y);
            ny += 1;
        } else {
            y_bands[ny] = (rr1, rr2, false, origin.y + hh, max.y);
            ny += 1;
        }
    } else {
        if fy > 0 && rr1 < fy {
            y_bands[ny] = (rr1, rr2.min(fy - 1), true, origin.y + hh, body_y.min(max.y));
            ny += 1;
        }
        let body_r1 = if fy > 0 { rr1.max(fy) } else { rr1 };
        if body_r1 <= rr2 {
            let y_lo = if fy > 0 { body_y } else { origin.y + hh };
            y_bands[ny] = (body_r1, rr2, false, y_lo, max.y);
            ny += 1;
        }
    }

    let mut x_bands: [(u32, u32, bool, f32, f32); 2] = [(0, 0, false, 0.0, 0.0); 2];
    let mut nx = 0usize;
    if view.split {
        if fx > 0 {
            let split_left = (body_x - 2.5).round();
            let split_right = split_left + 5.0;
            x_bands[nx] = (rc1, rc2, true, origin.x + head_w, split_left.min(max.x));
            nx += 1;
            x_bands[nx] = (rc1, rc2, false, split_right.max(origin.x + head_w), max.x);
            nx += 1;
        } else {
            x_bands[nx] = (rc1, rc2, false, origin.x + head_w, max.x);
            nx += 1;
        }
    } else {
        if fx > 0 && rc1 < fx {
            x_bands[nx] = (rc1, rc2.min(fx - 1), true, origin.x + head_w, body_x.min(max.x));
            nx += 1;
        }
        let body_c1 = if fx > 0 { rc1.max(fx) } else { rc1 };
        if body_c1 <= rc2 {
            let x_lo = if fx > 0 { body_x } else { origin.x + head_w };
            x_bands[nx] = (body_c1, rc2, false, x_lo, max.x);
            nx += 1;
        }
    }

    for &(qr1, qr2, y_froz, cy0, cy1) in &y_bands[..ny] {
        if cy1 <= cy0 {
            continue;
        }
        let (y0, y1) = if y_froz {
            (view.y.frozen(qr1), view.y.frozen(qr2) + rows.size(qr2))
        } else {
            (view.y.body(qr1), view.y.body(qr2) + view.y.display_size(qr2))
        };
        for &(qc1, qc2, x_froz, cx0, cx1) in &x_bands[..nx] {
            if cx1 <= cx0 {
                continue;
            }
            let (x0, x1) = if x_froz {
                (view.x.frozen(qc1), view.x.frozen(qc2) + cols.size(qc2))
            } else {
                (view.x.body(qc1), view.x.body(qc2) + view.x.display_size(qc2))
            };
            let qclip = Rect::from_min_max(egui::pos2(cx0, cy0), egui::pos2(cx1, cy1))
                .intersect(root_clip);
            if qclip.width() <= 0.0 || qclip.height() <= 0.0 {
                continue;
            }
            let qraw = Rect::from_min_max(egui::pos2(x0, y0), egui::pos2(x1, y1));
            if !qraw.intersects(qclip) {
                continue;
            }
            let edges = [qc1 == rc1, qc2 == rc2, qr1 == rr1, qr2 == rr2];
            out.push((qraw, qclip, edges));
        }
    }
    out
}

/// The notice over a grid while picture files are dragged above it.
fn paint_drop_banner(painter: &egui::Painter, area: Rect, title: &str, subtitle: &str, accent: Color32) {
    if area.width() <= 140.0 || area.height() <= 72.0 {
        return;
    }
    let pal = theme::palette();
    let painter = painter.with_clip_rect(area);
    let banner_rect = Rect::from_center_size(
        egui::pos2(area.center().x, (area.top() + 38.0).min(area.center().y)),
        Vec2::new((area.width() - 32.0).clamp(210.0, 320.0), 52.0),
    );
    painter.rect(
        banner_rect,
        10.0_f32,
        pal.dialog_bg,
        Stroke::new(1.5_f32, accent),
        egui::StrokeKind::Inside,
    );
    let icon_rect = Rect::from_center_size(
        egui::pos2(banner_rect.left() + 22.0, banner_rect.center().y),
        Vec2::splat(18.0),
    );
    ui_icons::draw(&painter, icon_rect, Icon::Image, accent);
    ui_kit::paint_medium(
        &painter,
        egui::pos2(banner_rect.left() + 40.0, banner_rect.center().y - 8.0),
        Align2::LEFT_CENTER,
        title,
        12.5,
        pal.text,
    );
    painter.text(
        egui::pos2(banner_rect.left() + 40.0, banner_rect.center().y + 10.0),
        Align2::LEFT_CENTER,
        subtitle,
        FontId::proportional(11.0),
        pal.text_weak,
    );
}

/// 仅当主选区四条真实外边完整落在当前可视象限内且非拆分窗格时，
/// 施加 1.5px 细微圆角；跨冻结窗格、拆分窗格或视口裁切边一律保持 0px 锐角齐平。
#[inline]
fn selection_frame_rounding(qraw: Rect, qclip: Rect, edges: [bool; 4], is_split: bool) -> f32 {
    let all_four = edges == [true, true, true, true];
    let fully_visible = qraw.left() >= qclip.left() - 0.5
        && qraw.right() <= qclip.right() + 0.5
        && qraw.top() >= qclip.top() - 0.5
        && qraw.bottom() <= qclip.bottom() + 0.5;
    if all_four && !is_split && fully_visible && qraw.width() >= 6.0 && qraw.height() >= 6.0 {
        1.5
    } else {
        0.0
    }
}

/// 绘制跨冻结象限选区外框的可见外沿（内描 2px，不画冻结拆分接缝内边）。
fn draw_selection_quad_border(
    qp: &egui::Painter,
    qraw: Rect,
    qclip: Rect,
    edges: [bool; 4],
    color: Color32,
) {
    let t = 2.0_f32;
    let vis = qraw.intersect(qclip.expand(t * 2.0));
    if vis.width() <= 0.0 || vis.height() <= 0.0 {
        return;
    }
    let [left, right, top, bottom] = edges;
    if left && qraw.left() >= qclip.left() - t && qraw.left() <= qclip.right() {
        qp.rect_filled(
            Rect::from_min_max(
                egui::pos2(qraw.left(), vis.top()),
                egui::pos2((qraw.left() + t).min(qraw.right()), vis.bottom()),
            ),
            0.0,
            color,
        );
    }
    if right && qraw.right() >= qclip.left() && qraw.right() <= qclip.right() + t {
        qp.rect_filled(
            Rect::from_min_max(
                egui::pos2((qraw.right() - t).max(qraw.left()), vis.top()),
                egui::pos2(qraw.right(), vis.bottom()),
            ),
            0.0,
            color,
        );
    }
    if top && qraw.top() >= qclip.top() - t && qraw.top() <= qclip.bottom() {
        qp.rect_filled(
            Rect::from_min_max(
                egui::pos2(vis.left(), qraw.top()),
                egui::pos2(vis.right(), (qraw.top() + t).min(qraw.bottom())),
            ),
            0.0,
            color,
        );
    }
    if bottom && qraw.bottom() >= qclip.top() && qraw.bottom() <= qclip.bottom() + t {
        qp.rect_filled(
            Rect::from_min_max(
                egui::pos2(vis.left(), (qraw.bottom() - t).max(qraw.top())),
                egui::pos2(vis.right(), qraw.bottom()),
            ),
            0.0,
            color,
        );
    }
}

#[derive(Clone, Copy)]
struct VisibleCells<'a> {
    body_rows: &'a [u32],
    body_cols: &'a [u32],
    frozen_rows: &'a [u32],
    frozen_cols: &'a [u32],
}

/// Visit just the visible cells of one output column. A split pane can show
/// the same coordinate twice, with distinct origins and clipping rectangles.
fn flash_column_cells(
    surface: &GridSurface<'_, '_>,
    visible: VisibleCells<'_>,
    col: u32,
    mut draw: impl FnMut(u32, Rect, Rect),
) {
    let view = surface.view;
    let root = surface.painter.clip_rect().intersect(view.rect);
    for (left, cols) in [(true, visible.frozen_cols), (false, visible.body_cols)] {
        if cols.binary_search(&col).is_err() {
            continue;
        }
        let (x, x0, x1) = if left {
            (view.x.frozen(col), view.x.header_end, view.x.body_start)
        } else {
            (view.x.body(col), view.x.body_start, view.rect.right())
        };
        for (top, rows) in [(true, visible.frozen_rows), (false, visible.body_rows)] {
            let (y0, y1) = if top {
                (view.y.header_end, view.y.body_start)
            } else {
                (view.y.body_start, view.rect.bottom())
            };
            let pane = root.intersect(Rect::from_min_max(egui::pos2(x0, y0), egui::pos2(x1, y1)));
            if !pane.is_positive() {
                continue;
            }
            for &row in rows {
                let y = if top {
                    view.y.frozen(row)
                } else {
                    view.y.body(row)
                };
                let raw = Rect::from_min_size(
                    egui::pos2(x, y),
                    Vec2::new(view.x.display_size(col), view.y.display_size(row)),
                );
                let clip = pane.intersect(raw.shrink(1.0));
                if clip.is_positive() {
                    draw(row, raw, clip);
                }
            }
        }
    }
}
impl SheetApp {
    fn draw_flash_guidance(
        &mut self,
        ctx: &egui::Context,
        surface: &GridSurface<'_, '_>,
        visible: VisibleCells<'_>,
        font_zoom: f32,
    ) {
        let pal = self.effective_grid_palette();
        if self.editor.flash_ghost.is_some() {
            if !self.flash_ghost_current() {
                self.clear_flash_ghost();
            } else {
                let ghost = self.editor.flash_ghost.as_mut().unwrap();
                let waiting = ghost.ready.is_none();
                if !ghost.poll(ctx) {
                    self.clear_flash_ghost();
                } else if let Some((_, plan)) = self
                    .editor
                    .flash_ghost
                    .as_ref()
                    .and_then(|g| g.ready.as_ref())
                {
                    if waiting {
                        // Formula/list validation needs a speculative workbook transaction.
                        // Reserve that cost for an explicit Ctrl+E request.
                        let rules = &self.wb.sheet(self.sheet_idx).dv;
                        if !rules.is_empty() {
                            let index = sheetcore::dv::DvIndex::new(rules);
                            let expensive = plan.writes.iter().any(|w| {
                                index.find(rules, w.row, w.col).is_some_and(|dv| {
                                    dv.kind == sheetcore::dv::DvKind::List
                                        || dv.needs_formula_eval(self.wb.date_system)
                                })
                            });
                            if expensive
                                || !matches!(
                                    self.validate_flash_fill(std::slice::from_ref(plan), false),
                                    Ok(notices) if notices.cells.is_empty()
                                )
                            {
                                self.clear_flash_ghost();
                                return;
                            }
                        }
                    }
                    let mut painted = false;
                    let col = plan.dst_col;
                    flash_column_cells(surface, visible, col, |row, cell, clip| {
                        let Ok(idx) = plan.writes.binary_search_by_key(&row, |w| w.row) else {
                            return;
                        };
                        let write = &plan.writes[idx];
                        let st = self
                            .wb
                            .styles
                            .get(self.wb.sheet(self.sheet_idx).style_of(row, col));
                        let size = (st.size * 4.0 / 3.0 * font_zoom * self.interaction.paint_scale)
                            .max(5.0);
                        let font = FontId::new(size, cell_family(&st.font));
                        let align = cell_text_align(st.halign, &write.cell.value);
                        let x = match align {
                            Align2::RIGHT_CENTER => cell.right() - 3.0,
                            Align2::CENTER_CENTER => cell.center().x,
                            _ => cell.left() + 3.0,
                        };
                        let text = sheetcore::style::format_value_in(
                            self.wb.date_system,
                            &write.cell.value,
                            write.auto_format.as_deref().unwrap_or(&st.format),
                        );
                        if text.trim().is_empty() {
                            return;
                        }
                        let bounds = surface.painter.with_clip_rect(clip).text(
                            egui::pos2(x, cell.center().y),
                            align,
                            text,
                            font,
                            pal.text_muted,
                        );
                        painted |= clip.intersects(bounds);
                    });
                    let ghost = self.editor.flash_ghost.as_mut().unwrap();
                    let changed = ghost.shown != painted;
                    ghost.shown = painted;
                    if changed && painted {
                        self.status = crate::flash_ghost::hint().into();
                    } else if changed && self.status == crate::flash_ghost::hint() {
                        self.status.clear();
                    }
                }
            }
        }
        if let Some(session) = self.editor.last_flash_fill.as_ref()
            && !session.dismissed
            && session.target.sheet == self.sheet_idx
            && session.target.valid(self)
            && session.stamp == self.flash_stamp()
        {
            for s in session.columns().filter(|s| !s.unmatched.is_empty()) {
                flash_column_cells(surface, visible, s.dst_col, |row, cell, clip| {
                    if s.unmatched.binary_search(&row).is_err()
                        || !self
                            .wb
                            .sheet(self.sheet_idx)
                            .input_state(row, s.dst_col)
                            .is_empty()
                    {
                        return;
                    }
                    let tip = cell.right_top() + Vec2::new(-1.0, 1.0);
                    let d = (6.0 * surface.view.zoom)
                        .clamp(4.0, 10.0)
                        .min(cell.height() * 0.4)
                        .min(cell.width() * 0.4);
                    surface
                        .painter
                        .with_clip_rect(clip)
                        .add(egui::Shape::convex_polygon(
                            vec![tip - Vec2::new(d, 0.0), tip, tip + Vec2::new(0.0, d)],
                            pal.warn_fg,
                            Stroke::NONE,
                        ));
                });
            }
        }
    }

    /// 主入口：没有比较对象时整块画；有就左右各一半
    pub(crate) fn draw_grid(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        if self.doc.compare.compare.is_none() || self.doc.compare.compare_window {
            self.grid_scrollbars(ui);
            self.draw_grid_pane(ui, ctx, false);
            self.flush_dump();
            return;
        }
        let avail = ui.available_size();
        let half = (avail.x - 8.0) / 2.0;
        ui.horizontal_top(|ui| {
            ui.allocate_ui(Vec2::new(half, avail.y), |ui| {
                self.draw_grid_pane(ui, ctx, false);
            });
            ui.separator();
            ui.allocate_ui_with_layout(Vec2::new(half, avail.y), egui::Layout::bottom_up(egui::Align::Min), |ui| {
                let close = ui_kit::compact_button(ui, crate::i18n::pick("关闭比较", "Close Compare")).clicked();
                if close {
                    crate::small_dialogs::workspace_info::close_compare(self);
                    ctx.request_repaint();
                } else {
                    ui.allocate_ui_with_layout(ui.available_size(), egui::Layout::top_down(egui::Align::Min), |ui| {
                        self.draw_compare_pane(ui, ctx);
                        self.draw_read_only_drop_hint(ui, ctx);
                    });
                }
            });
        });
        self.flush_dump();
    }

    /// 把这一帧两个面板的绘制记录写出去（只写一次）
    pub(crate) fn flush_dump(&mut self) {
        if self.probes.dump_accum.is_empty() {
            return;
        }
        // 可选：等到第 N 秒再落盘（验证「运行一段时间后」的状态）
        if let Ok(v) = std::env::var("SC_DUMP_AT") {
            if let Ok(secs) = v.parse::<u64>() {
                if self.app.t0.elapsed().as_secs() < secs {
                    // 还没到时候：丢掉这一帧的记录，否则文件里会混进历史帧
                    self.probes.dump_accum.clear();
                    return;
                }
            }
        }
        if let Ok(path) = std::env::var("SC_DUMP") {
            eprintln!(
                "[dbg] t={}s 写 dump: (0,0)={:?} (2,0)={:?} 格数={}",
                self.app.t0.elapsed().as_secs(),
                self.wb.sheet(0).get(0, 0).map(|c| c.value.display()),
                self.wb.sheet(0).get(2, 0).map(|c| c.value.display()),
                self.wb.sheet(0).len()
            );
            let _ = std::fs::write(path, &self.probes.dump_accum);
            self.probes.dump_once = false;
            self.probes.dump_accum.clear();
        } else {
            self.probes.dump_accum.clear();
        }
    }

    /// Excel 的滚动条：右侧 17px 竖条 + 底部 17px 横条，两端的箭头都在
    pub(crate) fn grid_scrollbars(&mut self, ui: &mut egui::Ui) {
        let (_, rows) = self.view_axes();
        let view = self.interaction.last_view;
        let view_h = (view.y - HEAD_H).max(1.0);
        let mut sy = self.doc.view.scroll.y;
        let (sh_id, fy, frozen_h, visual_bounds) = {
            let sh = self.wb.sheet(self.sheet_idx);
            self.caches.cf_inputs.activate_sheet_for_doc(
                sh.identity,
                self.workspace.wb_epoch,
                self.doc_uid,
                self.doc_gen,
                self.wb.coord_epoch(),
                sh.cell_version(),
                self.wb.date_system,
                &mut self.caches.cf_stats,
                &mut self.caches.cf_cache,
                &mut self.caches.cf_stats_gen,
            );
            self.caches
                .cf_inputs
                .merges
                .ensure(sh, self.doc_gen, self.workspace.wb_epoch);
            let merges_max = (!sh.merges.is_empty()).then(|| {
                (
                    self.caches.cf_inputs.merges.max_row(),
                    self.caches.cf_inputs.merges.max_col(),
                )
            });
            let (fy, _) = structural_ops::effective_freeze_panes(self.doc.view.view_mode, sh.freeze);
            let frozen_h = rows.pos(fy);
            let vb = scroll_bounds::cached_sheet_visual_bounds(
                ui.ctx(),
                self.doc_uid,
                self.doc_gen,
                self.workspace.wb_epoch,
                &self.wb,
                self.sheet_idx,
                merges_max,
            );
            (sh.identity, fy, frozen_h, vb)
        };
        self.interaction.wheel_soft_stop.sync_sheet(sh_id);
        let page_total_h = (self.doc.view.view_mode != 0).then(|| {
            self.caches
                .page_geometry
                .as_ref()
                .filter(|(k, _, _)| k.0 == sh_id && k.4 == self.doc.view.view_mode)
                .map(|(_, _, g)| g.total_h + PAGE_PAD)
        }).flatten();
        let make_vbounds = |cur_sy: f32| -> scroll_bounds::AxisScrollBounds {
            if let Some(pg_h) = page_total_h {
                let body_view = view_h.max(1.0);
                let content_total = pg_h.max(body_view);
                let content_max = (content_total - body_view).max(0.0);
                scroll_bounds::AxisScrollBounds {
                    body_view,
                    content_total,
                    content_max_scroll: content_max,
                    scrollbar_total: content_total.max(cur_sy + body_view),
                    hard_max_scroll: content_max,
                    has_content: true,
                }
            } else {
                scroll_bounds::compute_vertical_scroll_bounds(
                    &rows,
                    visual_bounds,
                    self.sel,
                    self.sel_end,
                    view_h,
                    frozen_h,
                    cur_sy,
                )
            }
        };
        let mut sb_res = ScrollbarResult::default();
        let mut final_bounds = make_vbounds(sy);
        egui::SidePanel::right("grid_vsb")
            .exact_width(SB)
            .frame(egui::Frame::NONE.fill(theme::palette().status_bg))
            .show_inside(ui, |ui| {
                let r = ui.max_rect();
                ui.painter().rect_filled(
                    Rect::from_min_size(r.min, Vec2::new(r.width(), HEAD_H)),
                    0.0,
                    theme::palette().header_bg,
                );
                let track = Rect::from_min_max(
                    egui::pos2(r.left(), r.top() + HEAD_H),
                    r.max,
                );
                if !self.chrome.dialog_modal && self.interaction.ctx_menu.is_none() {
                    let hover_vsb = ui
                        .ctx()
                        .input(|ip| {
                            ip.pointer.hover_pos().is_some_and(|p| {
                                track.contains(p)
                                    && !self
                                        .interaction.last_comment_callout_rects
                                        .iter()
                                        .any(|r| r.contains(p))
                            })
                        });
                    if hover_vsb {
                        let (ctrl, d, now_secs) =
                            ui.input(|ip| (ip.modifiers.command, ip.raw_scroll_delta, ip.time));
                        if !ctrl && d.y.abs() > 0.1 {
                            let b = make_vbounds(sy);
                            sy = if page_total_h.is_some() {
                                (sy - d.y).clamp(0.0, b.hard_max_scroll)
                            } else {
                                scroll_bounds::apply_wheel_soft_boundary(
                                    sy,
                                    -d.y,
                                    b.content_max_scroll,
                                    b.hard_max_scroll,
                                    b.has_content,
                                    now_secs,
                                    &mut self.interaction.wheel_soft_stop.y,
                                )
                            };
                            self.interaction.scroll_target = None;
                            ui.ctx().request_repaint();
                        }
                    }
                }
                final_bounds = make_vbounds(sy);
                let sh = self.wb.sheet(self.sheet_idx);
                let tip_ctx = ui.ctx().clone();
                let doc_uid = self.doc_uid;
                let mut tip = |scroll_px: f32, fine: bool| {
                    let prefix = (!sh.hidden_rows.is_empty())
                        .then(|| scroll_bounds::cached_hidden_prefix(&tip_ctx, doc_uid, sh));
                    scroll_bounds::format_vertical_drag_tooltip(
                        sh,
                        &rows,
                        frozen_h,
                        fy,
                        scroll_px,
                        visual_bounds,
                        prefix.as_deref(),
                        fine,
                    )
                };
                let drag_tooltip: Option<&mut dyn FnMut(f32, bool) -> String> =
                    if self.doc.view.view_mode == 0 && page_total_h.is_none() {
                        Some(&mut tip)
                    } else {
                        None
                    };
                sb_res = scrollbar_ex(
                    ui,
                    "vsb",
                    track,
                    false,
                    &mut sy,
                    final_bounds.scrollbar_total,
                    final_bounds.body_view,
                    ScrollbarOptions {
                        hard_max: Some(final_bounds.hard_max_scroll),
                        drag_tooltip,
                    },
                );
            });
        let clamped_sy = sy.clamp(0.0, final_bounds.hard_max_scroll);
        self.doc.view.scroll.y = clamped_sy;
        if sb_res.changed || sb_res.dragging {
            self.interaction.scroll_target = None;
            self.interaction
                .wheel_soft_stop
                .on_external_scroll(false, clamped_sy, final_bounds.content_max_scroll);
        }
    }

    /// 解析当前生效的网格画布调色板（支持深色模式下开启「保留亮色表格纸张」`paper_canvas_in_dark`）。
    #[inline]
    pub(crate) fn effective_grid_palette(&self) -> theme::ThemePalette {
        effective_grid_palette(theme::palette(), self.app.prefs.paper_canvas_in_dark)
    }

    fn screen_row_density(&self) -> f32 {
        if self.doc.view.view_mode == 0 { density_row_scale(self.app.prefs.grid_density) } else { 1.0 }
    }

    /// 当前表的显示版式：隐藏的行/列按 0 尺寸（和 Excel 一样，不是删数据）
    pub(crate) fn view_axes(&self) -> (std::sync::Arc<sheetcore::layout::Axis>, std::sync::Arc<sheetcore::layout::Axis>) {
        let s = self.wb.sheet(self.sheet_idx);
        // UI-12：缩放与画布行高密度只作用于表格几何（行高/列宽/命中），不回写模型，也不缩放功能区。
        let z = self.doc.view.zoom.clamp(0.1, 4.0);
        // Printed pages have physical row heights. Normal view projects the
        // original break indices onto the user's density-adjusted axes.
        let row_density = self.screen_row_density();
        let row_z = z * row_density;
        let scale_key = u64::from(z.to_bits()) | (u64::from(row_density.to_bits()) << 32);
        let revisions = [
            s.cols.revision(),
            s.rows.revision(),
            s.hidden_cols.revision(),
            s.hidden_rows.revision(),
            s.hidden_rows_user.revision(),
            scale_key,
        ];
        if let Some(cache) = self.caches.view_axes_cache.borrow().as_ref() {
            if cache.revisions == revisions {
                return (cache.cols.clone(), cache.rows.clone());
            }
        }
        // 二级基础轴缓存（`z = 1.0`）：
        // 1) 连续滚轮缩放/密度切换时直接对已合入隐藏行的 `base_rows`/`base_cols` 线性缩放，零 `HashSet` 遍历；
        // 2) 隐藏集变化时先归并排序再 `hide_many`，以升序追加代替随机哈希序平衡树插入。
        let (cols, rows) = {
            let cached = self.caches.normal_page_breaks.stash_and_take_base_axes(s.identity);
            let hid_r_rev = (s.hidden_rows.revision(), s.hidden_rows_user.revision());
            let hid_c_rev = s.hidden_cols.revision();
            let cols_rev = s.cols.revision();
            let rows_rev = s.rows.revision();
            let cols_hit = cached
                .as_ref()
                .is_some_and(|b| b.hidden_cols_rev == hid_c_rev && b.cols_rev == cols_rev);
            let rows_hit = cached
                .as_ref()
                .is_some_and(|b| b.hidden_rows_rev == hid_r_rev && b.rows_rev == rows_rev);
            let base_cols = if cols_hit {
                cached.as_ref().unwrap().base_cols.clone()
            } else {
                let mut c_axis = s.cols.clone();
                c_axis.hide_hidden(&s.hidden_cols);
                std::sync::Arc::new(c_axis)
            };
            let base_rows = if rows_hit {
                cached.as_ref().unwrap().base_rows.clone()
            } else {
                let mut r_axis = s.rows.clone();
                r_axis.hide_hidden(&s.hidden_rows);
                r_axis.hide_hidden(&s.hidden_rows_user);
                std::sync::Arc::new(r_axis)
            };
            let (cols, rows, scaled) = if (z - 1.0).abs() < 1e-6 && (row_density - 1.0).abs() < 1e-6 {
                let kept_scaled = if cols_hit && rows_hit {
                    cached.and_then(|b| b.scaled)
                } else {
                    None
                };
                (base_cols.clone(), base_rows.clone(), kept_scaled)
            } else if cols_hit
                && rows_hit
                && let Some((sc, sr)) = cached
                    .as_ref()
                    .and_then(|b| b.scaled.as_ref())
                    .filter(|(sk, _, _)| *sk == scale_key)
                    .map(|(_, sc, sr)| (sc.clone(), sr.clone()))
            {
                (sc.clone(), sr.clone(), Some((scale_key, sc, sr)))
            } else {
                let sc = if (z - 1.0).abs() < 1e-6 {
                    base_cols.clone()
                } else {
                    std::sync::Arc::new(base_cols.scaled(z))
                };
                let sr = if (row_z - 1.0).abs() < 1e-6 {
                    base_rows.clone()
                } else {
                    std::sync::Arc::new(base_rows.scaled(row_z))
                };
                (sc.clone(), sr.clone(), Some((scale_key, sc, sr)))
            };
            *self.caches.normal_page_breaks.base_axes.borrow_mut() =
                Some(grid_render_cache::BaseAxesCache {
                    doc_uid: self.doc_uid,
                    sheet_id: s.identity,
                    cols_rev,
                    rows_rev,
                    hidden_cols_rev: hid_c_rev,
                    hidden_rows_rev: hid_r_rev,
                    base_cols,
                    base_rows,
                    scaled,
                });
            (cols, rows)
        };
        *self.caches.view_axes_cache.borrow_mut() = Some(ViewAxesCache {
            revisions,
            cols: cols.clone(),
            rows: rows.clone(),
        });
        (cols, rows)
    }

    /// UI-12.2：缩放时保持表格左上角那个单元格不动（Excel 的行为）。
    /// 冻结区不随滚动，所以锚点按「冻结宽度 + scroll」换算（直接按缩放比线性换算新滚动偏移，消除单帧二次重建 `view_axes`）。
    pub(crate) fn set_zoom(&mut self, z: f32) {
        let z = z.clamp(0.1, 4.0);
        let old_z = self.doc.view.zoom.clamp(0.1, 4.0);
        if (z - old_z).abs() < 0.0001 {
            return;
        }
        let (cols, rows) = self.view_axes();
        let (fx, fy) = {
            // 模型里的 freeze 是 (冻结行数, 冻结列数)
            let (fy, fx) = self.wb.sheet(self.sheet_idx).freeze.unwrap_or((0, 0));
            (fx.min(16_383), fy.min(1_048_575))
        };
        let fw = cols.pos(fx);
        let fh = rows.pos(fy);
        let ax = fw + self.doc.view.scroll.x;
        let ay = fh + self.doc.view.scroll.y;
        let cx = cols.index_at(ax);
        let cy = rows.index_at(ay);
        let fx_frac = ((ax - cols.pos(cx)) / cols.size(cx).max(1.0)).clamp(0.0, 1.0);
        let fy_frac = ((ay - rows.pos(cy)) / rows.size(cy).max(1.0)).clamp(0.0, 1.0);
        let ratio = z / old_z;
        self.doc.view.zoom = z;
        self.doc.view.scroll.x = ((cols.pos(cx) + fx_frac * cols.size(cx) - fw) * ratio).max(0.0);
        self.doc.view.scroll.y = ((rows.pos(cy) + fy_frac * rows.size(cy) - fh) * ratio).max(0.0);
        let pct = (z * 100.0).round().clamp(10.0, 400.0) as u16;
        self.wb.set_sheet_zoom_local(self.sheet_idx, pct);
    }

    /// 交互式连续缩放（Ribbon 视图滑杆 / 状态栏滑杆）：统一走表格几何缩放（绝不污染 `egui::Context::set_zoom_factor`），
    /// 并在连续拖动期间启用 5% 档位字号光栅防抖，松手 100ms 后补绘最终清晰字号。
    pub(crate) fn set_zoom_interactive(&mut self, z: f32, ctx: &egui::Context) {
        let prev = self.doc.view.zoom;
        self.set_zoom(z);
        if (self.doc.view.zoom - prev).abs() >= 0.0001 {
            self.caches.normal_page_breaks.wheel_zoom_until =
                Some(std::time::Instant::now() + std::time::Duration::from_millis(100));
            ctx.request_repaint_after(std::time::Duration::from_millis(110));
        }
    }

    /// UI-24.2：活动单元格的可访问名字（所有字符串格式化与合并格二分查询全部放入惰性闭包，无读屏器时每帧零堆分配）。
    pub(crate) fn draw_grid_pane(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, readonly: bool) {
        if !readonly && self.doc.view.view_mode == 0 && self.wb.sheet(self.sheet_idx).freeze.is_none()
            && let Some(split) = self.doc.view.split_panes.take()
        {
            self.draw_split_grid(ui,ctx,split);
        } else {
            if !readonly {
                self.interaction.split_grid_hits.clear();
            }
            self.draw_grid_contents(ui,ctx,readonly);
        }
    }

    /// The comparison host borrows the main grid's renderer, never its
    /// edit/drag state, viewport measurements or recalculation priority.
    pub(crate) fn draw_comparison_grid(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let mut secondary = self.doc.compare.interaction.take().unwrap_or_default();
        if self.doc.compare.compare_sync {
            if let Some(target) = &mut secondary.scroll_target {
                target.y = self.doc.view.scroll.y;
            }
        }
        std::mem::swap(&mut self.interaction, &mut secondary);
        let split = self.doc.view.split_panes.take();
        let extra = std::mem::take(&mut self.doc.view.extra_sel);
        self.draw_grid_layer(ui, ctx, GridLayer::Comparison);
        self.doc.view.extra_sel = extra;
        self.doc.view.split_panes = split;
        std::mem::swap(&mut self.interaction, &mut secondary);
        self.doc.compare.interaction = Some(secondary);
    }

    pub(crate) fn draw_grid_contents(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, readonly: bool) {
        self.draw_grid_layer(ui, ctx, if readonly { GridLayer::Passive } else { GridLayer::Active });
    }

    fn draw_grid_layer(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, role: GridLayer) {
        let readonly = role != GridLayer::Active;
        if role != GridLayer::Comparison && self.interaction.layout_drag_target.as_ref().is_some_and(|target| target.sheet != self.sheet_idx || !target.valid(self)) {
            self.cancel_layout_drags();
        }
        let avail = ui.available_size();
        let previous_view = self.interaction.last_view;
        self.interaction.last_view = avail;
        if self.probes.reveal_probe_selection && !readonly && !self.workspace.show_start {
            // SC_PPP takes effect on the following frame. Wait for the real pane before
            // revealing the requested cell, including when the workbook opens on the first frame.
            let dpi_ready = debug_flags::var("SC_PPP")
                .and_then(|v| v.parse::<f32>().ok())
                .is_none_or(|ppp| (ctx.pixels_per_point() - ppp).abs() < 0.001);
            if dpi_ready && avail == previous_view && avail.x > HEAD_W && avail.y > HEAD_H {
                self.ensure_visible();
                self.probes.reveal_probe_selection = false;
            } else {
                ctx.request_repaint();
            }
        }
        if !ui.input(|i| i.pointer.any_down()) {
            self.interaction.drag_cancelled_until_release = false;
        }
        // The originating view must process the end of the gesture before releasing its anchor.
        if role != GridLayer::Comparison && !ui.input(|i| i.pointer.primary_down() || i.pointer.primary_released()) {
            self.editor.pick_drag = FormulaPickDrag::None;
        }
        if role != GridLayer::Comparison && self.chrome.dialog_modal {
            self.clear_grid_press();
            self.editor.pick_drag = FormulaPickDrag::None;
            self.interaction.cell_move = None;
            self.interaction.cell_move_armed = None;
            self.interaction.fill_drag = None;
            self.interaction.header_move = None;
        }
        // Keep the native selection drag, but no brushes, fill handles or object edits.
        let range_pick = !readonly && self.dialogs.picking_dialog_range();
        let readonly = readonly || range_pick;
        let active_brush = self.clipboard.border_brush.filter(|_| !readonly);
        let readonly = readonly || active_brush.is_some();
        let pane_sense = if self.chrome.dialog_modal {
            egui::Sense::hover()
        } else {
            Sense::click_and_drag()
        };
        let (resp, painter) = ui.allocate_painter(avail, pane_sense);
        let origin = resp.rect.min;
        self.interaction.last_pane = origin;
        // 视图 → 标题：关掉列标/行号后表头占 0 像素，网格从左上角开始
        // 列/行分级大纲轨道：有分级组合且开启分级符号时，在列标上方/行号左侧开辟独立大纲区
        let outline = self.outline_groups();
        let outline_metrics = headers::OutlineMetrics::from_sheet(
            self.doc.view.show_headings,
            self.wb.sheet(self.sheet_idx).outline_symbols,
            &outline,
        );
        let hh = structural_ops::effective_header_height(
            self.doc.view.show_headings,
            outline_metrics.col_gutter_h,
        );
        let grid_pal = self.effective_grid_palette();
        painter.rect_filled(resp.rect, 0.0, grid_pal.grid_bg);

        // 版式快照：列宽/行高随文件而变；被筛选/手动隐藏的行列按 0 尺寸处理
        let (base_cols, base_rows) = self.view_axes();
        let cols = self.interaction.col_drag.as_ref().and_then(|d| d.preview.as_ref()).map_or_else(|| base_cols.clone(), |(_, axis)| axis.clone());
        let rows = self.interaction.row_drag.as_ref().and_then(|d| d.preview.as_ref()).map_or_else(|| base_rows.clone(), |(_, axis)| axis.clone());
        // ---- 页面布局 / 分页预览几何 ----
        let page_mode = self.doc.view.view_mode != 0;
        // 冻结窗格 / 拆分窗格：页面视图下关闭（与页间距叠在一起会错位）
        let is_split = !page_mode && self.wb.sheet(self.sheet_idx).freeze.is_none() && self.doc.view.split_panes.is_some();
        let (fy, fx) = if page_mode {
            (0, 0)
        } else if is_split {
            let s = self.doc.view.split_panes.unwrap_or((0, 0));
            (
                s.0.min(structural_ops::MAX_FREEZE_ROWS),
                s.1.min(structural_ops::MAX_FREEZE_COLS),
            )
        } else {
            structural_ops::effective_freeze_panes(
                self.doc.view.view_mode,
                self.wb.sheet(self.sheet_idx).freeze,
            )
        };
        let frozen_w = cols.pos(fx);
        let frozen_h = rows.pos(fy);

        // 滚轮：Ctrl+滚轮仅缩放松手不滚动；Shift+滚轮横向滚动；
        // 拆分窗格开启时，悬停在上方/左侧拆分窗格的滚轮仅独立滚动对应拆分窗格（self.split_scroll）；
        // 按 Windows 系统滚动行数（SPI_GETWHEELSCROLLLINES）换算像素，并支持平滑缓动。
        let pivot_hover_pos = ui.input(|i| i.pointer.hover_pos());
        let over_pivot_filter = self.pivot_ui.grid_filter.is_some()
            && pivot_hover_pos.is_some_and(|p| {
                ctx.memory(|m| {
                    ["pivot_grid_filter_popup", "pivot_grid_filter_submenu", "pivot_grid_filter_sub2"]
                        .iter()
                        .any(|id| m.area_rect(egui::Id::new(*id)).is_some_and(|r| r.contains(p)))
                })
            });
        let over_formula_help = self.editing.is_some()
            && pivot_hover_pos.is_some_and(|p| pointer_over_formula_help(ctx, p));
        let over_comment_callout = self.dialogs.note.note_edit.is_none()
            && pivot_hover_pos
                .is_some_and(|p| self.interaction.last_comment_callout_rects.iter().any(|r| r.contains(p)));
        if resp.hovered()
            && !self.chrome.dialog_modal
            && !over_pivot_filter
            && !over_formula_help
            && !over_comment_callout
        {
            let (ctrl, shift, d, hover_pos, now_secs) = ui.input(|i| {
                (
                    i.modifiers.command,
                    i.modifiers.shift,
                    i.raw_scroll_delta,
                    i.pointer.hover_pos(),
                    i.time,
                )
            });
            if !ctrl && (d.x.abs() > 0.01 || d.y.abs() > 0.01) {
                let scale_y = if self.app.wheel_scroll_lines == u32::MAX {
                    (avail.y * 0.85) / 50.0
                } else {
                    (self.app.wheel_scroll_lines.max(1) as f32
                        * ROW_H
                        * self.doc.view.zoom
                        * self.screen_row_density())
                        / 50.0
                };
                let delta = if shift && d.x.abs() < 0.5 {
                    Vec2::new(-d.y * scale_y, 0.0)
                } else {
                    Vec2::new(-d.x * scale_y, -d.y * scale_y)
                };
                let pre_head_w = structural_ops::effective_header_width(
                    self.doc.view.show_headings,
                    outline_metrics.row_gutter_w,
                    rows.index_at(self.doc.view.scroll.y + avail.y - hh) + 1,
                );
                let in_split_top = is_split && fy > 0 && hover_pos.is_some_and(|p| p.y >= origin.y + hh && p.y < origin.y + hh + frozen_h);
                let in_split_left = is_split && fx > 0 && hover_pos.is_some_and(|p| p.x >= origin.x + pre_head_w && p.x < origin.x + pre_head_w + frozen_w);

                let sh_id = self.wb.sheet(self.sheet_idx).identity;
                self.interaction.wheel_soft_stop.sync_sheet(sh_id);
                let vb = (!page_mode).then(|| {
                    let sh = self.wb.sheet(self.sheet_idx);
                    self.caches
                        .cf_inputs
                        .merges
                        .ensure(sh, self.doc_gen, self.workspace.wb_epoch);
                    let merges_max = (!sh.merges.is_empty()).then(|| {
                        (
                            self.caches.cf_inputs.merges.max_row(),
                            self.caches.cf_inputs.merges.max_col(),
                        )
                    });
                    scroll_bounds::cached_sheet_visual_bounds(
                        ctx,
                        self.doc_uid,
                        self.doc_gen,
                        self.workspace.wb_epoch,
                        &self.wb,
                        self.sheet_idx,
                        merges_max,
                    )
                });
                let eff_frozen_w = if is_split { 0.0 } else { frozen_w };
                let eff_frozen_h = if is_split { 0.0 } else { frozen_h };
                let wheel_view_w = (avail.x - pre_head_w).max(1.0);
                let wheel_view_h = (avail.y - hh).max(1.0);
                let apply_main_x = |cur_x: f32, dx: f32, soft: &mut scroll_bounds::WheelSoftStopAxis| -> f32 {
                    if let Some(bounds) = vb {
                        let hb = scroll_bounds::compute_horizontal_scroll_bounds(
                            &cols,
                            bounds,
                            self.sel,
                            self.sel_end,
                            wheel_view_w,
                            eff_frozen_w,
                            cur_x,
                        );
                        scroll_bounds::apply_wheel_soft_boundary(
                            cur_x,
                            dx,
                            hb.content_max_scroll,
                            hb.hard_max_scroll,
                            hb.has_content,
                            now_secs,
                            soft,
                        )
                    } else {
                        (cur_x + dx).max(0.0)
                    }
                };
                let apply_main_y = |cur_y: f32, dy: f32, soft: &mut scroll_bounds::WheelSoftStopAxis| -> f32 {
                    if let Some(bounds) = vb {
                        let v_b = scroll_bounds::compute_vertical_scroll_bounds(
                            &rows,
                            bounds,
                            self.sel,
                            self.sel_end,
                            wheel_view_h,
                            eff_frozen_h,
                            cur_y,
                        );
                        scroll_bounds::apply_wheel_soft_boundary(
                            cur_y,
                            dy,
                            v_b.content_max_scroll,
                            v_b.hard_max_scroll,
                            v_b.has_content,
                            now_secs,
                            soft,
                        )
                    } else {
                        (cur_y + dy).max(0.0)
                    }
                };

                if in_split_top || in_split_left {
                    if in_split_left {
                        self.doc.view.split_scroll.x = (self.doc.view.split_scroll.x + delta.x).max(0.0);
                    } else if delta.x.abs() > 0.01 {
                        self.doc.view.scroll.x = apply_main_x(
                            self.doc.view.scroll.x,
                            delta.x,
                            &mut self.interaction.wheel_soft_stop.x,
                        );
                        self.interaction.scroll_target = None;
                    }
                    if in_split_top {
                        self.doc.view.split_scroll.y = (self.doc.view.split_scroll.y + delta.y).max(0.0);
                    } else if delta.y.abs() > 0.01 {
                        self.doc.view.scroll.y = apply_main_y(
                            self.doc.view.scroll.y,
                            delta.y,
                            &mut self.interaction.wheel_soft_stop.y,
                        );
                        self.interaction.scroll_target = None;
                    }
                } else if self.app.prefs.smooth_scroll && !cfg!(test) && !debug_flags::is_set("SC_DUMP") {
                    let base = self.interaction.scroll_target.unwrap_or(self.doc.view.scroll);
                    let next_x = if delta.x.abs() > 0.01 {
                        apply_main_x(base.x, delta.x, &mut self.interaction.wheel_soft_stop.x)
                    } else {
                        base.x
                    };
                    let next_y = if delta.y.abs() > 0.01 {
                        apply_main_y(base.y, delta.y, &mut self.interaction.wheel_soft_stop.y)
                    } else {
                        base.y
                    };
                    self.interaction.scroll_target = Some(Vec2::new(next_x, next_y));
                } else {
                    self.interaction.scroll_target = None;
                    let next_x = if delta.x.abs() > 0.01 {
                        apply_main_x(
                            self.doc.view.scroll.x,
                            delta.x,
                            &mut self.interaction.wheel_soft_stop.x,
                        )
                    } else {
                        self.doc.view.scroll.x
                    };
                    let next_y = if delta.y.abs() > 0.01 {
                        apply_main_y(
                            self.doc.view.scroll.y,
                            delta.y,
                            &mut self.interaction.wheel_soft_stop.y,
                        )
                    } else {
                        self.doc.view.scroll.y
                    };
                    self.doc.view.scroll = Vec2::new(next_x, next_y);
                }
            }
        }
        let mut pg: Option<std::sync::Arc<PageGeo>> = None;
        self.interaction.paint_scale = 1.0;
        if page_mode {
            let sh = self.wb.sheet(self.sheet_idx);
            let page_bounds_fp = page_geometry_bounds_fingerprint(sh);
            let key = (sh.identity, page_bounds_fp, rows.revision(), cols.revision(), self.doc.view.view_mode, self.doc.view.zoom.to_bits());
            if let Some((_, _, existing)) = self.caches.page_geometry.as_ref()
                .filter(|(k, setup, _)| *k == key && setup == &sh.page) {
                self.interaction.paint_scale = existing.scale;
                pg = Some(existing.clone());
            } else if let Some(computed) = PageGeo::compute(
                sh,
                &cols,
                &rows,
                self.doc.view.view_mode,
                self.doc.view.zoom,
            ) {
                let ps = sh.page.clone();
                let scale = computed.scale;
                let geometry = std::sync::Arc::new(computed);
                self.caches.page_geometry = Some((key, ps, geometry.clone()));
                pg = Some(geometry);
                self.interaction.paint_scale = scale;
            }
        }
        let bottom_offset = self.doc.view.scroll.y.max(if is_split {
            self.doc.view.split_scroll.y
        } else {
            0.0
        });
        let scroll_head_w = structural_ops::effective_header_width(
            self.doc.view.show_headings,
            outline_metrics.row_gutter_w,
            rows.index_at(bottom_offset + (avail.y - hh).max(1.0)) + 1,
        );
        let max_x = (pg
            .as_ref()
            .map_or_else(|| cols.pos(16_384), |g| g.total_w + PAGE_PAD)
            - (avail.x - scroll_head_w).max(1.0))
        .max(0.0);
        let max_y = (pg
            .as_ref()
            .map_or_else(|| rows.pos(1_048_576), |g| g.total_h + PAGE_PAD)
            - (avail.y - hh).max(1.0))
        .max(0.0);
        if advance_smooth_scroll(
            &mut self.doc.view.scroll,
            &mut self.interaction.scroll_target,
            egui::vec2(max_x, max_y),
            ui.input(|i| i.stable_dt),
        ) {
            ctx.request_repaint();
        }
        if is_split {
            self.doc.view.split_scroll.x = self.doc.view.split_scroll.x.clamp(0.0, max_x);
            self.doc.view.split_scroll.y = self.doc.view.split_scroll.y.clamp(0.0, max_y);
        }

        let (off_x, off_y) = (self.doc.view.scroll.x, self.doc.view.scroll.y);
        let split_off_x = if is_split { self.doc.view.split_scroll.x } else { 0.0 };
        let split_off_y = if is_split { self.doc.view.split_scroll.y } else { 0.0 };
        if debug_flags::scroll_dbg() {
            static ONCE3: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            if ONCE3.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % 10 == 0 {
                eprintln!(
                    "[draw] sheet={} freeze={:?} -> fy={fy} fx={fx} scroll=({:.0},{:.0})",
                    self.sheet_idx,
                    self.wb.sheet(self.sheet_idx).freeze,
                    off_x,
                    off_y
                );
            }
        }
        // 行号列宽跟着最多位数的行号走（Excel 在滚到 5 位数行时会变宽），左侧独立留出行分级大纲轨道
        let last_vis_row = rows.index_at(off_y.max(split_off_y) + avail.y - hh) + 1;
        let head_w = structural_ops::effective_header_width(
            self.doc.view.show_headings,
            outline_metrics.row_gutter_w,
            last_vis_row,
        );
        // 右键菜单（选区操作）；点在列标/行号/分级大纲区上时不弹单元格右键菜单
        let secondary_in_head = resp.secondary_clicked()
            && resp
                .interact_pointer_pos()
                .map(|p| p.x < origin.x + head_w || p.y < origin.y + hh)
                .unwrap_or(false);
        let body_x = origin.x + head_w + frozen_w;
        let body_y = origin.y + hh + frozen_h;
        let first_col = if page_mode {
            pg.as_ref().map(|g| g.area_c1).unwrap_or(0)
        } else {
            cols.index_at(frozen_w + off_x).max(if is_split { 0 } else { fx })
        };
        let first_row = if page_mode {
            pg.as_ref().map(|g| g.area_r1).unwrap_or(0)
        } else {
            rows.index_at(frozen_h + off_y).max(if is_split { 0 } else { fy })
        };
        if debug_flags::dbg_grid() {
            static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if n < 3 || n % 120 == 0 {
                eprintln!("[grid] f={n} avail={:?} scroll={:?} fy={fy} fx={fx} hh={hh:.0} body=({:.0},{:.0}) first=({},{}) colw0={:.0} rowh0={:.0}",
                    avail, (off_x, off_y), body_x, body_y, first_col, first_row, cols.size(0), rows.size(0));
            }
        }
        let view = GridViewport::new(
            resp.rect,
            egui::vec2(head_w, hh),
            egui::pos2(body_x, body_y),
            (&cols, &rows),
            (fy, fx),
            egui::vec2(off_x, off_y),
            egui::vec2(split_off_x, split_off_y),
            is_split,
            pg.as_deref(),
            self.doc.view.zoom,
        )
        .with_row_density(self.screen_row_density())
        .with_outline_gutter(egui::vec2(
            outline_metrics.row_gutter_w,
            outline_metrics.col_gutter_h,
        ));
        // UI-24：把活动单元格（含精确屏幕矩形与格式化文本）发布到可访问树（Narrator/UIA）
        self.publish_grid_a11y(ctx, &resp, &view);
        let surface = GridSurface { view: &view, response: &resp, painter: &painter, readonly };
        if self.workspace.detached_canvas && (resp.clicked() || resp.double_clicked())
            && let Some(p) = resp.interact_pointer_pos() && p.x >= origin.x+head_w && p.y >= origin.y+hh
            && view.on_page_content(p) {
            let target=self.merge_anchor_at(view.y.index_at(p.y),view.x.index_at(p.x));
            self.workspace.detached_pick=Some((target,resp.double_clicked()));
        }
        // 冻结区、标题、正文及覆盖层共用同一组可见行列。页面视图滚动后也从当前页开始。
        let first_row = if pg.is_some() { first_row.max(view.y.index_at(body_y)) } else { first_row };
        let first_col = if pg.is_some() { first_col.max(view.x.index_at(body_x)) } else { first_col };
        let body_rows: Vec<_> = rows.visible_indices(first_row..1_048_576)
            .take_while(|&r| view.y.body(r) < resp.rect.bottom()).take(8192).collect();
        let body_cols: Vec<_> = cols.visible_indices(first_col..16_384)
            .take_while(|&c| view.x.body(c) < resp.rect.right()).take(4096).collect();
        let first_split_row = if is_split && fy > 0 { rows.index_at(split_off_y) } else { 0 };
        let first_split_col = if is_split && fx > 0 { cols.index_at(split_off_x) } else { 0 };
        let frozen_rows: Vec<_> = if is_split && fy > 0 {
            rows.visible_indices(first_split_row..1_048_576)
                .take_while(|&r| view.y.frozen(r) < body_y.min(resp.rect.bottom()))
                .take(4096)
                .collect()
        } else {
            rows.visible_indices(0..fy)
                .take_while(|&r| view.y.frozen(r) < resp.rect.bottom())
                .collect()
        };
        let frozen_cols: Vec<_> = if is_split && fx > 0 {
            cols.visible_indices(first_split_col..16_384)
                .take_while(|&c| view.x.frozen(c) < body_x.min(resp.rect.right()))
                .take(2048)
                .collect()
        } else {
            cols.visible_indices(0..fx)
                .take_while(|&c| view.x.frozen(c) < resp.rect.right())
                .collect()
        };
        let vp_rows = body_rows
            .first()
            .copied()
            .zip(body_rows.last().copied())
            .or_else(|| frozen_rows.first().copied().zip(frozen_rows.last().copied()));
        let vp_cols = body_cols
            .first()
            .copied()
            .zip(body_cols.last().copied())
            .or_else(|| frozen_cols.first().copied().zip(frozen_cols.last().copied()));
        if role != GridLayer::Comparison {
            self.doc.calc.last_viewport = vp_rows
                .zip(vp_cols)
                .map(|((r1, r2), (c1, c2))| (self.sheet_idx, r1, r2, c1, c2));
        }
        // 无界面验收：SC_HIT="x,y" 走一遍和鼠标点击一样的命中测试，打印命中的格子
        if let Some(spec) = debug_flags::var("SC_HIT") {
            static ONCE: std::sync::atomic::AtomicBool =
                std::sync::atomic::AtomicBool::new(false);
            let want_freeze = debug_flags::var("SC_FREEZE").and_then(|v| {
                let p: Vec<u32> = v.split(',').filter_map(|x| x.trim().parse().ok()).collect();
                (p.len() == 2 && !(p[0] == 0 && p[1] == 0)).then(|| (p[0], p[1]))
            });
            let ready = self.tasks.open_rx.is_none()
                && self.wb.sheets.iter().any(|s| s.len() > 0)
                && want_freeze.map_or(true, |f| {
                    self.wb.sheet(self.sheet_idx).freeze == Some(f)
                });
            if ready && !ONCE.swap(true, std::sync::atomic::Ordering::Relaxed) {
                for one in spec.split(';') {
                    if let Some((xs, ys)) = one.split_once(',') {
                        if let (Ok(x), Ok(y)) = (xs.trim().parse::<f32>(), ys.trim().parse::<f32>()) {
                            let c = view.x.index_at(x);
                            let r = view.y.index_at(y);
                            let cx = origin.x + head_w + cols.pos(c) - if fx > 0 && x < body_x { 0.0 } else { off_x };
                            let cy = origin.y + hh + rows.pos(r) - if fy > 0 && y < body_y { 0.0 } else { off_y };
                            eprintln!(
                                "[hit] ({x:.0},{y:.0}) -> {} cell_rect=({cx:.0},{cy:.0},{:.0},{:.0}) origin=({:.0},{:.0}) head=({:.0},{:.0}) off=({:.0},{:.0}) freeze=({fx},{fy}) sheet={:?} custom=({},{}) sheet_freeze={:?}",
                                cell_name(r, c),
                                cols.size(c),
                                rows.size(r),
                                origin.x,
                                origin.y,
                                head_w,
                                hh,
                                off_x,
                                off_y,
                                self.wb.sheet(self.sheet_idx).name,
                                cols.len(),
                                rows.len(),
                                self.wb.sheet(self.sheet_idx).freeze
                            );
                        }
                    }
                }
            }
        }
        self.draw_page_paper(&surface);
        let mut dump: Vec<String> = Vec::new();
        let dumping = debug_flags::dump()
            && self.probes.dump_once
            && self.tasks.open_rx.is_none()
            && self.wb.sheets.iter().any(|s| s.len() > 0);
        if dumping {
            dump.push(format!("pane readonly={readonly} rect=({:.0},{:.0},{:.0},{:.0})", resp.rect.min.x, resp.rect.min.y, resp.rect.max.x, resp.rect.max.y));
            dump.push(format!("avail={:?} scroll=({:.0},{:.0}) first=({},{}) sel={:?} dv={} cf={}", avail, off_x, off_y, first_col, first_row, self.sel, self.wb.sheet(self.sheet_idx).dv.len(), self.wb.sheet(self.sheet_idx).cf.blocks.len()));
        }

        // 对齐到一个设备像素，避免 150% 缩放时线条粗细交替。
        let pixel = 1.0 / painter.pixels_per_point();
        let (grid_line, header_line) = if grid_pal.theme == theme::AppTheme::HighContrast {
            (grid_pal.grid_line, grid_pal.card_border)
        } else {
            (grid_pal.grid_bg.lerp_to_gamma(grid_pal.grid_line, 0.82),
             grid_pal.header_bg.lerp_to_gamma(grid_pal.header_text, 0.19))
        };
        let grid_stroke = if self.doc.view.show_gridlines { Stroke::new(pixel, grid_line) } else { Stroke::NONE };
        let lines = GridLines {painter: &painter, pixel};
        let visible = VisibleCells { body_rows: &body_rows, body_cols: &body_cols, frozen_rows: &frozen_rows, frozen_cols: &frozen_cols };
        self.caches.cf_inputs.ensure_single_pane_mode();
        let cur_sh = self.wb.sheet(self.sheet_idx);
        self.caches.cf_inputs.activate_sheet_for_doc(
            cur_sh.identity,
            self.workspace.wb_epoch,
            self.doc_uid,
            self.doc_gen,
            self.wb.coord_epoch(),
            cur_sh.cell_version(),
            self.wb.date_system,
            &mut self.caches.cf_stats,
            &mut self.caches.cf_cache,
            &mut self.caches.cf_stats_gen,
        );
        let grid_sheet = (self.doc_uid, cur_sh.identity);
        let ((sr1, sc1, sr2, sc2), hidden_gaps) = self.draw_grid_headers(ui, ctx, &surface, visible, &outline, &lines, grid_line, header_line, dumping, &mut dump);
        // An outline click may have committed a formula on another sheet.
        // The remaining hit tests and axis geometry still belong to this frame.
        if grid_sheet != (self.doc_uid, self.wb.sheet(self.sheet_idx).identity) {
            ctx.request_repaint();
            return;
        }
        // 条件格式叠加：精确收敛到当前可视行列（含冻结区）并按 (doc_gen, 视口边界) 缓存，
        // 大表统计量通过 `refresh_responsive` 后台异步刷新，单格编辑不再整屏清空条件格式与排版缓存。
        let si = self.sheet_idx;
        let mut cf_cell_only_dirty = false;
        if !self.wb.sheet(si).cf.blocks.is_empty() || self.caches.cf_inputs.has_definitions() {
            let has_wb_names = !self.wb.names.is_empty();
            match self.caches.cf_inputs.refresh_responsive(
                &self.wb,
                si,
                self.wb.date_system,
                (self.doc_gen, self.wb.coord_epoch()),
                self.caches.cf_stats_gen == u64::MAX,
                has_wb_names,
                dumping,
                ctx,
                &mut self.caches.cf_stats,
            ) {
                grid_render_cache::CfRefreshOutcome::Full => {
                    self.caches.cf_cache = None;
                    self.caches.cf_inputs.clear_split_cf_caches();
                }
                grid_render_cache::CfRefreshOutcome::CellOnly => {
                    cf_cell_only_dirty = true;
                    self.caches.cf_inputs.mark_cf_cell_only_dirty();
                }
                grid_render_cache::CfRefreshOutcome::Unchanged => {}
            }
            self.caches.cf_stats_gen = self.caches.cf_inputs.generation;
        }
        if self.caches.cf_inputs.take_slot_cf_cell_only_dirty() {
            cf_cell_only_dirty = true;
        }
        let allow_dup_fallback = self.caches.cf_inputs.allow_dup_fallback(dumping);
        self.caches.cf_inputs
            .merges
            .ensure(self.wb.sheet(si), self.doc_gen, self.workspace.wb_epoch);
        if dumping {
            self.caches.paint_merges.refresh_merges(&self.wb.sheet(si).merges);
        }
        let mut vis_merges: Vec<_> = Vec::new();
        self.caches.cf_inputs.merges.collect_visible(
            &body_rows,
            &frozen_rows,
            &body_cols,
            &frozen_cols,
            &mut vis_merges,
        );
        let mut cf_partial = false;
        let cf_map: std::sync::Arc<std::collections::HashMap<(u32, u32), sheetcore::cf::Overlay>> =
            if self.wb.sheet(si).cf.blocks.is_empty() {
                static EMPTY_CF: std::sync::OnceLock<
                    std::sync::Arc<std::collections::HashMap<(u32, u32), sheetcore::cf::Overlay>>,
                > = std::sync::OnceLock::new();
                EMPTY_CF
                    .get_or_init(|| std::sync::Arc::new(std::collections::HashMap::new()))
                    .clone()
            } else {
                let cf_key = (
                    si, self.caches.cf_inputs.generation, self.wb.sheet(si).identity, first_row, body_rows.last().copied(), first_col, body_cols.last().copied(),
                    fy, fx, (rows.revision(), frozen_rows.last().copied()),
                    (cols.revision(), frozen_cols.last().copied()),
                );
                // 可见的合并格要使用锚点的格式，即使锚点位于隐藏区或视口边缘之外。
                let extra_anchors: Vec<(u32, u32)> = vis_merges
                    .iter()
                    .map(|&(r, c, _, _)| (r, c))
                    .filter(|(r, c)| {
                        (body_rows.binary_search(r).is_err() && frozen_rows.binary_search(r).is_err())
                            || (body_cols.binary_search(c).is_err() && frozen_cols.binary_search(c).is_err())
                    })
                    .collect();
                if cf_cell_only_dirty {
                    let sheet = self.wb.sheet(si);
                    let mut changed_coords: Vec<(u32, u32)> = Vec::new();
                    let (split_changed_overflow, prev_split_changed) =
                        self.caches.cf_inputs.split_cf_changed_state();
                    if split_changed_overflow {
                        self.caches.cf_cache = None;
                    } else {
                        let cells = frozen_rows.iter().chain(&body_rows).flat_map(|&r| {
                            frozen_cols.iter().chain(&body_cols).map(move |&c| (r, c))
                        });
                        for (r, c) in cells {
                            let same = self
                                .caches.cf_inputs
                                .grid
                                .cells
                                .get(&(r, c))
                                .is_some_and(|p| {
                                    grid_render_cache::cell_snapshot_matches(
                                        p.cell_snap.as_ref(),
                                        sheet.get_view(r, c),
                                    )
                                });
                            if !same || prev_split_changed.contains(&(r, c)) {
                                changed_coords.push((r, c));
                            }
                        }
                        // Off-viewport anchors of visible merged ranges may not be present in
                        // `grid.cells`; always re-evaluate them on `cf_cell_only_dirty` so
                        // conditional formatting on partially scrolled merges stays current.
                        for &anchor in &extra_anchors {
                            if !changed_coords.contains(&anchor) {
                                changed_coords.push(anchor);
                            }
                        }
                        self.caches.cf_inputs.record_split_cf_changed(&changed_coords);
                    }
                    if !split_changed_overflow
                        && let Some((key, cached, seen)) = self.caches.cf_cache.as_mut().filter(|(k, _, _)| *k == cf_key)
                    {
                        let _ = key;
                        if !changed_coords.is_empty() {
                            let map_mut = std::sync::Arc::make_mut(cached);
                            let mut row_rules: Option<sheetcore::cf::RowRules<'_>> = None;
                            let mut calc: Option<sheetcore::formula::Calc<'_>> = None;
                            let formulas = &mut self.caches.cf_inputs.cf_rule_formulas;
                            for &(r, c) in &changed_coords {
                                let rules = match &mut row_rules {
                                    Some(rules) if rules.row == r => rules,
                                    slot => slot.insert(self.caches.cf_inputs.index.row(&sheet.cf, r)),
                                };
                                let ov = rules.overlay_at_with_eval_gated_in(
                                    &self.caches.cf_stats,
                                    sheet,
                                    c,
                                    |f, r0, c0| {
                                        formulas.shifted(f, r0, c0).ok().map(|node| {
                                            let calc = calc.get_or_insert_with(|| sheetcore::formula::Calc::new_cached(&self.wb));
                                            match calc.eval_node_at(&node, si, (r, c)) {
                                                sheetcore::formula::FValue::Number(n) => sheetcore::Value::Number(n),
                                                sheetcore::formula::FValue::Text(t) => sheetcore::Value::Text(t.into()),
                                                sheetcore::formula::FValue::Bool(b) => sheetcore::Value::Bool(b),
                                                sheetcore::formula::FValue::Error(e) => sheetcore::Value::Error(e),
                                                sheetcore::formula::FValue::Empty => sheetcore::Value::Empty,
                                                sheetcore::formula::FValue::Array(a) => a.data.first().cloned().map(|v| match v {
                                                    sheetcore::formula::FValue::Number(n) => sheetcore::Value::Number(n),
                                                    sheetcore::formula::FValue::Text(t) => sheetcore::Value::Text(t.into()),
                                                    sheetcore::formula::FValue::Bool(b) => sheetcore::Value::Bool(b),
                                                    sheetcore::formula::FValue::Error(e) => sheetcore::Value::Error(e),
                                                    _ => sheetcore::Value::Empty,
                                                }).unwrap_or(sheetcore::Value::Empty),
                                                _ => sheetcore::Value::Empty,
                                            }
                                        })
                                    },
                                    allow_dup_fallback,
                                    self.wb.date_system,
                                );
                                seen.insert((r, c));
                                if ov.is_empty() {
                                    map_mut.remove(&(r, c));
                                } else {
                                    map_mut.insert((r, c), ov);
                                }
                            }
                            self.caches.cf_inputs.grid.mark_cells_dirty(changed_coords);
                        }
                    } else if !changed_coords.is_empty() {
                        // 同一帧既有单元格改动又发生视口滚动：使网格文本缓存失效，并阻止下方复用旧 CF 覆盖。
                        self.caches.cf_inputs.grid.mark_cells_dirty(changed_coords);
                    }
                }
                if let Some((_, cached, _)) = self.caches.cf_cache.as_ref().filter(|(key, _, _)| *key == cf_key) {
                    cached.clone()
                } else {
                    // Keep exactly one viewport of results, including cells where
                    // no rule applied. Reuse the previous frame's `Arc<HashMap>` and
                    // `HashSet` in place (`Arc::make_mut` + `retain`) so scrolling across
                    // rows/cols avoids per-frame container reallocations and `Overlay` clones
                    // for still-visible cells; if cells changed on the same frame as the
                    // scroll, clear and recompute the viewport cleanly.
                    let raw_prev = self.caches.cf_cache.take();
                    let prev_reusable = !cf_cell_only_dirty
                        && raw_prev.as_ref().is_some_and(|(key, _, _)| {
                            (key.0, key.1, key.2) == (si, self.caches.cf_inputs.generation, self.wb.sheet(si).identity)
                                && key.9.0 == rows.revision()
                                && key.10.0 == cols.revision()
                        });
                    let resuming_partial = prev_reusable
                        && raw_prev.as_ref().is_some_and(|(k, _, _)| k.6 == Some(u32::MAX));
                    let visible_cap = (frozen_rows.len() + body_rows.len())
                        .saturating_mul(frozen_cols.len() + body_cols.len())
                        .saturating_add(extra_anchors.len());
                    let (mut overlays_arc, mut evaluated) = match raw_prev {
                        Some((_, mut prev_arc, mut prev_seen)) if prev_reusable => {
                            let in_sorted = |slice: &[u32], v: u32| -> bool {
                                let Some(&first) = slice.first() else {
                                    return false;
                                };
                                let last = *slice.last().unwrap();
                                if v < first || v > last {
                                    return false;
                                }
                                if (last - first) as usize + 1 == slice.len() {
                                    true
                                } else {
                                    slice.binary_search(&v).is_ok()
                                }
                            };
                            prev_seen.retain(|&(r, c)| {
                                ((in_sorted(&frozen_rows, r) || in_sorted(&body_rows, r))
                                    && (in_sorted(&frozen_cols, c) || in_sorted(&body_cols, c)))
                                    || extra_anchors.contains(&(r, c))
                            });
                            let prev_map = std::sync::Arc::make_mut(&mut prev_arc);
                            prev_map.retain(|k, _| prev_seen.contains(k));
                            (prev_arc, prev_seen)
                        }
                        Some((_, mut old_arc, mut old_seen)) => {
                            let old_map = std::sync::Arc::make_mut(&mut old_arc);
                            old_map.clear();
                            old_seen.clear();
                            const CF_CAP_TRIM: usize = 8_192;
                            if old_map.capacity() > CF_CAP_TRIM {
                                old_map.shrink_to(visible_cap.min(1024));
                            }
                            if old_seen.capacity() > CF_CAP_TRIM {
                                old_seen.shrink_to(visible_cap.max(512));
                            }
                            (old_arc, old_seen)
                        }
                        None => (
                            std::sync::Arc::new(std::collections::HashMap::with_capacity(
                                visible_cap.min(1024),
                            )),
                            std::collections::HashSet::with_capacity(visible_cap),
                        ),
                    };
                    let mut row_rules: Option<sheetcore::cf::RowRules<'_>> = None;
                    let sheet = self.wb.sheet(si);
                    let mut calc: Option<sheetcore::formula::Calc<'_>> = None;
                    let formulas = &mut self.caches.cf_inputs.cf_rule_formulas;
                    let cf_budget_deadline = (!dumping).then(|| {
                        std::time::Instant::now() + std::time::Duration::from_millis(6)
                    });
                    let mut cf_timed_out = false;
                    let mut newly_evaluated = 0u32;
                    let mut prev_ran_formula = false;
                    let cells = frozen_rows.iter().chain(&body_rows).flat_map(|&r| {
                        frozen_cols.iter().chain(&body_cols).map(move |&c| (r, c))
                    });
                    {
                        let overlays = std::sync::Arc::make_mut(&mut overlays_arc);
                        for (r, c) in cells.chain(extra_anchors.iter().copied()) {
                            if evaluated.contains(&(r, c)) { continue; }
                            if cf_timed_out {
                                continue;
                            }
                            if let Some(deadline) = cf_budget_deadline {
                                if newly_evaluated > 0
                                    && (prev_ran_formula || newly_evaluated.is_multiple_of(8))
                                    && std::time::Instant::now() >= deadline
                                {
                                    cf_timed_out = true;
                                    continue;
                                }
                            }
                            evaluated.insert((r, c));
                            newly_evaluated += 1;
                            prev_ran_formula = false;
                            let rules = match &mut row_rules {
                                Some(rules) if rules.row == r => rules,
                                slot => slot.insert(self.caches.cf_inputs.index.row(&sheet.cf, r)),
                            };
                            let ov = rules.overlay_at_with_eval_gated_in(
                                &self.caches.cf_stats,
                                sheet,
                                c,
                                |f, r0, c0| {
                                    prev_ran_formula = true;
                                    formulas.shifted(f, r0, c0).ok().map(|node| {
                                        let calc = calc.get_or_insert_with(|| {
                                            sheetcore::formula::Calc::new_cached(&self.wb)
                                        });
                                        match calc.eval_node_at(&node, si, (r, c)) {
                                            sheetcore::formula::FValue::Number(n) => sheetcore::Value::Number(n),
                                            sheetcore::formula::FValue::Text(t) => sheetcore::Value::Text(t.into()),
                                            sheetcore::formula::FValue::Bool(b) => sheetcore::Value::Bool(b),
                                            sheetcore::formula::FValue::Error(e) => sheetcore::Value::Error(e),
                                            sheetcore::formula::FValue::Empty => sheetcore::Value::Empty,
                                            sheetcore::formula::FValue::Array(a) => a.data.first().cloned().map(|v| match v {
                                                sheetcore::formula::FValue::Number(n) => sheetcore::Value::Number(n),
                                                sheetcore::formula::FValue::Text(t) => sheetcore::Value::Text(t.into()),
                                                sheetcore::formula::FValue::Bool(b) => sheetcore::Value::Bool(b),
                                                sheetcore::formula::FValue::Error(e) => sheetcore::Value::Error(e),
                                                _ => sheetcore::Value::Empty,
                                            }).unwrap_or(sheetcore::Value::Empty),
                                            _ => sheetcore::Value::Empty,
                                        }
                                    })
                                },
                                allow_dup_fallback,
                                self.wb.date_system,
                            );
                            if !ov.is_empty() {
                                overlays.insert((r, c), ov);
                            }
                        }
                    }
                    // When budgeted scroll CF timed out mid-viewport, store a partial cache key
                    // (last body col sentinel = Some(u32::MAX)) so the next frame inherits all
                    // evaluated cells via `previous` and finishes the remaining strip smoothly.
                    // Also bump `content_rev` + invalidate viewport whenever completing a partial
                    // pass so `PreparedCell`s built with `cf_overlay: None` on the timed-out frame
                    // re-validate their `cf_overlay` and never stick as missing-CF replays.
                    if cf_timed_out || resuming_partial {
                        self.caches.cf_inputs.grid.content_rev = self.caches.cf_inputs.grid.content_rev.wrapping_add(1);
                        self.caches.cf_inputs.grid.invalidate_active_viewport();
                    }
                    cf_partial = cf_timed_out;
                    let store_key = if cf_timed_out {
                        ctx.request_repaint();
                        (cf_key.0, cf_key.1, cf_key.2, cf_key.3, cf_key.4, cf_key.5, Some(u32::MAX), cf_key.7, cf_key.8, cf_key.9, cf_key.10)
                    } else {
                        cf_key
                    };
                    self.caches.cf_cache = Some((store_key, overlays_arc.clone(), evaluated));
                    overlays_arc
                }
            };

        if dumping {
            dump.push(format!("cfmap {} 项", cf_map.len()));
        }
        // 合并区内部的网格线要抹掉（Excel 只画合并块外沿）
        for (mr1, mc1, mr2, mc2) in vis_merges.iter() {
            let x = view.x.position(*mc1);
            let y = view.y.position(*mr1);
            let w = view.x.end_position(*mc2) - x;
            let h = view.y.end_position(*mr2) - y;
            if w < 1.0 || h < 1.0 {
                continue;
            }
            if x > origin.x + avail.x || y > origin.y + avail.y {
                continue;
            }
            painter.rect_filled(
                Rect::from_min_size(egui::pos2(x, y), Vec2::new(w, h)),
                0.0,
                grid_pal.grid_bg,
            );
        }
        let has_notes = !self.wb.sheet(self.sheet_idx).notes.is_empty();
        let filter_headers = FilterHeaders::new(self.wb.sheet(self.sheet_idx));
        // 正文区 painter：滚到冻结带下面的半行必须裁掉，否则它的文字会压到冻结行上
        let body_area = Rect::from_min_max(
            egui::pos2(origin.x + head_w + frozen_w, origin.y + hh + frozen_h),
            resp.rect.max,
        );
        let body_clip = body_area.intersect(painter.clip_rect());

        // 计算当前帧字体缩放与二级保留式缓存键
        let (font_zoom, zoom_debouncing) = self.caches.normal_page_breaks.effective_font_zoom(self.doc.view.zoom);
        if zoom_debouncing {
            ctx.request_repaint_after(std::time::Duration::from_millis(95));
        }
        let net_site = self.net.as_ref().map(|n| n.site);
        let fonts_gen = system_fonts::generation();
        let page_breaks_ptr = if page_mode {
            std::sync::Arc::as_ptr(&self.caches.normal_page_breaks.get(self.wb.sheet(si))) as usize
        } else {
            0
        };
        let page_geo_fp = if page_mode {
            Some(match pg.as_ref() {
                Some(g) => (
                    std::sync::Arc::as_ptr(g) as usize,
                    page_breaks_ptr,
                    [
                        g.paper_w.to_bits(),
                        g.paper_h.to_bits(),
                        g.ml.to_bits(),
                        g.mt.to_bits(),
                        g.origin_x.to_bits(),
                        g.origin_y.to_bits(),
                        g.scale.to_bits(),
                    ],
                    g.pages_x,
                    g.pages_y,
                ),
                None => (0, page_breaks_ptr, [0; 7], 0, 0),
            })
        } else {
            None
        };
        let doc_coord_epoch = self.wb.coord_epoch();
        let pivots_fp = self.caches.cf_inputs.pivots_fp_cached(
            &self.wb.pivots,
            si,
            self.doc_gen,
            self.doc_uid ^ doc_coord_epoch.rotate_left(17),
        );
        let cell_epoch = {
            let sh = self.wb.sheet(si);
            grid_render_cache::CellCacheEpoch {
                sheet_id: sh.identity,
                doc_uid: self.doc_uid,
                coord_epoch: doc_coord_epoch,
                doc_gen: self.doc_gen,
                cells: sh.cell_version().clone(),
                style_rev: sh.display_style_revision(),
                styles_len: self.wb.styles.len(),
                cf_gen: self.caches.cf_inputs.generation,
                cols_rev: cols.revision(),
                rows_rev: rows.revision(),
                hidden_cols_rev: sh.hidden_cols.revision(),
                font_zoom_bits: font_zoom.to_bits(),
                layout_zoom_bits: self.doc.view.zoom.to_bits(),
                paint_scale_bits: self.interaction.paint_scale.to_bits(),
                show_formulas: self.doc.view.show_formulas,
                protected: sh.protection.is_some(),
                date_system: self.wb.date_system,
                text_spill: self.app.text_spill,
                fonts_gen,
                font_atlas: grid_render_cache::FontAtlasId::current(ctx),
                tables_fp: grid_render_cache::tables_fingerprint(&sh.tables),
                pivots_fp,
                sparklines_len: sh.sparklines.len(),
                theme: (theme::current_theme() as u8)
                    | ((theme::current_accent() as u8) << 4)
                    | (u8::from(self.app.prefs.paper_canvas_in_dark) << 7),
                tabular_nums: self.app.prefs.tabular_nums,
                filter_fp: filter_headers.fingerprint,
            }
        };
        let vp_key = {
            let sh = self.wb.sheet(si);
            grid_render_cache::ViewportCacheKey {
                cell_epoch: cell_epoch.clone(),
                pixels_per_point_bits: ctx.pixels_per_point().to_bits(),
                scroll_x_bits: off_x.to_bits(),
                scroll_y_bits: off_y.to_bits(),
                is_split,
                split_scroll_x_bits: split_off_x.to_bits(),
                split_scroll_y_bits: split_off_y.to_bits(),
                origin_x_bits: origin.x.to_bits(),
                origin_y_bits: origin.y.to_bits(),
                avail_x_bits: avail.x.to_bits(),
                avail_y_bits: avail.y.to_bits(),
                head_w_bits: head_w.to_bits(),
                hh_bits: hh.to_bits(),
                fx,
                fy,
                page_mode,
                view_mode: self.doc.view.view_mode,
                show_gridlines: self.doc.view.show_gridlines,
                ec_background: self.app.ec.background,
                ec_color: self.app.ec.color,
                error_marks_fp: if self.app.ec.background && !self.caches.error_marks.is_empty() {
                    (self.caches.error_marks.len(), self.caches.error_marks_rev)
                } else {
                    (0, 0)
                },
                locks_fp: (net_site.map(u64::from), 0, 0),
                notes_len: sh.notes.len(),
                filter_fp: filter_headers.fingerprint,
                page_geo_fp,
            }
        };

        let live_preview = (!readonly)
            .then(|| crate::wps_menus::active_live_style_preview(ctx))
            .flatten();
        let has_live_preview = live_preview.is_some();
        let preview_rects: Vec<(u32, u32, u32, u32)> = if has_live_preview {
            self.sel_rects()
        } else {
            Vec::new()
        };
        let preview_table_rect = live_preview
            .as_ref()
            .filter(|lp| lp.table_style_name.is_some())
            .map(|_| retained::compute_preview_table_rect(ctx, self.wb.sheet(si), self.sel_rect(), self.sel));

        let view_r1 = body_rows.first().copied().unwrap_or(first_row);
        let view_r2 = body_rows.last().copied().unwrap_or(first_row);
        let view_cols = (
            body_cols.first().copied().unwrap_or(first_col),
            body_cols.last().copied().unwrap_or(first_col),
            fx,
        );
        self.caches
            .cf_inputs
            .grid
            .record_split_window((view_r1, view_r2, fy), view_cols);

        let viewport_hit = !dumping
            && !has_live_preview
            && self.caches.cf_inputs.grid.viewport.key.as_ref() == Some(&vp_key);

        if viewport_hit {
            // Tier 2 整视口命中（纯鼠标移动悬停、选区拖拽、光标闪烁）：零单元循环、零格式化、零排版直接重放！
            for (clip, shapes) in &self.caches.cf_inputs.grid.viewport.body_batches {
                if !shapes.is_empty() {
                    painter.with_clip_rect(*clip).extend(shapes.iter().cloned());
                }
            }
        } else if dumping {
            let body_painter = painter.with_clip_rect(body_clip);
            for &(mr1, mc1, mr2, mc2) in vis_merges.iter() {
                if (mr1 < first_row || mc1 < first_col || rows.size(mr1) == 0.0 || cols.size(mc1) == 0.0)
                    && mr2 >= first_row
                    && mc2 >= first_col
                {
                    let x = view.x.body(mc1);
                    let y = view.y.body(mr1);
                    let w = view.x.span(mc1, mc2).max(view.x.display_size(mc1));
                    let h = view.y.span(mr1, mr2).max(view.y.display_size(mr1));
                    if w >= 1.0 && h >= 1.0 && x + w > body_x && y + h > body_y {
                        let rect = Rect::from_min_size(egui::pos2(x, y), Vec2::new(w, h));
                        let cell_note = has_notes
                            .then(|| self.wb.sheet(si).notes.get(&sheetcore::model::CellRef::new(mr1, mc1)))
                            .flatten();
                        self.paint_cell(&body_painter, rect, mr1, mc1, cell_note, cf_map.get(&(mr1, mc1)), true, &mut dump);
                        let filter_range = filter_headers.in_merge(mr1, mc1, mr2);
                        if (mc1 < first_col || cols.size(mc1) == 0.0)
                            && !Self::filter_splits_horiz_merge(mc1, mc2, filter_range)
                            && let Some((fr1, fc1, _, fc2)) = filter_range
                            && (mr1..=mr2).contains(&fr1)
                            && (fc1..=fc2).contains(&mc1)
                        {
                            let arrow_rect = if mr1 < fr1 {
                                Rect::from_min_size(egui::pos2(x, view.y.body(fr1)), Vec2::new(w, view.y.display_size(fr1)))
                            } else {
                                rect
                            };
                            Self::draw_filter_funnel_pal(&body_painter, arrow_rect, filter_headers.is_active(fr1, mc1), grid_pal);
                            dump.push(format!("filter-arrow ({},{})", fr1, mc1));
                        }
                    }
                }
            }
            for &r in &body_rows {
                let y = view.y.body(r);
                let rh = view.y.display_size(r);
                if rh < 1.0 || y + rh < origin.y + hh {
                    continue;
                }
                for &c in &body_cols {
                    let x = view.x.body(c);
                    let cw = view.x.display_size(c);
                    if x + cw < origin.x + head_w {
                        continue;
                    }
                    let cell_rect = Rect::from_min_size(egui::pos2(x, y), Vec2::new(cw, rh));
                    let mut rect = cell_rect;
                    let filter_range = filter_headers.at(r, c);
                    let mut split_horiz = false;
                    if let Some((mr1, mc1, mr2, mc2)) = self.caches.cf_inputs.merges.at(r, c) {
                        split_horiz = Self::filter_splits_horiz_merge(mc1, mc2, filter_range);
                        if (r, c) != (mr1, mc1) {
                            if (c == mc1 || split_horiz)
                                && let Some((fr1, fc1, _, fc2)) = filter_range
                                && r == fr1
                                && (fc1..=fc2).contains(&c)
                            {
                                let arrow_rect = if split_horiz {
                                    cell_rect
                                } else {
                                    let mw = view.x.span(mc1, mc2).max(cw);
                                    Rect::from_min_size(egui::pos2(x, y), Vec2::new(mw, rh))
                                };
                                Self::draw_filter_funnel_pal(&body_painter, arrow_rect, filter_headers.is_active(r, c), grid_pal);
                                dump.push(format!("filter-arrow ({},{})", r, c));
                            }
                            continue;
                        }
                        rect.set_width(view.x.span(mc1, mc2).max(cw));
                        rect.set_height(view.y.span(mr1, mr2).max(rh));
                    }
                    let cell_note = has_notes
                        .then(|| self.wb.sheet(si).notes.get(&sheetcore::model::CellRef::new(r, c)))
                        .flatten();
                    self.paint_cell(&body_painter, rect, r, c, cell_note, cf_map.get(&(r, c)), true, &mut dump);
                    if let Some((fr1, fc1, _, fc2)) = filter_range {
                        if r == fr1 && c >= fc1 && c <= fc2 {
                            Self::draw_filter_funnel_pal(&body_painter, if split_horiz { cell_rect } else { rect }, filter_headers.is_active(r, c), grid_pal);
                            dump.push(format!("filter-arrow ({},{})", r, c));
                        }
                    }
                }
            }
            let tbl_border = grid_pal.canvas_ui_palette().accent;
            let tbl_hdr_sep = if retained::is_dark_canvas(grid_pal) { grid_pal.card_border } else { grid_pal.grid_bg };
            for t in &self.wb.sheet(si).tables {
                let (r1, c1, r2, c2) = t.range;
                let tr = Rect::from_min_max(egui::pos2(view.x.body(c1), view.y.body(r1)), egui::pos2(view.x.body(c2 + 1), view.y.body(r2 + 1)));
                if tr.intersects(body_clip) && tr.width() > 0.0 && tr.height() > 0.0 {
                    let has_visible_totals =
                        t.totals_row && (!t.header_row || r2 > r1) && rows.size(r2) >= 1.0;
                    if has_visible_totals {
                        // 汇总行底边已由 TableStyle 动态绘制双下边框，仅描左/上/右外框，避免单像素底边穿插进双线缝隙。
                        let stroke = Stroke::new(1.0_f32, tbl_border);
                        let x_l = tr.left() + 0.5;
                        let x_r = tr.right() - 0.5;
                        let y_t = tr.top() + 0.5;
                        let y_b = (tr.bottom() - 2.0).max(tr.top());
                        body_painter.line_segment([egui::pos2(tr.left(), y_t), egui::pos2(tr.right(), y_t)], stroke);
                        body_painter.line_segment([egui::pos2(x_l, tr.top()), egui::pos2(x_l, y_b)], stroke);
                        body_painter.line_segment([egui::pos2(x_r, tr.top()), egui::pos2(x_r, y_b)], stroke);
                    } else {
                        body_painter.rect_stroke(tr, 0.0, Stroke::new(1.0_f32, tbl_border), egui::StrokeKind::Inside);
                    }
                    if t.header_row {
                        let y = view.y.body(r1 + 1);
                        body_painter.line_segment([egui::pos2(tr.left(), y), egui::pos2(tr.right(), y)], Stroke::new(1.0_f32, tbl_hdr_sep));
                    }
                }
            }
        } else {
            // Tier 1 单元级保留式缓存构建：滚动帧对 95%+ 已在视口内的格子直接复用 `PreparedCell`（`Arc<Galley>`），
            // 并将象限填充与去重后的自定义边框分别合并为单个 `Arc<egui::Mesh>`。
            self.caches.cf_inputs
                .grid
                .ensure_epoch_with_sheet(&cell_epoch, Some(self.wb.sheet(si)));
            self.caches.cf_inputs.grid.viewport.cell_image_candidates.clear();
            self.caches
                .cf_inputs
                .grid
                .prune_window((view_r1, view_r2, fy), view_cols);
            let mut extra_sparks = std::mem::take(&mut self.caches.cf_inputs.grid.viewport.extra_sparks);
            extra_sparks.clear();
            let mut extra_icons = std::mem::take(&mut self.caches.cf_inputs.grid.viewport.extra_icons);
            extra_icons.clear();
            let mut body_rec = grid_render_cache::BatchRecorder {
                primary: None,
                batches: {
                    let mut b = std::mem::take(&mut self.caches.cf_inputs.grid.viewport.body_batches);
                    b.clear();
                    b
                },
                overlays: Vec::new(),
            };
            let mut scratch = std::mem::take(&mut self.caches.cf_inputs.grid.scratch);
            {
                let rc = CellRenderCtx {
                    wb: &self.wb,
                    sheet_idx: si,
                    layout_zoom: self.doc.view.zoom.clamp(0.1, 4.0),
                    font_zoom,
                    paint_scale: self.interaction.paint_scale,
                    show_formulas: self.doc.view.show_formulas,
                    text_spill: self.app.text_spill,
                    tabular_nums: self.app.prefs.tabular_nums,
                    ec_bg: self.app.ec.background,
                    ec_color: Color32::from_rgb(self.app.ec.color[0], self.app.ec.color[1], self.app.ec.color[2]),
                    error_marks: &self.caches.error_marks,
                    net_site,
                    locks: &self.doc.collab.locks,
                    has_notes,
                    has_spanned_links: self.has_spanned_hyperlinks(),
                    cf_map: &cf_map,
                    grid_pal,
                    painter: &painter,
                    live_preview: live_preview.as_ref(),
                    preview_rects: &preview_rects,
                    preview_table_rect,
                };
                let mut fills_mesh = egui::Mesh::default();
                fills_mesh.vertices.reserve(scratch.last_fills_verts.min(16_384));
                fills_mesh.indices.reserve(scratch.last_fills_indices.min(24_576));
                let text_rec = &mut scratch.text_rec;
                let border_builder = &mut scratch.border_builder;

                for &(mr1, mc1, mr2, mc2) in vis_merges.iter() {
                    if (mr1 < first_row || mc1 < first_col || rows.size(mr1) == 0.0 || cols.size(mc1) == 0.0)
                        && mr2 >= first_row
                        && mc2 >= first_col
                    {
                        let x = view.x.body(mc1);
                        let y = view.y.body(mr1);
                        let w = view.x.span(mc1, mc2).max(view.x.display_size(mc1));
                        let h = view.y.span(mr1, mr2).max(view.y.display_size(mr1));
                        if w >= 1.0 && h >= 1.0 && x + w > body_x && y + h > body_y {
                            let rect = Rect::from_min_size(egui::pos2(x, y), Vec2::new(w, h));
                            Self::record_quadrant_cell(
                                &rc,
                                &mut self.caches.cf_inputs,
                                body_clip,
                                body_clip,
                                rect,
                                mr1,
                                mc1,
                                &mut fills_mesh,
                                text_rec,
                                border_builder,
                                &mut extra_sparks,
                                &mut extra_icons,
                            );
                            let filter_range = filter_headers.in_merge(mr1, mc1, mr2);
                            if (mc1 < first_col || cols.size(mc1) == 0.0)
                                && !Self::filter_splits_horiz_merge(mc1, mc2, filter_range)
                                && let Some((fr1, fc1, _, fc2)) = filter_range
                                && (mr1..=mr2).contains(&fr1)
                                && (fc1..=fc2).contains(&mc1)
                            {
                                let arrow_rect = if mr1 < fr1 {
                                    Rect::from_min_size(egui::pos2(x, view.y.body(fr1)), Vec2::new(w, view.y.display_size(fr1)))
                                } else {
                                    rect
                                };
                                Self::record_filter_funnel_pal(text_rec, body_clip, arrow_rect, filter_headers.is_active(fr1, mc1), grid_pal);
                            }
                        }
                    }
                }
                // All rows in the body share column geometry, including page offsets.
                let mut columns = Vec::with_capacity(body_cols.len());
                for &c in &body_cols {
                    let x = view.x.body(c);
                    let cw = view.x.display_size(c);
                    if x + cw < origin.x + head_w {
                        continue;
                    }
                    columns.push((c, x, cw));
                }
                for &r in &body_rows {
                    let y = view.y.body(r);
                    let rh = view.y.display_size(r);
                    if rh < 1.0 || y + rh < origin.y + hh {
                        continue;
                    }
                    for &(c, x, cw) in &columns {
                        let cell_rect = Rect::from_min_size(egui::pos2(x, y), Vec2::new(cw, rh));
                        let mut rect = cell_rect;
                        let filter_range = filter_headers.at(r, c);
                        let mut split_horiz = false;
                        if let Some((mr1, mc1, mr2, mc2)) = self.caches.cf_inputs.merges.at(r, c) {
                            split_horiz = Self::filter_splits_horiz_merge(mc1, mc2, filter_range);
                            if (r, c) != (mr1, mc1) {
                                Self::record_merged_slave_borders(&rc, cell_rect, r, c, (mr1, mc1, mr2, mc2), border_builder);
                                if (c == mc1 || split_horiz)
                                    && let Some((fr1, fc1, _, fc2)) = filter_range
                                    && r == fr1
                                    && (fc1..=fc2).contains(&c)
                                {
                                    let arrow_rect = if split_horiz {
                                        cell_rect
                                    } else {
                                        let mw = view.x.span(mc1, mc2).max(cw);
                                        Rect::from_min_size(egui::pos2(x, y), Vec2::new(mw, rh))
                                    };
                                    Self::record_filter_funnel_pal(
                                        text_rec,
                                        body_clip,
                                        arrow_rect,
                                        filter_headers.is_active(r, c),
                                        grid_pal,
                                    );
                                }
                                continue;
                            }
                            rect.set_width(view.x.span(mc1, mc2).max(cw));
                            rect.set_height(view.y.span(mr1, mr2).max(rh));
                        }
                        Self::record_quadrant_cell(
                            &rc,
                            &mut self.caches.cf_inputs,
                            body_clip,
                            body_clip,
                            rect,
                            r,
                            c,
                            &mut fills_mesh,
                            text_rec,
                            border_builder,
                            &mut extra_sparks,
                            &mut extra_icons,
                        );
                        if let Some((fr1, fc1, _, fc2)) = filter_range {
                            if r == fr1 && c >= fc1 && c <= fc2 {
                                Self::record_filter_funnel_pal(
                                    text_rec,
                                    body_clip,
                                    if split_horiz { cell_rect } else { rect },
                                    filter_headers.is_active(r, c),
                                    grid_pal,
                                );
                            }
                        }
                    }
                }
                let fills_verts = fills_mesh.vertices.len();
                let fills_indices = fills_mesh.indices.len();
                if !fills_mesh.is_empty() {
                    body_rec.push(body_clip, egui::Shape::mesh(fills_mesh));
                }
                text_rec.flush_preserving_capacity(&mut body_rec);
                if let Some(bmesh) = border_builder.finish_and_clear_with_palette(grid_pal) {
                    body_rec.push(body_clip, egui::Shape::Mesh(bmesh));
                }
                scratch.last_fills_verts = fills_verts;
                scratch.last_fills_indices = fills_indices;
                let tbl_border = grid_pal.canvas_ui_palette().accent;
                let tbl_hdr_sep = if retained::is_dark_canvas(grid_pal) { grid_pal.card_border } else { grid_pal.grid_bg };
                for t in &self.wb.sheet(si).tables {
                    let (r1, c1, r2, c2) = t.range;
                    let tr = Rect::from_min_max(egui::pos2(view.x.body(c1), view.y.body(r1)), egui::pos2(view.x.body(c2 + 1), view.y.body(r2 + 1)));
                    if tr.intersects(body_clip) && tr.width() > 0.0 && tr.height() > 0.0 {
                        let has_visible_totals =
                            t.totals_row && (!t.header_row || r2 > r1) && rows.size(r2) >= 1.0;
                        if has_visible_totals {
                            // 汇总行底边已由 TableStyle 动态绘制双下边框，仅描左/上/右外框，避免单像素底边穿插进双线缝隙。
                            let stroke = Stroke::new(1.0_f32, tbl_border);
                            let x_l = tr.left() + 0.5;
                            let x_r = tr.right() - 0.5;
                            let y_t = tr.top() + 0.5;
                            let y_b = (tr.bottom() - 2.0).max(tr.top());
                            body_rec.push(
                                body_clip,
                                egui::Shape::line_segment(
                                    [egui::pos2(tr.left(), y_t), egui::pos2(tr.right(), y_t)],
                                    stroke,
                                ),
                            );
                            body_rec.push(
                                body_clip,
                                egui::Shape::line_segment(
                                    [egui::pos2(x_l, tr.top()), egui::pos2(x_l, y_b)],
                                    stroke,
                                ),
                            );
                            body_rec.push(
                                body_clip,
                                egui::Shape::line_segment(
                                    [egui::pos2(x_r, tr.top()), egui::pos2(x_r, y_b)],
                                    stroke,
                                ),
                            );
                        } else {
                            body_rec.push(
                                body_clip,
                                egui::Shape::rect_stroke(
                                    tr,
                                    0.0,
                                    Stroke::new(1.0_f32, tbl_border),
                                    egui::StrokeKind::Inside,
                                ),
                            );
                        }
                        if t.header_row {
                            let y = view.y.body(r1 + 1);
                            body_rec.push(
                                body_clip,
                                egui::Shape::line_segment(
                                    [egui::pos2(tr.left(), y), egui::pos2(tr.right(), y)],
                                    Stroke::new(1.0_f32, tbl_hdr_sep),
                                ),
                            );
                        }
                    }
                }
            }
            self.caches.cf_inputs.grid.scratch = scratch;
            body_rec.replay_into(&painter);
            if has_live_preview {
                self.caches.cf_inputs.grid.viewport.key = None;
            }
            self.caches.cf_inputs.grid.viewport.body_batches = body_rec.batches;
            self.caches.cf_inputs.grid.viewport.extra_sparks = extra_sparks;
            self.caches.cf_inputs.grid.viewport.extra_icons = extra_icons;
            self.caches.cf_inputs.grid.viewport.frozen_batches.clear();
        }
        let tb_rects = self.draw_grid_textboxes(&surface, dumping, &mut dump);

        let frozen = frozen::FrozenLayer {
            visible, first_body: (first_row, first_col), first_split: (first_split_row, first_split_col),
            merges: &vis_merges, conditional: &cf_map, has_notes, filter_headers: &filter_headers, font_zoom, viewport_hit,
            grid_line, grid_stroke,
            live_preview: live_preview.as_ref(),
            preview_rects: &preview_rects,
            preview_table_rect,
        };
        self.draw_frozen_cells(ui, ctx, &surface, &lines, frozen, dumping, &mut dump);
        let hover_editor_hit_rect = (!readonly
            && self
                .editing
                .as_ref()
                .is_some_and(|ed| ed.spot == EditSpot::Grid))
            .then(|| {
                let (ar, ac) = self
                    .editor
                    .edit_sel
                    .filter(|_| self.is_on_edit_origin())
                    .unwrap_or(self.sel);
                let (mr1, mc1, mr2, mc2) = self
                    .caches
                    .cf_inputs
                    .merges
                    .at(ar, ac)
                    .unwrap_or((ar, ac, ar, ac));
                let ex = view.x.position(mc1);
                let ey = view.y.position(mr1);
                let ew = view.x.end_position(mc2) - ex;
                let eh = view.y.end_position(mr2) - ey;
                self.grid_editor_hit_rect(ctx, &surface, (ex, ey, ew, eh))
            })
            .flatten();
        self.paint_hovered_filter_arrow(
            ui,
            ctx,
            &surface,
            &filter_headers,
            &tb_rects,
            hover_editor_hit_rect,
        );
        if !readonly && !dumping && self.editing.is_none()
            && (self.editor.flash_ghost.is_some() || self.editor.last_flash_fill.is_some()) {
            self.draw_flash_guidance(ctx, &surface, visible, font_zoom);
        }
        // 统一重放正文与冻结区的迷你图和条件格式图标，并落定整视口缓存键（peer_locks 移至顶层覆盖层，不破坏 viewport_hit；
        // 若本帧条件格式分帧预算截断或处于悬停样式实时预览态，则不写入 viewport.key，确保离开预览后立即恢复）
        if !dumping {
            if !viewport_hit && !cf_partial && !has_live_preview {
                self.caches.cf_inputs.grid.viewport.key = Some(vp_key);
            }
            let spark_ppp = painter.pixels_per_point();
            for i in 0..self.caches.cf_inputs.grid.viewport.extra_sparks.len() {
                let (rect, clip, s_idx) = self.caches.cf_inputs.grid.viewport.extra_sparks[i];
                if let Some(sp) = self.wb.sheet(si).sparklines.get(s_idx) {
                    let shapes = self.caches.cf_inputs.sparks.get_or_build_shapes(
                        &self.wb,
                        si,
                        sp,
                        rect,
                        spark_ppp,
                        grid_pal,
                    );
                    if !shapes.is_empty() {
                        painter.with_clip_rect(clip).extend(shapes.iter().cloned());
                    }
                }
            }
            for (rect, clip, mark) in &self.caches.cf_inputs.grid.viewport.extra_icons {
                let p = painter.with_clip_rect(*clip);
                icons::draw_icon(&p, *rect, mark);
            }
        }

        // 主选区半透明主题色高亮：统一画在正文单元格与冻结窗格之上（抠掉活动格/活动合并块），
        // 并按冻结象限分别裁剪，确保冻结行列、带填充底色单元格及跨冻结线滚动选区都有清晰颜色突出显示。
        {
            let (qr1, qc1, qr2, qc2) = self.expand_single_merge_rect(self.sel_rect());
            let (ar1, ac1, ar2, ac2) = self
                .caches
                .cf_inputs
                .merges
                .at(self.sel.0, self.sel.1)
                .unwrap_or((self.sel.0, self.sel.1, self.sel.0, self.sel.1));
            if (qr1, qc1, qr2, qc2) != (ar1, ac1, ar2, ac2) {
                let canvas_pal = grid_pal.canvas_ui_palette();
                let alpha = match canvas_pal.theme {
                    theme::AppTheme::HighContrast => 0.22,
                    theme::AppTheme::Dark => 0.18,
                    _ => 0.13,
                };
                let tint = canvas_pal.accent.gamma_multiply(alpha);
                let root_clip = painter.clip_rect();
                let mut parts: Vec<(u32, u32, u32, u32)> = Vec::with_capacity(4);
                // 抠掉活动块：上 / 下 / 左 / 右四块
                if qr1 < ar1 {
                    parts.push((qr1, qc1, ar1 - 1, qc2));
                }
                if qr2 > ar2 {
                    parts.push((ar2 + 1, qc1, qr2, qc2));
                }
                let mr1 = qr1.max(ar1);
                let mr2 = qr2.min(ar2);
                if mr1 <= mr2 {
                    if qc1 < ac1 {
                        parts.push((mr1, qc1, mr2, ac1 - 1));
                    }
                    if qc2 > ac2 {
                        parts.push((mr1, ac2 + 1, mr2, qc2));
                    }
                }
                for part in parts {
                    if part.0 > part.2 || part.1 > part.3 {
                        continue;
                    }
                    for (qraw, qclip, _) in selection_quads(&view, root_clip, part) {
                        let r = qraw.intersect(qclip.expand(4.0));
                        if r.width() > 0.0 && r.height() > 0.0 {
                            painter.with_clip_rect(qclip).rect_filled(r, 0.0, tint);
                        }
                    }
                }
            }
        }

        // 聚光灯（阅读模式）高亮条：联动单选、连续多行/多列及 Ctrl 非连续多选区，
        // 按冻结/拆分窗格象限与视口精确裁剪，抠除选中单元格本身杜绝双重 alpha 叠暗，
        // 支持行和列 / 仅高亮行 / 仅高亮列模式及自由配色与浓度调节。
        if self.app.prefs.spotlight {
            let grid_area = Rect::from_min_max(
                egui::pos2(origin.x + head_w, origin.y + hh),
                resp.rect.max,
            )
            .intersect(painter.clip_rect());
            if grid_area.width() > 0.0 && grid_area.height() > 0.0 {
                let canvas_pal = grid_pal.canvas_ui_palette();
                let spot_col =
                    crate::spotlight::resolve_spotlight_color(&self.app.prefs, canvas_pal);
                let spot_mode = crate::spotlight::SpotlightMode::from_u8(
                    self.app.prefs.spotlight_mode,
                );
                let primary = self.expand_single_merge_rect(self.sel_rect());
                let active_block = self
                    .caches
                    .cf_inputs
                    .merges
                    .at(self.sel.0, self.sel.1)
                    .unwrap_or((self.sel.0, self.sel.1, self.sel.0, self.sel.1));
                let sel_idx = (!self.doc.view.extra_sel.is_empty()).then(|| self.selection_index());
                let size_scale = self.interaction.paint_scale;

                let mut x_strips = Vec::with_capacity(2);
                if fx > 0 {
                    let lo = grid_area.left();
                    let hi = body_x.min(grid_area.right());
                    if hi > lo + 0.25 {
                        let cells = visible
                            .frozen_cols
                            .iter()
                            .filter_map(|&c| {
                                let x0 = view.x.frozen(c).max(lo);
                                let x1 = (view.x.frozen(c) + cols.size(c)).min(hi);
                                (x1 > x0 + 0.25).then_some(crate::spotlight::VisibleCellSpan {
                                    idx: c,
                                    lo: x0,
                                    hi: x1,
                                })
                            })
                            .collect();
                        x_strips.push(crate::spotlight::AxisStrip {
                            clip_lo: lo,
                            clip_hi: hi,
                            cells,
                        });
                    }
                    let blo = body_x.max(grid_area.left());
                    let bhi = grid_area.right();
                    if bhi > blo + 0.25 {
                        let cells = visible
                            .body_cols
                            .iter()
                            .filter_map(|&c| {
                                let x0 = view.x.body(c).max(blo);
                                let x1 = (view.x.body(c) + cols.size(c) * size_scale).min(bhi);
                                (x1 > x0 + 0.25).then_some(crate::spotlight::VisibleCellSpan {
                                    idx: c,
                                    lo: x0,
                                    hi: x1,
                                })
                            })
                            .collect();
                        x_strips.push(crate::spotlight::AxisStrip {
                            clip_lo: blo,
                            clip_hi: bhi,
                            cells,
                        });
                    }
                } else {
                    let lo = grid_area.left();
                    let hi = grid_area.right();
                    let cells = visible
                        .body_cols
                        .iter()
                        .filter_map(|&c| {
                            let x0 = view.x.body(c).max(lo);
                            let x1 = (view.x.body(c) + cols.size(c) * size_scale).min(hi);
                            (x1 > x0 + 0.25).then_some(crate::spotlight::VisibleCellSpan {
                                idx: c,
                                lo: x0,
                                hi: x1,
                            })
                        })
                        .collect();
                    x_strips.push(crate::spotlight::AxisStrip {
                        clip_lo: lo,
                        clip_hi: hi,
                        cells,
                    });
                }

                let mut y_strips = Vec::with_capacity(2);
                if fy > 0 {
                    let lo = grid_area.top();
                    let hi = body_y.min(grid_area.bottom());
                    if hi > lo + 0.25 {
                        let cells = visible
                            .frozen_rows
                            .iter()
                            .filter_map(|&r| {
                                let y0 = view.y.frozen(r).max(lo);
                                let y1 = (view.y.frozen(r) + rows.size(r)).min(hi);
                                (y1 > y0 + 0.25).then_some(crate::spotlight::VisibleCellSpan {
                                    idx: r,
                                    lo: y0,
                                    hi: y1,
                                })
                            })
                            .collect();
                        y_strips.push(crate::spotlight::AxisStrip {
                            clip_lo: lo,
                            clip_hi: hi,
                            cells,
                        });
                    }
                    let blo = body_y.max(grid_area.top());
                    let bhi = grid_area.bottom();
                    if bhi > blo + 0.25 {
                        let cells = visible
                            .body_rows
                            .iter()
                            .filter_map(|&r| {
                                let y0 = view.y.body(r).max(blo);
                                let y1 = (view.y.body(r) + rows.size(r) * size_scale).min(bhi);
                                (y1 > y0 + 0.25).then_some(crate::spotlight::VisibleCellSpan {
                                    idx: r,
                                    lo: y0,
                                    hi: y1,
                                })
                            })
                            .collect();
                        y_strips.push(crate::spotlight::AxisStrip {
                            clip_lo: blo,
                            clip_hi: bhi,
                            cells,
                        });
                    }
                } else {
                    let lo = grid_area.top();
                    let hi = grid_area.bottom();
                    let cells = visible
                        .body_rows
                        .iter()
                        .filter_map(|&r| {
                            let y0 = view.y.body(r).max(lo);
                            let y1 = (view.y.body(r) + rows.size(r) * size_scale).min(hi);
                            (y1 > y0 + 0.25).then_some(crate::spotlight::VisibleCellSpan {
                                idx: r,
                                lo: y0,
                                hi: y1,
                            })
                        })
                        .collect();
                    y_strips.push(crate::spotlight::AxisStrip {
                        clip_lo: lo,
                        clip_hi: hi,
                        cells,
                    });
                }

                let spot_sel = crate::spotlight::SpotlightSelection {
                    primary,
                    active_block,
                    extra_index: sel_idx.as_deref(),
                };
                let quads = crate::spotlight::compute_spotlight_quads(
                    &x_strips,
                    &y_strips,
                    &spot_sel,
                    spot_mode,
                );
                crate::spotlight::paint_spotlight_quads(&painter, &quads, spot_col);
            }
        }

        let chart_ui_consumed = self.draw_canvas_objects(ctx, &surface, visible, &tb_rects, viewport_hit, dumping, &mut dump);
        if role == GridLayer::Comparison {
            // All controls below belong to the editable sheet, including
            // validation, paste options, selection, context menu and editor.
            self.draw_grid_comments(ctx, &surface, has_notes);
            self.draw_page_gaps(&surface);
            return;
        }

        let dragging_page_break = if (self.doc.view.show_pages && !page_mode) || self.doc.view.view_mode == 2 {
            let sh = self.wb.sheet(self.sheet_idx);
            let (r1, c1, _, _) = sh.page.print_area.or_else(|| sh.used_bounds()).unwrap_or_default();
            let sh_id_for_break = sh.identity;
            let breaks = self.caches.normal_page_breaks.get(sh);
            let clip = Rect::from_min_max(egui::pos2(body_x, body_y), resp.rect.max)
                .intersect(painter.clip_rect());
            let pb_painter = painter.with_clip_rect(clip);
            let pb_dash_col = if grid_pal.theme.is_dark() {
                grid_pal.info_fg.gamma_multiply(0.75)
            } else {
                grid_pal.info_fg.lerp_to_gamma(grid_pal.text_muted, 0.45)
            };
            let gap = if page_mode { PAGE_GAP } else { 0. };
            let mut dragging_page_break = false;
            for horizontal in [false, true] {
                let positions = if horizontal { &breaks.1 } else { &breaks.0 };
                if positions.is_empty() {
                    continue;
                }
                let (clip_lo, clip_hi) = if horizontal {
                    (clip.top(), clip.bottom())
                } else {
                    (clip.left(), clip.right())
                };
                if clip_hi < clip_lo {
                    continue;
                }
                let axis = if horizontal { &view.y } else { &view.x };
                let range = if let Some(g) = pg.as_ref() {
                    let (first_edge, stride) = if horizontal {
                        (body_y + PAGE_PAD + g.paper_h - off_y, g.paper_h + PAGE_GAP)
                    } else {
                        (body_x + PAGE_PAD + g.paper_w - off_x, g.paper_w + PAGE_GAP)
                    };
                    visible_paged_break_range(
                        positions.len(),
                        first_edge,
                        stride,
                        clip_lo,
                        clip_hi,
                        gap,
                        PAGE_BREAK_HIT_PAD,
                    )
                } else {
                    let start = visible_normal_break_start(
                        positions,
                        clip_lo,
                        clip_hi,
                        PAGE_BREAK_HIT_PAD,
                        |line| axis.body(line.index),
                    );
                    start..positions.len()
                };
                let max_edge = clip_hi + PAGE_BREAK_HIT_PAD;
                for i in range {
                    let line = positions[i];
                    let index = line.index;
                    let edge = if let Some(g) = pg.as_ref() {
                        if horizontal {
                            body_y + PAGE_PAD + (i + 1) as f32 * (g.paper_h + PAGE_GAP) - PAGE_GAP - off_y
                        } else {
                            body_x + PAGE_PAD + (i + 1) as f32 * (g.paper_w + PAGE_GAP) - PAGE_GAP - off_x
                        }
                    } else {
                        axis.body(index)
                    };
                    if edge > max_edge {
                        break;
                    }
                    let in_clip = edge >= clip_lo && edge <= clip_hi;
                    let pos = if horizontal { egui::pos2(clip.left(), edge) } else { egui::pos2(edge, clip.top()) };
                    let end = if horizontal { egui::pos2(clip.right(), edge) } else { egui::pos2(edge, clip.bottom()) };
                    if !page_mode && in_clip {
                        pb_painter.extend(egui::Shape::dashed_line(&[pos, end], Stroke::new(1_f32, pb_dash_col), 4., 3.));
                    }
                    if readonly || self.chrome.dialog_modal { continue; }
                    let far = if horizontal { end + Vec2::new(0., gap) } else { end + Vec2::new(gap, 0.) };
                    let hit = Rect::from_two_pos(pos, far).expand(PAGE_BREAK_HIT_PAD).intersect(clip);
                    if hit.width() <= 0.0 || hit.height() <= 0.0 { continue; }
                    // Multiple manual lines may share a pixel while filtered. Moving
                    // an arbitrary one would silently leave another line behind.
                    if line.collapsed {
                        ui.interact(hit, ui.id().with(("overlap", horizontal, index)), Sense::hover()).on_hover_text(crate::i18n::pick(
                            "多个分页符重合，请先显示隐藏的行列再移动",
                            "Show hidden rows or columns before moving overlapping page breaks.",
                        ));
                        continue;
                    }
                    let id = ui.make_persistent_id(("page_break", sh_id_for_break, horizontal, index));
                    let drag = ui.interact(hit, id, Sense::drag());
                    if drag.hovered() || drag.dragged() {
                        ctx.set_cursor_icon(if horizontal { egui::CursorIcon::ResizeVertical } else { egui::CursorIcon::ResizeHorizontal });
                    }
                    if drag.dragged() || drag.drag_started() || drag.drag_stopped() || (drag.hovered() && ctx.input(|i| i.pointer.primary_pressed())) {
                        dragging_page_break = true;
                        self.clear_grid_press();
                        self.interaction.cell_move_armed = None;
                    }
                    if let Some(p) = drag.interact_pointer_pos() {
                        if drag.dragged() {
                            let delta = if horizontal { Vec2::new(0., p.y - edge) } else { Vec2::new(p.x - edge, 0.) };
                            pb_painter.line_segment([pos + delta, end + delta], Stroke::new(2_f32, grid_pal.info_fg));
                        }
                        if drag.drag_stopped() {
                            let target = if horizontal { view.y.index_at(p.y).max(r1.saturating_add(1)) } else { view.x.index_at(p.x).max(c1.saturating_add(1)) };
                            self.move_page_break(horizontal, index, target);
                        }
                    }
                }
            }
            if dragging_page_break {
                self.clear_grid_press();
                self.interaction.cell_move_armed = None;
            }
            if dumping { dump.push(format!("page-breaks x={} y={}", breaks.0.len(), breaks.1.len())); }
            dragging_page_break
        } else {
            false
        };

        self.draw_audit_and_selection_overlays(ui, ctx, &surface, visible);
        if grid_sheet != (self.doc_uid, self.wb.sheet(self.sheet_idx).identity) {
            ctx.request_repaint();
            return;
        }

        // 复制/剪切选区蚂蚁线（按冻结象限拆分裁剪，避免跨冻结线滚动错位或压盖冻结带；聚焦且 20s 内 6Hz 步进，失焦或超时后静止 0Hz 保空闲休眠）
        if !readonly {
            if let Some(clip) = self.clipboard.clip.as_ref().filter(|c| self.clipboard.clip_outline.on_sheet(self.doc_uid, self.wb.sheet(self.sheet_idx).identity, c.sheet == self.sheet_idx)) {
                let root_clip = painter.clip_rect();
                for (cr1, cc1, cr2, cc2) in self.clipboard.clip_outline.visible(clip.rect, &body_rows, &body_cols, &frozen_rows, &frozen_cols) {
                    let focused = ctx.input(|i| i.focused);
                    let phase = if focused {
                        self.clipboard.clip_copied_at
                            .filter(|t| t.elapsed() < std::time::Duration::from_secs(20))
                            .map(|t| ((t.elapsed().as_millis() / 166) % 8) as f32)
                            .unwrap_or(0.0)
                    } else {
                        0.0
                    };
                    let accent = grid_pal.canvas_ui_palette().accent;
                    let ants_bg = grid_pal.grid_bg;
                    for (qraw, grid_vis, [edge_l, edge_r, edge_t, edge_b]) in
                        selection_quads(&view, root_clip, (cr1, cc1, cr2, cc2))
                    {
                        if grid_vis.width() <= 1.0 || grid_vis.height() <= 1.0 {
                            continue;
                        }
                        let (cx0, cy0, cx1, cy1) = (qraw.left(), qraw.top(), qraw.right(), qraw.bottom());
                        let mut ants_mesh = egui::Mesh::default();
                        let vis_pad = grid_vis.expand(12.0);
                        let hx0 = cx0.max(vis_pad.left());
                        let hx1 = cx1.min(vis_pad.right());
                        let vy0 = cy0.max(vis_pad.top());
                        let vy1 = cy1.min(vis_pad.bottom());
                        let draw_h_ants = |mesh: &mut egui::Mesh, y: f32, rev: bool| {
                            if y < vis_pad.top() || y > vis_pad.bottom() || hx1 <= hx0 {
                                return;
                            }
                            mesh.add_colored_rect(
                                Rect::from_min_max(egui::pos2(hx0, y - 1.0), egui::pos2(hx1, y + 1.0)),
                                ants_bg,
                            );
                            let shift = if rev { 8.0 - phase } else { phase };
                            let start_k = ((hx0 - cx0 - shift) / 8.0).floor() as i64;
                            let end_k = ((hx1 - cx0 - shift) / 8.0).ceil() as i64;
                            for k in start_k..=end_k {
                                let s0 = (cx0 + shift + k as f32 * 8.0).max(hx0);
                                let s1 = (cx0 + shift + k as f32 * 8.0 + 4.0).min(hx1);
                                if s1 > s0 {
                                    mesh.add_colored_rect(
                                        Rect::from_min_max(
                                            egui::pos2(s0, y - 1.0),
                                            egui::pos2(s1, y + 1.0),
                                        ),
                                        accent,
                                    );
                                }
                            }
                        };
                        let draw_v_ants = |mesh: &mut egui::Mesh, x: f32, rev: bool| {
                            if x < vis_pad.left() || x > vis_pad.right() || vy1 <= vy0 {
                                return;
                            }
                            mesh.add_colored_rect(
                                Rect::from_min_max(egui::pos2(x - 1.0, vy0), egui::pos2(x + 1.0, vy1)),
                                ants_bg,
                            );
                            let shift = if rev { 8.0 - phase } else { phase };
                            let start_k = ((vy0 - cy0 - shift) / 8.0).floor() as i64;
                            let end_k = ((vy1 - cy0 - shift) / 8.0).ceil() as i64;
                            for k in start_k..=end_k {
                                let s0 = (cy0 + shift + k as f32 * 8.0).max(vy0);
                                let s1 = (cy0 + shift + k as f32 * 8.0 + 4.0).min(vy1);
                                if s1 > s0 {
                                    mesh.add_colored_rect(
                                        Rect::from_min_max(
                                            egui::pos2(x - 1.0, s0),
                                            egui::pos2(x + 1.0, s1),
                                        ),
                                        accent,
                                    );
                                }
                            }
                        };
                        if edge_t {
                            draw_h_ants(&mut ants_mesh, cy0, false);
                        }
                        if edge_b {
                            draw_h_ants(&mut ants_mesh, cy1, true);
                        }
                        if edge_l {
                            draw_v_ants(&mut ants_mesh, cx0, true);
                        }
                        if edge_r {
                            draw_v_ants(&mut ants_mesh, cx1, false);
                        }
                        if !ants_mesh.is_empty() {
                            painter
                                .with_clip_rect(grid_vis)
                                .add(egui::Shape::mesh(ants_mesh));
                        }
                    }
                }
            }
        }

        // 选区边框：Excel 365 是整块外框 #217346 2px（合并区按整块算），填充柄在右下角；
        // 按冻结象限拆分外框与裁剪区，确保冻结行列与跨冻结线滚动选区永不丢框、不穿缝。
        // 格内浮层编辑器激活时由编辑器自身统一绘制锐角边框，避免与选区边框叠加碰撞。
        let (mut er1, mut ec1, mut er2, mut ec2) = self.sel_rect();
        if er1 == er2 && ec1 == ec2 {
            if let Some((mr1, mc1, mr2, mc2)) = self.wb.sheet(self.sheet_idx).merge_at(er1, ec1) {
                (er1, ec1, er2, ec2) = (mr1, mc1, mr2, mc2);
            }
        }
        let sx = view.x.position(ec1);
        let sy = view.y.position(er1);
        let sw = view.x.end_position(ec2) - sx;
        let sh = view.y.end_position(er2) - sy;
        let (editor_active, single_editor_cell) = {
            let (ar, ac) = self
                .editor.edit_sel
                .filter(|_| self.is_on_edit_origin())
                .unwrap_or(self.sel);
            let (mr1, mc1, mr2, mc2) = self
                .caches.cf_inputs
                .merges
                .at(ar, ac)
                .unwrap_or((ar, ac, ar, ac));
            let ex = view.x.position(mc1);
            let ey = view.y.position(mr1);
            let ew = view.x.end_position(mc2) - ex;
            let eh = view.y.end_position(mr2) - ey;
            ((ex, ey, ew, eh), (er1, ec1, er2, ec2) == (mr1, mc1, mr2, mc2))
        };
        let grid_editing =
            !readonly && self.editing.as_ref().is_some_and(|ed| ed.spot == EditSpot::Grid);
        let sel_clip_x = if !is_split && fx > 0 && ec1 >= fx { body_x } else { origin.x + head_w };
        let sel_clip_y = if !is_split && fy > 0 && er1 >= fy { body_y } else { origin.y + hh };
        let sel_clip = Rect::from_min_max(egui::pos2(sel_clip_x, sel_clip_y), resp.rect.max)
            .intersect(painter.clip_rect());
        let sel_quads = selection_quads(&view, painter.clip_rect(), (er1, ec1, er2, ec2));
        if !sel_quads.is_empty() {
            let sel_canvas_pal = grid_pal.canvas_ui_palette();
            if !(grid_editing && self.is_on_edit_origin() && single_editor_cell) {
                for &(qraw, qclip, edges) in &sel_quads {
                    let qp = painter.with_clip_rect(qclip);
                    if edges == [true, true, true, true] {
                        let rounding = selection_frame_rounding(qraw, qclip, edges, is_split);
                        qp.rect_stroke(
                            qraw,
                            rounding,
                            Stroke::new(2.0_f32, sel_canvas_pal.accent),
                            egui::StrokeKind::Inside,
                        );
                    } else {
                        draw_selection_quad_border(&qp, qraw, qclip, edges, sel_canvas_pal.accent);
                    }
                }
                // 若选中格含批注，在 2px 选区框内侧补绘清晰的右上角批注红三角，防止被选区边框吃掉
                if !readonly
                    && has_notes
                    && self
                        .wb
                        .sheet(self.sheet_idx)
                        .notes
                        .contains_key(&sheetcore::model::CellRef::new(er1, ec1))
                {
                    if let Some(&(qraw, qclip, _)) =
                        sel_quads.iter().find(|(_, _, edges)| edges[1] && edges[2])
                    {
                        let (rx, ry) = (qraw.right(), qraw.top());
                        painter.with_clip_rect(qclip).add(egui::Shape::convex_polygon(
                            vec![
                                egui::pos2(rx - 8.0, ry),
                                egui::pos2(rx, ry),
                                egui::pos2(rx, ry + 8.0),
                            ],
                            retained::note_triangle_color(grid_pal),
                            Stroke::NONE,
                        ));
                    }
                }
            }
            if dumping {
                // QA-05.3：选区外框的实测几何，用来核对缩放后是否和格线对齐
                dump.push(format!(
                    "selrect at=({:.2},{:.2},{:.2},{:.2}) zoom={:.2}",
                    sx, sy, sw, sh, self.doc.view.zoom
                ));
            }
        }

        // 圈释无效数据：红椭圆
        if self.doc.analysis.circle_invalid && !self.caches.invalid_cells.is_empty() {
            let cells = frozen_rows.iter().chain(&body_rows).flat_map(|&r| {
                frozen_cols.iter().chain(&body_cols).map(move |&c| (r, c))
            }).filter(|rc| self.caches.invalid_cells.contains(rc));
            for (r, c) in cells {
                let rect = Rect::from_min_size(
                    egui::pos2(view.x.position(c) + 1.0, view.y.position(r) + 1.0),
                    Vec2::new(view.x.display_size(c) - 2.0, view.y.display_size(r) - 2.0),
                );
                let center = rect.center();
                let radius = Vec2::new(rect.width() * 0.52, rect.height() * 0.46);
                let mut pts = Vec::new();
                for i in 0..=24 {
                    let a = i as f32 / 24.0 * std::f32::consts::TAU;
                    pts.push(egui::pos2(
                        center.x + radius.x * a.cos(),
                        center.y + radius.y * a.sin(),
                    ));
                }
                painter.add(egui::Shape::line(
                    pts,
                    Stroke::new(1.5_f32, grid_pal.err_fg),
                ));
            }
        }

        // 填充柄：选区右下角的小方块，拖到底就填充（编辑单元格时按 Excel/WPS 惯例隐藏）。
        // 拖拽一旦开始，跟踪指针与边缘自动滚动脱离原始填充柄的可见判定，避免滚出视口后填充卡死。
        let grid_content_rect = Rect::from_min_max(
            egui::pos2(origin.x + head_w, origin.y + hh),
            egui::pos2(origin.x + avail.x, origin.y + avail.y),
        );
        self.interaction.last_grid_hit = Some(GridHitSnapshot {
            doc_uid: self.doc_uid,
            sheet_idx: self.sheet_idx,
            rect: resp.rect,
            content_rect: grid_content_rect,
            header: egui::vec2(head_w, hh),
            body: egui::pos2(body_x, body_y),
            frozen: (fy, fx),
            scroll: egui::vec2(off_x, off_y),
            split_scroll: egui::vec2(split_off_x, split_off_y),
            split: is_split,
            page: pg.clone(),
            zoom: self.doc.view.zoom,
        });
        let sel_box = Rect::from_min_size(egui::pos2(sx, sy), Vec2::new(sw, sh));
        let handle_clip = {
            let (hx0, hx1) = if !is_split && fx > 0 {
                if ec2 < fx {
                    (origin.x + head_w, body_x.min(resp.rect.max.x))
                } else {
                    (body_x, resp.rect.max.x)
                }
            } else {
                (origin.x + head_w, resp.rect.max.x)
            };
            let (hy0, hy1) = if !is_split && fy > 0 {
                if er2 < fy {
                    (origin.y + hh, body_y.min(resp.rect.max.y))
                } else {
                    (body_y, resp.rect.max.y)
                }
            } else {
                (origin.y + hh, resp.rect.max.y)
            };
            Rect::from_min_max(egui::pos2(hx0, hy0), egui::pos2(hx1, hy1))
                .intersect(painter.clip_rect())
        };
        let handle_painter = painter.with_clip_rect(handle_clip);
        let hit_zones = SelectionHitZones::new(sel_box, if range_pick { Rect::NOTHING } else { sel_clip });
        let handle_corner_visible =
            handle_clip.width() >= 1.0
                && handle_clip.height() >= 1.0
                && handle_clip.expand(3.0).contains(sel_box.right_bottom());
        let mut fill_handle_clicked_pos: Option<egui::Pos2> = None;
        if !readonly && self.editing.is_none() && self.clipboard.format_painter.is_none() {
            let hx = sx + sw;
            let hy = sy + sh;
            if let Some(handle) = hit_zones.fill_handle_visual.filter(|_| handle_corner_visible) {
                let handle_id = ui.make_persistent_id(("fill_handle", self.sheet_idx));
                let mut handle_hot = self.interaction.fill_drag.is_some();
                if let Some(grab) = hit_zones.fill_handle_hit {
                    let handle_under_pivot_overlay = self
                        .pivot_ui
                        .overlay_hit_rects
                        .iter()
                        .any(|r| r.contains(grab.center()));
                    let handle_under_filter_arrow = ui
                        .input(|i| i.pointer.hover_pos().or_else(|| i.pointer.interact_pos()))
                        .is_some_and(|p| {
                            self.hit_filter_arrow_at(
                                ui,
                                ctx,
                                &surface,
                                &filter_headers,
                                &tb_rects,
                                None,
                                p,
                            )
                            .is_some()
                        });
                    let modifier_outer_fringe = ui.input(|i| i.modifiers.shift);
                    let handle_sense = if self.chrome.dialog_modal
                        || self.chrome.palette_open
                        || self.chrome.file_menu_open
                        || handle_under_pivot_overlay
                        || handle_under_filter_arrow
                        || modifier_outer_fringe
                        || self.interaction.grid_press.is_some()
                        || self.interaction.cell_move.is_some()
                        || self.interaction.cell_move_armed.is_some()
                    {
                        egui::Sense::hover()
                    } else {
                        egui::Sense::click_and_drag()
                    };
                    let resp_h = ui.interact(grab, handle_id, handle_sense);
                    let dv_btn_rect = self.dv_arrow_rect(sel_box, sel_clip);
                    let totals_btn_rect = self.table_totals_arrow_rect(sel_box, sel_clip);
                    let handle_blocked = self.chrome.dialog_modal
                        || self.chrome.palette_open
                        || self.chrome.file_menu_open
                        || handle_under_filter_arrow
                        || self.interaction.grid_press.is_some()
                        || self.interaction.cell_move.is_some()
                        || self.interaction.cell_move_armed.is_some()
                        || resp_h.hover_pos().is_some_and(|p| {
                            self.interaction.ctx_rects.iter().any(|r| r.contains(p))
                                || self.pivot_ui.overlay_hit_rects.iter().any(|r| r.contains(p))
                                || dv_btn_rect.is_some_and(|r| r.contains(p))
                                || totals_btn_rect.is_some_and(|r| r.contains(p))
                                || self
                                    .hit_filter_arrow_at(
                                        ui,
                                        ctx,
                                        &surface,
                                        &filter_headers,
                                        &tb_rects,
                                        None,
                                        p,
                                    )
                                    .is_some()
                                || ui_kit::pointer_over_floating_window(ctx, p)
                                || (self.editing.is_some() && pointer_over_formula_help(ctx, p))
                        });
                    if !handle_blocked && !modifier_outer_fringe && (resp_h.hovered() || resp_h.dragged()) {
                        handle_hot = true;
                        ctx.set_cursor_icon(egui::CursorIcon::Crosshair);
                    }
                    if !handle_blocked && resp_h.double_clicked() {
                        // Excel：双击填充柄，按相邻列的数据长度向下填
                        let (sr1, sc1, sr2, sc2) = self.expand_single_merge_rect(self.sel_rect());
                        let last = self.fill_down_limit(sc1, sc2);
                        if last > sr2 {
                            if self.fill_to_checked(last, true)
                                && self.doc.collab.shift_intro.conditional_queue.is_empty()
                            {
                                self.status = format!("已填充到第 {} 行", last + 1);
                            }
                        }
                        let _ = sr1;
                    }
                    if !handle_blocked && !self.interaction.drag_cancelled_until_release && resp_h.drag_started() {
                        let (sr1, sc1, sr2, sc2) = self.expand_single_merge_rect(self.sel_rect());
                        let _ = (sr1, sc1);
                        self.interaction.fill_drag = Some((0, sr2, sc2));
                    } else if !handle_blocked
                        && resp_h.clicked()
                        && !resp_h.double_clicked()
                        && !resp_h.dragged()
                        && ui.input(|i| i.modifiers.command || i.modifiers.ctrl || i.modifiers.shift)
                    {
                        fill_handle_clicked_pos = resp_h.interact_pointer_pos();
                    }
                }
                let hover_t = ui_kit::anim_hover(ctx, handle_id.with("hov"), handle_hot);
                let vis_handle = handle.expand(hover_t * 1.0);
                let halo_pad = pixel.max(1.25);
                let handle_r = 1.5_f32;
                let halo_r = handle_r + halo_pad * 0.5;
                let handle_canvas_pal = grid_pal.canvas_ui_palette();
                let fill_col = ui_kit::lerp_color(handle_canvas_pal.accent, handle_canvas_pal.accent_hover, hover_t);
                handle_painter.rect_filled(vis_handle.expand(halo_pad), halo_r, grid_pal.grid_bg);
                handle_painter.rect_filled(vis_handle, handle_r, fill_col);
            }
            if !readonly && self.interaction.fill_drag.is_some() {
                ctx.set_cursor_icon(egui::CursorIcon::Crosshair);
                let released = ui.input(primary_release);
                let down = released.is_none() && ui.input(|i| i.pointer.primary_down());
                let pointer = released.map(|(p, _)| p).or_else(|| ui.ctx().pointer_interact_pos());
                // A page margin cannot be a target. In particular, it must not
                // map back to the preceding cell and clear a selection's tail.
                if pointer.is_some_and(|p| grid_content_rect.contains(p) && !view.on_page_content(p)) {
                    if !down {
                        self.interaction.fill_drag = None;
                        self.status = crate::i18n::pick("已取消填充", "Fill cancelled").into();
                    }
                } else if (down || released.is_some()) && let Some(p) = pointer {
                    if down {
                        let dt = ui.input(|i| i.stable_dt);
                        let delta = edge_autoscroll(p, grid_content_rect, dt);
                        if delta.length_sq() > 0.01 {
                            self.interaction.scroll_target = None;
                            self.doc.view.scroll.x = (self.doc.view.scroll.x + delta.x).max(0.0);
                            self.doc.view.scroll.y = (self.doc.view.scroll.y + delta.y).max(0.0);
                            ctx.request_repaint();
                        }
                    }
                    let cp = egui::pos2(
                        p.x.clamp(grid_content_rect.left() + 1.0, grid_content_rect.right() - 1.0),
                        p.y.clamp(grid_content_rect.top() + 1.0, grid_content_rect.bottom() - 1.0),
                    );
                    let rr = view.y.index_at(cp.y);
                    let cc = view.x.index_at(cp.x);
                    let vertical = (p.y - hy).abs() >= (p.x - hx).abs();
                    self.interaction.fill_drag = Some((if vertical { 0 } else { 1 }, rr, cc));
                    if down {
                        let (preview, fill_hud) = if vertical && rr > sr2 {
                            let vis_r = headers::cached_axis_visible_count(ctx, view.y.axis, sr1, rr, "sel_hud_vis_r");
                            let vis_c = headers::cached_axis_visible_count(ctx, view.x.axis, sc1, sc2, "sel_hud_vis_c");
                            (
                                Some((Rect::from_min_max(egui::pos2(sx, sy), egui::pos2(sx + sw, view.y.end_position(rr))), false)),
                                Some(headers::SelectionDragHudKind::FillExpand {
                                    vertical: true,
                                    total_rows: rr - sr1 + 1,
                                    total_cols: sc2 - sc1 + 1,
                                    added: rr - sr2,
                                    visible_rows: vis_r,
                                    visible_cols: vis_c,
                                }),
                            )
                        } else if vertical && rr < sr1 {
                            let vis_r = headers::cached_axis_visible_count(ctx, view.y.axis, rr, sr2, "sel_hud_vis_r");
                            let vis_c = headers::cached_axis_visible_count(ctx, view.x.axis, sc1, sc2, "sel_hud_vis_c");
                            (
                                Some((Rect::from_min_max(egui::pos2(sx, view.y.position(rr)), egui::pos2(sx + sw, sy + sh)), false)),
                                Some(headers::SelectionDragHudKind::FillExpand {
                                    vertical: true,
                                    total_rows: sr2 - rr + 1,
                                    total_cols: sc2 - sc1 + 1,
                                    added: sr1 - rr,
                                    visible_rows: vis_r,
                                    visible_cols: vis_c,
                                }),
                            )
                        } else if vertical && rr >= sr1 && rr < sr2 {
                            // 拖回选区内部：高亮待清除尾部行
                            (
                                Some((Rect::from_min_max(egui::pos2(sx, view.y.end_position(rr)), egui::pos2(sx + sw, sy + sh)), true)),
                                Some(headers::SelectionDragHudKind::FillClear {
                                    vertical: true,
                                    cleared: sr2 - rr,
                                    remaining: rr - sr1 + 1,
                                }),
                            )
                        } else if !vertical && cc > sc2 {
                            let vis_r = headers::cached_axis_visible_count(ctx, view.y.axis, sr1, sr2, "sel_hud_vis_r");
                            let vis_c = headers::cached_axis_visible_count(ctx, view.x.axis, sc1, cc, "sel_hud_vis_c");
                            (
                                Some((Rect::from_min_max(egui::pos2(sx, sy), egui::pos2(view.x.end_position(cc), sy + sh)), false)),
                                Some(headers::SelectionDragHudKind::FillExpand {
                                    vertical: false,
                                    total_rows: sr2 - sr1 + 1,
                                    total_cols: cc - sc1 + 1,
                                    added: cc - sc2,
                                    visible_rows: vis_r,
                                    visible_cols: vis_c,
                                }),
                            )
                        } else if !vertical && cc < sc1 {
                            let vis_r = headers::cached_axis_visible_count(ctx, view.y.axis, sr1, sr2, "sel_hud_vis_r");
                            let vis_c = headers::cached_axis_visible_count(ctx, view.x.axis, cc, sc2, "sel_hud_vis_c");
                            (
                                Some((Rect::from_min_max(egui::pos2(view.x.position(cc), sy), egui::pos2(sx + sw, sy + sh)), false)),
                                Some(headers::SelectionDragHudKind::FillExpand {
                                    vertical: false,
                                    total_rows: sr2 - sr1 + 1,
                                    total_cols: sc2 - cc + 1,
                                    added: sc1 - cc,
                                    visible_rows: vis_r,
                                    visible_cols: vis_c,
                                }),
                            )
                        } else if !vertical && cc >= sc1 && cc < sc2 {
                            // 拖回选区内部：高亮待清除尾部列
                            (
                                Some((Rect::from_min_max(egui::pos2(view.x.end_position(cc), sy), egui::pos2(sx + sw, sy + sh)), true)),
                                Some(headers::SelectionDragHudKind::FillClear {
                                    vertical: false,
                                    cleared: sc2 - cc,
                                    remaining: cc - sc1 + 1,
                                }),
                            )
                        } else {
                            (None, None)
                        };
                        if let Some((pv, is_clear)) = preview {
                            let pv_canvas_pal = grid_pal.canvas_ui_palette();
                            if is_clear {
                                let tm = pv_canvas_pal.text_muted;
                                painter.rect_filled(pv, 0.0, Color32::from_rgba_unmultiplied(tm.r(), tm.g(), tm.b(), 64));
                                self.status = "松开鼠标清除选中尾部（按 Esc 取消）".into();
                            } else {
                                self.status = "松开鼠标自动填充（按 Esc 取消）".into();
                            }
                            painter.rect_stroke(
                                pv,
                                0.0,
                                Stroke::new(1.5_f32, if is_clear { pv_canvas_pal.text_muted } else { pv_canvas_pal.accent }),
                                egui::StrokeKind::Inside,
                            );
                        }
                        if let Some(hud_kind) = fill_hud {
                            headers::paint_selection_drag_hud(ctx, p, hud_kind);
                        }
                        if dumping {
                            dump.push(format!("fill drag to ({rr},{cc})"));
                        }
                    }
                }
                if !down && let Some((dir, rr, cc)) = self.interaction.fill_drag.take() {
                    let mods = released.map(|(_, mods)| mods).unwrap_or_else(|| ui.input(|i| i.modifiers));
                    let ctrl_toggle = mods.command || mods.ctrl;
                    if dir == 0 && rr >= sr1 && rr < sr2 {
                        // 拖回选区内部：走统一 CellBatchIntent 清除路径清除 (rr+1..=sr2, sc1..=sc2)，提交成功才收缩选区
                        let before_id = self.undo.top_undo_id();
                        if self.clear_fill_drag_tail_rect((rr + 1, sc1, sr2, sc2)) {
                            self.after_clear_wrap_shrink(before_id);
                            self.interaction.nav_rect = None;
                            self.sel = (sr1, sc1);
                            self.sel_end = (rr, sc2);
                            self.status = format!("已清除第 {}-{} 行内容", rr + 2, sr2 + 1);
                        }
                    } else if dir == 1 && cc >= sc1 && cc < sc2 {
                        // 拖回选区内部：走统一 CellBatchIntent 清除路径清除 (sr1..=sr2, cc+1..=sc2)，提交成功才收缩选区
                        let before_id = self.undo.top_undo_id();
                        if self.clear_fill_drag_tail_rect((sr1, cc + 1, sr2, sc2)) {
                            self.after_clear_wrap_shrink(before_id);
                            self.interaction.nav_rect = None;
                            self.sel = (sr1, sc1);
                            self.sel_end = (sr2, cc);
                            self.status = "已清除尾部列内容".into();
                        }
                    } else if dir == 0 && rr != sr2 && (rr > sr2 || rr < sr1) {
                        let mode = if ctrl_toggle {
                            ctrl_fill_mode_for_selection(&self.wb, self.sheet_idx, sr1, sc1, sr2, sc2)
                        } else {
                            fill_seq::FillMode::Smart
                        };
                        self.smart_fill_to_mode(rr, true, mode, true);
                    } else if dir == 1 && cc != sc2 && (cc > sc2 || cc < sc1) {
                        let mode = if ctrl_toggle {
                            ctrl_fill_mode_for_selection(&self.wb, self.sheet_idx, sr1, sc1, sr2, sc2)
                        } else {
                            fill_seq::FillMode::Smart
                        };
                        self.smart_fill_to_mode(cc, false, mode, true);
                    }
                }
            }
        }
        // 浮动「自动填充选项 ▾」与「粘贴选项 ▾」即时切换器
        let mut paste_badge_rects: [Option<Rect>; 2] = [None, None];
        if self.editor.last_paste.as_ref().is_some_and(|x| !x.is_current(self)) {
            self.dismiss_last_paste();
        }
        let chrome_blocks_badges = self.chrome.dialog_modal
            || self.chrome.file_menu_open
            || self.chrome.palette_open
            || self.interaction.ctx_menu.is_some();
        if !readonly && self.editing.is_none() && !chrome_blocks_badges {
            if let Some(fr) = self.editor.last_fill.as_ref().filter(|x| x.sheet_idx == self.sheet_idx).map(|x| x.fill_rect) {
                let anchor = egui::pos2(view.x.position(fr.3 + 1), view.y.position(fr.2 + 1));
                self.draw_fill_options_badge(ctx, anchor);
            }
            if let Some(result) = self.editor.last_flash_fill.as_ref() {
                let anchor = egui::pos2(view.x.position(result.dst_col + 1), view.y.position(result.last_row + 1));
                self.draw_flash_result(ctx, anchor);
            }
            if let Some(pr) = self.editor.last_paste.as_ref().filter(|x| x.is_current(self)).map(|x| x.rect) {
                let pasted_screen_rect = Rect::from_min_max(
                    egui::pos2(view.x.position(pr.1), view.y.position(pr.0)),
                    egui::pos2(view.x.end_position(pr.3), view.y.end_position(pr.2)),
                );
                if pasted_screen_rect.intersects(grid_content_rect) {
                    let anchor = egui::pos2(view.x.end_position(pr.3), view.y.end_position(pr.2));
                    paste_badge_rects = self.draw_paste_options_badge(ctx, anchor, grid_content_rect);
                } else if let Some(lp) = self.editor.last_paste.as_mut()
                    && lp.popup_open
                {
                    lp.popup_open = false;
                    ui_kit::clear_popup_dismiss_pass(ctx, egui::Id::new("wps_paste_badge_pop").with("pass"));
                }
            }
            if self.app.ec.background && self.caches.error_marks.contains(&self.sel) {
                let anchor = egui::pos2(view.x.position(self.sel.1), view.y.position(self.sel.0));
                self.draw_error_badge(ctx, anchor);
            } else {
                self.chrome.error_badge_open = false;
            }
        } else if let Some(lp) = self.editor.last_paste.as_mut()
            && lp.popup_open
        {
            lp.popup_open = false;
            ui_kit::clear_popup_dismiss_pass(ctx, egui::Id::new("wps_paste_badge_pop").with("pass"));
        }

        self.draw_collaborators(ui, &surface);

        if let Some(mode) = active_brush {
            if ctx.input(|i| i.key_pressed(Key::Escape)) || resp.secondary_clicked() {
                self.clipboard.border_brush = None;
                self.clipboard.border_brush_start = None;
                return;
            }
            let hit = ctx
                .pointer_interact_pos()
                .filter(|&p| {
                    resp.contains_pointer()
                        && !self.chrome.dialog_modal
                        && view.on_page_content(p)
                        && p.x > origin.x + head_w
                        && p.y > origin.y + hh
                        && !self.interaction.ctx_rects.iter().any(|r| r.contains(p))
                })
                .map(|p| {
                    let row = view.y.index_at(p.y).min(1_048_575);
                    let col = view.x.index_at(p.x).min(16_383);
                    let (top, left, bottom, right) = self
                        .wb
                        .sheet(self.sheet_idx)
                        .merge_at(row, col)
                        .unwrap_or((row, col, row, col));
                    let distances = [
                        p.x - view.x.position(left),
                        view.x.end_position(right) - p.x,
                        p.y - view.y.position(top),
                        view.y.end_position(bottom) - p.y,
                    ];
                    let side = distances
                        .iter()
                        .enumerate()
                        .min_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
                        .filter(|(_, d)| d.abs() <= 5.0)
                        .map(|(i, _)| i);
                    BorderHit { row, col, side }
                });
            if hit.is_some() {
                ctx.set_cursor_icon(egui::CursorIcon::Crosshair);
            }
            if ctx.input(|i| i.pointer.primary_pressed()) {
                self.clipboard.border_brush_start = hit;
            }
            if let (Some(start), Some(end)) = (self.clipboard.border_brush_start, hit) {
                let (top, left, bottom, right) = self.expand_merge_closure_rect((
                    start.row.min(end.row),
                    start.col.min(end.col),
                    start.row.max(end.row),
                    start.col.max(end.col),
                ));
                let rect = Rect::from_min_max(
                    egui::pos2(view.x.position(left), view.y.position(top)),
                    egui::pos2(view.x.end_position(right), view.y.end_position(bottom)),
                );
                let preview = Stroke::new(1.5_f32, grid_pal.canvas_ui_palette().accent);
                match start.side.filter(|&s| {
                    mode != BorderBrush::Grid
                        && ((s < 2 && start.col == end.col) || (s >= 2 && start.row == end.row))
                }) {
                    Some(0) => {
                        painter.line_segment([rect.left_top(), rect.left_bottom()], preview);
                    }
                    Some(1) => {
                        painter.line_segment([rect.right_top(), rect.right_bottom()], preview);
                    }
                    Some(2) => {
                        painter.line_segment([rect.left_top(), rect.right_top()], preview);
                    }
                    Some(3) => {
                        painter.line_segment([rect.left_bottom(), rect.right_bottom()], preview);
                    }
                    _ => {
                        painter.rect_stroke(rect, 0.0, preview, egui::StrokeKind::Inside);
                    }
                }
            }
            if ctx.input(|i| i.pointer.primary_released()) {
                if let (Some(start), Some(end)) = (self.clipboard.border_brush_start.take(), hit) {
                    self.paint_border_drag(start, end, mode);
                }
            }
            return;
        }

        // 公式编辑态（格内浮层或顶部编辑栏）本表多引用彩色高亮框（对齐 Excel 多色选区框）
        let editor_hit_rect = self.grid_editor_hit_rect(ctx, &surface, editor_active);
        let mut resizing_reference = false;
        if !readonly && self.editing.as_ref().is_some_and(|ed| ed.buf.starts_with('=')) {
            let si = self.sheet_idx;
            let cur_uid = self.doc_uid;
            let on_origin_doc = self.is_on_edit_origin_doc();
            let local_sheet = on_origin_doc && self.editor.edit_sheet.is_none_or(|origin| origin == si);
            let cur_book_name = (!on_origin_doc).then(|| self.current_doc_book_name());
            let origin_links_for_match: Vec<(usize, String)> = if !on_origin_doc {
                self.editor.edit_doc_uid
                    .and_then(|ouid| {
                        self.workspace.tabs.iter().find_map(|tab| match tab {
                            TabSlot::Parked(doc) if doc.core.doc_uid == ouid => Some(
                                doc.core.wb
                                    .links
                                    .iter()
                                    .map(|l| (l.index, l.file_name()))
                                    .collect(),
                            ),
                            _ => None,
                        })
                    })
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            let sh_name = self.wb.sheet(si).name.clone();
            if let Some(ed) = self.editing.as_mut().filter(|ed| ed.buf.starts_with('=')) {
                let local_refs = {
                    let hit = ed
                        .cached_local_refs
                        .borrow()
                        .as_ref()
                        .filter(|(b, u, s, _)| *u == cur_uid && *s == si && b == &ed.buf)
                        .map(|(_, _, _, r)| r.clone());
                    hit.unwrap_or_else(|| {
                        let mut parsed = Vec::new();
                        if on_origin_doc {
                            for (bs, be, ci) in ref_byte_spans(&ed.buf) {
                                let token = &ed.buf[bs..be];
                                if (local_sheet || token.contains('!'))
                                    && let Some(rc) = parse_local_ref_token(token, &sh_name)
                                {
                                    parsed.push((rc, ci, bs, be));
                                }
                            }
                        } else if let Some(ref cur_book) = cur_book_name {
                            for (rc, bs, be, ci) in
                                foreign_ref_highlights(&ed.buf, &sh_name, |book| {
                                    if book.eq_ignore_ascii_case(cur_book)
                                        || format!("{cur_book}.xlsx").eq_ignore_ascii_case(book)
                                    {
                                        return true;
                                    }
                                    if let Ok(idx) = book.trim().parse::<usize>() {
                                        return origin_links_for_match.iter().any(|(li, fnm)| {
                                            *li == idx && fnm.eq_ignore_ascii_case(cur_book)
                                        });
                                    }
                                    false
                                })
                            {
                                parsed.push((rc, ci, bs, be));
                            }
                        }
                        let arc = std::sync::Arc::new(parsed);
                        *ed.cached_local_refs.borrow_mut() =
                            Some((ed.buf.clone(), cur_uid, si, arc.clone()));
                        arc
                    })
                };
                let ref_clip = Rect::from_min_max(
                    egui::pos2(origin.x + head_w, origin.y + hh),
                    resp.rect.max,
                )
                .intersect(painter.clip_rect());
                let pointer = ctx.input(|i| i.pointer.interact_pos());
                let pointer_on_editor = pointer.is_some_and(|p| {
                    editor_hit_rect.is_some_and(|r| r.contains(p))
                });
                let fill_alpha = match grid_pal.canvas_ui_palette().theme {
                    theme::AppTheme::HighContrast => 32,
                    theme::AppTheme::Dark => 28,
                    _ => 18,
                };
                let halo_col = grid_pal.grid_bg;
                // 按冻结窗格将引用高亮框切分到最多 4 个象限（左上冻结角/上冻结/左冻结/正文），
                // 防止跨冻结线错位或滚动正文引用穿透冻结表头；四角调整手柄自带主题描边光环，在深浅底色上都清晰可辨。
                let split_ref_quads = |rr1: u32, rc1: u32, rr2: u32, rc2: u32| -> Vec<(Rect, Rect, [bool; 4])> {
                    let mut out = Vec::with_capacity(4);
                    let mut y_bands: [(u32, u32, bool, f32, f32); 2] = [(0, 0, false, 0.0, 0.0); 2];
                    let mut ny = 0usize;
                    if fy > 0 && !is_split && rr1 < fy {
                        y_bands[ny] = (rr1, rr2.min(fy - 1), true, origin.y + hh, body_y);
                        ny += 1;
                    }
                    let body_r1 = if fy > 0 && !is_split { rr1.max(fy) } else { rr1 };
                    if body_r1 <= rr2 {
                        let y_lo = if fy > 0 && !is_split { body_y } else { origin.y + hh };
                        y_bands[ny] = (body_r1, rr2, false, y_lo, resp.rect.max.y);
                        ny += 1;
                    }
                    let mut x_bands: [(u32, u32, bool, f32, f32); 2] = [(0, 0, false, 0.0, 0.0); 2];
                    let mut nx = 0usize;
                    if fx > 0 && !is_split && rc1 < fx {
                        x_bands[nx] = (rc1, rc2.min(fx - 1), true, origin.x + head_w, body_x);
                        nx += 1;
                    }
                    let body_c1 = if fx > 0 && !is_split { rc1.max(fx) } else { rc1 };
                    if body_c1 <= rc2 {
                        let x_lo = if fx > 0 && !is_split { body_x } else { origin.x + head_w };
                        x_bands[nx] = (body_c1, rc2, false, x_lo, resp.rect.max.x);
                        nx += 1;
                    }
                    for &(qr1, qr2, y_froz, cy0, cy1) in &y_bands[..ny] {
                        let y0 = if y_froz { view.y.frozen(qr1) } else { view.y.body(qr1) };
                        let y1 = if y_froz {
                            view.y.frozen(qr2) + rows.size(qr2)
                        } else {
                            view.y.body(qr2) + view.y.display_size(qr2)
                        };
                        for &(qc1, qc2, x_froz, cx0, cx1) in &x_bands[..nx] {
                            let x0 = if x_froz { view.x.frozen(qc1) } else { view.x.body(qc1) };
                            let x1 = if x_froz {
                                view.x.frozen(qc2) + cols.size(qc2)
                            } else {
                                view.x.body(qc2) + view.x.display_size(qc2)
                            };
                            let qclip = Rect::from_min_max(egui::pos2(cx0, cy0), egui::pos2(cx1, cy1))
                                .intersect(ref_clip);
                            if qclip.width() <= 0.0 || qclip.height() <= 0.0 {
                                continue;
                            }
                            let qraw = Rect::from_min_max(egui::pos2(x0, y0), egui::pos2(x1, y1));
                            if !qraw.intersects(qclip) {
                                continue;
                            }
                            // outer edges: [left, right, top, bottom]
                            let edges = [qc1 == rc1, qc2 == rc2, qr1 == rr1, qr2 == rr2];
                            out.push((qraw, qclip, edges));
                        }
                    }
                    out
                };
                let mut corner_hit: Option<(std::ops::Range<usize>, (u32, u32))> = None;
                let mut border_hit: Option<(
                    std::ops::Range<usize>,
                    (u32, u32, u32, u32),
                    egui::Vec2,
                    bool,
                    f32,
                )> = None;
                let mut seen = std::collections::HashSet::new();
                for &((rr1, rc1, rr2, rc2), ci, bs, be) in local_refs.iter() {
                    let quads = split_ref_quads(rr1, rc1, rr2, rc2);
                    if quads.is_empty() {
                        continue;
                    }
                    let col = crate::formula_edit::references::ref_color_for_palette(ci, grid_pal);
                    let is_whole_axis = (rr1 == 0 && rr2 == 1_048_575) || (rc1 == 0 && rc2 == 16_383);
                    let caret_in_span =
                        (ed.buf[..bs].chars().count()..=ed.buf[..be].chars().count()).contains(&ed.caret);
                    let draw_body = seen.insert(((rr1, rc1, rr2, rc2), ci));
                    for &(qraw, qclip, edges) in &quads {
                        let qpainter = painter.with_clip_rect(qclip);
                        let qvis = qraw.intersect(qclip.expand(8.0));
                        if draw_body {
                            qpainter.rect_filled(
                                qvis,
                                0.0,
                                Color32::from_rgba_unmultiplied(col.r(), col.g(), col.b(), fill_alpha),
                            );
                            let st = egui::Stroke::new(1.5_f32, col);
                            let inset = qvis.shrink(0.75);
                            if edges == [true, true, true, true] {
                                qpainter.rect_stroke(qvis.shrink(0.5), 0.0, st, egui::StrokeKind::Inside);
                            } else {
                                if edges[0] {
                                    qpainter.line_segment([inset.left_top(), inset.left_bottom()], st);
                                }
                                if edges[1] {
                                    qpainter.line_segment([inset.right_top(), inset.right_bottom()], st);
                                }
                                if edges[2] {
                                    qpainter.line_segment([inset.left_top(), inset.right_top()], st);
                                }
                                if edges[3] {
                                    qpainter.line_segment([inset.left_bottom(), inset.right_bottom()], st);
                                }
                            }
                        }
                        let handles = if is_whole_axis { qraw.intersect(qclip) } else { qraw };
                        let corners = [
                            (edges[0] && edges[2], handles.left_top(), (rr2, rc2)),
                            (edges[0] && edges[3], handles.left_bottom(), (rr1, rc2)),
                            (edges[1] && edges[2], handles.right_top(), (rr2, rc1)),
                            (edges[1] && edges[3], handles.right_bottom(), (rr1, rc1)),
                        ];
                        for (enabled, corner, fixed) in corners {
                            if !enabled || !qclip.contains(corner) {
                                continue;
                            }
                            qpainter.rect_filled(
                                Rect::from_center_size(corner, egui::vec2(7.0, 7.0)),
                                0.5,
                                halo_col,
                            );
                            qpainter.rect_filled(
                                Rect::from_center_size(corner, egui::vec2(5.0, 5.0)),
                                0.0,
                                col,
                            );
                            if !pointer_on_editor
                                && pointer.is_some_and(|p| p.distance(corner) <= 6.0)
                                && (corner_hit.is_none() || caret_in_span)
                            {
                                corner_hit = Some((bs..be, fixed));
                            }
                        }
                        if !pointer_on_editor
                            && let Some(p) = pointer
                            && let Some((dist, nudge)) =
                                hit_ref_quad_border(qraw, qclip, ref_clip, edges, p)
                        {
                            let replace = match &border_hit {
                                None => true,
                                Some((_, _, _, best_caret, best_dist)) => {
                                    (caret_in_span && !*best_caret)
                                        || (caret_in_span == *best_caret && dist <= *best_dist)
                                }
                            };
                            if replace {
                                border_hit = Some((bs..be, (rr1, rc1, rr2, rc2), nudge, caret_in_span, dist));
                            }
                        }
                    }
                }
                if let Some(p) = pointer {
                    enum RefOverlayHit {
                        Resize {
                            span: std::ops::Range<usize>,
                            fixed: (u32, u32),
                        },
                        Move {
                            span: std::ops::Range<usize>,
                            rect: (u32, u32, u32, u32),
                            nudge: egui::Vec2,
                        },
                    }
                    let hit = corner_hit
                        .map(|(span, fixed)| RefOverlayHit::Resize { span, fixed })
                        .or_else(|| {
                            border_hit.map(|(span, rect, nudge, _, _)| RefOverlayHit::Move {
                                span,
                                rect,
                                nudge,
                            })
                        });
                    if ed.reference_resize.is_none()
                        && self.editor.pick_drag == FormulaPickDrag::None
                        && !readonly
                        && let Some(hit) = hit
                        && !pointer_on_editor
                        && !self.chrome.dialog_modal
                        && !self.chrome.palette_open
                        && !self.chrome.file_menu_open
                        && !self.interaction.ctx_rects.iter().any(|rect| rect.contains(p))
                        && !ui_kit::pointer_over_floating_window(ctx, p)
                        && !pointer_over_formula_help(ctx, p)
                        && ctx
                            .layer_id_at(p)
                            .is_none_or(|lid| lid.order <= ui.layer_id().order)
                    {
                        let hover_cursor = match &hit {
                            RefOverlayHit::Resize { .. } => egui::CursorIcon::Crosshair,
                            RefOverlayHit::Move { .. } => egui::CursorIcon::Move,
                        };
                        ctx.set_cursor_icon(hover_cursor);
                        if ctx.input(|i| i.pointer.primary_pressed()) {
                            ed.reference_resize = Some(match hit {
                                RefOverlayHit::Resize { span, fixed } => {
                                    formula_edit::references::ReferenceResize::new(
                                        &ed.buf, span, fixed, p,
                                    )
                                }
                                RefOverlayHit::Move { span, rect, nudge } => {
                                    let eff_p = p + nudge;
                                    let start_cell =
                                        (view.y.index_at(eff_p.y), view.x.index_at(eff_p.x));
                                    formula_edit::references::ReferenceResize::new_move(
                                        &ed.buf, span, rect, start_cell, p, nudge,
                                    )
                                }
                            });
                            ed.text_selection = None;
                            self.editor.pick_anchor = None;
                            self.editor.pick_header_axis = None;
                            self.editor.pick_span = None;
                            self.editor.pick_drag = FormulaPickDrag::None;
                        }
                    }
                    if ed.reference_resize.as_ref().is_some_and(|drag| !drag.still_matches(&ed.buf)) {
                        ed.reference_resize = None;
                    }
                    if let Some(drag) = ed.reference_resize.as_mut() {
                        resizing_reference = true;
                        if drag.should_update(p) {
                            let eff_p = drag.effective_pos(p);
                            let target_cell = (view.y.index_at(eff_p.y), view.x.index_at(eff_p.x));
                            let caret = drag.update(&mut ed.buf, target_cell);
                            ed.caret = caret;
                            ed.caret_override = Some(caret);
                            if ctx.input(|i| i.pointer.primary_down())
                                && let Some((rr1, rc1, rr2, rc2)) = drag.resize_rect(target_cell)
                            {
                                let hud_kind = if rc1 == 0 && rc2 >= sheetcore::sync::MAX_COLS - 1 {
                                    Some(headers::SelectionDragHudKind::WholeRows {
                                        rows: rr2 - rr1 + 1,
                                        visible_rows: headers::cached_axis_visible_count(
                                            ctx, view.y.axis, rr1, rr2, "sel_hud_vis_r",
                                        ),
                                        deselect: false,
                                    })
                                } else if rr1 == 0 && rr2 >= sheetcore::sync::MAX_ROWS - 1 {
                                    Some(headers::SelectionDragHudKind::WholeCols {
                                        cols: rc2 - rc1 + 1,
                                        visible_cols: headers::cached_axis_visible_count(
                                            ctx, view.x.axis, rc1, rc2, "sel_hud_vis_c",
                                        ),
                                        deselect: false,
                                    })
                                } else if rr2 > rr1 || rc2 > rc1 {
                                    Some(headers::SelectionDragHudKind::Cells {
                                        rows: rr2 - rr1 + 1,
                                        cols: rc2 - rc1 + 1,
                                        visible_rows: headers::cached_axis_visible_count(
                                            ctx, view.y.axis, rr1, rr2, "sel_hud_vis_r",
                                        ),
                                        visible_cols: headers::cached_axis_visible_count(
                                            ctx, view.x.axis, rc1, rc2, "sel_hud_vis_c",
                                        ),
                                        deselect: false,
                                    })
                                } else {
                                    None
                                };
                                if let Some(kind) = hud_kind {
                                    headers::paint_selection_drag_hud(ctx, p, kind);
                                }
                            }
                            ctx.request_repaint();
                        }
                        ctx.set_cursor_icon(if drag.is_move() {
                            egui::CursorIcon::Move
                        } else {
                            egui::CursorIcon::Crosshair
                        });
                    }
                }
                if !ctx.input(|i| i.pointer.primary_down()) && ed.reference_resize.take().is_some() {
                    resizing_reference = true;
                    ed.focus_requested = true;
                    ctx.request_repaint();
                }
                if local_refs.is_empty() {
                    if let Some((pr1, pc1, pr2, pc2)) = self.editor.pick_rect {
                        let col = crate::formula_edit::references::ref_color_for_palette(0, grid_pal);
                        let st = egui::Stroke::new(1.5_f32, col);
                        for (qraw, qclip, edges) in split_ref_quads(pr1, pc1, pr2, pc2) {
                            let qpainter = painter.with_clip_rect(qclip);
                            let qvis = qraw.intersect(qclip.expand(8.0));
                            if edges == [true, true, true, true] {
                                qpainter.rect_stroke(qvis.shrink(0.5), 0.0, st, egui::StrokeKind::Inside);
                            } else {
                                let inset = qvis.shrink(0.75);
                                if edges[0] {
                                    qpainter.line_segment([inset.left_top(), inset.left_bottom()], st);
                                }
                                if edges[1] {
                                    qpainter.line_segment([inset.right_top(), inset.right_bottom()], st);
                                }
                                if edges[2] {
                                    qpainter.line_segment([inset.left_top(), inset.right_top()], st);
                                }
                                if edges[3] {
                                    qpainter.line_segment([inset.left_bottom(), inset.right_bottom()], st);
                                }
                            }
                        }
                    }
                }
            }
        }

        let grid_input_enabled = !readonly && !resizing_reference && !dragging_page_break;
        let Some(header_ref_done) = self.handle_reference_and_selection_drag(
            ui,
            ctx,
            &surface,
            grid_input_enabled || (range_pick && self.interaction.grid_press.is_some()),
            grid_content_rect,
            &hit_zones,
            (er1, ec1, er2, ec2),
            &tb_rects,
            editor_hit_rect,
            &filter_headers,
        ) else { return; };
        if !range_pick && self.handle_grid_headers(ui, ctx, &surface, grid_input_enabled, header_ref_done,
            secondary_in_head, (&base_cols, &base_rows), &hidden_gaps, paste_badge_rects) { return; }
        let format_painter_was_active = self.clipboard.format_painter.is_some();
        self.handle_cell_pointer(
            ui,
            ctx,
            &surface,
            grid_input_enabled || range_pick,
            chart_ui_consumed,
            &tb_rects,
            (sx, sy, sw, sh),
            editor_hit_rect,
            &hit_zones,
            (er1, ec1, er2, ec2),
            fill_handle_clicked_pos,
            &filter_headers,
            paste_badge_rects,
        );

        self.draw_validation_list(
            ctx,
            &surface,
            (sx, sy, sw, sh),
            format_painter_was_active,
            dumping,
            &mut dump,
        );

        if self.draw_cell_editor(ui, ctx, &surface, editor_active) {
            let post_editor_hit_rect = self.grid_editor_hit_rect(ctx, &surface, editor_active);
            self.apply_grid_body_cell_cursor(ui, ctx, &surface, grid_content_rect, &tb_rects, post_editor_hit_rect);
            return;
        }
        let post_editor_hit_rect = self.grid_editor_hit_rect(ctx, &surface, editor_active);
        self.apply_grid_body_cell_cursor(ui, ctx, &surface, grid_content_rect, &tb_rects, post_editor_hit_rect);

        self.draw_grid_comments(ctx, &surface, has_notes);

        // 表头右键：插入/删除/自适应（Excel 的列标、行号菜单）
        if !readonly && secondary_in_head {
            if grid_sheet != (self.doc_uid, self.wb.sheet(self.sheet_idx).identity)
                || !self.finish_edit_for_selection_command()
            {
                return;
            }
            if let Some(p) = resp.interact_pointer_pos() {
                let in_col_head = view.in_col_header(p);
                let in_row_head = view.in_row_header(p);
                if in_col_head {
                    let c = view.x.index_at(p.x);
                    let in_whole_col_sel = std::iter::once(self.sel_rect())
                        .chain(self.doc.view.extra_sel.iter().copied())
                        .any(|(r1, c1, r2, c2)| {
                            r1 == 0 && r2 == sheetcore::sync::MAX_ROWS - 1 && c >= c1 && c <= c2
                        });
                    if !in_whole_col_sel && !self.select_axis_header(c, true, false, false) {
                        return;
                    }
                    self.open_grid_context_menu(CtxMenuState {
                        pos: p,
                        frame: ui.ctx().cumulative_pass_nr(),
                        sub: None,
                        kind: CtxKind::Cols,
                        idx: c as usize,
                        key: 0,
                        sub_key: 0,
                    });
                    ui.ctx().request_repaint();
                } else if in_row_head {
                    let r = view.y.index_at(p.y);
                    let in_whole_row_sel = std::iter::once(self.sel_rect())
                        .chain(self.doc.view.extra_sel.iter().copied())
                        .any(|(r1, c1, r2, c2)| {
                            c1 == 0 && c2 == sheetcore::sync::MAX_COLS - 1 && r >= r1 && r <= r2
                        });
                    if !in_whole_row_sel && !self.select_axis_header(r, false, false, false) {
                        return;
                    }
                    self.open_grid_context_menu(CtxMenuState {
                        pos: p,
                        frame: ui.ctx().cumulative_pass_nr(),
                        sub: None,
                        kind: CtxKind::Rows,
                        idx: r as usize,
                        key: 0,
                        sub_key: 0,
                    });
                    ui.ctx().request_repaint();
                }
            }
        }

        self.draw_page_gaps(&surface);
        // 数据验证停止拦截提示：就近显示在当前编辑格下方（贴底时自动翻到上方），提醒用户修改或按 Esc 取消
        if !readonly
            && let Some(err) = self.editing.as_ref().and_then(|ed| ed.dv_error.as_deref())
        {
            let (r, c) = self.sel;
            let clip = painter.clip_rect();
            let w = 280.0_f32.min((clip.width() - 8.0).max(120.0));
            let text = format!("{err}\n修改后按 Enter 重试，或按 Esc 取消");
            let fg = grid_pal.err_fg;
            let galley = painter.layout(text.clone(), FontId::proportional(12.0), fg, w - 16.0);
            let h = galley.size().y + 12.0;
            let x = (view.x.position(c) + 2.0)
                .clamp(clip.left() + 4.0, (clip.right() - w - 4.0).max(clip.left() + 4.0));
            let below_y = view.y.end_position(r) + 4.0;
            let y = if below_y + h <= clip.bottom() - 4.0 {
                below_y
            } else {
                (view.y.position(r) - h - 4.0).max(clip.top() + 4.0)
            };
            let rect = Rect::from_min_size(egui::pos2(x, y), Vec2::new(w, h));
            if clip.intersects(rect) {
                painter.rect_filled(rect, 3.0, grid_pal.err_bg);
                painter.rect_stroke(
                    rect,
                    3.0,
                    Stroke::new(1.0_f32, grid_pal.err_border()),
                    egui::StrokeKind::Inside,
                );
                painter.galley(rect.min + egui::vec2(8.0, 6.0), galley, fg);
                if dumping {
                    dump.push(format!(
                        "dv-error ({},{}) rect=({:.0},{:.0},{:.0},{:.0}) text={:?}",
                        r, c, rect.min.x, rect.min.y, rect.max.x, rect.max.y, err
                    ));
                }
            }
        }

        // 数据验证输入提示：Excel 在选中格下方显示提示框（showInputMessage）；下拉展开时隐藏避免遮挡，并限制在视口内
        if !readonly && self.editing.is_none() && self.interaction.dv_open != Some(self.sel) {
            let tip = {
                let sh = self.wb.sheet(self.sheet_idx);
                self.dv_find_cached(sh, self.sel.0, self.sel.1)
                    .and_then(|d| d.prompt_text())
            };
            if let Some(tip) = tip {
                let (r, c) = self.sel;
                let clip = painter.clip_rect();
                let cell_rect = Rect::from_min_size(egui::pos2(sx, sy), Vec2::new(sw.max(1.0), sh.max(1.0)));
                if clip.intersects(cell_rect) {
                    let w = 230.0f32.min((clip.width() - 8.0).max(80.0));
                    let color = grid_pal.warn_fg;
                    let galley =
                        painter.layout(tip.clone(), FontId::proportional(12.0), color, w - 12.0);
                    let h = galley.size().y + 10.0;
                    let cell_top = view.y.position(r);
                    let cell_bottom = view.y.end_position(r);
                    let mut x = view.x.position(c) + 2.0;
                    let mut y = cell_bottom + 3.0;
                    if y + h > clip.bottom() - 4.0 && cell_top - h - 3.0 >= clip.top() + 4.0 {
                        y = cell_top - h - 3.0;
                    }
                    let max_x = (clip.right() - w - 4.0).max(clip.left() + 4.0);
                    let max_y = (clip.bottom() - h - 4.0).max(clip.top() + 4.0);
                    x = x.clamp(clip.left() + 4.0, max_x);
                    y = y.clamp(clip.top() + 4.0, max_y);
                    let rect = Rect::from_min_size(egui::pos2(x, y), Vec2::new(w, h));
                    if clip.intersects(rect) {
                        painter.rect_filled(rect, 3.0, grid_pal.warn_bg);
                        painter.rect_stroke(
                            rect,
                            3.0,
                            Stroke::new(1.0_f32, grid_pal.warn_border()),
                            egui::StrokeKind::Inside,
                        );
                        painter.galley(rect.min + egui::vec2(6.0, 5.0), galley, color);
                        if dumping {
                            dump.push(format!(
                                "dv-prompt ({},{}) rect=({:.0},{:.0},{:.0},{:.0}) text={:?}",
                                r, c, rect.min.x, rect.min.y, rect.max.x, rect.max.y, tip
                            ));
                        }
                    }
                }
            }
        }

        if self.app.prefs.grid_watermark {
            watermark_overlay::paint_grid_watermark(
                &painter,
                grid_content_rect,
                &self.wb.sheet(self.sheet_idx).page.watermark,
                grid_pal.is_dark_canvas(),
                self.doc.view.zoom,
            );
        }

        self.draw_image_drop_hover_overlay(ctx, &view, grid_content_rect, &painter, role);

        if dumping && !dump.is_empty() {
            self.probes.dump_accum.push_str(&dump.join("\n"));
            self.probes.dump_accum.push('\n');
        }
    }

    /// 用上一帧网格视口快照把窗口逻辑坐标映射到命中单元格（合并单元格归位到左上锚点）。
    pub(crate) fn grid_cell_at_pos(&self, pos: egui::Pos2) -> Option<(u32, u32)> {
        let snap = self.interaction.last_grid_hit.iter().chain(&self.interaction.split_grid_hits).find(|snap| {
            snap.doc_uid == self.doc_uid
                && snap.sheet_idx == self.sheet_idx
                && snap.content_rect.contains(pos)
        })?;
        let (cols, rows) = self.view_axes();
        let view = GridViewport::new(
            snap.rect,
            snap.header,
            snap.body,
            (&cols, &rows),
            snap.frozen,
            snap.scroll,
            snap.split_scroll,
            snap.split,
            snap.page.as_deref(),
            snap.zoom,
        )
        .with_row_density(self.screen_row_density());
        if !view.on_page_content(pos) {
            return None;
        }
        let r = view.y.index_at(pos.y).min(1_048_575);
        let c = view.x.index_at(pos.x).min(16_383);
        Some(self.merge_anchor_at(r, c))
    }

    /// Whether `pos` is over the workbook shown beside this one for comparison.
    pub(crate) fn over_comparison_pane(&self, pos: egui::Pos2) -> bool {
        let compare = &self.doc.compare;
        compare.compare.is_some()
            && !compare.compare_window
            && compare.interaction.as_deref().is_some_and(|pane| {
                Rect::from_min_size(pane.last_pane, pane.last_view).contains(pos)
            })
    }

    fn hovered_image_count(ctx: &egui::Context) -> usize {
        ctx.input(|i| {
            i.raw
                .hovered_files
                .iter()
                .filter(|f| {
                    f.path
                        .as_deref()
                        .is_some_and(crate::canvas_objects::is_supported_image_path)
                        || f.mime.starts_with("image/")
                })
                .count()
        })
    }

    /// Dragged pictures over the comparison pane: say that it takes none.
    fn draw_read_only_drop_hint(&self, ui: &egui::Ui, ctx: &egui::Context) {
        if self.chrome.dialog_modal || self.workspace.show_start || self.app.backstage
            || Self::hovered_image_count(ctx) == 0
            || !self.drop_pointer_pos(ctx).is_some_and(|pos| self.over_comparison_pane(pos))
        {
            return;
        }
        paint_drop_banner(
            ui.painter(),
            ui.max_rect(),
            crate::i18n::pick("比较窗格只读，不能放入图片", "The comparison pane is read-only"),
            crate::i18n::pick("请拖到左侧表格", "Drop on the left sheet instead"),
            theme::palette().warn_fg,
        );
    }

    /// 拖入图片悬停在表格上方时的实时落点高亮与操作提示条（纯扩展名判定，零磁盘/网络盘 I/O）。
    fn draw_image_drop_hover_overlay(
        &self,
        ctx: &egui::Context,
        view: &GridViewport<'_>,
        grid_content_rect: Rect,
        painter: &egui::Painter,
        role: GridLayer,
    ) {
        if self.chrome.dialog_modal || self.dialogs.picking_dialog_range()
            || self.workspace.show_start || self.app.backstage
        {
            return;
        }
        let hovered_img_count = Self::hovered_image_count(ctx);
        if hovered_img_count == 0 {
            return;
        }
        let drop_pos = self.drop_pointer_pos(ctx);
        // 若用户同时拖着文件夹且指针落在 AI 侧边栏内，由 AI 面板自行绘制挂载提示，不重叠提示条
        if self.ai.open
            && self
                .ai
                .ai_panel_rect
                .is_some_and(|r| drop_pos.is_some_and(|p| r.contains(p)))
        {
            return;
        }

        if drop_pos.is_some_and(|p| grid_content_rect.contains(p) && !view.on_page_content(p)) {
            return;
        }
        // Another pane shows where the pictures go, or that it takes none.
        if !drop_pos.is_some_and(|p| grid_content_rect.contains(p))
            && (role != GridLayer::Active
                || drop_pos.is_some_and(|p| {
                    self.over_comparison_pane(p) || self.grid_cell_at_pos(p).is_some()
                }))
        {
            return;
        }
        let target = drop_pos
            .filter(|p| grid_content_rect.contains(*p))
            .map(|p| {
                let r = view.y.index_at(p.y).min(1_048_575);
                let c = view.x.index_at(p.x).min(16_383);
                self.merge_anchor_at(r, c)
            })
            .unwrap_or(self.sel);
        let (mr1, mc1, mr2, mc2) = self
            .merge_rect_at(target.0, target.1)
            .unwrap_or((target.0, target.1, target.0, target.1));
        let pal = theme::palette();
        let clip_painter = painter.with_clip_rect(grid_content_rect);

        let cell_rect = Rect::from_min_max(
            egui::pos2(view.x.position(mc1), view.y.position(mr1)),
            egui::pos2(view.x.end_position(mc2), view.y.end_position(mr2)),
        );
        if cell_rect.intersects(grid_content_rect) {
            clip_painter.rect_filled(cell_rect, 2.0_f32, pal.accent_tint.gamma_multiply(0.55));
            clip_painter.rect_stroke(
                cell_rect,
                2.0_f32,
                Stroke::new(2.0_f32, pal.accent),
                egui::StrokeKind::Inside,
            );
        }

        let shift_embed = self.drop_shift_held(ctx);
        let cell_label = cell_name(mr1, mc1);
        let title = match (shift_embed, hovered_img_count) {
            (true, 1) => format!("松手将图片嵌入单元格 {cell_label}"),
            (true, n) => format!("松手将 {n} 张图片嵌入 {cell_label} 起"),
            (false, 1) => format!("松手插入图片到 {cell_label}"),
            (false, n) => format!("松手插入 {n} 张图片到 {cell_label} 起"),
        };
        let subtitle = if shift_embed {
            "松开 Shift 改为浮动图片"
        } else {
            "按住 Shift 嵌入单元格（随行排序筛选）"
        };

        paint_drop_banner(painter, grid_content_rect, &title, subtitle, pal.accent);
    }

    fn pointer_over_canvas_object(
        &self,
        view: &GridViewport<'_>,
        tb_rects: &[(usize, Rect)],
        p: egui::Pos2,
    ) -> bool {
        if self.interaction.tb_insert {
            return true;
        }
        let sh = self.wb.sheet(self.sheet_idx);
        if let Some(ti) = self.interaction.selected_shape()
            && let Some((_, tr)) = tb_rects.iter().find(|(k, _)| *k == ti)
            && let Some(tb) = sh.textboxes.get(ti)
            && crate::shape_geometry::hit_test_handles(*tr, tb, p).is_some()
        {
            return true;
        }
        if tb_rects.iter().any(|(i, r)| {
            sh.textboxes
                .get(*i)
                .is_some_and(|tb| crate::shape_geometry::hit_test_shape_body(*r, tb, p))
        }) {
            return true;
        }
        if view.top_object(sh, p).is_some() {
            return true;
        }
        if let Some(ci) = self.interaction.selected_chart()
            && let Some(ch) = sh.charts.get(ci)
            && chart_handle_at(view.chart_rect(ch), p).is_some()
        {
            return true;
        }
        if let Some(pi) = self.interaction.selected_picture()
            && let Some(pic) = sh.pictures.get(pi)
            && chart_handle_at(view.picture_box(pic), p).is_some()
        {
            return true;
        }
        false
    }

    /// 单元格正文区基线光标：悬停在普通单元格（或正在拖选单元格）时呈现 Excel 白色空心粗十字。
    /// 仅当本帧尚未设置其它专用光标（边框四向移动、填充柄细十字、表头缩放、锁定禁止、文本框/图表手柄、编辑态 I-beam 等）时生效。
    fn apply_grid_body_cell_cursor(
        &self,
        ui: &egui::Ui,
        ctx: &egui::Context,
        surface: &GridSurface<'_, '_>,
        grid_content_rect: Rect,
        tb_rects: &[(usize, Rect)],
        editor_hit_rect: Option<Rect>,
    ) {
        if ctx.output(|o| o.cursor_icon) != egui::CursorIcon::Default {
            return;
        }
        if self.chrome.dialog_modal
            || self.chrome.palette_open
            || self.chrome.file_menu_open
            || self.app.backstage
            || self.workspace.show_start
            || (self.tasks.busy && self.tasks.open_rx.is_some())
            || self.interaction.chart_drag.is_some()
            || self.interaction.pic_drag.is_some()
            || self.interaction.tb_drag.is_some()
            || self.interaction.col_drag.is_some()
            || self.interaction.row_drag.is_some()
            || self.interaction.header_move.is_some()
            || self.interaction.cell_move.is_some()
            || self.interaction.cell_move_armed.is_some()
            || self.interaction.fill_drag.is_some()
        {
            return;
        }
        let body_cursor = if self.clipboard.format_painter.is_some() {
            egui::CursorIcon::Crosshair
        } else {
            egui::CursorIcon::Cell
        };
        // 正在网格正文拖选时（即使指针暂移出网格触发边缘自动滚动）保持单元格十字光标
        if self.interaction.grid_press.is_some()
            && !self.interaction.drag_cancelled_until_release
            && ui.input(|i| i.pointer.primary_down())
        {
            ctx.set_cursor_icon(body_cursor);
            return;
        }
        if !surface.response.hovered() {
            return;
        }
        let Some(p) = surface.response.hover_pos() else {
            return;
        };
        if !grid_content_rect.contains(p) {
            return;
        }
        let over_overlay = self.interaction.ctx_rects.iter().any(|r| r.contains(p))
            || self.pivot_ui.overlay_hit_rects.iter().any(|r| r.contains(p))
            || ui_kit::pointer_over_floating_window(ctx, p)
            || (self.editing.is_some() && pointer_over_formula_help(ctx, p))
            || ctx
                .layer_id_at(p)
                .is_some_and(|lid| lid.order > ui.layer_id().order);
        if over_overlay || self.pointer_over_canvas_object(surface.view, tb_rects, p) {
            return;
        }
        if editor_hit_rect.is_some_and(|r| r.contains(p)) {
            return;
        }
        // 悬停在超链接单元格上时（无需按 Ctrl，且非 Shift 扩选态）立即显示手型指针与目标悬浮提示
        let shift_held = ui.input(|i| i.modifiers.shift);
        if self.clipboard.format_painter.is_none()
            && !surface.readonly
            && self.editing.is_none()
            && surface.view.on_page_content(p)
            && !shift_held
        {
            let r = surface.view.y.index_at(p.y);
            let c = surface.view.x.index_at(p.x);
            let anchor = self
                .caches.cf_inputs
                .merges
                .at(r, c)
                .map(|(mr1, mc1, _, _)| (mr1, mc1))
                .unwrap_or((r, c));
            if let Some(link) = self.hyperlink_at_cell(anchor) {
                ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                if !ui.input(|i| i.pointer.any_down()) {
                    paint_hyperlink_hover_tooltip(ctx, p, &link);
                }
                return;
            }
        }
        ctx.set_cursor_icon(body_cursor);
    }
}

fn truncate_tooltip_chars(s: &str, max_chars: usize) -> std::borrow::Cow<'_, str> {
    if s.chars().count() <= max_chars {
        std::borrow::Cow::Borrowed(s)
    } else {
        let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        std::borrow::Cow::Owned(out)
    }
}

fn paint_hyperlink_hover_tooltip(
    ctx: &egui::Context,
    pointer: egui::Pos2,
    link: &sheetcore::hyperlinks::Hyperlink,
) {
    let addr = crate::small_dialogs::cell_sheet::hyperlink_display_address(link);
    let tip = link.tooltip.trim();
    if addr.is_empty() && tip.is_empty() {
        return;
    }
    let en = crate::i18n::is_en();
    let hint = if en {
        "Click to follow · Click and hold or drag to select"
    } else {
        "单击打开链接 · 按住或拖动可选中单元格"
    };
    let screen = ctx.screen_rect().shrink(8.0);
    let est_w = 340.0_f32;
    let est_h = if !tip.is_empty() && !addr.is_empty() { 64.0 } else { 46.0 };
    let mut pos = pointer + Vec2::new(12.0, 18.0);
    if pos.x + est_w > screen.right() {
        pos.x = (screen.right() - est_w).max(screen.left());
    }
    if pos.y + est_h > screen.bottom() {
        pos.y = (pointer.y - est_h - 8.0).max(screen.top());
    }
    egui::Area::new(egui::Id::new("grid_hyperlink_hover_tip"))
        .order(egui::Order::Tooltip)
        .interactable(false)
        .movable(false)
        .fixed_pos(pos)
        .show(ctx, |ui| {
            let pal = theme::palette();
            ui_kit::popup_frame(ui.style())
                .inner_margin(egui::Margin::symmetric(8, 5))
                .show(ui, |ui| {
                    ui.set_max_width(360.0);
                    ui.spacing_mut().item_spacing.y = 2.0;
                    if !tip.is_empty() {
                        ui.label(
                            egui::RichText::new(truncate_tooltip_chars(tip, 120))
                                .size(12.0)
                                .color(pal.text),
                        );
                    }
                    if !addr.is_empty() {
                        ui.label(
                            egui::RichText::new(truncate_tooltip_chars(&addr, 96))
                                .size(11.0)
                                .color(pal.info_fg),
                        );
                    }
                    ui.label(egui::RichText::new(hint).size(11.0).color(pal.text_weak));
                });
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smooth_scroll_settles_at_page_limits_and_large_offsets() {
        let _env = crate::test_env::TestEnv::new("smooth-scroll-limits");
        let mut current = egui::vec2(100.0, 800.0);
        let mut target = Some(current + egui::vec2(60.0, 60.0));
        let limit = current;
        assert!(!advance_smooth_scroll(&mut current, &mut target, limit, 0.016));
        assert_eq!(current, limit);
        assert_eq!(target, None);
        // One reverse wheel tick must move immediately. A resized pane can
        // invalidate both the in-flight target and the current position.
        target = Some(current - egui::vec2(0.0, 60.0));
        assert!(advance_smooth_scroll(&mut current, &mut target, limit, 0.016));
        assert!(current.y < 800.0 && current.y > 740.0);
        let smaller = egui::vec2(90.0, 600.0);
        assert!(!advance_smooth_scroll(&mut current, &mut target, smaller, 0.016));
        assert_eq!(current, smaller);
        assert_eq!(target, None);
        for start in [1_000.0, 9_000_000.0, 16_800_000.0] {
            current = egui::vec2(120.0, start);
            target = Some(egui::vec2(-5.0, start + 60.0));
            let limit = egui::vec2(100.0, 21_000_000.0);
            assert!(advance_smooth_scroll(&mut current, &mut target, limit, 0.016));
            assert_eq!(target.unwrap().x, 0.0);
            for _ in 0..90 {
                if !advance_smooth_scroll(&mut current, &mut target, limit, 0.016) {
                    break;
                }
            }
            assert_eq!(current, egui::vec2(0.0, start + 60.0));
            assert_eq!(target, None);
        }
    }

    #[test]
    fn selection_frame_rounding_rounds_only_fully_visible_non_split_quads() {
        let clip = Rect::from_min_max(egui::pos2(35.0, 20.0), egui::pos2(800.0, 600.0));
        let full = Rect::from_min_size(egui::pos2(35.0, 20.0), egui::vec2(72.0, 22.0));
        assert!((selection_frame_rounding(full, clip, [true; 4], false) - 1.5).abs() < 1e-6);

        // 拆分窗格或跨冻结接缝（任一边为 false）保持 0px 锐角齐平
        assert_eq!(selection_frame_rounding(full, clip, [true; 4], true), 0.0);
        assert_eq!(
            selection_frame_rounding(full, clip, [true, true, true, false], false),
            0.0
        );
        assert_eq!(
            selection_frame_rounding(full, clip, [false, true, true, true], false),
            0.0
        );

        // 被视口或表头裁切（例如整列选区或滚出一半）保持 0px 锐角
        let clipped_bottom = Rect::from_min_max(egui::pos2(35.0, 20.0), egui::pos2(107.0, 650.0));
        assert_eq!(
            selection_frame_rounding(clipped_bottom, clip, [true; 4], false),
            0.0
        );
        let clipped_top = Rect::from_min_max(egui::pos2(35.0, 10.0), egui::pos2(107.0, 40.0));
        assert_eq!(
            selection_frame_rounding(clipped_top, clip, [true; 4], false),
            0.0
        );

        // 极小缩放单元（<6px）不施加圆角
        let tiny = Rect::from_min_size(egui::pos2(50.0, 50.0), egui::vec2(4.0, 4.0));
        assert_eq!(selection_frame_rounding(tiny, clip, [true; 4], false), 0.0);
    }

    #[test]
    fn selection_frame_and_fill_handle_render_cleanly_in_all_themes() {
        let _env = crate::test_env::TestEnv::new("grid-selection-fill-handle-themes");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.sel = (1, 1);
        app.sel_end = (1, 1);
        for th in theme::AppTheme::ALL {
            theme::apply_app_theme(&ctx, th);
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))),
                ..Default::default()
            };
            let out = ctx.run(input, |ctx| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
            });
            let pal = theme::palette();
            let has_rounded_sel = out.shapes.iter().any(|cs| {
                matches!(
                    &cs.shape,
                    egui::Shape::Rect(rs)
                        if rs.stroke.color == pal.accent
                            && rs.stroke.width >= 1.9
                            && rs.corner_radius.nw >= 1
                )
            });
            assert!(
                has_rounded_sel,
                "{th:?}: primary fully-visible selection frame should render with subtle rounding"
            );
            let has_rounded_handle = out.shapes.iter().any(|cs| {
                matches!(
                    &cs.shape,
                    egui::Shape::Rect(rs)
                        if rs.fill == pal.accent
                            && rs.rect.width() <= 10.0
                            && rs.rect.height() <= 10.0
                            && rs.corner_radius.nw >= 1
                )
            });
            assert!(
                has_rounded_handle,
                "{th:?}: fill handle should render with subtle rounded corners"
            );
        }
        theme::apply_app_theme(&ctx, theme::AppTheme::Light);
    }

    #[test]
    fn dv_prompt_and_error_do_not_leak_dump_accum_when_not_dumping() {
        let env = crate::test_env::TestEnv::new("dv-prompt-no-dump-leak");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.sheets[0].set(
            0,
            0,
            sheetcore::model::Cell {
                value: sheetcore::model::Value::Number(42.0),
                formula: None,
            },
        );
        app.wb.sheets[0].dv.push(sheetcore::dv::DataValidation {
            ranges: vec![(0, 0, 0, 0)],
            kind: sheetcore::dv::DvKind::Whole,
            op: sheetcore::dv::DvOp::Between,
            f1: "1".into(),
            f2: "100".into(),
            allow_blank: true,
            show_dropdown: true,
            multi_select: false,
            error_style: sheetcore::dv::DvStyle::Stop,
            show_error: true,
            show_prompt: true,
            error_title: "输入无效".into(),
            error_msg: "请输入 1 到 100 的整数".into(),
            prompt_title: "输入提示".into(),
            prompt_msg: "仅允许 1-100".into(),
            pill_style: false,
            option_colors: Vec::new(),
            cascade_clear: false,
        });
        app.sel = (0, 0);
        app.sel_end = (0, 0);
        // 生产启动默认 `dump_once = true`，未设置 SC_DUMP 时每帧都不得往 dump_accum 写入
        app.probes.dump_once = true;
        app.probes.dump_accum.clear();

        let collect_texts = |out: &egui::FullOutput| -> String {
            fn walk(shape: &egui::epaint::Shape, buf: &mut Vec<String>) {
                match shape {
                    egui::epaint::Shape::Text(t) => buf.push(t.galley.text().to_string()),
                    egui::epaint::Shape::Vec(v) => {
                        for s in v {
                            walk(s, buf);
                        }
                    }
                    _ => {}
                }
            }
            let mut buf = Vec::new();
            for c in &out.shapes {
                walk(&c.shape, &mut buf);
            }
            buf.join("\n")
        };

        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))),
            ..Default::default()
        };

        // 1. 选中带 showInputMessage 的单元格连续渲染多帧：提示正常绘制且 dump_accum 保持为空
        for frame in 0..5 {
            let out = ctx.run(raw.clone(), |ctx| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
            });
            let texts = collect_texts(&out);
            assert!(
                texts.contains("输入提示") && texts.contains("仅允许 1-100"),
                "第 {frame} 帧必须实际绘制 DV 输入提示框，实际文本：{texts}"
            );
            assert!(
                app.probes.dump_accum.is_empty(),
                "未启用 SC_DUMP 时第 {frame} 帧渲染 DV 输入提示不得向 dump_accum 泄漏：{:?}",
                app.probes.dump_accum
            );
            app.flush_dump();
            assert!(app.probes.dump_accum.is_empty());
        }

        // 2. 编辑态展示 dv_error 连续渲染多帧：错误框正常绘制且 dump_accum 保持为空
        let mut ed = crate::EditState::new("999".into());
        ed.dv_error = Some("数值超出 1-100 范围".into());
        app.editing = Some(ed);
        for frame in 0..5 {
            let out = ctx.run(raw.clone(), |ctx| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
            });
            let texts = collect_texts(&out);
            assert!(
                texts.contains("数值超出 1-100 范围"),
                "第 {frame} 帧必须实际绘制 DV 错误提示框，实际文本：{texts}"
            );
            assert!(
                app.probes.dump_accum.is_empty(),
                "未启用 SC_DUMP 时第 {frame} 帧渲染 DV 错误框不得向 dump_accum 泄漏：{:?}",
                app.probes.dump_accum
            );
            app.flush_dump();
            assert!(app.probes.dump_accum.is_empty());
        }

        // 3. 显式开启 SC_DUMP 时仍正常输出 dv-error 与 dv-prompt 诊断行
        let dump_err = env.root().join("dv_err_dump.txt");
        env.sc("SC_DUMP", dump_err.to_string_lossy().as_ref());
        app.probes.dump_once = true;
        let _ = ctx.run(raw.clone(), |ctx| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ctx, |ui| app.draw_grid(ui, ctx));
        });
        let err_content = std::fs::read_to_string(&dump_err).expect("开启 SC_DUMP 时应写出 dv-error dump");
        assert!(err_content.contains("dv-error (0,0)"), "dump 应包含 dv-error：{err_content}");
        assert!(app.probes.dump_accum.is_empty(), "flush_dump 后应清空 dump_accum");

        app.editing = None;
        let dump_prompt = env.root().join("dv_prompt_dump.txt");
        env.sc("SC_DUMP", dump_prompt.to_string_lossy().as_ref());
        app.probes.dump_once = true;
        let _ = ctx.run(raw, |ctx| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ctx, |ui| app.draw_grid(ui, ctx));
        });
        let prompt_content =
            std::fs::read_to_string(&dump_prompt).expect("开启 SC_DUMP 时应写出 dv-prompt dump");
        assert!(
            prompt_content.contains("dv-prompt (0,0)"),
            "dump 应包含 dv-prompt：{prompt_content}"
        );
        assert!(app.probes.dump_accum.is_empty(), "flush_dump 后应清空 dump_accum");
    }

    #[test]
    fn page_break_visible_range_matches_bruteforce_at_million_rows() {
        // 构造 100 万行级坐标轴（含超高 240px 行、连续隐藏行区间、默认 18px 行）与约 2.2 万条水平分页符
        let mut rows = sheetcore::layout::Axis::new(18.0);
        rows.set(500, 240.0);
        rows.set(500_000, 240.0);
        rows.hide_ranges(&[(1000, 1500), (600_000, 602_000)]);
        let breaks_count = 22_000usize;
        let step_px = 810.0f32; // ~45 行/页（100 万行 ≈ 2.2 万分页符）
        let positions: Vec<f32> = (1..=breaks_count).map(|k| k as f32 * step_px).collect();

        let clip_lo = 60.0f32;
        let clip_hi = 760.0f32;

        // 1) 分页预览模式（O(1) 算术区间）对照暴力全量遍历
        let paper_h = 980.0f32;
        let stride = paper_h + PAGE_GAP;
        let body_y = 40.0f32;
        for off_y in [
            0.0f32,
            450.0,
            stride * 10_000.0 - 200.0,
            stride * 21_999.0 - 100.0,
            stride * 25_000.0,
        ] {
            let first_edge = body_y + PAGE_PAD + paper_h - off_y;
            let brute: Vec<(usize, f32)> = positions
                .iter()
                .enumerate()
                .filter_map(|(i, _)| {
                    let edge = body_y + PAGE_PAD + (i + 1) as f32 * stride - PAGE_GAP - off_y;
                    let in_clip = edge >= clip_lo && edge <= clip_hi;
                    let hit_lo = (edge - PAGE_BREAK_HIT_PAD).max(clip_lo);
                    let hit_hi = (edge + PAGE_GAP + PAGE_BREAK_HIT_PAD).min(clip_hi);
                    (in_clip || hit_hi > hit_lo).then_some((i, edge))
                })
                .collect();

            let range = visible_paged_break_range(
                positions.len(),
                first_edge,
                stride,
                clip_lo,
                clip_hi,
                PAGE_GAP,
                PAGE_BREAK_HIT_PAD,
            );
            let mut visited = 0usize;
            let mut fast = Vec::new();
            for i in range {
                visited += 1;
                let edge = body_y + PAGE_PAD + (i + 1) as f32 * stride - PAGE_GAP - off_y;
                if edge > clip_hi + PAGE_BREAK_HIT_PAD {
                    break;
                }
                let in_clip = edge >= clip_lo && edge <= clip_hi;
                let hit_lo = (edge - PAGE_BREAK_HIT_PAD).max(clip_lo);
                let hit_hi = (edge + PAGE_GAP + PAGE_BREAK_HIT_PAD).min(clip_hi);
                if in_clip || hit_hi > hit_lo {
                    fast.push((i, edge));
                }
            }
            assert_eq!(fast, brute, "分页预览可见分页符集合必须与全量遍历一致 (off_y={off_y})");
            assert!(
                visited <= brute.len() + 4,
                "分页预览仅应访问 O(可见数) 条分页符，实际 visited={visited}，可见={}",
                brute.len()
            );
        }

        // 2) 普通视图 show_pages（O(log N) 二分 + 早停）对照暴力全量遍历（覆盖高行、隐藏行、缩放与打印起始行）
        for (zoom, r1, frozen_h) in [(1.0f32, 0u32, 0.0f32), (1.25, 10, 54.0), (0.75, 0, 0.0)] {
            let scaled_rows = rows.scaled(zoom);
            let base_pos = scaled_rows.pos(r1);
            let tall_row_scroll = (scaled_rows.pos(500_000) - frozen_h - 120.0).max(0.0);
            for scroll_y in [0.0f32, 8_000.0, tall_row_scroll, scaled_rows.pos(995_000), 1.0e8] {
                let edge_for = |distance: f32| -> (u32, f32) {
                    let index = scaled_rows.index_at(base_pos + distance * zoom + 0.25);
                    let edge = body_y + scaled_rows.pos(index) - frozen_h - scroll_y;
                    (index, edge)
                };
                let brute: Vec<(usize, u32, f32)> = positions
                    .iter()
                    .enumerate()
                    .filter_map(|(i, &distance)| {
                        let (index, edge) = edge_for(distance);
                        let in_clip = edge >= clip_lo && edge <= clip_hi;
                        let hit_lo = (edge - PAGE_BREAK_HIT_PAD).max(clip_lo);
                        let hit_hi = (edge + PAGE_BREAK_HIT_PAD).min(clip_hi);
                        (in_clip || hit_hi > hit_lo).then_some((i, index, edge))
                    })
                    .collect();

                let mut evals = 0usize;
                let start = visible_normal_break_start(
                    &positions,
                    clip_lo,
                    clip_hi,
                    PAGE_BREAK_HIT_PAD,
                    |distance| {
                        evals += 1;
                        edge_for(distance).1
                    },
                );
                let mut fast = Vec::new();
                for (offset, &distance) in positions[start..].iter().enumerate() {
                    let i = start + offset;
                    evals += 1;
                    let (index, edge) = edge_for(distance);
                    if edge > clip_hi + PAGE_BREAK_HIT_PAD {
                        break;
                    }
                    let in_clip = edge >= clip_lo && edge <= clip_hi;
                    let hit_lo = (edge - PAGE_BREAK_HIT_PAD).max(clip_lo);
                    let hit_hi = (edge + PAGE_BREAK_HIT_PAD).min(clip_hi);
                    if in_clip || hit_hi > hit_lo {
                        fast.push((i, index, edge));
                    }
                }
                assert_eq!(
                    fast, brute,
                    "普通视图可见分页符集合必须与全量遍历一致 (zoom={zoom}, r1={r1}, scroll_y={scroll_y})"
                );
                assert!(
                    evals <= 24 + brute.len(),
                    "普通视图应仅执行 O(log N + 可见数) 次 Axis 查询，实际 evals={evals}，可见={}",
                    brute.len()
                );
            }
        }
    }

    #[test]
    fn cf_cell_only_dirty_updates_off_viewport_merged_anchor_overlay() {
        use sheetcore::cf::{CfBlock, CfKind, CfOp, CfRule, Dxf};

        let _env = crate::test_env::TestEnv::new("cf-cell-only-dirty-merged-anchor");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.sheets[0].merges.push((0, 0, 12, 0)); // A1:A13 merged
        app.wb.sheets[0].set(
            0,
            0,
            sheetcore::model::Cell {
                value: sheetcore::model::Value::Number(10.0),
                formula: None,
            },
        );
        app.wb.sheets[0].cf.dxfs.push(Dxf {
            fill: Some([220, 40, 40]),
            ..Default::default()
        });
        app.wb.sheets[0].cf.blocks.push(CfBlock {
            ranges: vec![(0, 0, 12, 0)],
            rules: vec![CfRule {
                priority: 1,
                stop: false,
                kind: CfKind::CellIs {
                    op: CfOp::Greater,
                    a: "50".into(),
                    b: String::new(),
                    dxf: 0,
                },
            }],
            pivot: false,
        });
        // Scroll down past row 0 so anchor (0, 0) is off-viewport while merge rows 4..12 remain visible.
        app.doc.view.scroll.y = 80.0;

        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))),
            ..Default::default()
        };

        // Frame 1: builds cf_cache with first_row > 0 and anchor (0, 0) as an extra_anchor (no fill yet).
        let _ = ctx.run(raw.clone(), |ctx| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
        });
        let (key1, cached1, _) = app
            .caches
            .cf_cache
            .as_ref()
            .expect("cf_cache must be populated on frame 1");
        assert!(key1.3 > 0, "first_row must be scrolled past anchor row 0, got {}", key1.3);
        assert!(
            cached1.get(&(0, 0)).is_none(),
            "value 10 <= 50 must not have a CF overlay yet"
        );
        let gen_before = app.caches.cf_inputs.generation;

        // Mutate off-viewport anchor A1 = 100 (triggers cf_cell_only_dirty without changing cf_key).
        app.wb.sheets[0].set(
            0,
            0,
            sheetcore::model::Cell {
                value: sheetcore::model::Value::Number(100.0),
                formula: None,
            },
        );
        let _ = ctx.run(raw.clone(), |ctx| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
        });
        assert_eq!(
            app.caches.cf_inputs.generation, gen_before,
            "single-cell CellIs update must stay on the cf_cell_only_dirty fast path"
        );
        let (_, cached2, _) = app
            .caches
            .cf_cache
            .as_ref()
            .expect("cf_cache must remain populated on frame 2");
        assert_eq!(
            cached2.get(&(0, 0)).and_then(|ov| ov.fill),
            Some([220, 40, 40]),
            "off-viewport merged anchor (0, 0) must receive updated CF overlay under cf_cell_only_dirty"
        );

        // Mutate A1 back to 5 -> overlay must be cleared under cf_cell_only_dirty.
        app.wb.sheets[0].set(
            0,
            0,
            sheetcore::model::Cell {
                value: sheetcore::model::Value::Number(5.0),
                formula: None,
            },
        );
        let _ = ctx.run(raw, |ctx| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
        });
        let (_, cached3, _) = app
            .caches
            .cf_cache
            .as_ref()
            .expect("cf_cache must remain populated on frame 3");
        assert!(
            cached3.get(&(0, 0)).is_none(),
            "off-viewport merged anchor (0, 0) overlay must clear when value drops back below threshold"
        );
    }
}

/// Ctrl+拖拽填充柄的模式判定：单格纯数字默认复制→Ctrl 切换为序列；
/// 多格选区、公式、文本或日期/时间格式（经 `is_date_format` 判定，避免误伤字面量中的 Y/y 或漏判 mm-dd）默认序列→Ctrl 切换为复制。
pub(crate) fn ctrl_fill_mode_for_selection(
    wb: &sheetcore::Workbook,
    sheet_idx: usize,
    sr1: u32,
    sc1: u32,
    sr2: u32,
    sc2: u32,
) -> fill_seq::FillMode {
    let single_plain_num = sr1 == sr2
        && sc1 == sc2
        && wb.sheet(sheet_idx).get(sr1, sc1).is_some_and(|c| {
            c.formula.is_none() && matches!(c.value, sheetcore::model::Value::Number(_))
        })
        && !sheetcore::style::is_date_format(
            &wb.styles.get(wb.sheet(sheet_idx).style_of(sr1, sc1)).format,
        );
    if single_plain_num {
        fill_seq::FillMode::FillSeries
    } else {
        fill_seq::FillMode::CopyCells
    }
}

/// 计算分页几何缓存键中替代 `sh.cell_revision()` 的边界与隐藏行列指纹：
/// 仅当 `print_area`、`used_bounds` 或隐藏行列版本变化时才失效，普通单元格值编辑不重算分页线。
pub(crate) fn page_geometry_bounds_fingerprint(sh: &sheetcore::Sheet) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    // The first area can remain unchanged when a later section moves or is cleared.
    sh.page.print_areas().hash(&mut h);
    sh.used_bounds().hash(&mut h);
    sh.hidden_rows.revision().hash(&mut h);
    sh.hidden_rows_user.revision().hash(&mut h);
    sh.hidden_cols.revision().hash(&mut h);
    sh.rows.revision().hash(&mut h);
    sh.cols.revision().hash(&mut h);
    h.finish()
}
