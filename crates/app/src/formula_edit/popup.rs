//! Elevated, theme-aware formula autocomplete & parameter-hint popup UI.

use super::{FormulaHelp, active_signature_part_index, function_desc};
use crate::{theme, tokens, ui_kit};
use eframe::egui::{self, Align2, Color32, CornerRadius, FontId, Pos2, Rect, Sense, Stroke, Vec2};

const ROW_H: f32 = 28.0;
const MAX_VISIBLE_ROWS: usize = 7;
const FOOTER_H: f32 = 24.0;
const POPUP_GAP: f32 = 4.0;
const SCREEN_PAD: f32 = 6.0;

/// Result of rendering the formula autocomplete & parameter-hint popup.
#[derive(Clone, Debug)]
pub(crate) struct FormulaHelpAction {
    /// Index of a suggestion clicked by the user (single-click immediately fills).
    pub picked: Option<usize>,
    /// Index of a suggestion currently hovered by the pointer.
    pub hovered: Option<usize>,
    /// Parameter index clicked in the signature tooltip (0-based, for selecting that arg span).
    pub clicked_arg: Option<usize>,
    /// Screen rect occupied by the popup card (`Rect::NOTHING` when not drawn).
    pub rect: Rect,
    /// True if the pointer interacted with (clicked, pressed, or scrolled) the popup this frame.
    pub interacted: bool,
}

impl Default for FormulaHelpAction {
    fn default() -> Self {
        Self {
            picked: None,
            hovered: None,
            clicked_arg: None,
            rect: Rect::NOTHING,
            interacted: false,
        }
    }
}

fn rect_cache_id() -> egui::Id {
    egui::Id::new("formula_help_last_rect")
}

fn pick_guard_cache_id() -> egui::Id {
    egui::Id::new("formula_help_pick_guard")
}

fn sel_cache_id() -> egui::Id {
    egui::Id::new("formula_help_last_sel")
}

fn height_cache_id() -> egui::Id {
    egui::Id::new("formula_help_last_height")
}

const DOUBLE_CLICK_GUARD_RADIUS_PX: f32 = 12.0;
const DOUBLE_CLICK_GUARD_SECS: f64 = 0.45;

fn record_formula_help_rect(ctx: &egui::Context, rect: Rect) {
    let pass = ctx.cumulative_pass_nr();
    ctx.data_mut(|d| d.insert_temp(rect_cache_id(), Some((pass, rect))));
}

fn record_formula_help_pick_guard(ctx: &egui::Context, pos: Pos2) {
    let now = ctx.input(|i| i.time);
    ctx.data_mut(|d| d.insert_temp(pick_guard_cache_id(), Some((pos, now))));
}

/// Clears the cached formula-help popup rect (call when popup hides or editing ends).
/// Intentionally preserves the short post-pick double-click guard so a 2nd click on the same
/// spot (~100–450ms after picking a lower row or 0-arg function) does not fall through to the grid.
pub(crate) fn clear_formula_help_rect(ctx: &egui::Context) {
    ctx.data_mut(|d| d.insert_temp(rect_cache_id(), None::<(u64, Rect)>));
}

/// Explicitly clears the short post-pick double-click grace guard (e.g. on commit or cancel).
#[allow(dead_code)]
pub(crate) fn clear_formula_help_pick_guard(ctx: &egui::Context) {
    ctx.data_mut(|d| d.insert_temp(pick_guard_cache_id(), None::<(Pos2, f64)>));
}

