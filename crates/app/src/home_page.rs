//! 启动主页（开始页）独立窄接口 UI 模块（M2-3a）。
//!
//! 遵循 `HomePageCtx<'_> -> Vec<HomePageAction>` 动作返回模式：
//! - 仅读取窗口状态、搜索词、最近打开缓存与缩略图缓存；
//! - 所有打开文档、模板新建、最近记录固定/移除/清理与面板跳转均通过 [`HomePageAction`] 返回给调用方派发；
//! - 本模块生产代码对顶层应用结构体完全不可见（0 反向耦合）。

use std::collections::HashMap;
use std::path::PathBuf;

use eframe::egui::{self, Align2, Color32, FontId, Rect, Sense, Stroke, Vec2};

use crate::ui_icons::{self, Icon};
use crate::{HomeRecentEntry, paint_fitted_label, templates, theme, ui_kit, update};

pub(crate) enum HomePageAction {
    OpenAbout,
    OpenOptions,
    OpenBackupCenter,
    TogglePin(PathBuf),
    RemoveRecent(PathBuf),
    PruneMissingRecent,
    OpenAiFromHome,
    OpenMembersFromHome,
    ReturnToWorkbook,
    OpenRecent(PathBuf),
    CreateFromTemplate(usize),
    OpenDialog,
}

pub(crate) struct HomePageCtx<'a> {
    pub(crate) has_open_workbook: bool,
    pub(crate) modal_blocking_escape: bool,
    pub(crate) crash_draft_count: usize,
    pub(crate) home_query: &'a mut String,
    pub(crate) recent_entries: &'a [HomeRecentEntry],
    pub(crate) home_thumbs: &'a mut HashMap<PathBuf, Option<egui::TextureHandle>>,
}

pub(crate) fn home_rail_width(window_width: f32) -> f32 {
    if window_width < 640.0 {
        52.0
    } else if window_width <= 960.0 {
        152.0
    } else {
        224.0
    }
}

/// 首页：通顶侧栏 + 四宫格快捷入口卡片 + 自适应全高「最近打开」列表。
pub(crate) fn show_home_page(ui: &mut egui::Ui, ctx: &mut HomePageCtx<'_>) -> Vec<HomePageAction> {
    let rect = ui.max_rect();
    // At very high OS scaling, even the compact layout needs vertical scrolling.
    if rect.height() < 320.0 {
        egui::ScrollArea::vertical()
            .id_salt("home_page_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let (page, _) =
                    ui.allocate_exact_size(Vec2::new(ui.available_width(), 320.0), Sense::hover());
                draw_home_page(ui, page, ctx)
            })
            .inner
    } else {
        draw_home_page(ui, rect, ctx)
    }
}

