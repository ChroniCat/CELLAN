//! Keyboard navigation and the anchored list for literal cell input predictions.
use crate::{EditState, ui_kit};
use eframe::egui::{self, Key, Pos2, Rect, Vec2};

const ROW_HEIGHT: f32 = 26.0; // ui_kit::combo_option_row
const FRAME_INSET: f32 = 7.0; // popup_frame margin plus stroke
const ANCHOR_GAP: f32 = 3.0;

pub(crate) fn can_suggest(ed: &EditState, enabled: bool) -> bool {
    enabled
        && !ed.ime_composing
        && ed.dv_error.is_none()
        && ed.text_selection.is_none()
        && !ed.buf.is_empty()
        && ed.buf.len() <= super::candidates::MAX_QUERY_BYTES
        && !ed.buf.starts_with('=')
        && !ed.buf.contains(['\r', '\n'])
        && ed.caret == ed.buf.chars().count()
}

pub(crate) fn navigate(ctx: &egui::Context, ed: &mut EditState) -> bool {
    let count = ed.prediction.items.len();
    // Preserve arrow-to-commit for the existing unique prefix ghost.
    if count == 0 || live_rect(ctx).is_none() || (count == 1 && ed.autocomplete_suffix.is_some()) {
        return false;
    }
    ctx.input_mut(|input| {
        if !input.modifiers.is_none() {
            return false;
        }
        let selected = &mut ed.prediction.selected;
        if input.consume_key(egui::Modifiers::NONE, Key::ArrowDown) {
            *selected = Some(selected.map_or(0, |index| (index + 1) % count));
            true
        } else if input.consume_key(egui::Modifiers::NONE, Key::ArrowUp) {
            *selected = Some(selected.map_or(count - 1, |index| (index + count - 1) % count));
            true
        } else {
            false
        }
    })
}

pub(crate) fn current_choice(ed: &EditState) -> Option<&String> {
    ed.prediction
        .selected
        .and_then(|index| ed.prediction.items.get(index))
        .or_else(|| {
            ed.autocomplete_suffix
                .as_ref()
                .and(ed.prediction.items.first())
        })
}

pub(crate) fn accept_on_commit(
    ed: &mut EditState,
    allow_selection: bool,
    painted: Option<&String>,
) {
    let index = ed
        .prediction
        .selected
        .filter(|_| allow_selection)
        .or_else(|| ed.autocomplete_suffix.as_ref().map(|_| 0));
    if let Some(index) = index
        && ed
            .prediction
            .items
            .get(index)
            .is_some_and(|choice| Some(choice) == painted)
    {
        ed.accept_prediction(index);
    }
}

fn rect_id() -> egui::Id {
    egui::Id::new("cell_prediction_popup_rect")
}

pub(crate) fn clear_rect(ctx: &egui::Context) {
    ctx.data_mut(|data| data.remove::<(u64, Rect)>(rect_id()));
}

pub(crate) fn live_rect(ctx: &egui::Context) -> Option<Rect> {
    let pass = ctx.cumulative_pass_nr();
    ctx.data(|data| data.get_temp::<(u64, Rect)>(rect_id()))
        .filter(|(last, _)| pass.saturating_sub(*last) <= 1)
        .map(|(_, rect)| rect)
}

pub(crate) fn pointer_over(ctx: &egui::Context, pos: Pos2) -> bool {
    live_rect(ctx).is_some_and(|rect| rect.contains(pos))
}

pub(crate) fn show(
    ctx: &egui::Context,
    anchor: Rect,
    ed: &EditState,
    navigated: bool,
) -> Option<usize> {
    let screen = ctx.screen_rect().shrink(3.0);
    if !anchor.intersects(screen) || screen.width() <= 2.0 * FRAME_INSET {
        clear_rect(ctx);
        return None;
    }
    let below = (screen.bottom() - anchor.bottom() - ANCHOR_GAP).max(0.0);
    let above = (anchor.top() - screen.top() - ANCHOR_GAP).max(0.0);
    let desired_h = ed.prediction.items.len() as f32 * ROW_HEIGHT + 2.0 * FRAME_INSET;
    let use_below = below >= desired_h || below >= above;
    let height = desired_h.min(if use_below { below } else { above });
    if height < 2.0 * FRAME_INSET + ROW_HEIGHT {
        clear_rect(ctx);
        return None;
    }

    let font = egui::FontId::proportional(crate::ui_kit::T_BODY);
    let max_text = ctx.fonts(|fonts| {
        ed.prediction
            .items
            .iter()
            .map(|label| {
                fonts
                    .layout_no_wrap(label.clone(), font.clone(), egui::Color32::WHITE)
                    .size()
                    .x
            })
            .fold(0.0_f32, f32::max)
    });
    let width = anchor
        .width()
        .max(max_text + 2.0 * FRAME_INSET + 32.0)
        .clamp(110.0, 400.0)
        .min(screen.width());
    let x = anchor.left().clamp(screen.left(), screen.right() - width);
    let y = if use_below {
        anchor.bottom() + ANCHOR_GAP
    } else {
        anchor.top() - ANCHOR_GAP - height
    };
    let list_h = height - 2.0 * FRAME_INSET;
    let list_w = width - 2.0 * FRAME_INSET;
    let mut picked = None;
    let response = egui::Area::new(egui::Id::new("cell_prediction_popup"))
        .fixed_pos(Pos2::new(x, y))
        .default_size(Vec2::new(width, height))
        .fade_in(false)
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            if ui.is_sizing_pass() {
                ctx.request_discard("size_cell_input_predictions");
            }
            ui_kit::popup_frame(ui.style()).show(ui, |ui| {
                ui.set_width(list_w);
                ui.spacing_mut().item_spacing.y = 0.0;
                egui::ScrollArea::vertical()
                    .id_salt("prediction_rows")
                    .auto_shrink([false, false])
                    .max_height(list_h)
                    .show(ui, |ui| {
                        for (index, label) in ed.prediction.items.iter().enumerate() {
                            let selected = ed.prediction.selected == Some(index);
                            // Tie the hit target to the value so source changes during a press
                            // cannot redirect a click to a different item occupying the row.
                            let resp = ui
                                .push_id(label, |ui| {
                                    ui_kit::combo_option_row(ui, label, selected, 0.0)
                                })
                                .inner;
                            if selected && navigated {
                                resp.scroll_to_me(None);
                            }
                            if resp.clicked() {
                                picked = Some(index);
                            }
                        }
                    });
            });
        });
    let pass = ctx.cumulative_pass_nr();
    ctx.data_mut(|data| data.insert_temp(rect_id(), (pass, response.response.rect)));
    picked
}
