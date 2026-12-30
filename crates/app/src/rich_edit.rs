use crate::{EditSpot, EditState, FmtMixed, FmtState, FmtTouched};
use eframe::egui::{self, Color32, FontId, TextBuffer};
use sheetcore::richtext::{
    RichRun, apply_range, base_run_from_style, effective_style_size,
    ensure_explicit_against_style, resolved_run, runs_match_cell_style, runs_text, splice_runs,
    style_has_inheritable_flags,
};
use sheetcore::style::CellStyle;
use std::cell::RefCell;
use std::ops::Range;

type Runs = RefCell<Option<Vec<RichRun>>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InlineFlag {
    Bold,
    Italic,
    Underline,
    StrikeThrough,
}

#[derive(Clone)]
pub(crate) struct RichSelectionSummary {
    pub style: CellStyle,
    pub mixed: FmtMixed,
    pub all_bold: bool,
    pub all_italic: bool,
    pub all_underline: bool,
    pub all_strikethrough: bool,
}

/// TextEdit reports character offsets, including for IME and repeated text. Keep
/// the style of a deleted selection for the insertion half of a replacement, and
/// apply any pending typing style set at a collapsed caret without unifying prior text.
pub(super) struct RunBuffer<'a> {
    pub text: &'a mut String,
    pub runs: &'a Runs,
    base_style: Option<&'a CellStyle>,
    typing_style: Option<&'a mut Option<RichRun>>,
    rich_format_changed: Option<&'a mut bool>,
    replacement: Option<(usize, RichRun)>,
}

impl<'a> RunBuffer<'a> {
    pub fn new(text: &'a mut String, runs: &'a Runs) -> Self {
        Self {
            text,
            runs,
            base_style: None,
            typing_style: None,
            rich_format_changed: None,
            replacement: None,
        }
    }

    pub fn with_typing(
        text: &'a mut String,
        runs: &'a Runs,
        base_style: &'a CellStyle,
        typing_style: &'a mut Option<RichRun>,
        rich_format_changed: &'a mut bool,
    ) -> Self {
        Self {
            text,
            runs,
            base_style: Some(base_style),
            typing_style: Some(typing_style),
            rich_format_changed: Some(rich_format_changed),
            replacement: None,
        }
    }
}

fn materialize_plain_runs(runs: &mut [RichRun], cell_st: &CellStyle) {
    let default_st = CellStyle::default_dark();
    let non_default = style_has_inheritable_flags(cell_st)
        || cell_st.color != default_st.color
        || !cell_st.font.is_empty()
        || (effective_style_size(cell_st) - default_st.size).abs() > 0.01;
    if !non_default {
        return;
    }
    for r in runs.iter_mut() {
        if r.is_plain() {
            let txt = std::mem::take(&mut r.text);
            *r = base_run_from_style(txt, cell_st);
        }
    }
}

fn ensure_runs_initialized<'a>(
    draft: &'a mut Option<Vec<RichRun>>,
    text: &str,
    cell_st: &CellStyle,
) -> &'a mut Vec<RichRun> {
    let runs = draft.get_or_insert_with(|| {
        if text.is_empty() {
            Vec::new()
        } else {
            vec![base_run_from_style(text, cell_st)]
        }
    });
    align_runs(runs, text);
    materialize_plain_runs(runs, cell_st);
    runs
}

