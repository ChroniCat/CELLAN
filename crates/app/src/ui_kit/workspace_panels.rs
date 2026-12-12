//! View-only coordination for the existing AI and inspector slots.
//! Changing a tab must never dismiss an inspector or reset a conversation.
use super::{a11y_name, a11y_role, anim_hover, anim_toggle, focus_ring, lerp_color, medium_in};
use crate::app_state::RightSidebarSlot as Slot;
use crate::i18n::pick;
use eframe::egui::{self, Align2, Context, Id, Rect, Sense, Stroke, Vec2};

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Layout {
    doc: u64,
    ai: bool,
    slot: Option<Slot>,
    ai_selected: bool,
    collapsed: bool,
    stacked: bool,
    panel_cap: f32,
    needs_review: bool,
}

fn key(doc: u64) -> Id {
    Id::new(("cellan_panel_view", doc))
}

fn frame_key() -> Id {
    Id::new("cellan_current_panels")
}

fn previous(ctx: &Context, doc: u64) -> Layout {
    ctx.data(|d| d.get_temp::<Layout>(key(doc)))
        .unwrap_or(Layout {
            doc,
            ..Layout::default()
        })
}

impl Layout {
    pub(crate) fn show_ai(self) -> bool {
        self.ai && !self.collapsed && (!self.stacked || self.ai_selected)
    }

    pub(crate) fn visible_slot(self) -> Option<Slot> {
        self.slot
            .filter(|_| !self.collapsed && (!self.stacked || !self.ai_selected))
    }

    pub(super) fn shared(self) -> bool {
        self.stacked && !self.collapsed
    }

    pub(super) fn width_limit(self) -> Option<f32> {
        (self.show_ai() && self.visible_slot().is_some()).then_some(self.panel_cap)
    }

    fn save(self, ctx: &Context) {
        ctx.data_mut(|d| d.insert_temp(key(self.doc), self));
    }

    fn switch_to(mut self, ctx: &Context, ai: bool) {
        self.ai_selected = ai;
        self.collapsed = false;
        self.save(ctx);
        ctx.request_discard("workspace_panel_view_changed");
    }

    fn toggle(mut self, ctx: &Context) {
        self.collapsed = !self.collapsed;
        self.save(ctx);
        ctx.request_discard("workspace_panel_visibility");
    }
}

/// Reserve at least 540 points for data when showing both panels. Each panel
/// needs space for its controls and a little room to resize above its minimum.
pub(crate) fn begin(
    ctx: &Context,
    doc: u64,
    ai: bool,
    slot: Option<Slot>,
    needs_review: bool,
) -> Layout {
    let mut view = previous(ctx, doc);
    if slot.is_some() && view.slot != slot {
        view.ai_selected = false;
        view.collapsed = false;
    } else if ai && !view.ai {
        view.ai_selected = true;
        view.collapsed = false;
    }
    if !ai || slot.is_none() {
        view.ai_selected = ai;
    }
    view.ai = ai;
    view.slot = slot;
    view.needs_review = needs_review;
    let width = ctx.available_rect().width();
    let reserve = (width * 0.44).clamp(540.0, 760.0);
    view.panel_cap = (width - reserve) * 0.5;
    view.stacked = ai && slot.is_some() && view.panel_cap < 340.0;
    view.save(ctx);
    ctx.data_mut(|d| d.insert_temp(frame_key(), view));
    view
}

pub(crate) fn end(ctx: &Context) {
    ctx.data_mut(|d| d.remove::<Layout>(frame_key()));
}

pub(super) fn current(ctx: &Context) -> Layout {
    ctx.data(|d| d.get_temp::<Layout>(frame_key()))
        .unwrap_or_default()
}

pub(crate) fn visible(ctx: &Context, doc: u64, ai: bool) -> bool {
    let view = previous(ctx, doc);
    !view.collapsed && (!view.stacked || view.ai_selected == ai)
}

/// A shortcut to a hidden tab should reveal it before acting as a close command.
pub(crate) fn reveal(ctx: &Context, doc: u64, ai: bool) {
    previous(ctx, doc).switch_to(ctx, ai);
}

// The host finishes pending edits and checks validation before focusing the AI composer.
fn request_ai(ctx: &Context, doc: u64) {
    ctx.data_mut(|d| d.insert_temp(key(doc).with("request_ai"), true));
}

