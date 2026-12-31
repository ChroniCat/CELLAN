//! Explicitly confirmed grid picks for dialog fields. The field owns its draft,
//! address formatting and validation. Picking never submits the parent command.

use crate::{cell_edit::GridSelection, sheet_edit_target::SheetEditTarget, ui_kit};
use eframe::egui;

#[derive(Clone)]
pub(crate) struct DialogRangePick {
    pub(crate) original: GridSelection,
    finish_after_drag: bool,
}

pub(crate) enum RangePickOutcome {
    Pending(DialogRangePick),
    Accepted {
        address: String,
        source: SheetEditTarget,
    },
    Cancelled,
    Invalidated,
}

impl DialogRangePick {
    pub(crate) fn new(original: GridSelection) -> Self {
        Self {
            original,
            finish_after_drag: false,
        }
    }

    pub(crate) fn action(
        &mut self,
        ctx: &egui::Context,
        title: &str,
        hint: &str,
        preview: Result<&str, &str>,
        grid_pressed: bool,
    ) -> ui_kit::RangePickAction {
        use ui_kit::RangePickAction;
        let action = ui_kit::range_pick_bar(ctx, title, hint, preview);
        let pending = std::mem::take(&mut self.finish_after_drag);
        if action == RangePickAction::Cancel || (!pending && action == RangePickAction::Wait) {
            return action;
        }
        // The bar runs before the grid. Wait for the final release point if
        // Enter arrives in the same frame as the end of a drag.
        if ctx.input(|i| {
            i.pointer.primary_down()
                || (i.pointer.primary_released() && (grid_pressed || i.pointer.primary_pressed()))
        }) {
            self.finish_after_drag = true;
            ctx.request_repaint();
            RangePickAction::Wait
        } else if preview.is_ok() {
            RangePickAction::Accept
        } else {
            RangePickAction::Wait
        }
    }
}
