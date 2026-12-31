//! Shared controls for address fields. The host owns selection and sheet changes.

use crate::sheet_edit_target::SheetEditTarget;
use crate::{i18n::pick as tr, theme, ui_kit, ui_kit::PickField};
use eframe::egui;

// Only the request and a single-frame response cross the UI boundary.
// The document owns the actual selection session, including the origin.
#[derive(Clone)]
struct Reply {
    field: PickField,
    value: Option<(String, usize)>,
}

fn event_id() -> egui::Id {
    egui::Id::new("dialog_range_input")
}

pub(crate) fn return_pick(ctx: &egui::Context, field: PickField, value: Option<(String, SheetEditTarget)>) {
    ctx.data_mut(|d| {
        let value = value.map(|(text, source)| {
            let sheet = source.sheet;
            d.insert_temp(event_id(), (field, source));
            (text, sheet)
        });
        d.insert_temp(event_id(), Reply { field, value });
    });
}

pub(crate) fn picked_sheet(ctx: &egui::Context, field: PickField) -> Option<SheetEditTarget> {
    ctx.data(|d| d.get_temp::<(PickField, SheetEditTarget)>(event_id()))
        .filter(|(f, _)| *f == field)
        .map(|(_, sheet)| sheet)
}

pub(crate) fn finish_pick_frame(ctx: &egui::Context) -> Option<PickField> {
    ctx.data_mut(|d| {
        d.remove::<Reply>(event_id());
        d.remove::<(PickField, SheetEditTarget)>(event_id());
        d.remove::<PickField>(event_id().with("pressed"));
        let request = d.get_temp::<PickField>(event_id());
        d.remove::<PickField>(event_id());
        request
    })
}

fn take_reply(ui: &egui::Ui, field: PickField) -> Option<Reply> {
    if !ui.is_enabled() {
        return None;
    }
    ui.ctx().data_mut(|d| {
        let reply = d.get_temp::<Reply>(event_id())?;
        if reply.field != field {
            return None;
        }
        d.remove::<Reply>(event_id());
        Some(reply)
    })
}

pub(crate) fn pick_requested(ctx: &egui::Context, field: PickField) -> bool {
    ctx.data(|d| d.get_temp::<PickField>(event_id().with("pressed")) == Some(field))
}

pub(crate) fn pick_returning(ctx: &egui::Context, field: PickField) -> bool {
    ctx.data(|d| {
        d.get_temp::<Reply>(event_id())
            .is_some_and(|reply| reply.field == field)
    })
}

const COMPACT_BUTTON: egui::Vec2 = egui::vec2(44.0, 24.0);

fn request_button(ui: &mut egui::Ui, field: PickField) -> bool {
    let response =
        ui_kit::compact_button_sized(ui, tr("拾取", "Pick"), COMPACT_BUTTON).on_hover_text(field.title());
    if response.is_pointer_button_down_on() || response.clicked() {
        ui.ctx()
            .data_mut(|d| d.insert_temp(event_id().with("pressed"), field));
    }
    if !response.clicked() || ui_kit::ime_event_in_frame(ui.ctx()) {
        return false;
    }
    ui.ctx().data_mut(|d| d.insert_temp(event_id(), field));
    ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter));
    response.surrender_focus();
    true
}

/// For multiline references, the caller inserts or appends the returned address.
pub(crate) fn pick_button(ui: &mut egui::Ui, field: PickField) -> Option<String> {
    request_button(ui, field);
    take_reply(ui, field)?.value.map(|(text, _)| text)
}

pub(crate) fn pick_input(
    ui: &mut egui::Ui,
    text: &mut String,
    width: f32,
    hint: &str,
    field: PickField,
) -> egui::Response {
    pick_sheet_input(ui, text, width, hint, field, None)
}

/// A range with a separate sheet selector updates the two as a single draft change.
pub(crate) fn pick_sheet_input(
    ui: &mut egui::Ui,
    text: &mut String,
    width: f32,
    hint: &str,
    field: PickField,
    sheet: Option<&mut usize>,
) -> egui::Response {
    let reply = take_reply(ui, field);
    let restore = reply.is_some();
    let mut changed = false;
    if let Some((address, index)) = reply.and_then(|r| r.value) {
        changed = *text != address;
        *text = address;
        if let Some(sheet) = sheet {
            changed |= *sheet != index;
            *sheet = index;
        }
    }
    let size = egui::vec2(width.max(80.0), COMPACT_BUTTON.y);
    ui.allocate_ui_with_layout(size, egui::Layout::left_to_right(egui::Align::Center), |ui| {
        let input_width = (size.x - COMPACT_BUTTON.x - ui.spacing().item_spacing.x).max(26.0);
        let mut response = ui
            .allocate_ui(egui::vec2(input_width, size.y), |ui| {
                ui_kit::singleline_edit_with_id(ui, ui.make_persistent_id(field), text, |te| {
                    te.desired_width(input_width).hint_text(hint)
                })
            })
            .inner;
        if request_button(ui, field) {
            response.surrender_focus();
        } else if restore {
            response.request_focus();
        }
        if changed {
            response.mark_changed();
        }
        response
    })
    .inner
}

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
                cancel = ui_kit::compact_button_sized(ui, tr("取消", "Cancel"), egui::vec2(68.0, 30.0)).clicked();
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