pub(crate) fn take_ai_request(ctx: &Context, doc: u64) -> bool {
    ctx.data_mut(|d| {
        d.remove_temp::<bool>(key(doc).with("request_ai"))
            .unwrap_or(false)
    })
}

fn slot_title(slot: Slot) -> &'static str {
    match slot {
        Slot::Files => pick("文件", "Files"),
        Slot::Comments => pick("批注", "Comments"),
        Slot::ChartStudio => pick("图表", "Chart"),
        Slot::ShapeStudio => pick("形状", "Shape"),
        Slot::PivotFields => pick("透视表字段", "Pivot fields"),
        Slot::VersionHistory => pick("版本历史", "History"),
        Slot::Recovery => pick("文档恢复", "Recovery"),
    }
}

/// Keep the card body (including the header and scroll areas) at its original
/// egui ID. Only its rectangle changes when the tabs appear.
pub(super) fn switcher(ui: &mut egui::Ui, view: Layout, rect: &mut Rect) {
    let Some(slot) = view.slot.filter(|_| view.shared()) else {
        return;
    };
    let pal = crate::theme::palette();
    let y = rect.top();
    let strip = Rect::from_min_size(rect.min, Vec2::new(rect.width(), 33.0));
    let tab_w = (strip.width() - 12.0) * 0.5;
    let line = Stroke::new(1.0_f32, pal.chrome_separator());
    ui.painter()
        .line_segment([strip.left_bottom(), strip.right_bottom()], line);
    for (i, ai) in [true, false].into_iter().enumerate() {
        let label = if ai {
            pick("AI 助手", "AI Assistant")
        } else {
            slot_title(slot)
        };
        let active = view.ai_selected == ai;
        let tab = Rect::from_min_size(
            egui::pos2(strip.left() + 6.0 + i as f32 * tab_w, y + 2.0),
            Vec2::new(tab_w, 29.0),
        );
        let resp = ui.interact(tab, key(view.doc).with(("tab", ai)), Sense::click());
        a11y_role(&resp, label, egui::accesskit::Role::Tab, Some(active));
        let hover = anim_hover(ui.ctx(), resp.id.with("hover"), resp.hovered());
        if hover > 0.0 {
            ui.painter()
                .rect_filled(tab.shrink(1.0), 4.0, pal.hover.gamma_multiply(hover));
        }
        let color = if active { pal.accent } else { pal.text_weak };
        let font = medium_in(ui.ctx(), 12.0);
        let text = ui
            .painter()
            .text(tab.center(), Align2::CENTER_CENTER, label, font, color);
        if ai && view.needs_review {
            ui.painter().circle_filled(
                egui::pos2(text.right() + 6.0, text.top() + 3.0),
                3.0,
                pal.warn_fg,
            );
        }
        focus_ring(ui, &resp, tab, 4.0);
        if resp.clicked() && !active {
            if ai {
                request_ai(ui.ctx(), view.doc);
            } else {
                view.switch_to(ui.ctx(), false);
            }
        }
    }
    let t = anim_toggle(
        ui.ctx(),
        key(view.doc).with("tab_indicator"),
        !view.ai_selected,
    );
    let x = strip.left() + 6.0 + (t + 0.5) * tab_w;
    ui.painter().rect_filled(
        Rect::from_center_size(
            egui::pos2(x, strip.bottom() - 1.0),
            Vec2::new(tab_w * 0.6, 2.0),
        ),
        1.0,
        pal.accent,
    );
    rect.min.y = strip.bottom().min(rect.bottom());
}

