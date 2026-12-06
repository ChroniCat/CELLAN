//! 条件格式的图标集绘制：箭头（彩色/灰色）、红绿灯、等级、旗帜、符号、标志、四分之一圆、红黑、方块。

use std::f32::consts::{FRAC_PI_2, FRAC_PI_4, TAU};

use eframe::egui::{self, Color32, Pos2, Rect, Stroke, Vec2};
use sheetcore::cf::{IconMark, IconStyle};

fn level_colors(levels: u8) -> Vec<Color32> {
    // 从低到高：红 → 黄 → 绿（与 Excel 图标集 idx=0 最低档、idx=levels-1 最高档一致）
    let red = Color32::from_rgb(230, 46, 46);
    let orange = Color32::from_rgb(245, 130, 32);
    let yellow = Color32::from_rgb(242, 190, 18);
    let light_green = Color32::from_rgb(132, 198, 66);
    let green = Color32::from_rgb(16, 168, 78);
    match levels {
        2 => vec![red, green],
        3 => vec![red, yellow, green],
        4 => vec![red, yellow, light_green, green],
        _ => vec![red, orange, yellow, light_green, green],
    }
}

fn traffic_light_color(idx: u8, levels: u8) -> Color32 {
    let black = Color32::from_rgb(42, 42, 42);
    let red = Color32::from_rgb(230, 46, 46);
    let yellow = Color32::from_rgb(242, 190, 18);
    let green = Color32::from_rgb(16, 168, 78);
    match levels {
        4 => [black, red, yellow, green][idx.min(3) as usize],
        2 => [red, green][idx.min(1) as usize],
        _ => [red, yellow, green][idx.min(2) as usize],
    }
}

fn red_to_black_color(idx: u8, levels: u8) -> Color32 {
    let palette = [
        Color32::from_rgb(45, 45, 45),
        Color32::from_rgb(140, 140, 140),
        Color32::from_rgb(240, 150, 150),
        Color32::from_rgb(220, 38, 38),
    ];
    let n = levels.max(1) as usize;
    let pos = if n <= 1 {
        palette.len() - 1
    } else {
        (idx as usize * (palette.len() - 1)) / (n - 1)
    };
    palette[pos.min(palette.len() - 1)]
}

/// Exact Excel arrow direction angles in screen radians (`0` = right, `-PI/2` = up, `+PI/2` = down).
fn arrow_angle(idx: u8, levels: u8) -> f32 {
    match levels {
        0..=2 => {
            if idx == 0 {
                FRAC_PI_2
            } else {
                -FRAC_PI_2
            }
        }
        3 => match idx {
            0 => FRAC_PI_2,
            1 => 0.0,
            _ => -FRAC_PI_2,
        },
        4 => match idx {
            0 => FRAC_PI_2,
            1 => FRAC_PI_4,
            2 => -FRAC_PI_4,
            _ => -FRAC_PI_2,
        },
        _ => match idx {
            0 => FRAC_PI_2,
            1 => FRAC_PI_4,
            2 => 0.0,
            3 => -FRAC_PI_4,
            _ => -FRAC_PI_2,
        },
    }
}

