use super::{
    AxisField, AxisFieldExt, FilterField, GroupBy, PivotDragPayload,
    PivotDragSource, PivotTableModel, PivotZone, Sheet, ShowAs, Value, ValueField, ValueFieldExt,
    egui, theme,
};
use sheetcore::pivot_engine::default_value_aggregation;
use sheetcore::style::StyleTable;
use std::collections::{BTreeSet, HashSet};

impl PivotZone {
    fn len(self, model: &PivotTableModel) -> usize {
        match self {
            Self::Row => model.spec.rows.len(),
            Self::Col => model.spec.cols.len(),
            Self::Filter => model.spec.filters.len(),
            Self::Value => model.spec.values.len(),
        }
    }

    pub(super) fn col_at(self, model: &PivotTableModel, i: usize) -> Option<u32> {
        match self {
            Self::Row => model.spec.rows.get(i).map(|f| f.col),
            Self::Col => model.spec.cols.get(i).map(|f| f.col),
            Self::Filter => model.spec.filters.get(i).map(|f| f.col),
            Self::Value => model.spec.values.get(i).map(|f| f.col),
        }
    }

    fn axis_at(self, model: &PivotTableModel, i: usize) -> Option<&AxisField> {
        match self {
            Self::Row => model.spec.rows.get(i),
            Self::Col => model.spec.cols.get(i),
            _ => None,
        }
    }

    pub(super) fn invalidate_collapsed_paths(
        self,
        model: &mut PivotTableModel,
        first_changed: usize,
    ) {
        let paths = match self {
            Self::Row => &mut model.options.collapsed_rows,
            Self::Col => &mut model.options.collapsed_cols,
            _ => return,
        };
        paths.retain(|path| path.len() <= first_changed);
    }
}

type Placement = (PivotDragPayload, PivotZone, Option<usize>);

pub(super) enum ChipAct {
    None,
    Click,
    FilterSort,
    ToggleSubtotal,
    ExpandField,
    CollapseField,
    Remove,
}

pub(super) fn field_placement_menu(
    ui: &mut egui::Ui,
    current: Option<PivotZone>,
) -> Option<PivotZone> {
    let mut result = None;
    for (zone, zh, en) in [
        (PivotZone::Filter, "筛选器", "Filters"),
        (PivotZone::Col, "列", "Columns"),
        (PivotZone::Row, "行", "Rows"),
        (PivotZone::Value, "值", "Values"),
    ] {
        if current == Some(zone) {
            continue;
        }
        let label = if crate::i18n::is_en() {
            if current.is_some() {
                format!("Move to {en}")
            } else {
                format!("Add to {en}")
            }
        } else {
            let verb = if current.is_some() {
                "移动到"
            } else {
                "添加到"
            };
            format!("{verb}「{zh}」")
        };
        if crate::ui_kit::popup_item(ui, &label, true, 0.0).clicked() {
            result = Some(zone);
            ui.close_menu();
        }
    }
    result
}

/// The drop target is an insertion slot before removing the source. Moving
/// down by one therefore uses index + 2 for real and virtual fields alike.
fn reorder_menu(ui: &mut egui::Ui, index: usize, count: usize) -> Option<usize> {
    if count <= 1 {
        return None;
    }
    ui.separator();
    for (zh, en, slot, enabled) in [
        ("上移", "Move Up", index.saturating_sub(1), index > 0),
        ("下移", "Move Down", index + 2, index + 1 < count),
        ("移至开头", "Move to Beginning", 0, index > 0),
        ("移至末尾", "Move to End", count, index + 1 < count),
    ] {
        if crate::ui_kit::popup_item(ui, crate::i18n::pick(zh, en), enabled, 0.0).clicked() {
            ui.close_menu();
            return Some(slot);
        }
    }
    None
}

fn draw_zone_chip_menu(
    ui: &mut egui::Ui,
    action: &mut ChipAct,
    placement: &mut Option<Placement>,
    payload: impl Fn() -> PivotDragPayload,
    (zone, index, count): (PivotZone, usize, usize),
    subtotal_on: Option<bool>,
) {
    if zone != PivotZone::Value
        && crate::ui_kit::popup_item(
            ui, crate::i18n::pick("筛选与排序…", "Filter & Sort…"), true, 0.0,
        ).clicked()
    {
        *action = ChipAct::FilterSort;
        ui.close_menu();
    }
    if let Some(sub_on) = subtotal_on {
        let sub_lbl = if sub_on {
            crate::i18n::pick("✓ 分类汇总", "✓ Subtotals")
        } else {
            crate::i18n::pick("分类汇总", "Subtotals")
        };
        if crate::ui_kit::popup_item(ui, sub_lbl, true, 0.0).clicked() {
            *action = ChipAct::ToggleSubtotal;
            ui.close_menu();
        }
        if index + 1 < count {
            if crate::ui_kit::popup_item(
                ui,
                crate::i18n::pick("展开整个字段", "Expand Entire Field"),
                true,
                0.0,
            )
            .clicked()
            {
                *action = ChipAct::ExpandField;
                ui.close_menu();
            }
            if crate::ui_kit::popup_item(
                ui,
                crate::i18n::pick("折叠整个字段", "Collapse Entire Field"),
                true,
                0.0,
            )
            .clicked()
            {
                *action = ChipAct::CollapseField;
                ui.close_menu();
            }
        }
    }
    let settings = if zone == PivotZone::Value {
        crate::i18n::pick("值字段设置…", "Value Field Settings…")
    } else {
        crate::i18n::pick("字段设置…", "Field Settings…")
    };
    if crate::ui_kit::popup_item(ui, settings, true, 0.0).clicked() {
        *action = ChipAct::Click;
        ui.close_menu();
    }
    ui.separator();
    if let Some(target) = field_placement_menu(ui, Some(zone)) {
        *placement = Some((payload(), target, None));
    }
    if let Some(at) = reorder_menu(ui, index, count) {
        *placement = Some((payload(), zone, Some(at)));
    }
    ui.separator();
    if crate::ui_kit::popup_item(ui, crate::i18n::pick("移除字段", "Remove Field"), true, 0.0).clicked() {
        *action = ChipAct::Remove;
        ui.close_menu();
    }
}