/// Returns true if `pos` falls inside the active formula-help popup rect OR inside the brief
/// post-pick double-click grace radius (<= 12px within 0.45s of picking a suggestion).
/// Accepts rects recorded in the current pass OR immediately preceding pass so grid gesture
/// handlers (which execute before `draw_cell_editor`) reliably block click/scroll fall-through.
pub(crate) fn pointer_over_formula_help(ctx: &egui::Context, pos: Pos2) -> bool {
    if let Some((pass, rect)) =
        ctx.data(|d| d.get_temp::<Option<(u64, Rect)>>(rect_cache_id()).flatten())
    {
        let cur = ctx.cumulative_pass_nr();
        if (pass == cur || pass + 1 == cur) && rect.contains(pos) {
            return true;
        }
    }
    if let Some((click_pos, picked_at)) =
        ctx.data(|d| d.get_temp::<Option<(Pos2, f64)>>(pick_guard_cache_id()).flatten())
    {
        let now = ctx.input(|i| i.time);
        let dt = now - picked_at;
        if (0.0..=DOUBLE_CLICK_GUARD_SECS).contains(&dt)
            && pos.distance(click_pos) <= DOUBLE_CLICK_GUARD_RADIUS_PX
        {
            return true;
        }
    }
    false
}

/// Computes a per-byte highlight mask of characters in `name` (ASCII) matched by `token`.
fn matched_char_mask(name: &str, token: &str) -> Vec<bool> {
    let mut mask = vec![false; name.len()];
    if token.is_empty() || name.is_empty() {
        return mask;
    }
    let up = token.to_ascii_uppercase();
    if name.starts_with(&up) {
        for slot in mask.iter_mut().take(up.len().min(name.len())) {
            *slot = true;
        }
        return mask;
    }
    if let Some(pos) = name.find(&up) {
        for slot in mask.iter_mut().skip(pos).take(up.len()) {
            *slot = true;
        }
        return mask;
    }
    let mut t_bytes = up.bytes().peekable();
    for (idx, b) in name.bytes().enumerate() {
        if let Some(&tb) = t_bytes.peek()
            && b == tb
        {
            mask[idx] = true;
            t_bytes.next();
        }
    }
    mask
}

/// Builds a `LayoutJob` for a function name with matched characters emphasized in `pal.accent`.
fn suggestion_name_job(
    ctx: &egui::Context,
    name: &str,
    token: &str,
    pal: theme::ThemePalette,
) -> egui::text::LayoutJob {
    let mask = matched_char_mask(name, token);
    let base_fmt = egui::TextFormat {
        font_id: ui_kit::medium_in(ctx, tokens::text::BODY),
        color: pal.text,
        ..Default::default()
    };
    let match_fmt = egui::TextFormat {
        font_id: ui_kit::ui_bold_in(ctx, tokens::text::BODY),
        color: pal.accent,
        ..Default::default()
    };
    let mut job = egui::text::LayoutJob::default();
    let mut run_start = 0usize;
    let mut run_hit = mask.first().copied().unwrap_or(false);
    for (i, &hit) in mask.iter().enumerate() {
        if hit != run_hit {
            job.append(
                &name[run_start..i],
                0.0,
                if run_hit { match_fmt.clone() } else { base_fmt.clone() },
            );
            run_start = i;
            run_hit = hit;
        }
    }
    if run_start < name.len() {
        job.append(
            &name[run_start..],
            0.0,
            if run_hit { match_fmt } else { base_fmt },
        );
    }
    job
}

fn draw_fx_badge(
    ctx: &egui::Context,
    painter: &egui::Painter,
    rect: Rect,
    selected: bool,
    pal: theme::ThemePalette,
) {
    let fill = if selected { pal.accent } else { pal.surface_subtle() };
    let stroke = if selected {
        Stroke::NONE
    } else {
        Stroke::new(tokens::stroke::HAIR, pal.card_border)
    };
    let fg = if selected { pal.on_accent() } else { pal.accent };
    painter.rect(
        rect,
        CornerRadius::same(tokens::radius::LG as u8),
        fill,
        stroke,
        egui::StrokeKind::Inside,
    );
    let font = ui_kit::ui_italic_in(ctx, 10.5).unwrap_or_else(|| FontId::proportional(10.5));
    painter.text(rect.center() + Vec2::new(0.0, -0.5), Align2::CENTER_CENTER, "fx", font, fg);
}