fn draw_home_page(
    ui: &mut egui::Ui,
    rect: Rect,
    ctx: &mut HomePageCtx<'_>,
) -> Vec<HomePageAction> {
    let p = ui.painter().clone();
    let pal = theme::palette();
    let mica_active = crate::wps_chrome::title_bar_mica_active_opt(ui.ctx())
        .unwrap_or_else(crate::win_chrome::is_mica_active);
    let rail_w = home_rail_width(rect.width());
    let mini_rail = rail_w < 100.0;
    let rail = Rect::from_min_max(rect.min, egui::pos2(rect.left() + rail_w, rect.bottom()));
    let main = Rect::from_min_max(egui::pos2(rail.right(), rect.top()), rect.max);

    // 主区不透明铺底，左侧导航栏在 Win11 Mica 激活时使用半透明云母材质底色以透出桌面材质。
    p.rect_filled(main, 0.0, pal.page_bg);
    p.rect_filled(rail, 0.0, pal.rail_bg_mica(mica_active));
    let mut open_wanted: Option<PathBuf> = None;
    let mut pin_wanted: Option<PathBuf> = None;
    let mut remove_wanted: Option<PathBuf> = None;
    let mut prune_wanted = false;
    let mut new_blank = false;
    let mut pick = false;
    let mut return_to_wb = false;
    let mut new_template: Option<usize> = None;
    let mut open_about = false;
    let mut open_options = false;
    let mut open_backup_center = false;

    let view_id = egui::Id::new("home_page_view_mode");
    let mut view_mode: u8 = ui.ctx().data(|d| d.get_temp::<u8>(view_id).unwrap_or(0));

    if ctx.home_query.is_empty() {
        if let Ok(q) = std::env::var("SC_HOME_QUERY") {
            if !q.is_empty() {
                *ctx.home_query = q;
            }
        }
    }
    if !ctx.modal_blocking_escape && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
        if view_mode == 1 {
            view_mode = 0;
        } else if ctx.has_open_workbook && ctx.home_query.is_empty() {
            return_to_wb = true;
        }
    }

    // ---------------- 左栏与标题栏共用宽度与底色 ----------------
    p.rect_filled(
        Rect::from_min_max(
            egui::pos2(rail.right() - 1.0, rail.top()),
            egui::pos2(rail.right(), rail.bottom()),
        ),
        0.0,
        pal.card_border,
    );
    let items = [
        (crate::i18n::pick("主页", "Home"), 0usize),
        (crate::i18n::pick("AI 助手", "AI Assistant"), 3),
        (crate::i18n::pick("局域网协作", "LAN Collab"), 4),
        (crate::i18n::pick("模板库", "Templates"), 5),
        (crate::i18n::pick("备份中心", "Backup Center"), 6),
    ];
    let mut open_ai_from_home = false;
    let mut open_members_from_home = false;
    let mut y = rail.top() + 14.0;
    let is_hc = pal.theme == theme::AppTheme::HighContrast;
    let rail_pad = if mini_rail { 8.0 } else { 12.0 };
    let (selected_fill, selected_ink) = if is_hc {
        (pal.text, pal.page_bg)
    } else {
        (pal.page_bg, pal.text)
    };
    let rail_hover = if is_hc {
        pal.hover_on_page
    } else {
        ui_kit::lerp_color(pal.title_bg, pal.page_bg, 0.55)
    };
    for (label, kind) in items {
        let row = Rect::from_min_size(
            egui::pos2(rail.left() + rail_pad, y),
            Vec2::new(rail_w - rail_pad * 2.0, 38.0),
        );
        let r = ui.interact(row, egui::Id::new(("home_nav", kind)), Sense::click());
        let active = (kind == 0 && view_mode == 0) || (kind == 5 && view_mode == 1);
        ui_kit::a11y_name(&r, label, true, Some(active));
        let nav_hov = ui_kit::anim_hover(ui.ctx(), r.id.with("hov"), !active && r.hovered());
        if active {
            p.rect_filled(row, 8.0, selected_fill);
            if !mini_rail {
                p.rect_filled(
                    Rect::from_min_max(
                        egui::pos2(row.left() + 2.0, row.top() + 8.0),
                        egui::pos2(row.left() + 5.0, row.bottom() - 8.0),
                    ),
                    1.5,
                    if is_hc { pal.page_bg } else { pal.accent },
                );
            }
        } else {
            let bg = ui_kit::lerp_color(Color32::TRANSPARENT, rail_hover, nav_hov);
            if bg != Color32::TRANSPARENT {
                p.rect_filled(row, 8.0, bg);
            }
        }
        if r.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        let ir = Rect::from_min_size(
            egui::pos2(
                if mini_rail {
                    row.center().x - 8.0
                } else {
                    row.left() + 14.0
                },
                row.center().y - 8.0,
            ),
            Vec2::splat(16.0),
        );
        let ic_col = if active {
            if is_hc { selected_ink } else { pal.accent }
        } else {
            ui_kit::lerp_color(pal.text_weak, pal.text, nav_hov)
        };
        match kind {
            3 => ui_icons::draw_mono(&p, ir, Icon::AiSparkle, ic_col),
            4 => ui_icons::draw_mono(&p, ir, Icon::Share, ic_col),
            5 => ui_icons::draw_mono(&p, ir, Icon::Table, ic_col),
            6 => ui_icons::draw_mono(&p, ir, Icon::Revision, ic_col),
            _ => ui_icons::draw_mono(&p, ir, Icon::Home, ic_col),
        }
        if mini_rail {
            if kind == 6 && ctx.crash_draft_count > 0 {
                p.circle_filled(
                    egui::pos2(row.right() - 6.0, row.top() + 8.0),
                    4.0,
                    pal.warn_fg,
                );
            }
            r.clone().on_hover_text(label);
        } else if active {
            ui_kit::paint_medium(
                &p,
                egui::pos2(row.left() + 38.0, row.center().y),
                Align2::LEFT_CENTER,
                label,
                12.0,
                selected_ink,
            );
        } else {
            p.text(
                egui::pos2(row.left() + 38.0, row.center().y),
                Align2::LEFT_CENTER,
                label,
                FontId::proportional(12.0),
                pal.text,
            );
            if kind == 6 && ctx.crash_draft_count > 0 {
                let badge = ctx.crash_draft_count.to_string();
                let bw = (badge.len() as f32 * 7.0 + 10.0).max(20.0);
                let br = Rect::from_center_size(
                    egui::pos2(row.right() - bw * 0.5 - 8.0, row.center().y),
                    Vec2::new(bw, 18.0),
                );
                p.rect_filled(br, 9.0, pal.warn_bg);
                p.text(
                    br.center(),
                    Align2::CENTER_CENTER,
                    badge,
                    FontId::proportional(10.5),
                    pal.warn_fg,
                );
            }
        }
        ui_kit::tab_focus_ring(ui, &r, row, 8.0, active);
        if r.clicked() {
            match kind {
                0 => view_mode = 0,
                3 => open_ai_from_home = true,
                4 => open_members_from_home = true,
                5 => view_mode = 1,
                6 => open_backup_center = true,
                _ => {}
            }
        }
        y += 42.0;
    }
    if ctx.has_open_workbook {
        y += 6.0;
        p.line_segment(
            [
                egui::pos2(rail.left() + 16.0, y),
                egui::pos2(rail.right() - 16.0, y),
            ],
            Stroke::new(1.0_f32, pal.chrome_separator()),
        );
        y += 12.0;
        let back_card = Rect::from_min_size(
            egui::pos2(rail.left() + rail_pad, y),
            Vec2::new(rail_w - rail_pad * 2.0, 38.0),
        );
        let rb = ui.interact(back_card, egui::Id::new("home_nav_return"), Sense::click());
        let rb_hov = ui_kit::anim_hover(ui.ctx(), rb.id.with("hov"), rb.hovered());
        p.rect(
            back_card,
            8.0,
            ui_kit::lerp_color(pal.card_bg, pal.accent_tint, rb_hov),
            Stroke::new(1.0_f32, ui_kit::lerp_color(pal.card_border, pal.accent, rb_hov)),
            egui::StrokeKind::Inside,
        );
        if rb.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        let ret_lbl = crate::i18n::pick("返回当前表格", "Back to Workbook");
        ui_kit::a11y_name(&rb, ret_lbl, true, None);
        ui_icons::draw_mono(
            &p,
            Rect::from_center_size(
                egui::pos2(
                    if mini_rail {
                        back_card.center().x
                    } else {
                        back_card.left() + 18.0
                    },
                    back_card.center().y,
                ),
                Vec2::splat(16.0),
            ),
            Icon::Sheet,
            pal.accent,
        );
        if mini_rail {
            rb.clone().on_hover_text(ret_lbl);
        } else {
            ui_kit::paint_medium(
                &p,
                back_card.left_center() + Vec2::new(34.0, 0.0),
                Align2::LEFT_CENTER,
                ret_lbl,
                12.0,
                pal.accent,
            );
        }
        ui_kit::focus_ring(ui, &rb, back_card, 8.0);
        if rb.clicked() {
            return_to_wb = true;
        }
        y += 42.0;
    }
    // 左栏底部功能区：设置入口 + 关于版本卡片（固定沉底、留白舒展）
    let foot_card = Rect::from_min_size(
        egui::pos2(rail.left() + rail_pad, rail.bottom() - 52.0),
        Vec2::new(rail_w - rail_pad * 2.0, 38.0),
    );
    let settings_row = Rect::from_min_size(
        egui::pos2(rail.left() + rail_pad, foot_card.top() - 44.0),
        Vec2::new(rail_w - rail_pad * 2.0, 36.0),
    );
    if settings_row.top() >= y + 14.0 {
        let sep_y = settings_row.top() - 8.0;
        p.line_segment(
            [
                egui::pos2(rail.left() + 16.0, sep_y),
                egui::pos2(rail.right() - 16.0, sep_y),
            ],
            Stroke::new(1.0_f32, pal.chrome_separator()),
        );
    }
    let rs = ui.interact(settings_row, egui::Id::new("home_nav_settings"), Sense::click());
    let settings_lbl = crate::i18n::pick("设置", "Settings");
    ui_kit::a11y_name(&rs, settings_lbl, true, None);
    let rs_hov = ui_kit::anim_hover(ui.ctx(), rs.id.with("hov"), rs.hovered());
    let rs_bg = ui_kit::lerp_color(Color32::TRANSPARENT, rail_hover, rs_hov);
    if rs_bg != Color32::TRANSPARENT {
        p.rect_filled(settings_row, 8.0, rs_bg);
    }
    if rs.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let settings_ir = Rect::from_min_size(
        egui::pos2(
            if mini_rail {
                settings_row.center().x - 8.0
            } else {
                settings_row.left() + 14.0
            },
            settings_row.center().y - 8.0,
        ),
        Vec2::splat(16.0),
    );
    ui_icons::draw_mono(
        &p,
        settings_ir,
        Icon::PivotOptions,
        ui_kit::lerp_color(pal.text_weak, pal.text, rs_hov),
    );
    if mini_rail {
        rs.clone().on_hover_text(settings_lbl);
    } else {
        p.text(
            egui::pos2(settings_row.left() + 38.0, settings_row.center().y),
            Align2::LEFT_CENTER,
            settings_lbl,
            FontId::proportional(12.0),
            pal.text,
        );
    }
    ui_kit::focus_ring(ui, &rs, settings_row, 8.0);
    if rs.clicked() {
        open_options = true;
    }

    let rf = ui.interact(foot_card, egui::Id::new("home_rail_about"), Sense::click());
    let rf_hov = ui_kit::anim_hover(ui.ctx(), rf.id.with("hov"), rf.hovered());
    p.rect(
        foot_card,
        8.0,
        ui_kit::lerp_color(pal.page_bg, pal.card_bg, rf_hov),
        Stroke::new(1.0_f32, pal.chrome_separator()),
        egui::StrokeKind::Inside,
    );
    if rf.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    ui_kit::draw_brand_logo(
        &p,
        Rect::from_center_size(
            egui::pos2(
                if mini_rail {
                    foot_card.center().x
                } else {
                    foot_card.left() + 20.0
                },
                foot_card.center().y,
            ),
            Vec2::splat(18.0),
        ),
    );
    let version = format!("{} v{}", update::APP_NAME, update::VERSION);
    ui_kit::a11y_name(&rf, crate::i18n::pick("关于 CELLAN", "About CELLAN"), true, None);
    if mini_rail {
        rf.clone().on_hover_text(&version);
    } else {
        ui_kit::paint_medium(
            &p,
            foot_card.left_center() + Vec2::new(36.0, 0.0),
            Align2::LEFT_CENTER,
            &version,
            12.0,
            pal.text,
        );
    }
    ui_kit::focus_ring(ui, &rf, foot_card, 8.0);
    if rf.clicked() {
        open_about = true;
    }

    // ---------------- 主区 ----------------
    let margin = if main.width() < 760.0 || main.height() < 500.0 {
        16.0
    } else {
        32.0
    };
    let content_w = (main.width() - 2.0 * margin).clamp(1.0, 1360.0);
    let left = main.center().x - content_w * 0.5;
    let top = main.top() + margin;

    if view_mode == 1 {
        let gallery_rect = Rect::from_min_max(
            egui::pos2(left, top),
            egui::pos2(left + content_w, (rect.bottom() - margin).max(top + 80.0)),
        );
        if let Some(ti) = draw_home_templates_gallery(ui, gallery_rect, pal, &mut view_mode) {
            new_template = Some(ti);
            view_mode = 0;
        }
    } else {
    let query = ctx.home_query.trim().to_lowercase();
    let filtered: Vec<&HomeRecentEntry> = ctx
        .recent_entries
        .iter()
        .filter(|ent| query.is_empty() || ent.lower_haystack.contains(&query))
        .collect();
    let list_w = content_w;
    let compact_cards = content_w < 760.0 || main.height() < 540.0;
    let cols = if content_w < 520.0 { 2 } else { 4 };
    let gap = if compact_cards { 8.0 } else { 16.0 };
    let card_w = (content_w - (cols - 1) as f32 * gap) / cols as f32;
    let card_h = if compact_cards { 40.0 } else { 132.0 };
    let cards_h = if cols == 4 { card_h } else { card_h * 2.0 + gap };

    p.text(
        egui::pos2(left, top + 18.0),
        Align2::LEFT_CENTER,
        crate::i18n::pick("开始使用", "Get Started"),
        ui_kit::ui_bold_in(ui.ctx(), 20.0),
        pal.text,
    );
    let cards_top = top + 44.0;
    let quick_cards: [(usize, &str); 4] = [
        (0, crate::i18n::pick("空白工作簿", "Blank Workbook")),
        (1, crate::i18n::pick("打开本地文件", "Open Local File")),
        (2, crate::i18n::pick("AI 助手", "AI Assistant")),
        (3, crate::i18n::pick("局域网协作", "LAN Collaborate")),
    ];
    for (i, (kind, title)) in quick_cards.iter().enumerate() {
        let (cx, cy) = (i % cols, i / cols);
        let card = Rect::from_min_size(
            egui::pos2(
                left + cx as f32 * (card_w + gap),
                cards_top + cy as f32 * (card_h + gap),
            ),
            Vec2::new(card_w, card_h),
        );
        let id = if *kind == 0 {
            egui::Id::new(("home_tpl", 0usize))
        } else {
            egui::Id::new(("home_quick", *kind))
        };
        let r = ui.interact(card, id, Sense::click());
        if r.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        ui_kit::a11y_name(&r, title, true, None);
        let card_hov = ui_kit::anim_toggle(ui.ctx(), id.with("card_hov"), r.hovered());
        if compact_cards {
            let icon = [Icon::NewFile, Icon::Open, Icon::AiSparkle, Icon::Share][*kind];
            let (badge_bg, badge_ink) = quick_card_compact_accent(pal, *kind);
            p.rect(
                card,
                6.0,
                ui_kit::lerp_color(pal.card_bg, pal.hover, card_hov),
                Stroke::new(1.0_f32, ui_kit::lerp_color(pal.card_border, badge_ink, card_hov)),
                egui::StrokeKind::Inside,
            );
            let badge_r = Rect::from_center_size(
                card.left_center() + Vec2::new(19.0, 0.0),
                Vec2::splat(24.0),
            );
            p.rect_filled(badge_r, 5.0, badge_bg);
            ui_icons::draw_mono(
                &p,
                Rect::from_center_size(badge_r.center(), Vec2::splat(14.0)),
                icon,
                badge_ink,
            );
            let label = Rect::from_min_max(
                card.min + Vec2::new(36.0, 0.0),
                card.max - Vec2::new(6.0, 0.0),
            );
            paint_fitted_label(&p, label, title, ui_kit::medium_in(ui.ctx(), 12.0), pal.text);
        } else {
            paint_home_quick_card(&p, *kind, card, title, card_hov);
        }
        ui_kit::focus_ring(ui, &r, card, 6.0);
        if r.clicked() {
            match *kind {
                0 => new_template = Some(0),
                1 => pick = true,
                2 => open_ai_from_home = true,
                3 => open_members_from_home = true,
                _ => {}
            }
        }
    }

    // ---------------- 最近打开（自适应占满页面下方剩余高度，支持滚轮浏览全部记录） ----------------
    let cards_bottom = cards_top + cards_h;
    let list_top = cards_bottom + if compact_cards { 12.0 } else { 20.0 };
    let list_bottom = (rect.bottom() - margin).max(list_top + 80.0);
    let table_card_h = list_bottom - list_top;

    let list_card = Rect::from_min_size(
        egui::pos2(left, list_top),
        Vec2::new(list_w, table_card_h),
    );
    paint_home_card_shadow(&p, pal, list_card, 10.0, 0.0);
    p.rect(
        list_card,
        10.0,
        pal.card_bg,
        Stroke::new(1.0_f32, pal.card_border),
        egui::StrokeKind::Inside,
    );

    // 卡片一体化工具栏顶头（48px）
    let tb_r = Rect::from_min_size(
        egui::pos2(list_card.left() + 1.0, list_card.top() + 1.0),
        Vec2::new(list_card.width() - 2.0, 47.0),
    );
    let rec_title = crate::i18n::pick("最近打开", "Recent");
    let rec_font = ui_kit::medium_in(ui.ctx(), 14.0);
    let rec_w = p
        .layout_no_wrap(rec_title.to_string(), rec_font.clone(), Color32::PLACEHOLDER)
        .size()
        .x;
    p.text(
        egui::pos2(list_card.left() + 18.0, tb_r.center().y),
        Align2::LEFT_CENTER,
        rec_title,
        rec_font,
        pal.text,
    );
    let cnt_str = format!("{}", filtered.len());
    let cnt_w = (cnt_str.len() as f32 * 7.0 + 14.0).max(24.0);
    let cnt_pill = Rect::from_min_size(
        egui::pos2(list_card.left() + 26.0 + rec_w, tb_r.center().y - 9.5),
        Vec2::new(cnt_w, 19.0),
    );
    p.rect_filled(cnt_pill, 9.5, pal.hover);
    p.text(
        cnt_pill.center(),
        Align2::CENTER_CENTER,
        cnt_str,
        ui_kit::medium_in(ui.ctx(), 11.0),
        pal.text_weak,
    );
    let prune_w = if crate::i18n::is_en() { 88.0 } else { 66.0 };
    if !filtered.is_empty() && list_w >= 460.0 {
        let pr_lbl = crate::i18n::pick("清理失效", "Clean Missing");
        let pr_r = Rect::from_min_size(
            egui::pos2(cnt_pill.right() + 10.0, tb_r.center().y - 11.0),
            Vec2::new(prune_w, 22.0),
        );
        let pr_resp = ui.interact(pr_r, egui::Id::new("home_prune_recent"), Sense::click());
        ui_kit::a11y_name(&pr_resp, pr_lbl, true, None);
        ui_kit::focus_ring(ui, &pr_resp, pr_r, 4.0);
        let pr_hov = ui_kit::anim_hover(ui.ctx(), pr_resp.id.with("hov"), pr_resp.hovered());
        let pr_bg = ui_kit::lerp_color(Color32::TRANSPARENT, pal.hover, pr_hov);
        if pr_bg != Color32::TRANSPARENT {
            p.rect_filled(pr_r, 4.0, pr_bg);
        }
        if pr_resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        p.text(
            pr_r.center(),
            Align2::CENTER_CENTER,
            pr_lbl,
            FontId::proportional(11.0),
            ui_kit::lerp_color(pal.text_weak, pal.text, pr_hov),
        );
        if pr_resp
            .on_hover_text(crate::i18n::pick(
                "移除已不存在的本地文件记录（网络共享盘路径不会被自动删除）",
                "Remove missing local file entries (network share paths are preserved)",
            ))
            .clicked()
        {
            prune_wanted = true;
        }
    }
    p.line_segment(
        [
            egui::pos2(list_card.left() + 1.0, list_card.top() + 48.0),
            egui::pos2(list_card.right() - 1.0, list_card.top() + 48.0),
        ],
        Stroke::new(1.0_f32, pal.card_border),
    );

    if list_w >= 320.0 {
        let tools_end = cnt_pill.right()
            + if !filtered.is_empty() && list_w >= 460.0 {
                prune_w + 22.0
            } else {
                12.0
            };
        let sw = (list_card.right() - 14.0 - tools_end).clamp(1.0, 260.0);
        let sb = Rect::from_min_size(
            egui::pos2(list_card.right() - 14.0 - sw, tb_r.center().y - 15.0),
            Vec2::new(sw, 30.0),
        );
        p.rect(
            sb,
            6.0,
            pal.header_bg,
            Stroke::new(1.0_f32, pal.card_border),
            egui::StrokeKind::Inside,
        );
        ui_icons::draw_excel(
            &p,
            Rect::from_min_size(
                egui::pos2(sb.left() + 9.0, sb.center().y - 7.0),
                Vec2::splat(14.0),
            ),
            Icon::Find,
            pal.text_weak,
            true,
        );
        let te_right = if ctx.home_query.is_empty() {
            sb.right() - 8.0
        } else {
            sb.right() - 28.0
        };
        let te_rect = Rect::from_min_max(
            egui::pos2(sb.left() + 26.0, sb.top() + 2.0),
            egui::pos2(te_right, sb.bottom() - 2.0),
        );
        let te_resp = ui
            .scope_builder(
                egui::UiBuilder::new()
                    .max_rect(te_rect)
                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
                |ui| {
                    let hint = egui::RichText::new(crate::i18n::pick(
                        "搜索文件名或目录…",
                        "Search file name or folder…",
                    ))
                    .size(12.0)
                    .color(pal.text_weak);
                    ui_kit::singleline_edit(ui, ctx.home_query, |te| {
                        te.frame(false)
                            .margin(egui::Margin::symmetric(0, 4))
                            .desired_width(te_rect.width().max(1.0))
                            .font(FontId::proportional(12.0))
                            .hint_text(hint)
                    })
                },
            )
            .inner;
        if te_resp.has_focus() {
            p.rect_stroke(
                sb,
                6.0,
                Stroke::new(1.5_f32, pal.accent),
                egui::StrokeKind::Inside,
            );
        }
        if !ctx.home_query.is_empty() {
            let xr = Rect::from_center_size(
                egui::pos2(sb.right() - 15.0, sb.center().y),
                Vec2::splat(18.0),
            );
            let x = ui.interact(xr, egui::Id::new("home_search_clear"), Sense::click());
            ui_kit::a11y_name(&x, crate::i18n::pick("清除搜索", "Clear search"), true, None);
            ui_kit::focus_ring(ui, &x, xr, 4.0);
            let x_hov = ui_kit::anim_hover(ui.ctx(), x.id.with("hov"), x.hovered());
            let x_bg = ui_kit::lerp_color(Color32::TRANSPARENT, pal.pressed, x_hov);
            if x_bg != Color32::TRANSPARENT {
                p.rect_filled(xr, 4.0, x_bg);
            }
            if x.hovered() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            ui_icons::draw_mono(
                &p,
                Rect::from_center_size(xr.center(), Vec2::splat(12.0)),
                Icon::Close,
                ui_kit::lerp_color(pal.text_weak, pal.text, x_hov),
            );
            if x.clicked() {
                ctx.home_query.clear();
            }
        }
        if !ctx.home_query.is_empty()
            && !ctx.modal_blocking_escape
            && ui.input(|i| i.key_pressed(egui::Key::Escape))
        {
            ctx.home_query.clear();
        }
    }

    let content_area = Rect::from_min_max(
        egui::pos2(list_card.left() + 1.0, list_card.top() + 48.0),
        egui::pos2(list_card.right() - 1.0, list_card.bottom() - 1.0),
    );
    if filtered.is_empty() {
        let ep = p.with_clip_rect(content_area.intersect(p.clip_rect()));
        let show_icon = content_area.height() >= 146.0;
        let cy = content_area.center().y - if show_icon { 36.0 } else { 32.0 };
        if show_icon {
            let icon_bg = Rect::from_center_size(
                egui::pos2(content_area.center().x, cy),
                Vec2::splat(52.0),
            );
            ep.rect_filled(icon_bg, 12.0, pal.hover);
            ui_icons::draw_mono(
                &ep,
                Rect::from_center_size(icon_bg.center(), Vec2::splat(24.0)),
                Icon::Open,
                pal.text_weak,
            );
        }
        let title = if query.is_empty() {
            crate::i18n::pick("还没有最近打开的文件", "No recent workbooks yet")
        } else {
            crate::i18n::pick("没有匹配的文件", "No matching files")
        };
        ui_kit::paint_medium(
            &ep,
            egui::pos2(content_area.center().x, cy + if show_icon { 44.0 } else { 12.0 }),
            Align2::CENTER_CENTER,
            title,
            14.0,
            pal.text,
        );
        let show_tpl_btn = query.is_empty() && content_area.width() >= 280.0;
        let btn_y = cy + if show_icon { 84.0 } else { 50.0 };
        let eb = Rect::from_center_size(
            egui::pos2(
                content_area.center().x - if show_tpl_btn { 60.0 } else { 0.0 },
                btn_y,
            ),
            Vec2::new(112.0, 32.0),
        );
        let re = ui.interact(eb.intersect(content_area), egui::Id::new("home_empty_new"), Sense::click());
        let re_hov = ui_kit::anim_hover(ui.ctx(), re.id.with("hov"), re.hovered());
        ep.rect_filled(
            eb,
            6.0,
            ui_kit::lerp_color(pal.accent, pal.accent_hover, re_hov),
        );
        if re.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        let label = if query.is_empty() {
            crate::i18n::pick("新建工作簿", "New Workbook")
        } else {
            crate::i18n::pick("清除搜索", "Clear Search")
        };
        ui_kit::paint_medium(
            &ep,
            eb.center(),
            Align2::CENTER_CENTER,
            label,
            12.0,
            pal.on_accent(),
        );
        ui_kit::a11y_name(&re, label, true, None);
        ui_kit::focus_ring(ui, &re, eb, 6.0);
        if re.clicked() {
            if query.is_empty() {
                new_blank = true;
            } else {
                ctx.home_query.clear();
            }
        }
        if show_tpl_btn {
            let tb = Rect::from_center_size(
                egui::pos2(content_area.center().x + 60.0, btn_y),
                Vec2::new(104.0, 32.0),
            );
            let rt = ui.interact(
                tb.intersect(content_area),
                egui::Id::new("home_empty_templates"),
                Sense::click(),
            );
            let rt_hov = ui_kit::anim_hover(ui.ctx(), rt.id.with("hov"), rt.hovered());
            ep.rect(
                tb,
                6.0,
                ui_kit::lerp_color(pal.card_bg, pal.hover, rt_hov),
                Stroke::new(
                    1.0_f32,
                    ui_kit::lerp_color(pal.card_border, pal.accent, rt_hov),
                ),
                egui::StrokeKind::Inside,
            );
            if rt.hovered() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            let tpl_lbl = crate::i18n::pick("模板库", "Templates");
            ui_kit::paint_medium(&ep, tb.center(), Align2::CENTER_CENTER, tpl_lbl, 12.0, pal.text);
            ui_kit::a11y_name(&rt, tpl_lbl, true, None);
            ui_kit::focus_ring(ui, &rt, tb, 6.0);
            if rt.clicked() {
                view_mode = 1;
            }
        }
    } else {
        // 列头栏（30px）
        let head_r = Rect::from_min_size(
            egui::pos2(list_card.left() + 1.0, list_card.top() + 48.5),
            Vec2::new(list_card.width() - 2.0, 29.5),
        );
        p.rect_filled(head_r, 0.0, pal.header_bg);
        p.line_segment(
            [
                egui::pos2(list_card.left() + 1.0, head_r.bottom()),
                egui::pos2(list_card.right() - 1.0, head_r.bottom()),
            ],
            Stroke::new(1.0_f32, pal.card_border),
        );
        let show_dir_col = list_w >= 460.0;
        let show_size_col = list_w >= 580.0;
        let dir_col_x = list_card.left() + (list_w * 0.42).max(216.0);
        let size_col_x = list_card.right() - 184.0;
        p.text(
            egui::pos2(list_card.left() + 18.0, head_r.center().y),
            Align2::LEFT_CENTER,
            crate::i18n::pick("文件名称", "Name"),
            FontId::proportional(11.0),
            pal.text_weak,
        );
        if show_dir_col {
            p.text(
                egui::pos2(dir_col_x, head_r.center().y),
                Align2::LEFT_CENTER,
                crate::i18n::pick("所在位置", "Location"),
                FontId::proportional(11.0),
                pal.text_weak,
            );
        }
        if show_size_col {
            p.text(
                egui::pos2(size_col_x, head_r.center().y),
                Align2::RIGHT_CENTER,
                crate::i18n::pick("大小", "Size"),
                FontId::proportional(11.0),
                pal.text_weak,
            );
        }
        p.text(
            egui::pos2(list_card.right() - 62.0, head_r.center().y),
            Align2::RIGHT_CENTER,
            crate::i18n::pick("修改时间", "Modified"),
            FontId::proportional(11.0),
            pal.text_weak,
        );

        let row_h = 50.0;
        let body_rect = Rect::from_min_max(
            egui::pos2(list_card.left() + 1.0, head_r.bottom()),
            egui::pos2(list_card.right() - 1.0, list_card.bottom() - 2.0),
        );
        let total_h = filtered.len() as f32 * row_h;
        let vis_h = body_rect.height().max(0.0);
        let max_scroll = (total_h - vis_h).max(0.0);
        let scroll_id = egui::Id::new("home_recent_scroll");
        let mut scroll_y = ui
            .ctx()
            .data_mut(|d| d.get_temp::<f32>(scroll_id).unwrap_or(0.0));
        if let Some(hp) = ui.input(|i| i.pointer.hover_pos()) {
            if list_card.contains(hp) {
                let dy = ui.input(|i| i.smooth_scroll_delta.y);
                if dy.abs() > 0.0 {
                    scroll_y -= dy;
                }
            }
        }
        scroll_y = scroll_y.clamp(0.0, max_scroll);
        ui.ctx()
            .data_mut(|d| d.insert_temp::<f32>(scroll_id, scroll_y));

        let bp = p.with_clip_rect(body_rect.intersect(p.clip_rect()));
        let body_top = body_rect.top() - scroll_y;

        for (i, ent) in filtered.iter().enumerate() {
            let row = Rect::from_min_size(
                egui::pos2(list_card.left() + 1.0, body_top + i as f32 * row_h),
                Vec2::new(list_card.width() - 2.0, row_h),
            );
            if row.bottom() <= body_rect.top() || row.top() >= body_rect.bottom() {
                continue;
            }
            let path = &ent.path;
            if !ctx.home_thumbs.contains_key(path) {
                let thumb = if ent.size_txt == "共享盘" {
                    None
                } else {
                    sheetcore::xlsx::read_part(path, "docProps/thumbnail.jpeg")
                        .and_then(|b| image::load_from_memory(&b).ok())
                        .map(|img| {
                            let img = img.thumbnail(160, 120).to_rgba8();
                            let size = [img.width() as usize, img.height() as usize];
                            let color = egui::ColorImage::from_rgba_unmultiplied(size, img.as_raw());
                            ui.ctx().load_texture(
                                format!("home-thumb:{}", path.display()),
                                color,
                                egui::TextureOptions::LINEAR,
                            )
                        })
                };
                ctx.home_thumbs.insert(path.clone(), thumb);
            }

            let interact_rect = row.intersect(body_rect);
            let r = ui.interact(interact_rect, egui::Id::new(("home_row", path)), Sense::click());
            let row_hov = ui_kit::anim_hover(ui.ctx(), r.id.with("hov"), r.hovered());
            let row_bg = ui_kit::lerp_color(Color32::TRANSPARENT, pal.hover, row_hov);
            if row_bg != Color32::TRANSPARENT {
                bp.rect_filled(row, 0.0, row_bg);
            }
            if r.hovered() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            if i > 0 {
                bp.line_segment(
                    [
                        egui::pos2(row.left() + 18.0, row.top()),
                        egui::pos2(row.right() - 18.0, row.top()),
                    ],
                    Stroke::new(1.0_f32, pal.hover),
                );
            }
            let name = &ent.name;
            let full_dir = path
                .parent()
                .map(|d| {
                    let s = d.display().to_string();
                    s.strip_prefix(r"\\?\").unwrap_or(&s).to_string()
                })
                .unwrap_or_else(|| ent.short_dir.clone());

            let box_r = Rect::from_min_size(
                egui::pos2(row.left() + 18.0, row.center().y - 17.0),
                Vec2::new(38.0, 34.0),
            );
            if let Some(Some(tex)) = ctx.home_thumbs.get(path) {
                let inner_box = box_r.shrink(2.5);
                let s = (inner_box.width() / tex.size()[0] as f32)
                    .min(inner_box.height() / tex.size()[1] as f32)
                    .min(1.0);
                let sz = Vec2::new(tex.size()[0] as f32 * s, tex.size()[1] as f32 * s);
                let ir = Rect::from_center_size(box_r.center(), sz);
                let thumb_frame_bg = if pal.theme == theme::AppTheme::Light {
                    Color32::WHITE
                } else {
                    pal.surface_subtle()
                };
                let thumb_tint = match pal.theme.resolve() {
                    theme::AppTheme::Dark => Color32::from_rgb(218, 224, 232),
                    theme::AppTheme::EyeCare => Color32::from_rgb(242, 248, 242),
                    _ => Color32::WHITE,
                };
                bp.rect_filled(box_r, 6.0, thumb_frame_bg);
                bp.image(
                    tex.id(),
                    ir,
                    Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                    thumb_tint,
                );
                bp.rect_stroke(
                    box_r,
                    6.0,
                    Stroke::new(1.0_f32, pal.card_border),
                    egui::StrokeKind::Inside,
                );
            } else {
                bp.rect(
                    box_r,
                    7.0,
                    pal.accent_tint,
                    Stroke::new(1.0_f32, pal.card_border),
                    egui::StrokeKind::Inside,
                );
                let doc = Rect::from_center_size(box_r.center(), Vec2::new(16.0, 18.0));
                bp.rect(
                    doc,
                    2.5,
                    pal.card_bg,
                    Stroke::new(1.2_f32, pal.accent),
                    egui::StrokeKind::Inside,
                );
                bp.rect_filled(
                    Rect::from_min_size(doc.min + Vec2::new(1.0, 1.0), Vec2::new(14.0, 4.0)),
                    1.0,
                    pal.accent,
                );
                let gs = Stroke::new(1.0_f32, pal.accent);
                bp.line_segment(
                    [
                        egui::pos2(doc.left() + 3.0, doc.top() + 9.0),
                        egui::pos2(doc.right() - 3.0, doc.top() + 9.0),
                    ],
                    gs,
                );
                bp.line_segment(
                    [
                        egui::pos2(doc.left() + 3.0, doc.top() + 13.0),
                        egui::pos2(doc.right() - 3.0, doc.top() + 13.0),
                    ],
                    gs,
                );
                bp.line_segment(
                    [
                        egui::pos2(doc.center().x, doc.top() + 5.0),
                        egui::pos2(doc.center().x, doc.bottom() - 2.0),
                    ],
                    gs,
                );
            }

            let time_col_left = row.right() - 172.0;
            let name_right = if show_dir_col {
                dir_col_x
            } else {
                time_col_left
            };
            let cell = |left, right| {
                Rect::from_min_max(egui::pos2(left, row.top()), egui::pos2(right - 8.0, row.bottom()))
            };
            paint_fitted_label(
                &bp,
                cell(row.left() + 68.0, name_right),
                name,
                ui_kit::medium_in(ui.ctx(), 12.0),
                pal.text,
            );
            if show_dir_col {
                let dir_right = if show_size_col {
                    size_col_x - 54.0
                } else {
                    time_col_left
                };
                let dir_cell = cell(dir_col_x, dir_right);
                let dir_font = FontId::proportional(11.0);
                let full_fits = bp
                    .layout_no_wrap(full_dir.clone(), dir_font.clone(), pal.text_weak)
                    .size()
                    .x
                    <= dir_cell.width();
                paint_fitted_label(
                    &bp,
                    dir_cell,
                    if full_fits { &full_dir } else { &ent.short_dir },
                    dir_font,
                    pal.text_weak,
                );
            }
            ui_kit::a11y_name(&r, name, true, None);
            ui_kit::focus_ring(ui, &r, interact_rect, 2.0);
            if show_size_col {
                let size_disp = if ent.size_txt == "共享盘" {
                    crate::i18n::pick("共享盘", "Network")
                } else {
                    ent.size_txt.as_str()
                };
                bp.text(
                    egui::pos2(size_col_x, row.center().y),
                    Align2::RIGHT_CENTER,
                    size_disp,
                    FontId::proportional(11.0),
                    pal.text_weak,
                );
            }
            let pin_id = egui::Id::new(("home_row_pin", path));
            let remove_id = egui::Id::new(("home_row_rm", path));
            let show_actions = r.has_focus()
                || ui.memory(|m| m.has_focus(pin_id) || m.has_focus(remove_id))
                || r.hovered()
                || ui
                    .input(|inp| inp.pointer.hover_pos())
                    .is_some_and(|hp| interact_rect.contains(hp));
            let sb_gutter = if max_scroll > 1.0 { 14.0 } else { 0.0 };
            let pin_btn = Rect::from_center_size(
                egui::pos2(row.right() - 44.0 - sb_gutter, row.center().y),
                Vec2::splat(22.0),
            )
            .intersect(body_rect);
            let rm_btn = Rect::from_center_size(
                egui::pos2(row.right() - 20.0 - sb_gutter, row.center().y),
                Vec2::splat(22.0),
            )
            .intersect(body_rect);
            let mut row_action_clicked = false;
            if show_actions || ent.pinned {
                let pin_resp = ui.interact(pin_btn, pin_id, Sense::click());
                let pin_hov = ui_kit::anim_hover(ui.ctx(), pin_id.with("hov"), pin_resp.hovered());
                let pin_bg = ui_kit::lerp_color(Color32::TRANSPARENT, pal.pressed, pin_hov);
                if pin_bg != Color32::TRANSPARENT {
                    bp.rect_filled(pin_btn, 4.0, pin_bg);
                }
                let pin_label = if ent.pinned {
                    crate::i18n::pick("取消固定", "Unpin")
                } else {
                    crate::i18n::pick("固定到顶部", "Pin to top")
                };
                ui_icons::draw_mono(
                    &bp,
                    Rect::from_center_size(pin_btn.center(), Vec2::splat(14.0)),
                    Icon::Pin,
                    if ent.pinned {
                        pal.accent
                    } else {
                        ui_kit::lerp_color(pal.text_weak, pal.text, pin_hov)
                    },
                );
                ui_kit::a11y_name(&pin_resp, pin_label, true, Some(ent.pinned));
                ui_kit::focus_ring(ui, &pin_resp, pin_btn, 4.0);
                if pin_resp.on_hover_text(pin_label).clicked() {
                    pin_wanted = Some(path.clone());
                    row_action_clicked = true;
                }
            }
            if show_actions {
                let rm_resp = ui.interact(rm_btn, remove_id, Sense::click());
                let rm_hov = ui_kit::anim_hover(ui.ctx(), remove_id.with("hov"), rm_resp.hovered());
                let rm_bg = ui_kit::lerp_color(Color32::TRANSPARENT, pal.err_bg, rm_hov);
                if rm_bg != Color32::TRANSPARENT {
                    bp.rect_filled(rm_btn, 4.0, rm_bg);
                }
                ui_icons::draw_mono(
                    &bp,
                    Rect::from_center_size(rm_btn.center(), Vec2::splat(12.0)),
                    Icon::Close,
                    ui_kit::lerp_color(pal.text_weak, pal.err_fg, rm_hov),
                );
                let rm_lbl = crate::i18n::pick("从最近列表移除", "Remove from recent");
                ui_kit::a11y_name(&rm_resp, rm_lbl, true, None);
                ui_kit::focus_ring(ui, &rm_resp, rm_btn, 4.0);
                if rm_resp.on_hover_text(rm_lbl).clicked() {
                    remove_wanted = Some(path.clone());
                    row_action_clicked = true;
                }
            }
            if !ent.mtime_txt.is_empty() {
                bp.text(
                    egui::pos2(row.right() - 62.0 - sb_gutter, row.center().y),
                    Align2::RIGHT_CENTER,
                    &ent.mtime_txt,
                    FontId::proportional(11.0),
                    pal.text_weak,
                );
            }
            if r.on_hover_text(path.display().to_string()).clicked() && !row_action_clicked {
                open_wanted = Some(path.clone());
            }
        }

        if max_scroll > 1.0 && body_rect.height() > 8.0 {
            let track = Rect::from_min_max(
                egui::pos2(body_rect.right() - 7.0, body_rect.top() + 4.0),
                egui::pos2(body_rect.right() - 3.0, body_rect.bottom() - 4.0),
            );
            let thumb_h = ((vis_h / total_h) * track.height())
                .max(24.0)
                .min(track.height());
            let thumb_y =
                track.top() + (scroll_y / max_scroll) * (track.height() - thumb_h).max(0.0);
            bp.rect_filled(
                Rect::from_min_size(egui::pos2(track.left(), thumb_y), Vec2::new(4.0, thumb_h)),
                2.0,
                pal.text_muted,
            );
        }
    }
    }

    ui.ctx().data_mut(|d| d.insert_temp(view_id, view_mode));

    if let Ok(v) = std::env::var("SC_HOME_TEMPLATE") {
        if let Ok(k) = v.parse::<usize>() {
            if k < templates::ALL.len() {
                new_template = Some(k);
            }
        }
    }

    let mut actions = Vec::new();
    if open_about {
        actions.push(HomePageAction::OpenAbout);
    }
    if open_options {
        actions.push(HomePageAction::OpenOptions);
    }
    if open_backup_center {
        actions.push(HomePageAction::OpenBackupCenter);
    }
    if let Some(p) = pin_wanted {
        actions.push(HomePageAction::TogglePin(p));
    } else if let Some(p) = remove_wanted {
        actions.push(HomePageAction::RemoveRecent(p));
    } else if prune_wanted {
        actions.push(HomePageAction::PruneMissingRecent);
    } else if open_ai_from_home {
        actions.push(HomePageAction::OpenAiFromHome);
    } else if open_members_from_home {
        actions.push(HomePageAction::OpenMembersFromHome);
    } else if return_to_wb {
        actions.push(HomePageAction::ReturnToWorkbook);
    } else if let Some(path) = open_wanted {
        actions.push(HomePageAction::OpenRecent(path));
    } else if let Some(k) = new_template {
        actions.push(HomePageAction::CreateFromTemplate(k));
    } else if new_blank {
        actions.push(HomePageAction::CreateFromTemplate(0));
    } else if pick {
        actions.push(HomePageAction::OpenDialog);
    }
    actions
}

