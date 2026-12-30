//! 「我的模板」卡片和首页快捷行，只读列表并返回用户的选择。

use eframe::egui::{self, Align2, Color32, FontId, Rect, Sense, Stroke, Vec2};

use super::Item;
use crate::home_page::{CardFace, paint_sheet_card};
use crate::i18n::{is_en, pick};
use crate::ui_icons::{self, Icon};
use crate::{paint_fitted_label, theme, ui_kit};

const MENU_W: f32 = 28.0;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Event {
    Use(String),
    Convert(String),
    Rename(String),
    Delete(String),
}

/// 按 `cols` 列排卡片。`manage` 为真时每张卡片带「⋯」和右键菜单。
pub(crate) fn cards(
    ui: &mut egui::Ui,
    items: &[Item],
    cols: usize,
    size: Vec2,
    gap: f32,
    manage: bool,
) -> Option<Event> {
    let mut event = None;
    for row in items.chunks(cols.max(1)) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing = Vec2::splat(gap);
            for item in row {
                event = event.take().or(card(ui, item, size, manage));
            }
        });
        ui.add_space(gap);
    }
    event
}

fn card(ui: &mut egui::Ui, item: &Item, size: Vec2, manage: bool) -> Option<Event> {
    // 以文件名区分控件，排序变化后焦点和菜单仍跟着原来的模板。
    ui.push_id(("my_template", &item.file), |ui| {
        let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
        ui_kit::a11y_name(&resp, &item.name, true, None);
        let hover = ui_kit::anim_toggle(ui.ctx(), resp.id.with("hover"), resp.hovered());
        let trailing = if manage { MENU_W } else { 0.0 };
        paint_sheet_card(
            ui.painter(),
            rect,
            &CardFace { title: &item.name, badge: None, preview: item.preview.as_deref(), totals: false, trailing },
            hover,
        );
        ui_kit::focus_ring(ui, &resp, rect, 10.0);
        let mut event = None;
        if manage {
            let button = Rect::from_center_size(
                egui::pos2(rect.right() - 10.0 - MENU_W * 0.5, rect.bottom() - 19.0),
                Vec2::splat(MENU_W - 4.0),
            );
            event = more_menu(ui, item, button);
            resp.context_menu(|ui| {
                ui.set_min_width(120.0);
                if let Some(picked) = menu_items(ui, item) {
                    event = Some(picked);
                    ui.close_menu();
                }
            });
        }
        let resp = resp
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(pick("用它新建一份，不会改动模板", "Creates a copy. The template stays unchanged"));
        if resp.clicked() {
            event = Some(Event::Use(item.file.clone()));
        }
        event
    })
    .inner
}