fn draw_clamped_chip_popup(
    ui: &mut egui::Ui,
    menu_id: egui::Id,
    anchor: egui::Rect,
    add_contents: impl FnOnce(&mut egui::Ui, &mut bool),
) {
    let pass_id = menu_id.with("pass");
    if !ui.memory(|m| m.is_popup_open(menu_id)) {
        crate::ui_kit::clear_popup_dismiss_pass(ui.ctx(), pass_id);
        return;
    }
    let screen = ui.ctx().screen_rect();
    let preferred_w = if crate::i18n::is_en() { 196.0_f32 } else { 152.0_f32 };
    let pop_w = preferred_w.min((screen.width() - 16.0).max(120.0));
    let last_h = ui
        .ctx()
        .data(|d| d.get_temp::<f32>(menu_id.with("h")))
        .unwrap_or(180.0);
    let pos_x = anchor
        .left()
        .clamp(screen.left() + 4.0, (screen.right() - pop_w - 4.0).max(screen.left() + 4.0));
    let below_space = screen.bottom() - anchor.bottom() - 8.0;
    let pos_y = if below_space < last_h && anchor.top() - screen.top() > below_space {
        (anchor.top() - last_h - 3.0).max(screen.top() + 4.0)
    } else {
        (anchor.bottom() + 3.0).min((screen.bottom() - last_h - 4.0).max(screen.top() + 4.0))
    };
    let mut close_now = false;
    let area = egui::Area::new(menu_id)
        .order(egui::Order::Tooltip)
        .fixed_pos(egui::pos2(pos_x, pos_y))
        .constrain(true)
        .show(ui.ctx(), |ui| {
            crate::ui_kit::popup_frame(ui.style()).show(ui, |ui| {
                ui.set_width((pop_w - 12.0).max(108.0));
                ui.spacing_mut().item_spacing.y = 2.0;
                egui::ScrollArea::vertical()
                    .id_salt(menu_id.with("scroll"))
                    .max_height((screen.height() - 28.0).max(60.0))
                    .auto_shrink([false, true])
                    .show(ui, |ui| add_contents(ui, &mut close_now));
            });
        });
    ui.ctx()
        .data_mut(|d| d.insert_temp(menu_id.with("h"), area.response.rect.height()));
    if close_now
        || crate::ui_kit::should_dismiss_popup(ui.ctx(), pass_id, &[anchor, area.response.rect])
    {
        ui.memory_mut(|m| m.close_popup());
        crate::ui_kit::clear_popup_dismiss_pass(ui.ctx(), pass_id);
    }
}

