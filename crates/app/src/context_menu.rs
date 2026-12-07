//! Worksheet context menus for cells, headers, and sheet tabs.

use super::{
    ctx_menu_height, ctx_row_focusable, next_ctx_row, paint_fitted_label, theme, ui_icons, ui_kit,
    CtxAct, CtxKind, CtxRow, SheetApp, CTX_ROW_H, CTX_STRIP_H, CTX_W,
};
use eframe::egui::{self, Align2, Color32, FontId, Key, Pos2, Rect, Sense, Stroke, Vec2};

const SPLIT_ARROW_W: f32 = 26.0;
const SPLIT_GAP: f32 = 4.0;
const SUBMENU_GRACE_SECS: f64 = 0.15;
const SUBMENU_GRACE_MAX_SECS: f64 = 0.45;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum RowPart {
    Full,
    SplitMain,
    SplitArrow,
}

#[derive(Clone, Copy, Debug)]
struct SubmenuGrace {
    opened: u64,
    row: usize,
    part: RowPart,
    started: f64,
    last_move: f64,
}

fn moving_toward_submenu(delta: Vec2, pos: Option<Pos2>, sub_rect: Option<Rect>) -> bool {
    let (Some(pos), Some(sub)) = (pos, sub_rect) else {
        return false;
    };
    if delta.x.abs() < 0.25 {
        return false;
    }
    if sub.left() >= pos.x {
        delta.x > 0.0
    } else if sub.right() <= pos.x {
        delta.x < 0.0
    } else {
        false
    }
}

#[derive(Default)]
struct MenuResponse {
    rows: Vec<Rect>,
    pointed: Option<(usize, RowPart)>,
    clicked: Option<(usize, RowPart)>,
    paste: Option<CtxAct>,
}

fn split_zones(r: Rect) -> (Rect, Rect, f32, Rect, Rect) {
    let bg = r.shrink2(Vec2::new(4.0, 1.0));
    let arrow_bg = Rect::from_min_max(Pos2::new(bg.right() - SPLIT_ARROW_W, bg.top()), bg.max);
    let divider_x = arrow_bg.left() - SPLIT_GAP * 0.5;
    let main_bg = Rect::from_min_max(bg.min, Pos2::new(arrow_bg.left() - SPLIT_GAP, bg.bottom()));
    let main_hit = Rect::from_min_max(r.min, Pos2::new(divider_x, r.bottom()));
    let arrow_hit = Rect::from_min_max(Pos2::new(divider_x, r.top()), r.max);
    (main_bg, arrow_bg, divider_x, main_hit, arrow_hit)
}

fn bounded_panel(anchor: Pos2, size: Vec2, bounds: Rect) -> Rect {
    let size = size.min(bounds.size());
    Rect::from_min_size(anchor.clamp(bounds.min, bounds.max - size), size)
}

fn child_width(rows: &[CtxRow]) -> f32 {
    if rows.iter().any(|row| !row.shortcut.is_empty()) {
        220.0
    } else if rows.iter().any(|row| row.icon.is_some()) {
        208.0
    } else {
        184.0
    }
}

fn first_focusable(rows: &[CtxRow]) -> usize {
    next_ctx_row(rows, rows.len().saturating_sub(1), 1).unwrap_or(0)
}

fn opens_left(parent: Rect, bounds: Rect, width: f32) -> bool {
    let right = bounds.right() - parent.right();
    right < width && parent.left() - bounds.left() > right
}

