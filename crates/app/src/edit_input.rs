//! Route a frame which contains the end of one edit and the start of another.
//! The normal typing path stays in EditField. Only the records before the
//! first handoff are delivered early, before a click, completion or save can
//! read the draft. The tail lives for this pass and cannot migrate to a tab.

use crate::{
    EditMode, EditSpot, EditState, formula_edit::sync_text_edit_cursor,
    key_dispatch::{KeyFrameSnapshot, key_presses},
    rich_edit::RunBuffer, ui_kit,
};
use eframe::egui::{self, Event, Key, TextBuffer};

pub(crate) fn editor_id(spot: EditSpot) -> egui::Id {
    egui::Id::new(match spot {
        EditSpot::Grid => "grid_edit",
        EditSpot::FormulaBar => "fx_edit",
    })
}

pub(crate) fn arrow_press(input: &egui::InputState) -> Option<(i32, i32, bool, bool)> {
    key_presses(input).find_map(|(_, key, mods)| {
        let (dr, dc) = match key {
            Key::ArrowDown => (1, 0),
            Key::ArrowUp => (-1, 0),
            Key::ArrowRight => (0, 1),
            Key::ArrowLeft => (0, -1),
            _ => return None,
        };
        Some((dr, dc, mods.shift, KeyFrameSnapshot::has_ctrl(mods)))
    })
}

fn boundary(event: &Event, grid_enter: bool) -> Option<bool> {
    match event {
        Event::PointerButton { pressed: true, .. } => Some(false),
        Event::Key { key, pressed: true, modifiers, .. } => {
            let ctrl = KeyFrameSnapshot::has_ctrl(*modifiers);
            match key {
                Key::Enter if !modifiers.alt => Some(true),
                Key::Tab if !ctrl => Some(true),
                Key::Escape => Some(true),
                // Continue past in-editor caret movement to the real command.
                Key::ArrowUp | Key::ArrowDown | Key::ArrowLeft | Key::ArrowRight
                    if grid_enter && !ctrl && !modifiers.shift && !modifiers.alt => Some(true),
                Key::S if ctrl => Some(false),
                _ => None,
            }
        }
        _ => None,
    }
}

// A second UI pass lets the existing EditField handle backspace, selection,
// paste, undo and composition in order before suggestions or a command read
// its buffer. Never keep a pending command outside the edit that received it.
#[derive(Clone)]
pub(crate) struct PendingKeys {
    expected_pass: u64,
    viewport: egui::ViewportId,
    owner: (u64, u64, EditSpot),
    events: Vec<Event>,
}

pub(crate) fn resume_editor(
    ctx: &egui::Context,
    ed: &mut EditState,
    doc: u64,
    sheet: u64,
    events: Vec<Event>,
) {
    let owner = (doc, sheet, ed.spot);
    ed.pending_keys = Some(PendingKeys {
        owner,
        viewport: ctx.viewport_id(),
        expected_pass: ctx.cumulative_pass_nr() + 1,
        events,
    });
    ctx.request_discard("finish_editor_input");
    if !ctx.will_discard() {
        ctx.request_repaint();
    }
}

/// After typing starts a new draft, later commands belong to its editor.
pub(crate) fn next_editor_command(events: &[Event]) -> Option<usize> {
    let mut started = false;
    for (pos, e) in events.iter().enumerate() {
        match e {
            Event::Text(s) | Event::Ime(egui::ImeEvent::Commit(s)) if !s.is_empty() => started = true,
            Event::Key { pressed: true, .. } | Event::Paste(_) | Event::Cut if started => {
                return Some(pos);
            }
            _ => {}
        }
    }
    None
}

pub(crate) fn save_press(e: &Event) -> bool {
    matches!(e, Event::Key { key: Key::S, modifiers, pressed: true, .. }
        if KeyFrameSnapshot::has_ctrl(*modifiers) && !modifiers.alt)
}

pub(crate) fn edits_text(e: &Event) -> bool {
    match e {
        Event::Text(_) | Event::Paste(_) | Event::Cut => true,
        Event::Ime(egui::ImeEvent::Commit(_)) => true,
        Event::Key { pressed: true, key, modifiers, .. } => {
            matches!(key, Key::Backspace | Key::Delete)
                || (KeyFrameSnapshot::has_ctrl(*modifiers) && matches!(key, Key::A | Key::Z | Key::Y))
        }
        _ => false,
    }
}

