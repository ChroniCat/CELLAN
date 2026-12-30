//! Option Colored Pills / Tags (选项彩色胶囊标签) shared palette, theme contrast adapter,
//! in-cell / dropdown badge layout & painting, and DV dialog color-config UI.
//!
//! Strictly standalone UI helper module; all UI controls use `ui_kit`.

use std::sync::Arc;

use eframe::egui::{self, Color32, FontId, Pos2, Rect, Sense, Stroke, Vec2};

use crate::theme::{self, AppTheme, ThemePalette};
use crate::ui_kit;

/// 12 curated soft accessible accent hues for option pills.
pub(crate) const PILL_PALETTE: &[(&str, [u8; 3]); 12] = &[
    ("天蓝", [59, 130, 246]),
    ("翠绿", [16, 185, 129]),
    ("琥珀", [245, 158, 11]),
    ("玫红", [244, 63, 94]),
    ("紫罗兰", [139, 92, 246]),
    ("青色", [6, 182, 212]),
    ("橙色", [249, 115, 22]),
    ("蓝绿", [20, 184, 166]),
    ("靛蓝", [99, 102, 241]),
    ("粉红", [236, 72, 153]),
    ("草绿", [101, 163, 13]),
    ("石板灰", [100, 116, 139]),
];

/// Theme-adapted colors for a single rendered option pill badge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PillVisual {
    pub(crate) fill: Color32,
    pub(crate) border: Color32,
    pub(crate) text: Color32,
}

/// Pre-laid-out pill segment stored inside `PreparedText::Pills` for zero-cost retained repaints.
#[derive(Clone)]
pub(crate) struct PreparedPill {
    pub(crate) offset: Vec2,
    pub(crate) size: Vec2,
    pub(crate) text_offset: Vec2,
    pub(crate) visual: PillVisual,
    pub(crate) galley: Arc<egui::Galley>,
}

/// Deterministic FNV-1a color selection for an option label (matches across dropdown and grid cells
/// without needing to resolve the entire dropdown list during cell rendering).
pub(crate) fn default_pill_accent(label: &str) -> [u8; 3] {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in label.trim().as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100000001b3);
    }
    PILL_PALETTE[(h as usize) % PILL_PALETTE.len()].1
}

/// Look up an option's accent RGB: custom rule override first, deterministic palette fallback otherwise.
pub(crate) fn option_accent_rgb(dv: &sheetcore::dv::DataValidation, label: &str) -> [u8; 3] {
    if let Some((_, rgb)) = dv.option_colors.iter().find(|(k, _)| k == label) {
        return *rgb;
    }
    default_pill_accent(label)
}

