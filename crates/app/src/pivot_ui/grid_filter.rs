use super::*;
use crate::filter_choices::{ChoiceAction, choice_header};
use crate::i18n::{is_en, pick};
use crate::ui_icons::{self, Icon};
use sheetcore::pivot_field_filter::{PivotPredicate, operator_label};
use sheetcore::sort_filter::CmpOp;
use std::collections::{HashMap, HashSet};

mod date;
mod dialogs;
pub(super) mod scope;

use date::{DateDraft, DateSubmenuAction, draw_date_view_toggle};
use dialogs::{
    LABEL_MENU_GROUPS, PillAction, PivotFilterSubmenu, PivotRuleDialog, RuleDialogOutcome,
    VALUE_MENU_GROUPS, draw_active_rule_pills, draw_rule_dialog, item_date_ymd, menu_row,
    menu_separator,
};
use scope::{PendingScope, ScopeJob};
use sheetcore::pivot_engine::has_filter_outside_field;
use sheetcore::pivot_field_filter::date::{DateFilter, format_input};

const SUBTOTAL_STRIP_H: f32 = 34.0;

/// 分类汇总条：整行以主题色调底纹与普通菜单行区分，当前位置在分段选择器里高亮。
fn draw_subtotal_strip(ui: &mut egui::Ui, width: f32, current: SubtotalPos) -> Option<SubtotalPos> {
    let pal = theme::palette();
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, SUBTOTAL_STRIP_H), Sense::hover());
    let tint = if pal.theme.is_dark() { 0.20 } else { 0.12 };
    ui.painter().rect_filled(
        rect.shrink2(Vec2::new(6.0, 1.0)),
        4.0,
        ui_kit::lerp_color(pal.card_bg, pal.accent, tint),
    );
    ui_icons::draw_mono(
        ui.painter(),
        Rect::from_center_size(Pos2::new(rect.left() + 17.0, rect.center().y), Vec2::splat(14.0)),
        Icon::Sum,
        pal.accent,
    );
    let inner = Rect::from_min_max(
        Pos2::new(rect.left() + 36.0, rect.top() + 2.0),
        Pos2::new(rect.right() - 10.0, rect.bottom() - 2.0),
    );
    let mut row = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(inner)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    row.label(
        egui::RichText::new(pick("分类汇总", "Subtotals"))
            .size(12.0)
            .strong()
            .color(pal.text),
    )
    .on_hover_text(pick(
        "设置整张透视表的分类汇总显示位置",
        "Set where subtotals appear across the whole PivotTable",
    ));
    // 靠右排布时按从右到左摆放，因此选项倒序给出，屏幕上仍是「底部、顶部、不显示」。
    row.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
        ui_kit::dialog_segmented_pills(
            ui,
            Some(current),
            &[
                (SubtotalPos::Off, pick("不显示", "Off")),
                (SubtotalPos::Top, pick("顶部", "Top")),
                (SubtotalPos::Bottom, pick("底部", "Bottom")),
            ],
        )
    })
    .inner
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
    ui_kit::paint_tristate_check(ui.painter(), cb, pal, checked, mixed && !checked);

    // Right side: either hover "仅此" pill OR muted count
    let mut text_right = rect.right() - 6.0;
    let mut only_clicked = false;
    if let Some(or) = only_resp {
        let oh = or.hovered();
        let bg = if oh { pal.accent } else { pal.accent_tint };
        let fg = if oh { pal.on_accent() } else { pal.accent };
        ui.painter().rect_filled(only_rect, 8.0, bg);
        ui.painter().text(
            only_rect.center(),
            Align2::CENTER_CENTER,
            only_lbl,
            FontId::proportional(11.0),
            fg,
        );
        only_clicked = or
            .on_hover_text(pick("仅勾选此项（取消其余全部项）", "Select only this item"))
            .clicked();
        text_right = only_rect.left() - 4.0;
    } else if let Some(cnt) = count_str {
        let g = ui.painter().layout_no_wrap(
            cnt.to_owned(),
            FontId::proportional(11.0),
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
                        if ui_kit::close_icon_button_sized(
                            ui, Vec2::splat(16.0), pick("清空搜索", "Clear search"),
                        ).clicked() {
                            search.clear();
                        }
                    } else {
                        let (ir, _) = ui.allocate_exact_size(Vec2::splat(16.0), Sense::hover());
                        ui_icons::draw_mono(ui.painter(), ir.shrink(1.0), Icon::Find, pal.text_weak);
                    }
                    let edit_w = ui.available_width().max(60.0);
                    let te = ui_kit::singleline_edit(ui, search, |te| {
                        te.frame(false)
                            .desired_width(edit_w)
                            .font(FontId::proportional(12.0))
                            .hint_text(hint)
                    });
                    if *focus_search {
                        te.request_focus();
                        *focus_search = false;
                    }
                    if allow_enter && ui_kit::text_edit_enter_submitted(ui, &te) {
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
    if saved_are_inclusions {
        let keep: HashSet<&str> = saved.iter().map(String::as_str).collect();
        return items
            .iter()
            .filter(|it| keep.is_empty() || member_is_selected(&it.key, &keep))
            .map(|it| it.key.clone())
            .collect();
    }
    let hidden: sheetcore::pivot::MemberSelection<'_> = saved.iter().map(String::as_str).collect();
    items
        .iter()
        .filter(|it| !hidden.contains(&it.key))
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
struct DateDayNode {
    day: u32,
    item_idx: usize,
    has_dup_day: bool,
    count_label: Option<String>,
}

#[derive(Clone, Debug)]
struct DateMonthNode {
    month: u32,
    days: Vec<DateDayNode>,
    count_label: Option<String>,
}

#[derive(Clone, Debug)]
struct DateYearNode {
    year: i32,
    item_indices: Vec<usize>,
    months: Vec<DateMonthNode>,
    count_label: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DateTreeRow {
    Year { yi: usize },
    Month { yi: usize, mi: usize },
    Day { yi: usize, mi: usize, di: usize },
    NonDate { item_idx: usize },
}

#[derive(Clone, Debug, Default)]
struct DateTreeCache {
    valid: bool,
    cached_query: String,
    cached_date_system_1904: bool,
    cached_expand_rev: u64,
    flat_valid: bool,
    counts_valid: bool,
    cached_sel_rev: u64,
    cached_sel_len: usize,
    years: Vec<DateYearNode>,
    total_months: usize,
    all_fully_expanded: bool,
    any_expanded: bool,
    non_dates: Vec<usize>,
    visible_indices: Vec<usize>,
    flat_rows: Vec<DateTreeRow>,
    vis_sel: usize,
    year_sel: Vec<usize>,
    month_sel: Vec<Vec<usize>>,
    tree_rebuilds: usize,
    flat_rebuilds: usize,
    count_rebuilds: usize,
}

#[derive(Clone, Debug, Default)]
struct FlatChecklistCache {
    valid: bool,
    cached_query: String,
    is_unfiltered: bool,
    matched: Vec<usize>,
    counts_valid: bool,
    cached_sel_rev: u64,
    cached_sel_len: usize,
    matched_checked: usize,
    total_sel: usize,
    filter_rebuilds: usize,
    count_rebuilds: usize,
}

#[derive(Clone, Debug)]
pub(super) struct GridFilterField {
    pub(super) target: PivotFilterTarget,
    pub(super) field_name: String,
    original: FieldFilterSettings,
    pub(super) items: Vec<DistinctFieldItem>,
    // Rebuilt with the field whenever a candidate snapshot is replaced.
    preview: dialogs::RulePreview,
    item_counts: HashMap<String, u32>,
    item_dates: Vec<Option<(i32, u32, u32)>>,
    has_date_items: bool,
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
    date_expand_rev: u64,
    date_cache: DateTreeCache,
    flat_cache: FlatChecklistCache,
    pub(super) value_filter: Option<(usize, PivotPredicate)>,
    pub(super) sort_value_idx: usize,
    pub(super) filter_value_idx: usize,
    pub(super) last_scroll_y: f32,
    /// 其他字段筛选之后仍有记录的候选项下标（升序）；`None` 表示不受其他字段限制。
    scope: Option<Vec<usize>>,
    pending_scope: Option<PendingScope>,
    scope_unavailable: bool,
}

/// 筛选列表上方靠右的次要操作行（展开/折叠、仅选结果）。
fn draw_list_tools(ui: &mut egui::Ui, width: f32, content: impl FnOnce(&mut egui::Ui)) {
    ui.horizontal(|ui| {
        ui.add_space(8.0);
        ui.set_width((width - 16.0).max(120.0));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            content(ui);
        });
    });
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
        let item_dates: Vec<Option<(i32, u32, u32)>> = if let Some(sys) = dates {
            items.iter().map(|it| item_date_ymd(it, sys)).collect()
        } else {
            Vec::new()
        };
        let has_date_items = item_dates.iter().any(Option::is_some);
        let has_date_tree = has_date_items;
        Self {
            target,
            field_name,
            label_filter: original.label_filter.clone(),
            date: if is_page {
                None
            } else {
                dates.map(|sys| DateDraft::new(sys, original.date_filter))
            },
            date_system: dates,
            date_tree_mode: has_date_tree,
            expanded_years: HashSet::new(),
            expanded_months: HashSet::new(),
            date_expand_rev: 0,
            date_cache: DateTreeCache::default(),
            flat_cache: FlatChecklistCache::default(),
            value_filter: original.value_filter.clone(),
            page_multiple: original.page_multiple
                || (!original.items.is_empty() && is_page && selected.len() > 1),
            original,
            items,
            preview: Default::default(),
            item_counts,
            item_dates,
            has_date_items,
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
            scope: None,
            pending_scope: None,
            scope_unavailable: false,
        }
    }

    fn mark_selection_changed(&mut self) {
        self.selection_changed = true;
        self.selection_rev = self.selection_rev.wrapping_add(1);
    }

    fn mark_date_expand_changed(&mut self) {
        self.date_expand_rev = self.date_expand_rev.wrapping_add(1);
    }

    fn ensure_flat_query_cache(&mut self) {
        if self.flat_cache.valid && self.flat_cache.cached_query == self.search {
            return;
        }
        let searching = !self.search.trim().is_empty();
        self.flat_cache.matched.clear();
        if searching {
            for pos in 0..self.scope_len() {
                let i = self.scope_index(pos);
                if pivot_item_matches_query(&self.items[i], &self.search) {
                    self.flat_cache.matched.push(i);
                }
            }
            self.flat_cache.is_unfiltered = false;
        } else if let Some(scope) = &self.scope {
            self.flat_cache.matched.extend_from_slice(scope);
            self.flat_cache.is_unfiltered = false;
        } else {
            self.flat_cache.is_unfiltered = true;
        }
        self.flat_cache.cached_query.clear();
        self.flat_cache.cached_query.push_str(&self.search);
        self.flat_cache.valid = true;
        self.flat_cache.counts_valid = false;
        self.flat_cache.filter_rebuilds += 1;
    }

    fn ensure_flat_counts_cache(&mut self) {
        self.ensure_flat_query_cache();
        if self.flat_cache.counts_valid
            && self.flat_cache.cached_sel_rev == self.selection_rev
            && self.flat_cache.cached_sel_len == self.selected.len()
        {
            return;
        }
        let total_sel = self.count_in_scope(&self.selected);
        let matched_checked = if self.flat_cache.is_unfiltered {
            total_sel
        } else {
            self.flat_cache
                .matched
                .iter()
                .filter(|&&i| self.selected.contains(&self.items[i].key))
                .count()
        };
        self.flat_cache.total_sel = total_sel;
        self.flat_cache.matched_checked = matched_checked;
        self.flat_cache.cached_sel_rev = self.selection_rev;
        self.flat_cache.cached_sel_len = self.selected.len();
        self.flat_cache.counts_valid = true;
        self.flat_cache.count_rebuilds += 1;
    }

    fn ensure_date_tree_cache(&mut self, date_system: sheetcore::model::DateSystem) {
        let is_1904 = date_system.is_1904();
        let query_dirty = !self.date_cache.valid
            || self.date_cache.cached_query != self.search
            || self.date_cache.cached_date_system_1904 != is_1904;

        if query_dirty {
            if self.item_dates.len() != self.items.len()
                || self.date_system.is_none_or(|ds| ds.is_1904() != is_1904)
            {
                self.item_dates = self
                    .items
                    .iter()
                    .map(|it| item_date_ymd(it, date_system))
                    .collect();
                self.refresh_has_date_items();
                self.date_system = Some(date_system);
            }
            let mut tree: std::collections::BTreeMap<
                i32,
                std::collections::BTreeMap<u32, Vec<(u32, usize)>>,
            > = std::collections::BTreeMap::new();
            let mut non_dates: Vec<usize> = Vec::new();
            let searching = !self.search.trim().is_empty();
            for pos in 0..self.scope_len() {
                let idx = self.scope_index(pos);
                if searching && !pivot_item_matches_query(&self.items[idx], &self.search) {
                    continue;
                }
                if let Some((y, m, d)) = self.item_dates[idx] {
                    tree.entry(y).or_default().entry(m).or_default().push((d, idx));
                } else {
                    non_dates.push(idx);
                }
            }
            let mut years = Vec::with_capacity(tree.len());
            let mut visible_indices = Vec::new();
            for (year, months_map) in tree {
                let mut year_indices = Vec::new();
                let mut year_cnt = 0u64;
                let mut months = Vec::with_capacity(months_map.len());
                for (month, mut raw_days) in months_map {
                    raw_days.sort_by_key(|&(d, idx)| (d, idx));
                    let mut month_cnt = 0u64;
                    let mut days = Vec::with_capacity(raw_days.len());
                    for (pos, &(day, item_idx)) in raw_days.iter().enumerate() {
                        let dup_prev = pos > 0 && raw_days[pos - 1].0 == day;
                        let dup_next = pos + 1 < raw_days.len() && raw_days[pos + 1].0 == day;
                        let item_cnt = self
                            .item_counts
                            .get(&self.items[item_idx].key)
                            .copied()
                            .unwrap_or(0);
                        month_cnt += u64::from(item_cnt);
                        year_indices.push(item_idx);
                        visible_indices.push(item_idx);
                        days.push(DateDayNode {
                            day,
                            item_idx,
                            has_dup_day: dup_prev || dup_next,
                            count_label: (item_cnt > 0)
                                .then(|| ui_kit::format_count(u64::from(item_cnt))),
                        });
                    }
                    year_cnt += month_cnt;
                    months.push(DateMonthNode {
                        month,
                        days,
                        count_label: (month_cnt > 0).then(|| ui_kit::format_count(month_cnt)),
                    });
                }
                years.push(DateYearNode {
                    year,
                    item_indices: year_indices,
                    months,
                    count_label: (year_cnt > 0).then(|| ui_kit::format_count(year_cnt)),
                });
            }
            visible_indices.extend(non_dates.iter().copied());

            self.date_cache.total_months = years.iter().map(|yn| yn.months.len()).sum();
            self.date_cache.years = years;
            self.date_cache.non_dates = non_dates;
            self.date_cache.visible_indices = visible_indices;
            self.date_cache.cached_query.clear();
            self.date_cache.cached_query.push_str(&self.search);
            self.date_cache.cached_date_system_1904 = is_1904;
            self.date_cache.valid = true;
            self.date_cache.flat_valid = false;
            self.date_cache.counts_valid = false;
            self.date_cache.tree_rebuilds += 1;
        }

        if !self.date_cache.flat_valid || self.date_cache.cached_expand_rev != self.date_expand_rev {
            let searching = !self.search.trim().is_empty();
            self.date_cache.flat_rows.clear();
            let mut all_fully_expanded = !self.date_cache.years.is_empty();
            let mut any_expanded = false;
            for (yi, ynode) in self.date_cache.years.iter().enumerate() {
                self.date_cache.flat_rows.push(DateTreeRow::Year { yi });
                let year_is_open = self.expanded_years.contains(&ynode.year);
                if year_is_open {
                    any_expanded = true;
                } else {
                    all_fully_expanded = false;
                }
                let y_exp = searching || year_is_open;
                if y_exp {
                    for (mi, mnode) in ynode.months.iter().enumerate() {
                        self.date_cache.flat_rows.push(DateTreeRow::Month { yi, mi });
                        let month_is_open = self.expanded_months.contains(&(ynode.year, mnode.month));
                        if month_is_open {
                            any_expanded = true;
                        } else {
                            all_fully_expanded = false;
                        }
                        let m_exp = searching || month_is_open;
                        if m_exp {
                            for di in 0..mnode.days.len() {
                                self.date_cache
                                    .flat_rows
                                    .push(DateTreeRow::Day { yi, mi, di });
                            }
                        }
                    }
                } else if !ynode.months.is_empty() {
                    all_fully_expanded = false;
                    if !any_expanded
                        && ynode
                            .months
                            .iter()
                            .any(|m| self.expanded_months.contains(&(ynode.year, m.month)))
                    {
                        any_expanded = true;
                    }
                }
            }
            for &item_idx in &self.date_cache.non_dates {
                self.date_cache
                    .flat_rows
                    .push(DateTreeRow::NonDate { item_idx });
            }
            self.date_cache.all_fully_expanded = all_fully_expanded;
            self.date_cache.any_expanded = any_expanded;
            self.date_cache.cached_expand_rev = self.date_expand_rev;
            self.date_cache.flat_valid = true;
            self.date_cache.flat_rebuilds += 1;
        }

        if !self.date_cache.counts_valid
            || self.date_cache.cached_sel_rev != self.selection_rev
            || self.date_cache.cached_sel_len != self.selected.len()
        {
            let mut vis_sel = 0usize;
            self.date_cache.year_sel.clear();
            self.date_cache.month_sel.clear();
            for ynode in &self.date_cache.years {
                let mut y_cnt = 0usize;
                let mut m_counts = Vec::with_capacity(ynode.months.len());
                for mnode in &ynode.months {
                    let mut m_cnt = 0usize;
                    for dnode in &mnode.days {
                        if self.selected.contains(&self.items[dnode.item_idx].key) {
                            m_cnt += 1;
                        }
                    }
                    y_cnt += m_cnt;
                    m_counts.push(m_cnt);
                }
                vis_sel += y_cnt;
                self.date_cache.year_sel.push(y_cnt);
                self.date_cache.month_sel.push(m_counts);
            }
            for &idx in &self.date_cache.non_dates {
                if self.selected.contains(&self.items[idx].key) {
                    vis_sel += 1;
                }
            }
            self.date_cache.vis_sel = vis_sel;
            self.date_cache.cached_sel_rev = self.selection_rev;
            self.date_cache.cached_sel_len = self.selected.len();
            self.date_cache.counts_valid = true;
            self.date_cache.count_rebuilds += 1;
        }
    }

    pub(super) fn has_active_filter(&self) -> bool {
        self.selected.len() < self.items.len()
            || self.top_n.is_some()
            || self.label_filter.is_some()
            || self.date.as_ref().and_then(DateDraft::value).is_some()
            || self.value_filter.is_some()
    }

    pub(super) fn has_committed_filter(&self) -> bool {
        !self.original.items.is_empty()
            || self.original.top_n.is_some()
            || self.original.label_filter.is_some()
            || self.original.date_filter.is_some()
            || self.original.value_filter.is_some()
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
        let matched_checked: HashSet<String> = (0..self.scope_len())
            .map(|pos| &self.items[self.scope_index(pos)])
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

    /// 确定后在当前候选列表中保持勾选的项目数（不含被其他字段筛掉、列表中看不到的项目）。
    fn effective_selected_count(&self) -> usize {
        let is_single_page =
            matches!(self.target, PivotFilterTarget::PageFilter(_)) && !self.page_multiple;
        if is_single_page || self.search.trim().is_empty() {
            if self.scope.is_none() {
                return self.selected.len();
            }
            if self.flat_cache.valid
                && self.flat_cache.counts_valid
                && self.flat_cache.cached_sel_rev == self.selection_rev
                && self.flat_cache.cached_sel_len == self.selected.len()
            {
                return self.flat_cache.total_sel;
            }
            if self.date_cache.valid
                && self.date_cache.cached_query.trim().is_empty()
                && self.date_cache.counts_valid
                && self.date_cache.cached_sel_rev == self.selection_rev
                && self.date_cache.cached_sel_len == self.selected.len()
            {
                return self.date_cache.vis_sel;
            }
            return self.count_in_scope(&self.selected);
        }
        if !self.append_search {
            if self.flat_cache.valid
                && self.flat_cache.cached_query == self.search
                && self.flat_cache.counts_valid
                && self.flat_cache.cached_sel_rev == self.selection_rev
                && self.flat_cache.cached_sel_len == self.selected.len()
            {
                return self.flat_cache.matched_checked;
            }
            if self.date_cache.valid
                && self.date_cache.cached_query == self.search
                && self.date_cache.counts_valid
                && self.date_cache.cached_sel_rev == self.selection_rev
                && self.date_cache.cached_sel_len == self.selected.len()
            {
                return self.date_cache.vis_sel;
            }
            if self.flat_cache.valid && self.flat_cache.cached_query == self.search {
                return self
                    .flat_cache
                    .matched
                    .iter()
                    .filter(|&&i| self.selected.contains(&self.items[i].key))
                    .count();
            }
            if self.date_cache.valid && self.date_cache.cached_query == self.search {
                return self
                    .date_cache
                    .visible_indices
                    .iter()
                    .filter(|&&i| self.selected.contains(&self.items[i].key))
                    .count();
            }
            return (0..self.scope_len())
                .map(|pos| &self.items[self.scope_index(pos)])
                .filter(|it| {
                    self.selected.contains(&it.key) && pivot_item_matches_query(it, &self.search)
                })
                .count();
        }
        let base = self.pre_search_selected.as_ref().unwrap_or(&self.selected);
        let extra = if self.flat_cache.valid && self.flat_cache.cached_query == self.search {
            self.flat_cache
                .matched
                .iter()
                .filter(|&&i| {
                    let k = &self.items[i].key;
                    self.selected.contains(k) && !base.contains(k)
                })
                .count()
        } else if self.date_cache.valid && self.date_cache.cached_query == self.search {
            self.date_cache
                .visible_indices
                .iter()
                .filter(|&&i| {
                    let k = &self.items[i].key;
                    self.selected.contains(k) && !base.contains(k)
                })
                .count()
        } else {
            (0..self.scope_len())
                .map(|pos| &self.items[self.scope_index(pos)])
                .filter(|it| {
                    self.selected.contains(&it.key)
                        && !base.contains(&it.key)
                        && pivot_item_matches_query(it, &self.search)
                })
                .count()
        };
        self.count_in_scope(base) + extra
    }

    fn valid(&self) -> bool {
        // 其他字段的筛选可能让本字段可见的项目恰好全部未勾选。用户没有改动勾选时不拦截其余操作。
        let untouched_scope =
            self.scope.is_some() && !self.selection_changed && self.search.trim().is_empty();
        !self.choice_waiting_for_counts()
            && (untouched_scope || self.effective_selected_count() > 0 || self.scope_len() == 0)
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

    /// WPS 日期层次勾选树（年 → 月 → 日；支持搜索自动展开、展开/折叠全部、反选与仅此；全虚拟化 `show_rows`）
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
        if self.search.trim().is_empty() {
            if self.item_dates.len() != self.items.len()
                || self.date_system.is_none_or(|ds| ds.is_1904() != date_system.is_1904())
            {
                self.item_dates = self
                    .items
                    .iter()
                    .map(|it| item_date_ymd(it, date_system))
                    .collect();
                self.refresh_has_date_items();
                self.date_system = Some(date_system);
            }
            if !self.has_date_items {
                return (false, false);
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

        self.ensure_date_tree_cache(date_system);
        let searching = !self.search.trim().is_empty();
        if !searching && self.date_cache.years.is_empty() {
            return (false, enter_pressed);
        }

        let vis_len = self.date_cache.visible_indices.len();
        let vis_sel = self.date_cache.vis_sel;
        let all_fully_expanded = self.date_cache.all_fully_expanded;
        let any_expanded = self.date_cache.any_expanded;

        let mut expand_all_clicked = false;
        let mut collapse_all_clicked = false;

        // 顶部快捷栏：与普通筛选同一组 (全选) / 重复项 / 唯一项 / 反选
        let bulk = self.draw_choice_header(ui, width, pick("(全选)", "(Select All)"), vis_sel, vis_len);
        // 一键展开/折叠全部（年→月→日）
        if !searching && !self.date_cache.years.is_empty() {
            draw_list_tools(ui, width, |ui| {
                let partial = any_expanded && !all_fully_expanded;
                if any_expanded {
                    let col_lbl = if partial {
                        pick("折叠", "Collapse")
                    } else {
                        pick("全部折叠", "Collapse All")
                    };
                    if ui_kit::small_action(ui, col_lbl)
                        .on_hover_text(pick(
                            "一键折叠全部年/月/日层级",
                            "Collapse all year/month/day levels",
                        ))
                        .clicked()
                    {
                        collapse_all_clicked = true;
                    }
                }
                if !all_fully_expanded {
                    let exp_lbl = if partial {
                        pick("展开", "Expand")
                    } else {
                        pick("全部展开", "Expand All")
                    };
                    if ui_kit::small_action(ui, exp_lbl)
                        .on_hover_text(pick(
                            "一键展开全部年/月/日层级",
                            "Expand all year/month/day levels",
                        ))
                        .clicked()
                    {
                        expand_all_clicked = true;
                    }
                }
            });
        }

        if let Some(action) = bulk {
            self.apply_choice_action(action);
        }
        if collapse_all_clicked {
            self.expanded_years.clear();
            self.expanded_months.clear();
            self.mark_date_expand_changed();
        } else if expand_all_clicked {
            for ynode in &self.date_cache.years {
                self.expanded_years.insert(ynode.year);
                for mnode in &ynode.months {
                    self.expanded_months.insert((ynode.year, mnode.month));
                }
            }
            self.mark_date_expand_changed();
        }
        if bulk.is_some() || expand_all_clicked || collapse_all_clicked {
            self.ensure_date_tree_cache(date_system);
        }
        ui.add_space(3.0);

        enum DateTreeAction {
            ToggleYearExpand(i32),
            ToggleMonthExpand(i32, u32),
            YearOnly(usize),
            YearToggle(usize, bool),
            MonthOnly(usize, usize),
            MonthToggle(usize, usize, bool),
            ItemOnly(usize),
            ItemToggle(usize, bool),
        }
        let mut pending_action: Option<DateTreeAction> = None;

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
                ui.spacing_mut().item_spacing.y = 1.0;
                ui_kit::style_list_scrollbar(ui);
                if self.date_cache.flat_rows.is_empty() {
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
                let flat_len = self.date_cache.flat_rows.len();
                let en = is_en();
                let sc = egui::ScrollArea::vertical()
                    .id_salt((salt, "date_tree"))
                    .auto_shrink([false, false])
                    .max_height(height)
                    .min_scrolled_height(height.min(110.0))
                    .scroll_bar_visibility(
                        egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded,
                    )
                    .show_rows(ui, 21.0, flat_len, |ui, row_range| {
                        ui.set_min_width(inner_w);
                        for row_i in row_range {
                            match self.date_cache.flat_rows[row_i] {
                                DateTreeRow::Year { yi } => {
                                    let ynode = &self.date_cache.years[yi];
                                    let y = ynode.year;
                                    let y_len = ynode.item_indices.len();
                                    let y_sel = self.date_cache.year_sel[yi];
                                    let y_all = y_len > 0 && y_sel == y_len;
                                    let y_mix = y_sel > 0 && y_sel < y_len;
                                    let y_exp = searching || self.expanded_years.contains(&y);
                                    let y_lbl = if en {
                                        y.to_string()
                                    } else {
                                        format!("{y}年")
                                    };
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 2.0;
                                        if tree_caret_button(ui, y_exp) && !searching {
                                            pending_action =
                                                Some(DateTreeAction::ToggleYearExpand(y));
                                        }
                                        let (tog, only) = pivot_checklist_row(
                                            ui,
                                            ("yr", y),
                                            &y_lbl,
                                            ynode.count_label.as_deref(),
                                            y_all,
                                            y_mix,
                                            21.0,
                                            true,
                                        );
                                        if only {
                                            pending_action = Some(DateTreeAction::YearOnly(yi));
                                        } else if tog {
                                            pending_action =
                                                Some(DateTreeAction::YearToggle(yi, y_all));
                                        }
                                    });
                                }
                                DateTreeRow::Month { yi, mi } => {
                                    let ynode = &self.date_cache.years[yi];
                                    let mnode = &ynode.months[mi];
                                    let y = ynode.year;
                                    let m = mnode.month;
                                    let m_len = mnode.days.len();
                                    let m_sel = self.date_cache.month_sel[yi][mi];
                                    let m_all = m_len > 0 && m_sel == m_len;
                                    let m_mix = m_sel > 0 && m_sel < m_len;
                                    let m_exp =
                                        searching || self.expanded_months.contains(&(y, m));
                                    let m_lbl = if en {
                                        format!("M{m}")
                                    } else {
                                        format!("{m}月")
                                    };
                                    ui.horizontal(|ui| {
                                        ui.add_space(16.0);
                                        ui.spacing_mut().item_spacing.x = 2.0;
                                        if tree_caret_button(ui, m_exp) && !searching {
                                            pending_action =
                                                Some(DateTreeAction::ToggleMonthExpand(y, m));
                                        }
                                        let (tog, only) = pivot_checklist_row(
                                            ui,
                                            ("mo", y, m),
                                            &m_lbl,
                                            mnode.count_label.as_deref(),
                                            m_all,
                                            m_mix,
                                            21.0,
                                            true,
                                        );
                                        if only {
                                            pending_action =
                                                Some(DateTreeAction::MonthOnly(yi, mi));
                                        } else if tog {
                                            pending_action =
                                                Some(DateTreeAction::MonthToggle(yi, mi, m_all));
                                        }
                                    });
                                }
                                DateTreeRow::Day { yi, mi, di } => {
                                    let dnode = &self.date_cache.years[yi].months[mi].days[di];
                                    let idx = dnode.item_idx;
                                    let it = &self.items[idx];
                                    let on = self.selected.contains(&it.key);
                                    let day_lbl_owned: String;
                                    let day_lbl: &str = if dnode.has_dup_day {
                                        it.label.as_str()
                                    } else if en {
                                        day_lbl_owned = dnode.day.to_string();
                                        &day_lbl_owned
                                    } else {
                                        day_lbl_owned = format!("{}日", dnode.day);
                                        &day_lbl_owned
                                    };
                                    ui.horizontal(|ui| {
                                        ui.add_space(36.0);
                                        let (tog, only) = pivot_checklist_row(
                                            ui,
                                            ("day", idx),
                                            day_lbl,
                                            dnode.count_label.as_deref(),
                                            on,
                                            false,
                                            21.0,
                                            true,
                                        );
                                        if only {
                                            pending_action = Some(DateTreeAction::ItemOnly(idx));
                                        } else if tog {
                                            pending_action =
                                                Some(DateTreeAction::ItemToggle(idx, on));
                                        }
                                    });
                                }
                                DateTreeRow::NonDate { item_idx } => {
                                    let it = &self.items[item_idx];
                                    let on = self.selected.contains(&it.key);
                                    let cnt_s = self.count_label(&it.key);
                                    let (tog, only) = pivot_checklist_row(
                                        ui,
                                        ("nd", item_idx),
                                        &it.label,
                                        cnt_s.as_deref(),
                                        on,
                                        false,
                                        21.0,
                                        true,
                                    );
                                    if only {
                                        pending_action = Some(DateTreeAction::ItemOnly(item_idx));
                                    } else if tog {
                                        pending_action =
                                            Some(DateTreeAction::ItemToggle(item_idx, on));
                                    }
                                }
                            }
                        }
                    });
                self.last_scroll_y = sc.state.offset.y;
            });

        if let Some(act) = pending_action {
            match act {
                DateTreeAction::ToggleYearExpand(y) => {
                    if !self.expanded_years.remove(&y) {
                        self.expanded_years.insert(y);
                    }
                    self.mark_date_expand_changed();
                }
                DateTreeAction::ToggleMonthExpand(y, m) => {
                    if !self.expanded_months.remove(&(y, m)) {
                        self.expanded_months.insert((y, m));
                    }
                    self.mark_date_expand_changed();
                }
                DateTreeAction::YearOnly(yi) => {
                    self.mark_selection_changed();
                    self.selected = self.date_cache.years[yi]
                        .item_indices
                        .iter()
                        .map(|&i| self.items[i].key.clone())
                        .collect();
                }
                DateTreeAction::YearToggle(yi, was_all) => {
                    self.mark_selection_changed();
                    for &i in &self.date_cache.years[yi].item_indices {
                        if was_all {
                            self.selected.remove(&self.items[i].key);
                        } else {
                            self.selected.insert(self.items[i].key.clone());
                        }
                    }
                }
                DateTreeAction::MonthOnly(yi, mi) => {
                    self.mark_selection_changed();
                    self.selected = self.date_cache.years[yi].months[mi]
                        .days
                        .iter()
                        .map(|d| self.items[d.item_idx].key.clone())
                        .collect();
                }
                DateTreeAction::MonthToggle(yi, mi, was_all) => {
                    self.mark_selection_changed();
                    for d in &self.date_cache.years[yi].months[mi].days {
                        if was_all {
                            self.selected.remove(&self.items[d.item_idx].key);
                        } else {
                            self.selected.insert(self.items[d.item_idx].key.clone());
                        }
                    }
                }
                DateTreeAction::ItemOnly(idx) => {
                    self.mark_selection_changed();
                    self.selected = HashSet::from([self.items[idx].key.clone()]);
                }
                DateTreeAction::ItemToggle(idx, was_on) => {
                    self.mark_selection_changed();
                    if was_on {
                        self.selected.remove(&self.items[idx].key);
                    } else {
                        self.selected.insert(self.items[idx].key.clone());
                    }
                }
            }
        }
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
        self.ensure_flat_counts_cache();
        let is_unfiltered = self.flat_cache.is_unfiltered;
        let matched_len = if is_unfiltered {
            self.items.len()
        } else {
            self.flat_cache.matched.len()
        };
        let mut matches_only_clicked = false;

        // 顶部快捷操作栏：与普通筛选同一组 (全选) / 重复项 / 唯一项 / 反选
        let bulk = self.draw_choice_header(
            ui,
            width,
            pick("全部", "(Select All)"),
            self.flat_cache.matched_checked,
            matched_len,
        );
        if searching && matched_len > 0 {
            draw_list_tools(ui, width, |ui| {
                matches_only_clicked = ui_kit::small_action(ui, pick("仅选结果", "Matches Only"))
                    .on_hover_text(pick(
                        "仅勾选当前搜索匹配到的项目，取消其余全部项目",
                        "Check only matching items and uncheck all others",
                    ))
                    .clicked();
            });
        }

        if let Some(action) = bulk {
            self.apply_choice_action(action);
        }
        if matches_only_clicked {
            self.mark_selection_changed();
            if is_unfiltered {
                self.selected = self.items.iter().map(|it| it.key.clone()).collect();
            } else {
                self.selected = self
                    .flat_cache
                    .matched
                    .iter()
                    .map(|&idx| self.items[idx].key.clone())
                    .collect();
            }
        }
        ui.add_space(3.0);

        enum FlatRowAction {
            Only(usize),
            Toggle(usize, bool),
        }
        let mut row_action: Option<FlatRowAction> = None;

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
                if matched_len == 0 {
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
                    .show_rows(ui, 22.0, matched_len, |ui, range| {
                        ui.set_min_width(inner_w);
                        for row_i in range {
                            let idx = if is_unfiltered {
                                row_i
                            } else {
                                self.flat_cache.matched[row_i]
                            };
                            let it = &self.items[idx];
                            let on = self.selected.contains(&it.key);
                            let cnt_s = self.count_label(&it.key);
                            let (tog, only) = pivot_checklist_row(
                                ui,
                                ("it", idx),
                                &it.label,
                                cnt_s.as_deref(),
                                on,
                                false,
                                22.0,
                                true,
                            );
                            if only {
                                row_action = Some(FlatRowAction::Only(idx));
                            } else if tog {
                                row_action = Some(FlatRowAction::Toggle(idx, on));
                            }
                        }
                    });
                self.last_scroll_y = sc.state.offset.y;
            });

        if let Some(act) = row_action {
            match act {
                FlatRowAction::Only(idx) => {
                    self.mark_selection_changed();
                    self.selected = HashSet::from([self.items[idx].key.clone()]);
                }
                FlatRowAction::Toggle(idx, was_on) => {
                    self.mark_selection_changed();
                    if was_on {
                        self.selected.remove(&self.items[idx].key);
                    } else {
                        self.selected.insert(self.items[idx].key.clone());
                    }
                }
            }
        }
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
        self.ensure_flat_counts_cache();
        let is_unfiltered = self.flat_cache.is_unfiltered;
        let visible_len = if is_unfiltered {
            self.items.len()
        } else {
            self.flat_cache.matched.len()
        };
        let mut clicked_item: Option<Option<usize>> = None;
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
                    .show_rows(ui, 22.0, visible_len + 1, |ui, rows| {
                        ui.set_min_width(inner_w);
                        for i in rows {
                            let item_idx = i.checked_sub(1).map(|vi| {
                                if is_unfiltered {
                                    vi
                                } else {
                                    self.flat_cache.matched[vi]
                                }
                            });
                            let item = item_idx.map(|idx| &self.items[idx]);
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
                                    FontId::proportional(11.0),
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
                                clicked_item = Some(item_idx);
                            }
                            if resp.double_clicked() {
                                quick_confirm = true;
                            }
                        }
                    });
                self.last_scroll_y = list.state.offset.y;
            });
        if let Some(sel) = clicked_item {
            self.selected = match sel {
                Some(idx) => HashSet::from([self.items[idx].key.clone()]),
                None => self.items.iter().map(|it| it.key.clone()).collect(),
            };
            self.mark_selection_changed();
        }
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

    #[cfg(test)]
    pub(super) fn active_dialog_kind(&self) -> Option<&'static str> {
        self.active_dialog.as_ref().map(|d| match d {
            PivotRuleDialog::Label { .. } => "label",
            PivotRuleDialog::Value { .. } => "value",
            PivotRuleDialog::TopN { .. } => "top_n",
            PivotRuleDialog::Date { .. } => "date",
        })
    }
}

