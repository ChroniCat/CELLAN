//! 模板库顶栏及内置卡片。操作始终绑定原始预设键，过滤和变更列数均不重排身份。
use super::*;
use crate::my_templates::PresetCommand;

pub(super) fn header(
    ui: &mut egui::Ui,
    pal: theme::ThemePalette,
    busy: bool,
    can_restore: bool,
    view_mode: &mut u8,
) -> Option<HomePageAction> {
    let mut picked = None;
    let mut restore = false;
    let mut title = |ui: &mut egui::Ui| {
        ui.label(
            egui::RichText::new(pick("模板库", "Templates"))
                .font(ui_kit::ui_bold_in(ui.ctx(), 20.0))
                .color(pal.text),
        );
        if can_restore {
            restore = ui
                .add_enabled_ui(!busy, |ui| {
                    ui_kit::link_button(ui, pick("恢复预设", "Restore Presets"))
                })
                .inner
                .clicked();
        }
    };
    let mut actions = |ui: &mut egui::Ui| {
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let size = Vec2::new(0.0, 28.0);
            let narrow = ui.available_width() < 208.0;
            let back = if narrow {
                pick("返回", "Back")
            } else {
                pick("返回主页", "Back to Home")
            };
            if ui_kit::compact_button_sized(ui, back, size).clicked() {
                *view_mode = 0;
            }
            let label = if busy {
                pick("正在处理…", "Working…")
            } else if narrow {
                pick("添加…", "Add…")
            } else {
                pick("添加文件…", "Add File…")
            };
            let add = ui.add_enabled_ui(!busy, |ui| {
                ui_kit::compact_flat_primary_sized(ui, label, size)
            });
            if add.inner.clicked() {
                picked = Some(HomePageAction::AddTemplateFiles);
            }
        });
    };
    let threshold = if crate::i18n::is_en() { 340.0 } else { 268.0 };
    let reserve = if can_restore { 120.0 } else { 0.0 };
    if ui.available_width() < threshold + reserve {
        ui.horizontal_wrapped(title);
        ui.horizontal(actions);
    } else {
        ui.horizontal(|ui| {
            title(ui);
            actions(ui);
        });
    }
    if restore {
        Some(HomePageAction::Preset(PresetCommand::Restore))
    } else {
        picked
    }
}

pub(super) fn builtin_card(
    ui: &mut egui::Ui,
    ti: usize,
    size: Vec2,
    preview: &templates::Preview,
    busy: bool,
) -> Option<HomePageAction> {
    let tpl = &templates::ALL[ti];
    let (_, rect) = ui.allocate_space(size);
    let id = egui::Id::new(("home_gallery_preset", tpl.preset_id));
    let resp = ui
        .interact(rect, id, Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    ui_kit::a11y_name(&resp, tpl.display_name(), true, None);
    let hover = ui_kit::anim_toggle(ui.ctx(), id.with("hover"), resp.hovered());
    let trailing = if tpl.preset_id.is_some() { 28.0 } else { 0.0 };
    paint_template_card_animated(ui.painter(), ti, rect, tpl, preview, hover, trailing);
    ui_kit::focus_ring(ui, &resp, rect, 10.0);

    if let Some(key) = tpl.preset_id {
        let mut remove = false;
        if !busy {
            let at = egui::pos2(rect.right() - 22.0, rect.bottom() - 19.0);
            let target = Rect::from_center_size(at, Vec2::splat(24.0));
            let tip = if crate::i18n::is_en() {
                format!("Remove preset: {}", tpl.display_name())
            } else {
                format!("删除预设：{}", tpl.display_name())
            };
            remove = ui_kit::close_icon_button_at(ui, target, id.with("remove"), &tip).clicked();
        }
        resp.context_menu(|ui| {
            ui.set_min_width(120.0);
            if ui_kit::popup_item(ui, pick("删除预设…", "Remove Preset…"), !busy, 0.0).clicked()
            {
                remove = true;
                ui.close_menu();
            }
        });
        if remove {
            return Some(HomePageAction::Preset(PresetCommand::Remove(key)));
        }
    }
    resp.on_hover_text(tpl.subtitle())
        .clicked()
        .then_some(HomePageAction::CreateFromTemplate(ti))
}
