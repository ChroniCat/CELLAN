use super::*;

pub(super) const OUTLINE_TRACK: f32 = 16.0;
pub(super) const OUTLINE_PAD: f32 = 4.0;
const OUTLINE_BTN: f32 = 11.0;
const OUTLINE_TICK: f32 = 5.0;
const OUTLINE_DOT_R: f32 = 1.8;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct OutlineMetrics {
    pub(crate) col_levels: u8,
    pub(crate) row_levels: u8,
    pub(crate) col_gutter_h: f32,
    pub(crate) row_gutter_w: f32,
}

impl OutlineMetrics {
    pub(crate) fn from_sheet(show_headings: bool, symbols_on: bool, outline: &OutlineGroups) -> Self {
        if !show_headings || !symbols_on {
            return Self::default();
        }
        let col_levels = outline.max_col_level();
        let row_levels = outline.max_row_level();
        let col_gutter_h = if col_levels > 0 {
            (col_levels as f32 + 1.0) * OUTLINE_TRACK + OUTLINE_PAD
        } else {
            0.0
        };
        let row_gutter_w = if row_levels > 0 {
            (row_levels as f32 + 1.0) * OUTLINE_TRACK + OUTLINE_PAD
        } else {
            0.0
        };
        Self {
            col_levels,
            row_levels,
            col_gutter_h,
            row_gutter_w,
        }
    }

    #[inline]
    pub(super) fn col_track_y(&self, origin_y: f32, track: u8) -> f32 {
        origin_y + OUTLINE_PAD * 0.5 + (track as f32 - 0.5) * OUTLINE_TRACK
    }

