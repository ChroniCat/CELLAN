//! 启动主页（开始页）独立窄接口 UI 模块（M2-3a）。
//!
//! 遵循 `HomePageCtx<'_> -> Vec<HomePageAction>` 动作返回模式：
//! - 读取最近文件、恢复数量与打开标签的协作状态，保留搜索词与缩略图缓存；
//! - 所有打开文档、模板新建、最近记录固定/移除/清理与面板跳转均通过 [`HomePageAction`] 返回给调用方派发；
//! - 本模块生产代码对顶层应用结构体完全不可见（0 反向耦合）。

use std::collections::HashMap;
use std::path::PathBuf;

use eframe::egui::{self, Align2, Color32, FontId, Rect, Sense, Stroke, Vec2};

use crate::collab_session::TabCollabBadge;
use crate::i18n::pick;
use crate::recent;
use crate::ui_icons::{self, Icon};
use crate::{HomeRecentEntry, my_templates, paint_fitted_label, templates, theme, ui_kit, update};

mod recent_menu;
use recent_menu::RecentMenu;

#[derive(Debug)]
pub(crate) enum HomePageAction {
    OpenAbout,
    OpenOptions,
    OpenBackupCenter,
    ReviewDrafts,
    TogglePin(PathBuf),
    RemoveRecent(PathBuf),
    PruneMissingRecent,
    OpenAiFromHome,
    OpenMembersFromHome,
    ReturnToWorkbook,
    ResumeSession(u64),
    OpenRecent(PathBuf),
    RenameRecent(PathBuf),
    RecentShell(PathBuf, recent::ShellAction),
    CopyRecentFile(PathBuf),
    CopyRecentText(String),
    SearchBackups(PathBuf),
    RelinkRecent(PathBuf),
    CreateFromTemplate(usize),
    MyTemplate(my_templates::Event),
    AddTemplateFiles,
    OpenDialog,
}

/// 来自已打开的标签。只保留显示信息与重新定位所需的文档标识。
pub(crate) struct HomeSession {
    pub(crate) uid: u64,
    pub(crate) title: String,
    pub(crate) badge: TabCollabBadge,
}

pub(crate) struct HomePageCtx<'a> {
    pub(crate) has_open_workbook: bool,
    pub(crate) active_doc_name: Option<&'a str>,
    pub(crate) modal_blocking_escape: bool,
    pub(crate) crash_draft_count: usize,
    pub(crate) sessions: &'a [HomeSession],
    pub(crate) home_query: &'a mut String,
    pub(crate) recent_entries: &'a [HomeRecentEntry],
    pub(crate) home_thumbs: &'a mut HashMap<PathBuf, Option<egui::TextureHandle>>,
    pub(crate) thumb_worker: &'a mut recent::ThumbnailWorker,
    /// 用户自己的模板，最近用过的在前。
    pub(crate) my_templates: &'a [my_templates::Item],
    /// 正在后台添加或改动模板。
    pub(crate) templates_busy: bool,
}

fn view_mode_id() -> egui::Id {
    egui::Id::new("home_page_view_mode")
}

/// 下次显示首页时直接进入模板库。
pub(crate) fn show_templates(ctx: &egui::Context) {
    ctx.data_mut(|d| d.insert_temp(view_mode_id(), 1u8));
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

/// 首页优先显示最近记录，模板库由左侧导航进入。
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
    ctx.thumb_worker.poll_uploads(
        ui.ctx(),
        ctx.home_thumbs,
        recent::THUMB_UPLOAD_BUDGET_PER_FRAME,
    );
    crate::app_state::prune_home_thumbs(ctx.home_thumbs, ctx.recent_entries);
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
    let mut action = None;
    let mut new_template: Option<usize> = None;

    let view_id = view_mode_id();
    let mut view_mode: u8 = ui.ctx().data(|d| d.get_temp::<u8>(view_id).unwrap_or(0));

    if ctx.home_query.is_empty() {
        if let Ok(q) = std::env::var("SC_HOME_QUERY") {
            if !q.is_empty() {
                *ctx.home_query = q;
            }
        }
    }
    let search_id = egui::Id::new("home_search");
    let mut menu = RecentMenu::take(ui.ctx());
    // 卡片菜单打开时，Esc 只关菜单。
    let card_menu = view_mode == 1 && (ui.memory(|m| m.any_popup_open()) || ui.ctx().is_context_menu_open());
    if menu.is_none() && !card_menu && !ctx.modal_blocking_escape
        && ui.input(|i| i.key_pressed(egui::Key::Escape))
        && !ui_kit::text_edit_ime_busy(ui.ctx(), search_id)
        && !ui_kit::text_edit_context_menu_open(ui.ctx(), search_id)
    {
        if view_mode == 1 {
            view_mode = 0;
        } else if !ctx.home_query.is_empty() {
            ctx.home_query.clear();
        } else if ctx.has_open_workbook {
            action = Some(HomePageAction::ReturnToWorkbook);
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
        (crate::i18n::pick("最近打开", "Recent"), 0usize),
        (crate::i18n::pick("AI 助手", "AI Assistant"), 3),
        (crate::i18n::pick("局域网协作", "LAN Collab"), 4),
        (crate::i18n::pick("模板库", "Templates"), 5),
        (crate::i18n::pick("备份中心", "Backup Center"), 6),
    ];
    // 为底部设置和版本预留空间。高缩放下还有「返回当前表格」时也不能重叠。
    let show_doc_header = ctx.has_open_workbook && !mini_rail && rail.height() >= 420.0;
    let rows = if ctx.has_open_workbook { 6.0 } else { 5.0 };
    let extra = if show_doc_header {
        34.0
    } else if ctx.has_open_workbook {
        18.0
    } else {
        0.0
    };
    let step = ((rail.height() - 116.0 - extra) / rows).clamp(31.0, 42.0);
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
            Vec2::new(rail_w - rail_pad * 2.0, step - 4.0),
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
            paint_fitted_label(&p, Rect::from_min_max(row.min + Vec2::new(38.0, 0.0),
                row.max - Vec2::new(4.0, 0.0)), label, FontId::proportional(12.0), pal.text);
        }
        ui_kit::tab_focus_ring(ui, &r, row, 8.0, active);
        if r.clicked() {
            match kind {
                0 => view_mode = 0,
                3 => action = Some(HomePageAction::OpenAiFromHome),
                4 => action = Some(HomePageAction::OpenMembersFromHome),
                5 => view_mode = 1,
                6 => action = Some(HomePageAction::OpenBackupCenter),
                _ => {}
            }
        }
        y += step;
    }
    if ctx.has_open_workbook {
        y += 8.0;
        p.line_segment(
            [
                egui::pos2(rail.left() + 16.0, y),
                egui::pos2(rail.right() - 16.0, y),
            ],
            Stroke::new(1.0_f32, pal.chrome_separator()),
        );
        if show_doc_header {
            y += 14.0;
            p.text(
                egui::pos2(rail.left() + rail_pad + 10.0, y),
                Align2::LEFT_CENTER,
                crate::i18n::pick("当前文档", "Current Document"),
                FontId::proportional(crate::tokens::text::SMALL),
                pal.text_weak,
            );
            y += 12.0;
        } else {
            y += 10.0;
        }
        let back_card = Rect::from_min_size(
            egui::pos2(rail.left() + rail_pad, y),
            Vec2::new(rail_w - rail_pad * 2.0, step - 4.0),
        );
        let rb = ui.interact(back_card, egui::Id::new("home_nav_return"), Sense::click());
        let rb_hov = ui_kit::anim_hover(ui.ctx(), rb.id.with("hov"), rb.hovered());
        // 降级为次级轻量导航行：常态无白底卡片（避免与上方激活项竞争视觉焦点），hover 显示浅底
        let back_bg = ui_kit::lerp_color(Color32::TRANSPARENT, rail_hover, rb_hov);
        let back_border = if is_hc {
            ui_kit::lerp_color(pal.card_border, pal.accent, rb_hov)
        } else {
            Color32::TRANSPARENT
        };
        if back_bg != Color32::TRANSPARENT || back_border != Color32::TRANSPARENT {
            p.rect(
                back_card,
                8.0,
                back_bg,
                if back_border != Color32::TRANSPARENT {
                    Stroke::new(1.0_f32, back_border)
                } else {
                    Stroke::NONE
                },
                egui::StrokeKind::Inside,
            );
        }
        if rb.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        let ret_lbl_owned: String;
        let ret_lbl: &str = if let Some(name) = ctx.active_doc_name.filter(|s| !s.trim().is_empty()) {
            ret_lbl_owned = if crate::i18n::is_en() {
                format!("Back to {name}")
            } else {
                format!("返回 {name}")
            };
            &ret_lbl_owned
        } else {
            crate::i18n::pick("返回当前表格", "Back to Workbook")
        };
        ui_kit::a11y_name(&rb, ret_lbl, true, None);
        let arrow_c = egui::pos2(
            if mini_rail {
                back_card.center().x
            } else {
                back_card.left() + 20.0
            },
            back_card.center().y,
        );
        let arrow_ink = if is_hc {
            pal.accent
        } else {
            ui_kit::lerp_color(pal.text_weak, pal.accent, rb_hov)
        };
        let arrow_st = Stroke::new(1.6_f32, arrow_ink);
        let tip = egui::pos2(arrow_c.x - 4.5, arrow_c.y);
        p.add(egui::epaint::Shape::Path(egui::epaint::PathShape::line(
            vec![
                egui::pos2(arrow_c.x - 0.5, arrow_c.y - 3.8),
                tip,
                egui::pos2(arrow_c.x - 0.5, arrow_c.y + 3.8),
            ],
            arrow_st,
        )));
        p.line_segment(
            [egui::pos2(tip.x + 0.8, arrow_c.y), egui::pos2(arrow_c.x + 4.8, arrow_c.y)],
            arrow_st,
        );
        if mini_rail {
            rb.clone().on_hover_text(ret_lbl);
        } else {
            let lbl_ink = if is_hc {
                pal.text
            } else {
                ui_kit::lerp_color(pal.text, pal.accent, rb_hov)
            };
            paint_fitted_label(
                &p,
                Rect::from_min_max(back_card.min + Vec2::new(36.0, 0.0), back_card.max - Vec2::new(6.0, 0.0)),
                ret_lbl,
                FontId::proportional(crate::tokens::text::BODY),
                lbl_ink,
            );
            rb.clone().on_hover_text(ret_lbl);
        }
        ui_kit::focus_ring(ui, &rb, back_card, 8.0);
        if rb.clicked() {
            action = Some(HomePageAction::ReturnToWorkbook);
        }
        y += step;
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
        Icon::Settings,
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
        action = Some(HomePageAction::OpenOptions);
    }

    let rf = ui.interact(foot_card, egui::Id::new("home_rail_about"), Sense::click());
    let rf_hov = ui_kit::anim_hover(ui.ctx(), rf.id.with("hov"), rf.hovered());
    p.rect_filled(foot_card, 8.0, ui_kit::lerp_color(Color32::TRANSPARENT, rail_hover, rf_hov));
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
        action = Some(HomePageAction::OpenAbout);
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
        let picked = draw_home_templates_gallery(ui, gallery_rect, pal, &mut view_mode, ctx);
        if matches!(
            picked,
            Some(HomePageAction::CreateFromTemplate(_) | HomePageAction::MyTemplate(my_templates::Event::Use(_)))
        ) {
            view_mode = 0;
        }
        action = action.or(picked);
    } else {
        let content = Rect::from_min_max(
            egui::pos2(left, top),
            egui::pos2(left + content_w, main.bottom() - margin),
        );
        action = action.or(draw_home_files(ui, content, pal, ctx, &mut menu, &mut view_mode));
    }

    ui.ctx().data_mut(|d| d.insert_temp(view_id, view_mode));
    if let Ok(v) = std::env::var("SC_HOME_TEMPLATE")
        && let Ok(k) = v.parse::<usize>()
        && k < templates::ALL.len()
    {
        new_template = Some(k);
    }
    action.or_else(|| new_template.map(HomePageAction::CreateFromTemplate)).into_iter().collect()
}

