//! WPS 风格绘图工具 UI 组件库（纯窄接口模块，零 `SheetApp` 依赖）。
//!
//! 包含：
//! - 分类可视化形状库网格（最近使用 + 7 大分类共 52 种矢量图标 + 锁定绘图模式）；
//! - WPS 形状预设样式库、主题色板、轮廓线型与箭头选择器；
//! - 右侧可停靠「设置对象格式」侧边栏（统一使用 `ui_kit::side_panel_card` 与显式 `.auto_shrink([false, false])`）；
//! - 画布悬浮快捷工具条与形状右键菜单。

use crate::i18n::{is_en, pick};
use crate::shape_geometry;
use crate::{theme, ui_kit};
use eframe::egui::{self, Align2, Color32, FontId, Pos2, Rect, Sense, Stroke, Vec2};
use sheetcore::textbox::{ShapeArrowEnd, ShapeCategory, ShapeKind, ShapeLineDash, TextBox};

/// WPS 预设形状样式（一键套用填充、边框、文字色与阴影）。
#[derive(Clone, Copy, Debug)]
pub(crate) struct ShapeStylePreset {
    #[allow(dead_code)]
    pub id: &'static str,
    pub label_zh: &'static str,
    pub label_en: &'static str,
    pub fill: Option<[u8; 3]>,
    pub fill_alpha: u8,
    pub line: Option<[u8; 3]>,
    pub line_width_pt: f32,
    pub text_color: [u8; 3],
    pub shadow: bool,
}

pub(crate) const WPS_SHAPE_PRESETS: [ShapeStylePreset; 8] = [
    ShapeStylePreset {
        id: "blue_solid",
        label_zh: "商务蓝",
        label_en: "Blue Solid",
        fill: Some([0x44, 0x72, 0xC4]),
        fill_alpha: 255,
        line: Some([0x2F, 0x55, 0x97]),
        line_width_pt: 1.25,
        text_color: [0xFF, 0xFF, 0xFF],
        shadow: false,
    },
    ShapeStylePreset {
        id: "blue_soft",
        label_zh: "浅蓝卡片",
        label_en: "Soft Blue",
        fill: Some([0xDE, 0xEB, 0xF7]),
        fill_alpha: 255,
        line: Some([0x2F, 0x55, 0x97]),
        line_width_pt: 1.25,
        text_color: [0x1F, 0x38, 0x64],
        shadow: false,
    },
    ShapeStylePreset {
        id: "green_solid",
        label_zh: "翡翠绿",
        label_en: "Emerald",
        fill: Some([0x70, 0xAD, 0x47]),
        fill_alpha: 255,
        line: Some([0x50, 0x7E, 0x32]),
        line_width_pt: 1.25,
        text_color: [0xFF, 0xFF, 0xFF],
        shadow: false,
    },
    ShapeStylePreset {
        id: "orange_solid",
        label_zh: "暖阳橙",
        label_en: "Amber",
        fill: Some([0xED, 0x7D, 0x31]),
        fill_alpha: 255,
        line: Some([0xAE, 0x5A, 0x21]),
        line_width_pt: 1.25,
        text_color: [0xFF, 0xFF, 0xFF],
        shadow: false,
    },
    ShapeStylePreset {
        id: "gold_note",
        label_zh: "柔光黄",
        label_en: "Soft Gold",
        fill: Some([0xFF, 0xF2, 0xCC]),
        fill_alpha: 255,
        line: Some([0xBF, 0x90, 0x00]),
        line_width_pt: 1.25,
        text_color: [0x3B, 0x2B, 0x00],
        shadow: true,
    },
    ShapeStylePreset {
        id: "red_alert",
        label_zh: "警示红",
        label_en: "Alert Red",
        fill: Some([0xFC, 0xE4, 0xD6]),
        fill_alpha: 255,
        line: Some([0xC0, 0x00, 0x00]),
        line_width_pt: 1.5,
        text_color: [0x9C, 0x00, 0x06],
        shadow: false,
    },
    ShapeStylePreset {
        id: "slate_dark",
        label_zh: "石墨灰",
        label_en: "Slate",
        fill: Some([0x59, 0x59, 0x59]),
        fill_alpha: 255,
        line: Some([0x3B, 0x3B, 0x3B]),
        line_width_pt: 1.25,
        text_color: [0xFF, 0xFF, 0xFF],
        shadow: true,
    },
    ShapeStylePreset {
        id: "outline_clean",
        label_zh: "极简线框",
        label_en: "Clean Outline",
        fill: Some([0xFF, 0xFF, 0xFF]),
        fill_alpha: 255,
        line: Some([0x44, 0x72, 0xC4]),
        line_width_pt: 1.5,
        text_color: [0x1F, 0x1F, 0x1F],
        shadow: false,
    },
];