#[derive(Clone, Debug)]
enum GridFilterCommit {
    /// OK / Enter: commit all visited field drafts (requires every draft field to be valid).
    Drafts,
    /// Immediate single-field action on the active field only, applied cleanly onto
    /// `field.original` so uncommitted search text / checkbox drafts neither block nor
    /// contaminate the commit.
    QuickSort(FieldSortMode),
    ClearAllFilters,
    SetLabelFilter(Option<PivotPredicate>),
    SetValueFilter(Option<(usize, PivotPredicate)>),
    SetTopN(Option<TopNFilter>),
    ClearValueAndTopN,
    SetDateFilter(Option<DateFilter>),
}

impl SheetApp {
    fn grid_filter_field(
        &mut self,
        pidx: usize,
        target: PivotFilterTarget,
        drafts: &[GridFilterField],
    ) -> Option<GridFilterField> {
        let model = Self::clone_pivot_light(&self.wb.pivots[pidx]);
        let settings = FieldFilterSettings::read(&model, target)?;
        let summary = self.distinct_field_summary_for_col(
            &model,
            settings.col,
            &settings.group,
            scope::COUNT_IMMEDIATE_ROWS,
        );
        let mut items = summary.items.to_vec();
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
        let item_counts = summary.item_counts.clone();
        let has_dates = settings.date_filter.is_some()
            || (settings.group == GroupBy::None && summary.is_date_col);
        let field_name = match target {
            PivotFilterTarget::RowField(i) => self.pivot_axis_field_display_name(&model, true, i),
            PivotFilterTarget::ColField(i) => self.pivot_axis_field_display_name(&model, false, i),
            PivotFilterTarget::PageFilter(_) => self.field_header_name(&model, settings.col),
        };
        let mut field = GridFilterField::new(
            target,
            field_name,
            settings,
            items,
            item_counts,
            has_dates.then_some(self.wb.date_system),
        );
        self.refresh_grid_filter_scope(pidx, &mut field, drafts);
        Some(field)
    }

