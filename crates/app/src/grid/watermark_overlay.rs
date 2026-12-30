//! 编辑区可视防泄密水印覆盖层（零交互拦截、严格裁剪在网格正文区内、自动适配深浅主题）。
//!
//! 复用工作表 `PageSetup::watermark`（[`sheetcore::page::WatermarkConfig`]），
//! 在编辑区单元格之上以低不透明度斜向居中或交错平铺绘制，不拦截任何鼠标点击/框选/滚轮事件，
//! 也不溢出到列标、行号、功能区或状态栏。

use eframe::egui::{self, Color32, Pos2, Rect, Vec2};
use sheetcore::page::WatermarkConfig;

/// 平铺模式下单帧绘制的水印瓦片硬上限，防止极端小字号配合超大画布拖慢帧率。
const MAX_WATERMARK_TILES: usize = 256;

/// 计算感知相对亮度（0.0 = 纯黑，1.0 = 纯白）。
#[inline]
fn perceived_luminance(rgb: [u8; 3]) -> f32 {
    (0.2126_f32 * f32::from(rgb[0])
        + 0.7152_f32 * f32::from(rgb[1])
        + 0.0722_f32 * f32::from(rgb[2]))
        / 255.0_f32
}

/// 根据当前画布明暗主题解析水印最终半透明颜色：
/// - 深色画布下，若原色偏暗则柔和提亮至浅灰蓝，保留原色倾向且确保防泄密文字清晰可辨；
/// - 浅色画布下，若原色接近纯白则略微压暗，避免水印完全消失；
/// - 按 egui / ClearType 渲染管的 gamma 空间预乘约定生成 `Color32`（`src_rgb = rgb * alpha`），
///   避免 `from_rgba_unmultiplied` 的线性空间预乘在浅色背景上把灰字混合过曝为纯白。
pub(crate) fn resolve_watermark_color(rgb: [u8; 3], opacity: f32, is_dark: bool) -> Color32 {
    let lum = perceived_luminance(rgb);
    let adjusted = if is_dark {
        if lum < 0.56_f32 {
            let target = [212.0_f32, 220.0_f32, 232.0_f32];
            let lift = ((0.72_f32 - lum) / 0.72_f32).clamp(0.55_f32, 0.88_f32);
            [
                (f32::from(rgb[0]) + (target[0] - f32::from(rgb[0])) * lift)
                    .round()
                    .clamp(0.0_f32, 255.0_f32) as u8,
                (f32::from(rgb[1]) + (target[1] - f32::from(rgb[1])) * lift)
                    .round()
                    .clamp(0.0_f32, 255.0_f32) as u8,
                (f32::from(rgb[2]) + (target[2] - f32::from(rgb[2])) * lift)
                    .round()
                    .clamp(0.0_f32, 255.0_f32) as u8,
            ]
        } else {
            rgb
        }
    } else if lum > 0.90_f32 {
        [120, 134, 154]
    } else {
        rgb
    };

    let eff_opacity = if is_dark {
        opacity.clamp(0.06_f32, 0.85_f32)
    } else {
        opacity.clamp(0.02_f32, 0.85_f32)
    };
    let a8 = (eff_opacity * 255.0_f32).round().clamp(4.0_f32, 217.0_f32) as u8;
    let alpha = f32::from(a8) / 255.0_f32;
    let max_c = f32::from(a8);
    Color32::from_rgba_premultiplied(
        (f32::from(adjusted[0]) * alpha)
            .round()
            .clamp(0.0_f32, max_c) as u8,
        (f32::from(adjusted[1]) * alpha)
            .round()
            .clamp(0.0_f32, max_c) as u8,
        (f32::from(adjusted[2]) * alpha)
            .round()
            .clamp(0.0_f32, max_c) as u8,
        a8,
    )
}