fn more_menu(ui: &mut egui::Ui, item: &Item, rect: Rect) -> Option<Event> {
    let pal = theme::palette();
    let popup = ui.id().with("more_popup");
    let resp = ui
        .interact(rect, ui.id().with("more"), Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    let label = if is_en() { format!("More: {}", item.name) } else { format!("更多操作：{}", item.name) };
    ui_kit::a11y_name(&resp, &label, true, None);
    let open = ui.memory(|m| m.is_popup_open(popup));
    let hover = ui_kit::anim_hover(ui.ctx(), resp.id.with("hover"), open || resp.hovered());
    ui.painter().rect_filled(rect, 5.0, ui_kit::lerp_color(Color32::TRANSPARENT, pal.hover, hover));
    for dx in [-5.0, 0.0, 5.0] {
        ui.painter().circle_filled(rect.center() + Vec2::new(dx, 0.0), 1.5, pal.text_weak);
    }
    ui_kit::focus_ring(ui, &resp, rect, 5.0);
    if resp.clicked() {
        ui.memory_mut(|m| m.toggle_popup(popup));
    }
    egui::popup_below_widget(ui, popup, &resp, egui::PopupCloseBehavior::CloseOnClickOutside, |ui| {
        ui.set_min_width(120.0);
        let picked = menu_items(ui, item);
        if picked.is_some() {
            ui.memory_mut(|m| m.close_popup());
        }
        picked
    })
    .flatten()
}

fn conversion_item(ui: &mut egui::Ui, item: &Item) -> bool {
    super::store::is_xls(std::path::Path::new(&item.file))
        && ui_kit::popup_item(ui, pick("转换为 XLSX", "Convert to XLSX"), true, 0.0)
            .on_hover_text(pick("生成一份新模板，保留原件", "Create a new template and keep the original"))
            .clicked()
}

fn menu_items(ui: &mut egui::Ui, item: &Item) -> Option<Event> {
    let mut event = conversion_item(ui, item).then(|| Event::Convert(item.file.clone()));
    for (label, picked) in [
        (pick("新建", "Create"), Event::Use(item.file.clone())),
        (pick("重命名…", "Rename…"), Event::Rename(item.file.clone())),
        (pick("删除…", "Delete…"), Event::Delete(item.file.clone())),
    ] {
        if ui_kit::popup_item(ui, label, true, 0.0).clicked() {
            event = Some(picked);
        }
    }
    event
}

pub(crate) const HOME_ROW_H: f32 = 38.0;
const HOME_MAX: usize = 3;

pub(crate) enum HomeEvent {
    Use(String),
    Convert(String),
    All,
}

/// 首页的快捷行：最近用过的几个模板和「全部」入口。
pub(crate) fn home_row(ui: &mut egui::Ui, rect: Rect, items: &[Item]) -> Option<HomeEvent> {
    let pal = theme::palette();
    let (gap, all_w) = (8.0, 64.0);
    let caption_w = if rect.width() >= 560.0 {
        let text = pick("我的模板", "My Templates");
        let drawn = ui.painter().text(
            rect.left_center(),
            Align2::LEFT_CENTER,
            text,
            FontId::proportional(12.0),
            pal.text_weak,
        );
        drawn.width() + 16.0
    } else {
        0.0
    };
    let room = rect.width() - caption_w - all_w;
    let count = ((room / 128.0) as usize).clamp(1, HOME_MAX).min(items.len());
    let width = (room / count.max(1) as f32 - gap).min(220.0);
    let mut event = None;
    let mut x = rect.left() + caption_w;
    for item in &items[..count] {
        let chip = Rect::from_min_size(egui::pos2(x, rect.top() + 2.0), Vec2::new(width, rect.height() - 4.0));
        x = chip.right() + gap;
        let resp = ui
            .interact(chip, egui::Id::new(("home_my_template", &item.file)), Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand);
        ui_kit::a11y_name(&resp, &item.name, true, None);
        let hover = ui_kit::anim_hover(ui.ctx(), resp.id.with("hover"), resp.hovered());
        let border = Stroke::new(1.0_f32, ui_kit::lerp_color(pal.card_border, pal.accent, hover));
        let fill = ui_kit::lerp_color(pal.card_bg, pal.hover, hover);
        ui.painter().rect(chip, 7.0, fill, border, egui::StrokeKind::Inside);
        let icon = Rect::from_center_size(chip.left_center() + Vec2::new(19.0, 0.0), Vec2::splat(16.0));
        ui_icons::draw_mono(ui.painter(), icon, Icon::Sheet, pal.accent);
        let label = Rect::from_min_max(egui::pos2(chip.left() + 34.0, chip.top()), chip.max - Vec2::new(8.0, 0.0));
        paint_fitted_label(ui.painter(), label, &item.name, FontId::proportional(13.0), pal.text);
        ui_kit::focus_ring(ui, &resp, chip, 7.0);
        let tip = if is_en() { format!("New from \"{}\"", item.name) } else { format!("用「{}」新建一份", item.name) };
        if super::store::is_xls(std::path::Path::new(&item.file)) {
            resp.context_menu(|ui| {
                if conversion_item(ui, item) {
                    event = Some(HomeEvent::Convert(item.file.clone()));
                    ui.close_menu();
                }
            });
        }
        if resp.on_hover_text(tip).clicked() {
            event = Some(HomeEvent::Use(item.file.clone()));
        }
    }
    let all = Rect::from_min_size(egui::pos2(x, rect.top() + 2.0), Vec2::new(all_w - gap, rect.height() - 4.0));
    let resp = ui
        .interact(all, egui::Id::new("home_my_templates_all"), Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    ui_kit::a11y_name(&resp, pick("全部模板", "All templates"), true, None);
    let ink = if resp.hovered() { pal.accent_hover } else { pal.accent };
    ui.painter().text(all.center(), Align2::CENTER_CENTER, pick("全部", "All"), FontId::proportional(12.0), ink);
    ui_kit::focus_ring(ui, &resp, all, 7.0);
    if resp.clicked() {
        event = Some(HomeEvent::All);
    }
    event
}
