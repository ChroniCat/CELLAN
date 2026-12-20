//! 迷你图绘制：把单元格里的一条迷你图画进格子矩形。
//!
//! 版式照 Excel 365 实测：
//! - 四边各留 2px（锚点格 72×19 时绘图区 68×15）
//! - 折线 1px 线宽，5 个点以内也照常连线；空值按 gap / zero / span 处理
//! - 柱形按「含 0 的 min..max」缩放，零线画在 0 的位置（全正是底边）
//! - 盈亏是等高分柱：正值向上、负值向下，从体的中线分开
//! - 高点/低点/首点/末点/标记点画 2px 小方块，Excel 也是方块不是圆点

use eframe::egui::{self, Color32, Rect, Shape, Stroke, Vec2};
use sheetcore::sparkline::{EmptyAs, SparkKind, Sparkline};
use sheetcore::Workbook;
use std::sync::Arc;

/// 迷你图主色（colorSeries）；深色/高对比画布下对纯黑与低对比暗色自动提亮保持高可读性
fn series_color(sp: &Sparkline, pal: &crate::theme::ThemePalette) -> Color32 {
    let raw = Color32::from_rgb(sp.color[0], sp.color[1], sp.color[2]);
    if !pal.is_dark_canvas() {
        return raw;
    }
    if pal.theme == crate::theme::AppTheme::HighContrast {
        if sp.color == [0, 0, 0] {
            return pal.default_cell_text;
        }
        return if crate::theme::contrast_ratio(raw, pal.grid_bg) < 5.0 {
            pal.info_fg
        } else {
            raw
        };
    }
    if sp.color == [0, 0, 0] {
        return pal.default_cell_text;
    }
    if crate::theme::contrast_ratio(raw, pal.grid_bg) < 4.5 {
        // Lift dark Excel palette blues/charcoals toward crisp pastel ink on dark canvas.
        let lifted = raw.lerp_to_gamma(Color32::WHITE, 0.42);
        if crate::theme::contrast_ratio(lifted, pal.grid_bg) >= 4.5 {
            lifted
        } else {
            pal.accent
        }
    } else {
        raw
    }
}

struct SparkSemanticColors {
    negative: Color32,
    high: Color32,
    low: Color32,
    first: Color32,
    last: Color32,
    marker: Color32,
}

fn spark_semantic_colors(pal: crate::theme::ThemePalette) -> SparkSemanticColors {
    if !pal.is_dark_canvas() {
        SparkSemanticColors {
            negative: Color32::from_rgb(0xD0, 0x00, 0x00),
            high: Color32::from_rgb(0x15, 0x80, 0x3D),
            low: Color32::from_rgb(0xDC, 0x26, 0x26),
            first: Color32::from_rgb(0xD9, 0x77, 0x06),
            last: Color32::from_rgb(0x7C, 0x3A, 0xED),
            marker: Color32::from_rgb(0xD0, 0x00, 0x00),
        }
    } else if pal.theme == crate::theme::AppTheme::HighContrast {
        SparkSemanticColors {
            negative: pal.err_fg,
            high: Color32::from_rgb(80, 255, 130),
            low: pal.err_fg,
            first: pal.accent,
            last: pal.info_fg,
            marker: pal.err_fg,
        }
    } else {
        SparkSemanticColors {
            negative: Color32::from_rgb(248, 113, 113),
            high: Color32::from_rgb(52, 211, 153),
            low: Color32::from_rgb(252, 165, 165),
            first: Color32::from_rgb(251, 191, 36),
            last: Color32::from_rgb(192, 132, 252),
            marker: Color32::from_rgb(248, 113, 113),
        }
    }
}

/// 预处理的迷你图点列与极值索引缓存（消除每帧双 `Vec` 分配与重扫极值）。
#[derive(Clone, Debug)]
pub struct CachedSparkSeries {
    pub raw: Arc<[Option<f64>]>,
    pub vals: Arc<[Option<f64>]>,
    pub pts: Arc<[(usize, f64)]>,
    pub first_idx: Option<usize>,
    pub last_idx: Option<usize>,
    pub high_idx: Option<usize>,
    pub low_idx: Option<usize>,
    pub min_val: f64,
    pub max_val: f64,
}

