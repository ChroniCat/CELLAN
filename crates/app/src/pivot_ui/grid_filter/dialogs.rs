//! Dedicated WPS/Excel-grade rule filter dialogs and active filter summary pills
//! for PivotTable fields (Label Filter, Value Filter, Top 10 Filter, Date Filter).
//! Pure UI module — zero direct references to `SheetApp`, `Workbook`, or `Sheet`.

use crate::i18n::{is_en, pick};
use crate::theme;
use crate::ui_icons::{self, Icon};
use crate::ui_kit;
use eframe::egui::{self, Align2, FontId, Pos2, Rect, Sense, Stroke, Vec2};
use sheetcore::model::{DateSystem, Value};
use sheetcore::pivot_engine::{DistinctFieldItem, FieldSortMode, TopNFilter, TopNKind, TopNMode};
use sheetcore::pivot_field_filter::{
    OPERATORS, PivotPredicate,
    date::{DateFilter, DateFilterKind, choice_label, format_input, parse_input, today},
    operator_label,
};
use sheetcore::sort_filter::CmpOp;

/// Currently open flyout submenu on the pivot filter popup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PivotFilterSubmenu {
    Label,
    Date,
    Value,
}

/// Active modal condition dialog opened from the pivot filter submenu or summary pill.
#[derive(Clone, Debug)]
pub(super) enum PivotRuleDialog {
    Label {
        op: CmpOp,
        inverted: bool,
        val1: String,
        val2: String,
        focus_first: bool,
    },
    Value {
        value_idx: usize,
        op: CmpOp,
        inverted: bool,
        val1: String,
        val2: String,
        focus_first: bool,
    },
    TopN {
        kind: TopNKind,
        mode: TopNMode,
        threshold: String,
        value_idx: usize,
        focus_first: bool,
    },
    Date {
        kind: DateFilterKind,
        first: String,
        last: String,
        focus_first: bool,
    },
}

/// Outcome returned from drawing a dedicated rule dialog.
pub(super) enum RuleDialogOutcome {
    KeepOpen,
    Cancelled,
    ClearRule,
    ApplyLabel(PivotPredicate),
    ApplyValue(usize, PivotPredicate),
    ApplyTopN(TopNFilter),
    ApplyDate(DateFilter),
}

/// Actions triggered from active condition summary pills inside the popup.
pub(super) enum PillAction {
    None,
    EditLabel,
    ClearLabel,
    EditDate,
    ClearDate,
    EditValue,
    ClearValue,
    EditTopN,
    ClearTopN,
    OpenMoreSort,
}

/// Label filter operators grouped with WPS/Excel menu dividers.
pub(super) const LABEL_MENU_GROUPS: &[&[(CmpOp, bool)]] = &[
    &[(CmpOp::Eq, false), (CmpOp::Ne, false)],
    &[
        (CmpOp::Begins, false),
        (CmpOp::Begins, true),
        (CmpOp::Ends, false),
        (CmpOp::Ends, true),
    ],
    &[(CmpOp::Contains, false), (CmpOp::NotContains, false)],
    &[
        (CmpOp::Gt, false),
        (CmpOp::Ge, false),
        (CmpOp::Lt, false),
        (CmpOp::Le, false),
        (CmpOp::Between, false),
        (CmpOp::Between, true),
    ],
];

/// Value filter comparison operators grouped with WPS/Excel menu dividers.
pub(super) const VALUE_MENU_GROUPS: &[&[(CmpOp, bool)]] = &[
    &[(CmpOp::Eq, false), (CmpOp::Ne, false)],
    &[
        (CmpOp::Gt, false),
        (CmpOp::Ge, false),
        (CmpOp::Lt, false),
        (CmpOp::Le, false),
        (CmpOp::Between, false),
        (CmpOp::Between, true),
    ],
];

