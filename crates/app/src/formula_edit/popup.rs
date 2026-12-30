//! Elevated, theme-aware formula autocomplete & parameter-hint popup UI.

use super::{FormulaHelp, active_signature_part_index, function_desc};
use crate::{theme, tokens, ui_kit};
use eframe::egui::{self, Align2, Color32, CornerRadius, FontId, Pos2, Rect, Sense, Stroke, Vec2};

const ROW_H: f32 = 28.0;
const MAX_VISIBLE_ROWS: usize = 7;
const FOOTER_H: f32 = 24.0;
const POPUP_GAP: f32 = 4.0;
const SCREEN_PAD: f32 = 6.0;
const GRIP_W: f32 = 6.0;
const GRIP_GAP: f32 = 4.0;
const CLOSE_BTN_SZ: f32 = 18.0;
const CLOSE_BTN_GAP: f32 = 4.0;
const CLOSE_RESERVE: f32 = CLOSE_BTN_SZ + CLOSE_BTN_GAP;
const DRAG_THRESHOLD_PX: f32 = 4.0;

/// Result of rendering the formula autocomplete & parameter-hint popup.
#[derive(Clone, Debug)]
pub(crate) struct FormulaHelpAction {
    /// Index of a suggestion clicked by the user (single-click immediately fills).
    pub picked: Option<usize>,
    /// Index of a suggestion currently hovered by the pointer.
    pub hovered: Option<usize>,
    /// Parameter index clicked in the signature tooltip (0-based, for selecting that arg span).
    pub clicked_arg: Option<usize>,
    /// True if the user clicked the close (`×`) button to hide the popup for this edit.
    pub closed: bool,
    /// Updated top-left screen position when the user drags the popup.
    pub moved_pos: Option<Pos2>,
    /// Screen rect occupied by the popup card (`Rect::NOTHING` when not drawn).
    pub rect: Rect,
    /// True if the pointer interacted with (clicked, pressed, dragged, or scrolled) the popup this frame.
    pub interacted: bool,
}