/// 文件操作在空态和有记录时共用同一对按钮。窄窗先收短文案，再只显示图标。
fn file_actions(ui: &mut egui::Ui, area: Rect, pal: theme::ThemePalette) -> Option<HomePageAction> {
    let gap = 8.0;
    let width = ((area.width() - gap) * 0.5).clamp(1.0, 142.0);
    let mut action = None;
    for (is_open, icon, label, short, id, kind) in [
        (
            true,
            Icon::Open,
            pick("打开本地文件", "Open Local File"),
            pick("打开", "Open"),
            egui::Id::new(("home_quick", 1usize)),
            HomePageAction::OpenDialog,
        ),
        (
            false,
            Icon::Plus,
            pick("空白工作簿", "Blank Workbook"),
            pick("新建", "New"),
            egui::Id::new(("home_tpl", 0usize)),
            HomePageAction::CreateFromTemplate(0),
        ),
    ] {
        let right = area.right() - if is_open { width + gap } else { 0.0 };
        let rect = Rect::from_min_size(egui::pos2(right - width, area.top()), Vec2::new(width, area.height()));
        let r = ui.interact(rect, id, Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand);
        let hover = ui_kit::anim_hover(ui.ctx(), r.id.with("hover"), r.hovered());
        let (fill, ink, border) = if is_open {
            (ui_kit::lerp_color(pal.accent, pal.accent_hover, hover), pal.on_accent(), Stroke::NONE)
        } else {
            (
                ui_kit::lerp_color(pal.card_bg, pal.hover, hover),
                pal.text,
                Stroke::new(1.0_f32, ui_kit::lerp_color(pal.card_border, pal.accent, hover)),
            )
        };
        let p = ui.painter_at(rect);
        p.rect(rect, 7.0, fill, border, egui::StrokeKind::Inside);
        let font = ui_kit::medium_in(ui.ctx(), 13.0);
        let galley = [label, short]
            .into_iter()
            .map(|s| p.layout_no_wrap(s.to_owned(), font.clone(), ink))
            .find(|g| g.size().x + 35.0 <= width);
        let used = 16.0 + galley.as_ref().map_or(0.0, |g| g.size().x + 7.0);
        let center = rect.center() + Vec2::new((16.0 - used) * 0.5, 0.0);
        ui_icons::draw_mono(&p, Rect::from_center_size(center, Vec2::splat(16.0)), icon, ink);
        if let Some(g) = galley {
            p.galley(center + Vec2::new(15.0, -g.size().y * 0.5), g, ink);
        }
        ui_kit::a11y_name(&r, label, true, None);
        if is_open && r.has_focus() {
            p.rect_stroke(rect.shrink(3.0), 4.0, Stroke::new(1.5_f32, ink), egui::StrokeKind::Inside);
        } else {
            ui_kit::focus_ring(ui, &r, rect, 7.0);
        }
        if r.on_hover_text(format!("{label}  {}", if is_open { "Ctrl+O" } else { "Ctrl+N" })).clicked() {
            action = Some(kind);
        }
    }
    action
}