fn chip_caret_button(ui: &mut egui::Ui, color: egui::Color32, tip: &str) -> egui::Response {
    let resp = crate::ui_kit::arrow_glyph_button(ui, egui::vec2(16.0, 18.0), color);
    crate::ui_kit::focus_ring(ui, &resp, resp.rect, 3.0);
    crate::ui_kit::a11y_name(&resp, tip, ui.is_enabled(), None);
    resp.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text(tip)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn draw_zone_chip(
    ui: &mut egui::Ui,
    text: &str,
    highlighted: bool,
    drag: &mut Option<PivotDragPayload>,
    (zone, index, count): (PivotZone, usize, usize),
    col: u32,
    name: &str,
    subtotal_on: Option<bool>,
    placement: &mut Option<Placement>,
) -> (ChipAct, f32) {
    let pal = theme::palette();
    let mut action = ChipAct::None;
    let payload = || PivotDragPayload {
        source: PivotDragSource::Zone(zone, index),
        col,
        label: name.to_owned(),
    };
    let frame = egui::Frame::NONE
        .fill(if highlighted {
            pal.accent_tint
        } else {
            pal.card_bg
        })
        .stroke(egui::Stroke::new(
            1.0_f32,
            if highlighted {
                pal.accent
            } else {
                pal.card_border
            },
        ))
        .corner_radius(4.0)
        .inner_margin(egui::Margin::symmetric(6, 2))
        .show(ui, |ui| {
            ui.set_width((ui.available_width() - 2.0).max(24.0));
            let size = egui::vec2(ui.available_width(), ui.spacing().interact_size.y);
            ui.allocate_ui_with_layout(size, egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let tip = crate::i18n::pick("移除字段", "Remove Field");
                let (rm_r, remove) = ui.allocate_exact_size(egui::vec2(18.0, 18.0), egui::Sense::click());
                if remove.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                let rm_hov = crate::ui_kit::anim_hover(ui.ctx(), remove.id.with("piv_rm"), remove.hovered());
                if rm_hov > 0.01 {
                    ui.painter().rect_filled(
                        rm_r,
                        3.0,
                        crate::ui_kit::lerp_color(egui::Color32::TRANSPARENT, pal.hover, rm_hov),
                    );
                }
                crate::ui_icons::draw_mono(
                    ui.painter(),
                    rm_r.shrink(4.0),
                    crate::ui_icons::Icon::Close,
                    crate::ui_kit::lerp_color(pal.text_weak, pal.text, rm_hov),
                );
                crate::ui_kit::focus_ring(ui, &remove, rm_r, 3.0);
                crate::ui_kit::a11y_name(&remove, tip, ui.is_enabled(), None);
                if remove.on_hover_text(tip).clicked() {
                    action = ChipAct::Remove;
                }
                let menu_id = ui.make_persistent_id(("pivot_chip_menu", zone as u8, index, col));
                let tip = if zone == PivotZone::Value {
                    crate::i18n::pick(
                        "值字段菜单（设置 / 移动 / 移除）",
                        "Value field menu (Settings / Move / Remove)",
                    )
                } else {
                    crate::i18n::pick(
                        "字段菜单（设置 / 移动 / 移除）",
                        "Field menu (Settings / Move / Remove)",
                    )
                };
                let drop_btn = chip_caret_button(ui, pal.text_weak, tip);
                if drop_btn.clicked() {
                    let was_open = ui.memory(|m| m.is_popup_open(menu_id));
                    ui.memory_mut(|m| m.toggle_popup(menu_id));
                    if !was_open {
                        crate::ui_kit::clear_popup_dismiss_pass(ui.ctx(), menu_id.with("pass"));
                    }
                }
                draw_clamped_chip_popup(ui, menu_id, drop_btn.rect, |ui, close_now| {
                    let had_place = placement.is_some();
                    draw_zone_chip_menu(
                        ui,
                        &mut action,
                        &mut *placement,
                        payload,
                        (zone, index, count),
                        subtotal_on,
                    );
                    if !matches!(action, ChipAct::None) || (!had_place && placement.is_some()) {
                        *close_now = true;
                    }
                });
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    let label = ui.add_sized(
                        [ui.available_width(), ui.spacing().interact_size.y],
                        egui::Label::new(
                            egui::RichText::new(text).size(11.0).color(if highlighted {
                                pal.accent
                            } else {
                                pal.text
                            }),
                        )
                        .truncate()
                        .selectable(false)
                        .sense(egui::Sense::click_and_drag()),
                    );
                    if label.hovered() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    if label.drag_started() {
                        *drag = Some(payload());
                    } else if label.clicked() {
                        action = ChipAct::Click;
                    }
                    label.context_menu(|ui| {
                        draw_zone_chip_menu(
                            ui,
                            &mut action,
                            placement,
                            payload,
                            (zone, index, count),
                            subtotal_on,
                        );
                    });
                });
            });
        });
    ui.add_space(3.0);
    (action, frame.response.rect.center().y)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn draw_values_virtual_chip(
    ui: &mut egui::Ui,
    text: &str,
    drag: &mut Option<PivotDragPayload>,
    zone: PivotZone,
    visual_index: usize,
    visual_count: usize,
    placement: &mut Option<Placement>,
) -> f32 {
    let pal = theme::palette();
    let payload = || PivotDragPayload {
        source: PivotDragSource::ValuesVirtual,
        col: u32::MAX,
        label: text.to_owned(),
    };
    let draw_menu = |ui: &mut egui::Ui, placement: &mut Option<Placement>| {
        let (other_zone, other_zh, other_en) = if zone == PivotZone::Row {
            (PivotZone::Col, "列", "Columns")
        } else {
            (PivotZone::Row, "行", "Rows")
        };
        let mv_lbl = if crate::i18n::is_en() {
            format!("Move to {other_en}")
        } else {
            format!("移动到「{other_zh}」")
        };
        if crate::ui_kit::popup_item(ui, &mv_lbl, true, 0.0).clicked() {
            *placement = Some((payload(), other_zone, None));
            ui.close_menu();
        }
        if let Some(at) = reorder_menu(ui, visual_index, visual_count) {
            *placement = Some((payload(), zone, Some(at)));
        }
    };
    let frame = egui::Frame::NONE
        .fill(pal.accent_tint)
        .stroke(egui::Stroke::new(1.0_f32, pal.accent))
        .corner_radius(4.0)
        .inner_margin(egui::Margin::symmetric(6, 2))
        .show(ui, |ui| {
            ui.set_width((ui.available_width() - 2.0).max(24.0));
            let size = egui::vec2(ui.available_width(), ui.spacing().interact_size.y);
            ui.allocate_ui_with_layout(size, egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let menu_id = ui.make_persistent_id(("pivot_val_virtual_menu", zone as u8, visual_index));
                let drop_btn = chip_caret_button(
                    ui,
                    pal.accent,
                    crate::i18n::pick(
                        "移动 Σ 值位置（行 / 列 / 排序）",
                        "Move Σ Values (Rows / Columns / Reorder)",
                    ),
                );
                if drop_btn.clicked() {
                    let was_open = ui.memory(|m| m.is_popup_open(menu_id));
                    ui.memory_mut(|m| m.toggle_popup(menu_id));
                    if !was_open {
                        crate::ui_kit::clear_popup_dismiss_pass(ui.ctx(), menu_id.with("pass"));
                    }
                }
                draw_clamped_chip_popup(ui, menu_id, drop_btn.rect, |ui, close_now| {
                    let had_place = placement.is_some();
                    draw_menu(ui, &mut *placement);
                    if !had_place && placement.is_some() {
                        *close_now = true;
                    }
                });
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    let label = ui.add_sized(
                        [ui.available_width(), ui.spacing().interact_size.y],
                        egui::Label::new(
                            egui::RichText::new(text)
                                .size(11.0)
                                .strong()
                                .color(pal.accent),
                        )
                        .truncate()
                        .selectable(false)
                        .sense(egui::Sense::click_and_drag()),
                    );
                    if label.hovered() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    if label.drag_started() {
                        *drag = Some(payload());
                    }
                    label.context_menu(|ui| {
                        draw_menu(ui, placement);
                    });
                });
            });
        });
    ui.add_space(3.0);
    frame.response.rect.center().y
}

