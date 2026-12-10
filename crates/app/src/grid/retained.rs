//! Cached cell layout and rendering shared by the body and frozen panes.
use super::*;

pub(crate) struct CellRenderCtx<'a> {
    pub(crate) wb: &'a Workbook,
    pub(crate) sheet_idx: usize,
    pub(crate) layout_zoom: f32,
    pub(crate) font_zoom: f32,
    pub(crate) paint_scale: f32,
    pub(crate) show_formulas: bool,
    pub(crate) text_spill: bool,
    pub(crate) ec_bg: bool,
    pub(crate) ec_color: Color32,
    pub(crate) error_marks: &'a std::collections::HashSet<(u32, u32)>,
    pub(crate) net_site: Option<u32>,
    pub(crate) locks: &'a sheetcore::sync::LockTable,
    pub(crate) has_notes: bool,
    pub(crate) cf_map: &'a std::collections::HashMap<(u32, u32), sheetcore::cf::Overlay>,
    pub(crate) painter: &'a egui::Painter,
}

#[inline]
pub(super) fn hyperlink_color(pal: theme::ThemePalette) -> Color32 {
    match pal.theme.resolve() {
        theme::AppTheme::Light | theme::AppTheme::System => Color32::from_rgb(5, 99, 193),
        theme::AppTheme::EyeCare => Color32::from_rgb(14, 92, 168),
        theme::AppTheme::Dark => Color32::from_rgb(120, 186, 255),
        theme::AppTheme::HighContrast => Color32::from_rgb(120, 225, 255),
    }
}

#[inline]
pub(super) fn note_triangle_color(pal: theme::ThemePalette) -> Color32 {
    match pal.theme {
        theme::AppTheme::HighContrast => pal.err_fg,
        theme::AppTheme::Dark => Color32::from_rgb(248, 113, 113),
        _ => Color32::from_rgb(208, 32, 32),
    }
}