/// 从原始数值序列构建缓存点列与极值元数据。
pub fn build_series(raw: Arc<[Option<f64>]>, empty: EmptyAs) -> CachedSparkSeries {
    let vals: Vec<Option<f64>> = raw
        .iter()
        .map(|v| match v {
            Some(x) if x.is_finite() => Some(*x),
            _ => match empty {
                EmptyAs::Zero => Some(0.0),
                _ => None,
            },
        })
        .collect();
    let pts: Vec<(usize, f64)> = vals
        .iter()
        .enumerate()
        .filter_map(|(i, v)| v.map(|x| (i, x)))
        .collect();
    let first_idx = pts.first().map(|(i, _)| *i);
    let last_idx = pts.last().map(|(i, _)| *i);
    let high_idx = pts
        .iter()
        .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
        .map(|(i, _)| *i);
    let low_idx = pts
        .iter()
        .min_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
        .map(|(i, _)| *i);
    let (mut min_val, mut max_val) = (f64::INFINITY, f64::NEG_INFINITY);
    for &(_, v) in &pts {
        min_val = min_val.min(v);
        max_val = max_val.max(v);
    }
    CachedSparkSeries {
        raw,
        vals: vals.into(),
        pts: pts.into(),
        first_idx,
        last_idx,
        high_idx,
        low_idx,
        min_val,
        max_val,
    }
}

/// 从已解析的数据源工作表提取迷你图数据点（避免重复按表名线性查找）。
pub fn values_from_sheet(sheet: &sheetcore::Sheet, rect: (u32, u32, u32, u32)) -> Vec<Option<f64>> {
    const MAX_SPARK_POINTS: usize = 4096;
    let (r1, c1, r2, c2) = rect;
    // 单行 → 从左到右；单列 → 从上到下；多行多列按行优先（Excel 只允许单行/单列，总点数上限统一封顶 4096）
    let rows = r2.saturating_sub(r1) + 1;
    let cols = c2.saturating_sub(c1) + 1;
    let cap = (rows as usize)
        .saturating_mul(cols as usize)
        .min(MAX_SPARK_POINTS);
    let mut out = Vec::with_capacity(cap);
    if rows > 1 && cols > 1 {
        'outer: for r in r1..=r2.min(r1 + 4095) {
            for c in c1..=c2.min(c1 + 255) {
                if out.len() >= MAX_SPARK_POINTS {
                    break 'outer;
                }
                out.push(num_at(sheet, r, c));
            }
        }
        return out;
    }
    if rows == 1 {
        for c in c1..=c2.min(c1 + (MAX_SPARK_POINTS as u32 - 1)) {
            out.push(num_at(sheet, r1, c));
        }
    } else {
        for r in r1..=r2.min(r1 + (MAX_SPARK_POINTS as u32 - 1)) {
            out.push(num_at(sheet, r, c1));
        }
    }
    out
}

/// 取迷你图的数据点（行优先；空/非数字按 empty 规则处理）
pub fn values(wb: &Workbook, sheet_idx: usize, sp: &Sparkline) -> Vec<Option<f64>> {
    let sheet = match sp.source_sheet.as_deref() {
        Some(name) => match wb.sheets.iter().find(|s| s.name.eq_ignore_ascii_case(name)) {
            Some(s) => s,
            None => return Vec::new(),
        },
        None => wb.sheet(sheet_idx),
    };
    values_from_sheet(sheet, sp.rect)
}

#[inline]
fn num_at(sheet: &sheetcore::Sheet, r: u32, c: u32) -> Option<f64> {
    match &sheet.get(r, c)?.value {
        sheetcore::Value::Number(n) => Some(*n),
        sheetcore::Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        _ => None,
    }
}

/// 把一条迷你图画进 rect（rect 是单元格矩形），使用当前全局主题。
#[allow(dead_code)]
pub fn draw(painter: &egui::Painter, rect: Rect, sp: &Sparkline, raw: &[Option<f64>]) {
    draw_with_palette(painter, rect, sp, raw, crate::theme::palette());
}