/// 主页「模板库」视图：财务与核算精选模板条 + 空白/办公模板网格（响应式折叠 + 纵向滚动，窄矮视口绝不裁切）。
fn draw_home_templates_gallery(
    ui: &mut egui::Ui,
    rect: Rect,
    pal: theme::ThemePalette,
    view_mode: &mut u8,
) -> Option<usize> {
    let mut picked: Option<usize> = None;
    let previews = templates::previews();
    ui.scope_builder(
        egui::UiBuilder::new()
            .max_rect(rect)
            .layout(egui::Layout::top_down(egui::Align::Min)),
        |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(crate::i18n::pick("模板库", "Templates"))
                        .font(ui_kit::ui_bold_in(ui.ctx(), 20.0))
                        .color(pal.text),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui_kit::secondary_button(
                        ui,
                        crate::i18n::pick("返回主页", "Back to Home"),
                    )
                    .clicked()
                    {
                        *view_mode = 0;
                    }
                });
            });
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new(crate::i18n::pick(
                    "内置真实公式与财务格式的即用模板，点击卡片直接创建工作簿。",
                    "Ready-to-use spreadsheets with live formulas and financial formatting.",
                ))
                .size(12.0)
                .color(pal.text_weak),
            );
            ui.add_space(12.0);

            egui::ScrollArea::vertical()
                .id_salt("home_templates_gallery_scroll")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let avail_w = ui.available_width().max(180.0);
                    let cols = if avail_w >= 960.0 {
                        4
                    } else if avail_w >= 680.0 {
                        3
                    } else if avail_w >= 420.0 {
                        2
                    } else {
                        1
                    };
                    let gap = if cols <= 2 { 10.0 } else { 14.0 };
                    let card_w = ((avail_w - gap * (cols - 1) as f32) / cols as f32).max(160.0);
                    let card_h = if avail_w < 520.0 { 132.0 } else { 144.0 };

                    let mut render_section =
                        |ui: &mut egui::Ui, heading: &str, indices: &[usize]| {
                            ui.label(
                                egui::RichText::new(heading)
                                    .font(ui_kit::medium_in(ui.ctx(), 13.0))
                                    .color(pal.text),
                            );
                            ui.add_space(8.0);
                            for row_indices in indices.chunks(cols) {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing = Vec2::new(gap, gap);
                                    for &ti in row_indices {
                                        let tpl = &templates::ALL[ti];
                                        let (card_r, resp) = ui.allocate_exact_size(
                                            Vec2::new(card_w, card_h),
                                            Sense::click(),
                                        );
                                        if resp.hovered() {
                                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                        }
                                        ui_kit::a11y_name(&resp, tpl.display_name(), true, None);
                                        let hov_t = ui_kit::anim_toggle(
                                            ui.ctx(),
                                            egui::Id::new(("home_gallery_tpl", ti)),
                                            resp.hovered(),
                                        );
                                        paint_template_card_animated(
                                            ui.painter(),
                                            ti,
                                            card_r,
                                            tpl,
                                            &previews[ti],
                                            hov_t,
                                        );
                                        ui_kit::focus_ring(ui, &resp, card_r, 10.0);
                                        let resp = resp.on_hover_text(tpl.subtitle());
                                        if resp.clicked() {
                                            picked = Some(ti);
                                        }
                                    }
                                });
                                ui.add_space(gap);
                            }
                        };

                    render_section(
                        ui,
                        crate::i18n::pick("财务与核算", "Financial & Accounting"),
                        &templates::FINANCIAL_SHOWCASE_INDICES,
                    );
                    ui.add_space(6.0);
                    render_section(
                        ui,
                        crate::i18n::pick("空白与日常办公", "Blank & Operations"),
                        &templates::GENERAL_TEMPLATE_INDICES,
                    );
                });
        },
    );
    picked
}