    /// 按其他字段当前的筛选（含本弹窗内尚未确定的草稿）重新收窄 `field` 的候选项。
    fn refresh_grid_filter_scope(
        &mut self,
        pidx: usize,
        field: &mut GridFilterField,
        drafts: &[GridFilterField],
    ) {
        let mut model = Self::clone_pivot_light(&self.wb.pivots[pidx]);
        model.ensure_ext_synced();
        for draft in drafts {
            if draft.target != field.target && draft.valid() {
                draft.settings().write(&mut model, draft.target);
            }
        }
        let Some(job) = self.pivot_scope_job(model, field.target) else {
            return;
        };
        if !job.narrows && job.rows as usize <= scope::COUNT_IMMEDIATE_ROWS {
            let summary = self.distinct_field_summary_for_col(
                &job.model,
                job.col,
                &job.group,
                scope::COUNT_IMMEDIATE_ROWS,
            );
            field.set_scope(summary.item_counts.clone(), false);
            return;
        }
        field.start_scope(job);
    }

    /// 为 `target` 准备一次联动统计；`model` 须已包含要参与联动的草稿。
    pub(super) fn pivot_scope_job(
        &self,
        model: PivotTableModel,
        target: PivotFilterTarget,
    ) -> Option<ScopeJob> {
        let sheet = &self.wb.sheets[self.source_sheet_index_of(&model)?];
        let settings = FieldFilterSettings::read(&model, target)?;
        let source = model.spec.source;
        let rows = sheet
            .used_bounds()
            .map_or(0, |(_, _, last, _)| last.min(source.2).saturating_sub(source.0));
        Some(ScopeJob {
            narrows: has_filter_outside_field(&model, target),
            sheet: sheet.clone(),
            styles: self.wb.styles.clone(),
            date_system: self.wb.date_system,
            target,
            model,
            col: settings.col,
            group: settings.group,
            rows,
        })
    }

    pub(crate) fn open_pivot_grid_filter(
        &mut self,
        pivot_id: u64,
        target: PivotFilterTarget,
        pos: Pos2,
    ) {
        self.open_pivot_grid_filter_mode(pivot_id, target, pos, 0);
    }