/// WPS/Office 主题色板（4 行 × 8 列 = 32 色）+ 常用标准色（8 色）。
pub(crate) const WPS_PALETTE_ROWS: [[[u8; 3]; 8]; 5] = [
    // 主色行
    [
        [0xFF, 0xFF, 0xFF],
        [0x00, 0x00, 0x00],
        [0x44, 0x72, 0xC4],
        [0xED, 0x7D, 0x31],
        [0xA5, 0xA5, 0xA5],
        [0xFF, 0xC0, 0x00],
        [0x5B, 0x9B, 0xD5],
        [0x70, 0xAD, 0x47],
    ],
    // 浅色 80%
    [
        [0xF2, 0xF2, 0xF2],
        [0x7F, 0x7F, 0x7F],
        [0xD9, 0xE1, 0xF2],
        [0xFC, 0xE4, 0xD6],
        [0xED, 0xED, 0xED],
        [0xFF, 0xF2, 0xCC],
        [0xDE, 0xEB, 0xF7],
        [0xE2, 0xEF, 0xDA],
    ],
    // 中浅 40%
    [
        [0xD9, 0xD9, 0xD9],
        [0x59, 0x59, 0x59],
        [0x8E, 0xA9, 0xDB],
        [0xF4, 0xB0, 0x84],
        [0xC9, 0xC9, 0xC9],
        [0xFF, 0xD9, 0x66],
        [0x9B, 0xC2, 0xE6],
        [0xA9, 0xD0, 0x8E],
    ],
    // 深色 25%
    [
        [0xBF, 0xBF, 0xBF],
        [0x3F, 0x3F, 0x3F],
        [0x2F, 0x55, 0x97],
        [0xC6, 0x59, 0x11],
        [0x7B, 0x7B, 0x7B],
        [0xBF, 0x8F, 0x00],
        [0x2E, 0x75, 0xB6],
        [0x54, 0x82, 0x35],
    ],
    // 标准色
    [
        [0xC0, 0x00, 0x00],
        [0xFF, 0x00, 0x00],
        [0xFF, 0xC0, 0x00],
        [0xFF, 0xFF, 0x00],
        [0x00, 0xB0, 0x50],
        [0x00, 0xB0, 0xF0],
        [0x00, 0x70, 0xC0],
        [0x70, 0x30, 0xA0],
    ],
];

/// 形状右键菜单、悬浮工具条或格式面板触发的统一命令。
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ShapeQuickAction {
    EditText,
    ChangeKind(ShapeKind),
    OpenChangeShapePicker(Pos2),
    ApplyPreset(usize),
    SetFill(Option<[u8; 3]>),
    SetLine(Option<[u8; 3]>),
    SetLineWidth(f32),
    SetLineDash(ShapeLineDash),
    SetArrows(ShapeArrowEnd, ShapeArrowEnd),
    ToggleShadow,
    Rotate90Cw,
    Rotate90Ccw,
    FlipH,
    FlipV,
    ResetRotation,
    ResetAdj,
    BringToFront,
    BringForward,
    SendBackward,
    SendToBack,
    SnapToGrid,
    Cut,
    Copy,
    Duplicate,
    Delete,
    ToggleStudio,
    ResizePx(f32, f32),
}

/// 形状库弹窗操作结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ShapeGalleryOutcome {
    PickShape(ShapeKind),
    ToggleLockDrawMode,
    QuickInsertTextBox,
}

/// 绘制 WPS 分类可视化形状库（52 种矢量图标 + 最近使用 + 锁定绘图模式）。
pub(crate) fn draw_shapes_gallery(
    ui: &mut egui::Ui,
    recent: &[ShapeKind],
    current_kind: Option<ShapeKind>,
    change_mode: bool,
    lock_draw_mode: bool,
) -> Option<ShapeGalleryOutcome> {
    let pal = theme::palette();
    let en = is_en();
    let mut out: Option<ShapeGalleryOutcome> = None;

    let draw_section = |ui: &mut egui::Ui,
                        title: &str,
                        kinds: &[ShapeKind],
                        selected: Option<ShapeKind>,
                        out: &mut Option<ShapeGalleryOutcome>| {
        if kinds.is_empty() {
            return;
        }
        ui.add_space(3.0);
        ui.horizontal(|ui| {
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new(title)
                    .size(11.0)
                    .strong()
                    .color(pal.text_weak),
            );
        });
        ui.add_space(2.0);
        const COLS: usize = 10;
        const TILE: f32 = 30.0;
        for chunk in kinds.chunks(COLS) {
            ui.horizontal(|ui| {
                ui.add_space(4.0);
                ui.spacing_mut().item_spacing = Vec2::new(3.0, 3.0);
                for &k in chunk {
                    let is_cur = selected == Some(k);
                    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(TILE), Sense::click());
                    let hov = resp.hovered();
                    let bg = if is_cur {
                        pal.accent_tint
                    } else if resp.is_pointer_button_down_on() {
                        pal.pressed
                    } else if hov {
                        pal.hover
                    } else {
                        Color32::TRANSPARENT
                    };
                    if bg != Color32::TRANSPARENT {
                        ui.painter().rect_filled(rect, 4.0, bg);
                    }
                    if is_cur || hov {
                        ui.painter().rect_stroke(
                            rect,
                            4.0,
                            Stroke::new(1.0_f32, if is_cur { pal.accent } else { pal.card_border }),
                            egui::StrokeKind::Inside,
                        );
                    }
                    let stroke_col = if is_cur { pal.accent } else { pal.text };
                    let fill_col = if is_cur {
                        Color32::from_rgba_unmultiplied(
                            pal.accent.r(),
                            pal.accent.g(),
                            pal.accent.b(),
                            48,
                        )
                    } else {
                        Color32::from_rgba_unmultiplied(
                            pal.accent.r(),
                            pal.accent.g(),
                            pal.accent.b(),
                            28,
                        )
                    };
                    shape_geometry::paint_shape_icon(ui.painter(), rect, k, stroke_col, fill_col);
                    let tip = if en { k.label_en() } else { k.label() };
                    if resp.on_hover_text(tip).clicked() {
                        *out = Some(ShapeGalleryOutcome::PickShape(k));
                    }
                }
            });
            ui.add_space(2.0);
        }
    };

    if !change_mode {
        let rec_list: &[ShapeKind] = if recent.is_empty() {
            &ShapeKind::DEFAULT_RECENT
        } else {
            recent
        };
        draw_section(
            ui,
            pick("最近使用的形状", "Recently Used Shapes"),
            rec_list,
            None,
            &mut out,
        );
    }
    for cat in ShapeCategory::ALL {
        draw_section(
            ui,
            if en { cat.label_en() } else { cat.label() },
            ShapeKind::by_category(cat),
            current_kind,
            &mut out,
        );
    }

    if !change_mode {
        ui.add_space(4.0);
        ui.separator();
        ui.add_space(2.0);
        ui.horizontal(|ui| {
            ui.add_space(4.0);
            let mut locked = lock_draw_mode;
            if ui
                .checkbox(
                    &mut locked,
                    egui::RichText::new(pick("锁定绘图模式", "Lock Drawing Mode")).size(11.5),
                )
                .on_hover_text(pick(
                    "开启后可连续绘制多个同类形状，按 Esc 退出",
                    "Draw multiple shapes continuously; press Esc to exit",
                ))
                .changed()
            {
                out = Some(ShapeGalleryOutcome::ToggleLockDrawMode);
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add_space(4.0);
                if ui
                    .small_button(pick("直接插入文本框", "Insert Text Box"))
                    .clicked()
                {
                    out = Some(ShapeGalleryOutcome::QuickInsertTextBox);
                }
            });
        });
    }

    out
}