impl TextBuffer for RunBuffer<'_> {
    fn is_mutable(&self) -> bool {
        true
    }
    fn as_str(&self) -> &str {
        self.text
    }
    fn insert_text(&mut self, text: &str, at: usize) -> usize {
        if !text.is_empty() {
            let pending = self
                .typing_style
                .as_deref()
                .and_then(|opt| opt.clone());
            if let Some(mut style) = pending {
                let default_st = CellStyle::default();
                let cell_st = self.base_style.unwrap_or(&default_st);
                ensure_explicit_against_style(&mut style, cell_st);
                let mut draft = self.runs.borrow_mut();
                let runs = ensure_runs_initialized(&mut draft, self.text, cell_st);
                splice_runs(runs, at..at, text, Some(&style));
                if let Some(changed) = self.rich_format_changed.as_deref_mut() {
                    *changed = true;
                }
                self.replacement = None;
            } else if let Some(runs) = self.runs.borrow_mut().as_mut() {
                let style = self
                    .replacement
                    .take()
                    .filter(|(i, _)| *i == at)
                    .map(|(_, s)| s);
                splice_runs(runs, at..at, text, style.as_ref());
            }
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
    let default_st = CellStyle::default();
    text_job_with_style(
        runs,
        text,
        caret,
        font,
        &default_st,
        1.0,
        color,
        None,
        crate::theme::palette(),
    )
}

#[allow(dead_code)]
pub(super) fn text_job_in(
    runs: &Runs,
    text: &str,
    caret: Option<usize>,
    font: FontId,
    color: Color32,
    surface_pal: crate::theme::ThemePalette,
) -> egui::text::LayoutJob {
    let default_st = CellStyle::default();
    text_job_with_style(
        runs,
        text,
        caret,
        font,
        &default_st,
        1.0,
        color,
        None,
        surface_pal,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn text_job_with_style(
    runs: &Runs,
    text: &str,
    caret: Option<usize>,
    font: FontId,
    base_style: &CellStyle,
    font_scale: f32,
    color: Color32,
    bg_fill: Option<Color32>,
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
        let mut job = egui::text::LayoutJob::default();
        let eff_sz = if base_style.vert_align != 0 {
            (font.size * 0.70).max(5.0)
        } else {
            font.size
        };
        let underline = if base_style.underline && !base_style.accounting_underline {
            egui::Stroke::new(1.0_f32, color)
        } else {
            egui::Stroke::NONE
        };
        let strikethrough = if base_style.strikethrough {
            egui::Stroke::new(1.0_f32, color)
        } else {
            egui::Stroke::NONE
        };
        job.append(
            text,
            0.0,
            egui::TextFormat {
                font_id: FontId::new(eff_sz, font.family),
                color,
                italics: base_style.italic,
                underline,
                strikethrough,
                valign: match base_style.vert_align {
                    1 => egui::Align::TOP,
                    2 => egui::Align::BOTTOM,
                    _ => egui::Align::Center,
                },
                ..Default::default()
            },
        );
        return job;
    };
    align_runs(runs, text);
    let mut job = egui::text::LayoutJob::default();
    let scale = font_scale.max(0.25);
    for r in runs {
        let plain = r.is_plain();
        let rb = if plain { base_style.bold } else { r.bold };
        let ri = if plain { base_style.italic } else { r.italic };
        let ru = if plain {
            base_style.underline && !base_style.accounting_underline
        } else {
            r.underline
        };
        let rs = if plain {
            base_style.strikethrough
        } else {
            r.strikethrough
        };
        let rva = if plain {
            base_style.vert_align
        } else {
            r.vert_align
        };
        let rgb = r
            .color
            .map(|c| {
                crate::grid::resolve_cell_text_color(
                    c,
                    false,
                    c != [0, 0, 0],
                    false,
                    bg_fill,
                    surface_pal,
                )
            })
            .unwrap_or(color);
        let base_sz = r
            .size
            .map_or(font.size, |pt| (pt * 4.0 / 3.0 * scale).max(5.0));
        let size = if rva != 0 {
            (base_sz * 0.70).max(5.0)
        } else {
            base_sz
        };
        let run_font_name = r
            .font
            .as_deref()
            .filter(|f| !f.is_empty())
            .unwrap_or(base_style.font.as_str());
        let (family, eff_size) = if rb {
            let (fam, fsz, _) = crate::bold_font(run_font_name, size);
            (fam, fsz)
        } else if !run_font_name.is_empty() {
            (crate::cell_family(run_font_name), size)
        } else {
            (font.family.clone(), size)
        };
        job.append(
            &r.text,
            0.0,
            egui::TextFormat {
                font_id: FontId::new(eff_size, family),
                color: rgb,
                italics: ri,
                underline: if ru {
                    egui::Stroke::new(1.0_f32, rgb)
                } else {
                    egui::Stroke::NONE
                },
                strikethrough: if rs {
                    egui::Stroke::new(1.0_f32, rgb)
                } else {
                    egui::Stroke::NONE
                },
                valign: match rva {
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

fn summary_from_resolved_runs(
    cell_st: &CellStyle,
    resolved: &[RichRun],
) -> RichSelectionSummary {
    let Some(first) = resolved.first() else {
        let base = resolved_run(&RichRun::plain(""), cell_st);
        let mut st = cell_st.clone();
        st.bold = base.bold;
        st.italic = base.italic;
        st.underline = base.underline;
        st.strikethrough = base.strikethrough;
        st.vert_align = base.vert_align;
        st.color = base.color.unwrap_or(cell_st.color);
        st.size = base.size.unwrap_or_else(|| effective_style_size(cell_st));
        st.font = base.font.unwrap_or_else(|| cell_st.font.clone());
        return RichSelectionSummary {
            all_bold: st.bold,
            all_italic: st.italic,
            all_underline: st.underline,
            all_strikethrough: st.strikethrough,
            style: st,
            mixed: FmtMixed::default(),
        };
    };

    let mut mixed = FmtMixed::default();
    let mut all_bold = true;
    let mut all_italic = true;
    let mut all_underline = true;
    let mut all_strikethrough = true;

    let eff_cell_size = effective_style_size(cell_st);
    let first_font = first.font.as_deref().unwrap_or("");
    let first_size = first.size.unwrap_or(eff_cell_size);
    let first_color = first.color.unwrap_or(cell_st.color);

    for r in resolved {
        all_bold &= r.bold;
        all_italic &= r.italic;
        all_underline &= r.underline;
        all_strikethrough &= r.strikethrough;
        mixed.bold |= r.bold != first.bold;
        mixed.italic |= r.italic != first.italic;
        mixed.underline |= r.underline != first.underline;
        mixed.strikethrough |= r.strikethrough != first.strikethrough;
        mixed.vert_align |= r.vert_align != first.vert_align;
        mixed.color |= r.color.unwrap_or(cell_st.color) != first_color;
        mixed.size |= (r.size.unwrap_or(eff_cell_size) - first_size).abs() > 0.01;
        mixed.font |= r.font.as_deref().unwrap_or("") != first_font;
    }

    let mut st = cell_st.clone();
    st.font = first_font.to_string();
    st.size = first_size;
    st.color = first_color;
    st.bold = all_bold;
    st.italic = all_italic;
    st.underline = all_underline;
    st.double_underline = false;
    st.accounting_underline = false;
    st.strikethrough = all_strikethrough;
    st.vert_align = first.vert_align;

    RichSelectionSummary {
        style: st,
        mixed,
        all_bold,
        all_italic,
        all_underline,
        all_strikethrough,
    }
}

fn normalized_font_for_run(font: &str, cell_st: &CellStyle) -> Option<String> {
    if font.is_empty() {
        if cell_st.font.is_empty() {
            None
        } else {
            // Cell uses a custom font (e.g. 宋体); explicitly set Source Han Sans so the run
            // overrides the cell font rather than falling back to it.
            Some("思源黑体".to_string())
        }
    } else {
        Some(font.to_string())
    }
}

impl EditState {
    pub(super) fn invalidate_rich_caches(&self) {
        self.cached_galley.borrow_mut().take();
        self.cached_fx_preview_galley.borrow_mut().take();
        self.cached_max_line_w.borrow_mut().take();
    }

    pub(super) fn resolved_runs(&self, text: &str, cell_st: &CellStyle) -> Option<Vec<RichRun>> {
        let mut runs = self.rich.borrow().clone()?;
        align_runs(&mut runs, text);
        if runs.is_empty() || runs_match_cell_style(&runs, cell_st) {
            None
        } else {
            Some(runs)
        }
    }

    pub(super) fn active_char_selection(&self) -> Option<Range<usize>> {
        let len = self.buf.chars().count();
        self.text_selection
            .map(|(a, b)| (a.min(len), b.min(len)))
            .filter(|(a, b)| a < b)
            .map(|(a, b)| a..b)
    }

    pub(super) fn inspect_selection_style(&self, cell_st: &CellStyle) -> RichSelectionSummary {
        let len = self.buf.chars().count();
        if let Some(range) = self.active_char_selection() {
            return self.inspect_range_style(cell_st, range);
        }
        if let Some(ts) = &self.typing_style {
            return summary_from_resolved_runs(cell_st, &[resolved_run(ts, cell_st)]);
        }
        if len > 0 {
            let probe = self.caret.min(len);
            let idx = if probe > 0 { probe - 1 } else { 0 };
            return self.inspect_range_style(cell_st, idx..idx + 1);
        }
        summary_from_resolved_runs(cell_st, &[])
    }

    pub(super) fn inspect_range_style(
        &self,
        cell_st: &CellStyle,
        range: Range<usize>,
    ) -> RichSelectionSummary {
        if range.is_empty() {
            return summary_from_resolved_runs(cell_st, &[]);
        }
        let mut draft = self.rich.borrow_mut();
        let resolved: Vec<RichRun> = if let Some(runs) = draft.as_mut() {
            align_runs(runs, &self.buf);
            let mut pos = 0usize;
            let mut out = Vec::new();
            for r in runs.iter() {
                let end = pos + r.text.chars().count();
                if pos < range.end && end > range.start {
                    out.push(resolved_run(r, cell_st));
                }
                pos = end;
            }
            out
        } else {
            vec![resolved_run(&RichRun::plain(""), cell_st)]
        };
        summary_from_resolved_runs(cell_st, &resolved)
    }

    #[allow(dead_code)]
    pub(super) fn format_selection(&mut self, range: Range<usize>, f: impl Fn(&mut RichRun)) {
        self.format_selection_with_style(&CellStyle::default(), range, f);
    }

    pub(super) fn format_selection_with_style(
        &mut self,
        cell_st: &CellStyle,
        range: Range<usize>,
        f: impl Fn(&mut RichRun),
    ) {
        if range.is_empty() || self.buf.starts_with('=') {
            return;
        }
        {
            let mut draft = self.rich.borrow_mut();
            let runs = ensure_runs_initialized(&mut draft, &self.buf, cell_st);
            apply_range(runs, range.start, range.end, &|r| {
                f(r);
                ensure_explicit_against_style(r, cell_st);
            });
        }
        self.rich_format_changed = true;
        self.invalidate_rich_caches();
    }

    pub(super) fn apply_inline_format(
        &mut self,
        cell_st: &CellStyle,
        f: impl Fn(&mut RichRun),
    ) -> bool {
        if self.buf.starts_with('=') {
            return false;
        }
        let len = self.buf.chars().count();
        if let Some(range) = self.active_char_selection() {
            self.typing_style = None;
            self.format_selection_with_style(cell_st, range.clone(), f);
            self.selection_override = Some((range.start, range.end));
            self.focus_requested = true;
            true
        } else {
            let mut style = self.typing_style.clone().unwrap_or_else(|| {
                let summary = self.inspect_selection_style(cell_st);
                let mut r = base_run_from_style("", &summary.style);
                r.text.clear();
                r
            });
            f(&mut style);
            ensure_explicit_against_style(&mut style, cell_st);
            self.typing_style = Some(style);
            self.caret_override = Some(self.caret.min(len));
            self.focus_requested = true;
            true
        }
    }

    pub(super) fn toggle_inline_flag(&mut self, cell_st: &CellStyle, flag: InlineFlag) -> bool {
        if self.buf.starts_with('=') {
            return false;
        }
        let summary = self.inspect_selection_style(cell_st);
        let enabled = match flag {
            InlineFlag::Bold => summary.all_bold,
            InlineFlag::Italic => summary.all_italic,
            InlineFlag::Underline => summary.all_underline,
            InlineFlag::StrikeThrough => summary.all_strikethrough,
        };
        self.apply_inline_format(cell_st, |run| match flag {
            InlineFlag::Bold => run.bold = !enabled,
            InlineFlag::Italic => run.italic = !enabled,
            InlineFlag::Underline => run.underline = !enabled,
            InlineFlag::StrikeThrough => run.strikethrough = !enabled,
        })
    }

    pub(super) fn selection_format_ui(
        &mut self,
        ctx: &egui::Context,
        response: &egui::Response,
        cell_st: &CellStyle,
    ) {
        self.selection_format_rect = None;
        if self.buf.starts_with('=') || self.ime_composing {
            return;
        }
        let id = match self.spot {
            EditSpot::Grid => egui::Id::new("grid_edit"),
            EditSpot::FormulaBar => egui::Id::new("fx_edit"),
        };
        let len = self.buf.chars().count();
        let state_selection = egui::TextEdit::load_state(ctx, id)
            .and_then(|s| s.cursor.char_range())
            .map(|sel| {
                let (a, b) = (sel.primary.index.min(len), sel.secondary.index.min(len));
                a.min(b)..a.max(b)
            });

        // Keyboard shortcuts work both on a selection AND at a collapsed caret (typing style).
        if (response.has_focus() || ctx.memory(|m| m.has_focus(id))) && !self.ime_composing {
            if let Some(sel) = state_selection.as_ref() {
                self.text_selection = (!sel.is_empty()).then_some((sel.start, sel.end));
            }
            for (key, flag) in [
                (egui::Key::B, InlineFlag::Bold),
                (egui::Key::I, InlineFlag::Italic),
                (egui::Key::U, InlineFlag::Underline),
                (egui::Key::Num5, InlineFlag::StrikeThrough),
            ] {
                if ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, key)) {
                    self.toggle_inline_flag(cell_st, flag);
                }
            }
        }

        let selection = state_selection
            .filter(|r| !r.is_empty())
            .or_else(|| self.active_char_selection());
        let Some(selection) = selection else {
            return;
        };
        self.text_selection = Some((selection.start, selection.end));
        let summary = self.inspect_range_style(cell_st, selection.clone());
        let screen = ctx.screen_rect();
        let below_y = response.rect.bottom() + 3.0;
        let pos_y = if below_y + 34.0 <= screen.bottom() {
            below_y
        } else {
            (response.rect.top() - 34.0).max(screen.top() + 4.0)
        };
        let pos_x = response
            .rect
            .left()
            .clamp(screen.left() + 4.0, (screen.right() - 280.0).max(screen.left() + 4.0));
        let pos = egui::pos2(pos_x, pos_y);
        let mut restore_focus = false;
        let area = egui::Area::new(id.with("format_selection"))
            .order(egui::Order::Foreground)
            .fixed_pos(pos)
            .show(ctx, |ui| {
                crate::ui_kit::popup_frame(ui.style()).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 3.0;
                        if crate::ui_kit::text_toggle(
                            ui,
                            "B",
                            summary.all_bold,
                            crate::i18n::pick("加粗 (Ctrl+B)", "Bold (Ctrl+B)"),
                            true,
                            false,
                            false,
                        )
                        .clicked()
                        {
                            self.toggle_inline_flag(cell_st, InlineFlag::Bold);
                            restore_focus = true;
                        }
                        if crate::ui_kit::text_toggle(
                            ui,
                            "I",
                            summary.all_italic,
                            crate::i18n::pick("斜体 (Ctrl+I)", "Italic (Ctrl+I)"),
                            false,
                            true,
                            false,
                        )
                        .clicked()
                        {
                            self.toggle_inline_flag(cell_st, InlineFlag::Italic);
                            restore_focus = true;
                        }
                        if crate::ui_kit::text_toggle(
                            ui,
                            "U",
                            summary.all_underline,
                            crate::i18n::pick("下划线 (Ctrl+U)", "Underline (Ctrl+U)"),
                            false,
                            false,
                            true,
                        )
                        .clicked()
                        {
                            self.toggle_inline_flag(cell_st, InlineFlag::Underline);
                            restore_focus = true;
                        }
                        let font_btn_label = if summary.mixed.font {
                            crate::i18n::pick("字体", "Font")
                        } else if summary.style.font.is_empty() {
                            crate::i18n::pick("默认", "Default")
                        } else {
                            summary.style.font.as_str()
                        };
                        ui.menu_button(font_btn_label, |ui| {
                            crate::ui_kit::style_list_scrollbar(ui);
                            egui::ScrollArea::vertical()
                                .id_salt(id.with("rich_font_menu"))
                                .max_height(240.0)
                                .auto_shrink([false, false])
                                .show(ui, |ui| {
                                    for name in sheetcore::style::FONT_CHOICES {
                                        let label = if name.is_empty() {
                                            crate::i18n::pick(
                                                "默认（思源黑体）",
                                                "Default (Source Han Sans)",
                                            )
                                        } else {
                                            *name
                                        };
                                        if crate::ui_kit::popup_item(ui, label, true, 150.0)
                                            .clicked()
                                        {
                                            let target = normalized_font_for_run(name, cell_st);
                                            self.format_selection_with_style(
                                                cell_st,
                                                selection.clone(),
                                                |r| r.font = target.clone(),
                                            );
                                            restore_focus = true;
                                            ui.close_menu();
                                        }
                                    }
                                });
                        });
                        let size_btn_label = if summary.mixed.size {
                            crate::i18n::pick("字号", "Size").to_string()
                        } else {
                            format!("{:.0}", summary.style.size)
                        };
                        ui.menu_button(size_btn_label, |ui| {
                            crate::ui_kit::style_list_scrollbar(ui);
                            egui::ScrollArea::vertical()
                                .id_salt(id.with("rich_size_menu"))
                                .max_height(240.0)
                                .auto_shrink([false, false])
                                .show(ui, |ui| {
                                    for pt in [
                                        8, 9, 10, 11, 12, 14, 16, 18, 20, 24, 28, 32, 36, 48, 72,
                                    ] {
                                        if crate::ui_kit::popup_item(
                                            ui,
                                            &pt.to_string(),
                                            true,
                                            56.0,
                                        )
                                        .clicked()
                                        {
                                            self.format_selection_with_style(
                                                cell_st,
                                                selection.clone(),
                                                |r| r.size = Some(pt as f32),
                                            );
                                            restore_focus = true;
                                            ui.close_menu();
                                        }
                                    }
                                });
                        });
                        let mut color = if summary.mixed.color {
                            self.rich_color
                        } else {
                            summary.style.color
                        };
                        if crate::ui_kit::color_swatch_picker(
                            ui,
                            "rich_edit_selection_color",
                            &mut color,
                            crate::i18n::pick("选中文字颜色", "Selected Text Color"),
                        ) {
                            self.rich_color = color;
                            self.format_selection_with_style(cell_st, selection.clone(), |r| {
                                r.color = Some(color)
                            });
                            restore_focus = true;
                        }
                        ui.menu_button(crate::i18n::pick("更多", "More"), |ui| {
                            if crate::ui_kit::popup_item(
                                ui,
                                crate::i18n::pick("删除线 (Ctrl+5)", "Strikethrough (Ctrl+5)"),
                                true,
                                0.0,
                            )
                            .clicked()
                            {
                                self.toggle_inline_flag(cell_st, InlineFlag::StrikeThrough);
                                restore_focus = true;
                                ui.close_menu();
                            }
                            for (label, align) in [
                                (crate::i18n::pick("上标", "Superscript"), 1u8),
                                (crate::i18n::pick("下标", "Subscript"), 2u8),
                                (crate::i18n::pick("正常基线", "Normal baseline"), 0u8),
                            ] {
                                if crate::ui_kit::popup_item(ui, label, true, 0.0).clicked() {
                                    self.format_selection_with_style(
                                        cell_st,
                                        selection.clone(),
                                        |r| r.vert_align = align,
                                    );
                                    restore_focus = true;
                                    ui.close_menu();
                                }
                            }
                            if crate::ui_kit::popup_item(
                                ui,
                                crate::i18n::pick("清除所选文字格式", "Clear Selected Format"),
                                true,
                                0.0,
                            )
                            .clicked()
                            {
                                self.format_selection_with_style(
                                    cell_st,
                                    selection.clone(),
                                    |r| {
                                        let txt = std::mem::take(&mut r.text);
                                        *r = base_run_from_style(txt, cell_st);
                                    },
                                );
                                restore_focus = true;
                                ui.close_menu();
                            }
                        });
                    });
                })
            });
        self.selection_format_rect = Some(area.response.rect);
        if restore_focus {
            self.selection_override = Some((selection.start, selection.end));
            self.focus_requested = true;
            response.request_focus();
            ctx.request_repaint();
        }
    }
}

impl crate::SheetApp {
    pub(super) fn record_rich_edit(
        &mut self,
        label: &str,
        deltas: Vec<sheetcore::undo::CellDelta>,
        rich: Vec<sheetcore::tx::CellRichDelta>,
    ) {
        self.commit_rich_cell_batch_tx(
            label,
            (self.sheet_idx, self.sel.0, self.sel.1),
            deltas,
            rich,
        );
    }

    pub(crate) fn is_inline_rich_editing(&self) -> bool {
        self.editing
            .as_ref()
            .is_some_and(|ed| !ed.buf.starts_with('='))
    }

    pub(crate) fn editing_cell_style(&self) -> CellStyle {
        let si = self
            .editor
            .edit_sheet
            .filter(|&s| s < self.wb.sheets.len())
            .unwrap_or(self.sheet_idx);
        let (r, c) = self.editor.edit_sel.unwrap_or(self.sel);
        let sid = self.wb.sheet(si).style_of(r, c);
        self.wb.styles.for_display(sid).clone()
    }

    /// Return the font style & mixed flags that Ribbon font controls should display.
    /// During inline non-formula editing, this reflects the selected text range (or typing style /
    /// caret run) rather than the whole cell's `CellStyle`.
    pub(crate) fn ribbon_font_style_and_mixed(&self) -> (CellStyle, FmtMixed) {
        if let Some(ed) = self.editing.as_ref().filter(|ed| !ed.buf.starts_with('=')) {
            let cell_st = self.editing_cell_style();
            let summary = ed.inspect_selection_style(&cell_st);
            return (summary.style, summary.mixed);
        }
        (self.current_style(), FmtMixed::default())
    }

    pub(crate) fn apply_inline_font_name(&mut self, font: String) -> bool {
        if !self.is_inline_rich_editing() {
            return false;
        }
        let cell_st = self.editing_cell_style();
        let target = normalized_font_for_run(&font, &cell_st);
        if let Some(ed) = self.editing.as_mut() {
            ed.apply_inline_format(&cell_st, |r| r.font = target.clone())
        } else {
            false
        }
    }

    pub(crate) fn apply_inline_font_size(&mut self, size: f32) -> bool {
        if !self.is_inline_rich_editing() {
            return false;
        }
        let clamped = size.clamp(6.0, 409.0);
        let cell_st = self.editing_cell_style();
        if let Some(ed) = self.editing.as_mut() {
            ed.apply_inline_format(&cell_st, |r| r.size = Some(clamped))
        } else {
            false
        }
    }

    pub(crate) fn apply_inline_grow_shrink_font(&mut self, delta: f32) -> bool {
        if !self.is_inline_rich_editing() {
            return false;
        }
        let cell_st = self.editing_cell_style();
        let eff_cell_size = effective_style_size(&cell_st);
        if let Some(ed) = self.editing.as_mut() {
            ed.apply_inline_format(&cell_st, |r| {
                let cur = r.size.unwrap_or(eff_cell_size);
                r.size = Some(crate::cell_edit_ops::stepped_font_size(cur, delta));
            })
        } else {
            false
        }
    }

    pub(crate) fn apply_inline_toggle_flag(&mut self, flag: InlineFlag) -> bool {
        if !self.is_inline_rich_editing() {
            return false;
        }
        let cell_st = self.editing_cell_style();
        if let Some(ed) = self.editing.as_mut() {
            ed.toggle_inline_flag(&cell_st, flag)
        } else {
            false
        }
    }

    pub(crate) fn apply_inline_font_color(&mut self, rgb: [u8; 3]) -> bool {
        if !self.is_inline_rich_editing() {
            return false;
        }
        self.clipboard.last_font_color = rgb;
        self.push_recent_color(rgb);
        let cell_st = self.editing_cell_style();
        if let Some(ed) = self.editing.as_mut() {
            ed.rich_color = rgb;
            ed.apply_inline_format(&cell_st, |r| r.color = Some(rgb))
        } else {
            false
        }
    }

    pub(crate) fn open_inline_format_font_dialog(&mut self) {
        if !self.is_inline_rich_editing() {
            return;
        }
        let (st, mixed) = self.ribbon_font_style_and_mixed();
        self.dialogs.format.fmt_tab = 2;
        self.dialogs.format.rich_edit_mode = true;
        self.dialogs.format.fmt_state = FmtState {
            font: st.font.clone(),
            bold: st.bold,
            italic: st.italic,
            underline: st.underline,
            double_underline: false,
            accounting_underline: false,
            vertical_text: false,
            strikethrough: st.strikethrough,
            vert_align: st.vert_align,
            rotation: 0,
            size: st.size,
            color: st.color,
            ..Default::default()
        };
        self.dialogs.format.fmt_orig = self.dialogs.format.fmt_state.clone();
        self.dialogs.format.fmt_mixed = mixed;
        self.dialogs.format.fmt_touched = FmtTouched::default();
        self.dialogs.format.fmt_font_search.clear();
        self.dialogs.format.fmt_merge_pending = None;
        self.dialogs.format.fmt_dlg = true;
    }

    pub(crate) fn apply_inline_format_font_dialog(&mut self) {
        let st = self.dialogs.format.fmt_state.clone();
        let orig = self.dialogs.format.fmt_orig.clone();
        let touched = self.dialogs.format.fmt_touched.clone();
        let want_font = st.font != orig.font || touched.font;
        let want_bold = st.bold != orig.bold || touched.bold;
        let want_italic = st.italic != orig.italic || touched.italic;
        let want_underline = st.underline != orig.underline
            || touched.underline
            || st.double_underline != orig.double_underline
            || touched.double_underline
            || st.accounting_underline != orig.accounting_underline
            || touched.accounting_underline;
        if want_underline && (st.double_underline || st.accounting_underline) {
            self.status = crate::i18n::pick(
                "单元格内选中的文字仅支持普通下划线",
                "Selected text supports single underline only",
            )
            .into();
            self.restore_editor_focus_after_popup();
            self.dialogs.format.rich_edit_mode = false;
            self.dialogs.format.fmt_dlg = false;
            return;
        }
        let want_strike = st.strikethrough != orig.strikethrough || touched.strikethrough;
        let want_vert_align = st.vert_align != orig.vert_align || touched.vert_align;
        let want_size = (st.size - orig.size).abs() > f32::EPSILON || touched.size;
        let want_color = st.color != orig.color || touched.color;

        if self.is_inline_rich_editing()
            && (want_font
                || want_bold
                || want_italic
                || want_underline
                || want_strike
                || want_vert_align
                || want_size
                || want_color)
        {
            let cell_st = self.editing_cell_style();
            let target_font = want_font.then(|| normalized_font_for_run(&st.font, &cell_st));
            let target_u = st.underline;
            let target_sz = st.size.clamp(6.0, 409.0);
            if want_color {
                self.clipboard.last_font_color = st.color;
                self.push_recent_color(st.color);
            }
            if let Some(ed) = self.editing.as_mut() {
                if want_color {
                    ed.rich_color = st.color;
                }
                ed.apply_inline_format(&cell_st, |r| {
                    if let Some(f) = &target_font {
                        r.font = f.clone();
                    }
                    if want_bold {
                        r.bold = st.bold;
                    }
                    if want_italic {
                        r.italic = st.italic;
                    }
                    if want_underline {
                        r.underline = target_u;
                    }
                    if want_strike {
                        r.strikethrough = st.strikethrough;
                    }
                    if want_vert_align {
                        r.vert_align = st.vert_align;
                    }
                    if want_size {
                        r.size = Some(target_sz);
                    }
                    if want_color {
                        r.color = Some(st.color);
                    }
                });
            }
        } else {
            self.restore_editor_focus_after_popup();
        }
        self.dialogs.format.rich_edit_mode = false;
        self.dialogs.format.fmt_dlg = false;
    }

    pub(crate) fn restore_editor_focus_after_popup(&mut self) {
        if let Some(ed) = self.editing.as_mut() {
            let len = ed.buf.chars().count();
            if let Some((lo, hi)) = ed.text_selection.map(|(a, b)| (a.min(len), b.min(len)))
                && lo < hi
            {
                ed.selection_override = Some((lo, hi));
            } else {
                ed.caret_override = Some(ed.caret.min(len));
            }
            ed.focus_requested = true;
        }
    }

    /// True when a Ribbon font dropdown/input or Format dialog temporarily owns keyboard input
    /// while a cell editor remains open in the background.
    pub(crate) fn inline_chrome_owns_keyboard(&self, ctx: &egui::Context) -> bool {
        self.chrome.font_menu
            || self.chrome.size_menu
            || self.chrome.color_popup.is_some()
            || self.dialogs.format.fmt_dlg
            || ctx.memory(|m| {
                m.has_focus(egui::Id::new("font_edit")) || m.has_focus(egui::Id::new("size_edit"))
            })
    }
}