fn draw_signature_section(
    ui: &mut egui::Ui,
    sig: &str,
    active_arg: Option<usize>,
    standalone: bool,
    pal: theme::ThemePalette,
    action: &mut FormulaHelpAction,
) {
    let ctx = ui.ctx().clone();
    let pad_y = if standalone { 8 } else { 6 };
    egui::Frame::NONE
        .inner_margin(egui::Margin::symmetric(10, pad_y))
        .show(ui, |ui| {
            // Prevent egui's default interact_size.y from inflating signature/description rows.
            ui.spacing_mut().interact_size = Vec2::ZERO;
            ui.spacing_mut().item_spacing = Vec2::new(0.0, 2.0);
            let fn_name = sig.find('(').map(|open| sig[..open].trim()).unwrap_or("");
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().interact_size = Vec2::ZERO;
                ui.spacing_mut().item_spacing = Vec2::new(0.0, 2.0);
                // Compact `fx` badge aligned with the signature baseline
                let (badge_rect, _) = ui.allocate_exact_size(Vec2::new(18.0, 16.0), Sense::hover());
                draw_fx_badge(&ctx, ui.painter(), badge_rect, false, pal);
                ui.add_space(6.0);

                let name_font = ui_kit::medium_in(&ctx, tokens::text::BODY);
                let arg_font = FontId::proportional(11.5);
                let active_font = ui_kit::ui_bold_in(&ctx, tokens::text::BODY);

                if let (Some(open), Some(close)) = (sig.find('('), sig.rfind(')'))
                    && close > open
                {
                    let head = &sig[..=open];
                    ui.label(egui::RichText::new(head).font(name_font.clone()).color(pal.text));

                    let inner = &sig[open + 1..close];
                    if !inner.is_empty() {
                        let parts: Vec<&str> = inner.split(',').collect();
                        let target_idx = active_arg
                            .and_then(|arg_idx| active_signature_part_index(sig, arg_idx));
                        for (idx, part) in parts.iter().enumerate() {
                            if idx > 0 {
                                ui.label(
                                    egui::RichText::new(", ")
                                        .font(arg_font.clone())
                                        .color(pal.text_muted),
                                );
                            }
                            let is_active = target_idx == Some(idx);
                            let font = if is_active {
                                active_font.clone()
                            } else {
                                arg_font.clone()
                            };
                            let text_col = if is_active { pal.accent } else { pal.text_weak };
                            let galley = ui.painter().layout_no_wrap(
                                (*part).trim().to_string(),
                                font,
                                text_col,
                            );
                            // Keep commas tight against non-active args; give active arg a crisp pill.
                            let pad_x = if is_active { 6.0 } else { 1.0 };
                            let pill_size = galley.size() + Vec2::new(pad_x, 2.0);
                            let (pill_rect, resp) = ui.allocate_exact_size(pill_size, Sense::click());
                            if resp.hovered() {
                                ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                            }
                            if resp.is_pointer_button_down_on() {
                                action.interacted = true;
                            }
                            if resp.clicked() {
                                action.clicked_arg = Some(idx);
                                action.interacted = true;
                            }
                            if is_active {
                                let stroke = if pal.theme == theme::AppTheme::HighContrast {
                                    Stroke::new(tokens::stroke::HAIR, pal.accent)
                                } else {
                                    Stroke::NONE
                                };
                                ui.painter().rect(
                                    pill_rect,
                                    CornerRadius::same(tokens::radius::MD as u8),
                                    pal.accent_tint,
                                    stroke,
                                    egui::StrokeKind::Inside,
                                );
                            } else if resp.hovered() {
                                ui.painter().rect_filled(
                                    pill_rect.expand2(Vec2::new(2.0, 0.0)),
                                    CornerRadius::same(tokens::radius::MD as u8),
                                    pal.hover,
                                );
                            }
                            let draw_col = if is_active {
                                pal.accent
                            } else if resp.hovered() {
                                pal.text
                            } else {
                                pal.text_weak
                            };
                            let text_pos = Align2::CENTER_CENTER
                                .anchor_size(pill_rect.center(), galley.size())
                                .min;
                            ui.painter().galley(text_pos, galley, draw_col);
                        }
                    }

                    ui.label(
                        egui::RichText::new(&sig[close..])
                            .font(name_font)
                            .color(pal.text),
                    );
                } else {
                    ui.label(egui::RichText::new(sig).font(name_font).color(pal.text));
                }
            });

            if standalone && !fn_name.is_empty() {
                let desc = function_desc(fn_name);
                if !desc.is_empty() && desc != "函数" {
                    ui.add_space(4.0);
                    let total_w = ui.available_width().max(64.0);
                    let indent = 24.0;
                    let desc_w = (total_w - indent).max(40.0);
                    let mut job = egui::text::LayoutJob::default();
                    job.append(
                        desc,
                        0.0,
                        egui::TextFormat {
                            font_id: FontId::proportional(tokens::text::SMALL),
                            color: pal.text_muted,
                            ..Default::default()
                        },
                    );
                    job.wrap = egui::text::TextWrapping::truncate_at_width(desc_w);
                    let g = ui.fonts(|f| f.layout_job(job));
                    let (r, _) = ui.allocate_exact_size(
                        Vec2::new(total_w, g.size().y.max(14.0)),
                        Sense::hover(),
                    );
                    ui.painter()
                        .galley(Pos2::new(r.left() + indent, r.top()), g, pal.text_muted);
                }
            }
        });
}