/// Render a polished WPS/Fluent menu row with optional icon, active checkmark, badge, and submenu arrow.
#[allow(clippy::too_many_arguments)]
pub(super) fn menu_row(
    ui: &mut egui::Ui,
    label: &str,
    enabled: bool,
    icon: Option<Icon>,
    checked: bool,
    badge: Option<&str>,
    arrow: Option<egui::Direction>,
    highlighted: bool,
) -> egui::Response {
    let pal = theme::palette();
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 24.0), sense);
    let fg = if enabled { pal.text } else { pal.text_muted };
    if enabled && (resp.hovered() || highlighted || resp.is_pointer_button_down_on()) {
        let bg = if resp.is_pointer_button_down_on() {
            pal.pressed
        } else {
            pal.hover
        };
        ui.painter()
            .rect_filled(rect.shrink2(Vec2::new(3.0, 1.0)), 4.0, bg);
    }
    if enabled && resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let start = if let Some(ic) = icon {
        let ic_rect = Rect::from_center_size(
            Pos2::new(rect.left() + 17.0, rect.center().y),
            Vec2::splat(15.0),
        );
        let ic_col = if !enabled {
            pal.text_muted
        } else if checked {
            pal.accent
        } else {
            pal.text_weak
        };
        ui_icons::draw_mono(ui.painter(), ic_rect, ic, ic_col);
        if checked {
            let dot = Pos2::new(rect.left() + 24.5, rect.top() + 7.5);
            ui.painter().circle_filled(dot, 2.5, pal.accent);
        }
        rect.left() + 33.0
    } else if checked {
        let cx = rect.left() + 14.0;
        let cy = rect.center().y;
        let st = Stroke::new(1.6_f32, pal.accent);
        ui.painter()
            .line_segment([Pos2::new(cx - 3.5, cy), Pos2::new(cx - 0.8, cy + 3.0)], st);
        ui.painter()
            .line_segment([Pos2::new(cx - 0.8, cy + 3.0), Pos2::new(cx + 4.0, cy - 3.0)], st);
        rect.left() + 26.0
    } else {
        rect.left() + 12.0
    };

    let mut right = rect.right() - if arrow.is_some() { 22.0 } else { 8.0 };
    if let Some(badge_txt) = badge
        && !badge_txt.is_empty()
    {
        let bg_galley = ui.painter().layout_no_wrap(
            badge_txt.to_owned(),
            FontId::proportional(10.0),
            pal.accent,
        );
        let bw = (bg_galley.size().x + 10.0).min((right - start - 40.0).max(0.0));
        if bw >= 22.0 {
            let pill = Rect::from_min_max(
                Pos2::new(right - bw, rect.center().y - 8.5),
                Pos2::new(right, rect.center().y + 8.5),
            );
            ui.painter().rect_filled(pill, 8.5, pal.accent_tint);
            ui.painter().galley(
                Pos2::new(
                    pill.left() + (pill.width() - bg_galley.size().x).max(0.0) * 0.5,
                    pill.center().y - bg_galley.size().y * 0.5,
                ),
                bg_galley,
                pal.accent,
            );
            right -= bw + 6.0;
        }
    }

    let text: egui::WidgetText = egui::RichText::new(label).size(12.0).color(fg).into();
    let galley = text.into_galley(
        ui,
        Some(egui::TextWrapMode::Truncate),
        (right - start).max(1.0),
        egui::TextStyle::Button,
    );
    let clipped = galley.elided;
    ui.painter().galley(
        Pos2::new(start, rect.center().y - galley.size().y * 0.5),
        galley,
        fg,
    );

    if let Some(direction) = arrow {
        let c = Pos2::new(rect.right() - 12.0, rect.center().y);
        if direction == egui::Direction::RightToLeft {
            ui.painter().add(egui::Shape::line(
                vec![
                    c + Vec2::new(1.5, -3.0),
                    c + Vec2::new(-1.5, 0.0),
                    c + Vec2::new(1.5, 3.0),
                ],
                Stroke::new(1.1_f32, pal.text_weak),
            ));
        } else {
            ui_kit::caret_right(ui, c, pal.text_weak);
        }
    }
    ui_kit::a11y_name(&resp, label, enabled, checked.then_some(true));
    if clipped {
        resp.on_hover_text(label)
    } else {
        resp
    }
}

/// Thin horizontal separator line matching WPS/Fluent menu density.
pub(super) fn menu_separator(ui: &mut egui::Ui) {
    let pal = theme::palette();
    let (r, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 5.0), Sense::hover());
    ui.painter().rect_filled(
        Rect::from_center_size(r.center(), Vec2::new((r.width() - 10.0).max(1.0), 1.0)),
        0.0,
        pal.card_border,
    );
}

/// Format a compact human-readable description of a `PivotPredicate`.
pub(super) fn format_predicate_short(pred: &PivotPredicate, en: bool) -> String {
    let op = operator_label(pred.rule.op, pred.inverted, en);
    if pred.rule.op == CmpOp::Between {
        let v2 = pred.rule.val2.as_deref().unwrap_or("");
        if en {
            format!("{op} {} and {}", pred.rule.val, v2)
        } else {
            format!("{op} {} 至 {}", pred.rule.val, v2)
        }
    } else {
        format!("{op} {}", pred.rule.val)
    }
}

/// Format a compact human-readable description of a `DateFilter`.
pub(super) fn format_date_filter_short(df: DateFilter, sys: DateSystem, en: bool) -> String {
    let op = choice_label(df.kind, en);
    match df.kind.operands() {
        0 => op.to_owned(),
        1 => format!(
            "{op} {}",
            df.first.map(|n| format_input(sys, n)).unwrap_or_default()
        ),
        _ => {
            let a = df.first.map(|n| format_input(sys, n)).unwrap_or_default();
            let b = df.last.map(|n| format_input(sys, n)).unwrap_or_default();
            if en {
                format!("{op} {a} and {b}")
            } else {
                format!("{op} {a} 至 {b}")
            }
        }
    }
}

/// Format a compact human-readable description of a `TopNFilter`.
pub(super) fn format_top_n_short(top: TopNFilter, value_names: &[String], en: bool) -> String {
    let dir = match (top.kind, en) {
        (TopNKind::Top, false) => "前",
        (TopNKind::Bottom, false) => "后",
        (TopNKind::Top, true) => "Top",
        (TopNKind::Bottom, true) => "Bottom",
    };
    let unit = match (top.mode, en) {
        (TopNMode::Items, false) => "项",
        (TopNMode::Percent, false) => "%",
        (TopNMode::Sum, false) => "(求和)",
        (TopNMode::Items, true) => "Items",
        (TopNMode::Percent, true) => "%",
        (TopNMode::Sum, true) => "(Sum)",
    };
    let val = value_names
        .get(top.value_idx)
        .map(String::as_str)
        .unwrap_or("");
    let num = if (top.threshold - top.threshold.round()).abs() < 1e-9 {
        format!("{}", top.threshold.round() as i64)
    } else {
        format!("{}", top.threshold)
    };
    if val.is_empty() {
        format!("{dir} {num} {unit}")
    } else {
        format!("{dir} {num} {unit} · {val}")
    }
}

