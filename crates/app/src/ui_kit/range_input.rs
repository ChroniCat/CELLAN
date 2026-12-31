//! Shared controls for address fields. The host owns selection and sheet changes.

use crate::{i18n::pick as tr, theme, ui_kit};
use eframe::egui;

/// Return the text response separately so only the caller's initial field gets focus.
pub(crate) fn range_input(
    ui: &mut egui::Ui,
    text: &mut String,
    placeholder: &str,
    tooltip: &str,
) -> (egui::Response, bool) {
    ui.horizontal(|ui| {
        let button = egui::vec2(60.0, 34.0);
        let width = (ui.available_width() - button.x - ui.spacing().item_spacing.x).max(60.0);
        let response = ui
            .allocate_ui(egui::vec2(width, button.y), |ui| {
                ui_kit::text_input(ui, text, placeholder)
            })
            .inner;
        let pick = ui_kit::compact_button_sized(ui, tr("拾取", "Pick"), button)
            .on_hover_text(tooltip)
            .clicked();
        if pick {
            response.surrender_focus();
        }
        (response, pick)
    })
    .inner
}

#[derive(PartialEq, Eq)]
pub(crate) enum RangePickAction {
    Wait,
    Accept,
    Cancel,
}

pub(crate) fn range_pick_bar(
    ctx: &egui::Context,
    title: &str,
    hint: &str,
    preview: Result<&str, &str>,
) -> RangePickAction {
    let pal = theme::palette();
    let mut open = true;
    let mut done = false;
    let mut cancel = false;
    ui_kit::window(ctx, title, 440.0)
        .collapsible(false)
        .resizable(false)
        .block_background(false)
        .anchor(egui::Align2::RIGHT_TOP, [-16.0, 48.0])
        .open(&mut open)
        .show(ctx, |ui| {
            ui.label(egui::RichText::new(hint).size(12.0).color(pal.text_weak));
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let width = (ui.available_width() - 2.0 * ui.spacing().item_spacing.x - 156.0).max(40.0);
                let (label, color) = match preview {
                    Ok(address) => (address, pal.accent),
                    Err(reason) => (reason, pal.warn_fg),
                };
                ui.add_sized(
                    [width, 30.0],
                    egui::Label::new(egui::RichText::new(label).strong().color(color)).truncate(),
                )
                .on_hover_text(label);
                done = ui
                    .add_enabled_ui(preview.is_ok(), |ui| {
                        ui_kit::compact_primary_sized(ui, tr("完成拾取", "Done"), egui::vec2(88.0, 30.0))
                            .clicked()
                    })
                    .inner;
                cancel =
                    ui_kit::compact_button_sized(ui, tr("取消", "Cancel"), egui::vec2(68.0, 30.0)).clicked();
            });
            if !ui_kit::ime_event_in_frame(ctx)
                && !ctx.memory(|m| m.any_popup_open())
                && !ui_kit::any_text_edit_context_menu_open(ctx)
            {
                cancel |= ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
                if ui_kit::fresh_dialog_enter(ui) {
                    done |= ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter));
                }
            }
        });
    if cancel || !open {
        RangePickAction::Cancel
    } else if done && preview.is_ok() {
        RangePickAction::Accept
    } else {
        RangePickAction::Wait
    }
}