fn draw_home_files(
    ui: &mut egui::Ui,
    rect: Rect,
    pal: theme::ThemePalette,
    ctx: &mut HomePageCtx<'_>,
    menu: &mut Option<RecentMenu>,
    view_mode: &mut u8,
) -> Option<HomePageAction> {
    let roomy = rect.height() >= 430.0;
    let header = Rect::from_min_size(rect.min, Vec2::new(rect.width(), 36.0));
    let empty = ctx.recent_entries.is_empty() && ctx.home_query.is_empty();
    let title = pick("最近打开", "Recent");
    let p = ui.painter().clone();
    let caption = p.text(
        header.left_center(),
        Align2::LEFT_CENTER,
        title,
        ui_kit::ui_bold_in(
            ui.ctx(),
            if rect.width() < 420.0 {
                crate::tokens::text::H1
            } else {
                crate::tokens::text::DISPLAY
            },
        ),
        pal.text,
    );
    let mut action = None;
    if !empty {
        let mut start = caption.right() + 12.0;
        if rect.width() >= 474.0 {
            let count = p.text(
                egui::pos2(start, header.center().y),
                Align2::LEFT_CENTER,
                ctx.recent_entries.len().to_string(),
                FontId::proportional(crate::tokens::text::H2),
                pal.text_weak,
            );
            start = count.right() + 12.0;
        }
        action = file_actions(ui, Rect::from_min_max(egui::pos2(start, header.top()), header.max), pal);
    }

    let mut top = header.bottom() + if roomy { 18.0 } else { 8.0 };
    if ctx.crash_draft_count != 0 {
        let n = ctx.crash_draft_count;
        let label = if crate::i18n::is_en() {
            if n == 1 { "1 recoverable draft".to_owned() } else { format!("{n} recoverable drafts") }
        } else {
            format!("有 {n} 份草稿可恢复")
        };
        let notice = Rect::from_min_size(egui::pos2(rect.left(), top), Vec2::new(rect.width(), 36.0));
        if resume_row(
            ui,
            notice,
            egui::Id::new("home_drafts"),
            &label,
            pick("查看草稿", "Review"),
            Icon::Revision,
            true,
            pal,
        ) {
            action = Some(HomePageAction::ReviewDrafts);
        }
        top = notice.bottom() + 6.0;
    }
    if !ctx.sessions.is_empty() {
        // 限制协作区高度，后台打开多个共享工作簿时仍给文件列表留出空间。
        let visible = if roomy { 2 } else { 1 };
        let height = ctx.sessions.len().min(visible) as f32 * 38.0;
        let notice = Rect::from_min_size(egui::pos2(rect.left(), top), Vec2::new(rect.width(), height));
        let mut list =
            ui.new_child(egui::UiBuilder::new().max_rect(notice).layout(egui::Layout::top_down(egui::Align::Min)));
        list.spacing_mut().item_spacing = Vec2::ZERO;
        egui::ScrollArea::vertical()
            .id_salt("home_live_sessions")
            .auto_shrink([false, false])
            .max_height(height)
            .show(&mut list, |ui| {
                for session in ctx.sessions {
                    let Some(status) = session.badge.tooltip_suffix(crate::i18n::is_en()) else { continue };
                    let (row, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 38.0), Sense::hover());
                    if resume_row(
                        ui,
                        row.shrink2(Vec2::new(0.0, 1.0)),
                        egui::Id::new(("home_session", session.uid)),
                        &session.title,
                        &status,
                        Icon::Share,
                        session.badge == TabCollabBadge::Disconnected,
                        pal,
                    ) {
                        action = Some(HomePageAction::ResumeSession(session.uid));
                    }
                }
            });
        top = notice.bottom() + 6.0;
    }
    // 只有存过模板的人才看到这一行，矮窗口和搜索时把位置留给文件。
    if roomy && !ctx.my_templates.is_empty() && ctx.home_query.is_empty() {
        let row = Rect::from_min_size(
            egui::pos2(rect.left(), top),
            Vec2::new(rect.width(), my_templates::HOME_ROW_H),
        );
        match my_templates::home_row(ui, row, ctx.my_templates) {
            Some(my_templates::HomeEvent::Use(file)) => {
                action = Some(HomePageAction::MyTemplate(my_templates::Event::Use(file)));
            }
            Some(my_templates::HomeEvent::All) => *view_mode = 1,
            None => {}
        }
        top = row.bottom() + 6.0;
    }
    let content = Rect::from_min_max(egui::pos2(rect.left(), top), rect.max);
    if empty {
        p.hline(content.x_range(), top, Stroke::new(1.0_f32, pal.chrome_separator()));
        let next = first_use(ui, content, pal);
        return action.or(next);
    }

    let list = recent_toolbar(ui, content, pal, ctx, &mut action);
    let query = ctx.home_query.trim().to_lowercase();
    let mut rows: Vec<_> =
        ctx.recent_entries.iter().filter(|row| query.is_empty() || row.lower_haystack.contains(&query)).collect();
    if rows.is_empty() {
        let mid = list.center();
        let p = ui.painter_at(list);
        ui_kit::paint_medium(
            &p,
            mid - Vec2::new(0.0, 11.0),
            Align2::CENTER_CENTER,
            pick("没有匹配的文件", "No matching files"),
            15.0,
            pal.text,
        );
        p.text(
            mid + Vec2::new(0.0, 13.0),
            Align2::CENTER_CENTER,
            pick("换个文件名或目录，或按 Esc 清除搜索", "Try another name or press Esc to clear"),
            FontId::proportional(12.0),
            pal.text_weak,
        );
    } else {
        // 按原顺序展示两个分组，即使后台元信息尚未返回也不会改变同组文件次序。
        rows.sort_by_key(|row| !row.pinned);
        let next = recent_list(ui, list, pal, &rows, ctx.home_thumbs, ctx.thumb_worker, menu);
        if let Some(menu) = menu.take()
            && !ctx.modal_blocking_escape
            && let Some(ent) = rows.iter().find(|e| e.path == menu.path)
        {
            return menu.show(ui, ent, ctx.home_query.is_empty());
        }
        action = action.or(next);
    }
    action
}

fn resume_row(
    ui: &mut egui::Ui,
    rect: Rect,
    id: egui::Id,
    title: &str,
    status: &str,
    icon: Icon,
    warn: bool,
    pal: theme::ThemePalette,
) -> bool {
    let p = ui.painter_at(rect);
    let resp = ui.interact(rect, id, Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand);
    let (fill, ink) = if warn { (pal.warn_bg, pal.warn_fg) } else { (pal.accent_tint, pal.accent) };
    let t = ui_kit::anim_hover(ui.ctx(), id.with("hover"), resp.hovered());
    p.rect_filled(rect, 6.0, ui_kit::lerp_color(fill, ink, 0.08 * t));
    ui_icons::draw_mono(
        &p,
        Rect::from_center_size(rect.left_center() + Vec2::new(18.0, 0.0), Vec2::splat(16.0)),
        icon,
        ink,
    );
    let font = ui_kit::medium_in(ui.ctx(), 12.0);
    let status_w = p.layout_no_wrap(status.to_owned(), font.clone(), ink).size().x.min(rect.width() * 0.48);
    let x = rect.right() - 26.0 - status_w;
    paint_fitted_label(
        &p,
        Rect::from_min_max(rect.min + Vec2::new(34.0, 0.0), egui::pos2(x - 8.0, rect.bottom())),
        title,
        font.clone(),
        pal.text,
    );
    paint_fitted_label(
        &p,
        Rect::from_min_max(egui::pos2(x, rect.top()), rect.max - Vec2::new(24.0, 0.0)),
        status,
        font,
        ink,
    );
    let tip = rect.right_center() - Vec2::new(12.0, 0.0);
    let arrow = Stroke::new(1.5_f32, ink);
    p.line_segment([tip - Vec2::new(4.0, 4.0), tip], arrow);
    p.line_segment([tip, tip + Vec2::new(-4.0, 4.0)], arrow);
    let label = format!("{title} · {status}");
    ui_kit::a11y_name(&resp, &label, true, None);
    ui_kit::focus_ring(ui, &resp, rect, 6.0);
    resp.on_hover_text(label).clicked()
}

/// 冷启动没有记录，保留工作簿拖放提示和两个实际操作。搜索无结果走独立分支。
fn first_use(ui: &mut egui::Ui, rect: Rect, pal: theme::ThemePalette) -> Option<HomePageAction> {
    let p = ui.painter_at(rect);
    let dragging = ui.input(|i| !i.raw.hovered_files.is_empty());
    if dragging {
        p.rect(
            rect.shrink(4.0),
            10.0,
            pal.accent_tint,
            Stroke::new(1.5_f32, pal.accent),
            egui::StrokeKind::Inside,
        );
    }
    let illustrated = rect.width() >= 246.0 && rect.height() >= 278.0;
    let h = if illustrated { 246.0 } else { 104.0 };
    let mut y = rect.center().y - h * 0.5 - ((rect.height() - h) * 0.07).clamp(0.0, 28.0);
    let x = rect.center().x;
    if illustrated {
        paint_empty_sheet(&p, egui::pos2(x, y + 57.0), pal);
        y += 142.0;
    }
    p.text(
        egui::pos2(x, y + 14.0),
        Align2::CENTER_CENTER,
        pick("开始使用", "Get Started"),
        ui_kit::ui_bold_in(
            ui.ctx(),
            if illustrated {
                crate::tokens::text::DISPLAY
            } else {
                crate::tokens::text::H1
            },
        ),
        pal.text,
    );
    let hint = if dragging {
        pick("松开鼠标以打开工作簿", "Drop to open your workbook")
    } else if rect.width() < 372.0 {
        pick("可以直接把工作簿拖到这里", "Drop a workbook here")
    } else {
        pick("拖入工作簿即可打开，下次可从最近列表继续。", "Drop a workbook here to add it to your recent files.")
    };
    p.text(egui::pos2(x, y + 44.0), Align2::CENTER_CENTER, hint, FontId::proportional(13.0), pal.text_weak);
    let buttons = Rect::from_center_size(egui::pos2(x, y + 87.0), Vec2::new(rect.width().min(292.0), 36.0));
    file_actions(ui, buttons, pal)
}