#[inline]
pub(super) fn relative_luminance(col: Color32) -> f32 {
    let ch = |u: u8| {
        let s = u as f32 / 255.0;
        if s <= 0.03928 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * ch(col.r()) + 0.7152 * ch(col.g()) + 0.0722 * ch(col.b())
}

#[inline]
pub(super) fn contrast_ratio(a: Color32, b: Color32) -> f32 {
    let (la, lb) = (relative_luminance(a), relative_luminance(b));
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

#[inline]
pub(super) fn resolve_cell_text_color(
    base_color: [u8; 3],
    is_link: bool,
    explicit_color: bool,
    is_cf_fill_only: bool,
    bg_fill: Option<Color32>,
    pal: theme::ThemePalette,
) -> Color32 {
    if is_link {
        let link = hyperlink_color(pal);
        if let Some(bg) = bg_fill
            && contrast_ratio(link, bg) < 2.6
        {
            return if relative_luminance(bg) < 0.24 {
                Color32::from_rgb(148, 210, 255)
            } else {
                Color32::from_rgb(5, 82, 168)
            };
        }
        return link;
    }
    if let Some(bg) = bg_fill {
        let fg = Color32::from_rgb(base_color[0], base_color[1], base_color[2]);
        let need_contrast_adapt = (!explicit_color && base_color == [0, 0, 0])
            || (is_cf_fill_only && contrast_ratio(fg, bg) < 3.0);
        if need_contrast_adapt {
            return if relative_luminance(bg) < 0.24 {
                if pal.theme == theme::AppTheme::HighContrast {
                    pal.text
                } else {
                    Color32::from_rgb(244, 246, 250)
                }
            } else {
                Color32::from_rgb(20, 24, 31)
            };
        }
        return fg;
    }
    if base_color == [0, 0, 0] && pal.theme.is_dark() {
        pal.default_cell_text
    } else {
        Color32::from_rgb(base_color[0], base_color[1], base_color[2])
    }
}

#[inline]
pub(super) fn theme_table_fill(
    is_header: bool,
    raw_rgb: Option<[u8; 3]>,
    pal: theme::ThemePalette,
) -> Option<Color32> {
    let rgb = raw_rgb?;
    let base = Color32::from_rgb(rgb[0], rgb[1], rgb[2]);
    match pal.theme.resolve() {
        theme::AppTheme::Light | theme::AppTheme::EyeCare | theme::AppTheme::System => Some(base),
        theme::AppTheme::Dark => {
            if is_header {
                Some(base.lerp_to_gamma(pal.header_bg, 0.24))
            } else {
                Some(pal.grid_bg.lerp_to_gamma(base, 0.16))
            }
        }
        theme::AppTheme::HighContrast => {
            if is_header {
                Some(pal.header_sel)
            } else {
                Some(pal.surface_subtle())
            }
        }
    }
}

#[inline]
pub(crate) fn has_filter_button_at(
    sh: &sheetcore::Sheet,
    merges: &grid_render_cache::MergeCache,
    r: u32,
    c: u32,
) -> bool {
    if sh.filter.is_none() && sh.tables.is_empty() {
        return false;
    }
    let merge_bottom = merges.at(r, c).map_or(r, |(_, _, mr2, _)| mr2);
    sh.filters().any(|f| {
        (f.range.0 == r || (r < f.range.0 && f.range.0 <= merge_bottom))
            && c >= f.range.1
            && c <= f.range.3
    })
}

impl SheetApp {
    pub(crate) fn draw_filter_funnel_styled(
        painter: &egui::Painter,
        rect: Rect,
        active: bool,
        hovered: bool,
    ) {
        let pal = theme::palette();
        let btn = Self::filter_button(rect);
        let fill = if hovered {
            if active {
                pal.accent_tint.lerp_to_gamma(pal.accent, 0.22)
            } else {
                pal.hover
            }
        } else if active {
            pal.accent_tint
        } else {
            pal.card_bg
        };
        let border = if hovered || active {
            pal.accent
        } else {
            pal.card_border
        };
        painter.rect_filled(btn, 2.5, fill);
        painter.rect_stroke(btn, 2.5, Stroke::new(1.0_f32, border), egui::StrokeKind::Inside);
        let c = btn.center();
        if active {
            let fg = if pal.theme == theme::AppTheme::HighContrast {
                pal.text
            } else {
                pal.accent
            };
            painter.add(egui::Shape::line(
                vec![
                    c + Vec2::new(-3.8, -3.2),
                    c + Vec2::new(3.8, -3.2),
                    c + Vec2::new(1.0, 0.3),
                    c + Vec2::new(1.0, 3.2),
                    c + Vec2::new(-1.0, 2.4),
                    c + Vec2::new(-1.0, 0.3),
                    c + Vec2::new(-3.8, -3.2),
                ],
                Stroke::new(1.1_f32, fg),
            ));
            painter.circle_filled(c + Vec2::new(3.6, 3.0), 1.6, pal.accent);
        } else {
            let fg = if hovered { pal.text } else { pal.text_weak };
            painter.add(egui::Shape::line(
                vec![
                    c + Vec2::new(-3.2, -1.2),
                    c + Vec2::new(0.0, 2.0),
                    c + Vec2::new(3.2, -1.2),
                ],
                Stroke::new(1.3_f32, fg),
            ));
        }
    }

    pub(crate) fn draw_filter_funnel(painter: &egui::Painter, rect: Rect, active: bool) {
        Self::draw_filter_funnel_styled(painter, rect, active, false);
    }

    pub(crate) fn record_filter_funnel(
        rec: &mut grid_render_cache::BatchRecorder,
        clip: Rect,
        rect: Rect,
        active: bool,
    ) {
        let pal = theme::palette();
        let button = Self::filter_button(rect);
        let c = button.center();
        let fill = if active { pal.accent_tint } else { pal.card_bg };
        let border = if active { pal.accent } else { pal.card_border };
        rec.push_overlay(clip, egui::Shape::rect_filled(button, 2.5, fill));
        rec.push_overlay(
            clip,
            egui::Shape::rect_stroke(button, 2.5, Stroke::new(1.0_f32, border), egui::StrokeKind::Inside),
        );
        if active {
            let fg = if pal.theme == theme::AppTheme::HighContrast {
                pal.text
            } else {
                pal.accent
            };
            rec.push_overlay(
                clip,
                egui::Shape::line(
                    vec![
                        c + Vec2::new(-3.8, -3.2),
                        c + Vec2::new(3.8, -3.2),
                        c + Vec2::new(1.0, 0.3),
                        c + Vec2::new(1.0, 3.2),
                        c + Vec2::new(-1.0, 2.4),
                        c + Vec2::new(-1.0, 0.3),
                        c + Vec2::new(-3.8, -3.2),
                    ],
                    Stroke::new(1.1_f32, fg),
                ),
            );
            rec.push_overlay(
                clip,
                egui::Shape::circle_filled(c + Vec2::new(3.6, 3.0), 1.6, pal.accent),
            );
        } else {
            rec.push_overlay(
                clip,
                egui::Shape::line(
                    vec![
                        c + Vec2::new(-3.2, -1.2),
                        c + Vec2::new(0.0, 2.0),
                        c + Vec2::new(3.2, -1.2),
                    ],
                    Stroke::new(1.3_f32, pal.text_weak),
                ),
            );
        }
    }

    /// 合并单元格的从格若位于合并块外沿（如 OOXML 把外框右/下边框存在从格上），
    /// 仅补充其外沿边框到去重构建器，不绘制任何合并块内部网格边。
    #[inline]
    pub(crate) fn record_merged_slave_borders(
        rc: &CellRenderCtx<'_>,
        cell_rect: Rect,
        r: u32,
        c: u32,
        merge: (u32, u32, u32, u32),
        border_builder: &mut grid_render_cache::QuadrantBorderBuilder,
    ) {
        let (mr1, mc1, mr2, mc2) = merge;
        if r > mr1 && r < mr2 && c > mc1 && c < mc2 {
            return;
        }
        let sh = rc.wb.sheet(rc.sheet_idx);
        let sid = sh.style_of(r, c);
        let ov = rc.cf_map.get(&(r, c));
        if sid == 0 && ov.and_then(|o| o.border.as_ref()).is_none() {
            return;
        }
        let mut bd = super::effective_borders(rc.wb.styles.get(sid).border, ov);
        if c != mc1 {
            bd[0].style = 0;
        }
        if c != mc2 {
            bd[1].style = 0;
        }
        if r != mr1 {
            bd[2].style = 0;
        }
        if r != mr2 {
            bd[3].style = 0;
        }
        if bd.iter().any(|b| b.style != 0) {
            border_builder.add_cell_borders(cell_rect, &bd);
        }
    }

    /// 计算单元格向左/向右可跨列溢出的额外像素跨度 `(left_extra_px, right_extra_px)`，
    /// 左右统一封顶 64 列并通过 `row_has_cell` 行内有序数组二分探测非空列，存入 `PreparedCell` 避免滚动重复扫描。
    pub(crate) fn compute_spill_lr(
        sh: &sheetcore::Sheet,
        caches: &mut grid_render_cache::Rules,
        r: u32,
        c: u32,
        align: Align2,
        zoom_scale: f32,
    ) -> (f32, f32) {
        let (mr1, mc1, mr2, mc2) = caches.merges.at(r, c).unwrap_or((r, c, r, c));
        let mut right_extra = 0.0f32;
        if align != Align2::RIGHT_CENTER {
            let max_col = mc2.saturating_add(64).min(16_383);
            let mut cc = mc2 + 1;
            while cc <= max_col {
                if sh.hidden_cols.contains(&cc) {
                    break;
                }
                let mut blocked = false;
                for rr in mr1..=mr2 {
                    if let Some((_, a, _, b)) = caches.merges.at(rr, cc) {
                        if !(a == mc1 && b == mc2) {
                            blocked = true;
                            break;
                        }
                    }
                    if caches.grid.row_has_cell(sh, rr, cc) {
                        blocked = true;
                        break;
                    }
                }
                if blocked {
                    break;
                }
                right_extra += sh.cols.size(cc) * zoom_scale;
                cc += 1;
            }
        }
        let mut left_extra = 0.0f32;
        if align == Align2::RIGHT_CENTER || align == Align2::CENTER_CENTER {
            let min_col = mc1.saturating_sub(64);
            let mut cc = mc1;
            while cc > min_col {
                let prev = cc - 1;
                if sh.hidden_cols.contains(&prev) {
                    break;
                }
                let mut blocked = false;
                for rr in mr1..=mr2 {
                    if let Some((_, a, _, b)) = caches.merges.at(rr, prev) {
                        if !(a == mc1 && b == mc2) {
                            blocked = true;
                            break;
                        }
                    }
                    if caches.grid.row_has_cell(sh, rr, prev) {
                        blocked = true;
                        break;
                    }
                }
                if blocked {
                    break;
                }
                cc = prev;
                left_extra += sh.cols.size(cc) * zoom_scale;
            }
        }
        (left_extra, right_extra)
    }

    #[inline]
    pub(crate) fn layout_cell_galley(
        painter: &egui::Painter,
        text: String,
        font: FontId,
        color: Color32,
        italic: bool,
        vert_align: u8,
        max_w: Option<f32>,
        halign: egui::Align,
    ) -> std::sync::Arc<egui::Galley> {
        grid_render_cache::layout_cell_galley_direct(
            painter, text, font, color, italic, vert_align, max_w, halign,
        )
    }

    /// 估算单元格当前宽度能容纳的「常规」格式字符上限（综合逻辑缩放、`paint_scale` 与字号）。
    #[inline]
    pub(crate) fn estimate_general_fit_cap(
        cell_w_px: f32,
        zoom_scale: f32,
        font_pt: f32,
    ) -> usize {
        let logical_w = cell_w_px / zoom_scale.max(0.01);
        let char_w = (8.0 * (font_pt.max(6.0) / 11.0)).max(4.5);
        ((logical_w - 5.0) / char_w).floor().clamp(1.0, 20.0) as usize
    }

    /// 对标 WPS/Excel：常规格式数字的真实字形宽度超过单元格可用宽度时，自动收起多余小数位
    /// （或切科学计数）直至放入格内；仅当连最短形式也放不下时才回退为 `###`。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn fit_general_number_galley(
        painter: &egui::Painter,
        date_system: sheetcore::model::DateSystem,
        val: &Value,
        fmt: &str,
        initial_cap: usize,
        available: f32,
        font: &FontId,
        color: Color32,
        italic: bool,
        vert_align: u8,
        txt: &mut String,
        g: &mut std::sync::Arc<egui::Galley>,
    ) {
        let Value::Number(n) = *val else {
            return;
        };
        if !n.is_finite() || !sheetcore::style::format_uses_general_for_number(fmt, n) {
            return;
        }
        let cur_chars = txt.chars().count();
        let mut try_cap = initial_cap.min(cur_chars).saturating_sub(1);
        let mut steps = 0u8;
        while try_cap >= 1 && g.size().x > available && steps < 12 {
            steps += 1;
            let shrunk = sheetcore::style::format_value_in_fit(date_system, val, fmt, try_cap);
            if shrunk != *txt {
                *txt = shrunk;
                *g = Self::layout_cell_galley(
                    painter,
                    txt.clone(),
                    font.clone(),
                    color,
                    italic,
                    vert_align,
                    None,
                    egui::Align::Min,
                );
            }
            if g.size().x <= available {
                break;
            }
            let est = ((try_cap as f32) * (available / g.size().x.max(1.0))).floor() as usize;
            let next_cap = est.min(try_cap.saturating_sub(1));
            if next_cap == try_cap {
                break;
            }
            try_cap = next_cap;
        }
    }

    pub(crate) fn overflow_hashes(
        painter: &egui::Painter,
        available: f32,
        font: FontId,
        color: Color32,
        italic: bool,
        vert_align: u8,
    ) -> std::sync::Arc<egui::Galley> {
        let hash = Self::layout_cell_galley(
            painter, "#".into(), font.clone(), color, italic, vert_align, None, egui::Align::Min,
        );
        let count = (available / hash.size().x.max(1.0)).floor() as usize;
        if count <= 1 {
            return hash;
        }
        Self::layout_cell_galley(
            painter, "#".repeat(count), font, color, italic, vert_align, None, egui::Align::Min,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn fit_general_number_galley_cached(
        caches: &mut grid_render_cache::Rules,
        painter: &egui::Painter,
        date_system: sheetcore::model::DateSystem,
        val: &Value,
        fmt: &str,
        initial_cap: usize,
        available: f32,
        font: &FontId,
        color: Color32,
        italic: bool,
        vert_align: u8,
        txt: &mut String,
        g: &mut std::sync::Arc<egui::Galley>,
    ) {
        let Value::Number(n) = *val else {
            return;
        };
        if !n.is_finite() || !sheetcore::style::format_uses_general_for_number(fmt, n) {
            return;
        }
        let cur_chars = txt.chars().count();
        let mut try_cap = initial_cap.min(cur_chars).saturating_sub(1);
        let mut steps = 0u8;
        while try_cap >= 1 && g.size().x > available && steps < 12 {
            steps += 1;
            let shrunk = sheetcore::style::format_value_in_fit(date_system, val, fmt, try_cap);
            if shrunk != *txt {
                *txt = shrunk;
                *g = caches.cell_galley(painter, txt, font, color, italic, vert_align);
            }
            if g.size().x <= available {
                break;
            }
            let est = ((try_cap as f32) * (available / g.size().x.max(1.0))).floor() as usize;
            let next_cap = est.min(try_cap.saturating_sub(1));
            if next_cap == try_cap {
                break;
            }
            try_cap = next_cap;
        }
    }

    pub(crate) fn overflow_hashes_cached(
        caches: &mut grid_render_cache::Rules,
        painter: &egui::Painter,
        available: f32,
        font: &FontId,
        color: Color32,
        italic: bool,
        vert_align: u8,
    ) -> std::sync::Arc<egui::Galley> {
        let hash = caches.cell_galley(painter, "#", font, color, italic, vert_align);
        let count = (available / hash.size().x.max(1.0)).floor() as usize;
        if count <= 1 {
            return hash;
        }
        let repeated = "#".repeat(count);
        caches.cell_galley(painter, &repeated, font, color, italic, vert_align)
    }

    pub(crate) fn append_pattern_to_mesh(
        mesh: &mut egui::Mesh,
        rect: Rect,
        pat: &sheetcore::style_ext::FillPattern,
    ) {
        let kind = pat.kind.as_str();
        if kind == "solid" || kind == "none" || kind.is_empty() || rect.width() < 2.0 || rect.height() < 2.0 {
            return;
        }
        let fg = pat.fg.unwrap_or([120, 128, 138]);
        let is_dark = kind.starts_with("dark");
        let is_medium = kind.starts_with("medium");
        let alpha = if is_dark { 220 } else if is_medium { 185 } else { 170 };
        let col = Color32::from_rgba_unmultiplied(fg[0], fg[1], fg[2], alpha);
        let stroke_w = if is_dark { 1.6f32 } else { 0.85f32 };
        let step = if is_dark { 5.0f32 } else { 4.5f32 };
        let horiz = kind.contains("Horizontal") || kind.contains("Grid");
        let vert = kind.contains("Vertical") || kind.contains("Grid");
        let diag_up = kind.contains("Up") || kind.contains("Trellis");
        let diag_dn = kind.contains("Down") || kind.contains("Trellis");
        let line_style = if is_dark { 2u8 } else { 7u8 };
        if horiz {
            let mut y = rect.min.y + step * 0.5;
            while y < rect.max.y {
                mesh.add_colored_rect(
                    Rect::from_min_max(
                        egui::pos2(rect.min.x, y),
                        egui::pos2(rect.max.x, (y + stroke_w).min(rect.max.y)),
                    ),
                    col,
                );
                y += step;
            }
        }
        if vert {
            let mut x = rect.min.x + step * 0.5;
            while x < rect.max.x {
                mesh.add_colored_rect(
                    Rect::from_min_max(
                        egui::pos2(x, rect.min.y),
                        egui::pos2((x + stroke_w).min(rect.max.x), rect.max.y),
                    ),
                    col,
                );
                x += step;
            }
        }
        if diag_up || diag_dn {
            let dstep = step * 1.4;
            let cw = rect.width();
            let ch = rect.height();
            let span = cw + ch;
            let mut d = 0.0f32;
            while d < span {
                if diag_up {
                    let p1 = egui::pos2(rect.min.x + (d - ch).max(0.0), rect.min.y + d.min(ch));
                    let p2 = egui::pos2(rect.min.x + d.min(cw), rect.min.y + (d - cw).max(0.0));
                    if p1.distance_sq(p2) > 0.25 {
                        border_lines::append_to_mesh(mesh, p1, p2, line_style, col, 1.0);
                    }
                }
                if diag_dn {
                    let p1 = egui::pos2(rect.min.x + (d - ch).max(0.0), rect.max.y - d.min(ch));
                    let p2 = egui::pos2(rect.min.x + d.min(cw), rect.max.y - (d - cw).max(0.0));
                    if p1.distance_sq(p2) > 0.25 {
                        border_lines::append_to_mesh(mesh, p1, p2, line_style, col, 1.0);
                    }
                }
                d += dstep;
            }
        }
        if !horiz && !vert && !diag_up && !diag_dn {
            // 区分 5 档网点密度：darkGray (75%) / mediumGray (50%) / lightGray (25%) / gray125 (12.5%) / gray0625 (6.25%)
            let (dot_step, dot_sz) = match kind {
                "darkGray" => (2.5f32, 1.8f32),
                "mediumGray" => (3.0f32, 1.5f32),
                "lightGray" => (4.0f32, 1.2f32),
                "gray125" => (5.0f32, 1.1f32),
                "gray0625" => (6.5f32, 1.0f32),
                _ => (4.0f32, 1.1f32),
            };
            let mut row = 0usize;
            let mut y = rect.min.y + 1.0;
            while y < rect.max.y - 0.5 {
                let mut x = rect.min.x + if row % 2 == 0 { 1.0 } else { 1.0 + dot_step * 0.5 };
                while x < rect.max.x - 0.5 {
                    let w = dot_sz.min((rect.max.x - x).max(0.0));
                    let h = dot_sz.min((rect.max.y - y).max(0.0));
                    if w > 0.1 && h > 0.1 {
                        mesh.add_colored_rect(
                            Rect::from_min_size(egui::pos2(x, y), egui::vec2(w, h)),
                            col,
                        );
                    }
                    x += dot_step;
                }
                y += dot_step;
                row += 1;
            }
        }
    }

    pub(crate) fn build_prepared_cell(
        rc: &CellRenderCtx<'_>,
        caches: &mut grid_render_cache::Rules,
        rect: Rect,
        r: u32,
        c: u32,
        spark_idx: Option<usize>,
    ) -> grid_render_cache::PreparedCell {
        let sh = rc.wb.sheet(rc.sheet_idx);
        let pal = theme::palette();
        let ov = rc.cf_map.get(&(r, c));
        let sid = sh.style_of(r, c);
        let st = rc.wb.styles.get(sid);
        let pattern = rc
            .wb
            .styles
            .display_pattern_of(sid)
            .map(std::borrow::Cow::into_owned);
        let (table_header, table_fill) = if sh.tables.is_empty() {
            (false, None)
        } else if let Some(t) = sh
            .tables
            .iter()
            .find(|t| r >= t.range.0 && r <= t.range.2 && c >= t.range.1 && c <= t.range.3)
        {
            let (hdr_rgb, _, stripe_even, stripe_odd, _) =
                sheetcore::table::table_style_palette(&t.style_name);
            let th = t.header_row && r == t.range.0;
            let fill = if st.fill.is_none() {
                if th {
                    theme_table_fill(true, Some(hdr_rgb), pal)
                } else if t.header_row {
                    let row_rgb = if (r - t.range.0 - 1) % 2 == 1 {
                        stripe_even
                    } else {
                        stripe_odd
                    };
                    theme_table_fill(false, row_rgb, pal)
                } else {
                    None
                }
            } else {
                None
            };
            (th, fill)
        } else {
            (false, None)
        };
        let pivot_vis = if rc.wb.pivots.is_empty() {
            None
        } else {
            rc.wb
                .pivots
                .iter()
                .find(|p| p.target_sheet == rc.sheet_idx && p.last_meta.contains(r, c))
                .and_then(|p| p.render_cell_style(r, c))
        };
        let cell_bg = if let Some(p) = &pattern {
            if !p.kind.is_empty() && p.kind != "solid" && p.kind != "none" {
                p.bg
            } else {
                st.fill
            }
        } else {
            st.fill
        };
        let bg_fill = ov
            .and_then(|o| o.fill)
            .or(cell_bg)
            .map(|rgb| Color32::from_rgb(rgb[0], rgb[1], rgb[2]))
            .or(table_fill)
            .or_else(|| {
                pivot_vis
                    .and_then(|pv| pv.fill)
                    .map(|rgb| Color32::from_rgb(rgb[0], rgb[1], rgb[2]))
            });
        let cf_bar = ov.and_then(|o| {
            o.bar_ext.or_else(|| {
                o.bar.map(|(t, color)| sheetcore::cf::BarOverlay {
                    start: 0.0,
                    end: t.clamp(0.0, 1.0),
                    axis: None,
                    color,
                    is_neg: false,
                    show_value: true,
                })
            })
        });
        let diagonal = st.diagonal.as_ref().map(|d| {
            (
                sheetcore::style::Border::from_ooxml_name(&d.style),
                border_lines::resolve_border_color(d.color),
                d.up,
                d.down,
            )
        });

        let w_rect = rect.width();
        let h_rect = rect.height();
        let zoom_scale = rc.layout_zoom * rc.paint_scale;
        let underline_code = if st.underline && !st.accounting_underline {
            if st.double_underline { 2u8 } else { 1u8 }
        } else {
            0u8
        };

        let cell_opt = sh.get(r, c);
        let has_link = !sh.hyperlinks.is_empty() && sh.hyperlinks.contains_key(&(r, c));
        let has_rich = !sh.rich.is_empty() && sh.rich.contains_key(&(r, c));
        let mut depends_on_row_neighbors = false;

        let mut accounting_line = None;
        let text = if let Some(cell) = cell_opt.as_deref() {
            let cap = Self::estimate_general_fit_cap(w_rect, zoom_scale, st.size);
            let hide_for_icon = ov
                .and_then(|o| o.icon.as_ref())
                .is_some_and(|m| !m.show_value)
                || ov
                    .and_then(|o| o.bar_ext)
                    .is_some_and(|b| !b.show_value);
            let formula_hidden = sh.protection.is_some() && st.hidden;
            let showing_formula = rc.show_formulas && !formula_hidden && cell.formula.is_some();
            let mut txt = if hide_for_icon {
                String::new()
            } else if showing_formula {
                match &cell.formula {
                    Some(f) if f.starts_with('=') => f.to_string(),
                    Some(f) => format!("={f}"),
                    None => sheetcore::style::format_value_in_fit(
                        rc.wb.date_system,
                        &cell.value,
                        &st.format,
                        cap,
                    ),
                }
            } else {
                sheetcore::style::format_value_in_fit(
                    rc.wb.date_system,
                    &cell.value,
                    &st.format,
                    cap,
                )
            };
            sheetcore::display::normalize_cell_line_breaks(&mut txt, st.wrap);
            if txt.is_empty() {
                grid_render_cache::PreparedText::Empty
            } else {
                let cf_bold = ov.map(|o| o.bold).unwrap_or(false);
                let cf_italic = ov.map(|o| o.italic).unwrap_or(false);
                let fmt_color = sheetcore::style::format_color(&cell.value, &st.format);
                let mut base_color = ov.and_then(|o| o.color).or(fmt_color).unwrap_or(st.color);
                let mut explicit_color = ov.and_then(|o| o.color).is_some()
                    || fmt_color.is_some()
                    || st.color != [0, 0, 0];
                if table_header && ov.is_none() {
                    if bg_fill.is_none_or(|bg| relative_luminance(bg) < 0.35) {
                        base_color = [255, 255, 255];
                    } else {
                        base_color = [20, 24, 31];
                    }
                    explicit_color = true;
                } else if ov.and_then(|o| o.color).is_none()
                    && fmt_color.is_none()
                    && st.fill.is_none()
                    && st.color == [0, 0, 0]
                    && let Some(pfg) = pivot_vis.and_then(|pv| pv.fg)
                {
                    base_color = pfg;
                    explicit_color = true;
                }
                let font_name = ov.and_then(|o| o.font.as_deref()).unwrap_or(st.font.as_str());
                let bold = st.bold
                    || cf_bold
                    || table_header
                    || pivot_vis.is_some_and(|pv| pv.bold);
                let italic = st.italic || cf_italic;
                let fs = (st.size * 4.0 / 3.0 * rc.paint_scale * rc.font_zoom).max(5.0);
                let (family, fs_bold, _) = if bold {
                    bold_font(font_name, fs)
                } else {
                    (cell_family(font_name), fs, false)
                };
                let font = FontId::new(fs_bold, family);
                let is_link = has_link;
                let is_cf_fill_only = ov.and_then(|o| o.fill).is_some() && ov.and_then(|o| o.color).is_none();
                let color = resolve_cell_text_color(
                    base_color,
                    is_link,
                    explicit_color,
                    is_cf_fill_only,
                    bg_fill,
                    pal,
                );
                if st.underline && st.accounting_underline {
                    accounting_line = Some((color, st.double_underline));
                }
                let align = cell_text_align(st.halign, &cell.value);
                let job_halign = match align {
                    Align2::CENTER_CENTER => egui::Align::Center,
                    Align2::RIGHT_CENTER => egui::Align::Max,
                    _ => egui::Align::Min,
                };
                let icon_shift = if ov.and_then(|o| o.icon.as_ref()).is_some() { 18.0 } else { 0.0 };
                let right_pad = if has_filter_button_at(sh, &caches.merges, r, c) { 20.0 } else { 6.0 };
                let indent_px = st.indent as f32 * st.size * (4.0 / 3.0) * 2.0;
                let usable_left = 6.0 + icon_shift;
                let usable_right = (w_rect - right_pad).max(usable_left);
                let center_anchor = if icon_shift > 0.0 || right_pad > 6.0 {
                    (usable_left + usable_right) * 0.5
                } else {
                    w_rect * 0.5
                };
                let tx = match align {
                    Align2::CENTER_CENTER => center_anchor,
                    Align2::RIGHT_CENTER => w_rect - right_pad,
                    _ => usable_left + indent_px,
                };
                let fit_bounds = Rect::from_min_max(
                    egui::pos2(if icon_shift > 0.0 { 18.0 } else { 1.0 }, 1.0),
                    egui::pos2((w_rect - if right_pad > 6.0 { 17.0 } else { 1.0 }).max(1.0), (h_rect - 1.0).max(1.0)),
                );
                let is_num_display = matches!(cell.value, Value::Number(_)) && !showing_formula;
                let multiline = st.wrap && (!is_num_display || txt.contains('\n'));
                let rich_runs = (has_rich && !st.vertical_text && st.rotation == 0)
                    .then(|| sh.rich.get(&(r, c)))
                    .flatten();
                let acct_split = if !showing_formula
                    && !multiline
                    && !st.vertical_text
                    && st.rotation == 0
                    && rich_runs.is_none()
                    && st.format.as_bytes().contains(&b'*')
                {
                    sheetcore::style::format_accounting_split(
                        rc.wb.date_system,
                        &cell.value,
                        &st.format,
                    )
                } else {
                    None
                };

                if let Some(runs) = rich_runs {
                    let max_w = (w_rect - 6.0 - right_pad - icon_shift - indent_px).max(8.0);
                    let mut job = egui::text::LayoutJob::default();
                    job.halign = job_halign;
                    job.wrap.max_width = if multiline { max_w } else { f32::INFINITY };
                    for run in runs {
                        let base_rsz = (run.size.unwrap_or(st.size) * 4.0 / 3.0 * rc.paint_scale * rc.font_zoom).max(5.0);
                        let rsz = if run.vert_align != 0 {
                            (base_rsz * 0.70).max(5.0)
                        } else {
                            base_rsz
                        };
                        let run_name = run.font.as_deref().unwrap_or(font_name);
                        let rb = run.bold || st.bold;
                        let ri = run.italic || italic;
                        let (rfam, rfsz, _) = if rb { bold_font(run_name, rsz) } else { (cell_family(run_name), rsz, false) };
                        let rc_col = run.color.map(|c| Color32::from_rgb(c[0], c[1], c[2])).unwrap_or(color);
                        job.append(
                            &run.text,
                            0.0,
                            egui::TextFormat {
                                font_id: FontId::new(rfsz, rfam),
                                color: rc_col,
                                italics: ri,
                                underline: if run.underline {
                                    Stroke::new(1.0_f32, rc_col)
                                } else {
                                    Stroke::NONE
                                },
                                strikethrough: if run.strikethrough {
                                    Stroke::new(1.0_f32, rc_col)
                                } else {
                                    Stroke::NONE
                                },
                                valign: match run.vert_align {
                                    1 => egui::Align::TOP,
                                    2 => egui::Align::BOTTOM,
                                    _ => egui::Align::Center,
                                },
                                ..Default::default()
                            },
                        );
                    }
                    // CR, LF, and space are one byte, so run ranges stay valid.
                    sheetcore::display::normalize_cell_line_breaks(&mut job.text, st.wrap);
                    let galley = rc.painter.layout_job(job);
                    let gh = galley.size().y;
                    let grect = galley.rect;
                    let x = match align {
                        Align2::CENTER_CENTER => {
                            let raw = center_anchor - (grect.min.x + grect.width() * 0.5);
                            if icon_shift > 0.0 { raw.max(usable_left - grect.min.x) } else { raw }
                        }
                        Align2::RIGHT_CENTER => w_rect - right_pad - grect.max.x,
                        _ => usable_left + indent_px - grect.min.x,
                    };
                    let y = if st.valign == 1 {
                        3.0
                    } else if st.valign == 3 {
                        (h_rect - 3.0 - gh).max(if multiline { 2.0 } else { -1e4 })
                    } else {
                        let c_y = h_rect * 0.5 - gh * 0.5;
                        if multiline { c_y.max(2.0) } else { c_y }
                    };
                    let fits = underline_code == 0
                        && !st.strikethrough
                        && fit_bounds
                            .contains_rect(galley.mesh_bounds.translate(egui::vec2(x, y)));
                    let spill_lr = if !multiline && !fits && rc.text_spill {
                        depends_on_row_neighbors = true;
                        Self::compute_spill_lr(sh, caches, r, c, align, zoom_scale)
                    } else {
                        (0.0, 0.0)
                    };
                    grid_render_cache::PreparedText::Rich {
                        galley,
                        offset: egui::vec2(x, y),
                        color,
                        fits,
                        spill_lr,
                        underline: underline_code,
                        strikethrough: st.strikethrough,
                        multiline,
                    }
                } else if let Some((left_txt, rep_ch, right_txt)) = acct_split {
                    let mut eff_font = font.clone();
                    let left_x = usable_left + indent_px;
                    let available = (w_rect - left_x - right_pad).max(0.0);
                    let mut left_g = (!left_txt.is_empty()).then(|| {
                        caches.cell_galley(rc.painter, &left_txt, &eff_font, color, italic, st.vert_align)
                    });
                    let mut right_g = (!right_txt.is_empty()).then(|| {
                        caches.cell_galley(rc.painter, &right_txt, &eff_font, color, italic, st.vert_align)
                    });
                    let width = |g: &Option<std::sync::Arc<egui::Galley>>| g.as_ref().map_or(0.0, |g| g.size().x);
                    let required = width(&left_g) + width(&right_g);
                    if st.shrink_to_fit && required > available {
                        eff_font.size = (font.size * available / required).max(5.0);
                        left_g = (!left_txt.is_empty()).then(|| {
                            caches.cell_galley(rc.painter, &left_txt, &eff_font, color, italic, st.vert_align)
                        });
                        right_g = (!right_txt.is_empty()).then(|| {
                            caches.cell_galley(rc.painter, &right_txt, &eff_font, color, italic, st.vert_align)
                        });
                    }
                    let overflow = is_num_display && width(&left_g) + width(&right_g) > available;
                    if overflow {
                        left_g = None;
                        right_g = Some(Self::overflow_hashes_cached(
                            caches, rc.painter, available, &eff_font, color, italic, st.vert_align,
                        ));
                    }
                    let lw = width(&left_g);
                    let rw = width(&right_g);
                    let gh = left_g
                        .as_ref()
                        .map_or(0.0, |g| g.size().y)
                        .max(right_g.as_ref().map_or(0.0, |g| g.size().y));
                    let right_x = (w_rect - right_pad - rw).max(left_x + lw);
                    let fill_g = if !overflow && rep_ch != ' ' {
                        let gap = (right_x - (left_x + lw)).max(0.0);
                        let mut rep_buf = [0u8; 4];
                        let rep_str = rep_ch.encode_utf8(&mut rep_buf);
                        let rep_w = caches
                            .cell_galley(rc.painter, rep_str, &eff_font, color, italic, st.vert_align)
                            .size()
                            .x
                            .max(2.0);
                        let cnt = (gap / rep_w).floor() as usize;
                        (cnt > 0).then(|| {
                            let s: String = std::iter::repeat_n(rep_ch, cnt.min(256)).collect();
                            (
                                left_x + lw,
                                caches.cell_galley(rc.painter, &s, &eff_font, color, italic, st.vert_align),
                            )
                        })
                    } else {
                        None
                    };
                    let vpad = ((h_rect - gh) * 0.5).clamp(1.0, 4.0);
                    let y = if st.valign == 1 {
                        vpad
                    } else if st.valign == 3 {
                        h_rect - vpad - gh
                    } else {
                        h_rect * 0.5 - gh * 0.5
                    };
                    let clip_bounds = fit_bounds;
                    let mut fits = !overflow;
                    if fits {
                        if let Some(g) = &left_g {
                            if !clip_bounds
                                .contains_rect(g.mesh_bounds.translate(egui::vec2(left_x, y)))
                            {
                                fits = false;
                            }
                        }
                    }
                    if fits {
                        if let Some((fx, g)) = &fill_g {
                            if !clip_bounds
                                .contains_rect(g.mesh_bounds.translate(egui::vec2(*fx, y)))
                            {
                                fits = false;
                            }
                        }
                    }
                    if fits {
                        if let Some(g) = &right_g {
                            if !clip_bounds
                                .contains_rect(g.mesh_bounds.translate(egui::vec2(right_x, y)))
                            {
                                fits = false;
                            }
                        }
                    }
                    if fits && underline_code > 0 {
                        let uy = y + gh - 1.0;
                        let u_bottom = if underline_code == 2 { uy + 2.5 } else { uy + 0.5 };
                        if left_x < clip_bounds.min.x
                            || right_x + rw > clip_bounds.max.x
                            || uy - 0.5 < clip_bounds.min.y
                            || u_bottom > clip_bounds.max.y
                        {
                            fits = false;
                        }
                    }
                    if fits && st.strikethrough {
                        let sy = y + gh * 0.52;
                        if left_x < clip_bounds.min.x
                            || right_x + rw > clip_bounds.max.x
                            || sy - 0.5 < clip_bounds.min.y
                            || sy + 0.5 > clip_bounds.max.y
                        {
                            fits = false;
                        }
                    }
                    grid_render_cache::PreparedText::Accounting {
                        left: left_g,
                        fill: fill_g,
                        right: right_g,
                        left_x,
                        right_x,
                        y,
                        color,
                        fits,
                        underline: underline_code,
                        strikethrough: st.strikethrough,
                    }
                } else if multiline && !st.vertical_text {
                    let max_w = (w_rect - 6.0 - right_pad - icon_shift - indent_px).max(8.0);
                    let galley = Self::layout_cell_galley(
                        rc.painter,
                        txt,
                        font,
                        color,
                        italic,
                        st.vert_align,
                        Some(max_w),
                        job_halign,
                    );
                    let gh = galley.size().y;
                    let grect = galley.rect;
                    let top = if st.valign == 1 {
                        3.0
                    } else if st.valign == 3 {
                        (h_rect - 3.0 - gh).max(2.0)
                    } else {
                        (h_rect * 0.5 - gh * 0.5).max(2.0)
                    };
                    let x = match align {
                        Align2::CENTER_CENTER => {
                            let raw = center_anchor - (grect.min.x + grect.width() * 0.5);
                            if icon_shift > 0.0 { raw.max(usable_left - grect.min.x) } else { raw }
                        }
                        Align2::RIGHT_CENTER => w_rect - right_pad - grect.max.x,
                        _ => usable_left + indent_px - grect.min.x,
                    };
                    let fits = underline_code == 0
                        && !st.strikethrough
                        && fit_bounds.contains_rect(galley.mesh_bounds.translate(egui::vec2(x, top)));
                    grid_render_cache::PreparedText::Multiline {
                        galley,
                        offset: egui::vec2(x, top),
                        color,
                        fits,
                        underline: underline_code,
                        strikethrough: st.strikethrough,
                    }
                } else {
                    let mut eff_font = font;
                    let mut g = caches.cell_galley(
                        rc.painter,
                        &txt,
                        &eff_font,
                        color,
                        italic,
                        st.vert_align,
                    );
                    if st.shrink_to_fit && !st.vertical_text && st.rotation == 0 && w_rect > 8.0 {
                        let avail_w = if icon_shift > 0.0 || right_pad > 6.0 {
                            (w_rect - 6.0 - right_pad - icon_shift - indent_px).max(4.0)
                        } else {
                            (w_rect - 8.0).max(4.0)
                        };
                        if g.size().x > avail_w && g.size().x > 1.0 {
                            eff_font.size = (eff_font.size * avail_w / g.size().x).max(5.0);
                            g = caches.cell_galley(
                                rc.painter,
                                &txt,
                                &eff_font,
                                color,
                                italic,
                                st.vert_align,
                            );
                        }
                    }
                    if is_num_display && !st.vertical_text && st.rotation == 0 && st.halign != 4 {
                        let available = (w_rect - right_pad - icon_shift - indent_px).max(0.0);
                        if g.size().x > available {
                            Self::fit_general_number_galley_cached(
                                caches,
                                rc.painter,
                                rc.wb.date_system,
                                &cell.value,
                                &st.format,
                                cap,
                                available,
                                &eff_font,
                                color,
                                italic,
                                st.vert_align,
                                &mut txt,
                                &mut g,
                            );
                        }
                        if g.size().x > available {
                            g = Self::overflow_hashes_cached(
                                caches, rc.painter, available, &eff_font, color, italic, st.vert_align,
                            );
                        }
                    }
                    let gw = g.size().x;
                    let gh = g.size().y;
                    let mut span_extra_w = 0.0f32;
                    if st.halign == 4 {
                        depends_on_row_neighbors = true;
                        let col_limit = (c + 32).min(16_383);
                        for nc in (c + 1)..=col_limit {
                            let blank = !caches.grid.row_has_cell(sh, r, nc);
                            let nst = rc.wb.styles.get(sh.style_of(r, nc));
                            if blank && nst.halign == 4 {
                                span_extra_w += sh.cols.size(nc) * zoom_scale;
                            } else {
                                break;
                            }
                        }
                    }
                    let x0 = if st.halign == 4 {
                        (w_rect + span_extra_w) * 0.5 - gw * 0.5
                    } else {
                        match align {
                            Align2::CENTER_CENTER => {
                                let raw = center_anchor - gw * 0.5;
                                if icon_shift > 0.0 { raw.max(usable_left) } else { raw }
                            }
                            Align2::RIGHT_CENTER => w_rect - right_pad - gw,
                            _ => tx,
                        }
                    };
                    let dy_va = match st.vert_align {
                        1 => -eff_font.size * 0.16,
                        2 => eff_font.size * 0.16,
                        _ => 0.0,
                    };
                    let vpad = ((h_rect - gh) * 0.5).clamp(1.0, 4.0);
                    let y0 = (if st.valign == 1 {
                        vpad
                    } else if st.valign == 3 {
                        h_rect - vpad - gh
                    } else {
                        h_rect * 0.5 - gh * 0.5
                    }) + dy_va;
                    if st.vertical_text {
                        let char_count = txt.chars().count();
                        let line_h = eff_font.size * 1.35;
                        let total = line_h * char_count as f32;
                        let mut yy = (h_rect * 0.5 - total * 0.5).max(1.0);
                        let mut out_chars = Vec::with_capacity(char_count);
                        for (idx, ch) in txt.char_indices() {
                            let slice = &txt[idx..idx + ch.len_utf8()];
                            let cg = caches.cell_galley(
                                rc.painter, slice, &eff_font, color, italic, st.vert_align,
                            );
                            let xx = center_anchor - cg.size().x * 0.5;
                            out_chars.push((xx, yy, cg));
                            yy += line_h;
                        }
                        let spill_lr = if rc.text_spill {
                            depends_on_row_neighbors = true;
                            Self::compute_spill_lr(sh, caches, r, c, align, zoom_scale)
                        } else {
                            (0.0, 0.0)
                        };
                        grid_render_cache::PreparedText::Vertical {
                            chars: out_chars.into(),
                            color,
                            spill_lr,
                        }
                    } else if st.rotation == 0 && st.halign == 5 && gw < (w_rect - 6.0 - right_pad - icon_shift) && g.job.text.chars().nth(1).is_some() {
                        let mut cg_list = Vec::new();
                        let mut sum_w = 0.0f32;
                        for (idx, ch) in g.job.text.char_indices() {
                            let slice = &g.job.text[idx..idx + ch.len_utf8()];
                            let cg = caches.cell_galley(
                                rc.painter, slice, &eff_font, color, italic, st.vert_align,
                            );
                            sum_w += cg.size().x;
                            cg_list.push(cg);
                        }
                        let gap = ((w_rect - 6.0 - right_pad - icon_shift - sum_w) / (cg_list.len() - 1) as f32).max(0.0);
                        let mut dx = usable_left;
                        let mut out_chars = Vec::with_capacity(cg_list.len());
                        for cg in cg_list {
                            let cw_g = cg.size().x;
                            out_chars.push((dx, y0, cg));
                            dx += cw_g + gap;
                        }
                        let spill_lr = if rc.text_spill {
                            depends_on_row_neighbors = true;
                            Self::compute_spill_lr(sh, caches, r, c, align, zoom_scale)
                        } else {
                            (0.0, 0.0)
                        };
                        grid_render_cache::PreparedText::Distributed {
                            chars: out_chars.into(),
                            color,
                            spill_lr,
                            underline: underline_code,
                            strikethrough: st.strikethrough,
                            text_x0: x0,
                            text_y0: y0,
                            text_w: gw,
                            text_h: gh,
                        }
                    } else {
                        let fits = st.rotation == 0
                            && st.halign < 4
                            && underline_code == 0
                            && !st.strikethrough
                            && !is_link
                            && fit_bounds.contains_rect(g.mesh_bounds.translate(egui::vec2(x0, y0)));
                        let spill_lr = if !fits && st.halign != 4 && rc.text_spill && !is_num_display {
                            depends_on_row_neighbors = true;
                            Self::compute_spill_lr(sh, caches, r, c, align, zoom_scale)
                        } else {
                            (0.0, 0.0)
                        };
                        let link_underline = is_link.then(|| (x0, y0 + gh - 2.0, gw));
                        grid_render_cache::PreparedText::Single {
                            galley: g,
                            offset: egui::vec2(x0, y0),
                            color,
                            fits,
                            spill_lr,
                            halign: st.halign,
                            span_extra_w,
                            underline: underline_code,
                            strikethrough: st.strikethrough,
                            link_underline,
                            rotation: st.rotation,
                        }
                    }
                }
            }
        } else {
            grid_render_cache::PreparedText::Empty
        };

        let cf_icon = ov.and_then(|o| o.icon.clone());

        let mut base_borders = st.border;
        if let Some(pv) = pivot_vis {
            for (edge, pb) in base_borders.iter_mut().zip(pv.borders) {
                if edge.style == 0
                    && let Some(b) = pb
                {
                    *edge = b;
                }
            }
        }

        let has_cell_image = cell_opt
            .as_deref()
            .and_then(|c| c.formula.as_deref())
            .is_some_and(super::canvas::formula_might_be_cell_image);

        grid_render_cache::PreparedCell {
            width_bits: w_rect.to_bits(),
            height_bits: h_rect.to_bits(),
            verified_rev: caches.grid.content_rev,
            style_id: sid,
            cf_overlay: ov.cloned(),
            cell_snap: cell_opt.map(|c| c.into_owned()),
            has_link,
            has_rich,
            depends_on_row_neighbors,
            bg_fill,
            pattern,
            cf_bar,
            diagonal,
            borders: super::effective_borders(base_borders, ov),
            cf_icon,
            accounting_line,
            spark_idx,
            has_cell_image,
            text,
        }
    }

    pub(crate) fn record_quadrant_cell(
        rc: &CellRenderCtx<'_>,
        caches: &mut grid_render_cache::Rules,
        quad_clip: Rect,
        spill_pane_clip: Rect,
        rect: Rect,
        r: u32,
        c: u32,
        fills_mesh: &mut egui::Mesh,
        text_rec: &mut grid_render_cache::BatchRecorder,
        border_builder: &mut grid_render_cache::QuadrantBorderBuilder,
        extra_sparks: &mut Vec<(Rect, Rect, usize)>,
        extra_icons: &mut Vec<(Rect, Rect, sheetcore::cf::IconMark)>,
    ) {
        enum ReuseAction {
            Hit,
            RefreshSpill { align: Align2 },
            Rebuild,
        }

        let wh = (rect.width().to_bits(), rect.height().to_bits());
        let cur_rev = caches.grid.content_rev;
        let sh = rc.wb.sheet(rc.sheet_idx);
        let spark_idx = caches.grid.spark_index(sh, r, c);
        // 快速路径：单次哈希查找命中并按 `content_rev` 增量校验，未改动单元格零重建、零二次查找；
        // 对未受影响行的溢出格与富文本格保留 `Arc<Galley>`，必要时仅原地重算 `spill_lr`！
        let action = if let Some(entry) = caches.grid.cells.get_mut(&(r, c)) {
            if (entry.width_bits, entry.height_bits) != wh {
                ReuseAction::Rebuild
            } else if entry.verified_rev == cur_rev {
                ReuseAction::Hit
            } else {
                let rich_ok = if sh.rich.is_empty() {
                    !entry.has_rich
                } else {
                    let cur_rich = sh.rich.get(&(r, c)).map(Vec::as_slice);
                    entry.has_rich == cur_rich.is_some()
                        && (!entry.has_rich
                            || caches.grid.rich_fps.get(&(r, c)).copied()
                                == grid_render_cache::rich_runs_fingerprint(cur_rich))
                };
                let core_valid = entry.style_id == sh.style_of(r, c)
                    && entry.spark_idx == spark_idx
                    && rich_ok
                    && entry.has_link
                        == (!sh.hyperlinks.is_empty() && sh.hyperlinks.contains_key(&(r, c)))
                    && grid_render_cache::cf_overlay_opt_eq(
                        entry.cf_overlay.as_ref(),
                        rc.cf_map.get(&(r, c)),
                    )
                    && grid_render_cache::cell_eq_fast(
                        entry.cell_snap.as_ref(),
                        sh.get(r, c).as_deref(),
                    );
                if !core_valid {
                    ReuseAction::Rebuild
                } else if !entry.depends_on_row_neighbors {
                    entry.verified_rev = cur_rev;
                    ReuseAction::Hit
                } else {
                    let (mr1, _, mr2, _) = caches.merges.at(r, c).unwrap_or((r, c, r, c));
                    let is_center_across = matches!(
                        entry.text,
                        grid_render_cache::PreparedText::Single { halign: 4, .. }
                    );
                    if grid_render_cache::RetainedGridCache::is_row_neighbors_clean(
                        caches.grid.row_neighbors_dirty_rev,
                        caches.grid.row_styles_dirty_rev,
                        &caches.grid.row_dirty_rev,
                        entry.verified_rev,
                        mr1,
                        mr2,
                        is_center_across,
                    ) {
                        entry.verified_rev = cur_rev;
                        ReuseAction::Hit
                    } else if !is_center_across {
                        let st = rc.wb.styles.get(entry.style_id);
                        let val = entry
                            .cell_snap
                            .as_ref()
                            .map_or(&Value::Empty, |cell| &cell.value);
                        ReuseAction::RefreshSpill {
                            align: cell_text_align(st.halign, val),
                        }
                    } else {
                        ReuseAction::Rebuild
                    }
                }
            }
        } else {
            ReuseAction::Rebuild
        };

        match action {
            ReuseAction::Hit => {
                if let Some(entry) = caches.grid.cells.get(&(r, c)) {
                    let has_cell_image = entry.has_cell_image;
                    Self::emit_prepared_cell(
                        rc,
                        entry,
                        quad_clip,
                        spill_pane_clip,
                        rect,
                        r,
                        c,
                        fills_mesh,
                        text_rec,
                        border_builder,
                        extra_sparks,
                        extra_icons,
                    );
                    if has_cell_image {
                        caches.grid.viewport.cell_image_candidates.push((r, c));
                    }
                    return;
                }
            }
            ReuseAction::RefreshSpill { align } => {
                let new_spill = Self::compute_spill_lr(
                    sh,
                    caches,
                    r,
                    c,
                    align,
                    rc.layout_zoom * rc.paint_scale,
                );
                if let Some(entry) = caches.grid.cells.get_mut(&(r, c)) {
                    match &mut entry.text {
                        grid_render_cache::PreparedText::Single { spill_lr, .. }
                        | grid_render_cache::PreparedText::Rich { spill_lr, .. }
                        | grid_render_cache::PreparedText::Vertical { spill_lr, .. }
                        | grid_render_cache::PreparedText::Distributed { spill_lr, .. } => {
                            *spill_lr = new_spill;
                        }
                        _ => {}
                    }
                    entry.verified_rev = cur_rev;
                }
                if let Some(entry) = caches.grid.cells.get(&(r, c)) {
                    let has_cell_image = entry.has_cell_image;
                    Self::emit_prepared_cell(
                        rc,
                        entry,
                        quad_clip,
                        spill_pane_clip,
                        rect,
                        r,
                        c,
                        fills_mesh,
                        text_rec,
                        border_builder,
                        extra_sparks,
                        extra_icons,
                    );
                    if has_cell_image {
                        caches.grid.viewport.cell_image_candidates.push((r, c));
                    }
                    return;
                }
            }
            ReuseAction::Rebuild => {}
        }

        let built = Self::build_prepared_cell(rc, caches, rect, r, c, spark_idx);
        if built.has_cell_image {
            caches.grid.viewport.cell_image_candidates.push((r, c));
        }
        Self::emit_prepared_cell(
            rc,
            &built,
            quad_clip,
            spill_pane_clip,
            rect,
            r,
            c,
            fills_mesh,
            text_rec,
            border_builder,
            extra_sparks,
            extra_icons,
        );
        if built.has_rich {
            if let Some(fp) =
                grid_render_cache::rich_runs_fingerprint(sh.rich.get(&(r, c)).map(Vec::as_slice))
            {
                caches.grid.rich_fps.insert((r, c), fp);
            }
        } else {
            caches.grid.rich_fps.remove(&(r, c));
        }
        caches.grid.cells.insert((r, c), built);
    }

    #[inline]
    pub(crate) fn emit_prepared_cell(
        rc: &CellRenderCtx<'_>,
        entry: &grid_render_cache::PreparedCell,
        quad_clip: Rect,
        spill_pane_clip: Rect,
        rect: Rect,
        r: u32,
        c: u32,
        fills_mesh: &mut egui::Mesh,
        text_rec: &mut grid_render_cache::BatchRecorder,
        border_builder: &mut grid_render_cache::QuadrantBorderBuilder,
        extra_sparks: &mut Vec<(Rect, Rect, usize)>,
        extra_icons: &mut Vec<(Rect, Rect, sheetcore::cf::IconMark)>,
    ) {
        if let Some(fill) = entry.bg_fill {
            fills_mesh.add_colored_rect(rect, fill);
        }
        if let Some(pat) = &entry.pattern {
            Self::append_pattern_to_mesh(fills_mesh, rect, pat);
        }
        if let Some(bar) = entry.cf_bar {
            let inner = if rect.width() > 6.0 && rect.height() > 6.0 {
                rect.shrink2(Vec2::new(2.0, 2.0))
            } else {
                rect.shrink(1.0)
            };
            let x0 = inner.min.x + inner.width() * bar.start.clamp(0.0, 1.0);
            let x1 = inner.min.x + inner.width() * bar.end.clamp(0.0, 1.0);
            let w = (x1 - x0).max(0.0);
            if w > 0.5 && inner.height() > 0.5 {
                let bar_rect = Rect::from_min_max(egui::pos2(x0, inner.min.y), egui::pos2(x1, inner.max.y));
                let col = Color32::from_rgba_unmultiplied(bar.color[0], bar.color[1], bar.color[2], 165);
                let border_col = Color32::from_rgba_unmultiplied(bar.color[0], bar.color[1], bar.color[2], 230);
                fills_mesh.add_colored_rect(bar_rect, col);
                if bar_rect.width() >= 2.0 && bar_rect.height() >= 2.0 {
                    fills_mesh.add_colored_rect(
                        Rect::from_min_max(bar_rect.left_top(), egui::pos2(bar_rect.right(), bar_rect.top() + 1.0)),
                        border_col,
                    );
                    fills_mesh.add_colored_rect(
                        Rect::from_min_max(egui::pos2(bar_rect.left(), bar_rect.bottom() - 1.0), bar_rect.right_bottom()),
                        border_col,
                    );
                    fills_mesh.add_colored_rect(
                        Rect::from_min_max(bar_rect.left_top(), egui::pos2(bar_rect.left() + 1.0, bar_rect.bottom())),
                        border_col,
                    );
                    fills_mesh.add_colored_rect(
                        Rect::from_min_max(egui::pos2(bar_rect.right() - 1.0, bar_rect.top()), bar_rect.right_bottom()),
                        border_col,
                    );
                }
            }
            if let Some(ax) = bar.axis {
                let ax_x = inner.min.x + inner.width() * ax.clamp(0.0, 1.0);
                let ax_col = theme::palette().text_muted;
                fills_mesh.add_colored_rect(
                    Rect::from_min_max(egui::pos2(ax_x - 0.5, inner.min.y), egui::pos2(ax_x + 0.5, inner.max.y)),
                    ax_col,
                );
            }
        }
        if let Some((kind, col, up, down)) = entry.diagonal {
            if up {
                border_lines::append_to_mesh(fills_mesh, rect.left_bottom(), rect.right_top(), kind, col, 1.0);
            }
            if down {
                border_lines::append_to_mesh(fills_mesh, rect.left_top(), rect.right_bottom(), kind, col, 1.0);
            }
        }

        let text_cell_rect = if entry.cf_icon.is_some() {
            Rect::from_min_max(
                egui::pos2((rect.min.x + 18.0).min(rect.max.x), rect.min.y),
                rect.max,
            )
        } else {
            rect
        };
        let spill_rect = |lr: (f32, f32)| -> Rect {
            let left = if entry.cf_icon.is_some() {
                text_cell_rect.min.x
            } else {
                (rect.min.x - lr.0).max(spill_pane_clip.min.x).min(rect.min.x)
            };
            let right = (rect.max.x + lr.1).min(spill_pane_clip.max.x).max(rect.max.x);
            Rect::from_min_max(egui::pos2(left, rect.min.y), egui::pos2(right, rect.max.y)).intersect(quad_clip)
        };

        match &entry.text {
            grid_render_cache::PreparedText::Empty => {}
            grid_render_cache::PreparedText::Single {
                galley,
                offset,
                color,
                fits,
                spill_lr,
                halign,
                span_extra_w,
                underline,
                strikethrough,
                link_underline,
                rotation,
            } => {
                let tclip = if *fits {
                    quad_clip
                } else if *halign == 4 {
                    Rect::from_min_max(rect.min, egui::pos2(rect.max.x + *span_extra_w, rect.max.y)).intersect(quad_clip)
                } else if rc.text_spill {
                    spill_rect(*spill_lr)
                } else {
                    text_cell_rect.intersect(quad_clip)
                };
                if *rotation != 0 {
                    let angle = -(*rotation as f32).to_radians();
                    let (sa, ca) = angle.sin_cos();
                    let hx = galley.size().x * 0.5;
                    let hy = galley.size().y * 0.5;
                    let ctr = rect.center();
                    let px = ctr.x - (hx * ca - hy * sa);
                    let py = ctr.y - (hx * sa + hy * ca);
                    text_rec.push_quadrant(
                        quad_clip,
                        tclip,
                        egui::Shape::Text(
                            egui::epaint::TextShape::new(egui::pos2(px, py), galley.clone(), *color)
                                .with_angle(angle),
                        ),
                    );
                } else {
                    let pos = rect.min + *offset;
                    let gsize = galley.size();
                    let eff_clip = if tclip != quad_clip
                        && tclip.contains_rect(Rect::from_min_size(pos, gsize))
                    {
                        quad_clip
                    } else {
                        tclip
                    };
                    text_rec.push_quadrant(
                        quad_clip,
                        eff_clip,
                        egui::Shape::galley(pos, galley.clone(), *color),
                    );
                    let w = gsize.x;
                    let gh = gsize.y;
                    if *underline > 0 {
                        let uy = pos.y + gh - 1.0;
                        text_rec.push_quadrant(
                            quad_clip,
                            eff_clip,
                            egui::Shape::line_segment(
                                [egui::pos2(pos.x, uy), egui::pos2(pos.x + w, uy)],
                                Stroke::new(1.0_f32, *color),
                            ),
                        );
                        if *underline == 2 {
                            text_rec.push_quadrant(
                                quad_clip,
                                eff_clip,
                                egui::Shape::line_segment(
                                    [egui::pos2(pos.x, uy + 2.0), egui::pos2(pos.x + w, uy + 2.0)],
                                    Stroke::new(1.0_f32, *color),
                                ),
                            );
                        }
                    }
                    if *strikethrough {
                        let sy = pos.y + gh * 0.52;
                        text_rec.push_quadrant(
                            quad_clip,
                            eff_clip,
                            egui::Shape::line_segment(
                                [egui::pos2(pos.x, sy), egui::pos2(pos.x + w, sy)],
                                Stroke::new(1.0_f32, *color),
                            ),
                        );
                    }
                }
                if let Some((lx0, ly, lw)) = *link_underline {
                    let x0 = rect.min.x + lx0;
                    let y = rect.min.y + ly;
                    let lclip = if *fits
                        || (x0 >= rect.min.x
                            && x0 + lw <= rect.max.x
                            && quad_clip.contains(egui::pos2(x0, y))
                            && quad_clip.contains(egui::pos2(x0 + lw, y)))
                    {
                        quad_clip
                    } else {
                        rect.intersect(quad_clip)
                    };
                    text_rec.push_quadrant(
                        quad_clip,
                        lclip,
                        egui::Shape::line_segment(
                            [egui::pos2(x0, y), egui::pos2(x0 + lw, y)],
                            Stroke::new(1.0_f32, *color),
                        ),
                    );
                }
            }
            grid_render_cache::PreparedText::Multiline {
                galley,
                offset,
                color,
                fits,
                underline,
                strikethrough,
            } => {
                let pos = rect.min + *offset;
                let gsize = galley.size();
                let raw_clip = if *fits { quad_clip } else { text_cell_rect.intersect(quad_clip) };
                let tclip = if raw_clip != quad_clip
                    && raw_clip.contains_rect(Rect::from_min_size(pos, gsize))
                {
                    quad_clip
                } else {
                    raw_clip
                };
                text_rec.push_quadrant(
                    quad_clip,
                    tclip,
                    egui::Shape::galley(pos, galley.clone(), *color),
                );
                let uw = gsize.x;
                let uh = gsize.y;
                if *underline > 0 {
                    let uy = pos.y + uh - 1.0;
                    text_rec.push_quadrant(
                        quad_clip,
                        tclip,
                        egui::Shape::line_segment(
                            [egui::pos2(pos.x, uy), egui::pos2(pos.x + uw, uy)],
                            Stroke::new(1.0_f32, *color),
                        ),
                    );
                    if *underline == 2 {
                        text_rec.push_quadrant(
                            quad_clip,
                            tclip,
                            egui::Shape::line_segment(
                                [egui::pos2(pos.x, uy + 2.0), egui::pos2(pos.x + uw, uy + 2.0)],
                                Stroke::new(1.0_f32, *color),
                            ),
                        );
                    }
                }
                if *strikethrough {
                    let sy = pos.y + uh * 0.52;
                    text_rec.push_quadrant(
                        quad_clip,
                        tclip,
                        egui::Shape::line_segment(
                            [egui::pos2(pos.x, sy), egui::pos2(pos.x + uw, sy)],
                            Stroke::new(1.0_f32, *color),
                        ),
                    );
                }
            }
            grid_render_cache::PreparedText::Rich {
                galley,
                offset,
                color,
                fits,
                spill_lr,
                underline,
                strikethrough,
                multiline,
            } => {
                let pos = rect.min + *offset;
                let gsize = galley.size();
                let raw_clip = if *fits {
                    quad_clip
                } else if !*multiline && rc.text_spill {
                    spill_rect(*spill_lr)
                } else {
                    text_cell_rect.intersect(quad_clip)
                };
                let tclip = if raw_clip != quad_clip
                    && raw_clip.contains_rect(Rect::from_min_size(pos, gsize))
                {
                    quad_clip
                } else {
                    raw_clip
                };
                text_rec.push_quadrant(
                    quad_clip,
                    tclip,
                    egui::Shape::galley(pos, galley.clone(), *color),
                );
                let uw = gsize.x;
                let uh = gsize.y;
                if *underline > 0 {
                    let uy = pos.y + uh - 1.0;
                    text_rec.push_quadrant(
                        quad_clip,
                        tclip,
                        egui::Shape::line_segment(
                            [egui::pos2(pos.x, uy), egui::pos2(pos.x + uw, uy)],
                            Stroke::new(1.0_f32, *color),
                        ),
                    );
                    if *underline == 2 {
                        text_rec.push_quadrant(
                            quad_clip,
                            tclip,
                            egui::Shape::line_segment(
                                [egui::pos2(pos.x, uy + 2.0), egui::pos2(pos.x + uw, uy + 2.0)],
                                Stroke::new(1.0_f32, *color),
                            ),
                        );
                    }
                }
                if *strikethrough {
                    let sy = pos.y + uh * 0.52;
                    text_rec.push_quadrant(
                        quad_clip,
                        tclip,
                        egui::Shape::line_segment(
                            [egui::pos2(pos.x, sy), egui::pos2(pos.x + uw, sy)],
                            Stroke::new(1.0_f32, *color),
                        ),
                    );
                }
            }
            grid_render_cache::PreparedText::Accounting {
                left,
                fill,
                right,
                left_x,
                right_x,
                y,
                color,
                fits,
                underline,
                strikethrough,
            } => {
                let tclip = if *fits {
                    quad_clip
                } else {
                    text_cell_rect.intersect(quad_clip)
                };
                let mut gh = 0.0f32;
                if let Some(g) = left {
                    gh = gh.max(g.size().y);
                    text_rec.push_quadrant(
                        quad_clip,
                        tclip,
                        egui::Shape::galley(egui::pos2(rect.min.x + *left_x, rect.min.y + *y), g.clone(), *color),
                    );
                }
                if let Some((fx, g)) = fill {
                    gh = gh.max(g.size().y);
                    text_rec.push_quadrant(
                        quad_clip,
                        tclip,
                        egui::Shape::galley(egui::pos2(rect.min.x + *fx, rect.min.y + *y), g.clone(), *color),
                    );
                }
                if let Some(g) = right {
                    gh = gh.max(g.size().y);
                    text_rec.push_quadrant(
                        quad_clip,
                        tclip,
                        egui::Shape::galley(egui::pos2(rect.min.x + *right_x, rect.min.y + *y), g.clone(), *color),
                    );
                }
                let x0 = rect.min.x + *left_x;
                let x1 = rect.min.x + *right_x + right.as_ref().map_or(0.0, |g| g.size().x);
                if *underline > 0 && x1 > x0 {
                    let uy = rect.min.y + *y + gh - 1.0;
                    text_rec.push_quadrant(
                        quad_clip,
                        tclip,
                        egui::Shape::line_segment([egui::pos2(x0, uy), egui::pos2(x1, uy)], Stroke::new(1.0_f32, *color)),
                    );
                    if *underline == 2 {
                        text_rec.push_quadrant(
                            quad_clip,
                            tclip,
                            egui::Shape::line_segment(
                                [egui::pos2(x0, uy + 2.0), egui::pos2(x1, uy + 2.0)],
                                Stroke::new(1.0_f32, *color),
                            ),
                        );
                    }
                }
                if *strikethrough && x1 > x0 {
                    let sy = rect.min.y + *y + gh * 0.52;
                    text_rec.push_quadrant(
                        quad_clip,
                        tclip,
                        egui::Shape::line_segment([egui::pos2(x0, sy), egui::pos2(x1, sy)], Stroke::new(1.0_f32, *color)),
                    );
                }
            }
            grid_render_cache::PreparedText::Vertical {
                chars,
                color,
                spill_lr,
            } => {
                let tclip = if rc.text_spill { spill_rect(*spill_lr) } else { rect.intersect(quad_clip) };
                for (dx, dy, cg) in chars.iter() {
                    let pos = rect.min + egui::vec2(*dx, *dy);
                    let cclip = if tclip != quad_clip
                        && tclip.contains_rect(Rect::from_min_size(pos, cg.size()))
                    {
                        quad_clip
                    } else {
                        tclip
                    };
                    text_rec.push_quadrant(quad_clip, cclip, egui::Shape::galley(pos, cg.clone(), *color));
                }
            }
            grid_render_cache::PreparedText::Distributed {
                chars,
                color,
                spill_lr,
                underline,
                strikethrough,
                text_x0,
                text_y0,
                text_w,
                text_h,
            } => {
                let tclip = if rc.text_spill { spill_rect(*spill_lr) } else { rect.intersect(quad_clip) };
                for (dx, dy, cg) in chars.iter() {
                    let pos = rect.min + egui::vec2(*dx, *dy);
                    let cclip = if tclip != quad_clip
                        && tclip.contains_rect(Rect::from_min_size(pos, cg.size()))
                    {
                        quad_clip
                    } else {
                        tclip
                    };
                    text_rec.push_quadrant(quad_clip, cclip, egui::Shape::galley(pos, cg.clone(), *color));
                }
                let x0 = rect.min.x + *text_x0;
                let y0 = rect.min.y + *text_y0;
                if *underline > 0 {
                    let uy = y0 + *text_h - 1.0;
                    text_rec.push_quadrant(quad_clip, tclip, egui::Shape::line_segment([egui::pos2(x0, uy), egui::pos2(x0 + *text_w, uy)], Stroke::new(1.0_f32, *color)));
                    if *underline == 2 {
                        text_rec.push_quadrant(quad_clip, tclip, egui::Shape::line_segment([egui::pos2(x0, uy + 2.0), egui::pos2(x0 + *text_w, uy + 2.0)], Stroke::new(1.0_f32, *color)));
                    }
                }
                if *strikethrough {
                    let sy = y0 + *text_h * 0.52;
                    text_rec.push_quadrant(quad_clip, tclip, egui::Shape::line_segment([egui::pos2(x0, sy), egui::pos2(x0 + *text_w, sy)], Stroke::new(1.0_f32, *color)));
                }
            }
        }

        if let Some((color, double)) = entry.accounting_line {
            for line in accounting_underlines(rect, double, color) {
                text_rec.push_quadrant(quad_clip, rect.intersect(quad_clip), line);
            }
        }
        if let Some(si) = entry.spark_idx {
            extra_sparks.push((rect, quad_clip, si));
        }
        if let Some(mark) = &entry.cf_icon {
            extra_icons.push((rect, quad_clip, mark.clone()));
        }
        if rc.has_notes && rc.wb.sheet(rc.sheet_idx).notes.contains_key(&sheetcore::model::CellRef::new(r, c)) {
            let (rx, ry) = (rect.right(), rect.top());
            text_rec.push_quadrant(
                quad_clip,
                quad_clip,
                egui::Shape::convex_polygon(
                    vec![egui::pos2(rx - 7.0, ry), egui::pos2(rx, ry), egui::pos2(rx, ry + 7.0)],
                    note_triangle_color(theme::palette()),
                    Stroke::NONE,
                ),
            );
        }
        if entry.borders.iter().any(|b| b.style != 0) {
            border_builder.add_cell_borders(rect, &entry.borders);
        }
        if rc.ec_bg && rc.error_marks.contains(&(r, c)) {
            let s = 5.0;
            text_rec.push_quadrant(
                quad_clip,
                quad_clip,
                egui::Shape::convex_polygon(
                    vec![rect.left_top(), rect.left_top() + egui::vec2(s, 0.0), rect.left_top() + egui::vec2(0.0, s)],
                    rc.ec_color,
                    Stroke::NONE,
                ),
            );
        }
    }
}
