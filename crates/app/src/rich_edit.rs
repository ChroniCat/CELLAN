use crate::{EditSpot, EditState};
use eframe::egui::{self, Color32, FontId, TextBuffer};
use sheetcore::richtext::{RichRun, apply_range, runs_text, splice_runs};
use std::cell::RefCell;
use std::ops::Range;

type Runs = RefCell<Option<Vec<RichRun>>>;

/// TextEdit reports character offsets, including for IME and repeated text. Keep
/// the style of a deleted selection for the insertion half of a replacement.
pub(super) struct RunBuffer<'a> {
    pub text: &'a mut String,
    pub runs: &'a Runs,
    replacement: Option<(usize, RichRun)>,
}

impl<'a> RunBuffer<'a> {
    pub fn new(text: &'a mut String, runs: &'a Runs) -> Self {
        Self {
            text,
            runs,
            replacement: None,
        }
    }
}

impl TextBuffer for RunBuffer<'_> {
    fn is_mutable(&self) -> bool {
        true
    }
    fn as_str(&self) -> &str {
        self.text
    }
    fn insert_text(&mut self, text: &str, at: usize) -> usize {
        if let Some(runs) = self.runs.borrow_mut().as_mut() {
            let style = self
                .replacement
                .take()
                .filter(|(i, _)| *i == at)
                .map(|(_, s)| s);
            splice_runs(runs, at..at, text, style.as_ref());
        }
        self.text.insert_text(text, at)
    }
    fn replace_with(&mut self, text: &str) {
        if let Some(runs) = self.runs.borrow_mut().as_mut() {
            align_runs(runs, text);
        }
        self.text.replace_with(text);
        self.replacement = None;
    }

    fn delete_char_range(&mut self, range: Range<usize>) {
        if let Some(runs) = self.runs.borrow_mut().as_mut() {
            self.replacement = splice_runs(runs, range.clone(), "", None).map(|r| (range.start, r));
        }
        self.text.delete_char_range(range);
    }
}

/// Also reconcile edits made outside TextEdit, e.g. column autocomplete.
fn align_runs(runs: &mut Vec<RichRun>, text: &str) {
    let old = runs_text(runs);
    if old == text {
        return;
    }
    let prefix = old
        .chars()
        .zip(text.chars())
        .take_while(|(a, b)| a == b)
        .count();
    let old_len = old.chars().count();
    let new_len = text.chars().count();
    let suffix = old
        .chars()
        .rev()
        .zip(text.chars().rev())
        .take(old_len.min(new_len) - prefix)
        .take_while(|(a, b)| a == b)
        .count();
    let inserted: String = text
        .chars()
        .skip(prefix)
        .take(new_len - prefix - suffix)
        .collect();
    splice_runs(runs, prefix..old_len - suffix, &inserted, None);
}

pub(super) fn text_job(
    runs: &Runs,
    text: &str,
    caret: Option<usize>,
    font: FontId,
    color: Color32,
) -> egui::text::LayoutJob {
    text_job_in(runs, text, caret, font, color, crate::theme::palette())
}

pub(super) fn text_job_in(
    runs: &Runs,
    text: &str,
    caret: Option<usize>,
    font: FontId,
    color: Color32,
    surface_pal: crate::theme::ThemePalette,
) -> egui::text::LayoutJob {
    if text.starts_with('=') {
        return crate::formula_edit::references::formula_layout_job_with_caret_in(
            text,
            caret,
            font,
            color,
            surface_pal,
        );
    }
    let mut draft = runs.borrow_mut();
    let Some(runs) = draft.as_mut() else {
        return crate::formula_edit::references::formula_layout_job_in(
            text,
            font,
            color,
            surface_pal,
        );
    };
    align_runs(runs, text);
    let mut job = egui::text::LayoutJob::default();
    for r in runs {
        let rgb = r
            .color
            .map(|[r, g, b]| Color32::from_rgb(r, g, b))
            .unwrap_or(color);
        let size = r.size.map_or(font.size, |pt| pt * 4.0 / 3.0)
            * if r.vert_align == 0 { 1.0 } else { 0.7 };
        let family = if r.bold {
            crate::bold_font(r.font.as_deref().unwrap_or(""), size).0
        } else {
            r.font
                .as_deref()
                .map(crate::cell_family)
                .unwrap_or_else(|| font.family.clone())
        };
        job.append(
            &r.text,
            0.0,
            egui::TextFormat {
                font_id: FontId::new(size, family),
                color: rgb,
                italics: r.italic,
                underline: if r.underline {
                    egui::Stroke::new(1.0_f32, rgb)
                } else {
                    egui::Stroke::NONE
                },
                strikethrough: if r.strikethrough {
                    egui::Stroke::new(1.0_f32, rgb)
                } else {
                    egui::Stroke::NONE
                },
                valign: match r.vert_align {
                    1 => egui::Align::TOP,
                    2 => egui::Align::BOTTOM,
                    _ => egui::Align::Center,
                },
                ..Default::default()
            },
        );
    }
    job
}