/// 计算单条居中或满区交错平铺水印的中心落点列表（供渲染与单元测试共用）。
pub(crate) fn compute_watermark_centers(
    grid_rect: Rect,
    text_size: Vec2,
    angle_deg: f32,
    tiled: bool,
    zoom: f32,
) -> Vec<Pos2> {
    if !grid_rect.is_positive() || grid_rect.width() <= 4.0 || grid_rect.height() <= 4.0 {
        return Vec::new();
    }
    if !tiled {
        return vec![grid_rect.center()];
    }

    let z = zoom.clamp(0.25_f32, 4.0_f32);
    let rad = angle_deg.to_radians();
    let (sin_a, cos_a) = (rad.sin().abs(), rad.cos().abs());
    let tw = text_size.x.max(12.0);
    let th = text_size.y.max(10.0);
    let rot_w = tw * cos_a + th * sin_a;
    let rot_h = tw * sin_a + th * cos_a;

    let step_x = (rot_w + 96.0_f32 * z).max(176.0_f32 * z);
    let step_y = (rot_h + 72.0_f32 * z).max(128.0_f32 * z);

    // Reserve a share of the budget for every row before drawing the first
    // tile. Stopping midway through a scan leaves the lower viewport blank.
    let nx = (grid_rect.width() / step_x).ceil().max(1.0);
    let ny = (grid_rect.height() / step_y).ceil().max(1.0);
    let count = (nx * ny).min(MAX_WATERMARK_TILES as f32) as usize;
    let rows = ((count as f32 * ny / nx).sqrt().round() as usize).clamp(1, count);
    let mut out = Vec::with_capacity(count);
    for row in 0..rows {
        let cols = (row + 1) * count / rows - row * count / rows;
        let y = grid_rect.top() + grid_rect.height() * (row as f32 + 0.5) / rows as f32;
        let shift = if cols == 1 { 0.5 } else if row % 2 == 0 { 0.3 } else { 0.7 };
        for col in 0..cols {
            let x = grid_rect.left() + grid_rect.width() * (col as f32 + shift) / cols as f32;
            out.push(Pos2::new(x, y));
        }
    }

    out
}

/// 在网格正文区 `grid_rect` 上绘制被动半透明防泄密水印层（零指针事件拦截、严格裁剪）。
pub(crate) fn paint_grid_watermark(
    painter: &egui::Painter,
    grid_rect: Rect,
    cfg: &WatermarkConfig,
    is_dark: bool,
    zoom: f32,
) {
    if !cfg.is_active() || !zoom.is_finite() {
        return;
    }
    let clip = grid_rect.intersect(painter.clip_rect());
    if !clip.is_positive() || clip.width() <= 4.0 || clip.height() <= 4.0 {
        return;
    }

    let z = zoom.clamp(0.25_f32, 4.0_f32);
    let px_size = (cfg.font_size.clamp(12.0_f32, 120.0_f32) * z)
        .clamp(10.0_f32, 180.0_f32)
        .round();
    let col = resolve_watermark_color(cfg.color, cfg.opacity, is_dark);
    let font = crate::ui_kit::bold_in(painter.ctx(), px_size);
    let wp = painter.with_clip_rect(clip);
    let galley = wp.layout_no_wrap(cfg.text.trim().to_owned(), font, col);
    let gsize = galley.size();
    if gsize.x <= 0.5 || gsize.y <= 0.5 {
        return;
    }

    let angle_deg = if cfg.angle_deg.is_finite() {
        cfg.angle_deg.clamp(-85.0_f32, 85.0_f32)
    } else {
        35.0_f32
    };
    let angle = -angle_deg.to_radians();
    let (sa, ca) = angle.sin_cos();
    let hx = gsize.x * 0.5_f32;
    let hy = gsize.y * 0.5_f32;
    let dx = hx * ca - hy * sa;
    let dy = hx * sa + hy * ca;

    let centers = compute_watermark_centers(grid_rect, gsize, angle_deg, cfg.tiled, z);
    for ctr in centers {
        let origin = Pos2::new(ctr.x - dx, ctr.y - dy);
        wp.add(egui::Shape::Text(
            egui::epaint::TextShape::new(origin, galley.clone(), col).with_angle(angle),
        ));
    }
}