fn paste_strip(ui: &mut egui::Ui, rect: Rect, enabled: bool) -> Option<CtxAct> {
    use ui_icons::Icon;
    let pal = theme::palette();
    let tools = [
        (CtxAct::Paste, Icon::Paste, crate::i18n::pick("全部粘贴", "Paste")),
        (
            CtxAct::PasteValues,
            Icon::PasteValues123,
            crate::i18n::pick("仅粘贴数值 (123)", "Paste Values (123)"),
        ),
        (CtxAct::PasteFormulas, Icon::Fx, crate::i18n::pick("仅粘贴公式", "Formulas Only")),
        (
            CtxAct::PasteTranspose,
            Icon::Transpose,
            crate::i18n::pick("转置粘贴 (行列互换)", "Transpose"),
        ),
        (CtxAct::PasteFormats, Icon::Brush, crate::i18n::pick("仅粘贴格式", "Formatting Only")),
        (CtxAct::PasteAsPicture, Icon::PastePic, crate::i18n::pick("粘贴为图片", "Paste as Picture")),
    ];
    let header_color = if enabled {
        pal.text_weak
    } else {
        pal.text_muted
    };
    ui.painter().text(
        Pos2::new(rect.left() + 10.0, rect.top() + 9.0),
        Align2::LEFT_CENTER,
        crate::i18n::pick("粘贴选项", "Paste Options"),
        FontId::proportional(11.0),
        header_color,
    );
    let strip = Rect::from_min_max(
        Pos2::new(rect.left() + 6.0, rect.top() + 18.0),
        Pos2::new(rect.right() - 6.0, rect.bottom() - 2.0),
    );
    ui.painter().rect_filled(strip, 4.0, pal.header_bg);
    let slot = strip.width() / tools.len() as f32;
    for (idx, (action, icon, label)) in tools.into_iter().enumerate() {
        let hit = Rect::from_min_size(
            strip.min + Vec2::new(idx as f32 * slot, 0.0),
            Vec2::new(slot, strip.height()),
        );
        let resp = ui.interact(
            hit,
            ui.id().with(("paste", idx)),
            if enabled {
                Sense::click()
            } else {
                Sense::hover()
            },
        );
        let hov_t = ui_kit::anim_hover(ui.ctx(), resp.id.with("paste_hov"), enabled && resp.hovered());
        let pbg = if enabled && resp.is_pointer_button_down_on() {
            pal.pressed
        } else {
            ui_kit::lerp_color(Color32::TRANSPARENT, pal.hover, hov_t)
        };
        if pbg != Color32::TRANSPARENT {
            ui.painter().rect_filled(hit.shrink(1.0), 3.0, pbg);
        }
        let glyph = Rect::from_center_size(hit.center(), Vec2::splat(16.0));
        if enabled {
            ui_icons::draw_excel(ui.painter(), glyph, icon, pal.text, true);
        } else {
            ui_icons::draw_mono(ui.painter(), glyph, icon, pal.text_muted);
        }
        ui_kit::a11y_name(&resp, label, enabled, None);
        ui_kit::focus_ring(ui, &resp, hit.shrink(1.0), 3.0);
        if resp.on_hover_text(label).clicked() && enabled {
            return Some(action);
        }
    }
    None
}

struct MenuPanel<'a> {
    id: egui::Id,
    rect: Rect,
    opened: u64,
    rows: &'a [CtxRow],
    selected: Option<usize>,
    open_child: Option<usize>,
    reveal: bool,
    child: bool,
    tab_color: Option<[u8; 3]>,
}

