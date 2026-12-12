use crate::i18n::{is_en, pick};
use crate::ui_kit;
use eframe::egui;
use sheetcore::{
    model::DateSystem,
    pivot_field_filter::date::{
        DateFilter, DateFilterKind, DateUnit, choice_label, format_input, parse_input,
    },
};

use super::dialogs::{menu_row, menu_separator};

#[derive(Clone, Debug)]
pub(super) struct DateDraft {
    system: DateSystem,
    pub(super) kind: Option<DateFilterKind>,
    pub(super) first: String,
    pub(super) last: String,
    initial: Option<DateFilter>,
}

pub(super) enum DateSubmenuAction {
    None,
    OpenDialog(DateFilterKind),
    ApplyImmediate(DateFilter),
    Clear,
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

    pub(super) fn set_filter(&mut self, filter: Option<DateFilter>) {
        self.kind = filter.map(|f| f.kind);
        self.first = filter
            .and_then(|f| f.first)
            .map(|n| format_input(self.system, n))
            .unwrap_or_default();
        self.last = filter
            .and_then(|f| f.last)
            .map(|n| format_input(self.system, n))
            .unwrap_or_default();
        self.initial = filter;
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

    /// Render the cascading Date Filter submenu (WPS/Excel order: fixed comparisons,
    /// relative periods, and "All Dates in the Period" flyout).
    pub(super) fn draw_submenu(
        &self,
        ui: &mut egui::Ui,
        opens_right: bool,
        period_open: &mut bool,
        period_anchor: &mut egui::Pos2,
    ) -> DateSubmenuAction {
        use DateFilterKind as K;
        use DateUnit as U;
        let en = is_en();
        let mut act = DateSubmenuAction::None;

        let fixed_groups: &[&[DateFilterKind]] = &[
            &[K::Equal, K::NotEqual],
            &[K::Before, K::OnOrBefore, K::After, K::OnOrAfter],
            &[K::Between, K::NotBetween],
        ];
        for (gi, grp) in fixed_groups.iter().enumerate() {
            if gi > 0 {
                menu_separator(ui);
            }
            for &k in *grp {
                let lbl = format!("{}…", choice_label(k, en));
                let resp = menu_row(ui, &lbl, true, None, self.kind == Some(k), None, None, false);
                if resp.hovered() {
                    *period_open = false;
                }
                if resp.clicked() {
                    act = DateSubmenuAction::OpenDialog(k);
                }
            }
        }

        let rel_groups: &[&[DateFilterKind]] = &[
            &[K::Relative(U::Day, 1), K::Relative(U::Day, 0), K::Relative(U::Day, -1)],
            &[K::Relative(U::Week, 1), K::Relative(U::Week, 0), K::Relative(U::Week, -1)],
            &[K::Relative(U::Month, 1), K::Relative(U::Month, 0), K::Relative(U::Month, -1)],
            &[K::Relative(U::Quarter, 1), K::Relative(U::Quarter, 0), K::Relative(U::Quarter, -1)],
            &[K::Relative(U::Year, 1), K::Relative(U::Year, 0), K::Relative(U::Year, -1), K::YearToDate],
        ];
        for grp in rel_groups {
            menu_separator(ui);
            for &k in *grp {
                let lbl = choice_label(k, en);
                let resp = menu_row(ui, lbl, true, None, self.kind == Some(k), None, None, false);
                if resp.hovered() {
                    *period_open = false;
                }
                if resp.clicked() {
                    act = DateSubmenuAction::ApplyImmediate(DateFilter {
                        kind: k,
                        first: None,
                        last: None,
                    });
                }
            }
        }

        menu_separator(ui);
        let in_period = matches!(self.kind, Some(K::InQuarter(_) | K::InMonth(_)));
        let arrow = Some(if opens_right {
            egui::Direction::LeftToRight
        } else {
            egui::Direction::RightToLeft
        });
        let p_resp = menu_row(
            ui,
            pick("此期间内的所有日期", "All Dates in the Period"),
            true,
            None,
            in_period,
            None,
            arrow,
            *period_open,
        );
        *period_anchor = p_resp.rect.right_top();
        if p_resp.hovered() || p_resp.clicked() {
            *period_open = true;
        }

        if self.kind.is_some() {
            menu_separator(ui);
            let c_resp = menu_row(
                ui,
                pick("清除日期筛选", "Clear Date Filter"),
                true,
                Some(crate::ui_icons::Icon::Eraser),
                false,
                None,
                None,
                false,
            );
            if c_resp.hovered() {
                *period_open = false;
            }
            if c_resp.clicked() {
                act = DateSubmenuAction::Clear;
            }
        }
        act
    }

    /// Render the nested 2nd-level flyout for Q1..Q4 and Jan..Dec.
    pub(super) fn draw_period_submenu(&self, ui: &mut egui::Ui) -> DateSubmenuAction {
        use DateFilterKind as K;
        let en = is_en();
        let mut act = DateSubmenuAction::None;
        for q in 1u8..=4 {
            let k = K::InQuarter(q);
            if menu_row(ui, choice_label(k, en), true, None, self.kind == Some(k), None, None, false)
                .clicked()
            {
                act = DateSubmenuAction::ApplyImmediate(DateFilter {
                    kind: k,
                    first: None,
                    last: None,
                });
            }
        }
        menu_separator(ui);
        for m in 1u8..=12 {
            let k = K::InMonth(m);
            if menu_row(ui, choice_label(k, en), true, None, self.kind == Some(k), None, None, false)
                .clicked()
            {
                act = DateSubmenuAction::ApplyImmediate(DateFilter {
                    kind: k,
                    first: None,
                    last: None,
                });
            }
        }
        act
    }
}

/// Draw a subtle segmented toggle for Date Hierarchy vs Raw Values.
pub(super) fn draw_date_view_toggle(ui: &mut egui::Ui, date_tree_mode: &mut bool) {
    let pal = crate::theme::palette();
    ui.horizontal(|ui| {
        ui.add_space(6.0);
        ui.spacing_mut().item_spacing.x = 4.0;
        ui.visuals_mut().selection.bg_fill = pal.accent_tint;
        ui.visuals_mut().selection.stroke.color = pal.text;
        for (mode, label) in [
            (true, pick("按年/月日期", "Date Hierarchy")),
            (false, pick("按原始值", "Raw Values")),
        ] {
            let selected = *date_tree_mode == mode;
            let btn = ui_kit::selectable_item(ui,
                selected,
                egui::RichText::new(label)
                    .size(11.0)
                    .color(if selected { pal.accent } else { pal.text_weak }),
            );
            ui_kit::a11y_role(
                &btn,
                label,
                egui::accesskit::Role::RadioButton,
                Some(selected),
            );
            if btn.clicked() {
                *date_tree_mode = mode;
            }
        }
    });
}
