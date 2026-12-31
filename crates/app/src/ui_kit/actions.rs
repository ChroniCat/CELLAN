//! Dialog actions share one palette and hit target policy. Only primary_button
//! opts into the modal default action. All other buttons require activation.
use super::*;
use crate::tokens::{dialog, text};

#[derive(Clone, Copy, PartialEq)]
enum Tone {
    Normal,
    Accent,
    Selected,
    Danger,
    DangerSolid,
}

#[derive(Clone, Copy, PartialEq)]
enum Size {
    Dialog,
    Compact,
    Small,
}

fn action(
    ui: &mut egui::Ui,
    label: impl Into<egui::WidgetText>,
    size: Size,
    tone: Tone,
) -> Response {
    action_sized(ui, label, size, tone, None)
}

fn action_sized(
    ui: &mut egui::Ui,
    label: impl Into<egui::WidgetText>,
    size: Size,
    tone: Tone,
    min_override: Option<Vec2>,
) -> Response {
    let pal = crate::theme::palette();
    let enabled = ui.is_enabled();
    let (padding, mut min, radius) = match size {
        Size::Dialog => (
            Vec2::from(dialog::ACTION_PADDING),
            Vec2::from(dialog::ACTION_MIN),
            6.0,
        ),
        Size::Compact => (Vec2::new(10.0, 3.0), Vec2::new(0.0, 24.0), 5.0),
        Size::Small => (ui.spacing().button_padding, Vec2::ZERO, 4.0),
    };
    if size == Size::Dialog && tone == Tone::DangerSolid {
        min.x = min.x.max(96.0);
    }
    if let Some(custom_min) = min_override {
        min = Vec2::new(custom_min.x.max(0.0), custom_min.y.max(0.0));
    }
    let outline = |color| Stroke::new(crate::tokens::stroke::HAIR, color);
    let is_hc = pal.theme == crate::theme::AppTheme::HighContrast;
    let (ink, idle, hover, pressed) = match tone {
        Tone::Accent => {
            let down = if is_hc {
                Color32::from_rgb(220, 195, 0)
            } else {
                pal.accent_hover.lerp_to_gamma(pal.on_accent(), 0.09)
            };
            (
                pal.on_accent(),
                (pal.accent, Stroke::NONE),
                (pal.accent_hover, Stroke::NONE),
                (down, Stroke::NONE),
            )
        }
        Tone::DangerSolid => {
            let hov_fill = lerp_color(pal.err_fg, Color32::BLACK, 0.14);
            let down_fill = lerp_color(pal.err_fg, Color32::BLACK, 0.24);
            (
                pal.on_err(),
                (pal.err_fg, Stroke::NONE),
                (hov_fill, Stroke::NONE),
                (down_fill, Stroke::NONE),
            )
        }
        Tone::Danger => (
            pal.err_fg,
            (pal.err_bg, outline(pal.err_border())),
            (
                lerp_color(pal.err_bg, pal.err_fg, 0.12),
                outline(pal.err_fg),
            ),
            (
                lerp_color(pal.err_bg, pal.err_fg, 0.22),
                outline(pal.err_fg),
            ),
        ),
        Tone::Normal | Tone::Selected => {
            let selected = tone == Tone::Selected;
            (
                if selected { pal.brand_ink() } else { pal.text },
                if selected {
                    (pal.accent_tint, outline(pal.accent))
                } else {
                    (pal.card_bg, outline(pal.card_border))
                },
                (pal.hover, outline(pal.accent)),
                (pal.pressed, outline(pal.accent)),
            )
        }
    };
    let label = match label.into() {
        // Mini toolbars supply their own rich text and inherit native small-button sizing.
        egui::WidgetText::RichText(label) if size != Size::Small => {
            let pt = if size == Size::Compact {
                text::SMALL
            } else {
                text::BODY
            };
            let label = label.color(if enabled { ink } else { pal.text });
            if matches!(tone, Tone::Accent | Tone::DangerSolid) {
                label.font(medium_in(ui.ctx(), pt)).into()
            } else {
                label.size(pt).into()
            }
        }
        other => other,
    };
    let prev_padding = ui.spacing().button_padding;
    let prev_inactive = ui.visuals().widgets.inactive;
    let prev_hovered = ui.visuals().widgets.hovered;
    let prev_active = ui.visuals().widgets.active;
    ui.spacing_mut().button_padding = padding;
    {
        let w = &mut ui.visuals_mut().widgets;
        for (state, (fill, stroke)) in [
            (&mut w.inactive, idle),
            (&mut w.hovered, hover),
            (&mut w.active, pressed),
        ] {
            state.weak_bg_fill = fill;
            state.bg_fill = fill;
            state.bg_stroke = stroke;
        }
    }
    let mut button = egui::Button::new(label)
        .wrap_mode(egui::TextWrapMode::Extend)
        .corner_radius(radius)
        .min_size(min);
    if size == Size::Small {
        button = button.small();
    }
    if !enabled {
        let fill = if tone == Tone::Accent {
            pal.surface_subtle()
        } else {
            pal.page_bg
        };
        // `add_enabled_ui(false, ...)` 会将按钮整体透明衰减，略微加深禁用边框避免描边几乎消失。
        let border = if pal.theme == crate::theme::AppTheme::HighContrast {
            pal.card_border
        } else {
            lerp_color(pal.card_border, pal.text_weak, 0.45)
        };
        button = button.fill(fill).stroke(outline(border));
    }
    let resp = ui.add(button);
    ui.spacing_mut().button_padding = prev_padding;
    {
        let w = &mut ui.visuals_mut().widgets;
        w.inactive = prev_inactive;
        w.hovered = prev_hovered;
        w.active = prev_active;
    }
    button_focus_ring(ui, &resp);
    resp
}