pub(super) fn remove_from_zone(model: &mut PivotTableModel, zone: PivotZone, index: usize) {
    if index >= zone.len(model) {
        return;
    }
    model.ensure_ext_synced();
    zone.invalidate_collapsed_paths(model, index);
    match zone {
        PivotZone::Filter => {
            let field = model.spec.filters.remove(index);
            model.options.page_multiple.remove(&field.col);
        }
        PivotZone::Row => {
            model.spec.rows.remove(index);
            model.options.row_ext.remove(index);
        }
        PivotZone::Col => {
            model.spec.cols.remove(index);
            model.options.col_ext.remove(index);
        }
        PivotZone::Value => {
            model.spec.values.remove(index);
            model.options.val_ext.remove(index);
            model.options.remap_value_indices(|old| match old.cmp(&index) {
                std::cmp::Ordering::Less => Some(old),
                std::cmp::Ordering::Equal => None,
                std::cmp::Ordering::Greater => Some(old - 1),
            });
        }
    }
}

pub(super) fn remove_col_everywhere(model: &mut PivotTableModel, col: u32) {
    for zone in [
        PivotZone::Filter,
        PivotZone::Col,
        PivotZone::Row,
        PivotZone::Value,
    ] {
        for i in (0..zone.len(model)).rev() {
            if zone.col_at(model, i) == Some(col) {
                remove_from_zone(model, zone, i);
            }
        }
    }
}

fn move_to<T>(items: &mut Vec<T>, from: usize, to: usize) {
    let item = items.remove(from);
    items.insert(to, item);
}

pub(super) fn group_year_month(model: &mut PivotTableModel, zone: PivotZone, index: usize) -> bool {
    let Some(col) = zone.axis_at(model, index).map(|field| field.col) else {
        return false;
    };
    model.ensure_ext_synced();
    let (fields, extras) = if zone == PivotZone::Row {
        (&mut model.spec.rows, &mut model.options.row_ext)
    } else {
        (&mut model.spec.cols, &mut model.options.col_ext)
    };
    let year = fields
        .iter()
        .position(|f| f.col == col && f.group == GroupBy::Year);
    let month = fields
        .iter()
        .position(|f| f.col == col && f.group == GroupBy::Month);
    match (year, month) {
        (Some(_), Some(_)) => return false,
        (None, Some(i)) if i == index => {
            fields.insert(
                index,
                AxisField {
                    col,
                    group: GroupBy::Year,
                },
            );
            extras.insert(index, AxisFieldExt::default());
        }
        (Some(i), None) if i == index => {
            fields.insert(
                index + 1,
                AxisField {
                    col,
                    group: GroupBy::Month,
                },
            );
            extras.insert(index + 1, AxisFieldExt::default());
        }
        _ => {
            fields[index].group = if year.is_some() {
                GroupBy::Month
            } else {
                GroupBy::Year
            };
            extras[index].hidden_items.clear();
            if year.is_none() && month.is_none() {
                fields.insert(
                    index + 1,
                    AxisField {
                        col,
                        group: GroupBy::Month,
                    },
                );
                extras.insert(index + 1, AxisFieldExt::default());
            }
        }
    }
    zone.invalidate_collapsed_paths(model, index);
    true
}

fn reorder(model: &mut PivotTableModel, zone: PivotZone, from: usize, boundary: usize) -> bool {
    let to = boundary - usize::from(boundary > from);
    if to == from {
        return false;
    }
    model.ensure_ext_synced();
    zone.invalidate_collapsed_paths(model, from.min(to));
    match zone {
        PivotZone::Filter => move_to(&mut model.spec.filters, from, to),
        PivotZone::Row => {
            move_to(&mut model.spec.rows, from, to);
            move_to(&mut model.options.row_ext, from, to);
        }
        PivotZone::Col => {
            move_to(&mut model.spec.cols, from, to);
            move_to(&mut model.options.col_ext, from, to);
        }
        PivotZone::Value => {
            move_to(&mut model.spec.values, from, to);
            move_to(&mut model.options.val_ext, from, to);
            model.options.remap_value_indices(|old| {
                Some(if old == from {
                    to
                } else if from < old && old <= to {
                    old - 1
                } else if to <= old && old < from {
                    old + 1
                } else {
                    old
                })
            });
        }
    }
    true
}

fn existing_dimension(model: &PivotTableModel, col: u32) -> Option<(PivotZone, usize)> {
    let mut grouped = None;
    for zone in [PivotZone::Row, PivotZone::Col, PivotZone::Filter] {
        for i in 0..zone.len(model) {
            if zone.col_at(model, i) == Some(col) {
                if zone
                    .axis_at(model, i)
                    .is_none_or(|field| field.group == GroupBy::None)
                {
                    return Some((zone, i));
                }
                grouped = Some((zone, i));
            }
        }
    }
    grouped
}

// Report filters store included raw items; axes store excluded (possibly grouped) items.
fn visible_raw_items(
    sheet: &Sheet,
    styles: &StyleTable,
    source: (u32, u32, u32, u32),
    field: &AxisField,
    hidden: &[String],
) -> Vec<String> {
    if source.0 >= source.2 {
        return Vec::new();
    }
    let sheet = &*sheetcore::pivot_source::canonical_source(sheet, source, field.col);
    let mut kept = BTreeSet::new();
    let hidden: sheetcore::pivot::MemberSelection<'_> = hidden.iter().map(String::as_str).collect();
    let mut visit = |row: Option<u32>| {
        let key = |group| row.map_or_else(
            || sheetcore::pivot::member_key(&Value::Empty, group),
            |row| sheetcore::pivot_engine::source_member_key(sheet, styles, row, field.col, group),
        );
        let grouped = key(&field.group);
        if !hidden.contains(&grouped) {
            kept.insert(key(&GroupBy::None));
        }
    };
    let mut present = 0;
    for (pos, _) in sheet.iter_rect_views((source.0 + 1, field.col, source.2, field.col)) {
        visit(Some(pos.row));
        present += 1;
    }
    if present < source.2 - source.0 {
        visit(None);
    }
    kept.into_iter().collect()
}