/// 绘制 WPS 颜色色板网格（支持「无颜色」+ 40 色主题与标准色）。
pub(crate) fn draw_color_palette(
    ui: &mut egui::Ui,
    current: Option<[u8; 3]>,
    allow_none: bool,
    none_label: &str,
) -> Option<Option<[u8; 3]>> {
    let pal = theme::palette();
    let mut picked: Option<Option<[u8; 3]>> = None;
    if allow_none {
        let is_none = current.is_none();
        let (r, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width().min(196.0), 22.0), Sense::click());
        let bg = if is_none {
            pal.accent_tint
        } else if resp.hovered() {
            pal.hover
        } else {
            Color32::TRANSPARENT
        };
        ui.painter().rect_filled(r, 4.0, bg);
        let sw = Rect::from_center_size(Pos2::new(r.left() + 13.0, r.center().y), Vec2::splat(13.0));
        ui.painter().rect_filled(sw, 2.0, pal.card_bg);
        ui.painter().rect_stroke(sw, 2.0, Stroke::new(1.0_f32, pal.card_border), egui::StrokeKind::Inside);
        ui.painter().line_segment([sw.left_bottom(), sw.right_top()], Stroke::new(1.2_f32, pal.err_fg));
        ui.painter().text(
            Pos2::new(r.left() + 26.0, r.center().y),
            Align2::LEFT_CENTER,
            none_label,
            FontId::proportional(11.5),
            pal.text,
        );
        if resp.clicked() {
            picked = Some(None);
        }
        ui.add_space(3.0);
    }
    for (row_idx, row) in WPS_PALETTE_ROWS.iter().enumerate() {
        if row_idx == 4 {
            ui.add_space(3.0);
        }
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(3.0, 3.0);
            for &rgb in row {
                let (r, resp) = ui.allocate_exact_size(Vec2::splat(20.0), Sense::click());
                let c = Color32::from_rgb(rgb[0], rgb[1], rgb[2]);
                ui.painter().rect_filled(r.shrink(1.0), 3.0, c);
                let active = current == Some(rgb);
                let border = if active {
                    Stroke::new(2.0_f32, pal.accent)
                } else if resp.hovered() {
                    Stroke::new(1.5_f32, pal.text)
                } else {
                    Stroke::new(1.0_f32, pal.card_border)
                };
                ui.painter().rect_stroke(r, 3.0, border, egui::StrokeKind::Inside);
                if resp.clicked() {
                    picked = Some(Some(rgb));
                }
            }
        });
    }
    picked
}

/// 渲染功能区下拉菜单中的形状预设样式网格（2 列 × 4 行）。
pub(crate) fn draw_shape_style_presets_grid(
    ui: &mut egui::Ui,
    tb: Option<&TextBox>,
) -> Option<usize> {
    let pal = theme::palette();
    let en = is_en();
    let mut picked = None;
    for chunk in WPS_SHAPE_PRESETS.chunks(4).enumerate() {
        let base = chunk.0 * 4;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(5.0, 5.0);
            for (offset, p) in chunk.1.iter().enumerate() {
                let idx = base + offset;
                let (r, resp) = ui.allocate_exact_size(Vec2::new(48.0, 28.0), Sense::click());
                let active = tb.is_some_and(|t| t.fill == p.fill && t.line == p.line);
                let fill = p
                    .fill
                    .map(|f| Color32::from_rgba_unmultiplied(f[0], f[1], f[2], p.fill_alpha))
                    .unwrap_or(pal.card_bg);
                let line = p
                    .line
                    .map(|l| Color32::from_rgb(l[0], l[1], l[2]))
                    .unwrap_or(pal.card_border);
                if p.shadow {
                    ui.painter().rect_filled(
                        r.translate(Vec2::new(2.0, 2.0)),
                        4.0,
                        Color32::from_black_alpha(44),
                    );
                }
                ui.painter().rect_filled(r, 4.0, fill);
                ui.painter().rect_stroke(
                    r,
                    4.0,
                    Stroke::new(if active { 2.0_f32 } else { 1.2_f32 }, if active { pal.accent } else { line }),
                    egui::StrokeKind::Inside,
                );
                let txt = Color32::from_rgb(p.text_color[0], p.text_color[1], p.text_color[2]);
                ui.painter().text(r.center(), Align2::CENTER_CENTER, "Aa", FontId::proportional(11.5), txt);
                let lbl = if en { p.label_en } else { p.label_zh };
                if resp.on_hover_text(lbl).clicked() {
                    picked = Some(idx);
                }
            }
        });
        ui.add_space(3.0);
    }
    picked
}

