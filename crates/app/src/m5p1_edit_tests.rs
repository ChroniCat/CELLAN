//! Regressions for edits whose preview, target or record has to match what the user acts on.
use crate::{SheetApp, test_env::TestEnv};
use eframe::egui::{self, Event, Modifiers, PointerButton, Pos2, Rect, Shape};
use sheetcore::{Cell, Value};

#[cfg(test)]
mod comment_list_tests;
#[cfg(test)]
mod last_editor_tests;
#[cfg(test)]
mod same_sheet_link_tests;
#[cfg(test)]
mod what_if_tests;

pub(super) fn number(value: f64) -> Cell {
    Cell { value: Value::Number(value), formula: None }
}

pub(super) fn formula(text: &str) -> Cell {
    Cell { value: Value::Empty, formula: Some(text.into()) }
}

pub(super) fn app(env: &TestEnv, ctx: &egui::Context) -> Box<SheetApp> {
    env.sc("SC_AUTO_SHARE", "0");
    let mut app = SheetApp::new_with_context(ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    app.app.autosave = false;
    app.app.prefs.autorecover = false;
    app.app.prefs.backup_enabled = false;
    app.app.prefs.local_history = false;
    app.app.prefs.name_onboarded = true;
    app
}

fn labels(shape: &Shape, out: &mut Vec<(String, Pos2)>) {
    match shape {
        Shape::Text(t) => out.push((t.galley.text().to_owned(), t.visual_bounding_rect().center())),
        Shape::Vec(inner) => inner.iter().for_each(|s| labels(s, out)),
        _ => {}
    }
}

/// Draws one window for a few frames and drives it with the pointer.
pub(super) struct Screen<'a> {
    ctx: &'a egui::Context,
    draw: fn(&mut SheetApp, &egui::Context),
}

impl<'a> Screen<'a> {
    pub(super) fn new(ctx: &'a egui::Context, draw: fn(&mut SheetApp, &egui::Context)) -> Self {
        Self { ctx, draw }
    }

    fn frame(&self, app: &mut SheetApp, events: Vec<Event>) -> Vec<(String, Pos2)> {
        let input = egui::RawInput {
            events,
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1600.0, 1000.0))),
            ..Default::default()
        };
        let out = self.ctx.run(input, |ctx| (self.draw)(app, ctx));
        let mut found = Vec::new();
        out.shapes.iter().for_each(|s| labels(&s.shape, &mut found));
        found
    }

    /// Everything the settled window shows, top to bottom.
    pub(super) fn texts(&self, app: &mut SheetApp) -> Vec<(String, Pos2)> {
        for _ in 0..3 {
            self.frame(app, vec![]);
        }
        let mut found = self.frame(app, vec![]);
        found.sort_by(|a, b| a.1.y.total_cmp(&b.1.y));
        found
    }

    pub(super) fn shows(&self, app: &mut SheetApp, needle: &str) -> bool {
        self.texts(app).iter().any(|(text, _)| text.contains(needle))
    }

    /// Clicks the `nth` control with this caption.
    pub(super) fn click(&self, app: &mut SheetApp, label: &str, nth: usize) {
        let found = self.texts(app);
        let pos = found
            .iter()
            .filter(|(text, _)| text.trim() == label)
            .nth(nth)
            .unwrap_or_else(|| panic!("没有第 {nth} 个「{label}」：{:?}", found.iter().map(|f| &f.0).collect::<Vec<_>>()))
            .1;
        self.frame(app, vec![Event::PointerMoved(pos)]);
        for pressed in [true, false] {
            let press = Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers: Modifiers::NONE };
            self.frame(app, vec![Event::PointerMoved(pos), press]);
        }
    }
}