pub(super) fn primary_action(ui: &mut egui::Ui, label: &str) -> Response {
    action(ui, label, Size::Dialog, Tone::Accent)
}

pub(crate) fn primary_action_sized(ui: &mut egui::Ui, label: &str, min_size: Vec2) -> Response {
    action_sized(ui, label, Size::Dialog, Tone::Accent, Some(min_size))
}

pub(crate) fn secondary_button(ui: &mut egui::Ui, label: &str) -> Response {
    action(ui, label, Size::Dialog, Tone::Normal)
}

pub(crate) fn secondary_button_sized(ui: &mut egui::Ui, label: &str, min_size: Vec2) -> Response {
    action_sized(ui, label, Size::Dialog, Tone::Normal, Some(min_size))
}

pub(crate) fn danger_button(ui: &mut egui::Ui, label: &str, solid: bool) -> Response {
    action(
        ui,
        label,
        Size::Dialog,
        if solid {
            Tone::DangerSolid
        } else {
            Tone::Danger
        },
    )
}

pub(crate) fn danger_button_sized(
    ui: &mut egui::Ui,
    label: &str,
    solid: bool,
    min_size: Vec2,
) -> Response {
    action_sized(
        ui,
        label,
        Size::Dialog,
        if solid {
            Tone::DangerSolid
        } else {
            Tone::Danger
        },
        Some(min_size),
    )
}

pub(crate) fn compact_button(ui: &mut egui::Ui, label: &str) -> Response {
    action(ui, label, Size::Compact, Tone::Normal)
}

pub(crate) fn compact_button_sized(ui: &mut egui::Ui, label: &str, min_size: Vec2) -> Response {
    action_sized(ui, label, Size::Compact, Tone::Normal, Some(min_size))
}

pub(crate) fn compact_primary_sized(ui: &mut egui::Ui, label: &str, min_size: Vec2) -> Response {
    action_sized(ui, label, Size::Compact, Tone::Accent, Some(min_size))
}

pub(crate) fn compact_primary_button(ui: &mut egui::Ui, label: &str) -> Response {
    action(ui, label, Size::Compact, Tone::Accent)
}

pub(crate) fn compact_danger_button(ui: &mut egui::Ui, label: &str) -> Response {
    action(ui, label, Size::Compact, Tone::Danger)
}

pub(crate) fn compact_danger_solid_button(ui: &mut egui::Ui, label: &str) -> Response {
    action(ui, label, Size::Compact, Tone::DangerSolid)
}

pub(crate) fn compact_toggle_button(ui: &mut egui::Ui, label: &str, active: bool) -> Response {
    let resp = action(
        ui,
        label,
        Size::Compact,
        if active { Tone::Selected } else { Tone::Normal },
    );
    a11y_name(&resp, label, resp.enabled(), Some(active));
    resp
}