/// 选中形状上方的悬浮快捷工具条（对标 WPS 浮动操作栏）。
pub(crate) fn draw_shape_float_toolbar(
    ctx: &egui::Context,
    anchor_rect: Rect,
    grid_bounds: Rect,
    tb: &TextBox,
    multi_count: usize,
    studio_open: bool,
) -> Option<ShapeQuickAction> {
    let mut act: Option<ShapeQuickAction> = None;
    let caps = tb.capabilities();
    let bar_w = 430.0_f32;
    let bar_y = (anchor_rect.top() - 56.0).max(grid_bounds.top() + 4.0);
    let bar_x = anchor_rect
        .left()
        .clamp(grid_bounds.left() + 4.0, (grid_bounds.right() - bar_w).max(grid_bounds.left() + 4.0));
    egui::Area::new(egui::Id::new("shape_float_toolbar"))
        .fixed_pos(Pos2::new(bar_x, bar_y))
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            let pal = theme::palette();
            egui::Frame::NONE
                .fill(pal.card_bg)
                .stroke(Stroke::new(1.0_f32, pal.card_border))
                .corner_radius(5.0)
                .shadow(egui::Shadow {
                    offset: [0, 2],
                    blur: 8,
                    spread: 0,
                    color: Color32::from_black_alpha(32),
                })
                .inner_margin(egui::Margin::symmetric(6, 3))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        if multi_count > 1 {
                            ui.label(
                                egui::RichText::new(format!("已选 {multi_count}"))
                                    .size(11.0)
                                    .strong()
                                    .color(pal.accent),
                            );
                        } else if caps.supports_text
                            && ui.small_button(pick("编辑文字", "Text")).clicked()
                        {
                            act = Some(ShapeQuickAction::EditText);
                        }
                        let chg_resp = ui.small_button(pick("换形状 ▾", "Shape ▾"));
                        if chg_resp.clicked() {
                            act = Some(ShapeQuickAction::OpenChangeShapePicker(
                                chg_resp.rect.left_bottom(),
                            ));
                        }
                        if caps.supports_rotation
                            && ui.small_button(pick("旋转90°", "Rot 90°")).clicked()
                        {
                            act = Some(ShapeQuickAction::Rotate90Cw);
                        }
                        if ui.small_button(pick("置顶", "Front")).clicked() {
                            act = Some(ShapeQuickAction::BringToFront);
                        }
                        if ui.small_button(pick("置底", "Back")).clicked() {
                            act = Some(ShapeQuickAction::SendToBack);
                        }
                        if ui.small_button(pick("吸附网格", "Snap")).on_hover_text(pick("将对象边缘精确贴合到单元格网格线", "Snap edges to cell gridlines")).clicked() {
                            act = Some(ShapeQuickAction::SnapToGrid);
                        }
                        if ui.small_button(pick("复制", "Dup")).clicked() {
                            act = Some(ShapeQuickAction::Duplicate);
                        }
                        let fmt_lbl = if studio_open {
                            pick("收起格式", "Close Panel")
                        } else {
                            pick("设置格式", "Format")
                        };
                        if ui.small_button(fmt_lbl).clicked() {
                            act = Some(ShapeQuickAction::ToggleStudio);
                        }
                        if ui
                            .small_button(egui::RichText::new(pick("删除", "Del")).color(pal.err_fg))
                            .clicked()
                        {
                            act = Some(ShapeQuickAction::Delete);
                        }
                    });
                });
        });
    act
}

/// 形状专属右键菜单（支持编辑文字、换形状、剪贴板、层级、旋转翻转、吸附网格、格式面板、删除）。
pub(crate) fn draw_shape_context_menu(
    ctx: &egui::Context,
    pos: Pos2,
    tb: &TextBox,
) -> (Option<ShapeQuickAction>, bool) {
    let mut act: Option<ShapeQuickAction> = None;
    let mut close = false;
    let caps = tb.capabilities();
    let screen = ctx.screen_rect().shrink(6.0);
    let area = egui::Area::new(egui::Id::new("shape_ctx_menu_popup"))
        .fixed_pos(pos)
        .constrain_to(screen)
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            ui_kit::popup_frame(ui.style()).show(ui, |ui| {
                ui.set_width(188.0);
                ui.spacing_mut().item_spacing.y = 2.0;
                let mut item = |ui: &mut egui::Ui, label: &str, shortcut: &str, out_act: ShapeQuickAction| {
                    let pal = theme::palette();
                    let (r, resp) = ui.allocate_exact_size(Vec2::new(180.0, 25.0), Sense::click());
                    if resp.hovered() {
                        ui.painter().rect_filled(r, 4.0, pal.hover);
                    }
                    ui.painter().text(
                        Pos2::new(r.left() + 10.0, r.center().y),
                        Align2::LEFT_CENTER,
                        label,
                        FontId::proportional(12.0),
                        pal.text,
                    );
                    if !shortcut.is_empty() {
                        ui.painter().text(
                            Pos2::new(r.right() - 8.0, r.center().y),
                            Align2::RIGHT_CENTER,
                            shortcut,
                            FontId::proportional(10.5),
                            pal.text_weak,
                        );
                    }
                    if resp.clicked() {
                        act = Some(out_act);
                        close = true;
                    }
                };

                if caps.supports_text {
                    item(ui, pick("编辑文字", "Edit Text"), "F2", ShapeQuickAction::EditText);
                }
                item(
                    ui,
                    pick("更改形状…", "Change Shape…"),
                    "",
                    ShapeQuickAction::OpenChangeShapePicker(Pos2::new(pos.x + 188.0, pos.y)),
                );
                ui.separator();
                item(ui, pick("剪切", "Cut"), "Ctrl+X", ShapeQuickAction::Cut);
                item(ui, pick("复制", "Copy"), "Ctrl+C", ShapeQuickAction::Copy);
                item(ui, pick("复制一份", "Duplicate"), "Ctrl+D", ShapeQuickAction::Duplicate);
                ui.separator();
                item(ui, pick("置于顶层", "Bring to Front"), "", ShapeQuickAction::BringToFront);
                item(ui, pick("上移一层", "Bring Forward"), "", ShapeQuickAction::BringForward);
                item(ui, pick("下移一层", "Send Backward"), "", ShapeQuickAction::SendBackward);
                item(ui, pick("置于底层", "Send to Back"), "", ShapeQuickAction::SendToBack);
                ui.separator();
                if caps.supports_rotation {
                    item(ui, pick("向右旋转 90°", "Rotate Right 90°"), "", ShapeQuickAction::Rotate90Cw);
                    item(ui, pick("向左旋转 90°", "Rotate Left 90°"), "", ShapeQuickAction::Rotate90Ccw);
                }
                item(ui, pick("水平翻转", "Flip Horizontal"), "", ShapeQuickAction::FlipH);
                item(ui, pick("垂直翻转", "Flip Vertical"), "", ShapeQuickAction::FlipV);
                item(ui, pick("吸附到单元格网格", "Snap to Cell Grid"), "Alt", ShapeQuickAction::SnapToGrid);
                ui.separator();
                item(ui, pick("设置对象格式…", "Format Shape…"), "", ShapeQuickAction::ToggleStudio);
                item(ui, pick("删除", "Delete"), "Del", ShapeQuickAction::Delete);
            });
        });

    let clicked_outside = ctx.input(|i| {
        (i.pointer.primary_pressed() || i.pointer.secondary_pressed())
            && i.pointer
                .interact_pos()
                .is_some_and(|p| !area.response.rect.contains(p))
    });
    if clicked_outside || ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
        close = true;
    }
    (act, close)
}