    #[inline]
    pub(super) fn row_track_x(&self, origin_x: f32, track: u8) -> f32 {
        origin_x + OUTLINE_PAD * 0.5 + (track as f32 - 0.5) * OUTLINE_TRACK
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct OutlineGroupSpan {
    /// Clamped `[lo, hi]` coordinates of the bracket line along the group's axis (x for cols, y for rows).
    line: Option<(f32, f32)>,
    /// Coordinate of the perpendicular start/end cap tick along the axis, if visible in this pane.
    cap_pos: Option<f32>,
    /// Center coordinate of the `[-]`/`[+]` button along the axis, if visible in this pane.
    btn_center: Option<f32>,
}

#[allow(clippy::too_many_arguments)]
fn compute_outline_group_span(
    gs: u32,
    ge: u32,
    summary_after: bool,
    axis_max: u32,
    all_hidden: bool,
    pane_min_idx: u32,
    pane_max_idx: u32,
    clip_lo: f32,
    clip_hi: f32,
    pos_of: impl Fn(u32) -> f32,
    size_of: impl Fn(u32) -> f32,
) -> OutlineGroupSpan {
    if clip_hi <= clip_lo {
        return OutlineGroupSpan {
            line: None,
            cap_pos: None,
            btn_center: None,
        };
    }
    let sum_idx = if summary_after {
        ge.saturating_add(1).min(axis_max)
    } else {
        gs.saturating_sub(1)
    };
    let sum_in_pane = sum_idx >= pane_min_idx && sum_idx <= pane_max_idx;
    let sum_size = size_of(sum_idx);
    let sum_pos = pos_of(sum_idx);
    let btn_center = (sum_in_pane && sum_size > 0.0)
        .then_some(sum_pos + sum_size * 0.5)
        .filter(|&c| c + OUTLINE_BTN * 0.5 >= clip_lo && c - OUTLINE_BTN * 0.5 <= clip_hi);

    if all_hidden {
        return OutlineGroupSpan {
            line: None,
            cap_pos: None,
            btn_center,
        };
    }

    if ge < pane_min_idx || gs > pane_max_idx {
        // Group detail is in another pane (e.g. frozen), but its summary button sits in this pane.
        let line = if summary_after && sum_in_pane && ge < pane_min_idx && sum_size > 0.0 {
            let end_p = (sum_pos + sum_size * 0.5 - OUTLINE_BTN * 0.5).min(clip_hi);
            (end_p > clip_lo).then_some((clip_lo, end_p))
        } else if !summary_after && sum_in_pane && gs > pane_max_idx && sum_size > 0.0 {
            let start_p = (sum_pos + sum_size * 0.5 + OUTLINE_BTN * 0.5).max(clip_lo);
            (clip_hi > start_p).then_some((start_p, clip_hi))
        } else {
            None
        };
        return OutlineGroupSpan {
            line,
            cap_pos: None,
            btn_center,
        };
    }

    let vis_gs = gs.max(pane_min_idx);
    let vis_ge = ge.min(pane_max_idx);
    let raw_lo = pos_of(vis_gs);
    let raw_hi = pos_of(vis_ge) + size_of(vis_ge);
    let inset = 4.0_f32.min((raw_hi - raw_lo).max(0.0) * 0.25);

    if summary_after {
        let has_start = gs >= pane_min_idx && gs <= pane_max_idx;
        let start_p = if has_start { raw_lo + inset } else { clip_lo };
        let cap_pos = (has_start && start_p >= clip_lo && start_p <= clip_hi).then_some(start_p);
        let end_p = if sum_in_pane && sum_size > 0.0 {
            sum_pos + sum_size * 0.5 - OUTLINE_BTN * 0.5
        } else if sum_idx > pane_max_idx {
            clip_hi
        } else {
            raw_hi - inset
        };
        let lo = start_p.max(clip_lo);
        let hi = end_p.min(clip_hi);
        OutlineGroupSpan {
            line: (hi > lo).then_some((lo, hi)),
            cap_pos,
            btn_center,
        }
    } else {
        let has_end = ge >= pane_min_idx && ge <= pane_max_idx;
        let end_p = if has_end { raw_hi - inset } else { clip_hi };
        let cap_pos = (has_end && end_p >= clip_lo && end_p <= clip_hi).then_some(end_p);
        let start_p = if sum_in_pane && sum_size > 0.0 {
            sum_pos + sum_size * 0.5 + OUTLINE_BTN * 0.5
        } else if sum_idx < pane_min_idx {
            clip_lo
        } else {
            raw_lo + inset
        };
        let lo = start_p.max(clip_lo);
        let hi = end_p.min(clip_hi);
        OutlineGroupSpan {
            line: (hi > lo).then_some((lo, hi)),
            cap_pos,
            btn_center,
        }
    }
}

fn format_outline_group_tooltip(is_cols: bool, gs: u32, ge: u32, glv: u8, all_hidden: bool) -> String {
    let count = ge - gs + 1;
    let action = if all_hidden { "点击展开" } else { "点击收起" };
    if is_cols {
        let range = if gs == ge {
            col_label(gs)
        } else {
            format!("{}–{}", col_label(gs), col_label(ge))
        };
        format!("列组合 {range}（共 {count} 列，第 {glv} 级）· {action}")
    } else {
        let range = if gs == ge {
            format!("第 {} 行", gs + 1)
        } else {
            format!("第 {}–{} 行", gs + 1, ge + 1)
        };
        format!("行组合 {range}（共 {count} 行，第 {glv} 级）· {action}")
    }
}

fn format_outline_level_tooltip(is_cols: bool, k: u8, max_lv: u8) -> String {
    let axis = if is_cols { "列" } else { "行" };
    if k == 1 {
        format!("{axis}分级：第 1 级（收起全部明细）")
    } else if k > max_lv {
        format!("{axis}分级：第 {k} 级（展开全部明细）")
    } else {
        format!("{axis}分级：展开到第 {k} 级")
    }
}

/// 同帧大纲轨道悬停与点击命中去重：当 `click_pos == hover_pos` 时复用悬停命中结果，
/// 避免点击帧对同一坐标重复调用两次命中测试。
#[inline]
fn resolve_outline_hover_and_click<T: Copy>(
    hover_pos: Option<egui::Pos2>,
    click_pos: Option<egui::Pos2>,
    mut test_hit: impl FnMut(egui::Pos2) -> Option<T>,
) -> (Option<(egui::Pos2, T)>, Option<T>) {
    let hover_hit = hover_pos.and_then(|p| test_hit(p).map(|h| (p, h)));
    let click_hit = click_pos.and_then(|p| {
        if hover_pos == Some(p) {
            hover_hit.map(|(_, h)| h)
        } else {
            test_hit(p)
        }
    });
    (hover_hit, click_hit)
}

fn snap_px(v: f32, ppp: f32) -> f32 {
    (v * ppp).round() / ppp
}

/// 将 1px 细线中心对齐到物理像素中心 `(floor(v * ppp) + 0.5) / ppp`，
/// 在 100%/125%/150%/200% DPI 下彻底消除表头分隔线与冻结线模糊发虚。
#[inline]
pub(super) fn snap_hairline(v: f32, ppp: f32) -> f32 {
    let ppp = ppp.max(1.0);
    (v * ppp).floor() / ppp + 0.5 / ppp
}

fn paint_outline_toggle_btn(
    painter: &egui::Painter,
    rect: Rect,
    collapsed: bool,
    hovered: bool,
    pal: &theme::ThemePalette,
    pixel: f32,
) {
    let fill = if collapsed {
        if hovered { pal.accent_tint } else { pal.accent_tint.lerp_to_gamma(pal.grid_bg, 0.35) }
    } else if hovered {
        pal.hover
    } else {
        pal.grid_bg
    };
    let border = if hovered || collapsed {
        pal.accent
    } else {
        pal.header_text.lerp_to_gamma(pal.text, 0.2)
    };
    let glyph = if hovered || collapsed {
        if pal.theme == theme::AppTheme::HighContrast { pal.text } else { pal.accent }
    } else {
        pal.text.lerp_to_gamma(pal.header_text, 0.25)
    };
    painter.rect_filled(rect, 1.5, fill);
    painter.rect_stroke(rect, 1.5, Stroke::new(pixel.max(1.0), border), egui::StrokeKind::Inside);
    let c = rect.center();
    let arm = 2.8;
    painter.line_segment([egui::pos2(c.x - arm, c.y), egui::pos2(c.x + arm, c.y)], Stroke::new(1.3_f32, glyph));
    if collapsed {
        painter.line_segment([egui::pos2(c.x, c.y - arm), egui::pos2(c.x, c.y + arm)], Stroke::new(1.3_f32, glyph));
    }
}

pub(super) struct GridLines<'a> {
    pub(super) painter: &'a egui::Painter,
    pub(super) pixel: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct HiddenHeaderGap {
    /// Screen x (for columns) or screen y (for rows) of the hidden boundary.
    pub(super) pos: f32,
    /// First hidden 0-based index (inclusive).
    pub(super) start: u32,
    /// Last hidden 0-based index (inclusive).
    pub(super) end: u32,
    /// True when the gap sits at the leading edge of its clip strip (e.g. col A / row 1 hidden).
    pub(super) leading: bool,
    /// True when the gap sits strictly after the last visible item in its clip strip.
    pub(super) trailing: bool,
    /// True when a trailing gap sits flush with its clip strip's trailing edge (e.g. hidden last frozen col/row)
    /// and its double-line is shifted inward to remain visible inside the clip strip.
    pub(super) trailing_clamped: bool,
    /// Visual size (px) of the visible item immediately preceding the gap (0.0 if leading).
    pub(super) prev_size: f32,
    /// Visual size (px) of the visible item immediately following the gap (0.0 if trailing).
    pub(super) next_size: f32,
}

#[derive(Clone, Debug, Default)]
pub(super) struct HiddenHeaderGaps {
    pub(super) frozen_cols: Vec<HiddenHeaderGap>,
    pub(super) body_cols: Vec<HiddenHeaderGap>,
    pub(super) frozen_rows: Vec<HiddenHeaderGap>,
    pub(super) body_rows: Vec<HiddenHeaderGap>,
}

impl HiddenHeaderGaps {
    pub(super) fn col_gaps_at(&self, view: &GridViewport<'_>, x: f32) -> &[HiddenHeaderGap] {
        if view.x.frozen_index > 0 && x < view.x.body_start {
            &self.frozen_cols
        } else {
            &self.body_cols
        }
    }

    pub(super) fn row_gaps_at(&self, view: &GridViewport<'_>, y: f32) -> &[HiddenHeaderGap] {
        if view.y.frozen_index > 0 && y < view.y.body_start {
            &self.frozen_rows
        } else {
            &self.body_rows
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum HeaderDividerHit {
    ResizeVisible { index: u32, edge: f32 },
    HiddenGap(HiddenHeaderGap),
}

pub(super) fn collect_hidden_header_gaps(
    axis: &sheetcore::layout::Axis,
    visible: &[u32],
    pos_fn: impl Fn(u32) -> f32,
    clip_min: f32,
    clip_max: f32,
    pane_min_idx: u32,
    pane_max_idx: u32,
    size_scale: f32,
) -> Vec<HiddenHeaderGap> {
    let mut gaps = Vec::new();
    if clip_max <= clip_min || pane_min_idx > pane_max_idx {
        return gaps;
    }
    for &idx in visible {
        if idx > pane_min_idx && axis.size(idx - 1) <= 0.0 {
            let x = pos_fn(idx);
            if x >= clip_min - 1.0 && x <= clip_max + 1.0 {
                let end = idx - 1;
                let prev_vis = axis.prev_visible(end);
                let start = prev_vis
                    .map_or(pane_min_idx, |p| p.saturating_add(1).max(pane_min_idx));
                if start <= end {
                    let leading = x <= clip_min + 1.5;
                    let prev_size = if leading {
                        0.0
                    } else {
                        prev_vis
                            .filter(|&p| p >= pane_min_idx)
                            .map_or(0.0, |p| axis.size(p) * size_scale)
                    };
                    gaps.push(HiddenHeaderGap {
                        pos: x,
                        start,
                        end,
                        leading,
                        trailing: false,
                        trailing_clamped: false,
                        prev_size,
                        next_size: axis.size(idx) * size_scale,
                    });
                }
            }
        }
    }
    if let Some(&last) = visible.last() {
        if last < pane_max_idx && axis.size(last + 1) <= 0.0 {
            let last_size = axis.size(last) * size_scale;
            let x = pos_fn(last) + last_size;
            if x >= clip_min - 1.0 && x <= clip_max + 1.0 {
                let start = last + 1;
                let end = axis
                    .next_visible(start)
                    .map_or(pane_max_idx, |n| n.saturating_sub(1).min(pane_max_idx));
                if start <= end {
                    gaps.push(HiddenHeaderGap {
                        pos: x,
                        start,
                        end,
                        leading: false,
                        trailing: true,
                        trailing_clamped: x + 2.0 > clip_max,
                        prev_size: last_size,
                        next_size: 0.0,
                    });
                }
            }
        }
    }
    gaps
}

pub(super) fn gap_hit_range(gap: HiddenHeaderGap) -> (f32, f32) {
    if gap.leading {
        let right_reach = if gap.next_size > 0.0 {
            7.0_f32.min((gap.next_size * 0.45).max(3.5))
        } else {
            7.0
        };
        (gap.pos - 1.0, gap.pos + right_reach)
    } else if gap.trailing_clamped {
        let left_reach = if gap.prev_size > 0.0 {
            5.0_f32.min((gap.prev_size * 0.45).max(3.5))
        } else {
            5.0
        };
        (gap.pos - left_reach, gap.pos + 1.0)
    } else {
        let right_reach = if gap.next_size > 0.0 {
            5.5_f32.min((gap.next_size * 0.45).max(2.5))
        } else {
            6.0
        };
        (gap.pos - 1.0, gap.pos + right_reach)
    }
}

pub(super) fn hit_header_divider(
    p_coord: f32,
    gaps: &[HiddenHeaderGap],
    view_axis: &geometry::PaneAxis<'_>,
    header_start: f32,
    edge_zone: f32,
) -> Option<HeaderDividerHit> {
    for &gap in gaps {
        let (lo, hi) = gap_hit_range(gap);
        if p_coord >= lo && p_coord <= hi {
            return Some(HeaderDividerHit::HiddenGap(gap));
        }
    }
    let idx = view_axis.index_at((p_coord - 1.0).max(header_start));
    let item_size = view_axis.axis.size(idx);
    // 极窄行/列（如 8–12px）按尺寸收敛单侧分隔线热区，避免双侧 ±5.5px 吞没行号中心导致无法点选该行，
    // 同时保证悬停与点击/双击判定一致且正常尺寸行列（>= 15px）保持完整 edge_zone。
    let eff_zone = edge_zone.min((item_size * 0.38).max(2.0));
    let right_edge = view_axis.position(idx) + item_size;
    let right_dist = (p_coord - right_edge).abs();
    let right_cand = (right_dist <= eff_zone).then_some((
        right_dist,
        HeaderDividerHit::ResizeVisible {
            index: idx,
            edge: right_edge,
        },
    ));
    // 同步命中分隔线右侧（邻列/邻行左边界）±eff_zone，避免鼠标偏右 1.1..eff_zone px 时双击无反应；
    // 行高紧缩时同时比较左右两侧距离，始终命中更近的分隔线，确保悬停与双击目标一致。
    let left_edge = view_axis.position(idx);
    let left_dist = (p_coord - left_edge).abs();
    let left_cand = if left_edge > header_start + 0.5
        && left_dist <= eff_zone
        && !gaps.iter().any(|g| (g.pos - left_edge).abs() <= 1.5)
    {
        let prev = view_axis.index_at((left_edge - 0.5).max(header_start));
        if prev < idx {
            let prev_edge = view_axis.position(prev) + view_axis.axis.size(prev);
            ((left_edge - prev_edge).abs() <= 1.5).then_some((
                left_dist,
                HeaderDividerHit::ResizeVisible {
                    index: prev,
                    edge: prev_edge,
                },
            ))
        } else {
            None
        }
    } else {
        None
    };
    match (left_cand, right_cand) {
        (Some((ld, lhit)), Some((rd, rhit))) => Some(if ld < rd { lhit } else { rhit }),
        (Some((_, hit)), None) | (None, Some((_, hit))) => Some(hit),
        (None, None) => None,
    }
}

/// Pick the single hidden column/row index to expand when dragging a hidden header double-line open.
/// Returns `None` if all rows in the gap are hidden strictly by AutoFilter.
pub(super) fn expand_drag_target_in_gap(
    sh: &sheetcore::Sheet,
    columns: bool,
    gap: HiddenHeaderGap,
) -> Option<u32> {
    if gap.start > gap.end {
        return None;
    }
    if columns {
        return Some(if gap.trailing { gap.start } else { gap.end });
    }
    let non_filter = sh.hidden_rows.complement_in(gap.start, gap.end);
    if non_filter.is_empty() {
        return None;
    }
    if gap.trailing {
        non_filter.first().map(|&(lo, _)| lo)
    } else {
        non_filter.last().map(|&(_, hi)| hi)
    }
}

pub(super) fn format_hidden_gap_tooltip(
    sh: &sheetcore::Sheet,
    columns: bool,
    gap: HiddenHeaderGap,
) -> String {
    let count = (gap.end - gap.start) as u64 + 1;
    if columns {
        if gap.start == gap.end {
            format!("已隐藏 {} 列（向右拖动或双击展开）", col_label(gap.start))
        } else {
            format!(
                "已隐藏 {}–{} 列（共 {} 列，向右拖动或双击展开）",
                col_label(gap.start),
                col_label(gap.end),
                count
            )
        }
    } else {
        let has_manual_or_zero = sh.hidden_rows_user.intersects_range(gap.start, gap.end)
            || crate::axis_has_zero_in_range(&sh.rows, gap.start, gap.end);
        let has_filter = sh.hidden_rows.intersects_range(gap.start, gap.end);
        let filter_only = !has_manual_or_zero && has_filter;
        if filter_only {
            if gap.start == gap.end {
                format!("筛选隐藏第 {} 行（可通过筛选器恢复）", gap.start + 1)
            } else {
                format!(
                    "筛选隐藏第 {}–{} 行（共 {} 行，可通过筛选器恢复）",
                    gap.start + 1,
                    gap.end + 1,
                    count
                )
            }
        } else if has_filter {
            if gap.start == gap.end {
                format!("已隐藏第 {} 行（含筛选隐藏）", gap.start + 1)
            } else {
                format!(
                    "已隐藏第 {}–{} 行（共 {} 行，含筛选隐藏，向下拖动或双击展开）",
                    gap.start + 1,
                    gap.end + 1,
                    count
                )
            }
        } else if gap.start == gap.end {
            format!("已隐藏第 {} 行（向下拖动或双击展开）", gap.start + 1)
        } else {
            format!(
                "已隐藏第 {}–{} 行（共 {} 行，向下拖动或双击展开）",
                gap.start + 1,
                gap.end + 1,
                count
            )
        }
    }
}

const RESIZE_HUD_PAD: Vec2 = Vec2::new(16.0, 8.0);
const RESIZE_HUD_CURSOR_OFFSET: Vec2 = Vec2::new(14.0, 18.0);
const RESIZE_HUD_VIEWPORT_MARGIN: f32 = 6.0;

/// 计算列宽/行高拖拽 HUD 胶囊在视口内的安全矩形：
/// 默认紧随光标右下方（与 `grid/canvas.rs` 图形拖拽 HUD 视觉一致），贴近右边/底边时自动向左上翻转并裁剪在视口内。
pub(crate) fn compute_resize_hud_rect(
    cursor: egui::Pos2,
    content_size: Vec2,
    viewport: Rect,
) -> Rect {
    let safe = viewport.shrink(RESIZE_HUD_VIEWPORT_MARGIN);
    let size = Vec2::new(
        (content_size.x + RESIZE_HUD_PAD.x).max(RESIZE_HUD_PAD.x),
        (content_size.y + RESIZE_HUD_PAD.y).max(20.0),
    );
    let mut x = cursor.x + RESIZE_HUD_CURSOR_OFFSET.x;
    if x + size.x > safe.right() {
        x = cursor.x - size.x - RESIZE_HUD_CURSOR_OFFSET.x;
    }
    x = x.clamp(safe.left(), (safe.right() - size.x).max(safe.left()));

    let mut y = cursor.y + RESIZE_HUD_CURSOR_OFFSET.y;
    if y + size.y > safe.bottom() {
        y = cursor.y - size.y - RESIZE_HUD_CURSOR_OFFSET.y;
    }
    y = y.clamp(safe.top(), (safe.bottom() - size.y).max(safe.top()));
    Rect::from_min_size(egui::pos2(x, y), size)
}

/// 返回拖拽 HUD 胶囊的主题配色 `(bg_fill, border_stroke, primary_fg, secondary_fg)`：
/// 常规主题采用与图形拖拽一致的深色半透明胶囊，高对比度主题切换为不透明高对比实色外框与前景色。
pub(crate) fn resize_hud_colors(
    pal: theme::ThemePalette,
) -> (Color32, Stroke, Color32, Color32) {
    if pal.theme.resolve() == theme::AppTheme::HighContrast {
        (
            pal.dialog_bg,
            Stroke::new(1.5_f32, pal.accent),
            pal.accent,
            pal.text,
        )
    } else {
        (
            Color32::from_rgba_unmultiplied(24, 30, 42, 232),
            Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 36)),
            Color32::WHITE,
            Color32::from_rgb(194, 206, 224),
        )
    }
}

/// 构造拖拽 HUD 胶囊的富文本排版：数字与小数点使用等宽字体（防止拖拽时数字水平抖动），
/// 标签与中文单位使用清晰比例字体，主数值与附加说明分层着色。
pub(crate) fn build_resize_hud_layout_job(
    text: &str,
    primary_fg: Color32,
    secondary_fg: Color32,
) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    let append_mixed = |job: &mut egui::text::LayoutJob, segment: &str, color: Color32| {
        if segment.is_empty() {
            return;
        }
        let mut run_start = 0usize;
        let mut run_mono = segment
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_digit() || ch == '.');
        for (idx, ch) in segment.char_indices() {
            let is_mono = ch.is_ascii_digit() || ch == '.';
            if is_mono != run_mono {
                let font_id = if run_mono {
                    FontId::monospace(11.0)
                } else {
                    FontId::proportional(11.0)
                };
                job.append(
                    &segment[run_start..idx],
                    0.0,
                    egui::TextFormat {
                        font_id,
                        color,
                        ..Default::default()
                    },
                );
                run_start = idx;
                run_mono = is_mono;
            }
        }
        if run_start < segment.len() {
            let font_id = if run_mono {
                FontId::monospace(11.0)
            } else {
                FontId::proportional(11.0)
            };
            job.append(
                &segment[run_start..],
                0.0,
                egui::TextFormat {
                    font_id,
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

/// 绘制跟随光标的列宽/行高/图形实时尺寸 HUD 胶囊（无首帧闪烁、非交互不截断拖拽、严格裁剪在视口内）。
pub(super) fn paint_resize_hud_capsule(
    ctx: &egui::Context,
    id_salt: &'static str,
    anchor: egui::Pos2,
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
    let (bg_fill, border_stroke, primary_fg, secondary_fg) = resize_hud_colors(pal);
    let painter = ctx
        .layer_painter(egui::LayerId::new(
            egui::Order::Tooltip,
            egui::Id::new(id_salt),
        ))
        .with_clip_rect(screen);
    let job = build_resize_hud_layout_job(text, primary_fg, secondary_fg);
    let galley = painter.layout_job(job);
    let cursor = ctx.pointer_interact_pos().unwrap_or(anchor);
    let hud_rect = compute_resize_hud_rect(cursor, galley.size(), screen);
    let corner = egui::CornerRadius::same(crate::tokens::surface::PILL_R);
    let shadow = ui_kit::card_shadow(pal, 8, 2);
    if shadow != egui::epaint::Shadow::NONE {
        painter.add(shadow.as_shape(hud_rect, corner));
    }
    painter.rect(
        hud_rect,
        corner,
        bg_fill,
        border_stroke,
        egui::StrokeKind::Inside,
    );
    let text_pos = egui::pos2(
        hud_rect.left() + RESIZE_HUD_PAD.x * 0.5,
        hud_rect.center().y - galley.size().y * 0.5,
    );
    painter.galley(text_pos, galley, primary_fg);
}

/// 拖拽选区/行号/列标/填充柄实时计数 HUD 胶囊的固定 Tooltip 层 ID。
pub(crate) const SELECTION_DRAG_HUD_ID: &str = "selection_drag_count_hud";

/// 拖拽选区实时计数 HUD 的语义形态（单元格框选、整行、整列、填充扩展、填充回拖清除）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SelectionDragHudKind {
    Cells {
        rows: u32,
        cols: u32,
        visible_rows: u32,
        visible_cols: u32,
        deselect: bool,
    },
    WholeRows {
        rows: u32,
        visible_rows: u32,
        deselect: bool,
    },
    WholeCols {
        cols: u32,
        visible_cols: u32,
        deselect: bool,
    },
    FillExpand {
        vertical: bool,
        total_rows: u32,
        total_cols: u32,
        added: u32,
        visible_rows: u32,
        visible_cols: u32,
    },
    FillClear {
        vertical: bool,
        cleared: u32,
        remaining: u32,
    },
}

/// 统计闭区间 `[lo, hi]` 内的可见行/列数（基于有序合并段 `Axis::spans()`，复杂度 O(log S + 命中段数)）。
pub(crate) fn axis_visible_count(axis: &sheetcore::layout::Axis, lo: u32, hi: u32) -> u32 {
    if lo > hi {
        return 0;
    }
    let total = hi - lo + 1;
    let default_hidden = axis.default_size() <= 0.0;
    let spans = axis.spans();
    let idx = spans.partition_point(|s| s.end < lo);
    let mut override_count = 0u32;
    for span in &spans[idx..] {
        if span.start > hi {
            break;
        }
        if (span.size <= 0.0) != default_hidden {
            let a = span.start.max(lo);
            let b = span.end.min(hi);
            override_count += b - a + 1;
        }
    }
    if default_hidden {
        override_count
    } else {
        total - override_count
    }
}

/// 带每轴轻量缓存的可见行/列计数：无隐藏项的表（含大量自定义行高）直接 O(1) 返回总跨度，
/// 鼠标静止停留在同一行/列时命中范围缓存避免重复扫描段表。
pub(crate) fn cached_axis_visible_count(
    ctx: &egui::Context,
    axis: &sheetcore::layout::Axis,
    lo: u32,
    hi: u32,
    cache_salt: &'static str,
) -> u32 {
    if lo > hi {
        return 0;
    }
    let total = hi - lo + 1;
    let zrev = axis.zero_size_revision();
    let has_hidden_id = egui::Id::new((cache_salt, "has_hidden"));
    let has_hidden = match ctx.data(|d| d.get_temp::<(u64, bool)>(has_hidden_id)) {
        Some((rev, flag)) if rev == zrev => flag,
        _ => {
            let flag =
                axis.default_size() <= 0.0 || axis.spans().iter().any(|s| s.size <= 0.0);
            ctx.data_mut(|d| d.insert_temp(has_hidden_id, (zrev, flag)));
            flag
        }
    };
    if !has_hidden {
        return total;
    }
    let range_id = egui::Id::new((cache_salt, "range"));
    if let Some((rev, c_lo, c_hi, vis)) =
        ctx.data(|d| d.get_temp::<(u64, u32, u32, u32)>(range_id))
        && rev == zrev
        && c_lo == lo
        && c_hi == hi
    {
        return vis;
    }
    let vis = axis_visible_count(axis, lo, hi);
    ctx.data_mut(|d| d.insert_temp(range_id, (zrev, lo, hi, vis)));
    vis
}

/// 按显式语言标志格式化拖拽选区/填充柄计数 HUD 胶囊文案（便于确定性双语测试）。
pub(crate) fn format_selection_drag_hud_lang(kind: SelectionDragHudKind, en: bool) -> String {
    match kind {
        SelectionDragHudKind::Cells {
            rows,
            cols,
            visible_rows,
            visible_cols,
            deselect,
        } => {
            let base = if en {
                if deselect {
                    format!("Deselect {rows}R × {cols}C")
                } else {
                    format!("{rows}R × {cols}C")
                }
            } else if deselect {
                format!("取消 {rows} 行 × {cols} 列")
            } else {
                format!("{rows} 行 × {cols} 列")
            };
            let hidden_r = visible_rows < rows;
            let hidden_c = visible_cols < cols;
            match (hidden_r, hidden_c) {
                (true, true) if en => format!("{base} · {visible_rows}R × {visible_cols}C visible"),
                (true, true) => format!("{base} · 可见 {visible_rows} 行 × {visible_cols} 列"),
                (true, false) if en => format!("{base} · {visible_rows}R visible"),
                (true, false) => format!("{base} · 可见 {visible_rows} 行"),
                (false, true) if en => format!("{base} · {visible_cols}C visible"),
                (false, true) => format!("{base} · 可见 {visible_cols} 列"),
                (false, false) => base,
            }
        }
        SelectionDragHudKind::WholeRows {
            rows,
            visible_rows,
            deselect,
        } => {
            let base = if en {
                if deselect {
                    format!("Deselect {rows}R")
                } else {
                    format!("{rows}R")
                }
            } else if deselect {
                format!("取消 {rows} 行")
            } else {
                format!("{rows} 行")
            };
            if visible_rows < rows {
                if en {
                    format!("{base} · {visible_rows}R visible")
                } else {
                    format!("{base} · 可见 {visible_rows} 行")
                }
            } else {
                base
            }
        }
        SelectionDragHudKind::WholeCols {
            cols,
            visible_cols,
            deselect,
        } => {
            let base = if en {
                if deselect {
                    format!("Deselect {cols}C")
                } else {
                    format!("{cols}C")
                }
            } else if deselect {
                format!("取消 {cols} 列")
            } else {
                format!("{cols} 列")
            };
            if visible_cols < cols {
                if en {
                    format!("{base} · {visible_cols}C visible")
                } else {
                    format!("{base} · 可见 {visible_cols} 列")
                }
            } else {
                base
            }
        }
        SelectionDragHudKind::FillExpand {
            vertical,
            total_rows,
            total_cols,
            added,
            visible_rows,
            visible_cols,
        } => {
            let base = if en {
                format!("{total_rows}R × {total_cols}C")
            } else {
                format!("{total_rows} 行 × {total_cols} 列")
            };
            let delta = if vertical {
                if en {
                    format!("+{added}R")
                } else {
                    format!("+{added} 行")
                }
            } else if en {
                format!("+{added}C")
            } else {
                format!("+{added} 列")
            };
            if vertical && visible_rows < total_rows {
                if en {
                    format!("{base} · {delta}, {visible_rows}R visible")
                } else {
                    format!("{base} · {delta}，可见 {visible_rows} 行")
                }
            } else if !vertical && visible_cols < total_cols {
                if en {
                    format!("{base} · {delta}, {visible_cols}C visible")
                } else {
                    format!("{base} · {delta}，可见 {visible_cols} 列")
                }
            } else {
                format!("{base} · {delta}")
            }
        }
        SelectionDragHudKind::FillClear {
            vertical,
            cleared,
            remaining,
        } => {
            if vertical {
                if en {
                    format!("Clear {cleared}R · {remaining}R left")
                } else {
                    format!("清除 {cleared} 行 · 剩余 {remaining} 行")
                }
            } else if en {
                format!("Clear {cleared}C · {remaining}C left")
            } else {
                format!("清除 {cleared} 列 · 剩余 {remaining} 列")
            }
        }
    }
}

/// 格式化名称框在拖拽选区期间展示的紧凑行列维度（如 `21行 × 1列` / `21行` / `21R × 1C`）。
pub(crate) fn format_name_box_drag_dim_lang(
    rows: u32,
    cols: u32,
    whole_rows: bool,
    whole_cols: bool,
    en: bool,
) -> String {
    if whole_rows {
        if en { format!("{rows}R") } else { format!("{rows}行") }
    } else if whole_cols {
        if en { format!("{cols}C") } else { format!("{cols}列") }
    } else if en {
        format!("{rows}R × {cols}C")
    } else {
        format!("{rows}行 × {cols}列")
    }
}

pub(crate) fn format_name_box_drag_dim(
    rows: u32,
    cols: u32,
    whole_rows: bool,
    whole_cols: bool,
) -> String {
    format_name_box_drag_dim_lang(rows, cols, whole_rows, whole_cols, crate::i18n::is_en())
}

/// 在光标旁绘制实时选区计数 HUD 胶囊（复用列宽/行高与图形拖拽的等宽数字深色胶囊样式）。
pub(super) fn paint_selection_drag_hud(
    ctx: &egui::Context,
    anchor: egui::Pos2,
    kind: SelectionDragHudKind,
) {
    let text = format_selection_drag_hud_lang(kind, crate::i18n::is_en());
    paint_resize_hud_capsule(ctx, SELECTION_DRAG_HUD_ID, anchor, &text);
}

pub(super) fn paint_header_tooltip_pill(ctx: &egui::Context, id_salt: &'static str, anchor: egui::Pos2, text: &str) {
    if id_salt == "header_drag_size_tooltip" {
        paint_resize_hud_capsule(ctx, id_salt, anchor, text);
        return;
    }
    let screen = ctx.screen_rect().shrink(6.0);
    let pos = egui::pos2(
        anchor.x.clamp(screen.left(), (screen.right() - 240.0).max(screen.left())),
        anchor.y.clamp(screen.top(), (screen.bottom() - 32.0).max(screen.top())),
    );
    egui::Area::new(egui::Id::new(id_salt))
        .order(egui::Order::Tooltip)
        .interactable(false)
        .movable(false)
        .fixed_pos(pos)
        .show(ctx, |ui| {
            let pal = theme::palette();
            ui_kit::popup_frame(ui.style())
                .inner_margin(egui::Margin::symmetric(8, 4))
                .show(ui, |ui| {
                    ui.label(egui::RichText::new(text).size(11.0).color(pal.text));
                });
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_filter_arrow_opens_exact_header_in_body_and_frozen_panes() {
        let _env = crate::test_env::TestEnv::new("multi-table-header-hit");
        for freeze in [None, Some((1, 1))] {
            let ctx = egui::Context::default();
            let mut app = SheetApp::new_with_context(&ctx, None);
            let sh = app.wb.sheet_mut(0);
            sh.freeze = freeze;
            // The four buttons share rows or columns in different quadrants.
            let ranges = [(0, 0, 2, 0), (0, 2, 2, 2), (4, 0, 6, 0), (4, 2, 6, 2)];
            for (idx, &(r, c, end, last)) in ranges.iter().enumerate() {
                sh.tables.push(sheetcore::table::Table {
                    name: format!("Table{idx}"),
                    range: (r, c, end, last),
                    columns: vec!["Key".into()],
                    filter: Some(Box::new(sheetcore::sort_filter::Filter::new(r, c, end, last))),
                    ..Default::default()
                });
                sh.set(r, c, Cell { value: Value::Text("Key".into()), formula: None });
                sh.set(r + 1, c, Cell { value: Value::Text(format!("value{idx}").into()), formula: None });
            }
            let frame = |app: &mut SheetApp, events| {
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800., 600.))),
                    events,
                    ..Default::default()
                };
                let _ = ctx.run(input, |ctx| {
                    egui::CentralPanel::default().frame(egui::Frame::NONE)
                        .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
                });
            };
            frame(&mut app, vec![]);
            let (cols, rows) = app.view_axes();
            for (idx, &range) in ranges.iter().enumerate() {
                let (r, c, _, _) = range;
                let pos = egui::pos2(HEAD_W + cols.pos(c + 1) - 8., HEAD_H + rows.pos(r) + rows.size(r) / 2.);
                for pressed in [true, false] {
                    frame(&mut app, vec![egui::Event::PointerMoved(pos), egui::Event::PointerButton {
                        pos, pressed, button: egui::PointerButton::Primary, modifiers: Default::default(),
                    }]);
                }
                let popup = app.dialogs.data.filter_popup.take().expect("clicked filter arrow");
                assert_eq!(popup.source.3, range, "{freeze:?}");
                assert!(popup.list.items.contains(&(format!("value{idx}"), true)));
            }
        }
    }

    #[test]
    fn outline_group_and_level_share_undo_protection_and_manual_visibility() {
        let _env = crate::test_env::TestEnv::new("outline_history");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        let sh = app.wb.sheet_mut(0);
        sh.row_levels.insert(1, 1);
        sh.row_levels.insert(2, 2);
        sh.hidden_rows_user.insert(2);
        sh.hidden_rows_user.insert(8);
        app.toggle_outline_group(true, 1, 2);
        assert!(app.wb.sheet(0).hidden_rows_user.contains(&1));
        app.do_undo(false);
        assert!(!app.wb.sheet(0).hidden_rows_user.contains(&1));
        assert!(app.wb.sheet(0).hidden_rows_user.contains(&2));
        app.set_outline_level(true, 3);
        assert!(!app.wb.sheet(0).hidden_rows_user.contains(&2));
        assert!(app.wb.sheet(0).hidden_rows_user.contains(&8));
        app.do_undo(false);
        assert!(app.wb.sheet(0).hidden_rows_user.contains(&2));
        app.wb.sheet_mut(0).protection = Some(sheetcore::protection::SheetProtection {
            sheet: true,
            ..Default::default()
        });
        app.toggle_outline_group(true, 1, 2);
        assert!(!app.wb.sheet(0).hidden_rows_user.contains(&1));
    }

    #[test]
    fn outline_metrics_and_span_geometry_cover_right_left_nested_frozen_and_collapsed() {
        let mut sh = sheetcore::model::Sheet::new("Outline");
        let empty = OutlineGroups::from_sheet(&sh);
        assert_eq!(OutlineMetrics::from_sheet(true, true, &empty), OutlineMetrics::default());

        // 组合列 I..=L（8..=11，汇总列默认在右侧 M=12）
        for c in 8..=11 {
            sh.col_levels.insert(c, 1);
        }
        let one_lv = OutlineGroups::from_sheet(&sh);
        let m1 = OutlineMetrics::from_sheet(true, true, &one_lv);
        assert_eq!(m1.col_levels, 1);
        assert_eq!(m1.row_levels, 0);
        assert!((m1.col_gutter_h - (2.0 * OUTLINE_TRACK + OUTLINE_PAD)).abs() < 0.01);
        assert_eq!(m1.row_gutter_w, 0.0);
        // 关闭分级符号或隐藏标题时，大纲区自动归零
        assert_eq!(OutlineMetrics::from_sheet(true, false, &one_lv), OutlineMetrics::default());
        assert_eq!(OutlineMetrics::from_sheet(false, true, &one_lv), OutlineMetrics::default());

        let cols = sheetcore::layout::Axis::new(72.0);
        let origin_x = 29.0;
        let pos_of = |c: u32| origin_x + cols.pos(c);
        let size_of = |c: u32| cols.size(c);

        // 1) 右侧汇总列（默认）：括号从 I 左侧 +4px 连到 M 按钮左沿，按钮居中于 M
        let right_span = compute_outline_group_span(
            8, 11, true, 16_383, false, 0, 16_383, origin_x, 1200.0, pos_of, size_of,
        );
        let expected_m_center = origin_x + 12.0 * 72.0 + 36.0;
        assert_eq!(right_span.cap_pos, Some(origin_x + 8.0 * 72.0 + 4.0));
        assert_eq!(right_span.btn_center, Some(expected_m_center));
        assert_eq!(
            right_span.line,
            Some((origin_x + 8.0 * 72.0 + 4.0, expected_m_center - OUTLINE_BTN * 0.5))
        );

        // 2) 左侧汇总列：按钮居中于 H(7)，括号从 H 按钮右沿连到 L(11) 右侧 -4px
        let left_span = compute_outline_group_span(
            8, 11, false, 16_383, false, 0, 16_383, origin_x, 1200.0, pos_of, size_of,
        );
        let expected_h_center = origin_x + 7.0 * 72.0 + 36.0;
        assert_eq!(left_span.btn_center, Some(expected_h_center));
        assert_eq!(left_span.cap_pos, Some(origin_x + 12.0 * 72.0 - 4.0));
        assert_eq!(
            left_span.line,
            Some((expected_h_center + OUTLINE_BTN * 0.5, origin_x + 12.0 * 72.0 - 4.0))
        );

        // 3) 折叠态：不画明细括号线，仅保留 M 上方的 [+] 按钮
        let collapsed = compute_outline_group_span(
            8, 11, true, 16_383, true, 0, 16_383, origin_x, 1200.0, pos_of, size_of,
        );
        assert_eq!(collapsed.line, None);
        assert_eq!(collapsed.cap_pos, None);
        assert_eq!(collapsed.btn_center, Some(expected_m_center));

        // 4) 横向滚动：M 滚出右视口时仍能看到 I..L 的起点折钩与延伸横线；I 滚出左视口时横线无缝贴左边界连到 M
        let clip_right_cut = origin_x + 11.0 * 72.0;
        let scrolled_left = compute_outline_group_span(
            8, 11, true, 16_383, false, 0, 16_383, origin_x, clip_right_cut, pos_of, size_of,
        );
        assert_eq!(scrolled_left.btn_center, None);
        assert_eq!(scrolled_left.cap_pos, Some(origin_x + 8.0 * 72.0 + 4.0));
        assert_eq!(scrolled_left.line, Some((origin_x + 8.0 * 72.0 + 4.0, clip_right_cut)));

        let clip_left_cut = origin_x + 9.5 * 72.0;
        let scrolled_right = compute_outline_group_span(
            8, 11, true, 16_383, false, 0, 16_383, clip_left_cut, 1200.0, pos_of, size_of,
        );
        assert_eq!(scrolled_right.cap_pos, None);
        assert_eq!(scrolled_right.btn_center, Some(expected_m_center));
        assert_eq!(scrolled_right.line, Some((clip_left_cut, expected_m_center - OUTLINE_BTN * 0.5)));

        // 5) 跨冻结窗格（冻结到第 10 列 K）：冻结侧画到分割线，正文侧从分割线无缝连到 M 按钮
        let freeze_x = origin_x + 10.0 * 72.0;
        let frozen_part = compute_outline_group_span(
            8, 11, true, 16_383, false, 0, 9, origin_x, freeze_x, pos_of, size_of,
        );
        assert_eq!(frozen_part.btn_center, None);
        assert_eq!(frozen_part.cap_pos, Some(origin_x + 8.0 * 72.0 + 4.0));
        assert_eq!(frozen_part.line, Some((origin_x + 8.0 * 72.0 + 4.0, freeze_x)));
        let body_part = compute_outline_group_span(
            8, 11, true, 16_383, false, 10, 16_383, freeze_x, 1200.0, pos_of, size_of,
        );
        assert_eq!(body_part.cap_pos, None);
        assert_eq!(body_part.btn_center, Some(expected_m_center));
        assert_eq!(body_part.line, Some((freeze_x, expected_m_center - OUTLINE_BTN * 0.5)));

        // 6) 嵌套分组（J..=K 为第 2 级）：L(11) 是内层汇总列，轨道 2 有内层按钮，不应与外层圆点重叠
        sh.col_levels.insert(9, 2);
        sh.col_levels.insert(10, 2);
        let nested = OutlineGroups::from_sheet(&sh);
        assert_eq!(nested.max_col_level(), 2);
        assert!(nested.has_col_button_at(11, 2, true), "L(11) 应承载 J:K 第 2 级汇总按钮");
        assert!(!nested.has_col_button_at(8, 2, true), "I(8) 轨道 2 应画成员圆点");
    }

    #[test]
    fn outline_gutter_ui_handles_button_bracket_level_clicks_and_isolates_headers() {
        let _env = crate::test_env::TestEnv::new("outline_gutter_ui");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);

        let run_frame = |app: &mut SheetApp, events: Vec<egui::Event>| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1200.0, 600.0),
                )),
                events,
                ..Default::default()
            };
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
            });
        };
        let click_at = |app: &mut SheetApp, p: egui::Pos2| {
            let btn = |pressed: bool| egui::Event::PointerButton {
                pos: p,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::default(),
            };
            run_frame(app, vec![egui::Event::PointerMoved(p), btn(true)]);
            run_frame(app, vec![egui::Event::PointerMoved(p), btn(false)]);
        };

        // 先组合内层 J:K，再组合外层 I:L，验证逐列 +1 正确形成嵌套且取消组合精确逆转
        app.sel = (0, 9);
        app.sel_end = (1_048_575, 10);
        app.group_selection();
        app.sel = (0, 8);
        app.sel_end = (1_048_575, 11);
        app.group_selection();
        assert_eq!(app.wb.sheet(0).col_levels.get(&8), Some(&1));
        assert_eq!(app.wb.sheet(0).col_levels.get(&9), Some(&2));
        assert_eq!(app.wb.sheet(0).col_levels.get(&10), Some(&2));
        assert_eq!(app.wb.sheet(0).col_levels.get(&11), Some(&1));
        // 取消 J:K 一级，回到单层 I:L 组合
        app.sel = (0, 9);
        app.sel_end = (1_048_575, 10);
        app.ungroup_selection();
        for c in 8..=11 {
            assert_eq!(app.wb.sheet(0).col_levels.get(&c), Some(&1));
        }

        // 光标先落到 A1，首帧渲染建立大纲布局
        app.sel = (0, 0);
        app.sel_end = (0, 0);
        run_frame(&mut app, vec![]);

        let outline = app.outline_groups();
        let m = OutlineMetrics::from_sheet(true, true, &outline);
        let col_w = app.wb.sheet(0).cols.size(0);
        let head_w = HEAD_W;
        let track1_y = m.col_track_y(0.0, 1);
        let track2_y = m.col_track_y(0.0, 2);

        // 1) 点击 M(12) 上方的 [-] 按钮 -> 收起 I..=L 且不改选区到 M 列
        let m_btn = egui::pos2(head_w + 12.0 * col_w + col_w * 0.5, track1_y);
        click_at(&mut app, m_btn);
        assert!((8..=11).all(|c| app.wb.sheet(0).hidden_cols.contains(&c)), "点击 [-] 应隐藏 I..=L");
        assert_eq!(app.sel_rect(), (0, 0, 0, 0), "点击大纲按钮不应误选中列头");

        // 2) 再次点击折叠后位置上的 [+] 按钮（I..=L 已隐藏，M 列紧接 H(7) 右侧） -> 展开 I..=L
        let m_btn_collapsed = egui::pos2(head_w + 8.0 * col_w + col_w * 0.5, track1_y);
        click_at(&mut app, m_btn_collapsed);
        assert!((8..=11).all(|c| !app.wb.sheet(0).hidden_cols.contains(&c)), "点击 [+] 应展开 I..=L");
        assert_eq!(app.sel_rect(), (0, 0, 0, 0));

        // 3) 点击 J(9) 上方的横向括号连线 -> 直接收起 I..=L 且不选中 J 列
        let bracket_pt = egui::pos2(head_w + 9.0 * col_w + col_w * 0.5, track1_y);
        click_at(&mut app, bracket_pt);
        assert!((8..=11).all(|c| app.wb.sheet(0).hidden_cols.contains(&c)), "点击括号连线应能折叠该列组合");
        assert_eq!(app.sel_rect(), (0, 0, 0, 0), "点击大纲括号线不得穿透到列标选中整列");

        // 4) 点击左上角列分级按钮 [2] -> 展开全部列，且不得误触发全选
        let lvl2_btn = egui::pos2(head_w * 0.5, track2_y);
        click_at(&mut app, lvl2_btn);
        assert!((8..=11).all(|c| !app.wb.sheet(0).hidden_cols.contains(&c)), "点击 [2] 应展开所有列");
        assert_eq!(app.sel_rect(), (0, 0, 0, 0), "点击分级级别按钮不得误触发全选");

        // 5) 点击实际列标带上的 J(9) -> 正常选中整列 J
        let col_hdr_j = egui::pos2(head_w + 9.0 * col_w + col_w * 0.5, m.col_gutter_h + HEAD_H * 0.5);
        click_at(&mut app, col_hdr_j);
        assert_eq!(app.sel_rect(), (0, 9, 1_048_575, 9), "点击纯列标带仍应正常选中整列 J");

        // 6) 点击全选角标（位于大纲区下方、列标左侧）-> 正常选中全表
        let select_all = egui::pos2(head_w * 0.5, m.col_gutter_h + HEAD_H * 0.5);
        click_at(&mut app, select_all);
        assert_eq!(app.sel_rect(), (0, 0, 1_048_575, 16_383), "点击全选角标仍应选中全表");

        // 7) 行分级大纲轨道：组合第 2~4 行（索引 1..=3），点击左侧纵向括号线折叠，点击 [2] 展开
        app.sel = (1, 0);
        app.sel_end = (3, 0);
        app.group_selection();
        app.sel = (0, 0);
        app.sel_end = (0, 0);
        run_frame(&mut app, vec![]);
        let outline2 = app.outline_groups();
        let m2 = OutlineMetrics::from_sheet(true, true, &outline2);
        let hh = m2.col_gutter_h + HEAD_H;
        let row_h = app.wb.sheet(0).rows.size(0);
        let row_bracket_pt = egui::pos2(m2.row_track_x(0.0, 1), hh + 2.0 * row_h + row_h * 0.5);
        click_at(&mut app, row_bracket_pt);
        assert!((1..=3).all(|r| app.wb.sheet(0).hidden_rows_user.contains(&r)), "点击行大纲括号线应折叠第 2~4 行");
        assert_eq!(app.sel_rect(), (0, 0, 0, 0), "点击行大纲轨道不得误选中行头");
        let row_lvl2_btn = egui::pos2(m2.row_track_x(0.0, 2), m2.col_gutter_h + HEAD_H * 0.5);
        click_at(&mut app, row_lvl2_btn);
        assert!((1..=3).all(|r| !app.wb.sheet(0).hidden_rows_user.contains(&r)), "点击行级别 [2] 应展开第 2~4 行");
    }

    #[test]
    fn outline_visible_binary_search_matches_full_scan_and_dedups_click_hit() {
        let mut sh = sheetcore::model::Sheet::new("OutlineBinSearch");
        // 构造跨 1..=7 级嵌套的大规模行大纲（含第 0 行、大行号与 MAX_ROWS-1 边界）
        for blk in 0..400u32 {
            let base = blk * 40;
            for lv in 1..=7u8 {
                let off = u32::from(lv - 1) * 2;
                let end = base + 34 - off;
                for r in (base + off)..=end {
                    let e = sh.row_levels.entry(r).or_insert(0);
                    *e = (*e).max(lv);
                }
            }
        }
        sh.row_levels.insert(sheetcore::sync::MAX_ROWS - 2, 1);
        sh.row_levels.insert(sheetcore::sync::MAX_ROWS - 1, 1);

        // 对称构造跨 1..=7 级嵌套的列大纲（含 0 列与 MAX_COLS-1 边界）
        for blk in 0..120u32 {
            let base = blk * 40;
            for lv in 1..=7u8 {
                let off = u32::from(lv - 1) * 2;
                let end = base + 34 - off;
                for c in (base + off)..=end {
                    let e = sh.col_levels.entry(c).or_insert(0);
                    *e = (*e).max(lv);
                }
            }
        }
        sh.col_levels.insert(sheetcore::sync::MAX_COLS - 2, 1);
        sh.col_levels.insert(sheetcore::sync::MAX_COLS - 1, 1);

        let outline = OutlineGroups::from_sheet(&sh);
        assert_eq!(outline.max_row_level(), 7);
        assert_eq!(outline.max_col_level(), 7);
        assert!(outline.rows.len() > 2_500);
        assert!(outline.cols.len() > 800);

        let brute_filter = |all: &[(u32, u32, u8)], vis_min: u32, vis_max: u32, summary_after: bool, max_idx: u32| -> Vec<(u32, u32, u8)> {
            if vis_min > vis_max {
                return Vec::new();
            }
            all.iter()
                .copied()
                .filter(|&(gs, ge, _)| {
                    let sum_idx = if summary_after {
                        ge.saturating_add(1).min(max_idx)
                    } else {
                        gs.saturating_sub(1)
                    };
                    !((ge < vis_min || gs > vis_max) && (sum_idx < vis_min || sum_idx > vis_max))
                })
                .collect()
        };

        let row_windows = [
            (0, 5),                                                  // 冻结区窗口
            (35, 35),                                                // 仅命中汇总行 ge+1 的边界
            (39, 39),                                                // 仅命中下一组 gs-1 的边界
            (8_000, 8_060),                                          // 中段正文窗口
            (15_960, 16_010),                                        // 尾段边界
            (sheetcore::sync::MAX_ROWS - 3, sheetcore::sync::MAX_ROWS - 1), // 最大行边界
            (500_000, 500_050),                                      // 空区间
            (100, 50),                                               // 反转空窗口
        ];
        for summary_below in [true, false] {
            for &(vmin, vmax) in &row_windows {
                let want = brute_filter(&outline.rows, vmin, vmax, summary_below, sheetcore::sync::MAX_ROWS - 1);
                let got: Vec<_> = outline.visible_rows(vmin, vmax, summary_below).collect();
                assert_eq!(got, want, "行大纲正向二分结果与全量扫描不等价: below={summary_below} win={vmin}..={vmax}");
                let mut want_rev = want;
                want_rev.reverse();
                let got_rev: Vec<_> = outline.visible_rows_rev(vmin, vmax, summary_below).collect();
                assert_eq!(got_rev, want_rev, "行大纲倒序二分结果（深层优先）与全量扫描不等价: below={summary_below} win={vmin}..={vmax}");
            }
        }

        let col_windows = [
            (0, 4),
            (35, 35),
            (39, 39),
            (2_000, 2_040),
            (sheetcore::sync::MAX_COLS - 3, sheetcore::sync::MAX_COLS - 1),
            (10_000, 10_020),
            (20, 10),
        ];
        for summary_right in [true, false] {
            for &(vmin, vmax) in &col_windows {
                let want = brute_filter(&outline.cols, vmin, vmax, summary_right, sheetcore::sync::MAX_COLS - 1);
                let got: Vec<_> = outline.visible_cols(vmin, vmax, summary_right).collect();
                assert_eq!(got, want, "列大纲正向二分结果与全量扫描不等价: right={summary_right} win={vmin}..={vmax}");
                let mut want_rev = want;
                want_rev.reverse();
                let got_rev: Vec<_> = outline.visible_cols_rev(vmin, vmax, summary_right).collect();
                assert_eq!(got_rev, want_rev, "列大纲倒序二分结果与全量扫描不等价: right={summary_right} win={vmin}..={vmax}");
            }
        }

        // 点击帧命中去重：同坐标 hover + click 仅调用一次 test_hit（含命中与未命中两种情况）
        let pt = egui::pos2(12.0, 88.0);
        let mut calls = 0usize;
        let (hov, clk) = resolve_outline_hover_and_click(Some(pt), Some(pt), |_| {
            calls += 1;
            Some((1u32, 5u32, 2u8, false))
        });
        assert_eq!(calls, 1, "同坐标 hover+click 命中时应仅执行一次命中测试");
        assert_eq!(hov, Some((pt, (1, 5, 2, false))));
        assert_eq!(clk, Some((1, 5, 2, false)));

        let mut miss_calls = 0usize;
        let (hov_m, clk_m) = resolve_outline_hover_and_click::<u32>(Some(pt), Some(pt), |_| {
            miss_calls += 1;
            None
        });
        assert_eq!(miss_calls, 1, "同坐标 hover+click 未命中时也应仅执行一次命中测试");
        assert_eq!(hov_m, None);
        assert_eq!(clk_m, None);

        // 仅 click 无 hover（如 dumping 模式）仍正常命中；异坐标 hover+click 分别测试
        let mut click_only_calls = 0usize;
        let (hov_c, clk_c) = resolve_outline_hover_and_click(None, Some(pt), |_| {
            click_only_calls += 1;
            Some(42u32)
        });
        assert_eq!(click_only_calls, 1);
        assert_eq!(hov_c, None);
        assert_eq!(clk_c, Some(42));

        let pt2 = egui::pos2(24.0, 120.0);
        let mut diff_calls = 0usize;
        let (hov_d, clk_d) = resolve_outline_hover_and_click(Some(pt), Some(pt2), |p| {
            diff_calls += 1;
            Some(p.x as i32)
        });
        assert_eq!(diff_calls, 2);
        assert_eq!(hov_d, Some((pt, 12)));
        assert_eq!(clk_d, Some(24));
    }

    #[test]
    fn hidden_header_gaps_cover_leading_middle_trailing_and_scrolled() {
        let mut cols = sheetcore::layout::Axis::new(72.0);
        cols.hide_many([0, 2, 3, 4]);
        cols.hide_ranges(&[(6, 16_383)]);
        let visible: Vec<u32> = cols.visible_indices(0..16_384).collect();
        assert_eq!(visible, vec![1, 5]);
        let gaps = collect_hidden_header_gaps(
            &cols,
            &visible,
            |c| 29.0 + cols.pos(c),
            29.0,
            800.0,
            0,
            16_383,
            1.0,
        );
        assert_eq!(gaps.len(), 3, "应检出首列、中间区间、末尾区间 3 处隐藏缝隙：{gaps:?}");
        assert_eq!((gaps[0].start, gaps[0].end, gaps[0].leading, gaps[0].trailing), (0, 0, true, false));
        assert!((gaps[0].pos - 29.0).abs() < 0.01);
        assert_eq!((gaps[1].start, gaps[1].end, gaps[1].leading, gaps[1].trailing), (2, 4, false, false));
        assert!((gaps[1].pos - 101.0).abs() < 0.01);
        assert_eq!((gaps[2].start, gaps[2].end, gaps[2].leading, gaps[2].trailing), (6, 16_383, false, true));
        assert!((gaps[2].pos - 173.0).abs() < 0.01);

        // 滚过中间隐藏缝隙（第 5 列向左滚出 20px），不应在视口内误画隐藏标记
        let scrolled = collect_hidden_header_gaps(
            &cols,
            &[5],
            |c| 29.0 + cols.pos(c) - 92.0,
            29.0,
            800.0,
            0,
            16_383,
            1.0,
        );
        assert_eq!(scrolled.len(), 1);
        assert_eq!((scrolled[0].start, scrolled[0].end, scrolled[0].trailing), (6, 16_383, true));
    }

    #[test]
    fn hidden_header_hit_test_separates_left_resize_from_hidden_gap_and_narrow_neighbors() {
        let mut cols = sheetcore::layout::Axis::new(72.0);
        cols.hide_many([1]);
        cols.set(2, 6.0);
        let rows = sheetcore::layout::Axis::new(18.0);
        let rect = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(800.0, 600.0));
        let view = GridViewport::new(
            rect,
            egui::vec2(29.0, 19.0),
            egui::pos2(29.0, 19.0),
            (&cols, &rows),
            (0, 0),
            egui::vec2(0.0, 0.0),
            egui::vec2(0.0, 0.0),
            false,
            None,
            1.0,
        );
        let visible: Vec<u32> = cols.visible_indices(0..10).collect();
        let gaps = collect_hidden_header_gaps(
            &cols,
            &visible,
            |c| view.x.body(c),
            29.0,
            800.0,
            0,
            16_383,
            1.0,
        );
        assert_eq!(gaps.len(), 1);
        let edge = 29.0 + 72.0; // 101.0
        assert_eq!(
            hit_header_divider(edge - 3.0, &gaps, &view.x, 29.0, 3.5),
            Some(HeaderDividerHit::ResizeVisible { index: 0, edge })
        );
        assert_eq!(
            hit_header_divider(edge + 1.0, &gaps, &view.x, 29.0, 3.5),
            Some(HeaderDividerHit::HiddenGap(gaps[0]))
        );
        // 紧邻 6px 窄列 C 的右边界（107.0）不能被左侧隐藏双线吞掉
        assert_eq!(
            hit_header_divider(edge + 6.0, &gaps, &view.x, 29.0, 3.5),
            Some(HeaderDividerHit::ResizeVisible {
                index: 2,
                edge: edge + 6.0,
            })
        );

        // 冻结 A、B 两列且隐藏 B 列时，冻结区末尾双线贴着 clip_max（body_x）向内偏移，仍可精准命中
        let frozen_gaps = collect_hidden_header_gaps(
            &cols,
            &[0],
            |c| 29.0 + cols.pos(c),
            29.0,
            edge,
            0,
            1,
            1.0,
        );
        assert_eq!(frozen_gaps.len(), 1);
        assert!(frozen_gaps[0].trailing_clamped);
        assert_eq!(
            hit_header_divider(edge - 2.5, &frozen_gaps, &view.x, 29.0, 3.5),
            Some(HeaderDividerHit::HiddenGap(frozen_gaps[0]))
        );
    }

    #[test]
    fn hidden_header_gap_tooltip_and_drag_target_distinguish_manual_and_filter_rows() {
        let mut sh = sheetcore::Sheet::new("Sheet1");
        sh.hidden_cols.insert_range(1, 3);
        let col_gap = HiddenHeaderGap {
            pos: 101.0,
            start: 1,
            end: 3,
            leading: false,
            trailing: false,
            trailing_clamped: false,
            prev_size: 72.0,
            next_size: 72.0,
        };
        assert_eq!(
            format_hidden_gap_tooltip(&sh, true, col_gap),
            "已隐藏 B–D 列（共 3 列，向右拖动或双击展开）"
        );
        assert_eq!(expand_drag_target_in_gap(&sh, true, col_gap), Some(3));
        let trailing_col_gap = HiddenHeaderGap { trailing: true, ..col_gap };
        assert_eq!(expand_drag_target_in_gap(&sh, true, trailing_col_gap), Some(1));

        sh.hidden_rows.insert_range(2, 4);
        let row_gap = HiddenHeaderGap {
            pos: 55.0,
            start: 2,
            end: 4,
            leading: false,
            trailing: false,
            trailing_clamped: false,
            prev_size: 18.0,
            next_size: 18.0,
        };
        assert_eq!(
            format_hidden_gap_tooltip(&sh, false, row_gap),
            "筛选隐藏第 3–5 行（共 3 行，可通过筛选器恢复）"
        );
        assert_eq!(expand_drag_target_in_gap(&sh, false, row_gap), None);

        sh.hidden_rows.remove(&4);
        sh.hidden_rows_user.insert(4);
        let mixed_tip = format_hidden_gap_tooltip(&sh, false, row_gap);
        assert!(mixed_tip.contains("含筛选隐藏"), "混合隐藏提示应标注筛选：{mixed_tip}");
        assert_eq!(expand_drag_target_in_gap(&sh, false, row_gap), Some(4));
    }

    #[test]
    fn squeezed_rows_hit_header_divider_picks_nearest_edge_consistently_for_hover_and_dblclick() {
        let cols = sheetcore::layout::Axis::new(72.0);
        let mut rows = sheetcore::layout::Axis::new(18.0);
        // Row 0 = 16px (19..35), Row 1 = 8px (35..43), Row 2 = 12px (43..55)
        rows.set(0, 16.0);
        rows.set(1, 8.0);
        rows.set(2, 12.0);
        let rect = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(800.0, 600.0));
        let view = GridViewport::new(
            rect,
            egui::vec2(29.0, 19.0),
            egui::pos2(29.0, 19.0),
            (&cols, &rows),
            (0, 0),
            egui::vec2(0.0, 0.0),
            egui::vec2(0.0, 0.0),
            false,
            None,
            1.0,
        );
        let r0_edge = 19.0 + 16.0; // 35.0
        let r1_edge = r0_edge + 8.0; // 43.0
        let r2_edge = r1_edge + 12.0; // 55.0

        // 2.5px below row 0's divider (37.5) is closer to row 0's edge (dist=2.5) than row 1's edge (dist=5.5).
        // Both hover (edge_zone=4.5) and click/double-click (edge_zone=5.5) must consistently hit row 0.
        for edge_zone in [4.5_f32, 5.5_f32] {
            assert_eq!(
                hit_header_divider(r0_edge - 3.5, &[], &view.y, 19.0, edge_zone),
                Some(HeaderDividerHit::ResizeVisible { index: 0, edge: r0_edge })
            );
            assert_eq!(
                hit_header_divider(r0_edge + 2.5, &[], &view.y, 19.0, edge_zone),
                Some(HeaderDividerHit::ResizeVisible { index: 0, edge: r0_edge })
            );
            assert_eq!(
                hit_header_divider(r0_edge + 4.0, &[], &view.y, 19.0, edge_zone),
                None,
                "8px 极窄行中心应保留可点选区域而非被上下分隔线吞没 (edge_zone={edge_zone})"
            );
            assert_eq!(
                hit_header_divider(r1_edge - 2.5, &[], &view.y, 19.0, edge_zone),
                Some(HeaderDividerHit::ResizeVisible { index: 1, edge: r1_edge })
            );
            assert_eq!(
                hit_header_divider(r1_edge + 3.5, &[], &view.y, 19.0, edge_zone),
                Some(HeaderDividerHit::ResizeVisible { index: 1, edge: r1_edge })
            );
            assert_eq!(
                hit_header_divider(r2_edge - 3.5, &[], &view.y, 19.0, edge_zone),
                Some(HeaderDividerHit::ResizeVisible { index: 2, edge: r2_edge })
            );
        }
    }

    #[test]
    fn resize_hud_layout_clamps_inside_viewport_and_flips_near_edges() {
        let viewport = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(800.0, 600.0));
        let content = Vec2::new(140.0, 14.0);

        // Normal middle position sits right-below cursor
        let mid = compute_resize_hud_rect(egui::pos2(200.0, 120.0), content, viewport);
        assert_eq!(mid.left(), 200.0 + RESIZE_HUD_CURSOR_OFFSET.x);
        assert_eq!(mid.top(), 120.0 + RESIZE_HUD_CURSOR_OFFSET.y);
        assert!(mid.right() <= viewport.right() - RESIZE_HUD_VIEWPORT_MARGIN);
        assert!(mid.bottom() <= viewport.bottom() - RESIZE_HUD_VIEWPORT_MARGIN);

        // Near bottom-right corner flips cleanly to left-above cursor and stays inside viewport
        let br = compute_resize_hud_rect(egui::pos2(790.0, 590.0), content, viewport);
        assert!(br.right() <= 790.0, "HUD near right edge should flip left of cursor");
        assert!(br.bottom() <= 590.0, "HUD near bottom edge should flip above cursor");
        assert!(br.left() >= viewport.left() + RESIZE_HUD_VIEWPORT_MARGIN);
        assert!(br.top() >= viewport.top() + RESIZE_HUD_VIEWPORT_MARGIN);
        assert!(br.right() <= viewport.right() - RESIZE_HUD_VIEWPORT_MARGIN);
        assert!(br.bottom() <= viewport.bottom() - RESIZE_HUD_VIEWPORT_MARGIN);

        // Near top-left outside edge clamps inside safe viewport margin
        let tl = compute_resize_hud_rect(egui::pos2(-40.0, -40.0), content, viewport);
        assert!(tl.left() >= viewport.left() + RESIZE_HUD_VIEWPORT_MARGIN);
        assert!(tl.top() >= viewport.top() + RESIZE_HUD_VIEWPORT_MARGIN);
    }

    #[test]
    fn resize_hud_job_uses_monospace_numbers_and_renders_across_themes() {
        let light = theme::palette_for(theme::AppTheme::Light);
        let hc = theme::palette_for(theme::AppTheme::HighContrast);
        let (l_bg, _, l_fg, l_sec) = resize_hud_colors(light);
        let (hc_bg, hc_stroke, hc_fg, _) = resize_hud_colors(hc);
        assert_eq!(l_bg.a(), 232, "regular theme HUD must be sleek semi-transparent dark");
        assert_eq!(hc_bg, hc.dialog_bg, "HighContrast HUD must use opaque dialog surface");
        assert_eq!(hc_stroke.color, hc.accent);
        assert_eq!(hc_fg, hc.accent);

        let text = "宽: 14.5 字符 (121 px) · 3 列";
        let job = build_resize_hud_layout_job(text, l_fg, l_sec);
        assert_eq!(job.text, text);
        let has_mono_num = job.sections.iter().any(|s| {
            let slice = &job.text[s.byte_range.clone()];
            slice == "14.5" && s.format.font_id.family == egui::FontFamily::Monospace
        });
        let has_prop_cjk = job.sections.iter().any(|s| {
            let slice = &job.text[s.byte_range.clone()];
            slice.contains("字符") && s.format.font_id.family == egui::FontFamily::Proportional
        });
        let has_secondary_tint = job.sections.iter().any(|s| {
            let slice = &job.text[s.byte_range.clone()];
            slice.contains("列") && s.format.color == l_sec
        });
        assert!(has_mono_num, "numeric values must use tabular monospace font");
        assert!(has_prop_cjk, "CJK labels must stay proportional font");
        assert!(has_secondary_tint, "secondary suffix must use muted contrast ink");

        // Smoke-render HUD capsule across all 4 themes
        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(800.0, 600.0));
        for th in theme::AppTheme::ALL {
            theme::set_current_theme(th);
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ctx| {
                    paint_header_tooltip_pill(
                        ctx,
                        "header_drag_size_tooltip",
                        egui::pos2(300.0, 120.0),
                        text,
                    );
                },
            );
        }
        theme::set_current_theme(theme::AppTheme::Light);
    }

    #[test]
    fn selection_drag_hud_formatting_covers_bilingual_hidden_deselect_and_fill() {
        assert_eq!(
            format_selection_drag_hud_lang(
                SelectionDragHudKind::Cells {
                    rows: 21,
                    cols: 1,
                    visible_rows: 21,
                    visible_cols: 1,
                    deselect: false,
                },
                false,
            ),
            "21 行 × 1 列"
        );
        assert_eq!(
            format_selection_drag_hud_lang(
                SelectionDragHudKind::Cells {
                    rows: 21,
                    cols: 1,
                    visible_rows: 21,
                    visible_cols: 1,
                    deselect: false,
                },
                true,
            ),
            "21R × 1C"
        );
        assert_eq!(
            format_selection_drag_hud_lang(
                SelectionDragHudKind::Cells {
                    rows: 21,
                    cols: 1,
                    visible_rows: 16,
                    visible_cols: 1,
                    deselect: false,
                },
                false,
            ),
            "21 行 × 1 列 · 可见 16 行"
        );
        assert_eq!(
            format_selection_drag_hud_lang(
                SelectionDragHudKind::Cells {
                    rows: 21,
                    cols: 4,
                    visible_rows: 16,
                    visible_cols: 3,
                    deselect: false,
                },
                false,
            ),
            "21 行 × 4 列 · 可见 16 行 × 3 列"
        );
        assert_eq!(
            format_selection_drag_hud_lang(
                SelectionDragHudKind::Cells {
                    rows: 5,
                    cols: 2,
                    visible_rows: 5,
                    visible_cols: 2,
                    deselect: true,
                },
                false,
            ),
            "取消 5 行 × 2 列"
        );
        assert_eq!(
            format_selection_drag_hud_lang(
                SelectionDragHudKind::Cells {
                    rows: 5,
                    cols: 2,
                    visible_rows: 4,
                    visible_cols: 2,
                    deselect: true,
                },
                true,
            ),
            "Deselect 5R × 2C · 4R visible"
        );
        assert_eq!(
            format_selection_drag_hud_lang(
                SelectionDragHudKind::WholeRows {
                    rows: 12,
                    visible_rows: 9,
                    deselect: false,
                },
                false,
            ),
            "12 行 · 可见 9 行"
        );
        assert_eq!(
            format_selection_drag_hud_lang(
                SelectionDragHudKind::WholeCols {
                    cols: 4,
                    visible_cols: 4,
                    deselect: true,
                },
                true,
            ),
            "Deselect 4C"
        );
        assert_eq!(
            format_selection_drag_hud_lang(
                SelectionDragHudKind::FillExpand {
                    vertical: true,
                    total_rows: 21,
                    total_cols: 1,
                    added: 20,
                    visible_rows: 16,
                    visible_cols: 1,
                },
                false,
            ),
            "21 行 × 1 列 · +20 行，可见 16 行"
        );
        assert_eq!(
            format_selection_drag_hud_lang(
                SelectionDragHudKind::FillExpand {
                    vertical: false,
                    total_rows: 2,
                    total_cols: 5,
                    added: 3,
                    visible_rows: 2,
                    visible_cols: 5,
                },
                true,
            ),
            "2R × 5C · +3C"
        );
        assert_eq!(
            format_selection_drag_hud_lang(
                SelectionDragHudKind::FillClear {
                    vertical: true,
                    cleared: 3,
                    remaining: 5,
                },
                false,
            ),
            "清除 3 行 · 剩余 5 行"
        );
        assert_eq!(
            format_selection_drag_hud_lang(
                SelectionDragHudKind::FillClear {
                    vertical: false,
                    cleared: 2,
                    remaining: 4,
                },
                true,
            ),
            "Clear 2C · 4C left"
        );

        assert_eq!(format_name_box_drag_dim_lang(21, 1, false, false, false), "21行 × 1列");
        assert_eq!(format_name_box_drag_dim_lang(21, 1, false, false, true), "21R × 1C");
        assert_eq!(format_name_box_drag_dim_lang(21, 16_384, true, false, false), "21行");
        assert_eq!(format_name_box_drag_dim_lang(21, 16_384, true, false, true), "21R");
        assert_eq!(format_name_box_drag_dim_lang(1_048_576, 4, false, true, false), "4列");
        assert_eq!(format_name_box_drag_dim_lang(1_048_576, 4, false, true, true), "4C");
    }

    #[test]
    fn axis_visible_count_handles_hidden_spans_default_zero_and_large_axes() {
        let mut ax = sheetcore::layout::Axis::new(22.0);
        assert_eq!(axis_visible_count(&ax, 0, 1_048_575), 1_048_576);
        assert_eq!(axis_visible_count(&ax, 10, 5), 0);

        ax.hide_ranges(&[(2, 4), (8, 12)]);
        assert_eq!(axis_visible_count(&ax, 0, 9), 5);
        assert_eq!(axis_visible_count(&ax, 3, 10), 3);
        assert_eq!(axis_visible_count(&ax, 5, 7), 3);

        // Default-hidden axis with explicit visible islands.
        let mut hidden_default = sheetcore::layout::Axis::new(0.0);
        hidden_default.set_many((10..=14).map(|i| (i, 22.0)));
        assert_eq!(axis_visible_count(&hidden_default, 0, 20), 5);
        assert_eq!(axis_visible_count(&hidden_default, 12, 16), 3);

        // Large axis with 50,000 custom non-hidden rows + 20,000 hidden spans:
        // verify cached lookup stays exact and sub-millisecond on repeated queries.
        let mut big = sheetcore::layout::Axis::new(22.0);
        big.set_many((0..50_000u32).map(|r| (r * 2, 28.0)));
        let ctx = egui::Context::default();
        assert_eq!(
            cached_axis_visible_count(&ctx, &big, 0, 99_999, "test_big_no_hidden"),
            100_000
        );
        let t0 = std::time::Instant::now();
        for _ in 0..200 {
            assert_eq!(
                cached_axis_visible_count(&ctx, &big, 100, 99_999, "test_big_no_hidden"),
                99_900
            );
        }
        assert!(
            t0.elapsed() < std::time::Duration::from_millis(100),
            "no-hidden fast path must stay O(1) across 200 frames, took {:?}",
            t0.elapsed()
        );

        big.hide_ranges(&[(1_000, 1_999), (50_000, 59_999)]);
        assert_eq!(
            cached_axis_visible_count(&ctx, &big, 0, 99_999, "test_big_no_hidden"),
            89_000
        );
    }
}