    /// Open pivot filter popup; `mode` directly launches a rule dialog when non-zero:
    /// `1` = Top 10, `2` = Label Filter, `3` = Value Filter, `4` = Date Filter.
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
        let Some(field) = self.grid_filter_field(pidx, target, &[]) else {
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
        let active_dialog = match mode {
            1 if !value_names.is_empty() => {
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
            }
            2 if !matches!(target, PivotFilterTarget::PageFilter(_)) => {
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
                Some(PivotRuleDialog::Label {
                    op,
                    inverted: inv,
                    val1: v1,
                    val2: v2,
                    focus_first: true,
                })
            }
            3 if !matches!(target, PivotFilterTarget::PageFilter(_)) && !value_names.is_empty() => {
                let (vi, op, inv, v1, v2) = field
                    .value_filter
                    .as_ref()
                    .map(|(i, p)| {
                        (
                            (*i).min(value_names.len() - 1),
                            p.rule.op,
                            p.inverted,
                            p.rule.val.clone(),
                            p.rule.val2.clone().unwrap_or_default(),
                        )
                    })
                    .unwrap_or((
                        field.filter_value_idx.min(value_names.len() - 1),
                        CmpOp::Gt,
                        false,
                        String::new(),
                        String::new(),
                    ));
                Some(PivotRuleDialog::Value {
                    value_idx: vi,
                    op,
                    inverted: inv,
                    val1: v1,
                    val2: v2,
                    focus_first: true,
                })
            }
            4 if !matches!(target, PivotFilterTarget::PageFilter(_))
                && field.date_system.is_some() =>
            {
                let sys = field.date_system.unwrap_or(self.wb.date_system);
                let prev = field.date.as_ref().and_then(DateDraft::value);
                let (kind, first, last) = prev
                    .filter(|d| d.kind.operands() > 0)
                    .map(|d| {
                        (
                            d.kind,
                            d.first.map(|n| format_input(sys, n)).unwrap_or_default(),
                            d.last.map(|n| format_input(sys, n)).unwrap_or_default(),
                        )
                    })
                    .unwrap_or((
                        sheetcore::pivot_field_filter::date::DateFilterKind::Equal,
                        String::new(),
                        String::new(),
                    ));
                Some(PivotRuleDialog::Date {
                    kind,
                    first,
                    last,
                    focus_first: true,
                })
            }
            _ => None,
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
            // 其他字段的草稿可能在离开期间变过，重新收窄后保留本字段已做的勾选。
            let mut field = st.fields.remove(i);
            self.refresh_grid_filter_scope(pidx, &mut field, &st.fields);
            st.fields.insert(i, field);
            st.active = i;
        } else if let Some(field) = self.grid_filter_field(pidx, target, &st.fields) {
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
        let commit = match quick_sort {
            Some(sort) => GridFilterCommit::QuickSort(sort),
            None => GridFilterCommit::Drafts,
        };
        self.apply_grid_filter_commit(pidx, st, commit);
    }

    fn apply_grid_filter_commit(
        &mut self,
        pidx: usize,
        st: &PivotFilterPopupState,
        commit: GridFilterCommit,
    ) {
        let active_target = st.active_field().target;
        let mut changes = Vec::new();
        for field in &st.fields {
            let settings = match &commit {
                GridFilterCommit::Drafts => {
                    if !field.valid() {
                        return;
                    }
                    field.settings()
                }
                other => {
                    // Immediate actions act on the live active field only.
                    // Search text, checkboxes, and other visited tabs remain uncommitted drafts.
                    if field.target != active_target {
                        continue;
                    }
                    let mut next = field.original.clone();
                    match other {
                        GridFilterCommit::Drafts => unreachable!(),
                        GridFilterCommit::QuickSort(sort) => {
                            next.sort = *sort;
                        }
                        GridFilterCommit::ClearAllFilters => {
                            next.items.clear();
                            next.top_n = None;
                            next.label_filter = None;
                            next.date_filter = None;
                            next.value_filter = None;
                        }
                        GridFilterCommit::SetLabelFilter(pred) => {
                            if let Some(p) = pred {
                                if !p.valid(false) {
                                    return;
                                }
                                if !st.multiple_field_filters {
                                    next.date_filter = None;
                                    next.value_filter = None;
                                    next.top_n = None;
                                }
                            }
                            next.label_filter = pred.clone();
                        }
                        GridFilterCommit::SetValueFilter(vf) => {
                            if let Some((_, p)) = vf {
                                if !p.valid(true) {
                                    return;
                                }
                                if !st.multiple_field_filters {
                                    next.label_filter = None;
                                    next.date_filter = None;
                                }
                                next.top_n = None;
                            }
                            next.value_filter = vf.clone();
                        }
                        GridFilterCommit::SetTopN(tn) => {
                            if let Some(t) = tn {
                                if !t.mode.valid_threshold(t.threshold) {
                                    return;
                                }
                                if !st.multiple_field_filters {
                                    next.label_filter = None;
                                    next.date_filter = None;
                                }
                                next.value_filter = None;
                            }
                            next.top_n = *tn;
                        }
                        GridFilterCommit::ClearValueAndTopN => {
                            next.value_filter = None;
                            next.top_n = None;
                        }
                        GridFilterCommit::SetDateFilter(df) => {
                            if df.is_some() && !st.multiple_field_filters {
                                next.label_filter = None;
                                next.value_filter = None;
                                next.top_n = None;
                            }
                            next.date_filter = *df;
                        }
                    }
                    next
                }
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
        let Some(st) = self.pivot_ui.grid_filter.take() else {
            return;
        };
        self.draw_pivot_grid_filter_popup_inner(ctx, st);
        if self.pivot_ui.grid_filter.is_none() {
            if let Some(id) = ctx.memory(|m| m.focused()) {
                ctx.memory_mut(|m| m.surrender_focus(id));
            }
            ctx.memory_mut(|m| m.stop_text_input());
            self.editor.idle_ime_composing = false;
        }
    }

    fn draw_pivot_grid_filter_popup_inner(
        &mut self,
        ctx: &egui::Context,
        mut st: PivotFilterPopupState,
    ) {
        let Some(pidx) = self.wb.pivots.iter().position(|p| p.id == st.pivot_id) else {
            return;
        };
        if self.wb.pivots[pidx].target_sheet != self.sheet_idx || st.fields.is_empty() {
            return;
        }
        for field in &mut st.fields {
            if field.poll_scope() {
                ctx.request_repaint_after(std::time::Duration::from_millis(32));
            }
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
        // 多级透视表多一行「分类汇总」，列表让出同样的高度，避免小窗口里挤掉底部按钮。
        let spec = &self.wb.pivots[pidx].spec;
        let strip_h = if spec.rows.len() > 1 || spec.cols.len() > 1 { SUBTOTAL_STRIP_H + 2.0 } else { 0.0 };
        let default_list_h = if is_page {
            (bounds.height() - 180.0 - strip_h).clamp(110.0, 240.0)
        } else {
            (bounds.height() - 330.0 - strip_h).clamp(100.0, 210.0)
        };
        let max_list_h = (bounds.height() - 200.0 - strip_h).clamp(100.0, 440.0);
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
        let mut immediate_commit: Option<GridFilterCommit> = None;
        #[derive(Clone, Copy)]
        enum QuickExpandAction {
            ExpandAll,
            CollapseAll,
            ExpandField(bool, usize),
            CollapseField(bool, usize),
            ExpandToLevel(bool, usize),
        }
        let mut quick_expand: Option<QuickExpandAction> = None;
        let subtotal_state = self.pivot_filter_subtotal_state(pidx, target);
        let mut pick_subtotal = None;

        // 预采集透视表层级信息，用于筛选弹窗内一键展开/折叠与按层级展开
        let (any_collapsible, any_collapsed, field_axis, level_menu_axis, level_names) = {
            let m = &self.wb.pivots[pidx];
            let row_n = m.spec.rows.len();
            let col_n = m.spec.cols.len();
            let any_col = row_n > 1 || col_n > 1;
            let any_cld = !m.options.collapsed_rows.is_empty()
                || !m.options.collapsed_cols.is_empty()
                || m.options
                    .row_ext
                    .iter()
                    .chain(&m.options.col_ext)
                    .any(|e| !e.collapsed_items.is_empty());
            let f_axis = match target {
                PivotFilterTarget::RowField(fi) => Some((true, fi, row_n)),
                PivotFilterTarget::ColField(fi) => Some((false, fi, col_n)),
                PivotFilterTarget::PageFilter(_) => None,
            };
            let lvl_axis = match target {
                PivotFilterTarget::RowField(_) if row_n >= 3 => Some((true, row_n)),
                PivotFilterTarget::ColField(_) if col_n >= 3 => Some((false, col_n)),
                PivotFilterTarget::PageFilter(_) if row_n >= 3 => Some((true, row_n)),
                PivotFilterTarget::PageFilter(_) if col_n >= 3 => Some((false, col_n)),
                _ => None,
            };
            let names: Vec<String> = if let Some((is_r, n)) = lvl_axis {
                (0..n)
                    .map(|i| self.pivot_axis_field_display_name(m, is_r, i))
                    .collect()
            } else {
                Vec::new()
            };
            (any_col, any_cld, f_axis, lvl_axis, names)
        };
        let field_collapsible = field_axis.is_some_and(|(_, fi, n)| fi + 1 < n);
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
                                        .size(12.0)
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
                                immediate_commit =
                                    Some(GridFilterCommit::QuickSort(FieldSortMode::PinyinAsc));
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
                                immediate_commit =
                                    Some(GridFilterCommit::QuickSort(FieldSortMode::PinyinDesc));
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

                        // 2.5 透视表分组一键展开/折叠条（多级行/列透视表时显示，支持一键全部展开/折叠及级联按字段/按级展开）
                        if any_collapsible {
                            let (row_rect, _) =
                                ui.allocate_exact_size(Vec2::new(popup_w, 26.0), Sense::hover());
                            let sub_active =
                                st.open_submenu == Some(PivotFilterSubmenu::ExpandCollapse);
                            let ptr_in_row = ui.rect_contains_pointer(row_rect);
                            if sub_active || ptr_in_row {
                                ui.painter().rect_filled(
                                    row_rect.shrink2(Vec2::new(3.0, 1.0)),
                                    4.0,
                                    pal.hover,
                                );
                            }
                            let inner_r = row_rect.shrink2(Vec2::new(6.0, 1.0));
                            let mut row_ui = ui.new_child(
                                egui::UiBuilder::new()
                                    .max_rect(inner_r)
                                    .layout(egui::Layout::right_to_left(egui::Align::Center)),
                            );
                            row_ui.spacing_mut().item_spacing.x = 4.0;
                            let (caret_r, caret_resp) =
                                row_ui.allocate_exact_size(Vec2::new(14.0, 22.0), Sense::click());
                            if caret_resp.hovered() {
                                row_ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                            }
                            if opens_right {
                                ui_kit::caret_right(&mut row_ui, caret_r.center(), pal.text_weak);
                            } else {
                                ui_kit::caret_left(&mut row_ui, caret_r.center(), pal.text_weak);
                            }
                            if ui_kit::small_action(&mut row_ui, pick("全部折叠", "Collapse"))
                                .on_hover_text(pick(
                                    "一键折叠透视表全部分组",
                                    "Collapse all PivotTable groups",
                                ))
                                .clicked()
                            {
                                quick_expand = Some(QuickExpandAction::CollapseAll);
                            }
                            if ui_kit::small_action(&mut row_ui, pick("全部展开", "Expand"))
                                .on_hover_text(pick(
                                    "一键展开透视表全部分组",
                                    "Expand all PivotTable groups",
                                ))
                                .clicked()
                            {
                                quick_expand = Some(QuickExpandAction::ExpandAll);
                            }
                            let left_resp = row_ui
                                .with_layout(
                                    egui::Layout::left_to_right(egui::Align::Center),
                                    |ui| {
                                        let (ir, _) = ui.allocate_exact_size(
                                            Vec2::new(24.0, 20.0),
                                            Sense::hover(),
                                        );
                                        ui_icons::draw_mono(
                                            ui.painter(),
                                            Rect::from_center_size(
                                                Pos2::new(ir.left() + 11.0, ir.center().y),
                                                Vec2::splat(14.0),
                                            ),
                                            if any_collapsed {
                                                Icon::ShowDetail
                                            } else {
                                                Icon::HideDetail
                                            },
                                            if any_collapsed {
                                                pal.accent
                                            } else {
                                                pal.text_weak
                                            },
                                        );
                                        let lbl_w = ui.available_width().max(24.0);
                                        let (lr, resp) = ui.allocate_exact_size(
                                            Vec2::new(lbl_w, 22.0),
                                            Sense::click(),
                                        );
                                        if resp.hovered() {
                                            ui.ctx().set_cursor_icon(
                                                egui::CursorIcon::PointingHand,
                                            );
                                        }
                                        let title = pick("展开/折叠", "Expand/Collapse");
                                        let wt: egui::WidgetText =
                                            egui::RichText::new(title).size(12.0).color(pal.text).into();
                                        let g = wt.into_galley(
                                            ui,
                                            Some(egui::TextWrapMode::Truncate),
                                            lbl_w,
                                            egui::TextStyle::Button,
                                        );
                                        ui.painter().galley(
                                            Pos2::new(
                                                lr.left() + 2.0,
                                                lr.center().y - g.size().y * 0.5,
                                            ),
                                            g,
                                            pal.text,
                                        );
                                        ui_kit::a11y_name(&resp, title, true, None);
                                        resp
                                    },
                                )
                                .inner;
                            if left_resp.hovered()
                                || left_resp.clicked()
                                || caret_resp.hovered()
                                || caret_resp.clicked()
                            {
                                st.open_submenu = Some(PivotFilterSubmenu::ExpandCollapse);
                                st.submenu_anchor = row_rect.right_top();
                                st.date_period_open = false;
                            }
                            pick_subtotal = draw_subtotal_strip(ui, popup_w, subtotal_state);
                            menu_separator(ui);
                        }

                        // 3. 清空条件 + 标签筛选 / 日期筛选 / 值筛选 二级菜单
                        let has_flt = field.has_active_filter() || field.has_committed_filter();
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
                            immediate_commit = Some(GridFilterCommit::ClearAllFilters);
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
                            if field.page_multiple
                                && field.date_system.is_some()
                                && field.has_date_items
                            {
                                draw_date_view_toggle(ui, &mut field.date_tree_mode);
                            }
                        } else if field.date_system.is_some() && field.has_date_items {
                            draw_date_view_toggle(ui, &mut field.date_tree_mode);
                        }

                        // 6. 搜索与项目列表
                        let was_searching = !field.search.trim().is_empty();
                        let rev_before = field.selection_rev;
                        let allow_enter = !modal_open && !child_popup_open;
                        let enter_confirm = if field.scope_loading() {
                            scope::draw_loading(ui, popup_w, list_h);
                            false
                        } else if is_page && !field.page_multiple {
                            field.draw_single_page_items(
                                ui,
                                popup_w,
                                list_h,
                                scroll_salt,
                                &mut st.focus_search,
                                allow_enter,
                            )
                        } else if field.date_tree_mode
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
                        let eff_count = field.effective_selected_count();
                        let total_items = field.scope_len();
                        let scope_hint = field.scope_hint();
                        let scope_loading = field.scope_loading();
                        let awaiting_counts = st.fields.iter().any(GridFilterField::choice_waiting_for_counts);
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
                                    ok.response.on_disabled_hover_text(if awaiting_counts {
                                        pick("正在统计项目，请稍候", "Counting items. Please wait.")
                                    } else {
                                        pick("至少勾选一项并填写完整条件", "Select at least one item and enter valid criteria")
                                    });
                                }
                                ui.with_layout(
                                    egui::Layout::left_to_right(egui::Align::Center),
                                    |ui| {
                                        let (summary, col) = if awaiting_counts {
                                            (pick("正在统计项目…", "Counting items...").to_owned(), pal.text_weak)
                                        } else if scope_loading {
                                            (String::new(), pal.text_weak)
                                        } else if eff_count == 0 && total_items > 0 {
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
                                        let resp = ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(summary)
                                                    .size(11.0)
                                                    .color(col),
                                            )
                                            .truncate(),
                                        );
                                        if let Some(hint) = scope_hint {
                                            resp.on_hover_text(hint);
                                        }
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

        // 9. 级联二级子菜单（展开/折叠 / 标签筛选 / 日期筛选 / 值筛选）
        let mut sub_rect = Rect::NOTHING;
        let mut sub2_rect = Rect::NOTHING;
        if let Some(sub_kind) = st.open_submenu
            && (!is_page || sub_kind == PivotFilterSubmenu::ExpandCollapse)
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
                PivotFilterSubmenu::ExpandCollapse => 220.0_f32,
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
                                        PivotFilterSubmenu::ExpandCollapse => {
                                            if let Some((is_r, fi, _)) = field_axis {
                                                let ef_lbl = if en {
                                                    format!("Expand \"{}\"", field.field_name)
                                                } else {
                                                    format!("展开整个字段“{}”", field.field_name)
                                                };
                                                let cf_lbl = if en {
                                                    format!("Collapse \"{}\"", field.field_name)
                                                } else {
                                                    format!("折叠整个字段“{}”", field.field_name)
                                                };
                                                if menu_row(
                                                    ui,
                                                    &ef_lbl,
                                                    field_collapsible,
                                                    Some(Icon::ShowDetail),
                                                    false,
                                                    None,
                                                    None,
                                                    false,
                                                )
                                                .clicked()
                                                    && field_collapsible
                                                {
                                                    quick_expand =
                                                        Some(QuickExpandAction::ExpandField(is_r, fi));
                                                }
                                                if menu_row(
                                                    ui,
                                                    &cf_lbl,
                                                    field_collapsible,
                                                    Some(Icon::HideDetail),
                                                    false,
                                                    None,
                                                    None,
                                                    false,
                                                )
                                                .clicked()
                                                    && field_collapsible
                                                {
                                                    quick_expand =
                                                        Some(QuickExpandAction::CollapseField(is_r, fi));
                                                }
                                                menu_separator(ui);
                                            }
                                            if menu_row(
                                                ui,
                                                pick("展开全部字段", "Expand All Fields"),
                                                any_collapsible,
                                                Some(Icon::ShowDetail),
                                                false,
                                                None,
                                                None,
                                                false,
                                            )
                                            .clicked()
                                                && any_collapsible
                                            {
                                                quick_expand = Some(QuickExpandAction::ExpandAll);
                                            }
                                            if menu_row(
                                                ui,
                                                pick("折叠全部字段", "Collapse All Fields"),
                                                any_collapsible,
                                                Some(Icon::HideDetail),
                                                false,
                                                None,
                                                None,
                                                false,
                                            )
                                            .clicked()
                                                && any_collapsible
                                            {
                                                quick_expand = Some(QuickExpandAction::CollapseAll);
                                            }
                                            if let Some((is_r, n)) = level_menu_axis
                                                && !level_names.is_empty()
                                            {
                                                menu_separator(ui);
                                                for (lvl, nm) in level_names.iter().enumerate() {
                                                    let lbl = if lvl == 0 {
                                                        if en {
                                                            format!("Level 1: {nm} only")
                                                        } else {
                                                            format!("仅显示“{nm}” (第1级)")
                                                        }
                                                    } else if lvl + 1 == n {
                                                        if en {
                                                            format!("Level {}: {nm} (All)", lvl + 1)
                                                        } else {
                                                            format!("展开至“{nm}” (全部)")
                                                        }
                                                    } else if en {
                                                        format!("Expand to {nm} (L{})", lvl + 1)
                                                    } else {
                                                        format!("展开至“{nm}” (第{}级)", lvl + 1)
                                                    };
                                                    if menu_row(
                                                        ui,
                                                        &lbl,
                                                        true,
                                                        None,
                                                        false,
                                                        None,
                                                        None,
                                                        false,
                                                    )
                                                    .clicked()
                                                    {
                                                        quick_expand = Some(
                                                            QuickExpandAction::ExpandToLevel(
                                                                is_r, lvl,
                                                            ),
                                                        );
                                                    }
                                                }
                                            }
                                        }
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
                                                    immediate_commit =
                                                        Some(GridFilterCommit::SetLabelFilter(None));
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
                                                    immediate_commit =
                                                        Some(GridFilterCommit::ClearValueAndTopN);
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
                                                        immediate_commit = Some(
                                                            GridFilterCommit::SetDateFilter(Some(df)),
                                                        );
                                                    }
                                                    DateSubmenuAction::Clear => {
                                                        field.set_date_filter(None);
                                                        st.open_submenu = None;
                                                        st.date_period_open = false;
                                                        immediate_commit = Some(
                                                            GridFilterCommit::SetDateFilter(None),
                                                        );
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
                                            immediate_commit = Some(
                                                GridFilterCommit::SetDateFilter(Some(df)),
                                            );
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
            match dialogs::draw_rule_dialog_cached(
                ctx,
                &mut dlg,
                &field.field_name,
                &field.items,
                &mut field.preview,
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
                    immediate_commit = Some(match dlg {
                        PivotRuleDialog::Label { .. } => {
                            field.label_filter = None;
                            GridFilterCommit::SetLabelFilter(None)
                        }
                        PivotRuleDialog::Value { .. } => {
                            field.value_filter = None;
                            GridFilterCommit::SetValueFilter(None)
                        }
                        PivotRuleDialog::TopN { .. } => {
                            field.top_n = None;
                            GridFilterCommit::SetTopN(None)
                        }
                        PivotRuleDialog::Date { .. } => {
                            field.set_date_filter(None);
                            GridFilterCommit::SetDateFilter(None)
                        }
                    });
                }
                RuleDialogOutcome::ApplyLabel(pred) => {
                    if !st.multiple_field_filters {
                        field.set_date_filter(None);
                        field.value_filter = None;
                        field.top_n = None;
                    }
                    field.label_filter = Some(pred.clone());
                    immediate_commit = Some(GridFilterCommit::SetLabelFilter(Some(pred)));
                }
                RuleDialogOutcome::ApplyValue(vi, pred) => {
                    if !st.multiple_field_filters {
                        field.label_filter = None;
                        field.set_date_filter(None);
                    }
                    field.filter_value_idx = vi;
                    field.value_filter = Some((vi, pred.clone()));
                    field.top_n = None;
                    immediate_commit = Some(GridFilterCommit::SetValueFilter(Some((vi, pred))));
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
                    immediate_commit = Some(GridFilterCommit::SetTopN(Some(tn)));
                }
                RuleDialogOutcome::ApplyDate(df) => {
                    if !st.multiple_field_filters {
                        field.label_filter = None;
                        field.value_filter = None;
                        field.top_n = None;
                    }
                    field.set_date_filter(Some(df));
                    immediate_commit = Some(GridFilterCommit::SetDateFilter(Some(df)));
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

        if let Some(pos) = pick_subtotal {
            self.pivot_set_subtotal_pos_from_filter(st.pivot_id, target, pos);
            return;
        }
        if let Some(exp_act) = quick_expand {
            match exp_act {
                QuickExpandAction::ExpandAll => {
                    self.pivot_expand_or_collapse_all_by_id(st.pivot_id, false);
                }
                QuickExpandAction::CollapseAll => {
                    self.pivot_expand_or_collapse_all_by_id(st.pivot_id, true);
                }
                QuickExpandAction::ExpandField(is_row, fi) => {
                    self.pivot_expand_or_collapse_field_by_id(st.pivot_id, is_row, fi, false);
                }
                QuickExpandAction::CollapseField(is_row, fi) => {
                    self.pivot_expand_or_collapse_field_by_id(st.pivot_id, is_row, fi, true);
                }
                QuickExpandAction::ExpandToLevel(is_row, lvl) => {
                    self.pivot_expand_to_level_by_id(st.pivot_id, is_row, lvl);
                }
            }
            return;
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
        if let Some(commit) = immediate_commit {
            self.apply_grid_filter_commit(pidx, &st, commit);
        } else if confirm {
            self.apply_grid_filter_commit(pidx, &st, GridFilterCommit::Drafts);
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

    fn sample(ctx: &egui::Context) -> (Box<SheetApp>, u64) {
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
        // 日期字段的弹窗比上次更高，多等一帧让它上移到屏幕内的最终位置。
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

    #[test]
    fn rule_dialog_footer_routes_apply_cancel_clear_and_invalid_input() {
        use sheetcore::model::DateSystem;
        use sheetcore::pivot_field_filter::date::DateFilterKind;
        let _env = TestEnv::new("pivot-rule-footer-clicks");
        let _ = crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
        let click = |mut dialog: PivotRuleDialog, existing: bool, label: &str| {
            let ctx = egui::Context::default();
            crate::install_fonts(&ctx);
            let mut time = 0.0;
            let mut frame = |events| {
                time += 0.1;
                let mut result = RuleDialogOutcome::KeepOpen;
                let output = ctx.run(egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(760.0, 600.0))),
                    time: Some(time),
                    events,
                    ..Default::default()
                }, |ctx| {
                    let action = draw_rule_dialog(
                        ctx, &mut dialog, "部门", &[], &["金额".into()],
                        Some(DateSystem::D1900), existing,
                    );
                    if !matches!(action, RuleDialogOutcome::KeepOpen) {
                        result = action;
                    }
                });
                (output, result)
            };
            let _ = frame(vec![]);
            let _ = frame(vec![]);
            let (out, _) = frame(vec![]);
            let rect = |label: &str| locate_text_rect(&out, &|t| t == label);
            let ok = rect("确定").expect("确认按钮应可见");
            let cancel = rect("取消").expect("取消按钮应可见");
            assert!(ok.right() < cancel.left());
            let clear = rect("清除此筛选");
            assert_eq!(clear.is_some(), existing);
            if let Some(clear) = clear {
                assert!(clear.right() < ok.left());
            }
            let pos = rect(label).unwrap().center();
            let button = |pressed| egui::Event::PointerButton {
                pos, button: egui::PointerButton::Primary, pressed,
                modifiers: egui::Modifiers::NONE,
            };
            let _ = frame(vec![egui::Event::PointerMoved(pos)]);
            let _ = frame(vec![button(true)]);
            frame(vec![button(false)]).1
        };
        let label = PivotRuleDialog::Label {
            op: CmpOp::Eq, inverted: false, val1: "销售".into(), val2: String::new(),
            focus_first: false,
        };
        let value = PivotRuleDialog::Value {
            value_idx: 0, op: CmpOp::Gt, inverted: false, val1: "15".into(), val2: String::new(),
            focus_first: false,
        };
        let top = |threshold: &str| PivotRuleDialog::TopN {
            kind: TopNKind::Top, mode: TopNMode::Items, threshold: threshold.into(),
            value_idx: 0, focus_first: false,
        };
        let date = PivotRuleDialog::Date {
            kind: DateFilterKind::Equal, first: "2025-01-02".into(), last: String::new(),
            focus_first: false,
        };
        assert!(matches!(click(label, false, "确定"), RuleDialogOutcome::ApplyLabel(p) if p.rule.val == "销售"));
        assert!(matches!(click(value.clone(), true, "确定"), RuleDialogOutcome::ApplyValue(0, p) if p.rule.val == "15"));
        assert!(matches!(click(top("4"), true, "确定"), RuleDialogOutcome::ApplyTopN(n) if n.threshold == 4.0));
        assert!(matches!(click(date, true, "确定"), RuleDialogOutcome::ApplyDate(d) if d.kind == DateFilterKind::Equal));
        assert!(matches!(click(value, true, "取消"), RuleDialogOutcome::Cancelled));
        assert!(matches!(click(top("0"), true, "确定"), RuleDialogOutcome::KeepOpen));
        assert!(matches!(click(top("0"), true, "清除此筛选"), RuleDialogOutcome::ClearRule));
    }

    fn sample_wps_months(ctx: &egui::Context) -> (Box<SheetApp>, u64) {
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

    fn count_text_galleys(shape: &egui::epaint::Shape) -> usize {
        match shape {
            egui::epaint::Shape::Text(_) => 1,
            egui::epaint::Shape::Vec(v) => v.iter().map(count_text_galleys).sum(),
            _ => 0,
        }
    }

    fn empty_filter_settings(col: u32) -> FieldFilterSettings {
        FieldFilterSettings {
            col,
            group: GroupBy::None,
            items: Vec::new(),
            page_multiple: false,
            sort: FieldSortMode::default(),
            top_n: None,
            label_filter: None,
            date_filter: None,
            value_filter: None,
        }
    }

    fn render_date_tree_budget(days_count: usize) -> (usize, usize, GridFilterField) {
        let sys = sheetcore::model::DateSystem::D1900;
        let base_serial = 44562.0; // 2022-01-01
        let mut items = Vec::with_capacity(days_count);
        let mut counts = HashMap::with_capacity(days_count);
        for i in 0..days_count {
            let serial = base_serial + i as f64;
            let key = format!("\u{e000}pt:d{serial}");
            let label = sheetcore::pivot_engine::format_date_serial_label(serial)
                .unwrap_or_else(|| serial.to_string());
            counts.insert(key.clone(), ((i % 7) + 1) as u32);
            items.push(DistinctFieldItem { key, label });
        }
        let mut field = GridFilterField::new(
            PivotFilterTarget::RowField(0),
            "Date".into(),
            empty_filter_settings(0),
            items,
            counts,
            Some(sys),
        );
        // Expand EVERY year and EVERY month so all 365..1,825 day rows are visible in the tree!
        for &(y, m, _) in field.item_dates.iter().flatten() {
            field.expanded_years.insert(y);
            field.expanded_months.insert((y, m));
        }
        field.mark_date_expand_changed();

        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(640.0, 480.0),
            )),
            ..Default::default()
        };
        let mut focus = false;
        let mut last_out = egui::FullOutput::default();
        // Run 3 steady frames without state mutation to prove cached tree/flat/count reuse
        for _ in 0..3 {
            last_out = ctx.run(input.clone(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let _ = field.draw_date_tree_items(
                        ui,
                        280.0,
                        200.0,
                        "budget_date_tree",
                        sys,
                        &mut focus,
                        false,
                    );
                });
            });
        }
        let shapes = last_out.shapes.len();
        let galleys: usize = last_out
            .shapes
            .iter()
            .map(|s| count_text_galleys(&s.shape))
            .sum();
        (shapes, galleys, field)
    }

    #[test]
    fn pivot_date_tree_virtualized_o_viewport_and_cached_rebuilds() {
        let sys = sheetcore::model::DateSystem::D1900;
        let (shapes_365, galleys_365, field_365) = render_date_tree_budget(365);
        let (shapes_1825, galleys_1825, mut field_1825) = render_date_tree_budget(1_825);

        // 1. O(viewport) primitive budget: 5x growth in expanded visible date rows (378 -> 1,890)
        // must keep text galleys and ClippedShapes bounded by viewport height!
        assert!(
            field_365.date_cache.flat_rows.len() >= 370
                && field_1825.date_cache.flat_rows.len() >= 1_850,
            "test fixture must expand all years/months"
        );
        assert!(
            galleys_1825 < 120,
            "expanded 1,825-day date tree must virtualize to O(viewport) galleys, got {galleys_1825}"
        );
        assert!(
            galleys_1825.abs_diff(galleys_365) <= 10,
            "date tree text galleys must not scale with N: 365 -> {galleys_365}, 1825 -> {galleys_1825}"
        );
        assert!(
            shapes_1825.abs_diff(shapes_365) <= 16,
            "date tree ClippedShapes must not scale with N: 365 -> {shapes_365}, 1825 -> {shapes_1825}"
        );

        // 2. Steady-frame cache reuse: 3 frames without mutation must build each cache layer only once!
        assert_eq!(field_1825.date_cache.tree_rebuilds, 1);
        assert_eq!(field_1825.date_cache.flat_rebuilds, 1);
        assert_eq!(field_1825.date_cache.count_rebuilds, 1);
        assert_eq!(
            field_1825.effective_selected_count(),
            field_1825.effective_selected().len()
        );

        // 3. Collapsing a year rebuilds ONLY flat_rows, NOT tree or selection counts
        field_1825.expanded_years.remove(&2022);
        field_1825.mark_date_expand_changed();
        field_1825.ensure_date_tree_cache(sys);
        assert_eq!(field_1825.date_cache.tree_rebuilds, 1);
        assert_eq!(field_1825.date_cache.flat_rebuilds, 2);
        assert_eq!(field_1825.date_cache.count_rebuilds, 1);
        assert!(field_1825.date_cache.flat_rows.len() < 1_600);

        // 4. Toggling a selection rebuilds ONLY counts, NOT tree or flat_rows
        let drop_key = field_1825.items[0].key.clone();
        field_1825.selected.remove(&drop_key);
        field_1825.mark_selection_changed();
        field_1825.ensure_date_tree_cache(sys);
        assert_eq!(field_1825.date_cache.tree_rebuilds, 1);
        assert_eq!(field_1825.date_cache.flat_rebuilds, 2);
        assert_eq!(field_1825.date_cache.count_rebuilds, 2);
        assert_eq!(
            field_1825.effective_selected_count(),
            field_1825.effective_selected().len()
        );
        assert_eq!(field_1825.effective_selected_count(), 1_824);

        // 5. Changing search query invalidates and rebuilds all 3 layers accurately
        field_1825.search = "2024".into();
        field_1825.ensure_date_tree_cache(sys);
        assert_eq!(field_1825.date_cache.tree_rebuilds, 2);
        assert_eq!(field_1825.date_cache.flat_rebuilds, 3);
        assert_eq!(field_1825.date_cache.count_rebuilds, 3);
        assert_eq!(field_1825.date_cache.years.len(), 1);
        assert_eq!(field_1825.date_cache.years[0].year, 2024);
    }

    fn render_flat_checklist_budget(item_count: usize) -> (usize, usize, GridFilterField) {
        let mut items = Vec::with_capacity(item_count);
        let mut counts = HashMap::with_capacity(item_count);
        for i in 0..item_count {
            let key = format!("Store_{i:04}");
            counts.insert(key.clone(), ((i % 13) + 1) as u32);
            items.push(DistinctFieldItem {
                label: key.clone(),
                key,
            });
        }
        let mut field = GridFilterField::new(
            PivotFilterTarget::RowField(1),
            "Store".into(),
            empty_filter_settings(1),
            items,
            counts,
            None,
        );
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(640.0, 480.0),
            )),
            ..Default::default()
        };
        let mut focus = false;
        let mut last_out = egui::FullOutput::default();
        for _ in 0..3 {
            last_out = ctx.run(input.clone(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let _ = field.draw_flat_checklist(
                        ui,
                        280.0,
                        200.0,
                        "budget_flat_checklist",
                        &mut focus,
                        false,
                    );
                });
            });
        }
        let shapes = last_out.shapes.len();
        let galleys: usize = last_out
            .shapes
            .iter()
            .map(|s| count_text_galleys(&s.shape))
            .sum();
        (shapes, galleys, field)
    }

    #[test]
    fn pivot_flat_checklist_virtualized_o_viewport_and_cached_rebuilds() {
        let (shapes_250, galleys_250, _) = render_flat_checklist_budget(250);
        let (shapes_2500, galleys_2500, mut field_2500) = render_flat_checklist_budget(2_500);

        // 1. O(viewport) primitive budget across 10x item growth (250 -> 2,500)
        assert!(
            galleys_2500 < 120,
            "2,500-item flat checklist must virtualize to O(viewport) galleys, got {galleys_2500}"
        );
        assert!(
            galleys_2500.abs_diff(galleys_250) <= 10,
            "flat checklist galleys must not scale with N: 250 -> {galleys_250}, 2500 -> {galleys_2500}"
        );
        assert!(
            shapes_2500.abs_diff(shapes_250) <= 16,
            "flat checklist ClippedShapes must not scale with N: 250 -> {shapes_250}, 2500 -> {shapes_2500}"
        );

        // 2. Steady-frame cache reuse & unfiltered zero-alloc fast path
        assert_eq!(field_2500.flat_cache.filter_rebuilds, 1);
        assert_eq!(field_2500.flat_cache.count_rebuilds, 1);
        assert!(field_2500.flat_cache.is_unfiltered);
        assert!(field_2500.flat_cache.matched.is_empty());
        assert_eq!(
            field_2500.effective_selected_count(),
            field_2500.effective_selected().len()
        );

        // 3. Selection toggle rebuilds ONLY counts (not filter scan)
        field_2500.selected.remove("Store_0042");
        field_2500.mark_selection_changed();
        field_2500.ensure_flat_counts_cache();
        assert_eq!(field_2500.flat_cache.filter_rebuilds, 1);
        assert_eq!(field_2500.flat_cache.count_rebuilds, 2);
        assert_eq!(field_2500.flat_cache.total_sel, 2_499);
        assert_eq!(
            field_2500.effective_selected_count(),
            field_2500.effective_selected().len()
        );

        // 4. Search query rebuilds filter & counts accurately; clearing restores unfiltered fast path
        field_2500.search = "Store_004".into();
        field_2500.ensure_flat_counts_cache();
        assert_eq!(field_2500.flat_cache.filter_rebuilds, 2);
        assert_eq!(field_2500.flat_cache.count_rebuilds, 3);
        assert!(!field_2500.flat_cache.is_unfiltered);
        assert_eq!(field_2500.flat_cache.matched.len(), 10); // Store_0040..Store_0049
        assert_eq!(field_2500.flat_cache.matched_checked, 9); // Store_0042 deselected

        field_2500.search.clear();
        field_2500.ensure_flat_counts_cache();
        assert!(field_2500.flat_cache.is_unfiltered);
        assert!(field_2500.flat_cache.matched.is_empty());
        assert_eq!(field_2500.flat_cache.matched_checked, 2_499);
    }

    fn locate_all_text_rects(
        out: &egui::FullOutput,
        pred: &dyn Fn(&str) -> bool,
    ) -> Vec<Rect> {
        fn walk(shape: &egui::Shape, pred: &dyn Fn(&str) -> bool, acc: &mut Vec<Rect>) {
            match shape {
                egui::Shape::Text(t) if pred(t.galley.text()) => {
                    acc.push(Rect::from_min_size(t.pos, t.galley.size()));
                }
                egui::Shape::Vec(v) => v.iter().for_each(|c| walk(c, pred, acc)),
                _ => {}
            }
        }
        let mut acc = Vec::new();
        for cs in &out.shapes {
            walk(&cs.shape, pred, &mut acc);
        }
        acc.sort_by(|a, b| a.min.y.total_cmp(&b.min.y).then(a.min.x.total_cmp(&b.min.x)));
        acc
    }

    #[test]
    fn pivot_filter_popup_one_click_expand_collapse_hierarchy_and_date_tree() {
        let _env = TestEnv::new("pivot-filter-one-click-expand-collapse");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = SheetApp::new_with_context(&ctx, None);
        let src = app.wb.sheet_mut(0);
        src.name = "销售流水".into();
        for (c, h) in ["大区", "省份", "城市", "日期", "销售额"].into_iter().enumerate() {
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
            ("华东", "浙江", "杭州", (2024, 1, 15), 100.0),
            ("华东", "浙江", "宁波", (2024, 2, 20), 120.0),
            ("华东", "江苏", "南京", (2025, 3, 10), 150.0),
            ("华西", "四川", "成都", (2025, 3, 22), 200.0),
        ];
        for (idx, (reg, prov, city, (y, m, d), sales)) in rows_data.into_iter().enumerate() {
            let r = idx as u32 + 1;
            let serial =
                sheetcore::formula::date_to_serial_in(app.wb.date_system, y, m, d).unwrap();
            let sh = app.wb.sheet_mut(0);
            sh.set(r, 0, Cell { value: Value::Text(reg.into()), formula: None });
            sh.set(r, 1, Cell { value: Value::Text(prov.into()), formula: None });
            sh.set(r, 2, Cell { value: Value::Text(city.into()), formula: None });
            sh.set(r, 3, Cell { value: Value::Number(serial), formula: None });
            sh.set_style(r, 3, date_style);
            sh.set(r, 4, Cell { value: Value::Number(sales), formula: None });
        }
        let src_id = app.wb.sheet(0).identity;
        let mut model = PivotTableModel::new(
            "区域透视".into(),
            "销售流水".into(),
            Some(src_id),
            1,
            (0, 0),
            PivotSpec2 {
                source: (0, 0, 4, 4),
                rows: vec![AxisField::plain(0), AxisField::plain(1), AxisField::plain(2)],
                cols: vec![],
                values: vec![ValueField {
                    col: 4,
                    agg: Agg::Sum,
                    label: None,
                    show_as: ShowAs::Normal,
                    base: None,
                }],
                filters: vec![sheetcore::pivot_multi::FilterField {
                    col: 3,
                    keep: Vec::new(),
                }],
                layout: PivotLayout::default(),
            },
        );
        model.options.report_layout = ReportLayout::Tabular;
        model.ensure_ext_synced();
        let pid = model.id;
        app.wb.sheets.push(Sheet::new("透视报表"));
        app.wb.pivots.push(model);
        app.load_sheet_view(1);
        app.recompute_pivot_by_id(pid, "init", false);
        let full_bottom = app.wb.pivots[0].rect.2;

        let draw = |app: &mut SheetApp, events: Vec<egui::Event>| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    app.draw_pivot_grid_filter_popup(ctx);
                },
            )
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

        // 1) 行字段筛选弹窗内一键「全部折叠」：折叠所有可折叠层级（大区 + 省份）并可撤销/重做
        let depth0 = app.undo.depth();
        app.open_pivot_grid_filter(pid, PivotFilterTarget::RowField(0), Pos2::new(40.0, 40.0));
        draw(&mut app, vec![]);
        let out = draw(&mut app, vec![]);
        assert!(locate_text_rect(&out, &|t| t == "展开/折叠").is_some());
        let top_collapse = locate_all_text_rects(&out, &|t| t == "全部折叠")
            .first()
            .expect("top 全部折叠 button")
            .center();
        click(&mut app, top_collapse);
        assert!(app.pivot_ui.grid_filter.is_none());
        assert!(!app.wb.pivots[0].options.collapsed_rows.is_empty());
        assert!(!app.wb.pivots[0].options.row_ext[1].collapsed_items.is_empty());
        assert!(app.wb.pivots[0].rect.2 < full_bottom);
        assert_eq!(app.undo.depth().0, depth0.0 + 1);

        // 撤销恢复全展开，重做重新全折叠
        app.do_undo(false);
        assert!(app.wb.pivots[0].options.collapsed_rows.is_empty());
        assert!(app.wb.pivots[0].options.row_ext[1].collapsed_items.is_empty());
        assert_eq!(app.wb.pivots[0].rect.2, full_bottom);
        app.do_undo(true);
        assert!(!app.wb.pivots[0].options.collapsed_rows.is_empty());
        assert!(!app.wb.pivots[0].options.row_ext[1].collapsed_items.is_empty());

        // 2) 已全折叠时再点「全部折叠」应为严格 no-op，不破坏撤销/重做栈
        app.do_undo(false); // 撤销一次 -> redo_depth == 1，当前全展开
        let depth_with_redo = app.undo.depth();
        assert_eq!(depth_with_redo.1, 1);
        app.open_pivot_grid_filter(pid, PivotFilterTarget::RowField(0), Pos2::new(40.0, 40.0));
        draw(&mut app, vec![]);
        let out = draw(&mut app, vec![]);
        let top_expand = locate_all_text_rects(&out, &|t| t == "全部展开")
            .first()
            .expect("top 全部展开 button")
            .center();
        click(&mut app, top_expand);
        assert_eq!(
            app.undo.depth(),
            depth_with_redo,
            "already-expanded one-click expand must be a strict no-op preserving redo stack"
        );

        // 3) 级联「展开/折叠」子菜单：按级展开至第2级（省份）+ 按字段折叠/展开「大区」+ 全部展开
        app.open_pivot_grid_filter(pid, PivotFilterTarget::RowField(0), Pos2::new(40.0, 40.0));
        draw(&mut app, vec![]);
        let out = draw(&mut app, vec![]);
        let ec_pos = locate_text_rect(&out, &|t| t == "展开/折叠")
            .expect("展开/折叠 row")
            .center();
        let out = click(&mut app, ec_pos);
        assert!(locate_text_rect(&out, &|t| t == "展开整个字段“大区”").is_some());
        assert!(locate_text_rect(&out, &|t| t == "折叠整个字段“大区”").is_some());
        let lvl2 = locate_text_rect(&out, &|t| t == "展开至“省份” (第2级)")
            .expect("level 2 item")
            .center();
        click(&mut app, lvl2);
        assert!(
            app.wb.pivots[0].options.collapsed_rows.is_empty(),
            "level 0 (大区) must remain expanded"
        );
        assert!(
            !app.wb.pivots[0].options.row_ext[1].collapsed_items.is_empty(),
            "level 1 (省份) must be collapsed when expanding to level 2"
        );

        // 仅折叠整个字段「大区」，再仅展开整个字段「大区」（不影响省份折叠状态）
        let bottom_lvl2 = app.wb.pivots[0].rect.2;
        app.open_pivot_grid_filter(pid, PivotFilterTarget::RowField(0), Pos2::new(40.0, 40.0));
        draw(&mut app, vec![]);
        let out = draw(&mut app, vec![]);
        let out = click(&mut app, locate_text_rect(&out, &|t| t == "展开/折叠").unwrap().center());
        let cf_pos = locate_text_rect(&out, &|t| t == "折叠整个字段“大区”").unwrap().center();
        click(&mut app, cf_pos);
        assert!(!app.wb.pivots[0].options.row_ext[0].collapsed_items.is_empty());
        assert!(app.wb.pivots[0].rect.2 < bottom_lvl2);

        app.open_pivot_grid_filter(pid, PivotFilterTarget::RowField(0), Pos2::new(40.0, 40.0));
        draw(&mut app, vec![]);
        let out = draw(&mut app, vec![]);
        let out = click(&mut app, locate_text_rect(&out, &|t| t == "展开/折叠").unwrap().center());
        let ef_pos = locate_text_rect(&out, &|t| t == "展开整个字段“大区”").unwrap().center();
        click(&mut app, ef_pos);
        assert!(app.wb.pivots[0].options.collapsed_rows.is_empty());
        assert!(app.wb.pivots[0].options.row_ext[0].collapsed_items.is_empty());
        assert_eq!(app.wb.pivots[0].rect.2, bottom_lvl2);
        assert!(
            !app.wb.pivots[0].options.row_ext[1].collapsed_items.is_empty(),
            "expanding outer field must keep inner field's collapsed state"
        );

        // 一键「全部展开」恢复全部层级
        app.open_pivot_grid_filter(pid, PivotFilterTarget::RowField(0), Pos2::new(40.0, 40.0));
        draw(&mut app, vec![]);
        let out = draw(&mut app, vec![]);
        let top_exp = locate_all_text_rects(&out, &|t| t == "全部展开")
            .first()
            .unwrap()
            .center();
        click(&mut app, top_exp);
        assert!(app.wb.pivots[0].options.collapsed_rows.is_empty());
        assert!(app.wb.pivots[0].options.row_ext[1].collapsed_items.is_empty());
        assert_eq!(app.wb.pivots[0].rect.2, full_bottom);

        // 4) 页筛选器日期字段：支持多选日期层级树，且一键「全部展开」同时展开年与月（直达日），一键「全部折叠」全部收起
        app.open_pivot_grid_filter(pid, PivotFilterTarget::PageFilter(0), Pos2::new(40.0, 40.0));
        draw(&mut app, vec![]);
        let out = draw(&mut app, vec![]);
        assert!(
            locate_text_rect(&out, &|t| t == "展开/折叠").is_some(),
            "page filter popup must also expose PivotTable one-click expand/collapse bar"
        );
        let multi_pos = locate_text_rect(&out, &|t| t == "选择多项")
            .expect("选择多项 checkbox")
            .center();
        let out = click(&mut app, multi_pos);
        {
            let f = app.pivot_ui.grid_filter.as_ref().unwrap().active_field();
            assert!(f.page_multiple);
            assert!(f.date_tree_mode);
            assert!(f.expanded_years.is_empty());
            assert!(f.expanded_months.is_empty());
        }
        // 日期树工具栏的「全部展开」位于顶部「展开/折叠」条下方
        let exp_rects = locate_all_text_rects(&out, &|t| t == "全部展开");
        assert!(
            exp_rects.len() >= 2,
            "expected both pivot hierarchy 全部展开 and date tree 全部展开, got {exp_rects:?}"
        );
        let date_expand_pos = exp_rects.last().unwrap().center();
        let out = click(&mut app, date_expand_pos);
        {
            let f = app.pivot_ui.grid_filter.as_ref().unwrap().active_field();
            assert_eq!(f.expanded_years.len(), 2, "must expand both 2024 and 2025");
            assert_eq!(
                f.expanded_months.len(),
                3,
                "one-click 全部展开 must also expand all months down to day level"
            );
        }
        assert!(
            locate_text_rect(&out, &|t| t == "15日").is_some(),
            "day nodes must be visible after single-click 全部展开"
        );
        let col_rects = locate_all_text_rects(&out, &|t| t == "全部折叠");
        assert!(col_rects.len() >= 2);
        let date_collapse_pos = col_rects.last().unwrap().center();
        let _ = click(&mut app, date_collapse_pos);
        {
            let f = app.pivot_ui.grid_filter.as_ref().unwrap().active_field();
            assert!(f.expanded_years.is_empty());
            assert!(f.expanded_months.is_empty());
        }
        app.pivot_ui.grid_filter = None;

        // 5) 受保护工作表拒绝一键折叠，不改动模型与撤销栈
        let mut prot = sheetcore::protection::SheetProtection::default();
        prot.sheet = true;
        app.wb.sheets[1].protection = Some(prot);
        let depth_prot = app.undo.depth();
        app.open_pivot_grid_filter(pid, PivotFilterTarget::RowField(0), Pos2::new(40.0, 40.0));
        draw(&mut app, vec![]);
        let out = draw(&mut app, vec![]);
        let top_col = locate_all_text_rects(&out, &|t| t == "全部折叠")
            .first()
            .unwrap()
            .center();
        click(&mut app, top_col);
        assert!(app.wb.pivots[0].options.collapsed_rows.is_empty());
        assert!(app.wb.pivots[0].options.row_ext[1].collapsed_items.is_empty());
        assert_eq!(app.undo.depth(), depth_prot);
    }

    #[test]
    fn pivot_page_filter_counts_do_not_depend_on_room_for_an_unfiltered_report() {
        let _env = TestEnv::new("pivot-filter-cascade-edge");
        let ctx = egui::Context::default();
        // 张 has two records, 李 has three, 王 has two. 华北 is one of 王's two records.
        // A six-row unrestricted report fits at the first anchor only. With 张 selected
        // the real report needs five rows, so both anchors must offer the same choices.
        for free_rows in [6_u32, 5] {
            let (mut app, _) = cascade_sample(&ctx, ReportLayout::Tabular);
            let mut spec = app.wb.pivots[0].spec.clone();
            spec.rows.truncate(1);
            spec.filters[0].keep = vec!["张".into()];
            let anchor = (sheetcore::sync::MAX_ROWS - free_rows, 0);
            let mut model = PivotTableModel::new(
                "页筛选对照".into(), "明细".into(), Some(app.wb.sheet(0).identity), 1, anchor, spec,
            );
            model.options.report_layout = ReportLayout::Tabular;
            model.options.row_ext[0].label_filter = Some(PivotPredicate::new(CmpOp::Ne, "华北"));
            let pid = model.id;
            app.wb.pivots.push(model);
            assert!(app.recompute_pivot_by_id_checked(pid, "初始化页筛选", false), "{}", app.status);
            let report = &app.wb.pivots[1];
            assert_eq!(report.rect.2, anchor.0 + 4);
            assert_eq!(app.wb.sheet(1).value(report.rect.2, 1), Value::Number(3.));
            assert_eq!(report.last_meta.matched_row_count, 2);
            let mut expanded = report.clone_for_compute();
            expanded.spec.filters[0].keep.clear();
            let hypothetical = sheetcore::pivot_engine::compute_table_with_styles(
                app.wb.sheet(0), &app.wb.styles, &expanded,
            );
            assert_eq!(hypothetical.check_capacity().is_ok(), free_rows == 6);
            let before = (app.undo.depth(), app.doc_gen, app.wb.sheet(1).cell_revision());
            let report = report.clone();
            app.open_pivot_grid_filter(pid, PivotFilterTarget::PageFilter(0), Pos2::new(60., 40.));
            assert_eq!(
                sorted(listed(&mut app)),
                rows(&[("张", 2, true), ("李", 3, false), ("王", 1, false)]),
                "free_rows={free_rows}; capacity failure does not mean no records",
            );
            assert_eq!(app.wb.pivots[1], report);
            assert_eq!((app.undo.depth(), app.doc_gen, app.wb.sheet(1).cell_revision()), before);
        }
    }

    #[test]
    fn unavailable_pivot_counts_keep_choices_instead_of_reporting_no_records() {
        let _env = TestEnv::new("pivot-unavailable-counts");
        let ctx = egui::Context::default();
        let (mut app, _) = cascade_sample(&ctx, ReportLayout::Tabular);
        for row in 1..=200 {
            let data = app.wb.sheet_mut(0);
            for (col, key) in [(0, "East".to_owned()), (1, format!("A{row}")), (2, format!("B{row}")),
                (3, if row == 1 { "First" } else { "Rest" }.to_owned())] {
                data.set(row, col, Cell { value: Value::text(key), formula: None });
            }
            data.set(row, 4, Cell { value: Value::Number(1.), formula: None });
        }
        let mut spec = app.wb.pivots[0].spec.clone();
        spec.source.2 = 200;
        spec.rows.truncate(1);
        spec.cols = vec![AxisField::plain(1), AxisField::plain(2)];
        spec.filters[0].keep = vec!["First".into()];
        let mut model = PivotTableModel::new(
            "Filtered".into(), "明细".into(), Some(app.wb.sheet(0).identity), 1, (20, 0), spec,
        );
        model.options.row_ext[0].label_filter = Some(PivotPredicate::new(CmpOp::Ne, "West"));
        model.options.col_ext[1].show_all_items = true;
        let target = PivotFilterTarget::PageFilter(0);
        assert!(has_filter_outside_field(&model, target));
        app.wb.pivots.push(model.clone());
        let mut field = app.grid_filter_field(1, target, &[]).unwrap();
        assert_eq!(field.items.len(), 2);
        let initial = field.selected.clone();
        assert_eq!(initial.len(), 1);
        for asynchronous in [false, true] {
            let mut job = app.pivot_scope_job(model.clone(), target).unwrap();
            if asynchronous { job.rows = 20_001; }
            field.start_scope(job);
            field.apply_choice_action(ChoiceAction::Unique);
            let start = std::time::Instant::now();
            while field.poll_scope() {
                assert!(start.elapsed().as_secs() < 15);
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            assert_eq!(field.scope_len(), field.items.len());
            assert!(field.scope_unavailable && field.scope_hint().is_some());
            field.apply_choice_action(ChoiceAction::Duplicates);
            assert_eq!(field.selected, initial);
        }
        let mut dialog = scope::DialogScope::default();
        dialog.sync(&ctx, &field.items, || app.pivot_scope_job(model, target));
        assert!(matches!(dialog, scope::DialogScope::Unavailable));
        assert_eq!(dialog.list(&field.items).unwrap().len(), field.items.len());
        // A successful empty count must still show an empty list.
        field.set_scope(HashMap::new(), true);
        assert!(!field.scope_unavailable);
        assert_eq!(field.scope_len(), 0);
    }

    /// 地区 / 客户 / 渠道 为行字段，业务员为页筛选。华东：甲×2 乙×1；华南：甲×1 丙×2；华北：丁×1。
    fn cascade_sample(ctx: &egui::Context, layout: ReportLayout) -> (Box<SheetApp>, u64) {
        let mut app = SheetApp::new_with_context(ctx, None);
        let source = app.wb.sheet_mut(0);
        source.name = "明细".into();
        for (r, values) in [
            ["地区", "客户", "渠道", "业务员", "金额"],
            ["华东", "甲", "线上", "张", "1"],
            ["华东", "甲", "门店", "张", "2"],
            ["华东", "乙", "门店", "李", "4"],
            ["华南", "甲", "线上", "李", "8"],
            ["华南", "丙", "线上", "李", "16"],
            ["华南", "丙", "电话", "王", "32"],
            ["华北", "丁", "电话", "王", "64"],
        ]
        .into_iter()
        .enumerate()
        {
            for (c, v) in values.into_iter().enumerate() {
                let value = v.parse().map_or_else(|_| Value::text(v), Value::Number);
                source.set(r as u32, c as u32, Cell { value, formula: None });
            }
        }
        let id = source.identity;
        let mut model = PivotTableModel::new(
            "联动".into(),
            "明细".into(),
            Some(id),
            1,
            (0, 0),
            PivotSpec2 {
                source: (0, 0, 7, 4),
                rows: vec![AxisField::plain(0), AxisField::plain(1), AxisField::plain(2)],
                cols: vec![],
                values: vec![ValueField {
                    col: 4,
                    agg: Agg::Sum,
                    label: None,
                    show_as: ShowAs::Normal,
                    base: None,
                }],
                filters: vec![FilterField { col: 3, keep: Vec::new() }],
                layout: PivotLayout::default(),
            },
        );
        model.options.report_layout = layout;
        let pid = model.id;
        app.wb.sheets.push(Sheet::new("报表"));
        app.wb.pivots.push(model);
        app.load_sheet_view(1);
        app.recompute_pivot_by_id(pid, "init", false);
        (app, pid)
    }

    fn cascade_frame(app: &mut SheetApp, ctx: &egui::Context, events: Vec<egui::Event>) -> egui::FullOutput {
        ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 860.0))),
                events,
                ..Default::default()
            },
            |ctx| {
                app.draw_pivot_grid_filter_popup(ctx);
                app.draw_pivot_field_settings_popup(ctx);
            },
        )
    }

    fn cascade_click(app: &mut SheetApp, ctx: &egui::Context, label: &str) -> egui::FullOutput {
        cascade_frame(app, ctx, vec![]);
        let out = cascade_frame(app, ctx, vec![]);
        let pos = locate_text_rect(&out, &|t| t == label)
            .unwrap_or_else(|| panic!("缺少界面文字：{label}"))
            .center();
        let button = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        cascade_frame(app, ctx, vec![egui::Event::PointerMoved(pos)]);
        cascade_frame(app, ctx, vec![button(true)]);
        cascade_frame(app, ctx, vec![button(false)]);
        // 移开指针，悬停出现的「仅此」不影响下一次定位。
        cascade_frame(app, ctx, vec![egui::Event::PointerMoved(Pos2::new(2.0, 2.0))]);
        cascade_frame(app, ctx, vec![])
    }

    /// 当前列表按顺序展示的 (名称, 计数, 是否勾选)。
    fn listed(app: &mut SheetApp) -> Vec<(String, u32, bool)> {
        let st = app.pivot_ui.grid_filter.as_ref().expect("筛选弹窗应打开");
        let f = st.active_field();
        (0..f.scope_len())
            .map(|pos| {
                let it = &f.items[f.scope_index(pos)];
                (it.label.clone(), f.item_counts[&it.key], f.selected.contains(&it.key))
            })
            .collect()
    }

    fn rows(expected: &[(&str, u32, bool)]) -> Vec<(String, u32, bool)> {
        let mut v: Vec<_> = expected.iter().map(|&(l, n, on)| (l.to_owned(), n, on)).collect();
        v.sort();
        v
    }

    fn sorted(mut v: Vec<(String, u32, bool)>) -> Vec<(String, u32, bool)> {
        v.sort();
        v
    }

    #[test]
    fn pivot_filter_lists_cascade_across_fields_and_offer_duplicate_unique_actions() {
        let _env = TestEnv::new("pivot-filter-cascade");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let (mut app, pid) = cascade_sample(&ctx, ReportLayout::Tabular);
        let at = Pos2::new(60.0, 40.0);
        let matched = |app: &SheetApp| app.wb.pivots[0].last_meta.matched_row_count;

        // 没有任何筛选时仍列出整列。
        app.open_pivot_grid_filter(pid, PivotFilterTarget::RowField(1), at);
        assert_eq!(
            sorted(listed(&mut app)),
            rows(&[("甲", 3, true), ("乙", 1, true), ("丙", 2, true), ("丁", 1, true)])
        );
        app.pivot_ui.grid_filter = None;

        // 第一次筛选：地区去掉「华东」以外，只剩华东。
        app.open_pivot_grid_filter(pid, PivotFilterTarget::RowField(0), at);
        cascade_click(&mut app, &ctx, "华南");
        cascade_click(&mut app, &ctx, "华北");
        cascade_click(&mut app, &ctx, "确定");
        assert_eq!(matched(&app), 3);

        // 第二次筛选：客户只列出华东下的甲、乙，计数也按华东统计。
        app.open_pivot_grid_filter(pid, PivotFilterTarget::RowField(1), at);
        assert_eq!(sorted(listed(&mut app)), rows(&[("甲", 2, true), ("乙", 1, true)]));
        cascade_frame(&mut app, &ctx, vec![]);
        let out = cascade_frame(&mut app, &ctx, vec![]);
        for gone in ["丙", "丁"] {
            assert!(locate_text_rect(&out, &|t| t == gone).is_none(), "{gone} 不应再出现在列表中");
        }
        for action in ["重复项", "唯一项", "反选"] {
            assert!(locate_text_rect(&out, &|t| t == action).is_some(), "缺少 {action}");
        }
        assert!(locate_text_rect(&out, &|t| t == "共 2 项").is_some());

        cascade_click(&mut app, &ctx, "唯一项");
        assert_eq!(sorted(listed(&mut app)), rows(&[("甲", 2, false), ("乙", 1, true)]));
        cascade_click(&mut app, &ctx, "反选");
        assert_eq!(sorted(listed(&mut app)), rows(&[("甲", 2, true), ("乙", 1, false)]));
        cascade_click(&mut app, &ctx, "重复项");
        assert_eq!(sorted(listed(&mut app)), rows(&[("甲", 2, true), ("乙", 1, false)]));
        let depth = app.undo.depth().0;
        cascade_click(&mut app, &ctx, "确定");
        assert_eq!(app.undo.depth().0, depth + 1);
        assert_eq!(matched(&app), 2);

        // 第三次筛选：渠道同时受地区和客户限制。
        app.open_pivot_grid_filter(pid, PivotFilterTarget::RowField(2), at);
        assert_eq!(sorted(listed(&mut app)), rows(&[("线上", 1, true), ("门店", 1, true)]));
        app.pivot_ui.grid_filter = None;
        // 页筛选同样联动；回到第一个字段时不受自己的筛选限制，仍可重新勾选。
        app.open_pivot_grid_filter(pid, PivotFilterTarget::PageFilter(0), at);
        assert_eq!(sorted(listed(&mut app)), rows(&[("张", 2, true)]));
        app.pivot_ui.grid_filter = None;
        app.open_pivot_grid_filter(pid, PivotFilterTarget::RowField(0), at);
        assert_eq!(sorted(listed(&mut app)), rows(&[("华东", 2, true), ("华南", 1, false)]));
        app.pivot_ui.grid_filter = None;

        // 撤销第二次筛选后，候选项随之恢复。
        app.do_undo(false);
        app.open_pivot_grid_filter(pid, PivotFilterTarget::RowField(2), at);
        assert_eq!(sorted(listed(&mut app)), rows(&[("线上", 1, true), ("门店", 2, true)]));
    }

    #[test]
    fn pivot_filter_cascade_keeps_unlisted_choices_and_full_field_select_all() {
        let _env = TestEnv::new("pivot-filter-cascade-unlisted");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let (mut app, pid) = cascade_sample(&ctx, ReportLayout::Tabular);
        let at = Pos2::new(60.0, 40.0);
        let hidden = |app: &SheetApp| {
            let mut v = app.wb.pivots[0].options.row_ext[1].hidden_items.clone();
            v.sort();
            v
        };
        // 先隐藏华北的客户「丁」，再把地区缩到华东。
        app.wb.pivots[0].options.row_ext[1].hidden_items = vec!["丁".into()];
        app.wb.pivots[0].options.row_ext[0].hidden_items = vec!["华南".into(), "华北".into()];
        app.recompute_pivot_by_id(pid, "filters", false);

        // 逐项勾选只改看得见的项目：「丁」仍隐藏，「丙」没有被顺带隐藏。
        app.open_pivot_grid_filter(pid, PivotFilterTarget::RowField(1), at);
        assert_eq!(sorted(listed(&mut app)), rows(&[("甲", 2, true), ("乙", 1, true)]));
        cascade_click(&mut app, &ctx, "乙");
        cascade_click(&mut app, &ctx, "确定");
        assert_eq!(hidden(&app), ["丁", "乙"]);

        // 全部取消时不允许确定，否则报表会变成空表。
        app.open_pivot_grid_filter(pid, PivotFilterTarget::RowField(1), at);
        cascade_click(&mut app, &ctx, "甲");
        assert!(!app.pivot_ui.grid_filter.as_ref().unwrap().active_field().valid());
        // 「全部」针对整个字段：先后点两次分别为全选和清空，清空后只勾「乙」即只留「乙」。
        cascade_click(&mut app, &ctx, "全部");
        assert_eq!(app.pivot_ui.grid_filter.as_ref().unwrap().active_field().selected.len(), 4);
        cascade_click(&mut app, &ctx, "全部");
        cascade_click(&mut app, &ctx, "乙");
        cascade_click(&mut app, &ctx, "确定");
        assert_eq!(hidden(&app), ["丁", "丙", "甲"]);
        // 从筛选状态点「全部」再确定，等于取消本字段的筛选。
        app.open_pivot_grid_filter(pid, PivotFilterTarget::RowField(1), at);
        cascade_click(&mut app, &ctx, "全部");
        cascade_click(&mut app, &ctx, "确定");
        assert!(hidden(&app).is_empty());

        // 可见项目恰好都未勾选时，未改动本字段不应妨碍操作。
        app.wb.pivots[0].options.row_ext[1].hidden_items = vec!["甲".into(), "乙".into()];
        app.open_pivot_grid_filter(pid, PivotFilterTarget::RowField(1), at);
        assert_eq!(sorted(listed(&mut app)), rows(&[("甲", 2, false), ("乙", 1, false)]));
        assert!(app.pivot_ui.grid_filter.as_ref().unwrap().active_field().valid());

        // 搜索只在联动后的列表内进行。
        app.wb.pivots[0].options.row_ext[1].hidden_items.clear();
        app.open_pivot_grid_filter(pid, PivotFilterTarget::RowField(1), at);
        let field = &mut app.pivot_ui.grid_filter.as_mut().unwrap().fields[0];
        field.search = "丙".into();
        field.ensure_flat_counts_cache();
        assert!(field.flat_cache.matched.is_empty());
        assert_eq!(field.effective_selected_count(), 0);
        assert!(!field.valid());
        field.search = "甲".into();
        field.apply_choice_action(ChoiceAction::Unique);
        assert_eq!(field.effective_selected_count(), 0);
        field.apply_choice_action(ChoiceAction::Duplicates);
        assert_eq!(field.effective_selected(), HashSet::from(["甲".to_owned()]));
    }

    #[test]
    fn pivot_filter_cascade_follows_drafts_when_switching_compact_fields() {
        let _env = TestEnv::new("pivot-filter-cascade-drafts");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let (mut app, pid) = cascade_sample(&ctx, ReportLayout::Compact);
        app.open_pivot_grid_filter(pid, PivotFilterTarget::RowField(0), Pos2::new(60.0, 40.0));
        cascade_click(&mut app, &ctx, "华东");
        cascade_click(&mut app, &ctx, "华北");
        // 尚未确定就切换到「客户」：列表应已按草稿缩到华南。
        cascade_click(&mut app, &ctx, "地区");
        cascade_click(&mut app, &ctx, "客户");
        assert_eq!(sorted(listed(&mut app)), rows(&[("甲", 1, true), ("丙", 2, true)]));
        cascade_click(&mut app, &ctx, "重复项");
        assert_eq!(sorted(listed(&mut app)), rows(&[("甲", 1, false), ("丙", 2, true)]));
        // 回到「地区」：反过来受客户草稿限制，原有勾选保持不变。
        cascade_click(&mut app, &ctx, "客户");
        cascade_click(&mut app, &ctx, "地区  ●");
        assert_eq!(sorted(listed(&mut app)), rows(&[("华南", 2, true)]));
        let depth = app.undo.depth().0;
        cascade_click(&mut app, &ctx, "确定");
        assert_eq!(app.undo.depth().0, depth + 1, "两个字段的改动应合为一步撤销");
        assert_eq!(app.wb.pivots[0].last_meta.matched_row_count, 2);
        app.do_undo(false);
        assert_eq!(app.wb.pivots[0].last_meta.matched_row_count, 7);
    }

    #[test]
    fn pivot_report_filter_and_field_dialogs_list_only_items_left_by_other_fields() {
        let _env = TestEnv::new("pivot-filter-cascade-dialogs");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let (mut app, pid) = cascade_sample(&ctx, ReportLayout::Tabular);
        app.wb.pivots[0].options.row_ext[0].hidden_items = vec!["华南".into(), "华北".into()];
        app.recompute_pivot_by_id(pid, "filters", false);
        let items = |app: &mut SheetApp, col| {
            let model = SheetApp::clone_pivot_light(&app.wb.pivots[0]);
            app.distinct_items_for_col(&model, col, &GroupBy::None)
        };

        let sellers = items(&mut app, 3);
        app.pivot_ui.field_settings = Some(FieldSettingsPopup::Filter {
            pivot_id: pid,
            filter_idx: 0,
            selected: selected_member_keys(&sellers, &[], true),
            search: String::new(),
            distinct_items: sellers,
            scope: Default::default(),
        });
        cascade_frame(&mut app, &ctx, vec![]);
        let out = cascade_frame(&mut app, &ctx, vec![]);
        assert!(locate_text_rect(&out, &|t| t == "张").is_some());
        assert!(locate_text_rect(&out, &|t| t == "王").is_none(), "华东没有业务员「王」的记录");
        cascade_click(&mut app, &ctx, "张");
        cascade_click(&mut app, &ctx, "确定");
        let mut keep = app.wb.pivots[0].spec.filters[0].keep.clone();
        keep.sort();
        assert_eq!(keep, ["李", "王"], "未列出的「王」保留原有勾选");
        assert_eq!(app.wb.pivots[0].last_meta.matched_row_count, 1);

        let customers = items(&mut app, 1);
        app.pivot_ui.field_settings = Some(FieldSettingsPopup::Axis {
            pivot_id: pid,
            is_row: true,
            field_idx: 1,
            field: AxisField::plain(1),
            ext: AxisFieldExt::default(),
            field_kind: FieldKind::Text,
            bucket_step: "100".into(),
            top_n_count: "10".into(),
            search: String::new(),
            selected: selected_member_keys(&customers, &[], false),
            distinct_items: customers,
            scope: Default::default(),
        });
        cascade_frame(&mut app, &ctx, vec![]);
        let out = cascade_frame(&mut app, &ctx, vec![]);
        assert!(locate_text_rect(&out, &|t| t == "乙").is_some());
        for gone in ["甲", "丙", "丁"] {
            assert!(locate_text_rect(&out, &|t| t == gone).is_none(), "{gone}");
        }
    }

    #[test]
    fn pivot_filter_cascade_loads_large_sources_in_background() {
        let _env = TestEnv::new("pivot-filter-cascade-large");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let (mut app, pid) = cascade_sample(&ctx, ReportLayout::Tabular);
        const LAST: u32 = scope::COUNT_IMMEDIATE_ROWS as u32 + 7;
        for r in 8..=LAST {
            let source = app.wb.sheet_mut(0);
            for (c, v) in [["华东", "华南"][(r % 2) as usize], "丙", "线上", "李"].into_iter().enumerate() {
                source.set(r, c as u32, Cell { value: Value::text(v), formula: None });
            }
        }
        app.wb.pivots[0].spec.source.2 = LAST;
        app.wb.pivots[0].options.row_ext[0].hidden_items = vec!["华南".into()];
        let settle = |app: &mut SheetApp| {
            let start = std::time::Instant::now();
            while app.pivot_ui.grid_filter.as_ref().unwrap().active_field().pending_scope.is_some() {
                assert!(start.elapsed().as_secs() < 60, "后台统计未完成");
                std::thread::sleep(std::time::Duration::from_millis(5));
                cascade_frame(app, &ctx, vec![]);
            }
        };

        // 有其他筛选：结果出来之前显示统计提示，不能先摆出整列项目。
        app.open_pivot_grid_filter(pid, PivotFilterTarget::RowField(1), Pos2::new(60.0, 40.0));
        assert!(app.pivot_ui.grid_filter.as_ref().unwrap().active_field().scope_loading());
        settle(&mut app);
        let half = (LAST - 7) / 2;
        assert_eq!(
            sorted(listed(&mut app)),
            rows(&[("甲", 2, true), ("乙", 1, true), ("丙", half, true), ("丁", 1, true)])
        );

        // 没有其他筛选：列表立即可用，计数补齐前点击的「唯一项」随后生效。
        app.open_pivot_grid_filter(pid, PivotFilterTarget::RowField(0), Pos2::new(60.0, 40.0));
        let field = &mut app.pivot_ui.grid_filter.as_mut().unwrap().fields[0];
        assert!(!field.scope_loading() && field.pending_scope.is_some());
        assert_eq!(field.scope_len(), 3);
        field.apply_choice_action(ChoiceAction::Unique);
        assert_eq!(field.selected.len(), 2, "计数未就绪时不应误改勾选");
        settle(&mut app);
        let field = app.pivot_ui.grid_filter.as_ref().unwrap().active_field();
        assert_eq!(field.selected, HashSet::from(["华北".to_owned()]));

        // 关闭弹窗会丢弃未取回的结果。
        app.open_pivot_grid_filter(pid, PivotFilterTarget::RowField(1), Pos2::new(60.0, 40.0));
        app.pivot_ui.grid_filter = None;
        cascade_frame(&mut app, &ctx, vec![]);
        assert!(app.pivot_ui.grid_filter.is_none());
    }

    #[test]
    fn pivot_date_filter_tree_cascades_and_supports_duplicate_unique_actions() {
        let _env = TestEnv::new("pivot-filter-cascade-dates");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let (mut app, pid) = sample_wps_months(&ctx);
        // 1 月 15 日改为出现两次，其中一条属于 2 月分组。
        let sys = app.wb.date_system;
        let day = |m, d| sheetcore::formula::date_to_serial_in(sys, 2025, m, d).unwrap();
        app.wb.sheets[0].set(2, 1, Cell { value: Value::Number(day(1, 15)), formula: None });
        let at = Pos2::new(60.0, 40.0);
        let checked = |app: &SheetApp| {
            let f = app.pivot_ui.grid_filter.as_ref().unwrap().active_field();
            let mut v: Vec<_> = (0..f.scope_len())
                .map(|p| &f.items[f.scope_index(p)])
                .filter(|it| f.selected.contains(&it.key))
                .map(|it| it.label.clone())
                .collect();
            v.sort();
            v
        };
        app.open_pivot_grid_filter(pid, PivotFilterTarget::RowField(1), at);
        cascade_click(&mut app, &ctx, "重复项");
        assert_eq!(checked(&app), ["2025/1/15"]);
        cascade_click(&mut app, &ctx, "唯一项");
        assert_eq!(checked(&app), ["2025/10/5", "2025/12/20"]);

        app.wb.pivots[0].options.row_ext[0].hidden_items = vec!["2025-1月".into(), "2025-12月".into()];
        app.open_pivot_grid_filter(pid, PivotFilterTarget::RowField(1), at);
        cascade_frame(&mut app, &ctx, vec![]);
        let field = app.pivot_ui.grid_filter.as_ref().unwrap().active_field();
        let months: Vec<_> = field.date_cache.years[0].months.iter().map(|m| m.month).collect();
        assert_eq!(months, [1, 10], "12 月已被月份字段筛掉");
        // 剩下的 1 月 15 日只对应一条记录，按当前筛选结果应算唯一项。
        cascade_click(&mut app, &ctx, "唯一项");
        assert_eq!(checked(&app), ["2025/1/15", "2025/10/5"]);
    }

    #[test]
    fn pivot_filter_popup_sets_subtotals_with_current_state_and_undo() {
        let _env = TestEnv::new("pivot-filter-popup-subtotals");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let (mut app, pid) = cascade_sample(&ctx, ReportLayout::Compact);
        let at = Pos2::new(60.0, 40.0);
        let region = PivotFilterTarget::RowField(0);
        let state = |app: &SheetApp| app.pivot_filter_subtotal_state(0, region);
        let height = |app: &SheetApp| app.wb.pivots[0].rect.2;
        assert_eq!(state(&app), SubtotalPos::Bottom);
        let (depth, full) = (app.undo.depth().0, height(&app));

        // 点当前状态不产生撤销记录。
        app.open_pivot_grid_filter(pid, region, at);
        cascade_click(&mut app, &ctx, "底部");
        assert_eq!(app.undo.depth().0, depth);

        // 关闭后报表少掉汇总行，可撤销、重做。
        app.open_pivot_grid_filter(pid, region, at);
        cascade_click(&mut app, &ctx, "不显示");
        assert!(app.pivot_ui.grid_filter.is_none());
        assert_eq!(state(&app), SubtotalPos::Off);
        assert!(height(&app) < full);
        assert_eq!(app.undo.depth().0, depth + 1);
        app.do_undo(false);
        assert_eq!((state(&app), height(&app)), (SubtotalPos::Bottom, full));
        app.do_undo(true);
        assert_eq!(state(&app), SubtotalPos::Off);
        app.open_pivot_grid_filter(pid, region, at);
        cascade_click(&mut app, &ctx, "顶部");
        assert_eq!(app.wb.pivots[0].options.subtotal_pos, SubtotalPos::Top);

        // 该字段被单独关闭时显示为「不显示」，再选位置即可恢复。
        app.wb.pivots[0].options.row_ext[0].set_subtotal_mode(SubtotalMode::None);
        app.recompute_pivot_by_id(pid, "field off", false);
        assert_eq!(state(&app), SubtotalPos::Off);
        app.open_pivot_grid_filter(pid, region, at);
        cascade_click(&mut app, &ctx, "底部");
        assert_eq!(state(&app), SubtotalPos::Bottom);
        assert_eq!(height(&app), full);

        // 受保护的报表拒绝修改且无副作用。
        app.wb.sheets[1].protection = Some(Default::default());
        let depth = app.undo.depth().0;
        app.pivot_set_subtotal_pos_from_filter(pid, region, SubtotalPos::Off);
        assert_eq!((state(&app), height(&app), app.undo.depth().0), (SubtotalPos::Bottom, full, depth));
    }

    #[test]
    fn pivot_filter_popup_hides_subtotals_for_single_level_reports() {
        let _env = TestEnv::new("pivot-filter-popup-subtotals-single");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let (mut app, pid) = cascade_sample(&ctx, ReportLayout::Compact);
        app.wb.pivots[0].spec.rows.truncate(1);
        app.wb.pivots[0].options.row_ext.truncate(1);
        app.recompute_pivot_by_id(pid, "single", false);
        app.open_pivot_grid_filter(pid, PivotFilterTarget::RowField(0), Pos2::new(60.0, 40.0));
        cascade_frame(&mut app, &ctx, vec![]);
        let out = cascade_frame(&mut app, &ctx, vec![]);
        assert!(locate_text_rect(&out, &|t| t == "确定").is_some());
        assert!(locate_text_rect(&out, &|t| t == "分类汇总").is_none());
    }

    #[test]
    fn ocr_pivot_ui_h16_immediate_rule_actions_ignore_invalid_and_uncommitted_drafts() {
        let _env = TestEnv::new("ocr-pivot-ui-h16-immediate-rules");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let (mut app, pid) = sample(&ctx);

        let draw = |app: &mut SheetApp, events: Vec<egui::Event>| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
                    events,
                    ..Default::default()
                },
                |ctx| {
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

        // Case 1: Unmatched search "zzz" makes draft invalid (`!field.valid()`).
        // Applying a Label Filter via dialog OK MUST still commit cleanly (never silently dropped)
        // and MUST NOT write uncommitted search/checkbox drafts into `hidden_items`.
        app.open_pivot_grid_filter(pid, PivotFilterTarget::RowField(0), Pos2::new(40.0, 40.0));
        {
            let st = app.pivot_ui.grid_filter.as_mut().unwrap();
            st.fields[0].search = "zzz_no_match".into();
            assert!(!st.fields[0].valid());
        }
        draw(&mut app, vec![]);
        let out = draw(&mut app, vec![]);
        let out = click(&mut app, label_pos(&out, "标签筛选(L)"));
        let out = click(&mut app, label_pos(&out, "等于…"));
        click(&mut app, label_pos(&out, "输入标签内容…"));
        let out = draw(&mut app, vec![egui::Event::Text("South".into())]);
        click(&mut app, label_pos(&out, "确定"));
        assert!(app.pivot_ui.grid_filter.is_none());
        let p = &app.wb.pivots[0];
        assert_eq!(
            p.options.row_ext[0]
                .label_filter
                .as_ref()
                .map(|r| (r.rule.op, r.rule.val.as_str())),
            Some((CmpOp::Eq, "South"))
        );
        assert!(
            p.options.row_ext[0].hidden_items.is_empty(),
            "uncommitted search must not contaminate hidden_items"
        );
        assert_eq!(p.last_meta.matched_row_count, 1);

        // Case 2: With search draft "zzz_no_match" (`!valid()`), clicking "清除标签筛选"
        // MUST clear the label filter cleanly instead of silently failing.
        app.open_pivot_grid_filter(pid, PivotFilterTarget::RowField(0), Pos2::new(40.0, 40.0));
        {
            let st = app.pivot_ui.grid_filter.as_mut().unwrap();
            st.fields[0].search = "zzz_no_match".into();
            assert!(!st.fields[0].valid());
        }
        draw(&mut app, vec![]);
        let out = draw(&mut app, vec![]);
        let out = click(&mut app, label_pos(&out, "标签筛选(L)"));
        click(&mut app, label_pos(&out, "清除标签筛选"));
        assert!(app.pivot_ui.grid_filter.is_none());
        assert!(app.wb.pivots[0].options.row_ext[0].label_filter.is_none());
        assert_eq!(app.wb.pivots[0].last_meta.matched_row_count, 3);

        // Case 3: Matching search draft "North" + another compact field's dirty checkbox draft
        // MUST NOT contaminate hidden_items when setting Label Filter "等于 South".
        app.open_pivot_grid_filter(pid, PivotFilterTarget::RowField(0), Pos2::new(40.0, 40.0));
        {
            let mut st = app.pivot_ui.grid_filter.take().unwrap();
            st.fields[0].search = "North".into();
            app.select_grid_filter_field(&mut st, 0, PivotFilterTarget::RowField(1));
            st.fields[1].selected.remove("Tea");
            st.fields[1].mark_selection_changed();
            app.select_grid_filter_field(&mut st, 0, PivotFilterTarget::RowField(0));
            st.fields[0].search = "North".into();
            app.pivot_ui.grid_filter = Some(st);
        }
        draw(&mut app, vec![]);
        let out = draw(&mut app, vec![]);
        let out = click(&mut app, label_pos(&out, "标签筛选(L)"));
        let out = click(&mut app, label_pos(&out, "等于…"));
        click(&mut app, label_pos(&out, "输入标签内容…"));
        let out = draw(&mut app, vec![egui::Event::Text("South".into())]);
        click(&mut app, label_pos(&out, "确定"));
        let p = &app.wb.pivots[0];
        assert_eq!(
            p.options.row_ext[0]
                .label_filter
                .as_ref()
                .map(|r| r.rule.val.as_str()),
            Some("South")
        );
        assert!(
            p.options.row_ext[0].hidden_items.is_empty(),
            "matching search draft 'North' must not be committed alongside Label Filter 'South'"
        );
        assert!(
            p.options.row_ext[1].hidden_items.is_empty(),
            "uncommitted checkbox draft on another visited compact field must not be committed"
        );
        assert_eq!(p.last_meta.matched_row_count, 1);

        // Case 4: Clear Filter ("清空条件(C)") with an invalid search draft + another invalid field
        // MUST still clear the committed filter cleanly and support Undo.
        let depth_before = app.undo.depth();
        app.open_pivot_grid_filter(pid, PivotFilterTarget::RowField(0), Pos2::new(40.0, 40.0));
        {
            let mut st = app.pivot_ui.grid_filter.take().unwrap();
            app.select_grid_filter_field(&mut st, 0, PivotFilterTarget::RowField(1));
            st.fields[1].selected.clear();
            st.fields[1].mark_selection_changed();
            assert!(!st.fields[1].valid());
            app.select_grid_filter_field(&mut st, 0, PivotFilterTarget::RowField(0));
            st.fields[0].search = "zzz_no_match".into();
            assert!(!st.fields[0].valid());
            app.pivot_ui.grid_filter = Some(st);
        }
        draw(&mut app, vec![]);
        let out = draw(&mut app, vec![]);
        click(&mut app, label_pos(&out, "清空条件(C)"));
        assert!(app.wb.pivots[0].options.row_ext[0].label_filter.is_none());
        assert_eq!(app.wb.pivots[0].last_meta.matched_row_count, 3);
        assert_eq!(app.undo.depth().0, depth_before.0 + 1);
        app.do_undo(false);
        assert!(app.wb.pivots[0].options.row_ext[0].label_filter.is_some());

        // Case 5: Date period immediate action with invalid search draft commits cleanly.
        let (mut dapp, dpid) = sample_wps_months(&ctx);
        dapp.open_pivot_grid_filter(dpid, PivotFilterTarget::RowField(1), Pos2::new(40.0, 40.0));
        dapp.pivot_ui.grid_filter.as_mut().unwrap().fields[0].search = "zzz_none".into();
        assert!(!dapp.pivot_ui.grid_filter.as_ref().unwrap().fields[0].valid());
        let mut st = dapp.pivot_ui.grid_filter.take().unwrap();
        let df = DateFilter {
            kind: sheetcore::pivot_field_filter::date::DateFilterKind::InQuarter(1),
            first: None,
            last: None,
        };
        dapp.apply_grid_filter_commit(0, &st, GridFilterCommit::SetDateFilter(Some(df)));
        assert_eq!(dapp.wb.pivots[0].options.row_ext[1].date_filter, Some(df));
        assert!(dapp.wb.pivots[0].options.row_ext[1].hidden_items.is_empty());
        // Value & TopN immediate actions with invalid search draft also commit cleanly.
        dapp.open_pivot_grid_filter(dpid, PivotFilterTarget::RowField(0), Pos2::new(40.0, 40.0));
        st = dapp.pivot_ui.grid_filter.take().unwrap();
        st.fields[0].search = "zzz_none".into();
        let tn = TopNFilter::items(TopNKind::Top, 2, 0);
        dapp.apply_grid_filter_commit(0, &st, GridFilterCommit::SetTopN(Some(tn)));
        assert_eq!(dapp.wb.pivots[0].options.row_ext[0].top_n, Some(tn));
        assert!(dapp.wb.pivots[0].options.row_ext[0].hidden_items.is_empty());
    }

    #[test]
    fn ocr_pivot_ui_m10_date_tree_excludes_plain_numbers_and_invalid_date_text() {
        use sheetcore::model::DateSystem;
        let serial_2024 =
            sheetcore::formula::date_to_serial_in(DateSystem::D1900, 2024, 3, 15).unwrap();
        let date_item = DistinctFieldItem {
            key: sheetcore::pivot::typed_member_key(
                &Value::Number(serial_2024),
                &GroupBy::None,
                true,
            ),
            label: "2024/3/15".into(),
        };
        let zero_date_item = DistinctFieldItem {
            key: sheetcore::pivot::typed_member_key(&Value::Number(0.0), &GroupBy::None, true),
            label: "1904/1/1".into(),
        };
        let plain_num_100 = DistinctFieldItem {
            key: sheetcore::pivot::typed_member_key(&Value::Number(100.0), &GroupBy::None, false),
            label: "100".into(),
        };
        let text_decimal = DistinctFieldItem {
            key: sheetcore::pivot::typed_member_key(
                &Value::Text("2024.5".into()),
                &GroupBy::None,
                false,
            ),
            label: "2024.5".into(),
        };
        let text_bad_cal = DistinctFieldItem {
            key: sheetcore::pivot::typed_member_key(
                &Value::Text("2024-02-31".into()),
                &GroupBy::None,
                false,
            ),
            label: "2024-02-31".into(),
        };
        let text_date_str = DistinctFieldItem {
            key: sheetcore::pivot::typed_member_key(
                &Value::Text("2024-01-15".into()),
                &GroupBy::None,
                false,
            ),
            label: "2024-01-15".into(),
        };

        // 1900 date system: only genuine date-tagged serial >= 1.0 belongs in the date tree
        assert_eq!(item_date_ymd(&date_item, DateSystem::D1900), Some((2024, 3, 15)));
        assert_eq!(item_date_ymd(&zero_date_item, DateSystem::D1900), None);
        assert_eq!(item_date_ymd(&plain_num_100, DateSystem::D1900), None);
        assert_eq!(item_date_ymd(&text_decimal, DateSystem::D1900), None);
        assert_eq!(item_date_ymd(&text_bad_cal, DateSystem::D1900), None);
        assert_eq!(item_date_ymd(&text_date_str, DateSystem::D1900), None);

        // 1904 date system: serial 0.0 is valid 1904-01-01
        assert_eq!(
            item_date_ymd(&zero_date_item, DateSystem::D1904),
            Some((1904, 1, 1))
        );
        assert_eq!(item_date_ymd(&plain_num_100, DateSystem::D1904), None);

        // Date tree cache puts plain 100 and text items into `non_dates`, never under 1900/2024
        let items = vec![
            date_item,
            plain_num_100,
            text_decimal,
            text_bad_cal,
            text_date_str,
        ];
        let mut field = GridFilterField::new(
            PivotFilterTarget::RowField(0),
            "MixedDate".into(),
            empty_filter_settings(0),
            items,
            HashMap::new(),
            Some(DateSystem::D1900),
        );
        field.ensure_date_tree_cache(DateSystem::D1900);
        assert_eq!(field.date_cache.years.len(), 1);
        assert_eq!(field.date_cache.years[0].year, 2024);
        assert_eq!(field.date_cache.years[0].item_indices, vec![0]);
        assert_eq!(field.date_cache.non_dates, vec![1, 2, 3, 4]);
    }
}