/// 右侧「设置对象格式」侧边栏单帧交互结果。
#[derive(Default)]
pub(crate) struct ShapeStudioOutput {
    pub changed: bool,
    pub commit_now: bool,
    pub action: Option<ShapeQuickAction>,
    pub close_requested: bool,
}

/// 右侧停靠式「设置对象格式」设计面板（对标 WPS 右侧对象属性面板，严格走 `ui_kit::side_panel_card`）。
pub(crate) fn draw_shape_studio_panel(
    ctx: &egui::Context,
    tb: &mut TextBox,
    size_px: (f32, f32),
    active_tab: &mut u8,
    multi_count: usize,
) -> ShapeStudioOutput {
    let mut out = ShapeStudioOutput::default();
    let en = is_en();
    let pal = theme::palette();
    let caps = tb.capabilities();
    if !caps.supports_text && *active_tab == 2 {
        *active_tab = 0;
    }

    ui_kit::side_panel_card("shape_studio_panel", 296.0, 260.0..=380.0).show(ctx, |ui, _inner_w| {
        // 顶部标题栏
        ui.horizontal(|ui| {
            let title = if multi_count > 1 {
                if en {
                    format!("Format Shapes ({multi_count})")
                } else {
                    format!("设置对象格式（已选 {multi_count} 项）")
                }
            } else {
                pick("设置对象格式", "Format Shape").to_string()
            };
            ui.label(
                egui::RichText::new(title)
                    .size(13.5)
                    .strong()
                    .color(pal.text),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("×").on_hover_text(pick("关闭", "Close")).clicked() {
                    out.close_requested = true;
                }
            });
        });
        ui.add_space(4.0);

        // 页签：填充与线条 / 大小与变形（仅支持正文的形状显示「文本选项」，避免线条类暴露空壳页签）
        ui.horizontal(|ui| {
            let mut tabs = vec![
                (0u8, pick("填充与线条", "Fill & Line")),
                (1u8, pick("大小与变形", "Size & Shape")),
            ];
            if caps.supports_text {
                tabs.push((2u8, pick("文本选项", "Text")));
            }
            for (idx, lbl) in tabs {
                if ui.selectable_label(*active_tab == idx, lbl).clicked() {
                    *active_tab = idx;
                }
            }
        });
        ui.separator();

        egui::ScrollArea::vertical()
            .id_salt("shape_studio_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 6.0;
                match *active_tab {
                    0 => {
                        // 1. 预设主题样式
                        ui.label(
                            egui::RichText::new(pick("快捷样式", "Quick Styles"))
                                .size(11.5)
                                .strong()
                                .color(pal.text_weak),
                        );
                        if let Some(pidx) = draw_shape_style_presets_grid(ui, Some(tb)) {
                            out.action = Some(ShapeQuickAction::ApplyPreset(pidx));
                        }
                        ui.separator();

                        // 2. 填充（查询 ShapeCapabilities 单一真源，开放轮廓线条/大括号不显示无效填充）
                        if caps.supports_fill {
                            ui.label(
                                egui::RichText::new(pick("形状填充", "Fill"))
                                    .size(11.5)
                                    .strong()
                                    .color(pal.text_weak),
                            );
                            if let Some(next_fill) = draw_color_palette(
                                ui,
                                tb.fill,
                                true,
                                pick("无填充", "No Fill"),
                            ) {
                                tb.fill = next_fill;
                                out.changed = true;
                                out.commit_now = true;
                            }
                            if tb.fill.is_some() {
                                let mut opacity_pct = (tb.fill_alpha as f32 / 255.0 * 100.0).round();
                                ui.horizontal(|ui| {
                                    ui.label(egui::RichText::new(pick("不透明度", "Opacity")).size(11.5).weak());
                                    let sl = ui.add(
                                        ui_kit::VectorSlider::new(&mut opacity_pct, 5.0..=100.0)
                                            .a11y_label(pick("不透明度", "Opacity"))
                                            .suffix("%")
                                            .fixed_decimals(0),
                                    );
                                    if sl.changed() {
                                        tb.fill_alpha =
                                            ((opacity_pct / 100.0) * 255.0).round().clamp(1.0, 255.0) as u8;
                                        out.changed = true;
                                    }
                                    if sl.drag_stopped() || sl.lost_focus() {
                                        out.commit_now = true;
                                    }
                                });
                            }
                            ui.separator();
                        }

                        // 3. 轮廓线条
                        ui.label(
                            egui::RichText::new(pick("轮廓线条", "Outline"))
                                .size(11.5)
                                .strong()
                                .color(pal.text_weak),
                        );
                        if let Some(next_line) = draw_color_palette(
                            ui,
                            tb.line,
                            caps.supports_no_outline,
                            pick("无轮廓", "No Outline"),
                        ) {
                            tb.line = next_line;
                            out.changed = true;
                            out.commit_now = true;
                        }
                        if tb.line.is_some() {
                            ui.horizontal(|ui| {
                                ui.label(egui::RichText::new(pick("粗细", "Width")).size(11.5).weak());
                                let sl = ui.add(
                                    ui_kit::VectorSlider::new(&mut tb.line_width_pt, 0.5..=8.0)
                                        .a11y_label(pick("粗细", "Width"))
                                        .step_by(0.25)
                                        .suffix(" pt")
                                        .fixed_decimals(2),
                                );
                                if sl.changed() {
                                    out.changed = true;
                                }
                                if sl.drag_stopped() || sl.lost_focus() {
                                    out.commit_now = true;
                                }
                            });
                            ui.horizontal_wrapped(|ui| {
                                ui.label(egui::RichText::new(pick("虚线", "Dash")).size(11.5).weak());
                                for d in ShapeLineDash::ALL {
                                    let lbl = if en { d.label_en() } else { d.label() };
                                    if ui.selectable_label(tb.line_dash == d, lbl).clicked() {
                                        tb.line_dash = d;
                                        out.changed = true;
                                        out.commit_now = true;
                                    }
                                }
                            });
                            if caps.supports_arrows {
                                ui.horizontal(|ui| {
                                    ui.label(egui::RichText::new(pick("起点箭头", "Start")).size(11.5).weak());
                                    egui::ComboBox::from_id_salt("shape_head_arrow")
                                        .selected_text(if en {
                                            tb.head_arrow.label_en()
                                        } else {
                                            tb.head_arrow.label()
                                        })
                                        .width(124.0)
                                        .show_ui(ui, |ui| {
                                            for a in ShapeArrowEnd::ALL {
                                                let lbl = if en { a.label_en() } else { a.label() };
                                                if ui.selectable_label(tb.head_arrow == a, lbl).clicked() {
                                                    tb.head_arrow = a;
                                                    out.changed = true;
                                                    out.commit_now = true;
                                                }
                                            }
                                        });
                                });
                                ui.horizontal(|ui| {
                                    ui.label(egui::RichText::new(pick("终点箭头", "End")).size(11.5).weak());
                                    egui::ComboBox::from_id_salt("shape_tail_arrow")
                                        .selected_text(if en {
                                            tb.tail_arrow.label_en()
                                        } else {
                                            tb.tail_arrow.label()
                                        })
                                        .width(124.0)
                                        .show_ui(ui, |ui| {
                                            for a in ShapeArrowEnd::ALL {
                                                let lbl = if en { a.label_en() } else { a.label() };
                                                if ui.selectable_label(tb.tail_arrow == a, lbl).clicked() {
                                                    tb.tail_arrow = a;
                                                    out.changed = true;
                                                    out.commit_now = true;
                                                }
                                            }
                                        });
                                });
                            }
                        }

                        ui.separator();
                        // 4. 效果
                        if ui
                            .checkbox(&mut tb.shadow, pick("外阴影效果", "Drop Shadow"))
                            .changed()
                        {
                            out.changed = true;
                            out.commit_now = true;
                        }
                    }
                    1 => {
                        // 1. 精确尺寸
                        ui.label(
                            egui::RichText::new(pick("尺寸（像素）", "Size (px)"))
                                .size(11.5)
                                .strong()
                                .color(pal.text_weak),
                        );
                        let mut w = size_px.0;
                        let mut h = size_px.1;
                        let mut size_changed = false;
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new(pick("宽", "W")).size(11.5).weak());
                            let rw = ui.add(
                                egui::DragValue::new(&mut w)
                                    .range(16.0..=2400.0)
                                    .speed(1.0)
                                    .suffix(" px"),
                            );
                            if rw.changed() {
                                if tb.lock_aspect && size_px.0 > 1.0 {
                                    h = (w * size_px.1 / size_px.0).clamp(12.0, 2400.0);
                                }
                                size_changed = true;
                            }
                            ui.label(egui::RichText::new(pick("高", "H")).size(11.5).weak());
                            let rh = ui.add(
                                egui::DragValue::new(&mut h)
                                    .range(12.0..=2400.0)
                                    .speed(1.0)
                                    .suffix(" px"),
                            );
                            if rh.changed() {
                                if tb.lock_aspect && size_px.1 > 1.0 {
                                    w = (h * size_px.0 / size_px.1).clamp(16.0, 2400.0);
                                }
                                size_changed = true;
                            }
                        });
                        if size_changed {
                            out.action = Some(ShapeQuickAction::ResizePx(w, h));
                        }
                        if ui
                            .checkbox(&mut tb.lock_aspect, pick("锁定纵横比", "Lock Aspect Ratio"))
                            .changed()
                        {
                            out.changed = true;
                            out.commit_now = true;
                        }
                        ui.separator();

                        // 2. 旋转与翻转
                        ui.label(
                            egui::RichText::new(pick("旋转与翻转", "Rotate & Flip"))
                                .size(11.5)
                                .strong()
                                .color(pal.text_weak),
                        );
                        if caps.supports_rotation {
                            let sl = ui.add(
                                ui_kit::VectorSlider::new(&mut tb.rot_deg, 0.0..=359.0)
                                    .a11y_label(pick("旋转角度", "Rotation"))
                                    .suffix("°")
                                    .fixed_decimals(0),
                            );
                            if sl.changed() {
                                out.changed = true;
                            }
                            if sl.drag_stopped() || sl.lost_focus() {
                                out.commit_now = true;
                            }
                            ui.horizontal(|ui| {
                                for deg in [0.0f32, 90.0, 180.0, 270.0] {
                                    if ui.small_button(format!("{:.0}°", deg)).clicked() {
                                        tb.rot_deg = deg;
                                        out.changed = true;
                                        out.commit_now = true;
                                    }
                                }
                            });
                        }
                        ui.horizontal(|ui| {
                            if ui.small_button(pick("水平翻转", "Flip H")).clicked() {
                                out.action = Some(ShapeQuickAction::FlipH);
                            }
                            if ui.small_button(pick("垂直翻转", "Flip V")).clicked() {
                                out.action = Some(ShapeQuickAction::FlipV);
                            }
                            if ui.small_button(pick("吸附网格", "Snap Grid")).clicked() {
                                out.action = Some(ShapeQuickAction::SnapToGrid);
                            }
                        });

                        // 3. 黄色控制点变形参数（区间直接来自 ShapeCapabilities 单一真源）
                        if caps.supports_adj1
                            && let Some((min1, max1)) = caps.adj1_range
                        {
                            let (def1, def2) = tb.kind.default_adjs();
                            ui.separator();
                            ui.label(
                                egui::RichText::new(pick("形状变形控制（也可拖画布黄点）", "Shape Deformation"))
                                    .size(11.5)
                                    .strong()
                                    .color(pal.text_weak),
                            );
                            let mut v1 = tb.adj1.unwrap_or_else(|| def1.unwrap_or(min1));
                            let sl1 = ui.add(
                                ui_kit::VectorSlider::new(&mut v1, min1..=max1)
                                    .text(pick("参数 1", "Adj 1"))
                                    .fixed_decimals(2),
                            );
                            if sl1.changed() {
                                tb.adj1 = Some(v1);
                                out.changed = true;
                            }
                            if sl1.drag_stopped() || sl1.lost_focus() {
                                out.commit_now = true;
                            }
                            if caps.supports_adj2
                                && let Some((min2, max2)) = caps.adj2_range
                            {
                                let mut v2 = tb.adj2.unwrap_or_else(|| def2.unwrap_or(min2));
                                let sl2 = ui.add(
                                    ui_kit::VectorSlider::new(&mut v2, min2..=max2)
                                        .text(pick("参数 2", "Adj 2"))
                                        .fixed_decimals(2),
                                );
                                if sl2.changed() {
                                    tb.adj2 = Some(v2);
                                    out.changed = true;
                                }
                                if sl2.drag_stopped() || sl2.lost_focus() {
                                    out.commit_now = true;
                                }
                            }
                            if ui.small_button(pick("恢复默认形态", "Reset Geometry")).clicked() {
                                out.action = Some(ShapeQuickAction::ResetAdj);
                            }
                        }

                        ui.separator();
                        // 4. 叠放次序
                        ui.label(
                            egui::RichText::new(pick("排列层级", "Layer Order"))
                                .size(11.5)
                                .strong()
                                .color(pal.text_weak),
                        );
                        ui.horizontal_wrapped(|ui| {
                            if ui.small_button(pick("置于顶层", "Front")).clicked() {
                                out.action = Some(ShapeQuickAction::BringToFront);
                            }
                            if ui.small_button(pick("上移一层", "Forward")).clicked() {
                                out.action = Some(ShapeQuickAction::BringForward);
                            }
                            if ui.small_button(pick("下移一层", "Backward")).clicked() {
                                out.action = Some(ShapeQuickAction::SendBackward);
                            }
                            if ui.small_button(pick("置于底层", "Back")).clicked() {
                                out.action = Some(ShapeQuickAction::SendToBack);
                            }
                        });
                    }
                    _ if caps.supports_text => {
                        // 文本选项页签（走 ui_kit::multiline_edit，自带右键菜单与中文 IME 守卫）
                        ui.label(
                            egui::RichText::new(pick("形状文字（双击画布形状也可直接编辑）", "Shape Text"))
                                .size(11.5)
                                .strong()
                                .color(pal.text_weak),
                        );
                        let text_w = ui.available_width() - 4.0;
                        let te = ui_kit::multiline_input(
                            ui,
                            &mut tb.text,
                            text_w,
                            4,
                            pick("输入形状内文字，支持多行", "Type shape text…"),
                        );
                        if te.changed() {
                            out.changed = true;
                        }
                        if te.lost_focus() {
                            out.commit_now = true;
                        }
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new(pick("字号", "Size")).size(11.5).weak());
                            let mut sz = tb.size as f64;
                            if ui_kit::spin(ui, &mut sz, 6.0, 72.0, 1.0, 62.0) {
                                tb.size = sz as f32;
                                out.changed = true;
                                out.commit_now = true;
                            }
                            if ui.selectable_label(tb.bold, egui::RichText::new("B").strong()).clicked() {
                                tb.bold = !tb.bold;
                                out.changed = true;
                                out.commit_now = true;
                            }
                            if ui.selectable_label(tb.italic, egui::RichText::new("I").italics()).clicked() {
                                tb.italic = !tb.italic;
                                out.changed = true;
                                out.commit_now = true;
                            }
                            if ui.selectable_label(tb.underline, egui::RichText::new("U").underline()).clicked() {
                                tb.underline = !tb.underline;
                                out.changed = true;
                                out.commit_now = true;
                            }
                        });
                        if ui.checkbox(&mut tb.wrap, pick("自动换行", "Wrap Text")).changed() {
                            out.changed = true;
                            out.commit_now = true;
                        }
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new(pick("水平对齐", "H-Align")).size(11.5).weak());
                            for (v, lbl) in [
                                (0u8, pick("左", "Left")),
                                (1, pick("中", "Center")),
                                (2, pick("右", "Right")),
                            ] {
                                if ui.selectable_label(tb.align == v, lbl).clicked() {
                                    tb.align = v;
                                    out.changed = true;
                                    out.commit_now = true;
                                }
                            }
                        });
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new(pick("垂直对齐", "V-Align")).size(11.5).weak());
                            for (v, lbl) in [
                                (0u8, pick("顶", "Top")),
                                (1, pick("居中", "Mid")),
                                (2, pick("底", "Bot")),
                            ] {
                                if ui.selectable_label(tb.v_align == v, lbl).clicked() {
                                    tb.v_align = v;
                                    out.changed = true;
                                    out.commit_now = true;
                                }
                            }
                        });
                        ui.separator();
                        ui.label(
                            egui::RichText::new(pick("文字颜色", "Text Color"))
                                .size(11.5)
                                .strong()
                                .color(pal.text_weak),
                        );
                        if let Some(Some(rgb)) = draw_color_palette(ui, Some(tb.color), false, "") {
                            tb.color = rgb;
                            out.changed = true;
                            out.commit_now = true;
                        }
                    }
                    _ => {}
                }
            });
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collect_text_rects(shapes: &[egui::epaint::ClippedShape]) -> Vec<(String, Rect)> {
        fn visit(shape: &egui::Shape, out: &mut Vec<(String, Rect)>) {
            match shape {
                egui::Shape::Text(ts) => {
                    let rect = ts.galley.rect.translate(ts.pos.to_vec2());
                    out.push((ts.galley.text().to_owned(), rect));
                }
                egui::Shape::Vec(v) => {
                    for s in v {
                        visit(s, out);
                    }
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        for clipped in shapes {
            visit(&clipped.shape, &mut out);
        }
        out
    }

    fn collect_circle_radii(shapes: &[egui::epaint::ClippedShape]) -> Vec<f32> {
        fn visit(shape: &egui::Shape, out: &mut Vec<f32>) {
            match shape {
                egui::Shape::Circle(c) => out.push(c.radius),
                egui::Shape::Vec(v) => {
                    for s in v {
                        visit(s, out);
                    }
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        for clipped in shapes {
            visit(&clipped.shape, &mut out);
        }
        out
    }

    #[test]
    fn shape_studio_panel_hover_tab_label_and_unified_vector_sliders() {
        let orig_theme = crate::theme::current_theme();
        let orig_accent = crate::theme::current_accent();
        let ctx = egui::Context::default();
        crate::theme::apply_app_theme_and_accent(
            &ctx,
            crate::theme::AppTheme::Light,
            crate::theme::AppAccent::Cobalt,
        );
        let pal = crate::theme::palette();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 900.0));
        let mut tb = TextBox::default();
        tb.kind = ShapeKind::RoundedRect;
        tb.fill = Some([0x44, 0x72, 0xC4]);
        tb.fill_alpha = 255;
        tb.line = Some([0x2F, 0x55, 0x97]);
        tb.line_width_pt = 2.0;
        let mut active_tab = 0u8;

        // Frame 1: 布局首帧，检查快捷样式文案与新版小圆滑块
        let out1 = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(1.0),
                ..Default::default()
            },
            |ctx| {
                let _ = draw_shape_studio_panel(ctx, &mut tb, (180.0, 100.0), &mut active_tab, 1);
                egui::CentralPanel::default().show(ctx, |_| {});
            },
        );
        let texts = collect_text_rects(&out1.shapes);
        assert!(
            texts.iter().any(|(t, _)| t == "快捷样式" || t == "Quick Styles"),
            "侧边栏应显示「快捷样式」，实际文本: {:?}",
            texts.iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>()
        );
        assert!(
            !texts.iter().any(|(t, _)| t.contains("WPS")),
            "「设置对象格式」侧边栏不得露出 WPS 字样: {:?}",
            texts.iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>()
        );

        let radii = collect_circle_radii(&out1.shapes);
        let slider_knobs: Vec<f32> = radii
            .iter()
            .copied()
            .filter(|r| {
                *r >= ui_kit::VECTOR_SLIDER_THUMB_R - 0.1
                    && *r <= ui_kit::VECTOR_SLIDER_THUMB_R + ui_kit::VECTOR_SLIDER_THUMB_HOVER_GROW + 0.1
            })
            .collect();
        // 不透明度 + 粗细共 2 个滑块，每个绘制填充圆 + 描边圆 = 4 个圆（至少 >= 4）
        assert!(
            slider_knobs.len() >= 4,
            "不透明度与粗细应渲染为统一的新版小圆矢量滑杆 (r≈5.0)，实际圆半径: {radii:?}"
        );
        assert!(
            radii.iter().all(|&r| r < 7.0),
            "不应出现旧版 egui::Slider 超大圆形滑块 (r>=7.0)，实际圆半径: {radii:?}"
        );

        let fill_tab_rect = texts
            .iter()
            .find(|(t, _)| t == "填充与线条" || t == "Fill & Line")
            .map(|(_, r)| *r)
            .expect("should find 填充与线条 tab rect");

        // Frame 2: 跳过入场动画后，将鼠标悬停在「填充与线条」页签上，验证左描边完全位于 clip_rect 内
        let out2 = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(2.0),
                events: vec![egui::Event::PointerMoved(fill_tab_rect.center())],
                ..Default::default()
            },
            |ctx| {
                let _ = draw_shape_studio_panel(ctx, &mut tb, (180.0, 100.0), &mut active_tab, 1);
                egui::CentralPanel::default().show(ctx, |_| {});
            },
        );
        let mut found_tab_hover = false;
        for clipped in &out2.shapes {
            if let egui::Shape::Rect(rs) = &clipped.shape
                && rs.stroke.color == pal.accent
                && rs.stroke.width >= 0.9
                && rs.rect.intersects(fill_tab_rect)
            {
                found_tab_hover = true;
                assert!(
                    clipped.clip_rect.min.x <= rs.rect.min.x + 1e-3,
                    "鼠标悬停在「填充与线条」上时左侧描边不得被裁切: clip.min.x={} > rect.min.x={}",
                    clipped.clip_rect.min.x,
                    rs.rect.min.x
                );
            }
        }
        assert!(
            found_tab_hover,
            "鼠标悬停在「填充与线条」上时应绘制强调色悬停边框"
        );

        crate::theme::apply_app_theme_and_accent(&ctx, orig_theme, orig_accent);
    }
}