/// Renders the formula autocomplete dropdown and/or active parameter signature tooltip.
///
/// - Anchors relative to `anchor_rect` (the cell editor or formula-bar rect) and clamps within
///   the viewport on both X and Y axes (flipping cleanly above `anchor_rect.top()` if needed).
/// - Single-clicking a suggestion row returns `action.picked = Some(idx)` immediately.
/// - Hover softens row background without stealing keyboard selection (`selected`).
/// - Records its bounding rect in egui memory for `pointer_over_formula_help`.
pub(crate) fn draw_formula_help(
    ctx: &egui::Context,
    anchor_rect: Rect,
    help: &FormulaHelp,
    selected: usize,
    show_suggestions: bool,
) -> FormulaHelpAction {
    let mut action = FormulaHelpAction::default();
    let has_sugg = show_suggestions && !help.suggestions.is_empty();
    let has_sig = help.signature.is_some();
    if !has_sugg && !has_sig {
        clear_formula_help_rect(ctx);
        return action;
    }

    let pal = theme::palette();
    let screen = ctx.screen_rect();
    let max_popup_w = (screen.width() - SCREEN_PAD * 2.0).max(200.0);
    let popup_w = if has_sugg {
        384.0_f32.min(max_popup_w)
    } else {
        let sig_text = help.signature.as_deref().unwrap_or("");
        let est_sig_w = (sig_text.chars().count() as f32 * 7.4 + 68.0).clamp(260.0, 460.0);
        est_sig_w.min(max_popup_w)
    };

    let visible_rows = help.suggestions.len().min(MAX_VISIBLE_ROWS);
    let shape_key = (has_sugg, visible_rows, has_sig);
    let list_h = if has_sugg {
        visible_rows as f32 * ROW_H + (visible_rows.saturating_sub(1)) as f32
    } else {
        0.0
    };
    let analytic_h = (if has_sugg {
        list_h + 8.0 + 1.0 + FOOTER_H
    } else {
        0.0
    }) + (if has_sig {
        if has_sugg { 30.0 } else { 53.0 }
    } else {
        0.0
    }) + 2.0; // 1px top + 1px bottom card_frame stroke
    let est_h = ctx
        .data(|d| {
            d.get_temp::<((bool, usize, bool), f32)>(height_cache_id())
                .filter(|(k, h)| *k == shape_key && *h >= analytic_h - 6.0)
                .map(|(_, h)| h)
        })
        .unwrap_or(analytic_h);

    let space_below = screen.bottom() - anchor_rect.bottom() - POPUP_GAP - SCREEN_PAD;
    let space_above = anchor_rect.top() - screen.top() - POPUP_GAP - SCREEN_PAD;
    let place_above = space_below < est_h && space_above > space_below;
    let y = if place_above {
        (anchor_rect.top() - est_h - POPUP_GAP).max(screen.top() + SCREEN_PAD)
    } else {
        (anchor_rect.bottom() + POPUP_GAP)
            .min((screen.bottom() - est_h - SCREEN_PAD).max(screen.top() + SCREEN_PAD))
    };
    let outer_w = popup_w + 2.0; // 1px left + 1px right card_frame stroke
    let x = anchor_rect.left().clamp(
        screen.left() + SCREEN_PAD,
        (screen.right() - outer_w - SCREEN_PAD).max(screen.left() + SCREEN_PAD),
    );

    let shadow_color = match pal.theme {
        theme::AppTheme::HighContrast => Color32::TRANSPARENT,
        theme::AppTheme::Dark => Color32::from_black_alpha(84),
        _ => Color32::from_black_alpha(28),
    };
    let card_frame = egui::Frame::NONE
        .fill(pal.dialog_bg)
        .stroke(Stroke::new(tokens::stroke::HAIR, pal.card_border))
        .corner_radius(CornerRadius::same(tokens::radius::CARD as u8))
        .shadow(egui::epaint::Shadow {
            offset: [0, 6],
            blur: 18,
            spread: 0,
            color: shadow_color,
        })
        .inner_margin(egui::Margin::ZERO);

    let area_resp = egui::Area::new(egui::Id::new("formula_complete"))
        .fixed_pos(Pos2::new(x, y))
        .default_size(Vec2::new(outer_w, est_h))
        .fade_in(false)
        .order(egui::Order::Foreground)
        .interactable(true)
        .show(ctx, |ui| {
            card_frame.show(ui, |ui| {
                ui.set_width(popup_w);
                ui.spacing_mut().item_spacing = Vec2::ZERO;

                // 1. Parameter signature block (top header when nested, or standalone card)
                if let Some(sig) = help.signature.as_deref() {
                    draw_signature_section(
                        ui,
                        sig,
                        help.active_arg,
                        !has_sugg,
                        pal,
                        &mut action,
                    );
                }

                // Hairline separator between signature and suggestion list
                if has_sig && has_sugg {
                    let (sep_rect, _) =
                        ui.allocate_exact_size(Vec2::new(popup_w, 1.0), Sense::hover());
                    ui.painter().hline(
                        (sep_rect.left() + 1.0)..=(sep_rect.right() - 1.0),
                        sep_rect.center().y,
                        Stroke::new(tokens::stroke::HAIR, pal.chrome_separator()),
                    );
                }

                // 2. Scrollable suggestion list + bottom shortcut hint bar
                if has_sugg {
                    let sel_clamped = selected.min(help.suggestions.len() - 1);
                    let sel_state_now = (sel_clamped, help.token.clone());
                    let sel_changed = ctx.data(|d| {
                        d.get_temp::<(usize, String)>(sel_cache_id())
                            .as_ref()
                            != Some(&sel_state_now)
                    });
                    if sel_changed {
                        ctx.data_mut(|d| d.insert_temp(sel_cache_id(), sel_state_now));
                    }

                    egui::Frame::NONE
                        .inner_margin(egui::Margin::symmetric(4, 4))
                        .show(ui, |ui| {
                            ui_kit::style_list_scrollbar(ui);
                            ui.spacing_mut().item_spacing = Vec2::new(0.0, 1.0);
                            let total_rows = help.suggestions.len();
                            egui::ScrollArea::vertical()
                                .id_salt("formula_complete_scroll")
                                .min_scrolled_height(list_h)
                                .max_height(list_h)
                                .auto_shrink([false, true])
                                .show_rows(ui, ROW_H, total_rows, |ui, row_range| {
                                    if sel_changed {
                                        let stride = ROW_H + ui.spacing().item_spacing.y;
                                        let y = ui.cursor().top()
                                            + (sel_clamped as f32 - row_range.start as f32)
                                                * stride;
                                        let target = Rect::from_min_size(
                                            Pos2::new(ui.cursor().left(), y),
                                            Vec2::new(1.0, ROW_H),
                                        );
                                        ui.scroll_to_rect(target, None);
                                    }
                                    for i in row_range {
                                        let (name, desc) = &help.suggestions[i];
                                        let row_w = ui.available_width().max(1.0);
                                        let (row_rect, resp) = ui.allocate_exact_size(
                                            Vec2::new(row_w, ROW_H),
                                            Sense::click(),
                                        );
                                        let is_sel = i == sel_clamped;
                                        let is_hov = resp.hovered();
                                        let is_down = resp.is_pointer_button_down_on();
                                        if is_hov {
                                            ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                                            action.hovered = Some(i);
                                        }
                                        if is_down {
                                            action.interacted = true;
                                        }
                                        if resp.clicked() {
                                            action.picked = Some(i);
                                            action.interacted = true;
                                            let pick_pos = ctx
                                                .input(|inp| {
                                                    inp.pointer
                                                        .interact_pos()
                                                        .or_else(|| inp.pointer.hover_pos())
                                                })
                                                .unwrap_or_else(|| row_rect.center());
                                            record_formula_help_pick_guard(ctx, pick_pos);
                                        }

                                        let bg = if is_down {
                                            pal.pressed
                                        } else if is_sel {
                                            pal.accent_tint
                                        } else if is_hov {
                                            pal.hover
                                        } else {
                                            Color32::TRANSPARENT
                                        };
                                        if bg != Color32::TRANSPARENT {
                                            ui.painter().rect_filled(
                                                row_rect,
                                                CornerRadius::same(5),
                                                bg,
                                            );
                                        }
                                        if is_sel {
                                            let bar = Rect::from_min_size(
                                                Pos2::new(
                                                    row_rect.left() + 3.0,
                                                    row_rect.center().y - 7.0,
                                                ),
                                                Vec2::new(2.5, 14.0),
                                            );
                                            ui.painter().rect_filled(
                                                bar,
                                                CornerRadius::same(2),
                                                pal.accent,
                                            );
                                        }

                                        let badge = Rect::from_min_size(
                                            Pos2::new(
                                                row_rect.left() + 10.0,
                                                row_rect.center().y - 9.0,
                                            ),
                                            Vec2::splat(18.0),
                                        );
                                        draw_fx_badge(ctx, ui.painter(), badge, is_sel, pal);

                                        let name_x = row_rect.left() + 35.0;
                                        let name_job =
                                            suggestion_name_job(ctx, name, &help.token, pal);
                                        let name_galley = ui.fonts(|f| f.layout_job(name_job));
                                        let name_pos = Align2::LEFT_CENTER
                                            .anchor_size(
                                                Pos2::new(name_x, row_rect.center().y),
                                                name_galley.size(),
                                            )
                                            .min;
                                        let name_w = name_galley.size().x;
                                        ui.painter().galley(name_pos, name_galley, pal.text);

                                        let desc_x =
                                            (name_x + name_w + 10.0).max(row_rect.left() + 136.0);
                                        let desc_w = (row_rect.right() - 10.0 - desc_x).max(0.0);
                                        if desc_w > 24.0 && !desc.is_empty() {
                                            let mut djob = egui::text::LayoutJob::default();
                                            djob.append(
                                                desc,
                                                0.0,
                                                egui::TextFormat {
                                                    font_id: FontId::proportional(11.5),
                                                    color: pal.text_weak,
                                                    ..Default::default()
                                                },
                                            );
                                            djob.wrap =
                                                egui::text::TextWrapping::truncate_at_width(desc_w);
                                            let dg = ui.fonts(|f| f.layout_job(djob));
                                            let dpos = Align2::LEFT_CENTER
                                                .anchor_size(
                                                    Pos2::new(desc_x, row_rect.center().y),
                                                    dg.size(),
                                                )
                                                .min;
                                            ui.painter().galley(dpos, dg, pal.text_weak);
                                        }

                                        ui_kit::a11y_name(
                                            &resp,
                                            &format!("{name}：{desc}"),
                                            true,
                                            Some(is_sel),
                                        );
                                    }
                                });
                        });

                    // Bottom shortcut hint bar
                    let (sep_rect, _) =
                        ui.allocate_exact_size(Vec2::new(popup_w, 1.0), Sense::hover());
                    ui.painter().hline(
                        (sep_rect.left() + 1.0)..=(sep_rect.right() - 1.0),
                        sep_rect.center().y,
                        Stroke::new(tokens::stroke::HAIR, pal.chrome_separator()),
                    );
                    let (foot_rect, foot_resp) =
                        ui.allocate_exact_size(Vec2::new(popup_w, FOOTER_H), Sense::click());
                    if foot_resp.is_pointer_button_down_on() || foot_resp.clicked() {
                        action.interacted = true;
                    }
                    ui.painter().rect_filled(
                        foot_rect,
                        CornerRadius {
                            nw: 0,
                            ne: 0,
                            sw: (tokens::radius::CARD as u8).saturating_sub(1),
                            se: (tokens::radius::CARD as u8).saturating_sub(1),
                        },
                        pal.surface_subtle(),
                    );
                    let hint_font = FontId::proportional(10.5);
                    ui.painter().text(
                        Pos2::new(foot_rect.left() + 10.0, foot_rect.center().y),
                        Align2::LEFT_CENTER,
                        "↑↓ 选择 · 单击/Tab 补全 · Esc 关闭",
                        hint_font.clone(),
                        pal.text_muted,
                    );
                    let counter = format!("{}/{}", sel_clamped + 1, help.suggestions.len());
                    ui.painter().text(
                        Pos2::new(foot_rect.right() - 10.0, foot_rect.center().y),
                        Align2::RIGHT_CENTER,
                        counter,
                        hint_font,
                        pal.text_muted,
                    );
                }
            });
        });

    let rect = area_resp.response.rect;
    action.rect = rect;
    record_formula_help_rect(ctx, rect);
    ctx.data_mut(|d| d.insert_temp(height_cache_id(), (shape_key, rect.height())));

    let ptr_over = ctx
        .input(|i| i.pointer.hover_pos().or_else(|| i.pointer.interact_pos()))
        .is_some_and(|p| rect.contains(p));
    if ptr_over
        && ctx.input(|i| {
            i.pointer.any_down()
                || i.pointer.any_click()
                || i.pointer.any_released()
                || i.raw_scroll_delta.length_sq() > 0.01
        })
    {
        action.interacted = true;
    }

    action
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::formula_edit::formula_help_at;

    #[test]
    fn matched_char_mask_covers_prefix_substring_and_subsequence() {
        assert_eq!(matched_char_mask("SUMIF", "su"), vec![true, true, false, false, false]);
        assert_eq!(
            matched_char_mask("AVERAGEIF", "if"),
            vec![false, false, false, false, false, false, false, true, true]
        );
        assert_eq!(
            matched_char_mask("VLOOKUP", "vlo"),
            vec![true, true, true, false, false, false, false]
        );
    }

    #[test]
    fn draw_formula_help_single_click_picks_suggestion_and_clamps_viewport() {
        let ctx = egui::Context::default();
        let help = formula_help_at("=SU", 3).expect("=SU should have suggestions");
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0));
        // Anchor near bottom-right edge to verify X & Y clamping
        let anchor = Rect::from_min_size(Pos2::new(720.0, 560.0), Vec2::new(70.0, 22.0));

        // Frame 1 (Area sizing pass) + Frame 2 (visible layout pass requested by egui::Area)
        let mut first = FormulaHelpAction::default();
        let raw1 = egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        };
        let _ = ctx.run(raw1.clone(), |ctx| {
            first = draw_formula_help(ctx, anchor, &help, 0, true);
        });
        let mut settled = FormulaHelpAction::default();
        let _ = ctx.run(raw1, |ctx| {
            settled = draw_formula_help(ctx, anchor, &help, 0, true);
        });
        assert!(settled.rect.is_positive());
        assert_eq!(first.rect, settled.rect, "default_size must prevent first-frame jump");
        assert!(settled.rect.right() <= screen.right(), "popup must clamp X inside viewport");
        assert!(settled.rect.top() >= screen.top(), "popup must clamp Y inside viewport");
        assert!(settled.rect.bottom() <= anchor.top(), "above-anchor popup must not cover editor");
        assert!(pointer_over_formula_help(&ctx, settled.rect.center()));

        // Frame 3-4: single-click the first row (near top of popup list)
        let click_pos = Pos2::new(settled.rect.left() + 60.0, settled.rect.top() + 18.0);
        let mut second = FormulaHelpAction::default();
        let raw_down = egui::RawInput {
            screen_rect: Some(screen),
            events: vec![
                egui::Event::PointerMoved(click_pos),
                egui::Event::PointerButton {
                    pos: click_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            ..Default::default()
        };
        let _ = ctx.run(raw_down, |ctx| {
            second = draw_formula_help(ctx, anchor, &help, 0, true);
        });
        assert!(second.interacted, "pointer press on row must flag interacted");

        let mut third = FormulaHelpAction::default();
        let raw_up = egui::RawInput {
            screen_rect: Some(screen),
            events: vec![
                egui::Event::PointerMoved(click_pos),
                egui::Event::PointerButton {
                    pos: click_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            ..Default::default()
        };
        let _ = ctx.run(raw_up, |ctx| {
            third = draw_formula_help(ctx, anchor, &help, 0, true);
        });
        assert_eq!(third.picked, Some(0), "single-click must return picked index 0");
        assert!(third.interacted);

        clear_formula_help_rect(&ctx);
        assert!(
            !pointer_over_formula_help(&ctx, settled.rect.center()),
            "distant grid cells (>12px from picked row) must remain clickable immediately"
        );
        assert!(
            pointer_over_formula_help(&ctx, click_pos + Vec2::new(4.0, 4.0)),
            "post-pick double-click grace guard must absorb 2nd click near picked row"
        );

        // After > 0.45s the double-click grace guard expires automatically
        let now = ctx.input(|i| i.time);
        let raw_later = egui::RawInput {
            screen_rect: Some(screen),
            time: Some(now + 0.50),
            ..Default::default()
        };
        let _ = ctx.run(raw_later, |_| {});
        assert!(
            !pointer_over_formula_help(&ctx, click_pos),
            "post-pick double-click grace guard must expire after 0.45s"
        );
    }

    #[test]
    fn standalone_signature_tooltip_is_compact_without_bottom_bloat() {
        let ctx = egui::Context::default();
        let help = formula_help_at("=SUM()", 5).expect("=SUM(|) should have signature");
        assert!(help.suggestions.is_empty());
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0));
        let anchor = Rect::from_min_size(Pos2::new(120.0, 120.0), Vec2::new(80.0, 22.0));
        let raw = egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        };
        let mut out = FormulaHelpAction::default();
        for _ in 0..2 {
            let _ = ctx.run(raw.clone(), |ctx| {
                out = draw_formula_help(ctx, anchor, &help, 0, true);
            });
        }
        assert!(
            out.rect.height() <= 62.0,
            "standalone signature tooltip should be compact (~50-56px), got {:.1}px",
            out.rect.height()
        );
        clear_formula_help_rect(&ctx);
        clear_formula_help_pick_guard(&ctx);
    }
}