/// 基于缓存点列构建迷你图图元，供 `SparkCache` 缓存与重放，零每帧双 `Vec` 分配。
pub fn build_shapes_from_series(
    rect: Rect,
    ppp: f32,
    sp: &Sparkline,
    series: &CachedSparkSeries,
    grid_pal: crate::theme::ThemePalette,
) -> Vec<Shape> {
    if rect.width() < 8.0 || rect.height() < 6.0 {
        return Vec::new();
    }
    let area = rect.shrink2(Vec2::new(2.0, 2.0));
    if area.width() <= 2.0 || area.height() <= 2.0 || series.pts.is_empty() {
        return Vec::new();
    }
    let vals = &series.vals;
    let pts = &series.pts;
    let n = vals.len().max(1);
    let pal = grid_pal.canvas_ui_palette();
    let sem = spark_semantic_colors(pal);
    let axis_color = pal.text_muted;
    let color = series_color(sp, &pal);
    let ppp = ppp.max(1.0);
    let snap_y = |y: f32| ((y * ppp).floor() + 0.5) / ppp;
    // 横向位置：Excel 把 n 个点均分到宽度上，首末点贴边
    let x_at = |i: usize| -> f32 {
        if n <= 1 {
            area.center().x
        } else {
            area.left() + area.width() * (i as f32) / ((n - 1) as f32)
        }
    };

    let first_idx = series.first_idx;
    let last_idx = series.last_idx;
    let high_idx = series.high_idx;
    let low_idx = series.low_idx;
    let bar_color_for = |i: usize, v: f64| -> Color32 {
        if sp.high && high_idx == Some(i) {
            sem.high
        } else if sp.low && low_idx == Some(i) {
            sem.low
        } else if sp.first && first_idx == Some(i) {
            sem.first
        } else if sp.last && last_idx == Some(i) {
            sem.last
        } else if sp.negative && v < 0.0 {
            sem.negative
        } else {
            color
        }
    };

    let mut shapes = Vec::with_capacity(pts.len().saturating_mul(2).saturating_add(1));
    match sp.kind {
        SparkKind::WinLoss => {
            // 每点一根等高分柱：中线以上为正、以下为负，0.0 不绘制分柱（支持高/低/首/末/负点高亮色）
            let mid = area.center().y;
            let half = area.height() / 2.0;
            let slot = area.width() / n as f32;
            let bw = (slot - 1.0).max(1.0);
            for (i, v) in vals.iter().enumerate() {
                let Some(val) = v else { continue };
                if *val == 0.0 {
                    continue;
                }
                let x = area.left() + slot * i as f32 + (slot - bw) / 2.0;
                let bar = if *val > 0.0 {
                    Rect::from_min_max(egui::pos2(x, mid - half), egui::pos2(x + bw, mid))
                } else {
                    Rect::from_min_max(egui::pos2(x, mid), egui::pos2(x + bw, mid + half))
                };
                shapes.push(Shape::rect_filled(bar, 0.0, bar_color_for(i, *val)));
            }
            if sp.axis {
                let my = snap_y(mid);
                shapes.push(Shape::line_segment(
                    [egui::pos2(area.left(), my), egui::pos2(area.right(), my)],
                    Stroke::new(1.0_f32, axis_color),
                ));
            }
            return shapes;
        }
        SparkKind::Column => {
            // 柱形永远把 0 包进来，零线才有意义
            let lo = series.min_val.min(0.0);
            let hi = series.max_val.max(0.0);
            let span = (hi - lo).max(f64::MIN_POSITIVE);
            let y_at = |v: f64| -> f32 {
                area.bottom() - (((v - lo) / span) as f32) * area.height()
            };
            let y0 = y_at(0.0);
            let slot = area.width() / n as f32;
            let bw = (slot - 1.0).max(1.0);
            for (i, v) in vals.iter().enumerate() {
                let Some(v) = v else { continue };
                let x = area.left() + slot * i as f32 + (slot - bw) / 2.0;
                let y = y_at(*v);
                let bar = Rect::from_min_max(
                    egui::pos2(x, y.min(y0)),
                    egui::pos2(x + bw, y.max(y0)),
                );
                shapes.push(Shape::rect_filled(bar, 0.0, bar_color_for(i, *v)));
            }
            if sp.axis {
                let sy0 = snap_y(y0);
                shapes.push(Shape::line_segment(
                    [egui::pos2(area.left(), sy0), egui::pos2(area.right(), sy0)],
                    Stroke::new(1.0_f32, axis_color),
                ));
            }
            return shapes;
        }
        SparkKind::Line => {}
    }

    // 折线
    let (mut lo, mut hi) = (series.min_val, series.max_val);
    let crosses_zero = lo <= 0.0 && hi >= 0.0;
    if (hi - lo).abs() < f64::EPSILON {
        // 全等值：画在中间一条水平线（Excel 也是这样）
        lo -= 0.5;
        hi += 0.5;
    }
    let span = (hi - lo).max(f64::MIN_POSITIVE);
    let y_at = |v: f64| -> f32 {
        area.bottom() - (((v - lo) / span) as f32) * area.height()
    };
    if sp.axis && crosses_zero {
        let sy0 = snap_y(y_at(0.0));
        shapes.push(Shape::line_segment(
            [egui::pos2(area.left(), sy0), egui::pos2(area.right(), sy0)],
            Stroke::new(1.0_f32, axis_color),
        ));
    }
    // 分段连线：gap 遇到空值就断，span 则跨过去
    let mut prev: Option<egui::Pos2> = None;
    for (i, v) in vals.iter().enumerate() {
        match v {
            Some(v) => {
                let p = egui::pos2(x_at(i), y_at(*v));
                if let Some(q) = prev {
                    let col = if sp.negative && (*v < 0.0) { sem.negative } else { color };
                    shapes.push(Shape::line_segment([q, p], Stroke::new(1.0_f32, col)));
                } else if i > 0 && sp.empty == EmptyAs::Connect {
                    // 上一个可视点（跨过空值连线）
                    if let Some((j, pv)) = pts.iter().rev().find(|(j, _)| *j < i) {
                        let col = if sp.negative && (*v < 0.0) { sem.negative } else { color };
                        shapes.push(Shape::line_segment(
                            [egui::pos2(x_at(*j), y_at(*pv)), p],
                            Stroke::new(1.0_f32, col),
                        ));
                    }
                }
                prev = Some(p);
            }
            None => {
                if sp.empty != EmptyAs::Connect {
                    prev = None;
                }
            }
        }
    }

    // 标记与特殊点（分别按高/低/首/末/负/普通标记着对应高亮色）
    let line_marker_color = |i: usize, v: f64| -> Option<Color32> {
        if sp.high && high_idx == Some(i) {
            Some(sem.high)
        } else if sp.low && low_idx == Some(i) {
            Some(sem.low)
        } else if sp.first && first_idx == Some(i) {
            Some(sem.first)
        } else if sp.last && last_idx == Some(i) {
            Some(sem.last)
        } else if sp.negative && v < 0.0 {
            Some(sem.negative)
        } else if sp.markers {
            Some(sem.marker)
        } else {
            None
        }
    };
    if sp.markers || sp.high || sp.low || sp.first || sp.last || sp.negative {
        for &(i, v) in pts.iter() {
            if let Some(c) = line_marker_color(i, v) {
                let r = Rect::from_center_size(egui::pos2(x_at(i), y_at(v)), Vec2::splat(3.0));
                shapes.push(Shape::rect_filled(r, 0.0, c));
            }
        }
    }
    shapes
}

