//! Shared track and thumb for value sliders and the two-scale zoom control.
use super::*;

/// 统一矢量滑杆轨道与小圆滑块绘制常数（与状态栏缩放滑杆、侧边栏/弹窗所有滑杆保持 100% 一致）。
const VECTOR_SLIDER_RAIL_H: f32 = 3.0;
const VECTOR_SLIDER_THUMB_R: f32 = 5.0;
const VECTOR_SLIDER_THUMB_HOVER_GROW: f32 = 0.8;

fn paint_vector_slider_track_and_thumb(
    ui: &egui::Ui,
    rect: Rect,
    rail_l: f32,
    rail_r: f32,
    t: f32,
    midpoint_tick: Option<f32>,
    hover_id: egui::Id,
    resp: &Response,
    enabled: bool,
) {
    let pal = crate::theme::palette();
    let ppp = ui.ctx().pixels_per_point().max(1.0);
    let snap = |v: f32| (v * ppp).round() / ppp;
    let cy = snap(rect.center().y);
    let rail_w = (rail_r - rail_l).max(1.0);
    let rail_rect = Rect::from_min_max(
        egui::pos2(rail_l, cy - VECTOR_SLIDER_RAIL_H * 0.5),
        egui::pos2(rail_r, cy + VECTOR_SLIDER_RAIL_H * 0.5),
    );
    let track_col = if pal.theme == crate::theme::AppTheme::HighContrast {
        pal.text_weak
    } else if pal.theme.is_dark() {
        Color32::from_rgb(76, 84, 98)
    } else {
        Color32::from_rgb(198, 206, 218)
    };
    let p = ui.painter();
    p.rect_filled(rail_rect, VECTOR_SLIDER_RAIL_H * 0.5, track_col);
    if let Some(mid_t) = midpoint_tick {
        let mid_x = snap(rail_l + rail_w * mid_t.clamp(0.0, 1.0));
        p.line_segment(
            [egui::pos2(mid_x, cy - 4.5), egui::pos2(mid_x, cy + 4.5)],
            Stroke::new(1.0_f32, track_col),
        );
    }
    let t = t.clamp(0.0, 1.0);
    let thumb_x = rail_l + rail_w * t;
    let active_col = if enabled {
        if resp.dragged() {
            pal.accent_hover
        } else {
            pal.accent
        }
    } else {
        disabled_color(pal)
    };
    let active_rect = Rect::from_min_max(rail_rect.min, egui::pos2(thumb_x, rail_rect.max.y));
    p.rect_filled(
        active_rect,
        VECTOR_SLIDER_RAIL_H * 0.5,
        if enabled {
            pal.accent
        } else {
            disabled_color(pal)
        },
    );
    let hov_t = anim_hover(
        ui.ctx(),
        hover_id,
        enabled && (resp.hovered() || resp.dragged()),
    );
    let thumb_r = VECTOR_SLIDER_THUMB_R + hov_t * VECTOR_SLIDER_THUMB_HOVER_GROW;
    p.circle_filled(egui::pos2(thumb_x, cy), thumb_r, pal.card_bg);
    p.circle_stroke(
        egui::pos2(thumb_x, cy),
        thumb_r,
        Stroke::new(1.5_f32, active_col),
    );
    focus_ring(ui, resp, rect, 4.0);
}

/// 统一像素对齐矢量数值滑杆（与状态栏缩放滑杆共用小圆滑块与主题色轨道，右侧附带可编辑数值框）。
pub struct VectorSlider<'a> {
    value: &'a mut f32,
    range: std::ops::RangeInclusive<f32>,
    step: Option<f32>,
    suffix: &'a str,
    fixed_decimals: Option<usize>,
    text: Option<&'a str>,
    a11y_label: Option<&'a str>,
}

impl<'a> VectorSlider<'a> {
    pub fn new(value: &'a mut f32, range: std::ops::RangeInclusive<f32>) -> Self {
        Self {
            value,
            range,
            step: None,
            suffix: "",
            fixed_decimals: None,
            text: None,
            a11y_label: None,
        }
    }

    pub fn step_by(mut self, step: f32) -> Self {
        if step.is_finite() && step > 0.0 {
            self.step = Some(step);
        }
        self
    }

    pub fn suffix(mut self, suffix: &'a str) -> Self {
        self.suffix = suffix;
        self
    }