/// 用主题色绘制文件和活动选区，不依赖位图或示例文件。
fn paint_empty_sheet(p: &egui::Painter, center: egui::Pos2, pal: theme::ThemePalette) {
    let teal = if pal.theme == theme::AppTheme::HighContrast {
        pal.accent
    } else if pal.theme.is_dark() {
        ui_kit::BRAND_AQUA_LIGHT
    } else {
        ui_kit::lerp_color(ui_kit::BRAND_AQUA, ui_kit::BRAND_MINT, 0.52)
    };
    let sheet = Rect::from_center_size(center + Vec2::new(0.0, 4.0), Vec2::new(150.0, 95.0));
    let back = sheet.translate(Vec2::new(12.0, -11.0));
    p.rect_filled(back, 8.0, ui_kit::lerp_color(pal.page_bg, teal, 0.19));
    paint_home_card_shadow(p, pal, sheet, 8.0, 0.0);
    p.rect(sheet, 8.0, pal.card_bg, Stroke::new(1.0_f32, pal.accent_border()), egui::StrokeKind::Inside);
    p.rect_filled(
        Rect::from_min_size(sheet.min, Vec2::new(sheet.width(), 18.0)),
        egui::CornerRadius { nw: 8, ne: 8, sw: 0, se: 0 },
        pal.accent,
    );
    let at = |x, y| sheet.min + Vec2::new(x, y);
    p.rect_filled(Rect::from_min_size(at(10.0, 7.0), Vec2::new(35.0, 4.0)), 2.0, pal.on_accent());
    let line = Stroke::new(1.0_f32, pal.grid_line);
    for i in 0..4 {
        let x = 30.0 * (i + 1) as f32;
        let y = 18.0 + 15.0 * (i + 1) as f32;
        p.line_segment([at(x, 18.0), at(x, 94.0)], line);
        p.line_segment([at(1.0, y), at(149.0, y)], line);
    }
    let selection = Rect::from_min_max(at(30.0, 33.0), at(90.0, 63.0));
    p.rect(selection, 2.0, pal.accent_tint, Stroke::new(1.6_f32, pal.accent), egui::StrokeKind::Middle);
    p.rect_filled(Rect::from_center_size(selection.max, Vec2::splat(5.0)), 1.0, pal.accent);
    for (i, height) in [12.0, 21.0, 31.0].into_iter().enumerate() {
        p.rect_filled(
            Rect::from_min_size(at(103.0 + 12.0 * i as f32, 78.0 - height), Vec2::new(7.0, height)),
            2.0,
            teal,
        );
    }
    let badge = at(-3.0, 78.0);
    p.circle_filled(badge, 18.0, pal.accent);
    ui_icons::draw_mono(p, Rect::from_center_size(badge, Vec2::splat(19.0)), Icon::Plus, pal.on_accent());
}

fn recent_toolbar(
    ui: &mut egui::Ui,
    rect: Rect,
    pal: theme::ThemePalette,
    ctx: &mut HomePageCtx<'_>,
    action: &mut Option<HomePageAction>,
) -> Rect {
    let p = ui.painter_at(rect);
    let show_prune = rect.width() >= 277.0;
    let reserve = if !show_prune {
        0.0
    } else if crate::i18n::is_en() {
        108.0
    } else {
        85.0
    };
    let width = (rect.width() - reserve).clamp(1.0, 360.0);
    let sb = Rect::from_min_size(rect.min, Vec2::new(width, 32.0));
    p.rect(sb, 6.0, pal.card_bg, Stroke::new(1.0_f32, pal.card_border), egui::StrokeKind::Inside);
    ui_icons::draw_mono(
        &p,
        Rect::from_center_size(sb.left_center() + Vec2::new(17.0, 0.0), Vec2::splat(15.0)),
        Icon::Find,
        pal.text_weak,
    );
    let search_id = egui::Id::new("home_search");
    let text = Rect::from_min_max(sb.min + Vec2::new(30.0, 2.0), sb.max - Vec2::new(28.0, 2.0));
    let mut inner = ui
        .new_child(egui::UiBuilder::new().max_rect(text).layout(egui::Layout::left_to_right(egui::Align::Center)));
    inner.set_clip_rect(text.intersect(ui.clip_rect()));
    let hint = if text.width() < 170.0 {
        pick("搜索文件", "Search files")
    } else {
        pick("搜索文件名或目录", "Search file name or folder")
    };
    let edit = ui_kit::singleline_edit_with_id(&mut inner, search_id, ctx.home_query, |te| {
        te.frame(false)
            .margin(egui::Margin::symmetric(0, 4))
            .desired_width(text.width().max(1.0))
            .font(FontId::proportional(12.0))
            .hint_text(egui::RichText::new(hint).size(12.0).color(pal.text_weak))
    });
    if edit.has_focus() {
        p.rect_stroke(sb, 6.0, Stroke::new(1.5_f32, pal.accent), egui::StrokeKind::Inside);
    }
    if !ctx.home_query.is_empty() {
        let xr = Rect::from_center_size(sb.right_center() - Vec2::new(15.0, 0.0), Vec2::splat(23.0));
        let x = ui
            .interact(xr, egui::Id::new("home_search_clear"), Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand);
        let label = pick("清除搜索", "Clear search");
        ui_kit::a11y_name(&x, label, true, None);
        if x.hovered() {
            p.rect_filled(xr, 4.0, pal.hover);
        }
        ui_icons::draw_mono(&p, xr.shrink(5.0), Icon::Close, pal.text_weak);
        ui_kit::focus_ring(ui, &x, xr, 4.0);
        if x.on_hover_text(label).clicked() {
            ctx.home_query.clear();
            edit.request_focus();
        }
    }
    // 文件清理作用于整个最近列表，搜索期间不把它显示成只清理搜索结果的操作。
    if show_prune && ctx.home_query.is_empty() {
        let r = Rect::from_min_size(
            egui::pos2(rect.right() - reserve + 8.0, rect.top() + 2.0),
            Vec2::new(reserve - 8.0, 28.0),
        );
        let resp = ui
            .interact(r, egui::Id::new("home_prune_recent"), Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand);
        let label = pick("清理失效", "Clean Missing");
        if resp.hovered() {
            p.rect_filled(r, 5.0, pal.hover_on_page);
        }
        p.text(
            r.center(),
            Align2::CENTER_CENTER,
            label,
            FontId::proportional(12.0),
            if resp.hovered() { pal.text } else { pal.text_weak },
        );
        ui_kit::a11y_name(&resp, label, true, None);
        ui_kit::focus_ring(ui, &resp, r, 5.0);
        if resp
            .on_hover_text(pick(
                "从列表移除文件已不存在的记录，保留已固定和暂时无法访问的记录",
                "Remove entries whose files no longer exist. Pinned and unreachable entries are kept.",
            ))
            .clicked()
        {
            *action = Some(HomePageAction::PruneMissingRecent);
        }
    }
    Rect::from_min_max(egui::pos2(rect.left(), sb.bottom() + 10.0), rect.max)
}

fn recent_list(
    ui: &mut egui::Ui,
    rect: Rect,
    pal: theme::ThemePalette,
    entries: &[&HomeRecentEntry],
    thumbs: &mut HashMap<PathBuf, Option<egui::TextureHandle>>,
    thumb_worker: &mut recent::ThumbnailWorker,
    menu: &mut Option<RecentMenu>,
) -> Option<HomePageAction> {
    let p = ui.painter_at(rect);
    let mut action = None;
    let mut body = rect;
    let has_pins = entries.first().is_some_and(|e| e.pinned);
    // 与标题行共用列边界，极窄窗口才将位置移到文件名下方。
    let location_x = (rect.width() >= 460.0).then(|| rect.left() + (rect.width() * 0.42).max(216.0));
    let show_size = rect.width() >= 580.0;
    let show_time = rect.width() >= 385.0;
    if rect.height() >= 155.0 {
        let y = rect.top() + 15.0;
        let label = |x, align, s| {
            p.text(egui::pos2(x, y), align, s, FontId::proportional(11.0), pal.text_weak);
        };
        label(rect.left() + 12.0, Align2::LEFT_CENTER, pick("文件名称", "Name"));
        if let Some(x) = location_x {
            label(x, Align2::LEFT_CENTER, pick("所在位置", "Location"));
        }
        if show_size {
            label(rect.right() - 190.0, Align2::RIGHT_CENTER, pick("大小", "Size"));
        }
        if show_time {
            label(rect.right() - 84.0, Align2::RIGHT_CENTER, pick("修改时间", "Modified"));
        }
        body.min.y += 30.0;
    }
    let group_headers = if has_pins && rect.height() >= 125.0 {
        entries
            .iter()
            .enumerate()
            .filter(|&(i, ent)| i == 0 || entries[i - 1].pinned != ent.pinned)
            .count()
    } else {
        0
    };
    let natural_h = (entries.len() as f32 * 52.0 + group_headers as f32 * 26.0 + 2.0).max(54.0);
    body.max.y = (body.min.y + natural_h).min(rect.bottom());
    let mut list =
        ui.new_child(egui::UiBuilder::new().max_rect(body).layout(egui::Layout::top_down(egui::Align::Min)));
    list.spacing_mut().item_spacing = Vec2::ZERO;
    p.rect(
        body,
        8.0,
        pal.card_bg,
        if pal.theme == theme::AppTheme::HighContrast {
            Stroke::new(1.0_f32, pal.card_border)
        } else {
            Stroke::NONE
        },
        egui::StrokeKind::Inside,
    );
    // 真正的滚动区可拖动滚动条；行和操作按钮由同一裁剪区命中。
    egui::ScrollArea::vertical().id_salt("home_recent_scroll").auto_shrink([false, false]).show(&mut list, |ui| {
        for (i, &ent) in entries.iter().enumerate() {
            let starts_group = i == 0 || entries[i - 1].pinned != ent.pinned;
            if has_pins && starts_group && rect.height() >= 125.0 {
                let (strip, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 26.0), Sense::hover());
                let label =
                    if ent.pinned { pick("已固定", "Pinned") } else { pick("其他文件", "Other files") };
                let ink = if ent.pinned { pal.accent } else { pal.text_weak };
                let g = ui.painter().text(
                    strip.left_center() + Vec2::new(12.0, 1.0),
                    Align2::LEFT_CENTER,
                    label,
                    ui_kit::medium_in(ui.ctx(), 11.0),
                    ink,
                );
                ui.painter().hline(
                    g.right() + 10.0..=strip.right() - 12.0,
                    strip.center().y,
                    Stroke::new(1.0_f32, pal.hover),
                );
            }
            let (row, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 52.0), Sense::hover());
            if !ui.is_rect_visible(row) {
                continue;
            }
            if !starts_group {
                ui.painter().hline(
                    row.left() + 12.0..=row.right() - 12.0,
                    row.top(),
                    Stroke::new(1.0_f32, pal.hover),
                );
            }
            action = action.take().or(recent_row(
                ui,
                row,
                pal,
                ent,
                thumbs,
                thumb_worker,
                location_x,
                show_size,
                show_time,
                menu,
            ));
        }
    });
    action
}