/// Draw one interactive removable pill (click body to edit, click `×` to clear).
/// Returns `(body_clicked, clear_clicked)`.
fn active_pill(ui: &mut egui::Ui, text: &str, removable: bool) -> (bool, bool) {
    let pal = theme::palette();
    let max_w = (ui.available_width() - 4.0).max(80.0);
    let close_w = if removable { 16.0 } else { 0.0 };
    let galley = ui.painter().layout(
        text.to_owned(),
        FontId::proportional(11.0),
        pal.accent,
        (max_w - 14.0 - close_w).max(40.0),
    );
    let w = (galley.size().x + 14.0 + close_w).min(max_w);
    let h = 21.0;
    let (rect, _) = ui.allocate_exact_size(Vec2::new(w, h), Sense::hover());
    let body_rect = Rect::from_min_max(rect.min, Pos2::new(rect.right() - close_w, rect.bottom()));
    let body_resp = ui.interact(
        body_rect,
        ui.id().with(("pill_body", text)),
        Sense::click(),
    );
    let close_resp = removable.then(|| {
        let cr = Rect::from_min_max(
            Pos2::new(rect.right() - close_w, rect.top()),
            rect.max,
        );
        ui.interact(cr, ui.id().with(("pill_x", text)), Sense::click())
    });

    let hovered = body_resp.hovered() || close_resp.as_ref().is_some_and(|r| r.hovered());
    let fill = if hovered { pal.hover } else { pal.accent_tint };
    ui.painter().rect(
        rect,
        10.5,
        fill,
        Stroke::new(1.0_f32, pal.accent.gamma_multiply(0.45)),
        egui::StrokeKind::Inside,
    );
    ui.painter().galley(
        Pos2::new(rect.left() + 7.0, rect.center().y - galley.size().y * 0.5),
        galley,
        pal.accent,
    );
    if body_resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let mut cleared = false;
    if let Some(cr) = close_resp {
        if cr.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        let xcol = if cr.hovered() { pal.err_fg } else { pal.accent };
        ui.painter().text(
            Pos2::new(rect.right() - 8.5, rect.center().y - 0.5),
            Align2::CENTER_CENTER,
            "×",
            FontId::proportional(12.0),
            xcol,
        );
        cleared = cr.on_hover_text(pick("清除此条件", "Clear this rule")).clicked();
    }
    let body_clicked = body_resp
        .on_hover_text(pick("点击编辑条件", "Click to edit"))
        .clicked();
    (body_clicked, cleared)
}

/// Draw compact summary pills for active rule filters and non-default sort modes.
#[allow(clippy::too_many_arguments)]
pub(super) fn draw_active_rule_pills(
    ui: &mut egui::Ui,
    sort: FieldSortMode,
    label_filter: Option<&PivotPredicate>,
    date_filter: Option<DateFilter>,
    date_system: Option<DateSystem>,
    value_filter: Option<&(usize, PivotPredicate)>,
    top_n: Option<TopNFilter>,
    value_names: &[String],
) -> PillAction {
    let en = is_en();
    let has_sort_pill = matches!(
        sort,
        FieldSortMode::ValueAsc(_) | FieldSortMode::ValueDesc(_) | FieldSortMode::Manual
    );
    if !has_sort_pill
        && label_filter.is_none()
        && date_filter.is_none()
        && value_filter.is_none()
        && top_n.is_none()
    {
        return PillAction::None;
    }

    let mut action = PillAction::None;
    ui.horizontal_wrapped(|ui| {
        ui.add_space(6.0);
        ui.spacing_mut().item_spacing = Vec2::new(4.0, 4.0);
        if has_sort_pill {
            let txt = match sort {
                FieldSortMode::ValueDesc(vi) => {
                    let vn = value_names.get(vi).map(String::as_str).unwrap_or("");
                    if en {
                        format!("Sort: {vn} ↓")
                    } else {
                        format!("排序: {vn} ↓")
                    }
                }
                FieldSortMode::ValueAsc(vi) => {
                    let vn = value_names.get(vi).map(String::as_str).unwrap_or("");
                    if en {
                        format!("Sort: {vn} ↑")
                    } else {
                        format!("排序: {vn} ↑")
                    }
                }
                FieldSortMode::Manual => pick("排序: 手动", "Sort: Manual").to_owned(),
                _ => String::new(),
            };
            if !txt.is_empty() && active_pill(ui, &txt, false).0 {
                action = PillAction::OpenMoreSort;
            }
        }
        if let Some(lf) = label_filter {
            let prefix = pick("标签", "Label");
            let txt = format!("{prefix}: {}", format_predicate_short(lf, en));
            let (edit, clear) = active_pill(ui, &txt, true);
            if clear {
                action = PillAction::ClearLabel;
            } else if edit {
                action = PillAction::EditLabel;
            }
        }
        if let (Some(df), Some(sys)) = (date_filter, date_system) {
            let prefix = pick("日期", "Date");
            let txt = format!("{prefix}: {}", format_date_filter_short(df, sys, en));
            let (edit, clear) = active_pill(ui, &txt, true);
            if clear {
                action = PillAction::ClearDate;
            } else if edit {
                action = PillAction::EditDate;
            }
        }
        if let Some((vi, vf)) = value_filter {
            let vn = value_names.get(*vi).map(String::as_str).unwrap_or("");
            let txt = if vn.is_empty() {
                format!("{}: {}", pick("值", "Value"), format_predicate_short(vf, en))
            } else {
                format!("{vn} {}", format_predicate_short(vf, en))
            };
            let (edit, clear) = active_pill(ui, &txt, true);
            if clear {
                action = PillAction::ClearValue;
            } else if edit {
                action = PillAction::EditValue;
            }
        }
        if let Some(tn) = top_n {
            let txt = format_top_n_short(tn, value_names, en);
            let (edit, clear) = active_pill(ui, &txt, true);
            if clear {
                action = PillAction::ClearTopN;
            } else if edit {
                action = PillAction::EditTopN;
            }
        }
    });
    ui.add_space(2.0);
    action
}

