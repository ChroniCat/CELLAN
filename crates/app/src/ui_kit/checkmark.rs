//! 普通筛选和透视筛选共享的三态复选框。布局、命中区域和交互由所在行持有。

use crate::theme::ThemePalette;
use eframe::egui::{self, FontId, Painter, Rect, Response, Sense, Stroke, StrokeKind, Vec2};

pub(crate) fn paint_tristate_check(
    p: &Painter,
    boxr: Rect,
    pal: ThemePalette,
    checked: bool,
    mixed: bool,
) {
    let active = checked || mixed;
    let fill = if active { pal.accent } else { pal.card_bg };
    let border = if active { pal.accent } else { pal.text_muted };
    p.rect(
        boxr,
        3.0,
        fill,
        Stroke::new(1.0_f32, border),
        StrokeKind::Inside,
    );
    let size = boxr.width().min(boxr.height());
    if mixed {
        let dash = Rect::from_center_size(boxr.center(), Vec2::new(size * 0.55, 1.6));
        p.rect_filled(dash, 0.0, pal.on_accent());
    } else if checked {
        super::paint_check(p, boxr.center(), size * 0.8, pal.on_accent());
    }
}

/// Fluent 风格方圆角复选框（3px 小圆角方框 + 主题色填充勾选），避免全局胶囊圆角把原生 Checkbox 压成圆形单选框。
pub(crate) fn checkbox(ui: &mut egui::Ui, checked: &mut bool, label: &str) -> Response {
    let pal = crate::theme::palette();
    let enabled = ui.is_enabled();
    let box_sz = 14.0_f32;
    let gap = 7.0_f32;
    let left_pad = 1.0_f32;
    let right_pad = 2.0_f32;

    if label.is_empty() {
        let (rect, mut resp) = ui.allocate_exact_size(Vec2::new(18.0, 20.0), Sense::click());
        let hovered = enabled && resp.hovered();
        if hovered {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        if enabled && resp.clicked() {
            *checked = !*checked;
            resp.mark_changed();
        }
        let boxr = Rect::from_center_size(rect.center(), Vec2::splat(box_sz));
        paint_checkbox_box(ui.painter(), boxr, pal, *checked, hovered, enabled);
        super::focus_ring(ui, &resp, boxr.expand(1.5), 4.0);
        super::a11y_name(&resp, "", enabled, Some(*checked));
        return resp;
    }

    let font = FontId::proportional(super::T_BODY);
    let wrap_w = if ui.layout().main_dir().is_horizontal() {
        f32::INFINITY
    } else {
        (ui.available_width() - left_pad - box_sz - gap - right_pad).max(36.0)
    };
    let galley = ui.painter().layout(label.to_owned(), font, pal.text, wrap_w);
    let row_h = galley.size().y.max(20.0);
    let total_w = (left_pad + box_sz + gap + galley.size().x + right_pad).ceil();
    let (rect, mut resp) = ui.allocate_exact_size(Vec2::new(total_w, row_h), Sense::click());
    let hovered = enabled && resp.hovered();
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    if enabled && resp.clicked() {
        *checked = !*checked;
        resp.mark_changed();
    }
    let box_cy = if galley.rows.len() > 1 {
        rect.top() + galley.rows[0].rect.height().max(box_sz) * 0.5
    } else {
        rect.center().y
    };
    let boxr = Rect::from_center_size(
        egui::pos2(rect.left() + left_pad + box_sz * 0.5, box_cy),
        Vec2::splat(box_sz),
    );
    paint_checkbox_box(ui.painter(), boxr, pal, *checked, hovered, enabled);
    let text_y = if galley.rows.len() > 1 {
        rect.top()
    } else {
        rect.center().y - galley.size().y * 0.5
    };
    let text_pos = egui::pos2(boxr.right() + gap, text_y);
    ui.painter().galley(text_pos, galley, pal.text);
    super::focus_ring(ui, &resp, boxr.expand(1.5), 4.0);
    super::a11y_name(&resp, label, enabled, Some(*checked));
    resp
}

/// 带独立启用态的 Fluent 方圆角复选框（禁用态保持 `resp.enabled() == false` 以支持 `.on_disabled_hover_text(...)`）。
pub(crate) fn checkbox_enabled(
    ui: &mut egui::Ui,
    enabled: bool,
    checked: &mut bool,
    label: &str,
) -> Response {
    ui.add_enabled_ui(enabled, |ui| checkbox(ui, checked, label))
        .inner
}

fn paint_checkbox_box(
    p: &Painter,
    boxr: Rect,
    pal: ThemePalette,
    checked: bool,
    hovered: bool,
    enabled: bool,
) {
    if !enabled {
        paint_tristate_check(p, boxr, pal, checked, false);
        return;
    }
    if checked {
        let fill = if hovered { pal.accent_hover } else { pal.accent };
        p.rect(
            boxr,
            3.0,
            fill,
            Stroke::new(1.0_f32, fill),
            StrokeKind::Inside,
        );
        super::paint_check(p, boxr.center(), boxr.width().min(boxr.height()) * 0.8, pal.on_accent());
    } else {
        let fill = if hovered { pal.hover } else { pal.card_bg };
        let border = if hovered { pal.accent } else { pal.text_muted };
        p.rect(
            boxr,
            3.0,
            fill,
            Stroke::new(1.0_f32, border),
            StrokeKind::Inside,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::{AppAccent, AppTheme, palette_for_accent};
    use eframe::egui::{Context, Shape, pos2};

    #[test]
    fn tristate_marks_use_the_active_theme_ink() {
        let _env = crate::test_env::TestEnv::new("tristate-marks");
        let ctx = Context::default();
        let boxr = Rect::from_center_size(pos2(16.0, 16.0), Vec2::splat(13.5));
        for theme in [
            AppTheme::Light,
            AppTheme::EyeCare,
            AppTheme::Dark,
            AppTheme::HighContrast,
        ] {
            for accent in AppAccent::ALL {
                let pal = palette_for_accent(theme, accent);
                for (checked, mixed) in [(false, false), (true, false), (false, true), (true, true)]
                {
                    let out = ctx.run(Default::default(), |ctx| {
                        paint_tristate_check(&ctx.debug_painter(), boxr, pal, checked, mixed);
                    });
                    let mut fill = None;
                    let mut strokes = 0;
                    let mut dash = false;
                    for shape in &out.shapes {
                        match &shape.shape {
                            Shape::Rect(r) if r.rect == boxr => fill = Some(r.fill),
                            Shape::Rect(r) if r.rect.contains(boxr.center()) => {
                                assert!(r.rect.width() > r.rect.height());
                                assert_eq!(r.fill, pal.on_accent());
                                dash = true;
                            }
                            Shape::LineSegment { points, stroke } => {
                                assert!(points.iter().all(|&p| boxr.contains(p)));
                                assert_eq!(stroke.color, pal.on_accent());
                                strokes += 1;
                            }
                            _ => {}
                        }
                    }
                    assert_eq!(
                        fill,
                        Some(if checked || mixed {
                            pal.accent
                        } else {
                            pal.card_bg
                        })
                    );
                    assert_eq!(dash, mixed);
                    assert_eq!(strokes, if checked && !mixed { 2 } else { 0 });
                }
            }
        }
    }

    #[test]
    fn fluent_checkbox_renders_rounded_square_and_respects_click_and_disabled() {
        let _env = crate::test_env::TestEnv::new("fluent-checkbox");
        let ctx = Context::default();
        crate::install_fonts(&ctx);
        let mut enabled_val = false;
        let mut disabled_val = false;
        let mut rect_en = Rect::NOTHING;
        let mut rect_dis = Rect::NOTHING;
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(400.0, 200.0))),
            ..Default::default()
        };
        let mut out = egui::FullOutput::default();
        for _ in 0..2 {
            out = ctx.run(raw.clone(), |ctx| {
                egui::Area::new(egui::Id::new("cb_test")).show(ctx, |ui| {
                    rect_en = checkbox(ui, &mut enabled_val, "自动高亮极值点").rect;
                    let r_dis = checkbox_enabled(ui, false, &mut disabled_val, "禁用项");
                    assert!(!r_dis.enabled());
                    rect_dis = r_dis.rect;
                });
            });
        }
        // Box must be rendered with crisp 3px square corners (never 6px pill/circle).
        fn collect_square_boxes(shapes: &[Shape], found: &mut usize) {
            for s in shapes {
                match s {
                    Shape::Rect(r)
                        if (r.rect.width() - 14.0).abs() < 0.5
                            && (r.rect.height() - 14.0).abs() < 0.5 =>
                    {
                        assert_eq!(r.corner_radius, egui::CornerRadius::same(3));
                        *found += 1;
                    }
                    Shape::Vec(v) => collect_square_boxes(v, found),
                    _ => {}
                }
            }
        }
        let mut found_square_boxes = 0usize;
        for cs in &out.shapes {
            collect_square_boxes(std::slice::from_ref(&cs.shape), &mut found_square_boxes);
        }
        assert!(
            found_square_boxes >= 2,
            "checkbox must render 14x14 rounded-square indicators, got {found_square_boxes}"
        );

        // Click enabled checkbox -> toggles to true and marks changed.
        let mut changed_en = false;
        let mut changed_dis = false;
        for evs in [
            vec![egui::Event::PointerMoved(rect_en.center())],
            vec![egui::Event::PointerButton {
                pos: rect_en.center(),
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
            vec![egui::Event::PointerButton {
                pos: rect_en.center(),
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
            vec![egui::Event::PointerMoved(rect_dis.center())],
            vec![egui::Event::PointerButton {
                pos: rect_dis.center(),
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
            vec![egui::Event::PointerButton {
                pos: rect_dis.center(),
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
        ] {
            let mut r = raw.clone();
            r.events = evs;
            let _ = ctx.run(r, |ctx| {
                egui::Area::new(egui::Id::new("cb_test")).show(ctx, |ui| {
                    changed_en |= checkbox(ui, &mut enabled_val, "自动高亮极值点").changed();
                    changed_dis |= checkbox_enabled(ui, false, &mut disabled_val, "禁用项").changed();
                });
            });
        }
        assert!(enabled_val && changed_en, "clicking enabled checkbox must toggle and mark changed");
        assert!(!disabled_val && !changed_dis, "clicking disabled checkbox must have no effect");
    }
}