/// 把一条迷你图画进 rect（感知 `effective_grid_palette` / `paper_canvas_in_dark`）。
pub fn draw_with_palette(
    painter: &egui::Painter,
    rect: Rect,
    sp: &Sparkline,
    raw: &[Option<f64>],
    grid_pal: crate::theme::ThemePalette,
) {
    let series = build_series(Arc::from(raw), sp.empty);
    let shapes = build_shapes_from_series(rect, painter.pixels_per_point(), sp, &series, grid_pal);
    if !shapes.is_empty() {
        painter.extend(shapes);
    }
}

/// 迷你图在功能区/对话框里的缩略预览（固定尺寸，用假数据也照常画）
pub fn preview(painter: &egui::Painter, rect: Rect, sp: &Sparkline) {
    let demo: Vec<Option<f64>> = vec![
        Some(3.0),
        Some(-1.0),
        Some(5.0),
        Some(4.0),
        Some(7.0),
        Some(2.0),
    ];
    draw(painter, rect, sp, &demo);
}

#[cfg(test)]
mod tests {
    use super::*;
    use sheetcore::sparkline::SparkKind;

    fn wb_with(vals: &[f64]) -> Workbook {
        let mut wb = Workbook::new_blank();
        for (i, v) in vals.iter().enumerate() {
            wb.sheets[0].set(0, i as u32, sheetcore::Cell {
                value: sheetcore::Value::Number(*v),
                formula: None,
            });
        }
        wb
    }