fn recent_row(
    ui: &mut egui::Ui,
    row: Rect,
    pal: theme::ThemePalette,
    ent: &HomeRecentEntry,
    thumbs: &mut HashMap<PathBuf, Option<egui::TextureHandle>>,
    thumb_worker: &mut recent::ThumbnailWorker,
    location_x: Option<f32>,
    show_size: bool,
    show_time: bool,
    menu: &mut Option<RecentMenu>,
) -> Option<HomePageAction> {
    let path = &ent.path;
    let pin_btn = Rect::from_center_size(row.right_center() - Vec2::new(54.0, 0.0), Vec2::splat(28.0));
    let rm_btn = pin_btn.translate(Vec2::new(30.0, 0.0));
    // 开文件与固定/移除为三个不重叠的点击区，避免快速移入按钮的首帧误开文件。
    let open = Rect::from_min_max(row.min, egui::pos2(pin_btn.left() - 2.0, row.bottom()));
    let r = ui
        .interact(open, egui::Id::new(("home_row", path)), Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    let bp = ui.painter_at(row);
    let over_row = ui.rect_contains_pointer(row);
    let active = menu.as_ref().map_or(over_row, |m| m.path == *path);
    let row_hov = ui_kit::anim_hover(ui.ctx(), r.id.with("hov"), active);
    if row_hov > 0.0 {
        bp.rect_filled(
            row.shrink2(Vec2::new(3.0, 1.0)),
            6.0,
            ui_kit::lerp_color(Color32::TRANSPARENT, pal.hover, row_hov),
        );
    }
    let box_r = Rect::from_center_size(row.left_center() + Vec2::new(30.0, 0.0), Vec2::splat(34.0));
    paint_recent_thumbnail(&bp, box_r, pal, ent, thumbs, thumb_worker);
    let name_x = box_r.right() + 11.0;
    let end_x = row.right()
        - if show_size {
            268.0
        } else if show_time {
            183.0
        } else {
            75.0
        };
    let (name_cell, dir_cell) = if let Some(x) = location_x {
        (
            Rect::from_min_max(egui::pos2(name_x, row.top()), egui::pos2(x - 12.0, row.bottom())),
            Rect::from_min_max(egui::pos2(x, row.top()), egui::pos2(end_x, row.bottom())),
        )
    } else {
        let split = row.center().y + 1.0;
        (
            Rect::from_min_max(egui::pos2(name_x, row.top() + 6.0), egui::pos2(end_x, split)),
            Rect::from_min_max(egui::pos2(name_x, split), egui::pos2(end_x, row.bottom() - 6.0)),
        )
    };
    paint_fitted_label(&bp, name_cell, &ent.name, ui_kit::medium_in(ui.ctx(), 13.0), pal.text);
    let path_text = path.display().to_string();
    let dir = path.parent().map(|d| d.to_string_lossy());
    let dir = dir.as_deref().unwrap_or(&ent.short_dir);
    let dir = dir.strip_prefix(r"\\?\").unwrap_or(dir);
    let font = FontId::proportional(11.0);
    let dir_w = bp.layout_no_wrap(dir.to_owned(), font.clone(), pal.text_weak).size().x;
    let subtitle = if dir_w <= dir_cell.width() || ent.short_dir.is_empty() { dir } else { &ent.short_dir };
    let network =
        (ent.size_txt == "共享盘" && !show_size && dir_cell.width() >= 125.0)
            .then(|| format!("{} · {subtitle}", pick("共享盘", "Network")));
    let subtitle = network.as_deref().unwrap_or(subtitle);
    paint_fitted_label(&bp, dir_cell, subtitle, font, pal.text_weak);
    let metadata = |right: f32, width: f32, text: &str| {
        let x = row.right() - right;
        let clip = Rect::from_min_max(egui::pos2(x - width, row.top()), egui::pos2(x, row.bottom()));
        bp.with_clip_rect(bp.clip_rect().intersect(clip)).text(
            clip.right_center(),
            Align2::RIGHT_CENTER,
            text,
            FontId::proportional(11.0),
            pal.text_weak,
        );
    };
    if show_size {
        metadata(190.0, 73.0, ent.size_label());
    }
    if show_time && let Some(ts) = ent.modified_ms {
        metadata(84.0, 94.0, &crate::rel_time(ts));
    }
    ui_kit::a11y_name(&r, &ent.name, true, None);
    ui_kit::focus_ring(ui, &r, open, 6.0);
    let mut focused = r.has_focus();
    let mut action = r.clicked().then(|| HomePageAction::OpenRecent(path.clone()));
    if menu.is_none() {
        r.on_hover_text(path_text);
    }
    let pin_label = if ent.pinned { pick("取消固定", "Unpin") } else { pick("固定到顶部", "Pin to top") };
    for (btn, id, icon, label, pin) in [
        (pin_btn, "home_row_pin", Icon::Pin, pin_label, true),
        (rm_btn, "home_row_rm", Icon::Close, pick("从最近列表移除", "Remove from recent"), false),
    ] {
        let b = ui
            .interact(btn, egui::Id::new((id, path)), Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand);
        if b.hovered() {
            bp.rect_filled(btn, 5.0, if pin { pal.pressed } else { pal.err_bg });
        }
        let ink = match (pin, b.hovered(), ent.pinned) {
            (true, _, true) => pal.accent,
            (true, true, _) => pal.text,
            (false, true, _) => pal.err_fg,
            _ => pal.text_weak,
        };
        if pin || b.has_focus() || ui.rect_contains_pointer(row) {
            ui_icons::draw_mono(&bp, btn.shrink(if pin { 6.0 } else { 7.0 }), icon, ink);
        }
        ui_kit::a11y_name(&b, label, true, pin.then_some(ent.pinned));
        ui_kit::focus_ring(ui, &b, btn, 5.0);
        focused |= b.has_focus();
        if b.clicked() {
            action = Some(if pin {
                HomePageAction::TogglePin(path.clone())
            } else {
                HomePageAction::RemoveRecent(path.clone())
            });
        }
        if menu.is_none() {
            b.on_hover_text(format!("{label} · {}", ent.name));
        }
    }
    // 右键覆盖整行（含两个按钮之间的空隙），仍受滚动区和前景层裁剪。
    if menu.is_none() && focused && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::F2)) {
        return Some(HomePageAction::RenameRecent(path.clone()));
    }
    let keyboard = focused && ui.input_mut(|i| i.consume_key(egui::Modifiers::SHIFT, egui::Key::F10));
    if ui.is_enabled() && (keyboard || (over_row && ui.input(|i| i.pointer.secondary_clicked()))) {
        *menu = Some(RecentMenu::new(ui.ctx(), path, open, keyboard));
        return None;
    }
    action
}