    pub fn fixed_decimals(mut self, decimals: usize) -> Self {
        self.fixed_decimals = Some(decimals);
        self
    }

    pub fn integer(mut self) -> Self {
        self.step = Some(1.0);
        self.fixed_decimals = Some(0);
        self
    }

    pub fn text(mut self, text: &'a str) -> Self {
        self.text = Some(text);
        self
    }

    pub fn a11y_label(mut self, label: &'a str) -> Self {
        self.a11y_label = Some(label);
        self
    }

    fn quantize(&self, raw: f32) -> f32 {
        let min = *self.range.start();
        let max = *self.range.end();
        let (lo, hi) = if min <= max { (min, max) } else { (max, min) };
        let clamped = raw.clamp(lo, hi);
        let q = if let Some(step) = self.step {
            lo + ((clamped - lo) / step).round() * step
        } else if self.fixed_decimals == Some(0) {
            clamped.round()
        } else if let Some(dec) = self.fixed_decimals {
            let scale = 10f32.powi((dec.min(6)) as i32);
            (clamped * scale).round() / scale
        } else {
            (clamped * 100.0).round() / 100.0
        };
        q.clamp(lo, hi)
    }

    fn keyboard_step(&self) -> f32 {
        let span = (*self.range.end() - *self.range.start()).abs();
        if let Some(step) = self.step {
            step
        } else if self.fixed_decimals == Some(0) {
            1.0
        } else if let Some(dec) = self.fixed_decimals {
            10f32.powi(-(dec.min(4) as i32))
        } else {
            (span / 100.0).max(0.01)
        }
    }
}

fn slider_access_input(ui: &egui::Ui, resp: &Response) -> (Option<f64>, i32) {
    use egui::accesskit::{Action, ActionData};
    if !resp.enabled() {
        return (None, 0);
    }
    ui.input(|i| {
        let set = i
            .accesskit_action_requests(resp.id, Action::SetValue)
            .filter_map(|req| match req.data {
                Some(ActionData::NumericValue(v)) if v.is_finite() => Some(v),
                _ => None,
            })
            .last();
        let delta = i.num_accesskit_action_requests(resp.id, Action::Increment) as i32
            - i.num_accesskit_action_requests(resp.id, Action::Decrement) as i32;
        (set, delta)
    })
}

fn slider_arrow_steps(ui: &egui::Ui, resp: &Response) -> i32 {
    if !resp.enabled() || !resp.has_focus() {
        return 0;
    }
    ui.memory_mut(|m| {
        m.set_focus_lock_filter(
            resp.id,
            egui::EventFilter {
                horizontal_arrows: true,
                vertical_arrows: true,
                ..Default::default()
            },
        )
    });
    ui.input_mut(|i| {
        let mut count = |key| i.count_and_consume_key(egui::Modifiers::NONE, key) as i32;
        count(egui::Key::ArrowRight) + count(egui::Key::ArrowUp)
            - count(egui::Key::ArrowLeft)
            - count(egui::Key::ArrowDown)
    })
}

