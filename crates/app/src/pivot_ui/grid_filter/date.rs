use eframe::egui;
use sheetcore::{
    model::DateSystem,
    pivot_field_filter::date::{CHOICES, DateFilter, DateFilterKind, format_input, parse_input},
};

#[derive(Clone, Debug)]
pub(super) struct DateDraft {
    system: DateSystem,
    pub(super) kind: Option<DateFilterKind>,
    pub(super) first: String,
    pub(super) last: String,
    initial: Option<DateFilter>,
}

impl DateDraft {
    pub(super) fn new(system: DateSystem, initial: Option<DateFilter>) -> Self {
        let display = |n: Option<f64>| n.map(|s| format_input(system, s)).unwrap_or_default();
        Self {
            system,
            kind: initial.map(|v| v.kind),
            first: display(initial.and_then(|f| f.first)),
            last: display(initial.and_then(|f| f.last)),
            initial,
        }
    }

    pub(super) fn value(&self) -> Option<DateFilter> {
        let kind = self.kind?;
        let operand = |s: &str, previous: Option<f64>| {
            previous
                .filter(|n| format_input(self.system, *n) == s)
                .or_else(|| parse_input(self.system, s))
        };
        let first = if kind.operands() > 0 {
            Some(operand(&self.first, self.initial.and_then(|f| f.first))?)
        } else {
            None
        };
        let last = if kind.operands() == 2 {
            Some(operand(&self.last, self.initial.and_then(|f| f.last))?)
        } else {
            None
        };
        if let (Some(lo), Some(hi)) = (first, last)
            && lo > hi
        {
            return None;
        }
        Some(DateFilter { kind, first, last })
    }

    pub(super) fn valid(&self) -> bool {
        self.kind.is_none() || self.value().is_some()
    }

    pub(super) fn draw(&mut self, ui: &mut egui::Ui) {
        let text = CHOICES
            .iter()
            .find(|(k, _, _)| self.kind == Some(*k))
            .map_or("无", |entry| entry.1);
        ui.horizontal(|ui| {
            ui.label("日期筛选");
            let cb_w = ui.available_width().clamp(120.0, 190.0);
            let sub_open_id = ui.make_persistent_id("pivot_date_filter_sub_open");
            let mut sub_open = ui
                .ctx()
                .data(|d| d.get_temp::<bool>(sub_open_id).unwrap_or(false));
            let mut picked: Option<Option<DateFilterKind>> = None;
            crate::ui_kit::combo_box_custom(ui, "pivot_date_filter", text, cb_w, |ui, close| {
                let row_w = (cb_w - 12.0).max(128.0);
                if crate::ui_kit::combo_option_row(ui, "无", self.kind.is_none(), row_w).clicked()
                {
                    picked = Some(None);
                    *close = true;
                }
                for &(kind, label, _) in CHOICES.iter().filter(|(k, _, _)| {
                    !matches!(k, DateFilterKind::InQuarter(_) | DateFilterKind::InMonth(_))
                }) {
                    if crate::ui_kit::combo_option_row(ui, label, self.kind == Some(kind), row_w)
                        .clicked()
                    {
                        picked = Some(Some(kind));
                        *close = true;
                    }
                }
                crate::ui_kit::disclosure_header(ui, &mut sub_open, "各月和季度");
                if sub_open {
                    for &(kind, label, _) in CHOICES.iter().filter(|(k, _, _)| {
                        matches!(k, DateFilterKind::InQuarter(_) | DateFilterKind::InMonth(_))
                    }) {
                        if crate::ui_kit::combo_option_row(
                            ui,
                            label,
                            self.kind == Some(kind),
                            row_w,
                        )
                        .clicked()
                        {
                            picked = Some(Some(kind));
                            *close = true;
                        }
                    }
                }
            });
            ui.ctx().data_mut(|d| d.insert_temp(sub_open_id, sub_open));
            if let Some(k) = picked {
                self.kind = k;
            }
        });
        let operands = self.kind.map_or(0, DateFilterKind::operands);
        if operands > 0 {
            ui.horizontal(|ui| {
                let avail = ui.available_width();
                let width = if operands == 2 {
                    ((avail - 28.0) * 0.5).clamp(72.0, 114.0)
                } else {
                    avail.clamp(120.0, 256.0)
                };
                ui.add(
                    egui::TextEdit::singleline(&mut self.first)
                        .hint_text("年-月-日")
                        .desired_width(width),
                )
                .on_hover_text("可输入日期或日期和时间，如 2026-12-02 13:30");
                if operands == 2 {
                    ui.label("至");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.last)
                            .hint_text("年-月-日")
                            .desired_width(width),
                    );
                }
            });
        }
    }
}
