use super::*;
use sheetcore::pivot_field_filter::{OPERATORS, PivotPredicate};
use sheetcore::sort_filter::CmpOp;
use std::collections::HashSet;
mod date;
use date::DateDraft;
use sheetcore::pivot_field_filter::date::DateFilter;

pub(super) fn rank_unit_control(ui: &mut egui::Ui, mode: &mut TopNMode) {
    let opts = [
        (TopNMode::Items, TopNMode::Items.label()),
        (TopNMode::Percent, TopNMode::Percent.label()),
        (TopNMode::Sum, TopNMode::Sum.label()),
    ];
    ui_kit::combo_box(ui, "pivot_ranking_unit", mode, &opts, 68.0);
}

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
    target: PivotFilterTarget,
    pub(super) field_name: String,
    original: FieldFilterSettings,
    pub(super) items: Vec<DistinctFieldItem>,
    pub(super) selected: HashSet<String>,
    pub(super) selection_changed: bool,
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
        Self {
            target,
            field_name,
            label_filter: original.label_filter.clone(),
            date: dates.map(|sys| DateDraft::new(sys, original.date_filter)),
            date_system: dates,
            expanded_years: HashSet::new(),
            expanded_months: HashSet::new(),
            value_filter: original.value_filter.clone(),
            page_multiple: original.page_multiple
                || (!original.items.is_empty() && is_page && selected.len() > 1),
            original,
            items,
            selected,
            selection_changed: false,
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

    pub(super) fn has_active_filter(&self) -> bool {
        self.selected.len() < self.items.len()
            || self.top_n.is_some()
            || self.label_filter.is_some()
            || self.date.as_ref().and_then(DateDraft::value).is_some()
            || self.value_filter.is_some()
    }

    pub(super) fn clear_field_filter(&mut self) {
        self.selected = self.items.iter().map(|it| it.key.clone()).collect();
        self.selection_changed = true;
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

    fn effective_selected(&self) -> HashSet<String> {
        if self.search.trim().is_empty() {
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

    /// WPS 日期层次勾选树（年 → 月 → 日，空搜索且为日期字段时启用）
    fn draw_date_tree_items(
        &mut self,
        ui: &mut egui::Ui,
        width: f32,
        height: f32,
        salt: impl std::hash::Hash,
        date_system: sheetcore::model::DateSystem,
    ) -> bool {
        let mut tree: std::collections::BTreeMap<
            i32,
            std::collections::BTreeMap<u32, Vec<(u32, usize)>>,
        > = std::collections::BTreeMap::new();
        let mut non_dates: Vec<usize> = Vec::new();
        sheetcore::formula::with_date_system(date_system, || {
            for (idx, it) in self.items.iter().enumerate() {
                let val = sheetcore::pivot::member_number(&it.key)
                    .map(Value::Number)
                    .unwrap_or_else(|| Value::Text(member_caption(&it.key).as_ref().into()));
                if let Some((y, m, d)) = sheetcore::pivot::parse_date_ymd(&val) {
                    tree.entry(y).or_default().entry(m).or_default().push((d, idx));
                } else {
                    non_dates.push(idx);
                }
            }
        });
        if tree.is_empty() {
            return false;
        }
        for months in tree.values_mut() {
            for days in months.values_mut() {
                days.sort_by_key(|&(d, idx)| (d, idx));
            }
        }
        let pal = theme::palette();
        // 顶部搜索框（输入字符后自动切回扁平搜索列表）
        ui.horizontal(|ui| {
            ui.set_width(width);
            ui.add_sized(
                [width, 24.0],
                egui::TextEdit::singleline(&mut self.search)
                    .desired_width(width)
                    .hint_text("搜索日期或筛选值…"),
            );
        });
        ui.add_space(4.0);

        let sel_count = self.items.iter().filter(|it| self.selected.contains(&it.key)).count();
        let all_on = !self.items.is_empty() && sel_count == self.items.len();
        let mixed_all = sel_count > 0 && sel_count < self.items.len();
        egui::Frame::NONE
            .inner_margin(egui::Margin::symmetric(4, 0))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.set_width((width - 8.0).max(120.0));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            egui::RichText::new(format!("{}/{}", sel_count, self.items.len()))
                                .size(11.0)
                                .color(pal.text_weak),
                        );
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            if ui_kit::checklist_row(ui, "(全选)", all_on, mixed_all, 22.0) {
                                self.selection_changed = true;
                                if all_on {
                                    self.selected.clear();
                                } else {
                                    self.selected = self.items.iter().map(|it| it.key.clone()).collect();
                                }
                            }
                        });
                    });
                });
            });
        ui.add_space(3.0);

        egui::Frame::NONE
            .fill(pal.page_bg)
            .stroke(Stroke::new(1.0_f32, pal.card_border))
            .corner_radius(4.0)
            .inner_margin(egui::Margin::same(4))
            .show(ui, |ui| {
                let sc = egui::ScrollArea::vertical()
                    .id_salt((salt, "date_tree"))
                    .auto_shrink([false, false])
                    .max_height(height)
                    .min_scrolled_height(height.min(120.0))
                    .show(ui, |ui| {
                        ui.set_min_width((width - 14.0).max(100.0));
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
                            let y_exp = self.expanded_years.contains(&y);
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 2.0;
                                if tree_caret_button(ui, y_exp) {
                                    if y_exp {
                                        self.expanded_years.remove(&y);
                                    } else {
                                        self.expanded_years.insert(y);
                                    }
                                }
                                if ui_kit::checklist_row(ui, &format!("{y}年"), y_all, y_mix, 20.0) {
                                    self.selection_changed = true;
                                    for i in &y_keys {
                                        if y_all {
                                            self.selected.remove(&self.items[*i].key);
                                        } else {
                                            self.selected.insert(self.items[*i].key.clone());
                                        }
                                    }
                                }
                            });
                            if y_exp {
                                for (&m, days) in months {
                                    let m_sel = days
                                        .iter()
                                        .filter(|&&(_, i)| self.selected.contains(&self.items[i].key))
                                        .count();
                                    let m_all = !days.is_empty() && m_sel == days.len();
                                    let m_mix = m_sel > 0 && m_sel < days.len();
                                    let m_exp = self.expanded_months.contains(&(y, m));
                                    ui.horizontal(|ui| {
                                        ui.add_space(16.0);
                                        ui.spacing_mut().item_spacing.x = 2.0;
                                        if tree_caret_button(ui, m_exp) {
                                            if m_exp {
                                                self.expanded_months.remove(&(y, m));
                                            } else {
                                                self.expanded_months.insert((y, m));
                                            }
                                        }
                                        if ui_kit::checklist_row(
                                            ui,
                                            &format!("{m}月"),
                                            m_all,
                                            m_mix,
                                            20.0,
                                        ) {
                                            self.selection_changed = true;
                                            for &(_, i) in days {
                                                if m_all {
                                                    self.selected.remove(&self.items[i].key);
                                                } else {
                                                    self.selected.insert(self.items[i].key.clone());
                                                }
                                            }
                                        }
                                    });
                                    if m_exp {
                                        for &(d, idx) in days {
                                            let it = &self.items[idx];
                                            let on = self.selected.contains(&it.key);
                                            let day_lbl = if days.iter().filter(|&&(dd, _)| dd == d).count() > 1 {
                                                it.label.clone()
                                            } else {
                                                format!("{d}日")
                                            };
                                            ui.horizontal(|ui| {
                                                ui.add_space(36.0);
                                                if ui_kit::checklist_row(ui, &day_lbl, on, false, 20.0) {
                                                    self.selection_changed = true;
                                                    if on {
                                                        self.selected.remove(&it.key);
                                                    } else {
                                                        self.selected.insert(it.key.clone());
                                                    }
                                                }
                                            });
                                        }
                                    }
                                }
                            }
                        }
                        for idx in non_dates {
                            let it = &self.items[idx];
                            let on = self.selected.contains(&it.key);
                            if ui_kit::checklist_row(ui, &it.label, on, false, 20.0) {
                                self.selection_changed = true;
                                if on {
                                    self.selected.remove(&it.key);
                                } else {
                                    self.selected.insert(it.key.clone());
                                }
                            }
                        }
                    });
                self.last_scroll_y = sc.state.offset.y;
            });
        true
    }

    fn draw_single_page_items(&mut self, ui: &mut egui::Ui, width: f32, height: f32, salt: impl std::hash::Hash) {
        ui.add_sized([width, 24.0], egui::TextEdit::singleline(&mut self.search).hint_text("搜索筛选值…"));
        let visible: Vec<_> = self.items.iter().filter(|it| pivot_item_matches_query(it, &self.search)).collect();
        let list = egui::ScrollArea::vertical()
            .id_salt((salt, "single"))
            .auto_shrink([false, false])
            .max_height(height)
            .min_scrolled_height(height.min(120.))
            .show_rows(ui, 22., visible.len() + 1, |ui, rows| {
                for i in rows {
                    let item = i.checked_sub(1).map(|i| visible[i]);
                    let (on, label) = match item {
                        Some(it) => (self.selected.len() == 1 && self.selected.contains(&it.key), it.label.as_str()),
                        None => (self.selected.len() == self.items.len(), "（全部）"),
                    };
                    if ui.add_sized([ui.available_width(), 22.], egui::SelectableLabel::new(on, label)).clicked() {
                        self.selected = match item {
                            Some(it) => HashSet::from([it.key.clone()]),
                            None => self.items.iter().map(|it| it.key.clone()).collect(),
                        };
                        self.selection_changed = true;
                    }
                }
            });
        self.last_scroll_y = list.state.offset.y;
    }

    fn draw_sort_filter(&mut self, ui: &mut egui::Ui, value_names: &[String]) {
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.sort, FieldSortMode::PinyinAsc, "A→Z");
            ui.selectable_value(&mut self.sort, FieldSortMode::PinyinDesc, "Z→A");
            if !value_names.is_empty() {
                self.sort_value_idx = self.sort_value_idx.min(value_names.len() - 1);
                ui.selectable_value(
                    &mut self.sort,
                    FieldSortMode::ValueDesc(self.sort_value_idx),
                    "按值↓",
                );
                ui.selectable_value(
                    &mut self.sort,
                    FieldSortMode::ValueAsc(self.sort_value_idx),
                    "按值↑",
                );
            }
        });
        if value_names.len() > 1
            && matches!(
                self.sort,
                FieldSortMode::ValueAsc(_) | FieldSortMode::ValueDesc(_)
            )
        {
            ui.horizontal(|ui| {
                ui.label("排序依据");
                let prev = self.sort_value_idx;
                self.sort_value_idx = self.sort_value_idx.min(value_names.len() - 1);
                let cb_w = ui.available_width().clamp(110.0, 190.0);
                let mut picked: Option<usize> = None;
                ui_kit::combo_box_custom(
                    ui,
                    "pivot_sort_value",
                    &value_names[self.sort_value_idx],
                    cb_w,
                    |ui, close| {
                        for (i, name) in value_names.iter().enumerate() {
                            if ui_kit::combo_option_row(
                                ui,
                                name,
                                self.sort_value_idx == i,
                                (cb_w - 12.0).max(110.0),
                            )
                            .clicked()
                            {
                                picked = Some(i);
                                *close = true;
                            }
                        }
                    },
                );
                if let Some(i) = picked {
                    self.sort_value_idx = i;
                }
                if self.sort_value_idx != prev {
                    self.sort = match self.sort {
                        FieldSortMode::ValueAsc(_) => FieldSortMode::ValueAsc(self.sort_value_idx),
                        FieldSortMode::ValueDesc(_) => {
                            FieldSortMode::ValueDesc(self.sort_value_idx)
                        }
                        other => other,
                    };
                }
            });
        }
        if let Some(dates) = &mut self.date {
            dates.draw(ui);
        }
        if self.date.is_none() || self.label_filter.is_some() {
            self.draw_condition(ui, false);
        }
        if value_names.is_empty() {
            return;
        }
        if value_names.len() > 1 {
            ui.horizontal(|ui| {
                ui.label("筛选依据");
                let previous = self.filter_value_idx;
                self.filter_value_idx = self.filter_value_idx.min(value_names.len() - 1);
                let cb_w = ui.available_width().clamp(110.0, 190.0);
                let mut picked: Option<usize> = None;
                ui_kit::combo_box_custom(
                    ui,
                    "pivot_filter_value",
                    &value_names[self.filter_value_idx],
                    cb_w,
                    |ui, close| {
                        for (i, name) in value_names.iter().enumerate() {
                            if ui_kit::combo_option_row(
                                ui,
                                name,
                                self.filter_value_idx == i,
                                (cb_w - 12.0).max(110.0),
                            )
                            .clicked()
                            {
                                picked = Some(i);
                                *close = true;
                            }
                        }
                    },
                );
                if let Some(i) = picked {
                    self.filter_value_idx = i;
                }
                if self.filter_value_idx != previous {
                    if let Some(top) = &mut self.top_n {
                        top.value_idx = self.filter_value_idx;
                    }
                    if let Some((idx, _)) = &mut self.value_filter {
                        *idx = self.filter_value_idx;
                    }
                }
            });
        }
        self.draw_condition(ui, true);
    }

    fn draw_condition(&mut self, ui: &mut egui::Ui, by_value: bool) {
        #[derive(Clone, Copy, PartialEq)]
        enum Choice {
            All,
            Compare(CmpOp, bool),
            Rank(TopNKind),
        }
        let filter = if by_value {
            self.value_filter.as_ref().map(|(_, f)| f)
        } else {
            self.label_filter.as_ref()
        };
        let current = if let Some(f) = filter {
            Choice::Compare(f.rule.op, f.inverted)
        } else if by_value && let Some(t) = self.top_n {
            Choice::Rank(t.kind)
        } else {
            Choice::All
        };
        let label = match current {
            Choice::All => "无",
            Choice::Rank(TopNKind::Top) => "最大 N 项",
            Choice::Rank(TopNKind::Bottom) => "最小 N 项",
            Choice::Compare(op, inv) => OPERATORS
                .iter()
                .find(|o| o.0 == op && o.1 == inv)
                .map_or("", |entry| entry.2),
        };
        let mut chosen = current;
        ui.horizontal(|ui| {
            ui.label(if by_value { "值筛选" } else { "标签筛选" });
            let cb_w = ui.available_width().clamp(108.0, 190.0);
            ui_kit::combo_box_custom(ui, ("pivot_comparison", by_value), label, cb_w, |ui, close| {
                if ui_kit::combo_option_row(ui, "无", chosen == Choice::All, 120.0).clicked() {
                    chosen = Choice::All;
                    *close = true;
                }
                if by_value {
                    if ui_kit::combo_option_row(
                        ui,
                        "最大 N 项",
                        chosen == Choice::Rank(TopNKind::Top),
                        120.0,
                    )
                    .clicked()
                    {
                        chosen = Choice::Rank(TopNKind::Top);
                        *close = true;
                    }
                    if ui_kit::combo_option_row(
                        ui,
                        "最小 N 项",
                        chosen == Choice::Rank(TopNKind::Bottom),
                        120.0,
                    )
                    .clicked()
                    {
                        chosen = Choice::Rank(TopNKind::Bottom);
                        *close = true;
                    }
                }
                for &(op, inv, text, _) in
                    OPERATORS.iter().filter(|e| !by_value || !e.0.is_text())
                {
                    if ui_kit::combo_option_row(
                        ui,
                        text,
                        chosen == Choice::Compare(op, inv),
                        120.0,
                    )
                    .clicked()
                    {
                        chosen = Choice::Compare(op, inv);
                        *close = true;
                    }
                }
            });
        });
        if chosen != current {
            let mut condition = filter.cloned();
            if let Choice::Compare(op, inverted) = chosen {
                let c = condition.get_or_insert_with(|| PivotPredicate::new(op, ""));
                c.rule.op = op;
                c.inverted = inverted;
                if op == CmpOp::Between {
                    c.rule.val2.get_or_insert_default();
                } else {
                    c.rule.val2 = None;
                }
            } else {
                condition = None;
            }
            if by_value {
                self.value_filter = condition.map(|c| (self.filter_value_idx, c));
                self.top_n = if let Choice::Rank(kind) = chosen {
                    Some(TopNFilter {
                        kind,
                        ..self
                            .top_n
                            .unwrap_or(TopNFilter::items(kind, 10, self.filter_value_idx))
                    })
                } else {
                    None
                };
            } else {
                self.label_filter = condition;
            }
        }
        if by_value && let Some(top) = &mut self.top_n {
            ui.horizontal(|ui| {
                ui.add_space(4.0);
                ui.label("数量");
                ui.add(egui::TextEdit::singleline(&mut self.top_n_input).desired_width(64.0));
                rank_unit_control(ui, &mut top.mode);
            });
        }
        let pred = if by_value {
            self.value_filter.as_mut().map(|(_, f)| f)
        } else {
            self.label_filter.as_mut()
        };
        if let Some(f) = pred {
            ui.horizontal(|ui| {
                let avail = ui.available_width();
                let width = if f.rule.op == CmpOp::Between {
                    ((avail - 28.0) * 0.5).clamp(72.0, 114.0)
                } else {
                    avail.clamp(120.0, 256.0)
                };
                ui.add(
                    egui::TextEdit::singleline(&mut f.rule.val)
                        .hint_text(if by_value { "数值" } else { "标签" })
                        .desired_width(width),
                );
                if f.rule.op == CmpOp::Between {
                    ui.label("至");
                    ui.add(
                        egui::TextEdit::singleline(f.rule.val2.get_or_insert_default())
                            .desired_width(width),
                    );
                }
            });
        }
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
}

