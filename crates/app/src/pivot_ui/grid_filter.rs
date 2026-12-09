use super::*;
use crate::i18n::{is_en, pick};
use crate::ui_icons::{self, Icon};
use sheetcore::pivot_field_filter::{PivotPredicate, operator_label};
use sheetcore::sort_filter::CmpOp;
use std::collections::{HashMap, HashSet};

mod date;
mod dialogs;

use date::{DateDraft, DateSubmenuAction, draw_date_view_toggle};
use dialogs::{
    LABEL_MENU_GROUPS, PillAction, PivotFilterSubmenu, PivotRuleDialog, RuleDialogOutcome,
    VALUE_MENU_GROUPS, draw_active_rule_pills, draw_rule_dialog, item_date_ymd, menu_row,
    menu_separator,
};
use sheetcore::pivot_field_filter::date::{DateFilter, format_input};

fn tree_caret_button(ui: &mut egui::Ui, expanded: bool) -> bool {
    let pal = theme::palette();
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(18.0), Sense::click());
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        ui.painter().rect_filled(rect, 3.0, pal.hover);
    }
    let col = if resp.hovered() {
        pal.text
    } else {
        pal.text_weak
    };
    if expanded {
        ui_kit::caret(ui, rect.center(), col);
    } else {
        ui_kit::caret_right(ui, rect.center(), col);
    }
    resp.clicked()
}

/// Compact content-sized tri-state checkbox used in the Select All / Invert toolbar so it never
/// stretches over right-aligned toolbar buttons.
fn compact_tristate_checkbox(
    ui: &mut egui::Ui,
    label: &str,
    checked: bool,
    mixed: bool,
) -> bool {
    let pal = theme::palette();
    let wt: egui::WidgetText = egui::RichText::new(label).size(12.0).color(pal.text).into();
    let galley = wt.into_galley(
        ui,
        Some(egui::TextWrapMode::Truncate),
        140.0,
        egui::TextStyle::Body,
    );
    let w = 14.0 + 6.0 + galley.size().x + 6.0;
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 20.0), Sense::click());
    if resp.hovered() {
        ui.painter().rect_filled(rect, 3.0, pal.hover);
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let cb = Rect::from_center_size(
        Pos2::new(rect.left() + 8.0, rect.center().y),
        Vec2::splat(13.5),
    );
    if checked || mixed {
        ui.painter().rect_filled(cb, 3.0, pal.accent);
        let st = Stroke::new(1.6_f32, Color32::WHITE);
        if mixed && !checked {
            ui.painter().line_segment(
                [
                    Pos2::new(cb.left() + 3.0, cb.center().y),
                    Pos2::new(cb.right() - 3.0, cb.center().y),
                ],
                st,
            );
        } else {
            ui.painter().line_segment(
                [
                    Pos2::new(cb.left() + 2.8, cb.center().y + 0.3),
                    Pos2::new(cb.center().x - 0.8, cb.bottom() - 3.2),
                ],
                st,
            );
            ui.painter().line_segment(
                [
                    Pos2::new(cb.center().x - 0.8, cb.bottom() - 3.2),
                    Pos2::new(cb.right() - 2.6, cb.top() + 3.2),
                ],
                st,
            );
        }
    } else {
        ui.painter().rect(
            cb,
            3.0,
            pal.card_bg,
            Stroke::new(1.0_f32, pal.text_muted),
            egui::StrokeKind::Inside,
        );
    }
    ui.painter().galley(
        Pos2::new(cb.right() + 6.0, rect.center().y - galley.size().y * 0.5),
        galley,
        pal.text,
    );
    resp.clicked()
}

/// Enhanced checklist row with right-aligned record count and hover `仅此` ("Only") one-click action.
/// Returns `(toggled, only_clicked)`.
fn pivot_checklist_row(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash,
    label: &str,
    count_str: Option<&str>,
    checked: bool,
    mixed: bool,
    row_h: f32,
    allow_only: bool,
) -> (bool, bool) {
    let pal = theme::palette();
    let w = ui.available_width().max(60.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(w, row_h), Sense::hover());

    let ptr = ui.ctx().input(|i| i.pointer.hover_pos());
    let row_hovered = ptr.is_some_and(|p| rect.contains(p)) && ui.rect_contains_pointer(rect);

    let only_lbl = pick("仅此", "Only");
    let only_w = if allow_only && row_hovered && w >= 110.0 {
        if is_en() { 38.0 } else { 34.0 }
    } else {
        0.0
    };
    let only_rect = if only_w > 0.0 {
        Rect::from_min_max(
            Pos2::new(rect.right() - only_w - 3.0, rect.center().y - 8.5),
            Pos2::new(rect.right() - 3.0, rect.center().y + 8.5),
        )
    } else {
        Rect::NOTHING
    };
    let main_rect = if only_w > 0.0 {
        Rect::from_min_max(rect.min, Pos2::new(only_rect.left() - 2.0, rect.bottom()))
    } else {
        rect
    };

    let main_resp = ui.interact(main_rect, ui.id().with((&id_salt, "row")), Sense::click());
    let only_resp = (only_w > 0.0).then(|| {
        ui.interact(only_rect, ui.id().with((&id_salt, "only")), Sense::click())
    });

    if main_resp.hovered() || only_resp.as_ref().is_some_and(|r| r.hovered()) {
        ui.painter().rect_filled(rect, 3.0, pal.hover);
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }

    // Checkbox glyph (14x14, Fluent style)
    let cb = Rect::from_center_size(
        Pos2::new(rect.left() + 11.0, rect.center().y),
        Vec2::splat(13.5),
    );
    if checked || mixed {
        ui.painter().rect_filled(cb, 3.0, pal.accent);
        let st = Stroke::new(1.6_f32, Color32::WHITE);
        if mixed && !checked {
            ui.painter().line_segment(
                [
                    Pos2::new(cb.left() + 3.0, cb.center().y),
                    Pos2::new(cb.right() - 3.0, cb.center().y),
                ],
                st,
            );
        } else {
            ui.painter().line_segment(
                [
                    Pos2::new(cb.left() + 2.8, cb.center().y + 0.3),
                    Pos2::new(cb.center().x - 0.8, cb.bottom() - 3.2),
                ],
                st,
            );
            ui.painter().line_segment(
                [
                    Pos2::new(cb.center().x - 0.8, cb.bottom() - 3.2),
                    Pos2::new(cb.right() - 2.6, cb.top() + 3.2),
                ],
                st,
            );
        }
    } else {
        ui.painter().rect(
            cb,
            3.0,
            pal.card_bg,
            Stroke::new(1.0_f32, pal.text_muted),
            egui::StrokeKind::Inside,
        );
    }

    // Right side: either hover "仅此" pill OR muted count
    let mut text_right = rect.right() - 6.0;
    let mut only_clicked = false;
    if let Some(or) = only_resp {
        let oh = or.hovered();
        let bg = if oh { pal.accent } else { pal.accent_tint };
        let fg = if oh { Color32::WHITE } else { pal.accent };
        ui.painter().rect_filled(only_rect, 8.5, bg);
        ui.painter().text(
            only_rect.center(),
            Align2::CENTER_CENTER,
            only_lbl,
            FontId::proportional(10.0),
            fg,
        );
        only_clicked = or
            .on_hover_text(pick("仅勾选此项（取消其余全部项）", "Select only this item"))
            .clicked();
        text_right = only_rect.left() - 4.0;
    } else if let Some(cnt) = count_str {
        let g = ui.painter().layout_no_wrap(
            cnt.to_owned(),
            FontId::proportional(10.5),
            pal.text_muted,
        );
        let cw = g.size().x;
        ui.painter().galley(
            Pos2::new(rect.right() - cw - 6.0, rect.center().y - g.size().y * 0.5),
            g,
            pal.text_muted,
        );
        text_right = (rect.right() - cw - 12.0).max(cb.right() + 20.0);
    }

    let text_left = cb.right() + 7.0;
    let max_tw = (text_right - text_left).max(16.0);
    let wt: egui::WidgetText = egui::RichText::new(label).size(12.0).color(pal.text).into();
    let galley = wt.into_galley(
        ui,
        Some(egui::TextWrapMode::Truncate),
        max_tw,
        egui::TextStyle::Body,
    );
    let clipped = galley.elided;
    ui.painter().galley(
        Pos2::new(text_left, rect.center().y - galley.size().y * 0.5),
        galley,
        pal.text,
    );

    if clipped {
        let _ = main_resp.clone().on_hover_text(label);
    }
    (main_resp.clicked() && !only_clicked, only_clicked)
}

/// Draw a WPS-style search input box with right-side magnifying glass icon / clear `×` button.
/// Returns `true` if `Enter` was pressed while focused.
fn draw_search_box(
    ui: &mut egui::Ui,
    search: &mut String,
    width: f32,
    hint: &str,
    focus_search: &mut bool,
    allow_enter: bool,
) -> bool {
    let pal = theme::palette();
    let mut enter_pressed = false;
    let h = 26.0;
    ui.horizontal(|ui| {
        ui.add_space(6.0);
        let box_w = (width - 12.0).max(120.0);
        egui::Frame::NONE
            .fill(pal.page_bg)
            .stroke(Stroke::new(1.0_f32, pal.card_border))
            .corner_radius(4.0)
            .inner_margin(egui::Margin::symmetric(6, 2))
            .show(ui, |ui| {
                ui.set_width((box_w - 14.0).max(80.0));
                ui.set_height(h - 6.0);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if !search.is_empty() {
                        let (xr, xresp) = ui.allocate_exact_size(Vec2::splat(16.0), Sense::click());
                        if xresp.hovered() {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                            ui.painter().circle_filled(xr.center(), 7.0, pal.hover);
                        }
                        ui.painter().text(
                            xr.center(),
                            Align2::CENTER_CENTER,
                            "×",
                            FontId::proportional(13.0),
                            if xresp.hovered() { pal.text } else { pal.text_weak },
                        );
                        if xresp.on_hover_text(pick("清空搜索", "Clear search")).clicked() {
                            search.clear();
                        }
                    } else {
                        let (ir, _) = ui.allocate_exact_size(Vec2::splat(16.0), Sense::hover());
                        ui_icons::draw_mono(ui.painter(), ir.shrink(1.0), Icon::Find, pal.text_weak);
                    }
                    let edit_w = ui.available_width().max(60.0);
                    let mut te = ui.add(
                        egui::TextEdit::singleline(search)
                            .frame(false)
                            .desired_width(edit_w)
                            .font(FontId::proportional(12.0))
                            .hint_text(hint),
                    );
                    ui_kit::text_edit_context_menu(ui, &mut te, search, false, false);
                    if *focus_search {
                        te.request_focus();
                        *focus_search = false;
                    }
                    if allow_enter
                        && (te.has_focus() || te.lost_focus())
                        && ui
                            .ctx()
                            .input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter))
                    {
                        enter_pressed = true;
                    }
                });
            });
    });
    enter_pressed
}

pub(super) fn selected_member_keys(
    items: &[DistinctFieldItem],
    saved: &[String],
    saved_are_inclusions: bool,
) -> HashSet<String> {
    let saved: HashSet<&str> = saved.iter().map(String::as_str).collect();
    items
        .iter()
        .filter(|it| {
            saved.is_empty() || member_is_selected(&it.key, &saved) == saved_are_inclusions
        })
        .map(|it| it.key.clone())
        .collect()
}