fn paint_home_card_shadow(
    p: &egui::Painter,
    pal: theme::ThemePalette,
    rect: Rect,
    radius: f32,
    hover_t: f32,
) {
    let hover_t = hover_t.clamp(0.0, 1.0);
    let blur = egui::lerp(10.0_f32..=20.0_f32, hover_t).round() as u8;
    let y_off = egui::lerp(2.0_f32..=6.0_f32, hover_t).round() as i8;
    let mut shadow = ui_kit::card_shadow(pal, blur, y_off);
    if shadow == egui::epaint::Shadow::NONE {
        return;
    }
    if hover_t > 0.01 {
        let [r, g, b, a] = shadow.color.to_srgba_unmultiplied();
        let boosted = (a as f32 * egui::lerp(1.0_f32..=1.45_f32, hover_t))
            .clamp(0.0, 96.0)
            .round() as u8;
        shadow.color = Color32::from_rgba_unmultiplied(r, g, b, boosted);
    }
    p.add(shadow.as_shape(rect, radius));
}

fn quick_card_compact_accent(pal: theme::ThemePalette, kind: usize) -> (Color32, Color32) {
    if pal.theme == theme::AppTheme::HighContrast {
        return (pal.hover, pal.accent);
    }
    match kind {
        0 => (pal.accent_tint, pal.accent),
        1 => (pal.warn_bg, pal.warn_fg),
        2 => (pal.info_bg, pal.info_fg),
        _ => (pal.accent_tint, pal.accent),
    }
}