impl PivotFilterPopupState {
    #[cfg(test)]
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
        let items = self.distinct_items_for_col(&model, settings.col, &settings.group);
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
        let field_name = self.field_header_name(&model, settings.col);
        Some(GridFilterField::new(
            target,
            field_name,
            settings,
            items,
            has_dates.then_some(self.wb.date_system),
        ))
    }

    pub(crate) fn open_pivot_grid_filter(
        &mut self,
        pivot_id: u64,
        target: PivotFilterTarget,
        pos: Pos2,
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
            if fields.len() > 1
                && let Some(si) = self.source_sheet_index_of(model)
            {
                let names = sheetcore::pivot_engine::source_field_names(
                    self.wb.sheet(si),
                    model.spec.source,
                );
                choices = fields
                    .iter()
                    .enumerate()
                    .map(|(i, f)| {
                        let name = f
                            .col
                            .checked_sub(model.spec.source.1)
                            .and_then(|n| names.get(n as usize))
                            .cloned()
                            .unwrap_or_else(|| sheetcore::model::col_label(f.col));
                        (target_for(i), name)
                    })
                    .collect();
            }
        }
        let value_names = self
            .source_sheet_index_of(model)
            .map(|si| model.value_captions(self.wb.sheet(si)))
            .unwrap_or_default();
        self.pivot_ui.grid_filter = Some(PivotFilterPopupState {
            pivot_id,
            anchor_pos: pos,
            fields: vec![field],
            active: 0,
            choices,
            value_names,
        });
    }

    fn select_grid_filter_field(
        &mut self,
        st: &mut PivotFilterPopupState,
        pidx: usize,
        target: PivotFilterTarget,
    ) {
        if let Some(i) = st.fields.iter().position(|f| f.target == target) {
            st.active = i;
        } else if let Some(field) = self.grid_filter_field(pidx, target) {
            st.active = st.fields.len();
            st.fields.push(field);
        }
    }

    fn apply_grid_filters(&mut self, pidx: usize, st: &PivotFilterPopupState) {
        let mut changes = Vec::new();
        for field in &st.fields {
            if !field.valid() {
                return;
            }
            let settings = field.settings();
            if settings == field.original {
                continue;
            }
            if FieldFilterSettings::read(&self.wb.pivots[pidx], field.target).as_ref()
                != Some(&field.original)
            {
                self.status = "透视表字段已更改，请重新打开筛选菜单".into();
                return;
            }
            changes.push((field.target, settings));
        }
        if changes.is_empty() || self.edit_blocked() {
            return;
        }
        self.capture_pivot_undo_before();
        let model = &mut self.wb.pivots[pidx];
        model.ensure_ext_synced();
        for (target, settings) in changes {
            settings.write(model, target);
        }
        self.recompute_pivot_by_id(st.pivot_id, "更新透视表筛选与排序", true);
    }

    pub(crate) fn draw_pivot_grid_filter_popup(&mut self, ctx: &egui::Context) {
        let Some(mut st) = self.pivot_ui.grid_filter.take() else {
            return;
        };
        let Some(pidx) = self.wb.pivots.iter().position(|p| p.id == st.pivot_id) else {
            return;
        };
        let model = &self.wb.pivots[pidx];
        if model.target_sheet != self.sheet_idx || st.fields.is_empty() {
            return;
        }
        let target = st.fields[st.active].target;
        let is_page = matches!(target, PivotFilterTarget::PageFilter(_));
        let screen_h = ctx.screen_rect().height();
        let list_h = if is_page {
            (screen_h - 170.0).clamp(110.0, 236.0)
        } else {
            (screen_h - 285.0).clamp(95.0, 204.0)
        };
        let scroll_salt = match target {
            PivotFilterTarget::PageFilter(fi) => ("pgf_page_scroll", st.pivot_id, fi),
            PivotFilterTarget::RowField(fi) => ("pgf_row_scroll", st.pivot_id, fi),
            PivotFilterTarget::ColField(fi) => ("pgf_col_scroll", st.pivot_id, fi),
        };
        let mut chosen = target;
        let mut confirm = false;
        let mut close = false;
        let child_popup_open = ctx.memory(|m| m.any_popup_open());
        let pal = theme::palette();
        let screen = ctx.screen_rect();
        let popup_w = 276.0_f32.min((screen.width() - 24.0).max(220.0));
        let popup_id = egui::Id::new("pivot_grid_filter_popup");
        let last_h = ctx
            .data(|d| d.get_temp::<f32>(popup_id.with("h")))
            .unwrap_or(if is_page { 320.0 } else { 420.0 });
        let clamped_pos = Pos2::new(
            st.anchor_pos.x.clamp(
                screen.left() + 4.0,
                (screen.right() - popup_w - 20.0).max(screen.left() + 4.0),
            ),
            st.anchor_pos.y.clamp(
                screen.top() + 4.0,
                (screen.bottom() - last_h - 4.0).max(screen.top() + 4.0),
            ),
        );
        let area = egui::Area::new(popup_id)
            .order(egui::Order::Foreground)
            .fixed_pos(clamped_pos)
            .constrain(true)
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style())
                    .fill(pal.card_bg)
                    .stroke(Stroke::new(1.0_f32, pal.card_border))
                    .corner_radius(6.0)
                    .inner_margin(egui::Margin::same(8))
                    .show(ui, |ui| {
                        let width = popup_w;
                        ui.set_width(width);
                        if !st.choices.is_empty() {
                            ui.horizontal(|ui| {
                                ui.label("选择字段");
                                let current = st
                                    .choices
                                    .iter()
                                    .find(|(t, _)| *t == target)
                                    .map(|(_, n)| n.as_str())
                                    .unwrap_or("");
                                let cb_w = ui.available_width().clamp(110.0, 200.0);
                                ui_kit::combo_box_custom(
                                    ui,
                                    "pivot_filter_field",
                                    current,
                                    cb_w,
                                    |ui, close| {
                                        for (t, name) in &st.choices {
                                            if ui_kit::combo_option_row(
                                                ui,
                                                name,
                                                chosen == *t,
                                                (cb_w - 12.0).max(110.0),
                                            )
                                            .clicked()
                                            {
                                                chosen = *t;
                                                *close = true;
                                            }
                                        }
                                    },
                                );
                            });
                        }
                        let field = &mut st.fields[st.active];
                        let has_flt = field.has_active_filter();
                        let clear_lbl = format!("从「{}」中清除筛选", field.field_name);
                        if ui
                            .add_enabled(
                                has_flt,
                                egui::Button::new(egui::RichText::new(clear_lbl).size(11.0))
                                    .truncate(),
                            )
                            .clicked()
                        {
                            field.clear_field_filter();
                        }
                        if !is_page {
                            field.draw_sort_filter(ui, &st.value_names);
                            ui.separator();
                        }
                        if is_page && ui.checkbox(&mut field.page_multiple, "选择多项").changed() {
                            if !field.page_multiple && field.selected.len() != 1 {
                                field.selected = field.items.iter().map(|it| it.key.clone()).collect();
                                field.selection_changed = true;
                            }
                        }
                        let was_searching = !field.search.trim().is_empty();
                        if is_page && !field.page_multiple {
                            field.draw_single_page_items(ui, width, list_h, scroll_salt);
                        } else if !is_page
                            && field.search.trim().is_empty()
                            && let Some(ds) = field.date_system
                            && field.draw_date_tree_items(ui, width, list_h, scroll_salt, ds)
                        {
                            // 日期层次勾选树（年→月→日）已渲染
                        } else {
                            let list = ui_kit::filter_list_box(
                                ui,
                                ui_kit::FilterListConfig {
                                    scroll_salt,
                                    width,
                                    list_height: list_h,
                                    search_hint: "搜索筛选值…",
                                    empty_text: "无匹配项",
                                    row_height: 22.0,
                                },
                                &mut field.search,
                                &field.items,
                                |it| it.key.as_str(),
                                |it| it.label.as_str(),
                                pivot_item_matches_query,
                                &mut field.selected,
                            );
                            field.last_scroll_y = list.scroll_y;
                            field.selection_changed |= list.changed;
                        }
                        let is_searching = !field.search.trim().is_empty();
                        if !was_searching && is_searching {
                            field.pre_search_selected = Some(field.selected.clone());
                        } else if was_searching && !is_searching {
                            field.pre_search_selected = None;
                            field.append_search = false;
                        }
                        if is_searching && (!is_page || field.page_multiple) {
                            ui.checkbox(&mut field.append_search, "将当前所选内容添加到筛选器")
                                .on_hover_text("勾选后保留已选项目并将当前搜索匹配项合并到筛选结果");
                        }

                        let valid = st.fields.iter().all(GridFilterField::valid);
                        ui_kit::footer(ui, |ui| {
                            if ui_kit::secondary_button(ui, "取消").clicked() {
                                close = true;
                            }
                            let ok = ui.add_enabled_ui(valid, |ui| {
                                ui_kit::primary_button(ui, "确定")
                            });
                            confirm = ok.inner.clicked();
                            if !valid {
                                ok.response.on_disabled_hover_text(
                                    "至少勾选一项并填写完整条件。区间从小到大输入，项目数量须为正整数。",
                                );
                            }
                        });
                    });
            });
        ctx.data_mut(|d| d.insert_temp(popup_id.with("h"), area.response.rect.height()));
        if !child_popup_open {
            close |= ctx.input(|i| i.key_pressed(egui::Key::Escape));
            if ctx.input(|i| {
                i.pointer.primary_pressed()
                    && i.pointer
                        .interact_pos()
                        .is_some_and(|p| !area.response.rect.contains(p))
            }) {
                self.pivot_ui.grid_filter_closed_pass = ctx.cumulative_pass_nr();
                close = true;
            }
        }
        if close {
            return;
        }
        if confirm {
            self.apply_grid_filters(pidx, &st);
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
        app.apply_grid_filters(0, &menu);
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
        app.apply_grid_filters(0, &menu);
        assert_eq!(app.undo.depth(), depth);
        menu.fields[menu.active].selected.insert("Tea".into());
        menu.fields[menu.active].value_filter = Some((0, PivotPredicate::new(CmpOp::Gt, "1")));
        app.select_grid_filter_field(&mut menu, 0, PivotFilterTarget::RowField(0));
        assert_eq!(menu.active_field().sort, FieldSortMode::PinyinDesc);
        app.apply_grid_filters(0, &menu);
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
                |ctx| app.draw_pivot_grid_filter_popup(ctx),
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
        fn label_choice(output: &egui::FullOutput, row: &str, text: &str) -> Pos2 {
            let row_y = label_position(output, row).y;
            fn collect(shape: &egui::Shape, text: &str, out: &mut Vec<Pos2>) {
                match shape {
                    egui::Shape::Text(t) if t.galley.text() == text => {
                        out.push(Rect::from_min_size(t.pos, t.galley.size()).center())
                    }
                    egui::Shape::Vec(children) => {
                        children.iter().for_each(|s| collect(s, text, out))
                    }
                    _ => {}
                }
            }
            let mut positions = Vec::new();
            for s in &output.shapes {
                collect(&s.shape, text, &mut positions);
            }
            positions
                .into_iter()
                .min_by(|a, b| (a.y - row_y).abs().total_cmp(&(b.y - row_y).abs()))
                .expect("filter selector")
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
        let depth = app.undo.depth();
        let output = click(&mut app, label_position(&output, "Z→A"));
        assert_eq!(
            app.pivot_ui
                .grid_filter
                .as_ref()
                .unwrap()
                .active_field()
                .sort,
            FieldSortMode::PinyinDesc
        );
        click(&mut app, label_position(&output, "取消"));
        assert!(app.pivot_ui.grid_filter.is_none());
        assert_eq!(
            app.wb.pivots[0].options.row_ext[1].sort,
            FieldSortMode::PinyinAsc
        );
        assert_eq!(app.undo.depth(), depth);

        app.open_pivot_grid_filter(pid, PivotFilterTarget::RowField(1), egui::pos2(50.0, 50.0));
        draw(&mut app, vec![]);
        let output = draw(&mut app, vec![]);
        let output = click(&mut app, label_choice(&output, "标签筛选", "无"));
        let output = click(&mut app, label_position(&output, "包含"));
        click(&mut app, label_position(&output, "标签"));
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
        assert_eq!(app.undo.depth().0, depth.0 + 1);

        // A native date axis offers its date menu and preserves the time of day.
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
        let output = click(&mut app, label_choice(&output, "日期筛选", "无"));
        let output = click(&mut app, label_position(&output, "等于"));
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
}
