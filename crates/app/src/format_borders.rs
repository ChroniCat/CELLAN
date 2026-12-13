use super::SheetApp;
use eframe::egui::{self, Color32, Rect, Sense, Stroke, Vec2};
use sheetcore::style::Border;

const NAMES: [&str; 8] = [
    "左框线",
    "右框线",
    "上框线",
    "下框线",
    "内部横线",
    "内部竖线",
    "上斜线",
    "下斜线",
];
const NAMES_EN: [&str; 8] = [
    "Left Border",
    "Right Border",
    "Top Border",
    "Bottom Border",
    "Inside Horizontal",
    "Inside Vertical",
    "Diagonal Up",
    "Diagonal Down",
];
fn border_name(i: usize) -> &'static str {
    if crate::i18n::is_en() {
        NAMES_EN[i]
    } else {
        NAMES[i]
    }
}
fn endpoints(r: Rect, i: usize) -> [egui::Pos2; 2] {
    let p = r.center();
    match i {
        0 => [r.left_top(), r.left_bottom()],
        1 => [r.right_top(), r.right_bottom()],
        2 => [r.left_top(), r.right_top()],
        3 => [r.left_bottom(), r.right_bottom()],
        4 => [egui::pos2(r.left(), p.y), egui::pos2(r.right(), p.y)],
        5 => [egui::pos2(p.x, r.top()), egui::pos2(p.x, r.bottom())],
        6 => [r.left_bottom(), r.right_top()],
        _ => [r.left_top(), r.right_bottom()],
    }
}

fn icon(
    ui: &mut egui::Ui,
    edges: &[usize],
    size: f32,
    name: &str,
    selected: Option<bool>,
) -> egui::Response {
    let enabled = ui.is_enabled();
    let (r, resp) = ui.allocate_exact_size(
        Vec2::splat(size),
        if enabled { Sense::click() } else { Sense::hover() },
    );
    if enabled && resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let pal = crate::theme::palette();
    let is_on = selected == Some(true);
    let fill = if !enabled {
        pal.surface_subtle()
    } else if is_on {
        pal.accent_tint
    } else if resp.is_pointer_button_down_on() {
        pal.pressed
    } else if resp.hovered() {
        pal.hover
    } else {
        pal.card_bg
    };
    let stroke = if !enabled {
        Stroke::new(1.0_f32, pal.card_border)
    } else if is_on || resp.has_focus() {
        Stroke::new(1.5_f32, pal.accent)
    } else if resp.hovered() {
        Stroke::new(1.0_f32, pal.text_muted)
    } else {
        Stroke::new(1.0_f32, pal.card_border)
    };
    ui.painter().rect(r, 4.0, fill, stroke, egui::StrokeKind::Inside);
    let box_r = r.shrink(size * 0.22);
    let guide_col = if enabled { pal.grid_line } else { crate::ui_kit::disabled_color(pal) };
    let line_col = if !enabled {
        crate::ui_kit::disabled_color(pal)
    } else if is_on && !pal.theme.is_dark() {
        pal.accent
    } else {
        pal.text
    };
    for i in 0..6 {
        let [a, b] = endpoints(box_r, i);
        crate::border_lines::paint(ui.painter(), a, b, 6, guide_col, 1.);
    }
    for &i in edges {
        let [a, b] = endpoints(box_r, i);
        crate::border_lines::paint(ui.painter(), a, b, 1, line_col, 1.);
    }
    crate::ui_kit::focus_ring(ui, &resp, r, 4.0);
    crate::ui_kit::a11y_name(&resp, name, enabled, selected);
    resp.on_hover_text(name)
}