pub(super) fn insert_value(model: &mut PivotTableModel, col: u32, index: usize, agg: sheetcore::pivot::Agg) {
    let pos = index.min(model.spec.values.len());
    model.ensure_ext_synced();
    model.spec.values.insert(pos, ValueField { col, agg, label: None, show_as: ShowAs::Normal, base: None });
    model.options.val_ext.insert(pos, ValueFieldExt::default());
    model.options.remap_value_indices(|old| Some(old + usize::from(old >= pos)));
}

/// Project a visual insertion boundary onto both the real axis and the
/// position of Σ. Crossing Σ alone is a layout change even on a one-field axis.
pub(super) fn drop_around_values(
    model: &mut PivotTableModel, payload: &PivotDragPayload, target: PivotZone,
    boundary: usize, slot: usize, source: &Sheet, styles: &StyleTable,
) -> bool {
    let origin = match payload.source {
        PivotDragSource::Zone(zone, i) if zone == target && zone.col_at(model, i) == Some(payload.col) => Some(i),
        _ => None,
    };
    let before = boundary <= slot;
    let logical = boundary - usize::from(!before);
    let moved = apply_field_drop(model, payload, target, Some(logical), source, styles);
    if !moved && origin.is_none() { return false; }
    let new_slot = slot - usize::from(origin.is_some_and(|i| i < slot)) + usize::from(before);
    if new_slot == slot && model.options.values_pos.is_some() { return moved; }
    if new_slot == slot && !moved { return false; }
    model.options.values_pos = Some(new_slot);
    if new_slot != slot { target.invalidate_collapsed_paths(model, slot.min(new_slot)); }
    true
}