/// Draw the currently active modal condition dialog (Label / Value / TopN / Date).
#[allow(clippy::too_many_arguments)]
pub(super) fn draw_rule_dialog(
    ctx: &egui::Context,
    dlg: &mut PivotRuleDialog,
    field_name: &str,
    items: &[DistinctFieldItem],
    value_names: &[String],
    date_system: Option<DateSystem>,
    has_existing_rule: bool,
) -> RuleDialogOutcome {
    let en = is_en();
    let pal = theme::palette();
    let mut open = true;
    let mut outcome = RuleDialogOutcome::KeepOpen;

    match dlg {
        PivotRuleDialog::Label {
            op,
            inverted,
            val1,
            val2,
            focus_first,
        } => {
            let title = if en {
                format!("Label Filter ({field_name})")
            } else {
                format!("标签筛选（{field_name}）")
            };
            let mut enter_ok = false;
            ui_kit::window(ctx, title, if en { 460.0_f32 } else { 420.0_f32 })
                .collapsible(false)
                .resizable(false)
                .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
                .open(&mut open)
                .show(ctx, |ui| {
                    ui.label(
                        egui::RichText::new(if en {
                            format!("Show items for which the label \"{field_name}\":")
                        } else {
                            format!("显示「{field_name}」标签满足以下条件的项目：")
                        })
                        .size(12.0),
                    );
                    ui.add_space(6.0);
                    let cur_op_lbl = operator_label(*op, *inverted, en);
                    let avail = ui.available_width();
                    let op_w = if en { 172.0_f32 } else { 126.0_f32 };
                    ui.horizontal(|ui| {
                        ui_kit::combo_box_custom(
                            ui,
                            "pivot_lbl_dlg_op",
                            cur_op_lbl,
                            op_w,
                            |ui, close| {
                                for &(cand_op, cand_inv, _, _) in OPERATORS {
                                    let lbl = operator_label(cand_op, cand_inv, en);
                                    if ui_kit::combo_option_row(
                                        ui,
                                        lbl,
                                        *op == cand_op && *inverted == cand_inv,
                                        op_w - 12.0,
                                    )
                                    .clicked()
                                    {
                                        *op = cand_op;
                                        *inverted = cand_inv;
                                        *close = true;
                                    }
                                }
                            },
                        );
                        let rem = (avail - op_w - 8.0).max(120.0);
                        if *op == CmpOp::Between {
                            let sep_w = if en { 28.0 } else { 20.0 };
                            let half = ((rem - sep_w - 12.0) * 0.5).max(70.0);
                            let r1 = ui.add(
                                egui::TextEdit::singleline(val1)
                                    .desired_width(half)
                                    .hint_text(pick("起始值", "From")),
                            );
                            if *focus_first {
                                r1.request_focus();
                                *focus_first = false;
                            }
                            ui.label(pick("至", "and"));
                            let r2 = ui.add(
                                egui::TextEdit::singleline(val2)
                                    .desired_width(half)
                                    .hint_text(pick("结束值", "To")),
                            );
                            if (r1.has_focus() || r2.has_focus())
                                && ui.ctx().input(|i| i.key_pressed(egui::Key::Enter))
                            {
                                enter_ok = true;
                            }
                        } else {
                            let r1 = ui.add(
                                egui::TextEdit::singleline(val1)
                                    .desired_width(rem)
                                    .hint_text(pick("输入标签内容…", "Enter label text…")),
                            );
                            if *focus_first {
                                r1.request_focus();
                                *focus_first = false;
                            }
                            if r1.has_focus()
                                && ui.ctx().input(|i| i.key_pressed(egui::Key::Enter))
                            {
                                enter_ok = true;
                            }
                        }
                    });
                    ui.add_space(6.0);

                    let mut pred = PivotPredicate::new(*op, val1.clone());
                    pred.inverted = *inverted;
                    if *op == CmpOp::Between {
                        pred.rule.val2 = Some(val2.clone());
                    }
                    let is_valid = pred.valid(false);
                    if is_valid {
                        let matched: Vec<&str> = items
                            .iter()
                            .filter(|it| pred.matches_caption(&it.label))
                            .map(|it| it.label.as_str())
                            .collect();
                        let preview_col = if matched.is_empty() {
                            pal.warn_fg
                        } else {
                            pal.accent
                        };
                        let samples: String = matched
                            .iter()
                            .take(3)
                            .copied()
                            .collect::<Vec<_>>()
                            .join(if en { ", " } else { "、" });
                        let preview = if matched.is_empty() {
                            pick(
                                "预览：当前条件匹配 0 项（应用后将无显示项）",
                                "Preview: matches 0 items",
                            )
                            .to_owned()
                        } else if en {
                            format!(
                                "Preview: matches {}/{} item(s) ({}{})",
                                matched.len(),
                                items.len(),
                                samples,
                                if matched.len() > 3 { ", …" } else { "" }
                            )
                        } else {
                            format!(
                                "预览：匹配 {}/{} 项（{}{}）",
                                matched.len(),
                                items.len(),
                                samples,
                                if matched.len() > 3 { "…" } else { "" }
                            )
                        };
                        ui.label(egui::RichText::new(preview).size(11.0).color(preview_col));
                    } else if !val1.is_empty() || !val2.is_empty() {
                        ui.label(
                            egui::RichText::new(pick(
                                "请填写完整条件，区间须按从小到大顺序输入",
                                "Enter complete criteria; range start must not exceed end",
                            ))
                            .size(11.0)
                            .color(pal.err_fg),
                        );
                    }
                    ui.label(
                        egui::RichText::new(pick(
                            "提示：支持通配符 ?（单个字符）和 *（任意字符序列）。",
                            "Tip: Use ? for a single character and * for any sequence of characters.",
                        ))
                        .size(11.0)
                        .color(pal.text_weak),
                    );
                    ui.add_space(4.0);
                    let mut clear_clicked = false;
                    let mut ok_clicked = false;
                    let mut cancel_clicked = false;
                    ui_kit::footer(ui, |ui| {
                        if ui_kit::secondary_button(ui, pick("取消", "Cancel")).clicked() {
                            cancel_clicked = true;
                        }
                        if ui
                            .add_enabled_ui(is_valid, |ui| {
                                ui_kit::primary_button(ui, pick("确定", "OK"))
                            })
                            .inner
                            .clicked()
                        {
                            ok_clicked = true;
                        }
                        if has_existing_rule {
                            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                                if ui
                                    .small_button(pick("清除此筛选", "Clear Filter"))
                                    .clicked()
                                {
                                    clear_clicked = true;
                                }
                            });
                        }
                    });
                    if clear_clicked {
                        outcome = RuleDialogOutcome::ClearRule;
                    } else if cancel_clicked {
                        outcome = RuleDialogOutcome::Cancelled;
                    } else if (ok_clicked || enter_ok) && is_valid {
                        outcome = RuleDialogOutcome::ApplyLabel(pred);
                    }
                });
        }

        PivotRuleDialog::Value {
            value_idx,
            op,
            inverted,
            val1,
            val2,
            focus_first,
        } => {
            if !value_names.is_empty() {
                *value_idx = (*value_idx).min(value_names.len() - 1);
            }
            let title = if en {
                format!("Value Filter ({field_name})")
            } else {
                format!("值筛选（{field_name}）")
            };
            let mut enter_ok = false;
            ui_kit::window(ctx, title, if en { 480.0_f32 } else { 440.0_f32 })
                .collapsible(false)
                .resizable(false)
                .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
                .open(&mut open)
                .show(ctx, |ui| {
                    ui.label(
                        egui::RichText::new(if en {
                            format!("Show items for which \"{field_name}\" satisfies:")
                        } else {
                            format!("显示「{field_name}」汇总值满足以下条件的项目：")
                        })
                        .size(12.0),
                    );
                    ui.add_space(6.0);
                    let cur_val = value_names
                        .get(*value_idx)
                        .map(String::as_str)
                        .unwrap_or("");
                    let cur_op_lbl = operator_label(*op, *inverted, en);
                    let avail = ui.available_width();
                    egui::Grid::new("pivot_val_dlg_grid")
                        .num_columns(2)
                        .spacing([8.0, 6.0])
                        .show(ui, |ui| {
                            ui.label(pick("值字段：", "Measure:"));
                            let vw = (avail - 78.0).clamp(160.0, 340.0);
                            ui_kit::combo_box_custom(
                                ui,
                                "pivot_val_dlg_measure",
                                cur_val,
                                vw,
                                |ui, close| {
                                    for (vi, vn) in value_names.iter().enumerate() {
                                        if ui_kit::combo_option_row(
                                            ui,
                                            vn,
                                            *value_idx == vi,
                                            vw - 12.0,
                                        )
                                        .clicked()
                                        {
                                            *value_idx = vi;
                                            *close = true;
                                        }
                                    }
                                },
                            );
                            ui.end_row();

                            ui.label(pick("条件：", "Condition:"));
                            ui.horizontal(|ui| {
                                let op_w = if en { 166.0_f32 } else { 122.0_f32 };
                                ui_kit::combo_box_custom(
                                    ui,
                                    "pivot_val_dlg_op",
                                    cur_op_lbl,
                                    op_w,
                                    |ui, close| {
                                        for &(cand_op, cand_inv, _, _) in
                                            OPERATORS.iter().filter(|e| !e.0.is_text())
                                        {
                                            let lbl = operator_label(cand_op, cand_inv, en);
                                            if ui_kit::combo_option_row(
                                                ui,
                                                lbl,
                                                *op == cand_op && *inverted == cand_inv,
                                                op_w - 12.0,
                                            )
                                            .clicked()
                                            {
                                                *op = cand_op;
                                                *inverted = cand_inv;
                                                *close = true;
                                            }
                                        }
                                    },
                                );
                                let rem = (avail - 78.0 - op_w - 8.0).max(110.0);
                                if *op == CmpOp::Between {
                                    let sep_w = if en { 28.0 } else { 20.0 };
                                    let half = ((rem - sep_w - 12.0) * 0.5).max(58.0);
                                    let r1 = ui.add(
                                        egui::TextEdit::singleline(val1)
                                            .desired_width(half)
                                            .hint_text(pick("下限", "Min")),
                                    );
                                    if *focus_first {
                                        r1.request_focus();
                                        *focus_first = false;
                                    }
                                    ui.label(pick("至", "and"));
                                    let r2 = ui.add(
                                        egui::TextEdit::singleline(val2)
                                            .desired_width(half)
                                            .hint_text(pick("上限", "Max")),
                                    );
                                    if (r1.has_focus() || r2.has_focus())
                                        && ui.ctx().input(|i| i.key_pressed(egui::Key::Enter))
                                    {
                                        enter_ok = true;
                                    }
                                } else {
                                    let r1 = ui.add(
                                        egui::TextEdit::singleline(val1)
                                            .desired_width(rem)
                                            .hint_text(pick("输入数值…", "Enter number…")),
                                    );
                                    if *focus_first {
                                        r1.request_focus();
                                        *focus_first = false;
                                    }
                                    if r1.has_focus()
                                        && ui.ctx().input(|i| i.key_pressed(egui::Key::Enter))
                                    {
                                        enter_ok = true;
                                    }
                                }
                            });
                            ui.end_row();
                        });

                    let mut pred = PivotPredicate::new(*op, val1.clone());
                    pred.inverted = *inverted;
                    if *op == CmpOp::Between {
                        pred.rule.val2 = Some(val2.clone());
                    }
                    let is_valid = !value_names.is_empty() && pred.valid(true);
                    ui.add_space(4.0);
                    if !is_valid && (!val1.is_empty() || !val2.is_empty()) {
                        ui.label(
                            egui::RichText::new(pick(
                                "请输入有效数字；区间条件须满足 下限 ≤ 上限",
                                "Enter valid numbers; minimum must not exceed maximum",
                            ))
                            .size(11.0)
                            .color(pal.err_fg),
                        );
                    }
                    let mut clear_clicked = false;
                    let mut ok_clicked = false;
                    let mut cancel_clicked = false;
                    ui_kit::footer(ui, |ui| {
                        if ui_kit::secondary_button(ui, pick("取消", "Cancel")).clicked() {
                            cancel_clicked = true;
                        }
                        if ui
                            .add_enabled_ui(is_valid, |ui| {
                                ui_kit::primary_button(ui, pick("确定", "OK"))
                            })
                            .inner
                            .clicked()
                        {
                            ok_clicked = true;
                        }
                        if has_existing_rule {
                            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                                if ui
                                    .small_button(pick("清除此筛选", "Clear Filter"))
                                    .clicked()
                                {
                                    clear_clicked = true;
                                }
                            });
                        }
                    });
                    if clear_clicked {
                        outcome = RuleDialogOutcome::ClearRule;
                    } else if cancel_clicked {
                        outcome = RuleDialogOutcome::Cancelled;
                    } else if (ok_clicked || enter_ok) && is_valid {
                        outcome = RuleDialogOutcome::ApplyValue(*value_idx, pred);
                    }
                });
        }

        PivotRuleDialog::TopN {
            kind,
            mode,
            threshold,
            value_idx,
            focus_first,
        } => {
            if !value_names.is_empty() {
                *value_idx = (*value_idx).min(value_names.len() - 1);
            }
            let title = if en {
                format!("Top 10 Filter ({field_name})")
            } else {
                format!("前 10 个筛选（{field_name}）")
            };
            let mut enter_ok = false;
            ui_kit::window(ctx, title, if en { 460.0_f32 } else { 420.0_f32 })
                .collapsible(false)
                .resizable(false)
                .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
                .open(&mut open)
                .show(ctx, |ui| {
                    ui.label(
                        egui::RichText::new(pick("显示：", "Show:")).size(12.0),
                    );
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui_kit::combo_box(
                            ui,
                            "pivot_topn_kind",
                            kind,
                            &[
                                (TopNKind::Top, pick("最大", "Top")),
                                (TopNKind::Bottom, pick("最小", "Bottom")),
                            ],
                            if en { 86.0_f32 } else { 74.0_f32 },
                        );
                        let r_num = ui.add(
                            egui::TextEdit::singleline(threshold)
                                .desired_width(68.0)
                                .hint_text("10"),
                        );
                        if *focus_first {
                            r_num.request_focus();
                            *focus_first = false;
                        }
                        if r_num.has_focus() && ui.ctx().input(|i| i.key_pressed(egui::Key::Enter)) {
                            enter_ok = true;
                        }
                        ui_kit::combo_box(
                            ui,
                            "pivot_topn_mode",
                            mode,
                            &[
                                (TopNMode::Items, pick("项数", "Items")),
                                (TopNMode::Percent, pick("百分比", "Percent")),
                                (TopNMode::Sum, pick("求和", "Sum")),
                            ],
                            if en { 96.0_f32 } else { 78.0_f32 },
                        );
                        ui.label(pick("依据", "by"));
                    });
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.label(pick("汇总值：", "Measure:"));
                        let cur_val = value_names
                            .get(*value_idx)
                            .map(String::as_str)
                            .unwrap_or("");
                        let vw = ui.available_width().clamp(160.0, 320.0);
                        ui_kit::combo_box_custom(
                            ui,
                            "pivot_topn_measure",
                            cur_val,
                            vw,
                            |ui, close| {
                                for (vi, vn) in value_names.iter().enumerate() {
                                    if ui_kit::combo_option_row(
                                        ui,
                                        vn,
                                        *value_idx == vi,
                                        vw - 12.0,
                                    )
                                    .clicked()
                                    {
                                        *value_idx = vi;
                                        *close = true;
                                    }
                                }
                            },
                        );
                    });
                    ui.add_space(6.0);
                    // 常用财务分析快捷预设（超越 WPS）
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            egui::RichText::new(pick("快捷预设：", "Presets:"))
                                .size(11.0)
                                .color(pal.text_weak),
                        );
                        for (lbl, k, m, v) in [
                            (pick("前 5 项", "Top 5"), TopNKind::Top, TopNMode::Items, "5"),
                            (pick("前 10 项", "Top 10"), TopNKind::Top, TopNMode::Items, "10"),
                            (
                                pick("前 80% 帕累托", "Top 80% Pareto"),
                                TopNKind::Top,
                                TopNMode::Percent,
                                "80",
                            ),
                            (pick("后 5 项", "Bottom 5"), TopNKind::Bottom, TopNMode::Items, "5"),
                        ] {
                            if ui.small_button(lbl).clicked() {
                                *kind = k;
                                *mode = m;
                                *threshold = v.to_owned();
                            }
                        }
                    });

                    let parsed = mode.parse_threshold(threshold).filter(|&v| {
                        *mode != TopNMode::Items || (v >= 1.0 && (v - v.round()).abs() < 1e-9)
                    });
                    let is_valid = !value_names.is_empty() && parsed.is_some();
                    if !is_valid && !threshold.trim().is_empty() {
                        ui.add_space(4.0);
                        ui.label(
                            egui::RichText::new(match *mode {
                                TopNMode::Items => pick("请输入大于等于 1 的正整数", "Enter a positive integer (≥ 1)"),
                                TopNMode::Percent => pick("请输入 0 至 100 之间的百分比数值", "Enter a percentage between 0 and 100"),
                                TopNMode::Sum => pick("请输入非负的目标汇总值", "Enter a non-negative sum threshold"),
                            })
                            .size(11.0)
                            .color(pal.err_fg),
                        );
                    }
                    let mut clear_clicked = false;
                    let mut ok_clicked = false;
                    let mut cancel_clicked = false;
                    ui_kit::footer(ui, |ui| {
                        if ui_kit::secondary_button(ui, pick("取消", "Cancel")).clicked() {
                            cancel_clicked = true;
                        }
                        if ui
                            .add_enabled_ui(is_valid, |ui| {
                                ui_kit::primary_button(ui, pick("确定", "OK"))
                            })
                            .inner
                            .clicked()
                        {
                            ok_clicked = true;
                        }
                        if has_existing_rule {
                            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                                if ui
                                    .small_button(pick("清除此筛选", "Clear Filter"))
                                    .clicked()
                                {
                                    clear_clicked = true;
                                }
                            });
                        }
                    });
                    if clear_clicked {
                        outcome = RuleDialogOutcome::ClearRule;
                    } else if cancel_clicked {
                        outcome = RuleDialogOutcome::Cancelled;
                    } else if let Some(val) = parsed
                        && (ok_clicked || enter_ok)
                        && is_valid
                    {
                        outcome = RuleDialogOutcome::ApplyTopN(TopNFilter {
                            kind: *kind,
                            mode: *mode,
                            threshold: val,
                            value_idx: *value_idx,
                        });
                    }
                });
        }

        PivotRuleDialog::Date {
            kind,
            first,
            last,
            focus_first,
        } => {
            let sys = date_system.unwrap_or(DateSystem::D1900);
            let title = if en {
                format!("Date Filter ({field_name})")
            } else {
                format!("日期筛选（{field_name}）")
            };
            let mut enter_ok = false;
            const FIXED_DATE_KINDS: &[DateFilterKind] = &[
                DateFilterKind::Equal,
                DateFilterKind::NotEqual,
                DateFilterKind::Before,
                DateFilterKind::OnOrBefore,
                DateFilterKind::After,
                DateFilterKind::OnOrAfter,
                DateFilterKind::Between,
                DateFilterKind::NotBetween,
            ];
            ui_kit::window(ctx, title, if en { 460.0_f32 } else { 420.0_f32 })
                .collapsible(false)
                .resizable(false)
                .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
                .open(&mut open)
                .show(ctx, |ui| {
                    ui.label(
                        egui::RichText::new(if en {
                            format!("Show items for which date \"{field_name}\":")
                        } else {
                            format!("显示「{field_name}」日期满足以下条件的项目：")
                        })
                        .size(12.0),
                    );
                    ui.add_space(6.0);
                    let cur_lbl = choice_label(*kind, en);
                    let avail = ui.available_width();
                    let op_w = if en { 142.0_f32 } else { 112.0_f32 };
                    ui.horizontal(|ui| {
                        ui_kit::combo_box_custom(
                            ui,
                            "pivot_date_dlg_op",
                            cur_lbl,
                            op_w,
                            |ui, close| {
                                for &cand in FIXED_DATE_KINDS {
                                    let lbl = choice_label(cand, en);
                                    if ui_kit::combo_option_row(
                                        ui,
                                        lbl,
                                        *kind == cand,
                                        op_w - 12.0,
                                    )
                                    .clicked()
                                    {
                                        *kind = cand;
                                        *close = true;
                                    }
                                }
                            },
                        );
                        let rem = (avail - op_w - 8.0).max(120.0);
                        if kind.operands() == 2 {
                            let sep_w = if en { 28.0 } else { 20.0 };
                            let half = ((rem - sep_w - 12.0) * 0.5).max(70.0);
                            let r1 = ui.add(
                                egui::TextEdit::singleline(first)
                                    .desired_width(half)
                                    .hint_text(pick("年-月-日", "YYYY-MM-DD")),
                            );
                            if *focus_first {
                                r1.request_focus();
                                *focus_first = false;
                            }
                            ui.label(pick("至", "and"));
                            let r2 = ui.add(
                                egui::TextEdit::singleline(last)
                                    .desired_width(half)
                                    .hint_text(pick("年-月-日", "YYYY-MM-DD")),
                            );
                            if (r1.has_focus() || r2.has_focus())
                                && ui.ctx().input(|i| i.key_pressed(egui::Key::Enter))
                            {
                                enter_ok = true;
                            }
                        } else {
                            let r1 = ui.add(
                                egui::TextEdit::singleline(first)
                                    .desired_width(rem)
                                    .hint_text(pick("年-月-日", "YYYY-MM-DD")),
                            );
                            if *focus_first {
                                r1.request_focus();
                                *focus_first = false;
                            }
                            if r1.has_focus()
                                && ui.ctx().input(|i| i.key_pressed(egui::Key::Enter))
                            {
                                enter_ok = true;
                            }
                        }
                    });
                    ui.add_space(6.0);
                    // 快捷日期填充按钮
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            egui::RichText::new(pick("快捷填充：", "Quick Fill:"))
                                .size(11.0)
                                .color(pal.text_weak),
                        );
                        let now = today(sys);
                        if ui.small_button(pick("今天", "Today")).clicked() {
                            *first = format_input(sys, now);
                            if kind.operands() == 2 {
                                *last = first.clone();
                            }
                        }
                        if let Some((y, m, _)) = sheetcore::formula::serial_to_date_in(sys, now) {
                            if ui.small_button(pick("本月初", "Start of Month")).clicked()
                                && let Some(s) =
                                    sheetcore::formula::date_to_serial_in(sys, y, m, 1)
                            {
                                *first = format_input(sys, s);
                                if kind.operands() == 2 {
                                    *last = format_input(sys, now);
                                }
                            }
                            if ui.small_button(pick("本年初", "Start of Year")).clicked()
                                && let Some(s) =
                                    sheetcore::formula::date_to_serial_in(sys, y, 1, 1)
                            {
                                *first = format_input(sys, s);
                                if kind.operands() == 2 {
                                    *last = format_input(sys, now);
                                }
                            }
                        }
                    });

                    let parsed_first = parse_input(sys, first);
                    let parsed_last = if kind.operands() == 2 {
                        parse_input(sys, last)
                    } else {
                        None
                    };
                    let built = match kind.operands() {
                        1 => parsed_first.map(|a| DateFilter {
                            kind: *kind,
                            first: Some(a),
                            last: None,
                        }),
                        2 => match (parsed_first, parsed_last) {
                            (Some(a), Some(b)) if a <= b => Some(DateFilter {
                                kind: *kind,
                                first: Some(a),
                                last: Some(b),
                            }),
                            _ => None,
                        },
                        _ => Some(DateFilter {
                            kind: *kind,
                            first: None,
                            last: None,
                        }),
                    };
                    let is_valid = built.is_some();
                    if let Some(df) = built {
                        let matched_n = items
                            .iter()
                            .filter(|it| {
                                sheetcore::pivot::member_date(&it.key)
                                    .is_some_and(|n| date_filter_matches_serial(df, n))
                            })
                            .count();
                        let col = if matched_n == 0 {
                            pal.warn_fg
                        } else {
                            pal.accent
                        };
                        ui.label(
                            egui::RichText::new(if en {
                                format!("Preview: matches {matched_n}/{} item(s)", items.len())
                            } else {
                                format!("预览：匹配 {matched_n}/{} 项", items.len())
                            })
                            .size(11.0)
                            .color(col),
                        );
                    } else if !first.trim().is_empty() || !last.trim().is_empty() {
                        ui.label(
                            egui::RichText::new(pick(
                                "请按 年-月-日（如 2026-12-02）输入有效日期，起始日期不得晚于结束日期",
                                "Enter valid dates as YYYY-MM-DD (start must not exceed end)",
                            ))
                            .size(11.0)
                            .color(pal.err_fg),
                        );
                    }
                    let mut clear_clicked = false;
                    let mut ok_clicked = false;
                    let mut cancel_clicked = false;
                    ui_kit::footer(ui, |ui| {
                        if ui_kit::secondary_button(ui, pick("取消", "Cancel")).clicked() {
                            cancel_clicked = true;
                        }
                        if ui
                            .add_enabled_ui(is_valid, |ui| {
                                ui_kit::primary_button(ui, pick("确定", "OK"))
                            })
                            .inner
                            .clicked()
                        {
                            ok_clicked = true;
                        }
                        if has_existing_rule {
                            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                                if ui
                                    .small_button(pick("清除此筛选", "Clear Filter"))
                                    .clicked()
                                {
                                    clear_clicked = true;
                                }
                            });
                        }
                    });
                    if clear_clicked {
                        outcome = RuleDialogOutcome::ClearRule;
                    } else if cancel_clicked {
                        outcome = RuleDialogOutcome::Cancelled;
                    } else if let Some(df) = built
                        && (ok_clicked || enter_ok)
                    {
                        outcome = RuleDialogOutcome::ApplyDate(df);
                    }
                });
        }
    }

    if !open && matches!(outcome, RuleDialogOutcome::KeepOpen) {
        outcome = RuleDialogOutcome::Cancelled;
    }
    outcome
}

fn date_filter_matches_serial(df: DateFilter, n: f64) -> bool {
    let a = df.first.unwrap_or(0.0);
    let b = df.last.unwrap_or(a);
    match df.kind {
        DateFilterKind::Equal => n == a,
        DateFilterKind::NotEqual => n != a,
        DateFilterKind::Before => n < a,
        DateFilterKind::OnOrBefore => n <= a,
        DateFilterKind::After => n > a,
        DateFilterKind::OnOrAfter => n >= a,
        DateFilterKind::Between => (a..=b).contains(&n),
        DateFilterKind::NotBetween => !(a..=b).contains(&n),
        _ => true,
    }
}

/// Evaluate whether a `DistinctFieldItem` is a valid date serial for date hierarchy tree building.
pub(super) fn item_date_ymd(it: &DistinctFieldItem, sys: DateSystem) -> Option<(i32, u32, u32)> {
    sheetcore::formula::with_date_system(sys, || {
        let val = sheetcore::pivot::member_number(&it.key)
            .map(Value::Number)
            .unwrap_or_else(|| {
                Value::Text(sheetcore::pivot::member_caption(&it.key).as_ref().into())
            });
        sheetcore::pivot::parse_date_ymd(&val)
    })
}