impl MenuPanel<'_> {
    fn show(self, ctx: &egui::Context) -> MenuResponse {
        let mut result = MenuResponse::default();
        let enter = ui_kit::anim_enter(ctx, self.id.with(self.opened));
        let draw_pos = self.rect.min + Vec2::new(0.0, (1.0 - enter) * 3.0);
        egui::Area::new(self.id)
            .order(egui::Order::Foreground)
            .movable(false)
            .constrain(false)
            .fixed_pos(draw_pos)
            .default_size(self.rect.size())
            .show(ctx, |ui| {
                let (rect, _) = ui.allocate_exact_size(self.rect.size(), Sense::hover());
                let frame = ui_kit::popup_frame(ui.style()).inner_margin(0);
                ui.painter()
                    .add(frame.paint(rect.shrink(frame.stroke.width)));
                let inner = rect.shrink2(Vec2::new(1.0, 4.0));
                let mut body = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(inner)
                        .layout(egui::Layout::top_down(egui::Align::Min)),
                );
                body.spacing_mut().item_spacing.y = 0.0;
                let mut scroll = egui::ScrollArea::vertical()
                    .max_height(inner.height())
                    .min_scrolled_height(0.0)
                    .auto_shrink([false, true]);
                let session_id = self.id.with("scroll_session");
                let fresh = ctx.data_mut(|data| {
                    let fresh = data.get_temp::<u64>(session_id) != Some(self.opened);
                    if fresh {
                        data.insert_temp(session_id, self.opened);
                    }
                    fresh
                });
                if fresh {
                    scroll = scroll.vertical_scroll_offset(0.0);
                }
                scroll.show(&mut body, |ui| self.paint_rows(ui, &mut result));
            });
        result
    }
    fn paint_rows(&self, ui: &mut egui::Ui, result: &mut MenuResponse) {
        let pal = theme::palette();
        let pointer_moved = ui.input(|i| i.pointer.delta() != Vec2::ZERO);
        let any_icon_or_color = self
            .rows
            .iter()
            .any(|row| row.icon.is_some() || matches!(row.act, Some(CtxAct::TabColor(_))));
        let inset = if self.child && !any_icon_or_color {
            12.0
        } else {
            36.0
        };
        let ppp = ui.ctx().pixels_per_point();
        let screen_bounds = ui.ctx().screen_rect().shrink(4.0);
        for (idx, row) in self.rows.iter().enumerate() {
            let height = if row.is_sep() {
                8.0
            } else if row.strip {
                CTX_STRIP_H
            } else {
                CTX_ROW_H
            };
            let (id, r) = ui.allocate_space(Vec2::new(ui.available_width(), height));
            result.rows.push(r);
            if self.reveal && self.selected == Some(idx) {
                ui.scroll_to_rect_animation(r, None, egui::style::ScrollAnimation::none());
            }
            if row.is_sep() {
                let c = r.center().y;
                ui.painter().line_segment(
                    [
                        egui::pos2(r.left() + 10.0, c),
                        egui::pos2(r.right() - 10.0, c),
                    ],
                    Stroke::new(1.0 / ppp, pal.card_border),
                );
                continue;
            }
            if row.strip {
                result.paste = paste_strip(ui, r, row.enabled);
                continue;
            }
            let fg = if row.enabled {
                pal.text
            } else {
                pal.text_muted
            };
            let secondary = if row.enabled {
                pal.text_weak
            } else {
                pal.text_muted
            };
            let glyph =
                Rect::from_center_size(r.left_center() + Vec2::new(20.0, 0.0), Vec2::splat(16.0));
            let sense = if row.enabled {
                Sense::click()
            } else {
                Sense::hover()
            };

            if row.is_split() {
                let (main_bg, arrow_bg, divider_x, main_hit, arrow_hit) = split_zones(r);
                let main_resp = ui.interact(main_hit, id.with("split_main"), sense);
                let arrow_resp = ui.interact(arrow_hit, id.with("split_arrow"), sense);
                if pointer_moved {
                    if arrow_resp.hovered() {
                        result.pointed = Some((idx, RowPart::SplitArrow));
                    } else if main_resp.hovered() {
                        result.pointed = Some((idx, RowPart::SplitMain));
                    }
                }
                if row.enabled {
                    if arrow_resp.clicked() {
                        result.clicked = Some((idx, RowPart::SplitArrow));
                    } else if main_resp.clicked() {
                        result.clicked = Some((idx, RowPart::SplitMain));
                    }
                }
                let arrow_open = self.open_child == Some(idx);
                let arrow_on = row.enabled && (arrow_resp.hovered() || arrow_open);
                let main_on = row.enabled
                    && (main_resp.hovered()
                        || (self.selected == Some(idx) && !arrow_open && !arrow_resp.hovered()));
                let row_active = main_on || arrow_on;
                let main_hov = ui_kit::anim_hover(ui.ctx(), id.with("split_main_hov"), main_on);
                let main_fill = if row.enabled && main_resp.is_pointer_button_down_on() {
                    pal.pressed
                } else {
                    ui_kit::lerp_color(Color32::TRANSPARENT, pal.hover, main_hov)
                };
                if main_fill != Color32::TRANSPARENT {
                    ui.painter().rect_filled(main_bg, 4.0, main_fill);
                }
                let arrow_hov = ui_kit::anim_hover(ui.ctx(), id.with("split_arrow_hov"), arrow_on);
                let arrow_idle = if row.enabled {
                    ui_kit::lerp_color(Color32::TRANSPARENT, pal.header_bg, 0.6)
                } else {
                    Color32::TRANSPARENT
                };
                let arrow_fill = if row.enabled && arrow_resp.is_pointer_button_down_on() {
                    pal.pressed
                } else {
                    ui_kit::lerp_color(arrow_idle, pal.hover, arrow_hov)
                };
                let arrow_stroke = if arrow_open {
                    Stroke::new(1.0_f32, pal.accent)
                } else if arrow_on || main_on {
                    Stroke::new(1.0_f32, pal.card_border)
                } else {
                    Stroke::NONE
                };
                if arrow_fill != Color32::TRANSPARENT || arrow_stroke != Stroke::NONE {
                    ui.painter().rect(
                        arrow_bg,
                        4.0,
                        arrow_fill,
                        arrow_stroke,
                        egui::StrokeKind::Inside,
                    );
                }
                let div_color = if !row.enabled {
                    pal.card_border
                } else if row_active {
                    pal.text_weak
                } else {
                    ui_kit::lerp_color(pal.card_border, pal.text_weak, 0.55)
                };
                ui.painter().line_segment(
                    [
                        Pos2::new(divider_x, r.center().y - 8.5),
                        Pos2::new(divider_x, r.center().y + 8.5),
                    ],
                    Stroke::new(1.0_f32, div_color),
                );
                if let Some(icon) = row.icon {
                    if row.enabled {
                        ui_icons::draw_excel(ui.painter(), glyph, icon, fg, true);
                    } else {
                        ui_icons::draw_mono(ui.painter(), glyph, icon, fg);
                    }
                }
                let mut label = Rect::from_min_max(
                    Pos2::new(r.left() + inset, r.top()),
                    Pos2::new(main_bg.right() - 10.0, r.bottom()),
                );
                if !row.shortcut.is_empty() {
                    let hint = ui.painter().text(
                        label.right_center(),
                        Align2::RIGHT_CENTER,
                        row.shortcut,
                        FontId::proportional(11.0),
                        secondary,
                    );
                    label.max.x = hint.left() - 8.0;
                }
                paint_fitted_label(
                    ui.painter(),
                    label,
                    row.label.as_ref(),
                    FontId::proportional(12.0),
                    fg,
                );
                let caret_col = if arrow_open {
                    pal.accent
                } else if arrow_on {
                    fg
                } else {
                    secondary
                };
                let c = arrow_bg.center();
                if opens_left(self.rect, screen_bounds, child_width(&row.children)) {
                    ui_kit::caret_left(ui, c, caret_col);
                } else {
                    ui_kit::caret_right(ui, c, caret_col);
                }
                if ui_kit::is_accesskit_active(ui.ctx()) {
                    let _ = ui.ctx().accesskit_node_builder(main_resp.id, |node| {
                        node.set_role(egui::accesskit::Role::MenuItem);
                        node.set_label(row.label.as_ref());
                        if !row.shortcut.is_empty() {
                            node.set_keyboard_shortcut(row.shortcut);
                        }
                        if !row.enabled {
                            node.set_disabled();
                        }
                    });
                    let _ = ui.ctx().accesskit_node_builder(arrow_resp.id, |node| {
                        node.set_role(egui::accesskit::Role::MenuItem);
                        let opt_lbl = if crate::i18n::is_en() {
                            format!("{} options", row.label)
                        } else {
                            format!("{} 选项", row.label)
                        };
                        node.set_label(opt_lbl);
                        node.set_has_popup(egui::accesskit::HasPopup::Menu);
                        if !row.enabled {
                            node.set_disabled();
                        }
                    });
                }
                continue;
            }

            let resp = ui.interact(r, id, sense);
            if resp.hovered() && pointer_moved {
                result.pointed = Some((idx, RowPart::Full));
            }
            if row.enabled && resp.clicked() {
                result.clicked = Some((idx, RowPart::Full));
            }
            let selected =
                self.selected == Some(idx) || (row.enabled && resp.hovered() && pointer_moved);
            let row_hov = ui_kit::anim_hover(ui.ctx(), id.with("ctx_sel"), selected);
            let row_bg = if row.enabled && resp.is_pointer_button_down_on() {
                pal.pressed
            } else {
                ui_kit::lerp_color(Color32::TRANSPARENT, pal.hover, row_hov)
            };
            if row_bg != Color32::TRANSPARENT {
                ui.painter()
                    .rect_filled(r.shrink2(Vec2::new(4.0, 1.0)), 4.0, row_bg);
            }
            if let Some(icon) = row.icon {
                if row.enabled {
                    ui_icons::draw_excel(ui.painter(), glyph, icon, fg, true);
                } else {
                    ui_icons::draw_mono(ui.painter(), glyph, icon, fg);
                }
            }
            let color_item = matches!(row.act, Some(CtxAct::TabColor(_)));
            let checked = row.checked
                || matches!(row.act, Some(CtxAct::TabColor(color)) if self.tab_color == color);
            if color_item {
                let swatch = glyph.shrink(1.0);
                let fill = row
                    .swatch
                    .map_or(pal.dialog_bg, |[r, g, b]| Color32::from_rgb(r, g, b));
                ui.painter().rect(
                    swatch,
                    2.0,
                    fill,
                    Stroke::new(1.0_f32, pal.text_muted),
                    egui::StrokeKind::Inside,
                );
                if row.swatch.is_none() {
                    let mark = swatch.shrink(2.0);
                    ui.painter().line_segment(
                        [mark.left_bottom(), mark.right_top()],
                        Stroke::new(1.3_f32, pal.text_weak),
                    );
                }
            }
            let mut label = r.shrink2(Vec2::new(12.0, 0.0));
            label.min.x = r.left() + inset;
            if !row.children.is_empty() {
                let c = r.right_center() - Vec2::new(16.0, 0.0);
                if opens_left(self.rect, screen_bounds, child_width(&row.children)) {
                    ui_kit::caret_left(ui, c, secondary);
                } else {
                    ui_kit::caret_right(ui, c, secondary);
                }
                label.max.x -= 16.0;
            } else if checked {
                let c = r.right_center() - Vec2::new(15.0, 0.0);
                ui_kit::paint_check(ui.painter(), c, 10.0, pal.accent);
                label.max.x -= 15.0;
            }
            if !row.shortcut.is_empty() {
                let hint = ui.painter().text(
                    label.right_center(),
                    Align2::RIGHT_CENTER,
                    row.shortcut,
                    FontId::proportional(11.0),
                    secondary,
                );
                label.max.x = hint.left() - 8.0;
            }
            paint_fitted_label(
                ui.painter(),
                label,
                row.label.as_ref(),
                FontId::proportional(12.0),
                fg,
            );
            if ui_kit::is_accesskit_active(ui.ctx()) {
                let _ = ui.ctx().accesskit_node_builder(resp.id, |node| {
                    node.set_role(egui::accesskit::Role::MenuItem);
                    node.set_label(row.label.as_ref());
                    if !row.shortcut.is_empty() {
                        node.set_keyboard_shortcut(row.shortcut);
                    }
                    if !row.enabled {
                        node.set_disabled();
                    }
                    if !row.children.is_empty() {
                        node.set_has_popup(egui::accesskit::HasPopup::Menu);
                    }
                    if color_item || row.checked {
                        node.set_selected(checked);
                    }
                });
            }
        }
    }
}

