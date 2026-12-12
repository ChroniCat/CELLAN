//! 出版级 GPU 交互图表渲染引擎（支持 22 种图表、8 套主题、回归趋势线、参考线、
//! 误差线、极值/增幅徽章、智能防撞标签、零延迟十字准线、富 Tooltip 与图例交互隔离）。

use eframe::egui::{self, Align2, Color32, FontId, Pos2, Rect, Sense, Stroke, Vec2};
use sheetcore::chart_engine::{
    box_whisker_is_category_grouped, chart_has_visible_data_labels, chart_label_capabilities,
    compose_data_label, compute_axis_scale, compute_axis_scale_with_headroom, compute_box_whisker,
    compute_error_bar_deltas, compute_funnel, compute_histogram, compute_insight_summary,
    compute_treemap, compute_trendline, compute_waterfall, effective_label_position,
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
fn effective_series_rgb(chart: &Chart, th: &ChartThemeSpec, idx: usize) -> [u8; 3] {
    if let Some(c) = chart.series.get(idx).and_then(|s| s.color) {
        return c;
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
        self.target == HoverFocusTarget::PieSlice(pi)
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
fn contrast_text_color(bg: Color32) -> Color32 {
    let lum = 0.299 * bg.r() as f32 + 0.587 * bg.g() as f32 + 0.114 * bg.b() as f32;
    if lum > 155.0 {
        Color32::from_rgb(15, 23, 42)
    } else {
        Color32::WHITE
    }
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
        let galley = cv.painter.layout_no_wrap(text, font_id, color);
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
/// - 在深色 / 高对比模式下，保留 `DarkBi` 原样不变，将所有 7 套浅色图表主题的卡片、
///   绘图区、网格、坐标轴、文本及过暗系列色优雅适配至深色画布；
/// - SVG / PDF / OOXML 导出与打印仍直接调用 `sheetcore::chart_engine::theme_spec`，
///   不受界面深色模式影响，确保导出出版纯净性。
pub(crate) fn effective_chart_theme_for_id(
    theme_id: ChartThemeId,
    transparent_bg: bool,
) -> ChartThemeSpec {
    let mut th = theme_spec(theme_id);
    let pal = crate::theme::palette();
    if pal.theme.is_dark() && !th.is_dark {
        let is_hc = pal.theme == crate::theme::AppTheme::HighContrast;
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
            th.grid = [96, 96, 96];
            th.minor_grid = [58, 58, 58];
            th.axis_line = [210, 210, 210];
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

fn effective_chart_theme(chart: &Chart) -> ChartThemeSpec {
    effective_chart_theme_for_id(chart.style.theme, chart.style.transparent_bg)
}

#[inline]
fn chart_title_font(ctx: Option<&egui::Context>) -> FontId {
    ctx.map_or_else(
        || FontId::proportional(14.5),
        |c| crate::ui_kit::ui_bold_in(c, 14.5),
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
        || FontId::proportional(10.0),
        |c| crate::ui_kit::medium_in(c, 10.0),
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

struct ChartCanvas<'a> {
    painter: &'a egui::Painter,
    shapes: Vec<egui::Shape>,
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
                self.shapes.extend(egui::Shape::dashed_line(&[a, b], stroke, 7.0, 3.5));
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
                self.shapes.extend(egui::Shape::dashed_line(pts, stroke, 7.0, 3.5));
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
        let galley = self.painter.layout_no_wrap(text.to_string(), font_id, color);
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

fn estimate_axis_label_widths(
    painter: Option<&egui::Painter>,
    chart: &Chart,
    sys: DateSystem,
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
            let bars = compute_waterfall(vis[0].1, &chart.analytics.waterfall_totals);
            let mut dmin = 0.0f64;
            let mut dmax = 0.0f64;
            for b in &bars {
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
            let bins = compute_histogram(
                vis[0].1,
                chart.analytics.hist_bins,
                chart.analytics.show_pareto_line,
            );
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
            let boxes = compute_box_whisker(chart);
            let mut lo = f64::INFINITY;
            let mut hi = f64::NEG_INFINITY;
            for b in &boxes {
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
            *scatter = scatter_scales(chart, &vis);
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
                    (0.0, 1.0)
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
                let (s1, s2, _) = compute_cartesian_scales(chart, &vis);
                (s1, s2)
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
    let ctx_opt = painter.map(|p| p.ctx());
    let mut inner = rect.shrink(10.0);
    let mut title_rect = None;
    if !chart.title.is_empty() {
        let title_font = chart_title_font(ctx_opt);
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
                p.layout_no_wrap(chart.subtitle.clone(), chart_subtitle_font(), Color32::WHITE)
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

    let th = effective_chart_theme(chart);
    let mut legend_items = Vec::new();
    let show_legend = chart.legend && !chart.series.is_empty() && !matches!(chart.kind, ChartKind::Unknown);
    if show_legend {
        let leg_font = chart_legend_font(ctx_opt);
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
            if let Some(s) = chart.series.iter().find(|s| !s.hidden).or_else(|| chart.series.first()) {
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
                        .map(|&(_, c)| rgb(c))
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
                for (i, st) in compute_funnel(s).into_iter().take(12).enumerate() {
                    raw_entries.push((
                        i,
                        st.label,
                        rgb(th.palette[i % th.palette.len()]),
                        false,
                        true,
                        LegendSwatch::Box,
                    ));
                }
            }
        } else if chart.kind == ChartKind::Treemap {
            if let Some(s) = chart.series.iter().find(|s| !s.hidden) {
                let mut items: Vec<(String, f64)> = s
                    .vals
                    .iter()
                    .enumerate()
                    .filter(|(_, v)| v.is_finite() && **v > 0.0)
                    .map(|(i, &v)| {
                        let lbl = s
                            .cats
                            .get(i)
                            .filter(|c| !c.is_empty())
                            .cloned()
                            .unwrap_or_else(|| format!("项 {}", i + 1));
                        (lbl, v)
                    })
                    .collect();
                items.sort_by(|a, b| b.1.total_cmp(&a.1));
                for (i, (lbl, _)) in items.into_iter().take(12).enumerate() {
                    raw_entries.push((
                        i,
                        lbl,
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
            for (i, b) in compute_box_whisker(chart).into_iter().take(12).enumerate() {
                raw_entries.push((
                    i,
                    b.label,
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

    let has_y2 = chart.has_secondary_axis()
        && matches!(
            chart.kind,
            ChartKind::Combo
                | ChartKind::Column
                | ChartKind::Line
                | ChartKind::Area
                | ChartKind::Scatter
                | ChartKind::Bubble
        );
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
        estimate_axis_label_widths(painter, chart, sys, &mut scatter)
    };
    let y_ax = chart.effective_y_axis();
    let left_pad = if non_axis {
        6.0
    } else if chart.kind.is_horizontal() {
        (left_lbl_w + 10.0).clamp(48.0, (inner.width() * 0.28).clamp(56.0, 128.0))
    } else if y_ax.hidden {
        10.0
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
        && !chart.kind.is_horizontal()
        && (!y_ax.title.is_empty() || (has_y2 && !chart.y2_axis.title.is_empty()));
    let top_pad = if has_top_y_title { 22.0 } else { 6.0 };
    let bottom_pad = if non_axis {
        6.0
    } else {
        22.0 + if chart.effective_x_axis().title.is_empty() {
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
    if rect.width() < 48.0 || rect.height() < 36.0 {
        return Vec::new();
    }
    let mut cv = ChartCanvas {
        painter,
        shapes: Vec::with_capacity(64),
    };
    if chart.rotation.rem_euclid(360 * 60_000) == 0 {
        paint_chart_into(&mut cv, rect, chart, sys);
        return cv.shapes;
    }
    let (local, rotation) = chart_local_rect(rect, chart);
    paint_chart_into(&mut cv, local, chart, sys);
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

fn paint_chart_into(cv: &mut ChartCanvas<'_>, rect: Rect, chart: &Chart, sys: DateSystem) {
    let th = effective_chart_theme(chart);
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
        cv.rect_stroke(rect, cr, Stroke::new(1.0_f32, rgb(th.border)), egui::StrokeKind::Inside);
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

    let layout = compute_chart_layout_in(Some(cv.painter), rect, chart, sys);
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
        let bw = (measure_text_w(Some(cv.painter), &txt, &badge_font) + 14.0).clamp(58.0, 118.0);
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
            truncate_to_width(Some(cv.painter), &chart.title, &title_font, max_title_w);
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
            &sub_font,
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
        cv.rect_filled(badge_r, 9.5, rgba(badge_col, 34));
        cv.rect_stroke(
            badge_r,
            9.5,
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

    match chart.kind {
        ChartKind::Pie | ChartKind::Doughnut => {
            paint_pie(cv, layout.inner, plot, chart, &th, sys, None, false)
        }
        ChartKind::Radar => paint_radar(cv, layout.inner, plot, chart, &th, sys, None, false),
        ChartKind::Waterfall => paint_waterfall(cv, layout.inner, plot, chart, &th, sys),
        ChartKind::Funnel => paint_funnel(cv, plot, chart, &th, sys),
        ChartKind::Treemap => paint_treemap(cv, plot, chart, &th, sys),
        ChartKind::Histogram => paint_histogram(cv, layout.inner, plot, chart, &th, sys),
        ChartKind::BoxWhisker => paint_box_whisker(cv, layout.inner, plot, chart, &th, sys),
        ChartKind::Scatter | ChartKind::Bubble => {
            paint_scatter_bubble(cv, &layout, chart, &th, sys, None, false)
        }
        _ => paint_cartesian(cv, layout.inner, plot, chart, &th, sys, None, false),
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
    let grid_stroke = Stroke::new(1.0_f32, rgb(th.grid));
    let minor_stroke = Stroke::new(0.6_f32, rgb(th.minor_grid));
    let axis_stroke = Stroke::new(1.1_f32, rgb(th.axis_line));
    let txt_c = rgb(th.muted_fg);

    for (idx, &t) in sc.ticks.iter().enumerate() {
        let y = plot.max.y - plot.height() * sc.norm(t);
        if y_ax.show_major_grid {
            cv.dashed_segment(
                Pos2::new(plot.min.x, y),
                Pos2::new(plot.max.x, y),
                grid_stroke,
                LineDash::Dot,
            );
        }
        if y_ax.show_minor_grid && idx + 1 < sc.ticks.len() {
            let mid_v = 0.5 * (t + sc.ticks[idx + 1]);
            let ym = plot.max.y - plot.height() * sc.norm(mid_v);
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
    cv.line_segment(
        [Pos2::new(plot.min.x, plot.max.y), Pos2::new(plot.max.x, plot.max.y)],
        axis_stroke,
    );
    cv.line_segment(
        [Pos2::new(plot.min.x, plot.min.y), Pos2::new(plot.min.x, plot.max.y)],
        axis_stroke,
    );
    if sc.min < 0.0 && sc.max > 0.0 {
        let zy = plot.max.y - plot.height() * sc.zero_norm();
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
    if !x_ax.title.is_empty() {
        cv.text(
            Pos2::new(plot.center().x, plot.max.y + 19.0),
            Align2::CENTER_TOP,
            &x_ax.title,
            axis_title_font.clone(),
            rgb(th.text_fg),
        );
    }
    if !y_ax.title.is_empty() {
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
    let font = FontId::proportional(10.0);
    let slot = plot.width() / n as f32;
    let count = cats.len().min(n);
    // 实测真实排版宽度（精准适配 CJK 宽字形与比例字体），按向上取整步长避免重叠
    let sample_stride = (count / 64).max(1);
    let mut max_raw_w = 0.0f32;
    let mut si = 0usize;
    while si < count {
        max_raw_w = max_raw_w.max(measure_text_w(Some(cv.painter), &cats[si], &font));
        si += sample_stride;
    }
    let min_gap = 8.0f32;
    let max_label_cap = (plot.width() * 0.32).clamp(48.0, 112.0);
    let effective_w = max_raw_w.min(max_label_cap).max(24.0);
    let step = ((effective_w + min_gap) / slot.max(1.0)).ceil().max(1.0) as usize;
    let avail_per_drawn = (slot * step as f32 - min_gap).max(24.0);
    let txt_c = rgb(th.text_fg);
    let mut last_right = f32::NEG_INFINITY;
    for (i, c) in cats.iter().enumerate().take(n) {
        if i % step != 0 {
            continue;
        }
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
        if actual_left < last_right + 4.0 {
            continue;
        }
        cv.text(
            Pos2::new(draw_x, plot.max.y + 4.0),
            Align2::CENTER_TOP,
            lbl,
            font.clone(),
            txt_c,
        );
        last_right = draw_x + lbl_w * 0.5;
    }
}

fn paint_reference_lines(
    cv: &mut ChartCanvas<'_>,
    plot: Rect,
    chart: &Chart,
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
        let c = rgb(rl.color);
        match res {
            ResolvedRefLine::Line { value, label } => {
                let y = plot.max.y - plot.height() * sc.norm(value);
                cv.dashed_segment(
                    Pos2::new(plot.min.x, y),
                    Pos2::new(plot.max.x, y),
                    Stroke::new(1.5_f32, c),
                    rl.dash,
                );
                let pill_pos = Pos2::new(plot.max.x - 4.0, (y - 3.0).max(plot.min.y + 11.0));
                cv.text(pill_pos, Align2::RIGHT_BOTTOM, label, FontId::proportional(10.0), c);
            }
            ResolvedRefLine::Band { low, high, label } => {
                let y1 = plot.max.y - plot.height() * sc.norm(high);
                let y2 = plot.max.y - plot.height() * sc.norm(low);
                let br = Rect::from_min_max(
                    Pos2::new(plot.min.x, y1.min(y2)),
                    Pos2::new(plot.max.x, y1.max(y2)),
                );
                cv.rect_filled(br, 0.0, rgba(rl.color, 26));
                cv.dashed_segment(
                    Pos2::new(br.min.x, br.min.y),
                    Pos2::new(br.max.x, br.min.y),
                    Stroke::new(1.0_f32, rgba(rl.color, 130)),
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

/// 像素桶包络降采样（first / min / max / last）：十万/百万点 O(N) 视觉零失真压缩
pub(crate) fn decimate_line_points(
    vals: &[f64],
    total_n: usize,
    lo: f64,
    hi: f64,
    plot: Rect,
) -> Vec<Pos2> {
    let len = vals.len();
    if len == 0 {
        return Vec::new();
    }
    let denom = total_n.max(len).max(1) as f32;
    let scale_x = total_n.max(1) as f32 / len as f32;
    let span = (hi - lo).max(1e-12);
    let x_of = |i: usize| -> f32 {
        (plot.min.x + plot.width() * (i as f32 + 0.5) / denom * scale_x)
            .clamp(plot.min.x, plot.max.x)
    };
    let y_of = |v: f64| -> f32 {
        let t = ((v - lo) / span).clamp(0.0, 1.0) as f32;
        plot.max.y - plot.height() * t
    };
    let max_buckets = (plot.width().ceil() as usize).clamp(64, 2048);
    if len <= max_buckets * 2 {
        let mut pts = Vec::with_capacity(len);
        for (i, &v) in vals.iter().enumerate() {
            if v.is_finite() {
                pts.push(Pos2::new(x_of(i), y_of(v)));
            }
        }
        return pts;
    }
    let mut pts = Vec::with_capacity(max_buckets * 4);
    for b in 0..max_buckets {
        let start = b * len / max_buckets;
        let end = ((b + 1) * len / max_buckets).min(len);
        if start >= end {
            continue;
        }
        let mut first_idx = None;
        let mut last_idx = start;
        let mut min_idx = start;
        let mut max_idx = start;
        let mut min_v = f64::INFINITY;
        let mut max_v = f64::NEG_INFINITY;
        for i in start..end {
            let v = vals[i];
            if !v.is_finite() {
                continue;
            }
            if first_idx.is_none() {
                first_idx = Some(i);
            }
            last_idx = i;
            if v < min_v {
                min_v = v;
                min_idx = i;
            }
            if v > max_v {
                max_v = v;
                max_idx = i;
            }
        }
        let Some(f_idx) = first_idx else { continue };
        pts.push(Pos2::new(x_of(f_idx), y_of(vals[f_idx])));
        let (a, z) = if min_idx <= max_idx {
            (min_idx, max_idx)
        } else {
            (max_idx, min_idx)
        };
        if a != f_idx && a != last_idx {
            pts.push(Pos2::new(x_of(a), y_of(vals[a])));
        }
        if z != a && z != f_idx && z != last_idx {
            pts.push(Pos2::new(x_of(z), y_of(vals[z])));
        }
        if last_idx != f_idx {
            pts.push(Pos2::new(x_of(last_idx), y_of(vals[last_idx])));
        }
    }
    pts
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
        (0.0, 1.0)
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
    if chart.has_secondary_axis() {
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
    focus: Option<SeriesFocus>,
    plot_only: bool,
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
    let (sc1, sc2, totals) = compute_cartesian_scales(chart, &vis);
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
            &sc1,
            &y1_cfg,
            &raw_y1_fmt,
            &totals,
            th,
            sys,
            focus,
            plot_only,
        );
        return;
    }

    let trans_focus_only = plot_only && chart.style.transparent_bg && focus.is_some();
    if !trans_focus_only {
        paint_plot_frame_and_y_grid(cv, inner, plot, chart, th, &sc1, &y1_cfg, sys, plot_only);
        if !plot_only {
            paint_category_labels(cv, plot, cats, n, th);
        }
        // 次 Y 轴（右侧）
        paint_secondary_axis(cv, inner, plot, chart, th, &sc2, sys, plot_only);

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
            paint_reference_lines(cv, plot, chart, &sc1, &sc2, &primary_vals, &secondary_vals);
        }
    }

    let xy = scatter_scales(chart, &vis);
    let caps = chart_label_capabilities(chart);
    let has_data_labels = chart_has_visible_data_labels(chart);
    let pos_code = effective_label_position(chart.kind, &chart.label_opts.position);
    let mut deferred_labels: Vec<(Pos2, Align2, String, Color32)> = Vec::new();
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
    let mut pos_acc = vec![0.0f64; n];
    let mut neg_acc = vec![0.0f64; n];
    let mut line_acc = vec![0.0f64; n];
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
                let sc = if s.secondary { &sc2 } else { &sc1 };
                if matches!(skind, ChartKind::Scatter | ChartKind::Bubble) {
                    if let Some((xsc, _, _, smax)) = &xy {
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
                            &mut deferred_labels,
                            focus,
                        );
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
                    // 百万点走降采样（含堆积/百分比堆积）；中小型数据集保留精确 Gap/Zero/Span 分段与平滑/阶梯控制
                    if s.vals.len() > max_buckets * 2 {
                        let pts = if skind.is_stacked() {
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
                            decimate_line_points(
                                &line_acc[..s.vals.len().min(n)],
                                n,
                                sc.min,
                                sc.max,
                                plot,
                            )
                        } else {
                            decimate_line_points(&s.vals, n, sc.min, sc.max, plot)
                        };
                        if !skip_draw_this_stacked {
                            if is_area && pts.len() >= 2 {
                                paint_area_mesh(cv, &pts, zero_y, col);
                            }
                            let lw =
                                (if s.line_width > 0.0 { s.line_width } else { 2.0 })
                                    + focus_lw_boost;
                            cv.dashed_polyline(&pts, Stroke::new(lw, col), s.dash);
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
                                            deferred_labels.push((lp, al, txt, lbl_text_fg));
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
                                            deferred_labels.push((lp, al, txt, lbl_text_fg));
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
                        let len = s.vals.len().min(n).max(1);
                        if skind.is_stacked() {
                            let bslot = plot.width() / max_buckets as f32;
                            let bw = bslot.max(1.0);
                            for b in 0..max_buckets {
                                let start = b * len / max_buckets;
                                let end = ((b + 1) * len / max_buckets).min(len);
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
                                                raw >= 0.0,
                                                true,
                                                pos_code,
                                                base_col,
                                                lbl_text_fg,
                                            );
                                            let fg = focus
                                                .map_or(fg, |f| f.apply_series_color(si, fg));
                                            deferred_labels.push((lp, al, txt, fg));
                                        }
                                    }
                                }
                            }
                        } else {
                            let b_pos =
                                bar_vis_indices.iter().position(|&k| k == vis_i).unwrap_or(0);
                            let b_cnt = bar_vis_indices.len().max(1);
                            let bslot = plot.width() / max_buckets as f32;
                            let bw = (bslot / b_cnt as f32).max(1.0);
                            for b in 0..max_buckets {
                                let start = b * len / max_buckets;
                                let end = ((b + 1) * len / max_buckets).min(len);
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
                                if has_data_labels && b % (max_buckets / 24).max(1) == 0 {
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
                                            peak >= 0.0,
                                            false,
                                            pos_code,
                                            base_col,
                                            lbl_text_fg,
                                        );
                                        let fg =
                                            focus.map_or(fg, |f| f.apply_series_color(si, fg));
                                        deferred_labels.push((lp, al, txt, fg));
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
                                        raw >= 0.0,
                                        skind.is_stacked(),
                                        pos_code,
                                        base_col,
                                        lbl_text_fg,
                                    );
                                    let fg = focus.map_or(fg, |f| f.apply_series_color(si, fg));
                                    deferred_labels.push((lp, al, txt, fg));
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
                    let eb_step = (n / max_buckets).max(1);
                    for (i, (&v, &d)) in s
                        .vals
                        .iter()
                        .zip(deltas.iter())
                        .enumerate()
                        .take(n)
                        .step_by(eb_step)
                    {
                        if !v.is_finite() || d <= 0.0 {
                            continue;
                        }
                        let cx = plot.min.x + (i as f32 + 0.5) * slot;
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
                            .map(|(i, &v)| (i as f64, v))
                            .collect();
                        if let Some(comp) = compute_trendline(&raw, tl) {
                            let base_tcol = tl.color.map(rgb).unwrap_or(base_col);
                            let tcol =
                                focus.map_or(base_tcol, |f| f.apply_series_color(si, base_tcol));
                            let tpts: Vec<Pos2> = comp
                                .points
                                .iter()
                                .map(|&(tx, ty)| {
                                    let sx = (plot.min.x
                                        + ((tx + 0.5) as f32 / n as f32) * plot.width())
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
            }
        }
    }

    if !deferred_labels.is_empty() {
        let mut placer = LabelPlacer::new(96);
        let bounds = if plot_only { plot } else { inner.union(plot) };
        for (lp, al, txt, fg) in deferred_labels {
            placer.try_place_text(cv, lp, al, txt, label_font.clone(), fg, bounds, 1.5);
        }
    }

    // 极值自动高亮（针对首个可见系列标出 Max / Min 气泡）
    if !plot_only
        && chart.analytics.highlight_extrema
        && let Some(&(si, s)) = vis.first()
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
        let sc = if s.secondary { &sc2 } else { &sc1 };
        let _col = series_color_in(chart, th, si);
        let extrema_font = chart_emphasis_small_font(Some(cv.painter.ctx()));
        for (tag, item, badge_c) in [
            ("高", best_max, th.pos_color),
            ("低", best_min, th.neg_color),
        ] {
            if let Some((idx, v)) = item {
                let p = Pos2::new(
                    plot.min.x + (idx as f32 + 0.5) * slot,
                    plot.max.y - plot.height() * sc.norm(v),
                );
                cv.circle_filled(p, 4.5, rgb(badge_c));
                cv.circle_stroke(p, 4.5, Stroke::new(1.5_f32, rgb(th.bg)));
                cv.text(
                    Pos2::new(p.x, (p.y - 7.0).max(plot.min.y + 10.0)),
                    Align2::CENTER_BOTTOM,
                    format!("{tag}: {}", format_chart_number(v, &y1_cfg.num_fmt, sys)),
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
) {
    let trans_focus_only = plot_only && chart.style.transparent_bg && focus.is_some();
    let tick_font = FontId::proportional(10.0);
    if !trans_focus_only {
        if !chart.style.transparent_bg {
            cv.rect_filled(plot, 2.0, rgb(th.plot_bg));
        }
        let mut last_tick_right = f32::NEG_INFINITY;
        for &t in &sc.ticks {
            let x = plot.min.x + plot.width() * sc.norm(t);
            cv.dashed_segment(
                Pos2::new(x, plot.min.y),
                Pos2::new(x, plot.max.y),
                Stroke::new(1.0_f32, rgb(th.grid)),
                LineDash::Dot,
            );
            if !plot_only {
                let lbl = format_chart_number(t, &y_ax.num_fmt, sys);
                let lw = measure_text_w(Some(cv.painter), &lbl, &tick_font);
                if x - lw * 0.5 >= last_tick_right + 4.0 {
                    cv.text(
                        Pos2::new(x, plot.max.y + 4.0),
                        Align2::CENTER_TOP,
                        lbl,
                        tick_font.clone(),
                        rgb(th.muted_fg),
                    );
                    last_tick_right = x + lw * 0.5;
                }
            }
        }
        cv.line_segment(
            [Pos2::new(plot.min.x, plot.min.y), Pos2::new(plot.min.x, plot.max.y)],
            Stroke::new(1.1_f32, rgb(th.axis_line)),
        );
        cv.line_segment(
            [Pos2::new(plot.min.x, plot.max.y), Pos2::new(plot.max.x, plot.max.y)],
            Stroke::new(1.1_f32, rgb(th.axis_line)),
        );
        if sc.min < 0.0 && sc.max > 0.0 {
            let zx = plot.min.x + plot.width() * sc.zero_norm();
            cv.line_segment(
                [Pos2::new(zx, plot.min.y), Pos2::new(zx, plot.max.y)],
                Stroke::new(1.1_f32, rgb(th.axis_line)),
            );
        }
        if !plot_only {
            let x_ax = chart.effective_x_axis();
            if !x_ax.title.is_empty() {
                cv.text(
                    Pos2::new(plot.center().x, plot.max.y + 19.0),
                    Align2::CENTER_TOP,
                    &x_ax.title,
                    chart_axis_title_font(Some(cv.painter.ctx())),
                    rgb(th.text_fg),
                );
            }
        }
    }
    let zero_x = plot.min.x + plot.width() * sc.zero_norm();
    let row_slot = plot.height() / n.max(1) as f32;
    if !plot_only {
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
    let mut deferred_labels: Vec<(Pos2, Align2, String, Color32)> = Vec::new();
    let gap_frac = (chart.style.gap_width as f32 / 100.0).clamp(0.2, 3.0);
    let group_fill = (1.0 / (1.0 + gap_frac * 0.35)).clamp(0.45, 0.86);
    let max_h_buckets = (plot.height().ceil() as usize).clamp(64, 2048);
    if n > max_h_buckets * 2 {
        let mut pos_acc = if stacked { vec![0.0f64; n] } else { Vec::new() };
        let mut neg_acc = if stacked { vec![0.0f64; n] } else { Vec::new() };
        let bslot = plot.height() / max_h_buckets as f32;
        for (vi, &(si, s)) in vis.iter().enumerate() {
            let is_dimmed = focus.is_some_and(|f| !f.is_focused_series(si));
            let skip_draw_this = trans_focus_only && is_dimmed;
            let base_col = series_color_in(chart, th, si);
            let col = focus.map_or(base_col, |f| f.apply_series_color(si, base_col));
            let lbl_text_fg = focus.map_or(rgb(th.text_fg), |f| {
                f.apply_series_color(si, rgb(th.text_fg))
            });
            let val_fmt = chart_value_label_fmt(chart, s, raw_y1_fmt);
            let ser_name = series_label_name(s, si);
            let len = s.vals.len().min(n).max(1);
            let mut mesh = egui::Mesh::default();
            for b in 0..max_h_buckets {
                let start = b * len / max_h_buckets;
                let end = ((b + 1) * len / max_h_buckets).min(len);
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
                        if has_data_labels && b % (max_h_buckets / 20).max(1) == 0 {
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
                                    raw >= 0.0,
                                    true,
                                    pos_code,
                                    base_col,
                                    lbl_text_fg,
                                );
                                let fg = focus.map_or(fg, |f| f.apply_series_color(si, fg));
                                deferred_labels.push((lp, al, txt, fg));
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
                    let bh = (bslot / vis.len().max(1) as f32).max(1.0);
                    let y = plot.min.y + bslot * b as f32 + bh * vi as f32;
                    let vx = plot.min.x + plot.width() * sc.norm(peak);
                    let bar_r = Rect::from_min_max(
                        Pos2::new(zero_x.min(vx), y),
                        Pos2::new(zero_x.max(vx).max(zero_x.min(vx) + 1.0), y + bh),
                    );
                    mesh.add_colored_rect(bar_r, col);
                    if has_data_labels && b % (max_h_buckets / 20).max(1) == 0 {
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
                                peak >= 0.0,
                                false,
                                pos_code,
                                base_col,
                                lbl_text_fg,
                            );
                            let fg = focus.map_or(fg, |f| f.apply_series_color(si, fg));
                            deferred_labels.push((lp, al, txt, fg));
                        }
                    }
                }
            }
            if !mesh.is_empty() {
                cv.add(egui::Shape::mesh(mesh));
            }
        }
        if !deferred_labels.is_empty() {
            let mut placer = LabelPlacer::new(64);
            let bounds = if plot_only { plot } else { inner.union(plot) };
            for (lp, al, txt, fg) in deferred_labels {
                placer.try_place_text(cv, lp, al, txt, tick_font.clone(), fg, bounds, 1.5);
            }
        }
        return;
    }
    let mut pos_acc = vec![0.0f64; n];
    let mut neg_acc = vec![0.0f64; n];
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
                            raw >= 0.0,
                            stacked,
                            pos_code,
                            base_col,
                            lbl_text_fg,
                        );
                        let fg = focus.map_or(fg, |f| f.apply_series_color(si, fg));
                        deferred_labels.push((lp, al, txt, fg));
                    }
                }
            }
        }
    }
    if !deferred_labels.is_empty() {
        let mut placer = LabelPlacer::new(96);
        let bounds = if plot_only { plot } else { inner.union(plot) };
        for (lp, al, txt, fg) in deferred_labels {
            placer.try_place_text(cv, lp, al, txt, tick_font.clone(), fg, bounds, 1.5);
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
) {
    let Some(s) = chart.series.iter().find(|s| !s.hidden) else {
        return;
    };
    let bars = compute_waterfall(s, &chart.analytics.waterfall_totals);
    if bars.is_empty() {
        return;
    }
    let mut dmin = 0.0f64;
    let mut dmax = 0.0f64;
    for b in &bars {
        dmin = dmin.min(b.y_start).min(b.y_end);
        dmax = dmax.max(b.y_start).max(b.y_end);
    }
    let y_ax = chart.effective_y_axis();
    let sc = compute_axis_scale(dmin, dmax, &y_ax, true, 5);
    paint_plot_frame_and_y_grid(cv, inner, plot, chart, th, &sc, &y_ax, sys, false);
    let cats: Vec<String> = bars.iter().map(|b| b.label.clone()).collect();
    paint_category_labels(cv, plot, &cats, bars.len(), th);

    let slot = plot.width() / bars.len() as f32;
    let bw = (slot * 0.62).max(4.0);
    let caps = chart_label_capabilities(chart);
    let has_data_labels = chart_has_visible_data_labels(chart);
    let pos_code = effective_label_position(chart.kind, &chart.label_opts.position);
    let val_fmt = chart_value_label_fmt(chart, s, &y_ax.num_fmt);
    let ser_name = series_label_name(s, 0);
    let mut placer = LabelPlacer::new(64);
    let bounds = inner.union(plot);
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
) {
    let Some(s) = chart.series.iter().find(|s| !s.hidden) else {
        return;
    };
    let stages = compute_funnel(s);
    if stages.is_empty() {
        return;
    }
    let n = stages.len();
    let row_h = (plot.height() / n as f32).min(46.0);
    let y0 = plot.min.y + (plot.height() - row_h * n as f32) * 0.5;
    let cx = plot.center().x;
    let max_w = plot.width() * 0.68;
    let y_fmt = chart.effective_y_axis().num_fmt;
    let val_fmt = chart_value_label_fmt(chart, s, &y_fmt);
    let caps = chart_label_capabilities(chart);
    let has_data_labels = chart_has_visible_data_labels(chart);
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
                let font = FontId::proportional(10.5);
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
) {
    let Some(s) = chart.series.iter().find(|s| !s.hidden) else {
        return;
    };
    let tiles = compute_treemap(s, plot.min.x, plot.min.y, plot.width(), plot.height());
    let y_fmt = chart.effective_y_axis().num_fmt;
    let val_fmt = chart_value_label_fmt(chart, s, &y_fmt);
    let caps = chart_label_capabilities(chart);
    let has_data_labels = chart_has_visible_data_labels(chart);
    let pos_code = effective_label_position(chart.kind, &chart.label_opts.position);
    let ser_name = series_label_name(s, 0);
    for (i, t) in tiles.iter().enumerate() {
        let r = Rect::from_min_size(Pos2::new(t.x, t.y), Vec2::new(t.w, t.h)).shrink(1.0);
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
) {
    let Some(s) = chart.series.iter().find(|s| !s.hidden) else {
        return;
    };
    let bins = compute_histogram(s, chart.analytics.hist_bins, chart.analytics.show_pareto_line);
    if bins.is_empty() {
        return;
    }
    let max_c = bins.iter().map(|b| b.count).max().unwrap_or(1) as f64;
    let total_c = bins.iter().map(|b| b.count).sum::<usize>().max(1) as f64;
    let y_ax = chart.effective_y_axis();
    let sc = compute_axis_scale(0.0, max_c, &y_ax, true, 5);
    paint_plot_frame_and_y_grid(cv, inner, plot, chart, th, &sc, &y_ax, sys, false);
    let cats: Vec<String> = bins.iter().map(|b| b.label.clone()).collect();
    paint_category_labels(cv, plot, &cats, bins.len(), th);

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
    for (i, b) in bins.iter().enumerate() {
        let bx = plot.min.x + i as f32 * slot + 1.5;
        let bw = (slot - 3.0).max(2.0);
        let vy = plot.max.y - plot.height() * sc.norm(b.count as f64);
        let r = Rect::from_min_max(Pos2::new(bx, vy), Pos2::new(bx + bw, plot.max.y));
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
                let (lp, al, fg) = vertical_bar_label_anchor(r, true, false, pos_code, col, rgb(th.text_fg));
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
) {
    let boxes = compute_box_whisker(chart);
    if boxes.is_empty() {
        return;
    }
    let mut lo = f64::INFINITY;
    let mut hi = f64::NEG_INFINITY;
    for b in &boxes {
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
    let cats: Vec<String> = boxes.iter().map(|b| b.label.clone()).collect();
    paint_category_labels(cv, plot, &cats, boxes.len(), th);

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
        let col = rgb(th.palette[i % th.palette.len()]);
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
        for &ov in &b.outliers {
            cv.circle_filled(Pos2::new(cx, y_of(ov)), 3.0, col);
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
    let has_x = series.xv.len() == series.vals.len();
    series.vals.iter().enumerate().filter_map(move |(i, &y)| {
        let x = if has_x { series.xv[i] } else { (i + 1) as f64 };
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
        let mut last_tick_right = f32::NEG_INFINITY;
        for &tx in &xsc.ticks {
            let x = plot.min.x + plot.width() * xsc.norm(tx);
            if x_ax.show_major_grid {
                cv.dashed_segment(
                    Pos2::new(x, plot.min.y),
                    Pos2::new(x, plot.max.y),
                    Stroke::new(1.0_f32, rgb(th.grid)),
                    LineDash::Dot,
                );
            }
            if !plot_only {
                let lbl = format_chart_number(tx, &x_ax.num_fmt, sys);
                let lw = measure_text_w(Some(cv.painter), &lbl, &tick_font);
                if x - lw * 0.5 >= last_tick_right + 4.0 {
                    cv.text(
                        Pos2::new(x, plot.max.y + 4.0),
                        Align2::CENTER_TOP,
                        lbl,
                        tick_font.clone(),
                        rgb(th.muted_fg),
                    );
                    last_tick_right = x + lw * 0.5;
                }
            }
        }
    }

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
            let yscale = if s.secondary { y2sc } else { ysc };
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
                &mut deferred_labels,
                focus,
            );
        }
    }
    if !deferred_labels.is_empty() {
        let mut placer = LabelPlacer::new(96);
        let bounds = if plot_only { plot } else { inner.union(plot) };
        for (lp, al, txt, fg) in deferred_labels {
            placer.try_place_text(cv, lp, al, txt, tick_font.clone(), fg, bounds, 1.5);
        }
    }
}

const DENSE_XY_THRESHOLD: usize = 2_000;

/// Four bounded slots for the fully faded-in overlay. Changing focus, axes,
/// data, marker or plot geometry immediately invalidates a slot. Keep exact
/// coordinates because edits may replace values in place without moving a Vec.
#[derive(PartialEq)]
struct ScatterBatchKey {
    plot: Rect,
    axes: [(f64, f64, Option<f64>, bool); 2],
    color: Color32,
    focused: bool,
    marker: MarkerStyle,
}

struct ScatterBatch {
    key: ScatterBatchKey,
    x: Vec<f64>,
    y: Vec<f64>,
    mesh: std::sync::Arc<egui::Mesh>,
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
    let cache_slot = (batch_markers && !need_trend && !has_data_labels
        && si < 4 && s.vals.len() <= 65_536 && s.xv.len() <= 65_536
        && focus.is_some_and(|f| f.t >= 1.0))
        .then(|| {
            let axis = |a: &AxisScale| (a.min, a.max, a.log_base, a.reverse);
            (egui::Id::new(("scatter_focused_batch", si)), ScatterBatchKey {
                plot,
                axes: [axis(xsc), axis(ysc)],
                color: col,
                focused: is_focused,
                marker: marker_style,
            })
        });
    if let Some((id, key)) = &cache_slot
        && let Some(batch) = cv.painter.ctx().data(|d| d.get_temp::<std::sync::Arc<ScatterBatch>>(*id))
        && batch.key == *key && batch.x == s.xv && batch.y == s.vals
    {
        cv.add(egui::Shape::Mesh(batch.mesh.clone()));
        return;
    }
    let mut seen_bits = if dedup_grid {
        vec![0u64; (gw * gh).div_ceil(64)]
    } else {
        Vec::new()
    };
    let mut marker_batch = batch_markers
        .then(|| {
            let mut mesh = egui::Mesh::with_texture(dense_marker_texture(cv.painter.ctx(), marker_style));
            // A large source may occupy only a few buckets.
            let capacity = s.vals.len().min(gw * gh).min(4096);
            mesh.vertices.reserve(capacity * 4);
            mesh.indices.reserve(capacity * 6);
            mesh
        });
    for (i, x, y) in xy_points(s) {
        if need_trend {
            raw_xy.push((x, y));
        }
        let px = plot.min.x + plot.width() * xsc.norm(x);
        let py = plot.max.y - plot.height() * ysc.norm(y);
        if dedup_grid {
            let gx = (((px - plot.min.x) * 0.5).floor() as isize).clamp(0, gw as isize - 1) as usize;
            let gy = (((py - plot.min.y) * 0.5).floor() as isize).clamp(0, gh as isize - 1) as usize;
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
                key, x: s.xv.clone(), y: s.vals.clone(), mesh: mesh.clone(),
            });
            cv.painter.ctx().data_mut(|d| d.insert_temp(id, batch));
        }
        cv.add(egui::Shape::Mesh(mesh));
    }
    for tl in &s.trendlines {
        if let Some(comp) = compute_trendline(&raw_xy, tl) {
            let base_tcol = tl.color.map(rgb).unwrap_or(base_col);
            let tcol = focus.map_or(base_tcol, |f| f.apply_series_color(si, base_tcol));
            let tpts: Vec<Pos2> = comp
                .points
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
    focus: Option<SeriesFocus>,
    plot_only: bool,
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
    let max_v = vis
        .iter()
        .flat_map(|(_, s)| s.vals.iter().copied())
        .filter(|v| v.is_finite())
        .fold(0.0f64, f64::max)
        .max(1e-9);
    let center = plot.center();
    let radius = plot.width().min(plot.height()) * 0.37;
    let trans_focus_only = plot_only && chart.style.transparent_bg && focus.is_some();
    let cats: &[String] = vis.first().map(|(_, s)| s.cats.as_slice()).unwrap_or(&[]);
    if !trans_focus_only {
        if plot_only && !chart.style.transparent_bg {
            cv.circle_filled(center, radius + 4.5, rgb(th.bg));
        }
        let web = Stroke::new(0.8_f32, rgb(th.grid));
        for ring in 1..=4 {
            let r = radius * ring as f32 / 4.0;
            let mut pts = Vec::with_capacity(n + 1);
            for k in 0..=n {
                let a = -std::f32::consts::FRAC_PI_2
                    + std::f32::consts::TAU * (k % n) as f32 / n as f32;
                pts.push(Pos2::new(center.x + r * a.cos(), center.y + r * a.sin()));
            }
            cv.add(egui::Shape::line(pts, web));
        }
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
            let base_col = series_color_in(chart, th, si);
            let col = focus.map_or(base_col, |f| f.apply_series_color(si, base_col));
            let lbl_text_fg = focus.map_or(rgb(th.text_fg), |f| {
                f.apply_series_color(si, rgb(th.text_fg))
            });
            let ser_name = series_label_name(s, si);
            let val_fmt = chart_value_label_fmt(chart, s, &raw_y1_fmt);
            let mut pts = Vec::with_capacity(n);
            for k in 0..n {
                let v = s.vals.get(k).copied().unwrap_or(0.0);
                let frac = if v.is_finite() {
                    (v / max_v).clamp(0.0, 1.0) as f32
                } else {
                    0.0
                };
                let a = -std::f32::consts::FRAC_PI_2 + std::f32::consts::TAU * k as f32 / n as f32;
                let p = Pos2::new(
                    center.x + radius * frac * a.cos(),
                    center.y + radius * frac * a.sin(),
                );
                pts.push(p);
                if has_data_labels && v.is_finite() && !plot_only {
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
            let alpha = if chart.radar_style == "filled" { 90 } else { 28 };
            if pts.len() >= 3 {
                let fill = col.gamma_multiply(alpha as f32 / 255.0);
                let mut mesh = egui::Mesh::default();
                let uv = egui::epaint::WHITE_UV;
                mesh.vertices.push(egui::epaint::Vertex { pos: center, uv, color: fill });
                for &p in &pts {
                    mesh.vertices.push(egui::epaint::Vertex { pos: p, uv, color: fill });
                }
                for k in 0..pts.len() {
                    mesh.indices.extend_from_slice(&[
                        0,
                        (k + 1) as u32,
                        ((k + 1) % pts.len() + 1) as u32,
                    ]);
                }
                cv.add(egui::Shape::mesh(mesh));
            }
            if pts.len() >= 2 {
                let mut closed = pts.clone();
                closed.push(pts[0]);
                let lw = if is_focused {
                    2.0 + 0.65 * focus.map_or(0.0, |f| f.t)
                } else {
                    2.0
                };
                cv.add(egui::Shape::line(closed, Stroke::new(lw, col)));
            }
            if chart.radar_style != "filled" {
                let mrad = if is_focused { 3.3 } else { 2.8 };
                for &p in &pts {
                    cv.marker(p, mrad, MarkerStyle::Circle, col, rgb(th.bg));
                }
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
) {
    let rings: Vec<(usize, &sheetcore::charts::Series)> = if chart.kind == ChartKind::Doughnut {
        let vis: Vec<_> = chart
            .series
            .iter()
            .enumerate()
            .filter(|(_, s)| !s.hidden)
            .collect();
        if vis.is_empty() {
            chart.series.first().map(|s| (0, s)).into_iter().collect()
        } else {
            vis
        }
    } else {
        chart
            .series
            .iter()
            .enumerate()
            .find(|(_, s)| !s.hidden)
            .or_else(|| chart.series.first().map(|s| (0, s)))
            .into_iter()
            .collect()
    };
    if rings.is_empty() {
        return;
    }
    let caps = chart_label_capabilities(chart);
    let any_label = chart_has_visible_data_labels(chart);
    let pos_code = effective_label_position(chart.kind, &chart.label_opts.position);
    let show_callout = pie_labels_use_callout(chart);
    let inside_slice = any_label && !show_callout;
    let radius = plot.width().min(plot.height()) * if show_callout { 0.32_f32 } else { 0.42_f32 };
    let center = plot.center();
    let base_start = -std::f32::consts::FRAC_PI_2
        + (chart.style.first_slice_ang as f32).to_radians();
    let inner = if chart.kind == ChartKind::Doughnut {
        radius * (chart.style.hole_size.clamp(15, 86) as f32 / 100.0_f32)
    } else {
        0.0_f32
    };
    let ring_count = rings.len();
    let ring_step = if ring_count > 1 {
        ((radius - inner) / ring_count as f32).max(2.0_f32)
    } else {
        radius - inner
    };
    let mut mesh = egui::Mesh::default();
    let mut callout_inputs = Vec::new();
    let mut inside_labels: Vec<(Pos2, String, Color32)> = Vec::new();
    let exp_px = if ring_count == 1 {
        radius * (chart.style.pie_explosion as f32 / 100.0_f32) * 0.32_f32
    } else {
        0.0_f32
    };
    let trans_focus_only = plot_only && chart.style.transparent_bg && focus.is_some();
    if plot_only && !chart.style.transparent_bg {
        cv.circle_filled(center, radius + exp_px + 1.5, rgb(th.bg));
    }
    let raw_y_fmt = chart.effective_y_axis().num_fmt;
    let mut dividers: Vec<(Pos2, f32, f32, f32)> = Vec::new();
    let mut outer_total = 0.0_f64;

    for (ri, &(si, s)) in rings.iter().enumerate() {
        let vals = &s.vals;
        let total: f64 = vals.iter().copied().filter(|v| v.is_finite() && *v > 0.0).sum();
        if total <= 0.0 {
            continue;
        }
        let is_outer = ri + 1 == ring_count;
        if is_outer {
            outer_total = total;
        }
        let r_in = if ring_count > 1 {
            inner + ri as f32 * ring_step
        } else {
            inner
        };
        let r_out = if ring_count > 1 {
            let gap = if is_outer { 0.0_f32 } else { 1.5_f32 };
            (inner + (ri + 1) as f32 * ring_step - gap).max(r_in + 1.0_f32)
        } else {
            radius
        };
        let ser_name = series_label_name(s, si);
        let val_fmt = chart_value_label_fmt(chart, s, &raw_y_fmt);
        let mut start = base_start;
        let mut rem_sweep = 0.0_f32;
        let mut ring_div_count = 0usize;
        for (i, &v) in vals.iter().enumerate() {
            if !v.is_finite() || v <= 0.0 {
                continue;
            }
            let sweep = (v / total) as f32 * std::f32::consts::TAU;
            if sweep < 0.004_f32 && vals.len() > 360 {
                rem_sweep += sweep;
                continue;
            }
            let mid = start + sweep * 0.5_f32;
            let scenter = Pos2::new(center.x + exp_px * mid.cos(), center.y + exp_px * mid.sin());
            let base_color = s
                .point_colors
                .iter()
                .find(|&&(pi, _)| pi == i)
                .map(|&(_, c)| rgb(c))
                .unwrap_or_else(|| rgb(th.palette[i % th.palette.len()]));
            let is_dimmed = focus.is_some_and(|f| !f.is_focused_slice(i));
            let color = focus.map_or(base_color, |f| f.apply_slice_color(i, base_color));
            if !(trans_focus_only && is_dimmed) {
                add_annular_slice(&mut mesh, scenter, r_in, r_out, start, sweep, color);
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
                        let fg = focus.map_or(fg, |f| f.apply_slice_color(i, fg));
                        inside_labels.push((lp, txt, fg));
                    }
                }
            }
            start += sweep;
        }
        if rem_sweep > 0.001_f32 && !trans_focus_only {
            let rem_col = focus.map_or(rgb(th.muted_fg), |f| {
                rgb(th.muted_fg).gamma_multiply(f.dim_factor())
            });
            add_annular_slice(&mut mesh, center, r_in, r_out, start, rem_sweep, rem_col);
        }
        if ring_div_count <= 1 {
            dividers.truncate(dividers.len().saturating_sub(ring_div_count));
        }
    }
    if mesh.is_empty() {
        return;
    }
    cv.add(egui::Shape::mesh(mesh));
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
    let lbl_font = FontId::proportional(10.0_f32);
    if !inside_labels.is_empty() {
        let mut placer = LabelPlacer::new(48);
        let bounds = inner_bounds.union(plot);
        for (lp, txt, fg) in inside_labels {
            placer.try_place_text(cv, lp, Align2::CENTER_CENTER, txt, lbl_font.clone(), fg, bounds, 1.5);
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
    }
}

// =============================================================================
// 实时交互层：零延迟十字准线、高亮光环、富 Tooltip、可点击图例、悬浮快捷操作条
// =============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChartQuickAction {
    CycleTheme,
    SwitchRowCol,
    ToggleLabels,
    ToggleTrendline,
    OpenStudio,
    ExportSvg,
    CopyPicture,
    Rotate,
    BringToFront,
    SendToBack,
    Duplicate,
    Delete,
}

#[derive(Clone, Debug, Default)]
pub struct ChartInteractionOut {
    pub toggled_legend_series: Option<usize>,
    pub isolated_legend_series: Option<usize>,
    pub quick_action: Option<ChartQuickAction>,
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
    let mut bar_hovered = false;
    let mut bar_action = None;
    if selected && rect.width() >= 60.0 && rect.height() >= 45.0 && !matches!(chart.kind, ChartKind::Unknown) {
        (bar_hovered, bar_action) =
            paint_chart_quick_bar(painter, rect, chart, pointer_pos, clicked_pos);
    }
    let suppress_tooltip = bar_hovered || bar_action.is_some();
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
    }
    result
}

/// 选中态悬浮快捷操作条：置于图表顶部外沿（不遮挡标题与柱顶），顶部不足时自动翻至底部外沿，
/// 使用独立中间层 `Area` 确保图表外沿按钮可稳定悬停与点击且不穿透底层单元格。
fn paint_chart_quick_bar(
    painter: &egui::Painter,
    rect: Rect,
    chart: &Chart,
    pointer_pos: Option<Pos2>,
    clicked_pos: Option<Pos2>,
) -> (bool, Option<ChartQuickAction>) {
    let pills: &[(&str, ChartQuickAction)] = &[
        ("主题", ChartQuickAction::CycleTheme),
        ("行列", ChartQuickAction::SwitchRowCol),
        ("标签", ChartQuickAction::ToggleLabels),
        ("趋势", ChartQuickAction::ToggleTrendline),
        ("设计", ChartQuickAction::OpenStudio),
        ("图片", ChartQuickAction::CopyPicture),
        ("旋转", ChartQuickAction::Rotate),
        ("置顶", ChartQuickAction::BringToFront),
        ("置底", ChartQuickAction::SendToBack),
        ("SVG", ChartQuickAction::ExportSvg),
        ("复制", ChartQuickAction::Duplicate),
        ("删除", ChartQuickAction::Delete),
    ];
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
    let has_clip_x = clip.left().is_finite() && clip.right().is_finite() && clip.width() > 60.0;
    let has_clip_y = clip.top().is_finite() && clip.bottom().is_finite() && clip.height() > 40.0;
    let max_bar_w = if has_clip_x {
        total_w
            .min(rect.width().max(260.0))
            .min((clip.width() - 8.0).max(120.0))
    } else {
        total_w.min(rect.width().max(260.0))
    };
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
    let preferred_top = rect.min.y - bar_h - 4.0;
    let bar_y = if !has_clip_y || preferred_top >= clip.top() + 2.0 {
        preferred_top
    } else {
        let below = rect.max.y + 4.0;
        if below + bar_h <= clip.bottom() - 2.0 {
            below
        } else {
            (rect.min.y + 4.0).clamp(
                clip.top() + 2.0,
                (clip.bottom() - bar_h - 2.0).max(clip.top() + 2.0),
            )
        }
    };
    let raw_x = rect.max.x - bar_width;
    let bar_x = if has_clip_x {
        raw_x.clamp(
            clip.left() + 2.0,
            (clip.right() - bar_width - 2.0).max(clip.left() + 2.0),
        )
    } else {
        raw_x
    };
    let bar_pos = Pos2::new(bar_x, bar_y);

    let mut hovered = false;
    let mut action: Option<ChartQuickAction> = None;
    egui::Area::new(egui::Id::new(("chart_quick_bar", chart.uid.raw())))
        .order(egui::Order::Middle)
        .fixed_pos(bar_pos)
        .interactable(true)
        .show(painter.ctx(), |ui| {
            let (bar_r, bg_resp) =
                ui.allocate_exact_size(Vec2::new(bar_width, bar_h), Sense::hover());
            if bg_resp.hovered() {
                hovered = true;
            }
            let p = ui.painter();
            let pal = crate::theme::palette();
            let qshadow = crate::ui_kit::card_shadow(pal, 10, 3);
            if qshadow != egui::epaint::Shadow::NONE {
                p.add(qshadow.as_shape(bar_r, 6.0));
            }
            p.rect_filled(bar_r, 6.0, Color32::from_rgba_unmultiplied(24, 34, 52, 236));
            p.rect_stroke(
                bar_r,
                6.0,
                Stroke::new(1.0_f32, Color32::from_rgb(70, 92, 128)),
                egui::StrokeKind::Inside,
            );
            let labels_active = chart_has_visible_data_labels(chart);
            let trend_active = chart.series.iter().any(|s| !s.trendlines.is_empty());
            for (&(lbl, act), (off, width)) in pills.iter().zip(positions) {
                let r = Rect::from_min_size(bar_r.min + off, Vec2::new(width, pill_h));
                let resp = ui.interact(r, ui.id().with(("pill", act as usize)), Sense::click());
                let hov = resp.hovered() || pointer_pos.is_some_and(|pt| r.contains(pt));
                let active = (act == ChartQuickAction::ToggleLabels && labels_active)
                    || (act == ChartQuickAction::ToggleTrendline && trend_active);
                if hov {
                    let bg = if act == ChartQuickAction::Delete {
                        Color32::from_rgb(200, 56, 56)
                    } else {
                        Color32::from_rgb(56, 110, 210)
                    };
                    p.rect_filled(r, 4.0, bg);
                    hovered = true;
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                } else if active {
                    p.rect_filled(r, 4.0, Color32::from_rgb(42, 84, 160));
                }
                p.text(
                    r.center(),
                    Align2::CENTER_CENTER,
                    lbl,
                    pill_font.clone(),
                    Color32::WHITE,
                );
                if resp.clicked() || clicked_pos.is_some_and(|pt| r.contains(pt)) {
                    action = Some(act);
                }
            }
        });
    (hovered, action)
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

/// Focus and the tooltip share one exact hit. Check the original data even
/// when two points paint to the same 2 px bucket. Keep the first tie, as before.
fn scatter_hit(layout: &ChartLayout, chart: &Chart, pp: Pos2) -> Option<ScatterHit> {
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
        let mut scales = scatter_scales(chart, &vis)?;
        if chart.kind == ChartKind::Combo {
            (scales.1, scales.2, _) = compute_cartesian_scales(chart, &vis);
        }
        mixed = scales;
        &mixed
    };
    let mut best = None;
    let mut best_sq = 26.0 * 26.0;
    for &(si, s) in &vis {
        if !matches!(s.effective_kind(chart.kind), ChartKind::Scatter | ChartKind::Bubble) {
            continue;
        }
        let ysc = if s.secondary { secondary } else { primary };
        for (i, x, y) in xy_points(s) {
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
            let s = vis[0].1;
            let total: f64 = s.vals.iter().copied().filter(|v| v.is_finite() && *v > 0.0).sum();
            if total <= 0.0 {
                return None;
            }
            let show_callout = pie_labels_use_callout(chart);
            let rad = plot.width().min(plot.height()) * if show_callout { 0.32 } else { 0.42 };
            let inner = if chart.kind == ChartKind::Doughnut {
                rad * (chart.style.hole_size.clamp(15, 86) as f32 / 100.0)
            } else {
                0.0
            };
            let d = pp - plot.center();
            let dist = d.length();
            if dist > rad + 8.0 || (inner > 0.0 && dist < (inner - 4.0).max(0.0)) {
                return None;
            }
            let mut ang = d.y.atan2(d.x) + std::f32::consts::FRAC_PI_2
                - (chart.style.first_slice_ang as f32).to_radians();
            while ang < 0.0 {
                ang += std::f32::consts::TAU;
            }
            ang %= std::f32::consts::TAU;
            let mut acc = 0.0f32;
            for (i, &v) in s.vals.iter().enumerate() {
                if !v.is_finite() || v <= 0.0 {
                    continue;
                }
                let sw = (v / total) as f32 * std::f32::consts::TAU;
                if ang >= acc && ang <= acc + sw {
                    return Some(HoverFocusTarget::PieSlice(i));
                }
                acc += sw;
            }
            None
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
            let max_v = vis
                .iter()
                .flat_map(|(_, s)| s.vals.iter().copied())
                .filter(|v| v.is_finite())
                .fold(0.0f64, f64::max)
                .max(1e-9);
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
            let sector = std::f32::consts::TAU / n as f32;
            let k = ((ang / sector).round() as usize) % n;
            let spoke_a = -std::f32::consts::FRAC_PI_2 + sector * k as f32;
            let mut best: Option<(f32, usize)> = None;
            for &(si, s) in &vis {
                let Some(&v) = s.vals.get(k) else { continue };
                if !v.is_finite() {
                    continue;
                }
                let frac = (v / max_v).clamp(0.0, 1.0) as f32;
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
            let key = chart_hover_fingerprint(chart, plot, 5);
            hover_cache_get_or(
                key,
                || {
                    let (sc1, sc2, _) = compute_cartesian_scales(chart, &vis);
                    HoverCachePayload::Cartesian(sc1, sc2)
                },
                |payload| {
                    let HoverCachePayload::Cartesian(sc1, sc2) = payload else {
                        return None;
                    };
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
                },
            )
        }
    }
}

/// 绘制交互式系列聚焦淡化层：柔和淡化非悬停系列、置顶突出聚焦系列，并同步强调对应图例项。
fn paint_focused_plot_overlay(
    painter: &egui::Painter,
    layout: &ChartLayout,
    chart: &Chart,
    th: &ChartThemeSpec,
    sys: DateSystem,
    focus: SeriesFocus,
) {
    // 1. 图例同步聚焦/淡化
    let veil_bg = rgb(th.bg).gamma_multiply(0.58 * focus.t);
    for entry in &layout.legend_items {
        let is_focused = match focus.target {
            HoverFocusTarget::Series(si) => !entry.is_pie_slice && entry.index == si,
            HoverFocusTarget::PieSlice(pi) => entry.is_pie_slice && entry.index == pi,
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
    match chart.kind {
        ChartKind::Pie | ChartKind::Doughnut => {
            if !matches!(focus.target, HoverFocusTarget::PieSlice(_)) {
                return;
            }
            let mut cv = ChartCanvas {
                painter,
                shapes: Vec::with_capacity(48),
            };
            if chart.style.transparent_bg {
                let show_callout = pie_labels_use_callout(chart);
                let radius = plot.width().min(plot.height()) * if show_callout { 0.32 } else { 0.42 };
                cv.circle_filled(
                    plot.center(),
                    radius + 4.0,
                    rgb(th.bg).gamma_multiply(0.60 * focus.t),
                );
            }
            paint_pie(&mut cv, layout.inner, plot, chart, th, sys, Some(focus), true);
            painter.extend(cv.shapes);
        }
        ChartKind::Radar => {
            if !matches!(focus.target, HoverFocusTarget::Series(_)) {
                return;
            }
            let mut cv = ChartCanvas {
                painter,
                shapes: Vec::with_capacity(48),
            };
            if chart.style.transparent_bg {
                let radius = plot.width().min(plot.height()) * 0.37;
                cv.circle_filled(
                    plot.center(),
                    radius + 4.5,
                    rgb(th.bg).gamma_multiply(0.60 * focus.t),
                );
            }
            paint_radar(&mut cv, layout.inner, plot, chart, th, sys, Some(focus), true);
            painter.extend(cv.shapes);
        }
        ChartKind::Scatter | ChartKind::Bubble => {
            if !matches!(focus.target, HoverFocusTarget::Series(_)) {
                return;
            }
            let plot_clip = plot.expand(1.0).intersect(painter.clip_rect());
            let clipped = painter.with_clip_rect(plot_clip);
            let mut cv = ChartCanvas {
                painter: &clipped,
                shapes: Vec::with_capacity(64),
            };
            if chart.style.transparent_bg {
                cv.rect_filled(plot, 2.0, rgb(th.plot_bg).gamma_multiply(0.60 * focus.t));
            }
            paint_scatter_bubble(&mut cv, layout, chart, th, sys, Some(focus), true);
            clipped.extend(cv.shapes);
        }
        ChartKind::Waterfall
        | ChartKind::Funnel
        | ChartKind::Treemap
        | ChartKind::Histogram
        | ChartKind::BoxWhisker
        | ChartKind::Unknown => {}
        _ => {
            if !matches!(focus.target, HoverFocusTarget::Series(_)) {
                return;
            }
            let plot_clip = plot.expand(1.0).intersect(painter.clip_rect());
            let clipped = painter.with_clip_rect(plot_clip);
            let mut cv = ChartCanvas {
                painter: &clipped,
                shapes: Vec::with_capacity(64),
            };
            if chart.style.transparent_bg {
                cv.rect_filled(plot, 2.0, rgb(th.plot_bg).gamma_multiply(0.60 * focus.t));
            }
            paint_cartesian(&mut cv, layout.inner, plot, chart, th, sys, Some(focus), true);
            clipped.extend(cv.shapes);
        }
    }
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
) -> ChartInteractionOut {
    let mut out = ChartInteractionOut::default();
    if rect.width() < 60.0 || rect.height() < 45.0 || matches!(chart.kind, ChartKind::Unknown) {
        return out;
    }
    let layout = compute_chart_layout_in(Some(painter), rect, chart, sys);
    let th = effective_chart_theme(chart);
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
    let scatter = plot_pp.and_then(|pp| scatter_hit(&layout, chart, pp));
    let plot_hover_target = plot_pp.and_then(|pp| detect_plot_hover_focus(layout.plot, chart, pp, scatter));
    let hovered_target = legend_hover_target.or(plot_hover_target);

    if supports_focus {
        let focus_id = egui::Id::new(("chart_series_focus", chart.uid.raw()));
        let mem_id = focus_id.with("target");
        let focus_t = crate::ui_kit::anim_hover(painter.ctx(), focus_id, hovered_target.is_some());
        let active_target = if let Some(tgt) = hovered_target {
            painter.ctx().data_mut(|d| d.insert_temp(mem_id, tgt));
            Some(tgt)
        } else if focus_t > 0.005 {
            painter.ctx().data(|d| d.get_temp::<HoverFocusTarget>(mem_id))
        } else {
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
    paint_hover_tooltip(painter, rect, layout.plot, chart, pp, &th, sys, focused_series_hint, scatter);
    out
}

enum HoverCachePayload {
    Cartesian(AxisScale, AxisScale),
    Treemap(Vec<sheetcore::chart_engine::TreemapTile>),
    Histogram(Vec<sheetcore::chart_engine::HistogramBin>),
    BoxWhisker(Vec<sheetcore::chart_engine::BoxStats>),
    Waterfall(Vec<sheetcore::chart_engine::WaterfallBar>),
}

struct HoverCacheEntry {
    key: u64,
    payload: HoverCachePayload,
}

thread_local! {
    static HOVER_CACHE: std::cell::RefCell<Vec<HoverCacheEntry>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn chart_hover_fingerprint(chart: &Chart, plot: Rect, tag: u64) -> Option<u64> {
    let total_pts: usize = chart.series.iter().map(|s| s.vals.len()).sum();
    if total_pts <= 256 {
        return None;
    }
    let mut h = 0xcbf2_9ce4_8422_2325u64 ^ tag;
    let mix = |h: &mut u64, v: u64| {
        *h ^= v;
        *h = h.wrapping_mul(0x0000_0100_0000_01b3);
    };
    mix(&mut h, chart.uid.raw());
    mix(&mut h, chart.kind as u64);
    mix(&mut h, plot.min.x.to_bits() as u64);
    mix(&mut h, plot.min.y.to_bits() as u64);
    mix(&mut h, plot.max.x.to_bits() as u64);
    mix(&mut h, plot.max.y.to_bits() as u64);
    mix(&mut h, chart.analytics.hist_bins.unwrap_or(0) as u64);
    mix(&mut h, u64::from(chart.analytics.show_pareto_line));
    mix(&mut h, chart.analytics.waterfall_totals.len() as u64);
    for &ti in &chart.analytics.waterfall_totals {
        mix(&mut h, ti as u64);
    }
    for s in &chart.series {
        mix(&mut h, u64::from(s.hidden) | (u64::from(s.secondary) << 1));
        mix(&mut h, s.vals.len() as u64);
        mix(&mut h, s.vals.as_ptr() as usize as u64);
        mix(&mut h, s.cats.len() as u64);
        mix(&mut h, s.cats.as_ptr() as usize as u64);
        let len = s.vals.len();
        if len > 0 {
            let step = (len / 8).max(1);
            let mut i = 0usize;
            while i < len {
                mix(&mut h, s.vals[i].to_bits());
                i += step;
            }
            mix(&mut h, s.vals[len - 1].to_bits());
        }
    }
    Some(h)
}

fn hover_cache_get_or<R>(
    key_opt: Option<u64>,
    build: impl FnOnce() -> HoverCachePayload,
    read: impl FnOnce(&HoverCachePayload) -> R,
) -> R {
    let Some(key) = key_opt else {
        let p = build();
        return read(&p);
    };
    HOVER_CACHE.with(|cell| {
        let mut list = cell.borrow_mut();
        if let Some(pos) = list.iter().position(|e| e.key == key) {
            if pos + 1 != list.len() {
                let entry = list.remove(pos);
                list.push(entry);
            }
            return read(&list.last().unwrap().payload);
        }
        let payload = build();
        if list.len() >= 8 {
            list.remove(0);
        }
        list.push(HoverCacheEntry { key, payload });
        read(&list.last().unwrap().payload)
    })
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
            let s = vis[0].1;
            let total: f64 = s.vals.iter().copied().filter(|v| v.is_finite() && *v > 0.0).sum();
            if total <= 0.0 {
                return;
            }
            let c = plot.center();
            let d = pp - c;
            let dist = d.length();
            let show_callout = pie_labels_use_callout(chart);
            let rad = plot.width().min(plot.height()) * if show_callout { 0.32 } else { 0.42 };
            if dist > rad + 8.0 {
                return;
            }
            let mut ang = d.y.atan2(d.x) + std::f32::consts::FRAC_PI_2
                - (chart.style.first_slice_ang as f32).to_radians();
            while ang < 0.0 {
                ang += std::f32::consts::TAU;
            }
            ang %= std::f32::consts::TAU;
            let mut acc = 0.0f32;
            for (i, &v) in s.vals.iter().enumerate() {
                if !v.is_finite() || v <= 0.0 {
                    continue;
                }
                let sw = (v / total) as f32 * std::f32::consts::TAU;
                if ang >= acc && ang <= acc + sw {
                    header = s
                        .cats
                        .get(i)
                        .cloned()
                        .unwrap_or_else(|| format!("项 {}", i + 1));
                    rows.push((
                        Some(rgb(th.palette[i % th.palette.len()])),
                        format!(
                            "数值: {}  ({} 占比)",
                            format_chart_number(v, &fmt, sys),
                            format_percent(v / total)
                        ),
                        true,
                    ));
                    break;
                }
                acc += sw;
            }
        }
        ChartKind::Treemap => {
            let key = chart_hover_fingerprint(chart, plot, 1);
            hover_cache_get_or(
                key,
                || {
                    HoverCachePayload::Treemap(compute_treemap(
                        vis[0].1,
                        plot.min.x,
                        plot.min.y,
                        plot.width(),
                        plot.height(),
                    ))
                },
                |payload| {
                    let HoverCachePayload::Treemap(tiles) = payload else { return };
                    for (i, t) in tiles.iter().enumerate() {
                        let r = Rect::from_min_size(Pos2::new(t.x, t.y), Vec2::new(t.w, t.h));
                        if r.contains(pp) {
                            painter.rect_stroke(r, 3.0, Stroke::new(2.0_f32, Color32::WHITE), egui::StrokeKind::Inside);
                            header = t.label.clone();
                            rows.push((
                                Some(rgb(th.palette[i % th.palette.len()])),
                                format!("{} ({})", format_chart_number(t.value, &fmt, sys), format_percent(t.share)),
                                true,
                            ));
                            break;
                        }
                    }
                },
            );
        }
        ChartKind::Funnel => {
            let stages = compute_funnel(vis[0].1);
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
            let key = chart_hover_fingerprint(chart, plot, 2);
            hover_cache_get_or(
                key,
                || {
                    HoverCachePayload::Waterfall(compute_waterfall(
                        vis[0].1,
                        &chart.analytics.waterfall_totals,
                    ))
                },
                |payload| {
                    let HoverCachePayload::Waterfall(bars) = payload else { return };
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
                },
            );
        }
        ChartKind::Histogram => {
            let key = chart_hover_fingerprint(chart, plot, 3);
            hover_cache_get_or(
                key,
                || {
                    HoverCachePayload::Histogram(compute_histogram(
                        vis[0].1,
                        chart.analytics.hist_bins,
                        chart.analytics.show_pareto_line,
                    ))
                },
                |payload| {
                    let HoverCachePayload::Histogram(bins) = payload else { return };
                    if !bins.is_empty() {
                        let slot = plot.width() / bins.len() as f32;
                        let idx = ((pp.x - plot.min.x) / slot).floor().clamp(0.0, (bins.len() - 1) as f32) as usize;
                        let b = &bins[idx];
                        header = format!("区间 {}", b.label);
                        rows.push((Some(series_color_in(chart, th, 0)), format!("频数: {}", b.count), true));
                        rows.push((None, format!("累积占比: {}", format_percent(b.cum_pct)), false));
                    }
                },
            );
        }
        ChartKind::BoxWhisker => {
            let key = chart_hover_fingerprint(chart, plot, 4);
            hover_cache_get_or(
                key,
                || HoverCachePayload::BoxWhisker(compute_box_whisker(chart)),
                |payload| {
                    let HoverCachePayload::BoxWhisker(boxes) = payload else { return };
                    if !boxes.is_empty() {
                        let slot = plot.width() / boxes.len() as f32;
                        let idx = ((pp.x - plot.min.x) / slot).floor().clamp(0.0, (boxes.len() - 1) as f32) as usize;
                        let b = &boxes[idx];
                        header = b.label.clone();
                        rows.push((None, format!("上须/Q3: {} / {}", format_chart_number(b.whisker_hi, &fmt, sys), format_chart_number(b.q3, &fmt, sys)), false));
                        rows.push((Some(rgb(th.palette[idx % th.palette.len()])), format!("中位/均值: {} / {}", format_chart_number(b.median, &fmt, sys), format_chart_number(b.mean, &fmt, sys)), true));
                        rows.push((None, format!("Q1/下须: {} / {}  (离群 {})", format_chart_number(b.q1, &fmt, sys), format_chart_number(b.whisker_lo, &fmt, sys), b.outliers.len()), false));
                    }
                },
            );
        }
        ChartKind::Scatter | ChartKind::Bubble => {}
        ChartKind::Radar => {
            let n = vis
                .iter()
                .map(|(_, s)| s.vals.len().max(s.cats.len()))
                .max()
                .unwrap_or(0);
            if n >= 3 {
                let max_v = vis
                    .iter()
                    .flat_map(|(_, s)| s.vals.iter().copied())
                    .filter(|v| v.is_finite())
                    .fold(0.0f64, f64::max)
                    .max(1e-9);
                let center = plot.center();
                let radius = plot.width().min(plot.height()) * 0.37;
                let d = pp - center;
                if d.length() <= radius + 24.0 {
                    let mut ang = d.y.atan2(d.x) + std::f32::consts::FRAC_PI_2;
                    while ang < 0.0 {
                        ang += std::f32::consts::TAU;
                    }
                    let sector = std::f32::consts::TAU / n as f32;
                    let k = ((ang / sector).round() as usize) % n;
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
                    header = vis[0]
                        .1
                        .cats
                        .get(k)
                        .filter(|c| !c.is_empty())
                        .cloned()
                        .unwrap_or_else(|| format!("维度 {}", k + 1));
                    let mut radar_ordered = vis.clone();
                    if let Some(hsi) = focused_series_hint
                        && let Some(pos) = radar_ordered.iter().position(|(si, _)| *si == hsi)
                    {
                        let item = radar_ordered.remove(pos);
                        radar_ordered.insert(0, item);
                    }
                    for (si, s) in radar_ordered.into_iter().take(8) {
                        let Some(&v) = s.vals.get(k) else { continue };
                        if !v.is_finite() {
                            continue;
                        }
                        let frac = (v / max_v).clamp(0.0, 1.0) as f32;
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
                        rows.push((
                            Some(c),
                            format!(
                                "{}{}: {} ({})",
                                name,
                                if is_cur { " (当前)" } else { "" },
                                format_chart_number(v, &fmt, sys),
                                format_percent(v / max_v)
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
            let key = chart_hover_fingerprint(chart, plot, 5);
            hover_cache_get_or(
                key,
                || {
                    let (sc1, sc2, _) = compute_cartesian_scales(chart, &vis);
                    HoverCachePayload::Cartesian(sc1, sc2)
                },
                |payload| {
                    let HoverCachePayload::Cartesian(sc1, sc2) = payload else {
                        return;
                    };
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
                },
            );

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
                let sfmt = if s.secondary && !chart.y2_axis.num_fmt.is_empty() {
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
    let bg = if th.is_dark {
        Color32::from_rgba_unmultiplied(15, 23, 42, 244)
    } else {
        Color32::from_rgba_unmultiplied(255, 255, 255, 248)
    };
    let border = rgb(th.border);
    let fg = rgb(th.title_fg);
    let row_fg = rgb(th.text_fg);
    let font_h = crate::ui_kit::medium_in(painter.ctx(), 11.5);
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
                let mut cv = ChartCanvas { painter: &painter, shapes: Vec::new() };
                let focus = SeriesFocus { target: HoverFocusTarget::Series(1), t: 1.0 };
                paint_scatter_bubble(
                    &mut cv, &layout, chart, &effective_chart_theme(chart),
                    DateSystem::D1900, Some(focus), true,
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
        let pts = decimate_line_points(&vals, vals.len(), -50.0, 999.0, plot);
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
}