/// The title strip stays reachable with the ribbon, formula bar or workspace panels hidden.
pub(crate) fn title_toggle(ui: &mut egui::Ui, doc: u64, rect: Rect) {
    let view = previous(ui.ctx(), doc);
    let pal = crate::theme::palette();
    let resp = ui.interact(rect, key(doc).with("collapse"), Sense::click());
    let pending = view.collapsed && view.ai && view.needs_review;
    let label = if pending {
        pick(
            "展开侧栏 · AI 正在等待确认",
            "Restore panels · AI needs confirmation",
        )
    } else if view.collapsed {
        pick("展开侧栏", "Restore panels")
    } else {
        pick("收起侧栏", "Collapse panels")
    };
    a11y_name(&resp, label, true, Some(!view.collapsed));
    let h = anim_hover(ui.ctx(), resp.id.with("hover"), resp.hovered());
    let fg = if view.collapsed {
        pal.accent
    } else {
        lerp_color(pal.text_weak, pal.text, h)
    };
    if h > 0.0 || view.collapsed {
        let fill = if view.collapsed {
            pal.accent_tint
        } else {
            pal.hover_on_page.gamma_multiply(h)
        };
        ui.painter().rect_filled(rect, 5.0, fill);
    }
    let frame = Rect::from_center_size(rect.center(), Vec2::new(15.0, 13.0));
    ui.painter().rect_stroke(
        frame,
        2.0,
        Stroke::new(1.3_f32, fg),
        egui::StrokeKind::Inside,
    );
    let frac = anim_toggle(ui.ctx(), resp.id.with("open"), !view.collapsed);
    let w = 1.0 + 3.0 * frac;
    ui.painter().rect_filled(
        Rect::from_min_max(
            egui::pos2(frame.right() - 2.5 - w, frame.top() + 2.5),
            frame.max - Vec2::splat(2.5),
        ),
        0.7,
        fg,
    );
    focus_ring(ui, &resp, rect, 4.0);
    if pending {
        ui.painter()
            .circle_filled(frame.right_top(), 3.0, pal.warn_fg);
    }
    if resp.on_hover_text(label).clicked() {
        if view.collapsed && view.ai && (view.ai_selected || !view.stacked) {
            request_ai(ui.ctx(), doc);
        } else {
            view.toggle(ui.ctx());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidden_panel_commands_reveal_before_closing_and_ignore_mixed_drops() {
        use crate::doc_io::DocIoHost;
        let env = crate::test_env::TestEnv::new("workspace-panel-commands");
        let ctx = Context::default();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.ai.open = true;
        let doc = app.doc_uid;
        let frame = |app: &crate::SheetApp| {
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(960.0, 600.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    begin(ctx, doc, app.ai.open, app.app.non_ai_sidebar(), false);
                    end(ctx);
                },
            );
        };
        app.open_non_ai_sidebar(Slot::Comments);
        frame(&app);
        assert!(!visible(&ctx, doc, true));
        app.toggle_ai_from_ui(&ctx);
        assert!(app.ai.open && app.ai.request_input_focus && visible(&ctx, doc, true));
        app.ribbon_action("CommentsPanel", &ctx);
        assert_eq!(previous(&ctx, doc).visible_slot(), Some(Slot::Comments));
        app.ribbon_action("ToggleFileTree", &ctx);
        frame(&app);
        app.toggle_ai_from_ui(&ctx);
        assert!(!visible(&ctx, doc, false));
        app.ribbon_action("ToggleFileTree", &ctx);
        assert_eq!(previous(&ctx, doc).visible_slot(), Some(Slot::Files));
        let folder = env.path("folder");
        std::fs::create_dir_all(&folder).unwrap();
        assert!(!app.try_drop_dirs_to_ai(&ctx, vec![folder.clone()], false));
        assert!(app.ai.sandbox_mounts.is_empty());
        assert!(app.try_drop_dirs_to_ai(&ctx, vec![folder.clone()], true));
        assert_eq!(app.ai.sandbox_mounts, vec![folder]);
        assert!(visible(&ctx, doc, true));
    }

    #[test]
    fn short_window_ai_confirmation_preserves_draft_and_can_cancel() {
        use crate::ai_agent::{AiExecutionMode, PendingTurboConfirm};
        let _env = crate::test_env::TestEnv::new("workspace-panel-review");
        let ctx = Context::default();
        crate::install_fonts(&ctx);
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.open_non_ai_sidebar(Slot::Comments);
        app.ai.draft = "未发送的草稿".into();
        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(760.0, 420.0));
        let draw = |app: &mut crate::SheetApp, events| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    let _ =
                        crate::frame_pipeline::update_phase3_top_chrome_and_formula_bar(app, ctx);
                    crate::frame_pipeline::update_phase4_status_bar_and_sidebars(app, ctx);
                },
            )
        };
        let _ = draw(&mut app, vec![]);
        app.toggle_ai_from_ui(&ctx);
        for (lang, cancel, confirm) in [
            (crate::i18n::AppLang::ZhCn, "取消", "确认跳过"),
            (crate::i18n::AppLang::EnUs, "Cancel", "Skip prompts"),
        ] {
            crate::i18n::sync_current_lang(lang);
            app.ai.pending_turbo_confirm = Some(PendingTurboConfirm::Composer);
            for _ in 0..4 {
                let _ = draw(&mut app, vec![]);
            }
            let out = draw(&mut app, vec![]);
            let button = |label: &str| {
                out.shapes
                    .iter()
                    .find_map(|s| {
                        let egui::Shape::Text(t) = &s.shape else {
                            return None;
                        };
                        if t.galley.text() != label {
                            return None;
                        }
                        let bounds = t.visual_bounding_rect();
                        assert!(
                            screen.contains_rect(bounds) && s.clip_rect.contains_rect(bounds),
                            "{label} {bounds:?} clip {:?}",
                            s.clip_rect
                        );
                        Some(bounds.center())
                    })
                    .unwrap_or_else(|| panic!("missing {label}"))
            };
            let pos = button(cancel);
            assert_ne!(button(confirm), pos);
            for pressed in [true, false] {
                let _ = draw(
                    &mut app,
                    vec![
                        egui::Event::PointerMoved(pos),
                        egui::Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: Default::default(),
                        },
                    ],
                );
            }
            assert!(app.ai.pending_turbo_confirm.is_none());
            assert_eq!(app.ai.cfg.execution_mode, AiExecutionMode::Confirm);
            assert_eq!(app.ai.draft, "未发送的草稿");
        }
        crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
    }

    #[test]
    fn narrow_panel_switch_and_collapse_keep_drafts_and_wide_grid() {
        let _env = crate::test_env::TestEnv::new("workspace-panel-switch");
        let ctx = Context::default();
        crate::install_fonts(&ctx);
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.ai.open = true;
        app.ai.draft = "按日期分组".into();
        app.open_non_ai_sidebar(Slot::Comments);
        app.comments_panel.query = "待核对".into();
        let doc = app.doc_uid;
        let draw = |app: &mut crate::SheetApp, width: f32, events| {
            let mut grid = 0.0;
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(width, 720.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    app.draw_wps_title_bar(ctx);
                    crate::frame_pipeline::update_phase4_status_bar_and_sidebars(app, ctx);
                    grid = ctx.available_rect().width();
                },
            );
            grid
        };
        let click = |app: &mut crate::SheetApp, id| {
            draw(app, 960.0, vec![]);
            // Read the last completed layout after the viewport resize.
            draw(app, 960.0, vec![]);
            let pos = ctx.read_response(id).expect("visible switch").rect.center();
            let button = |pressed| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Default::default(),
            };
            draw(
                app,
                960.0,
                vec![egui::Event::PointerMoved(pos), button(true)],
            );
            draw(app, 960.0, vec![button(false)]);
            draw(app, 960.0, vec![])
        };

        assert!(draw(&mut app, 960.0, vec![]) >= 528.0);
        assert_eq!(previous(&ctx, doc).visible_slot(), Some(Slot::Comments));
        assert!(app.ai.ai_panel_rect.is_none());
        click(&mut app, key(doc).with(("tab", true)));
        assert!(app.ai.ai_panel_rect.is_some());
        assert!(previous(&ctx, doc).visible_slot().is_none());
        assert_eq!(click(&mut app, key(doc).with("collapse")), 960.0);
        assert!(app.ai.ai_panel_rect.is_none());
        assert!(!visible(&ctx, doc, true));
        assert!(visible(&ctx, doc + 1, true));
        click(&mut app, key(doc).with("collapse"));
        assert!(app.ai.ai_panel_rect.is_some());
        assert!(draw(&mut app, 1440.0, vec![]) >= 633.0);
        assert_eq!(previous(&ctx, doc).visible_slot(), Some(Slot::Comments));
        assert!(app.ai.ai_panel_rect.is_some());
        assert!(draw(&mut app, 760.0, vec![]) >= 418.0);
        assert!(previous(&ctx, doc).show_ai());
        click(&mut app, key(doc).with(("tab", false)));
        assert!(
            app.ai.ai_panel_rect.is_none(),
            "after comments click: {:?}",
            previous(&ctx, doc)
        );
        assert_eq!(app.app.non_ai_sidebar(), Some(Slot::Comments));
        assert!(app.ai.open);
        assert_eq!(app.ai.draft, "按日期分组");
        assert_eq!(app.comments_panel.query, "待核对");
    }
}