pub(super) fn slicer_click_selection(
    items: &[DistinctFieldItem],
    saved: &HashSet<&str>,
    clicked: &str,
    multi: bool,
) -> Vec<String> {
    // Expand legacy caption selections into current member keys before toggling one member.
    let mut selected: Vec<_> = items
        .iter()
        .filter(|it| saved.is_empty() || member_is_selected(&it.key, saved))
        .map(|it| it.key.clone())
        .collect();
    if multi {
        if let Some(index) = selected.iter().position(|k| k == clicked) {
            selected.remove(index);
        } else {
            selected.push(clicked.to_owned());
        }
    } else if selected.len() == 1 && selected[0] == clicked {
        selected.clear();
    } else {
        selected = vec![clicked.to_owned()];
    }
    if selected.len() == items.len() {
        selected.clear();
    }
    selected
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct FieldFilterSettings {
    col: u32,
    group: GroupBy,
    // A page field stores included keys, an axis field stores hidden keys.
    items: Vec<String>,
    page_multiple: bool,
    pub(super) sort: FieldSortMode,
    pub(super) top_n: Option<TopNFilter>,
    label_filter: Option<PivotPredicate>,
    date_filter: Option<DateFilter>,
    value_filter: Option<(usize, PivotPredicate)>,
}

impl FieldFilterSettings {
    fn read(model: &PivotTableModel, target: PivotFilterTarget) -> Option<Self> {
        let (axis, ext) = match target {
            PivotFilterTarget::PageFilter(i) => {
                let field = model.spec.filters.get(i)?;
                return Some(Self {
                    col: field.col,
                    group: GroupBy::None,
                    items: field.keep.clone(),
                    page_multiple: model.options.page_multiple.contains(&field.col)
                        || field.keep.len() > 1,
                    sort: FieldSortMode::default(),
                    top_n: None,
                    label_filter: None,
                    date_filter: None,
                    value_filter: None,
                });
            }
            PivotFilterTarget::RowField(i) => {
                (model.spec.rows.get(i)?, model.options.row_ext.get(i))
            }
            PivotFilterTarget::ColField(i) => {
                (model.spec.cols.get(i)?, model.options.col_ext.get(i))
            }
        };
        let ext = ext.cloned().unwrap_or_default();
        Some(Self {
            col: axis.col,
            group: axis.group.clone(),
            items: ext.hidden_items,
            page_multiple: false,
            sort: ext.sort,
            top_n: ext.top_n,
            label_filter: ext.label_filter,
            date_filter: ext.date_filter,
            value_filter: ext.value_filter,
        })
    }

    fn write(self, model: &mut PivotTableModel, target: PivotFilterTarget) {
        let ext = match target {
            PivotFilterTarget::PageFilter(i) => {
                if self.page_multiple {
                    model.options.page_multiple.insert(self.col);
                } else {
                    model.options.page_multiple.remove(&self.col);
                }
                model.spec.filters[i].keep = self.items;
                return;
            }
            PivotFilterTarget::RowField(i) => &mut model.options.row_ext[i],
            PivotFilterTarget::ColField(i) => &mut model.options.col_ext[i],
        };
        ext.hidden_items = self.items;
        ext.sort = self.sort;
        ext.top_n = self.top_n;
        ext.label_filter = self.label_filter;
        ext.date_filter = self.date_filter;
        ext.value_filter = self.value_filter;
    }
}

#[derive(Clone, Debug)]
pub(super) struct GridFilterField {
    pub(super) target: PivotFilterTarget,
    pub(super) field_name: String,
    original: FieldFilterSettings,
    pub(super) items: Vec<DistinctFieldItem>,
    item_counts: HashMap<String, u32>,
    pub(super) selected: HashSet<String>,
    pub(super) selection_changed: bool,
    selection_rev: u64,
    page_multiple: bool,
    pub(super) search: String,
    pre_search_selected: Option<HashSet<String>>,
    pub(super) append_search: bool,
    pub(super) sort: FieldSortMode,
    pub(super) top_n: Option<TopNFilter>,
    top_n_input: String,
    pub(super) label_filter: Option<PivotPredicate>,
    date: Option<DateDraft>,
    date_system: Option<sheetcore::model::DateSystem>,
    date_tree_mode: bool,
    expanded_years: HashSet<i32>,
    expanded_months: HashSet<(i32, u32)>,
    pub(super) value_filter: Option<(usize, PivotPredicate)>,
    pub(super) sort_value_idx: usize,
    pub(super) filter_value_idx: usize,
    pub(super) last_scroll_y: f32,
}

impl GridFilterField {
    fn new(
        target: PivotFilterTarget,
        field_name: String,
        original: FieldFilterSettings,
        items: Vec<DistinctFieldItem>,
        item_counts: HashMap<String, u32>,
        dates: Option<sheetcore::model::DateSystem>,
    ) -> Self {
        let is_page = matches!(target, PivotFilterTarget::PageFilter(_));
        let selected = selected_member_keys(&items, &original.items, is_page);
        let sort = original.sort;
        let top_n = original.top_n;
        let sort_value_idx = match sort {
            FieldSortMode::ValueAsc(i) | FieldSortMode::ValueDesc(i) => i,
            _ => 0,
        };
        let filter_value_idx = original
            .value_filter
            .as_ref()
            .map(|(i, _)| *i)
            .unwrap_or_else(|| top_n.map_or(0, |tn| tn.value_idx));
        let has_date_tree = !is_page
            && dates.is_some_and(|sys| items.iter().any(|it| item_date_ymd(it, sys).is_some()));
        Self {
            target,
            field_name,
            label_filter: original.label_filter.clone(),
            date: dates.map(|sys| DateDraft::new(sys, original.date_filter)),
            date_system: dates,
            date_tree_mode: has_date_tree,
            expanded_years: HashSet::new(),
            expanded_months: HashSet::new(),
            value_filter: original.value_filter.clone(),
            page_multiple: original.page_multiple
                || (!original.items.is_empty() && is_page && selected.len() > 1),
            original,
            items,
            item_counts,
            selected,
            selection_changed: false,
            selection_rev: 0,
            search: String::new(),
            pre_search_selected: None,
            append_search: false,
            sort,
            top_n,
            top_n_input: top_n.map_or(10.0, |tn| tn.threshold).to_string(),
            sort_value_idx,
            filter_value_idx,
            last_scroll_y: 0.0,
        }
    }

    fn mark_selection_changed(&mut self) {
        self.selection_changed = true;
        self.selection_rev = self.selection_rev.wrapping_add(1);
    }

    pub(super) fn has_active_filter(&self) -> bool {
        self.selected.len() < self.items.len()
            || self.top_n.is_some()
            || self.label_filter.is_some()
            || self.date.as_ref().and_then(DateDraft::value).is_some()
            || self.value_filter.is_some()
    }

    pub(super) fn clear_field_filter(&mut self) {
        self.selected = self.items.iter().map(|it| it.key.clone()).collect();
        self.mark_selection_changed();
        self.search.clear();
        self.pre_search_selected = None;
        self.append_search = false;
        self.top_n = None;
        self.label_filter = None;
        self.value_filter = None;
        if let Some(sys) = self.date_system {
            self.date = Some(DateDraft::new(sys, None));
        }
    }

    pub(super) fn set_date_filter(&mut self, df: Option<DateFilter>) {
        if let Some(draft) = &mut self.date {
            draft.set_filter(df);
        } else if let Some(sys) = self.date_system {
            self.date = Some(DateDraft::new(sys, df));
        }
    }

    fn effective_selected(&self) -> HashSet<String> {
        let is_single_page =
            matches!(self.target, PivotFilterTarget::PageFilter(_)) && !self.page_multiple;
        if is_single_page || self.search.trim().is_empty() {
            return self.selected.clone();
        }
        let matched_checked: HashSet<String> = self
            .items
            .iter()
            .filter(|it| pivot_item_matches_query(it, &self.search) && self.selected.contains(&it.key))
            .map(|it| it.key.clone())
            .collect();
        if self.append_search {
            let mut merged = self
                .pre_search_selected
                .clone()
                .unwrap_or_else(|| self.selected.clone());
            merged.extend(matched_checked);
            merged
        } else {
            matched_checked
        }
    }

    fn valid(&self) -> bool {
        let eff = self.effective_selected();
        (!eff.is_empty() || self.items.is_empty())
            && self.date.as_ref().is_none_or(DateDraft::valid)
            && self
                .label_filter
                .as_ref()
                .is_none_or(|rule| rule.valid(false))
            && self
                .value_filter
                .as_ref()
                .is_none_or(|(_, rule)| rule.valid(true))
            && self
                .top_n
                .is_none_or(|t| t.mode.parse_threshold(&self.top_n_input).is_some())
    }

    pub(super) fn settings(&self) -> FieldFilterSettings {
        let mut result = self.original.clone();
        result.page_multiple = self.page_multiple;
        if self.selection_changed || !self.search.trim().is_empty() {
            let is_page = matches!(self.target, PivotFilterTarget::PageFilter(_));
            let eff = self.effective_selected();
            result.items = if is_page && eff.len() == self.items.len() {
                Vec::new()
            } else {
                self.items
                    .iter()
                    .filter(|it| eff.contains(&it.key) == is_page)
                    .map(|it| it.key.clone())
                    .collect()
            };
        }
        result.sort = self.sort;
        result.top_n = self.top_n;
        result.label_filter = self.label_filter.clone();
        result.date_filter = self.date.as_ref().and_then(DateDraft::value);
        result.value_filter = self.value_filter.clone();
        if let Some(tn) = &mut result.top_n
            && let Some(threshold) = tn.mode.parse_threshold(&self.top_n_input)
        {
            tn.threshold = threshold;
        }
        result
    }

    fn count_label(&self, key: &str) -> Option<String> {
        self.item_counts
            .get(key)
            .copied()
            .filter(|&c| c > 0)
            .map(|c| ui_kit::format_count(u64::from(c)))
    }

    /// WPS 日期层次勾选树（年 → 月 → 日；支持搜索自动展开、展开/折叠全部、反选与仅此）
    fn draw_date_tree_items(
        &mut self,
        ui: &mut egui::Ui,
        width: f32,
        height: f32,
        salt: impl std::hash::Hash,
        date_system: sheetcore::model::DateSystem,
        focus_search: &mut bool,
        allow_enter: bool,
    ) -> (bool, bool) {
        let mut tree: std::collections::BTreeMap<
            i32,
            std::collections::BTreeMap<u32, Vec<(u32, usize)>>,
        > = std::collections::BTreeMap::new();
        let mut non_dates: Vec<usize> = Vec::new();
        let searching = !self.search.trim().is_empty();
        for (idx, it) in self.items.iter().enumerate() {
            if searching && !pivot_item_matches_query(it, &self.search) {
                continue;
            }
            if let Some((y, m, d)) = item_date_ymd(it, date_system) {
                tree.entry(y).or_default().entry(m).or_default().push((d, idx));
            } else {
                non_dates.push(idx);
            }
        }
        if !searching && tree.is_empty() {
            return (false, false);
        }
        for months in tree.values_mut() {
            for days in months.values_mut() {
                days.sort_by_key(|&(d, idx)| (d, idx));
            }
        }
        let pal = theme::palette();
        let enter_pressed = draw_search_box(
            ui,
            &mut self.search,
            width,
            pick("搜索日期或筛选值…", "Search dates or items…"),
            focus_search,
            allow_enter,
        );
        ui.add_space(4.0);

        let visible_indices: Vec<usize> = tree
            .values()
            .flat_map(|ms| ms.values().flat_map(|ds| ds.iter().map(|&(_, i)| i)))
            .chain(non_dates.iter().copied())
            .collect();
        let vis_sel = visible_indices
            .iter()
            .filter(|&&i| self.selected.contains(&self.items[i].key))
            .count();
        let all_on = !visible_indices.is_empty() && vis_sel == visible_indices.len();
        let mixed_all = vis_sel > 0 && vis_sel < visible_indices.len();
        let all_years_expanded = !tree.is_empty()
            && tree.keys().all(|y| self.expanded_years.contains(y));

        // 顶部快捷栏：(全选) + 展开/折叠 + 反选 + 计数
        ui.horizontal(|ui| {
            ui.add_space(8.0);
            ui.set_width((width - 16.0).max(120.0));
            let all_lbl = if searching {
                pick("(全选搜索结果)", "(Select All Matches)")
            } else {
                pick("(全选)", "(Select All)")
            };
            if compact_tristate_checkbox(ui, all_lbl, all_on, mixed_all) {
                self.mark_selection_changed();
                for &i in &visible_indices {
                    if all_on {
                        self.selected.remove(&self.items[i].key);
                    } else {
                        self.selected.insert(self.items[i].key.clone());
                    }
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                ui.label(
                    egui::RichText::new(format!("{}/{}", vis_sel, visible_indices.len()))
                        .size(11.0)
                        .color(pal.text_weak),
                );
                if !visible_indices.is_empty()
                    && ui
                        .small_button(pick("反选", "Invert"))
                        .on_hover_text(pick("反选当前列表中的所有项目", "Invert selection of visible items"))
                        .clicked()
                {
                    self.mark_selection_changed();
                    for &i in &visible_indices {
                        let k = &self.items[i].key;
                        if self.selected.contains(k) {
                            self.selected.remove(k);
                        } else {
                            self.selected.insert(k.clone());
                        }
                    }
                }
                if !searching && !tree.is_empty() {
                    let exp_lbl = if all_years_expanded {
                        pick("折叠", "Collapse")
                    } else {
                        pick("展开", "Expand")
                    };
                    if ui.small_button(exp_lbl).clicked() {
                        if all_years_expanded {
                            self.expanded_years.clear();
                            self.expanded_months.clear();
                        } else {
                            for &y in tree.keys() {
                                self.expanded_years.insert(y);
                            }
                        }
                    }
                }
            });
        });
        ui.add_space(3.0);

        let box_w = (width - 12.0).max(120.0);
        egui::Frame::NONE
            .outer_margin(egui::Margin::symmetric(6, 0))
            .fill(pal.page_bg)
            .stroke(Stroke::new(1.0_f32, pal.card_border))
            .corner_radius(4.0)
            .inner_margin(egui::Margin::same(4))
            .show(ui, |ui| {
                let inner_w = (box_w - 10.0).max(100.0);
                ui.set_min_width(inner_w);
                ui.set_max_width(inner_w);
                    ui_kit::style_list_scrollbar(ui);
                    if visible_indices.is_empty() {
                        ui.allocate_ui_with_layout(
                            Vec2::new(inner_w, height.min(100.0)),
                            egui::Layout::centered_and_justified(egui::Direction::TopDown),
                            |ui| {
                                ui.label(
                                    egui::RichText::new(pick("无匹配项", "No matching items"))
                                        .size(12.0)
                                        .color(pal.text_weak),
                                );
                            },
                        );
                        return;
                    }
                    let sc = egui::ScrollArea::vertical()
                        .id_salt((salt, "date_tree"))
                        .auto_shrink([false, false])
                        .max_height(height)
                        .min_scrolled_height(height.min(110.0))
                        .scroll_bar_visibility(
                            egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded,
                        )
                        .show(ui, |ui| {
                            ui.set_min_width(inner_w);
                            for (&y, months) in &tree {
                                let y_keys: Vec<usize> = months
                                    .values()
                                    .flat_map(|v| v.iter().map(|&(_, i)| i))
                                    .collect();
                                let y_sel = y_keys
                                    .iter()
                                    .filter(|&&i| self.selected.contains(&self.items[i].key))
                                    .count();
                                let y_all = !y_keys.is_empty() && y_sel == y_keys.len();
                                let y_mix = y_sel > 0 && y_sel < y_keys.len();
                                let y_exp = searching || self.expanded_years.contains(&y);
                                let y_cnt: u64 = y_keys
                                    .iter()
                                    .map(|&i| {
                                        u64::from(
                                            self.item_counts
                                                .get(&self.items[i].key)
                                                .copied()
                                                .unwrap_or(0),
                                        )
                                    })
                                    .sum();
                                let y_cnt_s = (y_cnt > 0).then(|| ui_kit::format_count(y_cnt));
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 2.0;
                                    if tree_caret_button(ui, y_exp) && !searching {
                                        if y_exp {
                                            self.expanded_years.remove(&y);
                                        } else {
                                            self.expanded_years.insert(y);
                                        }
                                    }
                                    let y_lbl = if is_en() {
                                        y.to_string()
                                    } else {
                                        format!("{y}年")
                                    };
                                    let (tog, only) = pivot_checklist_row(
                                        ui,
                                        ("yr", y),
                                        &y_lbl,
                                        y_cnt_s.as_deref(),
                                        y_all,
                                        y_mix,
                                        21.0,
                                        true,
                                    );
                                    if only {
                                        self.mark_selection_changed();
                                        self.selected = y_keys
                                            .iter()
                                            .map(|&i| self.items[i].key.clone())
                                            .collect();
                                    } else if tog {
                                        self.mark_selection_changed();
                                        for &i in &y_keys {
                                            if y_all {
                                                self.selected.remove(&self.items[i].key);
                                            } else {
                                                self.selected.insert(self.items[i].key.clone());
                                            }
                                        }
                                    }
                                });
                                if y_exp {
                                    for (&m, days) in months {
                                        let m_sel = days
                                            .iter()
                                            .filter(|&&(_, i)| {
                                                self.selected.contains(&self.items[i].key)
                                            })
                                            .count();
                                        let m_all = !days.is_empty() && m_sel == days.len();
                                        let m_mix = m_sel > 0 && m_sel < days.len();
                                        let m_exp =
                                            searching || self.expanded_months.contains(&(y, m));
                                        let m_cnt: u64 = days
                                            .iter()
                                            .map(|&(_, i)| {
                                                u64::from(
                                                    self.item_counts
                                                        .get(&self.items[i].key)
                                                        .copied()
                                                        .unwrap_or(0),
                                                )
                                            })
                                            .sum();
                                        let m_cnt_s =
                                            (m_cnt > 0).then(|| ui_kit::format_count(m_cnt));
                                        ui.horizontal(|ui| {
                                            ui.add_space(16.0);
                                            ui.spacing_mut().item_spacing.x = 2.0;
                                            if tree_caret_button(ui, m_exp) && !searching {
                                                if m_exp {
                                                    self.expanded_months.remove(&(y, m));
                                                } else {
                                                    self.expanded_months.insert((y, m));
                                                }
                                            }
                                            let m_lbl = if is_en() {
                                                format!("M{m}")
                                            } else {
                                                format!("{m}月")
                                            };
                                            let (tog, only) = pivot_checklist_row(
                                                ui,
                                                ("mo", y, m),
                                                &m_lbl,
                                                m_cnt_s.as_deref(),
                                                m_all,
                                                m_mix,
                                                21.0,
                                                true,
                                            );
                                            if only {
                                                self.mark_selection_changed();
                                                self.selected = days
                                                    .iter()
                                                    .map(|&(_, i)| self.items[i].key.clone())
                                                    .collect();
                                            } else if tog {
                                                self.mark_selection_changed();
                                                for &(_, i) in days {
                                                    if m_all {
                                                        self.selected.remove(&self.items[i].key);
                                                    } else {
                                                        self.selected
                                                            .insert(self.items[i].key.clone());
                                                    }
                                                }
                                            }
                                        });
                                        if m_exp {
                                            for &(d, idx) in days {
                                                let key = self.items[idx].key.clone();
                                                let on = self.selected.contains(&key);
                                                let day_lbl = if days
                                                    .iter()
                                                    .filter(|&&(dd, _)| dd == d)
                                                    .count()
                                                    > 1
                                                {
                                                    self.items[idx].label.clone()
                                                } else if is_en() {
                                                    d.to_string()
                                                } else {
                                                    format!("{d}日")
                                                };
                                                let cnt_s = self.count_label(&key);
                                                ui.horizontal(|ui| {
                                                    ui.add_space(36.0);
                                                    let (tog, only) = pivot_checklist_row(
                                                        ui,
                                                        ("day", idx),
                                                        &day_lbl,
                                                        cnt_s.as_deref(),
                                                        on,
                                                        false,
                                                        21.0,
                                                        true,
                                                    );
                                                    if only {
                                                        self.mark_selection_changed();
                                                        self.selected = HashSet::from([key]);
                                                    } else if tog {
                                                        self.mark_selection_changed();
                                                        if on {
                                                            self.selected.remove(&key);
                                                        } else {
                                                            self.selected.insert(key);
                                                        }
                                                    }
                                                });
                                            }
                                        }
                                    }
                                }
                            }
                            for idx in non_dates {
                                let key = self.items[idx].key.clone();
                                let lbl = self.items[idx].label.clone();
                                let on = self.selected.contains(&key);
                                let cnt_s = self.count_label(&key);
                                let (tog, only) = pivot_checklist_row(
                                    ui,
                                    ("nd", idx),
                                    &lbl,
                                    cnt_s.as_deref(),
                                    on,
                                    false,
                                    21.0,
                                    true,
                                );
                                if only {
                                    self.mark_selection_changed();
                                    self.selected = HashSet::from([key]);
                                } else if tog {
                                    self.mark_selection_changed();
                                    if on {
                                        self.selected.remove(&key);
                                    } else {
                                        self.selected.insert(key);
                                    }
                                }
                            }
                        });
                    self.last_scroll_y = sc.state.offset.y;
                });
        (true, enter_pressed)
    }

    /// Flat virtualized checklist with search, Select All, Invert, hover `仅此` ("Only"), and counts.
    /// Returns `true` if `Enter` was pressed in the search box.
    fn draw_flat_checklist(
        &mut self,
        ui: &mut egui::Ui,
        width: f32,
        height: f32,
        salt: impl std::hash::Hash,
        focus_search: &mut bool,
        allow_enter: bool,
    ) -> bool {
        let pal = theme::palette();
        let enter_pressed = draw_search_box(
            ui,
            &mut self.search,
            width,
            pick("搜索", "Search"),
            focus_search,
            allow_enter,
        );
        ui.add_space(4.0);

        let searching = !self.search.trim().is_empty();
        let matched: Vec<usize> = self
            .items
            .iter()
            .enumerate()
            .filter(|(_, it)| pivot_item_matches_query(it, &self.search))
            .map(|(i, _)| i)
            .collect();
        let matched_checked = matched
            .iter()
            .filter(|&&i| self.selected.contains(&self.items[i].key))
            .count();
        let all_matched_on = !matched.is_empty() && matched_checked == matched.len();
        let mixed_matched = matched_checked > 0 && matched_checked < matched.len();

        // 顶部快捷操作栏：(全选) + 反选 + 仅选结果 + 选中数
        ui.horizontal(|ui| {
            ui.add_space(8.0);
            ui.set_width((width - 16.0).max(120.0));
            let all_lbl = if searching {
                pick("(全选搜索结果)", "(Select All Matches)")
            } else {
                pick("全部", "(Select All)")
            };
            if compact_tristate_checkbox(ui, all_lbl, all_matched_on, mixed_matched) {
                self.mark_selection_changed();
                for &idx in &matched {
                    if all_matched_on {
                        self.selected.remove(&self.items[idx].key);
                    } else {
                        self.selected.insert(self.items[idx].key.clone());
                    }
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let total_sel = self
                    .items
                    .iter()
                    .filter(|it| self.selected.contains(&it.key))
                    .count();
                ui.label(
                    egui::RichText::new(format!("{}/{}", total_sel, self.items.len()))
                        .size(11.0)
                        .color(pal.text_weak),
                );
                if !matched.is_empty()
                    && ui
                        .small_button(pick("反选", "Invert"))
                        .on_hover_text(pick(
                            "反选当前列表中的所有项目",
                            "Invert selection of visible items",
                        ))
                        .clicked()
                {
                    self.mark_selection_changed();
                    for &idx in &matched {
                        let k = &self.items[idx].key;
                        if self.selected.contains(k) {
                            self.selected.remove(k);
                        } else {
                            self.selected.insert(k.clone());
                        }
                    }
                }
                if searching
                    && !matched.is_empty()
                    && ui
                        .small_button(pick("仅选结果", "Matches Only"))
                        .on_hover_text(pick(
                            "仅勾选当前搜索匹配到的项目，取消其余全部项目",
                            "Check only matching items and uncheck all others",
                        ))
                        .clicked()
                {
                    self.mark_selection_changed();
                    self.selected = matched
                        .iter()
                        .map(|&idx| self.items[idx].key.clone())
                        .collect();
                }
            });
        });
        ui.add_space(3.0);

        let box_w = (width - 12.0).max(120.0);
        egui::Frame::NONE
            .outer_margin(egui::Margin::symmetric(6, 0))
            .fill(pal.page_bg)
            .stroke(Stroke::new(1.0_f32, pal.card_border))
            .corner_radius(4.0)
            .inner_margin(egui::Margin::symmetric(4, 4))
            .show(ui, |ui| {
                let inner_w = (box_w - 10.0).max(100.0);
                ui.set_min_width(inner_w);
                ui.set_max_width(inner_w);
                    ui.spacing_mut().item_spacing.y = 1.0;
                    ui_kit::style_list_scrollbar(ui);
                    if matched.is_empty() {
                        ui.allocate_ui_with_layout(
                            Vec2::new(inner_w, height.min(110.0)),
                            egui::Layout::centered_and_justified(egui::Direction::TopDown),
                            |ui| {
                                ui.label(
                                    egui::RichText::new(pick("无匹配项", "No matching items"))
                                        .size(12.0)
                                        .color(pal.text_weak),
                                );
                            },
                        );
                        return;
                    }
                    let sc = egui::ScrollArea::vertical()
                        .id_salt(salt)
                        .max_height(height)
                        .min_scrolled_height(height.min(110.0))
                        .auto_shrink([false, false])
                        .scroll_bar_visibility(
                            egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded,
                        )
                        .show_rows(ui, 22.0, matched.len(), |ui, range| {
                            ui.set_min_width(inner_w);
                            for row_i in range {
                                let idx = matched[row_i];
                                let key = self.items[idx].key.clone();
                                let lbl = self.items[idx].label.clone();
                                let on = self.selected.contains(&key);
                                let cnt_s = self.count_label(&key);
                                let (tog, only) = pivot_checklist_row(
                                    ui,
                                    ("it", idx),
                                    &lbl,
                                    cnt_s.as_deref(),
                                    on,
                                    false,
                                    22.0,
                                    true,
                                );
                                if only {
                                    self.mark_selection_changed();
                                    self.selected = HashSet::from([key]);
                                } else if tog {
                                    self.mark_selection_changed();
                                    if on {
                                        self.selected.remove(&key);
                                    } else {
                                        self.selected.insert(key);
                                    }
                                }
                            }
                        });
                    self.last_scroll_y = sc.state.offset.y;
                });
        enter_pressed
    }

    /// Single-select page filter list. Returns `(enter_or_dblclick_confirm)`.
    fn draw_single_page_items(
        &mut self,
        ui: &mut egui::Ui,
        width: f32,
        height: f32,
        salt: impl std::hash::Hash,
        focus_search: &mut bool,
        allow_enter: bool,
    ) -> bool {
        let pal = theme::palette();
        let mut quick_confirm = draw_search_box(
            ui,
            &mut self.search,
            width,
            pick("搜索筛选值…", "Search filter values…"),
            focus_search,
            allow_enter,
        );
        ui.add_space(4.0);
        let visible: Vec<usize> = self
            .items
            .iter()
            .enumerate()
            .filter(|(_, it)| pivot_item_matches_query(it, &self.search))
            .map(|(i, _)| i)
            .collect();
        let box_w = (width - 12.0).max(120.0);
        egui::Frame::NONE
            .outer_margin(egui::Margin::symmetric(6, 0))
            .fill(pal.page_bg)
            .stroke(Stroke::new(1.0_f32, pal.card_border))
            .corner_radius(4.0)
            .inner_margin(egui::Margin::symmetric(4, 4))
            .show(ui, |ui| {
                let inner_w = (box_w - 10.0).max(100.0);
                ui.set_min_width(inner_w);
                ui.set_max_width(inner_w);
                    ui_kit::style_list_scrollbar(ui);
                    let list = egui::ScrollArea::vertical()
                        .id_salt((salt, "single"))
                        .auto_shrink([false, false])
                        .max_height(height)
                        .min_scrolled_height(height.min(110.0))
                        .scroll_bar_visibility(
                            egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded,
                        )
                        .show_rows(ui, 22.0, visible.len() + 1, |ui, rows| {
                            ui.set_min_width(inner_w);
                            for i in rows {
                                let item = i.checked_sub(1).map(|vi| &self.items[visible[vi]]);
                                let (on, label, cnt) = match item {
                                    Some(it) => (
                                        self.selected.len() == 1 && self.selected.contains(&it.key),
                                        it.label.as_str(),
                                        self.count_label(&it.key),
                                    ),
                                    None => (
                                        self.selected.len() == self.items.len(),
                                        pick("（全部）", "(All)"),
                                        None,
                                    ),
                                };
                                let (rect, resp) = ui.allocate_exact_size(
                                    Vec2::new(ui.available_width(), 22.0),
                                    Sense::click(),
                                );
                                if on {
                                    ui.painter().rect_filled(rect, 3.0, pal.accent_tint);
                                } else if resp.hovered() {
                                    ui.painter().rect_filled(rect, 3.0, pal.hover);
                                }
                                if resp.hovered() {
                                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                }
                                let mut tr = rect.right() - 6.0;
                                if let Some(cs) = cnt {
                                    let g = ui.painter().layout_no_wrap(
                                        cs,
                                        FontId::proportional(10.5),
                                        pal.text_muted,
                                    );
                                    let cw = g.size().x;
                                    ui.painter().galley(
                                        Pos2::new(
                                            rect.right() - cw - 6.0,
                                            rect.center().y - g.size().y * 0.5,
                                        ),
                                        g,
                                        pal.text_muted,
                                    );
                                    tr = (rect.right() - cw - 12.0).max(rect.left() + 40.0);
                                }
                                let fg = if on { pal.accent } else { pal.text };
                                let wt: egui::WidgetText =
                                    egui::RichText::new(label).size(12.0).color(fg).into();
                                let galley = wt.into_galley(
                                    ui,
                                    Some(egui::TextWrapMode::Truncate),
                                    (tr - rect.left() - 8.0).max(16.0),
                                    egui::TextStyle::Body,
                                );
                                ui.painter().galley(
                                    Pos2::new(
                                        rect.left() + 8.0,
                                        rect.center().y - galley.size().y * 0.5,
                                    ),
                                    galley,
                                    fg,
                                );
                                if resp.clicked() {
                                    self.selected = match item {
                                        Some(it) => HashSet::from([it.key.clone()]),
                                        None => {
                                            self.items.iter().map(|it| it.key.clone()).collect()
                                        }
                                    };
                                    self.mark_selection_changed();
                                }
                                if resp.double_clicked() {
                                    quick_confirm = true;
                                }
                            }
                        });
                    self.last_scroll_y = list.state.offset.y;
                });
        quick_confirm
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct PivotFilterPopupState {
    pivot_id: u64,
    anchor_pos: Pos2,
    pub(super) fields: Vec<GridFilterField>,
    active: usize,
    choices: Vec<(PivotFilterTarget, String)>,
    value_names: Vec<String>,
    multiple_field_filters: bool,
    open_submenu: Option<PivotFilterSubmenu>,
    submenu_anchor: Pos2,
    date_period_open: bool,
    date_period_anchor: Pos2,
    active_dialog: Option<PivotRuleDialog>,
    direct_dialog: bool,
    focus_search: bool,
    popup_width: f32,
    popup_list_height: Option<f32>,
}

impl PivotFilterPopupState {
    pub(super) fn active_field(&self) -> &GridFilterField {
        &self.fields[self.active]
    }
}

impl SheetApp {
    fn grid_filter_field(
        &mut self,
        pidx: usize,
        target: PivotFilterTarget,
    ) -> Option<GridFilterField> {
        let model = Self::clone_pivot_light(&self.wb.pivots[pidx]);
        let settings = FieldFilterSettings::read(&model, target)?;
        let mut items = self.distinct_items_for_col(&model, settings.col, &settings.group);
        // 尊重用户对透视项目设置的自定义重命名标签（保留原始 key 不变）
        let custom_captions = match target {
            PivotFilterTarget::RowField(i) => {
                model.options.row_ext.get(i).map(|e| &e.item_captions)
            }
            PivotFilterTarget::ColField(i) => {
                model.options.col_ext.get(i).map(|e| &e.item_captions)
            }
            PivotFilterTarget::PageFilter(_) => None,
        };
        if let Some(caps) = custom_captions
            && !caps.is_empty()
        {
            for it in &mut items {
                if let Some(c) = caps.get(&it.key).filter(|s| !s.is_empty()) {
                    it.label = c.clone();
                }
            }
        }
        let item_counts = self
            .source_sheet_index_of(&model)
            .map(|si| {
                sheetcore::formula::with_date_system(self.wb.date_system, || {
                    sheetcore::pivot_engine::distinct_field_item_counts(
                        self.wb.sheet(si),
                        Some(&self.wb.styles),
                        model.spec.source,
                        settings.col,
                        &settings.group,
                        100_000,
                    )
                })
            })
            .unwrap_or_default();
        let has_dates = settings.date_filter.is_some()
            || !matches!(target, PivotFilterTarget::PageFilter(_))
                && settings.group == GroupBy::None
                && self.source_sheet_index_of(&model).is_some_and(|si| {
                    sheetcore::pivot_engine::is_date_formatted_col(
                        self.wb.sheet(si),
                        &self.wb.styles,
                        model.spec.source,
                        settings.col,
                    )
                });
        let field_name = match target {
            PivotFilterTarget::RowField(i) => self.pivot_axis_field_display_name(&model, true, i),
            PivotFilterTarget::ColField(i) => self.pivot_axis_field_display_name(&model, false, i),
            PivotFilterTarget::PageFilter(_) => self.field_header_name(&model, settings.col),
        };
        Some(GridFilterField::new(
            target,
            field_name,
            settings,
            items,
            item_counts,
            has_dates.then_some(self.wb.date_system),
        ))
    }

    pub(crate) fn open_pivot_grid_filter(
        &mut self,
        pivot_id: u64,
        target: PivotFilterTarget,
        pos: Pos2,
    ) {
        self.open_pivot_grid_filter_mode(pivot_id, target, pos, 0);
    }

    /// Open pivot filter popup; `mode == 1` directly launches the Top 10 Filter dialog.
    pub(crate) fn open_pivot_grid_filter_mode(
        &mut self,
        pivot_id: u64,
        target: PivotFilterTarget,
        pos: Pos2,
        mode: u8,
    ) {
        let Some(pidx) = self.wb.pivots.iter().position(|p| p.id == pivot_id) else {
            return;
        };
        let Some(field) = self.grid_filter_field(pidx, target) else {
            return;
        };
        let model = &self.wb.pivots[pidx];
        let mut choices = Vec::new();
        if model.options.report_layout == ReportLayout::Compact {
            let (fields, target_for): (&[AxisField], fn(usize) -> PivotFilterTarget) = match target
            {
                PivotFilterTarget::RowField(_) => (&model.spec.rows, PivotFilterTarget::RowField),
                PivotFilterTarget::ColField(_) => (&model.spec.cols, PivotFilterTarget::ColField),
                PivotFilterTarget::PageFilter(_) => (&[], PivotFilterTarget::PageFilter),
            };
            if fields.len() > 1 {
                choices = fields
                    .iter()
                    .enumerate()
                    .map(|(i, _)| {
                        let is_row = matches!(target, PivotFilterTarget::RowField(_));
                        let name = self.pivot_axis_field_display_name(model, is_row, i);
                        (target_for(i), name)
                    })
                    .collect();
            }
        }
        let value_names = self
            .source_sheet_index_of(model)
            .map(|si| model.all_value_captions(self.wb.sheet(si)))
            .unwrap_or_default();
        let multiple_field_filters = model.options.multiple_field_filters;
        let active_dialog = if mode == 1 && !value_names.is_empty() {
            let tn = field
                .top_n
                .unwrap_or_else(|| TopNFilter::items(TopNKind::Top, 10, field.filter_value_idx));
            Some(PivotRuleDialog::TopN {
                kind: tn.kind,
                mode: tn.mode,
                threshold: tn.threshold.to_string(),
                value_idx: tn.value_idx.min(value_names.len() - 1),
                focus_first: true,
            })
        } else {
            None
        };
        let focus_search = active_dialog.is_none();
        let direct_dialog = active_dialog.is_some();
        self.pivot_ui.grid_filter = Some(PivotFilterPopupState {
            pivot_id,
            anchor_pos: pos,
            fields: vec![field],
            active: 0,
            choices,
            value_names,
            multiple_field_filters,
            open_submenu: None,
            submenu_anchor: Pos2::ZERO,
            date_period_open: false,
            date_period_anchor: Pos2::ZERO,
            active_dialog,
            direct_dialog,
            focus_search,
            popup_width: 0.0,
            popup_list_height: None,
        });
    }

    fn select_grid_filter_field(
        &mut self,
        st: &mut PivotFilterPopupState,
        pidx: usize,
        target: PivotFilterTarget,
    ) {
        st.open_submenu = None;
        st.date_period_open = false;
        st.active_dialog = None;
        if let Some(i) = st.fields.iter().position(|f| f.target == target) {
            st.active = i;
        } else if let Some(field) = self.grid_filter_field(pidx, target) {
            st.active = st.fields.len();
            st.fields.push(field);
        }
    }

    fn apply_grid_filters(
        &mut self,
        pidx: usize,
        st: &PivotFilterPopupState,
        quick_sort: Option<FieldSortMode>,
    ) {
        let mut changes = Vec::new();
        for field in &st.fields {
            let settings = if let Some(sort) = quick_sort {
                // Sorting acts on the live field only. Search and checkboxes remain drafts until OK.
                if field.target != st.active_field().target {
                    continue;
                }
                FieldFilterSettings { sort, ..field.original.clone() }
            } else {
                if !field.valid() {
                    return;
                }
                field.settings()
            };
            if settings == field.original {
                continue;
            }
            if FieldFilterSettings::read(&self.wb.pivots[pidx], field.target).as_ref()
                != Some(&field.original)
            {
                self.status = pick(
                    "透视表字段已更改，请重新打开筛选菜单",
                    "PivotTable fields changed; please reopen the filter menu",
                )
                .into();
                return;
            }
            changes.push((field.target, settings));
        }
        if changes.is_empty() || self.pivot_fields_edit_blocked(pidx) {
            return;
        }
        self.capture_pivot_undo_before();
        let model = &mut self.wb.pivots[pidx];
        model.ensure_ext_synced();
        for (target, settings) in changes {
            settings.write(model, target);
        }
        self.recompute_pivot_by_id(
            st.pivot_id,
            pick("更新透视表筛选与排序", "Update PivotTable Filter and Sort"),
            true,
        );
    }

    pub(crate) fn draw_pivot_grid_filter_popup(&mut self, ctx: &egui::Context) {
        let Some(mut st) = self.pivot_ui.grid_filter.take() else {
            return;
        };
        let Some(pidx) = self.wb.pivots.iter().position(|p| p.id == st.pivot_id) else {
            return;
        };
        if self.wb.pivots[pidx].target_sheet != self.sheet_idx || st.fields.is_empty() {
            return;
        }
        let en = is_en();
        let target = st.fields[st.active].target;
        let is_page = matches!(target, PivotFilterTarget::PageFilter(_));
        let bounds = ctx.screen_rect().shrink(4.0);
        let pal = theme::palette();
        let popup_id = egui::Id::new("pivot_grid_filter_popup");

        // 恢复会话级弹窗尺寸记忆
        if st.popup_width <= 0.0 {
            st.popup_width = ctx
                .data(|d| d.get_temp::<f32>(popup_id.with("w")))
                .unwrap_or(if en { 312.0 } else { 292.0 });
        }
        if st.popup_list_height.is_none() {
            st.popup_list_height = ctx.data(|d| d.get_temp::<f32>(popup_id.with("lh")));
        }

        let max_w = (bounds.width() - 8.0).clamp(220.0, 560.0);
        let min_w = 240.0_f32.min(max_w);
        let popup_w = st.popup_width.clamp(min_w, max_w);
        let default_list_h = if is_page {
            (bounds.height() - 180.0).clamp(110.0, 240.0)
        } else {
            (bounds.height() - 330.0).clamp(100.0, 210.0)
        };
        let max_list_h = (bounds.height() - 200.0).clamp(100.0, 440.0);
        let list_h = st
            .popup_list_height
            .unwrap_or(default_list_h)
            .clamp(96.0, max_list_h);

        let sub_width = (if en { 210.0_f32 } else { 174.0_f32 }).min(bounds.width());
        let parent_right = (st.anchor_pos.x.max(bounds.left()) + popup_w + 2.0).min(bounds.right());
        let opens_right = parent_right + 2.0 + sub_width <= bounds.right();

        let scroll_salt = match target {
            PivotFilterTarget::PageFilter(fi) => ("pgf_page_scroll", st.pivot_id, fi),
            PivotFilterTarget::RowField(fi) => ("pgf_row_scroll", st.pivot_id, fi),
            PivotFilterTarget::ColField(fi) => ("pgf_col_scroll", st.pivot_id, fi),
        };

        // 预先收集紧凑模式各字段的筛选活跃标记（用于字段选择器提示）
        let choice_filtered: Vec<bool> = st
            .choices
            .iter()
            .map(|(t, _)| {
                if let Some(f) = st.fields.iter().find(|f| f.target == *t) {
                    f.has_active_filter()
                } else {
                    match *t {
                        PivotFilterTarget::RowField(i) => self.wb.pivots[pidx]
                            .options
                            .row_ext
                            .get(i)
                            .is_some_and(AxisFieldExt::is_filtered),
                        PivotFilterTarget::ColField(i) => self.wb.pivots[pidx]
                            .options
                            .col_ext
                            .get(i)
                            .is_some_and(AxisFieldExt::is_filtered),
                        PivotFilterTarget::PageFilter(i) => self.wb.pivots[pidx]
                            .spec
                            .filters
                            .get(i)
                            .is_some_and(|f| !f.keep.is_empty()),
                    }
                }
            })
            .collect();

        let mut chosen = target;
        let mut confirm = false;
        let mut close = false;
        let mut is_resizing = false;
        let mut open_more_sort = false;
        let mut immediate_apply = false;
        let mut quick_sort = None;
        let child_popup_open = ctx.memory(|m| m.any_popup_open());
        let modal_open = st.active_dialog.is_some();

        let last_h = ctx
            .data(|d| d.get_temp::<f32>(popup_id.with("h")))
            .unwrap_or(if is_page { 330.0 } else { 440.0 });
        let clamped_pos = Pos2::new(
            st.anchor_pos.x.clamp(
                bounds.left(),
                (bounds.right() - popup_w - 4.0).max(bounds.left()),
            ),
            st.anchor_pos.y.clamp(
                bounds.top(),
                (bounds.bottom() - last_h - 4.0).max(bounds.top()),
            ),
        );

        let mut popup_area_rect = Rect::NOTHING;
        if !modal_open {
            let area = egui::Area::new(popup_id)
                .order(egui::Order::Foreground)
                .fixed_pos(clamped_pos)
                .constrain_to(bounds)
                .show(ctx, |ui| {
                ui_kit::popup_frame(ui.style())
                    .inner_margin(egui::Margin::symmetric(0, 6))
                    .show(ui, |ui| {
                        ui.set_width(popup_w);
                        ui.spacing_mut().item_spacing.y = 2.0;

                        // 1. 紧凑布局多字段切换条
                        if !st.choices.is_empty() {
                            ui.horizontal(|ui| {
                                ui.add_space(10.0);
                                ui.label(
                                    egui::RichText::new(pick("选择字段", "Select field"))
                                        .size(11.5)
                                        .color(pal.text_weak),
                                );
                                let current = st
                                    .choices
                                    .iter()
                                    .find(|(t, _)| *t == target)
                                    .map(|(_, n)| n.as_str())
                                    .unwrap_or("");
                                let cb_w = (popup_w - 86.0).clamp(120.0, 360.0);
                                ui_kit::combo_box_custom(
                                    ui,
                                    "pivot_filter_field",
                                    current,
                                    cb_w,
                                    |ui, close_cb| {
                                        for ((t, name), &flt) in
                                            st.choices.iter().zip(&choice_filtered)
                                        {
                                            let display = if flt {
                                                format!("{name}  ●")
                                            } else {
                                                name.clone()
                                            };
                                            if ui_kit::combo_option_row(
                                                ui,
                                                &display,
                                                chosen == *t,
                                                (cb_w - 12.0).max(110.0),
                                            )
                                            .clicked()
                                            {
                                                chosen = *t;
                                                *close_cb = true;
                                            }
                                        }
                                    },
                                );
                            });
                            menu_separator(ui);
                        }

                        let field = &mut st.fields[st.active];
                        let has_values = !st.value_names.is_empty();
                        let has_dates = field.date_system.is_some();
                        let sub_arrow = Some(if opens_right {
                            egui::Direction::LeftToRight
                        } else {
                            egui::Direction::RightToLeft
                        });

                        // 2. 顶部排序菜单（WPS 对齐：升序 / 降序 / 其他排序选项…）
                        if !is_page {
                            let asc_lbl = if en {
                                if has_dates {
                                    "Sort Oldest to Newest"
                                } else {
                                    "Sort A to Z"
                                }
                            } else {
                                "升序(S)"
                            };
                            let desc_lbl = if en {
                                if has_dates {
                                    "Sort Newest to Oldest"
                                } else {
                                    "Sort Z to A"
                                }
                            } else {
                                "降序(O)"
                            };
                            let r_asc = menu_row(
                                ui,
                                asc_lbl,
                                true,
                                Some(Icon::SortAsc),
                                field.sort == FieldSortMode::PinyinAsc,
                                None,
                                None,
                                false,
                            );
                            if r_asc.hovered() {
                                st.open_submenu = None;
                                st.date_period_open = false;
                            }
                            if r_asc.clicked() {
                                quick_sort = Some(FieldSortMode::PinyinAsc);
                            }

                            let r_desc = menu_row(
                                ui,
                                desc_lbl,
                                true,
                                Some(Icon::SortDesc),
                                field.sort == FieldSortMode::PinyinDesc,
                                None,
                                None,
                                false,
                            );
                            if r_desc.hovered() {
                                st.open_submenu = None;
                                st.date_period_open = false;
                            }
                            if r_desc.clicked() {
                                quick_sort = Some(FieldSortMode::PinyinDesc);
                            }

                            let sort_badge = match field.sort {
                                FieldSortMode::ValueDesc(_) => Some(pick("按值 ↓", "By Value ↓")),
                                FieldSortMode::ValueAsc(_) => Some(pick("按值 ↑", "By Value ↑")),
                                FieldSortMode::Manual => Some(pick("手动", "Manual")),
                                FieldSortMode::Source => Some(pick("源序", "Source")),
                                _ => None,
                            };
                            let r_more = menu_row(
                                ui,
                                pick("其他排序选项(M)…", "More Sort Options…"),
                                true,
                                Some(Icon::SortDialog),
                                sort_badge.is_some(),
                                sort_badge,
                                None,
                                false,
                            );
                            if r_more.hovered() {
                                st.open_submenu = None;
                                st.date_period_open = false;
                            }
                            if r_more.clicked() {
                                open_more_sort = true;
                            }
                            menu_separator(ui);
                        }

                        // 3. 清空条件 + 标签筛选 / 日期筛选 / 值筛选 二级菜单
                        let has_flt = field.has_active_filter();
                        let clear_lbl = pick("清空条件(C)", "Clear Filter");
                        let clear_tip = if en {
                            format!("Clear all filters from \"{}\"", field.field_name)
                        } else {
                            format!("从「{}」中清除全部筛选条件", field.field_name)
                        };
                        let r_clear = menu_row(
                            ui,
                            clear_lbl,
                            has_flt,
                            Some(Icon::Eraser),
                            false,
                            None,
                            None,
                            false,
                        )
                        .on_hover_text(clear_tip);
                        if r_clear.hovered() {
                            st.open_submenu = None;
                            st.date_period_open = false;
                        }
                        if has_flt && r_clear.clicked() {
                            field.clear_field_filter();
                            immediate_apply = true;
                        }

                        if !is_page {
                            if has_dates {
                                let df_active = field.date.as_ref().and_then(DateDraft::value).is_some();
                                let r_date = menu_row(
                                    ui,
                                    pick("日期筛选(F)", "Date Filters"),
                                    true,
                                    Some(Icon::Filter),
                                    df_active,
                                    df_active.then_some(pick("已启用", "Active")),
                                    sub_arrow,
                                    st.open_submenu == Some(PivotFilterSubmenu::Date),
                                );
                                if r_date.hovered() || r_date.clicked() {
                                    st.open_submenu = Some(PivotFilterSubmenu::Date);
                                    st.submenu_anchor = r_date.rect.right_top();
                                }
                            }

                            let lf_active = field.label_filter.is_some();
                            let r_lbl = menu_row(
                                ui,
                                pick("标签筛选(L)", "Label Filters"),
                                true,
                                Some(Icon::Filter),
                                lf_active,
                                lf_active.then_some(pick("已启用", "Active")),
                                sub_arrow,
                                st.open_submenu == Some(PivotFilterSubmenu::Label),
                            );
                            if r_lbl.hovered() || r_lbl.clicked() {
                                st.open_submenu = Some(PivotFilterSubmenu::Label);
                                st.submenu_anchor = r_lbl.rect.right_top();
                                st.date_period_open = false;
                            }

                            let vf_active = field.value_filter.is_some() || field.top_n.is_some();
                            let r_val = menu_row(
                                ui,
                                pick("值筛选(V)", "Value Filters"),
                                has_values,
                                Some(Icon::Sum),
                                vf_active,
                                vf_active.then_some(pick("已启用", "Active")),
                                sub_arrow,
                                st.open_submenu == Some(PivotFilterSubmenu::Value),
                            );
                            if has_values && (r_val.hovered() || r_val.clicked()) {
                                st.open_submenu = Some(PivotFilterSubmenu::Value);
                                st.submenu_anchor = r_val.rect.right_top();
                                st.date_period_open = false;
                            }

                            // 4. 活跃规则条件胶囊（点击直接编辑，点 × 单项清除 — 超越 WPS！）
                            let active_date = field.date.as_ref().and_then(DateDraft::value);
                            match draw_active_rule_pills(
                                ui,
                                field.sort,
                                field.label_filter.as_ref(),
                                active_date,
                                field.date_system,
                                field.value_filter.as_ref(),
                                field.top_n,
                                &st.value_names,
                            ) {
                                PillAction::None => {}
                                PillAction::OpenMoreSort => {
                                    open_more_sort = true;
                                }
                                PillAction::EditLabel => {
                                    let (op, inv, v1, v2) = field
                                        .label_filter
                                        .as_ref()
                                        .map(|p| {
                                            (
                                                p.rule.op,
                                                p.inverted,
                                                p.rule.val.clone(),
                                                p.rule.val2.clone().unwrap_or_default(),
                                            )
                                        })
                                        .unwrap_or((CmpOp::Contains, false, String::new(), String::new()));
                                    st.open_submenu = None;
                                    st.active_dialog = Some(PivotRuleDialog::Label {
                                        op,
                                        inverted: inv,
                                        val1: v1,
                                        val2: v2,
                                        focus_first: true,
                                    });
                                }
                                PillAction::ClearLabel => {
                                    field.label_filter = None;
                                }
                                PillAction::EditDate => {
                                    let sys = field.date_system.unwrap_or(self.wb.date_system);
                                    if let Some(df) = active_date {
                                        if df.kind.operands() > 0 {
                                            st.open_submenu = None;
                                            st.active_dialog = Some(PivotRuleDialog::Date {
                                                kind: df.kind,
                                                first: df
                                                    .first
                                                    .map(|n| format_input(sys, n))
                                                    .unwrap_or_default(),
                                                last: df
                                                    .last
                                                    .map(|n| format_input(sys, n))
                                                    .unwrap_or_default(),
                                                focus_first: true,
                                            });
                                        } else {
                                            st.open_submenu = Some(PivotFilterSubmenu::Date);
                                        }
                                    }
                                }
                                PillAction::ClearDate => {
                                    field.set_date_filter(None);
                                }
                                PillAction::EditValue => {
                                    let (vi, op, inv, v1, v2) = field
                                        .value_filter
                                        .as_ref()
                                        .map(|(i, p)| {
                                            (
                                                *i,
                                                p.rule.op,
                                                p.inverted,
                                                p.rule.val.clone(),
                                                p.rule.val2.clone().unwrap_or_default(),
                                            )
                                        })
                                        .unwrap_or((
                                            field.filter_value_idx,
                                            CmpOp::Gt,
                                            false,
                                            String::new(),
                                            String::new(),
                                        ));
                                    st.open_submenu = None;
                                    st.active_dialog = Some(PivotRuleDialog::Value {
                                        value_idx: vi,
                                        op,
                                        inverted: inv,
                                        val1: v1,
                                        val2: v2,
                                        focus_first: true,
                                    });
                                }
                                PillAction::ClearValue => {
                                    field.value_filter = None;
                                }
                                PillAction::EditTopN => {
                                    let tn = field.top_n.unwrap_or_else(|| {
                                        TopNFilter::items(TopNKind::Top, 10, field.filter_value_idx)
                                    });
                                    st.open_submenu = None;
                                    st.active_dialog = Some(PivotRuleDialog::TopN {
                                        kind: tn.kind,
                                        mode: tn.mode,
                                        threshold: tn.threshold.to_string(),
                                        value_idx: tn.value_idx,
                                        focus_first: true,
                                    });
                                }
                                PillAction::ClearTopN => {
                                    field.top_n = None;
                                }
                            }
                        }

                        menu_separator(ui);

                        // 5. 页筛选「选择多项」 / 日期层级切换
                        if is_page {
                            ui.horizontal(|ui| {
                                ui.add_space(8.0);
                                if ui
                                    .checkbox(
                                        &mut field.page_multiple,
                                        pick("选择多项", "Select Multiple Items"),
                                    )
                                    .changed()
                                    && !field.page_multiple
                                    && field.selected.len() != 1
                                {
                                    field.selected =
                                        field.items.iter().map(|it| it.key.clone()).collect();
                                    field.mark_selection_changed();
                                }
                            });
                        } else if let Some(ds) = field.date_system
                            && field.items.iter().any(|it| item_date_ymd(it, ds).is_some())
                        {
                            draw_date_view_toggle(ui, &mut field.date_tree_mode);
                        }

                        // 6. 搜索与项目列表
                        let was_searching = !field.search.trim().is_empty();
                        let rev_before = field.selection_rev;
                        let allow_enter = !modal_open && !child_popup_open;
                        let enter_confirm = if is_page && !field.page_multiple {
                            field.draw_single_page_items(
                                ui,
                                popup_w,
                                list_h,
                                scroll_salt,
                                &mut st.focus_search,
                                allow_enter,
                            )
                        } else if !is_page
                            && field.date_tree_mode
                            && let Some(ds) = field.date_system
                        {
                            let (rendered, ent) = field.draw_date_tree_items(
                                ui,
                                popup_w,
                                list_h,
                                scroll_salt,
                                ds,
                                &mut st.focus_search,
                                allow_enter,
                            );
                            if rendered {
                                ent
                            } else {
                                field.draw_flat_checklist(
                                    ui,
                                    popup_w,
                                    list_h,
                                    scroll_salt,
                                    &mut st.focus_search,
                                    allow_enter,
                                )
                            }
                        } else {
                            field.draw_flat_checklist(
                                ui,
                                popup_w,
                                list_h,
                                scroll_salt,
                                &mut st.focus_search,
                                allow_enter,
                            )
                        };

                        let is_searching = !field.search.trim().is_empty();
                        if !was_searching && is_searching {
                            field.pre_search_selected = Some(field.selected.clone());
                            st.open_submenu = None;
                            st.date_period_open = false;
                        } else if was_searching && !is_searching {
                            field.pre_search_selected = None;
                            field.append_search = false;
                        }
                        if field.selection_rev != rev_before {
                            st.open_submenu = None;
                            st.date_period_open = false;
                        }
                        if is_searching && (!is_page || field.page_multiple) {
                            ui.horizontal(|ui| {
                                ui.add_space(8.0);
                                ui.checkbox(
                                    &mut field.append_search,
                                    pick(
                                        "将当前所选内容添加到筛选器",
                                        "Add current selection to filter",
                                    ),
                                )
                                .on_hover_text(pick(
                                    "勾选后保留已选项目并将当前搜索匹配项合并到筛选结果",
                                    "Keep existing selections and merge current search matches",
                                ));
                            });
                        }

                        // 7. 底部状态摘要 + 确定/取消
                        ui.add_space(2.0);
                        menu_separator(ui);
                        let eff_count = field.effective_selected().len();
                        let total_items = field.items.len();
                        let valid = st.fields.iter().all(GridFilterField::valid);
                        if enter_confirm && valid {
                            confirm = true;
                        }
                        ui.horizontal(|ui| {
                            ui.add_space(8.0);
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.add_space(8.0);
                                if ui_kit::secondary_button(ui, pick("取消", "Cancel")).clicked() {
                                    close = true;
                                }
                                let ok = ui.add_enabled_ui(valid, |ui| {
                                    ui_kit::primary_button(ui, pick("确定", "OK"))
                                });
                                if ok.inner.clicked() {
                                    confirm = true;
                                }
                                if !valid {
                                    ok.response.on_disabled_hover_text(pick(
                                        "至少勾选一项并填写完整条件",
                                        "Select at least one item and enter valid criteria",
                                    ));
                                }
                                ui.with_layout(
                                    egui::Layout::left_to_right(egui::Align::Center),
                                    |ui| {
                                        let (summary, col) = if eff_count == 0 && total_items > 0 {
                                            (pick("至少勾选 1 项", "Select ≥ 1 item").to_owned(), pal.err_fg)
                                        } else if eff_count == total_items {
                                            if en {
                                                (format!("{total_items} items"), pal.text_weak)
                                            } else {
                                                (format!("共 {total_items} 项"), pal.text_weak)
                                            }
                                        } else if en {
                                            (format!("{eff_count}/{total_items} selected"), pal.accent)
                                        } else {
                                            (format!("已选 {eff_count}/{total_items}"), pal.accent)
                                        };
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(summary)
                                                    .size(11.0)
                                                    .color(col),
                                            )
                                            .truncate(),
                                        );
                                    },
                                );
                            });
                        });

                        // 8. 右边 / 底边 / 右下角拖拽缩放手柄（长标签不截断，超越 WPS）
                        let popup_rect = ui.min_rect();
                        let right_grip = Rect::from_min_max(
                            Pos2::new(popup_rect.right() - 5.0, popup_rect.top() + 8.0),
                            Pos2::new(popup_rect.right() + 2.0, popup_rect.bottom() - 12.0),
                        );
                        let bottom_grip = Rect::from_min_max(
                            Pos2::new(popup_rect.left() + 8.0, popup_rect.bottom() - 4.0),
                            Pos2::new(popup_rect.right() - 12.0, popup_rect.bottom() + 4.0),
                        );
                        let corner_grip = Rect::from_min_max(
                            Pos2::new(popup_rect.right() - 12.0, popup_rect.bottom() - 12.0),
                            Pos2::new(popup_rect.right() + 2.0, popup_rect.bottom() + 4.0),
                        );
                        let r_resp = ui.interact(
                            right_grip,
                            ui.id().with("pflt_resize_r"),
                            Sense::drag(),
                        );
                        if r_resp.hovered() || r_resp.dragged() {
                            ctx.set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
                        }
                        if r_resp.dragged() {
                            is_resizing = true;
                            st.popup_width = (popup_w + r_resp.drag_delta().x).clamp(min_w, max_w);
                        } else if r_resp.drag_stopped() {
                            is_resizing = true;
                        }
                        let b_resp = ui.interact(
                            bottom_grip,
                            ui.id().with("pflt_resize_b"),
                            Sense::drag(),
                        );
                        if b_resp.hovered() || b_resp.dragged() {
                            ctx.set_cursor_icon(egui::CursorIcon::ResizeVertical);
                        }
                        if b_resp.dragged() {
                            is_resizing = true;
                            st.popup_list_height =
                                Some((list_h + b_resp.drag_delta().y).clamp(96.0, max_list_h));
                        } else if b_resp.drag_stopped() {
                            is_resizing = true;
                        }
                        let c_resp = ui.interact(
                            corner_grip,
                            ui.id().with("pflt_resize_c"),
                            Sense::drag(),
                        );
                        if c_resp.hovered() || c_resp.dragged() {
                            ctx.set_cursor_icon(egui::CursorIcon::ResizeNwSe);
                        }
                        if c_resp.dragged() {
                            is_resizing = true;
                            let d = c_resp.drag_delta();
                            st.popup_width = (popup_w + d.x).clamp(min_w, max_w);
                            st.popup_list_height =
                                Some((list_h + d.y).clamp(96.0, max_list_h));
                        } else if c_resp.drag_stopped() {
                            is_resizing = true;
                        }
                        let gs = Stroke::new(1.0_f32, pal.text_muted);
                        ui.painter().line_segment(
                            [
                                Pos2::new(popup_rect.right() - 8.0, popup_rect.bottom() - 1.0),
                                Pos2::new(popup_rect.right() - 1.0, popup_rect.bottom() - 8.0),
                            ],
                            gs,
                        );
                        ui.painter().line_segment(
                            [
                                Pos2::new(popup_rect.right() - 4.5, popup_rect.bottom() - 1.0),
                                Pos2::new(popup_rect.right() - 1.0, popup_rect.bottom() - 4.5),
                            ],
                            gs,
                        );
                    });
            });
            popup_area_rect = area.response.rect;

            // 记忆弹窗宽高
            ctx.data_mut(|d| {
                d.insert_temp(popup_id.with("h"), popup_area_rect.height());
                d.insert_temp(popup_id.with("w"), st.popup_width);
                if let Some(lh) = st.popup_list_height {
                    d.insert_temp(popup_id.with("lh"), lh);
                }
            });
        }

        // 9. 级联二级子菜单（标签筛选 / 日期筛选 / 值筛选）
        let mut sub_rect = Rect::NOTHING;
        let mut sub2_rect = Rect::NOTHING;
        if let Some(sub_kind) = st.open_submenu
            && !is_page
            && !modal_open
        {
            let parent = popup_area_rect;
            let sx = if opens_right {
                parent.right() + 2.0
            } else {
                (parent.left() - 2.0 - sub_width).max(bounds.left())
            };
            let sub_id = egui::Id::new("pivot_grid_filter_submenu");
            let est_sub_h = match sub_kind {
                PivotFilterSubmenu::Label => 385.0_f32,
                PivotFilterSubmenu::Value => 270.0_f32,
                PivotFilterSubmenu::Date => 680.0_f32,
            }
            .min((bounds.height() - 8.0).max(120.0));
            let sy = st
                .submenu_anchor
                .y
                .clamp(bounds.top(), (bounds.bottom() - est_sub_h).max(bounds.top()));
            let sub_max_scroll_h = (bounds.bottom() - sy - 12.0).max(120.0);
            let sub_area = egui::Area::new(sub_id)
                .order(egui::Order::Foreground)
                .fixed_pos(Pos2::new(sx, sy))
                .constrain_to(bounds)
                .show(ctx, |ui| {
                    ui_kit::popup_frame(ui.style())
                        .inner_margin(egui::Margin::symmetric(0, 4))
                        .show(ui, |ui| {
                            ui.set_width((sub_width - 4.0).max(120.0));
                            ui.spacing_mut().item_spacing.y = 0.0;
                            egui::ScrollArea::vertical()
                                .id_salt("pivot_filter_sub_scroll")
                                .min_scrolled_height(sub_max_scroll_h)
                                .max_height(sub_max_scroll_h)
                                .auto_shrink([false, true])
                                .show(ui, |ui| {
                                    let field = &mut st.fields[st.active];
                                    match sub_kind {
                                        PivotFilterSubmenu::Label => {
                                            let cur = field
                                                .label_filter
                                                .as_ref()
                                                .map(|p| (p.rule.op, p.inverted));
                                            for (gi, grp) in LABEL_MENU_GROUPS.iter().enumerate() {
                                                if gi > 0 {
                                                    menu_separator(ui);
                                                }
                                                for &(op, inv) in *grp {
                                                    let lbl =
                                                        format!("{}…", operator_label(op, inv, en));
                                                    if menu_row(
                                                        ui,
                                                        &lbl,
                                                        true,
                                                        None,
                                                        cur == Some((op, inv)),
                                                        None,
                                                        None,
                                                        false,
                                                    )
                                                    .clicked()
                                                    {
                                                        let (v1, v2) = field
                                                            .label_filter
                                                            .as_ref()
                                                            .filter(|p| {
                                                                p.rule.op == op && p.inverted == inv
                                                            })
                                                            .map(|p| {
                                                                (
                                                                    p.rule.val.clone(),
                                                                    p.rule
                                                                        .val2
                                                                        .clone()
                                                                        .unwrap_or_default(),
                                                                )
                                                            })
                                                            .unwrap_or_default();
                                                        st.open_submenu = None;
                                                        st.active_dialog =
                                                            Some(PivotRuleDialog::Label {
                                                                op,
                                                                inverted: inv,
                                                                val1: v1,
                                                                val2: v2,
                                                                focus_first: true,
                                                            });
                                                    }
                                                }
                                            }
                                            if field.label_filter.is_some() {
                                                menu_separator(ui);
                                                if menu_row(
                                                    ui,
                                                    pick("清除标签筛选", "Clear Label Filter"),
                                                    true,
                                                    Some(Icon::Eraser),
                                                    false,
                                                    None,
                                                    None,
                                                    false,
                                                )
                                                .clicked()
                                                {
                                                    field.label_filter = None;
                                                    st.open_submenu = None;
                                                    immediate_apply = true;
                                                }
                                            }
                                        }
                                        PivotFilterSubmenu::Value => {
                                            let cur = field
                                                .value_filter
                                                .as_ref()
                                                .map(|(_, p)| (p.rule.op, p.inverted));
                                            for (gi, grp) in VALUE_MENU_GROUPS.iter().enumerate() {
                                                if gi > 0 {
                                                    menu_separator(ui);
                                                }
                                                for &(op, inv) in *grp {
                                                    let lbl =
                                                        format!("{}…", operator_label(op, inv, en));
                                                    if menu_row(
                                                        ui,
                                                        &lbl,
                                                        true,
                                                        None,
                                                        cur == Some((op, inv)),
                                                        None,
                                                        None,
                                                        false,
                                                    )
                                                    .clicked()
                                                    {
                                                        let (vi, v1, v2) = field
                                                            .value_filter
                                                            .as_ref()
                                                            .filter(|(_, p)| {
                                                                p.rule.op == op && p.inverted == inv
                                                            })
                                                            .map(|(i, p)| {
                                                                (
                                                                    *i,
                                                                    p.rule.val.clone(),
                                                                    p.rule
                                                                        .val2
                                                                        .clone()
                                                                        .unwrap_or_default(),
                                                                )
                                                            })
                                                            .unwrap_or((
                                                                field.filter_value_idx,
                                                                String::new(),
                                                                String::new(),
                                                            ));
                                                        st.open_submenu = None;
                                                        st.active_dialog =
                                                            Some(PivotRuleDialog::Value {
                                                                value_idx: vi,
                                                                op,
                                                                inverted: inv,
                                                                val1: v1,
                                                                val2: v2,
                                                                focus_first: true,
                                                            });
                                                    }
                                                }
                                            }
                                            menu_separator(ui);
                                            if menu_row(
                                                ui,
                                                pick("前 10 项…", "Top 10…"),
                                                true,
                                                None,
                                                field.top_n.is_some(),
                                                None,
                                                None,
                                                false,
                                            )
                                            .clicked()
                                            {
                                                let tn = field.top_n.unwrap_or_else(|| {
                                                    TopNFilter::items(
                                                        TopNKind::Top,
                                                        10,
                                                        field.filter_value_idx,
                                                    )
                                                });
                                                st.open_submenu = None;
                                                st.active_dialog = Some(PivotRuleDialog::TopN {
                                                    kind: tn.kind,
                                                    mode: tn.mode,
                                                    threshold: tn.threshold.to_string(),
                                                    value_idx: tn.value_idx,
                                                    focus_first: true,
                                                });
                                            }
                                            if field.value_filter.is_some()
                                                || field.top_n.is_some()
                                            {
                                                menu_separator(ui);
                                                if menu_row(
                                                    ui,
                                                    pick("清除值筛选", "Clear Value Filter"),
                                                    true,
                                                    Some(Icon::Eraser),
                                                    false,
                                                    None,
                                                    None,
                                                    false,
                                                )
                                                .clicked()
                                                {
                                                    field.value_filter = None;
                                                    field.top_n = None;
                                                    st.open_submenu = None;
                                                    immediate_apply = true;
                                                }
                                            }
                                        }
                                        PivotFilterSubmenu::Date => {
                                            if let Some(draft) = &field.date {
                                                match draft.draw_submenu(
                                                    ui,
                                                    opens_right,
                                                    &mut st.date_period_open,
                                                    &mut st.date_period_anchor,
                                                ) {
                                                    DateSubmenuAction::None => {}
                                                    DateSubmenuAction::OpenDialog(k) => {
                                                        let sys = field
                                                            .date_system
                                                            .unwrap_or(self.wb.date_system);
                                                        let prev = draft.value();
                                                        let (f1, f2) = prev
                                                            .filter(|d| d.kind == k)
                                                            .map(|d| {
                                                                (
                                                                    d.first
                                                                        .map(|n| {
                                                                            format_input(sys, n)
                                                                        })
                                                                        .unwrap_or_default(),
                                                                    d.last
                                                                        .map(|n| {
                                                                            format_input(sys, n)
                                                                        })
                                                                        .unwrap_or_default(),
                                                                )
                                                            })
                                                            .unwrap_or_default();
                                                        st.open_submenu = None;
                                                        st.date_period_open = false;
                                                        st.active_dialog =
                                                            Some(PivotRuleDialog::Date {
                                                                kind: k,
                                                                first: f1,
                                                                last: f2,
                                                                focus_first: true,
                                                            });
                                                    }
                                                    DateSubmenuAction::ApplyImmediate(df) => {
                                                        if !st.multiple_field_filters {
                                                            field.label_filter = None;
                                                            field.value_filter = None;
                                                            field.top_n = None;
                                                        }
                                                        field.set_date_filter(Some(df));
                                                        st.open_submenu = None;
                                                        st.date_period_open = false;
                                                        immediate_apply = true;
                                                    }
                                                    DateSubmenuAction::Clear => {
                                                        field.set_date_filter(None);
                                                        st.open_submenu = None;
                                                        st.date_period_open = false;
                                                        immediate_apply = true;
                                                    }
                                                }
                                            }
                                        }
                                    }
                                });
                        });
                });
            sub_rect = sub_area.response.rect;

            // 日期「此期间内的所有日期」三级飞出子菜单
            if sub_kind == PivotFilterSubmenu::Date && st.date_period_open {
                let sub2_id = egui::Id::new("pivot_grid_filter_sub2");
                let p_w = if en { 142.0_f32 } else { 132.0_f32 };
                let p_opens_right = sub_rect.right() + 2.0 + p_w <= bounds.right();
                let px = if p_opens_right {
                    sub_rect.right() + 2.0
                } else {
                    (sub_rect.left() - 2.0 - p_w).max(bounds.left())
                };
                let est_sub2_h = 415.0_f32.min((bounds.height() - 8.0).max(120.0));
                let py = st
                    .date_period_anchor
                    .y
                    .clamp(bounds.top(), (bounds.bottom() - est_sub2_h).max(bounds.top()));
                let sub2_max_scroll_h = (bounds.bottom() - py - 12.0).max(120.0);
                let sub2 = egui::Area::new(sub2_id)
                    .order(egui::Order::Foreground)
                    .fixed_pos(Pos2::new(px, py))
                    .constrain_to(bounds)
                    .show(ctx, |ui| {
                        ui_kit::popup_frame(ui.style())
                            .inner_margin(egui::Margin::symmetric(0, 4))
                            .show(ui, |ui| {
                                ui.set_width(p_w);
                                ui.spacing_mut().item_spacing.y = 0.0;
                                egui::ScrollArea::vertical()
                                    .id_salt("pivot_filter_sub2_scroll")
                                    .min_scrolled_height(sub2_max_scroll_h)
                                    .max_height(sub2_max_scroll_h)
                                    .auto_shrink([false, true])
                                    .show(ui, |ui| {
                                        let field = &mut st.fields[st.active];
                                        if let Some(draft) = &field.date
                                            && let DateSubmenuAction::ApplyImmediate(df) =
                                                draft.draw_period_submenu(ui)
                                        {
                                            if !st.multiple_field_filters {
                                                field.label_filter = None;
                                                field.value_filter = None;
                                                field.top_n = None;
                                            }
                                            field.set_date_filter(Some(df));
                                            st.open_submenu = None;
                                            st.date_period_open = false;
                                            immediate_apply = true;
                                        }
                                    });
                            });
                    });
                sub2_rect = sub2.response.rect;
            }
        }

        // 10. 专用条件筛选模态对话框（标签筛选 / 值筛选 / 前10项 / 日期筛选）
        if let Some(mut dlg) = st.active_dialog.take() {
            let field = &mut st.fields[st.active];
            let has_existing = match dlg {
                PivotRuleDialog::Label { .. } => field.label_filter.is_some(),
                PivotRuleDialog::Value { .. } => field.value_filter.is_some(),
                PivotRuleDialog::TopN { .. } => field.top_n.is_some(),
                PivotRuleDialog::Date { .. } => {
                    field.date.as_ref().and_then(DateDraft::value).is_some()
                }
            };
            match draw_rule_dialog(
                ctx,
                &mut dlg,
                &field.field_name,
                &field.items,
                &st.value_names,
                field.date_system,
                has_existing,
            ) {
                RuleDialogOutcome::KeepOpen => {
                    st.active_dialog = Some(dlg);
                }
                RuleDialogOutcome::Cancelled => {
                    if st.direct_dialog {
                        close = true;
                    }
                }
                RuleDialogOutcome::ClearRule => {
                    match dlg {
                        PivotRuleDialog::Label { .. } => field.label_filter = None,
                        PivotRuleDialog::Value { .. } => field.value_filter = None,
                        PivotRuleDialog::TopN { .. } => field.top_n = None,
                        PivotRuleDialog::Date { .. } => field.set_date_filter(None),
                    }
                    immediate_apply = true;
                }
                RuleDialogOutcome::ApplyLabel(pred) => {
                    if !st.multiple_field_filters {
                        field.set_date_filter(None);
                        field.value_filter = None;
                        field.top_n = None;
                    }
                    field.label_filter = Some(pred);
                    immediate_apply = true;
                }
                RuleDialogOutcome::ApplyValue(vi, pred) => {
                    if !st.multiple_field_filters {
                        field.label_filter = None;
                        field.set_date_filter(None);
                    }
                    field.filter_value_idx = vi;
                    field.value_filter = Some((vi, pred));
                    field.top_n = None;
                    immediate_apply = true;
                }
                RuleDialogOutcome::ApplyTopN(tn) => {
                    if !st.multiple_field_filters {
                        field.label_filter = None;
                        field.set_date_filter(None);
                    }
                    field.filter_value_idx = tn.value_idx;
                    field.top_n_input = tn.threshold.to_string();
                    field.top_n = Some(tn);
                    field.value_filter = None;
                    immediate_apply = true;
                }
                RuleDialogOutcome::ApplyDate(df) => {
                    if !st.multiple_field_filters {
                        field.label_filter = None;
                        field.value_filter = None;
                        field.top_n = None;
                    }
                    field.set_date_filter(Some(df));
                    immediate_apply = true;
                }
            }
        }

        // 11. 键盘 Esc 逐层关闭与外部点击关闭
        if !child_popup_open && !is_resizing {
            if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
                if st.active_dialog.is_some() {
                    st.active_dialog = None;
                    if st.direct_dialog {
                        close = true;
                    }
                } else if st.date_period_open {
                    st.date_period_open = false;
                } else if st.open_submenu.is_some() {
                    st.open_submenu = None;
                } else {
                    close = true;
                }
            }
            if st.active_dialog.is_none()
                && !modal_open
                && ctx.input(|i| {
                    i.pointer.primary_pressed()
                        && i.pointer.interact_pos().is_some_and(|p| {
                            !popup_area_rect.contains(p)
                                && !sub_rect.contains(p)
                                && !sub2_rect.contains(p)
                        })
                })
            {
                self.pivot_ui.grid_filter_closed_pass = ctx.cumulative_pass_nr();
                close = true;
            }
        }

        if open_more_sort {
            match target {
                PivotFilterTarget::RowField(fi) => {
                    self.pivot_open_more_sort_dialog_for_target(st.pivot_id, true, fi);
                }
                PivotFilterTarget::ColField(fi) => {
                    self.pivot_open_more_sort_dialog_for_target(st.pivot_id, false, fi);
                }
                PivotFilterTarget::PageFilter(_) => {}
            }
            return;
        }
        if close {
            return;
        }
        if confirm || immediate_apply || quick_sort.is_some() {
            self.apply_grid_filters(pidx, &st, quick_sort);
        } else {
            if chosen != target {
                self.select_grid_filter_field(&mut st, pidx, chosen);
            }
            self.pivot_ui.grid_filter = Some(st);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_env::TestEnv;

    #[test]
    fn rank_units_validate_input_and_restore_the_measure_and_threshold() {
        let mut field = GridFilterField::new(
            PivotFilterTarget::RowField(0),
            "地区".into(),
            FieldFilterSettings {
                page_multiple: false,
                col: 0,
                group: GroupBy::None,
                items: Vec::new(),
                sort: FieldSortMode::PinyinAsc,
                top_n: Some(TopNFilter::items(TopNKind::Bottom, 2, 1)),
                label_filter: None,
                value_filter: None,
                date_filter: None,
            },
            vec![DistinctFieldItem {
                key: "东".into(),
                label: "东".into(),
            }],
            HashMap::new(),
            None,
        );
        field.top_n.as_mut().unwrap().mode = TopNMode::Percent;
        field.top_n_input = "100.5".into();
        assert!(!field.valid());
        field.top_n_input = "25.5".into();
        assert!(field.valid());
        let rank = field.settings().top_n.unwrap();
        assert_eq!(
            (rank.kind, rank.mode, rank.threshold, rank.value_idx),
            (TopNKind::Bottom, TopNMode::Percent, 25.5, 1)
        );
        field.top_n.as_mut().unwrap().mode = TopNMode::Sum;
        field.top_n_input = "125.75".into();
        assert!(field.valid());
        assert_eq!(field.settings().top_n.unwrap().threshold, 125.75);
    }

    #[test]
    fn mixed_caption_selections_in_grid_sidebar_and_slicer_keep_distinct_members() {
        let n = sheetcore::pivot::member_key(&Value::Number(1.), &GroupBy::None);
        let s = sheetcore::pivot::member_key(&Value::Text("1".into()), &GroupBy::None);
        assert_ne!(n, s);
        let items = vec![
            DistinctFieldItem {
                key: n.clone(),
                label: "1".into(),
            },
            DistinctFieldItem {
                key: s.clone(),
                label: "1".into(),
            },
            DistinctFieldItem {
                key: "Tea".into(),
                label: "Tea".into(),
            },
        ];
        let legacy = ["1".to_owned()];
        assert_eq!(
            selected_member_keys(&items, &legacy, true),
            HashSet::from([n.clone(), s.clone()])
        );
        assert_eq!(
            selected_member_keys(&items, &legacy, false),
            HashSet::from(["Tea".to_owned()])
        );
        assert_eq!(
            selected_member_keys(&items, std::slice::from_ref(&s), true),
            HashSet::from([s.clone()])
        );
        let selected = HashSet::from(["1"]);
        assert_eq!(
            slicer_click_selection(&items, &selected, &n, true),
            vec![s.clone()]
        );
        assert_eq!(
            slicer_click_selection(&items, &selected, &n, false),
            vec![n.clone()]
        );
        assert!(slicer_click_selection(&items, &HashSet::from([s.as_str()]), &s, false).is_empty());
        assert!(slicer_click_selection(&items, &selected, "Tea", true).is_empty());
    }

    #[test]
    fn expanding_one_legacy_collapsed_caption_preserves_its_typed_sibling() {
        let _env = TestEnv::new("typed-member-collapse");
        let ctx = egui::Context::default();
        let (mut app, id) = sample(&ctx);
        let number = Value::Number(1.);
        let text = Value::Text("1".into());
        let n = sheetcore::pivot::member_key(&number, &GroupBy::None);
        let s = sheetcore::pivot::member_key(&text, &GroupBy::None);
        let source = &mut app.wb.sheets[0];
        source.set(
            1,
            0,
            Cell {
                value: number,
                formula: None,
            },
        );
        source.set(
            2,
            0,
            Cell {
                value: text,
                formula: None,
            },
        );
        app.wb.pivots[0].options.collapsed_rows = vec![vec!["1".to_owned()]];
        app.toggle_pivot_collapse(id, true, vec![n]);
        assert_eq!(app.wb.pivots[0].options.collapsed_rows, vec![vec![s]]);
        app.do_undo(false);
        assert_eq!(
            app.wb.pivots[0].options.collapsed_rows,
            vec![vec!["1".to_owned()]]
        );
    }

    #[test]
    fn typed_page_filter_roundtrips_and_drills_only_the_selected_source_record() {
        let env = TestEnv::new("typed-page-filter-drill");
        let ctx = egui::Context::default();
        let (mut app, pid) = sample(&ctx);
        let number = Value::Number(1.);
        let text = Value::Text("1".into());
        let text_key = sheetcore::pivot::member_key(&text, &GroupBy::None);
        let source = &mut app.wb.sheets[0];
        source.set(
            1,
            1,
            Cell {
                value: number,
                formula: None,
            },
        );
        source.set(
            2,
            1,
            Cell {
                value: text.clone(),
                formula: None,
            },
        );
        let p = &mut app.wb.pivots[0];
        p.spec.rows.truncate(1);
        p.spec.cols.clear();
        p.spec.filters.push(FilterField {
            col: 1,
            keep: vec![],
        });
        app.recompute_pivot_by_id(pid, "准备混合类型筛选", false);
        app.open_pivot_grid_filter(pid, PivotFilterTarget::PageFilter(0), Pos2::ZERO);
        let mut menu = app.pivot_ui.grid_filter.take().unwrap();
        assert_eq!(
            menu.fields[0]
                .items
                .iter()
                .filter(|i| i.label == "1")
                .count(),
            2
        );
        menu.fields[0].selected = HashSet::from([text_key]);
        menu.fields[0].selection_changed = true;
        app.apply_grid_filters(0, &menu, None);
        let p = &app.wb.pivots[0];
        let total = (p.rect.2, p.rect.3);
        assert_eq!(p.last_meta.matched_row_count, 1);
        assert_eq!(app.wb.sheet(1).value(total.0, total.1), Value::Number(2.));
        let file = env.path("typed-page-filter.xlsx");
        sheetcore::xlsx::save(&file, &app.wb).unwrap();
        app.wb = sheetcore::xlsx::load(&file).unwrap();
        let pid = app.wb.pivots[0].id;
        app.recompute_pivot_by_id(pid, "重新打开筛选报表", false);
        assert_eq!(app.wb.pivots[0].last_meta.matched_row_count, 1);
        assert_eq!(app.wb.sheet(1).value(total.0, total.1), Value::Number(2.));
        assert!(app.try_drill_down_pivot_at(total.0, total.1));
        assert_eq!(app.sheet_idx, 2);
        assert_eq!(app.wb.sheet(2).value(1, 1), text);
        assert_eq!(app.wb.sheet(2).value(1, 4), Value::Number(2.));
        assert_eq!(app.wb.sheet(2).value(2, 4), Value::Empty);
    }

    fn sample(ctx: &egui::Context) -> (SheetApp, u64) {
        let mut app = SheetApp::new_with_context(ctx, None);
        let source = app.wb.sheet_mut(0);
        source.name = "Sales".into();
        for (r, values) in [
            ["Region", "Product", "Quarter", "Channel"],
            ["North", "Tea", "Q1", "Online"],
            ["North", "Coffee", "Q1", "Store"],
            ["South", "Tea", "Q2", "Store"],
        ]
        .into_iter()
        .enumerate()
        {
            for (c, v) in values.into_iter().enumerate() {
                source.set(
                    r as u32,
                    c as u32,
                    Cell {
                        value: Value::Text(v.into()),
                        formula: None,
                    },
                );
            }
        }
        for (r, v) in [
            Value::Text("Amount".into()),
            Value::Number(1.0),
            Value::Number(2.0),
            Value::Number(4.0),
        ]
        .into_iter()
        .enumerate()
        {
            source.set(
                r as u32,
                4,
                Cell {
                    value: v,
                    formula: None,
                },
            );
        }
        let id = source.identity;
        let mut model = PivotTableModel::new(
            "Report".into(),
            "Sales".into(),
            Some(id),
            1,
            (0, 0),
            PivotSpec2 {
                source: (0, 0, 3, 4),
                rows: vec![AxisField::plain(0), AxisField::plain(1)],
                cols: vec![AxisField::plain(2), AxisField::plain(3)],
                values: vec![ValueField {
                    col: 4,
                    agg: Agg::Sum,
                    label: None,
                    show_as: ShowAs::Normal,
                    base: None,
                }],
                filters: vec![],
                layout: PivotLayout::default(),
            },
        );
        model.options.report_layout = ReportLayout::Compact;
        let pid = model.id;
        app.wb.sheets.push(Sheet::new("Report"));
        app.wb.pivots.push(model);
        app.load_sheet_view(1);
        app.recompute_pivot_by_id(pid, "init", false);
        (app, pid)
    }

    #[test]
    fn quick_sort_ignores_uncommitted_filter_drafts() {
        let _env = TestEnv::new("pivot-quick-sort-drafts");
        let (mut app, pid) = sample(&egui::Context::default());
        let depth = app.undo.depth();
        app.open_pivot_grid_filter(pid, PivotFilterTarget::RowField(0), Pos2::ZERO);
        let mut menu = app.pivot_ui.grid_filter.take().unwrap();
        menu.fields[0].search = "North".into();
        app.select_grid_filter_field(&mut menu, 0, PivotFilterTarget::RowField(1));
        let product = &mut menu.fields[menu.active];
        product.search = "no such product".into();
        product.selected.clear();
        product.mark_selection_changed();
        assert!(!product.valid());
        app.apply_grid_filters(0, &menu, Some(FieldSortMode::PinyinDesc));
        let report = &app.wb.pivots[0];
        assert_eq!(report.options.row_ext[1].sort, FieldSortMode::PinyinDesc);
        assert!(report.options.row_ext.iter().all(|e| !e.is_filtered()));
        assert_eq!(report.last_meta.matched_row_count, 3);
        assert_eq!(app.undo.depth(), (depth.0 + 1, 0));
        app.do_undo(false);
        assert_eq!(app.wb.pivots[0].options.row_ext[1].sort, FieldSortMode::PinyinAsc);
        assert_eq!(app.wb.pivots[0].last_meta.matched_row_count, 3);

        // The preview and the committed label rule both match the user-facing alias.
        app.wb.pivots[0].options.row_ext[0].item_captions.insert("North".into(), "一区".into());
        app.open_pivot_grid_filter(pid, PivotFilterTarget::RowField(0), Pos2::ZERO);
        let mut menu = app.pivot_ui.grid_filter.take().unwrap();
        let rule = PivotPredicate::new(CmpOp::Eq, "一区");
        let matches: Vec<_> = menu.active_field().items.iter()
            .filter(|item| rule.matches_caption(&item.label))
            .map(|item| item.key.as_str())
            .collect();
        assert_eq!(matches, ["North"]);
        menu.fields[0].label_filter = Some(rule);
        app.apply_grid_filters(0, &menu, None);
        assert_eq!(app.wb.pivots[0].last_meta.matched_row_count, 2);
    }

    #[test]
    fn more_sort_rejects_stale_fields_and_custom_lists() {
        let _env = TestEnv::new("pivot-stale-more-sort");
        let (mut app, pid) = sample(&egui::Context::default());
        let depth = app.undo.depth();
        for change in 0..4 {
            app.pivot_open_more_sort_dialog_for_target(pid, true, 0);
            let mut dlg = app.pivot_ui.more_sort.take().unwrap();
            dlg.direction = 0;
            dlg.manual_items.reverse();
            // Simulate a received layout, measure, or ordering update while the dialog is open.
            let live = &mut app.wb.pivots[0];
            match change {
                0 => live.spec.rows.swap(0, 1),
                1 => live.options.use_custom_lists = !live.options.use_custom_lists,
                2 => live.options.row_ext[0].manual_order = vec!["Coffee".into(), "Tea".into()],
                _ => live.spec.values[0].label = Some("Updated".into()),
            }
            let expected = live.clone();
            app.apply_pivot_more_sort(dlg);
            assert_eq!(app.wb.pivots[0], expected);
            assert_eq!(app.undo.depth(), depth);
            assert!(app.pivot_ui.pending_undo_pivots_before.is_none());
        }
    }

    #[test]
    fn compact_grid_filter_commits_visited_fields_once_and_rejects_empty_selection() {
        let _env = TestEnv::new("pivot-grid-filter-transaction");
        let (mut app, pid) = sample(&egui::Context::default());
        app.open_pivot_grid_filter(pid, PivotFilterTarget::ColField(0), Pos2::ZERO);
        let menu = app.pivot_ui.grid_filter.take().unwrap();
        assert_eq!(
            menu.choices[1],
            (PivotFilterTarget::ColField(1), "Channel".into())
        );
        app.open_pivot_grid_filter(pid, PivotFilterTarget::RowField(0), Pos2::ZERO);
        let mut menu = app.pivot_ui.grid_filter.take().unwrap();
        let depth = app.undo.depth();
        menu.fields[0].sort = FieldSortMode::PinyinDesc;
        app.select_grid_filter_field(&mut menu, 0, PivotFilterTarget::RowField(1));
        assert_eq!(menu.active_field().items.len(), 2);
        let inside = &mut menu.fields[menu.active];
        inside.selected.clear();
        inside.selection_changed = true;
        assert!(!inside.valid());
        app.apply_grid_filters(0, &menu, None);
        assert_eq!(app.undo.depth(), depth);
        menu.fields[menu.active].selected.insert("Tea".into());
        menu.fields[menu.active].value_filter = Some((0, PivotPredicate::new(CmpOp::Gt, "1")));
        app.select_grid_filter_field(&mut menu, 0, PivotFilterTarget::RowField(0));
        assert_eq!(menu.active_field().sort, FieldSortMode::PinyinDesc);
        app.apply_grid_filters(0, &menu, None);
        assert_eq!(app.undo.depth(), (depth.0 + 1, 0));
        let model = &app.wb.pivots[0];
        assert_eq!(model.options.row_ext[0].sort, FieldSortMode::PinyinDesc);
        assert_eq!(model.options.row_ext[1].hidden_items, ["Coffee"]);
        assert_eq!(model.last_meta.matched_row_count, 1);
        assert_eq!(
            model.options.row_ext[1]
                .value_filter
                .as_ref()
                .unwrap()
                .1
                .rule
                .val,
            "1"
        );
        assert!(model.options.row_ext[0].hidden_items.is_empty());
        app.do_undo(false);
        assert_eq!(
            app.wb.pivots[0].options.row_ext[0].sort,
            FieldSortMode::PinyinAsc
        );
        assert!(app.wb.pivots[0].options.row_ext[1].hidden_items.is_empty());
    }

    #[test]
    fn compact_grid_filter_switches_fields_from_the_header_and_cancels_sort() {
        let _env = TestEnv::new("pivot-grid-filter-field-choice");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let (mut app, pid) = sample(&ctx);
        app.open_pivot_grid_filter(pid, PivotFilterTarget::RowField(0), egui::pos2(50.0, 50.0));
        let draw = |app: &mut SheetApp, events: Vec<egui::Event>| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1080.0, 720.0))),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    app.draw_pivot_more_sort_dialog(ctx);
                    app.draw_pivot_grid_filter_popup(ctx);
                },
            )
        };
        fn label_position(output: &egui::FullOutput, label: &str) -> Pos2 {
            fn locate(shape: &egui::Shape, label: &str) -> Option<Rect> {
                match shape {
                    egui::Shape::Text(t) if t.galley.text() == label => {
                        Some(Rect::from_min_size(t.pos, t.galley.size()))
                    }
                    egui::Shape::Vec(children) => {
                        children.iter().find_map(|child| locate(child, label))
                    }
                    _ => None,
                }
            }
            output
                .shapes
                .iter()
                .find_map(|s| locate(&s.shape, label))
                .unwrap_or_else(|| panic!("missing {label}"))
                .center()
        }
        let click = |app: &mut SheetApp, pos| {
            let button = |pressed| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            draw(app, vec![egui::Event::PointerMoved(pos)]);
            draw(app, vec![button(true)]);
            draw(app, vec![button(false)]);
            draw(app, vec![])
        };
        draw(&mut app, vec![]);
        let output = draw(&mut app, vec![]);
        let output = click(&mut app, label_position(&output, "Region"));
        let output = click(&mut app, label_position(&output, "Product"));
        assert_eq!(
            app.pivot_ui
                .grid_filter
                .as_ref()
                .unwrap()
                .active_field()
                .target,
            PivotFilterTarget::RowField(1)
        );
        // 打开「其他排序选项(M)…」，弹出排序对话窗并取消，不应改动工作簿或撤销栈
        let depth = app.undo.depth();
        let _ = click(&mut app, label_position(&output, "其他排序选项(M)…"));
        assert!(app.pivot_ui.grid_filter.is_none());
        assert!(app.pivot_ui.more_sort.is_some());
        assert_eq!(app.pivot_ui.more_sort.as_ref().unwrap().field_idx, 1);
        let output = draw(&mut app, vec![]);
        click(&mut app, label_position(&output, "取消"));
        assert!(app.pivot_ui.more_sort.is_none());
        assert_eq!(
            app.wb.pivots[0].options.row_ext[1].sort,
            FieldSortMode::PinyinAsc
        );
        assert_eq!(app.undo.depth(), depth);

        // 点击「降序(O)」立即按标签降序，不提交搜索内容，并支持一键撤销
        app.open_pivot_grid_filter(pid, PivotFilterTarget::RowField(1), egui::pos2(50.0, 50.0));
        app.pivot_ui.grid_filter.as_mut().unwrap().fields[0].search = "Tea".into();
        draw(&mut app, vec![]);
        let output = draw(&mut app, vec![]);
        click(&mut app, label_position(&output, "降序(O)"));
        assert!(app.pivot_ui.grid_filter.is_none());
        assert!(app.wb.pivots[0].options.row_ext[1].hidden_items.is_empty());
        assert_eq!(app.wb.pivots[0].last_meta.matched_row_count, 3);
        assert_eq!(
            app.wb.pivots[0].options.row_ext[1].sort,
            FieldSortMode::PinyinDesc
        );
        assert_eq!(app.undo.depth().0, depth.0 + 1);
        app.do_undo(false);
        assert_eq!(
            app.wb.pivots[0].options.row_ext[1].sort,
            FieldSortMode::PinyinAsc
        );

        // 通过级联「标签筛选(L)」→「包含…」专用弹窗设置标签筛选并验证实时生效
        app.open_pivot_grid_filter(pid, PivotFilterTarget::RowField(1), egui::pos2(50.0, 50.0));
        draw(&mut app, vec![]);
        let output = draw(&mut app, vec![]);
        let output = click(&mut app, label_position(&output, "标签筛选(L)"));
        let output = click(&mut app, label_position(&output, "包含…"));
        click(&mut app, label_position(&output, "输入标签内容…"));
        let output = draw(&mut app, vec![egui::Event::Text("eA".into())]);
        click(&mut app, label_position(&output, "确定"));
        let report = &app.wb.pivots[0];
        assert_eq!(
            report.options.row_ext[1]
                .label_filter
                .as_ref()
                .unwrap()
                .rule
                .val,
            "eA"
        );
        assert_eq!(report.last_meta.matched_row_count, 2);

        // A native date axis offers its date flyout menu and preserves the time of day.
        let date_style = app.wb.styles.intern(sheetcore::style::CellStyle {
            format: "yyyy-mm-dd hh:mm".into(),
            ..Default::default()
        });
        let day = sheetcore::formula::date_to_serial_in(app.wb.date_system, 2026, 12, 2).unwrap();
        for (i, n) in [day - 1., day, day + 0.5].into_iter().enumerate() {
            let row = i as u32 + 1;
            app.wb.sheets[0].set(
                row,
                1,
                Cell {
                    value: Value::Number(n),
                    formula: None,
                },
            );
            app.wb.sheets[0].set_style(row, 1, date_style);
        }
        app.wb.pivots[0].options.row_ext[1].label_filter = None;
        app.open_pivot_grid_filter(pid, PivotFilterTarget::RowField(1), egui::pos2(50.0, 50.0));
        draw(&mut app, vec![]);
        let output = draw(&mut app, vec![]);
        let output = click(&mut app, label_position(&output, "日期筛选(F)"));
        let output = click(&mut app, label_position(&output, "等于…"));
        click(&mut app, label_position(&output, "年-月-日"));
        let output = draw(&mut app, vec![egui::Event::Text("2026-12-02".into())]);
        click(&mut app, label_position(&output, "确定"));
        let report = &app.wb.pivots[0];
        assert_eq!(
            report.options.row_ext[1].date_filter.unwrap().first,
            Some(day)
        );
        assert_eq!(report.last_meta.matched_row_count, 1);
    }

    fn locate_text_rect(output: &egui::FullOutput, pred: &dyn Fn(&str) -> bool) -> Option<Rect> {
        fn walk(shape: &egui::Shape, pred: &dyn Fn(&str) -> bool) -> Option<Rect> {
            match shape {
                egui::Shape::Text(t) if pred(t.galley.text()) => {
                    Some(Rect::from_min_size(t.pos, t.galley.size()))
                }
                egui::Shape::Vec(children) => children.iter().find_map(|c| walk(c, pred)),
                _ => None,
            }
        }
        output
            .shapes
            .iter()
            .find_map(|s| walk(&s.shape, pred).filter(|r| s.clip_rect.contains(r.center())))
    }

    fn sample_wps_months(ctx: &egui::Context) -> (SheetApp, u64) {
        let mut app = SheetApp::new_with_context(ctx, None);
        let src = app.wb.sheet_mut(0);
        src.name = "收款明细".into();
        for (c, h) in ["月份", "日期", "晨辉OCBC", "豪朗泰OCBC"].into_iter().enumerate() {
            src.set(
                0,
                c as u32,
                Cell {
                    value: Value::Text(h.into()),
                    formula: None,
                },
            );
        }
        let date_style = app.wb.styles.intern(sheetcore::style::CellStyle {
            format: "yyyy-mm-dd".into(),
            ..Default::default()
        });
        let rows_data = [
            ("2025-1月", (2025, 1, 15), 100.0, 20.0),
            ("2025-2月", (2025, 2, 10), 400.0, 50.0),
            ("2025-10月", (2025, 10, 5), 250.0, 30.0),
            ("2025-12月", (2025, 12, 20), 80.0, 10.0),
        ];
        for (idx, (m, (y, mo, d), v1, v2)) in rows_data.into_iter().enumerate() {
            let r = idx as u32 + 1;
            let serial = sheetcore::formula::date_to_serial_in(app.wb.date_system, y, mo, d).unwrap();
            let sh = app.wb.sheet_mut(0);
            sh.set(r, 0, Cell { value: Value::Text(m.into()), formula: None });
            sh.set(r, 1, Cell { value: Value::Number(serial), formula: None });
            sh.set_style(r, 1, date_style);
            sh.set(r, 2, Cell { value: Value::Number(v1), formula: None });
            sh.set(r, 3, Cell { value: Value::Number(v2), formula: None });
        }
        let src_id = app.wb.sheet(0).identity;
        let mut model = PivotTableModel::new(
            "月度收款透视".into(),
            "收款明细".into(),
            Some(src_id),
            1,
            (0, 0),
            PivotSpec2 {
                source: (0, 0, 4, 3),
                rows: vec![AxisField::plain(0), AxisField::plain(1)],
                cols: vec![],
                values: vec![
                    ValueField {
                        col: 2,
                        agg: Agg::Sum,
                        label: None,
                        show_as: ShowAs::Normal,
                        base: None,
                    },
                    ValueField {
                        col: 3,
                        agg: Agg::Sum,
                        label: None,
                        show_as: ShowAs::Normal,
                        base: None,
                    },
                ],
                filters: vec![],
                layout: PivotLayout::default(),
            },
        );
        model.options.report_layout = ReportLayout::Tabular;
        model.options.calc_fields = vec![("净额".into(), "晨辉OCBC - 豪朗泰OCBC".into())];
        model.ensure_ext_synced();
        let pid = model.id;
        app.wb.sheets.push(Sheet::new("报表"));
        app.wb.pivots.push(model);
        app.load_sheet_view(1);
        app.recompute_pivot_by_id(pid, "init", false);
        (app, pid)
    }

    #[test]
    fn wps_grid_filter_value_topn_date_period_invert_only_and_roundtrip() {
        let env = TestEnv::new("wps-pivot-grid-filter-full");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let (mut app, pid) = sample_wps_months(&ctx);

        let draw = |app: &mut SheetApp, events: Vec<egui::Event>| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    app.draw_pivot_more_sort_dialog(ctx);
                    app.draw_pivot_grid_filter_popup(ctx);
                },
            )
        };
        let label_pos = |out: &egui::FullOutput, label: &str| -> Pos2 {
            locate_text_rect(out, &|t| t == label)
                .unwrap_or_else(|| panic!("missing UI label: {label}"))
                .center()
        };
        let click = |app: &mut SheetApp, pos: Pos2| {
            let btn = |pressed| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            draw(app, vec![egui::Event::PointerMoved(pos)]);
            draw(app, vec![btn(true)]);
            draw(app, vec![btn(false)]);
            draw(app, vec![])
        };

        // 1) 通配符搜索 + 「仅选结果」+ 「清空条件(C)」+ 「反选」
        app.open_pivot_grid_filter(pid, PivotFilterTarget::RowField(0), Pos2::new(40.0, 40.0));
        draw(&mut app, vec![]);
        let _ = draw(&mut app, vec![]);
        // 搜索框已自动聚焦，输入通配符 *1?月（仅匹配 2025-10月 和 2025-12月）
        let out = draw(&mut app, vec![egui::Event::Text("*1?月".into())]);
        let out = click(&mut app, label_pos(&out, "仅选结果"));
        click(&mut app, label_pos(&out, "确定"));
        assert_eq!(app.wb.pivots[0].options.row_ext[0].hidden_items.len(), 2);
        assert_eq!(app.wb.pivots[0].last_meta.matched_row_count, 2);

        // 重开并点「清空条件(C)」应立即清掉隐藏项并可撤销
        let depth_before_clear = app.undo.depth();
        app.open_pivot_grid_filter(pid, PivotFilterTarget::RowField(0), Pos2::new(40.0, 40.0));
        draw(&mut app, vec![]);
        let out = draw(&mut app, vec![]);
        click(&mut app, label_pos(&out, "清空条件(C)"));
        assert!(app.pivot_ui.grid_filter.is_none());
        assert!(app.wb.pivots[0].options.row_ext[0].hidden_items.is_empty());
        assert_eq!(app.wb.pivots[0].last_meta.matched_row_count, 4);
        assert_eq!(app.undo.depth().0, depth_before_clear.0 + 1);

        // 「反选」：取消勾选 2025-1月 后点击「反选」，应变为仅保留 2025-1月，并验证纵向堆叠布局与悬停「仅此」
        app.open_pivot_grid_filter(pid, PivotFilterTarget::RowField(0), Pos2::new(40.0, 40.0));
        draw(&mut app, vec![]);
        let out = draw(&mut app, vec![]);
        let p_row0 = label_pos(&out, "2025-10月");
        let p_row1 = label_pos(&out, "2025-12月");
        assert!(
            p_row1.y > p_row0.y + 10.0,
            "checklist items must stack vertically: row0={p_row0:?}, row1={p_row1:?}"
        );
        // 悬停到 2025-12月 后应出现「仅此」，点击「仅此」直接单选该项，再点「全部」恢复全选
        let out_hov = draw(&mut app, vec![egui::Event::PointerMoved(p_row1)]);
        let only_pos = label_pos(&out_hov, "仅此");
        let out = click(&mut app, only_pos);
        assert_eq!(
            app.pivot_ui.grid_filter.as_ref().unwrap().active_field().selected.len(),
            1,
            "clicking hover 仅此 should isolate the hovered item"
        );
        let out = click(&mut app, label_pos(&out, "全部"));
        assert_eq!(
            app.pivot_ui.grid_filter.as_ref().unwrap().active_field().selected.len(),
            4,
            "clicking 全部 should re-select all 4 items"
        );
        let out = click(&mut app, label_pos(&out, "2025-1月"));
        assert_eq!(
            app.pivot_ui.grid_filter.as_ref().unwrap().active_field().selected.len(),
            3,
            "unchecking 2025-1月 should leave 3 items selected"
        );
        let out = click(&mut app, label_pos(&out, "反选"));
        assert_eq!(
            app.pivot_ui.grid_filter.as_ref().unwrap().active_field().selected.len(),
            1,
            "clicking 反选 should invert selection from 3 to 1"
        );
        // 勾选变动后仍能正常展开「标签筛选(L)」子菜单
        let out = click(&mut app, label_pos(&out, "标签筛选(L)"));
        assert!(locate_text_rect(&out, &|t| t == "包含…").is_some());
        click(&mut app, label_pos(&out, "确定"));
        assert_eq!(app.wb.pivots[0].options.row_ext[0].hidden_items.len(), 3);
        assert_eq!(app.wb.pivots[0].last_meta.matched_row_count, 1);

        // 清除后再测「值筛选(V)」→「大于…」并选用计算字段「净额」(vi=2)
        app.wb.pivots[0].options.row_ext[0].hidden_items.clear();
        app.recompute_pivot_by_id(pid, "reset", false);
        app.open_pivot_grid_filter(pid, PivotFilterTarget::RowField(0), Pos2::new(40.0, 40.0));
        draw(&mut app, vec![]);
        let out = draw(&mut app, vec![]);
        let out = click(&mut app, label_pos(&out, "值筛选(V)"));
        let _ = click(&mut app, label_pos(&out, "大于…"));
        let out = draw(&mut app, vec![]);
        // 切换值字段下拉到计算字段「净额」
        let out = click(&mut app, label_pos(&out, "求和项:晨辉OCBC"));
        let out = click(&mut app, label_pos(&out, "净额"));
        click(&mut app, label_pos(&out, "输入数值…"));
        let out = draw(&mut app, vec![egui::Event::Text("200".into())]);
        click(&mut app, label_pos(&out, "确定"));
        // 净额：1月=80, 2月=350, 10月=220, 12月=70 -> 大于 200 应保留 2月 与 10月（2 条）
        let (vi, pred) = app.wb.pivots[0].options.row_ext[0]
            .value_filter
            .as_ref()
            .expect("value_filter should be set");
        assert_eq!(*vi, 2);
        assert_eq!(pred.rule.op, CmpOp::Gt);
        assert_eq!(app.wb.pivots[0].last_meta.matched_row_count, 2);

        // 2) multiple_field_filters == false 时设置标签筛选应自动互斥清掉值筛选
        app.wb.pivots[0].options.multiple_field_filters = false;
        app.open_pivot_grid_filter(pid, PivotFilterTarget::RowField(0), Pos2::new(40.0, 40.0));
        draw(&mut app, vec![]);
        let out = draw(&mut app, vec![]);
        let out = click(&mut app, label_pos(&out, "标签筛选(L)"));
        let _ = click(&mut app, label_pos(&out, "开头是…"));
        let _ = draw(&mut app, vec![]);
        let out = draw(&mut app, vec![egui::Event::Text("2025-1".into())]);
        click(&mut app, label_pos(&out, "确定"));
        assert!(
            app.wb.pivots[0].options.row_ext[0].value_filter.is_none(),
            "multiple_field_filters=false 时新标签筛选必须清掉旧值筛选"
        );
        assert!(app.wb.pivots[0].options.row_ext[0].label_filter.is_some());

        // 3) multiple_field_filters == true 时再叠加「前 10 项…」+ 「前 80% 帕累托」快捷预设
        app.wb.pivots[0].options.multiple_field_filters = true;
        app.open_pivot_grid_filter(pid, PivotFilterTarget::RowField(0), Pos2::new(40.0, 40.0));
        draw(&mut app, vec![]);
        let out = draw(&mut app, vec![]);
        let out = click(&mut app, label_pos(&out, "值筛选(V)"));
        let _ = click(&mut app, label_pos(&out, "前 10 项…"));
        let out = draw(&mut app, vec![]);
        let out = click(&mut app, label_pos(&out, "前 80% 帕累托"));
        click(&mut app, label_pos(&out, "确定"));
        assert!(app.wb.pivots[0].options.row_ext[0].label_filter.is_some());
        let tn = app.wb.pivots[0].options.row_ext[0]
            .top_n
            .expect("TopN Pareto preset should apply");
        assert_eq!(tn.kind, TopNKind::Top);
        assert_eq!(tn.mode, TopNMode::Percent);
        assert!((tn.threshold - 80.0).abs() < 1e-9);

        // 4) mode == 1 直达前 10 项弹窗，点「取消」不产生脏状态或撤销记录
        let depth_before_direct = app.undo.depth();
        app.open_pivot_grid_filter_mode(pid, PivotFilterTarget::RowField(0), Pos2::new(40.0, 40.0), 1);
        assert!(app.pivot_ui.grid_filter.as_ref().unwrap().direct_dialog);
        draw(&mut app, vec![]);
        let out = draw(&mut app, vec![]);
        click(&mut app, label_pos(&out, "取消"));
        assert!(app.pivot_ui.grid_filter.is_none());
        assert_eq!(app.undo.depth(), depth_before_direct);

        // 5) 日期字段三级飞出「此期间内的所有日期」→「每年第一季度」+ XLSX 往返 + 撤销/重做
        app.open_pivot_grid_filter(pid, PivotFilterTarget::RowField(1), Pos2::new(40.0, 40.0));
        draw(&mut app, vec![]);
        let out = draw(&mut app, vec![]);
        let out = click(&mut app, label_pos(&out, "日期筛选(F)"));
        let out = click(&mut app, label_pos(&out, "此期间内的所有日期"));
        let out = draw(&mut app, vec![]);
        click(&mut app, label_pos(&out, "每年第一季度"));
        assert_eq!(
            app.wb.pivots[0].options.row_ext[1].date_filter.map(|d| d.kind),
            Some(sheetcore::pivot_field_filter::date::DateFilterKind::InQuarter(1))
        );

        let xlsx = env.path("wps_pivot_filter_roundtrip.xlsx");
        sheetcore::xlsx::save(&xlsx, &app.wb).expect("save xlsx");
        let reopened = sheetcore::xlsx::load(&xlsx).expect("reload xlsx");
        assert_eq!(
            reopened.pivots[0].options.row_ext[0].top_n,
            Some(tn),
            "TopN 帕累托筛选应完整往返 XLSX"
        );
        assert_eq!(
            reopened.pivots[0].options.row_ext[1].date_filter.map(|d| d.kind),
            Some(sheetcore::pivot_field_filter::date::DateFilterKind::InQuarter(1)),
            "日期期间筛选应完整往返 XLSX"
        );

        // 撤销/重做日期筛选
        app.do_undo(false);
        assert!(app.wb.pivots[0].options.row_ext[1].date_filter.is_none());
        app.do_undo(true);
        assert_eq!(
            app.wb.pivots[0].options.row_ext[1].date_filter.map(|d| d.kind),
            Some(sheetcore::pivot_field_filter::date::DateFilterKind::InQuarter(1))
        );

        // 6) 受保护工作表拒绝应用筛选，不改动模型或撤销栈
        let mut prot = sheetcore::protection::SheetProtection::default();
        prot.sheet = true;
        app.wb.sheets[1].protection = Some(prot);
        let depth_prot = app.undo.depth();
        app.open_pivot_grid_filter(pid, PivotFilterTarget::RowField(0), Pos2::new(40.0, 40.0));
        draw(&mut app, vec![]);
        let out = draw(&mut app, vec![]);
        click(&mut app, label_pos(&out, "清空条件(C)"));
        assert_eq!(app.undo.depth(), depth_prot);
        assert!(app.wb.pivots[0].options.row_ext[0].top_n.is_some());
    }

    #[test]
    fn wps_more_sort_dialog_manual_reorder_value_calc_sort_custom_list_and_roundtrip() {
        let env = TestEnv::new("wps-pivot-more-sort-full");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let (mut app, pid) = sample_wps_months(&ctx);

        // 去掉第二个行字段以便直观检查「月份」行的视觉渲染顺序
        app.wb.pivots[0].spec.rows.truncate(1);
        app.wb.pivots[0].options.row_ext.truncate(1);
        app.wb.pivots[0].options.use_custom_lists = true;
        app.recompute_pivot_by_id(pid, "single row", false);

        let row_labels = |app: &SheetApp| -> Vec<String> {
            let p = &app.wb.pivots[0];
            let sh = app.wb.sheet(p.target_sheet);
            p.last_meta
                .row_kinds
                .iter()
                .enumerate()
                .filter(|&(_, k)| *k == PivotRowKind::Detail)
                .map(|(rel_r, _)| sh.value(p.anchor.0 + rel_r as u32, p.anchor.1).display())
                .collect()
        };
        // 自定义序列默认按自然年月排序：2025-1月, 2025-2月, 2025-10月, 2025-12月
        assert_eq!(
            row_labels(&app),
            vec!["2025-1月", "2025-2月", "2025-10月", "2025-12月"]
        );

        let draw = |app: &mut SheetApp, events: Vec<egui::Event>| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    app.draw_pivot_more_sort_dialog(ctx);
                    app.draw_pivot_grid_filter_popup(ctx);
                },
            )
        };
        let label_pos = |out: &egui::FullOutput, label: &str| -> Pos2 {
            locate_text_rect(out, &|t| t == label)
                .unwrap_or_else(|| panic!("missing UI label: {label}"))
                .center()
        };
        let click = |app: &mut SheetApp, pos: Pos2| {
            let btn = |pressed| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            draw(app, vec![egui::Event::PointerMoved(pos)]);
            draw(app, vec![btn(true)]);
            draw(app, vec![btn(false)]);
            draw(app, vec![])
        };

        // 1) 从下拉框点「其他排序选项(M)…」，按计算字段「净额」降序排序
        app.open_pivot_grid_filter(pid, PivotFilterTarget::RowField(0), Pos2::new(40.0, 40.0));
        draw(&mut app, vec![]);
        let out = draw(&mut app, vec![]);
        let _ = click(&mut app, label_pos(&out, "其他排序选项(M)…"));
        let out = draw(&mut app, vec![]);
        {
            let dlg = app.pivot_ui.more_sort.as_ref().expect("more_sort open");
            assert_eq!(
                dlg.value_captions,
                vec!["求和项:晨辉OCBC", "求和项:豪朗泰OCBC", "净额"]
            );
        }
        let out = click(&mut app, label_pos(&out, "降序排序(Z 到 A)依据(D)"));
        // 降序依据下拉框默认显示字段名「月份」；点击展开并选择计算字段「净额」
        // 注意窗口中「升序」和「降序」下拉都显示「月份」，选择更靠下的那个
        let desc_combo_pos = {
            let mut ys: Vec<Pos2> = Vec::new();
            fn collect(shape: &egui::Shape, out: &mut Vec<Pos2>) {
                match shape {
                    egui::Shape::Text(t) if t.galley.text() == "月份" => {
                        out.push(Rect::from_min_size(t.pos, t.galley.size()).center());
                    }
                    egui::Shape::Vec(v) => v.iter().for_each(|c| collect(c, out)),
                    _ => {}
                }
            }
            out.shapes.iter().for_each(|s| collect(&s.shape, &mut ys));
            ys.into_iter()
                .max_by(|a, b| a.y.total_cmp(&b.y))
                .expect("desc combo box")
        };
        let out = click(&mut app, desc_combo_pos);
        let out = click(&mut app, label_pos(&out, "净额"));
        click(&mut app, label_pos(&out, "确定"));
        assert_eq!(
            app.wb.pivots[0].options.row_ext[0].sort,
            FieldSortMode::ValueDesc(2)
        );
        // 净额降序：2月(350), 10月(220), 1月(80), 12月(70)
        assert_eq!(
            row_labels(&app),
            vec!["2025-2月", "2025-10月", "2025-1月", "2025-12月"]
        );

        // 2) 重开不作改动点「确定」应为严格 no-op（不增加撤销栈）
        let depth_noop = app.undo.depth();
        app.pivot_open_more_sort_dialog_for_target(pid, true, 0);
        draw(&mut app, vec![]);
        let out = draw(&mut app, vec![]);
        click(&mut app, label_pos(&out, "确定"));
        assert_eq!(app.undo.depth(), depth_noop);

        // 3) 切换「手动(可以拖动项目以重新编排)(M)」，使用「置顶」与「倒序」编排并验证 XLSX 往返与撤销
        app.pivot_open_more_sort_dialog_for_target(pid, true, 0);
        draw(&mut app, vec![]);
        let out = draw(&mut app, vec![]);
        let out = click(&mut app, label_pos(&out, "手动(可以拖动项目以重新编排)(M)"));
        let out = draw(&mut app, vec![]);
        // 选中「2025-12月」并点击「置顶」
        let out = click(&mut app, label_pos(&out, "2025-12月"));
        let out = click(&mut app, label_pos(&out, "置顶"));
        // 预期顺序：[2025-12月, 2025-2月, 2025-10月, 2025-1月]
        click(&mut app, label_pos(&out, "确定"));
        assert_eq!(
            app.wb.pivots[0].options.row_ext[0].sort,
            FieldSortMode::Manual
        );
        assert_eq!(
            row_labels(&app),
            vec!["2025-12月", "2025-2月", "2025-10月", "2025-1月"]
        );

        let xlsx = env.path("wps_pivot_manual_sort_roundtrip.xlsx");
        sheetcore::xlsx::save(&xlsx, &app.wb).expect("save manual sort xlsx");
        let reopened = sheetcore::xlsx::load(&xlsx).expect("reload manual sort xlsx");
        assert_eq!(
            reopened.pivots[0].options.row_ext[0].sort,
            FieldSortMode::Manual
        );
        assert_eq!(
            reopened.pivots[0].options.row_ext[0].manual_order,
            app.wb.pivots[0].options.row_ext[0].manual_order
        );

        // 撤销回到按净额降序，再重做恢复手动顺序
        app.do_undo(false);
        assert_eq!(
            app.wb.pivots[0].options.row_ext[0].sort,
            FieldSortMode::ValueDesc(2)
        );
        app.do_undo(true);
        assert_eq!(
            app.wb.pivots[0].options.row_ext[0].sort,
            FieldSortMode::Manual
        );
        assert_eq!(
            row_labels(&app),
            vec!["2025-12月", "2025-2月", "2025-10月", "2025-1月"]
        );

        // 4) 关闭自定义序列 + 升序：按普通拼音/字典序 2025-10月 排在 2025-2月 之前
        app.pivot_open_more_sort_dialog_for_target(pid, true, 0);
        draw(&mut app, vec![]);
        let out = draw(&mut app, vec![]);
        let out = click(&mut app, label_pos(&out, "升序排序(A 到 Z)依据(A)"));
        let out = click(
            &mut app,
            label_pos(&out, "排序时使用自定义序列（月份 / 季度 / 星期 / 年月周次）"),
        );
        click(&mut app, label_pos(&out, "确定"));
        assert!(!app.wb.pivots[0].options.use_custom_lists);
        assert_eq!(
            row_labels(&app),
            vec!["2025-10月", "2025-12月", "2025-1月", "2025-2月"]
        );
    }
}