fn paint_recent_thumbnail(
    bp: &egui::Painter,
    box_r: Rect,
    pal: theme::ThemePalette,
    ent: &HomeRecentEntry,
    thumbs: &mut HashMap<PathBuf, Option<egui::TextureHandle>>,
    thumb_worker: &mut recent::ThumbnailWorker,
) {
    let path = &ent.path;
    // 元信息尚未返回或属于共享盘时不触发探测；其余可见条目仅投递后台线程解码，绝不在 UI 绘制阶段同步触盘。
    if ent.size_txt != "—" && ent.size_txt != "共享盘" && !thumbs.contains_key(path) {
        thumb_worker.request(bp.ctx(), path, thumbs);
    }
    if let Some(Some(tex)) = thumbs.get(path) {
        let [w, h] = tex.size();
        let scale = (30.0 / w as f32).min(30.0 / h as f32).min(1.0);
        let size = Vec2::new(w as f32 * scale, h as f32 * scale);
        let tint = match pal.theme.resolve() {
            theme::AppTheme::Dark => Color32::from_rgb(218, 224, 232),
            theme::AppTheme::EyeCare => Color32::from_rgb(242, 248, 242),
            _ => Color32::WHITE,
        };
        bp.image(
            tex.id(),
            Rect::from_center_size(box_r.center(), size),
            Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
            tint,
        );
        bp.rect_stroke(box_r, 5.0, Stroke::new(1.0_f32, pal.card_border), egui::StrokeKind::Inside);
    } else {
        bp.rect_filled(box_r, 7.0, pal.accent_tint);
        ui_icons::draw_mono(bp, box_r.shrink(7.0), Icon::Sheet, pal.accent);
    }
}

/// 主页「模板库」视图：财务与核算精选模板条 + 空白/办公模板网格（响应式折叠 + 纵向滚动，窄矮视口绝不裁切）。
fn draw_home_templates_gallery(
    ui: &mut egui::Ui,
    rect: Rect,
    pal: theme::ThemePalette,
    view_mode: &mut u8,
    ctx: &HomePageCtx<'_>,
) -> Option<HomePageAction> {
    let mut picked: Option<HomePageAction> = None;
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
                    let (label, enabled) = if ctx.templates_busy {
                        (pick("正在处理…", "Working…"), false)
                    } else {
                        (pick("添加文件…", "Add File…"), true)
                    };
                    if ui.add_enabled_ui(enabled, |ui| ui_kit::primary_button(ui, label)).inner.clicked() {
                        picked = Some(HomePageAction::AddTemplateFiles);
                    }
                });
            });
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new(crate::i18n::pick(
                    "点击卡片新建一份工作簿，不会改动模板。",
                    "Click a card to create a workbook. The template stays unchanged.",
                ))
                .size(12.0)
                .color(pal.text_weak),
            );
            ui.add_space(18.0);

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

                    ui.label(
                        egui::RichText::new(pick("我的模板", "My Templates"))
                            .font(ui_kit::medium_in(ui.ctx(), 13.0))
                            .color(pal.text),
                    );
                    ui.add_space(8.0);
                    if ctx.my_templates.is_empty() {
                        ui.label(
                            egui::RichText::new(pick(
                                "还没有自己的模板。点「添加文件」选择常用表格，或在编辑时用「文件 → 信息 → 存为模板」。",
                                "No templates yet. Use Add File, or File → Info → Save as Template while editing.",
                            ))
                            .size(12.0)
                            .color(pal.text_weak),
                        );
                        ui.add_space(gap);
                    } else if let Some(event) =
                        my_templates::cards(ui, ctx.my_templates, cols, Vec2::new(card_w, card_h), gap, true)
                    {
                        picked = Some(HomePageAction::MyTemplate(event));
                    }
                    ui.add_space(6.0);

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
                                            picked = Some(HomePageAction::CreateFromTemplate(ti));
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

/// 模板库和文件菜单共用的空白工作簿缩略图。
fn paint_blank_template(
    p: &egui::Painter,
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
    let hover_border = pal.accent;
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
        paint_blank_template(p, card, t.display_name(), hover_t);
        return;
    }
    let badge = (t.category() == templates::TemplateCategory::Finance).then(|| t.category_badge());
    let face = CardFace { title: t.display_name(), badge, preview: Some(prev), totals: true, trailing: 0.0 };
    paint_sheet_card(p, card, &face, hover_t);
}

/// 带表格缩略图的模板卡片内容，内置模板和「我的模板」共用。
pub(crate) struct CardFace<'a> {
    pub(crate) title: &'a str,
    pub(crate) badge: Option<&'a str>,
    /// 没有缩略图时显示表格图标。
    pub(crate) preview: Option<&'a templates::Preview>,
    /// 底部显示汇总行。
    pub(crate) totals: bool,
    /// 标题右侧留给按钮的宽度。
    pub(crate) trailing: f32,
}