impl egui::Widget for VectorSlider<'_> {
    fn ui(self, ui: &mut egui::Ui) -> Response {
        use egui::accesskit::Action;

        let inner = ui.horizontal(|ui| {
            let enabled = ui.is_enabled();
            let raw_min = *self.range.start();
            let raw_max = *self.range.end();
            let (min, max) = if raw_min <= raw_max {
                (raw_min, raw_max)
            } else {
                (raw_max, raw_min)
            };
            let span = (max - min).max(0.0);

            let track_w = ui.spacing().slider_width.max(56.0);
            let track_h = ui.spacing().interact_size.y.max(18.0);
            let (rect, mut track_resp) = ui.allocate_exact_size(
                Vec2::new(track_w, track_h),
                if enabled {
                    Sense::drag()
                } else {
                    Sense::hover()
                },
            );

            let rail_pad = VECTOR_SLIDER_THUMB_R + 1.0;
            let rail_l = rect.left() + rail_pad;
            let rail_r = (rect.right() - rail_pad).max(rail_l + 1.0);
            let rail_w = rail_r - rail_l;

            let old_val = *self.value;

            if enabled {
                let (ak_val, ak_delta) = slider_access_input(ui, &track_resp);
                if let Some(v) = ak_val {
                    *self.value = self.quantize(v as f32);
                } else if ak_delta != 0 {
                    *self.value =
                        self.quantize(*self.value + ak_delta as f32 * self.keyboard_step());
                }

                if track_resp.hovered() || track_resp.dragged() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }

                if ui.input(|i| i.pointer.primary_down())
                    && (track_resp.dragged()
                        || track_resp.drag_started()
                        || track_resp.is_pointer_button_down_on())
                    && let Some(pos) = track_resp.interact_pointer_pos()
                {
                    let t = ((pos.x - rail_l) / rail_w).clamp(0.0, 1.0);
                    *self.value = self.quantize(min + t * span);
                }

                let delta = slider_arrow_steps(ui, &track_resp);
                if delta != 0 {
                    *self.value = self.quantize(*self.value + delta as f32 * self.keyboard_step());
                }
            }

            if (*self.value - old_val).abs() > 1e-5 {
                track_resp.mark_changed();
            }

            let t = if span > 1e-6 {
                ((*self.value - min) / span).clamp(0.0, 1.0)
            } else {
                0.0
            };
            paint_vector_slider_track_and_thumb(
                ui,
                rect,
                rail_l,
                rail_r,
                t,
                None,
                track_resp.id.with("vsh"),
                &track_resp,
                enabled,
            );

            let a11y_label = self.a11y_label.or(self.text).unwrap_or("");
            let cur_val = *self.value as f64;
            track_resp.widget_info(|| egui::WidgetInfo::slider(enabled, cur_val, a11y_label));
            let _ = ui.ctx().accesskit_node_builder(track_resp.id, |node| {
                node.set_role(egui::accesskit::Role::Slider);
                if !a11y_label.is_empty() {
                    node.set_label(a11y_label.to_string());
                }
                node.set_numeric_value(cur_val);
                node.set_min_numeric_value(min as f64);
                node.set_max_numeric_value(max as f64);
                if let Some(step) = self.step {
                    node.set_numeric_value_step(step as f64);
                }
                node.add_action(Action::SetValue);
                if cur_val < max as f64 {
                    node.add_action(Action::Increment);
                }
                if cur_val > min as f64 {
                    node.add_action(Action::Decrement);
                }
            });

            let mut resp = track_resp;
            let speed = self
                .step
                .map(|s| (s * 0.25).max(0.01))
                .unwrap_or_else(|| (span / 160.0).max(0.01));
            // Imported values may be valid outside the editable track (e.g. a 480% chart gap).
            // Apply rounding only to actual edits and expose the final value to DragValue::changed.
            let mut numeric = *self.value;
            let allow_edit =
                enabled && !ui.input(|i| i.pointer.secondary_down() || i.pointer.middle_down());
            let mut dv = egui::DragValue::from_get_set(|next| {
                if let Some(next) = next.filter(|n| allow_edit && n.is_finite()) {
                    numeric = self.quantize(next as f32);
                }
                numeric as f64
            })
            .clamp_existing_to_range(false)
            .range(min..=max)
            .speed(speed);
            if !self.suffix.is_empty() {
                dv = dv.suffix(self.suffix);
            }
            if let Some(dec) = self.fixed_decimals {
                dv = dv.fixed_decimals(dec);
            } else {
                dv = dv.max_decimals(2);
            }
            let value_resp = ui.add(dv);
            if value_resp.changed() {
                *self.value = numeric;
            }
            if value_resp.gained_focus() || value_resp.has_focus() || value_resp.lost_focus() {
                resp = value_resp.union(resp);
            } else {
                resp = resp.union(value_resp);
            }

            if let Some(label) = self.text
                && !label.is_empty()
            {
                let lbl_resp =
                    ui.add(egui::Label::new(label).wrap_mode(egui::TextWrapMode::Extend));
                resp = resp.union(lbl_resp);
            }

            resp
        });
        inner.inner | inner.response
    }
}

/// A drag and an edit in the adjacent number field both finish one adjustment.
pub(crate) fn slider_edit_finished(response: &Response) -> bool {
    response.drag_stopped() || response.lost_focus()
}