/// Draws a crisp 7-vertex stemmed arrow rotated by `angle` around `center`.
/// Filled via 2 convex polygons (head triangle + stem quad) to avoid concave triangulation
/// artifacts, then outlined with a single 7-vertex closed contour for contrast.
fn draw_stemmed_arrow(
    painter: &egui::Painter,
    center: Pos2,
    size: f32,
    angle: f32,
    fill: Color32,
    outline: Stroke,
) {
    let (sin, cos) = angle.sin_cos();
    let rot = |x: f32, y: f32| -> Pos2 {
        Pos2::new(center.x + x * cos - y * sin, center.y + x * sin + y * cos)
    };

    let r = size * 0.45;
    let head_base_x = r * 0.05;
    let head_half_w = r * 0.88;
    let stem_half_w = r * 0.34;
    // Slight overlap inside the head triangle prevents subpixel hairline gaps between stem and head.
    let stem_end_x = head_base_x + r * 0.08;

    let head = vec![
        rot(r, 0.0),
        rot(head_base_x, head_half_w),
        rot(head_base_x, -head_half_w),
    ];
    let stem = vec![
        rot(stem_end_x, -stem_half_w),
        rot(stem_end_x, stem_half_w),
        rot(-r, stem_half_w),
        rot(-r, -stem_half_w),
    ];
    let contour = vec![
        rot(r, 0.0),
        rot(head_base_x, head_half_w),
        rot(head_base_x, stem_half_w),
        rot(-r, stem_half_w),
        rot(-r, -stem_half_w),
        rot(head_base_x, -stem_half_w),
        rot(head_base_x, -head_half_w),
    ];

    painter.add(egui::Shape::convex_polygon(stem, fill, Stroke::NONE));
    painter.add(egui::Shape::convex_polygon(head, fill, Stroke::NONE));
    painter.add(egui::Shape::closed_line(contour, outline));
}