pub(crate) fn compact_toggle_with_tip(
    ui: &mut egui::Ui,
    label: &str,
    active: bool,
    tip: &str,
) -> Response {
    let resp = compact_toggle_button(ui, label, active);
    if tip.is_empty() {
        resp
    } else {
        resp.on_hover_text(tip)
    }
}

pub(crate) fn small_action(ui: &mut egui::Ui, label: impl Into<egui::WidgetText>) -> Response {
    action(ui, label, Size::Small, Tone::Normal)
}

pub(crate) fn inline_action(ui: &mut egui::Ui, label: impl Into<egui::WidgetText>) -> Response {
    let resp = ui.add(egui::Button::new(label).frame(false));
    focus_ring(ui, &resp, resp.rect, 4.0);
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

pub(crate) fn link_button(ui: &mut egui::Ui, label: &str) -> Response {
    inline_action(
        ui,
        RichText::new(label)
            .size(12.0)
            .color(crate::theme::palette().info_fg),
    )
}

/// Rich options, including font previews, keep their original galley.
pub(crate) fn selectable_item(
    ui: &mut egui::Ui,
    selected: bool,
    label: impl Into<egui::WidgetText>,
) -> Response {
    let resp = ui.selectable_label(selected, label);
    focus_ring(ui, &resp, resp.rect, 4.0);
    resp
}

fn tinted_action(
    label: impl Into<egui::WidgetText>,
    fill: Color32,
    stroke: Stroke,
) -> egui::Button<'static> {
    egui::Button::new(label)
        .fill(fill)
        .stroke(stroke)
        .corner_radius(4.0)
}

pub(crate) fn badge_button(
    ui: &mut egui::Ui,
    label: impl Into<egui::WidgetText>,
    fill: Color32,
    stroke: Stroke,
) -> Response {
    let resp = ui.add(tinted_action(label, fill, stroke));
    focus_ring(ui, &resp, resp.rect, 4.0);
    resp
}

pub(crate) fn tile_button(
    ui: &mut egui::Ui,
    label: impl Into<egui::WidgetText>,
    size: [f32; 2],
    fill: Color32,
    stroke: Stroke,
) -> Response {
    let resp = ui.add_sized(size, tinted_action(label, fill, stroke).truncate());
    focus_ring(ui, &resp, resp.rect, 4.0);
    resp
}

pub(crate) fn icon_option(ui: &mut egui::Ui, size: [f32; 2], active: bool, tip: &str) -> Response {
    let resp = ui.add_sized(size, egui::Button::new("").selected(active));
    a11y_name(&resp, tip, resp.enabled(), Some(active));
    focus_ring(ui, &resp, resp.rect, 4.0);
    resp.on_hover_text(tip)
}