    #[test]
    fn reads_single_row_left_to_right() {
        let wb = wb_with(&[1.0, 2.0, 3.0]);
        let sp = Sparkline {
            rect: (0, 0, 0, 2),
            ..Default::default()
        };
        assert_eq!(values(&wb, 0, &sp), vec![Some(1.0), Some(2.0), Some(3.0)]);
    }

    #[test]
    fn reads_single_col_top_to_bottom() {
        let mut wb = Workbook::new_blank();
        for (i, v) in [4.0, 5.0].iter().enumerate() {
            wb.sheets[0].set(i as u32, 0, sheetcore::Cell {
                value: sheetcore::Value::Number(*v),
                formula: None,
            });
        }
        let sp = Sparkline {
            rect: (0, 0, 1, 0),
            ..Default::default()
        };
        assert_eq!(values(&wb, 0, &sp), vec![Some(4.0), Some(5.0)]);
    }

    #[test]
    fn missing_cells_are_gaps() {
        let mut wb = wb_with(&[1.0, 2.0, 3.0]);
        wb.sheets[0].remove(0, 1);
        let sp = Sparkline {
            rect: (0, 0, 0, 2),
            ..Default::default()
        };
        assert_eq!(values(&wb, 0, &sp), vec![Some(1.0), None, Some(3.0)]);
    }

    #[test]
    fn cross_sheet_source() {
        let mut wb = Workbook::new_blank();
        let mut s2 = sheetcore::Sheet::new("数据");
        s2.set(0, 0, sheetcore::Cell {
            value: sheetcore::Value::Number(9.0),
            formula: None,
        });
        wb.sheets.push(s2);
        let sp = Sparkline {
            source_sheet: Some("数据".into()),
            rect: (0, 0, 0, 0),
            ..Default::default()
        };
        assert_eq!(values(&wb, 0, &sp), vec![Some(9.0)]);
        // 表名不存在：空数据，不炸
        let sp2 = Sparkline {
            source_sheet: Some("没有这张表".into()),
            ..Default::default()
        };
        assert!(values(&wb, 0, &sp2).is_empty());
    }