/// A pointer-down can reach a sheet command before the grid editor draws.
/// A selection change, cut, undo or deletion needs the widget's own text
/// handling. Do not pre-insert the following text at the old caret.
pub(crate) fn correction_before_press(input: &egui::InputState) -> bool {
    input.pointer.any_pressed() && input.events.iter()
        .take_while(|e| !matches!(e, Event::PointerButton { pressed: true, .. }))
        .any(|e| {
            (edits_text(e) && !matches!(e, Event::Text(_) | Event::Paste(_)))
                || matches!(e, Event::Key {
                    key: Key::Home | Key::End | Key::ArrowLeft | Key::ArrowRight
                        | Key::ArrowUp | Key::ArrowDown,
                    pressed: true, ..
                })
        })
}

/// egui-winit reports an empty Windows preedit as Disabled. TextEdit leaves
/// the marked text selected on Disabled, so explicitly clear just that range
/// on cancellation. A following Commit replaces the range itself. Enabled
/// alone does not mark an existing user selection as IME-owned.
pub(crate) fn track_preedit(selected: &mut bool, events: &mut Vec<Event>) {
    use egui::ImeEvent;
    let mut pos = 0;
    while pos < events.len() {
        match &events[pos] {
            Event::Ime(ImeEvent::Preedit(text)) => *selected = !text.is_empty(),
            Event::WindowFocused(false) | Event::Ime(ImeEvent::Disabled) if *selected => {
                *selected = false;
                // Focus and IME end are separate messages on Windows. Retain
                // the marked range if this same batch already has its result.
                let next = events[pos + 1..].iter().find(|e| !matches!(e,
                    Event::Ime(ImeEvent::Disabled) | Event::WindowFocused(_)));
                if !matches!(next, Some(Event::Ime(ImeEvent::Commit(_)))) {
                    events.insert(pos, Event::Ime(ImeEvent::Preedit(String::new())));
                    pos += 1;
                }
            }
            Event::Ime(ImeEvent::Commit(_)) | Event::Paste(_) | Event::Text(_) => *selected = false,
            _ => {}
        }
        pos += 1;
    }
}

pub(crate) fn process_composition(ev: &Event) -> bool {
    match ev {
        Event::Ime(egui::ImeEvent::Enabled | egui::ImeEvent::Commit(_)) => true,
        Event::Ime(egui::ImeEvent::Preedit(s)) => !s.is_empty(),
        _ => false,
    }
}

#[derive(Default)]
pub(crate) struct Handoff {
    pub(crate) text: String,
    pub(crate) tail: Vec<Event>,
}