fn preset_tile(
    ui: &mut egui::Ui,
    edges: &[usize],
    thick_outer: bool,
    width: f32,
    name: &str,
    tip: &str,
) -> egui::Response {
    let enabled = ui.is_enabled();
    let pal = crate::theme::palette();
    let (r, resp) = ui.allocate_exact_size(
        Vec2::new(width, 50.0),
        if enabled { Sense::click() } else { Sense::hover() },
    );
    if enabled && resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let fill = if !enabled {
        pal.surface_subtle()
    } else if resp.is_pointer_button_down_on() {
        pal.pressed
    } else if resp.hovered() {
        pal.hover
    } else {
        pal.card_bg
    };
    let border = if !enabled {
        pal.card_border
    } else if resp.has_focus() {
        pal.accent
    } else if resp.hovered() {
        pal.text_muted
    } else {
        pal.card_border
    };
    ui.painter().rect(
        r,
        5.0,
        fill,
        Stroke::new(if resp.has_focus() { 1.5_f32 } else { 1.0_f32 }, border),
        egui::StrokeKind::Inside,
    );
    let icon_rect = Rect::from_center_size(egui::pos2(r.center().x, r.top() + 18.0), Vec2::splat(22.0));
    let guide_col = if enabled { pal.grid_line } else { crate::ui_kit::disabled_color(pal) };
    let line_col = if enabled { pal.text } else { crate::ui_kit::disabled_color(pal) };
    for i in 0..6 {
        let [a, b] = endpoints(icon_rect, i);
        crate::border_lines::paint(ui.painter(), a, b, 6, guide_col, 1.);
    }
    for &i in edges {
        let [a, b] = endpoints(icon_rect, i);
        let st = if thick_outer && i < 4 { 2 } else { 1 };
        crate::border_lines::paint(ui.painter(), a, b, st, line_col, 1.);
    }
    ui.painter().text(
        egui::pos2(r.center().x, r.bottom() - 10.0),
        egui::Align2::CENTER_CENTER,
        name,
        egui::FontId::proportional(11.0),
        if enabled { pal.text } else { crate::ui_kit::disabled_color(pal) },
    );
    crate::ui_kit::focus_ring(ui, &resp, r, 5.0);
    crate::ui_kit::a11y_name(&resp, name, enabled, None);
    if !tip.is_empty() {
        resp.on_hover_text(tip)
    } else {
        resp.on_hover_text(name)
    }
}