impl SheetApp {
    pub(super) fn ctx_menu_window(&mut self, ctx: &egui::Context) {
        self.interaction.ctx_rects.clear();
        let id = egui::Id::new("worksheet_context_menu");
        let dismiss_pass_id = id.with("dismiss_pass");
        let session_id = id.with("menu_opened");
        let engaged_id = id.with("engaged");
        let grace_id = id.with("sub_grace");
        let last_sub_id = id.with("last_sub_rect");
        let clear_temp = |ctx: &egui::Context| {
            ui_kit::clear_popup_dismiss_pass(ctx, dismiss_pass_id);
            ctx.data_mut(|d| {
                d.remove_temp::<u64>(session_id);
                d.remove_temp::<(u64, bool)>(engaged_id);
                d.insert_temp::<Option<SubmenuGrace>>(grace_id, None);
                d.insert_temp::<Option<(u64, usize, Rect)>>(last_sub_id, None);
            });
        };
        let Some(menu) = self.interaction.ctx_menu.as_ref() else {
            clear_temp(ctx);
            return;
        };
        let (kind, idx, opened, anchor) = (menu.kind, menu.idx, menu.frame, menu.pos);
        let (mut key, mut child, mut sub_key) = (menu.key, menu.sub, menu.sub_key);
        let prev_opened = ctx.data(|d| d.get_temp::<u64>(session_id));
        if prev_opened != Some(opened) {
            ui_kit::clear_popup_dismiss_pass(ctx, dismiss_pass_id);
            ctx.data_mut(|d| {
                d.insert_temp(session_id, opened);
                d.remove_temp::<(u64, bool)>(engaged_id);
                d.insert_temp::<Option<SubmenuGrace>>(grace_id, None);
                d.insert_temp::<Option<(u64, usize, Rect)>>(last_sub_id, None);
            });
        }
        let rows = match kind {
            CtxKind::Cell => self.cell_ctx_menu_rows(),
            CtxKind::Rows => self.head_ctx_menu_rows(false),
            CtxKind::Cols => self.head_ctx_menu_rows(true),
            CtxKind::Tab => self.tab_ctx_menu_rows(idx),
        };
        child = child.filter(|&i| {
            rows.get(i)
                .is_some_and(|row| row.enabled && !row.children.is_empty())
        });
        if !ctx_row_focusable(&rows, key) {
            key = next_ctx_row(&rows, rows.len().saturating_sub(1), 1).unwrap_or(0);
        }
        let bounds = ctx.screen_rect().shrink(4.0);
        let parent = bounded_panel(anchor, Vec2::new(CTX_W, ctx_menu_height(&rows)), bounds);
        let child_opens_left = |row_idx: usize| -> bool {
            rows.get(row_idx)
                .is_some_and(|r| !r.children.is_empty() && opens_left(parent, bounds, child_width(&r.children)))
        };
        let pressed = ctx.input_mut(|i| {
            [
                Key::Escape,
                Key::ArrowLeft,
                Key::ArrowRight,
                Key::ArrowUp,
                Key::ArrowDown,
                Key::Home,
                Key::End,
                Key::Enter,
            ]
            .into_iter()
            .find(|k| i.consume_key(egui::Modifiers::NONE, *k))
        });
        let mut action = None;
        let reveal_child = pressed.is_some();
        let reveal_parent = child.is_none() && pressed.is_some();
        match pressed {
            Some(Key::Escape) if child.is_none() => {
                self.interaction.ctx_menu = None;
                clear_temp(ctx);
                ctx.request_repaint();
                return;
            }
            Some(Key::Escape) => child = None,
            Some(Key::ArrowLeft) => {
                if let Some(i) = child {
                    if !child_opens_left(i) {
                        child = None;
                    }
                } else if let Some(row) = rows.get(key).filter(|r| r.enabled && !r.children.is_empty())
                    && child_opens_left(key)
                {
                    child = Some(key);
                    sub_key = first_focusable(&row.children);
                }
            }
            Some(Key::ArrowRight) => {
                if let Some(i) = child {
                    if child_opens_left(i) {
                        child = None;
                    }
                } else if let Some(row) = rows.get(key).filter(|r| r.enabled && !r.children.is_empty()) {
                    child = Some(key);
                    sub_key = first_focusable(&row.children);
                }
            }
            Some(k @ (Key::ArrowUp | Key::ArrowDown | Key::Home | Key::End)) => {
                let (items, selected) = if let Some(i) = child {
                    (&rows[i].children[..], &mut sub_key)
                } else {
                    (&rows[..], &mut key)
                };
                let (from, dir) = match k {
                    Key::Home => (items.len().saturating_sub(1), 1),
                    Key::End => (0, -1),
                    Key::ArrowUp => (*selected, -1),
                    _ => (*selected, 1),
                };
                if let Some(next) = next_ctx_row(items, from, dir) {
                    *selected = next;
                }
            }
            Some(Key::Enter) => {
                if let Some(i) = child {
                    action = rows[i]
                        .children
                        .get(sub_key)
                        .filter(|r| r.enabled)
                        .and_then(|r| r.act);
                } else if let Some(row) = rows.get(key).filter(|r| r.enabled) {
                    if row.act.is_some() {
                        action = row.act;
                    } else if !row.children.is_empty() {
                        child = Some(key);
                        sub_key = first_focusable(&row.children);
                    }
                }
            }
            _ => {}
        }
        let was_engaged = ctx
            .data(|d| d.get_temp::<(u64, bool)>(engaged_id))
            .is_some_and(|(f, e)| f == opened && e);
        let mut engaged = was_engaged;
        if pressed.is_some() || child.is_some() {
            engaged = true;
        }
        let tab_color = if kind == CtxKind::Tab {
            self.wb.sheets.get(idx).and_then(|s| s.tab_color)
        } else {
            None
        };
        let root = MenuPanel {
            id,
            rect: parent,
            opened,
            rows: &rows,
            selected: if engaged || child.is_some() {
                Some(child.unwrap_or(key))
            } else {
                None
            },
            open_child: child,
            reveal: reveal_parent,
            child: false,
            tab_color,
        }
        .show(ctx);
        self.interaction.ctx_rects.push(parent);

        let (now, pointer_pos, pointer_delta) =
            ctx.input(|i| (i.time, i.pointer.hover_pos(), i.pointer.delta()));
        let last_sub_rect = ctx
            .data(|d| d.get_temp::<Option<(u64, usize, Rect)>>(last_sub_id).flatten())
            .filter(|(f, si, _)| *f == opened && Some(*si) == child)
            .map(|(_, _, r)| r);
        let mut grace = ctx
            .data(|d| d.get_temp::<Option<SubmenuGrace>>(grace_id).flatten())
            .filter(|g| g.opened == opened);

        let apply_parent_hover = |i: usize,
                                  part: RowPart,
                                  key: &mut usize,
                                  child: &mut Option<usize>,
                                  sub_key: &mut usize| {
            *key = i;
            match part {
                RowPart::SplitMain => {
                    let keep_left_child = *child == Some(i)
                        && opens_left(parent, bounds, child_width(&rows[i].children));
                    if !keep_left_child {
                        *child = None;
                    }
                }
                RowPart::SplitArrow | RowPart::Full => {
                    let next = (rows[i].enabled && !rows[i].children.is_empty()).then_some(i);
                    if next != *child {
                        *child = next;
                        *sub_key = next.map_or(0, |n| first_focusable(&rows[n].children));
                    }
                }
            }
        };

        if pressed.is_some() {
            grace = None;
        }
        if let Some((i, part)) = root.clicked {
            engaged = true;
            grace = None;
            key = i;
            match part {
                RowPart::SplitMain => {
                    child = None;
                    action = rows[i].act;
                }
                RowPart::SplitArrow => {
                    let next = (rows[i].enabled && !rows[i].children.is_empty()).then_some(i);
                    if next != child {
                        child = next;
                        sub_key = next.map_or(0, |n| first_focusable(&rows[n].children));
                    }
                }
                RowPart::Full => {
                    let next = (rows[i].enabled && !rows[i].children.is_empty()).then_some(i);
                    if next != child {
                        child = next;
                        sub_key = next.map_or(0, |n| first_focusable(&rows[n].children));
                    }
                    action = rows[i].act;
                }
            }
        } else if let Some((i, part)) = root.pointed.filter(|_| pressed.is_none()) {
            engaged = true;
            let next_child = match part {
                RowPart::SplitMain => {
                    if child == Some(i) && opens_left(parent, bounds, child_width(&rows[i].children)) {
                        child
                    } else {
                        None
                    }
                }
                RowPart::SplitArrow | RowPart::Full => {
                    (rows[i].enabled && !rows[i].children.is_empty()).then_some(i)
                }
            };
            if child.is_some() && next_child != child && now > 0.0 {
                let toward = moving_toward_submenu(pointer_delta, pointer_pos, last_sub_rect);
                let mut g = grace.unwrap_or(SubmenuGrace {
                    opened,
                    row: i,
                    part,
                    started: now,
                    last_move: now,
                });
                g.row = i;
                g.part = part;
                if toward {
                    g.last_move = now;
                }
                if now - g.last_move >= SUBMENU_GRACE_SECS || now - g.started >= SUBMENU_GRACE_MAX_SECS {
                    apply_parent_hover(g.row, g.part, &mut key, &mut child, &mut sub_key);
                    grace = None;
                } else {
                    grace = Some(g);
                    ctx.request_repaint_after(std::time::Duration::from_millis(25));
                }
            } else {
                grace = None;
                apply_parent_hover(i, part, &mut key, &mut child, &mut sub_key);
            }
        } else if let Some(g) = grace.filter(|_| pressed.is_none() && child.is_some()) {
            let in_sub = last_sub_rect.is_some_and(|r| pointer_pos.is_some_and(|p| r.contains(p)));
            if in_sub {
                grace = None;
            } else if pointer_pos.is_some_and(|p| parent.contains(p)) {
                if now - g.last_move >= SUBMENU_GRACE_SECS || now - g.started >= SUBMENU_GRACE_MAX_SECS {
                    apply_parent_hover(g.row, g.part, &mut key, &mut child, &mut sub_key);
                    grace = None;
                } else {
                    ctx.request_repaint_after(std::time::Duration::from_millis(25));
                }
            } else {
                grace = None;
            }
        }
        if root.paste.is_some() {
            action = root.paste;
        }
        let mut rendered_sub: Option<(usize, Rect)> = None;
        if let Some(i) = child {
            let row_rect = root.rows[i];
            if row_rect.intersects(parent.shrink2(Vec2::new(0.0, 4.0))) {
                let kids = &rows[i].children;
                if !ctx_row_focusable(kids, sub_key) {
                    sub_key = first_focusable(kids);
                }
                let width = child_width(kids);
                let x = if opens_left(parent, bounds, width) {
                    parent.left() - width
                } else {
                    parent.right()
                };
                let panel = bounded_panel(
                    egui::pos2(x, row_rect.top() - 4.0),
                    Vec2::new(width, ctx_menu_height(kids)),
                    bounds,
                );
                let result = MenuPanel {
                    id: id.with(("children", i)),
                    rect: panel,
                    opened,
                    rows: kids,
                    selected: Some(sub_key),
                    open_child: None,
                    reveal: reveal_child,
                    child: true,
                    tab_color,
                }
                .show(ctx);
                self.interaction.ctx_rects.push(panel);
                rendered_sub = Some((i, panel));
                if pointer_pos.is_some_and(|p| panel.contains(p))
                    || result.pointed.is_some()
                    || result.clicked.is_some()
                {
                    grace = None;
                }
                if let Some((k, _)) = result.pointed.filter(|_| pressed.is_none()) {
                    sub_key = k;
                }
                if let Some((k, _)) = result.clicked {
                    action = kids[k].act;
                }
            } else if !reveal_parent {
                child = None;
                grace = None;
            }
        }
        if kind == CtxKind::Cell {
            self.draw_mini_toolbar(ctx, parent);
        }
        ctx.data_mut(|d| {
            d.insert_temp(engaged_id, (opened, engaged));
            d.insert_temp::<Option<SubmenuGrace>>(grace_id, grace);
            d.insert_temp::<Option<(u64, usize, Rect)>>(
                last_sub_id,
                rendered_sub.map(|(si, r)| (opened, si, r)),
            );
        });
        let outside_click = ctx.cumulative_pass_nr() != opened
            && ctx.input(|i| {
                i.pointer.any_click()
                    && i.pointer
                        .interact_pos()
                        .is_some_and(|p| !self.interaction.ctx_rects.iter().any(|r| r.contains(p)))
            });
        let dismiss_outside = pressed != Some(Key::Escape)
            && (ui_kit::should_dismiss_popup(ctx, dismiss_pass_id, &self.interaction.ctx_rects)
                || outside_click);
        if let Some(a) = action {
            self.interaction.ctx_menu = None;
            clear_temp(ctx);
            self.ctx_menu_run(a, idx, ctx);
            ctx.request_repaint();
        } else if dismiss_outside {
            self.interaction.ctx_menu = None;
            clear_temp(ctx);
            ctx.request_repaint();
        } else if let Some(menu) = &mut self.interaction.ctx_menu {
            if (menu.key, menu.sub, menu.sub_key) != (key, child, sub_key) || engaged != was_engaged {
                (menu.key, menu.sub, menu.sub_key) = (key, child, sub_key);
                ctx.request_repaint();
            }
        }
    }
}