pub(crate) fn take_input(
    ctx: &egui::Context,
    ed: &mut EditState,
    multiline: bool,
    doc: u64,
    sheet: u64,
) -> Option<Handoff> {
    let id = editor_id(ed.spot);
    let pending = ed.pending_keys.take();
    let owns_input = ctx.memory(|m| m.has_focus(id)
        || (m.focused().is_none() && (m.had_focus_last_frame(id)
            || (pending.is_some() && ed.focus_requested))));
    if !owns_input
        || ui_kit::text_edit_context_menu_open(ctx, id)
        || ui_kit::companion_owns_keyboard(ctx)
    {
        return None;
    }
    // egui otherwise releases focus on pointer-down before it can replace
    // the selected IME preedit. Keep the pointer for the gesture handler.
    if ctx.input(|i| i.pointer.any_pressed()
        && (ed.ime_composing || i.events.iter().any(process_composition) || correction_before_press(i)))
    {
        ui_kit::EditField::keep_focus_on_press(ctx, id);
    }
    let owner = (doc, sheet, ed.spot);
    let pass = ctx.cumulative_pass_nr();
    let viewport = ctx.viewport_id();
    if let Some(pending) = pending
        && pending.expected_pass == pass && pending.viewport == viewport && pending.owner == owner
        && !ed.ime_composing
    {
        ctx.input_mut(|i| {
            if !i.events.iter().any(|ev| matches!(ev, Event::WindowFocused(false))) {
                i.events.splice(..0, pending.events);
            }
        });
    }
    let grid_enter = ed.spot == EditSpot::Grid && ed.mode == EditMode::Enter;
    let (pos, advance, pointer, split) = ctx.input_mut(|i| {
        // A window can already be inactive when its last batch arrives.
        // Its focused editor still owns the events in that batch.
        if i.events.len() < 2 {
            return None;
        }
        let ime = ed.ime_composing || i.events.iter().any(process_composition);
        if !ime && i.events.iter().any(|e| boundary(e, grid_enter).is_some()) {
            // Filter navigation keys paired with WM_CHAR before dividing a
            // frame. Real IME sequences belong to the original widget.
            ui_kit::guard_ime_events(&mut false, &mut i.events);
        }
        let (pos, advance) = i.events.iter().enumerate().find_map(|(pos, ev)| {
            if ime && !save_press(ev) {
                return None;
            }
            boundary(ev, grid_enter).map(|advance| (pos, advance))
        })?;
        let pointer = matches!(i.events[pos], Event::PointerButton { .. });
        let prefix = &i.events[..pos];
        let ends_preedit = ed.ime_composing && prefix.iter().any(|e| matches!(e,
            Event::Ime(egui::ImeEvent::Disabled | egui::ImeEvent::Preedit(_))));
        Some((pos, advance, pointer, ends_preedit || prefix.iter().any(edits_text)))
    })?;
    if split && pointer && ctx.input(correction_before_press) {
        return None;
    }
    if split && !pointer {
        let events = ctx.input_mut(|i| i.events.split_off(pos));
        resume_editor(ctx, ed, doc, sheet, events);
        return None;
    }
    ctx.input_mut(|i| {
        let mut batch = Handoff::default();
        if advance && i.events[pos + 1..].iter().any(|e| matches!(e,
            Event::Text(_) | Event::Paste(_) | Event::Key { pressed: true, .. }))
        {
            batch.tail = i.events.split_off(pos + 1);
        }
        // A click has already been hit-tested this pass. Give its preceding
        // text to the original buffer before the gesture consumes the draft.
        if split && pointer {
            let mut index = 0;
            i.events.retain(|e| {
                index += 1;
                if index > pos {
                    return true;
                }
                match e {
                    Event::Text(s) if !s.is_empty() && s != "\r" && s != "\n" => batch.text.push_str(s),
                    Event::Paste(s) => batch.text.push_str(&ui_kit::sanitize_text_edit_paste(s, multiline)),
                    _ => return true,
                }
                false
            });
        }
        (!batch.text.is_empty() || !batch.tail.is_empty()).then_some(batch)
    })
}

pub(crate) fn insert(
    ctx: &egui::Context,
    ed: &mut EditState,
    style: &sheetcore::style::CellStyle,
    text: &str,
) {
    let id = editor_id(ed.spot);
    let len = ed.buf.chars().count();
    let (a, b) = ed.selection_override.take()
        .or_else(|| ed.caret_override.map(|at| (at, at)))
        .or_else(|| egui::TextEdit::load_state(ctx, id)?.cursor.char_range()
            .map(|r| (r.primary.index, r.secondary.index)))
        .or(ed.text_selection)
        .unwrap_or((ed.caret, ed.caret));
    let start = a.min(b).min(len);
    let end = a.max(b).min(len);
    let mut buffer = RunBuffer::with_typing(
        &mut ed.buf, &ed.rich, style, &mut ed.typing_style, &mut ed.rich_format_changed,
    );
    if end > start {
        buffer.delete_char_range(start..end);
    }
    ed.caret = start + buffer.insert_text(text, start);
    ed.preedit_only = false;
    sync_text_edit_cursor(ctx, id, (ed.caret, ed.caret));
    ed.text_selection = None;
    ed.caret_override = None;
    ed.dv_error = None;
    ed.help_dismissed_at = None;
    ed.complete_idx = 0;
    ed.clear_prediction();
    if ed.mode == EditMode::Point {
        ed.mode = EditMode::Enter;
    }
}