pub(crate) fn progress_bar(ui: &mut egui::Ui, fraction: f32, label: &str) -> Response {
    let fraction = if fraction.is_finite() {
        fraction.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let bar = egui::ProgressBar::new(fraction)
        .desired_width(ui.available_width())
        .desired_height(17.0)
        .fill(crate::theme::palette().accent)
        .animate(fraction < 1.0 && motion_duration(1.0) > 0.0);
    ui.add(if label.is_empty() {
        bar.show_percentage()
    } else {
        bar.text(label.to_owned())
    })
}

/// Previous/next controls use the same focus, caret and disabled behavior.
/// Without a caption the tooltip is also the accessible name.
pub(crate) fn nav_button(
    ui: &mut egui::Ui,
    label: Option<&str>,
    left: bool,
    enabled: bool,
    tip: &str,
) -> Response {
    let pal = crate::theme::palette();
    let enabled = enabled && ui.is_enabled();
    let caption = label.map(|text| {
        ui.painter()
            .layout_no_wrap(text.to_owned(), FontId::proportional(T_SMALL), pal.text)
    });
    let size = caption
        .as_ref()
        .map_or(Vec2::splat(26.0), |g| Vec2::new(g.size().x + 18.0, 22.0));
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, resp) = ui.allocate_exact_size(size, sense);
    let hovered = enabled && resp.hovered();
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let hover = anim_hover(ui.ctx(), resp.id.with("nav_hov"), hovered);
    let idle = if caption.is_some() {
        Color32::TRANSPARENT
    } else {
        pal.card_bg
    };
    let fill = if !enabled {
        pal.surface_subtle()
    } else if resp.is_pointer_button_down_on() {
        pal.pressed
    } else {
        lerp_color(idle, pal.hover, hover)
    };
    let border = if caption.is_some() {
        Stroke::NONE
    } else {
        Stroke::new(1.0_f32, if hovered { pal.accent } else { pal.card_border })
    };
    ui.painter()
        .rect(rect, 4.0, fill, border, egui::StrokeKind::Inside);
    let mut center = rect.center();
    if let Some(galley) = caption {
        center.x = if left {
            rect.left() + 6.0
        } else {
            rect.right() - 6.0
        };
        let x = rect.left() + if left { 13.0 } else { 5.0 };
        let pos = egui::pos2(x, center.y - galley.size().y * 0.5);
        ui.painter().galley(pos, galley, pal.text);
    }
    let ink = if enabled {
        lerp_color(pal.text_weak, pal.text, hover)
    } else {
        disabled_color(pal)
    };
    if left {
        caret_left(ui, center, ink);
    } else {
        caret_right(ui, center, ink);
    }
    focus_ring(ui, &resp, rect, 4.0);
    a11y_name(&resp, label.unwrap_or(tip), enabled, None);
    resp.on_hover_text(tip)
}

/// Non-interactive status label. The same metrics are used for measuring and painting it.
pub(crate) struct StatusBadge {
    text: Arc<egui::Galley>,
    size: Vec2,
    fill: Color32,
    border: Color32,
    ink: Color32,
}

impl StatusBadge {
    pub(crate) fn new(
        ui: &egui::Ui,
        label: &str,
        fill: Color32,
        border: Color32,
        ink: Color32,
        compact: bool,
    ) -> Self {
        let (pt, padding, height) = if compact {
            (10.0, 10.0, 17.0)
        } else {
            (11.0, 12.0, 19.0)
        };
        let text = ui
            .painter()
            .layout_no_wrap(label.to_owned(), FontId::proportional(pt), ink);
        let size = Vec2::new(text.size().x + padding, height);
        Self {
            text,
            size,
            fill,
            border,
            ink,
        }
    }

    pub(super) fn width(&self) -> f32 {
        self.size.x
    }

    pub(crate) fn show(self, ui: &mut egui::Ui) {
        let (rect, _) = ui.allocate_exact_size(self.size, Sense::hover());
        ui.painter().rect(
            rect,
            self.size.y / 2.0,
            self.fill,
            Stroke::new(1.0_f32, self.border),
            egui::StrokeKind::Inside,
        );
        let pos = Align2::CENTER_CENTER
            .anchor_size(rect.center(), self.text.size())
            .min;
        ui.painter().galley(pos, self.text, self.ink);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_and_danger_actions_do_not_inherit_modal_enter() {
        let _env = crate::test_env::TestEnv::new("ui-actions-default");
        let ctx = egui::Context::default();
        let frame = |events: Vec<egui::Event>| {
            let mut result = [false; 5];
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(720.0, 480.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    window(ctx, "Actions", 400.0).show(ctx, |ui| {
                        result[0] |= compact_primary_button(ui, "Apply selection").clicked();
                        result[1] |= danger_button(ui, "Remove", true).clicked();
                        result[2] |= secondary_button(ui, "Back").clicked();
                        ui.add_enabled_ui(false, |ui| {
                            result[3] |= primary_button(ui, "Disabled").clicked();
                        });
                        result[4] |= primary_button(ui, "OK").clicked();
                    });
                },
            );
            result
        };
        assert_eq!(frame(vec![]), [false; 5]);
        let enter = egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        assert_eq!(frame(vec![enter]), [false, false, false, false, true]);
    }

