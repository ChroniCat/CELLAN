//! 出版级 GPU 交互图表渲染引擎（支持 22 种图表、8 套主题、回归趋势线、参考线、
//! 误差线、极值/增幅徽章、智能防撞标签、零延迟十字准线、富 Tooltip 与图例交互隔离）。

use eframe::egui::{self, Align2, Color32, FontId, Pos2, Rect, Sense, Stroke, Vec2};
use sheetcore::chart_engine::{
    box_whisker_is_category_grouped, chart_has_visible_data_labels, chart_label_capabilities,
    compose_data_label, compute_axis_scale, compute_axis_scale_with_headroom, compute_box_whisker,
    compute_error_bar_deltas, compute_funnel, compute_histogram, compute_insight_summary,
    compute_treemap, compute_trendline, waterfall_bars, effective_label_position,
    format_chart_number, format_percent, layout_pie_callouts, pie_labels_use_callout,
    resolve_reference_line, theme_spec, AxisScale, ChartThemeSpec, ResolvedRefLine,
    WaterfallBarKind,
};
use sheetcore::charts::{
    AxisConfig, BlankPolicy, Chart, ChartKind, ChartThemeId, LineDash, MarkerStyle, RefLineAxis,
    Series,
};
use sheetcore::model::DateSystem;

pub const PALETTE: [Color32; 8] = [
    Color32::from_rgb(37, 99, 235),
    Color32::from_rgb(14, 165, 233),
    Color32::from_rgb(245, 158, 11),
    Color32::from_rgb(16, 185, 129),
    Color32::from_rgb(139, 92, 246),
    Color32::from_rgb(239, 68, 68),
    Color32::from_rgb(236, 72, 153),
    Color32::from_rgb(20, 184, 166),
];

#[inline]
fn rgb(c: [u8; 3]) -> Color32 {
    Color32::from_rgb(c[0], c[1], c[2])
}

#[inline]
fn rgba(c: [u8; 3], a: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(c[0], c[1], c[2], a)
}

#[inline]
fn effective_custom_rgb(c: [u8; 3], th: &ChartThemeSpec) -> [u8; 3] {
    if !th.is_dark {
        return c;
    }
    if crate::theme::contrast_ratio(rgb(c), rgb(th.plot_bg)) < 3.0 {
        let is_hc = crate::theme::current_theme() == crate::theme::AppTheme::HighContrast;
        lift_color_for_dark_surface(c, is_hc)
    } else {
        c
    }
}

#[inline]
fn effective_series_rgb(chart: &Chart, th: &ChartThemeSpec, idx: usize) -> [u8; 3] {
    if let Some(c) = chart.series.get(idx).and_then(|s| s.color) {
        return effective_custom_rgb(c, th);
    }
    th.palette[idx % th.palette.len()]
}

#[inline]
fn series_color_in(chart: &Chart, th: &ChartThemeSpec, idx: usize) -> Color32 {
    rgb(effective_series_rgb(chart, th, idx))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HoverFocusTarget {
    Series(usize),
    PieSlice(usize),
}

#[derive(Clone, Copy, Debug)]
struct SeriesFocus {
    target: HoverFocusTarget,
    t: f32,
}

impl SeriesFocus {
    #[inline]
    fn is_focused_series(self, si: usize) -> bool {
        self.target == HoverFocusTarget::Series(si)
    }

    #[inline]
    fn is_focused_slice(self, pi: usize) -> bool {
        matches!(self.target, HoverFocusTarget::PieSlice(target)
            if target == pi || (target <= u32::MAX as usize && target == (pi as u32) as usize))
    }

    #[inline]
    fn dim_factor(self) -> f32 {
        let min_alpha = if crate::theme::current_theme() == crate::theme::AppTheme::HighContrast {
            0.34
        } else {
            0.24
        };
        1.0 - (1.0 - min_alpha) * self.t.clamp(0.0, 1.0)
    }

    #[inline]
    fn apply_series_color(self, si: usize, col: Color32) -> Color32 {
        if self.is_focused_series(si) {
            col
        } else {
            col.gamma_multiply(self.dim_factor())
        }
    }

    #[inline]
    fn apply_slice_color(self, pi: usize, col: Color32) -> Color32 {
        if self.is_focused_slice(pi) {
            col
        } else {
            col.gamma_multiply(self.dim_factor())
        }
    }
}

/// 计算柱形/条形图单端圆角：仅圆角数据值末端，坐标轴基线端严格保持 0px 直角紧贴坐标轴。
/// - 垂直柱形（非堆积）：向上延伸圆角 `nw/ne`，向下延伸圆角 `sw/se`。
/// - 水平条形（非堆积）：向右延伸圆角 `ne/se`，向左延伸圆角 `nw/sw`。
fn single_end_bar_corner_radius(
    bar_r: Rect,
    vertical: bool,
    positive_dir: bool,
    enabled: bool,
    base_radius: u8,
) -> egui::CornerRadius {
    if !enabled || base_radius == 0 {
        return egui::CornerRadius::ZERO;
    }
    let max_r = (bar_r.width().min(bar_r.height()) * 0.5).floor().max(0.0) as u8;
    let r = base_radius.min(max_r);
    if r == 0 {
        return egui::CornerRadius::ZERO;
    }
    if vertical {
        if positive_dir {
            egui::CornerRadius {
                nw: r,
                ne: r,
                sw: 0,
                se: 0,
            }
        } else {
            egui::CornerRadius {
                nw: 0,
                ne: 0,
                sw: r,
                se: r,
            }
        }
    } else if positive_dir {
        egui::CornerRadius {
            nw: 0,
            ne: r,
            sw: 0,
            se: r,
        }
    } else {
        egui::CornerRadius {
            nw: r,
            ne: 0,
            sw: r,
            se: 0,
        }
    }
}

#[inline]
pub(crate) fn contrast_text_color(bg: Color32) -> Color32 {
    crate::theme::best_contrast_ink(bg, Color32::from_rgb(11, 15, 25), Color32::WHITE)
}

fn series_label_name(s: &Series, si: usize) -> String {
    if s.name.is_empty() {
        format!("系列 {}", si + 1)
    } else {
        s.name.clone()
    }
}

fn cat_label_name(s: &Series, i: usize) -> String {
    s.cats
        .get(i)
        .filter(|c| !c.is_empty())
        .cloned()
        .unwrap_or_else(|| format!("{}", i + 1))
}

fn chart_value_label_fmt<'a>(chart: &'a Chart, s: &Series, raw_y1_fmt: &'a str) -> &'a str {
    if !chart.label_opts.num_fmt.is_empty() {
        chart.label_opts.num_fmt.as_str()
    } else if s.secondary {
        chart.y2_axis.num_fmt.as_str()
    } else {
        raw_y1_fmt
    }
}

struct LabelPlacer {
    placed: Vec<Rect>,
    max_labels: usize,
}

impl LabelPlacer {
    fn new(max_labels: usize) -> Self {
        Self {
            placed: Vec::with_capacity(max_labels.min(64)),
            max_labels,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn try_place_text(
        &mut self,
        cv: &mut ChartCanvas<'_>,
        pos: Pos2,
        anchor: Align2,
        text: String,
        font_id: FontId,
        color: Color32,
        bounds: Rect,
        pad: f32,
    ) -> bool {
        if text.is_empty() || self.placed.len() >= self.max_labels {
            return false;
        }
        let mut scaled_font = font_id;
        scaled_font.size = (scaled_font.size * cv.font_scale).clamp(7.0, 36.0);
        let galley = cv.painter.layout_no_wrap(text, scaled_font, color);
        let size = galley.size();
        let mut rect = anchor.anchor_size(pos, size);
        if bounds.width() >= size.x {
            if rect.min.x < bounds.min.x {
                rect = rect.translate(Vec2::new(bounds.min.x - rect.min.x, 0.0));
            } else if rect.max.x > bounds.max.x {
                rect = rect.translate(Vec2::new(bounds.max.x - rect.max.x, 0.0));
            }
        }
        if bounds.height() >= size.y {
            if rect.min.y < bounds.min.y {
                rect = rect.translate(Vec2::new(0.0, bounds.min.y - rect.min.y));
            } else if rect.max.y > bounds.max.y {
                rect = rect.translate(Vec2::new(0.0, bounds.max.y - rect.max.y));
            }
        }
        let expanded = rect.expand(pad);
        if self.placed.iter().any(|r| r.intersects(expanded)) {
            return false;
        }
        self.placed.push(rect);
        cv.shapes.push(egui::Shape::galley(rect.min, galley, color));
        true
    }
}

fn point_label_anchor(p: Pos2, pos_code: &str, offset: f32) -> (Pos2, Align2) {
    match pos_code {
        "b" | "inBase" => (Pos2::new(p.x, p.y + offset), Align2::CENTER_TOP),
        "l" => (Pos2::new(p.x - offset, p.y), Align2::RIGHT_CENTER),
        "r" => (Pos2::new(p.x + offset, p.y), Align2::LEFT_CENTER),
        "ctr" => (p, Align2::CENTER_CENTER),
        _ => (Pos2::new(p.x, p.y - offset), Align2::CENTER_BOTTOM),
    }
}

fn vertical_bar_label_anchor(
    bar_r: Rect,
    positive: bool,
    stacked: bool,
    pos_code: &str,
    bar_col: Color32,
    text_fg: Color32,
) -> (Pos2, Align2, Color32) {
    let eff = if pos_code.is_empty() {
        if stacked { "ctr" } else { "outEnd" }
    } else {
        pos_code
    };
    let inside_fg = if bar_r.height() >= 12.0 && bar_r.width() >= 10.0 {
        contrast_text_color(bar_col)
    } else {
        text_fg
    };
    match eff {
        "ctr" => (bar_r.center(), Align2::CENTER_CENTER, inside_fg),
        "inEnd" => {
            if positive {
                (
                    Pos2::new(bar_r.center().x, (bar_r.min.y + 2.5).min(bar_r.center().y)),
                    Align2::CENTER_TOP,
                    inside_fg,
                )
            } else {
                (
                    Pos2::new(bar_r.center().x, (bar_r.max.y - 2.5).max(bar_r.center().y)),
                    Align2::CENTER_BOTTOM,
                    inside_fg,
                )
            }
        }
        "inBase" => {
            if positive {
                (
                    Pos2::new(bar_r.center().x, (bar_r.max.y - 2.5).max(bar_r.center().y)),
                    Align2::CENTER_BOTTOM,
                    inside_fg,
                )
            } else {
                (
                    Pos2::new(bar_r.center().x, (bar_r.min.y + 2.5).min(bar_r.center().y)),
                    Align2::CENTER_TOP,
                    inside_fg,
                )
            }
        }
        _ => {
            if positive {
                (Pos2::new(bar_r.center().x, bar_r.min.y - 2.5), Align2::CENTER_BOTTOM, text_fg)
            } else {
                (Pos2::new(bar_r.center().x, bar_r.max.y + 2.5), Align2::CENTER_TOP, text_fg)
            }
        }
    }
}

fn horizontal_bar_label_anchor(
    bar_r: Rect,
    positive: bool,
    stacked: bool,
    pos_code: &str,
    bar_col: Color32,
    text_fg: Color32,
) -> (Pos2, Align2, Color32) {
    let eff = if pos_code.is_empty() {
        if stacked { "ctr" } else { "outEnd" }
    } else {
        pos_code
    };
    let inside_fg = if bar_r.width() >= 20.0 && bar_r.height() >= 11.0 {
        contrast_text_color(bar_col)
    } else {
        text_fg
    };
    match eff {
        "ctr" => (bar_r.center(), Align2::CENTER_CENTER, inside_fg),
        "inEnd" => {
            if positive {
                (
                    Pos2::new((bar_r.max.x - 4.0).max(bar_r.center().x), bar_r.center().y),
                    Align2::RIGHT_CENTER,
                    inside_fg,
                )
            } else {
                (
                    Pos2::new((bar_r.min.x + 4.0).min(bar_r.center().x), bar_r.center().y),
                    Align2::LEFT_CENTER,
                    inside_fg,
                )
            }
        }
        "inBase" => {
            if positive {
                (
                    Pos2::new((bar_r.min.x + 4.0).min(bar_r.center().x), bar_r.center().y),
                    Align2::LEFT_CENTER,
                    inside_fg,
                )
            } else {
                (
                    Pos2::new((bar_r.max.x - 4.0).max(bar_r.center().x), bar_r.center().y),
                    Align2::RIGHT_CENTER,
                    inside_fg,
                )
            }
        }
        _ => {
            if positive {
                (Pos2::new(bar_r.max.x + 4.0, bar_r.center().y), Align2::LEFT_CENTER, text_fg)
            } else {
                (Pos2::new(bar_r.min.x - 4.0, bar_r.center().y), Align2::RIGHT_CENTER, text_fg)
            }
        }
    }
}

/// 将深色画布上过暗的浅色主题系列色温和提亮，保持色相与辨识度，避免暗底吞色。
fn lift_color_for_dark_surface(c: [u8; 3], high_contrast: bool) -> [u8; 3] {
    let r = c[0] as f32;
    let g = c[1] as f32;
    let b = c[2] as f32;
    let lum = 0.299 * r + 0.587 * g + 0.114 * b;
    let min_lum = if high_contrast { 132.0 } else { 104.0 };
    if lum >= min_lum {
        return c;
    }
    let max_ch = r.max(g).max(b);
    let min_ch = r.min(g).min(b);
    let target = if max_ch - min_ch < 16.0 {
        [220.0f32, 226.0, 236.0]
    } else {
        let scale = 245.0 / max_ch.max(1.0);
        [
            (r * scale).clamp(90.0, 250.0),
            (g * scale).clamp(90.0, 250.0),
            (b * scale).clamp(90.0, 250.0),
        ]
    };
    let target_lum = 0.299 * target[0] + 0.587 * target[1] + 0.114 * target[2];
    let t = ((min_lum - lum) / (target_lum - lum).max(1.0)).clamp(0.0, 0.92);
    [
        (r + (target[0] - r) * t).round().clamp(0.0, 255.0) as u8,
        (g + (target[1] - g) * t).round().clamp(0.0, 255.0) as u8,
        (b + (target[2] - b) * t).round().clamp(0.0, 255.0) as u8,
    ]
}

/// 单色主题在深色画布上反转明度阶梯，保留清晰灰度区分度。
fn invert_monochrome_for_dark(c: [u8; 3], high_contrast: bool) -> [u8; 3] {
    let inv = 255u8.saturating_sub(c[0]);
    let lo = if high_contrast { 136u8 } else { 104u8 };
    let v = lo + ((inv as u32 * (238 - lo) as u32) / 255) as u8;
    [v, v, v]
}

/// 解析渲染时生效的图表配色：
/// - 在浅色 / 护眼模式下严格保留全部 8 套出版主题原色；
/// - 在深色模式（`dark_canvas == true`）下，保留 `DarkBi` 原样不变，将所有 7 套浅色图表主题优雅适配至深色画布；
///   当深色模式启用白纸画布（`dark_canvas == false`）且图表背景透明时，保持浅色可读文字与坐标轴，避免白底白字；
/// - 在高对比度模式下，包括 `DarkBi` 在内的所有主题统一提升文字、边框、坐标轴与系列色对比度；
/// - SVG / PDF / OOXML 导出与打印仍直接调用 `sheetcore::chart_engine::theme_spec`，不受界面主题影响。
pub(crate) fn effective_chart_theme_for_surface(
    theme_id: ChartThemeId,
    transparent_bg: bool,
    pal: crate::theme::ThemePalette,
    dark_canvas: bool,
) -> ChartThemeSpec {
    let mut th = theme_spec(theme_id);
    let is_hc = pal.theme == crate::theme::AppTheme::HighContrast;
    if is_hc && th.is_dark {
        // Keep DarkBi canvas/palette identity intact while lifting low-contrast secondary text, axis & border in HC.
        th.border = [pal.card_border.r(), pal.card_border.g(), pal.card_border.b()];
        th.axis_line = [224, 224, 224];
        th.subtitle_fg = [pal.text_weak.r(), pal.text_weak.g(), pal.text_weak.b()];
        th.text_fg = [pal.text.r(), pal.text.g(), pal.text.b()];
        th.muted_fg = [pal.text_weak.r(), pal.text_weak.g(), pal.text_weak.b()];
        return th;
    }
    let should_adapt_dark =
        pal.theme.is_dark() && !th.is_dark && !(transparent_bg && !dark_canvas);
    if should_adapt_dark {
        if is_hc {
            let bg_c = if transparent_bg { pal.grid_bg } else { pal.card_bg };
            let plot_c = if transparent_bg {
                pal.grid_bg
            } else {
                pal.surface_subtle()
            };
            th.bg = [bg_c.r(), bg_c.g(), bg_c.b()];
            th.plot_bg = [plot_c.r(), plot_c.g(), plot_c.b()];
            th.border = [pal.card_border.r(), pal.card_border.g(), pal.card_border.b()];
            th.grid = [110, 110, 110];
            th.minor_grid = [68, 68, 68];
            th.axis_line = [224, 224, 224];
        } else {
            // Use the inspector surface for cards, keep authored tints for themed
            // cards and leave transparent charts on the grid.
            let rgb = |c: egui::Color32| [c.r(), c.g(), c.b()];
            let plot = if transparent_bg { pal.grid_bg } else { pal.surface_subtle() };
            th.bg = rgb(if transparent_bg { pal.grid_bg } else { pal.card_bg });
            th.plot_bg = rgb(plot);
            th.border = rgb(pal.card_border);
            th.grid = rgb(pal.grid_line.lerp_to_gamma(pal.card_border, 0.75));
            th.minor_grid = rgb(plot.lerp_to_gamma(pal.grid_line, 0.8));
            th.axis_line = rgb(pal.text_muted);
            if !transparent_bg {
                match theme_id {
                    ChartThemeId::Financial => {
                        th.bg = [36, 35, 34];
                        th.plot_bg = [30, 29, 28];
                        th.border = [64, 61, 56];
                        th.grid = [62, 59, 54];
                        th.minor_grid = [46, 44, 41];
                        th.axis_line = [122, 118, 112];
                    }
                    ChartThemeId::Executive => {
                        th.bg = [28, 33, 44];
                        th.plot_bg = [23, 28, 38];
                        th.border = [52, 62, 78];
                        th.grid = [50, 60, 78];
                        th.minor_grid = [37, 45, 60];
                        th.axis_line = [108, 124, 148];
                    }
                    ChartThemeId::Morandi => {
                        th.bg = [38, 36, 35];
                        th.plot_bg = [32, 31, 30];
                        th.border = [68, 64, 60];
                        th.grid = [64, 60, 56];
                        th.minor_grid = [48, 45, 43];
                        th.axis_line = [126, 120, 114];
                    }
                    ChartThemeId::Monochrome => {
                        th.bg = [32, 32, 34];
                        th.plot_bg = [26, 26, 28];
                        th.border = [62, 62, 66];
                        th.grid = [58, 58, 62];
                        th.minor_grid = [44, 44, 47];
                        th.axis_line = [120, 120, 126];
                    }
                    _ => {}
                }
            }
        }
        th.title_fg = [pal.text.r(), pal.text.g(), pal.text.b()];
        th.subtitle_fg = [pal.text_weak.r(), pal.text_weak.g(), pal.text_weak.b()];
        th.text_fg = [pal.text.r(), pal.text.g(), pal.text.b()];
        th.muted_fg = [pal.text_weak.r(), pal.text_weak.g(), pal.text_weak.b()];

        if theme_id == ChartThemeId::Monochrome {
            for c in &mut th.palette {
                *c = invert_monochrome_for_dark(*c, is_hc);
            }
            th.pos_color = invert_monochrome_for_dark(th.pos_color, is_hc);
            th.neg_color = invert_monochrome_for_dark(th.neg_color, is_hc);
            th.total_color = invert_monochrome_for_dark(th.total_color, is_hc);
        } else {
            for c in &mut th.palette {
                *c = lift_color_for_dark_surface(*c, is_hc);
            }
            th.pos_color = lift_color_for_dark_surface(th.pos_color, is_hc);
            th.neg_color = lift_color_for_dark_surface(th.neg_color, is_hc);
            th.total_color = lift_color_for_dark_surface(th.total_color, is_hc);
        }
        th.is_dark = true;
    }
    th
}

pub(crate) fn effective_chart_theme_for_id(
    theme_id: ChartThemeId,
    transparent_bg: bool,
) -> ChartThemeSpec {
    let pal = crate::theme::palette();
    effective_chart_theme_for_surface(theme_id, transparent_bg, pal, pal.is_dark_canvas())
}

#[cfg(test)]
fn effective_chart_theme(chart: &Chart) -> ChartThemeSpec {
    effective_chart_theme_for_id(chart.style.theme, chart.style.transparent_bg)
}

fn effective_chart_theme_on(chart: &Chart, dark_canvas: bool) -> ChartThemeSpec {
    let mut th = effective_chart_theme_for_surface(
        chart.style.theme,
        chart.style.transparent_bg,
        crate::theme::palette(),
        dark_canvas,
    );
    sheetcore::chart_engine::apply_custom_style_to_theme(&mut th, &chart.style);
    th
}

#[inline]
fn chart_title_font(ctx: Option<&egui::Context>) -> FontId {
    ctx.map_or_else(
        || FontId::proportional(14.0),
        |c| crate::ui_kit::ui_bold_in(c, 14.0),
    )
}

#[inline]
fn chart_subtitle_font() -> FontId {
    FontId::proportional(11.0)
}

#[inline]
fn chart_legend_font(ctx: Option<&egui::Context>) -> FontId {
    ctx.map_or_else(
        || FontId::proportional(11.0),
        |c| crate::ui_kit::medium_in(c, 11.0),
    )
}

#[inline]
fn chart_badge_font(ctx: Option<&egui::Context>) -> FontId {
    ctx.map_or_else(
        || FontId::proportional(11.0),
        |c| crate::ui_kit::medium_in(c, 11.0),
    )
}

#[inline]
fn chart_axis_title_font(ctx: Option<&egui::Context>) -> FontId {
    ctx.map_or_else(
        || FontId::proportional(11.0),
        |c| crate::ui_kit::medium_in(c, 11.0),
    )
}

#[inline]
fn chart_emphasis_small_font(ctx: Option<&egui::Context>) -> FontId {
    ctx.map_or_else(
        || FontId::proportional(11.0),
        |c| crate::ui_kit::medium_in(c, 11.0),
    )
}

#[inline]
fn chart_kpi_value_font(ctx: Option<&egui::Context>, size: f32) -> FontId {
    ctx.map_or_else(
        || FontId::proportional(size),
        |c| crate::ui_kit::ui_bold_in(c, size),
    )
}

fn measure_text_w(painter: Option<&egui::Painter>, text: &str, font: &FontId) -> f32 {
    if text.is_empty() {
        return 0.0;
    }
    if let Some(p) = painter {
        p.layout_no_wrap(text.to_string(), font.clone(), Color32::WHITE)
            .size()
            .x
    } else {
        text.chars()
            .map(|ch| if ch.is_ascii() { font.size * 0.58 } else { font.size * 1.02 })
            .sum()
    }
}

fn truncate_to_width(
    painter: Option<&egui::Painter>,
    text: &str,
    font: &FontId,
    max_w: f32,
) -> (String, f32) {
    let full_w = measure_text_w(painter, text, font);
    if full_w <= max_w {
        return (text.to_string(), full_w);
    }
    let ell_w = measure_text_w(painter, "…", font);
    if max_w <= ell_w + 1.0 {
        return ("…".to_string(), ell_w);
    }
    let chars: Vec<char> = text.chars().collect();
    let mut lo = 0usize;
    let mut hi = chars.len();
    while lo < hi {
        let mid = (lo + hi + 1) / 2;
        let mut cand: String = chars[..mid].iter().collect();
        cand.push('…');
        if measure_text_w(painter, &cand, font) <= max_w {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let mut out: String = chars[..lo].iter().collect();
    out.push('…');
    let w = measure_text_w(painter, &out, font);
    (out, w)
}

fn scaled_chart_font(mut font: FontId, scale: f32) -> FontId {
    font.size = (font.size * scale).clamp(7.0, 36.0);
    font
}

struct ChartCanvas<'a> {
    painter: &'a egui::Painter,
    shapes: Vec<egui::Shape>,
    font_scale: f32,
}

impl<'a> ChartCanvas<'a> {
    #[inline]
    fn rect_filled(&mut self, rect: Rect, cr: impl Into<egui::CornerRadius>, fill: Color32) {
        self.shapes.push(egui::Shape::rect_filled(rect, cr, fill));
    }

    #[inline]
    fn rect_stroke(
        &mut self,
        rect: Rect,
        cr: impl Into<egui::CornerRadius>,
        stroke: impl Into<Stroke>,
        kind: egui::StrokeKind,
    ) {
        self.shapes
            .push(egui::Shape::rect_stroke(rect, cr, stroke, kind));
    }

    #[inline]
    fn line_segment(&mut self, pts: [Pos2; 2], stroke: impl Into<Stroke>) {
        self.shapes.push(egui::Shape::line_segment(pts, stroke));
    }

    #[inline]
    fn dashed_segment(&mut self, a: Pos2, b: Pos2, stroke: Stroke, dash: LineDash) {
        match dash {
            LineDash::Solid => self.line_segment([a, b], stroke),
            LineDash::Dash => self.shapes.extend(egui::Shape::dashed_line(&[a, b], stroke, 6.0, 4.0)),
            LineDash::Dot => self.shapes.extend(egui::Shape::dashed_line(&[a, b], stroke, 2.0, 3.0)),
            LineDash::DashDot => {
                self.shapes.extend(egui::Shape::dashed_line_with_offset(
                    &[a, b],
                    stroke,
                    &[6.0, 2.0],
                    &[3.0, 3.0],
                    0.0,
                ));
            }
        }
    }

    #[inline]
    fn dashed_polyline(&mut self, pts: &[Pos2], stroke: Stroke, dash: LineDash) {
        if pts.len() < 2 {
            return;
        }
        match dash {
            LineDash::Solid => self.shapes.push(egui::Shape::line(pts.to_vec(), stroke)),
            LineDash::Dash => self.shapes.extend(egui::Shape::dashed_line(pts, stroke, 6.0, 4.0)),
            LineDash::Dot => self.shapes.extend(egui::Shape::dashed_line(pts, stroke, 2.0, 3.0)),
            LineDash::DashDot => {
                self.shapes.extend(egui::Shape::dashed_line_with_offset(
                    pts,
                    stroke,
                    &[6.0, 2.0],
                    &[3.0, 3.0],
                    0.0,
                ));
            }
        }
    }

    #[inline]
    fn circle_filled(&mut self, center: Pos2, radius: f32, fill: Color32) {
        self.shapes
            .push(egui::Shape::circle_filled(center, radius, fill));
    }

    #[inline]
    fn circle_stroke(&mut self, center: Pos2, radius: f32, stroke: Stroke) {
        self.shapes
            .push(egui::Shape::circle_stroke(center, radius, stroke));
    }

    #[inline]
    fn marker(&mut self, p: Pos2, radius: f32, style: MarkerStyle, color: Color32, bg: Color32) {
        match style {
            MarkerStyle::None => {}
            MarkerStyle::Auto | MarkerStyle::Circle => {
                self.circle_filled(p, radius, bg);
                self.circle_stroke(p, radius, Stroke::new(1.6_f32, color));
            }
            MarkerStyle::Square => {
                let r = Rect::from_center_size(p, Vec2::splat(radius * 1.9));
                self.rect_filled(r, 1.0, bg);
                self.rect_stroke(r, 1.0, Stroke::new(1.5_f32, color), egui::StrokeKind::Inside);
            }
            MarkerStyle::Diamond => {
                let d = radius * 1.25;
                let pts = vec![
                    Pos2::new(p.x, p.y - d),
                    Pos2::new(p.x + d, p.y),
                    Pos2::new(p.x, p.y + d),
                    Pos2::new(p.x - d, p.y),
                ];
                self.shapes.push(egui::Shape::convex_polygon(pts, color, Stroke::new(1.0_f32, bg)));
            }
            MarkerStyle::Triangle => {
                let d = radius * 1.3;
                let pts = vec![
                    Pos2::new(p.x, p.y - d),
                    Pos2::new(p.x + d * 0.95, p.y + d * 0.8),
                    Pos2::new(p.x - d * 0.95, p.y + d * 0.8),
                ];
                self.shapes.push(egui::Shape::convex_polygon(pts, color, Stroke::new(1.0_f32, bg)));
            }
        }
    }

    #[inline]
    fn text(
        &mut self,
        pos: Pos2,
        anchor: Align2,
        text: impl ToString,
        font_id: FontId,
        color: Color32,
    ) -> Rect {
        let scaled_font = scaled_chart_font(font_id, self.font_scale);
        let galley = self.painter.layout_no_wrap(text.to_string(), scaled_font, color);
        let rect = anchor.anchor_size(pos, galley.size());
        self.shapes
            .push(egui::Shape::galley(rect.min, galley, color));
        rect
    }

    #[inline]
    fn add(&mut self, shape: egui::Shape) {
        self.shapes.push(shape);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LegendSwatch {
    Box,
    LineMarker(MarkerStyle),
    ScatterMarker(MarkerStyle),
}

impl LegendSwatch {
    #[inline]
    fn width_with_gap(self) -> f32 {
        match self {
            LegendSwatch::Box => 14.0,
            LegendSwatch::LineMarker(_) => 20.0,
            LegendSwatch::ScatterMarker(_) => 15.0,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct LegendEntry {
    pub index: usize,
    pub rect: Rect,
    pub label: String,
    pub color: Color32,
    pub hidden: bool,
    pub is_pie_slice: bool,
    pub swatch: LegendSwatch,
}

/// 布局几何结果（供静态渲染与实时交互命中测试共享，保证坐标 100% 一致）
#[allow(dead_code)]
#[derive(Clone, Debug)]
pub(crate) struct ChartLayout {
    pub card: Rect,
    pub inner: Rect,
    pub title_rect: Option<Rect>,
    pub plot: Rect,
    pub legend_items: Vec<LegendEntry>,
    pub has_y2: bool,
    pub has_pareto: bool,
    // Reuse the scales measured for axis labels in both drawing and hit tests.
    scatter: Option<ScatterScales>,
}

impl ChartLayout {
    fn translated(mut self, delta: Vec2, card: Rect) -> Self {
        self.card = card;
        if delta != Vec2::ZERO {
            self.inner = self.inner.translate(delta);
            self.title_rect = self.title_rect.map(|r| r.translate(delta));
            self.plot = self.plot.translate(delta);
            for item in &mut self.legend_items {
                item.rect = item.rect.translate(delta);
            }
        }
        self
    }
}

#[inline]
fn quantize_size(size: Vec2) -> (i32, i32) {
    ((size.x * 4.0).round() as i32, (size.y * 4.0).round() as i32)
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ChartViewCacheCounters {
    layout_builds: usize,
    derived_builds: usize,
    plot_layer_builds: usize,
    scatter_grid_builds: usize,
}

#[cfg(test)]
thread_local! {
    static CACHE_COUNTERS: std::cell::Cell<ChartViewCacheCounters> =
        const { std::cell::Cell::new(ChartViewCacheCounters { layout_builds: 0, derived_builds: 0, plot_layer_builds: 0, scatter_grid_builds: 0 }) };
}

#[cfg(test)]
fn bump_counter(f: impl FnOnce(&mut ChartViewCacheCounters)) {
    CACHE_COUNTERS.with(|c| {
        let mut v = c.get();
        f(&mut v);
        c.set(v);
    });
}

#[cfg(test)]
fn read_counters() -> ChartViewCacheCounters {
    CACHE_COUNTERS.with(|c| c.get())
}

const DERIVED_CACHE_CAP: usize = 8;
const LAYOUT_CACHE_CAP: usize = 16;
const PLOT_LAYERS_CACHE_CAP: usize = 8;
const SCATTER_GRID_CACHE_CAP: usize = 2;
const SCATTER_GRID_MAX_CACHED_PTS: usize = 260_000;
const SCATTER_GRID_THRESHOLD: usize = 512;
const RADAR_MAX_SPOKES: usize = 360;

fn radar_peak(s: &Series, n: usize, spoke: usize) -> Option<(usize, f64)> {
    let count = n.min(RADAR_MAX_SPOKES);
    let mut peak = None;
    for i in spoke * n / count..((spoke + 1) * n / count).min(s.vals.len()) {
        let v = s.vals[i];
        if v.is_finite() && peak.is_none_or(|(_, best)| v > best) { peak = Some((i, v)); }
    }
    peak
}

#[derive(Default)]
struct ChartDerivedEntry {
    key: (u64, u64),
    box_whisker: Option<std::sync::Arc<Vec<sheetcore::chart_engine::BoxStats>>>,
    waterfall: Option<std::sync::Arc<Vec<sheetcore::chart_engine::WaterfallBar>>>,
    histogram: Option<std::sync::Arc<Vec<sheetcore::chart_engine::HistogramBin>>>,
    funnel: Option<std::sync::Arc<Vec<sheetcore::chart_engine::FunnelStage>>>,
    treemap_top12: Option<std::sync::Arc<Vec<String>>>,
    treemap_tiles: Option<((i32, i32), std::sync::Arc<Vec<sheetcore::chart_engine::TreemapTile>>)>,
    cartesian_scales: Option<std::sync::Arc<(AxisScale, AxisScale, Vec<f64>)>>,
    scatter_scales: Option<Option<ScatterScales>>,
    radar_bounds: Option<(f64, f64)>,
}

#[derive(Clone, PartialEq)]
struct LayoutCacheKey {
    chart_uid: u64,
    content_hash: u64,
    size_q: (i32, i32),
    date_sys: DateSystem,
    app_theme: u8,
    is_en: bool,
    has_painter: bool,
    fonts_gen: u64,
    ppp_q: u32,
    font_atlas: Option<crate::grid_render_cache::FontAtlasId>,
}

struct LayoutCacheEntry {
    key: LayoutCacheKey,
    local_layout: ChartLayout,
}

#[derive(Clone, PartialEq)]
struct PlotLayersKey {
    chart_uid: u64,
    content_hash: u64,
    size_q: (i32, i32),
    date_sys: DateSystem,
    app_theme: u8,
    dark_canvas: bool,
    is_en: bool,
    fonts_gen: u64,
    ppp_q: u32,
    font_atlas: Option<crate::grid_render_cache::FontAtlasId>,
}

struct CachedSeriesLayer {
    target_idx: usize,
    is_pie_slice: bool,
    is_line_pass: bool,
    allow_lw_boost: bool,
    shapes: Vec<egui::Shape>,
}

struct CachedPlotLayers {
    bg_shapes: Vec<egui::Shape>,
    fg_shapes: Vec<egui::Shape>,
    series_layers: Vec<CachedSeriesLayer>,
    placed_labels: Vec<(usize, bool, egui::Shape)>,
    rem_pie_shapes: Vec<egui::Shape>,
}

struct PlotLayersEntry {
    key: PlotLayersKey,
    layers: std::sync::Arc<CachedPlotLayers>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FocusedOverlayKey {
    delta_bits: [u32; 2],
    plot_bits: [u32; 4],
    target: HoverFocusTarget,
    focus_t_bits: u32,
    trans_focus_only: bool,
    bg_rgb: [u8; 3],
    plot_bg_rgb: [u8; 3],
}

struct FocusedOverlayCacheEntry {
    layers: std::sync::Weak<CachedPlotLayers>,
    key: FocusedOverlayKey,
    shapes: std::sync::Arc<[egui::Shape]>,
}

#[derive(Clone, Copy)]
struct GridPt {
    order: u32,
    series: u16,
    point_idx: u32,
    lx: f32,
    dy: f32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ScatterGridKey {
    chart_uid: u64,
    content_hash: u64,
    plot_size_bits: (u32, u32),
}

struct ScatterHitGrid {
    key: ScatterGridKey,
    cols: usize,
    rows: usize,
    cell_w: f32,
    cell_h: f32,
    aabb_min_x: f32,
    aabb_min_y: f32,
    aabb_max_x: f32,
    aabb_max_y: f32,
    offsets: Vec<u32>,
    points: Vec<GridPt>,
}

thread_local! {
    static DERIVED_STATS_CACHE: std::cell::RefCell<Vec<ChartDerivedEntry>> =
        const { std::cell::RefCell::new(Vec::new()) };
    static LAYOUT_CACHE: std::cell::RefCell<Vec<LayoutCacheEntry>> =
        const { std::cell::RefCell::new(Vec::new()) };
    static PLOT_LAYERS_CACHE: std::cell::RefCell<Vec<PlotLayersEntry>> =
        const { std::cell::RefCell::new(Vec::new()) };
    static FOCUSED_OVERLAY_CACHE: std::cell::RefCell<Option<FocusedOverlayCacheEntry>> =
        const { std::cell::RefCell::new(None) };
    static SCATTER_GRID_CACHE: std::cell::RefCell<Vec<std::sync::Arc<ScatterHitGrid>>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

fn with_derived_entry<R>(
    chart: &Chart,
    content_hash: u64,
    f: impl FnOnce(&mut ChartDerivedEntry) -> R,
) -> R {
    let key = (chart.uid.raw(), content_hash);
    DERIVED_STATS_CACHE.with(|cell| {
        let mut list = cell.borrow_mut();
        if let Some(pos) = list.iter().position(|e| e.key == key) {
            if pos + 1 != list.len() {
                let entry = list.remove(pos);
                list.push(entry);
            }
            return f(list.last_mut().unwrap());
        }
        if list.len() >= DERIVED_CACHE_CAP {
            list.remove(0);
        }
        list.push(ChartDerivedEntry {
            key,
            ..Default::default()
        });
        f(list.last_mut().unwrap())
    })
}

fn cached_box_whisker(
    chart: &Chart,
    content_hash: u64,
) -> std::sync::Arc<Vec<sheetcore::chart_engine::BoxStats>> {
    with_derived_entry(chart, content_hash, |e| {
        if let Some(v) = &e.box_whisker {
            return v.clone();
        }
        #[cfg(test)]
        bump_counter(|c| c.derived_builds += 1);
        let built = std::sync::Arc::new(compute_box_whisker(chart));
        e.box_whisker = Some(built.clone());
        built
    })
}

fn cached_waterfall(
    chart: &Chart,
    s: &Series,
    content_hash: u64,
) -> std::sync::Arc<Vec<sheetcore::chart_engine::WaterfallBar>> {
    with_derived_entry(chart, content_hash, |e| {
        if let Some(v) = &e.waterfall {
            return v.clone();
        }
        #[cfg(test)]
        bump_counter(|c| c.derived_builds += 1);
        let built = std::sync::Arc::new(waterfall_bars(s, &chart.analytics.waterfall_totals, &chart.analytics.waterfall_deltas));
        e.waterfall = Some(built.clone());
        built
    })
}

fn cached_histogram(
    chart: &Chart,
    s: &Series,
    content_hash: u64,
) -> std::sync::Arc<Vec<sheetcore::chart_engine::HistogramBin>> {
    with_derived_entry(chart, content_hash, |e| {
        if let Some(v) = &e.histogram {
            return v.clone();
        }
        #[cfg(test)]
        bump_counter(|c| c.derived_builds += 1);
        let built = std::sync::Arc::new(compute_histogram(
            s,
            chart.analytics.hist_bins,
            chart.analytics.show_pareto_line,
        ));
        e.histogram = Some(built.clone());
        built
    })
}

fn cached_funnel(
    chart: &Chart,
    s: &Series,
    content_hash: u64,
) -> std::sync::Arc<Vec<sheetcore::chart_engine::FunnelStage>> {
    with_derived_entry(chart, content_hash, |e| {
        if let Some(v) = &e.funnel {
            return v.clone();
        }
        #[cfg(test)]
        bump_counter(|c| c.derived_builds += 1);
        let built = std::sync::Arc::new(compute_funnel(s));
        e.funnel = Some(built.clone());
        built
    })
}

/// O(N) top-12 selection with exact stable descending-value tie breaking, avoiding a full
/// O(N log N) sort and 200k String clones just to build Treemap legend entries.
fn cached_treemap_top12(chart: &Chart, s: &Series, content_hash: u64) -> std::sync::Arc<Vec<String>> {
    with_derived_entry(chart, content_hash, |e| {
        if let Some(v) = &e.treemap_top12 {
            return v.clone();
        }
        #[cfg(test)]
        bump_counter(|c| c.derived_builds += 1);
        let mut top: Vec<(usize, f64)> = Vec::with_capacity(13);
        for (i, &v) in s.vals.iter().enumerate() {
            if !v.is_finite() || v <= 0.0 {
                continue;
            }
            if top.len() == 12 {
                let last = top[11];
                if v.total_cmp(&last.1) != std::cmp::Ordering::Greater {
                    continue;
                }
            }
            let pos = top
                .iter()
                .position(|&(ti, tv)| {
                    matches!(
                        v.total_cmp(&tv),
                        std::cmp::Ordering::Greater
                    ) || (v.total_cmp(&tv) == std::cmp::Ordering::Equal && i < ti)
                })
                .unwrap_or(top.len());
            if pos < 12 {
                top.insert(pos, (i, v));
                if top.len() > 12 {
                    top.truncate(12);
                }
            }
        }
        let labels: Vec<String> = top
            .into_iter()
            .map(|(i, _)| {
                s.cats
                    .get(i)
                    .filter(|c| !c.is_empty())
                    .cloned()
                    .unwrap_or_else(|| format!("项 {}", i + 1))
            })
            .collect();
        let built = std::sync::Arc::new(labels);
        e.treemap_top12 = Some(built.clone());
        built
    })
}

fn cached_treemap_tiles_local(
    chart: &Chart,
    s: &Series,
    plot_size: Vec2,
    content_hash: u64,
) -> std::sync::Arc<Vec<sheetcore::chart_engine::TreemapTile>> {
    let size_q = quantize_size(plot_size);
    with_derived_entry(chart, content_hash, |e| {
        if let Some((cached_sq, tiles)) = &e.treemap_tiles
            && *cached_sq == size_q
        {
            return tiles.clone();
        }
        #[cfg(test)]
        bump_counter(|c| c.derived_builds += 1);
        let built = std::sync::Arc::new(compute_treemap(s, 0.0, 0.0, plot_size.x, plot_size.y));
        e.treemap_tiles = Some((size_q, built.clone()));
        built
    })
}

fn cached_cartesian_scales(
    chart: &Chart,
    vis: &[(usize, &Series)],
    content_hash: u64,
) -> std::sync::Arc<(AxisScale, AxisScale, Vec<f64>)> {
    with_derived_entry(chart, content_hash, |e| {
        if let Some(v) = &e.cartesian_scales {
            return v.clone();
        }
        #[cfg(test)]
        bump_counter(|c| c.derived_builds += 1);
        let built = std::sync::Arc::new(compute_cartesian_scales(chart, vis));
        e.cartesian_scales = Some(built.clone());
        built
    })
}

fn cached_scatter_scales(
    chart: &Chart,
    vis: &[(usize, &Series)],
    content_hash: u64,
) -> Option<ScatterScales> {
    with_derived_entry(chart, content_hash, |e| {
        if let Some(v) = &e.scatter_scales {
            return v.clone();
        }
        #[cfg(test)]
        bump_counter(|c| c.derived_builds += 1);
        let built = scatter_scales(chart, vis);
        e.scatter_scales = Some(built.clone());
        built
    })
}

fn cached_radar_range(chart: &Chart, vis: &[(usize, &Series)], content_hash: u64) -> (f64, f64) {
    with_derived_entry(chart, content_hash, |e| {
        if let Some(v) = e.radar_bounds {
            return v;
        }
        #[cfg(test)]
        bump_counter(|c| c.derived_builds += 1);
        let bounds = sheetcore::chart_engine::radar_bounds(vis);
        e.radar_bounds = Some(bounds);
        bounds
    })
}

fn estimate_axis_label_widths(
    painter: Option<&egui::Painter>,
    chart: &Chart,
    sys: DateSystem,
    content_hash: u64,
    scatter: &mut Option<ScatterScales>,
) -> (f32, f32) {
    let font = FontId::proportional(10.0);
    let vis: Vec<(usize, &Series)> = chart
        .series
        .iter()
        .enumerate()
        .filter(|(_, s)| !s.hidden)
        .collect();
    if vis.is_empty() {
        return (32.0, 32.0);
    }
    if chart.kind.is_horizontal() {
        let cats = vis.first().map(|(_, s)| s.cats.as_slice()).unwrap_or(&[]);
        let stride = (cats.len() / 64).max(1);
        let mut max_w = 28.0f32;
        let mut i = 0usize;
        while i < cats.len() {
            max_w = max_w.max(measure_text_w(painter, &cats[i], &font));
            i += stride;
        }
        return (max_w, 0.0);
    }

    let mut y1_cfg = chart.effective_y_axis();
    if chart.kind.is_percent_stacked() && y1_cfg.num_fmt.is_empty() {
        y1_cfg.num_fmt = "0%".into();
    }
    let (sc1, sc2) = match chart.kind {
        ChartKind::Waterfall => {
            let bars = cached_waterfall(chart, vis[0].1, content_hash);
            let mut dmin = 0.0f64;
            let mut dmax = 0.0f64;
            for b in bars.iter() {
                dmin = dmin.min(b.y_start).min(b.y_end);
                dmax = dmax.max(b.y_start).max(b.y_end);
            }
            (
                compute_axis_scale(dmin, dmax, &y1_cfg, true, 5),
                AxisScale {
                    min: 0.0,
                    max: 1.0,
                    step: 1.0,
                    ticks: Vec::new(),
                    log_base: None,
                    reverse: false,
                },
            )
        }
        ChartKind::Histogram => {
            let bins = cached_histogram(chart, vis[0].1, content_hash);
            let max_c = bins.iter().map(|b| b.count).max().unwrap_or(1) as f64;
            (
                compute_axis_scale(0.0, max_c, &y1_cfg, true, 5),
                AxisScale {
                    min: 0.0,
                    max: 1.0,
                    step: 1.0,
                    ticks: Vec::new(),
                    log_base: None,
                    reverse: false,
                },
            )
        }
        ChartKind::BoxWhisker => {
            let boxes = cached_box_whisker(chart, content_hash);
            let mut lo = f64::INFINITY;
            let mut hi = f64::NEG_INFINITY;
            for b in boxes.iter() {
                lo = lo.min(b.whisker_lo);
                hi = hi.max(b.whisker_hi);
                for &o in &b.outliers {
                    lo = lo.min(o);
                    hi = hi.max(o);
                }
            }
            (
                compute_axis_scale(lo, hi, &y1_cfg, false, 5),
                AxisScale {
                    min: 0.0,
                    max: 1.0,
                    step: 1.0,
                    ticks: Vec::new(),
                    log_base: None,
                    reverse: false,
                },
            )
        }
        ChartKind::Scatter | ChartKind::Bubble => {
            *scatter = cached_scatter_scales(chart, &vis, content_hash);
            if let Some((_, ysc, y2sc, _)) = scatter.as_ref() {
                (ysc.clone(), y2sc.clone())
            } else {
                return (32.0, 32.0);
            }
        }
        _ => {
            let max_len = vis.iter().map(|(_, s)| s.vals.len()).max().unwrap_or(0);
            if max_len > 4096 {
                let stride = (max_len / 512).max(1);
                let mut lo1 = f64::INFINITY;
                let mut hi1 = f64::NEG_INFINITY;
                let mut lo2 = f64::INFINITY;
                let mut hi2 = f64::NEG_INFINITY;
                for &(_, s) in &vis {
                    let mut i = 0usize;
                    while i < s.vals.len() {
                        let v = s.vals[i];
                        if v.is_finite() {
                            if s.secondary {
                                lo2 = lo2.min(v);
                                hi2 = hi2.max(v);
                            } else {
                                lo1 = lo1.min(v);
                                hi1 = hi1.max(v);
                            }
                        }
                        i += stride;
                    }
                }
                let (dmin1, dmax1) = if chart.kind.is_percent_stacked() {
                    sheetcore::chart_engine::percent_stack_bounds(&vis)
                } else {
                    (lo1, hi1)
                };
                let hr = if chart.kind.is_percent_stacked() { 0.0 } else { 0.11 };
                let s1 = compute_axis_scale_with_headroom(
                    dmin1,
                    dmax1,
                    &y1_cfg,
                    !matches!(chart.kind, ChartKind::Line),
                    5,
                    hr,
                );
                let s2 = compute_axis_scale(lo2, hi2, &chart.y2_axis, true, 5);
                (s1, s2)
            } else {
                let scales = cached_cartesian_scales(chart, &vis, content_hash);
                (scales.0.clone(), scales.1.clone())
            }
        }
    };

    let mut left_w = 24.0f32;
    for &t in &sc1.ticks {
        let lbl = format_chart_number(t, &y1_cfg.num_fmt, sys);
        left_w = left_w.max(measure_text_w(painter, &lbl, &font));
    }
    let mut right_w = 24.0f32;
    for &t in &sc2.ticks {
        let lbl = format_chart_number(t, &chart.y2_axis.num_fmt, sys);
        right_w = right_w.max(measure_text_w(painter, &lbl, &font));
    }
    (left_w, right_w)
}

#[allow(dead_code)]
pub(crate) fn compute_chart_layout(rect: Rect, chart: &Chart) -> ChartLayout {
    compute_chart_layout_in(None, rect, chart, DateSystem::D1900)
}

pub(crate) fn compute_chart_layout_in(
    painter: Option<&egui::Painter>,
    rect: Rect,
    chart: &Chart,
    sys: DateSystem,
) -> ChartLayout {
    compute_chart_layout_in_hashed(
        painter,
        rect,
        chart,
        sys,
        chart.content_hash(),
        crate::theme::palette().is_dark_canvas(),
    )
}

fn compute_chart_layout_in_hashed(
    painter: Option<&egui::Painter>,
    rect: Rect,
    chart: &Chart,
    sys: DateSystem,
    content_hash: u64,
    dark_canvas: bool,
) -> ChartLayout {
    let key = LayoutCacheKey {
        chart_uid: chart.uid.raw(),
        content_hash,
        size_q: quantize_size(rect.size()),
        date_sys: sys,
        app_theme: (crate::theme::current_theme() as u8) | if dark_canvas { 0x80 } else { 0 },
        is_en: crate::i18n::is_en(),
        has_painter: painter.is_some(),
        fonts_gen: crate::system_fonts::generation(),
        ppp_q: painter.map_or(0, |p| (p.ctx().pixels_per_point() * 100.0).round() as u32),
        font_atlas: painter.map(|p| crate::grid_render_cache::FontAtlasId::current(p.ctx())),
    };
    let delta = rect.min.to_vec2();
    let hit = LAYOUT_CACHE.with(|cell| {
        let mut list = cell.borrow_mut();
        if let Some(pos) = list.iter().position(|e| e.key == key) {
            if pos + 1 != list.len() {
                let entry = list.remove(pos);
                list.push(entry);
            }
            return Some(list.last().unwrap().local_layout.clone());
        }
        None
    });
    if let Some(local_layout) = hit {
        return local_layout.translated(delta, rect);
    }
    #[cfg(test)]
    bump_counter(|c| c.layout_builds += 1);
    let local_rect = Rect::from_min_size(Pos2::ZERO, rect.size());
    let local_layout =
        compute_chart_layout_uncached(painter, local_rect, chart, sys, content_hash, dark_canvas);
    LAYOUT_CACHE.with(|cell| {
        let mut list = cell.borrow_mut();
        if list.len() >= LAYOUT_CACHE_CAP {
            list.remove(0);
        }
        list.push(LayoutCacheEntry {
            key,
            local_layout: local_layout.clone(),
        });
    });
    local_layout.translated(delta, rect)
}

fn compute_chart_layout_uncached(
    painter: Option<&egui::Painter>,
    rect: Rect,
    chart: &Chart,
    sys: DateSystem,
    content_hash: u64,
    dark_canvas: bool,
) -> ChartLayout {
    let ctx_opt = painter.map(|p| p.ctx());
    let scale = chart.style.effective_font_scale();
    let mut inner = rect.shrink(10.0);
    let mut title_rect = None;
    if !chart.title.is_empty() {
        let title_font = scaled_chart_font(chart_title_font(ctx_opt), scale);
        let title_h = painter
            .map(|p| {
                p.layout_no_wrap(chart.title.clone(), title_font.clone(), Color32::WHITE)
                    .size()
                    .y
                    .ceil()
                    .max(20.0)
            })
            .unwrap_or(21.0);
        let tr = Rect::from_min_max(inner.min, Pos2::new(inner.max.x, inner.min.y + title_h));
        title_rect = Some(tr);
        inner.min.y += title_h + 2.0;
    }
    if !chart.subtitle.is_empty() {
        let sub_h = painter
            .map(|p| {
                p.layout_no_wrap(chart.subtitle.clone(), scaled_chart_font(chart_subtitle_font(), scale), Color32::WHITE)
                    .size()
                    .y
                    .ceil()
                    .max(15.0)
            })
            .unwrap_or(16.0);
        inner.min.y += sub_h + 2.0;
    }
    if chart.analytics.show_summary_bar {
        inner.max.y -= 18.0;
    }

    let th = effective_chart_theme_on(chart, dark_canvas);
    let mut legend_items = Vec::new();
    let show_legend = chart.legend && !chart.series.is_empty() && !matches!(chart.kind, ChartKind::Unknown);
    if show_legend {
        let leg_font = scaled_chart_font(chart_legend_font(ctx_opt), scale);
        let leg_row_h = painter
            .map(|p| {
                p.layout_no_wrap("Ag".to_string(), leg_font.clone(), Color32::WHITE)
                    .size()
                    .y
                    .ceil()
                    .max(16.0)
                    + 2.0
            })
            .unwrap_or(18.0);
        // 按图型构建图例：饼/环/漏斗/树图展示分类色块，瀑布展示增/减/汇总，直方图展示频数/帕累托，其余展示系列
        let mut raw_entries: Vec<(usize, String, Color32, bool, bool, LegendSwatch)> = Vec::new();
        if matches!(chart.kind, ChartKind::Pie | ChartKind::Doughnut) {
            if let Some((_, s)) = chart.visible_plot_series().next() {
                for (i, &v) in s.vals.iter().enumerate() {
                    if !v.is_finite() || v <= 0.0 {
                        continue;
                    }
                    let label = s
                        .cats
                        .get(i)
                        .filter(|c| !c.is_empty())
                        .cloned()
                        .unwrap_or_else(|| format!("项 {}", i + 1));
                    let color = s
                        .point_colors
                        .iter()
                        .find(|&&(pi, _)| pi == i)
                        .map(|&(_, c)| rgb(effective_custom_rgb(c, &th)))
                        .unwrap_or_else(|| rgb(th.palette[i % th.palette.len()]));
                    raw_entries.push((i, label, color, false, true, LegendSwatch::Box));
                    if raw_entries.len() >= 12 {
                        break;
                    }
                }
            }
        } else if chart.kind == ChartKind::Waterfall {
            if chart.series.iter().any(|s| !s.hidden && s.vals.iter().any(|v| v.is_finite())) {
                raw_entries.push((
                    0,
                    crate::i18n::pick("增加", "Increase").into(),
                    rgb(th.pos_color),
                    false,
                    true,
                    LegendSwatch::Box,
                ));
                raw_entries.push((
                    1,
                    crate::i18n::pick("减少", "Decrease").into(),
                    rgb(th.neg_color),
                    false,
                    true,
                    LegendSwatch::Box,
                ));
                raw_entries.push((
                    2,
                    crate::i18n::pick("汇总", "Total").into(),
                    rgb(th.total_color),
                    false,
                    true,
                    LegendSwatch::Box,
                ));
            }
        } else if chart.kind == ChartKind::Funnel {
            if let Some(s) = chart.series.iter().find(|s| !s.hidden) {
                let stages = cached_funnel(chart, s, content_hash);
                for (i, st) in stages.iter().take(12).enumerate() {
                    raw_entries.push((
                        i,
                        st.label.clone(),
                        rgb(th.palette[i % th.palette.len()]),
                        false,
                        true,
                        LegendSwatch::Box,
                    ));
                }
            }
        } else if chart.kind == ChartKind::Treemap {
            if let Some(s) = chart.series.iter().find(|s| !s.hidden) {
                let labels = cached_treemap_top12(chart, s, content_hash);
                for (i, lbl) in labels.iter().enumerate() {
                    raw_entries.push((
                        i,
                        lbl.clone(),
                        rgb(th.palette[i % th.palette.len()]),
                        false,
                        true,
                        LegendSwatch::Box,
                    ));
                }
            }
        } else if chart.kind == ChartKind::Histogram {
            if let Some((si, s)) = chart.series.iter().enumerate().find(|(_, s)| !s.hidden)
                && s.vals.iter().any(|v| v.is_finite())
            {
                let lbl = if s.name.is_empty() {
                    crate::i18n::pick("频数", "Frequency").to_string()
                } else {
                    s.name.clone()
                };
                raw_entries.push((si, lbl, series_color_in(chart, &th, 0), false, true, LegendSwatch::Box));
                if chart.analytics.show_pareto_line {
                    raw_entries.push((
                        si + 1,
                        crate::i18n::pick("累积占比", "Cumulative %").into(),
                        rgb(th.palette[1]),
                        false,
                        true,
                        LegendSwatch::LineMarker(MarkerStyle::Circle),
                    ));
                }
            }
        } else if chart.kind == ChartKind::BoxWhisker && box_whisker_is_category_grouped(chart) {
            let boxes = cached_box_whisker(chart, content_hash);
            for (i, b) in boxes.iter().take(12).enumerate() {
                raw_entries.push((
                    i,
                    b.label.clone(),
                    rgb(th.palette[i % th.palette.len()]),
                    false,
                    true,
                    LegendSwatch::Box,
                ));
            }
        } else {
            for (i, s) in chart.series.iter().enumerate().take(12) {
                let label = if s.name.is_empty() {
                    format!("系列 {}", i + 1)
                } else {
                    s.name.clone()
                };
                let color = series_color_in(chart, &th, i);
                let sk = s.effective_kind(chart.kind);
                let swatch = match sk {
                    ChartKind::Line | ChartKind::LineStacked | ChartKind::Radar => {
                        LegendSwatch::LineMarker(s.marker)
                    }
                    ChartKind::Scatter | ChartKind::Bubble => {
                        LegendSwatch::ScatterMarker(if s.marker == MarkerStyle::Auto {
                            MarkerStyle::Circle
                        } else {
                            s.marker
                        })
                    }
                    _ => LegendSwatch::Box,
                };
                raw_entries.push((i, label, color, s.hidden, false, swatch));
            }
        }

        if !raw_entries.is_empty() {
            let pos = chart.legend_pos.as_str();
            if (pos == "r" || pos == "l") && inner.width() > 180.0 {
                let max_raw_w = raw_entries
                    .iter()
                    .map(|(_, lbl, _, _, _, sw)| {
                        sw.width_with_gap() + measure_text_w(painter, lbl, &leg_font)
                    })
                    .fold(52.0f32, f32::max);
                let lw = (max_raw_w + 14.0).clamp(76.0, (inner.width() * 0.30).clamp(84.0, 148.0));
                let lx = if pos == "r" {
                    inner.max.x - lw + 6.0
                } else {
                    inner.min.x + 2.0
                };
                let mut ly = inner.min.y + 6.0;
                for (idx, lbl, color, hidden, is_pie_slice, swatch) in raw_entries {
                    let max_txt_w = (lw - swatch.width_with_gap() - 10.0).max(24.0);
                    let (trunc, _) = truncate_to_width(painter, &lbl, &leg_font, max_txt_w);
                    let item_r = Rect::from_min_size(
                        Pos2::new(lx, ly),
                        Vec2::new(lw - 8.0, (leg_row_h - 2.0).max(16.0)),
                    );
                    legend_items.push(LegendEntry {
                        index: idx,
                        rect: item_r,
                        label: trunc,
                        color,
                        hidden,
                        is_pie_slice,
                        swatch,
                    });
                    ly += leg_row_h;
                    if ly > inner.max.y - (leg_row_h - 2.0).max(16.0) {
                        break;
                    }
                }
                if pos == "r" {
                    inner.max.x -= lw;
                } else {
                    inner.min.x += lw;
                }
            } else {
                let is_top = pos == "t";
                let avail_w = (inner.width() - 8.0).max(60.0);
                let item_gap = 12.0f32;
                let max_txt_w = (avail_w * 0.42).clamp(48.0, 136.0);
                let max_rows = if inner.height() > 180.0 { 2usize } else { 1usize };

                // 先测量并分行，再对每行做水平居中排布
                let mut rows: Vec<Vec<(usize, String, Color32, bool, bool, LegendSwatch, f32)>> =
                    vec![Vec::new()];
                let mut cur_w = 0.0f32;
                for (idx, lbl, color, hidden, is_pie_slice, swatch) in raw_entries {
                    let (trunc, tw) = truncate_to_width(painter, &lbl, &leg_font, max_txt_w);
                    let item_w = (swatch.width_with_gap() + tw + 2.0).min(avail_w);
                    let need = if rows.last().unwrap().is_empty() {
                        item_w
                    } else {
                        item_gap + item_w
                    };
                    if cur_w + need > avail_w && !rows.last().unwrap().is_empty() {
                        if rows.len() >= max_rows {
                            break;
                        }
                        rows.push(Vec::new());
                        cur_w = 0.0;
                    }
                    let add_gap = if rows.last().unwrap().is_empty() { 0.0 } else { item_gap };
                    cur_w += add_gap + item_w;
                    rows.last_mut().unwrap().push((
                        idx,
                        trunc,
                        color,
                        hidden,
                        is_pie_slice,
                        swatch,
                        item_w,
                    ));
                }
                rows.retain(|r| !r.is_empty());
                let row_h = leg_row_h;
                let total_h = rows.len() as f32 * row_h;
                let start_y = if is_top {
                    inner.min.y
                } else {
                    inner.max.y - total_h + 2.0
                };
                for (ri, row) in rows.into_iter().enumerate() {
                    let row_w: f32 = row.iter().map(|x| x.6).sum::<f32>()
                        + item_gap * row.len().saturating_sub(1) as f32;
                    let mut x = (inner.center().x - row_w * 0.5).max(inner.min.x + 2.0);
                    let ly = start_y + ri as f32 * row_h;
                    for (idx, trunc, color, hidden, is_pie_slice, swatch, item_w) in row {
                        let item_r = Rect::from_min_size(
                            Pos2::new(x, ly),
                            Vec2::new(item_w, (leg_row_h - 2.0).max(16.0)),
                        );
                        legend_items.push(LegendEntry {
                            index: idx,
                            rect: item_r,
                            label: trunc,
                            color,
                            hidden,
                            is_pie_slice,
                            swatch,
                        });
                        x += item_w + item_gap;
                    }
                }
                if is_top {
                    inner.min.y += total_h + 4.0;
                } else {
                    inner.max.y -= total_h + 4.0;
                }
            }
        }
    }

    let has_y2 = chart.has_secondary_axis() && !chart.y2_axis.hidden
        && sheetcore::chart_engine::chart_control_capabilities(chart.kind).secondary_axis;
    let has_pareto = chart.kind == ChartKind::Histogram && chart.analytics.show_pareto_line;
    let non_axis = matches!(
        chart.kind,
        ChartKind::Pie
            | ChartKind::Doughnut
            | ChartKind::Radar
            | ChartKind::Funnel
            | ChartKind::Treemap
    );
    let mut scatter = None;
    let (left_lbl_w, right_lbl_w) = if non_axis {
        (0.0, 0.0)
    } else {
        estimate_axis_label_widths(painter, chart, sys, content_hash, &mut scatter)
    };
    let y_ax = chart.effective_y_axis();
    let x_ax = chart.effective_x_axis();
    let (left_axis, bottom_axis) = if chart.kind.is_horizontal() {
        (&x_ax, &y_ax)
    } else {
        (&y_ax, &x_ax)
    };
    let left_pad = if non_axis {
        6.0
    } else if left_axis.hidden {
        10.0
    } else if chart.kind.is_horizontal() {
        (left_lbl_w + 10.0).clamp(48.0, (inner.width() * 0.28).clamp(56.0, 128.0))
    } else {
        (left_lbl_w + 12.0).clamp(40.0, (inner.width() * 0.28).max(48.0))
    };
    let right_pad = if has_y2 {
        (right_lbl_w + 12.0).clamp(44.0, (inner.width() * 0.24).max(48.0))
    } else if has_pareto {
        42.0
    } else if non_axis {
        6.0
    } else {
        12.0
    };
    let has_top_y_title = !non_axis
        && ((!left_axis.hidden && !left_axis.title.is_empty()) || (has_y2 && !chart.y2_axis.title.is_empty()));
    let top_pad = if has_top_y_title { 22.0 } else { 6.0 };
    let bottom_pad = if non_axis || bottom_axis.hidden {
        6.0
    } else {
        22.0 + if bottom_axis.title.is_empty() {
            0.0
        } else {
            15.0
        }
    };
    let plot = Rect::from_min_max(
        Pos2::new(inner.min.x + left_pad, inner.min.y + top_pad),
        Pos2::new(inner.max.x - right_pad, inner.max.y - bottom_pad),
    );
    ChartLayout {
        card: rect,
        inner,
        title_rect,
        plot,
        legend_items,
        has_y2,
        has_pareto,
        scatter,
    }
}

/// 构建图表的整套绘制图元（供 `grid_render_cache` 局部坐标缓存重放，滚动 100% 命中）
pub fn build_chart_shapes(painter: &egui::Painter, rect: Rect, chart: &Chart) -> Vec<egui::Shape> {
    build_chart_shapes_in(painter, rect, chart, DateSystem::D1900)
}

pub fn build_chart_shapes_in(
    painter: &egui::Painter,
    rect: Rect,
    chart: &Chart,
    sys: DateSystem,
) -> Vec<egui::Shape> {
    build_chart_shapes_for_surface(
        painter,
        rect,
        chart,
        sys,
        crate::theme::palette().is_dark_canvas(),
    )
}

pub fn build_chart_shapes_for_surface(
    painter: &egui::Painter,
    rect: Rect,
    chart: &Chart,
    sys: DateSystem,
    dark_canvas: bool,
) -> Vec<egui::Shape> {
    if rect.width() < 48.0 || rect.height() < 36.0 {
        return Vec::new();
    }
    let mut cv = ChartCanvas {
        painter,
        shapes: Vec::with_capacity(64),
        font_scale: chart.style.effective_font_scale(),
    };
    if chart.rotation.rem_euclid(360 * 60_000) == 0 {
        paint_chart_into(&mut cv, rect, chart, sys, dark_canvas);
        return cv.shapes;
    }
    let (local, rotation) = chart_local_rect(rect, chart);
    paint_chart_into(&mut cv, local, chart, sys, dark_canvas);
    rotate_shapes(painter, cv.shapes, rect.center(), rotation)
}

fn chart_local_rect(rect: Rect, chart: &Chart) -> (Rect, egui::emath::Rot2) {
    let angle = (chart.rotation as f32 / 60_000.).to_radians();
    let rotation = egui::emath::Rot2::from_angle(angle);
    let (sin, cos) = angle.sin_cos();
    let size = Vec2::new(
        rect.width() * cos.abs() + rect.height() * sin.abs(),
        rect.height() * cos.abs() + rect.width() * sin.abs(),
    );
    (Rect::from_center_size(rect.center(), size), rotation)
}

fn rotate_shapes(painter: &egui::Painter, shapes: Vec<egui::Shape>, center: Pos2, rotation: egui::emath::Rot2) -> Vec<egui::Shape> {
    let clip = shapes.into_iter().map(|shape| egui::epaint::ClippedShape { shape, clip_rect: Rect::EVERYTHING }).collect();
    painter.ctx().tessellate(clip, painter.ctx().pixels_per_point()).into_iter().filter_map(|item| {
        let egui::epaint::Primitive::Mesh(mut mesh) = item.primitive else { return None };
        for vertex in &mut mesh.vertices {
            vertex.pos = center + rotation * (vertex.pos - center);
        }
        Some(egui::Shape::mesh(mesh))
    }).collect()
}

/// 直接在 rect 里画一张图
pub fn paint_chart(painter: &egui::Painter, rect: Rect, chart: &Chart) {
    let shapes = build_chart_shapes(painter, rect, chart);
    if !shapes.is_empty() {
        painter.extend(shapes);
    }
}

pub fn paint_chart_for_surface(
    painter: &egui::Painter,
    rect: Rect,
    chart: &Chart,
    dark_canvas: bool,
) {
    let shapes = build_chart_shapes_for_surface(painter, rect, chart, DateSystem::D1900, dark_canvas);
    if !shapes.is_empty() {
        painter.extend(shapes);
    }
}

fn paint_chart_into(
    cv: &mut ChartCanvas<'_>,
    rect: Rect,
    chart: &Chart,
    sys: DateSystem,
    dark_canvas: bool,
) {
    let th = effective_chart_theme_on(chart, dark_canvas);
    let cr = 6.0f32;
    if !chart.style.transparent_bg {
        if chart.style.show_card_shadow {
            let pal = crate::theme::palette();
            let shadow = crate::ui_kit::card_shadow(pal, 10, 2);
            if shadow != egui::epaint::Shadow::NONE {
                cv.add(shadow.as_shape(rect, cr).into());
            }
        }
        cv.rect_filled(rect, cr, rgb(th.bg));
    }
    let show_border = !chart.style.no_border
        && (!chart.style.transparent_bg
            || chart.style.border_color.is_some()
            || chart.style.border_width_pt > 0.0);
    if show_border {
        let bw = chart.style.effective_border_width_px();
        cv.rect_stroke(rect, cr, Stroke::new(bw, rgb(th.border)), egui::StrokeKind::Inside);
    }

    if matches!(chart.kind, ChartKind::Unknown) {
        let label = if chart.title.is_empty() {
            "高级图表（已完整保留原文件部件）".to_string()
        } else {
            format!("{}（已完整保留原文件部件）", chart.title)
        };
        cv.text(
            rect.center(),
            Align2::CENTER_CENTER,
            label,
            FontId::proportional(12.0),
            rgb(th.muted_fg),
        );
        return;
    }

    let content_hash = chart.content_hash();
    let has_unfiltered_data = !chart.series.is_empty();
    let all_filtered_out = has_unfiltered_data && !chart.has_visible_data_after_filter();
    let disp_cow = chart.effective_for_display();
    let chart = disp_cow.as_ref();
    let layout = compute_chart_layout_in_hashed(Some(cv.painter), rect, chart, sys, content_hash, dark_canvas);
    let ctx = cv.painter.ctx();

    // 预计算右上角首末变化徽章几何，以便主标题避让不重叠
    let growth_badge = if chart.analytics.show_growth_badge
        && let Some(sum) = compute_insight_summary(chart, sys)
        && let Some(g) = sum.growth_pct
    {
        let up = g >= 0.0;
        let badge_col = if up { th.pos_color } else { th.neg_color };
        let arrow = if up { "▲" } else { "▼" };
        let txt = format!("{arrow} {:+.1}%", g * 100.0);
        let badge_font = chart_badge_font(Some(ctx));
        let bw = (measure_text_w(Some(cv.painter), &txt, &scaled_chart_font(badge_font.clone(), cv.font_scale)) + 14.0).clamp(58.0, 118.0);
        let badge_r = Rect::from_min_size(
            Pos2::new(rect.max.x - bw - 10.0, rect.min.y + 8.0),
            Vec2::new(bw, 19.0),
        );
        Some((badge_r, badge_col, txt, badge_font))
    } else {
        None
    };

    // 标题 & 副标题 & 右上角首末变化徽章（字重层级：主标题 Bold，徽章/图例 Medium，副标题 Regular）
    if let Some(tr) = layout.title_rect {
        let title_font = chart_title_font(Some(ctx));
        let badge_reserve = growth_badge
            .as_ref()
            .map_or(0.0f32, |(br, _, _, _)| (br.width() + 12.0) * 2.0);
        let max_title_w = if tr.width() > badge_reserve + 64.0 {
            tr.width() - badge_reserve
        } else {
            (tr.width() - growth_badge.as_ref().map_or(0.0, |(br, _, _, _)| br.width() + 10.0))
                .max(36.0)
        };
        let (title_txt, title_w) =
            truncate_to_width(Some(cv.painter), &chart.title, &scaled_chart_font(title_font.clone(), cv.font_scale), max_title_w);
        let title_x = if let Some((br, _, _, _)) = &growth_badge
            && tr.center().x + title_w * 0.5 > br.min.x - 6.0
        {
            (br.min.x - 6.0 - title_w * 0.5).max(tr.min.x + title_w * 0.5)
        } else {
            tr.center().x
        };
        cv.text(
            Pos2::new(title_x, tr.min.y + 0.5),
            Align2::CENTER_TOP,
            title_txt,
            title_font,
            rgb(th.title_fg),
        );
    }
    if !chart.subtitle.is_empty() {
        let sy = layout
            .title_rect
            .map(|r| r.max.y + 2.0)
            .unwrap_or(rect.min.y + 10.0);
        let sub_font = chart_subtitle_font();
        let (sub_txt, _) = truncate_to_width(
            Some(cv.painter),
            &chart.subtitle,
            &scaled_chart_font(sub_font.clone(), cv.font_scale),
            (rect.width() - 24.0).max(40.0),
        );
        cv.text(
            Pos2::new(rect.center().x, sy),
            Align2::CENTER_TOP,
            sub_txt,
            sub_font,
            rgb(th.subtitle_fg),
        );
    }
    if let Some((badge_r, badge_col, txt, badge_font)) = growth_badge {
        cv.rect_filled(badge_r, 8.0, rgba(badge_col, 34));
        cv.rect_stroke(
            badge_r,
            8.0,
            Stroke::new(1.0_f32, rgba(badge_col, 130)),
            egui::StrokeKind::Inside,
        );
        cv.text(
            badge_r.center(),
            Align2::CENTER_CENTER,
            txt,
            badge_font,
            rgb(badge_col),
        );
    }

    // 底部实时统计洞察条
    if chart.analytics.show_summary_bar
        && let Some(sum) = compute_insight_summary(chart, sys)
    {
        let font = FontId::proportional(10.0);
        let (txt, _) = truncate_to_width(Some(cv.painter), &sum.text, &font, (rect.width() - 20.0).max(40.0));
        cv.text(
            Pos2::new(rect.center().x, rect.max.y - 6.0),
            Align2::CENTER_BOTTOM,
            txt,
            font,
            rgb(th.muted_fg),
        );
    }

    // 图例（按图型绘制色块 / 折线+标记 / 散点标记；饼/环图显示各扇区分类；隐藏系列淡化加删除线）
    let leg_font = chart_legend_font(Some(ctx));
    for entry in &layout.legend_items {
        let item_r = entry.rect;
        let c = entry.color;
        let swatch_c = if entry.hidden {
            Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), 65)
        } else {
            c
        };
        let cy = item_r.center().y;
        let text_x = match entry.swatch {
            LegendSwatch::Box => {
                let sw = Rect::from_min_size(
                    Pos2::new(item_r.min.x, cy - 4.5),
                    Vec2::new(9.0, 9.0),
                );
                cv.rect_filled(sw, 2.0, swatch_c);
                sw.max.x + 5.0
            }
            LegendSwatch::LineMarker(ms) => {
                let x0 = item_r.min.x;
                let x1 = x0 + 15.0;
                cv.line_segment([Pos2::new(x0, cy), Pos2::new(x1, cy)], Stroke::new(2.0_f32, swatch_c));
                if ms != MarkerStyle::None {
                    let m_style = if ms == MarkerStyle::Auto {
                        MarkerStyle::Circle
                    } else {
                        ms
                    };
                    cv.marker(Pos2::new((x0 + x1) * 0.5, cy), 2.8, m_style, swatch_c, rgb(th.bg));
                }
                x1 + 5.0
            }
            LegendSwatch::ScatterMarker(ms) => {
                let cx = item_r.min.x + 5.0;
                cv.marker(Pos2::new(cx, cy), 3.4, ms, swatch_c, swatch_c);
                item_r.min.x + 15.0
            }
        };
        let fg = if entry.hidden {
            rgb(th.muted_fg)
        } else {
            rgb(th.text_fg)
        };
        let tr = cv.text(
            Pos2::new(text_x, cy),
            Align2::LEFT_CENTER,
            &entry.label,
            leg_font.clone(),
            fg,
        );
        if entry.hidden {
            cv.line_segment(
                [Pos2::new(tr.min.x, tr.center().y), Pos2::new(tr.max.x, tr.center().y)],
                Stroke::new(1.0_f32, rgb(th.muted_fg)),
            );
        }
    }

    let plot = layout.plot;
    if plot.width() < 24.0 || plot.height() < 20.0 {
        return;
    }

    if all_filtered_out {
        cv.text(
            plot.center(),
            Align2::CENTER_CENTER,
            crate::i18n::pick("当前筛选条件下无可见数据", "No visible data under current filter"),
            FontId::proportional(12.0),
            rgb(th.muted_fg),
        );
        return;
    }

    match chart.kind {
        ChartKind::Pie | ChartKind::Doughnut => {
            paint_pie(cv, layout.inner, plot, chart, &th, sys, None, false, None)
        }
        ChartKind::Radar => {
            paint_radar(cv, layout.inner, plot, chart, &th, sys, content_hash, None, false, None)
        }
        ChartKind::Waterfall => paint_waterfall(cv, layout.inner, plot, chart, &th, sys, content_hash),
        ChartKind::Funnel => paint_funnel(cv, plot, chart, &th, sys, content_hash),
        ChartKind::Treemap => paint_treemap(cv, plot, chart, &th, sys, content_hash),
        ChartKind::Histogram => paint_histogram(cv, layout.inner, plot, chart, &th, sys, content_hash),
        ChartKind::BoxWhisker => paint_box_whisker(cv, layout.inner, plot, chart, &th, sys, content_hash),
        ChartKind::Scatter | ChartKind::Bubble => {
            paint_scatter_bubble(cv, &layout, chart, &th, sys, None, false, None)
        }
        _ => paint_cartesian(
            cv,
            layout.inner,
            plot,
            chart,
            &th,
            sys,
            content_hash,
            None,
            false,
            None,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_plot_frame_and_y_grid(
    cv: &mut ChartCanvas<'_>,
    inner: Rect,
    plot: Rect,
    chart: &Chart,
    th: &ChartThemeSpec,
    sc: &AxisScale,
    y_ax: &AxisConfig,
    sys: DateSystem,
    plot_only: bool,
) {
    if !chart.style.transparent_bg {
        cv.rect_filled(plot, 2.0, rgb(th.plot_bg));
    }
    let ppp = cv.painter.pixels_per_point().max(1.0);
    let snap = |v: f32| ((v * ppp).floor() + 0.5) / ppp;
    let grid_stroke = Stroke::new(1.0_f32, rgb(th.grid));
    let minor_stroke = Stroke::new(0.6_f32, rgb(th.minor_grid));
    let axis_stroke = Stroke::new(1.1_f32, rgb(th.axis_line));
    let txt_c = rgb(th.muted_fg);

    for (idx, &t) in sc.ticks.iter().enumerate() {
        let y = plot.max.y - plot.height() * sc.norm(t);
        let sy = snap(y);
        if y_ax.show_major_grid {
            cv.dashed_segment(
                Pos2::new(plot.min.x, sy),
                Pos2::new(plot.max.x, sy),
                grid_stroke,
                LineDash::Dot,
            );
        }
        if y_ax.show_minor_grid && idx + 1 < sc.ticks.len() {
            let mid_v = 0.5 * (t + sc.ticks[idx + 1]);
            let ym = snap(plot.max.y - plot.height() * sc.norm(mid_v));
            cv.line_segment([Pos2::new(plot.min.x, ym), Pos2::new(plot.max.x, ym)], minor_stroke);
        }
        if !plot_only && !y_ax.hidden {
            cv.text(
                Pos2::new(plot.min.x - 6.0, y),
                Align2::RIGHT_CENTER,
                format_chart_number(t, &y_ax.num_fmt, sys),
                FontId::proportional(10.0),
                txt_c,
            );
        }
    }
    let sx = snap(plot.min.x);
    let sy_bot = snap(plot.max.y);
    if !chart.x_axis.hidden {
        cv.line_segment(
            [Pos2::new(plot.min.x, sy_bot), Pos2::new(plot.max.x, sy_bot)],
            axis_stroke,
        );
    }
    if !y_ax.hidden {
        cv.line_segment(
            [Pos2::new(sx, plot.min.y), Pos2::new(sx, plot.max.y)],
            axis_stroke,
        );
    }
    if !chart.x_axis.hidden && sc.min < 0.0 && sc.max > 0.0 {
        let zy = snap(plot.max.y - plot.height() * sc.zero_norm());
        cv.line_segment(
            [Pos2::new(plot.min.x, zy), Pos2::new(plot.max.x, zy)],
            Stroke::new(1.1_f32, rgb(th.axis_line)),
        );
    }
    if plot_only {
        return;
    }
    let axis_title_font = chart_axis_title_font(Some(cv.painter.ctx()));
    let x_ax = chart.effective_x_axis();
    if !x_ax.hidden && !x_ax.title.is_empty() {
        cv.text(
            Pos2::new(plot.center().x, plot.max.y + 19.0),
            Align2::CENTER_TOP,
            &x_ax.title,
            axis_title_font.clone(),
            rgb(th.text_fg),
        );
    }
    if !y_ax.hidden && !y_ax.title.is_empty() {
        // 置于纵轴顶刻度之上的独立标题带（左对齐于卡片内边距），绝不与宽格式刻度或主标题重叠
        cv.text(
            Pos2::new(inner.min.x + 2.0, plot.min.y - 8.0),
            Align2::LEFT_BOTTOM,
            &y_ax.title,
            axis_title_font,
            rgb(th.text_fg),
        );
    }
}

fn paint_category_labels(
    cv: &mut ChartCanvas<'_>,
    plot: Rect,
    cats: &[String],
    n: usize,
    th: &ChartThemeSpec,
) {
    if cats.is_empty() || n == 0 {
        return;
    }
    let count = cats.len().min(n);
    paint_category_labels_by(cv, plot, n, count, th, |i| cats[i].as_str());
}

fn paint_category_labels_by<'a>(
    cv: &mut ChartCanvas<'_>,
    plot: Rect,
    n: usize,
    count: usize,
    th: &ChartThemeSpec,
    cat_at: impl Fn(usize) -> &'a str,
) {
    if count == 0 || n == 0 {
        return;
    }
    let font = FontId::proportional(10.0);
    let slot = plot.width() / n as f32;
    // 实测真实排版宽度（精准适配 CJK 宽字形与比例字体），按向上取整步长避免重叠
    let sample_stride = (count / 64).max(1);
    let mut max_raw_w = 0.0f32;
    let mut si = 0usize;
    while si < count {
        max_raw_w = max_raw_w.max(measure_text_w(Some(cv.painter), cat_at(si), &font));
        si += sample_stride;
    }
    let min_gap = 8.0f32;
    let max_label_cap = (plot.width() * 0.32).clamp(48.0, 112.0);
    let effective_w = max_raw_w.min(max_label_cap).max(24.0);
    let step = ((effective_w + min_gap) / slot.max(1.0)).ceil().max(1.0) as usize;
    let avail_per_drawn = (slot * step as f32 - min_gap).max(24.0);
    let txt_c = rgb(th.text_fg);
    let mut last_right = f32::NEG_INFINITY;
    let mut i = 0usize;
    while i < count {
        let c = cat_at(i);
        let x = plot.min.x + slot * (i as f32 + 0.5);
        let (lbl, lbl_w) = truncate_to_width(Some(cv.painter), c, &font, avail_per_drawn);
        let draw_x = if i == 0 {
            x.max(plot.min.x + lbl_w * 0.5 - 12.0)
        } else if i + step >= n {
            x.min(plot.max.x - lbl_w * 0.5 + 8.0)
        } else {
            x
        };
        let actual_left = draw_x - lbl_w * 0.5;
        if actual_left >= last_right + 4.0 {
            cv.text(
                Pos2::new(draw_x, plot.max.y + 4.0),
                Align2::CENTER_TOP,
                lbl,
                font.clone(),
                txt_c,
            );
            last_right = draw_x + lbl_w * 0.5;
        }
        i += step;
    }
}

fn paint_reference_lines(
    cv: &mut ChartCanvas<'_>,
    plot: Rect,
    chart: &Chart,
    th: &ChartThemeSpec,
    sc1: &AxisScale,
    sc2: &AxisScale,
    primary_vals: &[f64],
    secondary_vals: &[f64],
) {
    for rl in &chart.ref_lines {
        let (sc, vals) = match rl.axis {
            RefLineAxis::YSecondary => (sc2, secondary_vals),
            _ => (sc1, primary_vals),
        };
        let Some(res) = resolve_reference_line(rl, vals) else {
            continue;
        };
        let eff_rgb = effective_custom_rgb(rl.color, th);
        let c = rgb(eff_rgb);
        match res {
            ResolvedRefLine::Line { value, label } => {
                let y = (plot.max.y - plot.height() * sc.norm(value)).round() + 0.5;
                cv.dashed_segment(
                    Pos2::new(plot.min.x, y),
                    Pos2::new(plot.max.x, y),
                    Stroke::new(1.5_f32, c),
                    rl.dash,
                );
                let pill_pos = Pos2::new(plot.max.x - 4.0, (y - 3.0).max(plot.min.y + 12.0));
                cv.text(pill_pos, Align2::RIGHT_BOTTOM, label, FontId::proportional(11.0), c);
            }
            ResolvedRefLine::Band { low, high, label } => {
                let y1 = plot.max.y - plot.height() * sc.norm(high);
                let y2 = plot.max.y - plot.height() * sc.norm(low);
                let br = Rect::from_min_max(
                    Pos2::new(plot.min.x, y1.min(y2)),
                    Pos2::new(plot.max.x, y1.max(y2)),
                );
                cv.rect_filled(br, 0.0, rgba(eff_rgb, 26));
                cv.dashed_segment(
                    Pos2::new(br.min.x, br.min.y),
                    Pos2::new(br.max.x, br.min.y),
                    Stroke::new(1.0_f32, rgba(eff_rgb, 130)),
                    LineDash::Dot,
                );
                cv.dashed_segment(
                    Pos2::new(br.min.x, br.max.y),
                    Pos2::new(br.max.x, br.max.y),
                    Stroke::new(1.0_f32, rgba(rl.color, 130)),
                    LineDash::Dot,
                );
                cv.text(
                    Pos2::new(br.max.x - 4.0, br.min.y + 2.0),
                    Align2::RIGHT_TOP,
                    label,
                    FontId::proportional(10.0),
                    c,
                );
            }
        }
    }
}

/// Catmull-Rom 平滑样条插值（将折线控制点平滑为丝滑贝塞尔曲线）
fn smooth_catmull_rom(pts: &[Pos2], plot: Rect) -> Vec<Pos2> {
    if pts.len() < 3 || pts.len() > 256 {
        return pts.to_vec();
    }
    let mut out = Vec::with_capacity(pts.len() * 6);
    let sub = 6usize;
    for i in 0..(pts.len() - 1) {
        let p0 = if i == 0 { pts[0] } else { pts[i - 1] };
        let p1 = pts[i];
        let p2 = pts[i + 1];
        let p3 = if i + 2 < pts.len() { pts[i + 2] } else { pts[pts.len() - 1] };
        for s in 0..sub {
            let t = s as f32 / sub as f32;
            let t2 = t * t;
            let t3 = t2 * t;
            let x = 0.5
                * ((2.0 * p1.x)
                    + (-p0.x + p2.x) * t
                    + (2.0 * p0.x - 5.0 * p1.x + 4.0 * p2.x - p3.x) * t2
                    + (-p0.x + 3.0 * p1.x - 3.0 * p2.x + p3.x) * t3);
            let y = 0.5
                * ((2.0 * p1.y)
                    + (-p0.y + p2.y) * t
                    + (2.0 * p0.y - 5.0 * p1.y + 4.0 * p2.y - p3.y) * t2
                    + (-p0.y + 3.0 * p1.y - 3.0 * p2.y + p3.y) * t3);
            out.push(Pos2::new(
                x.clamp(plot.min.x, plot.max.x),
                y.clamp(plot.min.y, plot.max.y),
            ));
        }
    }
    out.push(pts[pts.len() - 1]);
    out
}

fn step_distance(pointer: Pos2, a: Pos2, b: Pos2) -> f32 {
    let (left, right) = if a.x <= b.x { (a,b) } else { (b,a) };
    let h = Pos2::new(pointer.x.clamp(left.x,right.x), left.y);
    let v = Pos2::new(right.x, pointer.y.clamp(left.y.min(right.y), left.y.max(right.y)));
    pointer.distance(h).min(pointer.distance(v))
}

fn stepped_points(pts: &[Pos2]) -> Vec<Pos2> {
    if pts.len() < 2 {
        return pts.to_vec();
    }
    let mut out = Vec::with_capacity(pts.len() * 2);
    out.push(pts[0]);
    for w in pts.windows(2) {
        out.push(Pos2::new(w[1].x, w[0].y));
        out.push(w[1]);
    }
    out
}

/// All series share category boundaries. A shorter series may end inside a
/// bucket or have no samples at all after filtering.
fn category_buckets(
    categories: usize, buckets: usize, len: usize,
) -> impl Iterator<Item = (usize, usize, usize)> {
    (0..buckets).map_while(move |b| {
        let start = b * categories / buckets;
        let end = ((b + 1) * categories / buckets).min(len);
        (start < end).then_some((b, start, end))
    })
}

/// Allow a pixel per visible series so that clustered bars neither overlap
/// the next bucket nor disappear between pixel centres during rasterization.
fn cluster_buckets(pixels: f32, series: usize) -> usize {
    (pixels.floor() as usize / series.max(1)).clamp(1, 2048)
}

/// Keep the first, low, high and last sample per bucket, in source order.
/// A gap ends a path even inside one pixel. Reuse the same buffer for the
/// next path and never bridge the gap in either the line or the area fill.
fn decimate_line_points(
    raw: &[f64],
    stacked: Option<&[f64]>,
    policy: BlankPolicy,
    categories: usize,
    buckets: usize,
    plot: Rect,
    sc: &AxisScale,
    mut draw: impl FnMut(&[Pos2]),
) {
    let slot = plot.width() / categories as f32;
    let mut points = Vec::with_capacity(buckets * 4);
    for (_, start, end) in category_buckets(categories, buckets, raw.len()) {
        let mut i = start;
        while i < end {
            if !raw[i].is_finite() && policy == BlankPolicy::Gap {
                if points.len() >= 2 {
                    draw(&points);
                }
                points.clear();
                i += 1;
                continue;
            }
            let mut first = None;
            let mut last = (i, 0.0);
            let mut low = (i, f64::INFINITY);
            let mut high = (i, f64::NEG_INFINITY);
            while i < end {
                let mut v = raw[i];
                if !v.is_finite() {
                    match policy {
                        BlankPolicy::Gap => break,
                        BlankPolicy::Span => {
                            i += 1;
                            continue;
                        }
                        BlankPolicy::Zero => v = 0.0,
                    }
                }
                let sample = (i, stacked.map_or(v, |values| values[i]));
                first.get_or_insert(sample);
                if sample.1 < low.1 { low = sample; }
                if sample.1 > high.1 { high = sample; }
                last = sample;
                i += 1;
            }
            if let Some(first) = first {
                if low.0 > high.0 { std::mem::swap(&mut low, &mut high); }
                let mut previous = None;
                for (index, value) in [first, low, high, last] {
                    if previous != Some(index) {
                        points.push(Pos2::new(
                            plot.min.x + (index as f32 + 0.5) * slot,
                            plot.max.y - plot.height() * sc.norm(value),
                        ));
                        previous = Some(index);
                    }
                }
            }
        }
    }
    if points.len() >= 2 {
        draw(&points);
    }
}

fn compute_cartesian_scales(chart: &Chart, vis: &[(usize, &Series)]) -> (AxisScale, AxisScale, Vec<f64>) {
    let n = vis
        .iter()
        .map(|(_, s)| s.vals.len().max(s.cats.len()))
        .max()
        .unwrap_or(0)
        .max(1);
    let need_totals = chart.kind.is_percent_stacked()
        || chart.label_opts.show_pct
        || vis
            .iter()
            .any(|(_, s)| s.effective_kind(chart.kind).is_percent_stacked());
    let totals: Vec<f64> = if need_totals {
        let mut t = vec![0.0f64; n];
        for (_, s) in vis.iter().filter(|(_, s)| !s.secondary) {
            for (i, &v) in s.vals.iter().enumerate().take(n) {
                if v.is_finite() {
                    t[i] += v.abs();
                }
            }
        }
        for v in &mut t {
            if *v < 1e-12 {
                *v = 1e-12;
            }
        }
        t
    } else {
        Vec::new()
    };
    let (dmin1, dmax1) = if chart.kind.is_percent_stacked() {
        sheetcore::chart_engine::percent_stack_bounds(&vis)
    } else if chart.kind.is_stacked() {
        let mut lo = 0.0f64;
        let mut hi = 0.0f64;
        for i in 0..n {
            let mut pos = 0.0;
            let mut neg = 0.0;
            for (_, s) in vis.iter().filter(|(_, s)| !s.secondary) {
                if let Some(&v) = s.vals.get(i)
                    && v.is_finite()
                {
                    if v >= 0.0 {
                        pos += v;
                    } else {
                        neg += v;
                    }
                }
            }
            hi = hi.max(pos);
            lo = lo.min(neg);
        }
        (lo, hi)
    } else {
        let mut lo = f64::INFINITY;
        let mut hi = f64::NEG_INFINITY;
        for (_, s) in vis.iter().filter(|(_, s)| !s.secondary) {
            for &v in &s.vals {
                if v.is_finite() {
                    lo = lo.min(v);
                    hi = hi.max(v);
                } else if chart.kind == ChartKind::Line && chart.style.blank_policy == BlankPolicy::Zero {
                    // A plotted zero is part of the auto scale, even when all actual values are positive.
                    lo = lo.min(0.0);
                    hi = hi.max(0.0);
                }
            }
        }
        (lo, hi)
    };
    let mut y1_cfg = chart.effective_y_axis();
    if chart.kind.is_percent_stacked() && y1_cfg.num_fmt.is_empty() {
        y1_cfg.num_fmt = "0%".into();
    }
    let inc_zero = !matches!(chart.kind, ChartKind::Line);
    let top_headroom = if chart.kind.is_percent_stacked() { 0.0 } else { 0.11 };
    let sc1 = compute_axis_scale_with_headroom(dmin1, dmax1, &y1_cfg, inc_zero, 5, top_headroom);

    let (mut dmin2, mut dmax2) = (f64::INFINITY, f64::NEG_INFINITY);
    for (_, s) in vis.iter().filter(|(_, s)| s.secondary) {
        for &v in &s.vals {
            if v.is_finite() {
                dmin2 = dmin2.min(v);
                dmax2 = dmax2.max(v);
            }
        }
    }
    let sc2 = compute_axis_scale(dmin2, dmax2, &chart.y2_axis, true, 5);
    (sc1, sc2, totals)
}

#[allow(clippy::too_many_arguments)]
fn paint_secondary_axis(
    cv: &mut ChartCanvas<'_>,
    inner: Rect,
    plot: Rect,
    chart: &Chart,
    th: &ChartThemeSpec,
    sc2: &AxisScale,
    sys: DateSystem,
    plot_only: bool,
) {
    if chart.has_secondary_axis() && !chart.y2_axis.hidden {
        cv.line_segment(
            [Pos2::new(plot.max.x, plot.min.y), Pos2::new(plot.max.x, plot.max.y)],
            Stroke::new(1.1_f32, rgb(th.axis_line)),
        );
        if plot_only {
            return;
        }
        for &t in &sc2.ticks {
            let y = plot.max.y - plot.height() * sc2.norm(t);
            cv.text(
                Pos2::new(plot.max.x + 5.0, y),
                Align2::LEFT_CENTER,
                format_chart_number(t, &chart.y2_axis.num_fmt, sys),
                FontId::proportional(10.0),
                rgb(th.muted_fg),
            );
        }
        if !chart.y2_axis.title.is_empty() {
            cv.text(
                Pos2::new(inner.max.x - 2.0, plot.min.y - 8.0),
                Align2::RIGHT_BOTTOM,
                &chart.y2_axis.title,
                chart_axis_title_font(Some(cv.painter.ctx())),
                rgb(th.text_fg),
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_cartesian(
    cv: &mut ChartCanvas<'_>,
    inner: Rect,
    plot: Rect,
    chart: &Chart,
    th: &ChartThemeSpec,
    sys: DateSystem,
    content_hash: u64,
    focus: Option<SeriesFocus>,
    plot_only: bool,
    mut layers_out: Option<&mut CachedPlotLayers>,
) {
    let vis: Vec<(usize, &Series)> = chart
        .series
        .iter()
        .enumerate()
        .filter(|(_, s)| !s.hidden)
        .collect();
    if vis.is_empty() {
        return;
    }
    let cats: &[String] = vis.first().map(|(_, s)| s.cats.as_slice()).unwrap_or(&[]);
    let n = cats
        .len()
        .max(vis.iter().map(|(_, s)| s.vals.len()).max().unwrap_or(0))
        .max(1);
    let scales = cached_cartesian_scales(chart, &vis, content_hash);
    let (sc1, sc2, totals) = (&scales.0, &scales.1, &scales.2);
    let mut y1_cfg = chart.effective_y_axis();
    let raw_y1_fmt = y1_cfg.num_fmt.clone();
    if chart.kind.is_percent_stacked() && y1_cfg.num_fmt.is_empty() {
        y1_cfg.num_fmt = "0%".into();
    }

    if chart.kind.is_horizontal() {
        paint_horizontal_bars(
            cv,
            inner,
            plot,
            chart,
            &vis,
            cats,
            n,
            sc1,
            &y1_cfg,
            &raw_y1_fmt,
            totals,
            th,
            sys,
            focus,
            plot_only,
            layers_out,
        );
        return;
    }

    let trans_focus_only = plot_only && chart.style.transparent_bg && focus.is_some();
    if !trans_focus_only {
        let bg_start = cv.shapes.len();
        paint_plot_frame_and_y_grid(cv, inner, plot, chart, th, sc1, &y1_cfg, sys, plot_only);
        if !plot_only && !chart.x_axis.hidden {
            paint_category_labels(cv, plot, cats, n, th);
        }
        // 次 Y 轴（右侧）
        paint_secondary_axis(cv, inner, plot, chart, th, sc2, sys, plot_only);

        if !chart.ref_lines.is_empty() {
            let primary_vals: Vec<f64> = vis
                .iter()
                .filter(|(_, s)| !s.secondary)
                .flat_map(|(_, s)| s.vals.iter().copied())
                .collect();
            let secondary_vals: Vec<f64> = vis
                .iter()
                .filter(|(_, s)| s.secondary)
                .flat_map(|(_, s)| s.vals.iter().copied())
                .collect();
            paint_reference_lines(cv, plot, chart, th, sc1, sc2, &primary_vals, &secondary_vals);
        }
        if let Some(sink) = layers_out.as_deref_mut() {
            sink.bg_shapes.extend(cv.shapes.drain(bg_start..));
        }
    }

    let has_xy_series = vis
        .iter()
        .any(|(_, s)| matches!(s.effective_kind(chart.kind), ChartKind::Scatter | ChartKind::Bubble));
    let xy = if has_xy_series {
        cached_scatter_scales(chart, &vis, content_hash)
    } else {
        None
    };
    let caps = chart_label_capabilities(chart);
    let has_data_labels = chart_has_visible_data_labels(chart);
    let pos_code = effective_label_position(chart.kind, &chart.label_opts.position);
    let mut deferred_labels: Vec<(usize, Pos2, Align2, String, Color32)> = Vec::new();
    let mut high_bar: Option<(f64, Pos2)> = None;
    let mut low_bar: Option<(f64, Pos2)> = None;
    let label_font = FontId::proportional(10.0);
    let bar_vis_indices: Vec<usize> = vis
        .iter()
        .enumerate()
        .filter(|(_, (_, s))| {
            matches!(
                s.effective_kind(chart.kind),
                ChartKind::Column | ChartKind::ColumnStacked | ChartKind::ColumnStacked100
            )
        })
        .map(|(i, _)| i)
        .collect();
    let slot = plot.width() / n as f32;
    let gap_frac = (chart.style.gap_width as f32 / 100.0).clamp(0.2, 3.0);
    let group_fill = (1.0 / (1.0 + gap_frac * 0.35)).clamp(0.45, 0.86);
    let need_bar_acc = vis.iter().any(|(_, s)| {
        matches!(
            s.effective_kind(chart.kind),
            ChartKind::ColumnStacked | ChartKind::ColumnStacked100
        )
    });
    let need_line_acc = vis.iter().any(|(_, s)| {
        matches!(
            s.effective_kind(chart.kind),
            ChartKind::LineStacked | ChartKind::AreaStacked | ChartKind::AreaStacked100
        )
    });
    let mut pos_acc = if need_bar_acc { vec![0.0f64; n] } else { Vec::new() };
    let mut neg_acc = if need_bar_acc { vec![0.0f64; n] } else { Vec::new() };
    let mut line_acc = if need_line_acc { vec![0.0f64; n] } else { Vec::new() };
    let max_buckets = (plot.width().ceil() as usize).clamp(64, 2048);

    // 先画柱形与面积，再画折线（避免柱形遮挡折线）；非堆积交互聚焦时优先画淡化系列、最后把聚焦系列置顶绘制
    let use_focus_zorder = focus.is_some() && !chart.kind.is_stacked();
    let z_passes: usize = if use_focus_zorder { 2 } else { 1 };
    for pass in 0..2 {
        for z_pass in 0..z_passes {
            for (vis_i, &(si, s)) in vis.iter().enumerate() {
                let skind = s.effective_kind(chart.kind);
                let is_line_pass = matches!(
                    skind,
                    ChartKind::Line | ChartKind::LineStacked | ChartKind::Scatter | ChartKind::Bubble
                );
                if (pass == 0 && is_line_pass) || (pass == 1 && !is_line_pass) {
                    continue;
                }
                let is_focused = focus.is_some_and(|f| f.is_focused_series(si));
                let is_dimmed = focus.is_some_and(|f| !f.is_focused_series(si));
                if use_focus_zorder && ((z_pass == 0 && is_focused) || (z_pass == 1 && !is_focused))
                {
                    continue;
                }
                if trans_focus_only && is_dimmed && !skind.is_stacked() {
                    continue;
                }
                let layer_start = cv.shapes.len();
                let sc = if s.secondary { sc2 } else { sc1 };
                if matches!(skind, ChartKind::Scatter | ChartKind::Bubble) {
                    if let Some((xsc, _, _, smax)) = &xy {
                        let mut xy_labels: Vec<(Pos2, Align2, String, Color32)> = Vec::new();
                        paint_xy_series(
                            cv,
                            plot,
                            chart,
                            si,
                            s,
                            xsc,
                            sc,
                            *smax,
                            skind == ChartKind::Bubble,
                            th,
                            sys,
                            &mut xy_labels,
                            focus,
                        );
                        for (lp, al, txt, fg) in xy_labels {
                            deferred_labels.push((si, lp, al, txt, fg));
                        }
                    }
                    if let Some(sink) = layers_out.as_deref_mut() {
                        let shapes = cv.shapes.drain(layer_start..).collect();
                        sink.series_layers.push(CachedSeriesLayer {
                            target_idx: si,
                            is_pie_slice: false,
                            is_line_pass,
                            allow_lw_boost: false,
                            shapes,
                        });
                    }
                    continue;
                }
                let base_col = series_color_in(chart, th, si);
                let col = focus.map_or(base_col, |f| f.apply_series_color(si, base_col));
                let lbl_text_fg = focus.map_or(rgb(th.text_fg), |f| {
                    f.apply_series_color(si, rgb(th.text_fg))
                });
                let skip_draw_this_stacked = trans_focus_only && is_dimmed;
                let y_of = |v: f64| plot.max.y - plot.height() * sc.norm(v);
                let zero_y = plot.max.y - plot.height() * sc.zero_norm();
                let mut error_anchors = Vec::new();
                let mut record_bar = |i: usize, r: Rect, end: f64| {
                    if !plot_only && chart.analytics.highlight_extrema && si == vis[0].0
                        && let Some(&raw) = s.vals.get(i).filter(|v| v.is_finite()) {
                        let point = Pos2::new(r.center().x, y_of(end));
                        if high_bar.is_none_or(|(v, _)| v < raw) { high_bar = Some((raw, point)); }
                        if low_bar.is_none_or(|(v, _)| v > raw) { low_bar = Some((raw, point)); }
                    }
                    if s.error_bars.is_some() {
                        error_anchors.push((i, r.center().x, end));
                    }
                };
                let val_fmt = chart_value_label_fmt(chart, s, &raw_y1_fmt);
                let ser_name = series_label_name(s, si);

                if matches!(
                    skind,
                    ChartKind::Line
                        | ChartKind::LineStacked
                        | ChartKind::Area
                        | ChartKind::AreaStacked
                        | ChartKind::AreaStacked100
                ) {
                    let is_area = matches!(
                        skind,
                        ChartKind::Area | ChartKind::AreaStacked | ChartKind::AreaStacked100
                    );
                    let focus_lw_boost = if is_focused {
                        0.7 * focus.map_or(0.0, |f| f.t)
                    } else {
                        0.0
                    };
                    // 降采样保留原分类和空值策略。逐点模式另支持平滑和阶梯。
                    if s.vals.len() > max_buckets * 2 {
                        if skind.is_stacked() {
                            for (i, &raw) in s.vals.iter().enumerate().take(n) {
                                if raw.is_finite() {
                                    let denom = totals.get(i).copied().unwrap_or(1.0).max(1e-12);
                                    let v = if skind.is_percent_stacked() {
                                        raw / denom
                                    } else {
                                        raw
                                    };
                                    line_acc[i] += v;
                                }
                            }
                        }
                        if !skip_draw_this_stacked {
                            let lw =
                                (if s.line_width > 0.0 { s.line_width } else { 2.0 })
                                    + focus_lw_boost;
                            decimate_line_points(
                                &s.vals, skind.is_stacked().then_some(line_acc.as_slice()),
                                chart.style.blank_policy, n, max_buckets, plot, sc,
                                |pts| {
                                    if is_area {
                                        paint_area_mesh(cv, pts, zero_y, col);
                                    }
                                    cv.dashed_polyline(pts, Stroke::new(lw, col), s.dash);
                                },
                            );
                            if has_data_labels {
                                let len = s.vals.len().min(n);
                                let stride = (len / 24).max(1);
                                let mut i = 0usize;
                                while i < len {
                                    let raw = s.vals[i];
                                    if raw.is_finite() {
                                        let denom =
                                            totals.get(i).copied().unwrap_or(1.0).max(1e-12);
                                        let plot_v =
                                            if skind.is_stacked() { line_acc[i] } else { raw };
                                        let p = Pos2::new(
                                            plot.min.x + (i as f32 + 0.5) * slot,
                                            y_of(plot_v),
                                        );
                                        let cat_s = cat_label_name(s, i);
                                        let val_s = format_chart_number(raw, val_fmt, sys);
                                        let pct_s = skind
                                            .is_stacked()
                                            .then(|| format_percent(raw.abs() / denom));
                                        let txt = compose_data_label(
                                            chart,
                                            caps,
                                            Some(&ser_name),
                                            Some(&cat_s),
                                            Some(&val_s),
                                            pct_s.as_deref(),
                                            " · ",
                                        );
                                        if !txt.is_empty() {
                                            let (lp, al) = point_label_anchor(p, pos_code, 6.0);
                                            deferred_labels.push((si, lp, al, txt, lbl_text_fg));
                                        }
                                    }
                                    i += stride;
                                }
                            }
                        }
                    } else {
                        let mut segments: Vec<Vec<(usize, Pos2, f64)>> = vec![Vec::new()];
                        for (i, &raw) in s.vals.iter().enumerate().take(n) {
                            let v_opt = if raw.is_finite() {
                                Some(raw)
                            } else if chart.style.blank_policy == BlankPolicy::Zero {
                                Some(0.0)
                            } else {
                                None
                            };
                            match v_opt {
                                Some(raw_v) => {
                                    let denom = totals.get(i).copied().unwrap_or(1.0).max(1e-12);
                                    let v = if skind.is_percent_stacked() {
                                        line_acc[i] += raw_v / denom;
                                        line_acc[i]
                                    } else if skind.is_stacked() {
                                        line_acc[i] += raw_v;
                                        line_acc[i]
                                    } else {
                                        raw_v
                                    };
                                    let p =
                                        Pos2::new(plot.min.x + (i as f32 + 0.5) * slot, y_of(v));
                                    segments.last_mut().unwrap().push((i, p, raw_v));
                                }
                                None => {
                                    if chart.style.blank_policy == BlankPolicy::Gap
                                        && !segments.last().unwrap().is_empty()
                                    {
                                        segments.push(Vec::new());
                                    }
                                }
                            }
                        }
                        if !skip_draw_this_stacked {
                            let lw =
                                (if s.line_width > 0.0 { s.line_width } else { 2.2 })
                                    + focus_lw_boost;
                            let m_radius = if is_focused { 3.6 } else { 3.2 };
                            let marker_bg = if is_dimmed {
                                rgb(th.plot_bg)
                            } else {
                                rgb(th.bg)
                            };
                            for seg in &segments {
                                if seg.is_empty() {
                                    continue;
                                }
                                let raw_pts: Vec<Pos2> = seg.iter().map(|x| x.1).collect();
                                let draw_pts = if s.stepped {
                                    stepped_points(&raw_pts)
                                } else if s.smooth {
                                    smooth_catmull_rom(&raw_pts, plot)
                                } else {
                                    raw_pts.clone()
                                };
                                if is_area && draw_pts.len() >= 2 {
                                    paint_area_mesh(cv, &draw_pts, zero_y, col);
                                }
                                cv.dashed_polyline(&draw_pts, Stroke::new(lw, col), s.dash);
                                let draw_markers = s.marker != MarkerStyle::None
                                    && (s.marker != MarkerStyle::Auto
                                        || (slot >= 12.0 && seg.len() <= 48));
                                if draw_markers {
                                    for &(_, p, _) in seg {
                                        cv.marker(p, m_radius, s.marker, col, marker_bg);
                                    }
                                }
                                if has_data_labels {
                                    let stride = (seg.len() / 64).max(1);
                                    for &(idx, p, rv) in seg.iter().step_by(stride) {
                                        let denom =
                                            totals.get(idx).copied().unwrap_or(1.0).max(1e-12);
                                        let cat_s = cat_label_name(s, idx);
                                        let val_s = format_chart_number(rv, val_fmt, sys);
                                        let pct_s = skind
                                            .is_stacked()
                                            .then(|| format_percent(rv.abs() / denom));
                                        let txt = compose_data_label(
                                            chart,
                                            caps,
                                            Some(&ser_name),
                                            Some(&cat_s),
                                            Some(&val_s),
                                            pct_s.as_deref(),
                                            " · ",
                                        );
                                        if !txt.is_empty() {
                                            let (lp, al) = point_label_anchor(p, pos_code, 6.0);
                                            deferred_labels.push((si, lp, al, txt, lbl_text_fg));
                                        }
                                    }
                                }
                            }
                        }
                    }
                } else {
                    // 柱形（簇状 / 堆积 / 百分比堆积）
                    if n > max_buckets * 2 {
                        let mut mesh = egui::Mesh::default();
                        let len = s.vals.len().min(n);
                        if skind.is_stacked() {
                            let bslot = plot.width() / max_buckets as f32;
                            let bw = bslot.max(1.0);
                            for (b, start, end) in category_buckets(n, max_buckets, len) {
                                let mut peak_span: Option<(usize, f64, f64, f64)> = None;
                                for i in start..end {
                                    let raw = s.vals[i];
                                    if !raw.is_finite() {
                                        continue;
                                    }
                                    let denom = totals.get(i).copied().unwrap_or(1.0).max(1e-12);
                                    let v = if skind.is_percent_stacked() {
                                        raw / denom
                                    } else {
                                        raw
                                    };
                                    let (v0, v1) = if v >= 0.0 {
                                        let a = pos_acc[i];
                                        pos_acc[i] += v;
                                        (a, pos_acc[i])
                                    } else {
                                        let a = neg_acc[i];
                                        neg_acc[i] += v;
                                        (neg_acc[i], a)
                                    };
                                    if peak_span
                                        .is_none_or(|(_, _, p0, p1)| (v1 - v0).abs() > (p1 - p0).abs())
                                    {
                                        peak_span = Some((i, raw, v0, v1));
                                    }
                                }
                                if !skip_draw_this_stacked
                                    && let Some((pi, raw, v0, v1)) = peak_span
                                {
                                    let y0 = y_of(v0);
                                    let y1 = y_of(v1);
                                    let x = plot.min.x + bslot * b as f32;
                                    let bar_r = Rect::from_min_max(
                                        Pos2::new(x, y0.min(y1)),
                                        Pos2::new(x + bw, y0.max(y1).max(y0.min(y1) + 1.0)),
                                    );
                                    mesh.add_colored_rect(bar_r, col);
                                    record_bar(pi, bar_r, if raw >= 0.0 { v1 } else { v0 });
                                    if has_data_labels && b % (max_buckets / 24).max(1) == 0 {
                                        let denom =
                                            totals.get(pi).copied().unwrap_or(1.0).max(1e-12);
                                        let cat_s = cat_label_name(s, pi);
                                        let val_s = format_chart_number(raw, val_fmt, sys);
                                        let pct_s = format_percent(raw.abs() / denom);
                                        let txt = compose_data_label(
                                            chart,
                                            caps,
                                            Some(&ser_name),
                                            Some(&cat_s),
                                            Some(&val_s),
                                            Some(&pct_s),
                                            " · ",
                                        );
                                        if !txt.is_empty() {
                                            let (lp, al, fg) = vertical_bar_label_anchor(
                                                bar_r,
                                                (raw >= 0.0) ^ sc.reverse,
                                                true,
                                                pos_code,
                                                base_col,
                                                lbl_text_fg,
                                            );
                                            let fg = focus
                                                .map_or(fg, |f| f.apply_series_color(si, fg));
                                            deferred_labels.push((si, lp, al, txt, fg));
                                        }
                                    }
                                }
                            }
                        } else {
                            let b_pos =
                                bar_vis_indices.iter().position(|&k| k == vis_i).unwrap_or(0);
                            let b_cnt = bar_vis_indices.len().max(1);
                            let buckets = cluster_buckets(plot.width(), b_cnt);
                            let bslot = plot.width() / buckets as f32;
                            let bw = bslot / b_cnt as f32;
                            for (b, start, end) in category_buckets(n, buckets, len) {
                                let mut peak = 0.0f64;
                                let mut peak_i = start;
                                let mut found = false;
                                for (off, &v) in s.vals[start..end].iter().enumerate() {
                                    if v.is_finite() && (!found || v.abs() > peak.abs()) {
                                        peak = v;
                                        peak_i = start + off;
                                        found = true;
                                    }
                                }
                                if !found {
                                    continue;
                                }
                                let vy = y_of(peak);
                                let x = plot.min.x + bslot * b as f32 + bw * b_pos as f32;
                                let bar_r = Rect::from_min_size(
                                    Pos2::new(x, zero_y.min(vy)),
                                    Vec2::new(bw, (vy - zero_y).abs().max(1.0)),
                                );
                                mesh.add_colored_rect(bar_r, col);
                                record_bar(peak_i, bar_r, peak);
                                if has_data_labels && b % (buckets / 24).max(1) == 0 {
                                    let cat_s = cat_label_name(s, peak_i);
                                    let val_s = format_chart_number(peak, val_fmt, sys);
                                    let txt = compose_data_label(
                                        chart,
                                        caps,
                                        Some(&ser_name),
                                        Some(&cat_s),
                                        Some(&val_s),
                                        None,
                                        " · ",
                                    );
                                    if !txt.is_empty() {
                                        let (lp, al, fg) = vertical_bar_label_anchor(
                                            bar_r,
                                            (peak >= 0.0) ^ sc.reverse,
                                            false,
                                            pos_code,
                                            base_col,
                                            lbl_text_fg,
                                        );
                                        let fg =
                                            focus.map_or(fg, |f| f.apply_series_color(si, fg));
                                        deferred_labels.push((si, lp, al, txt, fg));
                                    }
                                }
                            }
                        }
                        if !mesh.is_empty() {
                            cv.add(egui::Shape::mesh(mesh));
                        }
                    } else {
                        let b_pos =
                            bar_vis_indices.iter().position(|&k| k == vis_i).unwrap_or(0);
                        let b_cnt = bar_vis_indices.len().max(1);
                        let lbl_stride = (n / 64).max(1);
                        for (i, &raw) in s.vals.iter().enumerate().take(n) {
                            if !raw.is_finite() {
                                continue;
                            }
                            let denom = totals.get(i).copied().unwrap_or(1.0).max(1e-12);
                            let v = if skind.is_percent_stacked() {
                                raw / denom
                            } else {
                                raw
                            };
                            let (bar_r, bar_cr) = if skind.is_stacked() {
                                let (v0, v1) = if v >= 0.0 {
                                    let a = pos_acc[i];
                                    pos_acc[i] += v;
                                    (a, pos_acc[i])
                                } else {
                                    let a = neg_acc[i];
                                    neg_acc[i] += v;
                                    (neg_acc[i], a)
                                };
                                let bw = (slot * group_fill).max(2.0);
                                let bx = plot.min.x + i as f32 * slot + (slot - bw) * 0.5;
                                let y0 = y_of(v0);
                                let y1 = y_of(v1);
                                (
                                    Rect::from_min_max(
                                        Pos2::new(bx, y0.min(y1)),
                                        Pos2::new(bx + bw, y0.max(y1).max(y0.min(y1) + 1.0)),
                                    ),
                                    egui::CornerRadius::ZERO,
                                )
                            } else {
                                let group_w = slot * group_fill;
                                let inner_gap = if b_cnt > 1 && group_w > b_cnt as f32 * 4.5 {
                                    2.0f32.min(group_w * 0.14 / (b_cnt - 1) as f32)
                                } else if b_cnt > 1 && group_w > b_cnt as f32 * 2.5 {
                                    1.5f32.min(group_w * 0.14 / (b_cnt - 1) as f32)
                                } else {
                                    0.0
                                };
                                let total_gap = inner_gap * (b_cnt.saturating_sub(1)) as f32;
                                let bw = ((group_w - total_gap) / b_cnt as f32).max(1.5);
                                let bx = plot.min.x
                                    + i as f32 * slot
                                    + (slot - group_w) * 0.5
                                    + (bw + inner_gap) * b_pos as f32;
                                let vy = y_of(v);
                                let r = Rect::from_min_max(
                                    Pos2::new(bx, zero_y.min(vy)),
                                    Pos2::new(bx + bw, zero_y.max(vy).max(zero_y.min(vy) + 1.0)),
                                );
                                let extends_up = if (vy - zero_y).abs() < 1e-3 {
                                    (v >= 0.0) ^ sc.reverse
                                } else {
                                    vy < zero_y
                                };
                                let cr = single_end_bar_corner_radius(
                                    r,
                                    true,
                                    extends_up,
                                    chart.style.rounded_bars,
                                    4,
                                );
                                (r, cr)
                            };
                            if skip_draw_this_stacked {
                                continue;
                            }
                            cv.rect_filled(bar_r, bar_cr, col);
                            let end = if !skind.is_stacked() {
                                raw
                            } else if raw >= 0.0 {
                                pos_acc[i]
                            } else {
                                neg_acc[i]
                            };
                            record_bar(i, bar_r, end);
                            if has_data_labels && i % lbl_stride == 0 {
                                let cat_s = cat_label_name(s, i);
                                let val_s = format_chart_number(raw, val_fmt, sys);
                                let pct_s = skind
                                    .is_stacked()
                                    .then(|| format_percent(raw.abs() / denom));
                                let txt = compose_data_label(
                                    chart,
                                    caps,
                                    Some(&ser_name),
                                    Some(&cat_s),
                                    Some(&val_s),
                                    pct_s.as_deref(),
                                    " · ",
                                );
                                if !txt.is_empty() {
                                    let (lp, al, fg) = vertical_bar_label_anchor(
                                        bar_r,
                                        (raw >= 0.0) ^ sc.reverse,
                                        skind.is_stacked(),
                                        pos_code,
                                        base_col,
                                        lbl_text_fg,
                                    );
                                    let fg = focus.map_or(fg, |f| f.apply_series_color(si, fg));
                                    deferred_labels.push((si, lp, al, txt, fg));
                                }
                            }
                        }
                    }
                }

                // 误差线（超大序列按像素步长抽稀，避免绘制数十万条重叠短线）
                if !skip_draw_this_stacked
                    && let Some(eb) = &s.error_bars
                {
                    let deltas = compute_error_bar_deltas(&s.vals, eb);
                    let base_ecol = eb.color.map(rgb).unwrap_or(rgb(th.axis_line));
                    let ecol = focus.map_or(base_ecol, |f| f.apply_series_color(si, base_ecol));
                    let estroke = Stroke::new(1.2_f32, ecol);
                    if matches!(skind, ChartKind::Line | ChartKind::LineStacked
                        | ChartKind::Area | ChartKind::AreaStacked | ChartKind::AreaStacked100)
                    {
                        let step = (n / max_buckets).max(1);
                        for (i, &raw) in s.vals.iter().enumerate().take(n).step_by(step) {
                            if raw.is_finite() {
                                let v = if skind.is_stacked() { line_acc[i] } else { raw };
                                error_anchors.push((i, plot.min.x + (i as f32 + 0.5) * slot, v));
                            }
                        }
                    }
                    for (i, cx, v) in error_anchors {
                        let Some(&delta) = deltas.get(i) else { continue };
                        let d = if skind.is_percent_stacked() {
                            delta / totals.get(i).copied().unwrap_or(1.0).max(1e-12)
                        } else {
                            delta
                        };
                        if !d.is_finite() || d <= 0.0 {
                            continue;
                        }
                        let y_hi = y_of(v + d);
                        let y_lo = y_of(v - d);
                        let y_mid = y_of(v);
                        match eb.dir {
                            sheetcore::charts::ErrorBarDir::Both => {
                                cv.line_segment(
                                    [Pos2::new(cx, y_hi), Pos2::new(cx, y_lo)],
                                    estroke,
                                );
                                cv.line_segment(
                                    [Pos2::new(cx - 3.0, y_hi), Pos2::new(cx + 3.0, y_hi)],
                                    estroke,
                                );
                                cv.line_segment(
                                    [Pos2::new(cx - 3.0, y_lo), Pos2::new(cx + 3.0, y_lo)],
                                    estroke,
                                );
                            }
                            sheetcore::charts::ErrorBarDir::Plus => {
                                cv.line_segment(
                                    [Pos2::new(cx, y_mid), Pos2::new(cx, y_hi)],
                                    estroke,
                                );
                                cv.line_segment(
                                    [Pos2::new(cx - 3.0, y_hi), Pos2::new(cx + 3.0, y_hi)],
                                    estroke,
                                );
                            }
                            sheetcore::charts::ErrorBarDir::Minus => {
                                cv.line_segment(
                                    [Pos2::new(cx, y_mid), Pos2::new(cx, y_lo)],
                                    estroke,
                                );
                                cv.line_segment(
                                    [Pos2::new(cx - 3.0, y_lo), Pos2::new(cx + 3.0, y_lo)],
                                    estroke,
                                );
                            }
                        }
                    }
                }

                // 趋势线（回归拟合 + 方程 & R² 徽章）
                if !skip_draw_this_stacked {
                    for tl in &s.trendlines {
                        let raw: Vec<(f64, f64)> = s
                            .vals
                            .iter()
                            .enumerate()
                            .map(|(i, &v)| ((i + 1) as f64, v))
                            .collect();
                        if let Some(comp) = compute_trendline(&raw, tl) {
                            let base_tcol = tl.color.map(rgb).unwrap_or(base_col);
                            let tcol =
                                focus.map_or(base_tcol, |f| f.apply_series_color(si, base_tcol));
                            let dec_pts = sheetcore::chart_engine::decimate_xy_for_pixels(
                                &comp.points,
                                1.0,
                                n as f64,
                                plot.width(),
                            );
                            let tpts: Vec<Pos2> = dec_pts
                                .iter()
                                .map(|&(tx, ty)| {
                                    let sx = (plot.min.x
                                        + ((tx - 0.5) as f32 / n as f32) * plot.width())
                                    .clamp(plot.min.x, plot.max.x);
                                    let sy = y_of(ty).clamp(plot.min.y, plot.max.y);
                                    Pos2::new(sx, sy)
                                })
                                .collect();
                            cv.dashed_polyline(&tpts, Stroke::new(1.7_f32, tcol), tl.dash);
                            if (tl.show_equation || tl.show_r2) && !tpts.is_empty() {
                                let mut txt = String::new();
                                if tl.show_equation {
                                    txt.push_str(&comp.equation);
                                }
                                if tl.show_r2
                                    && let Some(r2) = comp.r_squared
                                {
                                    if !txt.is_empty() {
                                        txt.push_str("  ");
                                    }
                                    txt.push_str(&format!("R²={r2:.3}"));
                                }
                                let last = tpts[tpts.len() - 1];
                                let anchor_p = Pos2::new(
                                    last.x.clamp(
                                        (plot.min.x + 80.0).min(plot.max.x - 4.0),
                                        plot.max.x - 4.0,
                                    ),
                                    (last.y - 6.0).clamp(plot.min.y + 12.0, plot.max.y - 6.0),
                                );
                                cv.text(
                                    anchor_p,
                                    Align2::RIGHT_BOTTOM,
                                    txt,
                                    FontId::proportional(10.0),
                                    tcol,
                                );
                            }
                        }
                    }
                }

                if let Some(sink) = layers_out.as_deref_mut() {
                    let allow_lw_boost = matches!(
                        skind,
                        ChartKind::Line
                            | ChartKind::LineStacked
                            | ChartKind::Area
                            | ChartKind::AreaStacked
                            | ChartKind::AreaStacked100
                    );
                    let shapes = cv.shapes.drain(layer_start..).collect();
                    sink.series_layers.push(CachedSeriesLayer {
                        target_idx: si,
                        is_pie_slice: false,
                        is_line_pass,
                        allow_lw_boost,
                        shapes,
                    });
                }
            }
        }
    }

    if !deferred_labels.is_empty() {
        let mut placer = LabelPlacer::new(96);
        let bounds = if plot_only { plot } else { inner.union(plot) };
        for (si, lp, al, txt, fg) in deferred_labels {
            let before = cv.shapes.len();
            if placer.try_place_text(cv, lp, al, txt, label_font.clone(), fg, bounds, 1.5)
                && let Some(sink) = layers_out.as_deref_mut()
            {
                for shape in cv.shapes.drain(before..) {
                    sink.placed_labels.push((si, false, shape));
                }
            }
        }
    }

    // 极值自动高亮（针对首个可见系列标出 Max / Min 气泡）
    if !plot_only
        && chart.analytics.highlight_extrema
        && let Some(&(_, s)) = vis.first()
    {
        let mut best_max: Option<(usize, f64)> = None;
        let mut best_min: Option<(usize, f64)> = None;
        for (i, &v) in s.vals.iter().enumerate().take(n) {
            if !v.is_finite() {
                continue;
            }
            if best_max.is_none_or(|(_, mv)| v > mv) {
                best_max = Some((i, v));
            }
            if best_min.is_none_or(|(_, mv)| v < mv) {
                best_min = Some((i, v));
            }
        }
        let sc = if s.secondary { sc2 } else { sc1 };
        let value_fmt = chart_value_label_fmt(chart, s, &raw_y1_fmt);
        let extrema_font = chart_emphasis_small_font(Some(cv.painter.ctx()));
        for (tag, item, bar, badge_c) in [
            ("高", best_max, high_bar, th.pos_color),
            ("低", best_min, low_bar, th.neg_color),
        ] {
            if let Some((idx, v)) = item {
                let value = if chart.kind.is_percent_stacked() {
                    v / totals.get(idx).copied().unwrap_or(1.0).max(1e-12)
                } else { v };
                let (v, p) = bar.unwrap_or_else(|| (v, Pos2::new(
                    plot.min.x + (idx as f32 + 0.5) * slot,
                    plot.max.y - plot.height() * sc.norm(value),
                )));
                cv.circle_filled(p, 4.5, rgb(badge_c));
                cv.circle_stroke(p, 4.5, Stroke::new(1.5_f32, rgb(th.bg)));
                cv.text(
                    Pos2::new(p.x, (p.y - 7.0).max(plot.min.y + 10.0)),
                    Align2::CENTER_BOTTOM,
                    format!("{tag}: {}", format_chart_number(v, value_fmt, sys)),
                    extrema_font.clone(),
                    rgb(badge_c),
                );
            }
        }
    }
}

fn paint_area_mesh(cv: &mut ChartCanvas<'_>, pts: &[Pos2], zero_y: f32, col: Color32) {
    if pts.len() < 2 {
        return;
    }
    let top_fill = col.gamma_multiply(105.0 / 255.0);
    let bot_fill = col.gamma_multiply(16.0 / 255.0);
    let mut mesh = egui::Mesh::default();
    let uv = egui::epaint::WHITE_UV;
    for w in pts.windows(2) {
        let base = mesh.vertices.len() as u32;
        mesh.vertices.extend_from_slice(&[
            egui::epaint::Vertex { pos: w[0], uv, color: top_fill },
            egui::epaint::Vertex { pos: w[1], uv, color: top_fill },
            egui::epaint::Vertex { pos: Pos2::new(w[1].x, zero_y), uv, color: bot_fill },
            egui::epaint::Vertex { pos: Pos2::new(w[0].x, zero_y), uv, color: bot_fill },
        ]);
        mesh.indices
            .extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
    }
    cv.add(egui::Shape::mesh(mesh));
}

/// Horizontal numeric axis shared by bar charts and XY plots. Visit ticks
/// left-to-right even for a reversed scale, so collision checks stay valid.
fn paint_horizontal_ticks(
    cv: &mut ChartCanvas<'_>,
    plot: Rect,
    axis: &AxisConfig,
    scale: &AxisScale,
    th: &ChartThemeSpec,
    sys: DateSystem,
    plot_only: bool,
) {
    let font = FontId::proportional(10.0);
    let mut last_right = f32::NEG_INFINITY;
    for i in 0..scale.ticks.len() {
        let idx = if scale.reverse { scale.ticks.len() - 1 - i } else { i };
        let tick = scale.ticks[idx];
        let x = plot.min.x + plot.width() * scale.norm(tick);
        if axis.show_major_grid {
            cv.dashed_segment(
                Pos2::new(x, plot.min.y),
                Pos2::new(x, plot.max.y),
                Stroke::new(1.0_f32, rgb(th.grid)),
                LineDash::Dot,
            );
        }
        if axis.show_minor_grid && let Some(next) = scale.ticks.get(idx + 1) {
            let mid = plot.min.x + plot.width() * scale.norm((tick + next) * 0.5);
            cv.line_segment(
                [Pos2::new(mid, plot.min.y), Pos2::new(mid, plot.max.y)],
                Stroke::new(0.6_f32, rgb(th.minor_grid)),
            );
        }
        if !plot_only && !axis.hidden {
            let label = format_chart_number(tick, &axis.num_fmt, sys);
            let half_width = 0.5 * measure_text_w(Some(cv.painter), &label, &font);
            if x - half_width >= last_right + 4.0 {
                cv.text(Pos2::new(x, plot.max.y + 4.0), Align2::CENTER_TOP, label, font.clone(), rgb(th.muted_fg));
                last_right = x + half_width;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_horizontal_bars(
    cv: &mut ChartCanvas<'_>,
    inner: Rect,
    plot: Rect,
    chart: &Chart,
    vis: &[(usize, &Series)],
    cats: &[String],
    n: usize,
    sc: &AxisScale,
    y_ax: &AxisConfig,
    raw_y1_fmt: &str,
    totals: &[f64],
    th: &ChartThemeSpec,
    sys: DateSystem,
    focus: Option<SeriesFocus>,
    plot_only: bool,
    mut layers_out: Option<&mut CachedPlotLayers>,
) {
    let trans_focus_only = plot_only && chart.style.transparent_bg && focus.is_some();
    let tick_font = FontId::proportional(10.0);
    if !trans_focus_only {
        let bg_start = cv.shapes.len();
        if !chart.style.transparent_bg {
            cv.rect_filled(plot, 2.0, rgb(th.plot_bg));
        }
        paint_horizontal_ticks(cv, plot, y_ax, sc, th, sys, plot_only);
        let x_ax = chart.effective_x_axis();
        let stroke = Stroke::new(1.1_f32, rgb(th.axis_line));
        if !x_ax.hidden {
            cv.line_segment([plot.left_top(), plot.left_bottom()], stroke);
            if sc.min < 0.0 && sc.max > 0.0 {
                let zx = plot.min.x + plot.width() * sc.zero_norm();
                cv.line_segment([Pos2::new(zx, plot.min.y), Pos2::new(zx, plot.max.y)], stroke);
            }
            if !plot_only && !x_ax.title.is_empty() {
                cv.text(
                    Pos2::new(inner.min.x + 2.0, plot.min.y - 8.0),
                    Align2::LEFT_BOTTOM,
                    &x_ax.title,
                    chart_axis_title_font(Some(cv.painter.ctx())),
                    rgb(th.text_fg),
                );
            }
        }
        if !y_ax.hidden {
            cv.line_segment([plot.left_bottom(), plot.right_bottom()], stroke);
            if !plot_only && !y_ax.title.is_empty() {
                cv.text(
                    Pos2::new(plot.center().x, plot.max.y + 19.0),
                    Align2::CENTER_TOP,
                    &y_ax.title,
                    chart_axis_title_font(Some(cv.painter.ctx())),
                    rgb(th.text_fg),
                );
            }
        }
        if let Some(sink) = layers_out.as_deref_mut() {
            sink.bg_shapes.extend(cv.shapes.drain(bg_start..));
        }
    }
    let zero_x = plot.min.x + plot.width() * sc.zero_norm();
    let row_slot = plot.height() / n.max(1) as f32;
    if !plot_only && !chart.x_axis.hidden {
        let max_rows_lbl = (plot.height() / 14.0).floor().max(2.0) as usize;
        let step_lbl = n.div_ceil(max_rows_lbl).max(1);
        let max_cat_w = (plot.min.x - inner.min.x - 8.0).max(28.0);
        for (i, c) in cats.iter().enumerate().take(n) {
            if i % step_lbl == 0 {
                let y = plot.min.y + (i as f32 + 0.5) * row_slot;
                let (lbl, _) = truncate_to_width(Some(cv.painter), c, &tick_font, max_cat_w);
                cv.text(
                    Pos2::new(plot.min.x - 5.0, y),
                    Align2::RIGHT_CENTER,
                    lbl,
                    tick_font.clone(),
                    rgb(th.text_fg),
                );
            }
        }
    }
    let stacked = chart.kind.is_stacked();
    let pct = chart.kind.is_percent_stacked();
    let caps = chart_label_capabilities(chart);
    let has_data_labels = chart_has_visible_data_labels(chart);
    let pos_code = effective_label_position(chart.kind, &chart.label_opts.position);
    let mut deferred_labels: Vec<(usize, Pos2, Align2, String, Color32)> = Vec::new();
    let gap_frac = (chart.style.gap_width as f32 / 100.0).clamp(0.2, 3.0);
    let group_fill = (1.0 / (1.0 + gap_frac * 0.35)).clamp(0.45, 0.86);
    let max_h_buckets = (plot.height().ceil() as usize).clamp(64, 2048);
    if n > max_h_buckets * 2 {
        let mut pos_acc = if stacked { vec![0.0f64; n] } else { Vec::new() };
        let mut neg_acc = if stacked { vec![0.0f64; n] } else { Vec::new() };
        let buckets = if stacked { max_h_buckets } else { cluster_buckets(plot.height(), vis.len()) };
        let bslot = plot.height() / buckets as f32;
        for (vi, &(si, s)) in vis.iter().enumerate() {
            let is_dimmed = focus.is_some_and(|f| !f.is_focused_series(si));
            let skip_draw_this = trans_focus_only && is_dimmed;
            let layer_start = cv.shapes.len();
            let base_col = series_color_in(chart, th, si);
            let col = focus.map_or(base_col, |f| f.apply_series_color(si, base_col));
            let lbl_text_fg = focus.map_or(rgb(th.text_fg), |f| {
                f.apply_series_color(si, rgb(th.text_fg))
            });
            let val_fmt = chart_value_label_fmt(chart, s, raw_y1_fmt);
            let ser_name = series_label_name(s, si);
            let len = s.vals.len().min(n);
            let mut mesh = egui::Mesh::default();
            for (b, start, end) in category_buckets(n, buckets, len) {
                if stacked {
                    let mut peak_span: Option<(usize, f64, f64, f64)> = None;
                    for i in start..end {
                        let raw = s.vals[i];
                        if !raw.is_finite() {
                            continue;
                        }
                        let denom = totals.get(i).copied().unwrap_or(1.0).max(1e-12);
                        let v = if pct { raw / denom } else { raw };
                        let (v0, v1) = if v >= 0.0 {
                            let a = pos_acc[i];
                            pos_acc[i] += v;
                            (a, pos_acc[i])
                        } else {
                            let a = neg_acc[i];
                            neg_acc[i] += v;
                            (neg_acc[i], a)
                        };
                        if peak_span.is_none_or(|(_, _, p0, p1)| (v1 - v0).abs() > (p1 - p0).abs()) {
                            peak_span = Some((i, raw, v0, v1));
                        }
                    }
                    if !skip_draw_this
                        && let Some((pi, raw, v0, v1)) = peak_span
                    {
                        let y = plot.min.y + bslot * b as f32;
                        let x0 = plot.min.x + plot.width() * sc.norm(v0);
                        let x1 = plot.min.x + plot.width() * sc.norm(v1);
                        let bar_r = Rect::from_min_max(
                            Pos2::new(x0.min(x1), y),
                            Pos2::new(x0.max(x1).max(x0.min(x1) + 1.0), y + bslot.max(1.0)),
                        );
                        mesh.add_colored_rect(bar_r, col);
                        if has_data_labels && b % (buckets / 20).max(1) == 0 {
                            let denom = totals.get(pi).copied().unwrap_or(1.0).max(1e-12);
                            let cat_s = cat_label_name(s, pi);
                            let val_s = format_chart_number(raw, val_fmt, sys);
                            let pct_s = format_percent(raw.abs() / denom);
                            let txt = compose_data_label(
                                chart,
                                caps,
                                Some(&ser_name),
                                Some(&cat_s),
                                Some(&val_s),
                                Some(&pct_s),
                                " · ",
                            );
                            if !txt.is_empty() {
                                let (lp, al, fg) = horizontal_bar_label_anchor(
                                    bar_r,
                                    (raw >= 0.0) ^ sc.reverse,
                                    true,
                                    pos_code,
                                    base_col,
                                    lbl_text_fg,
                                );
                                let fg = focus.map_or(fg, |f| f.apply_series_color(si, fg));
                                deferred_labels.push((si, lp, al, txt, fg));
                            }
                        }
                    }
                } else {
                    if skip_draw_this {
                        continue;
                    }
                    let mut peak = 0.0f64;
                    let mut peak_i = start;
                    let mut found = false;
                    for (off, &raw) in s.vals[start..end].iter().enumerate() {
                        if raw.is_finite() && (!found || raw.abs() > peak.abs()) {
                            peak = raw;
                            peak_i = start + off;
                            found = true;
                        }
                    }
                    if !found {
                        continue;
                    }
                    let bh = bslot / vis.len().max(1) as f32;
                    let y = plot.min.y + bslot * b as f32 + bh * vi as f32;
                    let vx = plot.min.x + plot.width() * sc.norm(peak);
                    let bar_r = Rect::from_min_max(
                        Pos2::new(zero_x.min(vx), y),
                        Pos2::new(zero_x.max(vx).max(zero_x.min(vx) + 1.0), y + bh),
                    );
                    mesh.add_colored_rect(bar_r, col);
                    if has_data_labels && b % (buckets / 20).max(1) == 0 {
                        let cat_s = cat_label_name(s, peak_i);
                        let val_s = format_chart_number(peak, val_fmt, sys);
                        let txt = compose_data_label(
                            chart,
                            caps,
                            Some(&ser_name),
                            Some(&cat_s),
                            Some(&val_s),
                            None,
                            " · ",
                        );
                        if !txt.is_empty() {
                            let (lp, al, fg) = horizontal_bar_label_anchor(
                                bar_r,
                                (peak >= 0.0) ^ sc.reverse,
                                false,
                                pos_code,
                                base_col,
                                lbl_text_fg,
                            );
                            let fg = focus.map_or(fg, |f| f.apply_series_color(si, fg));
                            deferred_labels.push((si, lp, al, txt, fg));
                        }
                    }
                }
            }
            if !mesh.is_empty() {
                cv.add(egui::Shape::mesh(mesh));
            }
            if let Some(sink) = layers_out.as_deref_mut() {
                let shapes = cv.shapes.drain(layer_start..).collect();
                sink.series_layers.push(CachedSeriesLayer {
                    target_idx: si,
                    is_pie_slice: false,
                    is_line_pass: false,
                    allow_lw_boost: false,
                    shapes,
                });
            }
        }
        if !deferred_labels.is_empty() {
            let mut placer = LabelPlacer::new(64);
            let bounds = if plot_only { plot } else { inner.union(plot) };
            for (si, lp, al, txt, fg) in deferred_labels {
                let before = cv.shapes.len();
                if placer.try_place_text(cv, lp, al, txt, tick_font.clone(), fg, bounds, 1.5)
                    && let Some(sink) = layers_out.as_deref_mut()
                {
                    for shape in cv.shapes.drain(before..) {
                        sink.placed_labels.push((si, false, shape));
                    }
                }
            }
        }
        return;
    }
    let mut pos_acc = if stacked { vec![0.0f64; n] } else { Vec::new() };
    let mut neg_acc = if stacked { vec![0.0f64; n] } else { Vec::new() };
    let s_cnt = vis.len().max(1);
    let group_h = row_slot * group_fill;
    let inner_gap = if !stacked && s_cnt > 1 && group_h > s_cnt as f32 * 4.5 {
        2.0f32.min(group_h * 0.14 / (s_cnt - 1) as f32)
    } else if !stacked && s_cnt > 1 && group_h > s_cnt as f32 * 2.5 {
        1.5f32.min(group_h * 0.14 / (s_cnt - 1) as f32)
    } else {
        0.0
    };
    let total_inner_gap = inner_gap * (s_cnt.saturating_sub(1)) as f32;
    let lbl_stride = (n / 64).max(1);
    let use_focus_zorder = focus.is_some() && !stacked;
    let z_passes: usize = if use_focus_zorder { 2 } else { 1 };
    for z_pass in 0..z_passes {
        for (vi, &(si, s)) in vis.iter().enumerate() {
            let is_focused = focus.is_some_and(|f| f.is_focused_series(si));
            let is_dimmed = focus.is_some_and(|f| !f.is_focused_series(si));
            if use_focus_zorder && ((z_pass == 0 && is_focused) || (z_pass == 1 && !is_focused)) {
                continue;
            }
            if trans_focus_only && is_dimmed && !stacked {
                continue;
            }
            let layer_start = cv.shapes.len();
            let skip_draw_this_stacked = trans_focus_only && is_dimmed;
            let base_col = series_color_in(chart, th, si);
            let col = focus.map_or(base_col, |f| f.apply_series_color(si, base_col));
            let lbl_text_fg = focus.map_or(rgb(th.text_fg), |f| {
                f.apply_series_color(si, rgb(th.text_fg))
            });
            let val_fmt = chart_value_label_fmt(chart, s, raw_y1_fmt);
            let ser_name = series_label_name(s, si);
            for (i, &raw) in s.vals.iter().enumerate().take(n) {
                if !raw.is_finite() {
                    continue;
                }
                let denom = totals.get(i).copied().unwrap_or(1.0).max(1e-12);
                let v = if pct { raw / denom } else { raw };
                let (r, bar_cr) = if stacked {
                    let (v0, v1) = if v >= 0.0 {
                        let a = pos_acc[i];
                        pos_acc[i] += v;
                        (a, pos_acc[i])
                    } else {
                        let a = neg_acc[i];
                        neg_acc[i] += v;
                        (neg_acc[i], a)
                    };
                    let bh = group_h.max(2.0);
                    let y = plot.min.y + i as f32 * row_slot + (row_slot - bh) * 0.5;
                    let x0 = plot.min.x + plot.width() * sc.norm(v0);
                    let x1 = plot.min.x + plot.width() * sc.norm(v1);
                    (
                        Rect::from_min_max(
                            Pos2::new(x0.min(x1), y),
                            Pos2::new(x0.max(x1).max(x0.min(x1) + 1.0), y + bh),
                        ),
                        egui::CornerRadius::ZERO,
                    )
                } else {
                    let bh = ((group_h - total_inner_gap) / s_cnt as f32).max(2.0);
                    let y = plot.min.y
                        + i as f32 * row_slot
                        + (row_slot - group_h) * 0.5
                        + (bh + inner_gap) * vi as f32;
                    let vx = plot.min.x + plot.width() * sc.norm(v);
                    let r = Rect::from_min_max(
                        Pos2::new(zero_x.min(vx), y),
                        Pos2::new(zero_x.max(vx).max(zero_x.min(vx) + 1.0), y + bh),
                    );
                    let extends_right = if (vx - zero_x).abs() < 1e-3 {
                        (v >= 0.0) ^ sc.reverse
                    } else {
                        vx > zero_x
                    };
                    let cr = single_end_bar_corner_radius(
                        r,
                        false,
                        extends_right,
                        chart.style.rounded_bars,
                        3,
                    );
                    (r, cr)
                };
                if skip_draw_this_stacked {
                    continue;
                }
                cv.rect_filled(r, bar_cr, col);
                if has_data_labels && i % lbl_stride == 0 {
                    let cat_s = cat_label_name(s, i);
                    let val_s = format_chart_number(raw, val_fmt, sys);
                    let pct_s = stacked.then(|| format_percent(raw.abs() / denom));
                    let txt = compose_data_label(
                        chart,
                        caps,
                        Some(&ser_name),
                        Some(&cat_s),
                        Some(&val_s),
                        pct_s.as_deref(),
                        " · ",
                    );
                    if !txt.is_empty() {
                        let (lp, al, fg) = horizontal_bar_label_anchor(
                            r,
                            (raw >= 0.0) ^ sc.reverse,
                            stacked,
                            pos_code,
                            base_col,
                            lbl_text_fg,
                        );
                        let fg = focus.map_or(fg, |f| f.apply_series_color(si, fg));
                        deferred_labels.push((si, lp, al, txt, fg));
                    }
                }
            }
            if let Some(sink) = layers_out.as_deref_mut() {
                let shapes = cv.shapes.drain(layer_start..).collect();
                sink.series_layers.push(CachedSeriesLayer {
                    target_idx: si,
                    is_pie_slice: false,
                    is_line_pass: false,
                    allow_lw_boost: false,
                    shapes,
                });
            }
        }
    }
    if !deferred_labels.is_empty() {
        let mut placer = LabelPlacer::new(96);
        let bounds = if plot_only { plot } else { inner.union(plot) };
        for (si, lp, al, txt, fg) in deferred_labels {
            let before = cv.shapes.len();
            if placer.try_place_text(cv, lp, al, txt, tick_font.clone(), fg, bounds, 1.5)
                && let Some(sink) = layers_out.as_deref_mut()
            {
                for shape in cv.shapes.drain(before..) {
                    sink.placed_labels.push((si, false, shape));
                }
            }
        }
    }
}

fn paint_waterfall(
    cv: &mut ChartCanvas<'_>,
    inner: Rect,
    plot: Rect,
    chart: &Chart,
    th: &ChartThemeSpec,
    sys: DateSystem,
    content_hash: u64,
) {
    let Some(s) = chart.series.iter().find(|s| !s.hidden) else {
        return;
    };
    let bars = cached_waterfall(chart, s, content_hash);
    if bars.is_empty() {
        return;
    }
    let mut dmin = 0.0f64;
    let mut dmax = 0.0f64;
    for b in bars.iter() {
        dmin = dmin.min(b.y_start).min(b.y_end);
        dmax = dmax.max(b.y_start).max(b.y_end);
    }
    let y_ax = chart.effective_y_axis();
    let sc = compute_axis_scale(dmin, dmax, &y_ax, true, 5);
    paint_plot_frame_and_y_grid(cv, inner, plot, chart, th, &sc, &y_ax, sys, false);
    if !chart.x_axis.hidden {
        paint_category_labels_by(cv, plot, bars.len(), bars.len(), th, |i| bars[i].label.as_str());
    }

    let caps = chart_label_capabilities(chart);
    let has_data_labels = chart_has_visible_data_labels(chart);
    let pos_code = effective_label_position(chart.kind, &chart.label_opts.position);
    let val_fmt = chart_value_label_fmt(chart, s, &y_ax.num_fmt);
    let ser_name = series_label_name(s, 0);
    let mut placer = LabelPlacer::new(64);
    let bounds = inner.union(plot);

    let max_buckets = (plot.width().ceil() as usize).clamp(64, 2048);
    if bars.len() > max_buckets * 2 {
        // Safe pixel-bucket envelope decimation for massive Waterfall series: preserves
        // full vertical bridge envelope [min_y, max_y] & Total/Increase/Decrease semantics
        // inside a single batched Mesh instead of emitting tens of thousands of Rects/Lines.
        let len = bars.len();
        let bslot = plot.width() / max_buckets as f32;
        let bw = bslot.max(1.0);
        let lbl_step = (max_buckets / 24).max(1);
        let mut mesh = egui::Mesh::default();
        for b in 0..max_buckets {
            let start = b * len / max_buckets;
            let end = ((b + 1) * len / max_buckets).min(len);
            if start >= end {
                continue;
            }
            let entry_y = bars[start].y_start;
            let exit_y = bars[end - 1].y_end;
            let mut min_y = f64::INFINITY;
            let mut max_y = f64::NEG_INFINITY;
            let mut has_total = false;
            let mut peak_idx = start;
            let mut peak_abs = -1.0f64;
            for i in start..end {
                let item = &bars[i];
                min_y = min_y.min(item.y_start).min(item.y_end);
                max_y = max_y.max(item.y_start).max(item.y_end);
                if item.kind == WaterfallBarKind::Total {
                    has_total = true;
                }
                if item.delta.abs() > peak_abs {
                    peak_abs = item.delta.abs();
                    peak_idx = i;
                }
            }
            let kind = if has_total {
                WaterfallBarKind::Total
            } else if exit_y >= entry_y {
                WaterfallBarKind::Increase
            } else {
                WaterfallBarKind::Decrease
            };
            let col = rgb(match kind {
                WaterfallBarKind::Increase => th.pos_color,
                WaterfallBarKind::Decrease => th.neg_color,
                WaterfallBarKind::Total => th.total_color,
            });
            let ya = plot.max.y - plot.height() * sc.norm(min_y);
            let yb = plot.max.y - plot.height() * sc.norm(max_y);
            let bx = plot.min.x + b as f32 * bslot;
            let r = Rect::from_min_max(
                Pos2::new(bx, ya.min(yb)),
                Pos2::new(bx + bw, ya.max(yb).max(ya.min(yb) + 1.0)),
            );
            mesh.add_colored_rect(r, col);
            if has_data_labels && b % lbl_step == 0 {
                let rep = &bars[peak_idx];
                let prefix = match rep.kind {
                    WaterfallBarKind::Increase if rep.delta > 0.0 => "+",
                    _ => "",
                };
                let val_s = format!("{prefix}{}", format_chart_number(rep.delta, val_fmt, sys));
                let txt = compose_data_label(
                    chart,
                    caps,
                    Some(&ser_name),
                    Some(&rep.label),
                    Some(&val_s),
                    None,
                    " · ",
                );
                if !txt.is_empty() {
                    let (lp, al, fg) = vertical_bar_label_anchor(
                        r,
                        kind != WaterfallBarKind::Decrease,
                        false,
                        pos_code,
                        col,
                        col,
                    );
                    placer.try_place_text(cv, lp, al, txt, FontId::proportional(10.0), fg, bounds, 1.5);
                }
            }
        }
        if !mesh.is_empty() {
            cv.add(egui::Shape::mesh(mesh));
        }
        return;
    }

    let slot = plot.width() / bars.len() as f32;
    let bw = (slot * 0.62).max(4.0);
    for (i, b) in bars.iter().enumerate() {
        let bx = plot.min.x + i as f32 * slot + (slot - bw) * 0.5;
        let ya = plot.max.y - plot.height() * sc.norm(b.y_start);
        let yb = plot.max.y - plot.height() * sc.norm(b.y_end);
        let col = rgb(match b.kind {
            WaterfallBarKind::Increase => th.pos_color,
            WaterfallBarKind::Decrease => th.neg_color,
            WaterfallBarKind::Total => th.total_color,
        });
        let r = Rect::from_min_max(
            Pos2::new(bx, ya.min(yb)),
            Pos2::new(bx + bw, ya.max(yb).max(ya.min(yb) + 2.0)),
        );
        let bar_cr = match b.kind {
            WaterfallBarKind::Total => {
                single_end_bar_corner_radius(r, true, yb <= ya, chart.style.rounded_bars, 3)
            }
            _ => {
                if chart.style.rounded_bars {
                    let rad = 3u8.min((r.width().min(r.height()) * 0.5).floor().max(0.0) as u8);
                    egui::CornerRadius::same(rad)
                } else {
                    egui::CornerRadius::ZERO
                }
            }
        };
        cv.rect_filled(r, bar_cr, col);
        // 虚线桥连接下一柱起点
        if i + 1 < bars.len() {
            let next_bx = plot.min.x + (i + 1) as f32 * slot + (slot - bw) * 0.5;
            cv.dashed_segment(
                Pos2::new(r.max.x, yb),
                Pos2::new(next_bx, yb),
                Stroke::new(1.0_f32, rgb(th.axis_line)),
                LineDash::Dot,
            );
        }
        if has_data_labels {
            let prefix = match b.kind {
                WaterfallBarKind::Increase if b.delta > 0.0 => "+",
                _ => "",
            };
            let val_s = format!("{prefix}{}", format_chart_number(b.delta, val_fmt, sys));
            let txt = compose_data_label(
                chart,
                caps,
                Some(&ser_name),
                Some(&b.label),
                Some(&val_s),
                None,
                " · ",
            );
            if !txt.is_empty() {
                let (lp, al, fg) = vertical_bar_label_anchor(
                    r,
                    b.kind != WaterfallBarKind::Decrease,
                    false,
                    pos_code,
                    col,
                    col,
                );
                placer.try_place_text(cv, lp, al, txt, FontId::proportional(10.0), fg, bounds, 1.5);
            }
        }
    }
}

fn paint_funnel(
    cv: &mut ChartCanvas<'_>,
    plot: Rect,
    chart: &Chart,
    th: &ChartThemeSpec,
    sys: DateSystem,
    content_hash: u64,
) {
    let Some(s) = chart.series.iter().find(|s| !s.hidden) else {
        return;
    };
    let stages = cached_funnel(chart, s, content_hash);
    if stages.is_empty() {
        return;
    }
    let stages = sheetcore::chart_engine::cap_funnel_stages_for_height(&stages, plot.height());
    let n = stages.len();
    let row_h = (plot.height() / n as f32).min(46.0);
    let y0 = plot.min.y + (plot.height() - row_h * n as f32) * 0.5;
    let cx = plot.center().x;
    let max_w = plot.width() * 0.68;
    let y_fmt = chart.effective_y_axis().num_fmt;
    let val_fmt = chart_value_label_fmt(chart, s, &y_fmt);
    let caps = chart_label_capabilities(chart);
    let has_data_labels = chart_has_visible_data_labels(chart) && row_h >= 10.0;
    let pos_code = effective_label_position(chart.kind, &chart.label_opts.position);
    let ser_name = series_label_name(s, 0);

    for (i, st) in stages.iter().enumerate() {
        let wt = max_w * st.width_frac as f32;
        let wb = stages
            .get(i + 1)
            .map(|nx| max_w * nx.width_frac as f32)
            .unwrap_or(wt * 0.8);
        let y1 = y0 + i as f32 * row_h + 2.0;
        let y2 = y1 + row_h - 4.0;
        let cy = (y1 + y2) * 0.5;
        let col = rgb(th.palette[i % th.palette.len()]);
        let pts = vec![
            Pos2::new(cx - wt * 0.5, y1),
            Pos2::new(cx + wt * 0.5, y1),
            Pos2::new(cx + wb * 0.5, y2),
            Pos2::new(cx - wb * 0.5, y2),
        ];
        cv.add(egui::Shape::convex_polygon(pts, col, Stroke::NONE));
        if !has_data_labels {
            continue;
        }
        let val_s = format_chart_number(st.value, val_fmt, sys);
        let pct_badge = st
            .step_conv
            .map(|c| format!("转化 {}", format_percent(c)))
            .or_else(|| st.total_conv.map(format_percent));
        let right_x = (cx + wt.max(wb) * 0.5 + 8.0).min(plot.max.x - 4.0);
        let avail_right = (plot.max.x - right_x).max(24.0);
        if pos_code == "outEnd" {
            let full = compose_data_label(
                chart,
                caps,
                Some(&ser_name),
                Some(&st.label),
                Some(&val_s),
                pct_badge.as_deref(),
                " · ",
            );
            if !full.is_empty() {
                let font = FontId::proportional(11.0);
                let (trunc, _) = truncate_to_width(Some(cv.painter), &full, &font, avail_right);
                cv.text(Pos2::new(right_x, cy), Align2::LEFT_CENTER, trunc, font, rgb(th.text_fg));
            }
        } else {
            let mut inner_parts: Vec<&str> = Vec::with_capacity(3);
            if caps.supports_series && chart.label_opts.show_ser && !ser_name.is_empty() {
                inner_parts.push(&ser_name);
            }
            if caps.supports_category && chart.label_opts.show_cat && !st.label.is_empty() {
                inner_parts.push(&st.label);
            }
            if caps.supports_value && chart.show_labels && !val_s.is_empty() {
                inner_parts.push(&val_s);
            }
            let inner_txt = if !inner_parts.is_empty() {
                inner_parts.join(" · ")
            } else if caps.supports_percent && chart.label_opts.show_pct {
                pct_badge.clone().unwrap_or_default()
            } else {
                String::new()
            };
            if !inner_txt.is_empty() {
                let font = FontId::proportional(11.0);
                let inner_max_w = (wt.max(wb) - 8.0).max(24.0);
                let (trunc, _) = truncate_to_width(Some(cv.painter), &inner_txt, &font, inner_max_w);
                cv.text(Pos2::new(cx, cy), Align2::CENTER_CENTER, trunc, font, contrast_text_color(col));
            }
            if !inner_parts.is_empty()
                && caps.supports_percent
                && chart.label_opts.show_pct
                && let Some(pct_s) = pct_badge
            {
                let font = FontId::proportional(10.0);
                let (trunc, _) = truncate_to_width(Some(cv.painter), &pct_s, &font, avail_right);
                cv.text(Pos2::new(right_x, cy), Align2::LEFT_CENTER, trunc, font, rgb(th.muted_fg));
            }
        }
    }
}

fn paint_treemap(
    cv: &mut ChartCanvas<'_>,
    plot: Rect,
    chart: &Chart,
    th: &ChartThemeSpec,
    sys: DateSystem,
    content_hash: u64,
) {
    let Some(s) = chart.series.iter().find(|s| !s.hidden) else {
        return;
    };
    let tiles = cached_treemap_tiles_local(chart, s, plot.size(), content_hash);
    let y_fmt = chart.effective_y_axis().num_fmt;
    let val_fmt = chart_value_label_fmt(chart, s, &y_fmt);
    let caps = chart_label_capabilities(chart);
    let has_data_labels = chart_has_visible_data_labels(chart);
    let pos_code = effective_label_position(chart.kind, &chart.label_opts.position);
    let ser_name = series_label_name(s, 0);
    for (i, t) in tiles.iter().enumerate() {
        let r = Rect::from_min_size(
            Pos2::new(plot.min.x + t.x, plot.min.y + t.y),
            Vec2::new(t.w, t.h),
        )
        .shrink(1.0);
        if r.width() <= 1.0 || r.height() <= 1.0 {
            continue;
        }
        let col = rgb(th.palette[i % th.palette.len()]);
        cv.rect_filled(r, 3.0, col);
        if !has_data_labels || r.width() < 22.0 || r.height() < 14.0 {
            continue;
        }
        let mut line1_parts: Vec<&str> = Vec::with_capacity(2);
        if caps.supports_series && chart.label_opts.show_ser && !ser_name.is_empty() {
            line1_parts.push(&ser_name);
        }
        if caps.supports_category && chart.label_opts.show_cat && !t.label.is_empty() {
            line1_parts.push(&t.label);
        }
        let line1 = line1_parts.join(" · ");

        let val_s = format_chart_number(t.value, val_fmt, sys);
        let pct_s = format_percent(t.share);
        let mut line2_parts: Vec<&str> = Vec::with_capacity(2);
        if caps.supports_value && chart.show_labels && !val_s.is_empty() {
            line2_parts.push(&val_s);
        }
        if caps.supports_percent && chart.label_opts.show_pct && !pct_s.is_empty() {
            line2_parts.push(&pct_s);
        }
        let line2 = line2_parts.join(" · ");

        let fg = contrast_text_color(col);
        let sub_fg = Color32::from_rgba_unmultiplied(fg.r(), fg.g(), fg.b(), 215);
        let max_w = (r.width() - 6.0).max(16.0);
        let title_font = chart_legend_font(Some(cv.painter.ctx()));
        let sub_font = FontId::proportional(10.0);

        match (!line1.is_empty(), !line2.is_empty() && r.height() >= 30.0) {
            (true, true) => {
                let (t1, _) = truncate_to_width(Some(cv.painter), &line1, &title_font, max_w);
                let (t2, _) = truncate_to_width(Some(cv.painter), &line2, &sub_font, max_w);
                let (y1, y2, al) = match pos_code {
                    "inEnd" => (r.min.y + 4.0, r.min.y + 18.0, Align2::CENTER_TOP),
                    "inBase" => (r.max.y - 18.0, r.max.y - 4.0, Align2::CENTER_BOTTOM),
                    _ => (r.center().y - 6.5, r.center().y + 7.5, Align2::CENTER_CENTER),
                };
                cv.text(Pos2::new(r.center().x, y1), al, t1, title_font, fg);
                cv.text(Pos2::new(r.center().x, y2), al, t2, sub_font, sub_fg);
            }
            (true, false) => {
                let single = if !line2.is_empty() {
                    format!("{line1} · {line2}")
                } else {
                    line1
                };
                let (t1, _) = truncate_to_width(Some(cv.painter), &single, &title_font, max_w);
                let (y, al) = match pos_code {
                    "inEnd" => (r.min.y + 3.0, Align2::CENTER_TOP),
                    "inBase" => (r.max.y - 3.0, Align2::CENTER_BOTTOM),
                    _ => (r.center().y, Align2::CENTER_CENTER),
                };
                cv.text(Pos2::new(r.center().x, y), al, t1, title_font, fg);
            }
            (false, _) if !line2.is_empty() => {
                let (t2, _) = truncate_to_width(Some(cv.painter), &line2, &sub_font, max_w);
                let (y, al) = match pos_code {
                    "inEnd" => (r.min.y + 3.0, Align2::CENTER_TOP),
                    "inBase" => (r.max.y - 3.0, Align2::CENTER_BOTTOM),
                    _ => (r.center().y, Align2::CENTER_CENTER),
                };
                cv.text(Pos2::new(r.center().x, y), al, t2, sub_font, fg);
            }
            _ => {}
        }
    }
}

fn paint_histogram(
    cv: &mut ChartCanvas<'_>,
    inner: Rect,
    plot: Rect,
    chart: &Chart,
    th: &ChartThemeSpec,
    sys: DateSystem,
    content_hash: u64,
) {
    let Some(s) = chart.series.iter().find(|s| !s.hidden) else {
        return;
    };
    let bins = cached_histogram(chart, s, content_hash);
    if bins.is_empty() {
        return;
    }
    let max_c = bins.iter().map(|b| b.count).max().unwrap_or(1) as f64;
    let total_c = bins.iter().map(|b| b.count).sum::<usize>().max(1) as f64;
    let y_ax = chart.effective_y_axis();
    let sc = compute_axis_scale(0.0, max_c, &y_ax, true, 5);
    paint_plot_frame_and_y_grid(cv, inner, plot, chart, th, &sc, &y_ax, sys, false);
    if !chart.x_axis.hidden {
        paint_category_labels_by(cv, plot, bins.len(), bins.len(), th, |i| bins[i].label.as_str());
    }

    let slot = plot.width() / bins.len() as f32;
    let col = series_color_in(chart, th, 0);
    let caps = chart_label_capabilities(chart);
    let has_data_labels = chart_has_visible_data_labels(chart);
    let pos_code = effective_label_position(chart.kind, &chart.label_opts.position);
    let ser_name = if s.name.is_empty() {
        crate::i18n::pick("频数", "Frequency").to_string()
    } else {
        s.name.clone()
    };
    let mut placer = LabelPlacer::new(64);
    let bounds = inner.union(plot);
    let mut pareto_pts = Vec::new();
    let zero = plot.max.y - plot.height() * sc.zero_norm();
    for (i, b) in bins.iter().enumerate() {
        let bx = plot.min.x + i as f32 * slot + 1.5;
        let bw = (slot - 3.0).max(2.0);
        let vy = plot.max.y - plot.height() * sc.norm(b.count as f64);
        let r = Rect::from_two_pos(Pos2::new(bx, vy), Pos2::new(bx + bw, zero));
        let bar_cr = single_end_bar_corner_radius(r, true, !sc.reverse, chart.style.rounded_bars, 3);
        cv.rect_filled(r, bar_cr, col);
        if has_data_labels {
            let cnt_s = b.count.to_string();
            let pct_s = format_percent(b.count as f64 / total_c);
            let txt = compose_data_label(
                chart,
                caps,
                Some(&ser_name),
                Some(&b.label),
                Some(&cnt_s),
                Some(&pct_s),
                " · ",
            );
            if !txt.is_empty() {
                let (lp, al, fg) = vertical_bar_label_anchor(r, !sc.reverse, false, pos_code, col, rgb(th.text_fg));
                placer.try_place_text(cv, lp, al, txt, FontId::proportional(10.0), fg, bounds, 1.5);
            }
        }
        if chart.analytics.show_pareto_line {
            let py = plot.max.y - plot.height() * b.cum_pct as f32;
            pareto_pts.push(Pos2::new(r.center().x, py));
        }
    }
    if chart.analytics.show_pareto_line && pareto_pts.len() >= 2 {
        let pcol = rgb(th.palette[1]);
        cv.dashed_polyline(&pareto_pts, Stroke::new(2.0_f32, pcol), LineDash::Solid);
        for &p in &pareto_pts {
            cv.marker(p, 3.0, MarkerStyle::Circle, pcol, rgb(th.bg));
        }
        // 右侧 0%~100% 帕累托次纵轴与刻度（right_pad 已预留充足宽度避免裁切）
        cv.line_segment(
            [Pos2::new(plot.max.x, plot.min.y), Pos2::new(plot.max.x, plot.max.y)],
            Stroke::new(1.1_f32, rgb(th.axis_line)),
        );
        for k in 0..=4 {
            let f = k as f32 / 4.0;
            let y = plot.max.y - plot.height() * f;
            cv.text(
                Pos2::new(plot.max.x + 5.0, y),
                Align2::LEFT_CENTER,
                format!("{}%", k * 25),
                FontId::proportional(10.0),
                pcol,
            );
        }
    }
}

fn paint_box_whisker(
    cv: &mut ChartCanvas<'_>,
    inner: Rect,
    plot: Rect,
    chart: &Chart,
    th: &ChartThemeSpec,
    sys: DateSystem,
    content_hash: u64,
) {
    let boxes = cached_box_whisker(chart, content_hash);
    if boxes.is_empty() {
        return;
    }
    let mut lo = f64::INFINITY;
    let mut hi = f64::NEG_INFINITY;
    for b in boxes.iter() {
        lo = lo.min(b.whisker_lo);
        hi = hi.max(b.whisker_hi);
        for &o in &b.outliers {
            lo = lo.min(o);
            hi = hi.max(o);
        }
    }
    let y_ax = chart.effective_y_axis();
    let sc = compute_axis_scale(lo, hi, &y_ax, false, 5);
    paint_plot_frame_and_y_grid(cv, inner, plot, chart, th, &sc, &y_ax, sys, false);
    if !chart.x_axis.hidden {
        paint_category_labels_by(cv, plot, boxes.len(), boxes.len(), th, |i| boxes[i].label.as_str());
    }

    let slot = plot.width() / boxes.len() as f32;
    let bw = (slot * 0.44).clamp(12.0, 56.0);
    let caps = chart_label_capabilities(chart);
    let has_data_labels = chart_has_visible_data_labels(chart);
    let pos_code = effective_label_position(chart.kind, &chart.label_opts.position);
    let grouped = box_whisker_is_category_grouped(chart);
    let single_ser_name = chart
        .series
        .iter()
        .enumerate()
        .find(|(_, s)| !s.hidden)
        .map(|(si, s)| series_label_name(s, si))
        .unwrap_or_default();
    let val_fmt = if !chart.label_opts.num_fmt.is_empty() {
        chart.label_opts.num_fmt.as_str()
    } else {
        y_ax.num_fmt.as_str()
    };
    let mut placer = LabelPlacer::new(64);
    let bounds = inner.union(plot);
    for (i, b) in boxes.iter().enumerate() {
        let cx = plot.min.x + (i as f32 + 0.5) * slot;
        let y_of = |v: f64| plot.max.y - plot.height() * sc.norm(v);
        let col = b.series_index.map_or_else(
            || rgb(th.palette[i % th.palette.len()]),
            |idx| series_color_in(chart, th, idx),
        );
        let st = Stroke::new(1.6_f32, col);
        let y_lo = y_of(b.whisker_lo);
        let y_hi = y_of(b.whisker_hi);
        let y_q1 = y_of(b.q1);
        let y_q3 = y_of(b.q3);
        let y_med = y_of(b.median);
        let y_mean = y_of(b.mean);

        cv.line_segment([Pos2::new(cx, y_lo), Pos2::new(cx, y_hi)], st);
        cv.line_segment([Pos2::new(cx - bw * 0.3, y_lo), Pos2::new(cx + bw * 0.3, y_lo)], st);
        cv.line_segment([Pos2::new(cx - bw * 0.3, y_hi), Pos2::new(cx + bw * 0.3, y_hi)], st);
        let box_r = Rect::from_min_max(
            Pos2::new(cx - bw * 0.5, y_q3.min(y_q1)),
            Pos2::new(cx + bw * 0.5, y_q3.max(y_q1).max(y_q3.min(y_q1) + 2.0)),
        );
        cv.rect_filled(box_r, 2.0, rgba(th.palette[i % th.palette.len()], 60));
        cv.rect_stroke(box_r, 2.0, st, egui::StrokeKind::Inside);
        cv.line_segment([Pos2::new(box_r.min.x, y_med), Pos2::new(box_r.max.x, y_med)], Stroke::new(2.4_f32, col));
        // 均值叉号
        cv.line_segment([Pos2::new(cx - 3.5, y_mean - 3.5), Pos2::new(cx + 3.5, y_mean + 3.5)], st);
        cv.line_segment([Pos2::new(cx + 3.5, y_mean - 3.5), Pos2::new(cx - 3.5, y_mean + 3.5)], st);
        let mut seen_outlier_y: std::collections::HashSet<i32> = std::collections::HashSet::new();
        for &ov in &b.outliers {
            let oy = y_of(ov);
            if seen_outlier_y.insert(oy.round() as i32) {
                cv.circle_filled(Pos2::new(cx, oy), 3.0, col);
            }
        }
        if has_data_labels {
            let val_s = format_chart_number(b.median, val_fmt, sys);
            let ser_s = if grouped {
                single_ser_name.as_str()
            } else {
                b.label.as_str()
            };
            let cat_opt = grouped.then_some(b.label.as_str());
            let txt = compose_data_label(
                chart,
                caps,
                Some(ser_s),
                cat_opt,
                Some(&val_s),
                None,
                " · ",
            );
            if !txt.is_empty() {
                let (lp, al) = match pos_code {
                    "b" => (Pos2::new(cx, y_lo + 4.0), Align2::CENTER_TOP),
                    "l" => (Pos2::new(box_r.min.x - 4.0, y_med), Align2::RIGHT_CENTER),
                    "r" => (Pos2::new(box_r.max.x + 4.0, y_med), Align2::LEFT_CENTER),
                    "ctr" => (Pos2::new(cx, y_med), Align2::CENTER_CENTER),
                    _ => (Pos2::new(cx, y_hi - 4.0), Align2::CENTER_BOTTOM),
                };
                placer.try_place_text(cv, lp, al, txt, FontId::proportional(10.0), rgb(th.text_fg), bounds, 1.5);
            }
        }
    }
}

fn xy_points(series: &Series) -> impl Iterator<Item = (usize, f64, f64)> + '_ {
    series.vals.iter().enumerate().filter_map(move |(i, &y)| {
        let x = series.scatter_x(i);
        (x.is_finite() && y.is_finite()).then_some((i, x, y))
    })
}

type ScatterScales = (AxisScale, AxisScale, AxisScale, f64);

fn scatter_scales(chart: &Chart, vis: &[(usize, &Series)]) -> Option<ScatterScales> {
    let (mut xmin, mut xmax) = (f64::INFINITY, f64::NEG_INFINITY);
    let mut ybounds = [(f64::INFINITY, f64::NEG_INFINITY); 2];
    let mut smax = 1.0_f64;
    for &(_, s) in vis {
        if !matches!(s.effective_kind(chart.kind), ChartKind::Scatter | ChartKind::Bubble) { continue; }
        let bounds = &mut ybounds[usize::from(s.secondary)];
        for (_, x, y) in xy_points(s) {
            xmin = xmin.min(x);
            xmax = xmax.max(x);
            bounds.0 = bounds.0.min(y);
            bounds.1 = bounds.1.max(y);
        }
        for &size in &s.sizes { if size.is_finite() { smax = smax.max(size); } }
    }
    xmin.is_finite().then(|| (
        compute_axis_scale(xmin, xmax, &chart.effective_x_axis(), false, 5),
        compute_axis_scale(ybounds[0].0, ybounds[0].1, &chart.effective_y_axis(), false, 5),
        compute_axis_scale(ybounds[1].0, ybounds[1].1, &chart.y2_axis, false, 5),
        smax,
    ))
}

#[allow(clippy::too_many_arguments)]
fn paint_scatter_bubble(
    cv: &mut ChartCanvas<'_>,
    layout: &ChartLayout,
    chart: &Chart,
    th: &ChartThemeSpec,
    sys: DateSystem,
    focus: Option<SeriesFocus>,
    plot_only: bool,
    mut layers_out: Option<&mut CachedPlotLayers>,
) {
    let vis: Vec<(usize, &Series)> = chart
        .series
        .iter()
        .enumerate()
        .filter(|(_, s)| !s.hidden)
        .collect();
    let (inner, plot) = (layout.inner, layout.plot);
    let Some((xsc, ysc, y2sc, smax)) = layout.scatter.as_ref() else { return };
    let x_ax = chart.effective_x_axis();
    let trans_focus_only = plot_only && chart.style.transparent_bg && focus.is_some();
    let tick_font = FontId::proportional(10.0);
    if !trans_focus_only {
        let bg_start = cv.shapes.len();
        paint_plot_frame_and_y_grid(
            cv,
            inner,
            plot,
            chart,
            th,
            ysc,
            &chart.effective_y_axis(),
            sys,
            plot_only,
        );
        paint_secondary_axis(cv, inner, plot, chart, th, y2sc, sys, plot_only);
        paint_horizontal_ticks(cv, plot, &x_ax, xsc, th, sys, plot_only);
        if let Some(sink) = layers_out.as_deref_mut() {
            sink.bg_shapes.extend(cv.shapes.drain(bg_start..));
        }
    }

    let mut deferred_labels: Vec<(usize, Pos2, Align2, String, Color32)> = Vec::new();
    let z_passes: usize = if focus.is_some() { 2 } else { 1 };
    for z_pass in 0..z_passes {
        for &(si, s) in &vis {
            let is_focused = focus.is_some_and(|f| f.is_focused_series(si));
            let is_dimmed = focus.is_some_and(|f| !f.is_focused_series(si));
            if focus.is_some() && ((z_pass == 0 && is_focused) || (z_pass == 1 && !is_focused)) {
                continue;
            }
            if trans_focus_only && is_dimmed {
                continue;
            }
            let layer_start = cv.shapes.len();
            let yscale = if s.secondary { y2sc } else { ysc };
            let mut xy_labels: Vec<(Pos2, Align2, String, Color32)> = Vec::new();
            paint_xy_series(
                cv,
                plot,
                chart,
                si,
                s,
                xsc,
                yscale,
                *smax,
                chart.kind == ChartKind::Bubble,
                th,
                sys,
                &mut xy_labels,
                focus,
            );
            for (lp, al, txt, fg) in xy_labels {
                deferred_labels.push((si, lp, al, txt, fg));
            }
            if let Some(sink) = layers_out.as_deref_mut() {
                let shapes = cv.shapes.drain(layer_start..).collect();
                sink.series_layers.push(CachedSeriesLayer {
                    target_idx: si,
                    is_pie_slice: false,
                    is_line_pass: true,
                    allow_lw_boost: false,
                    shapes,
                });
            }
        }
    }
    if !deferred_labels.is_empty() {
        let mut placer = LabelPlacer::new(96);
        let bounds = if plot_only { plot } else { inner.union(plot) };
        for (si, lp, al, txt, fg) in deferred_labels {
            let before = cv.shapes.len();
            if placer.try_place_text(cv, lp, al, txt, tick_font.clone(), fg, bounds, 1.5)
                && let Some(sink) = layers_out.as_deref_mut()
            {
                for shape in cv.shapes.drain(before..) {
                    sink.placed_labels.push((si, false, shape));
                }
            }
        }
    }
}

const DENSE_XY_THRESHOLD: usize = 2_000;

/// Bounded per-series GPU mesh batch cache for dense Scatter & Bubble charts.
/// Keyed by exact 128-bit content hash over `xv`/`vals`/(and `sizes` for Bubble) so
/// in-place single-element edits immediately invalidate without cloning or comparing `Vec<f64>`.
#[derive(Clone, Copy, PartialEq, Eq)]
struct ScatterBatchKey {
    chart_uid: u64,
    plot_bits: [u32; 4],
    axes_bits: [(u64, u64, Option<u64>, bool); 2],
    smax_bits: u64,
    color: Color32,
    focused: bool,
    is_bubble: bool,
    marker: MarkerStyle,
    xv_len: usize,
    vals_len: usize,
    sizes_len: usize,
    data_hash: u128,
}

struct ScatterBatch {
    key: ScatterBatchKey,
    meshes: Vec<std::sync::Arc<egui::Mesh>>,
}

/// Procedural 64×64 antialiased circular ring texture for batched dense Bubble outlines.
fn dense_bubble_ring_texture(ctx: &egui::Context) -> egui::TextureId {
    let id = egui::Id::new("chart_bubble_ring_marker");
    if let Some(handle) = ctx.data(|d| d.get_temp::<egui::TextureHandle>(id)) {
        return handle.id();
    }
    const N: usize = 64;
    let mut rgba = Vec::with_capacity(N * N * 4);
    for row in 0..N {
        for col in 0..N {
            let x = (col as f32 + 0.5) * (2.0 / N as f32) - 1.0;
            let y = (row as f32 + 0.5) * (2.0 / N as f32) - 1.0;
            let dist = x.hypot(y);
            let outer = ((1.0 - dist) * 16.0).clamp(0.0, 1.0);
            let inner = ((dist - 0.86) * 16.0).clamp(0.0, 1.0);
            let alpha = (outer * inner).clamp(0.0, 1.0);
            rgba.extend_from_slice(&[255, 255, 255, (alpha * 255.0).round() as u8]);
        }
    }
    let image = egui::ColorImage::from_rgba_unmultiplied([N, N], &rgba);
    let handle = ctx.load_texture("chart-bubble-ring", image, egui::TextureOptions::LINEAR);
    let texture = handle.id();
    ctx.data_mut(|d| d.insert_temp(id, handle));
    texture
}

/// The normal scatter marker has the same fill and stroke color. Reuse a
/// small antialiased mask instead of tessellating two shapes per point. A
/// separate texture keeps cached chart meshes independent of font atlas growth.
fn dense_marker_texture(ctx: &egui::Context, style: MarkerStyle) -> egui::TextureId {
    let id = egui::Id::new(("chart_scatter_marker", style));
    if let Some(handle) = ctx.data(|d| d.get_temp::<egui::TextureHandle>(id)) {
        return handle.id();
    }
    const N: usize = 32;
    let mut rgba = Vec::with_capacity(N * N * 4);
    for row in 0..N {
        for col in 0..N {
            let x = ((col as f32 + 0.5) * (2.0 / N as f32) - 1.0).abs();
            let y = (row as f32 + 0.5) * (2.0 / N as f32) - 1.0;
            let distance = match style {
                MarkerStyle::Square => {
                    // Match the rounded corners on the small-series square.
                    let q = Vec2::new(x, y.abs()) - Vec2::splat(0.75);
                    q.max(Vec2::ZERO).length() + q.x.max(q.y).min(0.0) + 0.75
                }
                MarkerStyle::Diamond => x + y.abs(),
                MarkerStyle::Triangle => (y / 0.8).max(x * (1.8 / 0.95) - y),
                _ => x.hypot(y),
            };
            let alpha = ((1.0 - distance) * 6.0).clamp(0.0, 1.0);
            rgba.extend_from_slice(&[255, 255, 255, (alpha * 255.0).round() as u8]);
        }
    }
    let image = egui::ColorImage::from_rgba_unmultiplied([N, N], &rgba);
    let handle = ctx.load_texture("chart-scatter-marker", image, egui::TextureOptions::LINEAR);
    let texture = handle.id();
    ctx.data_mut(|d| d.insert_temp(id, handle));
    texture
}

#[allow(clippy::too_many_arguments)]
fn paint_xy_series(
    cv: &mut ChartCanvas<'_>,
    plot: Rect,
    chart: &Chart,
    si: usize,
    s: &Series,
    xsc: &AxisScale,
    ysc: &AxisScale,
    smax: f64,
    is_bubble: bool,
    th: &ChartThemeSpec,
    sys: DateSystem,
    deferred_labels: &mut Vec<(Pos2, Align2, String, Color32)>,
    focus: Option<SeriesFocus>,
) {
    let base_col = series_color_in(chart, th, si);
    let col = focus.map_or(base_col, |f| f.apply_series_color(si, base_col));
    let is_focused = focus.is_some_and(|f| f.is_focused_series(si));
    let lbl_text_fg = focus.map_or(rgb(th.text_fg), |f| {
        f.apply_series_color(si, rgb(th.text_fg))
    });
    let need_trend = !s.trendlines.is_empty();
    let caps = chart_label_capabilities(chart);
    let has_data_labels = chart_has_visible_data_labels(chart);
    let pos_code = effective_label_position(chart.kind, &chart.label_opts.position);
    let raw_y1_fmt = chart.effective_y_axis().num_fmt;
    let val_fmt = chart_value_label_fmt(chart, s, &raw_y1_fmt);
    let x_fmt = chart.effective_x_axis().num_fmt;
    let ser_name = series_label_name(s, si);
    let lbl_stride = (s.vals.len() / 64).max(1);
    let mut raw_xy = if need_trend {
        Vec::with_capacity(s.vals.len())
    } else {
        Vec::new()
    };
    // 2D 像素网格去重位图：海量散点/气泡图（>2000 点）在同一 2x2 像素格仅绘制首个标记，避免提交十万级重复圆/多边形。
    let dedup_grid = s.vals.len() > DENSE_XY_THRESHOLD;
    let gw = if dedup_grid {
        ((plot.width().ceil() as usize) / 2).clamp(1, 1024)
    } else {
        0
    };
    let gh = if dedup_grid {
        ((plot.height().ceil() as usize) / 2).clamp(1, 1024)
    } else {
        0
    };
    let marker_style = if s.marker == MarkerStyle::Auto {
        MarkerStyle::Circle
    } else {
        s.marker
    };
    let batch_markers = dedup_grid && !is_bubble && marker_style != MarkerStyle::None;
    let batch_bubbles = dedup_grid && is_bubble;
    let cache_slot = ((batch_markers || batch_bubbles)
        && !need_trend
        && !has_data_labels
        && si < 8
        && (focus.is_none() || focus.is_some_and(|f| f.t >= 1.0)))
    .then(|| {
        let axis = |a: &AxisScale| {
            (
                a.min.to_bits(),
                a.max.to_bits(),
                a.log_base.map(f64::to_bits),
                a.reverse,
            )
        };
        let data_hash = if is_bubble {
            s.xy_size_data_hash()
        } else {
            s.xy_data_hash()
        };
        (
            egui::Id::new(("scatter_batch", si, is_bubble, is_focused)),
            ScatterBatchKey {
                chart_uid: chart.uid.raw(),
                plot_bits: [
                    plot.min.x.to_bits(),
                    plot.min.y.to_bits(),
                    plot.max.x.to_bits(),
                    plot.max.y.to_bits(),
                ],
                axes_bits: [axis(xsc), axis(ysc)],
                smax_bits: if is_bubble { smax.to_bits() } else { 0 },
                color: col,
                focused: is_focused,
                is_bubble,
                marker: marker_style,
                xv_len: s.xv.len(),
                vals_len: s.vals.len(),
                sizes_len: if is_bubble { s.sizes.len() } else { 0 },
                data_hash,
            },
        )
    });
    if let Some((id, key)) = &cache_slot
        && let Some(batch) = cv
            .painter
            .ctx()
            .data(|d| d.get_temp::<std::sync::Arc<ScatterBatch>>(*id))
        && batch.key == *key
    {
        for mesh in &batch.meshes {
            cv.add(egui::Shape::Mesh(mesh.clone()));
        }
        return;
    }

    if batch_bubbles {
        // Dense Bubble chart (> 2000 points): 4x4 px cell dedup keeping largest radius per cell,
        // emitted as 2 clean textured GPU meshes (semi-transparent fill disc + crisp outline ring)
        // instead of tens of thousands of individual Shape::Circle primitives.
        let bgw = ((plot.width().ceil() as usize) / 4).clamp(1, 512);
        let bgh = ((plot.height().ceil() as usize) / 4).clamp(1, 512);
        let mut cell_best: Vec<(f32, f32, f32)> = vec![(0.0, 0.0, 0.0); bgw * bgh];
        let mut occupied: Vec<usize> = Vec::with_capacity(s.vals.len().min(bgw * bgh).min(4096));
        for (i, x, y) in xy_points(s) {
            if !xsc.contains(x) || !ysc.contains(y) { continue; }
            if need_trend {
                raw_xy.push((x, y));
            }
            let px = plot.min.x + plot.width() * xsc.norm(x);
            let py = plot.max.y - plot.height() * ysc.norm(y);
            let sz = s.sizes.get(i).copied().unwrap_or(10.0).max(0.1);
            let rad = (4.5 + 22.0 * (sz / smax).sqrt() as f32).clamp(4.0, 26.0);
            let gx = (((px - plot.min.x) * 0.25).floor() as isize).clamp(0, bgw as isize - 1) as usize;
            let gy = (((py - plot.min.y) * 0.25).floor() as isize).clamp(0, bgh as isize - 1) as usize;
            let cid = gy * bgw + gx;
            if cell_best[cid].2 == 0.0 {
                occupied.push(cid);
                cell_best[cid] = (px, py, rad);
            } else if rad > cell_best[cid].2 {
                cell_best[cid] = (px, py, rad);
            }
            if has_data_labels && i % lbl_stride == 0 {
                let cat_s = s
                    .cats
                    .get(i)
                    .filter(|c| !c.is_empty())
                    .cloned()
                    .unwrap_or_else(|| format_chart_number(x, &x_fmt, sys));
                let val_s = format_chart_number(y, val_fmt, sys);
                let txt = compose_data_label(
                    chart,
                    caps,
                    Some(&ser_name),
                    Some(&cat_s),
                    Some(&val_s),
                    None,
                    " · ",
                );
                if !txt.is_empty() {
                    let (lp, al) = point_label_anchor(Pos2::new(px, py), pos_code, rad + 3.0);
                    deferred_labels.push((lp, al, txt, lbl_text_fg));
                }
            }
        }
        let mut fill_mesh =
            egui::Mesh::with_texture(dense_marker_texture(cv.painter.ctx(), MarkerStyle::Circle));
        let mut ring_mesh = egui::Mesh::with_texture(dense_bubble_ring_texture(cv.painter.ctx()));
        fill_mesh.vertices.reserve(occupied.len() * 4);
        fill_mesh.indices.reserve(occupied.len() * 6);
        ring_mesh.vertices.reserve(occupied.len() * 4);
        ring_mesh.indices.reserve(occupied.len() * 6);
        let fill_col = col.gamma_multiply(130.0 / 255.0);
        let uv_rect = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
        let ring_extra = if is_focused { 1.1 } else { 0.8 };
        for cid in occupied {
            let (px, py, rad) = cell_best[cid];
            let c = Pos2::new(px, py);
            fill_mesh.add_rect_with_uv(
                Rect::from_center_size(c, Vec2::splat(rad * 2.1)),
                uv_rect,
                fill_col,
            );
            ring_mesh.add_rect_with_uv(
                Rect::from_center_size(c, Vec2::splat((rad + ring_extra) * 2.08)),
                uv_rect,
                col,
            );
        }
        let mut built_meshes: Vec<std::sync::Arc<egui::Mesh>> = Vec::with_capacity(2);
        if !fill_mesh.is_empty() {
            built_meshes.push(std::sync::Arc::new(fill_mesh));
        }
        if !ring_mesh.is_empty() {
            built_meshes.push(std::sync::Arc::new(ring_mesh));
        }
        if !built_meshes.is_empty() {
            if let Some((id, key)) = cache_slot {
                let batch = std::sync::Arc::new(ScatterBatch {
                    key,
                    meshes: built_meshes.clone(),
                });
                cv.painter.ctx().data_mut(|d| d.insert_temp(id, batch));
            }
            for mesh in built_meshes {
                cv.add(egui::Shape::Mesh(mesh));
            }
        }
    } else {
        let mut seen_bits = if dedup_grid {
            vec![0u64; (gw * gh).div_ceil(64)]
        } else {
            Vec::new()
        };
        let mut marker_batch = batch_markers.then(|| {
            let mut mesh =
                egui::Mesh::with_texture(dense_marker_texture(cv.painter.ctx(), marker_style));
            // A large source may occupy only a few buckets.
            let capacity = s.vals.len().min(gw * gh).min(4096);
            mesh.vertices.reserve(capacity * 4);
            mesh.indices.reserve(capacity * 6);
            mesh
        });
        for (i, x, y) in xy_points(s) {
            if !xsc.contains(x) || !ysc.contains(y) { continue; }
            if need_trend {
                raw_xy.push((x, y));
            }
            let px = plot.min.x + plot.width() * xsc.norm(x);
            let py = plot.max.y - plot.height() * ysc.norm(y);
            if dedup_grid {
                let gx = (((px - plot.min.x) * 0.5).floor() as isize).clamp(0, gw as isize - 1)
                    as usize;
                let gy = (((py - plot.min.y) * 0.5).floor() as isize).clamp(0, gh as isize - 1)
                    as usize;
                let bit = gy * gw + gx;
                let mask = 1u64 << (bit & 63);
                let word = &mut seen_bits[bit >> 6];
                if (*word & mask) != 0 {
                    continue;
                }
                *word |= mask;
            }
            let r = if is_bubble {
                let sz = s.sizes.get(i).copied().unwrap_or(10.0).max(0.1);
                let rad = (4.5 + 22.0 * (sz / smax).sqrt() as f32).clamp(4.0, 26.0);
                cv.circle_filled(Pos2::new(px, py), rad, col.gamma_multiply(130.0 / 255.0));
                cv.circle_stroke(
                    Pos2::new(px, py),
                    rad,
                    Stroke::new(if is_focused { 1.8_f32 } else { 1.4_f32 }, col),
                );
                rad
            } else {
                let mrad = if is_focused { 4.3 } else { 3.8 };
                if let Some(mesh) = marker_batch.as_mut() {
                    let half_extent = match marker_style {
                        MarkerStyle::Square => mrad * 0.95,
                        MarkerStyle::Diamond => mrad * 1.25 + 0.5,
                        MarkerStyle::Triangle => mrad * 1.3 + 0.5,
                        // epaint places a circle stroke outside its supplied radius.
                        _ => mrad + 1.6,
                    };
                    mesh.add_rect_with_uv(
                        // Pad the quad by 10% to accommodate the filtered alpha edge.
                        Rect::from_center_size(Pos2::new(px, py), Vec2::splat(half_extent * 2.2)),
                        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                        col,
                    );
                } else {
                    cv.marker(Pos2::new(px, py), mrad, marker_style, col, col);
                }
                4.0
            };
            if has_data_labels && i % lbl_stride == 0 {
                let cat_s = s
                    .cats
                    .get(i)
                    .filter(|c| !c.is_empty())
                    .cloned()
                    .unwrap_or_else(|| format_chart_number(x, &x_fmt, sys));
                let val_s = format_chart_number(y, val_fmt, sys);
                let txt = compose_data_label(
                    chart,
                    caps,
                    Some(&ser_name),
                    Some(&cat_s),
                    Some(&val_s),
                    None,
                    " · ",
                );
                if !txt.is_empty() {
                    let offset = if is_bubble { r + 3.0 } else { 6.0 };
                    let (lp, al) = point_label_anchor(Pos2::new(px, py), pos_code, offset);
                    deferred_labels.push((lp, al, txt, lbl_text_fg));
                }
            }
        }
        if let Some(mesh) = marker_batch.filter(|m| !m.is_empty()) {
            let mesh = std::sync::Arc::new(mesh);
            if let Some((id, key)) = cache_slot {
                let batch = std::sync::Arc::new(ScatterBatch {
                    key,
                    meshes: vec![mesh.clone()],
                });
                cv.painter.ctx().data_mut(|d| d.insert_temp(id, batch));
            }
            cv.add(egui::Shape::Mesh(mesh));
        }
    }
    for tl in &s.trendlines {
        if let Some(comp) = compute_trendline(&raw_xy, tl) {
            let base_tcol = tl.color.map(rgb).unwrap_or(base_col);
            let tcol = focus.map_or(base_tcol, |f| f.apply_series_color(si, base_tcol));
            let dec_pts = sheetcore::chart_engine::decimate_xy_for_pixels(
                &comp.points,
                xsc.min,
                xsc.max,
                plot.width(),
            );
            let tpts: Vec<Pos2> = dec_pts
                .iter()
                .map(|&(tx, ty)| {
                    Pos2::new(
                        plot.min.x + plot.width() * xsc.norm(tx),
                        plot.max.y - plot.height() * ysc.norm(ty),
                    )
                })
                .collect();
            cv.dashed_polyline(&tpts, Stroke::new(1.7_f32, tcol), tl.dash);
            if (tl.show_equation || tl.show_r2) && !tpts.is_empty() {
                let mut txt = if tl.show_equation {
                    comp.equation.clone()
                } else {
                    String::new()
                };
                if tl.show_r2
                    && let Some(r2) = comp.r_squared
                {
                    if !txt.is_empty() {
                        txt.push_str("  ");
                    }
                    txt.push_str(&format!("R²={r2:.3}"));
                }
                let last = tpts[tpts.len() - 1];
                cv.text(
                    Pos2::new(
                        last.x.clamp((plot.min.x + 80.0).min(plot.max.x - 4.0), plot.max.x - 4.0),
                        (last.y - 6.0).clamp(plot.min.y + 12.0, plot.max.y - 6.0),
                    ),
                    Align2::RIGHT_BOTTOM,
                    txt,
                    FontId::proportional(10.0),
                    tcol,
                );
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_radar(
    cv: &mut ChartCanvas<'_>,
    inner: Rect,
    plot: Rect,
    chart: &Chart,
    th: &ChartThemeSpec,
    sys: DateSystem,
    content_hash: u64,
    focus: Option<SeriesFocus>,
    plot_only: bool,
    mut layers_out: Option<&mut CachedPlotLayers>,
) {
    let vis: Vec<(usize, &Series)> = chart
        .series
        .iter()
        .enumerate()
        .filter(|(_, s)| !s.hidden)
        .collect();
    let n = vis
        .iter()
        .map(|(_, s)| s.vals.len().max(s.cats.len()))
        .max()
        .unwrap_or(0);
    if n < 3 {
        return;
    }
    let (min_v, max_v) = cached_radar_range(chart, &vis, content_hash);
    let center = plot.center();
    let radius = plot.width().min(plot.height()) * 0.37;
    let trans_focus_only = plot_only && chart.style.transparent_bg && focus.is_some();
    let cats: &[String] = vis.first().map(|(_, s)| s.cats.as_slice()).unwrap_or(&[]);
    let decimated = n > RADAR_MAX_SPOKES;
    let draw_n = if decimated { RADAR_MAX_SPOKES } else { n };
    if !trans_focus_only {
        let bg_start = cv.shapes.len();
        if plot_only && !chart.style.transparent_bg {
            cv.circle_filled(center, radius + 4.5, rgb(th.bg));
        }
        let web = Stroke::new(0.8_f32, rgb(th.grid));
        if min_v < 0. {
            let zero = radius * (-min_v / (max_v - min_v)) as f32;
            let points = (0..=draw_n)
                .map(|k| {
                    let a = -std::f32::consts::FRAC_PI_2 + std::f32::consts::TAU * k as f32 / draw_n as f32;
                    center + egui::vec2(a.cos(), a.sin()) * zero
                })
                .collect();
            cv.add(egui::Shape::line(points, Stroke::new(1.3_f32, rgb(th.axis_line))));
        }
        for ring in 1..=4 {
            let r = radius * ring as f32 / 4.0;
            let mut pts = Vec::with_capacity(draw_n + 1);
            for k in 0..=draw_n {
                let a = -std::f32::consts::FRAC_PI_2
                    + std::f32::consts::TAU * (k % draw_n) as f32 / draw_n as f32;
                pts.push(Pos2::new(center.x + r * a.cos(), center.y + r * a.sin()));
            }
            cv.add(egui::Shape::line(pts, web));
        }
        if decimated {
            const DECIMATED_SPOKES: usize = 24;
            for sp in 0..DECIMATED_SPOKES {
                let orig_k = sp * n / DECIMATED_SPOKES;
                let a = -std::f32::consts::FRAC_PI_2
                    + std::f32::consts::TAU * sp as f32 / DECIMATED_SPOKES as f32;
                let tip = Pos2::new(center.x + radius * a.cos(), center.y + radius * a.sin());
                cv.line_segment([center, tip], web);
                if !plot_only
                    && let Some(lbl) = cats.get(orig_k)
                    && !lbl.is_empty()
                {
                    cv.text(
                        Pos2::new(
                            center.x + (radius + 12.0) * a.cos(),
                            center.y + (radius + 12.0) * a.sin(),
                        ),
                        Align2::CENTER_CENTER,
                        lbl,
                        FontId::proportional(10.0),
                        rgb(th.text_fg),
                    );
                }
            }
        } else {
            for k in 0..n {
                let a = -std::f32::consts::FRAC_PI_2 + std::f32::consts::TAU * k as f32 / n as f32;
                let tip = Pos2::new(center.x + radius * a.cos(), center.y + radius * a.sin());
                cv.line_segment([center, tip], web);
                if !plot_only
                    && let Some(lbl) = cats.get(k)
                    && !lbl.is_empty()
                {
                    cv.text(
                        Pos2::new(
                            center.x + (radius + 12.0) * a.cos(),
                            center.y + (radius + 12.0) * a.sin(),
                        ),
                        Align2::CENTER_CENTER,
                        lbl,
                        FontId::proportional(10.0),
                        rgb(th.text_fg),
                    );
                }
            }
        }
        if let Some(sink) = layers_out.as_deref_mut() {
            sink.bg_shapes.extend(cv.shapes.drain(bg_start..));
        }
    }
    let caps = chart_label_capabilities(chart);
    let has_data_labels = chart_has_visible_data_labels(chart);
    let pos_code = effective_label_position(chart.kind, &chart.label_opts.position);
    let raw_y1_fmt = chart.effective_y_axis().num_fmt;
    let mut deferred_labels: Vec<(Pos2, Align2, String, Color32)> = Vec::new();
    let z_passes: usize = if focus.is_some() { 2 } else { 1 };
    for z_pass in 0..z_passes {
        for &(si, s) in &vis {
            let is_focused = focus.is_some_and(|f| f.is_focused_series(si));
            let is_dimmed = focus.is_some_and(|f| !f.is_focused_series(si));
            if focus.is_some() && ((z_pass == 0 && is_focused) || (z_pass == 1 && !is_focused)) {
                continue;
            }
            if trans_focus_only && is_dimmed {
                continue;
            }
            let layer_start = cv.shapes.len();
            let base_col = series_color_in(chart, th, si);
            let col = focus.map_or(base_col, |f| f.apply_series_color(si, base_col));
            let lbl_text_fg = focus.map_or(rgb(th.text_fg), |f| {
                f.apply_series_color(si, rgb(th.text_fg))
            });
            let ser_name = series_label_name(s, si);
            let val_fmt = chart_value_label_fmt(chart, s, &raw_y1_fmt);
            let outline = sheetcore::chart_engine::RadarOutline::new(
                (0..draw_n).map(|k| {
                    if decimated {
                        radar_peak(s, n, k).map_or(f64::NAN, |(_, v)| v)
                    } else {
                        s.vals.get(k).copied().unwrap_or(f64::NAN)
                    }
                }),
                draw_n,
                chart,
            );
            let pts: Vec<Option<Pos2>> = outline
                .points
                .iter()
                .enumerate()
                .map(|(k, v)| {
                    let r = radius * ((*v.as_ref()? - min_v)/(max_v-min_v)).clamp(0.0, 1.0) as f32;
                    let a = -std::f32::consts::FRAC_PI_2
                        + std::f32::consts::TAU * k as f32 / draw_n as f32;
                    Some(Pos2::new(center.x + r * a.cos(), center.y + r * a.sin()))
                })
                .collect();
            if decimated {
                let lbl_step = (draw_n / 24).max(1);
                for b in 0..draw_n {
                    let a = -std::f32::consts::FRAC_PI_2
                        + std::f32::consts::TAU * b as f32 / draw_n as f32;
                    if has_data_labels
                        && !plot_only
                        && b % lbl_step == 0
                        && let (Some(p), Some((best_k, best_v))) = (pts[b], radar_peak(s, n, b))
                    {
                        let cat_s = s.cats
                            .get(best_k)
                            .filter(|c| !c.is_empty())
                            .cloned()
                            .unwrap_or_else(|| format!("维度 {}", best_k + 1));
                        let val_s = format_chart_number(best_v, val_fmt, sys);
                        let txt = compose_data_label(
                            chart,
                            caps,
                            Some(&ser_name),
                            Some(&cat_s),
                            Some(&val_s),
                            None,
                            " · ",
                        );
                        if !txt.is_empty() {
                            let (lp, al) = if pos_code.is_empty() {
                                (
                                    Pos2::new(p.x + 10.0 * a.cos(), p.y + 10.0 * a.sin()),
                                    Align2::CENTER_CENTER,
                                )
                            } else {
                                point_label_anchor(p, pos_code, 7.0)
                            };
                            deferred_labels.push((lp, al, txt, lbl_text_fg));
                        }
                    }
                }
            } else {
                for k in 0..n {
                    let a = -std::f32::consts::FRAC_PI_2 + std::f32::consts::TAU * k as f32 / n as f32;
                    if has_data_labels
                        && !plot_only
                        && let Some(p) = pts[k]
                        && let Some(v) = s.vals.get(k).copied().filter(|v| v.is_finite())
                    {
                        let cat_s = cats
                            .get(k)
                            .filter(|c| !c.is_empty())
                            .cloned()
                            .unwrap_or_else(|| format!("维度 {}", k + 1));
                        let val_s = format_chart_number(v, val_fmt, sys);
                        let txt = compose_data_label(
                            chart,
                            caps,
                            Some(&ser_name),
                            Some(&cat_s),
                            Some(&val_s),
                            None,
                            " · ",
                        );
                        if !txt.is_empty() {
                            let (lp, al) = if pos_code.is_empty() {
                                (
                                    Pos2::new(p.x + 10.0 * a.cos(), p.y + 10.0 * a.sin()),
                                    Align2::CENTER_CENTER,
                                )
                            } else {
                                point_label_anchor(p, pos_code, 7.0)
                            };
                            deferred_labels.push((lp, al, txt, lbl_text_fg));
                        }
                    }
                }
            }
            let alpha = if chart.radar_style == "filled" { 90 } else { 28 };
            let present: Vec<Pos2> = pts.iter().flatten().copied().collect();
            let mut edges = outline.edges;
            let closed = edges.len() == present.len();
            if closed && present.len() >= 3 {
                let fill = col.gamma_multiply(alpha as f32 / 255.0);
                let mut mesh = egui::Mesh::default();
                let uv = egui::epaint::WHITE_UV;
                mesh.vertices.push(egui::epaint::Vertex { pos: center, uv, color: fill });
                for &p in &present {
                    mesh.vertices.push(egui::epaint::Vertex { pos: p, uv, color: fill });
                }
                for k in 0..present.len() {
                    mesh.indices.extend_from_slice(&[
                        0,
                        (k + 1) as u32,
                        ((k + 1) % present.len() + 1) as u32,
                    ]);
                }
                cv.add(egui::Shape::mesh(mesh));
            }
            if !edges.is_empty() {
                let lw = if is_focused {
                    2.0 + 0.65 * focus.map_or(0.0, |f| f.t)
                } else {
                    2.0
                };
                // Start behind a gap, so that the run across the first spoke stays in one piece.
                let start = (1..edges.len()).find(|&i| edges[i - 1].1 != edges[i].0).unwrap_or(0);
                edges.rotate_left(start);
                for run in edges.chunk_by(|a, b| a.1 == b.0) {
                    let line = std::iter::once(run[0].0).chain(run.iter().map(|e| e.1));
                    cv.add(egui::Shape::line(line.filter_map(|k| pts[k]).collect(), Stroke::new(lw, col)));
                }
            }
            if !decimated && !matches!(chart.radar_style.as_str(), "standard" | "filled") {
                let mrad = if is_focused { 3.3 } else { 2.8 };
                for &p in &present {
                    cv.marker(p, mrad, MarkerStyle::Circle, col, rgb(th.bg));
                }
            }
            if let Some(sink) = layers_out.as_deref_mut() {
                let shapes = cv.shapes.drain(layer_start..).collect();
                sink.series_layers.push(CachedSeriesLayer {
                    target_idx: si,
                    is_pie_slice: false,
                    is_line_pass: true,
                    allow_lw_boost: true,
                    shapes,
                });
            }
        }
    }
    if !deferred_labels.is_empty() {
        let mut placer = LabelPlacer::new(64);
        let bounds = inner.union(plot);
        for (lp, al, txt, fg) in deferred_labels {
            placer.try_place_text(cv, lp, al, txt, FontId::proportional(10.0), fg, bounds, 1.5);
        }
    }
}

fn add_annular_slice(
    mesh: &mut egui::Mesh,
    center: Pos2,
    inner_r: f32,
    outer_r: f32,
    start: f32,
    sweep: f32,
    color: Color32,
) {
    let segments = ((sweep / 0.08).ceil() as usize).max(4);
    let uv = egui::epaint::WHITE_UV;
    if inner_r <= 0.5 {
        let c_idx = mesh.vertices.len() as u32;
        mesh.vertices.push(egui::epaint::Vertex { pos: center, uv, color });
        let first = mesh.vertices.len() as u32;
        for k in 0..=segments {
            let a = start + sweep * k as f32 / segments as f32;
            mesh.vertices.push(egui::epaint::Vertex {
                pos: Pos2::new(center.x + outer_r * a.cos(), center.y + outer_r * a.sin()),
                uv,
                color,
            });
        }
        for k in 0..segments as u32 {
            mesh.indices.extend_from_slice(&[c_idx, first + k, first + k + 1]);
        }
    } else {
        let base = mesh.vertices.len() as u32;
        for k in 0..=segments {
            let a = start + sweep * k as f32 / segments as f32;
            let (ca, sa) = (a.cos(), a.sin());
            mesh.vertices.push(egui::epaint::Vertex {
                pos: Pos2::new(center.x + outer_r * ca, center.y + outer_r * sa),
                uv,
                color,
            });
            mesh.vertices.push(egui::epaint::Vertex {
                pos: Pos2::new(center.x + inner_r * ca, center.y + inner_r * sa),
                uv,
                color,
            });
        }
        for k in 0..segments as u32 {
            let o0 = base + k * 2;
            mesh.indices.extend_from_slice(&[o0, o0 + 2, o0 + 3, o0, o0 + 3, o0 + 1]);
        }
    }
}

// The existing layer cache addresses slices by one usize. Reserve the
// high word for the ring, leaving category-only legend targets unchanged.
fn slice_layer(series: usize, index: usize, rings: usize) -> usize {
    if rings > 1 { ((series + 1) << 32) | index } else { index }
}

struct PieGeometry {
    radius: f32,
    inner: f32,
    exploded: f32,
    start: f32,
    center: Pos2,
    count: usize,
}
impl PieGeometry {
    fn new(chart: &Chart, plot: Rect, count: usize) -> Self {
        let radius = plot.width().min(plot.height()) * if pie_labels_use_callout(chart) { 0.32 } else { 0.42 };
        let inner = if chart.kind == ChartKind::Doughnut {
            radius * (chart.style.hole_size.clamp(15, 86) as f32 / 100.)
        } else { 0. };
        let exploded = if count == 1 { radius * (chart.style.pie_explosion as f32 / 100.) * 0.32 } else { 0. };
        let start = -std::f32::consts::FRAC_PI_2 + (chart.style.first_slice_ang as f32).to_radians();
        Self { radius, inner, exploded, start, center: plot.center(), count }
    }
    fn radial(&self, ring: usize) -> (f32, f32) {
        let step = (self.radius - self.inner) / self.count as f32;
        let inner = self.inner + ring as f32 * step;
        let gap = if ring + 1 == self.count { 0. } else { 1.5_f32.min(step * 0.5) };
        (inner, inner + step - gap)
    }
    fn sector(&self, start: f32, value: f64, total: f64, len: usize) -> Option<(f32, Pos2)> {
        let sweep = (value / total) as f32 * std::f32::consts::TAU;
        if sweep < 0.004 && len > 360 { return None; }
        let mid = start + sweep * 0.5;
        Some((sweep, self.center + Vec2::angled(mid) * self.exploded))
    }
}

fn pie_hit(chart: &Chart, plot: Rect, pointer: Pos2) -> Option<(usize, usize, f64, usize)> {
    let rings: Vec<_> = chart.visible_plot_series().collect();
    let geometry = PieGeometry::new(chart, plot, rings.len());
    for (ri, &(si, series)) in rings.iter().enumerate() {
        let (inner, outer) = geometry.radial(ri);
        let total = series.slice_total();
        if total <= 0. { continue; }
        let mut start = geometry.start;
        for (i, &v) in series.vals.iter().enumerate() {
            if !v.is_finite() || v <= 0. { continue; }
            // The aggregate at the end has no individual source point.
            let Some((sweep, center)) = geometry.sector(start, v, total, series.vals.len()) else { continue; };
            let d = pointer - center;
            if (inner..=outer).contains(&d.length())
                && (d.y.atan2(d.x) - start).rem_euclid(std::f32::consts::TAU) <= sweep {
                return Some((si, i, total, slice_layer(si, i, rings.len())));
            }
            start += sweep;
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn paint_pie(
    cv: &mut ChartCanvas<'_>,
    inner_bounds: Rect,
    plot: Rect,
    chart: &Chart,
    th: &ChartThemeSpec,
    sys: DateSystem,
    focus: Option<SeriesFocus>,
    plot_only: bool,
    mut layers_out: Option<&mut CachedPlotLayers>,
) {
    let rings: Vec<_> = chart.visible_plot_series().collect();
    if rings.is_empty() {
        return;
    }
    let caps = chart_label_capabilities(chart);
    let any_label = chart_has_visible_data_labels(chart);
    let pos_code = effective_label_position(chart.kind, &chart.label_opts.position);
    let show_callout = pie_labels_use_callout(chart);
    let inside_slice = any_label && !show_callout;
    let ring_count = rings.len();
    let geometry = PieGeometry::new(chart, plot, ring_count);
    let PieGeometry { radius, center, inner, start: base_start, exploded: exp_px, .. } = geometry;
    let collecting_layers = layers_out.is_some();
    let mut mesh = egui::Mesh::default();
    let mut per_slice_meshes: Vec<(usize, egui::Mesh)> = Vec::new();
    let mut slice_mesh_idx: std::collections::HashMap<usize, usize> =
        std::collections::HashMap::new();
    let mut rem_mesh = egui::Mesh::default();
    let mut callout_inputs = Vec::new();
    let mut inside_labels: Vec<(usize, Pos2, String, Color32)> = Vec::new();
    let trans_focus_only = plot_only && chart.style.transparent_bg && focus.is_some();
    if plot_only && !chart.style.transparent_bg {
        let bg_shape = egui::Shape::circle_filled(center, radius + exp_px + 1.5, rgb(th.bg));
        if let Some(sink) = layers_out.as_deref_mut() {
            sink.bg_shapes.push(bg_shape);
        } else {
            cv.add(bg_shape);
        }
    }
    let raw_y_fmt = chart.effective_y_axis().num_fmt;
    let mut dividers: Vec<(Pos2, f32, f32, f32)> = Vec::new();
    let mut outer_total = 0.0_f64;

    for (ri, &(si, s)) in rings.iter().enumerate() {
        let vals = &s.vals;
        let total = s.slice_total();
        if total <= 0.0 {
            continue;
        }
        let is_outer = ri + 1 == ring_count;
        if is_outer {
            outer_total = total;
        }
        let (r_in, r_out) = geometry.radial(ri);
        let ser_name = series_label_name(s, si);
        let val_fmt = chart_value_label_fmt(chart, s, &raw_y_fmt);
        let mut start = base_start;
        let mut rem_sweep = 0.0_f32;
        let mut ring_div_count = 0usize;
        for (i, &v) in vals.iter().enumerate() {
            if !v.is_finite() || v <= 0.0 {
                continue;
            }
            let Some((sweep, scenter)) = geometry.sector(start, v, total, vals.len()) else {
                rem_sweep += (v / total) as f32 * std::f32::consts::TAU;
                continue;
            };
            let layer = slice_layer(si, i, ring_count);
            let mid = start + sweep * 0.5;
            let base_color = s
                .point_colors
                .iter()
                .find(|&&(pi, _)| pi == i)
                .map(|&(_, c)| rgb(effective_custom_rgb(c, th)))
                .unwrap_or_else(|| rgb(th.palette[i % th.palette.len()]));
            let is_dimmed = focus.is_some_and(|f| !f.is_focused_slice(layer));
            let color = focus.map_or(base_color, |f| f.apply_slice_color(layer, base_color));
            if !(trans_focus_only && is_dimmed) {
                if collecting_layers {
                    let slot = *slice_mesh_idx.entry(layer).or_insert_with(|| {
                        let idx = per_slice_meshes.len();
                        per_slice_meshes.push((layer, egui::Mesh::default()));
                        idx
                    });
                    add_annular_slice(
                        &mut per_slice_meshes[slot].1,
                        scenter,
                        r_in,
                        r_out,
                        start,
                        sweep,
                        color,
                    );
                } else {
                    add_annular_slice(&mut mesh, scenter, r_in, r_out, start, sweep, color);
                }
                dividers.push((scenter, start, r_in, r_out));
                ring_div_count += 1;
            }
            if any_label && sweep >= 0.05_f32 && !(trans_focus_only && is_dimmed) {
                let cat_s = s
                    .cats
                    .get(i)
                    .filter(|c| !c.is_empty())
                    .cloned()
                    .unwrap_or_else(|| format!("项 {}", i + 1));
                let val_s = format_chart_number(v, val_fmt, sys);
                let pct_s = format_percent(v / total);
                let txt = compose_data_label(
                    chart,
                    caps,
                    Some(&ser_name),
                    Some(&cat_s),
                    Some(&val_s),
                    Some(&pct_s),
                    " ",
                );
                if !txt.is_empty() {
                    if show_callout && is_outer && !plot_only {
                        callout_inputs.push((i, mid, txt));
                    } else if inside_slice {
                        let r_lbl = if pos_code == "inEnd" {
                            r_in + (r_out - r_in) * 0.76
                        } else if r_in <= 0.5 {
                            r_out * 0.58
                        } else {
                            (r_in + r_out) * 0.5
                        };
                        let lp = Pos2::new(
                            scenter.x + r_lbl * mid.cos(),
                            scenter.y + r_lbl * mid.sin(),
                        );
                        let fg = contrast_text_color(base_color);
                        let fg = focus.map_or(fg, |f| f.apply_slice_color(layer, fg));
                        inside_labels.push((layer, lp, txt, fg));
                    }
                }
            }
            start += sweep;
        }
        if rem_sweep > 0.001_f32 && !trans_focus_only {
            let rem_col = focus.map_or(rgb(th.muted_fg), |f| {
                rgb(th.muted_fg).gamma_multiply(f.dim_factor())
            });
            if collecting_layers {
                add_annular_slice(&mut rem_mesh, center, r_in, r_out, start, rem_sweep, rem_col);
            } else {
                add_annular_slice(&mut mesh, center, r_in, r_out, start, rem_sweep, rem_col);
            }
        }
        if ring_div_count <= 1 {
            dividers.truncate(dividers.len().saturating_sub(ring_div_count));
        }
    }
    if collecting_layers {
        let has_any = per_slice_meshes.iter().any(|(_, m)| !m.is_empty()) || !rem_mesh.is_empty();
        if !has_any {
            return;
        }
        if let Some(sink) = layers_out.as_deref_mut() {
            for (slice_i, sm) in per_slice_meshes {
                if !sm.is_empty() {
                    sink.series_layers.push(CachedSeriesLayer {
                        target_idx: slice_i,
                        is_pie_slice: true,
                        is_line_pass: false,
                        allow_lw_boost: false,
                        shapes: vec![egui::Shape::mesh(sm)],
                    });
                }
            }
            if !rem_mesh.is_empty() {
                sink.rem_pie_shapes.push(egui::Shape::mesh(rem_mesh));
            }
        }
    } else {
        if mesh.is_empty() {
            return;
        }
        cv.add(egui::Shape::mesh(mesh));
    }
    let fg_start = cv.shapes.len();
    if !dividers.is_empty() {
        let sep = Stroke::new(1.2_f32, rgb(th.bg));
        for (scenter, a, r_in, r_out) in dividers {
            let (ca, sa) = (a.cos(), a.sin());
            cv.line_segment(
                [
                    Pos2::new(scenter.x + r_in * ca, scenter.y + r_in * sa),
                    Pos2::new(scenter.x + r_out * ca, scenter.y + r_out * sa),
                ],
                sep,
            );
        }
    }
    if let Some(sink) = layers_out.as_deref_mut() {
        sink.fg_shapes.extend(cv.shapes.drain(fg_start..));
    }
    let lbl_font = FontId::proportional(10.0_f32);
    if !inside_labels.is_empty() {
        let mut placer = LabelPlacer::new(48);
        let bounds = inner_bounds.union(plot);
        for (slice_i, lp, txt, fg) in inside_labels {
            let before = cv.shapes.len();
            if placer.try_place_text(cv, lp, Align2::CENTER_CENTER, txt, lbl_font.clone(), fg, bounds, 1.5)
                && let Some(sink) = layers_out.as_deref_mut()
            {
                for shape in cv.shapes.drain(before..) {
                    sink.placed_labels.push((slice_i, true, shape));
                }
            }
        }
    }
    if !plot_only && !callout_inputs.is_empty() && plot.width() >= 84.0_f32 {
        let callouts = layout_pie_callouts(
            &callout_inputs,
            center.x,
            center.y,
            radius + exp_px,
            plot.min.y + 8.0_f32,
            plot.max.y - 8.0_f32,
            13.0_f32,
        );
        let line_s = Stroke::new(0.9_f32, rgb(th.axis_line));
        let bounds = inner_bounds.union(plot);
        for c in callouts {
            let label_x = if chart.label_opts.leader_lines {
                c.label_x.clamp(bounds.min.x + 28.0, bounds.max.x - 28.0)
            } else {
                let near = if c.on_right {
                    (center.x + radius + exp_px + 6.0).min(bounds.max.x - 28.0)
                } else {
                    (center.x - radius - exp_px - 6.0).max(bounds.min.x + 28.0)
                };
                near
            };
            if chart.label_opts.leader_lines {
                cv.line_segment([Pos2::new(c.anchor_x, c.anchor_y), Pos2::new(c.elbow_x, c.elbow_y)], line_s);
                cv.line_segment([Pos2::new(c.elbow_x, c.elbow_y), Pos2::new(label_x, c.label_y)], line_s);
            }
            let (tx, align, max_w) = if c.on_right {
                let x = label_x + 3.0_f32;
                (x, Align2::LEFT_CENTER, (bounds.max.x - x - 2.0).max(24.0))
            } else {
                let x = label_x - 3.0_f32;
                (x, Align2::RIGHT_CENTER, (x - bounds.min.x - 2.0).max(24.0))
            };
            let (trunc, _) = truncate_to_width(Some(cv.painter), &c.text, &lbl_font, max_w);
            cv.text(Pos2::new(tx, c.label_y), align, trunc, lbl_font.clone(), rgb(th.text_fg));
        }
    }
    if chart.kind == ChartKind::Doughnut && chart.analytics.show_center_kpi && inner >= 24.0_f32 && outer_total > 0.0 {
        let kpi_start = cv.shapes.len();
        let val_s = format_chart_number(outer_total, &raw_y_fmt, sys);
        let sub = if chart.analytics.center_kpi_title.is_empty() {
            "总计"
        } else {
            chart.analytics.center_kpi_title.as_str()
        };
        let kpi_font = chart_kpi_value_font(
            Some(cv.painter.ctx()),
            (inner * 0.34_f32).round().clamp(11.0_f32, 18.0_f32),
        );
        let max_kpi_w = (inner * 1.72_f32).max(24.0_f32);
        let (val_trunc, _) = truncate_to_width(Some(cv.painter), &val_s, &kpi_font, max_kpi_w);
        cv.text(
            Pos2::new(center.x, center.y - 4.0_f32),
            Align2::CENTER_CENTER,
            val_trunc,
            kpi_font,
            rgb(th.title_fg),
        );
        let sub_font = FontId::proportional(10.0_f32);
        let (sub_trunc, _) = truncate_to_width(Some(cv.painter), sub, &sub_font, max_kpi_w);
        cv.text(
            Pos2::new(center.x, center.y + 11.0_f32),
            Align2::CENTER_CENTER,
            sub_trunc,
            sub_font,
            rgb(th.muted_fg),
        );
        if let Some(sink) = layers_out.as_deref_mut() {
            sink.fg_shapes.extend(cv.shapes.drain(kpi_start..));
        }
    }
}

// =============================================================================
// 实时交互层：零延迟十字准线、高亮光环、富 Tooltip、可点击图例、悬浮快捷操作条
// =============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChartSidePopoverKind {
    Elements,
    Styles,
    Filter,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChartSideControlsState {
    /// 当前打开的悬浮子面板（用于高亮对应右侧竖排按钮）
    pub active_popover: Option<ChartSidePopoverKind>,
    /// 右侧 Chart Studio 侧栏是否已打开（用于高亮设置按钮）
    pub studio_open: bool,
    /// 是否隐藏顶部与右侧悬浮条（存在其它模态框或只读模式时隐藏）
    pub hide_floating_bars: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub enum ChartQuickAction {
    ToggleLabels,
    OpenStudio,
    OpenElements,
    OpenStyles,
    OpenFilter,
    ToggleStudio,
    CopyPicture,
    Duplicate,
    Delete,
}

#[derive(Clone, Debug, Default)]
pub struct ChartInteractionOut {
    pub toggled_legend_series: Option<usize>,
    pub isolated_legend_series: Option<usize>,
    pub quick_action: Option<ChartQuickAction>,
    /// 触发右侧快捷浮钮时的屏幕区域，供弹出面板紧贴浮钮锚定
    pub quick_action_anchor: Option<Rect>,
    /// 本帧右侧竖排快捷条的屏幕总矩形（用于外部点击关闭时排除浮钮条）
    pub side_bar_rect: Option<Rect>,
    pub title_double_clicked: bool,
    pub hovered: bool,
}

/// 在已绘制的图表之上叠加实时交互视觉（十字准线、悬停 Tooltip、图例点击与选中态快捷浮条）
pub fn paint_chart_interactive_overlay(
    painter: &egui::Painter,
    rect: Rect,
    chart: &Chart,
    pointer_pos: Option<Pos2>,
    clicked_pos: Option<Pos2>,
    double_clicked_pos: Option<Pos2>,
    selected: bool,
    sys: DateSystem,
) -> ChartInteractionOut {
    paint_chart_interactive_overlay_for_surface(
        painter,
        rect,
        chart,
        pointer_pos,
        clicked_pos,
        double_clicked_pos,
        selected,
        sys,
        crate::theme::palette().is_dark_canvas(),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn paint_chart_interactive_overlay_for_surface(
    painter: &egui::Painter,
    rect: Rect,
    chart: &Chart,
    pointer_pos: Option<Pos2>,
    clicked_pos: Option<Pos2>,
    double_clicked_pos: Option<Pos2>,
    selected: bool,
    sys: DateSystem,
    dark_canvas: bool,
) -> ChartInteractionOut {
    paint_chart_interactive_overlay_for_surface_cached(
        painter,
        rect,
        chart,
        pointer_pos,
        clicked_pos,
        double_clicked_pos,
        selected,
        sys,
        dark_canvas,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn paint_chart_interactive_overlay_for_surface_cached(
    painter: &egui::Painter,
    rect: Rect,
    chart: &Chart,
    pointer_pos: Option<Pos2>,
    clicked_pos: Option<Pos2>,
    double_clicked_pos: Option<Pos2>,
    selected: bool,
    sys: DateSystem,
    dark_canvas: bool,
    cache_key: Option<(u64, u64, u64, u64)>,
) -> ChartInteractionOut {
    paint_chart_interactive_overlay_for_surface_with_controls(
        painter,
        rect,
        chart,
        pointer_pos,
        clicked_pos,
        double_clicked_pos,
        selected,
        sys,
        dark_canvas,
        cache_key,
        ChartSideControlsState::default(),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn paint_chart_interactive_overlay_for_surface_with_controls(
    painter: &egui::Painter,
    rect: Rect,
    chart: &Chart,
    pointer_pos: Option<Pos2>,
    clicked_pos: Option<Pos2>,
    double_clicked_pos: Option<Pos2>,
    selected: bool,
    sys: DateSystem,
    dark_canvas: bool,
    cache_key: Option<(u64, u64, u64, u64)>,
    side_controls: ChartSideControlsState,
) -> ChartInteractionOut {
    let mut bar_hovered = false;
    let mut bar_action = None;
    let mut action_anchor: Option<Rect> = None;
    let mut side_bar_rect: Option<Rect> = None;
    if selected
        && !side_controls.hide_floating_bars
        && rect.width() >= 60.0
        && rect.height() >= 45.0
        && rect.intersect(painter.clip_rect()).is_positive()
        && !matches!(chart.kind, ChartKind::Unknown)
    {
        // 独立 Area 不继承网格画笔的裁剪。两条工具条都应避开表头、滚动条和侧栏。
        (bar_hovered, bar_action, side_bar_rect) =
            paint_chart_side_buttons(painter, rect, chart, pointer_pos, clicked_pos, side_controls);
        if bar_action.is_some() {
            action_anchor = side_bar_rect;
        }
        if side_controls.active_popover.is_none() {
            let (hovered, action) =
                paint_chart_quick_bar(painter, rect, chart, pointer_pos, clicked_pos, side_bar_rect);
            bar_hovered |= hovered;
            bar_action = bar_action.or(action);
        }
    }
    let suppress_tooltip =
        bar_hovered || bar_action.is_some() || side_controls.active_popover.is_some();
    let mut result = if chart.rotation.rem_euclid(360 * 60_000) == 0 {
        paint_chart_overlay_local(
            painter,
            rect,
            chart,
            pointer_pos,
            clicked_pos,
            double_clicked_pos,
            suppress_tooltip,
            sys,
            dark_canvas,
            cache_key,
        )
    } else {
        let (local, rotation) = chart_local_rect(rect, chart);
        let into_local = |pos: Pos2| rect.center() + rotation.inverse() * (pos - rect.center());
        let scratch = egui::LayerId::new(
            egui::Order::Background,
            egui::Id::new(("rotated_chart_overlay", chart.uid.raw())),
        );
        let temporary = painter.ctx().layer_painter(scratch).with_clip_rect(Rect::EVERYTHING);
        let res = paint_chart_overlay_local(
            &temporary,
            local,
            chart,
            pointer_pos.map(into_local),
            clicked_pos.map(into_local),
            double_clicked_pos.map(into_local),
            suppress_tooltip,
            sys,
            dark_canvas,
            cache_key,
        );
        let overlay = painter
            .ctx()
            .graphics_mut(|graphics| std::mem::take(graphics.entry(scratch)));
        let shapes = overlay.all_entries().map(|item| item.shape.clone()).collect();
        painter.extend(rotate_shapes(painter, shapes, rect.center(), rotation));
        res
    };
    if bar_hovered {
        result.hovered = true;
    }
    if let Some(act) = bar_action {
        result.quick_action = Some(act);
        result.quick_action_anchor = action_anchor;
    }
    result.side_bar_rect = side_bar_rect;
    result
}

/// 选中态悬浮快捷操作条，只放最常用的几项；其余操作在「图表工具」页与右键菜单。
/// 置于图表顶部外沿（不遮挡标题与柱顶），顶部不足时自动翻至底部外沿，
/// 使用独立中间层 `Area` 确保图表外沿按钮可稳定悬停与点击且不穿透底层单元格。
fn paint_chart_quick_bar(
    painter: &egui::Painter,
    rect: Rect,
    chart: &Chart,
    pointer_pos: Option<Pos2>,
    clicked_pos: Option<Pos2>,
    side_bar: Option<Rect>,
) -> (bool, Option<ChartQuickAction>) {
    let tr = crate::i18n::pick;
    let pills_editable: &[(&str, ChartQuickAction)] = &[
        (tr("标签", "Labels"), ChartQuickAction::ToggleLabels),
        (tr("复制为图片", "Copy Picture"), ChartQuickAction::CopyPicture),
        (tr("复制", "Duplicate"), ChartQuickAction::Duplicate),
        (tr("删除", "Delete"), ChartQuickAction::Delete),
    ];
    let pills_chartex: &[(&str, ChartQuickAction)] = &[
        (tr("复制为图片", "Copy Picture"), ChartQuickAction::CopyPicture),
        (tr("复制", "Duplicate"), ChartQuickAction::Duplicate),
        (tr("删除", "Delete"), ChartQuickAction::Delete),
    ];
    let pills = if chart.is_chartex {
        pills_chartex
    } else {
        pills_editable
    };
    let pill_font = crate::ui_kit::medium_in(painter.ctx(), 11.0);
    let pill_h = 22.0f32;
    let pad_x = 3.0f32;
    let pad_y = 3.0f32;
    let gap = 3.0f32;
    let widths: Vec<f32> = pills
        .iter()
        .map(|(lbl, _)| {
            (measure_text_w(Some(painter), lbl, &pill_font) + 12.0)
                .ceil()
                .max(34.0)
        })
        .collect();
    let total_w: f32 =
        widths.iter().sum::<f32>() + pad_x * 2.0 + gap * pills.len().saturating_sub(1) as f32;
    let clip = painter.clip_rect();
    let bounds = clip.shrink(2.0);
    let max_bar_w = total_w.min(rect.width().max(260.0)).min(clip.width() - 8.0);
    let mut positions = Vec::with_capacity(pills.len());
    let mut offset = Vec2::new(pad_x, pad_y);
    let mut used_w = 0.0f32;
    for &w in &widths {
        if offset.x + w + pad_x > max_bar_w && offset.x > pad_x {
            offset.x = pad_x;
            offset.y += pill_h + 2.0;
        }
        positions.push((offset, w));
        used_w = used_w.max(offset.x + w + pad_x);
        offset.x += w + gap;
    }
    let bar_width = used_w.max(60.0);
    let bar_h = offset.y + pill_h + pad_y;
    if bar_width > bounds.width() || bar_h > bounds.height() {
        return (false, None);
    }
    let bar_size = Vec2::new(bar_width, bar_h);
    // 恰好贴边时，分数缩放下减法的舍入可能使 clamp 上限略低于下限。
    let max_pos = (bounds.max - bar_size).max(bounds.min);
    let preferred_top = rect.min.y - bar_h - 4.0;
    let bar_y = if preferred_top >= bounds.top() {
        preferred_top
    } else if rect.bottom() + 4.0 + bar_h <= bounds.bottom() {
        rect.bottom() + 4.0
    } else {
        (rect.top() + 4.0).clamp(bounds.top(), max_pos.y)
    };
    let bar_x = (rect.right() - bar_width).clamp(bounds.left(), max_pos.x);
    let mut bar_pos = Pos2::new(bar_x, bar_y);
    // 大图可能同时挤占上下和左右外沿。优先保留竖条位置，避免弹出菜单时锚点跳动。
    if let Some(strip) = side_bar
        && strip.intersects(Rect::from_min_size(bar_pos, bar_size))
    {
        if strip.left() - 4.0 - bar_width >= bounds.left() {
            bar_pos.x = strip.left() - 4.0 - bar_width;
        } else if strip.right() + 4.0 + bar_width <= bounds.right() {
            bar_pos.x = strip.right() + 4.0;
        } else {
            return (false, None);
        }
    }

    let mut hovered = false;
    let mut action: Option<ChartQuickAction> = None;
    egui::Area::new(egui::Id::new(("chart_quick_bar", chart.uid.raw())))
        .order(egui::Order::Middle)
        .fixed_pos(bar_pos)
        .constrain_to(clip)
        // 不给尺寸时，首帧会按默认的大块区域占位，挡住图表边缘的拖动手柄
        .default_size(bar_size)
        .interactable(true)
        .show(painter.ctx(), |ui| {
            let (bar_r, bg_resp) = ui.allocate_exact_size(bar_size, Sense::hover());
            if bg_resp.hovered() {
                hovered = true;
            }
            let p = ui.painter();
            let pal = crate::theme::palette();
            let qshadow = crate::ui_kit::card_shadow(pal, 10, 3);
            if qshadow != egui::epaint::Shadow::NONE {
                p.add(qshadow.as_shape(bar_r, 6.0));
            }
            let is_hc = pal.theme == crate::theme::AppTheme::HighContrast;
            p.rect_filled(bar_r, 6.0, pal.dialog_bg);
            p.rect_stroke(
                bar_r,
                6.0,
                Stroke::new(if is_hc { 1.5_f32 } else { 1.0_f32 }, pal.card_border),
                egui::StrokeKind::Inside,
            );
            let labels_active = chart_has_visible_data_labels(chart);
            for (&(lbl, act), (off, width)) in pills.iter().zip(positions) {
                let r = Rect::from_min_size(bar_r.min + off, Vec2::new(width, pill_h));
                let resp = ui.interact(r, ui.id().with(("pill", act as usize)), Sense::click());
                let hov = resp.hovered() || pointer_pos.is_some_and(|pt| r.contains(pt));
                let active = act == ChartQuickAction::ToggleLabels && labels_active;
                let is_del = act == ChartQuickAction::Delete;
                let (bg, fg, border_opt) = if hov {
                    if is_del {
                        (Some(pal.err_fg), pal.on_err(), is_hc.then_some(pal.err_fg))
                    } else {
                        (Some(pal.accent), pal.on_accent(), is_hc.then_some(pal.accent))
                    }
                } else if active {
                    (
                        Some(pal.accent_tint),
                        if is_hc { pal.text } else { pal.accent },
                        Some(if is_hc { pal.accent } else { pal.accent_border() }),
                    )
                } else {
                    (None, if is_del { pal.err_fg } else { pal.text }, None)
                };
                if let Some(bg_c) = bg {
                    p.rect_filled(r, 4.0, bg_c);
                }
                if let Some(bd_c) = border_opt {
                    p.rect_stroke(r, 4.0, Stroke::new(1.0_f32, bd_c), egui::StrokeKind::Inside);
                }
                if hov {
                    hovered = true;
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                p.text(
                    r.center(),
                    Align2::CENTER_CENTER,
                    lbl,
                    pill_font.clone(),
                    fg,
                );
                if resp.clicked() || clicked_pos.is_some_and(|pt| r.contains(pt)) {
                    action = Some(act);
                }
            }
        });
    (hovered, action)
}

#[derive(Clone, Copy)]
enum ChartSideIcon {
    Elements,
    Styles,
    Filter,
    Settings,
}

fn paint_chart_side_icon(
    p: &egui::Painter,
    center: Pos2,
    icon: ChartSideIcon,
    fg: Color32,
    accent: Color32,
    filtered: bool,
) {
    let st = Stroke::new(1.35_f32, fg);
    match icon {
        ChartSideIcon::Elements => {
            // 图表元素卡片框 + 三根迷你柱 + 右上小加号
            let box_r = Rect::from_center_size(center, Vec2::new(13.0, 12.0));
            p.rect_stroke(box_r, 2.0, st, egui::StrokeKind::Inside);
            let base_y = box_r.bottom() - 2.2;
            p.line_segment(
                [Pos2::new(box_r.left() + 3.2, base_y), Pos2::new(box_r.left() + 3.2, base_y - 3.6)],
                Stroke::new(1.6_f32, fg),
            );
            p.line_segment(
                [Pos2::new(box_r.center().x, base_y), Pos2::new(box_r.center().x, base_y - 6.2)],
                Stroke::new(1.6_f32, fg),
            );
            p.line_segment(
                [Pos2::new(box_r.right() - 3.2, base_y), Pos2::new(box_r.right() - 3.2, base_y - 4.6)],
                Stroke::new(1.6_f32, fg),
            );
        }
        ChartSideIcon::Styles => {
            // 倾斜画笔：右上笔杆 + 左下笔尖
            p.line_segment(
                [center + Vec2::new(5.2, -5.2), center + Vec2::new(-0.6, 0.6)],
                Stroke::new(2.0_f32, fg),
            );
            p.line_segment(
                [center + Vec2::new(-1.5, -0.3), center + Vec2::new(0.7, 1.9)],
                Stroke::new(1.3_f32, fg),
            );
            let tip = vec![
                center + Vec2::new(-1.4, 0.4),
                center + Vec2::new(0.4, 2.2),
                center + Vec2::new(-1.8, 4.9),
                center + Vec2::new(-5.2, 5.4),
                center + Vec2::new(-4.3, 2.3),
            ];
            p.add(egui::Shape::convex_polygon(tip, fg, Stroke::NONE));
        }
        ChartSideIcon::Filter => {
            // 漏斗筛选图标
            let funnel = vec![
                center + Vec2::new(-5.8, -5.2),
                center + Vec2::new(5.8, -5.2),
                center + Vec2::new(1.5, 0.4),
                center + Vec2::new(1.5, 5.2),
                center + Vec2::new(-1.5, 3.8),
                center + Vec2::new(-1.5, 0.4),
            ];
            if filtered {
                p.add(egui::Shape::closed_line(funnel.clone(), Stroke::new(1.4_f32, fg)));
                // 上半漏斗半透明填充强调已筛选
                let bowl = vec![
                    center + Vec2::new(-4.8, -4.4),
                    center + Vec2::new(4.8, -4.4),
                    center + Vec2::new(1.2, 0.2),
                    center + Vec2::new(-1.2, 0.2),
                ];
                p.add(egui::Shape::convex_polygon(
                    bowl,
                    Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 72),
                    Stroke::NONE,
                ));
            } else {
                p.add(egui::Shape::closed_line(funnel, Stroke::new(1.35_f32, fg)));
            }
        }
        ChartSideIcon::Settings => {
            // 齿轮图标：8 齿 + 中心圆环
            p.circle_stroke(center, 3.6, st);
            p.circle_stroke(center, 1.4, Stroke::new(1.1_f32, fg));
            for k in 0..8 {
                let ang = k as f32 * std::f32::consts::FRAC_PI_4;
                let dir = Vec2::new(ang.cos(), ang.sin());
                p.line_segment(
                    [center + dir * 4.2, center + dir * 6.0],
                    Stroke::new(1.5_f32, fg),
                );
            }
        }
    }
}

/// 图表右上外侧竖排快捷浮钮条（图表元素 / 图表样式 / 图表筛选器 / 图表设置）。
/// 右侧空间不足时翻至图表左侧，两侧都放不下时贴在网格内侧。
fn paint_chart_side_buttons(
    painter: &egui::Painter,
    rect: Rect,
    chart: &Chart,
    pointer_pos: Option<Pos2>,
    clicked_pos: Option<Pos2>,
    state: ChartSideControlsState,
) -> (bool, Option<ChartQuickAction>, Option<Rect>) {
    let tr = crate::i18n::pick;
    let has_filter = chart.has_any_filter();
    let hidden_series_n = chart.series.iter().filter(|s| s.hidden).count();
    let hidden_cats_n = chart.active_hidden_category_count();
    let filter_tip = if has_filter {
        if crate::i18n::is_en() {
            format!(
                "Chart Filters (active: {hidden_series_n} hidden series, {hidden_cats_n} hidden categories)"
            )
        } else {
            format!(
                "图表筛选器（已隐藏 {hidden_series_n} 个系列、{hidden_cats_n} 个类别）"
            )
        }
    } else {
        tr("图表筛选器", "Chart Filters").to_owned()
    };

    let items: Vec<(ChartSideIcon, ChartQuickAction, String, bool)> = if chart.is_chartex {
        vec![(
            ChartSideIcon::Settings,
            ChartQuickAction::ToggleStudio,
            tr("图表设置", "Chart Settings").to_owned(),
            state.studio_open,
        )]
    } else {
        vec![
            (
                ChartSideIcon::Elements,
                ChartQuickAction::OpenElements,
                tr("图表元素", "Chart Elements").to_owned(),
                state.active_popover == Some(ChartSidePopoverKind::Elements),
            ),
            (
                ChartSideIcon::Styles,
                ChartQuickAction::OpenStyles,
                tr("图表样式", "Chart Styles").to_owned(),
                state.active_popover == Some(ChartSidePopoverKind::Styles),
            ),
            (
                ChartSideIcon::Filter,
                ChartQuickAction::OpenFilter,
                filter_tip,
                state.active_popover == Some(ChartSidePopoverKind::Filter),
            ),
            (
                ChartSideIcon::Settings,
                ChartQuickAction::ToggleStudio,
                tr("图表设置", "Chart Settings").to_owned(),
                state.studio_open,
            ),
        ]
    };

    let btn_sz = 28.0f32;
    let gap = 5.0f32;
    let strip_h = btn_sz * items.len() as f32 + gap * items.len().saturating_sub(1) as f32;
    let clip = painter.clip_rect();
    let bounds = clip.shrink(4.0);
    if btn_sz > bounds.width() || strip_h > bounds.height() {
        return (false, None, None);
    }
    let preferred_x = rect.max.x + 6.0;
    let left_x = rect.min.x - 6.0 - btn_sz;
    let strip_x = if preferred_x + btn_sz <= bounds.right() {
        preferred_x
    } else if left_x >= bounds.left() {
        left_x
    } else {
        bounds.right() - btn_sz
    };
    let max_y = (bounds.bottom() - strip_h).max(bounds.top());
    let strip_y = rect.top().clamp(bounds.top(), max_y);
    let strip_size = Vec2::new(btn_sz, strip_h);

    let mut hovered = false;
    let mut action: Option<ChartQuickAction> = None;

    let strip = egui::Area::new(egui::Id::new(("chart_side_buttons", chart.uid.raw())))
        .order(egui::Order::Foreground)
        .fixed_pos(Pos2::new(strip_x, strip_y))
        .constrain_to(clip)
        .default_size(strip_size)
        .interactable(true)
        .show(painter.ctx(), |ui| {
            let (area_r, bg_resp) = ui.allocate_exact_size(strip_size, Sense::hover());
            if bg_resp.hovered() {
                hovered = true;
            }
            let p = ui.painter();
            let pal = crate::theme::palette();
            let is_hc = pal.theme == crate::theme::AppTheme::HighContrast;
            let shadow = crate::ui_kit::card_shadow(pal, 8, 2);

            for (idx, (icon, act, tip, active)) in items.iter().enumerate() {
                let btn_r = Rect::from_min_size(
                    Pos2::new(area_r.min.x, area_r.min.y + idx as f32 * (btn_sz + gap)),
                    Vec2::splat(btn_sz),
                );
                let resp = ui
                    .interact(btn_r, ui.id().with(("side_btn", *act as usize)), Sense::click())
                    .on_hover_text(tip.as_str());
                let hov = resp.hovered() || pointer_pos.is_some_and(|pt| btn_r.contains(pt));
                let is_filter_badge = matches!(icon, ChartSideIcon::Filter) && has_filter;

                if shadow != egui::epaint::Shadow::NONE {
                    p.add(shadow.as_shape(btn_r, 5.0));
                }
                let (bg, border, stroke_w, fg) = if *active {
                    (
                        pal.accent_tint,
                        pal.accent,
                        1.5_f32,
                        if is_hc { pal.text } else { pal.accent },
                    )
                } else if hov {
                    (
                        pal.hover,
                        if is_hc { pal.accent } else { pal.accent_border() },
                        if is_hc { 1.5_f32 } else { 1.1_f32 },
                        if is_hc { pal.text } else { pal.accent },
                    )
                } else if is_filter_badge {
                    (
                        pal.accent_tint,
                        pal.accent_border(),
                        1.1_f32,
                        if is_hc { pal.text } else { pal.accent },
                    )
                } else {
                    (
                        pal.dialog_bg,
                        pal.card_border,
                        if is_hc { 1.5_f32 } else { 1.0_f32 },
                        pal.text,
                    )
                };
                p.rect_filled(btn_r, 5.0, bg);
                p.rect_stroke(
                    btn_r,
                    5.0,
                    Stroke::new(stroke_w, border),
                    egui::StrokeKind::Inside,
                );
                paint_chart_side_icon(p, btn_r.center(), *icon, fg, pal.accent, is_filter_badge);
                if is_filter_badge {
                    p.circle_filled(
                        Pos2::new(btn_r.right() - 5.0, btn_r.top() + 5.0),
                        2.3,
                        pal.accent,
                    );
                }
                crate::ui_kit::a11y_name(&resp, tip, true, Some(*active || is_filter_badge));
                if hov {
                    hovered = true;
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                if resp.clicked() || clicked_pos.is_some_and(|pt| btn_r.contains(pt)) {
                    action = Some(*act);
                }
            }
        });

    (hovered, action, Some(strip.response.rect))
}

fn chart_supports_series_focus(chart: &Chart) -> bool {
    match chart.kind {
        ChartKind::Pie | ChartKind::Doughnut => chart
            .series
            .iter()
            .find(|s| !s.hidden)
            .or_else(|| chart.series.first())
            .is_some_and(|s| s.vals.iter().filter(|v| v.is_finite() && **v > 0.0).count() >= 2),
        ChartKind::Waterfall
        | ChartKind::Funnel
        | ChartKind::Treemap
        | ChartKind::Histogram
        | ChartKind::BoxWhisker
        | ChartKind::Unknown => false,
        _ => chart.series.iter().filter(|s| !s.hidden).count() >= 2,
    }
}

#[derive(Clone, Copy, Debug)]
struct ScatterHit {
    series: usize,
    pos: Pos2,
    x: f64,
    y: f64,
    size: Option<f64>,
}

impl ScatterHitGrid {
    fn build(
        key: ScatterGridKey,
        plot: Rect,
        chart: &Chart,
        vis: &[(usize, &Series)],
        xsc: &AxisScale,
        primary: &AxisScale,
        secondary: &AxisScale,
    ) -> Self {
        let raw_w = plot.width();
        let raw_h = plot.height();
        let w = raw_w.max(1.0);
        let h = raw_h.max(1.0);
        let cell_w = (w / 128.0).max(8.0);
        let cell_h = (h / 128.0).max(8.0);
        let cols = ((w / cell_w).ceil() as usize).clamp(1, 128);
        let rows = ((h / cell_h).ceil() as usize).clamp(1, 128);
        let cell_count = cols * rows;
        let mut counts = vec![0u32; cell_count];
        let mut aabb_min_x = f32::INFINITY;
        let mut aabb_min_y = f32::INFINITY;
        let mut aabb_max_x = f32::NEG_INFINITY;
        let mut aabb_max_y = f32::NEG_INFINITY;

        for &(_, s) in vis {
            if !matches!(s.effective_kind(chart.kind), ChartKind::Scatter | ChartKind::Bubble) {
                continue;
            }
            let ysc = if s.secondary { secondary } else { primary };
            let mut prev_bits: Option<(u32, u32)> = None;
            for (_, x, y) in xy_points(s) {
                if !xsc.contains(x) || !ysc.contains(y) { continue; }
                let lx = raw_w * xsc.norm(x);
                let dy = raw_h * ysc.norm(y);
                let ly = raw_h - dy;
                let bits = (lx.to_bits(), dy.to_bits());
                if prev_bits == Some(bits) {
                    continue;
                }
                prev_bits = Some(bits);
                aabb_min_x = aabb_min_x.min(lx);
                aabb_min_y = aabb_min_y.min(ly);
                aabb_max_x = aabb_max_x.max(lx);
                aabb_max_y = aabb_max_y.max(ly);
                let cx = ((lx / cell_w).floor() as isize).clamp(0, cols as isize - 1) as usize;
                let cy = ((ly / cell_h).floor() as isize).clamp(0, rows as isize - 1) as usize;
                counts[cy * cols + cx] += 1;
            }
        }

        let mut offsets = Vec::with_capacity(cell_count + 1);
        let mut total = 0u32;
        for &c in &counts {
            offsets.push(total);
            total += c;
        }
        offsets.push(total);

        let mut write_pos = offsets[..cell_count].to_vec();
        let mut points = vec![
            GridPt {
                order: 0,
                series: 0,
                point_idx: 0,
                lx: 0.0,
                dy: 0.0,
            };
            total as usize
        ];

        let mut order = 0u32;
        for &(si, s) in vis {
            if !matches!(s.effective_kind(chart.kind), ChartKind::Scatter | ChartKind::Bubble) {
                continue;
            }
            let ysc = if s.secondary { secondary } else { primary };
            let mut prev_bits: Option<(u32, u32)> = None;
            for (i, x, y) in xy_points(s) {
                if !xsc.contains(x) || !ysc.contains(y) { continue; }
                let lx = raw_w * xsc.norm(x);
                let dy = raw_h * ysc.norm(y);
                let ly = raw_h - dy;
                let bits = (lx.to_bits(), dy.to_bits());
                if prev_bits == Some(bits) {
                    continue;
                }
                prev_bits = Some(bits);
                let cx = ((lx / cell_w).floor() as isize).clamp(0, cols as isize - 1) as usize;
                let cy = ((ly / cell_h).floor() as isize).clamp(0, rows as isize - 1) as usize;
                let cid = cy * cols + cx;
                let dst = write_pos[cid] as usize;
                write_pos[cid] += 1;
                points[dst] = GridPt {
                    order,
                    series: si as u16,
                    point_idx: i as u32,
                    lx,
                    dy,
                };
                order = order.saturating_add(1);
            }
        }

        // Collapse non-consecutive exact-coordinate duplicates inside dense cells while
        // preserving the earliest `order` for exact first-tie equivalence.
        if (0..cell_count).any(|c| offsets[c + 1] - offsets[c] > 64) {
            let mut compacted = Vec::with_capacity(points.len());
            let mut new_offsets = Vec::with_capacity(cell_count + 1);
            for c in 0..cell_count {
                new_offsets.push(compacted.len() as u32);
                let s0 = offsets[c] as usize;
                let s1 = offsets[c + 1] as usize;
                if s1 - s0 > 64 {
                    let slice = &mut points[s0..s1];
                    slice.sort_unstable_by_key(|p| (p.lx.to_bits(), p.dy.to_bits(), p.order));
                    let mut last: Option<(u32, u32)> = None;
                    for &pt in slice.iter() {
                        let b = (pt.lx.to_bits(), pt.dy.to_bits());
                        if last != Some(b) {
                            last = Some(b);
                            compacted.push(pt);
                        }
                    }
                } else {
                    compacted.extend_from_slice(&points[s0..s1]);
                }
            }
            new_offsets.push(compacted.len() as u32);
            offsets = new_offsets;
            points = compacted;
        }

        Self {
            key,
            cols,
            rows,
            cell_w,
            cell_h,
            aabb_min_x,
            aabb_min_y,
            aabb_max_x,
            aabb_max_y,
            offsets,
            points,
        }
    }

    fn query(&self, plot: Rect, chart: &Chart, pp: Pos2) -> Option<ScatterHit> {
        const R: f32 = 26.0;
        const R_PAD: f32 = R + 1e-3;
        const R_SQ: f32 = R * R;
        const R_PAD_SQ: f32 = R_PAD * R_PAD;
        if self.points.is_empty() {
            return None;
        }
        let qx = pp.x - plot.min.x;
        let qy = pp.y - plot.min.y;
        if qx < self.aabb_min_x - R_PAD
            || qx > self.aabb_max_x + R_PAD
            || qy < self.aabb_min_y - R_PAD
            || qy > self.aabb_max_y + R_PAD
        {
            return None;
        }
        let cx0 = (((qx - R_PAD) / self.cell_w).floor() as isize).clamp(0, self.cols as isize - 1) as usize;
        let cx1 = (((qx + R_PAD) / self.cell_w).floor() as isize).clamp(0, self.cols as isize - 1) as usize;
        let cy0 = (((qy - R_PAD) / self.cell_h).floor() as isize).clamp(0, self.rows as isize - 1) as usize;
        let cy1 = (((qy + R_PAD) / self.cell_h).floor() as isize).clamp(0, self.rows as isize - 1) as usize;

        let mut cand: Vec<(f32, usize)> = Vec::with_capacity((cx1 - cx0 + 1) * (cy1 - cy0 + 1));
        for cy in cy0..=cy1 {
            let y0 = cy as f32 * self.cell_h;
            let y1 = y0 + self.cell_h;
            let dy = if qy < y0 { y0 - qy } else if qy > y1 { qy - y1 } else { 0.0 };
            let dy2 = dy * dy;
            if dy2 > R_PAD_SQ {
                continue;
            }
            for cx in cx0..=cx1 {
                let cid = cy * self.cols + cx;
                if self.offsets[cid] == self.offsets[cid + 1] {
                    continue;
                }
                let x0 = cx as f32 * self.cell_w;
                let x1 = x0 + self.cell_w;
                let dx = if qx < x0 { x0 - qx } else if qx > x1 { qx - x1 } else { 0.0 };
                let d2 = dx * dx + dy2;
                if d2 <= R_PAD_SQ {
                    cand.push((d2, cid));
                }
            }
        }
        cand.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));

        let mut best_sq = R_SQ;
        let mut best: Option<GridPt> = None;
        for (cell_d2, cid) in cand {
            if cell_d2 > best_sq + 1e-2 {
                break;
            }
            let s0 = self.offsets[cid] as usize;
            let s1 = self.offsets[cid + 1] as usize;
            for &pt in &self.points[s0..s1] {
                let pos = Pos2::new(plot.min.x + pt.lx, plot.max.y - pt.dy);
                let d = pos.distance_sq(pp);
                if d <= best_sq
                    && (best.is_none()
                        || d < best_sq
                        || (d == best_sq && pt.order < best.unwrap().order))
                {
                    best_sq = d;
                    best = Some(pt);
                }
            }
        }
        let pt = best?;
        let si = pt.series as usize;
        let s = chart.series.get(si)?;
        let idx = pt.point_idx as usize;
        let y = *s.vals.get(idx)?;
        let x = s.scatter_x(idx);
        Some(ScatterHit {
            series: si,
            pos: Pos2::new(plot.min.x + pt.lx, plot.max.y - pt.dy),
            x,
            y,
            size: s.sizes.get(idx).copied(),
        })
    }
}

fn get_or_build_scatter_hit_grid(
    plot: Rect,
    chart: &Chart,
    vis: &[(usize, &Series)],
    xsc: &AxisScale,
    primary: &AxisScale,
    secondary: &AxisScale,
    content_hash: u64,
) -> std::sync::Arc<ScatterHitGrid> {
    let key = ScatterGridKey {
        chart_uid: chart.uid.raw(),
        content_hash,
        plot_size_bits: (plot.width().to_bits(), plot.height().to_bits()),
    };
    let hit = SCATTER_GRID_CACHE.with(|cell| {
        let mut list = cell.borrow_mut();
        if let Some(pos) = list.iter().position(|g| g.key == key) {
            if pos + 1 != list.len() {
                let entry = list.remove(pos);
                list.push(entry);
            }
            return Some(list.last().unwrap().clone());
        }
        None
    });
    if let Some(grid) = hit {
        return grid;
    }
    #[cfg(test)]
    bump_counter(|c| c.scatter_grid_builds += 1);
    let grid = std::sync::Arc::new(ScatterHitGrid::build(
        key, plot, chart, vis, xsc, primary, secondary,
    ));
    SCATTER_GRID_CACHE.with(|cell| {
        let mut list = cell.borrow_mut();
        list.push(grid.clone());
        while list.len() > SCATTER_GRID_CACHE_CAP
            || (list.len() > 1
                && list.iter().map(|g| g.points.len()).sum::<usize>() > SCATTER_GRID_MAX_CACHED_PTS)
        {
            list.remove(0);
        }
    });
    grid
}

/// Focus and the tooltip share one exact hit. Check the original data even
/// when two points paint to the same 2 px bucket. Keep the first tie, as before.
#[cfg_attr(not(test), allow(dead_code))]
fn scatter_hit(layout: &ChartLayout, chart: &Chart, pp: Pos2) -> Option<ScatterHit> {
    scatter_hit_hashed(layout, chart, pp, chart.content_hash())
}

fn scatter_hit_hashed(
    layout: &ChartLayout,
    chart: &Chart,
    pp: Pos2,
    content_hash: u64,
) -> Option<ScatterHit> {
    if !chart.series.iter().any(|s| !s.hidden
        && matches!(s.effective_kind(chart.kind), ChartKind::Scatter | ChartKind::Bubble))
    {
        return None;
    }
    let plot = layout.plot;
    let vis: Vec<_> = chart.series.iter().enumerate().filter(|(_, s)| !s.hidden).collect();
    let mixed;
    let (xsc, primary, secondary, _) = if let Some(scales) = layout.scatter.as_ref() {
        scales
    } else {
        // Mixed charts share Y with their columns and lines, but keep numeric X.
        let mut scales = cached_scatter_scales(chart, &vis, content_hash)?;
        if chart.kind == ChartKind::Combo {
            let cs = cached_cartesian_scales(chart, &vis, content_hash);
            scales.1 = cs.0.clone();
            scales.2 = cs.1.clone();
        }
        mixed = scales;
        &mixed
    };
    let total_xy_pts: usize = vis
        .iter()
        .filter(|(_, s)| matches!(s.effective_kind(chart.kind), ChartKind::Scatter | ChartKind::Bubble))
        .map(|(_, s)| s.vals.len())
        .sum();
    if total_xy_pts > SCATTER_GRID_THRESHOLD && chart.series.len() <= u16::MAX as usize {
        let grid = get_or_build_scatter_hit_grid(
            plot,
            chart,
            &vis,
            xsc,
            primary,
            secondary,
            content_hash,
        );
        return grid.query(plot, chart, pp);
    }
    let mut best = None;
    let mut best_sq = 26.0 * 26.0;
    for &(si, s) in &vis {
        if !matches!(s.effective_kind(chart.kind), ChartKind::Scatter | ChartKind::Bubble) {
            continue;
        }
        let ysc = if s.secondary { secondary } else { primary };
        for (i, x, y) in xy_points(s) {
            if !xsc.contains(x) || !ysc.contains(y) { continue; }
            let px = plot.min.x + plot.width() * xsc.norm(x);
            if (px - pp.x).abs() > 26.0 { continue; }
            let pos = Pos2::new(px, plot.max.y - plot.height() * ysc.norm(y));
            let d = pos.distance_sq(pp);
            if d <= best_sq && (best.is_none() || d < best_sq) {
                best_sq = d;
                best = Some(ScatterHit { series: si, pos, x, y, size: s.sizes.get(i).copied() });
            }
        }
    }
    best
}

/// 命中测试绘图区内当前悬停的具体系列（或饼/环扇区），供交互式系列聚焦淡化与富 Tooltip 联动。
fn detect_plot_hover_focus(
    plot: Rect,
    chart: &Chart,
    pp: Pos2,
    scatter: Option<ScatterHit>,
    content_hash: u64,
) -> Option<HoverFocusTarget> {
    if !chart_supports_series_focus(chart) {
        return None;
    }
    if let Some(hit) = scatter {
        return Some(HoverFocusTarget::Series(hit.series));
    }
    let vis: Vec<(usize, &Series)> = chart
        .series
        .iter()
        .enumerate()
        .filter(|(_, s)| !s.hidden)
        .collect();
    if vis.is_empty() {
        return None;
    }

    match chart.kind {
        ChartKind::Pie | ChartKind::Doughnut => {
            pie_hit(chart, plot, pp).map(|(_, _, _, layer)| HoverFocusTarget::PieSlice(layer))
        }
        ChartKind::Radar => {
            let n = vis
                .iter()
                .map(|(_, s)| s.vals.len().max(s.cats.len()))
                .max()
                .unwrap_or(0);
            if n < 3 {
                return None;
            }
            let (min_v, max_v) = cached_radar_range(chart, &vis, content_hash);
            let center = plot.center();
            let radius = plot.width().min(plot.height()) * 0.37;
            let d = pp - center;
            if d.length() > radius + 24.0 {
                return None;
            }
            let mut ang = d.y.atan2(d.x) + std::f32::consts::FRAC_PI_2;
            while ang < 0.0 {
                ang += std::f32::consts::TAU;
            }
            let sector = std::f32::consts::TAU / n.min(RADAR_MAX_SPOKES) as f32;
            let k = ((ang / sector).round() as usize) % n.min(RADAR_MAX_SPOKES);
            let spoke_a = -std::f32::consts::FRAC_PI_2 + sector * k as f32;
            let mut best: Option<(f32, usize)> = None;
            for &(si, s) in &vis {
                let Some((_, v)) = radar_peak(s, n, k) else { continue };
                let frac = ((v-min_v)/(max_v-min_v)).clamp(0.0, 1.0) as f32;
                let pt = Pos2::new(
                    center.x + radius * frac * spoke_a.cos(),
                    center.y + radius * frac * spoke_a.sin(),
                );
                let dist = pt.distance(pp);
                if dist <= 26.0 && best.is_none_or(|b| dist < b.0) {
                    best = Some((dist, si));
                }
            }
            best.map(|(_, si)| HoverFocusTarget::Series(si))
        }
        ChartKind::Scatter
        | ChartKind::Bubble
        | ChartKind::Waterfall
        | ChartKind::Funnel
        | ChartKind::Treemap
        | ChartKind::Histogram
        | ChartKind::BoxWhisker
        | ChartKind::Unknown => None,
        _ => {
            let n = vis
                .iter()
                .map(|(_, s)| s.vals.len().max(s.cats.len()))
                .max()
                .unwrap_or(0);
            if n == 0 {
                return None;
            }
            let stacked = chart.kind.is_stacked();
            let pct_stacked = chart.kind.is_percent_stacked();
            let is_horiz = chart.kind.is_horizontal();
            let idx = if is_horiz {
                let step = plot.height() / n as f32;
                ((pp.y - plot.min.y) / step)
                    .floor()
                    .clamp(0.0, (n - 1) as f32) as usize
            } else {
                let step = plot.width() / n as f32;
                ((pp.x - plot.min.x) / step)
                    .floor()
                    .clamp(0.0, (n - 1) as f32) as usize
            };
            let abs_total: f64 = vis
                .iter()
                .filter(|(_, s)| !s.secondary)
                .filter_map(|(_, s)| s.vals.get(idx).copied().filter(|v| v.is_finite()))
                .map(f64::abs)
                .sum::<f64>()
                .max(1e-12);
            let gap_frac = (chart.style.gap_width as f32 / 100.0).clamp(0.2, 3.0);
            let group_fill = (1.0 / (1.0 + gap_frac * 0.35)).clamp(0.45, 0.86);
            let scales = cached_cartesian_scales(chart, &vis, content_hash);
            let (sc1, sc2) = (&scales.0, &scales.1);
            {
                if stacked {
                    if is_horiz {
                        let row_slot = plot.height() / n as f32;
                        let bh = (row_slot * group_fill).max(2.0);
                        let y = plot.min.y + idx as f32 * row_slot + (row_slot - bh) * 0.5;
                        let mut pos_acc = 0.0f64;
                        let mut neg_acc = 0.0f64;
                        for &(si, s) in vis.iter().filter(|(_, s)| !s.secondary) {
                            let Some(&raw) = s.vals.get(idx) else { continue };
                            if !raw.is_finite() {
                                continue;
                            }
                            let v = if pct_stacked { raw / abs_total } else { raw };
                            let (v0, v1) = if v >= 0.0 {
                                let a = pos_acc;
                                pos_acc += v;
                                (a, pos_acc)
                            } else {
                                let a = neg_acc;
                                neg_acc += v;
                                (neg_acc, a)
                            };
                            let x0 = plot.min.x + plot.width() * sc1.norm(v0);
                            let x1 = plot.min.x + plot.width() * sc1.norm(v1);
                            if pp.x >= x0.min(x1) - 2.0
                                && pp.x <= x0.max(x1) + 2.0
                                && pp.y >= y - 3.0
                                && pp.y <= y + bh + 3.0
                            {
                                return Some(HoverFocusTarget::Series(si));
                            }
                        }
                        None
                    } else if matches!(
                        chart.kind,
                        ChartKind::ColumnStacked | ChartKind::ColumnStacked100
                    ) {
                        let slot = plot.width() / n as f32;
                        let bw = (slot * group_fill).max(2.0);
                        let bx = plot.min.x + idx as f32 * slot + (slot - bw) * 0.5;
                        let mut pos_acc = 0.0f64;
                        let mut neg_acc = 0.0f64;
                        for &(si, s) in vis.iter().filter(|(_, s)| !s.secondary) {
                            let Some(&raw) = s.vals.get(idx) else { continue };
                            if !raw.is_finite() {
                                continue;
                            }
                            let v = if pct_stacked { raw / abs_total } else { raw };
                            let (v0, v1) = if v >= 0.0 {
                                let a = pos_acc;
                                pos_acc += v;
                                (a, pos_acc)
                            } else {
                                let a = neg_acc;
                                neg_acc += v;
                                (neg_acc, a)
                            };
                            let y0 = plot.max.y - plot.height() * sc1.norm(v0);
                            let y1 = plot.max.y - plot.height() * sc1.norm(v1);
                            if pp.y >= y0.min(y1) - 2.0
                                && pp.y <= y0.max(y1) + 2.0
                                && pp.x >= bx - 3.0
                                && pp.x <= bx + bw + 3.0
                            {
                                return Some(HoverFocusTarget::Series(si));
                            }
                        }
                        None
                    } else {
                        let mut acc = 0.0f64;
                        let mut best: Option<(f32, usize)> = None;
                        for &(si, s) in vis.iter().filter(|(_, s)| !s.secondary) {
                            let Some(&raw) = s.vals.get(idx) else { continue };
                            if !raw.is_finite() {
                                continue;
                            }
                            let v = if pct_stacked { raw / abs_total } else { raw };
                            let prev_acc = acc;
                            acc += v;
                            let y0 = plot.max.y - plot.height() * sc1.norm(prev_acc);
                            let y1 = plot.max.y - plot.height() * sc1.norm(acc);
                            if matches!(
                                chart.kind,
                                ChartKind::AreaStacked | ChartKind::AreaStacked100
                            ) && pp.y >= y0.min(y1) - 3.0
                                && pp.y <= y0.max(y1) + 3.0
                            {
                                return Some(HoverFocusTarget::Series(si));
                            }
                            let d = (pp.y - y1).abs();
                            if d <= 26.0 && best.is_none_or(|b| d < b.0) {
                                best = Some((d, si));
                            }
                        }
                        best.map(|(_, si)| HoverFocusTarget::Series(si))
                    }
                } else if is_horiz {
                    let row_slot = plot.height() / n as f32;
                    let s_cnt = vis.len().max(1);
                    let group_h = row_slot * group_fill;
                    let inner_gap = if s_cnt > 1 && group_h > s_cnt as f32 * 4.5 {
                        2.0f32.min(group_h * 0.14 / (s_cnt - 1) as f32)
                    } else if s_cnt > 1 && group_h > s_cnt as f32 * 2.5 {
                        1.5f32.min(group_h * 0.14 / (s_cnt - 1) as f32)
                    } else {
                        0.0
                    };
                    let total_inner_gap = inner_gap * (s_cnt.saturating_sub(1)) as f32;
                    let bh = ((group_h - total_inner_gap) / s_cnt as f32).max(2.0);
                    let zero_x = plot.min.x + plot.width() * sc1.zero_norm();
                    for (vi, &(si, s)) in vis.iter().enumerate() {
                        let Some(&v) = s.vals.get(idx) else { continue };
                        if !v.is_finite() {
                            continue;
                        }
                        let y = plot.min.y
                            + idx as f32 * row_slot
                            + (row_slot - group_h) * 0.5
                            + (bh + inner_gap) * vi as f32;
                        let vx = plot.min.x + plot.width() * sc1.norm(v);
                        let r = Rect::from_min_max(
                            Pos2::new(zero_x.min(vx) - 4.0, y - 2.0),
                            Pos2::new(zero_x.max(vx) + 4.0, y + bh + 2.0),
                        );
                        if r.contains(pp) {
                            return Some(HoverFocusTarget::Series(si));
                        }
                    }
                    None
                } else {
                    // 非堆积垂直柱形 / 折线 / 面积 / 组合图
                    let slot = plot.width() / n as f32;
                    let bar_vis_indices: Vec<usize> = vis
                        .iter()
                        .enumerate()
                        .filter(|(_, (_, s))| {
                            matches!(s.effective_kind(chart.kind), ChartKind::Column)
                        })
                        .map(|(i, _)| i)
                        .collect();
                    let b_cnt = bar_vis_indices.len().max(1);
                    let group_w = slot * group_fill;
                    let inner_gap = if b_cnt > 1 && group_w > b_cnt as f32 * 4.5 {
                        2.0f32.min(group_w * 0.14 / (b_cnt - 1) as f32)
                    } else if b_cnt > 1 && group_w > b_cnt as f32 * 2.5 {
                        1.5f32.min(group_w * 0.14 / (b_cnt - 1) as f32)
                    } else {
                        0.0
                    };
                    let total_gap = inner_gap * (b_cnt.saturating_sub(1)) as f32;
                    let bw = ((group_w - total_gap) / b_cnt as f32).max(1.5);
                    let mut best_line: Option<(f32, usize)> = None;
                    for (vis_i, &(si, s)) in vis.iter().enumerate() {
                        let sk = s.effective_kind(chart.kind);
                        let sc = if s.secondary { sc2 } else { sc1 };
                        if sk == ChartKind::Column {
                            let Some(&v) = s.vals.get(idx) else { continue };
                            if !v.is_finite() {
                                continue;
                            }
                            let b_pos =
                                bar_vis_indices.iter().position(|&k| k == vis_i).unwrap_or(0);
                            let bx = plot.min.x
                                + idx as f32 * slot
                                + (slot - group_w) * 0.5
                                + (bw + inner_gap) * b_pos as f32;
                            let zero_y = plot.max.y - plot.height() * sc.zero_norm();
                            let vy = plot.max.y - plot.height() * sc.norm(v);
                            let bar_hit = Rect::from_min_max(
                                Pos2::new(bx - 2.0, zero_y.min(vy) - 4.0),
                                Pos2::new(bx + bw + 2.0, zero_y.max(vy) + 4.0),
                            );
                            if bar_hit.contains(pp) {
                                return Some(HoverFocusTarget::Series(si));
                            }
                        } else if matches!(sk, ChartKind::Line | ChartKind::Area) {
                            // 在相邻两点间做线性插值，使指针沿折线任意位置悬停均可精确命中
                            let cx = plot.min.x + (idx as f32 + 0.5) * slot;
                            if s.stepped {
                            let point = |i: usize| {
                                let raw = s.vals.get(i).copied()?;
                                let value = if raw.is_finite() { raw }
                                    else if chart.style.blank_policy == BlankPolicy::Zero { 0. }
                                    else { return None; };
                                Some(Pos2::new(plot.min.x + (i as f32 + 0.5) * slot, plot.max.y - plot.height() * sc.norm(value)))
                            };
                            if let Some(p) = point(idx) {
                                let mut distance = p.distance(pp);
                                for adjacent in [idx.checked_sub(1),idx.checked_add(1)].into_iter().flatten() {
                                    if let Some(q) = point(adjacent) { distance = distance.min(step_distance(pp,p,q)); }
                                }
                                if distance <= 24.0 && best_line.is_none_or(|b| distance < b.0) {
                                    best_line = Some((distance, si));
                                }
                            }
                            continue;
                        }
                        let py_opt = s.vals.get(idx).copied().filter(|v| v.is_finite()).map(|v0| {
                                let y0 = plot.max.y - plot.height() * sc.norm(v0);
                                let neighbor = if pp.x >= cx {
                                    idx.checked_add(1).filter(|&ni| ni < n)
                                } else {
                                    idx.checked_sub(1)
                                };
                                if let Some(ni) = neighbor
                                    && let Some(&v1) = s.vals.get(ni)
                                    && v1.is_finite()
                                {
                                    let nx = plot.min.x + (ni as f32 + 0.5) * slot;
                                    let y1 = plot.max.y - plot.height() * sc.norm(v1);
                                    let denom = (nx - cx).abs().max(1e-3);
                                    let frac = ((pp.x - cx).abs() / denom).clamp(0.0, 1.0);
                                    y0 + (y1 - y0) * frac
                                } else {
                                    y0
                                }
                            });
                            if let Some(py) = py_opt {
                                let d = (pp.y - py).abs();
                                if d <= 24.0 && best_line.is_none_or(|b| d < b.0) {
                                    best_line = Some((d, si));
                                }
                            }
                        }
                    }
                    best_line.map(|(_, si)| HoverFocusTarget::Series(si))
                }
            }
        }
    }
}

fn transform_layer_shape(
    shape: &egui::Shape,
    delta: Vec2,
    dim: Option<f32>,
    focus_lw_boost: f32,
) -> egui::Shape {
    // Handle Mesh in a single clone + single vertex pass instead of translating (clone #1 via
    // Arc::make_mut) and then dimming (clone #2 via `(**m).clone()`).
    if let egui::Shape::Mesh(m) = shape {
        if delta == Vec2::ZERO && dim.is_none() {
            return egui::Shape::Mesh(m.clone());
        }
        let mut cloned = (**m).clone();
        match (delta != Vec2::ZERO, dim) {
            (true, Some(factor)) => {
                for v in &mut cloned.vertices {
                    v.pos += delta;
                    v.color = v.color.gamma_multiply(factor);
                }
            }
            (true, None) => {
                for v in &mut cloned.vertices {
                    v.pos += delta;
                }
            }
            (false, Some(factor)) => {
                for v in &mut cloned.vertices {
                    v.color = v.color.gamma_multiply(factor);
                }
            }
            (false, None) => {}
        }
        return egui::Shape::Mesh(std::sync::Arc::new(cloned));
    }
    if let egui::Shape::Vec(vec) = shape {
        return egui::Shape::Vec(
            vec.iter()
                .map(|inner| transform_layer_shape(inner, delta, dim, 0.0))
                .collect(),
        );
    }
    let mut s = shape.clone();
    if delta != Vec2::ZERO {
        s.translate(delta);
    }
    if let Some(factor) = dim {
        match &mut s {
            egui::Shape::Rect(r) => {
                r.fill = r.fill.gamma_multiply(factor);
                r.stroke.color = r.stroke.color.gamma_multiply(factor);
            }
            egui::Shape::Circle(c) => {
                c.fill = c.fill.gamma_multiply(factor);
                c.stroke.color = c.stroke.color.gamma_multiply(factor);
            }
            egui::Shape::LineSegment { stroke, .. } => {
                stroke.color = stroke.color.gamma_multiply(factor);
            }
            egui::Shape::Path(p) => {
                p.fill = p.fill.gamma_multiply(factor);
                if let egui::epaint::ColorMode::Solid(c) = &mut p.stroke.color {
                    *c = c.gamma_multiply(factor);
                }
            }
            egui::Shape::Text(t) => {
                let base = t.override_text_color.unwrap_or(t.fallback_color);
                t.override_text_color = Some(base.gamma_multiply(factor));
            }
            _ => {}
        }
    } else if focus_lw_boost > 0.0
        && let egui::Shape::Path(p) = &mut s
        && p.stroke.width > 0.0
    {
        p.stroke.width += focus_lw_boost;
    }
    s
}

#[allow(clippy::too_many_arguments)]
fn get_or_build_plot_layers(
    painter: &egui::Painter,
    layout: &ChartLayout,
    chart: &Chart,
    th: &ChartThemeSpec,
    sys: DateSystem,
    content_hash: u64,
    dark_canvas: bool,
) -> std::sync::Arc<CachedPlotLayers> {
    let key = PlotLayersKey {
        chart_uid: chart.uid.raw(),
        content_hash,
        size_q: quantize_size(layout.card.size()),
        date_sys: sys,
        app_theme: crate::theme::current_theme() as u8,
        dark_canvas,
        is_en: crate::i18n::is_en(),
        fonts_gen: crate::system_fonts::generation(),
        ppp_q: (painter.ctx().pixels_per_point() * 100.0).round() as u32,
        font_atlas: Some(crate::grid_render_cache::FontAtlasId::current(painter.ctx())),
    };
    let hit = PLOT_LAYERS_CACHE.with(|cell| {
        let mut list = cell.borrow_mut();
        if let Some(pos) = list.iter().position(|e| e.key == key) {
            if pos + 1 != list.len() {
                let entry = list.remove(pos);
                list.push(entry);
            }
            return Some(list.last().unwrap().layers.clone());
        }
        None
    });
    if let Some(layers) = hit {
        return layers;
    }
    #[cfg(test)]
    bump_counter(|c| c.plot_layer_builds += 1);
    let delta = -layout.card.min.to_vec2();
    let local_card = Rect::from_min_size(Pos2::ZERO, layout.card.size());
    let local_layout = layout.clone().translated(delta, local_card);
    let mut layers = CachedPlotLayers {
        bg_shapes: Vec::new(),
        fg_shapes: Vec::new(),
        series_layers: Vec::new(),
        placed_labels: Vec::new(),
        rem_pie_shapes: Vec::new(),
    };
    let mut cv = ChartCanvas {
        painter,
        shapes: Vec::with_capacity(64),
        font_scale: chart.style.effective_font_scale(),
    };
    match chart.kind {
        ChartKind::Pie | ChartKind::Doughnut => {
            paint_pie(
                &mut cv,
                local_layout.inner,
                local_layout.plot,
                chart,
                th,
                sys,
                None,
                true,
                Some(&mut layers),
            );
        }
        ChartKind::Radar => {
            paint_radar(
                &mut cv,
                local_layout.inner,
                local_layout.plot,
                chart,
                th,
                sys,
                content_hash,
                None,
                true,
                Some(&mut layers),
            );
        }
        ChartKind::Scatter | ChartKind::Bubble => {
            paint_scatter_bubble(
                &mut cv,
                &local_layout,
                chart,
                th,
                sys,
                None,
                true,
                Some(&mut layers),
            );
        }
        ChartKind::Waterfall
        | ChartKind::Funnel
        | ChartKind::Treemap
        | ChartKind::Histogram
        | ChartKind::BoxWhisker
        | ChartKind::Unknown => {}
        _ => {
            paint_cartesian(
                &mut cv,
                local_layout.inner,
                local_layout.plot,
                chart,
                th,
                sys,
                content_hash,
                None,
                true,
                Some(&mut layers),
            );
        }
    }
    let arc = std::sync::Arc::new(layers);
    PLOT_LAYERS_CACHE.with(|cell| {
        let mut list = cell.borrow_mut();
        if list.len() >= PLOT_LAYERS_CACHE_CAP {
            list.remove(0);
        }
        list.push(PlotLayersEntry {
            key,
            layers: arc.clone(),
        });
    });
    arc
}

/// 绘制交互式系列聚焦淡化层：柔和淡化非悬停系列、置顶突出聚焦系列，并同步强调对应图例项。
/// 复用按 `(chart_uid, content_hash, size_q)` 缓存的逐系列图元，悬停与淡出动画全程零重算、零 `vec![0.0; n]` 分配。
#[allow(clippy::too_many_arguments)]
fn paint_focused_plot_overlay(
    painter: &egui::Painter,
    layout: &ChartLayout,
    chart: &Chart,
    th: &ChartThemeSpec,
    sys: DateSystem,
    content_hash: u64,
    dark_canvas: bool,
    focus: SeriesFocus,
) {
    // 1. 图例同步聚焦/淡化
    let veil_bg = rgb(th.bg).gamma_multiply(0.58 * focus.t);
    for entry in &layout.legend_items {
        let is_focused = match focus.target {
            HoverFocusTarget::Series(si) => !entry.is_pie_slice && entry.index == si,
            HoverFocusTarget::PieSlice(pi) => entry.is_pie_slice && entry.index == (pi as u32) as usize,
        };
        if is_focused {
            let c = entry.color;
            painter.rect_filled(
                entry.rect.expand(2.5),
                4.0,
                c.gamma_multiply(0.14 * focus.t),
            );
            painter.rect_stroke(
                entry.rect.expand(2.5),
                4.0,
                Stroke::new(1.0_f32, c.gamma_multiply(0.55 * focus.t)),
                egui::StrokeKind::Inside,
            );
        } else if !entry.hidden {
            painter.rect_filled(entry.rect.expand(1.0), 3.0, veil_bg);
        }
    }

    // 2. 绘图区系列淡化与聚焦置顶重绘（仅覆盖绘图区内部，绝不重复绘制外侧坐标刻度与标题）
    let plot = layout.plot;
    if plot.width() < 24.0 || plot.height() < 20.0 {
        return;
    }
    let is_pie = matches!(chart.kind, ChartKind::Pie | ChartKind::Doughnut);
    let is_radar = chart.kind == ChartKind::Radar;
    match chart.kind {
        ChartKind::Waterfall
        | ChartKind::Funnel
        | ChartKind::Treemap
        | ChartKind::Histogram
        | ChartKind::BoxWhisker
        | ChartKind::Unknown => return,
        ChartKind::Pie | ChartKind::Doughnut => {
            if !matches!(focus.target, HoverFocusTarget::PieSlice(_)) {
                return;
            }
        }
        _ => {
            if !matches!(focus.target, HoverFocusTarget::Series(_)) {
                return;
            }
        }
    }

    let layers = get_or_build_plot_layers(painter, layout, chart, th, sys, content_hash, dark_canvas);
    let delta = layout.card.min.to_vec2();
    let dim = focus.dim_factor();
    let trans_focus_only = chart.style.transparent_bg;
    let overlay_key = FocusedOverlayKey {
        delta_bits: [delta.x.to_bits(), delta.y.to_bits()],
        plot_bits: [
            plot.min.x.to_bits(),
            plot.min.y.to_bits(),
            plot.max.x.to_bits(),
            plot.max.y.to_bits(),
        ],
        target: focus.target,
        focus_t_bits: focus.t.to_bits(),
        trans_focus_only,
        bg_rgb: th.bg,
        plot_bg_rgb: th.plot_bg,
    };
    if let Some(cached_shapes) = FOCUSED_OVERLAY_CACHE.with(|cell| {
        cell.borrow().as_ref().and_then(|entry| {
            let alive = entry.layers.upgrade()?;
            (std::sync::Arc::ptr_eq(&alive, &layers) && entry.key == overlay_key)
                .then(|| entry.shapes.clone())
        })
    }) {
        if is_pie || is_radar {
            painter.extend(cached_shapes.iter().cloned());
        } else {
            let plot_clip = plot.expand(1.0).intersect(painter.clip_rect());
            painter.with_clip_rect(plot_clip).extend(cached_shapes.iter().cloned());
        }
        return;
    }
    let lw_boost = if is_radar {
        0.65 * focus.t
    } else {
        0.7 * focus.t
    };

    let mut out_shapes: Vec<egui::Shape> = Vec::with_capacity(
        layers.bg_shapes.len()
            + layers.fg_shapes.len()
            + layers.placed_labels.len()
            + layers.series_layers.iter().map(|l| l.shapes.len()).sum::<usize>(),
    );

    if trans_focus_only {
        if is_pie {
            let show_callout = pie_labels_use_callout(chart);
            let radius = plot.width().min(plot.height()) * if show_callout { 0.32 } else { 0.42 };
            out_shapes.push(egui::Shape::circle_filled(
                plot.center(),
                radius + 4.0,
                rgb(th.bg).gamma_multiply(0.60 * focus.t),
            ));
        } else if is_radar {
            let radius = plot.width().min(plot.height()) * 0.37;
            out_shapes.push(egui::Shape::circle_filled(
                plot.center(),
                radius + 4.5,
                rgb(th.bg).gamma_multiply(0.60 * focus.t),
            ));
        } else {
            out_shapes.push(egui::Shape::rect_filled(
                plot,
                2.0,
                rgb(th.plot_bg).gamma_multiply(0.60 * focus.t),
            ));
        }
    } else {
        for s in &layers.bg_shapes {
            out_shapes.push(transform_layer_shape(s, delta, None, 0.0));
        }
    }

    let is_layer_focused = |layer: &CachedSeriesLayer| -> bool {
        if layer.is_pie_slice {
            focus.is_focused_slice(layer.target_idx)
        } else {
            focus.is_focused_series(layer.target_idx)
        }
    };

    if is_pie {
        for layer in &layers.series_layers {
            let focused = is_layer_focused(layer);
            if trans_focus_only && !focused {
                continue;
            }
            let dim_opt = (!focused).then_some(dim);
            for s in &layer.shapes {
                out_shapes.push(transform_layer_shape(s, delta, dim_opt, 0.0));
            }
        }
        if !trans_focus_only {
            for s in &layers.rem_pie_shapes {
                out_shapes.push(transform_layer_shape(s, delta, Some(dim), 0.0));
            }
        }
        for s in &layers.fg_shapes {
            out_shapes.push(transform_layer_shape(s, delta, None, 0.0));
        }
    } else {
        let use_focus_zorder = !chart.kind.is_stacked();
        let z_passes: usize = if use_focus_zorder { 2 } else { 1 };
        let has_both_passes = layers.series_layers.iter().any(|l| !l.is_line_pass)
            && layers.series_layers.iter().any(|l| l.is_line_pass);
        let passes = if has_both_passes { 2 } else { 1 };
        for pass in 0..passes {
            for z_pass in 0..z_passes {
                for layer in &layers.series_layers {
                    if has_both_passes
                        && ((pass == 0 && layer.is_line_pass) || (pass == 1 && !layer.is_line_pass))
                    {
                        continue;
                    }
                    let focused = is_layer_focused(layer);
                    if use_focus_zorder && ((z_pass == 0 && focused) || (z_pass == 1 && !focused)) {
                        continue;
                    }
                    if trans_focus_only && !focused {
                        continue;
                    }
                    let dim_opt = (!focused).then_some(dim);
                    let boost = if focused && layer.allow_lw_boost { lw_boost } else { 0.0 };
                    for s in &layer.shapes {
                        out_shapes.push(transform_layer_shape(s, delta, dim_opt, boost));
                    }
                }
            }
        }
    }

    for (target_idx, is_slice, shape) in &layers.placed_labels {
        let focused = if *is_slice {
            focus.is_focused_slice(*target_idx)
        } else {
            focus.is_focused_series(*target_idx)
        };
        if trans_focus_only && !focused {
            continue;
        }
        let dim_opt = (!focused).then_some(dim);
        out_shapes.push(transform_layer_shape(shape, delta, dim_opt, 0.0));
    }

    let cached_shapes: std::sync::Arc<[egui::Shape]> = out_shapes.into();
    FOCUSED_OVERLAY_CACHE.with(|cell| {
        *cell.borrow_mut() = Some(FocusedOverlayCacheEntry {
            layers: std::sync::Arc::downgrade(&layers),
            key: overlay_key,
            shapes: cached_shapes.clone(),
        });
    });

    if is_pie || is_radar {
        painter.extend(cached_shapes.iter().cloned());
    } else {
        let plot_clip = plot.expand(1.0).intersect(painter.clip_rect());
        painter
            .with_clip_rect(plot_clip)
            .extend(cached_shapes.iter().cloned());
    }
}

thread_local! {
    static OVERLAY_CONTENT_HASH_CACHE: std::cell::RefCell<
        std::collections::HashMap<u64, ((u64, u64, u64, u64), u64, u64)>,
    > = std::cell::RefCell::new(std::collections::HashMap::new());
    #[cfg(test)]
    static OVERLAY_HASH_STATS: std::cell::Cell<(u64, u64)> = const { std::cell::Cell::new((0, 0)) };
}

#[inline]
fn cheap_chart_meta_fp(chart: &Chart) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    chart.kind.hash(&mut h);
    chart.rotation.hash(&mut h);
    chart.title.len().hash(&mut h);
    chart.title.as_ptr().hash(&mut h);
    chart.legend.hash(&mut h);
    chart.legend_pos.hash(&mut h);
    chart.show_labels.hash(&mut h);
    chart.style.theme.hash(&mut h);
    chart.style.effective_font_scale_pct().hash(&mut h);
    chart.style.pie_explosion.hash(&mut h);
    chart.style.hole_size.hash(&mut h);
    chart.style.first_slice_ang.hash(&mut h);
    chart.series_name_mode.hash(&mut h);
    chart.cat_name_mode.hash(&mut h);
    chart.hidden_categories.len().hash(&mut h);
    chart.hidden_categories_hash().hash(&mut h);
    chart.series.len().hash(&mut h);
    for s in &chart.series {
        s.hidden.hash(&mut h);
        s.vals.len().hash(&mut h);
        s.vals.as_ptr().hash(&mut h);
        s.xv.len().hash(&mut h);
        s.cats.len().hash(&mut h);
        s.sizes.len().hash(&mut h);
        s.trendlines.len().hash(&mut h);
        s.color.hash(&mut h);
    }
    h.finish()
}

pub(crate) fn invalidate_overlay_content_hash(uid: u64) {
    OVERLAY_CONTENT_HASH_CACHE.with(|c| {
        c.borrow_mut().remove(&uid);
    });
}

fn cached_overlay_content_hash(chart: &Chart, cache_key: Option<(u64, u64, u64, u64)>) -> u64 {
    let Some(gen_key) = cache_key else {
        return chart.content_hash();
    };
    let meta_fp = cheap_chart_meta_fp(chart);
    let uid = chart.uid.raw();
    let hit = OVERLAY_CONTENT_HASH_CACHE.with(|c| {
        c.borrow()
            .get(&uid)
            .and_then(|&(k, mfp, hash)| (k == gen_key && mfp == meta_fp).then_some(hash))
    });
    if let Some(hash) = hit {
        #[cfg(test)]
        OVERLAY_HASH_STATS.with(|s| {
            let (h, m) = s.get();
            s.set((h + 1, m));
        });
        return hash;
    }
    let hash = chart.content_hash();
    #[cfg(test)]
    OVERLAY_HASH_STATS.with(|s| {
        let (h, m) = s.get();
        s.set((h, m + 1));
    });
    OVERLAY_CONTENT_HASH_CACHE.with(|c| {
        let mut map = c.borrow_mut();
        if map.len() >= 256 {
            map.clear();
        }
        map.insert(uid, (gen_key, meta_fp, hash));
    });
    hash
}

#[allow(clippy::too_many_arguments)]
fn paint_chart_overlay_local(
    painter: &egui::Painter,
    rect: Rect,
    chart: &Chart,
    pointer_pos: Option<Pos2>,
    clicked_pos: Option<Pos2>,
    double_clicked_pos: Option<Pos2>,
    suppress_tooltip: bool,
    sys: DateSystem,
    dark_canvas: bool,
    cache_key: Option<(u64, u64, u64, u64)>,
) -> ChartInteractionOut {
    let mut out = ChartInteractionOut::default();
    if rect.width() < 60.0 || rect.height() < 45.0 || matches!(chart.kind, ChartKind::Unknown) {
        return out;
    }

    // Idle selected-chart fast path: when there is no pointer/click/double-click over the chart
    // and no active focus fade-out animation, return immediately without hashing or layout lookup!
    let focus_id = egui::Id::new(("chart_series_focus", chart.uid.raw()));
    let mem_id = focus_id.with("target");
    let mut precomputed_fade_t: Option<f32> = None;
    if pointer_pos.is_none() && clicked_pos.is_none() && double_clicked_pos.is_none() {
        let had_target = painter
            .ctx()
            .data(|d| d.get_temp::<Option<HoverFocusTarget>>(mem_id).flatten())
            .is_some();
        if !had_target {
            return out;
        }
        let fade_t = crate::ui_kit::anim_hover(painter.ctx(), focus_id, false);
        if fade_t <= 0.005 {
            painter
                .ctx()
                .data_mut(|d| d.remove_temp::<Option<HoverFocusTarget>>(mem_id));
            FOCUSED_OVERLAY_CACHE.with(|cell| *cell.borrow_mut() = None);
            return out;
        }
        precomputed_fade_t = Some(fade_t);
    }

    let content_hash = cached_overlay_content_hash(chart, cache_key);
    let disp_cow = chart.effective_for_display();
    let chart = disp_cow.as_ref();
    let layout = compute_chart_layout_in_hashed(Some(painter), rect, chart, sys, content_hash, dark_canvas);
    let th = effective_chart_theme_on(chart, dark_canvas);
    let supports_focus = chart_supports_series_focus(chart);

    // 1. 双击标题判定
    if let (Some(dp), Some(tr)) = (double_clicked_pos, layout.title_rect)
        && tr.contains(dp)
    {
        out.title_double_clicked = true;
    }

    // 2. 可点击图例交互（系列图例：单击切换隐藏/显示，双击单独聚焦；悬停触发平滑系列聚焦）
    let mut legend_hover_target: Option<HoverFocusTarget> = None;
    for entry in &layout.legend_items {
        let item_r = entry.rect;
        if let Some(pp) = pointer_pos
            && item_r.contains(pp)
        {
            if !entry.is_pie_slice {
                out.hovered = true;
                if supports_focus && !entry.hidden {
                    legend_hover_target = Some(HoverFocusTarget::Series(entry.index));
                } else {
                    let c = entry.color;
                    painter.rect_filled(
                        item_r.expand(2.0),
                        3.0,
                        Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), 26),
                    );
                }
            } else if supports_focus && matches!(chart.kind, ChartKind::Pie | ChartKind::Doughnut) {
                legend_hover_target = Some(HoverFocusTarget::PieSlice(entry.index));
            } else {
                let c = entry.color;
                painter.rect_filled(
                    item_r.expand(2.0),
                    3.0,
                    Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), 26),
                );
            }
        }
        if !entry.is_pie_slice {
            if let Some(dp) = double_clicked_pos
                && item_r.contains(dp)
            {
                out.isolated_legend_series = Some(entry.index);
            } else if let Some(cp) = clicked_pos
                && item_r.contains(cp)
            {
                out.toggled_legend_series = Some(entry.index);
            }
        }
    }

    // 3. 探测绘图区悬停系列，并在交互模式下平滑淡化非聚焦系列
    let plot_pp = (!suppress_tooltip)
        .then_some(pointer_pos)
        .flatten()
        .filter(|pp| layout.plot.contains(*pp) && out.quick_action.is_none());
    let scatter = plot_pp.and_then(|pp| scatter_hit_hashed(&layout, chart, pp, content_hash));
    let plot_hover_target = plot_pp
        .and_then(|pp| detect_plot_hover_focus(layout.plot, chart, pp, scatter, content_hash));
    let hovered_target = legend_hover_target.or(plot_hover_target);

    if supports_focus {
        let focus_t = precomputed_fade_t.unwrap_or_else(|| {
            crate::ui_kit::anim_hover(painter.ctx(), focus_id, hovered_target.is_some())
        });
        let active_target = if let Some(tgt) = hovered_target {
            painter
                .ctx()
                .data_mut(|d| d.insert_temp(mem_id, Some(tgt)));
            Some(tgt)
        } else if focus_t > 0.005 {
            painter
                .ctx()
                .data(|d| d.get_temp::<Option<HoverFocusTarget>>(mem_id).flatten())
        } else {
            painter
                .ctx()
                .data_mut(|d| d.remove_temp::<Option<HoverFocusTarget>>(mem_id));
            None
        };
        if let Some(target) = active_target
            && focus_t > 0.005
        {
            paint_focused_plot_overlay(
                painter,
                &layout,
                chart,
                &th,
                sys,
                content_hash,
                dark_canvas,
                SeriesFocus { target, t: focus_t },
            );
        }
    }

    // 4. 实时十字准线 + 富 BI Tooltip
    let Some(pp) = plot_pp else {
        return out;
    };
    out.hovered = true;
    let focused_series_hint = match plot_hover_target {
        Some(HoverFocusTarget::Series(si)) => Some(si),
        _ => None,
    };
    paint_hover_tooltip(
        painter,
        rect,
        layout.plot,
        chart,
        pp,
        &th,
        sys,
        content_hash,
        focused_series_hint,
        scatter,
    );
    out
}

#[allow(clippy::too_many_arguments)]
fn paint_hover_tooltip(
    painter: &egui::Painter,
    card: Rect,
    plot: Rect,
    chart: &Chart,
    pp: Pos2,
    th: &ChartThemeSpec,
    sys: DateSystem,
    content_hash: u64,
    focused_series_hint: Option<usize>,
    scatter: Option<ScatterHit>,
) {
    let vis: Vec<(usize, &Series)> = chart
        .series
        .iter()
        .enumerate()
        .filter(|(_, s)| !s.hidden)
        .collect();
    if vis.is_empty() {
        return;
    }
    let fmt = chart.effective_y_axis().num_fmt;
    let mut header = String::new();
    let mut rows: Vec<(Option<Color32>, String, bool)> = Vec::new();

    if let Some(ScatterHit { series: si, pos, x, y, size: sz }) = scatter {
        let c = series_color_in(chart, th, si);
        painter.circle_stroke(pos, 7.0, Stroke::new(2.0_f32, c));
        header = chart.series[si].name.clone();
        let mut line = format!(
            "X={}  Y={}",
            format_chart_number(x, &chart.effective_x_axis().num_fmt, sys),
            format_chart_number(y, if chart.series[si].secondary { &chart.y2_axis.num_fmt } else { &fmt }, sys)
        );
        if chart.series[si].effective_kind(chart.kind) == ChartKind::Bubble
            && let Some(sv) = sz
        {
            line.push_str(&format!("  体量={}", format_chart_number(sv, "", sys)));
        }
        rows.push((Some(c), line, true));
    }
    match chart.kind {
        _ if !rows.is_empty() => {},
        ChartKind::Pie | ChartKind::Doughnut => {
            let Some((si, i, total, _)) = pie_hit(chart, plot, pp) else { return; };
            let s = &chart.series[si];
            let v = s.vals[i];
            header = s.cats.get(i).filter(|c| !c.is_empty()).cloned().unwrap_or_else(|| format!("项 {}", i + 1));
            if vis.len() > 1 { header = format!("{} · {}", series_label_name(s, si), header); }
            rows.push((
                Some(rgb(th.palette[i % th.palette.len()])),
                format!("数值: {}  ({} 占比)", format_chart_number(v, chart_value_label_fmt(chart, s, &fmt), sys), format_percent(v / total)),
                true,
            ));
        }
        ChartKind::Treemap => {
            let tiles = cached_treemap_tiles_local(chart, vis[0].1, plot.size(), content_hash);
            for (i, t) in tiles.iter().enumerate().take(2048) {
                if t.w <= 1.0 || t.h <= 1.0 {
                    continue;
                }
                let r = Rect::from_min_size(
                    Pos2::new(plot.min.x + t.x, plot.min.y + t.y),
                    Vec2::new(t.w, t.h),
                );
                if r.contains(pp) {
                    let tile_col = rgb(th.palette[i % th.palette.len()]);
                    painter.rect_stroke(
                        r,
                        3.0,
                        Stroke::new(2.0_f32, contrast_text_color(tile_col)),
                        egui::StrokeKind::Inside,
                    );
                    header = t.label.clone();
                    rows.push((
                        Some(tile_col),
                        format!("{} ({})", format_chart_number(t.value, &fmt, sys), format_percent(t.share)),
                        true,
                    ));
                    break;
                }
            }
        }
        ChartKind::Funnel => {
            let raw_stages = cached_funnel(chart, vis[0].1, content_hash);
            let stages = sheetcore::chart_engine::cap_funnel_stages_for_height(&raw_stages, plot.height());
            if !stages.is_empty() {
                let row_h = (plot.height() / stages.len() as f32).min(46.0);
                let y0 = plot.min.y + (plot.height() - row_h * stages.len() as f32) * 0.5;
                let idx = ((pp.y - y0) / row_h).floor() as isize;
                if idx >= 0 && (idx as usize) < stages.len() {
                    let st = &stages[idx as usize];
                    header = st.label.clone();
                    rows.push((
                        Some(rgb(th.palette[idx as usize % th.palette.len()])),
                        format!("规模: {}", format_chart_number(st.value, &fmt, sys)),
                        true,
                    ));
                    if let Some(c) = st.step_conv {
                        rows.push((None, format!("较上步转化: {}", format_percent(c)), false));
                    }
                    if let Some(tc) = st.total_conv {
                        rows.push((None, format!("总体转化率: {}", format_percent(tc)), false));
                    }
                }
            }
        }
        ChartKind::Waterfall => {
            let bars = cached_waterfall(chart, vis[0].1, content_hash);
            if !bars.is_empty() {
                let slot = plot.width() / bars.len() as f32;
                let idx = ((pp.x - plot.min.x) / slot).floor().clamp(0.0, (bars.len() - 1) as f32) as usize;
                let b = &bars[idx];
                let cx = plot.min.x + (idx as f32 + 0.5) * slot;
                painter.extend(egui::Shape::dashed_line(
                    &[Pos2::new(cx, plot.min.y), Pos2::new(cx, plot.max.y)],
                    Stroke::new(1.0_f32, rgb(th.axis_line)),
                    4.0,
                    3.0,
                ));
                header = b.label.clone();
                let col = match b.kind {
                    WaterfallBarKind::Increase => th.pos_color,
                    WaterfallBarKind::Decrease => th.neg_color,
                    WaterfallBarKind::Total => th.total_color,
                };
                rows.push((
                    Some(rgb(col)),
                    format!("变动: {:+}", b.delta),
                    true,
                ));
                rows.push((
                    None,
                    format!(
                        "桥接: {} → {}",
                        format_chart_number(b.y_start, &fmt, sys),
                        format_chart_number(b.y_end, &fmt, sys)
                    ),
                    false,
                ));
            }
        }
        ChartKind::Histogram => {
            let bins = cached_histogram(chart, vis[0].1, content_hash);
            if !bins.is_empty() {
                let slot = plot.width() / bins.len() as f32;
                let idx = ((pp.x - plot.min.x) / slot).floor().clamp(0.0, (bins.len() - 1) as f32) as usize;
                let b = &bins[idx];
                header = format!("区间 {}", b.label);
                rows.push((Some(series_color_in(chart, th, 0)), format!("频数: {}", b.count), true));
                rows.push((None, format!("累积占比: {}", format_percent(b.cum_pct)), false));
            }
        }
        ChartKind::BoxWhisker => {
            let boxes = cached_box_whisker(chart, content_hash);
            if !boxes.is_empty() {
                let slot = plot.width() / boxes.len() as f32;
                let idx = ((pp.x - plot.min.x) / slot).floor().clamp(0.0, (boxes.len() - 1) as f32) as usize;
                let b = &boxes[idx];
                header = b.label.clone();
                rows.push((None, format!("上须/Q3: {} / {}", format_chart_number(b.whisker_hi, &fmt, sys), format_chart_number(b.q3, &fmt, sys)), false));
                rows.push((Some(rgb(th.palette[idx % th.palette.len()])), format!("中位/均值: {} / {}", format_chart_number(b.median, &fmt, sys), format_chart_number(b.mean, &fmt, sys)), true));
                rows.push((None, format!("Q1/下须: {} / {}  (离群 {})", format_chart_number(b.q1, &fmt, sys), format_chart_number(b.whisker_lo, &fmt, sys), b.outliers.len()), false));
            }
        }
        ChartKind::Scatter | ChartKind::Bubble => {}
        ChartKind::Radar => {
            let n = vis
                .iter()
                .map(|(_, s)| s.vals.len().max(s.cats.len()))
                .max()
                .unwrap_or(0);
            if n >= 3 {
                let (min_v, max_v) = cached_radar_range(chart, &vis, content_hash);
                let center = plot.center();
                let radius = plot.width().min(plot.height()) * 0.37;
                let d = pp - center;
                if d.length() <= radius + 24.0 {
                    let mut ang = d.y.atan2(d.x) + std::f32::consts::FRAC_PI_2;
                    while ang < 0.0 {
                        ang += std::f32::consts::TAU;
                    }
                    let sector = std::f32::consts::TAU / n.min(RADAR_MAX_SPOKES) as f32;
                    let k = ((ang / sector).round() as usize) % n.min(RADAR_MAX_SPOKES);
                    let spoke_a = -std::f32::consts::FRAC_PI_2 + sector * k as f32;
                    let tip = Pos2::new(
                        center.x + radius * spoke_a.cos(),
                        center.y + radius * spoke_a.sin(),
                    );
                    painter.extend(egui::Shape::dashed_line(
                        &[center, tip],
                        Stroke::new(1.3_f32, rgb(th.axis_line)),
                        4.0,
                        3.0,
                    ));
                    let reference = focused_series_hint.and_then(|i| chart.series.get(i)).unwrap_or(vis[0].1);
                    let source = radar_peak(reference, n, k).map_or(k, |p| p.0);
                    header = reference.cats.get(source).filter(|c| !c.is_empty()).cloned()
                        .unwrap_or_else(|| format!("维度 {}", source + 1));
                    let mut radar_ordered = vis.clone();
                    if let Some(hsi) = focused_series_hint
                        && let Some(pos) = radar_ordered.iter().position(|(si, _)| *si == hsi)
                    {
                        let item = radar_ordered.remove(pos);
                        radar_ordered.insert(0, item);
                    }
                    for (si, s) in radar_ordered.into_iter().take(8) {
                        let Some((peak, v)) = radar_peak(s, n, k) else { continue };
                        let frac = ((v-min_v)/(max_v-min_v)).clamp(0.0, 1.0) as f32;
                        let pt = Pos2::new(
                            center.x + radius * frac * spoke_a.cos(),
                            center.y + radius * frac * spoke_a.sin(),
                        );
                        let c = series_color_in(chart, th, si);
                        let is_cur = focused_series_hint == Some(si);
                        painter.circle_filled(pt, if is_cur { 5.0 } else { 4.2 }, c);
                        painter.circle_stroke(pt, if is_cur { 6.0 } else { 5.2 }, Stroke::new(1.5_f32, rgb(th.bg)));
                        let name = if s.name.is_empty() {
                            format!("系列 {}", si + 1)
                        } else {
                            s.name.clone()
                        };
                        let name = if peak != source {
                            let label = s.cats.get(peak).cloned().unwrap_or_else(|| format!("{}", peak + 1));
                            format!("{name} · {label}")
                        } else { name };
                        rows.push((
                            Some(c),
                            format!(
                                "{}{}: {} ({})",
                                name,
                                if is_cur { " (当前)" } else { "" },
                                format_chart_number(v, &fmt, sys),
                                format_percent(v / max_v.max(min_v.abs()))
                            ),
                            is_cur,
                        ));
                    }
                }
            }
        }
        _ => {
            let n = vis
                .iter()
                .map(|(_, s)| s.vals.len().max(s.cats.len()))
                .max()
                .unwrap_or(0);
            if n == 0 {
                return;
            }
            let stacked = chart.kind.is_stacked();
            let pct_stacked = chart.kind.is_percent_stacked();
            let is_horiz = chart.kind.is_horizontal();
            let idx = if is_horiz {
                let step = plot.height() / n as f32;
                let i = ((pp.y - plot.min.y) / step)
                    .floor()
                    .clamp(0.0, (n - 1) as f32) as usize;
                let cy = plot.min.y + (i as f32 + 0.5) * step;
                painter.extend(egui::Shape::dashed_line(
                    &[Pos2::new(plot.min.x, cy), Pos2::new(plot.max.x, cy)],
                    Stroke::new(1.0_f32, rgb(th.axis_line)),
                    4.0,
                    3.0,
                ));
                i
            } else {
                let step = plot.width() / n as f32;
                let i = ((pp.x - plot.min.x) / step)
                    .floor()
                    .clamp(0.0, (n - 1) as f32) as usize;
                let cx = plot.min.x + (i as f32 + 0.5) * step;
                painter.extend(egui::Shape::dashed_line(
                    &[Pos2::new(cx, plot.min.y), Pos2::new(cx, plot.max.y)],
                    Stroke::new(1.0_f32, rgb(th.axis_line)),
                    4.0,
                    3.0,
                ));
                i
            };

            let slice_sum: f64 = vis
                .iter()
                .filter(|(_, s)| !s.secondary)
                .filter_map(|(_, s)| s.vals.get(idx).copied().filter(|v| v.is_finite()))
                .sum();
            let abs_total: f64 = vis
                .iter()
                .filter(|(_, s)| !s.secondary)
                .filter_map(|(_, s)| s.vals.get(idx).copied().filter(|v| v.is_finite()))
                .map(f64::abs)
                .sum::<f64>()
                .max(1e-12);

            let mut hovered_seg_si: Option<usize> = focused_series_hint;
            let scales = cached_cartesian_scales(chart, &vis, content_hash);
            let (sc1, sc2) = (&scales.0, &scales.1);
            {
                let gap_frac = (chart.style.gap_width as f32 / 100.0).clamp(0.2, 3.0);
                let group_fill = (1.0 / (1.0 + gap_frac * 0.35)).clamp(0.45, 0.86);
                let hi_stroke = Stroke::new(
                    2.0_f32,
                    if th.is_dark {
                        Color32::WHITE
                    } else {
                        Color32::from_rgb(15, 23, 42)
                    },
                );
                if stacked {
                    if is_horiz {
                        let row_slot = plot.height() / n as f32;
                        let bh = (row_slot * group_fill).max(2.0);
                        let y = plot.min.y + idx as f32 * row_slot + (row_slot - bh) * 0.5;
                        let mut pos_acc = 0.0f64;
                        let mut neg_acc = 0.0f64;
                        for &(si, s) in vis.iter().filter(|(_, s)| !s.secondary) {
                            let Some(&raw) = s.vals.get(idx) else { continue };
                            if !raw.is_finite() {
                                continue;
                            }
                            let v = if pct_stacked { raw / abs_total } else { raw };
                            let (v0, v1) = if v >= 0.0 {
                                let a = pos_acc;
                                pos_acc += v;
                                (a, pos_acc)
                            } else {
                                let a = neg_acc;
                                neg_acc += v;
                                (neg_acc, a)
                            };
                            let x0 = plot.min.x + plot.width() * sc1.norm(v0);
                            let x1 = plot.min.x + plot.width() * sc1.norm(v1);
                            let seg_r = Rect::from_min_max(
                                Pos2::new(x0.min(x1), y),
                                Pos2::new(x0.max(x1).max(x0.min(x1) + 1.0), y + bh),
                            );
                            if pp.x >= seg_r.min.x - 2.0 && pp.x <= seg_r.max.x + 2.0 {
                                hovered_seg_si = Some(si);
                                painter.rect_stroke(seg_r, 1.0, hi_stroke, egui::StrokeKind::Inside);
                            }
                        }
                    } else if matches!(
                        chart.kind,
                        ChartKind::ColumnStacked | ChartKind::ColumnStacked100
                    ) {
                        let slot = plot.width() / n as f32;
                        let bw = (slot * group_fill).max(2.0);
                        let bx = plot.min.x + idx as f32 * slot + (slot - bw) * 0.5;
                        let mut pos_acc = 0.0f64;
                        let mut neg_acc = 0.0f64;
                        for &(si, s) in vis.iter().filter(|(_, s)| !s.secondary) {
                            let Some(&raw) = s.vals.get(idx) else { continue };
                            if !raw.is_finite() {
                                continue;
                            }
                            let v = if pct_stacked { raw / abs_total } else { raw };
                            let (v0, v1) = if v >= 0.0 {
                                let a = pos_acc;
                                pos_acc += v;
                                (a, pos_acc)
                            } else {
                                let a = neg_acc;
                                neg_acc += v;
                                (neg_acc, a)
                            };
                            let y0 = plot.max.y - plot.height() * sc1.norm(v0);
                            let y1 = plot.max.y - plot.height() * sc1.norm(v1);
                            let seg_r = Rect::from_min_max(
                                Pos2::new(bx, y0.min(y1)),
                                Pos2::new(bx + bw, y0.max(y1).max(y0.min(y1) + 1.0)),
                            );
                            if pp.y >= seg_r.min.y - 2.0 && pp.y <= seg_r.max.y + 2.0 {
                                hovered_seg_si = Some(si);
                                painter.rect_stroke(seg_r, 1.0, hi_stroke, egui::StrokeKind::Inside);
                            }
                        }
                    } else {
                        // AreaStacked / AreaStacked100 / LineStacked
                        let slot = plot.width() / n as f32;
                        let cx = plot.min.x + (idx as f32 + 0.5) * slot;
                        let mut acc = 0.0f64;
                        let mut best_dist = f32::INFINITY;
                        let mut best_pt: Option<(usize, Pos2, Color32)> = None;
                        for &(si, s) in vis.iter().filter(|(_, s)| !s.secondary) {
                            let Some(&raw) = s.vals.get(idx) else { continue };
                            if !raw.is_finite() {
                                continue;
                            }
                            let v = if pct_stacked { raw / abs_total } else { raw };
                            let prev_acc = acc;
                            acc += v;
                            let y0 = plot.max.y - plot.height() * sc1.norm(prev_acc);
                            let y1 = plot.max.y - plot.height() * sc1.norm(acc);
                            let c = series_color_in(chart, th, si);
                            let pt = Pos2::new(cx, y1);
                            painter.circle_filled(pt, 4.0, c);
                            painter.circle_stroke(pt, 5.0, Stroke::new(1.5_f32, rgb(th.bg)));
                            if matches!(
                                chart.kind,
                                ChartKind::AreaStacked | ChartKind::AreaStacked100
                            ) && pp.y >= y0.min(y1) - 3.0
                                && pp.y <= y0.max(y1) + 3.0
                            {
                                hovered_seg_si = Some(si);
                                best_pt = Some((si, pt, c));
                            } else {
                                let d = (pp.y - y1).abs();
                                if hovered_seg_si.is_none() && d < best_dist {
                                    best_dist = d;
                                    best_pt = Some((si, pt, c));
                                }
                            }
                        }
                        if let Some((si, pt, _)) = best_pt {
                            hovered_seg_si = Some(si);
                            painter.circle_stroke(pt, 6.5, hi_stroke);
                        }
                    }
                } else if !is_horiz {
                    let step = plot.width() / n as f32;
                    let cx = plot.min.x + (idx as f32 + 0.5) * step;
                    for &(si, s) in &vis {
                        if !matches!(
                            s.effective_kind(chart.kind),
                            ChartKind::Scatter | ChartKind::Bubble
                        ) && let Some(&v) = s.vals.get(idx)
                            && v.is_finite()
                        {
                            let sc = if s.secondary { sc2 } else { sc1 };
                            let py = plot.max.y - plot.height() * sc.norm(v);
                            let base_c = series_color_in(chart, th, si);
                            let is_dim = hovered_seg_si.is_some_and(|h| h != si);
                            let c = if is_dim { base_c.gamma_multiply(0.35) } else { base_c };
                            let r_dot = if hovered_seg_si == Some(si) { 5.0 } else { 4.2 };
                            painter.circle_filled(Pos2::new(cx, py), r_dot, c);
                            painter.circle_stroke(
                                Pos2::new(cx, py),
                                r_dot + 1.0,
                                Stroke::new(1.5_f32, rgb(th.bg)),
                            );
                        }
                    }
                } else {
                    // 非堆积横向条形图：高亮各系列条端圆点
                    let row_slot = plot.height() / n as f32;
                    let s_cnt = vis.len().max(1);
                    let group_h = row_slot * group_fill;
                    let bh = (group_h / s_cnt as f32).max(2.0);
                    for (vi, &(si, s)) in vis.iter().enumerate() {
                        if let Some(&v) = s.vals.get(idx)
                            && v.is_finite()
                        {
                            let vx = plot.min.x + plot.width() * sc1.norm(v);
                            let py = plot.min.y
                                + idx as f32 * row_slot
                                + (row_slot - group_h) * 0.5
                                + bh * (vi as f32 + 0.5);
                            let base_c = series_color_in(chart, th, si);
                            let is_dim = hovered_seg_si.is_some_and(|h| h != si);
                            let c = if is_dim { base_c.gamma_multiply(0.35) } else { base_c };
                            let r_dot = if hovered_seg_si == Some(si) { 4.8 } else { 3.8 };
                            painter.circle_filled(Pos2::new(vx, py), r_dot, c);
                            painter.circle_stroke(
                                Pos2::new(vx, py),
                                r_dot + 1.0,
                                Stroke::new(1.5_f32, rgb(th.bg)),
                            );
                        }
                    }
                }
            }

            header = vis[0]
                .1
                .cats
                .get(idx)
                .filter(|c| !c.is_empty())
                .cloned()
                .unwrap_or_else(|| format!("#{}", idx + 1));

            let mut ordered: Vec<(usize, &Series)> = vis
                .iter()
                .copied()
                .filter(|(_, s)| {
                    !matches!(
                        s.effective_kind(chart.kind),
                        ChartKind::Scatter | ChartKind::Bubble
                    )
                })
                .collect();
            if let Some(hsi) = hovered_seg_si
                && let Some(pos) = ordered.iter().position(|(si, _)| *si == hsi)
            {
                let item = ordered.remove(pos);
                ordered.insert(0, item);
            }
            for (si, s) in ordered.into_iter().take(6) {
                let Some(&v) = s.vals.get(idx) else { continue };
                if !v.is_finite() {
                    continue;
                }
                let sfmt = if s.secondary {
                    chart.y2_axis.num_fmt.as_str()
                } else {
                    fmt.as_str()
                };
                let sname = if s.name.is_empty() {
                    "值"
                } else {
                    s.name.as_str()
                };
                let is_cur = hovered_seg_si == Some(si);
                let mut line = if is_cur {
                    format!("{sname} (当前): {}", format_chart_number(v, sfmt, sys))
                } else {
                    format!("{sname}: {}", format_chart_number(v, sfmt, sys))
                };
                if vis.len() > 1 && !s.secondary && abs_total > 1e-12 {
                    let denom = if pct_stacked { abs_total } else { slice_sum };
                    if denom.abs() > 1e-12 && v >= 0.0 {
                        line.push_str(&format!(" ({})", format_percent(v / denom)));
                    }
                }
                if !stacked
                    && idx > 0
                    && let Some(&prev) = s.vals.get(idx - 1)
                    && prev.is_finite()
                    && prev.abs() > 1e-12
                {
                    let pct = (v - prev) / prev.abs() * 100.0;
                    let arrow = if pct >= 0.0 { "▲" } else { "▼" };
                    line.push_str(&format!("  {arrow}{:+.1}%", pct));
                }
                rows.push((Some(series_color_in(chart, th, si)), line, is_cur));
            }
            if stacked && !rows.is_empty() {
                rows.push((
                    None,
                    format!("堆叠总计: {}", format_chart_number(slice_sum, &fmt, sys)),
                    false,
                ));
            }
        }
    }

    if rows.is_empty() {
        return;
    }
    let pal = crate::theme::palette();
    let bg = if pal.theme == crate::theme::AppTheme::HighContrast {
        pal.dialog_bg
    } else if th.is_dark == pal.theme.is_dark() {
        Color32::from_rgba_unmultiplied(pal.dialog_bg.r(), pal.dialog_bg.g(), pal.dialog_bg.b(), 248)
    } else if th.is_dark {
        Color32::from_rgba_unmultiplied(15, 23, 42, 244)
    } else {
        Color32::from_rgba_unmultiplied(255, 255, 255, 248)
    };
    let border = if pal.theme == crate::theme::AppTheme::HighContrast {
        pal.card_border
    } else {
        rgb(th.border)
    };
    let fg = rgb(th.title_fg);
    let row_fg = rgb(th.text_fg);
    let font_h = crate::ui_kit::medium_in(painter.ctx(), 12.0);
    let font_r_em = crate::ui_kit::medium_in(painter.ctx(), 11.0);
    let font_r = FontId::proportional(11.0);
    let max_tip_w = (card.width() - 12.0).clamp(110.0, 260.0);
    let pad_x = 8.0f32;
    let pad_y = 6.0f32;
    let header_g = if header.is_empty() {
        None
    } else {
        Some(painter.layout(header, font_h, fg, (max_tip_w - pad_x * 2.0).max(60.0)))
    };
    let mut content_w = header_g
        .as_ref()
        .map_or(72.0f32, |g| g.size().x + pad_x * 2.0);
    let mut content_h = pad_y * 2.0 + header_g.as_ref().map_or(0.0f32, |g| g.size().y + 5.0);
    let mut g_rows = Vec::with_capacity(rows.len());
    for (dot, txt, emphasized) in rows {
        let lead = if dot.is_some() { 12.0 } else { 0.0 };
        let avail = (max_tip_w - pad_x * 2.0 - lead).max(52.0);
        let r_font = if emphasized { font_r_em.clone() } else { font_r.clone() };
        let r_col = if emphasized { fg } else { row_fg };
        let g = painter.layout(txt, r_font, r_col, avail);
        content_w = content_w.max(g.size().x + pad_x * 2.0 + lead);
        content_h += g.size().y + 3.0;
        g_rows.push((dot, g, r_col));
    }
    let tip_w = content_w.clamp(104.0, max_tip_w);
    let tip_h = content_h.max(28.0);
    let mut tx = pp.x + 14.0;
    if tx + tip_w > card.max.x - 4.0 {
        tx = (pp.x - tip_w - 14.0).max(card.min.x + 4.0);
    }
    tx = tx.clamp(card.min.x + 4.0, (card.max.x - tip_w - 4.0).max(card.min.x + 4.0));
    let ty = (pp.y - tip_h * 0.5).clamp(
        card.min.y + 4.0,
        (card.max.y - tip_h - 4.0).max(card.min.y + 4.0),
    );
    let tip_r = Rect::from_min_size(Pos2::new(tx, ty), Vec2::new(tip_w, tip_h));
    let tshadow = crate::ui_kit::card_shadow(pal, 10, 3);
    if tshadow != egui::epaint::Shadow::NONE {
        painter.add(tshadow.as_shape(tip_r, 6.0));
    }
    painter.rect_filled(tip_r, 6.0, bg);
    painter.rect_stroke(tip_r, 6.0, Stroke::new(1.0_f32, border), egui::StrokeKind::Inside);

    let mut cy = tip_r.min.y + pad_y;
    if let Some(hg) = header_g {
        let hh = hg.size().y;
        painter.galley(Pos2::new(tip_r.min.x + pad_x, cy), hg, fg);
        cy += hh + 5.0;
    }
    for (dot, g, r_col) in g_rows {
        let gh = g.size().y;
        let first_line_h = if g.rows.is_empty() {
            14.0
        } else {
            gh / g.rows.len() as f32
        };
        let mut x = tip_r.min.x + pad_x;
        if let Some(c) = dot {
            painter.circle_filled(Pos2::new(x + 3.5, cy + first_line_h * 0.5), 3.5, c);
            x += 12.0;
        }
        painter.galley(Pos2::new(x, cy), g, r_col);
        cy += gh + 3.0;
    }
}

#[cfg(test)]
#[path = "m5p2c_m_chart.rs"]
mod m5p2c_m;

#[cfg(test)]
mod m4_18;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dense_scatter_batches_markers_and_shares_exact_hover_hit() {
        let _env = crate::test_env::TestEnv::new("dense-scatter-hover");
        let ctx = egui::Context::default();
        let rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 420.0));
        let axis = |max| AxisConfig { min: Some(0.0), max: Some(max), reverse: true, ..Default::default() };
        let colors = [[37, 99, 235], [245, 158, 11]];
        let mut chart = Chart {
            kind: ChartKind::Scatter,
            legend: false,
            x_axis: axis(10.0),
            y2_axis: axis(200.0),
            ..Default::default()
        };
        let out = ctx.run(egui::RawInput { time: Some(0.0), ..Default::default() }, |ctx| {
            let painter = ctx.layer_painter(egui::LayerId::background());
            for n in [DENSE_XY_THRESHOLD - 1, DENSE_XY_THRESHOLD, DENSE_XY_THRESHOLD + 1] {
                chart.series = vec![
                    Series {
                        name: "primary".into(), color: Some(colors[0]),
                        xv: vec![8.0; n], vals: vec![2.0; n],
                        ..Default::default()
                    },
                    Series {
                        name: "secondary".into(), color: Some(colors[1]), secondary: true,
                        xv: (0..n).map(|i| 3.0 + (i % 99) as f64 / 20.0).collect(),
                        vals: (0..n).map(|i| (i * 13 % 197) as f64).collect(),
                        ..Default::default()
                    },
                ];
                // The second point shares a paint bucket with the first but is closer.
                chart.series[1].xv[..2].copy_from_slice(&[2.001, 2.0]);
                chart.series[1].vals[..2].copy_from_slice(&[50.0, 50.0]);
                let shapes = build_chart_shapes(&painter, rect, &chart);
                let circles = shapes.iter().filter(|s| matches!(s, egui::Shape::Circle(_))).count();
                if n <= DENSE_XY_THRESHOLD {
                    assert!(circles >= n);
                } else {
                    assert!(circles < 10);
                    assert!(shapes.iter().any(|s| matches!(s, egui::Shape::Mesh(m) if m.vertices.len() > 1000)));
                }
            }
            let layout = compute_chart_layout_in(Some(&painter), rect, &chart, DateSystem::D1900);
            let plot = layout.plot;
            let pp = plot.min + Vec2::new(0.8 * plot.width(), 0.25 * plot.height());
            let hit = scatter_hit(&layout, &chart, pp).unwrap();
            assert_eq!((hit.series, hit.x, hit.y), (1, 2.0, 50.0));
            assert!(hit.pos.distance(pp) < 0.001);
            let result = paint_chart_interactive_overlay(
                &painter, rect, &chart, Some(pp), None, None, false, DateSystem::D1900,
            );
            assert!(result.hovered);
            chart.series[1].hidden = true;
            assert!(scatter_hit(&layout, &chart, pp).is_none());
            chart.series[1].hidden = false;
            let focused_batch = |chart: &Chart| {
                let mut cv = ChartCanvas { painter: &painter, shapes: Vec::new(), font_scale: chart.style.effective_font_scale() };
                let focus = SeriesFocus { target: HoverFocusTarget::Series(1), t: 1.0 };
                paint_scatter_bubble(
                    &mut cv, &layout, chart, &effective_chart_theme(chart),
                    DateSystem::D1900, Some(focus), true, None,
                );
                cv.shapes.into_iter().find_map(|shape| match shape {
                    egui::Shape::Mesh(m) if m.vertices.len() > 1000 => Some(m),
                    _ => None,
                }).expect("dense overlay should produce a single marker batch")
            };
            let first = focused_batch(&chart);
            assert!(std::sync::Arc::ptr_eq(&first, &focused_batch(&chart)));
            chart.series[1].xv[103] = 0.5;
            let changed = focused_batch(&chart);
            assert!(!std::sync::Arc::ptr_eq(&first, &changed));
            chart.series[1].marker = MarkerStyle::Triangle;
            assert_ne!(changed.texture_id, focused_batch(&chart).texture_id);
        });
        let has_mesh = |focused: bool| out.shapes.iter().any(|s| match &s.shape {
            egui::Shape::Mesh(m) => m.vertices.first().is_some_and(|v| {
                if focused { v.color == rgb(colors[1]) } else { v.color.a() < 255 }
            }),
            _ => false,
        });
        assert!(has_mesh(true) && has_mesh(false), "focused and dimmed overlay batches");
        assert!(out.shapes.iter().any(|s| matches!(&s.shape, egui::Shape::Circle(c) if c.radius == 7.0)));
        assert!(out.shapes.iter().any(|s| matches!(&s.shape, egui::Shape::Text(t) if t.galley.job.text.contains("X="))));
    }

    #[test]
    fn decimation_bounds_hundred_thousand_point_series_while_preserving_extrema() {
        let mut vals = vec![10.0; 100_000];
        vals[12_345] = 999.0;
        vals[87_654] = -50.0;
        let plot = Rect::from_min_size(Pos2::new(0.0, 0.0), Vec2::new(300.0, 200.0));
        let axis = AxisConfig { min: Some(-50.), max: Some(999.), ..Default::default() };
        let sc = compute_axis_scale(-50., 999., &axis, false, 5);
        let mut pts = Vec::new();
        decimate_line_points(&vals, None, BlankPolicy::Gap, vals.len(), 300, plot, &sc, |part| {
            pts.extend_from_slice(part);
        });
        assert!(pts.len() <= 300 * 4);
        assert!(pts.iter().any(|p| (p.y - plot.min.y).abs() < 0.01));
        assert!(pts.iter().any(|p| (p.y - plot.max.y).abs() < 0.01));
    }

    #[test]
    fn combo_scatter_uses_numeric_x_and_its_own_y_axis() {
        let _env = crate::test_env::TestEnv::new("combo-xy-axis");
        let color = [170, 14, 140];
        let chart = Chart {
            kind: ChartKind::Combo,
            legend: false,
            series: vec![
                Series {
                    kind: Some(ChartKind::Scatter), secondary: true, color: Some(color),
                    marker: MarkerStyle::Circle, xv: vec![0., 1., 10.], vals: vec![0., 50., 100.],
                    ..Default::default()
                },
                Series { kind: Some(ChartKind::Column), vals: vec![1., 2., 3.], ..Default::default() },
            ],
            y2_axis: AxisConfig { min: Some(0.), max: Some(200.), ..Default::default() },
            ..Default::default()
        };
        let rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(500., 320.));
        let ctx = egui::Context::default();
        let _ = ctx.run(Default::default(), |ctx| {
            let painter = ctx.layer_painter(egui::LayerId::background());
            let points: Vec<_> = build_chart_shapes(&painter, rect, &chart).into_iter().filter_map(|s| match s {
                egui::Shape::Circle(p) if p.fill == rgb(color) => Some(p.center),
                _ => None,
            }).collect();
            assert_eq!(points.len(), 3);
            let ratio = (points[1].x - points[0].x) / (points[2].x - points[0].x);
            assert!((ratio - 0.1).abs() < 1e-3);
            let plot = compute_chart_layout(rect, &chart).plot;
            assert!((points[2].y - plot.center().y).abs() < 1.);
        });
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct RenderDigest {
        texts: Vec<(String, i32, i32)>,
        lines: usize,
        rects: usize,
    }

    fn render_digest(ctx: &egui::Context, rect: Rect, chart: &Chart) -> RenderDigest {
        let mut out = RenderDigest {
            texts: Vec::new(),
            lines: 0,
            rects: 0,
        };
        let _ = ctx.run(Default::default(), |ctx| {
            let painter = ctx.layer_painter(egui::LayerId::background());
            let shapes = build_chart_shapes(&painter, rect, chart);
            for sh in shapes {
                match sh {
                    egui::Shape::Text(t) => {
                        out.texts.push((
                            t.galley.text().to_string(),
                            t.pos.x.round() as i32,
                            t.pos.y.round() as i32,
                        ));
                    }
                    egui::Shape::LineSegment { .. } | egui::Shape::Path(_) => {
                        out.lines += 1;
                    }
                    egui::Shape::Rect(_) => {
                        out.rects += 1;
                    }
                    _ => {}
                }
            }
        });
        out
    }

    fn sample_label_test_chart(kind: ChartKind) -> Chart {
        Chart {
            kind,
            title: format!("T-{}", kind.label()),
            series: vec![
                Series {
                    name: "Rev".into(),
                    cats: vec!["Q1".into(), "Q2".into(), "Q3".into(), "Q4".into()],
                    vals: vec![120.0, 180.0, 150.0, 210.0],
                    xv: vec![10.0, 25.0, 40.0, 55.0],
                    sizes: vec![12.0, 24.0, 18.0, 32.0],
                    ..Default::default()
                },
                Series {
                    name: "Profit".into(),
                    cats: vec!["Q1".into(), "Q2".into(), "Q3".into(), "Q4".into()],
                    vals: vec![40.0, 65.0, 52.0, 88.0],
                    xv: vec![12.0, 28.0, 44.0, 60.0],
                    sizes: vec![8.0, 16.0, 14.0, 22.0],
                    kind: (kind == ChartKind::Combo).then_some(ChartKind::Line),
                    secondary: kind == ChartKind::Combo,
                    ..Default::default()
                },
            ],
            legend: false,
            legend_pos: "b".into(),
            ..Default::default()
        }
    }

    #[test]
    fn axes_hide_real_labels_and_horizontal_grid_switches_change_rendering() {
        let _env = crate::test_env::TestEnv::new("chart-axis-render");
        let ctx = egui::Context::default();
        let rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(560.0, 340.0));
        for kind in [ChartKind::Column, ChartKind::Bar, ChartKind::Combo, ChartKind::Line] {
            let mut chart = sample_label_test_chart(kind);
            let before = render_digest(&ctx, rect, &chart);
            assert!(before.texts.iter().any(|(text, _, _)| text == "Q1"));
            chart.x_axis.hidden = true;
            let hidden = render_digest(&ctx, rect, &chart);
            assert!(!hidden.texts.iter().any(|(text, _, _)| text == "Q1"), "{kind:?}");
            chart.y_axis.show_major_grid = false;
            let no_grid = render_digest(&ctx, rect, &chart);
            assert!(no_grid.lines < hidden.lines, "{kind:?}");
            chart.y_axis.show_minor_grid = true;
            assert!(render_digest(&ctx, rect, &chart).lines > no_grid.lines, "{kind:?}");
        }
    }

    #[test]
    fn all_22_chart_kinds_every_supported_label_control_changes_rendered_shapes() {
        let _env = crate::test_env::TestEnv::new("chart-labels-all-22-visual");
        let ctx = egui::Context::default();
        let rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(560.0, 340.0));

        for &kind in ChartKind::all_creatable() {
            let mut base = sample_label_test_chart(kind);
            sheetcore::chart_engine::clear_all_data_labels(&mut base);
            let caps = chart_label_capabilities(&base);
            assert!(caps.supports_legend, "{kind:?} should support legend");
            let d_base = render_digest(&ctx, rect, &base);

            // 1) 图例显隐 + 四个方位（t/b/l/r）全部产生真实可见差异
            let mut leg_digests = Vec::new();
            for pos in ["t", "b", "l", "r"] {
                let mut ch = base.clone();
                ch.legend = true;
                ch.legend_pos = pos.into();
                let d = render_digest(&ctx, rect, &ch);
                assert_ne!(d, d_base, "{kind:?} legend pos '{pos}' must change rendered chart");
                leg_digests.push((pos, d));
            }
            for i in 0..leg_digests.len() {
                for j in (i + 1)..leg_digests.len() {
                    assert_ne!(
                        leg_digests[i].1, leg_digests[j].1,
                        "{kind:?} legend pos '{}' vs '{}' must render differently",
                        leg_digests[i].0, leg_digests[j].0
                    );
                }
            }

            // 2) 每个勾选为启用的数据标签选项，单独开启均必须新增可见文本
            if caps.supports_value {
                let mut ch = base.clone();
                ch.show_labels = true;
                let d = render_digest(&ctx, rect, &ch);
                assert!(
                    d.texts.len() > d_base.texts.len(),
                    "{kind:?} show_labels must render visible labels ({} vs {})",
                    d.texts.len(),
                    d_base.texts.len()
                );
            }
            if caps.supports_category {
                let mut ch = base.clone();
                ch.label_opts.show_cat = true;
                let d = render_digest(&ctx, rect, &ch);
                assert!(
                    d.texts.len() > d_base.texts.len(),
                    "{kind:?} show_cat must render visible category labels ({} vs {})",
                    d.texts.len(),
                    d_base.texts.len()
                );
            }
            if caps.supports_series {
                let mut ch = base.clone();
                ch.label_opts.show_ser = true;
                let d = render_digest(&ctx, rect, &ch);
                assert!(
                    d.texts.len() > d_base.texts.len(),
                    "{kind:?} show_ser must render visible series labels ({} vs {})",
                    d.texts.len(),
                    d_base.texts.len()
                );
            }
            if caps.supports_percent {
                let mut ch = base.clone();
                ch.label_opts.show_pct = true;
                let d = render_digest(&ctx, rect, &ch);
                assert!(
                    d.texts.len() > d_base.texts.len(),
                    "{kind:?} show_pct must render visible percent labels ({} vs {})",
                    d.texts.len(),
                    d_base.texts.len()
                );
                assert!(
                    d.texts.iter().any(|(t, _, _)| t.contains('%')),
                    "{kind:?} show_pct must emit '%' text"
                );
            }
            if caps.supports_leader_lines {
                let mut ch = base.clone();
                ch.label_opts.show_pct = true;
                ch.label_opts.position = "outEnd".into();
                ch.label_opts.leader_lines = false;
                let d_off = render_digest(&ctx, rect, &ch);
                ch.label_opts.leader_lines = true;
                let d_on = render_digest(&ctx, rect, &ch);
                assert!(
                    d_on.lines > d_off.lines,
                    "{kind:?} leader_lines=true must draw leader segments ({} vs {})",
                    d_on.lines,
                    d_off.lines
                );
            }

            // 3) 每个可选标签位置均必须产生互不相同的标签坐标/排版
            let mut pos_digests = Vec::new();
            for &pos in caps.allowed_positions {
                let mut ch = base.clone();
                ch.show_labels = true;
                ch.label_opts.position = pos.into();
                let d = render_digest(&ctx, rect, &ch);
                assert!(
                    d.texts.len() > d_base.texts.len(),
                    "{kind:?} pos '{pos}' must still render labels"
                );
                pos_digests.push((pos, d));
            }
            for i in 0..pos_digests.len() {
                for j in (i + 1)..pos_digests.len() {
                    assert_ne!(
                        pos_digests[i].1, pos_digests[j].1,
                        "{kind:?} label position '{}' vs '{}' must visibly move labels",
                        pos_digests[i].0, pos_digests[j].0
                    );
                }
            }
        }
    }

    #[test]
    fn dense_narrow_charts_pie_cat_toggle_and_stacked100_labels_render_correctly() {
        let _env = crate::test_env::TestEnv::new("chart-labels-dense-and-edge-cases");
        let ctx = egui::Context::default();

        // 1) 紧凑多系列柱形图（单柱宽度 < 14px）：开启数值标签不得静默空白
        let dense_col = Chart {
            kind: ChartKind::Column,
            legend: false,
            show_labels: true,
            series: (0..3)
                .map(|si| Series {
                    name: format!("S{si}"),
                    cats: (1..=12).map(|i| format!("M{i}")).collect(),
                    vals: (1..=12).map(|i| (i * 10 + si * 7) as f64).collect(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        let mut dense_col_off = dense_col.clone();
        dense_col_off.show_labels = false;
        let narrow_rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(360.0, 220.0));
        let d_off = render_digest(&ctx, narrow_rect, &dense_col_off);
        let d_on = render_digest(&ctx, narrow_rect, &dense_col);
        assert!(
            d_on.texts.len() > d_off.texts.len(),
            "narrow multi-series column chart must still render non-overlapping value labels"
        );

        // 2) 30 点折线图（超过旧 24 点硬阈值）：开启数值标签必须显示
        let dense_line = Chart {
            kind: ChartKind::Line,
            legend: false,
            show_labels: true,
            series: vec![Series {
                name: "Trend".into(),
                cats: (1..=30).map(|i| format!("D{i}")).collect(),
                vals: (1..=30).map(|i| 50.0 + i as f64 * 2.0).collect(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut dense_line_off = dense_line.clone();
        dense_line_off.show_labels = false;
        let d_line_off = render_digest(&ctx, narrow_rect, &dense_line_off);
        let d_line_on = render_digest(&ctx, narrow_rect, &dense_line);
        assert!(
            d_line_on.texts.len() > d_line_off.texts.len(),
            "30-point line chart must render visible data labels"
        );

        // 3) 饼图仅勾选百分比、关闭类别名时，不得强行显示类别名
        let mut pie = sample_label_test_chart(ChartKind::Pie);
        sheetcore::chart_engine::clear_all_data_labels(&mut pie);
        pie.label_opts.show_pct = true;
        pie.label_opts.show_cat = false;
        let pie_d = render_digest(&ctx, Rect::from_min_size(Pos2::ZERO, Vec2::new(420.0, 280.0)), &pie);
        assert!(pie_d.texts.iter().any(|(t, _, _)| t.contains('%')));
        assert!(
            !pie_d.texts.iter().any(|(t, _, _)| t.contains("Q1")),
            "pie with show_cat=false must not force category name 'Q1'"
        );

        // 4) 100% 堆积柱形/面积图：数值标签显示原始数值而非 4000%
        for kind in [ChartKind::ColumnStacked100, ChartKind::AreaStacked100] {
            let mut ch = Chart {
                kind,
                legend: false,
                show_labels: true,
                series: vec![
                    Series { name: "A".into(), cats: vec!["X".into(), "Y".into()], vals: vec![40.0, 30.0], ..Default::default() },
                    Series { name: "B".into(), cats: vec!["X".into(), "Y".into()], vals: vec![60.0, 70.0], ..Default::default() },
                ],
                ..Default::default()
            };
            let d_val = render_digest(&ctx, Rect::from_min_size(Pos2::ZERO, Vec2::new(460.0, 280.0)), &ch);
            assert!(d_val.texts.iter().any(|(t, _, _)| t == "40" || t == "60"), "{kind:?} should show raw values");
            assert!(!d_val.texts.iter().any(|(t, _, _)| t.contains("4000%") || t.contains("6000%")));

            ch.show_labels = false;
            ch.label_opts.show_pct = true;
            let d_pct = render_digest(&ctx, Rect::from_min_size(Pos2::ZERO, Vec2::new(460.0, 280.0)), &ch);
            assert!(d_pct.texts.iter().any(|(t, _, _)| t.contains("40%") || t.contains("60%")), "{kind:?} should show share %");
        }
    }

    #[test]
    fn single_end_rounded_bars_keep_axis_baseline_strictly_square() {
        let _env = crate::test_env::TestEnv::new("chart-single-end-rounded-bars");
        crate::theme::set_current_theme(crate::theme::AppTheme::Light);
        let ctx = egui::Context::default();
        let rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(500.0, 320.0));
        let bar_col = [37, 99, 235];

        // 1) Non-stacked vertical column chart with both positive and negative values
        let mut col_chart = Chart {
            kind: ChartKind::Column,
            legend: false,
            series: vec![Series {
                name: "Delta".into(),
                cats: vec!["Pos".into(), "Neg".into()],
                vals: vec![80.0, -60.0],
                color: Some(bar_col),
                ..Default::default()
            }],
            ..Default::default()
        };
        col_chart.style.rounded_bars = true;
        let _ = ctx.run(Default::default(), |ctx| {
            let painter = ctx.layer_painter(egui::LayerId::background());
            let shapes = build_chart_shapes(&painter, rect, &col_chart);
            let bars: Vec<_> = shapes
                .iter()
                .filter_map(|s| match s {
                    egui::Shape::Rect(r) if r.fill == rgb(bar_col) => Some(r),
                    _ => None,
                })
                .collect();
            assert_eq!(bars.len(), 2, "expected 2 vertical bars");
            let pos_bar = bars[0];
            assert!(
                pos_bar.corner_radius.nw > 0
                    && pos_bar.corner_radius.ne > 0
                    && pos_bar.corner_radius.sw == 0
                    && pos_bar.corner_radius.se == 0,
                "positive vertical bar must round only top corners, got {:?}",
                pos_bar.corner_radius
            );
            let neg_bar = bars[1];
            assert!(
                neg_bar.corner_radius.nw == 0
                    && neg_bar.corner_radius.ne == 0
                    && neg_bar.corner_radius.sw > 0
                    && neg_bar.corner_radius.se > 0,
                "negative vertical bar must round only bottom corners, got {:?}",
                neg_bar.corner_radius
            );
        });

        // 2) Non-stacked horizontal bar chart with positive and negative values
        let mut hbar_chart = col_chart.clone();
        hbar_chart.kind = ChartKind::Bar;
        let _ = ctx.run(Default::default(), |ctx| {
            let painter = ctx.layer_painter(egui::LayerId::background());
            let shapes = build_chart_shapes(&painter, rect, &hbar_chart);
            let bars: Vec<_> = shapes
                .iter()
                .filter_map(|s| match s {
                    egui::Shape::Rect(r) if r.fill == rgb(bar_col) => Some(r),
                    _ => None,
                })
                .collect();
            assert_eq!(bars.len(), 2, "expected 2 horizontal bars");
            let pos_bar = bars[0];
            assert!(
                pos_bar.corner_radius.ne > 0
                    && pos_bar.corner_radius.se > 0
                    && pos_bar.corner_radius.nw == 0
                    && pos_bar.corner_radius.sw == 0,
                "positive horizontal bar must round only right corners, got {:?}",
                pos_bar.corner_radius
            );
            let neg_bar = bars[1];
            assert!(
                neg_bar.corner_radius.nw > 0
                    && neg_bar.corner_radius.sw > 0
                    && neg_bar.corner_radius.ne == 0
                    && neg_bar.corner_radius.se == 0,
                "negative horizontal bar must round only left corners, got {:?}",
                neg_bar.corner_radius
            );
        });

        // 3) Stacked charts & rounded_bars=false must keep strictly 0px square corners
        for (kind, rounded) in [
            (ChartKind::ColumnStacked, true),
            (ChartKind::BarStacked, true),
            (ChartKind::Column, false),
            (ChartKind::Bar, false),
        ] {
            let mut ch = col_chart.clone();
            ch.kind = kind;
            ch.style.rounded_bars = rounded;
            let _ = ctx.run(Default::default(), |ctx| {
                let painter = ctx.layer_painter(egui::LayerId::background());
                let shapes = build_chart_shapes(&painter, rect, &ch);
                let bars: Vec<_> = shapes
                    .iter()
                    .filter_map(|s| match s {
                        egui::Shape::Rect(r) if r.fill == rgb(bar_col) => Some(r),
                        _ => None,
                    })
                    .collect();
                assert!(!bars.is_empty());
                for b in bars {
                    assert_eq!(
                        b.corner_radius,
                        egui::CornerRadius::ZERO,
                        "{kind:?} (rounded={rounded}) must have square corners"
                    );
                }
            });
        }
    }

    #[test]
    fn card_shadow_uses_diffused_blur_and_is_suppressed_in_high_contrast() {
        let _env = crate::test_env::TestEnv::new("chart-diffused-card-shadow");
        let ctx = egui::Context::default();
        let rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(420.0, 260.0));
        let mut chart = sample_label_test_chart(ChartKind::Column);
        chart.style.show_card_shadow = true;
        chart.style.transparent_bg = false;

        for app_th in [crate::theme::AppTheme::Light, crate::theme::AppTheme::Dark] {
            crate::theme::set_current_theme(app_th);
            let _ = ctx.run(Default::default(), |ctx| {
                let painter = ctx.layer_painter(egui::LayerId::background());
                let shapes = build_chart_shapes(&painter, rect, &chart);
                let blurred_shadows: Vec<_> = shapes
                    .iter()
                    .filter_map(|s| match s {
                        egui::Shape::Rect(r) if r.blur_width > 0.0 => Some(r),
                        _ => None,
                    })
                    .collect();
                assert_eq!(
                    blurred_shadows.len(),
                    1,
                    "{app_th:?} must emit exactly 1 real diffused card shadow shape"
                );
            });
        }

        crate::theme::set_current_theme(crate::theme::AppTheme::HighContrast);
        let _ = ctx.run(Default::default(), |ctx| {
            let painter = ctx.layer_painter(egui::LayerId::background());
            let shapes = build_chart_shapes(&painter, rect, &chart);
            let any_shadow = shapes
                .iter()
                .any(|s| matches!(s, egui::Shape::Rect(r) if r.blur_width > 0.0));
            assert!(
                !any_shadow,
                "HighContrast must emit zero card shadow shapes"
            );
        });
        crate::theme::set_current_theme(crate::theme::AppTheme::Light);
    }

    #[test]
    fn typography_hierarchy_synchronizes_layout_and_prevents_clipping() {
        let _env = crate::test_env::TestEnv::new("chart-typography-hierarchy");
        crate::theme::set_current_theme(crate::theme::AppTheme::Light);
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(420.0, 280.0));
        let mut chart = sample_label_test_chart(ChartKind::Column);
        chart.title = "Quarterly Revenue and Operating Margin Overview 2026".into();
        chart.subtitle = "Unit: USD Millions · Consolidated".into();
        chart.legend = true;
        chart.legend_pos = "b".into();
        chart.analytics.show_growth_badge = true;

        let _ = ctx.run(Default::default(), |ctx| {
            let painter = ctx.layer_painter(egui::LayerId::background());
            let title_f = chart_title_font(Some(ctx));
            let sub_f = chart_subtitle_font();
            let leg_f = chart_legend_font(Some(ctx));
            assert_ne!(
                title_f.family, sub_f.family,
                "chart main title must use ui_bold_in family distinct from regular subtitle"
            );
            assert!(title_f.size > sub_f.size);
            assert_ne!(
                leg_f.family, sub_f.family,
                "legend font must use medium_in weight distinct from regular proportional"
            );

            let layout = compute_chart_layout_in(Some(&painter), rect, &chart, DateSystem::D1900);
            let shapes = build_chart_shapes(&painter, rect, &chart);
            let title_rect = layout.title_rect.expect("title rect present");
            // Every rendered text shape must stay horizontally within the card rect (zero overflow)
            for sh in &shapes {
                if let egui::Shape::Text(t) = sh {
                    let b = t.visual_bounding_rect();
                    assert!(
                        b.min.x >= rect.min.x - 1.0 && b.max.x <= rect.max.x + 1.0,
                        "text {:?} overflowed card horizontally: {:?} vs {:?}",
                        t.galley.text(),
                        b,
                        rect
                    );
                }
            }
            assert!(
                layout.plot.min.y > title_rect.max.y,
                "plot must start strictly below title_rect"
            );
        });
    }

    #[test]
    fn interactive_series_focus_dims_non_hovered_series_on_legend_and_plot_hover() {
        let _env = crate::test_env::TestEnv::new("chart-interactive-series-focus");
        crate::theme::set_current_theme(crate::theme::AppTheme::HighContrast);
        let ctx = egui::Context::default();
        let rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(500.0, 320.0));
        let c0 = [37, 99, 235];
        let c1 = [245, 158, 11];
        let mut chart = Chart {
            kind: ChartKind::Column,
            title: "Focus Demo".into(),
            legend: true,
            legend_pos: "t".into(),
            series: vec![
                Series {
                    name: "Alpha".into(),
                    cats: vec!["Q1".into(), "Q2".into()],
                    vals: vec![100.0, 140.0],
                    color: Some(c0),
                    ..Default::default()
                },
                Series {
                    name: "Beta".into(),
                    cats: vec!["Q1".into(), "Q2".into()],
                    vals: vec![80.0, 120.0],
                    color: Some(c1),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        chart.style.rounded_bars = true;

        // 1) Hover legend entry 0 -> Series 0 full opacity, Series 1 dimmed (alpha < 255)
        let _ = ctx.run(Default::default(), |ctx| {
            let layer = egui::LayerId::new(egui::Order::Foreground, egui::Id::new("focus_leg_test"));
            let painter = ctx.layer_painter(layer);
            let layout = compute_chart_layout_in(Some(&painter), rect, &chart, DateSystem::D1900);
            let leg0_pt = layout.legend_items[0].rect.center();
            let out = paint_chart_interactive_overlay(
                &painter,
                rect,
                &chart,
                Some(leg0_pt),
                None,
                None,
                false,
                DateSystem::D1900,
            );
            assert!(out.hovered);
            let shapes: Vec<egui::Shape> = ctx.graphics(|g| {
                g.get(layer)
                    .map(|l| l.all_entries().map(|e| e.shape.clone()).collect())
                    .unwrap_or_default()
            });
            let mut saw_full_c0 = false;
            let mut saw_dimmed_c1 = false;
            let dim_c1 = rgb(c1).gamma_multiply(
                SeriesFocus {
                    target: HoverFocusTarget::Series(0),
                    t: 1.0,
                }
                .dim_factor(),
            );
            for sh in &shapes {
                if let egui::Shape::Rect(r) = sh {
                    if r.fill == rgb(c0) {
                        saw_full_c0 = true;
                    }
                    if r.fill == dim_c1 && r.fill.a() < 255 && r.fill.a() > 0 {
                        saw_dimmed_c1 = true;
                    }
                }
            }
            assert!(saw_full_c0, "hovered series 0 must render at full opacity");
            assert!(saw_dimmed_c1, "non-hovered series 1 must render with reduced alpha");
        });

        // 2) Hover directly over Series 1 bar in plot -> Series 1 full opacity, Series 0 dimmed
        let _ = ctx.run(Default::default(), |ctx| {
            let base_painter = ctx.layer_painter(egui::LayerId::background());
            let base_shapes = build_chart_shapes(&base_painter, rect, &chart);
            let s1_bar_center = base_shapes
                .iter()
                .find_map(|s| match s {
                    egui::Shape::Rect(r) if r.fill == rgb(c1) => Some(r.rect.center()),
                    _ => None,
                })
                .expect("series 1 bar center");

            let layer = egui::LayerId::new(egui::Order::Foreground, egui::Id::new("focus_plot_test"));
            let painter = ctx.layer_painter(layer);
            let out = paint_chart_interactive_overlay(
                &painter,
                rect,
                &chart,
                Some(s1_bar_center),
                None,
                None,
                false,
                DateSystem::D1900,
            );
            assert!(out.hovered);
            let shapes: Vec<egui::Shape> = ctx.graphics(|g| {
                g.get(layer)
                    .map(|l| l.all_entries().map(|e| e.shape.clone()).collect())
                    .unwrap_or_default()
            });
            let dim_c0 = rgb(c0).gamma_multiply(
                SeriesFocus {
                    target: HoverFocusTarget::Series(1),
                    t: 1.0,
                }
                .dim_factor(),
            );
            let mut saw_full_c1 = false;
            let mut saw_dimmed_c0 = false;
            for sh in &shapes {
                if let egui::Shape::Rect(r) = sh {
                    if r.fill == rgb(c1) {
                        saw_full_c1 = true;
                    }
                    if r.fill == dim_c0 && r.fill.a() < 255 && r.fill.a() > 0 {
                        saw_dimmed_c0 = true;
                    }
                }
            }
            assert!(saw_full_c1, "plot-hovered series 1 must render at full opacity");
            assert!(saw_dimmed_c0, "non-hovered series 0 must render with reduced alpha");
        });

        crate::theme::set_current_theme(crate::theme::AppTheme::Light);
    }

    #[test]
    fn dark_chart_surface_follows_sheet_and_panel_layers() {
        let _env = crate::test_env::TestEnv::new("chart-surface-layers");
        crate::theme::set_current_theme(crate::theme::AppTheme::Dark);
        let pal = crate::theme::palette();
        let rgb = |c: egui::Color32| [c.r(), c.g(), c.b()];
        for &tid in ChartThemeId::all() {
            if tid == ChartThemeId::DarkBi { continue; }
            let th = effective_chart_theme_for_id(tid, true);
            assert_eq!(th.bg, rgb(pal.grid_bg));
            assert_eq!(th.plot_bg, th.bg);
            assert!(th.plot_bg[1] < th.minor_grid[1] && th.minor_grid[1] < th.grid[1]);
            assert!(th.grid[1] < th.axis_line[1] && th.axis_line[1] < th.text_fg[1]);
        }
        assert!(pal.page_bg.g() < pal.grid_bg.g());
        assert!(pal.grid_bg.g() < pal.surface_subtle().g());
        assert!(pal.surface_subtle().g() < pal.card_bg.g());
        crate::theme::set_current_theme(crate::theme::AppTheme::Light);
    }

    #[test]
    fn dark_and_high_contrast_adapt_all_light_chart_themes_preserving_darkbi_and_export() {
        let _env = crate::test_env::TestEnv::new("chart-dark-mode-all-themes");
        let lum = |c: [u8; 3]| 0.299 * c[0] as f32 + 0.587 * c[1] as f32 + 0.114 * c[2] as f32;

        // Light / EyeCare must keep every theme verbatim
        for app_th in [crate::theme::AppTheme::Light, crate::theme::AppTheme::EyeCare] {
            crate::theme::set_current_theme(app_th);
            for &tid in ChartThemeId::all() {
                let raw = theme_spec(tid);
                let eff = effective_chart_theme_for_id(tid, false);
                assert_eq!(eff.bg, raw.bg, "{app_th:?} {tid:?} bg must stay untouched");
                assert_eq!(eff.plot_bg, raw.plot_bg);
                assert_eq!(eff.title_fg, raw.title_fg);
                assert_eq!(eff.palette, raw.palette);
            }
        }

        // Dark & HighContrast must adapt all 7 light themes while keeping DarkBi & SVG export untouched
        let mut svg_sample = sample_label_test_chart(ChartKind::Column);
        svg_sample.style.theme = ChartThemeId::Financial;
        crate::theme::set_current_theme(crate::theme::AppTheme::Light);
        let svg_light = sheetcore::chart_svg::render_chart_svg(&svg_sample, 640.0, 400.0, DateSystem::D1900);

        for app_th in [crate::theme::AppTheme::Dark, crate::theme::AppTheme::HighContrast] {
            crate::theme::set_current_theme(app_th);
            for transparent in [false, true] {
                for &tid in ChartThemeId::all() {
                    let raw = theme_spec(tid);
                    let eff = effective_chart_theme_for_id(tid, transparent);
                    if tid == ChartThemeId::DarkBi {
                        assert_eq!(eff.bg, raw.bg, "DarkBi must stay untouched in {app_th:?}");
                        assert_eq!(eff.plot_bg, raw.plot_bg);
                        assert_eq!(eff.grid, raw.grid);
                        assert_eq!(eff.title_fg, raw.title_fg);
                        assert_eq!(eff.palette, raw.palette);
                    } else {
                        assert!(eff.is_dark, "{tid:?} must adapt to is_dark=true in {app_th:?}");
                        assert!(
                            lum(eff.bg) < 60.0 && lum(eff.plot_bg) < 60.0,
                            "{tid:?} (transparent={transparent}) in {app_th:?} must use dark surfaces: bg={:?} plot={:?}",
                            eff.bg,
                            eff.plot_bg
                        );
                        assert!(
                            lum(eff.title_fg) > 200.0 && lum(eff.text_fg) > 200.0,
                            "{tid:?} in {app_th:?} must use crisp light text: title={:?} text={:?}",
                            eff.title_fg,
                            eff.text_fg
                        );
                        for (pi, &pc) in eff.palette.iter().enumerate() {
                            assert!(
                                lum(pc) >= 95.0,
                                "{tid:?} palette[{pi}]={pc:?} too dark on {app_th:?} canvas (lum={:.1})",
                                lum(pc)
                            );
                        }
                    }
                }
            }
            let svg_dark = sheetcore::chart_svg::render_chart_svg(&svg_sample, 640.0, 400.0, DateSystem::D1900);
            assert_eq!(
                svg_light, svg_dark,
                "SVG export must remain pure and unaffected by {app_th:?}"
            );
        }
        crate::theme::set_current_theme(crate::theme::AppTheme::Light);
    }

    #[test]
    fn layout_and_derived_stats_caches_hit_and_invalidate_on_edits() {
        let _env = crate::test_env::TestEnv::new("chart-layout-derived-cache");
        crate::theme::set_current_theme(crate::theme::AppTheme::Light);
        let ctx = egui::Context::default();
        let rect = Rect::from_min_size(Pos2::new(20.0, 30.0), Vec2::new(480.0, 300.0));
        let shifted = rect.translate(Vec2::new(75.0, 40.0));
        let resized = Rect::from_min_size(rect.min, Vec2::new(560.0, 340.0));

        for kind in [ChartKind::Treemap, ChartKind::BoxWhisker, ChartKind::Waterfall] {
            let mut chart = Chart {
                uid: sheetcore::charts::ChartUid::next(),
                kind,
                title: format!("Cache {kind:?}"),
                legend: true,
                series: vec![Series {
                    name: "Metric".into(),
                    cats: (0..24).map(|i| format!("Cat-{i}")).collect(),
                    vals: (0..24)
                        .map(|i| ((i * 17) % 50) as f64 + 10.0)
                        .collect(),
                    ..Default::default()
                }],
                ..Default::default()
            };

            let _ = ctx.run(Default::default(), |ctx| {
                let painter = ctx.layer_painter(egui::LayerId::background());
                let c0 = read_counters();
                let l1 = compute_chart_layout_in(Some(&painter), rect, &chart, DateSystem::D1900);
                let _s1 = build_chart_shapes(&painter, rect, &chart);
                let c1 = read_counters();
                assert_eq!(
                    c1.layout_builds,
                    c0.layout_builds + 1,
                    "{kind:?} first layout must populate cache once"
                );
                assert!(
                    c1.derived_builds > c0.derived_builds,
                    "{kind:?} first render must compute derived stats"
                );

                // Repeat at exact rect and at translated rect (same size): 0 rebuilds.
                let l2 = compute_chart_layout_in(Some(&painter), rect, &chart, DateSystem::D1900);
                let l3 = compute_chart_layout_in(Some(&painter), shifted, &chart, DateSystem::D1900);
                let _s2 = build_chart_shapes(&painter, shifted, &chart);
                let _ov = paint_chart_interactive_overlay(
                    &painter,
                    shifted,
                    &chart,
                    Some(l3.plot.center()),
                    None,
                    None,
                    false,
                    DateSystem::D1900,
                );
                let c2 = read_counters();
                assert_eq!(l1.plot, l2.plot);
                assert_eq!(
                    l3.plot,
                    l1.plot.translate(Vec2::new(75.0, 40.0)),
                    "{kind:?} translated layout must match exact shift"
                );
                assert_eq!(
                    c2.layout_builds, c1.layout_builds,
                    "{kind:?} repeat & translated layout/hover must hit LAYOUT_CACHE"
                );
                assert_eq!(
                    c2.derived_builds, c1.derived_builds,
                    "{kind:?} repeat render/hover must hit DERIVED_STATS_CACHE"
                );

                // Value edit invalidates both layout and derived stats.
                chart.series[0].vals[3] += 77.5;
                let _ = compute_chart_layout_in(Some(&painter), rect, &chart, DateSystem::D1900);
                let _ = build_chart_shapes(&painter, rect, &chart);
                let c3 = read_counters();
                assert_eq!(
                    c3.layout_builds,
                    c2.layout_builds + 1,
                    "{kind:?} value edit must invalidate LAYOUT_CACHE"
                );
                assert!(
                    c3.derived_builds > c2.derived_builds,
                    "{kind:?} value edit must invalidate DERIVED_STATS_CACHE"
                );

                // Style edit invalidates layout cache.
                chart.title.push_str(" v2");
                let _ = compute_chart_layout_in(Some(&painter), rect, &chart, DateSystem::D1900);
                let c4 = read_counters();
                assert_eq!(
                    c4.layout_builds,
                    c3.layout_builds + 1,
                    "{kind:?} title/style edit must invalidate LAYOUT_CACHE"
                );

                // Rect resize invalidates layout cache.
                let _ = compute_chart_layout_in(Some(&painter), resized, &chart, DateSystem::D1900);
                let c5 = read_counters();
                assert_eq!(
                    c5.layout_builds,
                    c4.layout_builds + 1,
                    "{kind:?} rect resize must invalidate LAYOUT_CACHE"
                );
            });
        }
    }

    #[test]
    fn plot_layers_cache_reuses_geometry_across_hover_and_fade_and_invalidates() {
        let _env = crate::test_env::TestEnv::new("chart-plot-layers-cache");
        crate::theme::set_current_theme(crate::theme::AppTheme::Light);
        let ctx = egui::Context::default();
        let rect = Rect::from_min_size(Pos2::new(10.0, 20.0), Vec2::new(500.0, 320.0));
        let shifted = rect.translate(Vec2::new(40.0, 25.0));
        let mut chart = Chart {
            uid: sheetcore::charts::ChartUid::next(),
            kind: ChartKind::Column,
            title: "Layer Cache".into(),
            legend: true,
            series: vec![
                Series {
                    name: "Alpha".into(),
                    cats: vec!["Q1".into(), "Q2".into(), "Q3".into()],
                    vals: vec![120.0, 160.0, 140.0],
                    color: Some([37, 99, 235]),
                    ..Default::default()
                },
                Series {
                    name: "Beta".into(),
                    cats: vec!["Q1".into(), "Q2".into(), "Q3".into()],
                    vals: vec![90.0, 110.0, 130.0],
                    color: Some([245, 158, 11]),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let _ = ctx.run(Default::default(), |ctx| {
            let painter = ctx.layer_painter(egui::LayerId::new(
                egui::Order::Foreground,
                egui::Id::new("plot_layer_cache_test"),
            ));
            let th = effective_chart_theme(&chart);
            let layout = compute_chart_layout_in(Some(&painter), rect, &chart, DateSystem::D1900);
            let shifted_layout =
                compute_chart_layout_in(Some(&painter), shifted, &chart, DateSystem::D1900);
            let h0 = chart.content_hash();

            let c0 = read_counters();
            let dark_canvas = crate::theme::palette().is_dark_canvas();
            paint_focused_plot_overlay(
                &painter,
                &layout,
                &chart,
                &th,
                DateSystem::D1900,
                h0,
                dark_canvas,
                SeriesFocus {
                    target: HoverFocusTarget::Series(0),
                    t: 1.0,
                },
            );
            let c1 = read_counters();
            assert_eq!(c1.plot_layer_builds, c0.plot_layer_builds + 1);

            // Fade frames, switching hovered series, and scrolled rect all hit PLOT_LAYERS_CACHE.
            for (target, t, lyt) in [
                (HoverFocusTarget::Series(0), 0.75, &layout),
                (HoverFocusTarget::Series(0), 0.35, &layout),
                (HoverFocusTarget::Series(1), 1.0, &layout),
                (HoverFocusTarget::Series(1), 0.5, &shifted_layout),
            ] {
                paint_focused_plot_overlay(
                    &painter,
                    lyt,
                    &chart,
                    &th,
                    DateSystem::D1900,
                    h0,
                    dark_canvas,
                    SeriesFocus { target, t },
                );
            }
            let c2 = read_counters();
            assert_eq!(
                c2.plot_layer_builds, c1.plot_layer_builds,
                "hover switches, fade frames, and rect translations must reuse PLOT_LAYERS_CACHE"
            );

            // Mutating series value invalidates PLOT_LAYERS_CACHE.
            chart.series[1].vals[2] = 210.0;
            let h1 = chart.content_hash();
            let layout2 = compute_chart_layout_in(Some(&painter), rect, &chart, DateSystem::D1900);
            paint_focused_plot_overlay(
                &painter,
                &layout2,
                &chart,
                &th,
                DateSystem::D1900,
                h1,
                dark_canvas,
                SeriesFocus {
                    target: HoverFocusTarget::Series(1),
                    t: 1.0,
                },
            );
            let c3 = read_counters();
            assert_eq!(
                c3.plot_layer_builds,
                c2.plot_layer_builds + 1,
                "data edit must invalidate PLOT_LAYERS_CACHE"
            );
        });
    }

    #[test]
    fn chart_floating_buttons_follow_grid_clip_and_leave_sidebar_clickable() {
        let _env = crate::test_env::TestEnv::new("chart-floating-buttons-grid-clip");
        let ctx = egui::Context::default();
        let chart = sample_label_test_chart(ChartKind::Line);
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1440.0, 800.0));
        let grid = Rect::from_min_max(Pos2::new(30.0, 245.0), Pos2::new(1091.0, 745.0));
        let wide = Rect::from_min_max(grid.min, Pos2::new(1430.0, grid.bottom()));
        let rect = Rect::from_min_max(Pos2::new(813.0, 349.0), Pos2::new(1363.0, 748.0));
        let draw = |chart: &Chart, clip: Rect, rect: Rect, events: Vec<egui::Event>| {
            let mut out = ChartInteractionOut::default();
            let mut panel_clicked = false;
            let raw = egui::RawInput { screen_rect: Some(screen), events, ..Default::default() };
            let _ = ctx.run(raw, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    // 模拟设计面板。图表按钮在独立前景层，不能截走面板的点击。
                    let panel = Rect::from_min_max(Pos2::new(clip.right(), clip.top()), screen.max);
                    panel_clicked = ui
                        .interact(panel, ui.id().with("panel"), Sense::click())
                        .clicked();
                    let painter = ui.painter().with_clip_rect(clip);
                    out = paint_chart_interactive_overlay_for_surface_with_controls(
                        &painter, rect, chart, None, None, None, true, DateSystem::D1900, false, None,
                        ChartSideControlsState { studio_open: clip == grid, ..Default::default() },
                    );
                });
            });
            (out, panel_clicked)
        };
        let frame = |clip, rect, events| draw(&chart, clip, rect, events);
        let click = |p: Pos2| {
            frame(grid, rect, vec![egui::Event::PointerMoved(p)]);
            let button = |pressed| egui::Event::PointerButton {
                pos: p,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            frame(grid, rect, vec![button(true)]);
            frame(grid, rect, vec![button(false)])
        };

        let right = frame(wide, rect, vec![]).0.side_bar_rect.unwrap();
        assert!(right.left() > rect.right() && wide.contains_rect(right));
        let left = frame(grid, rect, vec![]).0.side_bar_rect.unwrap();
        assert!(left.right() < rect.left() && grid.contains_rect(left), "{left:?}");
        let filter = |r: Rect| Pos2::new(r.center().x, r.top() + 80.0);
        let (out, panel_clicked) = click(filter(right));
        assert!(panel_clicked && out.quick_action.is_none());
        let (out, panel_clicked) = click(filter(left));
        assert!(!panel_clicked);
        assert_eq!(out.quick_action, Some(ChartQuickAction::OpenFilter));
        assert_eq!(out.quick_action_anchor, Some(left));
        assert_eq!(frame(wide, rect, vec![]).0.side_bar_rect, Some(right));

        // 整张图比视口大时，两条浮动工具条都必须留在网格内且不能互相遮挡。
        let oversized = grid.expand(80.0);
        let strip = frame(grid, oversized, vec![]).0.side_bar_rect.unwrap();
        let quick_id = egui::Id::new(("chart_quick_bar", chart.uid.raw()));
        let quick = ctx.memory(|m| m.area_rect(quick_id)).unwrap();
        assert!(grid.contains_rect(strip) && grid.contains_rect(quick));
        assert!(!strip.intersects(quick));
        // 135 点刚好容纳 127 点的按钮条和上下留白，分数坐标可能使上下限倒置。
        let exact = Rect::from_min_max(Pos2::new(30.0, 30.2), Pos2::new(1091.0, 165.2));
        let fitted = frame(exact, exact.expand(80.0), vec![]).0.side_bar_rect.unwrap();
        assert!(exact.contains_rect(fitted));
        let short = Rect::from_min_size(grid.min, Vec2::new(grid.width(), 90.0));
        assert!(frame(short, oversized, vec![]).0.side_bar_rect.is_none());
        let offscreen = rect.translate(Vec2::new(400.0, 0.0));
        assert!(frame(grid, offscreen, vec![]).0.side_bar_rect.is_none());

        // ChartEx 只有设置按钮，在普通四按钮竖条放不下时仍可用。
        let chartex = Chart {
            uid: sheetcore::charts::ChartUid::next(),
            is_chartex: true,
            ..chart
        };
        let single = draw(&chartex, short, oversized, vec![]).0.side_bar_rect.unwrap();
        assert!(short.contains_rect(single));
        assert_eq!(single.height(), 28.0);
    }

    #[test]
    fn idle_selected_chart_overlay_skips_layout_rebuild() {
        let _env = crate::test_env::TestEnv::new("chart-idle-selected-fast-path");
        let ctx = egui::Context::default();
        let rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(420.0, 260.0));
        let chart = Chart {
            uid: sheetcore::charts::ChartUid::next(),
            kind: ChartKind::Line,
            title: "Idle Chart".into(),
            series: vec![Series {
                name: "S".into(),
                vals: (0..200).map(|i| i as f64).collect(),
                ..Default::default()
            }],
            ..Default::default()
        };

        let _ = ctx.run(Default::default(), |ctx| {
            let painter = ctx.layer_painter(egui::LayerId::background());
            let c0 = read_counters();
            let out = paint_chart_interactive_overlay(
                &painter,
                rect,
                &chart,
                None,
                None,
                None,
                true,
                DateSystem::D1900,
            );
            let c1 = read_counters();
            assert!(!out.hovered);
            assert!(out.quick_action.is_none());
            assert_eq!(
                c1.layout_builds, c0.layout_builds,
                "idle selected chart overlay with no pointer/fade must skip layout"
            );
        });
    }

    #[test]
    fn scatter_hit_grid_matches_brute_force_and_invalidates_on_data_edit() {
        let _env = crate::test_env::TestEnv::new("chart-scatter-hit-grid");
        let ctx = egui::Context::default();
        let rect = Rect::from_min_size(Pos2::new(15.0, 25.0), Vec2::new(520.0, 340.0));
        let shifted = rect.translate(Vec2::new(60.0, 35.0));

        // 1_200 total XY points (> SCATTER_GRID_THRESHOLD = 512), including stacked duplicates
        // and tight sub-pixel neighbors to verify exact first-tie parity against brute force.
        let n = 600usize;
        let mut xv0: Vec<f64> = (0..n).map(|i| (i as f64) * 0.5).collect();
        let mut yv0: Vec<f64> = (0..n)
            .map(|i| ((i as f64) * 0.13).sin() * 40.0 + 50.0)
            .collect();
        let mut xv1: Vec<f64> = (0..n).map(|i| (i as f64) * 0.5 + 0.15).collect();
        let mut yv1: Vec<f64> = (0..n)
            .map(|i| ((i as f64) * 0.13).cos() * 35.0 + 50.0)
            .collect();
        // Force exact duplicate coordinate across series 0 and series 1 (series 0 must win tie).
        xv0[120] = 100.0;
        yv0[120] = 50.0;
        xv1[120] = 100.0;
        yv1[120] = 50.0;

        let mut chart = Chart {
            uid: sheetcore::charts::ChartUid::next(),
            kind: ChartKind::Scatter,
            title: "Grid Hit Parity".into(),
            series: vec![
                Series {
                    name: "A".into(),
                    xv: xv0,
                    vals: yv0,
                    ..Default::default()
                },
                Series {
                    name: "B".into(),
                    xv: xv1,
                    vals: yv1,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let brute_force = |layout: &ChartLayout, ch: &Chart, pp: Pos2| -> Option<ScatterHit> {
            let (xsc, ysc, y2sc, _) = layout.scatter.as_ref()?;
            let plot = layout.plot;
            let mut best = None;
            let mut best_sq = 26.0 * 26.0;
            for (si, s) in ch.series.iter().enumerate() {
                if s.hidden {
                    continue;
                }
                let ys = if s.secondary { y2sc } else { ysc };
                for (i, x, y) in xy_points(s) {
                    let px = plot.min.x + plot.width() * xsc.norm(x);
                    if (px - pp.x).abs() > 26.0 {
                        continue;
                    }
                    let pos = Pos2::new(px, plot.max.y - plot.height() * ys.norm(y));
                    let d = pos.distance_sq(pp);
                    if d <= best_sq && (best.is_none() || d < best_sq) {
                        best_sq = d;
                        best = Some(ScatterHit {
                            series: si,
                            pos,
                            x,
                            y,
                            size: s.sizes.get(i).copied(),
                        });
                    }
                }
            }
            best
        };

        let _ = ctx.run(Default::default(), |ctx| {
            let painter = ctx.layer_painter(egui::LayerId::background());
            let layout = compute_chart_layout_in(Some(&painter), rect, &chart, DateSystem::D1900);
            let shifted_layout =
                compute_chart_layout_in(Some(&painter), shifted, &chart, DateSystem::D1900);
            let h0 = chart.content_hash();

            let c0 = read_counters();
            let probes = [
                layout.plot.center(),
                Pos2::new(layout.plot.min.x - 40.0, layout.plot.min.y - 40.0), // outside AABB
                Pos2::new(layout.plot.min.x + 12.0, layout.plot.max.y - 12.0),
                Pos2::new(layout.plot.max.x - 18.0, layout.plot.min.y + 18.0),
                Pos2::new(
                    layout.plot.min.x + layout.plot.width() * 0.33,
                    layout.plot.min.y + layout.plot.height() * 0.5,
                ),
            ];
            for (pi, &pp) in probes.iter().enumerate() {
                let got = scatter_hit_hashed(&layout, &chart, pp, h0);
                let exp = brute_force(&layout, &chart, pp);
                assert_eq!(
                    got.map(|h| (h.series, h.x.to_bits(), h.y.to_bits(), h.pos.x.to_bits(), h.pos.y.to_bits())),
                    exp.map(|h| (h.series, h.x.to_bits(), h.y.to_bits(), h.pos.x.to_bits(), h.pos.y.to_bits())),
                    "probe {pi} must match brute-force scatter_hit bit-for-bit"
                );
            }
            // Verify shifted/scrolled plot reuses the same cached grid.
            let shifted_pp = shifted_layout.plot.center();
            let got_s = scatter_hit_hashed(&shifted_layout, &chart, shifted_pp, h0);
            let exp_s = brute_force(&shifted_layout, &chart, shifted_pp);
            assert_eq!(
                got_s.map(|h| (h.series, h.x.to_bits(), h.y.to_bits())),
                exp_s.map(|h| (h.series, h.x.to_bits(), h.y.to_bits())),
                "scrolled plot must preserve exact hit parity"
            );
            let c1 = read_counters();
            assert_eq!(
                c1.scatter_grid_builds,
                c0.scatter_grid_builds + 1,
                "multiple probes + scrolled plot must build ScatterHitGrid exactly once"
            );

            // In-place coordinate edit invalidates the grid.
            chart.series[0].vals[120] = 88.0;
            let h1 = chart.content_hash();
            let layout2 = compute_chart_layout_in(Some(&painter), rect, &chart, DateSystem::D1900);
            let got2 = scatter_hit_hashed(&layout2, &chart, layout2.plot.center(), h1);
            let exp2 = brute_force(&layout2, &chart, layout2.plot.center());
            assert_eq!(
                got2.map(|h| (h.series, h.x.to_bits(), h.y.to_bits())),
                exp2.map(|h| (h.series, h.x.to_bits(), h.y.to_bits()))
            );
            let c2 = read_counters();
            assert_eq!(
                c2.scatter_grid_builds,
                c1.scatter_grid_builds + 1,
                "in-place scatter edit must invalidate ScatterHitGrid"
            );
        });
    }

    #[test]
    fn dense_bubble_batches_into_meshes_with_hash_invalidation_while_small_keeps_circles() {
        let _env = crate::test_env::TestEnv::new("chart-dense-bubble-batch");
        crate::theme::set_current_theme(crate::theme::AppTheme::Light);
        let ctx = egui::Context::default();
        let rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(500.0, 320.0));

        // 1) Normal-sized bubble chart (<= DENSE_XY_THRESHOLD) preserves exact Circle shapes.
        let small = Chart {
            uid: sheetcore::charts::ChartUid::next(),
            kind: ChartKind::Bubble,
            title: "Small Bubble".into(),
            series: vec![Series {
                name: "B".into(),
                xv: (0..25).map(|i| i as f64).collect(),
                vals: (0..25).map(|i| (i * 2) as f64).collect(),
                sizes: (0..25).map(|i| (i + 5) as f64).collect(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let _ = ctx.run(Default::default(), |ctx| {
            let painter = ctx.layer_painter(egui::LayerId::background());
            let shapes = build_chart_shapes(&painter, rect, &small);
            let circles = shapes
                .iter()
                .filter(|s| matches!(s, egui::Shape::Circle(_)))
                .count();
            let meshes = shapes
                .iter()
                .filter(|s| matches!(s, egui::Shape::Mesh(_)))
                .count();
            assert!(circles >= 25, "normal bubble chart must keep Circle shapes, got {circles}");
            assert_eq!(meshes, 0, "normal bubble chart must not emit batched meshes");
        });

        // 2) Dense bubble chart (> DENSE_XY_THRESHOLD) batches into <=2 meshes, hits cache,
        // and invalidates immediately on in-place size or value edits.
        let n = DENSE_XY_THRESHOLD + 500;
        let mut dense = Chart {
            uid: sheetcore::charts::ChartUid::next(),
            kind: ChartKind::Bubble,
            title: "Dense Bubble".into(),
            series: vec![Series {
                name: "BigB".into(),
                xv: (0..n).map(|i| (i % 200) as f64).collect(),
                vals: (0..n).map(|i| ((i * 7) % 150) as f64).collect(),
                sizes: (0..n).map(|i| ((i % 30) + 1) as f64).collect(),
                ..Default::default()
            }],
            ..Default::default()
        };

        let _ = ctx.run(Default::default(), |ctx| {
            let painter = ctx.layer_painter(egui::LayerId::background());
            let layout = compute_chart_layout_in(Some(&painter), rect, &dense, DateSystem::D1900);
            let shapes1 = build_chart_shapes(&painter, rect, &dense);
            let meshes1: Vec<_> = shapes1
                .iter()
                .filter_map(|s| match s {
                    egui::Shape::Mesh(m) => Some(m.clone()),
                    _ => None,
                })
                .collect();
            let plot_circles1 = shapes1
                .iter()
                .filter(|s| matches!(s, egui::Shape::Circle(c) if layout.plot.contains(c.center)))
                .count();
            assert_eq!(
                plot_circles1, 0,
                "dense bubble must batch plot points into meshes instead of emitting circles"
            );
            assert!(
                !meshes1.is_empty() && meshes1.len() <= 2,
                "dense bubble must emit 1..=2 textured meshes, got {}",
                meshes1.len()
            );

            // Second render hits ScatterBatch cache (same Arc).
            let shapes2 = build_chart_shapes(&painter, rect, &dense);
            let meshes2: Vec<_> = shapes2
                .iter()
                .filter_map(|s| match s {
                    egui::Shape::Mesh(m) => Some(m.clone()),
                    _ => None,
                })
                .collect();
            assert_eq!(meshes1.len(), meshes2.len());
            assert!(
                std::sync::Arc::ptr_eq(&meshes1[0], &meshes2[0]),
                "unchanged dense bubble must hit ScatterBatch cache"
            );

            // In-place edit to `sizes` invalidates cache immediately.
            dense.series[0].sizes[42] = 999.0;
            let shapes3 = build_chart_shapes(&painter, rect, &dense);
            let meshes3: Vec<_> = shapes3
                .iter()
                .filter_map(|s| match s {
                    egui::Shape::Mesh(m) => Some(m.clone()),
                    _ => None,
                })
                .collect();
            assert!(
                !std::sync::Arc::ptr_eq(&meshes1[0], &meshes3[0]),
                "in-place bubble size edit must invalidate ScatterBatch cache"
            );
        });
    }

    #[test]
    fn large_radar_and_waterfall_decimate_safely_while_normal_keeps_exact_geometry() {
        let _env = crate::test_env::TestEnv::new("chart-radar-waterfall-decimation");
        crate::theme::set_current_theme(crate::theme::AppTheme::Light);
        let ctx = egui::Context::default();
        let rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(500.0, 320.0));

        // 1) Radar: normal (6 pts) keeps exact polygon vertices; large (2000 pts) decimates to <= RADAR_MAX_SPOKES.
        let radar_small = Chart {
            uid: sheetcore::charts::ChartUid::next(),
            kind: ChartKind::Radar,
            title: "Small Radar".into(),
            series: vec![Series {
                name: "R".into(),
                cats: (0..6).map(|i| format!("A{i}")).collect(),
                vals: vec![10.0, 30.0, 20.0, 40.0, 25.0, 35.0],
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut big_vals = vec![10.0; 2_000];
        big_vals[777] = 100.0; // sharp peak must survive decimation
        let radar_large = Chart {
            uid: sheetcore::charts::ChartUid::next(),
            kind: ChartKind::Radar,
            title: "Large Radar".into(),
            series: vec![Series {
                name: "BigR".into(),
                vals: big_vals,
                ..Default::default()
            }],
            ..Default::default()
        };

        // 2) Waterfall: normal (8 pts) emits individual Rect bars; large (5000 pts) emits batched Mesh.
        let wf_small = Chart {
            uid: sheetcore::charts::ChartUid::next(),
            kind: ChartKind::Waterfall,
            title: "Small WF".into(),
            series: vec![Series {
                name: "W".into(),
                cats: (0..8).map(|i| format!("Step{i}")).collect(),
                vals: vec![100.0, 20.0, -15.0, 30.0, -10.0, 25.0, -5.0, 15.0],
                ..Default::default()
            }],
            ..Default::default()
        };
        let wf_large = Chart {
            uid: sheetcore::charts::ChartUid::next(),
            kind: ChartKind::Waterfall,
            title: "Large WF".into(),
            series: vec![Series {
                name: "BigW".into(),
                vals: (0..5_000)
                    .map(|i| if i % 3 == 0 { -5.0 } else { 7.0 })
                    .collect(),
                ..Default::default()
            }],
            ..Default::default()
        };

        let _ = ctx.run(Default::default(), |ctx| {
            let painter = ctx.layer_painter(egui::LayerId::background());

            let rs = build_chart_shapes(&painter, rect, &radar_small);
            let rs_max_path = rs
                .iter()
                .filter_map(|s| match s {
                    egui::Shape::Path(p) => Some(p.points.len()),
                    _ => None,
                })
                .max()
                .unwrap_or(0);
            assert!(rs_max_path >= 6 && rs_max_path <= 7, "small radar keeps exact 6 vertices");

            let rl_layout =
                compute_chart_layout_in(Some(&painter), rect, &radar_large, DateSystem::D1900);
            let rl = build_chart_shapes(&painter, rect, &radar_large);
            let rl_plot_circles = rl
                .iter()
                .filter(|s| matches!(s, egui::Shape::Circle(c) if rl_layout.plot.contains(c.center)))
                .count();
            let rl_max_path = rl
                .iter()
                .filter_map(|s| match s {
                    egui::Shape::Path(p) => Some(p.points.len()),
                    _ => None,
                })
                .max()
                .unwrap_or(0);
            assert_eq!(
                rl_plot_circles, 0,
                "decimated radar must not emit 2000 individual circle markers in plot"
            );
            assert!(
                rl_max_path > 0 && rl_max_path <= RADAR_MAX_SPOKES + 1,
                "decimated radar path must be bounded by RADAR_MAX_SPOKES, got {rl_max_path}"
            );
            assert!(
                rl.len() < 200,
                "decimated radar total shape count must stay bounded, got {}",
                rl.len()
            );

            let ws = build_chart_shapes(&painter, rect, &wf_small);
            let ws_meshes = ws
                .iter()
                .filter(|s| matches!(s, egui::Shape::Mesh(_)))
                .count();
            assert_eq!(ws_meshes, 0, "small waterfall keeps individual Rect bars");

            let wl = build_chart_shapes(&painter, rect, &wf_large);
            let wl_meshes = wl
                .iter()
                .filter(|s| matches!(s, egui::Shape::Mesh(_)))
                .count();
            let wl_rects = wl
                .iter()
                .filter(|s| matches!(s, egui::Shape::Rect(_)))
                .count();
            assert!(
                wl_meshes >= 1,
                "large waterfall must batch decimated bars into a Mesh"
            );
            assert!(
                wl_rects < 32,
                "decimated waterfall must not emit 5000 bar Rects, got {wl_rects}"
            );
            assert!(
                wl.len() < 800,
                "decimated waterfall total shape count must stay bounded, got {}",
                wl.len()
            );
        });
    }

    #[test]
    fn contrast_text_color_meets_wcag_aa_across_all_palette_colors() {
        for &c in &PALETTE {
            let bg = Color32::from_rgb(c[0], c[1], c[2]);
            let fg = contrast_text_color(c);
            let cr = crate::theme::contrast_ratio(fg, bg);
            assert!(
                cr >= 4.5,
                "chart palette {c:?}: contrast_text_color chose {fg:?} with contrast {cr:.2} < 4.5"
            );
        }
    }

    #[test]
    fn transform_layer_shape_and_focused_overlay_cache_avoid_redundant_copies() {
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let rect = Rect::from_min_size(Pos2::new(60.0, 80.0), Vec2::new(360.0, 220.0));
        let chart = Chart {
            uid: sheetcore::charts::ChartUid::next(),
            kind: ChartKind::Pie,
            title: "Focus Pie".into(),
            series: vec![Series {
                name: "Share".into(),
                cats: vec!["A".into(), "B".into(), "C".into()],
                vals: vec![30.0, 50.0, 20.0],
                ..Default::default()
            }],
            legend: true,
            ..Default::default()
        };

        let _ = ctx.run(Default::default(), |ctx| {
            let painter = ctx.layer_painter(egui::LayerId::background());
            let galley = painter.layout_no_wrap(
                "Legend".into(),
                FontId::proportional(11.0),
                Color32::WHITE,
            );
            let text_shape = egui::Shape::galley(Pos2::new(5.0, 6.0), galley.clone(), Color32::WHITE);
            let moved_text = transform_layer_shape(&text_shape, Vec2::new(40.0, 50.0), Some(0.5), 0.0);
            let egui::Shape::Text(ts) = moved_text else {
                panic!("expected Text");
            };
            assert!(
                std::sync::Arc::ptr_eq(&ts.galley, &galley),
                "transform_layer_shape must preserve Arc<Galley> on translation + dim"
            );
            assert_eq!(ts.pos, Pos2::new(45.0, 56.0));

            let mut mesh = egui::Mesh::default();
            mesh.add_colored_rect(
                Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(10.0, 10.0)),
                Color32::from_rgb(200, 100, 50),
            );
            let mesh_arc = std::sync::Arc::new(mesh);
            let mesh_shape = egui::Shape::Mesh(mesh_arc.clone());
            let untouched = transform_layer_shape(&mesh_shape, Vec2::ZERO, None, 0.0);
            let egui::Shape::Mesh(untouched_arc) = untouched else {
                panic!("expected Mesh");
            };
            assert!(std::sync::Arc::ptr_eq(&untouched_arc, &mesh_arc));

            let shifted_dimmed =
                transform_layer_shape(&mesh_shape, Vec2::new(12.0, 18.0), Some(0.5), 0.0);
            let egui::Shape::Mesh(sd_arc) = shifted_dimmed else {
                panic!("expected Mesh");
            };
            assert_eq!(
                sd_arc.calc_bounds(),
                mesh_arc.calc_bounds().translate(Vec2::new(12.0, 18.0))
            );
            assert_eq!(
                sd_arc.vertices[0].color,
                Color32::from_rgb(200, 100, 50).gamma_multiply(0.5)
            );

            // Repeated steady-hover paint_focused_plot_overlay must reuse FOCUSED_OVERLAY_CACHE.
            let h = chart.content_hash();
            let th = effective_chart_theme_on(&chart, false);
            let layout = compute_chart_layout_in_hashed(
                Some(&painter),
                rect,
                &chart,
                DateSystem::D1900,
                h,
                false,
            );
            let focus = SeriesFocus {
                target: HoverFocusTarget::PieSlice(1),
                t: 1.0,
            };
            paint_focused_plot_overlay(&painter, &layout, &chart, &th, DateSystem::D1900, h, false, focus);
            let ptr1 = FOCUSED_OVERLAY_CACHE.with(|cell| {
                cell.borrow()
                    .as_ref()
                    .map(|e| std::sync::Arc::as_ptr(&e.shapes) as *const egui::Shape as usize)
            });
            paint_focused_plot_overlay(&painter, &layout, &chart, &th, DateSystem::D1900, h, false, focus);
            let ptr2 = FOCUSED_OVERLAY_CACHE.with(|cell| {
                cell.borrow()
                    .as_ref()
                    .map(|e| std::sync::Arc::as_ptr(&e.shapes) as *const egui::Shape as usize)
            });
            assert!(ptr1.is_some() && ptr1 == ptr2, "steady focused overlay must reuse cached Arc<[Shape]>");

            // Switching focused slice must invalidate and rebuild the overlay cache.
            let focus2 = SeriesFocus {
                target: HoverFocusTarget::PieSlice(0),
                t: 1.0,
            };
            paint_focused_plot_overlay(&painter, &layout, &chart, &th, DateSystem::D1900, h, false, focus2);
            let ptr3 = FOCUSED_OVERLAY_CACHE.with(|cell| {
                cell.borrow()
                    .as_ref()
                    .map(|e| std::sync::Arc::as_ptr(&e.shapes) as *const egui::Shape as usize)
            });
            assert!(ptr3.is_some() && ptr3 != ptr2, "changing focused target must update overlay cache");
        });
    }

    #[test]
    fn plot_layers_cache_invalidates_when_dark_canvas_toggles_in_dark_theme() {
        let _env = crate::test_env::TestEnv::new("chart-plot-layers-dark-canvas");
        let prev_theme = crate::theme::current_theme();
        crate::theme::set_current_theme(crate::theme::AppTheme::Dark);

        let ctx = egui::Context::default();
        let rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(420.0, 260.0));
        let mut chart = Chart {
            uid: sheetcore::charts::ChartUid::next(),
            kind: ChartKind::Column,
            title: "Transparent Dark Paper".into(),
            series: vec![
                Series {
                    name: "Alpha".into(),
                    cats: vec!["Q1".into(), "Q2".into()],
                    vals: vec![120.0, 160.0],
                    ..Default::default()
                },
                Series {
                    name: "Beta".into(),
                    cats: vec!["Q1".into(), "Q2".into()],
                    vals: vec![90.0, 110.0],
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        chart.style.transparent_bg = true;
        chart.show_labels = true;

        let _ = ctx.run(Default::default(), |ctx| {
            let painter = ctx.layer_painter(egui::LayerId::new(
                egui::Order::Foreground,
                egui::Id::new("plot_layers_dark_canvas_test"),
            ));
            let h = chart.content_hash();
            let focus = SeriesFocus {
                target: HoverFocusTarget::Series(0),
                t: 1.0,
            };

            let layout_dark = compute_chart_layout_in_hashed(
                Some(&painter),
                rect,
                &chart,
                DateSystem::D1900,
                h,
                true,
            );
            let th_dark = effective_chart_theme_on(&chart, true);
            let layout_paper = compute_chart_layout_in_hashed(
                Some(&painter),
                rect,
                &chart,
                DateSystem::D1900,
                h,
                false,
            );
            let th_paper = effective_chart_theme_on(&chart, false);
            assert_ne!(
                th_dark.text_fg, th_paper.text_fg,
                "precondition: toggling paper_canvas_in_dark must change transparent chart text colors"
            );

            let c0 = read_counters();
            let layers_dark = get_or_build_plot_layers(
                &painter,
                &layout_dark,
                &chart,
                &th_dark,
                DateSystem::D1900,
                h,
                true,
            );
            let c1 = read_counters();
            assert_eq!(c1.plot_layer_builds, c0.plot_layer_builds + 1);

            // Same `dark_canvas = true` hits PLOT_LAYERS_CACHE.
            let layers_dark2 = get_or_build_plot_layers(
                &painter,
                &layout_dark,
                &chart,
                &th_dark,
                DateSystem::D1900,
                h,
                true,
            );
            assert!(std::sync::Arc::ptr_eq(&layers_dark, &layers_dark2));
            assert_eq!(read_counters().plot_layer_builds, c1.plot_layer_builds);

            // Toggling `paper_canvas_in_dark` (`dark_canvas: true -> false`) while `AppTheme::Dark`
            // stays unchanged must invalidate PLOT_LAYERS_CACHE and rebuild with paper colors.
            let layers_paper = get_or_build_plot_layers(
                &painter,
                &layout_paper,
                &chart,
                &th_paper,
                DateSystem::D1900,
                h,
                false,
            );
            let c2 = read_counters();
            assert_eq!(
                c2.plot_layer_builds,
                c1.plot_layer_builds + 1,
                "toggling dark_canvas in Dark theme must invalidate PlotLayersKey"
            );
            assert!(!std::sync::Arc::ptr_eq(&layers_dark, &layers_paper));

            // Focused overlay must also switch to the rebuilt paper-canvas layers.
            paint_focused_plot_overlay(
                &painter,
                &layout_dark,
                &chart,
                &th_dark,
                DateSystem::D1900,
                h,
                true,
                focus,
            );
            let overlay_dark_ptr = FOCUSED_OVERLAY_CACHE.with(|cell| {
                cell.borrow()
                    .as_ref()
                    .map(|e| std::sync::Arc::as_ptr(&e.shapes) as *const egui::Shape as usize)
            });
            paint_focused_plot_overlay(
                &painter,
                &layout_paper,
                &chart,
                &th_paper,
                DateSystem::D1900,
                h,
                false,
                focus,
            );
            let overlay_paper_ptr = FOCUSED_OVERLAY_CACHE.with(|cell| {
                cell.borrow()
                    .as_ref()
                    .map(|e| std::sync::Arc::as_ptr(&e.shapes) as *const egui::Shape as usize)
            });
            assert_ne!(
                overlay_dark_ptr, overlay_paper_ptr,
                "focused overlay must rebuild when dark_canvas changes"
            );
        });

        crate::theme::set_current_theme(prev_theme);
    }

    #[test]
    fn overlay_hover_reuses_cached_content_hash_across_mouse_moves() {
        OVERLAY_CONTENT_HASH_CACHE.with(|c| c.borrow_mut().clear());
        OVERLAY_HASH_STATS.with(|s| s.set((0, 0)));
        let ch = Chart {
            kind: ChartKind::Line,
            series: vec![Series {
                name: "S".into(),
                vals: (0..20_000).map(|i| i as f64).collect(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let ctx = egui::Context::default();
        let rect = Rect::from_min_size(Pos2::new(10.0, 10.0), Vec2::new(420.0, 260.0));
        let gen_key = (1u64, 2u64, 3u64, 4u64);
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            let p = ctx.layer_painter(egui::LayerId::background());
            for step in 0..10 {
                let ptr = Pos2::new(80.0 + step as f32 * 18.0, 120.0);
                let _ = paint_chart_interactive_overlay_for_surface_cached(
                    &p,
                    rect,
                    &ch,
                    Some(ptr),
                    None,
                    None,
                    false,
                    DateSystem::default(),
                    false,
                    Some(gen_key),
                );
            }
        });
        let (hits, misses) = OVERLAY_HASH_STATS.with(|s| s.get());
        assert_eq!(misses, 1, "content_hash must run only once when chart is unchanged");
        assert_eq!(hits, 9, "subsequent hover frames must hit cached content hash");
    }

    #[test]
    fn overlay_cache_invalidates_on_middle_hidden_categories_swap_above_4096() {
        OVERLAY_CONTENT_HASH_CACHE.with(|c| c.borrow_mut().clear());
        OVERLAY_HASH_STATS.with(|s| s.set((0, 0)));
        let mut ch = Chart {
            kind: ChartKind::Line,
            series: vec![Series {
                name: "S".into(),
                vals: (0..10_000).map(|i| i as f64).collect(),
                ..Default::default()
            }],
            hidden_categories: (0..10_000).step_by(2).collect(),
            ..Default::default()
        };
        let gen_key = (7u64, 8u64, 9u64, 10u64);
        let h1 = cached_overlay_content_hash(&ch, Some(gen_key));
        let h1_again = cached_overlay_content_hash(&ch, Some(gen_key));
        assert_eq!(h1, h1_again);
        assert_eq!(OVERLAY_HASH_STATS.with(|s| s.get()), (1, 1));

        // In-place middle swap preserving gen_key, len (5000), as_ptr, first (0), and last (9998).
        let ptr_before = ch.hidden_categories.as_ptr();
        ch.hidden_categories[2001] = 4003;
        assert_eq!(ch.hidden_categories.as_ptr(), ptr_before);
        let h2 = cached_overlay_content_hash(&ch, Some(gen_key));
        assert_ne!(
            h1, h2,
            "overlay content hash cache must invalidate on in-place middle hidden_categories swap"
        );
        assert_eq!(OVERLAY_HASH_STATS.with(|s| s.get()), (1, 2));
    }
}

#[cfg(test)]
mod m4x18;

#[cfg(test)]
mod m5p2c_q;