#[inline]
fn blend_rgb(base: [u8; 3], accent: [u8; 3], t: f32) -> Color32 {
    let mix = |a: u8, b: u8| -> u8 {
        (f32::from(a) + (f32::from(b) - f32::from(a)) * t)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    Color32::from_rgb(
        mix(base[0], accent[0]),
        mix(base[1], accent[1]),
        mix(base[2], accent[2]),
    )
}

/// Adapt an option accent RGB to the active theme with guaranteed WCAG AA (>= 4.5:1) text contrast.
pub(crate) fn resolve_pill_visual(accent: [u8; 3], pal: ThemePalette) -> PillVisual {
    match pal.theme {
        AppTheme::HighContrast => {
            let raw = Color32::from_rgb(accent[0], accent[1], accent[2]);
            let border = if theme::contrast_ratio(raw, pal.card_bg) >= 3.0 {
                raw
            } else {
                pal.accent
            };
            PillVisual {
                fill: pal.card_bg,
                border,
                text: pal.text,
            }
        }
        AppTheme::Dark => {
            let surface = [30u8, 32, 38];
            let fill = blend_rgb(surface, accent, 0.25);
            let border = blend_rgb(surface, accent, 0.56);
            let mut text = blend_rgb(accent, [250, 252, 255], 0.66);
            if theme::contrast_ratio(text, fill) < 4.5 {
                text = blend_rgb(accent, [255, 255, 255], 0.85);
            }
            if theme::contrast_ratio(text, fill) < 4.5 {
                text = theme::best_contrast_ink(fill, Color32::from_rgb(20, 24, 31), Color32::WHITE);
            }
            PillVisual { fill, border, text }
        }
        AppTheme::Light | AppTheme::EyeCare | AppTheme::System => {
            let surface = if pal.theme == AppTheme::EyeCare {
                [244u8, 248, 240]
            } else {
                [255u8, 255, 255]
            };
            let fill = blend_rgb(surface, accent, 0.16);
            let border = blend_rgb(surface, accent, 0.38);
            let mut factor = 0.54_f32;
            let mut text = Color32::from_rgb(
                (f32::from(accent[0]) * factor) as u8,
                (f32::from(accent[1]) * factor) as u8,
                (f32::from(accent[2]) * factor) as u8,
            );
            while theme::contrast_ratio(text, fill) < 4.5 && factor > 0.18 {
                factor -= 0.08;
                text = Color32::from_rgb(
                    (f32::from(accent[0]) * factor) as u8,
                    (f32::from(accent[1]) * factor) as u8,
                    (f32::from(accent[2]) * factor) as u8,
                );
            }
            if theme::contrast_ratio(text, fill) < 4.5 {
                text = theme::best_contrast_ink(fill, Color32::from_rgb(22, 26, 33), Color32::WHITE);
            }
            PillVisual { fill, border, text }
        }
    }
}

/// Split a cell's display text into pill labels (respecting multi-select delimiter escaping).
pub(crate) fn pill_tokens_for_cell(
    dv: &sheetcore::dv::DataValidation,
    display_text: &str,
) -> Vec<String> {
    if display_text.is_empty() {
        return Vec::new();
    }
    if dv.multi_select {
        sheetcore::dv::selected_items(display_text)
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect()
    } else {
        vec![display_text.to_string()]
    }
}

/// Fast O(rules) fingerprint for `CellCacheEpoch` invalidation whenever pill rules, colors, or
/// higher-priority non-pill DV rule ranges/ordering change on a sheet with any pill rule.
/// Returns `0` immediately when the sheet has no `pill_style` list validations.
pub(crate) fn dv_pill_fingerprint(dv_list: &[sheetcore::dv::DataValidation]) -> u64 {
    use std::hash::{Hash, Hasher};
    if !dv_list
        .iter()
        .any(|d| d.kind == sheetcore::dv::DvKind::List && d.pill_style)
    {
        return 0;
    }
    let mut h = std::collections::hash_map::DefaultHasher::new();
    dv_list.len().hash(&mut h);
    for (idx, dv) in dv_list.iter().enumerate() {
        idx.hash(&mut h);
        dv.kind.hash(&mut h);
        dv.pill_style.hash(&mut h);
        dv.ranges.hash(&mut h);
        if dv.kind == sheetcore::dv::DvKind::List && dv.pill_style {
            dv.multi_select.hash(&mut h);
            dv.option_colors.hash(&mut h);
        }
    }
    h.finish().max(1)
}

/// Lay out single-select or multi-select option pills inside a cell box of size `(cell_w, cell_h)`
/// for retained rendering (`PreparedText::Pills`) and direct painting.
#[allow(clippy::too_many_arguments)]
pub(crate) fn layout_cell_pills(
    painter: &egui::Painter,
    dv: &sheetcore::dv::DataValidation,
    display_text: &str,
    cell_w: f32,
    cell_h: f32,
    left_inset: f32,
    right_inset: f32,
    font_size: f32,
    halign: u8,
    valign: u8,
    wrap: bool,
    pal: ThemePalette,
) -> Vec<PreparedPill> {
    let tokens = pill_tokens_for_cell(dv, display_text);
    if tokens.is_empty() {
        return Vec::new();
    }
    let avail_w = (cell_w - left_inset - right_inset).max(16.0);
    let pill_font_sz = (font_size * 0.88).clamp(8.0, 48.0);
    let font = FontId::proportional(pill_font_sz);
    let pad_x = (pill_font_sz * 0.55).clamp(4.0, 10.0);
    let pad_y = (pill_font_sz * 0.18).clamp(1.0, 4.0);
    let gap_x = 4.0_f32;
    let gap_y = 3.0_f32;
    let pill_h = (pill_font_sz + pad_y * 2.0 + 2.0)
        .min((cell_h - 2.0).max(12.0))
        .max(12.0);

    let mut pills: Vec<PreparedPill> = Vec::with_capacity(tokens.len());
    let mut cur_x = 0.0_f32;
    let mut cur_y = 0.0_f32;
    let mut overflow_count = 0usize;

    for (idx, token) in tokens.iter().enumerate() {
        let vis = resolve_pill_visual(option_accent_rgb(dv, token), pal);
        let remaining = (avail_w - cur_x).max(0.0);

        // If multi-select overflows horizontally in single-line mode, reserve space for `+N` badge.
        if !wrap && idx > 0 && remaining < 32.0 {
            overflow_count = tokens.len() - idx;
            break;
        }

        let max_text_w = if wrap {
            (avail_w - pad_x * 2.0).max(8.0)
        } else if idx == 0 && tokens.len() == 1 {
            (avail_w - pad_x * 2.0).max(8.0)
        } else {
            ((remaining - pad_x * 2.0).max(8.0)).min((avail_w - pad_x * 2.0).max(8.0))
        };

        let mut job = egui::text::LayoutJob::simple_singleline(token.clone(), font.clone(), vis.text);
        job.wrap = egui::text::TextWrapping::truncate_at_width(max_text_w);
        let galley = painter.layout_job(job);
        let pw = (galley.size().x + pad_x * 2.0).min(avail_w);

        if wrap && cur_x > 0.0 && cur_x + pw > avail_w {
            let next_y = cur_y + pill_h + gap_y;
            if next_y + pill_h > (cell_h - 2.0).max(pill_h) {
                overflow_count = tokens.len() - idx;
                break;
            }
            cur_x = 0.0;
            cur_y = next_y;
        } else if !wrap && idx > 0 && cur_x + pw > avail_w {
            overflow_count = tokens.len() - idx;
            break;
        }

        let text_off = Vec2::new(
            ((pw - galley.size().x) * 0.5).max(pad_x * 0.5),
            ((pill_h - galley.size().y) * 0.5).max(0.0),
        );
        pills.push(PreparedPill {
            offset: Vec2::new(cur_x, cur_y),
            size: Vec2::new(pw, pill_h),
            text_offset: text_off,
            visual: vis,
            galley,
        });
        cur_x += pw + gap_x;
    }

    if overflow_count > 0 {
        let more_vis = PillVisual {
            fill: pal.hover,
            border: pal.card_border,
            text: pal.text_weak,
        };
        let (galley, pw) = loop {
            let galley = painter.layout_no_wrap(format!("+{overflow_count}"), font.clone(), more_vis.text);
            let pw = (galley.size().x + 8.0).min(avail_w);
            if cur_x + pw <= avail_w || pills.is_empty() {
                break (galley, pw);
            }
            // If only the first pill remains, shorten its text before giving up its place.
            let remaining = avail_w - gap_x - pw;
            if !wrap && pills.len() == 1 && remaining >= 12.0 {
                let last = &mut pills[0];
                let padding = pad_x.min((remaining - 8.0) * 0.5);
                let mut job = egui::text::LayoutJob::simple_singleline(
                    last.galley.text().to_owned(), font.clone(), last.visual.text,
                );
                job.wrap = egui::text::TextWrapping::truncate_at_width(remaining - 2.0 * padding);
                last.galley = painter.layout_job(job);
                last.text_offset.x = padding;
                last.size.x = remaining;
                cur_x = last.offset.x + remaining + gap_x;
                break (galley, pw);
            }
            let last = pills.pop().unwrap();
            overflow_count += 1;
            cur_x = last.offset.x;
            cur_y = last.offset.y;
        };
        let text_off = Vec2::new(
            ((pw - galley.size().x) * 0.5).max(2.0),
            ((pill_h - galley.size().y) * 0.5).max(0.0),
        );
        pills.push(PreparedPill {
            offset: Vec2::new(cur_x, cur_y),
            size: Vec2::new(pw, pill_h),
            text_offset: text_off,
            visual: more_vis,
            galley,
        });
    }

    // Apply horizontal & vertical alignment within the cell.
    let total_h = pills
        .iter()
        .map(|p| p.offset.y + p.size.y)
        .fold(0.0_f32, f32::max);
    let y_shift = match valign {
        1 => 2.0,
        3 => (cell_h - 2.0 - total_h).max(1.0),
        _ => ((cell_h - total_h) * 0.5).max(1.0),
    };
    let single_row = pills.iter().all(|p| p.offset.y == 0.0);
    let row_w = if single_row {
        pills
            .last()
            .map(|p| p.offset.x + p.size.x)
            .unwrap_or(0.0)
    } else {
        avail_w
    };
    let x_shift = match halign {
        2 => left_inset + ((avail_w - row_w) * 0.5).max(0.0),
        3 => (cell_w - right_inset - row_w).max(left_inset),
        _ => left_inset,
    };

    for p in &mut pills {
        p.offset.x += x_shift;
        p.offset.y += y_shift;
    }
    pills
}

/// Paint a single pill badge inside a dropdown row (or dialog preview) and return its rendered width.
pub(crate) fn paint_dropdown_pill(
    painter: &egui::Painter,
    left_center: Pos2,
    max_width: f32,
    row_height: f32,
    label: &str,
    accent: [u8; 3],
    pal: ThemePalette,
    clip: Rect,
) -> f32 {
    let vis = resolve_pill_visual(accent, pal);
    let font = FontId::proportional(12.0);
    let pad_x = 8.0_f32;
    let max_text_w = (max_width - pad_x * 2.0).max(12.0);
    let mut job = egui::text::LayoutJob::simple_singleline(label.to_string(), font, vis.text);
    job.wrap = egui::text::TextWrapping::truncate_at_width(max_text_w);
    let galley = painter.layout_job(job);
    let pill_h = (row_height - 4.0).clamp(16.0, 22.0);
    let pill_w = (galley.size().x + pad_x * 2.0).min(max_width.max(20.0));
    let rect = Rect::from_min_size(
        Pos2::new(left_center.x, left_center.y - pill_h * 0.5),
        Vec2::new(pill_w, pill_h),
    );
    let radius = (pill_h * 0.45).clamp(4.0, 10.0);
    let p = painter.with_clip_rect(clip);
    p.rect(
        rect,
        radius,
        vis.fill,
        Stroke::new(1.0_f32, vis.border),
        egui::StrokeKind::Inside,
    );
    let text_pos = Pos2::new(
        rect.left() + ((pill_w - galley.size().x) * 0.5).max(4.0),
        rect.center().y - galley.size().y * 0.5,
    );
    p.galley(text_pos, galley, vis.text);
    pill_w
}

/// Render a list of `PreparedPill` items onto an egui `Painter` (used by `paint_cell` direct path).
pub(crate) fn paint_prepared_pills(
    painter: &egui::Painter,
    cell_min: Pos2,
    clip: Rect,
    pills: &[PreparedPill],
) {
    let p = painter.with_clip_rect(clip);
    for pill in pills {
        let rect = Rect::from_min_size(cell_min + pill.offset, pill.size);
        let radius = (pill.size.y * 0.45).clamp(3.0, 10.0);
        p.rect(
            rect,
            radius,
            pill.visual.fill,
            Stroke::new(1.0_f32, pill.visual.border),
            egui::StrokeKind::Inside,
        );
        p.galley(
            rect.min + pill.text_offset,
            Arc::clone(&pill.galley),
            pill.visual.text,
        );
    }
}

/// Interactive option pill color configurator embedded inside the Data Validation dialog.
/// Strictly uses `ui_kit` controls and explicit `ScrollArea::auto_shrink([false, false])`.
pub(crate) fn show_dv_pill_color_editor(
    ui: &mut egui::Ui,
    dv: &mut sheetcore::dv::DataValidation,
    resolved_options: &[String],
    custom_item_buf: &mut String,
) {
    let pal = theme::palette();
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;

    // Combine resolved dropdown items + any already-configured custom color keys (deduplicated).
    let mut all_labels: Vec<String> = Vec::new();
    for item in resolved_options.iter().take(64) {
        if !all_labels.contains(item) {
            all_labels.push(item.clone());
        }
    }
    for (k, _) in &dv.option_colors {
        if !all_labels.contains(k) {
            all_labels.push(k.clone());
        }
    }

    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new(tr(
                "选项颜色配置（未指定时自动分配柔和色）：",
                "Option pill colors (auto-assigned when unset):",
            ))
            .size(11.0)
            .color(pal.text_weak),
        );
        if !dv.option_colors.is_empty()
            && ui_kit::compact_button(ui, tr("全部自动", "Reset All")).clicked()
        {
            dv.option_colors.clear();
        }
    });

    // Optional manual entry (helpful when source is dynamic INDIRECT and has no static items yet).
    ui.horizontal(|ui| {
        let input_w = (ui.available_width() - 78.0).max(120.0);
        ui_kit::text_input_sized(
            ui,
            Some(egui::Id::new("dv_pill_add_item")),
            custom_item_buf,
            tr("输入选项文本自定义配色…", "Add option label to customize color..."),
            Vec2::new(input_w, 24.0),
        );
        let trimmed = custom_item_buf.trim().to_string();
        if ui
            .add_enabled_ui(!trimmed.is_empty(), |ui| {
                ui_kit::compact_button(ui, tr("添加", "Add"))
            })
            .inner
            .clicked()
        {
            if !dv.option_colors.iter().any(|(k, _)| k == &trimmed) {
                let rgb = default_pill_accent(&trimmed);
                dv.option_colors.push((trimmed, rgb));
            }
            custom_item_buf.clear();
        }
    });

    if all_labels.is_empty() {
        ui.label(
            egui::RichText::new(tr(
                "当前来源暂无可预览项（动态联动将在运行时按选项自动配色，也可在上方输入选项名预设颜色）",
                "No static items to preview yet (dynamic lists auto-color at runtime, or add labels above).",
            ))
            .size(11.0)
            .color(pal.text_muted),
        );
        return;
    }

    egui::ScrollArea::vertical()
        .id_salt("dv_pill_color_list")
        .max_height(132.0)
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 4.0;
            for (idx, label) in all_labels.iter().enumerate() {
                let custom_pos = dv.option_colors.iter().position(|(k, _)| k == label);
                let mut rgb = custom_pos
                    .map(|p| dv.option_colors[p].1)
                    .unwrap_or_else(|| default_pill_accent(label));

                ui.horizontal(|ui| {
                    // Live pill badge preview.
                    let preview_w = (ui.available_width() - 120.0).clamp(90.0, 210.0);
                    let (rect, _) =
                        ui.allocate_exact_size(Vec2::new(preview_w, 22.0), Sense::hover());
                    paint_dropdown_pill(
                        ui.painter(),
                        Pos2::new(rect.left(), rect.center().y),
                        rect.width(),
                        rect.height(),
                        label,
                        rgb,
                        pal,
                        rect.intersect(ui.clip_rect()),
                    );

                    // Swatch picker via ui_kit.
                    let tip = if en {
                        "Pick pill accent color"
                    } else {
                        "选择选项胶囊颜色"
                    };
                    if ui_kit::color_swatch_picker(ui, ("dv_pill_col", idx, label), &mut rgb, tip) {
                        if let Some(p) = custom_pos {
                            dv.option_colors[p].1 = rgb;
                        } else {
                            dv.option_colors.push((label.clone(), rgb));
                        }
                    }

                    // Quick cycle palette button.
                    if ui_kit::compact_button(ui, tr("换色", "Next")).clicked() {
                        let cur_i = PILL_PALETTE
                            .iter()
                            .position(|(_, c)| *c == rgb)
                            .unwrap_or(idx % PILL_PALETTE.len());
                        let next_rgb = PILL_PALETTE[(cur_i + 1) % PILL_PALETTE.len()].1;
                        if let Some(p) = custom_pos {
                            dv.option_colors[p].1 = next_rgb;
                        } else {
                            dv.option_colors.push((label.clone(), next_rgb));
                        }
                    }

                    if let Some(p) = custom_pos
                        && ui_kit::close_icon_button(ui, tr("恢复自动配色", "Reset to auto color"))
                            .clicked()
                    {
                        dv.option_colors.remove(p);
                    }
                });
            }
        });
}

#[cfg(test)]
mod m5p2c_n1055;