pub(crate) fn paint_sheet_card(p: &egui::Painter, card: Rect, face: &CardFace<'_>, hover_t: f32) {
    let hover_t = hover_t.clamp(0.0, 1.0);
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
    let cells = face.preview.map_or(&[][..], |prev| &prev.cells);
    if face.preview.is_none() {
        let icon = Rect::from_center_size(pv.center(), Vec2::splat(26.0));
        ui_icons::draw_mono(&pv_clip, icon, Icon::Sheet, pal.accent);
    }
    let rows_n = cells.len().max(3);
    let cols_n = cells.first().map_or(4, Vec::len).max(if face.totals { 3 } else { 1 });
    let row_h = pv.height() / (rows_n as f32 + if face.totals { 1.0 } else { 0.0 });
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

    for (ri, row) in cells.iter().enumerate() {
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
    let total_row = face.preview.map_or(&[][..], |prev| &prev.total_row);
    if !face.totals {
        // 「我的模板」只显示表头和前几行。
    } else if total_row.is_empty() {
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
        for (ci, cell) in total_row.iter().take(cols_n).enumerate() {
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
    let badge = face.badge.filter(|_| draw_card.width() >= 170.0);
    let show_badge = badge.is_some();
    let badge_w = if show_badge {
        if crate::i18n::is_en() { 46.0 } else { 34.0 }
    } else {
        0.0
    };
    let title_rect = Rect::from_min_max(
        egui::pos2(draw_card.left() + 14.0, pv.bottom() + 2.0),
        egui::pos2(draw_card.right() - 12.0 - face.trailing - if show_badge { badge_w + 6.0 } else { 0.0 }, draw_card.bottom() - 2.0),
    );
    paint_fitted_label(
        p,
        title_rect,
        face.title,
        ui_kit::medium_in(p.ctx(), 13.0),
        pal.text,
    );
    if let Some(badge) = badge {
        let badge_r = Rect::from_center_size(
            egui::pos2(draw_card.right() - 12.0 - badge_w * 0.5, label_y),
            Vec2::new(badge_w, 18.0),
        );
        p.rect_filled(badge_r, 9.0, pal.accent_tint);
        p.text(
            badge_r.center(),
            Align2::CENTER_CENTER,
            badge,
            ui_kit::medium_in(p.ctx(), 10.0),
            pal.accent,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    mod recent_menu_tests;

    struct HomeProbe {
        ctx: egui::Context,
        size: Vec2,
        scale: f32,
        active_doc_name: Option<String>,
        query: String,
        entries: Vec<HomeRecentEntry>,
        sessions: Vec<HomeSession>,
        drafts: usize,
        thumbs: HashMap<PathBuf, Option<egui::TextureHandle>>,
        thumb_worker: recent::ThumbnailWorker,
    }

    impl HomeProbe {
        fn new(width: f32, height: f32, scale: f32) -> Self {
            let ctx = egui::Context::default();
            crate::install_fonts(&ctx);
            ctx.enable_accesskit();
            Self {
                ctx,
                size: Vec2::new(width, height),
                scale,
                active_doc_name: None,
                query: String::new(),
                entries: Vec::new(),
                sessions: Vec::new(),
                drafts: 0,
                thumbs: HashMap::new(),
                thumb_worker: recent::ThumbnailWorker::default(),
            }
        }

        fn frame(&mut self, events: Vec<egui::Event>) -> (egui::FullOutput, Vec<HomePageAction>) {
            let mut raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, self.size)),
                events,
                ..Default::default()
            };
            raw.viewports.get_mut(&egui::ViewportId::ROOT).unwrap().native_pixels_per_point = Some(self.scale);
            let mut actions = Vec::new();
            let out = self.ctx.run(raw, |ctx| {
                egui::CentralPanel::default().frame(egui::Frame::NONE).show(ctx, |ui| {
                    actions = show_home_page(
                        ui,
                        &mut HomePageCtx {
                            has_open_workbook: !self.sessions.is_empty() || self.active_doc_name.is_some(),
                            active_doc_name: self.active_doc_name.as_deref(),
                            modal_blocking_escape: false,
                            crash_draft_count: self.drafts,
                            sessions: &self.sessions,
                            home_query: &mut self.query,
                            recent_entries: &self.entries,
                            home_thumbs: &mut self.thumbs,
                            thumb_worker: &mut self.thumb_worker,
                            my_templates: &[],
                            templates_busy: false,
                        },
                    );
                });
            });
            (out, actions)
        }

        fn buttons(&mut self, label: &str) -> Vec<Rect> {
            self.frame(vec![]);
            let tree = self.frame(vec![]).0.platform_output.accesskit_update.unwrap();
            tree.nodes
                .iter()
                .filter_map(|(_, node)| {
                    if node.role() != egui::accesskit::Role::Button || node.label() != Some(label) {
                        return None;
                    }
                    let b = node.bounds()?;
                    Some(Rect::from_min_max(
                        egui::pos2(b.x0 as f32, b.y0 as f32),
                        egui::pos2(b.x1 as f32, b.y1 as f32),
                    ))
                })
                .collect()
        }

        fn button(&mut self, label: &str) -> Rect {
            let buttons = self.buttons(label);
            assert_eq!(buttons.len(), 1, "expected one {label}, got {buttons:?}");
            let b = buttons[0];
            assert!(
                b.is_positive()
                    && b.left() >= 0.0
                    && b.right() <= self.size.x
                    && b.top() >= 0.0
                    && b.bottom() <= self.size.y,
                "{label} outside {:?}: {b:?}",
                self.size
            );
            b
        }

        fn click_at(&mut self, point: egui::Pos2) -> Vec<HomePageAction> {
            self.press_at(point, egui::PointerButton::Primary)
        }

        fn press_at(&mut self, point: egui::Pos2, button: egui::PointerButton) -> Vec<HomePageAction> {
            let mut actions = Vec::new();
            for pressed in [true, false] {
                let pos = if pressed { point } else { point + Vec2::new(2.0 / self.scale, 0.0) };
                actions.extend(
                    self.frame(vec![
                        egui::Event::PointerMoved(pos),
                        egui::Event::PointerButton {
                            pos,
                            pressed,
                            button,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ])
                    .1,
                );
            }
            actions
        }

        fn click(&mut self, label: &str) -> Vec<HomePageAction> {
            let point = self.button(label).center();
            self.click_at(point)
        }
    }

    #[test]
    fn home_empty_state_keeps_one_action_per_task_at_all_scales() {
        let _env = crate::test_env::TestEnv::new("home-empty-actions");
        let orig = theme::current_theme();
        for (w, h, scale, style) in [
            (1280.0, 800.0, 1.0, theme::AppTheme::Light),
            (740.0, 420.0, 1.25, theme::AppTheme::Dark),
            (376.0, 320.0, 1.5, theme::AppTheme::HighContrast),
        ] {
            theme::set_current_theme(style);
            let mut probe = HomeProbe::new(w, h, scale);
            let open = probe.button("打开本地文件");
            let blank = probe.button("空白工作簿");
            assert!(open.right() < blank.left());
            assert!(matches!(probe.click("打开本地文件").as_slice(), [HomePageAction::OpenDialog]));
            assert!(matches!(probe.click("空白工作簿").as_slice(), [HomePageAction::CreateFromTemplate(0)]));
            assert!(matches!(probe.click("AI 助手").as_slice(), [HomePageAction::OpenAiFromHome]));
            assert!(matches!(probe.click("局域网协作").as_slice(), [HomePageAction::OpenMembersFromHome]));
            assert!(probe.buttons("清理失效").is_empty());
            probe.button("模板库");
            assert!(probe.ctx.read_response(egui::Id::new("home_search")).is_none());
        }
        theme::set_current_theme(orig);
    }

    #[test]
    fn home_recent_modified_follows_live_language_without_reloading_files() {
        use crate::i18n::{self, AppLang};
        let env = crate::test_env::TestEnv::new("home-modified-language");
        let original = i18n::current_lang();
        let mut probe = HomeProbe::new(1120.0, 810.0, 1.25);
        let now = sheetcore::revision::now_ms();
        let cases = [
            (0, "刚刚", "Just now"),
            (60, "1 分钟前", "1 minute ago"),
            (3540, "59 分钟前", "59 minutes ago"),
            (3600, "1 小时前", "1 hour ago"),
            (7200, "2 小时前", "2 hours ago"),
            (86400, "1 天前", "1 day ago"),
            (259 * 86400, "259 天前", "259 days ago"),
        ];
        for (age, _, _) in cases {
            let name = format!("{age}.xls");
            probe.entries.push(HomeRecentEntry {
                path: env.path(&name), lower_haystack: name.clone(), name,
                short_dir: String::new(), size_txt: "—".into(),
                modified_ms: Some(now - age * 1000), pinned: false,
            });
        }
        probe.entries.push(HomeRecentEntry {
            path: env.path("share.xls"), lower_haystack: "share.xls".into(), name: "share.xls".into(),
            short_dir: String::new(), size_txt: "共享盘".into(), modified_ms: None, pinned: false,
        });
        for lang in [AppLang::ZhCn, AppLang::EnUs, AppLang::ZhCn] {
            i18n::set_current_lang(lang);
            let out = probe.frame(vec![]).0;
            let has = |label: &str| out.shapes.iter().any(|s| {
                matches!(&s.shape, egui::Shape::Text(t) if t.galley.job.text == label)
            });
            assert!(has(pick("修改时间", "Modified")));
            assert!(has(pick("共享盘", "Network")));
            for (_, zh, en) in cases {
                assert!(has(pick(zh, en)), "missing {} in {lang:?}", pick(zh, en));
                assert!(!has(pick(en, zh)));
            }
        }
        i18n::set_current_lang(original);
    }

    #[test]
    fn home_recent_pins_search_and_row_buttons_are_independent() {
        let env = crate::test_env::TestEnv::new("home-recent-actions");
        let mut probe = HomeProbe::new(810.0, 460.0, 1.25);
        for (name, pinned) in [("Book.xlsx", false), ("Budget.xlsx", true)] {
            let path = env.path(name);
            probe.entries.push(HomeRecentEntry {
                lower_haystack: path.to_string_lossy().to_lowercase(),
                path,
                name: name.into(),
                short_dir: "docs".into(),
                pinned,
                size_txt: "—".into(),
                modified_ms: None,
            });
        }
        let top = probe.button("Budget.xlsx");
        let other = probe.button("Book.xlsx");
        assert!(top.bottom() <= other.top(), "pinned files must come first");
        assert!(probe.thumbs.is_empty(), "pending metadata must not trigger local file I/O");
        assert!(matches!(probe.click("取消固定").as_slice(),
            [HomePageAction::TogglePin(p)] if p == &probe.entries[1].path));
        assert!(matches!(probe.click("固定到顶部").as_slice(),
            [HomePageAction::TogglePin(p)] if p == &probe.entries[0].path));
        assert!(matches!(probe.click("Book.xlsx").as_slice(),
            [HomePageAction::OpenRecent(p)] if p == &probe.entries[0].path));
        let edit = probe.ctx.read_response(egui::Id::new("home_search")).unwrap().rect;
        assert!(probe.click_at(edit.center()).is_empty());
        probe.frame(vec![egui::Event::Text("BUDGET.XLSX".into())]);
        assert!(probe.buttons("Book.xlsx").is_empty());
        assert!(matches!(probe.click("从最近列表移除").as_slice(),
            [HomePageAction::RemoveRecent(p)] if p == &probe.entries[1].path));
        assert!(probe.click("清除搜索").is_empty());
        assert!(probe.query.is_empty());
        probe.button("Book.xlsx");
        assert!(matches!(probe.click("清理失效").as_slice(), [HomePageAction::PruneMissingRecent]));
    }

    #[test]
    fn home_session_and_recovery_notices_follow_real_state() {
        let _env = crate::test_env::TestEnv::new("home-session-notices");
        let mut probe = HomeProbe::new(1024.0, 600.0, 1.0);
        let recovery = "有 2 份草稿可恢复 · 查看草稿";
        let connected = "Budget.xlsx · 协作中 · 3 人在线";
        let disconnected = "Ledger.xlsx · 协作已断开";
        assert!(probe.buttons(recovery).is_empty() && probe.buttons(connected).is_empty());
        probe.drafts = 2;
        probe.sessions = vec![
            HomeSession { uid: 41, title: "Budget.xlsx".into(), badge: TabCollabBadge::Guest { peers: 3 } },
            HomeSession { uid: 52, title: "Ledger.xlsx".into(), badge: TabCollabBadge::Disconnected },
        ];
        assert!(matches!(probe.click(recovery).as_slice(), [HomePageAction::ReviewDrafts]));
        assert!(matches!(probe.click("备份中心").as_slice(), [HomePageAction::OpenBackupCenter]));
        assert!(matches!(probe.click(connected).as_slice(), [HomePageAction::ResumeSession(41)]));
        assert!(matches!(probe.click(disconnected).as_slice(), [HomePageAction::ResumeSession(52)]));
        probe.sessions.remove(0);
        probe.drafts = 0;
        probe.size = Vec2::new(400.0, 320.0);
        assert!(probe.buttons(connected).is_empty() && probe.buttons(recovery).is_empty());
        let back = probe.button("返回当前表格");
        assert!(back.bottom() <= probe.button("设置").top());
        assert!(matches!(probe.click(disconnected).as_slice(), [HomePageAction::ResumeSession(52)]));
    }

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
        let mut thumb_worker = recent::ThumbnailWorker::default();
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
                    active_doc_name: None,
                    modal_blocking_escape: false,
                    crash_draft_count: 0,
                    sessions: &[],
                    home_query: &mut query,
                    recent_entries: &[],
                    home_thumbs: &mut thumbs,
                    thumb_worker: &mut thumb_worker,
                    my_templates: &[],
                    templates_busy: false,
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
        let mut thumb_worker = recent::ThumbnailWorker::default();
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1280.0, 800.0))),
            ..Default::default()
        };
        let out = egui_ctx.run(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let mut hctx = HomePageCtx {
                    has_open_workbook: false,
                    active_doc_name: None,
                    modal_blocking_escape: false,
                    crash_draft_count: 0,
                    sessions: &[],
                    home_query: &mut query,
                    recent_entries: &[],
                    home_thumbs: &mut thumbs,
                    thumb_worker: &mut thumb_worker,
                    my_templates: &[],
                    templates_busy: false,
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
        let mut thumb_worker = recent::ThumbnailWorker::default();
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
                            active_doc_name: None,
                            modal_blocking_escape: false,
                            crash_draft_count: 0,
                            sessions: &[],
                            home_query: &mut query,
                            recent_entries: &[],
                            home_thumbs: &mut thumbs,
                            thumb_worker: &mut thumb_worker,
                            my_templates: &[],
                            templates_busy: false,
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
        let mut thumb_worker = recent::ThumbnailWorker::default();
        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1280.0, 800.0));

        let mut run_home = |events: Vec<egui::Event>,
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
                                active_doc_name: None,
                                modal_blocking_escape: modal_blocking,
                                crash_draft_count: 0,
                                sessions: &[],
                                home_query: query,
                                recent_entries: &[],
                                home_thumbs: thumbs,
                                thumb_worker: &mut thumb_worker,
                                my_templates: &[],
                                templates_busy: false,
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
            let mut thumb_worker = recent::ThumbnailWorker::default();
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
                                active_doc_name: None,
                                modal_blocking_escape: false,
                                crash_draft_count: 0,
                                sessions: &[],
                                home_query: &mut query,
                                recent_entries: &[],
                                home_thumbs: &mut thumbs,
                                thumb_worker: &mut thumb_worker,
                                my_templates: &[],
                                templates_busy: false,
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
        let mut thumb_worker = recent::ThumbnailWorker::default();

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

        let mut run_frame = |size: Vec2, events: Vec<egui::Event>, query: &mut String, thumbs: &mut HashMap<PathBuf, Option<egui::TextureHandle>>| {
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
                                active_doc_name: None,
                                modal_blocking_escape: false,
                                crash_draft_count: 0,
                                sessions: &[],
                                home_query: query,
                                recent_entries: &[],
                                home_thumbs: thumbs,
                                thumb_worker: &mut thumb_worker,
                                my_templates: &[],
                                templates_busy: false,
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

    #[test]
    fn home_page_recent_thumbnails_load_asynchronously_without_blocking_ui() {
        let env = crate::test_env::TestEnv::new("home-page-async-thumbs");
        let xlsx_path = env.path("quarterly.xlsx");
        recent::write_synthetic_xlsx_with_thumbnail(&xlsx_path);
        let csv_path = env.path("raw.csv");
        std::fs::write(&csv_path, b"a,b\n1,2\n").unwrap();
        let net_path = PathBuf::from(r"\\nas-offline\finance\share.xlsx");

        let mut probe = HomeProbe::new(1024.0, 640.0, 1.0);
        for (path, name, size_txt) in [
            (xlsx_path.clone(), "quarterly.xlsx", "16.0 KB"),
            (csv_path.clone(), "raw.csv", "0.2 KB"),
            (net_path.clone(), "share.xlsx", "共享盘"),
        ] {
            probe.entries.push(HomeRecentEntry {
                lower_haystack: path.to_string_lossy().to_lowercase(),
                path,
                name: name.into(),
                short_dir: "docs".into(),
                pinned: false,
                size_txt: size_txt.into(),
                modified_ms: Some(sheetcore::revision::now_ms() - 60_000),
            });
        }

        // 首帧绘制：.csv 立即标记 None，共享盘跳过，.xlsx 仅异步投递，绝不在首帧同步解码上传纹理。
        let _ = probe.frame(Vec::new());
        assert_eq!(probe.thumbs.get(&csv_path).map(|v| v.is_none()), Some(true));
        assert!(
            !probe.thumbs.contains_key(&net_path),
            "共享盘条目不得触发缩略图解码"
        );
        assert!(
            !probe.thumbs.contains_key(&xlsx_path),
            "首帧绘制不得同步解压 .xlsx 缩略图，必须交由后台线程异步完成"
        );
        assert!(probe.thumb_worker.has_worker_thread());

        // 轮询后续帧直至后台线程解码完毕并经预算上传至 TextureHandle。
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !probe
            .thumbs
            .get(&xlsx_path)
            .is_some_and(|v| v.is_some())
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(15));
            let _ = probe.frame(Vec::new());
        }
        let tex = probe
            .thumbs
            .get(&xlsx_path)
            .and_then(|v| v.as_ref())
            .expect("后台解码完成后首页应显示 160x120 缩略图纹理");
        assert_eq!(tex.size(), [160, 120]);

        // 当某个最近文件从 recent_entries 轮出或被移除后，home_thumbs 必须立即释放其 GPU 纹理。
        let stale_path = env.path("rotated_out.xlsx");
        let stale_tex = probe.ctx.load_texture(
            "home-thumb:stale",
            egui::ColorImage::new([4, 4], egui::Color32::RED),
            egui::TextureOptions::LINEAR,
        );
        probe.thumbs.insert(stale_path.clone(), Some(stale_tex));
        assert!(probe.thumbs.contains_key(&stale_path));
        let _ = probe.frame(Vec::new());
        assert!(
            !probe.thumbs.contains_key(&stale_path),
            "已轮出 recent_entries 的路径必须从 home_thumbs 清理以释放 GPU 纹理"
        );
        assert!(
            probe.thumbs.contains_key(&xlsx_path),
            "仍在 recent_entries 中的条目缩略图应保留"
        );
    }

    #[test]
    fn home_rail_avoids_double_home_and_demotes_return_with_doc_name() {
        fn collect_texts(shapes: &[egui::epaint::Shape], out: &mut Vec<String>) {
            for s in shapes {
                match s {
                    egui::epaint::Shape::Text(ts) => out.push(ts.galley.job.text.clone()),
                    egui::epaint::Shape::Vec(v) => collect_texts(v, out),
                    _ => {}
                }
            }
        }
        let _env = crate::test_env::TestEnv::new("home-rail-return-doc");
        crate::i18n::set_current_lang(crate::i18n::AppLang::ZhCn);
        let mut probe = HomeProbe::new(1280.0, 800.0, 1.0);
        probe.active_doc_name = Some("render.xlsx".into());

        // 1. Left rail first item is 「最近打开」 rather than duplicate 「主页」
        probe.button("最近打开");
        assert!(probe.buttons("主页").is_empty(), "left rail must not duplicate topbar 主页");

        // 2. Empty state omits premature pin hint, and shows 「当前文档」 + 「返回 render.xlsx」
        let (out, _) = probe.frame(Vec::new());
        let mut texts = Vec::new();
        for cs in &out.shapes {
            collect_texts(std::slice::from_ref(&cs.shape), &mut texts);
        }
        let joined = texts.join("\n");
        assert!(joined.contains("当前文档"), "expected 当前文档 subheader:\n{joined}");
        assert!(
            !joined.contains("常用文件可以固定在列表顶部"),
            "empty recent list must not show premature pin hint:\n{joined}"
        );
        assert!(matches!(
            probe.click("返回 render.xlsx").as_slice(),
            [HomePageAction::ReturnToWorkbook]
        ));
    }
}