/// 统一像素对齐矢量缩放滑杆（10%..100% 占左半、100%..400% 占右半，中点 100% 刻度+磁吸，全主题轨道清晰可见）。
pub fn vector_zoom_slider(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash,
    zoom: &mut f32,
    width: f32,
    a11y_label: &str,
) -> bool {
    use egui::accesskit::Action;
    let (rect, mut resp) =
        ui.allocate_exact_size(Vec2::new(width.max(64.0), 18.0), Sense::click_and_drag());
    let to_t = |z: f32| -> f32 {
        let p = (z * 100.0).clamp(10.0, 400.0);
        if p <= 100.0 {
            ((p - 10.0) / 90.0) * 0.5
        } else {
            0.5 + ((p - 100.0) / 300.0) * 0.5
        }
    };
    let from_t = |t: f32| -> f32 {
        let t = t.clamp(0.0, 1.0);
        let raw = if t <= 0.5 {
            10.0 + (t / 0.5) * 90.0
        } else {
            100.0 + ((t - 0.5) / 0.5) * 300.0
        };
        // 接近 100% 时轻微磁吸，便于一键归位
        let snapped = if (raw - 100.0).abs() <= 4.0 {
            100.0
        } else {
            raw.round()
        };
        (snapped / 100.0).clamp(0.1, 4.0)
    };

    let rail_pad = VECTOR_SLIDER_THUMB_R + 1.0;
    let rail_l = rect.left() + rail_pad;
    let rail_r = (rect.right() - rail_pad).max(rail_l + 1.0);
    let rail_w = rail_r - rail_l;

    let mut changed = false;
    let (ak_val, ak_delta) = slider_access_input(ui, &resp);
    if let Some(v) = ak_val {
        let next = (v as f32 / 100.0).clamp(0.1, 4.0);
        if (next - *zoom).abs() > 1e-4 {
            *zoom = next;
            changed = true;
        }
    } else if ak_delta != 0 {
        let next = (*zoom + ak_delta as f32 * 0.1).clamp(0.1, 4.0);
        if (next - *zoom).abs() > 1e-4 {
            *zoom = next;
            changed = true;
        }
    }
    if resp.hovered() || resp.dragged() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    if (resp.clicked() || resp.dragged_by(egui::PointerButton::Primary))
        && let Some(pos) = resp.interact_pointer_pos()
    {
        let px = pos.x;
        let next = from_t((px - rail_l) / rail_w);
        if (next - *zoom).abs() > 1e-4 {
            *zoom = next;
            changed = true;
        }
    }
    let step = slider_arrow_steps(ui, &resp);
    if step != 0 {
        let next = (*zoom + step as f32 * 0.1).clamp(0.1, 4.0);
        if (next - *zoom).abs() > 1e-4 {
            *zoom = next;
            changed = true;
        }
    }
    if changed {
        resp.mark_changed();
    }

    let pct = (*zoom * 100.0).round();
    resp.widget_info(|| egui::WidgetInfo::slider(resp.enabled(), pct as f64, a11y_label));
    let _ = ui.ctx().accesskit_node_builder(resp.id, |node| {
        node.set_role(egui::accesskit::Role::Slider);
        node.set_label(a11y_label.to_string());
        node.set_numeric_value(pct as f64);
        node.set_min_numeric_value(10.0);
        node.set_max_numeric_value(400.0);
        node.set_numeric_value_step(1.0);
        node.add_action(Action::SetValue);
    });

    paint_vector_slider_track_and_thumb(
        ui,
        rect,
        rail_l,
        rail_r,
        to_t(*zoom),
        Some(0.5),
        ui.make_persistent_id(id_salt).with("zh"),
        &resp,
        resp.enabled(),
    );
    let _ = resp.on_hover_text(if crate::i18n::is_en() {
        format!("{a11y_label} {pct:.0}% (midpoint 100%)")
    } else {
        format!("{a11y_label} {pct:.0}%（中点为 100%）")
    });
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn slider_preserves_imported_values_until_a_primary_edit() {
        let _env = crate::test_env::TestEnv::new("ui-slider-noop");
        let ctx = egui::Context::default();
        let frame = |events, enabled, value: &mut f32| {
            let mut rect = Rect::NOTHING;
            let mut changed = false;
            let _ = ctx.run(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let resp = ui
                            .add_enabled(enabled, VectorSlider::new(value, 20.0..=300.0).integer());
                        rect = resp.rect;
                        changed |= resp.changed();
                    });
                },
            );
            assert!(!changed);
            rect
        };
        for enabled in [false, true] {
            for mut value in [0.0, 480.0, 111.5] {
                let original = value;
                let rect = frame(vec![], enabled, &mut value);
                let pos = rect.left_center() + Vec2::new(30.0, 0.0);
                for pressed in [true, false] {
                    frame(
                        vec![
                            egui::Event::PointerMoved(pos),
                            egui::Event::PointerButton {
                                pos,
                                button: egui::PointerButton::Secondary,
                                pressed,
                                modifiers: egui::Modifiers::NONE,
                            },
                        ],
                        enabled,
                        &mut value,
                    );
                }
                assert_eq!(value, original);
            }
        }
    }

    #[test]
    fn vector_slider_matches_zoom_slider_thumb_and_drag_commit_semantics() {
        let _env = crate::test_env::TestEnv::new("vector-slider-drag");
        let orig_theme = crate::theme::current_theme();
        let orig_accent = crate::theme::current_accent();
        let ctx = egui::Context::default();
        crate::theme::apply_app_theme_and_accent(
            &ctx,
            crate::theme::AppTheme::Light,
            crate::theme::AppAccent::Cobalt,
        );
        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(640.0, 320.0));
        let mut val = 2.0_f32;
        let mut slider_rect = Rect::NOTHING;

        // Frame 1: 测量滑杆几何并校验小圆半径与缩放滑杆统一
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(1.0),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let resp = ui.add(
                        VectorSlider::new(&mut val, 0.5..=8.0)
                            .step_by(0.25)
                            .suffix(" pt")
                            .fixed_decimals(2)
                            .a11y_label("粗细"),
                    );
                    slider_rect = resp.rect;
                });
            },
        );

        let mut circle_radii = Vec::new();
        for clipped in &out.shapes {
            if let egui::Shape::Circle(c) = &clipped.shape {
                circle_radii.push(c.radius);
            }
        }
        assert!(
            !circle_radii.is_empty(),
            "VectorSlider should paint circular thumb matching vector_zoom_slider"
        );
        for r in &circle_radii {
            assert!(
                *r >= VECTOR_SLIDER_THUMB_R - 0.1
                    && *r <= VECTOR_SLIDER_THUMB_R + VECTOR_SLIDER_THUMB_HOVER_GROW + 0.1,
                "VectorSlider thumb radius {r} must match zoom slider small circle ({VECTOR_SLIDER_THUMB_R}..={})",
                VECTOR_SLIDER_THUMB_R + VECTOR_SLIDER_THUMB_HOVER_GROW
            );
        }

        // Frame 2: 在轨道约 50% 位置按下并拖动 -> 数值按 0.25 步进更新且 changed=true
        let track_mid = egui::pos2(slider_rect.left() + 50.0, slider_rect.center().y);
        let mut changed_on_drag = false;
        let mut stopped_on_drag = false;
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(1.1),
                events: vec![
                    egui::Event::PointerMoved(track_mid),
                    egui::Event::PointerButton {
                        pos: track_mid,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let resp = ui.add(
                        VectorSlider::new(&mut val, 0.5..=8.0)
                            .step_by(0.25)
                            .suffix(" pt")
                            .fixed_decimals(2)
                            .a11y_label("粗细"),
                    );
                    changed_on_drag = resp.changed();
                    stopped_on_drag = resp.drag_stopped();
                });
            },
        );
        assert!(
            changed_on_drag,
            "pressing on VectorSlider track should mark changed"
        );
        assert!(
            !stopped_on_drag,
            "drag should not be stopped while pointer is down"
        );
        assert!(
            ((val - 0.5) / 0.25 - ((val - 0.5) / 0.25).round()).abs() < 1e-4,
            "val={val} should be quantized to 0.25 step"
        );
        assert!(
            val > 2.0 && val < 7.5,
            "expected midpoint value around ~4.25, got {val}"
        );

        // Frame 3: 释放鼠标 -> drag_stopped=true，触发连续拖动撤销合并落盘
        let mut stopped_on_release = false;
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(1.2),
                events: vec![egui::Event::PointerButton {
                    pos: track_mid,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                }],
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let resp = ui.add(
                        VectorSlider::new(&mut val, 0.5..=8.0)
                            .step_by(0.25)
                            .suffix(" pt")
                            .fixed_decimals(2)
                            .a11y_label("粗细"),
                    );
                    stopped_on_release = resp.drag_stopped();
                });
            },
        );
        assert!(
            stopped_on_release,
            "releasing pointer on VectorSlider must emit drag_stopped() for undo commit"
        );

        crate::theme::apply_app_theme_and_accent(&ctx, orig_theme, orig_accent);
    }
}