    #[test]
    fn winloss_and_column_draw_without_panic() {
        let ctx = egui::Context::default();
        let _ = ctx.run(Default::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let p = ui.painter().clone();
                let rect = Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(68.0, 15.0));
                let vals: Vec<Option<f64>> = vec![Some(1.0), Some(-2.0), None, Some(4.0)];
                for kind in [SparkKind::Line, SparkKind::Column, SparkKind::WinLoss] {
                    let sp = Sparkline {
                        kind,
                        markers: true,
                        high: true,
                        low: true,
                        first: true,
                        last: true,
                        axis: true,
                        ..Default::default()
                    };
                    draw(&p, rect, &sp, &vals);
                }
                // 空数据 + 全等值也不能炸
                draw(&p, rect, &Sparkline::default(), &[]);
                draw(
                    &p,
                    rect,
                    &Sparkline::default(),
                    &[Some(2.0), Some(2.0), Some(2.0)],
                );
            });
        });
    }

    fn render_spark(sp: &Sparkline, vals: &[Option<f64>]) -> Vec<egui::Shape> {
        let ctx = egui::Context::default();
        let mut raw = egui::RawInput::default();
        raw.screen_rect = Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(100.0, 40.0)));
        let out = ctx.run(raw, |ctx| {
            let p = ctx.layer_painter(egui::LayerId::new(
                egui::Order::Foreground,
                egui::Id::new("spark_audit"),
            ));
            let rect = Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(72.0, 20.0));
            draw(&p, rect, sp, vals);
        });
        out.shapes.into_iter().map(|c| c.shape).collect()
    }

    #[test]
    fn theme_aware_axis_and_black_series_visibility() {
        use crate::theme::{AppTheme, palette_for, set_current_theme};

        for theme in [AppTheme::Dark, AppTheme::HighContrast] {
            set_current_theme(theme);
            let pal = palette_for(theme);
            let sp = Sparkline {
                kind: SparkKind::Line,
                color: [0, 0, 0],
                axis: true,
                ..Default::default()
            };
            let shapes = render_spark(&sp, &[Some(-1.0), Some(2.0)]);
            assert!(
                shapes.iter().any(|s| matches!(
                    s,
                    egui::Shape::LineSegment { stroke, .. } if stroke.color == pal.text_muted
                )),
                "{theme:?} axis should use theme text_muted"
            );
            assert!(
                shapes.iter().any(|s| matches!(
                    s,
                    egui::Shape::LineSegment { stroke, .. } if stroke.color == pal.default_cell_text
                )),
                "{theme:?} pure black series should adapt to default_cell_text"
            );
        }
        set_current_theme(AppTheme::Light);
    }

    #[test]
    fn line_markers_use_distinct_highlight_colors() {
        let sp = Sparkline {
            kind: SparkKind::Line,
            first: true,
            last: true,
            high: true,
            low: true,
            negative: true,
            markers: true,
            ..Default::default()
        };
        // idx 0: first (3.0), idx 1: negative (-1.0), idx 2: high (5.0),
        // idx 3: low (-2.0), idx 4: normal marker (1.0), idx 5: last (2.0)
        let vals = [
            Some(3.0),
            Some(-1.0),
            Some(5.0),
            Some(-2.0),
            Some(1.0),
            Some(2.0),
        ];
        let shapes = render_spark(&sp, &vals);
        let fills: Vec<Color32> = shapes
            .iter()
            .filter_map(|s| match s {
                egui::Shape::Rect(r) => Some(r.fill),
                _ => None,
            })
            .collect();
        let sem = spark_semantic_colors(crate::theme::palette_for(crate::theme::AppTheme::Light));
        assert_eq!(
            fills,
            vec![sem.first, sem.negative, sem.high, sem.low, sem.marker, sem.last]
        );
    }

    #[test]
    fn line_zero_axis_only_draws_when_range_spans_zero() {
        use crate::theme::{AppTheme, palette_for, set_current_theme};
        set_current_theme(AppTheme::Light);
        let axis_col = palette_for(AppTheme::Light).text_muted;
        let sp = Sparkline {
            kind: SparkKind::Line,
            axis: true,
            ..Default::default()
        };
        let has_axis = |vals: &[Option<f64>]| {
            render_spark(&sp, vals).iter().any(|s| {
                matches!(
                    s,
                    egui::Shape::LineSegment { stroke, .. } if stroke.color == axis_col
                )
            })
        };
        assert!(!has_axis(&[Some(1.0), Some(3.0), Some(2.0)]));
        assert!(!has_axis(&[Some(-3.0), Some(-1.0), Some(-2.0)]));
        assert!(!has_axis(&[Some(0.2), Some(0.2)]));
        assert!(has_axis(&[Some(-1.0), Some(2.0)]));
        assert!(has_axis(&[Some(0.0), Some(2.0)]));
        assert!(has_axis(&[Some(0.0), Some(0.0)]));
    }

    #[test]
    fn winloss_skips_zero_bars() {
        let sp = Sparkline {
            kind: SparkKind::WinLoss,
            axis: true,
            ..Default::default()
        };
        let shapes = render_spark(&sp, &[Some(3.0), Some(0.0), Some(-2.0), Some(-0.0)]);
        let bar_count = shapes
            .iter()
            .filter(|s| matches!(s, egui::Shape::Rect(_)))
            .count();
        assert_eq!(bar_count, 2);
    }
}
