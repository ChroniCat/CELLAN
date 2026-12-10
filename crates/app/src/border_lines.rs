use eframe::egui::{self, pos2, vec2, Color32, Mesh, Painter, Pos2, Shape};
use sheetcore::style::Border;

#[inline]
fn relative_luminance_rgb(rgb: [u8; 3]) -> f32 {
    let ch = |u: u8| {
        let s = u as f32 / 255.0;
        if s <= 0.03928 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * ch(rgb[0]) + 0.7152 * ch(rgb[1]) + 0.0722 * ch(rgb[2])
}

/// 将单元格边框 RGB 颜色按当前主题解析为可见颜色：
/// 在暗黑与高对比度主题（且网格底色为深色）下，Excel 默认纯黑 `[0, 0, 0]` 及极深灰/炭黑边框
/// （如 `#222222` / `#333333` / `#1F2937`，相对亮度 < 0.08 且低彩度）在深色网格底上几乎不可见，
/// 自动适配为可读浅色（高对比度用 `pal.text`，暗黑主题纯黑用 `pal.text_weak`，深灰渐变保留轻重层次），
/// 同时完整保留显式彩色边框与亮色纸张画布下的原始深色边框。
#[inline]
pub(crate) fn resolve_border_color_for_theme(
    rgb: [u8; 3],
    pal: crate::theme::ThemePalette,
) -> Color32 {
    let grid_bg_lum = relative_luminance_rgb([pal.grid_bg.r(), pal.grid_bg.g(), pal.grid_bg.b()]);
    let dark_canvas = pal.theme.is_dark() && grid_bg_lum < 0.24;
    if dark_canvas {
        if rgb == [0, 0, 0] {
            if pal.theme == crate::theme::AppTheme::HighContrast {
                return pal.text;
            }
            return pal.text_weak;
        }
        let max_ch = rgb[0].max(rgb[1]).max(rgb[2]);
        let min_ch = rgb[0].min(rgb[1]).min(rgb[2]);
        let chroma = max_ch - min_ch;
        let lum = relative_luminance_rgb(rgb);
        if lum < 0.08 && chroma <= 40 {
            if pal.theme == crate::theme::AppTheme::HighContrast {
                return pal.text;
            }
            let t = (lum / 0.08).clamp(0.0, 1.0) * 0.45;
            return pal.text_weak.lerp_to_gamma(pal.text_muted, t);
        }
    }
    Color32::from_rgb(rgb[0], rgb[1], rgb[2])
}

#[inline]
#[allow(dead_code)]
pub(crate) fn resolve_border_color(rgb: [u8; 3]) -> Color32 {
    resolve_border_color_for_theme(rgb, crate::theme::palette())
}

pub(crate) const STYLES: &[(u8, &str)] = &[
    (7, "极细线"),
    (6, "点线"),
    (5, "虚线"),
    (8, "点划线"),
    (9, "双点划线"),
    (1, "细实线"),
    (10, "中虚线"),
    (11, "中点划线"),
    (12, "中双点划线"),
    (13, "斜点划线"),
    (2, "中实线"),
    (3, "粗实线"),
    (4, "双线"),
];

#[inline]
fn push_quad(mesh: &mut Mesh, p0: Pos2, p1: Pos2, p2: Pos2, p3: Pos2, color: Color32) {
    let base = mesh.vertices.len() as u32;
    let uv = egui::epaint::WHITE_UV;
    mesh.vertices.extend_from_slice(&[
        egui::epaint::Vertex { pos: p0, uv, color },
        egui::epaint::Vertex { pos: p1, uv, color },
        egui::epaint::Vertex { pos: p2, uv, color },
        egui::epaint::Vertex { pos: p3, uv, color },
    ]);
    mesh.indices
        .extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
}

#[inline]
fn push_segment_quad(mesh: &mut Mesh, a: Pos2, b: Pos2, half_w: f32, color: Color32) {
    let d = b - a;
    let len = d.length();
    if len < 0.05 {
        return;
    }
    let n = vec2(-d.y / len, d.x / len) * half_w;
    push_quad(mesh, a - n, b - n, b + n, a + n, color);
}

/// Excel 相邻单元格共享边的优先级比较：粗线 > 中线 > 双线 > 细实线 > 虚线/点线 > 极细线。
#[inline]
pub(crate) fn border_rank(b: &Border) -> u8 {
    match b.style {
        0 => 0,
        7 => 1,
        6 => 2,
        9 | 12 => 3,
        8 | 11 | 13 => 4,
        5 => 5,
        1 => 6,
        10 => 7,
        2 => 8,
        4 => 9,
        3 => 10,
        _ => 6,
    }
}

/// 将任意边框线段（含实线、双线、虚线、点线、斜点划线）直接追加进单个 `egui::Mesh`，
/// 避免逐点 `circle_filled` 产生数万个独立多边形触发 CPU 镶嵌（Tessellation）风暴。
pub(crate) fn append_to_mesh(
    mesh: &mut Mesh,
    a: Pos2,
    b: Pos2,
    style: u8,
    color: Color32,
    scale: f32,
) {
    let length = a.distance(b);
    if style == 0 || length < 0.5 || scale <= 0.0 {
        return;
    }
    let dir = (b - a) / length;
    let normal = vec2(-dir.y, dir.x);
    let width = (Border {
        style,
        color: [0; 3],
    }
    .px()
        * scale)
        .max(0.75);
    let half_w = width * 0.5;
    let is_horiz = (a.y - b.y).abs() < 0.01;
    let is_vert = !is_horiz && (a.x - b.x).abs() < 0.01;
    let pattern: &[f32] = match style {
        4 => {
            let sub_hw = (0.45 * scale).clamp(0.45, 0.75);
            let off_dist = (sub_hw + 0.75).max(1.25 * scale);
            if is_horiz {
                let line_w = (sub_hw * 2.0).max(1.0).round();
                let c = a.y.round();
                let y_top = (c - off_dist - sub_hw).round();
                let y_bot = (c + off_dist - sub_hw).round().max(y_top + line_w + 1.0);
                let x0 = (a.x.min(b.x) - off_dist - sub_hw).round();
                let x1 = (a.x.max(b.x) + off_dist - sub_hw).round() + line_w;
                if x1 > x0 {
                    push_quad(
                        mesh,
                        pos2(x0, y_top),
                        pos2(x1, y_top),
                        pos2(x1, y_top + line_w),
                        pos2(x0, y_top + line_w),
                        color,
                    );
                    push_quad(
                        mesh,
                        pos2(x0, y_bot),
                        pos2(x1, y_bot),
                        pos2(x1, y_bot + line_w),
                        pos2(x0, y_bot + line_w),
                        color,
                    );
                }
            } else if is_vert {
                let line_w = (sub_hw * 2.0).max(1.0).round();
                let c = a.x.round();
                let x_left = (c - off_dist - sub_hw).round();
                let x_right = (c + off_dist - sub_hw).round().max(x_left + line_w + 1.0);
                let y0 = (a.y.min(b.y) - off_dist - sub_hw).round();
                let y1 = (a.y.max(b.y) + off_dist - sub_hw).round() + line_w;
                if y1 > y0 {
                    push_quad(
                        mesh,
                        pos2(x_left, y0),
                        pos2(x_left + line_w, y0),
                        pos2(x_left + line_w, y1),
                        pos2(x_left, y1),
                        color,
                    );
                    push_quad(
                        mesh,
                        pos2(x_right, y0),
                        pos2(x_right + line_w, y0),
                        pos2(x_right + line_w, y1),
                        pos2(x_right, y1),
                        color,
                    );
                }
            } else {
                let offset = normal * off_dist;
                push_quad(
                    mesh,
                    a - offset - normal * sub_hw,
                    b - offset - normal * sub_hw,
                    b - offset + normal * sub_hw,
                    a - offset + normal * sub_hw,
                    color,
                );
                push_quad(
                    mesh,
                    a + offset - normal * sub_hw,
                    b + offset - normal * sub_hw,
                    b + offset + normal * sub_hw,
                    a + offset + normal * sub_hw,
                    color,
                );
            }
            return;
        }
        5 | 10 => &[5., 3.],
        6 => &[1.2, 2.0],
        8 | 11 | 13 => &[6., 2., 1.2, 2.],
        9 | 12 => &[6., 2., 1.2, 2., 1.2, 2.],
        _ => {
            if is_horiz {
                let snap = |v: f32| (v - half_w + 0.5).floor();
                let y0 = snap(a.y);
                let y1 = y0 + width;
                let x0 = snap(a.x.min(b.x));
                let x1 = snap(a.x.max(b.x)) + width;
                push_quad(mesh, pos2(x0, y0), pos2(x1, y0), pos2(x1, y1), pos2(x0, y1), color);
            } else if is_vert {
                let snap = |v: f32| (v - half_w + 0.5).floor();
                let x0 = snap(a.x);
                let x1 = x0 + width;
                let y0 = snap(a.y.min(b.y));
                let y1 = snap(a.y.max(b.y)) + width;
                push_quad(mesh, pos2(x0, y0), pos2(x1, y0), pos2(x1, y1), pos2(x0, y1), color);
            } else {
                push_quad(
                    mesh,
                    a - normal * half_w,
                    b - normal * half_w,
                    b + normal * half_w,
                    a + normal * half_w,
                    color,
                );
            }
            return;
        }
    };
    let tilt = if style == 13 {
        normal * scale * 0.65
    } else {
        egui::Vec2::ZERO
    };
    let mut start = 0.0f32;
    for pair in pattern.chunks_exact(2).cycle() {
        if start >= length {
            break;
        }
        let seg_len = (pair[0] * scale).max(0.8);
        let end = (start + seg_len).min(length);
        if pair[0] <= 1.25 {
            let c = a + dir * ((start + end) * 0.5);
            let d0 = dir * half_w;
            let n0 = normal * half_w;
            push_quad(mesh, c - d0 - n0, c + d0 - n0, c + d0 + n0, c - d0 + n0, color);
        } else {
            push_segment_quad(
                mesh,
                a + dir * start - tilt,
                a + dir * end + tilt,
                half_w,
                color,
            );
        }
        start = end + (pair[1] * scale).max(0.8);
    }
}

pub(crate) fn paint(p: &Painter, a: Pos2, b: Pos2, style: u8, color: Color32, scale: f32) {
    if style == 0 || scale <= 0.0 || a.distance(b) < 0.5 {
        return;
    }
    let mut mesh = Mesh::default();
    append_to_mesh(&mut mesh, a, b, style, color, scale);
    if !mesh.is_empty() {
        p.add(Shape::mesh(mesh));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dotted_and_double_borders_batch_into_single_compact_mesh() {
        let mut mesh = Mesh::default();
        // 1,500 dotted cell edges previously generated ~45,000 feathered Circle shapes.
        for i in 0..1_500 {
            let y = i as f32 * 20.0;
            append_to_mesh(
                &mut mesh,
                egui::pos2(0.0, y),
                egui::pos2(72.0, y),
                6,
                Color32::BLACK,
                1.0,
            );
        }
        assert!(!mesh.vertices.is_empty());
        assert_eq!(mesh.indices.len() % 6, 0);
        // ~23 dots/edge * 4 vertices = ~138k vertices in ONE single Mesh (0 Circle shapes).
        assert!(mesh.vertices.len() < 160_000);
    }

    #[test]
    fn solid_l_corner_miters_and_double_border_keeps_center_gap_at_low_zoom() {
        let mut solid = Mesh::default();
        append_to_mesh(&mut solid, pos2(10.0, 20.0), pos2(82.0, 20.0), 2, Color32::BLACK, 1.0);
        append_to_mesh(&mut solid, pos2(10.0, 20.0), pos2(10.0, 40.0), 2, Color32::BLACK, 1.0);
        assert_eq!(solid.vertices.len(), 8);
        // Horizontal and vertical top-left outer corner coordinates match identically (no notch gap).
        assert_eq!(solid.vertices[0].pos, solid.vertices[4].pos);

        let mut dbl = Mesh::default();
        append_to_mesh(&mut dbl, pos2(0.0, 20.0), pos2(72.0, 20.0), 4, Color32::BLACK, 0.5);
        assert_eq!(dbl.vertices.len(), 8);
        let top_bottom = dbl.vertices[2].pos.y;
        let bot_top = dbl.vertices[4].pos.y;
        assert!(bot_top - top_bottom >= 1.0, "expected >=1px center gap, got {}", bot_top - top_bottom);

        let dark = crate::theme::palette_for(crate::theme::AppTheme::Dark);
        let hc = crate::theme::palette_for(crate::theme::AppTheme::HighContrast);
        assert_eq!(resolve_border_color_for_theme([0, 0, 0], dark), dark.text_weak);
        assert_eq!(resolve_border_color_for_theme([0, 0, 0], hc), hc.text);
        assert_eq!(
            resolve_border_color_for_theme([200, 30, 30], dark),
            Color32::from_rgb(200, 30, 30)
        );
    }

    #[test]
    fn dark_and_high_contrast_adapt_charcoal_borders_while_preserving_colors_and_paper() {
        let light = crate::theme::palette_for(crate::theme::AppTheme::Light);
        let eyecare = crate::theme::palette_for(crate::theme::AppTheme::EyeCare);
        let dark = crate::theme::palette_for(crate::theme::AppTheme::Dark);
        let hc = crate::theme::palette_for(crate::theme::AppTheme::HighContrast);
        let dark_paper = crate::grid::effective_grid_palette(dark, true);

        let dark_bg_lum =
            relative_luminance_rgb([dark.grid_bg.r(), dark.grid_bg.g(), dark.grid_bg.b()]);
        let contrast_with = |c: Color32, bg_lum: f32| -> f32 {
            let l = relative_luminance_rgb([c.r(), c.g(), c.b()]);
            let (hi, lo) = if l >= bg_lum { (l, bg_lum) } else { (bg_lum, l) };
            (hi + 0.05) / (lo + 0.05)
        };

        // 暗黑与高对比主题下，极深炭灰边框（#222222 / #333333 / #1F2937）自动适配为可读浅色
        for rgb in [[34, 34, 34], [51, 51, 51], [31, 41, 55], [64, 64, 64]] {
            let adapted_dark = resolve_border_color_for_theme(rgb, dark);
            assert_ne!(
                adapted_dark,
                Color32::from_rgb(rgb[0], rgb[1], rgb[2]),
                "dark mode must lift charcoal border {rgb:?}"
            );
            assert!(
                contrast_with(adapted_dark, dark_bg_lum) >= 5.0,
                "dark border contrast too low for {rgb:?}: {:?}",
                adapted_dark
            );
            assert_eq!(
                resolve_border_color_for_theme(rgb, hc),
                hc.text,
                "high contrast must lift charcoal border {rgb:?} to hc.text"
            );
            // 浅色、护眼与深色亮纸模式下保持原始深色边框
            assert_eq!(
                resolve_border_color_for_theme(rgb, light),
                Color32::from_rgb(rgb[0], rgb[1], rgb[2])
            );
            assert_eq!(
                resolve_border_color_for_theme(rgb, eyecare),
                Color32::from_rgb(rgb[0], rgb[1], rgb[2])
            );
            assert_eq!(
                resolve_border_color_for_theme(rgb, dark_paper),
                Color32::from_rgb(rgb[0], rgb[1], rgb[2])
            );
        }
        assert_eq!(
            resolve_border_color_for_theme([0, 0, 0], dark_paper),
            Color32::BLACK,
            "paper canvas in dark mode must preserve pure black borders"
        );

        // 显式彩色边框与中亮灰色边框在深色模式下原样保留
        for rgb in [[200, 30, 30], [0, 0, 255], [0, 128, 0], [180, 180, 180]] {
            assert_eq!(
                resolve_border_color_for_theme(rgb, dark),
                Color32::from_rgb(rgb[0], rgb[1], rgb[2]),
                "explicit color border {rgb:?} should be preserved"
            );
        }
    }
}