pub fn draw_icon(painter: &egui::Painter, cell: Rect, mark: &IconMark) {
    if cell.width() < 10.0 || cell.height() < 8.0 {
        return;
    }

    let size = (cell.height() - 5.0).min(cell.width() - 6.0).clamp(7.0, 16.0);
    let cx = (cell.min.x + 3.0 + size * 0.5).min(cell.center().x);
    let center = Pos2::new(cx, cell.center().y);
    let box_rect = Rect::from_center_size(center, Vec2::splat(size));

    let pal = crate::theme::palette();
    let is_dark = pal.theme.is_dark();
    let outline_color = if is_dark {
        Color32::from_white_alpha(120)
    } else {
        Color32::from_black_alpha(90)
    };
    let outline = Stroke::new(0.75_f32, outline_color);

    let colors = level_colors(mark.levels);
    let color = colors
        .get(mark.idx as usize)
        .copied()
        .unwrap_or(Color32::from_rgb(120, 120, 120));

    match mark.style {
        IconStyle::Arrows => {
            let angle = arrow_angle(mark.idx, mark.levels);
            draw_stemmed_arrow(painter, center, size, angle, color, outline);
        }
        IconStyle::ArrowsGray => {
            let angle = arrow_angle(mark.idx, mark.levels);
            let gray = if is_dark {
                Color32::from_rgb(168, 176, 188)
            } else {
                Color32::from_rgb(122, 130, 142)
            };
            draw_stemmed_arrow(painter, center, size, angle, gray, outline);
        }
        IconStyle::TrafficLights => {
            let rad = size * 0.5 - 0.5;
            let light_col = traffic_light_color(mark.idx, mark.levels);
            painter.circle_filled(center, rad, light_col);
            painter.circle_stroke(center, rad, outline);
        }
        IconStyle::Rating => {
            // Standard Excel 4Rating lights 1..=4 of 4 bars; 5Rating lights 0..=4 of 4 bars.
            let bars = 4usize;
            let lit = if mark.levels >= 5 {
                (mark.idx as usize).min(bars)
            } else {
                (mark.idx as usize + 1).min(bars)
            };
            let gap = (size * 0.08).clamp(0.75, 1.25);
            let bw = ((size - gap * (bars as f32 - 1.0)) / bars as f32).max(1.0);
            let active = if pal.theme == crate::theme::AppTheme::HighContrast {
                pal.info_fg
            } else if is_dark {
                Color32::from_rgb(96, 165, 250)
            } else {
                Color32::from_rgb(68, 114, 196)
            };
            let idle = if pal.theme == crate::theme::AppTheme::HighContrast {
                Color32::from_rgb(92, 92, 92)
            } else if is_dark {
                Color32::from_rgb(72, 80, 96)
            } else {
                Color32::from_rgb(205, 210, 218)
            };
            for b in 0..bars {
                let bh = size * (0.28 + 0.72 * (b as f32 + 1.0) / bars as f32);
                let x = box_rect.min.x + b as f32 * (bw + gap);
                let r = Rect::from_min_max(
                    Pos2::new(x, box_rect.max.y - bh),
                    Pos2::new(x + bw, box_rect.max.y),
                );
                painter.rect_filled(r, 0.5, if b < lit { active } else { idle });
            }
        }
        IconStyle::Flags => {
            let pole_col = if is_dark {
                Color32::from_rgb(185, 192, 204)
            } else {
                Color32::from_rgb(80, 86, 96)
            };
            let pole_w = (size * 0.11).clamp(1.2, 1.8);
            let pole = Rect::from_min_size(
                Pos2::new(box_rect.min.x + 0.5, box_rect.min.y),
                Vec2::new(pole_w, size),
            );
            painter.rect_filled(pole, 0.0, pole_col);
            let flag = Rect::from_min_size(
                Pos2::new(pole.max.x - 0.3, box_rect.min.y + 0.5),
                Vec2::new((size - pole_w - 0.5).max(3.0), size * 0.56),
            );
            painter.rect(flag, 0.5, color, outline, egui::StrokeKind::Inside);
        }
        IconStyle::Symbols => {
            let rad = size * 0.5 - 0.5;
            painter.circle_filled(center, rad, color);
            painter.circle_stroke(center, rad, outline);

            let last = mark.levels.saturating_sub(1);
            let sw = (size * 0.14).clamp(1.2, 2.0);
            if mark.idx == 0 {
                // Vector X cross
                let d = rad * 0.44;
                let st = Stroke::new(sw, Color32::WHITE);
                painter.line_segment(
                    [
                        Pos2::new(center.x - d, center.y - d),
                        Pos2::new(center.x + d, center.y + d),
                    ],
                    st,
                );
                painter.line_segment(
                    [
                        Pos2::new(center.x + d, center.y - d),
                        Pos2::new(center.x - d, center.y + d),
                    ],
                    st,
                );
            } else if mark.idx >= last {
                // Vector checkmark polyline
                let pts = vec![
                    Pos2::new(center.x - rad * 0.48, center.y + rad * 0.02),
                    Pos2::new(center.x - rad * 0.12, center.y + rad * 0.38),
                    Pos2::new(center.x + rad * 0.50, center.y - rad * 0.34),
                ];
                painter.add(egui::Shape::line(pts, Stroke::new(sw, Color32::WHITE)));
            } else {
                // Vector exclamation bar + dot
                let fg = Color32::from_rgb(45, 45, 45);
                painter.line_segment(
                    [
                        Pos2::new(center.x, center.y - rad * 0.48),
                        Pos2::new(center.x, center.y + rad * 0.10),
                    ],
                    Stroke::new(sw, fg),
                );
                painter.circle_filled(
                    Pos2::new(center.x, center.y + rad * 0.42),
                    (sw * 0.55).max(0.8),
                    fg,
                );
            }
        }
        IconStyle::Signs => {
            // Excel 3Signs: idx 0 = red diamond, idx 1 = yellow upward triangle, idx 2 = green circle.
            let rad = size * 0.5 - 0.5;
            if mark.idx == 0 {
                let red = Color32::from_rgb(230, 46, 46);
                let diamond = vec![
                    Pos2::new(center.x, center.y - rad),
                    Pos2::new(center.x + rad, center.y),
                    Pos2::new(center.x, center.y + rad),
                    Pos2::new(center.x - rad, center.y),
                ];
                painter.add(egui::Shape::convex_polygon(diamond, red, outline));
            } else if mark.idx == 1 {
                let yellow = Color32::from_rgb(242, 190, 18);
                let tri = vec![
                    Pos2::new(center.x, center.y - rad),
                    Pos2::new(center.x + rad, center.y + rad * 0.85),
                    Pos2::new(center.x - rad, center.y + rad * 0.85),
                ];
                painter.add(egui::Shape::convex_polygon(tri, yellow, outline));
            } else {
                let green = Color32::from_rgb(16, 168, 78);
                painter.circle_filled(center, rad, green);
                painter.circle_stroke(center, rad, outline);
            }
        }
        IconStyle::Quarters => {
            let rad = size * 0.5 - 0.5;
            let bg = if is_dark {
                Color32::from_rgb(56, 62, 74)
            } else {
                Color32::from_rgb(230, 234, 240)
            };
            let fill = if is_dark {
                Color32::from_rgb(218, 224, 236)
            } else {
                Color32::from_rgb(48, 56, 70)
            };
            let ring = if is_dark {
                Color32::from_rgb(168, 176, 190)
            } else {
                Color32::from_rgb(82, 90, 104)
            };
            painter.circle_filled(center, rad, bg);
            let frac = if mark.levels <= 1 {
                1.0
            } else {
                (mark.idx as f32 / (mark.levels as f32 - 1.0)).clamp(0.0, 1.0)
            };
            if frac > 0.0 {
                // Single triangle-fan Mesh for the entire pie wedge.
                let segments: u32 = ((frac * 24.0).ceil() as u32).clamp(4, 24);
                let sweep = frac * TAU;
                let mut mesh = egui::Mesh::default();
                mesh.colored_vertex(center, fill);
                for k in 0..=segments {
                    let a = -FRAC_PI_2 + sweep * (k as f32 / segments as f32);
                    mesh.colored_vertex(
                        Pos2::new(center.x + rad * a.cos(), center.y + rad * a.sin()),
                        fill,
                    );
                }
                for k in 0..segments {
                    mesh.add_triangle(0, 1 + k, 2 + k);
                }
                painter.add(egui::Shape::mesh(mesh));
            }
            painter.circle_stroke(center, rad, Stroke::new(0.85_f32, ring));
        }
        IconStyle::RedToBlack => {
            let rad = size * 0.5 - 0.5;
            painter.circle_filled(center, rad, red_to_black_color(mark.idx, mark.levels));
            painter.circle_stroke(center, rad, outline);
        }
        IconStyle::Boxes => {
            // 2x2 four-square meter: 5Boxes lights 0..=4 squares; <=4 levels lights 1..=4 squares.
            let lit = if mark.levels >= 5 {
                (mark.idx as usize).min(4)
            } else {
                (mark.idx as usize + 1).min(4)
            };
            let active = if pal.theme == crate::theme::AppTheme::HighContrast {
                pal.info_fg
            } else if is_dark {
                Color32::from_rgb(86, 160, 250)
            } else {
                Color32::from_rgb(52, 114, 198)
            };
            let idle_fill = if is_dark {
                Color32::from_rgb(44, 50, 62)
            } else {
                Color32::from_rgb(236, 240, 246)
            };
            let idle_stroke = Stroke::new(
                0.85_f32,
                if is_dark {
                    Color32::from_rgb(120, 130, 148)
                } else {
                    Color32::from_rgb(148, 158, 172)
                },
            );
            let inner = box_rect.shrink(0.5);
            let gap = (size * 0.12).clamp(1.0, 2.0);
            let sq = ((inner.width() - gap) * 0.5).max(2.0);
            for k in 0..4usize {
                let col = (k % 2) as f32;
                let row = (k / 2) as f32;
                let r = Rect::from_min_size(
                    Pos2::new(inner.min.x + col * (sq + gap), inner.min.y + row * (sq + gap)),
                    Vec2::splat(sq),
                );
                if k < lit {
                    painter.rect(r, 1.0, active, outline, egui::StrokeKind::Inside);
                } else {
                    painter.rect(r, 1.0, idle_fill, idle_stroke, egui::StrokeKind::Inside);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::{AppTheme, set_current_theme};

    fn render_icon(cell: Rect, mark: &IconMark) -> Vec<egui::Shape> {
        let ctx = egui::Context::default();
        let mut raw = egui::RawInput::default();
        raw.screen_rect = Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(200.0, 100.0)));
        let out = ctx.run(raw, |ctx| {
            let p = ctx.layer_painter(egui::LayerId::new(
                egui::Order::Foreground,
                egui::Id::new("cf_icon_test"),
            ));
            draw_icon(&p, cell, mark);
        });
        out.shapes.into_iter().map(|c| c.shape).collect()
    }

    fn mk(style: IconStyle, levels: u8, idx: u8) -> IconMark {
        IconMark {
            rule: (0, 0),
            style,
            levels,
            idx,
            show_value: true,
        }
    }

    #[test]
    fn skips_tiny_cells_and_handles_all_styles_across_themes() {
        let tiny = Rect::from_min_size(Pos2::ZERO, Vec2::new(9.0, 20.0));
        assert!(render_icon(tiny, &mk(IconStyle::Arrows, 3, 2)).is_empty());
        let short = Rect::from_min_size(Pos2::ZERO, Vec2::new(50.0, 7.0));
        assert!(render_icon(short, &mk(IconStyle::TrafficLights, 3, 1)).is_empty());

        let styles = [
            (IconStyle::Arrows, 5),
            (IconStyle::ArrowsGray, 4),
            (IconStyle::TrafficLights, 4),
            (IconStyle::Rating, 5),
            (IconStyle::Flags, 3),
            (IconStyle::Symbols, 3),
            (IconStyle::Signs, 3),
            (IconStyle::Quarters, 5),
            (IconStyle::RedToBlack, 4),
            (IconStyle::Boxes, 5),
        ];
        let cell = Rect::from_min_size(Pos2::new(4.0, 4.0), Vec2::new(72.0, 22.0));
        for theme in AppTheme::ALL {
            set_current_theme(theme);
            for (style, levels) in styles {
                for idx in 0..levels {
                    let shapes = render_icon(cell, &mk(style, levels, idx));
                    assert!(!shapes.is_empty(), "{theme:?} {style:?} {idx}/{levels}");
                }
            }
        }
        set_current_theme(AppTheme::Light);
    }

    #[test]
    fn arrows_and_arrows_gray_use_exact_angles_and_two_convex_parts() {
        set_current_theme(AppTheme::Light);
        assert!((arrow_angle(0, 3) - FRAC_PI_2).abs() < 1e-5);
        assert!((arrow_angle(1, 3) - 0.0).abs() < 1e-5);
        assert!((arrow_angle(2, 3) + FRAC_PI_2).abs() < 1e-5);

        assert!((arrow_angle(0, 4) - FRAC_PI_2).abs() < 1e-5);
        assert!((arrow_angle(1, 4) - FRAC_PI_4).abs() < 1e-5);
        assert!((arrow_angle(2, 4) + FRAC_PI_4).abs() < 1e-5);
        assert!((arrow_angle(3, 4) + FRAC_PI_2).abs() < 1e-5);

        assert!((arrow_angle(0, 5) - FRAC_PI_2).abs() < 1e-5);
        assert!((arrow_angle(1, 5) - FRAC_PI_4).abs() < 1e-5);
        assert!((arrow_angle(2, 5) - 0.0).abs() < 1e-5);
        assert!((arrow_angle(3, 5) + FRAC_PI_4).abs() < 1e-5);
        assert!((arrow_angle(4, 5) + FRAC_PI_2).abs() < 1e-5);

        let cell = Rect::from_min_size(Pos2::ZERO, Vec2::new(60.0, 20.0));
        let shapes = render_icon(cell, &mk(IconStyle::ArrowsGray, 5, 3));
        let paths: Vec<_> = shapes
            .iter()
            .filter_map(|s| match s {
                egui::Shape::Path(p) => Some(p),
                _ => None,
            })
            .collect();
        // 4-vertex stem + 3-vertex head + 7-vertex closed outline
        assert_eq!(paths.len(), 3);
        assert_eq!(paths[0].points.len(), 4);
        assert_eq!(paths[1].points.len(), 3);
        assert_eq!(paths[2].points.len(), 7);
        assert_eq!(paths[0].fill, Color32::from_rgb(122, 130, 142));
    }

    #[test]
    fn rating_boxes_traffic_signs_symbols_and_quarters_semantics() {
        set_current_theme(AppTheme::Light);
        let cell = Rect::from_min_size(Pos2::ZERO, Vec2::new(64.0, 20.0));

        // 5Rating: 4 bars, idx 0..=4 lights 0..=4 bars
        let active_rating = Color32::from_rgb(68, 114, 196);
        for idx in 0..5u8 {
            let shapes = render_icon(cell, &mk(IconStyle::Rating, 5, idx));
            let lit = shapes
                .iter()
                .filter(|s| matches!(s, egui::Shape::Rect(r) if r.fill == active_rating))
                .count();
            assert_eq!(lit, idx as usize);
        }
        // 4Rating: 4 bars, idx 0..=3 lights 1..=4 bars
        for idx in 0..4u8 {
            let shapes = render_icon(cell, &mk(IconStyle::Rating, 4, idx));
            let lit = shapes
                .iter()
                .filter(|s| matches!(s, egui::Shape::Rect(r) if r.fill == active_rating))
                .count();
            assert_eq!(lit, (idx + 1) as usize);
        }

        // 5Boxes: 4 squares, idx 0..=4 lights 0..=4 squares
        let active_box = Color32::from_rgb(52, 114, 198);
        for idx in 0..5u8 {
            let shapes = render_icon(cell, &mk(IconStyle::Boxes, 5, idx));
            let total = shapes
                .iter()
                .filter(|s| matches!(s, egui::Shape::Rect(_)))
                .count();
            let lit = shapes
                .iter()
                .filter(|s| matches!(s, egui::Shape::Rect(r) if r.fill == active_box))
                .count();
            assert_eq!(total, 4);
            assert_eq!(lit, idx as usize);
        }

        // 4TrafficLights: black -> red -> yellow -> green
        assert_eq!(traffic_light_color(0, 4), Color32::from_rgb(42, 42, 42));
        assert_eq!(traffic_light_color(1, 4), Color32::from_rgb(230, 46, 46));
        assert_eq!(traffic_light_color(2, 4), Color32::from_rgb(242, 190, 18));
        assert_eq!(traffic_light_color(3, 4), Color32::from_rgb(16, 168, 78));

        // 3Signs: diamond (4 pts) -> triangle (3 pts) -> circle
        let s0 = render_icon(cell, &mk(IconStyle::Signs, 3, 0));
        assert!(s0.iter().any(|s| matches!(s, egui::Shape::Path(p) if p.points.len() == 4)));
        let s1 = render_icon(cell, &mk(IconStyle::Signs, 3, 1));
        assert!(s1.iter().any(|s| matches!(s, egui::Shape::Path(p) if p.points.len() == 3)));
        let s2 = render_icon(cell, &mk(IconStyle::Signs, 3, 2));
        assert!(s2.iter().any(|s| matches!(s, egui::Shape::Circle(c) if c.fill == Color32::from_rgb(16, 168, 78))));

        // 3Symbols: pure vector, zero text glyphs
        for idx in 0..3u8 {
            let shapes = render_icon(cell, &mk(IconStyle::Symbols, 3, idx));
            assert!(!shapes.iter().any(|s| matches!(s, egui::Shape::Text(_))));
        }

        // 5Quarters: 0 meshes at idx=0, exactly 1 Mesh triangle fan at idx=1..=4
        for idx in 0..5u8 {
            let shapes = render_icon(cell, &mk(IconStyle::Quarters, 5, idx));
            let meshes = shapes
                .iter()
                .filter(|s| matches!(s, egui::Shape::Mesh(_)))
                .count();
            assert_eq!(meshes, if idx == 0 { 0 } else { 1 });
        }
    }
}