    #[test]
    fn wrapped_buttons_keep_single_line_labels_and_move_whole_button_to_next_row() {
        let _env = crate::test_env::TestEnv::new("ui-actions-wrap");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut rects = Vec::new();
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(
                    egui::Pos2::ZERO,
                    Vec2::new(640.0, 480.0),
                )),
                ..Default::default()
            },
            |ctx| {
                egui::Area::new(egui::Id::new("wrap_btn_test")).show(ctx, |ui| {
                    ui.set_max_width(220.0);
                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                    ui.horizontal_wrapped(|ui| {
                        for lbl in ["+ 均值线", "+ 中位数", "+ ±1σ 波动带", "+ 最大值线"] {
                            rects.push(compact_button(ui, lbl).rect);
                        }
                    });
                });
            },
        );
        assert_eq!(rects.len(), 4);
        // Every button must remain single-line height (no mid-word wrap onto 2 lines).
        for (idx, r) in rects.iter().enumerate() {
            assert!(
                r.height() <= 26.5,
                "button #{idx} unexpectedly wrapped onto multiple lines: {r:?}"
            );
        }
        // The 4th button wraps onto the next row cleanly below the 1st row.
        assert!(
            rects[3].top() >= rects[0].bottom() + 4.0,
            "overflowing button must wrap whole button to next row: {rects:?}"
        );
    }

    #[test]
    fn solid_actions_share_flat_faces_and_keep_focus_and_disabled_borders() {
        use crate::theme::{self, AppTheme::*};
        use egui::{Event, Shape};

        let _env = crate::test_env::TestEnv::new("solid-button-faces");
        for theme in [Light, EyeCare, Dark, HighContrast] {
            for (size, tone) in [
                (Size::Dialog, Tone::Accent),
                (Size::Compact, Tone::Accent),
                (Size::Dialog, Tone::DangerSolid),
                (Size::Compact, Tone::DangerSolid),
            ] {
                let ctx = egui::Context::default();
                theme::apply_app_theme(&ctx, theme);
                let pal = theme::palette();
                let frame = |events, enabled| {
                    let mut response = None;
                    let output = ctx.run(
                        egui::RawInput {
                            events,
                            ..Default::default()
                        },
                        |ctx| {
                            egui::CentralPanel::default().show(ctx, |ui| {
                                response = Some(
                                    ui.add_enabled_ui(enabled, |ui| {
                                        action(ui, "Action", size, tone)
                                    })
                                    .inner,
                                );
                            });
                        },
                    );
                    let resp = response.unwrap();
                    let mut face = None;
                    let mut ring = false;
                    for paint in output.shapes {
                        match paint.shape {
                            Shape::Rect(r)
                                if r.rect.center().distance(resp.rect.center()) < 1.0 =>
                            {
                                if r.fill != Color32::TRANSPARENT {
                                    face = Some((r.fill, r.stroke));
                                } else if r.stroke.width == crate::tokens::stroke::FOCUS
                                    && r.stroke.color == pal.accent
                                    && r.rect.contains_rect(resp.rect)
                                {
                                    ring = true;
                                }
                            }
                            Shape::LineSegment { points, stroke } => {
                                assert!(
                                    stroke.color.a() == 0 || !resp.rect.contains(points[0]),
                                    "unexpected highlight on a solid action"
                                );
                            }
                            _ => {}
                        }
                    }
                    let (fill, stroke) = face.expect("button face");
                    if enabled {
                        assert_eq!(stroke, Stroke::NONE);
                    } else {
                        assert!(stroke.width > 0.0 && stroke.color.a() > 0);
                        assert!(!resp.enabled() && !resp.clicked());
                    }
                    (resp, fill, ring)
                };
                let (resp, idle, _) = frame(vec![], true);
                let primary = tone == Tone::Accent;
                assert_eq!(idle, if primary { pal.accent } else { pal.err_fg });
                let pos = resp.rect.center();
                let (_, hover, _) = frame(vec![Event::PointerMoved(pos)], true);
                assert_ne!(idle, hover);
                let press = |pressed| Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                };
                let (_, down, _) = frame(vec![press(true)], true);
                assert_ne!(down, hover);
                if primary && theme == HighContrast {
                    assert_eq!(down, Color32::from_rgb(220, 195, 0));
                }
                assert!(frame(vec![press(false)], true).0.clicked());
                resp.request_focus();
                assert!(
                    frame(vec![Event::PointerGone], true).2,
                    "missing focus ring"
                );
                frame(vec![Event::PointerMoved(pos), press(true)], false);
                frame(vec![press(false)], false);
            }
        }
    }
}