impl GridLines<'_> {
    pub(super) fn vertical(&self, m: &mut egui::Mesh, x: f32, y0: f32, y1: f32, col: Color32) {
        if y1 > y0 {
            let ppp = self.painter.pixels_per_point().max(1.0);
            let left = (x * ppp).floor() / ppp;
            m.add_colored_rect(
                Rect::from_min_max(egui::pos2(left, y0), egui::pos2(left + self.pixel, y1)),
                col,
            );
        }
    }
    pub(super) fn horizontal(&self, m: &mut egui::Mesh, x0: f32, x1: f32, y: f32, col: Color32) {
        if x1 > x0 {
            let ppp = self.painter.pixels_per_point().max(1.0);
            let top = (y * ppp).floor() / ppp;
            m.add_colored_rect(
                Rect::from_min_max(egui::pos2(x0, top), egui::pos2(x1, top + self.pixel)),
                col,
            );
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct FilterArrowHit {
    pub(super) range: CellRect,
    pub(super) header: u32,
    pub(super) target_col: u32,
    pub(super) cell_rect: Rect,
    pub(super) button: Rect,
    pub(super) pane_clip: Rect,
}

impl SheetApp {
    pub(super) fn filter_button(rect: Rect) -> Rect {
        Rect::from_center_size(egui::pos2(rect.right()-8.,rect.center().y),Vec2::splat(14.))
    }

    /// 当横向合并单元格未被筛选列区间完整包含（例如筛选仅覆盖 `B1:L1` 里的 `K1:K6`）时，
    /// 不能只在合并锚点/最右端绘制单个漏斗，而应按筛选区间内各列分别绘制与响应。
    #[inline]
    pub(super) fn filter_splits_horiz_merge(
        mc1: u32,
        mc2: u32,
        filter_range: Option<(u32, u32, u32, u32)>,
    ) -> bool {
        let Some((_, fc1, _, fc2)) = filter_range else {
            return false;
        };
        mc2 > mc1 && (mc1 < fc1 || mc2 > fc2)
    }

    pub(super) fn filter_arrow_interactive(
        &self,
        ui: &egui::Ui,
        surface: &GridSurface,
        headers: &FilterHeaders,
    ) -> bool {
        if headers.ranges.is_empty()
            || surface.readonly
            || self.chrome.dialog_modal
            || self.chrome.palette_open
            || self.chrome.file_menu_open
            || self.clipboard.format_painter.is_some()
            || self.editor.wiz_pick.is_some()
        {
            return false;
        }
        let ctrl_held = ui.input(|i| i.modifiers.command || i.modifiers.ctrl);
        !self.can_mouse_pick_formula_ref(ctrl_held)
    }

    pub(super) fn hit_filter_arrow_at(
        &self,
        ui: &egui::Ui,
        ctx: &egui::Context,
        surface: &GridSurface,
        headers: &FilterHeaders,
        tb_rects: &[(usize, Rect)],
        editor_hit_rect: Option<Rect>,
        pos: egui::Pos2,
    ) -> Option<FilterArrowHit> {
        if !self.filter_arrow_interactive(ui, surface, headers) {
            return None;
        }
        let view = surface.view;
        if !surface.response.rect.contains(pos)
            || pos.x < view.x.header_end
            || pos.y < view.y.header_end
        {
            return None;
        }
        let over_overlay = self.interaction.ctx_rects.iter().any(|r| r.contains(pos))
            || self.pivot_ui.overlay_hit_rects.iter().any(|r| r.contains(pos))
            || ui_kit::pointer_over_floating_window(ctx, pos)
            || (self.editing.is_some() && pointer_over_formula_help(ctx, pos))
            || self
                .editing
                .as_ref()
                .and_then(|ed| ed.selection_format_rect)
                .is_some_and(|r| r.contains(pos))
            || ctx
                .layer_id_at(pos)
                .is_some_and(|lid| lid.order > ui.layer_id().order);
        if over_overlay
            || !view.on_page_content(pos)
            || editor_hit_rect.is_some_and(|r| r.contains(pos))
            || self.pointer_over_canvas_object(view, tb_rects, pos)
        {
            return None;
        }
        let (r, c) = (view.y.index_at(pos.y), view.x.index_at(pos.x));
        let (r1, c1, r2, c2) = self.caches.cf_inputs.merges.at(r, c).unwrap_or((r, c, r, c));
        let range = headers.in_merge(r1, c, r2)?;
        let header = range.0;
        let split_horiz = Self::filter_splits_horiz_merge(c1, c2, Some(range));
        let target_col = if split_horiz { c } else { c1 };
        // Use the anchor visible in the hit pane. Split panes can display the
        // same column twice at different scroll offsets.
        let start = |axis: &geometry::PaneAxis<'_>, index, pixel| {
            if axis.frozen_index > 0 && pixel < axis.body_start {
                axis.frozen(index)
            } else {
                axis.body(index)
            }
        };
        let (arrow_y, arrow_h) = if r1 < header || split_horiz {
            (start(&view.y, header, pos.y), view.y.display_size(header))
        } else {
            (start(&view.y, r1, pos.y), view.y.span(r1, r2))
        };
        let (arrow_x, arrow_w) = if split_horiz {
            (start(&view.x, c, pos.x), view.x.display_size(c))
        } else {
            (start(&view.x, c1, pos.x), view.x.span(c1, c2))
        };
        let cell_rect = Rect::from_min_size(
            egui::pos2(arrow_x, arrow_y),
            egui::vec2(arrow_w, arrow_h),
        );
        let button = Self::filter_button(cell_rect);
        let (cx0, cx1) = if view.x.frozen_index > 0 && pos.x < view.x.body_start {
            (view.x.header_end, view.x.body_start)
        } else {
            (view.x.body_start, view.rect.max.x)
        };
        let (cy0, cy1) = if view.y.frozen_index > 0 && pos.y < view.y.body_start {
            (view.y.header_end, view.y.body_start)
        } else {
            (view.y.body_start, view.rect.max.y)
        };
        let pane_clip = Rect::from_min_max(egui::pos2(cx0, cy0), egui::pos2(cx1, cy1))
            .intersect(surface.painter.clip_rect());
        if !button.intersect(pane_clip).contains(pos) {
            return None;
        }
        Some(FilterArrowHit {
            range,
            header,
            target_col,
            cell_rect,
            button,
            pane_clip,
        })
    }

    pub(super) fn paint_hovered_filter_arrow(
        &self,
        ui: &egui::Ui,
        ctx: &egui::Context,
        surface: &GridSurface,
        headers: &FilterHeaders,
        tb_rects: &[(usize, Rect)],
        editor_hit_rect: Option<Rect>,
    ) {
        if !surface.response.hovered()
            || self.interaction.grid_press.is_some()
            || self.interaction.col_drag.is_some()
            || self.interaction.row_drag.is_some()
            || self.interaction.cell_move.is_some()
            || self.interaction.cell_move_armed.is_some()
            || self.interaction.fill_drag.is_some()
            || self.interaction.chart_drag.is_some()
            || self.interaction.pic_drag.is_some()
            || self.interaction.tb_drag.is_some()
            || self.interaction.header_move.is_some()
        {
            return;
        }
        let Some(pos) = surface.response.hover_pos() else {
            return;
        };
        let Some(hit) = self.hit_filter_arrow_at(
            ui,
            ctx,
            surface,
            headers,
            tb_rects,
            editor_hit_rect,
            pos,
        ) else {
            return;
        };
        ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
        let pane_painter = surface.painter.with_clip_rect(hit.pane_clip);
        let active = headers.is_active(hit.header, hit.target_col);
        let grid_pal = self.effective_grid_palette();
        Self::draw_filter_funnel_styled_pal(&pane_painter, hit.cell_rect, active, true, grid_pal);
    }

    pub(super) fn open_filter_arrow_from_click(&mut self, ctx: &egui::Context, hit: FilterArrowHit) {
        if !self.finish_edit_for_selection_command() {
            return;
        }
        let dismissed_id = egui::Id::new(FILTER_POPUP_DISMISSED_CLICK_KEY);
        let pass = ctx.cumulative_pass_nr();
        let dismissed_same = ctx.data_mut(|d| {
            let prev = d.get_temp::<(u64, CellRect, u32)>(dismissed_id);
            if prev.is_some_and(|(p, _, _)| p != pass) {
                d.remove::<(u64, CellRect, u32)>(dismissed_id);
            }
            prev == Some((pass, hit.range, hit.target_col))
        });
        if dismissed_same {
            ctx.data_mut(|d| d.remove::<(u64, CellRect, u32)>(dismissed_id));
            ctx.request_repaint();
            return;
        }
        self.dialogs.data.filter_popup = FilterPopup::open_for_range_in_workbook(
            &self.wb,
            self.sheet_idx,
            self.doc_gen,
            hit.range,
            hit.target_col,
            egui::pos2(hit.button.left(), hit.button.bottom() + 1.0),
            Some(ctx.clone()),
        );
        ctx.request_repaint();
    }

    fn toggle_outline_group(&mut self, rows: bool, first: u32, last: u32) {
        let sh = self.wb.sheet(self.sheet_idx);
        let hidden = if rows {
            &sh.hidden_rows_user
        } else {
            &sh.hidden_cols
        };
        let hide = !(first..=last).all(|i| hidden.contains(&i));
        let diffs = (first..=last)
            .filter_map(|i| {
                let before = hidden.contains(&i);
                (before != hide).then_some((i, before, hide))
            })
            .collect();
        self.apply_outline_visibility(rows, diffs);
    }

    /// Level k hides grouped axes at or above k and retains ungrouped axes.
    pub(crate) fn set_outline_level(&mut self, rows: bool, k: u8) {
        let sh = self.wb.sheet(self.sheet_idx);
        let (levels, hidden) = if rows {
            (&sh.row_levels, &sh.hidden_rows_user)
        } else {
            (&sh.col_levels, &sh.hidden_cols)
        };
        let diffs = levels
            .iter()
            .filter_map(|(&index, &level)| {
                let (before, after) = (hidden.contains(&index), level >= k);
                (before != after).then_some((index, before, after))
            })
            .collect();
        if self.apply_outline_visibility(rows, diffs) {
            self.status = format!(
                "{}分级显示：显示到第 {k} 级",
                if rows { "行" } else { "列" }
            );
        }
    }

    fn apply_outline_visibility(&mut self, rows: bool, diffs: Vec<(u32, bool, bool)>) -> bool {
        use sheetcore::{protection::ProtOp, sync::SheetMetaKind, undo::MetaEdit};
        let permission = if rows {
            ProtOp::FormatRows
        } else {
            ProtOp::FormatColumns
        };
        if diffs.is_empty()
            || self.edit_blocked()
            || self.prot_denied(permission, "分级显示")
        {
            return false;
        }
        if self.net.is_some() && diffs.len() > 100_000 {
            self.status = "协作模式下单次最多更改 100,000 项，请分组收展".into();
            return false;
        }
        let si = self.sheet_idx;
        let was_shared_only = self.only_shared_cell_edits();
        let delegated = self.is_delegated_collab_client();
        let sh = self.wb.sheet(si);
        let synced_before = !sh.layout_dirty || self.sheet_layout_is_synced(sh);
        let sh = self.wb.sheet_mut(si);
        let hidden = if rows {
            &mut sh.hidden_rows_user
        } else {
            &mut sh.hidden_cols
        };
        let newly_hidden = diffs.iter().filter(|(_, _, after)| *after).count();
        if hidden.len() + newly_hidden - (diffs.len() - newly_hidden)
            >= if rows { 1_048_576 } else { 16_384 }
        {
            self.status = "工作表须保留可见的行与列".into();
            return false;
        }
        for &(index, _, after) in &diffs {
            if after {
                hidden.insert(index);
            } else {
                hidden.remove(&index);
            }
        }
        sh.layout_dirty = true;
        let mut net_synced = false;
        if self.net.is_some() {
            let changes = diffs
                .iter()
                .map(|&(index, _, after)| (index, after))
                .collect();
            let kind = if rows {
                SheetMetaKind::HiddenRows(changes)
            } else {
                SheetMetaKind::HiddenCols(changes)
            };
            let sent = self.send_ordered_sheet_meta(si, kind);
            net_synced = sent;
            self.mark_sheet_layout_synced(si, sent && synced_before);
        }
        let mut edit = MetaEdit {
            sheet: si,
            ..Default::default()
        };
        if rows {
            edit.hidden_rows_user = diffs;
        } else {
            edit.hidden_cols = diffs;
        }
        let recalc = if rows {
            self.visibility_scope_for_sheet(si)
        } else {
            sheetcore::tx::RecalcScope::None
        };
        self.commit_meta_tx(
            "分级显示",
            (si, self.sel.0, self.sel.1),
            edit,
            recalc,
            false,
            Vec::new(),
        );
        if was_shared_only && delegated && net_synced {
            self.doc.collab.shared_cell_generation = Some((self.doc_uid, self.doc_gen));
        }
        true
    }

    pub(super) fn draw_grid_headers(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        surface: &GridSurface,
        visible: VisibleCells,
        outline: &OutlineGroups,
        lines: &GridLines,
        grid_line: Color32,
        header_line: Color32,
        dumping: bool,
        dump: &mut Vec<String>,
    ) -> ((u32, u32, u32, u32), HiddenHeaderGaps) {
        let view = surface.view;
        let origin = view.rect.min;
        let avail = view.rect.size();
        let (head_w, hh) = (view.header.x, view.header.y);
        let (cols, rows) = (view.x.axis, view.y.axis);
        let (body_x, body_y) = (view.x.body_start, view.y.body_start);
        let (frozen_w, frozen_h) = (cols.pos(view.x.frozen_index), rows.pos(view.y.frozen_index));
        let (painter, resp, readonly) = (surface.painter, surface.response, surface.readonly);
        let grid_pal = theme::palette();
        let (sum_below, sum_right, symbols_on) = {
            let sh = self.wb.sheet(self.sheet_idx);
            (sh.outline_summary_below, sh.outline_summary_right, sh.outline_symbols)
        };
        let outline_metrics = OutlineMetrics::from_sheet(self.doc.view.show_headings, symbols_on, outline);
        let col_hdr_top = view.col_header_top();
        let row_hdr_left = view.row_header_left();
        let col_hdr_h = (origin.y + hh - col_hdr_top).max(0.0);
        let row_hdr_w = (origin.x + head_w - row_hdr_left).max(0.0);
        let size_scale = if view.page.is_some() { self.interaction.paint_scale } else { 1.0 };
        let gutter_bg = if grid_pal.theme == theme::AppTheme::Light {
            grid_pal.header_bg.lerp_to_gamma(grid_pal.header_text, 0.04)
        } else {
            grid_pal.header_bg.lerp_to_gamma(grid_pal.grid_bg, 0.28)
        };
        let VisibleCells {
            body_rows,
            body_cols,
            frozen_rows,
            frozen_cols,
        } = visible;
        let head_bg = grid_pal.header_bg;
        let head_fg = grid_pal.header_text;
        let head_sel = grid_pal.header_sel;
        let selected_head_fg = if grid_pal.theme == theme::AppTheme::HighContrast {
            grid_pal.accent
        } else {
            grid_pal.text
        };
        let header_a11y = self.doc.view.show_headings && ui_kit::is_accesskit_active(ctx);
        // 合批网格线与表头分隔线进单一 Mesh，消除 ~120 个独立 line_segment 图元三角化开销
        let mut grid_mesh = egui::Mesh::default();

        // 分级大纲区交互探测（先于表头绘制，保证悬停任意组按钮/括号线时，对应成员列/行标头同帧高亮）
        let outline_interactive = self.doc.view.show_headings
            && !self.chrome.dialog_modal
            && !self.chrome.palette_open
            && !self.chrome.file_menu_open
            && self.interaction.ctx_menu.is_none()
            && self.interaction.col_drag.is_none()
            && self.interaction.row_drag.is_none()
            && self.interaction.header_sel_drag.is_none()
            && self.interaction.header_move.is_none();
        let pointer_valid = |p: egui::Pos2| -> bool {
            resp.rect.contains(p)
                && !self.interaction.ctx_rects.iter().any(|r| r.contains(p))
                && !ui_kit::pointer_over_floating_window(ctx, p)
                && !ui
                    .ctx()
                    .layer_id_at(p)
                    .is_some_and(|lid| lid.order > ui.layer_id().order)
        };
        let outline_hover_pos = (outline_interactive && !dumping && resp.hovered())
            .then(|| ui.ctx().pointer_interact_pos())
            .flatten()
            .filter(|&p| pointer_valid(p));
        let outline_click_pos = (outline_interactive && !readonly && resp.clicked())
            .then(|| resp.interact_pointer_pos())
            .flatten()
            .filter(|&p| pointer_valid(p));

        let fx = view.x.frozen_index;
        let fy = view.y.frozen_index;
        let is_split = view.split;
        let col_pane_bounds = |frozen: bool| -> (u32, u32, f32, f32) {
            if frozen {
                let pmax = if is_split { 16_383 } else { fx.saturating_sub(1) };
                (0, pmax, origin.x + head_w, body_x)
            } else {
                let pmin = if !is_split && fx > 0 { fx } else { 0 };
                (pmin, 16_383, origin.x + head_w + frozen_w, resp.rect.max.x)
            }
        };
        let row_pane_bounds = |frozen: bool| -> (u32, u32, f32, f32) {
            if frozen {
                let pmax = if is_split { 1_048_575 } else { fy.saturating_sub(1) };
                (0, pmax, origin.y + hh, body_y)
            } else {
                let pmin = if !is_split && fy > 0 { fy } else { 0 };
                (pmin, 1_048_575, origin.y + hh + frozen_h, resp.rect.max.y)
            }
        };

        let mut hovered_col_group: Option<(u32, u32, u8)> = None;
        let mut hovered_row_group: Option<(u32, u32, u8)> = None;
        let mut outline_tooltip: Option<(egui::Pos2, String)> = None;
        let mut pending_col_toggle: Vec<(u32, u32)> = Vec::new();
        let mut pending_toggle: Vec<(u32, u32)> = Vec::new();
        let mut pending_level_hit: Option<(bool, u8)> = None;

        if outline_metrics.col_gutter_h > 0.0 {
            let sh = self.wb.sheet(self.sheet_idx);
            let test_col_hit = |p: egui::Pos2| -> Option<(u32, u32, u8, bool)> {
                if p.y < origin.y || p.y >= col_hdr_top || p.x < origin.x + head_w {
                    return None;
                }
                let in_frozen = fx > 0 && p.x < body_x;
                let (pmin, pmax, clo, chi) = col_pane_bounds(in_frozen);
                let pane_cols = if in_frozen { frozen_cols } else { body_cols };
                let Some((&vis_min, &vis_max)) = pane_cols.first().zip(pane_cols.last()) else {
                    return None;
                };
                // 优先命中按钮，再命中括号线（按层级倒序二分可见区间，确保嵌套更深层优先）
                for (gs, ge, glv) in outline.visible_cols_rev(vis_min, vis_max, sum_right) {
                    let all_hidden = sh.hidden_cols.covers_range(gs, ge);
                    let ty = outline_metrics.col_track_y(origin.y, glv);
                    let span = compute_outline_group_span(
                        gs,
                        ge,
                        sum_right,
                        16_383,
                        all_hidden,
                        pmin,
                        pmax,
                        clo,
                        chi,
                        |c| if in_frozen { view.x.frozen(c) } else { view.x.body(c) },
                        |c| cols.size(c) * size_scale,
                    );
                    if let Some(bc) = span.btn_center {
                        let brect = Rect::from_center_size(egui::pos2(bc, ty), Vec2::splat(OUTLINE_BTN + 4.0));
                        if brect.contains(p) {
                            return Some((gs, ge, glv, all_hidden));
                        }
                    }
                    if let Some((x1, x2)) = span.line {
                        let lrect = Rect::from_min_max(
                            egui::pos2(x1 - 2.0, ty - OUTLINE_TRACK * 0.42),
                            egui::pos2(x2 + 2.0, ty + OUTLINE_TRACK * 0.42),
                        );
                        if lrect.contains(p) {
                            return Some((gs, ge, glv, all_hidden));
                        }
                    }
                }
                None
            };
            let (hover_hit, click_hit) =
                resolve_outline_hover_and_click(outline_hover_pos, outline_click_pos, test_col_hit);
            if let Some((p, (gs, ge, glv, all_hidden))) = hover_hit {
                hovered_col_group = Some((gs, ge, glv));
                outline_tooltip = Some((
                    egui::pos2(p.x + 8.0, origin.y + hh + 4.0),
                    format_outline_group_tooltip(true, gs, ge, glv, all_hidden),
                ));
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            if let Some((gs, ge, _, _)) = click_hit {
                pending_col_toggle.push((gs, ge));
            }
        }
        if outline_metrics.row_gutter_w > 0.0 {
            let sh = self.wb.sheet(self.sheet_idx);
            let test_row_hit = |p: egui::Pos2| -> Option<(u32, u32, u8, bool)> {
                if p.x < origin.x || p.x >= row_hdr_left || p.y < origin.y + hh {
                    return None;
                }
                let in_frozen = fy > 0 && p.y < body_y;
                let (pmin, pmax, clo, chi) = row_pane_bounds(in_frozen);
                let pane_rows = if in_frozen { frozen_rows } else { body_rows };
                let Some((&vis_min, &vis_max)) = pane_rows.first().zip(pane_rows.last()) else {
                    return None;
                };
                for (gs, ge, glv) in outline.visible_rows_rev(vis_min, vis_max, sum_below) {
                    let all_hidden = sh.hidden_rows_user.covers_range(gs, ge);
                    let tx = outline_metrics.row_track_x(origin.x, glv);
                    let span = compute_outline_group_span(
                        gs,
                        ge,
                        sum_below,
                        1_048_575,
                        all_hidden,
                        pmin,
                        pmax,
                        clo,
                        chi,
                        |r| if in_frozen { view.y.frozen(r) } else { view.y.body(r) },
                        |r| rows.size(r) * size_scale,
                    );
                    if let Some(bc) = span.btn_center {
                        let brect = Rect::from_center_size(egui::pos2(tx, bc), Vec2::splat(OUTLINE_BTN + 4.0));
                        if brect.contains(p) {
                            return Some((gs, ge, glv, all_hidden));
                        }
                    }
                    if let Some((y1, y2)) = span.line {
                        let lrect = Rect::from_min_max(
                            egui::pos2(tx - OUTLINE_TRACK * 0.42, y1 - 2.0),
                            egui::pos2(tx + OUTLINE_TRACK * 0.42, y2 + 2.0),
                        );
                        if lrect.contains(p) {
                            return Some((gs, ge, glv, all_hidden));
                        }
                    }
                }
                None
            };
            let (hover_hit, click_hit) =
                resolve_outline_hover_and_click(outline_hover_pos, outline_click_pos, test_row_hit);
            if let Some((p, (gs, ge, glv, all_hidden))) = hover_hit {
                hovered_row_group = Some((gs, ge, glv));
                outline_tooltip = Some((
                    egui::pos2(origin.x + head_w + 6.0, p.y - 10.0),
                    format_outline_group_tooltip(false, gs, ge, glv, all_hidden),
                ));
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            if let Some((gs, ge, _, _)) = click_hit {
                pending_toggle.push((gs, ge));
            }
        }
        // 筛选启用后，区域内的行号是蓝色（Excel 实测 #0066B6 一类的蓝）
        // 常见 0–4 个筛选区间走栈内固定数组，避免每帧堆分配 `Vec`
        let mut inline_filter_rows = [(0u32, 0u32); 4];
        let mut inline_filter_len = 0usize;
        let mut overflow_filter_rows: Vec<(u32, u32)> = Vec::new();
        {
            let sh = self.wb.sheet(self.sheet_idx);
            for f in sh.filters() {
                if !f.has_any_active() {
                    continue;
                }
                let span = (f.range.0, f.range.2);
                if inline_filter_len < inline_filter_rows.len() {
                    inline_filter_rows[inline_filter_len] = span;
                    inline_filter_len += 1;
                } else {
                    overflow_filter_rows.push(span);
                }
            }
            if !sh.hidden_rows.is_empty()
                && (inline_filter_len == 0 || self.has_in_place_advanced_filter_cached())
            {
                let max_hidden = sh.hidden_rows.intervals().last().map_or(0, |&(_, hi)| hi);
                let span = sh
                    .used_bounds()
                    .map_or((0, max_hidden), |(ur1, _, ur2, _)| (ur1, ur2.max(max_hidden)));
                if inline_filter_len < inline_filter_rows.len() {
                    inline_filter_rows[inline_filter_len] = span;
                    inline_filter_len += 1;
                } else {
                    overflow_filter_rows.push(span);
                }
            }
        }
        let row_num_fg = |r: u32, selected: bool| -> Color32 {
            if inline_filter_rows[..inline_filter_len]
                .iter()
                .chain(overflow_filter_rows.iter())
                .any(|&(r1, r2)| (r1..=r2).contains(&r))
            {
                return grid_pal.info_fg;
            }
            if selected { selected_head_fg } else { head_fg }
        };

        self.caches.cf_inputs
            .merges
            .ensure(self.wb.sheet(self.sheet_idx), self.doc_gen, self.workspace.wb_epoch);
        let head_font = FontId::new(12.0, family_named("latin"));
        let head_font_sel = ui_kit::medium_in(ctx, 12.0);
        let head_fonts_gen = system_fonts::generation();
        let head_font_atlas = if self.doc.view.show_headings {
            grid_render_cache::FontAtlasId::current(ctx)
        } else {
            grid_render_cache::FontAtlasId::default()
        };
        let head_hover_bg = if grid_pal.theme == theme::AppTheme::HighContrast {
            grid_pal.hover
        } else {
            grid_pal.hover_on_page
        };
        let (hovered_col_header, hovered_row_header, hovered_select_all) =
            if let Some(p) = outline_hover_pos
                && self.doc.view.show_headings
                && hovered_col_group.is_none()
                && hovered_row_group.is_none()
            {
                let in_corner = p.x >= row_hdr_left
                    && p.x < origin.x + head_w
                    && p.y >= col_hdr_top
                    && p.y < origin.y + hh;
                let hcol = if !in_corner
                    && p.y >= col_hdr_top
                    && p.y < origin.y + hh
                    && p.x >= origin.x + head_w
                    && p.x < resp.rect.max.x
                {
                    let in_frozen = fx > 0 && p.x < body_x;
                    Some((in_frozen, view.x.index_at(p.x)))
                } else {
                    None
                };
                let hrow = if !in_corner
                    && p.x >= row_hdr_left
                    && p.x < origin.x + head_w
                    && p.y >= origin.y + hh
                    && p.y < resp.rect.max.y
                {
                    let in_frozen = fy > 0 && p.y < body_y;
                    Some((in_frozen, view.y.index_at(p.y)))
                } else {
                    None
                };
                (hcol, hrow, in_corner)
            } else {
                (None, None, false)
            };
        let mut header_accent_mesh = egui::Mesh::default();
        let header_accent_col = grid_pal.accent;
        let header_accent_w = 2.0_f32;
        let root_clip = painter.clip_rect();
        // 列标题
        // Excel：选区覆盖到的列在列头上整块加深（不是只有活动格那一列）。
        let (sr1, sc1, sr2, sc2) = self.expand_single_merge_rect(self.sel_rect());
        // 复用缓存的 SelectionIndex 行/列合并区间，O(1)/帧避免数千碎片选区每帧 2× O(K log K) 重建
        let sel_idx = (!self.doc.view.extra_sel.is_empty()).then(|| self.selection_index());
        let extra_col_intervals: &[(u32, u32)] = sel_idx
            .as_deref()
            .map_or(&[], |idx| idx.extra_col_intervals());
        let extra_row_intervals: &[(u32, u32)] = sel_idx
            .as_deref()
            .map_or(&[], |idx| idx.extra_row_intervals());
        let col_selected = |c: u32| -> bool {
            (sc1..=sc2).contains(&c) || crate::selection_index::interval_contains(extra_col_intervals, c)
        };
        let row_selected = |r: u32| -> bool {
            (sr1..=sr2).contains(&r) || crate::selection_index::interval_contains(extra_row_intervals, r)
        };
        let col_range_selected = |lo: u32, hi: u32| -> bool {
            (sc1 <= hi && sc2 >= lo) || crate::selection_index::interval_overlaps(extra_col_intervals, lo, hi)
        };
        let row_range_selected = |lo: u32, hi: u32| -> bool {
            (sr1 <= hi && sr2 >= lo) || crate::selection_index::interval_overlaps(extra_row_intervals, lo, hi)
        };
        // 列标底色与独立分级大纲轨道底色分层铺设，使大纲括号区与列标/行号区视觉边界清晰
        if outline_metrics.col_gutter_h > 0.0 {
            painter.rect_filled(
                Rect::from_min_size(origin, Vec2::new(avail.x, outline_metrics.col_gutter_h)),
                0.0,
                gutter_bg,
            );
        }
        if outline_metrics.row_gutter_w > 0.0 {
            painter.rect_filled(
                Rect::from_min_size(origin, Vec2::new(outline_metrics.row_gutter_w, avail.y)),
                0.0,
                gutter_bg,
            );
        }
        if col_hdr_h > 0.0 {
            painter.rect_filled(
                Rect::from_min_size(
                    egui::pos2(row_hdr_left, col_hdr_top),
                    Vec2::new((avail.x - outline_metrics.row_gutter_w).max(0.0), col_hdr_h),
                ),
                0.0,
                head_bg,
            );
        }
        // 冻结列 / 左侧拆分窗格的标题（仅占纯列标带 col_hdr_top..origin.y+hh）
        let frozen_colhead_clip = Rect::from_min_max(
            egui::pos2(origin.x + head_w, col_hdr_top),
            egui::pos2(body_x, origin.y + hh),
        );
        let frozen_colhead =
            painter.with_clip_rect(frozen_colhead_clip.intersect(painter.clip_rect()));
        for &c in frozen_cols {
            let x = view.x.frozen(c);
            let w = cols.size(c);
            if x + w <= origin.x + head_w || x >= body_x {
                continue;
            }
            let is_col_sel = col_selected(c);
            if header_a11y && w >= 1.0 {
                let col_sel = is_col_sel;
                let label = self.caches.cf_inputs.header_a11y_label(true, c, col_sel);
                let id_tag = if is_split { "fch" } else { "ch" };
                let clip_rect = Rect::from_min_size(egui::pos2(x, col_hdr_top), Vec2::new(w, col_hdr_h))
                    .intersect(frozen_colhead_clip);
                if clip_rect.width() > 0.0 && clip_rect.height() > 0.0 {
                    Self::publish_header_a11y_str(
                        ctx,
                        resp.id.with((id_tag, c)),
                        clip_rect,
                        label,
                        true,
                        col_sel,
                    );
                }
            }
            let is_col_hov = !is_col_sel && hovered_col_header == Some((true, c));
            if is_col_sel && col_hdr_h > 0.0 {
                frozen_colhead.rect_filled(
                    Rect::from_min_size(egui::pos2(x, col_hdr_top), Vec2::new(w, col_hdr_h)),
                    0.0,
                    head_sel,
                );
                let bar = Rect::from_min_max(
                    egui::pos2(x, (origin.y + hh - header_accent_w).max(col_hdr_top)),
                    egui::pos2(x + w, origin.y + hh),
                )
                .intersect(frozen_colhead_clip)
                .intersect(root_clip);
                if bar.is_positive() {
                    header_accent_mesh.add_colored_rect(bar, header_accent_col);
                }
            } else if is_col_hov && col_hdr_h > 0.0 {
                frozen_colhead.rect_filled(
                    Rect::from_min_size(egui::pos2(x, col_hdr_top), Vec2::new(w, col_hdr_h)),
                    0.0,
                    head_hover_bg,
                );
            }
            if let Some((gs, ge, _)) = hovered_col_group
                && c >= gs
                && c <= ge
                && col_hdr_h > 0.0
            {
                frozen_colhead.rect_filled(
                    Rect::from_min_size(egui::pos2(x, col_hdr_top), Vec2::new(w, 2.5)),
                    0.0,
                    grid_pal.accent,
                );
            }
            if self.doc.view.show_headings && w >= 6.0 {
                let label_painter = if w < 32.0 {
                    frozen_colhead.with_clip_rect(
                        frozen_colhead.clip_rect().intersect(Rect::from_min_size(
                            egui::pos2(x, col_hdr_top),
                            Vec2::new(w, col_hdr_h),
                        )),
                    )
                } else {
                    frozen_colhead.clone()
                };
                let fg = if is_col_sel { selected_head_fg } else { head_fg };
                let g = self.caches.cf_inputs.header_galley_emphasized_with_atlas(
                    &painter,
                    if is_col_sel { &head_font_sel } else { &head_font },
                    head_fonts_gen,
                    &head_font_atlas,
                    true,
                    c,
                    fg,
                    is_col_sel,
                );
                let pos = Align2::CENTER_CENTER
                    .anchor_size(
                        egui::pos2(x + w / 2.0, col_hdr_top + col_hdr_h * 0.5),
                        g.size(),
                    )
                    .min;
                label_painter.galley(pos, g, fg);
            }
            if x >= origin.x + head_w {
                lines.vertical(&mut grid_mesh, x, col_hdr_top, origin.y + hh, header_line);
                if self.doc.view.show_gridlines {
                    lines.vertical(
                        &mut grid_mesh,
                        x,
                        origin.y + hh,
                        origin.y + hh + avail.y,
                        grid_line,
                    );
                }
            }
        }
        // 列标带：冻结列右边的部分才画（半列滚出去时它的列标会被裁掉，和 Excel 一致）
        let colhead_clip = Rect::from_min_max(
            egui::pos2(origin.x + head_w + frozen_w, col_hdr_top),
            egui::pos2(resp.rect.max.x, origin.y + hh),
        );
        let colhead = painter.with_clip_rect(colhead_clip.intersect(painter.clip_rect()));
        for &c in body_cols {
            let x = view.x.body(c);
            let w = cols.size(c);
            let is_col_sel = col_selected(c);
            if header_a11y {
                let col_sel = is_col_sel;
                let label = self.caches.cf_inputs.header_a11y_label(true, c, col_sel);
                Self::publish_header_a11y_str(
                    ctx,
                    resp.id.with(("ch", c)),
                    Rect::from_min_size(egui::pos2(x, col_hdr_top), Vec2::new(w, col_hdr_h)),
                    label,
                    true,
                    col_sel,
                );
            }
            if x + w > origin.x + head_w + frozen_w {
                let is_col_hov = !is_col_sel && hovered_col_header == Some((false, c));
                if is_col_sel && col_hdr_h > 0.0 {
                    colhead.rect_filled(
                        Rect::from_min_size(egui::pos2(x, col_hdr_top), Vec2::new(w, col_hdr_h)),
                        0.0,
                        head_sel,
                    );
                    let bar = Rect::from_min_max(
                        egui::pos2(x, (origin.y + hh - header_accent_w).max(col_hdr_top)),
                        egui::pos2(x + w, origin.y + hh),
                    )
                    .intersect(colhead_clip)
                    .intersect(root_clip);
                    if bar.is_positive() {
                        header_accent_mesh.add_colored_rect(bar, header_accent_col);
                    }
                } else if is_col_hov && col_hdr_h > 0.0 {
                    colhead.rect_filled(
                        Rect::from_min_size(egui::pos2(x, col_hdr_top), Vec2::new(w, col_hdr_h)),
                        0.0,
                        head_hover_bg,
                    );
                }
                if let Some((gs, ge, _)) = hovered_col_group
                    && c >= gs
                    && c <= ge
                    && col_hdr_h > 0.0
                {
                    colhead.rect_filled(
                        Rect::from_min_size(egui::pos2(x, col_hdr_top), Vec2::new(w, 2.5)),
                        0.0,
                        grid_pal.accent,
                    );
                }
                if self.doc.view.show_headings && w >= 6.0 {
                    let label_painter = if w < 32.0 {
                        colhead.with_clip_rect(
                            colhead.clip_rect().intersect(Rect::from_min_size(
                                egui::pos2(x, col_hdr_top),
                                Vec2::new(w, col_hdr_h),
                            )),
                        )
                    } else {
                        colhead.clone()
                    };
                    let fg = if is_col_sel { selected_head_fg } else { head_fg };
                    let g = self.caches.cf_inputs.header_galley_emphasized_with_atlas(
                        &painter,
                        if is_col_sel { &head_font_sel } else { &head_font },
                        head_fonts_gen,
                        &head_font_atlas,
                        true,
                        c,
                        fg,
                        is_col_sel,
                    );
                    let pos = Align2::CENTER_CENTER
                        .anchor_size(
                            egui::pos2(x + w / 2.0, col_hdr_top + col_hdr_h * 0.5),
                            g.size(),
                        )
                        .min;
                    label_painter.galley(pos, g, fg);
                }
                lines.vertical(&mut grid_mesh, x, col_hdr_top, origin.y + hh, header_line);
                if self.doc.view.show_gridlines {
                    lines.vertical(
                        &mut grid_mesh,
                        x,
                        origin.y + hh,
                        origin.y + hh + avail.y,
                        grid_line,
                    );
                }
            }
        }
        // 冻结行 / 上方拆分窗格的行标题（仅占纯行号带 row_hdr_left..origin.x+head_w）
        let frozen_rowhead_clip = Rect::from_min_max(
            egui::pos2(row_hdr_left, origin.y + hh),
            egui::pos2(origin.x + head_w, body_y),
        );
        let frozen_rowhead =
            painter.with_clip_rect(frozen_rowhead_clip.intersect(painter.clip_rect()));
        for &r in frozen_rows {
            let y = view.y.frozen(r);
            let h = rows.size(r);
            if h <= 0.0 || y + h <= origin.y + hh || y >= body_y {
                continue;
            }
            let is_row_sel = row_selected(r);
            if header_a11y && h >= 1.0 {
                let row_sel = is_row_sel;
                let label = self.caches.cf_inputs.header_a11y_label(false, r, row_sel);
                let id_tag = if is_split { "frh" } else { "rh" };
                let clip_rect = Rect::from_min_size(egui::pos2(row_hdr_left, y), Vec2::new(row_hdr_w, h))
                    .intersect(frozen_rowhead_clip);
                if clip_rect.width() > 0.0 && clip_rect.height() > 0.0 {
                    Self::publish_header_a11y_str(
                        ctx,
                        resp.id.with((id_tag, r)),
                        clip_rect,
                        label,
                        false,
                        row_sel,
                    );
                }
            }
            let is_row_hov = !is_row_sel && hovered_row_header == Some((true, r));
            if is_row_sel && row_hdr_w > 0.0 {
                frozen_rowhead.rect_filled(
                    Rect::from_min_size(egui::pos2(row_hdr_left, y), Vec2::new(row_hdr_w, h)),
                    0.0,
                    head_sel,
                );
                let bar = Rect::from_min_max(
                    egui::pos2((origin.x + head_w - header_accent_w).max(row_hdr_left), y),
                    egui::pos2(origin.x + head_w, y + h),
                )
                .intersect(frozen_rowhead_clip)
                .intersect(root_clip);
                if bar.is_positive() {
                    header_accent_mesh.add_colored_rect(bar, header_accent_col);
                }
            } else if is_row_hov && row_hdr_w > 0.0 {
                frozen_rowhead.rect_filled(
                    Rect::from_min_size(egui::pos2(row_hdr_left, y), Vec2::new(row_hdr_w, h)),
                    0.0,
                    head_hover_bg,
                );
            }
            if let Some((gs, ge, _)) = hovered_row_group
                && r >= gs
                && r <= ge
                && row_hdr_w > 0.0
            {
                frozen_rowhead.rect_filled(
                    Rect::from_min_size(egui::pos2(row_hdr_left, y), Vec2::new(2.5, h)),
                    0.0,
                    grid_pal.accent,
                );
            }
            if self.doc.view.show_headings && h >= 8.0 {
                let label_painter = if h < 14.0 {
                    frozen_rowhead.with_clip_rect(
                        frozen_rowhead.clip_rect().intersect(Rect::from_min_size(
                            egui::pos2(row_hdr_left, y),
                            Vec2::new(row_hdr_w, h),
                        )),
                    )
                } else {
                    frozen_rowhead.clone()
                };
                let fg = row_num_fg(r, is_row_sel);
                let g = self.caches.cf_inputs.header_galley_emphasized_with_atlas(
                    &painter,
                    if is_row_sel { &head_font_sel } else { &head_font },
                    head_fonts_gen,
                    &head_font_atlas,
                    false,
                    r,
                    fg,
                    is_row_sel,
                );
                let pos = Align2::CENTER_CENTER
                    .anchor_size(
                        egui::pos2(row_hdr_left + row_hdr_w * 0.5, y + h / 2.0),
                        g.size(),
                    )
                    .min;
                label_painter.galley(pos, g, fg);
            }
            if y >= origin.y + hh {
                lines.horizontal(&mut grid_mesh, row_hdr_left, origin.x + head_w, y, header_line);
                if self.doc.view.show_gridlines {
                    lines.horizontal(
                        &mut grid_mesh,
                        origin.x + head_w,
                        origin.x + avail.x,
                        y,
                        grid_line,
                    );
                }
            }
        }
        // 行号栏的裁剪：冻结带以下的才画（不然半个滚出去的行号会压在冻结行上）
        let gutter_clip = Rect::from_min_max(
            egui::pos2(row_hdr_left, origin.y + hh + frozen_h),
            egui::pos2(origin.x + head_w, resp.rect.max.y),
        );
        let gutter = painter.with_clip_rect(gutter_clip.intersect(painter.clip_rect()));
        for &r in body_rows {
            let y = view.y.body(r);
            let h = rows.size(r);
            let is_row_sel = row_selected(r);
            if header_a11y && h >= 1.0 {
                let row_sel = is_row_sel;
                let label = self.caches.cf_inputs.header_a11y_label(false, r, row_sel);
                Self::publish_header_a11y_str(
                    ctx,
                    resp.id.with(("rh", r)),
                    Rect::from_min_size(egui::pos2(row_hdr_left, y), Vec2::new(row_hdr_w, h)),
                    label,
                    false,
                    row_sel,
                );
            }
            if h <= 0.0 {
                continue;
            }
            if y + h > origin.y + hh + frozen_h {
                let is_row_hov = !is_row_sel && hovered_row_header == Some((false, r));
                if is_row_sel && row_hdr_w > 0.0 {
                    gutter.rect_filled(
                        Rect::from_min_size(egui::pos2(row_hdr_left, y), Vec2::new(row_hdr_w, h)),
                        0.0,
                        head_sel,
                    );
                    let bar = Rect::from_min_max(
                        egui::pos2((origin.x + head_w - header_accent_w).max(row_hdr_left), y),
                        egui::pos2(origin.x + head_w, y + h),
                    )
                    .intersect(gutter_clip)
                    .intersect(root_clip);
                    if bar.is_positive() {
                        header_accent_mesh.add_colored_rect(bar, header_accent_col);
                    }
                } else if is_row_hov && row_hdr_w > 0.0 {
                    gutter.rect_filled(
                        Rect::from_min_size(egui::pos2(row_hdr_left, y), Vec2::new(row_hdr_w, h)),
                        0.0,
                        head_hover_bg,
                    );
                }
                if let Some((gs, ge, _)) = hovered_row_group
                    && r >= gs
                    && r <= ge
                    && row_hdr_w > 0.0
                {
                    gutter.rect_filled(
                        Rect::from_min_size(egui::pos2(row_hdr_left, y), Vec2::new(2.5, h)),
                        0.0,
                        grid_pal.accent,
                    );
                }
                if self.doc.view.show_headings && h >= 8.0 {
                    let label_painter = if h < 14.0 {
                        gutter.with_clip_rect(
                            gutter.clip_rect().intersect(Rect::from_min_size(
                                egui::pos2(row_hdr_left, y),
                                Vec2::new(row_hdr_w, h),
                            )),
                        )
                    } else {
                        gutter.clone()
                    };
                    let fg = row_num_fg(r, is_row_sel);
                    let g = self.caches.cf_inputs.header_galley_emphasized_with_atlas(
                        &painter,
                        if is_row_sel { &head_font_sel } else { &head_font },
                        head_fonts_gen,
                        &head_font_atlas,
                        false,
                        r,
                        fg,
                        is_row_sel,
                    );
                    let pos = Align2::CENTER_CENTER
                        .anchor_size(
                            egui::pos2(row_hdr_left + row_hdr_w * 0.5, y + h / 2.0),
                            g.size(),
                        )
                        .min;
                    label_painter.galley(pos, g, fg);
                }
                // 这一行被滚到冻结带里时，线要压在冻结带下沿，不能画进冻结行
                let ly = y.max(origin.y + hh + frozen_h);
                lines.horizontal(&mut grid_mesh, row_hdr_left, origin.x + head_w, ly, header_line);
                if self.doc.view.show_gridlines {
                    lines.horizontal(
                        &mut grid_mesh,
                        origin.x + head_w,
                        origin.x + avail.x,
                        ly,
                        grid_line,
                    );
                }
            }
        }
        // 独立分级大纲轨道的分隔边界
        if outline_metrics.col_gutter_h > 0.0 {
            lines.horizontal(&mut grid_mesh, origin.x, origin.x + avail.x, col_hdr_top, header_line);
        }
        if outline_metrics.row_gutter_w > 0.0 {
            lines.vertical(&mut grid_mesh, row_hdr_left, origin.y, origin.y + avail.y, header_line);
        }
        // 行列标头与表体沿用标头分隔线，跨主题保持相同的边界层级。
        lines.vertical(
            &mut grid_mesh,
            origin.x + head_w,
            origin.y,
            origin.y + avail.y,
            header_line,
        );
        lines.horizontal(
            &mut grid_mesh,
            origin.x,
            origin.x + avail.x,
            origin.y + hh,
            header_line,
        );
        if !grid_mesh.is_empty() {
            painter.add(egui::Shape::mesh(grid_mesh));
        }
        if !header_accent_mesh.is_empty() {
            painter.add(egui::Shape::mesh(header_accent_mesh));
        }

        // 左上角全选角标（始终位于纯列标与纯行号交汇处，不被分级按钮遮挡；支持全选强调与悬停微亮）
        if self.doc.view.show_headings && row_hdr_w > 0.0 && col_hdr_h > 0.0 {
            let all_selected = sr1 == 0 && sc1 == 0 && sr2 == 1_048_575 && sc2 == 16_383;
            let corner_rect = Rect::from_min_max(
                egui::pos2(row_hdr_left, col_hdr_top),
                egui::pos2(origin.x + head_w - lines.pixel, origin.y + hh - lines.pixel),
            );
            if all_selected && corner_rect.is_positive() {
                painter.rect_filled(corner_rect, 0.0, head_sel);
            } else if hovered_select_all && corner_rect.is_positive() {
                painter.rect_filled(corner_rect, 0.0, head_hover_bg);
            }
            let tri_col = if all_selected {
                grid_pal.accent
            } else if hovered_select_all {
                grid_pal.text_weak
            } else {
                grid_pal.text_muted
            };
            let x2 = origin.x + head_w - 4.0;
            let y2 = origin.y + hh - 4.0;
            painter.add(egui::Shape::convex_polygon(
                vec![
                    egui::pos2(x2, y2 - 7.5),
                    egui::pos2(x2, y2),
                    egui::pos2(x2 - 7.5, y2),
                ],
                tri_col,
                Stroke::NONE,
            ));
        }

        // 独立列/行分级大纲轨道绘制：括号连线 + 起点折钩 + 成员圆点 + [-]/[+] 按钮 + 角落 [1][2]... 级别按钮
        if outline_metrics.col_gutter_h > 0.0 || outline_metrics.row_gutter_w > 0.0 {
            let sh = self.wb.sheet(self.sheet_idx);
            let ppp = painter.pixels_per_point();
            let base_line_col = grid_pal.header_text.lerp_to_gamma(grid_pal.text, 0.28);
            let base_dot_col = grid_pal.header_text.lerp_to_gamma(grid_pal.text, 0.22);

            if dumping {
                dump.push(format!(
                    "outline-gutter col_h={:.1} row_w={:.1} col_lv={} row_lv={}",
                    outline_metrics.col_gutter_h,
                    outline_metrics.row_gutter_w,
                    outline_metrics.col_levels,
                    outline_metrics.row_levels
                ));
            }

            // 1) 列分级大纲轨道（支持冻结列 + 正文列两个视口带）
            if outline_metrics.col_gutter_h > 0.0 {
                let mut draw_col_pane = |frozen: bool, pane_cols: &[u32]| {
                    let (pmin, pmax, clo, chi) = col_pane_bounds(frozen);
                    if chi <= clo {
                        return;
                    }
                    let clip = Rect::from_min_max(
                        egui::pos2(clo, origin.y),
                        egui::pos2(chi, col_hdr_top),
                    );
                    let p_ol = painter.with_clip_rect(clip.intersect(painter.clip_rect()));
                    let pos_of = |c: u32| if frozen { view.x.frozen(c) } else { view.x.body(c) };
                    let size_of = |c: u32| cols.size(c) * size_scale;

                    let Some((&vis_min, &vis_max)) = pane_cols.first().zip(pane_cols.last()) else {
                        return;
                    };
                    for (gs, ge, glv) in outline.visible_cols(vis_min, vis_max, sum_right) {
                        let all_hidden = sh.hidden_cols.covers_range(gs, ge);
                        let span = compute_outline_group_span(
                            gs, ge, sum_right, 16_383, all_hidden, pmin, pmax, clo, chi, pos_of, size_of,
                        );
                        if span.line.is_none() && span.btn_center.is_none() {
                            continue;
                        }
                        let ty = snap_px(outline_metrics.col_track_y(origin.y, glv), ppp);
                        let hovered = hovered_col_group == Some((gs, ge, glv));
                        let stroke_col = if hovered { grid_pal.accent } else { base_line_col };
                        let stroke_w: f32 = if hovered { 2.0 } else { 1.5 };

                        if hovered
                            && let Some((x1, x2)) = span.line
                        {
                            p_ol.rect_filled(
                                Rect::from_min_max(
                                    egui::pos2(x1, ty - OUTLINE_TRACK * 0.36),
                                    egui::pos2(x2, ty + OUTLINE_TRACK * 0.36),
                                ),
                                2.0,
                                grid_pal.accent_tint,
                            );
                        }
                        if let Some((x1, x2)) = span.line {
                            p_ol.line_segment(
                                [egui::pos2(x1, ty), egui::pos2(x2, ty)],
                                Stroke::new(stroke_w, stroke_col),
                            );
                        }
                        if let Some(cx) = span.cap_pos {
                            let sx = snap_px(cx, ppp);
                            p_ol.line_segment(
                                [egui::pos2(sx, ty), egui::pos2(sx, (ty + OUTLINE_TICK).min(col_hdr_top - 1.0))],
                                Stroke::new(stroke_w, stroke_col),
                            );
                        }
                        if let Some(bc) = span.btn_center {
                            let brect = Rect::from_center_size(
                                egui::pos2(snap_px(bc, ppp), ty),
                                Vec2::splat(OUTLINE_BTN),
                            );
                            paint_outline_toggle_btn(&p_ol, brect, all_hidden, hovered, &grid_pal, lines.pixel);
                        }
                        if dumping {
                            dump.push(format!(
                                "col-outline-group pane={} start={} end={} lv={} hidden={} line={:?} cap={:?} btn={:?}",
                                if frozen { "frozen" } else { "body" },
                                gs, ge, glv, all_hidden, span.line, span.cap_pos, span.btn_center
                            ));
                        }
                    }

                    // 成员列圆点（落在成员最高层级 + 1 的轨道上，避让该位置的 [-]/[+] 按钮）
                    for &c in pane_cols {
                        let lv = sh.col_levels.get(&c).copied().unwrap_or(0);
                        if lv == 0 {
                            continue;
                        }
                        let dot_track = lv + 1;
                        if outline.has_col_button_at(c, dot_track, sum_right) {
                            continue;
                        }
                        let w = size_of(c);
                        if w < 4.0 {
                            continue;
                        }
                        let cx = pos_of(c) + w * 0.5;
                        if cx < clo || cx > chi {
                            continue;
                        }
                        let cy = snap_px(outline_metrics.col_track_y(origin.y, dot_track), ppp);
                        let dot_hov = hovered_col_group
                            .is_some_and(|(gs, ge, glv)| c >= gs && c <= ge && glv <= lv);
                        p_ol.circle_filled(
                            egui::pos2(cx, cy),
                            if dot_hov { OUTLINE_DOT_R + 0.4 } else { OUTLINE_DOT_R },
                            if dot_hov { grid_pal.accent } else { base_dot_col },
                        );
                    }
                };
                if fx > 0 && body_x > origin.x + head_w {
                    draw_col_pane(true, frozen_cols);
                    let sx = snap_hairline(body_x, ppp);
                    painter.line_segment(
                        [egui::pos2(sx, origin.y), egui::pos2(sx, col_hdr_top)],
                        Stroke::new(lines.pixel, header_line),
                    );
                }
                draw_col_pane(false, body_cols);
            }

            // 2) 行分级大纲轨道（支持冻结行 + 正文行两个视口带）
            if outline_metrics.row_gutter_w > 0.0 {
                let mut draw_row_pane = |frozen: bool, pane_rows: &[u32]| {
                    let (pmin, pmax, clo, chi) = row_pane_bounds(frozen);
                    if chi <= clo {
                        return;
                    }
                    let clip = Rect::from_min_max(
                        egui::pos2(origin.x, clo),
                        egui::pos2(row_hdr_left, chi),
                    );
                    let p_ol = painter.with_clip_rect(clip.intersect(painter.clip_rect()));
                    let pos_of = |r: u32| if frozen { view.y.frozen(r) } else { view.y.body(r) };
                    let size_of = |r: u32| rows.size(r) * size_scale;

                    let Some((&vis_min, &vis_max)) = pane_rows.first().zip(pane_rows.last()) else {
                        return;
                    };
                    for (gs, ge, glv) in outline.visible_rows(vis_min, vis_max, sum_below) {
                        let all_hidden = sh.hidden_rows_user.covers_range(gs, ge);
                        let span = compute_outline_group_span(
                            gs, ge, sum_below, 1_048_575, all_hidden, pmin, pmax, clo, chi, pos_of, size_of,
                        );
                        if span.line.is_none() && span.btn_center.is_none() {
                            continue;
                        }
                        let tx = snap_px(outline_metrics.row_track_x(origin.x, glv), ppp);
                        let hovered = hovered_row_group == Some((gs, ge, glv));
                        let stroke_col = if hovered { grid_pal.accent } else { base_line_col };
                        let stroke_w: f32 = if hovered { 2.0 } else { 1.5 };

                        if hovered
                            && let Some((y1, y2)) = span.line
                        {
                            p_ol.rect_filled(
                                Rect::from_min_max(
                                    egui::pos2(tx - OUTLINE_TRACK * 0.36, y1),
                                    egui::pos2(tx + OUTLINE_TRACK * 0.36, y2),
                                ),
                                2.0,
                                grid_pal.accent_tint,
                            );
                        }
                        if let Some((y1, y2)) = span.line {
                            p_ol.line_segment(
                                [egui::pos2(tx, y1), egui::pos2(tx, y2)],
                                Stroke::new(stroke_w, stroke_col),
                            );
                        }
                        if let Some(cy) = span.cap_pos {
                            let sy = snap_px(cy, ppp);
                            p_ol.line_segment(
                                [egui::pos2(tx, sy), egui::pos2((tx + OUTLINE_TICK).min(row_hdr_left - 1.0), sy)],
                                Stroke::new(stroke_w, stroke_col),
                            );
                        }
                        if let Some(bc) = span.btn_center {
                            let brect = Rect::from_center_size(
                                egui::pos2(tx, snap_px(bc, ppp)),
                                Vec2::splat(OUTLINE_BTN),
                            );
                            paint_outline_toggle_btn(&p_ol, brect, all_hidden, hovered, &grid_pal, lines.pixel);
                        }
                        if dumping {
                            dump.push(format!(
                                "row-outline-group pane={} start={} end={} lv={} hidden={} line={:?} cap={:?} btn={:?}",
                                if frozen { "frozen" } else { "body" },
                                gs, ge, glv, all_hidden, span.line, span.cap_pos, span.btn_center
                            ));
                        }
                    }

                    // 成员行圆点（落在成员最高层级 + 1 的轨道上，避让该位置的 [-]/[+] 按钮）
                    for &r in pane_rows {
                        let lv = sh.row_levels.get(&r).copied().unwrap_or(0);
                        if lv == 0 {
                            continue;
                        }
                        let dot_track = lv + 1;
                        if outline.has_row_button_at(r, dot_track, sum_below) {
                            continue;
                        }
                        let h = size_of(r);
                        if h < 4.0 {
                            continue;
                        }
                        let cy = pos_of(r) + h * 0.5;
                        if cy < clo || cy > chi {
                            continue;
                        }
                        let cx = snap_px(outline_metrics.row_track_x(origin.x, dot_track), ppp);
                        let dot_hov = hovered_row_group
                            .is_some_and(|(gs, ge, glv)| r >= gs && r <= ge && glv <= lv);
                        p_ol.circle_filled(
                            egui::pos2(cx, cy),
                            if dot_hov { OUTLINE_DOT_R + 0.4 } else { OUTLINE_DOT_R },
                            if dot_hov { grid_pal.accent } else { base_dot_col },
                        );
                    }
                };
                if fy > 0 && body_y > origin.y + hh {
                    draw_row_pane(true, frozen_rows);
                    let sy = snap_hairline(body_y, ppp);
                    painter.line_segment(
                        [egui::pos2(origin.x, sy), egui::pos2(row_hdr_left, sy)],
                        Stroke::new(lines.pixel, header_line),
                    );
                }
                draw_row_pane(false, body_rows);
            }

            // 3) 左上角层级切换按钮（列分级按钮与列轨道水平对齐，行分级按钮与行轨道垂直对齐）
            let mut draw_level_btn = |rect: Rect, is_rows: bool, k: u8, max_lv: u8| {
                let hovered = outline_hover_pos.is_some_and(|p| rect.contains(p));
                let clicked = outline_click_pos.is_some_and(|p| rect.contains(p));
                if hovered {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    outline_tooltip = Some((
                        egui::pos2(rect.right() + 6.0, rect.bottom() + 4.0),
                        format_outline_level_tooltip(!is_rows, k, max_lv),
                    ));
                }
                let bg = if hovered { grid_pal.hover } else { grid_pal.grid_bg };
                let border = if hovered { grid_pal.accent } else { header_line };
                painter.rect_filled(rect, 1.5, bg);
                painter.rect_stroke(rect, 1.5, Stroke::new(lines.pixel.max(1.0), border), egui::StrokeKind::Inside);
                painter.text(
                    rect.center(),
                    egui::Align2::CENTER_CENTER,
                    k.to_string(),
                    egui::FontId::proportional(11.0),
                    if hovered { grid_pal.accent } else { head_fg },
                );
                if clicked {
                    pending_level_hit = Some((is_rows, k));
                }
            };
            if outline_metrics.col_levels > 0 {
                let cx = row_hdr_left + row_hdr_w * 0.5;
                for k in 1..=outline_metrics.col_levels + 1 {
                    let cy = snap_px(outline_metrics.col_track_y(origin.y, k), ppp);
                    let rect = Rect::from_center_size(egui::pos2(cx, cy), Vec2::new(14.0, 13.0));
                    draw_level_btn(rect, false, k, outline_metrics.col_levels);
                }
            }
            if outline_metrics.row_levels > 0 {
                let cy = col_hdr_top + col_hdr_h * 0.5;
                for k in 1..=outline_metrics.row_levels + 1 {
                    let cx = snap_px(outline_metrics.row_track_x(origin.x, k), ppp);
                    let rect = Rect::from_center_size(egui::pos2(cx, cy), Vec2::new(13.0, 14.0));
                    draw_level_btn(rect, true, k, outline_metrics.row_levels);
                }
            }
        }

        // 隐藏行/列的表头双线与微箭头标记（WPS/Excel 视觉识别与悬停提示）
        let mut hidden_gaps = HiddenHeaderGaps::default();
        if self.doc.view.show_headings {
            if fx > 0 && frozen_colhead_clip.width() > 0.0 {
                let pane_max = if is_split { 16_383 } else { fx - 1 };
                hidden_gaps.frozen_cols = collect_hidden_header_gaps(
                    cols,
                    frozen_cols,
                    |c| view.x.frozen(c),
                    frozen_colhead_clip.left(),
                    frozen_colhead_clip.right(),
                    0,
                    pane_max,
                    size_scale,
                );
            }
            let body_col_min = if !is_split && fx > 0 && !frozen_cols.is_empty() {
                fx
            } else {
                0
            };
            hidden_gaps.body_cols = collect_hidden_header_gaps(
                cols,
                body_cols,
                |c| view.x.body(c),
                colhead_clip.left(),
                colhead_clip.right(),
                body_col_min,
                16_383,
                size_scale,
            );
            if fy > 0 && frozen_rowhead_clip.height() > 0.0 {
                let pane_max = if is_split { 1_048_575 } else { fy - 1 };
                hidden_gaps.frozen_rows = collect_hidden_header_gaps(
                    rows,
                    frozen_rows,
                    |r| view.y.frozen(r),
                    frozen_rowhead_clip.top(),
                    frozen_rowhead_clip.bottom(),
                    0,
                    pane_max,
                    size_scale,
                );
            }
            let body_row_min = if !is_split && fy > 0 && !frozen_rows.is_empty() {
                fy
            } else {
                0
            };
            hidden_gaps.body_rows = collect_hidden_header_gaps(
                rows,
                body_rows,
                |r| view.y.body(r),
                gutter_clip.top(),
                gutter_clip.bottom(),
                body_row_min,
                1_048_575,
                size_scale,
            );

            let can_hover_tip = !dumping
                && !self.chrome.dialog_modal
                && !self.chrome.palette_open
                && !self.chrome.file_menu_open
                && self.interaction.ctx_menu.is_none()
                && self.interaction.col_drag.is_none()
                && self.interaction.row_drag.is_none()
                && self.interaction.header_sel_drag.is_none()
                && self.interaction.header_move.is_none()
                && resp.hovered();
            let hover_pos = can_hover_tip
                .then(|| ui.ctx().pointer_interact_pos())
                .flatten()
                .filter(|&p| {
                    !self.interaction.ctx_rects.iter().any(|r| r.contains(p))
                        && !ui_kit::pointer_over_floating_window(ctx, p)
                });
            let mut hovered_col_gap: Option<HiddenHeaderGap> = None;
            let mut hovered_row_gap: Option<HiddenHeaderGap> = None;
            let mut header_tooltip: Option<(egui::Pos2, String)> = None;
            let sh = self.wb.sheet(self.sheet_idx);
            if let Some(p) = hover_pos {
                let in_col_head = view.in_col_header(p);
                let in_row_head = view.in_row_header(p);
                if in_col_head {
                    let gaps = hidden_gaps.col_gaps_at(view, p.x);
                    match hit_header_divider(p.x, gaps, &view.x, origin.x + head_w, 3.5) {
                        Some(HeaderDividerHit::HiddenGap(gap)) => {
                            hovered_col_gap = Some(gap);
                            header_tooltip = Some((
                                egui::pos2(p.x + 8.0, origin.y + hh + 4.0),
                                format_hidden_gap_tooltip(sh, true, gap),
                            ));
                        }
                        None => {
                            let c = view.x.index_at(p.x);
                            let w = cols.size(c);
                            if w > 0.0 && w < 16.0 {
                                header_tooltip = Some((
                                    egui::pos2(p.x + 8.0, origin.y + hh + 4.0),
                                    format!("列 {}（列宽 {:.0} 像素）", col_label(c), sh.cols.size(c)),
                                ));
                            }
                        }
                        _ => {}
                    }
                } else if in_row_head {
                    let gaps = hidden_gaps.row_gaps_at(view, p.y);
                    match hit_header_divider(p.y, gaps, &view.y, origin.y + hh, 3.5) {
                        Some(HeaderDividerHit::HiddenGap(gap)) => {
                            hovered_row_gap = Some(gap);
                            header_tooltip = Some((
                                egui::pos2(origin.x + head_w + 6.0, p.y - 10.0),
                                format_hidden_gap_tooltip(sh, false, gap),
                            ));
                        }
                        None => {
                            let r = view.y.index_at(p.y);
                            let h = rows.size(r);
                            if h > 0.0 && h < 12.0 {
                                header_tooltip = Some((
                                    egui::pos2(origin.x + head_w + 6.0, p.y - 10.0),
                                    format!("第 {} 行（行高 {:.0} 像素）", r + 1, sh.rows.size(r)),
                                ));
                            }
                        }
                        _ => {}
                    }
                }
            }

            let base_hidden_line = match grid_pal.theme {
                theme::AppTheme::HighContrast => grid_pal.accent,
                theme::AppTheme::Dark => grid_pal.header_bg.lerp_to_gamma(grid_pal.header_text, 0.72),
                _ => grid_pal.header_bg.lerp_to_gamma(grid_pal.header_text, 0.65),
            };
            let paint_col_gap = |p_hdr: &egui::Painter, clip: Rect, gap: HiddenHeaderGap| {
                let hovered = hovered_col_gap == Some(gap);
                let selected = col_range_selected(gap.start, gap.end);
                let line_col = if hovered || selected {
                    grid_pal.accent
                } else {
                    base_hidden_line
                };
                let slit_fill = if hovered {
                    grid_pal.accent_tint
                } else {
                    grid_pal.grid_bg
                };
                let (raw_l, raw_r) = if gap.leading {
                    (clip.left() + 1.0, clip.left() + 4.0)
                } else if gap.trailing && gap.pos + 2.0 > clip.right() {
                    (clip.right() - 4.0, clip.right() - 1.0)
                } else {
                    (gap.pos - 1.5, gap.pos + 1.5)
                };
                let ppp = p_hdr.pixels_per_point().max(1.0);
                let x_l = snap_hairline(raw_l, ppp);
                let x_r = snap_hairline(raw_r, ppp)
                    .max(x_l + 2.5_f32.max(lines.pixel * 2.0));
                p_hdr.rect_filled(
                    Rect::from_min_max(egui::pos2(x_l, col_hdr_top), egui::pos2(x_r, origin.y + hh)),
                    0.0,
                    slit_fill,
                );
                let stroke = Stroke::new(lines.pixel, line_col);
                p_hdr.line_segment([egui::pos2(x_l, col_hdr_top), egui::pos2(x_l, origin.y + hh)], stroke);
                p_hdr.line_segment([egui::pos2(x_r, col_hdr_top), egui::pos2(x_r, origin.y + hh)], stroke);
                let cy = col_hdr_top + col_hdr_h.max(12.0) * 0.5;
                let arrow_h = 2.5;
                let arrow_w = 2.5;
                if !gap.leading
                    && x_l - 4.5 >= clip.left()
                    && (gap.prev_size >= 18.0 || gap.prev_size <= 0.0 || hovered)
                {
                    p_hdr.add(egui::Shape::convex_polygon(
                        vec![
                            egui::pos2(x_l - 1.0, cy - arrow_h),
                            egui::pos2(x_l - 1.0, cy + arrow_h),
                            egui::pos2(x_l - 1.0 - arrow_w, cy),
                        ],
                        line_col,
                        Stroke::NONE,
                    ));
                }
                if (!gap.trailing || x_r + 4.5 <= clip.right())
                    && (gap.next_size >= 18.0 || gap.next_size <= 0.0 || hovered)
                {
                    p_hdr.add(egui::Shape::convex_polygon(
                        vec![
                            egui::pos2(x_r + 1.0, cy - arrow_h),
                            egui::pos2(x_r + 1.0, cy + arrow_h),
                            egui::pos2(x_r + 1.0 + arrow_w, cy),
                        ],
                        line_col,
                        Stroke::NONE,
                    ));
                }
            };
            let paint_row_gap = |p_hdr: &egui::Painter, clip: Rect, gap: HiddenHeaderGap| {
                let hovered = hovered_row_gap == Some(gap);
                let selected = row_range_selected(gap.start, gap.end);
                let has_manual_or_zero = sh.hidden_rows_user.intersects_range(gap.start, gap.end)
                    || crate::axis_has_zero_in_range(&sh.rows, gap.start, gap.end);
                let filter_only = !has_manual_or_zero && sh.hidden_rows.intersects_range(gap.start, gap.end);
                let line_col = if hovered {
                    if filter_only { grid_pal.info_fg } else { grid_pal.accent }
                } else if filter_only {
                    grid_pal.info_fg
                } else if selected {
                    grid_pal.accent
                } else {
                    base_hidden_line
                };
                let slit_fill = if hovered {
                    if filter_only { grid_pal.info_bg } else { grid_pal.accent_tint }
                } else {
                    grid_pal.grid_bg
                };
                let (raw_t, raw_b) = if gap.leading {
                    (clip.top() + 1.0, clip.top() + 4.0)
                } else if gap.trailing && gap.pos + 2.0 > clip.bottom() {
                    (clip.bottom() - 4.0, clip.bottom() - 1.0)
                } else {
                    (gap.pos - 1.5, gap.pos + 1.5)
                };
                let ppp = p_hdr.pixels_per_point().max(1.0);
                let y_t = snap_hairline(raw_t, ppp);
                let y_b = snap_hairline(raw_b, ppp)
                    .max(y_t + 2.5_f32.max(lines.pixel * 2.0));
                p_hdr.rect_filled(
                    Rect::from_min_max(egui::pos2(row_hdr_left, y_t), egui::pos2(origin.x + head_w, y_b)),
                    0.0,
                    slit_fill,
                );
                let stroke = Stroke::new(lines.pixel, line_col);
                p_hdr.line_segment([egui::pos2(row_hdr_left, y_t), egui::pos2(origin.x + head_w, y_t)], stroke);
                p_hdr.line_segment([egui::pos2(row_hdr_left, y_b), egui::pos2(origin.x + head_w, y_b)], stroke);
                let cx = row_hdr_left + 4.5;
                let arrow_w = 2.5;
                let arrow_h = 2.5;
                if !gap.leading
                    && y_t - 4.0 >= clip.top()
                    && (gap.prev_size >= 12.0 || gap.prev_size <= 0.0 || hovered)
                {
                    p_hdr.add(egui::Shape::convex_polygon(
                        vec![
                            egui::pos2(cx - arrow_w, y_t - 1.0),
                            egui::pos2(cx + arrow_w, y_t - 1.0),
                            egui::pos2(cx, y_t - 1.0 - arrow_h),
                        ],
                        line_col,
                        Stroke::NONE,
                    ));
                }
                if (!gap.trailing || y_b + 4.0 <= clip.bottom())
                    && (gap.next_size >= 12.0 || gap.next_size <= 0.0 || hovered)
                {
                    p_hdr.add(egui::Shape::convex_polygon(
                        vec![
                            egui::pos2(cx - arrow_w, y_b + 1.0),
                            egui::pos2(cx + arrow_w, y_b + 1.0),
                            egui::pos2(cx, y_b + 1.0 + arrow_h),
                        ],
                        line_col,
                        Stroke::NONE,
                    ));
                }
            };

            for &gap in &hidden_gaps.frozen_cols {
                paint_col_gap(&frozen_colhead, frozen_colhead_clip, gap);
                if dumping {
                    dump.push(format!(
                        "hidden-col-gap start={} end={} x={:.1} leading={} trailing={}",
                        gap.start, gap.end, gap.pos, gap.leading, gap.trailing
                    ));
                }
            }
            for &gap in &hidden_gaps.body_cols {
                paint_col_gap(&colhead, colhead_clip, gap);
                if dumping {
                    dump.push(format!(
                        "hidden-col-gap start={} end={} x={:.1} leading={} trailing={}",
                        gap.start, gap.end, gap.pos, gap.leading, gap.trailing
                    ));
                }
            }
            for &gap in &hidden_gaps.frozen_rows {
                paint_row_gap(&frozen_rowhead, frozen_rowhead_clip, gap);
                if dumping {
                    dump.push(format!(
                        "hidden-row-gap start={} end={} y={:.1} leading={} trailing={}",
                        gap.start, gap.end, gap.pos, gap.leading, gap.trailing
                    ));
                }
            }
            for &gap in &hidden_gaps.body_rows {
                paint_row_gap(&gutter, gutter_clip, gap);
                if dumping {
                    dump.push(format!(
                        "hidden-row-gap start={} end={} y={:.1} leading={} trailing={}",
                        gap.start, gap.end, gap.pos, gap.leading, gap.trailing
                    ));
                }
            }
            if let Some((anchor, tip)) = outline_tooltip.or(header_tooltip) {
                paint_header_tooltip_pill(ctx, "header_hidden_gap_tooltip", anchor, &tip);
            }
        }

        let outline_revision = self.wb.sheet(self.sheet_idx).outline_revision();
        if !readonly
            && (pending_level_hit.is_some() || !pending_col_toggle.is_empty() || !pending_toggle.is_empty())
            && self.finish_edit_for_sheet_command()
            && self.wb.sheet(self.sheet_idx).outline_revision() == outline_revision
        {
            if let Some((is_rows, k)) = pending_level_hit {
                self.set_outline_level(is_rows, k);
            }
            for (start, end) in pending_col_toggle {
                self.toggle_outline_group(false, start, end);
            }
            for (start, end) in pending_toggle {
                self.toggle_outline_group(true, start, end);
            }
        }
        if dumping {
            dump.push(format!("head_sel cols={sc1}..{sc2} rows={sr1}..{sr2}"));
        }
        ((sr1, sc1, sr2, sc2), hidden_gaps)
    }
}