impl EditState {
    pub(super) fn resolved_runs(&self, text: &str) -> Option<Vec<RichRun>> {
        let mut runs = self.rich.borrow().clone()?;
        align_runs(&mut runs, text);
        runs.iter().any(|r| !r.is_plain()).then_some(runs)
    }

    pub(super) fn format_selection(&mut self, range: Range<usize>, f: impl Fn(&mut RichRun)) {
        if range.is_empty() || self.buf.starts_with('=') {
            return;
        }
        let mut draft = self.rich.borrow_mut();
        let runs = draft.get_or_insert_with(|| vec![RichRun::plain(&self.buf)]);
        align_runs(runs, &self.buf);
        apply_range(runs, range.start, range.end, &f);
        self.rich_format_changed = true;
        self.cached_galley.borrow_mut().take();
    }

    fn toggle_selection(&mut self, range: Range<usize>, key: egui::Key) {
        let enabled = self.rich.borrow().as_ref().is_some_and(|runs| {
            let mut start = 0;
            runs.iter().all(|run| {
                let end = start + run.text.chars().count();
                let included = start < range.end && end > range.start;
                start = end;
                !included
                    || match key {
                        egui::Key::B => run.bold,
                        egui::Key::I => run.italic,
                        egui::Key::U => run.underline,
                        _ => run.strikethrough,
                    }
            })
        });
        self.format_selection(range, |run| match key {
            egui::Key::B => run.bold = !enabled,
            egui::Key::I => run.italic = !enabled,
            egui::Key::U => run.underline = !enabled,
            _ => run.strikethrough = !enabled,
        });
    }

    pub(super) fn selection_format_ui(&mut self, ctx: &egui::Context, response: &egui::Response) {
        if self.buf.starts_with('=') {
            return;
        }
        let id = match self.spot {
            EditSpot::Grid => egui::Id::new("grid_edit"),
            EditSpot::FormulaBar => egui::Id::new("fx_edit"),
        };
        let Some(state) = egui::TextEdit::load_state(ctx, id) else {
            return;
        };
        let Some(sel) = state.cursor.char_range() else {
            return;
        };
        let (a, b) = (sel.primary.index, sel.secondary.index);
        let selection = a.min(b)..a.max(b);
        if selection.is_empty() {
            return;
        }
        if response.has_focus() && !self.ime_composing {
            for key in [egui::Key::B, egui::Key::I, egui::Key::U] {
                if ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, key)) {
                    self.toggle_selection(selection.clone(), key);
                }
            }
        }
        let pos = response.rect.left_bottom() + egui::vec2(0., 3.);
        egui::Area::new(id.with("format_selection"))
            .order(egui::Order::Foreground)
            .fixed_pos(pos)
            .show(ctx, |ui| {
                crate::ui_kit::popup_frame(ui.style()).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        for (label, key) in [
                            ("加粗", egui::Key::B),
                            ("斜体", egui::Key::I),
                            ("下划线", egui::Key::U),
                        ] {
                            if crate::ui_kit::small_action(ui, label).clicked() {
                                self.toggle_selection(selection.clone(), key);
                                response.request_focus();
                            }
                        }
                        ui.menu_button("更多", |ui| {
                            if crate::ui_kit::popup_item(ui, "删除线", true, 0.0).clicked() {
                                self.toggle_selection(selection.clone(), egui::Key::S);
                                ui.close_menu();
                            }
                            for (label, align) in [("上标", 1), ("下标", 2), ("正常基线", 0)]
                            {
                                if crate::ui_kit::popup_item(ui, label, true, 0.0).clicked() {
                                    self.format_selection(selection.clone(), |r| {
                                        r.vert_align = align
                                    });
                                    ui.close_menu();
                                }
                            }
                            ui.menu_button("字号", |ui| {
                                for pt in [8, 9, 10, 11, 12, 14, 16, 18, 20, 24, 28, 32, 36, 48, 72]
                                {
                                    if crate::ui_kit::popup_item(ui, &pt.to_string(), true, 0.0).clicked() {
                                        self.format_selection(selection.clone(), |r| {
                                            r.size = Some(pt as f32)
                                        });
                                        ui.close_menu();
                                    }
                                }
                            });
                            if crate::ui_kit::popup_item(ui, "清除所选文字格式", true, 0.0).clicked() {
                                self.format_selection(selection.clone(), |r| {
                                    *r = RichRun::plain(std::mem::take(&mut r.text))
                                });
                                ui.close_menu();
                            }
                        });
                        let mut color = self.rich_color;
                        if crate::ui_kit::color_swatch_picker(
                            ui,
                            "rich_edit_selection_color",
                            &mut color,
                            crate::i18n::pick("选中文字颜色", "Selected Text Color"),
                        ) {
                            self.rich_color = color;
                            self.format_selection(selection.clone(), |r| r.color = Some(color));
                        }
                    });
                })
            });
    }
}

impl crate::SheetApp {
    pub(super) fn record_rich_edit(
        &mut self,
        label: &str,
        deltas: Vec<sheetcore::undo::CellDelta>,
        rich: Vec<sheetcore::tx::CellRichDelta>,
    ) {
        self.commit_rich_cell_batch_tx(label, (self.sheet_idx, self.sel.0, self.sel.1), deltas, rich);
    }
}