fn quick_card_hover_accent(pal: theme::ThemePalette, kind: usize) -> Color32 {
    if pal.theme == theme::AppTheme::HighContrast {
        return pal.accent;
    }
    match kind {
        1 => pal.warn_fg,
        2 => pal.info_fg,
        _ => pal.accent,
    }
}

/// 首页四宫格快捷卡片与 Backstage 新建卡片绘制（纯净矢量微缩插画 + 单行标题，无副标题小字）。
pub(crate) fn paint_home_quick_card(
    p: &egui::Painter,
    kind: usize,
    card: Rect,
    title: &str,
    hover_t: f32,
) {
    let pal = theme::palette();
    let is_hc = pal.theme == theme::AppTheme::HighContrast;
    let hover_t = hover_t.clamp(0.0, 1.0);
    let lift = egui::lerp(0.0_f32..=-2.0_f32, hover_t);
    let draw_card = card.translate(Vec2::new(0.0, lift));
    paint_home_card_shadow(p, pal, draw_card, 10.0, hover_t);
    let hover_border = quick_card_hover_accent(pal, kind);
    p.rect(
        draw_card,
        10.0,
        pal.card_bg,
        Stroke::new(
            egui::lerp(1.0_f32..=1.5_f32, hover_t),
            ui_kit::lerp_color(pal.card_border, hover_border, hover_t),
        ),
        egui::StrokeKind::Inside,
    );
    let pv = Rect::from_min_size(
        egui::pos2(draw_card.left() + 10.0, draw_card.top() + 10.0),
        Vec2::new(draw_card.width() - 20.0, (draw_card.height() - 48.0).max(64.0)),
    );
    let pv_clip = p.with_clip_rect(pv.intersect(p.clip_rect()));

    let draw_base_grid = |pv_clip: &egui::Painter, header_fill: Color32| {
        let col_h = 15.0;
        let row_w = 22.0;
        pv_clip.rect_filled(pv, 6.0, pal.grid_bg);
        pv_clip.rect_filled(
            Rect::from_min_size(pv.min, Vec2::new(pv.width(), col_h)),
            egui::CornerRadius {
                nw: 6,
                ne: 6,
                sw: 0,
                se: 0,
            },
            header_fill,
        );
        pv_clip.rect_filled(
            Rect::from_min_size(pv.min, Vec2::new(row_w, pv.height())),
            egui::CornerRadius {
                nw: 6,
                ne: 0,
                sw: 6,
                se: 0,
            },
            pal.hover,
        );
        let gs = Stroke::new(1.0_f32, pal.grid_line);
        let cw = (pv.width() - row_w) / 4.0;
        for c in 0..=4 {
            let x = pv.left() + row_w + c as f32 * cw;
            pv_clip.line_segment([egui::pos2(x, pv.top()), egui::pos2(x, pv.bottom())], gs);
        }
        let rh = (pv.height() - col_h) / 4.0;
        for r in 0..=4 {
            let y = pv.top() + col_h + r as f32 * rh;
            pv_clip.line_segment([egui::pos2(pv.left(), y), egui::pos2(pv.right(), y)], gs);
        }
    };

    match kind {
        0 => {
            // 空白工作簿：品牌强调色顶栏微洗 + A1 激活格示意 + 中心加号徽章
            let hdr_tint = if is_hc {
                pal.hover
            } else {
                pal.hover.lerp_to_gamma(pal.accent_tint, 0.55)
            };
            draw_base_grid(&pv_clip, hdr_tint);
            let col_h = 15.0;
            let row_w = 22.0;
            let cw = (pv.width() - row_w) / 4.0;
            let rh = (pv.height() - col_h) / 4.0;
            let a1 = Rect::from_min_size(
                egui::pos2(pv.left() + row_w, pv.top() + col_h),
                Vec2::new(cw, rh),
            );
            pv_clip.rect_filled(a1, 1.5, pal.header_sel);
            pv_clip.rect_stroke(a1, 1.5, Stroke::new(1.2_f32, pal.accent), egui::StrokeKind::Inside);

            let center = egui::pos2(pv.center().x + 6.0, pv.center().y + 5.0);
            pv_clip.circle_filled(center, 15.5, pal.accent_tint);
            pv_clip.circle_stroke(center, 15.5, Stroke::new(1.2_f32, pal.accent));
            ui_icons::draw_mono(
                &pv_clip,
                Rect::from_center_size(center, Vec2::splat(16.0)),
                Icon::Plus,
                pal.accent,
            );
        }
        1 => {
            // 打开本地文件：温润文件夹与文档行微缩视图 + 居中目录徽章（与网格类卡片直观区分）
            let surface = if is_hc {
                pal.grid_bg
            } else {
                pal.surface_subtle().lerp_to_gamma(pal.warn_bg, 0.25)
            };
            pv_clip.rect_filled(pv, 6.0, surface);
            let top_bar = Rect::from_min_size(pv.min, Vec2::new(pv.width(), 16.0));
            pv_clip.rect_filled(
                top_bar,
                egui::CornerRadius {
                    nw: 6,
                    ne: 6,
                    sw: 0,
                    se: 0,
                },
                if is_hc { pal.header_bg } else { pal.warn_bg },
            );
            // 迷你文件夹标签页轮廓与三条文档占位行
            let tab_w = (pv.width() * 0.34).clamp(32.0, 56.0);
            pv_clip.rect_filled(
                Rect::from_min_size(pv.min + Vec2::new(8.0, 4.0), Vec2::new(tab_w, 8.0)),
                3.0,
                if is_hc { pal.text_weak } else { pal.warn_border() },
            );
            let line_col = pal.grid_line;
            for i in 0..3 {
                let ly = pv.top() + 26.0 + i as f32 * 15.0;
                let lw = pv.width() - 28.0 - (i as f32 * 14.0).min(36.0);
                if lw > 12.0 && ly + 6.0 < pv.bottom() {
                    pv_clip.rect_filled(
                        Rect::from_min_size(egui::pos2(pv.left() + 14.0, ly), Vec2::new(lw, 5.0)),
                        2.5,
                        line_col,
                    );
                }
            }
            let center = egui::pos2(pv.center().x, pv.center().y + 5.0);
            let badge_bg = if is_hc { pal.card_bg } else { pal.warn_bg };
            let badge_border = if is_hc { pal.accent } else { pal.warn_border() };
            let badge_fg = if is_hc { pal.accent } else { pal.warn_fg };
            pv_clip.circle_filled(center, 16.0, badge_bg);
            pv_clip.circle_stroke(center, 16.0, Stroke::new(1.2_f32, badge_border));
            ui_icons::draw_mono(
                &pv_clip,
                Rect::from_center_size(center, Vec2::splat(16.0)),
                Icon::Open,
                badge_fg,
            );
        }
        2 => {
            // AI 助手：细网格 + 智能选区高亮 + 极光星芒徽章与柔和外环
            let hdr_tint = if is_hc {
                pal.hover
            } else {
                pal.hover.lerp_to_gamma(pal.info_bg, 0.55)
            };
            draw_base_grid(&pv_clip, hdr_tint);
            let col_h = 15.0;
            let row_w = 22.0;
            let cw = (pv.width() - row_w) / 4.0;
            let rh = (pv.height() - col_h) / 4.0;
            let hl = Rect::from_min_size(
                egui::pos2(pv.left() + row_w + cw * 0.85, pv.top() + col_h + rh * 0.85),
                Vec2::new(cw * 2.15, rh * 2.1),
            );
            pv_clip.rect_filled(hl, 3.0, pal.info_bg);
            pv_clip.rect_stroke(
                hl,
                3.0,
                Stroke::new(1.2_f32, pal.info_fg),
                egui::StrokeKind::Inside,
            );
            let center = egui::pos2(pv.center().x + 6.0, pv.center().y + 4.0);
            if !is_hc {
                pv_clip.circle_stroke(
                    center,
                    19.5,
                    Stroke::new(1.0_f32, pal.info_border()),
                );
            }
            pv_clip.circle_filled(center, 15.5, pal.info_bg);
            pv_clip.circle_stroke(center, 15.5, Stroke::new(1.2_f32, pal.info_fg));
            ui_icons::draw_mono(
                &pv_clip,
                Rect::from_center_size(center, Vec2::splat(16.0)),
                Icon::AiSparkle,
                pal.info_fg,
            );
        }
        _ => {
            // 局域网协作：细网格 + 双人实时选区光标框 + 协作共享角标
            let hdr_tint = if is_hc {
                pal.hover
            } else {
                pal.hover.lerp_to_gamma(pal.accent_tint, 0.45)
            };
            draw_base_grid(&pv_clip, hdr_tint);
            let col_h = 15.0;
            let row_w = 22.0;
            let cw = (pv.width() - row_w) / 4.0;
            let rh = (pv.height() - col_h) / 4.0;
            let (col_a, col_b) = if is_hc {
                (pal.accent, pal.info_fg)
            } else {
                (
                    Color32::from_rgb(16, 185, 129),
                    pal.accent,
                )
            };
            let fill_a = if is_hc {
                pal.accent_tint
            } else {
                Color32::from_rgba_unmultiplied(col_a.r(), col_a.g(), col_a.b(), 26)
            };
            let fill_b = if is_hc {
                pal.info_bg
            } else {
                Color32::from_rgba_unmultiplied(col_b.r(), col_b.g(), col_b.b(), 26)
            };

            let c_a = Rect::from_min_size(
                egui::pos2(pv.left() + row_w + cw * 0.35, pv.top() + col_h + rh * 0.55),
                Vec2::new(cw * 1.45, rh * 1.25),
            );
            pv_clip.rect_filled(c_a, 2.0, fill_a);
            pv_clip.rect_stroke(c_a, 2.0, Stroke::new(1.5_f32, col_a), egui::StrokeKind::Inside);
            pv_clip.rect_filled(
                Rect::from_min_size(egui::pos2(c_a.right() - 12.0, c_a.top() - 5.0), Vec2::new(12.0, 5.0)),
                1.5,
                col_a,
            );

            let c_b = Rect::from_min_size(
                egui::pos2(pv.left() + row_w + cw * 2.0, pv.top() + col_h + rh * 1.85),
                Vec2::new(cw * 1.45, rh * 1.25),
            );
            pv_clip.rect_filled(c_b, 2.0, fill_b);
            pv_clip.rect_stroke(c_b, 2.0, Stroke::new(1.5_f32, col_b), egui::StrokeKind::Inside);
            pv_clip.rect_filled(
                Rect::from_min_size(egui::pos2(c_b.left(), c_b.top() - 5.0), Vec2::new(12.0, 5.0)),
                1.5,
                col_b,
            );

            let badge = Rect::from_center_size(
                egui::pos2(pv.right() - 16.0, pv.bottom() - 14.0),
                Vec2::splat(20.0),
            );
            pv_clip.circle_filled(badge.center(), 10.0, pal.card_bg);
            pv_clip.circle_stroke(badge.center(), 10.0, Stroke::new(1.0_f32, pal.card_border));
            ui_icons::draw_mono(
                &pv_clip,
                Rect::from_center_size(badge.center(), Vec2::splat(12.0)),
                Icon::Share,
                pal.accent,
            );
        }
    }

    p.rect_stroke(
        pv,
        6.0,
        Stroke::new(1.0_f32, pal.card_border),
        egui::StrokeKind::Inside,
    );
    let label_y = pv.bottom() + (draw_card.bottom() - pv.bottom()) * 0.5;
    ui_kit::paint_medium(
        p,
        egui::pos2(draw_card.left() + 14.0, label_y),
        Align2::LEFT_CENTER,
        title,
        14.0,
        pal.text,
    );
}