impl SheetApp {
    pub(crate) fn read_border_draft(&mut self) {
        let (t, l, b, r) = self.sel_rect();
        let sh = self.wb.sheet(self.sheet_idx);
        let style = |row, col| self.wb.styles.get(sh.style_of(row, col));
        let tl = style(t, l);
        let mut lines = [Border::default(); 8];
        lines[..4].copy_from_slice(&[
            tl.border[0],
            style(t, r).border[1],
            tl.border[2],
            style(b, l).border[3],
        ]);
        if t < b {
            lines[4] = if tl.border[3].style != 0 {
                tl.border[3]
            } else {
                style(t + 1, l).border[2]
            };
        }
        if l < r {
            lines[5] = if tl.border[1].style != 0 {
                tl.border[1]
            } else {
                style(t, l + 1).border[0]
            };
        }
        if let Some(d) = &tl.diagonal {
            let line = Border {
                style: Border::from_ooxml_name(&d.style),
                color: d.color,
            };
            if d.up {
                lines[6] = line;
            }
            if d.down {
                lines[7] = line;
            }
        }
        self.dialogs.format.fmt_lines = lines;
        self.dialogs.format.fmt_line_edits = [false; 8];
        self.dialogs.format.fmt_state.border = std::array::from_fn(|i| lines[i].style != 0);
        self.dialogs.format.fmt_state.border_inside_h = lines[4].style != 0;
        self.dialogs.format.fmt_state.border_inside_v = lines[5].style != 0;
    }
    fn set_draft_line(&mut self, i: usize, line: Border) {
        self.dialogs.format.fmt_lines[i] = line;
        if i >= 6 && line.style != 0 && self.dialogs.format.fmt_lines[13 - i].style != 0 {
            self.dialogs.format.fmt_lines[13 - i] = line;
        }
        self.dialogs.format.fmt_line_edits[i] = true;
        let on = line.style != 0;
        match i {
            0..=3 => {
                self.dialogs.format.fmt_state.border[i] = on;
                self.dialogs.format.fmt_touched.border[i] = true;
            }
            4 => {
                self.dialogs.format.fmt_state.border_inside_h = on;
                self.dialogs.format.fmt_touched.border_inside_h = true;
            }
            5 => {
                self.dialogs.format.fmt_state.border_inside_v = on;
                self.dialogs.format.fmt_touched.border_inside_v = true;
            }
            _ => {}
        }
    }
    fn pen(&self) -> Border {
        Border {
            style: self.dialogs.format.fmt_border_style,
            color: self.dialogs.format.fmt_border_color,
        }
    }
    fn toggle_line(&mut self, i: usize) {
        let pen = self.pen();
        self.set_draft_line(
            i,
            if self.dialogs.format.fmt_lines[i] == pen {
                Border::default()
            } else {
                pen
            },
        );
    }
    fn edge_button(&mut self, ui: &mut egui::Ui, i: usize, enabled: bool) {
        ui.add_enabled_ui(enabled, |ui| {
            if icon(
                ui,
                &[i],
                26.,
                border_name(i),
                Some(self.dialogs.format.fmt_lines[i].style != 0),
            )
            .clicked()
            {
                self.toggle_line(i);
            }
        });
    }
    pub(crate) fn format_borders_tab(&mut self, ui: &mut egui::Ui) {
        let en = crate::i18n::is_en();
        let pal = crate::theme::palette();
        let [red, green, blue] = self.dialogs.format.fmt_border_color;
        let pen = Color32::from_rgb(red, green, blue);
        let rects = self.sel_rects();
        let h = rects.iter().any(|(t, _, b, _)| t != b);
        let v = rects.iter().any(|(_, l, _, r)| l != r);

        ui.horizontal_top(|ui| {
            // 左卡片：线条样式（2×7 网格）+ 颜色选择器
            ui.vertical(|ui| {
                ui.set_width(214.0);
                crate::wps_dialogs::fmt_card_frame(pal)
                    .inner_margin(egui::Margin::symmetric(12, 9))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.set_min_height(322.0);
                        crate::wps_dialogs::fmt_section_title(ui, if en { "Line" } else { "线条" });
                    ui.add_space(4.0);
                    ui.label(
                        egui::RichText::new(if en { "Style" } else { "样式" })
                            .size(crate::ui_kit::T_SMALL)
                            .color(pal.text_weak),
                    );
                    egui::Frame::NONE
                        .fill(pal.card_bg)
                        .stroke(Stroke::new(1.0_f32, pal.card_border))
                        .corner_radius(5.0)
                        .inner_margin(egui::Margin::same(5))
                        .show(ui, |ui| {
                            egui::Grid::new("fmt_line_styles")
                                .spacing([4., 2.])
                                .show(ui, |ui| {
                                    for row in 0..7 {
                                        for col in 0..2 {
                                            let index = row + col * 7;
                                            let (style, raw_name) = if index == 0 {
                                                (0, "无")
                                            } else {
                                                crate::border_lines::STYLES[index - 1]
                                            };
                                            let name = if style == 0 {
                                                if en { "None" } else { "无" }
                                            } else {
                                                crate::i18n::tr(raw_name)
                                            };
                                            let (r, response) =
                                                ui.allocate_exact_size(Vec2::new(84., 21.), Sense::click());
                                            if response.hovered() {
                                                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                            }
                                            let selected = self.dialogs.format.fmt_border_style == style;
                                            let surface = if selected {
                                                ui.painter().rect(
                                                    r,
                                                    4.0,
                                                    pal.accent_tint,
                                                    Stroke::new(1.5_f32, pal.accent),
                                                    egui::StrokeKind::Inside,
                                                );
                                                pal.accent_tint
                                            } else if response.hovered() {
                                                ui.painter().rect_filled(r, 4.0, pal.hover);
                                                pal.hover
                                            } else {
                                                pal.card_bg
                                            };
                                            if style == 0 {
                                                ui.painter().text(
                                                    r.center(),
                                                    egui::Align2::CENTER_CENTER,
                                                    name,
                                                    egui::FontId::proportional(12.),
                                                    if selected && !pal.theme.is_dark() { pal.accent } else { pal.text },
                                                );
                                            } else {
                                                // 线型目录展示可分辨的线条，旁边的单元格预览始终使用原色。
                                                let line_lum = egui::Rgba::from(pen).intensity() + 0.05;
                                                let surface_lum = egui::Rgba::from(surface).intensity() + 0.05;
                                                let contrast = line_lum.max(surface_lum) / line_lum.min(surface_lum);
                                                crate::border_lines::paint(
                                                    ui.painter(),
                                                    r.left_center() + egui::vec2(7., 0.),
                                                    r.right_center() - egui::vec2(7., 0.),
                                                    style,
                                                    if contrast >= 3.0 { pen } else { pal.text },
                                                    1.,
                                                );
                                            }
                                            crate::ui_kit::focus_ring(ui, &response, r, 4.0);
                                            crate::ui_kit::a11y_name(&response, name, ui.is_enabled(), Some(selected));
                                            if response.on_hover_text(name).clicked() {
                                                self.dialogs.format.fmt_border_style = style;
                                            }
                                        }
                                        ui.end_row();
                                    }
                                });
                        });

                    ui.add_space(10.);
                    ui.label(
                        egui::RichText::new(if en { "Color" } else { "颜色" })
                            .size(crate::ui_kit::T_SMALL)
                            .color(pal.text_weak),
                    );
                    ui.add_space(2.);
                    let rgb = self.dialogs.format.fmt_border_color;
                    let recent = self.clipboard.recent_colors.clone();
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        if let Some(c) = crate::wps_dialogs::fmt_color_dropdown(
                            ui,
                            "fmt_border_color_dd",
                            142.0,
                            rgb,
                            false,
                            if en { "Automatic" } else { "自动（黑色）" },
                            if en { "Automatic (Black)" } else { "自动（黑色）" },
                            &recent,
                        ) {
                            self.dialogs.format.fmt_border_color = c;
                        }
                        crate::ui_kit::color_swatch_picker(
                            ui,
                            "fmt_border_custom_color",
                            &mut self.dialogs.format.fmt_border_color,
                            if en { "Custom Border Color" } else { "自定义边框颜色" },
                        );
                    });
                });
            });

            // 右卡片：预置快捷卡片 + 主题适配互动预览区 + 边线开关按钮
            ui.vertical(|ui| {
                ui.set_width(ui.available_width());
                crate::wps_dialogs::fmt_card_frame(pal)
                    .inner_margin(egui::Margin::symmetric(12, 9))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.set_min_height(322.0);
                        crate::wps_dialogs::fmt_section_title(ui, if en { "Presets" } else { "预置" });
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        let tile_w = ((ui.available_width() - 24.0) / 5.0).clamp(56.0, 68.0);
                        for (is_inside, name, edges) in [
                            (false, if en { "None" } else { "无" }, &[][..]),
                            (false, if en { "Outline" } else { "外边框" }, &[0, 1, 2, 3][..]),
                            (true, if en { "Inside" } else { "内部" }, &[4, 5][..]),
                            (false, if en { "All" } else { "所有框线" }, &[0, 1, 2, 3, 4, 5][..]),
                        ] {
                            ui.add_enabled_ui(!is_inside || h || v, |ui| {
                                if preset_tile(ui, edges, false, tile_w, name, "").clicked() {
                                    let pen = self.pen();
                                    if edges.is_empty() {
                                        for i in 0..8 {
                                            self.set_draft_line(i, Border::default());
                                        }
                                    } else {
                                        for &i in edges {
                                            if (i != 4 || h) && (i != 5 || v) {
                                                self.set_draft_line(i, pen);
                                            }
                                        }
                                    }
                                }
                            });
                        }
                        // 财务报表一键预置：中粗外框 + 细实线内框（单格仅设中粗外框）
                        let box_name = if en { "Box+Grid" } else { "粗外细内" };
                        let box_tip = if en {
                            "Apply medium outer border and thin inner grid lines"
                        } else {
                            "外框设为中等实线，内部设为细实线（财务报表常用）"
                        };
                        if preset_tile(ui, &[0, 1, 2, 3, 4, 5], true, tile_w, box_name, box_tip).clicked() {
                            let color = self.dialogs.format.fmt_border_color;
                            let outer_pen = Border { style: 2, color };
                            let inner_pen = Border { style: 1, color };
                            for i in 0..4 {
                                self.set_draft_line(i, outer_pen);
                            }
                            if h {
                                self.set_draft_line(4, inner_pen);
                            }
                            if v {
                                self.set_draft_line(5, inner_pen);
                            }
                        }
                    });

                    ui.add_space(8.0);
                    crate::wps_dialogs::fmt_section_title(ui, if en { "Border" } else { "边框" });
                    ui.add_space(4.0);
                    let preview_w = 232.0_f32;
                    let preview_h = 122.0_f32;
                    let left_pad = ((ui.available_width() - (26.0 + 10.0 + preview_w)) * 0.5).max(0.0);
                    ui.horizontal(|ui| {
                        ui.add_space(left_pad);
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 0.0;
                            self.edge_button(ui, 2, true);
                            ui.add_space(22.0);
                            self.edge_button(ui, 4, h);
                            ui.add_space(22.0);
                            self.edge_button(ui, 3, true);
                        });
                        ui.add_space(10.0);
                        let (outer, response) =
                            ui.allocate_exact_size(Vec2::new(preview_w, preview_h), Sense::click());
                        if response.hovered() {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        ui.painter().rect(
                            outer,
                            4.0,
                            pal.grid_bg,
                            Stroke::new(1.0_f32, pal.card_border),
                            egui::StrokeKind::Inside,
                        );
                        let cell = outer.shrink(10.0);
                        // 四角经典参考裁切角标
                        let tick_stroke = Stroke::new(1.0_f32, pal.text_muted);
                        let tk = 4.0;
                        for (pt, dx, dy) in [
                            (cell.left_top(), -tk, -tk),
                            (cell.right_top(), tk, -tk),
                            (cell.left_bottom(), -tk, tk),
                            (cell.right_bottom(), tk, tk),
                        ] {
                            ui.painter().line_segment([pt, pt + egui::vec2(dx, 0.0)], tick_stroke);
                            ui.painter().line_segment([pt, pt + egui::vec2(0.0, dy)], tick_stroke);
                        }

                        let nx = if v { 2 } else { 1 };
                        let ny = if h { 2 } else { 1 };
                        let resolve_line_col = |c: [u8; 3]| {
                            if c == [0, 0, 0] && pal.theme.is_dark() {
                                pal.default_cell_text
                            } else {
                                Color32::from_rgb(c[0], c[1], c[2])
                            }
                        };
                        for y in 0..ny {
                            for x in 0..nx {
                                let sz =
                                    egui::vec2(cell.width() / nx as f32, cell.height() / ny as f32);
                                let tile = Rect::from_min_size(
                                    cell.min + egui::vec2(x as f32 * sz.x, y as f32 * sz.y),
                                    sz,
                                );
                                ui.painter().text(
                                    tile.center(),
                                    egui::Align2::CENTER_CENTER,
                                    if en { "Text" } else { "文本" },
                                    egui::FontId::proportional(13.),
                                    pal.default_cell_text,
                                );
                                for i in [6, 7] {
                                    let line = self.dialogs.format.fmt_lines[i];
                                    if line.style != 0 {
                                        let [a, b] = endpoints(tile, i);
                                        crate::border_lines::paint(
                                            ui.painter(),
                                            a,
                                            b,
                                            line.style,
                                            resolve_line_col(line.color),
                                            1.,
                                        );
                                    }
                                }
                            }
                        }
                        for i in 0..6 {
                            if (i == 4 && !h) || (i == 5 && !v) {
                                continue;
                            }
                            let [a, b] = endpoints(cell, i);
                            let line = self.dialogs.format.fmt_lines[i];
                            if line.style == 0 {
                                crate::border_lines::paint(
                                    ui.painter(),
                                    a,
                                    b,
                                    6,
                                    pal.grid_line,
                                    1.,
                                );
                            } else {
                                crate::border_lines::paint(
                                    ui.painter(),
                                    a,
                                    b,
                                    line.style,
                                    resolve_line_col(line.color),
                                    1.,
                                );
                            }
                        }
                        if response.clicked() {
                            if let Some(p) = response.interact_pointer_pos() {
                                let d = [
                                    (p.x - cell.left()).abs(),
                                    (p.x - cell.right()).abs(),
                                    (p.y - cell.top()).abs(),
                                    (p.y - cell.bottom()).abs(),
                                    if h {
                                        (p.y - cell.center().y).abs()
                                    } else {
                                        f32::INFINITY
                                    },
                                    if v {
                                        (p.x - cell.center().x).abs()
                                    } else {
                                        f32::INFINITY
                                    },
                                ];
                                if let Some((i, _)) = d
                                    .iter()
                                    .enumerate()
                                    .filter(|(_, v)| **v <= 6.)
                                    .min_by(|(_, a), (_, b)| a.total_cmp(b))
                                {
                                    self.toggle_line(i);
                                } else if cell.contains(p) {
                                    let w = cell.width() / nx as f32;
                                    let ht = cell.height() / ny as f32;
                                    let x = (p.x - cell.left()) % w;
                                    let y = (p.y - cell.top()) % ht;
                                    let down = (x * ht - y * w).abs() / w.hypot(ht);
                                    let up = (x * ht - (ht - y) * w).abs() / w.hypot(ht);
                                    if up.min(down) <= 6. {
                                        self.toggle_line(if up < down { 6 } else { 7 });
                                    }
                                }
                            }
                        }
                    });
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 0.0;
                        ui.add_space(left_pad + 36.0);
                        let gap = (preview_w - 5.0 * 26.0) / 4.0;
                        for (idx, i) in [6, 0, 5, 1, 7].into_iter().enumerate() {
                            if idx > 0 {
                                ui.add_space(gap);
                            }
                            self.edge_button(ui, i, i != 5 || v);
                        }
                    });

                    ui.add_space(8.0);
                    ui.label(
                        egui::RichText::new(if en {
                            "Choose line style & color on the left, then click presets, edge buttons, or preview edges."
                        } else {
                            "先在左侧选择线型和颜色，再单击预置卡片、边线按钮或预览区边线。"
                        })
                        .size(crate::ui_kit::T_SMALL)
                        .color(pal.text_weak),
                    );
                });
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn border_dialog_keeps_draft_and_feedback_when_edit_is_blocked() {
        let _env = crate::test_env::TestEnv::new("border_dialog_blocked");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.open_format_dialog();
        app.toggle_line(0);
        app.doc.calc.deps_pending = true;
        app.apply_format_dialog();
        assert!(app.dialogs.format.fmt_dlg);
        assert!(app.status.contains("后台构建依赖图"));
        assert!(app.wb.styles.get(app.wb.sheet(0).style_of(0, 0)).border[0].is_none());
        app.doc.calc.deps_pending = false;
        app.apply_format_dialog();
        assert!(!app.dialogs.format.fmt_dlg);
        assert_eq!(
            app.wb.styles.get(app.wb.sheet(0).style_of(0, 0)).border[0].style,
            1
        );
    }

    #[test]
    fn border_dialog_keeps_per_edge_pens_and_inside_is_independent_of_outline() {
        let _env = crate::test_env::TestEnv::new("border_dialog_pens");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.sel = (0, 0);
        app.sel_end = (1, 1);
        app.open_format_dialog();
        let red = Border {
            style: 3,
            color: [200, 0, 0],
        };
        let blue = Border {
            style: 4,
            color: [0, 0, 200],
        };
        app.set_draft_line(0, red);
        app.set_draft_line(4, blue);
        app.set_draft_line(6, red);
        app.apply_format_dialog();
        let sh = app.wb.sheet(0);
        let tl = app.wb.styles.get(sh.style_of(0, 0));
        let br = app.wb.styles.get(sh.style_of(1, 1));
        assert_eq!(tl.border, [red, Border::default(), Border::default(), blue]);
        assert_eq!(
            br.border,
            [
                Border::default(),
                Border::default(),
                blue,
                Border::default()
            ]
        );
        assert!(
            tl.diagonal
                .as_ref()
                .is_some_and(|d| d.up && !d.down && d.color == red.color)
        );
        app.open_format_dialog();
        app.set_draft_line(0, Border::default());
        app.cancel_format_dialog();
        assert_eq!(
            app.wb.styles.get(app.wb.sheet(0).style_of(0, 0)).border[0],
            red
        );
    }
}