/// 当用户点击「视图 → 编辑区水印」而当前工作表尚未配置任何水印文字时，
/// 自动写入一套清爽低打扰的防泄密默认配置（返回 `true` 表示已自动补齐默认值）。
pub(crate) fn default_grid_watermark_if_empty(
    cfg: &mut WatermarkConfig,
    user_name: &str,
) -> bool {
    if cfg.is_active() {
        return false;
    }
    if !cfg.text.trim().is_empty() {
        cfg.opacity = 0.16_f32;
        return true;
    }
    let clean_user = user_name.trim();
    cfg.text = if clean_user.is_empty() {
        crate::i18n::pick("内部资料 · 请勿外传", "CONFIDENTIAL").to_owned()
    } else if crate::i18n::is_en() {
        format!("{clean_user} · CONFIDENTIAL")
    } else {
        format!("{clean_user} · 内部资料")
    };
    cfg.font_size = 34.0_f32;
    cfg.angle_deg = 32.0_f32;
    cfg.color = [100, 116, 139];
    cfg.opacity = 0.16_f32;
    cfg.tiled = true;
    true
}

/// 切换「视图 → 编辑区水印」后的状态栏提示文案。
pub(crate) fn grid_watermark_status_hint(
    enabled: bool,
    seeded: bool,
    cfg: &WatermarkConfig,
) -> String {
    if !enabled {
        return crate::i18n::pick("已关闭编辑区水印", "Grid watermark hidden").to_owned();
    }
    let text = cfg.text.trim();
    if seeded {
        if crate::i18n::is_en() {
            format!("Grid watermark enabled ({text}) — customize in Print Preview → Watermark Studio")
        } else {
            format!("已开启编辑区水印（{text}），可在「打印预览 → 水印工作室」自定义文字与透明度")
        }
    } else if crate::i18n::is_en() {
        format!("Grid watermark shown ({text})")
    } else {
        format!("已开启编辑区水印（{text}）")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paint_and_collect(
        grid_rect: Rect,
        cfg: &WatermarkConfig,
        is_dark: bool,
        zoom: f32,
    ) -> Vec<egui::epaint::ClippedShape> {
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
            ..Default::default()
        };
        let out = ctx.run(input, |ctx| {
            let painter = ctx.layer_painter(egui::LayerId::new(
                egui::Order::Foreground,
                egui::Id::new("wm_overlay_test"),
            ));
            paint_grid_watermark(&painter, grid_rect, cfg, is_dark, zoom);
        });
        out.shapes
            .into_iter()
            .filter(|cs| matches!(cs.shape, egui::Shape::Text(_)))
            .collect()
    }

    #[test]
    fn empty_or_zero_opacity_watermark_is_noop() {
        let _env = crate::test_env::TestEnv::new("watermark-overlay-noop");
        let rect = Rect::from_min_size(Pos2::new(40.0, 30.0), Vec2::new(800.0, 500.0));
        let empty = WatermarkConfig::default();
        assert!(paint_and_collect(rect, &empty, false, 1.0).is_empty());

        let invisible = WatermarkConfig {
            text: "机密".into(),
            opacity: 0.0,
            ..Default::default()
        };
        assert!(paint_and_collect(rect, &invisible, false, 1.0).is_empty());

        let whitespace = WatermarkConfig {
            text: "   ".into(),
            opacity: 0.2,
            ..Default::default()
        };
        assert!(paint_and_collect(rect, &whitespace, true, 1.0).is_empty());
    }

    #[test]
    fn watermark_clips_strictly_inside_grid_rect() {
        let _env = crate::test_env::TestEnv::new("watermark-overlay-clip");
        let grid_rect = Rect::from_min_max(Pos2::new(48.0, 120.0), Pos2::new(960.0, 720.0));
        let cfg = WatermarkConfig {
            text: "内部机密 · 张三".into(),
            font_size: 40.0,
            angle_deg: 35.0,
            color: [100, 116, 139],
            opacity: 0.18,
            tiled: true,
        };
        let shapes = paint_and_collect(grid_rect, &cfg, false, 1.0);
        assert!(shapes.len() >= 4, "tiled watermark should emit multiple tiles");
        for cs in &shapes {
            assert!(
                cs.clip_rect.min.x >= grid_rect.min.x - 0.01
                    && cs.clip_rect.min.y >= grid_rect.min.y - 0.01
                    && cs.clip_rect.max.x <= grid_rect.max.x + 0.01
                    && cs.clip_rect.max.y <= grid_rect.max.y + 0.01,
                "watermark clip_rect {:?} bled outside grid_rect {:?}",
                cs.clip_rect,
                grid_rect
            );
        }
    }

    fn gamma_unpremultiply(col: Color32) -> [u8; 3] {
        let a = f32::from(col.a()) / 255.0_f32;
        if a <= 0.0_f32 {
            return [0, 0, 0];
        }
        [
            (f32::from(col.r()) / a).round().clamp(0.0_f32, 255.0_f32) as u8,
            (f32::from(col.g()) / a).round().clamp(0.0_f32, 255.0_f32) as u8,
            (f32::from(col.b()) / a).round().clamp(0.0_f32, 255.0_f32) as u8,
        ]
    }

    #[test]
    fn dark_theme_lifts_dark_watermark_color_for_legibility() {
        let dark_rgb = [24, 28, 36];
        let light_col = resolve_watermark_color(dark_rgb, 0.18, false);
        let dark_col = resolve_watermark_color(dark_rgb, 0.18, true);

        // Gamma-space premultiplied channels must never exceed alpha (prevents white blowout).
        assert!(light_col.r() <= light_col.a() && light_col.g() <= light_col.a() && light_col.b() <= light_col.a());
        assert!(dark_col.r() <= dark_col.a() && dark_col.g() <= dark_col.a() && dark_col.b() <= dark_col.a());

        let lum_light = perceived_luminance(gamma_unpremultiply(light_col));
        let lum_dark = perceived_luminance(gamma_unpremultiply(dark_col));
        assert!(lum_light < 0.25, "light theme keeps dark gray tint: lum={lum_light}");
        assert!(
            lum_dark > 0.55,
            "dark theme must lift very dark gray for legibility: lum={lum_dark}"
        );
        assert!(dark_col.a() >= 15);

        // Compositing Light watermark over white cells must remain strictly darker than white.
        let light_over_white = Color32::WHITE.blend(light_col);
        assert!(
            light_over_white.r() <= 242 && light_over_white.g() <= 242 && light_over_white.b() <= 242,
            "light watermark over white must darken cells, got {light_over_white:?}"
        );

        // Default Light slate ([100, 116, 139] @ 0.16) must blend crisply on white & blue headers,
        // and lift legibly over Dark canvas (#16181D).
        let default_light = resolve_watermark_color([100, 116, 139], 0.16, false);
        let default_over_white = Color32::WHITE.blend(default_light);
        assert!(
            default_over_white.r() <= 242,
            "default light watermark must stay visible on white cells, got {default_over_white:?}"
        );
        let default_over_blue = Color32::from_rgb(37, 99, 235).blend(default_light);
        assert!(
            default_over_blue.r() < 90 && default_over_blue.b() < 245,
            "default light watermark must not erase blue headers to white, got {default_over_blue:?}"
        );
        let default_dark = resolve_watermark_color([100, 116, 139], 0.16, true);
        let default_over_dark = Color32::from_rgb(22, 24, 29).blend(default_dark);
        assert!(
            default_over_dark.r() >= 40,
            "default dark watermark must be legible over dark canvas, got {default_over_dark:?}"
        );

        let near_white_light = resolve_watermark_color([252, 252, 252], 0.2, false);
        assert!(
            perceived_luminance(gamma_unpremultiply(near_white_light)) < 0.75,
            "near-white watermark on light canvas should be gently darkened"
        );
        assert!(
            Color32::WHITE.blend(near_white_light).r() <= 242,
            "near-white fallback on light canvas must darken white cells"
        );
    }

    #[test]
    fn single_vs_tiled_layout_bounds_and_cap() {
        let grid_rect = Rect::from_min_max(Pos2::new(50.0, 100.0), Pos2::new(1050.0, 700.0));
        let single = compute_watermark_centers(grid_rect, Vec2::new(220.0, 42.0), 35.0, false, 1.0);
        assert_eq!(single, vec![grid_rect.center()]);

        let tiled = compute_watermark_centers(grid_rect, Vec2::new(140.0, 32.0), 30.0, true, 1.0);
        assert!(tiled.len() > 4 && tiled.len() <= MAX_WATERMARK_TILES);
        assert!(tiled.iter().any(|p| p.x < grid_rect.center().x));
        assert!(tiled.iter().any(|p| p.x > grid_rect.center().x));
        assert!(tiled.iter().any(|p| p.y < grid_rect.center().y));
        assert!(tiled.iter().any(|p| p.y > grid_rect.center().y));

        // Extreme huge viewport with small text must stay bounded by MAX_WATERMARK_TILES.
        let huge = Rect::from_min_size(Pos2::ZERO, Vec2::new(20_000.0, 20_000.0));
        let capped = compute_watermark_centers(huge, Vec2::new(20.0, 12.0), 0.0, true, 0.25);
        assert_eq!(capped.len(), MAX_WATERMARK_TILES);
    }

    #[test]
    fn default_seeding_preserves_existing_and_populates_empty() {
        let mut cfg = WatermarkConfig::default();
        assert!(default_grid_watermark_if_empty(&mut cfg, "财务审核"));
        assert!(cfg.is_active());
        assert!(cfg.text.contains("财务审核"));
        assert!(cfg.tiled);

        // Second call is a no-op because watermark is already active.
        let saved = cfg.clone();
        assert!(!default_grid_watermark_if_empty(&mut cfg, "其他人"));
        assert_eq!(cfg, saved);

        // Existing text with zero opacity restores opacity without overwriting text.
        cfg.opacity = 0.0;
        assert!(default_grid_watermark_if_empty(&mut cfg, "其他人"));
        assert_eq!(cfg.text, saved.text);
        assert!(cfg.is_active());
    }

    #[test]
    fn m10_toggle_grid_watermark_on_protected_sheet_preserves_warning_and_rolls_back_pref() {
        let _env = crate::test_env::TestEnv::new("m10-watermark-protected");
        let ctx = egui::Context::default();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        app.workspace.has_open_workbook = true;
        app.app.prefs.grid_watermark = false;
        app.wb.sheets[0].page.watermark = WatermarkConfig::default();
        app.wb.sheets[0].protection =
            Some(sheetcore::protection::SheetProtection::new_with_password("pw"));

        let undo_before = app.undo.depth();
        app.toggle_grid_watermark();

        assert!(
            !app.app.prefs.grid_watermark,
            "prefs.grid_watermark must roll back to false when seeding fails on protected sheet"
        );
        assert!(
            !app.wb.sheets[0].page.watermark.is_active(),
            "protected sheet watermark must remain inactive"
        );
        assert_eq!(app.undo.depth(), undo_before);
        assert!(
            !app.status.contains("已开启编辑区水印（）"),
            "protection warning must not be overwritten with empty-parens enabled status: {}",
            app.status
        );
        assert!(
            app.status.contains("保护") || app.status.contains("受保护"),
            "expected worksheet protection warning in status, got: {}",
            app.status
        );

        // When a protected sheet ALREADY has an active watermark, toggling display on/off works locally.
        app.wb.sheets[0].page.watermark = WatermarkConfig {
            text: "机密审阅".into(),
            opacity: 0.16,
            ..Default::default()
        };
        app.toggle_grid_watermark();
        assert!(app.app.prefs.grid_watermark);
        assert!(app.status.contains("机密审阅"), "{}", app.status);
        app.toggle_grid_watermark();
        assert!(!app.app.prefs.grid_watermark);
    }
}

#[cfg(test)]
#[test]
fn m4x_1152_budget_reaches_all_four_corners_at_quarter_zoom() {
    for size in [Vec2::new(1920., 900.), Vec2::new(3840., 2160.)] {
        let rect = Rect::from_min_size(Pos2::new(40., 25.), size);
        let tiles = compute_watermark_centers(rect, Vec2::new(40., 12.), 30., true, 0.25);
        assert_eq!(tiles.len(), MAX_WATERMARK_TILES);
        assert!(tiles.iter().all(|p| rect.contains(*p)));
        for x in [rect.left(), rect.right()] {
            for y in [rect.top(), rect.bottom()] {
                assert!(
                    tiles
                        .iter()
                        .any(|p| (p.x - x).abs() < size.x / 8. && (p.y - y).abs() < size.y / 12.)
                );
            }
        }
    }
}