pub(crate) fn paint_template_card(
    p: &egui::Painter,
    idx: usize,
    card: Rect,
    t: &templates::Template,
    prev: &templates::Preview,
    hovered: bool,
) {
    paint_template_card_animated(p, idx, card, t, prev, if hovered { 1.0 } else { 0.0 });
}

pub(crate) fn paint_template_card_animated(
    p: &egui::Painter,
    idx: usize,
    card: Rect,
    t: &templates::Template,
    prev: &templates::Preview,
    hover_t: f32,
) {
    let hover_t = hover_t.clamp(0.0, 1.0);
    if idx == 0 {
        paint_home_quick_card(p, 0, card, t.display_name(), hover_t);
        return;
    }
    let pal = theme::palette();
    let resolved_theme = pal.theme.resolve();
    let lift = egui::lerp(0.0_f32..=-2.0_f32, hover_t);
    let draw_card = card.translate(Vec2::new(0.0, lift));
    paint_home_card_shadow(p, pal, draw_card, 10.0, hover_t);
    p.rect(
        draw_card,
        10.0,
        pal.card_bg,
        Stroke::new(
            egui::lerp(1.0_f32..=1.5_f32, hover_t),
            ui_kit::lerp_color(pal.card_border, pal.accent, hover_t),
        ),
        egui::StrokeKind::Inside,
    );
    let pv = Rect::from_min_size(
        egui::pos2(draw_card.left() + 10.0, draw_card.top() + 10.0),
        Vec2::new(draw_card.width() - 20.0, (draw_card.height() - 48.0).max(64.0)),
    );
    let pv_clip = p.with_clip_rect(pv.intersect(p.clip_rect()));
    // 真实模板微缩电子表格预览：深色/护眼/高对比主题自适应柔和纸张与对比度
    let pv_paper = match resolved_theme {
        theme::AppTheme::Light | theme::AppTheme::System => Color32::WHITE,
        theme::AppTheme::EyeCare => pal.grid_bg,
        theme::AppTheme::Dark => pal.surface_subtle(),
        theme::AppTheme::HighContrast => pal.grid_bg,
    };
    pv_clip.rect_filled(pv, 6.0, pv_paper);
    let rows_n = prev.cells.len().max(3);
    let cols_n = prev.cells.first().map(|r| r.len()).unwrap_or(4).max(3);
    let row_h = pv.height() / (rows_n as f32 + 1.0);
    let col_w = pv.width() / cols_n as f32;
    let grid_st = Stroke::new(0.8_f32, pal.grid_line);
    let tabular_reg = crate::system_fonts::tabular_family_in(
        p.ctx(),
        false,
        egui::FontFamily::Proportional,
    );
    let tabular_bold = crate::system_fonts::tabular_family_in(
        p.ctx(),
        true,
        egui::FontFamily::Proportional,
    );

    let paint_mini_cell = |cr: Rect, cell: &templates::PreviewCell, is_header: bool, is_total: bool| {
        let rendered_fill = if is_total {
            Some(if resolved_theme == theme::AppTheme::HighContrast {
                pal.header_bg
            } else if resolved_theme == theme::AppTheme::Dark {
                pal.header_bg.lerp_to_gamma(pal.accent_tint, 0.32)
            } else {
                pal.accent_tint.lerp_to_gamma(pal.header_bg, 0.55)
            })
        } else {
            cell.fill.map(|[r, g, b]| {
                let raw = Color32::from_rgb(r, g, b);
                match resolved_theme {
                    theme::AppTheme::Dark => {
                        let luma = 0.299 * r as f32 + 0.587 * g as f32 + 0.114 * b as f32;
                        if luma > 200.0 {
                            pal.surface_subtle().lerp_to_gamma(raw, 0.22)
                        } else {
                            raw.lerp_to_gamma(pal.surface_subtle(), 0.16)
                        }
                    }
                    theme::AppTheme::HighContrast => {
                        if is_header {
                            pal.header_bg
                        } else {
                            pal.grid_bg
                        }
                    }
                    theme::AppTheme::EyeCare => {
                        let luma = 0.299 * r as f32 + 0.587 * g as f32 + 0.114 * b as f32;
                        if luma > 235.0 {
                            pal.grid_bg
                        } else {
                            raw
                        }
                    }
                    theme::AppTheme::Light | theme::AppTheme::System => raw,
                }
            })
        };
        if let Some(fill_col) = rendered_fill {
            pv_clip.rect_filled(cr, 0.0, fill_col);
        }
        pv_clip.rect_stroke(cr, 0.0, grid_st, egui::StrokeKind::Inside);
        if !cell.text.is_empty() {
            let fg = if resolved_theme == theme::AppTheme::HighContrast {
                pal.text
            } else if is_total {
                pal.text
            } else {
                match rendered_fill {
                    Some(fc) => {
                        let luma =
                            0.299 * fc.r() as f32 + 0.587 * fc.g() as f32 + 0.114 * fc.b() as f32;
                        if luma < 140.0 {
                            Color32::WHITE
                        } else {
                            Color32::from_rgb(26, 31, 39)
                        }
                    }
                    None => pal.default_cell_text,
                }
            };
            let font_size = if is_header { 8.5 } else { 8.0 };
            let font = if cell.is_numeric {
                FontId::new(
                    font_size,
                    if cell.bold || is_total {
                        tabular_bold.clone()
                    } else {
                        tabular_reg.clone()
                    },
                )
            } else if is_header || is_total {
                ui_kit::medium_in(p.ctx(), font_size)
            } else {
                FontId::proportional(font_size)
            };
            let mut job = egui::text::LayoutJob::simple_singleline(cell.text.clone(), font, fg);
            job.wrap = egui::text::TextWrapping::truncate_at_width((cr.width() - 4.0).max(6.0));
            let g = pv_clip.layout_job(job);
            let (anchor, anchor_pos) = if cell.halign == 3 || (cell.halign == 0 && cell.is_numeric) {
                (Align2::RIGHT_CENTER, egui::pos2(cr.right() - 2.5, cr.center().y))
            } else if cell.halign == 2 {
                (Align2::CENTER_CENTER, cr.center())
            } else {
                (Align2::LEFT_CENTER, egui::pos2(cr.left() + 2.5, cr.center().y))
            };
            let pos = anchor.anchor_size(anchor_pos, g.size()).min;
            pv_clip
                .with_clip_rect(cr.intersect(pv_clip.clip_rect()))
                .galley(pos, g, fg);
        }
    };

    for (ri, row) in prev.cells.iter().enumerate() {
        let y0 = pv.top() + ri as f32 * row_h;
        let y1 = y0 + row_h;
        for (ci, cell) in row.iter().enumerate() {
            let x0 = pv.left() + ci as f32 * col_w;
            let cr = Rect::from_min_max(egui::pos2(x0, y0), egui::pos2(x0 + col_w, y1));
            paint_mini_cell(cr, cell, ri == 0, false);
        }
    }
    // 末行汇总带：渲染模板真实格式化汇总数值（主题感知）
    let bot_y = pv.top() + rows_n as f32 * row_h;
    if prev.total_row.is_empty() {
        let bot_r = Rect::from_min_max(egui::pos2(pv.left(), bot_y), pv.max);
        pv_clip.rect_filled(bot_r, 0.0, pal.header_bg);
        for ci in 0..cols_n {
            let x0 = pv.left() + ci as f32 * col_w;
            pv_clip.rect_stroke(
                Rect::from_min_max(egui::pos2(x0, bot_y), egui::pos2(x0 + col_w, pv.bottom())),
                0.0,
                grid_st,
                egui::StrokeKind::Inside,
            );
        }
    } else {
        for (ci, cell) in prev.total_row.iter().take(cols_n).enumerate() {
            let x0 = pv.left() + ci as f32 * col_w;
            let cr = Rect::from_min_max(egui::pos2(x0, bot_y), egui::pos2(x0 + col_w, pv.bottom()));
            paint_mini_cell(cr, cell, false, true);
        }
    }
    p.rect_stroke(
        pv,
        6.0,
        Stroke::new(1.0_f32, pal.card_border),
        egui::StrokeKind::Inside,
    );
    let label_y = pv.bottom() + (draw_card.bottom() - pv.bottom()) * 0.5;
    let show_badge = t.category() == templates::TemplateCategory::Finance && draw_card.width() >= 170.0;
    let badge_w = if show_badge {
        if crate::i18n::is_en() { 46.0 } else { 34.0 }
    } else {
        0.0
    };
    let title_rect = Rect::from_min_max(
        egui::pos2(draw_card.left() + 14.0, pv.bottom() + 2.0),
        egui::pos2(draw_card.right() - 12.0 - if show_badge { badge_w + 6.0 } else { 0.0 }, draw_card.bottom() - 2.0),
    );
    paint_fitted_label(
        p,
        title_rect,
        t.display_name(),
        ui_kit::medium_in(p.ctx(), 13.0),
        pal.text,
    );
    if show_badge {
        let badge_r = Rect::from_center_size(
            egui::pos2(draw_card.right() - 12.0 - badge_w * 0.5, label_y),
            Vec2::new(badge_w, 18.0),
        );
        p.rect_filled(badge_r, 9.0, pal.accent_tint);
        p.text(
            badge_r.center(),
            Align2::CENTER_CENTER,
            t.category_badge(),
            ui_kit::medium_in(p.ctx(), 10.0),
            pal.accent,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn home_rail_width_responsive_breakpoints() {
        assert_eq!(home_rail_width(500.0), 52.0);
        assert_eq!(home_rail_width(800.0), 152.0);
        assert_eq!(home_rail_width(1280.0), 224.0);
    }

    #[test]
    fn escape_returns_to_workbook_only_when_unblocked_and_query_empty() {
        let egui_ctx = egui::Context::default();
        let mut query = String::new();
        let mut thumbs = HashMap::new();
        let mut emitted = Vec::new();
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1024.0, 720.0))),
            events: vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        };
        let _ = egui_ctx.run(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let mut hctx = HomePageCtx {
                    has_open_workbook: true,
                    modal_blocking_escape: false,
                    crash_draft_count: 0,
                    home_query: &mut query,
                    recent_entries: &[],
                    home_thumbs: &mut thumbs,
                };
                emitted = show_home_page(ui, &mut hctx);
            });
        });
        assert!(matches!(emitted.as_slice(), [HomePageAction::ReturnToWorkbook]));
    }

    #[test]
    fn home_page_uses_unified_ai_assistant_label() {
        fn collect_texts(shapes: &[egui::epaint::Shape], out: &mut Vec<String>) {
            for s in shapes {
                match s {
                    egui::epaint::Shape::Text(ts) => out.push(ts.galley.job.text.clone()),
                    egui::epaint::Shape::Vec(inner) => collect_texts(inner, out),
                    _ => {}
                }
            }
        }
        let egui_ctx = egui::Context::default();
        let mut query = String::new();
        let mut thumbs = HashMap::new();
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1280.0, 800.0))),
            ..Default::default()
        };
        let out = egui_ctx.run(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let mut hctx = HomePageCtx {
                    has_open_workbook: false,
                    modal_blocking_escape: false,
                    crash_draft_count: 0,
                    home_query: &mut query,
                    recent_entries: &[],
                    home_thumbs: &mut thumbs,
                };
                let _ = show_home_page(ui, &mut hctx);
            });
        });
        let mut texts = Vec::new();
        for cs in &out.shapes {
            collect_texts(std::slice::from_ref(&cs.shape), &mut texts);
        }
        let joined = texts.join("\n");
        assert!(joined.contains("AI 助手"), "{joined}");
        assert!(!joined.contains("AI 表格助手"), "{joined}");
    }

    #[test]
    fn home_nav_hover_switch_fades_without_white_flash() {
        fn collect_rect_fills(shapes: &[egui::epaint::Shape], out: &mut Vec<(Rect, Color32)>) {
            for s in shapes {
                match s {
                    egui::epaint::Shape::Rect(rs) if rs.fill != Color32::TRANSPARENT => {
                        out.push((rs.rect, rs.fill));
                    }
                    egui::epaint::Shape::Vec(inner) => collect_rect_fills(inner, out),
                    _ => {}
                }
            }
        }

        let orig = theme::current_theme();
        theme::set_current_theme(theme::AppTheme::Light);

        let egui_ctx = egui::Context::default();
        let mut query = String::new();
        let mut thumbs = HashMap::new();
        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1280.0, 800.0));
        // Left rail row geometry under Frame::NONE: rail_w = 224, rows at y = 14, 56, 98 (h = 38).
        let ai_row = Rect::from_min_size(egui::pos2(12.0, 56.0), Vec2::new(200.0, 38.0));
        let lan_row = Rect::from_min_size(egui::pos2(12.0, 98.0), Vec2::new(200.0, 38.0));

        let mut step_frame = |time: f64, pointer: egui::Pos2| -> (theme::ThemePalette, Vec<(Rect, Color32)>) {
            let pal = theme::palette();
            let raw = egui::RawInput {
                screen_rect: Some(screen),
                time: Some(time),
                predicted_dt: 1.0 / 60.0,
                events: vec![egui::Event::PointerMoved(pointer)],
                ..Default::default()
            };
            let out = egui_ctx.run(raw, |ctx| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ctx, |ui| {
                        let mut hctx = HomePageCtx {
                            has_open_workbook: false,
                            modal_blocking_escape: false,
                            crash_draft_count: 0,
                            home_query: &mut query,
                            recent_entries: &[],
                            home_thumbs: &mut thumbs,
                        };
                        let _ = show_home_page(ui, &mut hctx);
                    });
            });
            let mut fills = Vec::new();
            for cs in &out.shapes {
                collect_rect_fills(std::slice::from_ref(&cs.shape), &mut fills);
            }
            (pal, fills)
        };

        // 1. Settle hover on "AI 助手"
        let mut t = 1.0_f64;
        for _ in 0..12 {
            let _ = step_frame(t, ai_row.center());
            t += 0.016;
        }

        // 2. Rapidly move pointer from "AI 助手" to "局域网协作" and inspect every fade frame.
        let mut checked_nav_fills = 0usize;
        let mut saw_semi_transparent_fade = false;
        for _ in 0..12 {
            let (pal, fills) = step_frame(t, lan_row.center());
            let is_hc = pal.theme == theme::AppTheme::HighContrast;
            let rail_hover = if is_hc {
                pal.hover_on_page
            } else {
                ui_kit::lerp_color(pal.title_bg, pal.page_bg, 0.55)
            };
            for (rect, fill) in fills {
                let matches_nav = (rect.min - ai_row.min).length() < 1.0
                    && (rect.size() - ai_row.size()).length() < 1.0
                    || (rect.min - lan_row.min).length() < 1.0
                        && (rect.size() - lan_row.size()).length() < 1.0;
                if !matches_nav {
                    continue;
                }
                checked_nav_fills += 1;
                if fill.a() > 0 && fill.a() < 255 {
                    saw_semi_transparent_fade = true;
                }
                assert!(
                    fill.r() <= fill.a() && fill.g() <= fill.a() && fill.b() <= fill.a(),
                    "nav hover fill at t={t:.3} must be gamma-premultiplied, got {fill:?}"
                );
                let comp = pal.title_bg.blend(fill);
                for (ch, a, b) in [
                    (comp.r(), pal.title_bg.r(), rail_hover.r()),
                    (comp.g(), pal.title_bg.g(), rail_hover.g()),
                    (comp.b(), pal.title_bg.b(), rail_hover.b()),
                ] {
                    let lo = a.min(b).saturating_sub(1);
                    let hi = a.max(b).saturating_add(1);
                    assert!(
                        (lo..=hi).contains(&ch),
                        "nav hover composited color {comp:?} flashed outside [{lo}, {hi}] (rail={:?}, hover={:?})",
                        pal.title_bg,
                        rail_hover
                    );
                }
            }
            t += 0.016;
        }

        theme::set_current_theme(orig);
        assert!(checked_nav_fills > 0, "expected nav hover rects during pointer switch");
        assert!(
            saw_semi_transparent_fade || crate::debug_flags::is_set("SC_SHOT"),
            "expected intermediate semi-transparent fade frames during 110ms hover transition"
        );
    }

    #[test]
    fn home_settings_nav_emits_open_options_and_modal_blocks_escape() {
        use egui::accesskit::Role;

        crate::i18n::set_current_lang(crate::i18n::AppLang::ZhCn);
        let egui_ctx = egui::Context::default();
        egui_ctx.enable_accesskit();
        let mut query = String::new();
        let mut thumbs = HashMap::new();
        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1280.0, 800.0));

        let run_home = |events: Vec<egui::Event>,
                        modal_blocking: bool,
                        query: &mut String,
                        thumbs: &mut HashMap<PathBuf, Option<egui::TextureHandle>>| {
            let mut emitted = Vec::new();
            let out = egui_ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default()
                        .frame(egui::Frame::NONE)
                        .show(ctx, |ui| {
                            let mut hctx = HomePageCtx {
                                has_open_workbook: true,
                                modal_blocking_escape: modal_blocking,
                                crash_draft_count: 0,
                                home_query: query,
                                recent_entries: &[],
                                home_thumbs: thumbs,
                            };
                            emitted = show_home_page(ui, &mut hctx);
                        });
                },
            );
            (out, emitted)
        };

        let _ = run_home(Vec::new(), false, &mut query, &mut thumbs);
        let (out, _) = run_home(Vec::new(), false, &mut query, &mut thumbs);
        let tree = out.platform_output.accesskit_update.as_ref().unwrap();
        let settings_node = tree
            .nodes
            .iter()
            .map(|(_, n)| n)
            .find(|n| n.role() == Role::Button && n.label() == Some("设置"))
            .expect("Home left rail must expose 设置 / Settings button");
        let b = settings_node.bounds().expect("Settings button must have bounds");
        let pos = egui::pos2(((b.x0 + b.x1) * 0.5) as f32, ((b.y0 + b.y1) * 0.5) as f32);

        let (_, acts) = run_home(
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            false,
            &mut query,
            &mut thumbs,
        );
        assert!(
            acts.iter().any(|a| matches!(a, HomePageAction::OpenOptions)),
            "clicking Settings nav item must emit HomePageAction::OpenOptions"
        );

        // When a modal (such as Options dialog) blocks Escape, Esc must NOT return to workbook or clear search
        query = "report".to_string();
        let (_, blocked_acts) = run_home(
            vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            true,
            &mut query,
            &mut thumbs,
        );
        assert!(blocked_acts.is_empty());
        assert_eq!(query, "report");
    }

    #[test]
    fn home_template_preview_respects_dark_mode_and_uses_diffused_shadows() {
        fn collect_fills(shapes: &[egui::epaint::Shape], fills: &mut Vec<(Rect, Color32)>, meshes: &mut usize) {
            for s in shapes {
                match s {
                    egui::epaint::Shape::Rect(rs) if rs.fill != Color32::TRANSPARENT => {
                        fills.push((rs.rect, rs.fill));
                    }
                    egui::epaint::Shape::Mesh(_) => *meshes += 1,
                    egui::epaint::Shape::Vec(v) => collect_fills(v, fills, meshes),
                    _ => {}
                }
            }
        }

        let orig = theme::current_theme();
        let previews = templates::previews();
        let card = Rect::from_min_size(egui::pos2(20.0, 20.0), Vec2::new(224.0, 132.0));

        // Dark mode: template preview surface must NOT use glaring pure Color32::WHITE and must use diffused shadow
        theme::set_current_theme(theme::AppTheme::Dark);
        let ctx_dark = egui::Context::default();
        let out_dark = ctx_dark.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(400.0, 300.0))),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    paint_template_card(ui.painter(), 1, card, &templates::ALL[1], &previews[1], true);
                });
            },
        );
        let mut dark_fills = Vec::new();
        let mut dark_meshes = 0usize;
        for cs in &out_dark.shapes {
            collect_fills(std::slice::from_ref(&cs.shape), &mut dark_fills, &mut dark_meshes);
        }
        assert!(
            !dark_fills.iter().any(|&(r, c)| c == Color32::WHITE && r.width() >= 180.0),
            "Dark mode template preview must not paint glaring pure white backdrop"
        );
        // Diffused Shadow::as_shape emits a RectShape with blur_width > 0 (not translated hard-edge solid fill)
        let mut has_blurred_shadow = false;
        fn find_blur(shapes: &[egui::epaint::Shape], found: &mut bool) {
            for s in shapes {
                match s {
                    egui::epaint::Shape::Rect(rs) if rs.blur_width > 0.0 => *found = true,
                    egui::epaint::Shape::Vec(v) => find_blur(v, found),
                    _ => {}
                }
            }
        }
        for cs in &out_dark.shapes {
            find_blur(std::slice::from_ref(&cs.shape), &mut has_blurred_shadow);
        }
        assert!(has_blurred_shadow || dark_meshes > 0, "expected real diffused shadow in Dark mode");

        // HighContrast mode: must NOT emit blurred shadows
        theme::set_current_theme(theme::AppTheme::HighContrast);
        let ctx_hc = egui::Context::default();
        let out_hc = ctx_hc.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(400.0, 300.0))),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    paint_template_card(ui.painter(), 1, card, &templates::ALL[1], &previews[1], true);
                });
            },
        );
        let mut hc_blur = false;
        for cs in &out_hc.shapes {
            find_blur(std::slice::from_ref(&cs.shape), &mut hc_blur);
        }
        assert!(!hc_blur, "HighContrast mode must omit card shadows");

        theme::set_current_theme(orig);
    }

    #[test]
    fn home_left_rail_uses_mica_tint_when_active_and_opaque_fallback_otherwise() {
        fn find_rail_fill(shapes: &[egui::epaint::Shape], rail_w: f32) -> Option<Color32> {
            for s in shapes {
                match s {
                    egui::epaint::Shape::Rect(rs)
                        if (rs.rect.left() - 0.0).abs() < 1.0
                            && (rs.rect.width() - rail_w).abs() < 1.0
                            && rs.rect.height() >= 600.0
                            && rs.fill != Color32::TRANSPARENT =>
                    {
                        return Some(rs.fill);
                    }
                    egui::epaint::Shape::Vec(v) => {
                        if let Some(c) = find_rail_fill(v, rail_w) {
                            return Some(c);
                        }
                    }
                    _ => {}
                }
            }
            None
        }

        let orig = theme::current_theme();
        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1280.0, 800.0));
        let run_once = |th: theme::AppTheme, mica: bool| -> Color32 {
            theme::set_current_theme(th);
            crate::win_chrome::set_test_mica_active(Some(mica));
            let egui_ctx = egui::Context::default();
            let mut query = String::new();
            let mut thumbs = HashMap::new();
            let out = egui_ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default()
                        .frame(egui::Frame::NONE)
                        .show(ctx, |ui| {
                            let mut hctx = HomePageCtx {
                                has_open_workbook: false,
                                modal_blocking_escape: false,
                                crash_draft_count: 0,
                                home_query: &mut query,
                                recent_entries: &[],
                                home_thumbs: &mut thumbs,
                            };
                            let _ = show_home_page(ui, &mut hctx);
                        });
                },
            );
            crate::win_chrome::set_test_mica_active(None);
            out.shapes
                .iter()
                .find_map(|cs| find_rail_fill(std::slice::from_ref(&cs.shape), 224.0))
                .expect("home left rail fill rect must be painted")
        };

        for th in [theme::AppTheme::Light, theme::AppTheme::Dark, theme::AppTheme::HighContrast] {
            let pal = theme::palette_for(th);
            assert_eq!(run_once(th, false), pal.title_bg);
            let mica_fill = run_once(th, true);
            assert_eq!(mica_fill, pal.rail_bg_mica(true));
            if th == theme::AppTheme::HighContrast {
                assert_eq!(mica_fill.a(), 255);
            } else {
                assert!(mica_fill.a() < 255, "{th:?} rail must be translucent when Mica is active");
            }
        }
        theme::set_current_theme(orig);
    }

    #[test]
    fn home_templates_nav_opens_responsive_financial_gallery_and_launches_template() {
        use egui::accesskit::Role;

        crate::i18n::set_current_lang(crate::i18n::AppLang::ZhCn);
        let egui_ctx = egui::Context::default();
        egui_ctx.enable_accesskit();
        let mut query = String::new();
        let mut thumbs = HashMap::new();

        let click = |pos| {
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ]
        };

        let run_frame = |size: Vec2, events: Vec<egui::Event>, query: &mut String, thumbs: &mut HashMap<PathBuf, Option<egui::TextureHandle>>| {
            let mut acts = Vec::new();
            let out = egui_ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, size)),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default()
                        .frame(egui::Frame::NONE)
                        .show(ctx, |ui| {
                            let mut hctx = HomePageCtx {
                                has_open_workbook: false,
                                modal_blocking_escape: false,
                                crash_draft_count: 0,
                                home_query: query,
                                recent_entries: &[],
                                home_thumbs: thumbs,
                            };
                            acts = show_home_page(ui, &mut hctx);
                        });
                },
            );
            (out, acts)
        };

        let find_btn = |out: &egui::FullOutput, label: &str| -> egui::Pos2 {
            let tree = out.platform_output.accesskit_update.as_ref().unwrap();
            let node = tree
                .nodes
                .iter()
                .map(|(_, n)| n)
                .find(|n| n.role() == Role::Button && n.label() == Some(label))
                .unwrap_or_else(|| panic!("missing Home button `{label}`"));
            let b = node.bounds().unwrap();
            egui::pos2(((b.x0 + b.x1) * 0.5) as f32, ((b.y0 + b.y1) * 0.5) as f32)
        };

        // 1. Click left-rail "模板库" to enter the financial template gallery view.
        let _ = run_frame(Vec2::new(1280.0, 800.0), Vec::new(), &mut query, &mut thumbs);
        let (out_home, _) = run_frame(Vec2::new(1280.0, 800.0), Vec::new(), &mut query, &mut thumbs);
        let tpl_nav = find_btn(&out_home, "模板库");
        let _ = run_frame(Vec2::new(1280.0, 800.0), click(tpl_nav), &mut query, &mut thumbs);
        let (out_gal, _) = run_frame(Vec2::new(1280.0, 800.0), Vec::new(), &mut query, &mut thumbs);

        // 2. Verify all 4 financial showcase templates are exposed as interactive cards.
        for &idx in &templates::FINANCIAL_SHOWCASE_INDICES {
            let _ = find_btn(&out_gal, templates::ALL[idx].display_name());
        }

        // 3. Narrow & short viewport renders cleanly without panicking or clipping scroll view.
        let _ = run_frame(Vec2::new(520.0, 360.0), Vec::new(), &mut query, &mut thumbs);

        // 4. Click "月度收支预算表" (idx 3) and verify CreateFromTemplate(3) is emitted.
        let (out_gal2, _) = run_frame(Vec2::new(1280.0, 800.0), Vec::new(), &mut query, &mut thumbs);
        let budget_pos = find_btn(&out_gal2, "月度收支预算表");
        let (_, acts) = run_frame(Vec2::new(1280.0, 800.0), click(budget_pos), &mut query, &mut thumbs);
        assert!(
            acts.iter().any(|a| matches!(a, HomePageAction::CreateFromTemplate(3))),
            "clicking 月度收支预算表 must emit CreateFromTemplate(3)"
        );
    }
}