impl Default for FormulaHelpAction {
    fn default() -> Self {
        Self {
            picked: None,
            hovered: None,
            clicked_arg: None,
            closed: false,
            moved_pos: None,
            rect: Rect::NOTHING,
            interacted: false,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct DragSession {
    grab_offset: Vec2,
    press_origin: Pos2,
    active: bool,
    last_pass: u64,
}

fn rect_cache_id() -> egui::Id {
    egui::Id::new("formula_help_last_rect")
}

fn pick_guard_cache_id() -> egui::Id {
    egui::Id::new("formula_help_pick_guard")
}

fn drag_cache_id() -> egui::Id {
    egui::Id::new("formula_help_drag_state")
}

fn same_pass_guard_id() -> egui::Id {
    egui::Id::new("formula_help_same_pass_guard")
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

fn record_same_pass_guard(ctx: &egui::Context, rect: Rect) {
    let pass = ctx.cumulative_pass_nr();
    ctx.data_mut(|d| d.insert_temp(same_pass_guard_id(), Some((pass, rect))));
}

/// Clears the cached formula-help popup rect & drag state (call when popup hides or editing ends).
/// Intentionally preserves the short post-pick double-click guard so a 2nd click on the same
/// spot (~100–450ms after picking a lower row or 0-arg function) does not fall through to the grid.
pub(crate) fn clear_formula_help_rect(ctx: &egui::Context) {
    ctx.data_mut(|d| {
        d.insert_temp(rect_cache_id(), None::<(u64, Rect)>);
        d.insert_temp(drag_cache_id(), None::<DragSession>);
    });
}

/// Explicitly clears the short post-pick double-click grace guard (e.g. on commit or cancel).
#[allow(dead_code)]
pub(crate) fn clear_formula_help_pick_guard(ctx: &egui::Context) {
    ctx.data_mut(|d| d.insert_temp(pick_guard_cache_id(), None::<(Pos2, f64)>));
}

/// Returns true if `pos` falls inside the active formula-help popup rect, an active popup drag,
/// the current-pass close/release guard, or inside the brief post-pick double-click grace radius
/// (<= 12px within 0.45s of picking a suggestion).
/// Accepts rects recorded in the current pass OR immediately preceding pass so grid gesture
/// handlers (which execute before `draw_cell_editor`) reliably block click/scroll fall-through.
pub(crate) fn pointer_over_formula_help(ctx: &egui::Context, pos: Pos2) -> bool {
    if crate::cell_prediction::popup::pointer_over(ctx, pos) {
        return true;
    }
    let cur = ctx.cumulative_pass_nr();
    if let Some(sess) = ctx.data(|d| d.get_temp::<Option<DragSession>>(drag_cache_id()).flatten()) {
        if sess.active
            && (sess.last_pass == cur || sess.last_pass + 1 == cur)
            && ctx.input(|i| i.pointer.primary_down() || i.pointer.primary_released())
        {
            return true;
        }
    }
    if let Some((pass, rect)) =
        ctx.data(|d| d.get_temp::<Option<(u64, Rect)>>(same_pass_guard_id()).flatten())
    {
        if pass == cur && rect.contains(pos) {
            return true;
        }
    }
    if let Some((pass, rect)) =
        ctx.data(|d| d.get_temp::<Option<(u64, Rect)>>(rect_cache_id()).flatten())
    {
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

fn clamp_popup_pos(pos: Pos2, screen: Rect, outer_w: f32, est_h: f32) -> Pos2 {
    let min_x = screen.left() + SCREEN_PAD;
    let max_x = (screen.right() - outer_w - SCREEN_PAD).max(min_x);
    let min_y = screen.top() + SCREEN_PAD;
    let max_y = (screen.bottom() - est_h - SCREEN_PAD).max(min_y);
    Pos2::new(pos.x.clamp(min_x, max_x), pos.y.clamp(min_y, max_y))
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

/// Semantic function category for autocomplete row pills.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FormulaCategory {
    Financial,
    Lookup,
    Statistical,
    Logical,
    Math,
    Text,
    DateTime,
    Info,
    Engineering,
    Database,
    Other,
}

/// Pure visual badge metadata for a spreadsheet function's category.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FormulaCategoryBadge {
    pub(crate) category: FormulaCategory,
    pub(crate) zh: &'static str,
    pub(crate) en: &'static str,
}

impl FormulaCategoryBadge {
    pub(crate) fn label(self) -> &'static str {
        crate::i18n::pick(self.zh, self.en)
    }

    /// Theme-aware `(fill, border, text)` colors across Light, EyeCare, Dark, and HighContrast.
    pub(crate) fn colors(self, pal: theme::ThemePalette) -> (Color32, Color32, Color32) {
        if pal.theme.resolve() == theme::AppTheme::HighContrast {
            return (pal.surface_subtle(), pal.card_border, pal.text);
        }
        let dark = pal.theme.is_dark();
        match self.category {
            FormulaCategory::Financial => {
                if dark {
                    (Color32::from_rgb(20, 56, 44), Color32::from_rgb(44, 124, 96), Color32::from_rgb(110, 231, 183))
                } else {
                    (Color32::from_rgb(232, 249, 240), Color32::from_rgb(167, 232, 198), Color32::from_rgb(6, 118, 71))
                }
            }
            FormulaCategory::Lookup => {
                if dark {
                    (Color32::from_rgb(24, 48, 84), Color32::from_rgb(56, 112, 186), Color32::from_rgb(147, 197, 253))
                } else {
                    (Color32::from_rgb(235, 244, 255), Color32::from_rgb(180, 212, 254), Color32::from_rgb(29, 78, 216))
                }
            }
            FormulaCategory::Statistical => {
                if dark {
                    (Color32::from_rgb(48, 36, 82), Color32::from_rgb(112, 86, 184), Color32::from_rgb(196, 181, 253))
                } else {
                    (Color32::from_rgb(243, 238, 255), Color32::from_rgb(212, 198, 254), Color32::from_rgb(109, 40, 217))
                }
            }
            FormulaCategory::Logical => {
                if dark {
                    (Color32::from_rgb(68, 46, 22), Color32::from_rgb(156, 108, 44), Color32::from_rgb(252, 211, 128))
                } else {
                    (Color32::from_rgb(254, 245, 228), Color32::from_rgb(248, 214, 152), Color32::from_rgb(161, 86, 10))
                }
            }
            FormulaCategory::Math => {
                if dark {
                    (Color32::from_rgb(34, 40, 82), Color32::from_rgb(88, 100, 188), Color32::from_rgb(165, 180, 252))
                } else {
                    (Color32::from_rgb(238, 242, 255), Color32::from_rgb(194, 206, 254), Color32::from_rgb(67, 56, 202))
                }
            }
            FormulaCategory::Text => {
                if dark {
                    (Color32::from_rgb(20, 56, 66), Color32::from_rgb(46, 128, 150), Color32::from_rgb(125, 224, 242))
                } else {
                    (Color32::from_rgb(232, 249, 252), Color32::from_rgb(165, 228, 240), Color32::from_rgb(14, 116, 144))
                }
            }
            FormulaCategory::DateTime => {
                if dark {
                    (Color32::from_rgb(72, 32, 50), Color32::from_rgb(166, 76, 114), Color32::from_rgb(253, 164, 194))
                } else {
                    (Color32::from_rgb(255, 238, 242), Color32::from_rgb(252, 194, 208), Color32::from_rgb(190, 24, 93))
                }
            }
            FormulaCategory::Info
            | FormulaCategory::Engineering
            | FormulaCategory::Database
            | FormulaCategory::Other => (pal.surface_subtle(), pal.card_border, pal.text_weak),
        }
    }
}

/// Pure classification helper mapping a spreadsheet function name to its category badge.
pub(crate) fn formula_category_badge(name: &str) -> FormulaCategoryBadge {
    let trimmed = name.trim();
    match sheetcore::formula::fncat::category(trimmed) {
        "财务" => FormulaCategoryBadge {
            category: FormulaCategory::Financial,
            zh: "财务",
            en: "Fin",
        },
        "查找与引用" => FormulaCategoryBadge {
            category: FormulaCategory::Lookup,
            zh: "查找",
            en: "Lookup",
        },
        "统计" => FormulaCategoryBadge {
            category: FormulaCategory::Statistical,
            zh: "统计",
            en: "Stat",
        },
        "逻辑" => FormulaCategoryBadge {
            category: FormulaCategory::Logical,
            zh: "逻辑",
            en: "Logic",
        },
        "数学与三角函数" => FormulaCategoryBadge {
            category: FormulaCategory::Math,
            zh: "数学",
            en: "Math",
        },
        "文本" => FormulaCategoryBadge {
            category: FormulaCategory::Text,
            zh: "文本",
            en: "Text",
        },
        "日期与时间" => FormulaCategoryBadge {
            category: FormulaCategory::DateTime,
            zh: "日期",
            en: "Date",
        },
        "信息" => FormulaCategoryBadge {
            category: FormulaCategory::Info,
            zh: "信息",
            en: "Info",
        },
        "工程" => FormulaCategoryBadge {
            category: FormulaCategory::Engineering,
            zh: "工程",
            en: "Eng",
        },
        "数据库" => FormulaCategoryBadge {
            category: FormulaCategory::Database,
            zh: "数据",
            en: "DB",
        },
        _ => FormulaCategoryBadge {
            category: FormulaCategory::Other,
            zh: "函数",
            en: "Fn",
        },
    }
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
    let font = ui_kit::ui_italic_in(ctx, tokens::text::SMALL)
        .unwrap_or_else(|| FontId::proportional(tokens::text::SMALL));
    painter.text(rect.center() + Vec2::new(0.0, -0.5), Align2::CENTER_CENTER, "fx", font, fg);
}

fn draw_drag_grip(painter: &egui::Painter, rect: Rect, color: Color32) {
    let cx = rect.center().x;
    let cy = rect.center().y;
    let dx = 1.75;
    let dy = 3.2;
    let r = 0.95;
    for row in [-1.0_f32, 0.0, 1.0] {
        for col in [-1.0_f32, 1.0] {
            painter.circle_filled(Pos2::new(cx + col * dx, cy + row * dy), r, color);
        }
    }
}

fn draw_close_button(
    ui: &mut egui::Ui,
    rect: Rect,
    resp: &egui::Response,
    dragging: bool,
    pal: theme::ThemePalette,
) {
    let hov_t = ui_kit::anim_hover(ui.ctx(), resp.id.with("hov"), resp.hovered() && !dragging);
    let bg = if resp.is_pointer_button_down_on() {
        pal.pressed
    } else {
        ui_kit::lerp_color(Color32::TRANSPARENT, pal.hover, hov_t)
    };
    if bg != Color32::TRANSPARENT {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(tokens::radius::MD as u8), bg);
    }
    let col = ui_kit::lerp_color(pal.text_muted, pal.text, hov_t);
    crate::ui_icons::draw_mono(
        ui.painter(),
        Rect::from_center_size(rect.center(), Vec2::splat(14.0)),
        crate::ui_icons::Icon::Close,
        col,
    );
    let tip = crate::i18n::pick("关闭提示", "Close tooltip");
    if resp.hovered() && !dragging {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        let _ = resp.clone().on_hover_text(tip);
    }
    ui_kit::a11y_name(resp, tip, true, None);
}

/// Estimates the rendered height of `draw_signature_section` at `popup_w` (including wrapped
/// argument pills and optional standalone description) so above-anchor placement never jumps
/// or clips on the first frame.
fn estimate_signature_height(
    ctx: &egui::Context,
    sig: &str,
    active_arg: Option<usize>,
    standalone: bool,
    popup_w: f32,
) -> f32 {
    let pad_y = if standalone { 8.0 } else { 6.0 };
    let inner_w = (popup_w - 20.0 - CLOSE_RESERVE).max(64.0);
    let prefix_w = GRIP_W + GRIP_GAP + 18.0 + 6.0;
    let name_font = ui_kit::medium_in(ctx, tokens::text::BODY);
    let arg_font = FontId::proportional(tokens::text::SMALL);
    let active_font = ui_kit::medium_in(ctx, tokens::text::BODY);

    let (sig_h, desc_h) = ctx.fonts(|f| {
        let mut x = prefix_w; // drag grip (6+4) + fx badge (18x16) + 6px space
        let mut line_h = 16.0_f32;
        let mut total_h = 0.0_f32;
        let mut place = |w: f32, h: f32| {
            if x > 0.0 && x + w > inner_w {
                total_h += line_h + 2.0; // item_spacing.y = 2.0
                x = w;
                line_h = h;
            } else {
                x += w;
                line_h = line_h.max(h);
            }
        };

        if let (Some(open), Some(close)) = (sig.find('('), sig.rfind(')'))
            && close > open
        {
            let head_sz = f
                .layout_no_wrap(sig[..=open].to_string(), name_font.clone(), Color32::WHITE)
                .size();
            place(head_sz.x, head_sz.y);

            let inner = &sig[open + 1..close];
            if !inner.is_empty() {
                let target_idx =
                    active_arg.and_then(|arg_idx| active_signature_part_index(sig, arg_idx));
                let comma_sz = f
                    .layout_no_wrap(", ".to_string(), arg_font.clone(), Color32::WHITE)
                    .size();
                for (idx, part) in inner.split(',').enumerate() {
                    if idx > 0 {
                        place(comma_sz.x, comma_sz.y);
                    }
                    let is_active = target_idx == Some(idx);
                    let font = if is_active {
                        active_font.clone()
                    } else {
                        arg_font.clone()
                    };
                    let g_sz = f
                        .layout_no_wrap(part.trim().to_string(), font, Color32::WHITE)
                        .size();
                    let pad_x = if is_active { 6.0 } else { 1.0 };
                    place(g_sz.x + pad_x, g_sz.y + 2.0);
                }
            }

            let close_sz = f
                .layout_no_wrap(sig[close..].to_string(), name_font.clone(), Color32::WHITE)
                .size();
            place(close_sz.x, close_sz.y);
        } else {
            let sz = f
                .layout_no_wrap(sig.to_string(), name_font.clone(), Color32::WHITE)
                .size();
            place(sz.x, sz.y);
        }
        total_h += line_h;

        let mut extra_desc = 0.0_f32;
        if standalone {
            let fn_name = sig.find('(').map(|open| sig[..open].trim()).unwrap_or("");
            if !fn_name.is_empty() {
                let desc = function_desc(fn_name);
                if !desc.is_empty() && desc != "函数" {
                    let desc_w = (inner_w - prefix_w).max(40.0);
                    let mut job = egui::text::LayoutJob::default();
                    job.append(
                        desc,
                        0.0,
                        egui::TextFormat {
                            font_id: FontId::proportional(tokens::text::SMALL),
                            color: Color32::WHITE,
                            ..Default::default()
                        },
                    );
                    job.wrap = egui::text::TextWrapping::truncate_at_width(desc_w);
                    let g = f.layout_job(job);
                    extra_desc = 6.0 + g.size().y.max(14.0);
                }
            }
        }
        (total_h.max(CLOSE_BTN_SZ), extra_desc)
    });

    (pad_y * 2.0 + sig_h + desc_h).ceil()
}

#[derive(Default)]
struct SignatureLayoutInfo {
    close_rect: Option<Rect>,
    arg_rects: Vec<Rect>,
}

fn draw_signature_section(
    ui: &mut egui::Ui,
    sig: &str,
    active_arg: Option<usize>,
    standalone: bool,
    dragging: bool,
    suppress_arg_click: bool,
    pal: theme::ThemePalette,
    action: &mut FormulaHelpAction,
) -> SignatureLayoutInfo {
    let mut info = SignatureLayoutInfo::default();
    let ctx = ui.ctx().clone();
    let pad_y = if standalone { 8 } else { 6 };
    let prefix_w = GRIP_W + GRIP_GAP + 18.0 + 6.0;
    egui::Frame::NONE
        .inner_margin(egui::Margin::symmetric(10, pad_y))
        .show(ui, |ui| {
            // Prevent egui's default interact_size.y from inflating signature/description rows.
            ui.spacing_mut().interact_size = Vec2::ZERO;
            ui.spacing_mut().item_spacing = Vec2::new(0.0, 2.0);
            let fn_name = sig.find('(').map(|open| sig[..open].trim()).unwrap_or("");
            let total_w = ui.available_width().max(80.0);
            let content_w = (total_w - CLOSE_RESERVE).max(64.0);
            ui.horizontal_top(|ui| {
                ui.spacing_mut().interact_size = Vec2::ZERO;
                ui.spacing_mut().item_spacing = Vec2::ZERO;
                ui.allocate_ui_with_layout(
                    Vec2::new(content_w, 0.0),
                    egui::Layout::top_down(egui::Align::LEFT),
                    |ui| {
                        ui.spacing_mut().interact_size = Vec2::ZERO;
                        ui.spacing_mut().item_spacing = Vec2::new(0.0, 2.0);
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().interact_size = Vec2::ZERO;
                            ui.spacing_mut().item_spacing = Vec2::new(0.0, 2.0);
                            // Subtle 6-dot drag grip indicating the card can be moved freely
                            let (grip_rect, grip_resp) =
                                ui.allocate_exact_size(Vec2::new(GRIP_W, 16.0), Sense::hover());
                            let grip_col = if dragging {
                                pal.accent
                            } else if grip_resp.hovered() {
                                pal.text_weak
                            } else {
                                pal.text_muted
                            };
                            draw_drag_grip(ui.painter(), grip_rect, grip_col);
                            ui.add_space(GRIP_GAP);

                            // Compact `fx` badge aligned with the signature baseline
                            let (badge_rect, _) =
                                ui.allocate_exact_size(Vec2::new(18.0, 16.0), Sense::hover());
                            draw_fx_badge(&ctx, ui.painter(), badge_rect, false, pal);
                            ui.add_space(6.0);

                            let name_font = ui_kit::medium_in(&ctx, tokens::text::BODY);
                            let arg_font = FontId::proportional(tokens::text::SMALL);
                            let active_font = ui_kit::medium_in(&ctx, tokens::text::BODY);

                            if let (Some(open), Some(close)) = (sig.find('('), sig.rfind(')'))
                                && close > open
                            {
                                let head = &sig[..=open];
                                ui.label(
                                    egui::RichText::new(head).font(name_font.clone()).color(pal.text),
                                );

                                let inner = &sig[open + 1..close];
                                if !inner.is_empty() {
                                    let parts: Vec<&str> = inner.split(',').collect();
                                    let target_idx = active_arg.and_then(|arg_idx| {
                                        active_signature_part_index(sig, arg_idx)
                                    });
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
                                        let galley = ui.painter().layout_no_wrap(
                                            (*part).trim().to_string(),
                                            font,
                                            Color32::PLACEHOLDER,
                                        );
                                        // Keep commas tight against non-active args; give active arg a crisp pill.
                                        let pad_x = if is_active { 6.0 } else { 1.0 };
                                        let pill_size = galley.size() + Vec2::new(pad_x, 2.0);
                                        let (pill_rect, resp) =
                                            ui.allocate_exact_size(pill_size, Sense::click());
                                        info.arg_rects.push(pill_rect);
                                        if resp.hovered() && !dragging {
                                            ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                                        }
                                        if resp.is_pointer_button_down_on() {
                                            action.interacted = true;
                                        }
                                        if resp.clicked() && !suppress_arg_click {
                                            // The signature shows a single repeated group.
                                            // Project the displayed index into the active group,
                                            // leaving fixed parameters and ellipses untouched.
                                            if active_signature_part_index(sig, idx) == Some(idx) {
                                                let actual = active_arg
                                                    .zip(target_idx)
                                                    .and_then(|(arg, slot)| arg.checked_sub(slot))
                                                    .and_then(|offset| idx.checked_add(offset))
                                                    .filter(|&arg| {
                                                        active_signature_part_index(sig, arg)
                                                            == Some(idx)
                                                    })
                                                    .unwrap_or(idx);
                                                action.clicked_arg = Some(actual);
                                            }
                                            action.interacted = true;
                                        }
                                        if is_active {
                                            let stroke =
                                                if pal.theme == theme::AppTheme::HighContrast {
                                                    Stroke::new(tokens::stroke::HAIR, pal.accent)
                                                } else {
                                                    Stroke::new(
                                                        tokens::stroke::HAIR,
                                                        pal.accent_border(),
                                                    )
                                                };
                                            ui.painter().rect(
                                                pill_rect,
                                                CornerRadius::same(tokens::radius::LG as u8),
                                                pal.accent_tint,
                                                stroke,
                                                egui::StrokeKind::Inside,
                                            );
                                        } else if resp.hovered() && !dragging {
                                            ui.painter().rect_filled(
                                                pill_rect.expand2(Vec2::new(2.0, 0.0)),
                                                CornerRadius::same(tokens::radius::MD as u8),
                                                pal.hover,
                                            );
                                        }
                                        let draw_col = if is_active {
                                            pal.accent
                                        } else if resp.hovered() && !dragging {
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
                                ui.label(
                                    egui::RichText::new(sig).font(name_font).color(pal.text),
                                );
                            }
                        });

                        if standalone && !fn_name.is_empty() {
                            let desc = function_desc(fn_name);
                            if !desc.is_empty() && desc != "函数" {
                                ui.add_space(4.0);
                                let desc_w = (content_w - prefix_w).max(40.0);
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
                                    Vec2::new(content_w, g.size().y.max(14.0)),
                                    Sense::hover(),
                                );
                                ui.painter().galley(
                                    Pos2::new(r.left() + prefix_w, r.top()),
                                    g,
                                    pal.text_muted,
                                );
                            }
                        }
                    },
                );

                ui.add_space(CLOSE_BTN_GAP);
                let (close_rect, close_resp) =
                    ui.allocate_exact_size(Vec2::splat(CLOSE_BTN_SZ), Sense::click());
                draw_close_button(ui, close_rect, &close_resp, dragging, pal);
                info.close_rect = Some(close_rect);
                if close_resp.is_pointer_button_down_on() {
                    action.interacted = true;
                }
                if close_resp.clicked() {
                    action.closed = true;
                    action.interacted = true;
                }
            });
        });
    info
}

/// Renders the formula autocomplete dropdown and/or active parameter signature tooltip.
///
/// - Anchors relative to `anchor_rect` (or uses `pinned_pos` after the user drags the card)
///   and clamps within the viewport on both X and Y axes.
/// - Single-clicking a suggestion row returns `action.picked = Some(idx)` immediately.
/// - Dragging the signature header / grip / footer moves the card freely without stealing focus.
/// - Clicking the close (`×`) button returns `action.closed = true`.
/// - Records its bounding rect in egui memory for `pointer_over_formula_help`.
pub(crate) fn draw_formula_help(
    ctx: &egui::Context,
    anchor_rect: Rect,
    help: &FormulaHelp,
    selected: usize,
    show_suggestions: bool,
    pinned_pos: Option<Pos2>,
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
        let est_sig_w = (sig_text.chars().count() as f32 * 7.4 + 100.0).clamp(290.0, 484.0);
        est_sig_w.min(max_popup_w)
    };

    let visible_rows = help.suggestions.len().min(MAX_VISIBLE_ROWS);
    let sig_hash = help.signature.as_deref().map(|sig| {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        sig.hash(&mut h);
        help.active_arg.hash(&mut h);
        (popup_w.round() as i32).hash(&mut h);
        h.finish()
    });
    let shape_key = (has_sugg, visible_rows, sig_hash);
    let list_h = if has_sugg {
        visible_rows as f32 * ROW_H + (visible_rows.saturating_sub(1)) as f32
    } else {
        0.0
    };
    let sig_h = help
        .signature
        .as_deref()
        .map(|sig| estimate_signature_height(ctx, sig, help.active_arg, !has_sugg, popup_w))
        .unwrap_or(0.0);
    let sep_h = if has_sig && has_sugg { 1.0 } else { 0.0 };
    let analytic_h = (if has_sugg {
        list_h + 8.0 + 1.0 + FOOTER_H
    } else {
        0.0
    }) + sig_h
        + sep_h
        + 2.0; // 1px top + 1px bottom card_frame stroke
    let est_h = ctx
        .data(|d| {
            d.get_temp::<((bool, usize, Option<u64>), f32)>(height_cache_id())
                .filter(|(k, h)| *k == shape_key && *h >= (analytic_h - 12.0).max(20.0))
                .map(|(_, h)| h)
        })
        .unwrap_or(analytic_h);

    let outer_w = popup_w + 2.0; // 1px left + 1px right card_frame stroke
    let mut pos = if let Some(pinned) = pinned_pos {
        clamp_popup_pos(pinned, screen, outer_w, est_h)
    } else {
        // 纯参数签名提示条（无函数候选项）向下弹出时多留出 12px 间距，
        // 避免直接压住紧邻公式格正下方的单元格（如 B2 输入 =SUM( 时仍可直接点选 B3）。
        let below_gap = if has_sugg { POPUP_GAP } else { 12.0 };
        let space_below = screen.bottom() - anchor_rect.bottom() - below_gap - SCREEN_PAD;
        let space_above = anchor_rect.top() - screen.top() - POPUP_GAP - SCREEN_PAD;
        let place_above = space_below < est_h && space_above > space_below;
        let y = if place_above {
            (anchor_rect.top() - est_h - POPUP_GAP).max(screen.top() + SCREEN_PAD)
        } else {
            (anchor_rect.bottom() + below_gap)
                .min((screen.bottom() - est_h - SCREEN_PAD).max(screen.top() + SCREEN_PAD))
        };
        let x = anchor_rect.left().clamp(
            screen.left() + SCREEN_PAD,
            (screen.right() - outer_w - SCREEN_PAD).max(screen.left() + SCREEN_PAD),
        );
        Pos2::new(x, y)
    };

    // Update active drag session BEFORE rendering Area so movement has zero 1-frame lag.
    let cur_pass = ctx.cumulative_pass_nr();
    let (primary_down, primary_pressed, primary_released, ptr_pos) = ctx.input(|i| {
        (
            i.pointer.primary_down(),
            i.pointer.primary_pressed(),
            i.pointer.primary_released(),
            i.pointer.interact_pos().or_else(|| i.pointer.hover_pos()),
        )
    });
    let mut dragging_now = false;
    let mut suppress_arg_click = false;
    if let Some(mut sess) =
        ctx.data(|d| d.get_temp::<Option<DragSession>>(drag_cache_id()).flatten())
    {
        if primary_down && !primary_pressed {
            if let Some(p) = ptr_pos {
                if !sess.active && p.distance(sess.press_origin) >= DRAG_THRESHOLD_PX {
                    sess.active = true;
                }
                if sess.active {
                    let target = clamp_popup_pos(p - sess.grab_offset, screen, outer_w, est_h);
                    pos = target;
                    action.moved_pos = Some(target);
                    action.interacted = true;
                    dragging_now = true;
                    ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
                }
            }
            sess.last_pass = cur_pass;
            ctx.data_mut(|d| d.insert_temp(drag_cache_id(), Some(sess)));
        } else if primary_down && primary_pressed {
            // Same press frame re-run on egui multi-pass discard: keep session alive.
            dragging_now = sess.active;
            sess.last_pass = cur_pass;
            ctx.data_mut(|d| d.insert_temp(drag_cache_id(), Some(sess)));
        } else {
            if sess.active {
                if let Some(p) = ptr_pos {
                    let target = clamp_popup_pos(p - sess.grab_offset, screen, outer_w, est_h);
                    pos = target;
                    action.moved_pos = Some(target);
                }
                action.interacted = true;
                suppress_arg_click = true;
                if primary_released {
                    record_same_pass_guard(ctx, Rect::EVERYTHING);
                }
            }
            ctx.data_mut(|d| d.insert_temp(drag_cache_id(), None::<DragSession>));
        }
    }

    let card_frame = egui::Frame::NONE
        .fill(pal.dialog_bg)
        .stroke(Stroke::new(tokens::stroke::HAIR, pal.card_border))
        .corner_radius(CornerRadius::same(tokens::radius::CARD as u8))
        .shadow(ui_kit::popup_shadow(pal))
        .inner_margin(egui::Margin::ZERO);

    let mut close_btn_rect: Option<Rect> = None;
    let mut arg_pill_rects: Vec<Rect> = Vec::new();
    let mut list_rect: Option<Rect> = None;

    let area_resp = egui::Area::new(egui::Id::new("formula_complete"))
        .fixed_pos(pos)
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
                    let sig_info = draw_signature_section(
                        ui,
                        sig,
                        help.active_arg,
                        !has_sugg,
                        dragging_now,
                        suppress_arg_click,
                        pal,
                        &mut action,
                    );
                    close_btn_rect = sig_info.close_rect;
                    arg_pill_rects = sig_info.arg_rects;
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

                    let list_frame = egui::Frame::NONE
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
                                        if is_hov && !dragging_now {
                                            ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                                            action.hovered = Some(i);
                                        }
                                        if is_down {
                                            action.interacted = true;
                                        }
                                        if resp.clicked() && !dragging_now {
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
                                                CornerRadius::same(tokens::radius::LG as u8),
                                                bg,
                                            );
                                        }
                                        if is_sel {
                                            if pal.theme == theme::AppTheme::HighContrast {
                                                ui.painter().rect_stroke(
                                                    row_rect,
                                                    CornerRadius::same(tokens::radius::LG as u8),
                                                    Stroke::new(tokens::stroke::HAIR, pal.accent),
                                                    egui::StrokeKind::Inside,
                                                );
                                            }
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

                                        let cat_badge = formula_category_badge(name);
                                        let (cat_bg, cat_border, cat_fg) = cat_badge.colors(pal);
                                        let cat_galley = ui.painter().layout_no_wrap(
                                            cat_badge.label().to_owned(),
                                            FontId::proportional(tokens::text::SMALL),
                                            cat_fg,
                                        );
                                        let cat_w = (cat_galley.size().x + 10.0).ceil();
                                        let cat_rect = Rect::from_min_size(
                                            Pos2::new(
                                                row_rect.right() - 8.0 - cat_w,
                                                (row_rect.center().y - 9.0).round(),
                                            ),
                                            Vec2::new(cat_w, 18.0),
                                        );
                                        ui.painter().rect(
                                            cat_rect,
                                            CornerRadius::same(tokens::radius::LG as u8),
                                            cat_bg,
                                            Stroke::new(tokens::stroke::HAIR, cat_border),
                                            egui::StrokeKind::Inside,
                                        );
                                        let cat_pos = Align2::CENTER_CENTER
                                            .anchor_size(cat_rect.center(), cat_galley.size())
                                            .min;
                                        ui.painter().galley(cat_pos, cat_galley, cat_fg);

                                        let right_content_limit = cat_rect.left() - 8.0;
                                        let name_x = row_rect.left() + 35.0;
                                        let max_name_w = if !desc.is_empty() {
                                            ((right_content_limit - name_x) * 0.48).clamp(84.0, 152.0)
                                        } else {
                                            (right_content_limit - name_x).max(48.0)
                                        };
                                        let mut name_job =
                                            suggestion_name_job(ctx, name, &help.token, pal);
                                        name_job.wrap =
                                            egui::text::TextWrapping::truncate_at_width(max_name_w);
                                        let name_galley = ui.fonts(|f| f.layout_job(name_job));
                                        let name_pos = Align2::LEFT_CENTER
                                            .anchor_size(
                                                Pos2::new(name_x, row_rect.center().y),
                                                name_galley.size(),
                                            )
                                            .min;
                                        let name_w = name_galley.size().x.min(max_name_w);
                                        ui.painter().galley(name_pos, name_galley, pal.text);

                                        let min_desc_x = row_rect.left()
                                            + (row_rect.width() * 0.35).clamp(106.0, 132.0);
                                        let desc_x = (name_x + name_w + 8.0).max(min_desc_x);
                                        let desc_w = (right_content_limit - desc_x).max(0.0);
                                        if desc_w > 24.0 && !desc.is_empty() {
                                            let mut djob = egui::text::LayoutJob::default();
                                            djob.append(
                                                desc,
                                                0.0,
                                                egui::TextFormat {
                                                    font_id: FontId::proportional(
                                                        tokens::text::SMALL,
                                                    ),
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
                    list_rect = Some(list_frame.response.rect);

                    // Bottom shortcut hint bar (also acts as drag grip + close bar when no signature header)
                    let (sep_rect, _) =
                        ui.allocate_exact_size(Vec2::new(popup_w, 1.0), Sense::hover());
                    ui.painter().hline(
                        (sep_rect.left() + 1.0)..=(sep_rect.right() - 1.0),
                        sep_rect.center().y,
                        Stroke::new(tokens::stroke::HAIR, pal.chrome_separator()),
                    );
                    let (foot_rect, foot_resp) =
                        ui.allocate_exact_size(Vec2::new(popup_w, FOOTER_H), Sense::hover());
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
                    let hint_font = FontId::proportional(tokens::text::SMALL);
                    let counter = format!("{}/{}", sel_clamped + 1, help.suggestions.len());
                    let footer_close = !has_sig;
                    let left_text_x = if footer_close {
                        let grip_rect = Rect::from_center_size(
                            Pos2::new(foot_rect.left() + 10.0, foot_rect.center().y),
                            Vec2::new(GRIP_W, 14.0),
                        );
                        let grip_col = if dragging_now {
                            pal.accent
                        } else if foot_resp.hovered() {
                            pal.text_weak
                        } else {
                            pal.text_muted
                        };
                        draw_drag_grip(ui.painter(), grip_rect, grip_col);
                        foot_rect.left() + 18.0
                    } else {
                        foot_rect.left() + 10.0
                    };
                    let counter_right_x = if footer_close {
                        let close_rect = Rect::from_center_size(
                            Pos2::new(
                                foot_rect.right() - 4.0 - CLOSE_BTN_SZ * 0.5,
                                foot_rect.center().y,
                            ),
                            Vec2::splat(CLOSE_BTN_SZ),
                        );
                        let close_resp = ui.interact(
                            close_rect,
                            ui.make_persistent_id("formula_help_footer_close"),
                            Sense::click(),
                        );
                        draw_close_button(ui, close_rect, &close_resp, dragging_now, pal);
                        close_btn_rect = Some(close_rect);
                        if close_resp.is_pointer_button_down_on() {
                            action.interacted = true;
                        }
                        if close_resp.clicked() {
                            action.closed = true;
                            action.interacted = true;
                        }
                        close_rect.left() - 6.0
                    } else {
                        foot_rect.right() - 10.0
                    };
                    let counter_galley =
                        ui.painter().layout_no_wrap(counter, hint_font.clone(), pal.text_muted);
                    let counter_w = counter_galley.size().x;
                    let counter_pos = Align2::RIGHT_CENTER
                        .anchor_size(
                            Pos2::new(counter_right_x, foot_rect.center().y),
                            counter_galley.size(),
                        )
                        .min;
                    let hint_clip = Rect::from_min_max(
                        foot_rect.min,
                        Pos2::new((counter_right_x - counter_w - 8.0).max(left_text_x), foot_rect.max.y),
                    );
                    ui.painter().with_clip_rect(hint_clip).text(
                        Pos2::new(left_text_x, foot_rect.center().y),
                        Align2::LEFT_CENTER,
                        crate::i18n::pick(
                            "Tab / Enter / 单击补全 · Esc 关闭",
                            "Tab / Enter / Click to complete · Esc to close",
                        ),
                        hint_font,
                        pal.text_muted,
                    );
                    ui.painter().with_clip_rect(foot_rect).galley(
                        counter_pos,
                        counter_galley,
                        pal.text_muted,
                    );
                }
            });
        });

    let rect = area_resp.response.rect;
    action.rect = rect;

    if action.closed {
        clear_formula_help_rect(ctx);
        record_same_pass_guard(ctx, rect);
        return action;
    }

    record_formula_help_rect(ctx, rect);
    ctx.data_mut(|d| d.insert_temp(height_cache_id(), (shape_key, rect.height())));

    // Hover affordance: show open-hand grab cursor over draggable regions of the card.
    if !dragging_now {
        if let Some(hp) = ctx.input(|i| i.pointer.hover_pos()) {
            let in_close = close_btn_rect.is_some_and(|r| r.contains(hp));
            let in_list = list_rect.is_some_and(|r| r.contains(hp));
            let in_arg = arg_pill_rects.iter().any(|r| r.contains(hp));
            if rect.contains(hp) && !in_close && !in_list && !in_arg {
                ctx.set_cursor_icon(egui::CursorIcon::Grab);
            }
        }
    }

    // Start a drag session when pressing on the signature card / grip / footer (excluding close & suggestion list).
    if primary_pressed && action.picked.is_none() {
        let press_pos = ctx.input(|i| i.pointer.press_origin().or_else(|| i.pointer.interact_pos()));
        if let Some(press_pos) = press_pos {
            let in_close = close_btn_rect.is_some_and(|r| r.contains(press_pos));
            let in_list = list_rect.is_some_and(|r| r.contains(press_pos));
            if rect.contains(press_pos) && !in_close && !in_list {
                let on_arg_pill = arg_pill_rects.iter().any(|r| r.contains(press_pos));
                let sess = DragSession {
                    grab_offset: press_pos - rect.min,
                    press_origin: press_pos,
                    active: !on_arg_pill,
                    last_pass: cur_pass,
                };
                if sess.active {
                    ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
                }
                ctx.data_mut(|d| d.insert_temp(drag_cache_id(), Some(sess)));
                action.interacted = true;
            }
        }
    }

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
            first = draw_formula_help(ctx, anchor, &help, 0, true, None);
        });
        let mut settled = FormulaHelpAction::default();
        let _ = ctx.run(raw1, |ctx| {
            settled = draw_formula_help(ctx, anchor, &help, 0, true, None);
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
            second = draw_formula_help(ctx, anchor, &help, 0, true, None);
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
            third = draw_formula_help(ctx, anchor, &help, 0, true, None);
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
                out = draw_formula_help(ctx, anchor, &help, 0, true, None);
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

    #[test]
    fn wrapped_long_signature_above_anchor_stays_above_editor_and_inside_viewport() {
        let ctx = egui::Context::default();
        let help = FormulaHelp {
            start: 0,
            end: 0,
            token: String::new(),
            replaces_address: false,
            suggestions: Vec::new(),
            signature: Some(
                "XLOOKUP(lookup_value, lookup_array, return_array, [if_not_found], [match_mode], [search_mode])"
                    .to_string(),
            ),
            active_arg: Some(2),
        };
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(360.0, 260.0));
        let anchor = Rect::from_min_size(Pos2::new(20.0, 224.0), Vec2::new(90.0, 22.0));
        let raw = egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        };
        let mut first = FormulaHelpAction::default();
        let _ = ctx.run(raw.clone(), |ctx| {
            first = draw_formula_help(ctx, anchor, &help, 0, true, None);
        });
        assert!(
            first.rect.top() >= screen.top(),
            "wrapped signature must stay inside top viewport edge, got {:?}",
            first.rect
        );
        assert!(
            first.rect.bottom() <= anchor.top() + 2.0,
            "first-frame wrapped signature above anchor must not cover editor: {:?} vs {:?}",
            first.rect,
            anchor
        );
        clear_formula_help_rect(&ctx);
        clear_formula_help_pick_guard(&ctx);
    }

    #[test]
    fn signature_popup_can_be_dragged_freely_and_clamped_to_viewport() {
        let ctx = egui::Context::default();
        let help = formula_help_at("=XLOOKUP(C2, )", 13).expect("=XLOOKUP(C2, |) has signature");
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0));
        let anchor = Rect::from_min_size(Pos2::new(180.0, 96.0), Vec2::new(400.0, 24.0));
        let mut pinned: Option<Pos2> = None;

        let mut settled = FormulaHelpAction::default();
        for _ in 0..2 {
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ctx| {
                    settled = draw_formula_help(ctx, anchor, &help, 0, true, pinned);
                },
            );
        }
        let orig_min = settled.rect.min;
        // Grab on the left drag grip area
        let grab_pos = Pos2::new(settled.rect.left() + 14.0, settled.rect.top() + 16.0);
        let mut press_out = FormulaHelpAction::default();
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![
                    egui::Event::PointerMoved(grab_pos),
                    egui::Event::PointerButton {
                        pos: grab_pos,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
            |ctx| {
                press_out = draw_formula_help(ctx, anchor, &help, 0, true, pinned);
            },
        );
        assert!(press_out.interacted, "press on drag grip must flag interacted");
        assert!(!press_out.closed);

        // Move far away in a single frame (outside original rect)
        let drag_to = grab_pos + Vec2::new(360.0, 140.0);
        let mut drag_out = FormulaHelpAction::default();
        let mut guard_during_fast_drag = false;
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![egui::Event::PointerMoved(drag_to)],
                ..Default::default()
            },
            |ctx| {
                // Before draw_formula_help runs (like grid gestures), fast drag must still be guarded
                guard_during_fast_drag = pointer_over_formula_help(ctx, drag_to);
                drag_out = draw_formula_help(ctx, anchor, &help, 0, true, pinned);
                if let Some(p) = drag_out.moved_pos {
                    pinned = Some(p);
                }
            },
        );
        assert!(guard_during_fast_drag, "active popup drag must block grid hit-testing");
        let moved = pinned.expect("drag must emit moved_pos");
        assert!((moved.x - (orig_min.x + 360.0)).abs() <= 1.5);
        assert!((moved.y - (orig_min.y + 140.0)).abs() <= 1.5);
        assert!((drag_out.rect.left() - moved.x).abs() <= 1.5);
        assert!((drag_out.rect.top() - moved.y).abs() <= 1.5);

        // Release mouse button
        let mut rel_out = FormulaHelpAction::default();
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![
                    egui::Event::PointerMoved(drag_to),
                    egui::Event::PointerButton {
                        pos: drag_to,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
            |ctx| {
                rel_out = draw_formula_help(ctx, anchor, &help, 0, true, pinned);
                if let Some(p) = rel_out.moved_pos {
                    pinned = Some(p);
                }
            },
        );
        assert!(rel_out.interacted);

        // Next frame: original position is now unblocked and popup stays parked at pinned pos
        let mut after_out = FormulaHelpAction::default();
        let mut orig_still_blocked = true;
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| {
                after_out = draw_formula_help(ctx, anchor, &help, 0, true, pinned);
                orig_still_blocked = pointer_over_formula_help(ctx, grab_pos);
            },
        );
        assert!(
            !orig_still_blocked,
            "old location behind moved popup must be immediately clickable"
        );
        assert!((after_out.rect.min.x - moved.x).abs() <= 1.5);
        assert!((after_out.rect.min.y - moved.y).abs() <= 1.5);

        // Extreme pinned coordinates must clamp inside screen viewport
        let mut clamped_out = FormulaHelpAction::default();
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| {
                clamped_out = draw_formula_help(
                    ctx,
                    anchor,
                    &help,
                    0,
                    true,
                    Some(Pos2::new(5000.0, -500.0)),
                );
            },
        );
        assert!(clamped_out.rect.right() <= screen.right());
        assert!(clamped_out.rect.top() >= screen.top());
        clear_formula_help_rect(&ctx);
        clear_formula_help_pick_guard(&ctx);
    }

    #[test]
    fn signature_popup_top_right_close_button_closes_without_blocking_next_frame_click() {
        let ctx = egui::Context::default();
        let help = formula_help_at("=XLOOKUP(C2, )", 13).expect("=XLOOKUP(C2, |) has signature");
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0));
        let anchor = Rect::from_min_size(Pos2::new(180.0, 96.0), Vec2::new(400.0, 24.0));

        let mut settled = FormulaHelpAction::default();
        for _ in 0..2 {
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ctx| {
                    settled = draw_formula_help(ctx, anchor, &help, 0, true, None);
                },
            );
        }
        // Top-right close button center (~20px from right edge, ~18px from top edge)
        let close_pos = Pos2::new(settled.rect.right() - 20.0, settled.rect.top() + 18.0);
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![
                    egui::Event::PointerMoved(close_pos),
                    egui::Event::PointerButton {
                        pos: close_pos,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
            |ctx| {
                let down = draw_formula_help(ctx, anchor, &help, 0, true, None);
                assert!(down.interacted);
                assert!(!down.closed);
            },
        );

        let mut up = FormulaHelpAction::default();
        let mut same_pass_blocked = false;
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![
                    egui::Event::PointerMoved(close_pos),
                    egui::Event::PointerButton {
                        pos: close_pos,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
            |ctx| {
                up = draw_formula_help(ctx, anchor, &help, 0, true, None);
                same_pass_blocked = pointer_over_formula_help(ctx, close_pos);
            },
        );
        assert!(up.closed, "clicking top-right × must set action.closed = true");
        assert!(
            same_pass_blocked,
            "same pass after clicking × must still absorb release to avoid grid fall-through"
        );

        // Immediately next frame: the spot behind × must NOT be blocked by a 0.45s guard
        let mut next_frame_blocked = true;
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| {
                next_frame_blocked = pointer_over_formula_help(ctx, close_pos);
            },
        );
        assert!(
            !next_frame_blocked,
            "spot underneath closed × must be immediately clickable on the next frame"
        );
    }

    #[test]
    fn suggestion_only_popup_footer_close_button_closes_popup() {
        let ctx = egui::Context::default();
        let help = formula_help_at("=SU", 3).expect("=SU should have suggestions");
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0));
        let anchor = Rect::from_min_size(Pos2::new(180.0, 96.0), Vec2::new(400.0, 24.0));

        let mut settled = FormulaHelpAction::default();
        for _ in 0..2 {
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ctx| {
                    settled = draw_formula_help(ctx, anchor, &help, 0, true, None);
                },
            );
        }
        // Footer close button sits at bottom-right of suggestion-only card
        let close_pos = Pos2::new(settled.rect.right() - 14.0, settled.rect.bottom() - 12.0);
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![
                    egui::Event::PointerMoved(close_pos),
                    egui::Event::PointerButton {
                        pos: close_pos,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
            |ctx| {
                let down = draw_formula_help(ctx, anchor, &help, 0, true, None);
                assert!(down.interacted);
                assert!(!down.closed);
            },
        );
        let mut up = FormulaHelpAction::default();
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![
                    egui::Event::PointerMoved(close_pos),
                    egui::Event::PointerButton {
                        pos: close_pos,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
            |ctx| {
                up = draw_formula_help(ctx, anchor, &help, 0, true, None);
            },
        );
        assert!(up.closed, "clicking footer × on suggestion-only popup must close it");
    }

    #[test]
    fn dragging_from_arg_pill_moves_popup_without_triggering_clicked_arg() {
        let ctx = egui::Context::default();
        let help = formula_help_at("=XLOOKUP(C2, )", 13).expect("=XLOOKUP(C2, |) has signature");
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0));
        let anchor = Rect::from_min_size(Pos2::new(180.0, 96.0), Vec2::new(400.0, 24.0));
        let mut pinned: Option<Pos2> = None;

        let mut settled = FormulaHelpAction::default();
        for _ in 0..2 {
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ctx| {
                    settled = draw_formula_help(ctx, anchor, &help, 0, true, pinned);
                },
            );
        }
        // Center of the first argument pill (`lookup_value`) near top of signature row
        let arg_pos = Pos2::new(settled.rect.left() + 135.0, settled.rect.top() + 16.0);

        // 1) Plain click on argument pill still selects the argument (`clicked_arg = Some(0)`)
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![
                    egui::Event::PointerMoved(arg_pos),
                    egui::Event::PointerButton {
                        pos: arg_pos,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
            |ctx| {
                let _ = draw_formula_help(ctx, anchor, &help, 0, true, pinned);
            },
        );
        let mut click_out = FormulaHelpAction::default();
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![
                    egui::Event::PointerMoved(arg_pos),
                    egui::Event::PointerButton {
                        pos: arg_pos,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
            |ctx| {
                click_out = draw_formula_help(ctx, anchor, &help, 0, true, pinned);
            },
        );
        assert_eq!(click_out.clicked_arg, Some(0), "short click on arg pill must select arg 0");
        assert!(click_out.moved_pos.is_none());

        // 2) Press on arg pill and drag >= 4px moves the popup instead of selecting the arg
        let drag_to = arg_pos + Vec2::new(220.0, 90.0);
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![
                    egui::Event::PointerMoved(arg_pos),
                    egui::Event::PointerButton {
                        pos: arg_pos,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
            |ctx| {
                let _ = draw_formula_help(ctx, anchor, &help, 0, true, pinned);
            },
        );
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![egui::Event::PointerMoved(drag_to)],
                ..Default::default()
            },
            |ctx| {
                let out = draw_formula_help(ctx, anchor, &help, 0, true, pinned);
                if let Some(p) = out.moved_pos {
                    pinned = Some(p);
                }
            },
        );
        let mut release_out = FormulaHelpAction::default();
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![
                    egui::Event::PointerMoved(drag_to),
                    egui::Event::PointerButton {
                        pos: drag_to,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
            |ctx| {
                release_out = draw_formula_help(ctx, anchor, &help, 0, true, pinned);
            },
        );
        assert!(pinned.is_some(), "dragging past deadzone from arg pill must move popup");
        assert!(
            release_out.clicked_arg.is_none(),
            "releasing an arg-pill drag must not fire clicked_arg"
        );
        clear_formula_help_rect(&ctx);
        clear_formula_help_pick_guard(&ctx);
    }

    #[test]
    fn formula_category_badge_classifies_core_families_and_themes_safely() {
        let cases = [
            ("PMT", FormulaCategory::Financial, "财务", "Fin"),
            ("xirr", FormulaCategory::Financial, "财务", "Fin"),
            ("VLOOKUP", FormulaCategory::Lookup, "查找", "Lookup"),
            ("XLOOKUP", FormulaCategory::Lookup, "查找", "Lookup"),
            ("AVERAGE", FormulaCategory::Statistical, "统计", "Stat"),
            ("IF", FormulaCategory::Logical, "逻辑", "Logic"),
            ("SUM", FormulaCategory::Math, "数学", "Math"),
            ("LEFT", FormulaCategory::Text, "文本", "Text"),
            ("TODAY", FormulaCategory::DateTime, "日期", "Date"),
            ("ISBLANK", FormulaCategory::Info, "信息", "Info"),
            ("DEC2HEX", FormulaCategory::Engineering, "工程", "Eng"),
            ("DSUM", FormulaCategory::Database, "数据", "DB"),
            ("UNKNOWN_CUSTOM_FN", FormulaCategory::Other, "函数", "Fn"),
        ];
        for (name, expected_cat, zh, en) in cases {
            let b = formula_category_badge(name);
            assert_eq!(b.category, expected_cat, "category mismatch for {name}");
            assert_eq!(b.zh, zh);
            assert_eq!(b.en, en);
        }
        // Distinct category tints on Light & Dark, and HighContrast falls back to crisp theme tokens
        for th in [theme::AppTheme::Light, theme::AppTheme::EyeCare, theme::AppTheme::Dark] {
            let pal = theme::palette_for(th);
            let fin = formula_category_badge("PMT").colors(pal);
            let lkp = formula_category_badge("VLOOKUP").colors(pal);
            let log = formula_category_badge("IF").colors(pal);
            assert_ne!(fin.0, lkp.0);
            assert_ne!(lkp.0, log.0);
        }
        let hc = theme::palette_for(theme::AppTheme::HighContrast);
        assert_eq!(
            formula_category_badge("PMT").colors(hc),
            (hc.surface_subtle(), hc.card_border, hc.text)
        );
        assert_eq!(ui_kit::popup_shadow(hc), egui::epaint::Shadow::NONE);
    }
}