pub(super) fn apply_field_drop(
    model: &mut PivotTableModel,
    payload: &PivotDragPayload,
    target: PivotZone,
    insert_at: Option<usize>,
    source: &Sheet,
    styles: &StyleTable,
) -> bool {
    if payload.source == PivotDragSource::ValuesVirtual {
        let target_axis = match target {
            PivotZone::Row => sheetcore::pivot_engine::ValuesAxis::Row,
            PivotZone::Col => sheetcore::pivot_engine::ValuesAxis::Col,
            _ => return false,
        };
        let axis_len = if target_axis == sheetcore::pivot_engine::ValuesAxis::Row {
            model.spec.rows.len()
        } else {
            model.spec.cols.len()
        };
        let same_axis = model.options.values_axis == target_axis;
        let old_pos = model.options.values_pos.unwrap_or(axis_len).min(axis_len);
        let new_pos = if let Some(boundary) = insert_at {
            if same_axis {
                boundary.saturating_sub(usize::from(boundary > old_pos)).min(axis_len)
            } else {
                boundary.min(axis_len)
            }
        } else {
            axis_len
        };
        if same_axis && new_pos == old_pos {
            return false;
        }
        model.options.values_axis = target_axis;
        model.options.values_pos = Some(new_pos);
        PivotZone::Row.invalidate_collapsed_paths(model, 0);
        PivotZone::Col.invalidate_collapsed_paths(model, 0);
        return true;
    }
    let col = payload.col;
    let origin = match payload.source {
        PivotDragSource::Zone(zone, i) if zone.col_at(model, i) == Some(col) => Some((zone, i)),
        PivotDragSource::FieldList(field)
            if col == field && (model.spec.source.1..=model.spec.source.3).contains(&col) =>
        {
            None
        }
        _ => return false,
    };
    let pos = insert_at.unwrap_or(usize::MAX).min(target.len(model));
    if let Some((zone, i)) = origin
        && zone == target
    {
        return reorder(model, zone, i, pos);
    }
    if target == PivotZone::Value {
        let agg = default_value_aggregation(source, styles, model.spec.source, col);
        if let Some((zone, i)) = origin {
            remove_from_zone(model, zone, i);
        }
        insert_value(model, col, pos, agg);
        return true;
    }

    let dimension = origin
        .filter(|(zone, _)| *zone != PivotZone::Value)
        .or_else(|| existing_dimension(model, col));
    // Explicit year and month chips represent different levels of the same source column.
    let dragged_axis = origin.and_then(|(zone, i)| zone.axis_at(model, i));
    let duplicate = (0..target.len(model)).any(|i| {
        target.col_at(model, i) == Some(col)
            && match (dragged_axis, target.axis_at(model, i)) {
                (Some(a), Some(b)) => a.group == b.group,
                _ => true,
            }
    });
    if duplicate || dimension.is_some_and(|(zone, _)| zone == target) {
        return false;
    }

    let mut axis = AxisField::plain(col);
    let mut ext = AxisFieldExt::default();
    let mut keep = Vec::new();
    if let Some((zone, i)) = dimension {
        match zone {
            PivotZone::Row | PivotZone::Col => {
                let (fields, extras) = if zone == PivotZone::Row {
                    (&model.spec.rows, &model.options.row_ext)
                } else {
                    (&model.spec.cols, &model.options.col_ext)
                };
                axis = fields[i].clone();
                ext = extras.get(i).cloned().unwrap_or_default();
                if target == PivotZone::Filter && !ext.hidden_items.is_empty() {
                    keep = visible_raw_items(source, styles, model.spec.source, &axis, &ext.hidden_items);
                    if keep.is_empty() {
                        // An empty report-filter selection means "all"; it cannot represent no matches.
                        return false;
                    }
                }
            }
            PivotZone::Filter => {
                let selected = &model.spec.filters[i].keep;
                if !selected.is_empty() {
                    let allowed: HashSet<&str> = selected.iter().map(String::as_str).collect();
                    ext.hidden_items =
                        sheetcore::pivot_engine::distinct_field_items_with_styles(source, Some(styles), model.spec.source, col, &GroupBy::None)
                            .into_iter()
                            .map(|item| item.key)
                            .filter(|key| !sheetcore::pivot::member_is_selected(key, &allowed))
                            .collect();
                }
            }
            PivotZone::Value => return false,
        }
        remove_from_zone(model, zone, i);
    }
    model.ensure_ext_synced();
    target.invalidate_collapsed_paths(model, pos);
    match target {
        PivotZone::Filter => model.spec.filters.insert(pos, FilterField { col, keep }),
        PivotZone::Row => {
            model.spec.rows.insert(pos, axis);
            model.options.row_ext.insert(pos, ext);
        }
        PivotZone::Col => {
            model.spec.cols.insert(pos, axis);
            model.options.col_ext.insert(pos, ext);
        }
        PivotZone::Value => unreachable!(),
    }
    if let Some((PivotZone::Value, i)) = origin {
        remove_from_zone(model, PivotZone::Value, i);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use sheetcore::model::Cell;
    use sheetcore::pivot::Agg;
    use sheetcore::pivot_engine::{FieldSortMode, TopNFilter, TopNKind};
    use sheetcore::pivot_multi::PivotSpec2;

    #[test]
    fn pivot_reorder_menu_disables_edges_and_returns_insertion_slots() {
        let _env = crate::test_env::TestEnv::new("pivot-reorder-menu-clicks");
        let _ = crate::i18n::sync_current_lang(crate::i18n::AppLang::EnUs);
        let ctx = egui::Context::default();
        let mut time = 0.0;
        let mut frame = |index, count, events| {
            let mut target = None;
            time += 0.1;
            let out = ctx.run(egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(240.0, 240.0))),
                time: Some(time), events, ..Default::default()
            }, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    crate::ui_kit::popup_frame(ui.style()).show(ui, |ui| {
                        ui.set_width(180.0);
                        if let Some(slot) = reorder_menu(ui, index, count) {
                            target = Some(slot);
                        }
                    });
                });
            });
            (out, target)
        };
        let locate = |out: &egui::FullOutput, label: &str| {
            out.shapes.iter().find_map(|item| match &item.shape {
                egui::Shape::Text(text) if text.galley.text() == label => {
                    Some(egui::Rect::from_min_size(text.pos, text.galley.size()).center())
                }
                _ => None,
            })
        };
        assert!(locate(&frame(0, 1, vec![]).0, "Move Up").is_none());
        for (index, label, expected) in [
            (0, "Move Up", None),
            (0, "Move Down", Some(2)),
            (1, "Move to Beginning", Some(0)),
            (1, "Move to End", Some(3)),
            (2, "Move Down", None),
            (2, "Move Up", Some(1)),
        ] {
            let (out, _) = frame(index, 3, vec![]);
            let pos = locate(&out, label).unwrap_or_else(|| panic!("missing {label}"));
            let pointer = |pressed| egui::Event::PointerButton {
                pos, button: egui::PointerButton::Primary, pressed,
                modifiers: egui::Modifiers::NONE,
            };
            let _ = frame(index, 3, vec![egui::Event::PointerMoved(pos), pointer(true)]);
            let (_, result) = frame(index, 3, vec![pointer(false)]);
            assert_eq!(result, expected, "{label} from {index}");
        }
    }

    #[test]
    fn pivot_field_chips_share_the_visible_drop_area() {
        let _env = crate::test_env::TestEnv::new("pivot-compact-field-chips");
        let ctx = egui::Context::default();
        let mut centers = Vec::new();
        let _ = ctx.run(Default::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let card = crate::SheetApp::draw_drop_zone_card(ui, "行", PivotZone::Row, 155., 118., false, None, |ui| {
                    for (i, name) in ["地区", "城市", "客户"].iter().enumerate() {
                        let (_, y) = draw_zone_chip(ui, name, false, &mut None, (PivotZone::Row, i, 3), i as u32, name, Some(true), &mut None);
                        centers.push(y);
                    }
                });
                assert!(centers.last().unwrap() < &card.bottom());
                assert!(centers.windows(2).all(|w| w[1] > w[0] && w[1] - w[0] < 35.));
            });
        });
    }

    fn report() -> (PivotTableModel, Sheet, StyleTable) {
        let mut sheet = Sheet::new("明细");
        for (r, row) in [
            ["地区", "金额", "数量"],
            ["东", "12", "1"],
            ["西", "18", "2"],
            ["南", "5", "3"],
        ]
        .iter()
        .enumerate()
        {
            for (c, raw) in row.iter().enumerate() {
                let value = raw
                    .parse::<f64>()
                    .map(Value::Number)
                    .unwrap_or_else(|_| Value::Text((*raw).into()));
                sheet.set(
                    r as u32,
                    c as u32,
                    Cell {
                        value,
                        formula: None,
                    },
                );
            }
        }
        let model = PivotTableModel::new(
            "报表".into(),
            sheet.name.clone(),
            Some(sheet.identity),
            1,
            (0, 0),
            PivotSpec2 {
                source: (0, 0, 3, 2),
                rows: vec![],
                cols: vec![],
                values: vec![],
                filters: vec![],
                layout: Default::default(),
            },
        );
        (model, sheet, StyleTable::new())
    }

    fn from_list(col: u32) -> PivotDragPayload {
        PivotDragPayload {
            source: PivotDragSource::FieldList(col),
            col,
            label: String::new(),
        }
    }

    fn from_zone(zone: PivotZone, i: usize, col: u32) -> PivotDragPayload {
        PivotDragPayload {
            source: PivotDragSource::Zone(zone, i),
            ..from_list(col)
        }
    }

    #[test]
    fn pivot_field_placement_keeps_one_dimension_and_independent_value_instances() {
        use PivotZone::*;
        let (mut m, sh, styles) = report();
        assert!(apply_field_drop(
            &mut m,
            &from_list(0),
            Row,
            None,
            &sh,
            &styles
        ));
        m.options.row_ext[0].sort = FieldSortMode::PinyinDesc;
        m.options.row_ext[0].hidden_items = vec!["东".into()];
        assert!(!apply_field_drop(
            &mut m,
            &from_list(0),
            Row,
            None,
            &sh,
            &styles
        ));
        assert!(apply_field_drop(
            &mut m,
            &from_list(0),
            Col,
            None,
            &sh,
            &styles
        ));
        assert!(m.spec.rows.is_empty());
        assert_eq!(m.spec.cols.len(), 1);
        assert_eq!(m.options.col_ext[0].sort, FieldSortMode::PinyinDesc);
        assert_eq!(m.options.col_ext[0].hidden_items, ["东"]);
        assert!(apply_field_drop(
            &mut m,
            &from_list(0),
            Value,
            None,
            &sh,
            &styles
        ));
        assert!(apply_field_drop(
            &mut m,
            &from_list(0),
            Value,
            None,
            &sh,
            &styles
        ));
        assert_eq!(m.spec.cols.len(), 1);
        assert_eq!(m.spec.values.len(), 2);
        assert_eq!(m.spec.values[1].agg, Agg::Count);
        assert!(!apply_field_drop(
            &mut m,
            &from_zone(Value, 0, 0),
            Col,
            None,
            &sh,
            &styles
        ));
        assert_eq!(m.spec.values.len(), 2);
        assert!(apply_field_drop(
            &mut m,
            &from_zone(Col, 0, 0),
            Filter,
            None,
            &sh,
            &styles
        ));
        assert_eq!(m.spec.filters[0].keep, ["南", "西"]);
        assert!(apply_field_drop(
            &mut m,
            &from_zone(Value, 1, 0),
            Row,
            None,
            &sh,
            &styles
        ));
        assert!(m.spec.filters.is_empty());
        assert_eq!(m.options.row_ext[0].hidden_items, ["东"]);
        assert_eq!(m.spec.values.len(), 1);
        remove_col_everywhere(&mut m, 0);
        assert!(m.spec.rows.is_empty() && m.spec.values.is_empty());
        assert!(m.options.row_ext.is_empty() && m.options.val_ext.is_empty());
    }

    #[test]
    fn pivot_field_reordering_preserves_grouped_levels_sort_and_top_n_measure() {
        use PivotZone::*;
        let (mut m, sh, styles) = report();
        m.spec.rows = vec![
            AxisField {
                col: 0,
                group: GroupBy::Year,
            },
            AxisField {
                col: 0,
                group: GroupBy::Month,
            },
        ];
        m.ensure_ext_synced();
        m.options.row_ext[1].show_subtotal = false;
        m.options.collapsed_rows = vec![vec!["2025".into()], vec!["2025".into(), "2025-05".into()]];
        assert!(apply_field_drop(
            &mut m,
            &from_zone(Row, 1, 0),
            Col,
            None,
            &sh,
            &styles
        ));
        assert_eq!(m.spec.rows[0].group, GroupBy::Year);
        assert_eq!(m.spec.cols[0].group, GroupBy::Month);
        assert!(!m.options.col_ext[0].show_subtotal);
        assert_eq!(m.options.collapsed_rows, [vec!["2025"]]);
        for col in [1, 2, 1] {
            assert!(apply_field_drop(
                &mut m,
                &from_list(col),
                Value,
                None,
                &sh,
                &styles
            ));
        }
        m.spec.values[2].label = Some("末次金额".into());
        m.options.val_ext[2].num_format = Some("0.00".into());
        m.options.row_ext[0].sort = FieldSortMode::ValueDesc(2);
        m.options.col_ext[0].value_filter = Some((1, sheetcore::pivot_field_filter::PivotPredicate::new(
            sheetcore::sort_filter::CmpOp::Gt, "3"
        )));
        m.options.col_ext[0].top_n = Some(TopNFilter::items(TopNKind::Top, 3, 1));
        assert!(apply_field_drop(
            &mut m,
            &from_zone(Value, 2, 1),
            Value,
            Some(0),
            &sh,
            &styles
        ));
        assert_eq!(m.spec.values[0].label.as_deref(), Some("末次金额"));
        assert_eq!(m.options.val_ext[0].num_format.as_deref(), Some("0.00"));
        assert_eq!(m.options.row_ext[0].sort, FieldSortMode::ValueDesc(0));
        assert_eq!(m.options.col_ext[0].top_n.unwrap().value_idx, 2);
        assert!(apply_field_drop(
            &mut m,
            &from_list(2),
            Value,
            Some(0),
            &sh,
            &styles
        ));
        assert_eq!(m.options.col_ext[0].top_n.unwrap().value_idx, 3);
        assert_eq!(m.options.col_ext[0].value_filter.as_ref().unwrap().0, 3);
        remove_from_zone(&mut m, Value, 1);
        assert_eq!(m.options.row_ext[0].sort, FieldSortMode::Source);
        assert_eq!(m.options.col_ext[0].top_n.unwrap().value_idx, 2);
        remove_from_zone(&mut m, Value, 2);
        assert!(m.options.col_ext[0].top_n.is_none());
        assert!(m.options.col_ext[0].value_filter.is_none());
        assert!(!apply_field_drop(
            &mut m,
            &from_zone(Value, 7, 1),
            Col,
            None,
            &sh,
            &styles
        ));
    }

    #[test]
    fn pivot_field_moves_preserve_a_single_typed_selection() {
        let (mut model, mut sheet, styles) = report();
        for (row, value) in [Value::Number(1.), Value::text("1"), Value::Empty].into_iter().enumerate() {
            sheet.set(row as u32 + 1, 0, Cell { value, formula: None });
        }
        let number = sheetcore::pivot::member_key(&Value::Number(1.), &GroupBy::None);
        let text = sheetcore::pivot::member_key(&Value::text("1"), &GroupBy::None);
        let missing = sheetcore::pivot::member_key(&Value::Empty, &GroupBy::None);
        assert!(apply_field_drop(&mut model, &from_list(0), PivotZone::Row, None, &sheet, &styles));
        model.options.row_ext[0].hidden_items = vec![text.clone()];
        assert!(apply_field_drop(&mut model, &from_zone(PivotZone::Row, 0, 0), PivotZone::Filter, None, &sheet, &styles));
        assert_eq!(model.spec.filters[0].keep.iter().collect::<BTreeSet<_>>(), BTreeSet::from([&number, &missing]));
        assert!(apply_field_drop(&mut model, &from_zone(PivotZone::Filter, 0, 0), PivotZone::Col, None, &sheet, &styles));
        assert_eq!(model.options.col_ext[0].hidden_items, [text]);
    }

    #[test]
    fn pivot_year_month_grouping_keeps_an_existing_month_and_its_filter() {
        let (mut m, _, _) = report();
        m.spec.rows.push(AxisField {
            col: 0,
            group: GroupBy::Month,
        });
        m.ensure_ext_synced();
        m.options.row_ext[0].hidden_items.push("2026-01".into());
        assert!(group_year_month(&mut m, PivotZone::Row, 0));
        assert_eq!(
            m.spec
                .rows
                .iter()
                .map(|field| &field.group)
                .collect::<Vec<_>>(),
            [&GroupBy::Year, &GroupBy::Month]
        );
        assert_eq!(m.options.row_ext[1].hidden_items, ["2026-01"]);
        assert!(!group_year_month(&mut m, PivotZone::Row, 1));
    }

    #[test]
    fn pivot_deferred_field_layout_is_per_report_and_applies_as_one_undo_step() {
        use crate::{SheetApp, test_env::TestEnv};
        let env = TestEnv::new("pivot-deferred-layout");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.seed_pivot_demo_data();
        for _ in 0..2 {
            app.sheet_idx = 0;
            app.sel = (0, 0);
            app.sel_end = app.sel;
            app.open_pivot_create_wizard(None);
            let mut wizard = app.pivot_ui.create_wizard.take().unwrap();
            wizard.dest_new_sheet = true;
            wizard.selected_preset = Some(0);
            app.create_pivot_from_wizard(wizard);
        }
        assert_eq!(app.wb.pivots.len(), 2);
        let original_counts: Vec<_> = app
            .wb
            .pivots
            .iter()
            .map(|model| model.spec.values.len())
            .collect();
        for (i, &count) in original_counts.iter().enumerate() {
            app.wb.pivots[i].options.defer_layout_update = true;
            let mut edited = app.pivot_field_layout(i);
            edited.spec.values.push(edited.spec.values[0].clone());
            app.apply_pivot_field_layout(i, edited, "添加统计", false);
            assert_eq!(app.wb.pivots[i].spec.values.len(), count);
            let mut edited = app.pivot_field_layout(i);
            edited.spec.values.last_mut().unwrap().agg = Agg::Avg;
            app.apply_pivot_field_layout(i, edited, "修改汇总", false);
        }
        let path = env.path("未更新.xlsx");
        sheetcore::xlsx::save(&path, &app.wb).unwrap();
        let read = sheetcore::xlsx::load(&path).unwrap();
        assert_eq!(
            read.pivots
                .iter()
                .map(|m| m.spec.values.len())
                .collect::<Vec<_>>(),
            original_counts
        );
        assert!(app.pivot_ui.pending_undo_pivots_before.is_none());

        let target = app.wb.pivots[0].target_sheet;
        app.sheet_idx = 0;
        app.wb.sheets[target].protection = Some(Default::default());
        app.apply_pivot_field_layout(0, app.pivot_field_layout(0), "更新", true);
        assert_eq!(app.wb.pivots[0].spec.values.len(), original_counts[0]);
        assert_eq!(app.pivot_ui.deferred_field_layouts.len(), 2);
        app.wb.sheets[target].protection = None;
        app.apply_pivot_field_layout(0, app.pivot_field_layout(0), "更新", true);
        assert_eq!(app.wb.pivots[0].spec.values.len(), original_counts[0] + 1);
        assert_eq!(app.wb.pivots[0].spec.values.last().unwrap().agg, Agg::Avg);
        assert_eq!(app.pivot_ui.deferred_field_layouts.len(), 1);
        app.do_undo(false);
        assert_eq!(app.wb.pivots[0].spec.values.len(), original_counts[0]);
        assert_eq!(
            app.pivot_field_layout(1).spec.values.len(),
            original_counts[1] + 1
        );
        // Another command changed the live layout while the second field list was hidden.
        let stale = app.pivot_field_layout(1);
        app.wb.pivots[1].spec.values[0].label = Some("已由其他操作改名".into());
        app.apply_pivot_field_layout(1, stale, "更新", true);
        assert_eq!(app.wb.pivots[1].spec.values.len(), original_counts[1]);
        assert_eq!(
            app.wb.pivots[1].spec.values[0].label.as_deref(),
            Some("已由其他操作改名")
        );
        assert!(app.pivot_ui.deferred_field_layouts.is_empty());
    }
}
